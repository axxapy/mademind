//! Builtin engine: rqmd (rqmd-core + rqmd-mcp) linked into this binary.
//!
//! Three handles on the same SQLite index (WAL):
//!   * the query side — rqmd-mcp's `QmdMcpServer`, which moves its store onto
//!     its own worker thread; serves /mcp, /query, /search, /health.
//!   * two writers, each on a thread with its own runtime, which keeps blocking
//!     SQLite and llama.cpp work off the HTTP runtime: "indexer" runs updates,
//!     "embedder" embeddings. An embed run can take half an hour, and updates
//!     must not wait for it. They can overlap because rqmd holds SQLite's
//!     write lock for single statements only, never across a model call, and
//!     the busy timeout covers those. Vectors are stored by content hash, so a
//!     note that changes or disappears while it is being embedded leaves
//!     unused vectors behind at worst (as any later edit does), never wrong
//!     ones; content already gone when its batch starts is skipped.
//!
//! rqmd-mcp keeps its axum router private, so `router()` rebuilds the same
//! surface from its public pieces (mirrors rqmd-mcp 0.2.1 `http.rs`, MIT).

use std::sync::{mpsc, Arc};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Context;
use axum::body::Bytes;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use rmcp::transport::streamable_http_server::session::local::LocalSessionManager;
use rmcp::transport::streamable_http_server::{StreamableHttpServerConfig, StreamableHttpService};
use rqmd_core::{RqmdStore, RqmdStoreOptions, StoreOpsEmbedOptions, UpdateOptions};
use rqmd_mcp::QmdMcpServer;
use serde_json::{json, Value};
use tokio::sync::oneshot;

use super::mcp::{Instructions, McpServer};
use super::EmbedStats;
use crate::config::{Config, EmbedConfig, EngineConfig};

/// How long a writer waits on a locked database before SQLITE_BUSY.
const BUSY_TIMEOUT: Duration = Duration::from_secs(30);

type Task = Box<dyn FnOnce(&mut RqmdStore, &tokio::runtime::Runtime) + Send>;

/// A thread that owns a store and runs tasks on it one at a time, until the
/// engine is dropped. After each task it refreshes the MCP instructions.
struct Writer(mpsc::Sender<Task>);

impl Writer {
    fn spawn(
        name: &str,
        mut store: RqmdStore,
        instructions: Instructions,
    ) -> anyhow::Result<Writer> {
        let rt = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()?;
        let (tx, rx) = mpsc::channel::<Task>();
        thread::Builder::new()
            .name(name.into())
            .spawn(move || {
                while let Ok(task) = rx.recv() {
                    task(&mut store, &rt);
                    instructions.refresh(&store);
                }
                rt.block_on(store.close());
            })
            .with_context(|| format!("spawning {name} thread"))?;
        Ok(Writer(tx))
    }

    async fn run<T: Send + 'static>(
        &self,
        f: impl FnOnce(&mut RqmdStore, &tokio::runtime::Runtime) -> T + Send + 'static,
    ) -> anyhow::Result<T> {
        let (tx, rx) = oneshot::channel();
        let task: Task = Box::new(move |store, rt| {
            let _ = tx.send(f(store, rt));
        });
        self.0.send(task).ok().context("indexer thread gone")?;
        rx.await.context("indexer thread gone")
    }
}

pub struct Builtin {
    indexer: Writer,
    embedder: Writer,
    server: QmdMcpServer,
    instructions: Instructions,
    started: Instant,
}

/// rqmd's tuning knobs, settable as MADEMIND_<name> (passed on as RQMD_<name>).
const RQMD_PASSTHROUGH: &[&str] = &[
    "EMBED_MODEL",
    "GENERATE_MODEL",
    "RERANK_MODEL",
    "FORCE_CPU",
    "LLAMA_GPU",
    "EMBED_PARALLELISM",
    "RERANK_PARALLELISM",
    "EMBED_CONTEXT_SIZE",
    "RERANK_CONTEXT_SIZE",
    "EXPAND_CONTEXT_SIZE",
    "EXPAND_USER_MESSAGE_PREFIX",
    "EXPAND_SYSTEM_MESSAGE",
    "EXPAND_FALLBACK_HYDE_TEMPLATE",
    "EXPAND_TEMP",
    "EXPAND_TOP_K",
    "EXPAND_TOP_P",
];

