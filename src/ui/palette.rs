//! Command palette (design doc 6.9): fuzzy search over command labels, descriptions, and
//! categories and key bindings; shows the shortcut, favorites first (star toggle), disabled
//! commands greyed with the reason. Enter runs; Escape closes.
//!
//! This module also hosts the shared "searchable popup" look and keyboard model used by GoTo,
//! the palette and the list dialogs: a frame centered near the top of the window, an
//! auto-focused search box, a list with Up/Down/PageUp/PageDown/Home/End (wrapping) navigation,
//! Enter to accept, Escape to close, hover highlight, click to accept and a "No matches" row.

use crate::commands::CommandId;
use crate::fs::search::Fuzzy;
use crate::ui::{Shared, Theme, tips::Tip};
use crate::workspace::Workspace;
use egui::accesskit::Role;
use egui::text::{CCursor, CCursorRange, LayoutJob, TextFormat, TextWrapping};
use egui::{
    Align2, Color32, Event, FontId, Id, Key, Modifiers, Rect, Response, Sense, Stroke, Ui,
    WidgetInfo, WidgetType, vec2,
};
use egui_phosphor::regular as ph;

// =====================================================================================
// Shared popup helpers
// =====================================================================================

/// Default width of searchable popups (clamped to the window).
pub const POPUP_WIDTH: f32 = 640.0;
/// Rows moved by PageUp/PageDown.
pub const PAGE_ROWS: usize = 8;

/// Show a palette-style modal: centered horizontally near the top of the window, theme popup
/// fill, subtle shadow, light backdrop. Returns the closure result and whether the backdrop
/// (outside the popup) was clicked.
pub fn popup_shell<R>(
    ctx: &egui::Context,
    id: Id,
    theme: &Theme,
    width: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> (R, bool) {
    let screen = ctx.content_rect();
    let width = width.min(screen.width() - 32.0).max(200.0);
    let top = (screen.height() * 0.08).clamp(24.0, 72.0);
    let area = egui::Modal::default_area(id).anchor(Align2::CENTER_TOP, vec2(0.0, top));
    let resp = egui::Modal::new(id)
        .area(area)
        .backdrop_color(Color32::from_black_alpha(if theme.dark { 60 } else { 28 }))
        .frame(popup_frame(theme))
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.style_mut().interaction.selectable_labels = false;
            add(ui)
        });
    let outside = resp.backdrop_response.clicked();
    (resp.inner, outside)
}

