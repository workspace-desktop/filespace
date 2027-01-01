//! Quick Access sidebar: Places (XDG dirs), Bookmarks (drag folders in, remove, offline
//! indicator), Drives (usage bars, eject), Recents (optional), Trash.
//!
//! No filesystem calls happen while painting: existence / symlink checks for rows go through
//! a small background probe cache, and eject runs on its own thread.

use crate::commands::{Action, CommandId};
use crate::model::Mount;
use crate::ui::{
    FileDrag, Shared, Theme,
    menu::{self, Row},
    tips::{Tip, with_cut},
};
use crate::workspace::{Destination, Workspace};
use egui::{
    Color32, CursorIcon, FontId, Id, Rect, Sense, Stroke, StrokeKind, WidgetInfo, WidgetType, pos2,
    vec2,
};
use egui_phosphor::regular as ph;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

const MAX_RECENTS: usize = 8;

pub fn show(ui: &mut egui::Ui, sh: &mut Shared, ws: &Workspace) {
    let current = ws.tab().location.clone();
    let ctx = ui.ctx().clone();
    sh.assets.icons.set_palette(sh.theme.text, sh.theme.accent);

    // gather every path we display so a single background probe covers them
    let mut probe_list: Vec<PathBuf> = sh.places.iter().map(|(_, p)| p.clone()).collect();
    probe_list.extend(sh.user.bookmarks.iter().map(|b| b.path.clone()));
    if sh.cfg.track_recents && sh.cfg.show_recent_locations {
        probe_list.extend(sh.user.recents.iter().take(MAX_RECENTS).cloned());
    }
    let trash = trash_dir();
    probe_list.push(trash.clone());
    let probes = probe(&ctx, &probe_list);

    egui::ScrollArea::vertical()
        .id_salt("quick-access")
        .auto_shrink([false, false])
        .scroll_bar_visibility(egui::scroll_area::ScrollBarVisibility::VisibleWhenNeeded)
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add_space(6.0);

            // ---- Places
            section(ui, sh, "places", "Places", |ui, sh| {
                let places = sh.places.to_vec();
                for (label, path) in places.iter().filter(|(_, p)| *p != trash) {
                    if !sh.cfg.hidden_places.contains(path) {
                        let info = probes.get(path).copied();
                        let spec = RowSpec {
                            icon: place_icon(label, path),
                            sys: place_sys_icon(label, path),
                            icon_color: sh.theme.text_dim,
                            label: label.clone(),
                            active: *path == current,
                            dim: false,
                            warn: false,
                            link: info.is_some_and(|i| i.link),
                            tip: String::new(),
                        };
                        // (two of them can be the same folder)
                        let r = row(ui, sh, &spec, Id::new(("qa-place", label, path)));
                        handle_path_row(ui, sh, &r, path, PathRowKind::Place);
                    }
                    if label == "Home" {
                        let recent = crate::fs::recent::location();
                        if !sh.cfg.hidden_places.contains(&recent) {
                            let refresh = match sh.shortcut(CommandId::Refresh) {
                                keys if keys.is_empty() => keys,
                                keys => format!("; refresh with {keys}"),
                            };
                            let spec = RowSpec { icon: ph::CLOCK_COUNTER_CLOCKWISE, sys: &["document-open-recent-symbolic"], icon_color: sh.theme.text_dim,
                                label: "Recent".into(), active: crate::fs::recent::is_recent(&current), dim: false, warn: false, link: false,
                                tip: format!("Files created, modified or accessed in the last 30 days in Home. Newest 1,000{refresh}.") };
                            let r = row(ui, sh, &spec, Id::new("qa-recent-files"));
                            if r.clicked() || r.middle_clicked() {
                                sh.act(Action::Navigate { tab: None, path: recent.clone(), dest: if r.middle_clicked() { crate::workspace::Destination::BackgroundTab } else { crate::workspace::Destination::CurrentTab } });
                            }
                            menu::context(&r, |ui| remove_place_menu(ui, sh, &recent, "Recent"));
                        }
                        if !sh.cfg.hidden_places.contains(&crate::fs::starred::location()) {
                            let spec = RowSpec { icon: ph::STAR, sys: &["starred-symbolic"], icon_color: sh.theme.text_dim,
                                label: "Starred".into(), active: crate::fs::starred::is_starred(&current), dim: false, warn: false, link: false,
                                tip: "Files and folders you starred. Right-click an item to add or remove it.".into() };
                            let r = row(ui, sh, &spec, Id::new("qa-starred-files"));
                            if r.clicked() || r.middle_clicked() {
                                sh.act(Action::Navigate { tab: None, path: crate::fs::starred::location(), dest: if r.middle_clicked() { crate::workspace::Destination::BackgroundTab } else { crate::workspace::Destination::CurrentTab } });
                            }
                            menu::context(&r, |ui| remove_place_menu(ui, sh, &crate::fs::starred::location(), "Starred"));
                        }
                    }
                }
                if !sh.cfg.hidden_places.contains(&trash) && probes.get(&trash).is_some_and(|i| i.exists) {
                    let spec = RowSpec {
                        icon: ph::TRASH,
                        sys: &["user-trash-symbolic"],
                        icon_color: sh.theme.text_dim,
                        label: "Trash".into(),
                        active: current == trash,
                        dim: false,
                        warn: false,
                        link: false,
                        tip: String::new(),
                    };
                    let r = row(ui, sh, &spec, Id::new("qa-trash"));
                    handle_path_row(ui, sh, &r, &trash, PathRowKind::Place);
                }
            });

            // ---- Bookmarks
            let top = ui.cursor().top();
            let mut row_hovered_by_drag = false;
            let open = section(ui, sh, "bookmarks", "Bookmarks", |ui, sh| {
                let bookmarks = sh.user.bookmarks.clone();
                if bookmarks.is_empty() {
                    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), sidebar_row_h(sh.theme)), Sense::hover());
                    ui.painter().text(
                        pos2(rect.left() + 12.0, rect.center().y),
                        egui::Align2::LEFT_CENTER,
                        "Drag folders here",
                        FontId::proportional(ui_fs(ui) * 0.88),
                        sh.theme.text_dim.gamma_multiply(0.8),
                    );
                }
                for b in &bookmarks {
                    let info = probes.get(&b.path).copied();
                    let offline = info.is_some_and(|i| !i.exists);
                    let label = b.label.clone().unwrap_or_else(|| display_name(&b.path));
                    let mut tip = b.path.display().to_string();
                    if offline {
                        tip.push_str("\nOffline or missing");
                    }
                    let spec = RowSpec {
                        icon: if offline { ph::WARNING } else { ph::BOOKMARK_SIMPLE },
                        sys: if offline { &[] } else { bookmark_sys_icon(sh.places, &b.path) },
                        icon_color: if offline { sh.theme.warning } else { sh.theme.accent },
                        label,
                        active: b.path == current,
                        dim: offline,
                        warn: offline,
                        link: info.is_some_and(|i| i.link),
                        tip,
                    };
                    let r = row(ui, sh, &spec, Id::new(("qa-bm", &b.path)));
                    if r.dnd_hover_payload::<FileDrag>().is_some() {
                        row_hovered_by_drag = true;
                    }
                    handle_path_row(ui, sh, &r, &b.path, PathRowKind::Bookmark { offline });
                }
            });
            let bottom = ui.cursor().top();
            let sect_rect = Rect::from_min_max(pos2(ui.max_rect().left(), top), pos2(ui.max_rect().right(), bottom.max(top + 1.0)));
            bookmark_drop_target(ui, sh, sect_rect, row_hovered_by_drag, open);

            // ---- Drives
            if !sh.mounts.is_empty() {
                section(ui, sh, "drives", "Drives", |ui, sh| {
                    let mounts = sh.mounts.to_vec();
                    for m in &mounts {
                        drive_row(ui, sh, m, m.mount_point == current);
                    }
                });
            }

            // ---- Recents
            if sh.cfg.track_recents && sh.cfg.show_recent_locations && !sh.user.recents.is_empty() {
                section(ui, sh, "recents", "Recent", |ui, sh| {
                    let recents: Vec<PathBuf> = sh.user.recents.iter().take(MAX_RECENTS).cloned().collect();
                    for p in &recents {
                        let info = probes.get(p).copied();
                        let missing = info.is_some_and(|i| !i.exists);
                        let spec = RowSpec {
                            icon: ph::CLOCK_COUNTER_CLOCKWISE,
                            sys: &["document-open-recent-symbolic"],
                            icon_color: sh.theme.text_dim,
                            label: display_name(p),
                            active: *p == current,
                            dim: missing,
                            warn: false,
                            link: info.is_some_and(|i| i.link),
                            tip: p.display().to_string(),
                        };
                        let r = row(ui, sh, &spec, Id::new(("qa-recent", p)));
                        handle_path_row(ui, sh, &r, p, PathRowKind::Recent);
                    }
                });
            }
            ui.add_space(8.0);
        });
}

