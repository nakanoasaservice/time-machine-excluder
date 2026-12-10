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
use crate::git::Tracking;

#[derive(Default)]
pub struct ScanReport {
    pub records: Vec<Record>,
    /// Every excluded directory seen or created; the watcher uses it to drop
    /// events from inside those trees without touching the disk.
    pub covered: Vec<PathBuf>,
    pub dirs: usize,
    pub unreadable: Vec<PathBuf>,
    /// Matches kept only because git had no answer (see `KeepWhy::is_undecided`).
    pub undecided: Vec<PathBuf>,
    /// Matches kept because they hold files git tracks.
    pub tracked: Vec<PathBuf>,
    pub elapsed: Duration,
}

impl ScanReport {
    pub fn count(&self, action: Action) -> usize {
        self.records.iter().filter(|r| r.action == action).count()
    }

    fn note(&mut self, rec: Record) {
        if settles(rec.action) {
            self.covered.push(rec.path.clone());
        }
        self.records.push(rec);
    }

    /// Take in what a further walk found. The walk that led to its `roots`
    /// has counted them already.
    fn add(&mut self, walk: ScanReport, roots: &[PathBuf]) {
        self.dirs += walk.dirs.saturating_sub(roots.len());
        self.records.extend(walk.records);
        self.covered.extend(walk.covered);
        self.unreadable.extend(walk.unreadable);
        self.undecided.extend(walk.undecided);
        self.tracked.extend(walk.tracked);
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

/// Walk `roots`, excluding every directory the engine says should be excluded
/// and lifting the exclusions that git or the config has overruled since they
/// were made. `with_caches` also handles the fixed `[caches]` paths from the config.
pub fn scan(engine: &Engine, roots: &[PathBuf], with_caches: bool, dry_run: bool) -> ScanReport {
    scan_deferring(engine, roots, &[], with_caches, dry_run)
}

/// [`scan`], but without so much as opening the `defer` directories: the
/// caller scans those separately (see the watcher's permission gates).
pub fn scan_deferring(engine: &Engine, roots: &[PathBuf], defer: &[PathBuf], with_caches: bool, dry_run: bool) -> ScanReport {
    let started = Instant::now();
    let mut report = ScanReport::default();
    if with_caches {
        // These need no walk to be found, and the walks leave them alone.
        for cache in &engine.cfg.caches {
            let rec = engine.handle(cache, dry_run);
            if rec.action != Action::NoMatch {
                report.note(rec);
            }
        }
    }
    let first = pass(engine, roots, false, defer, with_caches, dry_run);
    report.add(first.report, &[]);
    let (mut reopened, mut kept) = (first.reopened, first.kept);
    while !reopened.is_empty() || !kept.is_empty() {
        // What a keep pattern covers is walked for the sake of exclusions
        // older than the pattern.
        let under_keep = pass(engine, &kept, true, defer, with_caches, dry_run);
        report.add(under_keep.report, &kept);
        // A directory git has just put back into the backup is walked like
        // any other it keeps: it may hold dependency directories of its own.
        let mut inside = pass(engine, &reopened, false, defer, false, dry_run);
        inside.report.records.retain(|rec| !reopened.contains(&rec.path));
        report.add(inside.report, &reopened);
        (reopened, kept) = (inside.reopened, inside.kept);
    }
    report.records.sort_by(|a, b| a.path.cmp(&b.path));
    report.unreadable.sort();
    report.elapsed = started.elapsed();
    report
}

/// What one walk found, and where it leaves others to look.
struct Pass {
    report: ScanReport,
    /// Directories whose exclusion git overruled. Nothing has looked inside yet.
    reopened: Vec<PathBuf>,
    /// Directories a keep pattern covers, which this walk did not enter.
    kept: Vec<PathBuf>,
}

/// Under a keep pattern a walk is after exclusions made before the pattern
/// was written, so it goes where the walk that made them went: past a matching
/// directory only if git tracks files in it, or cannot say.
fn was_entered(engine: &Engine, dir: &Path) -> bool {
    engine.cfg.keep_tracked && !matches!(engine.git.tracking(dir), Tracking::Untracked | Tracking::NotARepo)
}

/// One walk over `roots`. With `under_keep` every root is covered by a keep
/// pattern: nothing is excluded there, and what was is put back.
/// `skip_caches` leaves the fixed `[caches]` paths to the caller.
fn pass(engine: &Engine, roots: &[PathBuf], under_keep: bool, defer: &[PathBuf], skip_caches: bool, dry_run: bool) -> Pass {
    let cfg = &engine.cfg;
    let records = Mutex::new(Vec::new());
    let covered = Mutex::new(Vec::new());
    let unreadable = Mutex::new(Vec::new());
    let undecided = Mutex::new(Vec::new());
    let tracked = Mutex::new(Vec::new());
    let reviewable = Mutex::new(Vec::new());
    let kept = Mutex::new(Vec::new());
    let dirs = AtomicUsize::new(0);

    let note = |rec: Record| {
        if settles(rec.action) {
            covered.lock().unwrap().push(rec.path.clone());
        }
        records.lock().unwrap().push(rec);
    };

    // A root that is itself inside an excluded tree needs no walk, and one
    // that a keep pattern covers gets the walk for those.
    let mut walk_roots = Vec::new();
    for root in roots {
        if let Some(by) = exclusion::excluded_ancestor(root) {
            note(engine.apply(root, Verdict::Covered(by.to_path_buf()), dry_run));
        } else if under_keep || !cfg.keeps_deep(root) {
            walk_roots.push(root.clone());
        } else {
            dirs.fetch_add(1, Relaxed);
            kept.lock().unwrap().push(root.clone());
        }
    }

    let closed = cfg.skip.iter().chain(defer).cloned().collect();
    if let Some(walker) = walker(&walk_roots, closed, engine.walk_threads) {
        walker.run(|| {
            let (note, covered, unreadable, undecided, tracked, reviewable, kept, dirs) =
                (&note, &covered, &unreadable, &undecided, &tracked, &reviewable, &kept, &dirs);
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
                if cfg.is_skip_dir(path) || (skip_caches && cfg.is_cache_path(path)) {
                    return Skip;
                }
                if !under_keep && cfg.keeps(path) {
                    kept.lock().unwrap().push(path.to_path_buf());
                    return Skip;
                }
                // Under a keep pattern it is an ancestor that the pattern matches.
                let verdict = engine.verdict_unreviewed(path, under_keep);
                let next = match &verdict {
                    Verdict::NoMatch => return Continue,
                    // Someone else excluded a directory time-machine-excluder has no opinion on: prune quietly.
                    Verdict::AlreadyExcluded { managed: None, reason: None } => {
                        covered.lock().unwrap().push(path.to_path_buf());
                        return Skip;
                    }
                    // Excluded on time-machine-excluder's own judgement: git is asked about
                    // all of these together once the walk is over.
                    Verdict::AlreadyExcluded { managed: Some(was), .. } if engine.reviewable(path, was) => {
                        reviewable.lock().unwrap().push(path.to_path_buf());
                        Skip
                    }
                    // A committed vendor/ can still contain real dependency directories.
                    // (Everything else that is kept, including matches outside
                    // repositories, is pruned: nothing below it would be touched.)
                    Verdict::Kept { why: KeepWhy::Tracked, .. } => {
                        tracked.lock().unwrap().push(path.to_path_buf());
                        Continue
                    }
                    Verdict::Kept { why, .. } if why.is_undecided() => {
                        undecided.lock().unwrap().push(path.to_path_buf());
                        Continue
                    }
                    // A dry run leaves it excluded.
                    Verdict::Lift { .. } if dry_run => {
                        covered.lock().unwrap().push(path.to_path_buf());
                        Skip
                    }
                    // (Both only come up under a keep pattern.)
                    Verdict::Lift { .. } | Verdict::Kept { why: KeepWhy::Pattern, .. } if was_entered(engine, path) => Continue,
                    _ => Skip,
                };
                note(engine.apply(path, verdict, dry_run));
                next
            })
        });
    }

