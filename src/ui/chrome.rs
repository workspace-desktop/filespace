//! Client-side window decorations (CSD), libadwaita style.
//!
//! The window has no server/compositor decorations: the top row of the UI is the header bar.
//! This module provides the pieces every header needs: drag-to-move and double-click-to-maximize
//! on empty header space, round window buttons laid out from the desktop's button layout
//! (`Theme::window_buttons_left/right`), invisible resize borders on the window edges, and
//! rounded window corners (Wayland: the viewport is transparent and every surface touching a
//! window corner is painted with [`corners`]).
//!
//! Environment overrides: `FILESPACE_SYSTEM_DECORATIONS=1` gives the window back to the window
//! manager (server-side decorations, no custom buttons); `FILESPACE_ROUNDED=0|1` forces square /
//! rounded corners (default: rounded on Wayland, square on X11 where a compositor isn't
//! guaranteed).

use crate::commands::CommandId;
use crate::ui::{Shared, Theme, menu, presses, tips::Tip};
use egui::viewport::ResizeDirection;
use egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Id, PanelState, Pos2, Rect, Response, Sense,
    Stroke, StrokeKind, Ui, Vec2, ViewportCommand, WidgetInfo, WidgetType, pos2, vec2,
};
use egui_phosphor::regular as ph;
use std::sync::OnceLock;

/// Height of the window header row (tab strips, sidebar and inspector headers).
pub const HEADER_H: f32 = 46.0;
/// Shared height of navigation and inspector toolbars.
pub const TOOLBAR_H: f32 = 46.0;
/// Corner radius of the window when it is floating (libadwaita uses 12–15 px).
pub const WINDOW_RADIUS: f32 = 12.0;
/// Size of a header button (flat, rounded).
pub const BUTTON: f32 = 34.0;
/// Diameter of the round window-control circle.
const CONTROL_D: f32 = 24.0;
/// Horizontal space per window control (circle + gap).
const CONTROL_STEP: f32 = 30.0;
/// Width of the invisible resize border along the window edges (inside the window).
const RESIZE_EDGE: f32 = 5.0;
/// Size of the corner resize zones.
const RESIZE_CORNER: f32 = 10.0;

fn env_flag(name: &str) -> Option<bool> {
    let v = std::env::var(name).ok()?;
    Some(!matches!(v.trim(), "" | "0" | "false" | "no" | "off"))
}

/// Whether Filespace draws its own decorations.
pub fn csd() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| !env_flag("FILESPACE_SYSTEM_DECORATIONS").unwrap_or(false))
}

/// Whether the window is transparent with rounded corners (only meaningful with CSD).
pub fn rounded_supported() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    *V.get_or_init(|| csd() && env_flag("FILESPACE_ROUNDED").unwrap_or_else(on_wayland))
}

/// Whether the window is on Wayland, and not on X11.
pub fn on_wayland() -> bool {
    static V: OnceLock<bool> = OnceLock::new();
    // (as winit takes them)
    let has = |name| std::env::var_os(name).is_some_and(|value| !value.is_empty());
    *V.get_or_init(|| has("WAYLAND_DISPLAY") || has("WAYLAND_SOCKET"))
}

/// Viewport options for the main window (used by `main.rs`).
pub fn viewport(builder: egui::ViewportBuilder) -> egui::ViewportBuilder {
    // (the connection takes `WAYLAND_SOCKET` away)
    on_wayland();
    builder
        .with_decorations(!csd())
        .with_transparent(rounded_supported())
}

/// Clear color of the window: fully transparent so the rounded corners show the desktop.
/// Every pixel inside the window is painted by the UI, so this is invisible otherwise.
pub fn clear_color() -> [f32; 4] {
    [0.0; 4]
}

fn maximized(ctx: &egui::Context) -> bool {
    ctx.input(|i| {
        i.viewport().maximized.unwrap_or(false) || i.viewport().fullscreen.unwrap_or(false)
    })
}

/// Current window corner radius (0 when maximized/fullscreen or unsupported).
pub fn window_radius(ctx: &egui::Context) -> f32 {
    if rounded_supported() && !maximized(ctx) {
        WINDOW_RADIUS
    } else {
        0.0
    }
}