// ---------------------------------------------------------------------- sections & rows

/// Collapsible section with a small-caps header. Returns whether it is open.
fn section(
    ui: &mut egui::Ui,
    sh: &mut Shared,
    key: &str,
    title: &str,
    body: impl FnOnce(&mut egui::Ui, &mut Shared),
) -> bool {
    let id = Id::new(("qa-section", key));
    let collapsed = ui
        .ctx()
        .data_mut(|d| *d.get_persisted_mut_or_default::<bool>(id));
    let t = sh.theme;
    // section header: a little air above, label sitting close to its rows (like Nautilus)
    ui.add_space(4.0);
    let h = (ui_fs(ui) * 2.0).round().max(28.0);
    let (rect, resp) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::click());
    let hovered = resp.hovered();
    let color = if hovered { t.text } else { t.text_dim };
    let caret = if collapsed {
        ph::CARET_RIGHT
    } else {
        ph::CARET_DOWN
    };
    let small = FontId::proportional((ui_fs(ui) * 0.78).round());
    let mut job = egui::text::LayoutJob::default();
    job.append(
        &title.to_uppercase(),
        0.0,
        egui::TextFormat {
            font_id: small.clone(),
            color,
            extra_letter_spacing: 0.8,
            ..Default::default()
        },
    );
    let galley = ui.painter().layout_job(job);
    let text_pos = pos2(
        rect.left() + 16.0,
        rect.center().y + 2.0 - galley.size().y / 2.0,
    );
    ui.painter().galley(text_pos, galley.clone(), color);
    if hovered || collapsed {
        ui.painter().text(
            pos2(text_pos.x + galley.size().x + 6.0, rect.center().y + 2.0),
            egui::Align2::LEFT_CENTER,
            caret,
            small,
            color.gamma_multiply(0.8),
        );
    }
    if resp.clicked() {
        ui.ctx().data_mut(|d| d.insert_persisted(id, !collapsed));
    }
    resp.widget_info(|| WidgetInfo::labeled(WidgetType::CollapsingHeader, true, title));
    // (as text: AccessKit doesn't tell screen readers on Linux what is expanded)
    let resp = resp.described(if collapsed { "Collapsed" } else { "Expanded" });
    resp.on_hover_cursor(CursorIcon::PointingHand);
    if !collapsed {
        body(ui, sh);
    }
    ui.add_space(6.0);
    !collapsed
}

struct RowSpec {
    icon: &'static str,
    /// Theme icon names (symbolic, tinted like the label); empty = Phosphor glyph only.
    sys: &'static [&'static str],
    icon_color: Color32,
    label: String,
    active: bool,
    dim: bool,
    warn: bool,
    link: bool,
    /// Its tooltip, which also has the label if that is cut off.
    tip: String,
}

