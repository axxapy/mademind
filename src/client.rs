//! Client side of the CLI: which server to talk to, request signing, and the
//! two ways in (REST `/query`, `/file`; MCP tools over Streamable HTTP).
//!
//! Settings: `$MADEMIND_CLIENT_CONFIG`, else `~/.config/mademind/client.json`
//! (the same file the TypeScript clients read):
//!
//! ```json
//! { "url": "http://warp.home:8888", "client_id": "laptop",
//!   "key_file": "~/.config/mademind/laptop.key",
//!   "local_roots": { "notes": "~/notes" } }
//! ```
//!
//! Env overrides: MADEMIND_URL, MADEMIND_CLIENT_ID, MADEMIND_SIGN_KEY (hex),
//! MADEMIND_SIGN_KEY_FILE, MADEMIND_LOCAL_ROOTS ("notes=~/notes,work=/srv").
//! Requests are signed only when a key exists; sources the server leaves open
//! (its own machine, by default) need none.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context};
use ed25519_dalek::{Signer, SigningKey};
use serde::Deserialize;
use serde_json::{json, Value};

use crate::auth::{signing_message, HDR_CLIENT, HDR_SIGNATURE, HDR_TIMESTAMP};
use crate::files::FILE_HEADER;

/// The server's 401 text for a signature it has already accepted.
const REPLAYED: &str = "replayed signature";
const HDR_SESSION: &str = "mcp-session-id";
const ACCEPT: (&str, &str) = ("accept", "application/json, text/event-stream");
const DEFAULT_URL: &str = "http://127.0.0.1:8888";

#[derive(Debug, Default, Deserialize)]
#[serde(default)]
struct ClientFile {
    url: Option<String>,
    client_id: Option<String>,
    key_file: Option<String>,
    local_roots: BTreeMap<String, String>,
}

pub struct ClientConfig {
    pub url: String,
    pub client_id: String,
    pub key_file: PathBuf,
    local_roots: BTreeMap<String, PathBuf>,
}

fn home() -> PathBuf {
    std::env::home_dir().unwrap_or_else(|| PathBuf::from("."))
}

fn expand(p: &str) -> PathBuf {
    match p.strip_prefix("~/") {
        Some(rest) => home().join(rest),
        None if p == "~" => home(),
        None => PathBuf::from(p),
    }
}

fn env(key: &str) -> Option<String> {
    std::env::var(key).ok().filter(|v| !v.is_empty())
}

fn short_hostname() -> String {
    let h = std::process::Command::new("hostname")
        .output()
        .ok()
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default();
    let h = h.split('.').next().unwrap_or("").to_string();
    if h.is_empty() {
        "client".into()
    } else {
        h
    }
}

impl ClientConfig {
    pub fn path() -> PathBuf {
        env("MADEMIND_CLIENT_CONFIG")
            .map(PathBuf::from)
            .unwrap_or_else(|| home().join(".config/mademind/client.json"))
    }

