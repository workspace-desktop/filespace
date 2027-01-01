//! Searchable Options window: every Config field with label + description, filtered by a
//! search box (matches labels and descriptions), grouped (Appearance, Files, Layout,
//! Integration, Key Bindings with conflict display). Edits a draft and applies live.

use crate::commands::{Chord, CommandId};
use crate::config::{ClickMode, Config, DropChoice, InspectorDock, NewFolderView, ThemeChoice};
use crate::fs::search::Fuzzy;
use crate::fs::web::WebAccess;
use crate::model::{GroupBy, SortKey};
use crate::ui::dialogs::{no_lone_word, no_lone_word_in, no_lone_word_within};
use crate::ui::folder_icon::FolderIcons;
use crate::ui::tips::{Tip, name_all};
use crate::ui::{Shared, Theme, chrome, glass, menu, palette};
use egui::{Id, Key, RichText, Ui, WidgetInfo, WidgetType, vec2};
use egui_phosphor::regular as ph;
use std::collections::BTreeMap;
use std::sync::LazyLock;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Category {
    Appearance,
    Files,
    Cache,
    Layout,
    Integration,
    KeyBindings,
}

impl Category {
    pub const ALL: [Category; 6] = [
        Category::Appearance,
        Category::Files,
        Category::Cache,
        Category::Layout,
        Category::Integration,
        Category::KeyBindings,
    ];
    pub fn label(self) -> &'static str {
        match self {
            Category::Appearance => "Appearance",
            Category::Files => "Files & Folders",
            Category::Cache => "Cache & Preloading",
            Category::Layout => "Layout",
            Category::Integration => "Integration",
            Category::KeyBindings => "Key Bindings",
        }
    }
    fn icon(self) -> &'static str {
        match self {
            Category::Appearance => ph::PALETTE,
            Category::Files => ph::FOLDERS,
            Category::Cache => ph::HARD_DRIVES,
            Category::Layout => ph::SQUARES_FOUR,
            Category::Integration => ph::TERMINAL_WINDOW,
            Category::KeyBindings => ph::KEYBOARD,
        }
    }
}

/// How a setting is edited.
pub enum Kind {
    Bool(fn(&Config) -> bool, fn(&mut Config, bool)),
    Choice(
        fn(&Config) -> usize,
        fn(&mut Config, usize),
        &'static [&'static str],
    ),
    Slider {
        get: fn(&Config) -> f32,
        set: fn(&mut Config, f32),
        min: f32,
        max: f32,
        step: f64,
        suffix: &'static str,
    },
    Text {
        field: fn(&mut Config) -> &mut String,
        hint: &'static str,
    },
    /// Custom control drawing directly on the draft.
    Custom(fn(&mut Ui, &mut Config, &Theme)),
}

pub struct SettingDef {
    pub category: Category,
    pub label: &'static str,
    pub description: &'static str,
    pub kind: Kind,
}

fn s(category: Category, label: &'static str, description: &'static str, kind: Kind) -> SettingDef {
    SettingDef {
        category,
        label,
        description,
        kind,
    }
}

