//! Moving a store's addresses from one root to another.
//!
//! Every instance address and the graph name in a store begin with the
//! store's root: `https://subtexture.org/` for a store that belongs to nobody in
//! particular, `https://subtexture.org/{squad}/{user}/` for a soul's store.
//! A store written under the first root has it in every statement. This
//! module rewrites it to the second.
//!
//! What holds a full address, and so what is rewritten:
//!
//! - the oxigraph store;
//! - every `.nq` file under the store's pocket and its media folder: the
//!   record files beside each image, the set files, and the statements kept
//!   with anything in the trash.
//!
//! What does not, and is left alone: the image and video files themselves
//! (their XMP holds the short form `<pan/Image/id>`, which reads against
//! whatever root the store has), the search indexes (keyed by bare id), and
//! every `.json`, `.npy` and `.png` beside them.
//!
//! The store is never changed in place. A second store is built beside it
//! from the first with every address rewritten, checked against it, and
//! only then put in its place. The first is set aside until the second is
//! in place, then removed (per goodlux: a move leaves no copy of the store
//! behind). The steps, in order:
//!
//! 1. A marker file goes down. While it exists `Pan::open` refuses the
//!    store, so no pand can serve it half moved.
//! 2. Every `.nq` file is read and checked (nothing written yet). A file
//!    that does not parse, or an address of a shape this move does not
//!    understand, stops the move here with nothing changed.
//! 3. The new store is built and its statement count compared.
//! 4. The `.nq` files are rewritten, each one whole or not at all.
//! 5. The stores change places, the marker is removed, and the old store is
//!    removed.
//!
//! Stopped at any point, running the same move again finishes it: files
//! already rewritten are recognised and left, a half-built new store is
//! thrown away and built again.
//!
//! pand must not be running on the store: the old store is opened for
//! writing only to hold its lock, so a running pand makes the move fail at
//! once instead of racing it.

use anyhow::{anyhow, bail, Context, Result};
use oxigraph::io::{RdfFormat, RdfParser, RdfSerializer};
use oxigraph::model::{GraphName, NamedNode, NamedOrBlankNode, Quad, Term, Triple};
use oxigraph::store::Store;
use std::cell::RefCell;
use std::fs;
use std::path::PathBuf;

use crate::layout::PanLayout as Layout;

pub use crate::address::PLATFORM_ROOT;
/// Ontology addresses never carry a store's root.
const ONTOLOGY_ROOT: &str = "https://subtexture.org/ontology/";
/// The marker `Pan::open` refuses a store for.
pub const IN_PROGRESS: &str = "address-move-in-progress";
/// The store being built.
const BUILDING: &str = "oxigraph.moving";
/// The store as it was, set aside while the new one is put in place.
const KEPT: &str = "oxigraph.before-address-move";

/// What a move did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct MoveReport {
    pub from: String,
    pub to: String,
    /// Statements in the store, before and after (the same number).
    pub statements: usize,
    /// How many of them had at least one address rewritten.
    pub statements_changed: usize,
    /// `.nq` files rewritten, and those that needed nothing.
    pub files_rewritten: usize,
    pub files_unchanged: usize,
}

/// Rewrites addresses from one root to another.
#[derive(Debug, Clone)]
pub struct Mover {
    from: String,
    to: String,
}

impl Mover {
    pub fn new(from: &str, to: &str) -> Result<Self> {
        for root in [from, to] {
            if !root.starts_with(PLATFORM_ROOT) || !root.ends_with('/') {
                bail!("{root} is not a store root: it must begin with {PLATFORM_ROOT} and end with /");
            }
        }
        if from == to {
            bail!("the store's addresses already begin with {to}; there is nothing to move");
        }
        if from != PLATFORM_ROOT && to != PLATFORM_ROOT {
            bail!("a move goes between {PLATFORM_ROOT} and one store root; from {from} to {to} is two moves");
        }
        Ok(Mover { from: from.to_string(), to: to.to_string() })
    }

