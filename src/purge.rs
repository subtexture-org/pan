//! Purging: removing for good what a store no longer holds, so that no
//! trace of it is left anywhere under the store's folder.
//!
//! A delete moves an object to the trash and takes it out of the graph and
//! the search indexes, but the storage underneath keeps more than it shows:
//! the graph's database keeps removed statements in its files until it
//! compacts them, an index only marks a removed vector dead and folds the
//! old file into the next, and the trash holds everything for a month. A
//! store that is to be published needs more than that. Every purge:
//!
//! 1. removes the whole trash folder, whatever is in it, notes or not;
//! 2. removes anything else in `_ignore/` that Pan does not use (the copy a
//!    move of addresses keeps, a half-built graph);
//! 3. writes every search index again from scratch, a journal-only one
//!    included, holding only the vectors kept, with an empty journal;
//! 4. copies every statement it keeps into a new graph database and puts it
//!    in place of the old one, which is removed: the new database never held
//!    what was taken out;
//! 5. checks: every statement in the new graph, and every byte of every file
//!    left under the store, is searched for the ids, addresses and image
//!    hashes of everything removed, and any file the size of one that was
//!    deleted is compared by its sha256. The purge fails loudly when anything
//!    is found.
//!
//! A purge of rejected media first takes each object marked
//! `pan:isRejected true` out with the rest: every file the graph names for
//! it and every other file under the store whose name carries one of its
//! ids, its statements and any statement pointing at it, and its vectors.
//! Other media that pointed at it have their XMP written again from the
//! graph, as their files carry the link too.
//!
//! The graph's own files are compressed, so they are checked statement by
//! statement rather than byte by byte. A vector cannot be searched for, so
//! the indexes are trusted to the rewrite: each is a new file holding only
//! the vectors kept.
//!
//! A purge runs only while pand is stopped. It does not reach outside the
//! store's folder: pand's log, other stores holding copies, and the disk's
//! own free space and snapshots are not touched.

use crate::layout::PanLayout;
use crate::{bare_id, Pan};
use aho_corasick::AhoCorasick;
use anyhow::{bail, Context, Result};
use oxigraph::model::{NamedNode, Quad, Term};
use oxigraph::sparql::QueryResults;
use oxigraph::store::Store;
use sha2::{Digest, Sha256};
use std::collections::{HashMap, HashSet};
use std::fs;
use std::io::Read;
use std::path::{Path, PathBuf};

/// The new graph is built here, beside the live one.
const BUILDING: &str = "oxigraph.purge-building";
/// The old graph waits here for the moment between the two renames.
const OLD: &str = "oxigraph.purge-old";

/// Extensions whose files are read as text when checked, so a bare id is
/// looked for as well as the longer forms.
const TEXT_EXTENSIONS: &[&str] = &["nq", "json", "yml", "yaml", "txt", "md", "ttl", "xml", "csv", "journal"];

/// Everything a purge would remove, worked out before anything is touched.
#[derive(Debug, Clone, Default)]
pub struct PurgePlan {
    /// The media to purge, bare ids.
    pub ids: Vec<String>,
    /// The ids of their Face records, which key face vectors.
    pub face_ids: Vec<String>,
    /// Every node that belongs to them: the media, thumbnails, references
    /// and records.
    pub nodes: Vec<String>,
    /// Their `pan:imageSha256Hash` values.
    pub hashes: Vec<String>,
    /// Every statement to leave behind: their own and those pointing at them.
    pub statements: Vec<Quad>,
    /// How many of `statements` belong to something else and point at them.
    pub incoming: usize,
    /// Other media that point at them, bare ids. Their files carry the link
    /// in their XMP and are written again from the graph.
    pub pointing: Vec<String>,
    /// Every file to delete, absolute.
    pub files: Vec<PathBuf>,
    /// How many of `files` the graph does not name.
    pub stray: usize,
    pub bytes: u64,
    /// Vectors of theirs across the indexes.
    pub vectors: usize,
    /// Every index the store has; each is written again.
    pub indexes: Vec<String>,
    /// Every entry in the trash, readable or not; the whole trash folder is
    /// removed.
    pub trash: Vec<PathBuf>,
    /// Ids of what the trash holds (the media and the keys of their vectors),
    /// looked for by the check and kept out of the rewritten indexes.
    pub trashed: Vec<String>,
    pub trash_bytes: u64,
    /// Entries in `_ignore/` Pan does not use, removed whole.
    pub leftovers: Vec<PathBuf>,
    pub leftover_bytes: u64,
}

