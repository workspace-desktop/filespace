//! Renders the split tree: draggable dividers that change `ratio` (no reload), panel focus on
//! click, inactive-panel dimming, and tab drop zones (center = move into panel, edges = split).

use crate::commands::Action;
use crate::ui::panel::HeaderRole;
use crate::ui::{Shared, TabDrag};
use crate::workspace::{Axis, Panel, PanelId, SplitNode, Workspace};
use egui::{CursorIcon, Id, Pos2, Rect, Sense, Stroke, StrokeKind, UiBuilder, pos2};

/// Gap between two panels (the divider's visible footprint).
pub const DIVIDER: f32 = 5.0;
/// Extra grab margin on each side of the divider.
const GRAB_MARGIN: f32 = 2.0;
/// Minimum panel extent along the split axis.
pub const MIN_PANEL: f32 = 160.0;
/// Height of the panel's tab strip; tab drops over it are handled by panel.rs.
const TAB_STRIP_H: f32 = crate::ui::panel::STRIP_H;
/// Fraction of the panel used by each edge drop zone.
const EDGE_FRAC: f32 = 0.25;

pub fn show(ui: &mut egui::Ui, ws: &mut Workspace, sh: &mut Shared) {
    let rect = ui.available_rect_before_wrap();
    let multi = ws.panels.len() > 1;
    let Workspace {
        root,
        panels,
        focused,
        ..
    } = ws;
    let insp_right =
        sh.cfg.show_inspector && sh.cfg.inspector_dock == crate::config::InspectorDock::Right;
    let mut ctx = Ctx {
        panels,
        focused: *focused,
        multi,
        drop: None,
        area: rect,
        sidebar: sh.cfg.show_sidebar,
        insp_right,
    };
    show_node(ui, root, rect, &mut ctx, sh);
    if let Some(drop) = ctx.drop {
        sh.act(drop);
    }
    ui.advance_cursor_after_rect(rect);
}

struct Ctx<'a> {
    panels: &'a mut Vec<Panel>,
    focused: PanelId,
    multi: bool,
    drop: Option<Action>,
    /// The whole workspace rect: panels on its top edge form the window header.
    area: Rect,
    sidebar: bool,
    insp_right: bool,
}

/// Which window-header duties the panel at `rect` has (only the top row of panels is part of
/// the window header; the left-/right-most of those carry the window controls).
fn header_role(rect: Rect, cx: &Ctx) -> HeaderRole {
    let near = |a: f32, b: f32| (a - b).abs() < 1.0;
    let window = near(rect.top(), cx.area.top());
    let left = window && near(rect.left(), cx.area.left()) && !cx.sidebar;
    let right = window && near(rect.right(), cx.area.right()) && !cx.insp_right;
    HeaderRole {
        window,
        left_controls: left,
        right_controls: right,
        app_buttons: left,
        close_panel: cx.multi,
    }
}

fn show_node(ui: &mut egui::Ui, node: &mut SplitNode, rect: Rect, cx: &mut Ctx, sh: &mut Shared) {
    match node {
        SplitNode::Leaf(id) => show_leaf(ui, *id, rect, cx, sh),
        SplitNode::Split { axis, ratio, a, b } => {
            let axis = *axis;
            let total = extent(rect, axis);
            *ratio = clamp_ratio(*ratio, total, DIVIDER, MIN_PANEL);
            let (ra, div, rb) = split_rects(rect, axis, *ratio, DIVIDER);
            show_node(ui, a, ra, cx, sh);
            show_node(ui, b, rb, cx, sh);

            // divider (after children so it wins hit-testing over panel content at the seam)
            let id = Id::new("filespace-divider")
                .with(first_leaf(a).0)
                .with(first_leaf(b).0);
            let grab = match axis {
                Axis::Horizontal => div.expand2(egui::vec2(GRAB_MARGIN, 0.0)),
                Axis::Vertical => div.expand2(egui::vec2(0.0, GRAB_MARGIN)),
            };
            let resp = ui.interact(grab, id, Sense::drag());
            let cursor = match axis {
                Axis::Horizontal => CursorIcon::ResizeHorizontal,
                Axis::Vertical => CursorIcon::ResizeVertical,
            };
            if resp.hovered() || resp.dragged() {
                ui.ctx().set_cursor_icon(cursor);
            }
            if let Some(p) = crate::ui::chrome::dragged_line(ui, &resp, div.center()) {
                *ratio = ratio_from_pointer(rect, axis, p, DIVIDER, MIN_PANEL);
            }
            if resp.double_clicked() {
                *ratio = 0.5;
            }
            let t = sh.theme;
            let painter = ui.painter();
            painter.rect_filled(div, 0.0, crate::ui::chrome::header_bg(t));
            let line_color = if resp.dragged() || resp.hovered() {
                t.accent
            } else {
                t.separator
            };
            let w = if resp.dragged() || resp.hovered() {
                2.0
            } else {
                1.0
            };
            // the window header reads as one bar: the line starts below it
            let top = if (div.top() - cx.area.top()).abs() < 1.0 {
                div.top() + TAB_STRIP_H
            } else {
                div.top()
            };
            let title = Rect::from_min_max(div.min, pos2(div.right(), top));
            painter.rect_filled(title, 0.0, crate::ui::chrome::title_bg(t));
            let (p0, p1) = match axis {
                Axis::Horizontal => (
                    pos2(div.center().x, top),
                    pos2(div.center().x, div.bottom()),
                ),
                Axis::Vertical => (
                    pos2(div.left(), div.center().y),
                    pos2(div.right(), div.center().y),
                ),
            };
            painter.line_segment([p0, p1], Stroke::new(w, line_color));
        }
    }
}

