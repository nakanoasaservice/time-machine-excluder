//! Event-driven mode: exclude a directory moments after it appears, instead of
//! waiting for the next scheduled scan while Time Machine backs it up hourly.
//!
//! FSEvents delivers file-level events for everything under the roots. Almost
//! all of them are irrelevant (an `npm install` produces ~100k), so events are
//! triaged by name alone, with no system calls, and only the handful that could
//! change a verdict get any further.
//!
//! Most of those are directories appearing. The other kind is a repository's
//! index being replaced: what git tracks may have changed. A directory time-machine-excluder
//! excluded earlier may hold tracked files now (see [`Verdict::Lift`]), and one
//! it kept for its tracked files may hold none any more.
//!
//! Run by launchd, the first read of Desktop, Documents or Downloads makes macOS
//! ask the user for permission, and the read blocks until the dialog is
//! answered. Those folders are "permission gates": each is read on a thread of
//! its own, so an unanswered dialog never holds up the rest (see [`Gate`]).
//!
//! The config file is watched as well. When it changes, the agent starts over
//! from the top (see [`start_over`]) rather than work out what the change means
//! for everything it has in its head.

use std::collections::{HashMap, HashSet};
use std::env;
use std::ffi::{CStr, OsStr, OsString, c_char, c_void};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::ptr::NonNull;
use std::sync::mpsc::{self, RecvTimeoutError, Sender};
use std::thread;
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

use crate::config::Config;
use crate::engine::{Action, Engine, KeepWhy, Record, Verdict};
use crate::exclusion;
use crate::git::Git;
use crate::rules::CACHEDIR_TAG;
use crate::scan::{self, ScanReport};

/// `kFSEventStreamEventIdSinceNow`
const SINCE_NOW: FSEventStreamEventId = u64::MAX;
/// Seconds FSEvents may batch events before delivering them. The first event
/// of a burst is delivered immediately (`NoDefer`).
const LATENCY: f64 = 0.3;
/// FSEvents accepts at most this many exclusion paths per stream.
const MAX_EXCLUSION_PATHS: usize = 8;
/// Threads for the agent's own scans: it is in no hurry, and two cost a
/// little less CPU than four.
const WALK_THREADS: usize = 2;
/// How long a gate may take to answer before the log says what it is waiting for.
const GATE_PATIENCE: Duration = Duration::from_secs(3);
/// FSEvents reports dropped events in bursts: deleting a large tree produces a
/// report every fraction of a second for as long as it takes. One rescan
/// answers them all, once no report has arrived for this long ...
const RESCAN_QUIET: Duration = Duration::from_secs(2);
/// ... or this long after the first one, if they keep coming.
const RESCAN_MAX_WAIT: Duration = Duration::from_secs(30);
/// The config file is read this long after it was last touched: an editor
/// may save in several steps.
const CONFIG_QUIET: Duration = Duration::from_secs(1);

/// When to act on a burst that began at `first` and was last heard from at `now`.
/// (Git has bursts too: a rebase replaces the index once per commit.)
fn after_burst(first: Instant, now: Instant) -> Instant {
    (now + RESCAN_QUIET).min(first + RESCAN_MAX_WAIT)
}

const LOST: u32 = kFSEventStreamEventFlagMustScanSubDirs | kFSEventStreamEventFlagUserDropped | kFSEventStreamEventFlagKernelDropped;
const NOISE: u32 = kFSEventStreamEventFlagRootChanged | kFSEventStreamEventFlagMount | kFSEventStreamEventFlagUnmount | kFSEventStreamEventFlagHistoryDone;
const APPEARED: u32 = kFSEventStreamEventFlagItemCreated | kFSEventStreamEventFlagItemRenamed;

#[derive(Debug, PartialEq, Eq)]
enum Msg {
    /// A directory that may need excluding.
    Dir(PathBuf),
    /// A sentinel file appeared: its sibling directories may now match.
    Sentinel { parent: PathBuf, name: String },
    /// FSEvents lost events below this path. The flags say who dropped them.
    Rescan(PathBuf, u32),
    /// A `.git` appeared here: with `repos_only`, matches below it now count.
    NewRepo(PathBuf),
    /// Git replaced the index in this git directory: what it tracks may have changed.
    Index(PathBuf),
}

/// What the main loop receives.
enum Input {
    Fs(Msg),
    /// The scan of a permission gate came back.
    Gate(PathBuf, ScanReport),
    /// Something happened to the config file, or to one named like it nearby.
    Config,
}

/// A directory macOS may guard with a permission dialog (see
/// [`crate::config::Config::permission_gates`]). Its first read blocks until
/// the dialog is answered, which may be never, so a gate is only ever read on a
/// thread of its own, and events from behind it are left alone until one such
/// read has succeeded.
#[derive(Clone, Copy, Default)]
struct Gate {
    /// A scan has come back without being refused.
    readable: bool,
    /// A scan is in flight, possibly stuck behind an unanswered dialog.
    scanning: bool,
}

/// Git sometimes has no answer yet (a repository being initialised, an index
/// locked by a checkout). The directory is looked at again after this long,
/// then after twice as long, and so on ...
const RETRY_FIRST: Duration = Duration::from_secs(1);
/// ... this many times (about a minute in all) before the daily scan takes over.
const RETRY_ATTEMPTS: u8 = 6;

/// A directory to look at again.
struct Retry {
    path: PathBuf,
    due: Instant,
    /// How many retries came before this one.
    attempt: u8,
}

/// Reports of dropped events waiting for their rescan.
#[derive(Default)]
struct Dropped {
    /// The trees to rescan, none inside another.
    trees: Vec<PathBuf>,
    reports: usize,
    flags: u32,
    first: Option<Instant>,
    /// When to rescan.
    due: Option<Instant>,
}

impl Dropped {
    fn add(&mut self, path: PathBuf, flags: u32, now: Instant) {
        if !self.trees.iter().any(|tree| path.starts_with(tree)) {
            self.trees.retain(|tree| !tree.starts_with(&path));
            self.trees.push(path);
        }
        self.reports += 1;
        self.flags |= flags;
        let first = *self.first.get_or_insert(now);
        self.due = Some(after_burst(first, now));
    }

