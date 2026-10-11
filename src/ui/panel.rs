//! One panel: tab strip (drag to reorder/move/split, middle-click close, + button, tab menu),
//! location header (back/forward/up/history, breadcrumbs with compact mode, bookmark toggle,
//! panel menu), the active view, and the footer (filter box, expand toggle, type filter popup,
//! folder/file counts, selection size, zoom/view popup).

use crate::commands::{Action, CommandId};
use crate::model::{GroupBy, ScanState, SortKey, ViewMode};
use crate::ui::views::{self, DropOp, ViewEnv};
use crate::ui::{FileDrag, Shared, TabDrag, Theme, context_menu, icons};
use crate::workspace::{Destination, Panel, Tab};
use egui::text::{CCursor, CCursorRange};
use egui::{
    Align, Align2, Color32, CornerRadius, CursorIcon, FontId, Id, Key, Layout, Modifiers, Rect, Response, RichText, Sense,
    Stroke, StrokeKind, Ui, UiBuilder, vec2,
};
use egui_phosphor::regular as ph;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const STRIP_H: f32 = 32.0;
const HEADER_H: f32 = 32.0;
const FOOTER_H: f32 = 30.0;

pub fn show(outer: &mut egui::Ui, panel: &mut Panel, sh: &mut Shared, focused: bool) {
    let ui = &mut *outer;
    let rect = ui.max_rect();
    let pid = panel.id;
    let theme = sh.theme;

    // Any press inside the panel focuses it (before other actions of this frame).
    if !focused {
        let press = ui.input(|i| if i.pointer.any_pressed() { i.pointer.interact_pos() } else { None });
        if let Some(p) = press {
            if rect.contains(p) && ui.ctx().layer_id_at(p) == Some(ui.layer_id()) {
                sh.act(Action::FocusPanel(pid));
            }
        }
    }

    let strip = Rect::from_min_size(rect.min, vec2(rect.width(), STRIP_H));
    let header = Rect::from_min_size(egui::pos2(rect.left(), strip.bottom()), vec2(rect.width(), HEADER_H));
    let footer = Rect::from_min_max(egui::pos2(rect.left(), (rect.bottom() - FOOTER_H).max(header.bottom())), rect.max);
    let content = Rect::from_min_max(egui::pos2(rect.left(), header.bottom()), egui::pos2(rect.right(), footer.top()));

    let mut ui = outer.new_child(UiBuilder::new().max_rect(rect).id_salt(("panel", pid)));
    ui.set_clip_rect(rect.intersect(ui.clip_rect()));
    if !focused {
        ui.multiply_opacity(sh.cfg.inactive_panel_opacity.clamp(0.25, 1.0));
    }
    let painter = ui.painter().clone();
    painter.rect_filled(strip, 0.0, strip_bg(theme));
    painter.rect_filled(header, 0.0, theme.surface);
    painter.rect_filled(content, 0.0, theme.bg);
    painter.rect_filled(footer, 0.0, theme.surface);
    painter.hline(header.x_range(), header.bottom() - 0.5, Stroke::new(1.0, theme.separator));
    painter.hline(footer.x_range(), footer.top() + 0.5, Stroke::new(1.0, theme.separator));

    tab_strip(&mut ui, panel, sh, focused, strip);

    let tab = panel.tab_mut();
    header_bar(&mut ui, tab, sh, header);

    {
        let mut cui = ui.new_child(UiBuilder::new().max_rect(content).layout(Layout::top_down(Align::Min)).id_salt("content"));
        cui.set_clip_rect(content.intersect(ui.clip_rect()));
        let env = ViewEnv::new(&cui, sh, tab, focused, pid);
        if !empty_state(&mut cui, tab, sh, &env, content) {
            if tab.query.flatten {
                views::details::show_with(&mut cui, tab, sh, &env);
            } else {
                match tab.prefs.mode {
                    ViewMode::Details => views::details::show_with(&mut cui, tab, sh, &env),
                    ViewMode::List => views::list::show_with(&mut cui, tab, sh, &env),
                    ViewMode::Grid => views::grid::show_with(&mut cui, tab, sh, &env),
                    ViewMode::Tree => views::tree::show_with(&mut cui, tab, sh, &env),
                }
            }
        }
    }

    footer_bar(&mut ui, tab, sh, footer, focused);
    views::paint_drag_preview(ui.ctx(), theme, pid);
    drop(ui);
    outer.advance_cursor_after_rect(rect);
}

fn strip_bg(theme: &Theme) -> Color32 {
    if theme.dark { theme.bg.lerp_to_gamma(Color32::BLACK, 0.35) } else { theme.surface.lerp_to_gamma(Color32::BLACK, 0.06) }
}

// ================================================================================== small widgets

/// Flat icon button painted in `rect`.
fn icon_btn(ui: &Ui, rect: Rect, id: Id, glyph: &str, enabled: bool, active: bool, theme: &Theme) -> Response {
    let resp = ui.interact(rect, id, if enabled { Sense::click() } else { Sense::hover() });
    let p = ui.painter();
    if enabled && (resp.hovered() || resp.is_pointer_button_down_on()) {
        let c = if resp.is_pointer_button_down_on() { theme.hover.gamma_multiply(2.0) } else { theme.hover };
        p.rect_filled(rect, 4.0, c);
    }
    if active {
        p.rect_filled(rect, 4.0, theme.accent.gamma_multiply(0.18));
    }
    let color = if !enabled {
        theme.text_dim.gamma_multiply(0.45)
    } else if active {
        theme.accent
    } else if resp.hovered() {
        theme.text
    } else {
        theme.text_dim
    };
    p.text(rect.center(), Align2::CENTER_CENTER, glyph, FontId::proportional(15.0), color);
    resp
}

fn tip(resp: Response, sh: &Shared, text: &str, cmd: Option<CommandId>) -> Response {
    if !sh.cfg.show_tooltips {
        return resp;
    }
    let sc = cmd.map(|c| sh.shortcut(c)).unwrap_or_default();
    if sc.is_empty() { resp.on_hover_text(text) } else { resp.on_hover_text(format!("{text}  ({sc})")) }
}

/// Menu entry with an optional check mark and shortcut text.
fn menu_item(ui: &mut Ui, checked: Option<bool>, label: &str, shortcut: &str) -> bool {
    let mark = match checked {
        Some(true) => ph::CHECK,
        Some(false) => "\u{2003}",
        None => "",
    };
    let text = if mark.is_empty() { label.to_string() } else { format!("{mark}  {label}") };
    let mut b = egui::Button::new(text);
    if !shortcut.is_empty() {
        b = b.shortcut_text(RichText::new(shortcut).weak());
    }
    ui.add(b).clicked()
}

