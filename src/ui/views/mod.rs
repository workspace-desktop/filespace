//! Item representations over the same tab state (design doc 6.3). All views share selection
//! and cursor semantics implemented in this module (click modes, Ctrl/Shift, rubber band,
//! keyboard movement, drag source/drop targets, inline rename).
//!
//! Conventions used by every view:
//! - `items` is the list of entries in *display order* (what Shift-ranges and arrow keys walk).
//! - Geometry is computed in *content space* (origin = top-left of the scrolled content); the
//!   `origin` passed around converts content space to screen space.
//! - The background is interacted first (lowest), rows after it, editors last (topmost).

pub mod columns;
pub mod details;
pub mod grid;
pub mod list;
pub mod tree;

use crate::commands::{Action, CommandId};
use crate::config::{ClickMode, DropChoice};
use crate::fs::search::Fuzzy;
use crate::model::{Entry, ScanState, ViewMode};
use crate::ui::file_labels::{self, Groups, Label, ListingCache, Space};
use crate::ui::icons::{self, StarShape};
use crate::ui::{FileDrag, Shared, Theme, tips::Tip};
use crate::workspace::{Destination, Edge, LastClick, PanelId, Scrolled, Tab};
use egui::accesskit::{Node, Role};
use egui::text::{CCursor, CCursorRange, LayoutJob, TextFormat, TextWrapping};
use egui::text_selection::LabelSelectionState;
use egui::{
    Align, Color32, FocusDirection, FontId, Id, Key, Modifiers, Pos2, Rect, Response, Sense,
    Stroke, StrokeKind, Ui, Vec2, vec2,
};
use std::cell::RefCell;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

// ============================================================================ pure selection logic

/// How a click modifies the selection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ClickKind {
    /// Plain click: selection becomes {item}, anchor moves.
    Replace,
    /// Ctrl-click: toggle membership, anchor moves.
    Toggle,
    /// Shift-click: selection becomes the range anchor..=item.
    Range,
    /// Ctrl+Shift-click: add the range anchor..=item to the selection.
    RangeAdd,
}

impl ClickKind {
    pub fn from_modifiers(m: &Modifiers) -> ClickKind {
        match (m.ctrl || m.command, m.shift) {
            (false, false) => ClickKind::Replace,
            (true, false) => ClickKind::Toggle,
            (false, true) => ClickKind::Range,
            (true, true) => ClickKind::RangeAdd,
        }
    }
}

pub fn position_of(paths: &[&Path], p: &Path) -> Option<usize> {
    paths.iter().position(|q| *q == p)
}

/// Inclusive index span between two positions, in either order.
pub fn span(a: usize, b: usize) -> std::ops::RangeInclusive<usize> {
    a.min(b)..=a.max(b)
}

/// Apply a click on `paths[target]` (display order) to `sel`/`anchor`.
pub fn click_select(
    sel: &mut HashSet<PathBuf>,
    anchor: &mut Option<PathBuf>,
    paths: &[&Path],
    target: usize,
    kind: ClickKind,
) {
    let Some(&t) = paths.get(target) else { return };
    match kind {
        ClickKind::Replace => {
            sel.clear();
            sel.insert(t.to_path_buf());
            *anchor = Some(t.to_path_buf());
        }
        ClickKind::Toggle => {
            if !sel.remove(t) {
                sel.insert(t.to_path_buf());
            }
            *anchor = Some(t.to_path_buf());
        }
        ClickKind::Range | ClickKind::RangeAdd => {
            let a = anchor.as_deref().and_then(|a| position_of(paths, a));
            if kind == ClickKind::Range {
                sel.clear();
            }
            let a = a.unwrap_or_else(|| {
                *anchor = Some(t.to_path_buf());
                target
            });
            for i in span(a, target) {
                sel.insert(paths[i].to_path_buf());
            }
        }
    }
}

/// Keyboard movement of the cursor from `from` to `target`: Shift extends from the anchor,
/// Ctrl moves the cursor only, plain movement selects the target.
pub fn move_select(
    sel: &mut HashSet<PathBuf>,
    anchor: &mut Option<PathBuf>,
    paths: &[&Path],
    from: Option<usize>,
    target: usize,
    shift: bool,
    ctrl: bool,
) {
    let Some(&t) = paths.get(target) else { return };
    if shift {
        let a = anchor
            .as_deref()
            .and_then(|a| position_of(paths, a))
            .or(from)
            .unwrap_or(target);
        if anchor
            .as_deref()
            .and_then(|a| position_of(paths, a))
            .is_none()
        {
            *anchor = Some(paths[a].to_path_buf());
        }
        if !ctrl {
            sel.clear();
        }
        for i in span(a, target) {
            sel.insert(paths[i].to_path_buf());
        }
    } else if !ctrl {
        sel.clear();
        sel.insert(t.to_path_buf());
        *anchor = Some(t.to_path_buf());
    }
}

/// Rubber-band selection: `base` (kept when additive, else empty) plus every hit position.
pub fn band_select(
    sel: &mut HashSet<PathBuf>,
    base: &HashSet<PathBuf>,
    paths: &[&Path],
    hits: &[usize],
) {
    sel.clone_from(base);
    for &i in hits {
        if let Some(p) = paths.get(i) {
            sel.insert(p.to_path_buf());
        }
    }
}

/// Whether `sources` may be dropped into folder `dest` (not onto itself, not into its own
/// descendant, and not into the folder that already contains all of them).
pub fn can_drop(sources: &[PathBuf], dest: &Path) -> bool {
    !crate::fs::starred::is_virtual(dest)
        && !sources.is_empty()
        && !sources.iter().any(|s| dest.starts_with(s))
        && !sources.iter().all(|s| s.parent() == Some(dest))
}

/// Resolve an internal drop consistently across tabs, views, breadcrumbs and the sidebar.
pub(crate) fn internal_drop_action(
    mut sources: Vec<PathBuf>,
    dest_dir: PathBuf,
    mods: &Modifiers,
    cfg: &crate::config::Config,
) -> Option<Action> {
    if !can_drop(&sources, &dest_dir) {
        return None;
    }
    if crate::fs::trash::is_trash_dir(&dest_dir) {
        sources.retain(|p| !p.starts_with(&dest_dir));
        let n = sources.len();
        if n == 0 {
            return None;
        }
        let trash = Action::TrashPaths(crate::fs::ops::SelectedSources::capture(sources));
        return Some(if cfg.confirm_trash {
            Action::Confirm {
                title: "Move to Trash".into(),
                message: format!(
                    "Move {n} item{} to the trash?",
                    if n == 1 { "" } else { "s" }
                ),
                then: Box::new(trash),
            }
        } else {
            trash
        });
    }
    sources.retain(|p| p.parent() != Some(&dest_dir));
    Some(match DropOp::chosen(mods, cfg.drop_action) {
        Some(op) => op.action(sources, dest_dir),
        None => Action::AskDrop {
            placement: None,
            pos: None,
            sources,
            dest_dir,
            offer: None,
        },
    })
}

/// Drop operation: Ctrl → copy, Ctrl+Shift or Alt → link, Shift → move, otherwise the
/// "When dropping files" option (`None` = ask with a menu at the pointer).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropOp {
    Move,
    Copy,
    Link,
}

impl DropOp {
    pub fn chosen(m: &Modifiers, default: DropChoice) -> Option<DropOp> {
        let ctrl = m.ctrl || m.command;
        if m.alt || (ctrl && m.shift) {
            Some(DropOp::Link)
        } else if ctrl {
            Some(DropOp::Copy)
        } else if m.shift {
            Some(DropOp::Move)
        } else {
            match default {
                DropChoice::Ask => None,
                DropChoice::Move => Some(DropOp::Move),
                DropChoice::Copy => Some(DropOp::Copy),
            }
        }
    }
    pub fn label(self) -> &'static str {
        match self {
            DropOp::Move => "Move",
            DropOp::Copy => "Copy",
            DropOp::Link => "Link",
        }
    }
    pub fn action(self, sources: Vec<PathBuf>, dest_dir: PathBuf) -> Action {
        match self {
            DropOp::Move => Action::Move { sources, dest_dir },
            DropOp::Copy => Action::Copy { sources, dest_dir },
            DropOp::Link => Action::Link { sources, dest_dir },
        }
    }
}

// ============================================================================ navigation

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Nav {
    Up,
    Down,
    Left,
    Right,
    PageUp,
    PageDown,
    Home,
    End,
}

/// Vertical list (Details/Tree): Up/Down ±1, Page ±page, Home/End. Left/Right are not handled.
pub fn step_linear(pos: usize, n: usize, nav: Nav, page: usize) -> Option<usize> {
    if n == 0 {
        return None;
    }
    let page = page.max(1);
    Some(match nav {
        Nav::Up => pos.saturating_sub(1),
        Nav::Down => (pos + 1).min(n - 1),
        Nav::PageUp => pos.saturating_sub(page),
        Nav::PageDown => (pos + page).min(n - 1),
        Nav::Home => 0,
        Nav::End => n - 1,
        Nav::Left | Nav::Right => return None,
    })
}

/// Row-major grid with `cols` columns: Left/Right ±1, Up/Down ±cols, Page ±cols*page_rows.
pub fn step_grid(pos: usize, n: usize, cols: usize, page_rows: usize, nav: Nav) -> Option<usize> {
    if n == 0 {
        return None;
    }
    let cols = cols.max(1);
    let page = cols * page_rows.max(1);
    Some(match nav {
        Nav::Left => pos.saturating_sub(1),
        Nav::Right => (pos + 1).min(n - 1),
        Nav::Up => {
            if pos >= cols {
                pos - cols
            } else {
                pos
            }
        }
        Nav::Down => {
            if pos + cols < n {
                pos + cols
            } else if pos / cols < (n - 1) / cols {
                // partial last row: go to the last item
                n - 1
            } else {
                pos
            }
        }
        Nav::PageUp => pos.saturating_sub(page),
        Nav::PageDown => (pos + page).min(n - 1),
        Nav::Home => 0,
        Nav::End => n - 1,
    })
}

/// Column-major layout (List view) with `rows` items per column.
pub fn step_columns(pos: usize, n: usize, rows: usize, nav: Nav) -> Option<usize> {
    if n == 0 {
        return None;
    }
    let rows = rows.max(1);
    Some(match nav {
        Nav::Up => pos.saturating_sub(1),
        Nav::Down => (pos + 1).min(n - 1),
        Nav::Left => pos.saturating_sub(rows),
        Nav::Right => (pos + rows).min(n - 1),
        Nav::PageUp => pos - pos % rows,
        Nav::PageDown => (pos - pos % rows + rows - 1).min(n - 1),
        Nav::Home => 0,
        Nav::End => n - 1,
    })
}