/// The table of every user-facing `Config` field (`schema_version` is internal; `keymap` is
/// edited in the Key Bindings section).
pub static SETTINGS: LazyLock<Vec<SettingDef>> = LazyLock::new(|| {
    use crate::config::LongNames;
    use Category::*;
    vec![
        // ---------------- appearance
        s(
            Appearance,
            "Theme",
            "Follow the system light/dark preference or force one",
            Kind::Choice(
                |c| match c.theme {
                    ThemeChoice::FollowSystem => 0,
                    ThemeChoice::Dark => 1,
                    ThemeChoice::Light => 2,
                },
                |c, v| {
                    c.theme = [
                        ThemeChoice::FollowSystem,
                        ThemeChoice::Dark,
                        ThemeChoice::Light,
                    ][v]
                },
                &["Follow system", "Dark", "Light"],
            ),
        ),
        s(
            Appearance,
            "Dark color scheme",
            "Color scheme used in dark mode",
            Kind::Custom(|ui, c, _| scheme_combo(ui, "dark_scheme", &mut c.dark_scheme)),
        ),
        s(
            Appearance,
            "Light color scheme",
            "Color scheme used in light mode",
            Kind::Custom(|ui, c, _| scheme_combo(ui, "light_scheme", &mut c.light_scheme)),
        ),
        s(
            Appearance,
            "Match the Workspace theme",
            "On the Workspace desktop, the System color scheme takes the colors, corners and light of its theme",
            Kind::Bool(|c| c.match_workspace, |c, v| c.match_workspace = v),
        ),
        s(
            Appearance,
            "Folder icons",
            "Color of Filespace's folder icon in the file views. “Desktop icon theme” uses your desktop's folders instead.",
            Kind::Choice(
                |c| c.folder_icons as usize,
                |c, v| c.folder_icons = FolderIcons::ALL[v],
                FolderIcons::LABELS,
            ),
        ),
        s(
            Appearance,
            "Filespace's file icons",
            "Draw files with Filespace's own icons. When off, they come from your desktop's icon theme.",
            Kind::Bool(|c| c.own_file_icons, |c, v| c.own_file_icons = v),
        ),
        s(
            Appearance,
            "Use system font size",
            "Follow the interface font size set in the desktop's settings",
            Kind::Bool(
                |c| c.ui_font_follow_system,
                |c, v| c.ui_font_follow_system = v,
            ),
        ),
        s(
            Appearance,
            "UI font size",
            "Text size of the interface (changing it stops following the system size)",
            Kind::Slider {
                get: |c| c.ui_font_size,
                set: |c, v| {
                    c.ui_font_size = v;
                    c.ui_font_follow_system = false;
                },
                min: 9.0,
                max: 24.0,
                step: 0.5,
                suffix: " pt",
            },
        ),
        s(
            Appearance,
            "Scroll speed",
            "Distance scrolled per mouse-wheel notch (1× ≈ three rows)",
            Kind::Slider {
                get: |c| c.scroll_speed,
                set: |c, v| c.scroll_speed = v,
                min: 0.25,
                max: 4.0,
                step: 0.25,
                suffix: "×",
            },
        ),
        s(
            Appearance,
            "Wide scroll bars",
            "Always show scroll bars wide, not only under the pointer",
            Kind::Bool(|c| c.wide_scroll_bars, |c, v| c.wide_scroll_bars = v),
        ),
        s(
            Appearance,
            "Inspector font size",
            "Text size of previews in the Inspector",
            Kind::Slider {
                get: |c| c.inspector_font_size,
                set: |c, v| c.inspector_font_size = v,
                min: 9.0,
                max: 24.0,
                step: 0.5,
                suffix: " pt",
            },
        ),
        s(
            Appearance,
            "Density",
            "Spacing between rows and controls",
            Kind::Choice(
                |c| c.density.min(2) as usize,
                |c, v| c.density = v as u8,
                &["Compact", "Normal", "Comfortable"],
            ),
        ),
        s(
            Appearance,
            "Rounded corners",
            "Round the corners of popups, rows and buttons",
            Kind::Bool(|c| c.rounded_corners, |c, v| c.rounded_corners = v),
        ),
        s(
            Appearance,
            "Animations",
            "Animate thumbnails fading in, tree expansion and scrolling",
            Kind::Bool(|c| c.animations, |c, v| c.animations = v),
        ),
        s(
            Appearance,
            "Alternating rows",
            "Shade every other row in Details and Tree views",
            Kind::Bool(|c| c.alternating_rows, |c, v| c.alternating_rows = v),
        ),
        s(
            Appearance,
            "Inactive panel opacity",
            "Dim the content of panels that do not have keyboard focus",
            Kind::Slider {
                get: |c| c.inactive_panel_opacity * 100.0,
                set: |c, v| c.inactive_panel_opacity = v / 100.0,
                min: 30.0,
                max: 100.0,
                step: 1.0,
                suffix: " %",
            },
        ),
        s(
            Appearance,
            "Tooltips",
            "Show tooltips when hovering buttons and items",
            Kind::Bool(|c| c.show_tooltips, |c, v| c.show_tooltips = v),
        ),
        s(
            Appearance,
            "Menus past the window",
            "Open a menu that is too high for the window in full, past its edge, instead of scrolling it",
            Kind::Bool(|c| c.menus_past_window, |c, v| c.menus_past_window = v),
        ),
        // ---------------- files
        s(
            Files,
            "Show hidden files",
            "Show dotfiles and other hidden items",
            Kind::Bool(|c| c.show_hidden, |c, v| c.show_hidden = v),
        ),
        s(
            Files,
            "Show file extensions",
            "Show extensions in file names",
            Kind::Bool(|c| c.show_extensions, |c, v| c.show_extensions = v),
        ),
        s(
            Files,
            "Shorten shared name beginnings",
            "Make room for the distinguishing part when a group of names starts alike",
            Kind::Bool(
                |c| c.shorten_shared_beginnings,
                |c, v| c.shorten_shared_beginnings = v,
            ),
        ),
        s(
            Files,
            "Long names",
            "Choose which part to keep when a name overflows",
            Kind::Choice(
                |c| c.long_names as usize,
                |c, v| c.long_names = [LongNames::CutEnd, LongNames::CutMiddle][v],
                &["Cut the end", "Cut the middle (keep extension)"],
            ),
        ),
        s(
            Files,
            "Shared beginning: minimum files",
            "Number of matching names needed to shorten their shared beginning",
            Kind::Custom(|ui, c, _| {
                ui.add(
                    egui::DragValue::new(&mut c.shared_beginning_min_files).range(2..=usize::MAX),
                );
            }),
        ),
        s(
            Files,
            "Shared beginning: minimum length",
            "Minimum number of shared characters before shortening",
            Kind::Custom(|ui, c, _| {
                ui.add(
                    egui::DragValue::new(&mut c.shared_beginning_min_length).range(1..=usize::MAX),
                );
            }),
        ),
        s(
            Files,
            "Folders first",
            "Sort folders before files",
            Kind::Bool(|c| c.folders_first, |c, v| c.folders_first = v),
        ),
        s(
            Files,
            "Path bar opens GoTo popup",
            "Clicking the path bar opens GoTo instead of an inline location field",
            Kind::Bool(|c| c.breadcrumb_popup, |c, v| c.breadcrumb_popup = v),
        ),
        s(
            Files,
            "Compact paths",
            "Shorten long paths in the breadcrumb header (…/parent/folder)",
            Kind::Bool(|c| c.compact_paths, |c, v| c.compact_paths = v),
        ),
        s(
            Files,
            "Highlight new files",
            "Fade in new entries with the accent colour when an open folder changes",
            Kind::Bool(|c| c.highlight_new_files, |c, v| c.highlight_new_files = v),
        ),
        s(
            Files,
            "Thumbnails",
            "Load image and video thumbnails in views",
            Kind::Bool(|c| c.show_thumbnails, |c, v| c.show_thumbnails = v),
        ),
        s(
            Files,
            "Show stars on files",
            "Mark each starred file and folder with a star in every view",
            Kind::Bool(|c| c.show_stars, |c, v| c.show_stars = v),
        ),
        s(
            Files,
            "Click to open",
            "Whether a single or double click opens items",
            Kind::Choice(
                |c| match c.click_mode {
                    ClickMode::Double => 0,
                    ClickMode::SingleFolders => 1,
                    ClickMode::Single => 2,
                },
                |c, v| {
                    c.click_mode = [
                        ClickMode::Double,
                        ClickMode::SingleFolders,
                        ClickMode::Single,
                    ][v]
                },
                &[
                    "Double-click opens",
                    "Single-click opens folders",
                    "Single-click opens everything",
                ],
            ),
        ),
        s(
            Files,
            "Double-click background goes up",
            "Double-clicking empty space opens the parent folder",
            Kind::Bool(
                |c| c.background_double_click_up,
                |c, v| c.background_double_click_up = v,
            ),
        ),
        s(
            Files,
            "Confirm moving to trash",
            "Ask before moving items to the trash",
            Kind::Bool(|c| c.confirm_trash, |c, v| c.confirm_trash = v),
        ),
        s(
            Files,
            "Confirm permanent delete",
            "Ask before deleting items permanently",
            Kind::Bool(|c| c.confirm_delete, |c, v| c.confirm_delete = v),
        ),
        s(
            Files,
            "Offer to run scripts",
            "Opening a script or a launcher (.desktop) asks whether to run or open it. When off, they \
             open like other files.",
            Kind::Bool(|c| c.ask_scripts, |c, v| c.ask_scripts = v),
        ),
        s(
            Files,
            "Calculate folder sizes",
            "Compute folder sizes in the background (size column, properties)",
            Kind::Bool(
                |c| c.calculate_folder_sizes,
                |c, v| c.calculate_folder_sizes = v,
            ),
        ),
        s(
            Files,
            "Locale dates",
            "Format dates using your locale instead of the custom format",
            Kind::Bool(|c| c.locale_dates, |c, v| c.locale_dates = v),
        ),
        s(
            Files,
            "Date format",
            "strftime-style format for dates, e.g. %Y-%m-%d %H:%M",
            Kind::Custom(date_format_control),
        ),
        s(
            Files,
            "When dropping files",
            "What dragging files onto a folder inside Filespace does. Hold Ctrl to copy, Shift to move or Alt to link instead",
            Kind::Choice(
                |c| match c.drop_action {
                    DropChoice::Ask => 0,
                    DropChoice::Move => 1,
                    DropChoice::Copy => 2,
                },
                |c, v| c.drop_action = [DropChoice::Ask, DropChoice::Move, DropChoice::Copy][v],
                &["Ask (Move / Copy menu)", "Move", "Copy"],
            ),
        ),
        s(
            Files,
            "Track recent locations",
            "Remember visited folders for GoTo and the sidebar",
            Kind::Bool(|c| c.track_recents, |c, v| c.track_recents = v),
        ),
        s(
            Files,
            "Show recent locations in sidebar",
            "List recently visited folders below Drives",
            Kind::Bool(
                |c| c.show_recent_locations,
                |c, v| c.show_recent_locations = v,
            ),
        ),
        // ---------------- cache & preloading
        s(
            Cache,
            "Keep max content in RAM",
            "Memory allowance for cached thumbnails, previews, and audio visuals in the filespace-cache process. Larger budgets preload more surrounding files automatically.",
            Kind::Custom(content_ram_control),
        ),
        s(
            Cache,
            "Preload alternate audio views",
            "Render the other audio view (waveform, spectrogram, or cover art) for the selected song ahead of switching tabs",
            Kind::Bool(|c| c.preload_audio_views, |c, v| c.preload_audio_views = v),
        ),
        s(
            Cache,
            "Preload neighboring audio files",
            "Pre-render waveforms, spectrograms, and covers for nearby audio files so stepping through a music folder feels instant",
            Kind::Bool(
                |c| c.preload_audio_neighbors,
                |c, v| c.preload_audio_neighbors = v,
            ),
        ),
        s(
            Cache,
            "Preload on hover",
            "Start preloading an item's preview after the pointer rests on it briefly",
            Kind::Bool(|c| c.preload_on_hover, |c, v| c.preload_on_hover = v),
        ),
        s(
            Cache,
            "Preload around cursor",
            "Preload previews for files around the selected item (up, down, left, right, and nearby items scaled by the RAM allowance)",
            Kind::Bool(
                |c| c.preload_around_cursor,
                |c, v| c.preload_around_cursor = v,
            ),
        ),
        s(
            Cache,
            "Preload folder previews",
            "Show up to three of a folder's files in its icon in Icons view",
            Kind::Bool(
                |c| c.preload_folder_previews,
                |c, v| c.preload_folder_previews = v,
            ),
        ),
        s(
            Cache,
            "Performance overlay",
            "Show app RAM, helper process RAM (preload & media), tracked content cache, and rendered FPS",
            Kind::Bool(|c| c.show_diagnostics, |c, v| c.show_diagnostics = v),
        ),
        s(
            Files,
            "Display newly opened folders as",
            "Keep the current view when you open another folder, or always use one view. Folders with a saved view always use it.",
            Kind::Choice(
                |c| match c.new_folder_view {
                    NewFolderView::KeepCurrent => 0,
                    NewFolderView::Details => 1,
                    NewFolderView::List => 2,
                    NewFolderView::Icons => 3,
                    NewFolderView::Tree => 4,
                    NewFolderView::Columns => 5,
                },
                |c, v| {
                    c.new_folder_view = [
                        NewFolderView::KeepCurrent,
                        NewFolderView::Details,
                        NewFolderView::List,
                        NewFolderView::Icons,
                        NewFolderView::Tree,
                        NewFolderView::Columns,
                    ][v];
                    if let Some(m) = c.new_folder_view.mode() {
                        c.default_view.mode = m;
                    }
                },
                &[
                    "Keep current view",
                    "Details",
                    "List",
                    "Icons",
                    "Tree",
                    "Columns",
                ],
            ),
        ),
        s(
            Files,
            "Default sort",
            "Sort order for folders without saved settings",
            Kind::Choice(
                |c| match c.default_view.sort.key {
                    SortKey::Name => 0,
                    SortKey::Size => 1,
                    SortKey::Modified => 2,
                    SortKey::Created => 3,
                    SortKey::Type => 4,
                    SortKey::Activity => 5,
                    SortKey::Manual => 6,
                },
                |c, v| {
                    c.default_view.sort.key = [
                        SortKey::Name,
                        SortKey::Size,
                        SortKey::Modified,
                        SortKey::Created,
                        SortKey::Type,
                        SortKey::Activity,
                        SortKey::Manual,
                    ][v];
                    if c.default_view.sort.key == SortKey::Manual {
                        c.default_view.group = GroupBy::None;
                    }
                },
                &[
                    "Name",
                    "Size",
                    "Date modified",
                    "Date created",
                    "Type",
                    "Recent activity",
                    "Manual",
                ],
            ),
        ),
        s(
            Files,
            "Default sort ascending",
            "Sort ascending (A→Z, small→large, old→new)",
            Kind::Bool(
                |c| c.default_view.sort.ascending,
                |c, v| c.default_view.sort.ascending = v,
            ),
        ),
        s(
            Files,
            "Default grouping",
            "Grouping for folders without saved settings",
            Kind::Choice(
                |c| match c.default_view.group {
                    GroupBy::None => 0,
                    GroupBy::Type => 1,
                    GroupBy::Modified => 2,
                    GroupBy::Size => 3,
                },
                |c, v| {
                    c.default_view.group = [
                        GroupBy::None,
                        GroupBy::Type,
                        GroupBy::Modified,
                        GroupBy::Size,
                    ][v];
                    if c.default_view.group != GroupBy::None
                        && c.default_view.sort.key == SortKey::Manual
                    {
                        c.default_view.sort = Default::default();
                    }
                },
                &["None", "Type", "Date modified", "Size"],
            ),
        ),
        s(
            Files,
            "Default icon size",
            "Icon size (zoom) for folders without saved settings",
            Kind::Slider {
                get: |c| c.default_view.zoom,
                set: |c, v| c.default_view.zoom = v,
                min: 16.0,
                max: 256.0,
                step: 4.0,
                suffix: " px",
            },
        ),
        // ---------------- layout
        s(
            Layout,
            "Places",
            "Restore removed Places shortcuts, including Applications when that folder exists. Your folders and bookmarks are unchanged.",
            Kind::Custom(places_control),
        ),
        s(
            Layout,
            "Quick Access sidebar",
            "Show the bookmarks/places/drives sidebar",
            Kind::Bool(|c| c.show_sidebar, |c, v| c.show_sidebar = v),
        ),
        s(
            Layout,
            "Jump buttons",
            "Show two buttons below the files that jump to the top and the bottom of a long folder",
            Kind::Bool(|c| c.show_jump_buttons, |c, v| c.show_jump_buttons = v),
        ),
        s(
            Layout,
            "Sidebar width",
            "Default width of the Quick Access sidebar",
            Kind::Slider {
                get: |c| c.sidebar_width,
                set: |c, v| c.sidebar_width = v,
                min: 120.0,
                max: 480.0,
                step: 4.0,
                suffix: " px",
            },
        ),
        s(
            Layout,
            "MIDI SoundFont",
            "Path to an SF2 instrument bank for MIDI playback. Leave empty to use a nearby or installed SoundFont, or the built-in synth.",
            Kind::Text {
                field: |c| &mut c.midi_soundfont,
                hint: "/path/to/instruments.sf2",
            },
        ),
        s(
            Layout,
            "Compact tracker patterns",
            "Show only notes and instruments in the pattern view of tracker modules (MOD, XM, S3M, IT), so that more channels fit.",
            Kind::Bool(
                |c| c.inspector_module_compact,
                |c, v| c.inspector_module_compact = v,
            ),
        ),
        s(
            Layout,
            "Fit all tracker channels",
            "Squeeze every channel of a tracker pattern into the Inspector instead of scrolling sideways. Detail is dropped as the room runs out: first effects and volume, then instruments, then the text shrinks, and very wide songs show their notes as ticks.",
            Kind::Bool(
                |c| c.inspector_module_fit,
                |c, v| c.inspector_module_fit = v,
            ),
        ),
        s(
            Layout,
            "Show orientation gizmo",
            "Show the axis sphere for rotating, rolling and snapping the 3D model preview.",
            Kind::Bool(
                |c| c.show_orientation_gizmo,
                |c, v| c.show_orientation_gizmo = v,
            ),
        ),
        s(
            Layout,
            "Follow playhead",
            "Center the zoomed waveform or spectrogram during playback. Pan to suspend following until the next seek, or until selecting another file when views reset.",
            Kind::Bool(
                |c| c.inspector_follow_playhead,
                |c, v| c.inspector_follow_playhead = v,
            ),
        ),
        s(
            Layout,
            "Keep playing when switching files",
            "While playing in the Inspector, start each selected media file automatically. Pause to stop. Non-media files stop sound but keep your playback preference.",
            Kind::Bool(
                |c| c.inspector_keep_playing,
                |c, v| c.inspector_keep_playing = v,
            ),
        ),
        s(
            Layout,
            "Decode videos on the graphics card",
            "Less work for the processor with large videos in the Inspector. With some graphics cards, videos look wrong or don't play. Takes effect with the next video.",
            Kind::Bool(
                |c| c.inspector_graphics_card,
                |c, v| c.inspector_graphics_card = v,
            ),
        ),
        s(
            Layout,
            "Format Markdown",
            "Show Markdown files in the Inspector with headings, lists and tables instead of as source text. Pictures from the web load only when you click Load.",
            Kind::Bool(|c| c.inspector_markdown, |c, v| c.inspector_markdown = v),
        ),
        s(
            Layout,
            "Media from the web",
            "Play streams and show pictures and text from web addresses (type one in the location bar), and open what playlists and Markdown files on this computer link to. Just selecting a file never connects, not even with “Always connect”.",
            Kind::Choice(
                |c| match c.web_access {
                    WebAccess::Ask => 0,
                    WebAccess::Allow => 1,
                    WebAccess::Off => 2,
                },
                |c, v| c.web_access = [WebAccess::Ask, WebAccess::Allow, WebAccess::Off][v],
                &["Ask first", "Always connect", "Off"],
            ),
        ),
        s(
            Layout,
            "Keep view when switching files",
            "Preserve audio zoom and follow state, image zoom and pan, and 3D camera and wireframe when selecting another file.",
            Kind::Bool(|c| c.inspector_keep_view, |c, v| c.inspector_keep_view = v),
        ),
        s(
            Layout,
            "Inspector",
            "Show the Inspector preview panel",
            Kind::Bool(|c| c.show_inspector, |c, v| c.show_inspector = v),
        ),
        s(
            Layout,
            "Inspector position",
            "Dock the Inspector on the right or at the bottom",
            Kind::Choice(
                |c| match c.inspector_dock {
                    InspectorDock::Right => 0,
                    InspectorDock::Bottom => 1,
                },
                |c, v| c.inspector_dock = [InspectorDock::Right, InspectorDock::Bottom][v],
                &["Right", "Bottom"],
            ),
        ),
        s(
            Layout,
            "Inspector size",
            "Default width (or height when docked at the bottom) of the Inspector",
            Kind::Slider {
                get: |c| c.inspector_size,
                set: |c, v| c.inspector_size = v,
                min: 160.0,
                max: 900.0,
                step: 10.0,
                suffix: " px",
            },
        ),
        // ---------------- integration
        s(
            Integration,
            "Git integration",
            "Show local branch, tracking and working-tree status (requires git)",
            Kind::Bool(|c| c.vcs_git, |c, v| c.vcs_git = v),
        ),
        s(
            Integration,
            "Jujutsu integration",
            "Show jj bookmarks and last snapshot status without updating the working copy (requires jj)",
            Kind::Bool(|c| c.vcs_jj, |c, v| c.vcs_jj = v),
        ),
        s(
            Integration,
            "Breezy integration",
            "Show branch nickname and working-tree status (requires brz)",
            Kind::Bool(|c| c.vcs_breezy, |c, v| c.vcs_breezy = v),
        ),
        s(
            Integration,
            "Mercurial integration",
            "Show branch, bookmarks, revision and working-tree status (requires hg)",
            Kind::Bool(|c| c.vcs_mercurial, |c, v| c.vcs_mercurial = v),
        ),
        s(
            Integration,
            "Terminal command",
            "Command used by Open Terminal Here; {dir} is replaced by the folder. Scripts run in the same terminal without its options, if Filespace knows it. Empty = auto-detect",
            Kind::Text {
                field: terminal_field,
                hint: "auto-detect (e.g. kitty --directory {dir})",
            },
        ),
        s(
            Integration,
            "Search ignore list",
            "Folder names skipped when flattening/searching (comma separated)",
            Kind::Custom(search_ignore_control),
        ),
        s(
            Integration,
            "Favorite commands",
            "Commands pinned to the top of the Command Palette (star them there with Ctrl+D)",
            Kind::Custom(favorites_control),
        ),
    ]
});

