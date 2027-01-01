# Filespace

A fast, keyboard- and mouse-friendly file manager for Linux, written in Rust with
[egui](https://github.com/emilk/egui). Its workspace model is built around split
panels with tabs, GoTo, a command palette, flattened search, an Inspector, batch
rename, and a searchable options window.

**The egui edition is the primary Filespace application.** New features, polish and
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
- **Highlight new files** briefly tints new and renamed entries in open folders with the theme accent (Options → Files).
- **Manual order** in View & Sort lets you drag between items in Details, List and Icons.
  Drop on the middle of a folder to put files inside it. Ctrl+Shift+Up and Ctrl+Shift+Down
  move the selection earlier or later. Tree and Columns display each folder’s saved order.
  Manual turns grouping off and ignores Folders first. Choosing a group restores Name sort.
  Filtered and virtual listings use name order. A folder starts in natural name order and
  gets a saved arrangement after its first reorder. New names appear at the end.
  The view choice follows the existing new-folder preference and saved folder view rules.
- **Free placement** in Icons → View & Sort keeps icons where you drop them. Drag a
  selection together. The outlined tiles show the landing positions. Drop on a
  folder’s icon or label to put files inside it. Snap to grid starts on and chooses
  a nearby free cell. Turn it off for fractional positions and overlapping icons.
  **Clean up** resolves overlaps around their current positions. **Clean up by name**
  lays out fresh rows. Shift-click follows reading order, arrows move spatially, and
  typing selects a name by prefix. Icon coordinates are stored in 1/256-cell units
  using the initial tile proportions, so zoom scales the layout and resizing preserves it.
  Newly arrived files take free cells after the existing rows. A drop from another app
  onto the canvas uses the release position once the copy, move or link completes.
- **Long file names** in the egui views can give more room to the part that identifies
  a file. For example, a narrow tile can show `[Gr…mo 2] Go Race.mp3`. Hover over a
  shortened label for the full name. Renaming and searching use the original name.
- **Search**: fuzzy filtering as you type. **Expand** (Ctrl+E) flattens the whole tree
  below the current folder. Type filter with counts, and independent file and folder
  toggles.
- **Starred** files and folders: right-click → Add to Starred; open the Starred
  collection below Recent in the sidebar. Every view shows which files have a star
  (Options → Files & Folders → Show stars on files). Stars persist between launches and follow
  renames/moves performed in Filespace. External renames are path-based and require starring the item again.
- **Folder icons** in your accent color, or in a fixed color or your desktop theme's own
  folders (Options → Appearance → Folder icons).
- **File icons** in the same style, with their own for about forty languages and formats,
  3D models, books, playlists and more. Files with a thumbnail show that instead. Options →
  Appearance → Filespace's file icons switches back to your desktop theme's.
- **Inspector** (Space): image preview with fit, 1:1, zoom, pan, and EXIF orientation.
  Also text, hex, and folder previews, plus a properties table.
  SVG/SVGZ images rasterize again as you zoom (up to a 4096-pixel preview). Embedded images
  are supported; external linked assets are not loaded. 3D models (OBJ, ASCII/binary STL,
  PLY, glTF/GLB, 3MF and STEP) support drag-to-rotate, wheel zoom, Shift-drag pan, an
  interactive orientation gizmo for view-space orbit/roll and axis snaps, reset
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
  Tracker modules (MOD, XM, S3M, IT and related formats) play with a scrolling pattern
  view: the playing row stays in the middle, each channel has a level meter and can be
  muted by clicking its header, and clicking a position in the order list jumps there.
  A Samples (or Instruments) tab lists the names, which often carry the author's message.
  Standard MIDI files play with a SoundFont or the built-in synth.
  OTF, TTF and WOFF (version 1) fonts show a specimen with family/style information,
  letters, numbers and sample sentences without installing the font. Symbol fonts
  show their available characters. Font previews run in the background with a 32 MiB limit.
- **Convert / Compress** audio and video from the file menu or command palette. Save a smaller video, extract its audio, or convert several tracks in one background operation.
- **File operations**: copy, move, link, duplicate, trash, and delete run in the
  background with progress, conflict resolution, and undo. Clipboard interop with other
  file managers uses `x-special/gnome-copied-files`, so copy and paste work both ways
  with Nautilus and Dolphin. Drag and drop between panels, or onto a tab to drop into
  its folder (resting on a tab for a moment opens it). Dropping asks Move / Copy / Link
  in a menu at the pointer; hold Ctrl to copy, Shift to move or Alt to link directly, or
  pick a fixed default under Options → Files → When dropping files. Files dropped from other
  apps get the same menu, which shows where they come from: the other app names the paths,
  so Filespace only copies them without asking when that option is set to Copy, and never
  moves them without asking.
- **New Document ▸** templates from `~/Templates`, as in Nautilus. Each subfolder becomes
  a submenu.
- **Scripts ▸** (Nautilus-compatible): executables in `~/.local/share/filespace/scripts` or
  `~/.local/share/nautilus/scripts` run on the selection with the `NAUTILUS_SCRIPT_*`
  environment. Subfolders become submenus.
- **Archives**: Extract Here (smart: a single top-level item is extracted as-is, otherwise
  into a folder) and Compress… (zip, tar.gz, tar.xz, tar.zst, 7z) using the installed
  `bsdtar`, `tar`, `zip`, `unzip` or `7z`. These run as cancellable background jobs.
  Split archives (`photos.zip.001`, `photos.part1.rar`) are extracted from any of their
  parts, and a `.zip` with `.z01` from the `.zip`, as long as all parts are in one folder.
  RAR archives need `unrar` (the one from RARLAB), or a `7z` that can read them. Disc images
  of Windows need `7z`, and most others `bsdtar`.
- **Trash**: dropping onto Trash in the sidebar trashes properly. Right-click Trash in the
  sidebar to empty it. Inside the trash you get Restore and Empty Trash, and undoing a
  trash restores the exact entry.
- **Programs and scripts**: opening an AppImage, a compiled program, a script or a launcher
  (`.desktop`) asks whether to run it or to open it in an application. You can skip the question
  for this file from then on, until it changes. A program that is not marked as executable yet
  gets that mark when it runs. Scripts run in a terminal window, which stays open to read what
  they print, or without one. For a launcher you see the command first. Options → Files &
  Folders → Offer to run scripts turns the question off for scripts and launchers.
- **Batch rename**: a live preview pipeline (find/replace, insert, remove, case,
  numbering, dates) with validation before anything touches the disk.
- **Command palette** (Ctrl+Shift+P / F1): every command, with descriptions and
  rebindable shortcuts. Ctrl+? shows all shortcuts in a window of their own.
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
- Themes (dark and light, plus custom JSON schemes in `~/.config/filespace/themes`),
  density, fonts, and an animation toggle. On the Workspace desktop, the default System
  scheme reads the Workspace theme itself, also one you wrote: colors, gradients, borders,
  light and corners of its windows, cards, menus and buttons. It follows the theme as soon as
  you switch, and is light with a light theme in dark mode too, like Workspace's own windows
  (Options → Appearance). Where a theme would hide text, Filespace takes its own colors. It also
  tries to keep the cursor and what is selected visible, but on some gradients no color is.

Enable **Performance overlay** in the main menu or **Options → Cache & Preloading** to see
separate resident RAM (RSS) for `filespace`, `filespace-cache`, and `filespace-media`, plus
estimated content/cache memory and rendered FPS. Decoding, thumbnailing, and audio visual
preloading run in the dedicated `filespace-cache` helper process bounded by **Keep max
content in RAM** (16–4096 MB), while active media playback runs in an on-demand
`filespace-media` process that exits when playback stops. Individual toggles under **Options
→ Cache & Preloading** control preloading alternate audio views, neighboring audio files,
hover previews, cursor-adjacent items, and folder preview collages. FPS measures actual
redraws, so it is deliberately low while idle.

### File name display

In **Options → Files & Folders**, **Shorten shared name beginnings** is on by default.
It takes effect only when a label overflows. Grid uses both lines. List and Tree rows,
the Details Name column and each Finder-style column use their available width.
**Shared beginning: minimum files** defaults to **3**, and **Shared beginning: minimum
length** to **8** graphemes. The command palette can toggle shortening, switch modes
or open the two minimum settings.

Filespace uses the longest beginning shared by the minimum number of visible names. It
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
./target/release/filespace ~/Downloads       # egui
./target/release/filespace ~/Downloads/a.pdf # its folder, with the file selected
./target/release/filespace-gpui ~/Downloads  # experimental GPUI
./packaging/install-gpui.sh               # optional separate launcher
```

GPUI uses `~/.config/filespace-gpui`, seeded from the egui profile on first launch.
After that, settings and sessions are independent. `FILESPACE_CONFIG_DIR` overrides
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
cargo test --bin filespace
cargo test --features gpui-ui --bin filespace-gpui
python3 scripts/gpui-smoke.py --binary target/release/filespace-gpui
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
Its upstream licenses are included. `vendor/pulldown-cmark` contains upstream
pulldown-cmark 0.13.6 without its tests and examples. A fix of two lines keeps the
title of a link with very many lines from taking minutes. `vendor/accesskit_unix`
contains upstream accesskit_unix 0.21.1 with two fixes of its version 0.22, so that
screen readers work with at-spi2-core 2.61 and newer, and one for rows that scroll out
of view and back, which Orca ignored.

## Install

Filespace is an early preview, so keep a backup of files that matter to you.

It is in the package repository of [Workspace](https://github.com/workspace-desktop/workspace),
so new versions come with the updates of your system. Run the commands for your system once.
If you already have Workspace from there, only the last line is needed.

Fedora 44:

```sh
sudo dnf config-manager addrepo --from-repofile=https://workspacedesktop.org/packages/workspace-fedora.repo
sudo dnf install filespace
```

openSUSE Tumbleweed, or Leap 16.1 with `workspace-leap.repo` in the first line:

```sh
sudo zypper addrepo https://workspacedesktop.org/packages/workspace-tumbleweed.repo
sudo zypper install filespace
```

Ubuntu 26.04 and Linux Mint 27:

```sh
sudo wget -O /etc/apt/sources.list.d/workspace-desktop.sources https://workspacedesktop.org/packages/workspace-ubuntu.sources
sudo apt update
sudo apt install filespace
```

Debian 13. If your account may not use `sudo`, become root with `su -` first and leave out every
`sudo`:

```sh
sudo wget -O /etc/apt/sources.list.d/workspace-desktop.sources https://workspacedesktop.org/packages/workspace-debian.sources
sudo apt update
sudo apt install filespace
```

Arch and CachyOS:

```sh
curl -fsS https://workspacedesktop.org/packages/workspace.asc | sudo pacman-key --add -
sudo pacman-key --lsign-key 640851E3AA19FBF54DA4DFDF39A4B71B221B4E0B
printf "\n[workspace-desktop]\nServer = https://workspacedesktop.org/packages/arch\n" | sudo tee -a /etc/pacman.conf
sudo pacman -Syu filespace
```

dnf and zypper show the key that signs the packages and ask if you trust it. It is
`6408 51E3 AA19 FBF5 4DA4 DFDF 39A4 B71B 221B 4E0B`.

NixOS 26.11 or newer, with flakes:

```sh
nix run github:workspace-desktop/filespace        # try it
nix profile add github:workspace-desktop/filespace
```

Any other system for x86_64 with glibc 2.35 or newer, such as Debian 12, Ubuntu 22.04 and 24.04
or Linux Mint 22: download the AppImage from the
[releases page](https://github.com/workspace-desktop/filespace/releases), make it executable and
open it. It doesn't update itself. `sha256sum --ignore-missing -c SHA256SUMS.txt` checks a
download.

To have other programs open folders with Filespace (with a package only, as the AppImage doesn't add
it to the menu):

```sh
xdg-mime default filespace.desktop inode/directory
```

`sudo dnf remove filespace`, `sudo zypper remove filespace`, `sudo apt remove filespace` or
`sudo pacman -Rs filespace` removes it again. Your settings stay in `~/.config/filespace` and
`~/.local/share/filespace`.

## Build from source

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
`7z` and `unrar` for archives; libmpv for embedded playback; libopenmpt for tracker
modules; `ffmpeg` for audio visualizations and video thumbnails, and both `ffmpeg` and
`ffprobe` for media conversion; `pdftotext` (Poppler) for PDF text; freedesktop
thumbnailers for document previews; `git`, `jj`, `brz` or `hg` for source-control status.

### Build

```sh
cargo run --locked --release -- ~/Downloads        # run from the source tree
./packaging/install.sh                    # install to ~/.local (binary + .desktop entry)
./packaging/install.sh --default          # also make it the default handler for folders
```

Configuration lives in `~/.config/filespace/`:

| File | Contents |
| --- | --- |
| `config.json` | Options and key bindings |
| `userdata.json` | Bookmarks, recents, layouts, folder view rules |
| `session.json` | Last workspace |

Saves are atomic, and a `.bak` copy of the previous version is kept. If a file or an entry in it
is damaged, Filespace copies the file to `<file>.invalid-<time>` and takes what can't be read from
the `.bak` copy.

Several windows can change options and bookmarks at the same time: a save keeps what the
other windows changed. Only the window opened first saves its tabs for the next start. The
`.lock` files keep windows from saving at the same moment.

Folder arrangements live in `$XDG_DATA_HOME/filespace/arrangements.json` (normally
`~/.local/share/filespace/arrangements.json`). Filespace remembers up to 2,000 folders with
up to 20,000 items each. The oldest arrangements expire first under the overall budget
of 200,000 name records and 24 MiB of encoded names and folder paths.

## Safety

- Operations re-check each item's identity (device and inode) before changing it. If
  another program replaced a file after you selected it, Filespace skips it.
- Moving across filesystems syncs the copies to disk before removing anything. A source
  that changed during the copy is kept.
- A copy gets its name once it is whole. Until then it is hidden, under a name that starts
  like `.photo.jpg.filespace-`. If Filespace or the computer crashes meanwhile, what is left
  under such a name is shown like any other file. On a network drive it can also belong to a
  copy that another computer is still making. Where things can't be renamed, on phones for
  example, a copy has its name from the start.
- Phones and cameras take `photo.jpg` and `Photo.jpg` for the same name, and replace the first with
  the second without a word. Filespace asks before that. It knows them if GNOME's gvfs shows their
  files, and renames things there with `gio`.
- Overwritten items go to the trash, so Undo can bring them back. Where there is none, Filespace asks
  whether to delete them for good.
- Undo checks the identity, size and modification time captured when a file was
  created and skips changed files.
- Previews never execute files. Image decoding is size-limited. Special files (FIFOs,
  devices) are never opened. Opt-in source control runs only the tools you installed and
  configured, never commands named by a repository's own config.

## Convert / Compress

Select one or more regular audio or video files, then choose **Convert / Compress…**
in the right-click menu or command palette. For video, choose H.264 or HEVC in MP4,
AV1 in WebM, or **Audio only**. MP3, Opus, FLAC and WAV are available for audio.
A mixed audio/video selection offers audio output. The dialog shows the encoders
installed with FFmpeg and remembers the settings used for your last conversion.

The resolution limit never enlarges a video. **Keep as is** copies every audio track.
If the container cannot hold the tracks or their codec, choose another format or
re-encode. MP3 and FLAC preserve embedded artwork. Opus can retain one cover up
to 16 MiB. WAV omits artwork. FLAC is lossless and WAV uses 16-bit PCM.

For a single file, the egui Inspector’s scissors button opens **Trim or convert**.
**Fast, no quality loss** copies the selected range into the source container. It cuts
at packet boundaries, so video can begin at the preceding keyframe. **Exact, re-encode**
cuts at the requested time and offers the same format, quality, resolution and audio
controls as Convert / Compress. Filespace selects Exact when Fast cannot retain the
source streams. Both modes require `ffmpeg` and `ffprobe`.

Conversions run one at a time in the file-operations panel. Cancel stops the active
encoder and skips the remaining files. Each completed file is synced before Filespace
publishes it beside its source. New copies use numbered names when needed.
**Replace the original** rechecks the original file's identity, size and modification
time and moves it to the Trash. If the source changed, the new extension would
collide, or the Trash is unavailable, Filespace keeps the original and saves a separate
copy. Undo trashes unchanged outputs and restores the original from its recorded
Trash entry.

## Inspector previews

The inspector previews images, UTF-8 and BOM-marked UTF-16 text/source files, folders,
unknown binary files (hex), and these additional formats:

- **Video and audio**: an embedded player with Play/Pause, seeking, elapsed time and volume.
  Files load paused by default. With the audio view set to **None**, the cover stored in
  the file is shown, if the desktop has an audio thumbnailer (such as ffmpegthumbnailer).
- **MIDI** files (`.mid`, `.midi`, `.kar`, and RIFF `.rmi`) play with the same transport
  and volume controls. The Inspector names the active instrument bank.
- **Tracker modules**: MOD, XM, S3M, IT, MPTM and the other formats libopenmpt reads, with
  pattern, sample and instrument views (see below).
- **Playlists**: `.m3u8` (HLS), `.m3u` and `.pls`. Song and channel lists show all their
  entries, with a search field for long ones. Click an entry to play it; songs and films
  continue with the next entry.
- **Markdown**: headings, lists and tables, with a toolbar button for the source text.
  Pictures next to the document are shown. Pictures from the web load when you click
  **Load** (see [Media from the web](#media-from-the-web)).
- **PDF**: a desktop thumbnail and extracted text from the first ten pages (no OCR).
- **Archives**: entry names without extracting files, including ZIP, tar, 7z, RAR, JAR,
  APK and EPUB where supported by `bsdtar`.
- **Other desktop formats**: installed freedesktop thumbnailers can supply previews for
  office documents, fonts and additional image formats.

Embedded playback requires **libmpv** (`libmpv.so.2`, usually supplied by the mpv or
libmpv package). It is loaded at runtime; other previews work without it. The player
uses a bounded software-rendered video surface (up to 960 × 640) and system audio. The
processor decodes the videos. With **Options → Layout → Decode videos on the graphics card**,
the graphics card does it where it can.

To trim ordinary audio or video, click the scissors in the Inspector toolbar. Drag
either handle, enter a time such as `1:23.4`, or seek and click **Set start** or
**Set end**. Dragging a handle pauses the player at that frame. Audio shows its
waveform while editing, including when another audio view is selected. **Play**
previews the kept range and pauses at its end.

**Save ⌄** saves in place or via **Save as copy** (`clip (trimmed).mp4` beside the source).
Replacing the original moves the previous file to the Trash and lets Undo restore it. The
options drawer shows a live estimated output size before encoding. Cancel, Esc, closing the
Inspector or changing the previewed file discards the edit.

Turn on **Keep view when switching files** in **Options → Layout** (on by default) to
preserve audio zoom and playhead-follow state, image zoom and pan, and 3D camera settings
when moving between files.

Turn on **Keep playing when switching files** below the player or in Preferences →
Layout to audition a folder with arrow keys or clicks. Press Play once: each selected
media file then starts from the beginning. Press Pause to keep subsequent files paused.
Selecting a non-media file stops the previous sound but remembers the play state;
closing the inspector stops playback and resets it. The setting persists across app
restarts, but playback always starts paused in a new session.

To choose MIDI instruments, enter an SF2 file path in **Options → Layout → MIDI
SoundFont**. Otherwise Filespace tries an SF2 with the same stem beside the song,
then the only SF2 in that folder, then installed banks in `soundfonts`, `sounds/sf2`,
and `sf2` under the XDG data directories and `/usr/share`. If none loads, the
built-in synth supplies simple melodic sounds and percussion. MIDI playback
accepts scores up to 16 MiB and 60 minutes, plus a two-second release tail.
The player keeps up to 220 MiB of the opening audio (about ten minutes) in an
anonymous file under `$XDG_CACHE_HOME/filespace`, using sparse storage for rests.
Later audio streams directly. Rewinding beyond the cached prefix re-renders from
the start. If disk caching is unavailable, playback and seeking still work.
Closing the stream releases its cache.

Tracker modules need **libopenmpt** (`libopenmpt.so.0`) as well as libmpv. It is loaded at
runtime: libopenmpt renders the song and libmpv plays the result, so the pattern view shows
exactly the row you hear, through tempo changes and pattern jumps. The **Pattern** tab shows note and instrument for every channel; **Compact** and **Fit**
sit on the right of the top tab row alongside the view tabs. Switch **Compact** off to add
the volume and effect columns (the volume column stays hidden for songs that never use it).
**Fit** squeezes every channel into the panel instead of scrolling sideways: it drops the
instruments, then shrinks the text, and songs with very many channels show their notes as
ticks. The **Samples** / **Instruments** tab flows into multiple columns automatically
without a vertical scrollbar. Row, order, pattern and instrument numbers are decimal, as in
OpenMPT.
Waveform and Spectrogram remain available as tabs. Modules are recognized by their file
header, so `go.mod` opens as text and a camcorder `.mod` stays a video. Files up to 64 MiB
are loaded; without libopenmpt, mpv plays the formats its FFmpeg build supports and the
pattern view is unavailable.

PDF text requires `pdftotext` (Poppler); archive listings require `bsdtar` (libarchive).
Document thumbnails use installed desktop thumbnailers. Missing helpers and unreadable
files show an explanation; **Open externally** remains available in the toolbar.
Text helpers run in the background, cancel on selection changes, time out within ten
seconds, and limit output to 512 KB.

### Media from the web

Type an `http://` or `https://` address in the location bar (Ctrl+L), or start
`filespace https://…`, to show it in the Inspector: live and recorded HLS streams, internet
radio, video, audio, playlists, pictures, text and Markdown. Cameras and live senders work
as well, with `rtsp://`, `rtsps://`, `rtmp://`, `rtmps://`, `srt://`, `udp://` and `rtp://`
addresses. There is no browser engine; a web page gets an **Open in browser** button instead.

Filespace asks before it connects, and names the server. The same question appears when you
play an entry of a playlist file that points to the web, and when an address turns out to lead
to another server. Once something plays, though, its server can send the player on to others
without another question. Tick **Never ask again** or change
**Options → Layout → Media from the web** (Ask first, Always connect, Off). Just selecting a
file never connects, not even with *Always connect*: a stream waits for **Play**, and
pictures in a Markdown file wait for **Load**. While something from the web is on show, a
globe in the Inspector toolbar says so.

Without your permission the tools that play files and make thumbnails cannot open network
connections, so a file cannot make them connect. If the system cannot block the network for
them, they do not start. (The exception is a `PULSE_SERVER` on another computer, where sound
itself needs the network; addresses in files stay blocked there too.) Pictures and text are
limited to 64 MB, checked against the system certificates, and kept in a temporary folder
only while they are shown.

## Templates

Put any file in `~/Templates` (or wherever `XDG_TEMPLATES_DIR` points) and it appears
under **New Document** in the background context menu and in the palette command of the
same name. Subfolders become submenus. Hidden files and `*~` backups are ignored.

## Default key bindings (selection)

| Action | Keys |
| --- | --- |
| GoTo | Ctrl+L, Alt+D, Ctrl+P |
| Command palette | Ctrl+Shift+P, F1 |
| All shortcuts | Ctrl+? |
| Filter / expand folder | Ctrl+F (or just type) / Ctrl+E |
| Inspector | Space |
| New tab / close / reopen | Ctrl+T / Ctrl+W / Ctrl+Shift+T |
| Split right / bottom | Ctrl+Shift+S / Ctrl+S |
| Rename / batch rename | F2 / Ctrl+F2 |
| Trash / delete permanently | Delete / Shift+Delete |
| Copy path | Ctrl+Shift+C |
| Hidden files | Ctrl+H |
| Views | Ctrl+1 … Ctrl+5 |
| Jump to the top / bottom of a folder | Alt+Shift+Up / Alt+Shift+Down |
| Terminal here | F4, Ctrl+Alt+T |

You can rebind everything under Options → Key Bindings.

## Development

```sh
cargo test                                          # unit + headless UI tests
python3 scripts/gen-testdata.py /tmp/filespace-testdata  # 100k-file synthetic tree
FILESPACE_TIMING=1 cargo run --release -- /tmp/filespace-testdata/flat   # startup + slow-frame log
```

For visual checks, the app can drive itself and save a screenshot (see `src/automation.rs`):

```sh
XDG_CONFIG_HOME=/tmp/cfg FILESPACE_COMMANDS="ViewGrid,select:photo.png,ToggleInspector,wait:30" \
  FILESPACE_SCREENSHOT=/tmp/shot.png FILESPACE_EXIT=1 cargo run --release -- ~/Pictures
```

Steps include command ids, `wait:N`, `select:NAME`, `filter:TEXT`, `key:ctrl+C`,
`text:STR`, `click:X:Y`, `rclick:X:Y`, `dclick:X:Y`, `move:X:Y` and
`drag:X1:Y1:X2:Y2` (coordinates in points).

## Additional notes

Audio inspectors in both editions offer **None**, **Waveform**, and **Spectrogram**.
The view choice is remembered. A white playhead follows playback; click the picture
to seek (egui also supports dragging). In egui, scroll over the picture to zoom the time
axis, Shift+scroll to pan, and double-click (or the reset button) to
show the whole track; once the view settles, the visible window is re-rendered sharply
at the picture's pixel width. A scroll bar under the zoomed picture pans it.
**Follow playhead** is on by default and centers the zoomed view during playback. Panning suspends it until you click the toggle, seek, or select another file.
The egui Inspector loads the selected view first, then prepares the track’s other views.
**None** shows embedded cover art when available. The file under the pointer and the
files one arrow-key press away (up/down in Details, all four directions in Icons)
are prefetched in the selected view only. The eight picture slots include these
neighbors and the current track. On a cache miss the previous picture stays dimmed
until the new view is ready. Tracker and MIDI files are skipped during prefetch. Explicit tracker waveform and
spectrogram views use libopenmpt PCM and the same cache and zoom controls. The spectrogram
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

Copyright 2026 Silas Vogt. Filespace uses GPL-3.0-only, as the Workspace desktop does, and comes
without any warranty. See [LICENSE](LICENSE). The versions up to 1 Alpha 3 are available under the
Apache License 2.0.

`vendor/xattr` and `vendor/accesskit_unix` keep their upstream MIT/Apache-2.0 licenses, and
`vendor/pulldown-cmark` its MIT license.

## Questions, bugs and ideas

Ask questions, report bugs and suggest ideas in
[Discussions](https://github.com/workspace-desktop/filespace/discussions). The
[issues](https://github.com/workspace-desktop/filespace/issues) list known problems and
planned changes. For a bug, include the version, your distribution and desktop, and the
steps to reproduce. Report security problems [in private](SECURITY.md).

## Contributing and security

See [CONTRIBUTING.md](CONTRIBUTING.md) for development checks and pull-request
guidelines, [SECURITY.md](SECURITY.md) for private vulnerability reporting, and
[CHANGELOG.md](CHANGELOG.md) for the changes in each version.