    /// The address `iri` becomes: `Ok(None)` when it stays as it is (an
    /// ontology address, an address outside the platform, or one already
    /// under the new root), `Err` when it sits under the old root in a shape
    /// this move does not understand.
    pub fn moved(&self, iri: &str) -> Result<Option<String>> {
        if iri.starts_with(ONTOLOGY_ROOT) || !iri.starts_with(PLATFORM_ROOT) {
            return Ok(None);
        }
        if self.to != PLATFORM_ROOT && iri.starts_with(&self.to) {
            return Ok(None);
        }
        let Some(rest) = iri.strip_prefix(&self.from) else {
            return Ok(None);
        };
        // What is left is `namespace/Class/id`: a namespace, then a class,
        // which begins with a capital. An address under the old root whose
        // second part is not a class is not one this store wrote (another
        // store's address has a user name there), and guessing would put
        // someone else's thing under this store's name. The id is taken as
        // it is, slashes and all: a real store holds links a producer wrote
        // with a path for an id, and they move like any other.
        let mut parts = rest.splitn(3, '/');
        let (ns, class, id) = (parts.next().unwrap_or(""), parts.next().unwrap_or(""), parts.next().unwrap_or(""));
        if ns.is_empty() || id.is_empty() || !class.starts_with(|c: char| c.is_ascii_uppercase()) {
            bail!("{iri} is under {} but is not namespace/Class/id", self.from);
        }
        Ok(Some(format!("{}{rest}", self.to)))
    }

    fn node(&self, n: &NamedNode, changed: &mut bool) -> Result<NamedNode> {
        match self.moved(n.as_str())? {
            Some(new) => {
                *changed = true;
                NamedNode::new(&new).map_err(|e| anyhow!("{new} is not an IRI: {e}"))
            }
            None => Ok(n.clone()),
        }
    }

    fn subject(&self, s: &NamedOrBlankNode, changed: &mut bool) -> Result<NamedOrBlankNode> {
        Ok(match s {
            NamedOrBlankNode::NamedNode(n) => self.node(n, changed)?.into(),
            other => other.clone(),
        })
    }

    fn term(&self, t: &Term, changed: &mut bool) -> Result<Term> {
        Ok(match t {
            Term::NamedNode(n) => self.node(n, changed)?.into(),
            Term::Triple(inner) => Term::Triple(Box::new(Triple::new(
                self.subject(&inner.subject, changed)?,
                self.node(&inner.predicate, changed)?,
                self.term(&inner.object, changed)?,
            ))),
            other => other.clone(),
        })
    }

    /// One statement with every address in it rewritten, and whether any was.
    pub fn quad(&self, q: &Quad) -> Result<(Quad, bool)> {
        let mut changed = false;
        let graph = match &q.graph_name {
            GraphName::NamedNode(n) => GraphName::NamedNode(self.node(n, &mut changed)?),
            other => other.clone(),
        };
        let out = Quad::new(
            self.subject(&q.subject, &mut changed)?,
            self.node(&q.predicate, &mut changed)?,
            self.term(&q.object, &mut changed)?,
            graph,
        );
        Ok((out, changed))
    }

    /// The text an `.nq` file becomes, or `None` when nothing in it changes.
    pub fn nquads(&self, text: &str) -> Result<Option<String>> {
        let mut any = false;
        let mut out = RdfSerializer::from_format(RdfFormat::NQuads).for_writer(Vec::new());
        for q in RdfParser::from_format(RdfFormat::NQuads).for_reader(text.as_bytes()) {
            let q = q.map_err(|e| anyhow!("not N-Quads: {e}"))?;
            let (moved, changed) = self.quad(&q)?;
            any |= changed;
            out.serialize_quad(moved.as_ref()).context("write statement")?;
        }
        if !any {
            return Ok(None);
        }
        Ok(Some(String::from_utf8(out.finish().context("finish N-Quads")?).context("N-Quads is UTF-8")?))
    }
}