/// Centered modal dialog (Confirm/Prompt/Properties…), same styling as the popups.
pub fn dialog_shell<R>(
    ctx: &egui::Context,
    id: Id,
    theme: &Theme,
    width: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> (R, bool) {
    let screen = ctx.content_rect();
    let width = width.min(screen.width() - 32.0).max(200.0);
    let resp = egui::Modal::new(id)
        .backdrop_color(Color32::from_black_alpha(if theme.dark { 80 } else { 40 }))
        .frame(popup_frame(theme).inner_margin(egui::Margin::same(14)))
        .show(ctx, |ui| {
            ui.set_width(width);
            ui.style_mut().interaction.selectable_labels = false;
            add(ui)
        });
    let outside = resp.backdrop_response.clicked();
    (resp.inner, outside)
}

/// Was this button of a question clicked, and not by the second half of a double click or by a
/// held key? Those would answer the next question unread, which comes up in the same place.
pub fn answered(button: &egui::Response) -> bool {
    let again = button.double_clicked() || button.triple_clicked();
    let held = |e: &Event| matches!(e, Event::Key { repeat: true, .. });
    button.clicked() && !again && !button.ctx.input(|i| i.events.iter().any(held))
}

/// Scrolls to this when the keyboard comes here. (If an arrow key led here, egui takes it for having been here before, so
/// `gained_focus` alone isn't enough.)
pub fn follow_keyboard(row: &egui::Response) {
    if row.has_focus() {
        let last = Id::new("the last one that had the keyboard");
        let before = row.ctx.data_mut(|d| {
            let last = d.get_temp_mut_or(last, Id::NULL);
            std::mem::replace(last, row.id)
        });
        if row.gained_focus() || before != row.id {
            row.scroll_to_me(None);
        }
    }
}

/// How high a list in a dialog can be, so that all of the dialog stays in the window. What is around the list depends on
/// the font. It was measured in the pass before.
pub struct ListRoom {
    around: Id,
    pub height: f32,
}

impl ListRoom {
    pub fn new(ctx: &egui::Context, dialog: Id) -> Self {
        let around = dialog.with("around the list");
        let taken = ctx.data(|d| d.get_temp(around)).unwrap_or(150.0);
        // (the edge of the dialog, and some of what is behind it)
        let height = (ctx.content_rect().height() - 80.0 - taken).max(80.0);
        Self { around, height }
    }

    /// At the end: `ui` has all of the dialog in it, and the list is this high.
    pub fn measure(self, ui: &Ui, list: f32) {
        let taken = ui.min_rect().height() - list;
        let before = ui.data(|d| d.get_temp::<f32>(self.around));
        // (the layout rounds, so it can differ by less from one pass to the next)
        if before.is_none_or(|before| (before - taken).abs() > 0.1) {
            ui.data_mut(|d| d.insert_temp(self.around, taken));
            ui.ctx().request_repaint();
        }
    }
}

/// Frame used by every popup.
pub fn popup_frame(theme: &Theme) -> egui::Frame {
    egui::Frame::new()
        .fill(theme.popup)
        .stroke(theme.rim())
        .corner_radius(theme.dialog_radius)
        .inner_margin(egui::Margin::same(6))
        .shadow(egui::Shadow {
            offset: [0, 6],
            blur: 24,
            spread: 0,
            color: Color32::from_black_alpha(match theme.dark {
                _ if theme.parts.is_some() => 36,
                true => 110,
                false => 50,
            }),
        })
}

/// Remove every press of `key` from this frame's events; returns the modifiers of each press
/// (key repeats included). Consumed keys never reach text edits or the panels.
pub fn take_key(ctx: &egui::Context, key: Key) -> Vec<Modifiers> {
    ctx.input_mut(|i| {
        let mut out = Vec::new();
        i.events.retain(|e| match e {
            Event::Key {
                key: k,
                pressed,
                modifiers,
                ..
            } if *k == key => {
                if *pressed {
                    out.push(*modifiers);
                }
                false
            }
            _ => true,
        });
        out
    })
}

/// The same, but whether it was pressed just now: not if it is only still held.
pub fn take_press(ctx: &egui::Context, key: Key) -> bool {
    let is_new = |e: &Event| matches!(e, Event::Key { key: k, pressed: true, repeat: false, .. } if *k == key);
    let pressed = ctx.input(|i| i.events.iter().any(is_new));
    take_key(ctx, key);
    pressed
}

/// Remove presses of `key` with exactly these modifiers (ctrl and command are treated alike).
pub fn take_chord(ctx: &egui::Context, ctrl: bool, shift: bool, alt: bool, key: Key) -> bool {
    ctx.input_mut(|i| {
        let mut hit = false;
        i.events.retain(|e| match e {
            Event::Key {
                key: k,
                pressed,
                modifiers,
                ..
            } if *k == key
                && (modifiers.ctrl || modifiers.command) == ctrl
                && modifiers.shift == shift
                && modifiers.alt == alt =>
            {
                hit |= *pressed;
                false
            }
            _ => true,
        });
        hit
    })
}

/// Keyboard result of [`list_keys`].
#[derive(Clone, Copy, Debug, Default)]
pub struct ListKeys {
    /// Enter was pressed (with these modifiers).
    pub accept: Option<Modifiers>,
    /// Tab was pressed (no modifiers).
    pub tab: bool,
    pub escape: bool,
    /// A key for the highlighted row was used (scroll it into view). It can still be the same one, such as the only one.
    pub moved: bool,
}

/// Shared list keyboard model: Up/Down (wrap), PageUp/PageDown, Home/End move `selected`;
/// Enter/Tab/Escape are reported. All of these keys are consumed.
pub fn list_keys(ctx: &egui::Context, selected: &mut usize, len: usize) -> ListKeys {
    let mut out = ListKeys::default();
    for _ in take_key(ctx, Key::ArrowUp) {
        out.moved = true;
        if len > 0 {
            *selected = if *selected == 0 || *selected >= len {
                len - 1
            } else {
                *selected - 1
            };
        }
    }
    for _ in take_key(ctx, Key::ArrowDown) {
        out.moved = true;
        if len > 0 {
            *selected = if *selected + 1 >= len {
                0
            } else {
                *selected + 1
            };
        }
    }
    for _ in take_key(ctx, Key::PageUp) {
        out.moved = true;
        *selected = selected.saturating_sub(PAGE_ROWS);
    }
    for _ in take_key(ctx, Key::PageDown) {
        out.moved = true;
        if len > 0 {
            *selected = (*selected + PAGE_ROWS).min(len - 1);
        }
    }
    if !take_key(ctx, Key::Home).is_empty() {
        out.moved = true;
        *selected = 0;
    }
    if !take_key(ctx, Key::End).is_empty() {
        out.moved = true;
        if len > 0 {
            *selected = len - 1;
        }
    }
    if len > 0 && *selected >= len {
        *selected = len - 1;
    }
    if out.moved {
        let pass = ctx.cumulative_pass_nr();
        ctx.data_mut(|data| data.insert_temp(Id::new(MOVED), pass));
    }
    out.accept = take_key(ctx, Key::Enter).into_iter().next();
    out.tab = take_key(ctx, Key::Tab).into_iter().any(|m| !m.any());
    out.escape = !take_key(ctx, Key::Escape).is_empty();
    out
}

/// Focus the edit with `id` and put the text cursor at the end of `text` (or select
/// everything). Call before the `TextEdit` is shown: egui collapses the selection of edits
/// that do not have focus.
pub fn set_text_cursor(ctx: &egui::Context, id: Id, text: &str, select_all: bool) {
    ctx.memory_mut(|m| m.request_focus(id));
    let end = text.chars().count();
    let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();
    let start = if select_all { 0 } else { end };
    state.cursor.set_char_range(Some(CCursorRange::two(
        CCursor::new(start),
        CCursor::new(end),
    )));
    egui::TextEdit::store_state(ctx, id, state);
}

/// The search box at the top of a popup: magnifier icon + frameless single-line edit that
/// keeps keyboard focus (Tab/arrows/Escape are handled by the popup, not by egui focus).
pub fn search_field(
    ui: &mut Ui,
    theme: &Theme,
    id: Id,
    text: &mut String,
    hint: &str,
    focus: bool,
) -> Response {
    search_field_with_icon(ui, theme, id, text, hint, focus, ph::MAGNIFYING_GLASS)
}

pub fn search_field_with_icon(
    ui: &mut Ui,
    theme: &Theme,
    id: Id,
    text: &mut String,
    hint: &str,
    focus: bool,
    icon: &str,
) -> Response {
    if focus {
        set_text_cursor(ui.ctx(), id, text, false);
        let opened = Opened {
            frame: ui.ctx().cumulative_frame_nr(),
            pass: ui.ctx().cumulative_pass_nr(),
            text: text.clone(),
        };
        ui.data_mut(|data| data.insert_temp(id.with(OPENED), opened));
    }
    let field = if let Some(parts) = &theme.parts {
        let typing = focus || ui.memory(|m| m.has_focus(id));
        egui::Frame::new()
            .fill(parts.field.flat)
            .stroke(if typing {
                ui.visuals().selection.stroke
            } else {
                parts.field.border
            })
            .corner_radius(theme.corner_radius)
            .inner_margin(egui::Margin::symmetric(4, 0))
    } else {
        egui::Frame::NONE
    };
    let row = |ui: &mut Ui| {
        ui.horizontal(|ui| {
            ui.add_space(4.0);
            ui.label(egui::RichText::new(icon).color(theme.text_dim).size(15.0));
            egui::TextEdit::singleline(text)
                .id(id)
                .hint_text(hint)
                .frame(egui::Frame::NONE)
                .desired_width(f32::INFINITY)
                .return_key(None)
                .event_filter(egui::EventFilter {
                    tab: true,
                    horizontal_arrows: true,
                    vertical_arrows: true,
                    escape: true,
                })
                .margin(vec2(4.0, 6.0))
                .show(ui)
                .response
                .response
                .named(hint.split('…').next().unwrap_or_default())
        })
        .inner
    };
    let resp = field.show(ui, row).inner;
    let opened = ui.data(|data| data.get_temp::<Opened>(id.with(OPENED)));
    let now = ui.ctx().cumulative_frame_nr();
    if opened
        .as_ref()
        .is_some_and(|opened| now <= opened.frame + 1)
    {
        // (egui only keeps the arrow keys for a field that had the keyboard before; they would lead to the file below it)
        ui.memory_mut(|memory| memory.move_focus(egui::FocusDirection::None));
    }
    if opened.is_some_and(|opened| opened.text != *text) {
        ui.data_mut(|data| data.remove::<Opened>(id.with(OPENED)));
    }
    let is_said = || ui.ctx().accesskit_node_builder(resp.id, |_| ()).is_some();
    if resp.changed() && is_said() {
        // (the rows below are still those for the text before, and screen readers would say one of them)
        ui.ctx().request_discard("other rows below the field");
    }
    if focus || ui.ctx().memory(|m| m.focused().is_none()) {
        resp.request_focus();
    }
    ui.add_space(2.0);
    let r = ui.available_rect_before_wrap();
    if theme.parts.is_none() {
        ui.painter()
            .hline(r.x_range(), r.top(), Stroke::new(1.0, theme.separator));
    }
    ui.add_space(4.0);
    resp
}

/// Keep keyboard focus in a popup's search box (list popups have no other text input, so
/// clicking a button or checkbox inside them must not leave the keyboard model dead).
pub fn keep_focus(resp: &Response) {
    if !resp.has_focus() {
        resp.request_focus();
    }
}

/// (text, dim text) colors for a row in the given state.
pub fn row_colors(theme: &Theme, selected: bool) -> (Color32, Color32) {
    if selected {
        (
            theme.selection_text,
            theme.selection_text.gamma_multiply(0.75),
        )
    } else {
        (theme.text, theme.text_dim)
    }
}

/// Allocate one full-width list row, paint its highlight (selected / hovered) and scroll it into
/// view when `scroll` is set. The caller paints the contents inside the returned rect. The `name`
/// is for screen readers, and so is the `key` of what the row is for: they only notice that there
/// is another row now if it has another id. (That has the place in the list in it, too, so two rows can have one key.)
pub fn list_row(
    ui: &mut Ui,
    theme: &Theme,
    (key, name): (impl std::hash::Hash + std::fmt::Debug, &str),
    selected: bool,
    height: f32,
    scroll: bool,
) -> (Response, Rect) {
    let w = ui.available_width();
    let row = |ui: &mut Ui| ui.allocate_exact_size(vec2(w, height), Sense::click());
    let (rect, resp) = ui.push_id(key, row).inner;
    resp.widget_info(|| WidgetInfo::labeled(WidgetType::SelectableLabel, true, name));
    ui.ctx().accesskit_node_builder(resp.id, |node| {
        node.set_role(Role::ListBoxOption);
        node.set_selected(selected);
    });
    if ui.is_rect_visible(rect) {
        let bg = if selected {
            theme.selection
        } else if resp.hovered() {
            theme.hover
        } else {
            Color32::TRANSPARENT
        };
        if bg != Color32::TRANSPARENT {
            ui.painter().rect_filled(rect, theme.corner_radius, bg);
        }
    }
    if scroll && selected {
        resp.scroll_to_me(None);
    }
    if selected {
        say_row(ui, &resp, scroll);
    }
    (resp, rect)
}

/// What is kept for a field above a list from when it gets the keyboard until the keys are used or its text changes.
const OPENED: &str = "opened";
/// When that was, and the text then.
#[derive(Clone)]
struct Opened {
    frame: u64,
    pass: u64,
    text: String,
}
/// The pass in which the keys were last used for the rows of a list.
const MOVED: &str = "moved in a list";

/// Tells screen readers which row the keys are at, as the keyboard stays in the field above the list. They say the name
/// of the field first, so this waits until the keys have `moved` to another row, or the text is another one. The rows for
/// that can come later.
fn say_row(ui: &Ui, row: &Response, moved: bool) {
    let Some(field) = ui.memory(|memory| memory.focused()) else {
        return;
    };
    let key = field.with(OPENED);
    if let Some(opened) = ui.data(|data| data.get_temp::<Opened>(key)) {
        // (a list that opens scrolls, too, and a key can already come in that frame)
        let keys = ui.data(|data| data.get_temp::<u64>(Id::new(MOVED)));
        let moved = moved || keys.is_some_and(|pass| pass >= opened.pass);
        if !moved || opened.frame == ui.ctx().cumulative_frame_nr() {
            return;
        }
        ui.data_mut(|data| data.remove::<Opened>(key));
    }
    let at = row.id.accesskit_id();
    ui.ctx()
        .accesskit_node_builder(field, |node| node.set_active_descendant(at));
}

/// Takes back what `say_row` has said in this frame, for a row that Enter wouldn't open.
pub fn unsay_row(ui: &Ui) {
    if let Some(field) = ui.memory(|memory| memory.focused()) {
        ui.ctx()
            .accesskit_node_builder(field, |node| node.clear_active_descendant());
    }
}

/// Dim section header ("Bookmarks", "Places"…) inside a list.
pub fn section_header(ui: &mut Ui, theme: &Theme, label: &str, icon: &str) {
    ui.add_space(2.0);
    ui.horizontal(|ui| {
        ui.add_space(6.0);
        ui.label(egui::RichText::new(icon).small().color(theme.text_dim));
        ui.label(
            egui::RichText::new(label)
                .small()
                .strong()
                .color(theme.text_dim),
        );
    });
}

/// "No matches" row shown when a filter yields nothing.
pub fn no_matches_row(ui: &mut Ui, theme: &Theme, text: &str) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 28.0), Sense::hover());
    ui.painter().text(
        rect.left_center() + vec2(10.0, 0.0),
        Align2::LEFT_CENTER,
        text,
        egui::TextStyle::Body.resolve(ui.style()),
        theme.text_dim,
    );
}

