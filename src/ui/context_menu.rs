//! Context menus. Item menu: Open, Open With ▸, Open in New Tab/Split/Window, Cut, Copy,
//! Paste, Copy As Path, Rename / Batch Rename, Duplicate, Create Link, Extract Here / Extract
//! To Other Panel (archives), Compress…, Move to Trash, Delete, Open Terminal Here, Bookmark,
//! Properties. Background menu: New Folder,
//! New Document ▸ (from ~/Templates, Nautilus-style: subfolders as submenus, "Empty File",
//! and "Open Templates Folder" when empty), Paste, Select All, View ▸, Sort ▸, Group ▸,
//! Refresh, Open Terminal Here, Properties. Tab menu: close/other/left/right, duplicate,
//! lock, open in split/window.

use crate::commands::{Action, CommandId};
use crate::fs::archive::{self, ArchiveFormat};
use crate::fs::launch::{self, DesktopApp};
use crate::fs::templates::TemplateNode;
use crate::model::{GroupBy, SortKey, ViewMode};
use crate::ui::{
    Shared, icons,
    menu::{self, Row},
};
use crate::workspace::{Destination, PanelId, Tab};
use egui::{Id, RichText, Ui};
use egui_phosphor::regular as ph;
use std::path::{Path, PathBuf};
use std::sync::Arc;

/// Number of applications listed directly in "Open With ▸".
const OPEN_WITH_TOP: usize = 6;

/// A menu entry with icon, label and the command's shortcut right-aligned.
fn entry(
    ui: &mut Ui,
    sh: &Shared,
    glyph: &str,
    label: &str,
    id: Option<CommandId>,
    enabled: bool,
) -> bool {
    let shortcut = id.map(|c| sh.shortcut(c)).unwrap_or_default();
    let b = Row::new(glyph, label).trailing(shortcut);
    ui.add_enabled(enabled, b).clicked()
}

/// Entry that runs a command and closes the menu.
fn cmd(ui: &mut Ui, sh: &mut Shared, glyph: &str, id: CommandId) {
    cmd_label(ui, sh, glyph, id.label(), id, true);
}

fn cmd_label(ui: &mut Ui, sh: &mut Shared, glyph: &str, label: &str, id: CommandId, enabled: bool) {
    if entry(ui, sh, glyph, label, Some(id), enabled) {
        sh.run(id);
        ui.close();
    }
}

/// Checkable entry (radio-like) that runs a command.
fn check_cmd(ui: &mut Ui, sh: &mut Shared, checked: bool, label: &str, id: CommandId) {
    menu::command(ui, sh, Some(checked), label, id);
}

/// The applications for "Open With" in the menu that was opened in this frame, once they are known.
type Found = (u64, Option<Arc<Vec<DesktopApp>>>);

/// Cached MIME type per path (mime_of may read the file head).
fn mime_for(ctx: &egui::Context, path: &Path) -> String {
    let id = Id::new("filespace_ctx_mime").with(path);
    if let Some(m) = ctx.data(|d| d.get_temp::<String>(id)) {
        return m;
    }
    // Extension-based only: the menu must never touch the disk (slow/hung mounts). The
    // "Other Application…" dialog sniffs contents in the background for extensionless files.
    let m = mime_guess::from_path(path)
        .first_raw()
        .unwrap_or("application/octet-stream")
        .to_string();
    ctx.data_mut(|d| d.insert_temp(id, m.clone()));
    m
}

