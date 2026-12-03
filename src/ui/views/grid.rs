//! Grid view: icon / thumbnail tiles sized by `tab.prefs.zoom`, name below (2 lines), size under it.

use super::*;
use crate::ui::assets::Asset;
use crate::ui::icons;

/// Margin around the grid.
const PAD: f32 = 12.0;
/// Gap between tiles.
const GAP: f32 = 6.0;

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
    let zoom = tab.prefs.zoom.clamp(16.0, 256.0).round();
    let name_font = if zoom < 40.0 {
        env.small.clone()
    } else {
        env.font.clone()
    };
    let line_h = ui.fonts_mut(|f| f.row_height(&name_font));
    let small_h = ui.fonts_mut(|f| f.row_height(&env.small));
    let avail_w = (ui.available_width() - 10.0).max(60.0);
    // tile ≈ icon + 40 px (labels need room for ~2 lines of text), like Nautilus
    let min_tile_w = (zoom + 40.0).max(if zoom < 40.0 { 84.0 } else { 104.0 });
    let cols = (((avail_w - 2.0 * PAD) / min_tile_w).floor() as usize).max(1);
    let tile_w = ((avail_w - 2.0 * PAD) / cols as f32)
        .floor()
        .min(min_tile_w * 1.6);
    let tile_h = (10.0 + zoom + 8.0 + 2.0 * line_h + 2.0 + small_h + 10.0).round();
    let n = items.len();
    let n_rows = n.div_ceil(cols);
    let page_rows = ((ui.available_height() / tile_h).floor() as usize).max(1);

    keyboard(ui, tab, &items, env.focused, &|p, nav| {
        step_grid(p, n, cols, page_rows, nav)
    });

    let rect_of = |k: usize| {
        let c = (k % cols) as f32;
        let r = (k / cols) as f32;
        Rect::from_min_size(
            egui::pos2(PAD + c * tile_w + GAP / 2.0, PAD + r * tile_h + GAP / 2.0),
            vec2(tile_w - GAP, tile_h - GAP),
        )
    };
    let thumbs = sh.cfg.show_thumbnails;
    let ppp = ui.ctx().pixels_per_point();

    egui::ScrollArea::vertical()
        .id_salt(("grid", tab.id))
        .auto_shrink([false, false])
        .show_viewport(ui, |ui, vp| {
            let origin = ui.max_rect().min;
            let total_h = PAD * 2.0 + n_rows as f32 * tile_h + tile_h * 0.5;
            ui.set_min_size(vec2(avail_w, total_h.max(vp.height())));
            let clip = ui.clip_rect();
            ctrl_wheel_zoom(ui, tab, clip);
            background_interact(ui, sh, tab, clip, origin);
            scroll_to_cursor(ui, tab, &items, origin, &rect_of);

            let r0 = ((vp.min.y - PAD) / tile_h).floor().max(0.0) as usize;
            let r1 = (((vp.max.y - PAD) / tile_h).ceil().max(0.0) as usize).min(n_rows);
            let painter = ui.painter().clone();
            let mut hovered_dir: Option<PathBuf> = None;
            for k in (r0 * cols).min(n)..(r1 * cols).min(n) {
                let e = items[k];
                let rect = rect_of(k).translate(origin.to_vec2());
                let resp = ui.interact(
                    rect,
                    Id::new(("row", tab.id, &e.path)),
                    Sense::click_and_drag(),
                );
                let out = item_interact(ui, sh, tab, env, &items, k, &resp, rect, origin);
                if out.drop_ok {
                    hovered_dir = Some(e.path.clone());
                }
                let selected = tab.selection.contains(&e.path);
                let cut = env.is_cut(&e.path);
                let look = Look {
                    selected,
                    cursor: tab.cursor.as_deref() == Some(e.path.as_path()),
                    hovered: resp.hovered(),
                    drop: out.drop_ok,
                    alt: false,
                };
                paint_item_bg(&painter, rect, look, env.focused, theme, 10.0);

                let icon_rect = Rect::from_center_size(
                    egui::pos2(rect.center().x, rect.top() + 7.0 + zoom / 2.0),
                    vec2(zoom, zoom),
                );
                let mut ip = painter.clone();
                if cut {
                    ip.multiply_opacity(0.45);
                }
                let mut drew = false;
                if thumbs
                    && !e.is_dir()
                    && sh.assets.can_thumbnail(&e.path)
                    && let Asset::Ready { tex, size } =
                        sh.assets
                            .thumbnail(&e.path, e.modified, (zoom * ppp).round() as u32)
                {
                    let (w, h) = (size[0] as f32 / ppp, size[1] as f32 / ppp);
                    let s = (zoom / w.max(1.0)).min(zoom / h.max(1.0)).min(4.0);
                    let r = Rect::from_center_size(icon_rect.center(), vec2(w * s, h * s));
                    ip.image(
                        tex.id(),
                        r,
                        Rect::from_min_max(egui::pos2(0.0, 0.0), egui::pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                    if e.is_symlink {
                        icons::paint_link_overlay(&ip, r.left_bottom(), zoom.min(32.0), theme);
                    }
                    drew = true;
                }
                if !drew {
                    icons::paint_entry_icon(&ip, icon_rect, e, sh, zoom);
                    // folders show a peek of what's inside (thumbnails of their first images/videos)
                    if thumbs && e.is_dir() && zoom >= 48.0 {
                        let preview = sh.assets.folder_preview(&e.path, e.modified);
                        let folder_tex = sh.assets.icons.for_entry(e, zoom);
                        crate::ui::folder_preview::paint_folder_preview(
                            &ip,
                            icon_rect,
                            &preview,
                            folder_tex.as_ref(),
                            theme,
                        );
                    }
                }

                let name_rect = Rect::from_min_size(
                    egui::pos2(rect.left() + 6.0, icon_rect.bottom() + 8.0),
                    vec2(rect.width() - 12.0, 2.0 * line_h),
                );
                let mut name_h = line_h;
                if tab.rename.as_ref().is_some_and(|r| r.path == e.path) {
                    let er =
                        Rect::from_min_size(name_rect.min, vec2(name_rect.width(), line_h + 4.0));
                    rename_editor(ui, sh, tab, er, &name_font);
                } else {
                    let color = item_text_color(theme, selected, cut);
                    let accent = if selected {
                        theme.selection_text
                    } else {
                        theme.accent
                    };
                    let name = env.display_name(e);
                    let g = painter.layout_job(env.name_job(
                        name,
                        color,
                        accent,
                        &name_font,
                        name_rect.width(),
                        2,
                        Align::Center,
                    ));
                    name_h = g.size().y.max(line_h);
                    // halign=Center lays out around x=0
                    painter.galley(egui::pos2(name_rect.center().x, name_rect.top()), g, color);
                }
                let (size_text, pending, _) = size_info(e, sh);
                if !(size_text.is_empty() || pending && size_text == "—") {
                    let c = if selected {
                        theme.selection_text.gamma_multiply(0.75)
                    } else {
                        theme.text_dim
                    };
                    let c = if pending || cut {
                        c.gamma_multiply(0.6)
                    } else {
                        c
                    };
                    painter.text(
                        egui::pos2(rect.center().x, name_rect.top() + name_h + 2.0),
                        egui::Align2::CENTER_TOP,
                        size_text,
                        env.small.clone(),
                        c,
                    );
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
                    stride: vec2(tile_w, tile_h),
                    wrap: cols,
                    horizontal: true,
                },
                &items,
            );
            let hit = |r: Rect| -> Vec<usize> {
                if n == 0 {
                    return Vec::new();
                }
                let ra = ((r.min.y - PAD) / tile_h).floor().max(0.0) as usize;
                let rb = (((r.max.y - PAD) / tile_h).floor().max(0.0) as usize)
                    .min(n_rows.saturating_sub(1));
                let mut v = Vec::new();
                for row in ra..=rb {
                    for k in row * cols..((row + 1) * cols).min(n) {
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
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    /// Run with `cargo test grid_frame_time -- --ignored --nocapture`.
    #[test]
    #[ignore = "20,000-item headless frame timing"]
    fn grid_frame_time() {
        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        let cfg = crate::config::Config {
            show_thumbnails: false,
            ..Default::default()
        };
        let theme = crate::ui::theme::apply(&ctx, &cfg, &Default::default());
        let dirs = crate::fs::dirload::DirService::new(ctx.clone());
        let mut assets = crate::ui::assets::AssetCache::new(ctx.clone(), 32);
        let mut tab = Tab::new("/demo".into(), Default::default());
        tab.prefs.mode = crate::model::ViewMode::Grid;
        tab.prefs.sort.key = crate::model::SortKey::Manual;
        let mut sample = Entry::from_path(Path::new("Cargo.toml")).unwrap();
        tab.listing.entries = Arc::new(
            (0..20_000)
                .map(|i| {
                    sample.name = format!("File {i}.txt");
                    sample.path = tab.location.join(&sample.name);
                    sample.clone()
                })
                .collect(),
        );
        tab.listing.state = ScanState::Done;
        tab.visible.order = (0..20_000).rev().collect();
        let mut times = Vec::new();
        for frame in 0..110 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1024., 700.))),
                ..Default::default()
            };
            let started = Instant::now();
            let mut output = ctx.run_ui(input, |ui| {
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
                    actions: &mut vec![],
                    open_popup: &mut None,
                    focused_panel: PanelId(1),
                };
                egui::CentralPanel::default().show(ui, |ui| show(ui, &mut tab, &mut sh, true));
            });
            assert!(output.shapes.len() < 2000, "offscreen tiles emitted shapes");
            output.textures_delta.clear();
            let _ = ctx.tessellate(output.shapes, output.pixels_per_point);
            if frame >= 10 {
                times.push(started.elapsed());
            }
        }
        times.sort();
        eprintln!(
            "20,000-item grid, 100 warm CPU frames including tessellation: median {:?}, p95 {:?}",
            times[50], times[94]
        );
    }
}
