//! Setting a store up: what `pan store add` and `pan store remove` change.
//!
//! A store needs, whatever kind it is:
//!
//! - a folder: `<repo>/.pan` for a soul, `<folder>/.pan` for anything else
//!   (a folder already named `.pan`, or holding a `pan.yml`, is the store
//!   itself);
//! - a name, `org/name`, unique on the machine and usable in a URL: a soul's
//!   comes from its `.lex/repo.yml`, any other store's from its `pan.yml`;
//! - who may read and write it: the same keys in the same file;
//! - its media kept out of git, when the folder is inside a repository;
//! - to be served: a soul in the stack's shared registry is served once its
//!   `.pan` folder exists, and every other store is listed under `stores:` in
//!   pand's config.
//!
//! This module only touches Pan's own files: the store's folder and
//! `pan.yml`, pand's config, and a `.gitignore` line. A soul's
//! `.lex/repo.yml` and the shared registry belong to git-lex and Subtexture
//! and are only read.

use crate::address::valid_username;
use crate::daemon::config::expand_home;
use crate::daemon::registry::{self, StoreEntry, RESERVED_ORGS};
use anyhow::{anyhow, bail, Context, Result};
use std::path::{Path, PathBuf};

/// What a store's folder is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Kind {
    /// A soul repo: named by its `.lex/repo.yml`.
    Soul,
    /// Anything else: named by its own `pan.yml`.
    Folder,
}

/// The choices `pan store add` takes; on a terminal the command line asks
/// for any that are missing before planning.
#[derive(Debug, Clone, Default)]
pub struct AddOptions {
    pub org: Option<String>,
    pub name: Option<String>,
    pub owners: Vec<String>,
    pub visibility: Option<String>,
    pub readers: Vec<String>,
    pub default: bool,
}

/// What the machine holds now: the stores pand would serve, the folders
/// the shared registry lists, and pand's config file.
#[derive(Debug, Clone)]
pub struct Machine {
    pub config_file: PathBuf,
    pub served: Vec<StoreEntry>,
    pub registry: Vec<PathBuf>,
}

impl Machine {
    /// This machine as pand would find it at its next start: its config
    /// file, the stores listed there, then each folder of the shared
    /// registry that holds a `.pan`.
    pub fn here() -> Result<Machine> {
        let config_file = crate::daemon::config::config_file();
        let mut stores = crate::daemon::config::DaemonConfig::load_from_with(&config_file, None, false)?.stores;
        let registry_file = tessera::SubtexturePaths::from_env().ok().map(|p| p.stores_registry_file());
        let registry = registry_file.as_deref().map(crate::daemon::config::registry_paths).unwrap_or_default();
        for r in registry_file.as_deref().map(crate::daemon::config::registered_stores).unwrap_or_default() {
            if !stores.iter().any(|s| same(s, &r)) {
                stores.push(r);
            }
        }
        let served = registry::resolve_all(&stores)?;
        Ok(Machine { config_file, served, registry })
    }
}

/// Everything `add` would do, worked out before anything is written.
#[derive(Debug, Clone)]
pub struct Plan {
    pub kind: Kind,
    pub id: String,
    pub root: PathBuf,
    /// The path written under `stores:` (the repo for a soul, the store
    /// folder otherwise); `None` when pand serves it without one.
    pub list: Option<PathBuf>,
    /// The new store's `pan.yml`, when there is none yet.
    pub pan_yml: Option<String>,
    /// `(.gitignore, line)` to add so the media stays out of git.
    pub gitignore: Option<(PathBuf, String)>,
    /// A soul whose repo does not ignore its media: `git lex kit-update`
    /// adds the line, and Pan leaves the soul's files to git-lex.
    pub soul_unignored: bool,
    pub set_default: bool,
    /// Already served as it is: nothing to do.
    pub already: bool,
}

/// What a store's `pan.yml` names it, without opening it.
pub fn names_in_pan_yml(root: &Path) -> Result<(String, String)> {
    let cfg = crate::config::PanConfig::load(root)?;
    Ok((cfg.org, cfg.storage_id))
}

/// A soul's address from its squad and user name.
pub fn soul_address(squad: &str, user: &str) -> String {
    format!("https://subtexture.org/{squad}/{user}/soul/Soul/{user}")
}

