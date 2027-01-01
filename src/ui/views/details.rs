//! Details view: a virtualized table with resizable, sortable column headers (Name, Folder in
//! flatten mode, Modified, Type, Size), folder sizes with usage bars, and collapsible groups.

use super::*;
use crate::model::SortKey;
use egui::{Align2, CursorIcon, WidgetInfo, WidgetType, accesskit};
use std::time::{Duration, Instant};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Col {
    Name,
    Folder,
    Modified,
    Type,
    Size,
}

impl Col {
    fn label(self) -> &'static str {
        match self {
            Col::Name => "Name",
            Col::Folder => "Folder",
            Col::Modified => "Modified",
            Col::Type => "Type",
            Col::Size => "Size",
        }
    }
    fn sort(self) -> Option<(SortKey, CommandId)> {
        match self {
            Col::Name => Some((SortKey::Name, CommandId::SortByName)),
            Col::Modified => Some((SortKey::Modified, CommandId::SortByModified)),
            Col::Type => Some((SortKey::Type, CommandId::SortByType)),
            Col::Size => Some((SortKey::Size, CommandId::SortBySize)),
            Col::Folder => None,
        }
    }
}

/// Widths of the non-name columns (Name takes the remaining space). Shared by all tabs.
#[derive(Clone, Copy)]
struct Widths {
    folder: f32,
    modified: f32,
    kind: f32,
    size: f32,
}

impl Default for Widths {
    fn default() -> Self {
        Widths {
            folder: 240.0,
            modified: 128.0,
            kind: 120.0,
            size: 110.0,
        }
    }
}

impl Widths {
    fn get(&self, c: Col) -> f32 {
        match c {
            Col::Folder => self.folder,
            Col::Modified => self.modified,
            Col::Type => self.kind,
            Col::Size => self.size,
            Col::Name => 0.0,
        }
    }
    fn get_mut(&mut self, c: Col) -> Option<&mut f32> {
        match c {
            Col::Folder => Some(&mut self.folder),
            Col::Modified => Some(&mut self.modified),
            Col::Type => Some(&mut self.kind),
            Col::Size => Some(&mut self.size),
            Col::Name => None,
        }
    }
}

/// Where the columns were when a drag began, and the widths that led to it.
#[derive(Clone)]
struct Lines(std::sync::Arc<[(Col, f32, f32)]>, Widths);

const MIN_NAME: f32 = 140.0;
/// The narrowest any other column gets.
const MIN_COL: f32 = 48.0;

/// Column x ranges (relative to the left edge) for the available width.
/// In a narrow panel the metadata columns give up what they have above `MIN_COL`, so Name
/// keeps `MIN_NAME` and Size stays visible.
fn layout(cols: &[Col], w: &Widths, avail: f32) -> Vec<(Col, f32, f32)> {
    let others = || cols.iter().filter(|c| **c != Col::Name).map(|c| w.get(*c));
    let missing = others().sum::<f32>() + MIN_NAME - avail;
    let spare: f32 = others().map(|w| (w - MIN_COL).max(0.0)).sum();
    let part = if spare > 0.0 {
        (missing / spare).clamp(0.0, 1.0)
    } else {
        0.0
    };
    let shown = |w: f32| (w - (w - MIN_COL).max(0.0) * part).floor();
    let name = (avail - others().map(shown).sum::<f32>()).max(MIN_NAME);
    let mut x = 0.0;
    cols.iter()
        .map(|&c| {
            let cw = if c == Col::Name {
                name
            } else {
                shown(w.get(c))
            };
            let r = (c, x, x + cw);
            x += cw;
            r
        })
        .collect()
}

/// The widths after the line on the left of column `line` was dragged `dx` from where it was in
/// `lay`, which had the widths `w`. The line stays under the pointer: the column on the side it
/// leaves grows, and the nearest one on the other side shrinks. Once that is at its narrowest, the
/// next one does.
fn drag_line(lay: &[(Col, f32, f32)], line: usize, dx: f32, mut w: Widths) -> Widths {
    let dx = dx.round(); // as `layout` cuts off what is less than a point
    let mut shown: Vec<f32> = lay.iter().map(|(_, x0, x1)| x1 - x0).collect();
    let (grows, shrink): (_, Vec<_>) = if dx > 0.0 {
        (line - 1, (line..lay.len()).collect())
    } else {
        (line, (0..line).rev().collect())
    };
    let mut left = dx.abs();
    for i in shrink {
        let least = if lay[i].0 == Col::Name {
            MIN_NAME
        } else {
            MIN_COL
        };
        // (a pane can be some points and a half wide, which only Name shows)
        let part = (shown[i] - least).floor().clamp(0.0, left);
        shown[i] -= part;
        shown[grows] += part;
        left -= part;
    }
    if left == dx.abs() {
        // It has not moved. (In a narrow panel `lay` has less than the widths that others show.)
        return w;
    }
    for ((c, ..), shown) in lay.iter().zip(shown) {
        if let Some(w) = w.get_mut(*c) {
            *w = shown;
        }
    }
    w
}

