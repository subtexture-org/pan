//! The stage ladder — the graph is the queue.
//!
//! Every pass, for every store, for every configured stage: ask the graph
//! which images have no record from this stage's model, take a bounded
//! batch, run the model, write the data file + graph + XMP for each one, and
//! move on. A failure leaves the image pending (with an in-memory hold so it
//! is not retried every pass); success is only ever the record in the graph.
//! "These 500 images have no caption, cycle captioning" is literally one
//! stage's query.
//!
//! Stages are addressed only by the url in the config. The six Pan uses
//! are the model server's: POST /percept/vlm (OpenAI
//! chat completions), and POST /percept/embed, /percept/pose, /percept/depth,
//! /percept/segment and /percept/face (an image upload, JSON back).
//!
//!   embed   → pan:Embedding and the vector index
//!   dino    → pan:Embedding too, from the pixels alone, in its own index
//!             (POST /percept/dino). It waits for nothing.
//!   embed-8b, siglip2, iqa → pan:Embedding again, each in the index named
//!             by its own model: a second joint embedding, a pixels-only
//!             vector whose model also embeds text, and image quality.
//!   caption → pan:Caption, and the facts its JSON answer declares
//!   pose    → one pan:Pose per detected person + skeleton overlay
//!   sam3    → pan:Region per grounded prompt. The prompts are the nouns the
//!             caption model listed, so this stage waits for a caption. The
//!             whole server answer is kept as a .json beside the record.
//!   face    → one pan:Face per face found, its vector in the model's index
//!   depth   → one pan:Depth per image: the map PNG and the node's sidecar
//!             beside the record.

use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::calllog::{CallLine, Meter};
use super::client::{self, CallError};
use super::{Daemon, StoreHandle};
use crate::enrich::EnrichmentRecord;
use crate::{gen_pan_id, PendingItem};

pub const STAGE_EMBED: &str = "embed";
/// The pixels-only image vector (DINOv3). It writes
/// `vectorData` like embed, into an index named by its model, so the two
/// never share a space and each keeps its own pending list.
pub const STAGE_DINO: &str = "dino";
/// A second joint embedding (image and captions), from a larger model.
/// A different space from `embed`, so an index of its own.
pub const STAGE_EMBED_8B: &str = "embed-8b";
/// A pixels-only vector from a two-tower model: its text tower answers a
/// search by text in the same space, and no text is embedded with an image.
pub const STAGE_SIGLIP: &str = "siglip2";
/// Image quality, no reference: the model's feature vector goes in an
/// index of its own and its score stays in the answer kept beside it.
pub const STAGE_IQA: &str = "iqa";
pub const STAGE_CAPTION: &str = "caption";
pub const STAGE_POSE: &str = "pose";
pub const STAGE_SEGMENT: &str = "segment";
pub const STAGE_DEPTH: &str = crate::depth::STAGE;
pub const STAGE_FACE: &str = crate::face::STAGE;
/// Signals pand works out itself from what it stores (`signals.rs`).
/// No url: nothing is called.
pub const STAGE_COLOR: &str = "color-light";
pub const STAGE_GEO: &str = "pose-geo";
pub const STAGE_FACE_PRIMARY: &str = "face-primary";
/// The main face's expression, from the face route asked with
/// `affect=true` (Iris 0d7e6b3 or later).
pub const STAGE_AFFECT: &str = "face-affect";
/// Every line of text in the image, from the OCR route.
pub const STAGE_TEXT: &str = crate::text::STAGE;
/// One vector per video, in the same space as the image embedding but in
/// an index of its own (named by its model), so image searches and their
/// callers never meet a video.
pub const STAGE_VIDEO: &str = "video-embed";

/// Which graph link a stage's completion is read from: the data REFERENCE
/// (`pan:regionData`, …), not a record (records hang off the reference via `pan:item`). A run that
/// found nothing writes a reference with count 0 and no records, and it must
/// still count as done — keyed on records, an empty pose or segment run
/// would be handed back every pass forever.
pub fn link_for(stage: &str) -> Option<&'static str> {
    match stage {
        STAGE_EMBED | STAGE_EMBED_8B | STAGE_DINO | STAGE_SIGLIP | STAGE_IQA | STAGE_COLOR | STAGE_GEO
        | STAGE_FACE_PRIMARY | STAGE_AFFECT | STAGE_VIDEO => Some("vectorData"),
        STAGE_CAPTION => Some("captionData"),
        STAGE_POSE => Some("poseData"),
        STAGE_SEGMENT => Some("regionData"),
        STAGE_DEPTH => Some(crate::depth::REF_LOCAL),
        STAGE_FACE => Some(crate::face::REF_LOCAL),
        STAGE_TEXT => Some(crate::text::REF_LOCAL),
        _ => None,
    }
}

/// The stages whose records a stage reads, and so waits for.
pub fn needs(stage: &str) -> &'static [&'static str] {
    match stage {
        STAGE_COLOR => &[STAGE_SEGMENT],
        STAGE_GEO => &[STAGE_POSE, STAGE_FACE, STAGE_DEPTH, STAGE_SEGMENT],
        STAGE_FACE_PRIMARY | STAGE_AFFECT => &[STAGE_FACE],
        _ => &[],
    }
}

/// The stages pand runs itself: no url, no model server.
pub fn computed(stage: &str) -> bool {
    matches!(stage, STAGE_COLOR | STAGE_GEO | STAGE_FACE_PRIMARY)
}

/// The one model name a stage whose recipe is pand's own code may carry.
/// A recipe change is a new name, and a new name needs new code.
pub fn fixed_model(stage: &str) -> Option<&'static str> {
    match stage {
        STAGE_COLOR => Some(crate::signals::COLOR_MODEL),
        STAGE_GEO => Some(crate::signals::GEO_MODEL),
        STAGE_FACE_PRIMARY => Some("buffalo-l-primary-v1"),
        STAGE_AFFECT => Some("face-affect-v1"),
        _ => None,
    }
}

/// What a stage waits for. A stage that reads other stages' records waits
/// for each of them, by the model config names for it. Otherwise by
/// reference property, except the stages that write `vectorData` like
/// embed but send pixels only, so have no caption to wait for.
pub fn gate_for(stage: &str, link: &str, cfg: &super::config::DaemonConfig) -> crate::work::Gate {
    let need = needs(stage);
    if !need.is_empty() {
        return crate::work::Gate::After(
            need.iter()
                .map(|n| {
                    let ref_local = link_for(n).expect("a known stage").to_string();
                    let model = cfg.models.get(*n).map(|m| m.label()).unwrap_or_default();
                    (ref_local, model)
                })
                .collect(),
        );
    }
    match stage {
        STAGE_DINO | STAGE_SIGLIP | STAGE_IQA => crate::work::Gate::None,
        STAGE_VIDEO => crate::work::Gate::Videos,
        _ => crate::work::Gate::for_ref(link),
    }
}

