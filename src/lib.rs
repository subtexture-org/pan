//! Pan — a media store that speaks git-lex: stores media, describes it with a
//! graph, searches by graph pattern AND vector similarity.
//!
//! What this crate holds is ONE store (`Pan`). `pand` (src/daemon) opens
//! every store on the machine and is the only writer; `pan` (the CLI) and
//! producers are its clients; git-lex reads the stores through the pan kit.
//!
//! Rules the code lives by, in the order they bite:
//! - Everything Pan says is declared in ontology/pan.ttl FIRST. No predicate
//!   is emitted that the ontology does not declare.
//! - Identity is `pan:id`, the Thing's IRI, spelled pan: in the graph as in
//!   the file (the universal id by owl:equivalentProperty)
//!   `https://subtexture.org/pan/Image/<id>`, assigned once, never content-derived.
//!   A store that belongs to a squad and user carries them in every address,
//!   `https://subtexture.org/<squad>/<user>/pan/Image/<id>` (see `address.rs`).
//! - Every fact sits in the store's one named graph, `pan/NamedGraph/pan`,
//!   and a query with no GRAPH clause sees it.
//! - Ingest order: bytes on disk (with Pan's XMP written into them) → thumbnail
//!   → ONE graph transaction. An object exists only after that commit.
//! - Pan writes its own block AND the producer's own block into the image
//!   XMP, standard RDF-in-XMP, and never strips anything the image arrived
//!   with. Pixels are never touched (chunk surgery, no re-encode).
//! - Every `*Date` is RFC3339 in system local time.
//! - Loud failures: unresolvable predicates and broken config are errors.

use anyhow::{anyhow, Context, Result};
pub use oxigraph::model::Term;
use oxigraph::model::{Literal, NamedNode, NamedOrBlankNode, Quad};
use oxigraph::sparql::SparqlEvaluator;
pub use oxigraph::sparql::{QueryResults, QuerySolution};
use oxigraph::store::Store;
use std::collections::{HashMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, MutexGuard};
use usearch::{Index, IndexOptions, MetricKind, ScalarKind};

pub mod address;
pub mod migrate;
pub mod rename;
pub mod config;
pub mod convert;
pub mod daemon;
pub mod depth;
pub mod enrich;
pub mod export;
pub mod import;
pub mod setup;
pub mod face;
pub mod video;
pub mod facts;
pub mod imageset;
pub mod instance;
pub mod layout;
pub mod npy;
pub mod pngchunk;
pub mod purge;
pub mod signals;
pub mod text;
pub mod thumbnail;
pub mod trash;
pub mod wire;
pub mod work;
pub mod xmp;

/// Whether a query declares a BASE of its own, outside its strings.
fn has_base(sparql: &str) -> bool {
    let mut quote: Option<char> = None;
    let lower = sparql.to_ascii_lowercase();
    let bytes: Vec<char> = lower.chars().collect();
    let mut i = 0;
    while i < bytes.len() {
        let c = bytes[i];
        match quote {
            Some(q) => {
                if c == '\\' {
                    i += 1;
                } else if c == q {
                    quote = None;
                }
            }
            None => {
                if c == '"' || c == '\'' {
                    quote = Some(c);
                } else if c == '#' {
                    while i < bytes.len() && bytes[i] != '\n' {
                        i += 1;
                    }
                } else if bytes[i..].starts_with(&['b', 'a', 's', 'e'])
                    && (i == 0 || !bytes[i - 1].is_alphanumeric() && bytes[i - 1] != '?' && bytes[i - 1] != '$' && bytes[i - 1] != ':')
                    && bytes[i + 4..].iter().find(|x| !x.is_whitespace()) == Some(&'<')
                {
                    return true;
                }
            }
        }
        i += 1;
    }
    false
}

/// Take a mutex, recovering if a previous holder panicked.
///
/// A poisoned mutex means some thread panicked while holding it. The default
/// `lock().unwrap()` turns that one panic into a panic on every later lock, so
/// one bad stage answer would take the whole daemon down. Every mutex in pand
/// guards state that stays usable after a panic — in-memory vector-index
/// handles, the per-stage attempt map, a hold map, an open log file — and
/// pand is the single writer, so nothing else can have half-applied a change.
/// Recover the guard, say so once per call site in the log, and carry on.
pub fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(|poisoned| {
        tracing::warn!(
            "a mutex was poisoned by an earlier panic; recovering its guard and continuing"
        );
        poisoned.into_inner()
    })
}

pub use address::Addresses;
pub use config::{now_local, PanConfig, GIT_LEX_NS, PAN_MEDIA_NS, PAN_NS};
pub use facts::Facts;
pub use imageset::ImageSet;
pub use layout::PanLayout;

/// The Pan base ontology, shipped with the binary; NOT loaded into the media graph.
pub const PAN_ONTOLOGY_TTL: &str = include_str!("../ontology/pan.ttl");
/// The base ontology pan.ttl stands on, shipped with every Pan install:
/// pan.ttl names subtexture: and nothing else.
pub const SUBTEXTURE_ONTOLOGY_TTL: &str = include_str!("../ontology/subtexture.ttl");

/// The names of the base ontology. Nothing is stored under them: they are
/// what a question may be asked in, and Pan answers from its own spellings.
pub const SHARED_NAMES_NS: &str = "https://subtexture.org/ontology/subtexture/";

/// What each shared name, and each Pan class with subclasses, is asked as.
/// Built once, from the two ontology files compiled into this binary and
/// from nothing a store holds, so it cannot go stale as data is written.
pub fn shared_names() -> &'static calamus::Index {
    static INDEX: std::sync::OnceLock<calamus::Index> = std::sync::OnceLock::new();
    INDEX.get_or_init(|| {
        calamus::Index::from_turtle(&[SUBTEXTURE_ONTOLOGY_TTL, PAN_ONTOLOGY_TTL], &[SHARED_NAMES_NS])
            .expect("the ontology compiled into pand is read by the shared query crate (a test holds this)")
    })
}

/// A graph a caller names under this address holds an ontology, and a
/// question put to it is about the declarations themselves: left as written.
fn rewrite_options() -> calamus::Options {
    calamus::Options { ontology_graph_prefixes: vec!["https://subtexture.org/ontology/".into()], ontology_graphs: vec![] }
}

/// The `owl:versionInfo` of the compiled-in ontology ("0.3.5"), or "?" if the
/// header ever loses it.
pub fn ontology_version() -> &'static str {
    PAN_ONTOLOGY_TTL
        .split("owl:versionInfo")
        .nth(1)
        .and_then(|rest| rest.split('"').nth(1))
        .unwrap_or("?")
}

/// Write the ontology this binary was built with to `<dir>/pan.ttl` so other
/// systems on the machine can read Pan's vocabulary (the
/// machine-wide config directory, not a store — one machine holds many stores
/// and none of them is the ontology's home). Rewritten at every start, so the
/// file always matches the running pand. Returns the path written.
pub fn write_ontology_copy(dir: &Path) -> Result<PathBuf> {
    fs::create_dir_all(dir).with_context(|| format!("create {}", dir.display()))?;
    let path = dir.join("pan.ttl");
    write_atomic(&path, PAN_ONTOLOGY_TTL.as_bytes())?;
    // The base goes beside it: pan.ttl cannot be read without its parent.
    write_atomic(&dir.join("subtexture.ttl"), SUBTEXTURE_ONTOLOGY_TTL.as_bytes())?;
    Ok(path)
}

pub(crate) const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
/// Every spelling of the universal identity a Pan node may have been given
/// by an earlier binary. Pan writes only `pan:id`; the other two are
/// `owl:equivalentProperty` bridges in pan.ttl and are what a store written
/// by an older binary may still carry.
const IDENTITY_PREDICATES: [&str; 3] = [
    "https://subtexture.org/ontology/pan/id",
    "https://subtexture.org/ontology/git-lex/id",
    "https://subtexture.org/ontology/subtexture/id",
];

/// The file in a store's `_ignore` directory that says a move of the
/// store's addresses was started and has not finished. The tool that moves
/// them creates it first and removes it last.
pub const ADDRESS_MOVE_MARKER: &str = migrate::IN_PROGRESS;

/// The root the data in a store is under, read from the names of its
/// graphs: the one whose name starts with `https://subtexture.org/` and ends
/// with `pan/NamedGraph/pan`. None for a store that holds no such graph
/// yet. More than one is an error that names them: a store holds one shape
/// of address.
fn stored_root(store: &Store) -> Result<Option<Addresses>> {
    let mut found: Vec<String> = Vec::new();
    for g in store.named_graphs() {
        if let NamedOrBlankNode::NamedNode(n) = g.context("read the store's graph names")? {
            if Addresses::root_of_graph_name(n.as_str()).is_some() {
                found.push(n.into_string());
            }
        }
    }
    found.sort();
    match found.as_slice() {
        [] => Ok(None),
        [one] => {
            let root = Addresses::root_of_graph_name(one).unwrap_or_default();
            Addresses::from_root(root)
                .map(Some)
                .with_context(|| format!("the store holds the graph <{one}>"))
        }
        many => Err(anyhow!(
            "the store holds {} Pan graphs under different roots, and it may hold one: {}. The store was not opened.",
            many.len(),
            many.iter().map(|g| format!("<{g}>")).collect::<Vec<_>>().join(", ")
        )),
    }
}

/// What belongs to one media object and to nothing else. See
/// [`Pan::belongings`].
pub(crate) struct Belongings {
    pub subject: NamedNode,
    /// Paths relative to the media root; a listed file may not exist.
    pub files: Vec<String>,
    /// The object first, then its thumbnail, references and records.
    pub nodes: Vec<NamedNode>,
    pub face_ids: Vec<String>,
    /// Every statement whose subject is one of `nodes`.
    pub statements: Vec<Quad>,
}

/// Write a file so that no reader ever sees it half done: bytes go to
/// `.<name>.partial` beside the target, then one `rename` puts it in place
/// (atomic on the same volume). A viewer watching the folder as images land
/// would otherwise read a large PNG mid-write and show the producer's
/// block, which comes first in the packet, without Pan's, which comes last.
///
/// Each write has its own `.partial`. Two stages finishing one image at the
/// same moment both rewrite its file; with one shared `.partial` name the
/// second would find it already renamed away ("No such file or directory"), and
/// the two could write into one file at once.
pub fn write_atomic(path: &Path, bytes: &[u8]) -> Result<()> {
    static SEQ: std::sync::atomic::AtomicU64 = std::sync::atomic::AtomicU64::new(0);
    let name = path
        .file_name()
        .and_then(|n| n.to_str())
        .ok_or_else(|| anyhow!("write_atomic: no file name in {}", path.display()))?;
    let n = SEQ.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    let tmp = path.with_file_name(format!(".{name}.{}-{n}.partial", std::process::id()));
    // Forced to disk before the rename, so a crash leaves either the old
    // file or the whole new one, never a renamed file with missing bytes.
    let written = (|| -> std::io::Result<()> {
        use std::io::Write;
        let mut f = fs::File::create(&tmp)?;
        f.write_all(bytes)?;
        f.sync_all()
    })();
    if let Err(e) = written {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("write {}", tmp.display()));
    }
    if let Err(e) = fs::rename(&tmp, path) {
        let _ = fs::remove_file(&tmp);
        return Err(e).with_context(|| format!("rename {} → {}", tmp.display(), path.display()));
    }
    Ok(())
}

/// The dates a producer may write in Pan's namespace, each at most one and
/// RFC3339 with a zone: when the media was made, and when its render was
/// asked for (pan.ttl 0.4.19 and 0.4.25).
pub const PRODUCER_DATES: [&str; 2] = ["mediaCreatedDate", "renderRequestDate"];

/// The date properties of pan.ttl, every one stored as `xsd:dateTime`, the
/// type declared for it, by every route and in every file Pan writes
/// (a date is a dateTime in the graph, never text; text
/// sorts by its characters, so two dates either side of a clock change order
/// wrongly, and text and typed values of one property sort apart). The
/// producer's two dates and Pan's own four. `retype_dates` brings what a
/// store already holds into line.
pub const TYPED_DATES: [&str; 6] = [
    "mediaCreatedDate",
    "renderRequestDate",
    "createdDate",
    "updatedDate",
    "producedDate",
    "enrichmentCompleteDate",
];

/// The literal a pan: property's value is stored as: `xsd:dateTime` for a
/// date, plain text for everything else written through this door.
pub(crate) fn pan_literal(local: &str, value: &str) -> Literal {
    if TYPED_DATES.contains(&local) {
        date_literal(value)
    } else {
        Literal::new_simple_literal(value)
    }
}

/// The literal a date is stored as: its RFC3339 text, typed `xsd:dateTime`.
pub(crate) fn date_literal(value: &str) -> Literal {
    Literal::new_typed_literal(value, NamedNode::new_unchecked(format!("{XSD_NS}dateTime")))
}

/// What `retype_dates` did to one property.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RetypedDates {
    /// The property's local name, `renderRequestDate`.
    pub property: String,
    /// Text values that are now `xsd:dateTime`.
    pub retyped: usize,
    /// Values that were `xsd:dateTime` already.
    pub already_typed: usize,
    /// Text values that are not an RFC3339 date with a zone: left as they
    /// were, and named so a person can look. The first 50.
    pub unreadable: Vec<String>,
    /// How many such values there are in all.
    pub unreadable_count: usize,
}

/// Accept an identity in any form a caller hands over — `<pan/Image/x>`, the
/// full IRI, or the bare id — and return the bare id. The id is the last
/// segment, so the store's root makes no difference: a store whose
/// addresses carry a squad and user still takes the address without them,
/// `https://subtexture.org/pan/Image/x`, from a caller that learned it earlier.
pub fn bare_id(given: &str) -> String {
    let s = given.trim();
    let s = s
        .strip_prefix('<')
        .and_then(|r| r.strip_suffix('>'))
        .unwrap_or(s);
    s.rsplit('/').next().unwrap_or(s).to_string()
}

/// The id alphabet: RFC 4648 base32, lowercased. Short, IRI/filename-safe.
const PAN_ID_ALPHABET: &[u8] = b"abcdefghijklmnopqrstuvwxyz234567";
const PAN_ID_LEN: usize = 8;

/// A candidate id: 8 random base32 chars (40 bits). Assigned, never
/// content-derived. Collision safety is the caller's loop against the store.
pub fn gen_pan_id() -> String {
    use rand::Rng;
    let mut rng = rand::thread_rng();
    (0..PAN_ID_LEN)
        .map(|_| PAN_ID_ALPHABET[rng.gen_range(0..PAN_ID_ALPHABET.len())] as char)
        .collect()
}

/// A caller-supplied id reaches filesystem paths — reject anything that is
/// not a bare token before it touches `Path::join`. The length bound keeps
/// `<id>.nq` and `YYYYMMDD-HHMMSS-<id>.png` under the 255-byte file name
/// limit; a set named by a producer can be long (a producer's set
/// names, up to about 100 characters, are the ImageSet ids).
pub(crate) fn validate_pan_id(id: &str) -> Result<()> {
    if id.is_empty() || id.len() > 200 {
        return Err(anyhow!("invalid id {id:?}"));
    }
    if !id
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return Err(anyhow!("invalid id {id:?}: only [A-Za-z0-9_-] allowed"));
    }
    Ok(())
}

/// The ontology CLASS of a media object from its MIME major type — the
/// Capitalized local name from pan.ttl, naming both the IRI path segment and
/// the rdf:type. Only declared classes are used; everything not image/* is
/// the base class Media until its class is declared.
pub(crate) fn media_class(media_type: &str) -> &str {
    match media_type.split('/').next() {
        Some("image") => "Image",
        // pan.ttl 0.4.22: MP4 and MOV are pan:Video.
        Some("video") => "Video",
        _ => "Media",
    }
}

pub(crate) fn media_subject_iri(addr: &Addresses, media_type: &str, id: &str) -> Result<NamedNode> {
    NamedNode::new(addr.instance_iri(media_class(media_type), id))
        .map_err(|e| anyhow!("invalid media IRI: {e}"))
}

pub(crate) fn pan_iri(local: &str) -> NamedNode {
    NamedNode::new(format!("{PAN_NS}{local}")).expect("valid pan IRI")
}

pub(crate) fn rdf_type() -> NamedNode {
    NamedNode::new(RDF_TYPE).expect("rdf:type")
}

/// Validate a vector index name before it reaches `Path::join` — one
/// directory component, safe charset, no separators (the traversal hole the
/// review caught).
fn validate_index_name(name: &str) -> Result<()> {
    if name.is_empty() {
        return Err(anyhow!("index name must not be empty"));
    }
    if name.len() > 128 {
        return Err(anyhow!("index name too long (max 128)"));
    }
    if name == "." || name == ".." {
        return Err(anyhow!("invalid index name: {name:?}"));
    }
    if !name
        .chars()
        .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_' | '.'))
    {
        return Err(anyhow!(
            "invalid index name {name:?}: only [A-Za-z0-9._-] allowed (no path separators)"
        ));
    }
    Ok(())
}

fn term_str(t: &Term) -> String {
    match t {
        Term::Literal(l) => l.value().to_string(),
        Term::NamedNode(n) => n.as_str().to_string(),
        Term::BlankNode(b) => b.as_str().to_string(),
        _ => format!("{t}"),
    }
}

/// One vector index, at `<hnsw_root>/<name>/`: a usearch HNSW file, the
/// id↔key map beside it (`keymap.json`), and the journal of what changed
/// since the file was written ([`INDEX_JOURNAL`]).
///
/// The file is never read into memory. It is mapped (`Index::view`), so its
/// pages are the operating system's to keep or drop like any file's, and an
/// index of gigabytes costs memory only for the parts being searched. A
/// mapped index cannot change, so what is added goes into a small index in
/// memory beside it (`added_since`), and what is taken out of the file is
/// only forgotten (`dead`): its key leaves the map, so no search or read
/// ever returns it. Now and then the three are folded into a new file
/// ([`VectorIndex::save`]) and the new file is mapped in place of the old.
///
/// Keys are unique across the file and the index beside it, so a key says
/// which of the two holds it. The dimension is fixed by the first vector
/// and, for an existing index, by the file.
struct VectorIndex {
    dim: usize,
    /// The index file, mapped; none before the first write of one, and none
    /// for an index being rebuilt, whose old file is not part of it.
    on_disk: Option<Index>,
    /// Everything added since the file was written, in memory.
    added_since: Index,
    /// Keys in the file whose vectors were taken out since it was written.
    dead: HashSet<u64>,
    id_to_key: HashMap<String, u64>,
    key_to_id: HashMap<u64, String>,
    next_key: u64,
    path: PathBuf,
    dirty: bool,
    /// When this copy of the index was opened, in milliseconds since the
    /// epoch, and every key added since, with when (in key order, so in time
    /// order). It answers "what was added since" without reading the graph.
    /// It is not saved: after a restart, a question about a time before
    /// `loaded_ms` is answered from the graph instead.
    loaded_ms: i64,
    added: Vec<(i64, u64)>,
    /// Changes (additions and removals) since the index file was last
    /// written. They are in the journal beside the file.
    unsaved: usize,
    /// The journal has records the disk has not been told to keep yet.
    journal_unsynced: bool,
}

/// The file beside an index that lists what changed since the index file
/// was last written, one record per change: a vector added under an id, or
/// an id taken out.
///
/// Writing the whole index file for every few new vectors costs its full
/// size each time, and an index of a large store is gigabytes. With the
/// journal a change costs one short append; the index file is written only
/// now and then ([`VectorIndex::save_is_due`]), and the changes in between
/// are read back from the journal at the next start.
const INDEX_JOURNAL: &str = "added.journal";

/// In a journal record, the length that marks a removal rather than a vector.
const JOURNAL_REMOVED: u32 = u32::MAX;

/// The index file is written again once this many changes wait in the
/// journal. Until then they cost memory (the index of additions) and time
/// at the next start (reading them back), both small at this size.
const SAVE_AFTER_CHANGES: usize = 8192;

/// A shared handle on one index. Each index has its own lock, so work on
/// one index (a search, an insert, a save of its whole file) never waits on
/// another. Lock order: the map of handles first, released before an index
/// lock is taken; never the map while holding an index, never two indexes.
type IndexHandle = Arc<Mutex<VectorIndex>>;

/// The settings every index is made with; only the dimension and how the
/// numbers are stored vary.
fn index_options(dim: usize, quantization: ScalarKind) -> IndexOptions {
    IndexOptions {
        dimensions: dim,
        metric: MetricKind::Cos,
        quantization,
        connectivity: 16,
        expansion_add: 128,
        expansion_search: 64,
        multi: false,
    }
}

/// How a new index file stores its numbers. Vectors of length one (the
/// image and face embeddings) lose nothing a cosine search can see in
/// 16-bit floats, and take half the room. Any other vector (raw features
/// whose size carries meaning) is kept in 32-bit floats.
fn quantization_for(lengths_are_one: bool) -> ScalarKind {
    if lengths_are_one {
        ScalarKind::F16
    } else {
        ScalarKind::F32
    }
}

impl VectorIndex {
    /// Take `id` out of this index, if it is there, and note it in the
    /// journal so it stays out across a restart.
    fn remove_id(&mut self, id: &str) {
        if self.forget(id) {
            if let Err(e) = self.journal_append(id, None) {
                // Without its record the removal is kept only by the next
                // write of the index file, so that write is made due at once.
                tracing::warn!(error = %format!("{e:#}"), "could not write the index journal; the index file will be written instead");
                self.unsaved = SAVE_AFTER_CHANGES;
            }
            self.unsaved += 1;
        }
    }

    /// Take `id` out, in memory only. True when it was there.
    fn forget(&mut self, id: &str) -> bool {
        let Some(key) = self.id_to_key.remove(id) else {
            return false;
        };
        self.key_to_id.remove(&key);
        if self.added_since.contains(key) {
            self.added_since.remove(key).ok();
        } else {
            self.dead.insert(key);
        }
        self.dirty = true;
        true
    }

    /// Put one vector in under `id`, in memory only. The vector goes into
    /// the index before the id is recorded, so an id is never listed as
    /// present without its vector.
    fn add_in_memory(&mut self, id: &str, vec: &[f32], index_name: &str) -> Result<()> {
        // A key the file already holds under no id is left by a save that
        // was cut off between its two files; step past it.
        while self.on_disk.as_ref().is_some_and(|f| f.contains(self.next_key)) || self.added_since.contains(self.next_key)
        {
            self.next_key += 1;
        }
        let key = self.next_key;
        let needed = self.added_since.size() + 1;
        if self.added_since.capacity() < needed {
            self.added_since.reserve((needed * 2).max(1024))?;
        }
        self.added_since
            .add(key, vec)
            .map_err(|e| anyhow!("usearch add (id {id}, index {index_name}): {e}"))?;
        self.next_key += 1;
        self.id_to_key.insert(id.to_string(), key);
        self.key_to_id.insert(key, id.to_string());
        self.added.push((chrono::Utc::now().timestamp_millis(), key));
        self.dirty = true;
        Ok(())
    }

    /// Put one vector in under `id` and note it in the journal, so it is
    /// kept across a restart without the index file being written.
    fn add(&mut self, id: &str, vec: &[f32], index_name: &str) -> Result<()> {
        self.add_in_memory(id, vec, index_name)?;
        if let Err(e) = self.journal_append(id, Some(vec)) {
            tracing::warn!(index = index_name, error = %format!("{e:#}"), "could not write the index journal; the index file will be written instead");
            self.unsaved = SAVE_AFTER_CHANGES;
        }
        self.unsaved += 1;
        Ok(())
    }

    /// The vector under `key` into `buf`. False when no vector is there.
    fn get(&self, key: u64, buf: &mut [f32]) -> Result<bool> {
        let found = if self.added_since.contains(key) {
            self.added_since.get(key, buf)?
        } else {
            match &self.on_disk {
                Some(file) if !self.dead.contains(&key) => file.get(key, buf)?,
                _ => 0,
            }
        };
        Ok(found > 0)
    }

    /// The `k` keys nearest `like` among those `keep` accepts, nearest
    /// first, with their cosine distances, searching with `ef` candidates.
    /// Keys taken out are never returned.
    fn nearest(&self, like: &[f32], k: usize, ef: usize, keep: impl Fn(u64) -> bool) -> Result<Vec<(u64, f32)>> {
        let live = |key: u64| self.key_to_id.contains_key(&key) && keep(key);
        let mut found: Vec<(u64, f32)> = Vec::new();
        for index in self.on_disk.iter().chain(std::iter::once(&self.added_since)) {
            if index.size() == 0 {
                continue;
            }
            index.change_expansion_search(ef);
            let m = index.filtered_search(like, k, live)?;
            found.extend(m.keys.iter().copied().zip(m.distances.iter().copied()));
        }
        found.sort_by(|a, b| a.1.total_cmp(&b.1));
        found.truncate(k);
        Ok(found)
    }

    fn journal_path(&self) -> PathBuf {
        self.path.with_file_name(INDEX_JOURNAL)
    }

    /// One journal record: the id's length and bytes, then the vector's
    /// length and its floats (or [`JOURNAL_REMOVED`] and nothing for a
    /// removal), all little-endian, written in one piece.
    fn journal_append(&mut self, id: &str, vec: Option<&[f32]>) -> Result<()> {
        use std::io::Write;
        let floats = vec.unwrap_or_default();
        let mut record = Vec::with_capacity(8 + id.len() + floats.len() * 4);
        record.extend_from_slice(&(id.len() as u32).to_le_bytes());
        record.extend_from_slice(id.as_bytes());
        let len = vec.map_or(JOURNAL_REMOVED, |v| v.len() as u32);
        record.extend_from_slice(&len.to_le_bytes());
        for x in floats {
            record.extend_from_slice(&x.to_le_bytes());
        }
        let path = self.journal_path();
        let mut file = fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(&path)
            .with_context(|| format!("open {}", path.display()))?;
        file.write_all(&record).with_context(|| format!("append to {}", path.display()))?;
        self.journal_unsynced = true;
        Ok(())
    }

    /// Tell the disk to keep what the journal holds. Called on a timer, not
    /// per vector: a killed pand loses nothing either way, and a machine
    /// that loses power loses at most the last few seconds, which the
    /// stages' own records let a rebuild recover.
    fn journal_sync(&mut self) {
        if self.journal_unsynced {
            if let Ok(file) = fs::File::open(self.journal_path()) {
                let _ = file.sync_all();
            }
            self.journal_unsynced = false;
        }
    }

    /// The length of the first vector the journal holds; None when it holds
    /// none.
    fn journal_dim(&self) -> Option<usize> {
        let bytes = fs::read(self.journal_path()).ok()?;
        let u32_at = |at: usize| -> Option<u32> { Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?)) };
        let mut at = 0usize;
        loop {
            let id_len = u32_at(at)? as usize;
            let len = u32_at(at + 4 + id_len)?;
            at += 8 + id_len;
            if len != JOURNAL_REMOVED {
                return Some(len as usize);
            }
        }
    }

    /// Make again, in order, the changes the journal lists. A record cut
    /// short at the end of the file, by a pand killed while writing it, is
    /// where the reading stops.
    fn journal_replay(&mut self, index_name: &str) -> Result<usize> {
        let Ok(bytes) = fs::read(self.journal_path()) else {
            return Ok(0);
        };
        let mut at = 0usize;
        let mut changes = 0usize;
        let u32_at = |at: usize| -> Option<u32> { Some(u32::from_le_bytes(bytes.get(at..at + 4)?.try_into().ok()?)) };
        loop {
            let Some(id_len) = u32_at(at).map(|n| n as usize) else { break };
            let Some(id) = bytes.get(at + 4..at + 4 + id_len).and_then(|b| std::str::from_utf8(b).ok()) else {
                break;
            };
            let Some(len) = u32_at(at + 4 + id_len) else { break };
            let start = at + 8 + id_len;
            if len == JOURNAL_REMOVED {
                at = start;
                if self.forget(id) {
                    changes += 1;
                }
                continue;
            }
            let dim = len as usize;
            let Some(raw) = bytes.get(start..start + dim * 4) else { break };
            at = start + dim * 4;
            if dim != self.dim || self.id_to_key.contains_key(id) {
                continue;
            }
            let vec: Vec<f32> = raw
                .chunks_exact(4)
                .map(|c| f32::from_le_bytes([c[0], c[1], c[2], c[3]]))
                .collect();
            self.add_in_memory(id, &vec, index_name)?;
            changes += 1;
        }
        self.unsaved = changes;
        Ok(changes)
    }

    /// Whether the index file should be written now: enough changes wait
    /// in the journal.
    fn save_is_due(&self) -> bool {
        self.dirty && self.unsaved >= SAVE_AFTER_CHANGES
    }

    /// A new, empty index for `name`, nothing read from disk. [`create`]
    /// opens the files beside it; [`Pan::rebuild_index`] fills one from the
    /// graph and saves it over whatever is there.
    fn empty(hnsw_root: &Path, name: &str, dim: usize) -> Result<Self> {
        validate_index_name(name)?;
        let dir = hnsw_root.join(name);
        fs::create_dir_all(&dir).context("create hnsw index dir")?;
        let path = dir.join("index.usearch");
        let added_since = Index::new(&index_options(dim, ScalarKind::F32))?;
        added_since.reserve(1024)?;
        Ok(Self {
            dim,
            on_disk: None,
            added_since,
            dead: HashSet::new(),
            id_to_key: HashMap::new(),
            key_to_id: HashMap::new(),
            next_key: 0,
            path,
            dirty: false,
            loaded_ms: chrono::Utc::now().timestamp_millis(),
            added: Vec::new(),
            unsaved: 0,
            journal_unsynced: false,
        })
    }

    /// Map the index file at `path`, which holds `dim`-long vectors stored
    /// as `quantization`.
    fn map_file(path: &Path, dim: usize, quantization: ScalarKind) -> Result<Index> {
        let path_text = path.to_str().ok_or_else(|| {
            anyhow!("vector index path {} is not valid UTF-8; the index library needs a UTF-8 path", path.display())
        })?;
        let file = Index::new(&index_options(dim, quantization))?;
        file.view(path_text).map_err(|e| anyhow!("{e}"))?;
        Ok(file)
    }

    fn create(hnsw_root: &Path, name: &str, dim: usize) -> Result<Self> {
        let mut vi = Self::empty(hnsw_root, name, dim)?;
        // A save that never finished leaves its `.partial` beside the index;
        // the pair in place is whole, so the leftover is only disk.
        for leftover in [".index.usearch.partial", ".keymap.json.partial"] {
            let _ = fs::remove_file(vi.path.with_file_name(leftover));
        }
        if vi.path.exists() {
            let damaged = |e: &dyn std::fmt::Display| {
                anyhow!(
                    "the vector index file {} cannot be read ({e}). The file is damaged, most \
                     likely cut short when the process writing it was killed. Build it again \
                     from the vectors on disk: POST /stores/<store>/indexes/{name}/rebuild",
                    vi.path.display()
                )
            };
            let path_text = vi.path.to_string_lossy().into_owned();
            let head = Index::metadata(&path_text).map_err(|e| damaged(&e))?;
            let file_dim = head.dimensions as usize;
            let file = Self::map_file(&vi.path, file_dim, head.quantization).map_err(|e| damaged(&e))?;
            if file_dim != 0 && file_dim != vi.dim {
                vi.dim = file_dim;
                vi.added_since = Index::new(&index_options(file_dim, ScalarKind::F32))?;
                vi.added_since.reserve(1024)?;
            }
            vi.on_disk = Some(file);
            let map_path = vi.path.with_file_name("keymap.json");
            if map_path.exists() {
                let raw = fs::read_to_string(&map_path)?;
                let m: HashMap<String, u64> = serde_json::from_str(&raw)?;
                vi.next_key = m.values().copied().max().map(|m| m + 1).unwrap_or(0);
                for (id, key) in &m {
                    vi.key_to_id.insert(*key, id.clone());
                }
                vi.id_to_key = m;
            }
        } else if vi.dim == 0 {
            // Opened for reading, and never saved: the journal's first
            // vector says how long they are, or every record would be
            // skipped as the wrong length.
            if let Some(d) = vi.journal_dim().filter(|d| *d != 0) {
                vi.dim = d;
                vi.added_since = Index::new(&index_options(d, ScalarKind::F32))?;
                vi.added_since.reserve(1024)?;
            }
        }
        let replayed = vi.journal_replay(name)?;
        if replayed > 0 {
            tracing::info!(index = name, changes = replayed, "made again from the index journal");
        }
        Ok(vi)
    }

    /// Fold what was added and taken out into a new index file, and map it
    /// in place of the old one.
    ///
    /// The old file is read whole into memory for the length of the fold,
    /// the only time it is. The new one is written so that a kill at any
    /// moment leaves the pair on disk whole: each file goes to
    /// `.<name>.partial` beside its target, then one rename puts it in
    /// place. The index goes first and the key map second: a crash between
    /// the two leaves a vector under a key the map does not name, which
    /// search skips and a rebuild drops. The other order would leave an id
    /// the map names but the index lacks, and that node would never be
    /// added again.
    ///
    /// The journal is emptied last, once both files are in place: until
    /// then it still lists everything they might lack.
    fn save(&mut self) -> Result<()> {
        let mut new_keys: Vec<u64> = self.key_to_id.keys().copied().filter(|k| self.added_since.contains(*k)).collect();
        new_keys.sort_unstable();
        let mut vectors = vec![0f32; new_keys.len() * self.dim];
        for (key, slot) in new_keys.iter().zip(vectors.chunks_exact_mut(self.dim.max(1))) {
            self.added_since.get(*key, slot)?;
        }
        let quantization = match &self.on_disk {
            Some(file) => file.scalar_kind(),
            None => quantization_for(
                !new_keys.is_empty()
                    && vectors.chunks_exact(self.dim.max(1)).all(|v| (v.iter().map(|x| x * x).sum::<f32>().sqrt() - 1.0).abs() < 1e-3),
            ),
        };
        let folded = Index::new(&index_options(self.dim, quantization))?;
        if self.on_disk.is_some() {
            folded
                .load(&self.path.to_string_lossy())
                .map_err(|e| anyhow!("read {} to fold the new vectors in: {e}", self.path.display()))?;
        }
        for key in &self.dead {
            folded.remove(*key).ok();
        }
        folded.reserve(folded.size() + new_keys.len())?;
        for (key, vec) in new_keys.iter().zip(vectors.chunks_exact(self.dim.max(1))) {
            folded.add(*key, vec).map_err(|e| anyhow!("usearch add (key {key}) while writing {}: {e}", self.path.display()))?;
        }
        let tmp = self.path.with_file_name(".index.usearch.partial");
        let tmp_text = tmp.to_str().ok_or_else(|| {
            anyhow!(
                "vector index path {} is not valid UTF-8; the index library needs a UTF-8 path",
                tmp.display()
            )
        })?;
        folded.save(tmp_text).map_err(|e| anyhow!("write {}: {e}", tmp.display()))?;
        drop(folded);
        if let Err(e) = fs::rename(&tmp, &self.path) {
            let _ = fs::remove_file(&tmp);
            return Err(e).with_context(|| format!("rename {} → {}", tmp.display(), self.path.display()));
        }
        write_atomic(&self.path.with_file_name("keymap.json"), serde_json::to_string(&self.id_to_key)?.as_bytes())?;
        let journal = self.journal_path();
        if journal.exists() {
            fs::File::create(&journal).with_context(|| format!("empty {}", journal.display()))?;
        }
        // The new file is in place: map it, and start the index of
        // additions over.
        self.on_disk = Some(Self::map_file(&self.path, self.dim, quantization)?);
        self.added_since = Index::new(&index_options(self.dim, ScalarKind::F32))?;
        self.added_since.reserve(1024)?;
        self.dead.clear();
        self.unsaved = 0;
        self.journal_unsynced = false;
        Ok(())
    }
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct SearchHit {
    pub id: String,
    pub score: f32,
}