/// Convenience entry point (panel.rs uses `show_with` with the panel's own environment).
#[allow(dead_code)]
pub fn show(ui: &mut egui::Ui, tab: &mut Tab, sh: &mut Shared, focused: bool) {
    let env = ViewEnv::new(ui, sh, tab, focused, sh.focused_panel);
    show_with(ui, tab, sh, &env);
}

pub fn show_with(ui: &mut egui::Ui, tab: &mut Tab, sh: &mut Shared, env: &ViewEnv) {
    let entries = tab.listing.entries.clone();
    let (items, rows) = build_rows(tab, &entries, true);
    let item_row: Vec<u32> = if rows.is_empty() {
        Vec::new()
    } else {
        let mut v = vec![0u32; items.len()];
        for (r, row) in rows.iter().enumerate() {
            if let Row::Item(k) = row {
                v[*k] = r as u32;
            }
        }
        v
    };
    let n_rows = if rows.is_empty() {
        items.len()
    } else {
        rows.len()
    };
    let row_h = env.row_h;
    let theme = sh.theme;

    let mut cols = vec![Col::Name];
    if tab.query.flatten {
        cols.push(Col::Folder);
    }
    cols.extend([Col::Modified, Col::Type, Col::Size]);

    let widths_id = Id::new("details_column_widths");
    let mut widths: Widths = ui.ctx().data(|d| d.get_temp(widths_id)).unwrap_or_else(|| {
        // defaults sized for the current font so dates are not elided
        let k = (env.small.size / 12.0).max(1.0);
        let sample = format_date(Some(std::time::SystemTime::now()), &sh.cfg.date_format);
        let date_w = ui
            .painter()
            .layout_no_wrap(sample, env.small.clone(), Color32::WHITE)
            .size()
            .x;
        let d = Widths::default();
        Widths {
            folder: d.folder * k,
            modified: (date_w * 1.08 + 30.0).round().max(d.modified),
            kind: d.kind * k,
            size: d.size * k,
        }
    });
    // (what is on the right doesn't move when the scroll bar comes)
    let avail = ui.available_width();
    let lay = layout(
        &cols,
        &widths,
        avail - ui.spacing().scroll.allocated_width(),
    );
    let header_h = (row_h * 0.9).round().max(32.0);
    let icon = row_icon_size(row_h);
    // name text starts after the icon (header label aligned with it)
    let name_text_dx = 10.0 + icon + 10.0;

    // ------------------------------------------------------------- header
    let (hdr, _) = ui.allocate_exact_size(vec2(avail, header_h), Sense::hover());
    let painter = ui.painter_at(hdr);
    painter.hline(
        hdr.x_range(),
        hdr.bottom() - 0.5,
        Stroke::new(1.0, theme.separator),
    );
    for (i, &(c, x0, x1)) in lay.iter().enumerate() {
        let r = Rect::from_x_y_ranges(hdr.left() + x0..=hdr.left() + x1, hdr.y_range());
        let resp = ui.interact(r, Id::new(("details_hdr", tab.id, c as u8)), Sense::click());
        if c == Col::Name {
            crate::ui::menu::context(&resp, |ui| {
                let reason = crate::fs::arrangements::unavailable(tab);
                let row = crate::ui::menu::Row::choice(
                    tab.prefs.sort.key == SortKey::Manual,
                    "Manual order",
                );
                let r = ui.add_enabled(reason.is_none(), row.tip(reason.unwrap_or_default()));
                if r.clicked() {
                    sh.run(CommandId::SortManual);
                    ui.close();
                }
            });
        }
        let sortable = c.sort().is_some();
        if resp.hovered() && sortable {
            painter.rect_filled(r.shrink2(vec2(2.0, 3.0)), theme.round(6.0), theme.hover);
        }
        let resp = if sortable {
            resp.on_hover_cursor(CursorIcon::PointingHand)
        } else {
            resp
        };
        let sort = tab.prefs.sort;
        let active = c.sort().is_some_and(|(key, _)| key == sort.key);
        // (with the pointer on a heading, it is about what a click there would do)
        let sorts = |(key, _)| crate::query::matches_first(tab, key);
        let best_first = c.sort().is_some_and(sorts);
        resp.widget_info(|| WidgetInfo::labeled(WidgetType::Button, true, c.label()));
        if !sortable {
            // (a click does nothing there)
            ui.ctx().accesskit_node_builder(resp.id, |node| {
                node.set_role(accesskit::Role::ColumnHeader);
                node.remove_action(accesskit::Action::Click);
            });
        }
        let resp = resp.described(match (active, sort.ascending) {
            (false, _) => "",
            _ if best_first => "Sorted, best match first",
            (true, true) => "Sorted, ascending",
            (true, false) => "Sorted, descending",
        });
        let color = if active || resp.hovered() {
            theme.text
        } else {
            theme.text_dim
        };
        let right = c == Col::Size;
        let (pos, align) = if right {
            (
                egui::pos2(r.right() - 10.0, r.center().y),
                Align2::RIGHT_CENTER,
            )
        } else {
            (
                egui::pos2(
                    r.left() + if c == Col::Name { name_text_dx } else { 10.0 },
                    r.center().y,
                ),
                Align2::LEFT_CENTER,
            )
        };
        let arrow_w = 5.0 + env.small.size;
        let mut room = if right {
            pos.x - r.left()
        } else {
            r.right() - 2.0 - pos.x
        };
        if active {
            room -= arrow_w;
        }
        let label = painter.layout_job(plain_job(c.label(), color, &env.small, room));
        let tr = align.anchor_size(pos, label.size());
        if active && best_first {
            resp.clone().tip(crate::query::BEST_MATCH_FIRST);
        } else {
            resp.tip_if_cut(r, &label);
        }
        painter.galley(tr.min, label, color);
        if active || (resp.hovered() && sortable && tr.width() + arrow_w <= room) {
            // sort arrow: the current direction, or a faint hint of what a click would do
            let asc = match c.sort() {
                Some((key, _)) if !active => crate::query::sorted_by(tab, key).ascending,
                _ => sort.ascending,
            };
            let caret = if best_first {
                egui_phosphor::regular::MAGNIFYING_GLASS
            } else if asc {
                egui_phosphor::regular::ARROW_UP
            } else {
                egui_phosphor::regular::ARROW_DOWN
            };
            let cp = if right {
                egui::pos2(tr.left() - 5.0, r.center().y)
            } else {
                egui::pos2(tr.right() + 5.0, r.center().y)
            };
            let ca = if right {
                Align2::RIGHT_CENTER
            } else {
                Align2::LEFT_CENTER
            };
            let cc = if active {
                theme.accent
            } else {
                theme.text_dim.gamma_multiply(0.7)
            };
            painter.text(cp, ca, caret, FontId::proportional(env.small.size), cc);
        }
        if resp.clicked()
            && let Some((_, cmd)) = c.sort()
        {
            sh.run(cmd);
        }
        if c != Col::Name {
            // the line to the column before it can be dragged
            painter.vline(
                r.left(),
                r.y_range().shrink(8.0),
                Stroke::new(1.0, theme.separator),
            );
            let hr =
                Rect::from_center_size(egui::pos2(r.left(), r.center().y), vec2(7.0, header_h));
            let h = ui.interact(
                hr,
                Id::new(("details_resize", tab.id, c as u8)),
                Sense::drag(),
            );
            if h.hovered() || h.dragged() {
                ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
            }
            // From the start of the drag, so going back undoes it.
            let start_id = Id::new("details_drag_start");
            if h.drag_started() {
                let start = Lines(lay.clone().into(), widths);
                ui.ctx().data_mut(|d| d.insert_temp(start_id, start));
            }
            if let Some(moved) = h.total_drag_delta()
                && let Some(Lines(start, before)) = ui.ctx().data(|d| d.get_temp(start_id))
                // A shortcut can add or remove Folder in the middle of a drag, which ends it.
                && start.iter().map(|(c, ..)| c).eq(&cols)
            {
                widths = drag_line(&start, i, moved.x, before);
                ui.ctx().data_mut(|d| d.insert_temp(widths_id, widths));
            }
        }
    }

    // ------------------------------------------------------------- keyboard
    let page = ((ui.available_height() / row_h).floor() as usize)
        .saturating_sub(1)
        .max(1);
    let n = items.len();
    keyboard(ui, tab, &items, env.focused, &|p, nav| {
        step_linear(p, n, nav, page)
    });

    let max_size = max_visible_size(ui, tab, &items, sh);
    let date_fmt = sh.cfg.date_format.clone();
    let alternating = sh.cfg.alternating_rows;

    // ------------------------------------------------------------- body
    let last_row = n_rows.saturating_sub(1) as f32 * row_h;
    let (files, area) = FileArea::new(ui, egui::ScrollArea::vertical(), f32::INFINITY, last_row, 1);
    let area = area
        .id_salt(("details", tab.id))
        .auto_shrink([false, false])
        // (or egui would still scroll to where it was after its place has changed)
        .animated(!tab.reveal)
        .show_viewport(ui, |ui, vp| {
            let origin = ui.max_rect().min;
            let width = ui.max_rect().width();
            let total_h = n_rows as f32 * row_h + row_h * 2.0;
            ui.set_min_size(vec2(width, total_h.max(vp.height())));
            let clip = ui.clip_rect();
            ctrl_wheel_zoom(ui, tab, clip);
            background_interact(ui, sh, tab, clip, origin);

            let rect_of_row = |r: usize| {
                Rect::from_min_size(egui::pos2(0.0, r as f32 * row_h), vec2(width, row_h))
            };
            let item_row_of = |k: usize| {
                if item_row.is_empty() {
                    k
                } else {
                    item_row[k] as usize
                }
            };
            scroll_to_cursor(ui, tab, &items, origin, &|k| rect_of_row(item_row_of(k)));
            files.jump(ui, tab, ui.min_rect());

            let first = ((vp.min.y / row_h).floor().max(0.0) as usize).min(n_rows);
            let last = ((vp.max.y / row_h).ceil().max(0.0) as usize).min(n_rows);
            let mut hovered_dir: Option<PathBuf> = None;
            let painter = ui.painter().clone();

            for r in first..last {
                let rect = rect_of_row(r).translate(origin.to_vec2());
                let row = if rows.is_empty() {
                    Row::Item(r)
                } else {
                    rows[r]
                };
                let k = match row {
                    Row::Group(g) => {
                        group_header(ui, tab, theme, env, g, rect);
                        continue;
                    }
                    Row::Item(k) => k,
                };
                let e = items[k];
                let resp = ui.interact(
                    rect,
                    Id::new(("row", tab.id, &e.path)),
                    Sense::click_and_drag(),
                );

                // name cell geometry
                let (_, nx0, nx1) = lay[0];
                let icon_rect = Rect::from_center_size(
                    egui::pos2(rect.left() + nx0 + 10.0 + icon / 2.0, rect.center().y),
                    vec2(icon, icon),
                );
                let text_x = rect.left() + nx0 + name_text_dx;
                // (a narrow panel has less room than the column)
                let name_end = (rect.left() + nx1).min(rect.right());
                let room = name_end - text_x - 6.0;
                let (star, on_icon) = place_star(star_of(sh, e, &resp), room, &env.font);
                let star_w = star_room(star, &env.font);
                let text_w = (room - star_w).max(10.0);
                let cut = env.is_cut(&e.path);
                let selected_before = tab.selection.contains(&e.path);
                let name = env.label(
                    e,
                    &resp,
                    rect.with_max_x(name_end),
                    Space {
                        font: &env.font,
                        width: text_w,
                        rows: 1,
                    },
                    None,
                );
                let job_color = item_text_color(theme, selected_before, cut);
                let accent = if selected_before {
                    theme.selection_text
                } else {
                    theme.accent
                };
                let galley = painter.layout_job(env.name_job(
                    name,
                    job_color,
                    accent,
                    &env.font,
                    text_w,
                    1,
                    Align::LEFT,
                ));
                let drag_zone = Rect::from_x_y_ranges(
                    icon_rect.left() - 4.0..=text_x + galley.size().x.max(24.0) + star_w + 6.0,
                    rect.y_range(),
                );

                let out = item_interact(ui, sh, tab, env, &items, k, &resp, drag_zone, origin);
                if out.drop_ok {
                    hovered_dir = Some(e.path.clone());
                }
                let selected = tab.selection.contains(&e.path);
                let look = Look {
                    selected,
                    cursor: tab.cursor.as_deref() == Some(e.path.as_path()),
                    hovered: resp.hovered(),
                    drop: out.drop_ok,
                    alt: alternating && r % 2 == 1,
                };
                let painter = paint_item(
                    ui,
                    tab,
                    e,
                    (rect.shrink2(vec2(4.0, 1.0)), theme.round(6.0)),
                    look,
                    env.focused,
                    theme,
                );

                let faded = |c: Color32| if cut { c.gamma_multiply(0.45) } else { c };
                let mut icon_painter = painter.clone();
                if cut {
                    icon_painter.multiply_opacity(0.45);
                }
                let shape = icons::paint_entry_shape(&icon_painter, icon_rect, e, sh, icon);
                let marks = (on_icon, Rect::EVERYTHING);
                icons::paint_entry_marks(&icon_painter, shape, e, marks, sh, icon);

                let renaming = tab.rename.as_ref().is_some_and(|r| r.path == e.path);
                if renaming {
                    let er = Rect::from_x_y_ranges(
                        text_x - 4.0..=rect.left() + nx1 - 2.0,
                        rect.y_range().shrink(1.0),
                    );
                    rename_editor(ui, sh, tab, er, &env.font);
                } else {
                    let galley = if selected != selected_before {
                        let c = item_text_color(theme, selected, cut);
                        let a = if selected {
                            theme.selection_text
                        } else {
                            theme.accent
                        };
                        painter.layout_job(env.name_job(
                            name,
                            c,
                            a,
                            &env.font,
                            text_w,
                            1,
                            Align::LEFT,
                        ))
                    } else {
                        galley
                    };
                    let end = egui::pos2(text_x + galley.size().x, rect.center().y);
                    let chosen = selected.then_some(theme.selection_text);
                    paint_row_star(&icon_painter, star, end, &env.font, chosen, theme);
                    painter.galley(
                        egui::pos2(text_x, rect.center().y - galley.size().y / 2.0),
                        galley,
                        theme.text,
                    );
                }

                let dim = faded(if selected {
                    theme.selection_text.gamma_multiply(0.8)
                } else {
                    theme.text_dim
                });
                for &(c, x0, x1) in &lay[1..] {
                    let cell = Rect::from_x_y_ranges(
                        rect.left() + x0 + 10.0..=rect.left() + x1 - 10.0,
                        rect.y_range(),
                    );
                    match c {
                        Col::Folder => {
                            let text = e.rel_parent.as_deref().unwrap_or("");
                            let g =
                                painter.layout_job(plain_job(text, dim, &env.small, cell.width()));
                            resp.tip_if_cut(cell, &g);
                            painter.galley(
                                egui::pos2(cell.left(), cell.center().y - g.size().y / 2.0),
                                g,
                                dim,
                            );
                        }
                        Col::Modified => {
                            let text = format_date(e.modified, &date_fmt);
                            let g =
                                painter.layout_job(plain_job(&text, dim, &env.small, cell.width()));
                            resp.tip_if_cut(cell, &g);
                            painter.galley(
                                egui::pos2(cell.left(), cell.center().y - g.size().y / 2.0),
                                g,
                                dim,
                            );
                        }
                        Col::Type => {
                            let text = icons::type_label(e);
                            let g =
                                painter.layout_job(plain_job(&text, dim, &env.small, cell.width()));
                            resp.tip_if_cut(cell, &g);
                            painter.galley(
                                egui::pos2(cell.left(), cell.center().y - g.size().y / 2.0),
                                g,
                                dim,
                            );
                        }
                        Col::Size => {
                            let (text, pending, bytes) = size_info(e, sh);
                            if let (Some(b), true) = (bytes, max_size > 0) {
                                let frac = (b as f64 / max_size as f64).clamp(0.0, 1.0) as f32;
                                if frac > 0.0 {
                                    let bar = Rect::from_min_size(
                                        egui::pos2(cell.left() - 2.0, rect.top() + 4.0),
                                        vec2(
                                            ((cell.width() + 4.0) * frac).max(2.0),
                                            rect.height() - 8.0,
                                        ),
                                    );
                                    let c = if selected {
                                        theme.selection_text.gamma_multiply(0.18)
                                    } else {
                                        theme.usage.gamma_multiply(0.14)
                                    };
                                    painter.rect_filled(bar, 2.0, faded(c));
                                }
                            }
                            let mut font = env.small.clone();
                            let color = if pending {
                                dim.gamma_multiply(0.6)
                            } else {
                                dim
                            };
                            if pending && e.is_dir() {
                                font.size *= 0.95;
                            }
                            let mut job = plain_job(&text, color, &font, cell.width());
                            if pending {
                                for s in &mut job.sections {
                                    s.format.italics = true;
                                }
                            }
                            job.halign = Align::RIGHT;
                            let g = painter.layout_job(job);
                            resp.tip_if_cut(cell, &g);
                            painter.galley(
                                egui::pos2(cell.right(), cell.center().y - g.size().y / 2.0),
                                g,
                                color,
                            );
                        }
                        Col::Name => {}
                    }
                }
            }

            rename_housekeeping(ui, sh, tab, &items);

            flow_drop(
                ui,
                sh,
                tab,
                env,
                clip,
                hovered_dir.as_deref(),
                Flow {
                    first: rect_of_row(0).translate(origin.to_vec2()),
                    stride: vec2(width, row_h),
                    wrap: n.max(1),
                    horizontal: false,
                },
                &items,
            );
            let hit = |r: Rect| -> Vec<usize> {
                if r.max.y < 0.0 || n_rows == 0 {
                    return Vec::new();
                }
                let a = ((r.min.y.max(0.0)) / row_h).floor() as usize;
                let b = ((r.max.y / row_h).floor() as usize).min(n_rows - 1);
                (a..=b)
                    .filter_map(|i| {
                        if rows.is_empty() {
                            Some(i)
                        } else if let Row::Item(k) = rows[i] {
                            Some(k)
                        } else {
                            None
                        }
                    })
                    .filter(|&k| k < items.len())
                    .collect()
            };
            band_update(ui, tab, &items, origin, clip, theme, &hit);
            drag_autoscroll(ui, env, clip);
        });
    files.note(tab, &area);
}