fn run_item(ui: &mut Ui, sh: &mut Shared, checked: Option<bool>, label: &str, cmd: CommandId) {
    let sc = sh.shortcut(cmd);
    if menu_item(ui, checked, label, &sc) {
        sh.run(cmd);
        ui.close();
    }
}

// ================================================================================== tab strip

fn tab_strip(ui: &mut Ui, panel: &mut Panel, sh: &mut Shared, focused: bool, strip: Rect) {
    let theme = sh.theme;
    let pid = panel.id;
    let n = panel.tabs.len();
    let font = FontId::proportional(12.5);
    let plus_w = 28.0;
    let avail = (strip.width() - plus_w - 12.0).max(40.0);

    let titles: Vec<String> =
        panel.tabs.iter().map(|t| if t.query.flatten { format!("{} […]", t.title()) } else { t.title() }).collect();
    let mut widths: Vec<f32> = titles
        .iter()
        .zip(&panel.tabs)
        .map(|(s, t)| {
            let tw = ui.painter().layout_no_wrap(s.clone(), font.clone(), theme.text).size().x;
            (tw + 30.0 + 26.0 + if t.locked { 16.0 } else { 0.0 }).clamp(96.0, 220.0)
        })
        .collect();
    let total: f32 = widths.iter().sum();
    if total > avail {
        let w = (avail / n as f32).floor().max(76.0);
        widths.iter_mut().for_each(|x| *x = x.min(w));
    }
    let total: f32 = widths.iter().sum();
    let tabs_w = total.min(avail);

    // empty strip area: double-click → new tab, right-click → tab menu for the active tab
    let empty = Rect::from_min_max(egui::pos2(strip.left() + 4.0 + tabs_w, strip.top()), strip.max);
    let er = ui.interact(empty, Id::new(("tabstrip_bg", pid)), Sense::click());
    if er.double_clicked() {
        sh.run(CommandId::NewTab);
    }
    let active = panel.active;
    er.context_menu(|ui| context_menu::tab_menu_for(ui, sh, pid, active, n, panel.tabs.get(active)));

    // + button
    let plus = Rect::from_center_size(egui::pos2(strip.left() + 4.0 + tabs_w + 4.0 + plus_w / 2.0, strip.center().y + 2.0), vec2(24.0, 22.0));
    let pr = icon_btn(ui, plus, Id::new(("tab_plus", pid)), ph::PLUS, true, false, theme);
    if tip(pr, sh, "New tab", Some(CommandId::NewTab)).clicked() {
        sh.run(CommandId::NewTab);
    }

    let tabs_rect = Rect::from_min_size(egui::pos2(strip.left() + 4.0, strip.top()), vec2(tabs_w, STRIP_H));
    let mut tab_rects: Vec<Rect> = Vec::with_capacity(n);
    let mut actions: Vec<Action> = Vec::new();
    let last_active_id = Id::new(("tab_last_active", pid));
    let scroll_active = ui.ctx().data(|d| d.get_temp::<usize>(last_active_id)) != Some(active);
    ui.ctx().data_mut(|d| d.insert_temp(last_active_id, active));

    let mut sui = ui.new_child(UiBuilder::new().max_rect(tabs_rect).id_salt("tabs"));
    sui.style_mut().always_scroll_the_only_direction = true;
    egui::ScrollArea::horizontal()
        .id_salt(("tab_scroll", pid))
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
        .auto_shrink([false, false])
        .show_viewport(&mut sui, |ui, _vp| {
            let origin = ui.max_rect().min;
            ui.set_min_size(vec2(total, STRIP_H));
            let mut x = 0.0;
            for i in 0..n {
                let w = widths[i];
                let r = Rect::from_min_size(origin + vec2(x, 5.0), vec2(w - 2.0, STRIP_H - 5.0));
                x += w;
                tab_rects.push(r);
                let t = &panel.tabs[i];
                let is_active = i == active;
                let resp = ui.interact(r, Id::new(("tab", pid, t.id)), Sense::click_and_drag());
                if is_active && scroll_active {
                    ui.scroll_to_rect(r, None);
                }
                let p = ui.painter();
                let top_round = CornerRadius { nw: 6, ne: 6, sw: 0, se: 0 };
                if is_active {
                    p.rect_filled(r, top_round, theme.surface);
                    if focused {
                        p.rect_filled(Rect::from_min_size(r.min + vec2(6.0, 0.0), vec2(r.width() - 12.0, 2.0)), 1.0, theme.accent);
                    }
                } else if resp.hovered() {
                    p.rect_filled(r.shrink2(vec2(0.0, 2.0)).translate(vec2(0.0, -1.0)), 5.0, theme.hover);
                } else if i + 1 != active && i + 1 < n {
                    p.vline(r.right() + 1.0, r.y_range().shrink(7.0), Stroke::new(1.0, theme.separator));
                }
                let fg = if is_active { theme.text } else { theme.text_dim };
                p.text(
                    egui::pos2(r.left() + 15.0, r.center().y),
                    Align2::CENTER_CENTER,
                    ph::FOLDER,
                    FontId::new(14.0, icons::fill_family()),
                    if is_active { theme.folder } else { theme.folder.gamma_multiply(0.75) },
                );
                let mut right = r.right() - 6.0;
                let show_close = resp.hovered() || is_active;
                let close_r = Rect::from_center_size(egui::pos2(r.right() - 15.0, r.center().y), vec2(18.0, 18.0));
                if t.locked {
                    let lx = if show_close { close_r.left() - 8.0 } else { r.right() - 14.0 };
                    p.text(egui::pos2(lx, r.center().y), Align2::CENTER_CENTER, ph::LOCK_SIMPLE, FontId::proportional(12.0), theme.text_dim);
                    right = lx - 8.0;
                } else if show_close {
                    right = close_r.left() - 2.0;
                }
                let tx = r.left() + 27.0;
                let galley = p.layout_job(views::details::plain_job(&titles[i], fg, &font, (right - tx).max(8.0)));
                p.galley(egui::pos2(tx, r.center().y - galley.size().y / 2.0), galley, fg);

                if show_close {
                    let cr = ui.interact(close_r, Id::new(("tab_close", pid, t.id)), Sense::click());
                    let p = ui.painter();
                    if cr.hovered() {
                        p.rect_filled(close_r, 4.0, theme.hover.gamma_multiply(2.0));
                    }
                    p.text(close_r.center(), Align2::CENTER_CENTER, ph::X, FontId::proportional(12.0), if cr.hovered() { theme.text } else { theme.text_dim });
                    if cr.clicked() {
                        actions.push(Action::CloseTabAt { panel: pid, index: i });
                    }
                }
                if resp.clicked() {
                    actions.push(Action::ActivateTab { panel: pid, index: i });
                }
                if resp.middle_clicked() {
                    actions.push(Action::CloseTabAt { panel: pid, index: i });
                }
                resp.dnd_set_drag_payload(TabDrag { panel: pid, index: i });
                let resp = if sh.cfg.show_tooltips && !resp.dragged() { resp.on_hover_text(t.location.display().to_string()) } else { resp };
                resp.context_menu(|ui| context_menu::tab_menu_for(ui, sh, pid, i, n, Some(t)));
            }
        });

    // dragging a tab over this strip: show the insertion point; drop → move
    if let Some(drag) = egui::DragAndDrop::payload::<TabDrag>(ui.ctx()) {
        if let Some(p) = ui.ctx().pointer_latest_pos() {
            if strip.contains(p) && !tab_rects.is_empty() {
                let idx = tab_rects.iter().position(|r| p.x < r.center().x).unwrap_or(tab_rects.len());
                let x = if idx < tab_rects.len() { tab_rects[idx].left() - 1.0 } else { tab_rects[idx - 1].right() + 1.0 };
                let x = x.clamp(tabs_rect.left(), tabs_rect.right() + 2.0);
                ui.painter().vline(x, strip.y_range().shrink(5.0), Stroke::new(2.0, theme.accent));
                if ui.input(|i| i.pointer.any_released()) {
                    egui::DragAndDrop::clear_payload(ui.ctx());
                    if drag.panel == pid {
                        let to = if drag.index < idx { idx - 1 } else { idx };
                        if to != drag.index {
                            actions.push(Action::MoveTab { from: pid, index: drag.index, to: pid, to_index: to });
                        }
                    } else {
                        actions.push(Action::MoveTab { from: drag.panel, index: drag.index, to: pid, to_index: idx });
                    }
                }
            }
        }
        // floating label for the dragged tab
        if drag.panel == pid {
            if let (Some(p), Some(t)) = (ui.ctx().pointer_latest_pos(), panel.tabs.get(drag.index)) {
                let painter = ui.ctx().layer_painter(egui::LayerId::new(egui::Order::Tooltip, Id::new("tab_drag_preview")));
                let g = painter.layout_no_wrap(format!("{}  {}", ph::FOLDER, t.title()), FontId::proportional(12.5), theme.text);
                let r = Rect::from_min_size(p + vec2(12.0, 8.0), g.size() + vec2(16.0, 8.0));
                painter.rect(r, 5.0, theme.popup, Stroke::new(1.0, theme.accent), StrokeKind::Inside);
                painter.galley(r.min + vec2(8.0, 4.0), g, theme.text);
            }
        }
    }
    for a in actions {
        sh.act(a);
    }
}