/// One index's vectors, copied out whole: `ids.len()` rows of `dim` floats,
/// row-major in `data`, in key order.
pub struct VectorRows {
    pub dim: usize,
    pub ids: Vec<String>,
    pub data: Vec<f32>,
}

/// One index's part of a [`Pan::score_store`] request: a weight row per head,
/// each as long as the index's vectors.
#[derive(Debug, Clone, serde::Deserialize, utoipa::ToSchema)]
pub struct ScoreIndex {
    pub index: String,
    pub heads: Vec<Vec<f32>>,
    /// An index only some images have (a face, a person): an image without
    /// a vector here is still scored, this index adding nothing for it.
    /// Default false: an image missing the vector is not scored.
    #[serde(default)]
    pub optional: bool,
    /// For an optional index: one number per head, added only when the
    /// image HAS a vector here, so a model can tell "no face" from "a face
    /// whose features sum to zero". Absent = nothing added.
    #[serde(default)]
    pub present_bias: Option<Vec<f32>>,
}

/// What [`Pan::score_store`] scores with, and what it hands back.
#[derive(Debug, Clone, Default)]
pub struct ScoreRequest {
    pub indexes: Vec<ScoreIndex>,
    pub bias: Vec<f32>,
    pub exclude_rejected: bool,
    pub exclude_ids: Vec<String>,
    pub set_id: Option<String>,
    pub top: usize,
    pub gray_zone: usize,
    pub random: usize,
    pub include_all_scores: bool,
}

/// One image's score: the mean and spread of its heads' probabilities, and
/// its percentile among everything scored in the same call.
#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct ScoredImage {
    pub id: String,
    pub mean: f64,
    pub std: f64,
    pub percentile: f64,
}

#[derive(Debug, Clone, serde::Serialize, utoipa::ToSchema)]
pub struct ScoreResult {
    /// Images scored.
    pub scored: usize,
    /// Images in the first index left out by the gates: rejected, named in
    /// exclude_ids, or outside the set.
    pub excluded: usize,
    /// Images passing the gates but lacking a vector in one of the indexes.
    pub missing_vectors: usize,
    pub milliseconds: u64,
    pub top: Vec<ScoredImage>,
    pub gray_zone: Vec<ScoredImage>,
    pub random: Vec<ScoredImage>,
    /// Every scored image, when include_all_scores was asked.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub all: Option<Vec<ScoredImage>>,
}

/// A dot product written so the compiler vectorises it: eight running sums.
fn dot_f32(a: &[f32], b: &[f32]) -> f32 {
    let mut acc = [0f32; 8];
    let (ca, cb) = (a.chunks_exact(8), b.chunks_exact(8));
    let tail: f32 = ca.remainder().iter().zip(cb.remainder()).map(|(x, y)| x * y).sum();
    for (x, y) in ca.zip(cb) {
        for i in 0..8 {
            acc[i] += x[i] * y[i];
        }
    }
    acc.iter().sum::<f32>() + tail
}

#[derive(Debug, Clone, Copy, serde::Serialize)]
pub struct IndexStats {
    pub dim: usize,
    pub count: usize,
}

/// What [`Pan::rebuild_index`] did.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct IndexRebuild {
    pub index: String,
    pub dim: usize,
    /// Vectors now in the index: one per record in the graph whose `.npy`
    /// was on disk.
    pub vectors: usize,
    /// Records in the graph whose `.npy` was not on disk. They are left out;
    /// `missing_sample` names up to twenty of them by their `pan:vectorPath`.
    pub missing: usize,
    pub missing_sample: Vec<String>,
    pub seconds: f64,
}

/// What [`Pan::forget_enrichment`] removed.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct ForgetReport {
    pub files_removed: usize,
    pub facts_removed: usize,
}

/// What [`Pan::rename_namespace`] did: how many images had their file
/// rewritten and how many facts moved.
#[derive(Debug, Default, Clone, serde::Serialize)]
pub struct RenameReport {
    pub images: usize,
    pub quads: usize,
}

/// What `add_xmp` did: the statements the fragment carried, how many were
/// new to the graph (the rest were already there), the Description
/// elements appended to the file, and any sets made on the way.
#[derive(Debug, Clone, serde::Serialize)]
pub struct AddedXmp {
    pub id: String,
    pub iri: String,
    pub statements: usize,
    pub inserted: usize,
    pub descriptions: usize,
    pub imagesets_made: Vec<String>,
    /// VideoSets the file named that did not exist and were made for it.
    pub videosets_made: Vec<String>,
}

#[derive(Debug, Clone, serde::Serialize)]
pub struct PutResult {
    /// The assigned identity, bare — new on EVERY put.
    pub id: String,
    /// The full IRI written for this object (`pan:id`).
    pub iri: String,
    pub media_path: String,
    /// Where the bytes as delivered were kept, when the arrival was not PNG
    /// and was converted (`img/original/…`). None = the arrival was stored as is.
    pub original_path: Option<String>,
    pub created_date: String,
    pub width: Option<u32>,
    pub height: Option<u32>,
    /// False = the bytes could not be decoded as an image (still stored).
    pub thumbnail: bool,
    /// Statements read from the XMP the file arrived with (a producer's own
    /// block, an Adobe block, …) and loaded into the graph.
    pub statements: usize,
    /// Sets the file named with `pan:relatedToId <pan/ImageSet/id>` that did
    /// not exist and were made for it (issue #69). Empty when every named
    /// set already existed or none was named.
    pub imagesets_made: Vec<String>,
    /// VideoSets the file named that did not exist and were made for it.
    pub videosets_made: Vec<String>,
}

/// How much of each kind a store holds, read from the graph alone: the
/// number of images, and for each derived kind the number of images that
/// have at least one record of it. `pending_*` is images minus that.
/// The scene fields of pan.ttl 0.3.4, in the order the file writes them.
/// A JSON key from the caption model must be one of these, a caption, or
/// sceneObjects; anything else is refused (the ontology is the whole of what
/// Pan may say). The test below checks every name here against pan.ttl.
pub const SCENE_FIELDS: [&str; 13] = [
    "sceneCamera",
    "sceneFraming",
    "scenePosture",
    "sceneGaze",
    "sceneExpression",
    "sceneAction",
    "sceneEnergy",
    "sceneMood",
    "sceneLighting",
    "sceneStyle",
    "sceneMedium",
    "sceneLocation",
    "sceneSubjectOrientation",
];

/// What the caption model says about how good the image IS, as opposed to
/// what is in it: three scores from 0 to 100 and the sentence behind each.
/// Asked for in the same
/// call as everything else, since the encoder has already turned the pixels
/// into tokens. All three run the same direction: high is good.
pub const JUDGEMENT_FIELDS: [&str; 6] = [
    "imageTechnicalScore",
    "imageTechnicalCritique",
    "imageAestheticScore",
    "imageAestheticCritique",
    "imageAnatomyScore",
    "imageAnatomyCritique",
];

/// Every property the caption stage writes on the object.
pub const PERCEPTION_FIELDS: [&str; 23] = [
    "shortCaption",
    "longCaption",
    "sceneObjects",
    "sceneCamera",
    "sceneFraming",
    "scenePosture",
    "sceneGaze",
    "sceneExpression",
    "sceneAction",
    "sceneEnergy",
    "sceneMood",
    "sceneLighting",
    "sceneStyle",
    "sceneMedium",
    "sceneLocation",
    "sceneSubjectOrientation",
    "imageTechnicalScore",
    "imageTechnicalCritique",
    "imageAestheticScore",
    "imageAestheticCritique",
    "imageAnatomyScore",
    "imageAnatomyCritique",
    // The prompt that produced the captions riding on this object.
    // Written by the caption stage, not by the model.
    "modelPromptPath",
];

/// The PNG text chunk a diffusion user interface writes its whole request
/// into. Pan copies the chunk through untouched and also keeps its text as
/// one string on the object.
pub const RENDER_REQUEST_CHUNK: &str = "parameters";

/// Fields Pan itself writes about a media object at ingest or at stage
/// completion. A person may never set these by hand.
pub const STRUCTURAL_FIELDS: [&str; 11] = [
    "mediaPath",
    "mediaType",
    "sourceFile",
    "imageSha256Hash",
    "width",
    "height",
    "createdDate",
    // When the file was last written, by any route (pan.ttl 0.4.20).
    // Equal to createdDate at ingest; `touch` moves it on every
    // rewrite of the file.
    "updatedDate",
    // When the media itself was made, from its own metadata (pan.ttl
    // 0.4.19). Recorded at ingest; like every declared
    // image field it may be set or added afterwards.
    "mediaCreatedDate",
    "enrichmentCompleteDate",
    "renderRequestInformation",
];

/// One property pan.ttl declares on a media object: its local name and the
/// datatype the ontology declares for it (`xsd:integer`, `xsd:boolean`,
/// `xsd:string`, `xsd:dateTime`, `xsd:decimal`, or a bounded datatype such
/// as `pan:RatingValue`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SettableField {
    pub local: String,
    pub range: String,
}

/// Every `owl:DatatypeProperty` pan.ttl declares, as (local name, domain,
/// range), read from the ontology text. The one list every roster that
/// claims to be "what the ontology declares" is built from.
fn declared_datatype_properties() -> Vec<(String, String, String)> {
    static PARSED: std::sync::OnceLock<Vec<(String, String, String)>> = std::sync::OnceLock::new();
    PARSED.get_or_init(parse_datatype_properties).clone()
}

fn parse_datatype_properties() -> Vec<(String, String, String)> {
    let mut out = Vec::new();
    for chunk in PAN_ONTOLOGY_TTL.split("\npan:").skip(1) {
        let Some(name_end) = chunk.find(' ') else {
            continue;
        };
        let local = &chunk[..name_end];
        let rest = &chunk[name_end..];
        if !rest.starts_with(" a owl:DatatypeProperty") {
            continue;
        }
        let block = match rest.find(" .\n") {
            Some(e) => &rest[..e],
            None => rest,
        };
        let token_after = |key: &str| -> Option<&str> {
            let k = block.find(key)? + key.len();
            block[k..]
                .split(|c: char| c.is_whitespace() || c == ';')
                .next()
                .filter(|t| !t.is_empty())
        };
        let domain = token_after("rdfs:domain ").unwrap_or("");
        let range = token_after("rdfs:range ").unwrap_or("xsd:string");
        out.push((local.to_string(), domain.to_string(), range.to_string()));
    }
    out.sort();
    out
}

/// The properties a caller may set on a media object (`pan set`,
/// `POST /media/{id}/set`), read from the compiled ontology: every
/// `owl:DatatypeProperty` whose domain is pan:Media or pan:Image. That
/// includes the fields the caption stage writes and the fields pand writes
/// at ingest: a person may overwrite any declared fact.
/// What is checked is the value, against the declared type. A new
/// field is declared in pan.ttl, never added here.
pub fn settable_fields() -> Vec<SettableField> {
    declared_datatype_properties()
        .into_iter()
        // Every property declared on an image or on any media, plus the two
        // person-written fields declared on the shared parent pan:Node:
        // pan:description, the place to say something about a Thing in your
        // own words (pan.ttl 0.4.23), and pan:title,
        // its one-line name (pan.ttl 0.4.28). The other
        // pan:Node properties (model, producedDate, width, …) are pand's,
        // and so are the pan:Video ones (duration, frameRate).
        .filter(|(local, domain, _)| {
            domain == "pan:Media"
                || domain == "pan:Image"
                || local == "description"
                || local == "title"
        })
        .map(|(local, _, range)| SettableField { local, range })
        .collect()
}

/// The properties pan.ttl declares on pan:Video and nothing else: read from
/// the file by pand, written into the file's XMP, never set by a caller.
pub fn video_fields() -> Vec<String> {
    declared_datatype_properties()
        .into_iter()
        .filter(|(_, domain, _)| domain == "pan:Video")
        .map(|(local, _, _)| local)
        .collect()
}

/// The inclusive bounds a bounded integer datatype declares in pan.ttl
/// (`owl:withRestrictions ( [ xsd:minInclusive 0 ] [ xsd:maxInclusive 5 ] )`).
fn integer_bounds(datatype_local: &str) -> Option<(i64, i64)> {
    let start = PAN_ONTOLOGY_TTL.find(&format!("\npan:{datatype_local} a rdfs:Datatype"))?;
    let block = &PAN_ONTOLOGY_TTL[start..];
    let block = &block[..block.find(" .\n").unwrap_or(block.len())];
    let num = |key: &str| -> Option<i64> {
        let k = block.find(key)? + key.len();
        block[k..]
            .split(|c: char| !c.is_ascii_digit() && c != '-')
            .find(|t| !t.is_empty())?
            .parse()
            .ok()
    };
    Some((num("xsd:minInclusive ")?, num("xsd:maxInclusive ")?))
}

const XSD_NS: &str = "http://www.w3.org/2001/XMLSchema#";

/// Turn a JSON value into the RDF literal the declared range asks for, or say
/// plainly what was expected. A JSON string holding a number or `true`/`false`
/// is accepted, so the command line can pass everything as text.
fn literal_for(
    field: &SettableField,
    value: &serde_json::Value,
) -> std::result::Result<Literal, String> {
    let as_text = || match value {
        serde_json::Value::String(s) => s.trim().to_string(),
        other => other.to_string(),
    };
    let typed = |v: String, dt: &str| {
        Literal::new_typed_literal(v, NamedNode::new_unchecked(format!("{XSD_NS}{dt}")))
    };
    match field.range.as_str() {
        "xsd:integer" => match as_text().parse::<i64>() {
            Ok(n) => Ok(typed(n.to_string(), "integer")),
            Err(_) => Err(format!(
                "{} expects a whole number, got {value}",
                field.local
            )),
        },
        "xsd:boolean" => match as_text().as_str() {
            "true" => Ok(typed("true".into(), "boolean")),
            "false" => Ok(typed("false".into(), "boolean")),
            _ => Err(format!(
                "{} expects true or false, got {value}",
                field.local
            )),
        },
        "xsd:decimal" => match as_text().parse::<f64>() {
            Ok(_) => Ok(typed(as_text(), "decimal")),
            Err(_) => Err(format!("{} expects a number, got {value}", field.local)),
        },
        // The same check an arriving file meets: a date the graph can order,
        // RFC3339 with its zone. Free text such as "yesterday" is refused:
        // nothing downstream could sort it.
        "xsd:dateTime" => match value {
            serde_json::Value::String(s) if !s.trim().is_empty() => {
                match chrono::DateTime::parse_from_rfc3339(s.trim()) {
                    Ok(_) => Ok(typed(s.trim().to_string(), "dateTime")),
                    Err(e) => Err(format!(
                        "{} expects an RFC3339 date with a zone, like 2026-11-12T09:14:02-08:00; got {value} ({e})",
                        field.local
                    )),
                }
            }
            _ => Err(format!(
                "{} expects an RFC3339 date with a zone, like 2026-11-12T09:14:02-08:00; got {value}",
                field.local
            )),
        },
        "xsd:string" => match value {
            serde_json::Value::String(s) => Ok(Literal::new_simple_literal(s.as_str())),
            _ => Err(format!("{} expects text, got {value}", field.local)),
        },
        other => {
            // A pan-declared bounded datatype, e.g. pan:RatingValue.
            let local = other.strip_prefix("pan:").unwrap_or(other);
            match integer_bounds(local) {
                Some((lo, hi)) => match as_text().parse::<i64>() {
                    Ok(n) if (lo..=hi).contains(&n) => Ok(typed(n.to_string(), "integer")),
                    Ok(n) => Err(format!(
                        "{} expects a whole number from {lo} to {hi}, got {n}",
                        field.local
                    )),
                    Err(_) => Err(format!(
                        "{} expects a whole number from {lo} to {hi}, got {value}",
                        field.local
                    )),
                },
                None => Err(format!(
                    "{} has range {other}, which pan set does not know how to write",
                    field.local
                )),
            }
        }
    }
}

fn not_settable(local: &str) -> anyhow::Error {
    let names: Vec<String> = settable_fields().into_iter().map(|f| f.local).collect();
    anyhow!(
        "{local} is not a property pan.ttl declares on an image; declared: {}; and relatedToId=<pan/ImageSet/id> (or an image or video id) to link it to another thing in the same store",
        names.join(", ")
    )
}

/// The link targets a `relatedToId` value names: one string, or a JSON list
/// of strings, each `<pan/Class/id>` or the full IRI.
fn link_values(value: &serde_json::Value) -> Result<Vec<String>> {
    match value {
        serde_json::Value::String(s) => Ok(vec![s.trim().to_string()]),
        serde_json::Value::Array(items) => items
            .iter()
            .map(|v| match v {
                serde_json::Value::String(s) => Ok(s.trim().to_string()),
                other => Err(anyhow!(
                    "relatedToId expects <pan/Class/id> values, got {other}"
                )),
            })
            .collect(),
        other => Err(anyhow!(
            "relatedToId expects a reference like <pan/ImageSet/id>, got {other}"
        )),
    }
}

/// `<pan/Class/id>` or the full IRI as a node, without looking it up. A
/// reference resolves against the store's root; a full Pan address in the
/// shape with no squad and user names this store's own thing.
fn link_node(addr: &Addresses, text: &str) -> Result<NamedNode> {
    let iri = if text.starts_with("https://") || text.starts_with("http://") {
        addr.own_form(text.trim())
    } else {
        addr.iri_from_bracket(text).ok_or_else(|| {
            anyhow!(
                "relatedToId={text} is not a reference; write it as <pan/ImageSet/id>, <pan/VideoSet/id>, <pan/Image/id> or <pan/Video/id>. Nothing was changed."
            )
        })?
    };
    NamedNode::new(iri)
        .map_err(|e| anyhow!("relatedToId={text} is not a valid IRI ({e}). Nothing was changed."))
}

/// What the caption stage learned about one object: the model's JSON answer,
/// checked against the vocabulary.
#[derive(Debug, Clone, Default, PartialEq)]
pub struct Perception {
    pub short_caption: String,
    pub long_caption: String,
    pub scene_objects: Vec<String>,
    pub scene: Vec<(String, String)>,
    /// The prompt file that asked for this answer, relative to the prompts
    /// directory. pand fills it in; the model never
    /// sends it. Rides on the object so an image says which prompt described
    /// it, and on the Caption record beside it.
    pub prompt_path: String,
    /// Keys the model answered with that pan.ttl does not declare. Not
    /// stored; carried so the caller can log them against the image.
    pub dropped_keys: Vec<String>,
}

impl Perception {
    /// Parse the caption model's answer: one JSON object (a ```json fence
    /// around it is tolerated) whose keys are property names. A key the
    /// ontology does not declare is dropped and named in `dropped_keys`;
    /// the rest of the answer is kept.
    pub fn parse(answer: &str) -> std::result::Result<Self, String> {
        let s = answer.trim();
        let start = s.find('{').ok_or("answer has no JSON object")?;
        let end = s.rfind('}').ok_or("answer has no JSON object")?;
        if end < start {
            return Err("answer has no JSON object".into());
        }
        let v: serde_json::Value = serde_json::from_str(&s[start..=end])
            .map_err(|e| format!("answer is not valid JSON: {e}"))?;
        let serde_json::Value::Object(m) = v else {
            return Err("answer is not a JSON object".into());
        };
        let mut out = Perception::default();
        for (k, v) in &m {
            match k.as_str() {
                "shortCaption" => {
                    out.short_caption = v.as_str().unwrap_or_default().trim().to_string()
                }
                "longCaption" => {
                    out.long_caption = v.as_str().unwrap_or_default().trim().to_string()
                }
                "sceneObjects" => {
                    let items: Vec<String> = match v {
                        serde_json::Value::Array(a) => a
                            .iter()
                            .filter_map(|x| x.as_str())
                            .map(str::to_string)
                            .collect(),
                        serde_json::Value::String(s) => s.split(',').map(str::to_string).collect(),
                        _ => return Err("sceneObjects must be a list of strings".into()),
                    };
                    for raw in items {
                        let n = raw
                            .trim()
                            .trim_matches(|c: char| c == '.' || c == ';')
                            .trim()
                            .to_lowercase();
                        if !n.is_empty() && n.len() <= 40 && !out.scene_objects.contains(&n) {
                            out.scene_objects.push(n);
                        }
                    }
                }
                // Stored as the model wrote it. Pan does not check a value
                // against the range the prompt asked for: judging a model's
                // answer is not the media store's job.
                other if SCENE_FIELDS.contains(&other) || JUDGEMENT_FIELDS.contains(&other) => {
                    let val = match v {
                        serde_json::Value::String(s) => s.trim().to_string(),
                        serde_json::Value::Null => String::new(),
                        x => x.to_string(),
                    };
                    if !val.is_empty() && !val.eq_ignore_ascii_case("N/A") {
                        out.scene.push((other.to_string(), val));
                    }
                }
                // A key pan.ttl does not declare is not stored: the ontology
                // comes first, and nothing undeclared is written. The declared
                // keys in the same answer are kept. The dropped name goes back
                // to the caller, which logs it with the image it came from.
                other => out.dropped_keys.push(other.to_string()),
            }
        }
        Ok(out)
    }
}

#[cfg(test)]
mod ontology_copy_tests {
    use super::*;

    #[test]
    fn writes_the_compiled_ontology_verbatim() {
        let dir = std::env::temp_dir().join(format!("pan-ontology-copy-{}", std::process::id()));
        let _ = fs::remove_dir_all(&dir);
        let path = write_ontology_copy(&dir.join("ontology")).unwrap();
        assert_eq!(path, dir.join("ontology").join("pan.ttl"));
        assert_eq!(fs::read_to_string(&path).unwrap(), PAN_ONTOLOGY_TTL);
        assert!(!ontology_version().is_empty() && ontology_version() != "?");
        // The base it stands on is written beside it.
        assert_eq!(
            fs::read_to_string(dir.join("ontology").join("subtexture.ttl")).unwrap(),
            SUBTEXTURE_ONTOLOGY_TTL
        );
        fs::remove_dir_all(&dir).unwrap();
    }

    /// Pan's one parent is the base. Both files parse,
    /// no statement in either names another application's ontology, and
    /// every base property pan.ttl bridges to is declared in the base.
    #[test]
    fn pan_ttl_names_the_base_and_no_other_application() {
        use oxigraph::io::{RdfFormat, RdfParser};
        let store = oxigraph::store::Store::new().unwrap();
        for ttl in [PAN_ONTOLOGY_TTL, SUBTEXTURE_ONTOLOGY_TTL] {
            store
                .load_from_reader(RdfParser::from_format(RdfFormat::Turtle), ttl.as_bytes())
                .unwrap();
        }
        for q in store.iter() {
            let q = q.unwrap().to_string();
            for other in ["ontology/git-lex/", "ontology/ravel/", "ontology/copia/"] {
                assert!(!q.contains(other), "{q}");
            }
        }
        let ask = |sparql: &str| match oxigraph::sparql::SparqlEvaluator::new()
            .parse_query(sparql)
            .unwrap()
            .on_store(&store)
            .execute()
            .unwrap()
        {
            oxigraph::sparql::QueryResults::Boolean(b) => b,
            _ => unreachable!(),
        };
        let pre = "PREFIX pan: <https://subtexture.org/ontology/pan/> \
                   PREFIX s: <https://subtexture.org/ontology/subtexture/> \
                   PREFIX owl: <http://www.w3.org/2002/07/owl#> \
                   PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#> ";
        assert!(ask(&format!("{pre} ASK {{ pan:Node rdfs:subClassOf s:Thing }}")));
        // pan.ttl 0.4.29: a query, under the base's.
        assert!(ask(&format!("{pre} ASK {{ pan:Query rdfs:subClassOf s:Query , pan:Node }}")));
        for (pan, base) in [
            ("id", "id"),
            ("createdDate", "createdDate"),
            ("updatedDate", "updatedDate"),
            ("relatedToId", "relatedToId"),
            ("description", "description"),
            ("title", "title"),
            ("sparql", "sparql"),
        ] {
            assert!(
                ask(&format!(
                    "{pre} ASK {{ pan:{pan} owl:equivalentProperty s:{base} . s:{base} rdfs:domain ?base_class }}"
                )),
                "pan:{pan}"
            );
        }
        assert!(!ask(&format!(
            "{pre} ASK {{ ?p owl:equivalentProperty ?b FILTER(!STRSTARTS(STR(?b), STR(s:))) }}"
        )));
    }
}

#[cfg(test)]
mod perception_tests {
    use super::*;

    /// The scores are stored as the model wrote them. Pan does not check
    /// them against the range the prompt asked for.
    #[test]
    fn the_image_scores_are_stored_as_answered() {
        let ok = Perception::parse(
            r#"{"shortCaption":"A wolf.","longCaption":"A grey wolf on a ridge.","imageTechnicalScore":88,"imageTechnicalCritique":"Sharp, slight highlight clipping.","imageAestheticScore":"82.5","imageAestheticCritique":"Strong diagonal, crowded left edge."}"#,
        )
        .unwrap();
        let get = |k: &str| {
            ok.scene
                .iter()
                .find(|(p, _)| p == k)
                .map(|(_, v)| v.clone())
        };
        assert_eq!(get("imageTechnicalScore").as_deref(), Some("88"));
        assert_eq!(get("imageAestheticScore").as_deref(), Some("82.5"));
        assert_eq!(
            get("imageTechnicalCritique").as_deref(),
            Some("Sharp, slight highlight clipping.")
        );

        // Out of the range the prompt asked for, and stored anyway: the
        // caption is not thrown away over one number.
        let over = Perception::parse(
            r#"{"shortCaption":"A wolf.","longCaption":"A wolf.","imageAestheticScore":150}"#,
        )
        .unwrap();
        assert!(over
            .scene
            .iter()
            .any(|(p, v)| p == "imageAestheticScore" && v == "150"));
    }

    #[test]
    fn every_perception_field_is_declared_in_the_ontology() {
        for f in PERCEPTION_FIELDS {
            assert!(
                PAN_ONTOLOGY_TTL.contains(&format!("\npan:{f} a owl:DatatypeProperty")),
                "pan:{f} is not declared in pan.ttl"
            );
        }
    }

    #[test]
    fn imageset_vocabulary_is_declared_in_the_ontology() {
        // The set class under subtexture:Set and its description. Membership
        // is pan:relatedToId from the image to the set. The class is ImageSet,
        // under a pan:MediaSet parent that has no instances yet.
        for decl in [
            "\npan:MediaSet a owl:Class",
            "\npan:ImageSet a owl:Class",
            "\npan:description a owl:DatatypeProperty",
        ] {
            assert!(
                PAN_ONTOLOGY_TTL.contains(decl),
                "missing in pan.ttl: {decl}"
            );
        }
    }

    #[test]
    fn instance_vocabulary_is_declared_in_the_ontology() {
        // pan.ttl 0.4.1: the deployment node and its
        // six properties, declared ahead of the code that will write them.
        for decl in [
            "\npan:Instance a owl:Class ;\n    rdfs:subClassOf pan:Node",
            "\npan:primaryGraph a owl:DatatypeProperty",
            "\npan:localGraph a owl:DatatypeProperty",
            "\npan:fsRoot a owl:DatatypeProperty",
            "\npan:sourceFormat a owl:DatatypeProperty",
            "\npan:instanceMode a owl:DatatypeProperty",
            "\npan:listenPort a owl:DatatypeProperty",
        ] {
            assert!(
                PAN_ONTOLOGY_TTL.contains(decl),
                "missing in pan.ttl: {decl}"
            );
        }
    }

    #[test]
    fn settable_fields_are_every_declared_image_property() {
        // pan set accepts every property pan.ttl declares
        // on an image, the curation fields and the ones pand or the caption
        // stage write alike. Only the value is checked.
        let names: Vec<String> = settable_fields().into_iter().map(|f| f.local).collect();
        for expected in [
            "isPicked",
            "isRejected",
            "rating",
            "shortCaption",
            "mediaCreatedDate",
            "mediaPath",
            "description",
            "title",
        ] {
            assert!(
                names.contains(&expected.to_string()),
                "{expected} missing from {names:?}"
            );
        }
        // Properties declared on pan:Node rather than on an image are not in
        // the list: enrichmentModel, path, producedDate, modelPromptPath.
        for node_only in ["enrichmentModel", "path", "producedDate", "modelPromptPath"] {
            assert!(
                !names.contains(&node_only.to_string()),
                "{node_only} is on pan:Node, not on an image"
            );
        }
        let rating = settable_fields()
            .into_iter()
            .find(|f| f.local == "rating")
            .unwrap();
        assert_eq!(rating.range, "pan:RatingValue");
        assert_eq!(integer_bounds("RatingValue"), Some((0, 5)));
    }

    #[test]
    fn values_are_checked_against_the_declared_range() {
        let rating = SettableField {
            local: "rating".into(),
            range: "pan:RatingValue".into(),
        };
        assert_eq!(
            literal_for(&rating, &serde_json::json!(4)).unwrap().value(),
            "4"
        );
        assert_eq!(
            literal_for(&rating, &serde_json::json!("3"))
                .unwrap()
                .value(),
            "3"
        );
        assert!(literal_for(&rating, &serde_json::json!(6))
            .unwrap_err()
            .contains("0 to 5"));
        let picked = SettableField {
            local: "isPicked".into(),
            range: "xsd:boolean".into(),
        };
        assert_eq!(
            literal_for(&picked, &serde_json::json!(true))
                .unwrap()
                .value(),
            "true"
        );
        assert!(literal_for(&picked, &serde_json::json!("yes"))
            .unwrap_err()
            .contains("true or false"));
    }

    #[test]
    fn parses_the_answer_and_drops_keys_the_ontology_does_not_declare() {
        let p = Perception::parse("```json\n{\"shortCaption\": \"A wolf.\", \"longCaption\": \"A grey wolf on a ridge.\", \"sceneObjects\": [\"Wolf\", \"rock\", \"wolf\", \"\"], \"sceneMood\": \"still\", \"sceneGaze\": null}\n```").unwrap();
        assert_eq!(p.scene_objects, ["wolf", "rock"]);
        assert_eq!(p.scene, [("sceneMood".to_string(), "still".to_string())]);
        let dropped =
            Perception::parse("{\"shortCaption\": \"x\", \"longCaption\": \"y\", \"vibe\": \"z\"}")
                .unwrap();
        assert!(!dropped.scene.iter().any(|(k, _)| k == "vibe"));
        assert_eq!(dropped.dropped_keys, ["vibe"]);
        assert_eq!(dropped.short_caption, "x");
        assert!(Perception::parse("{\"shortCaption\": \"x\"}").is_ok());
    }
}

#[derive(Debug, Clone, Default, serde::Serialize)]
pub struct StoreCounts {
    pub images: u64,
    pub thumbnails: u64,
    pub captions: u64,
    pub embeddings: u64,
    pub poses: u64,
    pub regions: u64,
    pub depths: u64,
    pub faces: u64,
}

/// The facts of one node as `pan info` shows them: one entry per predicate
/// IRI with every value it carries, sorted by predicate.
pub type NodeFacts = Vec<(String, Vec<String>)>;

/// What exists for one media object, read from the graph alone.
#[derive(Debug, Clone, serde::Serialize)]
pub struct MediaState {
    pub id: String,
    pub iri: String,
    pub media_type: String,
    pub created_date: String,
    pub enrichment_complete_date: Option<String>,
    pub thumbnail: bool,
    /// enrichment reference (vectorData / captionData / regionData / poseData / depthData)
    /// → models that have run on this object (a run with nothing found counts).
    pub enrichment: Vec<(String, Vec<String>)>,
}

/// One item of stage work: an image lacking a given model's output.
#[derive(Debug, Clone)]
pub struct PendingItem {
    pub id: String,
    pub iri: String,
    pub media_path: String,
    pub media_type: String,
}

/// One open Pan store.
pub struct Pan {
    pub cfg: PanConfig,
    pub layout: PanLayout,
    /// The store's name: its soul's user name, or a bare store's `storage_id`.
    pub store_id: String,
    /// The root every address and the graph name of this store are built
    /// on. Fixed at open, the same until the store is closed.
    addr: Addresses,
    /// Who may read the store, from the repo's `.lex/repo.yml`.
    visibility: address::Visibility,
    /// Whom a shared store is shared with, from the same file.
    readable_by: Vec<String>,
    /// Souls who own the store beside its own soul, from the same file.
    owners: Vec<String>,
    /// `(root the stored data has, root the repo declares)` when they differ.
    addresses_to_move: Option<(String, String)>,
    store: Store,
    /// The indexes in memory, by name. This lock guards the map only: it is
    /// held to look a handle up, open an index from disk or add one, and
    /// released before any work on an index. See [`IndexHandle`].
    indexes: Mutex<HashMap<String, IndexHandle>>,
    /// The ladder's work list, built from the graph when first asked and
    /// kept current by every write (issue #71). None until first use.
    work: Mutex<Option<work::WorkIndex>>,
    /// Leave `pan:isPicked true` images out of the work list, as rejects are.
    skip_picked: std::sync::atomic::AtomicBool,
    /// (reference predicate, model, instant): a record from that model
    /// produced before the instant is made again (`redo_before`).
    redo_before: Mutex<Vec<(String, String, String)>>,
    /// Bumped by every write to this store; the ready-mark pass runs only
    /// when it moved (issue #71).
    changes: std::sync::atomic::AtomicU64,
    /// The `pan:updatedDate` instants of touches begun and not yet committed,
    /// keyed by `touch_seq`. `updated_since` hands out no snapshot later than
    /// the oldest of these, so a write in flight during a poll is reported
    /// by the next poll instead of falling between two (duplicates are
    /// harmless, gaps are not).
    pending_touch: Mutex<std::collections::BTreeMap<u64, chrono::DateTime<chrono::FixedOffset>>>,
    touch_seq: std::sync::atomic::AtomicU64,
    /// One media file is rewritten by one writer at a time: read, compose
    /// from the graph, write. Two stages finishing one image together would
    /// otherwise each read the old file, and the later write could carry an
    /// older graph than the earlier one. Locks are shared by path hash.
    media_locks: [Mutex<()>; MEDIA_LOCKS],
}

const MEDIA_LOCKS: usize = 64;