/// Translate mademind's settings into the environment rqmd and llama.cpp
/// read. Must run before any thread starts (set_var is not thread-safe).
pub fn export_env(cfg: &mut EngineConfig) {
    let cache = cfg.cache_dir();
    // Pin it: cache_dir() defaults to $XDG_CACHE_HOME/mademind, and
    // XDG_CACHE_HOME is about to become the cache dir itself, so a later call
    // (db_path) would land one level deeper, in <cache>/mademind.
    cfg.cache_dir = cache.to_string_lossy().into_owned();
    std::env::set_var("RQMD_CACHE_DIR", &cache);
    // rqmd keeps downloaded models in $XDG_CACHE_HOME/qmd/models (it ignores
    // RQMD_CACHE_DIR for them); point that into the cache dir too, so the
    // index and models live together (and in the Docker volume).
    std::env::set_var("XDG_CACHE_HOME", &cache);
    // 0 = llama.cpp's default; rqmd reads it the same way.
    std::env::set_var("RQMD_THREADS", cfg.threads.to_string());
    for name in RQMD_PASSTHROUGH {
        if let Some(v) = std::env::var_os(format!("MADEMIND_{name}")) {
            std::env::set_var(format!("RQMD_{name}"), v);
        }
    }
}

fn open_store(opts: RqmdStoreOptions) -> anyhow::Result<RqmdStore> {
    let store = RqmdStore::open(opts).context("opening rqmd index")?;
    store
        .internal()
        .with_connection(|c| c.busy_timeout(BUSY_TIMEOUT))
        .context("setting busy timeout")?;
    Ok(store)
}

impl Builtin {
    pub fn open(cfg: &Config) -> anyhow::Result<Builtin> {
        let db_path = cfg.engine.db_path();
        if let Some(dir) = db_path.parent() {
            std::fs::create_dir_all(dir).with_context(|| format!("creating {}", dir.display()))?;
        }
        // Collections come inline from config.toml; opening a store syncs them
        // into the index (added, changed and removed collections alike).
        let index: rqmd_core::ConfigData =
            serde_json::from_value(cfg.index_json()).context("collections config")?;
        eprintln!(
            "mademind: builtin engine: index {db_path:?}, collections: {}",
            cfg.collections
                .keys()
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        );
        let opts = RqmdStoreOptions {
            db_path,
            config_path: None,
            config: Some(index),
        };
        // Query side first: opening syncs the collections file into the DB.
        let server = QmdMcpServer::new(open_store(opts.clone())?);
        let writer = open_store(opts.clone())?;
        let instructions = Instructions::new(&server);
        instructions.refresh(&writer);
        Ok(Builtin {
            indexer: Writer::spawn("indexer", writer, instructions.clone())?,
            embedder: Writer::spawn("embedder", open_store(opts)?, instructions.clone())?,
            server,
            instructions,
            started: Instant::now(),
        })
    }

