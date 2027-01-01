//! One panel: tab strip (part of the window header bar for the top row of panels: drag to move
//! the window, window controls at the outer edges; one tab shows as a centered title, several
//! as tabs that can be dragged to reorder/move/split, middle-click closed, + button, tab menu),
//! location bar (back/forward/up/history, Nautilus-style path bar, View & Sort popover button,
//! bookmark toggle, panel menu), the active view, and the footer (filter box, expand toggle,
//! type filter popup, folder/file counts, selection size).

use crate::commands::{Action, CommandId};
use crate::config::NewFolderView;
use crate::model::{GroupBy, ScanState, SortKey, ViewMode};
use crate::ui::chrome::{self, BUTTON};
use crate::ui::tips::{Tip, with_cut};
use crate::ui::views::{self, ViewEnv};
use crate::ui::{
    FileDrag, Shared, TabDrag, Theme, context_menu,
    dialogs::accent_button,
    glass, icons,
    menu::{self, Row},
};
use crate::workspace::{Destination, Edge, Field, Panel, Tab};
use egui::accesskit::Role;
use egui::text::{CCursor, CCursorRange};
use egui::{
    Align, Align2, Color32, CursorIcon, FontId, Id, Key, Layout, Modifiers, Pos2, Rect, Response,
    RichText, Sense, Stroke, StrokeKind, Ui, UiBuilder, WidgetInfo, WidgetType, pos2, vec2,
};
use egui_phosphor::regular as ph;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

/// Tab strip height (the window header bar for the top row of panels).
pub const STRIP_H: f32 = chrome::HEADER_H;
/// Location bar height.
const LOC_H: f32 = chrome::TOOLBAR_H;
const FOOTER_H: f32 = 38.0;
/// Height of a tab in the strip.
const TAB_H: f32 = 34.0;
/// Seconds a file drag must rest on a background tab before that tab opens.
const TAB_SPRING_SECS: f64 = 0.7;

/// What a panel contributes to the window header (see `workspace_view::header_role`).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct HeaderRole {
    /// The strip is part of the window header bar: empty space drags the window.
    pub window: bool,
    /// Draw the left window controls (`Theme::window_buttons_left`) at the strip's left edge.
    pub left_controls: bool,
    /// Draw the right window controls at the strip's right edge.
    pub right_controls: bool,
    /// Draw the sidebar toggle + main menu (the sidebar, which normally has them, is hidden).
    pub app_buttons: bool,
    pub close_panel: bool,
}

pub fn show(
    outer: &mut egui::Ui,
    panel: &mut Panel,
    sh: &mut Shared,
    focused: bool,
    role: HeaderRole,
) {
    let ui = &mut *outer;
    let rect = ui.max_rect();
    let pid = panel.id;
    let theme = sh.theme;

    // Any press inside the panel focuses it (before other actions of this frame).
    if !focused {
        let press = ui.input(|i| {
            if i.pointer.any_pressed() {
                i.pointer.interact_pos()
            } else {
                None
            }
        });
        if let Some(p) = press
            && rect.contains(p)
            && ui.ctx().layer_id_at(p) == Some(ui.layer_id())
        {
            sh.act(Action::FocusPanel(pid));
        }
    }

    let strip = Rect::from_min_size(rect.min, vec2(rect.width(), STRIP_H));
    let header = Rect::from_min_size(pos2(rect.left(), strip.bottom()), vec2(rect.width(), LOC_H));
    let repository = super::source_control::get(ui.ctx(), sh.cfg, &panel.tab().location);
    let footer_height = FOOTER_H + if repository.is_some() { 24.0 } else { 0.0 };
    let footer = Rect::from_min_max(
        pos2(
            rect.left(),
            (rect.bottom() - footer_height).max(header.bottom()),
        ),
        rect.max,
    );
    let content = Rect::from_min_max(
        pos2(rect.left(), header.bottom()),
        pos2(rect.right(), footer.top()),
    );

    // Backgrounds and window controls are never dimmed: the header must read as one bar.
    let mut base = outer.new_child(UiBuilder::new().max_rect(rect).id_salt(("panel_base", pid)));
    base.set_clip_rect(rect.intersect(base.clip_rect()));
    let ctx = base.ctx().clone();
    let painter = base.painter().clone();
    let title_bg = chrome::title_bg(theme);
    painter.rect_filled(strip, chrome::corners(&ctx, strip), title_bg);
    painter.rect_filled(header, 0.0, chrome::header_bg(theme));
    painter.rect_filled(content, chrome::corners(&ctx, content), theme.bg);
    painter.rect_filled(footer, chrome::corners(&ctx, footer), title_bg);
    painter.hline(
        header.x_range(),
        header.bottom() - 0.5,
        Stroke::new(1.0, theme.separator),
    );
    painter.hline(
        footer.x_range(),
        footer.top() + 0.5,
        Stroke::new(1.0, theme.separator),
    );
    let tabs_area = header_edges(&mut base, sh, role, strip);

    let mut ui = base.new_child(UiBuilder::new().max_rect(rect).id_salt(("panel", pid)));
    let dimmed = (!focused).then(|| {
        let opacity = sh.cfg.inactive_panel_opacity.clamp(0.25, 1.0);
        glass::Dimmed::start(&mut ui, opacity)
    });

    tab_strip(&mut ui, panel, sh, focused, role, strip, tabs_area);

    let tab = panel.tab_mut();
    header_bar(&mut ui, tab, sh, header);

    {
        let mut cui = ui.new_child(
            UiBuilder::new()
                .max_rect(content)
                .layout(Layout::top_down(Align::Min))
                .id_salt("content"),
        );
        cui.set_clip_rect(content.intersect(ui.clip_rect()));
        let env = ViewEnv::new(&cui, sh, tab, focused, pid);
        tab.scrolled = None;
        if tab.free_active()
            || tab.columns_active()
            || !empty_state(&mut cui, tab, sh, &env, content)
        {
            if tab.query.flatten {
                views::details::show_with(&mut cui, tab, sh, &env);
            } else {
                match tab.prefs.mode {
                    ViewMode::Details => views::details::show_with(&mut cui, tab, sh, &env),
                    ViewMode::List => views::list::show_with(&mut cui, tab, sh, &env),
                    ViewMode::Grid => views::grid::show_with(&mut cui, tab, sh, &env),
                    ViewMode::Columns => views::columns::show_with(&mut cui, tab, sh, &env),
                    ViewMode::Tree => views::tree::show_with(&mut cui, tab, sh, &env),
                }
            }
        }
        views::say_cursor(&cui, sh, tab, focused);
    }

    // (there may be no files to scroll)
    tab.jump = None;

    let controls = Rect::from_min_max(
        pos2(
            footer.left(),
            (footer.bottom() - FOOTER_H).max(footer.top()),
        ),
        footer.max,
    );
    if let Some(repo) = repository {
        let status_rect = Rect::from_min_max(
            footer.min + vec2(8.0, 0.0),
            pos2(footer.right() - 8.0, controls.top()),
        );
        ui.scope_builder(
            UiBuilder::new()
                .max_rect(status_rect)
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                ui.add(
                    egui::Label::new(
                        RichText::new(repo.summary())
                            .size(sh.cfg.ui_font_size * 0.9)
                            .color(theme.text_dim),
                    )
                    .truncate()
                    .show_tooltip_when_elided(false),
                )
                .on_hover_text(super::dialogs::no_lone_word(&repo.tooltip()));
            },
        );
    }
    footer_bar(&mut ui, tab, sh, controls, focused);
    if let Some(dimmed) = dimmed {
        dimmed.finish(&ui);
    }
    views::paint_drag_preview(ui.ctx(), theme, sh.cfg.drop_action, pid);
    drop(ui);
    drop(base);
    outer.advance_cursor_after_rect(rect);
}

/// Window controls and app buttons at the strip's edges; returns the x range left for tabs.
fn header_edges(ui: &mut Ui, sh: &mut Shared, role: HeaderRole, strip: Rect) -> (f32, f32) {
    let theme = sh.theme;
    let cy = strip.center().y;
    let mut left = strip.left() + 8.0;
    if role.left_controls {
        let x = chrome::window_controls(ui, theme, &theme.window_buttons_left, left, cy);
        if x > left {
            left = x + 8.0;
        }
    }
    if role.app_buttons {
        left = chrome::app_buttons(ui, sh, left, cy, true) + 8.0;
    }
    let mut right = strip.right() - 8.0;
    if role.right_controls {
        let w = chrome::controls_width(&theme.window_buttons_right);
        if w > 0.0 {
            chrome::window_controls(ui, theme, &theme.window_buttons_right, right - w, cy);
            right -= w + 8.0;
        }
    }
    if role.right_controls {
        let menu = Rect::from_center_size(pos2(right - BUTTON / 2.0, cy), vec2(BUTTON, BUTTON));
        chrome::main_menu_button(ui, sh, menu);
        right = menu.left() - 4.0;
    }
    (left, right.max(left))
}

// ================================================================================== small widgets

/// Flat icon button painted in `rect`.
fn icon_btn(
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
    chrome::name_button(&resp, enabled, active);
    let p = ui.painter();
    let pressed = resp.is_pointer_button_down_on();
    if active == Some(true) {
        p.rect_filled(rect, theme.round(6.0), theme.accent.gamma_multiply(0.18));
    } else if let Some(c) =
        chrome::button_fill(theme, enabled && resp.hovered(), enabled && pressed)
    {
        p.rect_filled(rect, theme.round(6.0), c);
    }
    let color = if !enabled {
        theme.text_dim.gamma_multiply(0.45)
    } else if active == Some(true) {
        theme.accent
    } else if resp.hovered() {
        theme.text
    } else {
        theme.text_dim
    };
    p.text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph,
        FontId::proportional(16.0),
        color,
    );
    resp
}

fn tip(resp: Response, sh: &Shared, text: &str, cmd: Option<CommandId>) -> Response {
    let resp = resp.named(text);
    if !sh.cfg.show_tooltips {
        return resp;
    }
    let sc = cmd.map(|c| sh.shortcut(c)).unwrap_or_default();
    if sc.is_empty() {
        resp.tip(text)
    } else {
        resp.tip(format!("{text}  ({sc})"))
    }
}

fn body_font(ui: &Ui) -> FontId {
    egui::TextStyle::Body.resolve(ui.style())
}

// ================================================================================== tab strip

