Name:           filespace
Version:        %{?_version}%{!?_version:0.1.0}
Release:        1%{?dist}
Summary:        Fast, keyboard- and mouse-friendly file manager for Linux
License:        Apache-2.0
URL:            https://github.com/workspace-desktop/filespace

# build-rpm.sh brings the program and its files. (COPR and OBS build from source, which needs a
# %%build section and the source code as Source0.)
Requires:       glibc >= 2.35
# Loaded at run time, so not found by rpm; without them Filespace can't open a window on Wayland
# or X11. By library name: openSUSE's packages are called differently.
Requires:       libEGL.so.1()(64bit)
Requires:       libGL.so.1()(64bit)
Requires:       libwayland-client.so.0()(64bit)
Requires:       libwayland-egl.so.1()(64bit)
Requires:       libX11.so.6()(64bit)
Requires:       libX11-xcb.so.1()(64bit)
Requires:       libXcursor.so.1()(64bit)
Requires:       libXi.so.6()(64bit)
Requires:       libxkbcommon.so.0()(64bit)
Requires:       libxkbcommon-x11.so.0()(64bit)
# (also not by package name: Fedora's ffmpeg-free can't be installed beside RPM Fusion's ffmpeg)
Recommends:     libmpv.so.2()(64bit)
Recommends:     libopenmpt.so.0()(64bit)
Recommends:     /usr/bin/ffmpeg
Recommends:     /usr/bin/pdftotext
Recommends:     /usr/bin/bsdtar
Suggests:       git
Suggests:       p7zip
Suggests:       zip
Suggests:       unzip

# Pre-stripped Rust release binary; skip debuginfo package extraction.
%global debug_package %{nil}

%description
Filespace is a fast, keyboard-first file manager for Linux written in Rust.
It provides split panels, tabs, GoTo, a command palette, flattened search,
five file views, manual ordering and free icon placement, batch rename,
and a built-in Inspector for images, audio/video playback and trimming,
tracker modules, MIDI, 3D models, fonts, PDFs, archives, and code.

%install
install -Dm755 "%{_sourcedir}/filespace" "%{buildroot}%{_bindir}/filespace"
install -Dm644 "%{_sourcedir}/filespace.desktop" "%{buildroot}%{_datadir}/applications/filespace.desktop"
install -Dm644 "%{_sourcedir}/filespace.svg" "%{buildroot}%{_datadir}/icons/hicolor/scalable/apps/filespace.svg"
install -m644 "%{_sourcedir}"/filespace-*.svg "%{buildroot}%{_datadir}/icons/hicolor/scalable/apps/"
install -Dm644 "%{_sourcedir}/filespace.metainfo.xml" \
    "%{buildroot}%{_datadir}/metainfo/org.workspacedesktop.Filespace.metainfo.xml"
install -Dm644 -t "%{buildroot}%{_licensedir}/%{name}" "%{_sourcedir}/LICENSE" \
    "%{_sourcedir}/THIRD-PARTY-LICENSES.txt"
install -Dm644 "%{_sourcedir}/README.md" "%{buildroot}%{_docdir}/%{name}/README.md"

%files
%license %{_licensedir}/%{name}
%doc %{_docdir}/%{name}/README.md
%{_bindir}/filespace
%{_datadir}/applications/filespace.desktop
%{_datadir}/icons/hicolor/scalable/apps/filespace*.svg
%{_datadir}/metainfo/org.workspacedesktop.Filespace.metainfo.xml

%changelog
* Mon Dec 07 2026 Silas Vogt <45214305+SilasVogt@users.noreply.github.com> - 0.1.0-1
- First public preview release
