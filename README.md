# time-machine-excluder

Keeps dependency and build directories (`node_modules`, `target`, `.venv`, `.next`, …) out of Time Machine backups on macOS. A successor in spirit to [asimov](https://github.com/AsimovMac/asimov):

- **Event-driven.** A background agent excludes a directory moments after it appears, not once a day.
- **Stateless.** An exclusion is an extended attribute on the directory itself. There is no database.
- **Git-aware.** Rules apply inside git repositories, and a directory holding tracked files (a committed `vendor/`) is never excluded. Start tracking files in an excluded directory and it is put back.

Status: early, and not yet verified against a real Time Machine backup. See [Limitations](#limitations).

## Setup

[SETUP.md](SETUP.md) is the complete procedure, written so that an AI assistant can carry it out: hand one the link to this repository and ask it to set the tool up.

By hand, with Homebrew and projects in `~/code`:

```sh
brew install nakanoasaservice/tap/time-machine-excluder
time-machine-excluder scan --dry-run ~/code   # what would be excluded; changes nothing
```

If that looks right, put `roots = ["~/code"]` into `~/.config/time-machine-excluder/config.toml`, then:

```sh
time-machine-excluder scan                    # exclude it
brew services start time-machine-excluder     # and keep doing so
```

Without `roots` the whole home directory is covered, [permission dialogs](#the-background-agent) included.

Without Homebrew: the release binary (SETUP.md, step 2) or `cargo build --release`, then `time-machine-excluder service install` in place of `brew services`. To try it with Nix: `nix run github:nakanoasaservice/time-machine-excluder -- scan --dry-run ~/code`.

With Home Manager, the flake's module (`homeManagerModules.default`, option `services.time-machine-excluder`) installs the program, writes the config and runs the agent: see [SETUP.md](SETUP.md#with-home-manager).

## How it decides

A directory is a candidate when:

| Signal | Example | Where |
| --- | --- | --- |
| **Rule**: its name matches and a sentinel file sits beside it | `node_modules` next to `package.json` | under the roots, inside git repositories |
| **CACHEDIR.TAG**: it contains a valid [cache tag](https://bford.info/cachedir/) | `.mypy_cache`, uv's `.venv` | anywhere under the roots |
| **Cache path**: it is listed under `[caches]` | `~/.npm/_cacache` | wherever the path is |

A candidate stays in the backup when it:

- was put back with `undo`, or matches a `keep` pattern;
- matches a rule outside any git repository (`repos_only`), where a `node_modules` is usually part of an installed tool, not of a project;
- holds files git tracks (`keep_tracked`), or git cannot be asked.

Otherwise it is excluded through `NSURLIsExcludedFromBackupKey`, which needs no root.

These decisions are revisited. A directory the program excluded on its own judgement is put back once it holds tracked files (within seconds of the `git add`, by the agent) or once a `keep` pattern covers it, and excluded again when neither holds. What you excluded by hand (`exclude`) and what other tools excluded is left alone.

`time-machine-excluder rules` prints the rule table (about 50 rules across JavaScript, Python, Rust, Go, JVM, .NET, Swift and others).

## Commands

| Command | What it does |
| --- | --- |
| `scan [DIR…] [-n] [-v]` | One pass over the configured roots, or the given directories. |
| `watch [-n]` | Stay running: scan, then react to filesystem events. |
| `why DIR` | Explain the decision about one directory. |
| `list [--mine] [--sizes]` | List excluded directories. |
| `exclude DIR… [-n]` | Exclude by hand, whatever the rules say. |
| `undo DIR…` | Put a directory back and mark it to stay. |
| `undo --all [-n]` | Remove every exclusion and keep mark the program has set. |
| `rules` | Show the active rules. |
| `service install\|uninstall\|status` | Manage the background agent. |
| `doctor` | Check config, folder access, the exclusion API, git and the agent. |

`-n` is `--dry-run`. `--json` makes every command but `watch` print its result as JSON on standard output; messages go to standard error. Exit status: `0` success, `1` something could not be excluded or `doctor` found a problem, `2` usage or config error.

## Configuration

Optional: `~/.config/time-machine-excluder/config.toml` (or `--config FILE`). [`config.example.toml`](config.example.toml) has every key with its default. Unknown keys are errors.

```toml
roots = ["~/code", "/Volumes/Work"]      # default: ["~"]
skip  = ["~/Downloads"]                  # never entered
keep  = ["~/code/legacy", "**/fixtures/node_modules"]

[caches]
builtin = true                           # ~/.cache, ~/.npm/_cacache, ~/.cargo/registry, …; off by default

[[rules.extra]]
dir = "generated"
sentinels = ["codegen.yml"]
```

The agent takes up a changed config within a second or so. A config with a mistake in it is reported in the log and ignored.

`~/Library`, `~/.Trash`, `~/Music`, `~/Pictures` and `~/Movies` are never entered, unless a root lies inside one.

## The background agent

A per-user LaunchAgent, `time-machine-excluder.agent`, running `time-machine-excluder watch` at low priority. `service install`, `brew services` and the Home Manager module all set up this same agent; `service status` shows its state and log.

It scans once at start, reacts when a matching directory, a sentinel file or a `.git` appears, asks git again when a repository's index changes, and rescans everything once a day. Idle, it uses no CPU and about 10 MB of memory.

**Permission dialogs.** If the roots include Desktop, Documents or Downloads, macOS asks once per folder whether the agent may read it. A folder you decline is left alone. The program is not signed, so macOS asks again after every upgrade.

With `service install`, the agent runs the binary from the path it was installed at: put it somewhere permanent first. After `brew upgrade`, run `brew services restart time-machine-excluder`.

## Undoing everything

```sh
time-machine-excluder service uninstall    # or: brew services stop time-machine-excluder
time-machine-excluder undo --all           # only what the program itself excluded
```

`list` and `undo --all` look under the configured `roots`: undo before taking a folder out of them.

## Limitations

- Existing backups do not shrink; only future ones are affected.
- Local APFS snapshots ignore exclusions.
- Exclusions are confirmed with `tmutil isexcluded`, not yet by inspecting a completed backup.
- If a just-excluded directory is replaced by another at the same path within milliseconds, macOS excludes the new one too, and `undo --all` does not know it.
- Spotlight and iCloud Drive are out of scope.

## License

Building and testing: [AGENTS.md](AGENTS.md).

[MIT](LICENSE). The rule table started from asimov's `sentinels.tsv` (Copyright 2017-2026 Steve Grunwell, same license).