    pub fn load() -> anyhow::Result<ClientConfig> {
        let path = Self::path();
        let file: ClientFile = match std::fs::read_to_string(&path) {
            Ok(text) => {
                serde_json::from_str(&text).with_context(|| format!("{}", path.display()))?
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => ClientFile::default(),
            Err(e) => return Err(e).with_context(|| format!("{}", path.display())),
        };
        let url = env("MADEMIND_URL")
            .or(file.url)
            .unwrap_or_else(|| DEFAULT_URL.into())
            .trim_end_matches('/')
            .to_string();
        let client_id = env("MADEMIND_CLIENT_ID")
            .or(file.client_id)
            .unwrap_or_else(short_hostname);
        let key_file = env("MADEMIND_SIGN_KEY_FILE")
            .or(file.key_file)
            .map(|f| expand(&f))
            .unwrap_or_else(|| default_key_file(&client_id));
        let mut local_roots: BTreeMap<String, PathBuf> = file
            .local_roots
            .iter()
            .map(|(k, v)| (k.clone(), expand(v)))
            .collect();
        for pair in env("MADEMIND_LOCAL_ROOTS").unwrap_or_default().split(',') {
            if let Some((k, v)) = pair.split_once('=') {
                local_roots.insert(k.trim().into(), expand(v.trim()));
            }
        }
        Ok(ClientConfig {
            url,
            client_id,
            key_file,
            local_roots,
        })
    }

    /// The signing key, or None for unsigned requests.
    fn signing_key(&self) -> anyhow::Result<Option<SigningKey>> {
        let hex = match env("MADEMIND_SIGN_KEY") {
            Some(h) => h,
            None => match std::fs::read_to_string(&self.key_file) {
                Ok(h) => h,
                Err(e) => {
                    if e.kind() != std::io::ErrorKind::NotFound {
                        eprintln!(
                            "mademind: cannot read the signing key {}: {e}; sending unsigned requests",
                            self.key_file.display()
                        );
                    }
                    return Ok(None);
                }
            },
        };
        let hex: String = hex.split_whitespace().collect::<String>().to_lowercase();
        let bytes = decode_hex(&hex)
            .filter(|b| b.len() == 64)
            .ok_or_else(|| anyhow!("signing key: expected 64 bytes of hex"))?;
        let seed: [u8; 32] = bytes[..32].try_into().unwrap();
        Ok(Some(SigningKey::from_bytes(&seed)))
    }

    /// Local path of `<collection>/<rel>` on this machine, if the file is
    /// there. Hit paths can be normalised by the engine (`a_b.md` shows as
    /// `a-b.md`); those are matched back to the real name.
    pub fn local_path(&self, collection_path: &str) -> Option<PathBuf> {
        let (coll, rel) = collection_path
            .split_once('/')
            .unwrap_or((collection_path, ""));
        let root = self.local_roots.get(coll)?;
        if rel.is_empty() {
            return root.exists().then(|| root.clone());
        }
        let p = root.join(rel);
        if p.exists() {
            return Some(p);
        }
        #[cfg(feature = "builtin-engine")]
        return crate::files::find_by_handle(root, rel, &|_| true);
        #[cfg(not(feature = "builtin-engine"))]
        None
    }
}

pub fn default_key_file(id: &str) -> PathBuf {
    home().join(format!(".config/mademind/{id}.key"))
}

fn decode_hex(s: &str) -> Option<Vec<u8>> {
    if !s.len().is_multiple_of(2) {
        return None;
    }
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(s.get(i..i + 2)?, 16).ok())
        .collect()
}

fn encode_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// Write a new key (seed + public key, hex) to `path`, owner-only. Returns
/// the 32-byte public key.
pub fn generate_key(path: &Path) -> anyhow::Result<[u8; 32]> {
    if path.exists() {
        bail!(
            "{} exists; remove it first to replace the key",
            path.display()
        );
    }
    let mut seed = [0u8; 32];
    getrandom::fill(&mut seed).map_err(|e| anyhow!("random: {e}"))?;
    let key = SigningKey::from_bytes(&seed);
    let public = key.verifying_key().to_bytes();
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let text = format!("{}{}\n", encode_hex(&seed), encode_hex(&public));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    std::io::Write::write_all(&mut opts.open(path)?, text.as_bytes())?;
    Ok(public)
}

/// Make a request differ from an identical one sent in the same second:
/// Ed25519 is deterministic, so the server would refuse the second signature
/// as a replay. Changes only what every server version ignores (keep in sync
/// with clients/lib/auth.ts):
///   * a JSON body gets random trailing whitespace (a query parameter would
///     break qmd before 2.8, which compares the whole URL to its routes);
///   * `/file?path=` takes the rest of the query as the path, so there the
///     path's characters are percent-encoded, or not, at random.
fn make_unique(method: &str, url: &mut reqwest::Url, body: &mut String) -> anyhow::Result<()> {
    let random = |buf: &mut [u8]| getrandom::fill(buf).map_err(|e| anyhow!("random: {e}"));
    if !matches!(method, "GET" | "HEAD") {
        if body.is_empty() || body.starts_with(['{', '[']) {
            let mut r = [0u8; 32];
            random(&mut r)?;
            body.extend(r.iter().map(|b| [' ', '\t', '\n', '\r'][*b as usize % 4]));
        }
    } else if url.path() == "/file" {
        if let Some(path) = url.query().and_then(|q| q.strip_prefix("path=")) {
            let mut r = vec![0u8; path.len()];
            random(&mut r)?;
            let varied = format!("path={}", vary_escapes(path, &r));
            url.set_query(Some(&varied));
        }
    }
    Ok(())
}

