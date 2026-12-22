# Packaging & Release Guide

This document explains how Cockpit is built and packaged across Linux distributions for public releases.

## 1. Naming & Binary Layout (Important)

Debian, Ubuntu, Fedora, RHEL, openSUSE, and Arch Linux all ship Red Hat's web-based server administration console under the package names **`cockpit`** and **`cockpit-files`**. Red Hat's packages install `/usr/bin/cockpit-bridge`, `/usr/bin/cockpit-desktop`, and `/usr/share/cockpit/files/`, **not** `/usr/bin/cockpit`.

To avoid conflicting with Red Hat Cockpit in distribution repositories:

| Artifact | Value |
|---|---|
| Distribution package name (`.deb`, `.rpm`, AUR, Nix) | `cockpit-file-manager` |
| Installed executable | `/usr/bin/cockpit` (or `~/.local/bin/cockpit` for user installs) |
| Desktop entry | `cockpit.desktop` (`StartupWMClass=cockpit`, `Icon=cockpit`) |
| Scalable icon | `/usr/share/icons/hicolor/scalable/apps/cockpit.svg` |
| Accent-colored icons | `cockpit-<accent>.svg` next to it, for `blue`, `teal`, `green`, `yellow`, `orange`, `red`, `pink`, `purple` and `slate`. A desktop can pick the one matching its accent. `scripts/accent-icons.py` writes them |
| AppStream / Flatpak ID | `io.github.silas_vogt_softwaresystem.Cockpit` |

## 2. Minimal Runtime Dependencies & glibc Baseline

The primary `egui` binary (`target/release/cockpit`) links only standard C/GCC runtime libraries:

- `libc.so.6`
- `libm.so.6`
- `libgcc_s.so.1`

Display and media backends are loaded at runtime via `dlopen`, so packaging tools don't find them:

- Display, required by every package: `libEGL.so.1`, `libGL.so.1`, `libwayland-client.so.0`, `libwayland-egl.so.1`, `libX11.so.6`, `libX11-xcb.so.1`, `libXcursor.so.1`, `libXi.so.6`, `libxkbcommon.so.0`, `libxkbcommon-x11.so.0`
- Media, optional: `libmpv.so.2`, `libopenmpt.so.0`

Because of this, a single release binary compiled on **Ubuntu 22.04 (glibc 2.35)** runs natively across Ubuntu 22.04+, Debian 12+, Fedora 38+, openSUSE Leap/Tumbleweed, Arch Linux, Linux Mint, Pop!_OS, and derivatives. Do **not** build portable release binaries on rolling distros such as Arch (glibc 2.40+), which would fail on older LTS releases.

### Optional Runtime Helpers (Recommends / optdepends)

Everything in Cockpit works without these; installing them enables optional previews and media editing:

| Feature | Debian / Ubuntu | Fedora / RPM | Arch Linux |
|---|---|---|---|
| Audio/video playback (`libmpv.so.2`) | `libmpv2` (Debian 12+, Ubuntu 24.04+) | `mpv-libs` | `mpv` |
| Tracker modules (MOD/XM/S3M/IT) | `libopenmpt0t64 \| libopenmpt0` | `libopenmpt` | `libopenmpt` |
| Waveforms, spectrograms, trim/convert | `ffmpeg` | `ffmpeg-free` | `ffmpeg` |
| PDF text preview | `poppler-utils` | `poppler-utils` | `poppler` |
| Archive listings & extraction | `libarchive-tools` | `bsdtar` | `libarchive` |
| Extra archive formats | `p7zip-full`, `zip`, `unzip` | `p7zip`, `zip`, `unzip` | `7zip`, `zip`, `unzip` |

## 3. Automated GitHub Releases

Pushing a semver tag (`git tag v0.1.0 && git push origin v0.1.0`) triggers [`.github/workflows/release.yml`](../.github/workflows/release.yml) on `ubuntu-22.04`, which validates `cockpit.desktop` and `cockpit.metainfo.xml`, builds the stripped release binary, and publishes:

- `cockpit-file-manager-<ver>-linux-x86_64.tar.gz` — portable archive with binary, desktop entry, icon, metainfo, and license
- `cockpit-file-manager_<ver>_amd64.deb` — Debian / Ubuntu / Mint / Pop!_OS package (`dpkg-deb`)
- `cockpit-file-manager-<ver>-1.x86_64.rpm` — Fedora / RHEL / openSUSE package (`rpmbuild`)
- `cockpit-file-manager-<ver>-x86_64.AppImage` — zero-install portable AppImage
- `SHA256SUMS.txt` — checksums for all artifacts