#[allow(clippy::too_many_arguments)]
/// A tab chip `r` showing `t` as a drop target. Files dragged inside Filespace drop into its
/// folder (same handling as the sidebar: a Trash tab trashes restorably); every visible chip
/// is also recorded for drops from other apps ([`crate::ui::drop_tab_id`]). Returns whether a
/// drag is over the chip.
fn tab_drop_target(
    ui: &Ui,
    sh: &mut Shared,
    pid: crate::workspace::PanelId,
    t: &Tab,
    r: Rect,
    drag: Option<&FileDrag>,
    mods: &Modifiers,
) -> bool {
    // every visible chip is recorded, so a drop from another app can be hit-tested at
    // release even when the pointer reached the chip within the same frame
    let visible = r.intersect(ui.clip_rect());
    if visible.is_positive() {
        ui.ctx().data_mut(|d| {
            d.get_temp_mut_or_default::<Vec<crate::ui::DropTab>>(crate::ui::drop_tab_id())
                .push(crate::ui::DropTab {
                    panel: pid,
                    tab: t.id,
                    rect: visible,
                    location: t.location.clone(),
                })
        });
    }
    if !ui.rect_contains_pointer(r) {
        return false;
    }
    let external = ui.input(|i| !i.raw.hovered_files.is_empty());
    if drag.is_none() && !external {
        return false;
    }
    let virtual_dir = crate::fs::starred::is_virtual(&t.location)
        || (external && crate::fs::trash::is_trash_dir(&t.location));
    if !virtual_dir && drag.is_none_or(|d| views::can_drop(&d.paths, &t.location)) {
        let accent = sh.theme.accent;
        ui.painter().rect(
            r,
            8.0,
            accent.gamma_multiply(0.25),
            Stroke::new(1.0, accent),
            StrokeKind::Inside,
        );
        if let Some(d) = drag
            && ui.input(|i| i.pointer.primary_released())
        {
            egui::DragAndDrop::clear_payload(ui.ctx());
            sh.drop_paths(d.paths.clone(), t.location.clone(), mods);
        }
    }
    true
}

fn tab_strip(
    ui: &mut Ui,
    panel: &mut Panel,
    sh: &mut Shared,
    focused: bool,
    role: HeaderRole,
    strip: Rect,
    area: (f32, f32),
) {
    let theme = sh.theme;
    let pid = panel.id;
    let n = panel.tabs.len();
    let font = body_font(ui);
    let cy = strip.center().y;
    let active = panel.active;

    let mut end = area.1;
    if role.close_panel {
        let close = Rect::from_center_size(pos2(end - BUTTON / 2.0, cy), vec2(BUTTON, BUTTON));
        if tip(
            icon_btn(
                ui,
                close,
                Id::new(("pane_close", pid)),
                ph::X,
                true,
                None,
                theme,
            ),
            sh,
            "Close split pane",
            Some(CommandId::ClosePanel),
        )
        .clicked()
        {
            sh.act(Action::FocusPanel(pid));
            sh.run(CommandId::ClosePanel);
        }
        end = close.left() - 4.0;
    }
    let plus = Rect::from_center_size(pos2(end - BUTTON / 2.0, cy), vec2(BUTTON, BUTTON));
    let (left, right) = (area.0, plus.left() - 6.0);

    // empty strip space (behind the tabs): window drag + double-click maximize in the window
    // header, double-click → new tab elsewhere; right-click → tab menu for the active tab
    let bg_rect = Rect::from_x_y_ranges(left..=right.max(left), strip.y_range());
    let er = ui.interact(
        bg_rect,
        Id::new(("tabstrip_bg", pid)),
        Sense::click_and_drag(),
    );
    if role.window && chrome::csd() {
        chrome::handle_window_drag(ui, &er);
    } else if er.double_clicked() {
        sh.run(CommandId::NewTab);
    }
    menu::context(&er, |ui| {
        context_menu::tab_menu_for(ui, sh, pid, active, n, panel.tabs.get(active))
    });

    let pr = icon_btn(
        ui,
        plus,
        Id::new(("tab_plus", pid)),
        ph::PLUS,
        true,
        None,
        theme,
    );
    if tip(pr, sh, "New tab", Some(CommandId::NewTab)).clicked() {
        sh.run(CommandId::NewTab);
    }

    let titles: Vec<String> = panel
        .tabs
        .iter()
        .map(|t| {
            if t.query.flatten {
                format!("{} […]", t.title())
            } else {
                t.title()
            }
        })
        .collect();
    let mut tab_rects: Vec<Rect> = Vec::with_capacity(n);
    let mut actions: Vec<Action> = Vec::new();
    let avail = (right - left).max(40.0);

    let file_drag = egui::DragAndDrop::payload::<FileDrag>(ui.ctx());
    let mods = ui.input(|i| i.modifiers);
    if n == 1 {
        // a single tab reads as the window title (like an autohiding AdwTabBar)
        let t = &panel.tabs[0];
        let title_font = FontId::proportional(font.size + 0.5);
        let lock_w = if t.locked { 20.0 } else { 0.0 };
        let width = (avail - 24.0 - lock_w).max(8.0);
        let text = super::file_labels::plain(
            ui.ctx(),
            &titles[0],
            &title_font,
            width,
            sh.cfg.long_names,
            titles[0].len(),
        );
        let g = ui.painter().layout_job(views::details::plain_job(
            &text,
            theme.text,
            &title_font,
            width,
        ));
        let w = (g.size().x + 24.0 + lock_w).min(avail);
        let cx = strip
            .center()
            .x
            .clamp(left + w / 2.0, (right - w / 2.0).max(left + w / 2.0));
        let r = Rect::from_center_size(pos2(cx, cy), vec2(w, TAB_H));
        tab_rects.push(r);
        let resp = ui.interact(r, Id::new(("tab", pid, t.id)), Sense::click_and_drag());
        resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, true, true, &titles[0])
        });
        if role.window && chrome::csd() {
            chrome::handle_window_drag(ui, &resp);
        } else {
            resp.dnd_set_drag_payload(TabDrag {
                panel: pid,
                index: 0,
            });
        }
        let p = ui.painter();
        if focused && !role.window {
            p.rect_filled(r, theme.round(8.0), theme.text.gamma_multiply(0.06));
        }
        tab_drop_target(ui, sh, pid, t, r, file_drag.as_deref(), &mods);
        let p = ui.painter();
        let fg = if focused || !role.window {
            theme.text
        } else {
            theme.text_dim
        };
        let tx = r.left() + 12.0;
        p.galley(pos2(tx, cy - g.size().y / 2.0), g.clone(), fg);
        if t.locked {
            p.text(
                pos2(tx + g.size().x + 12.0, cy),
                Align2::CENTER_CENTER,
                ph::LOCK_SIMPLE,
                FontId::proportional(13.0),
                theme.text_dim,
            );
        }
        if resp.middle_clicked() {
            actions.push(Action::CloseTabAt {
                panel: pid,
                index: 0,
            });
        }
        let resp = if sh.cfg.show_tooltips && !resp.dragged() {
            resp.tip(t.location.display().to_string())
        } else {
            resp
        };
        menu::context(&resp, |ui| {
            context_menu::tab_menu_for(ui, sh, pid, 0, n, Some(t))
        });
    } else {
        let mut widths: Vec<f32> = titles
            .iter()
            .zip(&panel.tabs)
            .map(|(s, t)| {
                let tw = ui
                    .painter()
                    .layout_no_wrap(s.clone(), font.clone(), theme.text)
                    .size()
                    .x;
                (tw + 34.0 + 34.0 + if t.locked { 18.0 } else { 0.0 }).clamp(120.0, 240.0)
            })
            .collect();
        let total: f32 = widths.iter().sum::<f32>() + 4.0 * (n as f32 - 1.0);
        if total > avail {
            let w = ((avail - 4.0 * (n as f32 - 1.0)) / n as f32)
                .floor()
                .max(88.0);
            widths.iter_mut().for_each(|x| *x = x.min(w));
        }
        let total: f32 = widths.iter().sum::<f32>() + 4.0 * (n as f32 - 1.0);
        let tabs_rect =
            Rect::from_min_size(pos2(left, strip.top()), vec2(total.min(avail), STRIP_H));
        let last_active_id = Id::new(("tab_last_active", pid));
        let scroll_active = ui.ctx().data(|d| d.get_temp::<usize>(last_active_id)) != Some(active);
        ui.ctx().data_mut(|d| d.insert_temp(last_active_id, active));

        let now = ui.input(|i| i.time);
        let spring_id = Id::new(("tab_spring", pid));
        let mut spring_target = None;

        let mut sui = ui.new_child(UiBuilder::new().max_rect(tabs_rect).id_salt("tabs"));
        sui.style_mut().always_scroll_the_only_direction = true;
        egui::ScrollArea::horizontal()
            .id_salt(("tab_scroll", pid))
            .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::AlwaysHidden)
            .scroll_source(egui::scroll_area::ScrollSource::MOUSE_WHEEL)
            .auto_shrink([false, false])
            .show_viewport(&mut sui, |ui, _vp| {
                let origin = ui.max_rect().min;
                ui.set_min_size(vec2(total, STRIP_H));
                let mut x = 0.0;
                for i in 0..n {
                    let w = widths[i];
                    let r = Rect::from_min_size(
                        origin + vec2(x, (STRIP_H - TAB_H) / 2.0),
                        vec2(w, TAB_H),
                    );
                    x += w + 4.0;
                    tab_rects.push(r);
                    let t = &panel.tabs[i];
                    let is_active = i == active;
                    let resp = ui.interact(r, Id::new(("tab", pid, t.id)), Sense::click_and_drag());
                    resp.widget_info(|| {
                        egui::WidgetInfo::selected(
                            egui::WidgetType::SelectableLabel,
                            true,
                            is_active,
                            &titles[i],
                        )
                    });
                    // geometric hover: `resp.hovered()` turns false once the pointer is over the close
                    // button (a separate widget on top), which would hide the button under the pointer
                    let tab_hovered = ui.rect_contains_pointer(r)
                        && egui::DragAndDrop::payload::<TabDrag>(ui.ctx()).is_none();
                    if is_active && scroll_active {
                        ui.scroll_to_rect(r, None);
                    }
                    let p = ui.painter();
                    if is_active {
                        let strength = if focused { 0.12 } else { 0.08 };
                        chrome::paint_button(ui, theme, r, 8.0, strength, &resp);
                    } else if tab_hovered {
                        p.rect_filled(r, theme.round(8.0), theme.text.gamma_multiply(0.05));
                    } else if i + 1 != active && i + 1 < n {
                        p.vline(
                            r.right() + 2.0,
                            r.y_range().shrink(9.0),
                            Stroke::new(1.0, theme.separator),
                        );
                    }
                    // files dragged onto a tab drop into its folder; hovering an inactive tab a
                    // moment opens it (and it stays a drop target once active)
                    if tab_drop_target(ui, sh, pid, t, r, file_drag.as_deref(), &mods) && !is_active
                    {
                        spring_target = Some(i);
                        let opens_at = ui.ctx().data_mut(|m| {
                            *m.get_temp_mut_or_insert_with(spring_id, || (t.id, now))
                        });
                        if opens_at.0 != t.id {
                            ui.ctx().data_mut(|m| m.insert_temp(spring_id, (t.id, now)));
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_millis(100));
                        } else if now - opens_at.1 > TAB_SPRING_SECS {
                            actions.push(Action::ActivateTab {
                                panel: pid,
                                index: i,
                            });
                        } else {
                            ui.ctx()
                                .request_repaint_after(std::time::Duration::from_millis(100));
                        }
                    }
                    let fg = if is_active {
                        theme.text
                    } else {
                        theme.text_dim
                    };
                    p.text(
                        pos2(r.left() + 20.0, r.center().y),
                        Align2::CENTER_CENTER,
                        ph::FOLDER,
                        FontId::new(15.0, icons::fill_family()),
                        if is_active {
                            theme.folder
                        } else {
                            theme.folder.gamma_multiply(0.75)
                        },
                    );
                    let mut right = r.right() - 8.0;
                    let show_close = tab_hovered || is_active;
                    let close_r = Rect::from_center_size(
                        pos2(r.right() - 19.0, r.center().y),
                        vec2(24.0, 24.0),
                    );
                    if t.locked {
                        let lx = if show_close {
                            close_r.left() - 9.0
                        } else {
                            r.right() - 16.0
                        };
                        p.text(
                            pos2(lx, r.center().y),
                            Align2::CENTER_CENTER,
                            ph::LOCK_SIMPLE,
                            FontId::proportional(13.0),
                            theme.text_dim,
                        );
                        right = lx - 9.0;
                    } else if show_close {
                        right = close_r.left() - 2.0;
                    }
                    let tx = r.left() + 34.0;
                    let width = (right - tx).max(8.0);
                    let text = super::file_labels::plain(
                        ui.ctx(),
                        &titles[i],
                        &font,
                        width,
                        sh.cfg.long_names,
                        titles[i].len(),
                    );
                    let galley = p.layout_job(views::details::plain_job(&text, fg, &font, width));
                    p.galley(pos2(tx, r.center().y - galley.size().y / 2.0), galley, fg);

                    if show_close {
                        let cr =
                            ui.interact(close_r, Id::new(("tab_close", pid, t.id)), Sense::click());
                        let p = ui.painter();
                        if cr.hovered() {
                            p.circle_filled(
                                close_r.center(),
                                11.0,
                                theme.text.gamma_multiply(0.12),
                            );
                        }
                        p.text(
                            close_r.center(),
                            Align2::CENTER_CENTER,
                            ph::X,
                            FontId::proportional(13.0),
                            if cr.hovered() {
                                theme.text
                            } else {
                                theme.text_dim
                            },
                        );
                        // (the keys close the tab that the user is in)
                        let keys = (focused && is_active).then_some(CommandId::CloseTab);
                        if tip(cr.described(&titles[i]), sh, "Close tab", keys).clicked() {
                            actions.push(Action::CloseTabAt {
                                panel: pid,
                                index: i,
                            });
                        }
                    }
                    if resp.clicked() {
                        actions.push(Action::ActivateTab {
                            panel: pid,
                            index: i,
                        });
                    }
                    if resp.middle_clicked() {
                        actions.push(Action::CloseTabAt {
                            panel: pid,
                            index: i,
                        });
                    }
                    resp.dnd_set_drag_payload(TabDrag {
                        panel: pid,
                        index: i,
                    });
                    // (it can be dragged at the close button, too, so it stays hovered there)
                    let at_close = show_close && ui.rect_contains_pointer(close_r);
                    let resp = if sh.cfg.show_tooltips && !resp.dragged() && !at_close {
                        resp.tip(t.location.display().to_string())
                    } else {
                        resp
                    };
                    menu::context(&resp, |ui| {
                        context_menu::tab_menu_for(ui, sh, pid, i, n, Some(t))
                    });
                }
            });
        if spring_target.is_none() {
            ui.ctx()
                .data_mut(|m| m.remove::<(crate::workspace::TabId, f64)>(spring_id));
        }
    }

    // dragging a tab over this strip: show the insertion point; drop → move
    if let Some(drag) = egui::DragAndDrop::payload::<TabDrag>(ui.ctx()) {
        if let Some(p) = ui.ctx().pointer_latest_pos()
            && strip.contains(p)
            && !tab_rects.is_empty()
        {
            let idx = tab_rects
                .iter()
                .position(|r| p.x < r.center().x)
                .unwrap_or(tab_rects.len());
            let x = if idx < tab_rects.len() {
                tab_rects[idx].left() - 2.0
            } else {
                tab_rects[idx - 1].right() + 2.0
            };
            let x = x.clamp(left, right + 2.0);
            ui.painter().vline(
                x,
                strip.y_range().shrink(8.0),
                Stroke::new(2.0, theme.accent),
            );
            if ui.input(|i| i.pointer.any_released()) {
                egui::DragAndDrop::clear_payload(ui.ctx());
                if drag.panel == pid {
                    let to = if drag.index < idx { idx - 1 } else { idx };
                    if to != drag.index {
                        actions.push(Action::MoveTab {
                            from: pid,
                            index: drag.index,
                            to: pid,
                            to_index: to,
                        });
                    }
                } else {
                    actions.push(Action::MoveTab {
                        from: drag.panel,
                        index: drag.index,
                        to: pid,
                        to_index: idx,
                    });
                }
            }
        }
        // floating label for the dragged tab
        if drag.panel == pid
            && let (Some(p), Some(t)) = (ui.ctx().pointer_latest_pos(), panel.tabs.get(drag.index))
        {
            let painter = ui.ctx().layer_painter(egui::LayerId::new(
                egui::Order::Tooltip,
                Id::new("tab_drag_preview"),
            ));
            let g = painter.layout_no_wrap(
                format!("{}  {}", ph::FOLDER, t.title()),
                font.clone(),
                theme.text,
            );
            let r = Rect::from_min_size(p + vec2(12.0, 8.0), g.size() + vec2(20.0, 12.0));
            painter.rect(
                r,
                theme.round(8.0),
                theme.popup,
                Stroke::new(1.0, theme.accent),
                StrokeKind::Inside,
            );
            painter.galley(r.min + vec2(10.0, 6.0), g, theme.text);
        }
    }
    for a in actions {
        sh.act(a);
    }
}

