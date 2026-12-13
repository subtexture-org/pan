//! Who is calling pand.
//!
//! Pan does not own identity and does not need one to work: with no
//! `identity:` block in config.yml this module does nothing and pand answers
//! as it always has. That is Pan installed on its own.
//!
//! When a block names a provider, every request is passed through it once,
//! before any handler runs, and the handler can ask who the caller is
//! (Pan accepts identity from whatever the install provides, Subtexture's
//! first, and stays usable without any).
//!
//! What a provider is asked for is one thing: given the request's
//! `Authorization` header, either a caller, or "nobody said", or "someone
//! said and it does not check out". pand then follows three rules, the same
//! for every provider:
//!
//! - No header: the request proceeds, the caller is unknown.
//! - A header that checks out: the request proceeds, the caller is known.
//! - A header that fails the check: 401. A broken token is a fault someone
//!   needs to see; treating it as no token would hide it.
//!
//! A caller is one value or two: who the request is for, and, when a
//! service sent it for them, which service (a service's token is accepted
//! and pand says who is acting; what a grant permits is not checked yet).
//!
//! Nothing is refused for WHO the caller is. Which callers may read or write
//! which store is not decided, and when it is, the check goes in
//! `http::identify`, the one place every request already passes.
//!
//! THE CHECK ITSELF IS NOT PAN'S. Subtexture tokens and grants are checked
//! by `tessera`, the library every Subtexture daemon uses, so they all check
//! the same way. This module chooses the provider from
//! config.yml and hands tessera the header. tessera also has a scope check
//! and a named-graph read check; pand calls neither yet.
//!
//! ADDING A PROVIDER: add a variant to [`Identity`], a name for it in
//! [`Identity::from_config`], and its check in [`Identity::identify`]. Nothing
//! else in pand knows which provider is in use.

use anyhow::{anyhow, Result};
use serde::Deserialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// A caller whose claim was checked: who the request is for (`subject`, the
/// identity's address exactly as the machine's key list gives it) and, when
/// a service sent it for them, which service (`actor`). "alice, through
/// some-ui" and "alice, from a terminal" are different facts, so
/// both values are kept.
pub use tessera::Caller;

/// The `identity:` block of config.yml.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct IdentityYml {
    /// Which system says who a caller is. `subtexture` is the one built.
    pub provider: String,
    /// `subtexture`: the public keys of the agents on this machine, a JWKS
    /// file (RFC 7517). Absent = `jwks.json` in the machine's identity
    /// folder, which every tool of the stack shares.
    #[serde(default)]
    pub keys: Option<PathBuf>,
}

/// What pand found out about one request's caller. Handlers read it from the
/// request's extensions.
#[derive(Debug, Clone, Default)]
pub struct Seen(pub Option<Caller>);

/// The provider in use on this install.
#[derive(Debug, Clone)]
pub enum Identity {
    /// No `identity:` block. Nothing is read from a request and nothing is
    /// checked: every caller is unknown.
    Off,
    /// Subtexture tokens, checked by tessera against the machine's list of
    /// public keys (`keys`) and, for a service's token, the list of grants,
    /// `grants.json` beside it.
    Subtexture { keys: PathBuf, check: Arc<tessera::Keyring> },
}

impl Identity {
    /// The provider config.yml asks for. `home` is where `~` leads.
    pub fn from_config(yml: Option<&IdentityYml>, home: Option<&Path>) -> Result<Self> {
        let Some(yml) = yml else {
            return Ok(Identity::Off);
        };
        match yml.provider.trim() {
            "subtexture" => {
                let keys = match &yml.keys {
                    Some(p) => p.clone(),
                    None => home
                        .map(|h| tessera::SubtexturePaths::for_home(h).jwks_file())
                        .ok_or_else(|| anyhow!("identity: no home directory to find the identity folder in; give `keys:` a path"))?,
                };
                Ok(Self::subtexture(keys))
            }
            other => Err(anyhow!(
                "identity: provider {other:?} is not built into this pand. The one that is: subtexture. \
                 To run with no identity at all, remove the identity: block. \
                 A new provider is added in src/daemon/identity.rs."
            )),
        }
    }

    /// Subtexture tokens checked against the key list at `keys`.
    fn subtexture(keys: PathBuf) -> Self {
        let check = Arc::new(tessera::Keyring::subtexture_at(keys.clone()));
        Identity::Subtexture { keys, check }
    }

