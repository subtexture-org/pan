//! Who is calling, against a live pand.
//!
//! Two daemons over the same kind of home. The first has no `identity:`
//! block and must check nothing, whatever header arrives. The
//! second names the `subtexture` provider and a key list: no header is an
//! unknown caller, a good token names its agent, a bad one is a 401, and
//! every ordinary route still answers everyone.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine;
use ed25519_dalek::Signer;
use std::sync::Arc;

const KID: &str = "495d8c70114a9918ecba0bc4d49ba3653b5930fb";

fn key() -> ed25519_dalek::SigningKey {
    ed25519_dalek::SigningKey::from_bytes(&[7u8; 32])
}

fn token(aud: &str) -> String {
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_secs();
    let sub = format!("https://subtexture.org/soul/Soul/{KID}");
    let h = URL_SAFE_NO_PAD.encode(format!(r#"{{"alg":"EdDSA","typ":"JWT","kid":"{KID}"}}"#));
    let c = URL_SAFE_NO_PAD.encode(format!(
        r#"{{"iss":"{sub}","sub":"{sub}","aud":"{aud}","iat":{},"exp":{},"jti":"t"}}"#,
        now - 5,
        now + 600
    ));
    let s = URL_SAFE_NO_PAD.encode(key().sign(format!("{h}.{c}").as_bytes()).to_bytes());
    format!("{h}.{c}.{s}")
}

/// A pand over one bare store, with `extra` appended to its config.
fn start(extra: &str) -> (tempfile::TempDir, u16, tokio::runtime::Runtime, tokio::sync::oneshot::Sender<()>) {
    let dir = tempfile::tempdir().unwrap();
    let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
    let store = dir.path().join("alpha");
    std::fs::create_dir_all(&store).unwrap();
    std::fs::write(store.join("pan.yml"), "storage_id: aaaaaa\n").unwrap();
    let x = URL_SAFE_NO_PAD.encode(key().verifying_key().as_bytes());
    std::fs::write(
        dir.path().join("jwks.json"),
        format!(r#"{{"keys":[{{"alg":"EdDSA","crv":"Ed25519","kid":"{KID}","kty":"OKP","use":"sig","x":"{x}"}}]}}"#),
    )
    .unwrap();
    let cfg_dir = dir.path().join(".config/pan");
    std::fs::create_dir_all(&cfg_dir).unwrap();
    let extra = extra.replace("{DIR}", &dir.path().display().to_string());
    std::fs::write(
        cfg_dir.join("config.yml"),
        format!("stores:\n  - {s}\ndefault: {s}\nport: {port}\n{extra}", s = store.display()),
    )
    .unwrap();
    let rt = tokio::runtime::Builder::new_multi_thread().worker_threads(2).enable_all().build().unwrap();
    let cfg = pan::daemon::config::DaemonConfig::load_from(&cfg_dir.join("config.yml")).unwrap();
    let daemon = Arc::new(pan::daemon::Daemon::open(cfg).unwrap());
    let (stop, stopped) = tokio::sync::oneshot::channel::<()>();
    let listener = rt.block_on(tokio::net::TcpListener::bind(("127.0.0.1", port))).unwrap();
    rt.spawn(async move {
        axum::serve(listener, pan::daemon::http::router(daemon))
            .with_graceful_shutdown(async {
                let _ = stopped.await;
            })
            .await
            .unwrap();
    });
    (dir, port, rt, stop)
}

fn get(port: u16, path: &str, bearer: Option<&str>) -> (u16, Option<String>, serde_json::Value) {
    let mut req = reqwest::blocking::Client::new().get(format!("http://127.0.0.1:{port}{path}"));
    if let Some(t) = bearer {
        req = req.header("Authorization", format!("Bearer {t}"));
    }
    let resp = req.send().unwrap();
    let status = resp.status().as_u16();
    let challenge = resp
        .headers()
        .get("www-authenticate")
        .map(|v| v.to_str().unwrap().to_string());
    (status, challenge, resp.json().unwrap_or(serde_json::Value::Null))
}

#[test]
fn with_no_identity_block_pand_reads_no_token_at_all() {
    let (_dir, port, _rt, _stop) = start("");
    let (status, _, who) = get(port, "/pan/whoami", None);
    assert_eq!((status, who["identity"].as_str()), (200, Some("off")));
    assert!(who.get("caller").is_none());
    // Even nonsense in the header changes nothing: nothing is checking.
    let (status, _, who) = get(port, "/pan/whoami", Some("nonsense"));
    assert_eq!(status, 200);
    assert!(who.get("caller").is_none());
    assert_eq!(get(port, "/pan/stores", Some("nonsense")).0, 200);
}

#[test]
fn the_subtexture_provider_names_the_caller_and_refuses_only_a_broken_token() {
    let (_dir, port, _rt, _stop) = start("identity:\n  provider: subtexture\n  keys: {DIR}/jwks.json\n");
    // No header: unknown, and served.
    let (status, _, who) = get(port, "/pan/whoami", None);
    assert_eq!((status, who["identity"].as_str()), (200, Some("subtexture")));
    assert!(who.get("caller").is_none());
    assert_eq!(get(port, "/pan/stores", None).0, 200);
    // A good token: the agent, on /whoami and on an ordinary route alike.
    let good = token("subtexture");
    let (status, _, who) = get(port, "/pan/whoami", Some(&good));
    assert_eq!(status, 200);
    assert_eq!(who["caller"], format!("https://subtexture.org/soul/Soul/{KID}"));
    assert_eq!(get(port, "/pan/stores", Some(&good)).0, 200);
    // A token that fails its check: 401 with the standard challenge, on any
    // route, and a reason a person can act on.
    for bad in [token("elsewhere"), "nonsense".to_string()] {
        let (status, challenge, body) = get(port, "/pan/stores", Some(&bad));
        assert_eq!(status, 401, "{body}");
        // The challenge every Subtexture daemon sends (RFC 6750), with the reason.
        let challenge = challenge.unwrap_or_default();
        assert!(challenge.starts_with("Bearer realm=\"subtexture\", error=\"invalid_token\", error_description=\""), "{challenge}");
        assert!(body["error"].as_str().unwrap().contains("was not accepted"), "{body}");
    }
}

#[test]
fn a_provider_pand_does_not_have_stops_it_at_start_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = dir.path().join("config.yml");
    std::fs::write(&cfg, "stores: []\nidentity:\n  provider: okta\n").unwrap();
    let err = format!("{:#}", pan::daemon::config::DaemonConfig::load_from(&cfg).unwrap_err());
    assert!(err.contains("\"okta\"") && err.contains("subtexture"), "{err}");
}
