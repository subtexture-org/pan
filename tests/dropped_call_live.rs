//! A server that accepts each call and then drops it mid-request (as when a
//! large upload over a slow link is cut off): each call fails on its own,
//! the stage is not held, and every image is still asked for. Only a failed
//! connect means the server is down.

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
fn a_call_cut_off_after_connecting_fails_alone_and_does_not_hold_the_stage() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("alpha");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("pan.yml"), "storage_id: aaaaaa\n").unwrap();
    {
        let pan = pan::Pan::open(&store).unwrap();
        for seed in 0..8u8 {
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

    // Accept, read a little of the request, then close without answering.
    let hits = Arc::new(AtomicUsize::new(0));
    let listener = rt
        .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    let counted = hits.clone();
    rt.spawn(async move {
        use tokio::io::AsyncReadExt;
        loop {
            let (mut sock, _) = listener.accept().await.unwrap();
            counted.fetch_add(1, Ordering::SeqCst);
            tokio::spawn(async move {
                let mut buf = [0u8; 64];
                let _ = sock.read(&mut buf).await;
                drop(sock);
            });
        }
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
    let stages = rt.spawn(pan::daemon::stages::run(daemon.clone()));

    let waited = std::time::Instant::now();
    while hits.load(Ordering::SeqCst) < 8 && waited.elapsed() < Duration::from_secs(4) {
        std::thread::sleep(Duration::from_millis(50));
    }
    let n = hits.load(Ordering::SeqCst);
    let held = daemon.stage_hold.lock().unwrap().contains_key("iqa");
    stages.abort();

    assert!(!held, "a call cut off after connecting held the whole stage");
    assert!(n >= 8, "only {n} of 8 images were asked for");
}