/// One image as the changes feed reports it: its current marks and when its
/// file was last written. A cleared mark is a row too, with the defaults.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChangedImage {
    /// The full IRI, `https://subtexture.org/pan/Image/x`.
    pub iri: String,
    pub updated_date: String,
    pub rating: u8,
    pub is_picked: bool,
    pub is_rejected: bool,
}

impl Pan {
    /// Open a bare store at `root`: id from `<root>/pan.yml` (`storage_id`),
    /// media in the pocket.
    pub fn open(root: &Path) -> Result<Self> {
        let cfg = PanConfig::load(root)?;
        let id = cfg.storage_id.clone();
        Self::open_with(root, &id, None)
    }

    /// Open (or initialize) the store at `root` with an explicit identity and
    /// media root — what pand does for every store it manages. Writes the
    /// `pan:Store` node so the graph itself declares where its media lives.
    pub fn open_with(root: &Path, store_id: &str, media_root: Option<&Path>) -> Result<Self> {
        fs::create_dir_all(root)
            .with_context(|| format!("create store root {}", root.display()))?;
        let cfg = PanConfig::load(root)?;
        let layout = PanLayout::resolve(root, media_root);
        fs::create_dir_all(&layout.oxigraph_root).context("create oxigraph root")?;
        fs::create_dir_all(&layout.hnsw_root).context("create hnsw root")?;
        fs::create_dir_all(&layout.media_root)
            .with_context(|| format!("create media root {}", layout.media_root.display()))?;
        // A move of this store's addresses rewrites the graph and the files
        // in steps. Opened in between, the store would hold two shapes of
        // address at once, so it stays shut until the move has run through.
        let move_marker = layout.pocket.join(ADDRESS_MOVE_MARKER);
        if move_marker.exists() {
            return Err(anyhow!(
                "a move of this store's addresses was started and not finished ({} exists). The store must not be opened until the move is run again to completion; that removes the file.",
                move_marker.display()
            ));
        }
        let declared = address::declared_at(root)?;
        let store = Store::open(&layout.oxigraph_root)
            .with_context(|| format!("open oxigraph at {}", layout.oxigraph_root.display()))?;
        // A property has one name. A store still holding statements under a
        // name pan.ttl has retired is not read under two names; it stays
        // shut until the rename has been run on it.
        if let Some((old, new)) = rename::retired_name_in(&store)? {
            return Err(anyhow!(
                "this store holds statements of pan:{old}, which is now named pan:{new}. Stop pand and run `pand rename-property {store_id} {old} {new}`, then start pand again."
            ));
        }
        // The root the store uses is the one its data already has; a new
        // store takes the one its repo declares. A store never holds two.
        let (addr, addresses_to_move) = match stored_root(&store)? {
            Some(stored) if stored != declared.addresses => {
                tracing::warn!(
                    store = %store_id,
                    stored_root = %stored.root(),
                    declared_root = %declared.addresses.root(),
                    "the store's data is under one root and its repo declares another; the store's addresses have not been moved yet, and it is opened under the root its data has"
                );
                let pair = (stored.root().to_string(), declared.addresses.root().to_string());
                (stored, Some(pair))
            }
            Some(stored) => (stored, None),
            None => (declared.addresses, None),
        };
        let pan = Pan {
            cfg,
            layout,
            store_id: store_id.to_string(),
            addr,
            visibility: declared.visibility,
            readable_by: declared.readable_by.clone(),
            owners: declared.owners.clone(),
            addresses_to_move,
            store,
            indexes: Mutex::new(HashMap::new()),
            work: Mutex::new(None),
            skip_picked: std::sync::atomic::AtomicBool::new(false),
            redo_before: Mutex::new(Vec::new()),
            changes: std::sync::atomic::AtomicU64::new(0),
            pending_touch: Mutex::new(std::collections::BTreeMap::new()),
            touch_seq: std::sync::atomic::AtomicU64::new(0),
            media_locks: std::array::from_fn(|_| Mutex::new(())),
        };
        pan.declare_store()?;
        // The sets a person curated live in imagesets/*.xml; the graph is
        // rebuilt from them on every open, so the files are the truth.
        let sets = pan.load_imagesets()?;
        if sets > 0 {
            tracing::info!(store = %store_id, imagesets = sets, "imagesets loaded from files");
        }
        Ok(pan)
    }

    /// The root this store's addresses are built on, and the forms derived
    /// from it.
    pub fn addresses(&self) -> &Addresses {
        &self.addr
    }

    /// Who may read the store, as its repo declares.
    pub fn visibility(&self) -> address::Visibility {
        self.visibility
    }

    /// Whom a shared store is shared with, as its repo declares: the
    /// address of each soul or squad. The same list is written on the
    /// graph's own description at every open.
    pub fn readable_by(&self) -> &[String] {
        &self.readable_by
    }

    /// The souls its repo names as owners beside the store's own soul: the
    /// address of each. They read and write the store as its own soul does.
    pub fn owners(&self) -> &[String] {
        &self.owners
    }

    /// `(stored root, declared root)` when the data in the store is under
    /// one root and the repo's `.lex/repo.yml` declares another: the store
    /// is open under the stored root and its addresses are waiting to be
    /// moved. None when the two agree.
    pub fn addresses_to_move(&self) -> Option<(String, String)> {
        self.addresses_to_move.clone()
    }

    /// Forget every embedding in this store — the records, the reference
    /// bags, the vector sidecars, the search index — and rewrite the XMP of
    /// each image that had one. Pending means absent, so the embed stage
    /// refills them on its next pass. Used when the vectors are to be remade.
    pub fn wipe_embeddings(&self) -> Result<usize> {
        let ids: Vec<String> =
            match self.query("SELECT DISTINCT ?s WHERE { ?s pan:vectorData ?v }")? {
                QueryResults::Solutions(sols) => sols
                    .filter_map(|r| r.ok())
                    .filter_map(|r| r.get("s").map(term_str))
                    .map(|iri| bare_id(&iri))
                    .collect(),
                _ => Vec::new(),
            };
        let up = format!(
            "PREFIX pan: <{PAN_NS}>\n\
             WITH <{g}> DELETE {{ ?v pan:item ?e . ?e ?p ?o }} WHERE {{ ?s pan:vectorData ?v . ?v pan:item ?e . ?e ?p ?o }} ;\n\
             WITH <{g}> DELETE {{ ?s pan:vectorData ?v . ?v ?p ?o }} WHERE {{ ?s pan:vectorData ?v . ?v ?p ?o }}",
            g = self.addr.graph_iri()
        );
        self.store
            .update(&up)
            .map_err(|e| anyhow!("wipe embeddings: {e}"))?;
        locked(&self.indexes).clear();
        if self.layout.hnsw_root.exists() {
            fs::remove_dir_all(&self.layout.hnsw_root)
                .with_context(|| format!("remove {}", self.layout.hnsw_root.display()))?;
        }
        if let Ok(kinds) = fs::read_dir(&self.layout.media_root) {
            for k in kinds.filter_map(|e| e.ok()) {
                let v = k
                    .path()
                    .join(PanLayout::ENRICHMENT_SUBDIR)
                    .join(PanLayout::STAGE_EMBED);
                if v.is_dir() {
                    fs::remove_dir_all(&v).with_context(|| format!("remove {}", v.display()))?;
                }
            }
        }
        for id in &ids {
            if let Err(e) = self.restamp(id) {
                tracing::warn!(store = %self.store_id, id = %id, "restamp after embedding wipe: {e:#}");
            }
        }
        tracing::info!(store = %self.store_id, images = ids.len(), "embeddings wiped; the embed stage refills them");
        Ok(ids.len())
    }

    /// The store node `<pan/Store/<id>>`: type, identity, media root. Replaces
    /// a stale media root (the volume moved) rather than adding a second one.
    /// Also the description of the store's graph, in the unnamed graph.
    fn declare_store(&self) -> Result<()> {
        let node = NamedNode::new(self.addr.instance_iri("Store", &self.store_id))
            .map_err(|e| anyhow!("store IRI: {e}"))?;
        let media_root = self.layout.media_root.to_string_lossy().to_string();
        let mut t = self
            .store
            .start_transaction()
            .context("start transaction")?;
        // Rewrite, never accumulate: the media root from this config, and
        // the identity in this binary's spelling. A store opened by an older
        // binary carries `git-lex:id` on this node (pan issue #33); every
        // identity spelling — pan, git-lex, subtexture — is removed before
        // `pan:id` goes in, so the node has exactly one.
        let old: Vec<Quad> = self
            .store
            .quads_for_pattern(
                Some((&node).into()),
                None,
                None,
                Some(self.addr.graph().as_ref()),
            )
            .filter_map(|q| q.ok())
            .filter(|q| {
                let p = q.predicate.as_str();
                p == pan_iri("mediaRoot").as_str() || IDENTITY_PREDICATES.contains(&p)
            })
            .collect();
        for q in &old {
            t.remove(q.as_ref());
        }
        // Exactly one store node, always. The id is the store's name. An
        // older binary may have left a node named by the genesis hash, whole
        // (`<pan/Store/abc123def4…>`) or its first six characters
        // (`<pan/Store/abc123>`); every store node that is not this one is
        // removed whole, not left as a second answer to "where is the media".
        // Found through the two predicates a store node carries (its type
        // and its media root), each an index lookup: walking every quad in
        // the graph takes minutes on a store of a few hundred thousand
        // images.
        let store_prefix = format!("{}Store/", self.addr.media_ns());
        let mut stale_subjects: Vec<NamedNode> = Vec::new();
        for (pred, obj) in [
            (rdf_type(), Some(pan_iri("Store"))),
            (pan_iri("mediaRoot"), None),
        ] {
            for q in self
                .store
                .quads_for_pattern(
                    None,
                    Some((&pred).into()),
                    obj.as_ref().map(|o| o.into()),
                    Some(self.addr.graph().as_ref()),
                )
                .filter_map(|q| q.ok())
            {
                if let NamedOrBlankNode::NamedNode(n) = &q.subject {
                    if n.as_str().starts_with(&store_prefix)
                        && n.as_str() != node.as_str()
                        && !stale_subjects.contains(n)
                    {
                        stale_subjects.push(n.clone());
                    }
                }
            }
        }
        for subject in &stale_subjects {
            tracing::warn!(store = %self.store_id, subject = %subject, "store node from an older id removed");
            let quads: Vec<Quad> = self
                .store
                .quads_for_pattern(
                    Some(subject.into()),
                    None,
                    None,
                    Some(self.addr.graph().as_ref()),
                )
                .filter_map(|q| q.ok())
                .collect();
            for q in &quads {
                t.remove(q.as_ref());
            }
        }
        t.insert(
            Quad::new(
                node.clone(),
                rdf_type(),
                pan_iri("Store"),
                self.addr.graph(),
            )
            .as_ref(),
        );
        t.insert(enrich::self_id_quad(&self.addr, &node)?.as_ref());
        t.insert(self.quad(&node, "mediaRoot", &media_root).as_ref());
        // The graph's own description is kept in the unnamed graph, never
        // inside the graph it describes: what the
        // graph is and, for a store with an owner, whose it is and who may
        // read it. One left inside the graph by an older pand is removed,
        // and the owner and visibility are rewritten, so each has exactly
        // one value. Nothing else is ever written to the unnamed graph.
        let graph_node = self.addr.graph_node();
        let mut description = vec![(rdf_type(), Term::from(pan_iri("NamedGraph")))];
        if let Some(owner) = self.addr.owner_iri() {
            description.push((
                pan_iri("owner"),
                NamedNode::new(owner).map_err(|e| anyhow!("owner IRI: {e}"))?.into(),
            ));
            description.push((
                pan_iri("visibility"),
                Literal::new_simple_literal(self.visibility.as_str()).into(),
            ));
            for reader in &self.readable_by {
                match NamedNode::new(reader.trim_end_matches('/')) {
                    Ok(reader) => description.push((pan_iri("readableBy"), reader.into())),
                    Err(e) => tracing::warn!(store = %self.store_id, reader, "readable_by names something that is not an address ({e}); it is left out"),
                }
            }
        }
        for home in [oxigraph::model::GraphName::DefaultGraph, self.addr.graph()] {
            for predicate in [rdf_type(), pan_iri("owner"), pan_iri("visibility"), pan_iri("readableBy")] {
                let stale: Vec<Quad> = self
                    .store
                    .quads_for_pattern(
                        Some((&graph_node).into()),
                        Some(predicate.as_ref()),
                        None,
                        Some(home.as_ref()),
                    )
                    .collect::<std::result::Result<_, _>>()
                    .context("read the graph's description")?;
                for q in &stale {
                    t.remove(q.as_ref());
                }
            }
        }
        for (predicate, value) in &description {
            t.insert(
                Quad::new(graph_node.clone(), predicate.clone(), value.clone(), oxigraph::model::GraphName::DefaultGraph)
                    .as_ref(),
            );
        }
        t.commit().context("commit store node")?;
        Ok(())
    }

    // ── identity ──────────────────────────────────────────────────────────────

    fn mint_pan_id(&self) -> Result<String> {
        loop {
            let cand = gen_pan_id();
            if self.subject_for(&cand)?.is_none() {
                return Ok(cand);
            }
        }
    }

    /// Resolve a bare id to the media object's IRI. Identity is the IRI
    /// itself (`pan:id`), so the lookup is: does `<pan/Image/id>` (or
    /// `<pan/Media/id>`) have a type in this store.
    pub fn subject_for(&self, id: &str) -> Result<Option<NamedNode>> {
        if validate_pan_id(id).is_err() {
            return Ok(None);
        }
        for class in ["Image", "Video", "Media"] {
            let cand = NamedNode::new(self.addr.instance_iri(class, id))
                .map_err(|e| anyhow!("candidate IRI: {e}"))?;
            let exists = self
                .store
                .quads_for_pattern(
                    Some((&cand).into()),
                    Some(rdf_type().as_ref()),
                    None,
                    Some(self.addr.graph().as_ref()),
                )
                .next()
                .is_some();
            if exists {
                return Ok(Some(cand));
            }
        }
        Ok(None)
    }

    // ── ingest ────────────────────────────────────────────────────────────────

    /// Store media bytes as a NEW object. Every put assigns a fresh id.
    ///
    /// `delivered_block` is the producer's metadata block as
    /// RDF/XML: validated, written into the image XMP verbatim, its triples
    /// loaded unchanged. `facts` are caller predicate→value pairs (loud on
    /// unresolvable predicates).
    ///
    /// Order: bytes on disk (with Pan's XMP written in, nothing stripped) →
    /// thumbnail → ONE graph transaction. Failure before the commit removes
    /// the files written so far.
    pub fn put(&self, arrived: &[u8], content_type: Option<&str>) -> Result<PutResult> {
        match self.put_inner(arrived, content_type, false)? {
            Ok(r) => Ok(r),
            Err(id) => Err(anyhow!("put stored nothing: {id} is the same image")),
        }
    }

    /// [`Pan::put`], unless the store already holds the same image (the
    /// same `pan:imageSha256Hash`): then nothing is stored and the id of
    /// the one it holds comes back as `Err`. For an import that may run
    /// again over the same files.
    pub fn put_if_new(&self, arrived: &[u8], content_type: Option<&str>) -> Result<std::result::Result<PutResult, String>> {
        self.put_inner(arrived, content_type, true)
    }

    /// [`Pan::put`], or with `if_new` [`Pan::put_if_new`].
    pub fn put_inner_for_http(
        &self,
        arrived: &[u8],
        content_type: Option<&str>,
        if_new: bool,
    ) -> Result<std::result::Result<PutResult, String>> {
        self.put_inner(arrived, content_type, if_new)
    }

    /// The bare id of the image stored with this `pan:imageSha256Hash`, if
    /// any.
    pub fn id_with_image_hash(&self, hash: &str) -> Result<Option<String>> {
        let p = pan_iri("imageSha256Hash");
        let o = pan_literal("imageSha256Hash", hash);
        match self
            .store
            .quads_for_pattern(None, Some(p.as_ref()), Some(o.as_ref().into()), Some(self.addr.graph().as_ref()))
            .next()
        {
            Some(q) => match q.context("read image hash")?.subject {
                oxigraph::model::NamedOrBlankNode::NamedNode(n) => Ok(Some(bare_id(n.as_str()))),
                _ => Ok(None),
            },
            None => Ok(None),
        }
    }

    fn put_inner(
        &self,
        arrived: &[u8],
        content_type: Option<&str>,
        if_new: bool,
    ) -> Result<std::result::Result<PutResult, String>> {
        // FIRST, before anything is stored, converted, hashed or written:
        // confirm what the file is. Pan takes media in,
        // changes it and sends it on to models, so it does not take a
        // sender's word for what it holds. The format is read from the
        // bytes, and an image is decoded in full. A file that calls itself
        // an image, or starts like one, and will not decode is refused here
        // and nothing is kept. What Pan records as the type is what it
        // verified, never the label the delivery came with.
        let sniffed = image::guess_format(arrived).ok();
        let claims_image = content_type.is_some_and(|t| t.starts_with("image/"));
        let decoded: Option<image::DynamicImage> = if sniffed.is_some() || claims_image {
            let img = image::ImageReader::new(std::io::Cursor::new(arrived))
                .with_guessed_format()
                .map_err(|e| anyhow!("not a readable image: {e}"))?
                .decode()
                .map_err(|e| {
                    anyhow!(
                        "not a readable image: it was delivered as {} and does not decode ({e}). Nothing was stored.",
                        content_type.unwrap_or("an unlabelled file")
                    )
                })?;
            Some(img)
        } else {
            None
        };
        // A video the same way (pan.ttl 0.4.22): MP4 or MOV, told by the
        // bytes. A file that calls itself video and is neither is refused.
        let video_type = if decoded.is_none() {
            video::sniff(arrived)
        } else {
            None
        };
        let claims_video = content_type.is_some_and(|t| t.starts_with("video/"));
        if claims_video && video_type.is_none() {
            return Err(anyhow!(
                "not a readable video: it was delivered as {} and is not an MP4 or MOV file (no ftyp header). Nothing was stored.",
                content_type.unwrap_or("an unlabelled file")
            ));
        }
        let video_info = match video_type {
            Some(_) => Some(video::info(arrived).map_err(|e| {
                anyhow!("not a readable video: its header does not read ({e}). Nothing was stored.")
            })?),
            None => None,
        };
        let arrived_png = sniffed == Some(image::ImageFormat::Png);
        let arrived_type = match (decoded.is_some(), sniffed, video_type) {
            (true, Some(f), _) => f.to_mime_type().to_string(),
            (_, _, Some(v)) => v.to_string(),
            _ => content_type
                .map(|s| s.to_string())
                .unwrap_or_else(|| "application/octet-stream".to_string()),
        };
        let arrived_ext = match arrived_type.as_str() {
            "image/png" => "png",
            "image/jpeg" => "jpg",
            "image/webp" => "webp",
            "image/gif" => "gif",
            "image/tiff" => "tiff",
            "video/mp4" => "mp4",
            "video/quicktime" => "mov",
            _ => "bin",
        };

        // The managed store keeps ONE working format for images: PNG.
        // A non-PNG image is decoded once and written
        // as PNG under img/source/; the bytes as delivered are kept under
        // img/original/ and never read again. Other media kinds are stored as
        // delivered. Metadata carry-over from the arrival is #23.
        let convert = decoded.is_some() && !arrived_png;
        let converted: Vec<u8>;
        let (bytes, media_type, ext): (&[u8], String, &str) = if convert {
            converted = convert::to_png_from(decoded.as_ref().expect("decoded above"))
                .with_context(|| format!("convert {arrived_type} arrival to PNG"))?;
            (&converted, "image/png".to_string(), "png")
        } else {
            (arrived, arrived_type.clone(), arrived_ext)
        };
        let png = xmp::is_png(bytes);
        if if_new && png {
            if let Ok(h) = xmp::image_sha256(bytes) {
                if let Some(existing) = self.id_with_image_hash(&h)? {
                    return Ok(Err(existing));
                }
            }
        }

        let id = self.mint_pan_id()?;
        let subject = media_subject_iri(&self.addr, &media_type, &id)?;
        let created_date = now_local();
        let shard = created_date
            .get(0..10)
            .unwrap_or("0000-00-00")
            .replace('-', "/");
        let stem = PanLayout::file_stem(&created_date, &id);
        let kind = PanLayout::media_kind(&media_type);
        let rel_path = PanLayout::media_rel_path(kind, &shard, &stem, ext);
        let abs_path = self.layout.abs(&rel_path);
        // The arrival, kept beside the source when it was converted.
        let original_rel =
            convert.then(|| PanLayout::original_rel_path(kind, &shard, &stem, arrived_ext));
        // pan:sourceFile (pan.ttl 0.4.3): the file this
        // source was made from — the original when converted, the source
        // itself when it arrived as PNG. Always present; one rule.
        let source_file = original_rel.clone().unwrap_or_else(|| rel_path.clone());

        let mut quads = vec![
            Quad::new(
                subject.clone(),
                rdf_type(),
                pan_iri(media_class(&media_type)),
                self.addr.graph(),
            ),
            enrich::self_id_quad(&self.addr, &subject)?,
            self.quad(&subject, "mediaPath", &rel_path),
            // When it came to be: pan:createdDate, the same spelling the file
            // carries (the graph stores pan:, never git-lex:).
            self.quad(&subject, "createdDate", &created_date),
            // Last written: the same instant, until something rewrites the file.
            self.quad(&subject, "updatedDate", &created_date),
            self.quad(&subject, "mediaType", &media_type),
            self.quad(&subject, "sourceFile", &source_file),
        ];

        // What the image is: the sha256 of every block of the PNG except
        // its XMP, which Pan writes and rewrites (pan.ttl 0.4.17).
        // Declared on pan:Image, and only a PNG reaches here,
        // so the subject is always an Image. Not an identity — that is
        // pan:id — and not a gate: a file whose blocks will not read is
        // still stored, it simply carries no hash.
        if png {
            match xmp::image_sha256(bytes) {
                Ok(h) => quads.push(self.quad(&subject, "imageSha256Hash", &h)),
                Err(e) => tracing::warn!(
                    store = %self.store_id,
                    id = %id,
                    "file hash not computed, image stored without one: {e:#}"
                ),
            }
        }

        // Whatever XMP the file arrived with is THE metadata (a producer writes its block into the image before handing it over;
        // Pan receives a media file and nothing else). Its facts about the
        // image (rdf:about="") attach to this object; named subjects stay as
        // they are; datatypes survive. Read with the real RDF/XML parser, and
        // a packet that is not valid RDF/XML refuses the file — nothing is
        // stored that the graph cannot say.
        let existing_packet = if png {
            xmp::read_xmp_packet_from_bytes(bytes).context("read the XMP chunk in the file")?
        } else if video_info.is_some() {
            video::read_xmp(bytes).context("read the XMP box in the file")?
        } else {
            None
        };
        let arrived_statements = match &existing_packet {
            Some(packet) => xmp::load_packet_statements(packet, subject.as_str(), &self.addr)?,
            None => Vec::new(),
        };
        quads.extend(arrived_statements.iter().cloned());

        // The producer's dates from the file — pan:mediaCreatedDate (pan.ttl
        // 0.4.19) and pan:renderRequestDate (0.4.25): at most one each, and
        // a date the graph can order, RFC3339 with its zone. A file that
        // says otherwise is refused whole; nothing is stored.
        for local in PRODUCER_DATES {
            let found: Vec<&Quad> = arrived_statements
                .iter()
                .filter(|q| q.predicate.as_str() == format!("{PAN_NS}{local}"))
                .collect();
            if found.len() > 1 {
                return Err(anyhow!(
                    "the file's XMP carries {} pan:{local} values; at most one is declared. Nothing was stored.",
                    found.len()
                ));
            }
            if let Some(q) = found.first() {
                let v = term_str(&q.object);
                chrono::DateTime::parse_from_rfc3339(&v).map_err(|e| {
                    anyhow!(
                        "the file's XMP pan:{local} {v:?} is not an RFC3339 date with a zone ({e}). Nothing was stored."
                    )
                })?;
            }
        }

        // Sets the file names that do not exist yet: `pan:relatedToId
        // <pan/ImageSet/id>` on an arriving image makes the set
        // (issue #69), and `<pan/VideoSet/id>` on an arriving
        // video likewise (pan.ttl 0.4.26). A file naming a set of the wrong
        // kind for what it is — an image naming a VideoSet — is refused
        // whole, the rule every other door applies. Made before the media
        // lands, and unmade if it does not.
        let (made_sets, made_video_sets) = match self.make_named_sets(
            &arrived_statements,
            media_class(&media_type),
            "the file",
            "Nothing was stored.",
        ) {
            Ok(made) => made,
            Err(e) => return Err(e),
        };

        // The call that made the image, when the file carries one. A
        // diffusion user interface writes the whole request into a PNG text
        // chunk; Pan keeps it as one string and does not take it apart.
        // Pan stores media and is not a reader of any
        // one generator's format: a field set built from that generator's
        // source would tie this ontology to it and would be wrong the next
        // time it changed.
        if png {
            if let Some(text) = pngchunk::read_text(bytes, RENDER_REQUEST_CHUNK)? {
                let text = text.trim();
                if !text.is_empty() {
                    quads.push(self.quad(&subject, "renderRequestInformation", text));
                }
            }
        }

        // What the video's own header says (pan.ttl 0.4.22): duration and
        // frame rate, read by pand and never sent; the picture size from the
        // track header, so the facts do not wait on the frame below.
        let mut width = None;
        let mut height = None;
        if let Some(vi) = &video_info {
            quads.push(self.quad(&subject, "duration", &video::decimal(vi.duration)));
            if let Some(fps) = vi.frame_rate {
                quads.push(self.quad(&subject, "frameRate", &video::decimal(fps)));
            }
            if let (Some(w), Some(h)) = (vi.width, vi.height) {
                width = Some(w);
                height = Some(h);
                quads.push(self.quad(&subject, "width", &w.to_string()));
                quads.push(self.quad(&subject, "height", &h.to_string()));
            }
        }

        // Thumbnail — declared as its own node, made from the image that was
        // decoded on the way in, or from a video's first frame. The frame
        // needs the file on disk (ffmpeg seeks in it), so a video's bytes
        // land first, as they arrived; the XMP box is put on below.
        let mut thumb: Option<xmp::ThumbRef> = None;
        let mut thumb_jpeg: Vec<u8> = Vec::new();
        let first_frame: Option<image::DynamicImage> = if video_info.is_some() {
            if let Some(parent) = abs_path.parent() {
                fs::create_dir_all(parent).context("create media shard dir")?;
            }
            write_atomic(&abs_path, bytes)
                .with_context(|| format!("write media {}", abs_path.display()))?;
            match video::first_frame(&abs_path) {
                Ok(img) => Some(img),
                Err(e) => {
                    tracing::warn!(id = %id, "no thumbnail: {e:#}");
                    None
                }
            }
        } else {
            None
        };
        if let Some(img) = decoded.as_ref().or(first_frame.as_ref()) {
            match thumbnail::make_from(img) {
                Ok(t) => {
                    if video_info.is_none() {
                        width = Some(t.source_width);
                        height = Some(t.source_height);
                        quads.push(self.quad(&subject, "width", &t.source_width.to_string()));
                        quads.push(self.quad(&subject, "height", &t.source_height.to_string()));
                    }
                    let rel = PanLayout::thumbnail_rel_path(
                        kind,
                        &shard,
                        &stem,
                        thumbnail::THUMB_MAX_EDGE,
                    );
                    let tid = gen_pan_id();
                    let tnode = NamedNode::new(self.addr.instance_iri("Thumbnail", &tid))
                        .map_err(|e| anyhow!("thumbnail IRI: {e}"))?;
                    quads.push(Quad::new(
                        subject.clone(),
                        pan_iri("thumbnail"),
                        tnode.clone(),
                        self.addr.graph(),
                    ));
                    quads.push(Quad::new(
                        tnode.clone(),
                        rdf_type(),
                        pan_iri("Thumbnail"),
                        self.addr.graph(),
                    ));
                    quads.push(enrich::self_id_quad(&self.addr, &tnode)?);
                    quads.push(self.quad(&tnode, "path", &rel));
                    quads.push(self.quad(&tnode, "width", &t.width.to_string()));
                    quads.push(self.quad(&tnode, "height", &t.height.to_string()));
                    quads.push(self.quad(&tnode, "producedDate", &created_date));
                    thumb = Some(xmp::ThumbRef {
                        id: tid,
                        path: rel,
                        width: t.width,
                        height: t.height,
                        produced_date: created_date.clone(),
                    });
                    thumb_jpeg = t.jpeg;
                }
                Err(e) => tracing::warn!(id = %id, "no thumbnail: {e:#}"),
            }
        }

        if let Some(parent) = abs_path.parent() {
            fs::create_dir_all(parent).context("create media shard dir")?;
        }
        let land = || -> Result<()> {
            if png {
                // Pan's block is built from the very quads the graph is about
                // to receive (scratch store), so packet and graph cannot disagree.
                let scratch = Store::new().context("scratch store")?;
                for q in &quads {
                    scratch.insert(q.as_ref()).context("scratch insert")?;
                }
                let pan_desc =
                    xmp::build_pan_description(&self.image_packet_from(&scratch, &subject)?, &self.addr);
                let packet = xmp::compose_packet(existing_packet.as_deref(), &pan_desc);
                let written = xmp::write_packet_into_png_bytes(bytes, &packet)?;
                write_atomic(&abs_path, &written)
                    .with_context(|| format!("write media {}", abs_path.display()))?;
            } else if video_info.is_some() {
                // The same block, as the last box of the MP4 or MOV.
                let scratch = Store::new().context("scratch store")?;
                for q in &quads {
                    scratch.insert(q.as_ref()).context("scratch insert")?;
                }
                let pan_desc =
                    xmp::build_pan_description(&self.image_packet_from(&scratch, &subject)?, &self.addr);
                let packet = xmp::compose_packet(existing_packet.as_deref(), &pan_desc);
                let written = video::with_xmp(bytes, &packet)
                    .with_context(|| "put the XMP box on the video; nothing was stored")?;
                write_atomic(&abs_path, &written)
                    .with_context(|| format!("write media {}", abs_path.display()))?;
            } else {
                write_atomic(&abs_path, bytes)
                    .with_context(|| format!("write media {}", abs_path.display()))?;
            }
            if let Some(xmp::ThumbRef { path: rel, .. }) = &thumb {
                let tabs = self.layout.abs(rel);
                if let Some(parent) = tabs.parent() {
                    fs::create_dir_all(parent).context("create thumbnail shard dir")?;
                }
                write_atomic(&tabs, &thumb_jpeg)
                    .with_context(|| format!("write thumbnail {}", tabs.display()))?;
            }
            if let Some(rel) = &original_rel {
                let oabs = self.layout.abs(rel);
                if let Some(parent) = oabs.parent() {
                    fs::create_dir_all(parent).context("create original shard dir")?;
                }
                write_atomic(&oabs, arrived)
                    .with_context(|| format!("write original {}", oabs.display()))?;
            }
            self.insert_quads(&quads)?;
            Ok(())
        };
        if let Err(e) = land() {
            for made in &made_sets {
                let _ = self.imageset_unmake(made);
            }
            for made in &made_video_sets {
                let _ = self.mediaset_unmake(&imageset::VIDEOSET, made);
            }
            let _ = fs::remove_file(&abs_path);
            if let Some(xmp::ThumbRef { path: rel, .. }) = &thumb {
                let _ = fs::remove_file(self.layout.abs(rel));
            }
            if let Some(rel) = &original_rel {
                let _ = fs::remove_file(self.layout.abs(rel));
            }
            return Err(e);
        }

        Ok(Ok(PutResult {
            id,
            iri: subject.into_string(),
            media_path: rel_path,
            original_path: original_rel,
            created_date,
            width,
            height,
            thumbnail: thumb.is_some(),
            statements: arrived_statements.len(),
            imagesets_made: made_sets,
            videosets_made: made_video_sets,
        }))
    }

    /// Insert quads as ONE transaction: all land or none do.
    pub fn insert_quads(&self, quads: &[Quad]) -> Result<()> {
        let mut t = self
            .store
            .start_transaction()
            .context("start transaction")?;
        for q in quads {
            t.insert(q.as_ref());
        }
        t.commit().context("commit transaction")?;
        self.changed();
        if let Some(w) = locked(&self.work).as_mut() {
            w.apply_insert(quads);
        }
        Ok(())
    }

    /// Note a write. What `changes()` reports moved.
    pub(crate) fn changed(&self) {
        self.changes
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }

