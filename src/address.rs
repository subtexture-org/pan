//! The addresses of one store.
//!
//! Every instance address and graph name a store holds begins with the
//! store's own root: `https://subtexture.org/{squad}/{user}/`
//! for a store that belongs to a soul with a squad and a username, and
//! `https://subtexture.org/` for a store with neither. One pand serves many
//! stores, so the root is a property of the open store, never a constant.
//! Ontology addresses (`https://subtexture.org/ontology/...`) never carry it.
//!
//! With root `R`:
//!
//! - an instance: `R` + `pan/Image/abcd2345`
//! - the one named graph: `R` + `pan/NamedGraph/pan`
//! - the soul that owns the store: `R` + `soul/Soul/{user}`
//!
//! The short reference form written into image files and HTTP answers,
//! `<pan/Image/abcd2345>`, is relative to the store's root: three segments
//! name a thing of this store, four a thing of another user in the same
//! squad (`<user/pan/Image/x>`), five a thing in another squad
//! (`<squad/user/pan/Image/x>`).

use std::path::{Path, PathBuf};

use anyhow::{anyhow, Result};
use oxigraph::model::{GraphName, NamedNode};

/// Where every address begins. A store with no squad and user has this as
/// its root.
pub const PLATFORM_ROOT: &str = "https://subtexture.org/";

/// What follows the root in the name of the store's one named graph.
const GRAPH_TAIL: &str = "pan/NamedGraph/pan";

/// Words a squad or username may not be: each is the first segment of some
/// other kind of address. The same list git-lex keeps.
const RESERVED_NAMES: &[&str] = &[
    "ontology",
    "subtexture",
    "soul",
    "copia",
    "pan",
    "ravel",
    "horae",
    "pool",
    "syrinx",
];

/// The rule git-lex applies to a squad and to a username: one word of
/// lowercase letters and digits, with at least one letter that is not a hex
/// digit, and not a reserved word.
pub fn valid_username(name: &str) -> bool {
    !name.is_empty()
        && name.chars().all(|c| c.is_ascii_lowercase() || c.is_ascii_digit())
        && name.chars().any(|c| ('g'..='z').contains(&c))
        && !RESERVED_NAMES.contains(&name)
}

/// The root one store's addresses are built on, and everything derived
/// from it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Addresses {
    /// Always ends with `/`.
    root: String,
    /// `(squad, user)` when the root carries them.
    scope: Option<(String, String)>,
}

impl Addresses {
    /// The root with no squad and user: `https://subtexture.org/`.
    pub fn unscoped() -> Self {
        Addresses { root: PLATFORM_ROOT.to_string(), scope: None }
    }

    /// The root of one user's store in a squad:
    /// `https://subtexture.org/{squad}/{user}/`. None when either name breaks
    /// [`valid_username`].
    pub fn scoped(squad: &str, user: &str) -> Option<Self> {
        if !valid_username(squad) || !valid_username(user) {
            return None;
        }
        Some(Addresses {
            root: format!("{PLATFORM_ROOT}{squad}/{user}/"),
            scope: Some((squad.to_string(), user.to_string())),
        })
    }

    /// Read a root back from its text: `https://subtexture.org/` or
    /// `https://subtexture.org/{squad}/{user}/`. Any other shape is an error.
    pub fn from_root(root: &str) -> Result<Self> {
        let rest = root
            .strip_prefix(PLATFORM_ROOT)
            .ok_or_else(|| anyhow!("{root} is not a store root: it does not start with {PLATFORM_ROOT}"))?;
        if rest.is_empty() {
            return Ok(Self::unscoped());
        }
        let parts: Vec<&str> = rest.split('/').collect();
        match parts.as_slice() {
            [squad, user, ""] if !squad.is_empty() && !user.is_empty() => Ok(Addresses {
                root: root.to_string(),
                scope: Some((squad.to_string(), user.to_string())),
            }),
            _ => Err(anyhow!(
                "{root} is not a store root: expected {PLATFORM_ROOT} or {PLATFORM_ROOT}{{squad}}/{{user}}/"
            )),
        }
    }

    /// The store's root, ending with `/`.
    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn squad(&self) -> Option<&str> {
        self.scope.as_ref().map(|(s, _)| s.as_str())
    }

    pub fn user(&self) -> Option<&str> {
        self.scope.as_ref().map(|(_, u)| u.as_str())
    }

    /// What every Pan instance address in this store starts with:
    /// `{root}pan/`.
    pub fn media_ns(&self) -> String {
        format!("{}pan/", self.root)
    }

    /// The address of one Pan instance: `{root}pan/{class}/{id}`.
    pub fn instance_iri(&self, class: &str, id: &str) -> String {
        format!("{}pan/{class}/{id}", self.root)
    }

    /// The name of the one named graph every fact of this store is in:
    /// `{root}pan/NamedGraph/pan`.
    pub fn graph_iri(&self) -> String {
        format!("{}{GRAPH_TAIL}", self.root)
    }

    /// [`Addresses::graph_iri`] as the graph name a quad is built with.
    pub fn graph(&self) -> GraphName {
        GraphName::NamedNode(self.graph_node())
    }

    /// [`Addresses::graph_iri`] as a node, for statements about the graph.
    pub fn graph_node(&self) -> NamedNode {
        NamedNode::new_unchecked(self.graph_iri())
    }

