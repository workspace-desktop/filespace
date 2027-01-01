//! Command registry (design doc 6.9): one source of command identity for the palette,
//! menus, and key bindings. `CommandId`s carry no payload and act on the focused
//! panel/tab; `Action`s carry payloads and are emitted by UI code.

use crate::workspace::{Destination, PanelId, TabId};
use egui::Key;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::path::PathBuf;

macro_rules! commands {
    ($( $id:ident => ($cat:literal, $label:literal, $desc:literal, [$($key:literal),*]) ),* $(,)?) => {
        #[derive(Clone, Copy, Debug, PartialEq, Eq, Hash, PartialOrd, Ord, Serialize, Deserialize)]
        pub enum CommandId { $($id),* }

        impl CommandId {
            pub const ALL: &'static [CommandId] = &[$(CommandId::$id),*];
            pub fn category(self) -> &'static str { match self { $(CommandId::$id => $cat),* } }
            pub fn label(self) -> &'static str { match self { $(CommandId::$id => $label),* } }
            pub fn description(self) -> &'static str { match self { $(CommandId::$id => $desc),* } }
            pub fn default_keys(self) -> &'static [&'static str] { match self { $(CommandId::$id => &[$($key),*]),* } }
        }
    };
}

commands! {
    // Navigation
    GoBack => ("Navigation", "Back", "Go to the previous location in this tab's history", ["Alt+Left", "Backspace", "Mouse4"]),
    GoForward => ("Navigation", "Forward", "Go to the next location in this tab's history", ["Alt+Right", "Mouse5"]),
    GoUp => ("Navigation", "Up", "Go to the parent folder", ["Alt+Up"]),
    GoHome => ("Navigation", "Home Folder", "Go to your home folder", ["Alt+Home"]),
    GoTo => ("Navigation", "GoTo", "Edit the location, or open GoTo if enabled in settings", ["Ctrl+L", "Alt+D", "Ctrl+P"]),
    JumpToTop => ("Navigation", "Jump To Top", "Go to the top of the folder (Home also selects the first item)", ["Alt+Shift+Up"]),
    JumpToBottom => ("Navigation", "Jump To Bottom", "Go to the bottom of the folder (End also selects the last item)", ["Alt+Shift+Down"]),
    OpenItem => ("Navigation", "Open", "Open the selected items (enter folders, launch files)", ["Enter"]),
    OpenInNewTab => ("Navigation", "Open In New Tab", "Open the selected folder in a new tab", ["Ctrl+Enter"]),
    OpenInSplitRight => ("Navigation", "Open In Right Split", "Open the selected folder in a new panel to the right", []),
    OpenInSplitBottom => ("Navigation", "Open In Bottom Split", "Open the selected folder in a new panel below", []),
    OpenInNewWindow => ("Navigation", "Open In New Window", "Open the selected folder in a new Filespace window", ["Ctrl+N"]),
    OpenContainingFolder => ("Navigation", "Open Containing Folder", "Go to the folder containing the cursor item (useful in search results)", ["Ctrl+Shift+O"]),
    Refresh => ("Navigation", "Refresh", "Reload the folder, previews, and thumbnails", ["F5", "Ctrl+R"]),
    // Tabs & panels
    NewTab => ("Tabs", "New Tab", "Open a new tab at the current location", ["Ctrl+T"]),
    CloseTab => ("Tabs", "Close Tab", "Close the current tab", ["Ctrl+W", "Ctrl+F4"]),
    ReopenClosedTab => ("Tabs", "Reopen Closed Tab", "Reopen the most recently closed tab", ["Ctrl+Shift+T"]),
    NextTab => ("Tabs", "Next Tab", "Switch to the next tab", ["Ctrl+Tab", "Ctrl+PageDown"]),
    PrevTab => ("Tabs", "Previous Tab", "Switch to the previous tab", ["Ctrl+Shift+Tab", "Ctrl+PageUp"]),
    MoveTabLeft => ("Tabs", "Shift Tab Left", "Move the current tab one position left", ["Ctrl+Shift+PageUp"]),
    MoveTabRight => ("Tabs", "Shift Tab Right", "Move the current tab one position right", ["Ctrl+Shift+PageDown"]),
    CloseOtherTabs => ("Tabs", "Close Other Tabs", "Close all other tabs in this panel", []),
    CloseTabsLeft => ("Tabs", "Close Left Tabs", "Close tabs to the left of the current tab", []),
    CloseTabsRight => ("Tabs", "Close Right Tabs", "Close tabs to the right of the current tab", []),
    DuplicateTab => ("Tabs", "Duplicate Tab", "Duplicate the current tab", ["Ctrl+Shift+D"]),
    ToggleTabLock => ("Tabs", "Lock Tab", "Lock/unlock the tab: navigating from a locked tab opens a new tab", []),
    SearchTabs => ("Tabs", "Search Tabs", "Search open and recently closed tabs", ["Ctrl+Shift+A"]),
    SplitRight => ("Panels", "Split Right", "Split the panel, opening the current location to the right", ["Ctrl+Shift+S"]),
    SplitBottom => ("Panels", "Split Bottom", "Split the panel, opening the current location below", ["Ctrl+S"]),
    ClosePanel => ("Panels", "Close Panel", "Close the focused panel", ["Ctrl+Shift+W"]),
    FocusNextPanel => ("Panels", "Focus Next Panel", "Move keyboard focus to the next panel", ["F6"]),
    FocusPrevPanel => ("Panels", "Focus Previous Panel", "Move keyboard focus to the previous panel", ["Shift+F6"]),
    SaveLayout => ("Panels", "Save Layout", "Save the current panels and tabs as a named layout", []),
    LoadLayout => ("Panels", "Load Layout", "Switch to a saved layout", []),
    // View
    ViewDetails => ("View", "Details View", "Show items in a table with columns", ["Ctrl+1"]),
    ViewList => ("View", "List View", "Arrange names in vertical columns", ["Ctrl+2"]),
    ViewGrid => ("View", "Icons View", "Show items as an icon/thumbnail grid", ["Ctrl+3"]),
    ViewColumns => ("View", "Columns", "Browse folders in successive columns", ["Ctrl+5"]),
    ToggleDiagnostics => ("View", "Performance Overlay", "Show RAM, tracked content memory, and rendered FPS", []),
    ViewTree => ("View", "Tree View", "Show the folder as an expandable inline tree", ["Ctrl+4"]),
    ZoomIn => ("View", "Zoom In", "Increase icon size", ["Ctrl+Plus", "Ctrl+Equals"]),
    ZoomOut => ("View", "Zoom Out", "Decrease icon size", ["Ctrl+Minus"]),
    ZoomReset => ("View", "Reset Zoom", "Reset icon size", ["Ctrl+0"]),
    FreePlacement => ("View", "Free placement", "Switch between flowing and hand-placed icons", []),
    SnapIcons => ("View", "Snap to grid", "Align hand-placed icons to free cells", []),
    CleanIcons => ("View", "Clean up", "Snap icons to their nearest free cells", []),
    CleanIconsByName => ("View", "Clean up by name", "Arrange icons by name in rows", []),
    SortManual => ("View", "Manual order", "Arrange this folder by hand", []),
    MoveEarlier => ("View", "Move item earlier", "Move the selection earlier in manual order", ["Ctrl+Shift+Up"]),
    MoveLater => ("View", "Move item later", "Move the selection later in manual order", ["Ctrl+Shift+Down"]),
    SortByName => ("View", "Sort By Name", "Sort by name (toggle direction)", []),
    SortBySize => ("View", "Sort By Size", "Sort by size (toggle direction)", []),
    SortByModified => ("View", "Sort By Date Modified", "Sort by modification date (toggle direction)", []),
    SortByType => ("View", "Sort By Type", "Sort by type/extension (toggle direction)", []),
    GroupNone => ("View", "No Grouping", "Do not group items", []),
    GroupByType => ("View", "Group By Type", "Group items by type", []),
    GroupByDate => ("View", "Group By Date", "Group items by modification date", []),
    GroupBySize => ("View", "Group By Size", "Group items by size", []),
    ToggleHidden => ("View", "Toggle Hidden Files", "Show or hide dotfiles", ["Ctrl+H"]),
    ToggleHighlightNewFiles => ("View", "Toggle Highlight New Files", "Briefly highlight files added to an open folder", []),
    ToggleFoldersFirst => ("View", "Toggle Folders First", "Sort folders before files", []),
    ToggleExtensions => ("View", "Toggle File Extension", "Show or hide file extensions", []),
    ToggleSharedBeginnings => ("View", "Shorten Shared Name Beginnings", "Toggle shortening of repeated beginnings in long names", []),
    ToggleLongNames => ("View", "Long Names: Toggle Cut End / Cut Middle", "Switch how long names are shortened", []),
    SharedBeginningThresholds => ("View", "Shared Beginning: Minimum Files and Length", "Edit the minimum group size and prefix length in Options", []),
    ToggleFiles => ("View", "Toggle Files", "Show or hide files", []),
    ToggleFolders => ("View", "Toggle Folders", "Show or hide folders", []),
    ToggleInspector => ("View", "Toggle Inspector", "Show or hide the Inspector preview", ["Space"]),
    AudioViewNone => ("View", "Audio: No visualization", "Hide the audio visualization", []),
    AudioViewWaveform => ("View", "Audio: Waveform", "Show track amplitude and playhead", []),
    AudioViewSpectrogram => ("View", "Audio: Spectrogram", "Show track frequencies and playhead", []),
    ModuleViewPattern => ("View", "Module: Pattern", "Show the scrolling pattern of a tracker module", []),
    ModuleViewSamples => ("View", "Module: Samples and instruments", "List a tracker module's sample or instrument names and its message", []),
    ModuleViewAudio => ("View", "Module: Audio visualization", "Show the waveform or spectrogram of a tracker module", []),
    ToggleModuleCompact => ("View", "Module: Compact pattern columns", "Show only notes and instruments, to fit more channels", []),
    ToggleModuleFit => ("View", "Module: Fit all channels", "Squeeze every channel of a tracker pattern into the Inspector, dropping detail when they do not fit", []),
    ToggleOrientationGizmo => ("View", "Inspector: Show orientation gizmo", "Show or hide the navigation sphere in the 3D model preview", []),
    ToggleInspectorFollowPlayhead => ("View", "Inspector: Follow playhead", "Center the zoomed audio picture on the playhead", []),
    ToggleInspectorKeepPlaying => ("View", "Inspector: Keep playing when switching files", "Carry playback state to the next selected media file", []),
    ToggleInspectorMarkdown => ("View", "Inspector: Format Markdown", "Show Markdown files formatted instead of as source text", []),
    ToggleInspectorKeepView => ("View", "Inspector: Keep view when switching files", "Preserve zoom, pan, follow state, and 3D view when selecting another file", []),
    TogglePreloadAudioViews => ("Cache", "Preload: Alternate audio views", "Preload waveform, spectrogram, and cover for the selected audio file", []),
    TogglePreloadAudioNeighbors => ("Cache", "Preload: Neighboring audio files", "Preload waveforms, spectrograms, and covers for nearby audio files", []),
    TogglePreloadOnHover => ("Cache", "Preload: On pointer hover", "Preload previews for the item under the pointer after a brief pause", []),
    TogglePreloadAroundCursor => ("Cache", "Preload: Around keyboard cursor", "Preload previews for items around the selected item when moving with arrow keys", []),
    TogglePreloadFolderPreviews => ("Cache", "Preload: Folder previews", "Show up to three of a folder's files in its icon in Icons view", []),
    ToggleInspectorTrim => ("View", "Inspector: Trim or convert", "Edit the previewed audio or video file", []),
    ToggleInspectorDock => ("View", "Inspector: Dock Bottom/Side", "Move the Inspector between side and bottom", []),
    ToggleSidebar => ("View", "Toggle Quick Access", "Show or hide the Quick Access sidebar", ["Ctrl+B"]),
    SaveFolderView => ("View", "Save View For Folder", "Remember the current view settings for this folder", []),
    SaveFolderViewTree => ("View", "Save View For Folder And Subfolders", "Remember the current view settings for this folder and its subfolders", []),
    ResetFolderView => ("View", "Reset Folder View", "Forget saved view settings for this folder", []),
    // Search / filter
    Filter => ("Search", "Filter", "Focus the filter box (fuzzy name filter)", ["Ctrl+F"]),
    ToggleExpand => ("Search", "Toggle Expand Folder", "Flatten all descendants into one list for searching", ["Ctrl+E"]),
    TypeFilter => ("Search", "Filter By Type", "Choose which file types are visible", ["Ctrl+Shift+F"]),
    ClearFilter => ("Search", "Clear Filter", "Clear filter text, type filter, and expanded mode", []),
    // Selection
    SelectAll => ("Selection", "Select All", "Select all visible items", ["Ctrl+A"]),
    SelectNone => ("Selection", "Select None", "Clear the selection", []),
    InvertSelection => ("Selection", "Invert Selection", "Invert the selection", ["Ctrl+I"]),
    ToggleCursorSelection => ("Selection", "Toggle Cursor Selection", "Toggle selection of the item under the cursor", ["Ctrl+Space"]),
    // File operations
    Copy => ("Edit", "Copy", "Copy items to the clipboard", ["Ctrl+C"]),
    Cut => ("Edit", "Cut", "Cut items to the clipboard", ["Ctrl+X"]),
    Paste => ("Edit", "Paste", "Paste items from the clipboard into the current folder", ["Ctrl+V"]),
    CopyPath => ("Edit", "Copy As Path", "Copy full paths (current folder if nothing is selected)", ["Ctrl+Shift+C"]),
    CopyPathQuoted => ("Edit", "Copy As Quoted Path", "Copy shell-quoted paths", ["Ctrl+Alt+C"]),
    CopyName => ("Edit", "Copy Name", "Copy item names", []),
    CopyToOtherPanel => ("Edit", "Copy To Other Panel", "Copy selected items into the other panel's folder", ["Shift+F5"]),
    MoveToOtherPanel => ("Edit", "Move To Other Panel", "Move selected items into the other panel's folder", []),
    Rename => ("Edit", "Rename", "Rename the item (or batch rename several)", ["F2"]),
    BatchRename => ("Edit", "Batch Rename", "Rename several items interactively", ["Ctrl+F2"]),
    Trash => ("Edit", "Move To Trash", "Move items to the trash", ["Delete"]),
    DeletePermanently => ("Edit", "Delete Permanently", "Delete items permanently (asks for confirmation)", ["Shift+Delete"]),
    NewFolder => ("Edit", "New Folder", "Create a new folder", ["Ctrl+Shift+N"]),
    NewFile => ("Edit", "New Empty File", "Create a new empty file", ["Ctrl+Alt+N"]),
    NewFromTemplate => ("Edit", "New Document", "Create a new document from ~/Templates", []),
    OpenTemplatesFolder => ("Edit", "Open Templates Folder", "Open the Templates folder to add your own templates", []),
    CreateSymlink => ("Edit", "Create Link", "Create a symbolic link to the item", []),
    Duplicate => ("Edit", "Duplicate", "Duplicate items in place", ["Ctrl+D"]),
    ExtractHere => ("Edit", "Extract Here", "Extract the selected archives into the current folder", []),
    ExtractToOtherPanel => ("Edit", "Extract To Other Panel", "Extract the selected archives into the other panel's folder", []),
    ConvertMedia => ("Edit", "Convert / Compress…", "Convert audio and video or save a smaller copy", []),
    Compress => ("Edit", "Compress…", "Create an archive (zip, tar.gz, 7z…) of the selected items", []),
    Properties => ("Edit", "Properties", "Show item properties", ["Alt+Enter"]),
    Undo => ("Edit", "Undo", "Undo the last file operation (rename, move, trash)", ["Ctrl+Z"]),
    // Tools
    CommandPalette => ("Tools", "Command Palette", "Search and run any command", ["Ctrl+Shift+P", "F1"]),
    KeyboardShortcuts => ("Tools", "Keyboard Shortcuts", "Show which keys there are, and what they do", ["Ctrl+?"]),
    OpenTerminal => ("Tools", "Open Terminal Here", "Open a terminal in the current folder", ["Ctrl+Alt+T", "F4"]),
    OpenScriptsFolder => ("Tools", "Open Scripts Folder", "Open the folder for your own scripts (shown under Scripts ▸ in the item menu; Nautilus scripts work too)", []),
    RestoreFromTrash => ("Edit", "Restore From Trash", "Put trashed items back where they came from", []),
    EmptyTrash => ("Edit", "Empty Trash", "Permanently delete everything in the trash", []),
    OpenWith => ("Tools", "Open With…", "Choose an application to open the item", []),
    OpenInSystemFileManager => ("Tools", "Open In System File Manager", "Show the folder in the desktop's default file manager", []),
    ClearRecents => ("Tools", "Clear Recent Locations", "Forget the list of recently visited folders", []),
    ToggleStar => ("Tools", "Star / Unstar", "Add selected files or folders to Starred, or remove them", []),
    AddBookmark => ("Tools", "Bookmark Folder", "Add the current folder (or selected folder) to Quick Access", ["Ctrl+Shift+B"]),
    Options => ("Tools", "Options", "Open searchable options", ["Ctrl+Comma"]),
    ToggleTheme => ("Tools", "Toggle Light/Dark", "Switch between light and dark color schemes", []),
    About => ("Tools", "About Filespace", "The version, where to read and ask more, and the license", []),
    Quit => ("Tools", "Quit", "Quit Filespace", ["Ctrl+Q"]),
}