/// Corner radius for `rect`: the window radius on each corner of `rect` that coincides with a
/// corner of the window, 0 elsewhere. Use for every fill that may touch a window corner.
pub fn corners(ctx: &egui::Context, rect: Rect) -> CornerRadius {
    let r = window_radius(ctx);
    if r <= 0.0 {
        return CornerRadius::ZERO;
    }
    let win = ctx.content_rect();
    let near = |a: f32, b: f32| (a - b).abs() < 1.0;
    let (l, rt, t, b) = (
        near(rect.left(), win.left()),
        near(rect.right(), win.right()),
        near(rect.top(), win.top()),
        near(rect.bottom(), win.bottom()),
    );
    let v = r as u8;
    CornerRadius {
        nw: if l && t { v } else { 0 },
        ne: if rt && t { v } else { 0 },
        sw: if l && b { v } else { 0 },
        se: if rt && b { v } else { 0 },
    }
}

/// Corner radius for a docked surface, given which window corners it touches.
pub fn corners_at(ctx: &egui::Context, nw: bool, ne: bool, sw: bool, se: bool) -> CornerRadius {
    let v = window_radius(ctx) as u8;
    let f = |b: bool| if b { v } else { 0 };
    CornerRadius {
        nw: f(nw),
        ne: f(ne),
        sw: f(sw),
        se: f(se),
    }
}

/// Background of the bar at the top of the window, and of the one at the bottom.
pub fn title_bg(theme: &Theme) -> Color32 {
    let parts = theme.parts.as_ref();
    parts.map_or(theme.surface, |parts| parts.title.flat)
}

/// Background of the toolbars below it, and of other strips along the content.
pub fn header_bg(theme: &Theme) -> Color32 {
    if theme.parts.is_some() {
        theme.bg
    } else {
        theme.surface
    }
}

/// A text field painted by hand: the fill and the border it has on Workspace, or these.
pub fn field(theme: &Theme, fill: Color32, border: Stroke) -> (Color32, Stroke) {
    let field = theme.parts.as_ref().map(|parts| &parts.field);
    field.map_or((fill, border), |field| (field.flat, field.border))
}

/// A button painted by hand: flat in this `strength` of the text color, or like egui's own on
/// Workspace.
pub fn paint_button(ui: &Ui, theme: &Theme, rect: Rect, radius: f32, strength: f32, r: &Response) {
    let (fill, border) = if theme.parts.is_some() {
        let look = ui.style().interact(r);
        (look.weak_bg_fill, look.bg_stroke)
    } else {
        (theme.text.gamma_multiply(strength), Stroke::NONE)
    };
    ui.painter()
        .rect(rect, theme.round(radius), fill, border, StrokeKind::Inside);
}

/// The track of a switch with its thumb `gap` inside, where `on` runs from 0 to 1.
pub fn paint_switch(ui: &Ui, theme: &Theme, track: Rect, on: (bool, f32), off: Color32, gap: f32) {
    let height = track.height();
    let (radius, gap, fill, border, thumb_fill) = match &theme.parts {
        Some(parts) => {
            let look = if on.0 {
                &parts.switch_on
            } else {
                &parts.switch
            };
            // Workspace's are not quite round.
            let radius = height * 0.38;
            (radius, 1.0, look.flat, look.border, parts.switch_thumb)
        }
        None => {
            let fill = if on.0 { theme.accent } else { off };
            (height / 2.0, gap, fill, Stroke::NONE, Color32::WHITE)
        }
    };
    let p = ui.painter();
    p.rect(track, radius, fill, border, StrokeKind::Inside);
    let half = height / 2.0;
    let x = egui::lerp(track.left() + half..=track.right() - half, on.1);
    let thumb = Rect::from_center_size(
        pos2(x, track.center().y),
        vec2(height - 2.0 * gap, height - 2.0 * gap),
    );
    p.rect_filled(thumb, radius - gap, thumb_fill);
}

/// Hover / pressed fill for flat header buttons.
pub fn button_fill(theme: &Theme, hovered: bool, pressed: bool) -> Option<Color32> {
    let k = if pressed {
        0.16
    } else if hovered {
        0.08
    } else {
        return None;
    };
    Some(theme.text.gamma_multiply(k))
}

// ================================================================================== drag region

