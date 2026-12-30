//! Persistence service (design doc 7.7): configuration, durable user data, and session
//! state live in separate JSON files under `$XDG_CONFIG_HOME/filespace/`. Saves run on a
//! background thread, merge with what other Filespace windows saved meanwhile, and go
//! through a temp file + atomic rename keeping a `.bak` of the previous version. Files that
//! fail to parse are copied to `*.invalid-<timestamp>` and the `.bak` or defaults loaded.

use crate::commands::Keymap;
use crate::model::ViewPrefs;
use crate::workspace::Layout;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::fs::File;
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;

pub const SCHEMA_VERSION: u32 = 1;

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ThemeChoice {
    #[default]
    FollowSystem,
    Dark,
    Light,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum ClickMode {
    /// Double-click opens (default).
    #[default]
    Double,
    /// Single-click opens folders only.
    SingleFolders,
    /// Single-click opens everything.
    Single,
}

/// How folders without a saved view are displayed when you open them.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum NewFolderView {
    /// Keep the view (mode, sort, zoom, grouping) of the tab you navigate from.
    #[default]
    KeepCurrent,
    Details,
    List,
    Icons,
    Tree,
    Columns,
}

impl NewFolderView {
    pub fn mode(self) -> Option<crate::model::ViewMode> {
        use crate::model::ViewMode;
        match self {
            NewFolderView::KeepCurrent => None,
            NewFolderView::Details => Some(ViewMode::Details),
            NewFolderView::List => Some(ViewMode::List),
            NewFolderView::Icons => Some(ViewMode::Grid),
            NewFolderView::Tree => Some(ViewMode::Tree),
            NewFolderView::Columns => Some(ViewMode::Columns),
        }
    }
}

/// What a plain drag-and-drop of files inside Filespace does (Ctrl, Shift and Alt still copy,
/// move and link directly).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum DropChoice {
    /// Show a Move / Copy / Link menu at the pointer.
    #[default]
    Ask,
    Move,
    Copy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize, Default)]
pub enum InspectorDock {
    #[default]
    Right,
    Bottom,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
pub enum LongNames {
    #[default]
    CutEnd,
    CutMiddle,
}

/// A choice that this version does not know, such as one of a newer version, becomes the default
/// instead of resetting all options.
fn known_or_default<'de, D, T>(value: D) -> Result<T, D::Error>
where
    D: serde::Deserializer<'de>,
    T: DeserializeOwned + Default,
{
    let value = serde_json::Value::deserialize(value)?;
    Ok(serde_json::from_value(value).unwrap_or_default())
}

/// Paths in the saved files. JSON only has Unicode, and serde makes an error of a path that isn't UTF-8, so that nothing
/// at all is saved. Such a path is saved with `%FF` for its bytes, behind a zero, which no path can have.
pub mod path_text {
    use crate::fs::clipboard::{percent_decode, percent_encode};
    use serde::{Deserialize, Deserializer, Serializer};
    use std::borrow::Cow;
    use std::ffi::OsString;
    use std::os::unix::ffi::{OsStrExt, OsStringExt};
    use std::path::{Path, PathBuf};

    fn text(path: &Path) -> Cow<'_, str> {
        let text = path.to_str().map(Cow::from);
        text.unwrap_or_else(|| format!("\0{}", percent_encode(path.as_os_str().as_bytes())).into())
    }

    fn path(text: String) -> PathBuf {
        match text.strip_prefix('\0') {
            Some(bytes) => OsString::from_vec(percent_decode(bytes)).into(),
            None => text.into(),
        }
    }

    pub fn serialize<S: Serializer>(path: &Path, to: S) -> Result<S::Ok, S::Error> {
        to.serialize_str(&text(path))
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<PathBuf, D::Error> {
        String::deserialize(from).map(path)
    }

    pub mod list {
        use super::*;

        pub fn serialize<S: Serializer>(paths: &[PathBuf], to: S) -> Result<S::Ok, S::Error> {
            to.collect_seq(paths.iter().map(|path| text(path)))
        }

        pub fn deserialize<'de, D: Deserializer<'de>>(from: D) -> Result<Vec<PathBuf>, D::Error> {
            let texts = Vec::<String>::deserialize(from)?;
            Ok(texts.into_iter().map(path).collect())
        }
    }

    pub mod keys {
        use super::*;
        use serde::Serialize;
        use std::collections::BTreeMap;

        pub fn serialize<S: Serializer, V: Serialize>(
            map: &BTreeMap<PathBuf, V>,
            to: S,
        ) -> Result<S::Ok, S::Error> {
            to.collect_map(map.iter().map(|(path, value)| (text(path), value)))
        }

        pub fn deserialize<'de, D: Deserializer<'de>, V: Deserialize<'de>>(
            from: D,
        ) -> Result<BTreeMap<PathBuf, V>, D::Error> {
            let map = BTreeMap::<String, V>::deserialize(from)?;
            Ok(map.into_iter().map(|(text, v)| (path(text), v)).collect())
        }
    }
}

/// User options. Every field has a serde default so old/partial files keep loading.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct Config {
    pub schema_version: u32,
    // appearance
    pub theme: ThemeChoice,
    /// Name of the color scheme (see theme.rs).
    pub dark_scheme: String,
    pub light_scheme: String,
    /// On the Workspace desktop, the System scheme takes its theme.
    pub match_workspace: bool,
    /// Which folder icon the file views draw.
    #[serde(deserialize_with = "known_or_default")]
    pub folder_icons: crate::ui::folder_icon::FolderIcons,
    /// Draw files with Filespace's own icons instead of the desktop's icon theme.
    pub own_file_icons: bool,
    /// UI text size in points. While `ui_font_follow_system` is on, the app keeps this equal
    /// to the desktop font size, so readers can always use it as the effective size.
    pub ui_font_size: f32,
    /// Use the desktop's interface font size (GNOME "Adwaita Sans 11" → ≈14.7 px).
    pub ui_font_follow_system: bool,
    /// Mouse-wheel scroll speed multiplier (1.0 ≈ three rows per wheel notch).
    pub scroll_speed: f32,
    pub inspector_font_size: f32,
    pub inspector_keep_playing: bool,
    /// Show Markdown files formatted instead of as source text.
    pub inspector_markdown: bool,
    /// Whether the Inspector may play and show media from the web.
    pub web_access: crate::fs::web::WebAccess,
    pub inspector_keep_view: bool,
    pub midi_soundfont: String,
    #[serde(default)]
    pub media_convert: crate::ui::convert::Settings,
    pub inspector_follow_playhead: bool,
    pub show_orientation_gizmo: bool,
    pub inspector_audio_view: crate::ui::audio_visual::AudioView,
    /// View for tracker modules (MOD, XM, S3M, IT, …).
    pub inspector_module_view: crate::ui::audio_visual::ModuleView,
    /// Show only notes and instruments in the pattern view.
    pub inspector_module_compact: bool,
    /// Squeeze all channels of a pattern into the panel instead of scrolling sideways.
    pub inspector_module_fit: bool,
    /// 0 = compact, 1 = normal, 2 = comfortable.
    pub density: u8,
    pub rounded_corners: bool,
    pub animations: bool,
    pub alternating_rows: bool,
    /// Opacity (0..1) applied to unfocused panels' content.
    pub inactive_panel_opacity: f32,
    pub show_tooltips: bool,
    pub show_diagnostics: bool,
    // files
    pub show_hidden: bool,
    pub show_extensions: bool,
    pub shorten_shared_beginnings: bool,
    pub long_names: LongNames,
    pub shared_beginning_min_files: usize,
    pub shared_beginning_min_length: usize,
    pub folders_first: bool,
    pub compact_paths: bool,
    /// Open GoTo instead of editing the path inline when clicking the path bar.
    pub breadcrumb_popup: bool,
    pub highlight_new_files: bool,
    pub show_thumbnails: bool,
    pub click_mode: ClickMode,
    pub background_double_click_up: bool,
    pub confirm_trash: bool,
    pub confirm_delete: bool,
    /// Ask whether to run or open a script or a launcher. Otherwise it opens like any other text.
    pub ask_scripts: bool,
    pub calculate_folder_sizes: bool,
    pub locale_dates: bool,
    pub date_format: String,
    pub track_recents: bool,
    /// Show the recently visited folders as a sidebar section (they always feed GoTo).
    pub show_recent_locations: bool,
    /// Plain drops inside Filespace: ask, move or copy.
    pub drop_action: DropChoice,
    /// Asset (thumbnail/preview/audio visual) content RAM budget in megabytes.
    pub asset_cache_mb: u32,
    /// Preload alternate audio views (waveform, spectrogram, cover) for the current song.
    pub preload_audio_views: bool,
    /// Preload waveforms, spectrograms, and covers for neighboring audio files.
    pub preload_audio_neighbors: bool,
    /// Preload previews for the item under the pointer after a brief hover pause.
    pub preload_on_hover: bool,
    /// Preload previews for files adjacent to the keyboard cursor (up/down/left/right).
    pub preload_around_cursor: bool,
    /// Show up to three of a folder's files in its icon in Icons view.
    pub preload_folder_previews: bool,
    pub default_view: ViewPrefs,
    /// "Display newly opened folders as": keep the current view or always use one mode.
    pub new_folder_view: NewFolderView,
    // layout
    pub show_sidebar: bool,
    /// Places hidden by the user; paths also identify virtual Recent/Starred entries.
    #[serde(with = "path_text::list")]
    pub hidden_places: Vec<PathBuf>,
    pub sidebar_width: f32,
    pub show_inspector: bool,
    pub inspector_dock: InspectorDock,
    pub inspector_size: f32,
    // integration
    /// Terminal command; `{dir}` is replaced with the folder. Empty = auto-detect.
    pub terminal: String,
    pub vcs_git: bool,
    pub vcs_jj: bool,
    pub vcs_breezy: bool,
    pub vcs_mercurial: bool,
    /// Directories skipped while flattening/searching.
    pub search_ignore: Vec<String>,
    pub keymap: Keymap,
    /// Favorite command ids shown at the top of the palette.
    pub favorite_commands: Vec<crate::commands::CommandId>,
    /// Version of the appearance defaults this file was written with (0 = before the
    /// native-look defaults; see [`Config::migrate_appearance`]). Missing → 0.
    #[serde(default)]
    pub appearance_version: u32,
}

