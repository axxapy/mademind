//! Filesystem watcher: a debounced re-index whenever something a collection
//! indexes changes (inotify on Linux; works through bind mounts).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use notify::event::{Event, ModifyKind};
use notify::{EventKind, EventKindMask, Watcher};

use crate::metrics::metric_add;
use crate::scope::{Collections, Scope};

/// How often to look whether a root appeared, vanished or was replaced (one
/// stat each).
const ROOT_CHECK: Duration = Duration::from_millis(if cfg!(test) { 200 } else { 5000 });

/// Debounce state machine: an event arms `dirty`; after `window` of quiet,
/// exactly one tick reports "fire". A new event resets the quiet window.
struct Debounce {
    quiet_since: Option<Instant>,
    dirty: bool,
}

impl Debounce {
    fn new() -> Self {
        Debounce {
            quiet_since: None,
            dirty: false,
        }
    }

    fn on_event(&mut self) {
        self.quiet_since = None;
        self.dirty = true;
    }

    /// Returns true when the quiet window elapsed and an update should run.
    fn tick(&mut self, now: Instant, window: Duration) -> bool {
        if self.quiet_since.is_none() && self.dirty {
            self.quiet_since = Some(now);
            return false;
        }
        if let Some(since) = self.quiet_since {
            if since.elapsed() >= window && self.dirty {
                self.quiet_since = None;
                self.dirty = false;
                return true;
            }
        }
        false
    }
}

fn matches_ext(p: &Path, exts: &[String]) -> bool {
    let Some(ext) = p.extension().and_then(|e| e.to_str()) else {
        return false;
    };
    exts.iter().any(|w| ext.eq_ignore_ascii_case(w))
}

/// One collection, and the directories in it. Renaming, moving or deleting a
/// directory yields one event, for its path; whether a path that is gone was a
/// directory can only be told from having seen it.
struct Tree {
    scope: Scope,
    /// The root with symlinks resolved: some backends report such paths.
    real_root: PathBuf,
    dirs: BTreeSet<PathBuf>,
}

impl Tree {
    fn new(scope: &Scope) -> Tree {
        Tree {
            scope: scope.clone(),
            real_root: scope.root.clone(),
            dirs: BTreeSet::new(),
        }
    }

    /// Look at the whole tree again (it is new, or events were lost).
    fn rescan(&mut self) {
        let root = &self.scope.root;
        self.real_root = root.canonicalize().unwrap_or_else(|_| root.clone());
        self.dirs.clear();
        if root.is_dir() {
            self.add_dir(PathBuf::new());
        }
    }

    /// Remember the directory `rel` and those below it the indexer enters.
    fn add_dir(&mut self, rel: PathBuf) {
        let mut todo = vec![rel];
        while let Some(rel) = todo.pop() {
            for e in fs::read_dir(self.scope.root.join(&rel))
                .into_iter()
                .flatten()
                .flatten()
            {
                let sub = rel.join(e.file_name());
                if e.file_type().is_ok_and(|t| t.is_dir()) && self.scope.enters(&sub) {
                    todo.push(sub);
                }
            }
            self.dirs.insert(rel);
        }
    }

    /// Could this change to `path` change what is indexed?
    fn affected(&mut self, kind: &EventKind, path: &Path, exts: &[String]) -> bool {
        let Ok(rel) = path
            .strip_prefix(&self.scope.root)
            .or_else(|_| path.strip_prefix(&self.real_root))
            .map(Path::to_path_buf)
        else {
            return false;
        };
        // The backend follows symlinked directories, the indexer doesn't.
        let mut above = rel.ancestors().skip(1);
        if above.any(|d| !d.as_os_str().is_empty() && self.scope.root.join(d).is_symlink()) {
            return false;
        }
        let is_root = rel.as_os_str().is_empty();
        let is_dir = match is_root {
            true => path.is_dir(),
            false => path.symlink_metadata().is_ok_and(|m| m.is_dir()),
        };
        if is_dir || self.dirs.contains(&rel) {
            // Its coming and going counts; its own metadata doesn't (some
            // backends report a change to the directory for any file in it).
            let moved = !matches!(kind, EventKind::Modify(m) if !matches!(m, ModifyKind::Name(_)));
            if !moved || !(is_root || self.scope.enters(&rel)) {
                return false;
            }
            let below: Vec<PathBuf> = self
                .dirs
                .range(rel.clone()..)
                .take_while(|d| d.starts_with(&rel))
                .cloned()
                .collect();
            for d in below {
                self.dirs.remove(&d);
            }
            if is_dir {
                self.add_dir(rel);
            }
            return true;
        }
        is_root || self.scope.indexes(&rel) || (matches_ext(&rel, exts) && self.scope.reaches(&rel))
    }
}

