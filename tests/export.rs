//! Export: the members of a set are copied into another store whole, under
//! that store's addresses, and nothing is computed again.

use pan::Pan;
use std::path::{Path, PathBuf};

fn jpeg(seed: u8) -> Vec<u8> {
    let img = image::RgbImage::from_fn(24, 16, |x, y| image::Rgb([seed, (x * 9) as u8, (y * 13) as u8]));
    let mut out = Vec::new();
    image::codecs::jpeg::JpegEncoder::new_with_quality(&mut out, 92)
        .encode_image(&img)
        .unwrap();
    out
}

fn unit(seed: f32) -> Vec<f32> {
    let v: Vec<f32> = (0..8).map(|i| seed + i as f32).collect();
    let n = v.iter().map(|x| x * x).sum::<f32>().sqrt();
    v.into_iter().map(|x| x / n).collect()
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
                out.push(p.strip_prefix(dir).unwrap().to_path_buf());
            }
        }
    }
    out.sort();
    out
}

/// A store whose repo declares a squad and username, so its addresses have
/// their own root.
fn scoped_store(dir: &Path) -> Pan {
    std::fs::create_dir_all(dir.join(".lex")).unwrap();
    std::fs::write(dir.join(".lex/repo.yml"), "squad: tsquad\nusername: tsoul\n").unwrap();
    Pan::open(&dir.join(".pan")).unwrap()
}

#[test]
fn a_set_is_copied_whole_under_the_other_stores_addresses() {
    let a_dir = tempfile::tempdir().unwrap();
    let b_dir = tempfile::tempdir().unwrap();
    let from = scoped_store(a_dir.path());
    let to = Pan::open(b_dir.path()).unwrap();
    assert_ne!(from.addresses().root(), to.addresses().root());

    let a = from.put(&jpeg(1), Some("image/jpeg")).unwrap();
    let b = from.put(&jpeg(2), Some("image/jpeg")).unwrap();
    let left_out = from.put(&jpeg(3), Some("image/jpeg")).unwrap();
    from.add_vector(&a.id, "test-idx", &unit(1.0)).unwrap();
    from.add_vector(&b.id, "test-idx", &unit(40.0)).unwrap();
    let set = from.imageset_create(Some("the vetted ones")).unwrap();
    let other = from.imageset_create(Some("another set")).unwrap();
    from.imageset_add(&set.id, &a.id).unwrap();
    from.imageset_add(&set.id, &b.id).unwrap();
    from.imageset_add(&other.id, &a.id).unwrap();

    // A dry run counts and writes nothing.
    let dry = from.export_imageset(&set.id, &to, 100, true).unwrap();
    assert_eq!(dry.copied.len(), 2);
    assert!(walk(&to.layout.media_root).is_empty());
    assert!(to.imageset_get(&set.id).unwrap().is_none());

    // One at a time: the first call copies one and says one remains.
    let first = from.export_imageset(&set.id, &to, 1, false).unwrap();
    assert_eq!((first.copied.len(), first.remaining, first.already), (1, 1, 0), "{first:?}");
    let second = from.export_imageset(&set.id, &to, 1, false).unwrap();
    assert_eq!((second.copied.len(), second.remaining, second.already), (1, 0, 1), "{second:?}");
    let again = from.export_imageset(&set.id, &to, 100, false).unwrap();
    assert_eq!((again.copied.len(), again.already), (0, 2), "running it again copies nothing");

    // Every file of the two members is there at the same place; the one
    // left out is not.
    let theirs = walk(&to.layout.media_root);
    for id in [&a.id, &b.id] {
        let src: Vec<_> = walk(&from.layout.media_root).into_iter().filter(|p| p.to_string_lossy().contains(id.as_str())).collect();
        assert!(!src.is_empty());
        for p in &src {
            assert!(theirs.contains(p), "{} was not copied", p.display());
        }
    }
    assert!(theirs.iter().all(|p| !p.to_string_lossy().contains(&left_out.id)));

    // The set is there with its description, holding exactly the two; the
    // other set of the source store is not.
    let copied_set = to.imageset_get(&set.id).unwrap().unwrap();
    assert_eq!(copied_set.description.as_deref(), Some("the vetted ones"));
    let mut members = to.imageset_members(&set.id).unwrap();
    members.sort();
    let mut want = vec![to.addresses().instance_iri("Image", &a.id), to.addresses().instance_iri("Image", &b.id)];
    want.sort();
    assert_eq!(members, want);
    assert!(to.imageset_get(&other.id).unwrap().is_none());

    // The facts are the source's, under the other store's root; none names
    // the source store's root except a link to something not exported.
    let facts = to.facts_for(&a.id).unwrap();
    assert!(!facts.is_empty());
    let from_root = from.addresses().root();
    for (p, vals) in &facts {
        for v in vals {
            assert!(!v.contains(from_root), "{p} = {v} still names the source store");
        }
    }

    // Search finds it in the other store with the vector it had.
    let hits = to.search("", &unit(1.0), 1, "test-idx", None).unwrap();
    assert_eq!(hits[0].id, a.id);

    // Every copied record file speaks of the other store's graph.
    for p in theirs.iter().filter(|p| p.extension().is_some_and(|e| e == "nq")) {
        let text = std::fs::read_to_string(to.layout.media_root.join(p)).unwrap();
        assert!(!text.contains(from_root), "{} still names the source store", p.display());
    }
}