fn terminal_field(c: &mut Config) -> &mut String {
    &mut c.terminal
}

/// Built-in and user color scheme names.
pub fn scheme_names() -> Vec<String> {
    crate::ui::theme::scheme_names()
}

fn scheme_combo(ui: &mut Ui, salt: &str, value: &mut String) {
    menu::combo(
        ui,
        egui::ComboBox::from_id_salt(salt)
            .selected_text(value.as_str())
            .width(200.0),
        |ui| {
            crate::ui::theme::refresh_schemes(ui.ctx());
            for n in scheme_names() {
                menu::select_value(ui, value, n.clone(), n);
            }
        },
    );
}

/// Render `fmt` with chrono without panicking on invalid specifiers.
pub fn date_example(fmt: &str) -> Result<String, ()> {
    use std::fmt::Write;
    let mut s = String::new();
    write!(s, "{}", chrono::Local::now().format(fmt)).map_err(|_| ())?;
    Ok(s)
}

/// A text for a button as wide as there is room.
fn on_button(ui: &Ui, text: &str) -> String {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let room = ui.available_width() - 2.0 * ui.spacing().button_padding.x;
    no_lone_word_within(ui, text, &font, room)
}

fn places_control(ui: &mut Ui, c: &mut Config, _theme: &Theme) {
    const RESTORE: &str = "Restore default Places";
    let button = egui::Button::new(on_button(ui, RESTORE));
    let button = ui.add_enabled(!c.hidden_places.is_empty(), button);
    if button.called(RESTORE).clicked() {
        c.hidden_places.clear();
    }
}

