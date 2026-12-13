//! Renaming one of Pan's own properties in a store that already holds data.
//!
//! A property has one name. When pan.ttl gives a property a new name, the
//! data written under the old one is rewritten to the new one, everywhere it
//! is kept, and nothing reads the old name afterwards. The first use is
//! `pan:model` becoming `pan:enrichmentModel`: "model" alone also means the
//! model that speaks, elsewhere in the stack.
//!
//! What holds a property's name, and so what is rewritten:
//!
//! - every `.nq` file under the store's pocket and its media folder: the
//!   record files beside each image, the set files, and the statements kept
//!   with anything in the trash;
//! - the XMP inside every image and video the graph names, and inside every
//!   media file waiting in the trash;
//! - the oxigraph store.
//!
//! In that order, the store last. `Pan::open` refuses a store that still
//! holds a statement under a retired name ([`RETIRED`]), so a rename that
//! was stopped part way leaves a store that will not open, and running the
//! same rename again finishes it: a file already rewritten holds nothing to
//! change and is left alone.
//!
//! Nothing but the name changes. A media file's pixels, its other chunks and
//! every other line of its XMP stay as they were, and `pan:updatedDate` does
//! not move: nothing about the picture changed.
//!
//! pand must not be running: the store is opened here and holds its lock.

use anyhow::{anyhow, bail, Context, Result};
use oxigraph::io::{RdfFormat, RdfParser, RdfSerializer};
use oxigraph::model::{NamedNode, Quad, Term};
use oxigraph::store::Store;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};

use crate::layout::PanLayout as Layout;
use crate::{pan_iri, PAN_NS};

/// Names a Pan property used to have and what each is called now. A store
/// holding a statement under the first of a pair is not opened.
pub const RETIRED: &[(&str, &str)] = &[("model", "enrichmentModel")];

/// What a rename did.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct RenameReport {
    /// Statements in the store that took the new name.
    pub statements: usize,
    /// `.nq` files rewritten, of how many were looked at.
    pub record_files: usize,
    pub record_files_seen: usize,
    /// Media files whose XMP was rewritten, of how many were looked at.
    pub media_files: usize,
    pub media_files_seen: usize,
}

/// A property's local name: letters and digits, a letter first.
fn check_local(local: &str) -> Result<()> {
    let ok = local.chars().next().is_some_and(|c| c.is_ascii_alphabetic())
        && local.chars().all(|c| c.is_ascii_alphanumeric());
    if !ok {
        bail!("{local} is not a property name: letters and digits only, a letter first (for pan:model, write model)");
    }
    Ok(())
}

/// The first retired name `store` still holds a statement under, with the
/// name it has now.
pub fn retired_name_in(store: &Store) -> Result<Option<(&'static str, &'static str)>> {
    for (old, new) in RETIRED {
        let p = pan_iri(old);
        if let Some(q) = store.quads_for_pattern(None, Some(p.as_ref()), None, None).next() {
            q.context("look for a retired property")?;
            return Ok(Some((old, new)));
        }
    }
    Ok(None)
}

/// The text an `.nq` file becomes with every statement of `from` given the
/// predicate `to`, or `None` when it holds no such statement.
pub fn nquads(text: &str, from: &NamedNode, to: &NamedNode) -> Result<Option<String>> {
    // A file that does not even hold the name is not parsed.
    if !text.contains(from.as_str()) {
        return Ok(None);
    }
    let mut any = false;
    let mut out = RdfSerializer::from_format(RdfFormat::NQuads).for_writer(Vec::new());
    for q in RdfParser::from_format(RdfFormat::NQuads).for_reader(text.as_bytes()) {
        let mut q = q.map_err(|e| anyhow!("not N-Quads: {e}"))?;
        if q.predicate == *from {
            q.predicate = to.clone();
            any = true;
        }
        out.serialize_quad(q.as_ref()).context("write statement")?;
    }
    if !any {
        return Ok(None);
    }
    Ok(Some(String::from_utf8(out.finish().context("finish N-Quads")?).context("N-Quads is UTF-8")?))
}