    /// The provider's name, as config.yml spells it; `off` when there is none.
    pub fn name(&self) -> &'static str {
        match self {
            Identity::Off => "off",
            Identity::Subtexture { .. } => "subtexture",
        }
    }

    /// The machine's owner, when the identity folder names one. The owner
    /// may read and write every store.
    pub fn machine_owner(&self) -> Option<tessera::Owner> {
        match self {
            Identity::Off => None,
            Identity::Subtexture { check, .. } => check.owner().ok().flatten(),
        }
    }

    /// Who sent a request carrying this `Authorization` header.
    ///
    /// `Ok(None)`: no header was sent (or no provider is configured); the
    /// caller is unknown and is never recorded as anyone.
    /// `Err`: a header was sent and it does not check out; the reason is for
    /// the caller to read. That covers a false or broken token, a header
    /// that is not `Bearer <token>`, and a machine whose key list cannot be
    /// read: a claim that cannot be checked is refused, not waved through.
    pub fn identify(&self, authorization: Option<&str>, now: u64) -> std::result::Result<Option<Caller>, String> {
        match self {
            Identity::Off => Ok(None),
            Identity::Subtexture { check, .. } => check.identify(authorization, now).map_err(|e| e.0),
        }
    }
}

#[cfg(test)]
mod tests {
    //! pand's side of the check: that a header reaches tessera and its
    //! answer comes back as pand's three rules. What makes a token good or
    //! bad in detail is tested in tessera.
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use base64::Engine;
    use ed25519_dalek::Signer;

    const KID: &str = "495d8c70114a9918ecba0bc4d49ba3653b5930fb";
    const OLD: &str = "https://subtexture.org/soul/Soul/";
    const NOW: u64 = 1_800_000_000;
    const DAY: u64 = 24 * 3600;
    const SERVICE: &str = "some-ui";