/// Single-line elided job.
pub(crate) fn plain_job(text: &str, color: Color32, font: &FontId, width: f32) -> LayoutJob {
    let mut job = LayoutJob::simple_singleline(text.to_string(), font.clone(), color);
    job.wrap = TextWrapping {
        max_width: width.max(1.0),
        max_rows: 1,
        break_anywhere: true,
        overflow_character: Some('…'),
    };
    job
}

fn group_header(ui: &Ui, tab: &mut Tab, theme: &Theme, env: &ViewEnv, g: usize, rect: Rect) {
    let Some((label, _start, count)) = tab.visible.groups.get(g).cloned() else {
        return;
    };
    let collapsed = tab.collapsed_groups.contains(&label);
    let resp = ui.interact(rect, Id::new(("group_hdr", tab.id, g)), Sense::click());
    resp.widget_info(|| WidgetInfo::labeled(WidgetType::CollapsingHeader, true, &label));
    let resp = resp.described(if collapsed { "Collapsed" } else { "Expanded" });
    let painter = ui.painter();
    if resp.hovered() {
        painter.rect_filled(rect.shrink2(vec2(4.0, 1.0)), theme.round(6.0), theme.hover);
    }
    let caret = if collapsed {
        egui_phosphor::regular::CARET_RIGHT
    } else {
        egui_phosphor::regular::CARET_DOWN
    };
    painter.text(
        egui::pos2(rect.left() + 20.0, rect.center().y),
        Align2::CENTER_CENTER,
        caret,
        FontId::proportional(13.0),
        theme.text_dim,
    );
    let lr = painter.text(
        egui::pos2(rect.left() + 34.0, rect.center().y),
        Align2::LEFT_CENTER,
        &label,
        env.font.clone(),
        theme.text,
    );
    let cr = painter.text(
        egui::pos2(lr.right() + 8.0, rect.center().y),
        Align2::LEFT_CENTER,
        count.to_string(),
        env.small.clone(),
        theme.text_dim,
    );
    painter.hline(
        cr.right() + 10.0..=rect.right() - 8.0,
        rect.center().y,
        Stroke::new(1.0, theme.separator),
    );
    if resp.clicked() {
        if collapsed {
            tab.collapsed_groups.remove(&label);
        } else {
            tab.collapsed_groups.insert(label);
        }
        tab.visible_dirty = true;
    }
}