// ================================================================================== header

struct Crumb {
    label: String,
    path: PathBuf,
    icon: Option<&'static str>,
}

fn crumbs(loc: &Path) -> Vec<Crumb> {
    let mut out = Vec::new();
    let home = dirs::home_dir();
    let rest: &Path = match home.as_deref() {
        Some(h) if loc.starts_with(h) && h != Path::new("/") => {
            out.push(Crumb { label: "Home".into(), path: h.to_path_buf(), icon: Some(ph::HOUSE) });
            loc.strip_prefix(h).unwrap_or(Path::new(""))
        }
        _ => {
            out.push(Crumb { label: String::new(), path: PathBuf::from("/"), icon: Some(ph::HARD_DRIVES) });
            loc.strip_prefix("/").unwrap_or(loc)
        }
    };
    let mut cur = out[0].path.clone();
    for c in rest.components() {
        cur.push(c.as_os_str());
        out.push(Crumb { label: c.as_os_str().to_string_lossy().into_owned(), path: cur.clone(), icon: None });
    }
    out
}

fn header_bar(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared, rect: Rect) {
    let theme = sh.theme;
    let tid = tab.id;
    let cy = rect.center().y;
    let bsz = vec2(26.0, 24.0);
    let mut x = rect.left() + 6.0;
    let mut next = |w: f32| {
        let r = Rect::from_center_size(egui::pos2(x + w / 2.0, cy), vec2(w, bsz.y));
        x += w + 1.0;
        r
    };

    let r = next(bsz.x);
    let b = icon_btn(ui, r, Id::new(("hdr_back", tid)), ph::ARROW_LEFT, tab.can_back(), false, theme);
    if tip(b, sh, "Back", Some(CommandId::GoBack)).clicked() {
        sh.run(CommandId::GoBack);
    }
    let r = next(bsz.x);
    let b = icon_btn(ui, r, Id::new(("hdr_fwd", tid)), ph::ARROW_RIGHT, tab.can_forward(), false, theme);
    if tip(b, sh, "Forward", Some(CommandId::GoForward)).clicked() {
        sh.run(CommandId::GoForward);
    }
    let r = next(bsz.x);
    let can_up = tab.location.parent().is_some();
    let b = icon_btn(ui, r, Id::new(("hdr_up", tid)), ph::ARROW_UP, can_up, false, theme);
    if tip(b, sh, "Up", Some(CommandId::GoUp)).clicked() {
        sh.run(CommandId::GoUp);
    }
    let r = next(18.0);
    let hist = icon_btn(ui, r, Id::new(("hdr_hist", tid)), ph::CARET_DOWN, tab.history.len() > 1, false, theme);
    let hist = tip(hist, sh, "Recent locations in this tab", None);
    egui::Popup::menu(&hist).show(|ui| {
        ui.set_min_width(220.0);
        let pos = tab.history_pos;
        for (i, p) in tab.history.iter().enumerate().rev() {
            let name = p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_else(|| p.display().to_string());
            let resp = ui.add(egui::Button::selectable(i == pos, format!("{}  {name}", ph::FOLDER)).right_text(RichText::new(p.parent().map(|q| q.display().to_string()).unwrap_or_default()).weak().small()));
            if resp.clicked() && i != pos {
                let cmd = if i < pos { CommandId::GoBack } else { CommandId::GoForward };
                for _ in 0..i.abs_diff(pos) {
                    sh.run(cmd);
                }
                ui.close();
            }
        }
    });

    // right side: panel menu and bookmark star
    let menu_r = Rect::from_center_size(egui::pos2(rect.right() - 6.0 - bsz.x / 2.0, cy), bsz);
    let star_r = menu_r.translate(vec2(-(bsz.x + 1.0), 0.0));
    let bookmarked = sh.user.is_bookmarked(&tab.location);
    let sb = ui.interact(star_r, Id::new(("hdr_star", tid)), Sense::click());
    {
        let p = ui.painter();
        if sb.hovered() {
            p.rect_filled(star_r, 4.0, theme.hover);
        }
        let (font, color) = if bookmarked {
            (FontId::new(15.0, icons::fill_family()), theme.accent)
        } else {
            (FontId::proportional(15.0), if sb.hovered() { theme.text } else { theme.text_dim })
        };
        p.text(star_r.center(), Align2::CENTER_CENTER, ph::STAR, font, color);
    }
    let sb = tip(sb, sh, if bookmarked { "Remove bookmark" } else { "Bookmark this folder" }, Some(CommandId::AddBookmark));
    if sb.clicked() {
        sh.act(if bookmarked { Action::RemoveBookmark(tab.location.clone()) } else { Action::AddBookmark(tab.location.clone()) });
    }
    let mb = icon_btn(ui, menu_r, Id::new(("hdr_menu", tid)), ph::DOTS_THREE_VERTICAL, true, false, theme);
    let mb = tip(mb, sh, "Panel options", None);
    egui::Popup::menu(&mb).show(|ui| panel_menu(ui, tab, sh));

    // breadcrumbs
    let area = Rect::from_x_y_ranges(x + 6.0..=star_r.left() - 6.0, rect.y_range().shrink(4.0));
    if area.width() > 30.0 {
        breadcrumbs(ui, tab, sh, area);
    }
}