fn content_ram_control(ui: &mut Ui, c: &mut Config, theme: &Theme) {
    let mut mb = c.asset_cache_mb.clamp(16, 4096);
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            let slider = ui.add(
                egui::Slider::new(&mut mb, 16..=4096)
                    .logarithmic(true)
                    .show_value(false),
            );
            let drag = ui.add(
                egui::DragValue::new(&mut mb)
                    .range(16..=4096)
                    .speed(16.0)
                    .suffix(" MB"),
            );
            if slider.changed() || drag.changed() {
                c.asset_cache_mb = mb;
            }
        });
        let (audio_slots, neighbors) = c.audio_preload_limits();
        ui.label(
            RichText::new(no_lone_word_in(ui, &format!(
                "Up to {neighbors} nearby audio files ({audio_slots} cached visuals) in filespace-cache"
            ), egui::TextStyle::Small))
            .small()
            .color(theme.text_dim),
        );
    });
}

fn date_format_control(ui: &mut Ui, c: &mut Config, theme: &Theme) {
    ui.vertical(|ui| {
        ui.add(
            egui::TextEdit::singleline(&mut c.date_format)
                .desired_width(200.0)
                .id_salt("opt_date_format"),
        );
        match date_example(&c.date_format) {
            Ok(ex) => ui.label(
                RichText::new(no_lone_word_in(
                    ui,
                    &format!("e.g. {ex}"),
                    egui::TextStyle::Small,
                ))
                .small()
                .color(theme.text_dim),
            ),
            Err(()) => ui.label(RichText::new("Invalid format").small().color(theme.error)),
        };
    });
}

fn search_ignore_control(ui: &mut Ui, c: &mut Config, _theme: &Theme) {
    let id = Id::new("opt_search_ignore_buf");
    let mut buf = ui
        .data(|d| d.get_temp::<String>(id))
        .unwrap_or_else(|| c.search_ignore.join(", "));
    let r = ui.add(
        egui::TextEdit::singleline(&mut buf)
            .desired_width(200.0)
            .id_salt("opt_search_ignore"),
    );
    if r.changed() {
        c.search_ignore = parse_list(&buf);
    }
    if r.has_focus() {
        ui.data_mut(|d| d.insert_temp(id, buf));
    } else {
        ui.data_mut(|d| d.remove::<String>(id));
    }
}

