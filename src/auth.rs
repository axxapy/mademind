//! Request authentication: Ed25519 signatures over a per-request message,
//! enforced per source IP.
//!
//! A request from a source whose rule says `required = true` must carry,
//! signed with the client's Ed25519 private key:
//!
//!   message = "mademind-auth-v1\n{client}\n{ts}\n{METHOD} {path?query}\n{sha256-hex(body)}"
//!
//!   X-Mademind-Client:    client id (must match an allowed key)
//!   X-Mademind-Timestamp: unix seconds (accepted within ±tolerance_secs)
//!   X-Mademind-Signature: base64(Ed25519(message))
//!
//! Allowed clients come from [auth] clients: { id, public_key }, where
//! public_key is an OpenSSH ssh-ed25519 public key line body.
//! Each has the list of collections it sees; so has a rule with
//! `required = false`, for unsigned requests (src/access.rs). A signature that
//! is there must hold, wherever it comes from.
//! Replay protection: a signature that already passed within the timestamp
//! window is rejected (in-memory seen-cache). A captured request can't be
//! replayed or altered (method/path/body are bound into the signature).

use std::collections::HashMap;
use std::net::IpAddr;
use std::str::FromStr;
use std::sync::{Arc, Mutex};

use axum::http::HeaderMap;
use ed25519_dalek::VerifyingKey;
use sha2::Digest;

use crate::access::Access;
use crate::config::{AuthConfig, AuthRule, ClientKey, EngineKind};
use crate::scope::Collections;

pub const AUTH_VERSION: &str = "mademind-auth-v1";
pub const HDR_CLIENT: &str = "x-mademind-client";
pub const HDR_TIMESTAMP: &str = "x-mademind-timestamp";
pub const HDR_SIGNATURE: &str = "x-mademind-signature";

#[derive(Debug, PartialEq, Eq)]
pub enum AuthError {
    UnknownClient,
    BadTimestamp,
    Expired,
    BadSignature,
    Replay,
}

type SeenCache = HashMap<String, i64>; // signature -> last second its timestamp is accepted

#[derive(Debug)]
struct Client {
    key: VerifyingKey,
    access: Access,
}

#[derive(Debug)]
struct Rule {
    ips: Vec<String>,
    clients: Vec<String>,
    /// What unsigned requests see; None = there must be a signature.
    unsigned: Option<Access>,
}

#[derive(Debug)]
pub struct AuthState {
    clients: HashMap<String, Client>,
    tolerance: i64,
    seen: Mutex<SeenCache>,
    rules: Vec<Rule>,
}

impl AuthState {
    /// First rule (top to bottom) whose `ips` contains `src`. Always yields a
    /// rule when the config has an `any` catch-all; None otherwise.
    fn rule_for(&self, src: &str) -> Option<&Rule> {
        self.rules
            .iter()
            .find(|r| r.ips.iter().any(|ip| ip_in_cidr(src, ip)))
    }

    /// Everything about a signature that can be judged without the body.
    fn claim(&self, id: &str, ts: &str, sig: &str, now: i64) -> Result<Claim<'_>, AuthError> {
        let client = self.clients.get(id).ok_or(AuthError::UnknownClient)?;
        if !ts.bytes().all(|b| b.is_ascii_digit()) || ts.len() > 20 {
            return Err(AuthError::BadTimestamp);
        }
        let ts: i64 = ts.parse().map_err(|_| AuthError::BadTimestamp)?;
        let dt = now - ts;
        if dt < -self.tolerance || dt > self.tolerance {
            return Err(AuthError::Expired);
        }
        let sig = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, sig)
            .map_err(|_| AuthError::BadSignature)?;
        let sig =
            ed25519_dalek::Signature::from_slice(&sig).map_err(|_| AuthError::BadSignature)?;
        Ok(Claim {
            auth: self,
            client,
            id: id.to_string(),
            ts,
            sig,
        })
    }
}

/// A plausible signature, still to be checked against the whole request.
#[derive(Debug)]
pub struct Claim<'a> {
    auth: &'a AuthState,
    client: &'a Client,
    id: String,
    ts: i64,
    sig: ed25519_dalek::Signature,
}

