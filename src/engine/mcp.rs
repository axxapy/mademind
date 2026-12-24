//! MCP server of the builtin engine: describes the tools (tools.rs) and runs
//! them on the store's thread.
//!
//! The `instructions` a client gets on connecting name the document count, the
//! collections and whether semantic search works yet, of what the client may
//! see, so they are rebuilt from the index after each update and embed.
//!
//! `query` doesn't rerank unless asked to, and the texts name the user's words
//! for these notes. The stdio proxy (clients/mcp-stdio-proxy.ts) does the same
//! for servers that don't, and recognises these texts to not add its own on
//! top; keep the two in step.
//!
//! Derived from rqmd-mcp 0.2.1, (c) 2026 Akira Ishino, a port of qmd's MCP
//! server, (c) 2024-2026 Tobi Lütke; both MIT, see THIRD-PARTY-LICENSES.

use std::collections::BTreeMap;
use std::sync::{Arc, RwLock};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, DiscoverResult, Extensions, InitializeRequestParams,
    InitializeResult, ListResourceTemplatesResult, ListToolsResult, PaginatedRequestParams,
    ReadResourceRequestParams, ReadResourceResponse, ResourceTemplate, ServerCapabilities,
    ServerConfig,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler};
use rqmd_core::RqmdStore;
use serde_json::Value;

use super::scoped::Queries;
use super::tools;
use crate::access::Access;
use crate::client::percent_decode;

/// The names users actually say ("search qmd for X"), so agents map them to
/// these tools.
pub const ALIASES: &str = "This is the user's notes / knowledge base; they may call it \"qmd\", \"kb\", \"mademind\", \"the knowledge base\" or \"my notes\".";

/// The part of the instructions that doesn't depend on the index.
const USAGE: &str = "\
Search: Use `query` with sub-queries (lex/vec/hyde):
  - type:'lex' — BM25 keyword search (exact terms, fast)
  - type:'vec' — semantic vector search (meaning-based)
  - type:'hyde' — hypothetical document (write what the answer looks like)

  Always provide `intent` on every search call to disambiguate and improve snippets.

Examples:
  Quick keyword lookup: [{type:'lex', query:'error handling'}]
  Semantic search: [{type:'vec', query:'how to handle errors gracefully'}]
  Best results: [{type:'lex', query:'error'}, {type:'vec', query:'error handling best practices'}]
  With intent: searches=[{type:'lex', query:'performance'}], intent='web page load times'