/// The folder a store lives in, for a path given on the command line.
pub fn store_root_for(path: &Path) -> PathBuf {
    if path.file_name().is_some_and(|n| n == ".pan") || path.join("pan.yml").is_file() {
        path.to_path_buf()
    } else {
        path.join(".pan")
    }
}

/// Whether `path` is a soul repo: a git repository whose `.lex/repo.yml`
/// is there. Its names are checked when planning.
pub fn is_soul(path: &Path) -> bool {
    path.join(".git").exists() && path.join(".lex/repo.yml").is_file()
}

fn same(a: &Path, b: &Path) -> bool {
    match (a.canonicalize(), b.canonicalize()) {
        (Ok(x), Ok(y)) => x == y,
        _ => a == b,
    }
}

fn check_name(what: &str, flag: &str, value: &str) -> Result<()> {
    if !valid_username(value) {
        bail!(
            "{value:?} cannot be a store's {what}: use lower-case letters and digits, with at \
             least one letter after f so it never reads as a hash (for example {flag} photos2)"
        );
    }
    if RESERVED_ORGS.contains(&value) {
        bail!("{value:?} is the name of one of pand's own routes; choose another {what}");
    }
    Ok(())
}

fn check_address(value: &str) -> Result<()> {
    let root = crate::address::PLATFORM_ROOT;
    if !value.starts_with(root) || value.len() == root.len() {
        bail!("{value:?} is not an address: write a soul's as {} or a squad's as {root}<squad>", soul_address("<squad>", "<user>"));
    }
    Ok(())
}

/// The `pan.yml` of a new store.
pub fn pan_yml_text(org: &str, name: &str, visibility: &str, owners: &[String], readers: &[String]) -> String {
    let mut s = format!("org: {org}\nstorage_id: {name}\nvisibility: {visibility}\n");
    for (key, list) in [("owners", owners), ("readable_by", readers)] {
        if !list.is_empty() {
            s.push_str(&format!("{key}:\n"));
            for a in list {
                s.push_str(&format!("  - {a}\n"));
            }
        }
    }
    s
}

/// The git work tree `dir` is in, if any.
fn work_tree(dir: &Path) -> Option<PathBuf> {
    let mut d = dir;
    while !d.exists() {
        d = d.parent()?;
    }
    let out = std::process::Command::new("git").arg("-C").arg(d).args(["rev-parse", "--show-toplevel"]).output().ok()?;
    out.status.success().then(|| PathBuf::from(String::from_utf8_lossy(&out.stdout).trim()))
}

/// Whether git ignores the store's media folder inside `top`.
fn media_ignored(top: &Path, root: &Path) -> bool {
    let probe = root.join("_ignore").join("oxigraph");
    std::process::Command::new("git")
        .arg("-C")
        .arg(top)
        .arg("check-ignore")
        .arg("-q")
        .arg(&probe)
        .status()
        .map(|s| s.success())
        .unwrap_or(false)
}

