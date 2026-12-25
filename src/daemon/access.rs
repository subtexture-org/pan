//! Who may do what to a store.
//!
//! pand runs in one of two modes, read from the shared Subtexture
//! configuration (`auth_mode` in `config.toml`, or `SUBTEXTURE_AUTH_MODE`):
//!
//! - **permissive**, the default: a caller that sends no token may read and
//!   write any store, as on a machine one person owns. A token that is sent
//!   must still be good, and a write made with one must be to the caller's
//!   own store.
//! - **enforced**: every read and write needs a token. A store is written
//!   only by its owner or the machine's owner, and read only by them or by
//!   those its graph is shared with.
//!
//! A store's repo may name further owners (`owners:` in `.lex/repo.yml`):
//! souls who read and write it as its own soul does, in either mode. A
//! service acting for one still needs the scope the need asks for.
//!
//! The rules themselves are tessera's, the same in every daemon of the
//! stack. This module supplies what they are asked about: the caller of the
//! request in hand, the store, and the description of the store's graph.
//!
//! With no Subtexture configuration on the machine the mode is permissive
//! and nothing here refuses anything, so pand installed alone behaves as it
//! always has.

use super::{Daemon, StoreHandle};
use std::time::{Duration, Instant};
use tessera::{AuthMode, Caller, Denial, GraphDescriptor, StoreIdentity};

tokio::task_local! {
    /// The caller of the request this task is answering, set once by the
    /// identity step that every request passes through.
    static CALLER: Option<Caller>;
}

/// Run `work` as the answer to a request from `caller`.
pub async fn as_caller<F: std::future::Future>(caller: Option<Caller>, work: F) -> F::Output {
    CALLER.scope(caller, work).await
}

/// The caller of the request in hand; none when no token was sent, and none
/// outside a request.
pub fn caller() -> Option<Caller> {
    CALLER.try_with(|c| c.clone()).ok().flatten()
}

/// What a route does to the store it names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Need {
    /// See what the store holds: media, facts, vectors, search, queries.
    Read,
    /// Change what the store holds.
    Write,
}

/// The scope a service's token must carry for each need.
const READ_SCOPE: &str = "pan:read";
const WRITE_SCOPE: &str = "pan:write";

/// How long a mode read from disk is trusted before it is read again, so a
/// change of mode takes hold within moments and a request never waits on it.
const MODE_FRESH_FOR: Duration = Duration::from_secs(2);

/// The mode last read, and when.
#[derive(Default)]
pub struct ModeCache(std::sync::Mutex<Option<(Instant, AuthMode)>>);

impl ModeCache {
    /// The mode in force. A setting that cannot be read is treated as
    /// enforced: a mistyped mode must never open a machine up.
    pub fn current(&self) -> AuthMode {
        let mut held = crate::locked(&self.0);
        if let Some((at, mode)) = *held {
            if at.elapsed() < MODE_FRESH_FOR {
                return mode;
            }
        }
        let mode = match tessera::SubtexturePaths::from_env().and_then(|p| p.auth_mode()) {
            Ok(mode) => mode,
            Err(e) => {
                tracing::warn!(error = %e.0, "the auth mode could not be read; running enforced until it can");
                AuthMode::Enforced
            }
        };
        *held = Some((Instant::now(), mode));
        mode
    }
}

impl StoreHandle {
    /// The store as tessera names it.
    pub fn identity(&self) -> StoreIdentity<'_> {
        StoreIdentity::new(&self.entry.org, &self.entry.name).with_genesis(self.entry.genesis.as_deref())
    }

    /// The description of the store's one graph: its name, whose it is and
    /// who may read it. A store with no owner (one outside any soul's repo)
    /// has no owner to name and is private to the machine's owner.
    pub fn graphs(&self) -> Vec<GraphDescriptor> {
        let addr = self.pan.addresses();
        vec![GraphDescriptor {
            graph: addr.graph_iri(),
            kind: Some("media".to_string()),
            owner: addr.owner_iri(),
            visibility: match self.pan.visibility() {
                crate::address::Visibility::Private => tessera::Visibility::Private,
                crate::address::Visibility::Shared => tessera::Visibility::Shared,
                crate::address::Visibility::Public => tessera::Visibility::Public,
            },
            readable_by: self.pan.readable_by().to_vec(),
        }]
    }
}

