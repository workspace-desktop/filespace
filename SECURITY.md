# Security policy

## Supported versions

Cockpit has no releases yet. Security fixes go to the latest `main` branch only.

## Reporting a vulnerability

Please report vulnerabilities privately through GitHub's
[private vulnerability reporting](https://github.com/Silas-Vogt-Softwaresystem/Cockpit/security/advisories/new)
(Security → Report a vulnerability). Do not open a public issue.

Include the affected commit, steps to reproduce, and the impact you observed.

## Scope

Cockpit runs with the user's own permissions. Issues of particular interest:

- **File operations**: copy, move, rename, trash, delete and undo acting on the wrong
  file, following symlinks unexpectedly, or losing data in races with other programs.
- **Archive extraction**: entries escaping the destination folder (path traversal,
  symlinks) or overwriting existing files.
- **Previews and thumbnails**: crafted files that crash Cockpit, exhaust memory, or
  cause code execution in Cockpit or the helper programs it invokes.
- **Launching**: opening files, `.desktop` entries, scripts and terminals in a way that
  runs something the user did not choose.

Vulnerabilities in external tools themselves (bsdtar, 7z, ffmpeg, libmpv, thumbnailers)
should go to those projects, but tell us if Cockpit invokes them unsafely.