/// Current [`Config::appearance_version`].
pub const APPEARANCE_VERSION: u32 = 1;

impl Default for Config {
    fn default() -> Self {
        Config {
            schema_version: SCHEMA_VERSION,
            media_convert: Default::default(),
            theme: ThemeChoice::FollowSystem,
            dark_scheme: "System".into(),
            light_scheme: "System".into(),
            match_workspace: true,
            folder_icons: Default::default(),
            own_file_icons: true,
            ui_font_size: 13.0,
            ui_font_follow_system: true,
            scroll_speed: 1.0,
            inspector_font_size: 13.0,
            inspector_keep_playing: false,
            inspector_markdown: true,
            web_access: Default::default(),
            inspector_keep_view: true,
            midi_soundfont: String::new(),
            inspector_follow_playhead: true,
            show_orientation_gizmo: true,
            inspector_audio_view: Default::default(),
            inspector_module_view: Default::default(),
            inspector_module_compact: true,
            inspector_module_fit: false,
            density: 1,
            rounded_corners: true,
            animations: true,
            alternating_rows: true,
            inactive_panel_opacity: 0.85,
            show_tooltips: true,
            show_diagnostics: false,
            show_hidden: false,
            show_extensions: true,
            shorten_shared_beginnings: true,
            long_names: LongNames::CutEnd,
            shared_beginning_min_files: 3,
            shared_beginning_min_length: 8,
            folders_first: true,
            compact_paths: false,
            breadcrumb_popup: false,
            highlight_new_files: true,
            show_thumbnails: true,
            click_mode: ClickMode::Double,
            background_double_click_up: true,
            confirm_trash: false,
            confirm_delete: true,
            ask_scripts: true,
            calculate_folder_sizes: true,
            locale_dates: true,
            date_format: "%Y-%m-%d %H:%M".into(),
            track_recents: true,
            show_recent_locations: false,
            drop_action: DropChoice::Ask,
            asset_cache_mb: 256,
            preload_audio_views: true,
            preload_audio_neighbors: true,
            preload_on_hover: true,
            preload_around_cursor: true,
            preload_folder_previews: true,
            default_view: ViewPrefs::default(),
            new_folder_view: NewFolderView::KeepCurrent,
            show_sidebar: true,
            hidden_places: Vec::new(),
            sidebar_width: 200.0,
            show_inspector: false,
            inspector_dock: InspectorDock::Right,
            inspector_size: 340.0,
            terminal: String::new(),
            vcs_git: false,
            vcs_jj: false,
            vcs_breezy: false,
            vcs_mercurial: false,
            search_ignore: vec![
                ".git".into(),
                ".svn".into(),
                ".hg".into(),
                "node_modules".into(),
                "target".into(),
            ],
            keymap: Keymap::default(),
            favorite_commands: vec![],
            appearance_version: APPEARANCE_VERSION,
        }
    }
}

impl Config {
    /// `(max_cached_audio_pictures, max_neighbor_prefetches)` scaled from `asset_cache_mb`.
    pub fn audio_preload_limits(&self) -> (usize, usize) {
        let mb = self.asset_cache_mb.clamp(16, 4096);
        match mb {
            0..=64 => (6, 1),
            65..=192 => (12, 3),
            193..=512 => (20, 6),
            513..=1024 => (36, 10),
            _ => (64, 16),
        }
    }

    /// One-time upgrade of configs saved before the native-look defaults: the old default
    /// schemes become "System" and the old default font size (13) follows the desktop.
    /// Returns true if anything changed.
    pub fn migrate_appearance(&mut self) -> bool {
        let mut renamed = false;
        for scheme in [&mut self.dark_scheme, &mut self.light_scheme] {
            // (from before Filespace had its name)
            if ["Cockpit Dark", "Cockpit Light"].contains(&scheme.as_str()) {
                *scheme = scheme.replace("Cockpit", "Filespace");
                renamed = true;
            }
        }
        if self.appearance_version >= APPEARANCE_VERSION {
            return renamed;
        }
        if self.dark_scheme == "Filespace Dark" {
            self.dark_scheme = "System".into();
        }
        if self.light_scheme == "Filespace Light" {
            self.light_scheme = "System".into();
        }
        self.ui_font_follow_system = self.ui_font_size == 13.0;
        self.appearance_version = APPEARANCE_VERSION;
        true
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Bookmark {
    #[serde(with = "path_text")]
    pub path: PathBuf,
    /// Optional display label (defaults to the folder name).
    #[serde(default)]
    pub label: Option<String>,
}

/// Folder view rule scope (design doc 6.3): exact folder, or folder + descendants.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct FolderRule {
    pub prefs: ViewPrefs,
    /// Applies to descendants too.
    pub recursive: bool,
}

const MAX_RECENTS: usize = 50;

/// Durable user data: bookmarks, recents, layouts, folder rules.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserData {
    pub schema_version: u32,
    pub bookmarks: Vec<Bookmark>,
    #[serde(with = "path_text::list")]
    pub starred: Vec<PathBuf>,
    /// Most recent first.
    #[serde(with = "path_text::list")]
    pub recents: Vec<PathBuf>,
    #[serde(skip)]
    pub recent_changes: RecentChanges,
    pub layouts: BTreeMap<String, Layout>,
    #[serde(with = "path_text::keys")]
    pub folder_rules: BTreeMap<PathBuf, FolderRule>,
    /// Programs the user confirmed running from Filespace (asked once per file).
    #[serde(default)]
    pub approved_programs: crate::fs::launch::ApprovedPrograms,
}

impl Default for UserData {
    fn default() -> Self {
        UserData {
            schema_version: SCHEMA_VERSION,
            bookmarks: vec![],
            starred: vec![],
            recents: vec![],
            recent_changes: RecentChanges::default(),
            layouts: BTreeMap::new(),
            folder_rules: BTreeMap::new(),
            approved_programs: Default::default(),
        }
    }
}

impl UserData {
    pub fn push_recent(&mut self, p: &Path) {
        self.change_recents(Some(p.to_path_buf()));
    }

    /// For all windows, once this is saved.
    pub fn clear_recents(&mut self) {
        self.change_recents(None);
    }

    fn change_recents(&mut self, change: Option<PathBuf>) {
        change_recents(&mut self.recents, change.as_deref());
        self.recent_changes.add(change);
    }

    /// Precedence: exact folder rule → nearest recursive ancestor rule → `default`.
    pub fn prefs_for(&self, dir: &Path, default: &ViewPrefs) -> ViewPrefs {
        self.rule_for(dir).unwrap_or_else(|| default.clone())
    }

    /// Saved view for `dir`: exact folder rule, else the nearest recursive ancestor rule.
    pub fn rule_for(&self, dir: &Path) -> Option<ViewPrefs> {
        if let Some(r) = self.folder_rules.get(dir) {
            return Some(r.prefs.clone());
        }
        let mut cur = dir.parent();
        while let Some(p) = cur {
            if let Some(r) = self.folder_rules.get(p)
                && r.recursive
            {
                return Some(r.prefs.clone());
            }
            cur = p.parent();
        }
        None
    }

    pub fn is_bookmarked(&self, p: &Path) -> bool {
        self.bookmarks.iter().any(|b| b.path == p)
    }
}

/// Last session: window layout restored on startup.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize, Default)]
#[serde(default)]
pub struct Session {
    pub layout: Option<Layout>,
}

