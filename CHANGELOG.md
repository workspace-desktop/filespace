# Changelog

All notable changes to this project are documented here. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/).

## 1 Alpha 4 (1-alpha.4) - 2027-01-01

### Added

- "Keyboard Shortcuts" in the main menu (`Ctrl+?`) shows all keys in a window of their own, with a
  search. They are the ones you have now, and a click on a command leads to where you change its keys.

### Changed

- "About Filespace" has the version, links, the license and a button that copies what a report about
  a problem needs. The shortcuts that were in there have their own window.
- Filespace is under the GNU General Public License, version 3, from this version on, as the Workspace
  desktop is. The versions up to 1 Alpha 3 stay under the Apache License 2.0.

### Fixed

- A sentence in a window, a tooltip or the options no longer leaves its last word alone on a line.
- `filespace FILE` opens the folder that the file is in and selects it. It said that the folder can't
  be read.
- In the Workspace desktop, the app icon has the accent color of the desktop. It was always red.
- The view options stay where they are while you change something in them. Going from "Free
  placement" to "Flowing" moved them to the side of their button if there was too little room below.
- Screen readers say the names of all buttons, fields and lists in the window, in the options, in
  Batch Rename and in the Inspector. Most buttons are only an icon, and had none.
- A single letter that is set as the key for a command is no longer typed into the field as well.
- A key that is still held, such as Enter, isn't taken for the new key of a command in the options.
- A double click on the × of a key in the options no longer removes the key after it as well.
- After ejecting a drive, the message that it can be removed also shows while the sidebar is hidden.
- While the best match comes first, as the filter has text, the heading "Name" shows a magnifying glass
  instead of the arrow for A to Z, and a click on it no longer turns the order around for later.
  "Sort By" in the right-click menu has no arrow then, and nothing chosen while icons are placed freely.
  "A → Z" and "Z → A" in the view options are off meanwhile.
- The faint arrow on the heading of another column shows the order that a click gives. It always pointed
  up, also where the largest or the newest files come first.
- "Sort by" works in a folder with free placement while a filter is on, and so do the headings with
  Expand. Without the filter, the icons are back where they were put. Recent, Starred, the trash and
  very large folders follow "Sort by" as well if free placement is the usual view.
- Groups that are collapsed in the Details view no longer hide their files in the other views, which
  have no headings to open them again.
- In the Tree view, Down or Enter in the filter no longer selects the first file if the selected one is
  in an expanded folder.
- In the Tree view, the cursor goes to the next file after one in an expanded folder was deleted. It
  went to the first one of the whole list, which Delete would have moved to the trash next.
- The headings of the groups stay when all of them are collapsed. The folder looked empty then, and
  nothing could be opened again.
- Large videos play smoothly in the Inspector, such as 4K with 60 pictures per second. Options →
  Layout → "Decode videos on the graphics card" takes the work off the processor. It is off at
  first, as some drivers show broken pictures.
- If the player crashes, the Inspector says so instead of showing a still picture.
- Screen readers notice Filespace on current systems (with at-spi2-core 2.61 or newer, since autumn
  2026). They said nothing at all there.
- Filespace could end suddenly while a screen reader was running, such as after Escape in "Go to" with
  the list of types open behind it.
- On a computer with a touch screen, a click right beside a file that is lost, as the list scrolls away
  under the button, no longer leaves another file selected for Delete.
- Files that are dropped right beside a folder while the list scrolls no longer go into that folder.
- Screen readers say which file or folder the arrow keys are at, its place among the others and
  whether it is selected. They also say the chosen row in the command palette and other lists.
- Two files of a `.tar` whose names become the same one when it is extracted, such as `A: x.txt` and
  `B: x.txt`, both come out if GNU tar is there and the drive can hold both. Otherwise Filespace says
  that files are missing. One replaced the other without a word. That can still happen in a few unusual
  ones where the files can't be counted, such as with `..` in a name.
- When a split archive is extracted on a drive such as sshfs, the file that its parts were joined into
  is no longer emptied before it is deleted. That could have hit another file there.

## 1 Alpha 3 (1-alpha.3) - 2026-12-31

### Added

- Files and folders with a star show it in every view: as a badge on the icon in the Icons view,
  and after the name in the others, or on the icon if there is little room. Options → Files &
  Folders → "Show stars on files" turns it off.