/// Make `rect` a window drag handle: drag moves the window, double-click toggles maximize.
/// Returns the response (callers attach context menus).
pub fn drag_region(ui: &Ui, rect: Rect, id: Id) -> Response {
    let resp = ui.interact(rect, id, Sense::click_and_drag());
    if csd() {
        handle_window_drag(ui, &resp);
    }
    resp
}

/// Window move / maximize behaviour for any header widget response.
pub fn handle_window_drag(ui: &Ui, resp: &Response) {
    compositor_grab(resp, ViewportCommand::StartDrag);
    if resp.double_clicked() {
        let m = ui.ctx().input(|i| i.viewport().maximized.unwrap_or(false));
        ui.ctx().send_viewport_cmd(ViewportCommand::Maximized(!m));
    }
}

fn grab_id() -> Id {
    Id::new("filespace-compositor-grab")
}

/// Hand a drag of `resp` to the compositor.
///
/// It takes over the pointer for an interactive move/resize and swallows the
/// button release, which would leave egui thinking the button is still held (the next drag on
/// the header or a border then does nothing). [`release_after_grab`] synthesizes the release.
fn compositor_grab(resp: &Response, command: ViewportCommand) {
    let ctx = &resp.ctx;
    // (What is still to come in this frame may be the release. And one frame can have many passes.)
    if !resp.dragged_by(egui::PointerButton::Primary)
        || presses::waiting(ctx)
        || ctx.data(|d| d.get_temp::<bool>(grab_id())).is_some()
    {
        return;
    }
    ctx.send_viewport_cmd(command);
    ctx.data_mut(|d| d.insert_temp(grab_id(), true));
    ctx.request_repaint();
}

/// Call from `App::raw_input_hook`: releases the primary button after a move/resize handoff.
pub fn release_after_grab(ctx: &egui::Context, raw: &mut egui::RawInput) {
    if !ctx
        .data_mut(|d| d.remove_temp::<bool>(grab_id()))
        .unwrap_or(false)
    {
        return;
    }
    let (pos, modifiers) = ctx.input(|i| (i.pointer.latest_pos(), i.modifiers));
    raw.events.push(egui::Event::PointerButton {
        pos: pos.unwrap_or_default(),
        button: egui::PointerButton::Primary,
        pressed: false,
        modifiers,
    });
}

// ================================================================================== window buttons

#[derive(Clone, Copy, PartialEq, Eq)]
enum Control {
    Minimize,
    Maximize,
    Close,
}

fn controls(names: &[String]) -> Vec<Control> {
    names
        .iter()
        .filter_map(|n| match n.trim() {
            "minimize" => Some(Control::Minimize),
            "maximize" => Some(Control::Maximize),
            "close" => Some(Control::Close),
            _ => None,
        })
        .collect()
}

/// Width taken by the window controls of one side (0 when there are none or without CSD).
pub fn controls_width(names: &[String]) -> f32 {
    if !csd() {
        return 0.0;
    }
    let n = controls(names).len();
    if n == 0 { 0.0 } else { n as f32 * CONTROL_STEP }
}

