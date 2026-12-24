# mademind — specification

What mademind does, precisely. For a quick start see [README.md](README.md); for agents, [AGENTS.md](AGENTS.md). Version 0.3.0.

## 1. Overview

mademind is a single binary that indexes collections of markdown files and serves search and file reads to AI agents over one HTTP port.

```
agent ──HTTP :8888──► mademind
                       ├─ auth layer (per-source-IP rules, Ed25519 signatures)
                       ├─ GET /healthz, GET /metrics, GET /file
                       └─ engine: /mcp, /query, /search, /health
                            builtin: rqmd in-process
                            external: qmd child on loopback, reverse-proxied
          watcher (inotify) ──► engine update   (debounced, ~2 s)
          embed task        ──► engine embed    (every 10 min)
```

Notes are only ever read. The index and models live in a cache directory.

## 2. Engines

`[engine] kind` selects one; unknown values abort startup.

### 2.1 builtin (default)

rqmd's search engine (`rqmd-core` 0.2.1, a patched copy in `vendor/`) linked into the binary (cargo feature `builtin-engine`, on by default).

- **Query side:** one store handle on a thread of its own (`queries`) runs every MCP tool call, resource read and REST search, one at a time and in order: while a query waits for the LLM (`rerank`, or loading a model), the others wait too. A request whose client hangs up before its turn is skipped. `/health`, `/file`, `/healthz` and `/metrics` don't. The MCP server is built on rmcp; its tools and their answers are qmd's (ported by way of rqmd-mcp), and `src/engine/testdata/wire.json` records them. rmcp's Host-header check is disabled; the auth layer is the access control.
- **Write side:** two threads with a store handle and a runtime of their own: `indexer` runs updates, `embedder` embed runs, so that notes stay searchable by keyword during a long embed run. rqmd holds SQLite's write lock only for single statements, never during a model call. Vectors are stored by content hash: a note that changes while it is being embedded is picked up by the next run.
- All handles open the same SQLite index (WAL) with a 30 s busy timeout.
- Collections are passed inline from `config.toml`; opening a store syncs them into the index (added, changed and removed collections).
- Search runs each sub-query once over all the collections in question and gives one ranked list, which the fusion then combines. Collections are applied before the limit, so the hits of a small one aren't lost behind better ones elsewhere. (BM25's word statistics still come from the whole index.)
- Settings reach rqmd and llama.cpp through environment variables set at startup, before any thread exists (§5.3).

### 2.2 external

A separate qmd binary (the original Bun qmd, `@tobilu/qmd`).

- mademind writes the collections as qmd's `index.yml` (JSON, which qmd's YAML parser reads) into a private temp directory and sets `QMD_CONFIG_DIR` for all children.
- **Supervisor:** spawns `<bin> mcp --http --host <host> --port <port>` on loopback, probes TCP readiness (warns after 120 s), and respawns `retry_seconds` after the child exits. Not spawned when `[external] upstream` is set (proxy-only) or `bin` is empty.
- **Proxy:** every request the server doesn't answer itself goes to the upstream with method, path, query, headers and body intact (hop-by-hop headers and `Host` dropped). Responses stream back. `[http] timeout_secs` bounds each request; upstream errors and timeouts are 502 `upstream: <error>`.
- **update / embed:** `<bin> update` and `<bin> embed [-f] [-c <collection>]… [--max-docs-per-batch N] [--max-batch-mb N] [--timeout N]` as child processes.

It can't limit clients to some collections (§6.4).

Known gap: readiness only checks that the port accepts connections, so another process already on that port is mistaken for the child.

## 3. Indexing