/// Footer with key hints ("Up Down to navigate · Enter to open · …").
pub fn key_hints(ui: &mut Ui, theme: &Theme, hints: &[(&str, &str)]) {
    ui.add_space(2.0);
    let r = ui.available_rect_before_wrap();
    ui.painter()
        .hline(r.x_range(), r.top(), Stroke::new(1.0, theme.separator));
    ui.add_space(4.0);
    ui.horizontal_wrapped(|ui| {
        ui.spacing_mut().item_spacing.x = 4.0;
        ui.add_space(4.0);
        for (keys, what) in hints {
            for k in keys.split(' ') {
                chip(ui, theme, k);
            }
            ui.label(egui::RichText::new(*what).small().color(theme.text_dim));
            ui.add_space(8.0);
        }
    });
}

/// A small keyboard-key chip widget.
pub fn chip(ui: &mut Ui, theme: &Theme, text: &str) -> Response {
    egui::Frame::new()
        .stroke(Stroke::new(1.0, theme.separator))
        .fill(theme.surface)
        .corner_radius(theme.round(3.0))
        .inner_margin(egui::Margin::symmetric(4, 0))
        .show(ui, |ui| {
            ui.label(egui::RichText::new(text).small().color(theme.text_dim))
        })
        .response
}

/// How wide [`paint_chip`] makes this.
pub fn chip_width(ui: &Ui, text: &str) -> f32 {
    let font = egui::TextStyle::Small.resolve(ui.style());
    let text = ui
        .painter()
        .layout_no_wrap(text.into(), font, Color32::WHITE);
    text.size().x + 8.0
}

/// Paint a key chip right-aligned at `right` (x), vertically centered at `cy`. Returns its left x.
pub fn paint_chip(ui: &Ui, theme: &Theme, right: f32, cy: f32, text: &str, color: Color32) -> f32 {
    let font = egui::TextStyle::Small.resolve(ui.style());
    let galley = ui.painter().layout_no_wrap(text.to_string(), font, color);
    let size = galley.size() + vec2(8.0, 2.0);
    let rect = Rect::from_min_size(egui::pos2(right - size.x, cy - size.y / 2.0), size);
    ui.painter().rect(
        rect,
        theme.round(3.0),
        theme.surface,
        Stroke::new(1.0, theme.separator),
        egui::StrokeKind::Inside,
    );
    ui.painter()
        .galley(rect.min + vec2(4.0, 1.0), galley, color);
    rect.left()
}

/// Build a single-line layout job with the chars at `indices` (char indices) highlighted.
pub fn highlight_job(
    text: &str,
    indices: &[usize],
    font: FontId,
    color: Color32,
    hl: Color32,
) -> LayoutJob {
    let mut job = LayoutJob::default();
    let normal = TextFormat {
        font_id: font.clone(),
        color,
        ..Default::default()
    };
    let strong = TextFormat {
        font_id: font,
        color: hl,
        underline: Stroke::new(1.0, hl),
        ..Default::default()
    };
    if indices.is_empty() {
        job.append(text, 0.0, normal);
        return job;
    }
    let mut run = String::new();
    let mut run_hl = false;
    for (ci, ch) in text.chars().enumerate() {
        let h = indices.contains(&ci);
        if h != run_hl && !run.is_empty() {
            job.append(
                &run,
                0.0,
                if run_hl {
                    strong.clone()
                } else {
                    normal.clone()
                },
            );
            run.clear();
        }
        run_hl = h;
        run.push(ch);
    }
    if !run.is_empty() {
        job.append(&run, 0.0, if run_hl { strong } else { normal });
    }
    job
}