    /// How many writes this store has taken since it was opened. A reader
    /// that saw the same number last time has nothing new to look at.
    pub fn changes(&self) -> u64 {
        self.changes.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The work list, built from the graph the first time it is needed.
    /// Holds the lock while building so a write landing meanwhile is
    /// applied after, never lost.
    fn with_work<T>(&self, f: impl FnOnce(&work::WorkIndex) -> T) -> Result<T> {
        let mut guard = locked(&self.work);
        if guard.is_none() {
            let t = std::time::Instant::now();
            let built = self.build_work_index()?;
            tracing::info!(
                store = %self.store_id,
                images = built.images(),
                ms = t.elapsed().as_millis() as u64,
                "work list built from the graph"
            );
            *guard = Some(built);
        }
        let w = guard.as_mut().expect("built above");
        w.skip_picked = self.skip_picked.load(std::sync::atomic::Ordering::Relaxed);
        Ok(f(w))
    }

    /// Whether stages are handed images marked `pan:isPicked true`. Off by
    /// default; pand turns it on from `enrich_skip_picked`. Turning it off
    /// again makes those images pending at once.
    pub fn set_skip_picked(&self, on: bool) {
        self.skip_picked.store(on, std::sync::atomic::Ordering::Relaxed);
    }

    /// Records to make again: for each (reference predicate, model,
    /// RFC 3339 instant), an image whose record from that model was produced
    /// before the instant is handed to the stage again, and the new record
    /// replaces the old one when it is written. Until then the old one stays
    /// (a vector stays searchable). pand sets this from each model's
    /// `redo_before`.
    pub fn set_redo_before(&self, list: Vec<(String, String, String)>) -> Result<()> {
        *locked(&self.redo_before) = list.clone();
        let mut guard = locked(&self.work);
        if let Some(w) = guard.as_mut() {
            for (r, m, t) in &list {
                for iri in self.produced_before(r, m, t)? {
                    w.mark_stale(r, m, &iri);
                }
            }
        }
        Ok(())
    }

    /// Whether this image's record from `model` is out of date and is to be
    /// replaced, not added to, when the stage writes.
    pub fn redo_due(&self, ref_local: &str, model: &str, id: &str) -> Result<bool> {
        let Some(subject) = self.subject_for(id)? else {
            return Ok(false);
        };
        self.with_work(|w| w.is_stale(ref_local, model, subject.as_str()))
    }

    /// The images with a `ref_local` record from `model` produced before
    /// `before`.
    fn produced_before(&self, ref_local: &str, model: &str, before: &str) -> Result<Vec<String>> {
        let q = format!(
            "SELECT DISTINCT ?s WHERE {{ ?s pan:{ref_local} ?e . ?e pan:enrichmentModel {m} ; pan:producedDate ?d . \
             FILTER(?d < {t}^^<http://www.w3.org/2001/XMLSchema#dateTime>) }}",
            m = serde_json::to_string(model)?,
            t = serde_json::to_string(before)?,
        );
        let mut out = Vec::new();
        if let QueryResults::Solutions(sols) = self.query(&q)? {
            for s in sols {
                if let Some(t) = s?.get("s") {
                    out.push(term_str(t));
                }
            }
        }
        Ok(out)
    }

    fn build_work_index(&self) -> Result<work::WorkIndex> {
        let mut w = work::WorkIndex::default();
        let rows = |q: &str| -> Result<Vec<QuerySolution>> {
            let mut out = Vec::new();
            if let QueryResults::Solutions(sols) = self.query(q)? {
                for s in sols {
                    out.push(s?);
                }
            }
            Ok(out)
        };
        let get = |s: &QuerySolution, v: &str| s.get(v).map(term_str).unwrap_or_default();
        let mut images = Vec::new();
        // Images and videos. Each stage is handed only its own kind.
        for s in rows(
            "SELECT ?s ?c ?path ?type ?d WHERE { ?s a ?c ; pan:mediaPath ?path ; pan:mediaType ?type ; pan:createdDate ?d . FILTER(?c IN (pan:Image, pan:Video)) }",
        )? {
            let iri = get(&s, "s");
            images.push(work::ImageRow {
                created_date: get(&s, "d"),
                id: bare_id(&iri),
                iri,
                media_path: get(&s, "path"),
                media_type: get(&s, "type"),
                video: get(&s, "c") == format!("{PAN_NS}Video"),
            });
        }
        w.add_images(images);
        let refs = work::REF_LOCALS
            .iter()
            .map(|l| format!("pan:{l}"))
            .collect::<Vec<_>>()
            .join(", ");
        for s in rows(&format!(
            "SELECT ?s ?p ?m WHERE {{ ?s ?p ?e . ?e pan:enrichmentModel ?m . FILTER(?p IN ({refs})) }}"
        ))? {
            let p = get(&s, "p");
            if let Some(local) = p.strip_prefix(PAN_NS) {
                w.mark_done(local, &get(&s, "m"), &get(&s, "s"));
            }
        }
        for s in rows("SELECT ?s WHERE { ?s pan:enrichmentCompleteDate ?r }")? {
            w.mark_complete(&get(&s, "s"));
        }
        for (r, m, t) in locked(&self.redo_before).clone() {
            for iri in self.produced_before(&r, &m, &t)? {
                w.mark_stale(&r, &m, &iri);
            }
        }
        let scene: HashSet<String> = rows("SELECT DISTINCT ?s WHERE { ?s pan:sceneObjects ?o }")?
            .iter()
            .map(|s| get(s, "s"))
            .collect();
        for s in rows("SELECT ?s ?u WHERE { ?s a pan:Image ; pan:updatedDate ?u }")? {
            w.set_updated(&get(&s, "s"), &get(&s, "u"));
        }
        for s in rows("SELECT DISTINCT ?s WHERE { ?s pan:thumbnail ?t }")? {
            w.mark_thumbnail(&get(&s, "s"));
        }
        let long: HashSet<String> = rows("SELECT DISTINCT ?s WHERE { ?s pan:longCaption ?o }")?
            .iter()
            .map(|s| get(s, "s"))
            .collect();
        for iri in scene.union(&long) {
            w.set_needs(iri, scene.contains(iri), long.contains(iri));
        }
        for s in rows("SELECT ?s WHERE { ?s pan:isRejected ?r . FILTER(STR(?r) = \"true\") }")? {
            w.set_rejected(&get(&s, "s"), true);
        }
        for s in rows("SELECT ?s WHERE { ?s pan:isPicked ?r . FILTER(STR(?r) = \"true\") }")? {
            w.set_picked(&get(&s, "s"), true);
        }
        Ok(w)
    }

    /// Re-read the two gate facts and the reject and pick marks for one image from
    /// the graph, after a write that may have set or removed them by hand.
    fn refresh_needs(&self, id: &str) {
        let Ok(Some(subject)) = self.subject_for(id) else {
            return;
        };
        let has = |local: &str| -> bool {
            self.store
                .quads_for_pattern(
                    Some((&subject).into()),
                    Some(pan_iri(local).as_ref()),
                    None,
                    Some(self.addr.graph().as_ref()),
                )
                .next()
                .is_some()
        };
        let (scene, long) = (has("sceneObjects"), has("longCaption"));
        let is_true = |local: &str| -> bool {
            self.store
                .quads_for_pattern(
                    Some((&subject).into()),
                    Some(pan_iri(local).as_ref()),
                    None,
                    Some(self.addr.graph().as_ref()),
                )
                .filter_map(|q| q.ok())
                .any(|q| matches!(&q.object, oxigraph::model::Term::Literal(l) if l.value() == "true"))
        };
        let (rejected, picked) = (is_true("isRejected"), is_true("isPicked"));
        self.changed();
        if let Some(w) = locked(&self.work).as_mut() {
            w.set_needs(subject.as_str(), scene, long);
            w.set_rejected(subject.as_str(), rejected);
            w.set_picked(subject.as_str(), picked);
        }
    }

    // ── read ──────────────────────────────────────────────────────────────────

    /// Media bytes + facts by id.
    /// Where the media file is and what it is, for serving it: the absolute
    /// path and the media type. The file itself is not read.
    pub fn media_file(&self, id: &str) -> Result<(PathBuf, String)> {
        let facts = self.facts_for(id)?;
        let field = |local: &str| -> Option<String> {
            facts
                .iter()
                .find(|(p, _)| p == &format!("{PAN_NS}{local}"))
                .and_then(|(_, v)| v.first().cloned())
        };
        let media_path = field("mediaPath").ok_or_else(|| anyhow!("id not found: {id}"))?;
        let media_type = field("mediaType").unwrap_or_else(|| "application/octet-stream".to_string());
        Ok((self.layout.abs(&media_path), media_type))
    }

    pub fn get(&self, id: &str) -> Result<(Vec<u8>, NodeFacts)> {
        let facts = self.facts_for(id)?;
        let media_path = facts
            .iter()
            .find(|(p, _)| p == &format!("{PAN_NS}mediaPath"))
            .and_then(|(_, v)| v.first().cloned())
            .ok_or_else(|| anyhow!("id not found: {id}"))?;
        let abs = self.layout.abs(&media_path);
        let bytes = fs::read(&abs).with_context(|| format!("read media {}", abs.display()))?;
        Ok((bytes, facts))
    }

    /// The text the embedding is built from, beside the image itself: the
    /// two captions. Nothing else.
    pub fn embedding_text(&self, id: &str) -> Result<String> {
        let facts = self.facts_for(id)?;
        let value = |local: &str| -> Vec<String> {
            facts
                .iter()
                .find(|(p, _)| p == &format!("{PAN_NS}{local}"))
                .map(|(_, v)| v.clone())
                .unwrap_or_default()
        };
        let mut out = String::new();
        let mut put = |label: &str, values: Vec<String>| {
            for v in values {
                let v = v.trim();
                if !v.is_empty() {
                    out.push_str(label);
                    out.push_str(": ");
                    out.push_str(v);
                    out.push('\n');
                }
            }
        };
        // Captions only. The render request stays out (per goodlux): only
        // a rendered image has one, and a photograph and a render of the
        // same scene must land in the same place; it remains a fact in the
        // graph. The scene fields are expected to change and would date
        // every vector built from them; the scores and critiques are graph
        // facts to query on, not text the picture is about.
        put("shortCaption", value("shortCaption"));
        put("longCaption", value("longCaption"));
        Ok(out)
    }

    /// All facts on the object's subject: full-IRI predicate → values. Empty =
    /// unknown id.
    pub fn facts_for(&self, id: &str) -> Result<NodeFacts> {
        let Some(subject) = self.subject_for(id)? else {
            return Ok(vec![]);
        };
        self.facts_of(&self.store, &subject)
    }

    fn facts_of(&self, store: &Store, subject: &NamedNode) -> Result<NodeFacts> {
        let mut map: HashMap<String, Vec<String>> = HashMap::new();
        for quad in store.quads_for_pattern(
            Some(subject.into()),
            None,
            None,
            Some(self.addr.graph().as_ref()),
        ) {
            let quad = quad.context("read facts")?;
            map.entry(quad.predicate.as_str().to_string())
                .or_default()
                .push(term_str(&quad.object));
        }
        let mut out: Vec<_> = map.into_iter().collect();
        out.sort();
        Ok(out)
    }

    /// One `pan:` field of an arbitrary node by its IRI.
    pub fn node_field(&self, node_iri: &str, local: &str) -> Result<Option<String>> {
        let node =
            NamedNode::new(node_iri).map_err(|e| anyhow!("invalid node IRI {node_iri}: {e}"))?;
        let first = self
            .store
            .quads_for_pattern(
                Some((&node).into()),
                Some(pan_iri(local).as_ref()),
                None,
                Some(self.addr.graph().as_ref()),
            )
            .next();
        match first {
            Some(q) => Ok(Some(term_str(&q.context("read node field")?.object))),
            None => Ok(None),
        }
    }

    /// What exists for one object, from the graph alone.
    pub fn state_for(&self, id: &str) -> Result<Option<MediaState>> {
        let Some(subject) = self.subject_for(id)? else {
            return Ok(None);
        };
        let facts = self.facts_for(id)?;
        let one = |local: &str| -> Option<String> {
            facts
                .iter()
                .find(|(p, _)| p == &format!("{PAN_NS}{local}"))
                .and_then(|(_, v)| v.first().cloned())
        };
        let mut enrichment = Vec::new();
        for link in [
            "vectorData",
            "captionData",
            "regionData",
            "poseData",
            depth::REF_LOCAL,
            face::REF_LOCAL,
            text::REF_LOCAL,
        ] {
            let mut models: Vec<String> = Vec::new();
            for (pred, values) in &facts {
                if pred != &format!("{PAN_NS}{link}") {
                    continue;
                }
                for node_iri in values {
                    if let Some(m) = self.node_field(node_iri, "enrichmentModel")? {
                        if !models.contains(&m) {
                            models.push(m);
                        }
                    }
                }
            }
            models.sort();
            enrichment.push((link.to_string(), models));
        }
        Ok(Some(MediaState {
            id: id.to_string(),
            iri: subject.into_string(),
            media_type: one("mediaType").unwrap_or_default(),
            created_date: facts
                .iter()
                .find(|(p, _)| p == &format!("{PAN_NS}createdDate"))
                .and_then(|(_, v)| v.first().cloned())
                .unwrap_or_default(),
            enrichment_complete_date: one("enrichmentCompleteDate"),
            thumbnail: facts
                .iter()
                .any(|(p, _)| p == &format!("{PAN_NS}thumbnail")),
            enrichment,
        }))
    }

    /// Images with NO reference from `model` under `ref_local` (`regionData`,
    /// `poseData`, `captionData`, `vectorData`) — the stage engine's work
    /// list. The graph is the queue: pending means absent. The reference is
    /// written on every run, records or none, so a run that found nothing
    /// still retires the image.
    ///
    /// Newest first: new files take priority, and older images missing data
    /// are filled in whenever there is slack. Because
    /// pending means absent, the same query IS the backfill:
    /// once nothing new is waiting, the next batch is simply the newest of
    /// the old. No second queue, no second process.
    ///
    /// `since` is the backfill floor: an RFC 3339 local-offset date-time, the
    /// same shape `pan:createdDate` is written in, so a plain string compare
    /// is a time compare. Images created before it are not pending.
    pub fn pending_for(
        &self,
        ref_local: &str,
        model: &str,
        limit: usize,
        since: Option<&str>,
    ) -> Result<Vec<PendingItem>> {
        // Answered from the work list, not the graph (issue #71): the graph
        // query sorted every unenriched image by date on every pass, seconds
        // on a store of a few hundred thousand. What a stage needs before it
        // can run is the same: segmentation waits for the
        // scene objects, the embedding for the long caption. One row per
        // image, never a join (issue #29).
        self.with_work(|w| w.pending(ref_local, model, limit, since))
    }

    /// [`Self::pending_for`] with the gate named by the caller, for a stage
    /// whose gate is not its reference property's (the DINO stage writes
    /// `vectorData` and waits for nothing).
    pub fn pending_for_gated(
        &self,
        ref_local: &str,
        model: &str,
        gate: work::Gate,
        limit: usize,
        since: Option<&str>,
    ) -> Result<Vec<PendingItem>> {
        self.with_work(|w| w.pending_gated(ref_local, model, gate, limit, since))
    }

    /// Images that have every listed (reference, model) pair recorded but no
    /// `pan:enrichmentCompleteDate` yet — the ones the ladder can now mark ready.
    pub fn enrichment_complete_candidates(
        &self,
        required: &[(String, String)],
        limit: usize,
    ) -> Result<Vec<String>> {
        self.with_work(|w| w.complete_candidates(required, limit))
    }

    /// Set `pan:enrichmentCompleteDate` now, once; a later call is a no-op. XMP refreshed.
    pub fn mark_enrichment_complete(&self, id: &str) -> Result<bool> {
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        let already = self
            .store
            .quads_for_pattern(
                Some((&subject).into()),
                Some(pan_iri("enrichmentCompleteDate").as_ref()),
                None,
                Some(self.addr.graph().as_ref()),
            )
            .next()
            .is_some();
        if already {
            return Ok(false);
        }
        self.insert_quads(&[self.quad(&subject, "enrichmentCompleteDate", &now_local())])?;
        self.restamp_committed(id);
        Ok(true)
    }

    // ── describe / enrich ─────────────────────────────────────────────────────

    /// Merge caller facts onto an existing object (loud on unresolvable
    /// predicates). XMP refreshed.
    pub fn describe(&self, id: &str, facts: Facts) -> Result<()> {
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        let quads = facts.into_quads(&subject, &self.cfg.prefixes, &self.cfg.default_prefix, &self.addr)?;
        self.insert_quads(&quads)?;
        self.restamp(id)
    }

    /// The media kind (`image`, `video`, …) an object's files live under —
    /// the first segment of its stored path.
    pub fn media_kind_of(&self, id: &str) -> Result<String> {
        let path = self
            .facts_for(id)?
            .iter()
            .find(|(p, _)| p == &format!("{PAN_NS}mediaPath"))
            .and_then(|(_, v)| v.first().cloned())
            .unwrap_or_default();
        Ok(PanLayout::kind_of_path(&path).to_string())
    }

    /// Per-kind counts for `pand status`: how many images, and how many of
    /// them have each derived record. Answered from the work list, which
    /// is built from the graph the first time it is needed.
    pub fn counts(&self) -> Result<StoreCounts> {
        self.with_work(|w| w.counts())
    }

    /// [`Pan::counts`] when the work list is already built and free right
    /// now; `None` instead of waiting for a build or a pass, so a health
    /// check never blocks on one.
    pub fn counts_now(&self) -> Option<StoreCounts> {
        match self.work.try_lock() {
            Ok(guard) => guard.as_ref().map(|w| w.counts()),
            Err(_) => None,
        }
    }

    /// The image's scene objects (pan:sceneObjects), one per value — the
    /// segmentation prompts. Empty when the caption stage has not run.
    pub fn scene_objects_of(&self, id: &str) -> Result<Vec<String>> {
        Ok(self
            .facts_for(id)?
            .iter()
            .find(|(p, _)| p == &format!("{PAN_NS}sceneObjects"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default())
    }
}

/// What a stage may hand over with its records: the server's own answer
/// saved next to the record, and what Pan asked for.
#[derive(Debug, Clone, Copy, Default)]
pub struct RecordFile<'a> {
    /// Media-root-relative path of the server's own answer, when the stage
    /// saved one. Becomes pan:modelReplyPath on the reference.
    pub model_reply: Option<&'a str>,
    /// What Pan asked the segmentation node for, kept with its answer.
    pub request: Option<&'a enrich::SegmentRequest>,
    /// The model's revision, where it ran, and the version of what ran it,
    /// as the server reported them: pan:modelRevision, pan:provider and
    /// pan:providerVersion on the reference.
    pub revision: Option<&'a str>,
    pub provider: Option<&'a str>,
    pub provider_version: Option<&'a str>,
}

impl<'a> RecordFile<'a> {
    pub fn with_model_reply(mut self, rel: &'a str) -> Self {
        self.model_reply = Some(rel);
        self
    }

    pub fn with_request(mut self, request: &'a enrich::SegmentRequest) -> Self {
        self.request = Some(request);
        self
    }

    pub fn with_provenance(mut self, revision: Option<&'a str>, provider: Option<&'a str>, provider_version: Option<&'a str>) -> Self {
        self.revision = revision;
        self.provider = provider;
        self.provider_version = provider_version;
        self
    }
}

impl Pan {
    /// Where one of a stage's files for `id` lands, relative to the store's
    /// media root: `<kind>/enrichment/<stage>/YYYY/MM/DD/<source file
    /// name>.<stage>.<model>.<ext>`. The source file
    /// name is read from the object's pan:mediaPath, never rebuilt. `ext` is
    /// `nq` for the record, `json` for the server's answer, `png` for a map or
    /// an overlay, `npy` for a vector. Deterministic, so a caller can name the
    /// server's answer before the record exists.
    pub fn enrichment_file(&self, id: &str, stage: &str, model: &str, ext: &str) -> Result<String> {
        let facts = self.facts_for(id)?;
        let val = |local: &str| -> Option<String> {
            facts
                .iter()
                .find(|(p, _)| p == &format!("{PAN_NS}{local}"))
                .and_then(|(_, v)| v.first().cloned())
        };
        let media_path = val("mediaPath").ok_or_else(|| anyhow!("id not found: {id}"))?;
        let stem = Path::new(&media_path)
            .file_stem()
            .and_then(|s| s.to_str())
            .ok_or_else(|| anyhow!("pan:mediaPath of {id} has no file name: {media_path}"))?;
        let created = val("createdDate").unwrap_or_default();
        let shard = created.get(0..10).unwrap_or("0000-00-00").replace('-', "/");
        Ok(PanLayout::enrichment_file_rel(
            PanLayout::kind_of_path(&media_path),
            stage,
            &shard,
            stem,
            model,
            ext,
        ))
    }

    /// Record one model's output for an object as a data file beside the
    /// media plus the graph statements that describe it, then refresh the
    /// XMP so the image's own packet lists the new file. `stage` = the stage
    /// folder and the stage part of the file name (caption / segment / pose /
    /// depth); `ref_local` = reference predicate.
    /// The image links to the reference only; the reference links each record
    /// with pan:item.
    pub fn write_enrichment(
        &self,
        id: &str,
        stage: &str,
        ref_local: &str,
        model: &str,
        records: &[enrich::EnrichmentRecord],
        file: RecordFile<'_>,
    ) -> Result<String> {
        let RecordFile {
            model_reply,
            request,
            revision,
            provider,
            provider_version,
        } = file;
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        let rel = self.enrichment_file(id, stage, model, "nq")?;
        let abs = self.layout.abs(&rel);
        if let Some(parent) = abs.parent() {
            fs::create_dir_all(parent).context("create enrichment dir")?;
        }
        // pan:count only on the segmentation reference (pan:RegionData), the
        // one file that holds many records; caption, vector and pose
        // references carry none.
        let count = (ref_local == "regionData").then_some(records.len());
        // The reference comes first: its IRI is the subject the data file
        // opens with and the node the records hang off.
        let mut r = enrich::EnrichmentRef::new(model, &rel, count);
        if let Some(answer) = model_reply {
            r = r.with_model_reply(answer);
        }
        if let Some(req) = request {
            r = r.with_request(req.clone());
        }
        r = r.with_provenance(revision, provider, provider_version);
        write_atomic(&abs, enrich::build_data_file(&self.addr, &r.iri(&self.addr), records)?.as_bytes())
            .with_context(|| format!("write {}", abs.display()))?;
        let mut quads = enrich::ref_quads(&self.addr, subject.as_str(), ref_local, &r)?;
        quads.extend(enrich::record_quads(&self.addr, &r.iri(&self.addr), records)?);
        if let Err(e) = self.insert_quads(&quads) {
            let _ = fs::remove_file(&abs);
            return Err(e);
        }
        self.restamp_committed(id);
        Ok(rel)
    }

    /// Record an embedding: vector into the index + `.npy` sidecar, the
    /// Embedding record in its own data file beside the `.npy`, a vectorData
    /// reference on the image, XMP refreshed.
    /// `details` is everything the server returned besides the vector (its
    /// own model id, precision, provider, …). Two things happen with it:
    /// `precision` and `provider` become data on the Embedding record
    /// (declared, pan.ttl 0.3.2), and the WHOLE of it is written verbatim to
    /// `<vector>.json` beside the `.npy`, so nothing the server sent is lost.
    /// `model` stays the functional label = the index name; the server's own
    /// model id has no declared property yet and stays in the `.json` only.
    ///
    /// The record lives in `enrichment/embed/YYYY/MM/DD/<source file
    /// name>.embed.<model>.nq`, the same N-Quads shape every other stage
    /// writes (reference node, `pan:item`, the record in full), so a rebuild
    /// from disk recovers its id, dim and producedDate (issue #31). The
    /// reference's `pan:path` names that file; the record's `pan:vectorPath`
    /// names the `.npy` beside it.
    pub fn write_embedding(
        &self,
        id: &str,
        model: &str,
        index_name: &str,
        vec: &[f32],
        details: &serde_json::Map<String, serde_json::Value>,
    ) -> Result<String> {
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        self.add_vector(id, index_name, vec)?;
        // Not saved here: the daemon's flush loop, stop and drop save the
        // index, since a save rewrites its whole file, which can be
        // hundreds of megabytes. The `.npy` and the record below are on disk at once.
        let npy_rel = self.enrichment_file(id, PanLayout::STAGE_EMBED, index_name, "npy")?;
        // Everything the server returned besides the vector, whole, beside
        // the .npy, and named on the reference as pan:modelReplyPath.
        let mut answer_rel: Option<String> = None;
        if !details.is_empty() {
            let rel = self.enrichment_file(id, PanLayout::STAGE_EMBED, index_name, "json")?;
            let side = self.layout.abs(&rel);
            write_atomic(&side, serde_json::to_string_pretty(details)?.as_bytes())
                .with_context(|| format!("write {}", side.display()))?;
            answer_rel = Some(rel);
        }
        let mut rec = enrich::EnrichmentRecord::new(gen_pan_id(), "Embedding", model)
            .field("dim", vec.len().to_string())
            .field("vectorPath", &npy_rel);
        for key in ["precision", "provider"] {
            if let Some(v) = details
                .get(key)
                .and_then(|v| v.as_str())
                .filter(|s| !s.trim().is_empty())
            {
                rec = rec.field(key, v);
            }
        }
        let rel = self.enrichment_file(id, PanLayout::STAGE_EMBED, index_name, "nq")?;
        let abs = self.layout.abs(&rel);
        let mut r = enrich::EnrichmentRef::new(model, &rel, None);
        if let Some(reply) = &answer_rel {
            r = r.with_model_reply(reply);
        }
        write_atomic(
            &abs,
            enrich::build_data_file(&self.addr, &r.iri(&self.addr), std::slice::from_ref(&rec))?.as_bytes(),
        )
        .with_context(|| format!("write {}", abs.display()))?;
        let mut quads = enrich::ref_quads(&self.addr, subject.as_str(), "vectorData", &r)?;
        quads.extend(enrich::record_quads(&self.addr, &r.iri(&self.addr), std::slice::from_ref(&rec))?);
        if let Err(e) = self.insert_quads(&quads) {
            let _ = fs::remove_file(&abs);
            return Err(e);
        }
        self.restamp_committed(id);
        Ok(rel)
    }

    /// Write what the caption stage learned onto the object (pan.ttl 0.3.4):
    /// the two descriptions, the scene objects (one value each) and the scene
    /// fields. Every previous value of those properties goes first, so a
    /// re-caption replaces rather than accumulates. XMP refreshed.
    pub fn set_perception(&self, id: &str, p: &Perception) -> Result<()> {
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        let mut t = self
            .store
            .start_transaction()
            .context("start transaction")?;
        for local in PERCEPTION_FIELDS {
            let old: Vec<Quad> = self
                .store
                .quads_for_pattern(
                    Some((&subject).into()),
                    Some(pan_iri(local).as_ref()),
                    None,
                    Some(self.addr.graph().as_ref()),
                )
                .collect::<std::result::Result<_, _>>()
                .with_context(|| format!("read {local}"))?;
            for q in &old {
                t.remove(q.as_ref());
            }
        }
        t.insert(
            self.quad(&subject, "shortCaption", &p.short_caption)
                .as_ref(),
        );
        t.insert(self.quad(&subject, "longCaption", &p.long_caption).as_ref());
        if !p.prompt_path.trim().is_empty() {
            t.insert(
                self.quad(&subject, "modelPromptPath", &p.prompt_path)
                    .as_ref(),
            );
        }
        for o in &p.scene_objects {
            t.insert(self.quad(&subject, "sceneObjects", o).as_ref());
        }
        for (local, value) in &p.scene {
            t.insert(self.quad(&subject, local, value).as_ref());
        }
        t.commit().context("commit perception")?;
        // The work list gates segmentation on the scene objects and the
        // embedding on the long caption; it has to hear that they exist now,
        // or both passes sit idle until the list is next rebuilt.
        self.refresh_needs(id);
        self.restamp(id)
    }

    /// Set facts a person owns on a media object — rating, isPicked,
    /// isRejected (pan.ttl 0.3.8: a rating lives on the
    /// image, in its XMP, not in a second database). Every key must be a
    /// settable field (see `settable_fields`) and every value must fit the
    /// declared range; one bad key refuses the whole request before anything
    /// is written. Old values of each key are deleted first, so setting
    /// overwrites. Graph and XMP change together: the restamp rewrites the
    /// image's packet.
    pub fn set_fields(&self, id: &str, fields: &[(String, serde_json::Value)]) -> Result<()> {
        let r = self.set_fields_inner(id, fields);
        self.refresh_needs(id);
        r
    }

    fn set_fields_inner(&self, id: &str, fields: &[(String, serde_json::Value)]) -> Result<()> {
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        if fields.is_empty() {
            return Err(anyhow!("nothing to set; give at least one key=value"));
        }
        let settable = settable_fields();
        let mut literals: Vec<(String, Literal)> = Vec::with_capacity(fields.len());
        // relatedToId is a link, not a value, and an image holds several (one
        // per set it is in, one per image it was made from). Setting it ADDS
        // a link; the ones already there stay (putting
        // media in a set and linking a render to its source must be one
        // key=value, never an XMP upload). A link already present is no
        // change, so it is not in `written` and a failed rewrite cannot
        // remove it.
        let mut links: Vec<Quad> = Vec::new();
        for (local, value) in fields {
            if local == "relatedToId" {
                for target in link_values(value)? {
                    let edge = self.link_edge(id, &subject, &target)?;
                    if !self.store.contains(edge.as_ref()).context("check link")? && !links.contains(&edge) {
                        links.push(edge);
                    }
                }
                continue;
            }
            let Some(f) = settable.iter().find(|f| &f.local == local) else {
                return Err(not_settable(local));
            };
            let lit = literal_for(f, value).map_err(|m| anyhow!("invalid value: {m}"))?;
            literals.push((local.clone(), lit));
        }
        let mut t = self
            .store
            .start_transaction()
            .context("start transaction")?;
        let mut previous: Vec<Quad> = Vec::new();
        let mut written: Vec<Quad> = Vec::with_capacity(literals.len() + links.len());
        for edge in links {
            t.insert(edge.as_ref());
            written.push(edge);
        }
        for (local, lit) in &literals {
            let old: Vec<Quad> = self
                .store
                .quads_for_pattern(
                    Some((&subject).into()),
                    Some(pan_iri(local).as_ref()),
                    None,
                    Some(self.addr.graph().as_ref()),
                )
                .collect::<std::result::Result<_, _>>()
                .with_context(|| format!("read {local}"))?;
            for q in &old {
                t.remove(q.as_ref());
            }
            let new = Quad::new(
                subject.clone(),
                pan_iri(local),
                lit.clone(),
                self.addr.graph(),
            );
            t.insert(new.as_ref());
            previous.extend(old);
            written.push(new);
        }
        t.commit().context("commit set")?;
        // The file is rewritten from the graph. If that fails — a mediaPath
        // set to a file that is not there, a file that will not open — the
        // graph goes back to what it held, so the two never disagree.
        if let Err(e) = self.restamp(id) {
            let mut t = self
                .store
                .start_transaction()
                .context("start transaction")?;
            for q in &written {
                t.remove(q.as_ref());
            }
            for q in &previous {
                t.insert(q.as_ref());
            }
            t.commit().context("restore after failed rewrite")?;
            return Err(e.context("nothing was changed: the file could not be rewritten"));
        }
        Ok(())
    }

    /// The edge a `relatedToId=<pan/Class/id>` asks for, checked: the target
    /// is a thing in THIS store — a set (then the ImageSet rules apply: it
    /// must exist and the media must be an image), an image or a video — and
    /// not the media itself. A thing in another namespace (a copia Moment)
    /// is the producer's to say, in the file's XMP or through
    /// POST /media/{id}/xmp, so it is refused here.
    /// Make every set of every kind that `statements` name on `pan:relatedToId`
    /// and that does not exist yet, refusing a set whose kind does not hold
    /// `media_class` (an image naming a VideoSet). Returns the ids made, by
    /// kind (ImageSets, VideoSets); on any failure everything made here is
    /// unmade and the error says `who` named it and `outcome`.
    fn make_named_sets(
        &self,
        statements: &[Quad],
        media_class: &str,
        who: &str,
        outcome: &str,
    ) -> Result<(Vec<String>, Vec<String>)> {
        let related = format!("{PAN_NS}relatedToId");
        let mut named: Vec<(&'static imageset::SetKind, String)> = statements
            .iter()
            .filter(|q| q.predicate.as_str() == related)
            .filter_map(|q| match &q.object {
                Term::NamedNode(n) => imageset::set_kind_of_iri(&self.addr, n.as_str()),
                _ => None,
            })
            .collect();
        named.sort_by(|a, b| a.0.class.cmp(b.0.class).then(a.1.cmp(&b.1)));
        named.dedup();
        for (kind, sid) in &named {
            if kind.member != media_class {
                return Err(anyhow!(
                    "{who} names the set <pan/{}/{sid}>, but this is a pan:{media_class}; a {} takes {}s only. {outcome}",
                    kind.class,
                    kind.class,
                    kind.member.to_ascii_lowercase()
                ));
            }
        }
        let mut made: Vec<(&'static imageset::SetKind, String)> = Vec::new();
        for (kind, sid) in &named {
            if self.mediaset_subject(kind, sid)?.is_none() {
                if let Err(e) = self.mediaset_create_with(kind, sid, None) {
                    for (k, m) in &made {
                        let _ = self.mediaset_unmake(k, m);
                    }
                    return Err(e.context(format!(
                        "{who} names the set <pan/{}/{sid}>, which could not be made. {outcome}",
                        kind.class
                    )));
                }
                made.push((kind, sid.clone()));
            }
        }
        let images = made.iter().filter(|(k, _)| k.class == "ImageSet").map(|(_, id)| id.clone()).collect();
        let videos = made.iter().filter(|(k, _)| k.class == "VideoSet").map(|(_, id)| id.clone()).collect();
        Ok((images, videos))
    }

    fn link_edge(&self, id: &str, subject: &NamedNode, target: &str) -> Result<Quad> {
        let node = link_node(&self.addr, target)?;
        if !node.as_str().starts_with(&self.addr.media_ns()) {
            return Err(anyhow!(
                "relatedToId={target} names something outside Pan; that link is the producer's to write, in the file's XMP or with POST /media/{{id}}/xmp. Nothing was changed."
            ));
        }
        if let Some((kind, set_id)) = imageset::set_kind_of_iri(&self.addr, node.as_str()) {
            return self.mediaset_edge(kind, &set_id, id);
        }
        if &node == subject {
            return Err(anyhow!(
                "relatedToId={target} is the media itself; a thing is not related to itself. Nothing was changed."
            ));
        }
        let target_id = bare_id(target);
        match self.subject_for(&target_id)? {
            Some(found) if found == node => Ok(Quad::new(
                subject.clone(),
                pan_iri("relatedToId"),
                node,
                self.addr.graph(),
            )),
            _ => Err(anyhow!(
                "relatedToId={target} is not an image, video or set in this store. Nothing was changed."
            )),
        }
    }

    /// Remove facts from a media object. Any property pan.ttl declares on an
    /// image may be unset, the same set `set` accepts. Unsetting a field
    /// that has no value is not an error.
    pub fn unset_fields(&self, id: &str, locals: &[String]) -> Result<()> {
        let r = self.unset_fields_inner(id, locals);
        self.refresh_needs(id);
        r
    }

    fn unset_fields_inner(&self, id: &str, locals: &[String]) -> Result<()> {
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        if locals.is_empty() {
            return Err(anyhow!("nothing to unset; give at least one property name"));
        }
        let settable = settable_fields();
        // A link comes off one at a time: `relatedToId=<pan/ImageSet/id>`
        // names which. Bare `relatedToId` would take the image out of every
        // set and away from every source at once, so it is refused.
        let mut link_removals: Vec<Quad> = Vec::new();
        let mut plain: Vec<&String> = Vec::new();
        for local in locals {
            if let Some(target) = local.strip_prefix("relatedToId=") {
                let node = link_node(&self.addr, target)?;
                link_removals.push(Quad::new(
                    subject.clone(),
                    pan_iri("relatedToId"),
                    node,
                    self.addr.graph(),
                ));
            } else if local == "relatedToId" {
                return Err(anyhow!(
                    "relatedToId holds several links; say which one comes off, as relatedToId=<pan/ImageSet/id> or <pan/VideoSet/id> (or an image or video id). Nothing was changed."
                ));
            } else if settable.iter().any(|f| &f.local == local) {
                plain.push(local);
            } else {
                return Err(not_settable(local));
            }
        }
        let mut t = self
            .store
            .start_transaction()
            .context("start transaction")?;
        for q in &link_removals {
            t.remove(q.as_ref());
        }
        for local in plain {
            let old: Vec<Quad> = self
                .store
                .quads_for_pattern(
                    Some((&subject).into()),
                    Some(pan_iri(local).as_ref()),
                    None,
                    Some(self.addr.graph().as_ref()),
                )
                .collect::<std::result::Result<_, _>>()
                .with_context(|| format!("read {local}"))?;
            for q in &old {
                t.remove(q.as_ref());
            }
        }
        t.commit().context("commit unset")?;
        self.restamp(id)
    }

    /// Everything that exists only because one media object does: the object
    /// itself, its thumbnail, its stage references and the records each
    /// holds, and every file any of them names. Read from the graph; no path
    /// is guessed. A node the object merely points at (a set, a Moment) is
    /// someone else's and is not in here.
    pub(crate) fn belongings(&self, id: &str) -> Result<Belongings> {
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        let facts = self.facts_for(id)?;
        let pan_val = |local: &str| -> Option<String> {
            facts
                .iter()
                .find(|(p, _)| p == &format!("{PAN_NS}{local}"))
                .and_then(|(_, v)| v.first().cloned())
        };
        let mut files: Vec<String> = Vec::new();
        files.extend(pan_val("mediaPath"));
        // The file as it arrived, when Pan converted it to PNG: kept under
        // img/original/ and named by pan:sourceFile. It belongs to the
        // object as much as the PNG does, so a delete removes it too
        // rather than leaving it on disk with nothing pointing at it.
        files.extend(pan_val("sourceFile"));
        let mut nodes: Vec<NamedNode> = vec![subject.clone()];
        let own_links = [
            "thumbnail",
            "captionData",
            "vectorData",
            "poseData",
            "regionData",
            "depthData",
            face::REF_LOCAL,
            text::REF_LOCAL,
        ];
        // Face vectors sit in their index under the FACE's id, not the
        // image's.
        let mut face_ids: Vec<String> = Vec::new();
        for (pred, values) in &facts {
            let Some(local) = pred.strip_prefix(PAN_NS) else {
                continue;
            };
            if !own_links.contains(&local) {
                continue;
            }
            for v in values {
                let Ok(node) = NamedNode::new(v.as_str()) else {
                    continue;
                };
                for field in ["path", "modelReplyPath"] {
                    files.extend(self.node_field(v, field)?);
                }
                let items: Vec<NamedNode> = self
                    .store
                    .quads_for_pattern(
                        Some((&node).into()),
                        Some(pan_iri("item").as_ref()),
                        None,
                        Some(self.addr.graph().as_ref()),
                    )
                    .filter_map(|q| q.ok())
                    .filter_map(|q| match q.object {
                        oxigraph::model::Term::NamedNode(n) => Some(n),
                        _ => None,
                    })
                    .collect();
                for item in items {
                    for field in ["vectorPath", "depthMapPath", "overlayPath", "maskPath"] {
                        files.extend(self.node_field(item.as_str(), field)?);
                    }
                    if local == face::REF_LOCAL {
                        face_ids.push(bare_id(item.as_str()));
                    }
                    nodes.push(item);
                }
                nodes.push(node);
            }
        }
        files.sort();
        files.dedup();
        let mut statements: Vec<Quad> = Vec::new();
        for s in &nodes {
            for q in self.store.quads_for_pattern(
                Some(s.into()),
                None,
                None,
                Some(self.addr.graph().as_ref()),
            ) {
                statements.push(q.context("read statements")?);
            }
        }
        Ok(Belongings {
            subject,
            files,
            nodes,
            face_ids,
            statements,
        })
    }

    /// Take a node out of every vector index, in memory or on disk, loading
    /// one from disk only if its key map says the node is in it. An index in
    /// memory may not be on disk yet (saves run every FLUSH_INTERVAL), so the
    /// names come from both. The node is an image for image embeddings and a
    /// Face record for face vectors.
    /// Take `id` out of one index (opened from disk if need be), if it is there.
    pub(crate) fn remove_from_index(&self, id: &str, index_name: &str) -> Result<()> {
        if let Some(handle) = self.index_handle(index_name)? {
            locked(&handle).remove_id(id);
        }
        Ok(())
    }

    pub(crate) fn remove_from_indexes(&self, id: &str) -> Result<()> {
        validate_pan_id(id)?;
        let mut index_names: Vec<String> = locked(&self.indexes).keys().cloned().collect();
        if let Ok(rd) = fs::read_dir(&self.layout.hnsw_root) {
            for e in rd.filter_map(|e| e.ok()) {
                // An index not yet saved lives only in its journal, and the
                // id may be in it all the same.
                if !e.path().join("index.usearch").exists() && !e.path().join(INDEX_JOURNAL).exists() {
                    continue;
                }
                if let Some(n) = e.file_name().to_str() {
                    if !index_names.iter().any(|x| x == n) {
                        index_names.push(n.to_string());
                    }
                }
            }
        }
        // One index at a time: its handle is looked up, then only its own
        // lock is held while the node is taken out.
        for name in index_names {
            let in_memory = locked(&self.indexes).get(&name).cloned();
            let handle = if let Some(handle) = in_memory {
                handle
            } else {
                // The key map answers without opening the index; an index
                // with a journal may hold the id where the map does not say.
                let dir = self.layout.hnsw_root.join(&name);
                let known =
                    fs::read_to_string(dir.join("keymap.json"))
                        .ok()
                        .and_then(|raw| serde_json::from_str::<HashMap<String, u64>>(&raw).ok())
                        .map(|m| m.contains_key(id))
                        .unwrap_or(false)
                        || fs::metadata(dir.join(INDEX_JOURNAL)).is_ok_and(|m| m.len() > 0);
                if !known {
                    continue;
                }
                match self.index_handle(&name)? {
                    Some(handle) => handle,
                    None => continue,
                }
            };
            locked(&handle).remove_id(id);
        }
        Ok(())
    }

    /// Forget one stage's result for one image so the stage runs it again:
    /// the reference node, the records it holds, every file they name (the
    /// record file, the server's reply, the vector, the depth map, the
    /// overlays, the masks), the vector index entry when the stage is embed,
    /// and the completion date, since the image is not complete without it. The
    /// image's XMP is rewritten without the reference. Used for redoing
    /// embeddings after the text they are built from changes. `ref_local` is the reference property: vectorData,
    /// captionData, regionData, poseData or depthData.
    pub fn forget_enrichment(&self, id: &str, ref_local: &str) -> Result<ForgetReport> {
        self.forget_enrichment_of(id, ref_local, None)
    }

    /// [`Self::forget_enrichment`] for one model's result only. Two stages
    /// write `vectorData` (the joint embedding and DINO), so
    /// redoing one must not throw away the other's vector: with `model`
    /// given, only references from that model go, and only that model's
    /// index (indexes are named by model) loses the image.
    pub fn forget_enrichment_of(
        &self,
        id: &str,
        ref_local: &str,
        model: Option<&str>,
    ) -> Result<ForgetReport> {
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        let refs = [
            "vectorData",
            "captionData",
            "regionData",
            "poseData",
            depth::REF_LOCAL,
            face::REF_LOCAL,
            text::REF_LOCAL,
        ];
        if !refs.contains(&ref_local) {
            return Err(anyhow!(
                "{ref_local} is not a stage reference; one of {}",
                refs.join(", ")
            ));
        }
        let facts = self.facts_for(id)?;
        let nodes: Vec<String> = facts
            .iter()
            .find(|(p, _)| p == &format!("{PAN_NS}{ref_local}"))
            .map(|(_, v)| v.clone())
            .unwrap_or_default();
        let mut report = ForgetReport::default();
        if nodes.is_empty() {
            return Ok(report);
        }
        let g = self.addr.graph();
        let mut rels: Vec<String> = Vec::new();
        let mut linked: Vec<NamedNode> = Vec::new();
        let mut models: Vec<String> = Vec::new();
        let mut face_ids: Vec<String> = Vec::new();
        for v in &nodes {
            let Ok(node) = NamedNode::new(v.as_str()) else {
                continue;
            };
            let node_models = self.node_field(v, "enrichmentModel")?;
            if let Some(m) = model {
                if !node_models.iter().any(|x| x == m) {
                    continue;
                }
            }
            models.extend(node_models);
            for field in ["path", "modelReplyPath"] {
                rels.extend(self.node_field(v, field)?);
            }
            let items: Vec<NamedNode> = self
                .store
                .quads_for_pattern(
                    Some((&node).into()),
                    Some(pan_iri("item").as_ref()),
                    None,
                    Some(g.as_ref()),
                )
                .filter_map(|q| q.ok())
                .filter_map(|q| match q.object {
                    Term::NamedNode(n) => Some(n),
                    _ => None,
                })
                .collect();
            for item in items {
                for field in ["vectorPath", "depthMapPath", "overlayPath", "maskPath"] {
                    rels.extend(self.node_field(item.as_str(), field)?);
                }
                if ref_local == face::REF_LOCAL {
                    face_ids.push(bare_id(item.as_str()));
                }
                linked.push(item);
            }
            linked.push(node);
        }
        rels.sort();
        rels.dedup();
        // Graph first, then files: a file left behind is litter, a fact left
        // behind would make the stage think the work is done.
        let mut t = self
            .store
            .start_transaction()
            .context("start transaction")?;
        for s in &linked {
            let qs: Vec<Quad> = self
                .store
                .quads_for_pattern(Some(s.into()), None, None, Some(g.as_ref()))
                .collect::<std::result::Result<_, _>>()
                .context("scan for forget")?;
            for q in &qs {
                t.remove(q.as_ref());
            }
            report.facts_removed += qs.len();
        }
        for local in [ref_local, "enrichmentCompleteDate"] {
            let qs: Vec<Quad> = self
                .store
                .quads_for_pattern(
                    Some((&subject).into()),
                    Some(pan_iri(local).as_ref()),
                    None,
                    Some(g.as_ref()),
                )
                .collect::<std::result::Result<_, _>>()
                .context("scan for forget")?;
            for q in &qs {
                // One model's redo keeps the other models' references.
                if local == ref_local
                    && !linked.iter().any(|n| q.object == Term::NamedNode(n.clone()))
                {
                    continue;
                }
                t.remove(q.as_ref());
                report.facts_removed += 1;
            }
        }
        t.commit().context("commit forget")?;
        for rel in &rels {
            let abs = self.layout.abs(rel);
            if abs.exists() {
                fs::remove_file(&abs).with_context(|| format!("remove {}", abs.display()))?;
                report.files_removed += 1;
            }
        }
        if ref_local == "vectorData" {
            match model {
                Some(m) => self.remove_from_index(id, m)?,
                None => self.remove_from_indexes(id)?,
            }
        }
        if ref_local == face::REF_LOCAL {
            for fid in &face_ids {
                self.remove_from_indexes(fid)?;
            }
        }
        self.changed();
        if let Some(w) = locked(&self.work).as_mut() {
            for m in &models {
                w.forget(ref_local, m, subject.as_str());
            }
        }
        self.refresh_needs(id);
        self.restamp_committed(id);
        Ok(report)
    }

    // ── vectors + search ──────────────────────────────────────────────────────

    /// Attach a vector: `.npy` sidecar + the named HNSW index. Idempotent per
    /// (id, index): `Ok(false)` when already present.
    pub fn add_vector(&self, id: &str, index_name: &str, vec: &[f32]) -> Result<bool> {
        validate_pan_id(id)?;
        let npy_abs = self.layout.abs(&self.enrichment_file(
            id,
            PanLayout::STAGE_EMBED,
            index_name,
            "npy",
        )?);
        self.index_insert(id, index_name, vec, Some(&npy_abs))
    }

    /// Put one vector into the named index under `key_id`, writing the
    /// `.npy` first when a path is given. The key is whatever node the vector
    /// belongs to: the image for an image embedding, the Face record for a
    /// face (`crate::face`), which writes its own `.npy` and passes `None`.
    /// Idempotent per (key, index): `Ok(false)` when already present.
    pub(crate) fn index_insert(
        &self,
        id: &str,
        index_name: &str,
        vec: &[f32],
        npy_abs: Option<&Path>,
    ) -> Result<bool> {
        validate_pan_id(id)?;
        let handle = self.index_handle_or_create(index_name, vec.len())?;
        let mut guard = locked(&handle);
        let vi = &mut *guard;
        if vec.len() != vi.dim {
            return Err(anyhow!(
                "vector dim {} does not match index {} dim {}",
                vec.len(),
                index_name,
                vi.dim
            ));
        }
        if vi.id_to_key.contains_key(id) {
            return Ok(false);
        }
        if let Some(npy_abs) = npy_abs {
            npy::write_f32_1d(npy_abs, vec)?;
        }
        vi.add(id, vec, index_name)?;
        Ok(true)
    }

    /// Build the named vector index again from the graph and the `.npy`
    /// files, replacing whatever is on disk and in memory under that name.
    /// Every record whose `pan:enrichmentModel` is the index name and that carries a
    /// `pan:vectorPath` goes in: under the image's id when the record is an
    /// image embedding (reached through `pan:vectorData`), under its own id
    /// for everything else (a Face). This index's own lock is held
    /// throughout, so no vector is written to it and it is not saved while
    /// this runs; every other index stays free. The rebuilt index is put
    /// into the handle already in the map, so a caller holding that handle
    /// sees the new index. For when the files on disk are damaged: the first
    /// write to such an index fails naming this. Refuses when the graph
    /// names no vector for the index, rather than writing an empty one.
    pub fn rebuild_index(&self, index_name: &str) -> Result<IndexRebuild> {
        validate_index_name(index_name)?;
        let started = std::time::Instant::now();
        // The handle to rebuild into. The files on disk are not read: they
        // may be the damaged ones this call is here to replace. When the
        // index is not in memory, an empty stand-in goes into the map so
        // that writers arriving meanwhile wait on its lock; it is locked
        // before the map lock is released, which cannot block because no
        // one else has the handle yet.
        let dir = self.layout.hnsw_root.join(index_name);
        let dir_was_there = dir.exists();
        let handle: IndexHandle;
        let mut guard: MutexGuard<'_, VectorIndex>;
        let stand_in: bool;
        {
            let mut indexes = locked(&self.indexes);
            let existing = indexes.get(index_name).cloned();
            match existing {
                Some(h) => {
                    drop(indexes);
                    handle = h;
                    guard = locked(&handle);
                    stand_in = false;
                }
                None => {
                    handle = Arc::new(Mutex::new(VectorIndex::empty(
                        &self.layout.hnsw_root,
                        index_name,
                        0,
                    )?));
                    guard = locked(&handle);
                    indexes.insert(index_name.to_string(), Arc::clone(&handle));
                    stand_in = true;
                }
            }
        }
        match self.rebuilt_index(index_name, started) {
            Ok((fresh, report)) => {
                *guard = fresh;
                Ok(report)
            }
            Err(e) => {
                // Leave things as they were. An index that was in memory
                // keeps its old contents. A stand-in is taken back out of
                // the map, so the next use opens the index from disk as it
                // would have without this call.
                drop(guard);
                if stand_in {
                    let mut indexes = locked(&self.indexes);
                    if indexes
                        .get(index_name)
                        .is_some_and(|h| Arc::ptr_eq(h, &handle))
                    {
                        indexes.remove(index_name);
                    }
                    drop(indexes);
                    if !dir_was_there {
                        // Only removes the directory when it is still empty.
                        let _ = fs::remove_dir(&dir);
                    }
                }
                Err(e)
            }
        }
    }

    /// Write one index again from scratch, holding every vector it holds now
    /// except those keyed by an id in `without`: a new index file, a new key
    /// map and an empty journal. Taking a vector out only marks it dead, and
    /// the next save folds the old file into the new one, so its bytes can
    /// outlast it; a file written from scratch never held them. Answers how
    /// many vectors the new file holds. With none left, the index's folder
    /// is removed.
    pub fn compact_index(&self, index_name: &str, without: &HashSet<String>) -> Result<usize> {
        validate_index_name(index_name)?;
        let dir = self.layout.hnsw_root.join(index_name);
        let Some(handle) = self.index_handle(index_name)? else {
            if dir.exists() {
                fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
            }
            return Ok(0);
        };
        let mut guard = locked(&handle);
        let mut live: Vec<(String, u64)> = guard
            .id_to_key
            .iter()
            .filter(|(id, _)| !without.contains(*id))
            .map(|(id, key)| (id.clone(), *key))
            .collect();
        live.sort_by_key(|(_, key)| *key);
        if live.is_empty() {
            drop(guard);
            locked(&self.indexes).remove(index_name);
            fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
            return Ok(0);
        }
        let dim = guard.dim;
        let mut fresh = VectorIndex::empty(&self.layout.hnsw_root, index_name, dim)?;
        fresh.added_since.reserve(live.len().max(1024))?;
        let mut buf = vec![0f32; dim];
        for (id, key) in &live {
            if !guard.get(*key, &mut buf)? {
                return Err(anyhow!(
                    "index {index_name} names {id} but holds no vector for it; nothing was written. \
                     Rebuild the index from the vectors on disk first."
                ));
            }
            fresh.add_in_memory(id, &buf, index_name)?;
        }
        fresh.save()?;
        *guard = fresh;
        Ok(live.len())
    }

    /// The work of [`Pan::rebuild_index`]: read the graph and the `.npy`
    /// files into a new index, save it over the files on disk, and hand it
    /// back with the report. The caller holds the lock of the index being
    /// replaced, which keeps a periodic save of the old one from writing
    /// the same files at the same time.
    fn rebuilt_index(
        &self,
        index_name: &str,
        started: std::time::Instant,
    ) -> Result<(VectorIndex, IndexRebuild)> {
        let q = format!(
            "SELECT ?img ?link ?node ?vp WHERE {{ ?img ?link ?ref . ?ref pan:item ?node . \
             ?node pan:vectorPath ?vp ; pan:enrichmentModel {} . }}",
            oxigraph::model::Literal::new_simple_literal(index_name)
        );
        // (id the vector is keyed by, the vector file's path from the media root)
        let mut rows: Vec<(String, String)> = Vec::new();
        if let QueryResults::Solutions(sols) = self.query(&q)? {
            for s in sols {
                let s = s?;
                let Some(Term::NamedNode(link)) = s.get("link") else {
                    continue;
                };
                let Some(local) = link.as_str().strip_prefix(config::PAN_NS) else {
                    continue;
                };
                if !work::REF_LOCALS.contains(&local) {
                    continue;
                }
                let keyed = if local == "vectorData" {
                    s.get("img")
                } else {
                    s.get("node")
                };
                let Some(Term::NamedNode(n)) = keyed else {
                    continue;
                };
                let Some(Term::Literal(vp)) = s.get("vp") else {
                    continue;
                };
                let id = n.as_str().rsplit('/').next().unwrap_or("").to_string();
                rows.push((id, vp.value().to_string()));
            }
        }
        rows.sort();
        rows.dedup();
        if rows.is_empty() {
            return Err(anyhow!(
                "the graph names no vector for index {index_name}: no record with pan:enrichmentModel \
                 {index_name:?} and a pan:vectorPath. Nothing to rebuild; a stage run writes \
                 the index as it goes."
            ));
        }
        let mut fresh: Option<VectorIndex> = None;
        let mut missing = 0usize;
        let mut missing_sample = Vec::new();
        for (id, rel) in &rows {
            let npy_abs = self.layout.abs(rel);
            if !npy_abs.exists() {
                missing += 1;
                if missing_sample.len() < 20 {
                    missing_sample.push(rel.clone());
                }
                continue;
            }
            let vec = npy::read_f32_1d(&npy_abs)
                .with_context(|| format!("read {}", npy_abs.display()))?;
            let vi = match fresh.as_mut() {
                Some(vi) => vi,
                None => {
                    let vi = VectorIndex::empty(&self.layout.hnsw_root, index_name, vec.len())?;
                    vi.added_since.reserve(rows.len().max(1024))?;
                    fresh.insert(vi)
                }
            };
            if vec.len() != vi.dim {
                return Err(anyhow!(
                    "{} holds a {}-d vector; index {index_name} is {}-d",
                    npy_abs.display(),
                    vec.len(),
                    vi.dim
                ));
            }
            if vi.id_to_key.contains_key(id) {
                continue;
            }
            let key = vi.next_key;
            vi.next_key += 1;
            vi.id_to_key.insert(id.clone(), key);
            vi.key_to_id.insert(key, id.clone());
            vi.added.push((chrono::Utc::now().timestamp_millis(), key));
            vi.added_since
                .add(key, &vec)
                .map_err(|e| anyhow!("usearch add (id {id}, index {index_name}): {e}"))?;
        }
        let Some(mut vi) = fresh else {
            return Err(anyhow!(
                "none of the {} vector files the graph names for index {index_name} is on disk \
                 (first: {}); nothing to rebuild from",
                rows.len(),
                missing_sample.first().cloned().unwrap_or_default()
            ));
        };
        vi.save()?;
        let report = IndexRebuild {
            index: index_name.to_string(),
            dim: vi.dim,
            vectors: vi.id_to_key.len(),
            missing,
            missing_sample,
            seconds: started.elapsed().as_secs_f64(),
        };
        Ok((vi, report))
    }

    pub fn contains_id(&self, id: &str, index_name: &str) -> bool {
        let handle = locked(&self.indexes).get(index_name).cloned();
        handle
            .map(|h| locked(&h).id_to_key.contains_key(id))
            .unwrap_or(false)
    }

    /// `(dim, count)` for every index visible on disk or in memory.
    pub fn index_stats(&self) -> Vec<(String, IndexStats)> {
        let handles: Vec<(String, IndexHandle)> = locked(&self.indexes)
            .iter()
            .map(|(name, handle)| (name.clone(), Arc::clone(handle)))
            .collect();
        let mut out: Vec<(String, IndexStats)> = handles
            .iter()
            .map(|(name, handle)| {
                let vi = locked(handle);
                (
                    name.clone(),
                    IndexStats {
                        dim: vi.dim,
                        count: vi.id_to_key.len(),
                    },
                )
            })
            .collect();
        if let Ok(rd) = fs::read_dir(&self.layout.hnsw_root) {
            for e in rd.filter_map(|e| e.ok()) {
                let Some(name) = e.file_name().to_str().map(String::from) else {
                    continue;
                };
                if handles.iter().any(|(n, _)| *n == name) || !e.path().join("index.usearch").exists() {
                    continue;
                }
                let count = fs::read_to_string(e.path().join("keymap.json"))
                    .ok()
                    .and_then(|raw| serde_json::from_str::<HashMap<String, u64>>(&raw).ok())
                    .map(|m| m.len())
                    .unwrap_or(0);
                out.push((name, IndexStats { dim: 0, count }));
            }
        }
        out.sort_by(|a, b| a.0.cmp(&b.0));
        out
    }

    /// Hybrid query — THE reason Pan exists. The SPARQL `where` (constraining
    /// `?s`, the media subject) gates the candidate set; usearch kNN ranks by
    /// cosine similarity to `like`. Pre-filter then search, joined at the
    /// application layer by the id↔key map. An empty `where` is pure kNN
    /// over the whole index with no graph pass at all.
    ///
    /// The caller's pattern goes FIRST in the group and the type check after
    /// it: the query engine joins in written order, and a selective pattern
    /// written after `?s a pan:Image` costs a scan of every image (seconds
    /// against milliseconds on a few hundred thousand images).
    ///
    /// `exclude` keeps one id out of the hits: the image a
    /// nearest-to-this-image search started from, which would otherwise be
    /// its own first hit at score 1.
    pub fn search(
        &self,
        where_clause: &str,
        like: &[f32],
        k: usize,
        index_name: &str,
        exclude: Option<&str>,
    ) -> Result<Vec<SearchHit>> {
        validate_index_name(index_name)?;
        let gated = !where_clause.trim().is_empty();
        let mut candidate_ids: HashSet<String> = HashSet::new();
        if gated {
            let q = format!(
                "{}
                 SELECT DISTINCT ?s WHERE {{
                   {where_clause}
                   {{ ?s a pan:Image }} UNION {{ ?s a pan:Video }}
                 }}",
                self.prefix_prologue()
            );
            if let QueryResults::Solutions(sols) = self
                .run_query(&q)
                .map_err(|e| anyhow!("search where-clause: {e}"))?
            {
                for s in sols {
                    let s = s?;
                    if let Some(t) = s.get("s") {
                        candidate_ids.insert(bare_id(&term_str(t)));
                    }
                }
            }
            if candidate_ids.is_empty() {
                return Ok(vec![]);
            }
        }
        let handle = self
            .index_handle(index_name)?
            .ok_or_else(|| anyhow!("no such index: {index_name} (no vectors attached yet?)"))?;
        let vi = locked(&handle);
        if vi.dim != like.len() {
            return Err(anyhow!(
                "query embedding dim {} does not match index {} dim {}",
                like.len(),
                index_name,
                vi.dim
            ));
        }
        let excluded: Option<u64> = exclude.and_then(|id| vi.id_to_key.get(id).copied());
        let matches = if gated {
            let candidate_keys: HashSet<u64> = candidate_ids
                .iter()
                .filter_map(|c| vi.id_to_key.get(c).copied())
                .filter(|key| Some(*key) != excluded)
                .collect();
            if candidate_keys.is_empty() {
                return Ok(vec![]);
            }
            let total = vi.id_to_key.len() as f32;
            let selectivity = (candidate_keys.len() as f32 / total).max(0.001);
            let ef = ((k as f32 / selectivity).clamp(64.0, 4096.0)) as usize;
            vi.nearest(like, k, ef, |key| candidate_keys.contains(&key))?
        } else {
            vi.nearest(like, k, (k.max(1) * 2).clamp(64, 4096), |key| Some(key) != excluded)?
        };
        let mut hits = Vec::with_capacity(matches.len());
        for (key, distance) in &matches {
            if let Some(id) = vi.key_to_id.get(key) {
                hits.push(SearchHit {
                    id: id.clone(),
                    score: 1.0 - *distance,
                });
            }
        }
        Ok(hits)
    }

    /// Whether an index of this name exists, on disk or in memory.
    pub fn has_index(&self, index_name: &str) -> Result<bool> {
        validate_index_name(index_name)?;
        Ok(self.index_handle(index_name)?.is_some())
    }

    /// The stored vector of one image in one index, read from the index.
    /// An index of vectors of length one keeps them in 16-bit floats, so
    /// they come back to about three significant figures; the `.npy` beside
    /// the embedding record holds them whole. None when there is no such index, or the image has no
    /// vector in it yet.
    pub fn stored_vector(&self, id: &str, index_name: &str) -> Result<Option<Vec<f32>>> {
        validate_index_name(index_name)?;
        let Some(handle) = self.index_handle(index_name)? else {
            return Ok(None);
        };
        let vi = locked(&handle);
        let Some(key) = vi.id_to_key.get(id).copied() else {
            return Ok(None);
        };
        let mut buf = vec![0f32; vi.dim];
        let found = vi
            .get(key, &mut buf)
            .map_err(|e| anyhow!("read the vector of {id} from index {index_name}: {e}"))?;
        if !found {
            return Ok(None);
        }
        Ok(Some(buf))
    }

    /// Every vector in one index at this moment: a snapshot copied out of
    /// the index under that index's own lock and handed back row by row in key order, so
    /// a slow reader never holds the lock. `data` is row-major, `ids.len()`
    /// rows of `dim`. None when there is no such index.
    pub fn all_vectors(&self, index_name: &str) -> Result<Option<VectorRows>> {
        validate_index_name(index_name)?;
        let Some(handle) = self.index_handle(index_name)? else {
            return Ok(None);
        };
        let vi = locked(&handle);
        let mut keys: Vec<(u64, &String)> = vi.id_to_key.iter().map(|(id, k)| (*k, id)).collect();
        keys.sort_unstable();
        let dim = vi.dim;
        let mut ids = Vec::with_capacity(keys.len());
        let mut data: Vec<f32> = Vec::with_capacity(keys.len() * dim);
        let mut buf = vec![0f32; dim];
        for (key, id) in keys {
            let found = vi
                .get(key, &mut buf)
                .map_err(|e| anyhow!("read the vector of {id} from index {index_name}: {e}"))?;
            if !found {
                continue;
            }
            ids.push(id.clone());
            data.extend_from_slice(&buf);
        }
        Ok(Some(VectorRows { dim, ids, data }))
    }

    /// The vectors added to `index_name` at or after `since` (RFC3339 with a
    /// zone): the changes feed behind `GET /embeddings?since=`. Only those
    /// vectors are read out of the index. When `since` is after this copy of
    /// the index was loaded, the answer comes from the in-memory list of
    /// additions, without touching the graph; otherwise from the graph's
    /// records ([`embedded_since`]), which is slow on a large store but right.
    pub fn vectors_since(&self, index_name: &str, since: &str) -> Result<Option<VectorRows>> {
        validate_index_name(index_name)?;
        let since_ms = chrono::DateTime::parse_from_rfc3339(since)
            .map_err(|e| anyhow!("since must be RFC3339 with a zone, e.g. 2026-11-04T08:00:00-08:00: {e}"))?
            .timestamp_millis();
        let from_memory: Option<Vec<u64>> = {
            let Some(handle) = self.index_handle(index_name)? else {
                return Ok(None);
            };
            let vi = locked(&handle);
            (since_ms >= vi.loaded_ms).then(|| {
                let first = vi.added.partition_point(|(t, _)| *t < since_ms);
                vi.added[first..].iter().map(|(_, k)| *k).collect()
            })
        };
        let keys: Vec<u64> = match from_memory {
            Some(keys) => keys,
            None => {
                let ids = self.embedded_since(index_name, since)?;
                let Some(handle) = self.index_handle(index_name)? else {
                    return Ok(None);
                };
                let vi = locked(&handle);
                let mut keys: Vec<u64> = ids.iter().filter_map(|id| vi.id_to_key.get(id).copied()).collect();
                keys.sort_unstable();
                keys
            }
        };
        let Some(handle) = self.index_handle(index_name)? else {
            return Ok(None);
        };
        let vi = locked(&handle);
        let dim = vi.dim;
        let mut ids = Vec::with_capacity(keys.len());
        let mut data: Vec<f32> = Vec::with_capacity(keys.len() * dim);
        let mut buf = vec![0f32; dim];
        for key in keys {
            // A key added and then removed (a wipe, a redo) is gone.
            let Some(id) = vi.key_to_id.get(&key) else { continue };
            let found = vi
                .get(key, &mut buf)
                .map_err(|e| anyhow!("read the vector of {id} from index {index_name}: {e}"))?;
            if !found {
                continue;
            }
            ids.push(id.clone());
            data.extend_from_slice(&buf);
        }
        Ok(Some(VectorRows { dim, ids, data }))
    }

    /// The vectors of the given images in one index, in the order asked
    /// (`<pan/Image/x>`, `pan/Image/x` or the bare id). An id with no vector
    /// in the index is left out, so `ids` may be shorter than the request;
    /// the second value is how many were left out. None when there is no
    /// such index.
    pub fn vectors_for(&self, index_name: &str, wanted: &[String]) -> Result<Option<(VectorRows, usize)>> {
        validate_index_name(index_name)?;
        let Some(handle) = self.index_handle(index_name)? else {
            return Ok(None);
        };
        let vi = locked(&handle);
        let dim = vi.dim;
        let mut ids = Vec::with_capacity(wanted.len());
        let mut data: Vec<f32> = Vec::with_capacity(wanted.len() * dim);
        let mut buf = vec![0f32; dim];
        let mut missing = 0usize;
        for given in wanted {
            let id = bare_id(given);
            let Some(key) = vi.id_to_key.get(&id).copied() else {
                missing += 1;
                continue;
            };
            let found = vi
                .get(key, &mut buf)
                .map_err(|e| anyhow!("read the vector of {id} from index {index_name}: {e}"))?;
            if !found {
                missing += 1;
                continue;
            }
            ids.push(id);
            data.extend_from_slice(&buf);
        }
        Ok(Some((VectorRows { dim, ids, data }, missing)))
    }

    /// Score every image in the store with a caller's ensemble of linear
    /// heads, and hand back only the slices asked for. Head `h` of image `x`
    /// is `sigmoid(Σ_index heads[index][h] · x[index] + bias[h])`; each image
    /// gets the mean and the spread (population standard deviation) of its
    /// heads, and its percentile among everything scored (rank of the mean,
    /// 0 lowest, 1 highest). An image is scored only when it has a vector in
    /// every index named. Nothing is stored. The vectors are read out a few
    /// thousand at a time, each batch under the index lock and scored after
    /// it is released, so a search or an embed never waits more than a few
    /// milliseconds behind it.
    pub fn score_store(&self, req: &ScoreRequest) -> Result<ScoreResult> {
        let started = std::time::Instant::now();
        let heads_n = req.bias.len();
        if req.indexes.is_empty() {
            return Err(anyhow!("indexes is empty; name at least one index with its heads"));
        }
        if heads_n == 0 || heads_n > 64 {
            return Err(anyhow!("bias has {heads_n} entries; give one bias per head, 1 to 64 heads"));
        }
        for ix in &req.indexes {
            validate_index_name(&ix.index)?;
            if ix.heads.len() != heads_n {
                return Err(anyhow!(
                    "index {} has {} heads and bias has {heads_n}; every index needs one weight row per head, in the same order as bias",
                    ix.index,
                    ix.heads.len()
                ));
            }
            if let Some(pb) = &ix.present_bias {
                if !ix.optional {
                    return Err(anyhow!(
                        "index {} has present_bias but is not optional; present_bias is for an index only some images have",
                        ix.index
                    ));
                }
                if pb.len() != heads_n {
                    return Err(anyhow!(
                        "index {} has {} present_bias entries and bias has {heads_n}; give one per head",
                        ix.index,
                        pb.len()
                    ));
                }
            }
        }
        // The images come from the indexes every image must have; an
        // optional index only adds to what they let in.
        let Some(base) = req.indexes.iter().position(|ix| !ix.optional) else {
            return Err(anyhow!(
                "every index is optional; name at least one index every scored image must have"
            ));
        };
        // Who is left out, and (with a set) who is the only one let in.
        let mut excluded: HashSet<String> = req.exclude_ids.iter().map(|i| bare_id(i)).collect();
        if req.exclude_rejected {
            // The plain pattern, not FILTER(STR(?v) = "true"): the filter
            // makes oxigraph walk every value, seconds against milliseconds.
            let q = "SELECT ?s WHERE { ?s pan:isRejected true }";
            if let QueryResults::Solutions(sols) = self.query(q)? {
                for sol in sols {
                    if let Some(t) = sol?.get("s") {
                        excluded.insert(bare_id(&term_str(t)));
                    }
                }
            }
        }
        let only: Option<HashSet<String>> = match &req.set_id {
            Some(set) => Some(
                self.imageset_members(&bare_id(set))?
                    .iter()
                    .map(|i| bare_id(i))
                    .collect(),
            ),
            None => None,
        };
        // The images to score: every id in the first index, in key order,
        // that passes the gates. Dims are checked here, each index under its
        // own lock, one at a time.
        let (candidates, gated_out): (Vec<String>, usize) = {
            for ix in &req.indexes {
                let handle = self
                    .index_handle(&ix.index)?
                    .ok_or_else(|| anyhow!("no such index: {} (no vectors attached yet?)", ix.index))?;
                let vi = locked(&handle);
                for (h, w) in ix.heads.iter().enumerate() {
                    if w.len() != vi.dim {
                        return Err(anyhow!(
                            "head {h} of index {} has {} weights; the index's vectors have {}",
                            ix.index,
                            w.len(),
                            vi.dim
                        ));
                    }
                }
            }
            let handle = self
                .index_handle(&req.indexes[base].index)?
                .ok_or_else(|| anyhow!("index {} went away while scoring", req.indexes[base].index))?;
            let first = locked(&handle);
            let mut keyed: Vec<(u64, &String)> = first.id_to_key.iter().map(|(id, k)| (*k, id)).collect();
            keyed.sort_unstable();
            let candidates: Vec<String> = keyed
                .into_iter()
                .map(|(_, id)| id)
                .filter(|id| !excluded.contains(*id))
                .filter(|id| only.as_ref().map_or(true, |o| o.contains(*id)))
                .cloned()
                .collect();
            let gated_out = first.id_to_key.len().saturating_sub(candidates.len());
            (candidates, gated_out)
        };
        const BATCH: usize = 4096;
        let mut scored: Vec<ScoredImage> = Vec::with_capacity(candidates.len());
        let mut missing = 0usize;
        let mut logits = vec![0f32; heads_n];
        for batch in candidates.chunks(BATCH) {
            // Copy this batch's vectors out, each index under its own lock
            // and one at a time: one block per index, a row per image, None
            // where the image has no vector.
            let mut blocks: Vec<(usize, Vec<f32>, Vec<bool>)> = Vec::with_capacity(req.indexes.len());
            {
                for ix in &req.indexes {
                    let handle = self
                        .index_handle(&ix.index)?
                        .ok_or_else(|| anyhow!("index {} went away while scoring", ix.index))?;
                    let vi = locked(&handle);
                    let dim = vi.dim;
                    let mut data = vec![0f32; batch.len() * dim];
                    let mut have = vec![false; batch.len()];
                    for (row, id) in batch.iter().enumerate() {
                        let Some(key) = vi.id_to_key.get(id).copied() else { continue };
                        let slot = &mut data[row * dim..(row + 1) * dim];
                        if vi.get(key, slot).map_err(|e| anyhow!("read the vector of {id} from index {}: {e}", ix.index))? {
                            have[row] = true;
                        }
                    }
                    blocks.push((dim, data, have));
                }
            }
            'image: for (row, id) in batch.iter().enumerate() {
                logits.copy_from_slice(&req.bias);
                for (ix, (dim, data, have)) in req.indexes.iter().zip(&blocks) {
                    if !have[row] {
                        if ix.optional {
                            continue;
                        }
                        missing += 1;
                        continue 'image;
                    }
                    let x = &data[row * dim..(row + 1) * dim];
                    for (h, w) in ix.heads.iter().enumerate() {
                        logits[h] += dot_f32(w, x);
                    }
                    if let Some(pb) = &ix.present_bias {
                        for (l, b) in logits.iter_mut().zip(pb) {
                            *l += b;
                        }
                    }
                }
                let mut mean = 0f64;
                let mut probs = [0f64; 64];
                let probs = &mut probs[..heads_n];
                for (p, l) in probs.iter_mut().zip(&logits) {
                    *p = 1.0 / (1.0 + (-(*l as f64)).exp());
                    mean += *p;
                }
                mean /= heads_n as f64;
                let var = probs.iter().map(|p| (p - mean) * (p - mean)).sum::<f64>() / heads_n as f64;
                scored.push(ScoredImage { id: id.clone(), mean, std: var.sqrt(), percentile: 0.0 });
            }
        }
        // Percentile: rank of the mean among everything scored.
        let mut order: Vec<usize> = (0..scored.len()).collect();
        order.sort_by(|a, b| scored[*a].mean.total_cmp(&scored[*b].mean));
        let last = scored.len().saturating_sub(1).max(1) as f64;
        for (rank, i) in order.iter().enumerate() {
            scored[*i].percentile = if scored.len() <= 1 { scored[*i].mean } else { rank as f64 / last };
        }
        // The slices: top by mean; then nearest 0.5 (ties to the wider
        // spread); then a uniform random draw from what is left. No image
        // is in two slices.
        let mut taken = vec![false; scored.len()];
        let mut top = Vec::with_capacity(req.top);
        for i in order.iter().rev().take(req.top) {
            taken[*i] = true;
            top.push(scored[*i].clone());
        }
        let mut near: Vec<usize> = (0..scored.len()).filter(|i| !taken[*i]).collect();
        near.sort_by(|a, b| {
            let (sa, sb) = (&scored[*a], &scored[*b]);
            (sa.mean - 0.5).abs().total_cmp(&(sb.mean - 0.5).abs()).then(sb.std.total_cmp(&sa.std))
        });
        let mut gray_zone = Vec::with_capacity(req.gray_zone);
        for i in near.into_iter().take(req.gray_zone) {
            taken[i] = true;
            gray_zone.push(scored[i].clone());
        }
        let rest: Vec<usize> = (0..scored.len()).filter(|i| !taken[*i]).collect();
        let random: Vec<ScoredImage> = {
            use rand::seq::SliceRandom;
            rest.choose_multiple(&mut rand::thread_rng(), req.random)
                .map(|i| scored[*i].clone())
                .collect()
        };
        let all = req.include_all_scores.then(|| scored.clone());
        Ok(ScoreResult {
            scored: scored.len(),
            excluded: gated_out,
            missing_vectors: missing,
            milliseconds: started.elapsed().as_millis() as u64,
            top,
            gray_zone,
            random,
            all,
        })
    }

    /// The images whose embedding record for `index_name` (the model) was
    /// produced at or after `since`, an RFC3339 instant with a zone. The
    /// changes feed for a client holding a copy of the index: these are the
    /// rows to fetch again. Compared as instants, so a cursor taken across
    /// a change of UTC offset still reads right.
    pub fn embedded_since(&self, index_name: &str, since: &str) -> Result<HashSet<String>> {
        validate_index_name(index_name)?;
        chrono::DateTime::parse_from_rfc3339(since)
            .map_err(|e| anyhow!("since must be RFC3339 with a zone, e.g. 2026-11-04T08:00:00-08:00: {e}"))?;
        let q = format!(
            "SELECT DISTINCT ?s WHERE {{
               ?s a pan:Image ; pan:vectorData ?e .
               ?e pan:enrichmentModel \"{}\" ; pan:producedDate ?d .
               FILTER(xsd:dateTime(?d) >= xsd:dateTime(\"{}\"))
             }}",
            index_name.replace('"', ""),
            since.replace('"', "")
        );
        let mut out = HashSet::new();
        if let QueryResults::Solutions(sols) = self.query(&q)? {
            for sol in sols {
                let sol = sol?;
                if let Some(t) = sol.get("s") {
                    out.insert(bare_id(&term_str(t)));
                }
            }
        }
        Ok(out)
    }

    /// Move `pan:updatedDate` on a node to now: the one place the date is
    /// written after ingest. Registered in `pending_touch` from the instant
    /// it is chosen until it is committed, for `updated_since`.
    fn touch(&self, subject: &NamedNode) -> Result<()> {
        let at = chrono::Local::now().fixed_offset();
        let seq = self
            .touch_seq
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        crate::locked(&self.pending_touch).insert(seq, at);
        let r = (|| -> Result<()> {
            let old: Vec<Quad> = self
                .store
                .quads_for_pattern(
                    Some(subject.into()),
                    Some(pan_iri("updatedDate").as_ref()),
                    None,
                    Some(self.addr.graph().as_ref()),
                )
                .collect::<std::result::Result<_, _>>()
                .context("read updatedDate")?;
            let mut t = self
                .store
                .start_transaction()
                .context("start transaction")?;
            for q in &old {
                t.remove(q.as_ref());
            }
            let stamp = at.to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
            t.insert(self.quad(subject, "updatedDate", &stamp).as_ref());
            t.commit().context("commit updatedDate")?;
            // Before the touch leaves `pending_touch`, so a snapshot taken
            // meanwhile is never later than a date the feed lacks.
            if let Some(w) = locked(&self.work).as_mut() {
                w.set_updated(subject.as_str(), &stamp);
            }
            Ok(())
        })();
        crate::locked(&self.pending_touch).remove(&seq);
        r
    }

    /// The images whose file was written at or after `since` (RFC3339 with
    /// a zone), oldest first, each with its current rating and flags; every
    /// image carrying `pan:updatedDate` when `since` is None. Returns the
    /// snapshot instant to send back as the next `since` first: taken before
    /// the read, and never later than a touch still in flight, so nothing
    /// written during this call can fall between two polls.
    pub fn updated_since(&self, since: Option<&str>) -> Result<(String, Vec<ChangedImage>)> {
        if let Some(c) = since {
            chrono::DateTime::parse_from_rfc3339(c).map_err(|e| {
                anyhow!("since must be RFC3339 with a zone, e.g. 2026-11-06T08:00:00-08:00: {e}")
            })?;
        }
        let mut snapshot = chrono::Local::now().fixed_offset();
        if let Some(oldest) = crate::locked(&self.pending_touch).values().next() {
            if *oldest < snapshot {
                snapshot = *oldest;
            }
        }
        let snapshot = snapshot.to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        if let Some(c) = since {
            // From the work list: only the images changed since are read,
            // not every date in the store.
            let floor = chrono::DateTime::parse_from_rfc3339(c).expect("checked above");
            let rows = self.with_work(|w| w.updated_since(floor))?;
            let mut out = Vec::with_capacity(rows.len());
            for (iri, updated_date) in rows {
                let subject = NamedNode::new(iri.as_str()).map_err(|e| anyhow!("image IRI {iri}: {e}"))?;
                let lit = |local: &str| -> Option<String> {
                    self.store
                        .quads_for_pattern(
                            Some((&subject).into()),
                            Some(pan_iri(local).as_ref()),
                            None,
                            Some(self.addr.graph().as_ref()),
                        )
                        .next()
                        .and_then(|q| q.ok())
                        .map(|q| term_str(&q.object))
                };
                out.push(ChangedImage {
                    rating: lit("rating").and_then(|v| v.parse().ok()).unwrap_or(0),
                    is_picked: lit("isPicked").as_deref() == Some("true"),
                    is_rejected: lit("isRejected").as_deref() == Some("true"),
                    iri,
                    updated_date,
                });
            }
            return Ok((snapshot, out));
        }
        let q = format!(
            "SELECT ?s ?u ?r ?p ?j WHERE {{
               ?s a pan:Image ; pan:updatedDate ?u .
               OPTIONAL {{ ?s pan:rating ?r }}
               OPTIONAL {{ ?s pan:isPicked ?p }}
               OPTIONAL {{ ?s pan:isRejected ?j }}
             }} ORDER BY xsd:dateTime(?u) ?s"
        );
        let mut out = Vec::new();
        if let QueryResults::Solutions(sols) = self.query(&q)? {
            for sol in sols {
                let sol = sol?;
                let (Some(s), Some(u)) = (sol.get("s"), sol.get("u")) else {
                    continue;
                };
                let lit = |name: &str| sol.get(name).map(term_str);
                out.push(ChangedImage {
                    iri: term_str(s),
                    updated_date: term_str(u),
                    rating: lit("r").and_then(|v| v.parse().ok()).unwrap_or(0),
                    is_picked: lit("p").as_deref() == Some("true"),
                    is_rejected: lit("j").as_deref() == Some("true"),
                });
            }
        }
        Ok((snapshot, out))
    }

    /// The handle of the named index, opened from disk on first use. None
    /// when no index of that name exists on disk or in memory. The map lock
    /// is held while the files are read, so two callers cannot both open the
    /// same index, and is released before the handle is returned: the caller
    /// locks the handle itself.
    fn index_handle(&self, index_name: &str) -> Result<Option<IndexHandle>> {
        let mut indexes = locked(&self.indexes);
        let dir = self.layout.hnsw_root.join(index_name);
        // An index not yet saved lives only in its journal; it is there to
        // search all the same.
        if !indexes.contains_key(index_name)
            && (dir.join("index.usearch").exists() || dir.join("added.journal").exists())
        {
            indexes.insert(
                index_name.to_string(),
                Arc::new(Mutex::new(VectorIndex::create(
                    &self.layout.hnsw_root,
                    index_name,
                    0,
                )?)),
            );
        }
        Ok(indexes.get(index_name).cloned())
    }

    /// The handle of the named index, opened from disk when its files are
    /// there and made empty with `dim` dimensions when they are not.
    fn index_handle_or_create(&self, index_name: &str, dim: usize) -> Result<IndexHandle> {
        let mut indexes = locked(&self.indexes);
        if let Some(handle) = indexes.get(index_name) {
            return Ok(Arc::clone(handle));
        }
        let handle = Arc::new(Mutex::new(VectorIndex::create(
            &self.layout.hnsw_root,
            index_name,
            dim,
        )?));
        indexes.insert(index_name.to_string(), Arc::clone(&handle));
        Ok(handle)
    }

    // ── SPARQL ────────────────────────────────────────────────────────────────

    /// Run a SPARQL query with the store's prefixes pre-declared (pan, git-lex,
    /// copia, pan.yml extras, rdf/rdfs/owl/xsd).
    pub fn query(&self, sparql: &str) -> Result<QueryResults<'_>> {
        let prologue = self.prefix_prologue();
        self.run_query(&format!("{prologue}{sparql}"))
            .map_err(|e| anyhow!("SPARQL error: {e}"))
    }

