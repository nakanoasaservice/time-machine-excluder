//! The background agent: a per-user LaunchAgent that runs `time-machine-excluder watch`.

use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Output};
use std::time::{Duration, Instant};
use std::{env, fs, thread};

use anyhow::{Context, Result, bail};
use clap::Subcommand;
use serde::Serialize;

use crate::print_json;

pub const LABEL: &str = "time-machine-excluder.agent";

#[derive(Subcommand)]
pub enum Action {
    /// Start the agent now and at every login
    Install,
    /// Stop the agent and remove its launchd entry
    Uninstall,
    /// Show whether the agent is running, and its recent log
    Status,
}

/// What looks after the agent on this Mac. The agent is the same in all three
/// cases, down to its label. What differs is the command its user has to run,
/// and a hint naming the wrong one sends them to a tool they did not set it up
/// with.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Keeper {
    /// `time-machine-excluder service install`.
    Itself,
    /// `brew services`: the program was installed with Homebrew.
    Homebrew,
    /// The Home Manager module, which writes the config as well.
    HomeManager,
}

impl Keeper {
    pub fn here() -> Keeper {
        let program = env::current_exe().and_then(fs::canonicalize).unwrap_or_default();
        let config = home().map(|home| crate::config::Config::default_path(&home)).unwrap_or_default();
        Keeper::of(&program, &config)
    }

    /// Home Manager links the config into the nix store; Homebrew keeps the
    /// program in its Cellar.
    fn of(program: &Path, config: &Path) -> Keeper {
        if fs::read_link(config).is_ok_and(|target| target.starts_with("/nix/store")) {
            Keeper::HomeManager
        } else if program.components().any(|part| part.as_os_str() == "Cellar") {
            Keeper::Homebrew
        } else {
            Keeper::Itself
        }
    }

    /// What sets the agent up, to go in front of "makes exclusion automatic".
    pub fn start(self) -> &'static str {
        match self {
            Keeper::Itself => "`time-machine-excluder service install`",
            Keeper::Homebrew => "`brew services start time-machine-excluder`",
            Keeper::HomeManager => "a rebuild of your Home Manager configuration",
        }
    }

    /// What to do about an agent that is set up but not loaded: a sentence.
    pub fn reload(self) -> &'static str {
        match self {
            Keeper::Itself => "Run `time-machine-excluder service install` again.",
            Keeper::Homebrew => "Run `brew services restart time-machine-excluder`.",
            Keeper::HomeManager => "Rebuild your Home Manager configuration (`darwin-rebuild switch` or `home-manager switch`).",
        }
    }

    /// The command that restarts a running agent. (A rebuild leaves an
    /// agent alone whose definition has not changed, hence launchctl.)
    pub fn restart(self) -> &'static str {
        match self {
            Keeper::Itself => "time-machine-excluder service install",
            Keeper::Homebrew => "brew services restart time-machine-excluder",
            Keeper::HomeManager => "launchctl kickstart -k gui/$(id -u)/time-machine-excluder.agent",
        }
    }

    /// What stops the agent for good, to go in front of "first".
    pub fn stop(self) -> &'static str {
        match self {
            Keeper::Itself => "run `time-machine-excluder service uninstall`",
            Keeper::Homebrew => "run `brew services stop time-machine-excluder`",
            Keeper::HomeManager => "turn `services.time-machine-excluder` off in your Home Manager configuration and rebuild",
        }
    }
}

fn home() -> Result<PathBuf> {
    env::home_dir().context("cannot determine the home directory")
}

pub fn plist_path() -> Result<PathBuf> {
    Ok(home()?.join("Library/LaunchAgents").join(format!("{LABEL}.plist")))
}

pub fn log_path() -> Result<PathBuf> {
    Ok(home()?.join("Library/Logs/time-machine-excluder.log"))
}

fn domain() -> String {
    // SAFETY: getuid has no preconditions.
    format!("gui/{}", unsafe { libc::getuid() })
}

fn launchctl(args: &[&str]) -> Result<Output> {
    Command::new("/bin/launchctl").args(args).output().context("cannot run launchctl")
}

/// `launchctl print` output for the agent, if launchd knows about it.
fn loaded() -> Option<String> {
    let out = launchctl(&["print", &format!("{}/{LABEL}", domain())]).ok()?;
    out.status.success().then(|| String::from_utf8_lossy(&out.stdout).into_owned())
}

pub fn is_loaded() -> bool {
    loaded().is_some()
}

