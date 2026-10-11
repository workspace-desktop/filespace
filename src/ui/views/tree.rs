//! Tree view: the folder as an inline expandable tree with disclosure triangles.
//! Right/Left expand/collapse (or move to child/parent); expanding requests the children
//! through `DirService::load_children`.

use super::*;
use crate::config::Config;
use crate::model::DirStats;
use crate::ui::icons;
use std::hash::{Hash, Hasher};

const INDENT: f32 = 16.0;

/// Fallback for `crate::query::tree_rows`: top level = the tab's visible items (already
/// filtered/sorted), children from `tab.tree_children` for folders in `tab.tree_expanded`.
// TODO(integrator): switch to query::tree_rows
pub fn tree_rows(tab: &Tab, cfg: &Config, stats: &dyn Fn(&Path) -> Option<DirStats>) -> Vec<(usize, Entry)> {
    let _ = stats;
    let mut out = Vec::with_capacity(tab.visible.order.len());
    for &i in &tab.visible.order {
        let Some(e) = tab.listing.entries.get(i) else { continue };
        out.push((0, e.clone()));
        if e.is_dir() && tab.tree_expanded.contains(&e.path) {
            add_children(tab, cfg, &e.path, 1, &mut out);
        }
    }
    out
}

fn add_children(tab: &Tab, cfg: &Config, dir: &Path, depth: usize, out: &mut Vec<(usize, Entry)>) {
    if depth > 64 {
        return;
    }
    let Some(l) = tab.tree_children.get(dir) else { return };
    let mut kids: Vec<&Entry> = l
        .entries
        .iter()
        .filter(|e| cfg.show_hidden || !e.hidden)
        .filter(|e| if e.is_dir() { tab.query.show_folders } else { tab.query.show_files })
        .collect();
    kids.sort_by(|a, b| {
        let d = if cfg.folders_first { b.is_dir().cmp(&a.is_dir()) } else { std::cmp::Ordering::Equal };
        d.then_with(|| crate::query::natural_cmp(&a.name, &b.name)).then_with(|| a.path.cmp(&b.path))
    });
    for k in kids {
        out.push((depth, k.clone()));
        if k.is_dir() && tab.tree_expanded.contains(&k.path) {
            add_children(tab, cfg, &k.path, depth + 1, out);
        }
    }
}

type Rows = Arc<Vec<(usize, Entry)>>;

/// Tree rows, cached per tab until the listing, order, expansion or children change.
fn cached_rows(ui: &Ui, tab: &Tab, sh: &Shared) -> Rows {
    let mut h = std::collections::hash_map::DefaultHasher::new();
    (Arc::as_ptr(&tab.listing.entries) as usize).hash(&mut h);
    tab.visible.order.hash(&mut h);
    tab.tree_expanded.hash(&mut h);
    let mut kids = 0u64;
    for (k, l) in &tab.tree_children {
        let mut hh = std::collections::hash_map::DefaultHasher::new();
        k.hash(&mut hh);
        (Arc::as_ptr(&l.entries) as usize).hash(&mut hh);
        kids ^= hh.finish();
    }
    kids.hash(&mut h);
    (sh.cfg.show_hidden, sh.cfg.folders_first, tab.query.show_files, tab.query.show_folders).hash(&mut h);
    let key = h.finish();
    let id = Id::new(("tree_rows", tab.id));
    if let Some((k, rows)) = ui.ctx().data(|d| d.get_temp::<(u64, Rows)>(id)) {
        if k == key {
            return rows;
        }
    }
    let rows: Rows = Arc::new(tree_rows(tab, sh.cfg, &|p| sh.dirs.stats(p)));
    ui.ctx().data_mut(|d| d.insert_temp(id, (key, rows.clone())));
    rows
}