    /// `query`, for a caller who may stop waiting: when `stop` is cancelled
    /// the evaluation ends at its next step with an error instead of running
    /// on. pand cancels it when the HTTP caller goes away: a query
    /// nobody is waiting for is dropped. Otherwise a query abandoned at a
    /// client timeout would be evaluated to the end, however long that took,
    /// and could hold a restart open.
    pub fn query_until(
        &self,
        sparql: &str,
        stop: oxigraph::sparql::CancellationToken,
    ) -> Result<QueryResults<'_>> {
        let prologue = self.prefix_prologue();
        self.run_query_with(&format!("{prologue}{sparql}"), Some(stop))
            .map_err(|e| anyhow!("SPARQL error: {e}"))
    }

    /// A question from outside pand: the HTTP query routes and, through
    /// them, the `pan query` command. It is the one place a query is changed
    /// before it runs. The shared crate calamus
    /// rewrites it from the ontology, so `?s subtexture:title ?t` finds what
    /// Pan stores as pan:title and `?m a pan:Media` finds every Image and
    /// Video; oxigraph does not reason, and without this such a question
    /// would be answered with nothing and no error.
    ///
    /// pand's own working queries do NOT come through here. They use `query`,
    /// are written in stored spellings, and must not change or slow down
    /// when the ontology gains a name.
    ///
    /// Short addresses are written out first: `<pan/Image/x>` becomes this
    /// store's full address for it, and `<user/pan/Image/x>` and
    /// `<squad/user/pan/Image/x>` another store's, the same reading
    /// `pan info` gives them (see [`Pan::expand_short_addresses`]). Not
    /// done here: a saved query's parameters; Pan declares none yet.
    ///
    /// Besides the answer, the names the caller wrote as values inside an
    /// expression (`FILTER(?p = subtexture:title)`) that the ontology has
    /// other spellings for. Those are compared as written and will most
    /// likely match nothing.
    pub fn ask(
        &self,
        sparql: &str,
        stop: Option<oxigraph::sparql::CancellationToken>,
    ) -> Result<(QueryResults<'_>, Vec<String>)> {
        let full = format!("{}{}", self.asking_prologue(), self.expand_short_addresses(sparql));
        let mut query = spargebra::SparqlParser::new()
            .parse_query(&full)
            .map_err(|e| anyhow!("SPARQL error: {e}"))?;
        let report = calamus::rewrite(&mut query, shared_names(), &rewrite_options())
            .map_err(|e| anyhow!("SPARQL error: invalid for this store: {e}"))?;
        if report.changed() {
            tracing::debug!(swapped = report.swapped, fanned_out = report.fanned_out, "query rewritten from the ontology");
        }
        let left: Vec<String> = report.left_as_written.iter().map(|n| n.as_str().to_string()).collect();
        if !left.is_empty() {
            tracing::info!(names = ?left, "a query compares against a shared name inside an expression; left as written");
        }
        let mut evaluator = SparqlEvaluator::new();
        if let Some(stop) = stop {
            evaluator = evaluator.with_cancellation_token(stop);
        }
        let mut prepared = evaluator.for_query(query);
        // A question from outside sees the store's graph and the unnamed
        // graph, where the graph's own description is. pand's working
        // queries (`query`) see the store's graph alone. Measured on a copy
        // of a store of tens of millions of statements, the second graph in view
        // costs nothing on a simple count and roughly a tenth to a fifth
        // on the heaviest questions tried.
        prepared
            .dataset_mut()
            .set_default_graph(vec![self.addr.graph(), oxigraph::model::GraphName::DefaultGraph]);
        let results = prepared
            .on_store(&self.store)
            .execute()
            .map_err(|e| anyhow!("SPARQL error: {e}"))?;
        Ok((results, left))
    }

    /// Evaluate a query whose plain patterns read Pan's named graph. Every
    /// fact pand writes is in that one graph, so a
    /// query with no GRAPH clause must see it; `GRAPH <pan/NamedGraph/pan>`
    /// works as well, for a caller that names it.
    fn run_query(&self, full: &str) -> Result<QueryResults<'_>> {
        self.run_query_with(full, None)
    }

    fn run_query_with(
        &self,
        full: &str,
        stop: Option<oxigraph::sparql::CancellationToken>,
    ) -> Result<QueryResults<'_>> {
        let mut evaluator = SparqlEvaluator::new();
        if let Some(stop) = stop {
            evaluator = evaluator.with_cancellation_token(stop);
        }
        let mut prepared = evaluator
            .parse_query(full)
            .map_err(|e| anyhow!("{e}"))?;
        prepared
            .dataset_mut()
            .set_default_graph(vec![self.addr.graph()]);
        prepared
            .on_store(&self.store)
            .execute()
            .map_err(|e| anyhow!("{e}"))
    }

    /// The prefixes a question from outside may use without declaring them:
    /// pand's own, and `subtexture:` for the shared names.
    /// Every `<…>` in a query that is a short address, written out as the
    /// full address it names. A short address has no scheme, so as written
    /// it is a relative IRI, which does not parse without a BASE. Text in
    /// strings and comments is left alone, so is anything inside brackets
    /// that is not a short address (`?a < ?b` has spaces), and so is the
    /// whole query when it declares its own BASE.
    fn expand_short_addresses(&self, sparql: &str) -> String {
        if has_base(sparql) {
            return sparql.to_string();
        }
        let chars: Vec<char> = sparql.chars().collect();
        let mut out = String::with_capacity(sparql.len());
        let mut i = 0;
        while i < chars.len() {
            let c = chars[i];
            if c == '#' {
                while i < chars.len() && chars[i] != '\n' {
                    out.push(chars[i]);
                    i += 1;
                }
                continue;
            }
            if c == '"' || c == '\'' {
                let long = i + 2 < chars.len() && chars[i + 1] == c && chars[i + 2] == c;
                let open = if long { 3 } else { 1 };
                for _ in 0..open {
                    out.push(c);
                }
                i += open;
                while i < chars.len() {
                    if chars[i] == '\\' && i + 1 < chars.len() {
                        out.push(chars[i]);
                        out.push(chars[i + 1]);
                        i += 2;
                        continue;
                    }
                    let closes = if long {
                        i + 2 < chars.len() && chars[i] == c && chars[i + 1] == c && chars[i + 2] == c
                    } else {
                        chars[i] == c
                    };
                    if closes {
                        for _ in 0..open {
                            out.push(c);
                        }
                        i += open;
                        break;
                    }
                    out.push(chars[i]);
                    i += 1;
                }
                continue;
            }
            if c == '<' {
                if let Some(len) = chars[i + 1..].iter().position(|&x| x == '>') {
                    let inner: String = chars[i + 1..i + 1 + len].iter().collect();
                    if !inner.contains(':') && !inner.contains('<') {
                        if let Some(iri) = self.addr.iri_from_bracket(&format!("<{inner}>")) {
                            out.push('<');
                            out.push_str(&iri);
                            out.push('>');
                            i += len + 2;
                            continue;
                        }
                    }
                }
            }
            out.push(c);
            i += 1;
        }
        out
    }

    fn asking_prologue(&self) -> String {
        format!("{}PREFIX subtexture: <{SHARED_NAMES_NS}>\n", self.prefix_prologue())
    }

    fn prefix_prologue(&self) -> String {
        let mut p = String::from(
            "PREFIX rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#>\n\
             PREFIX rdfs: <http://www.w3.org/2000/01/rdf-schema#>\n\
             PREFIX owl: <http://www.w3.org/2002/07/owl#>\n\
             PREFIX xsd: <http://www.w3.org/2001/XMLSchema#>\n",
        );
        p.push_str(&format!("PREFIX git-lex: <{GIT_LEX_NS}>\n"));
        for (short, ns) in &self.cfg.prefixes {
            p.push_str(&format!("PREFIX {short}: <{ns}>\n"));
        }
        p
    }

    // ── producer statements added after arrival ───────────────────────────────

    /// Add a producer's statements to a stored image: the RDF/XML it would
    /// have written into the file before delivery, arriving later. One or
    /// more `<rdf:Description>` elements, read with the same rules as an
    /// arriving file (`rdf:about=""` is this image; named subjects stay
    /// themselves; pan:relatedToId, pan:mediaCreatedDate and
    /// pan:renderRequestDate are the only pan: fields a producer may write;
    /// a bracket reference becomes an
    /// edge). The elements are appended to the file's XMP as written, beside
    /// whatever Descriptions are already there — Pan edits no producer's
    /// block, it adds the new one — and the statements land in the graph.
    /// Graph first, then the file; a file that cannot be rewritten puts the
    /// graph back, so the two never disagree. Used to give stored images
    /// facts their producer did not send at delivery: they go into the image
    /// and into the graph.
    pub fn add_xmp(&self, id: &str, fragment: &str) -> Result<AddedXmp> {
        let r = self.add_xmp_inner(id, fragment);
        self.refresh_needs(id);
        r
    }

    fn add_xmp_inner(&self, id: &str, fragment: &str) -> Result<AddedXmp> {
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        let facts = self.facts_of(&self.store, &subject)?;
        let Some(media_path) = facts
            .iter()
            .find(|(p, _)| p == &format!("{PAN_NS}mediaPath"))
            .and_then(|(_, v)| v.first())
        else {
            return Err(anyhow!("id not found: {subject}"));
        };
        let abs = self.layout.abs(media_path);
        let bytes = fs::read(&abs).with_context(|| format!("read media {}", abs.display()))?;
        if !xmp::is_png(&bytes) {
            return Err(anyhow!(
                "XMP cannot be added to {id}: the stored media is not a PNG and carries no XMP"
            ));
        }
        let (quads, descriptions) = xmp::load_fragment_statements(fragment, subject.as_str(), &self.addr)?;

        // The producer's dates — pan:mediaCreatedDate and
        // pan:renderRequestDate: at most one each on the image, counting what
        // the graph already says, and a date the graph can order — the same
        // rule an arriving file meets.
        for local in PRODUCER_DATES {
            let pred = format!("{PAN_NS}{local}");
            let mut dates: Vec<String> = facts
                .iter()
                .filter(|(p, _)| p == &pred)
                .flat_map(|(_, v)| v.iter().cloned())
                .collect();
            for q in quads
                .iter()
                .filter(|q| q.predicate.as_str() == pred && q.subject == subject.clone().into())
            {
                let v = term_str(&q.object);
                chrono::DateTime::parse_from_rfc3339(&v).map_err(|e| {
                    anyhow!(
                        "XMP to add: pan:{local} {v:?} is not an RFC3339 date with a zone ({e}). Nothing was added."
                    )
                })?;
                dates.push(v);
            }
            dates.sort();
            dates.dedup();
            if dates.len() > 1 {
                return Err(anyhow!(
                    "XMP to add would leave {id} with {} pan:{local} values ({}); at most one is declared. Nothing was added.",
                    dates.len(),
                    dates.join(", ")
                ));
            }
        }

        // A set named by pan:relatedToId that does not exist yet is made,
        // as on arrival, and unmade if the statements do not land. A set of
        // the wrong kind for this media is refused, as at every door.
        let subject_class = facts
            .iter()
            .find(|(p, _)| p == rdf_type().as_str())
            .and_then(|(_, v)| v.iter().find_map(|c| c.strip_prefix(PAN_NS)))
            .unwrap_or("Image")
            .to_string();
        let (made_sets, made_video_sets) = self.make_named_sets(
            &quads,
            &subject_class,
            "the XMP",
            "Nothing was added.",
        )?;

        // Graph: only what is new is inserted, so an undo removes exactly that.
        let fresh: Vec<Quad> = quads
            .iter()
            .filter(|q| {
                !self
                    .store
                    .contains(q.as_ref())
                    .unwrap_or(false)
            })
            .cloned()
            .collect();
        let undo = |why: anyhow::Error| -> anyhow::Error {
            if let Ok(mut t) = self.store.start_transaction() {
                for q in &fresh {
                    t.remove(q.as_ref());
                }
                let _ = t.commit();
            }
            for made in &made_sets {
                let _ = self.imageset_unmake(made);
            }
            for made in &made_video_sets {
                let _ = self.mediaset_unmake(&imageset::VIDEOSET, made);
            }
            why
        };
        {
            let mut t = self
                .store
                .start_transaction()
                .context("start transaction")?;
            for q in &fresh {
                t.insert(q.as_ref());
            }
            t.commit().context("commit added XMP")?;
        }

        // File: the new Descriptions go in beside the ones already there,
        // then Pan's block is re-authored from the graph as on any write.
        let land = || -> Result<()> {
            let _held = self.media_lock(&abs);
            let existing = xmp::read_xmp_packet_from_bytes(&bytes)
                .with_context(|| format!("read the XMP already in {}", abs.display()))?;
            let mut kept: Vec<String> = match &existing {
                Some(prev) => xmp::split_descriptions(prev)
                    .into_iter()
                    .filter(|(pan_authored, _)| !pan_authored)
                    .map(|(_, e)| e)
                    .collect(),
                None => Vec::new(),
            };
            kept.extend(descriptions.iter().cloned());
            let carried = format!(
                "<rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">{}</rdf:RDF>",
                kept.join("\n")
            );
            let pan_desc = xmp::build_pan_description(&self.image_packet_from(&self.store, &subject)?, &self.addr);
            let packet = xmp::compose_packet(Some(&carried), &pan_desc);
            let written = xmp::write_packet_into_png_bytes(&bytes, &packet)?;
            write_atomic(&abs, &written).with_context(|| format!("write media {}", abs.display()))?;
            Ok(())
        };
        if let Err(e) = land() {
            return Err(undo(e).context("nothing was added: the file could not be rewritten"));
        }
        if let Some(w) = locked(&self.work).as_mut() {
            w.apply_insert(&fresh);
        }
        self.changed();
        Ok(AddedXmp {
            id: id.to_string(),
            iri: subject.into_string(),
            statements: quads.len(),
            inserted: fresh.len(),
            descriptions: descriptions.len(),
            imagesets_made: made_sets,
            videosets_made: made_video_sets,
        })
    }

    // ── XMP (graph → the image's own packet) ──────────────────────────────────

    /// Rewrite the image's XMP from the CURRENT graph: Pan's block is
    /// re-authored, every other Description already in the file is kept
    /// verbatim, no other chunk is touched.
    /// The lock for one media file's rewrite (see `media_locks`).
    fn media_lock(&self, path: &Path) -> MutexGuard<'_, ()> {
        use std::hash::{Hash, Hasher};
        let mut h = std::collections::hash_map::DefaultHasher::new();
        path.hash(&mut h);
        locked(&self.media_locks[(h.finish() as usize) % MEDIA_LOCKS])
    }

    /// Rewrite the image's XMP after a change the graph has already taken.
    /// The graph is the record; a file that could not be rewritten is logged
    /// and caught up by the next rewrite, and the change stands.
    fn restamp_committed(&self, id: &str) {
        if let Err(e) = self.restamp(id) {
            tracing::warn!(id, error = %format!("{e:#}"), "the graph took the change but the image's XMP was not rewritten");
        }
    }

    pub fn restamp(&self, id: &str) -> Result<()> {
        let Some(subject) = self.subject_for(id)? else {
            return Err(anyhow!("id not found: {id}"));
        };
        self.restamp_subject(&subject, None)
    }

    /// Rewrite one image's XMP from the graph. The producer's own
    /// Descriptions are kept as they are in the file; `rename`, when given,
    /// is a namespace IRI to replace throughout that kept text, so a
    /// namespace renamed in the graph is renamed in the file too.
    fn restamp_subject(&self, subject: &NamedNode, rename: Option<(&str, &str)>) -> Result<()> {
        // Every rewrite of the file moves pan:updatedDate, graph first so the
        // packet below carries it. A rewrite that then fails leaves the date
        // moved: a reader sees one unchanged row, which is harmless.
        self.touch(subject)?;
        let facts = self.facts_of(&self.store, subject)?;
        let Some(media_path) = facts
            .iter()
            .find(|(p, _)| p == &format!("{PAN_NS}mediaPath"))
            .and_then(|(_, v)| v.first())
        else {
            return Err(anyhow!("id not found: {subject}"));
        };
        let abs = self.layout.abs(media_path);
        // The graph is read again under the lock, so the last writer carries
        // every fact committed before it.
        let _held = self.media_lock(&abs);
        // The first bytes say which kind of file this is. A video is never
        // read whole here: its XMP is the last box, found by a few seeks.
        let head = {
            let mut f = fs::File::open(&abs).with_context(|| format!("open media {}", abs.display()))?;
            let mut h = [0u8; 12];
            let n = std::io::Read::read(&mut f, &mut h)?;
            h[..n].to_vec()
        };
        if video::sniff(&head).is_some() {
            let mut f = fs::File::open(&abs)?;
            let (mut existing, _) = video::xmp_in(&mut f)
                .with_context(|| format!("read the XMP box in {}", abs.display()))?;
            if let (Some(text), Some((from, to))) = (existing.as_mut(), rename) {
                *text = text.replace(from, to);
            }
            let pan_desc =
                xmp::build_pan_description(&self.image_packet_from(&self.store, subject)?, &self.addr);
            let packet = xmp::compose_packet(existing.as_deref(), &pan_desc);
            return video::write_xmp_in_place(&abs, &packet)
                .with_context(|| format!("write media {}", abs.display()));
        }
        let bytes = fs::read(&abs).with_context(|| format!("read media {}", abs.display()))?;
        if !xmp::is_png(&bytes) {
            return Ok(()); // other media carries no XMP
        }
        // An unreadable packet stops the rewrite: carrying on as if the file
        // held none would write over the producer's own Descriptions.
        let mut existing = xmp::read_xmp_packet_from_bytes(&bytes)
            .with_context(|| format!("read the XMP already in {}", abs.display()))?;
        if let (Some(text), Some((from, to))) = (existing.as_mut(), rename) {
            *text = text.replace(from, to);
        }
        let pan_desc = xmp::build_pan_description(&self.image_packet_from(&self.store, subject)?, &self.addr);
        let packet = xmp::compose_packet(existing.as_deref(), &pan_desc);
        let written = xmp::write_packet_into_png_bytes(&bytes, &packet)?;
        write_atomic(&abs, &written).with_context(|| format!("write media {}", abs.display()))?;
        Ok(())
    }

    /// Bring the dates this store already holds to the type pan.ttl
    /// declares: every `TYPED_DATES` value stored as text becomes the same
    /// text typed `xsd:dateTime`. The graph only; the
    /// files are not touched, since XMP carries a date as text either way
    /// and the reader types it on the way in. A value that is not an
    /// RFC3339 date with a zone is left alone and reported. Running it again
    /// changes nothing.
    pub fn retype_dates(&self) -> Result<Vec<RetypedDates>> {
        let g = self.addr.graph();
        let xsd_date_time = format!("{XSD_NS}dateTime");
        let mut out = Vec::new();
        for local in TYPED_DATES {
            let pred = pan_iri(local);
            let mut report = RetypedDates {
                property: local.to_string(),
                ..Default::default()
            };
            // Read and write in turns of 5,000: a store holds millions of
            // producedDate values, too many to gather first. The scan reads
            // the graph as it was when it began, so what is written behind
            // it is not seen twice.
            let mut text: Vec<Quad> = Vec::new();
            let commit = |batch: &mut Vec<Quad>| -> Result<usize> {
                let mut t = self
                    .store
                    .start_transaction()
                    .context("start transaction")?;
                for q in batch.iter() {
                    let Term::Literal(lit) = &q.object else {
                        continue;
                    };
                    t.remove(q.as_ref());
                    t.insert(
                        Quad::new(
                            q.subject.clone(),
                            q.predicate.clone(),
                            date_literal(lit.value()),
                            q.graph_name.clone(),
                        )
                        .as_ref(),
                    );
                }
                t.commit().context("commit retyped dates")?;
                let n = batch.len();
                batch.clear();
                Ok(n)
            };
            for q in self
                .store
                .quads_for_pattern(None, Some(pred.as_ref()), None, Some(g.as_ref()))
            {
                let q = q.context("scan graph")?;
                let Term::Literal(lit) = &q.object else {
                    continue;
                };
                if lit.datatype().as_str() == xsd_date_time {
                    report.already_typed += 1;
                } else if chrono::DateTime::parse_from_rfc3339(lit.value()).is_ok() {
                    text.push(q);
                    if text.len() >= 5000 {
                        report.retyped += commit(&mut text)?;
                    }
                } else if report.unreadable.len() < 50 {
                    report
                        .unreadable
                        .push(format!("{} {:?}", q.subject, lit.value()));
                    report.unreadable_count += 1;
                } else {
                    report.unreadable_count += 1;
                }
            }
            report.retyped += commit(&mut text)?;
            if report.retyped > 0 {
                self.changed();
            }
            report.unreadable.sort();
            out.push(report);
        }
        Ok(out)
    }

    /// Move every fact in this store from one namespace to another: a
    /// predicate or IRI object under `from` becomes the same name under `to`,
    /// in the graph and in each image's XMP. Used when a producer's facts
    /// arrived under an older spelling of its namespace and are to be set to
    /// the current one. One image at a time, graph
    /// then file; a file that cannot be rewritten has its facts put back and
    /// the call stops there, so no image ever disagrees with its own file.
    pub fn rename_namespace(&self, from: &str, to: &str) -> Result<RenameReport> {
        if from.is_empty() || to.is_empty() {
            return Err(anyhow!("both namespaces must be given"));
        }
        if from == to {
            return Err(anyhow!("the two namespaces are the same: {from}"));
        }
        let g = self.addr.graph();
        let mut by_subject: HashMap<NamedOrBlankNode, Vec<Quad>> = HashMap::new();
        for q in self
            .store
            .quads_for_pattern(None, None, None, Some(g.as_ref()))
        {
            let q = q.context("scan graph")?;
            let hit_p = q.predicate.as_str().starts_with(from);
            let hit_o = matches!(&q.object, Term::NamedNode(n) if n.as_str().starts_with(from));
            if hit_p || hit_o {
                by_subject.entry(q.subject.clone()).or_default().push(q);
            }
        }
        let moved = |iri: &NamedNode| -> Result<NamedNode> {
            match iri.as_str().strip_prefix(from) {
                Some(rest) => NamedNode::new(format!("{to}{rest}"))
                    .map_err(|e| anyhow!("{to}{rest} is not an IRI: {e}")),
                None => Ok(iri.clone()),
            }
        };
        let image_type = NamedNode::new(format!("{PAN_NS}Image")).expect("pan:Image");
        let mut report = RenameReport::default();
        let mut subjects: Vec<_> = by_subject.into_iter().collect();
        subjects.sort_by_key(|a| a.0.to_string());
        for (subject, old) in subjects {
            let mut new = Vec::with_capacity(old.len());
            for q in &old {
                let object = match &q.object {
                    Term::NamedNode(n) => Term::NamedNode(moved(n)?),
                    other => other.clone(),
                };
                new.push(Quad::new(
                    q.subject.clone(),
                    moved(&q.predicate)?,
                    object,
                    q.graph_name.clone(),
                ));
            }
            let mut t = self
                .store
                .start_transaction()
                .context("start transaction")?;
            for q in &old {
                t.remove(q.as_ref());
            }
            for q in &new {
                t.insert(q.as_ref());
            }
            t.commit().context("commit rename")?;
            report.quads += old.len();
            let NamedOrBlankNode::NamedNode(node) = &subject else {
                continue;
            };
            let is_image = self
                .store
                .quads_for_pattern(
                    Some(node.into()),
                    Some(NamedNode::new(RDF_TYPE).expect("rdf:type").as_ref()),
                    Some((&image_type).into()),
                    Some(g.as_ref()),
                )
                .next()
                .is_some();
            if !is_image {
                continue;
            }
            if let Err(e) = self.restamp_subject(node, Some((from, to))) {
                let mut t = self
                    .store
                    .start_transaction()
                    .context("start transaction")?;
                for q in &new {
                    t.remove(q.as_ref());
                }
                for q in &old {
                    t.insert(q.as_ref());
                }
                t.commit().context("restore after failed rewrite")?;
                return Err(e.context(format!(
                    "{node}: the file could not be rewritten; its facts were put back and the rename stopped there                      ({} images and {} facts before it were renamed and stand)",
                    report.images, report.quads - old.len()
                )));
            }
            report.images += 1;
        }
        self.changed();
        Ok(report)
    }

    /// Pan's own block for one object, read from `store` (the live store on
    /// restamp; a scratch store holding the about-to-be-committed quads at
    /// ingest).
    fn image_packet_from(&self, store: &Store, subject: &NamedNode) -> Result<xmp::ImagePacket> {
        let facts = self.facts_of(store, subject)?;
        let pan_field = |local: &str| -> Option<String> {
            facts
                .iter()
                .find(|(p, _)| p == &format!("{PAN_NS}{local}"))
                .and_then(|(_, v)| v.first().cloned())
        };
        let node_fields = |node_iri: &str| -> Result<HashMap<String, String>> {
            let node = NamedNode::new(node_iri).map_err(|e| anyhow!("node IRI: {e}"))?;
            let mut m = HashMap::new();
            for q in store.quads_for_pattern(
                Some((&node).into()),
                None,
                None,
                Some(self.addr.graph().as_ref()),
            ) {
                let q = q.context("read node")?;
                if let Some(l) = q.predicate.as_str().strip_prefix(PAN_NS) {
                    m.insert(l.to_string(), term_str(&q.object));
                }
            }
            Ok(m)
        };

        let mut enrichment: Vec<(String, Vec<enrich::EnrichmentRef>)> = Vec::new();
        for ref_local in [
            "regionData",
            "poseData",
            "captionData",
            "vectorData",
            depth::REF_LOCAL,
            face::REF_LOCAL,
        ] {
            let mut refs: Vec<enrich::EnrichmentRef> = Vec::new();
            for (pred, values) in &facts {
                if pred != &format!("{PAN_NS}{ref_local}") {
                    continue;
                }
                for node_iri in values {
                    let f = node_fields(node_iri)?;
                    if let Some(path) = f.get("path") {
                        refs.push(enrich::EnrichmentRef {
                            id: bare_id(node_iri),
                            model: f.get("enrichmentModel").cloned().unwrap_or_default(),
                            path: path.clone(),
                            count: f.get("count").and_then(|c| c.parse().ok()),
                            produced_date: f.get("producedDate").cloned().unwrap_or_default(),
                            model_reply_path: f.get("modelReplyPath").cloned(),
                            // The request is read back from the graph, not
                            // from the image's packet: it is not a fact about
                            // the picture.
                            request: None,
                            revision: None,
                            provider: None,
                            provider_version: None,
                        });
                    }
                }
            }
            refs.sort_by(|a, b| a.path.cmp(&b.path));
            if !refs.is_empty() {
                enrichment.push((ref_local.to_string(), refs));
            }
        }
        let thumbnail = match pan_field("thumbnail") {
            Some(t) => {
                let f = node_fields(&t)?;
                match (
                    f.get("path"),
                    f.get("width").and_then(|w| w.parse().ok()),
                    f.get("height").and_then(|h| h.parse().ok()),
                ) {
                    // producedDate rides into the file's thumbnail struct from the
                    // Thumbnail node, so file and graph say the same (pan issue #27).
                    (Some(p), Some(w), Some(h)) => Some(xmp::ThumbRef {
                        id: bare_id(&t),
                        path: p.clone(),
                        width: w,
                        height: h,
                        produced_date: f.get("producedDate").cloned().unwrap_or_default(),
                    }),
                    _ => None,
                }
            }
            None => None,
        };
        // Every flat property, built from the rosters rather than from a
        // list written out here. The rosters are the ontology's own view of
        // what Pan writes on a media object, so a property added to one
        // reaches the file with no second edit (pan issue #50).
        let mut fields: Vec<(String, xmp::FieldValue)> = Vec::new();
        fn put(fields: &mut Vec<(String, xmp::FieldValue)>, local: &str, value: String) {
            fields.push((local.to_string(), xmp::FieldValue::Scalar(value)))
        }
        for local in STRUCTURAL_FIELDS {
            // pan:createdDate is written on its own, first, by the packet.
            if local == "createdDate" {
                continue;
            }
            if let Some(v) = pan_field(local) {
                put(&mut fields, local, v);
            }
        }
        for local in PERCEPTION_FIELDS {
            if local == "sceneObjects" {
                continue; // an rdf:Bag, added below in roster order
            }
            if let Some(v) = pan_field(local) {
                put(&mut fields, local, v);
            }
        }
        if let Some(objects) = facts
            .iter()
            .find(|(p, _)| p == &format!("{PAN_NS}sceneObjects"))
            .map(|(_, v)| v.clone())
            .filter(|v| !v.is_empty())
        {
            fields.push(("sceneObjects".into(), xmp::FieldValue::Bag(objects)));
        }
        // The rest of what pan.ttl declares on an image: the curation
        // fields, and anything declared later. The two rosters above were
        // placed already and are skipped here.
        for f in settable_fields() {
            let local = f.local.as_str();
            if STRUCTURAL_FIELDS.contains(&local) || PERCEPTION_FIELDS.contains(&local) {
                continue;
            }
            if let Some(v) = pan_field(local) {
                put(&mut fields, local, v);
            }
        }
        // What pan.ttl declares on a video (duration, frameRate): pand's
        // own, never settable, so not in the roster above; present only when
        // the object is a video.
        for local in video_fields() {
            if let Some(v) = pan_field(&local) {
                put(&mut fields, &local, v);
            }
        }
        // The references Pan itself put on the image — imageset membership,
        // `<pan/ImageSet/id>`. A producer's
        // relatedToId (to a Thing of its own) stays in the producer's
        // own block, so only pan Things are written here. One flat element
        // per value, never a Bag: a reader turns a bracket literal on this
        // predicate into the edge, and a Bag member would not be on the
        // predicate.
        let media_ns = self.addr.media_ns();
        let mut related: Vec<String> = facts
            .iter()
            .filter(|(p, _)| p == &format!("{PAN_NS}relatedToId"))
            .flat_map(|(_, vals)| vals.iter())
            .filter(|iri| iri.starts_with(&media_ns))
            .map(|iri| self.addr.bracket(iri))
            .collect();
        related.sort();
        related.dedup();
        for r in related {
            put(&mut fields, "relatedToId", r);
        }

        Ok(xmp::ImagePacket {
            iri: subject.as_str().to_string(),
            created_date: pan_field("createdDate").unwrap_or_default(),
            fields,
            thumbnail,
            enrichment,
        })
    }

    /// Save every vector index that changed since its last save. The daemon
    /// calls this every [`crate::daemon::stages::FLUSH_INTERVAL`] and on
    /// stop; Drop calls it too. A save rewrites the index's whole file, so
    /// the write paths do not call it per vector. Until a save, a vector
    /// lives in memory and in its `.npy`: a kill in between loses it from the
    /// index only, and `rebuild_index` puts it back from the file.
    /// Write the index files that are due, and have the disk keep every
    /// journal. Called on a timer; an index with only a few new vectors is
    /// left to its journal. [`Pan::flush`] writes every changed index now.
    pub fn flush_due(&self) -> Result<()> {
        let handles: Vec<IndexHandle> = locked(&self.indexes).values().cloned().collect();
        let mut first_failure = None;
        for handle in handles {
            let mut vi = locked(&handle);
            vi.journal_sync();
            if vi.save_is_due() {
                match vi.save() {
                    Ok(()) => vi.dirty = false,
                    Err(e) => {
                        first_failure.get_or_insert(e);
                    }
                }
            }
        }
        first_failure.map_or(Ok(()), Err)
    }

    pub fn flush(&self) -> Result<()> {
        // The map lock is released before any file is written, and each
        // index is locked only for its own save, so a save of one index
        // holds up nothing on another.
        // One index that cannot be saved does not stop the others; the
        // first failure is what the caller hears about.
        let handles: Vec<IndexHandle> = locked(&self.indexes).values().cloned().collect();
        let mut first_failure = None;
        for handle in handles {
            let mut vi = locked(&handle);
            if vi.dirty {
                match vi.save() {
                    Ok(()) => vi.dirty = false,
                    Err(e) => {
                        first_failure.get_or_insert(e);
                    }
                }
            }
        }
        first_failure.map_or(Ok(()), Err)
    }

    fn quad(&self, subject: &NamedNode, local: &str, value: &str) -> Quad {
        Quad::new(
            subject.clone(),
            pan_iri(local),
            pan_literal(local, value),
            self.addr.graph(),
        )
    }
}

