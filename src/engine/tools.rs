//! The search tools of the builtin engine: `query`, `get`, `multi_get` and
//! `status`, and reading a document as a `qmd://` resource. Names, arguments
//! and answers are qmd's, so its clients work unchanged. REST `/query` shares
//! `run_query` with the tool.
//!
//! Derived from rqmd-mcp 0.2.1, (c) 2026 Akira Ishino, a port of qmd's MCP
//! server, (c) 2024-2026 Tobi Lütke; both MIT, see THIRD-PARTY-LICENSES.

use rmcp::model::{
    object, CallToolResult, ContentBlock, ReadResourceResult, ResourceContents, Tool,
    ToolAnnotations,
};
use rmcp::ErrorData as McpError;
use rqmd_core::store::snippet::{add_line_numbers, extract_snippet};
use rqmd_core::store::virtual_path::encode_qmd_path;
use rqmd_core::{
    ExpandedQuery, ExpandedQueryType, FindDocumentOutcome, IndexStatus, MultiGetResult, RqmdStore,
    SearchOptions,
};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};

use super::mcp::ALIASES;

/// `multi_get` skips larger files unless told otherwise.
const DEFAULT_MAX_BYTES: usize = 10 * 1024;

const QUERY_DESCRIPTION: &str = r#"Search the knowledge base using a query document — one or more typed sub-queries combined for best recall.

Each result includes a `line` field with the absolute 1-indexed line of the best match in the source markdown. To read more context around a hit, call `get(file, fromLine = max(1, line - 20), maxLines = 80, lineNumbers = true)`.

## Query Types

**lex** — BM25 keyword search. Fast, exact, no LLM needed.
Full lex syntax:
- `term` — prefix match ("perf" matches "performance")
- `"exact phrase"` — phrase must appear verbatim
- `-term` or `-"phrase"` — exclude documents containing this

Good lex examples:
- `"connection pool" timeout -redis`
- `"machine learning" -sports -athlete`
- `handleError async typescript`

**vec** — Semantic vector search. Write a natural language question. Finds documents by meaning, not exact words.
- `how does the rate limiter handle burst traffic?`
- `what is the tradeoff between consistency and availability?`

**hyde** — Hypothetical document. Write 50-100 words that look like the answer. Often the most powerful for nuanced topics.
- `The rate limiter uses a token bucket algorithm. When a client exceeds 100 req/min, subsequent requests return 429 until the window resets.`

## Strategy

Combine types for best results. First sub-query gets 2× weight — put your strongest signal first.

| Goal | Approach |
|------|----------|
| Know exact term/name | `lex` only |
| Concept search | `vec` only |
| Best recall | `lex` + `vec` |
| Complex/nuanced | `lex` + `vec` + `hyde` |
| Unknown vocabulary | Use a standalone natural-language query (no typed lines) so the server can auto-expand it |

## Examples

Simple lookup:
```json
[{ "type": "lex", "query": "CAP theorem" }]
```

Best recall on a technical topic:
```json
[
  { "type": "lex", "query": "\"connection pool\" timeout -redis" },
  { "type": "vec", "query": "why do database connections time out under load" },
  { "type": "hyde", "query": "Connection pool exhaustion occurs when all connections are in use and new requests must wait. This typically happens under high concurrency when queries run longer than expected." }
]
```

Intent-aware lex (C++ performance, not sports):
```json
[
  { "type": "lex", "query": "\"C++ performance\" optimization -sports -athlete" },
  { "type": "vec", "query": "how to optimize C++ program performance" }
]
```"#;