/// Another percent-encoding of the same text: an unreserved character may be
/// escaped, and hex digits may be in either case, as `random` (one byte per
/// byte of `s`) decides.
fn vary_escapes(s: &str, random: &[u8]) -> String {
    let b = s.as_bytes();
    let hex = |byte: u8, r: u8| {
        let digit = |n: u8, upper: bool| {
            let c = char::from_digit(n as u32, 16).unwrap_or('0');
            if upper {
                c.to_ascii_uppercase()
            } else {
                c
            }
        };
        [
            '%',
            digit(byte >> 4, r & 2 != 0),
            digit(byte & 15, r & 4 != 0),
        ]
    };
    let mut out = String::with_capacity(s.len() * 3);
    let mut i = 0;
    while i < b.len() {
        let (c, r) = (b[i], random[i]);
        let escaped = s
            .get(i + 1..i + 3)
            .filter(|h| c == b'%' && h.bytes().all(|d| d.is_ascii_hexdigit()))
            .and_then(|h| u8::from_str_radix(h, 16).ok());
        if let Some(byte) = escaped {
            out.extend(hex(byte, r));
            i += 3;
            continue;
        }
        let unreserved = c.is_ascii_alphanumeric() || b"-._~/".contains(&c);
        if unreserved && r & 1 != 0 {
            out.extend(hex(c, r));
        } else {
            out.push(c as char);
        }
        i += 1;
    }
    out
}

