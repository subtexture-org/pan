//! `redo_before` on the embed stage: a vector made before the instant is
//! made again and replaces the old one (one record, the new vector), a
//! vector made after it is left alone, and until the new vector arrives the
//! old one stays in the index.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

const INDEX: &str = "qwen3-vl-embedding-2b";

fn make_png(seed: u8) -> Vec<u8> {
    let img = image::RgbaImage::from_fn(8, 8, |x, y| {
        image::Rgba([seed, (x * 30) as u8, (y * 30) as u8, 255])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

fn captioned(pan: &pan::Pan, seed: u8) -> String {
    let put = pan.put(&make_png(seed), Some("image/png")).unwrap();
    let p = pan::Perception::parse(
        "{\"shortCaption\": \"s\", \"longCaption\": \"a long description\", \"sceneObjects\": [\"wolf\"]}",
    )
    .unwrap();
    pan.set_perception(&put.id, &p).unwrap();
    put.id
}

fn vector_of(pan: &pan::Pan, id: &str) -> Vec<f32> {
    let (rows, missing) = pan.vectors_for(INDEX, &[id.to_string()]).unwrap().unwrap();
    assert_eq!(missing, 0, "{id} is in the index");
    rows.data
}

#[test]
fn a_vector_made_before_redo_before_is_replaced_and_a_newer_one_is_kept() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("alpha");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("pan.yml"), "storage_id: aaaaaa\n").unwrap();
    let old: Vec<f32> = vec![0.25; 8];
    let extra = serde_json::Map::new();
    let (before, after, cutoff) = {
        let pan = pan::Pan::open(&store).unwrap();
        let before = captioned(&pan, 1);
        let after = captioned(&pan, 2);
        pan.write_embedding(&before, INDEX, INDEX, &old, &extra).unwrap();
        // producedDate is to the second.
        std::thread::sleep(Duration::from_millis(1100));
        let cutoff = chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false);
        std::thread::sleep(Duration::from_millis(1100));
        pan.write_embedding(&after, INDEX, INDEX, &old, &extra).unwrap();
        pan.flush().unwrap();
        (before, after, cutoff)
    };

    // As in the other live tests: HOME points at the test's own folder, so
    // a real machine's config stays out. One test in this binary.
    std::env::set_var("HOME", dir.path());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // The server answers slowly, so the old vector can be looked at while
    // the new one is on its way.
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = rt
        .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let counted = hits.clone();
    rt.spawn(async move {
        let app = axum::Router::new().route(
            "/percept/embed",
            axum::routing::post(move || {
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_millis(1500)).await;
                    axum::Json(serde_json::json!({ "vector": vec![0.75f32; 8], "dim": 8 }))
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
            "stores:\n  - {s}\ndefault: {s}\nport: 0\nmodels:\n  embed:\n    url: http://127.0.0.1:{port}/percept/embed\n    model: {INDEX}\n    enabled: true\n    redo_before: \"{cutoff}\"\n",
            s = store.display()
        ),
    )
    .unwrap();
    let cfg = pan::daemon::config::DaemonConfig::load_from(&cfg_file).unwrap();
    let daemon = Arc::new(pan::daemon::Daemon::open(cfg).unwrap());
    let handle = daemon.stores[0].clone();
    let pan = &handle.pan;
    let stages = rt.spawn(pan::daemon::stages::run(daemon.clone()));

    let waited = std::time::Instant::now();
    while hits.load(Ordering::SeqCst) == 0 && waited.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(hits.load(Ordering::SeqCst) > 0, "the stage never called the server");
    // The call is in flight: the old vector is still there.
    assert_eq!(vector_of(pan, &before), old, "the old vector left before the new one came");
    std::thread::sleep(Duration::from_millis(3000));
    stages.abort();

    assert_eq!(hits.load(Ordering::SeqCst), 1, "only the vector made before the cutoff is made again");
    assert_eq!(vector_of(pan, &before), vec![0.75f32; 8], "the new vector replaced the old");
    assert_eq!(vector_of(pan, &after), old, "the newer vector is kept");
    let refs = |id: &str| {
        pan.facts_for(id)
            .unwrap()
            .into_iter()
            .find(|(p, _)| p == &format!("{}vectorData", pan::PAN_NS))
            .map(|(_, v)| v.len())
            .unwrap_or(0)
    };
    assert_eq!(refs(&before), 1, "one vector record, not two");
    assert_eq!(refs(&after), 1);
    assert!(
        pan.pending_for("vectorData", INDEX, 10, None).unwrap().is_empty(),
        "nothing is left to embed"
    );
}