// ================================================================================== location bar

struct Crumb {
    label: String,
    path: PathBuf,
    icon: Option<&'static str>,
}

fn crumbs(loc: &Path) -> Vec<Crumb> {
    if crate::fs::starred::is_starred(loc) {
        return vec![Crumb {
            label: "Starred".into(),
            path: loc.into(),
            icon: Some(ph::STAR),
        }];
    }
    if crate::fs::recent::is_recent(loc) {
        return vec![Crumb {
            label: "Recent".into(),
            path: loc.into(),
            icon: Some(ph::CLOCK_COUNTER_CLOCKWISE),
        }];
    }
    let mut out = Vec::new();
    let home = dirs::home_dir();
    let rest: &Path = match home.as_deref() {
        Some(h) if loc.starts_with(h) && h != Path::new("/") => {
            out.push(Crumb {
                label: "Home".into(),
                path: h.to_path_buf(),
                icon: Some(ph::HOUSE),
            });
            loc.strip_prefix(h).unwrap_or(Path::new(""))
        }
        _ => {
            out.push(Crumb {
                label: String::new(),
                path: PathBuf::from("/"),
                icon: Some(ph::HARD_DRIVES),
            });
            loc.strip_prefix("/").unwrap_or(loc)
        }
    };
    let mut cur = out[0].path.clone();
    for c in rest.components() {
        cur.push(c.as_os_str());
        out.push(Crumb {
            label: c.as_os_str().to_string_lossy().into_owned(),
            path: cur.clone(),
            icon: None,
        });
    }
    out
}

/// The button for the locations that this tab has been at.
fn recent_locations(ui: &mut Ui, tab: &Tab, sh: &mut Shared, r: Rect) {
    let hist = icon_btn(
        ui,
        r,
        Id::new(("hdr_hist", tab.id)),
        ph::CARET_DOWN,
        tab.history.len() > 1,
        None,
        sh.theme,
    );
    let hist = tip(hist, sh, "Recent locations in this tab", None);
    menu::popup(egui::Popup::menu(&hist), |ui| {
        ui.set_min_width(240.0);
        let pos = tab.history_pos;
        for (i, p) in tab.history.iter().enumerate().rev() {
            let name = p
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_else(|| p.display().to_string());
            let resp = ui.add(
                Row::new(ph::FOLDER, name).selected(i == pos).trailing(
                    RichText::new(
                        p.parent()
                            .map(|q| q.display().to_string())
                            .unwrap_or_default(),
                    )
                    .small(),
                ),
            );
            if resp.clicked() && i != pos {
                let cmd = if i < pos {
                    CommandId::GoBack
                } else {
                    CommandId::GoForward
                };
                for _ in 0..i.abs_diff(pos) {
                    sh.run(cmd);
                }
                ui.close();
            }
        }
    });
}

/// The star that bookmarks the folder that is shown.
fn bookmark_star(ui: &mut Ui, tab: &Tab, sh: &mut Shared, r: Rect) {
    let theme = sh.theme;
    let bookmarked = sh.user.is_bookmarked(&tab.location);
    let sb = ui.interact(r, Id::new(("hdr_star", tab.id)), Sense::click());
    {
        let p = ui.painter();
        if let Some(c) = chrome::button_fill(theme, sb.hovered(), sb.is_pointer_button_down_on()) {
            p.rect_filled(r, theme.round(6.0), c);
        }
        let (font, color) = if bookmarked {
            (FontId::new(16.0, icons::fill_family()), theme.accent)
        } else {
            (
                FontId::proportional(16.0),
                if sb.hovered() {
                    theme.text
                } else {
                    theme.text_dim
                },
            )
        };
        p.text(r.center(), Align2::CENTER_CENTER, ph::STAR, font, color);
    }
    let sb = tip(
        sb,
        sh,
        if bookmarked {
            "Remove bookmark"
        } else {
            "Bookmark this folder"
        },
        Some(CommandId::AddBookmark),
    );
    if sb.clicked() {
        sh.act(if bookmarked {
            Action::RemoveBookmark(tab.location.clone())
        } else {
            Action::AddBookmark(tab.location.clone())
        });
    }
}