/// "a, b ,,c" -> ["a", "b", "c"]
pub fn parse_list(s: &str) -> Vec<String> {
    s.split(',')
        .map(str::trim)
        .filter(|x| !x.is_empty())
        .map(String::from)
        .collect()
}

fn favorites_control(ui: &mut Ui, c: &mut Config, theme: &Theme) {
    ui.vertical(|ui| {
        if c.favorite_commands.is_empty() {
            ui.label(RichText::new("None yet").color(theme.text_dim));
        }
        let mut remove = None;
        for (i, id) in c.favorite_commands.iter().enumerate() {
            ui.horizontal(|ui| {
                ui.label(RichText::new(ph::STAR).color(theme.warning));
                ui.label(id.label());
                if ui
                    .small_button(ph::X)
                    .tip("Remove from favorites")
                    .described(id.label())
                    .clicked()
                {
                    remove = Some(i);
                }
            });
        }
        if let Some(i) = remove {
            c.favorite_commands.remove(i);
        }
    });
}

pub struct OptionsState {
    pub search: String,
    pub draft: Config,
    pub just_opened: bool,
    /// Command whose binding is being captured.
    pub capturing: Option<crate::commands::CommandId>,
    pub category: Category,
    /// Show this command in the list of all key bindings, and give the keyboard to the button that adds one.
    pub reveal: Option<CommandId>,
    /// A captured chord that conflicts with other commands, awaiting confirmation:
    /// (command, chord text, commands already using it).
    pub pending_bind: Option<(CommandId, String, Vec<CommandId>)>,
    /// Last error from "Open config folder".
    pub error: Option<String>,
    fuzzy: Fuzzy,
}

impl OptionsState {
    pub fn new(cfg: &Config) -> OptionsState {
        OptionsState {
            search: String::new(),
            draft: cfg.clone(),
            just_opened: true,
            capturing: None,
            category: Category::Appearance,
            reveal: None,
            pending_bind: None,
            error: None,
            fuzzy: Fuzzy::default(),
        }
    }
}

fn matches_text(fz: &mut Fuzzy, q: &str, label: &str, rest: &[&str]) -> bool {
    if q.is_empty() {
        return true;
    }
    let mut hay = label.to_lowercase();
    for r in rest {
        hay.push(' ');
        hay.push_str(&r.to_lowercase());
    }
    let ql = q.to_lowercase();
    ql.split_whitespace().all(|w| hay.contains(w)) || fz.score(q, label).is_some()
}

fn setting_matches(fz: &mut Fuzzy, q: &str, d: &SettingDef) -> bool {
    matches_text(fz, q, d.label, &[d.description, d.category.label()])
}

fn command_matches(fz: &mut Fuzzy, q: &str, id: CommandId, keys: &[String]) -> bool {
    let k = keys.join(" ");
    matches_text(
        fz,
        q,
        id.label(),
        &[
            id.category(),
            id.description(),
            &k,
            "key binding shortcut hotkey",
        ],
    )
}

/// Egui key -> chord key name understood by the app's key matcher.
pub fn key_name(key: Key) -> String {
    match key {
        Key::ArrowLeft => "Left".into(),
        Key::ArrowRight => "Right".into(),
        Key::ArrowUp => "Up".into(),
        Key::ArrowDown => "Down".into(),
        Key::Plus => "Plus".into(),
        Key::Equals => "Equals".into(),
        Key::Minus => "Minus".into(),
        Key::Comma => "Comma".into(),
        Key::Space => "Space".into(),
        Key::Questionmark => "?".into(),
        k => k.name().to_string(),
    }
}

enum Captured {
    Chord(String),
    Cancel,
}

/// While capturing a binding, swallow all key/text events; the first key press (with its
/// modifiers) or extra mouse button becomes the chord. Escape alone cancels.
fn capture_chord(ctx: &egui::Context) -> Option<Captured> {
    let chord = |modifiers: &egui::Modifiers, key: String| {
        let mut chord = Chord {
            ctrl: modifiers.ctrl || modifiers.command,
            shift: modifiers.shift,
            alt: modifiers.alt,
            key,
        };
        chord.shift &= !chord.ignores_shift();
        Some(Captured::Chord(chord.display()))
    };
    // (these are pressed before the key that they belong to)
    let is_modifier = |key: Key| {
        use Key::*;
        let left = [ShiftLeft, ControlLeft, AltLeft, SuperLeft];
        let right = [ShiftRight, ControlRight, AltRight, SuperRight];
        left.contains(&key) || right.contains(&key)
    };
    ctx.input_mut(|i| {
        let mut out = None;
        i.events.retain(|e| match e {
            egui::Event::Key {
                key,
                pressed,
                repeat,
                modifiers,
                ..
            } => {
                // (Enter can still be held from the button that this began with)
                if *pressed && !*repeat && out.is_none() && !is_modifier(*key) {
                    if *key == Key::Escape && !modifiers.any() {
                        out = Some(Captured::Cancel);
                    } else {
                        out = chord(modifiers, key_name(*key));
                    }
                }
                false
            }
            egui::Event::Text(_) | egui::Event::Copy | egui::Event::Cut | egui::Event::Paste(_) => {
                false
            }
            egui::Event::PointerButton {
                button,
                pressed: true,
                modifiers,
                ..
            } if out.is_none() => {
                let name = match button {
                    egui::PointerButton::Extra1 => "Mouse4",
                    egui::PointerButton::Extra2 => "Mouse5",
                    _ => return true,
                };
                out = chord(modifiers, name.into());
                false
            }
            _ => true,
        });
        out
    })
}

fn add_binding(cfg: &mut Config, id: CommandId, chord: &str) {
    let mut keys = cfg.keymap.keys_for(id);
    let norm = |s: &str| Chord::parse(s).map(|c| c.display());
    if !keys.iter().any(|k| norm(k) == norm(chord)) {
        keys.push(chord.to_string());
    }
    set_keys(cfg, id, keys);
}

fn set_keys(cfg: &mut Config, id: CommandId, keys: Vec<String>) {
    let defaults: Vec<String> = id.default_keys().iter().map(|s| s.to_string()).collect();
    if keys == defaults {
        cfg.keymap.overrides.remove(&id);
    } else {
        cfg.keymap.overrides.insert(id, keys);
    }
}

/// Commands (other than `id`) already bound to `chord`.
pub fn chord_conflicts(cfg: &Config, id: CommandId, chord: &str) -> Vec<CommandId> {
    let mut tmp = cfg.keymap.clone();
    let mut keys = tmp.keys_for(id);
    keys.push(chord.to_string());
    tmp.overrides.insert(id, keys);
    let want = Chord::parse(chord).map(|c| c.display());
    let mut out: Vec<CommandId> = tmp
        .conflicts(id)
        .into_iter()
        .filter(|(c, _)| Some(c) == want.as_ref())
        .map(|(_, o)| o)
        .collect();
    out.dedup();
    out
}