fn breadcrumbs(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared, area: Rect) {
    let theme = sh.theme;
    let tid = tab.id;
    // empty area → GoTo
    let bg = ui.interact(area, Id::new(("crumbs_bg", tid)), Sense::click());
    if bg.hovered() {
        ui.painter().rect_filled(area, 4.0, theme.hover.gamma_multiply(0.6));
        ui.ctx().set_cursor_icon(CursorIcon::Text);
    }
    if bg.clicked() {
        sh.run(CommandId::GoTo);
    }
    let bg = tip(bg, sh, "Click to type a path", Some(CommandId::GoTo));
    bg.context_menu(|ui| crumb_menu(ui, sh, &tab.location));

    let font = FontId::proportional(13.0);
    let segs = crumbs(&tab.location);
    let sep_w = 14.0;
    let widths: Vec<f32> = segs
        .iter()
        .map(|s| {
            let tw = if s.label.is_empty() { 0.0 } else { ui.painter().layout_no_wrap(s.label.clone(), font.clone(), theme.text).size().x };
            tw + if s.icon.is_some() { 20.0 } else { 0.0 } + 12.0
        })
        .collect();
    let expanded_tag = tab.query.flatten;
    let tag_w = if expanded_tag { 76.0 } else { 0.0 };
    let avail = area.width() - tag_w - 4.0;
    let n = segs.len();
    // choose which segments to show: always first and last; fill from the end
    let ell_w = 26.0 + sep_w;
    let mut shown: Vec<usize> = vec![n - 1];
    let mut used = widths[n - 1] + if n > 1 { widths[0] + sep_w } else { 0.0 };
    let max_tail = if sh.cfg.compact_paths { 2 } else { usize::MAX };
    let mut collapsed = false;
    for i in (1..n.saturating_sub(1)).rev() {
        let need = widths[i] + sep_w;
        let reserve = if i > 1 { ell_w } else { 0.0 };
        if shown.len() < max_tail && used + need + reserve <= avail {
            shown.push(i);
            used += need;
        } else {
            collapsed = true;
            break;
        }
    }
    if n > 1 {
        shown.push(0);
    }
    shown.reverse();
    let first_shown_tail = if n > 1 { shown.get(1).copied().unwrap_or(n - 1) } else { 0 };
    let hidden: Vec<usize> = if collapsed { (1..first_shown_tail).collect() } else { Vec::new() };

    let painter = ui.painter_at(area);
    let mut x = area.left() + 2.0;
    let drag = egui::DragAndDrop::payload::<FileDrag>(ui.ctx());
    let mods = ui.input(|i| i.modifiers);
    for (j, &i) in shown.iter().enumerate() {
        if j > 0 {
            if j == 1 && !hidden.is_empty() {
                // ellipsis with a popup listing the collapsed segments
                painter.text(egui::pos2(x + sep_w / 2.0, area.center().y), Align2::CENTER_CENTER, ph::CARET_RIGHT, FontId::proportional(10.0), theme.text_dim);
                x += sep_w;
                let er = Rect::from_min_size(egui::pos2(x, area.top()), vec2(26.0, area.height()));
                let resp = ui.interact(er, Id::new(("crumb_ell", tid)), Sense::click());
                if resp.hovered() {
                    painter.rect_filled(er, 4.0, theme.hover);
                }
                painter.text(er.center(), Align2::CENTER_CENTER, "…", font.clone(), theme.text_dim);
                egui::Popup::menu(&resp).show(|ui| {
                    for &h in hidden.iter().rev() {
                        if ui.button(format!("{}  {}", ph::FOLDER, segs[h].label)).clicked() {
                            sh.act(Action::Navigate { tab: Some(tid), path: segs[h].path.clone(), dest: Destination::CurrentTab });
                            ui.close();
                        }
                    }
                });
                x += 26.0;
            }
            painter.text(egui::pos2(x + sep_w / 2.0, area.center().y), Align2::CENTER_CENTER, ph::CARET_RIGHT, FontId::proportional(10.0), theme.text_dim);
            x += sep_w;
        }
        let s = &segs[i];
        let last = i == n - 1;
        let w = widths[i].min(area.right() - x - tag_w).max(20.0);
        let r = Rect::from_min_size(egui::pos2(x, area.top()), vec2(w, area.height()));
        x += w;
        let resp = ui.interact(r, Id::new(("crumb", tid, i)), Sense::click());
        let drop_ok = drag.as_ref().is_some_and(|d| resp.contains_pointer() && views::can_drop(&d.paths, &s.path));
        if drop_ok {
            painter.rect(r, 4.0, theme.accent.gamma_multiply(0.25), Stroke::new(1.0, theme.accent), StrokeKind::Inside);
            if let Some(d) = resp.dnd_release_payload::<FileDrag>() {
                sh.act(DropOp::from_modifiers(&mods).action(d.paths.clone(), s.path.clone()));
            }
        } else if resp.hovered() {
            painter.rect_filled(r, 4.0, theme.hover);
        }
        let color = if last || resp.hovered() { theme.text } else { theme.text_dim };
        let mut tx = r.left() + 6.0;
        if let Some(ic) = s.icon {
            painter.text(egui::pos2(tx + 8.0, r.center().y), Align2::CENTER_CENTER, ic, FontId::proportional(14.0), color);
            tx += 20.0;
        }
        if !s.label.is_empty() {
            let g = painter.layout_job(views::details::plain_job(&s.label, color, &font, (r.right() - tx - 4.0).max(4.0)));
            painter.galley(egui::pos2(tx, r.center().y - g.size().y / 2.0), g, color);
        }
        if resp.clicked() && !last {
            sh.act(Action::Navigate { tab: Some(tid), path: s.path.clone(), dest: Destination::CurrentTab });
        }
        if resp.middle_clicked() {
            sh.act(Action::Navigate { tab: Some(tid), path: s.path.clone(), dest: Destination::BackgroundTab });
        }
        let resp = if sh.cfg.show_tooltips { resp.on_hover_text(s.path.display().to_string()) } else { resp };
        resp.context_menu(|ui| crumb_menu(ui, sh, &s.path));
    }
    if expanded_tag {
        let r = Rect::from_min_size(egui::pos2(x + 8.0, area.center().y - 9.0), vec2(tag_w - 12.0, 18.0));
        if r.right() <= area.right() {
            painter.rect_filled(r, 9.0, theme.accent.gamma_multiply(0.2));
            painter.text(r.center(), Align2::CENTER_CENTER, format!("{} expanded", ph::TREE_STRUCTURE), FontId::proportional(11.0), theme.accent);
        }
    }
}