enum Change {
    /// Something indexed changed.
    Files(String),
    /// The backend dropped events: anything may have changed.
    Lost,
}

/// What an fs event means for the index, if anything.
fn judge(res: &notify::Result<Event>, trees: &mut [Tree], exts: &[String]) -> Option<Change> {
    let mut affected = |kind: &EventKind, paths: &[PathBuf]| {
        // Not find()/any(): every tree has to learn of every path (a rename
        // can name both the old and the new one).
        let hits: Vec<&PathBuf> = paths
            .iter()
            .filter(|p| {
                let hits = trees
                    .iter_mut()
                    .filter_map(|t| t.affected(kind, p, exts).then_some(()));
                hits.count() > 0
            })
            .collect();
        hits.first().map(|p| format!("{p:?}"))
    };
    match res {
        Ok(ev) if ev.need_rescan() => Some(Change::Lost),
        Ok(ev) if matches!(ev.kind, EventKind::Access(_) | EventKind::Other) => None,
        Ok(ev) => affected(&ev.kind, &ev.paths).map(Change::Files),
        // E.g. a new directory that couldn't be watched.
        Err(e) if e.paths.is_empty() || affected(&EventKind::Any, &e.paths).is_some() => {
            Some(Change::Files(format!("watch error: {e}")))
        }
        Err(_) => None,
    }
}

/// A watched path, and what was there when the watch was set.
struct Root {
    path: PathBuf,
    seen: Option<(u64, u64)>,
}

/// Which file or directory is at `path` (device and inode; elsewhere than on
/// Unix only that there is one).
fn identity(path: &Path) -> Option<(u64, u64)> {
    let m = fs::metadata(path).ok()?;
    #[cfg(unix)]
    return Some((
        std::os::unix::fs::MetadataExt::dev(&m),
        std::os::unix::fs::MetadataExt::ino(&m),
    ));
    #[cfg(not(unix))]
    return Some((0, u64::from(m.is_dir())));
}

/// (Re)watch every root that isn't what it was: it appeared (a late mount) or
/// was replaced; with `all`, every root there is. Returns true if any was.
fn watch_roots(
    watcher: &mut impl Watcher,
    roots: &mut [Root],
    trees: &Mutex<Vec<Tree>>,
    all: bool,
) -> bool {
    let mut any = false;
    for root in roots {
        let now = identity(&root.path);
        let before = std::mem::replace(&mut root.seen, now);
        if now == before && !all {
            continue;
        }
        if before.is_some() {
            let _ = watcher.unwatch(&root.path);
        }
        if now.is_none() {
            eprintln!("mademind: root {:?} is gone, waiting for it", root.path);
            continue;
        }
        if let Err(e) = watcher.watch(&root.path, notify::RecursiveMode::Recursive) {
            eprintln!("mademind: watch {:?} failed: {e}", root.path);
        }
        // After the watch is set, so no directory falls in between.
        for t in trees.lock().unwrap().iter_mut() {
            if t.scope.root == root.path {
                t.rescan();
            }
        }
        any = true;
    }
    any
}

