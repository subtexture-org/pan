//! Pan configuration — ONE optional file, `<root>/pan.yml`.
//!
//! Config you cannot get wrong: every field has a sensible single-user default,
//! and a missing file means "all defaults." The two Mode-1 settings from the
//! spec are the root dir (where this file lives) and the `storage_id`.
//!
//! Detectors are `{role → endpoint URL}`, every entry optional — Pan ships zero
//! models and works with none configured (graph-only query mode). Per-role
//! endpoints (not one multi-endpoint) so a user can mix providers.

use anyhow::{Context, Result};
use serde::{Deserialize, Serialize};
use std::collections::HashMap;
use std::path::{Path, PathBuf};

pub const PAN_NS: &str = "https://subtexture.org/ontology/pan/";

/// The a-box (instance) base. Subtexture-wide convention:
/// `https://subtexture.org/<application>/<Class>/<instanceId>` — application slug,
/// then the CAPITALIZED class from the application's kit ontology, then the
/// id. Pan is not special: `https://subtexture.org/pan/Image/k7m2p9x4`, with
/// `Image` = `pan:Image` from ontology/pan.ttl. A SEPARATE constant from
/// `PAN_NS` (vocabulary) — different lifecycles. The IRI is stable identity;
/// a future resolver (Syrinx) can dereference it (Cool URIs).
///
/// This is the shape of a store with no squad and user, whose root is
/// `https://subtexture.org/`. A store that has them
/// carries them in every address, so no code that reads or writes a store
/// uses this constant: it asks the store's [`crate::Addresses`]. It stays
/// for tests and as the fixed point `Addresses` is checked against.
pub const PAN_MEDIA_NS: &str = "https://subtexture.org/pan/";

/// The one named graph every fact pand writes goes into,
/// `<pan/NamedGraph/pan>`, an instance of pan:NamedGraph, as a store
/// with no squad and user names it. Record files
/// carry the graph name in their fourth column. The name is built on the
/// store's root like every other address: code asks
/// the store's [`crate::Addresses`] for it, and this constant stays for
/// tests only.
pub const PAN_GRAPH_IRI: &str = "https://subtexture.org/pan/NamedGraph/pan";

/// [`PAN_GRAPH_IRI`] as the graph name a quad is built with. For tests; a
/// store's own graph is `Addresses::graph`.
pub fn pan_graph() -> oxigraph::model::GraphName {
    oxigraph::model::GraphName::NamedNode(oxigraph::model::NamedNode::new_unchecked(PAN_GRAPH_IRI))
}

pub const COPIA_NS: &str = "https://subtexture.org/ontology/copia/";

/// The base kit's namespace. Pan WRITES nothing under it (every fact Pan
/// records is spelled pan:, in the file and in the graph);
/// it is here for the SPARQL prefix and to recognise a git-lex:id arriving
/// in a producer's file as another store's identity, which stays out.
pub const GIT_LEX_NS: &str = "https://subtexture.org/ontology/git-lex/";

/// RFC3339 in SYSTEM LOCAL time, to the second — the one timestamp format
/// every `*Date` property carries (system time across the board, not UTC).
pub fn now_local() -> String {
    chrono::Local::now().to_rfc3339_opts(chrono::SecondsFormat::Secs, false)
}

pub const DEFAULT_ORG: &str = "default";
pub const DEFAULT_STORAGE_ID: &str = "default";
pub const DEFAULT_INDEX_ID: &str = "default";

/// The parsed pan.yml. All fields optional on disk; `PanConfig::load` applies
/// defaults so the rest of the code never sees an Option it doesn't want.
///
/// `deny_unknown_fields`: a mistyped key (`stroage_id:`) is a LOUD error, not a
/// silently-ignored line that leaves you wondering why your config did nothing
/// ("config you cannot get wrong" — you find out at load, not never).
#[derive(Debug, Clone, Deserialize, Serialize, Default)]
#[serde(deny_unknown_fields)]
pub struct PanYml {
    /// The org a bare store belongs to: a squad's name for a store the squad
    /// shares, `default` when absent.
    pub org: Option<String>,
    pub storage_id: Option<String>,
    pub storage_root: Option<PathBuf>,
    pub index_id: Option<String>,
    /// Extra namespace prefixes for facts + queries, e.g. `copia: https://…/copia/`.
    #[serde(default)]
    pub prefixes: HashMap<String, String>,
    pub default_prefix: Option<String>,
    /// Detector role → endpoint URL. Known roles: embed, caption, pose, sam3 —
    /// but the map is open: a new role is a new entry, not a code change.
    #[serde(default)]
    pub detectors: HashMap<String, String>,
    /// Who may read and write a store that is not a soul's: the same keys,
    /// read the same way, as a soul's `.lex/repo.yml`. Read by
    /// [`crate::address::declared_at`], not here.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub visibility: Option<serde_yaml::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub owners: Option<serde_yaml::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub readable_by: Option<serde_yaml::Value>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access: Option<serde_yaml::Value>,
}

