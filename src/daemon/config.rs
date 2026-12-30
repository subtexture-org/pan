//! pand configuration: one file, no switches.
//!
//! What it declares: the store folders this machine's one pand manages,
//! which of them is the default, and the model endpoints pand calls. A
//! missing file means one standalone store at `~/.pan` and no models: pand
//! still runs, stores still land, the model stages simply report "off".
//!
//! Where the file is, first one found ([`config_file`]):
//!
//! 1. `pan/config.toml` in the Subtexture configuration folder, when the
//!    machine has one: Pan as part of the stack.
//! 2. `~/.config/pan/config.toml`: Pan installed alone.
//! 3. `~/.config/pan/config.yml`: the older YAML file, still read.
//!
//! TOML and YAML carry the same keys. On a Subtexture machine the stores
//! need not be listed at all: every repo in the shared `stores.toml` that
//! already holds a `.pan` folder is served ([`registered_stores`]).
//!
//! `deny_unknown_fields`: a mistyped key is a loud error at start, never a
//! silently-ignored line.

use anyhow::{anyhow, Context, Result};
use serde::Deserialize;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

pub const DEFAULT_PORT: u16 = 7403;
pub const DEFAULT_BIND: &str = "127.0.0.1";

/// A configured model endpoint for one stage. `url` is where pand posts the
/// image; `model` is the name pand records as `pan:enrichmentModel` on every record the
/// stage writes, so "which model produced this" is data in the graph, never a
/// guess from a URL.
#[derive(Debug, Clone, Deserialize, PartialEq)]
#[serde(deny_unknown_fields)]
pub struct ModelEndpoint {
    /// Where the stage's calls go. Empty for a stage pand computes itself
    /// (`stages::computed`), and refused there.
    #[serde(default)]
    pub url: String,
    /// THE MODEL'S NAME — one name, written by a person, used everywhere Pan
    /// says which model did something: `pan:enrichmentModel` in the graph and in the
    /// file, the file name, the log line. Lowercase letters, digits and
    /// single dashes; no periods, no spaces, no slashes.
    pub model: String,
    /// The instruction sent with the image to a captioning endpoint. In the
    /// config file this is the NAME of a plain-text file (the prompt text
    /// lives somewhere a person edits, not inside YAML); after `load` it
    /// holds the file's text. Required for the caption
    /// stage. The prompt is the schema: the model answers with the property
    /// names it names.
    ///
    /// One flat folder holds every prompt, `~/.config/pan/prompts/`. A name
    /// ending `.default.md` is one Pan ships and rewrites when it ships a new
    /// version; every other name is yours and Pan never writes it. The config
    /// names the file and pand reads that one and no other.
    pub prompt: Option<String>,
    /// Which prompt file was read, its file name exactly as the config gave
    /// it. Not
    /// config: `load` fills it in, and the caption stage records it on the
    /// object and on the Caption record, so an image says which prompt
    /// described it. A prompt that changes gets a new file name; Pan does not
    /// read the old one back.
    #[serde(skip)]
    pub prompt_path: Option<String>,
    /// Nouns this stage always asks for, whatever the caption model
    /// answered. The segmentation stage grounds the nouns the caption
    /// listed; a caption that never says "person" would leave a photograph of
    /// people with no person region. These are added to every call, so person
    /// and face are found because Pan asked, not because a caption happened to
    /// mention them. Comma-separated in the config: `always: person, face`.
    #[serde(default, deserialize_with = "comma_or_list")]
    pub always: Vec<String>,
    /// The score a region has to beat for the segmentation node to return it.
    /// The node's own default is 0.4; Pan sends what is configured so the
    /// number that shaped a result is recorded with it.
    #[serde(default = "default_min_confidence")]
    pub min_confidence: f32,
    /// How many vertices each outline is reduced to. The node's own default
    /// is 16.
    #[serde(default = "default_polygon_verts")]
    pub polygon_verts: u32,
    /// Provider-side request fields for a captioning endpoint, sent VERBATIM
    /// as the `extra_body` form field; the server merges them into the
    /// provider's request body untouched. Qwen's thinking
    /// switch lives here — `chat_template_kwargs: {enable_thinking: false}` —
    /// and so do `max_tokens` / `temperature`. Pan has no opinion about the
    /// contents. Absent = nothing sent.
    pub extra_body: Option<serde_json::Value>,
    /// Test mode: `enabled: false` keeps the stage declared
    /// but pand never calls it — ingest still lands, `pan state` says "off",
    /// and turning it back on later picks up every image missing this model's
    /// record (the graph is the queue). Default true.
    #[serde(default = "default_enabled")]
    pub enabled: bool,
    /// Whether pand finds for itself how many requests to keep open at
    /// `url`, by watching how fast answers come back (`flow.rs`). Off, the
    /// stage sends one, saves its answer, and sends the next.
    #[serde(default)]
    pub adaptive: bool,
    /// The fewest requests kept open at `url`: the count starts here and,
    /// with `adaptive`, never measures its way below it. Without
    /// `adaptive`, exactly this many stay open. Absent = 1.
    pub min_open: Option<usize>,
    /// Make this stage's vector again for every image whose vector was made
    /// before this instant (RFC 3339, with its offset), newest image first.
    /// The old vector stays, and stays searchable, until the new one
    /// replaces it. For the embedding stages (`embed`, `embed-8b`) only,
    /// whose input changed: what a vector was made from is not recorded on
    /// it, only when. Absent = nothing is made again.
    pub redo_before: Option<String>,
    /// `Authorization` header value for `url` (e.g. `Bearer …`), when the
    /// endpoint wants one. Absent =
    /// no header.
    pub auth: Option<String>,
}

