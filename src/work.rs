//! The work list pand reads instead of asking the graph on every pass
//! (issue #71).
//!
//! With a few hundred thousand images in a store, "which images still need
//! this stage" asked as a SPARQL query costs many seconds per stage per
//! pass, and "which images are ready to mark" costs about a second every
//! five seconds while nothing changes. The graph stays the record; this is a copy of the few facts the
//! ladder reads, built once from the graph when first needed and kept
//! current by every write that goes through the store: an ingest adds a
//! row, a stage's record marks its image done, a ready mark marks it
//! complete, a delete removes it. The build takes seconds once; a pass then
//! costs microseconds.

use oxigraph::model::{Quad, Term};
use chrono::{DateTime, FixedOffset};
use std::collections::{BTreeSet, HashMap, HashSet};

use crate::config::PAN_NS;
use crate::PendingItem;

/// The reference predicates a stage writes, one per stage.
pub const REF_LOCALS: [&str; 7] = [
    "regionData",
    "poseData",
    "captionData",
    "vectorData",
    crate::depth::REF_LOCAL,
    crate::face::REF_LOCAL,
    crate::text::REF_LOCAL,
];

/// What a stage waits for before an image is handed to it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Gate {
    None,
    /// Segmentation grounds the nouns the caption listed.
    SceneObjects,
    /// The joint embedding embeds the captions with the pixels.
    LongCaption,
    /// A stage that reads other stages' records waits until every one of
    /// these (reference property, model) pairs has run on the image.
    After(Vec<(String, String)>),
    /// A stage for videos: it is handed videos only, with nothing to wait
    /// for. Every other gate hands out images only.
    Videos,
}

impl Gate {
    /// The gate by reference property: segmentation waits for scene
    /// objects, the embedding for the long caption.
    /// Two stages can write the same reference: the DINO stage writes
    /// `vectorData` too, from pixels alone, so it names its own gate
    /// (`stages::gate_for`) instead of taking this one.
    pub fn for_ref(ref_local: &str) -> Gate {
        match ref_local {
            "regionData" => Gate::SceneObjects,
            "vectorData" => Gate::LongCaption,
            _ => Gate::None,
        }
    }
}

/// One image as the ladder sees it.
#[derive(Clone, Debug)]
pub struct ImageRow {
    pub created_date: String,
    pub iri: String,
    pub id: String,
    pub media_path: String,
    pub media_type: String,
    /// A pan:Video, not a pan:Image. Only a video stage is handed one.
    pub video: bool,
}

#[derive(Default, Debug)]
pub struct WorkIndex {
    /// Every image, newest first: `created_date` descending, then IRI
    /// ascending, the order the graph query used (`ORDER BY DESC(?d) ?s`).
    images: Vec<ImageRow>,
    known: HashSet<String>,
    /// (reference predicate, model) → the IRIs of images that have a record.
    done: HashMap<(String, String), HashSet<String>>,
    /// Images carrying `pan:enrichmentCompleteDate`.
    complete: HashSet<String>,
    /// What the gated stages wait for: segmentation needs scene objects,
    /// the embedding needs the long caption.
    has_scene_objects: HashSet<String>,
    has_long_caption: HashSet<String>,
    /// (reference predicate, model) → images whose record is older than the
    /// stage's `redo_before`: due again, though the old record stays until
    /// the new one replaces it.
    stale: HashMap<(String, String), HashSet<String>>,
    /// Images marked `pan:isRejected true`. No stage is handed one: a
    /// rejected image is on its way out, and a model call on it is paid
    /// for nothing.
    rejected: HashSet<String>,
    /// Images marked `pan:isPicked true`. Handed to stages as usual,
    /// unless `skip_picked` is set: then they are left out like rejects.
    picked: HashSet<String>,
    /// Leave picked images out of every stage (`enrich_skip_picked`).
    pub skip_picked: bool,
    /// Images with a `pan:thumbnail`, for the counts only.
    thumbnails: HashSet<String>,
    /// Each image's `pan:updatedDate`, in date order then IRI, for the
    /// changes feed: (instant, IRI) and, by IRI, the instant and the
    /// literal as written.
    updated: BTreeSet<(DateTime<FixedOffset>, String)>,
    updated_at: HashMap<String, (DateTime<FixedOffset>, String)>,
    /// The rows that are videos, so counts and the changes feed stay
    /// about images.
    videos: HashSet<String>,
}