/// `launchctl bootout` can return before launchd has let go of the agent (it
/// may even report "Operation now in progress"), and a `bootstrap` in that
/// moment fails with "Input/output error", which would leave no agent running
/// at all. So stopping waits for the old agent to be gone, and starting is
/// tried again, for up to this long each.
const RESTART_PATIENCE: Duration = Duration::from_secs(10);

/// Stop the loaded agent and wait until launchd no longer knows it.
fn unload() -> Result<()> {
    let out = launchctl(&["bootout", &format!("{}/{LABEL}", domain())])?;
    let deadline = Instant::now() + RESTART_PATIENCE;
    while is_loaded() {
        if Instant::now() >= deadline {
            let said = String::from_utf8_lossy(&out.stderr);
            bail!("launchd has not stopped the running agent ({})", if said.trim().is_empty() { "it is still loaded" } else { said.trim() });
        }
        thread::sleep(Duration::from_millis(100));
    }
    Ok(())
}

/// Is the agent running, and reading the configuration at `config`?
/// (An agent set up for some other configuration is none of the caller's business.)
pub fn is_watching(config: &Path) -> bool {
    if !is_loaded() {
        return false;
    }
    let Ok(home) = home() else { return true };
    let agent_config = plist_path()
        .ok()
        .and_then(|p| fs::read_to_string(p).ok())
        .and_then(|text| config_in_plist(&text))
        .unwrap_or_else(|| crate::config::Config::default_path(&home));
    let canonical = |p: &Path| fs::canonicalize(p).unwrap_or_else(|_| p.to_path_buf());
    canonical(&agent_config) == canonical(config)
}

/// The path to hand launchd for `program`, which is canonical. Homebrew keeps
/// every version of a formula in a directory of its own
/// (`Cellar/<formula>/<version>`) and removes it on upgrade, which would leave
/// the agent pointing at nothing. `opt/<formula>` always leads to the version
/// in use, so that is the path to remember.
fn lasting_path(program: &Path) -> PathBuf {
    let parts: Vec<_> = program.components().collect();
    if let Some(cellar) = parts.iter().position(|part| part.as_os_str() == "Cellar")
        && parts.len() > cellar + 3
    {
        let prefix: PathBuf = parts[..cellar].iter().collect();
        let inside: PathBuf = parts[cellar + 3..].iter().collect();
        let through_opt = prefix.join("opt").join(parts[cellar + 1]).join(inside);
        if fs::canonicalize(&through_opt).is_ok_and(|same| same == program) {
            return through_opt;
        }
    }
    program.to_path_buf()
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;").replace('<', "&lt;").replace('>', "&gt;")
}

fn xml_unescape(s: &str) -> String {
    s.replace("&lt;", "<").replace("&gt;", ">").replace("&amp;", "&")
}

/// The `--config` argument in a launchd entry written by [`plist`], if any.
fn config_in_plist(text: &str) -> Option<PathBuf> {
    let args = text.split_once("<key>ProgramArguments</key>")?.1.split_once("</array>")?.0;
    let mut args = args.lines().filter_map(|l| l.trim().strip_prefix("<string>")?.strip_suffix("</string>"));
    args.find(|a| *a == "--config")?;
    args.next().map(|path| PathBuf::from(xml_unescape(path)))
}

/// Where the agent described by a plist writes its log. An agent set up by
/// something else (`brew services`, say) may not use [`log_path`].
fn log_in_plist(text: &str) -> Option<PathBuf> {
    let value = text.split_once("<key>StandardErrorPath</key>")?.1.split_once("</string>")?.0;
    Some(PathBuf::from(xml_unescape(value.split_once("<string>")?.1)))
}

fn plist(program: &Path, config: Option<&Path>, log: &Path) -> String {
    let mut args = vec![program.to_string_lossy().into_owned()];
    if let Some(config) = config {
        args.extend(["--config".to_string(), config.to_string_lossy().into_owned()]);
    }
    args.push("watch".into());
    let args: String = args.iter().map(|a| format!("\t\t<string>{}</string>\n", xml_escape(a))).collect();
    let log = xml_escape(&log.to_string_lossy());
    format!(
        r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
	<key>Label</key>
	<string>{LABEL}</string>
	<key>ProgramArguments</key>
	<array>
{args}	</array>
	<key>RunAtLoad</key>
	<true/>
	<key>KeepAlive</key>
	<true/>
	<key>ProcessType</key>
	<string>Background</string>
	<key>LowPriorityIO</key>
	<true/>
	<key>StandardOutPath</key>
	<string>{log}</string>
	<key>StandardErrorPath</key>
	<string>{log}</string>
</dict>
</plist>
"#
    )
}

