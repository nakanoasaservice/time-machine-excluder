//! The one decision procedure. `scan`, `watch`, `why` and `exclude` all go
//! through [`Engine::verdict`], so they can never disagree about a directory.
//! (`scan` and `watch` take it in two steps, [`Engine::verdict_unreviewed`] and
//! [`Engine::overruled`], to ask git about many directories at once.)

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Serialize;

use crate::config::Config;
use crate::exclusion;
use crate::git::{Git, Tracking};
use crate::rules::{self, RuleMatch};

/// Why a directory is considered disposable.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Reason {
    /// A rule matched: right name, sentinel beside it.
    Rule(RuleMatch),
    /// The directory carries a valid CACHEDIR.TAG.
    CacheDirTag,
    /// Listed under `[caches]` in the config.
    CachePath,
    /// The user ran `time-machine-excluder exclude <path>`.
    Manual,
}

impl Reason {
    /// Stored on the directory as provenance.
    pub fn label(&self) -> String {
        match self {
            Reason::Rule(m) => format!("rule:{}", m.id),
            Reason::CacheDirTag => "marker:CACHEDIR.TAG".into(),
            Reason::CachePath => "cache-path".into(),
            Reason::Manual => "manual".into(),
        }
    }

    /// Does a stored [`label`](Self::label) stand for a conclusion time-machine-excluder
    /// drew itself (a rule, a cache tag) rather than something the user named
    /// (`time-machine-excluder exclude`, `[caches]`)? Labels this version does not know count
    /// as the user's.
    pub fn was_inferred(label: &str) -> bool {
        label.starts_with("rule:") || label.starts_with("marker:")
    }

    /// Does an exclusion recorded under `label` give way to a keep pattern
    /// written afterwards? Everything a keep pattern would have prevented does
    /// (see [`Engine::policy`]): all but `time-machine-excluder exclude`, which names one
    /// directory and outranks a pattern. Unknown labels count as that, too.
    pub fn yields_to_keep(label: &str) -> bool {
        Self::was_inferred(label) || label == Reason::CachePath.label()
    }

    pub fn describe(&self) -> String {
        match self {
            Reason::Rule(m) => format!("{} ({} beside it)", m.id, m.sentinel),
            Reason::CacheDirTag => "has a CACHEDIR.TAG".into(),
            Reason::CachePath => "listed under [caches]".into(),
            Reason::Manual => "excluded by hand".into(),
        }
    }
}

/// Why a matching directory is nevertheless left in the backup.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum KeepWhy {
    Marker,
    Pattern,
    OutsideRepo,
    Tracked,
    GitUnknown(String),
    GitBusy,
}

impl KeepWhy {
    pub fn describe(&self) -> String {
        match self {
            KeepWhy::Marker => "marked to keep by `time-machine-excluder undo` (`time-machine-excluder exclude` drops the mark)".into(),
            KeepWhy::Pattern => "matches a keep pattern in the config".into(),
            KeepWhy::OutsideRepo => "not inside a git repository (`repos_only = false` in the config lifts this)".into(),
            KeepWhy::Tracked => "contains files tracked by git".into(),
            KeepWhy::GitUnknown(e) => format!("inside a git repository, but git could not be asked: {e}"),
            KeepWhy::GitBusy => "inside a git repository that is in the middle of an operation (its index is locked)".into(),
        }
    }

