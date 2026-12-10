# Setting up time-machine-excluder

Written for an AI assistant that was handed this repository and asked to set the tool up on someone's Mac. A person can follow it just as well.

**What you are setting up.** A command-line program and a background agent that keep dependency and build directories (`node_modules`, `target`, `.venv`, …) out of Time Machine backups. It marks those directories with the same extended attribute `tmutil addexclusion` sets; it deletes nothing and needs no root.

**Done means:**

1. the program is installed;
2. its config names the folders where the user's projects live;
3. the dependency directories already there are excluded, after the user has seen what would be;
4. the background agent is running;
5. you have told the user what was done and how to undo it.

## Ground rules

- macOS only. Never use `sudo`: nothing here needs it.
- The commands set extended attributes under the home directory and register a launchd agent. In a sandboxed shell they fail. If yours is sandboxed, ask for these commands to be run outside it; do not look for a way around it. If you cannot run commands on the Mac at all, give the user the commands of each step to paste, and read the output with them.
- There is one question you must ask, in step 3, and you wait for the answer. Beyond it, ask only when a step fails or something looks wrong.
- Before that answer, nothing is written to the Mac apart from installing the program.
- The commands work in sh, bash, zsh and fish. Folder names in them (`~/code`, `~/work`) are examples: put in the ones you found.
- Every step is safe to repeat.

## 1. Look at the machine

```sh
sw_vers -productName                      # must say macOS
command -v time-machine-excluder          # already installed?
command -v brew || ls /opt/homebrew/bin/brew /usr/local/bin/brew 2>/dev/null
command -v darwin-rebuild home-manager nix
launchctl print gui/$(id -u)/time-machine-excluder.agent >/dev/null 2>&1 && echo "the agent is set up"
cat ~/.config/time-machine-excluder/config.toml 2>/dev/null    # an existing config?
```

The agent has the label `time-machine-excluder.agent` however it was started (`service install`, `brew services` or Home Manager). If `$TIME_MACHINE_EXCLUDER_CONFIG` is set, that file is the config instead.

Which case is it?