- **Watcher:** watches every collection path recursively. These arm a debounce: a file that some collection indexes (its `pattern`, `ignore` and the built-in excludes, as for `/file`, §4.2) is created, changed, renamed or removed, or one with an extension from `[watcher] extensions` (an addition, case-insensitive) that isn't in an excluded directory; a directory that can hold such files appears, is renamed, moved or removed; the system reports that events were lost, or a watch error. After `debounce_ms` without further events, one update runs. Events during an update queue up and trigger the next one. One update also runs at startup. A collection path that is missing, or is replaced by another directory, is noticed within 5 s and then watched and indexed.
- **Rescan:** with `[watcher] rescan_minutes` > 0, an update also runs on that timer, for mounts that deliver no file events (Docker/Podman on macOS). Updates never overlap.
- **Embed:** after `boot_delay_seconds`, then every `interval_minutes` (at least 1), embeds documents that need it (incremental; `force = true` re-embeds everything). `collections` limits it; empty means all. After a run that failed or left chunks unembedded, the pause doubles with every further one, up to 2 h (or `interval_minutes` if that is longer), and returns to normal after a clean run.
- **Freshness:** keyword search follows a save within roughly debounce + update time; semantic search within one embed interval.

## 4. HTTP API

Listens on `0.0.0.0:<port>`. Every request except `/healthz` and `/metrics` passes the auth layer (§6) first.