fn crumb_menu(ui: &mut Ui, sh: &mut Shared, path: &Path) {
    if ui.button(format!("{}  Copy Path", ph::COPY)).clicked() {
        ui.ctx().copy_text(path.display().to_string());
        sh.act(Action::Toast("Copied path".into()));
        ui.close();
    }
    ui.separator();
    for (label, dest) in [
        ("Open In New Tab", Destination::NewTab),
        ("Open In Right Split", Destination::SplitRight),
        ("Open In Bottom Split", Destination::SplitBottom),
        ("Open In New Window", Destination::NewWindow),
    ] {
        if ui.button(label).clicked() {
            sh.act(Action::Navigate { tab: None, path: path.to_path_buf(), dest });
            ui.close();
        }
    }
    ui.separator();
    if ui.button(format!("{}  Bookmark", ph::STAR)).clicked() {
        sh.act(Action::AddBookmark(path.to_path_buf()));
        ui.close();
    }
}

fn panel_menu(ui: &mut Ui, tab: &Tab, sh: &mut Shared) {
    ui.set_min_width(230.0);
    let mode = if tab.query.flatten { ViewMode::Details } else { tab.prefs.mode };
    for (m, label, cmd) in [
        (ViewMode::Details, "Details", CommandId::ViewDetails),
        (ViewMode::List, "List", CommandId::ViewList),
        (ViewMode::Grid, "Icons", CommandId::ViewGrid),
        (ViewMode::Tree, "Tree", CommandId::ViewTree),
    ] {
        run_item(ui, sh, Some(mode == m), label, cmd);
    }
    ui.separator();
    ui.menu_button(format!("{}  Sort By", ph::SORT_ASCENDING), |ui| {
        ui.set_min_width(180.0);
        let s = tab.prefs.sort;
        for (k, label, cmd) in [
            (SortKey::Name, "Name", CommandId::SortByName),
            (SortKey::Size, "Size", CommandId::SortBySize),
            (SortKey::Modified, "Date Modified", CommandId::SortByModified),
            (SortKey::Type, "Type", CommandId::SortByType),
        ] {
            let l = if s.key == k { format!("{label}  {}", if s.ascending { "↑" } else { "↓" }) } else { label.to_string() };
            run_item(ui, sh, Some(s.key == k), &l, cmd);
        }
    });
    ui.menu_button(format!("{}  Group By", ph::ROWS), |ui| {
        ui.set_min_width(180.0);
        let g = tab.prefs.group;
        run_item(ui, sh, Some(g == GroupBy::None), "None", CommandId::GroupNone);
        run_item(ui, sh, Some(g == GroupBy::Type), "Type", CommandId::GroupByType);
        run_item(ui, sh, Some(g == GroupBy::Modified), "Date Modified", CommandId::GroupByDate);
        run_item(ui, sh, Some(g == GroupBy::Size), "Size", CommandId::GroupBySize);
    });
    ui.separator();
    run_item(ui, sh, Some(tab.query.flatten), "Expand Folder", CommandId::ToggleExpand);
    run_item(ui, sh, Some(sh.cfg.show_hidden), "Show Hidden Files", CommandId::ToggleHidden);
    run_item(ui, sh, Some(sh.cfg.show_extensions), "Show File Extensions", CommandId::ToggleExtensions);
    run_item(ui, sh, Some(tab.query.show_files), "Show Files", CommandId::ToggleFiles);
    run_item(ui, sh, Some(tab.query.show_folders), "Show Folders", CommandId::ToggleFolders);
    ui.separator();
    run_item(ui, sh, None, "Split Right", CommandId::SplitRight);
    run_item(ui, sh, None, "Split Bottom", CommandId::SplitBottom);
    run_item(ui, sh, None, "Close Panel", CommandId::ClosePanel);
    ui.separator();
    run_item(ui, sh, None, "Save View For Folder", CommandId::SaveFolderView);
    run_item(ui, sh, None, "Save View For Folder And Subfolders", CommandId::SaveFolderViewTree);
    run_item(ui, sh, None, "Reset Folder View", CommandId::ResetFolderView);
}

// ================================================================================== empty states