/// The model config names for a stage this one reads.
fn model_of(d: &Daemon, stage: &str) -> Result<String> {
    d.cfg
        .models
        .get(stage)
        .map(|m| m.label())
        .ok_or_else(|| anyhow!("stage {stage} is not configured"))
}

/// Every stage, in the order a pass runs them.
pub const STAGES: [&str; 16] = [
    STAGE_EMBED,
    STAGE_EMBED_8B,
    STAGE_DINO,
    STAGE_SIGLIP,
    STAGE_IQA,
    STAGE_CAPTION,
    STAGE_POSE,
    STAGE_SEGMENT,
    STAGE_DEPTH,
    STAGE_FACE,
    STAGE_COLOR,
    STAGE_GEO,
    STAGE_FACE_PRIMARY,
    STAGE_AFFECT,
    STAGE_TEXT,
    STAGE_VIDEO,
];

/// Run the ladder forever: ONE independent loop per enabled stage, plus one
/// for the ready mark. A stage that is slow (captions with thinking on), held
/// (its server down), or breathing (busy) delays nobody else — every other
/// stage keeps walking its own pending list. They share the
/// one writer: model calls are async and hold no lock; only the short write
/// after each answer touches the graph, and oxigraph serializes those.
pub async fn run(d: Arc<Daemon>) {
    let every = PASS_INTERVAL;
    let mut loops = tokio::task::JoinSet::new();
    for stage in STAGES {
        if !d.cfg.models.get(stage).map(|m| m.enabled).unwrap_or(false) {
            continue;
        }
        let d = d.clone();
        loops.spawn(async move {
            // The stores listed in `enrich_priority` go first, and while one
            // of them still has an image waiting for this stage the others
            // get no turn.
            let (first, rest): (Vec<_>, Vec<_>) =
                d.stores.iter().cloned().partition(|s| d.cfg.is_priority(&s.entry.id));
            let ep = d.cfg.models.get(stage).cloned().expect("enabled above");
            let link = link_for(stage).expect("every stage has a link");
            loop {
                let mut did = 0usize;
                for store in &first {
                    match run_stage(d.clone(), store.clone(), stage).await {
                        Ok(n) => did += n,
                        Err(e) => tracing::error!(store = %store.entry.id, stage, "stage pass failed: {e:#}"),
                    }
                }
                if first.is_empty() || !any_waiting(&d, &first, stage, &ep, link).await {
                    for store in &rest {
                        match run_stage(d.clone(), store.clone(), stage).await {
                            Ok(n) => did += n,
                            Err(e) => tracing::error!(store = %store.entry.id, stage, "stage pass failed: {e:#}"),
                        }
                    }
                }
                if did == 0 {
                    tokio::time::sleep(every).await;
                }
            }
        });
    }
    {
        // Every FLUSH_INTERVAL, write the index files that are due. New
        // vectors are kept by each index's journal in between, so a file is
        // written only now and then. The stop path saves all once more.
        let d = d.clone();
        loops.spawn(async move {
            loop {
                tokio::time::sleep(FLUSH_INTERVAL).await;
                for store in d.stores.clone() {
                    let s = store.clone();
                    match tokio::task::spawn_blocking(move || s.pan.flush_due()).await {
                        Ok(Ok(())) => {}
                        Ok(Err(e)) => {
                            tracing::error!(store = %store.entry.id, "saving vector indexes failed: {e:#}")
                        }
                        Err(e) => tracing::error!(store = %store.entry.id, "flush task failed: {e}"),
                    }
                }
            }
        });
    }
    {
        // The trash: whatever has sat in a store's trash longer than
        // trash_keep_days is removed for good, at start and once a day.
        let d = d.clone();
        loops.spawn(async move {
            loop {
                for store in d.stores.clone() {
                    let (s, days) = (store.clone(), d.cfg.trash_keep_days);
                    match tokio::task::spawn_blocking(move || s.pan.trash_purge(days)).await {
                        Ok(Ok(gone)) if !gone.is_empty() => {
                            let ids: Vec<&str> = gone.iter().map(|t| t.id.as_str()).collect();
                            tracing::info!(store = %store.entry.id, removed = gone.len(), ?ids, days, "trash: removed for good")
                        }
                        Ok(Ok(_)) => {}
                        Ok(Err(e)) => tracing::error!(store = %store.entry.id, "emptying old trash failed: {e:#}"),
                        Err(e) => tracing::error!(store = %store.entry.id, "trash task failed: {e}"),
                    }
                }
                tokio::time::sleep(Duration::from_secs(24 * 3600)).await;
            }
        });
    }
    {
        // The counts a health check falls back to while a store's work
        // list is busy, taken off the request path once a minute. The
        // first pass also builds each work list, which takes seconds on a
        // large store. A store that took no write keeps its numbers.
        let d = d.clone();
        loops.spawn(async move {
            let mut seen: HashMap<String, u64> = HashMap::new();
            loop {
                for store in d.stores.clone() {
                    let now = store.pan.changes();
                    let known = crate::locked(&d.counts_cache).contains_key(&store.entry.id);
                    if known && seen.get(&store.entry.id) == Some(&now) {
                        continue;
                    }
                    let s = store.clone();
                    if let Ok(Ok(c)) = tokio::task::spawn_blocking(move || s.pan.counts()).await {
                        crate::locked(&d.counts_cache)
                            .insert(store.entry.id.clone(), (Instant::now(), c));
                        seen.insert(store.entry.id.clone(), now);
                    }
                }
                tokio::time::sleep(Duration::from_secs(60)).await;
            }
        });
    }
    {
        let d = d.clone();
        loops.spawn(async move {
            // Only when a store took a write since the last pass (issue
            // #71): the pass over a large store costs about a second, every
            // five seconds, while nothing changed. Its own marks count as writes,
            // so a pass that marked some runs again until nothing is left.
            let mut seen: Option<u64> = None;
            loop {
                let now: u64 = d.stores.iter().map(|s| s.pan.changes()).sum();
                if seen == Some(now) {
                    tokio::time::sleep(every).await;
                    continue;
                }
                seen = Some(now);
                let did = mark_enrichment_complete_pass(d.clone()).await;
                if did == 0 {
                    tokio::time::sleep(every).await;
                }
            }
        });
    }
    // These loops never return; if one ever does (a panic inside it), say so
    // loudly rather than run with a stage silently missing.
    while let Some(r) = loops.join_next().await {
        tracing::error!("a stage loop ended: {r:?} — pand should be restarted");
    }
}