    /// The soul that owns the store, `{root}soul/Soul/{user}`, when the
    /// store has a user.
    pub fn owner_iri(&self) -> Option<String> {
        self.user().map(|user| format!("{}soul/Soul/{user}", self.root))
    }

    /// The root a graph name says its store has, if the name is a Pan graph
    /// name: it starts with `https://subtexture.org/` and ends with
    /// `pan/NamedGraph/pan`, and the root is everything before that ending.
    pub fn root_of_graph_name(graph_iri: &str) -> Option<&str> {
        if !graph_iri.starts_with(PLATFORM_ROOT) {
            return None;
        }
        graph_iri.strip_suffix(GRAPH_TAIL)
    }

    /// The short reference form of an address, as an image file's XMP and
    /// an HTTP answer carry it.
    ///
    /// A store with no squad and user drops `https://subtexture.org/` and keeps
    /// the rest, whatever it is. A store with a squad and user writes:
    ///
    /// - a thing under its own root as three segments, `<pan/Image/x>`;
    /// - a thing of another user in the same squad as four,
    ///   `<user/pan/Image/x>`;
    /// - a thing in another squad as five, `<squad/user/pan/Image/x>`.
    ///
    /// Anything else is returned as it was given, the full address. That
    /// includes an address in the shape with no squad and user,
    /// `https://subtexture.org/pan/Image/x`, met by a store that has them:
    /// written as three segments it would read back as a thing of this
    /// store, which it is not.
    pub fn bracket(&self, iri: &str) -> String {
        let Some((squad, _)) = &self.scope else {
            return match iri.strip_prefix(PLATFORM_ROOT) {
                Some(rest) => format!("<{rest}>"),
                None => iri.to_string(),
            };
        };
        if let Some(rest) = iri.strip_prefix(&self.root) {
            if segments(rest) == Some(3) {
                return format!("<{rest}>");
            }
            return iri.to_string();
        }
        let Some(rest) = iri.strip_prefix(PLATFORM_ROOT) else {
            return iri.to_string();
        };
        if let Some(in_squad) = rest.strip_prefix(&format!("{squad}/")) {
            if segments(in_squad) == Some(4) {
                return format!("<{in_squad}>");
            }
            return iri.to_string();
        }
        if segments(rest) == Some(5) {
            return format!("<{rest}>");
        }
        iri.to_string()
    }

    /// The inverse of [`Addresses::bracket`]: `<ns/Class/id>` to the full
    /// address. None if the text is not a reference: no brackets,
    /// whitespace inside, a leading `/`, or fewer than three segments.
    ///
    /// Three segments name a thing of this store. In a store with a squad
    /// and user, four segments name a thing of another user in the same
    /// squad and five a thing in another squad; any other count is not a
    /// reference. A store with no squad and user puts `https://subtexture.org/`
    /// in front of whatever has three segments or more.
    pub fn iri_from_bracket(&self, text: &str) -> Option<String> {
        let inner = text.trim().strip_prefix('<')?.strip_suffix('>')?;
        if inner.is_empty() || inner.chars().any(char::is_whitespace) || inner.starts_with('/') {
            return None;
        }
        let count = inner.split('/').filter(|s| !s.is_empty()).count();
        if count < 3 {
            return None;
        }
        let Some((squad, _)) = &self.scope else {
            return Some(format!("{PLATFORM_ROOT}{inner}"));
        };
        match count {
            3 => Some(format!("{}{inner}", self.root)),
            4 => Some(format!("{PLATFORM_ROOT}{squad}/{inner}")),
            5 => Some(format!("{PLATFORM_ROOT}{inner}")),
            _ => None,
        }
    }

    /// A full address handed in from outside, as this store holds it. A
    /// store with a squad and user is still handed addresses in the shape
    /// with neither, `https://subtexture.org/pan/Image/x` or
    /// `https://subtexture.org/copia/Moment/x`, by callers and producers that
    /// learned them before the store's addresses moved. In this store such
    /// an address names this store's own thing, the same reading a move of
    /// the store's addresses gives it, and it is returned in the store's
    /// shape so one store never holds two shapes. Ontology addresses, and
    /// anything that is not exactly `namespace/Class/id` under the platform
    /// root, are returned unchanged.
    pub fn own_form(&self, iri: &str) -> String {
        if self.scope.is_none() || iri.starts_with(&self.root) {
            return iri.to_string();
        }
        let Some(tail) = iri.strip_prefix(PLATFORM_ROOT) else {
            return iri.to_string();
        };
        let parts: Vec<&str> = tail.split('/').collect();
        match parts.as_slice() {
            [ns, class, id]
                if !ns.is_empty()
                    && *ns != "ontology"
                    && !id.is_empty()
                    && class.starts_with(|c: char| c.is_ascii_uppercase()) =>
            {
                format!("{}{tail}", self.root)
            }
            _ => iri.to_string(),
        }
    }
}

/// How many `/`-separated segments a path has, or None if any is empty.
fn segments(path: &str) -> Option<usize> {
    let parts: Vec<&str> = path.split('/').collect();
    if parts.iter().any(|p| p.is_empty()) {
        return None;
    }
    Some(parts.len())
}

/// Who may read a store, as `.lex/repo.yml` says it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Visibility {
    #[default]
    Private,
    Shared,
    Public,
}