fn header_bar(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared, rect: Rect) {
    let theme = sh.theme;
    let tid = tab.id;
    let cy = rect.center().y;
    let view_w = 58.0;
    // The panel menu and the view button are always there. These get the room that is left.
    let mut room = rect.width() - 16.0 - BUTTON - 6.0 - view_w;
    let [up, back, star, forward, recent] = [BUTTON, BUTTON, BUTTON, BUTTON, 22.0].map(|w| {
        room -= w + 2.0;
        room >= 0.0
    });
    let mut x = rect.left() + 8.0;
    let mut next = |w: f32| {
        let r = Rect::from_center_size(pos2(x + w / 2.0, cy), vec2(w, BUTTON));
        x += w + 2.0;
        r
    };

    use CommandId::{GoBack, GoForward, GoUp};
    for (command, is_shown) in [(GoBack, back), (GoForward, forward), (GoUp, up)] {
        let (id, name, glyph, is_enabled) = match command {
            GoBack => ("hdr_back", "Back", ph::ARROW_LEFT, tab.can_back()),
            GoForward => ("hdr_fwd", "Forward", ph::ARROW_RIGHT, tab.can_forward()),
            _ => (
                "hdr_up",
                "Up",
                ph::ARROW_UP,
                tab.location.parent().is_some(),
            ),
        };
        if is_shown {
            let id = Id::new((id, tid));
            let b = icon_btn(ui, next(BUTTON), id, glyph, is_enabled, None, theme);
            if tip(b, sh, name, Some(command)).clicked() {
                sh.run(command);
            }
        }
    }
    if recent {
        recent_locations(ui, tab, sh, next(22.0));
    }

    // right side (right to left): panel menu, bookmark star, View & Sort button
    let menu_r = Rect::from_center_size(
        pos2(rect.right() - 8.0 - BUTTON / 2.0, cy),
        vec2(BUTTON, BUTTON),
    );
    let star_r = menu_r.translate(vec2(-(BUTTON + 2.0), 0.0));
    let last_r = if star { star_r } else { menu_r };
    let mode = if tab.query.flatten {
        ViewMode::Details
    } else {
        tab.prefs.mode
    };
    let view_r = Rect::from_center_size(
        pos2(last_r.left() - 6.0 - view_w / 2.0, cy),
        vec2(view_w, BUTTON),
    );

    let vb = ui.interact(view_r, Id::new(("hdr_view", tid)), Sense::click());
    let open = egui::Popup::is_id_open(ui.ctx(), egui::Popup::default_response_id(&vb));
    {
        let p = ui.painter();
        let k = if open || vb.is_pointer_button_down_on() {
            0.20
        } else if vb.hovered() {
            0.14
        } else {
            0.09
        };
        chrome::paint_button(ui, theme, view_r, 8.0, k, &vb);
        p.text(
            pos2(view_r.left() + 20.0, cy),
            Align2::CENTER_CENTER,
            mode_icon(mode),
            FontId::proportional(17.0),
            theme.text,
        );
        p.text(
            pos2(view_r.right() - 15.0, cy + 1.0),
            Align2::CENTER_CENTER,
            ph::CARET_DOWN,
            FontId::proportional(12.0),
            theme.text,
        );
    }
    let vb = tip(vb, sh, "View and sort options", None);
    menu::popover(
        egui::Popup::from_toggle_button_response(&vb)
            .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
            .width(304.0),
        highest_view_popover(ui),
        |ui| view_popover(ui, tab, sh),
    );

    if star {
        bookmark_star(ui, tab, sh, star_r);
    }
    let mb = icon_btn(
        ui,
        menu_r,
        Id::new(("hdr_menu", tid)),
        ph::DOTS_THREE_VERTICAL,
        true,
        None,
        theme,
    );
    let mb = tip(mb, sh, "Panel options", None);
    let left_out = [
        (GoBack, "Back", back),
        (GoForward, "Forward", forward),
        (GoUp, "Up", up),
    ];
    menu::popup(egui::Popup::menu(&mb), |ui| {
        ui.set_min_width(240.0);
        for (command, name, _) in left_out.into_iter().filter(|(.., is_shown)| !is_shown) {
            menu::command(ui, sh, None, name, command);
        }
        if !forward {
            menu::separator(ui);
        }
        panel_menu(ui, tab, sh)
    });

    // path bar
    let area = Rect::from_x_y_ranges(
        x + 6.0..=view_r.left() - 8.0,
        (cy - BUTTON / 2.0)..=(cy + BUTTON / 2.0),
    );
    if area.width() > 40.0 {
        breadcrumbs(ui, tab, sh, area);
    } else if matches!(tab.location_edit, Some((_, true))) {
        // no room to type: it must not keep waiting for the keyboard
        tab.location_edit = None;
    }
}

/// Respect the path-bar preference for both background and current-folder clicks.
fn edit_location(tab: &mut Tab, sh: &mut Shared) {
    if sh.cfg.breadcrumb_popup {
        sh.run(CommandId::GoTo);
    } else {
        tab.type_in(Field::Path);
    }
}

fn breadcrumbs(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared, area: Rect) {
    let theme = sh.theme;
    let tid = tab.id;
    if let Some((mut text, first)) = tab.location_edit.take() {
        let id = Id::new(("location-text", tid));
        let waits = views::behind_dialog(ui);
        // (it can still be open while another field has the keyboard, also one of another panel)
        let has_keys = !waits && (first || !views::other_field_has_keyboard(ui.ctx(), id));
        let escape = has_keys && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
        // (before it is drawn, so that it gets what is typed in this frame)
        if first {
            let all = CCursorRange::two(CCursor::new(0), CCursor::new(text.chars().count()));
            views::give_keyboard(ui, id, all);
        }
        let response = egui::TextEdit::singleline(&mut text)
            .id(id)
            .vertical_align(Align::Center)
            .margin(vec2(10., 0.))
            .desired_width(area.width() - 20.)
            .min_size(area.size())
            .show(&mut ui.new_child(UiBuilder::new().max_rect(area)));
        response.response.response.clone().named("Path");
        let enter = has_keys && ui.input(|i| i.key_pressed(Key::Enter));
        if enter {
            response.response.request_focus();
        }
        if escape {
            response.response.surrender_focus();
        }
        if !escape && (first || waits || !response.response.clicked_elsewhere()) {
            tab.location_edit = Some((text.clone(), false));
            if enter && let Some(address) = crate::fs::web::Address::parse(&text) {
                tab.location_edit = None;
                sh.act(Action::OpenWeb(address));
            } else if enter && !text.trim().is_empty() {
                let base = if crate::fs::starred::is_virtual(&tab.location) {
                    dirs::home_dir().unwrap_or_default()
                } else {
                    tab.location.clone()
                };
                let path = if text.trim() == "starred://" {
                    crate::fs::starred::location()
                } else if text.trim() == "recent://" {
                    crate::fs::recent::location()
                } else {
                    super::goto::resolve_input(&text, &base)
                };
                if path == tab.location {
                    tab.location_edit = None;
                } else {
                    sh.act(Action::Navigate {
                        tab: Some(tid),
                        path,
                        dest: Destination::CurrentTab,
                    });
                }
            }
        }
        return;
    }
    // Empty field background starts inline editing by default.
    let bg = ui.interact(area, Id::new(("crumbs_bg", tid)), Sense::click());
    let strength = if bg.hovered() { 0.08 } else { 0.06 };
    let fill = theme.text.gamma_multiply(strength);
    let (fill, border) = chrome::field(theme, fill, Stroke::NONE);
    ui.painter()
        .rect(area, theme.round(8.0), fill, border, StrokeKind::Inside);
    if bg.hovered() {
        ui.ctx().set_cursor_icon(CursorIcon::Text);
    }
    if bg.clicked() {
        edit_location(tab, sh);
    }
    let bg = tip(bg, sh, "Click to type a path", Some(CommandId::GoTo));
    menu::context(&bg, |ui| crumb_menu(ui, sh, &tab.location));

    let font = body_font(ui);
    let inner = area.shrink2(vec2(3.0, 3.0));
    let mut segs = crumbs(&tab.location);
    let first = segs[0].label.clone();
    let sep_w = 14.0;
    let mut widths: Vec<f32> = segs
        .iter()
        .map(|s| {
            let tw = if s.label.is_empty() {
                0.0
            } else {
                ui.painter()
                    .layout_no_wrap(s.label.clone(), font.clone(), theme.text)
                    .size()
                    .x
            };
            tw + if s.icon.is_some() {
                if s.label.is_empty() { 18.0 } else { 24.0 }
            } else {
                0.0
            } + 20.0
        })
        .collect();
    let expanded_tag = tab.query.flatten;
    let tag_w = if expanded_tag { 96.0 } else { 0.0 };
    let avail = inner.width() - tag_w - 4.0;
    let n = segs.len();
    // choose which segments to show: always first and last; fill from the end
    let ell_w = 30.0 + sep_w;
    let max_tail = if sh.cfg.compact_paths { 2 } else { usize::MAX };
    // The first one is only its icon if there isn't room for all of them.
    let tail = n.saturating_sub(max_tail).max(1);
    let dots = if tail > 1 { ell_w } else { 0.0 };
    let all: f32 = widths[tail..].iter().map(|w| w + sep_w).sum();
    if widths[0] + dots + all > avail {
        segs[0].label.clear();
        widths[0] = 38.0;
    }
    let mut shown: Vec<usize> = vec![n - 1];
    let mut used = widths[n - 1] + if n > 1 { widths[0] + sep_w } else { 0.0 };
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
    let first_shown_tail = if n > 1 {
        shown.get(1).copied().unwrap_or(n - 1)
    } else {
        0
    };
    let hidden: Vec<usize> = if collapsed {
        (1..first_shown_tail).collect()
    } else {
        Vec::new()
    };

    let painter = ui.painter_at(area);
    let sep = |x: f32| {
        painter.text(
            pos2(x + sep_w / 2.0, inner.center().y),
            Align2::CENTER_CENTER,
            "/",
            font.clone(),
            theme.text_dim.gamma_multiply(0.7),
        );
    };
    let mut x = inner.left();
    let drag = egui::DragAndDrop::payload::<FileDrag>(ui.ctx());
    let mods = ui.input(|i| i.modifiers);
    for (j, &i) in shown.iter().enumerate() {
        if j > 0 {
            if j == 1 && !hidden.is_empty() {
                // ellipsis with a popup listing the collapsed segments
                sep(x);
                x += sep_w;
                let er = Rect::from_min_size(pos2(x, inner.top()), vec2(30.0, inner.height()));
                let there = er.intersect(area);
                let resp = ui.interact(there, Id::new(("crumb_ell", tid)), Sense::click());
                let resp = resp.named("More folders");
                if resp.hovered() {
                    painter.rect_filled(er, theme.round(6.0), theme.text.gamma_multiply(0.10));
                }
                painter.text(
                    er.center(),
                    Align2::CENTER_CENTER,
                    "…",
                    font.clone(),
                    theme.text_dim,
                );
                menu::popup(egui::Popup::menu(&resp), |ui| {
                    for &h in hidden.iter().rev() {
                        if ui.add(Row::new(ph::FOLDER, &segs[h].label)).clicked() {
                            sh.act(Action::Navigate {
                                tab: Some(tid),
                                path: segs[h].path.clone(),
                                dest: Destination::CurrentTab,
                            });
                            ui.close();
                        }
                    }
                });
                x += 30.0;
            }
            sep(x);
            x += sep_w;
        }
        let s = &segs[i];
        let last = i == n - 1;
        let w = widths[i].min(inner.right() - x - tag_w).max(24.0);
        let r = Rect::from_min_size(pos2(x, inner.top()), vec2(w, inner.height()));
        x += w;
        // (without room for all of them, the last ones are beyond the end)
        let resp = ui.interact(
            r.intersect(area),
            Id::new(("crumb", tid, i)),
            Sense::click(),
        );
        let drop_ok = drag
            .as_ref()
            .is_some_and(|d| resp.contains_pointer() && views::can_drop(&d.paths, &s.path));
        if drop_ok {
            painter.rect(
                r,
                theme.round(6.0),
                theme.accent.gamma_multiply(0.25),
                Stroke::new(1.0, theme.accent),
                StrokeKind::Inside,
            );
            if let Some(d) = resp.dnd_release_payload::<FileDrag>() {
                sh.drop_paths(d.paths.clone(), s.path.clone(), &mods);
            }
        } else if last {
            painter.rect_filled(
                r,
                theme.round(6.0),
                theme
                    .text
                    .gamma_multiply(if resp.hovered() { 0.12 } else { 0.08 }),
            );
        } else if resp.hovered() {
            painter.rect_filled(
                r,
                theme.round(6.0),
                theme
                    .text
                    .gamma_multiply(if resp.is_pointer_button_down_on() {
                        0.16
                    } else {
                        0.10
                    }),
            );
        }
        let color = if last || resp.hovered() {
            theme.text
        } else {
            theme.text_dim
        };
        let mut tx = r.left() + 10.0;
        if let Some(ic) = s.icon {
            painter.text(
                pos2(tx + 8.0, r.center().y),
                Align2::CENTER_CENTER,
                ic,
                FontId::proportional(16.0),
                color,
            );
            tx += if s.label.is_empty() { 18.0 } else { 24.0 };
        }
        if !s.label.is_empty() {
            let g = painter.layout_job(views::details::plain_job(
                &s.label,
                color,
                &font,
                (r.right() - tx - 6.0).max(4.0),
            ));
            painter.galley(pos2(tx, r.center().y - g.size().y / 2.0), g, color);
        }
        if resp.clicked() && !last {
            sh.act(Action::Navigate {
                tab: Some(tid),
                path: s.path.clone(),
                dest: Destination::CurrentTab,
            });
        }
        if resp.clicked() && last {
            edit_location(tab, sh);
        }
        if resp.middle_clicked() {
            sh.act(Action::Navigate {
                tab: Some(tid),
                path: s.path.clone(),
                dest: Destination::BackgroundTab,
            });
        }
        // (only the first one can be without a label: without room for it, or as it is the root)
        let names = [s.label.as_str(), first.as_str(), "Root folder"];
        let name = names.into_iter().find(|name| !name.is_empty());
        let resp = resp.named(name.unwrap_or_default());
        let resp = if sh.cfg.show_tooltips {
            resp.on_hover_text(super::dialogs::no_lone_word(&s.path.display().to_string()))
        } else {
            resp
        };
        menu::context(&resp, |ui| crumb_menu(ui, sh, &s.path));
    }
    if expanded_tag {
        let r = Rect::from_min_size(
            pos2(x + 8.0, inner.center().y - 11.0),
            vec2(tag_w - 12.0, 22.0),
        );
        if r.right() <= inner.right() {
            painter.rect_filled(r, 11.0, theme.accent.gamma_multiply(0.2));
            painter.text(
                r.center(),
                Align2::CENTER_CENTER,
                format!("{} expanded", ph::TREE_STRUCTURE),
                FontId::proportional(12.0),
                theme.accent,
            );
        }
    }
}