/// What a purge did.
#[derive(Debug, Clone, Default)]
pub struct PurgeReport {
    pub purged: usize,
    pub files: usize,
    pub bytes: u64,
    pub statements_before: usize,
    pub statements_after: usize,
    /// (index, vectors kept) for every index written again.
    pub indexes: Vec<(String, usize)>,
    pub trash: usize,
    pub leftovers: usize,
    pub check: TraceCheck,
}

/// What the check after a purge read, and what it found.
#[derive(Debug, Clone, Default)]
pub struct TraceCheck {
    pub statements: usize,
    pub files: usize,
    pub bytes: u64,
    /// Each place a trace was found, in words. Empty is the only pass.
    pub found: Vec<String>,
}

fn size_of(path: &Path) -> u64 {
    if path.is_dir() {
        files_under(path).iter().filter_map(|f| fs::metadata(f).ok()).map(|m| m.len()).sum()
    } else {
        fs::metadata(path).map(|m| m.len()).unwrap_or(0)
    }
}

/// Every file under `dir`, links not followed.
fn files_under(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut todo = vec![dir.to_path_buf()];
    while let Some(d) = todo.pop() {
        let Ok(rd) = fs::read_dir(&d) else { continue };
        for e in rd.filter_map(|e| e.ok()) {
            let Ok(kind) = e.file_type() else { continue };
            if kind.is_dir() {
                todo.push(e.path());
            } else if kind.is_file() {
                out.push(e.path());
            }
        }
    }
    out.sort();
    out
}

fn is_id_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
}

/// Whether `id` occurs in `text` standing alone: not inside a longer run of
/// letters and digits.
fn holds_id(text: &[u8], id: &[u8]) -> bool {
    if id.is_empty() || text.len() < id.len() {
        return false;
    }
    let mut at = 0;
    while let Some(i) = text[at..].windows(id.len()).position(|w| w == id) {
        let start = at + i;
        let end = start + id.len();
        let before = start == 0 || !is_id_char(text[start - 1]);
        let after = end == text.len() || !is_id_char(text[end]);
        if before && after {
            return true;
        }
        at = start + 1;
        if at + id.len() > text.len() {
            break;
        }
    }
    false
}

/// What the check looks for.
struct Traces {
    /// Safe to look for in any bytes: full addresses, the same addresses
    /// after the store's root, and image hashes.
    long: Vec<String>,
    long_matcher: AhoCorasick,
    /// Bare ids, looked for in names and in text, standing alone.
    ids: Vec<String>,
    ids_matcher: AhoCorasick,
}

impl Traces {
    fn new(plan: &PurgePlan, root: &str) -> Result<Self> {
        let mut long: Vec<String> = Vec::new();
        for iri in &plan.nodes {
            long.push(iri.clone());
            if let Some(tail) = iri.strip_prefix(root).filter(|t| t.len() > 8) {
                long.push(tail.to_string());
            }
        }
        long.extend(plan.hashes.iter().cloned());
        long.sort();
        long.dedup();
        let mut ids: Vec<String> =
            plan.ids.iter().chain(plan.face_ids.iter()).chain(plan.trashed.iter()).cloned().collect();
        ids.sort();
        ids.dedup();
        Ok(Self {
            long_matcher: AhoCorasick::new(&long).context("build the trace matcher")?,
            long,
            ids_matcher: AhoCorasick::new(&ids).context("build the id matcher")?,
            ids,
        })
    }

    /// The first trace in `text`, if any. Bare ids only when `with_ids`.
    fn in_bytes(&self, text: &[u8], with_ids: bool) -> Option<String> {
        if let Some(m) = self.long_matcher.find(text) {
            return Some(self.long[m.pattern().as_usize()].clone());
        }
        if with_ids {
            for m in self.ids_matcher.find_overlapping_iter(text) {
                let id = &self.ids[m.pattern().as_usize()];
                let (s, e) = (m.start(), m.end());
                let before = s == 0 || !is_id_char(text[s - 1]);
                let after = e == text.len() || !is_id_char(text[e]);
                if before && after {
                    return Some(id.clone());
                }
            }
        }
        None
    }