- Two buttons below the files jump to the top and the bottom of a long folder. `Alt+Shift+Up` and
  `Alt+Shift+Down` do the same, and what is selected stays. Options → Layout → "Jump buttons"
  turns the buttons off.
- Options → Appearance → "Wide scroll bars": always show them, and wide.
- A menu that is too high for the window opens at its full height and reaches past the edge of the
  window, and so do the menus in it. It only scrolls if it is higher than the screen, or if the
  desktop doesn't let it past the window. Options → Appearance → "Menus past the window" turns it
  off.

### Changed

- The arrow on the icon of a link is at the bottom left now, as the star is at the bottom right.
- Scroll bars are easier to grab: more room around them reacts to the pointer, without covering
  files, and the handle no longer gets tiny in long folders.

### Fixed

- The ring in place of the eject button turns while a drive is being ejected. It stood still.
- On X11, a key that is still held down from another window, such as Enter, no longer opens a file
  or answers a question when Filespace gets the keyboard.
- A file with a star that is renamed in Filespace stays in the Starred list. Files that were lost
  from the list that way are in it again.

## 1 Alpha 2 (1-alpha.2) - 2026-12-31

### Changed

- "Free placement" is gray where it can't be used, such as in a folder with more than 20,000
  files, and its tooltip says why.
- Menu items that are on only have a check mark, and no colored background it was hard to see on.

### Fixed

- If files were dropped twice, a double click or a held key could answer the menu for the
  second drop before it was read.
- Folders with very many files scroll smoothly while something is selected. With 100,000 files,
  a frame took 25 ms, or 55 ms with the Inspector open, and now takes less than 8 ms.
- The size of a selected folder at the bottom follows when it is counted later.
- A slow or sleeping drive with your settings no longer makes the window stutter.
- Making a ZIP with 7-Zip no longer waits forever if there is a named pipe in the folder. Pipes,
  sockets and devices are left out, also of a .7z, as with the other programs.
- A .7z that is made without 7-Zip no longer loses files whose names aren't UTF-8, or links to
  them. Filespace says so instead, and proposes another format.
- The sidebar has plain icons again with icon themes that only change the color of the folders,
  such as the one of Linux Mint.

## 1 Alpha (1-alpha) - 2026-12-30

The first version for everybody.

### Added

- egui file manager for Linux: split panels with tabs, GoTo, command palette,
  flattened search (Expand), Recent and Starred collections, and session restore.
- Filespace's own folder icon in the desktop accent color, with nine fixed colors and the
  desktop theme's folder as options (Options → Appearance → Folder icons).
- File icons in the style of the folder icon, for 26 kinds of files and 40 languages and
  formats, with the desktop theme's as an option.
- On the Workspace desktop, the System color scheme matches the Workspace theme, shipped or
  your own, and changes with it. Options → Appearance → Match the Workspace theme turns that
  off.
- Without rounded corners (Options → Appearance → Rounded corners), rows, buttons and
  selections are square as well.
- Details, List, Icons, Tree and Columns views with per-folder view preferences.
- `filespace --select FILE…` opens the folder of a file with the file selected, for other programs that
  show where something is. If the files are in several folders, each folder gets a tab.
- `filespace --version` and `filespace --help`.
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
- Media from the web in the Inspector: type an address in the location bar to play HLS
  streams, internet radio, cameras (RTSP), RTMP, SRT, UDP and RTP streams, video and audio, or
  to show pictures, text and Markdown. Filespace asks before connecting (Options → Layout →
  Media from the web), never connects just because a file is selected, and shows a globe
  while something comes from the web.
- Song and channel lists (`.m3u`, `.m3u8`, `.pls`) show their entries in the Inspector, with
  search. Click one to play it; songs and films continue with the next.
- Formatted Markdown in the Inspector, with its pictures, a toolbar button and an option for
  the source. Pictures from the web load on request.
- The Inspector shows an audio file's embedded cover art when no waveform or spectrogram
  is selected.
- Convert / Compress audio and video in the egui edition, with multi-file jobs,
  format, quality and resolution controls, audio extraction, live output names,
  cancellation, and trash-backed replacement with Undo.
- 3D Inspector orientation gizmo with animated axis snaps, view-space orbit/roll, and a
  visibility toggle in Options and the Command Palette.
- Trim ordinary audio and video in the egui Inspector with a zoomable waveform timeline,
  Save ⌄ dropdown (Save / Save as copy), live estimated file size, and fast stream copy or
  exact re-encode.
