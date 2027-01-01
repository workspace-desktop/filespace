use super::*;
#[derive(Clone, PartialEq)]
pub(super) struct LayoutKey {
    tab: TabId,
    generation: u64,
    prefs: crate::model::ViewPrefs,
    query: crate::workspace::Query,
    count: usize,
    columns: usize,
    row_height: f32,
    groups: Vec<(String, usize, usize)>,
    collapsed: std::collections::HashSet<String>,
}
#[derive(Clone, Debug, PartialEq)]
pub(super) enum Row {
    Group(String, usize),
    Items(std::ops::Range<usize>),
}
fn rows(
    count: usize,
    columns: usize,
    groups: &[(String, usize, usize)],
    is_collapsed: impl Fn(&str) -> bool,
) -> Vec<Row> {
    let mut rows = Vec::new();
    if groups.is_empty() {
        for start in (0..count).step_by(columns) {
            rows.push(Row::Items(start..(start + columns).min(count)));
        }
    } else {
        for (label, start, len) in groups {
            rows.push(Row::Group(label.clone(), *len));
            if !is_collapsed(label) {
                for index in (*start..(*start + *len).min(count)).step_by(columns) {
                    rows.push(Row::Items(index..(index + columns).min(start + len)));
                }
            }
        }
    }
    rows
}
impl Filespace {
    pub(super) fn files(
        &mut self,
        id: PanelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = self.core.ws.panel(id).unwrap().tab();
        let grid = tab.prefs.mode == ViewMode::Grid && !tab.query.flatten;
        let zoom = tab.prefs.zoom;
        if tab.prefs.mode == ViewMode::List && !tab.query.flatten && tab.visible.groups.is_empty() {
            return self.columns(id, window, cx);
        }
        let count = if tab.tree_active() {
            tab.tree_rows.len()
        } else {
            tab.visible.order.len()
        };
        let columns = if grid {
            self.columns_for(id, window)
        } else {
            1
        };
        let key = LayoutKey {
            tab: tab.id,
            generation: tab.generation,
            prefs: tab.prefs.clone(),
            query: tab.query.clone(),
            count,
            columns,
            row_height: self.core.theme.row_height,
            groups: tab.visible.groups.clone(),
            collapsed: tab.collapsed_groups.clone(),
        };
        if self.layout_keys.get(&id) != Some(&key) {
            self.wheel_motions.remove(&id);
            let is_collapsed = |group: &str| crate::query::is_collapsed(tab, group);
            let display = Arc::new(rows(count, columns, &tab.visible.groups, is_collapsed));
            let state = self
                .scrolls
                .entry(id)
                .or_insert_with(|| ListState::new(display.len(), ListAlignment::Top, px(100.)));
            state.reset(display.len());
            self.display_rows.insert(id, display);
            self.layout_keys.insert(id, key);
        }
        let display = self.display_rows[&id].clone();
        let state = self.scrolls[&id].clone();
        list(
            state,
            cx.processor(move |this, row: usize, _, cx| match &display[row] {
                Row::Group(label, count) => {
                    let label = label.clone();
                    let tab = this.core.ws.panel(id).unwrap().tab();
                    // The other views have headings only in this edition, and what they show is the same in both.
                    let can_collapse = crate::query::can_collapse(tab);
                    let arrow = match crate::query::is_collapsed(tab, &label) {
                        _ if !can_collapse => "",
                        true => "▸ ",
                        false => "▾ ",
                    };
                    div()
                        .id(("group", row))
                        .h(px(32.))
                        .px_3()
                        .flex()
                        .items_center()
                        .bg(color(this.core.theme.surface))
                        .child(format!("{arrow}{label}  ·  {count}"))
                        .when(can_collapse, |heading| {
                            heading.on_click(cx.listener(move |this, _, _, cx| {
                                let groups = &mut this
                                    .core
                                    .ws
                                    .panel_mut(id)
                                    .unwrap()
                                    .tab_mut()
                                    .collapsed_groups;
                                if !groups.remove(&label) {
                                    groups.insert(label.clone());
                                }
                                cx.notify();
                            }))
                        })
                        .into_any_element()
                }
                Row::Items(range) => {
                    let mut line = div().flex().w_full();
                    for index in range.clone() {
                        let tab = this.core.ws.panel(id).unwrap().tab();
                        let (depth, entry) = if tab.tree_active() {
                            tab.tree_rows[index].clone()
                        } else {
                            (0, tab.listing.entries[tab.visible.order[index]].clone())
                        };
                        line = line.child(this.entry(id, index, entry, grid, zoom, depth, cx));
                    }
                    line.into_any_element()
                }
            }),
        )
        .size_full()
        .into_any_element()
    }
    pub(super) fn columns_for(&self, id: PanelId, window: &Window) -> usize {
        let width = self
            .panel_bounds
            .get(&id)
            .map(|b| f32::from(b.size.width))
            .unwrap_or_else(|| {
                f32::from(window.viewport_size().width)
                    - self.core.cfg.sidebar_width
                    - if self.core.cfg.show_inspector {
                        self.core.cfg.inspector_size
                    } else {
                        0.
                    }
            });
        ((width / (self.core.ws.panel(id).unwrap().tab().prefs.zoom + 64.)).floor() as usize).max(1)
    }
    fn columns(&mut self, id: PanelId, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let bounds = self.panel_bounds.get(&id).copied().unwrap_or(Bounds {
            origin: point(px(0.), px(0.)),
            size: window.viewport_size(),
        });
        let row_h = self.core.theme.row_height.max(30.);
        let height = f32::from(bounds.size.height).max(row_h);
        let per_column = (height / row_h).floor().max(1.) as usize;
        let width = 260.;
        let count = self.core.ws.panel(id).unwrap().tab().visible.order.len();
        let cols = count.div_ceil(per_column);
        let scroll = self.column_scrolls.entry(id).or_default().clone();
        let first = (-f32::from(scroll.offset().x) / width).floor().max(0.) as usize;
        let last = (first + (f32::from(bounds.size.width) / width).ceil() as usize + 1).min(cols);
        let mut content = div().relative().w(px(cols as f32 * width)).h(px(height));
        for column in first..last {
            let mut col = div()
                .absolute()
                .left(px(column as f32 * width))
                .top_0()
                .w(px(width))
                .flex()
                .flex_col();
            for index in column * per_column..((column + 1) * per_column).min(count) {
                let entry = {
                    let tab = self.core.ws.panel(id).unwrap().tab();
                    tab.listing.entries[tab.visible.order[index]].clone()
                };
                col = col.child(self.entry(id, index, entry, false, 20., 0, cx));
            }
            content = content.child(col);
        }
        div()
            .id(("columns", id.0))
            .size_full()
            .overflow_x_scroll()
            .track_scroll(&scroll)
            .on_scroll_wheel(cx.listener(|_, _, _, cx| cx.notify()))
            .child(content)
            .into_any_element()
    }
}
#[cfg(test)]
mod tests {
    use super::{Row, rows};
    #[test]
    fn grouping_preserves_indices_and_collapse() {
        let groups = vec![("A".into(), 0, 3), ("B".into(), 3, 2)];
        assert_eq!(
            rows(5, 2, &groups, |group| group == "A"),
            vec![
                Row::Group("A".into(), 3),
                Row::Group("B".into(), 2),
                Row::Items(3..5)
            ]
        );
    }
}