/// The three auth headers for one request.
fn sign(
    key: &SigningKey,
    client: &str,
    ts: i64,
    method: &str,
    wire: &str,
    body: &[u8],
) -> [(&'static str, String); 3] {
    let msg = signing_message(client, ts, method, wire, body);
    let sig = key.sign(msg.as_bytes());
    let b64 = base64::Engine::encode(&base64::engine::general_purpose::STANDARD, sig.to_bytes());
    [
        (HDR_CLIENT, client.to_string()),
        (HDR_TIMESTAMP, ts.to_string()),
        (HDR_SIGNATURE, b64),
    ]
}

/// A response: status, body, and the `/file` real-name header if present.
pub struct Reply {
    pub status: u16,
    pub body: String,
    pub file: Option<String>,
}

pub struct Client {
    pub cfg: ClientConfig,
    key: Option<SigningKey>,
    http: reqwest::Client,
    rt: tokio::runtime::Runtime,
    /// Set once the MCP handshake is done: the session id, if any.
    session: std::cell::OnceCell<Option<String>>,
}

impl Client {
    pub fn new(cfg: ClientConfig) -> anyhow::Result<Client> {
        let key = cfg.signing_key()?;
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        Ok(Client {
            cfg,
            key,
            http: crate::tls::client_builder().build()?,
            rt,
            session: Default::default(),
        })
    }

    /// One request to `target` (path + query) on the configured server.
    pub fn request(
        &self,
        method: &str,
        target: &str,
        body: &str,
        extra: &[(&str, &str)],
    ) -> anyhow::Result<(Reply, reqwest::header::HeaderMap)> {
        // An unlucky repeat can still collide (a plain GET has nothing to
        // vary). The server refused it unprocessed: sign it again, later.
        let mut tries = 0;
        loop {
            let (reply, headers) = self.send(method, target, body, extra)?;
            tries += 1;
            if tries > 3 || (reply.status, reply.body.trim()) != (401, REPLAYED) {
                return Ok((reply, headers));
            }
            std::thread::sleep(std::time::Duration::from_secs(1));
        }
    }

    fn send(
        &self,
        method: &str,
        target: &str,
        body: &str,
        extra: &[(&str, &str)],
    ) -> anyhow::Result<(Reply, reqwest::header::HeaderMap)> {
        let slash = if target.starts_with('/') { "" } else { "/" };
        let mut url = reqwest::Url::parse(&format!("{}{slash}{target}", self.cfg.url))?;
        let mut body = body.to_string();
        let method = method.to_uppercase();
        let mut auth = vec![];
        if let Some(key) = &self.key {
            make_unique(&method, &mut url, &mut body)?;
            // Signed over the target as it goes on the wire (reqwest keeps
            // an already-encoded path and query as they are).
            let wire = match url.query() {
                Some(q) => format!("{}?{q}", url.path()),
                None => url.path().to_string(),
            };
            let ts = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)?
                .as_secs() as i64;
            let id = &self.cfg.client_id;
            auth.extend(sign(key, id, ts, &method, &wire, body.as_bytes()));
        }
        let m = reqwest::Method::from_bytes(method.as_bytes())?;
        let mut req = self.http.request(m, url);
        for (k, v) in auth {
            req = req.header(k, v);
        }
        if !body.is_empty() {
            req = req.header("content-type", "application/json").body(body);
        }
        for (k, v) in extra {
            req = req.header(*k, *v);
        }
        let resp = self
            .rt
            .block_on(req.send())
            .with_context(|| format!("cannot reach {}", self.cfg.url))?;
        let status = resp.status().as_u16();
        let headers = resp.headers().clone();
        let file = headers
            .get(FILE_HEADER)
            .and_then(|v| v.to_str().ok())
            .map(percent_decode);
        let body = self.rt.block_on(resp.text())?;
        Ok((Reply { status, body, file }, headers))
    }

    /// REST `/query`: the hits array.
    pub fn query(&self, params: &Value) -> anyhow::Result<Vec<Value>> {
        let (r, _) = self.request("POST", "/query", &params.to_string(), &[])?;
        let v: Value = serde_json::from_str(&r.body).unwrap_or(Value::Null);
        if r.status != 200 {
            bail!("{}", error_text(r.status, &r.body, &v));
        }
        Ok(v["results"].as_array().cloned().unwrap_or_default())
    }

    /// Call one MCP tool; returns the tool result. The first call does the MCP
    /// handshake, later ones reuse it.
    pub fn call_tool(&self, name: &str, args: Value) -> anyhow::Result<Value> {
        if self.session.get().is_none() {
            let _ = self.session.set(self.initialize()?);
        }
        let call = json!({"jsonrpc": "2.0", "id": 1, "method": "tools/call",
            "params": {"name": name, "arguments": args}});
        let (r, _) = self.mcp("POST", &call.to_string())?;
        let msg = rpc_message(&r.body)
            .ok_or_else(|| anyhow!("{}", error_text(r.status, &r.body, &Value::Null)))?;
        if let Some(e) = msg.get("error") {
            bail!("{}", e["message"].as_str().unwrap_or("MCP error"));
        }
        Ok(msg["result"].clone())
    }

    /// MCP handshake; returns the session id if the server hands one out (qmd
    /// does, the builtin engine is stateless).
    fn initialize(&self) -> anyhow::Result<Option<String>> {
        let init = json!({"jsonrpc": "2.0", "id": 0, "method": "initialize", "params": {
            "protocolVersion": "2025-03-26", "capabilities": {},
            "clientInfo": {"name": "mademind-cli", "version": env!("CARGO_PKG_VERSION")}}});
        let (r, headers) = self.mcp("POST", &init.to_string())?;
        if r.status != 200 {
            bail!("{}", error_text(r.status, &r.body, &Value::Null));
        }
        let sid = headers
            .get(HDR_SESSION)
            .and_then(|v| v.to_str().ok())
            .map(str::to_string);
        let mut hdrs = vec![ACCEPT];
        hdrs.extend(sid.as_deref().map(|s| (HDR_SESSION, s)));
        let note = json!({"jsonrpc": "2.0", "method": "notifications/initialized"});
        self.request("POST", "/mcp", &note.to_string(), &hdrs)?;
        Ok(sid)
    }

    fn mcp(&self, method: &str, body: &str) -> anyhow::Result<(Reply, reqwest::header::HeaderMap)> {
        let mut hdrs = vec![ACCEPT];
        if let Some(Some(sid)) = self.session.get() {
            hdrs.push((HDR_SESSION, sid));
        }
        self.request(method, "/mcp", body, &hdrs)
    }
}

/// Close the MCP session, if there is one.
impl Drop for Client {
    fn drop(&mut self) {
        if let Some(Some(_)) = self.session.get() {
            let _ = self.mcp("DELETE", "");
        }
    }
}