/// Plain single-line job.
pub fn plain_job(text: &str, font: FontId, color: Color32) -> LayoutJob {
    LayoutJob::simple_singleline(text.to_string(), font, color)
}

/// Paint `job` in the list row `row`, truncated to `max_width` with its left-top at `pos`. Returns the painted rect.
fn paint_job(ui: &Ui, row: &Response, pos: egui::Pos2, mut job: LayoutJob, max_width: f32) -> Rect {
    job.wrap = TextWrapping::truncate_at_width(max_width.max(8.0));
    let galley = ui.painter().layout_job(job);
    let r = Rect::from_min_size(pos, galley.size());
    row.tip_if_cut(r, &galley);
    ui.painter().galley(pos, galley, Color32::PLACEHOLDER);
    r
}

/// Paint `job` in the list row `row`, vertically centered in `rect` starting at `x`.
pub fn paint_job_centered(
    ui: &Ui,
    row: &Response,
    rect: Rect,
    x: f32,
    mut job: LayoutJob,
    max_width: f32,
) -> Rect {
    job.wrap = TextWrapping::truncate_at_width(max_width.max(8.0));
    let galley = ui.painter().layout_job(job);
    let pos = egui::pos2(x, rect.center().y - galley.size().y / 2.0);
    let r = Rect::from_min_size(pos, galley.size());
    row.tip_if_cut(r.with_min_y(rect.top()).with_max_y(rect.bottom()), &galley);
    ui.painter().galley(pos, galley, Color32::PLACEHOLDER);
    r
}

/// Score `pattern` against several haystacks; returns the best score and the highlight
/// indices for haystack 0 (if it matched).
pub fn best_score(
    fz: &mut Fuzzy,
    pattern: &str,
    primary: &str,
    others: &[&str],
) -> Option<(u32, Vec<usize>)> {
    let main = fz.indices(pattern, primary);
    let mut best = main.as_ref().map(|(s, _)| s.saturating_add(1)).unwrap_or(0);
    let mut any = main.is_some();
    for o in others {
        if let Some(s) = fz.score(pattern, o) {
            any = true;
            best = best.max(s);
        }
    }
    any.then(|| (best, main.map(|(_, i)| i).unwrap_or_default()))
}

/// Scroll area used for popup lists.
pub fn list_area<R>(
    ui: &mut Ui,
    id_salt: &str,
    max_height: f32,
    add: impl FnOnce(&mut Ui) -> R,
) -> R {
    egui::ScrollArea::vertical()
        .id_salt(id_salt)
        .max_height(max_height)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 1.0;
            add(ui)
        })
        .inner
}

/// Reasonable maximum list height for a popup.
pub fn max_list_height(ctx: &egui::Context) -> f32 {
    (ctx.content_rect().height() * 0.6).clamp(160.0, 520.0)
}

// =====================================================================================
// Command palette
// =====================================================================================

pub struct PaletteState {
    pub text: String,
    pub selected: usize,
    pub just_opened: bool,
    /// Set when the user toggled a favorite star: the new full favorites list. The app should
    /// copy it into `cfg.favorite_commands` (and mark the config dirty) and reset this to `None`.
    pub favorites_changed: Option<Vec<CommandId>>,
    /// Scroll the highlighted row into view next frame.
    scroll: bool,
    fuzzy: Fuzzy,
}

impl Default for PaletteState {
    fn default() -> Self {
        PaletteState {
            text: String::new(),
            selected: 0,
            just_opened: true,
            favorites_changed: None,
            scroll: true,
            fuzzy: Fuzzy::default(),
        }
    }
}

/// Session-wide most-recently-run commands (kept in egui memory so it survives reopening).
fn mru_id() -> Id {
    Id::new("filespace_palette_mru")
}

pub fn recent_commands(ctx: &egui::Context) -> Vec<CommandId> {
    ctx.data(|d| d.get_temp::<Vec<CommandId>>(mru_id()))
        .unwrap_or_default()
}

pub fn push_recent_command(ctx: &egui::Context, id: CommandId) {
    ctx.data_mut(|d| {
        let v = d.get_temp_mut_or_default::<Vec<CommandId>>(mru_id());
        v.retain(|c| *c != id);
        v.insert(0, id);
        v.truncate(8);
    });
}

struct PalRow {
    id: CommandId,
    hl: Vec<usize>,
    fav: bool,
    recent: bool,
}

fn palette_rows(
    state: &mut PaletteState,
    cfg: &crate::config::Config,
    favs: &[CommandId],
    recent: &[CommandId],
) -> Vec<PalRow> {
    let q = state.text.trim();
    if q.is_empty() {
        let mut rows: Vec<PalRow> = Vec::new();
        for &id in favs {
            rows.push(PalRow {
                id,
                hl: vec![],
                fav: true,
                recent: false,
            });
        }
        for &id in recent.iter().filter(|c| !favs.contains(c)).take(5) {
            rows.push(PalRow {
                id,
                hl: vec![],
                fav: false,
                recent: true,
            });
        }
        for &id in CommandId::ALL {
            if !rows.iter().any(|r| r.id == id) {
                rows.push(PalRow {
                    id,
                    hl: vec![],
                    fav: false,
                    recent: false,
                });
            }
        }
        return rows;
    }
    let mut scored: Vec<(u32, PalRow)> = Vec::new();
    for &id in CommandId::ALL {
        let keys = cfg.keymap.working_keys(id).join(" ");
        let cat_label = format!("{} {}", id.category(), id.label());
        let label = state.fuzzy.indices(q, id.label());
        let mut best = label
            .as_ref()
            .map(|(s, _)| s.saturating_mul(2).saturating_add(10))
            .unwrap_or(0);
        let mut any = label.is_some();
        for (hay, weight) in [
            (cat_label.as_str(), 1u32),
            (keys.as_str(), 2),
            (id.description(), 1),
        ] {
            if hay.is_empty() {
                continue;
            }
            if let Some(s) = state.fuzzy.score(q, hay) {
                any = true;
                best = best.max(s.saturating_mul(weight) / 2 + if weight == 2 { 5 } else { 0 });
            }
        }
        if any {
            let fav = favs.contains(&id);
            if fav {
                best = best.saturating_add(8);
            }
            let hl = label.map(|(_, i)| i).unwrap_or_default();
            scored.push((
                best,
                PalRow {
                    id,
                    hl,
                    fav,
                    recent: recent.contains(&id),
                },
            ));
        }
    }
    scored.sort_by(|a, b| b.0.cmp(&a.0).then(a.1.id.label().cmp(b.1.id.label())));
    scored.into_iter().map(|(_, r)| r).collect()
}

#[allow(dead_code)] // consumed by the optional GPUI binary
pub(crate) fn native_commands(
    text: &str,
    cfg: &crate::config::Config,
    ctx: &egui::Context,
) -> Vec<CommandId> {
    let mut state = PaletteState {
        text: text.to_owned(),
        ..Default::default()
    };
    palette_rows(
        &mut state,
        cfg,
        &cfg.favorite_commands,
        &recent_commands(ctx),
    )
    .into_iter()
    .map(|row| row.id)
    .collect()
}