You can also trigger a dry run manually via **Actions → Release → Run workflow** to build and inspect the workflow artifacts without creating a GitHub Release.

## 4. Distribution Channels

### Arch Linux (AUR)

Two ready-to-publish `PKGBUILD` files are included:

- [`packaging/arch/PKGBUILD`](../packaging/arch/PKGBUILD) — `cockpit-file-manager` (builds from the tagged source archive)
- [`packaging/arch/PKGBUILD-bin`](../packaging/arch/PKGBUILD-bin) — `cockpit-file-manager-bin` (installs the prebuilt GitHub Release tarball)

After tagging a release on GitHub:
1. Update `pkgver` and replace `'SKIP'` with real SHA-256 checksums (`updpkgsums`).
2. Generate `.SRCINFO` (`makepkg --printsrcinfo > .SRCINFO`) and push to the AUR repository.

### Debian & Ubuntu (`.deb` / APT / PPA)

- Direct install from GitHub Releases: `sudo apt install ./cockpit-file-manager_<ver>_amd64.deb`
- Local build: `./packaging/deb/build-deb.sh 0.1.0 target/release/cockpit dist amd64`
- For automatic updates later: host a signed static APT repository (e.g. via GitHub Pages or Open Build Service) or a Launchpad PPA once Rust >= 1.95 is available in the target build environment.

### Fedora & openSUSE (`.rpm` / COPR / OBS)

- Direct install from GitHub Releases: `sudo dnf install ./cockpit-file-manager-<ver>-1.x86_64.rpm`
- Local build: `./packaging/rpm/build-rpm.sh 0.1.0 target/release/cockpit dist x86_64`
- For automatic updates later: publish [`packaging/rpm/cockpit.spec`](../packaging/rpm/cockpit.spec) on **Fedora COPR** (or openSUSE **OBS**, which can simultaneously build RPMs and DEBs for multiple distros).

### Portable AppImage

- Download `cockpit-file-manager-<ver>-x86_64.AppImage`, `chmod +x`, and run directly on any distro with glibc >= 2.35.
- Local build: `./packaging/appimage/build-appimage.sh 0.1.0 target/release/cockpit dist x86_64`

### Flatpak / Flathub

A manifest template is provided at [`packaging/flatpak/io.github.silas_vogt_softwaresystem.Cockpit.yml`](../packaging/flatpak/io.github.silas_vogt_softwaresystem.Cockpit.yml).

Before submitting to Flathub:
1. Generate offline Rust crate sources with `flatpak-cargo-generator Cargo.lock -o packaging/flatpak/cargo-sources.json` and uncomment `- cargo-sources.json` in the manifest.
2. Bundle optional runtime libraries (`libmpv`, `libopenmpt`, `ffmpeg`) as Flatpak modules if you want media playback and waveforms inside the sandbox without relying on host binaries.
3. Expect Flathub review questions regarding `--filesystem=host` (standard for general-purpose file managers, but reviewers verify clear justification and safe handling of host files) and note that launching host applications / `Open Terminal Here` / Nautilus scripts behaves differently inside a Flatpak sandbox than in native packages (`.deb`, `.rpm`, AUR, AppImage).

### Nix / NixOS

A ready-to-use flake lives at [`packaging/nix/flake.nix`](../packaging/nix/flake.nix). It wraps the binary with the required `dlopen` libraries (Wayland, X11, GL, xkbcommon, `mpv-unwrapped`, `libopenmpt`) and helper tools (`ffmpeg`, `poppler_utils`, `libarchive`).

```sh
nix build ./packaging/nix
nix run ./packaging/nix
```

## 5. Pre-Release Checklist

1. Bump `version` in `Cargo.toml`, update `Cargo.lock` (`cargo check`), and update the `<release>` entry in `packaging/cockpit.metainfo.xml`, `CHANGELOG.md`, and `packaging/arch/PKGBUILD*`.
2. Ensure CI (`Rust 1.95.0`, `Rust 1.96.0`, `Dependencies`) is green on `main`.
3. Run a dry-run of the `Release` workflow via `workflow_dispatch` and test the resulting `.deb`, `.rpm`, and `.AppImage` on clean VMs/containers.
4. Make the repository public (required for free GitHub Pages marketing site deployment and public GitHub Release downloads).
5. Tag and push `vX.Y.Z` to publish the release artifacts, then update the AUR `PKGBUILD`s and `site/index.html` download links.
