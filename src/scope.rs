//! What a collection indexes: the decision the engine's indexer makes, for
//! `/file` (serves nothing else) and the watcher (reacts to nothing else).
//!
//! Both indexers skip dot names, a few build and dependency directories and
//! the collection's `ignore` patterns, take what matches `pattern`, and
//! neither index nor follow symlinks. They read globs differently:
//!   * builtin mirrors rqmd-core 0.2.1 `store/reindex.rs` with the crates it
//!     uses: gitignore-style excludes (`ignore`), and a `*` in `pattern` that
//!     also matches `/` (`globset`'s default);
//!   * external mirrors qmd's fast-glob: `*` stops at `/` in both, and
//!     `pattern` may be a comma-separated list.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use globset::{GlobBuilder, GlobMatcher, GlobSet, GlobSetBuilder};
use ignore::overrides::{Override, OverrideBuilder};

use crate::config::EngineKind;

/// Directories both indexers always skip.
const EXCLUDED_DIRS: &[&str] = &["node_modules", ".git", ".cache", "vendor", "dist", "build"];

/// Collection name -> what it covers.
pub type Collections = BTreeMap<String, Scope>;

#[derive(Debug, Clone)]
pub struct Scope {
    pub root: PathBuf,
    include: GlobMatcher,
    exclude: Exclude,
}

#[derive(Debug, Clone)]
enum Exclude {
    Gitignore(Override),
    Globs(GlobSet),
}

impl Scope {
    pub fn new(
        kind: EngineKind,
        root: &Path,
        pattern: &str,
        ignore: &[String],
    ) -> Result<Scope, String> {
        let external = kind == EngineKind::External;
        let glob = |p: &str| {
            GlobBuilder::new(p)
                .literal_separator(external)
                .build()
                .map_err(|e| e.to_string())
        };
        let builtin = EXCLUDED_DIRS.iter().map(|d| format!("**/{d}/**"));
        let excludes: Vec<String> = builtin.chain(ignore.iter().cloned()).collect();
        let exclude = if external {
            let mut set = GlobSetBuilder::new();
            for p in &excludes {
                set.add(glob(p)?);
            }
            Exclude::Globs(set.build().map_err(|e| e.to_string())?)
        } else {
            let mut set = OverrideBuilder::new(root);
            for p in &excludes {
                set.add(&format!("!{p}")).map_err(|e| e.to_string())?;
            }
            Exclude::Gitignore(set.build().map_err(|e| e.to_string())?)
        };
        let include = if external && pattern.contains(',') {
            glob(&format!("{{{}}}", pattern.replace(", ", ",")))?
        } else {
            glob(pattern)?
        };
        Ok(Scope {
            root: root.to_path_buf(),
            include: include.compile_matcher(),
            exclude,
        })
    }

    /// Would the indexer index a regular file at `rel` (relative to the root)?
    pub fn indexes(&self, rel: &Path) -> bool {
        self.reaches(rel) && self.include.is_match(slashed(rel))
    }

    /// Would the indexer get to a file at `rel`, whatever its extension? Its
    /// walk stops at the first excluded directory above it.
    pub fn reaches(&self, rel: &Path) -> bool {
        !slashed(rel).split('/').any(|seg| seg.starts_with('.'))
            && !self.excluded(rel, false)
            && !rel
                .ancestors()
                .skip(1)
                .filter(|dir| !dir.as_os_str().is_empty())
                .any(|dir| self.excluded(dir, true))
    }

    /// Can there be anything indexed in the directory `rel`? (`**/.git/**`
    /// excludes what is in `.git`, not `.git`, so ask about a file in it.)
    pub fn enters(&self, rel: &Path) -> bool {
        self.reaches(&rel.join("\u{7f}"))
    }

    fn excluded(&self, rel: &Path, is_dir: bool) -> bool {
        match &self.exclude {
            Exclude::Gitignore(o) => o.matched(self.root.join(rel), is_dir).is_ignore(),
            Exclude::Globs(g) => g.is_match(slashed(rel)),
        }
    }
}

fn slashed(rel: &Path) -> String {
    rel.to_string_lossy().replace('\\', "/")
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// A collection with the default pattern, as the builtin engine reads it.
    pub fn markdown(root: &Path) -> Scope {
        Scope::new(EngineKind::Builtin, root, "**/*.md", &[]).unwrap()
    }

    fn scope(kind: EngineKind, pattern: &str, ignore: &[&str]) -> Scope {
        let ignore: Vec<String> = ignore.iter().map(|s| s.to_string()).collect();
        Scope::new(kind, Path::new("/data/notes"), pattern, &ignore).unwrap()
    }

    fn check(s: &Scope, yes: &[&str], no: &[&str]) {
        for p in yes {
            assert!(s.indexes(Path::new(p)), "{p}");
        }
        for p in no {
            assert!(!s.indexes(Path::new(p)), "{p}");
        }
    }

    #[test]
    fn pattern_ignore_and_builtin_excludes() {
        let excluded = [
            ".env",
            "a.png",
            "A.MD",
            ".git/x.md",
            "x/.obsidian/y.md",
            "x/.hidden.md",
            "node_modules/p/README.md",
            "x/dist/r.md",
            "drafts/a.md",
        ];
        for kind in [EngineKind::Builtin, EngineKind::External] {
            let s = scope(kind, "**/*.{md,txt}", &["drafts/**"]);
            check(
                &s,
                &["a.md", "x/y/b.txt", "build.md", "x/drafts/a.md", "a...b.md"],
                &excluded,
            );
        }
    }

    #[test]
    fn builtin_globs_are_gitignore_style() {
        let s = scope(
            EngineKind::Builtin,
            "*.md",
            &["drafts/", "*.tmp.md", "/top.md"],
        );
        check(
            &s,
            &["a.md", "x/a.md", "x/top.md"],
            &["x/drafts/y/a.md", "x/a.tmp.md", "top.md"],
        );
    }

    #[test]
    fn external_globs_are_fast_glob_style() {
        let s = scope(
            EngineKind::External,
            "*.md, docs/**/*.txt",
            &["*.tmp.md", "docs/old"],
        );
        check(
            &s,
            &["a.md", "docs/a.txt", "docs/x/a.txt"],
            &["x/a.md", "a.tmp.md", "docs/old/a.txt"],
        );
        // a slash-less pattern only applies at the top
        check(
            &scope(EngineKind::External, "**/*.md", &["*.tmp.md"]),
            &["x/a.tmp.md"],
            &["a.tmp.md"],
        );
    }

    #[test]
    fn bad_patterns_are_errors() {
        for kind in [EngineKind::Builtin, EngineKind::External] {
            let new = |p: &str, i: &[String]| Scope::new(kind, Path::new("/x"), p, i);
            assert!(new("**/*.{md", &[]).is_err());
            assert!(new("**/*.md", &["a[".into()]).is_err());
        }
    }
}
