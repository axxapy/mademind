# Vendored crates

Copies of the search engine crates that the builtin engine links in, with local changes.

| Crate       | Version | Origin                                                                                                                    |
| ----------- | ------- | ------------------------------------------------------------------------------------------------------------------------- |
| `rqmd-core` | 0.2.1   | [crates/rqmd-core](https://github.com/stn/rqmd/tree/1ab29617a574669674d19037723ce56bcb169108/crates/rqmd-core), crates.io |
| `rqmd-mcp`  | 0.2.1   | [crates/rqmd-mcp](https://github.com/stn/rqmd/tree/1ab29617a574669674d19037723ce56bcb169108/crates/rqmd-mcp), crates.io   |

Both are MIT, (c) 2026 Akira Ishino; they include portions of [qmd](https://github.com/tobi/qmd), MIT, (c) 2024-2026 Tobi Lütke. Each directory carries the upstream `LICENSE` and `NOTICE`.

**Why vendored:** 0.2.1 is the latest release and upstream has had no commits since 2026-05-28, but it only builds against `llama-cpp-2` 0.1.146 and `rmcp` 1.x. That held back llama.cpp and the MCP library.