    pub fn router(&self) -> Router {
        let server = McpServer::new(self.server.clone(), self.instructions.clone());
        // Host validation is off: requests reach this router only through the
        // auth layer, and LAN clients send their own Host (rmcp's default
        // allows loopback names only). Stateless: every tool is a plain
        // request/response, and sessions only added an idle expiry (5 min in
        // rmcp) that clients like the stdio proxy cannot recover from.
        let mcp = StreamableHttpService::new(
            move || Ok(server.clone()),
            Arc::new(LocalSessionManager::default()),
            StreamableHttpServerConfig::default()
                .with_legacy_session_mode(false)
                .with_json_response(true)
                .disable_allowed_hosts(),
        );
        let handle = self.server.handle();
        let query = move |body: Bytes| {
            let handle = handle.clone();
            async move {
                let params: Value = match serde_json::from_slice(&body) {
                    Ok(v) => v,
                    Err(_) => return error_json(StatusCode::BAD_REQUEST, "Invalid JSON body"),
                };
                if !params.get("searches").map(Value::is_array).unwrap_or(false) {
                    return error_json(
                        StatusCode::BAD_REQUEST,
                        "Missing required field: searches (array)",
                    );
                }
                // The args type is rqmd-mcp's (unnameable here); inferred from run_query.
                let args = match serde_json::from_value(params) {
                    Ok(a) => a,
                    Err(e) => {
                        return error_json(
                            StatusCode::BAD_REQUEST,
                            &format!("Invalid request: {e}"),
                        )
                    }
                };
                match handle.run_query(args).await {
                    Ok(items) => Json(json!({ "results": items })).into_response(),
                    Err(e) => error_json(StatusCode::INTERNAL_SERVER_ERROR, &e.message),
                }
            }
        };
        let started = self.started;
        Router::new()
            .route(
                "/health",
                get(move || async move {
                    Json(json!({ "status": "ok", "uptime": started.elapsed().as_secs() }))
                }),
            )
            .route("/query", post(query.clone()))
            .route("/search", post(query))
            .nest_service("/mcp", mcp)
            .fallback(|| async { (StatusCode::NOT_FOUND, "Not Found") })
    }

    pub async fn update(&self) -> anyhow::Result<String> {
        let r = self
            .indexer
            .run(|store, rt| rt.block_on(store.update(UpdateOptions::default())))
            .await??;
        Ok(format!(
            "{} collection(s): {} new, {} updated, {} unchanged, {} removed; {} need embedding",
            r.collections, r.indexed, r.updated, r.unchanged, r.removed, r.needs_embedding
        ))
    }

    pub async fn embed(&self, cfg: &EmbedConfig) -> anyhow::Result<EmbedStats> {
        let base = StoreOpsEmbedOptions {
            force: cfg.force,
            max_docs_per_batch: cfg.max_docs_per_batch.map(|n| n as usize),
            max_batch_bytes: cfg.max_batch_mb.map(|mb| mb as usize * 1024 * 1024),
            ..Default::default()
        };
        // rqmd embeds one collection or all of them per call.
        let opts = if cfg.collections.is_empty() {
            vec![base]
        } else {
            cfg.collections
                .iter()
                .map(|c| StoreOpsEmbedOptions {
                    collection: Some(c.clone()),
                    ..base.clone()
                })
                .collect()
        };
        self.embedder
            .run(move |store, rt| {
                let (mut chunks, mut docs, mut errors) = (0, 0, 0);
                for o in opts {
                    let r = rt.block_on(store.embed(o))?;
                    chunks += r.chunks_embedded as u64;
                    docs += r.docs_processed as u64;
                    errors += r.errors as u64;
                }
                Ok(EmbedStats {
                    chunks: Some(chunks),
                    docs: Some(docs),
                    errors,
                    summary: format!(
                        "{chunks} chunk(s) from {docs} document(s), {errors} error(s)"
                    ),
                })
            })
            .await?
    }

    /// Tear down the query side's LLM workers.
    pub async fn shutdown(&self) {
        self.server.shutdown().await;
    }
}

