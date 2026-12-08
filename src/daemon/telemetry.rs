//! What pand did in the last two hours, kept in memory for `GET /pan/health`.
//!
//! Twenty-four buckets of five minutes each, one set for all model calls
//! and one per stage. A call lands in the bucket of the moment it ended.
//! Reading it runs no query and touches no disk.

use std::collections::BTreeMap;
use std::sync::Mutex;

pub const BUCKETS: usize = 24;
pub const BUCKET_SECS: u64 = 300;
/// Call times kept per bucket for the mean, the 95th percentile and the
/// longest. Past this many, a bucket still counts calls and stops keeping
/// their times.
const SAMPLES: usize = 128;

#[derive(Clone, Default)]
struct Bucket {
    /// Which five minutes this slot holds: seconds since the epoch / 300.
    number: u64,
    processed: u64,
    failed: u64,
    ms: Vec<u64>,
}

#[derive(Clone)]
struct Window {
    buckets: Vec<Bucket>,
}

impl Window {
    fn new() -> Self {
        Window { buckets: vec![Bucket::default(); BUCKETS] }
    }

    fn record(&mut self, ok: bool, ms: u64, now_secs: u64) {
        let number = now_secs / BUCKET_SECS;
        let b = &mut self.buckets[(number as usize) % BUCKETS];
        if b.number != number {
            *b = Bucket { number, ..Bucket::default() };
        }
        if ok {
            b.processed += 1;
        } else {
            b.failed += 1;
        }
        if b.ms.len() < SAMPLES {
            b.ms.push(ms);
        }
    }

    /// The two hours ending now, oldest bucket first.
    fn snapshot(&self, now_secs: u64) -> serde_json::Value {
        let last = now_secs / BUCKET_SECS;
        let first = last.saturating_sub(BUCKETS as u64 - 1);
        let mut processed = vec![0u64; BUCKETS];
        let mut failed = vec![0u64; BUCKETS];
        let mut ms: Vec<u64> = Vec::new();
        for (i, number) in (first..=last).enumerate() {
            let b = &self.buckets[(number as usize) % BUCKETS];
            if b.number == number {
                processed[i] = b.processed;
                failed[i] = b.failed;
                ms.extend_from_slice(&b.ms);
            }
        }
        ms.sort_unstable();
        let (mean, p95, max) = match ms.last() {
            None => (0.0, 0, 0),
            Some(&max) => {
                let mean = ms.iter().sum::<u64>() as f64 / ms.len() as f64;
                let at = ((ms.len() - 1) as f64 * 0.95).round() as usize;
                ((mean * 100.0).round() / 100.0, ms[at], max)
            }
        };
        serde_json::json!({
            "bucketStartEpoch": first * BUCKET_SECS,
            "bucketSeconds": BUCKET_SECS,
            "processed": processed.iter().sum::<u64>(),
            "failed": failed.iter().sum::<u64>(),
            "meanMs": mean,
            "p95Ms": p95,
            "maxMs": max,
            "processedBuckets": processed,
            "failedBuckets": failed,
        })
    }
}

/// The last answer a model address gave, whatever it was.
#[derive(Clone)]
struct Answer {
    at_secs: u64,
    ok: bool,
    detail: String,
}

struct Inner {
    all: Window,
    by_kind: BTreeMap<String, Window>,
    last_completed_secs: Option<u64>,
    upstream: Option<Answer>,
}

pub struct Telemetry {
    inner: Mutex<Inner>,
}

impl Default for Telemetry {
    fn default() -> Self {
        Telemetry {
            inner: Mutex::new(Inner {
                all: Window::new(),
                by_kind: BTreeMap::new(),
                last_completed_secs: None,
                upstream: None,
            }),
        }
    }
}

pub fn now_secs() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_secs())
        .unwrap_or(0)
}

fn rfc3339(secs: u64) -> String {
    chrono::DateTime::from_timestamp(secs as i64, 0)
        .map(|t| t.to_rfc3339_opts(chrono::SecondsFormat::Secs, true))
        .unwrap_or_default()
}

