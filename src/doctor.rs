//! `time-machine-excluder doctor`: check the things that fail silently otherwise.

use std::path::Path;
use std::process::{Command, ExitCode};
use std::{env, fs};

use crate::config::Config;
use crate::engine::Engine;
use crate::{exclusion, service};

struct Report {
    problems: usize,
}

impl Report {
    fn ok(&self, text: impl AsRef<str>) {
        println!("  ✓ {}", text.as_ref());
    }

    fn info(&self, text: impl AsRef<str>) {
        println!("  · {}", text.as_ref());
    }

    fn bad(&mut self, text: impl AsRef<str>, hint: impl AsRef<str>) {
        self.problems += 1;
        println!("  ✗ {}", text.as_ref());
        for line in hint.as_ref().lines() {
            println!("      {line}");
        }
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

pub fn run(config: Option<&Path>) -> ExitCode {
    let mut r = Report { problems: 0 };
    let exe = env::current_exe().ok();
    println!("time-machine-excluder {}\n", env!("CARGO_PKG_VERSION"));

    println!("Config");
    let engine = match Config::load(config) {
        Ok(cfg) => Engine::new(cfg),
        Err(err) => {
            r.bad(format!("{err:#}"), "Fix the file, or move it away to run with the defaults.");
            println!("\n1 problem found.");
            return ExitCode::FAILURE;
        }
    };
    let cfg = &engine.cfg;
    if cfg.loaded_from_file {
        r.ok(format!("{} is valid", cfg.display(&cfg.path)));
    } else {
        r.ok(format!("no config file, using the defaults ({} would be read)", cfg.display(&cfg.path)));
    }

    println!("\nFolders");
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

    println!("\nTime Machine");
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

    println!("\nGit");
    r.info(if cfg.repos_only { "rules apply only inside git repositories (repos_only)" } else { "rules apply everywhere (repos_only is off)" });
    match (cfg.keep_tracked, engine.git.path()) {
        (false, _) => r.info("keep_tracked is off: directories with tracked files are not protected"),
        (true, Some(git)) => r.ok(format!("tracked files are checked with {}", git.display())),
        (true, None) => {
            r.bad("git was not found", "Directories inside git repositories are kept in the backup until it is.\nSet `git = \"/path/to/git\"` in the config.")
        }
    }

    println!("\nBackground agent");
    match (service::plist_path().map(|p| p.exists()).unwrap_or(false), service::is_loaded()) {
        (false, _) => r.info("not installed; `time-machine-excluder service install` makes exclusion automatic"),
        (true, true) => r.ok("installed and loaded (`time-machine-excluder service status` shows its log)"),
        (true, false) => r.bad("installed but not loaded", "Run `time-machine-excluder service install` again."),
    }
    if service::is_loaded() {
        r.info("the agent runs with its own permissions; its log reports folders it cannot read");
    }

    match r.problems {
        0 => println!("\nNo problems found."),
        1 => println!("\n1 problem found."),
        n => println!("\n{n} problems found."),
    }
    if r.problems == 0 { ExitCode::SUCCESS } else { ExitCode::FAILURE }
}
