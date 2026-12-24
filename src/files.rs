//! GET /file?path=... — serve a note to clients without the notes mounted.
//! Only what a collection indexes (src/scope.rs); anything else is refused.
//! `path` is either absolute (inside a collection's root) or a search hit's
//! own path: `<collection>/<rel>` or `qmd://<collection>/<rel>`. A collection
//! that the request may not see is no collection here.

use std::fs;
use std::path::{Component, Path, PathBuf};

use axum::http::{header, StatusCode};
use axum::response::{IntoResponse, Response};

use crate::access::Access;
use crate::scope::{Collections, Scope};

pub const MAX_FILE_BYTES: u64 = 2 * 1024 * 1024;

/// Percent-decode (and '+' -> space, query-string style).
fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out: Vec<u8> = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        match b[i] {
            b'+' => {
                out.push(b' ');
                i += 1;
            }
            b'%' if i + 2 < b.len() => {
                let h = (b[i + 1] as char).to_digit(16);
                let l = (b[i + 2] as char).to_digit(16);
                match (h, l) {
                    (Some(h), Some(l)) => {
                        out.push((h * 16 + l) as u8);
                        i += 3;
                    }
                    _ => {
                        out.push(b'%');
                        i += 1;
                    }
                }
            }
            c => {
                out.push(c);
                i += 1;
            }
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// `rel` as a path that can only point below what it is joined to: no `..`,
/// and nothing absolute (`Path::join` would drop the root for `/etc/passwd`
/// or, on Windows, `C:\x`).
fn relative(rel: &str) -> Option<PathBuf> {
    let mut out = PathBuf::new();
    for c in Path::new(rel).components() {
        match c {
            Component::Normal(name) => out.push(name),
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return None,
        }
    }
    (!out.as_os_str().is_empty()).then_some(out)
}

/// A file a request may mean: `rel` below the root of collection `name`
/// (empty = the root itself, for a collection that is a single file).
#[derive(Debug)]
struct Target<'a> {
    name: &'a str,
    scope: &'a Scope,
    rel: PathBuf,
}

/// Every collection path `raw` can stand for. Empty for anything outside the
/// collections that `access` allows, including `..` traversal (also after percent-decoding, so
/// `%2e%2e` does not bypass the check). Looks at the text only.
fn targets<'a>(raw: &str, collections: &'a Collections, access: &Access) -> Vec<Target<'a>> {
    let p = percent_decode(raw);
    if let Some(abs) = p.strip_prefix('/') {
        // Absolute: a root itself or below one (collections can overlap).
        return collections
            .iter()
            .filter(|(name, _)| access.allows(name))
            .filter_map(|(name, scope)| {
                let root = scope.root.to_string_lossy();
                let below = abs.strip_prefix(root.trim_matches('/'))?;
                let rel = match below.strip_prefix('/') {
                    Some(rest) => relative(rest)?,
                    None if below.is_empty() => PathBuf::new(),
                    None => return None,
                };
                Some(Target { name, scope, rel })
            })
            .collect();
    }
    // A search hit: <collection>/<rel>, optionally qmd://-prefixed.
    let hit = p.strip_prefix("qmd://").unwrap_or(&p);
    hit.split_once('/')
        .filter(|(name, _)| access.allows(name))
        .and_then(|(name, rel)| {
            let (name, scope) = collections.get_key_value(name)?;
            let rel = relative(rel)?;
            Some(Target { name, scope, rel })
        })
        .into_iter()
        .collect()
}

#[derive(Debug, PartialEq, Eq)]
enum Refusal {
    /// Not something the collection indexes; says nothing about whether it exists.
    Forbidden,
    Missing,
}

impl Target<'_> {
    /// The file on disk (canonical path) and its real path in the collection,
    /// if the indexer would index it.
    fn locate(&self) -> Result<(PathBuf, PathBuf), Refusal> {
        let single_file = self.rel.as_os_str().is_empty();
        if !single_file && !self.scope.indexes(&self.rel) {
            return Err(Refusal::Forbidden);
        }
        // The indexer neither follows nor indexes symlinks below the root.
        let mut path = self.scope.root.clone();
        for part in self.rel.components() {
            path.push(part);
            match fs::symlink_metadata(&path) {
                Ok(m) if m.is_symlink() => return Err(Refusal::Forbidden),
                Ok(_) => {}
                Err(_) => return Err(Refusal::Missing),
            }
        }
        // Second line of defence, on what the filesystem says the file is:
        // it lies in the root (which may be a symlink itself), and its name as
        // stored passes too (`GET` of another case on a case-insensitive disk).
        let real = path.canonicalize().map_err(|_| Refusal::Missing)?;
        let root = self
            .scope
            .root
            .canonicalize()
            .map_err(|_| Refusal::Missing)?;
        let rel = real
            .strip_prefix(root)
            .map_err(|_| Refusal::Forbidden)?
            .to_path_buf();
        if !single_file && !self.scope.indexes(&rel) {
            return Err(Refusal::Forbidden);
        }
        Ok((real, rel))
    }
}

