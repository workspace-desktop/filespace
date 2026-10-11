# Cockpit

A fast, keyboard- and mouse-friendly file manager for Linux, written in Rust with
[egui](https://github.com/emilk/egui). Its workspace model is built around split
panels with tabs, GoTo, a command palette, flattened search, an Inspector, batch
rename, and a searchable options window.

## Features

- **Workspace**: split panels horizontally and vertically, tabs per panel, tabs you can
  drag between panels or onto panel edges to create splits, reopening of closed tabs,
  saved layouts, and session restore.
- **Navigation**: back, forward, and up; clickable breadcrumbs; and **GoTo** (Ctrl+L)
  with path completion, `~` and `$VAR` expansion, bookmarks, recents, places, and drives.
- **Views**: Details (sortable columns plus background-computed folder sizes), List,
  Icons with thumbnails, and an inline Tree. Grouping by type, date, or size. Zoom. Each
  folder or folder hierarchy can remember its own view preferences.
- **Search**: fuzzy filtering as you type. **Expand** (Ctrl+E) flattens the whole tree
  below the current folder. Type filter with counts, and independent file and folder
  toggles.
- **Inspector** (Space): image preview with fit, 1:1, zoom, pan, and EXIF orientation.
  Also text, hex, and folder previews, plus a properties table.
- **File operations**: copy, move, link, duplicate, trash, and delete run in the
  background with progress, conflict resolution, and undo. Clipboard interop with other
  file managers uses `x-special/gnome-copied-files`, so copy and paste work both ways
  with Nautilus and Dolphin. Drag and drop between panels.
- **New Document ▸** templates from `~/Templates`, as in Nautilus. Each subfolder becomes
  a submenu.
- **Scripts ▸** (Nautilus-compatible): executables in `~/.local/share/cockpit/scripts` or
  `~/.local/share/nautilus/scripts` run on the selection with the `NAUTILUS_SCRIPT_*`
  environment. Subfolders become submenus.
- **Archives**: Extract Here (smart: a single top-level item is extracted as-is, otherwise
  into a folder) and Compress… (zip, tar.gz, tar.xz, tar.zst, 7z) using the installed
  `bsdtar`, `tar`, `zip`, `unzip` or `7z`. These run as cancellable background jobs.
- **Trash**: dropping onto Trash in the sidebar trashes properly. Inside the trash you get
  Restore and Empty Trash, and undoing a trash restores the exact entry.
- **Batch rename**: a live preview pipeline (find/replace, insert, remove, case,
  numbering, dates) with validation before anything touches the disk.
- **Command palette** (Ctrl+Shift+P / F1): every command, with descriptions and
  rebindable shortcuts.
- **Open With** using freedesktop `.desktop` entries. Open a terminal in the current
  folder.
- **Quick Access** sidebar: places, bookmarks, drives with usage bars and eject, and
  recents.
- Themes (dark and light, plus custom JSON schemes in `~/.config/cockpit/themes`),
  density, fonts, and an animation toggle.

## Build and install

```sh
cargo run --release -- ~/Downloads        # run from the source tree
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
- Previews never execute files. Image decoding is size-limited. Special files (FIFOs,
  devices) are never opened.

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
| Views | Ctrl+1 … Ctrl+4 |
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