pub fn item_menu(ui: &mut egui::Ui, sh: &mut Shared, tab: &Tab) {
    let targets = tab.targets();
    // Commands act on the targets at click time. If they change while the menu is open (a
    // finished paste selects the pasted items), close it rather than act on other files.
    let mut sorted = targets.clone();
    sorted.sort();
    let opened_for = (sorted, tab.cursor.clone());
    let id = ui.id().with("item_menu_targets");
    let frame = ui.ctx().cumulative_frame_nr();
    let prev = ui
        .ctx()
        .data(|d| d.get_temp::<(u64, (Vec<PathBuf>, Option<PathBuf>))>(id));
    let just_opened = match prev {
        // shown last frame too: still the same menu
        Some((f, was)) if f + 1 >= frame => {
            if was != opened_for {
                ui.close();
                return;
            }
            ui.ctx().data_mut(|d| d.insert_temp(id, (frame, was)));
            false
        }
        _ => {
            ui.ctx()
                .data_mut(|d| d.insert_temp(id, (frame, opened_for)));
            true
        }
    };
    let n = targets.len();
    let cursor = tab
        .cursor_entry()
        .cloned()
        .or_else(|| targets.first().and_then(|p| tab.entry(p).cloned()));
    let single_dir = n <= 1 && cursor.as_ref().is_some_and(|e| e.is_dir());
    let files: Vec<PathBuf> = targets
        .iter()
        .filter(|p| !tab.entry(p).map_or_else(|| p.is_dir(), |e| e.is_dir()))
        .cloned()
        .collect();
    let all_files = !files.is_empty() && files.len() == n;
    let searching = tab.query.flatten || cursor.as_ref().is_some_and(|e| e.rel_parent.is_some());

    if crate::fs::trash::is_trash_dir(&tab.location) && n > 0 {
        cmd(
            ui,
            sh,
            ph::ARROW_COUNTER_CLOCKWISE,
            CommandId::RestoreFromTrash,
        );
        menu::separator(ui);
    }
    if single_dir {
        cmd_label(ui, sh, ph::FOLDER_OPEN, "Open", CommandId::OpenItem, true);
    } else {
        cmd_label(
            ui,
            sh,
            ph::ARROW_SQUARE_OUT,
            if n > 1 { "Open All" } else { "Open" },
            CommandId::OpenItem,
            true,
        );
    }

    if all_files {
        let found = Id::new("filespace_ctx_open_with");
        if just_opened {
            // (other programs are asked, but it is mostly done when the pointer gets there)
            let ctx = ui.ctx().clone();
            let mime = mime_for(&ctx, &files[0]);
            ctx.data_mut(|d| d.insert_temp::<Found>(found, (frame, None)));
            std::thread::spawn(move || {
                launch::refresh_apps();
                let apps = Arc::new(launch::apps_for_mime(&mime));
                ctx.data_mut(|d| {
                    let now = d.get_temp_mut_or_default::<Found>(found);
                    // (another menu can be open by now, whose list was there first)
                    if now.0 == frame {
                        now.1 = Some(apps);
                    }
                });
                ctx.request_repaint();
            });
        }
        Row::new(ph::APP_WINDOW, "Open With").submenu(ui, |ui| {
            let Some(apps) = ui.data(|d| d.get_temp::<Found>(found)).and_then(|f| f.1) else {
                // (alone, so that nothing moves away from the pointer when the list comes. And with
                // room for most names, as the menu stays as wide as it is.)
                ui.set_min_width(300.0);
                let text = RichText::new("Looking for applications…").italics();
                ui.add_enabled(false, Row::new("", text));
                return;
            };
            for a in apps.iter().take(OPEN_WITH_TOP) {
                let label = if a.is_default {
                    format!("{} (default)", a.name)
                } else {
                    a.name.clone()
                };
                let glyph = if a.terminal {
                    ph::TERMINAL_WINDOW
                } else {
                    ph::APP_WINDOW
                };
                if ui.add(Row::new(glyph, label)).clicked() {
                    sh.act(Action::OpenWithApp {
                        paths: files.clone(),
                        desktop_id: a.id.clone(),
                    });
                    ui.close();
                }
            }
            if apps.is_empty() {
                ui.add_enabled(
                    false,
                    Row::new("", RichText::new("No registered applications").italics()),
                );
            }
            menu::separator(ui);
            cmd_label(
                ui,
                sh,
                ph::DOTS_THREE,
                "Other Application…",
                CommandId::OpenWith,
                true,
            );
        });
    }

    if single_dir {
        cmd(ui, sh, ph::BROWSERS, CommandId::OpenInNewTab);
        cmd(
            ui,
            sh,
            ph::SQUARE_SPLIT_HORIZONTAL,
            CommandId::OpenInSplitRight,
        );
        cmd(
            ui,
            sh,
            ph::SQUARE_SPLIT_VERTICAL,
            CommandId::OpenInSplitBottom,
        );
        cmd(
            ui,
            sh,
            ph::ARROW_SQUARE_UP_RIGHT,
            CommandId::OpenInNewWindow,
        );
    }
    if searching {
        cmd(ui, sh, ph::FOLDER_OPEN, CommandId::OpenContainingFolder);
    }
    menu::separator(ui);
    cmd(ui, sh, ph::SCISSORS, CommandId::Cut);
    cmd(ui, sh, ph::COPY, CommandId::Copy);
    if single_dir {
        // pasting while a folder is targeted pastes into the current folder (the command's contract)
        cmd(ui, sh, ph::CLIPBOARD, CommandId::Paste);
    }
    Row::new(ph::COPY_SIMPLE, "Copy Path").submenu(ui, |ui| {
        cmd(ui, sh, ph::PATH, CommandId::CopyPath);
        cmd(ui, sh, ph::PATH, CommandId::CopyPathQuoted);
        cmd(ui, sh, ph::TEXT_T, CommandId::CopyName);
    });
    menu::separator(ui);
    if n > 1 {
        cmd_label(
            ui,
            sh,
            ph::PENCIL_SIMPLE,
            &format!("Rename {n} Items…"),
            CommandId::BatchRename,
            true,
        );
    } else {
        cmd(ui, sh, ph::PENCIL_SIMPLE, CommandId::Rename);
    }
    cmd(ui, sh, ph::FILES, CommandId::Duplicate);
    cmd(ui, sh, ph::LINK, CommandId::CreateSymlink);
    menu::separator(ui);
    if super::convert::eligible(tab, &targets) {
        let missing = crate::fs::media_edit::tools_missing();
        let mut button = Row::new(ph::FILM_STRIP, CommandId::ConvertMedia.label())
            .trailing(sh.shortcut(CommandId::ConvertMedia));
        if let Some(name) = missing {
            button = button.tip(format!("Install {name} to convert media"));
        }
        if ui.add_enabled(missing.is_none(), button).clicked() {
            sh.run(CommandId::ConvertMedia);
            ui.close();
        }
    }
    // archives: name-based checks only (no disk access); tools are detected once per process
    let tools = archive::available_tools();
    if files
        .iter()
        .any(|p| archive::is_archive(p) && tools.can_extract(p))
    {
        cmd(ui, sh, ph::ARCHIVE, CommandId::ExtractHere);
        cmd(
            ui,
            sh,
            ph::ARROW_SQUARE_RIGHT,
            CommandId::ExtractToOtherPanel,
        );
    }
    if n > 0 {
        let can = ArchiveFormat::ALL
            .into_iter()
            .any(|f| tools.can_compress(f));
        let mut b = Row::new(ph::FILE_ZIP, CommandId::Compress.label())
            .trailing(sh.shortcut(CommandId::Compress));
        if !can {
            b = b.tip("No archive program found (install zip, tar or 7-Zip)");
        }
        if ui.add_enabled(can, b).clicked() {
            sh.run(CommandId::Compress);
            ui.close();
        }
        menu::separator(ui);
    }
    cmd(ui, sh, ph::TRASH, CommandId::Trash);
    {
        let b = Row::new(ph::X_CIRCLE, "Delete Permanently")
            .destructive()
            .trailing(sh.shortcut(CommandId::DeletePermanently));
        if ui.add(b).clicked() {
            sh.run(CommandId::DeletePermanently);
            ui.close();
        }
    }
    menu::separator(ui);
    if single_dir {
        let bookmarked = cursor
            .as_ref()
            .is_some_and(|e| sh.user.is_bookmarked(&e.path));
        if let Some(e) = &cursor {
            let (glyph, label) = if bookmarked {
                (ph::BOOKMARK_SIMPLE, "Remove From Quick Access")
            } else {
                (ph::BOOKMARK_SIMPLE, "Add To Quick Access")
            };
            if entry(ui, sh, glyph, label, Some(CommandId::AddBookmark), true) {
                sh.act(if bookmarked {
                    Action::RemoveBookmark(e.path.clone())
                } else {
                    Action::AddBookmark(e.path.clone())
                });
                ui.close();
            }
        }
    }
    let paths = tab.targets();
    let all_starred = !paths.is_empty() && paths.iter().all(|p| sh.user.starred.contains(p));
    if entry(
        ui,
        sh,
        ph::STAR,
        if all_starred {
            "Remove from Starred"
        } else {
            "Add to Starred"
        },
        Some(CommandId::ToggleStar),
        !paths.is_empty(),
    ) {
        sh.act(Action::SetStarred {
            paths,
            starred: !all_starred,
        });
        ui.close();
    }
    cmd(ui, sh, ph::TERMINAL_WINDOW, CommandId::OpenTerminal);
    let scripts = crate::fs::scripts::cached();
    Row::new(ph::SCROLL, "Scripts").submenu(ui, |ui| {
        scripts_menu(ui, sh, &scripts);
        if !scripts.is_empty() {
            menu::separator(ui);
        } else {
            ui.add_enabled(
                false,
                Row::new("", RichText::new("No scripts yet").italics()),
            );
        }
        cmd(ui, sh, ph::FOLDER_OPEN, CommandId::OpenScriptsFolder);
    });
    cmd(ui, sh, ph::INFO, CommandId::Properties);
}