#[derive(Clone, Copy)]
struct MaxCache {
    entries: usize,
    len: usize,
    at: Instant,
    max: u64,
}

/// Largest size among the visible items (files + known folder sizes); cached ~1 s per tab.
fn max_visible_size(ui: &Ui, tab: &Tab, items: &[&Entry], sh: &Shared) -> u64 {
    let id = Id::new(("details_max_size", tab.id));
    let ptr = std::sync::Arc::as_ptr(&tab.listing.entries) as usize;
    let cached: Option<MaxCache> = ui.ctx().data(|d| d.get_temp(id));
    if let Some(c) = cached
        && c.entries == ptr
        && c.len == items.len()
        && c.at.elapsed() < Duration::from_millis(250)
    {
        return c.max;
    }
    let mut max = 0u64;
    for e in items {
        let b = if e.is_dir() {
            if sh.cfg.calculate_folder_sizes {
                sh.dirs.stats(&e.path).map(|s| s.bytes).unwrap_or(0)
            } else {
                0
            }
        } else {
            e.size.unwrap_or(0)
        };
        max = max.max(b);
    }
    ui.ctx().data_mut(|d| {
        d.insert_temp(
            id,
            MaxCache {
                entries: ptr,
                len: items.len(),
                at: Instant::now(),
                max,
            },
        )
    });
    max
}

