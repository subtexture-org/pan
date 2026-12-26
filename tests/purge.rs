//! Purging rejected media: everything of it leaves the store's folder, and
//! the check afterwards finds nothing.

use pan::Pan;
use std::collections::HashSet;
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

fn unit(seed: f32) -> Vec<f32> {
    let v: Vec<f32> = (0..8).map(|i| seed + i as f32).collect();
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.into_iter().map(|x| x / n).collect()
}

fn reject(store: &Pan, id: &str) {
    store.set_fields(id, &[("isRejected".into(), serde_json::json!(true))]).unwrap();
}

#[test]
fn a_purge_leaves_no_trace_of_rejected_media_and_keeps_everything_else() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let store = Pan::open(&root).unwrap();
    let gone = store.put(&jpeg(1), Some("image/jpeg")).unwrap();
    let keeper = store.put(&jpeg(2), Some("image/jpeg")).unwrap();
    let trashed = store.put(&jpeg(3), Some("image/jpeg")).unwrap();
    store.add_vector(&gone.id, "test-idx", &unit(1.0)).unwrap();
    store.add_vector(&keeper.id, "test-idx", &unit(40.0)).unwrap();
    store.add_vector(&gone.id, "only-gone", &unit(2.0)).unwrap();
    let set = store.imageset_create(Some("a set")).unwrap();
    store.imageset_add(&set.id, &gone.id).unwrap();
    store.imageset_add(&set.id, &keeper.id).unwrap();
    // Something else points at it.
    store
        .set_fields(&keeper.id, &[("relatedToId".into(), serde_json::json!(format!("<pan/Image/{}>", gone.id)))])
        .unwrap();
    reject(&store, &gone.id);
    store.delete(&trashed.id).unwrap();
    // A file the graph does not name, and a copy of the graph Pan does not use.
    let stray = store.layout.media_root.join(format!("20260101-000000-{}.leftover.json", gone.id));
    std::fs::write(&stray, "{}").unwrap();
    let kept_copy = store.layout.pocket.join("oxigraph.before-address-move");
    std::fs::create_dir_all(&kept_copy).unwrap();
    std::fs::write(kept_copy.join("000001.sst"), format!("old copy naming {}", gone.id)).unwrap();

    let plan = store.purge_plan_rejected().unwrap();
    assert_eq!(plan.ids, vec![gone.id.clone()]);
    assert_eq!(plan.stray, 1, "{:?}", plan.files);
    assert!(plan.incoming >= 1, "the keeper's link to it is counted");
    assert_eq!(plan.vectors, 2);
    assert_eq!(plan.trash.len(), 1);
    assert_eq!(plan.leftovers, vec![kept_copy.clone()]);
    assert!(plan.indexes.contains(&"test-idx".to_string()) && plan.indexes.contains(&"only-gone".to_string()));
    // The plan changes nothing.
    assert!(stray.exists() && kept_copy.exists());
    assert!(store.get(&gone.id).is_ok());

    let reopen = || Pan::open(&root);
    let report = pan::purge::purge(store, &plan, &reopen, &|_| {}).unwrap();
    assert!(report.check.found.is_empty());
    assert!(report.check.files > 0 && report.check.statements > 0);
    assert_eq!(report.statements_before - report.statements_after, plan.statements.len());

    let store = Pan::open(&root).unwrap();
    // Nothing of it, anywhere under the folder.
    for f in walk(&root) {
        assert!(!f.to_string_lossy().contains(&gone.id), "a file named with it is left: {}", f.display());
        if !f.starts_with(&store.layout.oxigraph_root) {
            let bytes = std::fs::read(&f).unwrap();
            assert!(
                !bytes.windows(gone.id.len()).any(|w| w == gone.id.as_bytes()),
                "{} still holds its id",
                f.display()
            );
        }
    }
    assert!(store.get(&gone.id).is_err());
    assert!(!kept_copy.exists());
    assert!(store.trash_list().unwrap().is_empty());
    assert!(!store.layout.hnsw_root.join("only-gone").exists(), "an index left empty is removed");
    // Everything else is as it was.
    assert!(store.get(&keeper.id).is_ok());
    let hits = store.search("", &unit(40.0), 5, "test-idx", None).unwrap();
    assert_eq!(hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>(), vec![keeper.id.clone()]);
    let members: HashSet<String> = store.imageset_members(&set.id).unwrap().into_iter().map(|m| pan::bare_id(&m)).collect();
    assert_eq!(members, HashSet::from([keeper.id.clone()]));
    // The rewritten index has an empty journal.
    let journal = store.layout.hnsw_root.join("test-idx").join("added.journal");
    assert!(!journal.exists() || std::fs::metadata(&journal).unwrap().len() == 0);
}

#[test]
fn a_trace_the_purge_cannot_remove_fails_it_loudly() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let store = Pan::open(&root).unwrap();
    let gone = store.put(&jpeg(1), Some("image/jpeg")).unwrap();
    let keeper = store.put(&jpeg(2), Some("image/jpeg")).unwrap();
    reject(&store, &gone.id);
    // Text about another image that names it: not a link, so not removed.
    store
        .set_fields(&keeper.id, &[("title".into(), serde_json::json!(format!("a twin of {}", gone.id)))])
        .unwrap();
    let plan = store.purge_plan_rejected().unwrap();
    let reopen = || Pan::open(&root);
    let err = pan::purge::purge(store, &plan, &reopen, &|_| {}).unwrap_err().to_string();
    assert!(err.contains("traces of the purged media are still in the store"), "{err}");
    assert!(err.contains(&gone.id), "{err}");
}

#[test]
fn a_purge_without_rejected_media_empties_the_whole_trash_and_finds_no_trace() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path().to_path_buf();
    let store = Pan::open(&root).unwrap();
    let deleted = store.put(&jpeg(1), Some("image/jpeg")).unwrap();
    let keeper = store.put(&jpeg(2), Some("image/jpeg")).unwrap();
    store.add_vector(&deleted.id, "test-idx", &unit(1.0)).unwrap();
    store.add_vector(&keeper.id, "test-idx", &unit(40.0)).unwrap();
    store.delete(&deleted.id).unwrap();
    // A trash folder with no note, and a loose file: in the trash all the same.
    let broken = store.trash_root().join("zzzz2345");
    std::fs::create_dir_all(broken.join("files")).unwrap();
    std::fs::write(broken.join("files/x.png"), b"left behind").unwrap();
    std::fs::write(store.trash_root().join("loose.txt"), b"loose").unwrap();

    let plan = store.purge_plan(&[]).unwrap();
    assert!(plan.ids.is_empty() && plan.files.is_empty());
    assert_eq!(plan.trash.len(), 3, "{:?}", plan.trash);
    assert!(plan.trashed.contains(&deleted.id) && plan.trashed.contains(&"zzzz2345".to_string()));

    let reopen = || Pan::open(&root);
    let report = pan::purge::purge(store, &plan, &reopen, &|_| {}).unwrap();
    assert!(report.check.found.is_empty());
    assert_eq!(report.statements_before, report.statements_after);

    let store = Pan::open(&root).unwrap();
    assert!(!store.trash_root().exists(), "the whole trash folder is gone");
    for f in walk(&root) {
        assert!(!f.to_string_lossy().contains(&deleted.id), "{}", f.display());
    }
    let hits = store.search("", &unit(40.0), 5, "test-idx", None).unwrap();
    assert_eq!(hits.iter().map(|h| h.id.clone()).collect::<Vec<_>>(), vec![keeper.id.clone()]);
}