/// Fully-resolved runtime config.
#[derive(Debug, Clone)]
pub struct PanConfig {
    pub root: PathBuf,
    pub org: String,
    pub storage_id: String,
    pub storage_root_override: Option<PathBuf>,
    pub index_id: String,
    /// Full prefix map: `pan:` always present, plus pan.yml extras.
    pub prefixes: HashMap<String, String>,
    pub default_prefix: String,
    pub detectors: HashMap<String, String>,
}

impl PanConfig {
    /// Load `<root>/pan.yml` if present, else all defaults. LOUD on a present
    /// but unparseable file — a config typo must not silently become defaults.
    pub fn load(root: &Path) -> Result<Self> {
        let yml_path = root.join("pan.yml");
        let yml: PanYml = if yml_path.exists() {
            let raw = std::fs::read_to_string(&yml_path)
                .with_context(|| format!("read {}", yml_path.display()))?;
            serde_yaml::from_str(&raw).with_context(|| format!("parse {}", yml_path.display()))?
        } else {
            PanYml::default()
        };

        let mut prefixes = yml.prefixes;
        prefixes
            .entry("pan".to_string())
            .or_insert_with(|| PAN_NS.to_string());
        // copia: is an application vocabulary a store commonly receives
        // (a producer's momentId rides in on its deliveries), so it is
        // known by default; a pan.yml entry still overrides it.
        prefixes
            .entry("copia".to_string())
            .or_insert_with(|| COPIA_NS.to_string());

        Ok(PanConfig {
            root: root.to_path_buf(),
            org: yml.org.unwrap_or_else(|| DEFAULT_ORG.to_string()),
            storage_id: yml
                .storage_id
                .unwrap_or_else(|| DEFAULT_STORAGE_ID.to_string()),
            storage_root_override: yml.storage_root,
            index_id: yml.index_id.unwrap_or_else(|| DEFAULT_INDEX_ID.to_string()),
            prefixes,
            default_prefix: yml.default_prefix.unwrap_or_else(|| "pan".to_string()),
            detectors: yml.detectors,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_file_is_all_defaults() {
        let dir = tempfile::tempdir().unwrap();
        let cfg = PanConfig::load(dir.path()).unwrap();
        assert_eq!(cfg.storage_id, "default");
        assert_eq!(cfg.index_id, "default");
        assert_eq!(cfg.prefixes.get("pan").unwrap(), PAN_NS);
        assert!(cfg.detectors.is_empty());
        assert!(cfg.storage_root_override.is_none());
    }

    #[test]
    fn yml_fields_resolve() {
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(
            dir.path().join("pan.yml"),
            "storage_id: my-store\nstorage_root: /mnt/media\nindex_id: clip-768\nprefixes:\n  copia: https://subtexture.org/ontology/kit/copia/\ndetectors:\n  embed: http://127.0.0.1:1215/embed\n",
        )
        .unwrap();
        let cfg = PanConfig::load(dir.path()).unwrap();
        assert_eq!(cfg.storage_id, "my-store");
        assert_eq!(
            cfg.storage_root_override,
            Some(PathBuf::from("/mnt/media"))
        );
        assert_eq!(cfg.index_id, "clip-768");
        assert!(cfg.prefixes.contains_key("pan"), "pan: always registered");
        assert!(cfg.prefixes.contains_key("copia"));
        assert_eq!(
            cfg.detectors.get("embed").unwrap(),
            "http://127.0.0.1:1215/embed"
        );
    }

    #[test]
    fn broken_yml_fails_loud() {
        // A config typo is an error, not silently-defaults.
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("pan.yml"), "storage_id: [unclosed").unwrap();
        assert!(PanConfig::load(dir.path()).is_err());
    }
}