pub fn show(
    ctx: &egui::Context,
    state: &mut PaletteState,
    sh: &mut Shared,
    ws: &Workspace,
) -> bool {
    let media_reason = super::convert::disabled(ws.tab());
    let theme = sh.theme.clone();
    let favs: Vec<CommandId> = state
        .favorites_changed
        .clone()
        .unwrap_or_else(|| sh.cfg.favorite_commands.clone());
    let recent = recent_commands(ctx);
    let rows = palette_rows(state, sh.cfg, &favs, &recent);

    let keys = list_keys(ctx, &mut state.selected, rows.len());
    if keys.moved {
        state.scroll = true;
    }
    if keys.escape {
        return false;
    }
    // Ctrl+D toggles the favorite star of the highlighted command.
    let mut toggle_fav: Option<CommandId> = None;
    if take_chord(ctx, true, false, false, Key::D) {
        toggle_fav = rows.get(state.selected).map(|r| r.id);
    }
    let mut run: Option<CommandId> = None;
    if keys.accept.is_some() {
        run = rows.get(state.selected).map(|r| r.id);
    }

    let just_opened = std::mem::replace(&mut state.just_opened, false);
    let scroll = std::mem::replace(&mut state.scroll, false);
    let id = Id::new("filespace_palette");
    let ((), outside) = popup_shell(ctx, id, &theme, POPUP_WIDTH, |ui| {
        let r = search_field_with_icon(
            ui,
            &theme,
            id.with("q"),
            &mut state.text,
            "Run a command…",
            just_opened,
            ph::COMMAND,
        );
        keep_focus(&r);
        if r.changed() {
            state.selected = 0;
            state.scroll = true;
        }
        let body = egui::TextStyle::Body.resolve(ui.style());
        let small = egui::TextStyle::Small.resolve(ui.style());
        list_area(ui, "palette_list", max_list_height(ctx), |ui| {
            if rows.is_empty() {
                no_matches_row(ui, &theme, "No matching commands");
                return;
            }
            let mut last_group = "";
            let empty_query = state.text.trim().is_empty();
            for (i, row) in rows.iter().enumerate() {
                if empty_query {
                    let group = if row.fav {
                        "Favorites"
                    } else if row.recent {
                        "Recently Used"
                    } else {
                        "All Commands"
                    };
                    if group != last_group {
                        let icon = match group {
                            "Favorites" => ph::STAR,
                            "Recently Used" => ph::CLOCK_COUNTER_CLOCKWISE,
                            _ => ph::LIST,
                        };
                        section_header(ui, &theme, group, icon);
                        last_group = group;
                    }
                }
                let sel = i == state.selected;
                let (resp, rect) =
                    list_row(ui, &theme, (row.id, row.id.label()), sel, 36.0, scroll);
                let reason = (row.id == CommandId::ConvertMedia)
                    .then_some(media_reason.as_deref())
                    .flatten();
                let about = reason.unwrap_or(row.id.description());
                let resp = resp.described(about);
                let (mut text, dim) = row_colors(&theme, sel);
                if reason.is_some() {
                    text = dim;
                    ui.ctx().accesskit_node_builder(resp.id, |node| {
                        node.set_disabled();
                        node.remove_action(egui::accesskit::Action::Click);
                    });
                }
                let hl = if sel {
                    theme.selection_text
                } else {
                    theme.accent
                };
                let mut right = rect.right() - 8.0;
                // star toggle
                let star_rect = Rect::from_center_size(
                    egui::pos2(right - 9.0, rect.center().y),
                    vec2(18.0, 18.0),
                );
                let star = ui.interact(star_rect, id.with(("star", row.id)), Sense::click());
                if row.fav || sel || resp.hovered() || star.hovered() {
                    let c = if row.fav { theme.warning } else { dim };
                    ui.painter().text(
                        star_rect.center(),
                        Align2::CENTER_CENTER,
                        ph::STAR,
                        small.clone(),
                        c,
                    );
                }
                if star.clicked() {
                    toggle_fav = Some(row.id);
                }
                let (name, tip) = if row.fav {
                    ("Remove from favorites", "Remove from favorites (Ctrl+D)")
                } else {
                    ("Add to favorites", "Add to favorites (Ctrl+D)")
                };
                star.named(name).described(row.id.label()).tip(tip);
                right -= 24.0;
                // shortcut chips
                let keys = sh.cfg.keymap.working_keys(row.id);
                for k in keys.iter().rev() {
                    right = paint_chip(ui, &theme, right, rect.center().y, k, dim) - 4.0;
                }
                // category column
                let x0 = rect.left() + 10.0;
                paint_job_centered(
                    ui,
                    &resp,
                    rect,
                    x0,
                    plain_job(row.id.category(), small.clone(), dim),
                    78.0,
                );
                let x1 = x0 + 86.0;
                let w = (right - x1 - 8.0).max(20.0);
                paint_job(
                    ui,
                    &resp,
                    egui::pos2(x1, rect.top() + 3.0),
                    highlight_job(row.id.label(), &row.hl, body.clone(), text, hl),
                    w,
                );
                paint_job(
                    ui,
                    &resp,
                    egui::pos2(x1, rect.top() + 19.0),
                    plain_job(about, small.clone(), dim),
                    w,
                );
                if resp.clicked() && reason.is_none() {
                    state.selected = i;
                    run = Some(row.id);
                }
            }
        });
        key_hints(
            ui,
            &theme,
            &[
                ("Up Down", "navigate"),
                ("Enter", "run"),
                ("Ctrl+D", "favorite"),
                ("Escape", "dismiss"),
            ],
        );
    });

    if let Some(c) = toggle_fav {
        let mut f = favs.clone();
        if let Some(p) = f.iter().position(|x| *x == c) {
            f.remove(p);
        } else {
            f.push(c);
        }
        state.favorites_changed = Some(f);
    }
    if let Some(c) = run
        && (c != CommandId::ConvertMedia || media_reason.is_none())
    {
        push_recent_command(ctx, c);
        sh.run(c);
        return false;
    }
    !outside
}

/// Headless smoke tests: drive the popups through real egui frames with synthetic input.
#[cfg(test)]
pub(super) mod smoke {
    use crate::commands::{Action, CommandId};
    use crate::config::{Config, UserData};
    use crate::fs::clipboard::FileClipboard;
    use crate::fs::dirload::DirService;
    use crate::fs::ops::SelectedSources;
    use crate::ui::{
        Popup, Shared, Theme, assets::AssetCache, batch_rename, dialogs, goto, options, palette,
    };
    use crate::workspace::{Destination, Workspace};
    use egui::{Event, Key, Modifiers};
    use std::path::PathBuf;

    pub(in crate::ui) struct Env {
        pub(in crate::ui) ctx: egui::Context,
        /// The name of the row that screen readers were told about, if `ctx` has accessibility on.
        pub(in crate::ui) said: Option<String>,
        pub(in crate::ui) cfg: Config,
        pub(in crate::ui) user: UserData,
        theme: Theme,
        dirs: DirService,
        clip: FileClipboard,
        assets: AssetCache,
        pub(in crate::ui) actions: Vec<Action>,
        pub(in crate::ui) open_popup: Option<Popup>,
        ws: Workspace,
        places: Vec<(String, PathBuf)>,
        pub(in crate::ui) screen: egui::Vec2,
    }

