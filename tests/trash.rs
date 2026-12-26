//! The trash. Deleting a media object moves everything
//! that belongs to it out of the store, the file it arrived as included, and
//! leaves it restorable for a while. Emptying the trash, or its age, is what
//! removes it from disk.

use pan::Pan;
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

fn jpeg(seed: u8) -> Vec<u8> {
    let img = image::RgbImage::from_fn(24, 16, |x, y| image::Rgb([seed, (x * 9) as u8, (y * 13) as u8]));
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 92)
        .encode_image(&img)
        .unwrap();
    out
}

fn walk(dir: &Path) -> Vec<PathBuf> {
    let mut out = Vec::new();
    let mut stack = vec![dir.to_path_buf()];
    while let Some(d) = stack.pop() {
        let Ok(rd) = std::fs::read_dir(&d) else { continue };
        for e in rd.filter_map(|e| e.ok()) {
            let p = e.path();
            if p.is_dir() {
                stack.push(p);
            } else {
                out.push(p);
            }
        }
    }
    out.sort();
    out
}

/// Every fact about a media object except the date its file was last
/// written, which a restore moves on purpose.
fn facts(store: &Pan, id: &str) -> BTreeMap<String, Vec<String>> {
    store
        .facts_for(id)
        .unwrap()
        .into_iter()
        .filter(|(p, _)| !p.ends_with("/updatedDate"))
        .map(|(p, mut v)| {
            v.sort();
            (p, v)
        })
        .collect()
}

fn unit(seed: f32) -> Vec<f32> {
    let v: Vec<f32> = (0..8).map(|i| seed + i as f32).collect();
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.into_iter().map(|x| x / n).collect()
}

#[test]
fn a_deleted_image_leaves_the_store_whole_and_comes_back_whole() {
    let dir = tempfile::tempdir().unwrap();
    let store = Pan::open(dir.path()).unwrap();
    // A JPEG arrival: Pan works from a PNG and keeps the JPEG beside it.
    let a = store.put(&jpeg(1), Some("image/jpeg")).unwrap();
    let keeper = store.put(&jpeg(2), Some("image/jpeg")).unwrap();
    store.add_vector(&a.id, "test-idx", &unit(1.0)).unwrap();
    store.add_vector(&keeper.id, "test-idx", &unit(40.0)).unwrap();
    let set = store.imageset_create(Some("a set")).unwrap();
    store.imageset_add(&set.id, &a.id).unwrap();

    let before_files = walk(&store.layout.media_root);
    let before_facts = facts(&store, &a.id);
    assert!(
        before_files.iter().any(|p| p.to_string_lossy().contains("/original/") && p.to_string_lossy().contains(&a.id)),
        "the JPEG as it arrived is kept: {before_files:?}"
    );

    // The plan says what would go and changes nothing.
    let plan = store.delete_plan(&a.id).unwrap();
    assert!(plan.files.iter().any(|f| f.contains("/original/")), "{:?}", plan.files);
    assert_eq!(plan.sets, vec![format!("<pan/ImageSet/{}>", set.id)]);
    assert_eq!(plan.vectors.len(), 1);
    assert_eq!(walk(&store.layout.media_root), before_files);
    assert_eq!(facts(&store, &a.id), before_facts);
    assert!(store.trash_list().unwrap().is_empty());

    // Deleted: nothing of it is left under the media root, the original
    // included; no fact, no search hit, no membership.
    let gone = store.delete_by(&a.id, Some("https://subtexture.org/soul/Soul/someone"), Some("some-ui")).unwrap();
    assert_eq!(gone.files, plan.files);
    let left = walk(&store.layout.media_root);
    assert!(
        left.iter().all(|p| !p.to_string_lossy().contains(&a.id)),
        "a file of the deleted image is still in the store: {left:?}"
    );
    assert!(left.iter().any(|p| p.to_string_lossy().contains(&keeper.id)), "the other image is untouched");
    assert!(store.facts_for(&a.id).unwrap().is_empty());
    assert!(store.get(&a.id).is_err());
    let hits = store.search("", &unit(1.0), 5, "test-idx", None).unwrap();
    assert!(hits.iter().all(|h| h.id != a.id), "a deleted image is not a search hit");
    assert!(store.imageset_members(&set.id).unwrap().is_empty());

    // It is in the trash, with who asked, and the trash is not in the graph.
    let listed = store.trash_list().unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].id, format!("<pan/Image/{}>", a.id));
    assert_eq!(listed[0].trashed_by.as_deref(), Some("https://subtexture.org/soul/Soul/someone"));
    assert_eq!(listed[0].trashed_through.as_deref(), Some("some-ui"));
    assert_eq!(walk(&store.trash_root().join(&a.id).join("files")).len(), plan.files.len());
    // Deleting it again is "not found", as for anything that is not there.
    assert!(store.delete(&a.id).unwrap_err().to_string().contains("not found"));

    // Restored: every file where it was, every fact as it was, back in
    // search and back in its set; the trash holds nothing.
    let back = store.trash_restore(&a.id).unwrap();
    assert_eq!((back.files, back.vectors), (plan.files.len(), 1));
    assert!(back.missing_sets.is_empty());
    assert_eq!(walk(&store.layout.media_root), before_files);
    assert_eq!(facts(&store, &a.id), before_facts);
    assert!(store.get(&a.id).is_ok());
    let hits = store.search("", &unit(1.0), 5, "test-idx", None).unwrap();
    assert_eq!(hits[0].id, a.id, "the restored image is the nearest hit again");
    assert_eq!(store.imageset_members(&set.id).unwrap().len(), 1);
    assert!(store.trash_list().unwrap().is_empty());
    assert!(!store.trash_root().join(&a.id).exists());
    assert!(store.trash_restore(&a.id).unwrap_err().to_string().contains("not found in the trash"));
}