// ============================================================================ per-frame environment

/// Per-frame data shared by the drawing code of a view.
pub struct ViewEnv {
    pub panel: PanelId,
    pub focused: bool,
    pub cut: HashSet<PathBuf>,
    pub pattern: String,
    fuzzy: RefCell<Option<Fuzzy>>,
    pub font: FontId,
    pub small: FontId,
    pub row_h: f32,
    show_ext: bool,
    tooltips: bool,
    long_names: crate::config::LongNames,
    groups: Arc<Groups>,
    pub drag: Option<Arc<FileDrag>>,
    pub modifiers: Modifiers,
    pub manual_drag: bool,
}

impl ViewEnv {
    pub fn new(ui: &Ui, sh: &Shared, tab: &mut Tab, focused: bool, panel: PanelId) -> ViewEnv {
        let cut = match sh.clipboard.peek() {
            Some(c) if c.cut => c.paths.iter().cloned().collect(),
            _ => HashSet::new(),
        };
        let font = egui::TextStyle::Body.resolve(ui.style());
        let small = FontId::proportional((font.size * 0.9).round());
        let pattern = tab.query.text.trim().to_string();
        let drag = egui::DragAndDrop::payload::<FileDrag>(ui.ctx());
        let manual_drag = !tab.free_requested()
            && tab.prefs.sort.key == crate::model::SortKey::Manual
            && matches!(
                tab.prefs.mode,
                crate::model::ViewMode::Details
                    | crate::model::ViewMode::List
                    | crate::model::ViewMode::Grid
            )
            && drag.as_ref().is_some_and(|d| {
                d.from_tab == tab.id
                    && d.from_panel == panel
                    && d.paths.first().and_then(|p| p.parent()) == Some(&tab.location)
            })
            && crate::fs::arrangements::unavailable(tab).is_none();
        ViewEnv {
            manual_drag,
            panel,
            focused,
            cut,
            fuzzy: RefCell::new(if pattern.is_empty() {
                None
            } else {
                Some(Fuzzy::default())
            }),
            pattern,
            font,
            small,
            row_h: row_height(sh),
            show_ext: sh.cfg.show_extensions,
            tooltips: sh.cfg.show_tooltips,
            long_names: sh.cfg.long_names,
            groups: ListingCache::for_tab(ui.ctx(), tab, sh.cfg),
            drag,
            modifiers: ui.input(|i| i.modifiers),
        }
    }

    pub fn is_cut(&self, p: &Path) -> bool {
        !self.cut.is_empty() && self.cut.contains(p)
    }

    /// The name of `e` for the part `at` of its item `resp`.
    pub fn label<'a>(
        &self,
        e: &'a Entry,
        resp: &Response,
        at: Rect,
        space: Space,
        column: Option<&Path>,
    ) -> Label<'a> {
        let label = Label::new(
            &resp.ctx,
            e,
            space,
            self.groups.prefix(e, column),
            self.long_names,
            self.show_ext,
        );
        label.describe(resp, at, self.tooltips);
        label
    }

    /// Matched char indices of the filter pattern in `text` (for highlighting).
    pub fn match_indices(&self, text: &str) -> Vec<usize> {
        let mut f = self.fuzzy.borrow_mut();
        match f.as_mut() {
            Some(f) => f
                .indices(&self.pattern, text)
                .map(|(_, v)| v)
                .unwrap_or_default(),
            None => Vec::new(),
        }
    }

    /// Layout job for an item name with fuzzy-match highlighting, elided to `max_rows` lines.
    #[allow(clippy::too_many_arguments)]
    pub fn name_job(
        &self,
        name: Label<'_>,
        color: Color32,
        accent: Color32,
        font: &FontId,
        width: f32,
        max_rows: usize,
        halign: Align,
    ) -> LayoutJob {
        let idx = self.match_indices(name.full);
        let mut job = if idx.is_empty() {
            LayoutJob::simple(name.cuts.text(name.text), font.clone(), color, width)
        } else {
            let mut job = LayoutJob::default();
            let plain = TextFormat::simple(font.clone(), color);
            let hl = TextFormat {
                color: accent,
                underline: Stroke::new(1.0, accent.gamma_multiply(0.6)),
                ..plain.clone()
            };
            name.highlight(&idx, |part, matched| {
                job.append(part, 0.0, if matched { hl.clone() } else { plain.clone() })
            });
            job
        };
        job.wrap = file_labels::wrapping(width, max_rows);
        job.halign = halign;
        job
    }
}

/// Row height for Details/List/Tree (the theme already accounts for density and font size).
pub fn row_height(sh: &Shared) -> f32 {
    sh.theme.row_height.round().max(16.0)
}

/// Icon size for a list-like row of height `row_h`.
pub fn row_icon_size(row_h: f32) -> f32 {
    (row_h * 0.62).round().clamp(16.0, 28.0)
}

// ============================================================================ items / rows

/// A display row: an item (index into `items`) or a group header (index into `visible.groups`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Row {
    Item(usize),
    Group(usize),
}

/// Items in display order. With `with_groups`, also returns rows interleaving group headers
/// (items of collapsed groups omitted); otherwise `rows` is empty (row i == item i).
pub fn build_rows<'e>(
    tab: &Tab,
    entries: &'e [Entry],
    with_groups: bool,
) -> (Vec<&'e Entry>, Vec<Row>) {
    let order = &tab.visible.order;
    let valid = |i: &usize| *i < entries.len();
    if !with_groups || tab.visible.groups.is_empty() {
        return (
            order
                .iter()
                .filter(|i| valid(i))
                .map(|&i| &entries[i])
                .collect(),
            Vec::new(),
        );
    }
    let mut items = Vec::with_capacity(order.len());
    let mut rows = Vec::with_capacity(order.len() + tab.visible.groups.len());
    for (g, (label, start, count)) in tab.visible.groups.iter().enumerate() {
        rows.push(Row::Group(g));
        if tab.collapsed_groups.contains(label) {
            continue;
        }
        let end = (start + count).min(order.len());
        for &i in order[(*start).min(end)..end].iter().filter(|i| valid(i)) {
            rows.push(Row::Item(items.len()));
            items.push(&entries[i]);
        }
    }
    (items, rows)
}

pub fn paths_of<'e>(items: &[&'e Entry]) -> Vec<&'e Path> {
    items.iter().map(|e| e.path.as_path()).collect()
}

pub fn cursor_pos(tab: &Tab, items: &[&Entry]) -> Option<usize> {
    let c = tab.cursor.as_deref()?;
    items.iter().position(|e| e.path == c)
}

// ============================================================================ painting helpers

#[derive(Clone, Copy, Default)]
pub struct Look {
    pub selected: bool,
    pub cursor: bool,
    pub hovered: bool,
    pub drop: bool,
    pub alt: bool,
}

/// Paint the normal interaction layers above any arrival tint. Only the returned
/// foreground painter fades, so selection, hover, and the rename editor stay legible.
fn paint_item(
    ui: &Ui,
    tab: &Tab,
    entry: &Entry,
    shape: (Rect, f32),
    look: Look,
    focused: bool,
    theme: &Theme,
) -> egui::Painter {
    let (rect, radius) = shape;
    let mut painter = ui.painter().clone();
    if look.alt && !look.selected {
        painter.rect_filled(rect, radius, theme.alt_row);
    }
    let fill = if look.selected {
        Some(if focused {
            theme.selection
        } else {
            theme.weaker_selection()
        })
    } else {
        look.hovered.then_some(theme.hover)
    };
    let effect = ui
        .is_rect_visible(rect)
        .then(|| tab.new_files.sample(&entry.path, std::time::Instant::now()))
        .flatten();
    if let Some(effect) = &effect {
        let covered = painter.opacity() == 1.0 && fill.is_some_and(|c| c.a() == 255);
        if !covered {
            painter.rect_filled(rect, radius, theme.accent.gamma_multiply(effect.tint));
        }
        if effect.opacity < 1.0 || (!covered && theme.accent.a() > 0) {
            ui.ctx().request_repaint_after(effect.repaint_after);
        }
    }
    if let Some(fill) = fill {
        painter.rect_filled(rect, radius, fill);
    }
    if look.drop {
        painter.rect(
            rect,
            radius,
            theme.accent.gamma_multiply(0.25),
            Stroke::new(1.5, theme.accent),
            StrokeKind::Inside,
        );
    }
    if look.cursor {
        let c = if focused {
            theme.cursor
        } else {
            theme.cursor.gamma_multiply(0.3)
        };
        painter.rect_stroke(
            rect.shrink(0.5),
            radius,
            Stroke::new(1.0, c),
            StrokeKind::Inside,
        );
    }
    if let Some(effect) = effect {
        painter.multiply_opacity(effect.opacity);
    }
    painter
}

/// Tells screen readers what they can't know from the name of a file.
fn say_file(node: &mut Node, sh: &Shared, tab: &Tab, e: &Entry) {
    // (also while its name is edited, which isn't written in the row then)
    node.set_role(Role::ListItem);
    node.set_label(e.name.as_str());
    let in_tree = tab.prefs.mode == ViewMode::Tree && !tab.query.flatten;
    let kind = match (e.is_dir(), in_tree) {
        (false, _) => None,
        (true, false) => Some("Folder"),
        (true, true) if tab.tree_expanded.contains(&e.path) => Some("Folder, expanded"),
        (true, true) => Some("Folder, collapsed"),
    };
    let star = sh.star(&e.path).map(StarShape::spoken);
    let place = e.rel_parent.as_ref().filter(|place| !place.is_empty());
    let place = place.map(|place| format!("in {place}"));
    let said = [kind, star, place.as_deref()];
    let said: Vec<_> = said.into_iter().flatten().collect();
    if !said.is_empty() {
        node.set_description(said.join(", "));
    }
}

/// Where the star goes in a row with this `room` for a name and its star: the first is after the name, and the second on
/// the icon. That is for a narrow panel, where the name needs all of it.
fn place_star(
    star: Option<StarShape>,
    room: f32,
    font: &FontId,
) -> (Option<StarShape>, Option<StarShape>) {
    if room < 5.0 * font.size {
        (None, star)
    } else {
        (star, None)
    }
}

