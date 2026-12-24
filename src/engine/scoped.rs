//! The index as one request may see it. MCP and REST handlers only get at the
//! store through here, so none of them can forget whose request it answers.

use rmcp::ErrorData as McpError;
use rqmd_core::{
    FindDocumentOutcome, HybridQueryResult, IndexStatus, MultiGetBundle, RqmdStore, SearchOptions,
};
use tokio::runtime::Runtime;

use super::worker::StoreThread;
use crate::access::Access;

/// The store thread that serves requests.
#[derive(Clone)]
pub struct Queries(StoreThread);

impl Queries {
    pub fn new(thread: StoreThread) -> Self {
        Queries(thread)
    }

    /// Run `f` on the store's thread, with what `access` allows of the index.
    pub async fn run<T: Send + 'static>(
        &self,
        access: Access,
        f: impl FnOnce(ScopedStore, &Runtime) -> Result<T, McpError> + Send + 'static,
    ) -> Result<T, McpError> {
        let scoped = move |store: &mut RqmdStore, rt: &Runtime| {
            let access = &access;
            f(ScopedStore { store, access }, rt)
        };
        // An error here: the thread ended (it panicked).
        self.0
            .run(scoped)
            .await
            .map_err(|_| McpError::internal_error("rqmd store worker is unavailable", None))?
    }
}

/// Collections a search may use: all of them allowed.
pub struct Selected(Vec<String>);

#[derive(Clone, Copy)]
pub struct ScopedStore<'a> {
    store: &'a RqmdStore,
    access: &'a Access,
}

impl ScopedStore<'_> {
    /// The collections to search for a request that names `asked`; without any,
    /// those included by default. One that isn't allowed and one that doesn't
    /// exist are the same error.
    pub fn select(&self, asked: Option<&[String]>) -> Result<Selected, McpError> {
        let mut allowed = self.store.list_collections().map_err(internal)?;
        allowed.retain(|c| self.access.allows(&c.name));
        let Some(asked) = asked.filter(|names| !names.is_empty()) else {
            allowed.retain(|c| c.include_by_default);
            return Ok(Selected(allowed.into_iter().map(|c| c.name).collect()));
        };
        match asked
            .iter()
            .find(|n| !allowed.iter().any(|c| c.name == **n))
        {
            Some(name) => Err(McpError::invalid_params(
                format!("unknown collection: {name}"),
                None,
            )),
            None => Ok(Selected(asked.to_vec())),
        }
    }

    pub async fn search(
        &self,
        collections: Selected,
        opts: SearchOptions,
    ) -> Result<Vec<HybridQueryResult>, McpError> {
        let opts = SearchOptions {
            collection: None,
            collections: Some(collections.0),
            ..opts
        };
        self.store.search(opts).await.map_err(internal)
    }

    pub fn get(&self, path: &str, include_body: bool) -> Result<FindDocumentOutcome, McpError> {
        self.store
            .get(path, include_body, self.access.names())
            .map_err(internal)
    }

    pub fn body(
        &self,
        path: &str,
        from_line: Option<usize>,
        max_lines: Option<usize>,
    ) -> Result<Option<String>, McpError> {
        self.store
            .get_document_body(path, from_line, max_lines, self.access.names())
            .map_err(internal)
    }

    pub fn multi_get(&self, pattern: &str, max_bytes: usize) -> Result<MultiGetBundle, McpError> {
        self.store
            .multi_get(pattern, true, Some(max_bytes), self.access.names())
            .map_err(internal)
    }

    pub fn status(&self) -> Result<IndexStatus, McpError> {
        self.store.status(self.access.names()).map_err(internal)
    }
}

fn internal(e: impl ToString) -> McpError {
    McpError::internal_error(e.to_string(), None)
}