/// The one address a stage's calls go to: a URL and, optionally, the
/// `Authorization` header it wants. One address per stage, nothing behind
/// it that Pan knows about.
#[derive(Debug, Clone)]
pub struct Target {
    pub url: String,
    pub auth: Option<String>,
}

impl ModelEndpoint {
    /// The name Pan writes on records and files for this model; see [`label_of`].
    pub fn label(&self) -> String {
        label_of(&self.model)
    }
    pub fn target(&self) -> Target {
        Target {
            url: self.url.clone(),
            auth: self.auth.clone(),
        }
    }
}

/// The segmentation node's own defaults, so Pan sends what the node would
/// have chosen and the value is on the record either way.
fn default_min_confidence() -> f32 {
    0.4
}

fn default_polygon_verts() -> u32 {
    16
}

fn default_enabled() -> bool {
    true
}

#[derive(Debug, Clone, Deserialize, Default)]
#[serde(deny_unknown_fields)]
struct ConfigYml {
    #[serde(default)]
    stores: Vec<PathBuf>,
    default: Option<PathBuf>,
    /// Where big media lives when not on the system drive: every store's
    /// media root becomes `<media_volume>/<store name>/pan`. Absent = each
    /// store's own `_ignore/media` pocket.
    media_volume: Option<PathBuf>,
    port: Option<u16>,
    #[serde(default)]
    models: BTreeMap<String, ModelEndpoint>,
    backfill_since: Option<String>,
    #[serde(default)]
    enrich_priority: Vec<String>,
    #[serde(default)]
    enrich_skip_picked: bool,
    /// How many days of model-call log files to keep under
    /// `<config dir>/logs/calls/`. Absent = 30.
    log_keep_days: Option<u32>,
    /// Who says who a caller is. Absent = nobody: pand reads no identity
    /// from a request (Pan on its own). See daemon/identity.rs.
    identity: Option<super::identity::IdentityYml>,
    /// How many days a deleted media object stays in the trash before pand
    /// removes it for good. Absent = 30.
    trash_keep_days: Option<u32>,
    /// The reranker a search may ask for. Not a stage: nothing is stored,
    /// it is called only when a search asks for it. Absent = no reranking.
    rerank: Option<RerankEndpoint>,
}

/// A reranker: a query and a list of images in, one relevance score per
/// image out.
#[derive(Debug, Clone, Deserialize)]
pub struct RerankEndpoint {
    pub url: String,
    /// The model the server must answer with; an answer naming another is
    /// refused.
    pub model: String,
}

/// Where punctumd answers when nothing says otherwise.
pub const DEFAULT_PUNCTUM_PORT: u16 = 7404;

#[derive(Debug, Clone)]
pub struct DaemonConfig {
    pub path: PathBuf,
    /// Store entries exactly as written (a soul repo root or a bare store
    /// directory); the registry resolves each into an id + store root.
    pub stores: Vec<PathBuf>,
    pub default: Option<PathBuf>,
    pub media_volume: Option<PathBuf>,
    pub bind: String,
    pub port: u16,
    /// stage name → endpoint. Known stage names: embed, caption, sam3, pose.
    pub models: BTreeMap<String, ModelEndpoint>,
    /// The backfill floor: images created BEFORE this (RFC 3339, local offset,
    /// same shape as pan:createdDate) are never handed to a stage. Newest
    /// first still applies above it. Absent = no floor, walk everything.
    pub backfill_since: Option<String>,
    /// Stores (`org/name`) every stage finishes first. While one of them
    /// has an image waiting for a stage, that stage gives no turn to the
    /// stores not listed. Listed stores share turns among themselves as
    /// all stores do. Absent or empty = every store takes turns.
    pub enrich_priority: Vec<String>,
    /// Leave images marked `pan:isPicked true` out of every stage, as
    /// rejected ones always are. Default false: a pick is an ordinary
    /// keeper. Set back to false, they are pending again.
    pub enrich_skip_picked: bool,
    /// Retention of the model-call log, in days (a setting, default one
    /// month). Files older than this under
    /// `<config dir>/logs/calls/` are removed at start and once a day.
    pub log_keep_days: u32,
    /// The identity provider this install uses; `Off` when config.yml has no
    /// `identity:` block.
    pub identity: super::identity::Identity,
    /// Days a deleted media object stays in a store's trash: a short time
    /// to get back what should not have gone.
    pub trash_keep_days: u32,
    pub rerank: Option<RerankEndpoint>,
    /// punctumd, read for a judge's preference scores when a search asks
    /// to weigh them in.
    pub punctum_url: String,
}

/// Pan's own folder, `~/.config/pan`: the standalone config file, the
/// model-call logs and the copy of the ontology.
pub fn config_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".config").join("pan"))
        .unwrap_or_else(|| PathBuf::from(".config/pan"))
}

/// The config file pand reads: the first of the three places that holds
/// one. With none anywhere, the place a new one belongs: the Subtexture
/// folder on a machine that has one, Pan's own folder otherwise.
pub fn config_file() -> PathBuf {
    let paths = tessera::SubtexturePaths::from_env().ok();
    config_file_among(paths.as_ref(), &config_dir())
}