impl Daemon {
    /// The mode in force right now.
    pub fn auth_mode(&self) -> AuthMode {
        self.mode.current()
    }

    /// Whether `caller` may do `need` to `store`, under the mode in force.
    pub fn permits(&self, caller: Option<&Caller>, store: &StoreHandle, need: Need) -> Result<(), Denial> {
        self.permits_under(self.auth_mode(), caller, store, need)
    }

    /// [`Daemon::permits`] under a given mode.
    pub fn permits_under(
        &self,
        mode: AuthMode,
        caller: Option<&Caller>,
        store: &StoreHandle,
        need: Need,
    ) -> Result<(), Denial> {
        let owner = self.cfg.identity.machine_owner();
        let owner = owner.as_ref();
        // A store outside any soul's repo has no owner for a token to match.
        // On an open machine it stays open to everyone, token or not; on a
        // locked one only the machine's owner writes to it.
        let ownerless = store.pan.addresses().owner_iri().is_none();
        if need == Need::Write && ownerless && mode == AuthMode::Permissive {
            return Ok(());
        }
        if let Some(c) = caller {
            let subject = tessera::verify::canonical_platform_iri(&c.subject);
            if store.pan.owners().iter().any(|o| tessera::verify::canonical_platform_iri(o) == subject) {
                let scope = match need {
                    Need::Read => READ_SCOPE,
                    Need::Write => WRITE_SCOPE,
                };
                return tessera::require_scope(c, scope);
            }
        }
        match need {
            Need::Read => tessera::check_store_read(mode, caller, &store.identity(), &store.graphs(), READ_SCOPE, owner),
            Need::Write => tessera::check_store_write(mode, caller, &store.identity(), WRITE_SCOPE, owner),
        }
    }

    /// Whether the caller of the request in hand may read `store`.
    pub fn may_read(&self, store: &StoreHandle) -> bool {
        self.permits(caller().as_ref(), store, Need::Read).is_ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::daemon::config::DaemonConfig;

    /// A daemon over two souls' stores in one squad, one private and one
    /// shared with the squad, and a bare store that is nobody's.
    fn daemon(dir: &std::path::Path) -> Daemon {
        let mut stores = String::from("stores:\n");
        for (name, visibility, genesis) in [
            ("alice", "private", "a"),
            ("bob", "shared\nreadable_by:\n  - https://subtexture.org/mysquad", "b"),
            ("carol", "shared", "d"),
            ("dave", "private\nowners:\n  - https://subtexture.org/mysquad/alice/soul/Soul/alice", "e"),
        ] {
            let repo = dir.join(name);
            std::fs::create_dir_all(repo.join(".git")).unwrap();
            std::fs::create_dir_all(repo.join(".lex")).unwrap();
            std::fs::write(
                repo.join(".lex/repo.yml"),
                format!("squad: mysquad\nusername: {name}\nvisibility: {visibility}\ngenesis_sha: {}\n", genesis.repeat(40)),
            )
            .unwrap();
            stores.push_str(&format!("  - {}\n", repo.display()));
        }
        let bare = dir.join("bare");
        std::fs::create_dir_all(&bare).unwrap();
        stores.push_str(&format!("  - {}\n", bare.display()));
        let cfg = dir.join("config.yml");
        std::fs::write(&cfg, stores).unwrap();
        Daemon::open(DaemonConfig::load_from(&cfg).unwrap()).unwrap()
    }

    /// A soul's own token: no service acting for it.
    fn soul(squad: &str, name: &str, genesis: &str) -> Caller {
        Caller {
            subject: format!("https://subtexture.org/{squad}/{name}/soul/Soul/{name}"),
            genesis: genesis.repeat(40),
            squad: Some(squad.to_string()),
            username: Some(name.to_string()),
            actor: None,
            scope: None,
            expires: u64::MAX,
        }
    }

    #[test]
    fn an_open_machine_serves_a_caller_with_no_token() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        for store in &d.stores {
            for need in [Need::Read, Need::Write] {
                assert!(d.permits_under(AuthMode::Permissive, None, store, need).is_ok(), "{} {need:?}", store.entry.id);
            }
        }
    }

