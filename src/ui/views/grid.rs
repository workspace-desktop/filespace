//! Grid view: icon / thumbnail tiles sized by `tab.prefs.zoom`, name below (2 lines), size under it.

use super::*;
use crate::fs::canvas::{Canvas, MovePlan, Point, SpatialIndex, UNIT};
use crate::ui::assets::Asset;
use crate::ui::folder_preview::{MIN_PREVIEW_ICON, paint_folder_preview, picture_px};

/// Margin around the grid.
const PAD: f32 = 12.0;
/// Gap between tiles.
const GAP: f32 = 6.0;

#[derive(Clone, Debug)]
pub struct Geometry {
    pub columns: usize,
    origin: Pos2,
    tile: Vec2,
    clip: Rect,
    tiles: Vec<(Rect, Option<FolderTarget>)>,
}

#[derive(Clone, Debug)]
struct FolderTarget {
    icon: Rect,
    label: Rect,
    path: PathBuf,
}

impl Geometry {
    fn point(&self, screen: Pos2) -> Point {
        Point::from_cells(
            (screen.x - self.origin.x) / self.tile.x,
            (screen.y - self.origin.y) / self.tile.y,
        )
    }
    pub fn external(&self, p: Pos2) -> Option<(Point, Option<PathBuf>)> {
        self.clip.contains(p).then(|| {
            (
                self.point(p),
                self.tiles
                    .iter()
                    .rev()
                    .find(|(tile, _)| tile.contains(p))
                    .and_then(|(_, folder)| folder.as_ref())
                    .filter(|f| f.icon.contains(p) || f.label.contains(p))
                    .map(|f| f.path.clone()),
            )
        })
    }
}