fn crumb_menu(ui: &mut Ui, sh: &mut Shared, path: &Path) {
    if ui.add(Row::new(ph::COPY, "Copy Path")).clicked() {
        ui.ctx().copy_text(path.display().to_string());
        sh.act(Action::Toast("Copied path".into()));
        ui.close();
    }
    menu::separator(ui);
    for (label, dest) in [
        ("Open In New Tab", Destination::NewTab),
        ("Open In Right Split", Destination::SplitRight),
        ("Open In Bottom Split", Destination::SplitBottom),
        ("Open In New Window", Destination::NewWindow),
    ] {
        if ui.add(Row::new("", label)).clicked() {
            sh.act(Action::Navigate {
                tab: None,
                path: path.to_path_buf(),
                dest,
            });
            ui.close();
        }
    }
    menu::separator(ui);
    if ui.add(Row::new(ph::STAR, "Bookmark")).clicked() {
        sh.act(Action::AddBookmark(path.to_path_buf()));
        ui.close();
    }
}

/// Panel menu: filters and panel/layout actions (view and sort live in the View popover).
fn panel_menu(ui: &mut Ui, tab: &Tab, sh: &mut Shared) {
    menu::command(
        ui,
        sh,
        Some(tab.query.flatten),
        "Expand Folder",
        CommandId::ToggleExpand,
    );
    menu::command(
        ui,
        sh,
        Some(sh.cfg.show_hidden),
        "Show Hidden Files",
        CommandId::ToggleHidden,
    );
    menu::command(
        ui,
        sh,
        Some(sh.cfg.show_extensions),
        "Show File Extensions",
        CommandId::ToggleExtensions,
    );
    menu::command(
        ui,
        sh,
        Some(tab.query.show_files),
        "Show Files",
        CommandId::ToggleFiles,
    );
    menu::command(
        ui,
        sh,
        Some(tab.query.show_folders),
        "Show Folders",
        CommandId::ToggleFolders,
    );
    menu::command(
        ui,
        sh,
        Some(tab.query.types.is_some()),
        "Filter By Type",
        CommandId::TypeFilter,
    );
    menu::separator(ui);
    menu::command(ui, sh, None, "New Tab", CommandId::NewTab);
    menu::command(ui, sh, None, "Split Right", CommandId::SplitRight);
    menu::command(ui, sh, None, "Split Bottom", CommandId::SplitBottom);
    menu::command(ui, sh, None, "Close Panel", CommandId::ClosePanel);
}

// ================================================================================== View & Sort popover

/// How large a heading in the view options is, compared with the other text.
const HEADING: f32 = 0.86;

fn heading_font(ui: &Ui) -> FontId {
    let font = body_font(ui);
    FontId::new(font.size * HEADING, font.family)
}

fn section_label(ui: &mut Ui, theme: &Theme, text: &str) {
    ui.add_space(4.0);
    let font = heading_font(ui);
    let text = super::dialogs::no_lone_word_within(ui, text, &font, VIEW_POPOVER_WIDTH);
    ui.label(
        RichText::new(text)
            .font(font)
            .strong()
            .color(theme.text_dim),
    );
    ui.add_space(2.0);
}

pub(super) const TRIM_OPTIONS: &str = "trim-editor-options";

pub(super) fn compact_media_controls(ui: &Ui) -> bool {
    ui.stack()
        .iter()
        .any(|parent| parent.tags().contains(TRIM_OPTIONS))
}

/// Segmented control (libadwaita "linked" toggle group). Returns the clicked index.
pub(crate) fn segmented(
    ui: &mut Ui,
    theme: &Theme,
    id: Id,
    items: &[(&str, &str)],
    selected: Option<usize>,
    tall: bool,
    disabled: &[Option<String>],
) -> Option<usize> {
    let compact = compact_media_controls(ui);
    let h = if tall {
        56.
    } else if compact {
        30.
    } else {
        34.
    };
    let radius = if compact { 6. } else { 7. };
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
    let p = ui.painter().clone();
    p.rect_filled(
        rect,
        theme.round(radius + 2.0),
        theme.text.gamma_multiply(0.07),
    );
    let n = items.len().max(1) as f32;
    let w = ((rect.width() - 6.0) / n).max(1.0);
    let font = body_font(ui);
    let mut clicked = None;
    for (i, (icon, label)) in items.iter().enumerate() {
        let r = Rect::from_min_size(
            pos2(rect.left() + 3.0 + i as f32 * w, rect.top() + 3.0),
            vec2(w, h - 6.0),
        );
        let reason = disabled.get(i).and_then(Option::as_ref);
        let enabled = reason.is_none();
        let resp = ui.interact(
            r,
            id.with(i),
            if enabled {
                Sense::click()
            } else {
                Sense::hover()
            },
        );
        let sel = selected == Some(i);
        resp.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::SelectableLabel, enabled, sel, *label)
        });
        let mut about = reason.cloned().unwrap_or_default();
        if sel && enabled {
            p.rect_filled(r, theme.round(radius), theme.accent);
        } else if enabled && resp.hovered() {
            p.rect_filled(r, theme.round(radius), theme.text.gamma_multiply(0.08));
        }
        if enabled && resp.has_focus() {
            p.rect_stroke(
                r,
                theme.round(6.0),
                Stroke::new(1.5, theme.cursor),
                egui::StrokeKind::Inside,
            );
        }
        let fg = if !enabled {
            theme
                .text_dim
                .gamma_multiply(if compact { 0.55 } else { 0.7 })
        } else if sel && compact {
            theme.accent_label()
        } else if sel {
            theme.on_accent
        } else {
            theme.text
        };
        if tall {
            p.text(
                pos2(r.center().x, r.top() + 16.0),
                Align2::CENTER_CENTER,
                *icon,
                FontId::proportional(19.0),
                fg,
            );
            p.text(
                pos2(r.center().x, r.bottom() - 13.0),
                Align2::CENTER_CENTER,
                *label,
                FontId::proportional((font.size * 0.86).round()),
                fg,
            );
        } else {
            let text = if icon.is_empty() {
                label.to_string()
            } else {
                format!("{icon} {label}")
            };
            let g = p.layout_job(views::details::plain_job(
                &text,
                fg,
                &FontId::proportional((font.size * if compact { 0.90 } else { 0.93 }).round()),
                (r.width() - if compact { 6. } else { 8. }).max(1.0),
            ));
            about = with_cut(&g, &about);
            p.galley(r.center() - g.size() / 2.0, g, fg);
        }
        let resp = resp.tip(about);
        if enabled && resp.clicked() {
            if resp.clicked_by(egui::PointerButton::Primary) {
                resp.surrender_focus();
            }
            clicked = Some(i);
        }
    }
    clicked
}

/// Full-width row with a libadwaita-style switch on the right. Returns true when clicked.
fn switch_row(ui: &mut Ui, theme: &Theme, id: Id, on: bool, label: &str) -> bool {
    let (r, _) = ui.allocate_exact_size(vec2(ui.available_width(), 36.0), Sense::hover());
    let resp = ui.interact(r, id, Sense::click());
    resp.widget_info(|| WidgetInfo::selected(WidgetType::Checkbox, true, on, label));
    let p = ui.painter();
    if resp.hovered() {
        p.rect_filled(r, theme.round(6.0), theme.text.gamma_multiply(0.07));
    }
    p.text(
        pos2(r.left() + 8.0, r.center().y),
        Align2::LEFT_CENTER,
        label,
        body_font(ui),
        theme.text,
    );
    let track =
        Rect::from_center_size(pos2(r.right() - 8.0 - 21.0, r.center().y), vec2(42.0, 24.0));
    let t = ui.ctx().animate_bool(id.with("anim"), on);
    let off = theme.text.gamma_multiply(0.18);
    chrome::paint_switch(ui, theme, track, (on, t), off, 3.0);
    resp.clicked()
}

fn small_button(ui: &mut Ui, theme: &Theme, rect: Rect, id: Id, glyph: &str) -> Response {
    let resp = ui.interact(rect, id, Sense::click());
    let k = if resp.is_pointer_button_down_on() {
        0.18
    } else if resp.hovered() {
        0.12
    } else {
        0.07
    };
    chrome::paint_button(ui, theme, rect, 6.0, k, &resp);
    ui.painter().text(
        rect.center(),
        Align2::CENTER_CENTER,
        glyph,
        FontId::proportional(15.0),
        theme.text,
    );
    resp
}

/// Mark the view as changed by the popover (sort key / direction / zoom set directly).
fn view_changed(tab: &mut Tab) {
    tab.prefs_dirty = true;
    tab.visible_dirty = true;
    tab.scroll_to_cursor = true;
}

const VIEW_POPOVER_WIDTH: f32 = 290.0;