/// Work out what adding `path` takes. Writes nothing.
pub fn plan_add(path: &Path, opts: &AddOptions, m: &Machine) -> Result<Plan> {
    let path = if path.is_absolute() { path.to_path_buf() } else { std::env::current_dir()?.join(path) };
    let path = path.canonicalize().unwrap_or(path);
    let access_given = !opts.owners.is_empty() || opts.visibility.is_some() || !opts.readers.is_empty();

    let (kind, org, name, root, pan_yml) = if is_soul(&path) {
        let (org, name) = (registry::squad(&path)?, registry::username(&path)?);
        for (flag, given, real) in [("--org", &opts.org, &org), ("--name", &opts.name, &name)] {
            if given.as_ref().is_some_and(|g| g != real) {
                bail!("{} is a soul, named {org}/{name} by its .lex/repo.yml; {flag} cannot rename it", path.display());
            }
        }
        if access_given {
            bail!("who may read and write a soul's store is set in its .lex/repo.yml (visibility, owners, readable_by), which git-lex keeps; edit it there");
        }
        (Kind::Soul, org, name, path.join(".pan"), None)
    } else {
        let root = store_root_for(&path);
        if root.join("pan.yml").is_file() {
            let (org, name) = names_in_pan_yml(&root)?;
            for (flag, given, real) in [("--org", &opts.org, &org), ("--name", &opts.name, &name)] {
                if given.as_ref().is_some_and(|g| g != real) {
                    bail!("{} already names this store {org}/{name}; {flag} cannot rename it", root.join("pan.yml").display());
                }
            }
            if access_given {
                bail!("{} is already there; change visibility, owners and readable_by in it", root.join("pan.yml").display());
            }
            (Kind::Folder, org, name, root, None)
        } else {
            let (Some(org), Some(name)) = (opts.org.clone(), opts.name.clone()) else {
                bail!("a new store needs its org and name: pass --org <squad> --name <store>");
            };
            check_name("org", "--org", &org)?;
            check_name("name", "--name", &name)?;
            let visibility = opts.visibility.clone().unwrap_or_else(|| "private".into());
            if !["private", "shared", "public"].contains(&visibility.as_str()) {
                bail!("--visibility is private, shared or public, not {visibility}");
            }
            for a in opts.owners.iter().chain(&opts.readers) {
                check_address(a)?;
            }
            let text = pan_yml_text(&org, &name, &visibility, &opts.owners, &opts.readers);
            (Kind::Folder, org, name, root, Some(text))
        }
    };
    let id = format!("{org}/{name}");

    let serving = m.served.iter().find(|e| same(&e.root, &root));
    if let Some(other) = m.served.iter().find(|e| e.id == id && !same(&e.root, &root)) {
        bail!("{id} is already the name of the store at {}; choose another", other.root.display());
    }
    let list = match (&kind, serving) {
        (_, Some(_)) => None,
        // A soul in the shared registry is served as soon as its .pan exists.
        (Kind::Soul, None) if m.registry.iter().any(|r| same(r, &path)) => None,
        (Kind::Soul, None) => Some(path.clone()),
        (Kind::Folder, None) => Some(root.clone()),
    };

    let (mut gitignore, mut soul_unignored) = (None, false);
    if let Some(top) = work_tree(&root) {
        if !media_ignored(&top, &root) {
            if kind == Kind::Soul {
                soul_unignored = true;
            } else {
                let rel = root.strip_prefix(&top).unwrap_or(&root);
                gitignore = Some((top.join(".gitignore"), format!("{}/_ignore/", rel.display())));
            }
        }
    }

    let is_default = m.served.iter().any(|e| same(&e.root, &root)) && default_is(m, &root);
    let already = serving.is_some() && pan_yml.is_none() && gitignore.is_none() && (!opts.default || is_default);
    Ok(Plan {
        kind,
        id,
        root,
        list,
        pan_yml,
        gitignore,
        soul_unignored,
        set_default: opts.default && !is_default,
        already,
    })
}

fn default_is(m: &Machine, root: &Path) -> bool {
    let Ok(cfg) = crate::daemon::config::DaemonConfig::load_from_with(&m.config_file, None, false) else {
        return false;
    };
    let Some(d) = cfg.default else { return false };
    let d = expand_home(&d);
    m.served.iter().any(|e| same(&e.root, root) && (same(&e.declared, &d) || same(&e.root, &d) || e.id == d.to_string_lossy()))
}

/// Do what the plan says. Returns one line per change made.
pub fn apply(plan: &Plan, m: &Machine) -> Result<Vec<String>> {
    let mut done = Vec::new();
    if !plan.root.is_dir() {
        std::fs::create_dir_all(&plan.root).with_context(|| format!("create {}", plan.root.display()))?;
        done.push(format!("made {}", plan.root.display()));
    }
    if let Some(text) = &plan.pan_yml {
        let file = plan.root.join("pan.yml");
        std::fs::write(&file, text).with_context(|| format!("write {}", file.display()))?;
        done.push(format!("wrote {}", file.display()));
    }
    if let Some((file, line)) = &plan.gitignore {
        let mut text = std::fs::read_to_string(file).unwrap_or_default();
        if !text.is_empty() && !text.ends_with('\n') {
            text.push('\n');
        }
        text.push_str(line);
        text.push('\n');
        std::fs::write(file, text).with_context(|| format!("write {}", file.display()))?;
        done.push(format!("added {line} to {}", file.display()));
    }
    if plan.list.is_some() || plan.set_default {
        edit_config(&m.config_file, |c| {
            if let Some(p) = &plan.list {
                c.list(p)?;
            }
            if plan.set_default {
                c.set_default(plan.list.as_deref().unwrap_or(&plan.root))?;
            }
            Ok(())
        })?;
        if let Some(p) = &plan.list {
            done.push(format!("listed {} in {}", p.display(), m.config_file.display()));
        }
        if plan.set_default {
            done.push(format!("made {} the default store", plan.id));
        }
    }
    Ok(done)
}