/// Draws an explanatory empty state when there is nothing to list. Returns true if drawn.
fn empty_state(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared, env: &ViewEnv, rect: Rect) -> bool {
    if !tab.visible.order.is_empty() {
        return false;
    }
    let theme = sh.theme;
    let has_entries = !tab.listing.entries.is_empty();
    enum Kind {
        Loading,
        Searching,
        Error(String),
        Empty,
        NoMatch,
    }
    let kind = match &tab.listing.state {
        ScanState::Error(m) if !has_entries => Kind::Error(m.clone()),
        ScanState::Loading | ScanState::Idle if !has_entries => Kind::Loading,
        ScanState::Partial if !has_entries => Kind::Searching,
        _ if !has_entries && !tab.query.flatten => Kind::Empty,
        _ => Kind::NoMatch,
    };

    views::background_interact(ui, sh, tab, rect, rect.min);
    views::drop_logic(ui, sh, tab, env, rect, None);
    views::rename_housekeeping(ui, sh, tab, &[]);
    if views::keyboard_allowed(ui, tab, env.focused) {
        views::handle_escape(ui, tab);
    }

    let mut constraints: Vec<String> = Vec::new();
    if !tab.query.text.trim().is_empty() {
        constraints.push(format!("name matches “{}”", tab.query.text.trim()));
    }
    if let Some(t) = &tab.query.types {
        constraints.push(if t.is_empty() { "no types selected".into() } else { format!("{} type{} selected", t.len(), if t.len() == 1 { "" } else { "s" }) });
    }
    if !tab.query.show_files {
        constraints.push("files hidden".into());
    }
    if !tab.query.show_folders {
        constraints.push("folders hidden".into());
    }
    if tab.query.flatten {
        constraints.push("searching all subfolders".into());
    }
    if !sh.cfg.show_hidden {
        constraints.push("hidden files not shown".into());
    }

    let (icon, title, sub, color): (&str, String, String, Color32) = match &kind {
        Kind::Loading => ("", "Loading…".into(), String::new(), theme.text_dim),
        Kind::Searching => ("", "Searching…".into(), constraints.join(" · "), theme.text_dim),
        Kind::Error(m) => (ph::WARNING_CIRCLE, "This folder can't be read".into(), m.clone(), theme.error),
        Kind::Empty => (ph::FOLDER_DASHED, "This folder is empty".into(), if sh.cfg.show_hidden { String::new() } else { "Hidden files are not shown".into() }, theme.text_dim),
        Kind::NoMatch => (ph::MAGNIFYING_GLASS, "No matching items".into(), constraints.join(" · "), theme.text_dim),
    };

    let center = egui::pos2(rect.center().x, rect.top() + (rect.height() * 0.38).max(60.0));
    let painter = ui.painter();
    if icon.is_empty() {
        let sr = Rect::from_center_size(center, vec2(22.0, 22.0));
        egui::Spinner::new().size(22.0).color(theme.accent).paint_at(ui, sr);
        ui.ctx().request_repaint();
    } else {
        painter.text(center, Align2::CENTER_CENTER, icon, FontId::proportional(40.0), color.gamma_multiply(0.8));
    }
    painter.text(center + vec2(0.0, 34.0), Align2::CENTER_CENTER, title, FontId::proportional(15.0), if matches!(kind, Kind::Error(_)) { theme.error } else { theme.text });
    if !sub.is_empty() {
        let g = painter.layout(sub, env.small.clone(), theme.text_dim, (rect.width() - 40.0).max(60.0));
        let mut job_pos = center + vec2(-g.size().x / 2.0, 52.0);
        job_pos.x = job_pos.x.max(rect.left() + 20.0);
        painter.galley(job_pos, g, theme.text_dim);
    }
    if matches!(kind, Kind::NoMatch) && (tab.query.flatten || !tab.query.text.is_empty() || tab.query.types.is_some() || !tab.query.show_files || !tab.query.show_folders) {
        let br = Rect::from_center_size(center + vec2(0.0, 90.0), vec2(120.0, 26.0));
        let resp = ui.interact(br, Id::new(("clear_filters", tab.id)), Sense::click());
        let fill = if resp.hovered() { theme.accent } else { theme.accent.gamma_multiply(0.8) };
        ui.painter().rect_filled(br, 5.0, fill);
        ui.painter().text(br.center(), Align2::CENTER_CENTER, "Clear filters", FontId::proportional(12.5), Color32::WHITE);
        if resp.clicked() {
            sh.run(CommandId::ClearFilter);
        }
    }
    true
}

// ================================================================================== footer

