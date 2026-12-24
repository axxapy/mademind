//! Which collections a request may see. The auth layer decides it from the
//! config and puts it into the request's extensions; whoever answers with
//! notes, or with anything about them, takes it from there. A request without
//! one is an error, never full access.

use std::sync::Arc;

use crate::scope::Collections;

#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub enum Access {
    /// Everything, collections added later included.
    All,
    /// These collections (sorted); empty = nothing.
    Only(Arc<[String]>),
}

impl From<&[String]> for Access {
    fn from(list: &[String]) -> Self {
        if list == ["*"] {
            return Access::All;
        }
        let mut names = list.to_vec();
        names.sort();
        names.dedup();
        Access::Only(names.into())
    }
}

impl Access {
    /// A `collections` list from the config: `["*"]`, or names from `known`.
    pub fn parse(list: &[String], known: &Collections) -> Result<Access, String> {
        let access = Access::from(list);
        if access == Access::All {
            return Ok(access);
        }
        if list.iter().any(|name| name == "*") {
            return Err("\"*\" means every collection and must be the only entry".into());
        }
        if let Some(name) = list.iter().find(|name| !known.contains_key(*name)) {
            return Err(format!(
                "unknown collection {name:?} (exact names only; there are: {})",
                known.keys().cloned().collect::<Vec<_>>().join(", ")
            ));
        }
        Ok(access)
    }

    /// The names it is limited to; None = no limit.
    pub fn names(&self) -> Option<&[String]> {
        match self {
            Access::All => None,
            Access::Only(names) => Some(names),
        }
    }

    pub fn allows(&self, collection: &str) -> bool {
        self.names()
            .is_none_or(|names| names.iter().any(|name| name == collection))
    }
}
