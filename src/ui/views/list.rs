//! List view: names flowing in vertical columns (column-major) with horizontal scrolling.

use super::*;

const PAD: f32 = 8.0;

/// Convenience entry point (panel.rs uses `show_with` with the panel's own environment).
#[allow(dead_code)]
pub fn show(ui: &mut egui::Ui, tab: &mut Tab, sh: &mut Shared, focused: bool) {
    let env = ViewEnv::new(ui, sh, tab, focused, sh.focused_panel);
    show_with(ui, tab, sh, &env);
}

pub fn show_with(ui: &mut egui::Ui, tab: &mut Tab, sh: &mut Shared, env: &ViewEnv) {
    let entries = tab.listing.entries.clone();
    let (items, _) = build_rows(tab, &entries, false);
    let theme = sh.theme;
    let row_h = env.row_h;
    let icon = row_icon_size(row_h);
    let col_w = (260.0 * (tab.prefs.zoom / 96.0).clamp(0.75, 1.6)).round();
    let avail_h = (ui.available_height() - ui.spacing().scroll.allocated_width()).max(row_h);
    let rows_per_col = (((avail_h - 2.0 * PAD) / row_h).floor() as usize).max(1);
    let n = items.len();
    let n_cols = n.div_ceil(rows_per_col);

    keyboard(ui, tab, &items, env.focused, &|p, nav| {
        step_columns(p, n, rows_per_col, nav)
    });

    let rect_of = |k: usize| {
        let c = (k / rows_per_col) as f32;
        let r = (k % rows_per_col) as f32;
        Rect::from_min_size(
            egui::pos2(PAD + c * col_w, PAD + r * row_h),
            vec2(col_w - 8.0, row_h),
        )
    };

    let last_col = n_cols.saturating_sub(1) as f32 * col_w;
    ui.scope(|ui| {
        ui.style_mut().always_scroll_the_only_direction = true;
        let area = egui::ScrollArea::horizontal();
        let (files, area) = FileArea::new(ui, area, f32::INFINITY, last_col, 0);
        let area = area
            .id_salt(("list", tab.id))
            .auto_shrink([false, false])
            .animated(!tab.reveal)
            .show_viewport(ui, |ui, vp| {
                let origin = ui.max_rect().min;
                let content_w = PAD * 2.0 + n_cols as f32 * col_w + col_w * 0.5;
                ui.set_min_size(vec2(content_w.max(vp.width()), avail_h));
                let clip = ui.clip_rect();
                ctrl_wheel_zoom(ui, tab, clip);
                background_interact(ui, sh, tab, clip, origin);
                scroll_to_cursor(ui, tab, &items, origin, &rect_of);
                files.jump(ui, tab, ui.min_rect());

                let c0 = ((vp.min.x - PAD) / col_w).floor().max(0.0) as usize;
                let c1 = (((vp.max.x - PAD) / col_w).ceil().max(0.0) as usize).min(n_cols);
                let painter = ui.painter().clone();
                let mut hovered_dir: Option<PathBuf> = None;
                for c in c0..c1 {
                    for k in c * rows_per_col..((c + 1) * rows_per_col).min(n) {
                        let e = items[k];
                        let rect = rect_of(k).translate(origin.to_vec2());
                        let resp = ui.interact(
                            rect,
                            Id::new(("row", tab.id, &e.path)),
                            Sense::click_and_drag(),
                        );
                        let icon_rect = Rect::from_center_size(
                            egui::pos2(rect.left() + 8.0 + icon / 2.0, rect.center().y),
                            vec2(icon, icon),
                        );
                        let text_x = icon_rect.right() + 10.0;
                        let star = star_of(sh, e, &resp);
                        let star_w = star_room(star, &env.font);
                        let text_w = (rect.right() - text_x - 8.0 - star_w).max(8.0);
                        let cut = env.is_cut(&e.path);
                        let name = env.label(
                            e,
                            &resp,
                            rect,
                            Space {
                                font: &env.font,
                                width: text_w,
                                rows: 1,
                            },
                            None,
                        );
                        let pre = painter.layout_job(env.name_job(
                            name,
                            theme.text,
                            theme.accent,
                            &env.font,
                            text_w,
                            1,
                            Align::LEFT,
                        ));
                        let drag_zone = Rect::from_x_y_ranges(
                            rect.left()..=text_x + pre.size().x + star_w + 6.0,
                            rect.y_range(),
                        );
                        let out =
                            item_interact(ui, sh, tab, env, &items, k, &resp, drag_zone, origin);
                        if out.drop_ok {
                            hovered_dir = Some(e.path.clone());
                        }
                        let selected = tab.selection.contains(&e.path);
                        let look = Look {
                            selected,
                            cursor: tab.cursor.as_deref() == Some(e.path.as_path()),
                            hovered: resp.hovered(),
                            drop: out.drop_ok,
                            alt: false,
                        };
                        let painter = paint_item(
                            ui,
                            tab,
                            e,
                            (rect, theme.round(6.0)),
                            look,
                            env.focused,
                            theme,
                        );
                        let mut ip = painter.clone();
                        if cut {
                            ip.multiply_opacity(0.45);
                        }
                        icons::paint_entry_icon(&ip, icon_rect, e, sh, icon);
                        if tab.rename.as_ref().is_some_and(|r| r.path == e.path) {
                            let er = Rect::from_x_y_ranges(
                                text_x - 4.0..=rect.right(),
                                rect.y_range().shrink(1.0),
                            );
                            rename_editor(ui, sh, tab, er, &env.font);
                        } else {
                            let color = item_text_color(theme, selected, cut);
                            let accent = if selected {
                                theme.selection_text
                            } else {
                                theme.accent
                            };
                            let g = painter.layout_job(env.name_job(
                                name,
                                color,
                                accent,
                                &env.font,
                                text_w,
                                1,
                                Align::LEFT,
                            ));
                            let end = egui::pos2(text_x + g.size().x, rect.center().y);
                            let chosen = selected.then_some(theme.selection_text);
                            paint_row_star(&ip, star, end, &env.font, chosen, theme);
                            painter.galley(
                                egui::pos2(text_x, rect.center().y - g.size().y / 2.0),
                                g,
                                color,
                            );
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
                        first: rect_of(0).translate(origin.to_vec2()),
                        stride: vec2(col_w, row_h),
                        wrap: rows_per_col,
                        horizontal: false,
                    },
                    &items,
                );
                let hit = |r: Rect| -> Vec<usize> {
                    if n == 0 {
                        return Vec::new();
                    }
                    let ca = ((r.min.x - PAD) / col_w).floor().max(0.0) as usize;
                    let cb = (((r.max.x - PAD) / col_w).floor().max(0.0) as usize)
                        .min(n_cols.saturating_sub(1));
                    let mut v = Vec::new();
                    for c in ca..=cb {
                        for k in c * rows_per_col..((c + 1) * rows_per_col).min(n) {
                            if rect_of(k).intersects(r) {
                                v.push(k);
                            }
                        }
                    }
                    v
                };
                band_update(ui, tab, &items, origin, clip, theme, &hit);
                drag_autoscroll(ui, env, clip);
            });
        files.note(tab, &area);
    });
}