pub fn config_dir() -> PathBuf {
    if let Some(path) = std::env::var_os("FILESPACE_CONFIG_DIR") {
        return PathBuf::from(path);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("filespace")
}

/// Filespace was called Cockpit before its first release. When it starts for the first time, it takes over
/// what it has saved under that name.
pub fn take_over_from_cockpit() {
    if std::env::var_os("FILESPACE_CONFIG_DIR").is_none() {
        for dir in [dirs::config_dir(), dirs::data_dir()].into_iter().flatten() {
            take_over(&dir.join("cockpit"), &dir.join("filespace"));
        }
    }
}

/// Copy the folder `old` to `new`, unless that is there already. The old one stays.
fn take_over(old: &Path, new: &Path) {
    if new.exists() || !old.is_dir() {
        return;
    }
    // (under another name first: a part of it would look like all of it)
    let part = new.with_extension(std::process::id().to_string());
    let copy = Command::new("cp").arg("-aT").args([old, &part]).status();
    let done = match copy {
        Ok(status) if status.success() => std::fs::rename(&part, new),
        Ok(status) => Err(std::io::Error::other(status.to_string())),
        Err(e) => Err(e),
    };
    if let Err(e) = done {
        let _ = std::fs::remove_dir_all(&part);
        eprintln!("filespace: could not take over {}: {e}", old.display());
    }
}

/// Three-way merge for files several Filespace processes (Ctrl+N windows) write: `base` is
/// the version this process last read or wrote, `ours` its current state, `theirs` what is
/// on disk now. Changes made on either side since `base` survive.
pub trait Merge {
    fn merge(base: &Self, ours: &Self, theirs: &Self) -> Self;
}

impl Merge for Config {
    /// Only the options this process changed override the file.
    fn merge(base: &Self, ours: &Self, theirs: &Self) -> Self {
        merge_fields(base, ours, theirs)
    }
}

impl Merge for UserData {
    fn merge(base: &Self, ours: &Self, theirs: &Self) -> Self {
        let mut bookmarks = merge_list(&base.bookmarks, &ours.bookmarks, &theirs.bookmarks);
        let mut seen = std::collections::HashSet::new();
        bookmarks.retain(|b| seen.insert(b.path.clone()));
        UserData {
            schema_version: ours.schema_version,
            bookmarks,
            starred: merge_list(&base.starred, &ours.starred, &theirs.starred),
            recents: {
                let mut recents = theirs.recents.clone();
                for change in ours.recent_changes.since(&base.recent_changes) {
                    change_recents(&mut recents, change);
                }
                recents
            },
            recent_changes: ours.recent_changes.clone(),
            layouts: merge_map(&base.layouts, &ours.layouts, &theirs.layouts),
            folder_rules: merge_map(&base.folder_rules, &ours.folder_rules, &theirs.folder_rules),
            approved_programs: crate::fs::launch::ApprovedPrograms::merge(
                &base.approved_programs,
                &ours.approved_programs,
                &theirs.approved_programs,
            ),
        }
    }
}

impl Merge for Session {
    /// Only the process owning the session writes it (see [`Stores::open`]).
    fn merge(_base: &Self, ours: &Self, _theirs: &Self) -> Self {
        ours.clone()
    }
}

/// `theirs` with what `ours` changed since `base`, see [`merge_value`].
fn merge_fields<T: Serialize + DeserializeOwned + Clone>(base: &T, ours: &T, theirs: &T) -> T {
    let (Ok(base), Ok(changed), Ok(out)) = (
        serde_json::to_value(base),
        serde_json::to_value(ours),
        serde_json::to_value(theirs),
    ) else {
        return ours.clone();
    };
    serde_json::from_value(merge_value(&base, changed, out)).unwrap_or_else(|_| ours.clone())
}

/// Objects merge key by key at every depth, so that windows changing different parts of the
/// default view, or the shortcuts of different commands, keep both. Lists merge by item (those in
/// the options are sets). Of anything else changed on both sides, ours stays.
fn merge_value(
    base: &serde_json::Value,
    ours: serde_json::Value,
    theirs: serde_json::Value,
) -> serde_json::Value {
    use serde_json::Value;
    match (base, ours, theirs) {
        (Value::Object(base), Value::Object(ours), Value::Object(mut out)) => {
            // removed here, like the shortcut of a command that is back to its default
            out.retain(|k, _| ours.contains_key(k) || !base.contains_key(k));
            for (k, v) in ours {
                let merged = match (base.get(&k), out.remove(&k)) {
                    (Some(old), Some(theirs)) => merge_value(old, v, theirs),
                    // removed there, and not changed here since
                    (Some(old), None) if *old == v => continue,
                    _ => v,
                };
                out.insert(k, merged);
            }
            Value::Object(out)
        }
        (Value::Array(base), Value::Array(ours), Value::Array(theirs)) => {
            Value::Array(merge_list(base, &ours, &theirs))
        }
        (base, ours, theirs) if *base == ours => theirs,
        (_, ours, _) => ours,
    }
}

/// Set-like list merge: an item from `base` stays only if neither side removed it; items
/// either side added are kept. Our order first, then the other side's additions.
fn merge_list<T: PartialEq + Clone>(base: &[T], ours: &[T], theirs: &[T]) -> Vec<T> {
    if ours == base {
        return theirs.to_vec();
    }
    if theirs == base || theirs == ours {
        return ours.to_vec();
    }
    let keep = |x: &T| !base.contains(x) || (ours.contains(x) && theirs.contains(x));
    let mut out: Vec<T> = ours.iter().filter(|x| keep(x)).cloned().collect();
    for x in theirs {
        if keep(x) && !out.contains(x) {
            out.push(x.clone());
        }
    }
    out
}

/// What was done to the recent folders here, oldest first, each with a number: a folder visited,
/// or all cleared. The list doesn't tell, as visits can also bring back the order that it had.
#[derive(Clone, Debug, Default)]
pub struct RecentChanges(Vec<(u64, Option<PathBuf>)>);

impl RecentChanges {
    fn last(&self) -> u64 {
        self.0.last().map_or(0, |(number, _)| *number)
    }

    fn add(&mut self, change: Option<PathBuf>) {
        let number = self.last() + 1;
        // the newest visit of a folder is what counts, and only the last ones have room in the list
        self.0.retain(|(_, c)| change.is_some() && *c != change);
        self.0.push((number, change));
        self.0.drain(..self.0.len().saturating_sub(MAX_RECENTS));
    }

    fn since(&self, saved: &Self) -> impl Iterator<Item = Option<&Path>> {
        let last = saved.last();
        let new = self.0.iter().filter(move |(number, _)| *number > last);
        new.map(|(_, change)| change.as_deref())
    }
}

/// It isn't saved, so the data is the same with or without it. (And so comparing doesn't tell whether
/// there is something to save: whoever changes the recent folders has to say so.)
impl PartialEq for RecentChanges {
    fn eq(&self, _: &Self) -> bool {
        true
    }
}

/// A folder was visited, or all cleared.
fn change_recents(recents: &mut Vec<PathBuf>, change: Option<&Path>) {
    let Some(visited) = change else {
        return recents.clear();
    };
    recents.retain(|r| r != visited);
    recents.insert(0, visited.to_path_buf());
    recents.truncate(MAX_RECENTS);
}

/// Keys `ours` added, changed or removed since `base` win; everything else comes from `theirs`.
fn merge_map<K: Ord + Clone, V: PartialEq + Clone>(
    base: &BTreeMap<K, V>,
    ours: &BTreeMap<K, V>,
    theirs: &BTreeMap<K, V>,
) -> BTreeMap<K, V> {
    let mut out = theirs.clone();
    for k in base.keys().chain(ours.keys()) {
        match (base.get(k), ours.get(k)) {
            (b, o) if b == o => {}
            (_, Some(v)) => {
                out.insert(k.clone(), v.clone());
            }
            (_, None) => {
                out.remove(k);
            }
        }
    }
    out
}

/// Parse a store file. If only some top-level fields are unreadable (e.g. a value written
/// by a newer version), those come from `fallback` (else their defaults) and the result is
/// flagged lossy.
fn parse_lenient<T: Serialize + DeserializeOwned>(
    text: &[u8],
    fallback: Option<&T>,
) -> serde_json::Result<(T, bool)> {
    use serde_json::Value;
    let err = match serde_json::from_slice::<T>(text) {
        Ok(v) => return Ok((v, false)),
        Err(e) => e,
    };
    let Ok(Value::Object(fields)) = serde_json::from_slice::<Value>(text) else {
        return Err(err);
    };
    let fallback = match fallback.map(serde_json::to_value) {
        Some(Ok(Value::Object(f))) => f,
        _ => serde_json::Map::new(),
    };
    let mut kept = fallback.clone();
    for (k, v) in fields {
        kept.insert(k.clone(), v);
        if serde_json::from_value::<T>(Value::Object(kept.clone())).is_err() {
            match fallback.get(&k) {
                Some(f) => kept.insert(k, f.clone()),
                None => kept.remove(&k),
            };
        }
    }
    serde_json::from_value(Value::Object(kept))
        .map(|v| (v, true))
        .map_err(|_| err)
}

/// Copy a file that this version can't read (completely) before it is replaced.
fn keep_aside(path: &Path) -> std::io::Result<PathBuf> {
    let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S%.3f");
    let aside = path.with_extension(format!("json.invalid-{stamp}"));
    let copied = std::fs::copy(path, &aside).and_then(|_| std::fs::File::open(&aside)?.sync_all());
    if copied.is_err() {
        let _ = std::fs::remove_file(&aside);
    }
    copied.map(|()| aside)
}

fn open_backup(path: &Path) -> Option<File> {
    File::open(path.with_extension("json.bak")).ok()
}

/// What of the `backup` can be read, with the rest from `fallback`.
fn read_backup<T: Storable>(mut backup: &File, fallback: Option<&T>) -> Option<T> {
    let mut text = Vec::new();
    std::io::Read::read_to_end(&mut backup, &mut text).ok()?;
    Some(parse_lenient(&text, fallback).ok()?.0)
}

/// A store file as read at startup.
pub struct Loaded<T> {
    pub value: T,
    /// Problem to show the user.
    pub message: Option<String>,
    /// The value differs from the file (restored from `.bak`, or unrecognized entries
    /// reset) and should be written back.
    pub rewrite: bool,
}

pub trait Storable:
    Merge + Serialize + DeserializeOwned + Default + Clone + PartialEq + Send + 'static
{
}
impl<T: Merge + Serialize + DeserializeOwned + Default + Clone + PartialEq + Send + 'static>
    Storable for T
{
}

type Job = Box<dyn FnOnce() + Send>;

/// The one background thread writing store files, so a slow disk never stalls a frame.
#[derive(Clone)]
pub struct Writer(std::sync::mpsc::Sender<Job>);

impl Writer {
    pub fn spawn() -> Writer {
        let (tx, rx) = std::sync::mpsc::channel::<Job>();
        std::thread::spawn(move || {
            for job in rx {
                // a panicking job drops its reply sender; the store reports that as an error
                let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(job));
            }
        });
        Writer(tx)
    }
}