fn error_json(status: StatusCode, msg: &str) -> Response {
    (status, Json(json!({ "error": msg }))).into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::CollectionConfig;
    use axum::body::Body;
    use axum::http::Request;
    use std::path::PathBuf;
    use tower::ServiceExt;

    fn tmpdir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("mademind-builtin-{}-{}", tag, std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// Index two notes, then find one through /query with a keyword search
    /// (BM25 only: no models needed).
    #[tokio::test(flavor = "multi_thread")]
    async fn update_then_query_finds_note() {
        let d = tmpdir("query");
        let notes = d.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        std::fs::write(
            notes.join("a.md"),
            "# Sourdough\n\nFeed the starter twice a day.\n",
        )
        .unwrap();
        std::fs::write(notes.join("b.md"), "# Bikes\n\nChain lube every 300 km.\n").unwrap();
        let mut cfg = Config::default();
        cfg.engine.db = d.join("index.sqlite").to_string_lossy().into();
        cfg.collections.insert(
            "notes".into(),
            CollectionConfig {
                path: notes.to_string_lossy().into(),
                ..CollectionConfig::default()
            },
        );
        let engine = Builtin::open(&cfg).unwrap();
        let summary = engine.update().await.unwrap();
        assert!(summary.contains("2 new"), "{summary}");

        let body = r#"{"searches":[{"type":"lex","query":"starter"}],"limit":5,"rerank":false}"#;
        let resp = engine
            .router()
            .oneshot(
                Request::post("/query")
                    .header("content-type", "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let v: Value = serde_json::from_slice(&bytes).unwrap();
        let results = v["results"].as_array().unwrap();
        assert_eq!(results.len(), 1, "{v}");
        assert!(
            results[0]["file"].as_str().unwrap().ends_with("a.md"),
            "{v}"
        );

        // A new MCP session sees the index as it is now, not as it was at
        // startup (0 documents).
        let init = r#"{"jsonrpc":"2.0","id":0,"method":"initialize","params":{"protocolVersion":"2025-03-26","capabilities":{},"clientInfo":{"name":"t","version":"1"}}}"#;
        let resp = engine
            .router()
            .oneshot(
                Request::post("/mcp")
                    .header("host", "localhost")
                    .header("content-type", "application/json")
                    .header("accept", "application/json, text/event-stream")
                    .body(Body::from(init))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(resp.status(), 200);
        let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
            .await
            .unwrap();
        let text = String::from_utf8_lossy(&bytes);
        assert!(text.contains("over 2 markdown documents"), "{text}");
        assert!(!text.contains("rqmd embed"), "{text}");

        // Missing searches -> 400, same as qmd.
        let resp = engine
            .router()
            .oneshot(Request::post("/query").body(Body::from("{}")).unwrap())
            .await
            .unwrap();
        assert_eq!(resp.status(), 400);

        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&d);
    }

    /// `/file` and the indexer must agree on what belongs to a collection.
    #[cfg(unix)]
    #[tokio::test(flavor = "multi_thread")]
    async fn file_serves_exactly_what_is_indexed() {
        use std::collections::BTreeSet;
        use std::os::unix::fs::symlink;
        let d = tmpdir("same-set");
        let notes = d.join("notes");
        let outside = d.join("outside");
        let files = [
            "top.md",
            "UPPER_case Name.md",
            "wait...what.md",
            "one___two.md",
            "Заметки/день 1.md",
            "sub/deep/er/x.txt",
            "sub/a_b/c.md",
            "sub/a-b/d.md",
            "sub/build.md",
            "sub/data.json",
            "sub/LOUD.MD",
            ".env",
            ".hidden.md",
            ".git/HEAD.md",
            "sub/.obsidian/w.md",
            "node_modules/p/README.md",
            "sub/vendor/v.md",
            "dist/d.md",
            "build/b.md",
            "drafts/one.md",
            "sub/drafts/two.md",
            "sub/z.tmp.md",
            "logs-2025-01-02/raw.txt",
            "logs-2025-01-02/kept.md",
        ];
        for (dir, f) in files
            .iter()
            .map(|f| (&notes, *f))
            .chain([(&outside, "secret.md")])
        {
            let p = dir.join(f);
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(&p, format!("# {f}\n\ntext\n")).unwrap();
        }
        symlink(outside.join("secret.md"), notes.join("link.md")).unwrap();
        symlink(&outside, notes.join("linkdir")).unwrap();
        symlink(notes.join("top.md"), notes.join("inside.md")).unwrap();
        // the root may be a symlink itself
        symlink(&notes, d.join("root")).unwrap();

        let mut cfg = Config::default();
        cfg.engine.db = d.join("index.sqlite").to_string_lossy().into();
        cfg.collections.insert(
            "notes".into(),
            CollectionConfig {
                path: d.join("root").to_string_lossy().into(),
                pattern: "**/*.{md,txt}".into(),
                ignore: vec![
                    "/drafts/".into(),
                    "*.tmp.md".into(),
                    "**/*-20[0-9][0-9]-*/**/*.txt".into(),
                ],
                ..CollectionConfig::default()
            },
        );
        let scopes = cfg.scopes(crate::config::EngineKind::Builtin).unwrap();
        let engine = Builtin::open(&cfg).unwrap();
        engine.update().await.unwrap();
        let store = open_store(RqmdStoreOptions {
            db_path: cfg.engine.db_path(),
            config_path: None,
            config: None,
        })
        .unwrap();
        let indexed: BTreeSet<String> = store.internal().with_connection(|c| {
            c.prepare("SELECT path FROM documents WHERE active = 1")
                .unwrap()
                .query_map([], |r| r.get(0))
                .unwrap()
                .collect::<Result<_, _>>()
                .unwrap()
        });

        let serve = |p: &str| crate::files::handle_file(Some(&format!("path={p}")), &scopes);
        let served: BTreeSet<String> = files
            .iter()
            .chain(&["link.md", "linkdir/secret.md", "inside.md"])
            .filter(|f| serve(&format!("{}/root/{f}", d.display())).status() == 200)
            .map(|f| rqmd_core::store::docid::handelize(f).unwrap())
            .collect();
        assert_eq!(served, indexed);
        assert_eq!(indexed.len(), 11, "{indexed:?}");
        // and every path a search can return is readable as it is
        for hit in &indexed {
            assert_eq!(serve(&format!("notes/{hit}")).status(), 200, "{hit}");
        }
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&d);
    }

    fn notes_config(d: &std::path::Path, notes: &std::path::Path) -> Config {
        let mut cfg = Config::default();
        cfg.engine.db = d.join("index.sqlite").to_string_lossy().into();
        cfg.collections.insert(
            "notes".into(),
            CollectionConfig {
                path: notes.to_string_lossy().into(),
                ..CollectionConfig::default()
            },
        );
        cfg
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn updates_do_not_wait_for_an_embed_run() {
        let d = tmpdir("two-writers");
        let engine = Builtin::open(&notes_config(&d, &d)).unwrap();
        let (release, blocked) = mpsc::channel::<()>();
        std::fs::write(d.join("a.md"), "# A\n\ntext\n").unwrap();
        let embed = engine.embedder.run(move |_, _| blocked.recv().is_ok());
        let update = async {
            let r = tokio::time::timeout(Duration::from_secs(5), engine.update()).await;
            release.send(()).unwrap();
            r.expect("update must not wait").unwrap()
        };
        let (embedded, summary) = tokio::join!(embed, update);
        assert!(embedded.unwrap());
        assert!(summary.contains("1 new"), "{summary}");
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&d);
    }

    /// An embedding model that takes its time and knows three dimensions.
    struct SlowLlm;

    #[async_trait::async_trait]
    impl rqmd_core::Llm for SlowLlm {
        async fn embed(
            &self,
            text: &str,
            _: rqmd_core::llm::types::EmbedOptions,
        ) -> rqmd_core::llm::Result<Option<rqmd_core::llm::types::EmbeddingResult>> {
            Ok(Some(rqmd_core::llm::types::EmbeddingResult {
                embedding: vec![1.0, text.len() as f32, 0.5],
                model: "slow".into(),
            }))
        }
        async fn embed_batch(
            &self,
            texts: &[String],
            opts: rqmd_core::llm::types::EmbedOptions,
        ) -> rqmd_core::llm::Result<Vec<Option<rqmd_core::llm::types::EmbeddingResult>>> {
            tokio::time::sleep(Duration::from_millis(25)).await;
            let mut out = vec![];
            for t in texts {
                out.push(self.embed(t, opts.clone()).await?);
            }
            Ok(out)
        }
        async fn tokenize(&self, text: &str) -> rqmd_core::llm::Result<Vec<rqmd_core::LlamaToken>> {
            Ok(text
                .chars()
                .map(|c| rqmd_core::LlamaToken(c as i32))
                .collect())
        }
        async fn detokenize(
            &self,
            tokens: &[rqmd_core::LlamaToken],
        ) -> rqmd_core::llm::Result<String> {
            Ok(tokens
                .iter()
                .filter_map(|t| char::from_u32(t.0 as u32))
                .collect())
        }
        async fn generate(
            &self,
            _: &str,
            _: rqmd_core::llm::types::GenerateOptions,
        ) -> rqmd_core::llm::Result<Option<rqmd_core::llm::types::GenerateResult>> {
            unimplemented!()
        }
        async fn model_exists(
            &self,
            _: &str,
        ) -> rqmd_core::llm::Result<rqmd_core::llm::types::ModelInfo> {
            unimplemented!()
        }
        async fn expand_query(
            &self,
            _: &str,
            _: rqmd_core::llm::types::ExpandQueryOptions,
        ) -> rqmd_core::llm::Result<Vec<rqmd_core::llm::types::Queryable>> {
            unimplemented!()
        }
        async fn rerank(
            &self,
            _: &str,
            _: &[rqmd_core::llm::types::RerankDocument],
            _: rqmd_core::llm::types::RerankOptions,
        ) -> rqmd_core::llm::Result<rqmd_core::llm::types::RerankResult> {
            unimplemented!()
        }
        async fn dispose(&self) {}
    }

    /// Notes change, appear and disappear while rqmd embeds them on another
    /// connection: every update succeeds, and the index ends up complete.
    #[tokio::test(flavor = "multi_thread")]
    async fn notes_change_while_they_are_embedded() {
        let d = tmpdir("embed-race");
        let notes = d.join("notes");
        std::fs::create_dir_all(&notes).unwrap();
        let write = |i: usize, text: &str| {
            let body = format!("# Note {i}\n\n{text} {i}\n");
            std::fs::write(notes.join(format!("n{i:03}.md")), body).unwrap();
        };
        (0..60).for_each(|i| write(i, "first"));
        let cfg = notes_config(&d, &notes);
        let engine = Builtin::open(&cfg).unwrap();
        engine.update().await.unwrap();

        let db = cfg.engine.db_path();
        let embed_all = move |_: &mut RqmdStore, rt: &tokio::runtime::Runtime| {
            let mut store = rqmd_core::Store::open(&db).unwrap();
            store
                .with_connection(|c| c.busy_timeout(BUSY_TIMEOUT))
                .unwrap();
            let opts = StoreOpsEmbedOptions {
                max_docs_per_batch: Some(3),
                ..Default::default()
            };
            rt.block_on(rqmd_core::store_ops::generate_embeddings(
                &mut store,
                Arc::new(SlowLlm),
                opts,
            ))
            .unwrap()
        };
        let embedding = engine.embedder.run(embed_all.clone());
        tokio::pin!(embedding);
        let mut overlapped = 0;
        let first = loop {
            tokio::select! {
                biased;
                r = &mut embedding => break r.unwrap(),
                // the last notes are embedded last: change those in between
                _ = tokio::time::sleep(Duration::from_millis(20)) => {
                    let i = overlapped;
                    write(59 - i % 20, &format!("changed {i}"));
                    let _ = std::fs::remove_file(notes.join(format!("n{:03}.md", 39 - i % 20)));
                    write(100 + i, "new");
                    engine.update().await.unwrap();
                    overlapped += 1;
                }
            }
        };
        assert_eq!(first.errors, 0, "{:?}", first.failures);
        assert!(overlapped >= 5, "only {overlapped} updates during the run");

        // The next run picks up what the first one couldn't know about.
        engine.update().await.unwrap();
        assert_eq!(engine.embedder.run(embed_all).await.unwrap().errors, 0);
        let on_disk = std::fs::read_dir(&notes).unwrap().count() as i64;
        let count = |sql: &'static str| {
            engine.indexer.run(move |store, _| {
                let one = |c: &rqmd_core::db::Connection| c.query_row(sql, [], |r| r.get(0));
                store.internal().with_connection(one).unwrap()
            })
        };
        let docs: i64 = count("SELECT count(*) FROM documents WHERE active = 1")
            .await
            .unwrap();
        assert_eq!(docs, on_disk);
        let embedded: i64 = count(
            "SELECT count(DISTINCT d.id) FROM documents d JOIN content_vectors v ON v.hash = d.hash
             JOIN vectors_vec x ON x.hash_seq = v.hash || '_' || v.seq WHERE d.active = 1",
        )
        .await
        .unwrap();
        assert_eq!(embedded, on_disk);
        let half_written: i64 = count(
            "SELECT (SELECT count(*) FROM content_vectors) - (SELECT count(*) FROM vectors_vec)",
        )
        .await
        .unwrap();
        assert_eq!(half_written, 0);
        let intact: i64 =
            count("SELECT count(*) FROM pragma_integrity_check WHERE integrity_check = 'ok'")
                .await
                .unwrap();
        assert_eq!(intact, 1);
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&d);
    }

    /// Clients that talk to /mcp directly get the same `query` as those behind
    /// the stdio proxy: no reranking unless asked, and described that way.
    #[tokio::test(flavor = "multi_thread")]
    async fn mcp_query_does_not_rerank_by_default() {
        let d = tmpdir("mcp");
        std::fs::write(d.join("a.md"), "# Sourdough\n\nFeed the starter.\n").unwrap();
        let engine = Builtin::open(&notes_config(&d, &d)).unwrap();
        engine.update().await.unwrap();
        let rpc = |method: &str, params: Value| {
            let msg = json!({"jsonrpc": "2.0", "id": 1, "method": method, "params": params});
            let req = Request::post("/mcp")
                .header("host", "localhost")
                .header("content-type", "application/json")
                .header("accept", "application/json, text/event-stream")
                .body(Body::from(msg.to_string()))
                .unwrap();
            let call = engine.router().oneshot(req);
            async {
                let resp = call.await.unwrap();
                let bytes = axum::body::to_bytes(resp.into_body(), 1 << 20)
                    .await
                    .unwrap();
                serde_json::from_slice::<Value>(&bytes).unwrap()["result"].take()
            }
        };
        let tools = rpc("tools/list", json!({})).await;
        let query = &tools["tools"][0];
        assert_eq!(query["name"], "query");
        let described = query["description"].as_str().unwrap();
        assert_eq!(described.matches("my notes").count(), 1);
        let rerank = &query["inputSchema"]["properties"]["rerank"];
        assert_eq!(rerank["default"], false);
        assert!(rerank["description"]
            .as_str()
            .unwrap()
            .contains("default: false"));

        // Reranking would need a model; without one this only works when it is
        // off.
        let search = json!({"searches": [{"type": "lex", "query": "starter"}]});
        let call = rpc("tools/call", json!({"name": "query", "arguments": search}));
        let found = tokio::time::timeout(Duration::from_secs(10), call)
            .await
            .expect("no model involved");
        let hits = found["structuredContent"]["results"].as_array().unwrap();
        assert_eq!(hits.len(), 1, "{found}");
        engine.shutdown().await;
        let _ = std::fs::remove_dir_all(&d);
    }
}
