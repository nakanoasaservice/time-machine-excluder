//! The safety gate: never exclude a directory that holds files git is tracking.
//!
//! A sentinel only says "this looks like a dependency folder". Plenty of repos
//! commit `vendor/`, `dist/` or `bin/` on purpose, and those must stay in the
//! backup. The index is asked before a directory is excluded for the first
//! time, and again for the exclusions time-machine-excluder has made whenever the index has
//! changed: a directory that comes to hold tracked files later goes back into
//! the backup.
//!
//! Asking means running git: a few milliseconds from a terminal, but some 30 ms
//! of CPU at the low priority launchd gives the agent. So an answer is
//! remembered for as long as the index it came from is still the same file
//! (see [`IndexStamp`]), and a rescan of repositories nobody has touched runs
//! no git at all.

use std::collections::HashMap;
use std::env;
use std::ffi::OsStr;
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::sync::Mutex;
use std::sync::atomic::{AtomicUsize, Ordering::Relaxed};

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Tracking {
    /// No `.git` above the directory: nothing to protect, the rule decides.
    NotARepo,
    /// Inside a work tree, and the index holds nothing under the directory.
    Untracked,
    /// The index holds at least one path under the directory.
    Tracked,
    /// Inside a work tree but git could not answer; treated as "keep".
    Unknown(String),
    /// Inside a work tree whose index git is rewriting right now (a checkout,
    /// clone, merge, ...). Until that finishes the index describes the tree as
    /// it was before: a directory the checkout has just written is not in it
    /// yet. Treated as "keep", and worth asking again a moment later.
    Busy,
}

/// What tells one version of an index from the next. Git never edits an index
/// in place: it writes a new file and renames it over the old one.
#[derive(Debug, Clone, PartialEq, Eq)]
struct IndexStamp {
    inode: u64,
    size: u64,
    modified: (i64, i64),
}

impl IndexStamp {
    /// `None` when there is no index, as in a repository nothing was ever added to.
    fn read(git_dir: &Path) -> Option<IndexStamp> {
        let meta = std::fs::metadata(git_dir.join("index")).ok()?;
        Some(IndexStamp { inode: meta.ino(), size: meta.size(), modified: (meta.mtime(), meta.mtime_nsec()) })
    }
}

/// What git has said about the directories of one work tree, and which index said it.
#[derive(Debug, Default)]
struct Answers {
    index: Option<IndexStamp>,
    /// Directory to "holds tracked files".
    tracked: HashMap<PathBuf, bool>,
}

#[derive(Debug)]
pub struct Git {
    bin: Option<PathBuf>,
    /// By work tree. Lives as long as the process; see [`Git::forget`].
    answers: Mutex<HashMap<PathBuf, Answers>>,
    /// Git processes started so far.
    queries: AtomicUsize,
}

/// Real git binaries shipped by Apple's developer tools. `/usr/bin/git` itself is
/// only a shim that pops up an install dialog when those tools are missing, so
/// it is never executed unless one of these exists.
const APPLE_GIT: &[&str] = &["/Library/Developer/CommandLineTools/usr/bin/git", "/Applications/Xcode.app/Contents/Developer/usr/bin/git"];

/// Directories asked about per git process, to stay far below the limit on
/// the length of a command line.
const PATHS_PER_CALL: usize = 200;

fn is_executable_file(p: &Path) -> bool {
    p.metadata().map(|m| m.is_file()).unwrap_or(false)
}

impl Git {
    /// Find a git binary. launchd starts agents with a minimal PATH, so common
    /// install locations are probed as well.
    pub fn locate(configured: Option<&Path>) -> Git {
        if let Some(p) = configured {
            return Git::using(is_executable_file(p).then(|| p.to_path_buf()));
        }
        let mut candidates: Vec<PathBuf> = env::var_os("PATH").map(|p| env::split_paths(&p).map(|d| d.join("git")).collect()).unwrap_or_default();
        candidates.extend(["/opt/homebrew/bin/git", "/usr/local/bin/git", "/run/current-system/sw/bin/git"].map(PathBuf::from));
        if let Some(user) = env::var_os("USER") {
            candidates.push(Path::new("/etc/profiles/per-user").join(user).join("bin/git"));
        }
        if let Some(home) = env::home_dir() {
            candidates.push(home.join(".nix-profile/bin/git"));
        }
        candidates.extend(APPLE_GIT.iter().map(PathBuf::from));

        let apple_tools_installed = APPLE_GIT.iter().any(|p| is_executable_file(Path::new(p)));
        let bin = candidates.into_iter().find(|c| {
            if c == Path::new("/usr/bin/git") && !apple_tools_installed {
                return false;
            }
            is_executable_file(c)
        });
        Git::using(bin)
    }

