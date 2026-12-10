//! End-to-end tests: run the real binary against throwaway directory trees and
//! check the extended attributes Time Machine reads.

use std::fs;
use std::io::{BufRead, BufReader};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant};

use serde_json::Value;

const TM_XATTR: &str = "com.apple.metadata:com_apple_backup_excludeItem";
const TAG: &str = "Signature: 8a477f597d28d172789f06886806bc55\n";
/// Most fixtures are plain directories, so let rules apply outside repositories.
const PLAIN_DIRS: &str = "repos_only = false\n";

struct Sandbox {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    config: PathBuf,
}

impl Sandbox {
    /// `extra_config` is appended to a config whose only root is the sandbox.
    /// Top-level keys must come before any `[table]` in it.
    fn new(extra_config: &str) -> Sandbox {
        let tmp = tempfile::tempdir().unwrap();
        let base = fs::canonicalize(tmp.path()).unwrap();
        let root = base.join("root");
        fs::create_dir(&root).unwrap();
        let config = base.join("config.toml");
        fs::write(&config, format!("roots = [{:?}]\n{extra_config}", root.to_str().unwrap())).unwrap();
        Sandbox { _tmp: tmp, root, config }
    }

    fn command(&self, args: &[&str]) -> Command {
        let mut cmd = Command::new(env!("CARGO_BIN_EXE_time-machine-excluder"));
        cmd.arg("--config").arg(&self.config).args(args);
        cmd
    }

    fn run(&self, args: &[&str]) -> Output {
        self.command(args).output().unwrap()
    }

    fn stdout(&self, args: &[&str]) -> String {
        let out = self.run(args);
        assert!(out.status.success(), "time-machine-excluder {args:?} failed: {}", String::from_utf8_lossy(&out.stderr));
        String::from_utf8(out.stdout).unwrap()
    }

    fn json(&self, args: &[&str]) -> Value {
        serde_json::from_str(&self.stdout(args)).unwrap()
    }

    fn dir(&self, rel: &str) -> PathBuf {
        let path = self.root.join(rel);
        fs::create_dir_all(&path).unwrap();
        path
    }

    fn file(&self, rel: &str, content: &str) {
        let path = self.root.join(rel);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, content).unwrap();
    }

    fn excluded(&self, rel: &str) -> bool {
        is_excluded(&self.root.join(rel))
    }
}

fn is_excluded(path: &Path) -> bool {
    matches!(xattr::get(path, TM_XATTR), Ok(Some(_)))
}