/// Nothing that is chosen in there makes it higher than this: with all of its headings and the four
/// rows of "Sort by".
pub(super) fn highest_view_popover(ui: &Ui) -> f32 {
    let headings = [
        "Icon layout",
        "Sort by",
        "Group by",
        "Open new folders in",
        "Remember this view",
    ];
    let font = body_font(ui);
    let small = heading_font(ui);
    // (with a wide font, some of them have two lines)
    let height = |text: &str| {
        let color = Color32::PLACEHOLDER;
        let text = super::dialogs::no_lone_word_within(ui, text, &small, VIEW_POPOVER_WIDTH);
        let text = ui
            .painter()
            .layout(text, small.clone(), color, VIEW_POPOVER_WIDTH);
        text.size().y.ceil()
    };
    let headings: f32 = headings.map(height).iter().sum();
    let line = ui.fonts_mut(|fonts| fonts.row_height(&font)).ceil();
    // (the slider for the icon size is as high as a line, too)
    490.0 + headings + 4.0 * (line + 8.0).max(32.0) + (line - 34.0).max(0.0)
}

fn view_popover(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared) {
    ui.set_width(VIEW_POPOVER_WIDTH);
    let theme = sh.theme;
    let tid = tab.id;
    ui.spacing_mut().item_spacing.y = 4.0;
    let mode = if tab.query.flatten {
        ViewMode::Details
    } else {
        tab.prefs.mode
    };

    // ---- view mode
    let modes = [
        (ViewMode::Grid, "Icons", CommandId::ViewGrid),
        (ViewMode::List, "List", CommandId::ViewList),
        (ViewMode::Details, "Details", CommandId::ViewDetails),
        (ViewMode::Tree, "Tree", CommandId::ViewTree),
        (ViewMode::Columns, "Columns", CommandId::ViewColumns),
    ];
    let items: Vec<(&str, &str)> = modes.iter().map(|(m, l, _)| (mode_icon(*m), *l)).collect();
    let sel = modes.iter().position(|(m, _, _)| *m == mode);
    if let Some(i) = segmented(ui, theme, Id::new(("vp_mode", tid)), &items, sel, true, &[]) {
        sh.run(modes[i].2);
    }

    if tab.prefs.mode == ViewMode::Grid {
        section_label(ui, theme, "Icon layout");
        let reason = crate::fs::arrangements::unavailable(tab).map(str::to_owned);
        // (where icons can't be placed, they flow, also if the folder has the other layout)
        let (free, available) = (tab.free_active(), reason.is_none());
        let picked = segmented(
            ui,
            theme,
            Id::new(("icon_layout", tid)),
            &[("", "Flowing"), ("", "Free placement")],
            Some(usize::from(free)),
            false,
            &[None, reason],
        );
        if available && picked.is_some_and(|i| (i == 1) != free) {
            sh.run(CommandId::FreePlacement);
        }
        if tab.free_active() {
            if switch_row(
                ui,
                theme,
                Id::new(("icon_snap", tid)),
                tab.canvas.as_ref().is_none_or(|c| c.snap),
                "Snap to grid",
            ) {
                sh.run(CommandId::SnapIcons);
            }
            ui.columns(2, |cols| {
                if cols[0].add(Row::new("", "Clean up")).clicked() {
                    sh.run(CommandId::CleanIcons);
                }
                if cols[1].add(Row::new("", "Clean up by name")).clicked() {
                    sh.run(CommandId::CleanIconsByName);
                }
            });
        }
    }
    // ---- sort
    if !tab.free_active() {
        section_label(ui, theme, "Sort by");
        let sort = tab.prefs.sort;
        let keys = [
            (SortKey::Name, "Name"),
            (SortKey::Modified, "Modified"),
            (SortKey::Size, "Size"),
            (SortKey::Created, "Created"),
            (SortKey::Activity, "Recent activity"),
            (SortKey::Type, "Type"),
            (SortKey::Manual, "Manual"),
        ];
        let mut picked: Option<SortKey> = None;
        ui.columns(2, |cols| {
            for (i, (k, label)) in keys.iter().enumerate() {
                let reason = (*k == SortKey::Manual)
                    .then(|| crate::fs::arrangements::unavailable(tab))
                    .flatten();
                let is_chosen = sort.key == *k;
                let (glyph, color) = if is_chosen {
                    (ph::RADIO_BUTTON, theme.accent)
                } else {
                    (ph::CIRCLE, theme.text_dim)
                };
                let row = Row::new(glyph, *label).icon_color(color);
                let reason = reason.unwrap_or_default();
                let response = cols[i % 2].add_enabled(reason.is_empty(), row.tip(reason));
                let response = response.shows(Role::RadioButton, is_chosen);
                let response = response.described(reason);
                if response.clicked() && !is_chosen {
                    picked = Some(*k);
                }
            }
        });
        if let Some(k) = picked {
            let ascending = k.starts_ascending();
            crate::query::sort_by(tab, crate::model::SortSpec { key: k, ascending });
            if k == SortKey::Manual {
                tab.prefs.group = GroupBy::None;
            }
            view_changed(tab);
        }
        if tab.prefs.sort.key != SortKey::Manual {
            let (asc_label, desc_label) = match tab.prefs.sort.key {
                SortKey::Manual | SortKey::Name | SortKey::Type => ("A → Z", "Z → A"),
                SortKey::Size => ("Smallest", "Largest"),
                SortKey::Modified | SortKey::Created | SortKey::Activity => ("Oldest", "Newest"),
            };
            let dir = [
                (ph::SORT_ASCENDING, asc_label),
                (ph::SORT_DESCENDING, desc_label),
            ];
            let cur = if tab.prefs.sort.ascending { 0 } else { 1 };
            let best_first = crate::query::best_match_first(tab);
            let reason = best_first.then(|| crate::query::BEST_MATCH_FIRST.to_owned());
            if let Some(i) = segmented(
                ui,
                theme,
                Id::new(("vp_dir", tid)),
                &dir,
                (!best_first).then_some(cur),
                false,
                &[reason.clone(), reason],
            ) && i != cur
            {
                tab.prefs.sort.ascending = i == 0;
                view_changed(tab);
            }
        }
    }
    // ---- grouping
    section_label(ui, theme, "Group by");
    let groups = [
        (GroupBy::None, "None", CommandId::GroupNone),
        (GroupBy::Type, "Type", CommandId::GroupByType),
        (GroupBy::Modified, "Date", CommandId::GroupByDate),
        (GroupBy::Size, "Size", CommandId::GroupBySize),
    ];
    let gi: Vec<(&str, &str)> = groups.iter().map(|(_, l, _)| ("", *l)).collect();
    let gsel = groups.iter().position(|(g, _, _)| *g == tab.prefs.group);
    if let Some(i) = segmented(ui, theme, Id::new(("vp_group", tid)), &gi, gsel, false, &[]) {
        sh.run(groups[i].2);
    }

    ui.add_space(4.0);
    menu::separator(ui);
    if switch_row(
        ui,
        theme,
        Id::new(("vp_hidden", tid)),
        sh.cfg.show_hidden,
        "Show hidden files",
    ) {
        sh.run(CommandId::ToggleHidden);
    }
    if switch_row(
        ui,
        theme,
        Id::new(("vp_folders_first", tid)),
        sh.cfg.folders_first,
        "Folders first",
    ) {
        sh.run(CommandId::ToggleFoldersFirst);
    }

    // ---- zoom
    menu::separator(ui);
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 34.0), Sense::hover());
    let minus = Rect::from_min_size(row.min, vec2(32.0, 32.0));
    let reset = Rect::from_min_size(pos2(row.right() - 32.0, row.top()), vec2(32.0, 32.0));
    let plus = reset.translate(vec2(-36.0, 0.0));
    if small_button(ui, theme, minus, Id::new(("vp_zoom_out", tid)), ph::MINUS)
        .tip("Smaller icons")
        .clicked()
    {
        sh.run(CommandId::ZoomOut);
    }
    if small_button(ui, theme, plus, Id::new(("vp_zoom_in", tid)), ph::PLUS)
        .tip("Larger icons")
        .clicked()
    {
        sh.run(CommandId::ZoomIn);
    }
    let rr = small_button(
        ui,
        theme,
        reset,
        Id::new(("vp_zoom_reset", tid)),
        ph::ARROW_COUNTER_CLOCKWISE,
    );
    if rr
        .tip(format!(
            "Reset icon size ({} px)",
            sh.cfg.default_view.zoom.round()
        ))
        .clicked()
    {
        sh.run(CommandId::ZoomReset);
    }
    let slider_r = Rect::from_x_y_ranges(minus.right() + 8.0..=plus.left() - 8.0, row.y_range());
    let mut z = tab.prefs.zoom;
    let r = ui
        .scope_builder(
            UiBuilder::new()
                .max_rect(slider_r)
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                ui.spacing_mut().slider_width = slider_r.width();
                // (not that of the rows)
                ui.visuals_mut().selection.bg_fill = theme.chosen_text();
                ui.add(
                    egui::Slider::new(&mut z, 16.0..=256.0)
                        .logarithmic(true)
                        .show_value(false),
                )
            },
        )
        .inner;
    let size = format!("Icon size {} px", tab.prefs.zoom.round());
    let r = r.named("Icon size").tip(size);
    if r.changed() {
        tab.prefs.zoom = z.round();
        tab.prefs_dirty = true;
    }

    // ---- folder view memory
    menu::separator(ui);
    section_label(ui, theme, "Open new folders in");
    let cur = sh.cfg.new_folder_view;
    let nfv = [
        (NewFolderView::KeepCurrent, "Same"),
        (NewFolderView::Icons, "Icons"),
        (NewFolderView::List, "List"),
        (NewFolderView::Details, "Details"),
        (NewFolderView::Tree, "Tree"),
        (NewFolderView::Columns, "Columns"),
    ];
    let ni: Vec<(&str, &str)> = nfv.iter().map(|(_, l)| ("", *l)).collect();
    let nsel = nfv.iter().position(|(v, _)| *v == cur);
    let r = segmented(ui, theme, Id::new(("vp_nfv", tid)), &ni, nsel, false, &[]);
    if let Some(i) = r.filter(|&i| nfv[i].0 != cur) {
        sh.act(Action::SetNewFolderView(nfv[i].0));
    }
    section_label(ui, theme, "Remember this view");
    let (row, _) = ui.allocate_exact_size(vec2(ui.available_width(), 32.0), Sense::hover());
    let w = (row.width() - 8.0) / 3.0;
    let font = FontId::proportional((body_font(ui).size * 0.93).round());
    for (i, (label, tip, cmd)) in [
        (
            "This folder",
            "Use this view whenever this folder is opened",
            CommandId::SaveFolderView,
        ),
        (
            "Subfolders",
            "Use this view for this folder and everything below it",
            CommandId::SaveFolderViewTree,
        ),
        (
            "Reset",
            "Forget the saved view for this folder",
            CommandId::ResetFolderView,
        ),
    ]
    .into_iter()
    .enumerate()
    {
        let r = Rect::from_min_size(
            pos2(row.left() + i as f32 * (w + 4.0), row.top()),
            vec2(w, row.height()),
        );
        let resp = ui.interact(r, Id::new(("vp_remember", tid, i)), Sense::click());
        let k = if resp.is_pointer_button_down_on() {
            0.18
        } else if resp.hovered() {
            0.12
        } else {
            0.07
        };
        chrome::paint_button(ui, theme, r, 6.0, k, &resp);
        let g = ui.painter().layout_job(views::details::plain_job(
            label,
            theme.text,
            &font,
            r.width() - 8.0,
        ));
        let resp = resp.named(label).described(tip).tip(with_cut(&g, tip));
        ui.painter()
            .galley(r.center() - g.size() / 2.0, g, theme.text);
        if resp.clicked() {
            sh.run(cmd);
        }
    }
}