/// The order: `created_date` descending, then IRI ascending.
fn order(a: &ImageRow, b: &ImageRow) -> std::cmp::Ordering {
    b.created_date
        .cmp(&a.created_date)
        .then_with(|| a.iri.cmp(&b.iri))
}

impl WorkIndex {
    pub fn images(&self) -> usize {
        self.images.len()
    }

    /// Add an image row, keeping the order. A known IRI is left as it is.
    /// One insert into a sorted list; for many at once use [`add_images`].
    pub fn add_image(&mut self, row: ImageRow) {
        if !self.known.insert(row.iri.clone()) {
            return;
        }
        if row.video {
            self.videos.insert(row.iri.clone());
        }
        let at = self
            .images
            .binary_search_by(|r| order(r, &row))
            .unwrap_or_else(|i| i);
        self.images.insert(at, row);
    }

    /// Add many rows at once: collected, sorted once, merged. Inserting a
    /// few hundred thousand rows one at a time takes tens of seconds; this
    /// takes well under one.
    pub fn add_images(&mut self, rows: Vec<ImageRow>) {
        let mut fresh: Vec<ImageRow> = rows
            .into_iter()
            .filter(|r| self.known.insert(r.iri.clone()))
            .collect();
        self.videos.extend(fresh.iter().filter(|r| r.video).map(|r| r.iri.clone()));
        fresh.sort_by(order);
        if self.images.is_empty() {
            self.images = fresh;
        } else {
            self.images.append(&mut fresh);
            self.images.sort_by(order);
        }
    }

    pub fn mark_done(&mut self, ref_local: &str, model: &str, iri: &str) {
        let key = (ref_local.to_string(), model.to_string());
        if let Some(set) = self.stale.get_mut(&key) {
            set.remove(iri);
        }
        self.done.entry(key).or_default().insert(iri.to_string());
    }

    /// An image's record from this model is out of date: the stage is handed
    /// the image again. The record itself stays until the new one replaces
    /// it ([`Self::is_stale`] tells the stage to replace, not add).
    pub fn mark_stale(&mut self, ref_local: &str, model: &str, iri: &str) {
        let key = (ref_local.to_string(), model.to_string());
        if let Some(set) = self.done.get_mut(&key) {
            set.remove(iri);
        }
        self.stale.entry(key).or_default().insert(iri.to_string());
    }

    /// Whether the image's record from this model is out of date.
    pub fn is_stale(&self, ref_local: &str, model: &str, iri: &str) -> bool {
        self.stale
            .get(&(ref_local.to_string(), model.to_string()))
            .is_some_and(|s| s.contains(iri))
    }

    /// Forget one stage's result for an image, so the stage runs it again;
    /// the image is no longer complete either.
    pub fn forget(&mut self, ref_local: &str, model: &str, iri: &str) {
        if let Some(set) = self
            .done
            .get_mut(&(ref_local.to_string(), model.to_string()))
        {
            set.remove(iri);
        }
        self.complete.remove(iri);
    }

    pub fn mark_complete(&mut self, iri: &str) {
        self.complete.insert(iri.to_string());
    }

    pub fn set_needs(&mut self, iri: &str, scene_objects: bool, long_caption: bool) {
        for (set, on) in [
            (&mut self.has_scene_objects, scene_objects),
            (&mut self.has_long_caption, long_caption),
        ] {
            if on {
                set.insert(iri.to_string());
            } else {
                set.remove(iri);
            }
        }
    }

