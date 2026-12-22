//! Persistence service (design doc 7.7): configuration, durable user data, and session
//! state live in separate JSON files under `$XDG_CONFIG_HOME/cockpit/`. Saves go through
//! a temp file + atomic rename and keep a `.bak` of the previous version. Files that fail
//! to parse are preserved as `*.invalid-<timestamp>` and defaults are loaded.

use crate::commands::Keymap;
use crate::model::ViewPrefs;
use crate::workspace::Layout;
use serde::{Deserialize, Serialize, de::DeserializeOwned};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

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

/// What a plain drag-and-drop of files inside Cockpit does (Ctrl, Shift and Alt still copy,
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
    /// Draw files with Cockpit's own icons instead of the desktop's icon theme.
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
    pub calculate_folder_sizes: bool,
    pub locale_dates: bool,
    pub date_format: String,
    pub track_recents: bool,
    /// Show the recently visited folders as a sidebar section (they always feed GoTo).
    pub show_recent_locations: bool,
    /// Plain drops inside Cockpit: ask, move or copy.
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
        if self.appearance_version >= APPEARANCE_VERSION {
            return false;
        }
        if self.dark_scheme == "Cockpit Dark" {
            self.dark_scheme = "System".into();
        }
        if self.light_scheme == "Cockpit Light" {
            self.light_scheme = "System".into();
        }
        self.ui_font_follow_system = self.ui_font_size == 13.0;
        self.appearance_version = APPEARANCE_VERSION;
        true
    }
}

#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct Bookmark {
    pub path: PathBuf,
    /// Optional display label (defaults to the folder name).
    #[serde(default)]
    pub label: Option<String>,
}

/// Folder view rule scope (design doc 6.3): exact folder, or folder + descendants.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
pub struct FolderRule {
    pub prefs: ViewPrefs,
    /// Applies to descendants too.
    pub recursive: bool,
}

/// Durable user data: bookmarks, recents, layouts, folder rules.
#[derive(Clone, Debug, PartialEq, Serialize, Deserialize)]
#[serde(default)]
pub struct UserData {
    pub schema_version: u32,
    pub bookmarks: Vec<Bookmark>,
    pub starred: Vec<PathBuf>,
    /// Most recent first.
    pub recents: Vec<PathBuf>,
    pub layouts: BTreeMap<String, Layout>,
    pub folder_rules: BTreeMap<PathBuf, FolderRule>,
}

impl Default for UserData {
    fn default() -> Self {
        UserData {
            schema_version: SCHEMA_VERSION,
            bookmarks: vec![],
            starred: vec![],
            recents: vec![],
            layouts: BTreeMap::new(),
            folder_rules: BTreeMap::new(),
        }
    }
}

impl UserData {
    pub fn push_recent(&mut self, p: &Path) {
        self.recents.retain(|r| r != p);
        self.recents.insert(0, p.to_path_buf());
        self.recents.truncate(50);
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
    if let Some(path) = std::env::var_os("COCKPIT_CONFIG_DIR") {
        return PathBuf::from(path);
    }
    dirs::config_dir()
        .unwrap_or_else(|| PathBuf::from("."))
        .join("cockpit")
}

pub fn config_path() -> PathBuf {
    config_dir().join("config.json")
}
pub fn userdata_path() -> PathBuf {
    config_dir().join("userdata.json")
}
pub fn session_path() -> PathBuf {
    config_dir().join("session.json")
}

/// Load a JSON file; on parse error keep the broken file aside and return defaults + message.
pub fn load_json<T: DeserializeOwned + Default>(path: &Path) -> (T, Option<String>) {
    match std::fs::read_to_string(path) {
        Ok(s) => match serde_json::from_str::<T>(&s) {
            Ok(v) => (v, None),
            Err(e) => {
                let stamp = chrono::Local::now().format("%Y%m%d-%H%M%S");
                let aside = path.with_extension(format!("json.invalid-{stamp}"));
                let _ = std::fs::rename(path, &aside);
                (
                    T::default(),
                    Some(format!(
                        "{} could not be read ({e}); saved as {} and defaults loaded",
                        path.display(),
                        aside.display()
                    )),
                )
            }
        },
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => (T::default(), None),
        Err(e) => (T::default(), Some(format!("{}: {e}", path.display()))),
    }
}

/// Load the config. If it fails to parse only because of key bindings / favorites (e.g. a
/// command id from another version), drop those two fields instead of resetting everything.
pub fn load_config(path: &Path) -> (Config, Option<String>) {
    if let Ok(text) = std::fs::read_to_string(path)
        && serde_json::from_str::<Config>(&text).is_err()
        && let Ok(mut v) = serde_json::from_str::<serde_json::Value>(&text)
    {
        if let Some(obj) = v.as_object_mut() {
            obj.remove("keymap");
            obj.remove("favorite_commands");
        }
        if let Ok(c) = serde_json::from_value::<Config>(v) {
            return (
                c,
                Some("Some key bindings in config.json were not recognized and were reset".into()),
            );
        }
    }
    load_json(path)
}

/// Atomic save: write `<path>.tmp`, fsync, back up the old file to `.bak`, rename into place.
pub fn save_json<T: Serialize>(path: &Path, value: &T) -> std::io::Result<()> {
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
    if path.exists() {
        let _ = std::fs::copy(path, path.with_extension("json.bak"));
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
        for unknown in [r#""Brown""#, "7", "null"] {
            let text = format!(r#"{{"show_hidden": true, "folder_icons": {unknown}}}"#);
            std::fs::write(&path, text).unwrap();
            let (config, message) = load_config(&path);
            assert!(config.show_hidden);
            assert_eq!(config.folder_icons, FolderIcons::Accent);
            assert_eq!(message, None);
        }
        for icons in FolderIcons::ALL {
            let config = Config {
                folder_icons: icons,
                ..Config::default()
            };
            save_json(&path, &config).unwrap();
            assert_eq!(load_config(&path), (config, None));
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

    #[test]
    fn atomic_save_roundtrip() {
        let dir = std::env::temp_dir().join(format!("cockpit-test-{}", std::process::id()));
        let p = dir.join("u.json");
        let mut u = UserData::default();
        u.push_recent(Path::new("/tmp"));
        save_json(&p, &u).unwrap();
        let (back, err): (UserData, _) = load_json(&p);
        assert!(err.is_none());
        assert_eq!(back, u);
        std::fs::write(&p, "{broken").unwrap();
        let (_d, err): (UserData, _) = load_json(&p);
        assert!(err.is_some());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn bad_keymap_does_not_reset_options() {
        let dir = std::env::temp_dir().join(format!("cockpit-cfg-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("config.json");
        std::fs::write(
            &p,
            r#"{"show_hidden": true, "keymap": {"overrides": {"NoSuchCommand": ["Ctrl+K"]}}}"#,
        )
        .unwrap();
        let (c, warn) = load_config(&p);
        assert!(c.show_hidden);
        assert!(warn.is_some());
        let _ = std::fs::remove_dir_all(dir);
    }
}
