//! With the 2B embed stage switched off and the 8B on, a text search that
//! names no index searches the 8B index, with its text embedded by the 8B
//! endpoint, and the answer names the index it searched. `kind: any` is
//! refused: the video index is in the 2B's space.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;

const EIGHT_B: &str = "qwen3-vl-embedding-8b";

fn make_png(seed: u8) -> Vec<u8> {
    let img = image::RgbaImage::from_fn(8, 8, |x, y| {
        image::Rgba([seed, (x * 30) as u8, (y * 30) as u8, 255])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

#[test]
fn a_text_search_with_no_index_uses_the_8b_once_the_2b_is_off() {
    let dir = tempfile::tempdir().unwrap();
    let store = dir.path().join("alpha");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("pan.yml"), "storage_id: alpha\n").unwrap();
    let extra = serde_json::Map::new();
    let (near, far) = {
        let pan = pan::Pan::open(&store).unwrap();
        let near = pan.put(&make_png(1), Some("image/png")).unwrap().id;
        let far = pan.put(&make_png(2), Some("image/png")).unwrap().id;
        pan.write_embedding(&near, EIGHT_B, EIGHT_B, &[1.0, 0.0, 0.0, 0.0], &extra).unwrap();
        pan.write_embedding(&far, EIGHT_B, EIGHT_B, &[0.0, 1.0, 0.0, 0.0], &extra).unwrap();
        pan.flush().unwrap();
        (near, far)
    };

    // HOME points at the test's own folder, so a real machine's config and
    // auth stay out. One test in this binary.
    std::env::set_var("HOME", dir.path());
    let rt = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();

    // The 8B text endpoint: every text lands on the first axis.
    let hits = Arc::new(AtomicUsize::new(0));
    let model_listener = rt
        .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
        .unwrap();
    let model_port = model_listener.local_addr().unwrap().port();
    let counted = hits.clone();
    rt.spawn(async move {
        let app = axum::Router::new().route(
            "/percept/embed-8b",
            axum::routing::post(move || {
                let counted = counted.clone();
                async move {
                    counted.fetch_add(1, Ordering::SeqCst);
                    axum::Json(serde_json::json!({ "vector": [1.0, 0.0, 0.0, 0.0], "dim": 4 }))
                }
            }),
        );
        axum::serve(model_listener, app).await.unwrap();
    });

    let cfg_dir = dir.path().join(".config/pan");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let cfg_file = cfg_dir.join("config.yml");
    std::fs::write(
        &cfg_file,
        format!(
            "stores:\n  - {s}\ndefault: {s}\nport: 0\nmodels:\n  embed:\n    url: http://127.0.0.1:1/percept/embed\n    model: qwen3-vl-embedding-2b\n    enabled: false\n  embed-8b:\n    url: http://127.0.0.1:{model_port}/percept/embed-8b\n    model: Qwen/Qwen3-VL-Embedding-8B\n    enabled: true\n  video-embed:\n    url: http://127.0.0.1:1/percept/video\n    model: qwen3-vl-embedding-2b-video\n    enabled: false\n",
            s = store.display()
        ),
    )
    .unwrap();
    let cfg = pan::daemon::config::DaemonConfig::load_from(&cfg_file).unwrap();
    let daemon = Arc::new(pan::daemon::Daemon::open(cfg).unwrap());
    let listener = rt
        .block_on(tokio::net::TcpListener::bind(("127.0.0.1", 0)))
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    rt.spawn(async move {
        axum::serve(listener, pan::daemon::http::router(daemon)).await.unwrap();
    });

    let http = reqwest::blocking::Client::new();
    let url = format!("http://127.0.0.1:{port}/pan/search");
    let r = http
        .post(&url)
        .json(&serde_json::json!({ "text": "anything", "k": 2 }))
        .send()
        .unwrap();
    let status = r.status();
    let body: serde_json::Value = r.json().unwrap();
    assert_eq!(status, 200, "{body}");
    assert_eq!(body["index"], EIGHT_B, "{body}");
    let ids: Vec<String> = body["hits"]
        .as_array()
        .unwrap()
        .iter()
        .map(|h| h["id"].as_str().unwrap().to_string())
        .collect();
    assert_eq!(ids.len(), 2, "{body}");
    assert!(ids[0].contains(&near) && ids[1].contains(&far), "nearest first: {body}");
    assert_eq!(hits.load(Ordering::SeqCst), 1, "the text was embedded by the 8B endpoint");

    let r = http
        .post(&url)
        .json(&serde_json::json!({ "text": "anything", "kind": "any" }))
        .send()
        .unwrap();
    assert_eq!(r.status(), 400);
    let why = r.text().unwrap();
    assert!(why.contains("separately"), "{why}");
}