impl Visibility {
    /// The word as repo.yml and the graph carry it.
    pub fn as_str(&self) -> &'static str {
        match self {
            Visibility::Private => "private",
            Visibility::Shared => "shared",
            Visibility::Public => "public",
        }
    }
}

/// What the repo a store sits in declares about it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Declared {
    pub addresses: Addresses,
    pub visibility: Visibility,
    /// Whom a shared store is shared with: the address of each soul or
    /// squad, as written.
    pub readable_by: Vec<String>,
    /// Souls who own the store beside its own soul: the address of each.
    pub owners: Vec<String>,
}

/// The `.lex/repo.yml` that speaks for a store: the one in the repo whose
/// `.pan` directory the store is. A store anywhere else has none.
fn repo_yml_of(store_root: &Path) -> Option<PathBuf> {
    if store_root.file_name().and_then(|n| n.to_str()) != Some(".pan") {
        return None;
    }
    Some(store_root.parent()?.join(".lex").join("repo.yml"))
}

/// The root, owners and readers a store declares, from one of two files.
///
/// A soul's store is `<repo>/.pan`, and `<repo>/.lex/repo.yml` speaks for it:
/// when `squad:` and `username:` are there and both pass [`valid_username`]
/// the root is `https://subtexture.org/{squad}/{username}/`.
///
/// Any other store speaks for itself in its own `pan.yml`, with `org:` and
/// `storage_id:` in place of `squad:` and `username:`. `default/default`,
/// the standalone Pan's own store, keeps the platform root.
///
/// Either way, with neither name the root is `https://subtexture.org/`, and
/// the access keys are the same:
/// `visibility:` is `private`, `shared` or `public`, `private` when absent;
/// any other value is an error naming the file and the value.
/// `readable_by:` lists whom a shared store is shared with, each the address
/// of a soul (`https://subtexture.org/{squad}/{user}/soul/Soul/{user}`) or of a
/// whole squad (`https://subtexture.org/{squad}`). `owners:` lists souls who
/// read and write the store as its own soul does, each a soul's address. The
/// three may instead sit in an `access:` block.
///
/// A missing file declares nothing. A file that is not YAML is warned about
/// and declares nothing, as git-lex treats it.
pub fn declared_at(store_root: &Path) -> Result<Declared> {
    if let Some(path) = repo_yml_of(store_root).filter(|p| p.is_file()) {
        return declared_in(&path, "squad", "username");
    }
    declared_in(&store_root.join("pan.yml"), "org", "storage_id")
}

