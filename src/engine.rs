//! The one decision procedure. `scan`, `watch`, `why` and `exclude` all go
//! through [`Engine::verdict`], so they can never disagree about a directory.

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
    /// The user ran `daneel exclude <path>`.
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
            KeepWhy::Marker => "marked to keep by `daneel undo` (`daneel exclude` drops the mark)".into(),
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
    /// Not a dependency or cache directory as far as daneel can tell.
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
        if deep && let Some(ancestor) = exclusion::excluded_ancestor(dir) {
            return Verdict::Covered(ancestor.to_path_buf());
        }
        if exclusion::is_excluded(dir) {
            return Verdict::AlreadyExcluded { managed: exclusion::managed_by(dir), reason: self.classify(dir) };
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
            if if deep { self.cfg.keeps_deep(dir) } else { self.cfg.keeps(dir) } {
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
                    Some(_) => "set by daneel",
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
