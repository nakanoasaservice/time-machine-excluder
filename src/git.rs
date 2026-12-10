//! The safety gate: never exclude a directory that holds files git is tracking.
//!
//! A sentinel only says "this looks like a dependency folder". Plenty of repos
//! commit `vendor/`, `dist/` or `bin/` on purpose, and those must stay in the
//! backup. Asking the index is cheap (a few milliseconds) and only happens for
//! directories that are about to be excluded for the first time.

use std::env;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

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

#[derive(Debug)]
pub struct Git {
    bin: Option<PathBuf>,
}

/// Real git binaries shipped by Apple's developer tools. `/usr/bin/git` itself is
/// only a shim that pops up an install dialog when those tools are missing, so
/// it is never executed unless one of these exists.
const APPLE_GIT: &[&str] = &["/Library/Developer/CommandLineTools/usr/bin/git", "/Applications/Xcode.app/Contents/Developer/usr/bin/git"];

fn is_executable_file(p: &Path) -> bool {
    p.metadata().map(|m| m.is_file()).unwrap_or(false)
}

impl Git {
    /// Find a git binary. launchd starts agents with a minimal PATH, so common
    /// install locations are probed as well.
    pub fn locate(configured: Option<&Path>) -> Git {
        if let Some(p) = configured {
            return Git { bin: is_executable_file(p).then(|| p.to_path_buf()) };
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
        Git { bin }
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

    pub fn tracking(&self, dir: &Path) -> Tracking {
        let Some(work_tree) = Self::work_tree_of(dir) else {
            return Tracking::NotARepo;
        };
        if Self::git_dir(work_tree).is_some_and(|git_dir| git_dir.join("index.lock").exists()) {
            return Tracking::Busy;
        }
        let (Some(bin), Some(parent), Some(name)) = (&self.bin, dir.parent(), dir.file_name()) else {
            return Tracking::Unknown("git was not found".into());
        };
        // `ls-files` only reads the index: no refresh, no locks, no hooks.
        let out = Command::new(bin).arg("-C").arg(parent).args(["ls-files", "-z", "--"]).arg(name).env("GIT_OPTIONAL_LOCKS", "0").stdin(Stdio::null()).output();
        match out {
            Err(e) => Tracking::Unknown(format!("could not run git: {e}")),
            Ok(o) if !o.status.success() => {
                let err = String::from_utf8_lossy(&o.stderr);
                Tracking::Unknown(err.lines().next().unwrap_or("git failed").trim().to_string())
            }
            Ok(o) if o.stdout.is_empty() => Tracking::Untracked,
            Ok(_) => Tracking::Tracked,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;

    fn git(dir: &Path, args: &[&str]) {
        let bin = Git::locate(None).bin.expect("tests need git");
        let ok = Command::new(bin)
            .arg("-C")
            .arg(dir)
            .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
            .args(args)
            .output()
            .unwrap()
            .status
            .success();
        assert!(ok, "git {args:?} failed");
    }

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
    fn missing_git_is_unknown_inside_a_repo() {
        let t = tempfile::tempdir().unwrap();
        fs::create_dir_all(t.path().join(".git")).unwrap();
        let dir = t.path().join("vendor");
        fs::create_dir(&dir).unwrap();
        let none = Git::locate(Some(Path::new("/nonexistent/git")));
        assert!(matches!(none.tracking(&dir), Tracking::Unknown(_)));
    }
}
