# For AI agents

time-machine-excluder is a macOS command-line tool and background agent, written in Rust, that keeps dependency and build directories out of Time Machine backups. The [README](README.md) explains what it does and how it decides.

## Asked to set the tool up on a Mac?

Follow [SETUP.md](SETUP.md) step by step. It says what to check, the one thing to ask the user, and how to verify the result. Do not improvise from the README: the order matters (choose the folders before anything scans the whole home directory).

## Asked to change the code?

The toolchain is pinned by `flake.lock`; with nix, `nix develop` provides it. Any recent stable Rust works as well.

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked                # unit tests, then end-to-end tests in tests/cli.rs
nix build                          # the package, as CI builds it
```

Those four are what CI runs (`.github/workflows/ci.yml`), each of the first three through `nix develop --command`.

Things that are easy to get wrong here:

- **The tests are real.** They set extended attributes, run `git`, start the watcher against FSEvents and need macOS. They work in temporary directories and are safe to run while the tool is installed.
- **Never run `service install`, `service uninstall` or `brew services` as part of testing.** They replace the agent of whoever is logged in. To try the agent, run `time-machine-excluder --config <file> watch` in the foreground with a throwaway root.
- **Setting an exclusion and clearing it in one process does not work**: the macOS API applies the attribute a second time a few milliseconds later. Tests that need an "already excluded" directory set the attributes directly (see `src/exclusion.rs`).
- **Opening Desktop, Documents or Downloads from a background process puts a permission dialog on the user's screen.** Code that walks directories must not open them casually (see the permission gates in `src/watch.rs`).
- `src/engine.rs` is the one decision procedure. `scan`, `watch`, `why` and `exclude` all go through it, and must keep doing so.

Conventions: code, comments, documentation and commit messages are in English. A commit message says what was wrong, what changed and how it was checked. Unknown config keys are errors by design; a new key needs an entry in `config.example.toml` and the README.

Releases: the tag `v<version>` must match `version` in `Cargo.toml`; pushing it runs `.github/workflows/release.yml`, which publishes the archive the Homebrew formula in `nakanoasaservice/homebrew-tap` downloads.
