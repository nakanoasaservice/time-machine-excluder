//! time-machine-excluder keeps dependency and build directories out of Time Machine backups.

mod config;
mod doctor;
mod engine;
mod exclusion;
mod git;
mod rules;
mod scan;
mod service;
mod watch;

use std::path::{Path, PathBuf};
use std::process::ExitCode;

use anyhow::{Context, Result, bail};
use clap::{Parser, Subcommand};
use serde::Serialize;

use config::Config;
use engine::{Action, Engine, KeepWhy, Reason, Record, Verdict};
use git::{Git, Tracking};

#[derive(Parser)]
#[command(
    name = "time-machine-excluder",
    version,
    about = "Keeps dependency and build directories out of Time Machine backups",
    after_help = "Start with `doctor` when something seems wrong, `why DIR` for one directory, `scan -n` to see what a scan would change.\n\
                  With --json, every command but `watch` prints its result as JSON on standard output, and its messages on standard error."
)]
struct Cli {
    /// Read this config file instead of ~/.config/time-machine-excluder/config.toml
    #[arg(long, global = true, env = "TIME_MACHINE_EXCLUDER_CONFIG", value_name = "FILE")]
    config: Option<PathBuf>,
    /// Print the result as JSON on standard output (messages go to standard error)
    #[arg(long, global = true)]
    json: bool,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Find dependency and cache directories and exclude them from Time Machine
    Scan {
        /// Directories to scan instead of the configured roots
        paths: Vec<PathBuf>,
        /// Show what would be excluded without changing anything
        #[arg(short = 'n', long)]
        dry_run: bool,
        /// Also list directories that were already excluded
        #[arg(short, long)]
        verbose: bool,
    },
    /// Stay running and exclude new directories the moment they appear
    Watch {
        /// Hours between full safety-net scans
        #[arg(long, default_value_t = 24, value_name = "N")]
        rescan_hours: u64,
        /// Log what would be excluded without changing anything
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// Explain what time-machine-excluder makes of one directory
    Why { path: PathBuf },
    /// List the directories that are excluded from Time Machine
    List {
        /// Only exclusions set by time-machine-excluder
        #[arg(long)]
        mine: bool,
        /// Measure how much disk space each one holds
        #[arg(long)]
        sizes: bool,
    },
    /// Exclude directories by hand, whatever the rules say
    Exclude {
        #[arg(required = true)]
        paths: Vec<PathBuf>,
        /// Show what would be excluded without changing anything
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// Put directories back into the backup and keep them there
    Undo {
        #[arg(required_unless_present = "all")]
        paths: Vec<PathBuf>,
        /// Remove every exclusion and keep mark time-machine-excluder has set
        #[arg(long, conflicts_with = "paths")]
        all: bool,
        #[arg(short = 'n', long)]
        dry_run: bool,
    },
    /// Show the active rules
    Rules,
    /// Install, remove or inspect the background agent
    Service {
        #[command(subcommand)]
        action: service::Action,
    },
    /// Check that everything time-machine-excluder depends on is working
    Doctor,
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    match run(cli) {
        Ok(code) => code,
        Err(err) => {
            eprintln!("time-machine-excluder: {err:#}");
            ExitCode::from(2)
        }
    }
}

fn run(cli: Cli) -> Result<ExitCode> {
    let load = || Config::load(cli.config.as_deref()).map(Engine::new);
    let json = cli.json;
    match cli.command {
        Cmd::Scan { paths, dry_run, verbose } => cmd_scan(&load()?, &paths, dry_run, verbose, json),
        Cmd::Watch { .. } if json => bail!("watch keeps running and writes a log; --json does not apply to it"),
        Cmd::Watch { rescan_hours, dry_run } => watch::run(load()?, cli.config.as_deref(), rescan_hours, dry_run).map(|()| ExitCode::SUCCESS),
        Cmd::Why { path } => cmd_why(&load()?, &path, json),
        Cmd::List { mine, sizes } => cmd_list(&load()?, mine, sizes, json),
        Cmd::Exclude { paths, dry_run } => cmd_exclude(&load()?, &paths, dry_run, json),
        Cmd::Undo { paths, all, dry_run } => cmd_undo(&load()?, &paths, all, dry_run, json),
        Cmd::Rules => cmd_rules(&load()?, json),
        Cmd::Service { action } => service::run(action, cli.config.as_deref(), json),
        Cmd::Doctor => doctor::run(cli.config.as_deref(), json),
    }
}

/// The result of a command, for `--json`.
pub fn print_json(value: &impl Serialize) -> Result<()> {
    println!("{}", serde_json::to_string_pretty(value)?);
    Ok(())
}

fn exit_status(failed: bool) -> ExitCode {
    if failed { ExitCode::FAILURE } else { ExitCode::SUCCESS }
}

/// An existing directory given on the command line, as a canonical path.
fn directory_arg(path: &Path) -> Result<PathBuf> {
    let canonical = std::fs::canonicalize(path).with_context(|| format!("{}", path.display()))?;
    if !canonical.is_dir() {
        bail!("{} is not a directory", path.display());
    }
    Ok(canonical)
}

fn warn_roots(cfg: &Config) {
    for missing in &cfg.missing_roots {
        eprintln!("time-machine-excluder: root {} does not exist, skipping it", cfg.display(missing));
    }
}

fn print_unreadable(cfg: &Config, unreadable: &[PathBuf]) {
    if unreadable.is_empty() {
        return;
    }
    eprintln!("\n{} director{} could not be read (macOS privacy protection?):", unreadable.len(), if unreadable.len() == 1 { "y" } else { "ies" });
    for path in unreadable.iter().take(8) {
        eprintln!("  {}", cfg.display(path));
    }
    if unreadable.len() > 8 {
        eprintln!("  ... and {} more", unreadable.len() - 8);
    }
    eprintln!("Run `time-machine-excluder doctor` for how to grant access.");
}

fn print_record(cfg: &Config, rec: &Record) {
    let detail = rec.detail.as_deref().map(|d| format!("  [{d}]")).unwrap_or_default();
    println!("{:<17}{}{detail}", rec.action.label(), cfg.display(&rec.path));
}

/// Outcomes that are only worth a line with `--verbose`.
fn quiet(action: Action) -> bool {
    matches!(action, Action::AlreadyExcluded | Action::Covered | Action::OutsideRepo)
}

fn cmd_scan(engine: &Engine, paths: &[PathBuf], dry_run: bool, verbose: bool, json: bool) -> Result<ExitCode> {
    let cfg = &engine.cfg;
    let explicit: Vec<PathBuf> = paths.iter().map(|p| directory_arg(p)).collect::<Result<_>>()?;
    let roots = if explicit.is_empty() {
        warn_roots(cfg);
        if cfg.roots.is_empty() {
            bail!("none of the configured roots exist");
        }
        cfg.roots.clone()
    } else {
        explicit
    };
    let report = scan::scan(engine, &roots, paths.is_empty(), dry_run);
    let failed = report.count(Action::Failed);

    if json {
        #[derive(Serialize)]
        struct Out<'a> {
            dry_run: bool,
            directories_seen: usize,
            seconds: f64,
            records: &'a [Record],
            unreadable: &'a [PathBuf],
        }
        print_json(&Out {
            dry_run,
            directories_seen: report.dirs,
            seconds: report.elapsed.as_secs_f64(),
            records: &report.records,
            unreadable: &report.unreadable,
        })?;
    } else {
        for rec in &report.records {
            if verbose || !quiet(rec.action) {
                print_record(cfg, rec);
            }
        }
        let changed = report.count(if dry_run { Action::WouldExclude } else { Action::Excluded });
        // Only worth a mention when it happened.
        let lifted = match report.count(if dry_run { Action::WouldInclude } else { Action::Included }) {
            0 => String::new(),
            n => format!("{n} {}, ", if dry_run { "would be put back into the backup" } else { "put back into the backup" }),
        };
        println!(
            "{}{changed} {}, {lifted}{} already excluded, {} kept, {failed} failed ({} directories in {:.2}s)",
            if report.records.iter().any(|r| verbose || !quiet(r.action)) { "\n" } else { "" },
            if dry_run { "would be excluded" } else { "excluded" },
            report.count(Action::AlreadyExcluded),
            report.count(Action::Kept),
            report.dirs,
            report.elapsed.as_secs_f64(),
        );
        let outside = report.count(Action::OutsideRepo);
        if outside > 0 && !verbose {
            println!("{outside} matching director{} outside git repositories left alone (-v lists them).", if outside == 1 { "y" } else { "ies" });
        }
        print_unreadable(cfg, &report.unreadable);
    }
    Ok(exit_status(failed > 0))
}

#[derive(Serialize)]
struct Why {
    path: PathBuf,
    excluded: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    excluded_by: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    covered_by: Option<PathBuf>,
    #[serde(skip_serializing_if = "Option::is_none")]
    matches: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    keep: Option<String>,
    git: String,
    verdict: String,
}

fn cmd_why(engine: &Engine, path: &Path, json: bool) -> Result<ExitCode> {
    let cfg = &engine.cfg;
    let path = directory_arg(path)?;
    let excluded = exclusion::is_excluded(&path);
    let managed = exclusion::managed_by(&path);
    let covered_by = exclusion::excluded_ancestor(&path).map(Path::to_path_buf);
    let reason = engine.classify(&path);
    let keep = if exclusion::has_keep_marker(&path) {
        Some("marked to keep by `time-machine-excluder undo`".to_string())
    } else if cfg.keeps_deep(&path) {
        Some("matches a keep pattern in the config".to_string())
    } else {
        None
    };
    let git = match (Git::work_tree_of(&path), engine.git.tracking(&path)) {
        (None, _) => "not inside a git repository".to_string(),
        (Some(_), _) if !cfg.keep_tracked => "inside a git repository (keep_tracked is off, so tracked files are not checked)".to_string(),
        (Some(_), Tracking::Tracked) => "contains files tracked by git".to_string(),
        (Some(_), Tracking::Untracked) => "inside a git repository; nothing in here is tracked".to_string(),
        (Some(_), Tracking::Unknown(e)) => format!("inside a git repository, but git could not be asked: {e}"),
        (Some(_), Tracking::Busy) => "inside a git repository that is in the middle of an operation (its index is locked)".to_string(),
        (Some(_), Tracking::NotARepo) => "not inside a git repository".to_string(),
    };
    let verdict = match engine.verdict(&path, true) {
        Verdict::NoMatch => "left alone: it does not look like a dependency or cache directory".to_string(),
        Verdict::Covered(by) => format!("nothing to do: {} above it is excluded, and that covers everything inside", cfg.display(&by)),
        Verdict::AlreadyExcluded { .. } => "nothing to do: already excluded".to_string(),
        Verdict::Kept { why, .. } => format!("kept in the backup: {}", why.describe()),
        Verdict::Exclude { .. } => "will be excluded by the next `time-machine-excluder scan` (or right away by `time-machine-excluder watch`)".to_string(),
        Verdict::Lift { why: KeepWhy::Pattern, .. } => {
            "will be put back into the backup by the next `time-machine-excluder scan`: a keep pattern in the config covers it now".to_string()
        }
        Verdict::Lift { .. } => {
            "will be put back into the backup by the next `time-machine-excluder scan` (or within seconds by `time-machine-excluder watch`): it holds files tracked by git now".to_string()
        }
    };
    let why = Why {
        path: path.clone(),
        excluded,
        excluded_by: excluded
            .then(|| managed.clone().map(|m| format!("time-machine-excluder ({m})")).unwrap_or_else(|| "something other than time-machine-excluder".into())),
        covered_by,
        matches: reason.as_ref().map(Reason::describe),
        keep,
        git,
        verdict,
    };

    if json {
        print_json(&why)?;
        return Ok(ExitCode::SUCCESS);
    }
    println!("{}\n", cfg.display(&why.path));
    let status = match (&why.excluded_by, &why.covered_by) {
        (Some(by), _) => format!("excluded, set by {by}"),
        (None, Some(by)) => format!("not marked itself, but inside excluded {}", cfg.display(by)),
        (None, None) => "included in backups".to_string(),
    };
    println!("  Time Machine  {status}");
    println!("  Looks like    {}", why.matches.as_deref().unwrap_or("nothing time-machine-excluder knows"));
    println!("  Keep          {}", why.keep.as_deref().unwrap_or("no keep mark or pattern applies"));
    println!("  Git           {}", why.git);
    println!("  Verdict       {}", why.verdict);
    Ok(ExitCode::SUCCESS)
}

fn cmd_list(engine: &Engine, mine: bool, sizes: bool, json: bool) -> Result<ExitCode> {
    let cfg = &engine.cfg;
    warn_roots(cfg);
    let mut fp = scan::footprint(engine, &cfg.roots);
    if mine {
        fp.excluded.retain(|l| l.managed.is_some());
    }
    if sizes {
        scan::measure(&mut fp.excluded);
    }
    if json {
        print_json(&fp.excluded)?;
        print_unreadable(cfg, &fp.unreadable);
        return Ok(ExitCode::SUCCESS);
    }
    for item in &fp.excluded {
        let size = item.bytes.map(|b| format!("{:>9}  ", scan::human_size(b))).unwrap_or_default();
        let origin = match (&item.managed, &item.matches) {
            (Some(m), _) => m.clone(),
            (None, Some(m)) => format!("{m}, not set by time-machine-excluder"),
            (None, None) => "not set by time-machine-excluder".to_string(),
        };
        println!("{size}{}  [{origin}]", cfg.display(&item.path));
    }
    let total = fp.excluded.iter().filter_map(|l| l.bytes).sum::<u64>();
    let ours = fp.excluded.iter().filter(|l| l.managed.is_some()).count();
    print!(
        "{}{} excluded director{}, {ours} set by time-machine-excluder",
        if fp.excluded.is_empty() { "" } else { "\n" },
        fp.excluded.len(),
        if fp.excluded.len() == 1 { "y" } else { "ies" }
    );
    if sizes {
        print!(", {} kept out of backups", scan::human_size(total));
    }
    println!();
    if !fp.keep_marked.is_empty() {
        println!(
            "{} director{} marked to keep (`time-machine-excluder undo`).",
            fp.keep_marked.len(),
            if fp.keep_marked.len() == 1 { "y is" } else { "ies are" }
        );
    }
    print_unreadable(cfg, &fp.unreadable);
    Ok(ExitCode::SUCCESS)
}

/// What `exclude` and `undo` did, for `--json`.
#[derive(Serialize)]
struct Changes<'a> {
    dry_run: bool,
    records: &'a [Record],
}