    /// Kept only because git had no answer yet; asking again may settle it.
    pub fn is_undecided(&self) -> bool {
        matches!(self, KeepWhy::GitUnknown(_) | KeepWhy::GitBusy)
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Verdict {
    /// Not a dependency or cache directory as far as time-machine-excluder can tell.
    NoMatch,
    /// Lies inside a directory that is already excluded.
    Covered(PathBuf),
    AlreadyExcluded {
        managed: Option<String>,
        reason: Option<Reason>,
    },
    Kept {
        reason: Reason,
        why: KeepWhy,
    },
    Exclude {
        reason: Reason,
    },
    /// time-machine-excluder excluded it, and would not today: it has come to hold files git
    /// tracks ([`KeepWhy::Tracked`]), or the config has come to name it under
    /// `keep` ([`KeepWhy::Pattern`]). The exclusion is lifted. `was` is the
    /// provenance recorded then.
    Lift {
        was: String,
        why: KeepWhy,
    },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Action {
    Excluded,
    WouldExclude,
    AlreadyExcluded,
    Covered,
    Kept,
    /// A rule matched, but the directory is not part of any git repository.
    OutsideRepo,
    NoMatch,
    Failed,
    Included,
    WouldInclude,
    /// `undo` was given a directory that is not excluded.
    NotExcluded,
}

impl Action {
    pub fn label(self) -> &'static str {
        match self {
            Action::Excluded => "excluded",
            Action::WouldExclude => "would exclude",
            Action::AlreadyExcluded => "already excluded",
            Action::Covered => "covered",
            Action::Kept => "kept",
            Action::OutsideRepo => "outside repo",
            Action::NoMatch => "no match",
            Action::Failed => "failed",
            Action::Included => "included",
            Action::WouldInclude => "would include",
            Action::NotExcluded => "not excluded",
        }
    }
}

/// One line of output: what happened to one directory.
#[derive(Debug, Clone, Serialize)]
pub struct Record {
    pub path: PathBuf,
    pub action: Action,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

pub struct Engine {
    pub cfg: Config,
    pub git: Git,
    /// Threads a directory walk may use. More is not better: measured on a
    /// 10-core Mac, a pass over 16,000 directories takes 0.15 s and 0.6 s of
    /// CPU with 4 threads, but 0.21 s and 1.8 s of CPU with 10, which mostly
    /// wait on each other inside the kernel.
    pub walk_threads: usize,
}

/// See [`Engine::walk_threads`].
const WALK_THREADS: usize = 4;

impl Engine {
    pub fn new(cfg: Config) -> Engine {
        let git = Git::locate(cfg.git.as_deref());
        let walk_threads = std::thread::available_parallelism().map_or(1, |n| n.get()).min(WALK_THREADS);
        Engine { cfg, git, walk_threads }
    }

    /// Does `dir` look disposable? Pure pattern matching, no policy.
    pub fn classify(&self, dir: &Path) -> Option<Reason> {
        let is_dir = || dir.symlink_metadata().map(|m| m.is_dir()).unwrap_or(false);
        if self.cfg.is_cache_path(dir) {
            return is_dir().then_some(Reason::CachePath);
        }
        if let Some(m) = self.cfg.rules.match_dir(dir) {
            return is_dir().then_some(Reason::Rule(m));
        }
        // A valid tag inside implies the directory exists.
        rules::has_cachedir_tag(dir).then_some(Reason::CacheDirTag)
    }

    /// The full decision for `dir`.
    ///
    /// `deep` also looks at ancestors (already-excluded parents, keep patterns on
    /// parents). A top-down walk prunes at those parents and can pass `false`.
    pub fn verdict(&self, dir: &Path, deep: bool) -> Verdict {
        match self.verdict_unreviewed(dir, deep) {
            Verdict::AlreadyExcluded { managed: Some(was), .. } if self.reviewable(dir, &was) && self.git.tracking(dir) == Tracking::Tracked => {
                Verdict::Lift { was, why: KeepWhy::Tracked }
            }
            verdict => verdict,
        }
    }

    /// Does a keep pattern match `dir` (with `deep`: or one of its ancestors)?
    fn keeps(&self, dir: &Path, deep: bool) -> bool {
        if deep { self.cfg.keeps_deep(dir) } else { self.cfg.keeps(dir) }
    }

    /// Is the exclusion on `dir`, recorded by time-machine-excluder as `managed`, one that git
    /// can overrule? Only what time-machine-excluder inferred is: a directory the user named,
    /// on the command line or under `[caches]`, stays excluded whatever it holds.
    pub fn reviewable(&self, dir: &Path, managed: &str) -> bool {
        self.cfg.keep_tracked && Reason::was_inferred(managed) && !self.cfg.is_cache_path(dir)
    }

    /// Ask git whether each of `dirs` holds tracked files, once per repository
    /// instead of once per directory. Directories git has no answer for (they
    /// are in no repository, or see [`Git::tracked_among`]) are left out.
    fn ask_git(&self, dirs: &[PathBuf]) -> Vec<(PathBuf, bool)> {
        let mut by_repo: BTreeMap<&Path, Vec<PathBuf>> = BTreeMap::new();
        for dir in dirs {
            if let Some(work_tree) = Git::work_tree_of(dir) {
                by_repo.entry(work_tree).or_default().push(dir.clone());
            }
        }
        let mut answers = Vec::new();
        for (work_tree, dirs) in by_repo {
            if let Some(tracked) = self.git.tracked_among(work_tree, &dirs) {
                answers.extend(dirs.into_iter().map(|dir| {
                    let is_tracked = tracked.contains(&dir);
                    (dir, is_tracked)
                }));
            }
        }
        answers
    }

    /// Of `dirs`, excluded directories that are [`reviewable`](Self::reviewable),
    /// the ones that hold tracked files today: the question
    /// [`verdict`](Self::verdict) asks about one directory, for many at once.
    pub fn overruled(&self, dirs: &[PathBuf]) -> Vec<PathBuf> {
        self.ask_git(dirs).into_iter().filter_map(|(dir, tracked)| tracked.then_some(dir)).collect()
    }

    /// The other way round. Of `dirs`, directories that were kept because git
    /// tracked files in them, the ones it tracks nothing in any more.
    pub fn released(&self, dirs: &[PathBuf]) -> Vec<PathBuf> {
        self.ask_git(dirs).into_iter().filter_map(|(dir, tracked)| (!tracked).then_some(dir)).collect()
    }

    /// Lift the exclusion on `dir`, one of the [`overruled`](Self::overruled).
    pub fn lift(&self, dir: &Path, dry_run: bool) -> Record {
        let was = exclusion::managed_by(dir).unwrap_or_default();
        self.apply(dir, Verdict::Lift { was, why: KeepWhy::Tracked }, dry_run)
    }

    /// [`verdict`](Self::verdict), minus the question whether git has overruled
    /// an existing exclusion. A scan meets every excluded directory there is
    /// and asks about them together afterwards (see [`overruled`](Self::overruled)).
    /// Whether the config has overruled one is settled here: it costs nothing to ask.
    pub fn verdict_unreviewed(&self, dir: &Path, deep: bool) -> Verdict {
        if deep && let Some(ancestor) = exclusion::excluded_ancestor(dir) {
            return Verdict::Covered(ancestor.to_path_buf());
        }
        if exclusion::is_excluded(dir) {
            return match exclusion::managed_by(dir) {
                // The pattern is newer than the exclusion, or there would be none.
                Some(was) if Reason::yields_to_keep(&was) && self.keeps(dir, deep) => Verdict::Lift { was, why: KeepWhy::Pattern },
                managed => Verdict::AlreadyExcluded { managed, reason: self.classify(dir) },
            };
        }
        match self.classify(dir) {
            None => Verdict::NoMatch,
            Some(reason) => self.policy(dir, reason, deep),
        }
    }

    /// Apply the keep rules and the git gate to a directory that matched.
    pub fn policy(&self, dir: &Path, reason: Reason, deep: bool) -> Verdict {
        let explicit = matches!(reason, Reason::Manual);
        if !explicit {
            if exclusion::has_keep_marker(dir) {
                return Verdict::Kept { reason, why: KeepWhy::Marker };
            }
            if self.keeps(dir, deep) {
                return Verdict::Kept { reason, why: KeepWhy::Pattern };
            }
        }
        // Paths the user named explicitly (config or command line) skip the git checks.
        // A CACHEDIR.TAG is the owning tool's own statement, so it counts anywhere;
        // a rule is only a guess from names and is trusted inside repositories.
        let guessed = matches!(reason, Reason::Rule(_));
        if guessed || matches!(reason, Reason::CacheDirTag) {
            let in_repo = Git::work_tree_of(dir).is_some();
            if guessed && self.cfg.repos_only && !in_repo {
                return Verdict::Kept { reason, why: KeepWhy::OutsideRepo };
            }
            if in_repo && self.cfg.keep_tracked {
                match self.git.tracking(dir) {
                    Tracking::Tracked => return Verdict::Kept { reason, why: KeepWhy::Tracked },
                    Tracking::Unknown(e) => return Verdict::Kept { reason, why: KeepWhy::GitUnknown(e) },
                    Tracking::Busy => return Verdict::Kept { reason, why: KeepWhy::GitBusy },
                    Tracking::NotARepo | Tracking::Untracked => {}
                }
            }
        }
        Verdict::Exclude { reason }
    }

    /// Carry out a verdict (unless `dry_run`) and describe the result.
    pub fn apply(&self, dir: &Path, verdict: Verdict, dry_run: bool) -> Record {
        let rec = |action, reason: Option<String>, detail: Option<String>| Record { path: dir.to_path_buf(), action, reason, detail };
        match verdict {
            Verdict::NoMatch => rec(Action::NoMatch, None, None),
            Verdict::Covered(by) => rec(Action::Covered, None, Some(format!("inside {}, which is already excluded", self.cfg.display(&by)))),
            Verdict::AlreadyExcluded { managed, reason } => {
                let detail = match &managed {
                    Some(_) => "set by time-machine-excluder",
                    None => "set by something else",
                };
                rec(Action::AlreadyExcluded, managed.or(reason.map(|r| r.label())), Some(detail.into()))
            }
            Verdict::Kept { reason, why } => {
                let action = if why == KeepWhy::OutsideRepo { Action::OutsideRepo } else { Action::Kept };
                rec(action, Some(reason.label()), Some(why.describe()))
            }
            Verdict::Exclude { reason } => {
                if dry_run {
                    return rec(Action::WouldExclude, Some(reason.label()), Some(reason.describe()));
                }
                match exclusion::exclude(dir, &reason.label()) {
                    Ok(()) => rec(Action::Excluded, Some(reason.label()), Some(reason.describe())),
                    Err(e) => rec(Action::Failed, Some(reason.label()), Some(e.to_string())),
                }
            }
            Verdict::Lift { was, why } => {
                let detail = format!("{} now", why.describe());
                if dry_run {
                    return rec(Action::WouldInclude, Some(was), Some(detail));
                }
                match exclusion::include(dir) {
                    Ok(()) => rec(Action::Included, Some(was), Some(detail)),
                    Err(e) => rec(Action::Failed, Some(was), Some(e.to_string())),
                }
            }
        }
    }

    /// `verdict` + `apply` in one step, with ancestor checks.
    pub fn handle(&self, dir: &Path, dry_run: bool) -> Record {
        self.apply(dir, self.verdict(dir, true), dry_run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn engine(home: &Path, config: &str) -> Engine {
        Engine::new(Config::from_toml(config, home, home.join("config.toml"), true).unwrap())
    }

    fn project(root: &Path, name: &str) -> PathBuf {
        let p = root.join(name);
        fs::create_dir_all(p.join("node_modules/pkg")).unwrap();
        fs::write(p.join("package.json"), "{}").unwrap();
        p
    }

    #[test]
    fn rule_match_is_excluded_then_reported_as_already_excluded() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        let e = engine(&home, "repos_only = false");
        let nm = project(&home, "app").join("node_modules");

        assert!(matches!(e.verdict(&nm, true), Verdict::Exclude { reason: Reason::Rule(_) }));
        assert_eq!(e.handle(&nm, true).action, Action::WouldExclude);
        assert!(!exclusion::is_excluded(&nm), "dry run must not write");

        assert_eq!(e.handle(&nm, false).action, Action::Excluded);
        assert_eq!(exclusion::managed_by(&nm).as_deref(), Some("rule:javascript/node_modules"));
        assert_eq!(e.handle(&nm, false).action, Action::AlreadyExcluded);
        assert_eq!(e.handle(&nm.join("pkg"), false).action, Action::Covered);
    }

    #[test]
    fn name_alone_is_not_enough() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        let e = engine(&home, "repos_only = false");
        let lonely = home.join("notes/node_modules");
        fs::create_dir_all(&lonely).unwrap();
        assert_eq!(e.verdict(&lonely, true), Verdict::NoMatch);
        assert_eq!(e.verdict(&home.join("missing"), true), Verdict::NoMatch);
    }

    #[test]
    fn cachedir_tag_and_cache_paths() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        fs::create_dir_all(home.join("proj/.mypy_cache")).unwrap();
        fs::create_dir_all(home.join("big-cache")).unwrap();
        fs::write(home.join("proj/.mypy_cache/CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55").unwrap();
        let e = engine(&home, "[caches]\npaths = [\"~/big-cache\"]");
        assert_eq!(e.verdict(&home.join("proj/.mypy_cache"), true), Verdict::Exclude { reason: Reason::CacheDirTag });
        assert_eq!(e.verdict(&home.join("big-cache"), true), Verdict::Exclude { reason: Reason::CachePath });
    }

    #[test]
    fn keep_pattern_and_keep_marker_win_over_rules() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        let e = engine(&home, "repos_only = false\nkeep = [\"~/legacy\"]");
        let legacy = project(&home.join("legacy"), "app").join("node_modules");
        assert!(matches!(e.verdict(&legacy, true), Verdict::Kept { why: KeepWhy::Pattern, .. }));

        let nm = project(&home, "app").join("node_modules");
        exclusion::set_keep_marker(&nm, true).unwrap();
        assert!(matches!(e.verdict(&nm, true), Verdict::Kept { why: KeepWhy::Marker, .. }));
        // An explicit request overrides both.
        assert_eq!(e.policy(&nm, Reason::Manual, true), Verdict::Exclude { reason: Reason::Manual });
    }

    #[test]
    fn rules_only_apply_inside_repositories_by_default() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        let e = engine(&home, "");
        // An editor extension shipping its own node_modules: not a project.
        let bundled = project(&home.join(".editor/extensions"), "some-ext").join("node_modules");
        assert!(matches!(e.verdict(&bundled, true), Verdict::Kept { why: KeepWhy::OutsideRepo, .. }));
        assert_eq!(e.handle(&bundled, false).action, Action::OutsideRepo);
        assert!(!exclusion::is_excluded(&bundled));

        // A CACHEDIR.TAG is explicit, so it counts outside repositories too.
        fs::create_dir_all(home.join("x/.ruff_cache")).unwrap();
        fs::write(home.join("x/.ruff_cache/CACHEDIR.TAG"), "Signature: 8a477f597d28d172789f06886806bc55").unwrap();
        assert_eq!(e.verdict(&home.join("x/.ruff_cache"), true), Verdict::Exclude { reason: Reason::CacheDirTag });
    }

    /// Mark `dir` the way an earlier run of time-machine-excluder would have, without going
    /// through the API (see the `exclusion` module on why tests avoid that).
    fn excluded_earlier(dir: &Path, label: &str) {
        xattr::set(dir, exclusion::TM_XATTR, b"com.apple.backupd").unwrap();
        xattr::set(dir, exclusion::MANAGED_XATTR, label.as_bytes()).unwrap();
    }

    #[test]
    fn an_exclusion_is_lifted_once_git_tracks_what_is_inside() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        let repo = home.join("svc");
        for dir in ["vendor", "dist", "build", "tmp"] {
            fs::create_dir_all(repo.join(dir)).unwrap();
            fs::write(repo.join(dir).join("file"), "").unwrap();
        }
        fs::write(repo.join("go.mod"), "module svc").unwrap();
        crate::git::run(&repo, &["init", "-q"]);
        let e = engine(&home, "[caches]\npaths = [\"~/svc/tmp\"]");
        let (vendor, dist, build, tmp) = (repo.join("vendor"), repo.join("dist"), repo.join("build"), repo.join("tmp"));
        let label = Reason::Rule(e.cfg.rules.match_dir(&vendor).unwrap()).label();
        excluded_earlier(&vendor, &label);
        excluded_earlier(&dist, "manual");
        excluded_earlier(&tmp, "cache-path");
        xattr::set(&build, exclusion::TM_XATTR, b"com.apple.backupd").unwrap(); // someone else's

        // Nothing is tracked: everything stays as it is.
        assert!(matches!(e.verdict(&vendor, true), Verdict::AlreadyExcluded { .. }));
        assert_eq!(e.overruled(std::slice::from_ref(&vendor)), Vec::<PathBuf>::new());
        assert_eq!(e.released(std::slice::from_ref(&vendor)), std::slice::from_ref(&vendor));

        crate::git::run(&repo, &["add", "vendor", "dist", "build", "tmp"]);
        assert_eq!(e.verdict(&vendor, true), Verdict::Lift { was: label.clone(), why: KeepWhy::Tracked });
        assert_eq!(e.verdict_unreviewed(&vendor, true), Verdict::AlreadyExcluded { managed: Some(label.clone()), reason: e.classify(&vendor) });
        assert_eq!(e.overruled(std::slice::from_ref(&vendor)), std::slice::from_ref(&vendor));
        assert_eq!(e.released(&[vendor.clone(), home.join("not-a-repo/vendor")]), Vec::<PathBuf>::new());
        // What the user excluded by name, and what time-machine-excluder did not exclude, is not time-machine-excluder's to undo.
        for (dir, why) in [(&dist, "`time-machine-excluder exclude`"), (&tmp, "[caches]"), (&build, "set by something else")] {
            assert!(matches!(e.verdict(dir, true), Verdict::AlreadyExcluded { .. }), "{why}");
        }
        // With the gate off, tracked files are no reason to keep anything.
        assert!(matches!(engine(&home, "keep_tracked = false").verdict(&vendor, true), Verdict::AlreadyExcluded { .. }));

        assert_eq!(e.handle(&vendor, true).action, Action::WouldInclude);
        assert!(exclusion::is_excluded(&vendor), "dry run must not write");
        let rec = e.handle(&vendor, false);
        assert_eq!((rec.action, rec.reason), (Action::Included, Some(label)));
        assert!(!exclusion::is_excluded(&vendor) && exclusion::managed_by(&vendor).is_none());
        assert!(matches!(e.verdict(&vendor, true), Verdict::Kept { why: KeepWhy::Tracked, .. }));
    }

