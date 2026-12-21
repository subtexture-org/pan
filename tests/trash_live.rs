//! The trash against a live pand, driven by the real `pan` binary: plan,
//! delete, the 404 a deleted thing answers with, the trash listing,
//! restore, and emptying.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

fn make_png(seed: u8) -> Vec<u8> {
    let img = image::RgbaImage::from_fn(8, 8, |x, y| {
        image::Rgba([seed, (x * 30) as u8, (y * 30) as u8, 255])
    });
    let mut out = std::io::Cursor::new(Vec::new());
    img.write_to(&mut out, image::ImageFormat::Png).unwrap();
    out.into_inner()
}

/// A home directory holding one pand config and two bare stores.
struct Home {
    dir: tempfile::TempDir,
    port: u16,
}

impl Home {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        for (name, id) in [("alpha", "aaaaaa"), ("bravo", "bbbbbb")] {
            let s = dir.path().join(name);
            std::fs::create_dir_all(&s).unwrap();
            std::fs::write(s.join("pan.yml"), format!("storage_id: {id}\n")).unwrap();
        }
        let cfg = dir.path().join(".config/pan");
        std::fs::create_dir_all(&cfg).unwrap();
        std::fs::write(
            cfg.join("config.yml"),
            format!(
                "stores:\n  - {a}\n  - {b}\ndefault: {a}\nport: {port}\n",
                a = dir.path().join("alpha").display(),
                b = dir.path().join("bravo").display(),
            ),
        )
        .unwrap();
        Home { dir, port }
    }

    fn path(&self) -> &Path {
        self.dir.path()
    }

    fn config(&self) -> PathBuf {
        self.path().join(".config/pan/config.yml")
    }

    /// Run the real `pan` binary with this home. Returns trimmed stdout.
    fn pan(&self, args: &[&str]) -> Result<String, String> {
        let out = Command::new(env!("CARGO_BIN_EXE_pan"))
            .args(args)
            .env("HOME", self.path())
            .output()
            .unwrap();
        if out.status.success() {
            Ok(String::from_utf8_lossy(&out.stdout).trim().to_string())
        } else {
            Err(String::from_utf8_lossy(&out.stderr).trim().to_string())
        }
    }
}

/// A pand serving `home` until dropped.
struct Live {
    rt: tokio::runtime::Runtime,
    stop: Option<tokio::sync::oneshot::Sender<()>>,
    done: Option<tokio::task::JoinHandle<()>>,
}

impl Live {
    fn start(home: &Home) -> Self {
        // The pand under test runs in this process, and reads the machine's
        // Subtexture config (auth mode, keys, store registry) from HOME.
        // Pointing HOME at the test's own folder keeps a real machine's
        // enforced auth out of the test. One test per binary, so nothing
        // else in the process reads HOME meanwhile.
        std::env::set_var("HOME", home.path());
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let cfg = pan::daemon::config::DaemonConfig::load_from(&home.config()).unwrap();
        let daemon = Arc::new(pan::daemon::Daemon::open(cfg).unwrap());
        let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
        let port = home.port;
        let listener = rt
            .block_on(tokio::net::TcpListener::bind(("127.0.0.1", port)))
            .unwrap();
        let done = rt.spawn(async move {
            axum::serve(listener, pan::daemon::http::router(daemon))
                .with_graceful_shutdown(async {
                    let _ = stopped.await;
                })
                .await
                .unwrap();
        });
        Live {
            rt,
            stop: Some(stop),
            done: Some(done),
        }
    }
}

impl Drop for Live {
    fn drop(&mut self) {
        if let Some(s) = self.stop.take() {
            let _ = s.send(());
        }
        if let Some(d) = self.done.take() {
            // Every handle on the stores is released before the next daemon
            // opens the same directories.
            let _ = self.rt.block_on(d);
        }
    }
}


#[test]
fn delete_plan_delete_restore_and_empty_through_a_running_pand() {
    let home = Home::new();
    let img = |name: &str, seed: u8| -> String {
        let p = home.path().join(name);
        std::fs::write(&p, make_png(seed)).unwrap();
        p.to_string_lossy().into_owned()
    };
    let _pand = Live::start(&home);
    let a = home.pan(&["put", &img("one.png", 1)]).unwrap();
    let b = home.pan(&["put", "default/bbbbbb", &img("two.png", 2)]).unwrap();

    // The plan names it and changes nothing.
    let plan = home.pan(&["delete-plan", &a, &b]).unwrap();
    assert!(plan.contains(&format!("would delete  {a}  store default/aaaaaa")), "{plan}");
    assert!(plan.contains(&format!("would delete  {b}  store default/bbbbbb")), "{plan}");
    assert!(home.pan(&["info", &a]).is_ok());
    assert!(home.pan(&["trash", "list"]).unwrap().is_empty());

    // Deleted: gone from every route, and listed in its store's trash.
    let out = home.pan(&["delete", &a, &b]).unwrap();
    assert!(out.contains(&format!("deleted  {a}")) && out.contains(&format!("deleted  {b}")), "{out}");
    let err = home.pan(&["info", &a]).unwrap_err();
    assert!(err.contains("404") && err.contains("not found"), "{err}");
    let err = home.pan(&["delete", &a]).unwrap_err();
    assert!(err.contains("404") && err.contains("were not touched"), "{err}");
    let all = home.pan(&["trash", "list"]).unwrap();
    assert!(all.contains(&a) && all.contains(&b) && all.contains("removed for good after"), "{all}");
    let only_b = home.pan(&["trash", "list", "default/bbbbbb"]).unwrap();
    assert!(only_b.contains(&b) && !only_b.contains(&a), "{only_b}");

    // Restored by id alone: pand finds which store's trash holds it.
    let back = home.pan(&["trash", "restore", &a]).unwrap();
    let back: serde_json::Value = serde_json::from_str(&back).unwrap();
    assert_eq!(back["id"], a.as_str());
    assert_eq!(back["store"], "default/aaaaaa");
    assert!(home.pan(&["info", &a]).is_ok());
    let err = home.pan(&["trash", "restore", &a]).unwrap_err();
    assert!(err.contains("404") && err.contains("not found in any store's trash"), "{err}");

    // Emptying is the real delete, and it wants the store id typed back;
    // with nothing typed it removes nothing.
    let err = home.pan(&["trash", "empty", "default/bbbbbb"]).unwrap_err();
    assert!(err.contains("Nothing was removed"), "{err}");
    assert!(home.pan(&["trash", "list", "default/bbbbbb"]).unwrap().contains(&b));
    let resp = reqwest::blocking::Client::new()
        .delete(format!("http://127.0.0.1:{}/pan/default/bbbbbb/trash", home.port))
        .send()
        .unwrap();
    assert_eq!(resp.status().as_u16(), 200);
    assert!(home.pan(&["trash", "list"]).unwrap().is_empty());
    let trash = home.path().join("bravo/_ignore/trash");
    assert!(std::fs::read_dir(&trash).map(|d| d.count()).unwrap_or(0) == 0, "the trash folder is empty on disk");
    let err = home.pan(&["trash", "restore", &b]).unwrap_err();
    assert!(err.contains("404"), "{err}");
}