    /// The first trace in the file's name, if any.
    fn in_name(&self, path: &Path) -> Option<String> {
        let name = path.file_name()?.to_string_lossy();
        self.ids.iter().find(|id| holds_id(name.as_bytes(), id.as_bytes())).cloned()
    }
}

impl Pan {
    /// What purging every media object marked `pan:isRejected true` would
    /// remove. Nothing is changed.
    pub fn purge_plan_rejected(&self) -> Result<PurgePlan> {
        let q = "SELECT DISTINCT ?m WHERE { ?m pan:isRejected ?r . FILTER(STR(?r) = \"true\") }";
        let mut ids = Vec::new();
        if let QueryResults::Solutions(sols) = self.query(q)? {
            for s in sols {
                if let Some(Term::NamedNode(n)) = s?.get("m") {
                    ids.push(bare_id(n.as_str()));
                }
            }
        }
        ids.sort();
        self.purge_plan(&ids)
    }

    /// What purging these media objects would remove, with the cleanup every
    /// purge does (the trash, the leftovers, the graph and the indexes
    /// written again). With no ids it is the cleanup alone. Nothing is
    /// changed.
    pub fn purge_plan(&self, ids: &[String]) -> Result<PurgePlan> {
        let mut plan = PurgePlan { ids: ids.to_vec(), ..Default::default() };
        let mut own: Vec<Quad> = Vec::new();
        let mut nodes: HashSet<NamedNode> = HashSet::new();
        let mut rel_files: Vec<String> = Vec::new();
        let hash = crate::pan_iri("imageSha256Hash");
        for id in ids {
            let (note, belongings) = self.plan(id, None, None)?;
            plan.vectors += note.vectors.len();
            rel_files.extend(note.files);
            plan.face_ids.extend(belongings.face_ids.iter().cloned());
            nodes.extend(belongings.nodes.iter().cloned());
            for q in &belongings.statements {
                if q.predicate == hash {
                    if let Term::Literal(l) = &q.object {
                        plan.hashes.push(l.value().to_string());
                    }
                }
            }
            own.extend(belongings.statements);
        }
        // What points at them from outside.
        let mut seen: HashSet<Quad> = own.iter().cloned().collect();
        for n in &nodes {
            for q in self.store.quads_for_pattern(None, None, Some(n.as_ref().into()), None) {
                let q = q.context("read statements pointing at a purged node")?;
                if seen.insert(q.clone()) {
                    plan.incoming += 1;
                    if let oxigraph::model::NamedOrBlankNode::NamedNode(s) = &q.subject {
                        if ["/pan/Image/", "/pan/Video/"].iter().any(|c| s.as_str().contains(c)) {
                            plan.pointing.push(bare_id(s.as_str()));
                        }
                    }
                    own.push(q);
                }
            }
        }
        plan.statements = own;
        plan.pointing.sort();
        plan.pointing.dedup();
        let mut node_iris: Vec<String> = nodes.iter().map(|n| n.as_str().to_string()).collect();
        node_iris.sort();
        plan.nodes = node_iris;
        plan.hashes.sort();
        plan.hashes.dedup();
        plan.face_ids.sort();
        plan.face_ids.dedup();

        // Pocket entries Pan does not use.
        let mut known: HashSet<String> = [
            PanLayout::OXIGRAPH_SUBDIR,
            PanLayout::HNSW_SUBDIR,
            PanLayout::MEDIA_SUBDIR,
            "trash",
        ]
        .iter()
        .map(|s| s.to_string())
        .collect();
        known.extend(crate::imageset::SET_KINDS.iter().map(|k| k.class.to_string()));
        if let Ok(rd) = fs::read_dir(&self.layout.pocket) {
            for e in rd.filter_map(|e| e.ok()) {
                if !known.contains(&e.file_name().to_string_lossy().to_string()) {
                    plan.leftovers.push(e.path());
                }
            }
        }
        plan.leftovers.sort();
        plan.leftover_bytes = plan.leftovers.iter().map(|p| size_of(p)).sum();
        // The trash, read entry by entry without trusting its notes: a folder
        // with no note, or a stray file, is in it all the same. What can be
        // read of each says what to look for afterwards.
        if let Ok(rd) = fs::read_dir(self.trash_root()) {
            for e in rd.filter_map(|e| e.ok()) {
                let path = e.path();
                let name = e.file_name().to_string_lossy().to_string();
                if crate::validate_pan_id(&name).is_ok() {
                    plan.trashed.push(name);
                }
                if let Ok(text) = fs::read_to_string(path.join("statements.nq")) {
                    let quads = oxigraph::io::RdfParser::from_format(oxigraph::io::RdfFormat::NQuads)
                        .for_reader(text.as_bytes())
                        .filter_map(|q| q.ok());
                    for q in quads {
                        if let oxigraph::model::NamedOrBlankNode::NamedNode(n) = &q.subject {
                            plan.nodes.push(n.as_str().to_string());
                        }
                        if q.predicate == hash {
                            if let Term::Literal(l) = &q.object {
                                plan.hashes.push(l.value().to_string());
                            }
                        }
                    }
                }
                if let Ok(note) = fs::read_to_string(path.join("trashed.json")) {
                    if let Ok(t) = serde_json::from_str::<crate::trash::Trashed>(&note) {
                        plan.trashed.extend(t.vectors.into_iter().map(|v| v.key));
                    }
                }
                plan.trash.push(path);
            }
        }
        plan.trash.sort();
        plan.trash_bytes = plan.trash.iter().map(|p| size_of(p)).sum();
        plan.trashed.sort();
        plan.trashed.dedup();
        plan.nodes.sort();
        plan.nodes.dedup();
        plan.hashes.sort();
        plan.hashes.dedup();

        // Files: those the graph names, then any other under the store or
        // its media whose name carries one of the ids.
        let mut files: Vec<PathBuf> = rel_files.iter().map(|r| self.layout.abs(r)).filter(|p| p.is_file()).collect();
        let named: HashSet<PathBuf> = files.iter().cloned().collect();
        let traces = Traces::new(&plan, self.addresses().root())?;
        let skip: Vec<PathBuf> = [self.layout.oxigraph_root.clone(), self.trash_root()]
            .into_iter()
            .chain(plan.leftovers.iter().cloned())
            .collect();
        for f in self.files_to_check() {
            if skip.iter().any(|s| f.starts_with(s)) || named.contains(&f) {
                continue;
            }
            if traces.in_name(&f).is_some() {
                files.push(f);
                plan.stray += 1;
            }
        }
        files.sort();
        files.dedup();
        plan.bytes = files.iter().filter_map(|f| fs::metadata(f).ok()).map(|m| m.len()).sum();
        plan.files = files;
        let mut indexes: Vec<String> = self.index_stats().into_iter().map(|(n, _)| n).collect();
        if let Ok(rd) = fs::read_dir(&self.layout.hnsw_root) {
            indexes.extend(rd.filter_map(|e| e.ok()).filter(|e| e.path().is_dir()).map(|e| e.file_name().to_string_lossy().to_string()));
        }
        indexes.sort();
        indexes.dedup();
        plan.indexes = indexes;
        Ok(plan)
    }