#[cfg(test)]
mod tests {
    use super::*;

    const COLS: [Col; 4] = [Col::Name, Col::Modified, Col::Type, Col::Size];

    fn shown(w: &Widths, avail: f32) -> Vec<f32> {
        let lay = layout(&COLS, w, avail);
        lay.iter().map(|(_, x0, x1)| x1 - x0).collect()
    }

    #[test]
    fn columns_fill_a_panel_of_any_width() {
        for avail in [284.0, 300.0, 397.0, 498.0, 900.0] {
            for modified in [48.0, 128.0, 700.0] {
                let w = Widths {
                    modified,
                    ..Default::default()
                };
                let shown = shown(&w, avail);
                assert_eq!(shown.iter().sum::<f32>(), avail, "{avail} {modified}");
                assert!(shown[0] >= MIN_NAME && shown[1..].iter().all(|w| *w >= MIN_COL));
            }
        }
        // Nothing is left to give, and a panel this narrow cuts off Size.
        assert_eq!(shown(&Widths::default(), 200.0), [140.0, 48.0, 48.0, 48.0]);
    }

    #[test]
    fn a_line_follows_the_pointer_and_leaves_the_far_columns_alone() {
        for avail in [397.0, 900.0] {
            let w = Widths::default();
            let lay = layout(&COLS, &w, avail);
            for line in 1..COLS.len() {
                for dx in [-20.0, 15.0] {
                    let after = layout(&COLS, &drag_line(&lay, line, dx, w), avail);
                    // Name is almost at its narrowest in the narrow one.
                    let room = if line == 1 { lay[0].2 - MIN_NAME } else { 40.0 };
                    for other in 1..COLS.len() {
                        let moved = if other == line { dx.max(-room) } else { 0.0 };
                        assert_eq!(after[other].1, lay[other].1 + moved, "{avail} {line} {dx}");
                    }
                }
            }
        }
    }

