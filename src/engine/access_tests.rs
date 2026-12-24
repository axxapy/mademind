//! What each client gets to see, through the whole server: auth layer, `/file`
//! and the builtin engine. LLM-free: vectors are written by hand.
//!
//! `family` is what the limited client sees. `kontor` (many notes that match
//! better) and `my-family` (whose name ends the same) are other people's;
//! `archive` is only searched when it is named.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::Arc;

use axum::body::Body;
use axum::extract::connect_info::MockConnectInfo;
use axum::http::Request;
use axum::Router;
use ed25519_dalek::SigningKey;
use rqmd_core::store::embeddings::{ensure_vec_table, insert_embedding};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::builtin::{tests::SlowLlm, Builtin};
use crate::auth::{self, HDR_CLIENT, HDR_SIGNATURE, HDR_TIMESTAMP};
use crate::config::{AuthConfig, AuthRule, ClientKey, CollectionConfig, Config, EngineKind};
use crate::host::AllowedHosts;
use crate::http::{router, AppState};
use crate::metrics::unix_now;

/// Must never reach the limited client: names, contexts, paths and text of the
/// other collections.
const SECRETS: [&str; 5] = [
    "kontor",
    "my-family",
    "archive",
    "OTHERCONTEXT",
    "othertext",
];

/// `limit` below this many better hits elsewhere.
const NOISE: usize = 250;

const TWIN: &str = "# Twin\n\nThe same twintext in two places.\n";