    /// Where the events were lost, as far as FSEvents says. Neither is
    /// unusual: creating or deleting some 20,000 files at once is enough.
    fn cause(&self) -> &'static str {
        match (self.flags & kFSEventStreamEventFlagKernelDropped != 0, self.flags & kFSEventStreamEventFlagUserDropped != 0) {
            (true, true) => "buffers overflowed in the kernel and in the FSEvents daemon",
            (true, false) => "the kernel's buffer overflowed",
            (false, true) => "the FSEvents daemon's buffer overflowed",
            (false, false) => "FSEvents merged them",
        }
    }
}

/// A repository whose index changed, waiting for git to be asked again about
/// what time-machine-excluder excluded in it, or kept for the tracked files in it.
struct Review {
    first: Instant,
    due: Instant,
}

/// Is `dir` where a work tree's index lives, going by its name? `.git` itself,
/// or `worktrees/<name>` inside one for a linked worktree.
fn looks_like_git_dir(dir: &Path) -> bool {
    let named = |dir: Option<&Path>, name: &str| dir.and_then(Path::file_name) == Some(OsStr::new(name));
    named(Some(dir), ".git") || named(dir.parent(), "worktrees")
}

/// Decide from the path and flags alone whether an event can matter.
fn triage(engine: &Engine, path: &Path, flags: u32) -> Option<Msg> {
    if flags & LOST != 0 {
        return Some(Msg::Rescan(path.to_path_buf(), flags & LOST));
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
        } else if name == "index" && looks_like_git_dir(parent) {
            // Git writes the new index beside the old one and renames it into place.
            Some(Msg::Index(parent.to_path_buf()))
        } else if engine.cfg.rules.is_sentinel(name) {
            Some(Msg::Sentinel { parent: parent.to_path_buf(), name: name.to_string() })
        } else {
            None
        }
    } else {
        None
    }
}

/// Where a change to the config file at `path` shows up: in the directory the
/// path names, and, if a symbolic link is involved (dotfile managers like
/// those), at the file it leads to. Returns those places to listen in, and
/// what the file is called in them.
fn config_whereabouts(path: &Path) -> (Vec<PathBuf>, Vec<OsString>) {
    let (mut places, mut names) = (Vec::new(), Vec::new());
    if let (Some(dir), Some(name)) = (path.parent(), path.file_name()) {
        places.push(dir.to_path_buf());
        names.push(name.to_os_string());
    }
    // The file a link leads to is listened to by itself, not together with
    // everything beside it: for a config managed with nix, "beside it" is
    // the whole nix store.
    if let Ok(real) = std::fs::canonicalize(path)
        && real != path
        && let Some(name) = real.file_name()
    {
        if !names.iter().any(|known| known == name) {
            names.push(name.to_os_string());
        }
        places.push(real);
    }
    (places, names)
}

/// Has the config changed since `cfg` was read, into one the agent can run by?
/// `Err` says why it cannot.
fn config_changed(cfg: &Config, explicit: Option<&Path>) -> Result<bool, String> {
    match Config::load(explicit) {
        Ok(today) if cfg.is_current(&today) => Ok(false),
        Ok(today) if today.roots.is_empty() => Err("none of the configured roots exist".into()),
        Ok(_) => Ok(true),
        Err(e) => Err(format!("{e:#}")),
    }
}

/// Run the program afresh, with the arguments it was started with, in place
/// of this process: same pid, same log, and nothing left of what was decided
/// under the old config. Returns only if that failed, with the reason.
fn start_over() -> String {
    let program = match env::current_exe() {
        Ok(program) => program,
        Err(e) => return format!("the program cannot find itself: {e}"),
    };
    let failure = Command::new(&program).args(env::args_os().skip(1)).exec();
    format!("{} could not be started: {failure}", program.display())
}

/// What an event (its path and flags) means to the main loop, if anything.
type Sift = dyn Fn(&Path, u32) -> Option<Input> + Send + Sync;

struct Context {
    sift: Box<Sift>,
    tx: Sender<Input>,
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
        if let Some(input) = (ctx.sift)(path, flags) {
            let _ = ctx.tx.send(input);
        }
    }
}