    impl Env {
        pub(in crate::ui) fn new(dir: &std::path::Path) -> Env {
            let ctx = egui::Context::default();
            crate::ui::install_fonts(&ctx);
            Env {
                dirs: DirService::new(ctx.clone()),
                assets: AssetCache::new(ctx.clone(), 16),
                ctx,
                said: None,
                cfg: Config::default(),
                user: UserData::default(),
                theme: Theme::filespace_dark(),
                clip: FileClipboard::default(),
                actions: Vec::new(),
                open_popup: None,
                ws: Workspace::new(dir.to_path_buf(), Default::default()),
                places: vec![("Home".into(), dir.to_path_buf())],
                screen: egui::vec2(1280.0, 800.0),
            }
        }

        /// With text of this size.
        pub(in crate::ui) fn use_font(&mut self, size: f32) {
            self.cfg.ui_font_size = size;
            self.cfg.ui_font_follow_system = false;
            self.theme = crate::ui::theme::apply(&self.ctx, &self.cfg, &Default::default());
        }

        /// Run one frame with `events`; `f` gets a Shared and the workspace.
        pub(in crate::ui) fn frame<R>(
            &mut self,
            events: Vec<Event>,
            mut f: impl FnMut(&egui::Context, &mut Shared, &Workspace) -> R,
        ) -> R {
            let input = egui::RawInput {
                screen_rect: Some(egui::Rect::from_min_size(egui::Pos2::ZERO, self.screen)),
                events,
                ..Default::default()
            };
            let mut out = None;
            let Env {
                ctx,
                said,
                cfg,
                user,
                theme,
                dirs,
                clip,
                assets,
                actions,
                open_popup,
                ws,
                places,
                screen: _,
            } = self;
            let c = ctx.clone();
            let mut output = c.run_ui(input, |ui| {
                let mut sh = Shared {
                    cfg,
                    user,
                    theme,
                    dirs,
                    clipboard: clip,
                    templates: &[],
                    mounts: &[],
                    places,
                    assets,
                    actions,
                    open_popup,
                    focused_panel: ws.focused,
                };
                out = Some(f(ui.ctx(), &mut sh, ws));
            });
            *said = output
                .platform_output
                .accesskit_update
                .take()
                .and_then(|tree| {
                    let node = |at| tree.nodes.iter().find(|(id, _)| *id == at).map(|(_, n)| n);
                    let row = node(node(tree.focus)?.active_descendant()?)?;
                    row.label().map(str::to_owned)
                });
            output.drop_without_applying_deltas();
            out.unwrap()
        }
    }

    fn key(k: Key, m: Modifiers) -> Event {
        Event::Key {
            key: k,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: m,
        }
    }
    fn text(s: &str) -> Event {
        Event::Text(s.into())
    }