fn footer_bar(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared, rect: Rect, focused: bool) {
    let theme = sh.theme;
    let tid = tab.id;
    let cy = rect.center().y + 0.5;
    let font = FontId::proportional(12.5);

    // ---------------------------------------------------------------- filter box
    let box_w = (rect.width() * 0.36).clamp(110.0, 320.0);
    let fbox = Rect::from_min_size(egui::pos2(rect.left() + 6.0, cy - 11.0), vec2(box_w, 22.0));
    let fid = Id::new(("filter", tid));
    let has_focus = ui.ctx().memory(|m| m.has_focus(fid));
    ui.painter().rect(
        fbox,
        5.0,
        theme.bg,
        Stroke::new(1.0, if has_focus { theme.accent } else { theme.separator }),
        StrokeKind::Inside,
    );
    let active_filter = !tab.query.text.is_empty();
    ui.painter().text(
        egui::pos2(fbox.left() + 12.0, cy),
        Align2::CENTER_CENTER,
        ph::MAGNIFYING_GLASS,
        FontId::proportional(13.0),
        if active_filter || has_focus { theme.accent } else { theme.text_dim },
    );
    if tab.focus_filter {
        tab.focus_filter = false;
        let end = tab.query.text.chars().count();
        let mut st = egui::TextEdit::load_state(ui.ctx(), fid).unwrap_or_default();
        st.cursor.set_char_range(Some(CCursorRange::one(CCursor::new(end))));
        egui::TextEdit::store_state(ui.ctx(), fid, st);
        ui.ctx().memory_mut(|m| m.request_focus(fid));
    }
    // Down arrow leaves the filter for the list
    let mut to_list = false;
    if has_focus && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
        ui.ctx().memory_mut(|m| m.surrender_focus(fid));
        to_list = true;
    }
    let clear_w = if active_filter { 20.0 } else { 0.0 };
    let edit_r = Rect::from_min_max(egui::pos2(fbox.left() + 22.0, fbox.top()), egui::pos2(fbox.right() - 4.0 - clear_w, fbox.bottom()));
    let before = tab.query.text.clone();
    let out = ui
        .scope_builder(UiBuilder::new().max_rect(edit_r).layout(Layout::left_to_right(Align::Center)), |ui| {
            egui::TextEdit::singleline(&mut tab.query.text)
                .id(fid)
                .hint_text(RichText::new(if tab.query.flatten { "Search subfolders…" } else { "Filter…" }).color(theme.text_dim))
                .font(font.clone())
                .text_color(theme.text)
                .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(2, 2)))
                .desired_width(edit_r.width())
                .show(ui)
        })
        .inner;
    let resp = out.response.response;
    if tab.query.text != before {
        tab.visible_dirty = true;
        tab.scroll_to_cursor = true;
    }
    if resp.lost_focus() {
        let (esc, enter) = ui.input(|i| (i.key_pressed(Key::Escape), i.key_pressed(Key::Enter)));
        if esc && !tab.query.text.is_empty() {
            tab.query.text.clear();
            tab.visible_dirty = true;
            tab.scroll_to_cursor = true;
        }
        if enter {
            to_list = true;
        }
    }
    if to_list {
        put_cursor_on_first(tab);
    }
    if active_filter {
        let cr = Rect::from_center_size(egui::pos2(fbox.right() - 12.0, cy), vec2(18.0, 18.0));
        let c = icon_btn(ui, cr, Id::new(("filter_clear", tid)), ph::X, true, false, theme);
        if c.clicked() {
            tab.query.text.clear();
            tab.visible_dirty = true;
        }
    }

    // ---------------------------------------------------------------- toggles
    let mut x = fbox.right() + 4.0;
    let mut slot = || {
        let r = Rect::from_center_size(egui::pos2(x + 13.0, cy), vec2(24.0, 22.0));
        x += 26.0;
        r
    };
    let b = icon_btn(ui, slot(), Id::new(("f_expand", tid)), ph::TREE_STRUCTURE, true, tab.query.flatten, theme);
    if tip(b, sh, "Expand: search all subfolders", Some(CommandId::ToggleExpand)).clicked() {
        sh.run(CommandId::ToggleExpand);
    }
    let types_on = tab.query.types.is_some();
    let tb = icon_btn(ui, slot(), Id::new(("f_types", tid)), ph::FUNNEL, true, types_on, theme);
    let tb = tip(tb, sh, "Filter by type", Some(CommandId::TypeFilter));
    egui::Popup::from_toggle_button_response(&tb)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .width(280.0)
        .show(|ui| type_popup(ui, tab, sh));
    let fb = icon_btn(ui, slot(), Id::new(("f_folders", tid)), ph::FOLDER, true, !tab.query.show_folders, theme);
    if tip(fb, sh, if tab.query.show_folders { "Hide folders" } else { "Show folders" }, None).clicked() {
        tab.query.show_folders = !tab.query.show_folders;
        tab.visible_dirty = true;
    }
    let fb = icon_btn(ui, slot(), Id::new(("f_files", tid)), ph::FILE, true, !tab.query.show_files, theme);
    if tip(fb, sh, if tab.query.show_files { "Hide files" } else { "Show files" }, None).clicked() {
        tab.query.show_files = !tab.query.show_files;
        tab.visible_dirty = true;
    }
    let left_end = x + 6.0;

    // ---------------------------------------------------------------- right side (right to left)
    let mut rx = rect.right() - 6.0;
    // zoom / view popup
    let mode = if tab.query.flatten { ViewMode::Details } else { tab.prefs.mode };
    let pct = (((tab.prefs.zoom - 16.0) / (256.0 - 16.0)) * 100.0).round().clamp(0.0, 100.0) as i32;
    let ztext = format!("{} {pct}%", mode_icon(mode));
    let zg = ui.painter().layout_no_wrap(ztext, FontId::proportional(11.5), Color32::WHITE);
    let zr = Rect::from_min_max(egui::pos2(rx - zg.size().x - 14.0, cy - 10.0), egui::pos2(rx, cy + 10.0));
    rx = zr.left() - 8.0;
    let zresp = ui.interact(zr, Id::new(("f_zoom", tid)), Sense::click());
    ui.painter().rect_filled(zr, 4.0, if zresp.hovered() { theme.accent } else { theme.accent.gamma_multiply(0.85) });
    ui.painter().galley(zr.center() - zg.size() / 2.0, zg, Color32::WHITE);
    let zresp = tip(zresp, sh, "View and zoom", None);
    egui::Popup::from_toggle_button_response(&zresp)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .width(190.0)
        .show(|ui| view_popup(ui, tab, sh));

    // counts
    let (tot_dirs, tot_files) = tab.listing.entries.iter().fold((0usize, 0usize), |(d, f), e| if e.is_dir() { (d + 1, f) } else { (d, f + 1) });
    let filtered = tab.query.types.is_some() || !tab.query.text.trim().is_empty();
    let fmt = |v: usize, t: usize| if filtered && v != t { format!("{v}/{t}") } else { v.to_string() };
    right_label(ui, &mut rx, left_end, cy, format!("{}  {}", ph::FILE, fmt(tab.visible.n_files, tot_files)), theme.text_dim, font.clone());
    let r = right_label(ui, &mut rx, left_end, cy, format!("{}  {}", ph::FOLDER, fmt(tab.visible.n_dirs, tot_dirs)), theme.text_dim, font.clone());
    rx = r.left() - 14.0;

    // selection
    if !tab.selection.is_empty() {
        let bytes = selection_bytes(ui, tab, sh);
        let n = tab.selection.len();
        let mut text = if bytes > 0 { format!("{n} selected · {}", crate::query::format_size(bytes)) } else { format!("{n} selected") };
        let hidden = tab.hidden_selection_count();
        if hidden > 0 {
            text.push_str(&format!(" ({hidden} hidden by filter)"));
        }
        right_label(ui, &mut rx, left_end, cy, text, theme.text, font.clone());
    }

    // scan state
    match &tab.listing.state {
        ScanState::Loading | ScanState::Partial => {
            let label = if tab.listing.state == ScanState::Partial {
                format!("Scanning… {}", tab.listing.entries.len())
            } else {
                "Loading…".to_string()
            };
            let r = right_label(ui, &mut rx, left_end, cy, label, theme.text_dim, font.clone());
            let sr = Rect::from_center_size(egui::pos2(r.left() - 10.0, cy), vec2(12.0, 12.0));
            if sr.left() > left_end {
                egui::Spinner::new().size(12.0).color(theme.accent).paint_at(ui, sr);
            }
            rx = sr.left() - 12.0;
            let _ = rx;
        }
        ScanState::Error(m) if !tab.listing.entries.is_empty() => {
            let short: String = m.chars().take(48).collect();
            right_label(ui, &mut rx, left_end, cy, format!("{}  {short}", ph::WARNING_CIRCLE), theme.error, font.clone());
        }
        _ => {}
    }
    if tab.listing.error_count > 0 {
        let n = tab.listing.error_count;
        let r = right_label(ui, &mut rx, left_end, cy, format!("{}  {n} error{}", ph::WARNING, if n == 1 { "" } else { "s" }), theme.warning, font.clone());
        if sh.cfg.show_tooltips {
            ui.interact(r, Id::new(("f_errs", tid)), Sense::hover())
                .on_hover_text("Some items could not be read (permission denied or vanished during the scan)");
        }
    }
    let _ = focused;
}

/// Paint a label right-aligned at `*rx` (moving `*rx` left); hidden if it would overlap `left_end`.
fn right_label(ui: &Ui, rx: &mut f32, left_end: f32, cy: f32, text: String, color: Color32, font: FontId) -> Rect {
    let g = ui.painter().layout_no_wrap(text, font, color);
    let r = Rect::from_min_size(egui::pos2(*rx - g.size().x, cy - g.size().y / 2.0), g.size());
    if r.left() > left_end {
        ui.painter().galley(r.min, g, color);
    }
    *rx = r.left() - 12.0;
    r
}

fn mode_icon(m: ViewMode) -> &'static str {
    match m {
        ViewMode::Details => ph::ROWS,
        ViewMode::List => ph::COLUMNS,
        ViewMode::Grid => ph::SQUARES_FOUR,
        ViewMode::Tree => ph::TREE_VIEW,
    }
}

/// Put the cursor on the first visible item if it is not on a visible one (filter → list).
fn put_cursor_on_first(tab: &mut Tab) {
    let entries = &tab.listing.entries;
    let visible_has_cursor = tab
        .cursor
        .as_deref()
        .is_some_and(|c| tab.visible.order.iter().any(|&i| entries.get(i).is_some_and(|e| e.path == c)));
    if !visible_has_cursor {
        if let Some(e) = tab.visible.order.first().and_then(|&i| entries.get(i)) {
            let p = e.path.clone();
            tab.cursor = Some(p.clone());
            tab.selection = [p.clone()].into_iter().collect();
            tab.anchor = Some(p);
        }
    }
    tab.scroll_to_cursor = true;
}

#[derive(Clone, Copy)]
struct SelCache {
    key: (usize, usize, u64),
    bytes: u64,
}