/// What a screen reader says for a row.
fn name_row(row: &egui::Response, name: &str, active: bool) {
    row.widget_info(|| WidgetInfo::selected(WidgetType::SelectableLabel, true, active, name));
}

fn row(ui: &mut egui::Ui, sh: &mut Shared, spec: &RowSpec, id: Id) -> egui::Response {
    let t = sh.theme;
    let h = sidebar_row_h(t);
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
    let resp = ui.interact(rect, id, Sense::click());
    name_row(&resp, &spec.label, spec.active);
    let resp = match spec.dim {
        true => resp.described("Offline or missing"),
        false => resp,
    };
    let drag_over = resp.dnd_hover_payload::<FileDrag>().is_some();
    paint_row_bg(ui, t, rect, resp.hovered(), spec.active, drag_over);
    let fg = if spec.active {
        t.selection_text
    } else if spec.dim {
        t.text_dim
    } else {
        t.text
    };
    let icon_color = if spec.active && !spec.warn {
        t.selection_text
    } else {
        spec.icon_color
    };
    let fs = ui_fs(ui);
    let icon_x = rect.left() + 16.0;
    let icon_center = pos2(icon_x + fs * 0.55, rect.center().y);
    let sys = if spec.sys.is_empty() {
        None
    } else {
        sh.assets.icons.named_icon(spec.sys, sidebar_icon_px(fs))
    };
    match sys {
        Some(ic) => {
            crate::ui::icons::paint_sys_icon(
                ui.painter(),
                &ic,
                icon_center,
                sidebar_icon_px(fs),
                fg,
            );
        }
        None => {
            ui.painter().text(
                icon_center,
                egui::Align2::CENTER_CENTER,
                spec.icon,
                FontId::proportional(fs + 2.0),
                icon_color,
            );
        }
    }
    if spec.link {
        link_overlay(ui.painter(), icon_center, fs, t, spec.active);
    }
    let text_x = icon_x + fs * 1.1 + 12.0;
    let galley = elided(
        ui,
        &spec.label,
        FontId::proportional(fs),
        fg,
        rect.right() - 8.0 - text_x,
    );
    let resp = resp.tip(with_cut(&galley, &spec.tip));
    ui.painter().galley(
        pos2(text_x, rect.center().y - galley.size().y / 2.0),
        galley,
        fg,
    );
    resp
}

fn paint_row_bg(
    ui: &egui::Ui,
    t: &Theme,
    rect: Rect,
    hovered: bool,
    active: bool,
    drag_over: bool,
) {
    let r = rect.shrink2(vec2(6.0, 1.0));
    let radius = t.round(6.0);
    if active {
        ui.painter().rect_filled(r, radius, t.chosen_row());
    } else if hovered {
        let parts = t.parts.as_ref();
        let fill = parts.map_or(t.hover, |parts| parts.sidebar_row_hovered);
        ui.painter().rect_filled(r, radius, fill);
    }
    if drag_over {
        ui.painter()
            .rect_stroke(r, radius, Stroke::new(1.5, t.accent), StrokeKind::Inside);
    }
}

/// Small arrow badge at the bottom-left of an icon marking a symbolic link.
fn link_overlay(p: &egui::Painter, icon_center: egui::Pos2, fs: f32, t: &Theme, active: bool) {
    let c = icon_center + vec2(-fs * 0.42, fs * 0.38);
    let bg = if active { t.chosen_row() } else { t.surface };
    p.circle_filled(c, fs * 0.36, bg);
    p.text(
        c,
        egui::Align2::CENTER_CENTER,
        ph::ARROW_BEND_UP_RIGHT,
        FontId::proportional(fs * 0.62),
        if active { t.selection_text } else { t.text },
    );
}

/// Single-line galley truncated with "…" to `width`.
fn elided(
    ui: &egui::Ui,
    text: &str,
    font: FontId,
    color: Color32,
    width: f32,
) -> std::sync::Arc<egui::Galley> {
    let mut job = egui::text::LayoutJob::simple_singleline(text.to_string(), font, color);
    job.wrap = egui::text::TextWrapping::truncate_at_width(width.max(10.0));
    ui.painter().layout_job(job)
}

#[derive(Clone, Copy, PartialEq)]
enum PathRowKind {
    Place,
    Bookmark { offline: bool },
    Recent,
}