/// What `remove` would take off pand's config: the line naming the store,
/// as written.
pub fn plan_remove(id: &str, m: &Machine) -> Result<String> {
    let Some(entry) = m.served.iter().find(|e| e.id == id) else {
        let known: Vec<&str> = m.served.iter().map(|e| e.id.as_str()).collect();
        bail!("pand serves no store named {id}; it serves {}", known.join(", "));
    };
    let listed = config_text(&m.config_file)?.listed()?;
    let line = listed.into_iter().find(|w| {
        let p = expand_home(Path::new(w));
        same(&p, &entry.declared) || same(&p, &entry.root)
    });
    let Some(line) = line else {
        bail!(
            "{id} is not listed in {}: pand serves it because the shared registry lists {} and it has a .pan folder. \
             `subtexture store remove` takes it out of the registry; its data stays where it is",
            m.config_file.display(),
            entry.declared.display()
        );
    };
    if default_is(m, &entry.root) {
        bail!("{id} is the default store; make another the default first (pan store add <path> --default)");
    }
    Ok(line)
}

/// Take the line off pand's config. The store's folder is not touched.
pub fn apply_remove(line: &str, m: &Machine) -> Result<()> {
    edit_config(&m.config_file, |c| c.unlist(line))
}

// ── pand's config, edited in place ──────────────────────────────────────────

/// pand's config as text, YAML or TOML by its extension, edited so that
/// every comment and every other key stays as it was.
pub enum ConfigText {
    Yaml(String),
    Toml(toml_edit::DocumentMut),
}

pub fn config_text(file: &Path) -> Result<ConfigText> {
    let raw = match std::fs::read_to_string(file) {
        Ok(r) => r,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => String::new(),
        Err(e) => return Err(anyhow!("read {}: {e}", file.display())),
    };
    Ok(if file.extension().is_some_and(|e| e == "toml") {
        ConfigText::Toml(raw.parse().with_context(|| format!("parse {}", file.display()))?)
    } else {
        ConfigText::Yaml(raw)
    })
}

/// The lines of a YAML `stores:` block: `(index, value)` for each `- item`,
/// and the index after the block's last line.
fn yaml_stores_block(lines: &[&str]) -> Option<(Vec<(usize, String)>, usize)> {
    let start = lines.iter().position(|l| l.trim_end() == "stores:")?;
    let mut items = Vec::new();
    let mut end = start + 1;
    for (i, l) in lines.iter().enumerate().skip(start + 1) {
        let t = l.trim_start();
        if t.is_empty() || t.starts_with('#') {
            continue;
        }
        if !l.starts_with(' ') && !l.starts_with('-') {
            break;
        }
        if let Some(v) = t.strip_prefix("- ") {
            items.push((i, v.trim().trim_matches('"').trim_matches('\'').to_string()));
        }
        end = i + 1;
    }
    Some((items, end))
}

impl ConfigText {
    /// The stores the file lists, as written.
    pub fn listed(&self) -> Result<Vec<String>> {
        Ok(match self {
            ConfigText::Yaml(t) => {
                let lines: Vec<&str> = t.lines().collect();
                yaml_stores_block(&lines).map(|(items, _)| items.into_iter().map(|(_, v)| v).collect()).unwrap_or_default()
            }
            ConfigText::Toml(d) => d
                .get("stores")
                .and_then(|v| v.as_array())
                .map(|a| a.iter().filter_map(|v| v.as_str().map(str::to_string)).collect())
                .unwrap_or_default(),
        })
    }

