# Contributing to Filespace

Bug reports, fixes and focused improvements are welcome.

## Bugs and feature requests

Write in [Discussions](https://github.com/workspace-desktop/filespace/discussions). Only
people with access to the repository can open issues. They make one for a confirmed bug or
a planned change. For bugs, include the version (`filespace --version`, or
**About Filespace** in the menu), how you installed it, your distribution and desktop, and
the steps to reproduce. Leave out private paths and file names. Report security problems
[in private](SECURITY.md).

## Building and testing

See [Requirements](README.md#requirements) for the toolchain and system packages.

```sh
cargo fmt --all -- --check
cargo build --locked
cargo test --locked                            # unit and headless UI tests
cargo clippy --locked --all-targets -- -D warnings
cargo check --locked --all-features --bins     # also check the GPUI edition
python3 scripts/test-benchmark-media.py
cargo deny --locked check --warn unmaintained
```

Install the dependency checker with `cargo install --locked cargo-deny`.
CI uses Rust 1.96.0 for formatting, linting and tests, and also checks both editions
with the minimum supported Rust 1.95.0. Install those toolchains with `rustup` to
reproduce CI (`cargo +1.95.0 check --locked --all-features --bins`).

Integration tests use Git, Mercurial, Jujutsu and Breezy, plus available archive
tools. CI installs these tools; locally, tests for missing optional tools may skip.
To keep test state separate from your desktop profile, set `FILESPACE_CONFIG_DIR` and
the `XDG_CONFIG_HOME`, `XDG_DATA_HOME`, `XDG_CACHE_HOME` and `XDG_STATE_HOME`
variables to disposable directories.

Dependency checks cover both editions on x86_64 and aarch64 Linux. Vulnerability,
license and source-policy failures block CI. Unmaintained-dependency notices are
reported as warnings, including transitive dependencies awaiting upstream
migration; no vulnerability advisories are ignored. The dependency check also runs
weekly so new advisories are reported between code changes.

## Where to work

- The **egui edition** (`src/`, default build) is the primary application. Features,
  fixes and polish should target it.
- The **GPUI edition** (`src/gpui_ui`, `--features gpui-ui`) is an experimental
  comparison build. Changes to shared code must keep it compiling; feature parity is
  not required.
- `vendor/xattr`, `vendor/pulldown-cmark` and `vendor/accesskit_unix` are patched
  upstream crates. Leave them alone unless the change is about those patches.

## Pull requests

- Keep each pull request to one change. Separate refactors and formatting from
  behaviour changes.
- Add a regression test for behavior changes when the surrounding module has tests
  (most use `#[cfg(test)] mod tests` with temporary directories).
- Run the checks above before opening the pull request.
- Describe what changed, why, and how you checked it. Include a screenshot for
  visible UI changes.
- Anything that deletes, moves or overwrites files needs extra care: say how the
  change preserves Filespace's safety guarantees (see [Safety](README.md#safety)).

## License

Filespace is licensed under the [Apache License 2.0](LICENSE). Unless you state
otherwise, any contribution you submit is licensed under the same terms, without
additional conditions (Apache-2.0 §5).
