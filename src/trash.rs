//! The trash: where a deleted media object waits before it is gone.
//!
//! Deleting an image or a video does not destroy it.
//! Everything that belongs to it and to nothing else is moved out of the
//! store into `<store>/_ignore/trash/<id>/`:
//!
//! ```text
//! trash/<id>/
//!   trashed.json      what this is, when it was deleted, by whom, what was moved
//!   statements.nq     every statement the graph held about it and its records
//!   files/<path>      each file, at the path it had under the media root
//!   vectors/<index>/<key>.npy   its vector from each search index
//! ```
//!
//! and it leaves the graph, the search indexes and the work list at once, so
//! from outside it is deleted: `GET /media/{id}` is a 404 and no search or
//! query finds it. The trash is not in the graph.
//!
//! An item stays 30 days (`trash_keep_days` in config.yml), then pand removes
//! it for good at start and once a day. Emptying the trash removes
//! everything in it now. Either way that is the real delete: every file,
//! the one it arrived as included.
//!
//! Restoring is a recovery, like restoring from a backup. The item's own
//! files, statements and search entries come back as they were. Nothing is
//! done about the rest of the world: a set it was in may be gone, and
//! anything that pointed at it and was changed since stays changed.

use crate::{bare_id, locked, now_local, write_atomic, Pan};
use anyhow::{anyhow, Context, Result};
use oxigraph::model::Quad;
use serde::{Deserialize, Serialize};
use std::fs;
use std::path::{Path, PathBuf};

/// Days an item stays in the trash when config.yml does not say.
pub const DEFAULT_KEEP_DAYS: u32 = 30;

const NOTE: &str = "trashed.json";
const STATEMENTS: &str = "statements.nq";
const FILES: &str = "files";
const VECTORS: &str = "vectors";

/// One vector taken out of a search index with its item.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct TrashedVector {
    /// The index it was in, named after the model.
    pub index: String,
    /// The key it was under: the media id, or a Face record's id.
    pub key: String,
}

/// What `trashed.json` holds, and what every trash command answers with.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct Trashed {
    /// `<pan/Image/k7m2p9x4>`.
    pub id: String,
    /// `Image` or `Video`.
    pub class: String,
    pub iri: String,
    /// When it was deleted, RFC3339 local time.
    pub trashed_date: String,
    /// Who asked, when pand knew: the caller its identity provider named.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trashed_by: Option<String>,
    /// The service that asked for them, when the request came through one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub trashed_through: Option<String>,
    /// Every file moved, relative to the media root.
    pub files: Vec<String>,
    /// Bytes those files hold.
    pub bytes: u64,
    /// How many statements left the graph.
    pub statements: usize,
    /// How many nodes those statements describe: the object, its thumbnail,
    /// its stage references and their records.
    pub records: usize,
    /// The sets it was a member of, bracket form.
    pub sets: Vec<String>,
    pub vectors: Vec<TrashedVector>,
}

/// What came back from the trash.
#[derive(Debug, Clone, Serialize, PartialEq, Eq)]
pub struct Restored {
    pub id: String,
    pub files: usize,
    pub statements: usize,
    pub vectors: usize,
    /// Sets it says it belongs to that no longer exist. The link is restored
    /// as it was and leads nowhere; this says so.
    pub missing_sets: Vec<String>,
}