/// Click / middle-click / context menu / file drop handling shared by every path row.
fn handle_path_row(
    ui: &mut egui::Ui,
    sh: &mut Shared,
    r: &egui::Response,
    path: &Path,
    kind: PathRowKind,
) {
    let offline = matches!(kind, PathRowKind::Bookmark { offline: true });
    let ctrl = ui.input(|i| i.modifiers.command);
    if r.clicked() || r.middle_clicked() {
        if offline {
            sh.act(Action::Toast(format!(
                "{} is not available",
                path.display()
            )));
        } else {
            let dest = if r.middle_clicked() || ctrl {
                Destination::NewTab
            } else {
                Destination::CurrentTab
            };
            sh.act(Action::Navigate {
                tab: None,
                path: path.to_path_buf(),
                dest,
            });
        }
    }
    if let Some(drag) = r.dnd_release_payload::<FileDrag>().filter(|_| !offline) {
        sh.drop_paths(
            drag.paths.clone(),
            path.to_path_buf(),
            &ui.input(|i| i.modifiers),
        );
    }
    menu::context(r, |ui| {
        let nav = |sh: &mut Shared, dest| {
            sh.act(Action::Navigate {
                tab: None,
                path: path.to_path_buf(),
                dest,
            })
        };
        ui.add_enabled_ui(!offline, |ui| {
            if ui.add(Row::new(ph::FOLDER_OPEN, "Open")).clicked() {
                nav(sh, Destination::CurrentTab);
                ui.close();
            }
            if ui.add(Row::new(ph::PLUS, "Open in New Tab")).clicked() {
                nav(sh, Destination::NewTab);
                ui.close();
            }
            if ui
                .add(Row::new(ph::SQUARE_SPLIT_HORIZONTAL, "Open in Right Split"))
                .clicked()
            {
                nav(sh, Destination::SplitRight);
                ui.close();
            }
            if ui
                .add(Row::new(ph::SQUARE_SPLIT_VERTICAL, "Open in Bottom Split"))
                .clicked()
            {
                nav(sh, Destination::SplitBottom);
                ui.close();
            }
            if ui
                .add(Row::new(ph::ARROW_SQUARE_OUT, "Open in New Window"))
                .clicked()
            {
                nav(sh, Destination::NewWindow);
                ui.close();
            }
        });
        menu::separator(ui);
        if ui.add(Row::new(ph::COPY, "Copy Path")).clicked() {
            ui.ctx().copy_text(path.display().to_string());
            ui.close();
        }
        match kind {
            PathRowKind::Bookmark { .. } => {
                if ui.add(Row::new(ph::X, "Remove Bookmark")).clicked() {
                    sh.act(Action::RemoveBookmark(path.to_path_buf()));
                    ui.close();
                }
            }
            PathRowKind::Place => {
                if path == trash_dir() {
                    let b = Row::new(ph::TRASH, "Empty Trash…").destructive();
                    if ui.add(b).clicked() {
                        sh.run(crate::commands::CommandId::EmptyTrash);
                        ui.close();
                    }
                }
                let label = sh
                    .places
                    .iter()
                    .find(|(_, p)| p == path)
                    .map(|(label, _)| label.clone())
                    .unwrap_or_else(|| "Trash".into());
                remove_place_menu(ui, sh, path, &label);
            }
            PathRowKind::Recent => {
                if !sh.user.is_bookmarked(path)
                    && ui.add(Row::new(ph::BOOKMARK_SIMPLE, "Bookmark")).clicked()
                {
                    sh.act(Action::AddBookmark(path.to_path_buf()));
                    ui.close();
                }
                if ui
                    .add(Row::new(ph::EYE_SLASH, "Hide Recent Locations"))
                    .clicked()
                {
                    sh.act(Action::SetShowRecentLocations(false));
                    ui.close();
                }
            }
        }
    });
}

fn remove_place_menu(ui: &mut egui::Ui, sh: &mut Shared, path: &Path, label: &str) {
    if ui
        .add(Row::new(ph::X, format!("Remove {label} from Places")))
        .clicked()
    {
        sh.act(Action::HidePlace(path.to_path_buf()));
        ui.close();
    }
}

/// Dropping folders on the Bookmarks section (but not on a row) bookmarks them.
fn bookmark_drop_target(
    ui: &mut egui::Ui,
    sh: &mut Shared,
    rect: Rect,
    over_row: bool,
    open: bool,
) {
    let resp = ui.interact(rect, Id::new("qa-bookmark-drop"), Sense::hover());
    if over_row {
        return;
    }
    if resp.dnd_hover_payload::<FileDrag>().is_some() {
        let t = sh.theme;
        let r = rect.shrink2(vec2(4.0, 1.0));
        ui.painter()
            .rect_filled(r, t.corner_radius, t.accent.gamma_multiply(0.12));
        ui.painter().rect_stroke(
            r,
            t.corner_radius,
            Stroke::new(1.0, t.accent),
            StrokeKind::Inside,
        );
        if !open {
            ui.painter().text(
                pos2(r.right() - 8.0, r.center().y),
                egui::Align2::RIGHT_CENTER,
                "Add bookmark",
                FontId::proportional(ui_fs(ui) * 0.85),
                t.accent,
            );
        }
    }
    if let Some(drag) = resp.dnd_release_payload::<FileDrag>() {
        // one stat per dropped path, only on the drop frame
        match crate::fs::mounts::look(&drag.paths, Path::is_dir) {
            Ok(dirs) => {
                for (p, is_dir) in drag.paths.iter().zip(dirs) {
                    if is_dir && !sh.user.is_bookmarked(p) {
                        sh.act(Action::AddBookmark(p.clone()));
                    }
                }
            }
            Err(e) => sh.act(Action::Toast(e)),
        }
    }
}