/// The JSON-RPC message in a response body: plain JSON or an SSE stream.
fn rpc_message(body: &str) -> Option<Value> {
    if let Ok(v) = serde_json::from_str::<Value>(body) {
        return Some(v);
    }
    body.lines()
        .filter_map(|l| l.strip_prefix("data:"))
        .filter_map(|d| serde_json::from_str::<Value>(d.trim()).ok())
        .find(|v| v.get("result").is_some() || v.get("error").is_some())
}

fn error_text(status: u16, body: &str, v: &Value) -> String {
    let detail = v["error"]
        .as_str()
        .map(str::to_string)
        .unwrap_or_else(|| body.trim().chars().take(200).collect());
    match status {
        401 => format!("401 unauthorized: {detail} (sign requests: `mademind genkey`, then add the key on the server)"),
        403 => format!("403 forbidden: {detail}"),
        _ => format!("HTTP {status}: {detail}"),
    }
}

/// Undo `%XX` escapes (the `/file` header and `qmd://` URIs use them).
pub fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        if b[i] == b'%' && i + 2 < b.len() {
            let hi = (b[i + 1] as char).to_digit(16);
            let lo = (b[i + 2] as char).to_digit(16);
            if let (Some(hi), Some(lo)) = (hi, lo) {
                out.push((hi * 16 + lo) as u8);
                i += 3;
                continue;
            }
        }
        out.push(b[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::access::Access;

    #[test]
    fn rpc_message_reads_json_and_sse() {
        let j = r#"{"jsonrpc":"2.0","id":1,"result":{"x":1}}"#;
        assert_eq!(rpc_message(j).unwrap()["result"]["x"], 1);
        let sse = "event: message\ndata: {\"jsonrpc\":\"2.0\",\"id\":1,\"result\":{\"x\":2}}\n\n";
        assert_eq!(rpc_message(sse).unwrap()["result"]["x"], 2);
    }

    #[test]
    fn percent_decode_handles_escapes_and_stray_percent() {
        assert_eq!(percent_decode("notes/a%20b.md"), "notes/a b.md");
        assert_eq!(percent_decode("100%"), "100%");
        assert_eq!(percent_decode("%zz"), "%zz");
        assert_eq!(percent_decode("a%2"), "a%2");
        assert_eq!(percent_decode("a%2Fb%3A10"), "a/b:10");
        assert_eq!(percent_decode("a+b"), "a+b");
    }

    #[test]
    fn generated_key_passes_the_servers_auth_check() {
        let d = std::env::temp_dir().join(format!("mademind-key-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        let path = d.join("k.key");
        let public = generate_key(&path).unwrap();
        assert!(generate_key(&path).is_err(), "never overwrites a key");
        let cfg = ClientConfig {
            url: DEFAULT_URL.into(),
            client_id: "laptop".into(),
            key_file: path.clone(),
            local_roots: BTreeMap::new(),
        };
        let key = cfg.signing_key().unwrap().unwrap();
        // What the server would load from `[auth] clients`.
        let line = crate::auth::public_key_line(&public);
        let vk = ed25519_dalek::VerifyingKey::from_bytes(&public).unwrap();
        assert!(line.starts_with("ssh-ed25519 "));
        let state = crate::auth::tests::auth_state_for(vk, "laptop", 300);
        let mut headers = axum::http::HeaderMap::new();
        let body = br#"{"searches":[]}"#;
        for (k, v) in sign(&key, "laptop", 1000, "POST", "/query?x=1", body) {
            headers.insert(k, v.parse().unwrap());
        }
        let check = |url: &str| {
            crate::auth::tests::check(&state, "10.0.0.5", "POST", url, &headers, body, 1000)
        };
        assert_eq!(check("/query?x=2"), Err((401, "bad signature")));
        assert_eq!(check("/query?x=1"), Ok(Access::All));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn varied_escapes_decode_to_the_same_text() {
        let path = "notes/a-b_%D0%BF+x%20100%z~.md";
        for r in 0..=255u8 {
            let random: Vec<u8> = (0..path.len()).map(|i| r.wrapping_mul(i as u8)).collect();
            assert_eq!(
                percent_decode(&vary_escapes(path, &random)),
                percent_decode(path)
            );
        }
        assert_eq!(vary_escapes("a/%d0", &[7; 5]), "%61%2F%D0");
        assert_eq!(vary_escapes("a/%D0", &[0; 5]), "a/%d0");
    }

    /// A server that checks signatures like ours and counts what it gets.
    struct TestServer {
        url: String,
        seen: std::sync::Arc<std::sync::Mutex<Vec<(String, Value)>>>,
        _rt: tokio::runtime::Runtime,
    }

    fn test_server(session: Option<&'static str>) -> TestServer {
        use axum::extract::Request;
        use axum::response::IntoResponse;
        let (_, vk, _) = crate::auth::tests::test_keypair("laptop");
        let auth = std::sync::Arc::new(crate::auth::tests::auth_state_for(vk, "laptop", 300));
        let seen = std::sync::Arc::new(std::sync::Mutex::new(vec![]));
        let log = seen.clone();
        let app = axum::Router::new().fallback(move |req: Request| {
            let (auth, log) = (auth.clone(), log.clone());
            async move {
                let (parts, body) = req.into_parts();
                let body = axum::body::to_bytes(body, 1 << 20).await.unwrap();
                let (method, url) = (parts.method.as_str(), parts.uri.to_string());
                let now = crate::metrics::unix_now();
                let checked = crate::auth::tests::check(
                    &auth,
                    "10.0.0.5",
                    method,
                    &url,
                    &parts.headers,
                    &body,
                    now,
                );
                if let Err((code, msg)) = checked {
                    let code = axum::http::StatusCode::from_u16(code).unwrap();
                    return (code, msg).into_response();
                }
                let rpc: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
                log.lock()
                    .unwrap()
                    .push((format!("{method} {url}"), rpc.clone()));
                let answer = json!({"id": rpc["id"], "result": {"content": []}, "results": []});
                match session {
                    Some(s) => ([(HDR_SESSION, s)], axum::Json(answer)).into_response(),
                    None => axum::Json(answer).into_response(),
                }
            }
        });
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .unwrap();
        let listener = rt
            .block_on(tokio::net::TcpListener::bind("127.0.0.1:0"))
            .unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        rt.spawn(async move { axum::serve(listener, app).await.unwrap() });
        TestServer { url, seen, _rt: rt }
    }

    fn signing_client(url: &str) -> Client {
        let mut c = Client::new(ClientConfig {
            url: url.into(),
            client_id: "laptop".into(),
            key_file: "/nonexistent".into(),
            local_roots: BTreeMap::new(),
        })
        .unwrap();
        c.key = Some(crate::auth::tests::test_keypair("laptop").0);
        c
    }

    #[test]
    fn identical_requests_are_not_replays() {
        let server = test_server(None);
        let started = std::time::Instant::now();
        std::thread::scope(|s| {
            for _ in 0..4 {
                s.spawn(|| {
                    let c = signing_client(&server.url);
                    for _ in 0..5 {
                        c.query(&json!({"searches": []})).unwrap();
                        let path = "/file?path=notes/some/long-file name.md";
                        assert_eq!(c.request("get", path, "", &[]).unwrap().0.status, 200);
                    }
                });
            }
        });
        assert!(started.elapsed().as_millis() < 900, "nothing had to wait");
        assert_eq!(server.seen.lock().unwrap().len(), 40);
        // nothing to vary: refused as a replay, then signed again
        let c = signing_client(&server.url);
        for _ in 0..2 {
            assert_eq!(c.request("GET", "/health", "", &[]).unwrap().0.status, 200);
        }
    }

    #[test]
    fn one_handshake_for_many_tool_calls() {
        for session in [None, Some("s-1")] {
            let server = test_server(session);
            let c = signing_client(&server.url);
            for _ in 0..5 {
                c.call_tool("get", json!({"file": "a.md"})).unwrap();
            }
            drop(c);
            let seen = server.seen.lock().unwrap();
            let count = |m: &str| seen.iter().filter(|(_, b)| b["method"] == m).count();
            assert_eq!(count("initialize"), 1);
            assert_eq!(count("notifications/initialized"), 1);
            assert_eq!(count("tools/call"), 5);
            let closed = seen.iter().filter(|(r, _)| r == "DELETE /mcp").count();
            assert_eq!(closed, usize::from(session.is_some()));
        }
    }
}