fn set_expanded(tab: &mut Tab, sh: &Shared, path: &Path, expand: bool) {
    if expand {
        tab.tree_expanded.insert(path.to_path_buf());
        if !tab.tree_children.contains_key(path) {
            sh.dirs.load_children(tab.id, path.to_path_buf(), sh.cfg.show_hidden);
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
    let rows = cached_rows(ui, tab, sh);
    let items: Vec<&Entry> = rows.iter().map(|(_, e)| e).collect();
    let depth = |k: usize| rows[k].0;
    let theme = sh.theme;
    let row_h = env.row_h;
    let n = items.len();
    let page = ((ui.available_height() / row_h).floor() as usize).saturating_sub(1).max(1);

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
                        nav_to(tab, &items, Nav::Down, m, &|p, nav| step_linear(p, n, nav, page));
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

    let rect_of = |k: usize, w: f32| Rect::from_min_size(egui::pos2(0.0, k as f32 * row_h), vec2(w, row_h));
    let alternating = sh.cfg.alternating_rows;

    egui::ScrollArea::vertical().id_salt(("tree", tab.id)).auto_shrink([false, false]).show_viewport(ui, |ui, vp| {
        let origin = ui.max_rect().min;
        let width = ui.max_rect().width();
        ui.set_min_size(vec2(width, (n as f32 * row_h + row_h * 2.0).max(vp.height())));
        let clip = ui.clip_rect();
        ctrl_wheel_zoom(ui, tab, clip);
        background_interact(ui, sh, tab, clip, origin);
        scroll_to_cursor(ui, tab, &items, origin, &|k| rect_of(k, width));

        let first = ((vp.min.y / row_h).floor().max(0.0) as usize).min(n);
        let last = ((vp.max.y / row_h).ceil().max(0.0) as usize).min(n);
        let painter = ui.painter().clone();
        let mut hovered_dir: Option<PathBuf> = None;
        let mut toggle: Option<(PathBuf, bool)> = None;
        for k in first..last {
            let e = items[k];
            let d = depth(k);
            let rect = rect_of(k, width).translate(origin.to_vec2());
            let indent = rect.left() + 4.0 + d as f32 * INDENT;
            let resp = ui.interact(rect, Id::new(("row", tab.id, &e.path)), Sense::click_and_drag());
            let caret_rect = Rect::from_center_size(egui::pos2(indent + 8.0, rect.center().y), vec2(16.0, row_h));
            let icon_rect = Rect::from_center_size(egui::pos2(indent + 26.0, rect.center().y), vec2(16.0, 16.0));
            let text_x = icon_rect.right() + 7.0;
            let text_w = (rect.right() - text_x - 8.0).max(8.0);
            let name = env.display_name(e);
            let cut = env.is_cut(&e.path);
            let pre = painter.layout_job(env.name_job(name, theme.text, theme.accent, &env.font, text_w, 1, Align::LEFT));
            let drag_zone = Rect::from_x_y_ranges(icon_rect.left() - 4.0..=text_x + pre.size().x + 6.0, rect.y_range());
            let out = item_interact(ui, sh, tab, env, &items, k, &resp, drag_zone, origin);
            if out.drop_ok {
                hovered_dir = Some(e.path.clone());
            }
            let expanded = e.is_dir() && tab.tree_expanded.contains(&e.path);
            if e.is_dir() {
                let cr = ui.interact(caret_rect, Id::new(("tree_caret", tab.id, &e.path)), Sense::click());
                if cr.clicked() {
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
            paint_item_bg(&painter, rect.shrink2(vec2(2.0, 0.0)), look, env.focused, theme, 3.0);
            // indentation guides
            for level in 0..d {
                let x = rect.left() + 4.0 + level as f32 * INDENT + 8.0;
                painter.vline(x, rect.y_range(), Stroke::new(1.0, theme.separator));
            }
            if e.is_dir() {
                let loading = expanded && !tab.tree_children.contains_key(&e.path);
                let glyph = if expanded { egui_phosphor::regular::CARET_DOWN } else { egui_phosphor::regular::CARET_RIGHT };
                let c = if selected { theme.selection_text } else { theme.text_dim };
                let c = if loading { c.gamma_multiply(0.5) } else { c };
                painter.text(caret_rect.center(), egui::Align2::CENTER_CENTER, glyph, FontId::proportional(12.0), c);
            }
            let mut ip = painter.clone();
            if cut {
                ip.multiply_opacity(0.45);
            }
            icons::paint_icon(&ip, icon_rect, e, theme, 16.0);
            if tab.rename.as_ref().is_some_and(|r| r.path == e.path) {
                let er = Rect::from_x_y_ranges(text_x - 4.0..=rect.right() - 4.0, rect.y_range().shrink(1.0));
                rename_editor(ui, sh, tab, er, &env.font);
            } else {
                let color = item_text_color(theme, selected, cut);
                let accent = if selected { theme.selection_text } else { theme.accent };
                let g = painter.layout_job(env.name_job(name, color, accent, &env.font, text_w, 1, Align::LEFT));
                painter.galley(egui::pos2(text_x, rect.center().y - g.size().y / 2.0), g, color);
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
}