    fn using(bin: Option<PathBuf>) -> Git {
        Git { bin, answers: Mutex::default(), queries: AtomicUsize::new(0) }
    }

    pub fn path(&self) -> Option<&Path> {
        self.bin.as_deref()
    }

    /// Is `dir` inside a git work tree (a `.git` entry exists in some ancestor)?
    pub fn work_tree_of(dir: &Path) -> Option<&Path> {
        dir.ancestors().skip(1).find(|a| a.join(".git").symlink_metadata().is_ok())
    }

    /// Where the repository behind `work_tree` lives: `.git` itself, or the
    /// directory a worktree's or submodule's `.git` file points to.
    fn git_dir(work_tree: &Path) -> Option<PathBuf> {
        let dot_git = work_tree.join(".git");
        if dot_git.is_dir() {
            return Some(dot_git);
        }
        let text = std::fs::read_to_string(&dot_git).ok()?;
        let target = text.lines().next()?.strip_prefix("gitdir:")?.trim();
        Some(work_tree.join(target))
    }

    /// The work tree whose index lives in `git_dir`: the directory around a
    /// `.git` directory, or the linked worktree that an administrative
    /// directory (`.git/worktrees/<name>`) belongs to. Submodules, whose index
    /// sits under `.git/modules`, are not resolved.
    pub fn work_tree_behind(git_dir: &Path) -> Option<PathBuf> {
        if git_dir.file_name() == Some(OsStr::new(".git")) {
            return git_dir.parent().map(Path::to_path_buf);
        }
        // A linked worktree: `gitdir` names the `.git` file in its work tree.
        let text = std::fs::read_to_string(git_dir.join("gitdir")).ok()?;
        let dot_git = git_dir.join(text.lines().next()?.trim());
        let work_tree = dot_git.parent()?;
        Some(std::fs::canonicalize(work_tree).unwrap_or_else(|_| work_tree.to_path_buf()))
    }

    /// The index of `work_tree` as it is now, unless git is busy replacing it.
    fn settled_index(work_tree: &Path) -> Result<Option<IndexStamp>, Tracking> {
        let Some(git_dir) = Self::git_dir(work_tree) else { return Ok(None) };
        if git_dir.join("index.lock").exists() {
            return Err(Tracking::Busy);
        }
        Ok(IndexStamp::read(&git_dir))
    }

    /// An earlier answer about `dir`, if `index` is still the index it came from.
    fn recall(&self, work_tree: &Path, index: &Option<IndexStamp>, dir: &Path) -> Option<bool> {
        let answers = self.answers.lock().unwrap();
        answers.get(work_tree).filter(|known| &known.index == index)?.tracked.get(dir).copied()
    }

    fn remember(&self, work_tree: &Path, index: Option<IndexStamp>, tracked: impl IntoIterator<Item = (PathBuf, bool)>) {
        let mut answers = self.answers.lock().unwrap();
        let known = answers.entry(work_tree.to_path_buf()).or_default();
        if known.index != index {
            *known = Answers { index, tracked: HashMap::new() };
        }
        known.tracked.extend(tracked);
    }

    /// Drop every remembered answer. The agent does this before its daily
    /// scan, which is there to rebuild everything from the filesystem.
    pub fn forget(&self) {
        self.answers.lock().unwrap().clear();
    }

    /// `git ls-files` for `paths`, taken literally, relative to `dir`. It only
    /// reads the index: no refresh, no locks, no hooks.
    fn ls_files<P: AsRef<OsStr>>(&self, bin: &Path, dir: &Path, paths: &[P]) -> std::io::Result<Output> {
        self.queries.fetch_add(1, Relaxed);
        // Literal: a Next.js route directory is called `[slug]`, which git
        // would otherwise read as a character class.
        Command::new(bin)
            .arg("--literal-pathspecs")
            .arg("-C")
            .arg(dir)
            .args(["ls-files", "-z", "--"])
            .args(paths)
            .env("GIT_OPTIONAL_LOCKS", "0")
            .stdin(Stdio::null())
            .output()
    }

