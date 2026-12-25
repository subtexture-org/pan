//! Export: copy the members of a set from one store into another.
//!
//! Each image is copied whole, as the trash would move it: its files under
//! the media root (the picture, the file it arrived as, the thumbnail, every
//! enrichment record, answer, map and vector file), every statement the
//! graph holds about it and its records, and its vector in each search
//! index, face vectors included. Nothing is computed again in the other
//! store: what was already done there is done.
//!
//! The image keeps its id. Its own addresses, and those of its thumbnail,
//! references and records, move to the other store's root, and so does the
//! named graph of every statement, in the graph and in each copied `.nq`
//! record. A link to another member of the set is kept the same way. A
//! link to anything else of the source store, an image outside the set or
//! another set, is left out: the copy does not point back. Links outside
//! the source store keep their addresses.
//!
//! The other store gets a set of the same id, title and description when
//! it has none.
//!
//! An export is safe to run again: an image the other store already holds
//! in that set is passed over, so a long export is done in batches until
//! nothing remains. An image whose id the other store uses for something
//! else, or whose file's place there is taken, is skipped and named.

use crate::imageset::IMAGESET;
use crate::{bare_id, locked, Pan};
use anyhow::{anyhow, Context, Result};
use oxigraph::io::{RdfFormat, RdfParser, RdfSerializer};
use oxigraph::model::{NamedNode, NamedOrBlankNode, Quad, Term};
use serde::Serialize;
use utoipa::ToSchema;
use std::collections::HashSet;
use std::fs;

/// One image the export did not copy, and why.
#[derive(Debug, Clone, Serialize, PartialEq, Eq, ToSchema)]
pub struct Skipped {
    pub id: String,
    pub reason: String,
}

/// What one export call did.
#[derive(Debug, Clone, Serialize, Default, ToSchema)]
pub struct Exported {
    /// `<pan/ImageSet/x>`.
    pub set: String,
    /// Members copied by this call.
    pub copied: Vec<String>,
    /// Members the other store already held in the set.
    pub already: usize,
    pub skipped: Vec<Skipped>,
    /// Members still to copy after this call, because its limit was
    /// reached. Skipped members are not among them: they are tried again,
    /// and named again, on every call.
    pub remaining: usize,
    /// Files and bytes copied, statements written and vectors indexed.
    pub files: usize,
    pub bytes: u64,
    pub statements: usize,
    pub vectors: usize,
    /// True when nothing was written: the counts are what would be copied.
    pub dry_run: bool,
}

/// Moves one image's own addresses, the set's and its members' from one
/// root to another, and drops every other link into the source store.
struct Readdress<'a> {
    from_root: &'a str,
    to_root: &'a str,
    own: HashSet<String>,
    set_iri: String,
    /// The addresses of the set's members in the source store: a link to
    /// one of them is kept, under the other store's root.
    members: &'a HashSet<String>,
    from: &'a Pan,
    to_graph: oxigraph::model::GraphName,
}

impl Readdress<'_> {
    fn node(&self, n: &NamedNode) -> NamedNode {
        let s = n.as_str();
        if self.own.contains(s) || s == self.set_iri || self.members.contains(s) {
            if let Some(tail) = s.strip_prefix(self.from_root) {
                return NamedNode::new_unchecked(format!("{}{tail}", self.to_root));
            }
        }
        n.clone()
    }

    /// The statement as the other store holds it, or None when it points at
    /// something of the source store that is not copied: another set, or an
    /// image outside the set.
    fn quad(&self, q: &Quad) -> Option<Quad> {
        if let Term::NamedNode(o) = &q.object {
            let o = o.as_str();
            let copied = self.own.contains(o) || o == self.set_iri || self.members.contains(o);
            if !copied && o.starts_with(&self.from.addresses().media_ns()) {
                return None;
            }
        }
        let subject = match &q.subject {
            NamedOrBlankNode::NamedNode(n) => NamedOrBlankNode::NamedNode(self.node(n)),
            other => other.clone(),
        };
        let object = match &q.object {
            Term::NamedNode(n) => Term::NamedNode(self.node(n)),
            other => other.clone(),
        };
        Some(Quad::new(subject, q.predicate.clone(), object, self.to_graph.clone()))
    }

    /// A copied `.nq` record, readdressed the same way.
    fn nquads(&self, text: &str) -> Result<String> {
        let mut out = RdfSerializer::from_format(RdfFormat::NQuads).for_writer(Vec::new());
        for q in RdfParser::from_format(RdfFormat::NQuads).for_reader(text.as_bytes()) {
            let q = q.map_err(|e| anyhow!("not N-Quads: {e}"))?;
            if let Some(q) = self.quad(&q) {
                out.serialize_quad(q.as_ref()).context("write statement")?;
            }
        }
        Ok(String::from_utf8(out.finish().context("finish N-Quads")?)?)
    }
}