/// One pass of the ready mark over every store: an object whose every
/// enabled stage has a record is complete; say when. With no stage enabled
/// nothing is marked (the rule lives in `WorkIndex::complete_candidates`):
/// reading an empty requirement as "complete" would write the date on
/// every image at arrival, a value that should never be set. Returns how
/// many were marked.
pub async fn mark_enrichment_complete_pass(d: Arc<Daemon>) -> usize {
    let mut done = 0usize;
    let required: Vec<(String, String)> = d
        .cfg
        .active_models()
        .filter_map(|(stage, ep)| link_for(stage).map(|l| (l.to_string(), ep.label())))
        .collect();
    for store in d.stores.clone() {
        let s = store.clone();
        let req = required.clone();
        let batch = BATCH;
        match tokio::task::spawn_blocking(move || -> Result<usize> {
            let mut n = 0;
            for id in s.pan.enrichment_complete_candidates(&req, batch)? {
                if s.pan.mark_enrichment_complete(&id)? {
                    n += 1;
                }
            }
            Ok(n)
        })
        .await
        {
            Ok(Ok(n)) if n > 0 => {
                tracing::info!(store = %store.entry.id, n, "marked ready");
                done += n;
            }
            Ok(Ok(_)) => {}
            Ok(Err(e)) => tracing::error!(store = %store.entry.id, "ready pass failed: {e:#}"),
            Err(e) => tracing::error!(store = %store.entry.id, "ready pass join: {e}"),
        }
    }
    done
}

/// One pass of every stage over every store, in sequence. Kept for tests and
/// one-shot tools; the daemon runs [`run`], where stages are independent.
pub async fn run_pass(d: Arc<Daemon>) -> usize {
    let mut done = 0usize;
    for store in d.stores.clone() {
        for stage in STAGES {
            if !d.cfg.models.get(stage).map(|m| m.enabled).unwrap_or(false) {
                continue;
            }
            match run_stage(d.clone(), store.clone(), stage).await {
                Ok(n) => done += n,
                Err(e) => {
                    tracing::error!(store = %store.entry.id, stage, "stage pass failed: {e:#}")
                }
            }
        }
    }
    done + mark_enrichment_complete_pass(d).await
}

/// How many pending images one pass takes from a store before looking again.
pub const BATCH: usize = 24;
pub const PASS_INTERVAL: Duration = Duration::from_secs(5);
/// How often an adaptive stage topping up one store's line checks whether
/// another store is waiting for a turn.
pub const REFILL_FOR: Duration = Duration::from_secs(600);
/// How often an adaptive stage working a store not in `enrich_priority`
/// checks whether a listed store has an image waiting, and if so lets its
/// line run out so the listed store is served next.
pub const PRIORITY_LOOK: Duration = Duration::from_secs(30);

/// How often the index files that are due are written, and how often each
/// index's journal is handed to the disk for keeping. A new vector is in
/// the journal at once, so this bounds only what a power loss can take.
pub const FLUSH_INTERVAL: Duration = Duration::from_secs(30);

/// How long a whole stage first waits after its server could not serve: a
/// call failed before reaching the model (connection refused / reset /
/// timeout), or the server answered 5xx or 429. One try per hold; the server
/// being down is not a fact about the image. Each hold in a row with no call
/// recorded in between waits twice as long, up to [`SERVER_DOWN_LONGEST`],
/// so a server that stays down is asked a few times an hour, not a hundred
/// times a second.
const SERVER_DOWN_HOLD: Duration = Duration::from_secs(5);
const SERVER_DOWN_LONGEST: Duration = Duration::from_secs(300);

/// How long the next hold of a stage lasts after `strikes` holds in a row
/// (counting this one). A `Retry-After` from the server is the least it
/// waits, never less than the doubling: a server that keeps saying
/// `Retry-After: 0` still gets asked less and less often. Both stop at the
/// same ceiling.
fn server_down_hold(strikes: u32, retry_after_secs: Option<u64>) -> Duration {
    let doubled = SERVER_DOWN_HOLD.saturating_mul(1u32 << strikes.saturating_sub(1).min(16));
    let asked = Duration::from_secs(retry_after_secs.unwrap_or(0));
    doubled.max(asked).min(SERVER_DOWN_LONGEST)
}
/// How long a stage waits after the server refuses pand itself (401, 403):
/// long enough not to flood it, short enough to resume soon after it lets
/// pand in.
const REFUSED_HOLD: Duration = Duration::from_secs(60);

/// How long a whole stage waits after the provider answers `402`: the account
/// is out of credit, and credit does not come back in seconds. One try per
/// hold, so the log says so every ten minutes instead of every two seconds.
const QUOTA_HOLD: Duration = Duration::from_secs(600);

/// How an answer from a different model than config names begins. The
/// index is named by the model, so a vector from another model (another
/// backbone, another input size) would sit in the index as if comparable
/// and poison every search and score over it. Nothing is written, and the
/// stage holds as long as an empty provider account would: a server
/// serving the wrong model is a setup fault, not a fact about the image.
const WRONG_MODEL: &str = "server answered with model";

/// Refuse an answer from another model than config names, so one index
/// never holds two spaces. The server may say the provider's full id; it
/// is compared as the label Pan would file it under. A silent server is
/// taken at config's word.
fn same_model(answer: &serde_json::Map<String, serde_json::Value>, model: &str) -> Result<()> {
    if let Some(said) = answer.get("model").and_then(|m| m.as_str()) {
        if super::config::label_of(said) != model {
            return Err(CallError::Transient(format!(
                "{WRONG_MODEL} {said}, config.yml names {model}; nothing written"
            ))
            .into());
        }
    }
    Ok(())
}

