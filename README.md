# daneel

Keeps dependency and build directories (`node_modules`, `target`, `.venv`, `.next`, …) out of Time Machine backups on macOS.

It is a successor in spirit to [asimov](https://github.com/AsimovMac/asimov), built around three ideas:

- **Event-driven.** A background agent listens to FSEvents and excludes a directory moments after it is created, instead of once a day. Time Machine backs up hourly, so a daily scan lets every new `node_modules` into at least one backup.
- **Stateless.** An exclusion is an extended attribute on the directory itself. daneel keeps no cache or database: every run reads the truth from the filesystem, and a full pass over a home directory takes a fraction of a second.
- **Git-aware.** A file name is only a guess. daneel acts inside git repositories, and never excludes a directory that contains files git is tracking (a committed `vendor/` or `dist/` stays in your backup).

Status: early. The core is tested, but it has not yet been run against a real Time Machine destination by its author. See [Limitations](#limitations).

## Quick start

```sh
daneel scan --dry-run     # show what would be excluded; changes nothing
daneel scan               # exclude it
daneel service install    # keep doing it automatically from now on
```

`daneel why <dir>` explains any decision, and `daneel undo` reverses one.

## How a directory gets excluded

A directory is a candidate when one of these holds:

| Signal | Example | Applies |
| --- | --- | --- |
| **Rule**: the name matches and a sentinel file sits beside it | `node_modules` next to `package.json` | inside git repositories |
| **CACHEDIR.TAG**: the directory contains a valid [cache tag](https://bford.info/cachedir/) | `.mypy_cache`, `.ruff_cache`, uv's `.venv` | anywhere |
| **Cache path**: listed under `[caches]` in the config | `~/.npm/_cacache` | anywhere |

A candidate is then **kept in the backup** when any of these holds:

- it is marked to keep (`daneel undo`) or matches a `keep` pattern in the config;
- it is matched by a rule but is not inside a git repository (`repos_only`, on by default);
- it contains files tracked by git (`keep_tracked`, on by default), or git cannot be asked.

Otherwise daneel sets the exclusion through the documented `NSURLIsExcludedFromBackupKey` resource property, the same call Cargo makes for `target/`. That needs no root, follows the directory when it is moved, and disappears when the directory is deleted.

Why rules only apply inside repositories: outside of one, a `node_modules` next to a `package.json` is usually part of an installed tool (an editor extension, a bundled runtime), not a project you can rebuild with one command. A cache that tags itself with `CACHEDIR.TAG` has said so explicitly, so that counts everywhere.

`daneel rules` prints the active rule table (about 50 rules covering JavaScript, Python, Rust, Go, JVM, .NET, Swift, Dart, Elixir, Terraform and more).

## Commands

| Command | What it does |
| --- | --- |
| `scan [DIR…] [-n] [-v] [--json]` | One pass over the configured roots (or the given directories). |
| `watch [-n]` | Stay running: full scan first, then react to filesystem events. |
| `why DIR [--json]` | Explain what daneel makes of one directory. |
| `list [--mine] [--sizes] [--json]` | List excluded directories, optionally with disk usage. |
| `exclude DIR…` | Exclude by hand, whatever the rules say. |
| `undo DIR…` | Put a directory back into the backup and mark it so it stays there. |
| `undo --all [-n]` | Remove every exclusion and keep mark daneel has set. |
| `rules` | Show the active rules and policy. |
| `service install\|uninstall\|status` | Manage the background agent (a per-user LaunchAgent). |
| `doctor` | Check config, folder access, the exclusion API, git and the agent. |

`-n` / `--dry-run` never writes anything. Exit status is `0` on success, `1` when something could not be excluded or `doctor` found a problem, `2` on usage or config errors.

## Configuration

Optional. `~/.config/daneel/config.toml` (or `--config FILE`, or `$DANEEL_CONFIG`); see [`config.example.toml`](config.example.toml).

```toml
roots = ["~/code", "/Volumes/Work"]     # default: ["~"]
skip  = ["~/Movies"]                     # never entered (~/Library and ~/.Trash always are)
keep  = ["~/code/legacy", "**/fixtures/node_modules"]

repos_only   = true    # rules apply only inside git repositories
keep_tracked = true    # never exclude a directory holding git-tracked files

[caches]
builtin = true                           # ~/.cache, ~/.npm/_cacache, ~/.cargo/registry, ...
paths   = ["~/my-build-cache"]

[rules]
disable = ["ruby/vendor"]

[[rules.extra]]
dir = "generated"
sentinels = ["codegen.yml"]
```

Unknown keys and unknown rule ids are errors, not silently ignored.

## The background agent

`daneel service install` writes `~/Library/LaunchAgents/daneel.agent.plist` and starts `daneel watch` at low priority. It logs to `~/Library/Logs/daneel.log`. The agent:

1. starts listening for events, then runs one full scan;
2. reacts when a rule-named directory, a sentinel file, a `CACHEDIR.TAG` or a `.git` appears;
3. rescans a subtree when FSEvents reports dropped events, and everything once a day as a safety net.

macOS keeps background programs out of Desktop, Documents and Downloads. If you keep projects there, grant the daneel binary Full Disk Access (System Settings › Privacy & Security). The agent's log names every folder it could not read; `daneel doctor` checks the same from your terminal.

Install the binary somewhere permanent before `service install`: the agent runs the exact path it was installed from.

## Undoing everything

```sh
daneel service uninstall
daneel undo --all        # removes only exclusions daneel set; others are left alone
```

daneel leaves nothing else behind: no cache, no state files.

## Limitations

- **Existing backups do not shrink.** An exclusion only affects future backups.
- **Local APFS snapshots ignore exclusions.** They capture the whole volume; no tool can change that.
- **Not yet verified against a real backup.** Exclusions are confirmed with `tmutil isexcluded`, not by inspecting a completed Time Machine backup.
- **Background access to protected folders is untested.** The Full Disk Access path described above follows how macOS treats launchd agents, but has not been exercised end to end.
- **Unsigned binary.** Without a Developer ID signature, macOS may ask for Full Disk Access again after an upgrade.
- **Spotlight and iCloud Drive are out of scope** for now.

## Building

```sh
nix develop            # or any recent Rust toolchain (edition 2024)
cargo test
cargo build --release
```

The tests set real extended attributes in temporary directories and run the watcher against real FSEvents; they need macOS and `git`.

## Credits

The built-in rule table started from asimov's `sentinels.tsv` (MIT License, © Steve Grunwell and the Asimov contributors). The name is a nod to it: R. Daneel Olivaw is the robot in Asimov's novels who quietly looks after things in the background.