    /// Add `path` to the stores. A file that listed none served the
    /// standalone store at `~/.pan` alone; it keeps serving it.
    pub fn list(&mut self, path: &Path) -> Result<()> {
        let mut new: Vec<String> = Vec::new();
        if self.listed()?.is_empty() {
            new.push("~/.pan".into());
        }
        new.push(path.display().to_string());
        match self {
            ConfigText::Yaml(t) => {
                let lines: Vec<String> = t.lines().map(str::to_string).collect();
                let refs: Vec<&str> = lines.iter().map(String::as_str).collect();
                let mut out = lines.clone();
                match yaml_stores_block(&refs) {
                    Some((_, end)) => {
                        for (k, p) in new.iter().enumerate() {
                            out.insert(end + k, format!("  - {p}"));
                        }
                    }
                    None => {
                        out.push("stores:".into());
                        out.extend(new.iter().map(|p| format!("  - {p}")));
                    }
                }
                *t = out.join("\n") + "\n";
            }
            ConfigText::Toml(d) => {
                if d.get("stores").is_none() {
                    d["stores"] = toml_edit::value(toml_edit::Array::new());
                }
                let a = d["stores"].as_array_mut().ok_or_else(|| anyhow!("`stores` in pand's config is not a list"))?;
                for p in new {
                    a.push(p);
                }
            }
        }
        Ok(())
    }

    /// Take the store written as `line` off the list.
    pub fn unlist(&mut self, line: &str) -> Result<()> {
        match self {
            ConfigText::Yaml(t) => {
                let lines: Vec<&str> = t.lines().collect();
                let (items, _) = yaml_stores_block(&lines).ok_or_else(|| anyhow!("pand's config lists no stores"))?;
                let (i, _) = items.into_iter().find(|(_, v)| v == line).ok_or_else(|| anyhow!("{line} is not listed"))?;
                let mut out: Vec<&str> = lines.clone();
                out.remove(i);
                *t = out.join("\n") + "\n";
            }
            ConfigText::Toml(d) => {
                let a = d.get_mut("stores").and_then(|v| v.as_array_mut()).ok_or_else(|| anyhow!("pand's config lists no stores"))?;
                let i = a.iter().position(|v| v.as_str() == Some(line)).ok_or_else(|| anyhow!("{line} is not listed"))?;
                a.remove(i);
            }
        }
        Ok(())
    }

    /// Make the store at `path` the default.
    pub fn set_default(&mut self, path: &Path) -> Result<()> {
        let p = path.display().to_string();
        match self {
            ConfigText::Yaml(t) => {
                let mut lines: Vec<String> = t.lines().map(str::to_string).collect();
                match lines.iter().position(|l| l.starts_with("default:")) {
                    Some(i) => lines[i] = format!("default: {p}"),
                    None => lines.push(format!("default: {p}")),
                }
                *t = lines.join("\n") + "\n";
            }
            ConfigText::Toml(d) => d["default"] = toml_edit::value(p),
        }
        Ok(())
    }

    pub fn text(&self) -> String {
        match self {
            ConfigText::Yaml(t) => t.clone(),
            ConfigText::Toml(d) => d.to_string(),
        }
    }
}

