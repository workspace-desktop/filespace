use super::*;
use std::collections::HashSet;
#[derive(Clone)]
pub(super) struct Band {
    panel: PanelId,
    start: Point<Pixels>,
    screen_start: Point<Pixels>,
    screen_end: Point<Pixels>,
    base: HashSet<PathBuf>,
}
impl Filespace {
    fn content_offset(&self, id: PanelId) -> Point<Pixels> {
        let tab = self.core.ws.panel(id).unwrap().tab();
        if tab.prefs.mode == ViewMode::List && !tab.query.flatten && tab.visible.groups.is_empty() {
            return self
                .column_scrolls
                .get(&id)
                .map(|s| point(-s.offset().x, -s.offset().y))
                .unwrap_or_default();
        }
        let Some(state) = self.scrolls.get(&id) else {
            return Point::default();
        };
        let top = state.logical_scroll_top();
        let item_h = if tab.prefs.mode == ViewMode::Grid && !tab.query.flatten {
            tab.prefs.zoom + 68.
        } else {
            self.core.theme.row_height.max(30.)
        };
        let y = self
            .display_rows
            .get(&id)
            .map(|rows| {
                rows.iter()
                    .take(top.item_ix)
                    .map(|row| {
                        if matches!(row, views::Row::Group(..)) {
                            32.
                        } else {
                            item_h
                        }
                    })
                    .sum::<f32>()
            })
            .unwrap_or(0.)
            + f32::from(top.offset_in_item);
        point(px(0.), px(y))
    }
    pub(super) fn begin_band(
        &mut self,
        id: PanelId,
        event: &MouseDownEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.core.ws.focused = id;
        self.focus.focus(window);
        if self.core.ws.tab().columns_active() {
            self.core.ws.tab_mut().selection.clear();
            cx.notify();
            return;
        }
        if event.click_count == 2 && self.core.cfg.background_double_click_up {
            self.command(CommandId::GoUp, window, cx);
            return;
        }
        let Some(bounds) = self.panel_bounds.get(&id) else {
            return;
        };
        let base = if event.modifiers.control || event.modifiers.shift {
            HashSet::clone(&self.core.ws.tab().selection)
        } else {
            HashSet::new()
        };
        let start = event.position - bounds.origin + self.content_offset(id);
        self.core.ws.tab_mut().selection = base.clone().into();
        self.band = Some(Band {
            panel: id,
            start,
            screen_start: event.position,
            screen_end: event.position,
            base,
        });
        cx.notify();
    }
    pub(super) fn move_band(&mut self, event: &MouseMoveEvent, cx: &mut Context<Self>) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.band = None;
            return;
        }
        let Some(mut band) = self.band.clone() else {
            return;
        };
        let Some(bounds) = self.panel_bounds.get(&band.panel).copied() else {
            return;
        };
        band.screen_end = event.position;
        if event.position.y < bounds.top() + px(12.) {
            if let Some(state) = self.scrolls.get(&band.panel) {
                state.scroll_by(px(-16.));
            }
        }
        if event.position.y > bounds.bottom() - px(12.) {
            if let Some(state) = self.scrolls.get(&band.panel) {
                state.scroll_by(px(16.));
            }
        }
        let end = event.position - bounds.origin + self.content_offset(band.panel);
        let left = band.start.x.min(end.x);
        let right = band.start.x.max(end.x);
        let top = band.start.y.min(end.y);
        let bottom = band.start.y.max(end.y);
        let hit = |x: f32, y: f32, w: f32, h: f32| {
            px(x) < right && px(x + w) > left && px(y) < bottom && px(y + h) > top
        };
        let tab = self.core.ws.panel(band.panel).unwrap().tab();
        let paths: Vec<_> = tab.visible_paths().cloned().collect();
        let mut selected = band.base.clone();
        let grid = tab.prefs.mode == ViewMode::Grid && !tab.query.flatten;
        let item_h = if grid {
            tab.prefs.zoom + 68.
        } else {
            self.core.theme.row_height.max(30.)
        };
        if tab.prefs.mode == ViewMode::List && !tab.query.flatten && tab.visible.groups.is_empty() {
            let rows = (f32::from(bounds.size.height) / item_h).floor().max(1.) as usize;
            for (index, path) in paths.iter().enumerate() {
                if hit(
                    (index / rows) as f32 * 260.,
                    (index % rows) as f32 * item_h,
                    260.,
                    item_h,
                ) {
                    selected.insert(path.clone());
                }
            }
        } else if let Some(rows) = self.display_rows.get(&band.panel) {
            let mut y = 0.;
            for row in rows.iter() {
                match row {
                    views::Row::Group(..) => y += 32.,
                    views::Row::Items(range) => {
                        for (column, index) in range.clone().enumerate() {
                            let width = if grid {
                                tab.prefs.zoom + 64.
                            } else {
                                f32::from(bounds.size.width)
                            };
                            if hit(column as f32 * width, y, width, item_h) {
                                if let Some(path) = paths.get(index) {
                                    selected.insert(path.clone());
                                }
                            }
                        }
                        y += item_h;
                    }
                }
            }
        }
        self.core
            .ws
            .panel_mut(band.panel)
            .unwrap()
            .tab_mut()
            .selection = selected.into();
        self.band = Some(band);
        cx.notify();
    }
    pub(super) fn band_overlay(&self) -> Option<AnyElement> {
        let band = self.band.as_ref()?;
        let left = band.screen_start.x.min(band.screen_end.x);
        let top = band.screen_start.y.min(band.screen_end.y);
        let width = (band.screen_start.x - band.screen_end.x).abs();
        let height = (band.screen_start.y - band.screen_end.y).abs();
        Some(
            div()
                .absolute()
                .left(left)
                .top(top)
                .w(width)
                .h(height)
                .bg(rgba(0x649cff25))
                .border_1()
                .border_color(color(self.core.theme.accent))
                .into_any_element(),
        )
    }
}