/// Nautilus-compatible scripts: folders become submenus, clicking runs the script with
/// the current targets.
fn scripts_menu(ui: &mut Ui, sh: &mut Shared, nodes: &[crate::fs::scripts::ScriptNode]) {
    for n in nodes {
        if n.is_dir {
            Row::new(ph::FOLDER, &n.label).submenu(ui, |ui| scripts_menu(ui, sh, &n.children));
        } else if ui.add(Row::new(ph::SCROLL, &n.label)).clicked() {
            sh.act(Action::RunScript(n.path.clone()));
            ui.close();
        }
    }
}

pub fn background_menu(ui: &mut egui::Ui, sh: &mut Shared, tab: &Tab) {
    let dir = tab.location.clone();
    if crate::fs::trash::is_trash_dir(&dir) {
        let b = Row::new(ph::TRASH, "Empty Trash").destructive();
        if ui.add(b).clicked() {
            sh.run(CommandId::EmptyTrash);
            ui.close();
        }
        menu::separator(ui);
    }
    cmd(ui, sh, ph::FOLDER_PLUS, CommandId::NewFolder);
    Row::new(ph::FILE_PLUS, "New Document").submenu(ui, |ui| templates_menu(ui, sh, &dir));
    cmd(ui, sh, ph::CLIPBOARD, CommandId::Paste);
    cmd(ui, sh, ph::SELECTION_ALL, CommandId::SelectAll);
    menu::separator(ui);
    let p = &tab.prefs;
    Row::new(ph::SQUARES_FOUR, "View").submenu(ui, |ui| {
        check_cmd(
            ui,
            sh,
            p.mode == ViewMode::Details,
            "Details",
            CommandId::ViewDetails,
        );
        check_cmd(
            ui,
            sh,
            p.mode == ViewMode::List,
            "List",
            CommandId::ViewList,
        );
        check_cmd(
            ui,
            sh,
            p.mode == ViewMode::Grid,
            "Icons",
            CommandId::ViewGrid,
        );
        check_cmd(
            ui,
            sh,
            p.mode == ViewMode::Tree,
            "Tree",
            CommandId::ViewTree,
        );
        check_cmd(
            ui,
            sh,
            p.mode == ViewMode::Columns,
            "Columns",
            CommandId::ViewColumns,
        );
        menu::separator(ui);
        cmd(ui, sh, ph::PLUS, CommandId::ZoomIn);
        cmd(ui, sh, ph::X, CommandId::ZoomOut);
        cmd(ui, sh, ph::ARROW_COUNTER_CLOCKWISE, CommandId::ZoomReset);
        menu::separator(ui);
        check_cmd(
            ui,
            sh,
            sh.cfg.show_hidden,
            "Hidden Files",
            CommandId::ToggleHidden,
        );
        check_cmd(
            ui,
            sh,
            sh.cfg.show_extensions,
            "File Extensions",
            CommandId::ToggleExtensions,
        );
        check_cmd(
            ui,
            sh,
            sh.cfg.show_inspector,
            "Inspector",
            CommandId::ToggleInspector,
        );
        check_cmd(
            ui,
            sh,
            sh.cfg.show_sidebar,
            "Quick Access",
            CommandId::ToggleSidebar,
        );
        menu::separator(ui);
        cmd(ui, sh, ph::FLOW_ARROW, CommandId::SaveFolderView);
        cmd(ui, sh, ph::TREE_STRUCTURE, CommandId::SaveFolderViewTree);
        cmd(ui, sh, ph::ERASER, CommandId::ResetFolderView);
    });
    Row::new(ph::SORT_ASCENDING, "Sort By").submenu(ui, |ui| {
        for (key, label, id) in [
            (SortKey::Name, "Name", CommandId::SortByName),
            (SortKey::Size, "Size", CommandId::SortBySize),
            (
                SortKey::Modified,
                "Date Modified",
                CommandId::SortByModified,
            ),
            (SortKey::Type, "Type", CommandId::SortByType),
            (SortKey::Manual, "Manual", CommandId::SortManual),
        ] {
            let (on, text) = sort_row(tab, key, label);
            if key == SortKey::Manual
                && let Some(reason) = crate::fs::arrangements::unavailable(tab)
            {
                ui.add_enabled(false, Row::choice(on, label).tip(reason));
                continue;
            }
            check_cmd(ui, sh, on, &text, id);
        }
    });
    Row::new(ph::STACK, "Group By").submenu(ui, |ui| {
        check_cmd(
            ui,
            sh,
            p.group == GroupBy::None,
            "None",
            CommandId::GroupNone,
        );
        check_cmd(
            ui,
            sh,
            p.group == GroupBy::Type,
            "Type",
            CommandId::GroupByType,
        );
        check_cmd(
            ui,
            sh,
            p.group == GroupBy::Modified,
            "Date Modified",
            CommandId::GroupByDate,
        );
        check_cmd(
            ui,
            sh,
            p.group == GroupBy::Size,
            "Size",
            CommandId::GroupBySize,
        );
    });
    menu::separator(ui);
    cmd(ui, sh, ph::ARROWS_CLOCKWISE, CommandId::Refresh);
    cmd(ui, sh, ph::TERMINAL_WINDOW, CommandId::OpenTerminal);
    let bookmarked = sh.user.is_bookmarked(&dir);
    let label = if bookmarked {
        "Remove From Quick Access"
    } else {
        "Add To Quick Access"
    };
    if entry(
        ui,
        sh,
        ph::BOOKMARK_SIMPLE,
        label,
        Some(CommandId::AddBookmark),
        true,
    ) {
        sh.act(if bookmarked {
            Action::RemoveBookmark(dir.clone())
        } else {
            Action::AddBookmark(dir.clone())
        });
        ui.close();
    }
    cmd(ui, sh, ph::FOLDER_OPEN, CommandId::OpenInSystemFileManager);
    if entry(
        ui,
        sh,
        ph::INFO,
        "Properties",
        Some(CommandId::Properties),
        true,
    ) {
        *sh.open_popup = Some(crate::ui::Popup::Dialog(
            crate::ui::dialogs::Dialog::Properties {
                paths: vec![dir.clone()],
            },
        ));
        ui.close();
    }
}