impl Telemetry {
    /// One model call ended: `ok` when its result was stored.
    pub fn record(&self, kind: &str, ok: bool, ms: u64, now_secs: u64) {
        let mut t = crate::locked(&self.inner);
        t.all.record(ok, ms, now_secs);
        t.by_kind
            .entry(kind.to_string())
            .or_insert_with(Window::new)
            .record(ok, ms, now_secs);
        if ok {
            t.last_completed_secs = Some(now_secs);
        }
    }

    /// A model address answered, or failed to: what it said, for a reader
    /// asking whether the servers behind pand are there.
    pub fn upstream(&self, ok: bool, detail: &str, now_secs: u64) {
        crate::locked(&self.inner).upstream =
            Some(Answer { at_secs: now_secs, ok, detail: detail.to_string() });
    }

    /// The `last2h` block: every model call together, and `byKind` with
    /// the same numbers per stage.
    pub fn last2h(&self, now_secs: u64) -> serde_json::Value {
        let t = crate::locked(&self.inner);
        let mut out = t.all.snapshot(now_secs);
        let by_kind: serde_json::Map<String, serde_json::Value> = t
            .by_kind
            .iter()
            .map(|(k, w)| (k.clone(), w.snapshot(now_secs)))
            .collect();
        out["byKind"] = serde_json::Value::Object(by_kind);
        out
    }

    pub fn last_completed_at(&self) -> Option<String> {
        crate::locked(&self.inner).last_completed_secs.map(rfc3339)
    }

    pub fn upstream_last_answer(&self) -> Option<serde_json::Value> {
        crate::locked(&self.inner).upstream.as_ref().map(|a| {
            serde_json::json!({ "at": rfc3339(a.at_secs), "ok": a.ok, "detail": a.detail })
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn calls_land_in_their_five_minutes_and_fall_out_after_two_hours() {
        let t = Telemetry::default();
        let start = 1_000_000 * BUCKET_SECS;
        t.record("caption", true, 40_000, start);
        t.record("caption", false, 900, start + 10);
        t.record("embed", true, 9_000, start + BUCKET_SECS);
        let now = start + BUCKET_SECS;
        let s = t.last2h(now);
        assert_eq!(s["processed"], 2);
        assert_eq!(s["failed"], 1);
        assert_eq!(s["bucketSeconds"], 300);
        assert_eq!(s["bucketStartEpoch"], now - 23 * BUCKET_SECS);
        let buckets = s["processedBuckets"].as_array().unwrap();
        assert_eq!(buckets.len(), BUCKETS);
        assert_eq!(buckets[22], 1, "the earlier bucket is second to last");
        assert_eq!(buckets[23], 1, "the bucket of now is last");
        assert_eq!(s["failedBuckets"][22], 1);
        assert_eq!(s["maxMs"], 40_000);
        assert_eq!(s["byKind"]["caption"]["processed"], 1);
        assert_eq!(s["byKind"]["caption"]["failed"], 1);
        assert_eq!(s["byKind"]["embed"]["processed"], 1);

        // Two hours on, the first bucket's slot is reused and its calls are gone.
        let later = start + BUCKETS as u64 * BUCKET_SECS;
        let s = t.last2h(later);
        assert_eq!(s["processed"], 1, "only the embed call is still inside two hours");
        t.record("embed", true, 1, later);
        assert_eq!(t.last2h(later)["byKind"]["embed"]["processed"], 2);
        assert_eq!(t.last2h(later)["byKind"]["caption"]["processed"], 0);
    }

    #[test]
    fn nothing_recorded_reads_as_zeros_and_no_answer() {
        let t = Telemetry::default();
        let s = t.last2h(123_456_789);
        assert_eq!(s["processed"], 0);
        assert_eq!(s["meanMs"], 0.0);
        assert!(t.last_completed_at().is_none());
        assert!(t.upstream_last_answer().is_none());
        t.upstream(false, "503", 1_700_000_000);
        let a = t.upstream_last_answer().unwrap();
        assert_eq!(a["ok"], false);
        assert_eq!(a["detail"], "503");
        assert_eq!(a["at"], "2023-11-14T22:13:20Z");
    }
}
