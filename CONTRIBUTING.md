# Contributing to Cockpit

Bug reports, fixes and focused improvements are welcome.

## Building and testing

See [Requirements](README.md#requirements) for the toolchain and system packages.

```sh
cargo fmt                                    # rustfmt.toml sets the style
cargo build
cargo test                                   # unit and headless UI tests
cargo clippy --all-targets -- -D warnings
cargo check --features gpui-ui --bins        # experimental GPUI edition still compiles
```

CI runs the same commands plus `cargo deny` license and advisory checks.

## Where to work

- The **egui edition** (`src/`, default build) is the primary application. Features,
  fixes and polish should target it.
- The **GPUI edition** (`src/gpui_ui`, `--features gpui-ui`) is an experimental
  comparison build. Changes to shared code must keep it compiling; feature parity is
  not required.
- `vendor/xattr` is a patched upstream crate. Leave it alone unless the change is
  about that patch.

## Pull requests

- Keep each pull request to one change. Separate refactors and formatting from
  behaviour changes.
- Add a test when the surrounding module has tests (most use `#[cfg(test)] mod tests`
  with temporary directories).
- Run `cargo fmt`, `cargo test` and `cargo clippy --all-targets -- -D warnings` before
  opening the pull request; CI fails on unformatted code and on any clippy warning.
- Describe what changed, why, and how you checked it. Include a screenshot for
  visible UI changes.
- Anything that deletes, moves or overwrites files needs extra care: say how the
  change preserves Cockpit's safety guarantees (see [Safety](README.md#safety)).

## License

Cockpit is licensed under the [Apache License 2.0](LICENSE). Unless you state
otherwise, any contribution you submit is licensed under the same terms, without
additional conditions (Apache-2.0 §5).