impl Drop for Pan {
    fn drop(&mut self) {
        let _ = self.flush();
    }
}

#[cfg(test)]
mod declare_store_tests {
    use super::*;

    /// pan issue #33: a store opened by the pre-ruling binary carries
    /// `git-lex:id` on its Store node; reopening must leave exactly one
    /// identity, spelled `pan:id`.
    #[test]
    fn reopening_a_store_rewrites_a_stale_identity_spelling() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let node = NamedNode::new(format!("{PAN_MEDIA_NS}Store/{}", pan.store_id)).unwrap();
        let stale = Quad::new(
            node.clone(),
            NamedNode::new(format!("{GIT_LEX_NS}id")).unwrap(),
            node.clone(),
            crate::config::pan_graph(),
        );
        pan.store.insert(stale.as_ref()).unwrap();

        pan.declare_store().unwrap();

        let ids: Vec<String> = pan
            .store
            .quads_for_pattern(
                Some((&node).into()),
                None,
                None,
                Some(crate::config::pan_graph().as_ref()),
            )
            .filter_map(|q| q.ok())
            .map(|q| q.predicate.as_str().to_string())
            .filter(|p| p.ends_with("/id"))
            .collect();
        assert_eq!(
            ids,
            vec![format!("{PAN_NS}id")],
            "exactly one identity predicate, spelled pan:id: {ids:?}"
        );
    }
}