    #[test]
    fn a_locked_machine_turns_a_caller_with_no_token_away_with_401() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        for store in &d.stores {
            for need in [Need::Read, Need::Write] {
                let why = d.permits_under(AuthMode::Enforced, None, store, need).unwrap_err();
                assert_eq!(why.http_status(), 401, "{} {need:?}", store.entry.id);
            }
        }
    }

    #[test]
    fn on_a_locked_machine_a_soul_reads_and_writes_its_own_store_and_no_other_private_one() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let alice = soul("mysquad", "alice", "a");
        let bob = soul("mysquad", "bob", "b");
        let alices = d.store("mysquad/alice").unwrap();
        for need in [Need::Read, Need::Write] {
            assert!(d.permits_under(AuthMode::Enforced, Some(&alice), &alices, need).is_ok());
            let why = d.permits_under(AuthMode::Enforced, Some(&bob), &alices, need).unwrap_err();
            assert_eq!(why.http_status(), 403, "{need:?}");
        }
    }

    #[test]
    fn a_shared_store_is_read_by_those_it_names_and_written_only_by_its_owner() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let alice = soul("mysquad", "alice", "a");
        let stranger = soul("othersquad", "mallory", "c");
        let bobs = d.store("mysquad/bob").unwrap();
        // Shared and naming nobody: still only the owner's.
        let carols = d.store("mysquad/carol").unwrap();
        assert!(d.permits_under(AuthMode::Enforced, Some(&alice), &carols, Need::Read).is_err());
        assert!(d.permits_under(AuthMode::Enforced, Some(&alice), &bobs, Need::Read).is_ok());
        assert!(d.permits_under(AuthMode::Enforced, Some(&stranger), &bobs, Need::Read).is_err());
        assert!(d.permits_under(AuthMode::Enforced, Some(&alice), &bobs, Need::Write).is_err());
    }

    #[test]
    fn a_token_never_buys_a_write_to_another_souls_store_even_on_an_open_machine() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let bob = soul("mysquad", "bob", "b");
        let alices = d.store("mysquad/alice").unwrap();
        assert!(d.permits_under(AuthMode::Permissive, Some(&bob), &alices, Need::Write).is_err());
        assert!(d.permits_under(AuthMode::Permissive, Some(&bob), &alices, Need::Read).is_ok());
    }

    #[test]
    fn a_store_that_is_nobodys_stays_open_on_an_open_machine_and_shut_on_a_locked_one() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let bob = soul("mysquad", "bob", "b");
        let bare = d.stores.iter().find(|s| !s.entry.is_repo).unwrap();
        assert!(d.permits_under(AuthMode::Permissive, Some(&bob), bare, Need::Write).is_ok());
        assert!(d.permits_under(AuthMode::Enforced, Some(&bob), bare, Need::Write).is_err());
    }

    #[test]
    fn a_soul_the_repo_names_as_an_owner_reads_and_writes_the_store_and_no_one_else_gains() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let alice = soul("mysquad", "alice", "a");
        let bob = soul("mysquad", "bob", "b");
        let daves = d.store("mysquad/dave").unwrap();
        for mode in [AuthMode::Enforced, AuthMode::Permissive] {
            for need in [Need::Read, Need::Write] {
                assert!(d.permits_under(mode, Some(&alice), &daves, need).is_ok(), "{mode:?} {need:?}");
            }
            assert!(d.permits_under(mode, Some(&bob), &daves, Need::Write).is_err(), "{mode:?}");
        }
        assert!(d.permits_under(AuthMode::Enforced, Some(&bob), &daves, Need::Read).is_err());
        // Owning dave's store buys alice nothing in bob's.
        let bobs = d.store("mysquad/bob").unwrap();
        assert!(d.permits_under(AuthMode::Enforced, Some(&alice), &bobs, Need::Write).is_err());
    }

    #[test]
    fn a_service_acting_for_a_named_owner_still_needs_the_scope() {
        let dir = tempfile::tempdir().unwrap();
        let d = daemon(dir.path());
        let daves = d.store("mysquad/dave").unwrap();
        let mut reader = soul("mysquad", "alice", "a");
        reader.actor = Some("svc".into());
        reader.scope = Some(vec!["pan:read".into()]);
        assert!(d.permits_under(AuthMode::Enforced, Some(&reader), &daves, Need::Read).is_ok());
        let why = d.permits_under(AuthMode::Enforced, Some(&reader), &daves, Need::Write).unwrap_err();
        assert_eq!(why.http_status(), 403);
    }
}