/// An XMP packet with the property renamed, or `None` when it does not hold
/// it. XMP writes a property as an element (`<pan:model>…</pan:model>`) or
/// as an attribute (`pan:model="…"`); both are covered. A `<` inside a value
/// is always written `&lt;`, so the element forms match nothing but elements.
pub fn packet(text: &str, from: &str, to: &str) -> Option<String> {
    let pairs = [
        (format!("<pan:{from}>"), format!("<pan:{to}>")),
        (format!("</pan:{from}>"), format!("</pan:{to}>")),
        (format!("<pan:{from} "), format!("<pan:{to} ")),
        (format!("<pan:{from}/>"), format!("<pan:{to}/>")),
        (format!(" pan:{from}=\""), format!(" pan:{to}=\"")),
    ];
    if !pairs.iter().any(|(old, _)| text.contains(old.as_str())) {
        return None;
    }
    let mut out = text.to_string();
    for (old, new) in &pairs {
        out = out.replace(old.as_str(), new);
    }
    Some(out)
}

/// Rename the property in one media file's XMP. True when the file was
/// rewritten; false when it holds no such property, has no XMP, or is not a
/// kind of file Pan writes XMP into.
pub fn media_file(path: &Path, from: &str, to: &str) -> Result<bool> {
    let head = {
        let mut f = fs::File::open(path).with_context(|| format!("open {}", path.display()))?;
        let mut h = [0u8; 12];
        let n = std::io::Read::read(&mut f, &mut h)?;
        h[..n].to_vec()
    };
    if crate::video::sniff(&head).is_some() {
        let mut f = fs::File::open(path)?;
        let (existing, _) =
            crate::video::xmp_in(&mut f).with_context(|| format!("read the XMP box in {}", path.display()))?;
        let Some(new) = existing.as_deref().and_then(|t| packet(t, from, to)) else {
            return Ok(false);
        };
        crate::video::write_xmp_in_place(path, &new).with_context(|| format!("write {}", path.display()))?;
        return Ok(true);
    }
    if !crate::xmp::is_png(&head) {
        return Ok(false);
    }
    let bytes = fs::read(path).with_context(|| format!("read {}", path.display()))?;
    let existing = crate::xmp::read_xmp_packet_from_bytes(&bytes)
        .with_context(|| format!("read the XMP in {}", path.display()))?;
    let Some(new) = existing.as_deref().and_then(|t| packet(t, from, to)) else {
        return Ok(false);
    };
    let written = crate::xmp::write_packet_into_png_bytes(&bytes, &new)?;
    crate::write_atomic(path, &written).with_context(|| format!("write {}", path.display()))?;
    Ok(true)
}

/// Every file under `dir`, however deep.
fn files_under(dir: &Path) -> Result<Vec<PathBuf>> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let entries = match fs::read_dir(&d) {
            Ok(e) => e,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => continue,
            Err(e) => return Err(e).with_context(|| format!("list {}", d.display())),
        };
        for entry in entries {
            let entry = entry.with_context(|| format!("list {}", d.display()))?;
            let kind = entry.file_type().with_context(|| format!("look at {}", entry.path().display()))?;
            if kind.is_dir() {
                stack.push(entry.path());
            } else if kind.is_file() {
                out.push(entry.path());
            }
        }
    }
    Ok(out)
}