async fn run_stage(d: Arc<Daemon>, store: Arc<StoreHandle>, stage: &'static str) -> Result<usize> {
    let ep = d
        .cfg
        .models
        .get(stage)
        .cloned()
        .ok_or_else(|| anyhow!("stage {stage} not configured"))?;
    // The one address this pass calls. While it is held (a call failed
    // before reaching the model), the pass waits; it is probed again the
    // moment the hold expires.
    let held = crate::locked(&d.stage_hold)
        .get(stage)
        .map(|u| *u > Instant::now())
        .unwrap_or(false);
    if held {
        return Ok(0);
    }
    let target = ep.target();
    let link = link_for(stage).ok_or_else(|| anyhow!("unknown stage {stage}"))?;
    let mut flying: std::collections::HashSet<String> = std::collections::HashSet::new();
    let work = next_work(&d, &store, stage, &ep, link, &flying, BATCH).await?;
    // The stage's gate says how many requests may be open; the next image
    // goes when it allows. A refused call is sent again later.
    // What the pass returns: calls recorded. A failed or busy call is not
    // work done, so a pass where every call fails lets the loop rest.
    let mut recorded = 0usize;
    let mut started = Instant::now();
    let mut looked = Instant::now();
    let priority = d.cfg.is_priority(&store.entry.id);
    let listed: Vec<Arc<StoreHandle>> = d
        .stores
        .iter()
        .filter(|o| o.entry.id != store.entry.id && d.cfg.is_priority(&o.entry.id))
        .cloned()
        .collect();
    let mut stopped = false;
    let gate = crate::locked(&d.gates)
        .entry(stage.to_string())
        .or_insert_with(|| Arc::new(super::flow::Gate::new(stage, ep.adaptive, ep.min_open.unwrap_or(1))))
        .clone();
    let mut set = tokio::task::JoinSet::new();
    let send = |set: &mut tokio::task::JoinSet<_>, item: PendingItem| {
        let (d, store, ep, target) = (d.clone(), store.clone(), ep.clone(), target.clone());
        let gate = gate.clone();
        set.spawn(async move {
            let permit = gate.open().await;
            // The client measures the call into `meter`; the outcome is only
            // known here, after the write — so the log line is written where
            // both meet, below. No model call = nothing measured = no line.
            let meter = Meter::new();
            let result = run_one(&d, &store, stage, &ep, &target, &item, &meter).await;
            // 429 or 503: the server is up and full. Nothing is wrong with
            // the image. This slot rests for as long as the server asked
            // (`Retry-After`), and the image is asked for on the next pass.
            let meta = meter.take();
            let status = meta.as_ref().and_then(|m| m.status);
            let busy = ep.adaptive && result.is_err() && matches!(status, Some(429 | 503));
            if busy {
                let rest = meta
                    .as_ref()
                    .and_then(|m| m.retry_after_secs)
                    .map(|s| Duration::from_secs(s.min(super::flow::LONGEST_REST.as_secs())))
                    .unwrap_or(super::flow::BUSY_REST);
                tokio::time::sleep(rest).await;
                permit.busy();
            } else {
                permit.answered();
            }
            (item, result, meta, busy)
        });
    };
    for item in work {
        flying.insert(item.id.clone());
        send(&mut set, item);
    }
    while let Some(joined) = set.join_next().await {
        // An adaptive stage keeps its line of waiting images topped up, so
        // a free slot never waits for the slowest call of a batch to end.
        // Every `REFILL_FOR` it looks at the other stores: if one has work
        // for this stage it stops topping up and lets the line run out, which
        // gives that store its turn. Letting the line run out leaves slots
        // empty while the slowest call ends, so it is done only then.
        // A store in `enrich_priority` gives its turn only to another
        // listed store; an unlisted one also looks every `PRIORITY_LOOK`
        // for a listed store with work, and gives it the turn at once.
        if ep.adaptive && !stopped && !priority && !listed.is_empty() && looked.elapsed() >= PRIORITY_LOOK {
            looked = Instant::now();
            if any_waiting(&d, &listed, stage, &ep, link).await {
                stopped = true;
            }
        }
        if ep.adaptive && !stopped && started.elapsed() >= REFILL_FOR {
            let others: Vec<Arc<StoreHandle>> = if priority {
                listed.clone()
            } else {
                d.stores.iter().filter(|o| o.entry.id != store.entry.id).cloned().collect()
            };
            if any_waiting(&d, &others, stage, &ep, link).await {
                stopped = true;
            } else {
                started = Instant::now();
            }
        }
        // The line is kept at least twice as long as the gate's limit, so
        // the gate can always be filled and its rate measured.
        let low = (gate.limit() * 2).max(BATCH / 2);
        if ep.adaptive && !stopped && set.len() < low {
            match next_work(&d, &store, stage, &ep, link, &flying, low * 2 - set.len()).await {
                Ok(more) => {
                    for item in more {
                        flying.insert(item.id.clone());
                        send(&mut set, item);
                    }
                }
                Err(e) => tracing::error!(store = %store.entry.id, stage, "pending list: {e:#}"),
            }
        }
        let (item, result, meta, busy) = match joined {
            Ok(x) => x,
            Err(e) => {
                tracing::error!(stage, "stage task join: {e}");
                continue;
            }
        };
        // One line in the model-call log per call that reached the client.
        let log_call = |outcome: &str, error: Option<&str>| {
            if let Some(m) = &meta {
                let now = super::telemetry::now_secs();
                // A busy answer is the server working, not a call that
                // failed: it shows as the last answer and is not counted.
                if outcome != "busy" {
                    d.telemetry.record(stage, outcome == "recorded", m.latency_ms, now);
                }
                let answered = matches!(m.status, Some(s) if (200..300).contains(&s));
                let detail = match m.status {
                    Some(s) => format!("{stage}: {s}"),
                    None => format!("{stage}: no answer"),
                };
                d.telemetry.upstream(answered, &detail, now);
                d.calls.record(&CallLine {
                    time: CallLine::now(),
                    store: &store.entry.id,
                    id: &item.id,
                    stage,
                    model: &ep.model,
                    url: &m.url,
                    request_bytes: m.request_bytes,
                    status: m.status,
                    latency_ms: m.latency_ms,
                    response_bytes: m.response_bytes,
                    outcome,
                    error,
                    finish_reason: m.finish_reason.as_deref(),
                    prompt_tokens: m.prompt_tokens,
                    completion_tokens: m.completion_tokens,
                });
            }
        };
        flying.remove(&item.id);
        if busy {
            log_call("busy", None);
            tracing::debug!(store = %store.entry.id, id = %item.id, stage, "server busy; asking again");
            continue;
        }
        match result {
            Ok(()) => {
                d.clear_attempt(&store.entry.id, &item.id, stage);
                crate::locked(&d.stage_strikes).remove(stage);
                recorded += 1;
                log_call("recorded", None);
                tracing::info!(store = %store.entry.id, id = %item.id, stage, model = %ep.label(), "recorded");
            }
            Err(e) => {
                let (msg, terminal) = match e.downcast_ref::<CallError>() {
                    Some(CallError::Terminal(m)) => (m.clone(), true),
                    Some(CallError::Transient(m)) => (m.clone(), false),
                    None => (format!("{e:#}"), false),
                };
                tracing::warn!(store = %store.entry.id, id = %item.id, stage, terminal, "stage failed: {msg}");
                // A terminal answer is a fact about the image, and the
                // server that gave it is serving: the next outage starts
                // from the shortest hold again.
                if terminal {
                    crate::locked(&d.stage_strikes).remove(stage);
                }
                // Could not connect at all: the SERVER is down, not the
                // image. Hold the address and drop the rest of this batch. A
                // call that connected and was then cut off or ran out of
                // time fails only itself: a large upload over a slow link
                // does that while the server serves every other call.
                let unreachable = !terminal && msg.contains(super::client::CANNOT_CONNECT);
                // The server answered, but cannot serve: 5xx, or 429 on a
                // stage that does not pace itself. The next image would get
                // the same answer, so the stage holds as if the server were
                // down.
                let status = meta.as_ref().and_then(|m| m.status);
                let cannot_serve = !terminal && matches!(status, Some(s) if s >= 500 || s == 429);
                let server_down = unreachable || cannot_serve;
                let quota = !terminal && msg.contains("402 quota exceeded");
                let refused = !terminal && msg.contains(super::client::CALLER_REFUSED);
                let wrong_model = !terminal && msg.starts_with(WRONG_MODEL);
                let outcome = if terminal {
                    "terminal"
                } else if wrong_model {
                    "wrong-model"
                } else if quota {
                    "quota"
                } else if refused {
                    "refused"
                } else if unreachable {
                    "unreachable"
                } else if cannot_serve {
                    "unavailable"
                } else {
                    "transient"
                };
                log_call(outcome, Some(&msg));
                if wrong_model {
                    tracing::warn!(stage, url = %target.url, "{msg} — holding the stage for {}s", QUOTA_HOLD.as_secs());
                }
                d.record_attempt(&store.entry.id, &item.id, stage, msg, terminal);
                if wrong_model {
                    crate::locked(&d.stage_hold)
                        .insert(stage.to_string(), Instant::now() + QUOTA_HOLD);
                    stopped = true;
                    set.abort_all();
                } else if quota {
                    crate::locked(&d.stage_hold)
                        .insert(stage.to_string(), Instant::now() + QUOTA_HOLD);
                    tracing::warn!(stage, url = %target.url, "provider account out of credit — holding the stage for {}s; add credits at the provider", QUOTA_HOLD.as_secs());
                    stopped = true;
                    set.abort_all();
                } else if refused {
                    crate::locked(&d.stage_hold)
                        .insert(stage.to_string(), Instant::now() + REFUSED_HOLD);
                    tracing::warn!(stage, url = %target.url, "the server refuses pand's calls — holding the stage for {}s", REFUSED_HOLD.as_secs());
                    stopped = true;
                    set.abort_all();
                } else if server_down {
                    let strikes = {
                        let mut s = crate::locked(&d.stage_strikes);
                        let n = s.entry(stage.to_string()).or_insert(0);
                        *n = n.saturating_add(1);
                        *n
                    };
                    let hold = server_down_hold(strikes, meta.as_ref().and_then(|m| m.retry_after_secs));
                    crate::locked(&d.stage_hold).insert(stage.to_string(), Instant::now() + hold);
                    let what = if unreachable { "endpoint unreachable" } else { "endpoint cannot serve" };
                    tracing::warn!(stage, url = %target.url, strikes, "{what} — holding the stage for {}s, waiting", hold.as_secs());
                    stopped = true;
                    set.abort_all();
                }
            }
        }
    }
    Ok(recorded)
}