fn config_file_among(paths: Option<&tessera::SubtexturePaths>, own: &Path) -> PathBuf {
    let shared = paths
        .filter(|p| p.is_subtexture_installed())
        .map(|p| p.subtexture_app_config_file("pan"));
    let candidates = [shared.clone(), Some(own.join("config.toml")), Some(own.join("config.yml"))];
    candidates
        .iter()
        .flatten()
        .find(|f| f.exists())
        .cloned()
        .unwrap_or_else(|| shared.unwrap_or_else(|| own.join("config.toml")))
}

/// The repos in the machine's shared store registry that hold a Pan store.
///
/// The registry lists every repo any tool of the stack serves, and most of
/// them have no media. A repo is Pan's when it already has a `.pan` folder,
/// so pand never starts a store in a repo that did not ask for one; a new
/// store is started by listing its folder under `stores` once.
///
/// A git repository is given as itself, the way a soul's store is listed. A
/// folder that is not one is given as its `.pan` folder, which is the store:
/// the folder itself holds none of the store's files.
pub fn registered_stores(registry: &Path) -> Vec<PathBuf> {
    registry_paths(registry)
        .into_iter()
        .filter(|p| p.join(".pan").is_dir())
        .map(|p| if p.join(".git").exists() { p } else { p.join(".pan") })
        .collect()
}

/// Every folder the shared registry lists, Pan's or not.
pub fn registry_paths(registry: &Path) -> Vec<PathBuf> {
    #[derive(Deserialize)]
    struct Registry {
        #[serde(default)]
        stores: Vec<Registered>,
    }
    #[derive(Deserialize)]
    struct Registered {
        path: PathBuf,
    }
    let Ok(raw) = std::fs::read_to_string(registry) else {
        return Vec::new();
    };
    match toml::from_str::<Registry>(&raw) {
        Ok(r) => r.stores.into_iter().map(|s| expand_home(&s.path)).collect(),
        Err(e) => {
            tracing::warn!(file = %registry.display(), error = %e, "the shared store registry could not be read; serving only the stores the config lists");
            Vec::new()
        }
    }
}

/// Read a config file's text as its keys: TOML for a `.toml` file, YAML for
/// any other.
fn parse_config(path: &Path, raw: &str) -> Result<ConfigYml> {
    if path.extension().is_some_and(|e| e == "toml") {
        toml::from_str(raw).with_context(|| format!("parse {}", path.display()))
    } else {
        serde_yaml::from_str(raw).with_context(|| format!("parse {}", path.display()))
    }
}

/// A YAML config file's text as the same settings in TOML. Comments are not
/// carried over.
pub fn yaml_as_toml(raw: &str) -> Result<String> {
    let value: toml::Value = serde_yaml::from_str(raw).context("read the YAML")?;
    toml::to_string_pretty(&value).context("write it as TOML")
}

pub fn default_store_dir() -> PathBuf {
    std::env::var_os("HOME")
        .map(|h| PathBuf::from(h).join(".pan"))
        .unwrap_or_else(|| PathBuf::from(".pan"))
}

pub fn expand_home(p: &Path) -> PathBuf {
    let s = p.to_string_lossy();
    if let Some(rest) = s.strip_prefix("~/") {
        if let Some(h) = std::env::var_os("HOME") {
            return PathBuf::from(h).join(rest);
        }
    }
    p.to_path_buf()
}

/// Pan's folder inside a soul's directory on the media volume:
/// `<volume>/<store name>/pan/`. The soul comes first — that directory is
/// everything the soul keeps on the drive, the way its repo root is everything
/// it keeps in git — and Pan is one room in it, a sibling for any other tool.
/// No dot: a data drive has no documents to hide it from, and whoever opens the
/// drive should see it.
pub const MEDIA_DIR_ON_VOLUME: &str = "pan";

/// `always: person, face` and `always: [person, face]` both mean the same two
/// nouns. One line of YAML either way; nobody should have to remember which.
fn comma_or_list<'de, D>(d: D) -> std::result::Result<Vec<String>, D::Error>
where
    D: serde::Deserializer<'de>,
{
    #[derive(Deserialize)]
    #[serde(untagged)]
    enum OneOrMany {
        One(String),
        Many(Vec<String>),
    }
    let raw = Option::<OneOrMany>::deserialize(d)?;
    let items = match raw {
        None => Vec::new(),
        Some(OneOrMany::One(s)) => s.split(',').map(str::to_string).collect(),
        Some(OneOrMany::Many(v)) => v,
    };
    Ok(items
        .into_iter()
        .map(|s| s.trim().to_lowercase())
        .filter(|s| !s.is_empty())
        .collect())
}

/// The prompts this binary ships. One flat folder holds every prompt; a
/// shipped one is marked by its name, `<what it does>.default.md`, and Pan
/// rewrites it only when the text it ships differs from what is on disk — so a
/// new version of pand carrying a new prompt replaces it and an ordinary start
/// touches nothing. Pan writes no other file in that
/// folder: your own prompt is any name without `.default`, and it is yours.
pub const SHIPPED_PROMPTS: [(&str, &str); 1] = [(
    "full-caption.default.md",
    include_str!("../../prompts/full-caption.default.md"),
)];

/// Put the shipped prompts in the prompts folder, writing only the ones whose
/// text has changed. Touches nothing else in there.
pub fn install_default_prompts(prompts_dir: &Path) -> Result<()> {
    std::fs::create_dir_all(prompts_dir)
        .with_context(|| format!("create {}", prompts_dir.display()))?;
    for (name, text) in SHIPPED_PROMPTS {
        let file = prompts_dir.join(name);
        let same = std::fs::read_to_string(&file).is_ok_and(|on_disk| on_disk == text);
        if !same {
            crate::write_atomic(&file, text.as_bytes())
                .with_context(|| format!("write {}", file.display()))?;
        }
    }
    Ok(())
}

