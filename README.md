# time-machine-excluder

Keeps dependency and build directories (`node_modules`, `target`, `.venv`, `.next`, …) out of Time Machine backups on macOS.

It is a successor in spirit to [asimov](https://github.com/AsimovMac/asimov), built around three ideas:

- **Event-driven.** A background agent listens to FSEvents and excludes a directory moments after it is created, instead of once a day. Time Machine backs up hourly, so a daily scan lets every new `node_modules` into at least one backup.
- **Stateless.** An exclusion is an extended attribute on the directory itself. time-machine-excluder keeps no cache or database: every run reads the truth from the filesystem, and a full pass over a home directory takes a fraction of a second.
- **Git-aware.** A file name is only a guess. time-machine-excluder acts inside git repositories, and never excludes a directory that contains files git is tracking (a committed `vendor/` or `dist/` stays in your backup). If you start tracking files in a directory it excluded earlier, it puts that directory back.

Status: early. The core is tested, but it has not yet been run against a real Time Machine destination by its author. See [Limitations](#limitations).

## Setup

[SETUP.md](SETUP.md) is the complete procedure: installing, choosing the folders to cover, a dry run, starting the background agent and checking that it all works. It is written so that an AI assistant can carry it out from start to finish; handing one the link to this repository and asking it to set the tool up is enough.

In short, for someone at the keyboard, with Homebrew and projects in `~/code`:

```sh
brew install nakanoasaservice/tap/time-machine-excluder
time-machine-excluder scan --dry-run ~/code   # show what would be excluded there; changes nothing
```

If that looks right, say where your projects live in `~/.config/time-machine-excluder/config.toml` (a new file, or the `roots` line of the one you have; without it the whole home directory is covered):

```toml
roots = ["~/code"]
```

```sh
time-machine-excluder scan                    # exclude what the dry run showed
brew services start time-machine-excluder     # keep doing it automatically from now on
```

`time-machine-excluder why <dir>` explains any decision, and `time-machine-excluder undo` reverses one.

Naming your project folders is optional, but worth it: scans get cheaper, and macOS has no reason to show the permission dialogs it puts up when a background program reads Desktop, Documents or Downloads (see [Configuration](#configuration)). Other ways to install are under [Installing](#installing).

## Installing

With [Nix](https://nixos.org) and flakes:

```sh
nix run github:nakanoasaservice/time-machine-excluder -- scan --dry-run   # try it without installing
nix profile install github:nakanoasaservice/time-machine-excluder
```

With [Homebrew](https://brew.sh):

```sh
brew install nakanoasaservice/tap/time-machine-excluder
```

Or build it with Cargo (see [Building](#building)) and put the binary somewhere permanent.

Under Homebrew, `brew services start time-machine-excluder` runs the same background agent as `time-machine-excluder service install`, under the same name (`time-machine-excluder.agent`), so there is only ever one. Started that way it logs to `$(brew --prefix)/var/log/time-machine-excluder.log`; `time-machine-excluder service status` shows the right log either way. After `brew upgrade`, `brew services restart time-machine-excluder` puts the new version to work.

### Home Manager

The flake comes with a [Home Manager](https://github.com/nix-community/home-manager) module that installs the program, writes its config and runs the background agent:

```nix
# flake.nix
inputs.time-machine-excluder = {
  url = "github:nakanoasaservice/time-machine-excluder";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

```nix
# in your Home Manager configuration
{
  imports = [ inputs.time-machine-excluder.homeManagerModules.default ];

  services.time-machine-excluder = {
    enable = true;
    settings = {
      roots = [ "~/code" ];
      keep = [ "~/code/legacy" ];
    };
  };
}
```

`settings` takes the keys described under [Configuration](#configuration) and becomes `~/.config/time-machine-excluder/config.toml`. The program checks the file while the configuration is being built, so a mistake in it stops the build rather than the agent. The agent is the one `time-machine-excluder service install` would set up (same label, same log), so `service status` and `doctor` work as usual; do not run `service install` yourself, and if you did so earlier, the module takes that agent over. When only `settings` change, the running agent takes up the new file by itself.

Home Manager starts agents through a launcher of its own. With a recent Home Manager the module asks for one named after the program, so that macOS lists the agent as `time-machine-excluder` under Login Items; with an older one it is listed as `sh`.

## How a directory gets excluded

A directory is a candidate when one of these holds:

| Signal | Example | Applies |
| --- | --- | --- |
| **Rule**: the name matches and a sentinel file sits beside it | `node_modules` next to `package.json` | under the roots, inside git repositories |
| **CACHEDIR.TAG**: the directory contains a valid [cache tag](https://bford.info/cachedir/) | `.mypy_cache`, `.ruff_cache`, uv's `.venv` | anywhere under the roots |
| **Cache path**: listed under `[caches]` in the config | `~/.npm/_cacache` | wherever the path is |

A candidate is then **kept in the backup** when any of these holds:

- it is marked to keep (`time-machine-excluder undo`) or matches a `keep` pattern in the config;
- it is matched by a rule but is not inside a git repository (`repos_only`, on by default);
- it contains files tracked by git (`keep_tracked`, on by default), or git cannot be asked. While git is in the middle of an operation (a clone, a checkout) its index says nothing reliable about directories that have just appeared, so the agent waits and looks again.

Otherwise time-machine-excluder sets the exclusion through the documented `NSURLIsExcludedFromBackupKey` resource property, the same call Cargo makes for `target/`. That needs no root, follows the directory when it is moved, and disappears when the directory is deleted.

**Git has the last word, later too.** When a directory time-machine-excluder excluded comes to hold tracked files (a project starts committing its `vendor/`, a `git add .` sweeps up `node_modules`), the exclusion is lifted: by the agent a couple of seconds after git rewrites its index, and by every `time-machine-excluder scan`. When the files are untracked again, so is the reverse. This only ever touches exclusions time-machine-excluder made on its own judgement. One you made with `time-machine-excluder exclude`, a path under `[caches]`, or an exclusion set by another tool stays whatever the directory holds.

**So does `keep`.** A pattern you write after a directory was excluded takes that exclusion back: the next scan lifts it, on the directory the pattern matches and on any below it. Again only time-machine-excluder's own exclusions are touched, and one you made with `time-machine-excluder exclude` stays: naming a directory outranks a pattern.

Why rules only apply inside repositories: outside of one, a `node_modules` next to a `package.json` is usually part of an installed tool (an editor extension, a bundled runtime), not a project you can rebuild with one command. A cache that tags itself with `CACHEDIR.TAG` has said so explicitly, so that counts everywhere.

`time-machine-excluder rules` prints the active rule table (about 50 rules covering JavaScript, Python, Rust, Go, JVM, .NET, Swift, Dart, Elixir, Terraform and more).

## Commands

| Command | What it does |
| --- | --- |
| `scan [DIR…] [-n] [-v] [--json]` | One pass over the configured roots (or the given directories). |
| `watch [-n]` | Stay running: full scan first, then react to filesystem events. |
| `why DIR [--json]` | Explain what time-machine-excluder makes of one directory. |
| `list [--mine] [--sizes] [--json]` | List excluded directories, optionally with disk usage. |
| `exclude DIR…` | Exclude by hand, whatever the rules say. |
| `undo DIR…` | Put a directory back into the backup and mark it so it stays there. |
| `undo --all [-n]` | Remove every exclusion and keep mark time-machine-excluder has set. |
| `rules` | Show the active rules and policy. |
| `service install\|uninstall\|status` | Manage the background agent (a per-user LaunchAgent). |
| `doctor` | Check config, folder access, the exclusion API, git and the agent. |

`-n` / `--dry-run` never writes anything. Exit status is `0` on success, `1` when something could not be excluded or `doctor` found a problem, `2` on usage or config errors.

## Configuration

Optional. `~/.config/time-machine-excluder/config.toml` (or `--config FILE`, or `$TIME_MACHINE_EXCLUDER_CONFIG`). [`config.example.toml`](config.example.toml) lists every key with its default. An example that uses most of them:

```toml
roots = ["~/code", "/Volumes/Work"]     # default: ["~"]
skip  = ["~/Downloads"]                  # never entered, in addition to the built-in list below (default: none)
keep  = ["~/code/legacy", "**/fixtures/node_modules"]    # default: none

repos_only   = true    # rules apply only inside git repositories (the default)
keep_tracked = true    # never exclude a directory holding git-tracked files (the default)

[caches]
builtin = true                           # ~/.cache, ~/.npm/_cacache, ~/.cargo/registry, ... (default: false)
paths   = ["~/my-build-cache"]           # default: none

[rules]
disable = ["ruby/vendor"]

[[rules.extra]]
dir = "generated"
sentinels = ["codegen.yml"]
```

Unknown keys and unknown rule ids are errors, not silently ignored.

The background agent notices when the config file changes and starts over with the new settings a second later. The scan it starts with applies them, which includes lifting the exclusions a new `keep` pattern covers. If the file has a mistake in it, the agent says so in its log and carries on with the settings it had.

If your projects live in a few folders, name them in `roots`. Scans get several times cheaper, and with Desktop, Documents and Downloads out of scope macOS has nothing to ask the background agent about.

Five folders in your home directory are never entered: `~/Library` and `~/.Trash` (busy, and mostly excluded by Time Machine itself), and `~/Music`, `~/Pictures` and `~/Movies` (they hold the Photos, Music and TV libraries, and reading those would make macOS ask for access to your photos and media). Naming a root inside one of them turns that one off.

## The background agent

`time-machine-excluder service install` writes `~/Library/LaunchAgents/time-machine-excluder.agent.plist` and starts `time-machine-excluder watch` at low priority. It logs to `~/Library/Logs/time-machine-excluder.log`. The agent:

1. starts listening for events, then runs one full scan;
2. reacts when a rule-named directory, a sentinel file, a `CACHEDIR.TAG` or a `.git` appears;
3. asks git again about a repository's directories when its index changes (see [above](#how-a-directory-gets-excluded));
4. rescans when FSEvents reports dropped events, and everything once a day as a safety net;
5. starts over when its config file changes (see [Configuration](#configuration)).

**What it costs.** Measured under launchd on a 10-core Apple Silicon Mac watching a whole home directory (16,000 directories outside `~/Library`): no CPU at all while nothing changes, about 10 MB of memory, and 0.03 s of CPU for an `npm install` of 11,000 files. Creating or deleting some 20,000 files at once overflows FSEvents' buffers; the agent waits for the burst to end and rescans once, which takes 2 to 3 s of low-priority CPU for a whole home directory and well under a second when `roots` names only your project folders.

Asking git is the one thing that starts another process: about 30 ms of low-priority CPU per question. The agent asks once per repository when it starts and in its daily scan, and again when a repository's index has changed, at most every two seconds and only if that repository holds something the answer could change. Answers are remembered for as long as the index stays the same file, so rescans ask nothing.

**Permission dialogs.** The first time the agent runs, macOS asks whether "time-machine-excluder" may access Desktop, Documents and Downloads, one dialog each. Allow the ones where you keep projects. The agent reads those three folders apart from everything else, so the rest of your home directory is scanned and watched while the dialogs are still open, and a folder you decline is simply left alone (the log says so). Add them to `skip` if you would rather not be asked.

macOS ties the permission to the exact binary. Until time-machine-excluder ships as a signed release, every new build counts as a new program and is asked about again.

Install the binary somewhere permanent before `service install`: the agent runs the exact path it was installed from. (From Homebrew, that is the path that stays the same across upgrades.)

## Undoing everything

```sh
time-machine-excluder service uninstall # or `brew services stop time-machine-excluder`, if that is how the agent was started
time-machine-excluder undo --all        # removes only exclusions time-machine-excluder set; others are left alone
```

What is left is the program itself (`brew uninstall time-machine-excluder`, and `brew untap nakanoasaservice/tap` if nothing else comes from there), the config file and the log. There is no cache and no state file.

`list` and `undo --all` look where the config's `roots` point. An exclusion made in a folder that is no longer among them stays, out of their sight: undo before narrowing `roots`, or name the directory (`undo <dir>`).

## Limitations

- **Existing backups do not shrink.** An exclusion only affects future backups.
- **Local APFS snapshots ignore exclusions.** They capture the whole volume; no tool can change that.
- **Not yet verified against a real backup.** Exclusions are confirmed with `tmutil isexcluded`, not by inspecting a completed Time Machine backup.
- **Unsigned binary.** Without a Developer ID signature, macOS shows its permission dialogs again after every upgrade.
- **A directory replaced within milliseconds.** The macOS API applies an exclusion a second time, by path, a few milliseconds after the call returns. If a just-excluded directory is swapped for another one at the same path in that instant, the new one is excluded too, without time-machine-excluder's provenance mark (so `undo --all` leaves it alone).
- **Spotlight and iCloud Drive are out of scope** for now.

## Building

```sh
nix develop            # or any recent Rust toolchain (edition 2024)
cargo test
cargo build --release
```

The tests set real extended attributes in temporary directories and run the watcher against real FSEvents; they need macOS and `git`.

## License

[MIT](LICENSE).

The built-in rule table started from asimov's `sentinels.tsv` (Copyright 2017-2026 Steve Grunwell, used under the same license).