/// The tools as `tools/list` describes them.
pub fn definitions() -> Vec<Tool> {
    let tool = |name: &'static str, title: &str, description: String, schema: Value| {
        Tool::new(name, description, object(schema))
            .with_title(title)
            .annotate(ToolAnnotations::new().read_only(true).open_world(false))
    };
    vec![
        tool(
            "query",
            "Query",
            format!("{ALIASES} {QUERY_DESCRIPTION}"),
            json!({
                "type": "object",
                "properties": {
                    "searches": {
                        "type": "array",
                        "items": {
                            "type": "object",
                            "properties": {
                                "type": {
                                    "type": "string",
                                    "enum": ["lex", "vec", "hyde"],
                                    "description": "lex = BM25 keywords (supports \"phrase\" and -negation); vec = semantic question; hyde = hypothetical answer passage"
                                },
                                "query": {
                                    "type": "string",
                                    "description": "The query text. For lex: use keywords, \"quoted phrases\", and -negation. For vec: natural language question. For hyde: 50-100 word answer passage."
                                }
                            },
                            "required": ["type", "query"],
                            "additionalProperties": false
                        },
                        "minItems": 1,
                        "maxItems": 10,
                        "description": "Typed sub-queries to execute (lex/vec/hyde). First gets 2x weight."
                    },
                    "limit": { "type": "number", "default": 10, "description": "Max results (default: 10)" },
                    "minScore": { "type": "number", "default": 0, "description": "Min relevance 0-1 (default: 0)" },
                    "candidateLimit": { "type": "number", "description": "Maximum candidates to rerank (default: 40, lower = faster but may miss results)" },
                    "collections": { "type": "array", "items": { "type": "string" }, "description": "Filter to collections (OR match)" },
                    "intent": { "type": "string", "description": "Background context to disambiguate the query. Example: query='performance', intent='web page load times and Core Web Vitals'. Does not search on its own." },
                    "rerank": { "type": "boolean", "default": false, "description": "Rerank results using LLM (default: false, <1s hybrid BM25+vector). true = query expansion + CPU rerank, minutes per novel query; use only when a fast query misses." }
                },
                "required": ["searches"],
                "additionalProperties": false
            }),
        ),
        tool(
            "get",
            "Get Document",
            "Retrieve the full content of a document by its file path or docid. Use paths or docids (#abc123) from search results. Suggests similar files if not found.".into(),
            json!({
                "type": "object",
                "properties": {
                    "file": { "type": "string", "description": "File path or docid from search results (e.g., 'pages/meeting.md', '#abc123', or 'pages/meeting.md:100' to start at line 100)" },
                    "fromLine": { "type": "number", "description": "Start from this line number (1-indexed)" },
                    "maxLines": { "type": "number", "description": "Maximum number of lines to return" },
                    "lineNumbers": { "type": "boolean", "default": false, "description": "Add line numbers to output (format: 'N: content')" }
                },
                "required": ["file"],
                "additionalProperties": false
            }),
        ),
        tool(
            "multi_get",
            "Multi-Get Documents",
            "Retrieve multiple documents by glob pattern (e.g., 'journals/2025-05*.md') or comma-separated list. Skips files larger than maxBytes.".into(),
            json!({
                "type": "object",
                "properties": {
                    "pattern": { "type": "string", "description": "Glob pattern or comma-separated list of file paths" },
                    "maxLines": { "type": "number", "description": "Maximum lines per file" },
                    "maxBytes": { "type": "number", "default": DEFAULT_MAX_BYTES, "description": "Skip files larger than this (default: 10240 = 10KB)" },
                    "lineNumbers": { "type": "boolean", "default": false, "description": "Add line numbers to output (format: 'N: content')" }
                },
                "required": ["pattern"],
                "additionalProperties": false
            }),
        ),
        tool(
            "status",
            "Index Status",
            "Show the status of the rqmd index: collections, document counts, and health information.".into(),
            json!({ "type": "object", "properties": {} }),
        ),
    ]
}

/// Run a tool by name.
pub async fn call(store: &RqmdStore, name: &str, args: Value) -> Result<CallToolResult, McpError> {
    match name {
        "query" => query(store, parse(args)?).await,
        "get" => get(store, parse(args)?),
        "multi_get" => multi_get(store, parse(args)?),
        "status" => status(store),
        other => Err(McpError::invalid_params(
            format!("unknown tool: {other}"),
            None,
        )),
    }
}