/// The room that the star takes after a name in a row.
fn star_room(star: Option<StarShape>, font: &FontId) -> f32 {
    star.map_or(0.0, |_| font.size + STAR_GAP)
}

/// Between a name in a row and its star.
const STAR_GAP: f32 = 5.0;

/// The star after a name in a row, which goes until `end`. On a selected row, the star has the
/// color of the names there.
fn paint_row_star(
    painter: &egui::Painter,
    star: Option<StarShape>,
    end: Pos2,
    font: &FontId,
    selected: Option<Color32>,
    theme: &Theme,
) {
    let Some(star) = star else { return };
    let color = selected.unwrap_or_else(|| star.color(theme));
    painter.text(
        end + vec2(STAR_GAP, 0.0),
        egui::Align2::LEFT_CENTER,
        star.glyph(),
        FontId::new(font.size, icons::fill_family()),
        color,
    );
}

/// Text color for an item.
pub fn item_text_color(theme: &Theme, selected: bool, cut: bool) -> Color32 {
    let c = if selected {
        theme.selection_text
    } else {
        theme.text
    };
    if cut { c.gamma_multiply(0.45) } else { c }
}

/// Date formatting via chrono with a user format string (falls back to ISO-ish on bad formats).
pub fn format_date(t: Option<SystemTime>, fmt: &str) -> String {
    use std::fmt::Write;
    let Some(t) = t else { return String::new() };
    let dt: chrono::DateTime<chrono::Local> = t.into();
    let mut s = String::new();
    if write!(s, "{}", dt.format(fmt)).is_err() {
        s.clear();
        let _ = write!(s, "{}", dt.format("%Y-%m-%d %H:%M"));
    }
    s
}

/// Size text for an entry: files → size; folders → recursive stats when enabled.
/// Returns (text, pending, bytes).
pub fn size_info(e: &Entry, sh: &Shared) -> (String, bool, Option<u64>) {
    if e.is_dir() {
        if !sh.cfg.calculate_folder_sizes {
            return (String::new(), false, None);
        }
        sh.dirs.request_stats(&e.path);
        match sh.dirs.stats(&e.path) {
            Some(s) => (crate::query::format_size(s.bytes), !s.done, Some(s.bytes)),
            None => ("—".into(), true, None),
        }
    } else {
        match e.size {
            Some(b) => (crate::query::format_size(b), false, Some(b)),
            None => (String::new(), false, None),
        }
    }
}

// ============================================================================ keyboard

/// Keyboard input goes to the view only when its panel is focused, no text field has focus,
/// no dialog/popup/menu is open and no inline rename is active.
pub fn keyboard_allowed(ui: &Ui, tab: &Tab, focused: bool) -> bool {
    focused
        && tab.rename.is_none()
        // (a command has just opened one that is drawn after the files)
        && !tab.focus_filter
        && !tab.open_types
        && !ui.ctx().egui_wants_keyboard_input()
        && !egui::Popup::is_any_open(ui.ctx())
        && !behind_dialog(ui)
}

/// Is a dialog open in front of this? The keys are for the dialog then.
pub fn behind_dialog(ui: &Ui) -> bool {
    !ui.memory(|m| m.is_above_modal_layer(ui.layer_id()))
}

/// The text field in the window that has the keyboard. egui takes the focus and the selection away
/// from it when a dialog comes, so this remembers which one gets them back.
#[derive(Clone, Default)]
struct Typing {
    field: Option<Id>,
    /// The one that had it at the start of the frame, for a dialog that comes in the same one, and also
    /// if Escape has just taken it away.
    before: Option<Id>,
    /// Only while a dialog is open.
    state: Option<egui::text_edit::TextEditState>,
}

const TYPING: &str = "typing";
/// Marks a field that lost the keyboard to another one, or gave it up, around a dialog. A name that
/// is typed ends with that, but it only finds out after the dialog.
const LOST: &str = "lost";

fn typing(ctx: &egui::Context) -> Typing {
    ctx.data(|d| d.get_temp(Id::new(TYPING)))
        .unwrap_or_default()
}

fn field_with_keyboard(ctx: &egui::Context) -> Option<Id> {
    let focused = ctx.memory(|m| m.focused());
    focused.filter(|id| egui::TextEdit::load_state(ctx, *id).is_some())
}

fn is_dialog_open(ctx: &egui::Context) -> bool {
    !ctx.memory(|m| m.is_above_modal_layer(egui::LayerId::background()))
}

/// Give the keyboard back to the text field that had it before a dialog, or that was opened behind
/// it. Call this at the start of a frame: its first keys are for the field already.
pub fn return_keyboard(ctx: &egui::Context) {
    let mut typing = typing(ctx);
    if is_dialog_open(ctx) {
        if let Some(id) = typing.before.take()
            && typing.field != Some(id)
        {
            ctx.data_mut(|d| d.insert_temp(id.with(LOST), true));
        }
        if let Some(id) = typing.field
            && typing.state.is_none()
        {
            typing.state = egui::TextEdit::load_state(ctx, id);
            // (egui only takes the keyboard away after the field has had the keys of this frame)
            ctx.memory_mut(|m| m.surrender_focus(id));
        }
    } else {
        // (with other keys than Shift, egui does nothing about Tab)
        let is_tab = |event: &egui::Event| match event {
            egui::Event::Key {
                key: Key::Tab,
                pressed: true,
                modifiers,
                ..
            } => !modifiers.any() || modifiers.shift_only(),
            _ => false,
        };
        let waited = typing.state.take().zip(typing.field);
        // (it may be closed by now)
        if let Some((state, id)) = waited.filter(|(_, id)| ctx.read_response(*id).is_some()) {
            // With Escape it would lose the keyboard at once, but not with Shift+Escape.
            let escape = |event: &egui::Event| match event {
                egui::Event::Key {
                    key: Key::Escape,
                    pressed: true,
                    modifiers,
                    ..
                } => !modifiers.any(),
                _ => false,
            };
            if !ctx.input(|i| i.events.iter().any(escape)) {
                let tab = ctx.input(|i| i.events.iter().any(is_tab));
                ctx.memory_mut(|m| {
                    m.request_focus(id);
                    // Tab on the last widget of the dialog gives the keyboard to the next one that
                    // asks for it, which can be the first of the window now. (Another Tab goes on from
                    // where the field is drawn.)
                    if !tab {
                        m.interested_in_focus(id, egui::LayerId::background());
                    }
                });
                state.store(ctx, id);
            }
        } else {
            typing.before = typing.field;
            typing.field = field_with_keyboard(ctx);
        }
        // The arrow keys are for the text, unlike Tab. egui only knows that once the field had the
        // keyboard for a whole frame, and would move on to another widget before.
        let arrows = [
            Key::ArrowUp,
            Key::ArrowDown,
            Key::ArrowLeft,
            Key::ArrowRight,
        ];
        let only_arrows = |i: &egui::InputState| {
            arrows.iter().any(|key| i.key_pressed(*key)) && !i.events.iter().any(is_tab)
        };
        if typing.field.is_some() && ctx.input(only_arrows) {
            ctx.memory_mut(|m| m.move_focus(FocusDirection::None));
        }
    }
    ctx.data_mut(|d| d.insert_temp(Id::new(TYPING), typing));
}

/// Did this text field lose the keyboard? Not to a dialog, which gives it back, or to another window.
/// egui doesn't tell it of a field that got the keyboard only in this frame.
pub fn lost_keyboard(ui: &Ui, field: &Response) -> bool {
    let had_it = typing(ui.ctx()).field == Some(field.id);
    // (`Response::has_focus` also says no while another window has the keyboard)
    let has_it = ui.memory(|m| m.has_focus(field.id));
    !behind_dialog(ui) && (field.lost_focus() || had_it && !has_it)
}

/// Is another text field the one that gets the keys of this frame, Escape included?
pub fn other_field_has_keyboard(ctx: &egui::Context, field: Id) -> bool {
    let typing = typing(ctx);
    typing.field.or(typing.before).is_some_and(|id| id != field)
}

/// Remember which text field has the keyboard. Call this after the panels, where a click or a key
/// can have changed it just now, and before a dialog, which takes it at once.
pub fn note_keyboard(ctx: &egui::Context) {
    if !is_dialog_open(ctx) {
        let typing = Typing {
            field: field_with_keyboard(ctx),
            before: typing(ctx).field,
            state: None,
        };
        ctx.data_mut(|d| d.insert_temp(Id::new(TYPING), typing));
    }
}

/// Give the text field `id` the keyboard, with this selected: now, or once the dialog in front of
/// it is gone.
pub fn give_keyboard(ui: &Ui, id: Id, selected: CCursorRange) {
    let mut state = egui::TextEdit::load_state(ui.ctx(), id).unwrap_or_default();
    state.cursor.set_char_range(Some(selected));
    let waits = behind_dialog(ui);
    let other = typing(ui.ctx()).field;
    let typing = Typing {
        field: Some(id),
        before: None,
        state: waits.then(|| state.clone()),
    };
    ui.data_mut(|d| {
        if let Some(other) = other {
            d.insert_temp(other.with(LOST), true);
        }
        d.remove_temp::<bool>(id.with(LOST));
        d.insert_temp(Id::new(TYPING), typing);
    });
    if !waits {
        ui.memory_mut(|m| {
            m.request_focus(id);
            m.move_focus(FocusDirection::None); // (an arrow key in this frame)
        });
        state.store(ui.ctx(), id);
    }
}

/// Consume navigation key presses (arrows, PageUp/Down, Home/End) in order.
pub fn take_nav_keys(ui: &Ui) -> Vec<(Nav, Modifiers)> {
    let keys = ui.input_mut(|i| {
        let mut out = Vec::new();
        i.events.retain(|ev| {
            if let egui::Event::Key {
                key,
                pressed: true,
                modifiers,
                ..
            } = ev
            {
                if modifiers.alt {
                    return true;
                }
                let nav = match key {
                    Key::ArrowUp => Nav::Up,
                    Key::ArrowDown => Nav::Down,
                    Key::ArrowLeft => Nav::Left,
                    Key::ArrowRight => Nav::Right,
                    Key::PageUp => Nav::PageUp,
                    Key::PageDown => Nav::PageDown,
                    Key::Home => Nav::Home,
                    Key::End => Nav::End,
                    _ => return true,
                };
                out.push((nav, *modifiers));
                return false;
            }
            true
        });
        out
    });
    if !keys.is_empty() {
        // From here on Ctrl+C means the files, not the text of a label that was clicked before.
        ui.ctx()
            .with_plugin(|labels: &mut LabelSelectionState| labels.clear_selection());
    }
    keys
}