fn install(config: Option<&Path>, json: bool) -> Result<()> {
    // A bad configuration should fail here, not in an agent launchd keeps restarting.
    let cfg = crate::config::Config::load(config)?;
    if cfg.roots.is_empty() {
        bail!("none of the configured roots exist");
    }
    let program = env::current_exe().and_then(fs::canonicalize).context("cannot locate the time-machine-excluder binary")?;
    let program = lasting_path(&program);
    let config = config.map(fs::canonicalize).transpose().context("cannot resolve the config path")?;
    let (plist_path, log) = (plist_path()?, log_path()?);
    for dir in [plist_path.parent(), log.parent()].into_iter().flatten() {
        fs::create_dir_all(dir)?;
    }
    fs::write(&plist_path, plist(&program, config.as_deref(), &log)).with_context(|| format!("cannot write {}", plist_path.display()))?;

    let replacing = is_loaded();
    if replacing {
        unload()?;
    }
    let deadline = Instant::now() + RESTART_PATIENCE;
    let out = loop {
        let out = launchctl(&["bootstrap", &domain(), &plist_path.to_string_lossy()])?;
        // Only a start right after a stop is worth a second try.
        if out.status.success() || !replacing || Instant::now() >= deadline {
            break out;
        }
        thread::sleep(Duration::from_millis(250));
    };
    if !out.status.success() {
        let said = String::from_utf8_lossy(&out.stderr);
        let said = said.lines().next().unwrap_or("").trim();
        if replacing {
            bail!(
                "launchctl bootstrap failed: {said}\nThe previous agent has been stopped, so none is running now. Run `time-machine-excluder service install` again."
            );
        }
        bail!("launchctl bootstrap failed: {said}");
    }
    // With --json, standard output carries the result and nothing else.
    let say = |text: &str| if json { eprintln!("{text}") } else { println!("{text}") };
    if json {
        #[derive(Serialize)]
        struct Out<'a> {
            program: &'a Path,
            plist: &'a Path,
            log: &'a Path,
        }
        print_json(&Out { program: &program, plist: &plist_path, log: &log })?;
    } else {
        println!("Agent installed and started.\n  program  {}\n  launchd  {}\n  log      {}", program.display(), plist_path.display(), log.display());
    }
    if program.components().any(|c| c.as_os_str() == "target") {
        say(
            "\nNote: this is a build-directory binary. The agent breaks if it moves; install time-machine-excluder somewhere permanent and run `time-machine-excluder service install` again.",
        );
    }
    let gates: Vec<String> = cfg.permission_gates().iter().map(|gate| cfg.display(gate)).collect();
    if !gates.is_empty() {
        say(&format!(
            "\nmacOS may now ask whether \"time-machine-excluder\" may access {}. Allow what holds projects of yours.\nEverything else is watched while those dialogs are open. Roots that leave such folders out (or `skip`) avoid the\ndialogs altogether.",
            gates.join(", ")
        ));
    }
    Ok(())
}

fn uninstall(json: bool) -> Result<()> {
    let plist_path = plist_path()?;
    if is_loaded() {
        unload()?;
    }
    let removed = match fs::remove_file(&plist_path) {
        Ok(()) => true,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => false,
        Err(e) => return Err(e).with_context(|| format!("cannot remove {}", plist_path.display())),
    };
    let note = "Existing exclusions stay in place; `time-machine-excluder undo --all` removes them.";
    if json {
        #[derive(Serialize)]
        struct Out {
            removed: bool,
        }
        print_json(&Out { removed })?;
        if removed {
            eprintln!("{note}");
        }
    } else if removed {
        println!("Agent stopped and removed. {note}");
    } else {
        println!("The agent was not installed.");
    }
    Ok(())
}

/// `service status --json`.
#[derive(Serialize)]
struct AgentStatus<'a> {
    installed: bool,
    loaded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    state: Option<&'a str>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pid: Option<u32>,
    plist: &'a Path,
    log: &'a Path,
    #[serde(skip_serializing_if = "Option::is_none")]
    log_tail: Option<&'a [&'a str]>,
}