fn declared_in(path: &Path, org_key: &str, name_key: &str) -> Result<Declared> {
    let nothing = Declared { addresses: Addresses::unscoped(), visibility: Visibility::Private, readable_by: Vec::new(), owners: Vec::new() };
    let Ok(raw) = std::fs::read_to_string(path) else {
        return Ok(nothing);
    };
    let yml: serde_yaml::Value = match serde_yaml::from_str(&raw) {
        Ok(v) => v,
        Err(e) => {
            tracing::warn!(file = %path.display(), "not valid YAML ({e}); the store is opened with the platform root and no access rules");
            return Ok(nothing);
        }
    };
    let text = |key: &str| yml.get(key).and_then(|v| v.as_str()).map(str::trim);
    // The access keys sit at the top of the file, or in an `access:` block;
    // the top of the file is read first.
    let access = yml.get("access").filter(|a| a.is_mapping());
    let stated = |key: &str| yml.get(key).or_else(|| access.and_then(|a| a.get(key)));
    // A list may be written as one address or as a sequence of them.
    let listed = |key: &str| -> Vec<String> {
        match stated(key) {
            Some(serde_yaml::Value::String(one)) => vec![one.trim().to_string()],
            Some(serde_yaml::Value::Sequence(many)) => {
                many.iter().filter_map(|v| v.as_str()).map(|s| s.trim().to_string()).collect()
            }
            _ => Vec::new(),
        }
        .into_iter()
        .filter(|s| !s.is_empty())
        .collect()
    };
    let readable_by = listed("readable_by");
    let owners = listed("owners");
    let visibility = match stated("visibility") {
        None | Some(serde_yaml::Value::Null) => Visibility::Private,
        Some(v) => match v.as_str().map(str::trim) {
            Some("private") => Visibility::Private,
            Some("shared") => Visibility::Shared,
            Some("public") => Visibility::Public,
            _ => {
                let written = serde_yaml::to_string(v).unwrap_or_default();
                return Err(anyhow!(
                    "{} has visibility: {}, which is not one of private, shared or public. The store was not opened.",
                    path.display(),
                    written.trim()
                ));
            }
        },
    };
    let addresses = match (text(org_key), text(name_key)) {
        (Some(crate::config::DEFAULT_ORG), Some(crate::config::DEFAULT_STORAGE_ID)) => Addresses::unscoped(),
        (Some(org), Some(name)) => Addresses::scoped(org, name).unwrap_or_else(Addresses::unscoped),
        _ => Addresses::unscoped(),
    };
    Ok(Declared { addresses, visibility, readable_by, owners })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn scoped() -> Addresses {
        Addresses::scoped("mysquad", "alice").unwrap()
    }

    #[test]
    fn a_store_with_no_squad_and_user_keeps_the_addresses_it_always_had() {
        let a = Addresses::unscoped();
        assert_eq!(a.root(), "https://subtexture.org/");
        assert_eq!(a.media_ns(), crate::config::PAN_MEDIA_NS);
        assert_eq!(a.graph_iri(), crate::config::PAN_GRAPH_IRI);
        assert_eq!(a.graph(), crate::config::pan_graph());
        assert_eq!(a.owner_iri(), None);
        assert_eq!((a.squad(), a.user()), (None, None));
        assert_eq!(a.bracket("https://subtexture.org/pan/Image/x"), "<pan/Image/x>");
        assert_eq!(a.bracket("https://subtexture.org/a/b/c/d/e/f"), "<a/b/c/d/e/f>");
        assert_eq!(a.bracket("urn:other"), "urn:other");
        assert_eq!(a.iri_from_bracket("<copia/Moment/m1>").as_deref(), Some("https://subtexture.org/copia/Moment/m1"));
        assert_eq!(a.iri_from_bracket("<a/b/c/d>").as_deref(), Some("https://subtexture.org/a/b/c/d"));
        assert_eq!(a.iri_from_bracket("<copia/Moment>"), None);
        assert_eq!(a.own_form("https://subtexture.org/pan/Image/x"), "https://subtexture.org/pan/Image/x");
    }

    #[test]
    fn a_store_with_a_squad_and_user_carries_them_in_every_address() {
        let a = scoped();
        assert_eq!(a.root(), "https://subtexture.org/mysquad/alice/");
        assert_eq!((a.squad(), a.user()), (Some("mysquad"), Some("alice")));
        assert_eq!(a.media_ns(), "https://subtexture.org/mysquad/alice/pan/");
        assert_eq!(a.instance_iri("Image", "abcd2345"), "https://subtexture.org/mysquad/alice/pan/Image/abcd2345");
        assert_eq!(a.graph_iri(), "https://subtexture.org/mysquad/alice/pan/NamedGraph/pan");
        assert_eq!(a.owner_iri().as_deref(), Some("https://subtexture.org/mysquad/alice/soul/Soul/alice"));
        assert_eq!(Addresses::from_root(a.root()).unwrap(), a);
        assert_eq!(Addresses::root_of_graph_name(&a.graph_iri()), Some(a.root()));
        assert_eq!(Addresses::root_of_graph_name(crate::config::PAN_GRAPH_IRI), Some("https://subtexture.org/"));
        assert_eq!(Addresses::root_of_graph_name("https://example.org/pan/NamedGraph/pan"), None);
        assert!(Addresses::from_root("https://subtexture.org/onlyone/").is_err());
    }

    #[test]
    fn brackets_of_a_scoped_store_count_segments() {
        let a = scoped();
        let own = "https://subtexture.org/mysquad/alice/pan/Image/x";
        let squadmate = "https://subtexture.org/mysquad/bob/copia/Moment/m1";
        let elsewhere = "https://subtexture.org/othersquad/someuser/pan/Image/y";
        assert_eq!(a.bracket(own), "<pan/Image/x>");
        assert_eq!(a.bracket("https://subtexture.org/mysquad/alice/copia/Moment/m1"), "<copia/Moment/m1>");
        assert_eq!(a.bracket(squadmate), "<bob/copia/Moment/m1>");
        assert_eq!(a.bracket(elsewhere), "<othersquad/someuser/pan/Image/y>");
        // The shape with no squad and user is never shortened here: three
        // segments would read back as this store's own thing.
        let old = "https://subtexture.org/pan/Image/x";
        assert_eq!(a.bracket(old), old);
        assert_eq!(a.bracket("urn:other"), "urn:other");

        assert_eq!(a.iri_from_bracket("<pan/Image/x>").as_deref(), Some(own));
        assert_eq!(a.iri_from_bracket("<bob/copia/Moment/m1>").as_deref(), Some(squadmate));
        assert_eq!(a.iri_from_bracket("<othersquad/someuser/pan/Image/y>").as_deref(), Some(elsewhere));
        assert_eq!(a.iri_from_bracket("<a/b/c/d/e/f>"), None);
        assert_eq!(a.iri_from_bracket("<copia/Moment>"), None);
        for iri in [own, squadmate, elsewhere] {
            assert_eq!(a.iri_from_bracket(&a.bracket(iri)).as_deref(), Some(iri));
        }
        assert_eq!(a.own_form(old), own);
        // Any namespace: a full address in the shape with no squad and user
        // names this store's thing. Ontology addresses, other stores and
        // anything that is not namespace/Class/id stay as given.
        assert_eq!(a.own_form("https://subtexture.org/copia/Moment/m1"), "https://subtexture.org/mysquad/alice/copia/Moment/m1");
        for same in [own, squadmate, elsewhere, "https://subtexture.org/ontology/pan/Image", "https://subtexture.org/pan/Image", "urn:other"] {
            assert_eq!(a.own_form(same), same);
        }
        assert_eq!(Addresses::unscoped().own_form(old), old);
    }

    #[test]
    fn names_follow_the_git_lex_rule() {
        assert!(valid_username("alice"));
        assert!(valid_username("7squad"));
        assert!(!valid_username(""));
        assert!(!valid_username("Alice"));
        assert!(!valid_username("abc123"), "hex digits only could be the start of a commit id");
        assert!(!valid_username("pan"));
        assert!(!valid_username("al-ice"));
        assert!(Addresses::scoped("pan", "alice").is_none());
    }

    #[test]
    fn repo_yml_declares_the_root_and_the_visibility() {
        let dir = tempfile::tempdir().unwrap();
        let soul = dir.path().join("soul");
        std::fs::create_dir_all(soul.join(".lex")).unwrap();
        let store = soul.join(".pan");
        let write = |text: &str| std::fs::write(soul.join(".lex/repo.yml"), text).unwrap();

        // No file: nothing declared.
        std::fs::remove_dir_all(soul.join(".lex")).unwrap();
        assert_eq!(declared_at(&store).unwrap().addresses, Addresses::unscoped());
        std::fs::create_dir_all(soul.join(".lex")).unwrap();

        write("name: X\nsquad: mysquad\nusername: alice\nvisibility: shared\n");
        let d = declared_at(&store).unwrap();
        assert_eq!(d.addresses, scoped());
        assert_eq!(d.visibility, Visibility::Shared);

        // One of the two missing, or invalid: the root with neither.
        write("squad: mysquad\n");
        let d = declared_at(&store).unwrap();
        assert_eq!(d.addresses, Addresses::unscoped());
        assert_eq!(d.visibility, Visibility::Private);
        write("squad: mysquad\nusername: Not Valid\n");
        assert_eq!(declared_at(&store).unwrap().addresses, Addresses::unscoped());

        write("squad: mysquad\nusername: alice\nvisibility: secret\n");
        let err = declared_at(&store).unwrap_err().to_string();
        assert!(err.contains("repo.yml") && err.contains("secret"), "{err}");

        // A store that is not <repo>/.pan reads no repo.yml at all.
        write("squad: mysquad\nusername: alice\n");
        assert_eq!(declared_at(&soul.join("elsewhere")).unwrap().addresses, Addresses::unscoped());
    }

    #[test]
    fn a_store_outside_a_soul_declares_itself_in_its_own_pan_yml() {
        let dir = tempfile::tempdir().unwrap();
        let store = dir.path().join("photos").join(".pan");
        std::fs::create_dir_all(&store).unwrap();
        let write = |text: &str| std::fs::write(store.join("pan.yml"), text).unwrap();

        write("org: mysquad\nstorage_id: alice\nvisibility: shared\nowners:\n  - https://subtexture.org/mysquad/bob/soul/Soul/bob\nreadable_by: https://subtexture.org/mysquad\n");
        let d = declared_at(&store).unwrap();
        assert_eq!(d.addresses, scoped());
        assert_eq!(d.visibility, Visibility::Shared);
        assert_eq!(d.owners, vec!["https://subtexture.org/mysquad/bob/soul/Soul/bob".to_string()]);
        assert_eq!(d.readable_by, vec!["https://subtexture.org/mysquad".to_string()]);

        // The standalone Pan's own store keeps the platform root.
        write("org: default\nstorage_id: default\n");
        assert_eq!(declared_at(&store).unwrap().addresses, Addresses::unscoped());
        // So does one with no org, or a name that cannot be a root.
        write("storage_id: alice\n");
        assert_eq!(declared_at(&store).unwrap().addresses, Addresses::unscoped());
        write("org: mysquad\nstorage_id: Not_Valid\n");
        assert_eq!(declared_at(&store).unwrap().addresses, Addresses::unscoped());

        // A soul's repo.yml, when there is one, speaks instead.
        std::fs::create_dir_all(dir.path().join("photos/.lex")).unwrap();
        std::fs::write(dir.path().join("photos/.lex/repo.yml"), "squad: other\nusername: carol\n").unwrap();
        write("org: mysquad\nstorage_id: alice\n");
        assert_eq!(declared_at(&store).unwrap().addresses, Addresses::scoped("other", "carol").unwrap());
    }
}