/// Escape in the list: clear the filter text first, then the selection.
pub fn handle_escape(ui: &Ui, tab: &mut Tab) {
    if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape)) {
        if !tab.query.text.is_empty() {
            tab.query.text.clear();
            tab.visible_dirty = true;
            tab.scroll_to_cursor = true;
        } else {
            tab.selection.clear();
        }
    }
}

/// Move the cursor according to `nav` using the view's `step` function.
pub fn nav_to(
    tab: &mut Tab,
    items: &[&Entry],
    nav: Nav,
    m: Modifiers,
    step: &dyn Fn(usize, Nav) -> Option<usize>,
) {
    if items.is_empty() {
        return;
    }
    let paths = paths_of(items);
    let from = tab.cursor.as_deref().and_then(|c| position_of(&paths, c));
    let target = match from {
        Some(p) => step(p, nav),
        None => Some(if nav == Nav::End { items.len() - 1 } else { 0 }),
    };
    let Some(t) = target else { return };
    let ctrl = m.ctrl || m.command;
    move_select(
        &mut tab.selection,
        &mut tab.anchor,
        &paths,
        from,
        t,
        m.shift,
        ctrl,
    );
    tab.cursor = Some(paths[t].to_path_buf());
    tab.scroll_to_cursor = true;
}

/// Standard keyboard handling for a view (Escape + navigation keys).
pub fn keyboard(
    ui: &Ui,
    tab: &mut Tab,
    items: &[&Entry],
    focused: bool,
    step: &dyn Fn(usize, Nav) -> Option<usize>,
) {
    keyboard_keys(ui, tab, items, focused, step);
    update_neighbors(tab, items, step);
}

fn keyboard_keys(
    ui: &Ui,
    tab: &mut Tab,
    items: &[&Entry],
    focused: bool,
    step: &dyn Fn(usize, Nav) -> Option<usize>,
) {
    if keyboard_allowed(ui, tab, focused) {
        handle_escape(ui, tab);
        for (nav, m) in take_nav_keys(ui) {
            nav_to(tab, items, nav, m, step);
        }
    }
}

/// Record the items that Up/Down/Left/Right would move the cursor to. The cursor is only
/// searched for again when the cursor, the item list or the layout changed.
pub fn update_neighbors(
    tab: &mut Tab,
    items: &[&Entry],
    step: &dyn Fn(usize, Nav) -> Option<usize>,
) {
    update_neighbors_layout(
        tab,
        items,
        step,
        [Nav::Down, Nav::Right].map(|nav| step(0, nav)),
    );
}

fn update_neighbors_layout(
    tab: &mut Tab,
    items: &[&Entry],
    step: &dyn Fn(usize, Nav) -> Option<usize>,
    layout: impl std::hash::Hash,
) {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (&tab.cursor, tab.visible_gen).hash(&mut h);
    (
        items.len(),
        items.first().map(|e| *e as *const Entry as usize),
        items.last().map(|e| *e as *const Entry as usize),
    )
        .hash(&mut h);
    layout.hash(&mut h);
    let key = h.finish();
    if tab.nav_neighbors.key == key {
        return;
    }
    tab.nav_neighbors.key = key;
    tab.nav_neighbors.entries.clear();
    tab.nav_neighbors.count = items.len();
    tab.nav_neighbors.cursor = None;
    let Some(pos) = cursor_pos(tab, items) else {
        return;
    };
    tab.nav_neighbors.cursor = Some((items[pos].clone(), pos));
    for nav in [Nav::Up, Nav::Down, Nav::Left, Nav::Right] {
        if let Some(i) = step(pos, nav).filter(|&i| i != pos)
            && !tab
                .nav_neighbors
                .entries
                .iter()
                .any(|e| e.path == items[i].path)
        {
            tab.nav_neighbors.entries.push(items[i].clone());
        }
    }
}

/// Ctrl+wheel over the view changes the zoom (icon size).
pub fn ctrl_wheel_zoom(ui: &Ui, tab: &mut Tab, rect: Rect) {
    // (a jump ends that, and needs the sizes that this frame has)
    if tab.jump.is_some() || !ui.rect_contains_pointer(rect) {
        return;
    }
    let z = ui.input(|i| i.zoom_delta());
    if (z - 1.0).abs() > 1e-4 {
        tab.prefs.zoom = (tab.prefs.zoom * z).clamp(16.0, 256.0);
        tab.prefs_dirty = true;
    }
}

// ============================================================================ mouse: items

/// Result of interacting with one item.
#[derive(Default)]
pub struct ItemOutcome {
    /// A file drag is hovering this folder and it accepts the drop.
    pub drop_ok: bool,
}

/// Was `target` (an item, or `..` in this folder for the background, which goes up) clicked for
/// the second time in a row, each time within the desktop's double-click time? With Ctrl or Shift,
/// the second one selects more instead.
///
/// egui counts the clicks at one place, whatever is there. The first item of a folder that a
/// double click opened is often at the same place, so the next double click would be the clicks
/// three and four, and do nothing. So the count starts again with every other target, and with every
/// click in between, with any button and wherever it is, such as in another tab.
fn double_clicked(
    ui: &Ui,
    last_click: &mut Option<LastClick>,
    target: &Path,
    resp: &Response,
) -> bool {
    use egui::PointerButton::Primary;
    if !resp.clicked_by(Primary) {
        return false;
    }
    // (egui starts again if the pointer has moved)
    let again = resp.double_clicked() || resp.triple_clicked();
    // (as they were at the click: what comes after it can be in the same pass)
    let held = |e: &egui::Event| match e {
        egui::Event::PointerButton {
            button: Primary,
            pressed: false,
            modifiers,
            ..
        } => Some(*modifiers),
        _ => None,
    };
    let (now, held) = ui.input(|i| (i.time, i.events.iter().rev().find_map(held)));
    let held = held.unwrap_or_default();
    let limit = crate::ui::theme::double_click_time(ui.ctx());
    let number = crate::ui::presses::let_go_count(ui.ctx());
    let next = |last: &LastClick| {
        again && last.target == target && now - last.time < limit && last.number + 1 == number
    };
    let before = last_click.take().filter(next).map_or(0, |last| last.count);
    *last_click = Some(LastClick {
        target: target.into(),
        time: now,
        number,
        count: before + 1,
    });
    before == 1 && !held.ctrl && !held.shift && !held.command
}

/// Open `e` if this was the second click on it, unless the first one did.
fn open_on_double_click(ui: &Ui, sh: &mut Shared, tab: &mut Tab, e: &Entry, resp: &Response) {
    let open = match sh.cfg.click_mode {
        ClickMode::Double => true,
        ClickMode::SingleFolders => !e.is_dir(),
        ClickMode::Single => false,
    };
    if double_clicked(ui, &mut tab.last_click, &e.path, resp) && open {
        sh.act(Action::Open {
            path: e.path.clone(),
            dest: Destination::CurrentTab,
        });
    }
}

/// Handle clicks, double-clicks, middle-clicks, context menu, drag source and folder drop
/// target for `items[pos]`. `drag_zone` (screen) is where a drag starts a file drag; drags
/// starting elsewhere in the item start a rubber band instead. `origin` maps content→screen.
#[allow(clippy::too_many_arguments)]
pub fn item_interact(
    ui: &Ui,
    sh: &mut Shared,
    tab: &mut Tab,
    env: &ViewEnv,
    items: &[&Entry],
    pos: usize,
    resp: &Response,
    drag_zone: Rect,
    origin: Pos2,
) -> ItemOutcome {
    let e = items[pos];
    let mods = ui.input(|i| i.modifiers);
    let mut out = ItemOutcome::default();

    if resp.clicked() {
        let kind = ClickKind::from_modifiers(&mods);
        let paths = paths_of(items);
        click_select(&mut tab.selection, &mut tab.anchor, &paths, pos, kind);
        tab.cursor = Some(e.path.clone());
        if kind == ClickKind::Replace {
            let single_open = match sh.cfg.click_mode {
                ClickMode::Single => true,
                ClickMode::SingleFolders => e.is_dir(),
                ClickMode::Double => false,
            };
            if single_open {
                sh.act(Action::Open {
                    path: e.path.clone(),
                    dest: Destination::CurrentTab,
                });
            }
        }
    }
    open_on_double_click(ui, sh, tab, e, resp);
    if resp.middle_clicked() && e.is_dir() {
        sh.act(Action::Open {
            path: e.path.clone(),
            dest: Destination::BackgroundTab,
        });
    }
    if resp.secondary_clicked() && !tab.selection.contains(&e.path) {
        tab.selection.clear();
        tab.selection.insert(e.path.clone());
        tab.anchor = Some(e.path.clone());
        tab.cursor = Some(e.path.clone());
    }

    if resp.hovered() && e.kind == crate::model::EntryKind::File {
        note_hovered_file(ui.ctx(), e);
    }

    if resp.drag_started_by(egui::PointerButton::Primary) {
        let press = ui
            .input(|i| i.pointer.press_origin())
            .unwrap_or(drag_zone.center());
        if drag_zone.contains(press) {
            if !tab.selection.contains(&e.path) {
                tab.selection.clear();
                tab.selection.insert(e.path.clone());
                tab.anchor = Some(e.path.clone());
            }
            tab.cursor = Some(e.path.clone());
            let paths = tab.targets();
            egui::DragAndDrop::set_payload(
                ui.ctx(),
                FileDrag {
                    paths,
                    from_panel: env.panel,
                    from_tab: tab.id,
                    anchor_path: e.path.clone(),
                    grab_fraction: egui::vec2(
                        (press.x - resp.rect.left()) / resp.rect.width(),
                        (press.y - resp.rect.top()) / resp.rect.height(),
                    ),
                },
            );
        } else {
            band_begin(ui, tab, press - origin.to_vec2(), mods.ctrl || mods.command);
        }
    }

    if e.is_dir()
        && resp.contains_pointer()
        && let Some(d) = &env.drag
    {
        let mut target = resp.rect;
        if env.manual_drag {
            let margin = if tab.prefs.mode == crate::model::ViewMode::Grid {
                vec2(target.width() * 0.22, 0.)
            } else {
                vec2(0., target.height() * 0.22)
            };
            target = target.shrink2(margin);
        }
        out.drop_ok = (!env.manual_drag
            || ui
                .ctx()
                .pointer_latest_pos()
                .is_some_and(|p| target.contains(p)))
            && can_drop(&d.paths, &e.path);
    }

    {
        let tab_ref: &Tab = tab;
        crate::ui::menu::context(resp, |ui| {
            crate::ui::context_menu::item_menu(ui, sh, tab_ref)
        });
    }
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        say_file(node, sh, tab, e);
        say_place(node, tab, e, pos);
    });
    // (not `tab.cursor`: a click on this file has moved it, but `say_cursor` is still at the one before)
    let at = tab.nav_neighbors.cursor.as_ref();
    tab.nav_neighbors.cursor_drawn |= at.is_some_and(|(cursor, _)| cursor.path == e.path);
    out
}