- **Installed and the agent set up:** run `time-machine-excluder doctor` and `time-machine-excluder service status`. If both are fine, there is nothing to install. Report what you found (step 7) and stop. If the config has no `roots`, the whole home directory is covered; that works, so mention it rather than change it.
- **Installed, no agent:** skip step 2.
- **The Mac's configuration uses Home Manager** (`home-manager` exists, or `darwin-rebuild` exists and the user's nix configuration mentions `home-manager`): go to [With Home Manager](#with-home-manager) instead of steps 2 to 5, even if Homebrew is there too.
- **Anything else:** step 2.

## 2. Install

With Homebrew (if `brew` is not on the `PATH`, use the full path the `ls` above printed, and call the program from that same `bin` folder from here on):

```sh
brew install nakanoasaservice/tap/time-machine-excluder
```

Without Homebrew, take the binary from the latest release: one file for Apple Silicon and Intel alike. Do not install a package manager for this; that would be the user's decision.

```sh
mkdir -p ~/.local/bin
curl -fsSL "$(curl -fsSL https://api.github.com/repos/nakanoasaservice/time-machine-excluder/releases/latest \
  | grep -o 'https://[^"]*_darwin_universal\.tar\.gz')" | tar -xz -C ~/.local/bin time-machine-excluder
```

If `~/.local/bin` is not on the `PATH`, call the program by its full path in the steps below and say so at the end. (With nix but without Home Manager, `nix profile install github:nakanoasaservice/time-machine-excluder` is a third way.)

Then, however it got there:

```sh
time-machine-excluder --version           # prints: time-machine-excluder <version>
```

## 3. Choose the folders, show a dry run, ask

The config's `roots` are the folders that get scanned and watched; what lies outside them is simply left in the backup. Left out, the root is the whole home directory, and that has a cost: the first time the background agent reads Desktop, Documents and Downloads, macOS puts up a permission dialog for each, and it does so again after every upgrade (the program is not signed with a Developer ID, so each version is a new program to macOS). Naming the folders that hold projects avoids the dialogs and makes every scan cheaper. So find those folders first.

See where git repositories are, without entering the folders macOS guards:

```sh
find ~ -maxdepth 6 \( -path ~/Library -o -path ~/.Trash -o -path ~/Desktop -o -path ~/Documents \
  -o -path ~/Downloads -o -path ~/Music -o -path ~/Pictures -o -path ~/Movies -o -name node_modules \) -prune \
  -o -type d -name .git -print 2>/dev/null | sed "s|^$HOME/||" | cut -d/ -f1 | sort | uniq -c | sort -rn
```

Each line is a folder directly under the home directory and the number of repositories found in it.

- Take the folders that hold the user's own projects (`code`, `src`, `dev`, `work`, `ghq`, `Developer`, …). A folder that is itself a repository can be a root.
- Leave out hidden folders such as `.config` or `.oh-my-zsh`: those are tools that happen to be git checkouts.
- If step 1 showed a config with `roots`, that is the user's earlier choice: start from it.
- Do not change the command to look inside Desktop, Documents or Downloads: that is what puts dialogs on the screen. The question below covers them.
- If you are unsure about a folder, or the command found nothing, do not guess: put it to the user in the question.

Now look at what would happen in those folders. This changes nothing and needs no config:

```sh
time-machine-excluder scan --dry-run ~/code ~/work
```

Lines beginning `would exclude` are directories that would be left out of backups; lines beginning `kept` are ones that match but stay (a committed `vendor/`, say, because git tracks files in it). A summary follows, such as `12 would be excluded, 0 already excluded, 1 kept, 0 failed (3050 directories in 0.08s)`. With `--json` the same comes as `records`, each with a `path`, an `action` (`would_exclude`, `kept`, …) and a `detail`. `du -sh <dir>` on a few of them tells you how much space is at stake.

**Ask the user**, and wait for the answer. Tell them:

- which folders you chose, and that you did not look inside Desktop, Documents and Downloads (projects there can be covered too, at the price of one permission dialog per folder);
- how many directories would be left out of future backups, with a few examples (the whole list if it is short). Nothing is deleted, and it can be undone;
- that on a yes you will mark them and start a background agent that does the same for new ones from now on.

Then:

- They name other folders: run the dry run again with those.
- Something in the list does not look like a dependency, build or cache directory: point it out. A `keep` entry in the config leaves a directory in the backup for good.
- They say no: stop here. Leave the program installed, write no config, start no agent, and tell them this guide picks up at step 3 whenever they want.

## 4. Write the config and exclude what is there

With the folders the user agreed to (if a config exists already, change only its `roots`):

```sh
mkdir -p ~/.config/time-machine-excluder
printf 'roots = ["~/code", "~/work"]\n' > ~/.config/time-machine-excluder/config.toml
time-machine-excluder scan                    # exit status 0; the summary ends in "0 failed"
time-machine-excluder list --sizes | tail -1  # e.g. "12 excluded directories, 12 set by time-machine-excluder, 3.4 GB kept out of backups"
```

To see for yourself that Time Machine agrees, pick one of the directories: `tmutil isexcluded <dir>` prints `[Excluded]`.

## 5. Start the background agent

It excludes new directories moments after they appear and takes up changes to the config by itself.

```sh
brew services start time-machine-excluder     # installed with Homebrew (`brew list time-machine-excluder` succeeds)
# time-machine-excluder service install       # installed any other way
```

Use the one that matches how the program was installed, never both: they set up the same agent. macOS may show a "Background Items Added" notification; that is this agent.

## 6. Check

```sh
time-machine-excluder doctor                  # exit status 0, last line "No problems found."
time-machine-excluder service status          # "The agent is running (pid N)." and the end of its log
```

- The log shown by `service status` should end with a line reading `watching` followed by the folders.
- `doctor` printing "no backup disk is configured" is a remark, not a problem: the exit status is still 0 and the last line still "No problems found.". The exclusions take effect once Time Machine has a disk.
- If `service status` reports a state other than `running` right after the start, wait a few seconds and ask again.
- If the log has a line beginning `macOS does not let time-machine-excluder read`, the user declined, or has not answered, a permission dialog for the folder it names. You cannot grant that for them. Tell them: either they allow it under System Settings > Privacy & Security > Files and Folders, or that folder comes out of `roots`.

## 7. Tell the user

Keep it short:

- what is installed and that the agent is running;
- which folders are covered, how many directories were excluded and how much space that keeps out of backups;
- this concerns future backups: what is already backed up stays as it is, and no disk space was freed;
- if `doctor` said so: no backup disk is configured yet;
- the config is `~/.config/time-machine-excluder/config.toml`, and the agent takes up changes to it by itself. Global caches such as `~/.npm/_cacache` can be excluded as well (`[caches] builtin = true`); that is off unless they want it;
- `time-machine-excluder why <dir>` explains any single decision;
- to undo one directory: `time-machine-excluder undo <dir>`. To undo everything: stop the agent the way it was started (`brew services stop time-machine-excluder`, or `time-machine-excluder service uninstall`), then `time-machine-excluder undo --all`;
- after `brew upgrade`, `brew services restart time-machine-excluder` puts the new version to work;
- the project is young: the README's "Limitations" says what has not been verified yet.

## With Home Manager

On a Mac whose configuration uses Home Manager, add the flake's module to that configuration instead of installing any other way. This edits the user's configuration repository and ends in a rebuild.

1. Find the configuration: `~/.config/nix-darwin`, `~/.config/home-manager` and a `dotfiles` repository are the usual places. Ask if it is not obvious.
2. Choose the folders and ask the user as in step 3, adding that you will edit that configuration and that a rebuild follows. The dry run works without installing (it builds the program from source the first time, which takes a few minutes):

   ```sh
   nix run github:nakanoasaservice/time-machine-excluder -- scan --dry-run ~/code ~/work
   ```

3. Add the input and the module, fitted to how the configuration is written (how it passes `inputs` around; with Home Manager inside nix-darwin, the module goes under `home-manager.users.<name>`):

   ```nix
   # flake.nix, inputs
   time-machine-excluder = {
     url = "github:nakanoasaservice/time-machine-excluder";
     inputs.nixpkgs.follows = "nixpkgs";
   };
   ```

   ```nix
   # in the Home Manager configuration
   imports = [ inputs.time-machine-excluder.homeManagerModules.default ];

   services.time-machine-excluder = {
     enable = true;
     settings.roots = [ "~/code" "~/work" ];
   };
   ```

   Do not write `config.toml` yourself: the module does. One that is already at `~/.config/time-machine-excluder/config.toml` is in Home Manager's way unless it is set to back such files up (`backupFileExtension`); otherwise move it aside. A copy installed with Homebrew should go first (`brew services stop time-machine-excluder`, `brew uninstall time-machine-excluder`).

4. Rebuild. `home-manager switch --flake …` needs no password and you may run it; `darwin-rebuild switch --flake …` needs `sudo`, so the user runs that one. The module installs the program, writes the config and starts the agent: do not run `service install` or `brew services`. Do not commit or push in the user's repository unless they ask.
5. Continue with step 6. The agent scanned when it started; `time-machine-excluder list --sizes | tail -1` gives the numbers for step 7.

## If something goes wrong

| What you see | What it means |
| --- | --- |
| `scan` excludes nothing | Rules only apply inside git repositories, and the projects may not be repositories. `repos_only = false` changes that, but it also takes in the `node_modules` of every installed tool under the roots: explain it and let the user decide. |
| `none of the configured roots exist` | A path in `roots` is wrong. Paths must be absolute or start with `~/`. |
| An error naming a key in the config | Unknown keys are errors. `config.example.toml` lists the valid ones. |
| `Operation not permitted`, or `doctor` reports a folder blocked by privacy protection | The shell is sandboxed, or the terminal has no access to that folder. See the ground rules; a folder the user does not want to grant access to comes out of `roots`. |
| `brew services start` fails with a bootstrap error | Run it again once. If an agent was set up earlier with `service install`, run `time-machine-excluder service uninstall` first. |

Everything else about the program (how it decides, all commands, configuration keys, limitations) is in the [README](README.md).