impl Claim<'_> {
    fn check(&self, method: &str, url: &str, body: &[u8], now: i64) -> Result<(), AuthError> {
        let message = signing_message(&self.id, self.ts, method, url, body);
        self.client
            .key
            .verify_strict(message.as_bytes(), &self.sig)
            .map_err(|_| AuthError::BadSignature)?;
        // Signature valid: record it so the exact same signature is rejected
        // while it is still inside the accepted timestamp window.
        let mut seen = self.auth.seen.lock().unwrap();
        if seen.len() > 4096 {
            seen.retain(|_, last_valid| *last_valid >= now);
        }
        let last_valid = self.ts + self.auth.tolerance;
        if seen.insert(self.sig.to_string(), last_valid).is_some() {
            return Err(AuthError::Replay);
        }
        Ok(())
    }

    /// Check the signature over the complete request; what the client may see
    /// if it holds. `url` is the request target as sent (path + query).
    pub fn verify(
        &self,
        method: &str,
        url: &str,
        body: &[u8],
        now: i64,
    ) -> Result<Access, Rejection> {
        self.check(method, url, body, now).map_err(rejection)?;
        Ok(self.client.access.clone())
    }
}

/// HTTP status and message for a refused request.
pub type Rejection = (u16, &'static str);

fn rejection(e: AuthError) -> Rejection {
    match e {
        AuthError::UnknownClient => (401, "unknown client"),
        AuthError::BadTimestamp | AuthError::Expired => (401, "bad or expired timestamp"),
        AuthError::BadSignature => (401, "bad signature"),
        AuthError::Replay => (401, "replayed signature"),
    }
}

fn header_value(headers: &HeaderMap, name: &str) -> Option<String> {
    headers
        .get(name)
        .and_then(|v| v.to_str().ok())
        .map(str::to_string)
}

/// What the headers of a request say about its sender.
#[derive(Debug)]
pub enum Sender<'a> {
    /// Must still verify against the request.
    Signed(Claim<'a>),
    /// Unsigned, from a source that needn't sign; what it may see.
    Unsigned(Access),
}

/// First half of authentication, from the source address and headers alone (so
/// a hopeless request is refused before its body is read). Resolution: no
/// matching rule -> 403; matching rule with `required = false` -> unsigned, or
/// a claim by any known client if there is any signature header; else a claim
/// by one of the rule's `clients`.
pub fn precheck<'a>(
    auth: &'a AuthState,
    src: &str,
    headers: &HeaderMap,
    now: i64,
) -> Result<Sender<'a>, Rejection> {
    let Some(rule) = auth.rule_for(src) else {
        return Err((403, "no auth rule for source"));
    };
    if let Some(access) = &rule.unsigned {
        let signs = |name: &&str| headers.contains_key(*name);
        if ![HDR_CLIENT, HDR_TIMESTAMP, HDR_SIGNATURE].iter().any(signs) {
            return Ok(Sender::Unsigned(access.clone()));
        }
    }
    let client = header_value(headers, HDR_CLIENT).ok_or((401, "missing X-Mademind-Client"))?;
    if rule.unsigned.is_none() && !rule.clients.contains(&client) {
        return Err((401, "client not allowed for this source"));
    }
    let ts = header_value(headers, HDR_TIMESTAMP).ok_or((401, "missing X-Mademind-Timestamp"))?;
    let sig = header_value(headers, HDR_SIGNATURE).ok_or((401, "missing X-Mademind-Signature"))?;
    auth.claim(&client, &ts, &sig, now)
        .map(Sender::Signed)
        .map_err(rejection)
}

/// The exact bytes a client signs (and the server verifies) for one request.
/// `url` is the request target as sent: path plus `?query`.
pub fn signing_message(client: &str, ts: i64, method: &str, url: &str, body: &[u8]) -> String {
    let digest = sha256_hex(body);
    format!("{AUTH_VERSION}\n{client}\n{ts}\n{method} {url}\n{digest}")
}

/// `ssh-ed25519 <base64 blob>`: the public-key form `[auth] clients` takes.
pub fn public_key_line(raw: &[u8; 32]) -> String {
    let mut blob = Vec::with_capacity(4 + 11 + 4 + 32);
    blob.extend_from_slice(&11u32.to_be_bytes());
    blob.extend_from_slice(b"ssh-ed25519");
    blob.extend_from_slice(&32u32.to_be_bytes());
    blob.extend_from_slice(raw);
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, blob);
    format!("ssh-ed25519 {b64}")
}