/// A payload-carrying request emitted by UI code and executed by the app after rendering.
#[derive(Clone, Debug)]
pub enum Action {
    Run(CommandId),
    /// [`Action::Run`] for keys that a text field has as well: not if one, or a menu or dialog, has
    /// taken the keyboard since they were pressed.
    RunOnFiles(CommandId),
    SetCanvas {
        tab: TabId,
        dir: PathBuf,
        canvas: std::sync::Arc<crate::fs::canvas::Canvas>,
    },
    Reorder {
        tab: TabId,
        paths: Vec<PathBuf>,
        before: Option<PathBuf>,
    },
    /// Navigate the given tab (or the focused tab when `None`).
    Navigate {
        tab: Option<TabId>,
        path: PathBuf,
        dest: Destination,
    },
    /// Open a path: folders navigate, files launch with the default app.
    Open {
        path: PathBuf,
        dest: Destination,
    },
    /// Reveal: navigate to the parent and put the cursor on the item.
    Reveal {
        path: PathBuf,
        dest: Destination,
    },
    OpenWithApp {
        paths: Vec<PathBuf>,
        desktop_id: String,
    },
    /// Run a file the user was just asked about, if it is still the same. `terminal`: in a window
    /// of the terminal. `remember`: from now on without a question.
    RunProgram {
        file: crate::fs::launch::Runnable,
        terminal: bool,
        remember: bool,
    },
    /// Open a file in an application, even one that can be run: the default one, or one to choose.
    OpenInApp {
        path: PathBuf,
        choose: bool,
    },
    /// Run a user script with the current targets (Nautilus-compatible environment).
    RunScript(PathBuf),
    /// Empty the trash (after confirmation).
    EmptyTrashNow(crate::fs::ops::InTrash),
    /// Show media from the web in the Inspector, which asks before it connects.
    OpenWeb(crate::fs::web::Address),
    /// Hand a web address to the default browser.
    OpenInBrowser(crate::fs::web::Address),
    SetWebAccess(crate::fs::web::WebAccess),
    /// Change the "Display newly opened folders as" option.
    SetNewFolderView(crate::config::NewFolderView),
    FocusPanel(PanelId),
    SelectColumnItem {
        tab: TabId,
        dir: PathBuf,
        path: PathBuf,
    },
    ActivateTab {
        panel: PanelId,
        index: usize,
    },
    CloseTabAt {
        panel: PanelId,
        index: usize,
    },
    MoveTab {
        from: PanelId,
        index: usize,
        to: PanelId,
        to_index: usize,
    },
    /// Move a tab into a new split next to `target`.
    SplitWithTab {
        from: PanelId,
        index: usize,
        target: PanelId,
        axis: crate::workspace::Axis,
        new_first: bool,
    },
    Copy {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    Move {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    Link {
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    TrashPaths(crate::fs::ops::SelectedSources),
    DeletePaths(crate::fs::ops::SelectedSources),
    /// Commit an inline/batch rename: (old path, new file name).
    RenameMany(Vec<(PathBuf, String)>),
    CreateFolder {
        dir: PathBuf,
        name: String,
    },
    CreateFile {
        dir: PathBuf,
        name: String,
    },
    CreateFromTemplate {
        template: PathBuf,
        dir: PathBuf,
    },
    /// Extract archives into `dest_dir` (a tracked job).
    Extract {
        archives: Vec<PathBuf>,
        dest_dir: PathBuf,
    },
    ConvertMedia {
        selected: crate::fs::ops::SelectedSources,
        jobs: Vec<crate::fs::media_edit::Job>,
        /// Set only when saving preferences from the Convert / Compress dialog.
        settings: Option<crate::ui::convert::Settings>,
    },
    /// Create the archive `dest` from `sources` (a tracked job).
    Compress {
        sources: Vec<PathBuf>,
        dest: PathBuf,
        format: crate::fs::archive::ArchiveFormat,
    },
    SetStarred {
        paths: Vec<PathBuf>,
        starred: bool,
    },
    AddBookmark(PathBuf),
    RemoveBookmark(PathBuf),
    HidePlace(PathBuf),
    SetShowRecentLocations(bool),
    /// Files dropped inside Filespace without a chosen operation: ask Move / Copy / Link.
    /// `offer`: the source app's drop, held open until an operation is picked.
    AskDrop {
        placement: Option<crate::app::DropPlacement>,
        pos: Option<egui::Pos2>,
        sources: Vec<PathBuf>,
        dest_dir: PathBuf,
        offer: Option<crate::native_dnd::DropOffer>,
    },
    LoadLayout(String),
    DeleteLayout(String),
    SaveLayout(String),
    /// Ask for confirmation, then run the inner action.
    Confirm {
        title: String,
        message: String,
        then: Box<Action>,
    },
    /// Show a transient notification.
    Toast(String),
}

impl Action {
    /// Whether this can be confirmed. A yes is for the items as they were when it was given, so
    /// it has to be recorded which ones they are, and a slow drive takes a while to say that.
    pub fn can_be_confirmed(&self) -> bool {
        match self {
            Action::TrashPaths(items) | Action::DeletePaths(items) => items.recorded(),
            Action::EmptyTrashNow(items) => items.recorded(),
            _ => true,
        }
    }
}

/// Parsed key chord, e.g. "Ctrl+Shift+T".
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Chord {
    pub ctrl: bool,
    pub shift: bool,
    pub alt: bool,
    pub key: String,
}

/// What a recorded key is called, for one that was written in another way, such as by hand.
fn usual_name(key: &str) -> String {
    let is_it = |other: &&Key| other.name().eq_ignore_ascii_case(key);
    let known = Key::from_name(key).or_else(|| Key::ALL.iter().find(is_it).copied());
    known.map_or_else(|| key.to_string(), crate::ui::options::key_name)
}

impl Chord {
    pub fn parse(s: &str) -> Option<Chord> {
        let mut c = Chord {
            ctrl: false,
            shift: false,
            alt: false,
            key: String::new(),
        };
        for part in s.split('+').map(str::trim).filter(|p| !p.is_empty()) {
            match part.to_ascii_lowercase().as_str() {
                "ctrl" | "control" => c.ctrl = true,
                "shift" => c.shift = true,
                "alt" => c.alt = true,
                "esc" => c.key = "Escape".into(),
                "return" => c.key = "Enter".into(),
                "del" => c.key = "Delete".into(),
                _ => c.key = usual_name(part),
            }
        }
        if s.ends_with("++") || s == "+" {
            c.key = "Plus".into();
        }
        c.shift &= !c.ignores_shift();
        if c.key.is_empty() { None } else { Some(c) }
    }

    /// Keys that need Shift on some keyboards only, or where that goes without saying: "+" is Shift+= on US ones, and "?"
    /// has Shift on most. With and without it, they are the same.
    pub fn ignores_shift(&self) -> bool {
        let keys = ["Plus", "Equals", "Minus", "=", "-", "−", "?"];
        keys.iter().any(|key| self.key.eq_ignore_ascii_case(key))
    }

    pub fn display(&self) -> String {
        let mut s = String::new();
        if self.ctrl {
            s.push_str("Ctrl+");
        }
        if self.alt {
            s.push_str("Alt+");
        }
        if self.shift {
            s.push_str("Shift+");
        }
        s.push_str(&self.key);
        s
    }
}

/// User-configurable bindings: command -> list of chord strings. Missing commands use defaults.
#[derive(Clone, Debug, Default, Serialize, Deserialize, PartialEq)]
pub struct Keymap {
    #[serde(default)]
    pub overrides: BTreeMap<CommandId, Vec<String>>,
}

impl Keymap {
    pub fn keys_for(&self, id: CommandId) -> Vec<String> {
        match self.overrides.get(&id) {
            Some(v) => v.clone(),
            None => id.default_keys().iter().map(|s| s.to_string()).collect(),
        }
    }

    /// Those of [`Self::keys_for`] that run the command, as the first one in [`Self::bindings`] gets a key.
    pub fn working_keys(&self, id: CommandId) -> Vec<String> {
        let mut keys = self.keys_for(id);
        keys.retain(|key| {
            let Some(chord) = Chord::parse(key) else {
                return false;
            };
            let has_it = |keys: &Vec<String>| {
                let mut chords = keys.iter().filter_map(|key| Chord::parse(key));
                chords.any(|other| other == chord)
            };
            let mut set = self.overrides.iter().filter(|(_, keys)| has_it(keys));
            set.next().is_none_or(|(owner, _)| *owner == id)
        });
        keys
    }

    /// All (chord, command) pairs in effect. User overrides come first and win a chord
    /// shared with a default binding (the shadowed default is dropped).
    pub fn bindings(&self) -> Vec<(Chord, CommandId)> {
        let mut out: Vec<(Chord, CommandId)> = Vec::new();
        let push = |c: Chord, id: CommandId, out: &mut Vec<(Chord, CommandId)>| {
            if !out.iter().any(|(oc, _)| *oc == c) {
                out.push((c, id));
            }
        };
        for (&id, keys) in &self.overrides {
            for k in keys {
                if let Some(c) = Chord::parse(k) {
                    push(c, id, &mut out);
                }
            }
        }
        for &id in CommandId::ALL {
            if self.overrides.contains_key(&id) {
                continue;
            }
            for k in id.default_keys() {
                if let Some(c) = Chord::parse(k) {
                    push(c, id, &mut out);
                }
            }
        }
        out
    }

    /// Commands that share a chord with `id`'s bindings (conflict display).
    pub fn conflicts(&self, id: CommandId) -> Vec<(String, CommandId)> {
        let mine: Vec<Chord> = self
            .keys_for(id)
            .iter()
            .filter_map(|k| Chord::parse(k))
            .collect();
        let mut out = Vec::new();
        for &other in CommandId::ALL {
            if other == id {
                continue;
            }
            for k in self.keys_for(other) {
                if let Some(c) = Chord::parse(&k)
                    && mine.contains(&c)
                {
                    out.push((c.display(), other));
                }
            }
        }
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_chords_unique() {
        let k = Keymap::default();
        let mut seen = std::collections::HashMap::new();
        for &id in CommandId::ALL {
            for key in id.default_keys() {
                let c = Chord::parse(key).unwrap();
                if let Some(prev) = seen.insert(c.clone(), id) {
                    panic!("{key} bound to both {prev:?} and {id:?}");
                }
            }
        }
        assert!(k.conflicts(CommandId::NewTab).is_empty());
    }

    #[test]
    fn override_wins_shared_chord() {
        let mut k = Keymap::default();
        k.overrides.insert(CommandId::Trash, vec!["Ctrl+T".into()]);
        let b = k.bindings();
        let ct = Chord::parse("Ctrl+T").unwrap();
        assert_eq!(
            b.iter().find(|(c, _)| *c == ct).unwrap().1,
            CommandId::Trash
        );
        assert_eq!(
            k.conflicts(CommandId::Trash),
            vec![("Ctrl+T".to_string(), CommandId::NewTab)]
        );
    }

    #[test]
    fn only_keys_that_run_a_command_are_shown_for_it() {
        let mut k = Keymap::default();
        assert_eq!(k.working_keys(CommandId::CloseTab), ["Ctrl+W", "Ctrl+F4"]);
        // (written in another way, and one that is none)
        let keys = ["Ctrl+T", "control + W", "Ctrl+"].map(String::from);
        k.overrides.insert(CommandId::NewTab, keys.to_vec());
        k.overrides
            .insert(CommandId::Trash, vec!["Ctrl+T".into(), "Delete".into()]);
        let all = k.bindings();
        for &id in CommandId::ALL {
            let works = |key: &String| {
                let chord = Chord::parse(key);
                all.iter()
                    .any(|(c, of)| Some(c) == chord.as_ref() && *of == id)
            };
            let mut keys = k.keys_for(id);
            keys.retain(works);
            assert_eq!(k.working_keys(id), keys, "{id:?}");
        }
        assert_eq!(k.working_keys(CommandId::CloseTab), ["Ctrl+F4"]);
    }

    #[test]
    fn chord_parse() {
        let c = Chord::parse("Ctrl+Shift+T").unwrap();
        assert!(c.ctrl && c.shift && !c.alt && c.key == "T");
        assert_eq!(c.display(), "Ctrl+Shift+T");
    }

    #[test]
    fn plus_is_the_same_key_with_shift() {
        let mut k = Keymap::default();
        k.overrides
            .insert(CommandId::NewTab, vec!["Ctrl+Shift+Plus".into()]);
        assert_eq!(
            k.conflicts(CommandId::NewTab),
            [("Ctrl+Plus".to_string(), CommandId::ZoomIn)]
        );
        assert_eq!(k.working_keys(CommandId::ZoomIn), ["Ctrl+Equals"]);
        // (each name that can be in the settings)
        for key in ["Equals", "Minus", "=", "-", "−"] {
            let [with, without] = ["Shift+", ""].map(|shift| format!("Ctrl+{shift}{key}"));
            assert_eq!(Chord::parse(&with), Chord::parse(&without), "{key}");
        }
    }

    #[test]
    fn a_key_is_the_same_however_it_is_written() {
        let key = |written: &str| Chord::parse(written).unwrap().key;
        for &k in Key::ALL {
            let name = crate::ui::options::key_name(k);
            assert_eq!(key(&name), name);
            assert_eq!(key(k.name()), name);
            assert_eq!(key(&k.name().to_lowercase()), name);
            if k != Key::Plus {
                assert_eq!(key(k.symbol_or_name()), name);
            }
        }
        for (written, name) in [
            ("esc", "Escape"),
            ("Return", "Enter"),
            ("DEL", "Delete"),
            ("-", "Minus"),
            ("Mouse4", "Mouse4"),
        ] {
            assert_eq!(key(written), name);
        }
        // so a command has the key for itself
        let mut k = Keymap::default();
        k.overrides.insert(CommandId::GoHome, vec!["ctrl+f".into()]);
        assert!(k.working_keys(CommandId::Filter).is_empty());
        assert_eq!(k.conflicts(CommandId::GoHome).len(), 1);
    }

    #[test]
    fn a_question_mark_from_an_older_version_is_the_same_key() {
        let mut k = Keymap::default();
        let old = "Ctrl+Shift+Questionmark";
        k.overrides.insert(CommandId::NewTab, vec![old.into()]);
        let keys = CommandId::KeyboardShortcuts;
        assert_eq!(k.conflicts(CommandId::NewTab), [("Ctrl+?".into(), keys)]);
        assert!(k.working_keys(keys).is_empty());
        assert_eq!(k.working_keys(CommandId::NewTab), [old]);
    }
}