    /// Every file under the store's folder, and under its media root when
    /// that lies elsewhere.
    fn files_to_check(&self) -> Vec<PathBuf> {
        let mut all = files_under(&self.layout.root);
        if !self.layout.media_root.starts_with(&self.layout.root) {
            all.extend(files_under(&self.layout.media_root));
        }
        all
    }
}

/// Carry out `plan` on the store `pan` has open. `reopen` opens the store
/// again once its graph has been replaced. See the module text.
pub fn purge(pan: Pan, plan: &PurgePlan, reopen: &dyn Fn() -> Result<Pan>, say: &dyn Fn(&str)) -> Result<PurgeReport> {
    let layout = pan.layout.clone();
    let root = pan.addresses().root().to_string();
    let mut report = PurgeReport { purged: plan.ids.len(), ..Default::default() };

    // sha256 of each file about to go, by size, so a copy left under
    // another name is found by the check.
    let mut digests: HashMap<u64, HashSet<[u8; 32]>> = HashMap::new();
    for f in &plan.files {
        let len = fs::metadata(f).map(|m| m.len()).unwrap_or(0);
        digests.entry(len).or_default().insert(file_sha256(f)?);
    }

    // 1. Files.
    for f in &plan.files {
        if let Ok(meta) = fs::metadata(f) {
            fs::remove_file(f).with_context(|| format!("remove {}", f.display()))?;
            report.files += 1;
            report.bytes += meta.len();
        }
    }
    say(&format!("removed {} files", report.files));
    // 2. The whole trash folder, and the leftovers.
    let trash = pan.trash_root();
    if trash.exists() {
        fs::remove_dir_all(&trash).with_context(|| format!("remove {}", trash.display()))?;
    }
    for p in &plan.leftovers {
        if p.is_dir() {
            fs::remove_dir_all(p).with_context(|| format!("remove {}", p.display()))?;
        } else if p.exists() {
            fs::remove_file(p).with_context(|| format!("remove {}", p.display()))?;
        }
    }
    report.trash = plan.trash.len();
    report.leftovers = plan.leftovers.len();
    say(&format!("emptied the trash ({} items) and removed {} leftovers", plan.trash.len(), plan.leftovers.len()));

    // 3. The indexes.
    let without: HashSet<String> =
        plan.ids.iter().chain(plan.face_ids.iter()).chain(plan.trashed.iter()).cloned().collect();
    for name in &plan.indexes {
        let kept = pan.compact_index(name, &without)?;
        say(&format!("index {name}: written again with {kept} vectors"));
        report.indexes.push((name.clone(), kept));
    }

    // 4. The graph.
    drop(pan);
    let (before, after) = rewrite_graph(&layout, &plan.statements, say)?;
    report.statements_before = before;
    report.statements_after = after;

    // 5. Media that pointed at purged media carry the link in their XMP too.
    let pan = reopen()?;
    for id in &plan.pointing {
        pan.restamp(id).with_context(|| format!("write {id}'s XMP again without its link to purged media"))?;
    }
    if !plan.pointing.is_empty() {
        say(&format!("wrote the XMP of {} media that pointed at the purged ones again", plan.pointing.len()));
    }

    // 6. The check.
    report.check = check_traces(&pan, plan, &root, &digests, say)?;
    if !report.check.found.is_empty() {
        let shown: Vec<&str> = report.check.found.iter().take(20).map(String::as_str).collect();
        bail!(
            "the purge ran, but {} traces of the purged media are still in the store:\n  {}",
            report.check.found.len(),
            shown.join("\n  ")
        );
    }
    Ok(report)
}