/// Total size of the selected items (files + known folder sizes), cached until the selection changes.
fn selection_bytes(ui: &Ui, tab: &Tab, sh: &Shared) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut x = 0u64;
    for p in &tab.selection {
        let mut h = std::collections::hash_map::DefaultHasher::new();
        p.hash(&mut h);
        x ^= h.finish();
    }
    let key = (std::sync::Arc::as_ptr(&tab.listing.entries) as usize, tab.selection.len(), x);
    let id = Id::new(("sel_bytes", tab.id));
    if let Some(c) = ui.ctx().data(|d| d.get_temp::<SelCache>(id)) {
        if c.key == key {
            return c.bytes;
        }
    }
    let mut bytes = 0u64;
    for e in tab.listing.entries.iter() {
        if tab.selection.contains(&e.path) {
            bytes += if e.is_dir() { sh.dirs.stats(&e.path).map(|s| s.bytes).unwrap_or(0) } else { e.size.unwrap_or(0) };
        }
    }
    ui.ctx().data_mut(|d| d.insert_temp(id, SelCache { key, bytes }));
    bytes
}

fn type_popup(ui: &mut Ui, tab: &mut Tab, sh: &Shared) {
    let theme = sh.theme;
    let sid = Id::new(("type_search", tab.id));
    let mut search: String = ui.ctx().data(|d| d.get_temp(sid)).unwrap_or_default();
    let n_types = tab.visible.type_counts.len();
    let r = ui.add(
        egui::TextEdit::singleline(&mut search)
            .id(Id::new(("type_search_edit", tab.id)))
            .hint_text(format!("{}  Filter {n_types} types…", ph::MAGNIFYING_GLASS))
            .desired_width(f32::INFINITY),
    );
    if !r.has_focus() && search.is_empty() && !ui.ctx().memory(|m| m.focused().is_some()) {
        r.request_focus();
    }
    ui.ctx().data_mut(|d| d.insert_temp(sid, search.clone()));
    ui.horizontal(|ui| {
        if ui.small_button("Select all").clicked() {
            tab.query.types = None;
            tab.visible_dirty = true;
        }
        if ui.small_button("Select none").clicked() {
            tab.query.types = Some(BTreeSet::new());
            tab.visible_dirty = true;
        }
    });
    ui.separator();
    let all: BTreeSet<String> = tab.visible.type_counts.iter().map(|(e, _)| e.clone()).collect();
    let q = search.to_lowercase();
    let mut toggle: Option<String> = None;
    egui::ScrollArea::vertical().max_height(320.0).auto_shrink([false, true]).show(ui, |ui| {
        if tab.visible.type_counts.is_empty() {
            ui.label(RichText::new("No types in this folder").color(theme.text_dim));
        }
        for (ext, count) in &tab.visible.type_counts {
            let label = icons::type_label_ext(ext);
            let shown_ext = if ext == "/" || ext.is_empty() { String::new() } else { format!(".{ext}") };
            if !q.is_empty() && !label.to_lowercase().contains(&q) && !ext.contains(&q) {
                continue;
            }
            let checked = tab.query.types.as_ref().is_none_or(|s| s.contains(ext));
            let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 22.0), Sense::click());
            let p = ui.painter();
            if resp.hovered() {
                p.rect_filled(r, 4.0, theme.hover);
            }
            let cb = Rect::from_center_size(egui::pos2(r.left() + 12.0, r.center().y), vec2(13.0, 13.0));
            if checked {
                p.rect_filled(cb, 3.0, theme.accent);
                p.text(cb.center(), Align2::CENTER_CENTER, ph::CHECK, FontId::proportional(10.0), Color32::WHITE);
            } else {
                p.rect_stroke(cb, 3.0, Stroke::new(1.0, theme.text_dim), StrokeKind::Inside);
            }
            let tr = p.text(egui::pos2(r.left() + 26.0, r.center().y), Align2::LEFT_CENTER, &label, FontId::proportional(12.5), theme.text);
            p.text(egui::pos2(tr.right() + 6.0, r.center().y), Align2::LEFT_CENTER, shown_ext, FontId::proportional(11.0), theme.text_dim);
            p.text(egui::pos2(r.right() - 6.0, r.center().y), Align2::RIGHT_CENTER, count.to_string(), FontId::proportional(11.5), theme.text_dim);
            if resp.clicked() {
                toggle = Some(ext.clone());
            }
        }
    });
    if let Some(ext) = toggle {
        let mut set = tab.query.types.clone().unwrap_or_else(|| all.clone());
        if !set.remove(&ext) {
            set.insert(ext);
        }
        tab.query.types = if all.is_subset(&set) { None } else { Some(set) };
        tab.visible_dirty = true;
    }
}

fn view_popup(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared) {
    let theme = sh.theme;
    let mode = if tab.query.flatten { ViewMode::Details } else { tab.prefs.mode };
    for (m, label, cmd) in [
        (ViewMode::Details, "Details", CommandId::ViewDetails),
        (ViewMode::List, "List", CommandId::ViewList),
        (ViewMode::Grid, "Icons", CommandId::ViewGrid),
        (ViewMode::Tree, "Tree", CommandId::ViewTree),
    ] {
        let (r, resp) = ui.allocate_exact_size(vec2(ui.available_width(), 24.0), Sense::click());
        let p = ui.painter();
        let sel = m == mode;
        if sel {
            p.rect_filled(r, 4.0, theme.selection);
        } else if resp.hovered() {
            p.rect_filled(r, 4.0, theme.hover);
        }
        let c = if sel { theme.selection_text } else { theme.text };
        p.text(egui::pos2(r.left() + 14.0, r.center().y), Align2::CENTER_CENTER, mode_icon(m), FontId::proportional(14.0), c);
        p.text(egui::pos2(r.left() + 30.0, r.center().y), Align2::LEFT_CENTER, label, FontId::proportional(12.5), c);
        let sc = sh.shortcut(cmd);
        p.text(egui::pos2(r.right() - 8.0, r.center().y), Align2::RIGHT_CENTER, sc, FontId::proportional(11.0), if sel { c } else { theme.text_dim });
        if resp.clicked() {
            sh.run(cmd);
        }
    }
    ui.separator();
    ui.horizontal(|ui| {
        ui.label(RichText::new(ph::MAGNIFYING_GLASS_MINUS).color(theme.text_dim));
        let mut z = tab.prefs.zoom;
        ui.spacing_mut().slider_width = 120.0;
        let r = ui.add(egui::Slider::new(&mut z, 16.0..=256.0).logarithmic(true).show_value(false));
        ui.label(RichText::new(ph::MAGNIFYING_GLASS_PLUS).color(theme.text_dim));
        if r.changed() {
            tab.prefs.zoom = z.round();
            tab.prefs_dirty = true;
        }
    });
    ui.label(RichText::new(format!("Icon size {} px", tab.prefs.zoom.round())).small().color(theme.text_dim));
}