/// Listen for events below `paths`, except below `skipped`, and send on what
/// `sift` makes of each.
fn start_stream(
    paths: &[PathBuf],
    skipped: &[PathBuf],
    sift: impl Fn(&Path, u32) -> Option<Input> + Send + Sync + 'static,
    tx: Sender<Input>,
) -> Result<FSEventStreamRef> {
    let cf_paths = |paths: &[PathBuf]| {
        let strings: Vec<_> = paths.iter().map(|p| CFString::from_str(&p.to_string_lossy())).collect();
        let refs: Vec<&CFString> = strings.iter().map(|s| &**s).collect();
        CFArray::from_objects(&refs)
    };
    let (paths, skipped) = (cf_paths(paths), (!skipped.is_empty()).then(|| cf_paths(skipped)));

    let ctx = Box::leak(Box::new(Context { sift: Box::new(sift), tx }));
    let mut context = FSEventStreamContext { version: 0, info: (ctx as *mut Context).cast(), retain: None, release: None, copyDescription: None };
    let flags = kFSEventStreamCreateFlagFileEvents | kFSEventStreamCreateFlagNoDefer | kFSEventStreamCreateFlagIgnoreSelf;
    // SAFETY: the callback matches the non-CFTypes signature, the context outlives
    // the stream (it is leaked), and the arrays hold CFStrings as required.
    unsafe {
        let stream = FSEventStreamCreate(None, Some(on_events), &mut context, paths.as_opaque(), SINCE_NOW, LATENCY, flags);
        if stream.is_null() {
            bail!("FSEventStreamCreate failed");
        }
        if let Some(skipped) = &skipped {
            FSEventStreamSetExclusionPaths(stream, skipped.as_opaque());
        }
        let queue = DispatchQueue::new("time-machine-excluder.fsevents", DispatchQueueAttr::SERIAL);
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
    tx: Sender<Input>,
    /// Excluded directories known to this process. Events from inside them are
    /// dropped without touching the disk. Only ever consulted for *ancestors* of
    /// an event path; the path itself is always checked for real, so a stale
    /// entry heals as soon as its directory is recreated. It also says which
    /// repositories hold anything worth a review when their index changes.
    covered: HashSet<PathBuf>,
    /// Matching directories left alone because they are outside any repository.
    /// Events from inside them are dropped the same way.
    outside: HashSet<PathBuf>,
    /// Matching directories kept because they hold tracked files: the other
    /// half of what a changed index can affect.
    tracked: HashSet<PathBuf>,
    reported_kept: HashSet<PathBuf>,
    gates: HashMap<PathBuf, Gate>,
    dropped: Dropped,
    retries: Vec<Retry>,
    /// By work tree.
    reviews: HashMap<PathBuf, Review>,
}

impl Watcher {
    fn new(engine: &'static Engine, dry_run: bool, tx: Sender<Input>) -> Watcher {
        let gates = engine.cfg.permission_gates().into_iter().map(|gate| (gate, Gate::default())).collect();
        Watcher {
            engine,
            dry_run,
            tx,
            covered: HashSet::new(),
            outside: HashSet::new(),
            tracked: HashSet::new(),
            reported_kept: HashSet::new(),
            gates,
            dropped: Dropped::default(),
            retries: Vec::new(),
            reviews: HashMap::new(),
        }
    }

    /// Is `path` strictly inside a directory whose fate is already settled?
    fn inside_settled(&self, path: &Path) -> bool {
        path.ancestors().skip(1).any(|a| self.covered.contains(a) || self.outside.contains(a))
    }

    /// The gate that `path` is, or lies behind.
    fn gate_of(&self, path: &Path) -> Option<(&PathBuf, Gate)> {
        self.gates.iter().find(|(gate, _)| path.starts_with(gate)).map(|(gate, state)| (gate, *state))
    }

    /// Touching `path` could wait on a permission dialog, or access was refused.
    fn behind_closed_gate(&self, path: &Path) -> bool {
        self.gate_of(path).is_some_and(|(_, gate)| !gate.readable)
    }

    /// Scan `roots` now, except for what lies behind permission gates: each gate
    /// is read on its own thread and reports back through the channel.
    fn scan_tree(&mut self, roots: &[PathBuf], with_caches: bool, summary: bool) {
        let (mut now, mut gated) = (Vec::new(), Vec::new());
        for root in roots {
            match self.gate_of(root) {
                Some((gate, _)) if gate == root => gated.push(root.clone()),
                // Below a gate: safe once the gate has been read. Until then the
                // gate's own scan is what gets there.
                Some((_, gate)) => {
                    if gate.readable {
                        now.push(root.clone());
                    }
                }
                None => {
                    gated.extend(self.gates.keys().filter(|gate| gate.starts_with(root)).cloned());
                    now.push(root.clone());
                }
            }
        }
        if !now.is_empty() || with_caches {
            let report = scan::scan_deferring(self.engine, &now, &gated, with_caches, self.dry_run);
            self.absorb(report, summary.then_some(""));
        }
        for gate in gated {
            self.scan_gate(gate);
        }
    }

    fn scan_gate(&mut self, gate: PathBuf) {
        let Some(state) = self.gates.get_mut(&gate) else { return };
        if state.scanning {
            return; // an earlier read is still waiting for its dialog
        }
        state.scanning = true;
        let (engine, dry_run, tx) = (self.engine, self.dry_run, self.tx.clone());
        thread::spawn(move || {
            let report = scan::scan(engine, std::slice::from_ref(&gate), false, dry_run);
            let _ = tx.send(Input::Gate(gate, report));
        });
    }

    fn gate_scanned(&mut self, gate: PathBuf, report: ScanReport) {
        let cfg = &self.engine.cfg;
        let refused = report.unreadable.contains(&gate);
        if let Some(state) = self.gates.get_mut(&gate) {
            *state = Gate { readable: !refused, scanning: false };
        }
        if refused {
            log(format!(
                "macOS does not let time-machine-excluder read {}, so nothing in there is handled (allow it under System Settings > Privacy & Security > Files and Folders and restart the agent with `{}`, or add it to `skip`)",
                cfg.display(&gate),
                crate::service::Keeper::here().restart()
            ));
        } else {
            self.absorb(report, Some(&format!(" of {}", cfg.display(&gate))));
        }
    }

    /// Rescan the trees FSEvents lost events for.
    fn rescan_dropped(&mut self) {
        let dropped = std::mem::take(&mut self.dropped);
        let reports = if dropped.reports == 1 { "1 report".to_string() } else { format!("{} reports", dropped.reports) };
        for path in &dropped.trees {
            log(format!("events were dropped below {} ({reports}: {}), rescanning it", self.engine.cfg.display(path), dropped.cause()));
            if path.is_dir() {
                self.scan_tree(std::slice::from_ref(path), false, true);
            }
        }
    }

    /// Say which gates are still waiting for an answer.
    fn report_waiting(&self) {
        let cfg = &self.engine.cfg;
        let mut waiting: Vec<String> = self.gates.iter().filter(|(_, gate)| gate.scanning && !gate.readable).map(|(path, _)| cfg.display(path)).collect();
        if !waiting.is_empty() {
            waiting.sort();
            log(format!("waiting for macOS to allow access to {} (answer its dialogs); everything else is being watched", waiting.join(", ")));
        }
    }

    /// Log a scan's outcome and remember what it settled. `label` asks for a
    /// summary line: `""` for a plain scan, `" of ~/Documents"` for a gate.
    fn absorb(&mut self, report: ScanReport, label: Option<&str>) {
        let cfg = &self.engine.cfg;
        for rec in &report.records {
            match rec.action {
                Action::Excluded | Action::WouldExclude => {
                    log(format!("{} {} [{}]", rec.action.label(), cfg.display(&rec.path), rec.detail.as_deref().unwrap_or("")))
                }
                Action::Included | Action::WouldInclude => self.note_lift(rec),
                Action::Failed => log(format!("FAILED {}: {}", cfg.display(&rec.path), rec.detail.as_deref().unwrap_or(""))),
                _ => {}
            }
        }
        for path in &report.unreadable {
            log(format!("cannot read {} (permission denied)", cfg.display(path)));
        }
        if let Some(label) = label {
            // A gate's scan may have spent most of its time waiting for a dialog.
            let size = if label.is_empty() {
                format!("{} directories in {:.2}s", report.dirs, report.elapsed.as_secs_f64())
            } else {
                format!("{} directories", report.dirs)
            };
            let lifted = match report.count(Action::Included) + report.count(Action::WouldInclude) {
                0 => String::new(),
                n => format!("{n} {}, ", if self.dry_run { "would be put back into the backup" } else { "put back into the backup" }),
            };
            log(format!(
                "scan{label}: {} {}, {lifted}{} already excluded, {} kept, {} outside repositories, {} failed ({size})",
                report.count(Action::Excluded) + report.count(Action::WouldExclude),
                if self.dry_run { "would be excluded" } else { "excluded" },
                report.count(Action::AlreadyExcluded),
                report.count(Action::Kept),
                report.count(Action::OutsideRepo),
                report.count(Action::Failed),
            ));
        }
        self.outside.extend(report.records.iter().filter(|r| r.action == Action::OutsideRepo).map(|r| r.path.clone()));
        self.covered.extend(report.covered);
        self.tracked.extend(report.tracked);
        for path in report.undecided {
            self.retry_later(&path, 0);
        }
    }

    /// An exclusion was lifted, or would have been: say so and forget the directory.
    fn note_lift(&mut self, rec: &Record) {
        let line = format!("{} {} [{}]", rec.action.label(), self.engine.cfg.display(&rec.path), rec.detail.as_deref().unwrap_or(""));
        if rec.action == Action::Included {
            self.covered.remove(&rec.path);
            self.reported_kept.insert(rec.path.clone());
            log(line);
        } else if self.reported_kept.insert(rec.path.clone()) {
            // A dry run changes nothing, so it would say this at every review.
            log(line);
        }
    }

    fn next_review(&self) -> Option<Instant> {
        self.reviews.values().map(|review| review.due).min()
    }

    fn run_due_reviews(&mut self, now: Instant) {
        let due: Vec<PathBuf> = self.reviews.iter().filter(|(_, review)| review.due <= now).map(|(work_tree, _)| work_tree.clone()).collect();
        for work_tree in due {
            self.reviews.remove(&work_tree);
            self.review(&work_tree);
        }
    }

    /// Ask git again about the directories inside `work_tree` whose fate hangs
    /// on what it tracks. If git is still busy nothing happens: it replaces the
    /// index once more when it is done, and that leads back here.
    fn review(&mut self, work_tree: &Path) {
        let engine = self.engine;
        let within = |dirs: &HashSet<PathBuf>| -> Vec<PathBuf> { dirs.iter().filter(|dir| dir.starts_with(work_tree)).cloned().collect() };

        // Excluded by time-machine-excluder, and holding tracked files now: back into the backup.
        let mut excluded = within(&self.covered);
        excluded.retain(|dir| exclusion::managed_by(dir).is_some_and(|was| engine.reviewable(dir, &was)));
        for dir in engine.overruled(&excluded) {
            let rec = engine.lift(&dir, self.dry_run);
            match rec.action {
                Action::Included => {
                    self.note_lift(&rec);
                    // Kept directories are looked into: there may be dependency directories further down.
                    self.scan_tree(&[dir], false, false);
                }
                Action::WouldInclude => self.note_lift(&rec),
                _ => log(format!("FAILED {}: {}", engine.cfg.display(&dir), rec.detail.as_deref().unwrap_or(""))),
            }
        }

        // Kept for their tracked files, and holding none any more (a `git add .`
        // taken back, say): judged afresh. Parents first, since excluding one
        // settles everything below it.
        let mut released = engine.released(&within(&self.tracked));
        released.sort();
        for dir in released {
            self.tracked.remove(&dir);
            self.consider(&dir);
        }
    }

    /// Queue another look at `path` unless it has had its share. Returns
    /// whether one is (now or already) queued.
    fn retry_later(&mut self, path: &Path, attempt: u8) -> bool {
        if self.retries.iter().any(|r| r.path == path) {
            return true;
        }
        if attempt >= RETRY_ATTEMPTS {
            return false;
        }
        self.retries.push(Retry { path: path.to_path_buf(), due: Instant::now() + RETRY_FIRST * (1 << attempt), attempt });
        true
    }

    fn next_retry(&self) -> Option<Instant> {
        self.retries.iter().map(|r| r.due).min()
    }

    fn run_due_retries(&mut self, now: Instant) {
        let (due, waiting): (Vec<Retry>, Vec<Retry>) = std::mem::take(&mut self.retries).into_iter().partition(|r| r.due <= now);
        self.retries = waiting;
        for retry in due {
            self.consider_again(&retry.path, retry.attempt + 1);
        }
    }

    fn consider(&mut self, path: &Path) {
        self.consider_again(path, 0);
    }

    /// `attempt` counts the earlier looks that ended without an answer from git.
    fn consider_again(&mut self, path: &Path, attempt: u8) {
        let cfg = &self.engine.cfg;
        if cfg.is_skipped(path) || self.behind_closed_gate(path) || self.inside_settled(path) {
            return;
        }
        // Unreviewed: whether git has overruled an existing exclusion is asked
        // when its index changes, not whenever something stirs in the directory.
        let verdict = self.engine.verdict_unreviewed(path, true);
        let undecided = matches!(&verdict, Verdict::Kept { why, .. } if why.is_undecided());
        if matches!(&verdict, Verdict::Kept { why: KeepWhy::Tracked, .. }) {
            self.tracked.insert(path.to_path_buf());
        } else {
            self.tracked.remove(path);
        }
        let rec = self.engine.apply(path, verdict, self.dry_run);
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
            // Excluded earlier, and turning up where a keep pattern covers it.
            Action::Included | Action::WouldInclude => self.note_lift(&rec),
            other => {
                self.covered.remove(path);
                if other == Action::OutsideRepo {
                    self.outside.insert(path.to_path_buf());
                } else if other == Action::Failed {
                    log(format!("FAILED {}: {}", cfg.display(path), rec.detail.as_deref().unwrap_or("")));
                } else if other == Action::Kept {
                    // Git may just be in the middle of something: say nothing yet.
                    if undecided && self.retry_later(path, attempt) {
                        return;
                    }
                    if self.reported_kept.insert(path.to_path_buf()) {
                        log(format!("kept {} [{}]", cfg.display(path), rec.detail.as_deref().unwrap_or("")));
                    }
                }
            }
        }
    }

    fn handle(&mut self, msg: Msg) {
        let cfg = &self.engine.cfg;
        match msg {
            Msg::Dir(path) => self.consider(&path),
            Msg::Sentinel { parent, name } => {
                let settled = self.covered.contains(&parent) || self.outside.contains(&parent) || self.inside_settled(&parent);
                if cfg.is_skipped(&parent) || self.behind_closed_gate(&parent) || settled {
                    return;
                }
                for dir in cfg.rules.dirs_for_sentinel(&name) {
                    self.consider(&parent.join(dir));
                }
            }
            Msg::Rescan(path, flags) => {
                if cfg.is_skipped(&path) || self.behind_closed_gate(&path) {
                    return;
                }
                // Not now: more of these usually follow (see RESCAN_QUIET).
                self.dropped.add(path, flags, Instant::now());
            }
            Msg::NewRepo(path) => {
                let settled = self.covered.contains(&path) || self.inside_settled(&path);
                if cfg.is_skipped(&path) || self.behind_closed_gate(&path) || settled || !path.is_dir() {
                    return;
                }
                // Directories set aside as "outside a repository" are inside one now.
                self.outside.retain(|p| !p.starts_with(&path));
                self.scan_tree(&[path], false, false);
            }
            Msg::Index(git_dir) => {
                let Some(work_tree) = Git::work_tree_behind(&git_dir) else { return };
                if cfg.is_skipped(&work_tree) || self.behind_closed_gate(&work_tree) {
                    return;
                }
                // Most repositories hold nothing a review could change: no timer, no git.
                if !self.covered.iter().chain(&self.tracked).any(|dir| dir.starts_with(&work_tree)) {
                    return;
                }
                // Not now: a commit or a rebase replaces the index several times.
                let now = Instant::now();
                let first = self.reviews.get(&work_tree).map_or(now, |review| review.first);
                self.reviews.insert(work_tree, Review { first, due: after_burst(first, now) });
            }
        }
    }
}