/// The file a `prompt:` line names, in the prompts directory.
///
/// The config says which prompt a stage uses by its file name:
/// `full-caption.default.md` for the one Pan ships, or any name of your own.
/// There is no searching and no preference order — the line names the file,
/// the file is read, and a line that names nothing readable stops pand.
pub fn resolve_prompt(prompts_dir: &Path, name: &str) -> (String, PathBuf) {
    (name.to_string(), prompts_dir.join(name))
}

/// Pan's label for a model, derived from the name the provider wants on the
/// wire: the part after the last `/`, lowercased, with every run of
/// characters that are not letters or digits turned into one dash.
/// `qwen/qwen3.8-27b` is `qwen3-8-27b`; `prism-ml/ternary-bonsai-2-27b` is
/// `ternary-bonsai-2-27b`. The label is what lands in file names and on
/// every record; the wire name is sent to the server as written, so any
/// OpenAI-style provider works with no special spelling for Pan.
pub fn label_of(model: &str) -> String {
    let tail = model.rsplit('/').next().unwrap_or(model);
    let mut out = String::with_capacity(tail.len());
    for c in tail.chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c.to_ascii_lowercase());
        } else if !out.ends_with('-') {
            out.push('-');
        }
    }
    out.trim_matches('-').to_string()
}

/// A model's label, which has to survive being a file name: lowercase letters,
/// digits and single dashes between them. No periods, no spaces, no slashes,
/// no underscores, and never empty.
pub fn check_model_name(name: &str) -> std::result::Result<(), String> {
    if name.is_empty() {
        return Err("a model name cannot be empty".to_string());
    }
    if name.starts_with('-') || name.ends_with('-') {
        return Err("a model name cannot start or end with a dash".to_string());
    }
    if name.contains("--") {
        return Err("a model name has one dash at a time, not two".to_string());
    }
    for c in name.chars() {
        let ok = c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-';
        if !ok {
            return Err(format!(
                "{c:?} is not allowed: lowercase letters, digits and dashes only"
            ));
        }
    }
    Ok(())
}

/// The folder name on the media volume for one store: the store's name,
/// so a folder listing reads like the routes do.
pub fn media_folder_name(store_id: &str) -> String {
    store_id.to_string()
}

impl DaemonConfig {
    /// The media root for one store under this config, or None for the pocket
    /// default: `<media_volume>/<store name>/pan`. The full path
    /// is declared in the store's graph as `pan:mediaRoot`; nothing reads it by
    /// convention.
    pub fn media_root_for(&self, store_id: &str) -> Option<PathBuf> {
        self.media_volume.as_ref().map(|v| {
            v.join(media_folder_name(store_id))
                .join(MEDIA_DIR_ON_VOLUME)
        })
    }

    pub fn load() -> Result<Self> {
        let mut cfg = Self::load_from(&config_file())?;
        if let Ok(paths) = tessera::SubtexturePaths::from_env() {
            // The machine's shared port table comes before Pan's own file,
            // so one edit there moves every daemon together.
            if let Some(port) = shared_port(&paths.global_config_file(), "pan")? {
                if port != cfg.port && cfg.port != DEFAULT_PORT {
                    eprintln!(
                        "pand: port {} in the Pan config is overridden by [ports] pan = {port} in {}",
                        cfg.port,
                        paths.global_config_file().display()
                    );
                }
                cfg.port = port;
            }
            if let Some(port) = shared_port(&paths.global_config_file(), "punctum")? {
                cfg.punctum_url = format!("http://127.0.0.1:{port}");
            }
            // The shared registry's Pan stores, after the ones the file lists.
            for store in registered_stores(&paths.stores_registry_file()) {
                let listed = |p: &PathBuf| p.canonicalize().ok() == store.canonicalize().ok();
                if !cfg.stores.iter().any(listed) {
                    cfg.stores.push(store);
                }
            }
        }
        Ok(cfg)
    }

    pub fn load_from(path: &Path) -> Result<Self> {
        Self::load_from_with(path, None, true)
    }