| Method, path             | Served by | Response                                                                      |
| ------------------------ | --------- | ----------------------------------------------------------------------------- |
| `GET /healthz`           | mademind  | `200 ok`. Open.                                                               |
| `GET /metrics`           | mademind  | Prometheus text format (§7). Open.                                            |
| `GET /file?path=<p>`     | mademind  | The file as `text/plain; charset=utf-8` (§4.2)                                |
| `POST /query`, `/search` | engine    | Search (§4.1)                                                                 |
| `GET /health`            | engine    | `{"status":"ok","uptime":<s>}`                                                |
| `/mcp`                   | engine    | MCP Streamable HTTP (builtin: stateless, JSON responses; external: qmd's sessions). Tools: `query`, `get`, `multi_get`, `status`. |

### 4.1 Search

Request (`POST /query`; the MCP `query` tool takes the same fields):

| Field                        | Type                        | Meaning                                                                                                                                 |
| ---------------------------- | --------------------------- | --------------------------------------------------------------------------------------------------------------------------------------- |
| `searches`                   | `[{type, query}]`, required | `lex` (BM25: prefix match, `"phrase"`, `-exclude`), `vec` (semantic), `hyde` (hypothetical answer). The first sub-search weighs double. |
| `limit`                      | number                      | Max results                                                                                                                             |
| `collections`                | `[string]`                  | Search these; left out or empty: those with `include_by_default`                                                                        |
| `rerank`                     | bool, default true          | LLM query expansion + rerank on CPU; can take minutes on a new query. The builtin engine's MCP `query` tool defaults to false.          |
| `intent`                     | string                      | What the caller is after; steers snippets                                                                                               |
| `minScore`, `candidateLimit` | number                      | Score floor; candidates before fusion                                                                                                   |

Response: `{"results": [{"docid", "file", "title", "score", "context", "line", "snippet"}]}`, where `file` is `<collection>/<path>`, `line` is the 1-indexed line of the best match, and `context` is the collection context that applies. Errors: 400 `{"error": …}` for invalid JSON, a missing `searches` array or an unknown collection (then there are no results from the others either), 500 for engine failures.

### 4.2 Files

`path` (percent-decoded, `+` = space) is one of:

- an absolute path equal to, or below, a collection root (equal when the collection is a single file);
- a search hit's path: `<collection>/<rel>` or `qmd://<collection>/<rel>`. The engine normalises the paths it returns (e.g. `AGENT_MEMORY.md` → `AGENT-MEMORY.md`); when such a path doesn't exist literally, the builtin engine maps it back to the file on disk.

`/file` serves only what the collection indexes: files matching its `pattern`, not matching its `ignore`, not below a dot directory, `node_modules`, `vendor`, `dist` or `build`, not dot files, and not symlinks (the indexer follows none; the collection root itself may be one). Everything else — also anything with a `..` component, outside every collection, or in a collection that is unknown or not allowed (§6.4) — is 403, whether or not it exists. Missing `path` is 400, a missing file 404, files over 2 MiB 413. A served file comes with `x-mademind-file: <collection>/<rel>`: its real path inside the collection (percent-encoded), since hit paths may be normalised.

## 5. Configuration

One TOML file: `$MADEMIND_CONFIG`, default `/config/config.toml`. Every key has a default. `serve` exits on a missing file, invalid TOML, an unknown key, an invalid glob pattern, or an environment override or auth network it can't parse (§9); only `healthcheck`, which needs no more than the port, falls back to the defaults. `config.example.toml` is the short starting point (collections, engine, auth); `config.reference.toml` lists every key with its default and is kept equal to the defaults by a test.

### 5.1 Sections

| Section                | Keys                                                                                                                                                                  |
| ---------------------- | --------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `[collections.<name>]` | `path`, `pattern` (`**/*.md`), `ignore` (gitignore patterns; external: qmd's globs), `context` (path prefix → description), `include_by_default` (true)                                      |
| `[engine]`             | `kind` (`builtin`), `context` (applies to all collections), `cache_dir`, `db`, `threads` (4)                                                                          |
| `[engine.models]`      | `embed`, `rerank`, `generate`: `hf:<org>/<repo>/<file>.gguf` or a local path; empty = engine default                                                                  |
| `[external]`           | `bin` (`/usr/local/bin/qmd`), `host` (`127.0.0.1`), `port` (8181), `retry_seconds` (5), `upstream` (empty)                                                            |
| `[http]`               | `port` (8888), `timeout_secs` (600, external proxy only), `allowed_hosts` (`[]`, §6.3)                                                                                                              |
| `[watcher]`            | `debounce_ms` (2000), `extensions` (`[]`, in addition to what the collections index), `rescan_minutes` (0)                                                                                        |
| `[embed]`              | `enabled` (true), `interval_minutes` (10), `boot_delay_seconds` (60), `force`, `collections`, `max_docs_per_batch`, `max_batch_mb`, `timeout_minutes` (external only) |
| `[auth]`               | `clients` (`[{id, public_key, collections}]`), `rules` (`[{ips, required, collections, clients}]`), `tolerance_secs` (300)                                            |

`cache_dir` defaults to `$XDG_CACHE_HOME/mademind`, else `~/.cache/mademind`; `db` to `<cache_dir>/index.sqlite`. Downloaded models go to `<cache_dir>/qmd/models/`.

`threads` is the number of CPU threads per llama.cpp context; 0 keeps llama.cpp's own default, which is 4 (not every core). Each parallel worker has its own context, so total CPU use is workers × threads: embedding with the defaults (`MADEMIND_EMBED_PARALLELISM` 2, `threads` 4) takes up to 8 cores.

### 5.2 Environment overrides

Win over the file: `MADEMIND_ENGINE`, `MADEMIND_CACHE_DIR`, `MADEMIND_DB`, `MADEMIND_THREADS`, `MADEMIND_QMD_BIN`, `MADEMIND_UPSTREAM`, `PORT`, `MADEMIND_RESCAN_INTERVAL_MIN`, `MADEMIND_EMBED_INTERVAL_MIN`, `MADEMIND_EMBED_BOOT_DELAY_SEC`, `MADEMIND_AUTH_TOLERANCE_SEC`. A number that does not parse is a startup error; an empty one counts as unset.

### 5.3 Builtin engine environment

At startup mademind sets `RQMD_CACHE_DIR` and `XDG_CACHE_HOME` = `cache_dir` (rqmd reads the latter for its model directory) and `RQMD_THREADS` = `threads`, and copies `MADEMIND_<name>` to `RQMD_<name>` for: `EMBED_MODEL`, `GENERATE_MODEL`, `RERANK_MODEL`, `FORCE_CPU`, `LLAMA_GPU`, `EMBED_PARALLELISM`, `RERANK_PARALLELISM`, `EMBED_CONTEXT_SIZE`, `RERANK_CONTEXT_SIZE`, `EXPAND_CONTEXT_SIZE`, `EXPAND_USER_MESSAGE_PREFIX`, `EXPAND_SYSTEM_MESSAGE`, `EXPAND_FALLBACK_HYDE_TEMPLATE`, `EXPAND_TEMP`, `EXPAND_TOP_K`, `EXPAND_TOP_P`.

## 6. Authentication

### 6.1 Rules

`[auth] rules` are checked top to bottom against the client's IP address (IPv4-mapped IPv6 is treated as IPv4). `ips` holds CIDRs, bare addresses (exact match) or `any`. The first matching rule decides:

- no rule matches → 403;
- `required = false` → allowed without a signature, if the request's `Host` is acceptable (§6.3);
- `required = true` → the request must name a client listed in the rule's `clients` and carry a valid signature, else 401.

A signature is checked wherever the request comes from: one with any `x-mademind-…` signature header must verify, for any known client on a `required = false` source, or is refused with 401. It never falls back to unsigned.

No rules at all disables auth: everything is visible. A rule naming a client not defined in `[auth] clients` aborts startup, and so does a client id defined twice. Without a config file the default is one fail-closed rule (`any`, required, no clients). The example config opens loopback and requires signatures from everyone else.

### 6.2 Signatures

Headers:

```
x-mademind-client:    <client id>
x-mademind-timestamp: <unix seconds>
x-mademind-signature: base64(Ed25519 signature)
```

Signed message (UTF-8, `\n`-separated, no trailing newline):

```
mademind-auth-v1
<client id>
<timestamp>
<METHOD> <path?query exactly as sent>
<lowercase hex sha256 of the request body>
```

The server rejects timestamps more than `tolerance_secs` from its clock, unknown clients, bad signatures, and a signature it has already accepted within the window (replay). Ed25519 is deterministic, so two identical requests in the same second would be a replay; the shipped clients make each signed request unique by means every server version ignores: random whitespace after a JSON body, and a random choice of percent-escapes in the path of `GET /file`. If a repeat is still refused as `replayed signature` (a bare `GET`), the CLI and `mademind-auth.ts` sign it again a second later. What the headers alone rule out (source, client id, timestamp, malformed or missing signature) is refused before the body is read; bodies up to 16 MiB are then buffered for the check.

Keys: `[auth] clients` holds OpenSSH public key bodies (`ssh-ed25519 AAAA…`). The clients store keys as 64-byte hex (32-byte seed ‖ 32-byte public key) in `~/.config/mademind/<id>.key`; `mademind genkey` (or `clients/mademind-auth.ts genkey`) creates one.

### 6.3 Host names

A request let in without a signature (its rule has `required = false`, or auth is disabled) must address the server by a name no outsider can own, or a web page could read notes from a browser on a trusted machine through a domain it points there (DNS rebinding). Accepted in `Host` (and in the HTTP/2 authority or an absolute request URI): IP addresses, `localhost` and `*.localhost`, this machine's hostname (as set, its first label, and `hostname -f`), `host.docker.internal`, and the names in `[http] allowed_hosts`. Port, case and a trailing dot don't matter. Anything else is 403 with a message naming the setting. Signed requests may use any name (also from a source that needn't sign), `/healthz` and `/metrics` are exempt, and a request without any `Host` passes, since browsers always send one.

### 6.4 Collections

`collections` lists what a request may see: that of the client for a signed request, that of the matching rule for an unsigned one.

- Exact names from `[collections.<name>]`; there are no globs.
- `["*"]`, which must stand alone, is all of them, including ones added later. `[]` is none.
- With `[auth] rules`, every client and every `required = false` rule must have the list; a `required = true` rule must not. A missing list, an unknown name, or `"*"` next to names aborts startup with a message naming the entry.
- The external engine can't enforce a limit: with `kind = "external"`, anything but `["*"]` aborts startup.

A collection that isn't allowed doesn't exist for the request, and is answered like a name that never did. That holds for search (REST and MCP), `/file` (also for absolute paths and overlapping collections), and all of MCP: `get`, `multi_get`, `status`, resources, docids, suggestions, contexts, and the document counts and names in the server's instructions. A document that is in an allowed and in another collection is only ever shown as the allowed one. `[engine] context` applies to every collection and is shown to everyone. `/healthz` and `/metrics` are open and name no collection.

Configs from 0.2.2 and older with `[auth] rules` have to add the lists: `collections = ["*"]` on each client and each `required = false` rule keeps things as they were.

## 7. Metrics

`GET /metrics`, Prometheus text format 0.0.4:

| Metric                                           | Type    | Labels              |
| ------------------------------------------------ | ------- | ------------------- |
| `mademind_info`                                  | gauge   | `version`, `engine` |
| `mademind_http_requests_total`                   | counter | `path`, `code`      |
| `mademind_auth_rejections_total`                 | counter | `code`              |
| `mademind_watcher_events_total`                  | counter |                     |
| `mademind_update_cycles_total`                   | counter | `result`            |
| `mademind_update_last_duration_seconds`          | gauge   |                     |
| `mademind_update_last_success_timestamp_seconds` | gauge   |                     |
| `mademind_embed_cycles_total`                    | counter | `result`            |
| `mademind_embed_last_duration_seconds`           | gauge   |                     |
| `mademind_embed_last_success_timestamp_seconds`  | gauge   |                     |
| `mademind_embed_chunks_total`                    | counter |                     |
| `mademind_embed_documents_total`                 | counter |                     |
| `mademind_embed_errors_total`                    | counter |                     |
| `mademind_mcp_ready`                             | gauge   | (external)          |
| `mademind_mcp_spawns_total`                      | counter | (external)          |

`path` is one of the routes in §4, or `<other>`.

`mademind_embed_cycles_total` has `result` `ok`, `partial` (some chunks could not be embedded; `mademind_embed_errors_total` counts them) or `failed`; only `ok` moves the last-success timestamp.

## 8. Clients

### 8.1 Command line

The binary is also a client, modelled on qmd's CLI so qmd commands, flags and output formats carry over:

| Command                      | Does                                                                                                                  |
| ---------------------------- | --------------------------------------------------------------------------------------------------------------------- |
| `query <q>`                  | `lex` + `vec` on the query, reranked; a multi-line `lex:`/`vec:`/`hyde:`/`intent:` document is sent as typed searches |
| `search <q>`                 | `lex` only, no rerank                                                                                                 |
| `vsearch <q>`                | `vec` only, no rerank; `--min-score` defaults to 0.3                                                                  |
| `get <file>[:from[:count]]`  | MCP `get` (paths, `#docid`); line numbers on unless `--no-line-numbers`                                               |
| `multi-get <pattern>`        | MCP `multi_get` (glob or comma list)                                                                                  |
| `status`                     | MCP `status`: documents, embedding backlog, collections                                                               |
| `genkey [id]`                | new key in `~/.config/mademind/<id>.key` (0600); prints the `[auth] clients` entry (`collections = ["*"]`)             |
| `request METHOD PATH [BODY]` | raw signed request; exits 1 on a non-2xx answer                                                                       |

Search flags: `-n` (5; 20 for json/files), `-c/--collection` (repeatable), `--all`, `--min-score`, `--intent`, `--no-rerank`, `-C/--candidate-limit`, `--full`, `--line-numbers`, `--format cli|json|files|csv|md|xml` (and `--json`, `--files`, …), `--full-path` (local path where `local_roots` maps the collection, matching engine-normalised names back to real ones). Unknown options are errors; text that starts with `-` goes after `--`. `-h`/`--help` works after every command. qmd's local index commands (`collection`, `context`, `update`, `embed`, …) exit with a pointer to the server config. Settings come from `client.json` as below; requests are signed when a key exists (a key file that can't be read is reported on stderr). Glob patterns match indexed names, which the engine normalises (`a_b.md` is indexed as `a-b.md`), as in qmd.

### 8.2 TypeScript clients

| File                               | Purpose                                                                                           |
| ---------------------------------- | ------------------------------------------------------------------------------------------------- |
| `clients/lib/auth.ts`              | Request signing: key loading, Ed25519 via `node:crypto` or the `openssl` CLI (≥ 3.0)              |
| `clients/lib/config.ts`            | Per-machine settings (`client.json` + env): server, client id, key file, local roots              |
| `clients/mademind-auth.ts`         | CLI: `genkey [id]`, `request METHOD PATH [BODY]`, `sign <message>`, `backend`                     |
| `clients/mcp-stdio-proxy.ts`       | stdio ↔ Streamable HTTP MCP bridge; signs requests; for servers that don't do it themselves, defaults `rerank` to false and names the notes in the tool texts |
| `clients/pi-extension/mademind.ts` | pi tools `mademind_search` and `mademind_read`; single file with its own copy of the signing code |

All run on Bun, or Node ≥ 22.6 with `--experimental-strip-types`. Per-machine settings live in `~/.config/mademind/client.json` (or `$MADEMIND_CLIENT_CONFIG`): `url` (default `http://127.0.0.1:8888`), `client_id` (default: short hostname), `key_file` (default `~/.config/mademind/<client_id>.key`), `local_roots` (collection → folder where this machine has a copy). Environment overrides: `MADEMIND_URL`, `MADEMIND_CLIENT_ID`, `MADEMIND_SIGN_KEY` / `MADEMIND_SIGN_KEY_FILE`, `MADEMIND_LOCAL_ROOTS` (`name=/path,…`), plus `MADEMIND_AUTH_BACKEND` (`node`/`openssl`). Reading a file reports its real collection path and, if `local_roots` maps its collection and the file exists there, its path on this machine — never a guessed one.

## 9. Process

- `mademind serve [-c <file>]` runs the server; the config is `-c`, else `$MADEMIND_CONFIG`, else `/config/config.toml`. A missing or invalid config exits with status 2 (no silent defaults). `mademind healthcheck [-c <file>]` exits 0 if the local server answers `/healthz` (the Docker health check). `mademind --version` prints the version; `mademind` alone prints help. Everything else is the client (§8.1).
- SIGTERM or Ctrl-C: graceful HTTP shutdown, engine shutdown, the external child is stopped.
- Startup errors (unknown engine, unbindable port, engine that fails to open) exit with status 2; an `[auth]` section that can't mean what it says (undefined client, malformed network, missing or wrong `collections`, …) exits 3.

## 10. Builds and releases

| Artifact                        | How                                                                                                                                                                                                                                                                                                                     |
| ------------------------------- | ----------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------------- |
| `Dockerfile` (default)          | mademind with the builtin engine on `debian:trixie-slim`; cache at `/root/.cache/mademind`                                                                                                                                                                                                                              |
| `Dockerfile.classic`            | mademind built without the builtin engine, plus qmd on Bun (`kind = "external"`)                                                                                                                                                                                                                                        |
| `scripts/dist.sh`, `make dist`  | Release archives: Linux glibc (Debian bookworm container; glibc ≥ 2.34; libgomp static), Linux musl (zig; static), macOS and Windows (native toolchains in CI)                                                                                                                                                          |
| `.github/workflows/release.yml` | On `vX.Y.Z` tags: builds seven platforms (no Windows arm64 yet; it runs the x86_64 build) and publishes a GitHub Release with `SHA256SUMS`; builds the image for amd64 + arm64 and the classic image for amd64 and pushes `axxapy/mademind` to Docker Hub (`X.Y.Z`, `X.Y`, `latest`; `-classic` variants and `classic`); then points `Formula/mademind.rb` at the release and pushes that to `master` (newest tag only) |
| `.github/workflows/ci.yml`      | On pull requests and `master`: fmt, clippy, tests for both feature sets; client and script checks                                                                                                                                                                                                                       |

`rqmd-core` is built from `vendor/` (why, and what differs from upstream: `vendor/README.md`). `llama-cpp-2` and `llama-cpp-sys-2` are pinned exactly there, because their API changes in patch releases. TLS is rustls everywhere; nothing links OpenSSL. mademind's own HTTP client trusts the bundled Mozilla roots, rqmd's model downloader the system's CA store.
