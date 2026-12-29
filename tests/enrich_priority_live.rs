//! `enrich_priority`: a listed store is finished by a stage before an
//! unlisted one gets a call, even when the unlisted store comes first in
//! `stores:`. A rejected image is never handed to a stage.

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

/// How many images in the store carry an iqa record; with `rejected`, only
/// those marked rejected.
fn scored(store: &pan::Pan, rejected: bool) -> usize {
    let only = if rejected { "?s pan:isRejected true ." } else { "" };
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
fn a_listed_store_is_finished_first_and_rejected_images_are_skipped() {
    let dir = tempfile::tempdir().unwrap();
    make_store(dir.path(), "alpha", 0..10);
    let beta_ids = make_store(dir.path(), "beta", 100..112);
    // Beta's two newest images are rejected: newest go first, so without
    // the skip they would take the first two calls.
    {
        let beta = pan::Pan::open(&dir.path().join("beta")).unwrap();
        for id in &beta_ids[10..] {
            beta.set_fields(id, &[("isRejected".into(), serde_json::json!(true))]).unwrap();
        }
    }

    // As in the other live tests: HOME points at the test's own folder, so
    // a real machine's config stays out. One test in this binary.
    std::env::set_var("HOME", dir.path());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // Answers the first ten calls (beta's ten wanted images, if beta goes
    // first); every later call waits, so nothing past that point is written.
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
                    if counted.fetch_add(1, Ordering::SeqCst) >= 10 {
                        tokio::time::sleep(Duration::from_secs(3600)).await;
                    }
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
            "stores:\n  - {a}\n  - {b}\ndefault: {a}\nport: 0\nenrich_priority:\n  - t/beta\nmodels:\n  iqa:\n    url: http://127.0.0.1:{port}/percept/iqa\n    model: pyiqa/topiq_nr\n    enabled: true\n",
            a = dir.path().join("alpha").display(),
            b = dir.path().join("beta").display(),
        ),
    )
    .unwrap();
    let cfg = pan::daemon::config::DaemonConfig::load_from(&cfg_file).unwrap();
    let daemon = Arc::new(pan::daemon::Daemon::open(cfg).unwrap());
    let ids: Vec<&str> = daemon.stores.iter().map(|s| s.entry.id.as_str()).collect();
    assert_eq!(ids, ["t/alpha", "t/beta"], "alpha comes first in stores:");
    let stages = rt.spawn(pan::daemon::stages::run(daemon.clone()));

    // Wait until the server has seen an eleventh call (it is held there),
    // then for the ten answered ones to be written.
    let waited = std::time::Instant::now();
    while hits.load(Ordering::SeqCst) < 11 && waited.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(hits.load(Ordering::SeqCst) >= 11, "only {} calls", hits.load(Ordering::SeqCst));
    let (alpha, beta) = (&daemon.stores[0].pan, &daemon.stores[1].pan);
    while scored(alpha, false) + scored(beta, false) < 10 && waited.elapsed() < Duration::from_secs(30) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let (a, b, r) = (scored(alpha, false), scored(beta, false), scored(beta, true));
    stages.abort();

    assert_eq!(b, 10, "beta's ten wanted images are scored first (alpha has {a})");
    assert_eq!(r, 0, "a rejected image was scored");
    assert_eq!(a, 0, "alpha got calls while beta still had work");
}