/// The file `raw` names: canonical path, and `<collection>/<rel>` with its
/// real name (just `<collection>` when the root is the file itself).
fn resolve(
    raw: &str,
    collections: &Collections,
    access: &Access,
) -> Result<(PathBuf, String), Refusal> {
    let mut refusal = Refusal::Forbidden;
    for t in targets(raw, collections, access) {
        let found = t.locate();
        // The engine normalises the paths it returns (e.g. `AGENT_MEMORY.md` ->
        // `AGENT-MEMORY.md`); map such a hit back to the file on disk.
        #[cfg(feature = "builtin-engine")]
        let found = found.or_else(|refused| {
            let root = &t.scope.root;
            let at = |path: &Path| {
                let rel = path.strip_prefix(root).ok()?.to_path_buf();
                Target { rel, ..t }.locate().ok()
            };
            find_by_handle(root, &t.rel.to_string_lossy(), &|p| at(p).is_some())
                .and_then(|p| at(&p))
                .ok_or(refused)
        });
        match found {
            Ok((real, rel)) if rel.as_os_str().is_empty() => return Ok((real, t.name.into())),
            Ok((real, rel)) => return Ok((real, format!("{}/{}", t.name, rel.to_string_lossy()))),
            Err(Refusal::Missing) => refusal = Refusal::Missing,
            Err(Refusal::Forbidden) => {}
        }
    }
    Err(refusal)
}

/// The file below `root` that the engine lists as `rel`: walks the tree along
/// `rel`, matching real names first, then rqmd "handles" (its normalised
/// names), and backtracks when a match leads nowhere (`a_b/` next to `a-b/`).
/// `accept` has the last word on a file.
#[cfg(feature = "builtin-engine")]
pub(crate) fn find_by_handle(
    root: &Path,
    rel: &str,
    accept: &dyn Fn(&Path) -> bool,
) -> Option<PathBuf> {
    use rqmd_core::store::docid::handelize;

    fn walk(dir: &Path, want: &[&str], accept: &dyn Fn(&Path) -> bool) -> Option<PathBuf> {
        let mut entries: Vec<(bool, String, PathBuf)> = fs::read_dir(dir)
            .ok()?
            .flatten()
            .map(|e| {
                let name = e.file_name().to_string_lossy().into_owned();
                (name != want[0], name, e.path())
            })
            .collect();
        entries.sort();
        entries.into_iter().find_map(|(_, name, path)| {
            if path.is_dir() {
                // As a directory: whatever precedes "x" in "<name>/x". That can
                // be no segment at all ("---") or several ("a___b" -> "a/b").
                let handle = handelize(&format!("{name}/x")).ok()?;
                let mut parts: Vec<&str> = handle.split('/').collect();
                parts.pop();
                if parts.is_empty() && path.is_symlink() {
                    return None; // could lead back here without end
                }
                let by_name = (want[0] == name && want.len() > 1).then_some(1);
                let by_handle =
                    (want.len() > parts.len() && want.starts_with(&parts)).then_some(parts.len());
                by_name
                    .into_iter()
                    .chain(by_handle.filter(|n| by_name != Some(*n)))
                    .find_map(|n| walk(&path, &want[n..], accept))
            } else {
                let want = want.join("/");
                (name == want || handelize(&name).is_ok_and(|h| h == want))
                    .then_some(path)
                    .filter(|p| accept(p))
            }
        })
    }
    walk(root, &rel.split('/').collect::<Vec<_>>(), accept)
}

/// Header naming the served file's real path inside its collection
/// (`<collection>/<rel>`, percent-encoded): hit paths are normalised, and
/// clients need the real name to find or edit the file.
pub const FILE_HEADER: &str = "x-mademind-file";

