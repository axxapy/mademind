# AGENTS.md

Two audiences: agents that want to **use** a mademind server (search someone's notes), and agents **working on this repo**. Full reference: [SPEC.md](SPEC.md).

## Using a mademind server

mademind serves a person's markdown notes on one port (default `http://localhost:8888`). Ask your user for the URL if it isn't local.

**Pick a way in:**

| You have      | Use                                                                                            |
| ------------- | ---------------------------------------------------------------------------------------------- |
| An MCP client | `POST /mcp` (Streamable HTTP), or the stdio wrapper `bun clients/mcp-stdio-proxy.ts <url>/mcp` |
| HTTP only     | `POST /query` to search, `GET /file?path=` to read                                             |
| pi            | `clients/pi-extension/mademind.ts` (`mademind_search`, `mademind_read`)                        |

**MCP tools:** `query` (search), `get` (read a file by path or `#docid`, optionally a line range), `multi_get` (glob or list), `status` (collections and index health).

**Search** — `POST /query` with JSON (the MCP `query` tool takes the same arguments):

```json
{
  "searches": [
    { "type": "lex", "query": "\"connection pool\" timeout -redis" },
    { "type": "vec", "query": "why do requests time out under load?" }
  ],
  "limit": 5,
  "rerank": false,
  "collections": ["notes"]
}
```

- `lex` = keywords (BM25: `"exact phrase"`, `-exclude`, prefix match), `vec` = meaning, `hyde` = write 50–100 words that look like the answer. Combine `lex` + `vec` for recall; the first sub-search weighs double.
- Keep `rerank: false` unless a fast search misses: reranking runs an LLM on CPU and can take minutes on a new query.
- Optional: `intent` (what you're after, steers snippets), `minScore`, `candidateLimit`.
- Response: `{"results": [{"docid", "file", "title", "score", "context", "line", "snippet"}]}`. `file` is `<collection>/<path>`.

**Read before you cite.** Results are pointers; read the file (`GET /file?path=<file>` with the hit's `file`, or the MCP `get` tool) and quote that, never the snippet. `/file` also takes absolute paths inside a collection; anything the collections don't index is 403. Hit paths can be normalised (`AGENT_MEMORY.md` comes back as `AGENT-MEMORY.md`); `/file` still finds the file and returns its real `<collection>/<path>` in the `x-mademind-file` header. To *edit* a note, use a real local path: the pi tool, `mademind get` and `mademind-auth.ts request` print one when this machine has the collection (`local_roots` in `~/.config/mademind/client.json`) — never guess one.

**Auth.** Requests from the server's own machine usually need nothing (address it by IP, `localhost` or its hostname; a 403 about `allowed_hosts` means the owner has to add the name you used). From elsewhere, sign each request (otherwise 401):

```
x-mademind-client:    <client id>
x-mademind-timestamp: <unix seconds>
x-mademind-signature: base64(Ed25519(key, "mademind-auth-v1\n<client id>\n<timestamp>\n<METHOD> <path?query>\n<sha256 hex of body>"))
```

Easiest: let the shipped clients do it — the `mademind` CLI signs every request (`mademind query …`, or raw: `mademind request POST /query '<json>'`); without the binary, `bun clients/mademind-auth.ts request POST /query '<json>'`. Key in `~/.config/mademind/<id>.key`, created by `mademind genkey`. The same signature can't be reused: the shipped clients vary each request, your own code has to when it sends two identical requests in the same second (append whitespace to the JSON body). `GET /healthz` and `GET /metrics` are always open.

The server may let you see only some collections. The others don't exist for you: naming one in `collections` is the same error (400) as a name that isn't there, and `status` lists what you have.

**Freshness.** The index follows the files: keyword search sees a saved note within ~3 s, semantic search within ~10 min. Don't try to trigger re-indexing.

## Working on this repo

Rust server (`src/`), TypeScript clients (`clients/`), packaging (`Dockerfile*`, `scripts/dist.sh`, `.github/workflows/`).

```sh
cargo test                           # builtin engine (compiles llama.cpp: cmake + C++ compiler)
cargo test --no-default-features     # external engine only
cargo clippy --all-targets -- -D warnings   # both feature sets, like CI
cargo fmt
bun test clients                     # TypeScript clients
```

Where things are:

| Path                     | What                                                                                         |
| ------------------------ | -------------------------------------------------------------------------------------------- |
| `src/main.rs`            | startup: config, engine, watcher thread, embed task, HTTP server, `healthcheck`, `--version` |
| `src/config.rs`          | `config.toml` schema, defaults, env overrides                                                |
| `src/http.rs`            | axum router, auth layer, request metrics                                                     |
| `src/auth.rs`            | signature verification, per-IP rules                                                         |
| `src/access.rs`          | which collections a request may see (decided in `auth.rs`)                                   |
| `src/host.rs`            | Host names accepted without a signature (DNS rebinding)                                      |
| `src/files.rs`           | `/file`                                                                                      |
| `src/scope.rs`           | which files a collection covers (same rules as the engine's indexer)                         |
| `src/engine/builtin.rs`  | rqmd in-process: query, update and embed threads, REST `/query`                              |
| `src/engine/worker.rs`   | a thread that owns an rqmd store and runs tasks on it                                        |
| `src/engine/mcp.rs`      | MCP handler (rmcp): instructions rebuilt from the live index, resources                      |
| `src/engine/scoped.rs`   | the index limited to those collections: the only way MCP and REST handlers reach the store   |
| `src/engine/tools.rs`    | the MCP tools: descriptions, schemas, results; the search behind REST `/query`               |
| `src/engine/external.rs` | qmd child process: supervisor, proxy, `update`/`embed` commands                              |
| `src/watcher.rs`         | inotify + debounce                                                                           |
| `src/tls.rs`             | outgoing HTTP client: rustls with bundled Mozilla roots                                      |
| `vendor/`                | the search engine crate `rqmd-core`, patched (see its README)                                |
| `clients/lib/auth.ts`    | the one client-side implementation of request signing                                        |

Things that bite:

- `config.reference.toml` must match `Config::default()` (a test checks); update both together. `config.example.toml` is the short starting point (also tested to parse).
- The pi extension inlines its own copy of the signing code (pi loads one file) — keep it in sync with `clients/lib/auth.ts` and `src/auth.rs`. How requests are made unique (`make_unique` in `src/client.rs`, `makeUnique` in `clients/lib/auth.ts`, `signedFetch` in the extension) must keep working with released servers and with qmd behind them.
- Whatever answers with notes, or with anything about them (names, counts, contexts, suggestions, error texts), must respect the request's `Access`. New tools get a `ScopedStore`, never the store itself; `src/engine/access_tests.rs` checks each of them.
- The search engine is vendored: `vendor/rqmd-core`, a patched copy of 0.2.1. Read [vendor/README.md](vendor/README.md) before touching it and list every local change there. Its tests: `RQMD_SKIP_LLM_TESTS=1 cargo test -p rqmd-core` (without the variable they download ~1 GB of models to `~/.cache/qmd`).
- Clients know the builtin engine's tools and answers by the letter: `src/engine/wire_tests.rs` compares them with recorded ones (`testdata/wire.json`). Change that file only for a change clients are meant to see. The same file has an ignored test with real models: `cargo test query_with_models -- --ignored`.
- Code taken from other projects keeps its notice: list it in `THIRD-PARTY-LICENSES`, which ships next to `LICENSE`.
- `llama-cpp-2`/`-sys-2` are pinned exactly in `vendor/rqmd-core/Cargo.toml`: their API changes in patch releases. Bump both together, by hand.
- Commits are small and logical (one concern each); docs are markdown without hard line wraps.