    pub fn set_rejected(&mut self, iri: &str, on: bool) {
        if on {
            self.rejected.insert(iri.to_string());
        } else {
            self.rejected.remove(iri);
        }
    }

    pub fn set_picked(&mut self, iri: &str, on: bool) {
        if on {
            self.picked.insert(iri.to_string());
        } else {
            self.picked.remove(iri);
        }
    }

    pub fn remove_image(&mut self, iri: &str) {
        if !self.known.remove(iri) {
            return;
        }
        self.images.retain(|r| r.iri != iri);
        for s in self.done.values_mut().chain(self.stale.values_mut()) {
            s.remove(iri);
        }
        self.complete.remove(iri);
        self.has_scene_objects.remove(iri);
        self.has_long_caption.remove(iri);
        self.rejected.remove(iri);
        self.picked.remove(iri);
        self.thumbnails.remove(iri);
        self.videos.remove(iri);
        if let Some((at, _)) = self.updated_at.remove(iri) {
            self.updated.remove(&(at, iri.to_string()));
        }
    }

    /// Record an image's `pan:updatedDate`, replacing the one it had. An
    /// IRI the list does not hold as an image, or a date that does not
    /// parse, is ignored.
    pub fn set_updated(&mut self, iri: &str, literal: &str) {
        if !self.known.contains(iri) || self.videos.contains(iri) {
            return;
        }
        let Ok(at) = DateTime::parse_from_rfc3339(literal) else {
            return;
        };
        if let Some((old, _)) = self.updated_at.remove(iri) {
            self.updated.remove(&(old, iri.to_string()));
        }
        self.updated.insert((at, iri.to_string()));
        self.updated_at.insert(iri.to_string(), (at, literal.to_string()));
    }

    /// The images updated at or after `since`, oldest first and then by
    /// IRI, each with its `pan:updatedDate` as written. Only the matching
    /// rows are visited.
    pub fn updated_since(&self, since: DateTime<FixedOffset>) -> Vec<(String, String)> {
        self.updated
            .range((since, String::new())..)
            .filter_map(|(_, iri)| {
                self.updated_at
                    .get(iri)
                    .map(|(_, lit)| (iri.clone(), lit.clone()))
            })
            .collect()
    }

    pub fn mark_thumbnail(&mut self, iri: &str) {
        self.thumbnails.insert(iri.to_string());
    }

    /// How many images there are, and how many of them have a thumbnail and
    /// each kind of record (from any model), answered from memory. These
    /// are the numbers `pand status` and `/pan/health` report; asking the
    /// graph for them costs seconds on a large store.
    pub fn counts(&self) -> crate::StoreCounts {
        let image = |i: &str| self.known.contains(i) && !self.videos.contains(i);
        let with = |set: &HashSet<String>| set.iter().filter(|i| image(i)).count() as u64;
        let by_ref = |ref_local: &str| -> u64 {
            let mut any: HashSet<&str> = HashSet::new();
            for ((r, _), set) in &self.done {
                if r == ref_local {
                    any.extend(set.iter().map(String::as_str).filter(|i| image(i)));
                }
            }
            any.len() as u64
        };
        crate::StoreCounts {
            images: (self.images.len() - self.videos.len()) as u64,
            thumbnails: with(&self.thumbnails),
            captions: by_ref("captionData"),
            embeddings: by_ref("vectorData"),
            poses: by_ref("poseData"),
            regions: by_ref("regionData"),
            depths: by_ref(crate::depth::REF_LOCAL),
            faces: by_ref(crate::face::REF_LOCAL),
        }
    }