/// Percent-encode everything but unreserved characters and `/`, so any file
/// name fits in a header value.
fn pct_encode(s: &str) -> String {
    s.bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' | b'/' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

/// Serve a validated file: 404 / 413 / 200 + content-type.
fn serve_file_bytes(target: &Path) -> Response {
    let Ok(meta) = fs::metadata(target) else {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    };
    if !meta.is_file() {
        return (StatusCode::NOT_FOUND, "not found").into_response();
    }
    if meta.len() > MAX_FILE_BYTES {
        return (StatusCode::PAYLOAD_TOO_LARGE, "too large").into_response();
    }
    match fs::read(target) {
        Ok(bytes) => ([(header::CONTENT_TYPE, "text/plain; charset=utf-8")], bytes).into_response(),
        Err(_) => (StatusCode::NOT_FOUND, "not found").into_response(),
    }
}

/// `query` is the raw query string; only a leading `path=` is accepted.
pub fn handle_file(query: Option<&str>, collections: &Collections, access: &Access) -> Response {
    let Some(q) = query.and_then(|q| q.strip_prefix("path=")) else {
        return (StatusCode::BAD_REQUEST, "missing path").into_response();
    };
    let (target, name) = match resolve(q, collections, access) {
        Ok(found) => found,
        Err(Refusal::Forbidden) => return (StatusCode::FORBIDDEN, "forbidden").into_response(),
        Err(Refusal::Missing) => return (StatusCode::NOT_FOUND, "not found").into_response(),
    };
    let mut resp = serve_file_bytes(&target);
    if resp.status() == StatusCode::OK {
        if let Ok(v) = header::HeaderValue::from_str(&pct_encode(&name)) {
            resp.headers_mut().insert(FILE_HEADER, v);
        }
    }
    resp
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::EngineKind;
    use crate::scope::tests::markdown;
    use std::collections::BTreeMap;

    fn handle_file(query: Option<&str>, collections: &Collections) -> Response {
        super::handle_file(query, collections, &Access::All)
    }

    #[cfg(feature = "builtin-engine")]
    fn resolve(raw: &str, collections: &Collections) -> Result<(PathBuf, String), Refusal> {
        super::resolve(raw, collections, &Access::All)
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mademind-files-{}-{}", tag, std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn collections<const N: usize>(roots: [(String, PathBuf); N]) -> Collections {
        BTreeMap::from(roots.map(|(name, root)| (name, markdown(&root))))
    }

    /// What `raw` stands for, before looking at the disk.
    fn resolve_data_path(raw: &str, collections: &Collections) -> Option<PathBuf> {
        targets(raw, collections, &Access::All)
            .iter()
            .map(|t| t.scope.root.join(&t.rel))
            .next()
    }

    fn roots() -> Collections {
        collections([
            ("notes".into(), PathBuf::from("/data/notes")),
            ("soul".into(), PathBuf::from("/data/agent/SOUL.md")),
        ])
    }

    /// Collections can overlap: a file is served as part of an allowed one, by
    /// its rules.
    #[test]
    fn other_collections_take_no_part() {
        let d = tmpdir("access");
        fs::create_dir_all(d.join("inner/drafts")).unwrap();
        fs::write(d.join("top.md"), "top").unwrap();
        fs::write(d.join("inner/a.md"), "a").unwrap();
        fs::write(d.join("inner/drafts/b.md"), "b").unwrap();
        let mut both = collections([
            ("outer".into(), d.clone()),
            ("inner".into(), d.join("inner")),
        ]);
        let outer = Scope::new(EngineKind::Builtin, &d, "**/*.md", &["drafts/".into()]);
        both.insert("outer".into(), outer.unwrap());
        let get = |only: &str, path: &str| {
            let access = Access::from([only.to_string()].as_slice());
            let r = super::handle_file(Some(&format!("path={path}")), &both, &access);
            let name = r.headers().get(FILE_HEADER);
            (
                r.status().as_u16(),
                name.map(|v| v.to_str().unwrap().to_string()),
            )
        };
        let abs = |rel: &str| format!("{}/{rel}", d.display());
        let ok = |name: &str| (200, Some(name.to_string()));
        assert_eq!(get("inner", &abs("inner/a.md")), ok("inner/a.md"));
        assert_eq!(get("outer", &abs("inner/a.md")), ok("outer/inner/a.md"));
        assert_eq!(
            get("inner", &abs("inner/drafts/b.md")),
            ok("inner/drafts/b.md")
        );
        for (only, path) in [
            ("inner", abs("top.md")),
            ("inner", abs("missing.md")),
            ("inner", "outer/top.md".into()),
            ("inner", "qmd://outer/top.md".into()),
            ("inner", "outer%2Ftop.md".into()),
            ("inner", "nope/top.md".into()),
            // left out by the only collection allowed
            ("outer", abs("inner/drafts/b.md")),
            ("outer", "inner/drafts/b.md".into()),
        ] {
            assert_eq!(get(only, &path), (403, None), "{only}: {path}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn decode_plain_percent_plus_and_invalid() {
        assert_eq!(percent_decode("abc/def.md"), "abc/def.md");
        assert_eq!(percent_decode("%41%2Fb+c"), "A/b c");
        assert_eq!(percent_decode("%D0%BF"), "п");
        assert_eq!(percent_decode("100%z"), "100%z");
        assert_eq!(percent_decode("trailing%"), "trailing%");
        assert_eq!(percent_decode("a%4"), "a%4");
    }

    #[test]
    fn resolve_inside_roots() {
        assert_eq!(
            resolve_data_path("/data/notes/ai/rules.md", &roots()),
            Some(PathBuf::from("/data/notes/ai/rules.md"))
        );
        assert_eq!(
            resolve_data_path("/data/agent/SOUL.md", &roots()),
            Some(PathBuf::from("/data/agent/SOUL.md"))
        );
        assert_eq!(
            resolve_data_path("/data/notes/my%20note.md", &roots()),
            Some(PathBuf::from("/data/notes/my note.md"))
        );
    }

    #[test]
    fn resolve_search_hit_paths() {
        let want = Some(PathBuf::from("/data/notes/ai/rules.md"));
        assert_eq!(resolve_data_path("notes/ai/rules.md", &roots()), want);
        assert_eq!(resolve_data_path("qmd://notes/ai/rules.md", &roots()), want);
        assert_eq!(
            resolve_data_path("qmd%3A%2F%2Fnotes%2Fai%2Frules.md", &roots()),
            want
        );
        assert_eq!(resolve_data_path("other/a.md", &roots()), None);
        assert_eq!(resolve_data_path("notes", &roots()), None);
        assert_eq!(resolve_data_path("notes/", &roots()), None);
        assert_eq!(resolve_data_path("notes//etc/passwd", &roots()), None);
        assert_eq!(resolve_data_path("notes/../x.md", &roots()), None);
    }

    #[cfg(feature = "builtin-engine")]
    #[test]
    fn resolve_maps_normalised_hit_paths_to_disk_names() {
        let d = tmpdir("handle");
        fs::create_dir_all(d.join("My Specs")).unwrap();
        fs::write(d.join("My Specs/AGENT_MEMORY QMD.md"), "spec").unwrap();
        let rts = collections([("notes".into(), d.clone())]);
        let want = d.join("My Specs/AGENT_MEMORY QMD.md");
        let on_disk = |raw: &str, c| resolve(raw, c).ok().map(|(path, _)| path);
        // literal path still works
        assert_eq!(
            on_disk("notes/My Specs/AGENT_MEMORY QMD.md", &rts),
            Some(want.clone())
        );
        // the engine's normalised form of it resolves to the same file
        let handle = rqmd_core::store::docid::handelize("My Specs/AGENT_MEMORY QMD.md").unwrap();
        assert_ne!(handle, "My Specs/AGENT_MEMORY QMD.md");
        assert_eq!(on_disk(&format!("notes/{handle}"), &rts), Some(want));
        assert_eq!(
            handle_file(Some(&format!("path=notes/{handle}")), &rts).status(),
            200
        );
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn resolve_rejects_outside_and_traversal() {
        assert_eq!(resolve_data_path("/etc/passwd", &roots()), None);
        assert_eq!(resolve_data_path("/data/notesX/foo.md", &roots()), None);
        assert_eq!(resolve_data_path("/data/notes/../.ssh/id", &roots()), None);
        assert_eq!(
            resolve_data_path("/data/notes/%2e%2e/.ssh/id", &roots()),
            None
        );
        assert_eq!(resolve_data_path("", &roots()), None);
        assert_eq!(resolve_data_path("/", &roots()), None);
    }

    #[test]
    fn resolve_rejects_absolute_remainders() {
        // Path::join with an absolute path would replace the root.
        for raw in [
            "/data/notes//etc/passwd",
            "/data/notes///etc/passwd",
            "/data/notes/%2Fetc/passwd",
            "/data/notes%2F%2Fetc/passwd",
            "/data/agent/SOUL.md//etc/passwd",
            "notes//etc/passwd",
            "notes/%2Fetc/passwd",
            "qmd://notes//etc/passwd",
            "/data/notes/a/../../x.md",
            "notes/..",
        ] {
            assert_eq!(resolve_data_path(raw, &roots()), None, "{raw}");
        }
        // A root written with a trailing slash behaves the same.
        let rts = collections([("notes".into(), PathBuf::from("/data/notes/"))]);
        assert_eq!(resolve_data_path("/data/notes//etc/passwd", &rts), None);
        assert_eq!(
            resolve_data_path("/data/notes/a.md", &rts),
            Some(PathBuf::from("/data/notes/a.md"))
        );
    }

    #[test]
    fn dots_inside_a_name_are_not_traversal() {
        assert_eq!(
            resolve_data_path("notes/wait...what.md", &roots()),
            Some(PathBuf::from("/data/notes/wait...what.md"))
        );
        assert_eq!(
            resolve_data_path("/data/notes/a..b/c.md", &roots()),
            Some(PathBuf::from("/data/notes/a..b/c.md"))
        );
    }

    #[cfg(unix)]
    #[test]
    fn files_must_really_lie_in_the_root() {
        use std::os::unix::fs::symlink;
        let d = tmpdir("real");
        fs::create_dir_all(d.join("notes")).unwrap();
        fs::write(d.join("notes/a.md"), "alpha").unwrap();
        fs::write(d.join("secret.md"), "secret").unwrap();
        symlink(d.join("secret.md"), d.join("notes/link.md")).unwrap();
        symlink(d.join("notes"), d.join("notes-link")).unwrap();
        symlink(d.join("notes/a.md"), d.join("file-link.md")).unwrap();
        let rts = collections([
            ("notes".into(), d.join("notes")),
            ("linked".into(), d.join("notes-link")),
            ("one".into(), d.join("file-link.md")),
        ]);
        let get = |q: String| handle_file(Some(&format!("path={q}")), &rts).status();
        let dp = d.display();
        assert_eq!(get("notes/link.md".into()), 403);
        assert_eq!(get(format!("{dp}/notes/link.md")), 403);
        assert_eq!(get("linked/link.md".into()), 403);
        // roots that are symlinks still work
        assert_eq!(get("linked/a.md".into()), 200);
        assert_eq!(get(format!("{dp}/notes-link/a.md")), 200);
        assert_eq!(get(format!("{dp}/file-link.md")), 200);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn only_what_the_collection_indexes() {
        let d = tmpdir("indexed");
        for f in [
            "a.md",
            "wait...what.md",
            ".env",
            "credentials.json",
            ".git/config.md",
            "node_modules/x/README.md",
            "drafts/b.md",
        ] {
            fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            fs::write(d.join(f), "x").unwrap();
        }
        let scope = |ignore: &[String]| {
            Scope::new(crate::config::EngineKind::Builtin, &d, "**/*.md", ignore).unwrap()
        };
        let rts = BTreeMap::from([("n".to_string(), scope(&["drafts/**".into()]))]);
        let get = |p: &str| {
            let hit = handle_file(Some(&format!("path=n/{p}")), &rts).status();
            let abs = handle_file(Some(&format!("path={}/{p}", d.display())), &rts).status();
            assert_eq!(hit, abs, "{p}");
            hit
        };
        assert_eq!(get("a.md"), 200);
        assert_eq!(get("wait...what.md"), 200);
        assert_eq!(get("no-such.md"), 404);
        // Refused alike whether they exist or not.
        for p in [
            ".env",
            ".envrc",
            "credentials.json",
            "missing.json",
            ".git/config.md",
            ".git/missing.md",
            "node_modules/x/README.md",
            "node_modules/x/missing.md",
            "drafts/b.md",
            "drafts/missing.md",
        ] {
            assert_eq!(get(p), 403, "{p}");
        }
        // Served when another collection covers it.
        let both = BTreeMap::from([
            ("a".to_string(), scope(&["drafts/**".into()])),
            ("b".to_string(), scope(&[])),
        ]);
        let r = handle_file(Some(&format!("path={}/drafts/b.md", d.display())), &both);
        assert_eq!(r.status(), 200);
        assert_eq!(r.headers()[FILE_HEADER], "b/drafts/b.md");
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(unix)]
    #[test]
    fn symlinks_are_refused_like_the_indexer_skips_them() {
        use std::os::unix::fs::symlink;
        let d = tmpdir("links");
        fs::create_dir_all(d.join("real")).unwrap();
        fs::write(d.join("real/a.md"), "x").unwrap();
        symlink(d.join("real"), d.join("dir")).unwrap();
        symlink("/no/such/file", d.join("dangling.md")).unwrap();
        symlink(d.join("real/a.md"), d.join("inside.md")).unwrap();
        let rts = collections([("n".into(), d.clone())]);
        let get = |p: &str| handle_file(Some(&format!("path=n/{p}")), &rts).status();
        assert_eq!(get("real/a.md"), 200);
        for p in ["dir/a.md", "dir/missing.md", "dangling.md", "inside.md"] {
            assert_eq!(get(p), 403, "{p}");
        }
        let _ = fs::remove_dir_all(&d);
    }

    #[cfg(feature = "builtin-engine")]
    #[test]
    fn handles_prefer_exact_names_and_backtrack() {
        let d = tmpdir("backtrack");
        for f in [
            "a_b/only-here.md",
            "a-b/other.md",
            "x_y.md",
            "x-y.md",
            "one___two.md",
            "---/deep.md",
            "p_q.json",
            "p-q_.md",
        ] {
            fs::create_dir_all(d.join(f).parent().unwrap()).unwrap();
            fs::write(d.join(f), f).unwrap();
        }
        let rts = collections([("n".into(), d.clone())]);
        for (hit, real) in [
            ("a-b/only-here.md", "a_b/only-here.md"),
            ("a-b/other.md", "a-b/other.md"),
            ("x-y.md", "x-y.md"),
            ("x_y.md", "x_y.md"),
            ("one/two.md", "one___two.md"),
            ("deep.md", "---/deep.md"),
            ("p-q.md", "p-q_.md"),
        ] {
            let (_, name) = resolve(&format!("n/{hit}"), &rts).unwrap_or_else(|_| panic!("{hit}"));
            assert_eq!(name, format!("n/{real}"));
        }
        assert_eq!(resolve("n/p-q.json", &rts).unwrap_err(), Refusal::Forbidden);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn serve_file_statuses_and_content_type() {
        let d = tmpdir("serve");
        let f = d.join("note.md");
        fs::write(&f, "hello note").unwrap();
        let r = serve_file_bytes(&f);
        assert_eq!(r.status(), 200);
        assert_eq!(
            r.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        assert_eq!(serve_file_bytes(&d.join("nope.md")).status(), 404);
        assert_eq!(serve_file_bytes(&d).status(), 404); // a dir, not a file
        let big = d.join("big.md");
        fs::File::create(&big)
            .unwrap()
            .set_len(MAX_FILE_BYTES + 1)
            .unwrap(); // sparse
        assert_eq!(serve_file_bytes(&big).status(), 413);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn handle_file_reports_real_collection_path() {
        let d = tmpdir("hdr");
        fs::create_dir_all(d.join("Заметки")).unwrap();
        fs::write(d.join("Заметки/AGENT_MEMORY.md"), "x").unwrap();
        let rts = collections([("notes".into(), d.clone())]);
        let dp = d.to_string_lossy();
        for q in [
            format!("path={dp}/Заметки/AGENT_MEMORY.md"),
            "path=notes/Заметки/AGENT_MEMORY.md".into(),
        ] {
            let r = handle_file(Some(&q), &rts);
            assert_eq!(r.status(), 200);
            assert_eq!(
                r.headers()[FILE_HEADER],
                "notes/%D0%97%D0%B0%D0%BC%D0%B5%D1%82%D0%BA%D0%B8/AGENT_MEMORY.md"
            );
        }
        assert!(handle_file(Some("path=notes/missing.md"), &rts)
            .headers()
            .get(FILE_HEADER)
            .is_none());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn handle_file_routing() {
        let d = tmpdir("route");
        fs::write(d.join("x.md"), "content-here").unwrap();
        let file_root = d.join("SOUL.md");
        fs::write(&file_root, "soul").unwrap();
        let rts = collections([("d".into(), d.clone()), ("soul".into(), file_root.clone())]);
        let dp = d.to_string_lossy().to_string();
        let q = |s: String| handle_file(Some(&s), &rts).status();
        assert_eq!(q(format!("path={dp}/x.md")), 200);
        assert_eq!(q("path=d/x.md".into()), 200);
        assert_eq!(q("path=qmd://d/x.md".into()), 200);
        assert_eq!(q(format!("path={}", file_root.to_string_lossy())), 200);
        assert_eq!(q(format!("path={dp}/../outside.md")), 403);
        assert_eq!(handle_file(Some("nope=1"), &rts).status(), 400);
        assert_eq!(handle_file(None, &rts).status(), 400);
        let _ = fs::remove_dir_all(&d);
    }
}