fn directional(
    index: &SpatialIndex,
    from: usize,
    nav: Nav,
    page: usize,
    aspect: f32,
) -> Option<usize> {
    let a = *index.points.get(from)?;
    match nav {
        Nav::Home => return Some(0),
        Nav::End => return Some(index.points.len() - 1),
        _ => {}
    }
    let sign = if matches!(nav, Nav::Left | Nav::Up | Nav::PageUp) {
        -1
    } else {
        1
    };
    let vertical = matches!(nav, Nav::Up | Nav::Down | Nav::PageUp | Nav::PageDown);
    let distance = if matches!(nav, Nav::PageUp | Nav::PageDown) {
        page as f32 * UNIT as f32
    } else {
        0.
    };
    index
        .points
        .iter()
        .enumerate()
        .filter_map(|(i, b)| {
            let (along, cross) = if vertical {
                ((b.1 - a.1) * sign, (b.0 - a.0) as f32 * aspect)
            } else {
                ((b.0 - a.0) * sign, (b.1 - a.1) as f32 / aspect)
            };
            if along <= 0 {
                return None;
            }
            Some((
                i,
                cross.abs() > along as f32,
                (along as f32 - distance).powi(2) + cross.powi(2),
            ))
        })
        .min_by(|a, b| {
            a.1.cmp(&b.1)
                .then_with(|| a.2.total_cmp(&b.2))
                .then(a.0.cmp(&b.0))
        })
        .map(|(i, _, _)| i)
        .or(Some(from))
}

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
    let avail_w = (ui.available_width() - ui.spacing().scroll.allocated_width()).max(60.0);
    // tile ≈ icon + 40 px (labels need room for ~2 lines of text), like Nautilus
    let min_tile_w = (zoom + 40.0).max(if zoom < 40.0 { 84.0 } else { 104.0 });
    let cols = (((avail_w - 2.0 * PAD) / min_tile_w).floor() as usize).max(1);
    let flow_w = ((avail_w - 2.0 * PAD) / cols as f32)
        .floor()
        .min(min_tile_w * 1.6);
    let tile_h = (10.0 + zoom + 8.0 + 2.0 * line_h + 2.0 + small_h + 10.0).round();
    let n = items.len();
    let n_rows = n.div_ceil(cols);
    let page_rows = ((ui.available_height() / tile_h).floor() as usize).max(1);

    let free = tab.free_active();
    if free && tab.canvas.is_none() {
        let mut canvas = Canvas::empty(cols, flow_w / min_tile_w);
        canvas.reconcile(&entries, sh.cfg.show_hidden);
        tab.canvas = Some(Arc::new(canvas));
    }
    let canvas = if free { tab.canvas.clone() } else { None };
    let tile_w = canvas
        .as_ref()
        .map_or(flow_w, |c| (min_tile_w * c.stretch).round());
    let index = canvas.as_ref().map(|canvas| {
        if tab
            .canvas_index
            .as_ref()
            .is_none_or(|(generation, _)| *generation != tab.visible_gen)
        {
            let points = items
                .iter()
                .map(|e| canvas.point(&e.path).unwrap_or_default())
                .collect();
            tab.canvas_index = Some((tab.visible_gen, Arc::new(SpatialIndex::new(points))));
        }
        tab.canvas_index.as_ref().unwrap().1.clone()
    });
    if let Some(idx) = &index {
        let step = |from, nav| directional(idx, from, nav, page_rows, tile_w / tile_h);
        keyboard_keys(ui, tab, &items, env.focused, &step);
        update_neighbors_layout(tab, &items, &step, (tile_w.to_bits(), tile_h.to_bits()));
    } else {
        keyboard(ui, tab, &items, env.focused, &|p, nav| {
            step_grid(p, n, cols, page_rows, nav)
        });
    }

    let tile = vec2(tile_w, tile_h);
    let offset = vec2(PAD + GAP / 2., PAD + GAP / 2.);
    let rect_at = |x, y| {
        Rect::from_min_size(
            Pos2::ZERO + offset + vec2(x * tile_w, y * tile_h),
            tile - vec2(GAP, GAP),
        )
    };
    let rect_of = |k: usize| {
        if let Some(idx) = &index {
            let point = idx.points[k];
            rect_at(point.0 as f32 / UNIT as f32, point.1 as f32 / UNIT as f32)
        } else {
            rect_at((k % cols) as f32, (k / cols) as f32)
        }
    };
    let thumbs = sh.cfg.show_thumbnails;
    let ppp = ui.ctx().pixels_per_point();

    let scroll = if free {
        egui::ScrollArea::both().id_salt(("free_grid", tab.id))
    } else {
        egui::ScrollArea::vertical().id_salt(("grid", tab.id))
    };
    let rows = index
        .as_ref()
        .map_or(n_rows as f32, |idx| idx.extent.1 as f32 / UNIT as f32);
    let last_row = offset.y + (rows - 1.0).max(0.0) * tile_h;
    let (files, scroll) = FileArea::new(ui, scroll, f32::INFINITY, last_row, 1);
    let area = scroll
        .auto_shrink([false, false])
        .animated(!tab.reveal)
        .show_viewport(ui, |ui, vp| {
            let origin = ui.max_rect().min;
            let total_h = PAD * 2.0 + n_rows as f32 * tile_h + tile_h * 0.5;
            let size = if let Some(idx) = &index {
                vec2(
                    (2. * PAD + tile_w * (idx.extent.0 as f32 / UNIT as f32)).max(vp.width()),
                    (2. * PAD + tile_h * (idx.extent.1 as f32 / UNIT as f32)).max(vp.height()),
                )
            } else {
                vec2(avail_w, total_h.max(vp.height()))
            };
            let dragging = free && env.drag.as_ref().is_some_and(|d| d.from_tab == tab.id);
            let size = if dragging {
                size.max(vp.max.to_vec2() + tile)
            } else {
                size
            };
            ui.set_min_size(size);
            let clip = ui.clip_rect();
            ctrl_wheel_zoom(ui, tab, clip);
            background_interact(ui, sh, tab, clip, origin);
            scroll_to_cursor(ui, tab, &items, origin, &rect_of);
            files.jump(ui, tab, ui.min_rect());

            let r0 = ((vp.min.y - PAD) / tile_h).floor().max(0.0) as usize;
            let r1 = (((vp.max.y - PAD) / tile_h).ceil().max(0.0) as usize).min(n_rows);
            let mut hovered_dir: Option<PathBuf> = None;
            let external =
                free && env.drag.is_none() && ui.input(|i| !i.raw.hovered_files.is_empty());
            let mut geometry = Geometry {
                columns: ((avail_w - 2. * PAD) / tile_w).floor().max(1.) as usize,
                origin: origin + offset,
                tile,
                clip,
                tiles: vec![],
            };
            let hits = |r: Rect| {
                let idx = index.as_ref().unwrap();
                let p = |v: Pos2| {
                    Point::from_cells((v.x - offset.x) / tile_w, (v.y - offset.y) / tile_h)
                };
                idx.intersect(p(r.min), p(r.max))
                    .into_iter()
                    .filter(|&i| rect_of(i).intersects(r))
                    .collect::<Vec<_>>()
            };
            let visible = if free {
                hits(vp)
            } else {
                ((r0 * cols).min(n)..(r1 * cols).min(n)).collect()
            };
            for k in visible {
                let e = items[k];
                let rect = rect_of(k).translate(origin.to_vec2());
                let resp = ui.interact(
                    rect,
                    Id::new(("row", tab.id, &e.path)),
                    Sense::click_and_drag(),
                );
                let mut out = item_interact(ui, sh, tab, env, &items, k, &resp, rect, origin);
                if free && e.is_dir() {
                    let icon = Rect::from_center_size(
                        egui::pos2(rect.center().x, rect.top() + 7. + zoom / 2.),
                        vec2(zoom, zoom),
                    );
                    let label = Rect::from_min_size(
                        egui::pos2(rect.left() + 6., icon.bottom() + 8.),
                        vec2(rect.width() - 12., 2. * line_h),
                    );
                    geometry.tiles.push((
                        rect,
                        Some(FolderTarget {
                            icon,
                            label,
                            path: e.path.clone(),
                        }),
                    ));
                    out.drop_ok |= external && resp.contains_pointer();
                    out.drop_ok &= ui
                        .ctx()
                        .pointer_latest_pos()
                        .is_some_and(|p| icon.contains(p) || label.contains(p));
                } else if free {
                    geometry.tiles.push((rect, None));
                }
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
                let painter = paint_item(
                    ui,
                    tab,
                    e,
                    (rect, theme.round(10.0)),
                    look,
                    env.focused,
                    theme,
                );

                let icon_rect = Rect::from_center_size(
                    egui::pos2(rect.center().x, rect.top() + 7.0 + zoom / 2.0),
                    vec2(zoom, zoom),
                );
                let mut ip = painter.clone();
                if cut {
                    ip.multiply_opacity(0.45);
                }
                let star = star_of(sh, e, &resp);
                // (in a narrow panel, a large icon is wider than its tile, which takes the clicks)
                let within = rect.shrink(4.0);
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
                    let link = e.is_symlink.then_some(zoom.min(32.0));
                    // (a tiny picture isn't enlarged that much)
                    let star = star.map(|star| (star, zoom.min(r.size().max_elem())));
                    icons::paint_badges(&ip, (r, within), link, star, theme);
                    drew = true;
                }
                if !drew {
                    let (drawn, front) = icons::paint_entry_shape(&ip, icon_rect, e, sh, zoom);
                    // folders show a peek of what's inside (thumbnails of their first images/videos)
                    if thumbs
                        && sh.cfg.preload_folder_previews
                        && e.is_dir()
                        && zoom >= MIN_PREVIEW_ICON
                    {
                        let px = picture_px(zoom * ppp);
                        let preview = sh.assets.folder_preview(&e.path, e.modified, px);
                        paint_folder_preview(&ip, drawn, &preview, front, theme);
                    }
                    icons::paint_entry_marks(&ip, (drawn, front), e, (star, within), sh, zoom);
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
                    let name = env.label(
                        e,
                        &resp,
                        rect,
                        Space {
                            font: &name_font,
                            width: name_rect.width(),
                            rows: 2,
                        },
                        None,
                    );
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

            if env.drag.is_none() {
                ui.ctx().data_mut(|data| {
                    data.remove::<(Arc<FileDrag>, Arc<Canvas>, Arc<MovePlan>)>(Id::new((
                        "free_drag",
                        tab.id,
                    )))
                });
            }
            if let Some(canvas) = &canvas {
                if hovered_dir.is_none()
                    && let Some(d) = env.drag.as_ref().filter(|d| {
                        d.from_tab == tab.id
                            && d.from_panel == env.panel
                            && d.anchor_path.parent() == Some(&tab.location)
                    })
                    && let Some(p) = ui.ctx().pointer_latest_pos().filter(|p| {
                        clip.contains(*p) && ui.ctx().layer_id_at(*p) == Some(ui.layer_id())
                    })
                    && let Some(anchor) = canvas.point(&d.anchor_path)
                {
                    let target = geometry.point(p - d.grab_fraction * (tile - vec2(GAP, GAP)));
                    let plan_id = Id::new(("free_drag", tab.id));
                    let plan = ui.ctx().data_mut(|data| {
                        let memo =
                            data.get_temp::<(Arc<FileDrag>, Arc<Canvas>, Arc<MovePlan>)>(plan_id);
                        if let Some((source, layout, plan)) = memo
                            && Arc::ptr_eq(&source, d)
                            && Arc::ptr_eq(&layout, canvas)
                        {
                            return plan;
                        }
                        let plan =
                            Arc::new(MovePlan::new(canvas, d.paths.iter().map(PathBuf::as_path)));
                        data.insert_temp(plan_id, (d.clone(), canvas.clone(), plan.clone()));
                        plan
                    });
                    let delta = plan.delta(anchor, target);
                    let shift = vec2(
                        delta.0 as f32 / UNIT as f32 * tile_w,
                        delta.1 as f32 / UNIT as f32 * tile_h,
                    );
                    let painter = ui.painter_at(clip);
                    for i in hits(vp.translate(-shift)) {
                        if tab.selection.contains(&items[i].path) {
                            let rect = rect_of(i).translate(origin.to_vec2() + shift);
                            painter.rect_filled(
                                rect,
                                theme.round(6.0),
                                theme.accent.gamma_multiply(0.18),
                            );
                            painter.rect_stroke(
                                rect,
                                theme.round(6.0),
                                Stroke::new(2., theme.accent),
                                StrokeKind::Inside,
                            );
                        }
                    }
                    let pass = ui.ctx().cumulative_pass_nr();
                    ui.ctx().data_mut(|d| {
                        d.insert_temp(Id::new("arrange_preview"), (pass, "Place here"))
                    });
                    if ui.input(|i| i.pointer.any_released())
                        && egui::DragAndDrop::take_payload::<FileDrag>(ui.ctx()).is_some()
                        && delta != Point::default()
                    {
                        let mut moved = (**canvas).clone();
                        plan.apply(&mut moved, delta);
                        sh.act(Action::SetCanvas {
                            tab: tab.id,
                            dir: tab.location.clone(),
                            canvas: Arc::new(moved),
                        });
                    }
                } else {
                    drop_logic(ui, sh, tab, env, clip, hovered_dir.as_deref());
                }
                tab.canvas_geometry = Some(geometry);
            } else {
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
            }
            let hit = |r: Rect| -> Vec<usize> {
                if free {
                    return hits(r);
                }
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
    files.note(tab, &area);
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn arrows_follow_geometry_and_zoom_scales_drop_coordinates() {
        let idx = SpatialIndex::new(vec![
            Point(0, 0),
            Point(300, 0),
            Point(20, 290),
            Point(900, 40),
        ]);
        assert_eq!(directional(&idx, 0, Nav::Right, 3, 1.), Some(1));
        assert_eq!(directional(&idx, 2, Nav::Up, 3, 1.), Some(0));
        assert_eq!(directional(&idx, 1, Nav::Down, 3, 1.), Some(2));
        let mut g = Geometry {
            columns: 3,
            origin: egui::pos2(10., 20.),
            tile: vec2(80., 160.),
            clip: Rect::EVERYTHING,
            tiles: vec![],
        };
        assert_eq!(g.point(egui::pos2(130., 100.)), Point(384, 128));
        g.tile *= 2.;
        assert_eq!(g.point(egui::pos2(250., 180.)), Point(384, 128));
    }

    #[test]
    fn external_drop_uses_topmost_icon_or_label_and_ignores_occluded_folders() {
        let r = Rect::from_min_size(Pos2::ZERO, vec2(100., 180.));
        let folder = FolderTarget {
            icon: Rect::from_center_size(egui::pos2(50., 50.), vec2(40., 40.)),
            label: Rect::from_min_size(egui::pos2(10., 100.), vec2(80., 16.)),
            path: "/r/folder".into(),
        };
        let mut g = Geometry {
            columns: 1,
            origin: Pos2::ZERO,
            tile: r.size(),
            clip: r,
            tiles: vec![(r, Some(folder))],
        };
        for pos in [egui::pos2(50., 50.), egui::pos2(25., 103.)] {
            assert_eq!(g.external(pos).unwrap().1, Some("/r/folder".into()));
        }
        assert!(g.external(egui::pos2(20., 80.)).unwrap().1.is_none());
        assert!(g.external(egui::pos2(102., 80.)).is_none());
        g.tiles.push((r, None));
        assert!(g.external(egui::pos2(50., 50.)).unwrap().1.is_none());
    }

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
        tab.prefs.free_placement = true;
        let mut canvas = Canvas::empty(8, 1.);
        canvas.snap = false;
        for (i, e) in tab.listing.entries.iter().enumerate() {
            canvas.points.insert(
                e.name.clone(),
                Point(
                    (i % 8) as i32 * UNIT + (i % 11) as i32,
                    (i / 8) as i32 * UNIT + (i % 13) as i32,
                ),
            );
        }
        tab.canvas = Some(Arc::new(canvas));
        tab.visible.order = (0..20_000).collect();
        let mut times = Vec::new();
        let mut scrolling = Vec::new();
        for frame in 0..210 {
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1024., 700.))),
                time: Some(frame as f64 / 60.),
                events: if frame >= 110 {
                    vec![
                        egui::Event::PointerMoved(egui::pos2(350., 300.)),
                        egui::Event::MouseWheel {
                            unit: egui::MouseWheelUnit::Point,
                            delta: vec2(0., -180.),
                            phase: egui::TouchPhase::Move,
                            modifiers: Default::default(),
                        },
                    ]
                } else {
                    vec![]
                },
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
            if frame >= 110 {
                scrolling.push(started.elapsed());
            } else if frame >= 10 {
                times.push(started.elapsed());
            }
        }
        assert!(tab.canvas_geometry.as_ref().unwrap().origin.y < -1000.);
        scrolling.sort();
        eprintln!(
            "20,000 hand-placed icons, 100 scrolling CPU frames including tessellation: median {:?}, p95 {:?}",
            scrolling[50], scrolling[94]
        );
        times.sort();
        eprintln!(
            "20,000 hand-placed icons, 100 warm CPU frames including tessellation: median {:?}, p95 {:?}",
            times[50], times[94]
        );
    }
}