- **Keep view when switching files** setting (Options → Layout) preserving audio zoom/follow,
  image zoom/pan, and 3D camera state across file switches.
- Isolated `filespace-cache` and `filespace-media` helper processes for content decoding,
  preloading, and active media playback, keeping the main `filespace` process lean and making
  memory attribution clear in system monitors and the Performance overlay.
- **Options → Cache & Preloading** tab with an editable **Keep max content in RAM** budget
  (dynamically scaling preload depth) and toggles for alternate audio views, neighboring
  audio files, hover preloading, cursor-neighbor preloading, and folder previews.
- The egui audio Inspector keeps zoom controls in place when switching files, holds the
  previous picture while loading, and preloads cover art, waveform and spectrogram for
  the selected track. Neighboring tracks preload only the selected view.
- Follow playhead in the egui Inspector keeps zoomed waveforms and spectrograms centered during playback.
- Background file operations with conflict resolution, undo, and identity checks;
  trash integration; archive extract (also split archives) and compress; batch rename.
- Nautilus-compatible templates, scripts and clipboard; Open With via `.desktop` entries.
- Opening a program, an AppImage, a script or a launcher (`.desktop`) asks whether to run or open
  it. Scripts run in a terminal window that stays open, if you like. Options → Files & Folders →
  Offer to run scripts.
- Opt-in Git, Jujutsu, Breezy and Mercurial status.
- Experimental GPUI edition behind the `gpui-ui` feature.

### Fixed

- What is cut off has one tooltip, with all of it. The title of a job, a path in the Inspector and
  other texts had two of the same, and names in lists, menus and columns had none. Buttons that are
  switched off have theirs, too, and the one of a tab no longer stays when the pointer moves to its X.
- If you give the keys of one command to another, menus, tooltips and the Command Palette no longer show
  them for the first one.
- The options record a key together with Ctrl, Alt or Shift. Until now, Ctrl alone was taken for the key.
- Plus, Equals and Minus are the same keys with and without Shift in the options, too, so you see if another
  command has them.
- Alt+Up in "Go to" goes to the folder above. Until now, it only chose another row of the list.
- A mouse button with Ctrl, Alt or Shift runs the command that you gave it, and no longer that of the
  button alone.
- Bookmarks, stars, folder views and open tabs are saved, also if one of them, or a folder visited
  lately, has a name that isn't UTF-8 (old ones in Latin-1, for example). Until now, that was an error
  and nothing was saved any more.
- A copied file or folder gets its name once it is whole. A crash used to leave a part of it
  behind that looked finished. What a crash leaves under a temporary name is shown now.
- On phones and cameras, a file no longer replaces another one without a question. A phone takes
  `photo.jpg` and `Photo.jpg` for the same name, and Filespace didn't know that: copying the second one
  there replaced the first, and renaming `photo.jpg` to `Photo.jpg` deleted it. Moving a file to another
  folder on the phone could replace one there, too, if it got another name on the way.
- What is moved to a phone, or to a Windows share that GNOME shows as a folder, no longer stays on the
  computer as well, and copies there end without a warning for each file. Folders on a phone can be
  renamed if `gio` is installed. A phone keeps neither the permissions nor the dates of files. Archives
  can't be extracted there, and Filespace says so at once.
- Overwrite works on phones and in GNOME's network folders. They have no Trash, so Filespace asks about
  deleting the old file for good.
- Renaming or moving a file on a drive mounted with sshfs no longer leaves the old name there, too.
- A link that is copied to a drive mounted with sshfs no longer changes the date of the file it leads
  to, one that leads nowhere can be moved there, and links on a Mac's drive can be renamed.
- What another computer, or a program on the server, has just saved on a network drive no longer gets
  lost when Filespace gives that file another name, moves it to another drive, or replaces or deletes it
  for good.
- Moving a file over another one on a Samba share, or exchanging the names of two there, no longer
  hides it from Windows.
- Copies from an NFS 4 drive with access lists no longer end with a warning for each file, only for
  those that others may use in another way than the original.
- Nothing stays behind when Compress is canceled. `zip` used to leave an unfinished file in the folder.
  On a drive where everyone can write to every folder, nobody else can make it overwrite one of your
  files, or copy one into the archive.