// ================================================================================== empty states

/// Draws an explanatory empty state when there is nothing to list. Returns true if drawn.
fn empty_state(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared, env: &ViewEnv, rect: Rect) -> bool {
    // (if all groups are collapsed, there are still their headings)
    let has_rows = !tab.visible.order.is_empty() || !tab.visible.groups.is_empty();
    if has_rows || (tab.tree_active() && !tab.tree_rows.is_empty()) {
        return false;
    }
    // no view runs its keyboard handling: forget the previous listing's neighbors
    tab.nav_neighbors = Default::default();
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
        constraints.push(if t.is_empty() {
            "no types selected".into()
        } else {
            format!(
                "{} type{} selected",
                t.len(),
                if t.len() == 1 { "" } else { "s" }
            )
        });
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
        Kind::Searching => (
            "",
            "Searching…".into(),
            constraints.join(" · "),
            theme.text_dim,
        ),
        Kind::Error(m) => (
            ph::WARNING_CIRCLE,
            "This folder can't be read".into(),
            m.clone(),
            theme.error,
        ),
        Kind::Empty if crate::fs::starred::is_starred(&tab.location) => (
            ph::STAR,
            "No starred items".into(),
            "Right-click a file or folder and choose Add to Starred".into(),
            theme.text_dim,
        ),
        Kind::Empty => (
            ph::FOLDER_DASHED,
            "This folder is empty".into(),
            if sh.cfg.show_hidden {
                String::new()
            } else {
                "Hidden files are not shown".into()
            },
            theme.text_dim,
        ),
        Kind::NoMatch => (
            ph::MAGNIFYING_GLASS,
            "No matching items".into(),
            constraints.join(" · "),
            theme.text_dim,
        ),
    };

    let center = egui::pos2(
        rect.center().x,
        rect.top() + (rect.height() * 0.38).max(60.0),
    );
    let painter = ui.painter();
    if icon.is_empty() {
        let sr = Rect::from_center_size(center, vec2(22.0, 22.0));
        egui::Spinner::new()
            .size(22.0)
            .color(theme.accent)
            .paint_at(ui, sr);
        ui.ctx().request_repaint();
    } else {
        painter.text(
            center,
            Align2::CENTER_CENTER,
            icon,
            FontId::proportional(40.0),
            color.gamma_multiply(0.8),
        );
    }
    painter.text(
        center + vec2(0.0, 34.0),
        Align2::CENTER_CENTER,
        title,
        FontId::proportional(15.0),
        if matches!(kind, Kind::Error(_)) {
            theme.error
        } else {
            theme.text
        },
    );
    if !sub.is_empty() {
        let width = (rect.width() - 40.0).max(60.0);
        let sub = super::dialogs::no_lone_word_within(ui, &sub, &env.small, width);
        let g = painter.layout(sub, env.small.clone(), theme.text_dim, width);
        let mut job_pos = center + vec2(-g.size().x / 2.0, 52.0);
        job_pos.x = job_pos.x.max(rect.left() + 20.0);
        painter.galley(job_pos, g, theme.text_dim);
    }
    if matches!(kind, Kind::NoMatch)
        && (tab.query.flatten
            || !tab.query.text.is_empty()
            || tab.query.types.is_some()
            || !tab.query.show_files
            || !tab.query.show_folders)
    {
        let br = Rect::from_center_size(center + vec2(0.0, 90.0), vec2(120.0, 26.0));
        let button = accent_button("Clear filters", theme.accent, theme.on_accent);
        if ui.place(br, button).clicked() {
            sh.run(CommandId::ClearFilter);
        }
    }
    true
}

// ================================================================================== footer

/// The buttons beside the filter box: as many as there is room for before `end`. Returns where
/// they end.
fn filter_buttons(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared, at: Pos2, end: f32) -> f32 {
    let theme = sh.theme;
    let tid = tab.id;
    let mut x = at.x;
    let mut slot = || {
        let r = Rect::from_center_size(pos2(x + 15.0, at.y), vec2(30.0, 28.0));
        let fits = r.right() + 4.0 <= end;
        x += if fits { 32.0 } else { 0.0 };
        fits.then_some(r)
    };
    if let Some(r) = slot() {
        let b = icon_btn(
            ui,
            r,
            Id::new(("f_expand", tid)),
            ph::TREE_STRUCTURE,
            true,
            tab.query.flatten,
            theme,
        );
        if tip(
            b,
            sh,
            "Expand: search all subfolders",
            Some(CommandId::ToggleExpand),
        )
        .clicked()
        {
            sh.run(CommandId::ToggleExpand);
        }
    }
    let types_on = tab.query.types.is_some();
    let list = Id::new(("types", tid));
    let opens = std::mem::take(&mut tab.open_types);
    if opens {
        egui::Popup::open_id(ui.ctx(), list);
        // (what is typed takes the place of the last search)
        let last: Option<String> = ui.data(|d| d.get_temp(type_search(tid)));
        let end = CCursor::new(last.map_or(0, |search| search.chars().count()));
        let all = CCursorRange::two(CCursor::new(0), end);
        views::give_keyboard(ui, type_search_id(tid), all);
    }
    let popup = if let Some(r) = slot() {
        let tb = icon_btn(
            ui,
            r,
            Id::new(("f_types", tid)),
            ph::FUNNEL,
            true,
            types_on,
            theme,
        );
        let tb = tip(tb, sh, "Filter by type", Some(CommandId::TypeFilter));
        egui::Popup::from_toggle_button_response(&tb).id(list)
    } else {
        // (its keys open it also where there is no room for the button)
        let beside = Rect::from_center_size(at, vec2(0.0, 28.0));
        egui::Popup::new(list, ui.ctx().clone(), beside, ui.layer_id()).open_memory(None)
    };
    popup
        .style(menu::style)
        .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
        .width(280.0)
        .show(|ui| type_popup(ui, tab, sh));
    if opens && !views::behind_dialog(ui) {
        // (egui draws it unseen at first, which takes the keyboard away again)
        ui.memory_mut(|m| m.request_focus(type_search_id(tid)));
    }
    let Some(r) = slot() else { return x };
    let fb = icon_btn(
        ui,
        r,
        Id::new(("f_folders", tid)),
        ph::FOLDER,
        true,
        !tab.query.show_folders,
        theme,
    );
    if tip(
        fb.named("Hide folders"), // (it is pressed while they are hidden)
        sh,
        if tab.query.show_folders {
            "Hide folders"
        } else {
            "Show folders"
        },
        None,
    )
    .clicked()
    {
        tab.query.show_folders = !tab.query.show_folders;
        tab.visible_dirty = true;
    }
    let Some(r) = slot() else { return x };
    let fb = icon_btn(
        ui,
        r,
        Id::new(("f_files", tid)),
        ph::FILE,
        true,
        !tab.query.show_files,
        theme,
    );
    if tip(
        fb.named("Hide files"), // (it is pressed while they are hidden)
        sh,
        if tab.query.show_files {
            "Hide files"
        } else {
            "Show files"
        },
        None,
    )
    .clicked()
    {
        tab.query.show_files = !tab.query.show_files;
        tab.visible_dirty = true;
    }
    x
}

/// The least width of the filter field with its icon and the button that clears it. A narrower one has only the text.
const MIN_FILTER: f32 = 64.0;

/// The buttons that jump to the top and the bottom of the files, while there is anything to scroll. Returns where the room
/// for the rest of the bar ends.
fn jump_buttons(ui: &Ui, tab: &mut Tab, sh: &Shared, rect: Rect) -> f32 {
    // (after several splits, a panel has only room for the filter; the buttons and the gaps are 82 wide)
    let shown = sh.cfg.show_jump_buttons && rect.width() >= 82.0 + MIN_FILTER;
    let Some(scrolled) = tab.scrolled.filter(|_| shown) else {
        return rect.right();
    };
    let sideways = tab.prefs.mode == ViewMode::List && !tab.query.flatten;
    let columns = tab.columns_active();
    let mut right = rect.right() - 8.0;
    for (edge, cmd) in [
        (Edge::Bottom, CommandId::JumpToBottom),
        (Edge::Top, CommandId::JumpToTop),
    ] {
        let glyph = match (edge, sideways) {
            (Edge::Top, false) => ph::ARROW_LINE_UP,
            (Edge::Bottom, false) => ph::ARROW_LINE_DOWN,
            (Edge::Top, true) => ph::ARROW_LINE_LEFT,
            (Edge::Bottom, true) => ph::ARROW_LINE_RIGHT,
        };
        let (end, key, item) = match edge {
            Edge::Top => (if sideways { "start" } else { "top" }, "Home", "first"),
            Edge::Bottom => (if sideways { "end" } else { "bottom" }, "End", "last"),
        };
        // (the others can be scrolled as well)
        let of = if columns {
            " of the current folder"
        } else {
            ""
        };
        let keys = match sh.shortcut(cmd) {
            keys if keys.is_empty() => keys,
            keys => format!("  ({keys})"),
        };
        let name = format!("Jump to the {end}{of}");
        let text = format!("{name}{keys}\n{key} also selects the {item} item");
        let r = Rect::from_min_max(
            pos2(right - 28.0, rect.center().y - 13.5),
            pos2(right, rect.center().y + 14.5),
        );
        let id = Id::new(("f_jump", tab.id, cmd));
        let button = icon_btn(ui, r, id, glyph, !scrolled.is_at(edge), None, sh.theme);
        if tip(button.named(&name), sh, &text, None).clicked() {
            tab.jump_to(edge);
            ui.ctx().request_repaint();
        }
        right = r.left() - 2.0;
    }
    right
}