/// Parse a single OpenSSH public-key line body (`ssh-ed25519 <base64>`) into
/// a raw 32-byte verifying key. Returns the raw key or a reason to skip it.
fn parse_public_key(body: &str) -> Result<[u8; 32], String> {
    let mut parts = body.split_whitespace();
    let kind = parts.next().unwrap_or("");
    let b64 = parts.next().unwrap_or("");
    if kind != "ssh-ed25519" {
        return Err("not an ssh-ed25519 key".into());
    }
    let payload = base64::Engine::decode(&base64::engine::general_purpose::STANDARD, b64)
        .map_err(|_| "bad base64".to_string())?;
    // OpenSSH blob: len(11) "ssh-ed25519" len(32) <32-byte raw key>
    if payload.len() != 4 + 11 + 4 + 32 || &payload[4..15] != b"ssh-ed25519" {
        return Err("bad key blob".into());
    }
    Ok(payload[19..51].try_into().unwrap())
}

/// "a.b.c.d/N", "2001:db8::/48" or a bare address (= a network of its own);
/// None if malformed.
fn parse_cidr(cidr: &str) -> Option<(IpAddr, u32)> {
    let (net, bits) = match cidr.split_once('/') {
        Some((net, bits)) => (net, Some(bits.parse::<u32>().ok()?)),
        None => (cidr, None),
    };
    let net = IpAddr::from_str(net).ok()?;
    let max = if net.is_ipv4() { 32 } else { 128 };
    let bits = bits.unwrap_or(max);
    (bits <= max).then_some((net, bits))
}

/// Does `src` (IPv4 or IPv6, no port) fall inside `cidr` (see parse_cidr)?
/// "any" matches everything. Malformed input -> false.
fn ip_in_cidr(src: &str, cidr: &str) -> bool {
    if cidr.eq_ignore_ascii_case("any") {
        return true;
    }
    let (Ok(src_ip), Some((net_ip, bits))) = (IpAddr::from_str(src), parse_cidr(cidr)) else {
        return false;
    };
    let (src_b, net_b): (Vec<u8>, Vec<u8>) = match (src_ip, net_ip) {
        (IpAddr::V4(a), IpAddr::V4(b)) => (a.octets().to_vec(), b.octets().to_vec()),
        (IpAddr::V6(a), IpAddr::V6(b)) => (a.octets().to_vec(), b.octets().to_vec()),
        _ => return false, // v4 vs v6 mismatch
    };
    let full = (bits / 8) as usize;
    if src_b[..full] != net_b[..full] {
        return false;
    }
    let rem = bits % 8;
    if rem == 0 {
        return true;
    }
    let mask = 0xffu8 << (8 - rem);
    src_b[full] & mask == net_b[full] & mask
}