    #[test]
    fn an_exclusion_is_lifted_once_a_keep_pattern_covers_it() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        let nm = project(&home.join("legacy"), "app").join("node_modules");
        let fixture = project(&home.join("web"), "fixtures").join("node_modules");
        let elsewhere = project(&home, "web").join("node_modules");
        let (cache, tagged, by_hand, theirs) = (home.join("legacy/cache"), home.join("legacy/tagged"), home.join("legacy/by-hand"), home.join("legacy/theirs"));
        for dir in [&cache, &tagged, &by_hand, &theirs] {
            fs::create_dir_all(dir).unwrap();
        }
        // As runs left them before `keep` was written.
        let rule = "rule:javascript/node_modules";
        for (dir, label) in [(&nm, rule), (&fixture, rule), (&elsewhere, rule), (&cache, "cache-path"), (&tagged, "marker:CACHEDIR.TAG"), (&by_hand, "manual")]
        {
            excluded_earlier(dir, label);
        }
        xattr::set(&theirs, exclusion::TM_XATTR, b"com.apple.backupd").unwrap();
        let e = engine(&home, "repos_only = false\nkeep = [\"~/legacy\", \"**/fixtures/node_modules\"]\n[caches]\npaths = [\"~/legacy/cache\"]");

        let lift = |was: &str| Verdict::Lift { was: was.into(), why: KeepWhy::Pattern };
        for (dir, was) in [(&nm, rule), (&fixture, rule), (&cache, "cache-path"), (&tagged, "marker:CACHEDIR.TAG")] {
            assert_eq!(e.verdict(dir, true), lift(was), "{}", dir.display());
        }
        // A pattern that matches the directory itself needs no look at its ancestors; one that matches an ancestor does.
        assert_eq!(e.verdict_unreviewed(&fixture, false), lift(rule));
        assert!(matches!(e.verdict_unreviewed(&nm, false), Verdict::AlreadyExcluded { .. }));
        // Outside the patterns, excluded by name, or not time-machine-excluder's to undo.
        for (dir, why) in [(&elsewhere, "no pattern"), (&by_hand, "`time-machine-excluder exclude`"), (&theirs, "set by something else")] {
            assert!(matches!(e.verdict(dir, true), Verdict::AlreadyExcluded { .. }), "{why}");
        }