fn status(json: bool) -> Result<ExitCode> {
    let plist_path = plist_path()?;
    let log = match fs::read_to_string(&plist_path).ok().and_then(|text| log_in_plist(&text)) {
        Some(log) => log,
        None => log_path()?,
    };
    let installed = plist_path.exists();
    let info = if installed { loaded() } else { None };
    let hint = match (installed, &info) {
        (false, _) => Some(format!("The agent is not installed; {} sets it up.", Keeper::here().start())),
        (true, None) => Some(format!("The agent is installed ({}) but launchd has not loaded it. {}", plist_path.display(), Keeper::here().reload())),
        (true, Some(_)) => None,
    };
    let field = |key: &str| -> Option<String> { info.as_deref()?.lines().find_map(|l| l.trim().strip_prefix(key).map(|v| v.trim().to_string())) };
    let state = info.is_some().then(|| field("state =").unwrap_or_else(|| "unknown".into()));
    let pid = field("pid =");
    let text = if info.is_some() { fs::read_to_string(&log).ok() } else { None };
    let lines: Option<Vec<&str>> = text.as_deref().map(|text| text.lines().collect());
    let tail = lines.as_deref().map(|lines| &lines[lines.len().saturating_sub(8)..]);

    if json {
        let pid = pid.as_deref().and_then(|pid| pid.parse().ok());
        print_json(&AgentStatus { installed, loaded: info.is_some(), state: state.as_deref(), pid, plist: &plist_path, log: &log, log_tail: tail })?;
        if let Some(hint) = &hint {
            eprintln!("{hint}");
        }
    } else if let Some(hint) = &hint {
        println!("{hint}");
    } else {
        let state = state.as_deref().unwrap_or("unknown");
        match &pid {
            Some(pid) => println!("The agent is {state} (pid {pid})."),
            None => println!("The agent is {state}."),
        }
        if let Some(tail) = tail {
            println!("\nLast lines of {}:", log.display());
            for line in tail {
                println!("  {line}");
            }
        }
    }
    Ok(if state.as_deref() == Some("running") { ExitCode::SUCCESS } else { ExitCode::FAILURE })
}