fn say_place(node: &mut Node, tab: &Tab, e: &Entry, pos: usize) {
    node.set_position_in_set(pos);
    node.set_selected(tab.selection.contains(&e.path));
}

/// Tells screen readers how many files `ui` shows, and which one the keys are at. The files aren't widgets of egui, so the
/// window keeps the keyboard. Call after they are drawn.
pub fn say_cursor(ui: &Ui, sh: &Shared, tab: &mut Tab, focused: bool) {
    let drawn = std::mem::take(&mut tab.nav_neighbors.cursor_drawn);
    let ctx = ui.ctx();
    // (not a `List`: Orca would count the rows that are drawn and call them all)
    let told = ctx.accesskit_node_builder(ui.unique_id(), |group| {
        group.set_role(Role::Group);
        group.set_size_of_set(tab.nav_neighbors.count);
    });
    let (Some(()), Some((e, pos))) = (told, &tab.nav_neighbors.cursor) else {
        return;
    };
    // (a field or a menu with the keyboard is said instead. Without this, closing it would say the whole title.
    // While a folder opens, the files are still those of the one before, but the title has changed.)
    if !focused || tab.listing_before || behind_dialog(ui) {
        return;
    }
    let row = Id::new(("row", tab.id, &e.path));
    // (or egui would still give it the click when it is back, and nobody would notice that it was gone. egui can also give
    // it a press right beside it.)
    let is_held = || {
        ctx.read_response(row)
            .is_some_and(|row| row.is_pointer_button_down_on())
    };
    if !drawn && (crate::ui::presses::pressed_on(ctx) == Some(row) || is_held()) {
        return;
    }
    if !drawn {
        // it scrolls into view with the next frame; until then, this puts it among the other files
        ui.interact(Rect::NOTHING, row, Sense::hover());
        ctx.accesskit_node_builder(row, |node| {
            say_file(node, sh, tab, e);
            say_place(node, tab, e, *pos);
        });
    }
    ctx.accesskit_node_builder(egui::accesskit_root_id(), |window| {
        window.set_active_descendant(row.accesskit_id());
    });
    tab.nav_neighbors.said_in = Some(ctx.cumulative_pass_nr());
}

/// Interact with the view background (`rect`, screen space): clear selection on click,
/// double-click → up, right-click → background menu, drag → rubber band.
pub fn background_interact(
    ui: &Ui,
    sh: &mut Shared,
    tab: &mut Tab,
    rect: Rect,
    origin: Pos2,
) -> Response {
    let resp = ui.interact(rect, Id::new(("view_bg", tab.id)), Sense::click_and_drag());
    let mods = ui.input(|i| i.modifiers);
    if resp.clicked() && !mods.ctrl && !mods.command && !mods.shift {
        tab.selection.clear();
    }
    // (not the folder itself: a click on that item may just have opened it)
    let up = tab.location.join("..");
    if double_clicked(ui, &mut tab.last_click, &up, &resp)
        && sh.cfg.background_double_click_up
        && !tab.query.flatten
    {
        sh.run(CommandId::GoUp);
    }
    if resp.secondary_clicked() {
        tab.selection.clear();
    }
    if resp.drag_started_by(egui::PointerButton::Primary) {
        let press = ui.input(|i| i.pointer.press_origin()).unwrap_or_default();
        band_begin(ui, tab, press - origin.to_vec2(), mods.ctrl || mods.command);
    }
    {
        let tab_ref: &Tab = tab;
        crate::ui::menu::context(&resp, |ui| {
            crate::ui::context_menu::background_menu(ui, sh, tab_ref)
        });
    }
    resp
}

/// The file under the pointer in any view, so previews can warm up before it is selected.
#[derive(Clone)]
struct HoveredFile {
    entry: Entry,
    since: f64,
    pass: u64,
}

fn hovered_file_id() -> Id {
    Id::new("hovered_file")
}

fn note_hovered_file(ctx: &egui::Context, e: &Entry) {
    let (now, pass) = (ctx.input(|i| i.time), ctx.cumulative_pass_nr());
    let fresh = ctx.data_mut(|d| {
        match d.get_temp_mut_or_insert_with(hovered_file_id(), || HoveredFile {
            entry: e.clone(),
            since: now,
            pass: 0,
        }) {
            h if h.entry.path == e.path && h.pass + 1 >= pass => {
                h.pass = pass;
                false
            }
            h => {
                *h = HoveredFile {
                    entry: e.clone(),
                    since: now,
                    pass,
                };
                true
            }
        }
    });
    // the inspector (drawn before the views) checks the dwell: wake it once the rest is over
    if fresh {
        ctx.request_repaint_after(std::time::Duration::from_millis(HOVER_DWELL_MS + 10));
    }
}

/// How long the pointer rests on a file before [`hovered_file`] reports it (for callers
/// that warm previews up; they pass this or longer).
pub const HOVER_DWELL_MS: u64 = 150;

/// The file hovered in the last pass, once the pointer has rested on it for `dwell` seconds
/// (sweeping across a list doesn't count).
pub fn hovered_file(ctx: &egui::Context, dwell: f64) -> Option<Entry> {
    let h = ctx.data(|d| d.get_temp::<HoveredFile>(hovered_file_id()))?;
    let pass = ctx.cumulative_pass_nr();
    if h.pass + 1 < pass {
        return None;
    }
    // recorded last pass (the views run after the inspector): after the pointer moved, one
    // more pass shows whether it is still on the file, so a file it left stops being
    // prefetched even when the window then goes idle (resting on it repaints nothing)
    if h.pass < pass && ctx.input(|i| i.pointer.delta() != Vec2::ZERO) {
        ctx.request_repaint();
    }
    let rested = ctx.input(|i| i.time) - h.since;
    if rested < dwell {
        ctx.request_repaint_after(std::time::Duration::from_secs_f64(dwell - rested));
        return None;
    }
    Some(h.entry)
}

/// The first tile, stride and wrap count describe all three flowing views.
/// List flows down then right, Grid flows right then down. Details is one long column.
struct Flow {
    first: Rect,
    stride: Vec2,
    wrap: usize,
    horizontal: bool,
}

impl Flow {
    fn insertion(&self, p: Pos2, n: usize) -> Option<(usize, [Pos2; 2])> {
        if n == 0 {
            return None;
        }
        let delta = p - self.first.min;
        let col = (delta.x / self.stride.x).floor().max(0.) as usize;
        let row = (delta.y / self.stride.y).floor().max(0.) as usize;
        let (major, minor) = if self.horizontal {
            (row, col)
        } else {
            (col, row)
        };
        let idx = (major
            .saturating_mul(self.wrap)
            .saturating_add(minor.min(self.wrap - 1)))
        .min(n - 1);
        let (major, minor) = (idx / self.wrap, idx % self.wrap);
        let (col, row) = if self.horizontal {
            (minor, major)
        } else {
            (major, minor)
        };
        let r = self
            .first
            .translate(vec2(col as f32 * self.stride.x, row as f32 * self.stride.y));
        let after = if self.horizontal {
            p.y >= r.top() + self.stride.y || p.x >= r.center().x
        } else {
            p.x >= r.left() + self.stride.x || p.y >= r.center().y
        };
        let line = match (self.horizontal, after) {
            (true, false) => [r.left_top(), r.left_bottom()],
            (true, true) => [r.right_top(), r.right_bottom()],
            (false, false) => [r.left_top(), r.right_top()],
            (false, true) => [r.left_bottom(), r.right_bottom()],
        };
        Some((idx + usize::from(after), line))
    }
}

#[allow(clippy::too_many_arguments)]
fn flow_drop(
    ui: &Ui,
    sh: &mut Shared,
    tab: &Tab,
    env: &ViewEnv,
    clip: Rect,
    folder: Option<&Path>,
    flow: Flow,
    items: &[&Entry],
) {
    if !env.manual_drag || folder.is_some() {
        drop_logic(ui, sh, tab, env, clip, folder);
        return;
    }
    let Some(p) = ui
        .ctx()
        .pointer_latest_pos()
        .filter(|&p| clip.contains(p) && ui.ctx().layer_id_at(p) == Some(ui.layer_id()))
    else {
        return;
    };
    let Some((gap, line)) = flow.insertion(p, items.len()) else {
        return;
    };
    let pass = ui.ctx().cumulative_pass_nr();
    ui.ctx()
        .data_mut(|d| d.insert_temp(Id::new("arrange_preview"), (pass, "Reorder")));
    ui.painter()
        .line_segment(line, Stroke::new(3., sh.theme.accent));
    if ui.input(|i| i.pointer.any_released())
        && let Some(d) = egui::DragAndDrop::take_payload::<FileDrag>(ui.ctx())
    {
        sh.act(Action::Reorder {
            tab: tab.id,
            paths: d.paths.clone(),
            before: items.get(gap).map(|e| e.path.clone()),
        });
    }
}

/// File drops into the view: onto `hovered_dir` when it accepts, else into the current folder.
/// Paints the background highlight. Call after the rows were interacted.
pub fn drop_logic(
    ui: &Ui,
    sh: &mut Shared,
    tab: &Tab,
    env: &ViewEnv,
    clip: Rect,
    hovered_dir: Option<&Path>,
) {
    let Some(d) = &env.drag else { return };
    let Some(p) = ui.ctx().pointer_latest_pos() else {
        return;
    };
    if !clip.contains(p) || ui.ctx().layer_id_at(p) != Some(ui.layer_id()) {
        return;
    }
    let dest: &Path = hovered_dir.unwrap_or(&tab.location);
    let ok = can_drop(&d.paths, dest);
    if hovered_dir.is_none() && ok {
        ui.painter().rect_stroke(
            clip.shrink(1.0),
            sh.theme.round(4.0),
            Stroke::new(2.0, sh.theme.accent),
            StrokeKind::Inside,
        );
    }
    if ui.input(|i| i.pointer.any_released())
        && let Some(d) = egui::DragAndDrop::take_payload::<FileDrag>(ui.ctx())
        && ok
    {
        sh.drop_paths(d.paths.clone(), dest.to_path_buf(), &env.modifiers);
    }
}

