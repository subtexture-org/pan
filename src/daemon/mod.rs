//! pand — the one daemon per machine that owns every Pan store on it.
//!
//! What pand is: the only process that touches a store's
//! filesystem or writes its graph; the single funnel through which model
//! calls leave the machine; and the thing that keeps filesystem and graph in
//! step in small atomic steps — never a pull-down-and-rewalk. `pan` (the CLI)
//! and other services are clients of pand; other tools read the stores.
//!
//! An image does not exist in the system until pand has committed its graph
//! node. Everything after that — thumbnail is part of ingest; embedding,
//! caption, pose, regions are STAGES — is found by asking the graph what is
//! missing, done, and recorded, one image at a time.

pub mod access;
pub mod calllog;
pub mod client;
pub mod service_token;
pub mod config;
pub mod flow;
pub mod telemetry;
pub mod http;
pub mod identity;
pub mod registry;
pub mod stages;

use anyhow::{anyhow, Context, Result};
use std::collections::HashMap;
use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use crate::instance::{self, InstanceFacts};
use crate::Pan;
use config::DaemonConfig;
use registry::StoreEntry;

/// One managed store: its registry entry and the open store.
pub struct StoreHandle {
    pub entry: StoreEntry,
    pub pan: Pan,
    /// Turns for the SPARQL a client sends this store (`/pan/query`,
    /// `/sparql`): at most [`QUERIES_AT_ONCE`] run together, the rest wait.
    pub queries: Arc<tokio::sync::Semaphore>,
}

/// How many client SPARQL queries one store runs at once. A query over a
/// large store holds its whole result in memory while it is answered, so
/// a client firing several at a time multiplies that; past this they queue.
pub const QUERIES_AT_ONCE: usize = 2;

/// Why a stage did not complete for one image, remembered so the next pass
/// does not hammer the same failure. In memory only: a restart forgets it,
/// which is the retry you want after fixing the cause. The GRAPH holds what
/// succeeded; this holds only what to wait on.
#[derive(Debug, Clone)]
pub struct Attempt {
    pub at: Instant,
    pub error: String,
    pub terminal: bool,
}

pub const TRANSIENT_BACKOFF: Duration = Duration::from_secs(600);

pub struct Daemon {
    pub cfg: DaemonConfig,
    pub stores: Vec<Arc<StoreHandle>>,
    pub default_id: String,
    pub client: client::ModelClient,
    /// (store id, media id, stage) → last failed attempt.
    pub attempts: Mutex<HashMap<(String, String, String), Attempt>>,
    pub started: Instant,
    /// The same moment on the wall clock, for `startedAt` in a health answer.
    pub started_at: chrono::DateTime<chrono::Utc>,
    /// Model calls of the last two hours, for a health answer.
    pub telemetry: telemetry::Telemetry,
    /// The auth mode in force, re-read from the shared configuration every
    /// few seconds.
    pub mode: access::ModeCache,
    /// Since this process started — what `pand status` reports, so anyone
    /// can see at a glance whether the thing that makes model calls is
    /// making them.
    pub counters: Counters,
    /// store id → when its counts were last computed, and what they were.
    /// A health check answers from here while the entry is under a minute
    /// old (issue #71: the count queries take seconds on a large store).
    pub counts_cache: Mutex<HashMap<String, (Instant, crate::StoreCounts)>>,
    /// stage name → until when the WHOLE stage is held. Set when a call fails
    /// before reaching the model (connection refused/reset/timeout) or the
    /// server answers that it cannot serve (5xx, 429): walking the rest of
    /// the batch would only fail the same way, image after image. One try
    /// per stage per hold, then the batch resumes.
    pub stage_hold: Mutex<HashMap<String, Instant>>,
    /// stage name → how many holds in a row that stage has had with no
    /// call recorded in between. Each one waits twice as long as the last,
    /// up to a ceiling; a recorded call clears it.
    pub stage_strikes: Mutex<HashMap<String, u32>>,
    /// stage name → how many requests that stage may have open, kept for
    /// the life of the process so what a stage learned outlasts one pass.
    pub gates: Mutex<HashMap<String, Arc<flow::Gate>>>,
    /// One JSON line per model call, by day, beside the config; pruned by
    /// `log_keep_days`. Metadata only — see `calllog.rs`.
    pub calls: calllog::CallLog,
}

#[derive(Default)]
pub struct Counters {
    pub images_stored: std::sync::atomic::AtomicU64,
    pub model_calls: std::sync::atomic::AtomicU64,
}