    pub fn tracking(&self, dir: &Path) -> Tracking {
        let Some(work_tree) = Self::work_tree_of(dir) else {
            return Tracking::NotARepo;
        };
        let index = match Self::settled_index(work_tree) {
            Ok(index) => index,
            Err(busy) => return busy,
        };
        let (Some(bin), Some(parent), Some(name)) = (&self.bin, dir.parent(), dir.file_name()) else {
            return Tracking::Unknown("git was not found".into());
        };
        if let Some(tracked) = self.recall(work_tree, &index, dir) {
            return if tracked { Tracking::Tracked } else { Tracking::Untracked };
        }
        let tracked = match self.ls_files(bin, parent, &[name]) {
            Err(e) => return Tracking::Unknown(format!("could not run git: {e}")),
            Ok(o) if !o.status.success() => {
                let err = String::from_utf8_lossy(&o.stderr);
                return Tracking::Unknown(err.lines().next().unwrap_or("git failed").trim().to_string());
            }
            Ok(o) => !o.stdout.is_empty(),
        };
        self.remember(work_tree, index, [(dir.to_path_buf(), tracked)]);
        if tracked { Tracking::Tracked } else { Tracking::Untracked }
    }

    /// Which of `dirs`, all inside `work_tree`, hold tracked files: what
    /// [`tracking`](Self::tracking) calls `Tracked`, answered for the whole
    /// batch by one git process, or by none if the answers are known already.
    /// `None` when git has no answer right now (the repository is busy, git is
    /// missing or fails).
    pub fn tracked_among(&self, work_tree: &Path, dirs: &[PathBuf]) -> Option<Vec<PathBuf>> {
        let bin = self.bin.as_ref()?;
        let index = Self::settled_index(work_tree).ok()?;
        let (mut tracked, mut unknown) = (Vec::new(), Vec::new());
        for dir in dirs.iter().filter(|dir| dir.starts_with(work_tree) && dir.as_path() != work_tree) {
            match self.recall(work_tree, &index, dir) {
                Some(true) => tracked.push(dir.clone()),
                Some(false) => {}
                None => unknown.push(dir.clone()),
            }
        }
        if !unknown.is_empty() {
            let found = self.ask(bin, work_tree, &unknown)?;
            self.remember(
                work_tree,
                index,
                unknown.into_iter().map(|dir| {
                    let is_tracked = found.contains(&dir);
                    (dir, is_tracked)
                }),
            );
            tracked.extend(found);
        }
        tracked.sort();
        Some(tracked)
    }

    /// Run git to find which of `dirs`, all inside `work_tree`, hold tracked files.
    fn ask(&self, bin: &Path, work_tree: &Path, dirs: &[PathBuf]) -> Option<Vec<PathBuf>> {
        let relative: Vec<&Path> = dirs.iter().filter_map(|dir| dir.strip_prefix(work_tree).ok()).collect();
        let mut tracked: Vec<PathBuf> = Vec::new();
        for batch in relative.chunks(PATHS_PER_CALL) {
            let out = self.ls_files(bin, work_tree, batch).ok().filter(|out| out.status.success())?;
            // The index is sorted, so the files of one directory arrive together.
            let mut current: Option<&Path> = None;
            for file in out.stdout.split(|byte| *byte == 0).filter(|file| !file.is_empty()) {
                let file = Path::new(OsStr::from_bytes(file));
                if current.is_some_and(|dir| file.starts_with(dir)) {
                    continue;
                }
                current = batch.iter().copied().find(|dir| file.starts_with(dir));
                if let Some(dir) = current {
                    tracked.push(work_tree.join(dir));
                }
            }
        }
        Some(tracked)
    }
}