pub fn run(action: Action, config: Option<&Path>, json: bool) -> Result<ExitCode> {
    match action {
        Action::Install => install(config, json).map(|()| ExitCode::SUCCESS),
        Action::Uninstall => uninstall(json).map(|()| ExitCode::SUCCESS),
        Action::Status => status(json),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plist_runs_watch_with_the_chosen_config() {
        let text = plist(Path::new("/opt/bin/time-machine-excluder"), Some(Path::new("/Users/a&b/c.toml")), Path::new("/tmp/time-machine-excluder.log"));
        let args: Vec<&str> = text.lines().filter_map(|l| l.trim().strip_prefix("<string>")).map(|l| l.trim_end_matches("</string>")).collect();
        assert_eq!(
            args,
            [
                LABEL,
                "/opt/bin/time-machine-excluder",
                "--config",
                "/Users/a&amp;b/c.toml",
                "watch",
                "Background",
                "/tmp/time-machine-excluder.log",
                "/tmp/time-machine-excluder.log"
            ]
        );
        assert!(text.contains("<key>KeepAlive</key>\n\t<true/>"));
    }

    #[test]
    fn the_config_an_agent_uses_can_be_read_back() {
        let (exe, log) = (Path::new("/opt/bin/time-machine-excluder"), Path::new("/tmp/time-machine-excluder.log"));
        assert_eq!(config_in_plist(&plist(exe, Some(Path::new("/Users/a&b/<c>.toml")), log)), Some(PathBuf::from("/Users/a&b/<c>.toml")));
        assert_eq!(config_in_plist(&plist(exe, None, log)), None, "the default configuration");
        assert_eq!(config_in_plist("not a plist"), None);
    }

    #[test]
    fn the_log_an_agent_writes_can_be_read_back() {
        let (exe, log) = (Path::new("/opt/bin/time-machine-excluder"), Path::new("/Users/a&b/Library/Logs/time-machine-excluder.log"));
        assert_eq!(log_in_plist(&plist(exe, None, log)).as_deref(), Some(log));
        // As `brew services` writes it.
        let brewed = "\t<key>RunAtLoad</key>\n\t<true/>\n\t<key>StandardErrorPath</key>\n\t<string>/opt/homebrew/var/log/time-machine-excluder.log</string>\n";
        assert_eq!(log_in_plist(brewed), Some(PathBuf::from("/opt/homebrew/var/log/time-machine-excluder.log")));
        assert_eq!(log_in_plist("not a plist"), None);
    }

    #[test]
    fn an_agent_installed_from_homebrew_survives_an_upgrade() {
        let t = tempfile::tempdir().unwrap();
        let prefix = fs::canonicalize(t.path()).unwrap();
        let keg = prefix.join("Cellar/time-machine-excluder/0.1.0");
        fs::create_dir_all(keg.join("bin")).unwrap();
        fs::create_dir_all(prefix.join("opt")).unwrap();
        let program = keg.join("bin/time-machine-excluder");
        fs::write(&program, "").unwrap();

        // Not linked into opt (a keg-only install, or no Homebrew at all): nothing better is known.
        assert_eq!(lasting_path(&program), program);
        std::os::unix::fs::symlink("../Cellar/time-machine-excluder/0.1.0", prefix.join("opt/time-machine-excluder")).unwrap();
        assert_eq!(lasting_path(&program), prefix.join("opt/time-machine-excluder/bin/time-machine-excluder"));

        // An older version left behind is not what opt leads to.
        let older = prefix.join("Cellar/time-machine-excluder/0.0.9/bin/time-machine-excluder");
        fs::create_dir_all(older.parent().unwrap()).unwrap();
        fs::write(&older, "").unwrap();
        assert_eq!(lasting_path(&older), older);
        // Anything else is left as it is.
        let elsewhere = Path::new("/nix/store/abc-time-machine-excluder-0.1.0/bin/time-machine-excluder");
        assert_eq!(lasting_path(elsewhere), elsewhere);
    }

    #[test]
    fn hints_name_the_tool_that_looks_after_the_agent() {
        let t = tempfile::tempdir().unwrap();
        let plain = t.path().join("config.toml");
        fs::write(&plain, "").unwrap();
        let linked = t.path().join("linked.toml");
        std::os::unix::fs::symlink("/nix/store/abc-home-manager-files/.config/time-machine-excluder/config.toml", &linked).unwrap();
        let elsewhere = t.path().join("dotfiles.toml");
        std::os::unix::fs::symlink(&plain, &elsewhere).unwrap();
        let (brewed, built, from_nix) = (
            Path::new("/opt/homebrew/Cellar/time-machine-excluder/0.1.1/bin/time-machine-excluder"),
            Path::new("/Users/me/.local/bin/time-machine-excluder"),
            Path::new("/nix/store/abc-time-machine-excluder-0.1.1/bin/time-machine-excluder"),
        );

        assert_eq!(Keeper::of(built, &plain), Keeper::Itself);
        assert_eq!(Keeper::of(built, &t.path().join("no-config.toml")), Keeper::Itself);
        assert_eq!(Keeper::of(brewed, &plain), Keeper::Homebrew);
        assert_eq!(Keeper::of(Path::new("/usr/local/Cellar/time-machine-excluder/0.1.1/bin/time-machine-excluder"), &plain), Keeper::Homebrew);
        // The module is what links the config into the store. The program alone coming from nix says nothing:
        // `nix profile install` followed by `service install` is the program looking after its own agent.
        assert_eq!(Keeper::of(from_nix, &linked), Keeper::HomeManager);
        assert_eq!(Keeper::of(from_nix, &plain), Keeper::Itself);
        assert_eq!(Keeper::of(built, &elsewhere), Keeper::Itself, "a config linked from a dotfiles folder");

        for keeper in [Keeper::Itself, Keeper::Homebrew, Keeper::HomeManager] {
            let hints = [keeper.start(), keeper.reload(), keeper.restart(), keeper.stop()];
            let names_its_own_service_command = hints.iter().any(|hint| hint.contains("time-machine-excluder service"));
            assert_eq!(names_its_own_service_command, keeper == Keeper::Itself, "{keeper:?}: {hints:?}");
        }
        assert!(Keeper::Homebrew.restart().starts_with("brew services restart"));
    }

    #[test]
    fn plist_is_well_formed() {
        let t = tempfile::tempdir().unwrap();
        let file = t.path().join("agent.plist");
        fs::write(
            &file,
            plist(Path::new("/opt/bin/time-machine-excluder"), Some(Path::new("/Users/a&b/<c>.toml")), Path::new("/tmp/time-machine-excluder.log")),
        )
        .unwrap();
        let out = Command::new("/usr/bin/plutil").arg("-lint").arg(&file).output().unwrap();
        assert!(out.status.success(), "{}", String::from_utf8_lossy(&out.stdout));
    }
}