impl Daemon {
    pub fn open(cfg: DaemonConfig) -> Result<Self> {
        let entries = registry::resolve_all(&cfg.stores)?;
        // The Instance's id is the filepath to the instance: the storage
        // root the daemon runs over. With no media_volume
        // there is no single media root, so the daemon's own
        // directory (where its config, logs and ontology live) is the root.
        let instance = InstanceFacts {
            root: instance::instance_root(&cfg),
            base_url: cfg.base_url(),
            listen_port: cfg.port,
        };
        // Each stage's `redo_before`, as (reference, model, instant).
        let redo: Vec<(String, String, String)> = cfg
            .models
            .iter()
            .filter_map(|(stage, m)| {
                let t = m.redo_before.clone()?;
                Some((stages::link_for(stage)?.to_string(), m.label(), t))
            })
            .collect();
        let mut stores = Vec::with_capacity(entries.len());
        for e in entries {
            if e.is_repo {
                warn_if_not_ignored(&e.declared);
            }
            let media_root = cfg.media_root_for(&e.id);
            let pan = Pan::open_with(&e.root, &e.name, media_root.as_deref())
                .with_context(|| format!("open store {} at {}", e.id, e.root.display()))?;
            pan.set_skip_picked(cfg.enrich_skip_picked);
            pan.set_redo_before(redo.clone())
                .with_context(|| format!("redo_before in store {}", e.id))?;
            // The Instance is whatever pand is running over: every store it
            // opens carries this daemon's pan:Instance node (issue #28).
            pan.declare_instance(&instance, &e.id)
                .with_context(|| format!("declare instance in store {}", e.id))?;
            tracing::info!(id = %e.id, root = %e.root.display(), media = %pan.layout.media_root.display(), instance = %instance.id(), "store open");
            stores.push(Arc::new(StoreHandle {
                entry: e,
                pan,
                queries: Arc::new(tokio::sync::Semaphore::new(QUERIES_AT_ONCE)),
            }));
        }
        let default_id = match &cfg.default {
            Some(p) => stores
                .iter()
                .find(|s| {
                    &s.entry.declared == p
                        || &s.entry.root == p
                        || s.entry.id == p.to_string_lossy()
                })
                .map(|s| s.entry.id.clone())
                .ok_or_else(|| {
                    anyhow!(
                        "default {} is not one of the configured stores",
                        p.display()
                    )
                })?,
            None => stores[0].entry.id.clone(),
        };
        // The log lives beside config.yml, whichever directory that is.
        let config_dir = cfg.path.parent().unwrap_or(Path::new("."));
        let calls = calllog::CallLog::new(config_dir, cfg.log_keep_days);
        // The ontology this binary was built with, for anything else on the
        // machine that wants to read Pan's vocabulary. Machine-wide, not per
        // store. Rewritten every start.
        let ttl = crate::write_ontology_copy(&config_dir.join("ontology"))?;
        tracing::info!(path = %ttl.display(), version = crate::ontology_version(), "ontology written");
        Ok(Daemon {
            calls,
            cfg,
            stores,
            default_id,
            client: client::ModelClient::new(),
            attempts: Mutex::new(HashMap::new()),
            counters: Counters::default(),
            counts_cache: Mutex::new(HashMap::new()),
            stage_hold: Mutex::new(HashMap::new()),
            stage_strikes: Mutex::new(HashMap::new()),
            gates: Mutex::new(HashMap::new()),
            started: Instant::now(),
            started_at: chrono::Utc::now(),
            telemetry: telemetry::Telemetry::default(),
            mode: access::ModeCache::default(),
        })
    }

    /// The store with this id, `org/name` exactly as written
    /// (`mysquad/alice`). Nothing else answers: not the name alone, not
    /// the genesis hash and not any cut of it.
    pub fn store(&self, id: &str) -> Option<Arc<StoreHandle>> {
        self.stores.iter().find(|s| s.entry.id == id).cloned()
    }

    /// The store a request means: the named one, or the default when none is
    /// named. An UNKNOWN name is an error, never a fallback to the default —
    /// a request naming one store must never be answered with another
    /// store's data.
    pub fn store_for(&self, named: Option<&str>) -> Result<Arc<StoreHandle>> {
        match named {
            None | Some("") => self
                .store(&self.default_id)
                .ok_or_else(|| anyhow!("default store missing")),
            Some(name) => self.store(name).ok_or_else(|| {
                let known: Vec<&str> = self.stores.iter().map(|s| s.entry.id.as_str()).collect();
                anyhow!(
                    "there is no store named {name}. A store is named org/store, \
                     for a soul squad/username; the stores here are: {}",
                    known.join(", ")
                )
            }),
        }
    }