    /// The rows for a text can come some frames after it, and then none of the keys has moved to them.
    #[test]
    fn a_row_that_comes_late_is_said() {
        let ctx = egui::Context::default();
        ctx.enable_accesskit();
        let (theme, field) = (Theme::filespace_dark(), egui::Id::new("field"));
        let mut typed = String::new();
        let mut said = |events, opens, row: Option<&str>| {
            let input = egui::RawInput {
                events,
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let moved = palette::list_keys(ui.ctx(), &mut 0, row.iter().len()).moved;
                palette::search_field(ui, &theme, field, &mut typed, "Find", opens);
                if let Some(name) = row {
                    palette::list_row(ui, &theme, (name, name), true, 24.0, moved);
                }
            });
            let tree = output.platform_output.accesskit_update.take().unwrap();
            output.drop_without_applying_deltas();
            let node = |at| &tree.nodes.iter().find(|(id, _)| *id == at).unwrap().1;
            let row = node(tree.focus).active_descendant();
            row.map(|row| node(row).label().unwrap().to_owned())
        };
        assert_eq!(said(vec![], true, Some("before")), None);
        assert_eq!(said(vec![], false, Some("before")), None);
        assert_eq!(said(vec![text("x")], false, None), None);
        assert_eq!(said(vec![], false, None), None);
        assert_eq!(said(vec![], false, Some("late")).unwrap(), "late");
        // the only row there is
        assert_eq!(said(vec![], true, Some("only")), None);
        assert_eq!(said(vec![], false, Some("only")), None);
        let down = vec![key(Key::ArrowDown, Modifiers::NONE)];
        assert_eq!(said(down, false, Some("only")).unwrap(), "only");
    }

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("filespace-smoke-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("Alpha/inner")).unwrap();
        std::fs::write(d.join("beta.txt"), "x").unwrap();
        d
    }

    #[test]
    fn palette_runs_command() {
        let d = tmp("pal");
        let mut env = Env::new(&d);
        let mut st = palette::PaletteState::default();
        assert!(env.frame(vec![], |c, sh, ws| palette::show(c, &mut st, sh, ws)));
        assert!(
            env.frame(vec![text("reopen closed")], |c, sh, ws| palette::show(
                c, &mut st, sh, ws
            ))
        );
        assert_eq!(st.text, "reopen closed");
        // Ctrl+D stars the highlighted command
        assert!(env.frame(vec![key(Key::D, Modifiers::CTRL)], |c, sh, ws| {
            palette::show(c, &mut st, sh, ws)
        }));
        assert_eq!(st.favorites_changed, Some(vec![CommandId::ReopenClosedTab]));
        let open = env.frame(vec![key(Key::Enter, Modifiers::NONE)], |c, sh, ws| {
            palette::show(c, &mut st, sh, ws)
        });
        assert!(!open);
        assert!(matches!(
            env.actions.as_slice(),
            [Action::Run(CommandId::ReopenClosedTab)]
        ));
        // Escape closes
        let mut st = palette::PaletteState::default();
        assert!(
            !env.frame(vec![key(Key::Escape, Modifiers::NONE)], |c, sh, ws| {
                palette::show(c, &mut st, sh, ws)
            })
        );
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn goto_complete_and_navigate() {
        let d = tmp("goto");
        let mut env = Env::new(&d);
        let mut st = goto::GoToState::new(d.clone());
        env.frame(vec![], |c, sh, ws| goto::show(c, &mut st, sh, ws));
        env.frame(vec![text("alp")], |c, sh, ws| {
            goto::show(c, &mut st, sh, ws)
        });
        env.frame(vec![], |c, sh, ws| goto::show(c, &mut st, sh, ws));
        env.frame(vec![key(Key::Tab, Modifiers::NONE)], |c, sh, ws| {
            goto::show(c, &mut st, sh, ws)
        });
        assert_eq!(st.text, "Alpha/");
        env.frame(vec![], |c, sh, ws| goto::show(c, &mut st, sh, ws));
        // first row is the typed folder itself; Down moves to "inner"; Ctrl+Enter opens a tab
        env.frame(vec![key(Key::ArrowDown, Modifiers::NONE)], |c, sh, ws| {
            goto::show(c, &mut st, sh, ws)
        });
        let open = env.frame(vec![key(Key::Enter, Modifiers::CTRL)], |c, sh, ws| {
            goto::show(c, &mut st, sh, ws)
        });
        assert!(!open);
        match env.actions.as_slice() {
            [
                Action::Navigate {
                    path,
                    dest: Destination::NewTab,
                    ..
                },
            ] => assert_eq!(path, &d.join("Alpha/inner")),
            other => panic!("unexpected {other:?}"),
        }
        // a file reveals
        env.actions.clear();
        let mut st = goto::GoToState::new(d.clone());
        env.frame(vec![], |c, sh, ws| goto::show(c, &mut st, sh, ws));
        env.frame(vec![text("beta.txt")], |c, sh, ws| {
            goto::show(c, &mut st, sh, ws)
        });
        env.frame(vec![], |c, sh, ws| goto::show(c, &mut st, sh, ws));
        assert!(
            !env.frame(vec![key(Key::Enter, Modifiers::NONE)], |c, sh, ws| {
                goto::show(c, &mut st, sh, ws)
            })
        );
        assert!(matches!(
            env.actions.as_slice(),
            [Action::Reveal {
                dest: Destination::CurrentTab,
                ..
            }]
        ));
        // invalid path: inline error, popup stays open
        env.actions.clear();
        let mut st = goto::GoToState::new(d.clone());
        env.frame(vec![], |c, sh, ws| goto::show(c, &mut st, sh, ws));
        env.frame(vec![text("/no/such/filespace/dir/")], |c, sh, ws| {
            goto::show(c, &mut st, sh, ws)
        });
        env.frame(vec![], |c, sh, ws| goto::show(c, &mut st, sh, ws));
        assert!(
            env.frame(vec![key(Key::Enter, Modifiers::NONE)], |c, sh, ws| {
                goto::show(c, &mut st, sh, ws)
            })
        );
        assert!(st.error.is_some());
        assert!(env.actions.is_empty());
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn options_capture_and_conflict() {
        let d = tmp("opt");
        let mut env = Env::new(&d);
        let mut st = options::OptionsState::new(&env.cfg);
        st.category = options::Category::KeyBindings;
        let (keep, c) = env.frame(vec![], |c, sh, _| options::show(c, &mut st, sh));
        assert!(keep && c.is_none());
        st.capturing = Some(CommandId::Quit);
        env.frame(vec![key(Key::T, Modifiers::CTRL)], |c, sh, _| {
            options::show(c, &mut st, sh)
        });
        assert!(st.pending_bind.is_some(), "Ctrl+T conflicts with New Tab");
        st.pending_bind = None;
        st.capturing = Some(CommandId::Quit);
        let (keep, c) = env.frame(
            vec![key(Key::F12, Modifiers::CTRL.plus(Modifiers::ALT))],
            |c, sh, _| options::show(c, &mut st, sh),
        );
        assert!(keep);
        assert!(
            c.unwrap()
                .keymap
                .keys_for(CommandId::Quit)
                .contains(&"Ctrl+Alt+F12".to_string())
        );
        // every category renders
        for cat in options::Category::ALL {
            st.category = cat;
            env.frame(vec![], |c, sh, _| options::show(c, &mut st, sh));
        }
        st.search = "hidden".into();
        env.frame(vec![], |c, sh, _| options::show(c, &mut st, sh));
        let (keep, _) = env.frame(vec![key(Key::Escape, Modifiers::NONE)], |c, sh, _| {
            options::show(c, &mut st, sh)
        });
        assert!(!keep);
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn batch_rename_commit() {
        let d = tmp("br");
        let mut env = Env::new(&d);
        let mut st =
            batch_rename::BatchRenameState::new(vec![d.join("Alpha"), d.join("beta.txt")]).unwrap();
        assert!(env.frame(vec![], |c, sh, _| batch_rename::show(c, &mut st, sh)));
        // nothing changed: Ctrl+Enter keeps the dialog open
        assert!(
            env.frame(vec![key(Key::Enter, Modifiers::CTRL)], |c, sh, _| {
                batch_rename::show(c, &mut st, sh)
            })
        );
        st.steps
            .push(batch_rename::Step::Case(batch_rename::CaseMode::Upper));
        assert!(env.frame(vec![], |c, sh, _| batch_rename::show(c, &mut st, sh)));
        assert_eq!(st.items[1].1, "BETA.txt");
        assert!(
            !env.frame(vec![key(Key::Enter, Modifiers::CTRL)], |c, sh, _| {
                batch_rename::show(c, &mut st, sh)
            })
        );
        match env.actions.as_slice() {
            [Action::RenameMany(v)] => assert_eq!(v.len(), 2),
            other => panic!("unexpected {other:?}"),
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn dialogs_confirm_prompt_and_lists() {
        let d = tmp("dlg");
        let mut env = Env::new(&d);
        let mut dl = dialogs::Dialog::Confirm {
            title: "Delete Permanently".into(),
            message: "Sure?".into(),
            then: Action::Toast("done".into()),
            enter: true,
        };
        assert!(env.frame(vec![], |c, sh, ws| dialogs::show(c, &mut dl, sh, ws)));
        assert!(
            !env.frame(vec![key(Key::Enter, Modifiers::NONE)], |c, sh, ws| {
                dialogs::show(c, &mut dl, sh, ws)
            })
        );
        assert!(matches!(env.actions.as_slice(), [Action::Toast(_)]));
        env.actions.clear();
        // One that came by itself stays open, and leaves the key to what it was meant for.
        if let dialogs::Dialog::Confirm { enter, .. } = &mut dl {
            *enter = false;
        }
        assert!(
            env.frame(vec![key(Key::Enter, Modifiers::NONE)], |c, sh, ws| {
                let open = dialogs::show(c, &mut dl, sh, ws);
                open && !palette::take_key(c, Key::Enter).is_empty()
            })
        );
        assert!(env.actions.is_empty());
        // The files have to be known before anyone can say yes.
        let mut release = key(Key::Enter, Modifiers::NONE);
        if let Event::Key { pressed, .. } = &mut release {
            *pressed = false;
        }
        // (one that is still held is no answer)
        let enter = || vec![release.clone(), key(Key::Enter, Modifiers::NONE)];
        for (items, open) in [
            (SelectedSources::unanswered(vec![d.clone()]), true),
            (SelectedSources::capture(vec![d.clone()]), false),
        ] {
            let mut dl = dialogs::Dialog::Confirm {
                title: "Delete Permanently".into(),
                message: "Sure?".into(),
                then: Action::DeletePaths(items),
                enter: true,
            };
            let left = env.frame(enter(), |c, sh, ws| dialogs::show(c, &mut dl, sh, ws));
            assert_eq!((left, env.actions.is_empty()), (open, open));
        }
        env.actions.clear();

        let mut dl = dialogs::Dialog::Prompt {
            title: "New Folder".into(),
            text: "Alpha".into(),
            kind: dialogs::PromptKind::NewFolder { dir: d.clone() },
            just_opened: true,
        };
        env.frame(vec![], |c, sh, ws| dialogs::show(c, &mut dl, sh, ws));
        // "Alpha" exists: Enter does nothing
        assert!(
            env.frame(vec![key(Key::Enter, Modifiers::NONE)], |c, sh, ws| {
                dialogs::show(c, &mut dl, sh, ws)
            })
        );
        // typing replaces the selected text
        env.frame(vec![text("Gamma")], |c, sh, ws| {
            dialogs::show(c, &mut dl, sh, ws)
        });
        assert!(
            !env.frame(vec![key(Key::Enter, Modifiers::NONE)], |c, sh, ws| {
                dialogs::show(c, &mut dl, sh, ws)
            })
        );
        match env.actions.as_slice() {
            [Action::CreateFolder { name, .. }] => assert_eq!(name, "Gamma"),
            other => panic!("unexpected {other:?}"),
        }
        env.actions.clear();

        // compress: Enter creates "<name><ext>" next to the sources; a taken name blocks
        let mut dl = dialogs::Dialog::Compress {
            sources: vec![d.join("beta.txt")],
            dir: d.clone(),
            name: "beta".into(),
            format: crate::fs::archive::ArchiveFormat::Zip,
            just_opened: true,
        };
        assert!(env.frame(vec![], |c, sh, ws| dialogs::show(c, &mut dl, sh, ws)));
        assert!(
            !env.frame(vec![key(Key::Enter, Modifiers::NONE)], |c, sh, ws| {
                dialogs::show(c, &mut dl, sh, ws)
            })
        );
        match env.actions.as_slice() {
            [Action::Compress { dest, sources, .. }] => {
                assert_eq!(*dest, d.join("beta.zip"));
                assert_eq!(*sources, vec![d.join("beta.txt")]);
            }
            other => panic!("unexpected {other:?}"),
        }
        env.actions.clear();
        let mut dl = dialogs::Dialog::Compress {
            sources: vec![d.join("beta.txt")],
            dir: d.clone(),
            name: "beta.txt".into(),
            format: crate::fs::archive::ArchiveFormat::Zip,
            just_opened: true,
        };
        std::fs::write(d.join("beta.txt.zip"), "").unwrap();
        env.frame(vec![], |c, sh, ws| dialogs::show(c, &mut dl, sh, ws));
        assert!(
            env.frame(vec![key(Key::Enter, Modifiers::NONE)], |c, sh, ws| {
                dialogs::show(c, &mut dl, sh, ws)
            })
        );
        assert!(env.actions.is_empty());
        assert!(
            !env.frame(vec![key(Key::Escape, Modifiers::NONE)], |c, sh, ws| {
                dialogs::show(c, &mut dl, sh, ws)
            })
        );
        assert!(env.actions.is_empty());

        // list dialogs render and close with Escape
        let mut all = [
            dialogs::Dialog::Properties {
                paths: vec![d.join("Alpha"), d.join("beta.txt")],
            },
            dialogs::Dialog::Properties {
                paths: vec![d.join("beta.txt")],
            },
            dialogs::Dialog::OpenWith {
                paths: vec![d.join("beta.txt")],
                show_all: true,
                filter: String::new(),
            },
            dialogs::Dialog::SearchTabs {
                text: String::new(),
                selected: 0,
                just_opened: true,
            },
            dialogs::Dialog::Layouts { selected: 0 },
            dialogs::Dialog::NewDocument { dir: d.clone() },
            dialogs::Dialog::About { copied: false },
            dialogs::Dialog::Shortcuts(Default::default()),
        ];
        for dl in all.iter_mut() {
            assert!(env.frame(vec![], |c, sh, ws| dialogs::show(c, dl, sh, ws)));
            assert!(env.frame(vec![], |c, sh, ws| dialogs::show(c, dl, sh, ws)));
            assert!(
                !env.frame(vec![key(Key::Escape, Modifiers::NONE)], |c, sh, ws| {
                    dialogs::show(c, dl, sh, ws)
                })
            );
        }
        // search tabs: Enter activates the open tab
        let mut dl = dialogs::Dialog::SearchTabs {
            text: String::new(),
            selected: 0,
            just_opened: true,
        };
        env.frame(vec![], |c, sh, ws| dialogs::show(c, &mut dl, sh, ws));
        assert!(
            !env.frame(vec![key(Key::Enter, Modifiers::NONE)], |c, sh, ws| {
                dialogs::show(c, &mut dl, sh, ws)
            })
        );
        assert!(matches!(
            env.actions.as_slice(),
            [Action::ActivateTab { index: 0, .. }]
        ));
        env.actions.clear();
        // new document: Enter on "Empty File" opens the new-file prompt
        let mut dl = dialogs::Dialog::NewDocument { dir: d.clone() };
        env.frame(vec![], |c, sh, ws| dialogs::show(c, &mut dl, sh, ws));
        assert!(
            !env.frame(vec![key(Key::Enter, Modifiers::NONE)], |c, sh, ws| {
                dialogs::show(c, &mut dl, sh, ws)
            })
        );
        assert!(matches!(
            env.open_popup,
            Some(Popup::Dialog(dialogs::Dialog::Prompt { .. }))
        ));
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn a_dialog_is_not_higher_for_the_one_before_it() {
        use crate::fs::launch::{Kind, ProgramStamp, Runnable};
        use dialogs::Dialog;
        let d = tmp("dialog-height");
        let confirm = |text: &str| Dialog::Confirm {
            title: "Close Tab".into(),
            message: text.into(),
            then: Action::Run(CommandId::CloseTab),
            enter: true,
        };
        let run = |command: &str| Dialog::Run {
            file: Runnable {
                file: ProgramStamp {
                    path: d.join("a.desktop"),
                    dev: 0,
                    ino: 0,
                    ctime: 0,
                    ctime_nsec: 0,
                },
                kind: Kind::Launcher(command.into()),
                enable: false,
            },
            terminal: None,
            remember: true,
            just_opened: true,
        };
        // after a few frames in which nobody does anything
        let height = |env: &mut Env, id: &str, mut dialog: Dialog| {
            for _ in 0..3 {
                env.frame(vec![], |c, sh, ws| dialogs::show(c, &mut dialog, sh, ws));
            }
            env.frame(vec![], |_, _, _| ());
            let area = egui::AreaState::load(&env.ctx, egui::Id::new(id));
            area.unwrap().size.unwrap().y
        };
        for id in ["filespace_confirm", "filespace_run"] {
            let dialog = |text: &str| match id {
                "filespace_confirm" => confirm(text),
                _ => run(text),
            };
            let alone = height(&mut Env::new(&d), id, dialog("short"));
            let mut env = Env::new(&d);
            let long = height(&mut env, id, dialog(&"long ".repeat(200)));
            assert!(long > alone + 80.0, "{id}");
            assert_eq!(height(&mut env, id, dialog("short")), alone, "{id}");
        }
        let _ = std::fs::remove_dir_all(d);
    }

    #[test]
    fn context_menus_render() {
        let d = tmp("ctx");
        let mut env = Env::new(&d);
        // the menus only add widgets to a Ui; render them into the plain root Ui
        let ctx = env.ctx.clone();
        let Env {
            cfg,
            user,
            theme,
            dirs,
            clip,
            assets,
            actions,
            open_popup,
            ws,
            places,
            ..
        } = &mut env;
        ctx.run_ui(egui::RawInput::default(), |ui| {
            let mut sh = Shared {
                cfg,
                user,
                theme,
                dirs,
                clipboard: clip,
                templates: &[],
                mounts: &[],
                places,
                assets,
                actions,
                open_popup,
                focused_panel: ws.focused,
            };
            let mut tab = crate::workspace::Tab::new(d.clone(), Default::default());
            tab.cursor = Some(d.join("Alpha"));
            crate::ui::context_menu::item_menu(ui, &mut sh, &tab);
            crate::ui::context_menu::background_menu(ui, &mut sh, &tab);
            crate::ui::context_menu::tab_menu_for(ui, &mut sh, ws.focused, 0, 1, None);
            crate::ui::context_menu::tab_menu_for(ui, &mut sh, ws.focused, 0, 1, Some(&tab));
        })
        .drop_without_applying_deltas();
        let _ = std::fs::remove_dir_all(d);
    }
}