/// Draw the window controls listed in `names` in a row starting at `x` (left edge), centered on
/// `cy`. Returns the right edge.
pub fn window_controls(ui: &Ui, theme: &Theme, names: &[String], x: f32, cy: f32) -> f32 {
    if !csd() {
        return x;
    }
    let ctx = ui.ctx().clone();
    let is_max = ctx.input(|i| i.viewport().maximized.unwrap_or(false));
    let mut x = x;
    for c in controls(names) {
        let hit =
            Rect::from_center_size(pos2(x + CONTROL_STEP / 2.0, cy), vec2(CONTROL_STEP, BUTTON));
        x += CONTROL_STEP;
        let id = Id::new(("filespace-window-control", c as u8));
        let resp = ui.interact(hit, id, Sense::click());
        let circle = Rect::from_center_size(hit.center(), vec2(CONTROL_D, CONTROL_D));
        let pressed = resp.is_pointer_button_down_on();
        let k = if pressed {
            0.28
        } else if resp.hovered() {
            0.18
        } else {
            0.10
        };
        let p = ui.painter();
        p.circle_filled(
            circle.center(),
            CONTROL_D / 2.0,
            theme.text.gamma_multiply(k),
        );
        let fg = theme.text;
        let stroke = Stroke::new(1.3, fg);
        let o = circle.center();
        let s = 4.0; // half size of the 8 px glyph
        match c {
            Control::Close => {
                p.line_segment([o + vec2(-s, -s), o + vec2(s, s)], stroke);
                p.line_segment([o + vec2(-s, s), o + vec2(s, -s)], stroke);
            }
            Control::Minimize => {
                p.line_segment([o + vec2(-s, 0.5), o + vec2(s, 0.5)], stroke);
            }
            Control::Maximize if is_max => {
                // restore: two overlapping squares
                let back = Rect::from_min_size(
                    o + vec2(-s + 2.0, -s - 0.5),
                    vec2(2.0 * s - 2.0, 2.0 * s - 2.0),
                );
                let front =
                    Rect::from_min_size(o + vec2(-s, -s + 1.5), vec2(2.0 * s - 2.0, 2.0 * s - 2.0));
                p.rect_stroke(back, 1.0, stroke, StrokeKind::Middle);
                p.rect_filled(
                    front.expand(1.0),
                    1.0,
                    theme.text.gamma_multiply(k).blend_over(title_bg(theme)),
                );
                p.rect_stroke(front, 1.0, stroke, StrokeKind::Middle);
            }
            Control::Maximize => {
                p.rect_stroke(
                    Rect::from_center_size(o, vec2(2.0 * s, 2.0 * s)),
                    1.5,
                    stroke,
                    StrokeKind::Middle,
                );
            }
        }
        if resp.clicked() {
            match c {
                Control::Close => ctx.send_viewport_cmd(ViewportCommand::Close),
                Control::Minimize => ctx.send_viewport_cmd(ViewportCommand::Minimized(true)),
                Control::Maximize => ctx.send_viewport_cmd(ViewportCommand::Maximized(!is_max)),
            }
        }
        let tip = match c {
            Control::Close => "Close",
            Control::Minimize => "Minimize",
            Control::Maximize if is_max => "Restore",
            Control::Maximize => "Maximize",
        };
        resp.tip(tip);
    }
    x
}

trait BlendOver {
    fn blend_over(self, bg: Color32) -> Color32;
}

impl BlendOver for Color32 {
    /// Premultiplied `self` composited over an opaque `bg`.
    fn blend_over(self, bg: Color32) -> Color32 {
        let a = self.a() as f32 / 255.0;
        let c = |s: u8, d: u8| (s as f32 + d as f32 * (1.0 - a)).round().clamp(0.0, 255.0) as u8;
        Color32::from_rgb(
            c(self.r(), bg.r()),
            c(self.g(), bg.g()),
            c(self.b(), bg.b()),
        )
    }
}

// ================================================================================== header buttons

/// What a screen reader says for a button that is only an icon, apart from the name: see [`Tip`]. With `None`, it isn't
/// one that stays pressed.
pub fn name_button(button: &Response, enabled: bool, pressed: Option<bool>) {
    button.widget_info(|| WidgetInfo {
        enabled,
        selected: pressed,
        ..WidgetInfo::new(WidgetType::Button)
    });
}

/// Flat rounded header button with a Phosphor glyph.
pub fn header_button(
    ui: &Ui,
    rect: Rect,
    id: Id,
    glyph: &str,
    enabled: bool,
    active: impl Into<Option<bool>>,
    theme: &Theme,
) -> Response {
    let active = active.into();
    let resp = ui.interact(
        rect,
        id,
        if enabled {
            Sense::click()
        } else {
            Sense::hover()
        },
    );
    name_button(&resp, enabled, active);
    let p = ui.painter();
    let pressed = resp.is_pointer_button_down_on();
    if active == Some(true) {
        p.rect_filled(rect, theme.round(8.0), theme.text.gamma_multiply(0.12));
    } else if let Some(c) = button_fill(theme, enabled && resp.hovered(), enabled && pressed) {
        p.rect_filled(rect, theme.round(8.0), c);
    }
    let color = if !enabled {
        theme.text_dim.gamma_multiply(0.45)
    } else {
        theme.text
    };
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph,
        FontId::proportional(17.0),
        color,
    );
    resp
}