/// Whether any of `stores` has an image waiting for `stage` now: not
/// held after a failure, and with whatever the stage waits for in place.
async fn any_waiting(
    d: &Arc<Daemon>,
    stores: &[Arc<StoreHandle>],
    stage: &'static str,
    ep: &super::config::ModelEndpoint,
    link: &'static str,
) -> bool {
    let none = std::collections::HashSet::new();
    for s in stores {
        match next_work(d, s, stage, ep, link, &none, 1).await {
            Ok(w) if !w.is_empty() => return true,
            Ok(_) => {}
            Err(e) => tracing::error!(store = %s.entry.id, stage, "pending list: {e:#}"),
        }
    }
    false
}

/// Up to `want` pending images for one stage of one store, newest first,
/// leaving out any already sent (`flying`) and any waiting out a failure.
async fn next_work(
    d: &Arc<Daemon>,
    store: &Arc<StoreHandle>,
    stage: &'static str,
    ep: &super::config::ModelEndpoint,
    link: &'static str,
    flying: &std::collections::HashSet<String>,
    want: usize,
) -> Result<Vec<PendingItem>> {
    // Ask for as many more as are on hold or in flight, so they can never
    // fill the answer and hide the images behind them.
    let held = d.holding_count(&store.entry.id, stage);
    let pending: Vec<PendingItem> = {
        let s = store.clone();
        let model = ep.label();
        let since = d.cfg.backfill_since.clone();
        let gate = gate_for(stage, link, &d.cfg);
        let ask = held + flying.len() + want;
        tokio::task::spawn_blocking(move || {
            s.pan.pending_for_gated(link, &model, gate, ask, since.as_deref())
        })
        .await??
    };
    Ok(pending
        .into_iter()
        .filter(|p| !flying.contains(&p.id))
        .filter(|p| d.holding(&store.entry.id, &p.id, stage).is_none())
        .take(want)
        .collect())
}