fn show_leaf(ui: &mut egui::Ui, id: PanelId, rect: Rect, cx: &mut Ctx, sh: &mut Shared) {
    let Some(idx) = cx.panels.iter().position(|p| p.id == id) else {
        ui.painter().rect_filled(
            rect,
            crate::ui::chrome::corners(ui.ctx(), rect),
            sh.theme.bg,
        );
        return;
    };
    let is_focused = id == cx.focused;
    let layer = ui.layer_id();

    // focus on press anywhere inside the panel (before content, so this frame's keys already
    // target the right panel next frame)
    let pressed_inside = ui.input(|i| {
        i.pointer.any_pressed() && i.pointer.press_origin().is_some_and(|p| rect.contains(p))
    });
    if pressed_inside && !is_focused {
        let on_our_layer = ui
            .input(|i| i.pointer.press_origin())
            .and_then(|p| ui.ctx().layer_id_at(p))
            .is_none_or(|l| l == layer);
        if on_our_layer {
            sh.act(Action::FocusPanel(id));
        }
    }

    let mut child = ui.new_child(
        UiBuilder::new()
            .id_salt(("filespace-panel", id.0))
            .max_rect(rect)
            .layout(egui::Layout::top_down(egui::Align::Min)),
    );
    child.set_clip_rect(rect.intersect(ui.clip_rect()));
    // inactive panels dim their content (panel.rs); header backgrounds stay opaque
    let role = header_role(rect, cx);
    let panel = &mut cx.panels[idx];
    let tab_count = panel.tabs.len();
    // remembered so drops from other applications can land in the panel under the pointer
    ui.ctx()
        .data_mut(|d| d.insert_temp(crate::ui::panel_rect_id(panel.id), rect));
    crate::ui::panel::show(&mut child, panel, sh, is_focused, role);

    let painter = ui.painter().with_clip_rect(rect.intersect(ui.clip_rect()));
    if cx.multi && is_focused {
        // 1 px accent line along the top + faint outline marks the active panel
        let radius = crate::ui::chrome::corners(ui.ctx(), rect);
        let (x0, x1) = (
            rect.left() + radius.nw as f32,
            rect.right() - radius.ne as f32,
        );
        painter.line_segment(
            [pos2(x0, rect.top()), pos2(x1, rect.top())],
            Stroke::new(1.0, sh.theme.accent),
        );
        painter.rect_stroke(
            rect,
            radius,
            Stroke::new(1.0, sh.theme.accent.gamma_multiply(0.35)),
            StrokeKind::Inside,
        );
    }

    tab_drop_zones(ui, id, rect, tab_count, cx, sh);
}

fn tab_drop_zones(
    ui: &mut egui::Ui,
    target: PanelId,
    rect: Rect,
    tab_count: usize,
    cx: &mut Ctx,
    sh: &mut Shared,
) {
    let ctx = ui.ctx().clone();
    let Some(drag) = egui::DragAndDrop::payload::<TabDrag>(&ctx) else {
        return;
    };
    let Some(pos) = ctx.input(|i| i.pointer.latest_pos()) else {
        return;
    };
    let zone_rect = Rect::from_min_max(pos2(rect.left(), rect.top() + TAB_STRIP_H), rect.max);
    if !zone_rect.contains(pos) || zone_rect.height() < 40.0 {
        return;
    }
    // a panel's only tab cannot be split off or moved onto itself
    let source_single = cx
        .panels
        .iter()
        .find(|p| p.id == drag.panel)
        .is_some_and(|p| p.tabs.len() <= 1);
    if drag.panel == target && source_single {
        return;
    }
    let zone = drop_zone(zone_rect, pos, EDGE_FRAC);
    if zone == DropZone::Center && drag.panel == target {
        return; // moving into its own panel is a no-op; the tab strip handles reordering
    }
    let preview = zone_preview(zone_rect, zone);
    let t = sh.theme;
    let painter = ctx.layer_painter(egui::LayerId::new(
        egui::Order::Foreground,
        Id::new("filespace-tab-drop"),
    ));
    painter.rect_filled(preview, t.corner_radius, t.accent.gamma_multiply(0.22));
    painter.rect_stroke(
        preview.shrink(1.0),
        t.corner_radius,
        Stroke::new(1.5, t.accent),
        StrokeKind::Inside,
    );
    let label = match zone {
        DropZone::Center => "Move tab here",
        DropZone::Left => "Split left",
        DropZone::Right => "Split right",
        DropZone::Top => "Split top",
        DropZone::Bottom => "Split bottom",
    };
    painter.text(
        preview.center(),
        egui::Align2::CENTER_CENTER,
        label,
        egui::FontId::proportional(sh.cfg.ui_font_size),
        t.text.gamma_multiply(0.9),
    );

    let released = ctx.input(|i| i.pointer.any_released());
    if let Some(drag) = released
        .then(|| egui::DragAndDrop::take_payload::<TabDrag>(&ctx))
        .flatten()
    {
        let (from, index) = (drag.panel, drag.index);
        cx.drop = Some(match zone {
            DropZone::Center => Action::MoveTab {
                from,
                index,
                to: target,
                to_index: tab_count,
            },
            DropZone::Left => Action::SplitWithTab {
                from,
                index,
                target,
                axis: Axis::Horizontal,
                new_first: true,
            },
            DropZone::Right => Action::SplitWithTab {
                from,
                index,
                target,
                axis: Axis::Horizontal,
                new_first: false,
            },
            DropZone::Top => Action::SplitWithTab {
                from,
                index,
                target,
                axis: Axis::Vertical,
                new_first: true,
            },
            DropZone::Bottom => Action::SplitWithTab {
                from,
                index,
                target,
                axis: Axis::Vertical,
                new_first: false,
            },
        });
    }
}