Retrieval:
  - `get` — single document by path or docid (#abc123). Supports line offset (`file.md:100`).
  - `multi_get` — batch retrieve by glob (`journals/2025-05*.md`) or comma-separated list.

Tips:
  - File paths in results are relative to their collection.
  - Use `minScore: 0.5` to filter low-confidence results.
  - Results include a `context` field describing the content type.";

/// Latest instructions for each access that the config gives, shared between
/// the engine's writers and every MCP request (reads; they don't wait for a
/// running search). None until the index status could be read.
#[derive(Clone)]
pub struct Instructions(Arc<RwLock<BTreeMap<Access, Option<String>>>>);

impl Instructions {
    pub fn new(accesses: impl IntoIterator<Item = Access>) -> Self {
        let none = accesses.into_iter().map(|access| (access, None)).collect();
        Instructions(Arc::new(RwLock::new(none)))
    }

    /// Rebuild from the store's current status (writer threads).
    pub fn refresh(&self, store: &RqmdStore) {
        // Locked before looking, so an older status never replaces a newer one.
        let Ok(mut current) = self.0.write() else {
            return;
        };
        let context = store.get_global_context().ok().flatten();
        for (access, text) in current.iter_mut() {
            let Ok(status) = store.status(access.names()) else {
                continue;
            };
            let names: Vec<&str> = status.collections.iter().map(|c| c.name.as_str()).collect();
            *text = Some(render(
                status.total_documents,
                context.as_deref(),
                &names,
                status.has_vector_index,
                status.needs_embedding,
            ));
        }
    }

    fn current(&self, access: &Access) -> Option<String> {
        self.0.read().ok()?.get(access)?.clone()
    }
}

fn render(
    docs: i64,
    context: Option<&str>,
    collections: &[&str],
    has_vectors: bool,
    needs_embedding: i64,
) -> String {
    let mut lines = vec![
        ALIASES.to_string(),
        String::new(),
        format!("mademind: search engine over {docs} markdown documents."),
    ];
    if let Some(ctx) = context {
        lines.push(format!("Context: {ctx}"));
    }
    if !collections.is_empty() {
        lines.push(String::new());
        lines.push(format!(
            "Collections (scope with `collections` parameter): {}",
            collections.join(", ")
        ));
        lines.push(
            "Call the `status` tool for collection descriptions, paths, and per-collection doc counts."
                .into(),
        );
    }
    // Embedding runs on its own schedule inside the server; nothing for the
    // agent to run.
    if !has_vectors {
        lines.push(String::new());
        lines.push(
            "Note: semantic search (vec/hyde) is not ready yet; embeddings are being built in the background. Use lex until then."
                .into(),
        );
    } else if needs_embedding > 0 {
        lines.push(String::new());
        lines.push(format!(
            "Note: {needs_embedding} documents are not embedded yet (that runs in the background); vec/hyde may miss them until then."
        ));
    }
    lines.push(String::new());
    lines.push(USAGE.into());
    lines.join("\n")
}

/// One per request; clones share the store thread and the instructions.
#[derive(Clone)]
pub struct McpServer {
    store: Queries,
    instructions: Instructions,
}

impl McpServer {
    pub fn new(store: Queries, instructions: Instructions) -> Self {
        McpServer {
            store,
            instructions,
        }
    }
}

/// What the auth layer lets this request see. rmcp passes the HTTP request on
/// in the extensions of every MCP request.
fn access(extensions: &Extensions) -> Result<Access, McpError> {
    extensions
        .get::<axum::http::request::Parts>()
        .and_then(|http| http.extensions.get::<Access>())
        .cloned()
        .ok_or_else(|| McpError::internal_error("no access decided for this request", None))
}

impl ServerHandler for McpServer {
    /// Without instructions: they depend on the request.
    fn get_info(&self) -> ServerConfig {
        let mut info = ServerConfig::default();
        info.capabilities = ServerCapabilities::builder()
            .enable_tools()
            .enable_resources()
            .build();
        // What clients have seen since the tools came from rqmd-mcp; they may
        // key their settings on it.
        info.server_info.name = "rqmd".into();
        info.server_info.version = "0.2.1".into();
        info
    }

    async fn initialize(
        &self,
        request: InitializeRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<InitializeResult, McpError> {
        let access = access(&context.extensions)?;
        let mut result = self.negotiate_initialize(&request)?;
        result.instructions = self.instructions.current(&access);
        context.peer.set_peer_info(request);
        Ok(result)
    }

    /// What newer clients send instead of `initialize`.
    async fn discover(
        &self,
        context: RequestContext<RoleServer>,
    ) -> Result<DiscoverResult, McpError> {
        let mut info = self.get_info();
        info.instructions = self.instructions.current(&access(&context.extensions)?);
        let versions = self.supported_protocol_versions().into_owned();
        Ok(DiscoverResult::from_server_info(versions, info))
    }

    async fn list_tools(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        Ok(ListToolsResult::with_all_items(tools::definitions()))
    }

    async fn call_tool(
        &self,
        request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        let access = access(&context.extensions)?;
        let args = Value::Object(request.arguments.unwrap_or_default());
        let call = self.store.run(access, move |store, rt| {
            rt.block_on(tools::call(store, &request.name, args))
        });
        tokio::select! {
            result = call => Ok(result?.into()),
            // The client hung up; rmcp only says so, it doesn't drop this future.
            _ = context.ct.cancelled() => Err(McpError::internal_error("cancelled", None)),
        }
    }

    async fn list_resource_templates(
        &self,
        _: Option<PaginatedRequestParams>,
        _: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        // {+path} keeps its slashes (RFC 6570). There is no list of documents:
        // search finds them.
        let template = ResourceTemplate::new("qmd://{+path}", "document")
            .with_title("RQMD Document")
            .with_description(
                "A markdown document from your rqmd knowledge base. Use search tools to discover documents.",
            )
            .with_mime_type("text/markdown");
        Ok(ListResourceTemplatesResult::with_all_items(vec![template]))
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        let uri = request.uri;
        let path = percent_decode(uri.strip_prefix("qmd://").unwrap_or(&uri));
        let result = self
            .store
            .run(access(&context.extensions)?, move |store, _| {
                tools::read_resource(store, &path, uri)
            })
            .await?;
        Ok(result.into())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_reports_live_counts_and_the_usage() {
        let t = render(256, Some("notes"), &["a", "b"], true, 0);
        assert!(t.starts_with(ALIASES));
        assert!(t.contains("\nmademind: search engine over 256 markdown documents."));
        assert!(t.contains("Context: notes"));
        assert!(t.contains("Collections (scope with `collections` parameter): a, b"));
        assert!(!t.contains("Note:"));
        assert!(t.ends_with(USAGE));
    }

    #[test]
    fn render_never_tells_the_agent_to_run_embed() {
        let none = render(0, None, &[], false, 0);
        assert!(none.contains("not ready yet"));
        let some = render(10, None, &[], true, 3);
        assert!(some.contains("3 documents are not embedded yet"));
        assert!(!none.contains("rqmd embed") && !some.contains("rqmd embed"));
    }
}