/// "New Document" submenu contents (also used by the palette's New Document command popup).
pub fn templates_menu(ui: &mut egui::Ui, sh: &mut Shared, dir: &std::path::Path) {
    let templates: Vec<TemplateNode> = sh.templates.to_vec();
    if templates.is_empty() {
        ui.add_enabled(
            false,
            Row::new("", RichText::new("No templates in ~/Templates").italics()),
        );
    } else {
        template_nodes(ui, sh, &templates, dir);
    }
    menu::separator(ui);
    cmd_label(
        ui,
        sh,
        ph::FILE_DASHED,
        "Empty File",
        CommandId::NewFile,
        true,
    );
    menu::separator(ui);
    cmd(ui, sh, ph::FOLDER_OPEN, CommandId::OpenTemplatesFolder);
}

fn template_nodes(ui: &mut Ui, sh: &mut Shared, nodes: &[TemplateNode], dir: &Path) {
    for n in nodes {
        if n.is_dir {
            Row::new(ph::FOLDER, &n.label)
                .submenu(ui, |ui| template_nodes(ui, sh, &n.children, dir));
        } else {
            let (glyph, color) =
                icons::icon_for(&crate::ui::goto::fake_entry(&n.path, false), sh.theme);
            if ui
                .add(Row::new(glyph, &n.label).icon_color(color))
                .clicked()
            {
                sh.act(Action::CreateFromTemplate {
                    template: n.path.clone(),
                    dir: dir.to_path_buf(),
                });
                ui.close();
            }
        }
    }
}