    fn key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[7u8; 32])
    }

    fn service_key() -> ed25519_dalek::SigningKey {
        ed25519_dalek::SigningKey::from_bytes(&[3u8; 32])
    }

    fn x_of(k: &ed25519_dalek::SigningKey) -> String {
        URL_SAFE_NO_PAD.encode(k.verifying_key().as_bytes())
    }

    /// The key list, with the key's own address on it when `sub` is given.
    fn jwks_text(sub: Option<&str>) -> String {
        let sub = sub.map(|s| format!(r#","sub":"{s}","username":"alice""#)).unwrap_or_default();
        format!(r#"{{"keys":[{{"alg":"EdDSA","crv":"Ed25519","kid":"{KID}","kty":"OKP","use":"sig","x":"{}"{sub}}}]}}"#, x_of(&key()))
    }

    fn sign(header: &str, claims: &str, with: &ed25519_dalek::SigningKey) -> String {
        let h = URL_SAFE_NO_PAD.encode(header);
        let c = URL_SAFE_NO_PAD.encode(claims);
        let s = URL_SAFE_NO_PAD.encode(with.sign(format!("{h}.{c}").as_bytes()).to_bytes());
        format!("{h}.{c}.{s}")
    }

    fn header() -> String {
        format!(r#"{{"alg":"EdDSA","typ":"JWT","kid":"{KID}"}}"#)
    }

    fn claims(sub: &str, aud: &str, iat: u64, exp: u64) -> String {
        format!(r#"{{"iss":"{sub}","sub":"{sub}","aud":"{aud}","iat":{iat},"exp":{exp},"jti":"t"}}"#)
    }

    fn me() -> String {
        format!("{OLD}{KID}")
    }

    fn good() -> String {
        sign(&header(), &claims(&me(), "subtexture", NOW - 10, NOW + 3600), &key())
    }

    /// A grant from the listed identity to SERVICE, holding `holder`'s key.
    fn grant(jti: &str, iat: u64, exp: u64, holder: &ed25519_dalek::SigningKey, signer: &ed25519_dalek::SigningKey) -> String {
        let h = format!(r#"{{"alg":"EdDSA","typ":"grant+jwt","kid":"{KID}"}}"#);
        let c = format!(
            r#"{{"iss":"{me}","sub":"{me}","aud":"subtexture","iat":{iat},"exp":{exp},"jti":"{jti}","service":"{SERVICE}","scope":"pan:read","cnf":{{"jwk":{{"kty":"OKP","crv":"Ed25519","x":"{x}"}}}}}}"#,
            me = me(),
            x = x_of(holder)
        );
        sign(&h, &c, signer)
    }

    fn good_grant() -> String {
        grant("g1", NOW - 100, NOW + 90 * DAY, &service_key(), &key())
    }

    /// A service's token carrying `grant`, signed with `with`.
    fn acting(grant: &str, sub: &str, actor: &str, iat: u64, exp: u64, with: &ed25519_dalek::SigningKey) -> String {
        let c = format!(
            r#"{{"iss":"service:{actor}","sub":"{sub}","act":{{"sub":"{actor}"}},"aud":"subtexture","iat":{iat},"exp":{exp},"jti":"t","grant":"{grant}"}}"#
        );
        sign(r#"{"alg":"EdDSA","typ":"JWT"}"#, &c, with)
    }

    fn good_acting() -> String {
        acting(&good_grant(), &me(), SERVICE, NOW - 10, NOW + 3600, &service_key())
    }

    /// A machine: a folder holding the key list and, when `granted` names a
    /// service key, a list with grant `g1` on it for that key.
    struct Machine(tempfile::TempDir);

    impl Machine {
        fn new(sub: Option<&str>) -> Self {
            let dir = tempfile::tempdir().unwrap();
            std::fs::write(dir.path().join("jwks.json"), jwks_text(sub)).unwrap();
            Machine(dir)
        }

        fn grants(self, jti: &str, x: &str, ended: bool) -> Self {
            let ended = if ended { r#","ended":1"# } else { "" };
            std::fs::write(
                self.0.path().join("grants.json"),
                format!(r#"{{"grants":[{{"jti":"{jti}","grantor":"{KID}","service":"{SERVICE}","scope":"pan:read","x":"{x}","iat":0,"exp":0{ended}}}]}}"#),
            )
            .unwrap();
            self
        }

        fn check(&self, token: &str) -> std::result::Result<Caller, String> {
            Identity::subtexture(self.0.path().join("jwks.json"))
                .identify(Some(&format!("Bearer {token}")), NOW)
                .map(|c| c.expect("a header was sent"))
        }
    }

    fn check(token: &str) -> std::result::Result<Caller, String> {
        Machine::new(None).check(token)
    }

    #[test]
    fn a_good_token_names_its_agent() {
        let seen = check(&good()).unwrap();
        assert_eq!(seen.subject, me());
        assert_eq!(seen.actor, None);
    }

    #[test]
    fn a_service_with_a_grant_in_force_is_the_grantor_through_that_service() {
        let m = Machine::new(None).grants("g1", &x_of(&service_key()), false);
        let seen = m.check(&good_acting()).unwrap();
        assert_eq!(seen.subject, me());
        assert_eq!(seen.actor.as_deref(), Some(SERVICE));
    }

    #[test]
    fn every_way_a_service_token_can_be_wrong_is_refused_with_its_reason() {
        let x = x_of(&service_key());
        let m = Machine::new(None).grants("g1", &x, false);
        let refused = |t: &str| m.check(t).unwrap_err();
        // Expired.
        let t = acting(&good_grant(), &me(), SERVICE, NOW - 7200, NOW - 1, &service_key());
        assert!(refused(&t).contains("expired"));
        // Good for longer than seven days.
        let t = acting(&good_grant(), &me(), SERVICE, NOW - 10, NOW + 8 * 24 * 3600, &service_key());
        assert!(refused(&t).contains("lifetime"));
        // Altered after signing.
        let mut parts: Vec<String> = good_acting().split('.').map(String::from).collect();
        parts[1] = URL_SAFE_NO_PAD.encode(
            String::from_utf8(URL_SAFE_NO_PAD.decode(&parts[1]).unwrap()).unwrap().replace(&format!("{}", NOW + 3600), &format!("{}", NOW + 7200)),
        );
        assert!(refused(&parts.join(".")).contains("not signed by the service"));
        // Signed with a key other than the one the grant names.
        let stranger = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let t = acting(&good_grant(), &me(), SERVICE, NOW - 10, NOW + 3600, &stranger);
        assert!(refused(&t).contains("not signed by the service"));
        // The grant presented as if it were a token.
        assert!(refused(&good_grant()).contains("this is a grant"));
        // A grant nobody on the key list signed: a stranger granting in the
        // listed identity's name.
        let forged = grant("g1", NOW - 100, NOW + 90 * DAY, &service_key(), &stranger);
        let t = acting(&forged, &me(), SERVICE, NOW - 10, NOW + 3600, &service_key());
        assert!(refused(&t).contains("grant's signature"));
        // A real grant, a different service name on the token.
        let t = acting(&good_grant(), &me(), "other-ui", NOW - 10, NOW + 3600, &service_key());
        assert!(refused(&t).contains("different service"));
        // A real grant, the token speaking for someone else.
        let other = format!("{OLD}0a1b2c0000000000000000000000000000000000");
        let t = acting(&good_grant(), &other, SERVICE, NOW - 10, NOW + 3600, &service_key());
        assert!(refused(&t).contains("someone other"));
        // A grant too short to be one (a day), and one already over.
        let short = grant("g1", NOW - 100, NOW + DAY, &service_key(), &key());
        let t = acting(&short, &me(), SERVICE, NOW - 10, NOW + 3600, &service_key());
        assert!(refused(&t).contains("grant's lifetime"));
        let over = grant("g1", NOW - 90 * DAY, NOW - 1, &service_key(), &key());
        let t = acting(&over, &me(), SERVICE, NOW - 10, NOW + 3600, &service_key());
        assert!(refused(&t).contains("grant has expired"));
        // A token that would outlive its grant.
        let ending = grant("g1", NOW - 89 * DAY, NOW + 600, &service_key(), &key());
        let t = acting(&ending, &me(), SERVICE, NOW - 10, NOW + 3600, &service_key());
        assert!(refused(&t).contains("outlives"));
        // A signed grant that is not on the machine's list (a replaced one).
        let old = grant("g0", NOW - 100, NOW + 90 * DAY, &service_key(), &key());
        let t = acting(&old, &me(), SERVICE, NOW - 10, NOW + 3600, &service_key());
        assert!(refused(&t).contains("not on this machine's list"));
        // On the list, and the list names a different key for it.
        let l = Machine::new(None).grants("g1", &x_of(&stranger), false);
        assert!(l.check(&good_acting()).unwrap_err().contains("does not match what"));
        // Ended.
        let l = Machine::new(None).grants("g1", &x, true);
        assert!(l.check(&good_acting()).unwrap_err().contains("ended"));
        // No list of grants on this machine at all.
        assert!(check(&good_acting()).unwrap_err().contains("list of grants"));
    }

    #[test]
    fn the_address_a_token_must_carry_is_the_one_listed_with_its_key() {
        let named = "https://subtexture.org/mysquad/alice/soul/Soul/alice";
        let m = Machine::new(Some(named));
        // The listed address is accepted and is what the caller is known by.
        let t = sign(&header(), &claims(named, "subtexture", NOW - 10, NOW + 3600), &key());
        assert_eq!(m.check(&t).unwrap().subject, named);
        // The address built from the key's id is no longer this agent's.
        assert!(m.check(&good()).unwrap_err().contains("different"));
        // And a key list with no address on the key still means the old one.
        assert!(check(&t).unwrap_err().contains("different"));
        assert_eq!(check(&good()).unwrap().subject, me());
    }

    #[test]
    fn a_grant_signed_under_the_old_address_is_refused_once_the_key_lists_a_new_one() {
        let x = x_of(&service_key());
        assert!(Machine::new(None).grants("g1", &x, false).check(&good_acting()).is_ok());
        let m = Machine::new(Some("https://subtexture.org/mysquad/alice/soul/Soul/alice")).grants("g1", &x, false);
        assert!(m.check(&good_acting()).unwrap_err().contains("different identity"));
    }

    #[test]
    fn every_way_a_token_can_be_wrong_is_refused_with_its_reason() {
        // The payload changed after signing.
        let mut parts: Vec<String> = good().split('.').map(String::from).collect();
        parts[1] = URL_SAFE_NO_PAD.encode(claims(&me(), "subtexture", NOW - 10, NOW + 7200));
        assert!(check(&parts.join(".")).unwrap_err().contains("does not match"));
        // Made for someone else.
        let t = sign(&header(), &claims(&me(), "elsewhere", NOW - 10, NOW + 3600), &key());
        assert!(check(&t).unwrap_err().contains("not for"));
        // Expired.
        let t = sign(&header(), &claims(&me(), "subtexture", NOW - 7200, NOW - 1), &key());
        assert!(check(&t).unwrap_err().contains("expired"));
        // Dated in the future.
        let t = sign(&header(), &claims(&me(), "subtexture", NOW + 600, NOW + 3600), &key());
        assert!(check(&t).unwrap_err().contains("future"));
        // Good for longer than seven days.
        let t = sign(&header(), &claims(&me(), "subtexture", NOW - 10, NOW + 8 * 24 * 3600), &key());
        assert!(check(&t).unwrap_err().contains("lifetime"));
        // Signed by the listed key, claiming to be another agent.
        let other = format!("{OLD}0a1b2c0000000000000000000000000000000000");
        let t = sign(&header(), &claims(&other, "subtexture", NOW - 10, NOW + 3600), &key());
        assert!(check(&t).unwrap_err().contains("different"));
        // Unsigned, saying so in its own header.
        let h = URL_SAFE_NO_PAD.encode(format!(r#"{{"alg":"none","kid":"{KID}"}}"#));
        let c = URL_SAFE_NO_PAD.encode(claims(&me(), "subtexture", NOW - 10, NOW + 3600));
        assert!(check(&format!("{h}.{c}.")).unwrap_err().contains("EdDSA"));
        // Signed by a key that is not on the list.
        let stranger = ed25519_dalek::SigningKey::from_bytes(&[9u8; 32]);
        let t = sign(&header(), &claims(&me(), "subtexture", NOW - 10, NOW + 3600), &stranger);
        assert!(check(&t).unwrap_err().contains("does not match"));
        // A key id nobody has.
        let h = r#"{"alg":"EdDSA","kid":"0000000000000000000000000000000000000000"}"#;
        let t = sign(h, &claims(&me(), "subtexture", NOW - 10, NOW + 3600), &key());
        assert!(check(&t).unwrap_err().contains("has the id"));
        // Not a token at all.
        assert!(check("hello").unwrap_err().contains("three parts"));
    }

    #[test]
    fn no_header_is_an_unknown_caller_and_a_bad_one_is_an_error() {
        let m = Machine::new(None);
        let p = Identity::subtexture(m.0.path().join("jwks.json"));
        assert_eq!(p.identify(None, NOW).unwrap(), None);
        let seen = p.identify(Some(&format!("Bearer {}", good())), NOW).unwrap().unwrap();
        assert_eq!(seen.subject, me());
        assert!(p.identify(Some("Bearer nonsense"), NOW).is_err());
        // A header in any other form is a claim that cannot be checked, and
        // is refused the same way.
        assert!(p.identify(Some("Basic dXNlcjpwdw=="), NOW).unwrap_err().contains("Bearer"));
    }

    #[test]
    fn a_token_nothing_can_check_is_refused_and_no_header_still_passes() {
        // No key list on this machine. A request with no header is served as
        // ever; one that makes a claim is told the claim cannot be checked.
        let dir = tempfile::tempdir().unwrap();
        let p = Identity::subtexture(dir.path().join("absent.json"));
        assert_eq!(p.identify(None, NOW).unwrap(), None);
        assert!(p.identify(Some(&format!("Bearer {}", good())), NOW).unwrap_err().contains("cannot read"));
    }

    #[test]
    fn off_reads_nothing_and_an_unbuilt_provider_stops_the_start() {
        assert_eq!(Identity::Off.identify(Some("Bearer nonsense"), NOW).unwrap(), None);
        assert!(matches!(Identity::from_config(None, None).unwrap(), Identity::Off));
        let yml = IdentityYml { provider: "subtexture".into(), keys: None };
        match Identity::from_config(Some(&yml), Some(Path::new("/home/x"))).unwrap() {
            Identity::Subtexture { keys, .. } => assert_eq!(keys, Path::new("/home/x/.config/subtexture/identity/jwks.json")),
            other => panic!("{other:?}"),
        }
        let yml = IdentityYml { provider: "okta".into(), keys: None };
        let err = Identity::from_config(Some(&yml), None).unwrap_err().to_string();
        assert!(err.contains("\"okta\"") && err.contains("subtexture") && err.contains("identity.rs"), "{err}");
    }
}