/// Sidebar toggle button starting at `x`; returns the right edge.
pub fn app_buttons(ui: &Ui, sh: &mut Shared, x: f32, cy: f32, with_toggle: bool) -> f32 {
    let theme = sh.theme;
    let mut x = x;
    if with_toggle {
        let r = Rect::from_center_size(pos2(x + BUTTON / 2.0, cy), vec2(BUTTON, BUTTON));
        x += BUTTON + 4.0;
        let b = header_button(
            ui,
            r,
            Id::new("filespace-sidebar-toggle"),
            ph::SIDEBAR_SIMPLE,
            true,
            None,
            theme,
        );
        let sc = sh.shortcut(CommandId::ToggleSidebar);
        let tip = if sh.cfg.show_sidebar {
            "Hide sidebar"
        } else {
            "Show sidebar"
        };
        let b = b.named(tip);
        let b = if sc.is_empty() {
            b.tip(tip)
        } else {
            b.tip(format!("{tip}  ({sc})"))
        };
        if b.clicked() {
            sh.run(CommandId::ToggleSidebar);
        }
    }
    x
}

/// The application ("hamburger") menu.
pub fn main_menu_button(ui: &Ui, sh: &mut Shared, rect: Rect) {
    let b = header_button(
        ui,
        rect,
        Id::new(("filespace-main-menu", rect.min.x as i32)),
        ph::LIST,
        true,
        None,
        sh.theme,
    );
    let b = b.tip("Main menu");
    menu::popup(egui::Popup::menu(&b), |ui| {
        ui.set_min_width(240.0);
        menu::command(ui, sh, None, "New Window", CommandId::OpenInNewWindow);
        menu::command(ui, sh, None, "New Tab", CommandId::NewTab);
        menu::separator(ui);
        menu::command(ui, sh, None, "Split Right", CommandId::SplitRight);
        menu::command(ui, sh, None, "Split Bottom", CommandId::SplitBottom);
        menu::separator(ui);
        let (side, insp) = (sh.cfg.show_sidebar, sh.cfg.show_inspector);
        menu::command(ui, sh, Some(side), "Sidebar", CommandId::ToggleSidebar);
        menu::command(ui, sh, Some(insp), "Inspector", CommandId::ToggleInspector);
        menu::separator(ui);
        menu::command(
            ui,
            sh,
            Some(sh.cfg.show_diagnostics),
            "Performance overlay",
            CommandId::ToggleDiagnostics,
        );
        menu::command(ui, sh, None, "Command Palette", CommandId::CommandPalette);
        menu::command(ui, sh, None, "Preferences", CommandId::Options);
        let keys = CommandId::KeyboardShortcuts;
        menu::command(ui, sh, None, keys.label(), keys);
        menu::command(ui, sh, None, "About Filespace", CommandId::About);
        menu::separator(ui);
        menu::command(ui, sh, None, "Quit", CommandId::Quit);
    });
}

// ================================================================================== side headers

#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Side {
    /// Above the Quick Access sidebar: left window controls, sidebar toggle, main menu.
    Sidebar,
    /// Above an inspector docked on the right: right window controls.
    Inspector,
}

/// Header-bar segment at the top of a docked side panel. Call first inside the panel's `show`.
pub fn side_header(ui: &mut Ui, sh: &mut Shared, side: Side) {
    let theme = sh.theme;
    let full = ui.max_rect();
    let rect = Rect::from_min_size(full.min, vec2(full.width(), HEADER_H));
    let ctx = ui.ctx().clone();
    let painter = ui.painter().clone();
    painter.rect_filled(rect, corners(&ctx, rect), title_bg(theme));
    let drag = drag_region(
        ui,
        rect,
        Id::new(("filespace-side-header", side == Side::Sidebar)),
    );
    drop(drag);
    let cy = rect.center().y;
    match side {
        Side::Sidebar => {
            let x = window_controls(ui, theme, &theme.window_buttons_left, rect.left() + 8.0, cy);
            let x = if x > rect.left() + 8.0 { x + 6.0 } else { x };
            // toggle on the left, main menu on the right edge
            let r = Rect::from_center_size(pos2(x + BUTTON / 2.0, cy), vec2(BUTTON, BUTTON));
            let b = header_button(
                ui,
                r,
                Id::new("filespace-sidebar-toggle"),
                ph::SIDEBAR_SIMPLE,
                true,
                None,
                theme,
            );
            let sc = sh.shortcut(CommandId::ToggleSidebar);
            let b = b.named("Hide sidebar");
            let b = if sc.is_empty() {
                b.tip("Hide sidebar")
            } else {
                b.tip(format!("Hide sidebar  ({sc})"))
            };
            if b.clicked() {
                sh.run(CommandId::ToggleSidebar);
            }
        }
        Side::Inspector => {
            let w = controls_width(&theme.window_buttons_right);
            window_controls(
                ui,
                theme,
                &theme.window_buttons_right,
                rect.right() - 8.0 - w,
                cy,
            );
            main_menu_button(
                ui,
                sh,
                Rect::from_center_size(
                    pos2(rect.right() - 12.0 - w - BUTTON / 2.0, cy),
                    vec2(BUTTON, BUTTON),
                ),
            );
        }
    }
    ui.advance_cursor_after_rect(rect);
    ui.add_space(-ui.spacing().item_spacing.y);
}