/// Run `work` over every path on eight threads. Returns how many answered
/// true. The first failure stops the rest and is returned.
fn over_files(
    paths: &[PathBuf],
    what: &str,
    say: &(dyn Fn(&str) + Sync),
    work: &(dyn Fn(&Path) -> Result<bool> + Sync),
) -> Result<usize> {
    let next = AtomicUsize::new(0);
    let changed = AtomicUsize::new(0);
    let failed: std::sync::Mutex<Option<anyhow::Error>> = std::sync::Mutex::new(None);
    std::thread::scope(|scope| {
        for _ in 0..8 {
            scope.spawn(|| loop {
                if failed.lock().map(|f| f.is_some()).unwrap_or(true) {
                    return;
                }
                let i = next.fetch_add(1, Ordering::Relaxed);
                let Some(path) = paths.get(i) else { return };
                match work(path) {
                    Ok(true) => {
                        changed.fetch_add(1, Ordering::Relaxed);
                    }
                    Ok(false) => {}
                    Err(e) => {
                        if let Ok(mut f) = failed.lock() {
                            f.get_or_insert(e);
                        }
                        return;
                    }
                }
                if (i + 1) % 20_000 == 0 {
                    say(&format!("{} of {} {what} looked at", i + 1, paths.len()));
                }
            });
        }
    });
    if let Some(e) = failed.into_inner().unwrap_or(None) {
        return Err(e);
    }
    Ok(changed.into_inner())
}