/// Tab menu with access to the clicked tab (lock state, location for Copy Path / New Window).
/// Every entry first activates the clicked tab, then runs its command.
pub fn tab_menu_for(
    ui: &mut egui::Ui,
    sh: &mut Shared,
    panel: PanelId,
    index: usize,
    tab_count: usize,
    tab: Option<&Tab>,
) {
    let run =
        |ui: &mut Ui, sh: &mut Shared, glyph: &str, label: &str, id: CommandId, enabled: bool| {
            if entry(ui, sh, glyph, label, Some(id), enabled) {
                sh.act(Action::ActivateTab { panel, index });
                sh.run(id);
                ui.close();
            }
        };
    run(ui, sh, ph::X, "Close Tab", CommandId::CloseTab, true);
    run(
        ui,
        sh,
        ph::X_CIRCLE,
        "Close Other Tabs",
        CommandId::CloseOtherTabs,
        tab_count > 1,
    );
    run(
        ui,
        sh,
        ph::ARROW_LINE_LEFT,
        "Close Tabs To The Left",
        CommandId::CloseTabsLeft,
        index > 0,
    );
    run(
        ui,
        sh,
        ph::ARROW_LINE_RIGHT,
        "Close Tabs To The Right",
        CommandId::CloseTabsRight,
        index + 1 < tab_count,
    );
    menu::separator(ui);
    run(
        ui,
        sh,
        ph::COPY,
        "Duplicate Tab",
        CommandId::DuplicateTab,
        true,
    );
    let lock_label = match tab {
        Some(t) if t.locked => "Unlock Tab",
        Some(_) => "Lock Tab",
        None => "Lock / Unlock Tab",
    };
    let lock_glyph = if tab.is_some_and(|t| t.locked) {
        ph::LOCK_OPEN
    } else {
        ph::LOCK
    };
    run(
        ui,
        sh,
        lock_glyph,
        lock_label,
        CommandId::ToggleTabLock,
        true,
    );
    menu::separator(ui);
    run(
        ui,
        sh,
        ph::SQUARE_SPLIT_HORIZONTAL,
        "Open In Right Split",
        CommandId::SplitRight,
        true,
    );
    run(
        ui,
        sh,
        ph::SQUARE_SPLIT_VERTICAL,
        "Open In Bottom Split",
        CommandId::SplitBottom,
        true,
    );
    match tab {
        Some(t) => {
            if entry(
                ui,
                sh,
                ph::ARROW_SQUARE_UP_RIGHT,
                "Open In New Window",
                Some(CommandId::OpenInNewWindow),
                true,
            ) {
                sh.act(Action::Navigate {
                    tab: Some(t.id),
                    path: t.location.clone(),
                    dest: Destination::NewWindow,
                });
                ui.close();
            }
            menu::separator(ui);
            if entry(
                ui,
                sh,
                ph::PATH,
                "Copy Path",
                Some(CommandId::CopyPath),
                true,
            ) {
                ui.ctx().copy_text(t.location.display().to_string());
                ui.close();
            }
        }
        None => {
            run(
                ui,
                sh,
                ph::ARROW_SQUARE_UP_RIGHT,
                "Open In New Window",
                CommandId::OpenInNewWindow,
                true,
            );
            menu::separator(ui);
            run(ui, sh, ph::PATH, "Copy Path", CommandId::CopyPath, true);
        }
    }
}

