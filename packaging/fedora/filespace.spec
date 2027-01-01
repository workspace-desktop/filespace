# Fedora and openSUSE. packaging/obs/prepare.sh puts the version in, and makes the source
# archive with every crate. See packaging/README.md.
%global debug_package %{nil}
%global upstream @VERSION@

Name:           filespace
Version:        @RPM_VERSION@
Release:        1%{?dist}
Summary:        File manager with split panels, tabs and an Inspector for every file
License:        GPL-3.0-only
URL:            https://github.com/workspace-desktop/filespace
Source0:        filespace-v%{upstream}.tar.zst
ExclusiveArch:  x86_64 aarch64

BuildRequires:  cargo >= 1.95 gcc zstd
# (openSUSE refuses a package with a folder that no installed package owns, here that of the icons)
BuildRequires:  hicolor-icon-theme

# The program loads these itself, so rpm doesn't find them, and without them it can't open a
# window. By library, as openSUSE's packages have other names.
Requires:       libEGL.so.1()(64bit) libGL.so.1()(64bit)
Requires:       libwayland-client.so.0()(64bit) libwayland-egl.so.1()(64bit)
Requires:       libX11.so.6()(64bit) libX11-xcb.so.1()(64bit) libXcursor.so.1()(64bit) libXi.so.6()(64bit)
Requires:       libxkbcommon.so.0()(64bit) libxkbcommon-x11.so.0()(64bit)
Requires:       hicolor-icon-theme
# (also not by package: Fedora's ffmpeg-free can't be installed beside RPM Fusion's ffmpeg)
Recommends:     libmpv.so.2()(64bit)
Recommends:     libopenmpt.so.0()(64bit)
Recommends:     /usr/bin/bsdtar
Recommends:     /usr/bin/ffmpeg
Recommends:     /usr/bin/pdftotext
Recommends:     /usr/bin/7z
Suggests:       git unzip zip

%description
Filespace shows folders in split panels and tabs, finds files and commands by a few
letters, and renames many files at once. Its Inspector shows pictures, videos, music,
3D models, fonts, PDFs, archives and code without another program.

%prep
%autosetup -n filespace-v%{upstream}

%build
export CARGO_TARGET_DIR=$PWD/target
cargo build --release --locked --offline --bin filespace

%install
packaging/stage.sh %{buildroot} --bin target/release

%files
%license %{_datadir}/licenses/filespace
%{_bindir}/filespace
%{_datadir}/applications/filespace.desktop
%{_datadir}/icons/hicolor/scalable/apps/filespace*.svg
%{_datadir}/metainfo/org.workspacedesktop.Filespace.metainfo.xml
