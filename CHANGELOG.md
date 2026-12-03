# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## [Unreleased]

First public version (0.1.0), not yet tagged.

### Added

- egui file manager for Linux: split panels with tabs, GoTo, command palette,
  flattened search (Expand), Recent and Starred collections, and session restore.
- Details, List, Icons, Tree and Columns views with per-folder view preferences.
- Optional accent highlight for new and renamed entries in open folders, with a command-palette toggle.
- Per-folder Manual sort with drag or keyboard reordering in Details, List and Icons.
- Free placement in Icons, with optional snapping, spatial keyboard navigation and cleanup.
- Configurable shortening of repeated file name beginnings in all five egui file views,
  with a choice of end or middle elision and full names on hover.
- Inspector previews for images, SVG, text, hex, folders, PDF text, archives, fonts,
  3D models (OBJ, STL, PLY, glTF/GLB, 3MF and STEP, with a 3D/contents toggle; STEP is
  meshed in a resource-limited helper process), Blender thumbnails, and audio/video
  playback via libmpv with waveform and spectrogram views.
- Tracker modules (MOD, XM, S3M, IT and related formats) play through libopenmpt with a
  scrolling pattern view, per-channel level meters and mute, a clickable order list, and
  sample and instrument names. The pattern is compact by default (notes and instruments),
  and a Fit switch squeezes all channels into the Inspector.
- MIDI playback in the Inspector, with a configurable SF2 SoundFont, automatic
  discovery of nearby and installed banks, and a built-in synth with percussion.
- The Inspector shows an audio file's embedded cover art when no waveform or spectrogram
  is selected.
- Convert / Compress audio and video in the egui edition, with multi-file jobs,
  format, quality and resolution controls, audio extraction, live output names,
  cancellation, and trash-backed replacement with Undo.
- Trim ordinary audio and video in the egui Inspector. Drag the handles or enter
  times, preview the kept range, and save a fast stream copy or an exact re-encode.
- The egui audio Inspector keeps zoom controls in place when switching files, holds the
  previous picture while loading, and preloads cover art, waveform and spectrogram for
  the selected track. Neighboring tracks preload only the selected view.
- Follow playhead in the egui Inspector keeps zoomed waveforms and spectrograms centered during playback.
- Background file operations with conflict resolution, undo, and identity checks;
  trash integration; archive extract and compress; batch rename.
- Nautilus-compatible templates, scripts and clipboard; Open With via `.desktop` entries.
- Opt-in Git, Jujutsu, Breezy and Mercurial status.
- Experimental GPUI edition behind the `gpui-ui` feature.

### Fixed

- Refresh keeps the previous listing, folder preview and ready thumbnails visible until updated content arrives.