/// Whether the files are sorted by `key`, and its row in "Sort By", with an arrow if the direction counts.
fn sort_row(tab: &Tab, key: SortKey, label: &str) -> (bool, String) {
    let on = tab.prefs.sort.key == key && !tab.free_active();
    if !on || key == SortKey::Manual || crate::query::best_match_first(tab) {
        return (on, label.to_owned());
    }
    let arrow = if tab.prefs.sort.ascending {
        "↑"
    } else {
        "↓"
    };
    (on, format!("{label}  {arrow}"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_menu_shows_the_order() {
        let mut tab = Tab::new("/r".into(), Default::default());
        tab.listing.state = crate::model::ScanState::Done;
        let row = |tab: &Tab| sort_row(tab, SortKey::Name, "Name");
        assert_eq!(row(&tab), (true, "Name  ↑".into()));
        tab.prefs.sort.ascending = false;
        assert_eq!(row(&tab), (true, "Name  ↓".into()));
        tab.query.text = "a".into();
        assert_eq!(row(&tab), (true, "Name".into()));
        tab.query.text.clear();
        tab.prefs.mode = crate::model::ViewMode::Grid;
        tab.prefs.free_placement = true;
        assert_eq!(row(&tab), (false, "Name".into()));
        tab.prefs.free_placement = false;
        tab.prefs.sort.key = SortKey::Size;
        assert_eq!(row(&tab), (false, "Name".into()));
    }
}