#[test]
fn a_restore_survives_a_restart_and_names_a_set_that_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let id;
    let set_id;
    {
        let store = Pan::open(dir.path()).unwrap();
        let a = store.put(&jpeg(3), Some("image/jpeg")).unwrap();
        let set = store.imageset_create(Some("short lived")).unwrap();
        store.imageset_add(&set.id, &a.id).unwrap();
        store.delete(&a.id).unwrap();
        // The set is deleted while the image sits in the trash.
        store.imageset_delete(&set.id).unwrap();
        id = a.id;
        set_id = set.id;
    }
    // A new process: the trash is files, so it is still there.
    let store = Pan::open(dir.path()).unwrap();
    assert_eq!(store.trash_list().unwrap().len(), 1);
    let back = store.trash_restore(&id).unwrap();
    assert_eq!(back.missing_sets, vec![format!("<pan/ImageSet/{set_id}>")]);
    assert!(store.get(&id).is_ok());
}

#[test]
fn old_trash_is_removed_for_good() {
    let dir = tempfile::tempdir().unwrap();
    let store = Pan::open(dir.path()).unwrap();
    let old = store.put(&jpeg(4), Some("image/jpeg")).unwrap();
    let fresh = store.put(&jpeg(5), Some("image/jpeg")).unwrap();
    store.delete(&old.id).unwrap();
    store.delete(&fresh.id).unwrap();
    // Make one of them 31 days old.
    let note = store.trash_root().join(&old.id).join("trashed.json");
    let mut v: serde_json::Value = serde_json::from_str(&std::fs::read_to_string(&note).unwrap()).unwrap();
    v["trashed_date"] = serde_json::json!((chrono::Local::now() - chrono::Duration::days(31))
        .to_rfc3339_opts(chrono::SecondsFormat::Secs, false));
    std::fs::write(&note, serde_json::to_string(&v).unwrap()).unwrap();

    let purged = store.trash_purge(30).unwrap();
    assert_eq!(purged.len(), 1);
    assert_eq!(purged[0].id, format!("<pan/Image/{}>", old.id));
    assert!(!store.trash_root().join(&old.id).exists(), "every file of it is gone from disk");
    assert_eq!(store.trash_list().unwrap().len(), 1, "the fresh one stays");
    assert!(walk(&store.layout.media_root).is_empty(), "neither image left anything in the store");
}

#[test]
fn a_delete_reaches_an_index_that_lives_only_in_its_journal() {
    let dir = tempfile::tempdir().unwrap();
    let id = {
        let store = Pan::open(dir.path()).unwrap();
        let a = store.put(&jpeg(6), Some("image/jpeg")).unwrap();
        store.add_vector(&a.id, "journal-only", &unit(3.0)).unwrap();
        a.id
    };
    // As pand leaves an index between a crash and its first save: no index
    // file and no key map, only the journal's one record.
    let idx = dir.path().join("_ignore/hnsw/journal-only");
    std::fs::remove_file(idx.join("index.usearch")).unwrap();
    std::fs::remove_file(idx.join("keymap.json")).unwrap();
    let mut record = Vec::new();
    record.extend_from_slice(&(id.len() as u32).to_le_bytes());
    record.extend_from_slice(id.as_bytes());
    let v = unit(3.0);
    record.extend_from_slice(&(v.len() as u32).to_le_bytes());
    for x in &v {
        record.extend_from_slice(&x.to_le_bytes());
    }
    std::fs::write(idx.join("added.journal"), record).unwrap();
    assert!(Pan::open(dir.path()).unwrap().stored_vector(&id, "journal-only").unwrap().is_some());
    // Saved again on that close, so made journal-only once more.
    std::fs::remove_file(idx.join("index.usearch")).ok();
    std::fs::remove_file(idx.join("keymap.json")).ok();
    let mut again = Vec::new();
    again.extend_from_slice(&(id.len() as u32).to_le_bytes());
    again.extend_from_slice(id.as_bytes());
    again.extend_from_slice(&(v.len() as u32).to_le_bytes());
    for x in &v {
        again.extend_from_slice(&x.to_le_bytes());
    }
    std::fs::write(idx.join("added.journal"), again).unwrap();
    {
        // Opened again, the index is not in memory until something asks.
        let store = Pan::open(dir.path()).unwrap();
        store.delete(&id).unwrap();
    }
    let store = Pan::open(dir.path()).unwrap();
    assert!(store.stored_vector(&id, "journal-only").unwrap().is_none(), "the deleted image's vector is out after a restart");
}
