# For AI agents

What the tool does: [README](README.md).

**Asked to set it up on a Mac?** Follow [SETUP.md](SETUP.md) in order.

**Asked to change the code?** CI runs these with the toolchain from `nix develop` (any recent stable Rust also works):

```sh
cargo fmt --check
cargo clippy --locked --all-targets -- -D warnings
cargo test --locked
nix build
```

- The tests are real: extended attributes, `git`, FSEvents, macOS only. They stay in temporary directories.
- Never run `service install`, `service uninstall` or `brew services` to test: they replace the logged-in user's agent. Run `time-machine-excluder --config <file> watch` on a throwaway root instead.
- Excluding and then including a directory in one process does not stick (macOS writes the attribute a second time). Tests set the attributes directly; see `src/exclusion.rs`.
- A background process that opens Desktop, Documents or Downloads puts a permission dialog on the screen; see the gates in `src/watch.rs`.
- Every decision goes through `src/engine.rs`.
- English throughout. A new config key also goes into `config.example.toml` and the README.
- A new command also takes `--json`: its result alone on standard output, messages on standard error.
- A release is the tag `v<version>`, matching `Cargo.toml`. `release.yml` does the rest, the Homebrew formula in `nakanoasaservice/homebrew-tap` included; `gh workflow run release.yml` rehearses it without publishing.
- Dependabot's pull requests merge themselves once the required check passes (`dependabot-auto-merge.yml`), except majors of crates.