/// Returns (keep_open, Some(new_config) when the draft changed this frame).
pub fn show(
    ctx: &egui::Context,
    state: &mut OptionsState,
    sh: &mut Shared,
) -> (bool, Option<Config>) {
    let theme = sh.theme.clone();
    let before = state.draft.clone();

    // ---- binding capture swallows the keyboard
    if let Some(id) = state.capturing {
        match capture_chord(ctx) {
            Some(Captured::Cancel) => state.capturing = None,
            Some(Captured::Chord(ch)) => {
                state.capturing = None;
                let conflicts = chord_conflicts(&state.draft, id, &ch);
                if conflicts.is_empty() {
                    add_binding(&mut state.draft, id, &ch);
                } else {
                    state.pending_bind = Some((id, ch, conflicts));
                }
            }
            None => {}
        }
    } else if !palette::take_key(ctx, Key::Escape).is_empty() && state.pending_bind.take().is_none()
    {
        return (false, None);
    }

    let id = Id::new("filespace_options");
    let just_opened = std::mem::replace(&mut state.just_opened, false);
    let mut close = false;
    let screen = ctx.content_rect();
    let size = vec2(
        (screen.width() - 48.0).min(880.0),
        (screen.height() - 80.0).clamp(240.0, 620.0),
    );
    let (_, outside) = palette::dialog_shell(ctx, id, &theme, size.x, |ui| {
        ui.set_height(size.y);
        ui.horizontal(|ui| {
            ui.label(RichText::new(ph::GEAR).size(18.0).color(theme.accent));
            ui.label(RichText::new("Options").heading().color(theme.text));
        });
        ui.add_space(4.0);
        let focus_search = just_opened && state.capturing.is_none() && state.reveal.is_none();
        palette::search_field(
            ui,
            &theme,
            id.with("search"),
            &mut state.search,
            "Search options and key bindings…",
            focus_search,
        );
        let q = state.search.trim().to_string();
        let footer_h = 36.0;
        let body_h = (ui.available_height() - footer_h).max(80.0);
        ui.horizontal_top(|ui| {
            // ---- category list
            ui.allocate_ui_with_layout(
                vec2(190.0, body_h),
                egui::Layout::top_down_justified(egui::Align::Min),
                |ui| {
                    ui.set_width(190.0);
                    let v = ui.visuals_mut();
                    v.selection.bg_fill = theme.chosen_row();
                    v.widgets.inactive.bg_stroke = egui::Stroke::NONE;
                    v.widgets.hovered.bg_stroke = egui::Stroke::NONE;
                    for cat in Category::ALL {
                        let count = if q.is_empty() {
                            None
                        } else if cat == Category::KeyBindings {
                            let fz = &mut state.fuzzy;
                            Some(
                                CommandId::ALL
                                    .iter()
                                    .filter(|c| {
                                        command_matches(
                                            fz,
                                            &q,
                                            **c,
                                            &state.draft.keymap.keys_for(**c),
                                        )
                                    })
                                    .count(),
                            )
                        } else {
                            let fz = &mut state.fuzzy;
                            Some(
                                SETTINGS
                                    .iter()
                                    .filter(|d| d.category == cat && setting_matches(fz, &q, d))
                                    .count(),
                            )
                        };
                        let mut text = format!("{}  {}", cat.icon(), cat.label());
                        if let Some(n) = count {
                            text.push_str(&format!("  ({n})"));
                        }
                        let selected = q.is_empty() && state.category == cat;
                        let dim = count == Some(0);
                        let rt = RichText::new(on_button(ui, &text)).color(if dim {
                            theme.text_dim
                        } else {
                            theme.text
                        });
                        let button = ui.add(egui::Button::selectable(selected, rt));
                        if button.called(&text).clicked() {
                            state.category = cat;
                            state.search.clear();
                            state.reveal = None;
                        }
                    }
                },
            );
            ui.separator();
            // ---- settings
            ui.vertical(|ui| {
                egui::ScrollArea::vertical()
                    .id_salt("options_scroll")
                    .max_height(body_h)
                    .auto_shrink([false, false])
                    .show(ui, |ui| {
                        if q.is_empty() {
                            if state.category == Category::KeyBindings {
                                key_bindings(ui, state, &theme, "");
                            } else {
                                ui.label(
                                    RichText::new(no_lone_word_in(
                                        ui,
                                        state.category.label(),
                                        egui::TextStyle::Heading,
                                    ))
                                    .heading()
                                    .color(theme.text),
                                );
                                ui.add_space(4.0);
                                let defs = SETTINGS.iter().filter(|d| d.category == state.category);
                                group(ui, &theme, |ui| {
                                    for d in defs {
                                        setting_row(ui, d, &mut state.draft, &theme);
                                    }
                                });
                            }
                        } else {
                            let mut any = false;
                            for cat in Category::ALL {
                                if cat == Category::KeyBindings {
                                    let fz = &mut state.fuzzy;
                                    let n = CommandId::ALL
                                        .iter()
                                        .filter(|c| {
                                            command_matches(
                                                fz,
                                                &q,
                                                **c,
                                                &state.draft.keymap.keys_for(**c),
                                            )
                                        })
                                        .count();
                                    if n > 0 {
                                        any = true;
                                        key_bindings(ui, state, &theme, &q);
                                    }
                                    continue;
                                }
                                let fz = &mut state.fuzzy;
                                let defs: Vec<&SettingDef> = SETTINGS
                                    .iter()
                                    .filter(|d| d.category == cat && setting_matches(fz, &q, d))
                                    .collect();
                                if defs.is_empty() {
                                    continue;
                                }
                                any = true;
                                let heading =
                                    no_lone_word_in(ui, cat.label(), egui::TextStyle::Body);
                                let heading = RichText::new(heading).strong();
                                ui.label(heading.color(theme.text_dim));
                                group(ui, &theme, |ui| {
                                    for d in defs {
                                        setting_row(ui, d, &mut state.draft, &theme);
                                    }
                                });
                                ui.add_space(8.0);
                            }
                            if !any {
                                let text = no_lone_word_in(
                                    ui,
                                    "No matching options",
                                    egui::TextStyle::Body,
                                );
                                ui.label(RichText::new(text).color(theme.text_dim));
                            }
                        }
                    });
            });
        });
        // ---- footer
        ui.separator();
        ui.horizontal(|ui| {
            if ui
                .button(format!(
                    "{} Reset all to defaults",
                    ph::ARROW_COUNTER_CLOCKWISE
                ))
                .clicked()
            {
                let favs = std::mem::take(&mut state.draft.favorite_commands);
                state.draft = Config::default();
                state.draft.favorite_commands = favs;
            }
            if ui
                .button(format!("{} Open config folder", ph::FOLDER_OPEN))
                .clicked()
            {
                let dir = crate::config::config_dir();
                let r = std::fs::create_dir_all(&dir).and_then(|_| {
                    std::process::Command::new("xdg-open")
                        .arg(&dir)
                        .spawn()
                        .map(|_| ())
                });
                state.error = r
                    .err()
                    .map(|e| format!("Could not open {}: {e}", dir.display()));
            }
            if let Some(e) = &state.error {
                ui.colored_label(theme.error, e);
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let b = egui::Button::new(RichText::new("Close").color(theme.on_accent))
                    .fill(theme.accent)
                    .min_size(vec2(84.0, 26.0));
                if ui.add(b).clicked() {
                    close = true;
                }
                ui.label(
                    RichText::new("Changes apply immediately")
                        .small()
                        .color(theme.text_dim),
                );
            });
        });
    });
    let changed = state.draft != before;
    let keep = !(close || (outside && state.capturing.is_none()));
    (keep, changed.then(|| state.draft.clone()))
}

