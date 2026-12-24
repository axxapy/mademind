# Vendored crate

A copy of the search engine crate that the builtin engine links in, with local changes.

| Crate       | Version | Origin                                                                                                                    |
| ----------- | ------- | ------------------------------------------------------------------------------------------------------------------------- |
| `rqmd-core` | 0.2.1   | [crates/rqmd-core](https://github.com/stn/rqmd/tree/1ab29617a574669674d19037723ce56bcb169108/crates/rqmd-core), crates.io |

It is MIT, (c) 2026 Akira Ishino, and includes portions of [qmd](https://github.com/tobi/qmd), MIT, (c) 2024-2026 Tobi Lütke. The directory carries the upstream `LICENSE` and `NOTICE`; `THIRD-PARTY-LICENSES` at the top of this repository repeats them for the releases.

rqmd's MCP server, `rqmd-mcp`, was vendored here too until its tools moved into `src/engine/` (`tools.rs`, `mcp.rs`).

**Why vendored:** 0.2.1 is the latest release and upstream has had no commits since 2026-05-28, but it only builds against `llama-cpp-2` 0.1.146. That held back llama.cpp.

The first commit that adds the directory holds the published sources unmodified (plus `LICENSE` and `NOTICE` from the upstream repository, without cargo's generated files), so `git log -p vendor/` shows every local change.

## Local changes

- `Cargo.toml`: no upstream workspace; no `homepage` (same as `repository`, cargo warns); every direct dependency at its latest version. `llama-cpp-2`/`-sys-2` 0.1.161, pinned, without their `common` feature (unused; it builds cpp-httplib against the system's OpenSSL, which fails with OpenSSL 4).
- `llm/llama_cpp.rs`, `llm/worker.rs`: the tokenizer API of `llama-cpp-2` 0.1.147+ (`model.vocab()`), and the vocabulary size that `LlamaSampler::penalties` now takes. Text with NUL bytes is tokenized instead of rejected.
- `RQMD_THREADS` (`env_keys.rs`, `llm/config.rs`): CPU threads per llama.cpp context, applied to the embed, rerank and generate contexts. 0 or unset = llama.cpp's default (4). Upstream always uses the default.
- `llm/backend.rs`: two threads that need llama.cpp first at the same time (a query during the first embed) both get the backend; one used to fail with `BackendAlreadyInitialized`.
- `llm/pull.rs`: `hf-hub` 1.0. Cached models are resolved from the same directory layout as before, without a request; downloads report progress on stderr as plain lines; `HF_ENDPOINT` and `HF_TOKEN` work.
- Collection sets (`CollectionSet` in `store/mod.rs`): searches, lookups and status take the set of collections they may see (`None` = all, empty = none), where upstream takes one collection or none. What is outside the set doesn't exist for them, including in suggestions, docids and counts. `store/search.rs`, `store/embeddings.rs`: the set is applied before the limit; upstream takes the best hits of the whole index first and drops the others' afterwards, which loses the hits of a small collection. Vectors of deleted documents no longer take up places either. A vector search costs more per call for it (all ids in the set are looked up first).
- `store/search.rs`, `store/rrf.rs`, `store/embeddings.rs`, `store_ops/vector_search.rs`: hits with equal scores are ordered by path; `store/lookup.rs`, `store/docid.rs`: so are the documents of a glob, and the first of several matches wins; `store/reindex.rs`: files are indexed in that order. Upstream leaves all this in the order of indexing or of a hash map, which differs between machines and runs.
- `store_ops/structured.rs`: a sub-query runs once over all the collections asked for and gives one ranked list. Upstream runs it per collection and fuses the lists by rank, so the best hit of every collection ranks first however poor it is. The list is as long as `candidate_limit` (20 to 100), not 20. The hybrid search (`store_ops/hybrid.rs`) uses all the collections, not just the first.
- `store/lookup.rs`: a docid opens exactly the document it names, not another one whose path ends the same.
- `rqmd_store.rs`: `set_llm` puts a stub in place of llama.cpp, for tests.
- `store/ast.rs`: `QueryMatch::captures()` (tree-sitter 0.27).

`Cargo.toml` also sets `[lints.clippy] all = "allow"`: this repo's lints don't apply to it.

## Updating

If upstream publishes a new version, replace the directory with it in one commit and reapply what is still needed from the list above in the next. If a release makes all of it unnecessary, drop `vendor/` and depend on crates.io again.