/// Floating label next to the pointer while files are dragged from `panel`.
pub fn paint_drag_preview(ctx: &egui::Context, theme: &Theme, default: DropChoice, panel: PanelId) {
    let Some(d) = egui::DragAndDrop::payload::<FileDrag>(ctx) else {
        return;
    };
    if d.from_panel != panel {
        return;
    }
    let Some(p) = ctx.pointer_latest_pos() else {
        return;
    };
    let mods = ctx.input(|i| i.modifiers);
    let op = ctx
        .data(|d| d.get_temp::<(u64, &'static str)>(Id::new("arrange_preview")))
        .filter(|(pass, _)| *pass == ctx.cumulative_pass_nr())
        .map_or_else(
            || DropOp::chosen(&mods, default).map_or("Move or Copy…", DropOp::label),
            |(_, label)| label,
        );
    let what = if d.paths.len() == 1 {
        d.paths[0]
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_default()
    } else {
        format!("{} items", d.paths.len())
    };
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Tooltip,
        Id::new("file_drag_preview"),
    ));
    let font = FontId::proportional(12.0);
    let text = format!("{}  {what}   ·  {op}", egui_phosphor::regular::FILES);
    let galley = painter.layout_no_wrap(text, font, theme.text);
    let r = Rect::from_min_size(p + vec2(14.0, 10.0), galley.size() + vec2(16.0, 8.0));
    painter.rect(
        r,
        theme.round(4.0),
        theme.popup,
        Stroke::new(1.0, theme.accent),
        StrokeKind::Inside,
    );
    painter.galley(r.min + vec2(8.0, 4.0), galley, theme.text);
}

// ============================================================================ rubber band

#[derive(Clone)]
struct Band {
    /// Content-space start point.
    origin: Pos2,
    base: Arc<HashSet<PathBuf>>,
}

fn band_id(tab: &Tab) -> Id {
    Id::new(("rubber_band", tab.id))
}

pub fn band_begin(ui: &Ui, tab: &Tab, start_content: Pos2, additive: bool) {
    let base = if additive {
        HashSet::clone(&tab.selection)
    } else {
        HashSet::new()
    };
    let band = Band {
        origin: start_content,
        base: Arc::new(base),
    };
    ui.ctx().data_mut(|d| d.insert_temp(band_id(tab), band));
}

/// Update an active rubber band: select hits, paint the rectangle and autoscroll near the
/// edges of `clip`. `hit` maps a content-space rect to item positions.
pub fn band_update(
    ui: &mut Ui,
    tab: &mut Tab,
    items: &[&Entry],
    origin: Pos2,
    clip: Rect,
    theme: &Theme,
    hit: &dyn Fn(Rect) -> Vec<usize>,
) {
    let id = band_id(tab);
    let Some(band) = ui.ctx().data(|d| d.get_temp::<Band>(id)) else {
        return;
    };
    let (down, pos) = ui.input(|i| (i.pointer.primary_down(), i.pointer.latest_pos()));
    let Some(pos) = pos else { return };
    if !down {
        ui.ctx().data_mut(|d| d.remove::<Band>(id));
        return;
    }
    let cur = pos - origin.to_vec2();
    let r = Rect::from_two_pos(band.origin, cur);
    let hits = hit(r);
    let paths = paths_of(items);
    band_select(&mut tab.selection, &band.base, &paths, &hits);
    if let Some(&last) = hits.last()
        && tab.cursor.is_none()
    {
        tab.cursor = Some(paths[last].to_path_buf());
    }
    let screen = r.translate(origin.to_vec2()).intersect(clip);
    ui.painter().rect(
        screen,
        2.0,
        theme.accent.gamma_multiply(0.15),
        Stroke::new(1.0, theme.accent),
        StrokeKind::Inside,
    );
    autoscroll(ui, clip, pos);
}

/// Scroll when the pointer is near/outside the edges of `clip` (rubber band, file drags).
pub fn autoscroll(ui: &mut Ui, clip: Rect, pos: Pos2) {
    let edge = 24.0;
    let mut d = Vec2::ZERO;
    if pos.y < clip.top() + edge {
        d.y = (clip.top() + edge - pos.y).min(80.0) * 0.6;
    } else if pos.y > clip.bottom() - edge {
        d.y = -(pos.y - (clip.bottom() - edge)).min(80.0) * 0.6;
    }
    if pos.x < clip.left() + edge {
        d.x = (clip.left() + edge - pos.x).min(80.0) * 0.6;
    } else if pos.x > clip.right() - edge {
        d.x = -(pos.x - (clip.right() - edge)).min(80.0) * 0.6;
    }
    if d != Vec2::ZERO {
        ui.scroll_with_delta(d);
        ui.ctx().request_repaint();
    }
}

/// Autoscroll while a file drag hovers this view.
pub fn drag_autoscroll(ui: &mut Ui, env: &ViewEnv, clip: Rect) {
    if env.drag.is_none() {
        return;
    }
    if let Some(p) = ui.ctx().pointer_latest_pos()
        && clip.expand(8.0).contains(p)
    {
        autoscroll(ui, clip.shrink(4.0), p);
    }
}

// ============================================================================ scrolling

/// Whether a view of this size has to scroll to the cursor item, which is at this place in it: when requested, or if one
/// of the two has changed since. (That is only asked for [`Tab::reveal`].)
fn wants_scroll(tab: &mut Tab, place: Rect, view: Vec2) -> bool {
    let now = Some((place, view));
    let moved = std::mem::replace(&mut tab.revealed_at, now) != now;
    std::mem::take(&mut tab.scroll_to_cursor) || moved
}

/// Scroll the cursor item into view when necessary (`rect_of` gives content-space rects).
pub fn scroll_to_cursor(
    ui: &Ui,
    tab: &mut Tab,
    items: &[&Entry],
    origin: Pos2,
    rect_of: &dyn Fn(usize) -> Rect,
) {
    if !tab.scroll_to_cursor && !tab.reveal {
        return;
    }
    match cursor_pos(tab, items) {
        Some(k) => {
            let place = rect_of(k);
            if wants_scroll(tab, place, ui.clip_rect().size()) {
                ui.scroll_to_rect(place.translate(origin.to_vec2()), None);
            }
        }
        None => {
            let loading = matches!(tab.listing.state, ScanState::Loading | ScanState::Partial);
            if tab.cursor.is_none() || !loading {
                tab.scroll_to_cursor = false;
            }
        }
    }
}

/// The scroll area of the files in a view, for the jumps to the top and the bottom.
pub struct FileArea {
    place: Rect,
    last: f32,
    axis: usize,
}

impl FileArea {
    /// Call right before `area` is shown in `ui`, and show the one that it returns. It is at most `height` high (don't limit
    /// it anywhere else), and scrolls along `axis`: 0 is sideways, 1 up and down. The last line of files begins `last` after
    /// the start.
    pub fn new(
        ui: &mut Ui,
        area: egui::ScrollArea,
        height: f32,
        last: f32,
        axis: usize,
    ) -> (Self, egui::ScrollArea) {
        let mut place = ui.available_rect_before_wrap();
        place.max.y = place.max.y.min(place.min.y + height);
        // A tiny handle is hard to grab in a long folder. (egui panics at a press beside one that is longer than its bar.)
        let scroll = &mut ui.spacing_mut().scroll;
        let bar = place.size().min_elem() - scroll.allocated_width();
        scroll.handle_min_length = (bar / 2.0).clamp(0.0, 40.0);
        // (or the last file could be below a low panel)
        let area = area.min_scrolled_width(0.0).min_scrolled_height(0.0);
        let area = area.max_height(height);
        let place = place.intersect(ui.clip_rect());
        (Self { place, last, axis }, area)
    }

    /// Call in the area: scrolls to the top or the bottom if [`Tab::jump`] asks for it. `all` is the place of everything in
    /// it. A small view stops at the last line of files, because the room below that could fill it.
    pub fn jump(&self, ui: &Ui, tab: &mut Tab, all: Rect) {
        let axis = self.axis;
        let length = ui.clip_rect().size()[axis];
        let edge = match (tab.jump.take(), tab.jumped.take()) {
            (Some(edge), _) => edge,
            // (the other scroll bar came with the jump or went, so the end is somewhere else)
            (None, Some((edge, before))) if before != length => edge,
            _ => return,
        };
        tab.jumped = Some((edge, length));
        // egui leaves as much room as between two items. What is in view already doesn't move along the other axis.
        let gap = ui.spacing().item_spacing;
        let view = ui.clip_rect();
        let mut to = view.shrink2(gap);
        let align = match edge {
            Edge::Top => {
                to.min[axis] = all.min[axis] + gap[axis];
                Align::Min
            }
            Edge::Bottom => {
                let end = all.min[axis] + self.last + view.size()[axis];
                to.max[axis] = all.max[axis].min(end) - gap[axis];
                Align::Max
            }
        };
        ui.scroll_to_rect_animation(to, Some(align), egui::style::ScrollAnimation::none());
        // A turn of the wheel over the files that isn't over yet would stop that, and its rest would go on from there. (It
        // doesn't always show: no time goes by in a second pass of a frame.)
        if ui.ctx().rect_contains_pointer(ui.layer_id(), self.place) {
            ui.input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
            ui.data_mut(|d| d.insert_temp(wheel_turn(), ()));
        }
    }

    /// Remember for the bar below the files how far the area is scrolled.
    pub fn note<R>(&self, tab: &mut Tab, area: &egui::scroll_area::ScrollAreaOutput<R>) {
        let axis = self.axis;
        let (all, view) = (area.content_size[axis], area.inner_rect.size()[axis]);
        // (egui shows a scroll bar for the same)
        tab.scrolled = (view.ceil() < all).then(|| Scrolled {
            offset: area.state.offset[axis],
            max: self.last.min(all - view),
        });
    }
}