fn setting_row(ui: &mut Ui, d: &SettingDef, cfg: &mut Config, theme: &Theme) {
    ui.push_id(d.label, |ui| {
        let w = ui.available_width();
        let control_w = 240.0f32.min(w * 0.45);
        ui.horizontal(|ui| {
            ui.allocate_ui_with_layout(
                vec2(w - control_w - 12.0, 0.0),
                egui::Layout::top_down(egui::Align::Min),
                |ui| {
                    ui.set_width(w - control_w - 12.0);
                    let label = no_lone_word_in(ui, d.label, egui::TextStyle::Body);
                    ui.label(RichText::new(label).color(theme.text));
                    let description = no_lone_word_in(ui, d.description, egui::TextStyle::Small);
                    ui.label(RichText::new(description).small().color(theme.text_dim));
                },
            );
            let control = |ui: &mut Ui| {
                match &d.kind {
                    Kind::Bool(get, set) => {
                        let mut v = get(cfg);
                        if toggle(ui, theme, &mut v).changed() {
                            set(cfg, v);
                        }
                    }
                    Kind::Choice(get, set, options) => {
                        let cur = get(cfg).min(options.len() - 1);
                        let mut v = cur;
                        menu::combo(
                            ui,
                            egui::ComboBox::from_id_salt("choice")
                                .selected_text(options[cur])
                                .width(200.0),
                            |ui| {
                                for (i, o) in options.iter().enumerate() {
                                    menu::select_value(ui, &mut v, i, *o);
                                }
                            },
                        );
                        if v != cur {
                            set(cfg, v);
                        }
                    }
                    Kind::Slider {
                        get,
                        set,
                        min,
                        max,
                        step,
                        suffix,
                    } => {
                        let mut v = get(cfg);
                        let r = ui.add(
                            // (the sizes of the panels are always the real ones, which a number that
                            // isn't complete yet must not change)
                            egui::Slider::new(&mut v, *min..=*max)
                                .step_by(*step)
                                // (or it already rounds what it shows)
                                .clamping(egui::SliderClamping::Edits)
                                .suffix(*suffix)
                                .update_while_editing(false),
                        );
                        if r.changed() {
                            set(cfg, v);
                        }
                    }
                    Kind::Text { field, hint } => {
                        ui.add(
                            egui::TextEdit::singleline(field(cfg))
                                .hint_text(*hint)
                                .desired_width(control_w),
                        );
                    }
                    Kind::Custom(f) => {
                        ui.with_layout(egui::Layout::top_down(egui::Align::Max), |ui| {
                            f(ui, cfg, theme)
                        });
                    }
                }
            };
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                name_all(ui, d.label, control);
            });
        });
        ui.add_space(6.0);
    });
}

/// A compact on/off switch.
pub fn toggle(ui: &mut Ui, theme: &Theme, on: &mut bool) -> egui::Response {
    let size = vec2(34.0, 18.0);
    let (rect, mut resp) = ui.allocate_exact_size(size, egui::Sense::click());
    if resp.clicked() {
        *on = !*on;
        resp.mark_changed();
    }
    resp.widget_info(|| WidgetInfo::selected(WidgetType::Checkbox, true, *on, ""));
    let t = ui.ctx().animate_bool_responsive(resp.id, *on);
    chrome::paint_switch(ui, theme, rect, (*on, t), theme.separator, 2.0);
    resp
}

/// Settings that belong together. On Workspace they are on a raised pane.
fn group(ui: &mut Ui, theme: &Theme, add: impl FnOnce(&mut Ui)) {
    match glass::card(theme) {
        Some(card) => {
            card.show(ui, add);
        }
        None => add(ui),
    }
}