    /// Learn from a batch of quads about to be, or just, inserted: a new
    /// image (its type, path, type and date arrive together at ingest), a
    /// stage's reference and the model on it, a ready mark, a caption's
    /// gate fields.
    pub fn apply_insert(&mut self, quads: &[Quad]) {
        let p = |q: &Quad| {
            q.predicate
                .as_str()
                .strip_prefix(PAN_NS)
                .map(str::to_string)
        };
        let subj = |q: &Quad| q.subject.to_string().trim_matches(['<', '>']).to_string();
        let lit = |q: &Quad| match &q.object {
            Term::Literal(l) => Some(l.value().to_string()),
            _ => None,
        };
        let iri_obj = |q: &Quad| match &q.object {
            Term::NamedNode(n) => Some(n.as_str().to_string()),
            _ => None,
        };
        // Pass one: what each subject says about itself.
        // Images and videos: both are rows; `is_video` says which.
        let mut is_image: HashSet<String> = HashSet::new();
        let mut is_video: HashSet<String> = HashSet::new();
        let mut fields: HashMap<String, HashMap<String, String>> = HashMap::new();
        let mut refs: Vec<(String, String, String)> = Vec::new();
        let mut models: HashMap<String, String> = HashMap::new();
        for q in quads {
            let s = subj(q);
            if q.predicate.as_str() == crate::RDF_TYPE {
                match iri_obj(q).as_deref().and_then(|o| o.strip_prefix(PAN_NS)) {
                    Some("Image") => {
                        is_image.insert(s.clone());
                        continue;
                    }
                    Some("Video") => {
                        is_video.insert(s.clone());
                        is_image.insert(s.clone());
                        continue;
                    }
                    _ => {}
                }
            }
            let Some(local) = p(q) else { continue };
            match local.as_str() {
                "mediaPath" | "mediaType" | "createdDate" | "updatedDate" => {
                    if let Some(v) = lit(q) {
                        fields.entry(s).or_default().insert(local, v);
                    }
                }
                "enrichmentModel" => {
                    if let Some(v) = lit(q) {
                        models.insert(s, v);
                    }
                }
                "enrichmentCompleteDate" => self.mark_complete(&s),
                "sceneObjects" => {
                    self.has_scene_objects.insert(s);
                }
                "longCaption" => {
                    self.has_long_caption.insert(s);
                }
                "isRejected" => {
                    if let Some(v) = lit(q) {
                        self.set_rejected(&s, v == "true");
                    }
                }
                "isPicked" => {
                    if let Some(v) = lit(q) {
                        self.set_picked(&s, v == "true");
                    }
                }
                "thumbnail" => {
                    self.thumbnails.insert(s);
                }
                l if REF_LOCALS.contains(&l) => {
                    if let Some(node) = iri_obj(q) {
                        refs.push((s, local, node));
                    }
                }
                _ => {}
            }
        }
        for s in is_image {
            let Some(f) = fields.get(&s) else { continue };
            if let (Some(path), Some(ty), Some(d)) =
                (f.get("mediaPath"), f.get("mediaType"), f.get("createdDate"))
            {
                self.add_image(ImageRow {
                    created_date: d.clone(),
                    id: crate::bare_id(&s),
                    iri: s.clone(),
                    media_path: path.clone(),
                    media_type: ty.clone(),
                    video: is_video.contains(&s),
                });
            }
        }
        for (s, f) in &fields {
            if let Some(u) = f.get("updatedDate") {
                self.set_updated(s, u);
            }
        }
        for (s, local, node) in refs {
            match models.get(&node) {
                Some(m) => self.mark_done(&local, m, &s),
                None => tracing::debug!(
                    image = %s,
                    reference = %local,
                    "a stage reference arrived without its model in the same batch; the next build catches it"
                ),
            }
        }
    }

    /// The images a stage still has to do, with the gate its reference
    /// property has always had (see [`Gate::for_ref`]).
    pub fn pending(
        &self,
        ref_local: &str,
        model: &str,
        limit: usize,
        since: Option<&str>,
    ) -> Vec<PendingItem> {
        self.pending_gated(ref_local, model, Gate::for_ref(ref_local), limit, since)
    }