#[test]
fn an_id_the_other_store_uses_is_skipped_and_named() {
    let a_dir = tempfile::tempdir().unwrap();
    let b_dir = tempfile::tempdir().unwrap();
    let from = Pan::open(a_dir.path()).unwrap();
    let to = scoped_store(b_dir.path());
    let a = from.put(&jpeg(4), Some("image/jpeg")).unwrap();
    let set = from.imageset_create(None).unwrap();
    from.imageset_add(&set.id, &a.id).unwrap();
    // The same picture already put into the other store on its own, outside
    // the set: same bytes, so it could only clash if ids collide, which
    // they do not; make the clash by exporting a copy first, then taking it
    // out of the set.
    let first = from.export_imageset(&set.id, &to, 10, false).unwrap();
    assert_eq!(first.copied.len(), 1);
    to.mediaset_remove(&pan::imageset::IMAGESET, &set.id, &a.id).unwrap();
    let again = from.export_imageset(&set.id, &to, 10, false).unwrap();
    assert_eq!(again.copied.len(), 0);
    assert_eq!(again.skipped.len(), 1, "{again:?}");
    assert!(again.skipped[0].reason.contains("already uses the id"), "{}", again.skipped[0].reason);

    assert!(from.export_imageset(&set.id, &from, 10, false).is_err(), "a store does not export into itself");
}

/// The face fixture with its one face twice, the second vector reversed so
/// the two are told apart.
fn two_faces() -> (pan::face::FaceAnswer, serde_json::Value) {
    let mut v: serde_json::Value = serde_json::from_str(include_str!("fixtures/face/answer.json")).unwrap();
    let face = v["faces"][0].clone();
    let mut second = face.clone();
    let mut emb = second["embedding"].as_array().unwrap().clone();
    emb.reverse();
    second["embedding"] = serde_json::Value::Array(emb);
    v["faces"] = serde_json::json!([face, second]);
    (serde_json::from_value(v.clone()).unwrap(), v)
}

#[test]
fn faces_come_along_with_their_vectors_and_are_not_pending_again() {
    const MODEL: &str = "buffalo-l";
    let a_dir = tempfile::tempdir().unwrap();
    let b_dir = tempfile::tempdir().unwrap();
    let from = scoped_store(a_dir.path());
    let to = Pan::open(b_dir.path()).unwrap();
    let a = from.put(&jpeg(5), Some("image/jpeg")).unwrap();
    let (answer, raw) = two_faces();
    from.write_face(&a.id, MODEL, &answer, &raw).unwrap();
    let set = from.imageset_create(None).unwrap();
    from.imageset_add(&set.id, &a.id).unwrap();
    assert!(!from.pending_for(pan::face::REF_LOCAL, MODEL, 10, None).unwrap().iter().any(|p| p.id == a.id));

    let out = from.export_imageset(&set.id, &to, 10, false).unwrap();
    assert_eq!(out.copied.len(), 1, "{out:?}");
    assert_eq!(out.vectors, 2, "both face vectors are indexed in the other store: {out:?}");

    // Done there too: the face stage has nothing to do for it.
    assert!(!to.pending_for(pan::face::REF_LOCAL, MODEL, 10, None).unwrap().iter().any(|p| p.id == a.id));
    let stats: std::collections::BTreeMap<String, usize> = to.index_stats().into_iter().map(|(n, s)| (n, s.count)).collect();
    assert_eq!(stats.get(MODEL), Some(&2), "{stats:?}");
    // A face found in the source store is found in the other one.
    let face_vec = from.stored_vector(&first_face(&from), MODEL).unwrap().unwrap();
    let hits = to.search("", &face_vec, 1, MODEL, None).unwrap();
    assert!(!hits.is_empty());
}

/// The id of one Face record in the store.
fn first_face(store: &Pan) -> String {
    match store.query("SELECT ?f WHERE { ?f a pan:Face } LIMIT 1").unwrap() {
        oxigraph::sparql::QueryResults::Solutions(mut s) => {
            let t = s.next().unwrap().unwrap().get("f").unwrap().to_string();
            t.trim_matches(|c| c == '<' || c == '>').rsplit('/').next().unwrap().to_string()
        }
        _ => panic!("not a select"),
    }
}

#[test]
fn a_link_to_another_member_is_kept_and_a_link_back_to_the_source_is_not() {
    let a_dir = tempfile::tempdir().unwrap();
    let b_dir = tempfile::tempdir().unwrap();
    let from = scoped_store(a_dir.path());
    let to = Pan::open(b_dir.path()).unwrap();
    let a = from.put(&jpeg(6), Some("image/jpeg")).unwrap();
    let twin = from.put(&jpeg(7), Some("image/jpeg")).unwrap();
    let outside = from.put(&jpeg(8), Some("image/jpeg")).unwrap();
    for other in [&twin.id, &outside.id] {
        from.set_fields(&a.id, &[("relatedToId".into(), serde_json::json!(format!("<pan/Image/{other}>")))]).unwrap();
    }
    let set = from.imageset_create(None).unwrap();
    from.imageset_add(&set.id, &a.id).unwrap();
    from.imageset_add(&set.id, &twin.id).unwrap();

    from.export_imageset(&set.id, &to, 10, false).unwrap();
    let links: Vec<String> = to
        .facts_for(&a.id)
        .unwrap()
        .into_iter()
        .filter(|(p, _)| p.ends_with("/relatedToId"))
        .flat_map(|(_, v)| v)
        .collect();
    assert!(links.contains(&to.addresses().instance_iri("Image", &twin.id)), "{links:?}");
    assert!(links.contains(&to.addresses().instance_iri("ImageSet", &set.id)), "{links:?}");
    assert!(links.iter().all(|l| !l.contains(&outside.id)), "a link back to an image left out: {links:?}");
    assert!(links.iter().all(|l| !l.starts_with(from.addresses().root())), "{links:?}");
}
