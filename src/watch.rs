//! Event-driven mode: exclude a directory moments after it appears, instead of
//! waiting for the next scheduled scan while Time Machine backs it up hourly.
//!
//! FSEvents delivers file-level events for everything under the roots. Almost
//! all of them are irrelevant (an `npm install` produces ~100k), so events are
//! triaged by name alone, with no system calls, and only the handful that could
//! change a verdict reach [`Engine::handle`].

use std::collections::HashSet;
use std::ffi::{CStr, OsStr, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::path::{Path, PathBuf};
use std::ptr::NonNull;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use anyhow::{Result, bail};
use dispatch2::{DispatchQueue, DispatchQueueAttr};
use objc2_core_foundation::{CFArray, CFString};
use objc2_core_services::{
    ConstFSEventStreamRef, FSEventStreamContext, FSEventStreamCreate, FSEventStreamEventFlags, FSEventStreamEventId, FSEventStreamRef,
    FSEventStreamSetDispatchQueue, FSEventStreamSetExclusionPaths, FSEventStreamStart, kFSEventStreamCreateFlagFileEvents, kFSEventStreamCreateFlagIgnoreSelf,
    kFSEventStreamCreateFlagNoDefer, kFSEventStreamEventFlagHistoryDone, kFSEventStreamEventFlagItemCreated, kFSEventStreamEventFlagItemIsDir,
    kFSEventStreamEventFlagItemIsFile, kFSEventStreamEventFlagItemRenamed, kFSEventStreamEventFlagItemXattrMod, kFSEventStreamEventFlagKernelDropped,
    kFSEventStreamEventFlagMount, kFSEventStreamEventFlagMustScanSubDirs, kFSEventStreamEventFlagRootChanged, kFSEventStreamEventFlagUnmount,
    kFSEventStreamEventFlagUserDropped,
};

use crate::engine::{Action, Engine};
use crate::rules::CACHEDIR_TAG;
use crate::{exclusion, scan};

/// `kFSEventStreamEventIdSinceNow`
const SINCE_NOW: FSEventStreamEventId = u64::MAX;
/// Seconds FSEvents may batch events before delivering them. The first event
/// of a burst is delivered immediately (`NoDefer`).
const LATENCY: f64 = 0.3;
/// FSEvents accepts at most this many exclusion paths per stream.
const MAX_EXCLUSION_PATHS: usize = 8;

const LOST: u32 = kFSEventStreamEventFlagMustScanSubDirs | kFSEventStreamEventFlagUserDropped | kFSEventStreamEventFlagKernelDropped;
const NOISE: u32 = kFSEventStreamEventFlagRootChanged | kFSEventStreamEventFlagMount | kFSEventStreamEventFlagUnmount | kFSEventStreamEventFlagHistoryDone;
const APPEARED: u32 = kFSEventStreamEventFlagItemCreated | kFSEventStreamEventFlagItemRenamed;

#[derive(Debug, PartialEq, Eq)]
enum Msg {
    /// A directory that may need excluding.
    Dir(PathBuf),
    /// A sentinel file appeared: its sibling directories may now match.
    Sentinel { parent: PathBuf, name: String },
    /// FSEvents lost events below this path.
    Rescan(PathBuf),
    /// A `.git` appeared here: with `repos_only`, matches below it now count.
    NewRepo(PathBuf),
}

/// Decide from the path and flags alone whether an event can matter.
fn triage(engine: &Engine, path: &Path, flags: u32) -> Option<Msg> {
    if flags & LOST != 0 {
        return Some(Msg::Rescan(path.to_path_buf()));
    }
    if flags & NOISE != 0 {
        return None;
    }
    let name = path.file_name()?.to_str()?;
    if name == ".git" {
        // A directory for `git init`/`clone`, a file for worktrees and submodules.
        return (flags & APPEARED != 0).then(|| Msg::NewRepo(path.parent().unwrap_or(path).to_path_buf()));
    }
    if flags & kFSEventStreamEventFlagItemIsDir != 0 {
        // An attribute change counts too: someone may have removed the exclusion.
        let relevant = flags & (APPEARED | kFSEventStreamEventFlagItemXattrMod) != 0;
        (relevant && (engine.cfg.rules.has_dir(name) || engine.cfg.is_cache_path(path))).then(|| Msg::Dir(path.to_path_buf()))
    } else if flags & kFSEventStreamEventFlagItemIsFile != 0 && flags & APPEARED != 0 {
        let parent = path.parent()?;
        if name == CACHEDIR_TAG {
            Some(Msg::Dir(parent.to_path_buf()))
        } else if engine.cfg.rules.is_sentinel(name) {
            Some(Msg::Sentinel { parent: parent.to_path_buf(), name: name.to_string() })
        } else {
            None
        }
    } else {
        None
    }
}

struct Context {
    engine: &'static Engine,
    tx: Sender<Msg>,
}

unsafe extern "C-unwind" fn on_events(
    _stream: ConstFSEventStreamRef,
    info: *mut c_void,
    count: usize,
    paths: NonNull<c_void>,
    flags: NonNull<FSEventStreamEventFlags>,
    _ids: NonNull<FSEventStreamEventId>,
) {
    // SAFETY: `info` is the leaked `Context` handed to FSEventStreamCreate, and
    // without `UseCFTypes` FSEvents passes `count` C strings and `count` flags.
    let ctx = unsafe { &*(info as *const Context) };
    let paths = paths.as_ptr() as *const *const c_char;
    for i in 0..count {
        let (path, flags) = unsafe { (CStr::from_ptr(*paths.add(i)), *flags.as_ptr().add(i)) };
        let path = Path::new(OsStr::from_bytes(path.to_bytes()));
        if let Some(msg) = triage(ctx.engine, path, flags) {
            let _ = ctx.tx.send(msg);
        }
    }
}

fn start_stream(engine: &'static Engine, tx: Sender<Msg>) -> Result<FSEventStreamRef> {
    let cfg = &engine.cfg;
    let cf_paths = |paths: &mut dyn Iterator<Item = &PathBuf>| {
        let strings: Vec<_> = paths.map(|p| CFString::from_str(&p.to_string_lossy())).collect();
        let refs: Vec<&CFString> = strings.iter().map(|s| &**s).collect();
        CFArray::from_objects(&refs)
    };
    let roots = cf_paths(&mut cfg.roots.iter());
    let skipped = cf_paths(&mut cfg.skip.iter().filter(|s| cfg.roots.iter().any(|r| s.starts_with(r))).take(MAX_EXCLUSION_PATHS));

    let ctx = Box::leak(Box::new(Context { engine, tx }));
    let mut context = FSEventStreamContext { version: 0, info: (ctx as *mut Context).cast(), retain: None, release: None, copyDescription: None };
    let flags = kFSEventStreamCreateFlagFileEvents | kFSEventStreamCreateFlagNoDefer | kFSEventStreamCreateFlagIgnoreSelf;
    // SAFETY: the callback matches the non-CFTypes signature, the context outlives
    // the stream (it is leaked), and the arrays hold CFStrings as required.
    unsafe {
        let stream = FSEventStreamCreate(None, Some(on_events), &mut context, roots.as_opaque(), SINCE_NOW, LATENCY, flags);
        if stream.is_null() {
            bail!("FSEventStreamCreate failed");
        }
        FSEventStreamSetExclusionPaths(stream, skipped.as_opaque());
        let queue = DispatchQueue::new("daneel.fsevents", DispatchQueueAttr::SERIAL);
        FSEventStreamSetDispatchQueue(stream, Some(&queue));
        std::mem::forget(queue); // lives as long as the process
        if !FSEventStreamStart(stream) {
            bail!("FSEventStreamStart failed");
        }
        Ok(stream)
    }
}

fn timestamp() -> String {
    // SAFETY: plain libc calls on local, initialised values.
    unsafe {
        let now = libc::time(std::ptr::null_mut());
        let mut tm: libc::tm = std::mem::zeroed();
        libc::localtime_r(&now, &mut tm);
        format!("{:04}-{:02}-{:02} {:02}:{:02}:{:02}", tm.tm_year + 1900, tm.tm_mon + 1, tm.tm_mday, tm.tm_hour, tm.tm_min, tm.tm_sec)
    }
}

fn log(message: impl AsRef<str>) {
    eprintln!("{} {}", timestamp(), message.as_ref());
}

struct Watcher {
    engine: &'static Engine,
    /// Log what would happen without changing anything.
    dry_run: bool,
    /// Excluded directories known to this process. Events from inside them are
    /// dropped without touching the disk. Only ever consulted for *ancestors* of
    /// an event path; the path itself is always checked for real, so a stale
    /// entry heals as soon as its directory is recreated.
    covered: HashSet<PathBuf>,
    /// Matching directories left alone because they are outside any repository.
    /// Events from inside them are dropped the same way.
    outside: HashSet<PathBuf>,
    reported_kept: HashSet<PathBuf>,
}

impl Watcher {
    /// Is `path` strictly inside a directory whose fate is already settled?
    fn inside_settled(&self, path: &Path) -> bool {
        path.ancestors().skip(1).any(|a| self.covered.contains(a) || self.outside.contains(a))
    }

    fn full_scan(&mut self, roots: &[PathBuf], with_caches: bool, summary: bool) {
        let cfg = &self.engine.cfg;
        let report = scan::scan(self.engine, roots, with_caches, self.dry_run);
        for rec in &report.records {
            match rec.action {
                Action::Excluded | Action::WouldExclude => {
                    log(format!("{} {} [{}]", rec.action.label(), cfg.display(&rec.path), rec.detail.as_deref().unwrap_or("")))
                }
                Action::Failed => log(format!("FAILED {}: {}", cfg.display(&rec.path), rec.detail.as_deref().unwrap_or(""))),
                _ => {}
            }
        }
        for path in &report.unreadable {
            log(format!("cannot read {} (grant Full Disk Access to let daneel see it)", cfg.display(path)));
        }
        if summary {
            log(format!(
                "scan: {} {}, {} already excluded, {} kept, {} outside repositories, {} failed ({} directories in {:.2}s)",
                report.count(Action::Excluded) + report.count(Action::WouldExclude),
                if self.dry_run { "would be excluded" } else { "excluded" },
                report.count(Action::AlreadyExcluded),
                report.count(Action::Kept),
                report.count(Action::OutsideRepo),
                report.count(Action::Failed),
                report.dirs,
                report.elapsed.as_secs_f64()
            ));
        }
        self.outside.extend(report.records.iter().filter(|r| r.action == Action::OutsideRepo).map(|r| r.path.clone()));
        self.covered.extend(report.covered);
    }

    fn consider(&mut self, path: &Path) {
        let cfg = &self.engine.cfg;
        if cfg.is_skipped(path) || self.inside_settled(path) {
            return;
        }
        let rec = self.engine.handle(path, self.dry_run);
        if rec.action != Action::OutsideRepo {
            self.outside.remove(path);
        }
        match rec.action {
            Action::Excluded | Action::WouldExclude => {
                log(format!("{} {} [{}]", rec.action.label(), cfg.display(path), rec.detail.as_deref().unwrap_or("")));
                self.covered.insert(path.to_path_buf());
            }
            Action::AlreadyExcluded => {
                self.covered.insert(path.to_path_buf());
            }
            Action::Covered => {
                // An excluded ancestor this process had not seen yet.
                if let Some(ancestor) = exclusion::excluded_ancestor(path) {
                    self.covered.insert(ancestor.to_path_buf());
                }
            }
            other => {
                self.covered.remove(path);
                if other == Action::OutsideRepo {
                    self.outside.insert(path.to_path_buf());
                } else if other == Action::Failed {
                    log(format!("FAILED {}: {}", cfg.display(path), rec.detail.as_deref().unwrap_or("")));
                } else if other == Action::Kept && self.reported_kept.insert(path.to_path_buf()) {
                    log(format!("kept {} [{}]", cfg.display(path), rec.detail.as_deref().unwrap_or("")));
                }
            }
        }
    }

    fn handle(&mut self, msg: Msg) {
        match msg {
            Msg::Dir(path) => self.consider(&path),
            Msg::Sentinel { parent, name } => {
                if self.engine.cfg.is_skipped(&parent) || self.covered.contains(&parent) || self.outside.contains(&parent) || self.inside_settled(&parent) {
                    return;
                }
                for dir in self.engine.cfg.rules.dirs_for_sentinel(&name) {
                    self.consider(&parent.join(dir));
                }
            }
            Msg::Rescan(path) => {
                log(format!("events were dropped below {}, rescanning it", self.engine.cfg.display(&path)));
                if path.is_dir() && !self.engine.cfg.is_skipped(&path) {
                    self.full_scan(&[path], false, true);
                }
            }
            Msg::NewRepo(path) => {
                if self.engine.cfg.is_skipped(&path) || self.covered.contains(&path) || self.inside_settled(&path) || !path.is_dir() {
                    return;
                }
                // Directories set aside as "outside a repository" are inside one now.
                self.outside.retain(|p| !p.starts_with(&path));
                self.full_scan(&[path], false, false);
            }
        }
    }
}

pub fn run(engine: Engine, rescan_hours: u64, dry_run: bool) -> Result<()> {
    // The engine is shared with the FSEvents callback for the life of the process.
    let engine: &'static Engine = Box::leak(Box::new(engine));
    let cfg = &engine.cfg;
    for missing in &cfg.missing_roots {
        log(format!("root {} does not exist, skipping it", cfg.display(missing)));
    }
    if cfg.roots.is_empty() {
        bail!("none of the configured roots exist");
    }

    // Start listening first, so nothing created during the initial scan is missed.
    let (tx, rx) = mpsc::channel();
    start_stream(engine, tx)?;
    if dry_run {
        log("dry run: nothing will be changed");
    }
    let mut watcher = Watcher { engine, dry_run, covered: HashSet::new(), outside: HashSet::new(), reported_kept: HashSet::new() };
    watcher.full_scan(&cfg.roots, true, true);
    log(format!("watching {}", cfg.roots.iter().map(|r| cfg.display(r)).collect::<Vec<_>>().join(", ")));

    let interval = Duration::from_secs(rescan_hours.max(1) * 3600);
    let mut next_scan = Instant::now() + interval;
    loop {
        match rx.recv_timeout(next_scan.saturating_duration_since(Instant::now())) {
            Ok(msg) => watcher.handle(msg),
            Err(RecvTimeoutError::Timeout) => {
                // Safety net: rebuild everything from the filesystem.
                watcher.covered.clear();
                watcher.outside.clear();
                watcher.reported_kept.clear();
                watcher.full_scan(&cfg.roots, true, true);
                next_scan = Instant::now() + interval;
            }
            Err(RecvTimeoutError::Disconnected) => bail!("the event stream closed unexpectedly"),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Config;

    const DIR: u32 = kFSEventStreamEventFlagItemIsDir;
    const FILE: u32 = kFSEventStreamEventFlagItemIsFile;
    const CREATED: u32 = kFSEventStreamEventFlagItemCreated;
    const MODIFIED: u32 = 0x1000;

    fn engine() -> Engine {
        let home = Path::new("/h");
        Engine::new(Config::from_toml("[caches]\npaths = [\"/h/big\"]", home, home.join("c.toml"), true).unwrap())
    }

    #[test]
    fn only_events_that_can_change_a_verdict_get_through() {
        let e = engine();
        let t = |p: &str, f: u32| triage(&e, Path::new(p), f);
        assert_eq!(t("/h/app/node_modules", DIR | CREATED), Some(Msg::Dir("/h/app/node_modules".into())));
        assert_eq!(t("/h/app/node_modules", DIR | kFSEventStreamEventFlagItemRenamed), Some(Msg::Dir("/h/app/node_modules".into())));
        assert_eq!(t("/h/app/node_modules", DIR | kFSEventStreamEventFlagItemXattrMod), Some(Msg::Dir("/h/app/node_modules".into())));
        assert_eq!(t("/h/big", DIR | CREATED), Some(Msg::Dir("/h/big".into())));
        assert_eq!(t("/h/app/.mypy_cache/CACHEDIR.TAG", FILE | CREATED), Some(Msg::Dir("/h/app/.mypy_cache".into())));
        assert_eq!(t("/h/app/package.json", FILE | CREATED), Some(Msg::Sentinel { parent: "/h/app".into(), name: "package.json".into() }));
        assert_eq!(t("/h/app/App.csproj", FILE | CREATED), Some(Msg::Sentinel { parent: "/h/app".into(), name: "App.csproj".into() }));
        assert_eq!(t("/h/app", kFSEventStreamEventFlagMustScanSubDirs), Some(Msg::Rescan("/h/app".into())));
        assert_eq!(t("/h/app/.git", DIR | CREATED), Some(Msg::NewRepo("/h/app".into())));
        assert_eq!(t("/h/wt/feature/.git", FILE | CREATED), Some(Msg::NewRepo("/h/wt/feature".into())));
        assert_eq!(t("/h/app/.git", DIR | MODIFIED), None);

        assert_eq!(t("/h/app/src", DIR | CREATED), None);
        assert_eq!(t("/h/app/node_modules", DIR | MODIFIED), None);
        assert_eq!(t("/h/app/node_modules", DIR | kFSEventStreamEventFlagItemRemoved), None);
        assert_eq!(t("/h/app/index.js", FILE | CREATED), None);
        assert_eq!(t("/h/app/package.json", FILE | MODIFIED), None);
        assert_eq!(t("/h/app/node_modules", FILE | CREATED), None, "a file named like a dependency directory");
        assert_eq!(t("/h", kFSEventStreamEventFlagRootChanged), None);
    }

    use objc2_core_services::kFSEventStreamEventFlagItemRemoved;
}