    let mut records = records.into_inner().unwrap();
    let mut covered = covered.into_inner().unwrap();
    let mut reopened = Vec::new();
    for dir in engine.overruled(&reviewable.into_inner().unwrap()) {
        let lifted = engine.lift(&dir, dry_run);
        if lifted.action == Action::Included {
            covered.retain(|path| path != &dir);
            reopened.push(dir.clone());
        }
        // In place of the "already excluded" the walk recorded.
        records.retain(|rec: &Record| rec.path != dir);
        records.push(lifted);
    }
    let report = ScanReport {
        records,
        covered,
        dirs: dirs.load(Relaxed),
        unreadable: unreadable.into_inner().unwrap(),
        undecided: undecided.into_inner().unwrap(),
        tracked: tracked.into_inner().unwrap(),
        elapsed: Duration::ZERO,
    };
    Pass { report, reopened, kept: kept.into_inner().unwrap() }
}

#[derive(Debug, Serialize)]
pub struct Listed {
    pub path: PathBuf,
    /// Provenance recorded by time-machine-excluder, if time-machine-excluder set the exclusion.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub managed: Option<String>,
    /// What the current rules say about the directory.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub matches: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub bytes: Option<u64>,
}

/// What time-machine-excluder has left behind on the filesystem.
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
    fn exclusions_git_has_overruled_are_lifted_and_looked_into() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        let repo = home.join("svc");
        // A vendored tree with a dependency directory of its own inside, a
        // second match that stays untracked, and one excluded by hand.
        for dir in ["vendor/tool/node_modules/dep", "node_modules/dep", "dist"] {
            fs::create_dir_all(repo.join(dir)).unwrap();
        }
        for file in ["go.mod", "package.json", "vendor/tool/package.json", "vendor/tool/main.go", "dist/app.js"] {
            fs::write(repo.join(file), "").unwrap();
        }
        crate::git::run(&repo, &["init", "-q"]);
        let e = Engine::new(Config::from_toml("", &home, home.join("config.toml"), true).unwrap());
        // As an earlier scan left things, back when nothing was tracked.
        for (dir, label) in [("vendor", "rule:go/vendor"), ("node_modules", "rule:javascript/node_modules"), ("dist", "manual")] {
            xattr::set(repo.join(dir), exclusion::TM_XATTR, b"com.apple.backupd").unwrap();
            xattr::set(repo.join(dir), exclusion::MANAGED_XATTR, label.as_bytes()).unwrap();
        }
        let actions = |report: &ScanReport| -> Vec<(String, Action)> {
            report.records.iter().map(|r| (r.path.strip_prefix(&repo).unwrap().to_string_lossy().into_owned(), r.action)).collect()
        };
        let settled = [("dist".to_string(), Action::AlreadyExcluded), ("node_modules".to_string(), Action::AlreadyExcluded)];

        let before = scan(&e, &e.cfg.roots, true, false);
        assert_eq!(actions(&before), [&settled[..], &[("vendor".to_string(), Action::AlreadyExcluded)]].concat());

        crate::git::run(&repo, &["add", "go.mod", "vendor/tool/main.go", "vendor/tool/package.json", "dist"]);
        let dry = scan(&e, &e.cfg.roots, true, true);
        assert_eq!(actions(&dry), [&settled[..], &[("vendor".to_string(), Action::WouldInclude)]].concat());
        assert!(exclusion::is_excluded(&repo.join("vendor")) && dry.covered.contains(&repo.join("vendor")));

        let report = scan(&e, &e.cfg.roots, true, false);
        assert_eq!(
            actions(&report),
            [&settled[..], &[("vendor".to_string(), Action::Included), ("vendor/tool/node_modules".to_string(), Action::Excluded)]].concat()
        );
        assert!(!exclusion::is_excluded(&repo.join("vendor")) && exclusion::managed_by(&repo.join("vendor")).is_none());
        assert!(exclusion::is_excluded(&repo.join("vendor/tool/node_modules")), "what is inside is handled in the same scan");
        assert!(exclusion::is_excluded(&repo.join("dist")), "an exclusion made by hand stands, tracked files or not");
        assert!(!report.covered.contains(&repo.join("vendor")) && report.covered.contains(&repo.join("vendor/tool/node_modules")));
        assert_eq!(report.tracked, [repo.join("vendor")]);
        assert_eq!(report.dirs, dry.dirs + 2, "vendor/tool and its node_modules are new to the walk, and nothing is counted twice");

        let after = scan(&e, &e.cfg.roots, true, false);
        assert_eq!(
            actions(&after),
            [&settled[..], &[("vendor".to_string(), Action::Kept), ("vendor/tool/node_modules".to_string(), Action::AlreadyExcluded)]].concat()
        );
    }

    #[test]
    fn nothing_is_excluded_under_a_keep_pattern() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        tree(&home);
        let e = engine(&home, "keep = [\"~/a\", \"**/.venv\"]");
        let report = scan(&e, &e.cfg.roots, true, false);
        assert!(!exclusion::is_excluded(&home.join("a/node_modules")));
        assert!(!exclusion::is_excluded(&home.join("d/.venv")));
        assert_eq!(report.count(Action::Excluded), 2);
        let kept: Vec<_> = report.records.iter().filter(|r| r.action == Action::Kept).map(|r| r.path.clone()).collect();
        assert_eq!(kept, [home.join("a/node_modules"), home.join("d/.venv")], "what matches is reported, and not walked into");
        assert_eq!(report.dirs, scan(&engine(&home, ""), &e.cfg.roots, true, true).dirs, "~/a costs no more to walk than it would without the pattern");
    }

    #[test]
    fn exclusions_older_than_a_keep_pattern_are_lifted() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        // A project to be backed up whole from now on, with a repository in it
        // that commits its vendor directory; a fixture; and a project nobody
        // wrote a pattern for.
        for dir in [
            "legacy/app/node_modules/dep",
            "legacy/app/dist",
            "legacy/theirs",
            "legacy/svc/vendor/tool/node_modules/dep",
            "legacy/svc/node_modules/dep/node_modules",
            "web/fixtures/node_modules",
            "web/node_modules",
        ] {
            fs::create_dir_all(home.join(dir)).unwrap();
        }
        for file in [
            "legacy/app/package.json",
            "legacy/svc/go.mod",
            "legacy/svc/package.json",
            "legacy/svc/vendor/tool/main.go",
            "legacy/svc/vendor/tool/package.json",
            "legacy/svc/node_modules/dep/package.json",
            "web/fixtures/package.json",
            "web/package.json",
        ] {
            fs::write(home.join(file), "").unwrap();
        }
        crate::git::run(&home.join("legacy/svc"), &["init", "-q"]);
        crate::git::run(&home.join("legacy/svc"), &["add", "go.mod", "vendor/tool/main.go"]);
        // As scans left things before `keep` was written.
        let rule = "rule:javascript/node_modules";
        let older = ["legacy/app/node_modules", "legacy/svc/vendor/tool/node_modules", "web/fixtures/node_modules"];
        for (dir, label) in older.iter().map(|dir| (*dir, rule)).chain([("legacy/app/dist", "manual")]) {
            xattr::set(home.join(dir), exclusion::TM_XATTR, b"com.apple.backupd").unwrap();
            xattr::set(home.join(dir), exclusion::MANAGED_XATTR, label.as_bytes()).unwrap();
        }
        xattr::set(home.join("legacy/theirs"), exclusion::TM_XATTR, b"com.apple.backupd").unwrap();
        let e = engine(&home, "keep = [\"~/legacy\", \"**/fixtures/node_modules\"]");
        let actions = |report: &ScanReport| -> Vec<(String, Action)> {
            report.records.iter().map(|r| (r.path.strip_prefix(&home).unwrap().to_string_lossy().into_owned(), r.action)).collect()
        };
        let outcome = |lifted: Action, excluded: Action| {
            [
                ("legacy/app/dist", Action::AlreadyExcluded),
                ("legacy/app/node_modules", lifted),
                ("legacy/svc/node_modules", Action::Kept),
                ("legacy/svc/vendor", Action::Kept),
                ("legacy/svc/vendor/tool/node_modules", lifted),
                ("web/fixtures/node_modules", lifted),
                ("web/node_modules", excluded),
            ]
            .map(|(dir, action)| (dir.to_string(), action))
        };
        let is_excluded = |dir: &&str| exclusion::is_excluded(&home.join(dir));

        let dry = scan(&e, &e.cfg.roots, true, true);
        assert_eq!(actions(&dry), outcome(Action::WouldInclude, Action::WouldExclude));
        assert!(older.iter().all(is_excluded), "a dry run changes nothing");
        assert!(older.iter().all(|dir| dry.covered.contains(&home.join(dir))));

        let report = scan(&e, &e.cfg.roots, true, false);
        assert_eq!(actions(&report), outcome(Action::Included, Action::Excluded));
        assert!(!older.iter().any(is_excluded));
        assert!(older.iter().all(|dir| exclusion::managed_by(&home.join(dir)).is_none() && !report.covered.contains(&home.join(dir))));
        assert!(is_excluded(&"legacy/app/dist"), "an exclusion made by hand outranks a pattern");
        assert!(is_excluded(&"legacy/theirs"), "someone else's is not time-machine-excluder's to undo");
        assert!(is_excluded(&"web/node_modules"), "no pattern covers it");
        assert!(report.tracked.is_empty() && report.undecided.is_empty(), "nothing under a pattern hangs on git");
        assert_eq!(report.dirs, dry.dirs, "nothing is counted twice, and nothing untracked is walked into");

        let after = scan(&e, &e.cfg.roots, true, false);
        assert_eq!(actions(&after), outcome(Action::Kept, Action::AlreadyExcluded));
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
