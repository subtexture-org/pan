//! The signals pand works out itself (`signals.rs`),
//! through a real store: each reads the records another stage wrote, lands
//! a vector in its own index under the IMAGE's id, and an image with
//! nothing to measure gets a reference with no record, so it is done.

use pan::enrich::EnrichmentRecord;
use pan::face::FaceAnswer;
use pan::work::Gate;
use pan::Pan;

const FIXTURE: &str = include_str!("fixtures/face/answer.json");
const FACE: &str = "buffalo-l";
const SEG: &str = "sam3";

fn make_png(w: u32, h: u32, seed: u8) -> Vec<u8> {
    let mut out = Vec::new();
    {
        let mut enc = png::Encoder::new(&mut out, w, h);
        enc.set_color(png::ColorType::Rgb);
        enc.set_depth(png::BitDepth::Eight);
        let mut writer = enc.write_header().unwrap();
        let px: Vec<u8> = (0..w * h * 3).map(|i| (i as u8).wrapping_mul(37).wrapping_add(seed)).collect();
        writer.write_image_data(&px).unwrap();
        writer.finish().unwrap();
    }
    out
}

fn open() -> (tempfile::TempDir, Pan) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("pan.yml"), "storage_id: test-store\nindex_id: test-idx\n").unwrap();
    let store = Pan::open(dir.path()).unwrap();
    (dir, store)
}

/// The fixture's face, then a second, larger one with the vector reversed.
fn two_faces() -> (FaceAnswer, serde_json::Value) {
    let mut v: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    let mut big = v["faces"][0].clone();
    big["bbox"] = serde_json::json!([10.0, 10.0, 900.0, 1200.0]);
    let mut emb = big["embedding"].as_array().unwrap().clone();
    emb.reverse();
    big["embedding"] = serde_json::Value::Array(emb);
    v["faces"].as_array_mut().unwrap().push(big);
    (serde_json::from_value(v.clone()).unwrap(), v)
}

fn no_faces() -> (FaceAnswer, serde_json::Value) {
    let mut v: serde_json::Value = serde_json::from_str(FIXTURE).unwrap();
    v["faces"] = serde_json::json!([]);
    (serde_json::from_value(v.clone()).unwrap(), v)
}

#[test]
fn face_primary_files_the_main_faces_vector_under_the_image() {
    let (_d, store) = open();
    const MODEL: &str = "buffalo-l-primary-v1";
    let img = store.put(&make_png(32, 32, 1), Some("image/png")).unwrap();
    let (answer, raw) = two_faces();
    store.write_face(&img.id, FACE, &answer, &raw).unwrap();
    store.run_face_primary(&img.id, FACE, MODEL).unwrap();
    let v = store.stored_vector(&img.id, MODEL).unwrap().expect("a vector under the image's id");
    let want: Vec<f32> = {
        let mut e: Vec<f32> = raw["faces"][0]["embedding"].as_array().unwrap().iter().map(|x| x.as_f64().unwrap() as f32).collect();
        e.reverse();
        e
    };
    assert_eq!(v.len(), 512);
    for (a, b) in v.iter().zip(&want) {
        assert!((a - b).abs() < 1e-5, "the larger face's vector");
    }
    assert!(
        store.pending_for_gated("vectorData", MODEL, Gate::None, 10, None).unwrap().is_empty(),
        "done"
    );

    // Face stage ran and found nobody: done, with no vector.
    let empty = store.put(&make_png(32, 32, 2), Some("image/png")).unwrap();
    let (answer, raw) = no_faces();
    store.write_face(&empty.id, FACE, &answer, &raw).unwrap();
    store.run_face_primary(&empty.id, FACE, MODEL).unwrap();
    assert!(store.stored_vector(&empty.id, MODEL).unwrap().is_none());
    assert!(store.pending_for_gated("vectorData", MODEL, Gate::None, 10, None).unwrap().is_empty());

    // Face stage never ran: refused, so it stays pending.
    let fresh = store.put(&make_png(32, 32, 3), Some("image/png")).unwrap();
    let err = store.run_face_primary(&fresh.id, FACE, MODEL).unwrap_err();
    assert!(err.to_string().contains("has not run"), "{err}");
    let gate = Gate::After(vec![(pan::face::REF_LOCAL.to_string(), FACE.to_string())]);
    assert!(
        store.pending_for_gated("vectorData", MODEL, gate, 10, None).unwrap().is_empty(),
        "and the stage would not have been handed it"
    );
}

#[test]
fn color_light_measures_with_the_person_outline_and_names_its_numbers() {
    let (_dir, store) = open();
    let bytes = make_png(64, 48, 7);
    let img = store.put(&bytes, Some("image/png")).unwrap();
    let person = EnrichmentRecord::new(pan::gen_pan_id(), "Region", SEG)
        .field("descriptor", "person")
        .field("score", "0.9")
        .field("bbox", "16,12,48,36")
        .field("polygon", "16,12;48,12;48,36;16,36");
    store.write_enrichment(&img.id, "segment", "regionData", SEG, &[person], Default::default()).unwrap();
    store.run_color_light(&img.id, &bytes, SEG).unwrap();
    let v = store.stored_vector(&img.id, pan::signals::COLOR_MODEL).unwrap().unwrap();
    assert_eq!(v.len(), 48);
    assert_eq!(v[47], 1.0, "the outline was used");
    let json = store.enrichment_file(&img.id, "embed", pan::signals::COLOR_MODEL, "json").unwrap();
    let side: serde_json::Value =
        serde_json::from_slice(&std::fs::read(store.layout.abs(&json)).unwrap()).unwrap();
    assert_eq!(side["features"].as_array().unwrap().len(), 48);
    assert_eq!(side["features"][47], "subject_mask_used");
    assert_eq!(side["inputs"]["segment"], SEG);
}

#[test]
fn pose_geo_with_nobody_in_the_picture_is_done_without_a_vector() {
    let (_d, store) = open();
    let bytes = make_png(40, 30, 9);
    let img = store.put(&bytes, Some("image/png")).unwrap();
    store.run_pose_geo(&img.id, &bytes, "rtmw-x-l", FACE, "depth-anything-v2-base", SEG).unwrap();
    assert!(store.stored_vector(&img.id, pan::signals::GEO_MODEL).unwrap().is_none());
    assert!(store
        .pending_for_gated("vectorData", pan::signals::GEO_MODEL, Gate::None, 10, None)
        .unwrap()
        .is_empty());

    // A face is enough.
    let img = store.put(&make_png(40, 30, 10), Some("image/png")).unwrap();
    let (answer, raw) = two_faces();
    store.write_face(&img.id, FACE, &answer, &raw).unwrap();
    store.run_pose_geo(&img.id, &make_png(40, 30, 10), "rtmw-x-l", FACE, "depth-anything-v2-base", SEG).unwrap();
    let v = store.stored_vector(&img.id, pan::signals::GEO_MODEL).unwrap().unwrap();
    assert_eq!(v.len(), 48);
}
