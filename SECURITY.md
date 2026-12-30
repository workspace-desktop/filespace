# Security policy

## Supported versions

Security fixes go to `main` and into the next release. Only the latest release is supported.

## Reporting a vulnerability

Email [silas@silas.systems](mailto:silas@silas.systems) to report vulnerabilities
privately. Do not include exploit details in a public issue or discussion.

You can also use GitHub's
[Report a vulnerability form](https://github.com/workspace-desktop/filespace/security/advisories/new)
when it is available for this repository. If GitHub does not show the form, use email.

Include the affected version or commit, steps to reproduce, and the impact you observed.

## Scope

Filespace runs with the user's own permissions. Issues of particular interest:

- **File operations**: copy, move, rename, trash, delete and undo acting on the wrong
  file, following symlinks unexpectedly, or losing data in races with other programs.
- **Archive extraction**: entries escaping the destination folder (path traversal,
  symlinks) or overwriting existing files.
- **Previews and thumbnails**: crafted files that crash Filespace, exhaust memory, or
  cause code execution in Filespace or the helper programs it invokes.
- **Media conversion**: FFmpeg helpers read regular-file descriptors, restrict input protocols
  and demuxers, and write into private staging files before publication.
- **Launching**: opening files, `.desktop` entries, scripts and terminals in a way that
  runs something the user did not choose.

Vulnerabilities in external tools themselves (bsdtar, 7z, ffmpeg, ffprobe, libmpv, libopenmpt, thumbnailers)
should go to those projects, but tell us if Filespace invokes them unsafely.