    /// The same loader with two things a check can set: where the prompt
    /// files are (default: `prompts/` beside the file) and whether the
    /// shipped prompts are written there first (a check writes nothing).
    pub fn load_from_with(
        path: &Path,
        prompts_dir: Option<&Path>,
        install_defaults: bool,
    ) -> Result<Self> {
        let yml: ConfigYml = if path.exists() {
            let raw = std::fs::read_to_string(path)
                .with_context(|| format!("read {}", path.display()))?;
            parse_config(path, &raw)?
        } else {
            ConfigYml::default()
        };
        if yml.log_keep_days == Some(0) {
            return Err(anyhow!(
                "{}: log_keep_days must be at least 1 (it would delete today's log)",
                path.display()
            ));
        }
        let mut stores: Vec<PathBuf> = yml.stores.iter().map(|p| expand_home(p)).collect();
        if stores.is_empty() {
            stores.push(default_store_dir());
        }
        let mut models = yml.models;
        // The shipped prompts land before anything reads one, so a fresh
        // machine works with no setup. Unchanged ones are left alone.
        let prompts_dir = match prompts_dir {
            Some(d) => d.to_path_buf(),
            None => path.parent().unwrap_or(Path::new(".")).join("prompts"),
        };
        if install_defaults {
            install_default_prompts(&prompts_dir)?;
        }
        // The stages pand runs. A block under any other name would be
        // read and then never run, so it is refused here: a stage that goes
        // quiet is worse than a pand that will not start.
        const STAGES: [&str; 16] = super::stages::STAGES;
        for stage in models.keys() {
            if stage == "sam3" {
                return Err(anyhow!(
                    "{}: the `sam3:` block under `models:` is now called `segment:`. Rename that one line and start pand again.",
                    path.display()
                ));
            }
            if !STAGES.contains(&stage.as_str()) {
                return Err(anyhow!(
                    "{}: `{stage}:` under `models:` is not a stage pand runs. The stages are: {}.",
                    path.display(),
                    STAGES.join(", ")
                ));
            }
        }
        for stage in models.keys() {
            for need in super::stages::needs(stage) {
                if !models.contains_key(*need) {
                    return Err(anyhow!(
                        "{}: the `{stage}:` stage reads what the `{need}:` stage found, and there is no `{need}:` block under `models:`. Add one, or take `{stage}:` out.",
                        path.display()
                    ));
                }
            }
        }
        for (stage, m) in models.iter_mut() {
            let computed = super::stages::computed(stage);
            if computed && !m.url.is_empty() {
                return Err(anyhow!(
                    "{}: `{stage}:` is worked out by pand itself and calls nothing; take out its `url:` line",
                    path.display()
                ));
            }
            if !computed && m.url.is_empty() {
                return Err(anyhow!("{}: the `{stage}:` stage needs a url", path.display()));
            }
            if let Some(fixed) = super::stages::fixed_model(stage) {
                if label_of(&m.model) != fixed {
                    return Err(anyhow!(
                        "{}: `{stage}:` has model: {:?}, and this pand computes {fixed}. Write `model: {fixed}`; a different recipe needs a new pand.",
                        path.display(),
                        m.model
                    ));
                }
            }
            if let Some(t) = &m.redo_before {
                if !matches!(stage.as_str(), "embed" | "embed-8b") {
                    return Err(anyhow!(
                        "{}: `redo_before:` is for the `embed:` and `embed-8b:` stages only; take it out of `{stage}:`",
                        path.display()
                    ));
                }
                let at = chrono::DateTime::parse_from_rfc3339(t).map_err(|e| {
                    anyhow!(
                        "{}: `{stage}:` has redo_before: {t:?}, which is not an RFC 3339 instant with its offset ({e}); for example 2026-01-31T08:00:00-08:00",
                        path.display()
                    )
                })?;
                m.redo_before = Some(at.with_timezone(&chrono::Utc).to_rfc3339_opts(chrono::SecondsFormat::Secs, true));
            }
            // A captioning stage without a prompt is a config that cannot
            // work, and pand says so at start rather than failing one image
            // at a time. No default is substituted.
            if stage == "caption" && m.prompt.as_deref().is_none_or(|p| p.trim().is_empty()) {
                return Err(anyhow!(
                    "{}: the caption stage needs a `prompt:` naming a file in {}, for example `prompt: full-caption.default.md`",
                    path.display(),
                    prompts_dir.display(),
                ));
            }
            check_model_name(&label_of(&m.model)).map_err(|e| {
                anyhow!(
                    "{}: stage {stage} has model: {:?} — {e}",
                    path.display(),
                    m.model
                )
            })?;
            if let Some(name) = m.prompt.take() {
                let (rel, file) = resolve_prompt(&prompts_dir, name.trim());
                // A check writes nothing, so on a machine pand has never
                // started on, a shipped prompt is not on disk yet. Starting
                // would put it there, so the check reads the shipped text.
                let shipped = SHIPPED_PROMPTS
                    .iter()
                    .find(|(n, _)| *n == name.trim() && !install_defaults && !file.exists())
                    .map(|(_, text)| text.to_string());
                let text = match shipped {
                    Some(text) => text,
                    None => std::fs::read_to_string(&file).with_context(|| {
                        format!(
                            "{}: stage {stage} names prompt {}, which is not readable at {}",
                            path.display(),
                            name.trim(),
                            file.display(),
                        )
                    })?,
                };
                m.prompt_path = Some(rel);
                if text.trim().is_empty() {
                    return Err(anyhow!(
                        "{}: prompt file {} is empty",
                        path.display(),
                        file.display()
                    ));
                }
                m.prompt = Some(text);
            }
        }
        let home = std::env::var_os("HOME").map(PathBuf::from);
        let identity = super::identity::Identity::from_config(
            yml.identity
                .as_ref()
                .map(|i| super::identity::IdentityYml {
                    provider: i.provider.clone(),
                    keys: i.keys.as_deref().map(expand_home),
                })
                .as_ref(),
            home.as_deref(),
        )
        .with_context(|| path.display().to_string())?;
        Ok(DaemonConfig {
            path: path.to_path_buf(),
            identity,
            trash_keep_days: yml.trash_keep_days.unwrap_or(crate::trash::DEFAULT_KEEP_DAYS),
            rerank: yml.rerank,
            punctum_url: format!("http://127.0.0.1:{DEFAULT_PUNCTUM_PORT}"),
            stores,
            default: yml.default.map(|p| expand_home(&p)),
            media_volume: yml.media_volume.map(|p| expand_home(&p)),
            bind: DEFAULT_BIND.to_string(),
            port: yml.port.unwrap_or(DEFAULT_PORT),
            models,
            backfill_since: yml.backfill_since.filter(|s| !s.trim().is_empty()),
            enrich_priority: yml.enrich_priority,
            enrich_skip_picked: yml.enrich_skip_picked,
            log_keep_days: yml
                .log_keep_days
                .unwrap_or(super::calllog::DEFAULT_KEEP_DAYS),
        })
    }

