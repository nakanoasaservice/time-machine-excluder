# Setting up time-machine-excluder

The complete procedure for setting the tool up on a Mac. It is written so that an AI assistant asked to "set this up" can carry it out; a person can follow it just as well.

**What gets set up.** A command-line program and a background agent that keep dependency and build directories (`node_modules`, `target`, `.venv`, …) out of Time Machine backups. It marks those directories with the same extended attribute `tmutil addexclusion` sets; it deletes nothing and needs no root.

**A finished setup:**

1. the program is installed;
2. its config names the folders where the user's projects live;
3. the dependency directories already there are excluded, after the user has seen what would be;
4. the background agent is running;
5. the user has been told what was done and how to undo it.

## Ground rules

- macOS only. Never run `sudo` yourself: nothing here needs it, except a rebuild the user does on the Home Manager path.
- The commands set extended attributes under the home directory and register a launchd agent. In a sandboxed shell they fail with "Operation not permitted", or look as if nothing were there. If yours is sandboxed, ask for these commands to be run outside it; do not look for a way around it. If you cannot run commands on the Mac at all, give the user the commands of each step to paste, and read the output with them.
- Being asked to set the tool up covers installing it. Everything after that waits for one question, in step 3: ask it, and wait for the answer. Beyond it, ask only when this guide says so, a step fails, or something looks wrong.
- Change nothing you were not asked to: no shell startup files, no other settings.
- The commands work in sh, bash, zsh and fish (3.4 or later). Folder names in them (`~/code`, `~/work`) are examples: put in the ones you found.
- Every step is safe to repeat.

## 1. Look at the machine

```sh
sw_vers -productName                      # must say macOS
command -v time-machine-excluder || ls ~/.local/bin/time-machine-excluder 2>/dev/null    # already installed?
command -v brew || ls /opt/homebrew/bin/brew /usr/local/bin/brew 2>/dev/null
command -v darwin-rebuild home-manager
ls /Library/Developer/CommandLineTools/usr/bin/git /Applications/Xcode.app/Contents/Developer/usr/bin/git \
  /opt/homebrew/bin/git /usr/local/bin/git 2>/dev/null     # is there a git?
launchctl print gui/$(id -u)/time-machine-excluder.agent >/dev/null 2>&1 && echo "the agent is set up"
cat ~/.config/time-machine-excluder/config.toml 2>/dev/null    # an existing config?
printenv TIME_MACHINE_EXCLUDER_CONFIG
```

A line that prints nothing means "not there". The agent has the label `time-machine-excluder.agent` however it was started (`service install`, `brew services` or Home Manager).

Two things to settle before going on:

- **No git** (the `ls` for git printed nothing): the program asks git which directories hold tracked files, and without git it excludes nothing inside repositories. Stop here, before installing anything. Ask the user to run `xcode-select --install` and answer the dialog it opens (Apple's developer tools; you cannot do that for them), and carry on once the `ls` prints a path. If they would rather not, stop: there is nothing useful to set up. Do not run `git` to find out whether it is there: on a Mac without those tools, that alone opens the dialog.
- **`TIME_MACHINE_EXCLUDER_CONFIG` is set:** the command line would read that file while the background agent reads the default one. Tell the user and ask which they want before going on.

Then take the first case that applies:

1. **The Mac's configuration uses Home Manager** (`home-manager` exists, or `darwin-rebuild` exists and the user's nix configuration mentions `home-manager`; where to look is in that section): go to [With Home Manager](#with-home-manager) instead of steps 2 to 5, whatever else is installed.
2. **Installed and the agent set up:** run `time-machine-excluder service status`. Run `time-machine-excluder doctor` as well if the config's `roots` name project folders; if there are no `roots`, or they are the home directory itself (`"~"`), `doctor` looks into Desktop, Documents and Downloads and macOS may put up a dialog for your terminal, so leave it out. If what you ran is fine, there is nothing to install: report what you found (step 7) and stop. A setup that covers the whole home directory works; mention that step 3 would narrow it, and change nothing unless asked.
3. **Installed, no agent:** skip step 2.
4. **Anything else:** step 2.

## 2. Install

With Homebrew (if `brew` is not on the `PATH`, use the full path the `ls` above printed, and call the program from that same `bin` folder from here on):

```sh
brew install nakanoasaservice/tap/time-machine-excluder
```

On a Mac where nix-darwin manages Homebrew, a formula installed by hand may be removed at the next rebuild: add it to the `homebrew.brews` list of that configuration instead, with the user's agreement.

Without Homebrew, take the binary from the latest release: one file for Apple Silicon and Intel alike. Do not install a package manager for this; that would be the user's decision.

```sh
mkdir -p ~/.local/bin
curl -fsSL "$(curl -fsSL https://api.github.com/repos/nakanoasaservice/time-machine-excluder/releases/latest \
  | grep -o 'https://[^"]*_darwin_universal\.tar\.gz')" | tar -xz -C ~/.local/bin time-machine-excluder
```

If `~/.local/bin` is not on the `PATH`, call the program by its full path in the steps below, and tell the user at the end rather than editing their shell startup files.

Then, however it got there:

```sh
time-machine-excluder --version           # prints: time-machine-excluder <version>
```

## 3. Choose the folders, show a dry run, ask

The config's `roots` are the folders that get scanned and watched; what lies outside them is simply left in the backup. Left out, the root is the whole home directory, and that has a cost: the first time the background agent reads Desktop, Documents and Downloads, macOS puts up a permission dialog for each, and it does so again after every upgrade (the program is not signed with a Developer ID, so each version is a new program to macOS). Naming the folders that hold projects avoids the dialogs and makes every scan cheaper.

Do not ask the user where their projects are before looking. Look first, then ask once.

See where git repositories are, without entering the folders macOS guards:

```sh
find ~ -maxdepth 6 \( -path ~/Library -o -path ~/.Trash -o -path ~/Desktop -o -path ~/Documents \
  -o -path ~/Downloads -o -path ~/Music -o -path ~/Pictures -o -path ~/Movies -o -name node_modules \) -prune \
  -o -type d -name .git -print 2>/dev/null | sed "s|^$HOME/||" | cut -d/ -f1 | sort | uniq -c | sort -rn
```

Each line is a folder directly under the home directory and the number of repositories found in it, looking six levels down (enough for `~/ghq/github.com/owner/repo`).

- Take the folders that hold the user's own projects (`code`, `src`, `dev`, `work`, `ghq`, `Developer`, …). A folder that is itself a repository can be a root.
- Leave out what is a tool rather than a project: hidden folders such as `.config` or `.oh-my-zsh`, and SDKs or package managers living in the home directory (`go`, `flutter`, `miniconda3`, …). A line reading `.git` means the home directory itself is a repository: ignore it.
- If step 1 showed a config whose `roots` name project folders, that is the user's earlier choice: start from it. `roots = ["~"]` is the whole home directory again: treat it like no `roots`, and never dry-run `~` itself.
- Do not change the command to look inside Desktop, Documents or Downloads: that is what puts dialogs on the screen. The question below covers them.
- If you are unsure about a folder, or the command found nothing, do not guess and do not fall back to the whole home directory: put it to the user in the question.

Now look at what would happen in those folders. This writes nothing, and no config need exist:

```sh
time-machine-excluder scan --dry-run ~/code ~/work
```

- Lines beginning `would exclude` are directories that would be left out of backups.
- Lines beginning `kept` match but stay: a committed `vendor/`, say, because git tracks files in it.
- A summary follows, such as `12 would be excluded, 0 already excluded, 1 kept, 0 failed (3050 directories in 0.08s)`, and sometimes a line about matching directories outside git repositories, which are left alone on purpose.
- With `--json` the same comes as `records`, each with a `path`, an `action` (`would_exclude`, `kept`, …) and a `detail`.
- `du -sh <dir>` on a few of them tells you how much space is at stake.

**Ask the user**, and wait for the answer. Tell them:

- which folders you chose, and that you did not look inside Desktop, Documents and Downloads. Projects there can be covered too, at the price of permission dialogs for each such folder (for the terminal now, for the background agent later, and for the agent again after each upgrade);
- how many directories would be left out of future backups, with a few examples and their sizes (the whole list if it is short). Nothing is deleted, and it can be undone;
- that the tool is young: its README says what has not been verified yet;
- that on a yes you will mark those directories and start a background agent that does the same for new ones from now on.

Then ask whether to go ahead with those folders.

- They name other folders: run the dry run again with those.
- Something in the list does not look like a dependency, build or cache directory: point it out. A line such as `keep = ["~/code/legacy"]` in the config leaves a directory in the backup for good.
- They say no: stop here. Leave the program installed, write no config, start no agent, and tell them this guide picks up at step 3 whenever they want.

## 4. Write the config and exclude what is there

With the folders the user agreed to. If there is no config yet:

```sh
mkdir -p ~/.config/time-machine-excluder
printf 'roots = ["~/code", "~/work"]\n' > ~/.config/time-machine-excluder/config.toml
```

If there is one, do not run that `printf`: it would replace the file. Edit its `roots` line and leave the rest as it is.

If that edit takes folders out (a config that covered the whole home directory, say, and may have been in use), look before you make it: `time-machine-excluder list --mine` shows what the program has excluded under the old `roots`. Anything outside the new folders stays excluded afterwards but drops out of sight of `list` and `undo --all`, so tell the user what is there and undo it (`time-machine-excluder undo <dir>`) unless they want it left. With the whole home directory as root, `list` reads Desktop, Documents and Downloads: say beforehand that macOS may ask on behalf of the terminal.

```sh
time-machine-excluder scan                    # exit status 0; the summary says "0 failed"
time-machine-excluder list --mine --sizes | grep 'excluded director'
# e.g. "12 excluded directories, 12 set by time-machine-excluder, 3.4 GB kept out of backups"
```

To see for yourself that Time Machine agrees, pick one of the directories: `tmutil isexcluded <dir>` prints `[Excluded]`.

## 5. Start the background agent

It excludes new directories moments after they appear and takes up changes to the config by itself.

```sh
brew services start time-machine-excluder     # installed with Homebrew (`brew list time-machine-excluder` succeeds)
# time-machine-excluder service install       # installed any other way
```

Both set up the same agent under the same label, so there is only ever one. Use the one that matches how the program was installed, so that upgrading and removing it go through the same tool. macOS may show a "Background Items Added" notification; that is this agent.

## 6. Check

```sh
time-machine-excluder doctor                  # exit status 0, last line "No problems found."
time-machine-excluder service status          # "The agent is running (pid N)." and the end of its log
```

- The log shown by `service status` should end with a line reading `watching` followed by the folders.
- `doctor` printing "no backup disk is configured" is a remark, not a problem: the exit status is still 0 and the last line still "No problems found.". The exclusions take effect once Time Machine has a disk.
- If `service status` reports a state other than `running` right after the start, wait a few seconds and ask again. If it is still not running after a minute, show the user the log and stop.
- Versions before 0.1.1 say `time-machine-excluder service install` in their hints whatever runs the agent. Under Homebrew read that as `brew services restart time-machine-excluder`; under Home Manager, as a rebuild. Later versions name the right command themselves.
- If the log has a line beginning `macOS does not let time-machine-excluder read`, the user declined, or has not answered, a permission dialog for the folder it names. You cannot grant that for them. Tell them the choice: allow it under System Settings > Privacy & Security > Files and Folders and have the agent restarted, or leave that folder out (take it out of `roots`, or list it under `skip`).

## 7. Tell the user

Keep it short:

- what is installed, from where (Homebrew and the tap `nakanoasaservice/tap`, the release binary in `~/.local/bin`, or their nix configuration), and that the agent is running. If `~/.local/bin` is not on their `PATH`, say so;
- which folders are covered, how many directories were excluded and how much space that keeps out of backups;
- this concerns future backups: what is already backed up stays as it is, and no disk space was freed;
- if `doctor` said so: no backup disk is configured yet;
- the config is `~/.config/time-machine-excluder/config.toml`, and the agent takes up changes to it by itself. Before taking a folder out of `roots` later, undo the exclusions in it: afterwards `list` and `undo --all` no longer look there;
- global caches such as `~/.npm/_cacache` can be excluded as well (`[caches] builtin = true`); that is off unless they want it;
- `time-machine-excluder why <dir>` explains any single decision, and `time-machine-excluder service status` shows the agent's log;
- to undo one directory: `time-machine-excluder undo <dir>`. To undo everything: stop the agent the way it was started (`brew services stop time-machine-excluder`, or `time-machine-excluder service uninstall`), then `time-machine-excluder undo --all`;
- after `brew upgrade`, `brew services restart time-machine-excluder` puts the new version to work.

## With Home Manager

On a Mac whose configuration uses Home Manager, the tool belongs in that configuration: its flake has a module that installs the program, writes the config and runs the agent. This edits the user's configuration repository and ends in a rebuild.

1. **Find the configuration.** The usual places are `~/.config/nix-darwin`, `~/.config/home-manager`, `/etc/nix-darwin` and a `dotfiles` repository; `grep -rl home-manager <dir> --include='*.nix'` shows whether it uses Home Manager. Ask if it is not obvious. If the configuration is not a flake, do not improvise: go back to step 2, install the release binary, and tell the user why.
2. **Choose the folders and ask** as in step 3, adding that you will edit that configuration and that a rebuild follows. The dry run works without installing; it needs flakes enabled, and the first time it builds the program from source, which takes a few minutes:

   ```sh
   nix run github:nakanoasaservice/time-machine-excluder -- scan --dry-run ~/code ~/work
   ```

3. **Add the input and the module**, fitted to how the configuration is written. With Home Manager inside nix-darwin the module goes under `home-manager.users.<name>`, and `inputs` has to be in reach there (the flake's `outputs` arguments, or `extraSpecialArgs`).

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

   - Do not write `config.toml` yourself: the module does. If one exists at `~/.config/time-machine-excluder/config.toml`, carry its keys over into `settings`; the file itself is in Home Manager's way unless that is set to back such files up (`backupFileExtension`), so otherwise rename it.
   - If a copy was installed with Homebrew, tell the user it should be removed (`brew services stop time-machine-excluder`, `brew uninstall time-machine-excluder`) and do so on their yes.
   - The lock file gains an entry for the new input. Do not commit or push in the user's repository unless they ask.

4. **Check the edit, then rebuild.** A build without activation needs no password and shows whether the edit is sound: `nix build --no-link <flake>#darwinConfigurations.<host>.system` (or `…#homeConfigurations.<name>.activationPackage`). If it fails because the configuration's nixpkgs is too old to build the program (it needs Rust 1.88 or later), drop the `follows` line. Then `home-manager switch --flake …` needs no password and you may run it; `darwin-rebuild switch --flake …` needs `sudo`, so ask the user to run their usual rebuild and wait. Do not run `service install` or `brew services`: the rebuild starts the agent.
5. **Continue with step 6.** The program is in `/etc/profiles/per-user/$USER/bin` or `~/.nix-profile/bin` if your shell does not find it yet. The agent scanned when it started; `time-machine-excluder list --mine --sizes | grep 'excluded director'` gives the numbers for step 7.

## If something goes wrong

| What you see | What it means |
| --- | --- |
| `scan` excludes nothing | Rules only apply inside git repositories, and the projects may not be repositories. `repos_only = false` changes that, but it also takes in the `node_modules` of every installed tool under the roots: explain it and let the user decide. |
| `doctor` says git was not found | See "No git" in step 1. Until there is a git, directories inside repositories are kept in the backup. |
| `none of the configured roots exist` | A path in `roots` is wrong. Paths must be absolute or start with `~/`. |
| An error naming a key in the config | Unknown keys are errors. `config.example.toml` lists the valid ones. |
| `Operation not permitted`, or `doctor` reports a folder blocked by privacy protection | The shell is sandboxed, or the terminal has no access to that folder. See the ground rules; a folder the user does not want to grant access to stays out of `roots`. |
| `brew services start` fails with a bootstrap error | Run it again once. If it still fails, show the user the error and stop. |

Everything else about the program (how it decides, all commands, configuration keys, limitations) is in the [README](README.md).