fn drive_row(ui: &mut egui::Ui, sh: &mut Shared, m: &Mount, active: bool) {
    let t = sh.theme;
    let fs = ui_fs(ui);
    let small = FontId::proportional((fs * 0.8).round());
    let line_h = sidebar_row_h(t);
    let h = line_h + small.size + 9.0;
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), h), Sense::hover());
    // (one drive can be mounted over another one)
    let id = Id::new(("qa-drive", &m.device, &m.mount_point));
    let resp = ui.interact(rect, id, Sense::click());
    let drag_over = resp.dnd_hover_payload::<FileDrag>().is_some();
    paint_row_bg(ui, t, rect, resp.hovered(), active, drag_over);

    let fg = if active { t.selection_text } else { t.text };
    let dim = if active {
        t.selection_text.gamma_multiply(0.8)
    } else {
        t.text_dim
    };
    let icon_x = rect.left() + 16.0;
    let first_y = rect.top() + line_h / 2.0 + 1.0;
    let icon = if m.removable {
        ph::USB
    } else if m.mount_point == Path::new("/") {
        ph::HARD_DRIVES
    } else {
        ph::HARD_DRIVE
    };
    let sys: &[&str] = if m.removable {
        &["drive-removable-media-symbolic"]
    } else if crate::ui::sysicons::is_network_fs(&m.fs_type) {
        &["folder-remote-symbolic"]
    } else {
        &["drive-harddisk-symbolic"]
    };
    let icon_center = pos2(icon_x + fs * 0.55, first_y);
    match sh.assets.icons.named_icon(sys, sidebar_icon_px(fs)) {
        Some(ic) => {
            crate::ui::icons::paint_sys_icon(
                ui.painter(),
                &ic,
                icon_center,
                sidebar_icon_px(fs),
                fg,
            );
        }
        None => {
            let c = if active { fg } else { t.text_dim };
            ui.painter().text(
                icon_center,
                egui::Align2::CENTER_CENTER,
                icon,
                FontId::proportional(fs + 2.0),
                c,
            );
        }
    }
    let text_x = icon_x + fs * 1.1 + 12.0;
    let label = if m.label.is_empty() {
        display_name(&m.mount_point)
    } else {
        m.label.clone()
    };
    name_row(&resp, &label, active);

    // eject button on the right for removable media
    let mut right = rect.right() - 10.0;
    let ejecting = is_ejecting(&m.mount_point);
    if m.removable {
        let b =
            Rect::from_center_size(pos2(rect.right() - 18.0, first_y), vec2(fs + 6.0, fs + 6.0));
        let br = ui.interact(b, id.with("eject"), Sense::click());
        if br.hovered() {
            ui.painter().rect_filled(b, t.corner_radius, t.hover);
        }
        let color = if br.hovered() { t.text } else { dim };
        if ejecting {
            turning_ring(ui, b.center(), fs, color);
        } else {
            ui.painter().text(
                b.center(),
                egui::Align2::CENTER_CENTER,
                ph::EJECT,
                FontId::proportional(fs),
                color,
            );
        }
        let name = if ejecting { "Ejecting…" } else { "Eject" };
        br.widget_info(|| WidgetInfo::labeled(WidgetType::Button, !ejecting, name));
        let br = br.described(&label).on_hover_text(name);
        if br.clicked() && !ejecting {
            start_eject(ui.ctx().clone(), m.clone());
        }
        right = b.left() - 4.0;
    }
    let g = elided(ui, &label, FontId::proportional(fs), fg, right - text_x);
    let is_cut = g.elided;
    ui.painter()
        .galley(pos2(text_x, first_y - g.size().y / 2.0), g, fg);

    // usage bar
    let frac = m.used_fraction().clamp(0.0, 1.0);
    let bar = Rect::from_min_max(
        pos2(text_x, rect.top() + line_h + 1.0),
        pos2(rect.right() - 12.0, rect.top() + line_h + 4.0),
    );
    let track = if t.dark {
        Color32::from_white_alpha(22)
    } else {
        Color32::from_black_alpha(22)
    };
    ui.painter().rect_filled(bar, 2.0, track);
    let fill_color = if frac > 0.9 {
        t.warning
    } else if active {
        t.selection_text
    } else {
        t.usage
    };
    let mut filled = bar;
    filled.set_right(bar.left() + bar.width() * frac);
    ui.painter().rect_filled(filled, 2.0, fill_color);
    let usage = if m.total > 0 {
        format!(
            "{} free of {}",
            crate::query::format_size(m.free),
            crate::query::format_size(m.total)
        )
    } else {
        m.fs_type.clone()
    };
    let g = elided(ui, &usage, small, dim, rect.right() - 12.0 - text_x);
    ui.painter()
        .galley(pos2(text_x, bar.bottom() + 2.0), g, dim);

    let ctrl = ui.input(|i| i.modifiers.command);
    let about = |ui: &mut egui::Ui| {
        let whole = |ui: &egui::Ui, text: &str| {
            crate::ui::dialogs::no_lone_word_in(ui, text, egui::TextStyle::Body)
        };
        if is_cut {
            ui.label(whole(ui, &label));
        }
        let place = whole(ui, &m.mount_point.display().to_string());
        ui.label(egui::RichText::new(place).strong());
        ui.label(whole(ui, &format!("{}  ·  {}", m.device, m.fs_type)));
        if m.total > 0 {
            let usage = format!("{usage}  ·  {:.0}% used", frac * 100.0);
            ui.label(whole(ui, &usage));
        }
    };
    let resp = match resp.is_covered() {
        true => resp,
        false => resp.on_hover_ui(about),
    };
    if resp.clicked() || resp.middle_clicked() {
        let dest = if resp.middle_clicked() || ctrl {
            Destination::NewTab
        } else {
            Destination::CurrentTab
        };
        sh.act(Action::Navigate {
            tab: None,
            path: m.mount_point.clone(),
            dest,
        });
    }
    if let Some(drag) = resp.dnd_release_payload::<FileDrag>() {
        sh.drop_paths(
            drag.paths.clone(),
            m.mount_point.clone(),
            &ui.input(|i| i.modifiers),
        );
    }
    let mp = m.mount_point.clone();
    let removable = m.removable;
    let m2 = m.clone();
    menu::context(&resp, |ui| {
        if ui.add(Row::new(ph::PLUS, "Open in New Tab")).clicked() {
            sh.act(Action::Navigate {
                tab: None,
                path: mp.clone(),
                dest: Destination::NewTab,
            });
            ui.close();
        }
        if ui
            .add(Row::new(ph::SQUARE_SPLIT_HORIZONTAL, "Open in Right Split"))
            .clicked()
        {
            sh.act(Action::Navigate {
                tab: None,
                path: mp.clone(),
                dest: Destination::SplitRight,
            });
            ui.close();
        }
        if ui.add(Row::new(ph::COPY, "Copy Path")).clicked() {
            ui.ctx().copy_text(mp.display().to_string());
            ui.close();
        }
        if removable {
            menu::separator(ui);
            if ui
                .add_enabled(!ejecting, Row::new(ph::EJECT, "Eject"))
                .clicked()
            {
                start_eject(ui.ctx().clone(), m2.clone());
                ui.close();
            }
        }
    });
}

// ---------------------------------------------------------------------- helpers

/// About 30 frames a second. (egui takes the time of a frame off.)
const RING_FRAME: Duration = Duration::from_millis(50);