fn parse<T: DeserializeOwned>(args: Value) -> Result<T, McpError> {
    serde_json::from_value(args)
        .map_err(|e| McpError::invalid_params(format!("invalid arguments: {e}"), None))
}

fn internal(e: impl ToString) -> McpError {
    McpError::internal_error(e.to_string(), None)
}

#[derive(Deserialize)]
struct SubSearch {
    #[serde(rename = "type")]
    kind: String,
    query: String,
}

/// Arguments of the `query` tool and of REST `/query`.
#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct QueryArgs {
    searches: Vec<SubSearch>,
    limit: Option<usize>,
    min_score: Option<f64>,
    candidate_limit: Option<usize>,
    collections: Option<Vec<String>>,
    intent: Option<String>,
    /// Left out: true for REST, false for the tool.
    rerank: Option<bool>,
}

impl QueryArgs {
    /// The sub-query that stands for the whole search in snippets and
    /// summaries: the first lex, else the first vec, else the first.
    fn primary(&self) -> &str {
        let first = |kind| self.searches.iter().find(|s| s.kind == kind);
        first("lex")
            .or_else(|| first("vec"))
            .or(self.searches.first())
            .map_or("", |s| &s.query)
    }
}

/// One hit, as clients see it.
#[derive(Serialize)]
pub struct SearchHit {
    /// With its leading `#`.
    docid: String,
    /// `<collection>/<path>`
    file: String,
    title: String,
    score: f64,
    /// `null` when there is none, never left out.
    context: Option<String>,
    /// 1-indexed line of the best match in the file.
    line: usize,
    /// Numbered from `line`.
    snippet: String,
}

/// Search, for both the `query` tool and REST `/query`.
pub async fn run_query(store: &RqmdStore, args: &QueryArgs) -> Result<Vec<SearchHit>, McpError> {
    let queries = args
        .searches
        .iter()
        .map(|s| {
            Ok(ExpandedQuery {
                type_: query_type(&s.kind)?,
                query: s.query.clone(),
                line: None,
            })
        })
        .collect::<Result<Vec<_>, McpError>>()?;
    let collections = match &args.collections {
        Some(names) => names.clone(),
        None => store.default_collection_names().map_err(internal)?,
    };
    let results = store
        .search(SearchOptions {
            queries: Some(queries),
            collections: (!collections.is_empty()).then_some(collections),
            limit: Some(args.limit.unwrap_or(10)),
            min_score: Some(args.min_score.unwrap_or(0.0)),
            candidate_limit: args.candidate_limit,
            rerank: Some(args.rerank.unwrap_or(true)),
            intent: args.intent.clone(),
            ..Default::default()
        })
        .await
        .map_err(internal)?;
    let hits = results.into_iter().map(|r| {
        let found = extract_snippet(
            &r.body,
            args.primary(),
            Some(300),
            Some(r.best_chunk_pos),
            Some(r.best_chunk.len()),
            args.intent.as_deref(),
        );
        SearchHit {
            docid: format!("#{}", r.docid),
            file: r.display_path,
            title: r.title,
            score: (r.score * 100.0).round() / 100.0,
            context: r.context,
            line: found.line,
            snippet: add_line_numbers(&found.snippet, Some(found.line)),
        }
    });
    Ok(hits.collect())
}

fn query_type(name: &str) -> Result<ExpandedQueryType, McpError> {
    match name {
        "lex" => Ok(ExpandedQueryType::Lex),
        "vec" => Ok(ExpandedQueryType::Vec),
        "hyde" => Ok(ExpandedQueryType::Hyde),
        other => Err(McpError::invalid_params(
            format!("invalid search type: {other} (expected lex, vec, or hyde)"),
            None,
        )),
    }
}

