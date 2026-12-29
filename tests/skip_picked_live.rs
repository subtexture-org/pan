//! `enrich_skip_picked`: a picked image is left out of every stage, like
//! a rejected one; an unpicked one is still scored.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

fn make_png(seed: u8) -> Vec<u8> {
    let img = image::RgbaImage::from_fn(8, 8, |x, y| {
        image::Rgba([seed, (x * 30) as u8, (y * 30) as u8, 255])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

fn make_store(root: &std::path::Path, name: &str, seeds: std::ops::Range<u8>) -> Vec<String> {
    let store = root.join(name);
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("pan.yml"), format!("org: t\nstorage_id: {name}\n")).unwrap();
    let pan = pan::Pan::open(&store).unwrap();
    seeds
        .map(|s| pan.put(&make_png(s), Some("image/png")).unwrap().id)
        .collect()
}

/// How many images in the store carry an iqa record; with `rejected` set,
/// only those marked picked.
fn scored(store: &pan::Pan, rejected: bool) -> usize {
    let only = if rejected { "?s pan:isPicked true ." } else { "" };
    let q = format!("SELECT (COUNT(DISTINCT ?s) AS ?n) WHERE {{ {only} ?s pan:vectorData ?e . ?e pan:enrichmentModel \"topiq-nr\" }}");
    let q = q.as_str();
    match store.query(q).unwrap() {
        oxigraph::sparql::QueryResults::Solutions(mut s) => {
            let row = s.next().unwrap().unwrap();
            match row.get("n").unwrap() {
                oxigraph::model::Term::Literal(l) => l.value().parse().unwrap(),
                t => panic!("count is {t}"),
            }
        }
        _ => panic!("not a select"),
    }
}

#[test]
fn with_enrich_skip_picked_a_picked_image_gets_no_call() {
    let dir = tempfile::tempdir().unwrap();
    let ids = make_store(dir.path(), "alpha", 0..10);
    {
        let alpha = pan::Pan::open(&dir.path().join("alpha")).unwrap();
        for id in &ids[..6] {
            alpha.set_fields(id, &[("isPicked".into(), serde_json::json!(true))]).unwrap();
        }
    }
    std::env::set_var("HOME", dir.path());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = rt
        .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let counted = hits.clone();
    rt.spawn(async move {
        let app = axum::Router::new().route(
            "/percept/iqa",
            axum::routing::post(move || {
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    let vector: Vec<f32> = (0..256).map(|i| i as f32 / 256.0).collect();
                    axum::Json(serde_json::json!({
                        "score": 0.5, "higher_is_better": true, "vector": vector,
                        "dim": 256, "normalized": false, "model": "pyiqa/topiq_nr"
                    }))
                }
            }),
        );
        axum::serve(listener, app).await.unwrap();
    });
    let cfg_dir = dir.path().join(".config/pan");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_file = cfg_dir.join("config.yml");
    std::fs::write(
        &cfg_file,
        format!(
            "stores:\n  - {a}\ndefault: {a}\nport: 0\nenrich_skip_picked: true\nmodels:\n  iqa:\n    url: http://127.0.0.1:{port}/percept/iqa\n    model: pyiqa/topiq_nr\n    enabled: true\n",
            a = dir.path().join("alpha").display(),
        ),
    )
    .unwrap();
    let cfg = pan::daemon::config::DaemonConfig::load_from(&cfg_file).unwrap();
    let daemon = Arc::new(pan::daemon::Daemon::open(cfg).unwrap());
    let stages = rt.spawn(pan::daemon::stages::run(daemon.clone()));
    let alpha = &daemon.stores[0].pan;
    let waited = std::time::Instant::now();
    while scored(alpha, false) < 4 && waited.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(50));
    }
    // A few seconds more: a picked image would be called for in this time.
    std::thread::sleep(Duration::from_secs(3));
    let (all, picked) = (scored(alpha, false), scored(alpha, true));
    stages.abort();
    assert_eq!(all, 4, "the four unpicked images are scored");
    assert_eq!(picked, 0, "a picked image was scored");
    assert_eq!(hits.load(Ordering::SeqCst), 4, "the server got calls for picked images");
}