// ================================================================================== frame + resize

/// Give an egui panel another width or height than the one egui remembers.
pub fn set_panel_size(ctx: &egui::Context, panel: &str, size: f32) {
    let id = Id::new(panel);
    ctx.data_mut(|d| {
        d.insert_temp(id.with("size"), size);
        d.insert_persisted(id, panel_state(size));
    });
}

fn panel_state(size: f32) -> PanelState {
    let outer_rect = Rect::from_min_size(egui::Pos2::ZERO, egui::Vec2::splat(size));
    PanelState { outer_rect }
}

/// Show `panel`, whose id is `name`, and return its width or height: the one it was given last, by
/// its edge or by [`set_panel_size`], and `first` before that. A window that is too small for it
/// draws it smaller, but only for as long as it is. `limits` can have less room than its smallest
/// size.
pub fn docked<R>(
    ui: &mut Ui,
    name: &str,
    first: f32,
    limits: egui::Rangef,
    panel: egui::Panel,
    contents: impl FnOnce(&mut Ui) -> R,
) -> f32 {
    let ctx = ui.ctx().clone();
    let id = Id::new(name);
    let size = ctx.data_mut(|d| {
        let own = d.get_temp(id.with("size")).unwrap_or(first);
        let size = own.max(limits.min);
        d.insert_temp(id.with("size"), size);
        d.insert_temp(id.with("limits"), limits); // for `panel_edge`
        d.insert_persisted(id, panel_state(size));
        size
    });
    panel
        .resizable(false) // see `panel_edge`
        .min_size(limits.min)
        .max_size(limits.max)
        .show(ui, contents);
    size
}

/// Where a panel is docked.
#[derive(Clone, Copy, PartialEq, Eq)]
pub enum Dock {
    Left,
    Right,
    Bottom,
}

/// Where a line belongs that is at `line` and is dragged: it keeps its distance to the pointer, so a
/// press beside it doesn't move it yet.
pub fn dragged_line(ui: &Ui, resp: &Response, line: Pos2) -> Option<Pos2> {
    let pointer = resp.interact_pointer_pos().filter(|_| resp.dragged())?;
    let id = resp.id.with("distance");
    ui.data_mut(|d| {
        if resp.drag_started() {
            d.insert_temp(id, line - pointer);
        }
        Some(pointer + d.get_temp::<Vec2>(id)?)
    })
}