/// A tool result with a text for people and the data next to it.
fn structured(text: String, data: Value) -> CallToolResult {
    let mut result = CallToolResult::success(vec![ContentBlock::text(text)]);
    result.structured_content = Some(data);
    result
}

async fn query(store: &RqmdStore, mut args: QueryArgs) -> Result<CallToolResult, McpError> {
    // LLM query expansion and reranking on the CPU take minutes, longer than
    // many MCP clients wait.
    args.rerank.get_or_insert(false);
    let hits = run_query(store, &args).await?;
    Ok(structured(
        search_summary(&hits, args.primary()),
        json!({ "results": hits }),
    ))
}

fn search_summary(hits: &[SearchHit], query: &str) -> String {
    if hits.is_empty() {
        return format!("No results found for \"{query}\"");
    }
    let s = if hits.len() == 1 { "" } else { "s" };
    let mut lines = vec![format!("Found {} result{s} for \"{query}\":\n", hits.len())];
    lines.extend(hits.iter().map(|h| {
        let percent = (h.score * 100.0).round() as i64;
        format!("{} {percent}% {} - {}", h.docid, h.file, h.title)
    }));
    lines.join("\n")
}

/// Document text under a comment with the context that applies to it.
fn with_context(text: String, context: Option<&str>) -> String {
    match context {
        Some(ctx) => format!("<!-- Context: {ctx} -->\n\n{text}"),
        None => text,
    }
}

fn markdown(text: String, uri: String) -> ResourceContents {
    ResourceContents::text(text, uri).with_mime_type("text/markdown")
}