/// `explicit` is the config file the command line named, if it named one:
/// where [`Config::load`] is to look for a newer config.
pub fn run(mut engine: Engine, explicit: Option<&Path>, rescan_hours: u64, dry_run: bool) -> Result<()> {
    engine.walk_threads = engine.walk_threads.min(WALK_THREADS);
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
    let skipped: Vec<PathBuf> = cfg.skip.iter().filter(|s| cfg.roots.iter().any(|r| s.starts_with(r))).take(MAX_EXCLUSION_PATHS).cloned().collect();
    start_stream(&cfg.roots, &skipped, move |path, flags| triage(engine, path, flags).map(Input::Fs), tx.clone())?;
    // The config file has a stream to itself: it need not lie below a root.
    let (config_places, config_names) = config_whereabouts(&cfg.path);
    let is_config = move |path: &Path, _| path.file_name().is_some_and(|name| config_names.iter().any(|known| known == name)).then_some(Input::Config);
    start_stream(&config_places, &[], is_config, tx.clone())?;
    if dry_run {
        log("dry run: nothing will be changed");
    }
    let mut watcher = Watcher::new(engine, dry_run, tx);
    watcher.scan_tree(&cfg.roots, true, true);
    log(format!("watching {}", cfg.roots.iter().map(|r| cfg.display(r)).collect::<Vec<_>>().join(", ")));

    let interval = Duration::from_secs(rescan_hours.max(1) * 3600);
    let mut next_scan = Instant::now() + interval;
    let mut patience = Some(Instant::now() + GATE_PATIENCE);
    // When to read the config file again, and why the config it held last
    // time was not taken up (said once, not at every look).
    let mut config_due: Option<Instant> = None;
    let mut refused: Option<String> = None;
    loop {
        let now = Instant::now();
        if patience.is_some_and(|at| now >= at) {
            watcher.report_waiting();
            patience = None;
        }
        // Before the daily scan as well, in case a change went unreported.
        if config_due.is_some_and(|at| now >= at) || now >= next_scan {
            config_due = None;
            let problem = match config_changed(cfg, explicit) {
                Ok(false) => None,
                Ok(true) => {
                    log("the config has changed: starting over with it");
                    Some(start_over())
                }
                Err(problem) => Some(problem),
            };
            if let Some(problem) = &problem
                && refused.as_ref() != Some(problem)
            {
                // (A mistake in the file is reported over several lines, with the place it is in.)
                let detail: String = problem.lines().map(|line| format!("\n    {line}")).collect();
                log(format!("the config has changed, but cannot be used; carrying on with the previous one:{detail}"));
            }
            refused = problem;
        }
        if now >= next_scan {
            // Safety net: rebuild everything from the filesystem.
            watcher.covered.clear();
            watcher.outside.clear();
            watcher.tracked.clear();
            watcher.reported_kept.clear();
            watcher.dropped = Dropped::default();
            watcher.retries.clear();
            watcher.reviews.clear();
            engine.git.forget();
            watcher.scan_tree(&cfg.roots, true, true);
            next_scan = Instant::now() + interval;
        } else if watcher.dropped.due.is_some_and(|at| now >= at) {
            watcher.rescan_dropped();
        }
        watcher.run_due_retries(now);
        watcher.run_due_reviews(now);
        let deadline =
            [patience, config_due, watcher.dropped.due, watcher.next_retry(), watcher.next_review()].into_iter().flatten().fold(next_scan, Instant::min);
        match rx.recv_timeout(deadline.saturating_duration_since(Instant::now())) {
            Ok(Input::Fs(msg)) => watcher.handle(msg),
            Ok(Input::Gate(gate, report)) => watcher.gate_scanned(gate, report),
            Ok(Input::Config) => config_due = Some(Instant::now() + CONFIG_QUIET),
            Err(RecvTimeoutError::Timeout) => {}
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
        assert_eq!(t("/h/app", kFSEventStreamEventFlagMustScanSubDirs), Some(Msg::Rescan("/h/app".into(), kFSEventStreamEventFlagMustScanSubDirs)));
        let kernel = kFSEventStreamEventFlagMustScanSubDirs | kFSEventStreamEventFlagKernelDropped;
        assert_eq!(t("/h", kernel | DIR | CREATED), Some(Msg::Rescan("/h".into(), kernel)));
        assert_eq!(t("/h/app/.git", DIR | CREATED), Some(Msg::NewRepo("/h/app".into())));
        assert_eq!(t("/h/wt/feature/.git", FILE | CREATED), Some(Msg::NewRepo("/h/wt/feature".into())));
        assert_eq!(t("/h/app/.git", DIR | MODIFIED), None);
        let renamed = FILE | kFSEventStreamEventFlagItemRenamed;
        assert_eq!(t("/h/app/.git/index", renamed), Some(Msg::Index("/h/app/.git".into())));
        assert_eq!(t("/h/app/.git/worktrees/fix/index", renamed), Some(Msg::Index("/h/app/.git/worktrees/fix".into())));
        assert_eq!(t("/h/bare/worktrees/fix/index", renamed), Some(Msg::Index("/h/bare/worktrees/fix".into())));
        assert_eq!(t("/h/app/.git/index.lock", FILE | CREATED), None);
        assert_eq!(t("/h/app/.git/index", FILE | MODIFIED), None);
        assert_eq!(t("/h/app/.git/index", DIR | CREATED), None);
        assert_eq!(t("/h/app/search/index", renamed), None, "any other file called index");

        assert_eq!(t("/h/app/src", DIR | CREATED), None);
        assert_eq!(t("/h/app/node_modules", DIR | MODIFIED), None);
        assert_eq!(t("/h/app/node_modules", DIR | kFSEventStreamEventFlagItemRemoved), None);
        assert_eq!(t("/h/app/index.js", FILE | CREATED), None);
        assert_eq!(t("/h/app/package.json", FILE | MODIFIED), None);
        assert_eq!(t("/h/app/node_modules", FILE | CREATED), None, "a file named like a dependency directory");
        assert_eq!(t("/h", kFSEventStreamEventFlagRootChanged), None);
    }

    use objc2_core_services::kFSEventStreamEventFlagItemRemoved;

    /// A home directory with one project in `code` and one behind the
    /// `Documents` permission gate.
    fn home_with_a_gate() -> (tempfile::TempDir, PathBuf, &'static Engine) {
        let tmp = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(tmp.path()).unwrap();
        for project in ["code/app", "Documents/site"] {
            std::fs::create_dir_all(home.join(project).join("node_modules")).unwrap();
            std::fs::write(home.join(project).join("package.json"), "{}").unwrap();
        }
        let cfg = Config::from_toml("repos_only = false", &home, home.join("c.toml"), true).unwrap();
        (tmp, home, Box::leak(Box::new(Engine::new(cfg))))
    }

    fn next_gate(rx: &mpsc::Receiver<Input>) -> (PathBuf, ScanReport) {
        match rx.recv_timeout(Duration::from_secs(10)) {
            Ok(Input::Gate(gate, report)) => (gate, report),
            _ => panic!("no gate scan came back"),
        }
    }

    #[test]
    fn an_unanswered_permission_dialog_holds_up_nothing_else() {
        let (_tmp, home, engine) = home_with_a_gate();
        let docs = home.join("Documents");
        let (tx, rx) = mpsc::channel();
        let mut w = Watcher::new(engine, false, tx);
        assert_eq!(w.gates.keys().collect::<Vec<_>>(), [&docs]);

        // As if macOS were showing its dialog: the gate's scan never comes back.
        w.gates.get_mut(&docs).unwrap().scanning = true;
        w.scan_tree(std::slice::from_ref(&home), true, true);
        assert!(exclusion::is_excluded(&home.join("code/app/node_modules")), "the rest of the home directory is done");
        assert!(!exclusion::is_excluded(&home.join("Documents/site/node_modules")));
        assert!(rx.try_recv().is_err(), "no second read is queued behind the dialog");

        // Events from behind the gate are left alone; others are handled.
        w.handle(Msg::Dir(home.join("Documents/site/node_modules")));
        w.handle(Msg::Sentinel { parent: home.join("Documents/site"), name: "package.json".into() });
        w.handle(Msg::NewRepo(home.join("Documents/site")));
        w.handle(Msg::Rescan(docs.clone(), kFSEventStreamEventFlagMustScanSubDirs));
        assert!(!exclusion::is_excluded(&home.join("Documents/site/node_modules")));
        assert!(rx.try_recv().is_err());
        std::fs::create_dir_all(home.join("code/app/.next")).unwrap();
        w.handle(Msg::Dir(home.join("code/app/.next")));
        assert!(exclusion::is_excluded(&home.join("code/app/.next")));

        // The dialog is answered: the scan comes back and the gate opens.
        w.gates.get_mut(&docs).unwrap().scanning = false;
        w.scan_gate(docs.clone());
        let (gate, report) = next_gate(&rx);
        w.gate_scanned(gate, report);
        assert!(exclusion::is_excluded(&home.join("Documents/site/node_modules")));
        std::fs::create_dir_all(home.join("Documents/site/.next")).unwrap();
        w.handle(Msg::Dir(home.join("Documents/site/.next")));
        assert!(exclusion::is_excluded(&home.join("Documents/site/.next")), "events behind an open gate are handled");
    }

    #[test]
    fn a_directory_git_cannot_vouch_for_yet_is_looked_at_again() {
        let tmp = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(tmp.path()).unwrap();
        let app = home.join("code/app");
        std::fs::create_dir_all(app.join("node_modules")).unwrap();
        std::fs::write(app.join("package.json"), "{}").unwrap();
        let git = crate::git::Git::locate(None);
        let init = std::process::Command::new(git.path().expect("tests need git")).arg("-C").arg(&app).args(["init", "-q"]).status().unwrap();
        assert!(init.success());
        let engine: &'static Engine = Box::leak(Box::new(Engine::new(Config::from_toml("", &home, home.join("c.toml"), true).unwrap())));
        let (tx, _rx) = mpsc::channel();
        let mut w = Watcher::new(engine, false, tx);
        let (nm, lock) = (app.join("node_modules"), app.join(".git/index.lock"));

        // A checkout is in flight: the index cannot be trusted, so nothing happens yet.
        std::fs::write(&lock, "").unwrap();
        w.handle(Msg::Dir(nm.clone()));
        assert!(!exclusion::is_excluded(&nm));
        assert_eq!(w.retries.iter().map(|r| (r.path.clone(), r.attempt)).collect::<Vec<_>>(), [(nm.clone(), 0)]);
        // The same goes for a directory found by a scan, without queueing it twice.
        w.scan_tree(std::slice::from_ref(&home), false, false);
        assert_eq!(w.retries.len(), 1);

        // Still locked at the first retry: wait longer.
        let far = Instant::now() + Duration::from_secs(3600);
        assert!(w.next_retry().unwrap() < far);
        w.run_due_retries(far);
        assert_eq!(w.retries.iter().map(|r| r.attempt).collect::<Vec<_>>(), [1]);
        assert!(w.retries[0].due > Instant::now() + RETRY_FIRST, "the wait doubles");

        // The checkout is done: the next look settles it.
        std::fs::remove_file(&lock).unwrap();
        w.run_due_retries(far);
        assert!(exclusion::is_excluded(&nm));
        assert!(w.retries.is_empty());

        // Something that never resolves is given up on, and said so once.
        let other = home.join("code/other");
        std::fs::create_dir_all(other.join("node_modules")).unwrap();
        std::fs::write(other.join("package.json"), "{}").unwrap();
        std::fs::write(other.join(".git"), "gitdir: /nowhere\n").unwrap();
        w.handle(Msg::Dir(other.join("node_modules")));
        for _ in 0..RETRY_ATTEMPTS {
            assert_eq!(w.retries.len(), 1);
            w.run_due_retries(far);
        }
        assert!(w.retries.is_empty() && w.reported_kept.contains(&other.join("node_modules")));
    }

    #[test]
    fn a_changed_index_gets_the_exclusions_in_that_repository_reviewed() {
        let tmp = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(tmp.path()).unwrap();
        let (svc, plain) = (home.join("code/svc"), home.join("code/plain"));
        for dir in ["vendor/tool/node_modules/dep", "node_modules/dep"] {
            std::fs::create_dir_all(svc.join(dir)).unwrap();
        }
        std::fs::create_dir_all(&plain).unwrap();
        for file in ["go.mod", "package.json", "vendor/tool/main.go", "vendor/tool/package.json"] {
            std::fs::write(svc.join(file), "").unwrap();
        }
        crate::git::run(&svc, &["init", "-q"]);
        crate::git::run(&plain, &["init", "-q"]);
        let engine: &'static Engine = Box::leak(Box::new(Engine::new(Config::from_toml("", &home, home.join("c.toml"), true).unwrap())));
        let (tx, _rx) = mpsc::channel();
        let mut w = Watcher::new(engine, false, tx);
        let (vendor, nm) = (svc.join("vendor"), svc.join("node_modules"));
        // As an earlier run left them, when nothing in either was tracked.
        for (dir, label) in [(&vendor, "rule:go/vendor"), (&nm, "rule:javascript/node_modules")] {
            xattr::set(dir, exclusion::TM_XATTR, b"com.apple.backupd").unwrap();
            xattr::set(dir, exclusion::MANAGED_XATTR, label.as_bytes()).unwrap();
        }
        w.scan_tree(std::slice::from_ref(&home), false, false);
        assert!(w.covered.contains(&vendor) && w.covered.contains(&nm));

        // A repository with nothing excluded in it is not worth a timer.
        w.handle(Msg::Index(plain.join(".git")));
        w.handle(Msg::Index(home.join("code/gone/.git/worktrees/x")));
        assert!(w.reviews.is_empty() && w.next_review().is_none());

        // The project starts committing its vendor directory. Nothing happens
        // at once (more index writes may follow), and nothing while git is busy.
        crate::git::run(&svc, &["add", "vendor/tool/main.go", "vendor/tool/package.json"]);
        w.handle(Msg::Index(svc.join(".git")));
        let first_due = w.next_review().expect("a review is queued");
        w.handle(Msg::Index(svc.join(".git")));
        assert!(w.reviews.len() == 1 && w.next_review().unwrap() >= first_due);
        assert!(exclusion::is_excluded(&vendor));
        let far = Instant::now() + Duration::from_secs(3600);
        std::fs::write(svc.join(".git/index.lock"), "").unwrap();
        w.run_due_reviews(far);
        assert!(exclusion::is_excluded(&vendor) && w.reviews.is_empty());

        // Git finishes, which replaces the index again.
        std::fs::remove_file(svc.join(".git/index.lock")).unwrap();
        w.handle(Msg::Index(svc.join(".git")));
        w.run_due_reviews(far);
        assert!(!exclusion::is_excluded(&vendor) && exclusion::managed_by(&vendor).is_none(), "tracked now: back in the backup");
        assert!(exclusion::is_excluded(&nm), "still untracked: still excluded");
        assert!(exclusion::is_excluded(&vendor.join("tool/node_modules")), "what the vendor directory holds is looked into");
        assert!(!w.covered.contains(&vendor) && w.covered.contains(&vendor.join("tool/node_modules")));
        assert_eq!(w.tracked, HashSet::from([vendor.clone()]));

        // Events in an excluded directory are not what triggers a review.
        crate::git::run(&svc, &["add", "-f", "node_modules/dep", "package.json"]);
        std::fs::write(nm.join("dep/index.js"), "").unwrap();
        crate::git::run(&svc, &["add", "-f", "node_modules/dep/index.js"]);
        w.handle(Msg::Dir(nm.clone()));
        assert!(exclusion::is_excluded(&nm));
        w.handle(Msg::Index(svc.join(".git")));
        w.run_due_reviews(far);
        assert!(!exclusion::is_excluded(&nm));

        // And back: a `git add` that swept up too much is undone.
        crate::git::run(&svc, &["rm", "-r", "-q", "--cached", "node_modules", "vendor"]);
        assert!(w.tracked.contains(&nm) && w.tracked.contains(&vendor));
        w.handle(Msg::Index(svc.join(".git")));
        w.run_due_reviews(far);
        assert!(exclusion::is_excluded(&nm) && exclusion::is_excluded(&vendor), "nothing in them is tracked any more");
        assert!(w.tracked.is_empty() && w.covered.contains(&nm) && w.covered.contains(&vendor));
    }

    #[test]
    fn what_a_keep_pattern_covers_is_put_back_and_left_alone() {
        let tmp = tempfile::tempdir().unwrap();
        let home = std::fs::canonicalize(tmp.path()).unwrap();
        let project = |name: &str| {
            let dir = home.join("legacy").join(name);
            std::fs::create_dir_all(dir.join("node_modules")).unwrap();
            std::fs::write(dir.join("package.json"), "{}").unwrap();
            dir.join("node_modules")
        };
        // As a run left it before `keep` was written.
        let excluded_earlier = |dir: &Path| {
            xattr::set(dir, exclusion::TM_XATTR, b"com.apple.backupd").unwrap();
            xattr::set(dir, exclusion::MANAGED_XATTR, b"rule:javascript/node_modules").unwrap();
        };
        let cfg = Config::from_toml("repos_only = false\nkeep = [\"~/legacy\"]", &home, home.join("c.toml"), true).unwrap();
        let engine: &'static Engine = Box::leak(Box::new(Engine::new(cfg)));
        let (tx, _rx) = mpsc::channel();
        let mut w = Watcher::new(engine, false, tx);

        let app = project("app");
        excluded_earlier(&app);
        w.scan_tree(std::slice::from_ref(&home), true, true);
        assert!(!exclusion::is_excluded(&app) && !w.covered.contains(&app), "the scan the agent starts with lifts it");

        // One that turns up later, moved in from elsewhere with its attributes.
        let site = project("site");
        excluded_earlier(&site);
        w.handle(Msg::Dir(site.clone()));
        assert!(!exclusion::is_excluded(&site) && !w.covered.contains(&site));

        // And nothing new is excluded there.
        let fresh = project("fresh");
        w.handle(Msg::Dir(fresh.clone()));
        w.handle(Msg::Sentinel { parent: home.join("legacy/fresh"), name: "package.json".into() });
        assert!(!exclusion::is_excluded(&fresh));
    }

    #[test]
    fn a_config_is_new_only_if_it_says_something_else_and_can_be_used() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (file, root) = (base.join("config.toml"), base.join("root"));
        std::fs::create_dir(&root).unwrap();
        let original = format!("roots = [{root:?}]\n");
        let write = |text: &str| std::fs::write(&file, text).unwrap();
        write(&original);
        let cfg = Config::load(Some(&file)).unwrap();

        assert_eq!(config_changed(&cfg, Some(&file)), Ok(false));
        write(&original);
        assert_eq!(config_changed(&cfg, Some(&file)), Ok(false), "saved again, saying the same");
        write(&format!("{original}keep = [\"**/fixtures\"]\n"));
        assert_eq!(config_changed(&cfg, Some(&file)), Ok(true));

        // Nothing to go by: a slip of the keyboard, roots that are not there, no file at all.
        write("rootz = 1\n");
        assert!(config_changed(&cfg, Some(&file)).unwrap_err().contains("rootz"));
        write("roots = [\"/nonexistent-root\"]\n");
        assert_eq!(config_changed(&cfg, Some(&file)), Err("none of the configured roots exist".into()));
        std::fs::remove_file(&file).unwrap();
        assert!(config_changed(&cfg, Some(&file)).unwrap_err().contains("cannot read config"));
    }

    #[test]
    fn the_config_is_looked_for_where_it_is_and_where_a_link_leads() {
        let tmp = tempfile::tempdir().unwrap();
        let base = std::fs::canonicalize(tmp.path()).unwrap();
        let (home, dotfiles) = (base.join("home/.config/time-machine-excluder"), base.join("dotfiles"));
        std::fs::create_dir_all(&home).unwrap();
        std::fs::create_dir_all(&dotfiles).unwrap();
        let (plain, linked) = (home.join("plain.toml"), home.join("config.toml"));
        std::fs::write(&plain, "").unwrap();
        std::fs::write(dotfiles.join("tme.toml"), "").unwrap();
        std::os::unix::fs::symlink(dotfiles.join("tme.toml"), &linked).unwrap();
        let names = |names: &[&str]| names.iter().map(OsString::from).collect::<Vec<_>>();

        assert_eq!(config_whereabouts(&plain), (vec![home.clone()], names(&["plain.toml"])));
        // A link can be pointed elsewhere, and the file behind it can be edited.
        // Only that file is of interest there, not its neighbours.
        assert_eq!(config_whereabouts(&linked), (vec![home.clone(), dotfiles.join("tme.toml")], names(&["config.toml", "tme.toml"])));
        // No file yet: this is where it would appear.
        assert_eq!(config_whereabouts(&home.join("later.toml")), (vec![home], names(&["later.toml"])));
    }

    #[test]
    fn a_burst_of_dropped_event_reports_leads_to_one_rescan() {
        let (_tmp, home, engine) = home_with_a_gate();
        let (tx, _rx) = mpsc::channel();
        let mut w = Watcher::new(engine, false, tx);
        // Something FSEvents failed to report.
        assert!(!exclusion::is_excluded(&home.join("code/app/node_modules")));

        for path in [home.join("code/app"), home.join("code"), home.join("code/app/node_modules"), home.join("code"), home.join("Documents")] {
            w.handle(Msg::Rescan(path, kFSEventStreamEventFlagMustScanSubDirs | kFSEventStreamEventFlagKernelDropped));
        }
        assert_eq!(w.dropped.trees, [home.join("code")], "nested and repeated reports fold into one; a closed gate is left alone");
        assert_eq!((w.dropped.reports, w.dropped.cause()), (4, "the kernel's buffer overflowed"));
        assert!(w.dropped.due.is_some());
        assert!(!exclusion::is_excluded(&home.join("code/app/node_modules")), "nothing is scanned until the burst is over");

        w.rescan_dropped();
        assert!(exclusion::is_excluded(&home.join("code/app/node_modules")));
        assert!(w.dropped.trees.is_empty() && w.dropped.due.is_none());
    }

    #[test]
    fn the_rescan_waits_for_the_reports_to_stop_but_not_forever() {
        let start = Instant::now();
        let secs = Duration::from_secs;
        let mut d = Dropped::default();
        d.add("/h/a".into(), 0, start);
        assert_eq!(d.due, Some(start + RESCAN_QUIET));
        // Reports keep coming every second: the rescan keeps moving back ...
        for i in 1..RESCAN_MAX_WAIT.as_secs() {
            d.add("/h/a".into(), 0, start + secs(i));
            assert!(d.due.unwrap() > start + secs(i), "still in the future");
        }
        // ... up to a point.
        assert_eq!(d.due, Some(start + RESCAN_MAX_WAIT));
        assert_eq!((d.reports as u64, d.cause()), (RESCAN_MAX_WAIT.as_secs(), "FSEvents merged them"));
    }

    #[test]
    fn a_refused_gate_stays_closed_until_a_later_scan_can_read_it() {
        use std::os::unix::fs::PermissionsExt;
        let (_tmp, home, engine) = home_with_a_gate();
        let docs = home.join("Documents");
        let set_mode = |mode| std::fs::set_permissions(&docs, std::fs::Permissions::from_mode(mode)).unwrap();
        let (tx, rx) = mpsc::channel();
        let mut w = Watcher::new(engine, false, tx);

        set_mode(0o000);
        w.scan_tree(std::slice::from_ref(&home), true, true);
        let (gate, report) = next_gate(&rx);
        w.gate_scanned(gate, report);
        set_mode(0o755);
        let state = w.gates[&docs];
        assert!(!state.readable && !state.scanning);
        assert!(exclusion::is_excluded(&home.join("code/app/node_modules")));
        w.handle(Msg::Dir(home.join("Documents/site/node_modules")));
        assert!(!exclusion::is_excluded(&home.join("Documents/site/node_modules")), "a refused folder is not touched");

        // The daily rescan tries again.
        w.scan_tree(std::slice::from_ref(&home), true, true);
        let (gate, report) = next_gate(&rx);
        w.gate_scanned(gate, report);
        assert!(w.gates[&docs].readable);
        assert!(exclusion::is_excluded(&home.join("Documents/site/node_modules")));
    }
}
