//! Parallel top-down walks. Nothing is cached between runs: a full pass over a
//! home directory takes a fraction of a second, so the filesystem is the state.

use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering::Relaxed};
use std::thread;
use std::time::{Duration, Instant};

use ignore::WalkState::{Continue, Skip};
use ignore::{WalkBuilder, WalkParallel};
use serde::Serialize;

use crate::engine::{Action, Engine, KeepWhy, Record, Verdict};
use crate::exclusion;

pub struct ScanReport {
    pub records: Vec<Record>,
    /// Every excluded directory seen or created; the watcher uses it to drop
    /// events from inside those trees without touching the disk.
    pub covered: Vec<PathBuf>,
    pub dirs: usize,
    pub unreadable: Vec<PathBuf>,
    /// Matches kept only because git had no answer (see `KeepWhy::is_undecided`).
    pub undecided: Vec<PathBuf>,
    pub elapsed: Duration,
}

impl ScanReport {
    pub fn count(&self, action: Action) -> usize {
        self.records.iter().filter(|r| r.action == action).count()
    }
}

/// A parallel walker over `roots` that never opens the `closed` directories.
///
/// Returning `Skip` from the visitor is not enough for those: by the time the
/// visitor sees a directory the walker has already opened it, and merely
/// opening Desktop, Documents or Downloads makes macOS show a permission
/// dialog and blocks until someone answers it.
fn walker(roots: &[PathBuf], closed: Vec<PathBuf>, threads: usize) -> Option<WalkParallel> {
    let (first, rest) = roots.split_first()?;
    let mut builder = WalkBuilder::new(first);
    for root in rest {
        builder.add(root);
    }
    // No gitignore handling, hidden directories included, stay on one volume.
    builder.standard_filters(false).follow_links(false).same_file_system(true).threads(threads.max(1));
    if !closed.is_empty() {
        builder.filter_entry(move |entry| !closed.iter().any(|c| c == entry.path()));
    }
    Some(builder.build_parallel())
}

/// The path behind a "permission denied" walk error (macOS privacy protection
/// reports EPERM for Desktop, Documents, Downloads, ... once access is refused).
fn denied_path(err: &ignore::Error) -> Option<PathBuf> {
    fn path_of(err: &ignore::Error) -> Option<PathBuf> {
        match err {
            ignore::Error::WithPath { path, .. } => Some(path.clone()),
            ignore::Error::WithDepth { err, .. } | ignore::Error::WithLineNumber { err, .. } => path_of(err),
            _ => None,
        }
    }
    err.io_error().filter(|e| e.kind() == std::io::ErrorKind::PermissionDenied).and_then(|_| path_of(err))
}

fn settles(action: Action) -> bool {
    matches!(action, Action::Excluded | Action::WouldExclude | Action::AlreadyExcluded)
}

/// Walk `roots`, excluding every directory the engine says should be excluded.
/// `with_caches` also handles the fixed `[caches]` paths from the config.
pub fn scan(engine: &Engine, roots: &[PathBuf], with_caches: bool, dry_run: bool) -> ScanReport {
    scan_deferring(engine, roots, &[], with_caches, dry_run)
}