fn git(dir: &Path, args: &[&str]) {
    let out = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid", "-c", "commit.gpgsign=false"])
        .args(args)
        .output()
        .expect("tests need git on PATH");
    assert!(out.status.success(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
}

fn actions(report: &Value, action: &str) -> Vec<String> {
    report["records"].as_array().unwrap().iter().filter(|r| r["action"] == action).map(|r| r["path"].as_str().unwrap().to_string()).collect()
}

#[test]
fn scan_why_list_undo_round_trip() {
    let s = Sandbox::new(PLAIN_DIRS);
    s.dir("web/node_modules/left-pad");
    s.file("web/package.json", "{}");
    s.dir("notes/node_modules"); // no package.json beside it
    s.file("py/.ruff_cache/CACHEDIR.TAG", TAG);

    // Dry run reports, changes nothing.
    let dry = s.json(&["scan", "--dry-run", "--json"]);
    assert_eq!(actions(&dry, "would_exclude").len(), 2);
    assert!(!s.excluded("web/node_modules"));

    // Real run.
    let report = s.json(&["scan", "--json"]);
    assert_eq!(actions(&report, "excluded").len(), 2);
    assert!(s.excluded("web/node_modules") && s.excluded("py/.ruff_cache"));
    assert!(!s.excluded("notes/node_modules"));
    assert!(!s.excluded("web"));

    // Idempotent, and nothing is remembered outside the filesystem.
    let again = s.json(&["scan", "--json"]);
    assert_eq!((actions(&again, "excluded").len(), actions(&again, "already_excluded").len()), (0, 2));

    // why
    let why = s.json(&["why", s.root.join("web/node_modules").to_str().unwrap(), "--json"]);
    assert_eq!(why["excluded"], true);
    assert_eq!(why["excluded_by"], "time-machine-excluder (rule:javascript/node_modules)");
    let inner = s.json(&["why", s.root.join("web/node_modules/left-pad").to_str().unwrap(), "--json"]);
    assert_eq!(inner["excluded"], false);
    assert!(inner["covered_by"].as_str().unwrap().ends_with("web/node_modules"));
    let plain = s.stdout(&["why", s.root.join("notes/node_modules").to_str().unwrap()]);
    assert!(plain.contains("included in backups") && plain.contains("left alone"), "{plain}");

    // list
    let listed = s.json(&["list", "--mine", "--sizes", "--json"]);
    assert_eq!(listed.as_array().unwrap().len(), 2);
    assert!(listed[0]["bytes"].is_u64());

    // undo sticks: the next scan leaves the directory alone ...
    s.stdout(&["undo", s.root.join("web/node_modules").to_str().unwrap()]);
    assert!(!s.excluded("web/node_modules"));
    let after_undo = s.json(&["scan", "--json"]);
    assert_eq!(actions(&after_undo, "kept").len(), 1);
    assert!(!s.excluded("web/node_modules"));
    // ... until the user asks for it again.
    s.stdout(&["exclude", s.root.join("web/node_modules").to_str().unwrap()]);
    assert!(s.excluded("web/node_modules"));

    // undo --all removes everything time-machine-excluder set.
    s.stdout(&["exclude", s.root.join("notes").to_str().unwrap()]);
    let out = s.stdout(&["undo", "--all"]);
    assert!(out.contains("3 exclusions"), "{out}");
    assert!(!s.excluded("web/node_modules") && !s.excluded("py/.ruff_cache") && !s.excluded("notes"));
}

#[test]
fn every_command_but_watch_answers_in_json() {
    let s = Sandbox::new(PLAIN_DIRS);
    let notes = s.dir("notes");
    let notes = notes.to_str().unwrap();
    let web = s.dir("web");

    let dry = s.json(&["exclude", "-n", "--json", notes]);
    assert_eq!(dry["dry_run"], true);
    assert_eq!(actions(&dry, "would_exclude"), [notes]);
    assert!(!s.excluded("notes"), "a dry run changes nothing");

    // Before the command or after it.
    let done = s.json(&["--json", "exclude", notes]);
    assert_eq!(actions(&done, "excluded"), [notes]);
    assert!(s.excluded("notes"));

    let undone = s.json(&["undo", "--json", notes, web.to_str().unwrap()]);
    assert_eq!(actions(&undone, "included"), [notes]);
    assert_eq!(actions(&undone, "not_excluded"), [web.to_str().unwrap()]);
    assert!(!s.excluded("notes"));

    let rules = s.json(&["rules", "--json"]);
    assert!(rules["rules"].as_array().unwrap().iter().any(|r| r["id"] == "javascript/node_modules"), "{rules}");
    assert_eq!(rules["repos_only"], false);

    // Their exit status depends on the machine; their output must parse all the same.
    let parsed = |args: &[&str]| {
        let out = s.run(args);
        serde_json::from_slice::<Value>(&out.stdout).unwrap_or_else(|e| panic!("{args:?}: {e}\n{}", String::from_utf8_lossy(&out.stdout)))
    };
    assert!(parsed(&["doctor", "--json"])["checks"].as_array().is_some_and(|c| !c.is_empty()));
    assert!(parsed(&["service", "status", "--json"])["installed"].is_boolean());

    let watch = s.run(&["watch", "--json"]);
    assert_eq!(watch.status.code(), Some(2));
    assert!(watch.stdout.is_empty());
}

#[test]
fn exclusions_set_by_others_are_respected_and_never_undone() {
    let s = Sandbox::new(PLAIN_DIRS);
    let target = s.dir("crate/target");
    s.file("crate/Cargo.toml", "");
    // Cargo excludes target/ itself; simulate that with a bare attribute.
    xattr::set(&target, TM_XATTR, b"com.apple.backupd").unwrap();

    let report = s.json(&["scan", "--json"]);
    assert_eq!(actions(&report, "already_excluded").len(), 1);
    assert_eq!(s.json(&["list", "--mine", "--json"]).as_array().unwrap().len(), 0);
    assert_eq!(s.json(&["list", "--json"]).as_array().unwrap().len(), 1);
    s.stdout(&["undo", "--all"]);
    assert!(is_excluded(&target), "undo --all only touches time-machine-excluder's own exclusions");
}

#[test]
fn git_tracked_directories_stay_in_the_backup() {
    let s = Sandbox::new("");
    s.file("svc/go.mod", "module svc\n");
    s.file("svc/vendor/dep/dep.go", "package dep\n");
    s.file("svc/package.json", "{}");
    s.dir("svc/node_modules/x");
    git(&s.root.join("svc"), &["init", "-q"]);
    git(&s.root.join("svc"), &["add", "go.mod", "vendor"]);

    let report = s.json(&["scan", "--json"]);
    assert!(s.excluded("svc/node_modules"), "untracked dependency directory is excluded");
    assert!(!s.excluded("svc/vendor"), "committed vendor/ is kept");
    let kept = actions(&report, "kept");
    assert_eq!(kept.len(), 1);
    let why = s.stdout(&["why", s.root.join("svc/vendor").to_str().unwrap()]);
    assert!(why.contains("contains files tracked by git"), "{why}");
}

#[test]
fn a_directory_that_becomes_tracked_goes_back_into_the_backup() {
    let s = Sandbox::new("");
    s.file("svc/go.mod", "module svc\n");
    s.file("svc/vendor/dep/dep.go", "package dep\n");
    let (svc, vendor) = (s.root.join("svc"), s.root.join("svc/vendor"));
    let vendor = vendor.to_str().unwrap();
    git(&svc, &["init", "-q"]);
    s.stdout(&["scan"]);
    assert!(s.excluded("svc/vendor"), "nothing in it is tracked, so it is excluded");

    // The project starts committing its dependencies.
    git(&svc, &["add", "vendor"]);
    let dry = s.json(&["scan", "--dry-run", "--json"]);
    assert_eq!(actions(&dry, "would_include").len(), 1);
    assert!(s.excluded("svc/vendor"), "a dry run changes nothing");
    let why = s.stdout(&["why", vendor]);
    assert!(why.contains("will be put back into the backup"), "{why}");

    let text = s.stdout(&["scan"]);
    assert!(text.contains("included") && text.contains("1 put back into the backup"), "{text}");
    assert!(!s.excluded("svc/vendor"));
    assert_eq!(s.json(&["list", "--mine", "--json"]).as_array().unwrap().len(), 0, "no provenance mark is left behind");
    let again = s.json(&["scan", "--json"]);
    assert_eq!((actions(&again, "kept").len(), actions(&again, "included").len()), (1, 0));

    // Excluding it by hand is a decision, not a guess: that one stands.
    s.stdout(&["exclude", vendor]);
    let report = s.json(&["scan", "--json"]);
    assert_eq!(actions(&report, "already_excluded").len(), 1);
    assert!(s.excluded("svc/vendor"));
}

#[test]
fn a_keep_pattern_written_later_puts_directories_back_into_the_backup() {
    let s = Sandbox::new(PLAIN_DIRS);
    for project in ["legacy/app", "legacy/tool", "web"] {
        s.dir(&format!("{project}/node_modules/dep"));
        s.file(&format!("{project}/package.json"), "{}");
    }
    let docs = s.dir("legacy/docs");
    s.stdout(&["scan"]);
    s.stdout(&["exclude", docs.to_str().unwrap()]);
    assert!(s.excluded("legacy/app/node_modules") && s.excluded("legacy/tool/node_modules") && s.excluded("web/node_modules"));

    // One project is to be backed up whole from now on.
    let legacy = s.root.join("legacy");
    fs::write(&s.config, format!("{}keep = [{:?}]\n", fs::read_to_string(&s.config).unwrap(), legacy.to_str().unwrap())).unwrap();
    let app = legacy.join("app/node_modules");
    let why = s.stdout(&["why", app.to_str().unwrap()]);
    assert!(why.contains("will be put back into the backup") && why.contains("a keep pattern in the config covers it now"), "{why}");
    let dry = s.json(&["scan", "--dry-run", "--json"]);
    assert_eq!(actions(&dry, "would_include").len(), 2);
    assert!(s.excluded("legacy/app/node_modules"), "a dry run changes nothing");

    // A scan of a directory inside the pattern does its share ...
    let text = s.stdout(&["scan", legacy.join("app").to_str().unwrap()]);
    assert!(text.contains("1 put back into the backup"), "{text}");
    assert!(!s.excluded("legacy/app/node_modules") && s.excluded("legacy/tool/node_modules"));
    // ... and a scan of everything the rest.
    let report = s.json(&["scan", "--json"]);
    assert_eq!((actions(&report, "included").len(), actions(&report, "kept").len()), (1, 1));
    assert!(!s.excluded("legacy/tool/node_modules"));
    assert_eq!(s.json(&["list", "--mine", "--json"]).as_array().unwrap().len(), 2, "what is left: the one outside the pattern, and the one made by hand");
    assert!(s.excluded("web/node_modules"), "no pattern covers it");
    assert!(s.excluded("legacy/docs"), "an exclusion made by hand outranks a pattern");

    let again = s.json(&["scan", "--json"]);
    assert_eq!((actions(&again, "included").len(), actions(&again, "kept").len()), (0, 2));
}

#[test]
fn outside_repositories_only_explicit_markers_count() {
    let s = Sandbox::new("");
    // A tool bundle that merely looks like a project: left alone by default.
    s.dir("editor/extensions/ext/node_modules/dep");
    s.file("editor/extensions/ext/package.json", "{}");
    s.file("scratch/.pytest_cache/CACHEDIR.TAG", TAG);
    // The same layout inside a repository (here: a worktree-style `.git` file).
    s.dir("wt/feature/node_modules");
    s.file("wt/feature/package.json", "{}");
    s.file("wt/feature/.git", "gitdir: /nowhere\n");
    s.file("repo/package.json", "{}");
    s.dir("repo/node_modules");
    git(&s.root.join("repo"), &["init", "-q"]);

    let report = s.json(&["scan", "--json"]);
    assert_eq!(actions(&report, "outside_repo").len(), 1);
    assert!(!s.excluded("editor/extensions/ext/node_modules"));
    assert!(s.excluded("scratch/.pytest_cache"), "CACHEDIR.TAG counts anywhere");
    assert!(s.excluded("repo/node_modules"));
    assert!(!s.excluded("wt/feature/node_modules"), "a repository git cannot read is kept, not guessed at");
    assert_eq!(actions(&report, "kept").len(), 1);

    let text = s.stdout(&["scan"]);
    assert!(text.contains("1 matching directory outside git repositories left alone"), "{text}");
    let why = s.stdout(&["why", s.root.join("editor/extensions/ext/node_modules").to_str().unwrap()]);
    assert!(why.contains("not inside a git repository"), "{why}");
}

#[test]
fn config_keep_caches_and_custom_rules() {
    let s = Sandbox::new(
        r#"
repos_only = false
keep = ["**/fixtures/node_modules"]
[rules]
disable = ["python/dist"]
[[rules.extra]]
dir = "generated"
sentinels = ["codegen.yml"]
"#,
    );
    let cache = s.root.parent().unwrap().join("big-cache");
    fs::create_dir(&cache).unwrap();
    fs::write(&s.config, format!("{}\n[caches]\npaths = [{:?}]\n", fs::read_to_string(&s.config).unwrap(), cache.to_str().unwrap())).unwrap();

    s.dir("app/fixtures/node_modules");
    s.file("app/fixtures/package.json", "{}");
    s.dir("app/generated");
    s.file("app/codegen.yml", "");
    s.dir("lib/dist");
    s.file("lib/setup.py", "");

    s.stdout(&["scan"]);
    assert!(!s.excluded("app/fixtures/node_modules"), "keep pattern");
    assert!(s.excluded("app/generated"), "custom rule");
    assert!(!s.excluded("lib/dist"), "disabled rule");
    assert!(is_excluded(&cache), "cache path outside the roots");
    let rules = s.stdout(&["rules"]);
    assert!(rules.contains("custom/generated") && !rules.contains("python/dist"), "{rules}");

    // A broken config is an error, not a silent fallback to defaults.
    fs::write(&s.config, "rootz = 1").unwrap();
    let out = s.run(&["scan"]);
    assert_eq!(out.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&out.stderr).contains("rootz"));
}

struct Agent {
    child: Child,
    lines: mpsc::Receiver<String>,
    /// Everything the agent has logged, for failure messages.
    log: Arc<Mutex<Vec<String>>>,
}

impl Agent {
    fn start(s: &Sandbox) -> Agent {
        Agent::spawn(s.command(&["watch"]))
    }

    fn spawn(mut watch: Command) -> Agent {
        let mut child = watch.stderr(Stdio::piped()).spawn().unwrap();
        let stderr = BufReader::new(child.stderr.take().unwrap());
        let (tx, lines) = mpsc::channel();
        let log = Arc::new(Mutex::new(Vec::new()));
        let seen = log.clone();
        std::thread::spawn(move || {
            for line in stderr.lines().map_while(Result::ok) {
                seen.lock().unwrap().push(line.clone());
                if tx.send(line).is_err() {
                    break;
                }
            }
        });
        let agent = Agent { child, lines, log };
        agent.wait_for_log("watching");
        agent
    }

    fn wait_for_log(&self, needle: &str) -> String {
        let deadline = Instant::now() + Duration::from_secs(15);
        loop {
            let left = deadline.saturating_duration_since(Instant::now());
            match self.lines.recv_timeout(left) {
                Ok(line) if line.contains(needle) => return line,
                Ok(_) => {}
                Err(_) => panic!("the agent never logged {needle:?}; its log:\n{}", self.log()),
            }
        }
    }

    fn log(&self) -> String {
        self.log.lock().unwrap().join("\n")
    }

    /// Wait for `check` to hold; on timeout, fail with the agent's log.
    fn eventually(&self, what: &str, check: impl Fn() -> bool) -> Duration {
        let started = Instant::now();
        while started.elapsed() < Duration::from_secs(10) {
            if check() {
                return started.elapsed();
            }
            std::thread::sleep(Duration::from_millis(20));
        }
        panic!("timed out waiting for: {what}; the agent's log:\n{}", self.log());
    }
}

impl Drop for Agent {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

#[test]
fn watch_excludes_directories_as_they_appear() {
    let s = Sandbox::new(PLAIN_DIRS);
    s.dir("old/node_modules");
    s.file("old/package.json", "{}");
    let agent = Agent::start(&s);
    assert!(s.excluded("old/node_modules"), "the initial scan covers what already exists");

    // 1. A dependency directory appears next to its sentinel. The pause lets the
    //    sentinel's own event pass first, so the directory's event must do the work.
    s.file("web/package.json", "{}");
    std::thread::sleep(Duration::from_millis(900));
    s.dir("web/node_modules");
    let took = agent.eventually("new node_modules is excluded", || s.excluded("web/node_modules"));
    assert!(took < Duration::from_secs(5), "took {took:?}");

    // 2. Lots of activity inside it (nested matches included) changes nothing else.
    for i in 0..300 {
        s.file(&format!("web/node_modules/pkg{i}/package.json"), "{}");
        s.dir(&format!("web/node_modules/pkg{i}/node_modules"));
    }
    // 3. The sentinel shows up after the directory. Wait until the directory's own
    //    event has been handled, so only the sentinel's event can trigger this.
    s.dir("crate/target/debug");
    std::thread::sleep(Duration::from_millis(900));
    assert!(!s.excluded("crate/target"), "no sentinel yet");
    s.file("crate/Cargo.toml", "[package]");
    agent.eventually("target is excluded once Cargo.toml exists", || s.excluded("crate/target"));
    assert!(!s.excluded("web/node_modules/pkg7/node_modules"), "nothing inside an excluded tree is touched");

    // 4. A cache announces itself with CACHEDIR.TAG.
    s.file("py/.mypy_cache/CACHEDIR.TAG", TAG);
    agent.eventually("tagged cache is excluded", || s.excluded("py/.mypy_cache"));

    // 5. rm -rf && reinstall: the fresh directory has no attribute until time-machine-excluder sees it.
    fs::remove_dir_all(s.root.join("web/node_modules")).unwrap();
    s.dir("web/node_modules");
    agent.eventually("recreated node_modules is excluded again", || s.excluded("web/node_modules"));

    // 6. undo holds even while the agent is watching.
    s.stdout(&["undo", s.root.join("crate/target").to_str().unwrap()]);
    agent.wait_for_log("kept");
    assert!(!s.excluded("crate/target"));

    // 7. Directories without a sentinel are never touched.
    s.dir("notes/node_modules");
    s.dir("notes/build");
    std::thread::sleep(Duration::from_millis(800));
    assert!(!s.excluded("notes/node_modules") && !s.excluded("notes/build"));
}

#[test]
fn watch_picks_up_a_project_once_it_becomes_a_repository() {
    // Scaffolding tools install dependencies first and run `git init` last.
    let s = Sandbox::new("");
    let agent = Agent::start(&s);
    s.file("app/package.json", "{}");
    s.dir("app/node_modules/dep");
    std::thread::sleep(Duration::from_millis(900));
    assert!(!s.excluded("app/node_modules"), "not a repository yet");

    git(&s.root.join("app"), &["init", "-q"]);
    agent.eventually("node_modules is excluded after git init", || s.excluded("app/node_modules"));

    // From here on it behaves like any project.
    s.dir("app/.next");
    agent.eventually(".next is excluded", || s.excluded("app/.next"));
}

#[test]
fn watch_reads_folders_macos_asks_about_on_their_own() {
    // With HOME pointing at the sandbox, its Documents folder is one macOS would
    // show a permission dialog for, and Pictures one that is never entered.
    let s = Sandbox::new(PLAIN_DIRS);
    for project in ["code/app", "Documents/site", "Pictures/shoot"] {
        s.file(&format!("{project}/package.json"), "{}");
        s.dir(&format!("{project}/node_modules"));
    }
    let mut watch = s.command(&["watch"]);
    watch.env("HOME", &s.root);
    let agent = Agent::spawn(watch);
    assert!(s.excluded("code/app/node_modules"), "done before the agent reports it is watching");

    let summary = agent.wait_for_log("scan of ~/Documents");
    assert!(summary.contains("1 excluded"), "{summary}");
    assert!(s.excluded("Documents/site/node_modules"));
    assert!(!s.excluded("Pictures/shoot/node_modules"), "media folders are left alone");

    // Once it has been read, the folder is watched like any other.
    s.file("Documents/blog/package.json", "{}");
    s.dir("Documents/blog/node_modules");
    agent.eventually("a new project in Documents is handled", || s.excluded("Documents/blog/node_modules"));
}

#[test]
fn watch_starts_over_with_a_changed_config() {
    let s = Sandbox::new(PLAIN_DIRS);
    for project in ["legacy/app", "web"] {
        s.file(&format!("{project}/package.json"), "{}");
        s.dir(&format!("{project}/node_modules"));
    }
    let agent = Agent::start(&s);
    assert!(s.excluded("legacy/app/node_modules") && s.excluded("web/node_modules"));
    let original = fs::read_to_string(&s.config).unwrap();
    let restarted = |agent: &Agent| {
        agent.wait_for_log("the config has changed: starting over with it");
        agent.wait_for_log("watching");
    };

    // Saved again without a change: nothing to do (counted at the end).
    fs::write(&s.config, &original).unwrap();

    // One project is to be backed up whole from now on.
    fs::write(&s.config, format!("{original}keep = [{:?}]\n", s.root.join("legacy").to_str().unwrap())).unwrap();
    restarted(&agent);
    assert!(!s.excluded("legacy/app/node_modules"), "the scan it starts with puts back what the pattern covers");
    assert!(s.excluded("web/node_modules"));

    // A config with a mistake in it is reported, and the agent carries on as it was.
    fs::write(&s.config, "rootz = 1\n").unwrap();
    agent.wait_for_log("carrying on with the previous one");
    agent.wait_for_log("rootz");
    for project in ["legacy/new", "api"] {
        s.file(&format!("{project}/package.json"), "{}");
        s.dir(&format!("{project}/node_modules"));
    }
    agent.eventually("a new project is still handled", || s.excluded("api/node_modules"));
    assert!(!s.excluded("legacy/new/node_modules"), "and the pattern still holds");

    // The pattern is taken out again.
    fs::write(&s.config, &original).unwrap();
    restarted(&agent);
    assert!(s.excluded("legacy/app/node_modules") && s.excluded("legacy/new/node_modules"));
    assert_eq!(agent.log().matches("starting over").count(), 2, "{}", agent.log());
}

#[test]
fn watch_follows_a_config_behind_a_symbolic_link() {
    // What a dotfile manager or nix leaves in ~/.config: a link to a file kept elsewhere.
    let s = Sandbox::new(PLAIN_DIRS);
    s.file("app/package.json", "{}");
    s.dir("app/node_modules");
    let base = s.root.parent().unwrap();
    let (store, link) = (base.join("store"), base.join("dot-config/config.toml"));
    fs::create_dir_all(&store).unwrap();
    fs::create_dir_all(link.parent().unwrap()).unwrap();
    let plain = fs::read_to_string(&s.config).unwrap();
    let keeping = format!("{plain}keep = [{:?}]\n", s.root.join("app").to_str().unwrap());
    let (first, second) = (store.join("first.toml"), store.join("second.toml"));
    fs::write(&first, &plain).unwrap();
    fs::write(&second, &keeping).unwrap();
    std::os::unix::fs::symlink(&first, &link).unwrap();

    let mut watch = Command::new(env!("CARGO_BIN_EXE_time-machine-excluder"));
    watch.arg("--config").arg(&link).arg("watch");
    let agent = Agent::spawn(watch);
    assert!(s.excluded("app/node_modules"));
    let restarted = |agent: &Agent| {
        agent.wait_for_log("the config has changed: starting over with it");
        agent.wait_for_log("watching");
    };

    // The link is pointed at another file, the way nix activates a new generation.
    let staged = link.with_extension("staged");
    std::os::unix::fs::symlink(&second, &staged).unwrap();
    fs::rename(&staged, &link).unwrap();
    restarted(&agent);
    assert!(!s.excluded("app/node_modules"));

    // The file behind the link is edited where it is ...
    fs::write(&second, &plain).unwrap();
    restarted(&agent);
    assert!(s.excluded("app/node_modules"));
    // ... or replaced by an editor that writes a new file and moves it into place.
    fs::write(store.join("draft"), &keeping).unwrap();
    fs::rename(store.join("draft"), &second).unwrap();
    restarted(&agent);
    assert!(!s.excluded("app/node_modules"));
    assert_eq!(agent.log().matches("starting over").count(), 3, "{}", agent.log());
}

#[test]
fn watch_puts_a_directory_back_once_git_tracks_it() {
    let s = Sandbox::new("");
    s.file("svc/go.mod", "module svc\n");
    s.file("svc/vendor/dep/dep.go", "package dep\n");
    let svc = s.root.join("svc");
    git(&svc, &["init", "-q"]);
    git(&svc, &["add", "go.mod"]);
    git(&svc, &["commit", "-q", "-m", "start"]);
    let agent = Agent::start(&s);
    assert!(s.excluded("svc/vendor"), "nothing in it is tracked, so the initial scan excludes it");

    // Unrelated changes to the index leave it alone.
    s.file("svc/main.go", "package main\n");
    git(&svc, &["add", "main.go"]);
    // The project starts committing its dependencies.
    git(&svc, &["add", "vendor"]);
    agent.eventually("vendor is back in the backup once it is tracked", || !s.excluded("svc/vendor"));
    let line = agent.wait_for_log("included");
    assert!(line.contains("svc/vendor") && line.contains("tracked by git"), "{line}");

    // The same in a linked worktree, whose index lives in the main repository.
    let linked = s.root.join("svc-fix");
    git(&svc, &["worktree", "add", "-q", linked.to_str().unwrap()]);
    s.file("svc-fix/vendor/dep/dep.go", "package dep\n");
    agent.eventually("vendor in the new worktree is excluded", || s.excluded("svc-fix/vendor"));
    git(&linked, &["add", "vendor"]);
    agent.eventually("vendor in the worktree is back in the backup too", || !s.excluded("svc-fix/vendor"));
    assert!(!s.excluded("svc/vendor"));

    // And the other way round: once nothing in it is tracked any more, it is excluded again.
    git(&svc, &["rm", "-r", "-q", "--cached", "vendor"]);
    agent.eventually("vendor is excluded again once it is untracked", || s.excluded("svc/vendor"));
    assert!(!s.excluded("svc-fix/vendor"), "the worktree's index did not change");
}