impl Pan {
    /// Copy up to `limit` members of the image set `set_id` into `to`, the
    /// ones it does not hold yet; a skipped member does not count. With `dry_run`, only count. See the module
    /// text.
    pub fn export_imageset(&self, set_id: &str, to: &Pan, limit: usize, dry_run: bool) -> Result<Exported> {
        let set_id = bare_id(set_id);
        if std::ptr::eq(self, to) || self.layout.pocket == to.layout.pocket {
            return Err(anyhow!("invalid export: the store to copy into is the store copied from"));
        }
        let Some(set) = self.mediaset_get(&IMAGESET, &set_id)? else {
            return Err(anyhow!("image set not found: {set_id}"));
        };
        let members = self.mediaset_members(&IMAGESET, &set_id)?;
        let member_iris: HashSet<String> = members
            .iter()
            .map(|m| self.addresses().instance_iri("Image", &bare_id(m)))
            .collect();
        let mut out = Exported { set: format!("<pan/ImageSet/{set_id}>"), dry_run, ..Default::default() };

        let target_set = to.mediaset_get(&IMAGESET, &set_id)?;
        let target_members: HashSet<String> = match &target_set {
            Some(_) => to.mediaset_members(&IMAGESET, &set_id)?.into_iter().map(|m| bare_id(&m)).collect(),
            None => HashSet::new(),
        };
        if target_set.is_none() && !dry_run {
            to.imageset_create_with(&set_id, set.description.as_deref())?;
            if set.title.is_some() {
                to.mediaset_set(&IMAGESET, &set_id, None, set.title.as_deref(), None)?;
            }
        }

        for (i, member) in members.iter().enumerate() {
            let id = bare_id(member);
            if target_members.contains(&id) {
                out.already += 1;
                continue;
            }
            if out.copied.len() == limit {
                out.remaining = members[i..].iter().filter(|m| !target_members.contains(&bare_id(m))).count();
                out.already += members[i..].len() - out.remaining;
                break;
            }
            match self.export_one(&id, &set.iri, &member_iris, to, dry_run) {
                Ok(Some((files, bytes, statements, vectors))) => {
                    out.copied.push(format!("<pan/Image/{id}>"));
                    out.files += files;
                    out.bytes += bytes;
                    out.statements += statements;
                    out.vectors += vectors;
                }
                Ok(None) => {}
                Err(e) => out.skipped.push(Skipped { id: format!("<pan/Image/{id}>"), reason: format!("{e:#}") }),
            }
        }
        Ok(out)
    }

    /// Copy one image. Returns the files, bytes, statements and vectors
    /// copied; an error says why it was skipped, with nothing written.
    fn export_one(&self, id: &str, set_iri: &str, members: &HashSet<String>, to: &Pan, dry_run: bool) -> Result<Option<(usize, u64, usize, usize)>> {
        let (plan, own) = self.plan(id, None, None)?;
        if to.subject_for(id)?.is_some() {
            return Err(anyhow!("the store copied into already uses the id {id} for something not in this set"));
        }
        for rel in &plan.files {
            if to.layout.abs(rel).exists() {
                return Err(anyhow!("{} already exists in the store copied into", to.layout.abs(rel).display()));
            }
        }
        let r = Readdress {
            from_root: self.addresses().root(),
            to_root: to.addresses().root(),
            own: own.nodes.iter().map(|n| n.as_str().to_string()).collect(),
            set_iri: set_iri.to_string(),
            members,
            from: self,
            to_graph: to.addresses().graph(),
        };
        let statements: Vec<Quad> = own.statements.iter().filter_map(|q| r.quad(q)).collect();
        let mut vectors = Vec::new();
        for v in &plan.vectors {
            if let Some(vec) = self.stored_vector(&v.key, &v.index)? {
                vectors.push((v.key.clone(), v.index.clone(), vec));
            }
        }
        if dry_run {
            return Ok(Some((plan.files.len(), plan.bytes, statements.len(), vectors.len())));
        }

        let mut written: Vec<std::path::PathBuf> = Vec::new();
        let mut copy_all = || -> Result<()> {
            for rel in &plan.files {
                let from = self.layout.abs(rel);
                let dest = to.layout.abs(rel);
                if let Some(parent) = dest.parent() {
                    fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
                }
                if rel.ends_with(".nq") {
                    let text = fs::read_to_string(&from).with_context(|| format!("read {}", from.display()))?;
                    crate::write_atomic(&dest, r.nquads(&text)?.as_bytes())?;
                } else {
                    fs::copy(&from, &dest).with_context(|| format!("copy {} to {}", from.display(), dest.display()))?;
                }
                written.push(dest);
            }
            Ok(())
        };
        if let Err(e) = copy_all() {
            for p in &written {
                let _ = fs::remove_file(p);
            }
            return Err(e);
        }

        let mut t = to.store.start_transaction().context("start transaction")?;
        for q in &statements {
            t.insert(q.as_ref());
        }
        t.commit().context("commit export")?;
        if let Some(w) = locked(&to.work).as_mut() {
            w.apply_insert(&statements);
        }
        let mut indexed = 0;
        for (key, index, vec) in &vectors {
            if to.index_insert(key, index, vec, None)? {
                indexed += 1;
            }
        }
        to.changed();
        // The picture's own XMP is written again from the other store's
        // graph, so it names that store's set and nothing of this one's.
        if let Err(e) = to.restamp(id) {
            tracing::warn!(store = %to.store_id, id = %id, "restamp after export: {e:#}");
        }
        Ok(Some((plan.files.len(), plan.bytes, statements.len(), indexed)))
    }
}