fn wheel_turn() -> Id {
    Id::new("end the turn of the wheel")
}

/// Call from `App::raw_input_hook`: ends the turn of the wheel that a [`FileArea::jump`] has stopped.
pub fn end_wheel_turn(ctx: &egui::Context, input: &mut egui::RawInput) {
    if ctx
        .data_mut(|d| d.remove_temp::<()>(wheel_turn()))
        .is_some()
    {
        let end = egui::Event::MouseWheel {
            unit: egui::MouseWheelUnit::Point,
            delta: Vec2::ZERO,
            phase: egui::TouchPhase::Cancel,
            modifiers: Modifiers::NONE,
        };
        input.events.insert(0, end);
    }
}

// ============================================================================ inline rename

#[derive(Clone)]
struct DrawnRename {
    frame: u64,
    displaced: bool,
    visible_gen: u64,
    rect: Rect,
    font: FontId,
}

/// Inline rename editor over `rect` (screen). Enter/focus loss commits, Escape cancels.
pub fn rename_editor(ui: &mut Ui, sh: &mut Shared, tab: &mut Tab, rect: Rect, font: &FontId) {
    let drawn = DrawnRename {
        frame: ui.ctx().cumulative_frame_nr(),
        displaced: false,
        visible_gen: tab.visible_gen,
        rect,
        font: font.clone(),
    };
    ui.ctx()
        .data_mut(|d| d.insert_temp(Id::new(("inline_rename_drawn", tab.id)), drawn));
    draw_rename_editor(ui, sh, tab, rect, font);
}

fn draw_rename_editor(ui: &mut Ui, sh: &mut Shared, tab: &mut Tab, rect: Rect, font: &FontId) {
    let tab_id = tab.id;
    let entry = tab.rename.as_ref().and_then(|r| tab.entry(&r.path));
    let is_dir = entry.is_some_and(|e| e.is_dir());
    let Some(r) = tab.rename.as_mut() else { return };
    let id = Id::new(("inline_rename", tab_id));
    let first = r.just_started;
    let waits = behind_dialog(ui);
    if first {
        let n = r.text.chars().count();
        let stem = if is_dir {
            n
        } else {
            match r.text.rfind('.') {
                Some(i) if i > 0 => r.text[..i].chars().count(),
                _ => n,
            }
        };
        let stem = CCursorRange::two(CCursor::new(0), CCursor::new(stem));
        give_keyboard(ui, id, stem);
        r.just_started = false;
    }
    let theme = sh.theme;
    ui.painter().rect(
        rect,
        3.0,
        theme.popup,
        Stroke::new(1.0, theme.accent),
        StrokeKind::Inside,
    );
    let out = ui
        .scope_builder(
            egui::UiBuilder::new()
                .max_rect(rect)
                .layout(egui::Layout::left_to_right(Align::Center)),
            |ui| {
                egui::TextEdit::singleline(&mut r.text)
                    .id(id)
                    .font(font.clone())
                    .text_color(theme.text)
                    .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(4, 1)))
                    .desired_width(rect.width() - 8.0)
                    .show(ui)
            },
        )
        .inner;
    let resp = out.response.response.named("New name");
    if waits {
        return;
    }
    let lost = ui.data_mut(|d| d.remove_temp::<bool>(id.with(LOST)));
    if lost.is_some() || lost_keyboard(ui, &resp) {
        let esc = ui.input(|i| i.key_pressed(Key::Escape));
        if let Some(r) = tab.rename.take()
            && !esc
        {
            commit_inline_rename(sh, r);
        }
    }
}

/// New name for an ended inline rename: `None` when nothing changed or the field is blank.
/// The text is used as typed: leading/trailing spaces are valid in names, and trimming them
/// would rename an untouched " notes.txt" on focus loss.
fn inline_rename_target(
    r: &crate::workspace::InlineRename,
) -> Result<Option<String>, &'static str> {
    if r.path.file_name().and_then(|n| n.to_str()) == Some(r.text.as_str())
        || r.text.trim().is_empty()
    {
        return Ok(None);
    }
    if r.text.contains('/') {
        return Err("A name cannot contain \"/\"");
    }
    Ok(Some(r.text.clone()))
}

fn commit_inline_rename(sh: &mut Shared, r: crate::workspace::InlineRename) {
    match inline_rename_target(&r) {
        Ok(Some(name)) => sh.act(Action::RenameMany(vec![(r.path, name)])),
        Ok(None) => {}
        Err(msg) => sh.act(Action::Toast(msg.into())),
    }
}

/// Call once per frame after the rows were drawn: an inline rename whose editor was not drawn
/// (scrolled away) commits like a focus loss; one whose item vanished is cancelled.
pub fn rename_housekeeping(ui: &mut Ui, sh: &mut Shared, tab: &mut Tab, items: &[&Entry]) {
    let Some(r) = &tab.rename else { return };
    let frame = ui.ctx().cumulative_frame_nr();
    let id = Id::new(("inline_rename_drawn", tab.id));
    let drawn = ui.ctx().data(|d| d.get_temp::<DrawnRename>(id));
    if drawn.as_ref().is_some_and(|last| last.frame == frame) {
        return;
    }
    let already_checked = drawn
        .as_ref()
        .is_some_and(|last| last.displaced && last.visible_gen == tab.visible_gen);
    if !already_checked && !items.iter().any(|e| e.path == r.path) {
        if !matches!(tab.listing.state, ScanState::Loading | ScanState::Partial) {
            tab.rename = None;
        }
        return;
    }
    if r.just_started {
        return; // scrolling into view this frame
    }
    if let Some(mut last) = drawn
        .filter(|last| last.displaced || last.visible_gen != tab.visible_gen || behind_dialog(ui))
    {
        // A sorted insertion can push the edited row off screen, and so can what appears behind a
        // dialog. Keep the same widget alive (keyboard focus, draft and caret), without scrolling
        // to it or painting it.
        let mut clipped = ui.new_child(egui::UiBuilder::new().max_rect(last.rect));
        clipped.set_clip_rect(Rect::NOTHING);
        draw_rename_editor(&mut clipped, sh, tab, last.rect, &last.font);
        if !already_checked {
            last.displaced = true;
            last.visible_gen = tab.visible_gen;
            ui.ctx().data_mut(|d| d.insert_temp(id, last));
        }
        return;
    }
    if let Some(r) = tab.rename.take() {
        commit_inline_rename(sh, r);
    }
}

// ============================================================================ tests

#[cfg(test)]
mod click_tests;
#[cfg(test)]
mod drop_tests;
#[cfg(test)]
mod heading_tests;
#[cfg(test)]
mod star_tests;

#[cfg(test)]
mod tests {
    use super::*;

    fn p(s: &str) -> PathBuf {
        PathBuf::from(s)
    }

