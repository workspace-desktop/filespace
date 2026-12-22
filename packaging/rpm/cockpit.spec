Name:           cockpit-file-manager
Version:        %{?_version}%{!?_version:0.1.0}
Release:        1%{?dist}
Summary:        Fast, keyboard- and mouse-friendly file manager for Linux
License:        Apache-2.0
URL:            https://github.com/Silas-Vogt-Softwaresystem/Cockpit

# Binary and assets are staged by build-rpm.sh (or built from source on COPR/OBS).
Requires:       glibc >= 2.35
# Loaded at run time, so not found by rpm; without them Cockpit can't open a window on Wayland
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
Recommends:     mpv-libs
Recommends:     libopenmpt
Recommends:     ffmpeg-free
Recommends:     poppler-utils
Recommends:     bsdtar
Suggests:       git
Suggests:       p7zip
Suggests:       zip
Suggests:       unzip

# Pre-stripped Rust release binary; skip debuginfo package extraction.
%global debug_package %{nil}

%description
Cockpit is a fast, keyboard-first file manager for Linux written in Rust.
It provides split panels, tabs, GoTo, a command palette, flattened search,
five file views, manual ordering and free icon placement, batch rename,
and a built-in Inspector for images, audio/video playback and trimming,
tracker modules, MIDI, 3D models, fonts, PDFs, archives, and code.

Note: Named cockpit-file-manager to avoid colliding with Red Hat's Cockpit
web console package (cockpit / cockpit-files). Installs /usr/bin/cockpit.

%install
install -Dm755 "%{_sourcedir}/cockpit" "%{buildroot}%{_bindir}/cockpit"
install -Dm644 "%{_sourcedir}/cockpit.desktop" "%{buildroot}%{_datadir}/applications/cockpit.desktop"
install -Dm644 "%{_sourcedir}/cockpit.svg" "%{buildroot}%{_datadir}/icons/hicolor/scalable/apps/cockpit.svg"
install -m644 "%{_sourcedir}"/cockpit-*.svg "%{buildroot}%{_datadir}/icons/hicolor/scalable/apps/"
install -Dm644 "%{_sourcedir}/cockpit.metainfo.xml" \
    "%{buildroot}%{_datadir}/metainfo/io.github.silas_vogt_softwaresystem.Cockpit.metainfo.xml"
install -Dm644 "%{_sourcedir}/LICENSE" "%{buildroot}%{_licensedir}/%{name}/LICENSE"
install -Dm644 "%{_sourcedir}/README.md" "%{buildroot}%{_docdir}/%{name}/README.md"

%files
%license %{_licensedir}/%{name}/LICENSE
%doc %{_docdir}/%{name}/README.md
%{_bindir}/cockpit
%{_datadir}/applications/cockpit.desktop
%{_datadir}/icons/hicolor/scalable/apps/cockpit*.svg
%{_datadir}/metainfo/io.github.silas_vogt_softwaresystem.Cockpit.metainfo.xml

%changelog
* Mon Dec 07 2026 Silas Vogt <45214305+SilasVogt@users.noreply.github.com> - 0.1.0-1
- First public preview release