/// Phosphor's `CIRCLE_NOTCH` at the font size `fs`, turning once a second. (`egui::Spinner` has lines
/// that are much too thick for this size.)
fn turning_ring(ui: &egui::Ui, center: egui::Pos2, fs: f32, color: Color32) {
    use std::f32::consts::TAU;
    const GAP: f32 = TAU / 8.0;
    const PARTS: u8 = 32;

    let rect = Rect::from_center_size(center, vec2(fs, fs));
    if !ui.is_rect_visible(rect) {
        return;
    }
    let turned = ui.input(|i| i.time).fract() as f32 * TAU;
    // (the gap is at the top at first)
    let start = turned - TAU / 4.0 + GAP / 2.0;
    let points = (0..=PARTS).map(|i| {
        let angle = start + (TAU - GAP) * f32::from(i) / f32::from(PARTS);
        center + fs * 0.375 * egui::Vec2::angled(angle)
    });
    // (looks as strong as the lines of the icon)
    let stroke = Stroke::new(fs / 13.0, color);
    ui.painter()
        .add(egui::Shape::line(points.collect(), stroke));
    // (enough for a ring of this size, and a slow drive can take minutes)
    ui.ctx().request_repaint_after(RING_FRAME);
}

fn display_name(p: &Path) -> String {
    p.file_name()
        .map(|n| n.to_string_lossy().into_owned())
        .unwrap_or_else(|| p.display().to_string())
}

pub(crate) fn place_icon(label: &str, path: &Path) -> &'static str {
    let home = dirs::home_dir();
    if home.as_deref() == Some(path) {
        return ph::HOUSE;
    }
    let key = path
        .file_name()
        .map(|n| n.to_string_lossy().to_lowercase())
        .unwrap_or_default();
    let label = label.to_lowercase();
    let is = |name: &str| key == name || label == name;
    if is("desktop") {
        ph::DESKTOP
    } else if is("documents") {
        ph::FILE_TEXT
    } else if is("downloads") {
        ph::DOWNLOAD_SIMPLE
    } else if is("music") {
        ph::MUSIC_NOTES
    } else if is("pictures") {
        ph::IMAGE
    } else if is("videos") {
        ph::FILM_STRIP
    } else if is("templates") {
        ph::FILE_DASHED
    } else if is("public") {
        ph::USERS
    } else if path == Path::new("/") {
        ph::HARD_DRIVES
    } else {
        ph::FOLDER
    }
}

/// Theme icon size for sidebar rows (symbolic icons are drawn on a 16 px grid).
fn sidebar_icon_px(fs: f32) -> f32 {
    (fs + 2.0).round().max(16.0)
}

/// Body font size of `ui` (the effective UI font, whether configured or from the desktop).
fn ui_fs(ui: &egui::Ui) -> f32 {
    egui::TextStyle::Body.resolve(ui.style()).size
}

/// Sidebar row height: Nautilus-like 36–40 px rows regardless of the list density.
fn sidebar_row_h(t: &Theme) -> f32 {
    t.row_height.clamp(36.0, 40.0)
}

/// Nautilus-style symbolic icon names for a place row.
pub(crate) fn place_sys_icon(label: &str, path: &Path) -> &'static [&'static str] {
    if label == "Applications" {
        return &["applications-other-symbolic", "folder-symbolic"];
    }
    match place_icon(label, path) {
        g if g == ph::HOUSE => &["user-home-symbolic"],
        g if g == ph::DESKTOP => &["user-desktop-symbolic"],
        g if g == ph::FILE_TEXT => &["folder-documents-symbolic", "folder-symbolic"],
        g if g == ph::DOWNLOAD_SIMPLE => &["folder-download-symbolic", "folder-symbolic"],
        g if g == ph::MUSIC_NOTES => &["folder-music-symbolic", "folder-symbolic"],
        g if g == ph::IMAGE => &["folder-pictures-symbolic", "folder-symbolic"],
        g if g == ph::FILM_STRIP => &["folder-videos-symbolic", "folder-symbolic"],
        g if g == ph::FILE_DASHED => &["folder-templates-symbolic", "folder-symbolic"],
        g if g == ph::USERS => &["folder-publicshare-symbolic", "folder-symbolic"],
        g if g == ph::HARD_DRIVES => &["drive-harddisk-symbolic"],
        _ => &["folder-symbolic"],
    }
}

/// Bookmarks of XDG places keep the place icon; other bookmarks show a folder.
pub(crate) fn bookmark_sys_icon(
    places: &[(String, PathBuf)],
    path: &Path,
) -> &'static [&'static str] {
    match places.iter().find(|(_, p)| p == path) {
        Some((label, p)) => place_sys_icon(label, p),
        None => &["folder-symbolic"],
    }
}

fn trash_dir() -> PathBuf {
    dirs::data_dir()
        .unwrap_or_else(|| PathBuf::from("~/.local/share"))
        .join("Trash")
        .join("files")
}

// ---- background existence / symlink probe

#[derive(Clone, Copy, Debug)]
struct PathInfo {
    exists: bool,
    link: bool,
}

struct ProbeCache {
    map: HashMap<PathBuf, (PathInfo, Instant)>,
}

static PROBE: Mutex<Option<ProbeCache>> = Mutex::new(None);
static PROBE_BUSY: AtomicBool = AtomicBool::new(false);
const PROBE_TTL: Duration = Duration::from_secs(4);

