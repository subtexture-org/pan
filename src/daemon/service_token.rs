//! pand's own token for calls to model servers on this machine.
//!
//! Under enforced auth a stack service such as Iris answers 401 to a call
//! with no token. pand mints a service token with
//! `git lex identity token --service pand`, keeps it for ten minutes, and
//! mints a fresh one after a 401. With no grant on this machine the mint
//! fails, and calls go without a token, as they do under permissive auth.

use std::process::{Command, Stdio};
use std::sync::Mutex;
use std::time::{Duration, Instant};

/// The service name pand's grant is issued under.
pub const SERVICE_NAME: &str = "pand";

/// How long a minted token is kept before pand asks for a new one.
pub const KEEP_FOR: Duration = Duration::from_secs(600);

type Mint = Box<dyn Fn() -> Option<String> + Send + Sync>;

pub struct ServiceToken {
    keep_for: Duration,
    mint: Mint,
    held: Mutex<Option<(Instant, Option<String>)>>,
}

impl ServiceToken {
    /// Tokens minted by git-lex for pand.
    pub fn pand() -> Self {
        Self::with_mint(KEEP_FOR, || mint_with_git_lex(SERVICE_NAME))
    }

    pub fn with_mint(keep_for: Duration, mint: impl Fn() -> Option<String> + Send + Sync + 'static) -> Self {
        Self { keep_for, mint: Box::new(mint), held: Mutex::new(None) }
    }

    /// The token to send now: the one held, or a fresh one once it is old.
    /// A failed mint is held too, so a machine with no grant does not run
    /// git-lex on every call.
    pub fn get(&self) -> Option<String> {
        let mut held = crate::locked(&self.held);
        if let Some((at, tok)) = held.as_ref() {
            if at.elapsed() < self.keep_for {
                return tok.clone();
            }
        }
        let fresh = (self.mint)();
        *held = Some((Instant::now(), fresh.clone()));
        fresh
    }

    /// A server refused `refused`: forget it, so the next call mints again.
    /// A token another call has already replaced is left alone.
    pub fn refused(&self, refused: Option<&str>) {
        let mut held = crate::locked(&self.held);
        if held.as_ref().map(|(_, t)| t.as_deref()) == Some(refused) {
            *held = None;
        }
    }
}

fn mint_with_git_lex(service: &str) -> Option<String> {
    let out = Command::new("git")
        .args(["lex", "identity", "token", "--service", service])
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let tok = String::from_utf8(out.stdout).ok()?.trim().to_string();
    (!tok.is_empty() && !tok.chars().any(char::is_whitespace)).then_some(tok)
}

/// Whether `url` is a server on this machine. pand's token goes only there,
/// never to a server elsewhere.
pub fn on_this_machine(url: &str) -> bool {
    let Some(host) = reqwest::Url::parse(url).ok().and_then(|u| u.host_str().map(str::to_string)) else {
        return false;
    };
    match host.trim_start_matches('[').trim_end_matches(']').parse::<std::net::IpAddr>() {
        Ok(ip) => ip.is_loopback(),
        // Names are taken as written, never looked up: only `localhost`
        // counts, so no hosts-file entry can send the token elsewhere.
        Err(_) => host.eq_ignore_ascii_case("localhost"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Arc;

    #[test]
    fn a_token_is_minted_once_kept_and_minted_again_after_a_refusal() {
        let n = Arc::new(AtomicUsize::new(0));
        let m = n.clone();
        let t = ServiceToken::with_mint(KEEP_FOR, move || {
            Some(format!("tok{}", m.fetch_add(1, Ordering::SeqCst)))
        });
        assert_eq!(t.get().as_deref(), Some("tok0"));
        assert_eq!(t.get().as_deref(), Some("tok0"));
        t.refused(Some("old"));
        assert_eq!(t.get().as_deref(), Some("tok0"));
        t.refused(Some("tok0"));
        assert_eq!(t.get().as_deref(), Some("tok1"));
        assert_eq!(n.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn no_grant_means_no_token_and_no_second_mint() {
        let n = Arc::new(AtomicUsize::new(0));
        let m = n.clone();
        let t = ServiceToken::with_mint(KEEP_FOR, move || {
            m.fetch_add(1, Ordering::SeqCst);
            None
        });
        assert_eq!(t.get(), None);
        assert_eq!(t.get(), None);
        assert_eq!(n.load(Ordering::SeqCst), 1);
        // A refusal of a tokenless call lets the failed mint go, so a grant
        // made after pand started is picked up on the next call.
        t.refused(None);
        assert_eq!(t.get(), None);
        assert_eq!(n.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_token_goes_only_to_this_machine() {
        assert!(on_this_machine("http://127.0.0.1:7406/percept/vlm"));
        assert!(on_this_machine("http://localhost:7406/percept/vlm"));
        assert!(on_this_machine("http://127.0.0.2:7406/percept/vlm"));
        assert!(on_this_machine("http://[::1]:7406/percept/vlm"));
        assert!(!on_this_machine("http://localhost.example:7406/percept/vlm"));
        assert!(!on_this_machine("http://katoptron.local:1220/face"));
        assert!(!on_this_machine("https://node.example/pose"));
    }
}