    /// Find which store holds a set id of this kind — the same rule as
    /// `locate`: one hit, or an error naming how many.
    pub fn locate_mediaset(&self, kind: &crate::imageset::SetKind, set_id: &str) -> Result<Option<Arc<StoreHandle>>> {
        let mut found: Vec<Arc<StoreHandle>> = Vec::new();
        for s in &self.stores {
            if s.pan.mediaset_subject(kind, set_id)?.is_some() {
                found.push(s.clone());
            }
        }
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.pop()),
            n => Err(anyhow!(
                "{} {set_id} exists in {n} stores — ambiguous", kind.noun
            )),
        }
    }

    pub fn locate_imageset(&self, set_id: &str) -> Result<Option<Arc<StoreHandle>>> {
        self.locate_mediaset(&crate::imageset::IMAGESET, set_id)
    }

    /// Find which store holds a media id (ids are random per store; a hit in
    /// more than one store is reported, not silently first-wins).
    pub fn locate_given(&self, given: &str) -> Result<Option<Arc<StoreHandle>>> {
        let id = crate::bare_id(given);
        let mut found: Vec<Arc<StoreHandle>> = Vec::new();
        for s in &self.stores {
            if let Some(subject) = s.pan.subject_for(&id)? {
                // A full IRI names its store by the root it begins with.
                if given.starts_with("https://") && subject.as_str() != given.trim() {
                    continue;
                }
                found.push(s.clone());
            }
        }
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.pop()),
            n => {
                let names: Vec<&str> = found.iter().map(|s| s.entry.id.as_str()).collect();
                Err(anyhow!(
                    "id {id} exists in {n} stores ({}) — ambiguous; add ?store=<org/name> to say which",
                    names.join(", ")
                ))
            }
        }
    }

    pub fn locate(&self, media_id: &str) -> Result<Option<Arc<StoreHandle>>> {
        let mut found: Vec<Arc<StoreHandle>> = Vec::new();
        for s in &self.stores {
            if s.pan.subject_for(media_id)?.is_some() {
                found.push(s.clone());
            }
        }
        match found.len() {
            0 => Ok(None),
            1 => Ok(found.pop()),
            n => Err(anyhow!("id {media_id} exists in {n} stores — ambiguous")),
        }
    }

    pub fn record_attempt(
        &self,
        store: &str,
        media: &str,
        stage: &str,
        error: String,
        terminal: bool,
    ) {
        let mut a = crate::locked(&self.attempts);
        a.insert(
            (store.to_string(), media.to_string(), stage.to_string()),
            Attempt {
                at: Instant::now(),
                error,
                terminal,
            },
        );
    }

    pub fn clear_attempt(&self, store: &str, media: &str, stage: &str) {
        let mut a = crate::locked(&self.attempts);
        a.remove(&(store.to_string(), media.to_string(), stage.to_string()));
    }

    /// Whether a stage should be skipped for now: any failure still inside
    /// its backoff. Nothing is held for good, not even an image whose
    /// request a server refused outright: a restart should never be what
    /// clears a stuck image.
    /// A refusal waits the same ten minutes as any other failure and is
    /// asked again, so a fixed config or a fixed server clears by itself.
    /// `terminal` still says which kind of failure it was, for the log and
    /// for `pan state`.
    pub fn holding(&self, store: &str, media: &str, stage: &str) -> Option<Attempt> {
        let a = crate::locked(&self.attempts);
        let att = a.get(&(store.to_string(), media.to_string(), stage.to_string()))?;
        if att.at.elapsed() < TRANSIENT_BACKOFF {
            Some(att.clone())
        } else {
            None
        }
    }

    /// How many of one store's images are waiting out a failure at one stage.
    pub fn holding_count(&self, store: &str, stage: &str) -> usize {
        crate::locked(&self.attempts)
            .iter()
            .filter(|((s, _, st), att)| s == store && st == stage && att.at.elapsed() < TRANSIENT_BACKOFF)
            .count()
    }

    pub fn last_attempt(&self, store: &str, media: &str, stage: &str) -> Option<Attempt> {
        let a = crate::locked(&self.attempts);
        a.get(&(store.to_string(), media.to_string(), stage.to_string()))
            .cloned()
    }
}

