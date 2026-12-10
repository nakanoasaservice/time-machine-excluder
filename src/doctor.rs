//! `time-machine-excluder doctor`: check the things that fail silently otherwise.

use std::path::Path;
use std::process::{Command, ExitCode};
use std::{env, fs};

use anyhow::Result;
use serde::Serialize;

use crate::config::Config;
use crate::engine::Engine;
use crate::{exclusion, service};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Ok,
    Info,
    Problem,
}

#[derive(Serialize)]
struct Check {
    section: &'static str,
    status: Status,
    message: String,
    /// What to do about a problem.
    #[serde(skip_serializing_if = "Option::is_none")]
    fix: Option<String>,
}

struct Report {
    section: &'static str,
    checks: Vec<Check>,
}

impl Report {
    fn section(&mut self, name: &'static str) {
        self.section = name;
    }

    fn push(&mut self, status: Status, message: impl Into<String>, fix: Option<String>) {
        self.checks.push(Check { section: self.section, status, message: message.into(), fix });
    }

    fn ok(&mut self, text: impl Into<String>) {
        self.push(Status::Ok, text, None);
    }

    fn info(&mut self, text: impl Into<String>) {
        self.push(Status::Info, text, None);
    }

    fn bad(&mut self, text: impl Into<String>, fix: impl Into<String>) {
        self.push(Status::Problem, text, Some(fix.into()));
    }

    fn finish(self, json: bool) -> Result<ExitCode> {
        let version = env!("CARGO_PKG_VERSION");
        let problems = self.checks.iter().filter(|c| c.status == Status::Problem).count();
        if json {
            #[derive(Serialize)]
            struct Out<'a> {
                version: &'a str,
                problems: usize,
                checks: &'a [Check],
            }
            crate::print_json(&Out { version, problems, checks: &self.checks })?;
        } else {
            println!("time-machine-excluder {version}");
            let mut section = "";
            for check in &self.checks {
                if check.section != section {
                    section = check.section;
                    println!("\n{section}");
                }
                let mark = match check.status {
                    Status::Ok => '✓',
                    Status::Info => '·',
                    Status::Problem => '✗',
                };
                println!("  {mark} {}", check.message);
                for line in check.fix.iter().flat_map(|fix| fix.lines()) {
                    println!("      {line}");
                }
            }
            match problems {
                0 => println!("\nNo problems found."),
                1 => println!("\n1 problem found."),
                n => println!("\n{n} problems found."),
            }
        }
        Ok(if problems == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE })
    }
}

/// Can the documented API set and clear an exclusion here?
fn exclusion_round_trip() -> Result<(), String> {
    let dir = env::temp_dir().join(format!("time-machine-excluder-doctor-{}", std::process::id()));
    fs::create_dir_all(&dir).map_err(|e| e.to_string())?;
    let result = exclusion::self_test(&dir).map_err(|e| format!("{e:#}"));
    let _ = fs::remove_dir_all(&dir);
    result
}

fn readable(dir: &Path) -> Result<(), std::io::Error> {
    fs::read_dir(dir).map(|_| ())
}

pub fn run(config: Option<&Path>, json: bool) -> Result<ExitCode> {
    let mut r = Report { section: "Config", checks: Vec::new() };
    let exe = env::current_exe().ok();

    let engine = match Config::load(config) {
        Ok(cfg) => Engine::new(cfg),
        Err(err) => {
            r.bad(format!("{err:#}"), "Fix the file, or move it away to run with the defaults.");
            return r.finish(json);
        }
    };
    let cfg = &engine.cfg;
    if cfg.loaded_from_file {
        r.ok(format!("{} is valid", cfg.display(&cfg.path)));
    } else {
        r.ok(format!("no config file, using the defaults ({} would be read)", cfg.display(&cfg.path)));
    }

    r.section("Folders");
    for missing in &cfg.missing_roots {
        r.bad(format!("root {} does not exist", cfg.display(missing)), "Remove it from `roots` in the config, or create it.");
    }
    if cfg.roots.is_empty() {
        r.bad("no root to scan", "Set `roots` in the config to folders that exist.");
    }
    let mut denied = Vec::new();
    for root in &cfg.roots {
        match readable(root) {
            Ok(()) => r.ok(format!("{} is readable", cfg.display(root))),
            Err(_) => denied.push(root.clone()),
        }
    }
    // The folders macOS privacy protection guards, when they are in scope.
    for name in crate::config::PROMPTED {
        let dir = cfg.home.join(name);
        let in_scope = cfg.roots.iter().any(|root| dir.starts_with(root)) && !cfg.is_skipped(&dir);
        if in_scope && dir.is_dir() && readable(&dir).is_err() {
            denied.push(dir);
        }
    }
    if denied.is_empty() {
        r.ok("no folder is blocked by macOS privacy protection (in this terminal)");
    } else {
        let list = denied.iter().map(|d| cfg.display(d)).collect::<Vec<_>>().join(", ");
        let program = exe.as_deref().map(|p| p.display().to_string()).unwrap_or_else(|| "time-machine-excluder".into());
        r.bad(
            format!("cannot read {list}"),
            format!("Projects in there are invisible to time-machine-excluder. Add\n  {program}\nto System Settings > Privacy & Security > Full Disk Access."),
        );
    }

    r.section("Time Machine");
    match exclusion_round_trip() {
        Ok(()) => r.ok("exclusions can be set and cleared"),
        Err(e) => r.bad(format!("setting an exclusion failed: {e}"), "time-machine-excluder cannot do its job on this system."),
    }
    match Command::new("/usr/bin/tmutil").arg("destinationinfo").output() {
        Ok(out) if String::from_utf8_lossy(&out.stdout).contains("No destinations configured") => {
            r.info("no backup disk is configured; exclusions take effect once one is");
        }
        Ok(out) if out.status.success() => r.ok("a backup destination is configured"),
        _ => r.info("could not ask tmutil about backup destinations"),
    }

    r.section("Git");
    r.info(if cfg.repos_only { "rules apply only inside git repositories (repos_only)" } else { "rules apply everywhere (repos_only is off)" });
    match (cfg.keep_tracked, engine.git.path()) {
        (false, _) => r.info("keep_tracked is off: directories with tracked files are not protected"),
        (true, Some(git)) => r.ok(format!("tracked files are checked with {}", git.display())),
        (true, None) => {
            r.bad("git was not found", "Directories inside git repositories are kept in the backup until it is.\nSet `git = \"/path/to/git\"` in the config.")
        }
    }

    r.section("Background agent");
    match (service::plist_path().map(|p| p.exists()).unwrap_or(false), service::is_loaded()) {
        (false, _) => r.info(format!("not installed; {} makes exclusion automatic", service::Keeper::here().start())),
        (true, true) => r.ok("installed and loaded (`time-machine-excluder service status` shows its log)"),
        (true, false) => r.bad("installed but not loaded", service::Keeper::here().reload()),
    }
    if service::is_loaded() {
        r.info("the agent runs with its own permissions; its log reports folders it cannot read");
    }

    r.finish(json)
}