/// Run git in `dir` the way the tests need it: any identity, no signing.
#[cfg(test)]
pub(crate) fn run(dir: &Path, args: &[&str]) {
    let bin = Git::locate(None).bin.expect("tests need git");
    let out = Command::new(bin)
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .unwrap();
    assert!(out.status.success(), "git {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    use super::run as git;

    #[test]
    fn tracked_untracked_and_no_repo() {
        let g = Git::locate(None);
        let t = tempfile::tempdir().unwrap();
        let root = t.path();

        let loose = root.join("loose/vendor");
        fs::create_dir_all(&loose).unwrap();
        assert_eq!(g.tracking(&loose), Tracking::NotARepo);

        let repo = root.join("repo");
        fs::create_dir_all(repo.join("vendor/lib")).unwrap();
        fs::create_dir_all(repo.join("node_modules/x")).unwrap();
        fs::write(repo.join("vendor/lib/a.go"), "package lib").unwrap();
        fs::write(repo.join("node_modules/x/index.js"), "").unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "vendor"]);

        assert_eq!(g.tracking(&repo.join("vendor")), Tracking::Tracked);
        assert_eq!(g.tracking(&repo.join("node_modules")), Tracking::Untracked);
        assert_eq!(Git::work_tree_of(&repo.join("node_modules")), Some(repo.as_path()));
    }

    #[test]
    fn a_repository_git_is_rewriting_is_busy() {
        let g = Git::locate(None);
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        fs::create_dir_all(repo.join("dist")).unwrap();
        fs::write(repo.join("dist/app.js"), "").unwrap();
        git(&repo, &["init", "-q"]);
        // What a checkout that brings in a committed dist/ looks like half way.
        fs::write(repo.join(".git/index.lock"), "").unwrap();
        assert_eq!(g.tracking(&repo.join("dist")), Tracking::Busy);
        fs::remove_file(repo.join(".git/index.lock")).unwrap();
        assert_eq!(g.tracking(&repo.join("dist")), Tracking::Untracked);

        // A linked worktree keeps its index where its `.git` file points.
        let (linked, its_git_dir) = (t.path().join("linked"), t.path().join("elsewhere"));
        fs::create_dir_all(linked.join("dist")).unwrap();
        fs::create_dir_all(&its_git_dir).unwrap();
        fs::write(linked.join(".git"), format!("gitdir: {}\n", its_git_dir.display())).unwrap();
        fs::write(its_git_dir.join("index.lock"), "").unwrap();
        assert_eq!(g.tracking(&linked.join("dist")), Tracking::Busy);
    }

    #[test]
    fn many_directories_are_asked_about_at_once() {
        let g = Git::locate(None);
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        // Names git would read as patterns if they were not taken literally.
        for dir in ["vendor/lib", "node_modules/x", "app/[slug]/dist", "app/a/dist", "pkg/*/build", "pkg/one/build"] {
            fs::create_dir_all(repo.join(dir)).unwrap();
            fs::write(repo.join(dir).join("file"), "").unwrap();
        }
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "vendor", "app/a/dist", "pkg/one/build"]);
        let dirs: Vec<PathBuf> = ["vendor", "node_modules", "app/[slug]/dist", "app/a/dist", "pkg/*/build", "pkg/one/build"].map(|d| repo.join(d)).into();

        assert_eq!(g.tracked_among(&repo, &dirs).unwrap(), ["app/a/dist", "pkg/one/build", "vendor"].map(|d| repo.join(d)));
        assert_eq!(g.tracking(&repo.join("pkg/*/build")), Tracking::Untracked);
        assert_eq!(g.tracked_among(&repo, &[]), Some(Vec::new()));
        // A directory outside the work tree is not this repository's to answer for.
        assert_eq!(g.tracked_among(&repo, &[t.path().join("elsewhere")]), Some(Vec::new()));

        // More directories than fit one call.
        let many: Vec<PathBuf> = (0..PATHS_PER_CALL + 50).map(|i| repo.join(format!("gen/{i}/out"))).collect();
        for dir in [&many[3], &many[PATHS_PER_CALL + 7]] {
            fs::create_dir_all(dir).unwrap();
            fs::write(dir.join("file"), "").unwrap();
        }
        git(&repo, &["add", "gen"]);
        assert_eq!(g.tracked_among(&repo, &many).unwrap(), [many[PATHS_PER_CALL + 7].clone(), many[3].clone()], "sorted by path");

        // No answer while git is rewriting the index, or without git.
        fs::write(repo.join(".git/index.lock"), "").unwrap();
        assert_eq!(g.tracked_among(&repo, &dirs), None);
        fs::remove_file(repo.join(".git/index.lock")).unwrap();
        assert_eq!(Git::locate(Some(Path::new("/nonexistent/git"))).tracked_among(&repo, &dirs), None);
    }

    #[test]
    fn git_is_not_asked_twice_about_the_same_index() {
        let g = Git::locate(None);
        let asked = || g.queries.load(Relaxed);
        let t = tempfile::tempdir().unwrap();
        let repo = t.path().join("repo");
        for dir in ["vendor", "node_modules", "dist"] {
            fs::create_dir_all(repo.join(dir)).unwrap();
            fs::write(repo.join(dir).join("file"), "").unwrap();
        }
        git(&repo, &["init", "-q"]);
        let (vendor, nm, dist) = (repo.join("vendor"), repo.join("node_modules"), repo.join("dist"));
        let both = [vendor.clone(), nm.clone()];

        // No index yet: that is an answer too, and it is remembered.
        assert_eq!((g.tracked_among(&repo, &both), asked()), (Some(vec![]), 1));
        assert_eq!((g.tracked_among(&repo, &both), g.tracking(&vendor), asked()), (Some(vec![]), Tracking::Untracked, 1));

        // A new index: everything is asked again, once.
        git(&repo, &["add", "vendor"]);
        assert_eq!((g.tracked_among(&repo, &both), asked()), (Some(vec![vendor.clone()]), 2));
        assert_eq!((g.tracking(&vendor), g.tracking(&nm), asked()), (Tracking::Tracked, Tracking::Untracked, 2));
        // Only what has not been asked about goes to git.
        assert_eq!((g.tracking(&dist), asked()), (Tracking::Untracked, 3));
        assert_eq!((g.tracked_among(&repo, &[vendor.clone(), nm.clone(), dist.clone()]), asked()), (Some(vec![vendor.clone()]), 3));

        // The same content written again is still a new index.
        git(&repo, &["rm", "-q", "--cached", "-r", "vendor"]);
        git(&repo, &["add", "vendor"]);
        assert_eq!((g.tracking(&vendor), asked()), (Tracking::Tracked, 4));

        // Nothing is remembered about a busy repository, and nothing is forgotten.
        fs::write(repo.join(".git/index.lock"), "").unwrap();
        assert_eq!((g.tracking(&vendor), g.tracked_among(&repo, &both), asked()), (Tracking::Busy, None, 4));
        fs::remove_file(repo.join(".git/index.lock")).unwrap();
        assert_eq!((g.tracking(&vendor), asked()), (Tracking::Tracked, 4));

        g.forget();
        assert_eq!((g.tracking(&vendor), asked()), (Tracking::Tracked, 5));
        // A failure is not an answer.
        let broken = t.path().join("broken");
        fs::create_dir_all(broken.join("vendor")).unwrap();
        fs::write(broken.join(".git"), "gitdir: /nowhere\n").unwrap();
        for expected in [6, 7] {
            assert!(matches!(g.tracking(&broken.join("vendor")), Tracking::Unknown(_)));
            assert_eq!(asked(), expected);
        }
    }

    #[test]
    fn an_index_leads_back_to_its_work_tree() {
        let t = tempfile::tempdir().unwrap();
        let root = fs::canonicalize(t.path()).unwrap();
        assert_eq!(Git::work_tree_behind(&root.join("repo/.git")), Some(root.join("repo")));

        // `git worktree add` keeps the linked tree's index in the main repository.
        let (repo, linked) = (root.join("repo"), root.join("linked"));
        fs::create_dir_all(&repo).unwrap();
        fs::write(repo.join("file"), "").unwrap();
        git(&repo, &["init", "-q"]);
        git(&repo, &["add", "file"]);
        git(&repo, &["commit", "-q", "-m", "one"]);
        git(&repo, &["worktree", "add", "-q", linked.to_str().unwrap()]);
        let admin = repo.join(".git/worktrees/linked");
        assert!(admin.join("index").is_file());
        assert_eq!(Git::work_tree_behind(&admin), Some(linked));

        assert_eq!(Git::work_tree_behind(&root.join("repo/.git/modules/sub")), None);
        assert_eq!(Git::work_tree_behind(&root.join("some/worktrees/dir")), None);
    }

    #[test]
    fn missing_git_is_unknown_inside_a_repo() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join(".git")).unwrap();
        let dir = t.path().join("vendor");
        fs::create_dir(&dir).unwrap();
        let none = Git::locate(Some(Path::new("/nonexistent/git")));
        assert!(matches!(none.tracking(&dir), Tracking::Unknown(_)));
    }
}