fn key_bindings(ui: &mut Ui, state: &mut OptionsState, theme: &Theme, q: &str) {
    ui.label(RichText::new("Key Bindings").heading().color(theme.text));
    ui.label(
        RichText::new(no_lone_word_in(ui, "Click + and press a key combination to add a binding (Escape cancels). × removes a binding.", egui::TextStyle::Small))
            .small()
            .color(theme.text_dim),
    );
    ui.add_space(4.0);
    // pending conflicting binding
    if let Some((id, chord, others)) = state.pending_bind.clone() {
        egui::Frame::new()
            .stroke(egui::Stroke::new(1.0, theme.warning))
            .corner_radius(theme.round(4.0))
            .inner_margin(8)
            .show(ui, |ui| {
                let names: Vec<&str> = others.iter().map(|o| o.label()).collect();
                ui.colored_label(
                    theme.warning,
                    no_lone_word_in(
                        ui,
                        &format!(
                            "{} {chord} is already used by {}. Assign it to {} too?",
                            ph::WARNING,
                            names.join(", "),
                            id.label()
                        ),
                        egui::TextStyle::Body,
                    ),
                );
                ui.horizontal(|ui| {
                    if ui.button("Assign anyway").clicked() {
                        add_binding(&mut state.draft, id, &chord);
                        state.pending_bind = None;
                    }
                    if ui
                        .button(format!("Move to {}", id.label()))
                        .on_hover_text(no_lone_word("Remove it from the other commands"))
                        .clicked()
                    {
                        let want = Chord::parse(&chord).map(|c| c.display());
                        for o in &others {
                            let keys: Vec<String> = state
                                .draft
                                .keymap
                                .keys_for(*o)
                                .into_iter()
                                .filter(|k| Chord::parse(k).map(|c| c.display()) != want)
                                .collect();
                            set_keys(&mut state.draft, *o, keys);
                        }
                        add_binding(&mut state.draft, id, &chord);
                        state.pending_bind = None;
                    }
                    if ui.button("Cancel").clicked() {
                        state.pending_bind = None;
                    }
                });
            });
        ui.add_space(6.0);
    }
    // chord -> commands, for conflict display
    let mut by_chord: BTreeMap<String, Vec<CommandId>> = BTreeMap::new();
    for (c, id) in state.draft.keymap.bindings() {
        by_chord.entry(c.display()).or_default().push(id);
    }
    let mut last_cat = "";
    for &id in CommandId::ALL {
        let keys = state.draft.keymap.keys_for(id);
        if !command_matches(&mut state.fuzzy, q, id, &keys) {
            continue;
        }
        if id.category() != last_cat {
            last_cat = id.category();
            ui.add_space(4.0);
            ui.label(
                RichText::new(last_cat)
                    .small()
                    .strong()
                    .color(theme.text_dim),
            );
        }
        ui.push_id(id, |ui| {
            ui.horizontal(|ui| {
                let w = ui.available_width();
                ui.allocate_ui_with_layout(
                    vec2(w * 0.45, 0.0),
                    egui::Layout::top_down(egui::Align::Min),
                    |ui| {
                        ui.set_width(w * 0.45);
                        let label = no_lone_word_in(ui, id.label(), egui::TextStyle::Body);
                        ui.label(RichText::new(label).color(theme.text))
                            .on_hover_text(no_lone_word(id.description()));
                        ui.label(
                            RichText::new(no_lone_word_in(
                                ui,
                                id.description(),
                                egui::TextStyle::Small,
                            ))
                            .small()
                            .color(theme.text_dim),
                        );
                    },
                );
                ui.horizontal_wrapped(|ui| {
                    let mut remove: Option<usize> = None;
                    for (i, k) in keys.iter().enumerate() {
                        let disp = Chord::parse(k)
                            .map(|c| c.display())
                            .unwrap_or_else(|| k.clone());
                        let others: Vec<CommandId> = by_chord
                            .get(&disp)
                            .map(|v| v.iter().copied().filter(|o| *o != id).collect())
                            .unwrap_or_default();
                        let color = if others.is_empty() {
                            theme.text
                        } else {
                            theme.warning
                        };
                        let r = egui::Frame::new()
                            .stroke(egui::Stroke::new(
                                1.0,
                                if others.is_empty() {
                                    theme.separator
                                } else {
                                    theme.warning
                                },
                            ))
                            .fill(theme.surface)
                            .corner_radius(theme.round(3.0))
                            .inner_margin(egui::Margin::symmetric(5, 1))
                            .show(ui, |ui| {
                                ui.spacing_mut().item_spacing.x = 4.0;
                                ui.label(RichText::new(k).small().color(color));
                                let x = RichText::new(ph::X).small().color(theme.text_dim);
                                let x = ui
                                    .add(egui::Button::new(x).frame(false))
                                    .tip("Remove binding")
                                    .described(&format!("{k}, {}", id.label()));
                                if palette::answered(&x) {
                                    remove = Some(i);
                                }
                                x.contains_pointer()
                            });
                        if !others.is_empty() && !r.inner {
                            let names: Vec<&str> = others.iter().map(|o| o.label()).collect();
                            r.response.on_hover_text(no_lone_word(&format!(
                                "Also bound to: {}",
                                names.join(", ")
                            )));
                        }
                    }
                    if let Some(i) = remove {
                        let mut k = keys.clone();
                        k.remove(i);
                        set_keys(&mut state.draft, id, k);
                    }
                    if state.capturing == Some(id) {
                        ui.label(
                            RichText::new(no_lone_word_in(
                                ui,
                                "Press keys… (Escape cancels)",
                                egui::TextStyle::Small,
                            ))
                            .small()
                            .italics()
                            .color(theme.accent),
                        );
                    } else {
                        let add = ui.small_button(ph::PLUS);
                        let add = add.tip("Add a key binding").described(id.label());
                        if state.reveal == Some(id) {
                            add.request_focus();
                            add.scroll_to_me(Some(egui::Align::Center));
                            if ui.is_rect_visible(add.rect) {
                                state.reveal = None;
                            }
                        }
                        if palette::answered(&add) {
                            state.capturing = Some(id);
                            state.pending_bind = None;
                        }
                    }
                    if state.draft.keymap.overrides.contains_key(&id)
                        && palette::answered(
                            &ui.small_button(ph::ARROW_COUNTER_CLOCKWISE)
                                .tip("Reset to default bindings")
                                .described(id.label()),
                        )
                    {
                        state.draft.keymap.overrides.remove(&id);
                    }
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// As they are drawn, in windows of several widths.
    #[test]
    fn no_setting_ends_with_a_single_word() {
        let ctx = egui::Context::default();
        let theme = crate::ui::theme::apply(&ctx, &Config::default(), &Default::default());
        let mut cfg = Config::default();
        let mut wraps = 0;
        for width in (300..900).step_by(60) {
            let input = egui::RawInput {
                // (high enough for all of them)
                screen_rect: Some(egui::Rect::from_min_size(
                    egui::Pos2::ZERO,
                    vec2(width as f32, 9000.),
                )),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                for setting in SETTINGS.iter() {
                    setting_row(ui, setting, &mut cfg, &theme);
                }
            });
            output.textures_delta.clear();
            let lone = crate::ui::dialogs::bad_last_lines(&output.shapes);
            assert!(lone.is_empty(), "{width}: {lone:?}");
            let texts = output.shapes.iter().filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(&text.galley),
                _ => None,
            });
            let texts: Vec<_> = texts.collect();
            for setting in SETTINGS.iter() {
                let is_it = |text: &&&std::sync::Arc<egui::Galley>| {
                    text.text().replace('\u{a0}', " ") == setting.description
                };
                let text = texts.iter().find(is_it).expect(setting.label);
                wraps += usize::from(text.rows.len() > 1);
            }
        }
        assert!(wraps > 100, "{wraps}");
    }

    #[test]
    fn list_parsing() {
        assert_eq!(
            parse_list(" .git, node_modules ,, target"),
            vec![".git", "node_modules", "target"]
        );
    }

    /// The window gets each of the keys that are held as well, and those come first.
    #[test]
    fn a_key_is_recorded_with_those_that_are_held() {
        let record = |event| {
            // (for the same one, a key that isn't let go is pressed again)
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                events: vec![event],
                ..Default::default()
            };
            let mut recorded = None;
            let mut output = ctx.run_ui(input, |ui| recorded = capture_chord(ui.ctx()));
            output.textures_delta.clear();
            recorded.map(|recorded| match recorded {
                Captured::Chord(chord) => chord,
                Captured::Cancel => "canceled".into(),
            })
        };
        let press = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let click = |modifiers| egui::Event::PointerButton {
            pos: egui::Pos2::ZERO,
            button: egui::PointerButton::Extra1,
            pressed: true,
            modifiers,
        };
        use egui::Modifiers;
        let all = Modifiers::CTRL | Modifiers::SHIFT | Modifiers::ALT;
        for key in [
            Key::ControlLeft,
            Key::ControlRight,
            Key::ShiftLeft,
            Key::ShiftRight,
            Key::AltLeft,
            Key::AltRight,
            Key::SuperLeft,
            Key::SuperRight,
        ] {
            for modifiers in [Modifiers::NONE, all] {
                assert_eq!(record(press(key, modifiers)), None, "{key:?}");
            }
        }
        for (event, want) in [
            (press(Key::Y, Modifiers::CTRL), "Ctrl+Y"),
            (press(Key::Y, all), "Ctrl+Alt+Shift+Y"),
            (press(Key::F7, Modifiers::NONE), "F7"),
            // (some keyboards need Shift for this one)
            (
                press(Key::Plus, Modifiers::CTRL | Modifiers::SHIFT),
                "Ctrl+Plus",
            ),
            (click(Modifiers::CTRL), "Ctrl+Mouse4"),
            (press(Key::Escape, Modifiers::NONE), "canceled"),
            (press(Key::Escape, Modifiers::CTRL), "Ctrl+Escape"),
        ] {
            assert_eq!(record(event).as_deref(), Some(want));
        }
    }

    #[test]
    fn bindings_roundtrip() {
        let mut c = Config::default();
        add_binding(&mut c, CommandId::NewTab, "Ctrl+Alt+Y");
        assert!(
            c.keymap
                .keys_for(CommandId::NewTab)
                .contains(&"Ctrl+Alt+Y".to_string())
        );
        // removing the extra binding returns to defaults (no override stored)
        let k: Vec<String> = c
            .keymap
            .keys_for(CommandId::NewTab)
            .into_iter()
            .filter(|k| k != "Ctrl+Alt+Y")
            .collect();
        set_keys(&mut c, CommandId::NewTab, k);
        assert!(!c.keymap.overrides.contains_key(&CommandId::NewTab));
        // Ctrl+T conflicts with New Tab
        assert_eq!(
            chord_conflicts(&c, CommandId::Quit, "Ctrl+T"),
            vec![CommandId::NewTab]
        );
        assert!(chord_conflicts(&c, CommandId::Quit, "Ctrl+Alt+F12").is_empty());
    }

    #[test]
    fn date_examples() {
        assert!(date_example("%Y-%m-%d").is_ok());
        assert!(date_example("%Q").is_err());
    }

    #[test]
    fn settings_have_text() {
        for d in SETTINGS.iter() {
            assert!(!d.label.is_empty() && !d.description.is_empty());
        }
    }
}
