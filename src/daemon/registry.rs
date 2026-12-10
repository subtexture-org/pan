//! Store registry — turns each configured directory into a named store.
//!
//! EVERY STORE IS AN ORG AND A NAME: `mysquad/alice`, `mysquad/shared`,
//! `default/screenshots`, `default/default`. Together
//! they are the store's id, the one thing a route, a log line, `/pan/stores`
//! and a folder on a media volume call it. No hash and no cut of one names a
//! store anywhere.
//!
//! Two kinds of entry, told apart by what is on disk, never by a flag:
//!
//! - A **soul repo** (a git repository): the store lives at `<repo>/.pan`
//!   (gitignored — media is never git history). Its org is the `squad:` and
//!   its name the `username:` that its `.lex/repo.yml` declares. A soul repo
//!   missing either is a configuration error, reported at start.
//! - A **bare store directory**: the store IS the directory. Its org is the
//!   `org:` and its name the `storage_id:` in its own `pan.yml`, each
//!   `default` when the file does not say. A Pan set up on its own, with no
//!   squad anywhere, serves `default/default` without writing a line.
//!
//! Ids must be unique across the machine — two entries resolving to one id
//! is a configuration error, reported at start.

use anyhow::{anyhow, Result};
use std::collections::HashSet;
use std::path::{Path, PathBuf};

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoreEntry {
    /// `org/name`: what the routes, the logs and `/pan/stores` call the store.
    pub id: String,
    /// The squad, or a bare store's own `org:`.
    pub org: String,
    /// The soul's user name, or a bare store's `storage_id:`.
    pub name: String,
    /// The store root (`<repo>/.pan` or the bare directory).
    pub root: PathBuf,
    /// The configured path as written (what `default:` is matched against).
    pub declared: PathBuf,
    pub is_repo: bool,
    /// The first commit of the soul's repo, as `.lex/repo.yml` records it.
    /// A token proves which repo its holder is by this.
    pub genesis: Option<String>,
}

pub fn resolve_all(declared: &[PathBuf]) -> Result<Vec<StoreEntry>> {
    let mut out = Vec::with_capacity(declared.len());
    let mut seen: HashSet<String> = HashSet::new();
    for p in declared {
        let e = resolve_one(p)?;
        if !seen.insert(e.id.clone()) {
            return Err(anyhow!(
                "two configured stores are both {}: check the stores list in the pand config",
                e.id
            ));
        }
        out.push(e);
    }
    Ok(out)
}

/// One of a bare store's two names, `org` or `storage_id`: letters, digits,
/// `-` and `_`, since it goes in a URL as written.
pub fn bare_name(key: &str, value: &str, file: &Path) -> Result<String> {
    let name = value.trim();
    let fits = !name.is_empty()
        && name.chars().all(|c| c.is_ascii_alphanumeric() || c == '-' || c == '_');
    if !fits {
        return Err(anyhow!(
            "{} has {key}: {name:?}, which cannot name a store. \
             Use letters, digits, - and _, for example {key}: default",
            file.display()
        ));
    }
    Ok(name.to_string())
}

pub fn resolve_one(declared: &Path) -> Result<StoreEntry> {
    if declared.join(".git").exists() {
        let (org, name) = (squad(declared)?, username(declared)?);
        return Ok(StoreEntry {
            id: format!("{org}/{name}"),
            org,
            name,
            root: declared.join(".pan"),
            declared: declared.to_path_buf(),
            is_repo: true,
            genesis: repo_yml_value(declared, "genesis_sha"),
        });
    }
    let cfg = crate::config::PanConfig::load(declared)?;
    let file = declared.join("pan.yml");
    let org = bare_name("org", &cfg.org, &file)?;
    let name = bare_name("storage_id", &cfg.storage_id, &file)?;
    if RESERVED_ORGS.contains(&org.as_str()) {
        return Err(anyhow!(
            "{} has org: {org}, which is the name of one of pand's own routes (/pan/{org}). Choose another.",
            file.display()
        ));
    }
    Ok(StoreEntry {
        id: format!("{org}/{name}"),
        org,
        name,
        root: declared.to_path_buf(),
        declared: declared.to_path_buf(),
        is_repo: false,
        genesis: None,
    })
}

/// The words that follow `/pan/` in pand's own routes. An org cannot be one
/// of them, or `/pan/{org}/{store}/…` and the route would be the same URL.
pub const RESERVED_ORGS: &[&str] = &[
    "health", "whoami", "stores", "media", "trash", "query", "search", "faces", "imagesets",
    "videosets", "swagger-ui", "api-docs",
];

/// The soul's squad, which is the store's org: `squad:` in
/// `<repo>/.lex/repo.yml`.
pub fn squad(repo: &Path) -> Result<String> {
    let file = repo.join(".lex").join("repo.yml");
    let Some(name) = repo_yml_value(repo, "squad") else {
        return Err(anyhow!(
            "{} has no squad: line, so the store in {} has no org. \
             pand addresses a soul's store as squad/username. Add squad: to that file, \
             or take the folder out of the stores list in the pand config.",
            file.display(),
            repo.display()
        ));
    };
    if !crate::address::valid_username(&name) || RESERVED_ORGS.contains(&name.as_str()) {
        return Err(anyhow!(
            "{} has squad: {name}, which cannot be used in a URL. \
             A squad name is lower-case letters and digits, with at least one letter after f, \
             and not the name of one of pand's own routes.",
            file.display()
        ));
    }
    Ok(name)
}