fn first_leaf(n: &SplitNode) -> PanelId {
    match n {
        SplitNode::Leaf(p) => *p,
        SplitNode::Split { a, .. } => first_leaf(a),
    }
}

fn extent(r: Rect, axis: Axis) -> f32 {
    match axis {
        Axis::Horizontal => r.width(),
        Axis::Vertical => r.height(),
    }
}

// ---------------------------------------------------------------------- pure helpers

/// Clamp a split ratio so both sides keep at least `min` points of `total` (minus the divider).
/// When the space is too small for both minimums, the split is centered.
pub fn clamp_ratio(ratio: f32, total: f32, divider: f32, min: f32) -> f32 {
    let avail = (total - divider).max(0.0);
    if avail <= 0.0 {
        return 0.5;
    }
    if avail < 2.0 * min {
        return 0.5;
    }
    let lo = min / avail;
    let hi = 1.0 - lo;
    if ratio.is_finite() {
        ratio.clamp(lo, hi)
    } else {
        0.5
    }
}

/// Split `rect` into (first, divider, second) along `axis`.
pub fn split_rects(rect: Rect, axis: Axis, ratio: f32, divider: f32) -> (Rect, Rect, Rect) {
    let avail = (extent(rect, axis) - divider).max(0.0);
    let first = (avail * ratio).round();
    match axis {
        Axis::Horizontal => {
            let x1 = rect.left() + first;
            let x2 = x1 + divider;
            (
                Rect::from_min_max(rect.min, pos2(x1, rect.bottom())),
                Rect::from_min_max(pos2(x1, rect.top()), pos2(x2, rect.bottom())),
                Rect::from_min_max(pos2(x2, rect.top()), rect.max),
            )
        }
        Axis::Vertical => {
            let y1 = rect.top() + first;
            let y2 = y1 + divider;
            (
                Rect::from_min_max(rect.min, pos2(rect.right(), y1)),
                Rect::from_min_max(pos2(rect.left(), y1), pos2(rect.right(), y2)),
                Rect::from_min_max(pos2(rect.left(), y2), rect.max),
            )
        }
    }
}

