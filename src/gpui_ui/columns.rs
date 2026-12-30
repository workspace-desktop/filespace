use super::*;
impl Filespace {
    pub(super) fn finder_columns(
        &mut self,
        panel: PanelId,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = self.core.ws.panel(panel).unwrap().tab();
        let id = tab.id;
        let active = tab.column_ancestors.len();
        let columns = crate::ui::views::columns::frames(tab);
        let scroll = self.finder_scroll.entry(id).or_default().clone();
        if self.finder_depths.insert(id, columns.len()) != Some(columns.len()) {
            let width = self
                .panel_bounds
                .get(&panel)
                .map(|b| f32::from(b.size.width))
                .unwrap_or(f32::from(window.viewport_size().width));
            scroll.set_offset(point(
                px(-(columns.len() as f32 * 260. - width).max(0.)),
                px(0.),
            ));
        }
        let vertical = self.finder_vertical.entry(id).or_default().clone();
        let mut strip = div().flex().h_full().min_w_0();
        for (index, column) in columns.iter().enumerate() {
            let entries = column.entries.clone();
            let path = column.path.clone();
            let path_id = SharedString::from(path.to_string_lossy().into_owned());
            let marked = columns.get(index + 1).map(|c| c.path.clone());
            let mut pane = div()
                .w(px(260.))
                .h_full()
                .flex_shrink_0()
                .flex()
                .flex_col()
                .border_r_1()
                .border_color(color(self.core.theme.separator))
                .child(
                    div().h(px(30.)).px_2().flex_shrink_0().truncate().child(
                        path.file_name()
                            .unwrap_or_default()
                            .to_string_lossy()
                            .into_owned(),
                    ),
                );
            if entries.is_empty() {
                pane = pane.child(
                    div()
                        .p_3()
                        .text_color(color(self.core.theme.text_dim))
                        .child(match &column.source.listing.state {
                            crate::model::ScanState::Loading | crate::model::ScanState::Idle => {
                                "Loading…".to_string()
                            }
                            crate::model::ScanState::Error(error) => error.clone(),
                            _ => "Empty folder".to_string(),
                        }),
                );
            }
            let list = uniform_list(
                path_id,
                entries.len(),
                cx.processor(move |this, range: std::ops::Range<usize>, _, cx| {
                    range
                        .map(|row| {
                            let entry = entries[row].clone();
                            if index == active {
                                return this.entry(panel, row, entry, false, 20., 0, cx);
                            }
                            let target = entry.path.clone();
                            let dir = path.clone();
                            let icon = this.icon(&entry, 20.);
                            div()
                                .id(row)
                                .h(px(this.core.theme.row_height.max(30.)))
                                .px_2()
                                .flex()
                                .items_center()
                                .gap_2()
                                .when(marked.as_ref() == Some(&entry.path), |s| {
                                    s.bg(color(this.core.theme.selection))
                                })
                                .child(icon)
                                .child(div().flex_1().truncate().child(entry.name.clone()))
                                .when(entry.is_dir(), |s| {
                                    s.child(
                                        div()
                                            .font_family("Phosphor")
                                            .child(egui_phosphor::regular::CARET_RIGHT),
                                    )
                                })
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(move |this, _, w, cx| {
                                        cx.stop_propagation();
                                        this.core.ws.focused = panel;
                                        this.focus.focus(w);
                                        this.action(
                                            Action::SelectColumnItem {
                                                tab: id,
                                                dir: dir.clone(),
                                                path: target.clone(),
                                            },
                                            w,
                                            cx,
                                        );
                                    }),
                                )
                                .into_any_element()
                        })
                        .collect::<Vec<_>>()
                }),
            )
            .h_full()
            .when(index == active, |list| list.track_scroll(vertical.clone()));
            pane = pane.child(div().flex_1().min_h_0().child(list));
            strip = strip.child(pane);
        }
        div()
            .id(("finder-columns", id.0))
            .size_full()
            .overflow_x_scroll()
            .track_scroll(&scroll)
            .child(strip)
            .into_any_element()
    }
}