#[cfg(test)]
mod named_graph_tests {
    use super::*;

    fn png() -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([10, 20, 30, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    /// Every fact pand writes sits in <pan/NamedGraph/pan>,
    /// and a query with no GRAPH clause still finds it. The
    /// unnamed graph holds the description of that graph and nothing else.
    #[test]
    fn every_fact_is_in_the_named_graph_and_plain_queries_still_see_it() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let put = pan.put(&png(), Some("image/png")).unwrap();

        let in_default = pan
            .store
            .quads_for_pattern(
                None,
                None,
                None,
                Some(oxigraph::model::GraphNameRef::DefaultGraph),
            )
            .map(|q| q.unwrap().to_string())
            .collect::<Vec<_>>();
        assert_eq!(
            in_default,
            vec![format!("<{g}> <{RDF_TYPE}> <{PAN_NS}NamedGraph>", g = crate::config::PAN_GRAPH_IRI)],
            "the unnamed graph holds the graph's description and nothing else"
        );
        let total = pan.store.len().unwrap();
        assert!(total > 1);
        let named = pan
            .store
            .quads_for_pattern(None, None, None, Some(crate::config::pan_graph().as_ref()))
            .count();
        assert_eq!(named, total - 1, "every other quad is in the one named graph");

        let plain = format!("ASK {{ <{}> a pan:Image }}", put.iri);
        assert!(matches!(
            pan.query(&plain).unwrap(),
            QueryResults::Boolean(true)
        ));
        let graphed = format!(
            "ASK {{ GRAPH <{}> {{ <{}> a pan:Image }} }}",
            crate::config::PAN_GRAPH_IRI,
            put.iri
        );
        assert!(matches!(
            pan.query(&graphed).unwrap(),
            QueryResults::Boolean(true)
        ));
    }
}

#[cfg(test)]
mod journal_tests {
    use super::*;

    fn unit(i: usize) -> Vec<f32> {
        let mut v = vec![0.0f32; 8];
        v[i % 8] = 1.0;
        v
    }

    /// What is added and never saved is there again at the next open.
    #[test]
    fn vectors_added_and_never_saved_come_back_from_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut vi = VectorIndex::create(dir.path(), "ix", 8).unwrap();
            for i in 0..3 {
                vi.add(&format!("id{i}"), &unit(i), "ix").unwrap();
            }
            assert!(!vi.save_is_due(), "three new vectors do not cost a write of the whole file");
        }
        let vi = VectorIndex::create(dir.path(), "ix", 8).unwrap();
        assert_eq!(vi.id_to_key.len(), 3);
        assert_eq!(vi.added_since.size(), 3);
        assert!(vi.dirty, "what came from the journal is still to be saved");
    }

    /// An index that was never saved, opened for a search (which does not
    /// know the length), takes the length from the journal and finds its
    /// vectors.
    #[test]
    fn a_never_saved_index_opened_for_search_reads_its_journal() {
        let dir = tempfile::tempdir().unwrap();
        {
            let mut vi = VectorIndex::create(dir.path(), "ix", 8).unwrap();
            vi.remove_id("gone");
            for i in 0..3 {
                vi.add(&format!("id{i}"), &unit(i), "ix").unwrap();
            }
        }
        assert!(!dir.path().join("ix/index.usearch").exists());
        let vi = VectorIndex::create(dir.path(), "ix", 0).unwrap();
        assert_eq!(vi.dim, 8);
        assert_eq!(vi.id_to_key.len(), 3);
        let near = vi.nearest(&unit(1), 1, 16, |_| true).unwrap();
        assert_eq!(vi.key_to_id.get(&near[0].0).map(String::as_str), Some("id1"));
    }

    /// A save puts everything in the index file and empties the journal;
    /// nothing is added twice at the next open.
    #[test]
    fn a_save_empties_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let mut vi = VectorIndex::create(dir.path(), "ix", 8).unwrap();
        vi.add("a", &unit(0), "ix").unwrap();
        vi.add("b", &unit(1), "ix").unwrap();
        vi.save().unwrap();
        assert_eq!(fs::metadata(vi.journal_path()).unwrap().len(), 0);
        vi.add("c", &unit(2), "ix").unwrap();
        drop(vi);
        let vi = VectorIndex::create(dir.path(), "ix", 8).unwrap();
        assert_eq!(vi.id_to_key.len(), 3);
        assert_eq!(vi.on_disk.as_ref().unwrap().size(), 2, "two in the file");
        assert_eq!(vi.added_since.size(), 1, "one from the journal");
        assert_eq!(vi.unsaved, 1);
    }

    /// A record cut off mid-write is ignored, and the ones before it kept.
    #[test]
    fn a_record_cut_short_ends_the_replay() {
        let dir = tempfile::tempdir().unwrap();
        let mut vi = VectorIndex::create(dir.path(), "ix", 8).unwrap();
        vi.add("a", &unit(0), "ix").unwrap();
        vi.add("b", &unit(1), "ix").unwrap();
        let journal = vi.journal_path();
        drop(vi);
        let whole = fs::read(&journal).unwrap();
        fs::write(&journal, &whole[..whole.len() - 5]).unwrap();
        let vi = VectorIndex::create(dir.path(), "ix", 8).unwrap();
        assert_eq!(vi.id_to_key.keys().collect::<Vec<_>>(), vec!["a"]);
    }

    /// A removal from the file is kept by the journal across a restart,
    /// and a vector added again after it comes back under a new key.
    #[test]
    fn a_removal_is_kept_by_the_journal() {
        let dir = tempfile::tempdir().unwrap();
        let mut vi = VectorIndex::create(dir.path(), "ix", 8).unwrap();
        vi.add("a", &unit(0), "ix").unwrap();
        vi.add("b", &unit(1), "ix").unwrap();
        vi.save().unwrap();
        vi.remove_id("a");
        assert!(!vi.save_is_due(), "one removal does not cost a write of the whole file");
        vi.remove_id("b");
        vi.add("b", &unit(2), "ix").unwrap();
        drop(vi);
        let vi = VectorIndex::create(dir.path(), "ix", 8).unwrap();
        assert_eq!(vi.id_to_key.keys().collect::<Vec<_>>(), vec!["b"]);
        let mut buf = vec![0f32; 8];
        assert!(vi.get(vi.id_to_key["b"], &mut buf).unwrap());
        assert_eq!(buf, unit(2), "the vector added last, not the one in the file");
        let hits = vi.nearest(&unit(0), 5, 64, |_| true).unwrap();
        assert_eq!(hits.len(), 1, "what was taken out is never found: {hits:?}");
    }

    /// Search finds vectors in the file and those added since, nearest
    /// first; a fold puts them all in the file and changes no answer.
    #[test]
    fn search_spans_the_file_and_what_was_added_since() {
        let dir = tempfile::tempdir().unwrap();
        let mut vi = VectorIndex::create(dir.path(), "ix", 8).unwrap();
        for i in 0..4 {
            vi.add(&format!("old{i}"), &unit(i), "ix").unwrap();
        }
        vi.save().unwrap();
        for i in 4..8 {
            vi.add(&format!("new{i}"), &unit(i), "ix").unwrap();
        }
        let ids = |vi: &VectorIndex, like: &[f32]| -> Vec<String> {
            vi.nearest(like, 1, 64, |_| true).unwrap().iter().map(|(k, _)| vi.key_to_id[k].clone()).collect()
        };
        assert_eq!(ids(&vi, &unit(2)), vec!["old2"]);
        assert_eq!(ids(&vi, &unit(6)), vec!["new6"]);
        vi.save().unwrap();
        assert_eq!(vi.added_since.size(), 0);
        assert_eq!(vi.on_disk.as_ref().unwrap().size(), 8);
        assert_eq!(ids(&vi, &unit(6)), vec!["new6"]);
    }

    /// A new file of vectors of length one is written in 16-bit floats;
    /// any other in 32-bit, and a file keeps its kind when written again.
    #[test]
    fn unit_vectors_are_kept_in_half_the_room() {
        let dir = tempfile::tempdir().unwrap();
        let mut unit_ix = VectorIndex::create(dir.path(), "unit", 8).unwrap();
        let mut raw_ix = VectorIndex::create(dir.path(), "raw", 8).unwrap();
        for i in 0..3 {
            unit_ix.add(&format!("u{i}"), &unit(i), "unit").unwrap();
            raw_ix.add(&format!("r{i}"), &unit(i).iter().map(|x| x * 3.0).collect::<Vec<_>>(), "raw").unwrap();
        }
        unit_ix.save().unwrap();
        raw_ix.save().unwrap();
        assert_eq!(unit_ix.on_disk.as_ref().unwrap().scalar_kind(), ScalarKind::F16);
        assert_eq!(raw_ix.on_disk.as_ref().unwrap().scalar_kind(), ScalarKind::F32);
        raw_ix.add("r9", &unit(5), "raw").unwrap();
        raw_ix.save().unwrap();
        drop(raw_ix);
        let raw_ix = VectorIndex::create(dir.path(), "raw", 8).unwrap();
        assert_eq!(raw_ix.on_disk.as_ref().unwrap().scalar_kind(), ScalarKind::F32);
        let mut buf = vec![0f32; 8];
        assert!(raw_ix.get(raw_ix.id_to_key["r1"], &mut buf).unwrap());
        assert_eq!(buf[1], 3.0, "a raw feature comes back at its own size");
    }
}

#[cfg(test)]
mod locked_tests {
    use super::locked;
    use std::sync::{Arc, Mutex};

    #[test]
    fn a_poisoned_mutex_is_recovered_not_repanicked() {
        let m = Arc::new(Mutex::new(vec![1u8]));
        let poisoner = Arc::clone(&m);
        let _ = std::thread::spawn(move || {
            let mut g = poisoner.lock().unwrap();
            g.push(2);
            panic!("holder dies while holding the lock");
        })
        .join();
        assert!(
            m.is_poisoned(),
            "the thread's panic must have poisoned the mutex"
        );
        assert!(m.lock().is_err(), "plain lock() reports the poison");

        let mut g = locked(&m);
        assert_eq!(*g, vec![1, 2], "the state the holder wrote is still there");
        g.push(3);
        drop(g);
        assert_eq!(*locked(&m), vec![1, 2, 3]);
    }
}

#[cfg(test)]
mod add_xmp_tests {
    use super::*;

    fn tiny_png() -> Vec<u8> {
        let img = image::RgbaImage::from_fn(8, 8, |x, y| image::Rgba([x as u8, y as u8, 7, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn graph_has(pan: &Pan, s: &str, p: &str, o: &str) -> bool {
        let q = format!("ASK {{ GRAPH ?g {{ <{s}> <{p}> {o} }} }}");
        matches!(pan.query(&q), Ok(QueryResults::Boolean(true)))
    }

    #[test]
    fn a_date_is_a_datetime_by_every_door_and_old_text_is_retyped() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let typed = |v: &str| format!("\"{v}\"^^<{XSD_NS}dateTime>");
        let rrd = format!("{PAN_NS}renderRequestDate");
        let mcd = format!("{PAN_NS}mediaCreatedDate");

        // Route 1: XMP added to a stored image. The packet says the date as
        // text, which is all XMP can say; the graph holds a dateTime.
        let a = pan.put(&tiny_png(), Some("image/png")).unwrap();
        let fragment = format!(
            "<rdf:Description rdf:about=\"\" xmlns:pan=\"{PAN_NS}\"><pan:renderRequestDate>2026-11-13T10:40:24-08:00</pan:renderRequestDate><pan:mediaCreatedDate>2026-11-13T10:41:00-08:00</pan:mediaCreatedDate></rdf:Description>"
        );
        pan.add_xmp(&a.id, &fragment).unwrap();
        assert!(graph_has(&pan, &a.iri, &rrd, &typed("2026-11-13T10:40:24-08:00")));
        assert!(graph_has(&pan, &a.iri, &mcd, &typed("2026-11-13T10:41:00-08:00")));
        assert!(!graph_has(&pan, &a.iri, &rrd, "\"2026-11-13T10:40:24-08:00\""), "no text copy beside it");

        // Route 2: the file arrives carrying the date; read back from the
        // file Pan wrote, it is typed too.
        let bytes = fs::read(pan.layout.abs(&a.media_path)).unwrap();
        let dir2 = tempfile::tempdir().unwrap();
        let pan2 = Pan::open(dir2.path()).unwrap();
        let b = pan2.put(&bytes, Some("image/png")).unwrap();
        assert!(graph_has(&pan2, &b.iri, &rrd, &typed("2026-11-13T10:40:24-08:00")));

        // What a store held before: the same dates as text. One pass types
        // them, leaves what is not a date alone and says so, and a second
        // pass has nothing to do.
        let other = {
            let img = image::RgbaImage::from_fn(8, 8, |x, y| image::Rgba([y as u8, x as u8, 99, 255]));
            let mut out = Vec::new();
            image::DynamicImage::ImageRgba8(img)
                .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
                .unwrap();
            out
        };
        let old = pan.put(&other, Some("image/png")).unwrap();
        let subject = NamedNode::new(old.iri.clone()).unwrap();
        let as_text = |local: &str, v: &str| {
            Quad::new(subject.clone(), pan_iri(local), Literal::new_simple_literal(v), crate::config::pan_graph())
        };
        pan.insert_quads(&[
            as_text("renderRequestDate", "2026-10-31T23:30:00-07:00"),
            as_text("mediaCreatedDate", "last tuesday"),
            as_text("producedDate", "2026-10-31T23:31:00-07:00"),
        ])
        .unwrap();
        // Pan's own dates are typed as it writes them.
        let created = pan
            .facts_for(&old.id)
            .unwrap()
            .into_iter()
            .find(|(p, _)| p == &format!("{PAN_NS}createdDate"))
            .and_then(|(_, v)| v.first().cloned())
            .unwrap();
        assert!(graph_has(&pan, &old.iri, &format!("{PAN_NS}createdDate"), &typed(&created)));
        assert!(graph_has(&pan, &old.iri, &format!("{PAN_NS}updatedDate"), &typed(&created)));
        let report = pan.retype_dates().unwrap();
        let of = |name: &str| report.iter().find(|r| r.property == name).unwrap().clone();
        assert_eq!((of("renderRequestDate").retyped, of("renderRequestDate").already_typed), (1, 1));
        assert_eq!((of("mediaCreatedDate").retyped, of("mediaCreatedDate").already_typed), (0, 1));
        assert_eq!(of("mediaCreatedDate").unreadable.len(), 1);
        assert!(of("mediaCreatedDate").unreadable[0].contains("last tuesday"));
        assert_eq!(of("mediaCreatedDate").unreadable_count, 1);
        assert_eq!(of("producedDate").retyped, 1);
        assert_eq!(of("createdDate").retyped, 0, "written typed, nothing to do");
        assert!(graph_has(&pan, &old.iri, &rrd, &typed("2026-10-31T23:30:00-07:00")));
        assert!(!graph_has(&pan, &old.iri, &rrd, "\"2026-10-31T23:30:00-07:00\""));
        let again = pan.retype_dates().unwrap();
        assert!(again.iter().all(|r| r.retyped == 0), "{again:?}");

        // Why it matters: 23:30 -07:00 on 31 October is BEFORE 00:10 -08:00
        // on 1 November... as an instant it is 06:30Z against 08:10Z, and
        // typed values order by the instant.
        let q = format!(
            "SELECT ?s WHERE {{ GRAPH ?g {{ ?s <{rrd}> ?d }} }} ORDER BY ?d"
        );
        let QueryResults::Solutions(sols) = pan.query(&q).unwrap() else { panic!() };
        let order: Vec<String> = sols.map(|s| term_str(s.unwrap().get("s").unwrap())).collect();
        assert_eq!(order, vec![old.iri.clone(), a.iri.clone()]);
    }

    #[test]
    fn a_query_whose_caller_is_gone_stops() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        pan.put(&tiny_png(), Some("image/png")).unwrap();
        let stop = oxigraph::sparql::CancellationToken::new();
        stop.cancel();
        let ran = pan
            .query_until("SELECT * WHERE { ?s ?p ?o . ?a ?b ?c }", stop)
            .and_then(|r| match r {
                QueryResults::Solutions(sols) => sols
                    .map(|s| s.map(|_| ()).map_err(|e| anyhow!("{e}")))
                    .collect::<Result<Vec<()>>>(),
                _ => Ok(vec![]),
            });
        let e = ran.unwrap_err().to_string();
        assert!(e.to_lowercase().contains("cancel"), "{e}");
        // The same query, nobody cancelling, runs.
        let ok = oxigraph::sparql::CancellationToken::new();
        assert!(pan.query_until("ASK { ?s ?p ?o }", ok).is_ok());
    }

    #[test]
    fn producer_dates_land_in_file_and_graph_after_arrival() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let put = pan.put(&tiny_png(), Some("image/png")).unwrap();
        let moment = "https://subtexture.org/copia/Moment/abc123";
        let fragment = format!(
            "<rdf:Description rdf:about=\"\" xmlns:pan=\"{PAN_NS}\"><pan:mediaCreatedDate>2026-11-01T03:58:12-08:00</pan:mediaCreatedDate></rdf:Description>\
             <rdf:Description rdf:about=\"{moment}\" xmlns:copia=\"https://subtexture.org/ontology/copia/\"><copia:renderRequestDate>2026-09-19T23:23:45-07:00</copia:renderRequestDate></rdf:Description>"
        );
        let added = pan.add_xmp(&put.id, &fragment).unwrap();
        assert_eq!(added.statements, 2);
        assert_eq!(added.inserted, 2);
        assert_eq!(added.descriptions, 2);
        assert!(graph_has(&pan, &put.iri, &format!("{PAN_NS}mediaCreatedDate"), &format!("\"2026-11-01T03:58:12-08:00\"^^<{XSD_NS}dateTime>")));
        assert!(graph_has(&pan, moment, "https://subtexture.org/ontology/copia/renderRequestDate", "\"2026-09-19T23:23:45-07:00\""));
        // The file carries both: the producer's Description as written, and
        // Pan's own block re-authored with the date.
        let bytes = fs::read(pan.layout.abs(&put.media_path)).unwrap();
        let packet = xmp::read_xmp_packet_from_bytes(&bytes).unwrap().unwrap();
        assert!(packet.contains("<copia:renderRequestDate>2026-09-19T23:23:45-07:00</copia:renderRequestDate>"), "{packet}");
        assert_eq!(packet.matches("renderRequestDate").count(), 2, "one open, one close tag: {packet}");
        let parts = xmp::split_descriptions(&packet);
        let pan_block = parts.iter().find(|(p, _)| *p).map(|(_, e)| e.clone()).unwrap();
        assert!(pan_block.contains("<pan:mediaCreatedDate>2026-11-01T03:58:12-08:00</pan:mediaCreatedDate>"), "{pan_block}");
        assert_eq!(parts.iter().filter(|(p, _)| !*p).count(), 2, "two producer Descriptions kept: {packet}");
        // Saying it again changes nothing and is not an error.
        let again = pan.add_xmp(&put.id, &fragment).unwrap();
        assert_eq!(again.inserted, 0);
        let bytes = fs::read(pan.layout.abs(&put.media_path)).unwrap();
        let packet2 = xmp::read_xmp_packet_from_bytes(&bytes).unwrap().unwrap();
        assert_eq!(xmp::split_descriptions(&packet2).iter().filter(|(p, _)| !*p).count(), 4, "appended as written, each time: {packet2}");
    }

    #[test]
    fn a_second_media_created_date_is_refused_whole() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let put = pan.put(&tiny_png(), Some("image/png")).unwrap();
        let one = format!("<rdf:Description rdf:about=\"\" xmlns:pan=\"{PAN_NS}\"><pan:mediaCreatedDate>2026-11-01T03:58:12-08:00</pan:mediaCreatedDate></rdf:Description>");
        pan.add_xmp(&put.id, &one).unwrap();
        let two = format!("<rdf:Description rdf:about=\"\" xmlns:pan=\"{PAN_NS}\"><pan:mediaCreatedDate>2026-11-02T00:00:00-08:00</pan:mediaCreatedDate></rdf:Description>");
        let err = pan.add_xmp(&put.id, &two).unwrap_err().to_string();
        assert!(err.contains("pan:mediaCreatedDate"), "{err}");
        assert!(!graph_has(&pan, &put.iri, &format!("{PAN_NS}mediaCreatedDate"), "\"2026-11-02T00:00:00-08:00\""));
        let bad = format!("<rdf:Description rdf:about=\"\" xmlns:pan=\"{PAN_NS}\"><pan:mediaCreatedDate>yesterday</pan:mediaCreatedDate></rdf:Description>");
        let dir2 = tempfile::tempdir().unwrap();
        let pan2 = Pan::open(dir2.path()).unwrap();
        let put2 = pan2.put(&tiny_png(), Some("image/png")).unwrap();
        let err = pan2.add_xmp(&put2.id, &bad).unwrap_err().to_string();
        assert!(err.contains("RFC3339"), "{err}");
    }

    #[test]
    fn pan_fields_a_producer_may_not_write_are_refused_by_name() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let put = pan.put(&tiny_png(), Some("image/png")).unwrap();
        let fragment = format!("<rdf:Description rdf:about=\"\" xmlns:pan=\"{PAN_NS}\"><pan:shortCaption>a cat</pan:shortCaption><pan:mediaCreatedDate>2026-11-01T03:58:12-08:00</pan:mediaCreatedDate></rdf:Description>");
        let err = pan.add_xmp(&put.id, &fragment).unwrap_err().to_string();
        assert!(err.contains(&format!("{PAN_NS}shortCaption")), "{err}");
        assert!(!graph_has(&pan, &put.iri, &format!("{PAN_NS}mediaCreatedDate"), "\"2026-11-01T03:58:12-08:00\""), "nothing landed");
        let err = pan.add_xmp(&put.id, "<rdf:Description rdf:about=\"\"><pan:x>oops").unwrap_err().to_string();
        assert!(err.contains("RDF/XML") || err.contains("rdf:Description"), "{err}");
        let err = pan.add_xmp(&put.id, "").unwrap_err().to_string();
        assert!(err.contains("rdf:Description"), "{err}");
    }
}

#[cfg(test)]
mod updated_date_tests {
    use super::*;