/// Rename `pan:{from}` to `pan:{to}` in the store at `layout`: the record
/// files, the media files' XMP, then the graph. `say` is told what is
/// happening, a line at a time.
pub fn rename_property(layout: &Layout, from: &str, to: &str, say: &(dyn Fn(&str) + Sync)) -> Result<RenameReport> {
    check_local(from)?;
    check_local(to)?;
    if from == to {
        bail!("the two names are the same: {from}");
    }
    let from_p = pan_iri(from);
    let to_p = pan_iri(to);
    let store = Store::open(&layout.oxigraph_root).with_context(|| {
        format!("open {} (is a pand still running? it must be stopped for a rename)", layout.oxigraph_root.display())
    })?;
    let mut report = RenameReport::default();

    // 1. The record files.
    let records = crate::migrate::record_files(layout)?;
    report.record_files_seen = records.len();
    say(&format!("{} .nq files to look at", records.len()));
    report.record_files = over_files(&records, ".nq files", say, &|path| {
        let text = fs::read_to_string(path).with_context(|| format!("read {}", path.display()))?;
        match nquads(&text, &from_p, &to_p).with_context(|| path.display().to_string())? {
            Some(new) => {
                crate::write_atomic(path, new.as_bytes())?;
                Ok(true)
            }
            None => Ok(false),
        }
    })?;
    say(&format!("{} .nq files rewritten", report.record_files));

    // 2. The media files: every one the graph names, and what is in the trash.
    let media_path = pan_iri("mediaPath");
    let mut media: Vec<PathBuf> = Vec::new();
    for q in store.quads_for_pattern(None, Some(media_path.as_ref()), None, None) {
        if let Term::Literal(l) = q.context("list media")?.object {
            media.push(layout.abs(l.value()));
        }
    }
    media.extend(files_under(&layout.pocket.join("trash"))?.into_iter().filter(|p| {
        p.components().any(|c| c.as_os_str() == "files")
    }));
    media.sort();
    media.dedup();
    report.media_files_seen = media.len();
    say(&format!("{} media files to look at", media.len()));
    report.media_files = over_files(&media, "media files", say, &|path| {
        if !path.exists() {
            // The graph names a file that is not there. That is a fault of
            // its own, older than this rename, and not one to stop for.
            return Ok(false);
        }
        media_file(path, from, to)
    })?;
    say(&format!("{} media files rewritten", report.media_files));

    // 3. The graph, in turns of 50,000. The scan reads the store as it was
    //    when the scan began, so what is written behind it is not seen again.
    let mut batch: Vec<Quad> = Vec::with_capacity(50_000);
    let commit = |batch: &mut Vec<Quad>| -> Result<usize> {
        let mut t = store.start_transaction().context("start transaction")?;
        for q in batch.iter() {
            t.remove(q.as_ref());
            t.insert(Quad::new(q.subject.clone(), to_p.clone(), q.object.clone(), q.graph_name.clone()).as_ref());
        }
        t.commit().context("commit renamed statements")?;
        let n = batch.len();
        batch.clear();
        Ok(n)
    };
    for q in store.quads_for_pattern(None, Some(from_p.as_ref()), None, None) {
        batch.push(q.context("scan the store")?);
        if batch.len() >= 50_000 {
            report.statements += commit(&mut batch)?;
            if report.statements % 1_000_000 == 0 {
                say(&format!("{} statements renamed", report.statements));
            }
        }
    }
    report.statements += commit(&mut batch)?;
    if store.quads_for_pattern(None, Some(from_p.as_ref()), None, None).next().is_some() {
        bail!("the store still holds a statement of {PAN_NS}{from} after the rename; run it again");
    }
    store.flush().context("flush the store")?;
    say(&format!("{} statements renamed in the graph", report.statements));
    Ok(report)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_record_file_takes_the_new_name_as_a_predicate_only() {
        let from = pan_iri("model");
        let to = pan_iri("enrichmentModel");
        let before = "<https://subtexture.org/a/b/pan/Pose/p1> <https://subtexture.org/ontology/pan/model> \"rtmw-x-l\" <https://subtexture.org/a/b/pan/NamedGraph/pan> .\n\
                      <https://subtexture.org/a/b/pan/Image/i1> <https://subtexture.org/ontology/pan/title> \"about <https://subtexture.org/ontology/pan/model>\" <https://subtexture.org/a/b/pan/NamedGraph/pan> .\n";
        let after = nquads(before, &from, &to).unwrap().unwrap();
        assert_eq!(
            after,
            "<https://subtexture.org/a/b/pan/Pose/p1> <https://subtexture.org/ontology/pan/enrichmentModel> \"rtmw-x-l\" <https://subtexture.org/a/b/pan/NamedGraph/pan> .\n\
             <https://subtexture.org/a/b/pan/Image/i1> <https://subtexture.org/ontology/pan/title> \"about <https://subtexture.org/ontology/pan/model>\" <https://subtexture.org/a/b/pan/NamedGraph/pan> .\n"
        );
        // A second pass finds the name only inside the title and changes nothing.
        assert_eq!(nquads(&after, &from, &to).unwrap(), None);
        // A longer name that begins the same way is another property.
        let other = "<https://subtexture.org/a/b/pan/Enrichment/e1> <https://subtexture.org/ontology/pan/modelReplyPath> \"x.json\" <https://subtexture.org/a/b/pan/NamedGraph/pan> .\n";
        assert_eq!(nquads(other, &from, &to).unwrap(), None);
    }

    #[test]
    fn a_packet_takes_the_new_name_and_leaves_longer_names_alone() {
        let before = "<rdf:li rdf:parseType=\"Resource\">\n <pan:model>sam3</pan:model>\n <pan:modelReplyPath>a.json</pan:modelReplyPath>\n <pan:title>&lt;pan:model&gt;</pan:title>\n</rdf:li>";
        let after = packet(before, "model", "enrichmentModel").unwrap();
        assert_eq!(
            after,
            "<rdf:li rdf:parseType=\"Resource\">\n <pan:enrichmentModel>sam3</pan:enrichmentModel>\n <pan:modelReplyPath>a.json</pan:modelReplyPath>\n <pan:title>&lt;pan:model&gt;</pan:title>\n</rdf:li>"
        );
        assert_eq!(packet(&after, "model", "enrichmentModel"), None);
        assert_eq!(
            packet("<rdf:Description pan:model=\"sam3\" pan:modelReplyPath=\"a\"/>", "model", "enrichmentModel").as_deref(),
            Some("<rdf:Description pan:enrichmentModel=\"sam3\" pan:modelReplyPath=\"a\"/>")
        );
    }

    #[test]
    fn a_name_that_is_not_a_property_name_is_refused() {
        assert!(check_local("model").is_ok());
        assert!(check_local("pan:model").is_err());
        assert!(check_local("").is_err());
        assert!(check_local("9lives").is_err());
    }
}