/// Every `.nq` file the store keeps outside its oxigraph folders.
pub(crate) fn record_files(layout: &Layout) -> Result<Vec<PathBuf>> {
    let mut roots = vec![layout.pocket.clone()];
    if !layout.media_root.starts_with(&layout.pocket) {
        roots.push(layout.media_root.clone());
    }
    let mut out = Vec::new();
    let mut stack = roots;
    while let Some(dir) = stack.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("list {}", dir.display())),
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("list {}", dir.display()))?;
            let path = entry.path();
            let name = entry.file_name();
            let name = name.to_string_lossy();
            let kind = entry.file_type().with_context(|| format!("look at {}", path.display()))?;
            if kind.is_dir() {
                // The graph stores and the search indexes hold no `.nq`.
                if dir == layout.pocket && (name.starts_with("oxigraph") || name == "hnsw") {
                    continue;
                }
                stack.push(path);
            } else if kind.is_file() && name.ends_with(".nq") && !name.starts_with('.') {
                out.push(path);
            }
        }
    }
    out.sort();
    Ok(out)
}

/// The root the store's statements carry now, read off the name of its
/// graph; `None` for a store with nothing in it yet. Opening the store here
/// takes its lock, so this fails while a pand is serving it.
pub fn stored_root(layout: &Layout) -> Result<Option<String>> {
    if !layout.oxigraph_root.exists() {
        return Ok(None);
    }
    let store = Store::open(&layout.oxigraph_root).with_context(|| {
        format!("open {} (is a pand still running? it must be stopped for a move)", layout.oxigraph_root.display())
    })?;
    let mut roots = Vec::new();
    for g in store.named_graphs() {
        if let NamedOrBlankNode::NamedNode(n) = g.context("list graphs")? {
            if let Some(root) = crate::Addresses::root_of_graph_name(n.as_str()) {
                roots.push(root.to_string());
            }
        }
    }
    match roots.as_slice() {
        [] => Ok(None),
        [one] => Ok(Some(one.clone())),
        many => bail!("the store holds more than one Pan graph: {}", many.join(", ")),
    }
}