/// Watch the collections' `roots` and call `on_fire` after each quiet `window`
/// following changes, plus once at start (after the watches are in place) to
/// catch up on edits made while mademind was down. `exts`: files to react to
/// besides those the collections index. Blocks the calling thread; `on_fire`
/// runs on it too, so changes that land during an update queue up and trigger
/// the next one.
pub fn run_watcher(
    roots: &[PathBuf],
    collections: &Collections,
    window: Duration,
    exts: Vec<String>,
    mut on_fire: impl FnMut(),
) {
    let trees: Arc<Mutex<Vec<Tree>>> =
        Arc::new(Mutex::new(collections.values().map(Tree::new).collect()));
    let (tx, rx) = mpsc::channel::<Change>();
    let trees_w = Arc::clone(&trees);
    // Creates, changes and removes only: by default notify also subscribes to
    // file opens, which every index run causes for each file it reads.
    let config = notify::Config::default().with_event_kinds(EventKindMask::CORE);
    let on_event = move |res| {
        if let Some(change) = judge(&res, &mut trees_w.lock().unwrap(), &exts) {
            let _ = tx.send(change);
        }
    };
    let mut watcher = match notify::RecommendedWatcher::new(on_event, config) {
        Ok(w) => w,
        Err(e) => {
            eprintln!("mademind: watcher init failed: {e}");
            return;
        }
    };
    let mut roots: Vec<Root> = roots
        .iter()
        .map(|path| {
            if !path.exists() {
                eprintln!("mademind: root {path:?} does not exist, waiting for it");
            }
            Root {
                path: path.clone(),
                seen: None,
            }
        })
        .collect();
    watch_roots(&mut watcher, &mut roots, &trees, false);
    eprintln!(
        "mademind: watching {} roots (debounce {window:?})",
        roots.len(),
    );

    on_fire();
    let mut debounce = Debounce::new();
    let mut lost = false;
    let mut checked = Instant::now();
    loop {
        match rx.recv_timeout(window.min(Duration::from_millis(200))) {
            Ok(change) => {
                debounce.on_event();
                metric_add("mademind_watcher_events_total", &[], 1.0);
                match change {
                    Change::Files(what) => eprintln!("mademind: event: {what}"),
                    Change::Lost => {
                        lost = true;
                        eprintln!("mademind: file events were lost, checking everything");
                    }
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {}
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                thread::sleep(Duration::from_secs(3600));
                continue;
            }
        }
        if checked.elapsed() >= ROOT_CHECK {
            if watch_roots(&mut watcher, &mut roots, &trees, false) {
                debounce.on_event();
            }
            checked = Instant::now();
        }
        if debounce.tick(Instant::now(), window) {
            // Directories created among the lost events aren't watched yet.
            if std::mem::take(&mut lost) {
                watch_roots(&mut watcher, &mut roots, &trees, true);
            }
            on_fire();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use notify::event::{CreateKind, ModifyKind, RemoveKind};

    const WINDOW: Duration = Duration::from_millis(400);

    #[test]
    fn matches_ext_default_and_custom() {
        let exts: Vec<String> = vec!["md".into(), "markdown".into()];
        assert!(matches_ext(Path::new("a.md"), &exts));
        assert!(matches_ext(Path::new("dir/A.MD"), &exts));
        assert!(matches_ext(Path::new("a.markdown"), &exts));
        assert!(!matches_ext(Path::new("a.txt"), &exts));
        assert!(!matches_ext(Path::new("a"), &exts));
        assert!(!matches_ext(Path::new("a.md.bak"), &exts));
        assert!(!matches_ext(Path::new(".hidden"), &exts));
        assert!(matches_ext(Path::new("a.toml"), &["toml".to_string()]));
    }

    #[test]
    fn debounce_fires_once_after_quiet_window() {
        let mut d = Debounce::new();
        assert!(!d.tick(Instant::now(), WINDOW)); // nothing happened
        d.on_event();
        assert!(!d.tick(Instant::now(), WINDOW)); // window just started
        thread::sleep(WINDOW + Duration::from_millis(100));
        assert!(d.tick(Instant::now(), WINDOW)); // fires once
        assert!(!d.tick(Instant::now(), WINDOW)); // no double-fire
    }

    #[test]
    fn debounce_new_event_resets_window() {
        let mut d = Debounce::new();
        d.on_event();
        d.tick(Instant::now(), WINDOW);
        thread::sleep(Duration::from_millis(300));
        d.on_event(); // resets the quiet window
        assert!(!d.tick(Instant::now(), WINDOW));
        thread::sleep(Duration::from_millis(200));
        assert!(!d.tick(Instant::now(), WINDOW)); // 0.2s since reset
        thread::sleep(Duration::from_millis(300));
        assert!(d.tick(Instant::now(), WINDOW));
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("mademind-watch-{tag}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn scope(root: &Path, pattern: &str, ignore: &[&str]) -> Scope {
        let ignore: Vec<String> = ignore.iter().map(|s| s.to_string()).collect();
        Scope::new(crate::config::EngineKind::Builtin, root, pattern, &ignore).unwrap()
    }

    #[test]
    fn judge_filters_by_collection_and_kind() {
        let root = Path::new("/no-such-root");
        let mut trees = [Tree::new(&scope(root, "**/*.{md,txt}", &["drafts/**"]))];
        let exts = vec!["org".to_string()];
        let mut hit = |kind, p: &str| {
            let ev = Ok(Event::new(kind).add_path(root.join(p)));
            matches!(judge(&ev, &mut trees, &exts), Some(Change::Files(_)))
        };
        let modify = EventKind::Modify(ModifyKind::Any);
        assert!(hit(EventKind::Create(CreateKind::Any), "a.md"));
        assert!(hit(modify, "x/b.txt"));
        assert!(hit(EventKind::Remove(RemoveKind::Any), "c.md"));
        assert!(hit(modify, "extra.ORG"));
        assert!(!hit(modify, "b.json"));
        assert!(!hit(modify, "drafts/a.md"));
        assert!(!hit(modify, "drafts/a.org"));
        assert!(!hit(modify, ".git/a.md"));
        assert!(!hit(modify, "node_modules/x/README.md"));
        assert!(!hit(
            EventKind::Access(notify::event::AccessKind::Any),
            "d.md"
        ));
    }

    /// One event naming both ends of a rename: the new directory is known too,
    /// so its later removal counts.
    #[test]
    fn a_rename_in_one_event_teaches_both_paths() {
        use notify::event::{RemoveKind, RenameMode};
        let root = std::env::temp_dir().join(format!("mademind-both-{}", std::process::id()));
        let _ = fs::remove_dir_all(&root);
        fs::create_dir_all(root.join("old")).unwrap();
        let scope = Scope::new(crate::config::EngineKind::Builtin, &root, "**/*.md", &[]).unwrap();
        let mut trees = [Tree::new(&scope)];
        trees[0].rescan();
        fs::rename(root.join("old"), root.join("new")).unwrap();
        let both = Event::new(EventKind::Modify(ModifyKind::Name(RenameMode::Both)))
            .add_path(root.join("old"))
            .add_path(root.join("new"));
        assert!(judge(&Ok(both), &mut trees, &[]).is_some());
        fs::remove_dir_all(root.join("new")).unwrap();
        let gone = Event::new(EventKind::Remove(RemoveKind::Any)).add_path(root.join("new"));
        assert!(judge(&Ok(gone), &mut trees, &[]).is_some());
        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn lost_events_and_errors_count() {
        let mut trees = [Tree::new(&scope(
            Path::new("/no-such-root"),
            "**/*.md",
            &[],
        ))];
        let rescan = Event::new(EventKind::Other).set_flag(notify::event::Flag::Rescan);
        let judged = judge(&Ok(rescan), &mut trees, &[]);
        assert!(matches!(judged, Some(Change::Lost)));
        let judged = judge(&Err(notify::Error::generic("boom")), &mut trees, &[]);
        assert!(matches!(judged, Some(Change::Files(_))));
        let in_git = notify::Error::generic("x").add_path("/no-such-root/.git/objects".into());
        assert!(judge(&Err(in_git), &mut trees, &[]).is_none());
        let judged = judge(&Ok(Event::new(EventKind::Other)), &mut trees, &[]);
        assert!(judged.is_none());
    }

    const QUIET: Duration = Duration::from_millis(40);

    /// `run_watcher` on `scopes`; each update shows up in the channel. The
    /// one at start is already consumed.
    fn start(scopes: Vec<Scope>, exts: &[&str]) -> mpsc::Receiver<()> {
        let mut roots: Vec<PathBuf> = scopes.iter().map(|s| s.root.clone()).collect();
        roots.dedup();
        let collections: Collections = scopes
            .into_iter()
            .enumerate()
            .map(|(i, s)| (i.to_string(), s))
            .collect();
        let exts = exts.iter().map(|s| s.to_string()).collect();
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            run_watcher(&roots, &collections, QUIET, exts, || {
                let _ = tx.send(());
            })
        });
        rx.recv_timeout(Duration::from_secs(5)).expect("at start");
        rx
    }

    fn fired(rx: &mpsc::Receiver<()>) -> bool {
        let hit = rx.recv_timeout(Duration::from_secs(3)).is_ok();
        // swallow a second update when the change came in two bursts
        while rx.recv_timeout(QUIET * 4).is_ok() {}
        hit
    }

    fn quiet(rx: &mpsc::Receiver<()>) -> bool {
        rx.recv_timeout(QUIET * 8).is_err()
    }

    #[test]
    fn directory_changes_trigger_an_update() {
        let d = tmpdir("dirs");
        let root = d.join("notes");
        fs::create_dir_all(root.join("a/v1.2")).unwrap();
        fs::write(root.join("a/v1.2/n.md"), "x").unwrap();
        let rx = start(vec![scope(&root, "**/*.md", &[])], &[]);
        fs::rename(root.join("a"), root.join("b")).unwrap();
        assert!(fired(&rx), "renamed");
        fs::rename(root.join("b/v1.2"), d.join("v1.2")).unwrap();
        assert!(fired(&rx), "moved out");
        fs::rename(d.join("v1.2"), root.join("v1.2")).unwrap();
        assert!(fired(&rx), "moved in");
        fs::rename(root.join("v1.2"), d.join("v1.2")).unwrap();
        assert!(fired(&rx), "moved out again");
        fs::remove_dir_all(root.join("b")).unwrap();
        assert!(fired(&rx), "deleted");
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn untracked_and_excluded_changes_stay_quiet() {
        let d = tmpdir("quiet");
        for sub in [".git/objects", "node_modules", "drafts", "sub"] {
            fs::create_dir_all(d.join(sub)).unwrap();
        }
        let outside = tmpdir("quiet-linked");
        std::os::unix::fs::symlink(&outside, d.join("linked")).unwrap();
        let rx = start(vec![scope(&d, "**/*.md", &["drafts/"])], &[]);
        fs::create_dir(outside.join("new")).unwrap();
        fs::write(outside.join("x.md"), "x").unwrap();
        fs::write(d.join("sub/log.tmp"), "x").unwrap();
        fs::rename(d.join("sub/log.tmp"), d.join("sub/log.json")).unwrap();
        fs::rename(d.join("sub/log.json"), d.join("gone")).unwrap();
        fs::remove_file(d.join("gone")).unwrap();
        fs::create_dir(d.join(".git/objects/ab")).unwrap();
        fs::rename(d.join(".git/objects/ab"), d.join(".git/objects/cd")).unwrap();
        fs::create_dir_all(d.join("node_modules/p/lib")).unwrap();
        fs::write(d.join("node_modules/p/README.md"), "x").unwrap();
        fs::remove_dir_all(d.join("node_modules")).unwrap();
        fs::write(d.join("drafts/x.md"), "x").unwrap();
        fs::remove_dir_all(d.join("drafts")).unwrap();
        assert!(quiet(&rx));
        fs::write(d.join("sub/a.md"), "x").unwrap();
        assert!(fired(&rx), "still working");
        let _ = fs::remove_dir_all(&d);
        let _ = fs::remove_dir_all(&outside);
    }

    /// `[watcher] extensions` from an old config must not hide what the
    /// collections index.
    #[test]
    fn the_collections_pattern_decides() {
        let d = tmpdir("pattern");
        let rx = start(
            vec![scope(&d, "**/*.{md,txt}", &[])],
            &["md", "markdown", "org"],
        );
        fs::write(d.join("a.txt"), "x").unwrap();
        assert!(fired(&rx));
        fs::write(d.join("a.org"), "x").unwrap();
        assert!(fired(&rx));
        fs::write(d.join("a.log"), "x").unwrap();
        assert!(quiet(&rx));
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn a_late_or_replaced_root_is_picked_up() {
        let d = tmpdir("late");
        let root = d.join("mnt/notes");
        let rx = start(vec![scope(&root, "**/*.md", &[])], &[]);
        assert!(quiet(&rx));
        for round in ["appeared", "replaced"] {
            fs::create_dir_all(&root).unwrap();
            assert!(fired(&rx), "{round}");
            fs::write(root.join("a.md"), "x").unwrap();
            assert!(fired(&rx), "watched after it {round}");
            fs::rename(&root, d.join(round)).unwrap();
            assert!(fired(&rx), "moved away");
        }
        let _ = fs::remove_dir_all(&d);
    }
}
