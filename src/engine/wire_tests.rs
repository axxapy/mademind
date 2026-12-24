//! What clients of the builtin engine send and get, through its router.
//! LLM-free, except for the ignored test at the end.
//!
//! testdata/wire.json holds answers recorded from a server whose tools came
//! from rqmd-mcp 0.2.1: clients rely on them, down to the wording.
//! `<notes>` stands for the collection's directory, `<time>` for a time.
//!
//! The tests below the first are ported from rqmd-mcp 0.2.1, (c) 2026 Akira
//! Ishino, MIT, see THIRD-PARTY-LICENSES.

use std::path::{Path, PathBuf};

use axum::body::Body;
use axum::http::Request;
use rqmd_core::store::documents::{insert_content, insert_document};
use rqmd_core::{RqmdStore, RqmdStoreOptions};
use serde_json::{json, Value};
use tower::ServiceExt;

use super::builtin::Builtin;
use crate::config::{CollectionConfig, Config, EmbedConfig};

/// An engine over a temporary collection.
struct Server {
    dir: PathBuf,
    cfg: Config,
    engine: Builtin,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Server {
    async fn start<'a>(
        collection: &str,
        context: &Value,
        files: impl IntoIterator<Item = (&'a str, &'a str)>,
    ) -> Server {
        static COUNT: std::sync::atomic::AtomicUsize = std::sync::atomic::AtomicUsize::new(0);
        let n = COUNT.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let dir = std::env::temp_dir().join(format!("mademind-wire-{}-{n}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let notes = dir.join("notes");
        for (path, text) in files {
            let path = notes.join(path);
            std::fs::create_dir_all(path.parent().unwrap()).unwrap();
            std::fs::write(path, text).unwrap();
        }
        let mut cfg = Config::default();
        cfg.engine.db = dir.join("index.sqlite").to_string_lossy().into();
        cfg.collections.insert(
            collection.into(),
            CollectionConfig {
                path: notes.to_string_lossy().into(),
                context: serde_json::from_value(context.clone()).unwrap(),
                ..CollectionConfig::default()
            },
        );
        let engine = Builtin::open(&cfg).unwrap();
        engine.update().await.unwrap();
        Server { dir, cfg, engine }
    }

    fn notes(&self) -> PathBuf {
        self.dir.join("notes")
    }

    async fn post(&self, path: &str, body: String) -> (u16, Value) {
        let request = Request::post(path)
            .extension(crate::access::Access::All)
            .header("host", "localhost")
            .header("content-type", "application/json")
            .header("accept", "application/json, text/event-stream")
            .body(Body::from(body))
            .unwrap();
        let answer = self.engine.router().oneshot(request).await.unwrap();
        let status = answer.status().as_u16();
        let bytes = axum::body::to_bytes(answer.into_body(), usize::MAX).await;
        (status, serde_json::from_slice(&bytes.unwrap()).unwrap())
    }

    /// The `result` of an MCP request.
    async fn rpc(&self, method: &str, params: Value) -> Value {
        let msg = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
        let (_, mut answer) = self.post("/mcp", msg.to_string()).await;
        assert!(answer["error"].is_null(), "{answer}");
        answer["result"].take()
    }

    async fn tool(&self, name: &str, args: Value) -> Value {
        let params = json!({"name": name, "arguments": args});
        self.rpc("tools/call", params).await
    }

    /// `structuredContent.results` of a keyword search.
    async fn lex(&self, query: &str) -> Vec<Value> {
        let args = json!({"searches": [{"type": "lex", "query": query}], "rerank": false});
        hits(&self.tool("query", args).await)
    }

    async fn read(&self, uri: &str) -> String {
        let result = self.rpc("resources/read", json!({"uri": uri})).await;
        result["contents"][0]["text"].as_str().unwrap().to_string()
    }
}

fn hits(result: &Value) -> Vec<Value> {
    result["structuredContent"]["results"]
        .as_array()
        .unwrap_or_else(|| panic!("no results: {result}"))
        .clone()
}

/// The content blocks of one type: `text` or `resource`.
fn blocks<'a>(result: &'a Value, kind: &str) -> Vec<&'a Value> {
    let content = result["content"].as_array().unwrap();
    content.iter().filter(|b| b["type"] == kind).collect()
}