/// Move the addresses of the store at `layout` from root `from` to root
/// `to`. `say` is told what is happening, a line at a time.
pub fn move_addresses(layout: &Layout, from: &str, to: &str, say: &dyn Fn(&str)) -> Result<MoveReport> {
    let mover = Mover::new(from, to)?;
    let marker = layout.pocket.join(IN_PROGRESS);
    let live = layout.oxigraph_root.clone();
    let building = layout.pocket.join(BUILDING);
    let kept = layout.pocket.join(KEPT);

    // A move that stopped between the two renames of step 5: finish it.
    if marker.exists() && !live.exists() && kept.exists() && building.exists() {
        say("an earlier move stopped while the stores were changing places; finishing it");
        fs::rename(&building, &live).with_context(|| format!("rename {} to {}", building.display(), live.display()))?;
    }
    if kept.exists() && !marker.exists() {
        bail!(
            "{} exists: this store's addresses were moved before and the store as it was is still kept there. \
             Nothing was changed. `pand purge` removes that folder; run it first if another move is really meant.",
            kept.display()
        );
    }
    let resumed_after_swap = marker.exists() && kept.exists();

    fs::write(&marker, format!("{from}\n{to}\n")).with_context(|| format!("write {}", marker.display()))?;

    // 2. Read and check every file before anything is changed.
    let files = record_files(layout)?;
    say(&format!("{} .nq files to check", files.len()));
    let mut to_rewrite = 0usize;
    for (i, path) in files.iter().enumerate() {
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        if mover.nquads(&text).with_context(|| path.display().to_string())?.is_some() {
            to_rewrite += 1;
        }
        if (i + 1) % 100_000 == 0 {
            say(&format!("checked {} of {} files", i + 1, files.len()));
        }
    }
    say(&format!("all files read; {to_rewrite} hold an address under {from}"));

    let mut report = MoveReport { from: from.to_string(), to: to.to_string(), ..Default::default() };

    // 3. Build the new store beside the old one.
    if !resumed_after_swap {
        if building.exists() {
            fs::remove_dir_all(&building).with_context(|| format!("remove half-built {}", building.display()))?;
        }
        let old = Store::open(&live).with_context(|| {
            format!("open {} (is a pand still running? it must be stopped for a move)", live.display())
        })?;
        let total = old.len().context("count statements")?;
        say(&format!("{total} statements to copy"));
        let new = Store::open(&building).with_context(|| format!("create {}", building.display()))?;
        let changed = RefCell::new(0usize);
        let copied = RefCell::new(0usize);
        let mut loader = new.bulk_loader();
        let result: std::result::Result<(), anyhow::Error> = (|| {
            let mut batch: Vec<Quad> = Vec::with_capacity(1_000_000);
            for q in old.iter() {
                let q = q.context("read statement")?;
                let (moved, was) = mover.quad(&q)?;
                if was {
                    *changed.borrow_mut() += 1;
                }
                batch.push(moved);
                if batch.len() == 1_000_000 {
                    *copied.borrow_mut() += batch.len();
                    loader.load_quads(batch.drain(..)).context("load statements")?;
                    say(&format!("copied {} of {total} statements", copied.borrow()));
                }
            }
            *copied.borrow_mut() += batch.len();
            loader.load_quads(batch.drain(..)).context("load statements")?;
            Ok(())
        })();
        result?;
        loader.commit().context("commit the new store")?;
        new.flush().context("flush the new store")?;
        let after = new.len().context("count statements in the new store")?;
        if after != total {
            bail!(
                "the new store holds {after} statements and the old one {total}: two statements became one, \
                 so something was already stored under both roots. Nothing was put in place; {} is left for a look.",
                building.display()
            );
        }
        // No address under the old root may be left, and one graph name.
        for g in new.named_graphs() {
            let g = g.context("list graphs")?;
            if let NamedOrBlankNode::NamedNode(n) = &g {
                if mover.moved(n.as_str())?.is_some() {
                    bail!("the new store still has a graph named {n}");
                }
            }
        }
        report.statements = total;
        report.statements_changed = changed.into_inner();
        drop(new);
        drop(old);
        say(&format!("new store built and counted: {total} statements, {} rewritten", report.statements_changed));
    }

    // 4. The files, each whole or not at all.
    for (i, path) in files.iter().enumerate() {
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        match mover.nquads(&text).with_context(|| path.display().to_string())? {
            Some(new) => {
                crate::write_atomic(path, new.as_bytes())?;
                report.files_rewritten += 1;
            }
            None => report.files_unchanged += 1,
        }
        if (i + 1) % 100_000 == 0 {
            say(&format!("rewrote {} of {} files", i + 1, files.len()));
        }
    }

    // 5. Change places.
    if !resumed_after_swap {
        fs::rename(&live, &kept).with_context(|| format!("rename {} to {}", live.display(), kept.display()))?;
        fs::rename(&building, &live).with_context(|| format!("rename {} to {}", building.display(), live.display()))?;
    }
    fs::remove_file(&marker).with_context(|| format!("remove {}", marker.display()))?;
    // The new store was counted against it before the swap; the old one is
    // no longer needed.
    fs::remove_dir_all(&kept).with_context(|| format!("remove the old store at {}", kept.display()))?;
    say("done; the old store is removed");
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    const TO: &str = "https://subtexture.org/mysquad/alice/";

    fn mover() -> Mover {
        Mover::new(PLATFORM_ROOT, TO).unwrap()
    }

    #[test]
    fn an_address_takes_the_root_and_everything_else_is_left() {
        let m = mover();
        let moved = |iri: &str| m.moved(iri).unwrap();
        assert_eq!(moved("https://subtexture.org/pan/Image/abcd2345").as_deref(), Some("https://subtexture.org/mysquad/alice/pan/Image/abcd2345"));
        assert_eq!(moved("https://subtexture.org/pan/NamedGraph/pan").as_deref(), Some("https://subtexture.org/mysquad/alice/pan/NamedGraph/pan"));
        assert_eq!(
            moved("https://subtexture.org/copia/Moment/sha256:93b4").as_deref(),
            Some("https://subtexture.org/mysquad/alice/copia/Moment/sha256:93b4")
        );
        // Ontology addresses, the wider web, and what is already moved.
        assert_eq!(moved("https://subtexture.org/ontology/pan/Image"), None);
        assert_eq!(moved("http://www.w3.org/1999/02/22-rdf-syntax-ns#type"), None);
        assert_eq!(moved("https://subtexture.org/mysquad/alice/pan/Image/abcd2345"), None);
        // Under the old root and not namespace/Class/id: refused, not guessed.
        assert!(m.moved("https://subtexture.org/mysquad/bob/pan/Image/abcd2345").is_err());
        assert!(m.moved("https://subtexture.org/pan/Image").is_err());
        assert!(m.moved("https://subtexture.org/pan/image/abcd2345").is_err());
        // An id with a path in it: moved as it is.
        assert_eq!(
            moved("https://subtexture.org/copia/Outfit/PART_ONE/part_two").as_deref(),
            Some("https://subtexture.org/mysquad/alice/copia/Outfit/PART_ONE/part_two")
        );
    }

    #[test]
    fn a_move_back_takes_the_root_off_again() {
        let back = Mover::new(TO, PLATFORM_ROOT).unwrap();
        assert_eq!(
            back.moved("https://subtexture.org/mysquad/alice/pan/Image/abcd2345").unwrap().as_deref(),
            Some("https://subtexture.org/pan/Image/abcd2345")
        );
        assert_eq!(back.moved("https://subtexture.org/ontology/pan/Image").unwrap(), None);
    }

    #[test]
    fn only_a_move_between_the_platform_root_and_one_store_is_a_move() {
        assert!(Mover::new(PLATFORM_ROOT, PLATFORM_ROOT).is_err());
        assert!(Mover::new(TO, "https://subtexture.org/mysquad/bob/").is_err());
        assert!(Mover::new("https://example.org/", TO).is_err());
        assert!(Mover::new(PLATFORM_ROOT, "https://subtexture.org/mysquad/alice").is_err());
    }

    #[test]
    fn a_record_file_is_rewritten_in_every_column_and_a_second_pass_changes_nothing() {
        let m = mover();
        let before = "<https://subtexture.org/pan/Image/a> <https://subtexture.org/ontology/pan/relatedToId> <https://subtexture.org/copia/Moment/m1> <https://subtexture.org/pan/NamedGraph/pan> .\n\
                      <https://subtexture.org/pan/Image/a> <https://subtexture.org/ontology/pan/title> \"see <https://subtexture.org/pan/Image/a>\" <https://subtexture.org/pan/NamedGraph/pan> .\n";
        let after = m.nquads(before).unwrap().unwrap();
        assert_eq!(
            after,
            "<https://subtexture.org/mysquad/alice/pan/Image/a> <https://subtexture.org/ontology/pan/relatedToId> <https://subtexture.org/mysquad/alice/copia/Moment/m1> <https://subtexture.org/mysquad/alice/pan/NamedGraph/pan> .\n\
             <https://subtexture.org/mysquad/alice/pan/Image/a> <https://subtexture.org/ontology/pan/title> \"see <https://subtexture.org/pan/Image/a>\" <https://subtexture.org/mysquad/alice/pan/NamedGraph/pan> .\n"
        );
        // Text is text: an address written inside a title is not an address.
        assert_eq!(m.nquads(&after).unwrap(), None);
        assert!(m.nquads("this is not a record file").is_err());
    }

    /// A store on disk with statements, a record file, a set file and a file
    /// that holds no address at all.
    fn store_on_disk() -> (tempfile::TempDir, Layout) {
        let dir = tempfile::tempdir().unwrap();
        let layout = Layout::resolve(dir.path(), None);
        fs::create_dir_all(layout.media_root.join("image/enrichment/pose")).unwrap();
        fs::create_dir_all(layout.pocket.join("ImageSet")).unwrap();
        let data = "<https://subtexture.org/pan/Image/a> <http://www.w3.org/1999/02/22-rdf-syntax-ns#type> <https://subtexture.org/ontology/pan/Image> <https://subtexture.org/pan/NamedGraph/pan> .\n\
                    <https://subtexture.org/pan/Image/a> <https://subtexture.org/ontology/pan/relatedToId> <https://subtexture.org/copia/Moment/m1> <https://subtexture.org/pan/NamedGraph/pan> .\n\
                    <https://subtexture.org/pan/Image/a> <https://subtexture.org/ontology/pan/rating> \"4\"^^<http://www.w3.org/2001/XMLSchema#integer> <https://subtexture.org/pan/NamedGraph/pan> .\n";
        let store = Store::open(&layout.oxigraph_root).unwrap();
        store.load_from_reader(RdfParser::from_format(RdfFormat::NQuads), data.as_bytes()).unwrap();
        store.flush().unwrap();
        drop(store);
        fs::write(layout.media_root.join("image/enrichment/pose/a.pose.m.nq"), data).unwrap();
        fs::write(layout.pocket.join("ImageSet/s.nq"), data.lines().next().unwrap().to_string() + "\n").unwrap();
        fs::write(layout.media_root.join("image/enrichment/pose/a.pose.m.json"), "{\"https://subtexture.org/pan/Image/a\":1}").unwrap();
        (dir, layout)
    }

    fn quiet(_: &str) {}

    #[test]
    fn a_store_is_moved_whole_and_the_old_one_is_removed() {
        let (_dir, layout) = store_on_disk();
        let r = move_addresses(&layout, PLATFORM_ROOT, TO, &quiet).unwrap();
        assert_eq!((r.statements, r.statements_changed, r.files_rewritten, r.files_unchanged), (3, 3, 2, 0));
        assert!(!layout.pocket.join(IN_PROGRESS).exists());
        assert!(!layout.pocket.join(BUILDING).exists());
        // The store in place holds the new shape and nothing of the old.
        let store = Store::open(&layout.oxigraph_root).unwrap();
        assert_eq!(store.len().unwrap(), 3);
        for q in store.iter() {
            let q = q.unwrap().to_string();
            assert!(q.contains("https://subtexture.org/mysquad/alice/pan/NamedGraph/pan"), "{q}");
            assert!(!q.contains("<https://subtexture.org/pan/") && !q.contains("<https://subtexture.org/copia/"), "{q}");
        }
        drop(store);
        // The store as it was is gone.
        assert!(!layout.pocket.join(KEPT).exists());
        // The files moved with it; a file that is not a record file did not.
        let record = fs::read_to_string(layout.media_root.join("image/enrichment/pose/a.pose.m.nq")).unwrap();
        assert!(record.contains("/mysquad/alice/copia/Moment/m1") && !record.contains("<https://subtexture.org/pan/"));
        assert!(fs::read_to_string(layout.pocket.join("ImageSet/s.nq")).unwrap().contains("/mysquad/alice/pan/Image/a"));
        assert!(fs::read_to_string(layout.media_root.join("image/enrichment/pose/a.pose.m.json")).unwrap().contains("https://subtexture.org/pan/Image/a"));
        // A copy kept by an older move is refused, loudly.
        fs::create_dir_all(layout.pocket.join(KEPT)).unwrap();
        assert!(move_addresses(&layout, PLATFORM_ROOT, TO, &quiet).unwrap_err().to_string().contains("moved before"));
    }

    #[test]
    fn a_file_that_cannot_be_read_stops_the_move_before_anything_changes() {
        let (_dir, layout) = store_on_disk();
        let bad = layout.media_root.join("image/enrichment/pose/b.pose.m.nq");
        fs::write(&bad, "<https://subtexture.org/pan/Image/b> broken\n").unwrap();
        let err = format!("{:#}", move_addresses(&layout, PLATFORM_ROOT, TO, &quiet).unwrap_err());
        assert!(err.contains("b.pose.m.nq"), "{err}");
        // Nothing rewritten, the store untouched, and the marker left so no
        // pand opens the store until someone has looked.
        assert!(fs::read_to_string(layout.media_root.join("image/enrichment/pose/a.pose.m.nq")).unwrap().contains("<https://subtexture.org/pan/Image/a>"));
        assert!(!layout.pocket.join(KEPT).exists());
        assert!(layout.pocket.join(IN_PROGRESS).exists());
        // With the file put right, the same move runs to the end.
        fs::remove_file(&bad).unwrap();
        move_addresses(&layout, PLATFORM_ROOT, TO, &quiet).unwrap();
        assert!(!layout.pocket.join(IN_PROGRESS).exists());
    }

    #[test]
    fn a_move_stopped_after_some_files_were_rewritten_finishes_on_the_second_run() {
        let (_dir, layout) = store_on_disk();
        // As if the first run stopped in step 4: marker down, one file done.
        fs::write(layout.pocket.join(IN_PROGRESS), "x").unwrap();
        let set = layout.pocket.join("ImageSet/s.nq");
        let done = mover().nquads(&fs::read_to_string(&set).unwrap()).unwrap().unwrap();
        fs::write(&set, &done).unwrap();
        fs::create_dir_all(layout.pocket.join(BUILDING)).unwrap();
        let r = move_addresses(&layout, PLATFORM_ROOT, TO, &quiet).unwrap();
        assert_eq!((r.statements, r.files_rewritten, r.files_unchanged), (3, 1, 1));
        assert_eq!(fs::read_to_string(&set).unwrap(), done);
    }
    /// The whole way: a store pand filled before the decision, the soul's
    /// repo.yml then naming a squad and a user, the move, and pand opening
    /// what the move left.
    #[test]
    fn a_store_pand_filled_is_moved_and_opens_under_its_new_root() {
        let dir = tempfile::tempdir().unwrap();
        let soul = dir.path().join("soul");
        let root = soul.join(".pan");
        let mut img = image::RgbImage::new(2, 2);
        img.put_pixel(0, 0, image::Rgb([9, 1, 2]));
        let mut png = Vec::new();
        image::DynamicImage::ImageRgb8(img).write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png).unwrap();
        let (old_iri, statements) = {
            let pan = crate::Pan::open(&root).unwrap();
            let iri = pan.put(&png, Some("image/png")).unwrap().iri;
            pan.flush().unwrap();
            assert!(iri.starts_with("https://subtexture.org/pan/Image/"), "{iri}");
            (iri, pan.store.len().unwrap())
        };
        fs::create_dir_all(soul.join(".lex")).unwrap();
        fs::write(soul.join(".lex/repo.yml"), "name: T\nsquad: mysquad\nusername: alice\nvisibility: private\n").unwrap();
        // Until it is moved the store opens in the shape it is in, and says so.
        {
            let pan = crate::Pan::open(&root).unwrap();
            assert_eq!(pan.addresses_to_move(), Some((PLATFORM_ROOT.to_string(), TO.to_string())));
        }
        let layout = Layout::resolve(&root, None);
        assert_eq!(stored_root(&layout).unwrap().as_deref(), Some(PLATFORM_ROOT));
        let declared = crate::address::declared_at(&root).unwrap().addresses;
        move_addresses(&layout, PLATFORM_ROOT, declared.root(), &quiet).unwrap();

        let pan = crate::Pan::open(&root).unwrap();
        assert_eq!(pan.addresses().root(), TO);
        assert_eq!(pan.addresses_to_move(), None);
        let new_iri = old_iri.replace(PLATFORM_ROOT, TO);
        let id = old_iri.rsplit('/').next().unwrap();
        // The same image, found by its bare id, by its new address and by
        // the address a caller learned before the move.
        for given in [id, new_iri.as_str(), old_iri.as_str()] {
            assert_eq!(pan.subject_for(&crate::bare_id(given)).unwrap().expect("found").as_str(), new_iri, "{given}");
        }
        // Nothing in the store is under the old root, and nothing was lost.
        // The store gained only the graph's owner and visibility, in the
        // unnamed graph beside what the graph is.
        let mut in_the_unnamed_graph = 0;
        for q in pan.store.iter() {
            let q = q.unwrap();
            let text = q.to_string();
            assert!(!text.contains("<https://subtexture.org/pan/"), "{text}");
            if q.graph_name == GraphName::DefaultGraph {
                in_the_unnamed_graph += 1;
            }
        }
        assert_eq!(in_the_unnamed_graph, 3, "type, owner and visibility of the graph");
        assert_eq!(pan.store.len().unwrap(), statements + 2);
    }
}
