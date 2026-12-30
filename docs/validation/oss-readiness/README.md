# OSS readiness verification

Native Linux captures from disposable folders and isolated Filespace profiles. All
files shown are test fixtures. These images accompany the three readiness PRs.

- [Safe VCS status](safe-vcs-status.png): the hostile Mercurial/Git-subrepository
  fixture reports status unavailable without executing its marker command. Captured
  after wave 1 at `a80690a`.
- [Undo preserves edits](undo-preserves-edits.png): duplicate a text file, edit the
  copy externally, then invoke Undo. The copy keeps the edits and Filespace explains
  that the file changed after the operation.
- [Supplementary font](supplementary-font.png): a four-record Unicode cmap whose
  only mapped character is U+100001 renders its mapped glyph.
- [Symbol font](symbol-font.png): PowerlineSymbols renders without including the
  missing-glyph sentinel in its SVG specimen.

The Undo and font captures use the readiness stack's source at `fd62099`. Tests and
builds used Rust 1.96.0; both editions also passed `cargo +1.95.0 check --locked
--all-features --bins`. Validation included 272 passing Rust tests (10 optional
runtime tests ignored by default), four Python benchmark tests, and the separate
real embedded-player test covering pause, resume, seek and shutdown. Formatting,
Clippy with `-D warnings`, and workflow syntax checks passed.

`cargo deny --locked --all-features check --warn unmaintained` passed with no
vulnerability exceptions. Unmaintained dependencies remain reported warnings. A
separate fixture pinned to vulnerable Rustls 0.23.45 failed the same advisory
policy, confirming that maintenance warnings do not suppress vulnerabilities.