fn footer_bar(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared, rect: Rect, focused: bool) {
    let theme = sh.theme;
    let tid = tab.id;
    let cy = rect.center().y + 0.5;
    let font = FontId::proportional((body_font(ui).size * 0.93).round());

    // ---------------------------------------------------------------- filter box
    let end = jump_buttons(ui, tab, sh, rect);
    let box_w = (rect.width() * 0.36).clamp(120.0, 340.0);
    // (the narrowest panel has less room beside the buttons)
    let box_w = box_w.min(end - rect.left() - 14.0).max(0.0);
    let fbox = Rect::from_min_size(pos2(rect.left() + 8.0, cy - 14.0), vec2(box_w, 28.0));
    let fid = Id::new(("filter", tid));
    let has_focus = ui.ctx().memory(|m| m.has_focus(fid));
    let (fill, border) = chrome::field(theme, theme.bg, Stroke::new(1.0, theme.separator));
    let border = match &theme.parts {
        _ if !has_focus => border,
        // that of egui's own fields, which the theme has a look for
        Some(_) => ui.visuals().selection.stroke,
        None => Stroke::new(1.0, theme.accent),
    };
    ui.painter()
        .rect(fbox, theme.round(8.0), fill, border, StrokeKind::Inside);
    let active_filter = !tab.query.text.is_empty();
    let roomy = box_w >= MIN_FILTER;
    if roomy {
        ui.painter().text(
            pos2(fbox.left() + 15.0, cy),
            Align2::CENTER_CENTER,
            ph::MAGNIFYING_GLASS,
            FontId::proportional(15.0),
            if active_filter || has_focus {
                theme.accent
            } else {
                theme.text_dim
            },
        );
    }
    if tab.focus_filter {
        tab.focus_filter = false;
        let end = CCursor::new(tab.query.text.chars().count());
        views::give_keyboard(ui, fid, CCursorRange::one(end));
    }
    // Down arrow leaves the filter for the list
    let mut to_list = false;
    if has_focus && ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowDown)) {
        ui.ctx().memory_mut(|m| m.surrender_focus(fid));
        to_list = true;
    }
    // (Esc clears it as well)
    let clears = active_filter && roomy;
    let clear_w = if clears { 20.0 } else { 0.0 };
    let edit_r = Rect::from_min_max(
        pos2(fbox.left() + if roomy { 28.0 } else { 6.0 }, fbox.top()),
        pos2(fbox.right() - 4.0 - clear_w, fbox.bottom()),
    );
    let before = tab.query.text.clone();
    let out = ui
        .scope_builder(
            UiBuilder::new()
                .max_rect(edit_r)
                .layout(Layout::left_to_right(Align::Center)),
            |ui| {
                egui::TextEdit::singleline(&mut tab.query.text)
                    .id(fid)
                    .hint_text(
                        RichText::new(if tab.query.flatten {
                            "Search subfolders…"
                        } else {
                            "Filter…"
                        })
                        .color(theme.text_dim),
                    )
                    .font(font.clone())
                    .text_color(theme.text)
                    .frame(egui::Frame::NONE.inner_margin(egui::Margin::symmetric(2, 2)))
                    .desired_width(edit_r.width())
                    .show(ui)
            },
        )
        .inner;
    let resp = out.response.response.named(match tab.query.flatten {
        true => "Search subfolders",
        false => "Filter",
    });
    if tab.query.text != before {
        tab.visible_dirty = true;
        tab.scroll_to_cursor = true;
    }
    if views::lost_keyboard(ui, &resp) {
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
    if clears {
        let cr = Rect::from_center_size(pos2(fbox.right() - 14.0, cy), vec2(22.0, 22.0));
        let c = icon_btn(
            ui,
            cr,
            Id::new(("filter_clear", tid)),
            ph::X,
            true,
            None,
            theme,
        );
        if c.named("Clear the filter").clicked() {
            tab.query.text.clear();
            tab.visible_dirty = true;
        }
    }

    let left_end = filter_buttons(ui, tab, sh, pos2(fbox.right() + 6.0, cy), end) + 6.0;

    // ---------------------------------------------------------------- right side (right to left)
    let mut rx = end - 10.0;
    // counts
    let (tot_dirs, tot_files) = tab
        .listing
        .entries
        .iter()
        .fold((0usize, 0usize), |(d, f), e| {
            if e.is_dir() { (d + 1, f) } else { (d, f + 1) }
        });
    let filtered = tab.query.types.is_some() || !tab.query.text.trim().is_empty();
    let fmt = |v: usize, t: usize| {
        if filtered && v != t {
            format!("{v}/{t}")
        } else {
            v.to_string()
        }
    };
    right_label(
        ui,
        &mut rx,
        left_end,
        cy,
        format!("{}  {}", ph::FILE, fmt(tab.visible.n_files, tot_files)),
        theme.text_dim,
        font.clone(),
    );
    let r = right_label(
        ui,
        &mut rx,
        left_end,
        cy,
        format!("{}  {}", ph::FOLDER, fmt(tab.visible.n_dirs, tot_dirs)),
        theme.text_dim,
        font.clone(),
    );
    rx = r.left() - 14.0;

    // selection
    if !tab.selection.is_empty() {
        let (bytes, hidden) = selection_sums(tab, sh);
        let n = tab.selection.len();
        let mut text = if bytes > 0 {
            format!("{n} selected · {}", crate::query::format_size(bytes))
        } else {
            format!("{n} selected")
        };
        if hidden > 0 {
            text.push_str(&format!(" ({hidden} hidden by filter)"));
        }
        right_label(ui, &mut rx, left_end, cy, text, theme.text, font.clone());
    } else {
        tab.selection_sums.take();
    }

    // scan state
    match &tab.listing.state {
        ScanState::Loading | ScanState::Partial => {
            let label = if tab.listing.state == ScanState::Partial {
                format!("Scanning… {}", tab.listing.entries.len())
            } else {
                "Loading…".to_string()
            };
            let r = right_label(
                ui,
                &mut rx,
                left_end,
                cy,
                label,
                theme.text_dim,
                font.clone(),
            );
            let sr = Rect::from_center_size(egui::pos2(r.left() - 10.0, cy), vec2(12.0, 12.0));
            if sr.left() > left_end {
                egui::Spinner::new()
                    .size(12.0)
                    .color(theme.accent)
                    .paint_at(ui, sr);
            }
            rx = sr.left() - 12.0;
            let _ = rx;
        }
        ScanState::Error(m) if !tab.listing.entries.is_empty() => {
            let mut short: String = m.chars().take(48).collect();
            let is_cut = short.len() < m.len();
            if is_cut {
                short.push('…');
            }
            let r = right_label(
                ui,
                &mut rx,
                left_end,
                cy,
                format!("{}  {short}", ph::WARNING_CIRCLE),
                theme.error,
                font.clone(),
            );
            if is_cut && r.left() > left_end {
                let cut = ui.interact(r, Id::new(("f_error", tid)), Sense::hover());
                cut.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, m));
                cut.tip(m);
            }
        }
        _ => {}
    }
    if tab.listing.error_count > 0 {
        let n = tab.listing.error_count;
        let r = right_label(
            ui,
            &mut rx,
            left_end,
            cy,
            format!(
                "{}  {n} error{}",
                ph::WARNING,
                if n == 1 { "" } else { "s" }
            ),
            theme.warning,
            font.clone(),
        );
        if sh.cfg.show_tooltips {
            ui.interact(r, Id::new(("f_errs", tid)), Sense::hover())
                .on_hover_text(super::dialogs::no_lone_word(
                    "Some items could not be read (permission denied or vanished during the scan)",
                ));
        }
    }
    let _ = focused;
}

/// Paint a label right-aligned at `*rx` (moving `*rx` left); hidden if it would overlap `left_end`.
fn right_label(
    ui: &Ui,
    rx: &mut f32,
    left_end: f32,
    cy: f32,
    text: String,
    color: Color32,
    font: FontId,
) -> Rect {
    let g = ui.painter().layout_no_wrap(text, font, color);
    let r = Rect::from_min_size(
        egui::pos2(*rx - g.size().x, cy - g.size().y / 2.0),
        g.size(),
    );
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
        ViewMode::Columns => ph::COLUMNS,
    }
}

/// Put the cursor on the first visible item if it is not on a visible one (filter → list).
fn put_cursor_on_first(tab: &mut Tab) {
    let is_visible = |cursor| tab.visible_paths().any(|path| path == cursor);
    let first = match tab.cursor.as_ref().is_some_and(is_visible) {
        true => None,
        false => tab.visible_paths().next().cloned(),
    };
    if let Some(p) = first {
        tab.cursor = Some(p.clone());
        tab.selection = [p.clone()].into_iter().collect();
        tab.anchor = Some(p);
    }
    tab.scroll_to_cursor = true;
}

/// What [`selection_sums`] has found out, for one state of the files and the selection.
#[derive(Debug, Default)]
pub struct SelectionSums {
    key: (usize, u64, u64),
    files: u64,
    pub(crate) dirs: Vec<PathBuf>,
    in_dirs: (u64, u64),
    hidden: usize,
}

/// Total size of the selected items (files + known folder sizes), and how many of them are hidden by
/// filters. For both, all files of the folder are looked at, so this is only done if something has changed.
fn selection_sums(tab: &Tab, sh: &Shared) -> (u64, usize) {
    let key = (
        std::sync::Arc::as_ptr(&tab.listing.entries) as usize,
        tab.selection.version(),
        // (this is another one for each change of `tree_rows`, too)
        tab.visible_gen,
    );
    let mut sums = tab.selection_sums.borrow_mut();
    let before = (sums.key == key).then_some(sums.in_dirs);
    if before.is_none() {
        let (mut files, mut dirs) = (0, Vec::new());
        for e in tab.listing.entries.iter() {
            if !tab.selection.contains(&e.path) {
                continue;
            }
            match e.is_dir() {
                true => dirs.push(e.path.clone()),
                false => files += e.size.unwrap_or(0),
            }
        }
        let hidden = tab.hidden_selection_count();
        *sums = SelectionSums {
            key,
            files,
            dirs,
            in_dirs: (0, 0),
            hidden,
        };
    }
    sums.in_dirs = sh.dirs.bytes_in(&sums.dirs, before);
    (sums.files + sums.in_dirs.0, sums.hidden)
}

pub fn type_search_id(tab: crate::workspace::TabId) -> Id {
    Id::new(("type_search_edit", tab))
}

/// Where the text in that field is kept.
fn type_search(tab: crate::workspace::TabId) -> Id {
    Id::new(("type_search", tab))
}

fn type_popup(ui: &mut Ui, tab: &mut Tab, sh: &Shared) {
    let theme = sh.theme;
    let sid = type_search(tab.id);
    let mut search: String = ui.ctx().data(|d| d.get_temp(sid)).unwrap_or_default();
    let n_types = tab.visible.type_counts.len();
    let r = ui.add(
        egui::TextEdit::singleline(&mut search)
            .id(type_search_id(tab.id))
            .hint_text(format!("{}  Filter {n_types} types…", ph::MAGNIFYING_GLASS))
            .desired_width(f32::INFINITY),
    );
    let r = r.named("Filter types");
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
    menu::separator(ui);
    let all: BTreeSet<String> = tab
        .visible
        .type_counts
        .iter()
        .map(|(e, _)| e.clone())
        .collect();
    let q = search.to_lowercase();
    let mut toggle: Option<String> = None;
    egui::ScrollArea::vertical()
        .max_height(320.0)
        .auto_shrink([false, true])
        .show(ui, |ui| {
            menu::flat_rows(ui);
            if tab.visible.type_counts.is_empty() {
                let text = super::dialogs::no_lone_word_in(
                    ui,
                    "No types in this folder",
                    egui::TextStyle::Body,
                );
                ui.label(RichText::new(text).color(theme.text_dim));
            }
            for (ext, count) in &tab.visible.type_counts {
                let label = icons::type_label_ext(ext);
                let shown_ext = if ext == "/" || ext.is_empty() {
                    String::new()
                } else {
                    format!(".{ext}")
                };
                if !q.is_empty() && !label.to_lowercase().contains(&q) && !ext.contains(&q) {
                    continue;
                }
                let checked = tab.query.types.as_ref().is_none_or(|s| s.contains(ext));
                let text = if shown_ext.is_empty() {
                    label
                } else {
                    format!("{label}  {shown_ext}")
                };
                let (glyph, color) = if checked {
                    (ph::CHECK_SQUARE, theme.accent)
                } else {
                    (ph::SQUARE, theme.text_dim)
                };
                let resp = ui.add(
                    Row::new(glyph, text)
                        .icon_color(color)
                        .trailing(count.to_string()),
                );
                if resp.shows(Role::CheckBox, checked).clicked() {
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