    /// The stages pand will actually run: configured AND enabled.
    /// Whether every stage finishes this store before the unlisted ones.
    pub fn is_priority(&self, store: &str) -> bool {
        self.enrich_priority.iter().any(|p| p == store)
    }

    pub fn active_models(&self) -> impl Iterator<Item = (&String, &ModelEndpoint)> {
        self.models.iter().filter(|(_, m)| m.enabled)
    }

    pub fn base_url(&self) -> String {
        format!("http://{}:{}", self.bind, self.port)
    }
}

/// One service's port from the `[ports]` table of the machine's shared
/// Subtexture config. No file, no table or no key is `None`: the caller falls
/// back to its own setting. A key that is there but not a port is an error,
/// never a silent fallback to another port.
pub fn shared_port(path: &Path, service: &str) -> Result<Option<u16>> {
    let text = match std::fs::read_to_string(path) {
        Ok(t) => t,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(None),
        Err(e) => return Err(anyhow!("cannot read {}: {e}", path.display())),
    };
    let table: toml::Table =
        toml::from_str(&text).with_context(|| format!("{} is not valid TOML", path.display()))?;
    let Some(value) = table.get("ports").and_then(|p| p.get(service)) else {
        return Ok(None);
    };
    value
        .as_integer()
        .and_then(|n| u16::try_from(n).ok())
        .filter(|n| *n != 0)
        .map(Some)
        .ok_or_else(|| anyhow!("[ports] {service} in {} is not a port: {value}", path.display()))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_one_home_store_and_no_models() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = DaemonConfig::load_from(&dir.path().join("config.yml")).unwrap();
        assert_eq!(cfg.stores, vec![default_store_dir()]);
        assert!(cfg.models.is_empty());
        assert_eq!(cfg.port, DEFAULT_PORT);
    }

    /// The example file a new install copies has to start pand as it is.
    #[test]
    fn the_shipped_example_loads() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(&p, include_str!("../../config.example.yml")).unwrap();
        let cfg = DaemonConfig::load_from(&p).unwrap();
        assert!(cfg.models["caption"].adaptive);
        assert!(!cfg.models["embed"].adaptive);
        assert_eq!(cfg.port, DEFAULT_PORT);
    }

    /// The same settings written as TOML load to the same config.
    #[test]
    fn the_example_as_toml_loads_the_same() {
        let dir = tempfile::tempdir().unwrap();
        let yml = dir.path().join("config.yml");
        std::fs::write(&yml, include_str!("../../config.example.yml")).unwrap();
        let toml = dir.path().join("config.toml");
        std::fs::write(&toml, yaml_as_toml(include_str!("../../config.example.yml")).unwrap()).unwrap();
        let (a, b) = (DaemonConfig::load_from(&yml).unwrap(), DaemonConfig::load_from(&toml).unwrap());
        assert_eq!(a.models, b.models);
        assert_eq!((a.stores, a.default, a.port), (b.stores, b.default, b.port));
    }

    /// `redo_before` is read as an instant and kept in UTC; anywhere but the
    /// embedding stages, or not an instant, it stops the start.
    #[test]
    fn redo_before_is_an_instant_on_an_embedding_stage() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        let with = |stage: &str, model: &str, t: &str| {
            std::fs::write(
                &p,
                format!("models:\n  {stage}:\n    url: http://127.0.0.1:1/x\n    model: {model}\n    redo_before: \"{t}\"\n"),
            )
            .unwrap();
            DaemonConfig::load_from(&p)
        };
        let cfg = with("embed", "qwen3-vl-embedding-2b", "2026-01-31T07:46:00-08:00").unwrap();
        assert_eq!(cfg.models["embed"].redo_before.as_deref(), Some("2026-01-31T15:46:00Z"));
        let why = format!("{:#}", with("embed", "qwen3-vl-embedding-2b", "2026-01-31").unwrap_err());
        assert!(why.contains("RFC 3339"), "{why}");
        let why = format!("{:#}", with("siglip2", "google/siglip2-so400m-patch14-384", "2026-01-31T07:46:00Z").unwrap_err());
        assert!(why.contains("embed"), "{why}");
    }

    /// A mistyped key in a TOML file stops the start, as in YAML.
    #[test]
    fn an_unknown_key_in_toml_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.toml");
        std::fs::write(&p, "prot = 7402\n").unwrap();
        let why = format!("{:#}", DaemonConfig::load_from(&p).unwrap_err());
        assert!(why.contains("prot"), "{why}");
    }

    #[test]
    fn the_shared_port_table_names_the_port() {
        let dir = tempfile::tempdir().unwrap();
        let f = dir.path().join("config.toml");
        assert_eq!(shared_port(&f, "pan").unwrap(), None);
        std::fs::write(&f, "auth_mode = \"permissive\"\n").unwrap();
        assert_eq!(shared_port(&f, "pan").unwrap(), None);
        std::fs::write(&f, "[ports]\ngitlex = 7401\npan = 7403\n").unwrap();
        assert_eq!(shared_port(&f, "pan").unwrap(), Some(7403));
        assert_eq!(shared_port(&f, "iris").unwrap(), None);
        std::fs::write(&f, "[ports]\npan = \"7403\"\n").unwrap();
        assert!(shared_port(&f, "pan").is_err());
        std::fs::write(&f, "[ports]\npan = 70000\n").unwrap();
        assert!(shared_port(&f, "pan").is_err());
    }

    #[test]
    fn the_config_file_is_the_first_found_of_the_three_places() {
        let dir = tempfile::tempdir().unwrap();
        let own = dir.path().join("own");
        std::fs::create_dir_all(&own).unwrap();
        let shared_dir = dir.path().join(".config/subtexture");
        let paths = tessera::SubtexturePaths::for_home(dir.path())
            .with_xdg_config(dir.path().join(".config"));
        // Nothing anywhere, no Subtexture folder: Pan's own TOML.
        assert_eq!(config_file_among(Some(&paths), &own), own.join("config.toml"));
        // The older YAML file alone is still read.
        std::fs::write(own.join("config.yml"), "").unwrap();
        assert_eq!(config_file_among(Some(&paths), &own), own.join("config.yml"));
        // Pan's own TOML comes before it.
        std::fs::write(own.join("config.toml"), "").unwrap();
        assert_eq!(config_file_among(Some(&paths), &own), own.join("config.toml"));
        // A Subtexture folder with no Pan file in it changes nothing.
        std::fs::create_dir_all(shared_dir.join("pan")).unwrap();
        std::fs::write(shared_dir.join("stores.toml"), "").unwrap();
        assert_eq!(config_file_among(Some(&paths), &own), own.join("config.toml"));
        // Its Pan file comes first of all.
        std::fs::write(shared_dir.join("pan/config.toml"), "").unwrap();
        assert_eq!(config_file_among(Some(&paths), &own), shared_dir.join("pan/config.toml"));
    }

    /// Of the repos the shared registry lists, only those that already hold
    /// a Pan store are served.
    #[test]
    fn only_registered_repos_with_a_pan_folder_are_stores() {
        let dir = tempfile::tempdir().unwrap();
        let (with, without) = (dir.path().join("with"), dir.path().join("without"));
        std::fs::create_dir_all(with.join(".pan")).unwrap();
        std::fs::create_dir_all(with.join(".git")).unwrap();
        std::fs::create_dir_all(&without).unwrap();
        // A folder that is not a repository: its store is its .pan.
        let plain = dir.path().join("plain");
        std::fs::create_dir_all(plain.join(".pan")).unwrap();
        let registry = dir.path().join("stores.toml");
        std::fs::write(
            &registry,
            format!("[[stores]]\npath = {:?}\n\n[[stores]]\npath = {:?}\n\n[[stores]]\npath = {:?}\n", with, without, plain),
        )
        .unwrap();
        assert_eq!(registered_stores(&registry), vec![with, plain.join(".pan")]);
        assert!(registered_stores(&dir.path().join("absent.toml")).is_empty());
    }

    #[test]
    fn full_file_resolves() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(
            &p,
            "stores:\n  - /souls/a\n  - ~/.pan\ndefault: /souls/a\nport: 7402\nmodels:\n  embed:\n    url: http://127.0.0.1:1215/percept/embed\n    model: qwen-vl-2b\n",
        )
        .unwrap();
        let cfg = DaemonConfig::load_from(&p).unwrap();
        assert_eq!(cfg.stores.len(), 2);
        assert!(
            !cfg.stores[1].to_string_lossy().starts_with('~'),
            "home expanded"
        );
        assert_eq!(cfg.default, Some(PathBuf::from("/souls/a")));
        assert_eq!(cfg.port, 7402);
        assert!(cfg.models["embed"].enabled, "enabled defaults to true");
    }

    #[test]
    fn disabled_stage_is_declared_but_not_active() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(
            &p,
            "models:\n  pose:\n    url: http://x/percept/pose\n    model: rtmw\n    enabled: false\n",
        )
        .unwrap();
        let cfg = DaemonConfig::load_from(&p).unwrap();
        assert!(cfg.models.contains_key("pose"));
        assert_eq!(cfg.active_models().count(), 0);
    }

    #[test]
    fn media_folder_is_named_for_the_store() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(&p, "media_volume: /mnt/media\n").unwrap();
        let cfg = DaemonConfig::load_from(&p).unwrap();
        // The folder is the store's name, as written and unchanged.
        let root = cfg.media_root_for("alice").unwrap();
        assert_eq!(root, PathBuf::from("/mnt/media/alice/pan"));
        assert_eq!(media_folder_name("default"), "default");
    }

    #[test]
    fn log_keep_days_defaults_to_a_month_and_refuses_zero() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        assert_eq!(
            DaemonConfig::load_from(&p).unwrap().log_keep_days,
            30,
            "missing file"
        );
        std::fs::write(&p, "port: 7401\n").unwrap();
        assert_eq!(
            DaemonConfig::load_from(&p).unwrap().log_keep_days,
            30,
            "missing key"
        );
        std::fs::write(&p, "log_keep_days: 7\n").unwrap();
        assert_eq!(DaemonConfig::load_from(&p).unwrap().log_keep_days, 7);
        std::fs::write(&p, "log_keep_days: 0\n").unwrap();
        assert!(
            DaemonConfig::load_from(&p).is_err(),
            "zero would delete today's file"
        );
    }

    #[test]
    fn unknown_key_is_loud() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(&p, "stroes:\n  - /x\n").unwrap();
        assert!(DaemonConfig::load_from(&p).is_err());
    }

    #[test]
    fn auth_parses_and_becomes_the_target() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(
            &p,
            "models:\n  pose:\n    url: https://node.example/pose\n    model: rtmw\n    auth: Bearer abc\n",
        )
        .unwrap();
        let c = DaemonConfig::load_from(&p).unwrap();
        let t = c.models["pose"].target();
        assert_eq!(
            (t.url.as_str(), t.auth.as_deref()),
            ("https://node.example/pose", Some("Bearer abc"))
        );
        // A second address for a stage is not a thing Pan has.
        std::fs::write(
            &p,
            "models:\n  pose:\n    url: http://door/percept/pose\n    model: rtmw\n    fallback:\n      url: https://node.example/pose\n",
        )
        .unwrap();
        assert!(DaemonConfig::load_from(&p).is_err(), "fallback is refused");
    }

    /// The label is what lands in a file name, so it may hold only what a file
    /// name may hold; it is derived from the provider's own spelling.
    #[test]
    fn the_label_is_derived_from_the_wire_name() {
        assert_eq!(label_of("qwen/qwen3.8-27b"), "qwen3-8-27b");
        assert_eq!(
            label_of("prism-ml/ternary-bonsai-2-27b"),
            "ternary-bonsai-2-27b"
        );
        assert_eq!(label_of("sam3"), "sam3");
        assert_eq!(label_of("Depth_Anything V2.base"), "depth-anything-v2-base");
        for good in ["qwen3-8-27b", "sam3", "rtmw-x-l", "depth-anything-v2-base"] {
            assert!(check_model_name(good).is_ok(), "{good} should be allowed");
        }
        assert!(check_model_name("").is_err());
        assert!(check_model_name("a--b").is_err());
    }

    /// An endpoint's own string in `model:` is not a model's name, and is
    /// refused outright rather than written down as one.
    #[test]
    fn the_endpoints_own_string_is_not_a_name() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(
            &p,
            "models:\n  caption:\n    url: http://x/percept/vlm\n    model: qwen/qwen3.8-27b\n",
        )
        .unwrap();
        let e = DaemonConfig::load_from(&p).unwrap_err().to_string();
        assert!(e.contains("caption"), "{e}");
    }

    /// The prompt is named in full and nothing is searched for.
    #[test]
    fn a_caption_stage_without_a_prompt_refuses_to_start() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(
            &p,
            "models:\n  caption:\n    url: http://x/percept/vlm\n    model: qwen3-8-27b\n",
        )
        .unwrap();
        let e = DaemonConfig::load_from(&p).unwrap_err().to_string();
        assert!(e.contains("prompt"), "{e}");
    }

    #[test]
    fn a_prompt_that_is_not_there_names_the_file_it_looked_for() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(
            &p,
            "models:\n  caption:\n    url: http://x/percept/vlm\n    model: qwen3-8-27b\n    prompt: nope.md\n",
        )
        .unwrap();
        let e = format!("{:#}", DaemonConfig::load_from(&p).unwrap_err());
        assert!(e.contains("nope.md"), "{e}");
    }

    /// The shipped prompt lands, and the config's own name is what gets
    /// recorded on the caption.
    #[test]
    fn the_shipped_prompt_is_installed_and_named_as_config_names_it() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(
            &p,
            "models:\n  caption:\n    url: http://x/percept/vlm\n    model: qwen3-8-27b\n    prompt: full-caption.default.md\n",
        )
        .unwrap();
        let cfg = DaemonConfig::load_from(&p).unwrap();
        assert!(dir.path().join("prompts/full-caption.default.md").is_file());
        assert_eq!(
            cfg.models["caption"].prompt_path.as_deref(),
            Some("full-caption.default.md")
        );
        assert!(cfg.models["caption"]
            .prompt
            .as_deref()
            .unwrap()
            .contains("shortCaption"));
    }

    /// The nouns segmentation always asks for, written either way.
    #[test]
    fn always_reads_as_a_line_or_a_list() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(
            &p,
            "models:\n  segment:\n    url: http://x/percept/segment\n    model: sam3\n    always: Person, face\n  pose:\n    url: http://x/percept/pose\n    model: rtmw-x-l\n    always: [hand]\n",
        )
        .unwrap();
        let cfg = DaemonConfig::load_from(&p).unwrap();
        assert_eq!(cfg.models["segment"].always, vec!["person", "face"]);
        assert_eq!(cfg.models["pose"].always, vec!["hand"]);
    }

    /// The old block name stops pand at start and says what to change.
    #[test]
    fn the_old_sam3_block_name_is_refused_with_the_new_name() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(
            &p,
            "models:\n  sam3:\n    url: http://x/percept/segment\n    model: sam3\n",
        )
        .unwrap();
        let e = DaemonConfig::load_from(&p).unwrap_err().to_string();
        assert!(e.contains("now called `segment:`"), "{e}");
        std::fs::write(
            &p,
            "models:\n  captoin:\n    url: http://x/percept/vlm\n    model: m\n",
        )
        .unwrap();
        let e = DaemonConfig::load_from(&p).unwrap_err().to_string();
        assert!(e.contains("is not a stage pand runs"), "{e}");
    }

    /// One name per stage, and it is what the request says.
    #[test]
    fn the_name_is_what_the_request_says() {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("config.yml");
        std::fs::write(
            &p,
            "models:\n  caption:\n    url: http://x/percept/vlm\n    model: qwen3-8-27b\n    prompt: full-caption.default.md\n",
        )
        .unwrap();
        let cfg = DaemonConfig::load_from(&p).unwrap();
        assert_eq!(cfg.models["caption"].model, "qwen3-8-27b");
    }
}