/// One line per directory, or JSON; failure if any directory failed.
fn print_changes(cfg: &Config, records: &[Record], dry_run: bool, json: bool) -> Result<ExitCode> {
    if json {
        print_json(&Changes { dry_run, records })?;
    } else {
        for rec in records {
            print_record(cfg, rec);
        }
    }
    Ok(exit_status(records.iter().any(|r| r.action == Action::Failed)))
}

fn cmd_exclude(engine: &Engine, paths: &[PathBuf], dry_run: bool, json: bool) -> Result<ExitCode> {
    let paths: Vec<PathBuf> = paths.iter().map(|p| directory_arg(p)).collect::<Result<_>>()?;
    let records: Vec<Record> = paths
        .into_iter()
        .map(|path| {
            if !dry_run && let Err(e) = exclusion::set_keep_marker(&path, false) {
                return Record { path, action: Action::Failed, reason: None, detail: Some(e.to_string()) };
            }
            let verdict = match engine.verdict(&path, true) {
                v @ (Verdict::Covered(_) | Verdict::AlreadyExcluded { .. }) => v,
                _ => Verdict::Exclude { reason: Reason::Manual },
            };
            engine.apply(&path, verdict, dry_run)
        })
        .collect();
    print_changes(&engine.cfg, &records, dry_run, json)
}