/// Whole stores opened under each kind of root.
#[cfg(test)]
mod store_tests {
    use super::*;
    use crate::{Pan, QueryResults, PAN_NS};
    use oxigraph::model::{GraphNameRef, Quad};

    const SCOPED_ROOT: &str = "https://subtexture.org/mysquad/alice/";
    const SCOPED_GRAPH: &str = "https://subtexture.org/mysquad/alice/pan/NamedGraph/pan";
    const RDF_TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";

    fn png(seed: u8) -> Vec<u8> {
        let img = image::RgbaImage::from_pixel(8, 8, image::Rgba([seed, 20, 30, 255]));
        let mut out = std::io::Cursor::new(Vec::new());
        img.write_to(&mut out, image::ImageFormat::Png).unwrap();
        out.into_inner()
    }

    /// A PNG carrying a producer's block about the file itself.
    fn png_with(seed: u8, root_fields: &str) -> Vec<u8> {
        let packet = format!(
            "<?xpacket begin=\"\u{feff}\" id=\"W5M0MpCehiHzreSzNTczkc9d\"?>\n\
             <x:xmpmeta xmlns:x=\"adobe:ns:meta/\">\n\
             <rdf:RDF xmlns:rdf=\"http://www.w3.org/1999/02/22-rdf-syntax-ns#\">\n\
             <rdf:Description rdf:about=\"\" xmlns:pan=\"https://subtexture.org/ontology/pan/\">\n\
             {root_fields}\n\
             </rdf:Description>\n\
             </rdf:RDF>\n</x:xmpmeta>\n<?xpacket end=\"w\"?>"
        );
        crate::xmp::write_packet_into_png_bytes(&png(seed), &packet).unwrap()
    }