async fn run_one(
    d: &Daemon,
    store: &Arc<StoreHandle>,
    stage: &str,
    ep: &super::config::ModelEndpoint,
    t: &super::config::Target,
    item: &PendingItem,
    meter: &Meter,
) -> Result<()> {
    // pand is the one thing allowed to read the media file.
    let abs = store.pan.layout.abs(&item.media_path);
    let bytes = tokio::fs::read(&abs)
        .await
        .with_context(|| format!("read {}", abs.display()))?;
    let media_type = if item.media_type.is_empty() {
        "image/png"
    } else {
        &item.media_type
    };
    // Pose, segment, depth and face get a same-size JPEG copy of the pixels, not
    // the stored PNG: a fifth of the bytes on an upload link that is the cap
    // on every perception pass, and the same pixel space for the geometry
    // that comes back (`wire.rs`). Embed keeps the
    // stored bytes so every vector is one recipe; caption makes its own copy.
    let (bytes, media_type): (Vec<u8>, &str) =
        if matches!(stage, STAGE_POSE | STAGE_SEGMENT | STAGE_DEPTH | STAGE_FACE | STAGE_AFFECT | STAGE_TEXT) {
            let w = tokio::task::spawn_blocking(move || crate::wire::percept_copy(&bytes)).await??;
            (w.bytes, w.media_type)
        } else {
            (bytes, media_type)
        };

    match stage {
        STAGE_EMBED | STAGE_EMBED_8B => {
            // The embedding is multimodal: the image AND what the caption
            // stage said about it, embedded together as one vector. The text
            // is the two captions, nothing else; `embedding_text` says why
            // the render request, the scene fields and the scores stay out. The whole XMP packet as raw markup
            // is not sent: most of it says nothing about the picture.
            let text = {
                let s = store.clone();
                let id = item.id.clone();
                tokio::task::spawn_blocking(move || s.pan.embedding_text(&id)).await??
            };
            d.counters
                .model_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let r = d.client.embed(t, &bytes, media_type, &text, meter).await?;
            let s = store.clone();
            let id = item.id.clone();
            let model = ep.label();
            // The first embed route answers for more than one build of its
            // model and all share one index (per goodlux), so its name is
            // not checked. A second embedder is one model and one space.
            if stage == STAGE_EMBED_8B {
                same_model(&r.extra, &model)?;
            }
            tokio::task::spawn_blocking(move || -> Result<()> {
                // A vector made before the stage's `redo_before` is replaced,
                // not added to: the old one goes only now that the new one
                // is in hand, so the image stays searchable until then.
                if s.pan.redo_due("vectorData", &model, &id)? {
                    s.pan.forget_enrichment_of(&id, "vectorData", Some(&model))?;
                }
                // One index per embedding model: the model name IS the index
                // name, so a second embedder never lands in the first one's
                // space and search defaults to whatever pand embeds with.
                // Everything the server said besides the vector rides along:
                // its HF model id, precision, provider … (some servers' answers
                // label themselves). precision/provider land on the record.
                s.pan
                    .write_embedding(&id, &model, &model, &r.vector, &r.extra)
                    .map(|_| ())
            })
            .await??;
        }
        STAGE_DINO | STAGE_SIGLIP | STAGE_IQA => {
            // Pixels only, the stored bytes as they are: the server resizes
            // to its model's one recipe (for DINO the model name spells it
            // out: short side 512, aspect kept, long side at most 1024,
            // never cropped). What else the server answers (the quality
            // score, the resize it applied) is kept whole beside the record.
            d.counters
                .model_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let r = d.client.dino(t, &bytes, media_type, meter).await?;
            let model = ep.label();
            same_model(&r.extra, &model)?;
            let s = store.clone();
            let id = item.id.clone();
            tokio::task::spawn_blocking(move || -> Result<()> {
                s.pan
                    .write_embedding(&id, &model, &model, &r.vector, &r.extra)
                    .map(|_| ())
            })
            .await??;
        }
        STAGE_CAPTION => {
            // `/percept/vlm` : image + prompt → text. The
            // prompt is config and required — Pan supplies it, the server never
            // does; the model recorded is the one the SERVER
            // names in its answer, falling back to config only if it is silent.
            let Some(prompt) = ep.prompt.as_deref().filter(|p| !p.trim().is_empty()) else {
                return Err(CallError::Terminal(format!(
                    "caption stage {} has no `prompt` in config; nothing was sent",
                    ep.url
                ))
                .into());
            };
            // The caption provider gets PIXELS ONLY: a same-size, high-quality
            // JPEG re-encoded from the stored image, so neither a generator's
            // embedded metadata nor Pan's own XMP reaches a third-party model
            // (see `wire.rs`). This is Pan's job, not the server's.
            let wire = {
                let b = bytes.clone();
                tokio::task::spawn_blocking(move || crate::wire::caption_copy(&b)).await??
            };
            d.counters
                .model_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let r = d
                .client
                .vlm(
                    t,
                    &ep.model,
                    &wire.bytes,
                    wire.media_type,
                    prompt,
                    ep.extra_body.as_ref(),
                    meter,
                )
                .await?;
            if r.text.trim().is_empty() {
                return Err(CallError::Transient("no caption text returned".into()).into());
            }
            // An answer pand cannot read leaves the image pending, to be asked
            // again on the next pass. It is not marked failed for good: a
            // bad answer rarely means the prompt and the ontology disagree
            // (a setup fault that would repeat); a model has a bad moment on
            // one image and the next run is fine.
            let mut perception = crate::Perception::parse(&r.text).map_err(|e| {
                CallError::Transient(caption_failure_message(
                    &e,
                    r.finish_reason.as_deref(),
                    r.prompt_tokens,
                    r.completion_tokens,
                    &r.text,
                ))
            })?;
            if !perception.dropped_keys.is_empty() {
                tracing::warn!(
                    store = %store.entry.id,
                    id = %item.id,
                    model = %ep.label(),
                    "caption answer had keys pan.ttl does not declare; dropped, the rest stored: {}",
                    perception.dropped_keys.join(", ")
                );
            }
            // Which prompt asked for this answer, recorded on the object and
            // on the Caption record.
            perception.prompt_path = ep.prompt_path.clone().unwrap_or_default();
            let s = store.clone();
            let id = item.id.clone();
            // The name is what gets recorded. The server answers with its own
            // string (`qwen/qwen3.8-27b`); that is the request's business, not
            // a second name for the model. A mismatch is
            // worth knowing about, so it is logged, not written down.
            let model = ep.label();
            let text = r.text.clone();
            tokio::task::spawn_blocking(move || {
                write_perception(&s, &id, &model, &text, &perception)
            })
            .await??;
        }
        STAGE_POSE => {
            d.counters
                .model_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let r = d.client.pose(t, &bytes, media_type, meter).await?;
            if r.keypoints.is_empty() {
                // Nobody found (`pose_from` has already turned an answer
                // with no keypoints field into a failure). Record a
                // zero-count run so the image is not asked again.
                let s = store.clone();
                let id = item.id.clone();
                let model = ep.label();
                tokio::task::spawn_blocking(move || {
                    s.pan
                        .write_enrichment(&id, "pose", "poseData", &model, &[], Default::default())
                        .map(|_| ())
                })
                .await??;
                return Ok(());
            }
            let overlay = r.skeleton_png()?;
            let s = store.clone();
            let id = item.id.clone();
            let model = ep.label();
            tokio::task::spawn_blocking(move || -> Result<()> {
                let mut overlay_rel: Option<String> = None;
                if let Some(png) = overlay {
                    let rel = s.pan.enrichment_file(&id, STAGE_POSE, &model, "png")?;
                    let abs = s.pan.layout.abs(&rel);
                    if let Some(p) = abs.parent() {
                        std::fs::create_dir_all(p)?;
                    }
                    crate::write_atomic(&abs, &png)?;
                    overlay_rel = Some(rel);
                }
                let records: Vec<EnrichmentRecord> = r
                    .keypoints
                    .iter()
                    .map(|person| {
                        let mut rec = EnrichmentRecord::new(gen_pan_id(), "Pose", &model)
                            .field("keypoints", client::keypoints_literal(person));
                        if let Some(o) = &overlay_rel {
                            rec = rec.field("overlayPath", o);
                        }
                        rec
                    })
                    .collect();
                s.pan.write_enrichment(
                    &id,
                    "pose",
                    "poseData",
                    &model,
                    &records,
                    Default::default(),
                )?;
                Ok(())
            })
            .await??;
        }
        STAGE_SEGMENT => {
            // What this stage grounds: the nouns the caption model listed,
            // plus the nouns the config says to ask for every time. A
            // caption that never says "person" would otherwise leave a
            // photograph of people with no person region; person and face
            // are found because Pan asked for them.
            let mut prompts = store.pan.scene_objects_of(&item.id)?;
            for noun in &ep.always {
                if !prompts.iter().any(|p| p == noun) {
                    prompts.push(noun.clone());
                }
            }
            let s = store.clone();
            let id = item.id.clone();
            let model = ep.label();
            if prompts.is_empty() {
                tokio::task::spawn_blocking(move || {
                    s.pan
                        .write_enrichment(
                            &id,
                            STAGE_SEGMENT,
                            "regionData",
                            &model,
                            &[],
                            Default::default(),
                        )
                        .map(|_| ())
                })
                .await??;
                return Ok(());
            }
            d.counters
                .model_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            // What Pan is about to ask for, kept so the answer can be read
            // against it.
            let request = crate::enrich::SegmentRequest {
                nouns: prompts.join(","),
                min_confidence: ep.min_confidence,
                polygon_verts: ep.polygon_verts,
            };
            let (regions, raw) = d
                .client
                .segment(t, &bytes, media_type, &request, meter)
                .await?;
            tokio::task::spawn_blocking(move || -> Result<()> {
                let records: Vec<EnrichmentRecord> = regions
                    .iter()
                    .map(|r| {
                        let mut rec = EnrichmentRecord::new(gen_pan_id(), "Region", &model)
                            .field("descriptor", &r.prompt)
                            .field("score", format!("{:.4}", r.score));
                        if r.bbox.len() == 4 {
                            rec = rec.field(
                                "bbox",
                                format!("{},{},{},{}", r.bbox[0], r.bbox[1], r.bbox[2], r.bbox[3]),
                            );
                        }
                        if let Some(p) = &r.polygon {
                            if !p.is_empty() {
                                rec = rec.field("polygon", p);
                            }
                        }
                        rec
                    })
                    .collect();
                // Everything the server said, verbatim, beside the record,
                // and named on the reference as pan:modelReplyPath so the
                // graph knows the file exists.
                let answer_rel = s.pan.enrichment_file(&id, STAGE_SEGMENT, &model, "json")?;
                let side = s.pan.layout.abs(&answer_rel);
                if let Some(parent) = side.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                crate::write_atomic(&side, serde_json::to_string_pretty(&raw)?.as_bytes())?;
                s.pan.write_enrichment(
                    &id,
                    STAGE_SEGMENT,
                    "regionData",
                    &model,
                    &records,
                    crate::RecordFile::default()
                        .with_model_reply(&answer_rel)
                        .with_request(&request),
                )?;
                Ok(())
            })
            .await??;
        }
        STAGE_DEPTH => {
            // One map per image, always: there is no "found nothing" for
            // depth, so an empty answer is the node failing, and the image
            // stays pending (transient) rather than being retired.
            d.counters
                .model_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let answer = d.client.depth(t, &bytes, media_type, meter).await?;
            if answer.is_empty() {
                return Err(
                    CallError::Transient("depth: node answered without a map".into()).into(),
                );
            }
            let s = store.clone();
            let id = item.id.clone();
            let model = ep.label();
            tokio::task::spawn_blocking(move || {
                s.pan.write_depth(&id, &model, &answer).map(|_| ())
            })
            .await??;
        }
        STAGE_FACE => {
            // Every face in the image, or none: an empty list is a finding
            // and lands as a reference with no records. An answer with no
            // list at all is the node failing; the image stays pending.
            d.counters
                .model_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (answer, raw) = d.client.face(t, &bytes, media_type, meter).await?;
            if answer.is_empty() {
                return Err(CallError::Transient(
                    "face: node answered without a faces list".into(),
                )
                .into());
            }
            let s = store.clone();
            let id = item.id.clone();
            let model = ep.label();
            tokio::task::spawn_blocking(move || {
                s.pan.write_face(&id, &model, &answer, &raw).map(|_| ())
            })
            .await??;
        }
        STAGE_TEXT => {
            // Every line, or none: an empty list is a finding and lands as a
            // reference with no records. An answer with no list at all is
            // the node failing; the image stays pending.
            d.counters
                .model_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let (answer, raw) = d.client.text(t, &bytes, media_type, meter).await?;
            let s = store.clone();
            let id = item.id.clone();
            let model = ep.label();
            tokio::task::spawn_blocking(move || s.pan.write_text(&id, &model, &answer, &raw).map(|_| ()))
                .await??;
        }
        STAGE_VIDEO => {
            d.counters
                .model_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let answer = d.client.video_embed(t, &bytes, media_type, meter).await?;
            let v: Vec<f32> = answer["vector"]
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_f64()).map(|x| x as f32).collect())
                .unwrap_or_default();
            if let Some(dim) = answer.get("dim").and_then(|x| x.as_u64()) {
                if dim as usize != v.len() {
                    return Err(CallError::Transient(format!("video-embed: dim says {dim}, vector has {}", v.len())).into());
                }
            }
            // Everything the server said but the vector, kept beside the
            // record: frames, frame times, duration, truncated, and so on.
            let mut details = serde_json::Map::new();
            if let Some(o) = answer.as_object() {
                for (k, x) in o {
                    if k != "vector" {
                        details.insert(k.clone(), x.clone());
                    }
                }
            }
            let (s, id, model) = (store.clone(), item.id.clone(), ep.label());
            tokio::task::spawn_blocking(move || s.pan.write_embedding(&id, &model, &model, &v, &details).map(|_| ()))
                .await??;
        }
        STAGE_COLOR => {
            let (s, id, seg) = (store.clone(), item.id.clone(), model_of(d, STAGE_SEGMENT)?);
            tokio::task::spawn_blocking(move || s.pan.run_color_light(&id, &bytes, &seg)).await??;
        }
        STAGE_GEO => {
            let (s, id) = (store.clone(), item.id.clone());
            let (pose, face, depth, seg) = (
                model_of(d, STAGE_POSE)?,
                model_of(d, STAGE_FACE)?,
                model_of(d, STAGE_DEPTH)?,
                model_of(d, STAGE_SEGMENT)?,
            );
            tokio::task::spawn_blocking(move || s.pan.run_pose_geo(&id, &bytes, &pose, &face, &depth, &seg))
                .await??;
        }
        STAGE_FACE_PRIMARY => {
            let (s, id, face, model) = (store.clone(), item.id.clone(), model_of(d, STAGE_FACE)?, ep.label());
            tokio::task::spawn_blocking(move || s.pan.run_face_primary(&id, &face, &model)).await??;
        }
        STAGE_AFFECT => {
            // Only an image the face stage found a face in is sent; the
            // rest are recorded as having nothing, with no call.
            let model = ep.label();
            let face = model_of(d, STAGE_FACE)?;
            let found = {
                let (s, id, face) = (store.clone(), item.id.clone(), face.clone());
                tokio::task::spawn_blocking(move || s.pan.records_of(&id, crate::face::REF_LOCAL, &face)).await??
            };
            if found.is_empty() {
                let (s, id) = (store.clone(), item.id.clone());
                tokio::task::spawn_blocking(move || s.pan.write_no_vector(&id, &model)).await??;
                return Ok(());
            }
            d.counters
                .model_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            let answer = d.client.face_affect(t, &bytes, media_type, meter).await?;
            let said = answer.get("affect_model").and_then(|m| m.as_str()).unwrap_or("none");
            if said != crate::signals::AFFECT_MODEL {
                return Err(CallError::Transient(format!(
                    "{WRONG_MODEL} {said} for affect, {model} is built on {}; nothing written",
                    crate::signals::AFFECT_MODEL
                ))
                .into());
            }
            let read = crate::signals::affect_vector(&answer)
                .map_err(|e| CallError::Transient(format!("face affect answer: {e:#}")))?;
            let (s, id) = (store.clone(), item.id.clone());
            tokio::task::spawn_blocking(move || -> Result<()> {
                match read {
                    Some((v, summary)) => {
                        let mut details = serde_json::Map::new();
                        details.insert("model".into(), model.clone().into());
                        for k in ["precision", "provider"] {
                            if let Some(x) = answer.get(k) {
                                details.insert(k.into(), x.clone());
                            }
                        }
                        details.insert("face".into(), face.into());
                        details.insert("reading".into(), summary);
                        s.pan.write_embedding(&id, &model, &model, &v, &details).map(|_| ())
                    }
                    None => s.pan.write_no_vector(&id, &model).map(|_| ()),
                }
            })
            .await??;
        }
        other => return Err(anyhow!("stage {other} is not runnable")),
    }
    Ok(())
}