/// A soul repo's `.pan/_ignore` (the pocket: graph, index, media) must never
/// enter git history. pand does not edit another repo's `.gitignore` (git-lex
/// manages the `.pan/_ignore/` line); it asks git and says so loudly if the
/// answer is no. Asking git — not grepping for a spelling — means any pattern
/// that covers the pocket counts (`.pan/`, `.pan/_ignore/`, a global excludes
/// file, …).
fn warn_if_not_ignored(repo: &Path) {
    let ignored = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["check-ignore", "-q", ".pan/_ignore/oxigraph"])
        .status()
        .map(|s| s.success())
        .unwrap_or(false);
    if !ignored {
        tracing::warn!(
            repo = %repo.display(),
            ".pan/_ignore is not gitignored in this repo — the graph and media would enter git history; run `git lex kit-update` (it adds the `.pan/_ignore/` line)"
        );
    }
}

#[cfg(test)]
mod hold_tests {
    use super::*;

    /// A refusal is held for the backoff and then asked again, with no
    /// restart: the hold depends on when it happened, never on its kind.
    #[test]
    fn a_refused_image_is_asked_again_after_the_backoff_without_a_restart() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pan.yml"), "storage_id: holdtest\n").unwrap();
        let cfg_path = dir.path().join("config.yml");
        std::fs::write(
            &cfg_path,
            format!("stores:\n  - {}\n", dir.path().display()),
        )
        .unwrap();
        let d = Daemon::open(DaemonConfig::load_from(&cfg_path).unwrap()).unwrap();
        d.record_attempt("s", "img", "pose", "422 refused".into(), true);
        assert!(d.holding("s", "img", "pose").is_some(), "held at first");
        // Age the attempt past the backoff.
        {
            let mut a = crate::locked(&d.attempts);
            let att = a
                .get_mut(&("s".to_string(), "img".to_string(), "pose".to_string()))
                .unwrap();
            att.at = Instant::now() - TRANSIENT_BACKOFF - Duration::from_secs(1);
        }
        assert!(
            d.holding("s", "img", "pose").is_none(),
            "a refusal is released after the backoff like any other failure"
        );
        assert!(
            d.last_attempt("s", "img", "pose").unwrap().terminal,
            "and still says what kind of failure it was"
        );
    }
}

#[cfg(test)]
mod name_tests {
    use super::*;

    /// A soul's store answers to its user name and to nothing else: not the
    /// genesis hash, not six characters of it. The
    /// store node in the graph carries the same name.
    #[test]
    fn a_soul_store_answers_to_its_username_and_never_to_its_hash() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("soul");
        std::fs::create_dir_all(repo.join(".git")).unwrap();
        std::fs::create_dir_all(repo.join(".lex")).unwrap();
        std::fs::write(
            repo.join(".lex/repo.yml"),
            "squad: testsquad\nusername: alice\ngenesis_sha: 0a1b2c3d4e5f60718293a4b5c6d7e8f901234567\n",
        )
        .unwrap();
        let cfg_path = dir.path().join("config.yml");
        std::fs::write(&cfg_path, format!("stores:\n  - {}\n", repo.display())).unwrap();
        let d = Daemon::open(DaemonConfig::load_from(&cfg_path).unwrap()).unwrap();

        assert_eq!(d.default_id, "testsquad/alice");
        assert!(d.store_for(Some("testsquad/alice")).is_ok());
        for hash in ["0a1b2c", "0a1b2c3d4e5f60718293a4b5c6d7e8f901234567", "testsquad/0a1b2c", "alice"] {
            let why = d.store_for(Some(hash)).err().expect("a hash names no store").to_string();
            assert!(why.contains("there is no store named"), "{why}");
            assert!(why.contains("testsquad/alice"), "the refusal lists the names: {why}");
        }
        let store = d.store_for(None).unwrap();
        let named = match store
            .pan
            .query("SELECT ?s WHERE { ?s a pan:Store }")
            .unwrap()
        {
            crate::QueryResults::Solutions(rows) => rows
                .filter_map(|r| r.ok())
                .filter_map(|r| r.get("s").map(|t| t.to_string()))
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        };
        assert_eq!(named, vec!["<https://subtexture.org/testsquad/alice/pan/Store/alice>".to_string()]);
    }
}