/// Cached (exists, is_symlink) for each path; stale/unknown paths are re-checked on a
/// background thread (unknown paths are absent from the result until then).
fn probe(ctx: &egui::Context, paths: &[PathBuf]) -> HashMap<PathBuf, PathInfo> {
    let mut guard = PROBE.lock().unwrap_or_else(|e| e.into_inner());
    let cache = guard.get_or_insert_with(|| ProbeCache {
        map: HashMap::new(),
    });
    let now = Instant::now();
    let mut out = HashMap::with_capacity(paths.len());
    let mut stale = Vec::new();
    for p in paths {
        match cache.map.get(p) {
            Some((info, at)) => {
                out.insert(p.clone(), *info);
                if now.duration_since(*at) > PROBE_TTL {
                    stale.push(p.clone());
                }
            }
            None => stale.push(p.clone()),
        }
    }
    drop(guard);
    if !stale.is_empty() && !PROBE_BUSY.swap(true, Ordering::AcqRel) {
        let ctx = ctx.clone();
        let spawned = std::thread::Builder::new()
            .name("qa-probe".into())
            .spawn(move || {
                let results: Vec<(PathBuf, PathInfo)> = stale
                    .into_iter()
                    .map(|p| {
                        let link = std::fs::symlink_metadata(&p)
                            .map(|m| m.file_type().is_symlink())
                            .unwrap_or(false);
                        let exists = p.exists();
                        (p, PathInfo { exists, link })
                    })
                    .collect();
                let mut guard = PROBE.lock().unwrap_or_else(|e| e.into_inner());
                let cache = guard.get_or_insert_with(|| ProbeCache {
                    map: HashMap::new(),
                });
                let now = Instant::now();
                for (p, i) in results {
                    cache.map.insert(p, (i, now));
                }
                if cache.map.len() > 512 {
                    cache
                        .map
                        .retain(|_, (_, at)| now.duration_since(*at) < PROBE_TTL * 4);
                }
                drop(guard);
                PROBE_BUSY.store(false, Ordering::Release);
                ctx.request_repaint();
            });
        if spawned.is_err() {
            PROBE_BUSY.store(false, Ordering::Release);
        }
    }
    // keep re-validating while the sidebar is visible
    ctx.request_repaint_after(PROBE_TTL);
    out
}

// ---- eject

#[derive(Default)]
struct EjectState {
    busy: HashSet<PathBuf>,
    messages: Vec<String>,
}

static EJECT: Mutex<Option<EjectState>> = Mutex::new(None);

fn with_eject<R>(f: impl FnOnce(&mut EjectState) -> R) -> R {
    let mut g = EJECT.lock().unwrap_or_else(|e| e.into_inner());
    f(g.get_or_insert_with(EjectState::default))
}

fn is_ejecting(mp: &Path) -> bool {
    with_eject(|s| s.busy.contains(mp))
}

/// What to tell about the drives that were ejected since the last time.
pub fn take_eject_messages() -> Vec<String> {
    with_eject(|s| std::mem::take(&mut s.messages))
}