fn file_sha256(path: &Path) -> Result<[u8; 32]> {
    let mut f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
    let mut h = Sha256::new();
    let mut buf = vec![0u8; 1 << 20];
    loop {
        let n = f.read(&mut buf).with_context(|| format!("read {}", path.display()))?;
        if n == 0 {
            break;
        }
        h.update(&buf[..n]);
    }
    Ok(h.finalize().into())
}

/// Copy every statement but `without` into a new database and put it in
/// place of the old one, which is removed. Answers the count before and
/// after.
fn rewrite_graph(layout: &PanLayout, without: &[Quad], say: &dyn Fn(&str)) -> Result<(usize, usize)> {
    let live = &layout.oxigraph_root;
    let building = layout.pocket.join(BUILDING);
    let old = layout.pocket.join(OLD);
    for leftover in [&building, &old] {
        if leftover.exists() {
            fs::remove_dir_all(leftover).with_context(|| format!("remove {}", leftover.display()))?;
        }
    }
    let skip: HashSet<&Quad> = without.iter().collect();
    let (before, after) = {
        let src = Store::open(live).with_context(|| format!("open {}", live.display()))?;
        let before = src.len().context("count statements")?;
        let dst = Store::open(&building).with_context(|| format!("create {}", building.display()))?;
        let mut loader = dst.bulk_loader();
        let mut batch: Vec<Quad> = Vec::with_capacity(100_000);
        let mut dropped = 0usize;
        for q in src.iter() {
            let q = q.context("read statement")?;
            if skip.contains(&q) {
                dropped += 1;
                continue;
            }
            batch.push(q);
            if batch.len() == 100_000 {
                loader.load_quads(batch.drain(..)).context("load statements")?;
            }
        }
        loader.load_quads(batch.drain(..)).context("load statements")?;
        loader.commit().context("commit the new graph")?;
        dst.flush().context("flush the new graph")?;
        let after = dst.len().context("count statements in the new graph")?;
        if after + dropped != before {
            bail!(
                "the new graph holds {after} statements, the old {before} and {dropped} were left out; \
                 the counts do not add up, so nothing was put in place. {} is left for a look.",
                building.display()
            );
        }
        (before, after)
    };
    fs::rename(live, &old).with_context(|| format!("move {} aside", live.display()))?;
    fs::rename(&building, live).with_context(|| format!("put the new graph in place at {}", live.display()))?;
    fs::remove_dir_all(&old).with_context(|| format!("remove the old graph at {}", old.display()))?;
    say(&format!("graph written again: {before} statements before, {after} after"));
    Ok((before, after))
}