- An archive has everything that was chosen, or there is an error. A ZIP or 7z archive could lack
  what could not be read, or have only a part of it, and counted as done. And 7-Zip packs links as
  links.
- Extracting `photos[1].zip` no longer extracts `photos1.zip` instead if that is there, too. `unzip`
  took such a name for a pattern, and so did `unrar` and 7-Zip if there was a `*` or `?` in it.
- RAR archives need `unrar`, or a 7-Zip that can read them. `bsdtar` extracts only the first part of
  `x.rar` with `x.r00` and so on, and doesn't notice that an archive is damaged, and that counted as
  done. So did unrar-free, which is called `unrar` on some systems (Fedora has it by that name). It
  isn't used any more.
- A compressed tar archive (`.tar.gz`, `.tar.xz` and so on) that is damaged is an error. `bsdtar`
  doesn't compare what it extracts with the checksum in a `.tar.gz`, and sometimes stops before it
  gets to the one in the others. So something wrong could come out, and that counted as done. Now
  `gzip`, `xz`, `bzip2` or `zstd` reads all of it first. If something else is behind the compressed
  data, that is an error as well: it can be a damaged part of the archive.
- A tar archive is an error if `bsdtar` can't read what it says about one of the files. That file was
  just missing. The same goes for one that is cut off in the middle of what it says about a file: GNU
  tar took that for the end.
- An archive that another program replaces or changes while it is being extracted is an error.
- A ZIP without its end is an error, for example after a download that broke off. `bsdtar` extracted
  it, but made small text files of the links, and that counted as done. If `bsdtar` doesn't find
  the list of files in a ZIP that is whole, or doesn't know what kind of file one of them is,
  `unzip` extracts it. The same goes for a ZIP whose list wrongly says that a file is empty:
  `bsdtar` believed that.
- A ZIP is an error if its list has two files in the same place, or a file where another one is,
  because a number in it is damaged. `bsdtar` left out one of them, and `unzip` could make an empty
  file of it.
- A RAR archive that is cut off exactly between two files is an error. `unrar` extracted the first
  ones and said that all was well. (Not in the older format, RAR 4, which doesn't always say where
  it ends.)
- A RAR archive in that older format is an error if what it says about one of its files is damaged.
  `unrar` could leave out that file, and 7-Zip that one and all behind it, and both said that all
  was well.
- Both checks look at every volume of a RAR archive, also if they are called `x.rar`, `x.r00` and so
  on.
- A RAR archive behind a program that extracts it only goes to `unrar` or 7-Zip now, like the others.
  `bsdtar` doesn't compare its checksums.
- One wrong bit can make the name of a file in a ZIP that of another one. The programs then replaced
  one of them with the other and didn't mention it. Filespace compares the two places that have the
  name, and takes the program for which no file is lost, or says that the ZIP is damaged.
- Some programs change the names in a ZIP: `bsdtar` makes `a/b` of `a\b`, for example, and `unzip`
  makes `a` of `a;1`. If two files had the same name then, one of them was gone. Another program
  extracts such a ZIP now, and also one with a file that a program would take for a folder or for the
  name of a drive. And Filespace counts what came out: if a file is missing, that is an error.
- A ZIP is an error if `unzip` made an empty file because it doesn't know how that one is compressed,
  or made a path shorter because it was too long. It only calls that a warning.
- A ZIP with more than 3.5 million files and folders isn't extracted, as the list of them would fill
  the memory.
- Files are extracted in a folder that only the user can open, and moved to their place once all of
  them are there. In a folder where others may write as well, somebody could put a link in between,
  and `unzip` would have written to where it leads.
- An archive can be extracted if the only folder in it can't be written to. That was an error
  ("Permission denied").
- A disc image (`.iso`) is extracted with all of its files and links, or there is an error. `bsdtar`
  doesn't read UDF: from most images of Windows, only a note came out, and from some others a file of
  more than 4 GB without its end. 7-Zip makes empty files of the links in many. Nothing said so.
  Images of Windows need 7-Zip now, and those made for Unix need `bsdtar`.
- A ZIP with links that is extracted to a drive that can't hold them (many USB sticks) is an error if
  `unzip` does it, as with the other programs. The links were just missing.
- A copy, a new file, an archive or an extracted file that doesn't fit on a network drive is an
  error. Such a drive takes the data, and only says so when the file is closed. Nobody asked, so a
  file without its end counted as done.