/// Who sends a request, and from where.
#[derive(Clone, Copy, Debug)]
enum Sender {
    /// Unsigned from this machine, which sees `family`.
    Local,
    /// Signed by this client, from the network.
    Client(&'static str),
    /// The same, from this machine.
    LocalClient(&'static str),
}
use Sender::*;

fn key(client: &str) -> SigningKey {
    let mut seed = [1; 32];
    seed[..client.len()].copy_from_slice(client.as_bytes());
    SigningKey::from_bytes(&seed)
}

struct Server {
    dir: PathBuf,
    app: Router,
    engine: Builtin,
    sent: AtomicI64,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Server {
    async fn start(tag: &str) -> Server {
        let dir =
            std::env::temp_dir().join(format!("mademind-access-{tag}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let write = |path: &str, text: &str| {
            let path = dir.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        };
        let words = "many other words around it ".repeat(20);
        write(
            "family/shared.md",
            &format!("# Shared\n\nfamilytext, one fox: {words}\n"),
        );
        write(
            "family/second_note.md",
            &format!("# Second\n\nfamilytext, one fox: {words} {words}\n"),
        );
        write("family/twin.md", TWIN);
        write("family/.hidden/x.md", "hidden");
        write("my-family/shared.md", "# Shared\n\nothertext fox\n");
        write("kontor/shared.md", "# Shared\n\nothertext fox\n");
        write("kontor/only-there.md", "# There\n\nothertext\n");
        write("kontor/twin.md", TWIN);
        write("archive/old.md", "# Old\n\nothertext oldword\n");
        for i in 0..NOISE {
            write(
                &format!("kontor/n{i}.md"),
                &format!("# Fox {i}\n\nfox fox othertext\n"),
            );
        }
        #[cfg(unix)]
        std::os::unix::fs::symlink(dir.join("kontor/shared.md"), dir.join("family/link.md"))
            .unwrap();

        let mut cfg = Config::default();
        cfg.engine.db = dir.join("index.sqlite").to_string_lossy().into();
        cfg.engine.context = "all notes".into();
        for name in ["family", "my-family", "kontor", "archive"] {
            let context = if name == "family" {
                "at home"
            } else {
                "OTHERCONTEXT"
            };
            let collection = CollectionConfig {
                path: dir.join(name).to_string_lossy().into(),
                context: [("/".to_string(), context.to_string())].into(),
                include_by_default: name != "archive",
                ..CollectionConfig::default()
            };
            cfg.collections.insert(name.into(), collection);
        }
        let list = |names: &[&str]| Some(names.iter().map(|n| n.to_string()).collect::<Vec<_>>());
        let clients = [
            ("main", list(&["*"])),
            ("family", list(&["family"])),
            ("mixed", list(&["family", "archive"])),
            ("archive", list(&["archive"])),
            ("nothing", list(&[])),
        ];
        cfg.auth = AuthConfig {
            rules: vec![
                AuthRule {
                    ips: vec!["127.0.0.1/32".into()],
                    required: false,
                    collections: list(&["family"]),
                    clients: vec![],
                },
                AuthRule {
                    clients: clients.iter().map(|(id, _)| id.to_string()).collect(),
                    ..AuthRule::default()
                },
            ],
            clients: clients
                .into_iter()
                .map(|(id, collections)| ClientKey {
                    id: id.into(),
                    public_key: auth::public_key_line(key(id).verifying_key().as_bytes()),
                    collections,
                })
                .collect(),
            ..AuthConfig::default()
        };

        let collections = cfg.scopes(EngineKind::Builtin).unwrap();
        let auth = auth::check_config(&cfg.auth, &collections, EngineKind::Builtin).unwrap();
        let engine = Builtin::open(&cfg).unwrap();
        engine.update().await.unwrap();
        let state = AppState {
            collections,
            auth: Some(Arc::new(auth)),
            hosts: AllowedHosts::default(),
        };
        Server {
            app: router(Arc::new(state), engine.router()),
            dir,
            engine,
            sent: AtomicI64::new(0),
        }
    }

    async fn send(&self, ip: [u8; 4], request: Request<Body>) -> (u16, String) {
        let peer = MockConnectInfo(SocketAddr::from((ip, 5555)));
        let answer = self.app.clone().layer(peer).oneshot(request).await.unwrap();
        let status = answer.status().as_u16();
        let mut text = answer
            .headers()
            .get(crate::files::FILE_HEADER)
            .map_or(String::new(), |v| format!("{}\n", v.to_str().unwrap()));
        let body = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
        text.push_str(&String::from_utf8_lossy(&body.unwrap()));
        (status, text)
    }

    fn request(&self, from: Sender, method: &str, url: &str, body: &str) -> Request<Body> {
        let mut request = Request::builder()
            .method(method)
            .uri(url)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream");
        if let Client(id) | LocalClient(id) = from {
            // another second for each: the same signature isn't taken twice
            let ts = unix_now() - self.sent.fetch_add(1, Ordering::Relaxed) % 250;
            let (id, ts, sig) =
                auth::tests::signed_headers(&key(id), id, ts, method, url, body.as_bytes());
            request = request
                .header(HDR_CLIENT, id)
                .header(HDR_TIMESTAMP, ts)
                .header(HDR_SIGNATURE, sig);
        }
        request.body(Body::from(body.to_string())).unwrap()
    }

    async fn http(&self, from: Sender, method: &str, url: &str, body: &str) -> (u16, String) {
        let ip = match from {
            Client(_) => [192, 168, 1, 9],
            _ => [127, 0, 0, 1],
        };
        self.send(ip, self.request(from, method, url, body)).await
    }

    async fn file(&self, from: Sender, path: &str) -> (u16, String) {
        self.http(from, "GET", &format!("/file?path={path}"), "")
            .await
    }

    /// `result` or `error` of an MCP request.
    async fn rpc(&self, from: Sender, method: &str, params: Value) -> Value {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let (status, text) = self.http(from, "POST", "/mcp", &msg.to_string()).await;
        let mut answer: Value =
            serde_json::from_str(&text).unwrap_or_else(|_| panic!("{status} {text}"));
        match answer["error"].take() {
            Value::Null => answer["result"].take(),
            error => error,
        }
    }

    async fn tool(&self, from: Sender, name: &str, args: Value) -> Value {
        self.rpc(from, "tools/call", json!({"name": name, "arguments": args}))
            .await
    }

    /// Files found by a search, the same way through MCP and REST.
    async fn find(&self, from: Sender, args: Value) -> Vec<String> {
        let mut args = args;
        args["rerank"] = false.into();
        let files = |results: &Value| -> Vec<String> {
            let hits = results.as_array().unwrap_or_else(|| panic!("{results}"));
            hits.iter()
                .map(|h| h["file"].as_str().unwrap().into())
                .collect()
        };
        let tool = self.tool(from, "query", args.clone()).await;
        let found = files(&tool["structuredContent"]["results"]);
        for path in ["/query", "/search"] {
            let (status, text) = self.http(from, "POST", path, &args.to_string()).await;
            assert_eq!(status, 200, "{text}");
            let answer: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(files(&answer["results"]), found);
        }
        found
    }
}

fn lex(query: &str) -> Value {
    json!({"searches": [{"type": "lex", "query": query}]})
}

fn in_collections(mut args: Value, names: &[&str]) -> Value {
    args["collections"] = json!(names);
    args
}

fn assert_no_secrets(what: &str, answer: &str) {
    for secret in SECRETS {
        assert!(!answer.contains(secret), "{what} shows {secret}: {answer}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn who_is_asking_decides_what_is_there() {
    let s = Server::start("who").await;
    let shared = |from| s.file(from, "kontor/shared.md");
    assert_eq!(shared(Client("main")).await.0, 200);
    assert_eq!(shared(LocalClient("main")).await.0, 200);
    assert_eq!(shared(Local).await, (403, "forbidden".into()));
    assert_eq!(shared(Client("family")).await, (403, "forbidden".into()));
    // the client's list counts, not the one of the place it calls from
    assert_eq!(
        s.file(LocalClient("nothing"), "family/shared.md").await.0,
        403
    );
    assert_eq!(s.file(Local, "family/shared.md").await.0, 200);

    // Once there is a signature header, nothing but a good signature will do.
    let url = "/file?path=family/shared.md";
    for headers in [
        vec![(HDR_CLIENT, "main")],
        vec![(HDR_SIGNATURE, "AAAA")],
        vec![(HDR_TIMESTAMP, "1")],
        vec![
            (HDR_CLIENT, "nobody"),
            (HDR_TIMESTAMP, "1"),
            (HDR_SIGNATURE, "AAAA"),
        ],
    ] {
        let mut r = s.request(Local, "GET", url, "");
        for (name, value) in &headers {
            r.headers_mut().insert(*name, value.parse().unwrap());
        }
        assert_eq!(s.send([127, 0, 0, 1], r).await.0, 401, "{headers:?}");
    }
    // signed by family, sent as main
    let mut r = s.request(LocalClient("family"), "GET", url, "");
    r.headers_mut().insert(HDR_CLIENT, "main".parse().unwrap());
    assert_eq!(
        s.send([127, 0, 0, 1], r).await,
        (401, "bad signature".into())
    );
    // signed for another file
    let mut r = s.request(LocalClient("main"), "GET", url, "");
    *r.uri_mut() = "/file?path=kontor/shared.md".parse().unwrap();
    assert_eq!(s.send([127, 0, 0, 1], r).await.0, 401);
    // sent twice
    let r = || s.request(LocalClient("main"), "GET", url, "");
    let (first, mut second) = (r(), r());
    *second.headers_mut() = first.headers().clone();
    assert_eq!(s.send([127, 0, 0, 1], first).await.0, 200);
    assert_eq!(
        s.send([127, 0, 0, 1], second).await,
        (401, "replayed signature".into())
    );
    // unsigned from elsewhere
    let r = s.request(Local, "GET", url, "");
    assert_eq!(s.send([192, 168, 1, 9], r).await.0, 401);

    for path in ["/healthz", "/metrics"] {
        let (status, text) = s.http(Local, "GET", path, "").await;
        assert_eq!(status, 200);
        assert_no_secrets(path, &text);
        assert!(!text.contains("family") && !text.contains(s.dir.to_str().unwrap()));
    }
    s.engine.shutdown().await;
}

/// Without the auth layer in front there is no answer.
#[tokio::test(flavor = "multi_thread")]
async fn no_decision_means_no_access() {
    let s = Server::start("closed").await;
    let app = s.engine.router();
    let call = |path: &str, body: Value| {
        let r = s.request(Local, "POST", path, &body.to_string());
        let answer = app.clone().oneshot(r);
        async {
            let body = answer.await.unwrap().into_body();
            let bytes = axum::body::to_bytes(body, usize::MAX).await.unwrap();
            String::from_utf8(bytes.to_vec()).unwrap()
        }
    };
    let rpc = |method: &str, params: Value| json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
    for text in [
        call("/query", lex("fox")).await,
        call(
            "/mcp",
            rpc("tools/call", json!({"name": "status", "arguments": {}})),
        )
        .await,
        call(
            "/mcp",
            rpc("resources/read", json!({"uri": "qmd://family/twin.md"})),
        )
        .await,
        call("/mcp", rpc("initialize", initialize())).await,
    ] {
        assert!(
            !text.contains("family") && !text.contains("documents"),
            "{text}"
        );
        assert!(!text.contains("\"result"), "{text}");
    }
    s.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn keyword_search_stays_inside() {
    let s = Server::start("lex").await;
    let (family, main) = (Client("family"), Client("main"));
    let (shared, second) = ("family/shared.md", "family/second-note.md");

    // Each kontor note is a better hit than these two.
    for from in [family, Local] {
        assert_eq!(s.find(from, lex("fox")).await, [shared, second]);
        assert_eq!(
            s.find(from, in_collections(lex("fox"), &[])).await,
            [shared, second]
        );
        assert_eq!(
            s.find(from, in_collections(lex("fox"), &["family"])).await,
            [shared, second]
        );
        let mut one = lex("fox");
        one["limit"] = 1.into();
        assert_eq!(s.find(from, one).await, [shared]);
        assert!(s.find(from, lex("othertext")).await.is_empty());
    }
    // The other order, and with other clients in between: nothing is kept from
    // one client for the next.
    for _ in 0..3 {
        let all = s.find(main, lex("fox")).await;
        assert_eq!(all.len(), 10);
        assert!(!all.contains(&shared.to_string()), "{all:?}");
        assert_eq!(s.find(family, lex("fox")).await, [shared, second]);
        assert!(s.find(Client("nothing"), lex("fox")).await.is_empty());
        let named = in_collections(lex("fox"), &["family"]);
        assert_eq!(s.find(main, named).await, [shared, second]);
    }

    // include_by_default = false: only when named, also if that leaves nothing.
    let named = in_collections(lex("oldword"), &["archive"]);
    for from in [main, Client("mixed"), Client("archive")] {
        assert!(s.find(from, lex("oldword")).await.is_empty());
        assert!(s
            .find(from, in_collections(lex("oldword"), &[]))
            .await
            .is_empty());
        assert_eq!(s.find(from, named.clone()).await, ["archive/old.md"]);
    }
    assert!(s.find(Client("archive"), lex("fox")).await.is_empty());

    // The same text in two places is found in the allowed one only.
    let twin = s.tool(family, "query", lex("twintext")).await;
    let hits = twin["structuredContent"]["results"].as_array().unwrap();
    assert_eq!(hits.len(), 1);
    assert_eq!(hits[0]["file"], "family/twin.md");
    assert_eq!(hits[0]["context"], "all notes\n\nat home");
    assert_no_secrets("query", &twin.to_string());
    s.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_forbidden_collection_does_not_exist() {
    let s = Server::start("unknown").await;
    let ask = |from, names: &'static [&'static str]| {
        let s = &s;
        async move {
            let mut args = in_collections(lex("fox"), names);
            args["rerank"] = false.into(); // no model here
            let rest = s.http(from, "POST", "/query", &args.to_string()).await;
            let mcp = s.tool(from, "query", args).await;
            let normal = |text: String| text.replace(names[names.len() - 1], "X");
            (rest.0, normal(rest.1), normal(mcp.to_string()))
        }
    };
    for from in [Client("family"), Local] {
        let unknown = ask(from, &["nope"]).await;
        assert_eq!(unknown.0, 400);
        assert_eq!(unknown.1, "{\"error\":\"unknown collection: X\"}");
        assert!(unknown.2.contains("-32602") && unknown.2.contains("unknown collection: X"));
        assert_eq!(ask(from, &["kontor"]).await, unknown);
        assert_eq!(ask(from, &["archive"]).await, unknown);
        // nothing of the allowed part either
        assert_eq!(ask(from, &["family", "kontor"]).await, unknown);
    }
    assert_eq!(ask(Client("nothing"), &["family"]).await.0, 400);
    assert_eq!(ask(Client("main"), &["nope"]).await.0, 400);
    assert_eq!(ask(Client("main"), &["family", "kontor"]).await.0, 200);
    s.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn semantic_search_stays_inside() {
    let s = Server::start("vec").await;
    let db = rqmd_core::Store::open(s.dir.join("index.sqlite")).unwrap();
    db.with_connection(|c| {
        ensure_vec_table(c, 3).unwrap();
        let mut docs = c
            .prepare("SELECT DISTINCT hash, collection, path FROM documents WHERE active = 1")
            .unwrap();
        let docs: Vec<(String, String, String)> = docs
            .query_map([], |r| Ok((r.get(0)?, r.get(1)?, r.get(2)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        c.execute_batch("BEGIN").unwrap();
        for (i, (hash, collection, path)) in docs.into_iter().enumerate() {
            // SlowLlm puts a query close to (0, 1, 0).
            let vector = match (collection.as_str(), path.as_str()) {
                (_, "twin.md") => [1.0, 0.0, 0.0],
                ("family", "shared.md") => [0.6, 1.0, 0.0],
                ("family", _) => [0.8, 1.0, 0.0],
                _ => [i as f32 / 1000.0, 1.0, 0.0],
            };
            let (model, now) = ("m", "2026-01-01T00:00:00Z");
            insert_embedding(c, &hash, 0, 0, &vector, model, "fp", now, 1).unwrap();
        }
        c.execute_batch("COMMIT").unwrap();
    });
    s.engine.set_query_llm(Arc::new(SlowLlm)).await;

    let family = [
        "family/shared.md",
        "family/second-note.md",
        "family/twin.md",
    ];
    for kind in ["vec", "hyde"] {
        let search = |limit: usize| json!({"searches": [{"type": kind, "query": "animals"}], "limit": limit});
        for _ in 0..2 {
            for from in [Client("family"), Local] {
                assert_eq!(s.find(from, search(10)).await, family);
                assert_eq!(s.find(from, search(1)).await, family[..1]);
            }
            let all = s.find(Client("main"), search(10)).await;
            assert_eq!(all.len(), 10);
            assert!(all.iter().all(|f| !f.starts_with("family/")), "{all:?}");
            assert!(s.find(Client("nothing"), search(10)).await.is_empty());
            assert!(s.find(Client("archive"), search(10)).await.is_empty());
        }
    }
    let both = json!({"searches": [
        {"type": "lex", "query": "fox"},
        {"type": "vec", "query": "animals"},
    ]});
    assert_eq!(s.find(Client("family"), both).await, family);
    s.engine.shutdown().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn files_of_other_collections_are_unknown() {
    let s = Server::start("file").await;
    let dir = s.dir.display().to_string();
    let unknown = s.file(Client("family"), "nope/shared.md").await;
    assert_eq!(unknown, (403, "forbidden".into()));
    for from in [Client("family"), Local] {
        for path in [
            "family/shared.md",
            "qmd://family/shared.md",
            "family%2Fshared.md",
            "f%61mily/shared.md",
            &format!("{dir}/family/shared.md"),
        ] {
            let (status, text) = s.file(from, path).await;
            assert_eq!(status, 200, "{path}");
            assert!(text.starts_with("family/shared.md\n") && text.contains("familytext"));
        }
        // the engine's name for it
        let (status, text) = s.file(from, "family/second-note.md").await;
        assert_eq!(status, 200);
        assert!(text.starts_with("family/second_note.md\n"), "{text}");
        for path in [
            "kontor/shared.md",
            "kontor/missing.md",
            "qmd://kontor/shared.md",
            "k%6Fntor%2Fshared.md",
            "my-family/shared.md",
            "archive/old.md",
            &format!("{dir}/kontor/shared.md"),
            &format!("{dir}/kontor/missing.md"),
            &format!("{dir}/my-family/shared.md"),
            &format!("{dir}/family/../kontor/shared.md"),
            "family/..%2Fkontor/shared.md",
            "family/.hidden/x.md",
            #[cfg(unix)]
            "family/link.md",
        ] {
            assert_eq!(s.file(from, path).await, unknown, "{path}");
        }
        assert_eq!(s.file(from, "family/missing.md").await.0, 404);
    }
    assert_eq!(s.file(Client("nothing"), "family/shared.md").await, unknown);
    assert_eq!(s.file(Client("mixed"), "archive/old.md").await.0, 200);
    s.engine.shutdown().await;
}

fn initialize() -> Value {
    json!({
        "protocolVersion": "2025-03-26",
        "capabilities": {},
        "clientInfo": {"name": "t", "version": "1"},
    })
}

/// The newer way to connect: no handshake, the version in every request.
async fn discover(s: &Server, from: Sender) -> Value {
    let version = "2026-07-28";
    let meta = json!({
        "io.modelcontextprotocol/protocolVersion": version,
        "io.modelcontextprotocol/clientInfo": {"name": "t", "version": "1"},
        "io.modelcontextprotocol/clientCapabilities": {},
    });
    let msg = json!({
        "jsonrpc": "2.0", "id": 1, "method": "server/discover", "params": {"_meta": meta},
    });
    let mut r = s.request(from, "POST", "/mcp", &msg.to_string());
    for (name, value) in [
        ("mcp-protocol-version", version),
        ("mcp-method", "server/discover"),
    ] {
        r.headers_mut().insert(name, value.parse().unwrap());
    }
    let (_, text) = s.send([192, 168, 1, 9], r).await;
    let mut answer: Value = serde_json::from_str(&text).unwrap();
    assert!(answer["error"].is_null(), "{answer}");
    answer["result"].take()
}

#[tokio::test(flavor = "multi_thread")]
async fn mcp_answers_know_only_what_is_allowed() {
    let s = Server::start("mcp").await;
    let family = Client("family");

    let instructions = |r: Value| r["instructions"].as_str().unwrap_or_default().to_string();
    for from in [family, Local] {
        let text = instructions(s.rpc(from, "initialize", initialize()).await);
        assert!(text.contains("over 3 markdown documents"), "{text}");
        assert!(text.contains("parameter): family\n"), "{text}");
        assert!(text.contains("semantic search (vec/hyde) is not ready"));
        assert_no_secrets("initialize", &text);
    }
    let text = instructions(discover(&s, family).await);
    assert!(text.contains("over 3 markdown documents"), "{text}");
    assert_no_secrets("discover", &text);
    let all = format!("over {} markdown documents", 3 + 1 + NOISE + 3 + 1);
    let text = instructions(s.rpc(Client("main"), "initialize", initialize()).await);
    assert!(text.contains(&all) && text.contains("my-family"), "{text}");
    assert!(instructions(discover(&s, Client("main")).await).contains(&all));
    let text = instructions(s.rpc(Client("nothing"), "initialize", initialize()).await);
    assert!(text.contains("over 0 markdown documents"), "{text}");

    let status = s.tool(family, "status", json!({})).await;
    let data = &status["structuredContent"];
    assert_eq!(
        (&data["totalDocuments"], &data["needsEmbedding"]),
        (&json!(3), &json!(3))
    );
    assert_eq!(data["collections"].as_array().unwrap().len(), 1);
    assert_no_secrets("status", &status.to_string());

    // A docid of a text that is in two places opens the allowed one.
    let found = s.tool(family, "query", lex("twintext")).await;
    let docid = &found["structuredContent"]["results"][0]["docid"];
    let there = in_collections(lex("othertext"), &["my-family"]);
    let there = s.tool(Client("main"), "query", there).await;
    let other_docid = &there["structuredContent"]["results"][0]["docid"];
    for file in [
        docid.as_str().unwrap(),
        "twin.md",
        "family/twin.md",
        "qmd://family/twin.md",
        &format!("{}/family/twin.md", s.dir.display()),
        "shared.md",
        "second-note.md:2",
    ] {
        let got = s.tool(family, "get", json!({"file": file})).await;
        assert_eq!(got["isError"], false, "{file}: {got}");
        let uri = got["content"][0]["resource"]["uri"].as_str().unwrap();
        assert!(uri.starts_with("qmd://family/"), "{uri}");
        assert_no_secrets(file, &got.to_string());
    }
    let main = s
        .tool(
            Client("main"),
            "get",
            json!({"file": "my-family/shared.md"}),
        )
        .await;
    assert!(main.to_string().contains("OTHERCONTEXT"));

    let kontor = format!("{}/kontor/shared.md", s.dir.display());
    for file in [
        "kontor/shared.md",
        "qmd://kontor/shared.md",
        "my-family/shared.md",
        "only-there.md",
        "only-ther.md",
        "n1.md",
        &kontor,
        other_docid.as_str().unwrap(),
    ] {
        let got = s.tool(family, "get", json!({"file": file})).await;
        assert_eq!(got["isError"], true, "{file}: {got}");
        // The answer repeats the name asked for, and may suggest others.
        let text = got["content"][0]["text"].as_str().unwrap();
        assert_no_secrets(file, &text.replace(file, ""));
        assert!(!text.replace(file, "").contains("only-there"), "{text}");

        let uri = format!("qmd://{}", file.trim_start_matches("qmd://"));
        let read = s.rpc(family, "resources/read", json!({"uri": uri})).await;
        let text = read["contents"][0]["text"].as_str().unwrap();
        assert!(text.starts_with("Document not found: "), "{text}");
    }
    let read = s
        .rpc(
            family,
            "resources/read",
            json!({"uri": "qmd://family/twin.md"}),
        )
        .await;
    let text = read["contents"][0]["text"].as_str().unwrap();
    assert!(text.contains("twintext") && text.contains("at home"));
    assert_no_secrets("resources/read", &read.to_string());

    for (pattern, count) in [
        ("**/*.md", 3),
        ("*shared.md", 1),
        ("{family,kontor}/shared.md", 1),
        ("shared.md, twin.md", 2),
        ("family/twin.md, n1.md, only-there.md", 1),
    ] {
        let got = s
            .tool(family, "multi_get", json!({"pattern": pattern}))
            .await;
        let docs = got["content"].as_array().unwrap();
        let docs = docs.iter().filter(|c| c["type"] == "resource").count();
        assert_eq!(docs, count, "{pattern}: {got}");
        assert_no_secrets(pattern, &got.to_string());
    }
    for pattern in ["kontor/*.md", "nope/*.md"] {
        let got = s
            .tool(family, "multi_get", json!({"pattern": pattern}))
            .await;
        let text = format!("Errors:\nNo files matched pattern: {pattern}");
        assert_eq!(got["content"][0]["text"], text);
    }

    for method in ["tools/list", "resources/list", "resources/templates/list"] {
        let listed = s.rpc(family, method, json!({})).await;
        assert_no_secrets(method, &listed.to_string());
    }
    s.engine.shutdown().await;
}
