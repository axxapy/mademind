# Vendored crates

Copies of the search engine crates that the builtin engine links in, with local changes.

| Crate       | Version | Origin                                                                                                                    |
| ----------- | ------- | ------------------------------------------------------------------------------------------------------------------------- |
| `rqmd-core` | 0.2.1   | [crates/rqmd-core](https://github.com/stn/rqmd/tree/1ab29617a574669674d19037723ce56bcb169108/crates/rqmd-core), crates.io |
| `rqmd-mcp`  | 0.2.1   | [crates/rqmd-mcp](https://github.com/stn/rqmd/tree/1ab29617a574669674d19037723ce56bcb169108/crates/rqmd-mcp), crates.io   |

Both are MIT, (c) 2026 Akira Ishino; they include portions of [qmd](https://github.com/tobi/qmd), MIT, (c) 2024-2026 Tobi Lütke. Each directory carries the upstream `LICENSE` and `NOTICE`.

**Why vendored:** 0.2.1 is the latest release and upstream has had no commits since 2026-05-28, but it only builds against `llama-cpp-2` 0.1.146 and `rmcp` 1.x. That held back llama.cpp and the MCP library.

The first commit that adds these directories holds the published sources unmodified (plus `LICENSE` and `NOTICE` from the upstream repository, without cargo's generated files), so `git log -p vendor/` shows every local change.

## Local changes

`rqmd-core`:

- `Cargo.toml`: no upstream workspace; every direct dependency at its latest version. `llama-cpp-2`/`-sys-2` 0.1.161, pinned, without their `common` feature (unused; it builds cpp-httplib against the system's OpenSSL, which fails with OpenSSL 4).
- `llm/llama_cpp.rs`, `llm/worker.rs`: the tokenizer API of `llama-cpp-2` 0.1.147+ (`model.vocab()`), and the vocabulary size that `LlamaSampler::penalties` now takes. Text with NUL bytes is tokenized instead of rejected.
- `RQMD_THREADS` (`env_keys.rs`, `llm/config.rs`): CPU threads per llama.cpp context, applied to the embed, rerank and generate contexts. 0 or unset = llama.cpp's default (4). Upstream always uses the default.
- `llm/backend.rs`: two threads that need llama.cpp first at the same time (a query during the first embed) both get the backend; one used to fail with `BackendAlreadyInitialized`.
- `llm/pull.rs`: `hf-hub` 1.0. Cached models are resolved from the same directory layout as before, without a request; downloads report progress on stderr as plain lines; `HF_ENDPOINT` and `HF_TOKEN` work.
- `store/ast.rs`: `QueryMatch::captures()` (tree-sitter 0.27).

`rqmd-mcp`:

- `Cargo.toml`: as above; `rmcp` 3.
- `server.rs`, `tools.rs`: rmcp 3 type names (`ContentBlock`, `ResourceTemplate`, `ServerConfig`) and response enums (`CallToolResponse`, `ReadResourceResponse`).
- `tests.rs`: the server info in a client's peer info is optional now.

Both set `[lints.clippy] all = "allow"`: this repo's lints don't apply to them.

## Updating

If upstream publishes a new version, replace the directories with it in one commit and reapply what is still needed from the list above in the next. If a release makes all of it unnecessary, drop `vendor/` and depend on crates.io again.