    #[test]
    fn the_cursor_is_in_view_wherever_it_goes_in_a_long_folder() {
        use crate::model::ViewMode;

        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        let dirs = crate::fs::dirload::DirService::new(ctx.clone());
        let mut assets = crate::ui::assets::AssetCache::new(ctx.clone(), 32);
        let mut sample = Entry::from_path(Path::new("Cargo.toml")).unwrap();
        let entries = (0..400).map(|i| {
            sample.name = format!("File {i}.txt");
            sample.path = Path::new("/demo").join(&sample.name);
            sample.clone()
        });
        let entries: Arc<Vec<Entry>> = Arc::new(entries.collect());
        let mut now = 0.0;
        for (mode, density) in [
            (ViewMode::Details, 1),
            (ViewMode::List, 1),
            (ViewMode::Grid, 1),
            (ViewMode::Tree, 1),
            (ViewMode::Columns, 0),
            (ViewMode::Columns, 1),
            (ViewMode::Columns, 2),
        ] {
            let cfg = crate::config::Config {
                density,
                ..Default::default()
            };
            let theme = crate::ui::theme::apply(&ctx, &cfg, &Default::default());
            let mut tab = Tab::new("/demo".into(), Default::default());
            tab.prefs.mode = mode;
            tab.listing.entries = entries.clone();
            tab.listing.state = ScanState::Done;
            tab.visible.order = (0..entries.len()).collect();
            tab.tree_rows = Arc::new(entries.iter().map(|e| (0, e.clone())).collect());
            columns::prepare(&mut tab, &cfg, &dirs, true, &Default::default());

            for row in [0, 30, 60, 200, 399, 100] {
                tab.cursor = Some(entries[row].path.clone());
                tab.scroll_to_cursor = true;
                let mut shapes = Vec::new();
                for _ in 0..5 {
                    now += 1.0; // scrolling takes a moment
                    let input = egui::RawInput {
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(700., 600.))),
                        time: Some(now),
                        ..Default::default()
                    };
                    let mut out = ctx.run_ui(input, |ui| {
                        let mut sh = Shared {
                            cfg: &cfg,
                            user: &Default::default(),
                            theme: &theme,
                            dirs: &dirs,
                            clipboard: &Default::default(),
                            templates: &[],
                            mounts: &[],
                            places: &[],
                            assets: &mut assets,
                            actions: &mut vec![],
                            open_popup: &mut None,
                            focused_panel: PanelId(1),
                        };
                        egui::CentralPanel::default().show(ui, |ui| {
                            let env = ViewEnv::new(ui, &sh, &mut tab, true, PanelId(1));
                            match mode {
                                ViewMode::Details => {
                                    details::show_with(ui, &mut tab, &mut sh, &env)
                                }
                                ViewMode::List => list::show_with(ui, &mut tab, &mut sh, &env),
                                ViewMode::Grid => grid::show_with(ui, &mut tab, &mut sh, &env),
                                ViewMode::Columns => {
                                    columns::show_with(ui, &mut tab, &mut sh, &env)
                                }
                                ViewMode::Tree => tree::show_with(ui, &mut tab, &mut sh, &env),
                            }
                        });
                    });
                    out.textures_delta.clear();
                    shapes = out.shapes;
                }
                let name = &entries[row].name;
                let in_view = shapes.iter().any(|shape| match &shape.shape {
                    egui::Shape::Text(text) if text.galley.text() == name => {
                        shape.clip_rect.contains_rect(text.visual_bounding_rect())
                    }
                    _ => false,
                });
                assert!(in_view, "{mode:?}, density {density}, row {row}");
            }
        }
    }

    #[test]
    fn inline_rename_keeps_names_as_typed() {
        let r = |path: &str, text: &str| crate::workspace::InlineRename {
            path: p(path),
            text: text.into(),
            just_started: false,
        };
        // untouched names with surrounding spaces are not renamed on focus loss
        assert_eq!(
            inline_rename_target(&r("/d/ notes.txt", " notes.txt")),
            Ok(None)
        );
        assert_eq!(
            inline_rename_target(&r("/d/report.pdf ", "report.pdf ")),
            Ok(None)
        );
        assert_eq!(inline_rename_target(&r("/d/a.txt", "  ")), Ok(None));
        assert_eq!(
            inline_rename_target(&r("/d/a.txt", " b.txt")),
            Ok(Some(" b.txt".into()))
        );
        assert!(inline_rename_target(&r("/d/a.txt", "x/y")).is_err());
    }

    fn setup() -> Vec<PathBuf> {
        ["/a", "/b", "/c", "/d", "/e"]
            .iter()
            .map(|s| p(s))
            .collect()
    }

    #[test]
    fn insertion_geometry_wraps_in_reading_order_and_accepts_the_trailing_gap() {
        let mut flow = Flow {
            first: Rect::from_min_size(Pos2::ZERO, vec2(80., 30.)),
            stride: vec2(90., 40.),
            wrap: 3,
            horizontal: true,
        };
        let gap = |flow: &Flow, x, y| flow.insertion(egui::pos2(x, y), 5).unwrap().0;
        assert_eq!(gap(&flow, 1., 1.), 0);
        assert_eq!(gap(&flow, 70., 1.), 1);
        assert_eq!(gap(&flow, 2., 43.), 3);
        assert_eq!(gap(&flow, 200., 43.), 5);
        assert_eq!(gap(&flow, 5., 120.), 5);
        flow.horizontal = false;
        assert_eq!(gap(&flow, 100., 2.), 3);
        assert_eq!(gap(&flow, 100., 65.), 5);
        assert_eq!(gap(&flow, 190., 5.), 5);
        assert!(flow.insertion(Pos2::ZERO, 0).is_none());
    }

    #[test]
    fn internal_trash_drops_are_restorable_for_every_target() {
        let cfg = crate::config::Config {
            confirm_trash: true,
            drop_action: DropChoice::Move,
            ..Default::default()
        };
        let trash = dirs::data_dir().unwrap().join("Trash/files");
        let sources = vec![PathBuf::from("/source"), trash.join("already-trashed")];
        let Some(Action::Confirm { then, .. }) =
            internal_drop_action(sources, trash, &Modifiers::ALT, &cfg)
        else {
            panic!("expected Trash confirmation");
        };
        assert!(matches!(*then, Action::TrashPaths(s) if s.paths() == [PathBuf::from("/source")]));
        assert!(!can_drop(
            &["/source".into()],
            &crate::fs::starred::location()
        ));
    }

    #[test]
    fn plain_click_replaces_and_sets_anchor() {
        let v = setup();
        let paths: Vec<&Path> = v.iter().map(|x| x.as_path()).collect();
        let mut sel: HashSet<PathBuf> = [p("/a"), p("/b")].into_iter().collect();
        let mut anchor = None;
        click_select(&mut sel, &mut anchor, &paths, 2, ClickKind::Replace);
        assert_eq!(sel, [p("/c")].into_iter().collect());
        assert_eq!(anchor, Some(p("/c")));
    }

    #[test]
    fn ctrl_click_toggles() {
        let v = setup();
        let paths: Vec<&Path> = v.iter().map(|x| x.as_path()).collect();
        let mut sel: HashSet<PathBuf> = [p("/a")].into_iter().collect();
        let mut anchor = Some(p("/a"));
        click_select(&mut sel, &mut anchor, &paths, 3, ClickKind::Toggle);
        assert!(sel.contains(&p("/a")) && sel.contains(&p("/d")));
        click_select(&mut sel, &mut anchor, &paths, 0, ClickKind::Toggle);
        assert_eq!(sel, [p("/d")].into_iter().collect());
        assert_eq!(anchor, Some(p("/a")));
    }

    #[test]
    fn shift_click_ranges_from_anchor_both_directions() {
        let v = setup();
        let paths: Vec<&Path> = v.iter().map(|x| x.as_path()).collect();
        let mut sel = HashSet::new();
        let mut anchor = Some(p("/c"));
        click_select(&mut sel, &mut anchor, &paths, 4, ClickKind::Range);
        assert_eq!(sel, [p("/c"), p("/d"), p("/e")].into_iter().collect());
        click_select(&mut sel, &mut anchor, &paths, 0, ClickKind::Range);
        assert_eq!(sel, [p("/a"), p("/b"), p("/c")].into_iter().collect());
        assert_eq!(anchor, Some(p("/c")), "anchor stays put on shift-click");
    }

    #[test]
    fn ctrl_shift_click_adds_range() {
        let v = setup();
        let paths: Vec<&Path> = v.iter().map(|x| x.as_path()).collect();
        let mut sel: HashSet<PathBuf> = [p("/e")].into_iter().collect();
        let mut anchor = Some(p("/a"));
        click_select(&mut sel, &mut anchor, &paths, 1, ClickKind::RangeAdd);
        assert_eq!(sel, [p("/a"), p("/b"), p("/e")].into_iter().collect());
    }

    #[test]
    fn shift_click_with_missing_anchor_selects_target() {
        let v = setup();
        let paths: Vec<&Path> = v.iter().map(|x| x.as_path()).collect();
        let mut sel = HashSet::new();
        let mut anchor = Some(p("/filtered-out"));
        click_select(&mut sel, &mut anchor, &paths, 2, ClickKind::Range);
        assert_eq!(sel, [p("/c")].into_iter().collect());
        assert_eq!(anchor, Some(p("/c")));
    }

    #[test]
    fn keyboard_moves() {
        let v = setup();
        let paths: Vec<&Path> = v.iter().map(|x| x.as_path()).collect();
        let mut sel = HashSet::new();
        let mut anchor = None;
        move_select(&mut sel, &mut anchor, &paths, Some(1), 2, false, false);
        assert_eq!(sel, [p("/c")].into_iter().collect());
        // shift extends from anchor (/c)
        move_select(&mut sel, &mut anchor, &paths, Some(2), 4, true, false);
        assert_eq!(sel, [p("/c"), p("/d"), p("/e")].into_iter().collect());
        // ctrl moves cursor only
        move_select(&mut sel, &mut anchor, &paths, Some(4), 0, false, true);
        assert_eq!(sel.len(), 3);
        // shift with no anchor uses the previous cursor
        let mut sel2 = HashSet::new();
        let mut anchor2 = None;
        move_select(&mut sel2, &mut anchor2, &paths, Some(1), 3, true, false);
        assert_eq!(sel2, [p("/b"), p("/c"), p("/d")].into_iter().collect());
        assert_eq!(anchor2, Some(p("/b")));
    }

    #[test]
    fn band_keeps_base_when_additive() {
        let v = setup();
        let paths: Vec<&Path> = v.iter().map(|x| x.as_path()).collect();
        let base: HashSet<PathBuf> = [p("/a")].into_iter().collect();
        let mut sel = HashSet::new();
        band_select(&mut sel, &base, &paths, &[2, 3]);
        assert_eq!(sel, [p("/a"), p("/c"), p("/d")].into_iter().collect());
        band_select(&mut sel, &HashSet::new(), &paths, &[4]);
        assert_eq!(sel, [p("/e")].into_iter().collect());
    }

    #[test]
    fn steps() {
        assert_eq!(step_linear(0, 5, Nav::Up, 3), Some(0));
        assert_eq!(step_linear(4, 5, Nav::Down, 3), Some(4));
        assert_eq!(step_linear(1, 5, Nav::PageDown, 3), Some(4));
        assert_eq!(step_linear(1, 5, Nav::Left, 3), None);
        assert_eq!(step_linear(0, 0, Nav::Down, 3), None);
        // grid 3 cols, 8 items: rows [0,1,2] [3,4,5] [6,7]
        assert_eq!(step_grid(1, 8, 3, 2, Nav::Down), Some(4));
        assert_eq!(step_grid(5, 8, 3, 2, Nav::Down), Some(7));
        assert_eq!(step_grid(7, 8, 3, 2, Nav::Down), Some(7));
        assert_eq!(step_grid(4, 8, 3, 2, Nav::Up), Some(1));
        assert_eq!(step_grid(1, 8, 3, 2, Nav::Up), Some(1));
        // columns: 4 rows per column
        assert_eq!(step_columns(1, 10, 4, Nav::Right), Some(5));
        assert_eq!(step_columns(9, 10, 4, Nav::Right), Some(9));
        assert_eq!(step_columns(5, 10, 4, Nav::Left), Some(1));
        assert_eq!(step_columns(5, 10, 4, Nav::PageDown), Some(7));
    }

    #[test]
    fn drop_rules() {
        let src = vec![p("/x/a"), p("/x/b")];
        assert!(!can_drop(&src, Path::new("/x")), "same parent");
        assert!(!can_drop(&src, Path::new("/x/a")), "onto itself");
        assert!(
            !can_drop(&src, Path::new("/x/a/sub")),
            "into own descendant"
        );
        assert!(can_drop(&src, Path::new("/y")));
        assert!(can_drop(&src, Path::new("/x/c")));
        assert!(!can_drop(&[], Path::new("/y")));
    }

    #[test]
    fn drop_ops() {
        let ctrl = Modifiers {
            ctrl: true,
            command: true,
            ..Default::default()
        };
        let ask = DropChoice::Ask;
        assert_eq!(DropOp::chosen(&Modifiers::NONE, ask), None);
        assert_eq!(
            DropOp::chosen(&Modifiers::NONE, DropChoice::Move),
            Some(DropOp::Move)
        );
        assert_eq!(
            DropOp::chosen(&Modifiers::NONE, DropChoice::Copy),
            Some(DropOp::Copy)
        );
        assert_eq!(
            DropOp::chosen(&Modifiers::SHIFT, DropChoice::Copy),
            Some(DropOp::Move)
        );
        assert_eq!(DropOp::chosen(&ctrl, DropChoice::Move), Some(DropOp::Copy));
        assert_eq!(
            DropOp::chosen(
                &Modifiers {
                    shift: true,
                    ..ctrl
                },
                ask
            ),
            Some(DropOp::Link)
        );
        assert_eq!(DropOp::chosen(&Modifiers::ALT, ask), Some(DropOp::Link));
    }
}