/// Change pand's config: read it, change it, check pand would still read
/// it, keep a copy of the old one beside it, and write it whole.
fn edit_config(file: &Path, change: impl FnOnce(&mut ConfigText) -> Result<()>) -> Result<()> {
    let mut c = config_text(file)?;
    change(&mut c)?;
    let text = c.text();
    let dir = file.parent().ok_or_else(|| anyhow!("{} has no folder", file.display()))?;
    std::fs::create_dir_all(dir)?;
    // The extension stays last: it says whether the file is TOML or YAML.
    let ext = file.extension().and_then(|e| e.to_str()).unwrap_or("yml");
    let tmp = file.with_extension(format!("tmp-{}.{ext}", std::process::id()));
    std::fs::write(&tmp, &text)?;
    if let Err(e) = crate::daemon::config::DaemonConfig::load_from_with(&tmp, Some(&dir.join("prompts")), false) {
        let _ = std::fs::remove_file(&tmp);
        bail!("the changed config would not load, so {} was left as it was: {e:#}", file.display());
    }
    if file.exists() {
        let stamp = chrono::Local::now().format("%Y-%m-%d-%H%M%S");
        let name = file.file_name().and_then(|n| n.to_str()).unwrap_or("config");
        std::fs::copy(file, dir.join(format!("{name}.bak-{stamp}")))?;
    }
    std::fs::rename(&tmp, file)?;
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn machine(dir: &Path, config: &str, stores: &[&Path], registry: &[&Path]) -> Machine {
        let config_file = dir.join("config.yml");
        std::fs::write(&config_file, config).unwrap();
        let served = registry::resolve_all(&stores.iter().map(|p| p.to_path_buf()).collect::<Vec<_>>()).unwrap();
        Machine { config_file, served, registry: registry.iter().map(|p| p.to_path_buf()).collect() }
    }

    fn soul(dir: &Path, name: &str) -> PathBuf {
        let repo = dir.join(name);
        std::fs::create_dir_all(repo.join(".lex")).unwrap();
        std::process::Command::new("git").arg("init").arg("-q").arg(&repo).status().unwrap();
        std::fs::write(repo.join(".gitignore"), ".pan/_ignore/\n").unwrap();
        std::fs::write(repo.join(".lex/repo.yml"), format!("squad: mysquad\nusername: {name}\n")).unwrap();
        repo
    }

    #[test]
    fn a_soul_in_the_registry_needs_only_its_folder() {
        let dir = tempfile::tempdir().unwrap();
        let repo = soul(dir.path(), "alice");
        let m = machine(dir.path(), "stores:\n  - /elsewhere\n", &[], &[&repo]);
        let p = plan_add(&repo, &AddOptions::default(), &m).unwrap();
        assert_eq!((p.kind.clone(), p.id.as_str()), (Kind::Soul, "mysquad/alice"));
        assert_eq!(p.list, None);
        assert!(p.pan_yml.is_none() && p.gitignore.is_none() && !p.soul_unignored && !p.already);
        apply(&p, &m).unwrap();
        assert!(repo.join(".pan").is_dir());
        assert_eq!(std::fs::read_to_string(&m.config_file).unwrap(), "stores:\n  - /elsewhere\n");
    }

    #[test]
    fn a_soul_cannot_be_renamed_or_given_access_from_here() {
        let dir = tempfile::tempdir().unwrap();
        let repo = soul(dir.path(), "alice");
        let m = machine(dir.path(), "", &[], &[]);
        let rename = AddOptions { name: Some("bob".into()), ..Default::default() };
        assert!(plan_add(&repo, &rename, &m).unwrap_err().to_string().contains("cannot rename"));
        let owners = AddOptions { owners: vec![soul_address("mysquad", "bob")], ..Default::default() };
        assert!(plan_add(&repo, &owners, &m).unwrap_err().to_string().contains("repo.yml"));
        // Not in the registry: listed by its repo path.
        let p = plan_add(&repo, &AddOptions::default(), &m).unwrap();
        assert_eq!(p.list.as_deref(), Some(repo.canonicalize().unwrap().as_path()));
    }

    #[test]
    fn a_new_folder_store_gets_a_pan_yml_a_gitignore_line_and_a_config_line() {
        let dir = tempfile::tempdir().unwrap();
        let repo = dir.path().join("project");
        std::process::Command::new("git").arg("init").arg("-q").arg(&repo).status().unwrap();
        let photos = repo.join("photos");
        std::fs::create_dir_all(&photos).unwrap();
        let m = machine(dir.path(), "# mine\nstores:\n  # the old one\n  - ~/.pan\ndefault: ~/.pan\n", &[], &[]);

        let missing = plan_add(&photos, &AddOptions::default(), &m).unwrap_err().to_string();
        assert!(missing.contains("--org") && missing.contains("--name"), "{missing}");

        let opts = AddOptions {
            org: Some("mysquad".into()),
            name: Some("photos".into()),
            owners: vec![soul_address("mysquad", "alice")],
            ..Default::default()
        };
        let p = plan_add(&photos, &opts, &m).unwrap();
        assert_eq!(p.id, "mysquad/photos");
        let root = photos.canonicalize().unwrap().join(".pan");
        assert_eq!(p.root, root);
        assert_eq!(p.list.as_deref(), Some(root.as_path()));
        assert_eq!(p.gitignore.as_ref().map(|(_, l)| l.as_str()), Some("photos/.pan/_ignore/"));
        apply(&p, &m).unwrap();

        let yml = std::fs::read_to_string(root.join("pan.yml")).unwrap();
        assert!(yml.contains("org: mysquad\nstorage_id: photos\nvisibility: private\nowners:\n  - https://subtexture.org/mysquad/alice/soul/Soul/alice\n"), "{yml}");
        let d = crate::address::declared_at(&root).unwrap();
        assert_eq!(d.addresses, crate::address::Addresses::scoped("mysquad", "photos").unwrap());
        assert_eq!(d.owners.len(), 1);
        let cfg = std::fs::read_to_string(&m.config_file).unwrap();
        assert_eq!(cfg, format!("# mine\nstores:\n  # the old one\n  - ~/.pan\n  - {}\ndefault: ~/.pan\n", root.display()));
        assert!(std::fs::read_to_string(repo.join(".gitignore")).unwrap().contains("photos/.pan/_ignore/"));
        assert!(std::fs::read_dir(dir.path()).unwrap().any(|e| e.unwrap().file_name().to_string_lossy().starts_with("config.yml.bak-")));
    }

    #[test]
    fn names_that_cannot_be_a_root_or_are_taken_are_refused() {
        let dir = tempfile::tempdir().unwrap();
        let taken = dir.path().join("taken");
        std::fs::create_dir_all(&taken).unwrap();
        std::fs::write(taken.join("pan.yml"), "org: mysquad\nstorage_id: photos\n").unwrap();
        let m = machine(dir.path(), "", &[&taken], &[]);
        let new = dir.path().join("new");
        for (org, name) in [("My Squad", "photos"), ("mysquad", "abc123"), ("media", "photos")] {
            let o = AddOptions { org: Some(org.into()), name: Some(name.into()), ..Default::default() };
            assert!(plan_add(&new, &o, &m).is_err(), "{org}/{name}");
        }
        let o = AddOptions { org: Some("mysquad".into()), name: Some("photos".into()), ..Default::default() };
        assert!(plan_add(&new, &o, &m).unwrap_err().to_string().contains("already the name"));
        // The store already there is just already there.
        let p = plan_add(&taken, &AddOptions::default(), &m).unwrap();
        assert!(p.already, "{p:?}");
    }

    #[test]
    fn remove_takes_off_the_line_and_leaves_the_folder() {
        let dir = tempfile::tempdir().unwrap();
        let a = dir.path().join("a");
        let b = dir.path().join("b");
        for (p, n) in [(&a, "one"), (&b, "two")] {
            std::fs::create_dir_all(p).unwrap();
            std::fs::write(p.join("pan.yml"), format!("org: mysquad\nstorage_id: {n}\n")).unwrap();
        }
        let cfg = format!("stores:\n  - {}\n  - {}\ndefault: {}\n", a.display(), b.display(), a.display());
        let m = machine(dir.path(), &cfg, &[&a, &b], &[]);
        assert!(plan_remove("mysquad/one", &m).unwrap_err().to_string().contains("default"));
        let line = plan_remove("mysquad/two", &m).unwrap();
        apply_remove(&line, &m).unwrap();
        assert_eq!(std::fs::read_to_string(&m.config_file).unwrap(), format!("stores:\n  - {}\ndefault: {}\n", a.display(), a.display()));
        assert!(b.join("pan.yml").is_file());
        assert!(plan_remove("mysquad/nobody", &m).is_err());
    }

    #[test]
    fn a_toml_config_keeps_its_comments() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("config.toml");
        std::fs::write(&file, "# pand\nport = 7403\nstores = [\"~/.pan\"] # mine\n").unwrap();
        edit_config(&file, |c| c.list(Path::new("/x/.pan"))).unwrap();
        let t = std::fs::read_to_string(&file).unwrap();
        assert!(t.starts_with("# pand\nport = 7403\n") && t.contains("\"/x/.pan\""), "{t}");
        edit_config(&file, |c| c.unlist("/x/.pan")).unwrap();
        assert!(!std::fs::read_to_string(&file).unwrap().contains("/x/.pan"));
    }
}