/// One top-level key of `<repo>/.lex/repo.yml`, as written, without quotes.
fn repo_yml_value(repo: &Path, key: &str) -> Option<String> {
    let raw = std::fs::read_to_string(repo.join(".lex").join("repo.yml")).ok()?;
    let prefix = format!("{key}:");
    raw.lines()
        .filter_map(|line| line.strip_prefix(&prefix))
        .map(|v| v.trim().trim_matches('"').trim_matches('\'').to_string())
        .find(|v| !v.is_empty())
}

/// The soul's user name, which is the store's name: `username:` in
/// `<repo>/.lex/repo.yml`.
pub fn username(repo: &Path) -> Result<String> {
    let file = repo.join(".lex").join("repo.yml");
    let Some(name) = repo_yml_value(repo, "username") else {
        return Err(anyhow!(
            "{} has no username: line, so the store in {} has no name. \
             pand names a soul's store by its user name. Add username: to that file, \
             or take the folder out of the stores list in the pand config.",
            file.display(),
            repo.display()
        ));
    };
    if !crate::address::valid_username(&name) {
        return Err(anyhow!(
            "{} has username: {name}, which cannot be used in a URL. \
             A user name is lower-case letters and digits, with at least one letter after f, \
             so it can never be mistaken for a hash.",
            file.display()
        ));
    }
    Ok(name)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_bare_store_is_named_by_its_storage_id_whole() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pan.yml"), "storage_id: scratchpad\n").unwrap();
        let e = resolve_one(dir.path()).unwrap();
        assert_eq!(e.id, "default/scratchpad");
        assert_eq!((e.org.as_str(), e.name.as_str()), ("default", "scratchpad"));
        assert_eq!(e.root, dir.path());
        assert!(!e.is_repo);
    }

    /// A Pan set up on its own: no pan.yml line needed, the store is `default`.
    #[test]
    fn a_bare_store_that_names_nothing_is_called_default() {
        let dir = tempfile::tempdir().unwrap();
        assert_eq!(resolve_one(dir.path()).unwrap().id, "default/default");
    }

    #[test]
    fn a_bare_store_name_that_cannot_go_in_a_url_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pan.yml"), "storage_id: \"my store\"\n").unwrap();
        assert!(resolve_one(dir.path()).is_err());
    }

    /// A soul's store is named by its user name and nothing in the entry is
    /// derived from the genesis SHA.
    #[test]
    fn a_soul_store_is_named_by_its_username() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join(".lex")).unwrap();
        std::fs::write(
            dir.path().join(".lex/repo.yml"),
            "kit: soul\nsquad: mysquad\nusername: \"alice\"\ngenesis_sha: 0a1b2c3d4e5f60718293a4b5c6d7e8f901234567\n",
        )
        .unwrap();
        let e = resolve_one(dir.path()).unwrap();
        assert_eq!(e.id, "mysquad/alice");
        assert_eq!((e.org.as_str(), e.name.as_str()), ("mysquad", "alice"));
        assert_eq!(e.root, dir.path().join(".pan"));
        assert!(e.is_repo);
    }

    #[test]
    fn a_soul_repo_with_no_username_is_refused_and_says_what_to_add() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join(".lex")).unwrap();
        std::fs::write(dir.path().join(".lex/repo.yml"), "squad: testsquad\ngenesis_sha: abc123\n").unwrap();
        let why = resolve_one(dir.path()).unwrap_err().to_string();
        assert!(why.contains("has no username: line"), "{why}");
    }

    #[test]
    fn a_username_that_reads_as_a_hash_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join(".lex")).unwrap();
        std::fs::write(
            dir.path().join(".lex/repo.yml"),
            "squad: testsquad\nusername: 0a1b2c\ngenesis_sha: 0a1b2c3d\n",
        )
        .unwrap();
        assert!(resolve_one(dir.path()).is_err());
    }

    #[test]
    fn a_shared_store_is_a_bare_folder_that_names_its_org() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pan.yml"), "org: mysquad\nstorage_id: shared\n").unwrap();
        assert_eq!(resolve_one(dir.path()).unwrap().id, "mysquad/shared");
    }

    #[test]
    fn an_org_named_like_a_route_is_refused() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pan.yml"), "org: media\nstorage_id: shared\n").unwrap();
        assert!(resolve_one(dir.path()).is_err());
    }

    #[test]
    fn a_soul_repo_with_no_squad_is_refused_and_says_what_to_add() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(dir.path().join(".git")).unwrap();
        std::fs::create_dir_all(dir.path().join(".lex")).unwrap();
        std::fs::write(dir.path().join(".lex/repo.yml"), "username: alice\n").unwrap();
        let why = resolve_one(dir.path()).unwrap_err().to_string();
        assert!(why.contains("has no squad: line"), "{why}");
    }

    #[test]
    fn duplicate_ids_are_refused() {
        let a = tempfile::tempdir().unwrap();
        let b = tempfile::tempdir().unwrap();
        std::fs::write(a.path().join("pan.yml"), "storage_id: same\n").unwrap();
        std::fs::write(b.path().join("pan.yml"), "storage_id: same\n").unwrap();
        assert!(resolve_all(&[a.path().to_path_buf(), b.path().to_path_buf()]).is_err());
    }
}