/// Look for any trace of the plan's media in the store `pan` has open.
fn check_traces(
    pan: &Pan,
    plan: &PurgePlan,
    root: &str,
    digests: &HashMap<u64, HashSet<[u8; 32]>>,
    say: &dyn Fn(&str),
) -> Result<TraceCheck> {
    let traces = Traces::new(plan, root)?;
    let mut check = TraceCheck::default();
    // The graph, statement by statement.
    for q in pan.store.iter() {
        let q = q.context("read statement")?;
        check.statements += 1;
        let terms = [q.subject.to_string(), q.predicate.to_string(), q.object.to_string(), q.graph_name.to_string()];
        for t in &terms {
            if let Some(hit) = traces.in_bytes(t.as_bytes(), true) {
                check.found.push(format!("graph: {hit} in {q}"));
                break;
            }
        }
    }
    say(&format!("checked {} statements", check.statements));
    // Every file, byte by byte, except the graph's own.
    let files = pan.files_to_check();
    let total = files.len();
    let mut buf = Vec::new();
    for (n, f) in files.iter().enumerate() {
        if f.starts_with(&pan.layout.oxigraph_root) {
            continue;
        }
        check.files += 1;
        if let Some(hit) = traces.in_name(f) {
            check.found.push(format!("file name: {hit} in {}", f.display()));
        }
        let ext = f.extension().map(|e| e.to_string_lossy().to_lowercase()).unwrap_or_default();
        let with_ids = ext.is_empty() || TEXT_EXTENSIONS.contains(&ext.as_str());
        buf.clear();
        fs::File::open(f)
            .and_then(|mut h| h.read_to_end(&mut buf))
            .with_context(|| format!("read {}", f.display()))?;
        check.bytes += buf.len() as u64;
        if let Some(hit) = traces.in_bytes(&buf, with_ids) {
            check.found.push(format!("contents: {hit} in {}", f.display()));
        }
        if let Some(sums) = digests.get(&(buf.len() as u64)) {
            let sum: [u8; 32] = Sha256::digest(&buf).into();
            if sums.contains(&sum) {
                check.found.push(format!("a copy of a purged file: {}", f.display()));
            }
        }
        if (n + 1) % 5000 == 0 {
            say(&format!("checked {} of {total} files ({:.1} GB)", n + 1, check.bytes as f64 / 1e9));
        }
    }
    say(&format!("checked {} files ({:.1} GB)", check.files, check.bytes as f64 / 1e9));
    Ok(check)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_id_counts_only_standing_alone() {
        assert!(holds_id(b"20261224-091049-abcd2345.jpg", b"abcd2345"));
        assert!(holds_id(b"x.face.buffalo-l.abcd2345.npy", b"abcd2345"));
        assert!(!holds_id(b"zabcd2345", b"abcd2345"));
        assert!(!holds_id(b"abcd23456", b"abcd2345"));
        assert!(!holds_id(b"abcd", b"abcd2345"));
    }
}