fn sha256_hex(data: &[u8]) -> String {
    sha2::Sha256::digest(data)
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// A rule that can't mean what was written would lock clients out, or let the
/// next rule decide.
fn check_rule(r: &AuthRule, clients: &HashMap<String, Client>) -> Result<(), String> {
    if let Some(id) = r.clients.iter().find(|id| !clients.contains_key(*id)) {
        return Err(format!("rule references undefined client {id:?}"));
    }
    let valid = |ip: &String| ip.eq_ignore_ascii_case("any") || parse_cidr(ip).is_some();
    if let Some(ip) = r.ips.iter().find(|ip| !valid(ip)) {
        return Err(format!(
            "rule has an invalid network {ip:?} (want e.g. \"192.168.1.0/24\", \"::1\" or \"any\")"
        ));
    }
    Ok(())
}

/// The `collections` of `entry` (a client or a rule), which it must have.
fn check_access(
    entry: &str,
    list: &Option<Vec<String>>,
    collections: &Collections,
    kind: EngineKind,
) -> Result<Access, String> {
    let Some(list) = list else {
        return Err(format!(
            "{entry} doesn't say which collections it sees; add collections = [\"*\"] for all of them, or a list of names, e.g. collections = [{:?}]",
            collections.keys().next().map_or("notes", String::as_str)
        ));
    };
    let access = Access::parse(list, collections).map_err(|e| format!("{entry}: {e}"))?;
    if kind == EngineKind::External && access != Access::All {
        return Err(format!(
            "{entry} is limited to some collections, which the external engine can't enforce; use collections = [\"*\"] or the builtin engine"
        ));
    }
    Ok(access)
}

/// The clients and rules of `cfg`, or why the server can't run with them.
pub fn check_config(
    cfg: &AuthConfig,
    collections: &Collections,
    kind: EngineKind,
) -> Result<AuthState, String> {
    let mut clients = HashMap::new();
    for ClientKey {
        id,
        public_key,
        collections: list,
    } in &cfg.clients
    {
        let access = check_access(&format!("client {id:?}"), list, collections, kind)?;
        let key = parse_public_key(public_key)
            .and_then(|raw| VerifyingKey::from_bytes(&raw).map_err(|e| format!("bad key: {e}")));
        match key {
            Ok(key) => {
                if clients.insert(id.clone(), Client { key, access }).is_some() {
                    return Err(format!("client {id:?} is defined twice"));
                }
            }
            Err(e) => eprintln!("mademind: auth: skipping client {id}: {e}"),
        }
    }
    let mut rules = vec![];
    for r in &cfg.rules {
        check_rule(r, &clients)?;
        let entry = format!("rule for ips = {:?}", r.ips);
        let unsigned = if !r.required {
            Some(check_access(&entry, &r.collections, collections, kind)?)
        } else if r.collections.is_some() {
            return Err(format!(
                "{entry} has collections and required = true; they are for unsigned requests (required = false), signed ones see what their client's collections say"
            ));
        } else {
            None
        };
        rules.push(Rule {
            ips: r.ips.clone(),
            clients: r.clients.clone(),
            unsigned,
        });
    }
    Ok(AuthState {
        clients,
        tolerance: cfg.tolerance_secs,
        seen: Mutex::new(HashMap::new()),
        rules,
    })
}

/// Build auth state from config. No rules -> None (disabled). A config that
/// check_config refuses is a loud exit (never run with the wrong allowlist).
pub fn load_auth_state(
    cfg: &AuthConfig,
    collections: &Collections,
    kind: EngineKind,
) -> Option<Arc<AuthState>> {
    if cfg.rules.is_empty() {
        eprintln!("mademind: auth disabled (no [auth] rules)");
        return None;
    }
    let state = check_config(cfg, collections, kind).unwrap_or_else(|e| {
        eprintln!("mademind: auth: {e} — refusing to start");
        std::process::exit(3);
    });
    eprintln!(
        "mademind: auth on — {} client(s): {}, {} rule(s)",
        state.clients.len(),
        state
            .clients
            .keys()
            .map(|s| s.as_str())
            .collect::<Vec<_>>()
            .join(", "),
        state.rules.len()
    );
    Some(Arc::new(state))
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use ed25519_dalek::{Signer, SigningKey};

    pub fn test_keypair(client_id: &str) -> (SigningKey, VerifyingKey, String) {
        let sk = SigningKey::from_bytes(&[7u8; 32]);
        let vk = sk.verifying_key();
        // authorized_keys line: ssh-ed25519 <base64(len(11)+algo+len(32)+raw)> <comment>
        let mut blob = Vec::new();
        blob.extend_from_slice(&11u32.to_be_bytes());
        blob.extend_from_slice(b"ssh-ed25519");
        blob.extend_from_slice(&32u32.to_be_bytes());
        blob.extend_from_slice(vk.as_bytes());
        let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, &blob);
        (sk, vk, format!("ssh-ed25519 {b64} {client_id}"))
    }

    impl AuthState {
        /// Turn every rule into `required = false`.
        pub fn open_to_all(&mut self) {
            for r in &mut self.rules {
                r.unsigned = Some(Access::All);
            }
        }

        #[allow(clippy::too_many_arguments)]
        fn verify(
            &self,
            client: &str,
            ts: &str,
            sig: &str,
            method: &str,
            url: &str,
            body: &[u8],
            now: i64,
        ) -> Result<(), AuthError> {
            self.claim(client, ts, sig, now)?
                .check(method, url, body, now)
        }
    }

    /// Both halves of authentication for one request.
    pub fn check(
        auth: &AuthState,
        src: &str,
        method: &str,
        url: &str,
        headers: &HeaderMap,
        body: &[u8],
        now: i64,
    ) -> Result<Access, Rejection> {
        match precheck(auth, src, headers, now)? {
            Sender::Signed(claim) => claim.verify(method, url, body, now),
            Sender::Unsigned(access) => Ok(access),
        }
    }

    pub fn signed_headers(
        sk: &SigningKey,
        client: &str,
        ts: i64,
        method: &str,
        url: &str,
        body: &[u8],
    ) -> (String, String, String) {
        let message = format!(
            "{AUTH_VERSION}\n{client}\n{ts}\n{method} {url}\n{}",
            sha256_hex(body)
        );
        let sig = sk.sign(message.as_bytes());
        let b64 =
            base64::Engine::encode(&base64::engine::general_purpose::STANDARD, sig.to_bytes());
        (client.to_string(), ts.to_string(), b64)
    }

    fn known(id: &str, key: VerifyingKey) -> HashMap<String, Client> {
        let access = Access::All;
        HashMap::from([(id.to_string(), Client { key, access })])
    }

    pub fn auth_state_for(vk: VerifyingKey, client: &str, tolerance: i64) -> AuthState {
        AuthState {
            clients: known(client, vk),
            tolerance,
            seen: Mutex::new(HashMap::new()),
            rules: vec![Rule {
                ips: vec!["any".into()],
                clients: vec![client.to_string()],
                unsigned: None,
            }],
        }
    }

    #[test]
    fn ip_in_cidr_matches_v4_and_v6() {
        assert!(ip_in_cidr("127.0.0.1", "127.0.0.1/32"));
        assert!(!ip_in_cidr("127.0.0.2", "127.0.0.1/32"));
        assert!(ip_in_cidr("192.168.1.100", "192.168.1.0/24"));
        assert!(!ip_in_cidr("192.168.2.1", "192.168.1.0/24"));
        assert!(ip_in_cidr("10.0.0.1", "10.0.0.0/8"));
        assert!(!ip_in_cidr("11.0.0.1", "10.0.0.0/8"));
        assert!(ip_in_cidr("10.0.0.130", "10.0.0.128/25"));
        assert!(!ip_in_cidr("10.0.0.127", "10.0.0.128/25"));
        assert!(ip_in_cidr("8.8.8.8", "0.0.0.0/0"));
        // bare address = exact match
        assert!(ip_in_cidr("10.1.2.3", "10.1.2.3"));
        assert!(!ip_in_cidr("10.1.2.4", "10.1.2.3"));
        // v6
        assert!(ip_in_cidr("::1", "::1/128"));
        assert!(ip_in_cidr("2001:db8::42", "2001:db8::/32"));
        assert!(!ip_in_cidr("2001:db9::1", "2001:db8::/32"));
        // mismatched families never match
        assert!(!ip_in_cidr("::1", "127.0.0.1/32"));
        assert!(!ip_in_cidr("127.0.0.1", "::1/128"));
        // any + malformed
        assert!(ip_in_cidr("1.2.3.4", "any"));
        assert!(!ip_in_cidr("not-an-ip", "10.0.0.0/8"));
        assert!(!ip_in_cidr("10.0.0.1", "10.0.0.0/33"));
    }

    #[test]
    fn rules_that_cannot_match_are_refused() {
        let (_sk, vk, _line) = test_keypair("laptop");
        let clients = known("laptop", vk);
        let check = |ip: &str, client: &str| {
            let rule = AuthRule {
                ips: vec!["127.0.0.1".into(), ip.into()],
                clients: vec![client.into()],
                ..AuthRule::default()
            };
            check_rule(&rule, &clients)
        };
        for ok in ["any", "::1", "10.0.0.0/8", "2001:db8::/48", "0.0.0.0/0"] {
            assert_eq!(check(ok, "laptop"), Ok(()));
        }
        for bad in [
            "10.0.0.0/33",
            "10.0.0/8",
            "10.0.0.0/",
            "localhost",
            "",
            "::/129",
        ] {
            assert!(
                check(bad, "laptop").unwrap_err().contains("network"),
                "{bad}"
            );
        }
        assert!(check("any", "nobody").unwrap_err().contains("nobody"));
    }

    #[test]
    fn rule_for_picks_first_matching_cidr() {
        let (_sk, vk, _line) = test_keypair("laptop");
        let a = AuthState {
            clients: known("laptop", vk),
            tolerance: 300,
            seen: Mutex::new(HashMap::new()),
            rules: vec![
                Rule {
                    ips: vec!["127.0.0.1/32".into(), "::1/128".into()],
                    clients: vec![],
                    unsigned: Some(Access::All),
                },
                Rule {
                    ips: vec!["192.168.1.0/24".into()],
                    clients: vec!["laptop".into()],
                    unsigned: None,
                },
                Rule {
                    ips: vec!["any".into()],
                    clients: vec!["laptop".into()],
                    unsigned: None,
                },
            ],
        };
        let open = |src| a.rule_for(src).unwrap().unsigned.is_some();
        assert!(open("127.0.0.1"));
        assert!(!open("192.168.1.55"));
        assert!(!open("8.8.8.8")); // falls to any
    }

    #[test]
    fn collections_are_checked() {
        let (_sk, _vk, key) = test_keypair("laptop");
        let known: Collections = ["family", "work"]
            .map(|n| (n.to_string(), crate::scope::tests::markdown("/x".as_ref())))
            .into();
        let list = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect());
        let check = |client: Option<Vec<String>>, rule: Option<Vec<String>>, required, kind| {
            let cfg = AuthConfig {
                clients: vec![ClientKey {
                    id: "laptop".into(),
                    public_key: key.clone(),
                    collections: client,
                }],
                rules: vec![AuthRule {
                    ips: vec!["10.0.0.0/8".into()],
                    required,
                    collections: rule,
                    clients: vec![],
                }],
                ..AuthConfig::default()
            };
            check_config(&cfg, &known, kind).map(|a| {
                let client = a.clients["laptop"].access.clone();
                (client, a.rules[0].unsigned.clone())
            })
        };
        let (builtin, external) = (EngineKind::Builtin, EngineKind::External);
        let only = |names: &[&str]| Access::Only(names.iter().map(|n| n.to_string()).collect());
        assert_eq!(
            check(list(&["*"]), list(&["work", "family"]), false, builtin),
            Ok((Access::All, Some(only(&["family", "work"]))))
        );
        assert_eq!(check(list(&[]), None, true, builtin), Ok((only(&[]), None)));
        assert!(check(list(&["*"]), list(&["*"]), false, external).is_ok());

        let (all, rule) = (list(&["*"]), "rule for ips = [\"10.0.0.0/8\"]");
        for (client, unsigned, required, kind, want) in [
            // each names the entry, and what to write instead
            (
                None,
                None,
                true,
                builtin,
                ["client \"laptop\"", "add collections = [\"*\"]"],
            ),
            (
                all.clone(),
                None,
                false,
                builtin,
                [rule, "add collections = [\"*\"]"],
            ),
            (
                all.clone(),
                all.clone(),
                true,
                builtin,
                [rule, "required = true"],
            ),
            (
                list(&["*", "work"]),
                None,
                true,
                builtin,
                ["client \"laptop\"", "only entry"],
            ),
            (
                all.clone(),
                list(&["work", "*"]),
                false,
                builtin,
                [rule, "only entry"],
            ),
            (
                list(&["wor*"]),
                None,
                true,
                builtin,
                ["client \"laptop\"", "\"wor*\""],
            ),
            (
                all.clone(),
                list(&["Work"]),
                false,
                builtin,
                [rule, "family, work"],
            ),
            (
                list(&["work"]),
                None,
                true,
                external,
                ["client \"laptop\"", "external engine"],
            ),
            (
                list(&[]),
                None,
                true,
                external,
                ["client \"laptop\"", "external engine"],
            ),
            (
                all.clone(),
                list(&["work"]),
                false,
                external,
                [rule, "external engine"],
            ),
        ] {
            let e = check(client, unsigned, required, kind).unwrap_err();
            assert!(want.iter().all(|w| e.contains(w)), "{want:?}: {e}");
        }

        let twice = ClientKey {
            id: "laptop".into(),
            public_key: key.clone(),
            collections: all,
        };
        let cfg = AuthConfig {
            clients: vec![twice.clone(), twice],
            ..AuthConfig::default()
        };
        let e = check_config(&cfg, &known, builtin).unwrap_err();
        assert!(e.contains("twice"), "{e}");
    }

    #[test]
    fn public_key_line_parses_back() {
        let (_, vk, _) = test_keypair("x");
        let line = public_key_line(vk.as_bytes());
        assert_eq!(parse_public_key(&line).unwrap(), *vk.as_bytes());
    }

    #[test]
    fn parse_public_key_roundtrips_ed25519() {
        let (_sk, _vk, line) = test_keypair("laptop");
        let body = line
            .split_whitespace()
            .take(2)
            .collect::<Vec<_>>()
            .join(" ");
        assert_eq!(parse_public_key(&body).expect("should parse").len(), 32);
        assert!(parse_public_key("ssh-rsa AAAA...").is_err());
        assert!(parse_public_key("ssh-ed25519 !!!not-base64!!!").is_err());
    }

    #[test]
    fn verify_accepts_valid_signature() {
        let (sk, vk, _) = test_keypair("laptop");
        let a = auth_state_for(vk, "laptop", 300);
        let (c, t, s) = signed_headers(&sk, "laptop", 1_000_000, "POST", "/query", b"{}");
        assert!(a
            .verify(&c, &t, &s, "POST", "/query", b"{}", 1_000_100)
            .is_ok());
    }

    #[test]
    fn verify_rejects_replay_of_same_signature() {
        let (sk, vk, _) = test_keypair("laptop");
        let a = auth_state_for(vk, "laptop", 300);
        let (c, t, s) = signed_headers(&sk, "laptop", 1_000_000, "POST", "/query", b"{}");
        assert!(a
            .verify(&c, &t, &s, "POST", "/query", b"{}", 1_000_100)
            .is_ok());
        assert_eq!(
            a.verify(&c, &t, &s, "POST", "/query", b"{}", 1_000_100),
            Err(AuthError::Replay)
        );
    }

    /// A full cache drops only signatures whose timestamp is refused anyway.
    #[test]
    fn pruning_keeps_signatures_that_are_still_accepted() {
        let (sk, vk, _) = test_keypair("laptop");
        let a = auth_state_for(vk, "laptop", 300);
        let (c, t, s) = signed_headers(&sk, "laptop", 1_000_000, "POST", "/query", b"{}");
        let last = 1_000_300;
        assert_eq!(a.verify(&c, &t, &s, "POST", "/query", b"{}", last), Ok(()));
        for i in 0..5000 {
            a.seen.lock().unwrap().insert(format!("old-{i}"), last - 1);
        }
        let (c2, t2, s2) = signed_headers(&sk, "laptop", last, "POST", "/query", b"{}");
        assert_eq!(
            a.verify(&c2, &t2, &s2, "POST", "/query", b"{}", last),
            Ok(())
        );
        assert_eq!(a.seen.lock().unwrap().len(), 2, "pruned");
        assert_eq!(
            a.verify(&c, &t, &s, "POST", "/query", b"{}", last),
            Err(AuthError::Replay)
        );
    }

    #[test]
    fn verify_rejects_tampered_body() {
        let (sk, vk, _) = test_keypair("laptop");
        let a = auth_state_for(vk, "laptop", 300);
        let (c, t, s) = signed_headers(&sk, "laptop", 1_000_000, "POST", "/query", b"{}");
        assert_eq!(
            a.verify(&c, &t, &s, "POST", "/query", b"CHANGED", 1_000_100),
            Err(AuthError::BadSignature)
        );
    }

    #[test]
    fn verify_rejects_unknown_client_and_expired() {
        let (sk, vk, _) = test_keypair("laptop");
        let a = auth_state_for(vk, "laptop", 300);
        let (c, t, s) = signed_headers(&sk, "laptop", 1_000_000, "GET", "/file", b"");
        assert_eq!(
            a.verify("other", &t, &s, "GET", "/file", b"", 1_000_100),
            Err(AuthError::UnknownClient)
        );
        let (c2, t2, s2) = signed_headers(&sk, "laptop", 100_000, "GET", "/file", b"");
        assert_eq!(
            a.verify(&c2, &t2, &s2, "GET", "/file", b"", 1_000_000),
            Err(AuthError::Expired)
        );
        assert_eq!(
            a.verify(&c, "not-a-number", &s, "GET", "/file", b"", 1_000_100),
            Err(AuthError::BadTimestamp)
        );
    }
}