/// The model's whole answer goes into the Caption record verbatim (save
/// everything); the parsed fields go onto the object.
fn write_perception(
    s: &StoreHandle,
    id: &str,
    model: &str,
    raw: &str,
    p: &crate::Perception,
) -> Result<()> {
    // The prompt that asked for this answer rides on the record as well as on
    // the object: a second captioning model, or the same
    // one with a different prompt, is a second record naming its own prompt.
    let mut rec = EnrichmentRecord::new(gen_pan_id(), "Caption", model).field("text", raw);
    if !p.prompt_path.trim().is_empty() {
        rec = rec.field("modelPromptPath", &p.prompt_path);
    }
    s.pan.write_enrichment(
        id,
        "caption",
        "captionData",
        model,
        std::slice::from_ref(&rec),
        Default::default(),
    )?;
    s.pan.set_perception(id, p)
}

/// The `stage failed: caption answer: …` text when the model's reply did not
/// parse: the parser's own words, then what the server said about the reply
/// (why it stopped, how many tokens in and out) and the first 200 characters
/// of the content. Needed because: `length` means the 2048
/// token window ran out; `stop` with prose means sampling wandered.
fn caption_failure_message(
    parse_error: &str,
    finish_reason: Option<&str>,
    prompt_tokens: Option<u64>,
    completion_tokens: Option<u64>,
    content: &str,
) -> String {
    let opt_s = |v: Option<&str>| v.unwrap_or("none").to_string();
    let opt_n = |v: Option<u64>| v.map_or_else(|| "none".to_string(), |n| n.to_string());
    let head: String = content.chars().take(200).collect();
    format!(
        "caption answer: {parse_error} (finish_reason={}, prompt_tokens={}, completion_tokens={}, content[..200]={head:?})",
        opt_s(finish_reason),
        opt_n(prompt_tokens),
        opt_n(completion_tokens),
    )
}