fn text(result: &Value) -> String {
    let texts = blocks(result, "text");
    let texts: Vec<&str> = texts.iter().map(|b| b["text"].as_str().unwrap()).collect();
    texts.join("\n")
}

/// Text of the only document in a successful result.
fn document(result: &Value) -> &str {
    assert_eq!(result["isError"], false, "{result}");
    let docs = blocks(result, "resource");
    assert_eq!(docs.len(), 1, "{result}");
    docs[0]["resource"]["text"].as_str().unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn answers_are_what_clients_know() {
    let recorded: Value = serde_json::from_str(include_str!("testdata/wire.json")).unwrap();
    let files = recorded["files"].as_object().unwrap();
    let files = files.iter().map(|(p, t)| (p.as_str(), t.as_str().unwrap()));
    let server = Server::start("notes", &recorded["context"], files).await;
    let notes = json!(server.notes()).to_string();
    let notes = notes.trim_matches('"');
    for case in recorded["cases"].as_array().unwrap() {
        let path = case["post"].as_str().unwrap();
        let mut body = case["body"].clone();
        if path == "/mcp" {
            body["jsonrpc"] = "2.0".into();
            body["id"] = 1.into();
        }
        let body = match body.as_str() {
            Some(raw) => raw.to_string(),
            None => body.to_string(),
        };
        let (status, mut answer) = server.post(path, body).await;
        if path == "/mcp" {
            let envelope = answer.as_object_mut().unwrap();
            assert_eq!(envelope.shift_remove("jsonrpc"), Some("2.0".into()));
            assert_eq!(envelope.shift_remove("id"), Some(1.into()));
        }
        let collections = answer.pointer_mut("/result/structuredContent/collections");
        for c in collections
            .and_then(Value::as_array_mut)
            .into_iter()
            .flatten()
        {
            assert!(c["lastUpdated"].is_string());
            c["lastUpdated"] = "<time>".into();
        }
        // As text: the order of the keys counts too.
        let answer = answer.to_string().replace(notes, "<notes>");
        assert_eq!(answer, case["answer"].to_string(), "{}", case["name"]);
        assert_eq!(status, case["status"], "{}", case["name"]);
    }
}

const PAD: &str = "Pad line for chunk boundary coverage\n";

/// rqmd-mcp's test collection.
async fn docs() -> Server {
    let large = format!("# Large Document\n\n{}", "Lorem ipsum ".repeat(2000));
    // The marker is past the first chunk boundary, on line 301.
    let absolute = PAD.repeat(300) + "UNIQUE_KEYWORD_XYZ marker\n" + &PAD.repeat(20);
    let files = [
        ("readme.md", "# Project README\n\nThis is the main readme file for the project.\n\nIt contains important information about setup and usage."),
        ("api.md", "# API Documentation\n\nThis document describes the REST API endpoints.\n\n## Authentication\n\nUse Bearer tokens for auth."),
        ("meetings/meeting-2024-01.md", "# January Meeting Notes\n\nDiscussed Q1 goals and roadmap."),
        ("meetings/meeting-2024-02.md", "# February Meeting Notes\n\nFollowed up on Q1 progress."),
        ("large-file.md", &large),
        ("absolute-line-fixture.md", &absolute),
    ];
    let context = json!({"/meetings": "Meeting notes and transcripts"});
    let server = Server::start("docs", &context, files).await;
    // The indexer turns spaces in paths into dashes; put one in regardless.
    let store = RqmdStore::open(RqmdStoreOptions {
        db_path: server.cfg.engine.db_path(),
        config_path: None,
        config: None,
    })
    .unwrap();
    let now = "2024-01-01T00:00:00Z";
    let (path, body) = (
        "External Podcast/2023 April - Interview.md",
        "# Podcast Episode\n\nInterview content here.",
    );
    store.internal().with_connection(|c| {
        insert_content(c, "hash_spaces", body, now).unwrap();
        insert_document(c, "docs", path, "Podcast Episode", "hash_spaces", now, now).unwrap();
    });
    server
}

#[tokio::test(flavor = "multi_thread")]
async fn query_finds_documents() {
    let s = docs().await;
    let found = s.lex("readme").await;
    assert_eq!(found[0]["file"], "docs/readme.md");
    for key in ["docid", "title", "snippet"] {
        assert!(found[0][key].is_string(), "{key}: {}", found[0]);
    }
    let score = found[0]["score"].as_f64().unwrap();
    assert!((0.0..=1.0).contains(&score), "{score}");
    assert!(found[0]["line"].is_number());
    assert_eq!(
        found[0].get("context"),
        Some(&Value::Null),
        "never left out"
    );

    let search = json!({"searches": [{"type": "lex", "query": "meeting"}]});
    let two = text(&s.tool("query", search).await);
    assert!(
        two.starts_with("Found 2 results for \"meeting\":\n"),
        "{two}"
    );
    let search = json!({"searches": [{"type": "lex", "query": "meeting"}], "limit": 1});
    assert_eq!(hits(&s.tool("query", search).await).len(), 1);

    let search = json!({"searches": [{"type": "lex", "query": "xyznonexistent"}]});
    let none = s.tool("query", search).await;
    assert!(hits(&none).is_empty());
    assert!(text(&none).contains("No results found"));
}

/// Lines count from the start of the file, not of the matching chunk.
#[tokio::test(flavor = "multi_thread")]
async fn query_reports_absolute_lines() {
    let s = docs().await;
    let found = s.lex("UNIQUE_KEYWORD_XYZ").await;
    assert_eq!(found[0]["file"], "docs/absolute-line-fixture.md");
    assert_eq!(found[0]["line"], 301);
    let snippet = found[0]["snippet"].as_str().unwrap();
    assert!(snippet.starts_with("301: @@ -3"), "{snippet}");
}

#[tokio::test(flavor = "multi_thread")]
async fn query_takes_any_text() {
    let s = docs().await;
    assert!(s.lex("").await.is_empty());
    let long = "documentation ".repeat(100);
    for q in ["project's", "文档", &long, "the and or"] {
        s.lex(q).await; // an answer, not an error
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn get_finds_a_document_by_any_path() {
    let s = docs().await;
    let absolute = s.notes().join("api.md");
    for (file, uri, content) in [
        ("docs/readme.md", "qmd://docs/readme.md", "Project README"),
        ("readme.md", "qmd://docs/readme.md", "Project README"),
        (
            absolute.to_str().unwrap(),
            "qmd://docs/api.md",
            "API Documentation",
        ),
        (
            "External Podcast/2023 April - Interview.md",
            "qmd://docs/External%20Podcast/2023%20April%20-%20Interview.md",
            "Podcast Episode",
        ),
    ] {
        let got = s.tool("get", json!({"file": file})).await;
        assert!(document(&got).contains(content), "{got}");
        assert_eq!(blocks(&got, "resource")[0]["resource"]["uri"], uri);
    }
    let got = s.tool("get", json!({"file": "nonexistent.md"})).await;
    assert_eq!(got["isError"], true);
    assert!(text(&got).contains("not found"), "{got}");
    let got = s.tool("get", json!({"file": "readm.md"})).await;
    assert_eq!(got["isError"], true);
    let suggestion = text(&got);
    assert!(suggestion.contains("Did you mean"), "{suggestion}");
    assert!(suggestion.contains("readme.md"), "{suggestion}");
}

#[tokio::test(flavor = "multi_thread")]
async fn get_returns_the_lines_asked_for() {
    let s = docs().await;
    for args in [
        json!({"file": "readme.md:2"}),
        json!({"file": "readme.md", "fromLine": 3}),
    ] {
        let got = s.tool("get", args).await;
        assert!(!document(&got).contains("# Project README"), "{got}");
    }
    let got = s
        .tool("get", json!({"file": "api.md", "maxLines": 3}))
        .await;
    assert!(document(&got).lines().count() <= 3, "{got}");
    let got = s.tool("get", json!({"file": "meetings/meeting-2024-01.md"}));
    let context = "<!-- Context: Meeting notes and transcripts -->";
    assert!(document(&got.await).starts_with(context));
}

#[tokio::test(flavor = "multi_thread")]
async fn multi_get_returns_several_documents() {
    let s = docs().await;
    let multi_get = |args: Value| s.tool("multi_get", args);
    let count = |result: &Value| blocks(result, "resource").len();

    let got = multi_get(json!({"pattern": "meetings/*.md"})).await;
    assert_eq!(count(&got), 2);
    let got = multi_get(json!({"pattern": "readme.md, api.md"})).await;
    assert_eq!(count(&got), 2);
    let got = multi_get(json!({"pattern": "readme.md, nonexistent.md"})).await;
    assert_eq!(count(&got), 1);
    assert!(text(&got).contains("not found"), "{got}");
    let got = multi_get(json!({"pattern": "nonexistent/*.md"})).await;
    assert!(text(&got).contains("No files matched"), "{got}");

    let got = multi_get(json!({"pattern": "*.md", "maxBytes": 1000})).await;
    assert!(text(&got).contains("[SKIPPED: docs/large-file.md"), "{got}");
    let got = multi_get(json!({"pattern": "readme.md", "maxLines": 2})).await;
    assert!(document(&got).contains("# Project README"));
    assert!(!document(&got).contains("This is the main readme"));
    let got = multi_get(json!({"pattern": "meetings/meeting-2024-01.md"})).await;
    assert!(document(&got).contains("<!-- Context:"));
}

#[tokio::test(flavor = "multi_thread")]
async fn status_counts_documents() {
    let s = docs().await;
    let got = s.tool("status", json!({})).await;
    let status = &got["structuredContent"];
    assert_eq!(status["totalDocuments"], 7);
    assert_eq!(status["needsEmbedding"], 7);
    assert_eq!(status["hasVectorIndex"], false);
    assert_eq!(status["collections"].as_array().unwrap().len(), 1);
    let path = status["collections"][0]["path"].as_str().unwrap();
    assert_eq!(Path::new(path), s.notes());
}

#[tokio::test(flavor = "multi_thread")]
async fn resources_are_read_by_uri() {
    let s = docs().await;
    for (uri, content) in [
        ("qmd://docs/readme.md", "Project README"),
        ("qmd://readme.md", "Project README"),
        ("qmd://meetings%2Fmeeting-2024-01.md", "January Meeting"),
        ("qmd://meeting-2024-01.md", "January Meeting"),
        ("qmd://meetings/meeting-2024-01.md", "<!-- Context:"),
        (
            "qmd://External%20Podcast%2F2023%20April%20-%20Interview.md",
            "Podcast Episode",
        ),
        ("qmd://nonexistent.md", "Document not found"),
        // not form encoding: a plus is a plus
        ("qmd://a+b", "Document not found: a+b"),
    ] {
        let text = s.read(uri).await;
        assert!(text.contains(content), "{uri}: {text}");
    }
}

/// Vector search and reranking with the default models.
#[tokio::test(flavor = "multi_thread")]
#[ignore = "downloads ~1 GB of models to ~/.cache/qmd"]
async fn query_with_models() {
    let files = [
        ("readme.md", "# Project README\n\nThis is the main readme file for the project. It covers setup and usage."),
        ("api.md", "# API Documentation\n\nThis describes the REST API endpoints. Authentication uses Bearer tokens."),
        ("guide.md", "# User Guide\n\nStep by step instructions for getting started with the application."),
    ];
    let s = Server::start("docs", &json!({}), files).await;
    let embedded = s.engine.embed(&EmbedConfig::default()).await.unwrap();
    assert_eq!(embedded.errors, 0, "{}", embedded.summary);
    let query = |searches: Value, limit: usize, rerank: bool| {
        let args = json!({"searches": searches, "limit": limit, "rerank": rerank});
        async { hits(&s.tool("query", args).await) }
    };
    let vec = json!([{"type": "vec", "query": "project documentation"}]);
    assert!(!query(vec.clone(), 10, false).await.is_empty());
    assert!(query(vec, 2, false).await.len() <= 2);
    let lex = json!([{"type": "lex", "query": "API"}]);
    let reranked = query(lex, 10, true).await;
    assert!(reranked[0]["score"].as_f64().unwrap() > 0.0);
    let hybrid = json!([
        {"type": "lex", "query": "API"},
        {"type": "vec", "query": "how do I authenticate requests"}
    ]);
    assert!(!query(hybrid, 10, true).await.is_empty());
    s.engine.shutdown().await;
}
