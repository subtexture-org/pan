//! A stage held several times in a row, whose server then answers 422 (a
//! fact about the image, from a server that is serving): the count of holds
//! starts again, so the next outage begins at the shortest hold.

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

#[test]
fn a_terminal_answer_clears_the_count_of_holds() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("alpha");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("pan.yml"), "storage_id: aaaaaa\n").unwrap();
    {
        let pan = pan::Pan::open(&store).unwrap();
        for seed in 0..4u8 {
            pan.put(&make_png(seed), Some("image/png")).unwrap();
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
                    (axum::http::StatusCode::UNPROCESSABLE_ENTITY, "not an image this model reads")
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
            "stores:\n  - {s}\ndefault: {s}\nport: 0\nmodels:\n  iqa:\n    url: http://127.0.0.1:{port}/percept/iqa\n    model: pyiqa/topiq_nr\n    enabled: true\n",
            s = store.display()
        ),
    )
    .unwrap();
    let cfg = pan::daemon::config::DaemonConfig::load_from(&cfg_file).unwrap();
    let daemon = Arc::new(pan::daemon::Daemon::open(cfg).unwrap());
    // Six holds in a row before this run: the next one would be minutes.
    daemon.stage_strikes.lock().unwrap().insert("iqa".to_string(), 6);
    let stages = rt.spawn(pan::daemon::stages::run(daemon.clone()));

    let waited = std::time::Instant::now();
    while hits.load(Ordering::SeqCst) == 0 && waited.elapsed() < Duration::from_secs(20) {
        std::thread::sleep(Duration::from_millis(50));
    }
    assert!(hits.load(Ordering::SeqCst) > 0, "the stage never called the server");
    std::thread::sleep(Duration::from_millis(500));
    stages.abort();

    assert_eq!(
        daemon.stage_strikes.lock().unwrap().get("iqa"),
        None,
        "a 422 left the count of holds in place"
    );
}