/// Move a file, across volumes when it has to: the trash sits in the store's
/// pocket and the media root may be on another drive.
fn move_file(from: &Path, to: &Path) -> Result<()> {
    if let Some(parent) = to.parent() {
        fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    if fs::rename(from, to).is_ok() {
        return Ok(());
    }
    fs::copy(from, to).with_context(|| format!("copy {} to {}", from.display(), to.display()))?;
    fs::remove_file(from).with_context(|| format!("remove {}", from.display()))
}

fn read_note(dir: &Path) -> Result<Trashed> {
    let path = dir.join(NOTE);
    let raw = fs::read_to_string(&path).with_context(|| format!("read {}", path.display()))?;
    serde_json::from_str(&raw).with_context(|| format!("parse {}", path.display()))
}

impl Pan {
    /// `<store>/_ignore/trash`.
    pub fn trash_root(&self) -> PathBuf {
        self.layout.pocket.join("trash")
    }

    fn trash_dir(&self, id: &str) -> PathBuf {
        self.trash_root().join(id)
    }

    /// What deleting this object would move to the trash, without moving
    /// anything.
    pub fn delete_plan(&self, id: &str) -> Result<Trashed> {
        self.plan(id, None, None).map(|(plan, _)| plan)
    }

    pub(crate) fn plan(&self, id: &str, by: Option<&str>, through: Option<&str>) -> Result<(Trashed, crate::Belongings)> {
        let own = self.belongings(id)?;
        let id = bare_id(own.subject.as_str());
        // Which indexes hold a vector for it: its own id for an embedding,
        // each Face record's id for a face.
        let mut vectors = Vec::new();
        let names: Vec<String> = self.index_stats().into_iter().map(|(n, _)| n).collect();
        for key in std::iter::once(&id).chain(own.face_ids.iter()) {
            for index in &names {
                if self.stored_vector(key, index)?.is_some() {
                    vectors.push(TrashedVector {
                        index: index.clone(),
                        key: key.clone(),
                    });
                }
            }
        }
        // A vector can be in an index with no record in the graph naming its
        // file (one attached directly, not by the embed stage). Its file sits
        // where every embedding file sits, so it is found there.
        let mut all_files = own.files.clone();
        for v in vectors.iter().filter(|v| v.key == id) {
            all_files.push(self.enrichment_file(&id, crate::PanLayout::STAGE_EMBED, &v.index, "npy")?);
        }
        all_files.sort();
        all_files.dedup();
        let files: Vec<String> = all_files
            .into_iter()
            .filter(|rel| self.layout.abs(rel).is_file())
            .collect();
        let bytes = files
            .iter()
            .filter_map(|rel| fs::metadata(self.layout.abs(rel)).ok())
            .map(|m| m.len())
            .sum();
        let related = crate::pan_iri("relatedToId");
        let mut sets: Vec<String> = own
            .statements
            .iter()
            .filter(|q| q.subject == own.subject.clone().into() && q.predicate == related)
            .filter_map(|q| match &q.object {
                oxigraph::model::Term::NamedNode(n) => Some(n.as_str().to_string()),
                _ => None,
            })
            .filter(|iri| crate::imageset::set_kind_of_iri(self.addresses(), iri).is_some())
            .map(|iri| self.addresses().bracket(&iri))
            .collect();
        sets.sort();
        let class = own
            .subject
            .as_str()
            .rsplit('/')
            .nth(1)
            .unwrap_or("Media")
            .to_string();
        Ok((
            Trashed {
                id: self.addresses().bracket(own.subject.as_str()),
                class,
                iri: own.subject.as_str().to_string(),
                trashed_date: now_local(),
                trashed_by: by.map(String::from),
                trashed_through: through.map(String::from),
                files,
                bytes,
                statements: own.statements.len(),
                records: own.nodes.len(),
                sets,
                vectors,
            },
            own,
        ))
    }

    /// Delete a media object: move it to the trash. See the module text.
    pub fn delete(&self, id: &str) -> Result<Trashed> {
        self.delete_by(id, None, None)
    }

    /// [`Pan::delete`], recording who asked (`by`) and the service they
    /// asked through, when there was one.
    pub fn delete_by(&self, id: &str, by: Option<&str>, through: Option<&str>) -> Result<Trashed> {
        let (note, own) = self.plan(id, by, through)?;
        let id = bare_id(own.subject.as_str());
        let dir = self.trash_dir(&id);
        if dir.exists() {
            return Err(anyhow!(
                "the trash already holds something under the id {id} ({}). Nothing was deleted.",
                dir.display()
            ));
        }
        // The note and the statements are written first: if anything after
        // this fails, the trash folder says exactly what was being moved.
        fs::create_dir_all(&dir).with_context(|| format!("create {}", dir.display()))?;
        write_atomic(
            &dir.join(STATEMENTS),
            crate::enrich::quads_to_nquads(&own.statements)?.as_bytes(),
        )?;
        for v in &note.vectors {
            if let Some(vec) = self.stored_vector(&v.key, &v.index)? {
                let path = dir.join(VECTORS).join(&v.index).join(format!("{}.npy", v.key));
                fs::create_dir_all(path.parent().expect("has a parent"))
                    .with_context(|| format!("create {}", path.display()))?;
                crate::npy::write_f32_1d(&path, &vec)?;
            }
        }
        write_atomic(&dir.join(NOTE), serde_json::to_string_pretty(&note)?.as_bytes())?;
        for rel in &note.files {
            move_file(&self.layout.abs(rel), &dir.join(FILES).join(rel))?;
        }
        let mut t = self.store.start_transaction().context("start transaction")?;
        for q in &own.statements {
            t.remove(q.as_ref());
        }
        t.commit().context("commit delete")?;
        self.remove_from_indexes(&id)?;
        for fid in &own.face_ids {
            self.remove_from_indexes(fid)?;
        }
        self.changed();
        if let Some(w) = locked(&self.work).as_mut() {
            w.remove_image(own.subject.as_str());
        }
        Ok(note)
    }

    /// What is in the trash, oldest first.
    pub fn trash_list(&self) -> Result<Vec<Trashed>> {
        let root = self.trash_root();
        let Ok(rd) = fs::read_dir(&root) else {
            return Ok(Vec::new());
        };
        let mut out = Vec::new();
        for e in rd.filter_map(|e| e.ok()) {
            if !e.path().is_dir() {
                continue;
            }
            match read_note(&e.path()) {
                Ok(n) => out.push(n),
                Err(err) => tracing::warn!(
                    store = %self.store_id,
                    dir = %e.path().display(),
                    "a trash folder has no readable note and is left alone: {err:#}"
                ),
            }
        }
        out.sort_by(|a, b| a.trashed_date.cmp(&b.trashed_date).then(a.id.cmp(&b.id)));
        Ok(out)
    }

    /// One trashed item by id. None when the trash does not hold it.
    pub fn trash_get(&self, id: &str) -> Result<Option<Trashed>> {
        let id = bare_id(id);
        crate::validate_pan_id(&id)?;
        let dir = self.trash_dir(&id);
        if !dir.join(NOTE).is_file() {
            return Ok(None);
        }
        read_note(&dir).map(Some)
    }

    /// Bring a trashed object back: its files to where they were, its
    /// statements into the graph, its vectors into their indexes. Refused,
    /// with nothing changed, when a file's place has been taken or the id is
    /// in use again.
    pub fn trash_restore(&self, id: &str) -> Result<Restored> {
        let id = bare_id(id);
        let Some(note) = self.trash_get(&id)? else {
            return Err(anyhow!("not found in the trash: {id}"));
        };
        if self.subject_for(&id)?.is_some() {
            return Err(anyhow!(
                "invalid restore: the store already has something with the id {id}. Nothing was restored."
            ));
        }
        let dir = self.trash_dir(&id);
        for rel in &note.files {
            if self.layout.abs(rel).exists() {
                return Err(anyhow!(
                    "invalid restore: {} already exists in the store. Nothing was restored.",
                    self.layout.abs(rel).display()
                ));
            }
            if !dir.join(FILES).join(rel).is_file() {
                return Err(anyhow!(
                    "invalid restore: the trash is missing {rel} for {id}. Nothing was restored."
                ));
            }
        }
        let text = fs::read_to_string(dir.join(STATEMENTS))
            .with_context(|| format!("read {}", dir.join(STATEMENTS).display()))?;
        let statements: Vec<Quad> =
            oxigraph::io::RdfParser::from_format(oxigraph::io::RdfFormat::NQuads)
                .for_reader(text.as_bytes())
                .collect::<std::result::Result<_, _>>()
                .context("parse the trashed statements")?;
        // What was trashed while the store's addresses had another root
        // would put a second shape of address into the store, and a store
        // holds one.
        let graph = self.addresses().graph();
        if let Some(q) = statements.iter().find(|q| q.graph_name != graph) {
            return Err(anyhow!(
                "invalid restore: {id} was trashed under another address root (its statements are in {}, and this store's graph is <{}>). Nothing was restored.",
                q.graph_name,
                self.addresses().graph_iri()
            ));
        }

        for rel in &note.files {
            move_file(&dir.join(FILES).join(rel), &self.layout.abs(rel))?;
        }
        let mut t = self.store.start_transaction().context("start transaction")?;
        for q in &statements {
            t.insert(q.as_ref());
        }
        t.commit().context("commit restore")?;
        if let Some(w) = locked(&self.work).as_mut() {
            w.apply_insert(&statements);
        }
        let mut vectors = 0;
        for v in &note.vectors {
            let path = dir.join(VECTORS).join(&v.index).join(format!("{}.npy", v.key));
            if !path.is_file() {
                continue;
            }
            let vec = crate::npy::read_f32_1d(&path)?;
            if self.index_insert(&v.key, &v.index, &vec, None)? {
                vectors += 1;
            }
        }
        self.changed();
        // A set that was deleted while this sat in the trash: the restored
        // object still says it belongs to it. Reported, not repaired.
        let mut missing_sets = Vec::new();
        for set in &note.sets {
            let bare = bare_id(set);
            let exists = crate::imageset::SET_KINDS
                .iter()
                .filter(|k| set.contains(&format!("pan/{}/", k.class)))
                .any(|k| self.mediaset_get(k, &bare).ok().flatten().is_some());
            if !exists {
                missing_sets.push(set.clone());
            }
        }
        fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))?;
        // The file is rewritten from the graph, which moves pan:updatedDate,
        // so a reader that follows changes sees the object come back.
        if let Err(e) = self.restamp(&id) {
            tracing::warn!(store = %self.store_id, id = %id, "restamp after restore: {e:#}");
        }
        Ok(Restored {
            id: note.id,
            files: note.files.len(),
            statements: statements.len(),
            vectors,
            missing_sets,
        })
    }

    /// Remove one trashed item for good.
    fn trash_destroy(&self, note: &Trashed) -> Result<()> {
        let dir = self.trash_dir(&bare_id(&note.id));
        fs::remove_dir_all(&dir).with_context(|| format!("remove {}", dir.display()))
    }

    /// Remove everything in the trash for good. Returns what was removed.
    pub fn trash_empty(&self) -> Result<Vec<Trashed>> {
        let all = self.trash_list()?;
        for note in &all {
            self.trash_destroy(note)?;
        }
        Ok(all)
    }

    /// Remove for good whatever has been in the trash longer than
    /// `keep_days`. Returns what was removed.
    pub fn trash_purge(&self, keep_days: u32) -> Result<Vec<Trashed>> {
        let cutoff = chrono::Local::now() - chrono::Duration::days(i64::from(keep_days));
        let mut gone = Vec::new();
        for note in self.trash_list()? {
            let Ok(when) = chrono::DateTime::parse_from_rfc3339(&note.trashed_date) else {
                continue;
            };
            if when < cutoff {
                self.trash_destroy(&note)?;
                gone.push(note);
            }
        }
        Ok(gone)
    }
}