/// Ratio that puts the divider's center at `p`, clamped to the minimum sizes.
pub fn ratio_from_pointer(rect: Rect, axis: Axis, p: Pos2, divider: f32, min: f32) -> f32 {
    let avail = (extent(rect, axis) - divider).max(1.0);
    let offset = match axis {
        Axis::Horizontal => p.x - rect.left(),
        Axis::Vertical => p.y - rect.top(),
    } - divider / 2.0;
    clamp_ratio(offset / avail, extent(rect, axis), divider, min)
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DropZone {
    Center,
    Left,
    Right,
    Top,
    Bottom,
}

/// Which drop zone of `r` contains `p`: the nearest edge band (width `frac` of the extent), else center.
pub fn drop_zone(r: Rect, p: Pos2, frac: f32) -> DropZone {
    let fx = (p.x - r.left()) / r.width().max(1.0);
    let fy = (p.y - r.top()) / r.height().max(1.0);
    let candidates = [
        (fx, DropZone::Left),
        (1.0 - fx, DropZone::Right),
        (fy, DropZone::Top),
        (1.0 - fy, DropZone::Bottom),
    ];
    let (d, z) = candidates
        .into_iter()
        .fold((f32::INFINITY, DropZone::Center), |acc, c| {
            if c.0 < acc.0 { c } else { acc }
        });
    if d < frac { z } else { DropZone::Center }
}

/// Rectangle highlighted for a zone: the half that the new panel would occupy, or the whole panel.
pub fn zone_preview(r: Rect, z: DropZone) -> Rect {
    let r = r.shrink(3.0);
    match z {
        DropZone::Center => r,
        DropZone::Left => Rect::from_min_max(r.min, pos2(r.center().x, r.bottom())),
        DropZone::Right => Rect::from_min_max(pos2(r.center().x, r.top()), r.max),
        DropZone::Top => Rect::from_min_max(r.min, pos2(r.right(), r.center().y)),
        DropZone::Bottom => Rect::from_min_max(pos2(r.left(), r.center().y), r.max),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ratio_clamped_to_min_sizes() {
        // 1000 px wide, 5 px divider: each side >= 160
        let lo = clamp_ratio(0.0, 1005.0, 5.0, 160.0);
        let hi = clamp_ratio(1.0, 1005.0, 5.0, 160.0);
        assert!((lo - 0.16).abs() < 1e-4);
        assert!((hi - 0.84).abs() < 1e-4);
        assert_eq!(clamp_ratio(0.4, 1005.0, 5.0, 160.0), 0.4);
        // too small for both minimums -> centered
        assert_eq!(clamp_ratio(0.1, 300.0, 5.0, 160.0), 0.5);
        assert_eq!(clamp_ratio(f32::NAN, 1000.0, 5.0, 160.0), 0.5);
    }

    #[test]
    fn split_rects_cover_area() {
        let r = Rect::from_min_size(pos2(10.0, 20.0), egui::vec2(405.0, 300.0));
        let (a, d, b) = split_rects(r, Axis::Horizontal, 0.5, 5.0);
        assert_eq!(a.left(), 10.0);
        assert_eq!(a.width(), 200.0);
        assert_eq!(d.width(), 5.0);
        assert_eq!(b.right(), r.right());
        assert_eq!(b.width(), 200.0);
        let (a, d, b) = split_rects(r, Axis::Vertical, 0.25, 4.0);
        assert_eq!(a.height(), 74.0);
        assert_eq!(d.top(), a.bottom());
        assert_eq!(b.bottom(), r.bottom());
    }

    #[test]
    fn pointer_ratio() {
        let r = Rect::from_min_size(pos2(0.0, 0.0), egui::vec2(1005.0, 500.0));
        let ratio = ratio_from_pointer(r, Axis::Horizontal, pos2(502.5, 10.0), 5.0, 160.0);
        assert!((ratio - 0.5).abs() < 1e-4);
        let ratio = ratio_from_pointer(r, Axis::Horizontal, pos2(5.0, 10.0), 5.0, 160.0);
        assert!((ratio - 0.16).abs() < 1e-4);
    }

    /// Headless frames through the workspace view, sidebar, inspector and jobs overlay:
    /// layout must not panic, the divider must be draggable, and the text preview must load.
    #[test]
    fn headless_smoke() {
        use crate::config::{Config, UserData};
        use crate::workspace::{Tab, Workspace};
        use egui::{Event, PointerButton, RawInput};

        let dir =
            std::env::temp_dir().join(format!("filespace-wsview-smoke-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("notes.txt");
        std::fs::write(&file, "one\r\ntwo\rthree\nfour\tfive\n").unwrap();

        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        let cfg = Config {
            show_inspector: true,
            ..Config::default()
        };
        let theme = crate::ui::theme::apply(
            &ctx,
            &cfg,
            &crate::desktop::DesktopSettings {
                prefer_dark: Some(true),
                ..Default::default()
            },
        );
        let user = UserData {
            bookmarks: vec![crate::config::Bookmark {
                path: "/nonexistent/x".into(),
                label: None,
            }],
            ..Default::default()
        };
        let dirs = crate::fs::dirload::DirService::new(ctx.clone());
        let clipboard = crate::fs::clipboard::FileClipboard::default();
        let mut assets = crate::ui::assets::AssetCache::new(ctx.clone(), 64);
        let mut ops = crate::fs::ops::OpService::new(ctx.clone());
        let mounts = vec![crate::model::Mount {
            mount_point: "/".into(),
            device: "/dev/sda1".into(),
            fs_type: "ext4".into(),
            label: "System".into(),
            total: 1000,
            free: 50,
            removable: true,
        }];
        let places = vec![("Home".to_string(), dir.clone())];
        let mut ws = Workspace::new(dir.clone(), Default::default());
        let first = ws.focused;
        ws.split(
            first,
            Tab::new(dir.clone(), Default::default()),
            Axis::Horizontal,
            false,
        );
        ws.tab_mut().cursor = Some(file.clone());
        let mut insp = crate::ui::inspector::InspectorState {
            fit: true,
            zoom: 1.0,
            show_properties: true,
            ..Default::default()
        };
        let mut actions: Vec<Action> = Vec::new();

        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1200.0, 800.0));
        let mut frame = |events: Vec<Event>,
                         t: f64,
                         ws: &mut Workspace,
                         insp: &mut crate::ui::inspector::InspectorState,
                         actions: &mut Vec<Action>| {
            let input = RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let mut popup = None;
                let mut sh = Shared {
                    cfg: &cfg,
                    user: &user,
                    theme: &theme,
                    dirs: &dirs,
                    clipboard: &clipboard,
                    templates: &[],
                    mounts: &mounts,
                    places: &places,
                    assets: &mut assets,
                    actions,
                    open_popup: &mut popup,
                    focused_panel: ws.focused,
                };
                egui::Panel::left("sidebar")
                    .default_size(200.0)
                    .show(ui, |ui| crate::ui::sidebar::show(ui, &mut sh, ws));
                egui::Panel::right("inspector")
                    .default_size(340.0)
                    .show(ui, |ui| crate::ui::inspector::show(ui, insp, &mut sh, ws));
                egui::CentralPanel::default().show(ui, |ui| show(ui, ws, &mut sh));
                crate::ui::jobs::show(ui.ctx(), &mut ops, &theme);
            });
            out.textures_delta.clear();
        };

        let mut t = 0.0;
        for _ in 0..3 {
            t += 0.016;
            frame(vec![], t, &mut ws, &mut insp, &mut actions);
        }
        let SplitNode::Split {
            ratio: r0, a, b, ..
        } = ws.root.clone()
        else {
            panic!("expected a split")
        };
        assert!((r0 - 0.5).abs() < 1e-6);
        // drag the divider 120 px to the right
        let div_id = Id::new("filespace-divider")
            .with(first_leaf(&a).0)
            .with(first_leaf(&b).0);
        let center = || ctx.read_response(div_id).unwrap().rect.center();
        let press = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        for dx in [0.0, 120.0] {
            let before = center();
            // (beside its middle)
            let start = before + egui::vec2(3.0, 0.0);
            let end = start + egui::vec2(dx, 0.0);
            let steps = vec![
                vec![Event::PointerMoved(start)],
                vec![press(start, true)],
                vec![Event::PointerMoved(start + egui::vec2(dx / 3.0, 0.0))],
                vec![Event::PointerMoved(end)],
                vec![press(end, false)],
                vec![],
                vec![],
            ];
            for ev in steps {
                t += 0.05;
                frame(ev, t, &mut ws, &mut insp, &mut actions);
            }
            let moved = center() - before;
            assert!((moved.x - dx).abs() < 1.0, "{dx}: {moved}");
        }
        let SplitNode::Split { ratio: r1, .. } = ws.root.clone() else {
            panic!()
        };
        assert!(
            r1 > r0 + 0.05,
            "divider drag should grow the left panel ({r0} -> {r1})"
        );

        // let the inspector's background read finish
        for _ in 0..50 {
            std::thread::sleep(std::time::Duration::from_millis(20));
            t += 0.02;
            frame(vec![], t, &mut ws, &mut insp, &mut actions);
        }
        assert!(
            insp.is_loaded(),
            "inspector text preview should have loaded"
        );

        // drag the left panel's only tab onto the right panel: center = move, right edge = split
        let left = first_leaf(&a);
        let right = first_leaf(&b);
        let div_rect = ctx.read_response(div_id).map(|r| r.rect).unwrap();
        for (pos, expect_split) in [
            (pos2(div_rect.right() + 120.0, 420.0), false),
            (pos2(div_rect.right() + 8.0, 420.0), true),
        ] {
            actions.clear();
            t += 0.05;
            frame(
                vec![Event::PointerMoved(pos), press(pos, true)],
                t,
                &mut ws,
                &mut insp,
                &mut actions,
            );
            egui::DragAndDrop::set_payload(
                &ctx,
                TabDrag {
                    panel: left,
                    index: 0,
                },
            );
            t += 0.05;
            frame(
                vec![Event::PointerMoved(pos + egui::vec2(1.0, 0.0))],
                t,
                &mut ws,
                &mut insp,
                &mut actions,
            );
            t += 0.05;
            frame(vec![press(pos, false)], t, &mut ws, &mut insp, &mut actions);
            let got = actions
                .iter()
                .find(|a| matches!(a, Action::MoveTab { .. } | Action::SplitWithTab { .. }));
            match (got, expect_split) {
                (Some(Action::MoveTab { from, to, .. }), false) => {
                    assert!(*from == left && *to == right)
                }
                (
                    Some(Action::SplitWithTab {
                        target,
                        axis: Axis::Horizontal,
                        new_first: true,
                        ..
                    }),
                    true,
                ) => {
                    assert_eq!(*target, right)
                }
                other => panic!("unexpected drop result {:?}", other.0),
            }
        }
        // Clicking unused breadcrumb background edits in place, without GoTo.
        ws = Workspace::new("/".into(), Default::default());
        t += 0.05;
        frame(vec![], t, &mut ws, &mut insp, &mut actions);
        let tid = ws.tab().id;
        let bar = ctx
            .read_response(Id::new(("crumbs_bg", tid)))
            .expect("path bar")
            .rect;
        let point = pos2(bar.right() - 2., bar.center().y);
        actions.clear();
        for events in [
            vec![Event::PointerMoved(point)],
            vec![press(point, true)],
            vec![press(point, false)],
        ] {
            t += 0.05;
            frame(events, t, &mut ws, &mut insp, &mut actions);
        }
        assert!(
            ws.tab().location_edit.is_some(),
            "background click opens inline path editor"
        );
        assert!(
            !actions
                .iter()
                .any(|a| matches!(a, Action::Run(crate::commands::CommandId::GoTo)))
        );
        t += 0.05;
        frame(vec![], t, &mut ws, &mut insp, &mut actions);
        let key = |key| Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers: Default::default(),
        };
        t += 0.05;
        frame(
            vec![key(egui::Key::Escape)],
            t,
            &mut ws,
            &mut insp,
            &mut actions,
        );
        assert!(
            ws.tab().location_edit.is_none(),
            "Escape restores breadcrumbs"
        );
        assert_eq!(ws.tab().location, std::path::Path::new("/"));
        ws.tab_mut().location_edit = Some(("/tmp".into(), true));
        t += 0.05;
        frame(vec![], t, &mut ws, &mut insp, &mut actions);
        actions.clear();
        t += 0.05;
        frame(
            vec![key(egui::Key::Enter)],
            t,
            &mut ws,
            &mut insp,
            &mut actions,
        );
        assert!(actions.iter().any(
            |a| matches!(a, Action::Navigate { path, .. } if path == std::path::Path::new("/tmp"))
        ));
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// However narrow a panel gets, its buttons stay beside each other and inside it, and the path
    /// names the folder as long as there is room.
    #[test]
    fn what_is_above_and_below_the_files_fits_into_a_narrow_panel() {
        use crate::config::{Config, UserData};

        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        let theme = crate::ui::theme::apply(&ctx, &Default::default(), &Default::default());
        let user = UserData::default();
        let dirs = crate::fs::dirload::DirService::new(ctx.clone());
        let clipboard = crate::fs::clipboard::FileClipboard::default();
        let mut assets = crate::ui::assets::AssetCache::new(ctx.clone(), 16);
        let above = [
            "hdr_back", "hdr_fwd", "hdr_up", "hdr_hist", "hdr_view", "hdr_star", "hdr_menu",
        ];
        let below = ["filter", "f_expand", "f_types", "f_folders", "f_files"];
        let (no, cut, all) = (None, Some(false), Some(true));
        // of the path, in ever wider panels
        let long = [
            [no, no, no, no],
            [no, no, no, cut],
            [no, no, no, all],
            [no, no, all, all],
            [no, all, all, all],
            [all, all, all, all],
        ];
        let mut short = long[..5].to_vec();
        short[4] = [all, no, all, all];
        let mut whole_from = Vec::new();
        for (compact_paths, expected) in [(false, long.to_vec()), (true, short)] {
            let cfg = Config {
                compact_paths,
                show_sidebar: false,
                show_inspector: false,
                ..Config::default()
            };
            let folder = ::dirs::home_dir().unwrap().join("Shared/Pictures/Iceland");
            let mut ws = crate::workspace::Workspace::new(folder, Default::default());
            let tab = ws.tab().id;
            let (mut before, mut paths) = (0, Vec::new());
            for width in (MIN_PANEL as usize..400).chain((400..700).step_by(4)) {
                let width = width as f32;
                let mut shapes = Vec::new();
                // What was shown a frame ago still counts, so the first one is only for the width.
                for _ in 0..2 {
                    let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(width, 500.0));
                    let input = egui::RawInput {
                        screen_rect: Some(screen),
                        ..Default::default()
                    };
                    let mut out = ctx.run_ui(input, |ui| {
                        let (mut popup, mut actions) = (None, Vec::new());
                        let mut sh = Shared {
                            cfg: &cfg,
                            user: &user,
                            theme: &theme,
                            dirs: &dirs,
                            clipboard: &clipboard,
                            templates: &[],
                            mounts: &[],
                            places: &[],
                            assets: &mut assets,
                            actions: &mut actions,
                            open_popup: &mut popup,
                            focused_panel: ws.focused,
                        };
                        egui::CentralPanel::default()
                            .frame(egui::Frame::NONE)
                            .show(ui, |ui| show(ui, &mut ws, &mut sh));
                    });
                    out.textures_delta.clear();
                    shapes = out.shapes;
                }

                let mut n = 0;
                for row in [&above[..], &below] {
                    let place = |name: &&'static str| {
                        let shown = ctx.read_response(egui::Id::new((*name, tab)))?;
                        Some((shown.rect.x_range(), *name))
                    };
                    let mut row: Vec<_> = row.iter().filter_map(place).collect();
                    row.sort_by(|a, b| a.0.min.total_cmp(&b.0.min));
                    n += row.len();
                    let mut end = 0.0;
                    for (at, name) in &row {
                        assert!(at.min >= end, "{name} covers another at {width}: {row:?}");
                        end = at.max;
                    }
                    assert!(end <= width, "at {width}: {row:?}");
                    for name in ["hdr_up", "hdr_view", "hdr_menu", "filter"] {
                        let is_there = row.iter().any(|(_, shown)| *shown == name);
                        assert_eq!(is_there, above.contains(&name) == (row[0].1 != "filter"));
                    }
                }
                // and nothing of the path can be clicked beyond its end
                let view = ctx.read_response(egui::Id::new(("hdr_view", tab))).unwrap();
                let names = (0..9).map(|i| egui::Id::new(("crumb", tab, i)));
                for id in names.chain([egui::Id::new(("crumb_ell", tab))]) {
                    let part = ctx.read_response(id).map(|r| r.interact_rect);
                    let covers = part.is_some_and(|part| part.intersects(view.rect));
                    assert!(!covers, "{part:?} at {width}");
                }
                assert!(n >= before, "a wider panel has room for as much: {width}");
                before = n;

                let whole = |name: &str| {
                    shapes.iter().find_map(|shape| match &shape.shape {
                        // The tab above has the folder's name as well.
                        egui::Shape::Text(text) if text.pos.y > TAB_STRIP_H => {
                            (text.galley.text() == name).then_some(!text.galley.elided)
                        }
                        _ => None,
                    })
                };
                let path = ["Home", "Shared", "Pictures", "Iceland"].map(whole);
                if paths.last() != Some(&path) {
                    paths.push(path);
                    if path[0] == all {
                        whole_from.push(width);
                    }
                }
            }
            assert_eq!(before, above.len() + below.len());
            assert_eq!(paths, expected, "compact paths: {compact_paths}");
        }
        // Names that are never shown need no room.
        assert!(whole_from[1] < whole_from[0], "{whole_from:?}");
    }

    /// Whatever is chosen in the view options, they stay below their button, or as far above that as
    /// they ever have to be.
    #[test]
    fn the_view_options_stay_where_they_are() {
        use crate::config::{Config, UserData};
        use crate::model::{SortKey, ViewMode};
        use crate::ui::panel::highest_view_popover;

        let user = UserData::default();
        let sizes = [8.0, 10.0, 13.0, 16.0, 20.0, 26.0, 32.0].map(|size| (size, 1400.0, 1.0));
        let low = [(13.0, 740.0, 1.0), (24.0, 800.0, 1.0), (13.0, 640.0, 1.0)];
        // (some fonts have higher lines, and with wide ones, some headings have two)
        let high = [
            (13.0, 1400.0, 1.4),
            (20.0, 1400.0, 1.4),
            (32.0, 1400.0, 1.4),
            (32.0, 900.0, 1.4),
        ];
        for (font_size, window, line) in sizes.into_iter().chain(low).chain(high) {
            let cfg = Config {
                ui_font_size: font_size,
                ui_font_follow_system: false,
                show_sidebar: false,
                show_inspector: false,
                ..Config::default()
            };
            let ctx = egui::Context::default();
            let mut fonts = crate::ui::compose_fonts();
            for font in fonts.font_data.values_mut() {
                std::sync::Arc::make_mut(font).tweak.scale *= line;
            }
            ctx.set_fonts(fonts);
            let theme = crate::ui::theme::apply(&ctx, &cfg, &Default::default());
            let dirs = crate::fs::dirload::DirService::new(ctx.clone());
            let clipboard = crate::fs::clipboard::FileClipboard::default();
            let mut assets = crate::ui::assets::AssetCache::new(ctx.clone(), 16);
            let mut ws = crate::workspace::Workspace::new("/tmp".into(), Default::default());
            let mut highest = 0.0;
            let mut frame = |ws: &mut crate::workspace::Workspace| {
                let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1000.0, window));
                let input = egui::RawInput {
                    screen_rect: Some(screen),
                    ..Default::default()
                };
                let mut out = ctx.run_ui(input, |ui| {
                    let (mut popup, mut actions) = (None, Vec::new());
                    let mut sh = Shared {
                        cfg: &cfg,
                        user: &user,
                        theme: &theme,
                        dirs: &dirs,
                        clipboard: &clipboard,
                        templates: &[],
                        mounts: &[],
                        places: &[],
                        assets: &mut assets,
                        actions: &mut actions,
                        open_popup: &mut popup,
                        focused_panel: ws.focused,
                    };
                    egui::CentralPanel::default()
                        .frame(egui::Frame::NONE)
                        .show(ui, |ui| {
                            highest = highest_view_popover(ui);
                            show(ui, ws, &mut sh)
                        });
                });
                out.textures_delta.clear();
            };
            frame(&mut ws);
            let button = egui::Id::new(("hdr_view", ws.tab().id));
            let button = ctx.read_response(button).unwrap();
            let popover = egui::Popup::default_response_id(&button);
            egui::Popup::open_id(&ctx, popover);
            let (mut heights, mut corners) = (Vec::new(), Vec::new());
            for mode in [ViewMode::Grid, ViewMode::Details] {
                for (free, key) in [
                    (false, SortKey::Name),
                    (true, SortKey::Name),
                    (false, SortKey::Manual),
                ] {
                    ws.tab_mut().listing = Default::default();
                    ws.tab_mut().listing.state = crate::model::ScanState::Done;
                    ws.tab_mut().prefs.mode = mode;
                    ws.tab_mut().prefs.free_placement = free;
                    ws.tab_mut().prefs.sort.key = key;
                    assert_eq!(ws.tab().free_active(), free && mode == ViewMode::Grid);
                    for _ in 0..5 {
                        frame(&mut ws);
                    }
                    let shown = ctx.read_response(popover).expect("it is open").rect;
                    heights.push(shown.height());
                    corners.push(shown.right_top());
                }
            }
            let most = heights.iter().copied().fold(0.0, f32::max);
            let left = highest.min(window) - most;
            assert!(
                (0.0..40.0).contains(&left),
                "{left} at {font_size} * {line}: {heights:?}"
            );
            assert!(heights[1] < heights[0] - 50.0, "{heights:?}");
            let mut at = button.rect.right_bottom() + egui::vec2(0.0, 6.0);
            at.y = at.y.min(window - highest).max(0.0);
            // (its width is rounded)
            let moved = |corner: &&Pos2| corner.distance(at) > 1.5;
            let moved: Vec<_> = corners.iter().filter(moved).collect();
            assert!(moved.is_empty(), "{moved:?}, not {at:?} at {font_size}");
        }
    }

    /// The top tab strip is the window header: dragging empty space starts a window move,
    /// double-clicking toggles maximize, the window controls send their viewport commands, and
    /// a bottom split's strip is not part of the header.
    #[test]
    fn header_bar_window_commands() {
        use crate::config::{Config, UserData};
        use crate::workspace::{Tab, Workspace};
        use egui::{Event, PointerButton, RawInput, ViewportCommand, ViewportId};

        let dir = std::env::temp_dir();
        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        let cfg = Config {
            show_sidebar: false,
            show_inspector: false,
            ..Config::default()
        };
        let mut theme =
            crate::ui::theme::apply(&ctx, &cfg, &crate::desktop::DesktopSettings::default());
        theme.window_buttons_left = vec![];
        theme.window_buttons_right = vec!["minimize".into(), "maximize".into(), "close".into()];
        let user = UserData::default();
        let dirs = crate::fs::dirload::DirService::new(ctx.clone());
        let clipboard = crate::fs::clipboard::FileClipboard::default();
        let mut assets = crate::ui::assets::AssetCache::new(ctx.clone(), 16);
        let mut ws = Workspace::new(dir.clone(), Default::default());
        let first = ws.focused;
        ws.split(
            first,
            Tab::new(dir.clone(), Default::default()),
            Axis::Vertical,
            false,
        );
        let mut actions: Vec<Action> = Vec::new();
        let screen = Rect::from_min_size(Pos2::ZERO, egui::vec2(1000.0, 700.0));
        let mut t = 0.0;
        let mut frame = |events: Vec<Event>,
                         ws: &mut Workspace,
                         actions: &mut Vec<Action>|
         -> Vec<ViewportCommand> {
            t += 0.05;
            let input = RawInput {
                screen_rect: Some(screen),
                time: Some(t),
                events,
                ..Default::default()
            };
            let mut out = ctx.run_ui(input, |ui| {
                let mut popup = None;
                let mut sh = Shared {
                    cfg: &cfg,
                    user: &user,
                    theme: &theme,
                    dirs: &dirs,
                    clipboard: &clipboard,
                    templates: &[],
                    mounts: &[],
                    places: &[],
                    assets: &mut assets,
                    actions,
                    open_popup: &mut popup,
                    focused_panel: ws.focused,
                };
                egui::CentralPanel::default()
                    .frame(egui::Frame::NONE)
                    .show(ui, |ui| show(ui, ws, &mut sh));
            });
            out.textures_delta.clear();
            out.viewport_output
                .remove(&ViewportId::ROOT)
                .map(|v| v.commands)
                .unwrap_or_default()
        };
        let press = |pos, pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        for _ in 0..3 {
            frame(vec![], &mut ws, &mut actions);
        }
        if !crate::ui::chrome::csd() {
            return; // FILESPACE_SYSTEM_DECORATIONS set: no custom header behaviour
        }

        // drag on empty header space (left of the centered title) → StartDrag
        let p = pos2(200.0, 20.0); // right of the sidebar toggle + main menu
        let mut cmds = Vec::new();
        for ev in [
            vec![Event::PointerMoved(p)],
            vec![press(p, true)],
            vec![Event::PointerMoved(p + egui::vec2(30.0, 4.0))],
            vec![Event::PointerMoved(p + egui::vec2(60.0, 8.0))],
            vec![press(p + egui::vec2(60.0, 8.0), false)],
        ] {
            cmds.extend(frame(ev, &mut ws, &mut actions));
        }
        assert!(
            cmds.contains(&ViewportCommand::StartDrag),
            "header drag should move the window: {cmds:?}"
        );

        // double-click → maximize
        let mut cmds = Vec::new();
        for ev in [
            vec![Event::PointerMoved(p)],
            vec![press(p, true)],
            vec![press(p, false)],
            vec![press(p, true)],
            vec![press(p, false)],
        ] {
            cmds.extend(frame(ev, &mut ws, &mut actions));
        }
        assert!(
            cmds.contains(&ViewportCommand::Maximized(true)),
            "double-click should maximize: {cmds:?}"
        );

        // close button: the right-most control of the top panel
        let close = pos2(1000.0 - 8.0 - 15.0, crate::ui::chrome::HEADER_H / 2.0);
        let mut cmds = Vec::new();
        for ev in [
            vec![Event::PointerMoved(close)],
            vec![press(close, true)],
            vec![press(close, false)],
        ] {
            cmds.extend(frame(ev, &mut ws, &mut actions));
        }
        assert!(
            cmds.contains(&ViewportCommand::Close),
            "close button: {cmds:?}"
        );

        // the bottom panel's strip is not a window header: dragging there does not move the window
        let SplitNode::Split { a, .. } = ws.root.clone() else {
            panic!("expected a split")
        };
        let top_rect = ctx
            .data(|d| d.get_temp::<Rect>(crate::ui::panel_rect_id(first_leaf(&a))))
            .unwrap();
        let q = pos2(200.0, top_rect.bottom() + DIVIDER + 20.0);
        let mut cmds = Vec::new();
        for ev in [
            vec![Event::PointerMoved(q)],
            vec![press(q, true)],
            vec![Event::PointerMoved(q + egui::vec2(40.0, 0.0))],
            vec![press(q + egui::vec2(40.0, 0.0), false)],
        ] {
            cmds.extend(frame(ev, &mut ws, &mut actions));
        }
        assert!(
            !cmds.contains(&ViewportCommand::StartDrag),
            "bottom strip must not drag the window: {cmds:?}"
        );
    }

    #[test]
    fn zones() {
        let r = Rect::from_min_size(pos2(0.0, 0.0), egui::vec2(400.0, 400.0));
        assert_eq!(drop_zone(r, pos2(200.0, 200.0), 0.25), DropZone::Center);
        assert_eq!(drop_zone(r, pos2(10.0, 200.0), 0.25), DropZone::Left);
        assert_eq!(drop_zone(r, pos2(390.0, 200.0), 0.25), DropZone::Right);
        assert_eq!(drop_zone(r, pos2(200.0, 20.0), 0.25), DropZone::Top);
        assert_eq!(drop_zone(r, pos2(200.0, 395.0), 0.25), DropZone::Bottom);
        // corner: nearest edge wins
        assert_eq!(drop_zone(r, pos2(5.0, 50.0), 0.25), DropZone::Left);
    }
}
