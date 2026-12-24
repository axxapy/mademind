//! MCP handler for the builtin engine: rqmd-mcp's `QmdMcpServer` with live
//! `instructions`.
//!
//! rqmd-mcp builds the instructions (document count, collections, "no
//! embeddings yet") once, when the server is created — before mademind has
//! indexed or embedded anything — and serves that text for the life of the
//! process. This wrapper passes every request through and only swaps the
//! instructions for a header built from the latest index status, which the
//! writer threads refresh after each update and embed. The static rest of
//! rqmd's text (search syntax, examples, retrieval, tips) is kept as is.
//!
//! It also fits the tools to how they are used: `query` doesn't rerank unless
//! asked to, and the texts name the user's words for these notes. The stdio
//! proxy (clients/mcp-stdio-proxy.ts) does the same for servers that don't, and
//! recognises these texts to not add its own on top; keep the two in step.

use std::sync::{Arc, RwLock};

use rmcp::model::{
    CallToolRequestParams, CallToolResponse, ListResourceTemplatesResult, ListToolsResult,
    PaginatedRequestParams, ReadResourceRequestParams, ReadResourceResponse, ServerConfig, Tool,
};
use rmcp::service::{RequestContext, RoleServer};
use rmcp::{ErrorData as McpError, ServerHandler};
use rqmd_core::RqmdStore;
use rqmd_mcp::QmdMcpServer;
use serde_json::Value;

/// The names users actually say ("search qmd for X"), so agents map them to
/// these tools.
const ALIASES: &str = "This is the user's notes / knowledge base; they may call it \"qmd\", \"kb\", \"mademind\", \"the knowledge base\" or \"my notes\".";

const RERANK_DESCRIPTION: &str = "Rerank results using LLM (default: false, <1s hybrid BM25+vector). true = query expansion + CPU rerank, minutes per novel query; use only when a fast query misses.";

/// Latest instructions, shared between the engine's writers and every MCP
/// session (reads).
#[derive(Clone)]
pub struct Instructions {
    text: Arc<RwLock<Option<String>>>,
    /// rqmd's static part, from "Search:" on.
    tail: Option<String>,
}

impl Instructions {
    pub fn new(server: &QmdMcpServer) -> Self {
        let tail = server
            .get_info()
            .instructions
            .and_then(|s| s.find("Search:").map(|i| s[i..].to_string()));
        Instructions {
            text: Arc::new(RwLock::new(None)),
            tail,
        }
    }

    /// Rebuild from the store's current status (writer threads).
    pub fn refresh(&self, store: &RqmdStore) {
        // Locked before looking, so an older status never replaces a newer one.
        let Ok(mut current) = self.text.write() else {
            return;
        };
        let Ok(status) = store.status() else { return };
        let context = store.get_global_context().ok().flatten();
        let names: Vec<&str> = status.collections.iter().map(|c| c.name.as_str()).collect();
        *current = Some(render(
            status.total_documents,
            context.as_deref(),
            &names,
            status.has_vector_index,
            status.needs_embedding,
            self.tail.as_deref(),
        ));
    }

    fn current(&self) -> Option<String> {
        self.text.read().ok().and_then(|t| t.clone())
    }
}

fn render(
    docs: i64,
    context: Option<&str>,
    collections: &[&str],
    has_vectors: bool,
    needs_embedding: i64,
    tail: Option<&str>,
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
    if let Some(t) = tail {
        lines.push(String::new());
        lines.push(t.to_string());
    }
    lines.join("\n")
}

/// Describe `query` as [`McpServer::call_tool`] runs it.
fn annotate(tool: &mut Tool) {
    if tool.name != "query" {
        return;
    }
    let description = tool.description.as_deref().unwrap_or_default();
    tool.description = Some(format!("{ALIASES} {description}").into());
    let rerank = Arc::make_mut(&mut tool.input_schema)
        .get_mut("properties")
        .and_then(|p| p.get_mut("rerank"))
        .and_then(Value::as_object_mut);
    if let Some(r) = rerank {
        r.insert("default".into(), false.into());
        r.insert("description".into(), RERANK_DESCRIPTION.into());
    }
}

/// `QmdMcpServer` with `get_info` answering from [`Instructions`], and `query`
/// not reranking by default.
#[derive(Clone)]
pub struct McpServer {
    inner: QmdMcpServer,
    instructions: Instructions,
}

impl McpServer {
    pub fn new(inner: QmdMcpServer, instructions: Instructions) -> Self {
        McpServer {
            inner,
            instructions,
        }
    }
}

impl ServerHandler for McpServer {
    fn get_info(&self) -> ServerConfig {
        let mut info = self.inner.get_info();
        if let Some(text) = self.instructions.current() {
            info.instructions = Some(text);
        }
        info
    }

    async fn list_tools(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListToolsResult, McpError> {
        let mut result = self.inner.list_tools(request, context).await?;
        result.tools.iter_mut().for_each(annotate);
        Ok(result)
    }

    async fn call_tool(
        &self,
        mut request: CallToolRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<CallToolResponse, McpError> {
        // rqmd's default is true: LLM query expansion and reranking on the CPU
        // take minutes, longer than many clients wait.
        if request.name == "query" {
            let args = request.arguments.get_or_insert_default();
            if args.get("rerank").is_none_or(Value::is_null) {
                args.insert("rerank".into(), false.into());
            }
        }
        self.inner.call_tool(request, context).await
    }

    async fn list_resource_templates(
        &self,
        request: Option<PaginatedRequestParams>,
        context: RequestContext<RoleServer>,
    ) -> Result<ListResourceTemplatesResult, McpError> {
        self.inner.list_resource_templates(request, context).await
    }

    async fn read_resource(
        &self,
        request: ReadResourceRequestParams,
        context: RequestContext<RoleServer>,
    ) -> Result<ReadResourceResponse, McpError> {
        self.inner.read_resource(request, context).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_reports_live_counts_and_keeps_the_tail() {
        let t = render(
            256,
            Some("notes"),
            &["a", "b"],
            true,
            0,
            Some("Search: ..."),
        );
        assert!(t.starts_with(ALIASES));
        assert!(t.contains("\nmademind: search engine over 256 markdown documents."));
        assert!(t.contains("Context: notes"));
        assert!(t.contains("Collections (scope with `collections` parameter): a, b"));
        assert!(!t.contains("Note:"));
        assert!(t.ends_with("Search: ..."));
    }

    #[test]
    fn render_never_tells_the_agent_to_run_embed() {
        let none = render(0, None, &[], false, 0, None);
        assert!(none.contains("not ready yet"));
        let some = render(10, None, &[], true, 3, None);
        assert!(some.contains("3 documents are not embedded yet"));
        assert!(!none.contains("rqmd embed") && !some.contains("rqmd embed"));
    }
}
