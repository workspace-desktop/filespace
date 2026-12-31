//! Tree view: the folder as an inline expandable tree with disclosure triangles.
//! Right/Left expand/collapse (or move to child/parent); expanding requests the children
//! through `DirService::load_children`.

use super::*;

const INDENT: f32 = 20.0;

fn set_expanded(tab: &mut Tab, sh: &Shared, path: &Path, expand: bool) {
    if expand {
        tab.tree_expanded.insert(path.to_path_buf());
        if !tab.tree_children.contains_key(path) {
            sh.dirs.load_children(
                tab.id,
                tab.generation,
                path.to_path_buf(),
                sh.cfg.show_hidden,
            );
        }
    } else {
        tab.tree_expanded.remove(path);
    }
    tab.visible_dirty = true;
}

/// Convenience entry point (panel.rs uses `show_with` with the panel's own environment).
#[allow(dead_code)]
pub fn show(ui: &mut egui::Ui, tab: &mut Tab, sh: &mut Shared, focused: bool) {
    let env = ViewEnv::new(ui, sh, tab, focused, sh.focused_panel);
    show_with(ui, tab, sh, &env);
}

pub fn show_with(ui: &mut egui::Ui, tab: &mut Tab, sh: &mut Shared, env: &ViewEnv) {
    let rows = tab.tree_rows.clone();
    let items: Vec<&Entry> = rows.iter().map(|(_, e)| e).collect();
    let depth = |k: usize| rows[k].0;
    let theme = sh.theme;
    let row_h = env.row_h;
    let n = items.len();
    let icon = row_icon_size(row_h);
    let page = ((ui.available_height() / row_h).floor() as usize)
        .saturating_sub(1)
        .max(1);

    // keyboard: Right/Left expand/collapse, everything else linear
    if keyboard_allowed(ui, tab, env.focused) {
        handle_escape(ui, tab);
        for (nav, m) in take_nav_keys(ui) {
            let cur = cursor_pos(tab, &items);
            match (nav, cur) {
                (Nav::Right, Some(k)) if items[k].is_dir() => {
                    if !tab.tree_expanded.contains(&items[k].path) {
                        let p = items[k].path.clone();
                        set_expanded(tab, sh, &p, true);
                    } else if k + 1 < n && depth(k + 1) > depth(k) {
                        nav_to(tab, &items, Nav::Down, m, &|p, nav| {
                            step_linear(p, n, nav, page)
                        });
                    }
                }
                (Nav::Left, Some(k)) => {
                    if items[k].is_dir() && tab.tree_expanded.contains(&items[k].path) {
                        let p = items[k].path.clone();
                        set_expanded(tab, sh, &p, false);
                    } else if depth(k) > 0 {
                        let d = depth(k);
                        if let Some(parent) = (0..k).rev().find(|&i| depth(i) < d) {
                            nav_to(tab, &items, Nav::Up, m, &|_, _| Some(parent));
                        }
                    }
                }
                (Nav::Left | Nav::Right, _) => {}
                _ => nav_to(tab, &items, nav, m, &|p, nav| step_linear(p, n, nav, page)),
            }
        }
    }
    // the rows one Up/Down press away get their previews warmed (Left/Right fold folders)
    update_neighbors(tab, &items, &|p, nav| match nav {
        Nav::Up | Nav::Down => step_linear(p, n, nav, page),
        _ => None,
    });

    let rect_of =
        |k: usize, w: f32| Rect::from_min_size(egui::pos2(0.0, k as f32 * row_h), vec2(w, row_h));
    let alternating = sh.cfg.alternating_rows;

    let last_row = n.saturating_sub(1) as f32 * row_h;
    let (files, area) = FileArea::new(ui, egui::ScrollArea::vertical(), f32::INFINITY, last_row, 1);
    let area = area
        .id_salt(("tree", tab.id))
        .auto_shrink([false, false])
        .animated(!tab.reveal)
        .show_viewport(ui, |ui, vp| {
            let origin = ui.max_rect().min;
            let width = ui.max_rect().width();
            ui.set_min_size(vec2(
                width,
                (n as f32 * row_h + row_h * 2.0).max(vp.height()),
            ));
            let clip = ui.clip_rect();
            ctrl_wheel_zoom(ui, tab, clip);
            background_interact(ui, sh, tab, clip, origin);
            scroll_to_cursor(ui, tab, &items, origin, &|k| rect_of(k, width));
            files.jump(ui, tab, ui.min_rect());

            let first = ((vp.min.y / row_h).floor().max(0.0) as usize).min(n);
            let last = ((vp.max.y / row_h).ceil().max(0.0) as usize).min(n);
            let painter = ui.painter().clone();
            let mut hovered_dir: Option<PathBuf> = None;
            let mut toggle: Option<(PathBuf, bool)> = None;
            for k in first..last {
                let e = items[k];
                let d = depth(k);
                let rect = rect_of(k, width).translate(origin.to_vec2());
                let indent = rect.left() + 6.0 + d as f32 * INDENT;
                let resp = ui.interact(
                    rect,
                    Id::new(("row", tab.id, &e.path)),
                    Sense::click_and_drag(),
                );
                let caret_rect = Rect::from_center_size(
                    egui::pos2(indent + 10.0, rect.center().y),
                    vec2(20.0, row_h),
                );
                let icon_rect = Rect::from_center_size(
                    egui::pos2(indent + 24.0 + icon / 2.0, rect.center().y),
                    vec2(icon, icon),
                );
                let text_x = icon_rect.right() + 10.0;
                let room = rect.right() - text_x - 8.0;
                let (star, on_icon) = place_star(star_of(sh, e, &resp), room, &env.font);
                let star_w = star_room(star, &env.font);
                let text_w = (room - star_w).max(8.0);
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
                let cut = env.is_cut(&e.path);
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
                    icon_rect.left() - 4.0..=text_x + pre.size().x + star_w + 6.0,
                    rect.y_range(),
                );
                let out = item_interact(ui, sh, tab, env, &items, k, &resp, drag_zone, origin);
                if out.drop_ok {
                    hovered_dir = Some(e.path.clone());
                }
                let expanded = e.is_dir() && tab.tree_expanded.contains(&e.path);
                if e.is_dir() {
                    let cr = ui.interact(
                        caret_rect,
                        Id::new(("tree_caret", tab.id, &e.path)),
                        Sense::click(),
                    );
                    let cr = cr.named(if expanded { "Collapse" } else { "Expand" });
                    if cr.described(name.full).clicked() {
                        toggle = Some((e.path.clone(), !expanded));
                    }
                }
                let selected = tab.selection.contains(&e.path);
                let look = Look {
                    selected,
                    cursor: tab.cursor.as_deref() == Some(e.path.as_path()),
                    hovered: resp.hovered(),
                    drop: out.drop_ok,
                    alt: alternating && k % 2 == 1,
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
                // indentation guides
                for level in 0..d {
                    let x = rect.left() + 6.0 + level as f32 * INDENT + 10.0;
                    painter.vline(x, rect.y_range(), Stroke::new(1.0, theme.separator));
                }
                if e.is_dir() {
                    let loading = expanded && !tab.tree_children.contains_key(&e.path);
                    let glyph = if expanded {
                        egui_phosphor::regular::CARET_DOWN
                    } else {
                        egui_phosphor::regular::CARET_RIGHT
                    };
                    let c = if selected {
                        theme.selection_text
                    } else {
                        theme.text_dim
                    };
                    let c = if loading { c.gamma_multiply(0.5) } else { c };
                    painter.text(
                        caret_rect.center(),
                        egui::Align2::CENTER_CENTER,
                        glyph,
                        FontId::proportional(13.0),
                        c,
                    );
                }
                let mut ip = painter.clone();
                if cut {
                    ip.multiply_opacity(0.45);
                }
                let shape = icons::paint_entry_shape(&ip, icon_rect, e, sh, icon);
                // (an icon that is out of view takes its star along)
                let marks = (on_icon, Rect::EVERYTHING);
                icons::paint_entry_marks(&ip, shape, e, marks, sh, icon);
                if tab.rename.as_ref().is_some_and(|r| r.path == e.path) {
                    let er = Rect::from_x_y_ranges(
                        text_x - 4.0..=rect.right() - 4.0,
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
            if let Some((p, expand)) = toggle {
                set_expanded(tab, sh, &p, expand);
            }

            rename_housekeeping(ui, sh, tab, &items);

            drop_logic(ui, sh, tab, env, clip, hovered_dir.as_deref());
            let hit = |r: Rect| -> Vec<usize> {
                if r.max.y < 0.0 || n == 0 {
                    return Vec::new();
                }
                let a = (r.min.y.max(0.0) / row_h).floor() as usize;
                let b = ((r.max.y / row_h).floor() as usize).min(n - 1);
                (a..=b).collect()
            };
            band_update(ui, tab, &items, origin, clip, theme, &hit);
            drag_autoscroll(ui, env, clip);
        });
    files.note(tab, &area);
}