    /// The images a stage still has to do: newest first, at or after the
    /// floor, without a record from this model, past `gate`.
    pub fn pending_gated(
        &self,
        ref_local: &str,
        model: &str,
        gate: Gate,
        limit: usize,
        since: Option<&str>,
    ) -> Vec<PendingItem> {
        let done = self.done.get(&(ref_local.to_string(), model.to_string()));
        let after: Vec<Option<&HashSet<String>>> = match &gate {
            Gate::After(need) => need.iter().map(|k| self.done.get(k)).collect(),
            _ => Vec::new(),
        };
        let want_videos = matches!(gate, Gate::Videos);
        let mut out = Vec::new();
        for r in &self.images {
            if out.len() >= limit {
                break;
            }
            if r.video != want_videos {
                continue;
            }
            if let Some(floor) = since {
                if r.created_date.as_str() < floor {
                    // Newest first: everything after this is older still.
                    break;
                }
            }
            if done.is_some_and(|d| d.contains(&r.iri))
                || self.rejected.contains(&r.iri)
                || (self.skip_picked && self.picked.contains(&r.iri))
            {
                continue;
            }
            let gated = match &gate {
                Gate::SceneObjects => !self.has_scene_objects.contains(&r.iri),
                Gate::LongCaption => !self.has_long_caption.contains(&r.iri),
                Gate::None | Gate::Videos => false,
                Gate::After(_) => !after.iter().all(|d| d.is_some_and(|d| d.contains(&r.iri))),
            };
            if gated {
                continue;
            }
            out.push(PendingItem {
                id: r.id.clone(),
                iri: r.iri.clone(),
                media_path: r.media_path.clone(),
                media_type: r.media_type.clone(),
            });
        }
        out
    }