    /// `<tmp>/soul` with a repo.yml naming a squad and a username; the
    /// store is `<tmp>/soul/.pan`.
    fn soul(visibility: &str) -> (tempfile::TempDir, PathBuf) {
        let dir = tempfile::tempdir().unwrap();
        let soul = dir.path().join("soul");
        declare(&soul, visibility);
        (dir, soul.join(".pan"))
    }

    fn declare(soul: &Path, visibility: &str) {
        std::fs::create_dir_all(soul.join(".lex")).unwrap();
        std::fs::write(
            soul.join(".lex/repo.yml"),
            format!("name: Test\nsquad: mysquad\nusername: alice\nvisibility: {visibility}\n"),
        )
        .unwrap();
    }

    fn rows(results: QueryResults<'_>) -> Vec<String> {
        let QueryResults::Solutions(sols) = results else {
            panic!("not a SELECT");
        };
        let columns: Vec<String> = sols.variables().iter().map(|v| v.as_str().to_string()).collect();
        let mut rows: Vec<String> = sols
            .map(|s| {
                let s = s.unwrap();
                columns
                    .iter()
                    .map(|c| s.get(c.as_str()).map(|t| t.to_string()).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join(" ")
            })
            .collect();
        rows.sort();
        rows
    }

    fn asked(pan: &Pan, sparql: &str) -> Vec<String> {
        rows(pan.ask(sparql, None).unwrap().0)
    }

    fn unnamed(pan: &Pan) -> Vec<String> {
        let mut all: Vec<String> = pan
            .store
            .quads_for_pattern(None, None, None, Some(GraphNameRef::DefaultGraph))
            .map(|q| q.unwrap().to_string())
            .collect();
        all.sort();
        all
    }

    fn xmp_of(pan: &Pan, id: &str) -> String {
        let (bytes, _) = pan.get(id).unwrap();
        crate::xmp::read_xmp_packet_from_bytes(&bytes).unwrap().expect("the stored image carries XMP")
    }

    fn related_to(pan: &Pan, id: &str) -> Vec<String> {
        pan.facts_for(id)
            .unwrap()
            .into_iter()
            .find(|(p, _)| p == &format!("{PAN_NS}relatedToId"))
            .map(|(_, v)| v)
            .unwrap_or_default()
    }

    const DESCRIPTION: &str = "SELECT ?g ?p ?o WHERE { ?g a pan:NamedGraph ; ?p ?o }";

    #[test]
    fn the_graphs_description_is_in_the_unnamed_graph_and_not_inside_the_graph() {
        let dir = tempfile::tempdir().unwrap();
        let pan = Pan::open(dir.path()).unwrap();
        let g = crate::config::PAN_GRAPH_IRI;
        let described = format!("<{g}> <{RDF_TYPE}> <{PAN_NS}NamedGraph>");
        // A store with no user has no owner and no visibility to state.
        assert_eq!(asked(&pan, DESCRIPTION), vec![described.clone()]);
        assert_eq!(unnamed(&pan), vec![described.clone()]);
        assert_eq!(asked(&pan, "SELECT ?g WHERE { GRAPH ?g { ?g a pan:NamedGraph } }"), Vec::<String>::new());
        // pand's own queries see the store's graph alone.
        assert_eq!(rows(pan.query("SELECT ?g WHERE { ?g a pan:NamedGraph }").unwrap()), Vec::<String>::new());

        // An older pand wrote the description inside the graph. The next
        // open takes it out, and writes the one in the unnamed graph once.
        let inside = Quad::new(
            pan.addresses().graph_node(),
            oxigraph::model::NamedNode::new_unchecked(RDF_TYPE),
            oxigraph::model::NamedNode::new_unchecked(format!("{PAN_NS}NamedGraph")),
            pan.addresses().graph(),
        );
        pan.store.insert(inside.as_ref()).unwrap();
        assert!(pan.store.contains(inside.as_ref()).unwrap());
        drop(pan);
        let pan = Pan::open(dir.path()).unwrap();
        assert!(!pan.store.contains(inside.as_ref()).unwrap(), "the description inside the graph is removed at open");
        assert_eq!(asked(&pan, "SELECT ?g WHERE { GRAPH ?g { ?g a pan:NamedGraph } }"), Vec::<String>::new());
        assert_eq!(unnamed(&pan), vec![described]);
        assert_eq!(pan.addresses(), &Addresses::unscoped());
        assert_eq!(pan.addresses_to_move(), None);
    }

    #[test]
    fn a_store_with_a_squad_and_user_carries_them_in_every_address_it_writes() {
        let (_dir, store_root) = soul("private");
        let pan = Pan::open(&store_root).unwrap();
        assert_eq!(pan.addresses().root(), SCOPED_ROOT);
        assert_eq!(pan.addresses_to_move(), None);

        let arrival = png_with(1, "<pan:relatedToId>&lt;copia/Moment/m1&gt;</pan:relatedToId>");
        let put = pan.put(&arrival, Some("image/png")).unwrap();
        assert_eq!(put.iri, format!("{SCOPED_ROOT}pan/Image/{}", put.id));
        // The reference in the arriving file is the Moment of this soul.
        assert_eq!(related_to(&pan, &put.id), vec![format!("{SCOPED_ROOT}copia/Moment/m1")]);

        // A set, a member, a record file: everything a store writes.
        let set = pan.imageset_create(Some("a set")).unwrap();
        assert_eq!(set.iri, format!("{SCOPED_ROOT}pan/ImageSet/{}", set.id));
        pan.imageset_add(&set.id, &put.id).unwrap();
        let record = crate::enrich::EnrichmentRecord::new(crate::gen_pan_id(), "Caption", "a-model")
            .field("shortCaption", "A wolf.");
        let record_rel = pan
            .write_enrichment(&put.id, "caption", "captionData", "a-model", &[record], crate::RecordFile::default())
            .unwrap();

        // The file still says the short form, which reads against the root.
        let xmp = xmp_of(&pan, &put.id);
        assert!(xmp.contains(&format!("<pan:id>&lt;pan/Image/{}&gt;</pan:id>", put.id)), "{xmp}");
        assert!(xmp.contains(&format!("<pan:relatedToId>&lt;pan/ImageSet/{}&gt;</pan:relatedToId>", set.id)), "{xmp}");
        assert!(xmp.contains("&lt;copia/Moment/m1&gt;"), "{xmp}");
        assert!(!xmp.contains("mysquad"), "the file carries no root: {xmp}");

        // Every statement is in the store's graph, but for the graph's own
        // description, which is in the unnamed graph and names the owner.
        let all: Vec<Quad> = pan.store.iter().map(|q| q.unwrap()).collect();
        // In the order the rows sort: rdf:type first, then owner, visibility.
        let description = vec![
            format!("<{SCOPED_GRAPH}> <{RDF_TYPE}> <{PAN_NS}NamedGraph>"),
            format!("<{SCOPED_GRAPH}> <{PAN_NS}owner> <{SCOPED_ROOT}soul/Soul/alice>"),
            format!("<{SCOPED_GRAPH}> <{PAN_NS}visibility> \"private\""),
        ];
        assert_eq!(unnamed(&pan), description);
        assert_eq!(asked(&pan, DESCRIPTION), description);
        assert_eq!(asked(&pan, "SELECT ?g WHERE { GRAPH ?g { ?g a pan:NamedGraph } }"), Vec::<String>::new());
        let in_graph = all.iter().filter(|q| q.graph_name == pan.addresses().graph()).count();
        assert!(in_graph > 10);
        assert_eq!(in_graph, all.len() - description.len(), "every other statement is in <{SCOPED_GRAPH}>");
        for q in &all {
            let text = q.to_string();
            assert!(!text.contains("<https://subtexture.org/pan/"), "an address without the store's root: {text}");
            assert!(!text.contains("<https://subtexture.org/copia/"), "an address without the store's root: {text}");
        }

        // The files a store writes name the same graph in the fourth column.
        let fourth = format!("<{SCOPED_GRAPH}> .");
        let record_text = std::fs::read_to_string(pan.layout.abs(&record_rel)).unwrap();
        let set_text = std::fs::read_to_string(
            pan.mediasets_root(&crate::imageset::IMAGESET).join(format!("{}.nq", set.id)),
        )
        .unwrap();
        for text in [&record_text, &set_text] {
            assert!(!text.is_empty());
            assert!(text.lines().all(|l| l.ends_with(&fourth)), "{text}");
            assert!(!text.contains("<https://subtexture.org/pan/"), "{text}");
        }

        // Closed and opened again, the store has the same root, the set
        // read back from its file, and one description still.
        let (id, set_id) = (put.id.clone(), set.id.clone());
        drop(pan);
        let pan = Pan::open(&store_root).unwrap();
        assert_eq!(pan.addresses().root(), SCOPED_ROOT);
        assert_eq!(pan.addresses_to_move(), None);
        assert_eq!(pan.subject_for(&id).unwrap().map(|n| n.into_string()), Some(put.iri.clone()));
        assert_eq!(pan.imageset_members(&set_id).unwrap(), vec![put.iri.clone()]);
        assert_eq!(unnamed(&pan), description);
    }

    #[test]
    fn the_visibility_in_the_graph_follows_repo_yml() {
        let (dir, store_root) = soul("shared");
        let pan = Pan::open(&store_root).unwrap();
        let visibility = format!("<{SCOPED_GRAPH}> <{PAN_NS}visibility> \"shared\"");
        assert!(unnamed(&pan).contains(&visibility));
        drop(pan);
        // Changed in repo.yml: the old value is replaced, not joined.
        declare(&dir.path().join("soul"), "public");
        let pan = Pan::open(&store_root).unwrap();
        let said = unnamed(&pan);
        assert_eq!(said.iter().filter(|q| q.contains("/visibility>")).count(), 1, "{said:?}");
        assert!(said.contains(&format!("<{SCOPED_GRAPH}> <{PAN_NS}visibility> \"public\"")), "{said:?}");
        drop(pan);
        declare(&dir.path().join("soul"), "everyone");
        let err = Pan::open(&store_root).err().expect("an unknown visibility refuses the open").to_string();
        assert!(err.contains("repo.yml") && err.contains("everyone"), "{err}");
    }

    #[test]
    fn a_caller_may_name_a_thing_in_any_of_four_forms() {
        let (_dir, store_root) = soul("private");
        let pan = Pan::open(&store_root).unwrap();
        let put = pan.put(&png(1), Some("image/png")).unwrap();
        let other = pan.put(&png(2), Some("image/png")).unwrap();
        let id = &put.id;
        let forms = [
            id.clone(),
            format!("<pan/Image/{id}>"),
            format!("{SCOPED_ROOT}pan/Image/{id}"),
            // The address from before the store's addresses carried a root.
            format!("https://subtexture.org/pan/Image/{id}"),
        ];
        for form in &forms {
            assert_eq!(&crate::bare_id(form), id, "{form}");
            assert_eq!(
                pan.subject_for(&crate::bare_id(form)).unwrap().map(|n| n.into_string()),
                Some(put.iri.clone()),
                "{form}"
            );
        }
        // The same four as the target of a link; each is this store's image.
        for form in &forms[1..] {
            let link = vec![("relatedToId".to_string(), serde_json::Value::String(form.clone()))];
            pan.set_fields(&other.id, &link).unwrap();
            assert_eq!(related_to(&pan, &other.id), vec![put.iri.clone()], "{form}");
            pan.unset_fields(&other.id, &[format!("relatedToId={form}")]).unwrap();
            assert_eq!(related_to(&pan, &other.id), Vec::<String>::new(), "{form}");
        }
        // Short forms an HTTP answer gives for the store's own things.
        assert_eq!(pan.addresses().bracket(&put.iri), format!("<pan/Image/{id}>"));
    }

    #[test]
    fn references_to_other_stores_arrive_with_four_and_five_segments() {
        let (_dir, store_root) = soul("private");
        let pan = Pan::open(&store_root).unwrap();
        let arrival = png_with(
            1,
            "<pan:relatedToId>&lt;bob/copia/Moment/m2&gt;</pan:relatedToId>\n\
             <pan:relatedToId>&lt;othersquad/someuser/copia/Moment/m3&gt;</pan:relatedToId>",
        );
        let put = pan.put(&arrival, Some("image/png")).unwrap();
        let mut found = related_to(&pan, &put.id);
        found.sort();
        assert_eq!(
            found,
            vec![
                "https://subtexture.org/mysquad/bob/copia/Moment/m2".to_string(),
                "https://subtexture.org/othersquad/someuser/copia/Moment/m3".to_string(),
            ]
        );
    }

    #[test]
    fn data_in_the_old_shape_keeps_the_old_shape_until_it_is_moved() {
        let dir = tempfile::tempdir().unwrap();
        let soul = dir.path().join("soul");
        let store_root = soul.join(".pan");
        // The repo declares nothing yet: the store is written with no root.
        let pan = Pan::open(&store_root).unwrap();
        let put = pan.put(&png(1), Some("image/png")).unwrap();
        assert_eq!(put.iri, format!("https://subtexture.org/pan/Image/{}", put.id));
        drop(pan);

        // Now the repo names a squad and a username. The data has not been
        // moved, so the store opens as it is and says what is waiting.
        declare(&soul, "private");
        let pan = Pan::open(&store_root).unwrap();
        assert_eq!(pan.addresses(), &Addresses::unscoped());
        assert_eq!(
            pan.addresses_to_move(),
            Some(("https://subtexture.org/".to_string(), SCOPED_ROOT.to_string()))
        );
        let next = pan.put(&png(2), Some("image/png")).unwrap();
        assert_eq!(next.iri, format!("https://subtexture.org/pan/Image/{}", next.id), "one shape in one store");
        let graphs: Vec<String> = pan.store.named_graphs().map(|g| g.unwrap().to_string()).collect();
        assert_eq!(graphs, vec![format!("<{}>", crate::config::PAN_GRAPH_IRI)]);
        assert!(!pan.store.iter().any(|q| q.unwrap().to_string().contains("mysquad")));
    }

    #[test]
    fn a_move_begun_and_not_finished_refuses_the_open() {
        let (_dir, store_root) = soul("private");
        drop(Pan::open(&store_root).unwrap());
        let marker = store_root.join("_ignore").join(crate::ADDRESS_MOVE_MARKER);
        assert_eq!(marker.file_name().unwrap(), "address-move-in-progress");
        std::fs::write(&marker, "").unwrap();
        let err = Pan::open(&store_root).err().expect("the open is refused").to_string();
        assert!(err.contains("started and not finished") && err.contains("address-move-in-progress"), "{err}");
        std::fs::remove_file(&marker).unwrap();
        assert_eq!(Pan::open(&store_root).unwrap().addresses().root(), SCOPED_ROOT);
    }

    #[test]
    fn two_pan_graphs_in_one_store_refuse_the_open() {
        let (_dir, store_root) = soul("private");
        let pan = Pan::open(&store_root).unwrap();
        let stray = Quad::new(
            oxigraph::model::NamedNode::new_unchecked("https://subtexture.org/pan/Image/old00001"),
            oxigraph::model::NamedNode::new_unchecked(RDF_TYPE),
            oxigraph::model::NamedNode::new_unchecked(format!("{PAN_NS}Image")),
            crate::config::pan_graph(),
        );
        pan.store.insert(stray.as_ref()).unwrap();
        drop(pan);
        let err = Pan::open(&store_root).err().expect("the open is refused").to_string();
        assert!(err.contains(SCOPED_GRAPH) && err.contains(crate::config::PAN_GRAPH_IRI), "{err}");
    }
}
