# Setting up time-machine-excluder

The tool keeps dependency and build directories out of Time Machine backups by marking them the way `tmutil addexclusion` does. Nothing is deleted.

- No `sudo`. In a sandboxed shell these commands fail: have them run outside it.
- Install without asking. After that, change nothing until the user has answered the question in step 3.
- `~/code ~/work` stand for the folders you find.

## 1. Look

```sh
command -v time-machine-excluder
command -v brew || ls /opt/homebrew/bin/brew /usr/local/bin/brew 2>/dev/null
command -v darwin-rebuild home-manager
launchctl print gui/$(id -u)/time-machine-excluder.agent >/dev/null 2>&1 && echo "agent set up"
cat ~/.config/time-machine-excluder/config.toml 2>/dev/null
```

- `darwin-rebuild` or `home-manager` exists: find the nix configuration. If it uses Home Manager, follow [With Home Manager](#with-home-manager) instead of steps 2 to 5.
- The agent is set up: if `time-machine-excluder service status` says it is running, report (step 7) and stop.

## 2. Install

```sh
brew install nakanoasaservice/tap/time-machine-excluder
```

Without Homebrew, do not install it for this. Take the release binary:

```sh
mkdir -p ~/.local/bin
curl -fsSL "$(curl -fsSL https://api.github.com/repos/nakanoasaservice/time-machine-excluder/releases/latest \
  | grep -o 'https://[^"]*_darwin_universal\.tar\.gz')" | tar -xz -C ~/.local/bin time-machine-excluder
```

## 3. Choose the folders and ask

The config's `roots` are the folders that are scanned and watched. Without them the whole home directory is covered, and macOS shows a permission dialog for Desktop, Documents and Downloads each, again after every upgrade. So name the folders that hold projects. Find them without entering those three:

```sh
find ~ -maxdepth 6 \( -path ~/Library -o -path ~/.Trash -o -path ~/Desktop -o -path ~/Documents \
  -o -path ~/Downloads -o -path ~/Music -o -path ~/Pictures -o -path ~/Movies -o -name node_modules \) -prune \
  -o -type d -name .git -print 2>/dev/null | sed "s|^$HOME/||" | cut -d/ -f1 | sort | uniq -c | sort -rn
```

Take the folders holding the user's projects; leave out hidden folders and SDKs (`go`, `flutter`, …). An existing config's `roots` are the user's earlier choice, unless they are `"~"`; narrowing them goes into the question.

```sh
time-machine-excluder scan --dry-run ~/code ~/work    # changes nothing
```

**Ask the user once, and wait:** which folders you chose (Desktop, Documents and Downloads were not searched; they can be added, at the price of those dialogs), how many directories would be left out of future backups, with examples, and that on a yes you will mark them and start a background agent that does the same from now on. On a no, stop here.

## 4. Configure and exclude

```sh
mkdir -p ~/.config/time-machine-excluder
printf 'roots = ["~/code", "~/work"]\n' > ~/.config/time-machine-excluder/config.toml
time-machine-excluder scan
```

If a config exists, edit its `roots` line instead.

## 5. Start the agent

Installed with Homebrew: `brew services start time-machine-excluder`. Otherwise: `time-machine-excluder service install`.

## 6. Check

```sh
time-machine-excluder doctor            # ends with "No problems found."
time-machine-excluder service status    # "The agent is running (pid N)."
time-machine-excluder list --mine --sizes | grep 'excluded director'
```

## 7. Tell the user

- which folders are covered, how many directories were excluded and how much space that keeps out of future backups (existing backups do not shrink);
- the config is `~/.config/time-machine-excluder/config.toml`; the agent picks up changes by itself;
- undo one directory with `time-machine-excluder undo <dir>`; undo everything by stopping the agent (`brew services stop time-machine-excluder` or `time-machine-excluder service uninstall`), then `time-machine-excluder undo --all`;
- after `brew upgrade`: `brew services restart time-machine-excluder`;
- the tool is young and not yet verified against a real backup (README, "Limitations").

## With Home Manager

Do step 3 (the dry run works as `nix run github:nakanoasaservice/time-machine-excluder -- scan --dry-run ~/code ~/work`), and say in the question that you will edit that configuration. Then add:

```nix
# flake inputs
time-machine-excluder = {
  url = "github:nakanoasaservice/time-machine-excluder";
  inputs.nixpkgs.follows = "nixpkgs";
};
```

```nix
# Home Manager configuration
imports = [ inputs.time-machine-excluder.homeManagerModules.default ];

services.time-machine-excluder = {
  enable = true;
  settings.roots = [ "~/code" "~/work" ];
};
```

- Do not write `config.toml`, run `service install` or use `brew services`: the module does all three jobs. An existing `config.toml` blocks the rebuild; move its keys into `settings` and rename the file.
- `darwin-rebuild switch` needs `sudo`: the user runs it, after `darwin-rebuild build` has shown that your edit evaluates. Do not commit or push in their repository unless asked.
- After the rebuild, continue with step 6. For step 7: settings live in that configuration, and removing the tool means `enable = false` and a rebuild.

## If something goes wrong

| Symptom | Meaning |
| --- | --- |
| `scan` finds nothing | Rules only apply inside git repositories. `repos_only = false` lifts that, but also takes in the `node_modules` of installed tools: the user decides. |
| `doctor`: git was not found | Nothing inside repositories is excluded without git. The user runs `xcode-select --install`. |
| Log: `macOS does not let time-machine-excluder read …` | A permission dialog was declined. The user allows the folder in System Settings > Privacy & Security > Files and Folders, or it comes out of `roots`. |