    #[test]
    fn a_long_drag_takes_from_one_column_after_the_other() {
        let w = Widths::default();
        let lay = layout(&COLS, &w, 600.0);
        assert_eq!(shown(&w, 600.0), [242.0, 128.0, 120.0, 110.0]);
        let right = drag_line(&lay, 1, 100.0, w);
        assert_eq!(shown(&right, 600.0), [342.0, 48.0, 100.0, 110.0]);
        let left = drag_line(&lay, 3, -500.0, w);
        assert_eq!(shown(&left, 600.0), [140.0, 48.0, 48.0, 364.0]);
        // The line only moves by whole points, like the columns.
        let [less, more] = [99.6, 100.4].map(|dx| drag_line(&lay, 1, dx, w));
        assert_eq!(shown(&less, 600.0), shown(&right, 600.0));
        assert_eq!(shown(&more, 600.0), shown(&right, 600.0));
    }

    /// All panes have the same widths, and a narrow one shows less of them.
    #[test]
    fn a_line_that_cannot_move_changes_nothing_in_other_panes() {
        let w = Widths::default();
        for avail in [284.0, 284.5, 284.99] {
            let lay = layout(&COLS, &w, avail);
            for line in 1..COLS.len() {
                for dx in [-50.0, -5.0, 0.0, 0.4, 5.0, 50.0] {
                    let after = drag_line(&lay, line, dx, w);
                    assert_eq!(
                        shown(&after, 680.0),
                        shown(&w, 680.0),
                        "{avail} {line} {dx}"
                    );
                }
            }
        }
        // As soon as it can move, it does.
        let lay = layout(&COLS, &w, 285.5);
        let after = drag_line(&lay, 1, -5.0, w);
        assert_eq!(shown(&after, 285.5), [140.5, 49.0, 48.0, 48.0]);
    }

