# Cockpit

A fast, keyboard- and mouse-friendly file manager for Linux, written in Rust with
[egui](https://github.com/emilk/egui). Its workspace model is built around split
panels with tabs, GoTo, a command palette, flattened search, an Inspector, batch
rename, and a searchable options window.

**The egui edition is the primary Cockpit application.** New features, polish and
performance work target this edition first. `cargo run`, `cargo build --release`
and `./packaging/install.sh` select it by default.

The optional GPUI edition is retained as an **experimental comparison build**.
It may lag behind in features, behavior and fixes; ongoing feature parity is not
a release requirement.

## Features

- **Workspace**: split panels horizontally and vertically, tabs per panel, tabs you can
  drag between panels or onto panel edges to create splits, reopening of closed tabs,
  saved layouts, and session restore.
- **Navigation**: back, forward, and up; clickable breadcrumbs. Click the path-bar
  background or press Ctrl+L to edit the location inline; Enter opens it, Escape
  cancels. Paths support `~`, `$VAR`, relative paths and file URIs. Enable **Path bar
  opens GoTo popup** in Options → Files for the alternative popup with completion,
  bookmarks, folder history, places and drives.
- **Recent files**: directly below Home, shows up to 1,000 files from the last 30 days,
  newest activity first (latest created, modified or accessed timestamp). Home is
  scanned in the background without following symlinks or crossing filesystem
  boundaries. Hidden application directories, XDG cache/config/data/state folders,
  recognized dependency/build output, hidden files, logs and temporary files are excluded
  even with Show Hidden enabled. Search-ignore settings also apply. This uses filesystem timestamps, so it cannot
  distinguish a person accessing a document from a program accessing it. Click Recent
  again or press F5 to refresh. Access timestamps depend on filesystem mount settings.
  File operations use the files' original locations; Recent itself is not a destination
  for new files or pastes. The separate sidebar folder history is unchanged.
- **Views**: Details (sortable columns plus background-computed folder sizes), List,
  Icons with thumbnails, an inline Tree, and Finder-style Columns (Ctrl+5). Grouping by type, date, or size. Zoom. Each
  folder or folder hierarchy can remember its own view preferences.
- **Long file names** in the egui views can give more room to the part that identifies
  a file. For example, a narrow tile can show `[Gr…mo 2] Go Race.mp3`. Hover over a
  shortened label for the full name. Renaming and searching use the original name.
- **Search**: fuzzy filtering as you type. **Expand** (Ctrl+E) flattens the whole tree
  below the current folder. Type filter with counts, and independent file and folder
  toggles.
- **Starred** files and folders: right-click → Add to Starred; open the Starred
  collection below Recent in the sidebar. Stars persist between launches and follow
  renames/moves performed in Cockpit. External renames are path-based and require starring the item again.
- **Inspector** (Space): image preview with fit, 1:1, zoom, pan, and EXIF orientation.
  Also text, hex, and folder previews, plus a properties table.
  SVG/SVGZ images rasterize again as you zoom (up to a 4096-pixel preview). Embedded images
  are supported; external linked assets are not loaded. 3D models (OBJ, ASCII/binary STL,
  PLY, glTF/GLB, 3MF and STEP) support drag-to-rotate, wheel zoom, Shift-drag pan, reset
  and wireframe. A "Show 3D model" checkbox (on by default, also in the toolbar) switches
  between the 3D preview and the file's contents. Previews show geometry without
  materials/textures (32 MiB, 100,000 vertices, 20,000 triangles maximum; polygons use
  fan triangulation, best suited to convex faces).
  glTF buffers are read only from the GLB itself, `data:` URIs or the model's own folder.
  STEP files (up to 64 MiB) are meshed in a separate, memory- and time-limited helper
  process; faces the mesher cannot follow are left out with a note, the file's text is
  shown instead when too many are, and assembly placements are not applied. A model that
  cannot be previewed shows its contents with the reason. Blender files show
  their saved thumbnail, including gzip/zstd-compressed files and old/new headers;
  this is not an interactive Blender scene, and files saved without a preview cannot
  display one. Blender itself is not needed.
  OTF, TTF and WOFF (version 1) fonts show a specimen with family/style information,
  letters, numbers and sample sentences without installing the font. Symbol fonts
  show their available characters. Font previews run in the background with a 32 MiB limit.
- **File operations**: copy, move, link, duplicate, trash, and delete run in the
  background with progress, conflict resolution, and undo. Clipboard interop with other
  file managers uses `x-special/gnome-copied-files`, so copy and paste work both ways
  with Nautilus and Dolphin. Drag and drop between panels, or onto a tab to drop into
  its folder (resting on a tab for a moment opens it). Dropping asks Move / Copy / Link
  in a menu at the pointer; hold Ctrl to copy, Shift to move or Alt to link directly, or
  pick a fixed default under Options → Files → When dropping files. Files dropped from other
  apps get the same menu, which shows where they come from: the other app names the paths,
  so Cockpit only copies them without asking when that option is set to Copy, and never
  moves them without asking.
- **New Document ▸** templates from `~/Templates`, as in Nautilus. Each subfolder becomes
  a submenu.
- **Scripts ▸** (Nautilus-compatible): executables in `~/.local/share/cockpit/scripts` or
  `~/.local/share/nautilus/scripts` run on the selection with the `NAUTILUS_SCRIPT_*`
  environment. Subfolders become submenus.
- **Archives**: Extract Here (smart: a single top-level item is extracted as-is, otherwise
  into a folder) and Compress… (zip, tar.gz, tar.xz, tar.zst, 7z) using the installed
  `bsdtar`, `tar`, `zip`, `unzip` or `7z`. These run as cancellable background jobs.
- **Trash**: dropping onto Trash in the sidebar trashes properly. Right-click Trash in the
  sidebar to empty it. Inside the trash you get Restore and Empty Trash, and undoing a
  trash restores the exact entry.
- **AppImages** run directly. If one is not executable yet, Cockpit asks whether to make it
  executable and run it.
- **Batch rename**: a live preview pipeline (find/replace, insert, remove, case,
  numbering, dates) with validation before anything touches the disk.
- **Command palette** (Ctrl+Shift+P / F1): every command, with descriptions and
  rebindable shortcuts.
- **Open With** using freedesktop `.desktop` entries. Open a terminal in the current
  folder.
- **Source control** (egui): opt in separately to Git, Jujutsu, Breezy and Mercurial
  under **Options → Integration**. Repository branch/bookmark/revision and local status
  appear in the folder footer; the inspector also shows status for selected files and
  subfolders. Requires `git`, `jj`, `brz` or `hg` on PATH. Checks run in the background,
  refresh every five seconds while displayed, and never fetch. Jujutsu uses the last
  snapshot without snapshotting live edits; it takes precedence in colocated repositories
  when enabled. Missing tools, timeouts and oversized output are reported as unavailable.
  Repository-level hooks and extensions, fsmonitor and Git filters (including Git LFS, so
  a just-touched LFS file can show as modified) are disabled for these checks;
  repositories whose config or branch references would still run commands or contact a
  remote are reported as unavailable instead.
- **Quick Access** sidebar: places, bookmarks, drives with usage bars and eject, and
  (optionally, **Options → Files → Show recent locations in sidebar**) recently visited folders.
- Themes (dark and light, plus custom JSON schemes in `~/.config/cockpit/themes`),
  density, fonts, and an animation toggle.

Enable **Performance overlay** in the main menu or Options to see process RAM (RSS),
estimated content/cache memory, and rendered FPS. The content estimate includes decoded
textures, file metadata, and preview text; it excludes GPU/decoder overhead and helper
processes. FPS measures actual redraws, so it is deliberately low while idle.

### File name display

In **Options → Files & Folders**, **Shorten shared name beginnings** is on by default.
It takes effect only when a label overflows. Grid uses both lines. List and Tree rows,
the Details Name column and each Finder-style column use their available width.
**Shared beginning: minimum files** defaults to **3**, and **Shared beginning: minimum
length** to **8** graphemes. The command palette can toggle shortening, switch modes
or open the two minimum settings.

Cockpit uses the longest beginning shared by the minimum number of visible names. It
prefers a break after whitespace, `-`, `_`, `.`, `]` or `)`, or between letters and digits.
A partially shared number stays with the title, including leading zeroes. Short prefixes
like `IMG_` and `Track ` fall below the default minimum. Alternate extensions of the
same stem alone do not trigger a shared stub. Tree siblings and individual columns
form separate groups.

The stub keeps two graphemes at either end, or three if the complete title still fits.
It also keeps surrounding brackets, separators and a trailing bracketed number. In
a very narrow space the prefix can shrink to a single ellipsis to leave room for the
title. These stub sizes are fixed.

**Long names** defaults to **Cut the end**. **Cut the middle (keep extension)** retains
the beginning and ending. Both modes reserve room for the extension on names whose
shared beginning was shortened. Hidden extensions stay hidden. Right-to-left and mixed
right-to-left names use the general rule, as do tab titles and the Inspector header.
Filter matches inside an ellipsis are hidden. Visible matches keep their highlighting.

## Experimental GPUI edition

An optional experimental interface uses Zed's GPUI. Both editions share the workspace,
filesystem operations, search, configuration model, thumbnail services, and media
player. The GPUI edition renders its own widgets, text, file views, dialogs, and
inspector; it does not embed an egui window.

```sh
cargo build --release --features gpui-ui --bins
./target/release/cockpit ~/Downloads       # egui
./target/release/cockpit-gpui ~/Downloads  # experimental GPUI
./packaging/install-gpui.sh               # optional separate launcher
```

GPUI uses `~/.config/cockpit-gpui`, seeded from the egui profile on first launch.
After that, settings and sessions are independent. `COCKPIT_CONFIG_DIR` overrides
this location for either edition. The original installer and default `cargo run`
still select egui.

The GPUI interface includes all five views, grouped/flattened search, tabs and
splits, drag and drop, file jobs and conflict decisions, undo, bookmarks, layouts,
templates, scripts, batch rename, permissions, settings and shortcut editing.
The inspector includes image zoom/pan, text, hex, folders, document/archive
previews, and embedded media with play/pause, seeking, volume, and **Keep playing
when changing files**. Preview formats and codecs use the same installed helpers
as the egui edition.

GPUI shapes and rasterizes text through its native Linux text stack. Antialiasing
is already enabled in egui too; differences in rasterization, hinting and layout
are why changing the UI toolkit can still change how text looks.

For repeatable checks in a graphical desktop session:

```sh
cargo test --bin cockpit
cargo test --features gpui-ui --bin cockpit-gpui
python3 scripts/gpui-smoke.py --binary target/release/cockpit-gpui
python3 scripts/compare-memory.py ~/Pictures --commands ViewGrid --trials 3
```

The smoke script uses disposable files and profiles and dispatches input inside
its own window. The comparison script alternates the two release editions using
the same folder and settings, samples `/proc/PID/smaps_rollup`, and saves raw
samples plus RSS/PSS/USS summaries. Measurements cover main-process host RAM,
not GPU memory or helper processes. A small CPU-side egui context remains in the
shared texture/service adapter; this compares the two complete applications,
not minimal toolkit demos. See [comparison notes](docs/gpui-comparison.md).

GPUI is pinned to 0.2.2 and gpui-component to the compatible 0.5.1 release.
`vendor/xattr` contains upstream xattr 0.2.3 with Linux/Android's obsolete
`ENOATTR` alias replaced by `ENODATA`, for compatibility with current libc.
Its upstream licenses are included.

## Build and install

### Requirements

- Rust 1.95 or newer (`rustup update stable`) and a C/C++ compiler.
- A Wayland or X11 desktop with OpenGL. The egui edition loads Wayland, X11,
  xkbcommon and GL libraries at runtime and needs no development headers to build.
- The experimental GPUI edition (`--features gpui-ui`) additionally needs `pkg-config`
  and the xkbcommon, xkbcommon-x11, fontconfig and freetype development files:

```sh
# Arch
sudo pacman -S --needed base-devel pkgconf libxkbcommon libxkbcommon-x11 fontconfig freetype2
# Debian/Ubuntu
sudo apt install build-essential pkg-config libxkbcommon-dev libxkbcommon-x11-dev \
  libfontconfig-dev libfreetype-dev
# Fedora
sudo dnf install gcc gcc-c++ make pkgconf-pkg-config libxkbcommon-devel \
  libxkbcommon-x11-devel fontconfig-devel freetype-devel
```

Optional tools, used only when present: `bsdtar` (libarchive), `tar`, `zip`, `unzip`,
`7z` and `unrar` for archives; libmpv for embedded playback; `ffmpeg` for audio
visualizations and video thumbnails; `pdftotext` (Poppler) for PDF text; freedesktop
thumbnailers for document previews; `git`, `jj`, `brz` or `hg` for source-control status.

### Build

```sh
cargo run --locked --release -- ~/Downloads        # run from the source tree
./packaging/install.sh                    # install to ~/.local (binary + .desktop entry)
./packaging/install.sh --default          # also make it the default handler for folders
```

Configuration lives in `~/.config/cockpit/`:

| File | Contents |
| --- | --- |
| `config.json` | Options and key bindings |
| `userdata.json` | Bookmarks, recents, layouts, folder view rules |
| `session.json` | Last workspace |

Saves are atomic, and a `.bak` copy of the previous version is kept.

## Safety

- Operations re-check each item's identity (device and inode) before changing it. If
  another program replaced a file after you selected it, Cockpit skips it.
- Moving across filesystems syncs the copies to disk before removing anything. A source
  that changed during the copy is kept.
- Overwritten items go to the trash, so Undo can bring them back.
- Undo checks the identity, size and modification time captured when a file was
  created and skips changed files.
- Previews never execute files. Image decoding is size-limited. Special files (FIFOs,
  devices) are never opened. Opt-in source control runs only the tools you installed and
  configured, never commands named by a repository's own config.

## Inspector previews

The inspector previews images, UTF-8 and BOM-marked UTF-16 text/source files, folders,
unknown binary files (hex), and these additional formats:

- **Video and audio**: an embedded player with Play/Pause, seeking, elapsed time and volume.
  Files load paused by default.
- **PDF**: a desktop thumbnail and extracted text from the first ten pages (no OCR).
- **Archives**: entry names without extracting files, including ZIP, tar, 7z, RAR, JAR,
  APK and EPUB where supported by `bsdtar`.
- **Other desktop formats**: installed freedesktop thumbnailers can supply previews for
  office documents, fonts and additional image formats.

Embedded playback requires **libmpv** (`libmpv.so.2`, usually supplied by the mpv or
libmpv package). It is loaded at runtime; other previews work without it. The player
uses a bounded software-rendered video surface (up to 960 × 640) and system audio.

Turn on **Keep playing when switching files** below the player or in Preferences →
Layout to audition a folder with arrow keys or clicks. Press Play once: each selected
media file then starts from the beginning. Press Pause to keep subsequent files paused.
Selecting a non-media file stops the previous sound but remembers the play state;
closing the inspector stops playback and resets it. The setting persists across app
restarts, but playback always starts paused in a new session.

PDF text requires `pdftotext` (Poppler); archive listings require `bsdtar` (libarchive).
Document thumbnails use installed desktop thumbnailers. Missing helpers and unreadable
files show an explanation; **Open externally** remains available in the toolbar.
Text helpers run in the background, cancel on selection changes, time out within ten
seconds, and limit output to 512 KB.

## Templates

Put any file in `~/Templates` (or wherever `XDG_TEMPLATES_DIR` points) and it appears
under **New Document** in the background context menu and in the palette command of the
same name. Subfolders become submenus. Hidden files and `*~` backups are ignored.

## Default key bindings (selection)

| Action | Keys |
| --- | --- |
| GoTo | Ctrl+L, Alt+D, Ctrl+P |
| Command palette | Ctrl+Shift+P, F1 |
| Filter / expand folder | Ctrl+F (or just type) / Ctrl+E |
| Inspector | Space |
| New tab / close / reopen | Ctrl+T / Ctrl+W / Ctrl+Shift+T |
| Split right / bottom | Ctrl+Shift+S / Ctrl+S |
| Rename / batch rename | F2 / Ctrl+F2 |
| Trash / delete permanently | Delete / Shift+Delete |
| Copy path | Ctrl+Shift+C |
| Hidden files | Ctrl+H |
| Views | Ctrl+1 … Ctrl+5 |
| Terminal here | F4, Ctrl+Alt+T |

You can rebind everything under Options → Key Bindings.

## Development

```sh
cargo test                                          # unit + headless UI tests
python3 scripts/gen-testdata.py /tmp/cockpit-testdata  # 100k-file synthetic tree
COCKPIT_TIMING=1 cargo run --release -- /tmp/cockpit-testdata/flat   # startup + slow-frame log
```

For visual checks, the app can drive itself and save a screenshot (see `src/automation.rs`):

```sh
XDG_CONFIG_HOME=/tmp/cfg COCKPIT_COMMANDS="ViewGrid,select:photo.png,ToggleInspector,wait:30" \
  COCKPIT_SCREENSHOT=/tmp/shot.png COCKPIT_EXIT=1 cargo run --release -- ~/Pictures
```

Steps include command ids, `wait:N`, `select:NAME`, `filter:TEXT`, `key:ctrl+C`,
`text:STR`, `click:X:Y`, `rclick:X:Y`, `dclick:X:Y`, `move:X:Y` and
`drag:X1:Y1:X2:Y2` (coordinates in points).

## Additional notes

Audio inspectors in both editions offer **None**, **Waveform**, and **Spectrogram**.
The view choice is remembered. A white playhead follows playback; click the picture
to seek (egui also supports dragging). In egui, scroll over the picture to zoom the time
axis around the pointer, Shift+scroll to pan, and double-click (or the reset button) to
show the whole track; once the view settles, the visible window is re-rendered sharply
at the picture's pixel width (while playing, the next page is rendered ahead, so following
the playhead stays sharp). A scroll bar under the zoomed picture pans it.
egui caches up to six whole-track pictures, including the current track, the audio file
under the pointer and the files one arrow-key press away (up/down in Details, all four
directions in Icons). Spare slots keep recently viewed tracks. Selecting a file with a cached picture displays
it immediately. Pictures cover the whole track. The spectrogram
uses logarithmic frequency and intensity, with low frequencies at the bottom.
Analysis uses a mono mix at 22.05 kHz (frequencies up to 11.025 kHz); waveform
amplitude uses a square-root scale to make quiet passages easier to see.
Analysis uses `ffprobe` to check the duration and `ffmpeg` to render the picture,
independently of playback. To bound analysis cost, tracks over 30 minutes show an explanation instead;
playback remains available. Analysis also has a 30-second timeout and a memory limit.

GPUI mouse-wheel scrolling uses compositor-paced easing when **Animations** is enabled.
Trackpad pixel scrolling remains direct; idle windows do not redraw continuously.

### Media memory benchmark

See [the repeatable media benchmark](docs/media-benchmark.md) for comparing egui and GPUI while scrolling real music/video folders, previewing media, and measuring memory retained after repeated browsing cycles. It records process-tree RAM and uses isolated settings and muted playback.

Places automatically includes `~/Applications` on Linux when that directory exists at launch.
Right-click a place and choose **Remove … from Places** to hide its shortcut.
Use **Options → Layout → Places → Restore default Places** to bring removed shortcuts back.
This does not delete folders or change bookmarks.

## License

Cockpit is released under the [Apache License 2.0](LICENSE). `vendor/xattr` keeps its
upstream MIT/Apache-2.0 licenses.

## Contributing and security

See [CONTRIBUTING.md](CONTRIBUTING.md) for development checks and pull-request
guidelines, [SECURITY.md](SECURITY.md) for private vulnerability reporting, and
[CHANGELOG.md](CHANGELOG.md) for changes toward the first release.
