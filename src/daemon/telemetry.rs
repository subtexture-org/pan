//! What pand did in the last two hours, kept in memory for `GET /pan/health`.
//!
//! Twenty-four buckets of five minutes each, one set for all model calls
//! and one per stage. A call lands in the bucket of the moment it ended.
//! Reading it runs no query and touches no disk.

use std::collections::BTreeMap;
use std::sync::Mutex;

pub const BUCKETS: usize = 24;
pub const BUCKET_SECS: u64 = 300;
/// Call times are counted in 128 bins: bin i holds [1.125^i, 1.125^(i+1))
/// ms, bin 0 also anything at or under 1 ms, the last bin anything over
/// about 57 minutes. Every call is counted, bins merge by addition, and
/// the 95th percentile is off by at most half a bin, about 6%. The same
/// layout as the other daemons' health counters, so their numbers agree.
const BINS: usize = 128;
const RATIO: f64 = 1.125;

fn bin_of(ms: u64) -> usize {
    if ms <= 1 {
        return 0;
    }
    let i = ((ms as f64).ln() / RATIO.ln()).floor();
    (i.max(0.0) as usize).min(BINS - 1)
}

/// The geometric middle of a bin, in milliseconds.
fn bin_middle(i: usize) -> u64 {
    RATIO.powf(i as f64 + 0.5).round() as u64
}

#[derive(Clone, Default)]
struct Bucket {
    /// Which five minutes this slot holds: seconds since the epoch / 300.
    number: u64,
    processed: u64,
    failed: u64,
    total_ms: u64,
    max_ms: u64,
    bins: Vec<u32>,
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
            *b = Bucket { number, bins: vec![0; BINS], ..Bucket::default() };
        }
        if ok {
            b.processed += 1;
        } else {
            b.failed += 1;
        }
        b.total_ms += ms;
        b.max_ms = b.max_ms.max(ms);
        b.bins[bin_of(ms)] += 1;
    }

    /// The two hours ending now, oldest bucket first.
    fn snapshot(&self, now_secs: u64) -> serde_json::Value {
        let last = now_secs / BUCKET_SECS;
        let first = last.saturating_sub(BUCKETS as u64 - 1);
        let mut processed = vec![0u64; BUCKETS];
        let mut failed = vec![0u64; BUCKETS];
        let mut bins = vec![0u64; BINS];
        let (mut total, mut max) = (0u64, 0u64);
        for (i, number) in (first..=last).enumerate() {
            let b = &self.buckets[(number as usize) % BUCKETS];
            if b.number == number {
                processed[i] = b.processed;
                failed[i] = b.failed;
                total += b.total_ms;
                max = max.max(b.max_ms);
                for (all, n) in bins.iter_mut().zip(&b.bins) {
                    *all += *n as u64;
                }
            }
        }
        let calls: u64 = bins.iter().sum();
        let (mean, p95) = if calls == 0 {
            (0.0, 0)
        } else {
            // The bin holding the call of rank ceil(0.95 n), read as its
            // geometric middle and never past the longest call seen.
            let want = (calls * 95).div_ceil(100);
            let mut seen = 0u64;
            let mut at = BINS - 1;
            for (i, n) in bins.iter().enumerate() {
                seen += n;
                if seen >= want {
                    at = i;
                    break;
                }
            }
            let mean = total as f64 / calls as f64;
            ((mean * 100.0).round() / 100.0, bin_middle(at).min(max))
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
    fn every_call_counts_toward_the_95th_percentile() {
        let t = Telemetry::default();
        let at = 2_000_000 * BUCKET_SECS;
        // A busy bucket of fast calls and a quiet one of slow calls: the
        // percentile follows the calls, not the buckets.
        for _ in 0..1900 {
            t.record("embed", true, 9_000, at);
        }
        for _ in 0..100 {
            t.record("embed", true, 60_000, at + BUCKET_SECS);
        }
        let s = t.last2h(at + BUCKET_SECS);
        let p95 = s["p95Ms"].as_u64().unwrap();
        assert!((8_500..=9_600).contains(&p95), "p95 {p95}");
        assert_eq!(s["maxMs"], 60_000);
        assert_eq!(s["meanMs"], 11_550.0);
        assert_eq!(bin_of(0), 0);
        assert_eq!(bin_of(1), 0);
        assert_eq!(bin_of(2), 5, "1.125^5 is 1.80, 1.125^6 is 2.03");
        assert_eq!(bin_of(10_000_000), BINS - 1);
        for ms in [9_000u64, 60_000, 600_000] {
            let i = bin_of(ms);
            let (low, high) = (RATIO.powi(i as i32), RATIO.powi(i as i32 + 1));
            assert!(low <= ms as f64 && (ms as f64) < high, "{ms} in bin {i}");
        }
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