- A huge record in the Trash of a shared drive no longer fills the memory.
- Emptying the Trash shows how far it is, like the other file operations, and can be canceled. There was
  nothing to see until it was done. What gets into the Trash after the question stays there.
- A folder that was restored while the Trash was being emptied could lose its files. Now it can't be
  restored while it is being deleted, and if another program does that, the rest of it stays.
- If a move to another drive could not remove all of the original, Undo says that it leaves this
  item where it is. It used to report success, or to undo the operation before.
- Properties changes one permission at a time and leaves alone what another program has changed
  meanwhile. It no longer changes another file that has got the name of the one shown.
- Several windows no longer overwrite each other's options, bookmarks and folder views, and only
  the first one saves its tabs. A damaged settings file is copied aside and replaced by its
  backup instead of the defaults.
- `.m3u8`, `.m3u` and `.pls` playlists play in the Inspector, with picture. They used to fail
  when their parts were local files, and connected without asking when they were not.
- When the computer is slow for a moment, a quick drag takes the file it began on, and Delete
  the one that was selected when the key was pressed.
- Media files can no longer make the playback process connect to the web by themselves.
- Dragging a line between two columns in Details moves that line with the pointer, in narrow
  panels too. The columns next to it change, and the others keep their width.
- The edges of the sidebar, the Inspector and its properties can be dragged from both sides,
  and the sidebar and Inspector sizes in Options take effect.
- A small window no longer makes the sidebar and the Inspector narrower for good. They get their size back
  as soon as there is room. Nor does a light strip reach out of the window's round corners there.
- A hostile font can no longer end Filespace: the preview helper draws its letters, as it does with
  pictures. Half-transparent parts of previews are no longer too dark.
- Refresh keeps the previous listing, folder preview and ready thumbnails visible until updated content arrives.
- On Wayland, the window opens in its full size on a screen with a scale such as 125% or 150%, or as
  large as the screen if that is smaller. It used to be much smaller.
- In a list of a Markdown file, each paragraph starts on a new line, and what comes after a code block
  can be seen.
- Lazy per-script fallback font loading and glibc malloc arena/trim tuning cut startup and
  steady-state RAM usage.
- A double click may take as long as the desktop allows, 0.4 seconds or what you set there. It
  was 0.3 seconds. After opening a folder, the next quick double click works as well.
- Ctrl+C, Ctrl+X and Ctrl+V copy, cut and paste files, and Ctrl+Shift+C and Ctrl+Alt+C
  copy their paths. Before, only the menu did.
- While a dialog is open, the keys are for the dialog. Escape closes it instead of clearing the
  selection behind it, and a question that comes up by itself no longer finishes a half-typed name.
- A damaged `file://` address on the command line no longer ends Filespace.
- On a Workspace desktop whose windows are light, Filespace is light as well.
- In a narrow panel, the buttons above and below the files no longer cover each other. Those that
  don't fit are left out; the view button and the panel menu are always there.
- In a narrow path bar, Home shrinks to its icon before the names of folders are cut off.
- In Columns, the chosen file stays in view in a long folder.
- Previews of texts, bytes and folders in the Inspector use the whole height. The last lines of a
  short text were only there after scrolling.
- For a folder, the Inspector counts the files and folders that it lists, and says how many are hidden.
- Filter By Type (Ctrl+Shift+F) opens the list of file types. It only went to the filter box. The
  panel menu has it as well.
- On openSUSE, a btrfs disk is one drive in the sidebar and in GoTo. Each of its subvolumes, such as
  `/home`, `/opt` and `/srv`, was one before.
- With the System color scheme, the small signs for folders have the color of the folder icons.
- The usual tracker modules have the music icon, `.mod` as well. `go.mod` has the one for Go.
- `packaging/install.sh` writes the installed binary's absolute path into user-local
  `.desktop` files so desktop launchers do not pick up an older system-wide binary.
  It writes quotes only where the path needs them. `xdg-open` skips launchers that have some
  on desktops it doesn't know, so folders opened in another program even though Filespace was the
  default.
- On desktops that `xdg-open` doesn't know (Workspace, Hyprland, Sway, niri, COSMIC and others),
  files open in the application for their type, or you choose one. Some used to open in the web
  browser, or in an editor for the terminal without a terminal, where nobody saw it. "Open With"
  goes by the same rule for the default.
