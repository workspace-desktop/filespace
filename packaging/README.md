# Packages

| system | recipe |
| --- | --- |
| Arch, CachyOS | `arch/PKGBUILD` |
| Fedora, openSUSE Tumbleweed and Leap | `fedora/filespace.spec` |
| Debian, Ubuntu, Linux Mint | `debian/build-deb.sh` |
| NixOS | `../flake.nix` and `nix/package.nix` |
| any other | the AppImage (`appimage/build-appimage.sh`) or the `.tar.gz` of a release |

The openSUSE Build Service makes a repository of the packages for all but NixOS, together
with those of [Workspace](https://github.com/workspace-desktop/workspace), so updates come
with those of the system. See [below](#for-a-build-service).

All recipes and the AppImage call `stage.sh`, which puts the same files in the same places:

| path | content |
| --- | --- |
| `/usr/bin/filespace` | the program |
| `/usr/share/applications/filespace.desktop` | the entry in the menu (`StartupWMClass=filespace`) |
| `/usr/share/icons/hicolor/scalable/apps/filespace.svg` | the icon |
| `/usr/share/icons/hicolor/scalable/apps/filespace-<accent>.svg` | the icon in `blue`, `teal`, `green`, `yellow`, `orange`, `red`, `pink`, `purple` and `slate`, for a desktop that takes the one with its accent color. `scripts/accent-icons.py` writes them |
| `/usr/share/metainfo/org.workspacedesktop.Filespace.metainfo.xml` | what app stores show |
| `/usr/share/licenses/filespace` | our license, and those of all crates in the program. In a `.deb` it is `/usr/share/doc/filespace` |

`scripts/third-party-licenses.py` writes the licenses of the crates. It fails for a crate with
an unknown license or without its text, and CI runs it for every change.

## What the program needs

It is linked to the C library and `libgcc_s.so.1` only. It opens everything else itself, so no
tool finds that:

- For a window: `libEGL.so.1`, `libGL.so.1`, `libwayland-client.so.0`, `libwayland-egl.so.1`,
  `libX11.so.6`, `libX11-xcb.so.1`, `libXcursor.so.1`, `libXi.so.6`, `libxkbcommon.so.0`,
  `libxkbcommon-x11.so.0`, and a graphics driver. All recipes ask for the libraries, but the
  AppImage and the `.tar.gz` don't bring them.
- For more in the Inspector, and for archives. Without one of these, only that is missing:

| for | Debian, Ubuntu | Fedora | Arch |
| --- | --- | --- | --- |
| video and music (`libmpv.so.2`) | `libmpv2` | `mpv-libs` | `mpv` |
| tracker music (`libopenmpt.so.0`) | `libopenmpt0t64` | `libopenmpt` | `libopenmpt` |
| waveforms, trimming, converting | `ffmpeg` | `ffmpeg-free` | `ffmpeg` |
| text of PDFs | `poppler-utils` | `poppler-utils` | `poppler` |
| most archives and disc images | `libarchive-tools` | `bsdtar` | `libarchive` |
| 7z, RAR, disc images of Windows | `7zip` | `7zip` | `7zip` |

## Versions

They are those of [Workspace](https://github.com/workspace-desktop/workspace/blob/develop/docs/releases.md):
`1` or `1.1`, and `1-alpha`, `1-alpha.2` or `1-beta` before that. Cargo needs three numbers,
so `Cargo.toml` has `1.0.0-alpha.2` for `1-alpha.2`. `version.sh` checks that both fit.

| people read | tag | pacman | RPM and dpkg |
| --- | --- | --- | --- |
| Filespace 1 Alpha | `v1-alpha` | `1alpha` | `1~alpha` |
| Filespace 1 Alpha 2 | `v1-alpha.2` | `1alpha.2` | `1~alpha.2` |
| Filespace 1 | `v1` | `1` | `1` |

## Build

It needs Rust 1.95 or newer.

```sh
cargo build --release --locked --bin filespace
packaging/debian/build-deb.sh 1-alpha dist --bin target/release  # Debian or Ubuntu
packaging/appimage/build-appimage.sh 1-alpha target/release dist # needs appimagetool
```

A program runs only on systems whose C library is at least as new as the one it was built with.
Build on the oldest system that you want to support.

Fedora or openSUSE, and Arch:

```sh
packaging/obs/prepare.sh 1-alpha dist/obs
rpmbuild -bb --define "_sourcedir $PWD/dist/obs/filespace" dist/obs/filespace/filespace.spec
(cd dist/obs/filespace && makepkg -si)
```

NixOS:

```sh
nix build
nix run github:workspace-desktop/filespace
```

`nix flake update` moves `flake.lock` to a newer nixpkgs.

## For a build service

The openSUSE Build Service has no network while it builds. This makes a source package with
every crate in it:

```sh
packaging/obs/prepare.sh 1-alpha dist/obs
```

`dist/obs/filespace` gets the RPM recipe for Fedora and openSUSE, the `.dsc` for Debian and
Ubuntu and the `PKGBUILD` for Arch. Three things have to be set in the project there:

- Arch has two packages with cargo, so it needs `Prefer: rust` in its configuration.
- Fedora 44 and Ubuntu 26.04 came out with a Rust that is too old, so the project has to use
  their updates. Ubuntu has `rustc-1.97` there, in `universe`. Debian 13 has `rustc-web` and
  `cargo-web`, which are new enough, and the service picks them by itself.
- The repositories for Arch, Debian and Ubuntu need `rebuild="local"`. Without it the service
  builds the same version again when a library changes. A mirror can still have the old file
  then, and `apt` or `pacman` refuses the package.

## A release

1. Set the version in `Cargo.toml` and `Cargo.lock` (`cargo check`), in `<release>` of
   `filespace.metainfo.xml` and in `CHANGELOG.md`.
2. CI has to be green on `main`.
3. Start the workflow **Release** by hand. That is a dry run: it makes everything, but
   publishes nothing. Try the files.
4. Make the source package for the build service, first in a test project. Try each package in a
   virtual machine, as a new install and as an update of the last version.
5. Wait until Silas has approved the version, as [AGENTS.md](../AGENTS.md#releases) describes.
   Then push the tag on the approved commit. The workflow stops if it isn't the version in `Cargo.toml`. It builds in a
   container with Ubuntu 22.04, so the program runs there and on everything newer, and publishes
   `filespace-1-alpha-linux-x86_64.tar.gz`, `filespace-1-alpha-x86_64.AppImage` and
   `SHA256SUMS.txt`.
6. Give the same source packages to the project that people install from.