/// A document in a tool result.
fn document(text: String, context: Option<&str>, display_path: &str) -> ContentBlock {
    let uri = format!("qmd://{}", encode_qmd_path(display_path));
    ContentBlock::resource(markdown(with_context(text, context), uri))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct GetArgs {
    file: String,
    from_line: Option<usize>,
    max_lines: Option<usize>,
    #[serde(default)]
    line_numbers: bool,
}

/// Split `file.md:100` into the path and the line. A number too large to be a
/// line still counts as one (past the end of any file).
fn split_line_suffix(file: &str) -> (&str, Option<usize>) {
    match file.rsplit_once(':') {
        Some((path, n)) if !n.is_empty() && n.bytes().all(|b| b.is_ascii_digit()) => {
            (path, Some(n.parse().unwrap_or(usize::MAX)))
        }
        _ => (file, None),
    }
}

fn get(store: &RqmdStore, args: GetArgs) -> Result<CallToolResult, McpError> {
    let (path, from_line) = match args.from_line {
        Some(n) => (args.file.as_str(), Some(n)),
        None => split_line_suffix(&args.file),
    };
    let from_line = from_line.map(|n| n.max(1));
    let found = match store.get(path, false, None).map_err(internal)? {
        FindDocumentOutcome::Found(d) => d,
        FindDocumentOutcome::NotFound(nf) => {
            let mut msg = format!("Document not found: {}", args.file);
            if !nf.similar_files.is_empty() {
                msg.push_str("\n\nDid you mean one of these?");
                for similar in &nf.similar_files {
                    msg.push_str(&format!("\n  - {similar}"));
                }
            }
            return Ok(CallToolResult::error(vec![ContentBlock::text(msg)]));
        }
    };
    let mut text = store
        .get_document_body(&found.filepath, from_line, args.max_lines, None)
        .map_err(internal)?
        .unwrap_or_default();
    if args.line_numbers {
        text = add_line_numbers(&text, from_line);
    }
    Ok(CallToolResult::success(vec![document(
        text,
        found.context.as_deref(),
        &found.display_path,
    )]))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct MultiGetArgs {
    pattern: String,
    max_lines: Option<usize>,
    max_bytes: Option<usize>,
    #[serde(default)]
    line_numbers: bool,
}

fn multi_get(store: &RqmdStore, args: MultiGetArgs) -> Result<CallToolResult, McpError> {
    // 0 means the default, not "skip everything".
    let max_bytes = args
        .max_bytes
        .filter(|&n| n != 0)
        .unwrap_or(DEFAULT_MAX_BYTES);
    let bundle = store
        .multi_get(&args.pattern, true, Some(max_bytes), None)
        .map_err(internal)?;
    if bundle.docs.is_empty() && bundle.errors.is_empty() {
        let msg = format!("No files matched pattern: {}", args.pattern);
        return Ok(CallToolResult::error(vec![ContentBlock::text(msg)]));
    }
    let mut content = vec![];
    if !bundle.errors.is_empty() {
        let errors = bundle.errors.join("\n");
        content.push(ContentBlock::text(format!("Errors:\n{errors}")));
    }
    content.extend(bundle.docs.into_iter().map(|doc| match doc {
        MultiGetResult::Skipped {
            display_path,
            skip_reason,
            ..
        } => ContentBlock::text(format!(
            "[SKIPPED: {display_path} - {skip_reason}. Use 'get' with file=\"{display_path}\" to retrieve.]"
        )),
        MultiGetResult::Found(d) => {
            let mut text = d.body.unwrap_or_default();
            if let Some(max) = args.max_lines {
                text = truncate_lines(&text, max);
            }
            if args.line_numbers {
                text = add_line_numbers(&text, None);
            }
            document(text, d.context.as_deref(), &d.display_path)
        }
    }));
    Ok(CallToolResult::success(content))
}

fn truncate_lines(text: &str, max: usize) -> String {
    let lines: Vec<&str> = text.split('\n').collect();
    if lines.len() <= max {
        return text.to_string();
    }
    format!(
        "{}\n\n[... truncated {} more lines]",
        lines[..max].join("\n"),
        lines.len() - max
    )
}

fn status(store: &RqmdStore) -> Result<CallToolResult, McpError> {
    let status = store.status(None).map_err(internal)?;
    let collections: Vec<Value> = status
        .collections
        .iter()
        .map(|c| {
            json!({
                "name": c.name,
                "path": c.path,
                "pattern": c.pattern,
                "documents": c.documents,
                "lastUpdated": c.last_updated,
            })
        })
        .collect();
    let data = json!({
        "totalDocuments": status.total_documents,
        "needsEmbedding": status.needs_embedding,
        "hasVectorIndex": status.has_vector_index,
        "collections": collections,
    });
    Ok(structured(status_summary(&status), data))
}

fn status_summary(status: &IndexStatus) -> String {
    let mut lines = vec![
        "RQMD Index Status:".to_string(),
        format!("  Total documents: {}", status.total_documents),
        format!("  Needs embedding: {}", status.needs_embedding),
        format!(
            "  Vector index: {}",
            if status.has_vector_index { "yes" } else { "no" }
        ),
        format!("  Collections: {}", status.collections.len()),
    ];
    lines.extend(status.collections.iter().map(|c| {
        let path = c.path.as_deref().unwrap_or("null");
        format!("    - {}: {path} ({} docs)", c.name, c.documents)
    }));
    lines.join("\n")
}

/// Read a document as a resource: always with line numbers. `path` is the
/// decoded path in `uri`, which the answer repeats.
pub fn read_resource(
    store: &RqmdStore,
    path: &str,
    uri: String,
) -> Result<ReadResourceResult, McpError> {
    let contents = match store.get(path, true, None).map_err(internal)? {
        FindDocumentOutcome::Found(doc) => {
            let text = add_line_numbers(doc.body.as_deref().unwrap_or(""), None);
            markdown(with_context(text, doc.context.as_deref()), uri)
        }
        FindDocumentOutcome::NotFound(_) => {
            ResourceContents::text(format!("Document not found: {path}"), uri)
        }
    };
    Ok(ReadResourceResult::new(vec![contents]))
}