fn cmd_undo(engine: &Engine, paths: &[PathBuf], all: bool, dry_run: bool, json: bool) -> Result<ExitCode> {
    let cfg = &engine.cfg;
    let done = if dry_run { Action::WouldInclude } else { Action::Included };
    let include = |path: &Path, keep: bool, detail: Option<String>| {
        let mut rec = Record { path: path.to_path_buf(), action: done, reason: None, detail };
        if !dry_run {
            // Mark first: a running agent reacts to the attribute change at once
            // and must already see the mark, or it would exclude the directory again.
            let result = exclusion::set_keep_marker(path, keep).map_err(anyhow::Error::from).and_then(|()| exclusion::include(path));
            if let Err(e) = result {
                rec.action = Action::Failed;
                rec.detail = Some(e.to_string());
            }
        }
        rec
    };

    if all {
        warn_roots(cfg);
        if !dry_run && service::is_watching(&cfg.path) {
            bail!("the background agent is running and would exclude everything again; {} first", service::Keeper::here().stop());
        }
        let fp = scan::footprint(engine, &cfg.roots);
        let mine: Vec<_> = fp.excluded.iter().filter(|l| l.managed.is_some()).collect();
        let records: Vec<Record> = mine
            .iter()
            .map(|item| include(&item.path, false, item.managed.clone()))
            .chain(fp.keep_marked.iter().map(|path| include(path, false, Some("keep mark removed".into()))))
            .collect();
        let status = print_changes(cfg, &records, dry_run, json)?;
        if !json {
            println!(
                "\n{} exclusion{} and {} keep mark{} {}.",
                mine.len(),
                plural(mine.len()),
                fp.keep_marked.len(),
                plural(fp.keep_marked.len()),
                if dry_run { "would be removed" } else { "removed" }
            );
        }
        return Ok(status);
    }

    let paths: Vec<PathBuf> = paths.iter().map(|p| directory_arg(p)).collect::<Result<_>>()?;
    let records: Vec<Record> = paths
        .into_iter()
        .map(|path| {
            if !exclusion::is_excluded(&path) {
                let detail = exclusion::excluded_ancestor(&path).map(|by| format!("inside {}, undo that instead", cfg.display(by)));
                return Record { path, action: Action::NotExcluded, reason: None, detail };
            }
            // Without a mark the next scan would exclude a matching directory again.
            let matches = engine.classify(&path).is_some();
            include(&path, matches, matches.then(|| "marked to keep; `time-machine-excluder exclude` reverses this".into()))
        })
        .collect();
    print_changes(cfg, &records, dry_run, json)
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

fn cmd_rules(engine: &Engine, json: bool) -> Result<ExitCode> {
    let cfg = &engine.cfg;
    let rules = cfg.rules.describe();
    if json {
        #[derive(Serialize)]
        struct Rule<'a> {
            id: &'a str,
            dir: &'a str,
            sentinels: &'a [String],
        }
        #[derive(Serialize)]
        struct Out<'a> {
            rules: Vec<Rule<'a>>,
            caches: &'a [PathBuf],
            keep: &'a [String],
            repos_only: bool,
            keep_tracked: bool,
        }
        let rules = rules.iter().map(|(id, dir, sentinels)| Rule { id, dir, sentinels }).collect();
        print_json(&Out { rules, caches: &cfg.caches, keep: &cfg.keep_patterns, repos_only: cfg.repos_only, keep_tracked: cfg.keep_tracked })?;
        return Ok(ExitCode::SUCCESS);
    }
    let width = rules.iter().map(|(id, ..)| id.len()).max().unwrap_or(0);
    println!("A directory is excluded when its name matches and one of the sentinel files sits beside it.\n");
    for (id, _dir, sentinels) in &rules {
        println!("  {id:<width$}  {}", sentinels.join(", "));
    }
    println!("\nAlso excluded: any directory containing a valid {} file.", rules::CACHEDIR_TAG);
    if !cfg.caches.is_empty() {
        println!("\nCache paths excluded outright ([caches]):");
        for cache in &cfg.caches {
            println!("  {}", cfg.display(cache));
        }
    }
    if !cfg.keep_patterns.is_empty() {
        println!("\nNever excluded (keep): {}", cfg.keep_patterns.join(", "));
    }
    println!("\nRules apply {}.", if cfg.repos_only { "only inside git repositories (repos_only)" } else { "everywhere, inside or outside git repositories" });
    println!(
        "Directories containing git-tracked files are {}.",
        if cfg.keep_tracked { "always kept (keep_tracked)" } else { "not protected (keep_tracked is off)" }
    );
    Ok(ExitCode::SUCCESS)
}