/// [`scan`], but without so much as opening the `defer` directories: the
/// caller scans those separately (see the watcher's permission gates).
pub fn scan_deferring(engine: &Engine, roots: &[PathBuf], defer: &[PathBuf], with_caches: bool, dry_run: bool) -> ScanReport {
    let started = Instant::now();
    let cfg = &engine.cfg;
    let records = Mutex::new(Vec::new());
    let covered = Mutex::new(Vec::new());
    let unreadable = Mutex::new(Vec::new());
    let undecided = Mutex::new(Vec::new());
    let dirs = AtomicUsize::new(0);

    let note = |rec: Record| {
        if settles(rec.action) {
            covered.lock().unwrap().push(rec.path.clone());
        }
        records.lock().unwrap().push(rec);
    };

    if with_caches {
        for cache in &cfg.caches {
            let rec = engine.handle(cache, dry_run);
            if rec.action != Action::NoMatch {
                note(rec);
            }
        }
    }

    // A root that is itself inside an excluded or kept tree needs no walk.
    let mut walk_roots = Vec::new();
    for root in roots {
        if let Some(by) = exclusion::excluded_ancestor(root) {
            note(engine.apply(root, Verdict::Covered(by.to_path_buf()), dry_run));
        } else if !cfg.keeps_deep(root) {
            walk_roots.push(root.clone());
        }
    }

    let closed = cfg.skip.iter().chain(defer).cloned().collect();
    if let Some(walker) = walker(&walk_roots, closed, engine.walk_threads) {
        walker.run(|| {
            let (note, covered, unreadable, undecided, dirs) = (&note, &covered, &unreadable, &undecided, &dirs);
            Box::new(move |entry| {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => {
                        if let Some(path) = denied_path(&err) {
                            unreadable.lock().unwrap().push(path);
                        }
                        return Continue;
                    }
                };
                if !entry.file_type().is_some_and(|t| t.is_dir()) {
                    return Continue;
                }
                let path = entry.path();
                dirs.fetch_add(1, Relaxed);
                // (Skip directories below a root never get here; one given as a root does.)
                if cfg.is_skip_dir(path) || (with_caches && cfg.is_cache_path(path)) {
                    return Skip;
                }
                if cfg.keeps(path) {
                    if let Some(reason) = engine.classify(path) {
                        note(engine.apply(path, Verdict::Kept { reason, why: KeepWhy::Pattern }, dry_run));
                    }
                    return Skip;
                }
                let verdict = engine.verdict(path, false);
                let next = match &verdict {
                    Verdict::NoMatch => return Continue,
                    // Someone else excluded a directory daneel has no opinion on: prune quietly.
                    Verdict::AlreadyExcluded { managed: None, reason: None } => {
                        covered.lock().unwrap().push(path.to_path_buf());
                        return Skip;
                    }
                    // A committed vendor/ can still contain real dependency directories.
                    // (Everything else that is kept, including matches outside
                    // repositories, is pruned: nothing below it would be touched.)
                    Verdict::Kept { why: KeepWhy::Tracked, .. } => Continue,
                    Verdict::Kept { why, .. } if why.is_undecided() => {
                        undecided.lock().unwrap().push(path.to_path_buf());
                        Continue
                    }
                    _ => Skip,
                };
                note(engine.apply(path, verdict, dry_run));
                next
            })
        });
    }

    let mut records = records.into_inner().unwrap();
    records.sort_by(|a, b| a.path.cmp(&b.path));
    let mut unreadable = unreadable.into_inner().unwrap();
    unreadable.sort();
    ScanReport {
        records,
        covered: covered.into_inner().unwrap(),
        dirs: dirs.load(Relaxed),
        unreadable,
        undecided: undecided.into_inner().unwrap(),
        elapsed: started.elapsed(),
    }
}

