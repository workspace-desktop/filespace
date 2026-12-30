use super::dialogs::Modal;
use super::*;
impl Filespace {
    pub(super) fn breadcrumbs(&self, id: PanelId, cx: &mut Context<Self>) -> AnyElement {
        let tab = self.core.ws.panel(id).unwrap().tab();
        let tab_id = tab.id;
        let path = tab.location.clone();
        let mut crumbs = div()
            .id("breadcrumbs")
            .flex_1()
            .min_w_0()
            .flex()
            .items_center()
            .overflow_hidden()
            .gap_1()
            .px_1()
            .h(px(34.))
            .rounded(px(5.))
            .bg(color(self.core.theme.alt_row));
        let home = dirs::home_dir();
        let width = self
            .panel_bounds
            .get(&id)
            .map(|b| f32::from(b.size.width))
            .unwrap_or(320.);
        let mut ancestors: Vec<_> = path.ancestors().collect();
        ancestors.reverse();
        if let Some(home) = home.as_ref().filter(|h| path.starts_with(h)) {
            ancestors.retain(|p| p.starts_with(home));
        }
        if width < 420. && ancestors.len() > 1 {
            // At minimum pane width, prioritize the current folder over its ancestors.
            ancestors = vec![*ancestors.last().unwrap()];
        } else if width < 620. && ancestors.len() > 2 {
            ancestors = vec![ancestors[0], *ancestors.last().unwrap()];
        }
        let last = ancestors.len().saturating_sub(1);
        for (index, ancestor) in ancestors.into_iter().enumerate() {
            let is_home = home.as_deref() == Some(ancestor);
            let label = if is_home {
                "Home".into()
            } else {
                ancestor
                    .file_name()
                    .map(|s| s.to_string_lossy().into_owned())
                    .unwrap_or_else(|| "/".into())
            };
            let path = ancestor.to_path_buf();
            if index > 0 {
                crumbs = crumbs.child(
                    div()
                        .flex_shrink_0()
                        .text_color(color(self.core.theme.text_dim))
                        .child("/"),
                );
            }
            crumbs = crumbs.child(
                div()
                    .id(index)
                    .px_2()
                    .h(px(28.))
                    .min_w_0()
                    .flex()
                    .items_center()
                    .gap_1()
                    .when(index == last, |s| {
                        s.flex_1().font_weight(FontWeight::MEDIUM)
                    })
                    .when(index != last, |s| s.flex_shrink_0())
                    .rounded(px(5.))
                    .hover(|s| s.bg(rgba(0xffffff12)))
                    .when(is_home, |s| {
                        s.child(
                            div()
                                .font_family("Phosphor")
                                .flex_shrink_0()
                                .child(egui_phosphor::regular::HOUSE),
                        )
                    })
                    .when(!is_home || width >= 480., |s| {
                        s.child(div().min_w_0().flex_1().truncate().child(label))
                    })
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.core.ws.focused = id;
                        this.action(
                            Action::Navigate {
                                tab: Some(tab_id),
                                path: path.clone(),
                                dest: Destination::CurrentTab,
                            },
                            w,
                            cx,
                        );
                    })),
            );
        }
        crumbs
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(|this, event: &MouseDownEvent, w, cx| {
                    if event.click_count == 2 {
                        this.command(CommandId::GoTo, w, cx);
                    }
                }),
            )
            .into_any_element()
    }
    pub(super) fn view_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        use gpui_component::{
            button::{Button, ButtonVariants},
            menu::DropdownMenu,
        };
        let view = cx.entity().downgrade();
        let glyph = match self.core.ws.tab().prefs.mode {
            ViewMode::Grid => egui_phosphor::regular::SQUARES_FOUR,
            ViewMode::Columns => egui_phosphor::regular::COLUMNS,
            ViewMode::Tree => egui_phosphor::regular::TREE_STRUCTURE,
            _ => egui_phosphor::regular::LIST,
        };
        Button::new("view-menu")
            .ghost()
            .font_family("Phosphor")
            .label(format!("{} {}", glyph, egui_phosphor::regular::CARET_DOWN))
            .tooltip("View mode")
            .dropdown_menu(move |mut menu, _, _| {
                for command in [
                    CommandId::ViewDetails,
                    CommandId::ViewList,
                    CommandId::ViewGrid,
                    CommandId::ViewTree,
                    CommandId::ViewColumns,
                ] {
                    menu = menu.item(menus::command_item(view.clone(), command));
                }
                menu
            })
            .into_any_element()
    }
    pub(super) fn panel_menu(&self, cx: &mut Context<Self>) -> AnyElement {
        use gpui_component::{
            button::{Button, ButtonVariants},
            menu::DropdownMenu,
        };
        let view = cx.entity().downgrade();
        Button::new("panel-menu")
            .ghost()
            .font_family("Phosphor")
            .label(egui_phosphor::regular::DOTS_THREE_VERTICAL)
            .tooltip("Folder options")
            .dropdown_menu(move |mut menu, _, _| {
                for command in [
                    CommandId::ToggleInspector,
                    CommandId::AddBookmark,
                    CommandId::GoTo,
                    CommandId::ToggleHidden,
                    CommandId::SortByName,
                    CommandId::SortBySize,
                    CommandId::SortByModified,
                ] {
                    menu = menu.item(menus::command_item(view.clone(), command));
                }
                menu
            })
            .into_any_element()
    }
    pub(super) fn panel_footer(
        &self,
        filter: &Entity<InputState>,
        compact: bool,
        selected: usize,
        bytes: u64,
        folders: usize,
        files: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        use egui_phosphor::regular as ph;
        use gpui_component::Sizable;
        let mut tools = div().flex().items_center().flex_shrink_0();
        for (id, glyph, command) in [
            ("expand-filter", ph::TREE_STRUCTURE, CommandId::ToggleExpand),
            ("type-filter", ph::FUNNEL, CommandId::TypeFilter),
            (
                "toggle-folders",
                ph::FOLDER_SIMPLE,
                CommandId::ToggleFolders,
            ),
            ("toggle-files", ph::FILE, CommandId::ToggleFiles),
        ] {
            tools = tools.child(
                div()
                    .id(id)
                    .w(px(26.))
                    .h(px(28.))
                    .flex()
                    .items_center()
                    .justify_center()
                    .rounded(px(4.))
                    .font_family("Phosphor")
                    .text_size(px(15.))
                    .text_color(color(self.core.theme.text_dim))
                    .hover(|s| s.bg(color(self.core.theme.hover)))
                    .tooltip(move |w, cx| {
                        gpui_component::tooltip::Tooltip::new(command.description()).build(w, cx)
                    })
                    .child(glyph)
                    .on_click(cx.listener(move |this, _, w, cx| this.command(command, w, cx))),
            );
        }
        let filter = div()
            .min_w(px(120.))
            .flex_1()
            .h(px(28.))
            .flex()
            .items_center()
            .rounded(px(6.))
            .bg(color(self.core.theme.bg))
            .child(
                Input::new(filter).small().appearance(false).py_0().prefix(
                    div()
                        .font_family("Phosphor")
                        .text_color(color(self.core.theme.text_dim))
                        .child(ph::MAGNIFYING_GLASS),
                ),
            );
        let mut status = div()
            .flex()
            .items_center()
            .gap_2()
            .text_size(px(12.))
            .flex_shrink_0()
            .whitespace_nowrap();
        if selected > 0 {
            status = status.child(format!(
                "{selected} selected{}",
                if bytes > 0 {
                    format!(" · {}", crate::query::format_size(bytes))
                } else {
                    String::new()
                }
            ));
        }
        for (glyph, count) in [(ph::FOLDER_SIMPLE, folders), (ph::FILE, files)] {
            status = status.child(
                div()
                    .flex()
                    .items_center()
                    .gap_1()
                    .text_color(color(self.core.theme.text_dim))
                    .child(div().font_family("Phosphor").child(glyph))
                    .child(count.to_string()),
            );
        }
        let row = div()
            .flex()
            .items_center()
            .gap_1()
            .h(px(36.))
            .child(filter)
            .child(tools);
        div()
            .bg(color(self.core.theme.surface))
            .flex_shrink_0()
            .px_2()
            .when(self.window_rounded && !self.core.cfg.show_sidebar, |s| {
                s.rounded_bl(px(12.))
            })
            .when(self.window_rounded && !self.core.cfg.show_inspector, |s| {
                s.rounded_br(px(12.))
            })
            .map(|s| {
                if compact {
                    s.flex().flex_col().child(row).child(
                        div()
                            .h(px(22.))
                            .flex()
                            .justify_end()
                            .items_center()
                            .child(status),
                    )
                } else {
                    s.flex()
                        .items_center()
                        .gap_3()
                        .child(row.flex_1())
                        .child(status)
                }
            })
            .into_any_element()
    }
    pub(super) fn metadata_widths(&self, id: PanelId) -> [f32; 4] {
        let flatten = self.core.ws.panel(id).unwrap().tab().query.flatten;
        let available = self
            .panel_bounds
            .get(&id)
            .map(|b| f32::from(b.size.width))
            .unwrap_or(800.);
        let total = self
            .column_widths
            .iter()
            .skip(if flatten { 0 } else { 1 })
            .sum::<f32>();
        let scale = ((available - 170.) / total).clamp(0.3, 1.);
        self.column_widths.map(|width| width * scale)
    }
    pub(super) fn sort_header(&self, id: PanelId, cx: &mut Context<Self>) -> AnyElement {
        let widths = self.metadata_widths(id);
        let flatten = self.core.ws.panel(id).unwrap().tab().query.flatten;
        let mut header = div()
            .h(px(28.))
            .flex()
            .items_center()
            .gap_2()
            .px_3()
            .bg(color(self.core.theme.surface))
            .child(div().flex_1().min_w_0().child(self.button(
                "sort-name",
                "Name",
                CommandId::SortByName,
                cx,
            )));
        for (index, label, command) in [
            (0, "Folder", None),
            (1, "Modified", Some(CommandId::SortByModified)),
            (2, "Type", Some(CommandId::SortByType)),
            (3, "Size", Some(CommandId::SortBySize)),
        ] {
            if index == 0 && !flatten {
                continue;
            }
            let initial = self.column_widths[index];
            let mut column = div()
                .w(px(widths[index]))
                .flex_shrink_0()
                .flex()
                .items_center();
            column = column.child(if let Some(command) = command {
                div()
                    .flex_1()
                    .min_w_0()
                    .child(self.button(("sort", index), label, command, cx))
                    .into_any_element()
            } else {
                div().flex_1().child(label).into_any_element()
            });
            header = header.child(
                column.child(
                    div()
                        .id(("column-resize", index))
                        .w(px(4.))
                        .h(px(26.))
                        .cursor_col_resize()
                        .on_mouse_down(
                            MouseButton::Left,
                            cx.listener(move |this, event: &MouseDownEvent, _, cx| {
                                this.resize = Some(Resize::Column {
                                    index,
                                    start: f32::from(event.position.x),
                                    initial,
                                });
                                cx.stop_propagation();
                            }),
                        ),
                ),
            );
        }
        header.into_any_element()
    }
    pub(super) fn type_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let tab = self.core.ws.tab();
        let types = tab.query.types.clone();
        let mut rows = div()
            .id("types-scroll")
            .max_h(px(420.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_1();
        rows = rows.child(self.button("all-types", "Show all types", CommandId::ClearFilter, cx));
        for (index, (extension, count)) in tab.visible.type_counts.iter().enumerate() {
            let extension = extension.clone();
            let enabled = types
                .as_ref()
                .is_none_or(|types| types.contains(&extension));
            rows = rows.child(
                div()
                    .id(index)
                    .py_2()
                    .px_2()
                    .child(format!(
                        "{} {} · {}",
                        if enabled { "☑" } else { "☐" },
                        if extension.is_empty() {
                            "No extension"
                        } else if extension == "/" {
                            "Folders"
                        } else {
                            &extension
                        },
                        count
                    ))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        let tab = this.core.ws.tab_mut();
                        let all = tab
                            .visible
                            .type_counts
                            .iter()
                            .map(|(ext, _)| ext.clone())
                            .collect();
                        let types = tab.query.types.get_or_insert(all);
                        if !types.remove(&extension) {
                            types.insert(extension.clone());
                        }
                        tab.visible_dirty = true;
                        this.tick(cx);
                        cx.notify();
                    })),
            );
        }
        let content = div()
            .w(px(420.))
            .p_5()
            .rounded_lg()
            .bg(color(self.core.theme.popup))
            .flex()
            .flex_col()
            .gap_3()
            .child("Filter by file type")
            .child(rows)
            .child(
                div()
                    .id("close-types")
                    .px_3()
                    .py_2()
                    .child("Done")
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.modal = None;
                        this.focus.focus(w);
                        cx.notify();
                    })),
            );
        div()
            .absolute()
            .inset_0()
            .bg(rgba(0x00000088))
            .flex()
            .items_center()
            .justify_center()
            .child(content)
            .into_any_element()
    }
    pub(super) fn open_types(&mut self, cx: &mut Context<Self>) {
        self.modal = Some(Modal::Types);
        cx.notify();
    }
}