    /// Real pointer events, in two panes at once.
    #[test]
    fn a_line_can_be_dragged_again_and_again_in_either_pane() {
        const PANEL: PanelId = PanelId(1);
        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        let cfg = crate::config::Config::default();
        let theme = crate::ui::theme::apply(&ctx, &cfg, &Default::default());
        let dirs = crate::fs::dirload::DirService::new(ctx.clone());
        let mut assets = crate::ui::assets::AssetCache::new(ctx.clone(), 1);
        let mut actions = vec![];
        let mut tabs = [0, 1].map(|_| Tab::new("/".into(), Default::default()));
        let ids = [tabs[0].id, tabs[1].id];
        let mut frame = |tabs: &mut [Tab; 2], events: Vec<egui::Event>| {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1100.0, 300.0))),
                events,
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
                    actions: &mut actions,
                    open_popup: &mut None,
                    focused_panel: PANEL,
                };
                // The first one is too narrow for all columns at their usual widths.
                for (tab, x) in tabs.iter_mut().zip([0.0..=400.0, 420.0..=1100.0]) {
                    let pane = Rect::from_x_y_ranges(x, 0.0..=300.0);
                    ui.scope_builder(egui::UiBuilder::new().max_rect(pane), |ui| {
                        let env = ViewEnv::new(ui, &sh, tab, true, PANEL);
                        show_with(ui, tab, &mut sh, &env);
                    });
                }
            });
            out.textures_delta.clear();
            out.shapes
        };
        let line = |pane: usize, col: Col| {
            let id = Id::new(("details_resize", ids[pane], col as u8));
            ctx.read_response(id).unwrap().rect.center()
        };
        let press = |pos, pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        frame(&mut tabs, vec![]);
        frame(&mut tabs, vec![]);

        // The widths are those of both panes, and the first one shows less than them. Neither a
        // press nor going back to where it was changes them.
        let lines =
            || [0, 1].map(|pane| COLS.map(|col| (col != Col::Name).then(|| line(pane, col))));
        let before = lines();
        for way in [&[][..], &[0.4], &[25.0, -10.0, 0.0]] {
            let from = line(0, Col::Modified);
            frame(&mut tabs, vec![egui::Event::PointerMoved(from)]);
            frame(&mut tabs, vec![press(from, true)]);
            for x in way {
                let to = from + vec2(*x, 0.0);
                frame(&mut tabs, vec![egui::Event::PointerMoved(to)]);
            }
            let to = from + vec2(way.last().copied().unwrap_or(0.0), 0.0);
            frame(&mut tabs, vec![press(to, false)]);
            frame(&mut tabs, vec![]);
            assert_eq!(lines(), before, "{way:?}");
        }

        for (pane, col, dx) in [
            (0, Col::Modified, 25.0),
            (0, Col::Modified, 15.0),
            (0, Col::Modified, -30.0),
            (0, Col::Size, -20.0),
            (1, Col::Modified, 40.0),
            (1, Col::Modified, -60.0),
            (1, Col::Type, 30.0),
            (0, Col::Type, 10.0),
            (0, Col::Modified, 9.7),
            (1, Col::Type, -20.3),
        ] {
            let from = line(pane, col);
            let to = from + vec2(dx, 0.0);
            frame(&mut tabs, vec![egui::Event::PointerMoved(from)]);
            frame(&mut tabs, vec![press(from, true)]);
            // Too far and back again, which must not count.
            for x in [dx / 2.0, dx * 1.5, dx] {
                frame(
                    &mut tabs,
                    vec![egui::Event::PointerMoved(from + vec2(x, 0.0))],
                );
            }
            frame(&mut tabs, vec![press(to, false)]);
            frame(&mut tabs, vec![]);
            let moved = line(pane, col).x - from.x;
            assert!((moved - dx).abs() <= 0.5, "{pane} {col:?} {dx}: {moved}");
        }

        // The headings stay in their columns, however narrow those get.
        let from = line(0, Col::Modified);
        let to = from + vec2(300.0, 0.0);
        frame(&mut tabs, vec![egui::Event::PointerMoved(from)]);
        frame(&mut tabs, vec![press(from, true)]);
        frame(&mut tabs, vec![egui::Event::PointerMoved(to)]);
        frame(&mut tabs, vec![press(to, false)]);
        let shapes = frame(&mut tabs, vec![]);
        let [modified, kind] = [Col::Modified, Col::Type].map(|col| line(0, col).x);
        assert_eq!(kind - modified, MIN_COL);
        let heading = shapes.iter().find_map(|s| match &s.shape {
            egui::Shape::Text(t) if t.galley.text() == "Modified" => Some(t.visual_bounding_rect()),
            _ => None,
        });
        let heading = heading.unwrap();
        assert!(heading.left() > modified && heading.right() < kind);

        // Folder appears while the line of Size is held, which must not move anything else.
        let from = line(0, Col::Size);
        frame(&mut tabs, vec![egui::Event::PointerMoved(from)]);
        frame(&mut tabs, vec![press(from, true)]);
        tabs[0].query.flatten = true;
        frame(&mut tabs, vec![]);
        frame(&mut tabs, vec![]);
        let before = [Col::Folder, Col::Modified, Col::Size].map(|col| line(0, col));
        let to = from - vec2(30.0, 0.0);
        frame(&mut tabs, vec![egui::Event::PointerMoved(to)]);
        frame(&mut tabs, vec![press(to, false)]);
        frame(&mut tabs, vec![]);
        let after = [Col::Folder, Col::Modified, Col::Size].map(|col| line(0, col));
        assert_eq!(after, before);
    }
}