        assert_eq!(e.handle(&nm, true).action, Action::WouldInclude);
        assert!(exclusion::is_excluded(&nm), "dry run must not write");
        let rec = e.handle(&nm, false);
        assert_eq!(
            (rec.action, rec.reason.as_deref(), rec.detail.as_deref()),
            (Action::Included, Some(rule), Some("matches a keep pattern in the config now"))
        );
        assert!(!exclusion::is_excluded(&nm) && exclusion::managed_by(&nm).is_none());
        assert!(matches!(e.verdict(&nm, true), Verdict::Kept { why: KeepWhy::Pattern, .. }));
    }

    #[test]
    fn git_gate_protects_tracked_directories() {
        let t = tempfile::tempdir().unwrap();
        let home = fs::canonicalize(t.path()).unwrap();
        let repo = home.join("svc");
        fs::create_dir_all(repo.join("vendor/dep")).unwrap();
        fs::create_dir_all(repo.join(".git")).unwrap();
        fs::write(repo.join("go.mod"), "module svc").unwrap();

        // A broken repository: git cannot answer, so the directory is kept.
        let e = engine(&home, "");
        assert!(matches!(e.verdict(&repo.join("vendor"), true), Verdict::Kept { why: KeepWhy::GitUnknown(_), .. }));
        // With the gate off the rule alone decides.
        let off = engine(&home, "keep_tracked = false");
        assert!(matches!(off.verdict(&repo.join("vendor"), true), Verdict::Exclude { .. }));
    }
}