#[cfg(test)]
mod caption_failure_tests {
    use super::caption_failure_message;

    #[test]
    fn a_cut_off_answer_names_the_window_and_shows_the_head() {
        let prose = "The image shows a woman standing on a cliff at dusk, her coat ".repeat(6);
        let e = crate::Perception::parse(&prose).unwrap_err();
        assert_eq!(e, "answer has no JSON object");
        let msg = caption_failure_message(&e, Some("length"), Some(1811), Some(237), &prose);
        assert!(
            msg.starts_with("caption answer: answer has no JSON object ("),
            "{msg}"
        );
        assert!(msg.contains("finish_reason=length"), "{msg}");
        assert!(msg.contains("prompt_tokens=1811"), "{msg}");
        assert!(msg.contains("completion_tokens=237"), "{msg}");
        let head: String = prose.chars().take(200).collect();
        assert!(msg.contains(&format!("content[..200]={head:?}")), "{msg}");
        assert!(
            !msg.contains(&prose),
            "only the first 200 characters ride in the message"
        );
    }

    #[test]
    fn missing_usage_says_none_not_zero() {
        let msg = caption_failure_message("answer is not a JSON object", None, None, None, "[]");
        assert!(
            msg.contains("finish_reason=none, prompt_tokens=none, completion_tokens=none"),
            "{msg}"
        );
    }
}

#[cfg(test)]
mod tests {
    #[test]
    fn a_server_that_stays_down_is_asked_less_and_less_often() {
        use super::server_down_hold as hold;
        use std::time::Duration;
        assert_eq!(hold(1, None), Duration::from_secs(5));
        assert_eq!(hold(2, None), Duration::from_secs(10));
        assert_eq!(hold(4, None), Duration::from_secs(40));
        assert_eq!(hold(7, None), Duration::from_secs(300));
        assert_eq!(hold(1000, None), Duration::from_secs(300));
        // Retry-After is the least the stage waits, and never less than
        // the doubling.
        assert_eq!(hold(3, Some(30)), Duration::from_secs(30));
        assert_eq!(hold(1, Some(0)), Duration::from_secs(5));
        assert_eq!(hold(5, Some(0)), Duration::from_secs(80));
        assert_eq!(hold(5, Some(2)), Duration::from_secs(80));
        assert_eq!(hold(1, Some(99_999)), Duration::from_secs(300));
    }

    use super::*;

    fn answer(model: &str) -> serde_json::Map<String, serde_json::Value> {
        serde_json::json!({ "model": model }).as_object().unwrap().clone()
    }

    #[test]
    fn an_answer_is_taken_only_from_the_model_config_names() {
        // The provider's full id is the same model as its label.
        assert!(same_model(&answer("google/siglip2-so400m-patch14-384"), "siglip2-so400m-patch14-384").is_ok());
        assert!(same_model(&answer("dinov3-vith16plus-s512-clsmean"), "dinov3-vith16plus-s512-clsmean").is_ok());
        // Another model is refused, and nothing is written.
        let e = same_model(&answer("Qwen/Qwen3-VL-Embedding-2B"), "qwen3-vl-embedding-8b")
            .unwrap_err()
            .to_string();
        assert!(e.contains(WRONG_MODEL), "{e}");
        // A server that names no model is taken at config's word.
        assert!(same_model(&serde_json::Map::new(), "topiq-nr").is_ok());
    }

    #[test]
    fn every_stage_has_a_reference_and_the_new_vector_stages_write_vector_data() {
        for stage in STAGES {
            assert!(link_for(stage).is_some(), "{stage}");
        }
        for stage in [STAGE_EMBED_8B, STAGE_SIGLIP, STAGE_IQA] {
            assert_eq!(link_for(stage), Some("vectorData"));
            assert!(!computed(stage) && needs(stage).is_empty());
        }
    }
}