fn start_eject(ctx: egui::Context, m: Mount) {
    if !with_eject(|s| s.busy.insert(m.mount_point.clone())) {
        return;
    }
    let name = if m.label.is_empty() {
        m.mount_point.display().to_string()
    } else {
        m.label.clone()
    };
    let end = |mount_point: &Path, msg| {
        with_eject(|s| {
            s.busy.remove(mount_point);
            s.messages.push(msg);
        });
    };
    let (drive, called) = (m.mount_point.clone(), name.clone());
    let spawned = std::thread::Builder::new()
        .name("eject".into())
        .spawn(move || {
            let msg = match crate::fs::mounts::eject(&m) {
                Ok(()) => format!("{name} can be safely removed"),
                Err(e) => format!("Could not eject {name}: {e}"),
            };
            end(&m.mount_point, msg);
            ctx.request_repaint();
        });
    // (or the ring would turn forever)
    if let Err(e) = spawned {
        end(&drive, format!("Could not eject {called}: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::accesskit::{Role, Toggled};

    #[test]
    fn place_icons() {
        assert_eq!(
            place_icon("Downloads", Path::new("/home/x/Downloads")),
            ph::DOWNLOAD_SIMPLE
        );
        assert_eq!(
            place_icon("Bilder", Path::new("/home/x/Pictures")),
            ph::IMAGE
        );
        assert_eq!(place_icon("Stuff", Path::new("/srv/stuff")), ph::FOLDER);
    }

    #[test]
    fn display_names() {
        assert_eq!(display_name(Path::new("/a/b")), "b");
        assert_eq!(display_name(Path::new("/")), "/");
    }

    fn draw(
        ctx: &egui::Context,
        time: f64,
        places: &[(String, PathBuf)],
        mut add: impl FnMut(&mut egui::Ui, &mut Shared),
    ) -> egui::FullOutput {
        let cfg = crate::config::Config::default();
        let theme = crate::ui::theme::apply(ctx, &cfg, &Default::default());
        let input = egui::RawInput {
            screen_rect: Some(Rect::from_min_size(pos2(0., 0.), vec2(220., 200.))),
            time: Some(time),
            ..Default::default()
        };
        let mut out = ctx.run_ui(input, |ui| {
            let mut sh = Shared {
                cfg: &cfg,
                user: &Default::default(),
                theme: &theme,
                // (a context of their own: what they load asks for frames, too)
                dirs: &crate::fs::dirload::DirService::new(Default::default()),
                clipboard: &Default::default(),
                templates: &[],
                mounts: &[],
                places,
                assets: &mut crate::ui::assets::AssetCache::with_cache(Default::default(), 1, None),
                actions: &mut vec![],
                open_popup: &mut None,
                focused_panel: crate::workspace::PanelId(1),
            };
            add(ui, &mut sh);
        });
        out.textures_delta.clear();
        out
    }

    /// Draw the row of the drive `m` at `time`. Returns the letters and lines that are not
    /// text, and after how long the next frame is due.
    fn draw_drive(ctx: &egui::Context, m: &Mount, time: f64) -> (String, Vec<Lines>, Duration) {
        let out = draw(ctx, time, &[], |ui, sh| drive_row(ui, sh, m, false));
        let (mut text, mut lines) = (String::new(), vec![]);
        for shape in out.shapes {
            match shape.shape {
                egui::Shape::Text(t) => text.push_str(t.galley.text()),
                egui::Shape::Path(p) => lines.push(p.points),
                _ => {}
            }
        }
        let next = out.viewport_output[&egui::ViewportId::ROOT].repaint_delay;
        (text, lines, next)
    }

    type Lines = Vec<egui::Pos2>;

    fn stick(mount_point: &str) -> Mount {
        Mount {
            mount_point: mount_point.into(),
            device: "/dev/none".into(),
            fs_type: "ext4".into(),
            label: "Stick".into(),
            total: 100,
            free: 50,
            removable: true,
        }
    }

    /// The name of each button and what is said after it, whether it is selected, and whether it is on.
    fn said(out: egui::FullOutput) -> Vec<(String, Option<Toggled>, bool)> {
        let tree = out.platform_output.accesskit_update.unwrap();
        let buttons = tree.nodes.iter().filter(|(_, n)| n.role() == Role::Button);
        let said = buttons.map(|(_, node)| {
            let texts = [node.label(), node.description()].map(|text| text.unwrap_or("none"));
            (texts.join(", "), node.toggled(), !node.is_disabled())
        });
        let mut said: Vec<_> = said.collect();
        said.sort_by(|a, b| a.0.cmp(&b.0));
        said
    }

    #[test]
    fn a_screen_reader_knows_what_is_there() {
        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        ctx.enable_accesskit();
        let m = stick("/filespace-test/screen-reader");
        let place = |label: &str, active, dim| RowSpec {
            icon: ph::FOLDER,
            sys: &[],
            icon_color: Color32::WHITE,
            label: label.into(),
            active,
            dim,
            warn: false,
            link: false,
            tip: String::new(),
        };
        let places = [place("Home", true, false), place("Old", false, true)];
        let said = || {
            said(draw(&ctx, 1., &[], |ui, sh| {
                section(ui, sh, "screen-reader-test", "Drives", |ui, sh| {
                    for place in &places {
                        row(ui, sh, place, Id::new(&place.label));
                    }
                    drive_row(ui, sh, &m, false);
                });
            }))
        };
        let (on, off) = (Some(Toggled::True), Some(Toggled::False));
        let with = |eject: &str, can_eject| {
            let rows = [
                ("Drives, Expanded", None, true),
                (eject, None, can_eject),
                ("Home, none", on, true),
                ("Old, Offline or missing", off, true),
                ("Stick, none", off, true),
            ];
            rows.map(|(texts, selected, is_on)| (texts.to_owned(), selected, is_on))
        };
        assert_eq!(said(), with("Eject, Stick", true));
        with_eject(|s| s.busy.insert(m.mount_point.clone()));
        let busy = said();
        with_eject(|s| s.busy.remove(&m.mount_point));
        assert_eq!(busy, with("Ejecting…, Stick", false));

        let id = Id::new(("qa-section", "screen-reader-test"));
        ctx.data_mut(|d| d.insert_persisted(id, true));
        assert_eq!(said(), [("Drives, Collapsed".to_owned(), None, true)]);
    }

    #[test]
    fn two_places_can_be_the_same_folder() {
        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        ctx.enable_accesskit();
        let same = PathBuf::from("/filespace-test/same");
        let places = ["Documents", "Downloads"].map(|label| (label.to_owned(), same.clone()));
        let ws = Workspace::new("/filespace-test".into(), Default::default());
        let said = said(draw(&ctx, 1., &places, |ui, sh| show(ui, sh, &ws)));
        for (name, _) in &places {
            let name = format!("{name}, none");
            assert!(said.iter().any(|(texts, ..)| *texts == name), "{said:?}");
        }
    }

    #[test]
    fn two_drives_can_be_at_the_same_place() {
        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        ctx.enable_accesskit();
        let mut drives = [stick("/filespace-test/over"), stick("/filespace-test/over")];
        drives[1].device = "/dev/other".into();
        let said = said(draw(&ctx, 1., &[], |ui, sh| {
            for m in &drives {
                drive_row(ui, sh, m, false);
            }
        }));
        let names: Vec<_> = said.iter().map(|(texts, ..)| texts.as_str()).collect();
        let (eject, row) = ("Eject, Stick", "Stick, none");
        assert_eq!(names, [eject, eject, row, row]);
    }

    #[test]
    fn the_ring_turns_while_a_drive_is_ejected() {
        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        // (or a thread would read them, and then ask for a frame)
        crate::ui::theme::all_schemes();
        let m = stick("/filespace-test/turning-ring");
        // (the first frames ask for another one in any case)
        for _ in 0..5 {
            draw_drive(&ctx, &m, 1.);
        }
        let (text, lines, next) = draw_drive(&ctx, &m, 1.);
        assert!(text.contains(ph::EJECT) && lines.is_empty(), "{lines:?}");
        assert!(next > RING_FRAME, "{next:?}");

        with_eject(|s| s.busy.insert(m.mount_point.clone()));
        let rings = [2., 2.25, 2.5].map(|time| {
            let (text, mut lines, next) = draw_drive(&ctx, &m, time);
            assert!(!text.contains(ph::EJECT) && !text.contains(ph::CIRCLE_NOTCH));
            assert!(!next.is_zero() && next <= RING_FRAME, "{next:?}");
            assert_eq!(lines.len(), 1);
            lines.remove(0)
        });
        with_eject(|s| s.busy.remove(&m.mount_point));

        // half a turn moves each point to the other side of the same middle
        let middle = |from: usize, to: usize| rings[from][0] + (rings[to][0] - rings[from][0]) / 2.;
        for (a, b) in rings[0].iter().zip(&rings[2]) {
            assert!((*a + (*b - *a) / 2.).distance(middle(0, 2)) < 0.01);
        }
        let radius = rings[0][0].distance(middle(0, 2));
        assert!(radius > 3., "{radius}");
        // and a quarter goes clockwise
        let [from, to] = [0, 1].map(|n| rings[n][0] - middle(0, 2));
        assert!((from.rot90() * -1. - to).length() < 0.01, "{from} {to}");
    }
}