    fn tiny_png(seed: u8) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(8, 8, |x, y| image::Rgba([x as u8 ^ seed, y as u8, seed, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    fn fact(pan: &Pan, id: &str, local: &str) -> Option<String> {
        let subject = pan.subject_for(id).unwrap().unwrap();
        pan.facts_of(&pan.store, &subject)
            .unwrap()
            .into_iter()
            .find(|(p, _)| p == &format!("{PAN_NS}{local}"))
            .and_then(|(_, v)| v.into_iter().next())
    }

    fn file_text(pan: &Pan, id: &str) -> String {
        let rel = fact(pan, id, "mediaPath").unwrap();
        let bytes = fs::read(pan.layout.abs(&rel)).unwrap();
        xmp::read_xmp_packet_from_bytes(&bytes).unwrap().unwrap()
    }

    #[test]
    fn a_description_set_by_hand_lands_in_the_graph_and_the_file() {
        // pan:description is declared on pan:Node, not pan:Media, and is the
        // one such field a person writes.
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let a = pan.put(&tiny_png(4), Some("image/png")).unwrap();
        let fields = vec![("description".to_string(), serde_json::json!("a few words about it"))];
        pan.set_fields(&a.id, &fields).unwrap();
        assert_eq!(fact(&pan, &a.id, "description").as_deref(), Some("a few words about it"));
        assert!(file_text(&pan, &a.id).contains("<pan:description>a few words about it</pan:description>"));
    }

    #[test]
    fn a_title_set_by_hand_lands_in_the_graph_and_the_file() {
        // pan:title, the second person-written field on pan:Node
        // (pan.ttl 0.4.28). Never required: a new image has none.
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let a = pan.put(&tiny_png(5), Some("image/png")).unwrap();
        assert_eq!(fact(&pan, &a.id, "title"), None);
        let fields = vec![("title".to_string(), serde_json::json!("Low tide, north jetty"))];
        pan.set_fields(&a.id, &fields).unwrap();
        assert_eq!(fact(&pan, &a.id, "title").as_deref(), Some("Low tide, north jetty"));
        assert!(file_text(&pan, &a.id).contains("<pan:title>Low tide, north jetty</pan:title>"));
    }

    #[test]
    fn a_new_image_is_updated_when_it_was_created_in_graph_and_file() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let a = pan.put(&tiny_png(1), Some("image/png")).unwrap();
        let created = fact(&pan, &a.id, "createdDate").unwrap();
        assert_eq!(fact(&pan, &a.id, "updatedDate").unwrap(), created);
        assert!(file_text(&pan, &a.id).contains(&format!("<pan:updatedDate>{created}</pan:updatedDate>")));
    }

    #[test]
    fn setting_and_clearing_a_mark_moves_the_date_and_the_cleared_mark_is_a_row() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let a = pan.put(&tiny_png(1), Some("image/png")).unwrap();
        let b = pan.put(&tiny_png(2), Some("image/png")).unwrap();
        let before = fact(&pan, &a.id, "updatedDate").unwrap();
        pan.set_fields(&a.id, &[("isPicked".into(), serde_json::json!(true))])
            .unwrap();
        let after = fact(&pan, &a.id, "updatedDate").unwrap();
        assert!(after >= before, "{after} < {before}");
        assert_eq!(fact(&pan, &a.id, "updatedDate").into_iter().count(), 1, "one date, not two");
        assert!(file_text(&pan, &a.id).contains(&format!("<pan:updatedDate>{after}</pan:updatedDate>")));

        let (_snap, rows) = pan.updated_since(None).unwrap();
        assert_eq!(rows.len(), 2, "both images carry the date: {rows:?}");
        let row_a = rows.iter().find(|r| r.iri.ends_with(&a.id)).unwrap();
        assert!(row_a.is_picked && !row_a.is_rejected && row_a.rating == 0);

        pan.unset_fields(&a.id, &["isPicked".into()]).unwrap();
        let (_snap, rows) = pan.updated_since(None).unwrap();
        let row_a = rows.iter().find(|r| r.iri.ends_with(&a.id)).unwrap();
        assert!(!row_a.is_picked, "a cleared pick is a row with false: {row_a:?}");
        assert!(rows.iter().any(|r| r.iri.ends_with(&b.id)), "the untouched image keeps its ingest date");
    }

    #[test]
    fn since_filters_and_snapshot_is_the_next_since() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let a = pan.put(&tiny_png(1), Some("image/png")).unwrap();
        let (snap, rows) = pan.updated_since(Some("2000-01-01T00:00:00Z")).unwrap();
        assert_eq!(rows.len(), 1);
        assert!(rows[0].iri.ends_with(&a.id));
        chrono::DateTime::parse_from_rfc3339(&snap).expect("snapshot is RFC3339 with a zone");
        let (_s, rows) = pan.updated_since(Some("2999-01-01T00:00:00Z")).unwrap();
        assert!(rows.is_empty());
        let (_s, rows) = pan.updated_since(Some(&snap)).unwrap();
        assert!(rows.len() <= 1, "at most the same row again, never a gap");
        assert!(pan.updated_since(Some("2026-11-06T08:00:00")).is_err(), "no zone is refused");
    }

    #[test]
    fn a_new_set_carries_the_date_and_membership_moves_the_image() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let a = pan.put(&tiny_png(1), Some("image/png")).unwrap();
        let set = pan.imageset_create(Some("picks")).unwrap();
        assert_eq!(set.updated_date.as_deref(), Some(set.created_date.as_str()));
        let again = pan.imageset_get(&set.id).unwrap().unwrap();
        assert_eq!(again.updated_date, set.updated_date, "the graph holds it too");
        let text = fs::read_to_string(pan.imagesets_root().join(format!("{}.nq", set.id))).unwrap();
        assert!(text.contains("updatedDate"), "the set's file carries it: {text}");
        pan.imageset_add(&set.id, &a.id).unwrap();
        let (_s, rows) = pan.updated_since(Some("2000-01-01T00:00:00Z")).unwrap();
        assert!(rows.iter().any(|r| r.iri.ends_with(&a.id)), "adding to a set rewrites the image");
    }
}

#[cfg(test)]
mod search_tests {
    use super::*;

    fn tiny_png(seed: u8) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(8, 8, |x, y| image::Rgba([x as u8 ^ seed, y as u8, seed, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    const INDEX: &str = "test-embed";

    /// Three images with vectors: a and b point nearly the same way, c is
    /// orthogonal to both.
    fn store_with_three() -> (tempfile::TempDir, Pan, [PutResult; 3]) {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let a = pan.put(&tiny_png(1), Some("image/png")).unwrap();
        let b = pan.put(&tiny_png(2), Some("image/png")).unwrap();
        let c = pan.put(&tiny_png(3), Some("image/png")).unwrap();
        assert!(pan.add_vector(&a.id, INDEX, &[1.0, 0.0, 0.0]).unwrap());
        assert!(pan.add_vector(&b.id, INDEX, &[0.9, 0.1, 0.0]).unwrap());
        assert!(pan.add_vector(&c.id, INDEX, &[0.0, 1.0, 0.0]).unwrap());
        (dir, pan, [a, b, c])
    }

    #[test]
    fn empty_where_is_nearest_over_the_whole_index() {
        let (_dir, pan, [a, b, c]) = store_with_three();
        let hits = pan.search("", &[1.0, 0.0, 0.0], 10, INDEX, None).unwrap();
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec![a.id.as_str(), b.id.as_str(), c.id.as_str()]);
        assert!((hits[0].score - 1.0).abs() < 1e-5, "the exact vector scores 1: {hits:?}");
        assert!(hits[1].score > hits[2].score);
    }

    #[test]
    fn exclude_keeps_the_starting_image_out_of_its_own_hits() {
        let (_dir, pan, [a, b, c]) = store_with_three();
        let v = pan.stored_vector(&a.id, INDEX).unwrap().unwrap();
        assert_eq!(v, vec![1.0, 0.0, 0.0]);
        let hits = pan.search("", &v, 10, INDEX, Some(&a.id)).unwrap();
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec![b.id.as_str(), c.id.as_str()]);
        // Gated the same way: the gate admits a, exclude still drops it.
        let hits = pan
            .search("?s pan:mediaType \"image/png\" .", &v, 10, INDEX, Some(&a.id))
            .unwrap();
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec![b.id.as_str(), c.id.as_str()]);
    }

    #[test]
    fn the_where_gates_before_the_ranking() {
        let (_dir, pan, [_a, _b, c]) = store_with_three();
        // The query is nearest to a and b; the gate admits only c.
        let gate = format!("?s pan:id <{}> .", c.iri);
        let hits = pan.search(&gate, &[1.0, 0.0, 0.0], 10, INDEX, None).unwrap();
        let ids: Vec<&str> = hits.iter().map(|h| h.id.as_str()).collect();
        assert_eq!(ids, vec![c.id.as_str()]);
        // A gate nothing satisfies is an empty answer, not an error.
        let hits = pan
            .search("?s pan:mediaType \"video/mp4\" .", &[1.0, 0.0, 0.0], 10, INDEX, None)
            .unwrap();
        assert!(hits.is_empty());
    }

    #[test]
    fn stored_vector_is_none_for_an_unknown_image_or_index() {
        let (_dir, pan, [a, _b, _c]) = store_with_three();
        assert!(pan.stored_vector("nosuchid", INDEX).unwrap().is_none());
        assert!(pan.stored_vector(&a.id, "other-model").unwrap().is_none());
        let err = pan.search("", &[1.0, 0.0], 10, INDEX, None).unwrap_err();
        assert!(err.to_string().contains("does not match"), "{err}");
    }
}

#[cfg(test)]
mod bulk_vector_tests {
    use super::*;

    fn tiny_png(seed: u8) -> Vec<u8> {
        let img = image::RgbaImage::from_fn(8, 8, |x, y| image::Rgba([x as u8 ^ seed, y as u8, seed, 255]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgba8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    #[test]
    fn all_vectors_is_every_row_in_key_order_and_since_narrows_it() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let model = "test-embed";
        let a = pan.put(&tiny_png(1), Some("image/png")).unwrap();
        let b = pan.put(&tiny_png(2), Some("image/png")).unwrap();
        let none = serde_json::Map::new();
        pan.write_embedding(&a.id, model, model, &[1.0, 0.0, 0.0], &none).unwrap();
        pan.write_embedding(&b.id, model, model, &[0.0, 1.0, 0.0], &none).unwrap();

        let rows = pan.all_vectors(model).unwrap().unwrap();
        assert_eq!(rows.dim, 3);
        assert_eq!(rows.ids, vec![a.id.clone(), b.id.clone()]);
        assert_eq!(rows.data, vec![1.0, 0.0, 0.0, 0.0, 1.0, 0.0]);
        assert!(pan.all_vectors("no-such-model").unwrap().is_none());

        // Both records were produced just now: a cursor from the past sees
        // both, one from the future sees none, a cursor without a zone is
        // refused.
        let both = pan.embedded_since(model, "2000-01-01T00:00:00Z").unwrap();
        assert_eq!(both.len(), 2, "{both:?}");
        let later = pan.embedded_since(model, "2999-01-01T00:00:00Z").unwrap();
        assert!(later.is_empty());
        let err = pan.embedded_since(model, "2026-11-04T08:00:00").unwrap_err();
        assert!(err.to_string().contains("RFC3339"), "{err}");
        // Another model's cursor sees nothing of this one.
        assert!(pan.embedded_since("other-model", "2000-01-01T00:00:00Z").unwrap().is_empty());
    }

    #[test]
    fn vectors_for_and_score_store_across_two_indexes() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let none = serde_json::Map::new();
        let imgs: Vec<_> = (1..=4).map(|i| pan.put(&tiny_png(i), Some("image/png")).unwrap()).collect();
        // Index "a" (3 dims) holds all four; index "b" (2 dims) only three.
        let a_vecs = [[2.0, 0.0, 0.0], [0.0, 0.0, 0.0], [-2.0, 0.0, 0.0], [0.0, 1.0, 0.0]];
        for (img, v) in imgs.iter().zip(a_vecs) {
            pan.write_embedding(&img.id, "a", "a", &v, &none).unwrap();
        }
        for img in &imgs[..3] {
            pan.write_embedding(&img.id, "b", "b", &[1.0, 0.0], &none).unwrap();
        }

        // Vectors for given ids, in the order asked, any id form; unknowns left out.
        let asked = vec![format!("<pan/Image/{}>", imgs[2].id), imgs[0].id.clone(), "nosuchid".into()];
        let (rows, missing) = pan.vectors_for("a", &asked).unwrap().unwrap();
        assert_eq!(rows.ids, vec![imgs[2].id.clone(), imgs[0].id.clone()]);
        assert_eq!(rows.data, vec![-2.0, 0.0, 0.0, 2.0, 0.0, 0.0]);
        assert_eq!(missing, 1);

        // Two heads. Head 0 reads a[0]; head 1 reads a[0] too, plus b[0] with
        // weight 0 so index b only acts as a gate. bias 0.
        let req = ScoreRequest {
            indexes: vec![
                ScoreIndex {
                    index: "a".into(),
                    heads: vec![vec![1.0, 0.0, 0.0], vec![1.0, 0.0, 0.0]],
                    optional: false,
                    present_bias: None,
                },
                ScoreIndex {
                    index: "b".into(),
                    heads: vec![vec![0.0, 0.0], vec![0.0, 0.0]],
                    optional: false,
                    present_bias: None,
                },
            ],
            bias: vec![0.0, 0.0],
            exclude_rejected: true,
            top: 1,
            gray_zone: 1,
            random: 5,
            include_all_scores: true,
            ..Default::default()
        };
        let r = pan.score_store(&req).unwrap();
        // imgs[3] has no vector in b: not scored.
        assert_eq!((r.scored, r.missing_vectors, r.excluded), (3, 1, 0));
        assert_eq!(r.top[0].id, imgs[0].id);
        assert!((r.top[0].mean - 1.0 / (1.0 + (-2f64).exp())).abs() < 1e-6);
        assert_eq!(r.top[0].percentile, 1.0);
        assert_eq!(r.gray_zone[0].id, imgs[1].id);
        assert!((r.gray_zone[0].mean - 0.5).abs() < 1e-9);
        assert_eq!(r.random.len(), 1, "only one image is left for the random slice");
        assert_eq!(r.random[0].id, imgs[2].id);
        assert_eq!(r.all.as_ref().unwrap().len(), 3);

        // A rejected image drops out of the next call.
        pan.set_fields(&imgs[0].id, &[("isRejected".into(), serde_json::json!(true))]).unwrap();
        let r = pan.score_store(&req).unwrap();
        assert_eq!((r.scored, r.excluded), (2, 1));
        assert!(r.all.unwrap().iter().all(|s| s.id != imgs[0].id));

        // Heads that do not fit are refused, with the reason.
        let mut bad = req.clone();
        bad.bias = vec![0.0];
        assert!(pan.score_store(&bad).unwrap_err().to_string().contains("heads"));
        let mut bad = req.clone();
        bad.indexes[0].heads[0] = vec![1.0];
        assert!(pan.score_store(&bad).unwrap_err().to_string().contains("weights"));
    }

    /// Each index has its own lock: while one index is held (as a save of
    /// its whole file holds it), an insert and a search on another index
    /// still finish.
    #[test]
    fn a_held_index_does_not_block_work_on_another_index() {
        use std::sync::mpsc;
        use std::time::Duration;
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        assert!(pan.index_insert("a1", "a", &[1.0, 0.0], None).unwrap());
        assert!(pan.index_insert("b1", "b", &[1.0, 0.0, 0.0], None).unwrap());

        let a = pan.index_handle("a").unwrap().unwrap();
        let held = locked(&a);
        let (other_done, other_rx) = mpsc::channel();
        let (same_started, same_started_rx) = mpsc::channel();
        let (same_done, same_rx) = mpsc::channel();
        std::thread::scope(|scope| {
            scope.spawn(|| {
                let added = pan.index_insert("b2", "b", &[0.0, 1.0, 0.0], None).unwrap();
                let hits = pan.search("", &[0.0, 1.0, 0.0], 1, "b", None).unwrap();
                let stats = pan.all_vectors("b").unwrap().unwrap().ids.len();
                other_done.send((added, hits[0].id.clone(), stats)).unwrap();
            });
            // Work on index "b" finishes while "a" is still held. The wait
            // is only an upper bound for a failing run; a passing run
            // returns as soon as the other thread is done.
            let (added, nearest, count) = other_rx
                .recv_timeout(Duration::from_secs(30))
                .expect("work on index b waited on the lock of index a");
            assert!(added);
            assert_eq!(nearest, "b2");
            assert_eq!(count, 2);

            // Work on the held index itself does wait, and goes through
            // once the lock is let go.
            scope.spawn(|| {
                same_started.send(()).unwrap();
                same_done.send(pan.index_insert("a2", "a", &[0.0, 1.0], None).unwrap()).unwrap();
            });
            same_started_rx.recv().unwrap();
            assert!(same_rx.try_recv().is_err(), "an insert into the held index got through");
            assert_eq!(held.id_to_key.len(), 1);
            drop(held);
            assert!(same_rx.recv().unwrap());
        });
        assert!(pan.contains_id("a2", "a"));
        pan.flush().unwrap();
    }

    /// A rebuild puts the new index into the handle already in the map, so
    /// a handle taken before the rebuild sees the rebuilt index.
    #[test]
    fn rebuild_keeps_the_handle_and_a_failed_rebuild_leaves_no_index() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let none = serde_json::Map::new();
        let img = pan.put(&tiny_png(1), Some("image/png")).unwrap();
        pan.write_embedding(&img.id, "a", "a", &[1.0, 0.0], &none).unwrap();
        let before = pan.index_handle("a").unwrap().unwrap();
        // Something in memory that the graph does not name is dropped.
        assert!(pan.index_insert("stray", "a", &[0.0, 1.0], None).unwrap());
        let report = pan.rebuild_index("a").unwrap();
        assert_eq!((report.dim, report.vectors), (2, 1));
        let after = pan.index_handle("a").unwrap().unwrap();
        assert!(Arc::ptr_eq(&before, &after));
        assert_eq!(locked(&before).id_to_key.len(), 1);
        assert!(pan.contains_id(&img.id, "a"));
        assert!(!pan.contains_id("stray", "a"));

        // A rebuild the graph has nothing for fails and leaves nothing
        // behind: no index in memory, no directory on disk.
        assert!(pan.rebuild_index("nothing").is_err());
        assert!(pan.index_handle("nothing").unwrap().is_none());
        assert!(!pan.layout.hnsw_root.join("nothing").exists());
        assert!(pan.index_stats().iter().all(|(name, _)| name != "nothing"));
    }

    #[test]
    fn an_optional_index_adds_where_present_and_drops_nobody() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let none = serde_json::Map::new();
        let imgs: Vec<_> = (1..=3).map(|i| pan.put(&tiny_png(i), Some("image/png")).unwrap()).collect();
        for img in &imgs {
            pan.write_embedding(&img.id, "a", "a", &[0.0, 0.0], &none).unwrap();
        }
        // Only the first two have a face; the second's features are zero.
        pan.write_embedding(&imgs[0].id, "f", "f", &[1.0], &none).unwrap();
        pan.write_embedding(&imgs[1].id, "f", "f", &[0.0], &none).unwrap();
        let ix = |index: &str, w: Vec<f32>, optional: bool, pb: Option<Vec<f32>>| ScoreIndex {
            index: index.into(),
            heads: vec![w],
            optional,
            present_bias: pb,
        };
        let req = ScoreRequest {
            // The optional index first: the images still come from "a".
            indexes: vec![ix("f", vec![2.0], true, Some(vec![1.0])), ix("a", vec![0.0, 0.0], false, None)],
            bias: vec![0.0],
            include_all_scores: true,
            ..Default::default()
        };
        let r = pan.score_store(&req).unwrap();
        assert_eq!((r.scored, r.missing_vectors), (3, 0), "nobody dropped for lacking a face");
        let mean = |id: &str| r.all.as_ref().unwrap().iter().find(|s| s.id == id).unwrap().mean;
        let sig = |x: f64| 1.0 / (1.0 + (-x).exp());
        assert!((mean(&imgs[0].id) - sig(3.0)).abs() < 1e-6, "weights plus presence");
        assert!((mean(&imgs[1].id) - sig(1.0)).abs() < 1e-6, "a zero face still counts as present");
        assert!((mean(&imgs[2].id) - 0.5).abs() < 1e-9, "no face adds nothing");

        // At least one index every image must have.
        let mut bad = req.clone();
        bad.indexes.truncate(1);
        assert!(pan.score_store(&bad).unwrap_err().to_string().contains("every index is optional"));
        // present_bias belongs to optional indexes, one per head.
        let mut bad = req.clone();
        bad.indexes[1].present_bias = Some(vec![1.0]);
        assert!(pan.score_store(&bad).unwrap_err().to_string().contains("not optional"));
        let mut bad = req.clone();
        bad.indexes[0].present_bias = Some(vec![1.0, 2.0]);
        assert!(pan.score_store(&bad).unwrap_err().to_string().contains("one per head"));
    }

    #[test]
    fn vectors_since_reads_only_what_was_added_and_falls_back_to_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let model = "test-embed";
        let none = serde_json::Map::new();
        let a = pan.put(&tiny_png(1), Some("image/png")).unwrap();
        pan.write_embedding(&a.id, model, model, &[1.0, 0.0, 0.0], &none).unwrap();
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let cursor = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        std::thread::sleep(std::time::Duration::from_millis(1100));
        let b = pan.put(&tiny_png(2), Some("image/png")).unwrap();
        pan.write_embedding(&b.id, model, model, &[0.0, 1.0, 0.0], &none).unwrap();

        // After the index was loaded: from memory, only b, with its vector.
        let rows = pan.vectors_since(model, &cursor).unwrap().unwrap();
        assert_eq!(rows.ids, vec![b.id.clone()]);
        assert_eq!(rows.data, vec![0.0, 1.0, 0.0]);
        // From the future: nothing.
        assert!(pan.vectors_since(model, "2999-01-01T00:00:00Z").unwrap().unwrap().ids.is_empty());
        // From before the index was loaded: the graph answers, both.
        let both = pan.vectors_since(model, "2000-01-01T00:00:00Z").unwrap().unwrap();
        assert_eq!(both.ids, vec![a.id.clone(), b.id.clone()]);
        // A store reopened (a restart) answers the same cursor from the graph.
        drop(pan);
        let pan = Pan::open(dir.path()).unwrap();
        let again = pan.vectors_since(model, &cursor).unwrap().unwrap();
        assert_eq!(again.ids, vec![b.id.clone()]);
        assert!(pan.vectors_since(model, "2026-11-04T08:00:00").is_err());
        assert!(pan.vectors_since("no-such-model", &cursor).unwrap().is_none());
    }
}

/// The shared query crate's conformance cases (calamus `tests/conformance.rs`,
/// the numbered cases of the stack's rewriting spec), repeated against a Pan
/// store with Pan's own two ontology files. Each case compares what a
/// question from outside finds against what is stored.
#[cfg(test)]
mod shared_names_tests {
    use super::*;
    use oxigraph::io::RdfFormat;

    fn tiny_png(seed: u8) -> Vec<u8> {
        let mut img = image::RgbImage::new(2, 2);
        img.put_pixel(0, 0, image::Rgb([seed, 1, 2]));
        let mut out = Vec::new();
        image::DynamicImage::ImageRgb8(img)
            .write_to(&mut std::io::Cursor::new(&mut out), image::ImageFormat::Png)
            .unwrap();
        out
    }

    const P: &str = "https://subtexture.org/ontology/pan/";
    const D: &str = "https://subtexture.org/pan/";

    /// A store with two delivered images (everything pand writes for them)
    /// and, beside them in Pan's graph, the shapes the cases need: a video,
    /// a thing that is two kinds at once, a set, titles, an edge, a quoted
    /// statement, and one thing of a class Pan does not declare.
    fn store() -> (tempfile::TempDir, Pan, String, String) {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let a = pan.put(&tiny_png(1), Some("image/png")).unwrap().iri;
        let b = pan.put(&tiny_png(2), Some("image/png")).unwrap().iri;
        let g = crate::config::PAN_GRAPH_IRI;
        let data = format!(
            r#"@prefix rdf: <http://www.w3.org/1999/02/22-rdf-syntax-ns#> .
@prefix pan: <{P}> .
GRAPH <{g}> {{
  <{a}> pan:title "first" ; pan:relatedToId <{b}> .
  <{b}> pan:relatedToId <{D}Video/vid00001> .
  <{D}Video/vid00001> a pan:Video ; pan:title "film" .
  <{D}Image/both0001> a pan:Image , pan:Video .
  <{D}ImageSet/set00001> a pan:ImageSet ; pan:title "a set" .
  <https://subtexture.org/copia/Moment/m1> a <https://subtexture.org/ontology/copia/Moment> ; pan:title "not Pan's" .
  _:was rdf:reifies <<( <{a}> pan:title "earlier" )>> .
}}
GRAPH <https://subtexture.org/ontology/pan> {{
  <{D}Image/declared> <{SHARED_NAMES_NS}title> "as declared" .
}}
"#
        );
        pan.store.load_from_slice(RdfFormat::TriG, data.as_bytes()).unwrap();
        (dir, pan, a, b)
    }

    fn table(results: QueryResults<'_>) -> (Vec<String>, Vec<String>) {
        match results {
            QueryResults::Solutions(sols) => {
                let columns: Vec<String> = sols.variables().iter().map(|v| v.as_str().to_string()).collect();
                let mut rows: Vec<String> = sols
                    .map(|s| {
                        let s = s.unwrap();
                        columns.iter().map(|c| s.get(c.as_str()).map(|t| t.to_string()).unwrap_or_default()).collect::<Vec<_>>().join(" | ")
                    })
                    .collect();
                rows.sort();
                (columns, rows)
            }
            QueryResults::Boolean(b) => (vec![], vec![b.to_string()]),
            QueryResults::Graph(_) => panic!("a graph"),
        }
    }

    /// What a question from outside finds.
    fn asked(pan: &Pan, sparql: &str) -> Vec<String> {
        table(pan.ask(sparql, None).unwrap().0).1
    }

    /// What is stored, asked in stored spellings and changed by nothing.
    fn stored(pan: &Pan, sparql: &str) -> Vec<String> {
        table(pan.query(sparql).unwrap()).1
    }

    #[test]
    fn the_index_is_built_from_the_two_files_in_the_binary() {
        let (properties, classes) = shared_names().len();
        assert!(properties >= 7 && classes >= 5, "{properties} properties, {classes} classes");
    }

    /// calamus 0.1.2. A name stored under several names (pan:Media is an image or a video), asked for
    /// inside GRAPH ?g with nothing else in the block, came back with ?g
    /// empty and no error.
    #[test]
    fn a_name_with_several_spellings_inside_graph_g_still_says_which_graph() {
        let (_d, pan, ..) = store();
        let found = asked(&pan, "SELECT ?g ?x WHERE { GRAPH ?g { ?x a pan:Media } }");
        assert!(found.len() >= 4, "{found:?}");
        let graph = format!("<{}> | ", crate::config::PAN_GRAPH_IRI);
        assert!(found.iter().all(|row| row.starts_with(&graph)), "{found:?}");
    }

    #[test]
    fn case_1_a_shared_property_with_one_spelling_in_pan_finds_what_pan_stores() {
        let (_d, pan, ..) = store();
        for name in ["id", "createdDate", "title", "relatedToId"] {
            let found = asked(&pan, &format!("SELECT ?s ?o WHERE {{ ?s subtexture:{name} ?o }}"));
            assert!(!found.is_empty(), "{name}");
            assert_eq!(found, stored(&pan, &format!("SELECT ?s ?o WHERE {{ ?s pan:{name} ?o }}")), "{name}");
        }
    }

    #[test]
    fn case_2_a_shared_property_in_a_path_walks_the_stored_edges() {
        let (_d, pan, a, _b) = store();
        let found = asked(&pan, &format!("SELECT ?o WHERE {{ <{a}> subtexture:relatedToId+ ?o }}"));
        assert_eq!(found.len(), 2, "{found:?}");
        assert_eq!(found, stored(&pan, &format!("SELECT ?o WHERE {{ <{a}> pan:relatedToId+ ?o }}")));
    }

    #[test]
    fn case_3_a_shared_property_pan_has_no_spelling_for_is_a_clean_empty_answer() {
        let (_d, pan, ..) = store();
        assert!(asked(&pan, "SELECT ?s ?o WHERE { ?s subtexture:abstract ?o }").is_empty());
    }

    #[test]
    fn case_4_the_root_class_finds_every_pan_thing_and_nothing_else() {
        let (_d, pan, a, b) = store();
        let found = asked(&pan, "SELECT ?s WHERE { ?s a subtexture:Thing }");
        for must in [a.as_str(), b.as_str(), &format!("{D}Video/vid00001"), &format!("{D}ImageSet/set00001"), &format!("{D}Image/both0001")] {
            assert_eq!(found.iter().filter(|r| r.contains(must)).count(), 1, "{must} in {found:?}");
        }
        assert!(!found.iter().any(|r| r.contains("copia/Moment")), "{found:?}");
    }

    #[test]
    fn case_5_a_class_in_the_middle_finds_its_subclasses_each_thing_once() {
        let (_d, pan, a, b) = store();
        let found = asked(&pan, "SELECT ?m WHERE { ?m a pan:Media }");
        let want: Vec<String> = {
            let mut w = vec![format!("<{a}>"), format!("<{b}>"), format!("<{D}Video/vid00001>"), format!("<{D}Image/both0001>")];
            w.sort();
            w
        };
        assert_eq!(found, want);
        assert_eq!(asked(&pan, "SELECT ?s WHERE { ?s a subtexture:Set }"), vec![format!("<{D}ImageSet/set00001>")]);
    }

    #[test]
    fn case_6_an_unbound_property_or_class_returns_only_what_is_stored() {
        let (_d, pan, a, _b) = store();
        for q in [format!("SELECT ?p ?o WHERE {{ <{a}> ?p ?o }}"), "SELECT ?s ?c WHERE { ?s a ?c }".to_string()] {
            // A question from outside also sees the unnamed graph, which
            // holds the one statement of what the store's graph is.
            let about_the_graph = format!("<{}> | <{P}NamedGraph>", crate::config::PAN_GRAPH_IRI);
            let mut found = asked(&pan, &q);
            if q.contains("?s a ?c") {
                assert_eq!(found.iter().filter(|r| **r == about_the_graph).count(), 1, "{found:?}");
                found.retain(|r| *r != about_the_graph);
            }
            assert_eq!(found, stored(&pan, &q));
            assert!(!found.iter().any(|r| r.contains(SHARED_NAMES_NS)), "{found:?}");
        }
    }

    /// Cases 7 and 8 and the CONSTRUCT template are about what is NOT
    /// touched, read off the prepared query itself.
    fn prepared(pan: &Pan, sparql: &str) -> String {
        let mut q = spargebra::SparqlParser::new().parse_query(&format!("{}{sparql}", pan.asking_prologue())).unwrap();
        calamus::rewrite(&mut q, shared_names(), &rewrite_options()).unwrap();
        q.to_string()
    }

    #[test]
    fn case_7_a_service_block_is_passed_on_as_written() {
        let (_d, pan, ..) = store();
        let q = prepared(&pan, "SELECT ?s WHERE { ?s subtexture:title ?t . SERVICE <http://elsewhere.example/sparql> { ?s subtexture:title ?u } }");
        assert_eq!(q.matches(&format!("{SHARED_NAMES_NS}title")).count(), 1, "{q}");
        assert_eq!(q.matches(&format!("{P}title")).count(), 1, "{q}");
    }

    #[test]
    fn case_8_a_graph_that_holds_an_ontology_is_read_as_written() {
        let (_d, pan, ..) = store();
        let found = asked(&pan, "SELECT ?s ?t WHERE { GRAPH <https://subtexture.org/ontology/pan> { ?s subtexture:title ?t } }");
        assert_eq!(found.len(), 1, "{found:?}");
        assert!(found[0].contains("as declared"));
    }

    #[test]
    fn case_9_a_shared_name_inside_a_quoted_statement_is_rewritten() {
        let (_d, pan, a, _b) = store();
        let found = asked(&pan, "SELECT ?s ?t WHERE { ?r rdf:reifies <<( ?s subtexture:title ?t )>> }");
        assert_eq!(found, vec![format!("<{a}> | \"earlier\"")]);
    }

    /// A short address is written out to the full one it names, the way
    /// `pan info` reads it; strings, comments, a less-than and a query with
    /// its own BASE are left as they are.
    #[test]
    fn short_addresses_in_a_question_name_what_they_name_elsewhere() {
        let (_d, pan, a, _b) = store();
        let short = pan.addresses().bracket(&a);
        assert!(short.starts_with("<pan/Image/"), "{short}");
        let found = asked(&pan, &format!("SELECT ?t WHERE {{ VALUES ?s {{ {short} }} ?s pan:title ?t }}"));
        assert_eq!(found, vec!["\"first\"".to_string()]);
        let same = format!("{short}");
        let written = pan.expand_short_addresses(&format!(
            "# {same} in a comment\nSELECT ?x WHERE {{ ?x pan:title \"{same}\" FILTER(?a < ?b) }}"
        ));
        assert!(written.contains(&format!("# {same} in a comment")), "{written}");
        assert!(written.contains(&format!("\"{same}\"")), "{written}");
        assert!(written.contains("?a < ?b"), "{written}");
        let based = "BASE <https://example.org/> SELECT * WHERE { <pan/Image/x> ?p ?o }";
        assert_eq!(pan.expand_short_addresses(based), based);
        assert_eq!(
            pan.expand_short_addresses("SELECT * WHERE { <http://example.org/a> ?p ?o }"),
            "SELECT * WHERE { <http://example.org/a> ?p ?o }"
        );
    }

    #[test]
    fn case_10_nothing_invented_for_a_fan_out_is_in_the_answer() {
        let (_d, pan, ..) = store();
        let (columns, rows) = table(pan.ask("SELECT * WHERE { ?m a pan:Media ; pan:title ?t }", None).unwrap().0);
        assert_eq!(columns, vec!["m", "t"]);
        assert_eq!(rows.len(), 2, "{rows:?}");
    }

    #[test]
    fn exists_is_rewritten_and_a_construct_template_is_not() {
        let (_d, pan, a, _b) = store();
        let found = asked(&pan, "SELECT ?s WHERE { ?s a pan:Image FILTER EXISTS { ?s subtexture:title ?t } }");
        assert_eq!(found, vec![format!("<{a}>")]);
        let q = prepared(&pan, "CONSTRUCT { ?s subtexture:title ?t } WHERE { ?s subtexture:title ?t }");
        assert_eq!(q.matches(&format!("{SHARED_NAMES_NS}title")).count(), 1, "{q}");
    }

    #[test]
    fn a_shared_name_compared_inside_an_expression_is_reported_not_rewritten() {
        let (_d, pan, ..) = store();
        let (results, left) = pan.ask("SELECT ?s WHERE { ?s ?p ?o FILTER(?p = subtexture:title) }", None).unwrap();
        assert!(table(results).1.is_empty());
        assert_eq!(left, vec![format!("{SHARED_NAMES_NS}title")]);
    }

    /// The index drops shared names from every answer, so a stored one would
    /// be hidden. pand writes none: not for a delivered image, not for a set.
    #[test]
    fn nothing_pand_writes_uses_a_shared_name() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        pan.put(&tiny_png(1), Some("image/png")).unwrap();
        pan.put(&tiny_png(2), Some("image/png")).unwrap();
        assert!(pan.store.len().unwrap() > 0);
        for q in pan.store.iter() {
            let q = q.unwrap().to_string();
            assert!(!q.contains(SHARED_NAMES_NS), "{q}");
        }
    }

    #[test]
    fn pands_own_queries_are_not_rewritten_and_a_gone_caller_still_stops_a_question() {
        let (_d, pan, ..) = store();
        // `query` is the working path: a shared name there finds nothing.
        assert!(stored(&pan, &format!("SELECT ?s WHERE {{ ?s <{SHARED_NAMES_NS}title> ?t }}")).is_empty());
        let stop = oxigraph::sparql::CancellationToken::new();
        stop.cancel();
        let ran = pan.ask("SELECT * WHERE { ?s ?p ?o . ?a ?b ?c }", Some(stop)).and_then(|(r, _)| match r {
            QueryResults::Solutions(sols) => sols.map(|s| s.map(|_| ()).map_err(|e| anyhow!("{e}"))).collect::<Result<Vec<()>>>(),
            _ => Ok(vec![]),
        });
        assert!(ran.unwrap_err().to_string().to_lowercase().contains("cancel"));
    }
}