/// The inner edge of a docked egui panel, to drag from both sides of the line. egui has a
/// handle of its own, but everything drawn after the panel lies on top of that.
///
/// Call after all of that, with the `ui` that the panel is in. `reach` is how far from the line it
/// can be grabbed, on its left and right or above and below it; keep that short where a scroll bar
/// is.
pub fn panel_edge(ui: &Ui, theme: &Theme, panel: &str, dock: Dock, reach: [f32; 2]) {
    let id = Id::new(panel);
    let Some(mut state) = PanelState::load(ui.ctx(), id) else {
        return;
    };
    let rect = &mut state.outer_rect;
    // What is in the panel can reach over the side where it is docked.
    rect.max = rect.max.min(ui.max_rect().max);
    let line = match dock {
        Dock::Left => rect.right(),
        Dock::Right => rect.left(),
        Dock::Bottom => rect.top(),
    };
    let across = line - reach[0]..=line + reach[1];
    let (grab, cursor) = if dock == Dock::Bottom {
        let grab = Rect::from_x_y_ranges(rect.x_range(), across);
        (grab, CursorIcon::ResizeVertical)
    } else {
        let grab = Rect::from_x_y_ranges(across, rect.y_range());
        (grab, CursorIcon::ResizeHorizontal)
    };
    let resp = ui.interact(grab, id.with("edge"), Sense::drag());
    if !resp.hovered() && !resp.dragged() {
        return;
    }
    ui.ctx().set_cursor_icon(cursor);
    let stroke = Stroke::new(2.0, theme.accent);
    if dock == Dock::Bottom {
        ui.painter().hline(rect.x_range(), line, stroke);
    } else {
        ui.painter().vline(line, rect.y_range(), stroke);
    }
    if let Some(to) = dragged_line(ui, &resp, pos2(line, line)) {
        let to = if dock == Dock::Bottom { to.y } else { to.x };
        // The panel keeps this within its limits when it is drawn next.
        match dock {
            Dock::Left => rect.max.x = to.max(rect.min.x),
            Dock::Right => rect.min.x = to.min(rect.max.x),
            Dock::Bottom => rect.min.y = to.min(rect.max.y),
        }
        let (to, moved) = match dock {
            Dock::Left | Dock::Right => (rect.width(), resp.drag_delta().x),
            Dock::Bottom => (rect.height(), resp.drag_delta().y),
        };
        ui.ctx().data_mut(|d| {
            d.insert_persisted(id, state);
            // The size of its own that `docked` gives a panel. A press alone doesn't change it, nor
            // does a line that moves away from the pointer, because another panel is shown or the
            // window is resized.
            let own = d.get_temp::<f32>(id.with("size"));
            let limits = d.get_temp::<egui::Rangef>(id.with("limits"));
            if moved != 0.0
                && let (Some(own), Some(limits)) = (own, limits)
            {
                // Where the window leaves no more room, nothing moves, so a larger size stays.
                let to = to.max(limits.min);
                let size = if to < limits.max {
                    to
                } else {
                    own.max(limits.max)
                };
                d.insert_temp(id.with("size"), size);
            }
        });
        ui.ctx().request_repaint();
    }
}

/// Window outline and invisible resize borders. Call last in the frame on the root `Ui` so the
/// borders win hit-testing over panel content at the window edges.
pub fn window_frame(ui: &mut Ui, theme: &Theme) {
    if !csd() {
        return;
    }
    let ctx = ui.ctx().clone();
    let win = ctx.content_rect();
    let radius = window_radius(&ctx);
    if !maximized(&ctx) {
        let c = if theme.dark {
            Color32::from_white_alpha(22)
        } else {
            Color32::from_black_alpha(46)
        };
        ui.painter()
            .rect_stroke(win, radius, Stroke::new(1.0, c), StrokeKind::Inside);
        resize_borders(ui, win);
    }
}