#[derive(Debug, Serialize)]
pub struct Listed {
    pub path: PathBuf,
    /// Provenance recorded by daneel, if daneel set the exclusion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed: Option<String>,
    /// What the current rules say about the directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

/// What daneel has left behind on the filesystem.
pub struct Footprint {
    /// Outermost excluded directories (whoever excluded them).
    pub excluded: Vec<Listed>,
    /// Directories carrying the keep marker.
    pub keep_marked: Vec<PathBuf>,
    pub unreadable: Vec<PathBuf>,
}

/// Find every excluded directory (and keep marker) under `roots`, plus the
/// configured cache paths. Read-only.
pub fn footprint(engine: &Engine, roots: &[PathBuf]) -> Footprint {
    let cfg = &engine.cfg;
    let excluded = Mutex::new(Vec::new());
    let keep_marked = Mutex::new(Vec::new());
    let unreadable = Mutex::new(Vec::new());
    let listed =
        |path: &Path| Listed { path: path.to_path_buf(), managed: exclusion::managed_by(path), matches: engine.classify(path).map(|r| r.label()), bytes: None };

    if let Some(walker) = walker(roots, cfg.skip.clone(), engine.walk_threads) {
        walker.run(|| {
            let (excluded, keep_marked, unreadable, listed) = (&excluded, &keep_marked, &unreadable, &listed);
            Box::new(move |entry| {
                let entry = match entry {
                    Ok(entry) => entry,
                    Err(err) => {
                        if let Some(path) = denied_path(&err) {
                            unreadable.lock().unwrap().push(path);
                        }
                        return Continue;
                    }
                };
                if !entry.file_type().is_some_and(|t| t.is_dir()) {
                    return Continue;
                }
                let path = entry.path();
                if cfg.is_skip_dir(path) {
                    return Skip;
                }
                if exclusion::has_keep_marker(path) {
                    keep_marked.lock().unwrap().push(path.to_path_buf());
                }
                if exclusion::is_excluded(path) {
                    excluded.lock().unwrap().push(listed(path));
                    return Skip;
                }
                Continue
            })
        });
    }

    let mut excluded = excluded.into_inner().unwrap();
    for cache in &cfg.caches {
        if exclusion::is_excluded(cache) && !excluded.iter().any(|l: &Listed| cache.starts_with(&l.path)) {
            excluded.push(listed(cache));
        }
    }
    excluded.sort_by(|a, b| a.path.cmp(&b.path));
    let mut keep_marked = keep_marked.into_inner().unwrap();
    keep_marked.sort();
    Footprint { excluded, keep_marked, unreadable: unreadable.into_inner().unwrap() }
}

/// Disk space occupied by everything under `path` (allocated blocks).
fn dir_size(path: &Path) -> u64 {
    WalkBuilder::new(path).standard_filters(false).follow_links(false).build().flatten().filter_map(|e| e.metadata().ok()).map(|m| m.blocks() * 512).sum()
}

/// Fill in `bytes` for every entry, measuring several directories at once.
pub fn measure(items: &mut [Listed]) {
    let next = AtomicUsize::new(0);
    let sizes: Vec<AtomicU64> = items.iter().map(|_| AtomicU64::new(0)).collect();
    let workers = thread::available_parallelism().map(usize::from).unwrap_or(4).min(items.len().max(1));
    thread::scope(|s| {
        for _ in 0..workers {
            s.spawn(|| {
                loop {
                    let i = next.fetch_add(1, Relaxed);
                    let Some(item) = items.get(i) else { break };
                    sizes[i].store(dir_size(&item.path), Relaxed);
                }
            });
        }
    });
    for (item, size) in items.iter_mut().zip(&sizes) {
        item.bytes = Some(size.load(Relaxed));
    }
}

pub fn human_size(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    let mut value = bytes as f64;
    let mut unit = 0;
    while value >= 1000.0 && unit < UNITS.len() - 1 {
        value /= 1000.0;
        unit += 1;
    }
    if unit == 0 { format!("{bytes} B") } else { format!("{value:.1} {}", UNITS[unit]) }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;
    use std::fs;

    /// Test trees are plain directories, not repositories.
    fn engine(home: &Path, config: &str) -> Engine {
        let config = format!("repos_only = false\n{config}");
        Engine::new(Config::from_toml(&config, home, home.join("config.toml"), true).unwrap())
    }

    fn tree(home: &Path) {
        for dir in ["a/node_modules/dep/node_modules", "b/target/debug", "c/node_modules", "d/.venv/lib", "Library/x/node_modules", "e/.mypy_cache"] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        fs::write(home.join("a/package.json"), "{}").unwrap();
        fs::write(home.join("a/node_modules/dep/package.json"), "{}").unwrap();
        fs::write(home.join("b/Cargo.toml"), "").unwrap();
        // c has no package.json: its node_modules must be left alone.
        fs::write(home.join("d/pyproject.toml"), "").unwrap();
        fs::write(home.join("Library/x/package.json"), "{}").unwrap();
        fs::write(home.join("e/.mypy_cache/CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55").unwrap();
    }

    #[test]
    fn skipped_and_deferred_directories_are_never_even_opened() {
        use std::os::unix::fs::PermissionsExt;
        // Opening Desktop, Documents or Downloads is what makes macOS show its
        // permission dialog, so "not descending" is not enough. A directory
        // without read permission reports an error when it is opened: no error
        // here means nothing tried.
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        tree(&home);
        fs::create_dir_all(home.join("Documents/site/node_modules")).unwrap();
        fs::write(home.join("Documents/site/package.json"), "{}").unwrap();
        let e = engine(&home, "");
        let locked = [home.join("Library"), home.join("Documents")];
        let set_mode = |mode| locked.iter().for_each(|d| fs::set_permissions(d, fs::Permissions::from_mode(mode)).unwrap());

        set_mode(0o000);
        let deferring = scan_deferring(&e, &e.cfg.roots, &locked[1..], true, true);
        let listing = footprint(&e, &e.cfg.roots);
        let plain = scan(&e, &e.cfg.roots, true, true);
        set_mode(0o755);

        assert_eq!(deferring.unreadable, Vec::<PathBuf>::new());
        assert_eq!(deferring.count(Action::WouldExclude), 4);
        assert_eq!(listing.unreadable, [home.join("Documents")], "listing leaves skip directories closed too");
        assert_eq!(plain.unreadable, [home.join("Documents")], "without deferring, Documents is opened like any other directory");
    }

    #[test]
    fn scan_excludes_matches_and_is_idempotent() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        tree(&home);
        let e = engine(&home, "");

        let dry = scan(&e, &e.cfg.roots, true, true);
        assert_eq!(dry.count(Action::WouldExclude), 4);
        assert!(!exclusion::is_excluded(&home.join("a/node_modules")));

        let first = scan(&e, &e.cfg.roots, true, false);
        let excluded: Vec<_> =
            first.records.iter().filter(|r| r.action == Action::Excluded).map(|r| r.path.strip_prefix(&home).unwrap().to_path_buf()).collect();
        assert_eq!(excluded, ["a/node_modules", "b/target", "d/.venv", "e/.mypy_cache"].map(PathBuf::from));
        assert!(!exclusion::is_excluded(&home.join("a/node_modules/dep/node_modules")), "nested matches are covered by the parent");
        assert!(!exclusion::is_excluded(&home.join("c/node_modules")), "no sentinel, no exclusion");
        assert!(!exclusion::is_excluded(&home.join("Library/x/node_modules")), "~/Library is skipped");
        assert_eq!(first.covered.len(), 4);

        let second = scan(&e, &e.cfg.roots, true, false);
        assert_eq!((second.count(Action::Excluded), second.count(Action::AlreadyExcluded)), (0, 4));

        // Deleting and recreating a directory drops the attribute; the next scan
        // makes sure it is back. (The count is not checked for this one: the API
        // call made by the first scan re-applies its attribute by path a few
        // milliseconds later, in this process, and may get to the new directory
        // first. See the `exclusion` module.)
        fs::remove_dir_all(home.join("a/node_modules")).unwrap();
        fs::create_dir(home.join("a/node_modules")).unwrap();
        // A project that did not exist before is counted exactly.
        fs::create_dir_all(home.join("f/node_modules")).unwrap();
        fs::write(home.join("f/package.json"), "{}").unwrap();
        let third = scan(&e, &e.cfg.roots, true, false);
        assert!(exclusion::is_excluded(&home.join("a/node_modules")) && exclusion::is_excluded(&home.join("f/node_modules")));
        assert_eq!(third.count(Action::Excluded) + third.count(Action::AlreadyExcluded), 5);
        assert!(third.records.iter().any(|r| r.action == Action::Excluded && r.path == home.join("f/node_modules")));
    }

    #[test]
    fn keep_patterns_prune_whole_subtrees() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        tree(&home);
        let e = engine(&home, "keep = [\"~/a\", \"**/.venv\"]");
        let report = scan(&e, &e.cfg.roots, true, false);
        assert!(!exclusion::is_excluded(&home.join("a/node_modules")));
        assert!(!exclusion::is_excluded(&home.join("d/.venv")));
        assert_eq!(report.count(Action::Excluded), 2);
        assert_eq!(report.count(Action::Kept), 1, "the .venv is reported as kept; ~/a is skipped silently");
    }

    #[test]
    fn footprint_and_sizes() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        tree(&home);
        fs::write(home.join("b/target/debug/blob"), vec![0u8; 200_000]).unwrap();
        let e = engine(&home, "");
        scan(&e, &e.cfg.roots, true, false);
        exclusion::exclude(&home.join("c"), "manual").unwrap();
        xattr::remove(home.join("c"), exclusion::MANAGED_XATTR).unwrap(); // pretend someone else did it
        exclusion::set_keep_marker(&home.join("c/node_modules"), true).unwrap();

        let mut fp = footprint(&e, &e.cfg.roots);
        assert_eq!(fp.excluded.len(), 5);
        assert_eq!(fp.excluded.iter().filter(|l| l.managed.is_some()).count(), 4);
        assert!(fp.keep_marked.is_empty(), "markers inside excluded trees are not walked");
        measure(&mut fp.excluded);
        let target = fp.excluded.iter().find(|l| l.path.ends_with("b/target")).unwrap();
        assert!(target.bytes.unwrap() >= 200_000);
        assert_eq!(human_size(1_500_000), "1.5 MB");
        assert_eq!(human_size(900), "900 B");
    }
}