    /// Images with a record for every required (reference, model) pair and
    /// no ready mark yet.
    pub fn complete_candidates(&self, required: &[(String, String)], limit: usize) -> Vec<String> {
        // Nothing required means nothing has been done, not that everything
        // has: with no stage enabled no image is complete.
        if required.is_empty() {
            return Vec::new();
        }
        let sets: Vec<Option<&HashSet<String>>> = required
            .iter()
            .map(|(l, m)| self.done.get(&(l.clone(), m.clone())))
            .collect();
        let mut out = Vec::new();
        for r in &self.images {
            if out.len() >= limit {
                break;
            }
            if r.video || self.complete.contains(&r.iri) {
                continue;
            }
            if sets.iter().all(|s| s.is_some_and(|s| s.contains(&r.iri))) {
                out.push(r.id.clone());
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn row(d: &str, id: &str) -> ImageRow {
        ImageRow {
            created_date: d.into(),
            iri: format!("https://subtexture.org/pan/Image/{id}"),
            id: id.into(),
            media_path: format!("image/img/source/{id}.png"),
            media_type: "image/png".into(),
            video: false,
        }
    }

    #[test]
    fn newest_first_then_iri_and_the_floor_stops_the_walk() {
        let mut w = WorkIndex::default();
        w.add_image(row("2026-09-01T00:00:00-07:00", "aaa"));
        w.add_image(row("2026-09-03T00:00:00-07:00", "ccc"));
        w.add_image(row("2026-09-02T00:00:00-07:00", "bbb"));
        w.add_image(row("2026-09-02T00:00:00-07:00", "abb"));
        w.add_image(row("2026-09-03T00:00:00-07:00", "ccc")); // twice: once
        let ids: Vec<String> = w
            .pending("poseData", "m", 10, None)
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids, ["ccc", "abb", "bbb", "aaa"]);
        let ids: Vec<String> = w
            .pending("poseData", "m", 10, Some("2026-09-02T00:00:00-07:00"))
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids, ["ccc", "abb", "bbb"], "the floor is inclusive");
        w.mark_done("poseData", "m", "https://subtexture.org/pan/Image/ccc");
        let ids: Vec<String> = w
            .pending("poseData", "m", 2, None)
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(ids, ["abb", "bbb"], "done is skipped, limit holds");
        assert_eq!(w.pending("poseData", "other-model", 1, None)[0].id, "ccc");
    }

    #[test]
    fn counts_are_images_with_a_record_from_any_model() {
        let mut w = WorkIndex::default();
        for id in ["aaa", "bbb", "ccc"] {
            w.add_image(row("2026-09-01T00:00:00-07:00", id));
        }
        let iri = |id: &str| format!("https://subtexture.org/pan/Image/{id}");
        // Two models write the same reference: an image counts once.
        w.mark_done("vectorData", "m1", &iri("aaa"));
        w.mark_done("vectorData", "m2", &iri("aaa"));
        w.mark_done("vectorData", "m2", &iri("bbb"));
        w.mark_done("captionData", "c", &iri("ccc"));
        w.mark_thumbnail(&iri("aaa"));
        // A record for an image the list does not hold is not counted.
        w.mark_done("captionData", "c", &iri("zzz"));
        let c = w.counts();
        assert_eq!((c.images, c.embeddings, c.captions, c.thumbnails, c.poses), (3, 2, 1, 1, 0));
        w.forget("captionData", "c", &iri("ccc"));
        w.remove_image(&iri("aaa"));
        let c = w.counts();
        assert_eq!((c.images, c.embeddings, c.captions, c.thumbnails), (2, 1, 0, 0));
    }

    #[test]
    fn the_changes_feed_is_in_date_order_from_the_floor() {
        let mut w = WorkIndex::default();
        for id in ["aaa", "bbb", "ccc"] {
            w.add_image(row("2026-09-01T00:00:00-07:00", id));
        }
        let iri = |id: &str| format!("https://subtexture.org/pan/Image/{id}");
        w.set_updated(&iri("aaa"), "2026-09-03T00:00:00-07:00");
        w.set_updated(&iri("bbb"), "2026-09-02T00:00:00-07:00");
        // The same instant in another zone sorts with it, then by IRI.
        w.set_updated(&iri("ccc"), "2026-09-02T07:00:00+00:00");
        // Not an image the list holds: ignored.
        w.set_updated(&iri("zzz"), "2026-09-09T00:00:00-07:00");
        let at = |s: &str| DateTime::parse_from_rfc3339(s).unwrap();
        let ids = |v: Vec<(String, String)>| v.into_iter().map(|(i, _)| crate::bare_id(&i)).collect::<Vec<_>>();
        assert_eq!(ids(w.updated_since(at("2026-09-01T00:00:00-07:00"))), ["bbb", "ccc", "aaa"]);
        assert_eq!(ids(w.updated_since(at("2026-09-02T00:00:01-07:00"))), ["aaa"]);
        // A new date replaces the old one; a removed image leaves the feed.
        w.set_updated(&iri("bbb"), "2026-09-04T00:00:00-07:00");
        w.remove_image(&iri("aaa"));
        let v = w.updated_since(at("2026-09-02T00:00:01-07:00"));
        assert_eq!(v, [(iri("bbb"), "2026-09-04T00:00:00-07:00".to_string())]);
    }

    #[test]
    fn videos_go_only_to_a_video_stage_and_stay_out_of_image_counts() {
        let mut w = WorkIndex::default();
        w.add_image(row("2026-09-01T00:00:00-07:00", "img"));
        w.add_images(vec![ImageRow { video: true, media_type: "video/mp4".into(), ..row("2026-09-02T00:00:00-07:00", "vid") }]);
        let ids = |w: &WorkIndex, g: Gate| w.pending_gated("vectorData", "m", g, 10, None).into_iter().map(|p| p.id).collect::<Vec<_>>();
        assert_eq!(ids(&w, Gate::None), ["img"], "an image stage never sees a video");
        assert_eq!(ids(&w, Gate::Videos), ["vid"], "a video stage sees only videos");
        let iri = |id: &str| format!("https://subtexture.org/pan/Image/{id}");
        w.mark_done("vectorData", "m", &iri("vid"));
        w.set_updated(&iri("vid"), "2026-09-03T00:00:00-07:00");
        let c = w.counts();
        assert_eq!((c.images, c.embeddings), (1, 0));
        assert!(w.updated_since(DateTime::parse_from_rfc3339("2026-09-01T00:00:00-07:00").unwrap()).is_empty());
        assert!(w.complete_candidates(&[("vectorData".into(), "m".into())], 10).is_empty());
        assert!(ids(&w, Gate::Videos).is_empty(), "done is done for a video too");
    }

    #[test]
    fn bulk_add_orders_the_same_as_one_at_a_time_and_skips_known() {
        let mut one = WorkIndex::default();
        let mut bulk = WorkIndex::default();
        let rows: Vec<ImageRow> = (0..500u32)
            .map(|i| {
                row(
                    &format!("2026-09-{:02}T00:00:{:02}-07:00", 1 + i % 28, i % 60),
                    &format!("id{:03}", (i * 7919) % 500),
                )
            })
            .collect();
        for r in rows.clone() {
            one.add_image(r);
        }
        bulk.add_images(rows.clone());
        bulk.add_images(rows[..10].to_vec());
        let a: Vec<String> = one
            .pending("poseData", "m", 1000, None)
            .into_iter()
            .map(|p| p.id)
            .collect();
        let b: Vec<String> = bulk
            .pending("poseData", "m", 1000, None)
            .into_iter()
            .map(|p| p.id)
            .collect();
        assert_eq!(a, b);
        assert_eq!(bulk.images(), one.images());
    }

    #[test]
    fn gates_ready_marks_and_removal() {
        let mut w = WorkIndex::default();
        w.add_image(row("2026-09-01T00:00:00-07:00", "aaa"));
        assert!(
            w.pending("regionData", "sam3", 5, None).is_empty(),
            "no scene objects yet"
        );
        assert!(
            w.pending("vectorData", "e", 5, None).is_empty(),
            "no long caption yet"
        );
        w.set_needs("https://subtexture.org/pan/Image/aaa", true, false);
        assert_eq!(w.pending("regionData", "sam3", 5, None).len(), 1);
        assert!(w.pending("vectorData", "e", 5, None).is_empty());
        assert_eq!(
            w.pending_gated("vectorData", "dino", Gate::None, 5, None).len(),
            1,
            "a pixels-only embedder does not wait for the caption"
        );
        let after = Gate::After(vec![("poseData".into(), "m".into()), ("depthData".into(), "d".into())]);
        assert!(w.pending_gated("vectorData", "geo", after.clone(), 5, None).is_empty(), "nothing has run");
        let req = vec![("poseData".to_string(), "m".to_string())];
        assert!(w.complete_candidates(&req, 5).is_empty());
        w.mark_done("poseData", "m", "https://subtexture.org/pan/Image/aaa");
        assert_eq!(w.complete_candidates(&req, 5), ["aaa"]);
        assert!(w.pending_gated("vectorData", "geo", after.clone(), 5, None).is_empty(), "depth has not run");
        w.mark_done("depthData", "d", "https://subtexture.org/pan/Image/aaa");
        assert_eq!(w.pending_gated("vectorData", "geo", after, 5, None).len(), 1, "both ran");
        assert!(
            w.complete_candidates(&[], 5).is_empty(),
            "no stage enabled: nothing is complete"
        );
        w.mark_complete("https://subtexture.org/pan/Image/aaa");
        assert!(w.complete_candidates(&req, 5).is_empty());
        w.remove_image("https://subtexture.org/pan/Image/aaa");
        assert_eq!(w.images(), 0);
        assert!(w.pending("regionData", "sam3", 5, None).is_empty());
    }
}