fn resize_borders(ui: &Ui, win: Rect) {
    use ResizeDirection as D;
    let (e, c) = (RESIZE_EDGE, RESIZE_CORNER);
    let zones: [(D, Rect, CursorIcon); 8] = [
        (
            D::North,
            Rect::from_min_max(
                pos2(win.left() + c, win.top()),
                pos2(win.right() - c, win.top() + e),
            ),
            CursorIcon::ResizeNorth,
        ),
        (
            D::South,
            Rect::from_min_max(
                pos2(win.left() + c, win.bottom() - e),
                pos2(win.right() - c, win.bottom()),
            ),
            CursorIcon::ResizeSouth,
        ),
        (
            D::West,
            Rect::from_min_max(
                pos2(win.left(), win.top() + c),
                pos2(win.left() + e, win.bottom() - c),
            ),
            CursorIcon::ResizeWest,
        ),
        (
            D::East,
            Rect::from_min_max(
                pos2(win.right() - e, win.top() + c),
                pos2(win.right(), win.bottom() - c),
            ),
            CursorIcon::ResizeEast,
        ),
        (
            D::NorthWest,
            Rect::from_min_size(win.min, vec2(c, c)),
            CursorIcon::ResizeNorthWest,
        ),
        (
            D::NorthEast,
            Rect::from_min_size(pos2(win.right() - c, win.top()), vec2(c, c)),
            CursorIcon::ResizeNorthEast,
        ),
        (
            D::SouthWest,
            Rect::from_min_size(pos2(win.left(), win.bottom() - c), vec2(c, c)),
            CursorIcon::ResizeSouthWest,
        ),
        (
            D::SouthEast,
            Rect::from_min_size(pos2(win.right() - c, win.bottom() - c), vec2(c, c)),
            CursorIcon::ResizeSouthEast,
        ),
    ];
    for (dir, rect, cursor) in zones {
        let resp = ui.interact(
            rect,
            Id::new(("filespace-resize", dir as u8)),
            Sense::drag(),
        );
        if resp.hovered() || resp.dragged() {
            ui.ctx().set_cursor_icon(cursor);
        }
        compositor_grab(&resp, ViewportCommand::BeginResize(dir));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, PointerButton, Pos2, RawInput};

    /// A file list next to the panel takes every press inside it, up to the very line. What is in the
    /// panel can be larger than it.
    #[test]
    fn a_panel_edge_can_be_dragged_from_both_sides() {
        let theme = Theme::system(true, Color32::BLUE);
        for (dock, from, by, size, least) in [
            (Dock::Left, pos2(199.0, 200.0), vec2(50.0, 9.0), 250.0, 0.0),
            (Dock::Left, pos2(204.0, 200.0), vec2(-50.0, 0.0), 150.0, 0.0),
            (
                Dock::Left,
                pos2(200.0, 200.0),
                vec2(-190.0, 0.0),
                100.0,
                0.0,
            ),
            (
                Dock::Right,
                pos2(401.0, 200.0),
                vec2(-50.0, 0.0),
                250.0,
                0.0,
            ),
            (
                Dock::Right,
                pos2(404.0, 200.0),
                vec2(300.0, 0.0),
                100.0,
                0.0,
            ),
            (
                Dock::Right,
                pos2(400.0, 200.0),
                vec2(50.0, 0.0),
                150.0,
                200.0,
            ),
            (
                Dock::Bottom,
                pos2(300.0, 197.0),
                vec2(0.0, -50.0),
                250.0,
                0.0,
            ),
            (
                Dock::Bottom,
                pos2(300.0, 203.0),
                vec2(9.0, 50.0),
                150.0,
                0.0,
            ),
            (
                Dock::Bottom,
                pos2(300.0, 200.0),
                vec2(0.0, 50.0),
                150.0,
                200.0,
            ),
        ] {
            let ctx = egui::Context::default();
            let frame = |events: Vec<Event>| {
                let mut shown = 0.0;
                let input = RawInput {
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(600.0, 400.0))),
                    events,
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    let panel = match dock {
                        Dock::Left => egui::Panel::left("test"),
                        Dock::Right => egui::Panel::right("test"),
                        Dock::Bottom => egui::Panel::bottom("test"),
                    };
                    let panel = panel.resizable(false).default_size(200.0).min_size(100.0);
                    let panel = panel.show_separator_line(false).frame(egui::Frame::new());
                    let fill = |ui: &mut Ui| {
                        ui.allocate_space(ui.available_size().max(egui::Vec2::splat(least)))
                    };
                    let rect = panel.show(ui, fill).response.rect;
                    shown = match dock {
                        Dock::Left => rect.right(),
                        Dock::Right => 600.0 - rect.left(),
                        Dock::Bottom => 400.0 - rect.top(),
                    };
                    egui::CentralPanel::no_frame().show(ui, |ui| {
                        ui.interact(ui.max_rect(), Id::new("files"), Sense::click_and_drag());
                    });
                    panel_edge(ui, &theme, "test", dock, [4.0, 5.0]);
                });
                output.textures_delta.clear();
                shown
            };
            let press = |pos, pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers: Default::default(),
            };
            frame(vec![]);
            frame(vec![Event::PointerMoved(from)]);
            frame(vec![press(from, true)]);
            for part in [0.3, 0.7, 1.0] {
                frame(vec![Event::PointerMoved(from + by * part)]);
            }
            assert_eq!([frame(vec![]), frame(vec![])], [size; 2], "{from:?} {by:?}");
            if least > 0.0 {
                continue; // (once it is let go, egui makes it as large as what is in it)
            }
            frame(vec![press(from + by, false)]);
            assert_eq!(frame(vec![]), size, "{from:?} {by:?}");
            set_panel_size(&ctx, "test", 222.0);
            assert_eq!(frame(vec![]), 222.0);
        }
    }
}