/// A file and its backup as this process last left them, in case the file gets damaged.
#[derive(Clone)]
struct Left<T> {
    value: T,
    /// Held open, so that no other file gets its inode number.
    backup: Option<Arc<File>>,
}

impl<T: Storable> Left<T> {
    fn new(path: &Path, value: T) -> Self {
        let backup = open_backup(path).map(Arc::new);
        Self { value, backup }
    }

    /// The newest version known to be good. Every save makes a new file of the backup: another one
    /// than was left is from another process, and newer than what this one left. (The text doesn't
    /// tell. It can be the same again after two saves.)
    fn last_good(&self, path: &Path) -> T {
        let id = |f: &File| f.metadata().ok().map(|m| (m.dev(), m.ino()));
        let left = self.backup.as_deref().map(id);
        open_backup(path)
            .filter(|backup| Some(id(backup)) != left)
            .and_then(|backup| read_backup(&backup, Some(&self.value)))
            .unwrap_or_else(|| self.value.clone())
    }
}

/// One persisted JSON file. Writes run on the [`Writer`] thread and merge with changes
/// other Filespace processes saved meanwhile (see [`Merge`]).
pub struct Store<T> {
    path: PathBuf,
    /// What this process last read or saved, without what others changed since it started.
    base: T,
    left: Left<T>,
    /// False when the file exists but could not be read: saving would replace it.
    writable: bool,
    /// Value being written and the writer's reply.
    pending: Option<(T, std::sync::mpsc::Receiver<std::io::Result<Left<T>>>)>,
    writer: Writer,
}

impl<T: Storable> Store<T> {
    /// Read `path`. A damaged file is copied to `*.invalid-<timestamp>` and the `.bak`
    /// (else defaults) restored; an unreadable one (permissions, I/O error) makes the store
    /// read-only for this session so it is never overwritten with defaults. With
    /// `may_write` false the file is only read, never repaired or saved.
    pub fn open(path: PathBuf, writer: &Writer, may_write: bool) -> (Store<T>, Loaded<T>) {
        let mut problems = Vec::new();
        // repairs below must not race a save from another window
        let lock = if may_write {
            lock_file(&path)
        } else {
            Ok(None)
        };
        let mut writable = may_write;
        if let Err(e) = &lock {
            writable = false;
            problems.push(format!("could not be locked ({e})"));
        }
        let mut rewrite = false;
        let backup = open_backup(&path).and_then(|b| read_backup::<T>(&b, None));
        let value = match std::fs::read(&path) {
            Ok(text) => match parse_lenient(&text, backup.as_ref()) {
                Ok((value, false)) => value,
                Ok((value, true)) => {
                    let now = match &backup {
                        Some(_) => "taken from the backup",
                        None => "reset",
                    };
                    problems.push(format!(
                        "had entries that were not recognized and were {now}"
                    ));
                    if writable {
                        match keep_aside(&path) {
                            Ok(aside) => {
                                problems
                                    .push(format!("the original was kept as {}", aside.display()));
                                rewrite = true;
                            }
                            Err(e) => {
                                writable = false;
                                problems.push(format!("could not be kept aside ({e})"));
                            }
                        }
                    }
                    value
                }
                Err(e) => {
                    problems.push(format!("could not be read ({e})"));
                    problems.push(
                        if backup.is_some() {
                            "the backup was loaded"
                        } else {
                            "defaults were loaded"
                        }
                        .into(),
                    );
                    let value = backup.unwrap_or_default();
                    if writable {
                        match keep_aside(&path) {
                            // restored now, and in one step: if Filespace stopped with no file in
                            // place, the next start would load defaults
                            Ok(aside) => {
                                problems.push(format!(
                                    "the damaged file was saved as {}",
                                    aside.display()
                                ));
                                if let Err(e) = write_json(&path, &value, false) {
                                    writable = false;
                                    problems.push(format!("could not be restored ({e})"));
                                }
                            }
                            Err(e) => {
                                writable = false;
                                problems.push(format!("could not be kept aside ({e})"));
                            }
                        }
                    }
                    value
                }
            },
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => T::default(),
            Err(e) => {
                writable = false;
                problems.push(format!("could not be read ({e})"));
                T::default()
            }
        };
        let left = Left::new(&path, value.clone());
        drop(lock);
        let message = (!problems.is_empty()).then(|| {
            let saved = if may_write && !writable {
                "; changes to it will not be saved this session"
            } else {
                ""
            };
            format!("{} {}{saved}", path.display(), problems.join("; "))
        });
        (
            Store {
                path,
                base: value.clone(),
                left,
                writable,
                pending: None,
                writer: writer.clone(),
            },
            Loaded {
                value,
                message,
                rewrite,
            },
        )
    }

    pub fn base(&self) -> &T {
        &self.base
    }

    /// Start writing `value` in the background. Returns false (nothing started) while the
    /// previous write is still running or the store is read-only.
    pub fn start(&mut self, value: &T) -> bool {
        if !self.writable || self.pending.is_some() {
            return false;
        }
        let (tx, rx) = std::sync::mpsc::channel();
        let (path, base, ours) = (self.path.clone(), self.base.clone(), value.clone());
        let left = self.left.clone();
        let job: Job = Box::new(move || {
            let _ = tx.send(write_merged(&path, &base, &ours, &left));
        });
        if self.writer.0.send(job).is_err() {
            return false;
        }
        self.pending = Some((value.clone(), rx));
        true
    }

    /// Result of the running write once it is done (waiting for it if `wait`).
    pub fn finish(&mut self, wait: bool) -> Option<std::io::Result<()>> {
        use std::sync::mpsc::TryRecvError;
        let (_, rx) = self.pending.as_ref()?;
        let reply = if wait {
            rx.recv().ok()
        } else {
            match rx.try_recv() {
                Ok(r) => Some(r),
                Err(TryRecvError::Empty) => return None,
                Err(TryRecvError::Disconnected) => None,
            }
        };
        let (value, _) = self.pending.take()?;
        let result = reply.unwrap_or_else(|| Err(std::io::Error::other("the save thread stopped")));
        Some(result.map(|left| {
            self.base = value;
            self.left = left;
        }))
    }
}

/// Merge `ours` into the file as it is now (another window may have saved since `base`)
/// and write the result. Runs on the writer thread under a lock shared by all processes.
fn write_merged<T: Storable>(
    path: &Path,
    base: &T,
    ours: &T,
    left: &Left<T>,
) -> std::io::Result<Left<T>> {
    let _lock = lock_file(path)?;
    let mut damaged = false;
    let theirs = match std::fs::read(path) {
        Ok(text) => {
            // what this version cannot read counts as it last was, not as removed
            let good = left.last_good(path);
            let (theirs, lossy) = parse_lenient(&text, Some(&good)).unwrap_or((good, true));
            if lossy {
                keep_aside(path)?;
                damaged = true;
            }
            Some(theirs)
        }
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => None,
        Err(e) => return Err(e),
    };
    let value = match theirs {
        Some(theirs) if theirs != *base => T::merge(base, ours, &theirs),
        _ => ours.clone(),
    };
    write_json(path, &value, !damaged)?;
    Ok(Left::new(path, value))
}

/// Advisory lock serializing read-merge-write cycles on `path` across processes. `None`
/// where nothing can be locked; saves then run unlocked as before.
fn lock_file(path: &Path) -> std::io::Result<Option<File>> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let lock = path.with_extension("json.lock");
    locked(&lock, dirs::runtime_dir(), File::lock)
}

/// Lock the file `path` with `take`. If its file system has no locks, a file in the folder
/// `local` takes its place: the windows on this computer still take turns.
fn locked(
    path: &Path,
    local: Option<PathBuf>,
    take: impl Fn(&File) -> std::io::Result<()>,
) -> std::io::Result<Option<File>> {
    let open = |path: &Path| {
        let mut options = File::options();
        match options.create(true).truncate(false).write(true).open(path) {
            // reading is enough, e.g. for a file that Filespace made as root
            Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => File::open(path),
            file => file,
        }
    };
    let file = open(path)?;
    match take(&file) {
        Err(e) if locking_unsupported(&e) => {
            let m = file.metadata()?;
            let name = format!("filespace-{:x}-{:x}.lock", m.dev(), m.ino());
            let Some(file) = local.and_then(|dir| open(&dir.join(name)).ok()) else {
                return Ok(None);
            };
            match take(&file) {
                Err(e) if locking_unsupported(&e) => Ok(None),
                taken => taken.map(|()| Some(file)),
            }
        }
        taken => taken.map(|()| Some(file)),
    }
}

/// E.g. NFS without a lock daemon.
fn locking_unsupported(e: &std::io::Error) -> bool {
    e.kind() == std::io::ErrorKind::Unsupported || e.raw_os_error() == Some(libc::ENOLCK)
}

/// The three store files of one Filespace process.
pub struct Stores {
    pub config: Store<Config>,
    pub user: Store<UserData>,
    pub session: Store<Session>,
    /// Held while this process owns the session.
    _session_lock: Option<File>,
}

impl Stores {
    /// Open the stores in `dir`. Only the first running Filespace process owns the session:
    /// windows opened later (Ctrl+N) never overwrite the main window's layout.
    pub fn open(dir: &Path) -> (Stores, Loaded<Config>, Loaded<UserData>, Loaded<Session>) {
        let writer = Writer::spawn();
        let _ = std::fs::create_dir_all(dir);
        let lock_path = dir.join("session.lock");
        let lock = locked(&lock_path, dirs::runtime_dir(), |f| Ok(f.try_lock()?));
        let (owner, session_lock, problem) = match lock {
            // without any lock: behave like a single window
            Ok(lock) => (true, lock, None),
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => (false, None, None),
            Err(e) => (false, None, Some(e)),
        };
        let (config, cfg) = Store::open(dir.join("config.json"), &writer, true);
        let (user, userdata) = Store::open(dir.join("userdata.json"), &writer, true);
        let (session, mut last) = Store::open(dir.join("session.json"), &writer, owner);
        if let Some(e) = problem {
            let text = format!("Open tabs won't be saved ({}: {e})", lock_path.display());
            last.message = Some(match last.message.take() {
                Some(m) => format!("{m}\n{text}"),
                None => text,
            });
        }
        (
            Stores {
                config,
                user,
                session,
                _session_lock: session_lock,
            },
            cfg,
            userdata,
            last,
        )
    }
}

/// Atomic save: write `<path>.tmp`, fsync, back up the old file to `.bak`, rename into place.
pub fn save_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
    write_json(path, value, true)
}

/// See [`save_json`]. A damaged file is replaced without `back_up`, as it must not take the
/// place of the good one.
fn write_json<T: Serialize>(path: &Path, value: &T, back_up: bool) -> std::io::Result<()> {
    use std::io::Write;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let data = serde_json::to_vec_pretty(value).map_err(std::io::Error::other)?;
    if std::fs::read(path).ok().as_deref() == Some(&data[..]) {
        return Ok(());
    }
    let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
    {
        let mut f = std::fs::File::create(&tmp)?;
        f.write_all(&data)?;
        f.sync_all()?;
    }
    if back_up && path.exists() {
        // always a new file, see `Left::last_good`
        let new = path.with_extension(format!("json.{}.bak", std::process::id()));
        let backup = path.with_extension("json.bak");
        let copied = std::fs::copy(path, &new).and_then(|_| std::fs::rename(&new, &backup));
        if copied.is_err() {
            let _ = std::fs::remove_file(&new);
        }
    }
    std::fs::rename(&tmp, path)?;
    if let Some(dir) = path.parent()
        && let Ok(d) = std::fs::File::open(dir)
    {
        let _ = d.sync_all();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// They were an error, and then nothing else in the file was saved either.
    #[test]
    fn paths_that_are_not_utf8_are_saved() {
        use std::os::unix::ffi::OsStrExt;
        let names = [
            &b"/50%25 \xff\xe9/f"[..],
            "/50%25 \u{e9}".as_bytes(),
            b"a//\xff/./",
            b"/a/\xff",
            // (and this is a folder called `file:`)
            b"file:///a/%FF",
            b"file:///a/\xff",
            b"recent://",
            b"",
        ];
        let paths = names.map(|name| PathBuf::from(std::ffi::OsStr::from_bytes(name)));
        let odd = paths[0].clone();
        let bookmark = |path: &PathBuf| Bookmark {
            path: path.clone(),
            label: None,
        };
        let user = UserData {
            bookmarks: paths.iter().map(bookmark).collect(),
            starred: paths.to_vec(),
            recents: paths.to_vec(),
            folder_rules: paths.clone().map(|p| (p, FolderRule::default())).into(),
            ..Default::default()
        };
        let config = Config {
            hidden_places: paths.to_vec(),
            ..Default::default()
        };
        let session = Session {
            layout: Some(crate::workspace::Workspace::new(odd, ViewPrefs::default()).layout()),
        };
        let dir = tempfile::tempdir().unwrap();
        let file = |name| dir.path().join(name);
        save_json(&file("user"), &user).unwrap();
        save_json(&file("config"), &config).unwrap();
        save_json(&file("session"), &session).unwrap();
        let read = |name| std::fs::read(file(name)).unwrap();
        let read_user: UserData = serde_json::from_slice(&read("user")).unwrap();
        assert_eq!(read_user, user);
        let read_config: Config = serde_json::from_slice(&read("config")).unwrap();
        assert_eq!(read_config, config);
        // (`==` for paths doesn't mind another "/")
        let bookmarks = read_user.bookmarks.into_iter().map(|b| b.path).collect();
        let rules = read_user.folder_rules.into_keys().collect();
        let mut sorted = paths.to_vec();
        sorted.sort();
        for (read, saved) in [
            (bookmarks, &paths[..]),
            (read_user.starred, &paths),
            (read_user.recents, &paths),
            (read_config.hidden_places, &paths),
            (rules, &sorted),
        ] {
            let read: Vec<_> = read.iter().map(|path| path.as_os_str()).collect();
            let saved: Vec<_> = saved.iter().map(|path| path.as_os_str()).collect();
            assert_eq!(read, saved);
        }
        assert_eq!(
            serde_json::from_slice::<Session>(&read("session")).unwrap(),
            session
        );
        // others are saved as before
        let text = serde_json::to_string(&Bookmark {
            path: "file:///a/%FF".into(),
            label: None,
        });
        assert!(text.unwrap().contains(r#""file:///a/%FF""#));
    }

    #[test]
    fn partial_config_loads_with_defaults() {
        let c: Config = serde_json::from_str(r#"{"show_hidden": true}"#).unwrap();
        assert!(c.show_hidden);
        assert!(c.inspector_follow_playhead);
        assert!(c.show_orientation_gizmo);
        assert_eq!(c.drop_action, DropChoice::Ask);
        assert!(!c.show_recent_locations);
        assert!(c.hidden_places.is_empty());
        assert!(c.preload_audio_views);
        assert!(c.preload_audio_neighbors);
        assert!(c.preload_on_hover);
        assert!(c.preload_around_cursor);
        assert!(c.preload_folder_previews);
        assert_eq!(c.ui_font_size, Config::default().ui_font_size);
    }

    #[test]
    fn an_unknown_folder_icon_keeps_the_other_options() {
        use crate::ui::folder_icon::FolderIcons;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let writer = Writer::spawn();
        for unknown in [r#""Brown""#, "7", "null"] {
            let text = format!(r#"{{"show_hidden": true, "folder_icons": {unknown}}}"#);
            std::fs::write(&path, text).unwrap();
            let loaded = Store::<Config>::open(path.clone(), &writer, true).1;
            assert!(loaded.value.show_hidden);
            assert_eq!(loaded.value.folder_icons, FolderIcons::Accent);
            assert_eq!(loaded.message, None);
        }
        for icons in FolderIcons::ALL {
            let config = Config {
                folder_icons: icons,
                ..Config::default()
            };
            save_json(&path, &config).unwrap();
            let loaded = Store::<Config>::open(path.clone(), &writer, true).1;
            assert_eq!((loaded.value, loaded.message), (config, None));
        }
    }

    #[test]
    fn audio_preload_limits_scale_with_ram_allowance() {
        let mut c = Config {
            asset_cache_mb: 32,
            ..Default::default()
        };
        let low = c.audio_preload_limits();
        c.asset_cache_mb = 256;
        let mid = c.audio_preload_limits();
        c.asset_cache_mb = 1000;
        let high = c.audio_preload_limits();
        c.asset_cache_mb = 2048;
        let max = c.audio_preload_limits();
        assert!(low.0 < mid.0 && mid.0 < high.0 && high.0 < max.0);
        assert!(low.1 < mid.1 && mid.1 < high.1 && high.1 < max.1);
    }

    #[test]
    fn disabling_follow_playhead_survives_reload() {
        let config = Config {
            inspector_follow_playhead: false,
            ..Config::default()
        };
        let saved = serde_json::to_string(&config).unwrap();
        assert!(
            !serde_json::from_str::<Config>(&saved)
                .unwrap()
                .inspector_follow_playhead
        );
    }

    #[test]
    fn old_appearance_migrates_once() {
        let mut c: Config = serde_json::from_str(
            r#"{"dark_scheme":"Cockpit Dark","light_scheme":"Paper","ui_font_size":13.0}"#,
        )
        .unwrap();
        assert_eq!(c.appearance_version, 0);
        assert!(c.migrate_appearance());
        assert_eq!(
            (c.dark_scheme.as_str(), c.light_scheme.as_str()),
            ("System", "Paper")
        );
        assert!(c.ui_font_follow_system);
        assert!(!c.migrate_appearance());
        let mut big: Config = serde_json::from_str(r#"{"ui_font_size":16.0}"#).unwrap();
        big.migrate_appearance();
        assert!(!big.ui_font_follow_system);
        assert!(!Config::default().migrate_appearance());
        // the name of a scheme changes also later
        c.light_scheme = "Cockpit Light".into();
        assert!(c.migrate_appearance() && !c.migrate_appearance());
        assert_eq!(c.light_scheme, "Filespace Light");
    }

    #[test]
    fn what_was_saved_under_the_old_name_is_taken_over_once() {
        let dir = tempfile::tempdir().unwrap();
        let [old, new] = ["cockpit", "filespace"].map(|name| dir.path().join(name));
        let names = || {
            let names = std::fs::read_dir(dir.path()).unwrap().flatten();
            let mut names: Vec<_> = names.map(|e| e.file_name()).collect();
            names.sort();
            names
        };
        take_over(&old, &new);
        assert!(names().is_empty());
        std::fs::create_dir_all(old.join("scripts")).unwrap();
        std::fs::write(old.join("scripts/a.sh"), "a").unwrap();
        std::os::unix::fs::symlink("a.sh", old.join("scripts/b.sh")).unwrap();
        take_over(&old, &new);
        assert_eq!(std::fs::read(new.join("scripts/a.sh")).unwrap(), b"a");
        assert!(new.join("scripts/b.sh").is_symlink());
        assert_eq!(names(), ["cockpit", "filespace"]);
        // what has been changed since stays
        std::fs::write(new.join("scripts/a.sh"), "new").unwrap();
        take_over(&old, &new);
        assert_eq!(std::fs::read(new.join("scripts/a.sh")).unwrap(), b"new");
        // nothing is left of a copy that fails
        let blocked = dir.path().join("missing/filespace");
        take_over(&old, &blocked);
        assert_eq!(names(), ["cockpit", "filespace"]);
    }

    #[test]
    fn folder_rule_precedence() {
        let mut u = UserData::default();
        let grid = ViewPrefs {
            mode: crate::model::ViewMode::Grid,
            ..Default::default()
        };
        let list = ViewPrefs {
            mode: crate::model::ViewMode::List,
            ..Default::default()
        };
        u.folder_rules.insert(
            "/a".into(),
            FolderRule {
                prefs: grid.clone(),
                recursive: true,
            },
        );
        u.folder_rules.insert(
            "/a/b".into(),
            FolderRule {
                prefs: list.clone(),
                recursive: false,
            },
        );
        let d = ViewPrefs::default();
        assert_eq!(u.prefs_for(Path::new("/a/b"), &d), list);
        assert_eq!(u.prefs_for(Path::new("/a/b/c"), &d), grid);
        assert_eq!(u.prefs_for(Path::new("/a/x"), &d), grid);
        assert_eq!(u.prefs_for(Path::new("/z"), &d), d);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("filespace-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn save_now<T: Storable>(store: &mut Store<T>, value: &T) {
        assert!(store.start(value));
        store.finish(true).unwrap().unwrap();
    }

    fn inode(path: &Path) -> u64 {
        std::os::unix::fs::MetadataExt::ino(&std::fs::metadata(path).unwrap())
    }

    /// The copies of files that couldn't be read.
    fn kept_aside(dir: &Path) -> Vec<PathBuf> {
        let mut files = std::fs::read_dir(dir).unwrap().flatten().map(|e| e.path());
        let aside = |p: &PathBuf| p.to_string_lossy().contains(".invalid-");
        files.by_ref().filter(aside).collect()
    }

    fn on_disk<T: Storable>(path: &Path) -> T {
        serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap()
    }

    #[test]
    fn atomic_save_roundtrip() {
        let dir = temp_dir("roundtrip");
        let p = dir.join("u.json");
        let mut u = UserData::default();
        u.push_recent(Path::new("/tmp"));
        save_json(&p, &u).unwrap();
        let writer = Writer::spawn();
        let (_, back) = Store::<UserData>::open(p.clone(), &writer, true);
        assert!(back.message.is_none());
        assert_eq!(back.value, u);
        std::fs::write(&p, "{broken").unwrap();
        std::fs::remove_file(p.with_extension("json.bak")).ok();
        let (_, back) = Store::<UserData>::open(p.clone(), &writer, true);
        assert!(back.message.is_some() && !back.rewrite);
        assert!(
            p.exists(),
            "defaults are written back after a damaged file is kept aside"
        );
        assert_eq!(back.value, UserData::default());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bad_keymap_does_not_reset_options() {
        let dir = temp_dir("cfg");
        let p = dir.join("config.json");
        std::fs::write(
            &p,
            r#"{"show_hidden": true, "keymap": {"overrides": {"NoSuchCommand": ["Ctrl+K"]}}}"#,
        )
        .unwrap();
        let (_, c) = Store::<Config>::open(p, &Writer::spawn(), true);
        assert!(c.value.show_hidden);
        assert_eq!(c.value.keymap, Keymap::default());
        assert!(c.message.is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn list_and_map_merges_keep_both_sides() {
        let p = |s: &str| PathBuf::from(s);
        let base = vec![p("/a"), p("/b")];
        // ours removed /a and added /x; theirs added /y
        let merged = merge_list(&base, &[p("/b"), p("/x")], &[p("/a"), p("/b"), p("/y")]);
        assert_eq!(merged, vec![p("/b"), p("/x"), p("/y")]);
        // theirs removed /b, ours only reordered → their removal stays
        assert_eq!(
            merge_list(&base, &[p("/b"), p("/a"), p("/x")], &[p("/a")]),
            vec![p("/a"), p("/x")]
        );
        assert_eq!(merge_list(&base, &base, &[p("/z")]), vec![p("/z")]);

        let base: BTreeMap<&str, u8> = [("keep", 1), ("gone", 2), ("edit", 3)].into();
        let ours: BTreeMap<&str, u8> = [("keep", 1), ("edit", 4), ("new", 5)].into();
        let theirs: BTreeMap<&str, u8> =
            [("keep", 9), ("gone", 2), ("edit", 3), ("theirs", 6)].into();
        let merged = merge_map(&base, &ours, &theirs);
        assert_eq!(
            merged,
            [("keep", 9), ("edit", 4), ("new", 5), ("theirs", 6)].into()
        );
    }

    #[test]
    fn options_inside_others_merge_one_by_one() {
        use crate::commands::CommandId;
        use crate::model::SortKey;
        let keys = |k: &str| vec![k.to_owned()];
        let mut base = Config::default();
        base.keymap.overrides = [
            (CommandId::Copy, keys("Ctrl+1")),
            (CommandId::Cut, keys("Ctrl+2")),
            (CommandId::Paste, keys("Ctrl+3")),
        ]
        .into();
        base.hidden_places = vec!["/shown again".into(), "/hidden".into()];

        let mut ours = base.clone();
        ours.default_view.zoom = 160.0;
        ours.keymap
            .overrides
            .insert(CommandId::Copy, keys("Ctrl+4"));
        ours.keymap.overrides.remove(&CommandId::Cut);
        ours.keymap
            .overrides
            .insert(CommandId::Rename, keys("Ctrl+5"));
        ours.hidden_places.push("/ours".into());
        let mut theirs = base.clone();
        theirs.default_view.sort.key = SortKey::Size;
        theirs.default_view.sort.ascending = !base.default_view.sort.ascending;
        theirs.keymap.overrides.remove(&CommandId::Paste);
        theirs
            .keymap
            .overrides
            .insert(CommandId::Undo, keys("Ctrl+6"));
        theirs.hidden_places = vec!["/hidden".into(), "/theirs".into()];

        let mut both = theirs.clone();
        both.default_view.zoom = 160.0;
        both.keymap.overrides = [
            (CommandId::Copy, keys("Ctrl+4")),
            (CommandId::Rename, keys("Ctrl+5")),
            (CommandId::Undo, keys("Ctrl+6")),
        ]
        .into();
        both.hidden_places = vec!["/hidden".into(), "/ours".into(), "/theirs".into()];
        assert_eq!(Config::merge(&base, &ours, &theirs), both);
        // the other way round only the order of what both added differs
        both.hidden_places = vec!["/hidden".into(), "/theirs".into(), "/ours".into()];
        assert_eq!(Config::merge(&base, &theirs, &ours), both);

        // changed in both windows: the one that saves last wins
        theirs.default_view.zoom = 48.0;
        assert_eq!(
            Config::merge(&base, &ours, &theirs).default_view.zoom,
            160.0
        );
        // removed there, but changed here
        theirs.keymap.overrides.remove(&CommandId::Copy);
        let merged = Config::merge(&base, &ours, &theirs);
        assert_eq!(merged.keymap.overrides[&CommandId::Copy], keys("Ctrl+4"));
    }

    #[test]
    fn two_windows_keep_each_others_changes() {
        let dir = temp_dir("windows");
        let seed = UserData {
            starred: vec!["/old".into()],
            ..Default::default()
        };
        save_json(&dir.join("userdata.json"), &seed).unwrap();
        let (mut a, cfg_a, user_a, _) = Stores::open(&dir);
        let (mut b, cfg_b, user_b, _) = Stores::open(&dir);
        let (mut cfg_a, mut user_a, mut cfg_b, mut user_b) =
            (cfg_a.value, user_a.value, cfg_b.value, user_b.value);

        // B stars a file; A then unstars /old and navigates (recents) with its stale copy
        user_b.starred.push("/new".into());
        save_now(&mut b.user, &user_b);
        user_a.starred.clear();
        user_a.push_recent(Path::new("/visited"));
        save_now(&mut a.user, &user_a);
        let disk: UserData = on_disk(&dir.join("userdata.json"));
        assert_eq!(disk.starred, vec![PathBuf::from("/new")]);
        assert_eq!(disk.recents, vec![PathBuf::from("/visited")]);
        // A's next save still knows /new was not its own removal
        user_a.bookmarks.push(Bookmark {
            path: "/bm".into(),
            label: None,
        });
        save_now(&mut a.user, &user_a);
        let disk: UserData = on_disk(&dir.join("userdata.json"));
        assert_eq!(disk.starred, vec![PathBuf::from("/new")]);
        assert_eq!(disk.bookmarks.len(), 1);

        // options: each window re-applies only what it changed
        cfg_b.theme = ThemeChoice::Light;
        save_now(&mut b.config, &cfg_b);
        cfg_a.sidebar_width = 321.0;
        save_now(&mut a.config, &cfg_a);
        let disk: Config = on_disk(&dir.join("config.json"));
        assert_eq!(
            (disk.theme, disk.sidebar_width),
            (ThemeChoice::Light, 321.0)
        );

        // only the first window owns the session; that is no problem to report
        let session = Session { layout: None };
        assert_eq!(Stores::open(&dir).3.message, None);
        assert!(a.session.start(&session));
        assert!(!b.session.start(&session));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_broken_session_lock_is_reported() {
        let dir = temp_dir("sessionlock");
        std::fs::create_dir_all(dir.join("session.lock")).unwrap();
        let (mut stores, _, _, session) = Stores::open(&dir);
        assert!(
            session
                .message
                .unwrap()
                .contains("Open tabs won't be saved")
        );
        assert!(!stores.session.start(&Session { layout: None }));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn nested_fields_may_be_missing_or_unknown() {
        let text = r#"{"starred": ["/s"], "folder_rules": {"/a": {"prefs": {"mode": "Grid", "sort": {"key": "Size"}, "future": 1}}}}"#;
        let (u, lossy) = parse_lenient::<UserData>(text.as_bytes(), None).unwrap();
        assert!(!lossy);
        let rule = &u.folder_rules[Path::new("/a")];
        assert_eq!(rule.prefs.mode, crate::model::ViewMode::Grid);
        assert_eq!(rule.prefs.sort.key, crate::model::SortKey::Size);
        assert!(rule.prefs.sort.ascending && !rule.recursive);
        assert_eq!(rule.prefs.zoom, ViewPrefs::default().zoom);

        // a value from a newer version only resets its own top-level field
        let text =
            r#"{"starred": ["/s"], "folder_rules": {"/a": {"prefs": {"mode": "Hologram"}}}}"#;
        let (u, lossy) = parse_lenient::<UserData>(text.as_bytes(), None).unwrap();
        assert!(lossy);
        assert_eq!(u.starred, vec![PathBuf::from("/s")]);
        assert!(u.folder_rules.is_empty());
    }

    #[test]
    fn damaged_file_falls_back_to_backup() {
        let dir = temp_dir("bak");
        let p = dir.join("userdata.json");
        let u = UserData {
            starred: vec!["/kept".into()],
            ..Default::default()
        };
        save_json(&p, &u).unwrap();
        save_json(&p, &UserData::default()).unwrap(); // the starred version becomes .bak
        // (not even text, as after a crash of the computer)
        std::fs::write(&p, b"{\"starred\": [\"\xff\0").unwrap();
        let damaged = inode(&p);
        let writer = Writer::spawn();
        let (mut store, loaded) = Store::<UserData>::open(p.clone(), &writer, true);
        assert!(!loaded.rewrite && loaded.message.is_some());
        assert_eq!(loaded.value.starred, vec![PathBuf::from("/kept")]);
        // a copy was kept: the file itself stayed in its place until the restored one replaced
        // it, as with none there the next start would load defaults
        let aside = kept_aside(&dir);
        assert_eq!(aside.len(), 1);
        assert_ne!(inode(&aside[0]), damaged);
        // restored on disk right away, not only at the next save
        assert_eq!(
            on_disk::<UserData>(&p).starred,
            vec![PathBuf::from("/kept")]
        );
        let mut u = loaded.value;
        u.push_recent(Path::new("/r"));
        save_now(&mut store, &u);
        assert_eq!(
            on_disk::<UserData>(&p).starred,
            vec![PathBuf::from("/kept")]
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn damaged_entries_come_from_the_backup() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("userdata.json");
        let starred = |path: &str| UserData {
            starred: vec![path.into()],
            ..Default::default()
        };
        save_json(&path, &starred("/kept")).unwrap();
        save_json(&path, &UserData::default()).unwrap(); // the starred version becomes .bak
        std::fs::write(&path, r#"{"starred": 7, "recents": ["/r"]}"#).unwrap();
        let (mut store, loaded) = Store::<UserData>::open(path.clone(), &Writer::spawn(), true);
        assert!(loaded.rewrite && loaded.message.unwrap().contains("backup"));
        let expected = UserData {
            recents: vec!["/r".into()],
            ..starred("/kept")
        };
        assert_eq!(loaded.value, expected);
        save_now(&mut store, &loaded.value);
        assert_eq!(on_disk::<UserData>(&path), expected);
    }

    #[test]
    fn unreadable_file_is_never_overwritten() {
        let dir = temp_dir("eio");
        let p = dir.join("userdata.json");
        // reading a directory fails with an error other than NotFound
        std::fs::create_dir_all(&p).unwrap();
        let (mut store, loaded) = Store::<UserData>::open(p.clone(), &Writer::spawn(), true);
        assert!(loaded.message.is_some());
        let mut u = loaded.value;
        u.push_recent(Path::new("/x"));
        assert!(!store.start(&u));
        assert!(p.is_dir());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn unreadable_fields_on_disk_are_not_merged_as_removals() {
        let dir = temp_dir("lossy-save");
        let p = dir.join("userdata.json");
        let u = UserData {
            starred: vec!["/kept".into()],
            ..Default::default()
        };
        save_json(&p, &u).unwrap();
        let (mut store, loaded) = Store::<UserData>::open(p.clone(), &Writer::spawn(), true);
        // another (newer) Filespace writes a starred value this version cannot read
        std::fs::write(&p, r#"{"starred": 123, "recents": ["/theirs"]}"#).unwrap();
        let mut ours = loaded.value;
        ours.push_recent(Path::new("/ours"));
        save_now(&mut store, &ours);
        let disk: UserData = on_disk(&p);
        assert_eq!(disk.starred, vec![PathBuf::from("/kept")]);
        assert_eq!(
            disk.recents,
            vec![PathBuf::from("/ours"), PathBuf::from("/theirs")]
        );
        let aside = kept_aside(&dir);
        assert!(std::fs::read_to_string(&aside[0]).unwrap().contains("123"));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn saves_fail_rather_than_run_without_the_lock() {
        let dir = temp_dir("nolock");
        let p = dir.join("userdata.json");
        let (mut store, loaded) = Store::<UserData>::open(p.clone(), &Writer::spawn(), true);
        // a directory where the lock file belongs makes locking fail
        std::fs::remove_file(p.with_extension("json.lock")).unwrap();
        std::fs::create_dir_all(p.with_extension("json.lock")).unwrap();
        assert!(store.start(&loaded.value));
        assert!(store.finish(true).unwrap().is_err());
        assert!(!p.exists());
        std::fs::create_dir_all(dir.join("session.lock")).unwrap();
        let (mut stores, ..) = Stores::open(&dir);
        assert!(!stores.session.start(&Session::default()));
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn failed_restore_leaves_the_damaged_file() {
        let dir = temp_dir("restore-fail");
        let p = dir.join("userdata.json");
        save_json(
            &p,
            &UserData {
                starred: vec!["/kept".into()],
                ..Default::default()
            },
        )
        .unwrap();
        save_json(&p, &UserData::default()).unwrap();
        std::fs::write(&p, "{broken").unwrap();
        // a directory in place of the temp file makes the restore write fail
        std::fs::create_dir_all(p.with_extension(format!("json.{}.tmp", std::process::id())))
            .unwrap();
        let (mut store, loaded) = Store::<UserData>::open(p.clone(), &Writer::spawn(), true);
        assert_eq!(loaded.value.starred, vec![PathBuf::from("/kept")]);
        assert_eq!(std::fs::read_to_string(&p).unwrap(), "{broken");
        assert!(!store.start(&loaded.value));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// The file is damaged while Filespace runs and the save fails as well: the damaged file has
    /// to be there for the next start, which then restores the backup.
    #[test]
    fn a_failed_save_leaves_a_damaged_file_for_the_next_start() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let good = Config {
            show_hidden: true,
            ..Config::default()
        };
        save_json(&path, &Config::default()).unwrap();
        save_json(&path, &good).unwrap();
        std::fs::copy(&path, path.with_extension("json.bak")).unwrap();
        std::fs::write(&path, "{ damaged").unwrap();
        // the temporary file cannot be created
        let tmp = path.with_extension(format!("json.{}.tmp", std::process::id()));
        std::fs::create_dir(&tmp).unwrap();
        let left = Left::new(&path, good.clone());
        assert!(write_merged(&path, &good, &good, &left).is_err());
        std::fs::remove_dir(&tmp).unwrap();
        assert_eq!(std::fs::read_to_string(&path).unwrap(), "{ damaged");
        let loaded = Store::<Config>::open(path, &Writer::spawn(), true).1;
        assert_eq!(loaded.value, good);
    }

    fn star(store: &mut Stores, user: &mut UserData, path: &str) {
        user.starred.push(path.into());
        save_now(&mut store.user, user);
    }

    fn starred(dir: &Path) -> Vec<PathBuf> {
        let mut starred = on_disk::<UserData>(&dir.join("userdata.json")).starred;
        starred.sort();
        starred
    }

    /// The file is damaged while two windows are open. The next save has to bring back all that is
    /// known: what this window saved and what is in the backup from the other one.
    #[test]
    fn a_file_damaged_meanwhile_keeps_the_changes_of_all_windows() {
        for damaged in ["{ damaged", r#"{"starred": 7}"#] {
            let dir = tempfile::tempdir().unwrap();
            let dir = dir.path();
            let file = dir.join("userdata.json");
            let ((mut a, _, user_a, _), (mut b, _, user_b, _)) =
                (Stores::open(dir), Stores::open(dir));
            let (mut user_a, mut user_b) = (user_a.value, user_b.value);
            star(&mut b, &mut user_b, "/b1");
            star(&mut a, &mut user_a, "/a1");

            // this window saved last, so the backup is older than what it knows
            std::fs::write(&file, damaged).unwrap();
            star(&mut a, &mut user_a, "/a2");
            assert_eq!(starred(dir), ["/a1", "/a2", "/b1"].map(PathBuf::from));

            // the other one saved since: the backup has what it saved before the damage
            star(&mut b, &mut user_b, "/b2");
            star(&mut b, &mut user_b, "/b3");
            std::fs::write(&file, damaged).unwrap();
            star(&mut a, &mut user_a, "/a3");
            let known = ["/a1", "/a2", "/a3", "/b1", "/b2"];
            assert_eq!(starred(dir), known.map(PathBuf::from));

            // both damaged files were kept, and neither became the backup
            assert_eq!(kept_aside(dir).len(), 2);
            on_disk::<UserData>(&file.with_extension("json.bak"));
        }
    }

    /// The backup has the same text again after the other window saved twice.
    #[test]
    fn a_newer_backup_is_not_known_by_its_text() {
        for damaged in ["{ damaged", r#"{"starred": 7}"#] {
            let dir = tempfile::tempdir().unwrap();
            let dir = dir.path();
            let file = dir.join("userdata.json");
            let backup = || std::fs::read(file.with_extension("json.bak")).unwrap();
            let (mut a, _, user_a, _) = Stores::open(dir);
            let mut user_a = user_a.value;
            star(&mut a, &mut user_a, "/x");
            star(&mut a, &mut user_a, "/a");
            let left = backup();

            let (mut b, _, user_b, _) = Stores::open(dir);
            let mut user_b = user_b.value;
            user_b.starred.retain(|p| p != Path::new("/a"));
            save_now(&mut b.user, &user_b);
            star(&mut b, &mut user_b, "/b");
            assert!(backup() == left);

            // (what was saved last is only in the damaged file)
            std::fs::write(&file, damaged).unwrap();
            star(&mut a, &mut user_a, "/c");
            assert_eq!(starred(dir), ["/c", "/x"].map(PathBuf::from));
        }
    }

    #[test]
    fn without_locks_the_runtime_folder_stands_in() {
        let dir = tempfile::tempdir().unwrap();
        let (path, local) = (dir.path().join("session.lock"), dir.path().join("run"));
        std::fs::create_dir(&local).unwrap();
        std::fs::write(&path, "").unwrap();
        let here = inode(&path);
        let take = |f: &File| match std::os::unix::fs::MetadataExt::ino(&f.metadata()?) == here {
            true => Err(std::io::ErrorKind::Unsupported.into()),
            false => Ok(f.try_lock()?),
        };
        let taken = |e: std::io::Error| e.kind() == std::io::ErrorKind::WouldBlock;
        let first = locked(&path, Some(local.clone()), take).unwrap();
        assert!(first.is_some());
        let second = locked(&path, Some(local.clone()), take);
        assert!(second.is_err_and(taken));
        drop(first);
        assert!(locked(&path, Some(local), take).unwrap().is_some());
        // no such folder either, or it can't lock: go on without
        assert!(locked(&path, None, take).unwrap().is_none());
        let none = |_: &File| Err(std::io::ErrorKind::Unsupported.into());
        let local = Some(dir.path().join("run"));
        assert!(locked(&path, local, none).unwrap().is_none());
        let missing = Some(dir.path().join("missing"));
        assert!(locked(&path, missing, take).unwrap().is_none());
    }

    /// E.g. one that belongs to root since Filespace ran as root.
    #[test]
    fn a_lock_file_that_can_only_be_read_is_enough() {
        use std::os::unix::fs::PermissionsExt;
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.json");
        let lock = path.with_extension("json.lock");
        std::fs::write(&lock, "").unwrap();
        std::fs::set_permissions(&lock, std::fs::Permissions::from_mode(0o444)).unwrap();
        let held = lock_file(&path).unwrap().unwrap();
        assert_eq!(
            inode(&lock),
            std::os::unix::fs::MetadataExt::ino(&held.metadata().unwrap())
        );
        let other = locked(&lock, None, |f| Ok(f.try_lock()?));
        assert!(other.is_err_and(|e| e.kind() == std::io::ErrorKind::WouldBlock));
    }

    #[test]
    fn full_recents_keep_what_both_windows_visited() {
        let visit = |u: &UserData, p: &str| {
            let mut u = u.clone();
            u.push_recent(Path::new(p));
            u
        };
        let base = (0..MAX_RECENTS).fold(UserData::default(), |u, i| visit(&u, &format!("/{i}")));
        assert_eq!(base.recents.len(), MAX_RECENTS);
        let merged = UserData::merge(&base, &visit(&base, "/ours"), &visit(&base, "/theirs"));
        assert_eq!(merged.recents.len(), MAX_RECENTS);
        assert_eq!(merged.recents[..2], ["/ours", "/theirs"].map(PathBuf::from));

        // the oldest folder visited again here, while it made room for another one there
        let (again, other) = (visit(&base, "/0"), visit(&base, "/theirs"));
        assert!(!other.recents.contains(&PathBuf::from("/0")));
        for (ours, theirs, first) in [
            (&again, &other, ["/0", "/theirs"]),
            (&other, &again, ["/theirs", "/0"]),
        ] {
            let merged = UserData::merge(&base, ours, theirs);
            assert_eq!(merged.recents[..2], first.map(PathBuf::from));
            assert_eq!(merged.recents.len(), MAX_RECENTS);
            assert!(!merged.recents.contains(&PathBuf::from("/1")));
        }

        // nothing changed here: the other list as it is
        assert_eq!(UserData::merge(&base, &base, &again).recents, again.recents);
        // nothing changed there: ours
        let ours = ["/0", "/new", "/0"];
        let ours = ours.iter().fold(base.clone(), |u, p| visit(&u, p));
        assert_eq!(UserData::merge(&base, &ours, &base).recents, ours.recents);
        assert_eq!(ours.recent_changes.0.len(), MAX_RECENTS);
    }

    #[test]
    fn cleared_recents_stay_cleared() {
        let dir = temp_dir("recents");
        let (a, _, user_a, _) = Stores::open(&dir);
        let (b, _, user_b, _) = Stores::open(&dir);
        let mut a = (a.user, user_a.value);
        let mut b = (b.user, user_b.value);
        let saved = |(store, user): &mut (Store<UserData>, UserData)| {
            save_now(store, user);
            on_disk::<UserData>(&dir.join("userdata.json")).recents
        };
        a.1.push_recent(Path::new("/a"));
        assert_eq!(saved(&mut a), [PathBuf::from("/a")]);
        b.1.push_recent(Path::new("/b"));
        assert_eq!(saved(&mut b), ["/b", "/a"].map(PathBuf::from));

        // also what this window never had in its own list
        b.1.clear_recents();
        assert!(saved(&mut b).is_empty());
        // the other window still shows its folder, and doesn't bring it back
        a.1.push_recent(Path::new("/c"));
        assert_eq!(a.1.recents, ["/c", "/a"].map(PathBuf::from));
        assert_eq!(saved(&mut a), [PathBuf::from("/c")]);

        // with nothing of its own to clear
        b.1.clear_recents();
        assert!(saved(&mut b).is_empty());
        // back at the same folder before it is saved
        b.1.push_recent(Path::new("/d"));
        a.1.push_recent(Path::new("/e"));
        saved(&mut b);
        assert_eq!(saved(&mut a), ["/e", "/d"].map(PathBuf::from));
        b.1.clear_recents();
        b.1.push_recent(Path::new("/d"));
        assert_eq!(saved(&mut b), [PathBuf::from("/d")]);
        // only once: what is visited from then on stays
        a.1.push_recent(Path::new("/f"));
        saved(&mut a);
        b.1.push_recent(Path::new("/g"));
        assert_eq!(saved(&mut b), ["/g", "/f", "/d"].map(PathBuf::from));

        // cleared there: visits here since then count, also if they leave our list as it was
        let ours = b.1.recents.clone();
        for visits in [vec!["/g"], vec!["/d", "/g"]] {
            a.1.clear_recents();
            assert!(saved(&mut a).is_empty());
            for p in &visits {
                b.1.push_recent(Path::new(p));
            }
            assert_eq!(b.1.recents, ours);
            let latest_first: Vec<_> = visits.iter().rev().map(PathBuf::from).collect();
            assert_eq!(saved(&mut b), latest_first);
        }
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
