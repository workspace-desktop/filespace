use super::*;
use egui_phosphor::regular as ph;
use gpui_component::{
    button::{Button, ButtonVariants},
    menu::DropdownMenu,
};
impl Filespace {
    pub(super) fn panel_tabs(&self, id: PanelId, cx: &mut Context<Self>) -> AnyElement {
        let panel = self.core.ws.panel(id).unwrap();
        let mut tabs = div()
            .id(("pane-tabs", id.0 as usize))
            .h(px(38.))
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .bg(color(self.core.theme.surface))
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .on_mouse_down(MouseButton::Left, drag_window),
            );
        for (index, tab) in panel.tabs.iter().enumerate() {
            let active = index == panel.active;
            let drag = TabDrag {
                panel: id,
                index,
                title: tab.title(),
            };
            tabs = tabs.child(
                div()
                    .id(("tab", index))
                    .px_3()
                    .h(px(30.))
                    .flex()
                    .items_center()
                    .rounded(px(5.))
                    .when(active, |s| s.bg(color(self.core.theme.hover)))
                    .max_w(px(220.))
                    .min_w_0()
                    .child(div().truncate().child(tab.title()))
                    .on_drag(drag, |drag: &TabDrag, _, _, cx| cx.new(|_| drag.clone()))
                    .on_drop(cx.listener(move |this, drag: &TabDrag, w, cx| {
                        this.action(
                            Action::MoveTab {
                                from: drag.panel,
                                index: drag.index,
                                to: id,
                                to_index: index,
                            },
                            w,
                            cx,
                        )
                    }))
                    .on_mouse_down(
                        MouseButton::Middle,
                        cx.listener(move |this, _, w, cx| {
                            this.action(Action::CloseTabAt { panel: id, index }, w, cx)
                        }),
                    )
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.action(Action::ActivateTab { panel: id, index }, w, cx)
                    })),
            );
        }
        tabs = tabs
            .child(
                div()
                    .flex_1()
                    .h_full()
                    .on_mouse_down(MouseButton::Left, drag_window),
            )
            .child(
                gpui_component::button::Button::new("new-tab")
                    .ghost()
                    .label("+")
                    .tooltip("New tab")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.core.ws.focused = id;
                        this.command(CommandId::NewTab, w, cx);
                    })),
            );
        if self.core.ws.panels.len() > 1 {
            tabs = tabs.child(
                gpui_component::button::Button::new("close-split")
                    .ghost()
                    .label("×")
                    .tooltip("Close pane")
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.core.ws.focused = id;
                        this.command(CommandId::ClosePanel, w, cx);
                    })),
            );
        }
        tabs.min_w_0().overflow_hidden().into_any_element()
    }

    fn header_tabs(&self, node: &SplitNode, cx: &mut Context<Self>) -> AnyElement {
        match node {
            SplitNode::Leaf(id) => self.panel_tabs(*id, cx),
            SplitNode::Split {
                axis: Axis::Vertical,
                a,
                ..
            } => self.header_tabs(a, cx),
            SplitNode::Split { ratio, a, b, .. } => div()
                .flex()
                .size_full()
                .child(
                    div()
                        .min_w_0()
                        .flex_basis(px(0.))
                        .map(|mut s| {
                            s.style().flex_grow = Some(*ratio);
                            s
                        })
                        .child(self.header_tabs(a, cx)),
                )
                .child(
                    div()
                        .w(px(1.))
                        .h_full()
                        .flex_shrink_0()
                        .bg(color(self.core.theme.separator)),
                )
                .child(
                    div()
                        .min_w_0()
                        .flex_basis(px(0.))
                        .map(|mut s| {
                            s.style().flex_grow = Some(1. - ratio);
                            s
                        })
                        .child(self.header_tabs(b, cx)),
                )
                .into_any_element(),
        }
    }
    pub(super) fn titlebar(&self, cx: &mut Context<Self>) -> AnyElement {
        let view = cx.entity().downgrade();
        let menu = Button::new("app-menu")
            .ghost()
            .label(ph::LIST)
            .font_family("Phosphor")
            .text_size(px(18.))
            .tooltip("Main menu")
            .dropdown_menu_with_anchor(Corner::TopRight, move |mut menu, _, _| {
                for command in [
                    CommandId::NewTab,
                    CommandId::SplitRight,
                    CommandId::SplitBottom,
                    CommandId::ViewDetails,
                    CommandId::ViewList,
                    CommandId::ViewGrid,
                    CommandId::ViewTree,
                    CommandId::ViewColumns,
                    CommandId::ToggleSidebar,
                    CommandId::ToggleInspector,
                    CommandId::ToggleDiagnostics,
                    CommandId::CommandPalette,
                    CommandId::Options,
                    CommandId::Quit,
                ] {
                    menu = menu.item(menus::command_item(view.clone(), command));
                }
                menu
            });
        let sidebar = Button::new("sidebar-toggle")
            .ghost()
            .label(ph::SIDEBAR_SIMPLE)
            .font_family("Phosphor")
            .text_size(px(18.))
            .tooltip({
                let does = match self.core.cfg.show_sidebar {
                    true => "Hide sidebar",
                    false => "Show sidebar",
                };
                match crate::ui::shortcut_text(&self.core.cfg, CommandId::ToggleSidebar) {
                    keys if keys.is_empty() => does.to_owned(),
                    keys => format!("{does} ({keys})"),
                }
            })
            .on_click(cx.listener(|this, _, w, cx| this.command(CommandId::ToggleSidebar, w, cx)));
        let right = self.core.cfg.show_inspector
            && self.core.cfg.inspector_dock == crate::config::InspectorDock::Right;
        let controls = div()
            .h_full()
            .flex()
            .items_center()
            .justify_end()
            .gap_1()
            .px_2()
            .flex_shrink_0()
            .when(right, |s| s.w(px(self.core.cfg.inspector_size + 1.)))
            .when(right, |s| {
                s.child(
                    div()
                        .flex_1()
                        .h_full()
                        .on_mouse_down(MouseButton::Left, drag_window),
                )
            })
            .child(menu)
            .child(
                div()
                    .id("window-minimize")
                    .px_2()
                    .font_family("Phosphor")
                    .child(ph::MINUS)
                    .on_click(|_, w, _| w.minimize_window()),
            )
            .child(
                div()
                    .id("window-maximize")
                    .px_2()
                    .font_family("Phosphor")
                    .child(ph::SQUARE)
                    .on_click(|_, w, _| w.zoom_window()),
            )
            .child(
                div()
                    .id("window-close")
                    .size(px(26.))
                    .rounded_full()
                    .flex()
                    .items_center()
                    .justify_center()
                    .bg(color(self.core.theme.hover))
                    .font_family("Phosphor")
                    .child(ph::X)
                    .on_click(cx.listener(|this, _, w, cx| this.command(CommandId::Quit, w, cx))),
            );
        div()
            .when(self.window_rounded, |s| {
                s.rounded_tl(px(12.)).rounded_tr(px(12.))
            })
            .h(px(38.))
            .flex_shrink_0()
            .flex()
            .items_center()
            .bg(color(self.core.theme.surface))
            .child(
                div()
                    .w(px(if self.core.cfg.show_sidebar {
                        self.core.cfg.sidebar_width + 1.
                    } else {
                        40.
                    }))
                    .flex_shrink_0()
                    .h_full()
                    .flex()
                    .items_center()
                    .px_2()
                    .child(sidebar)
                    .child(
                        div()
                            .flex_1()
                            .h_full()
                            .on_mouse_down(MouseButton::Left, drag_window),
                    ),
            )
            .child(
                div()
                    .flex_1()
                    .min_w_0()
                    .h_full()
                    .child(self.header_tabs(&self.core.ws.root, cx)),
            )
            .child(controls)
            .into_any_element()
    }
}

/// Opaque client decorations still need resize hit areas at the outer window edges.
pub(super) fn resize_edges(window: &Window) -> Vec<AnyElement> {
    if window.is_maximized() || window.is_fullscreen() {
        return Vec::new();
    }
    use gpui::{CursorStyle as C, ResizeEdge as E};
    [
        E::Top,
        E::Bottom,
        E::Left,
        E::Right,
        E::TopLeft,
        E::TopRight,
        E::BottomLeft,
        E::BottomRight,
    ]
    .into_iter()
    .enumerate()
    .map(|(i, edge)| {
        let mut zone = div().id(("window-resize", i)).absolute();
        zone = match edge {
            E::Top => zone
                .top_0()
                .left(px(8.))
                .right(px(8.))
                .h(px(4.))
                .cursor(C::ResizeUpDown),
            E::Bottom => zone
                .bottom_0()
                .left(px(8.))
                .right(px(8.))
                .h(px(4.))
                .cursor(C::ResizeUpDown),
            E::Left => zone
                .left_0()
                .top(px(8.))
                .bottom(px(8.))
                .w(px(4.))
                .cursor(C::ResizeLeftRight),
            E::Right => zone
                .right_0()
                .top(px(8.))
                .bottom(px(8.))
                .w(px(4.))
                .cursor(C::ResizeLeftRight),
            E::TopLeft => zone
                .top_0()
                .left_0()
                .size(px(8.))
                .cursor(C::ResizeUpLeftDownRight),
            E::TopRight => zone
                .top_0()
                .right_0()
                .size(px(8.))
                .cursor(C::ResizeUpRightDownLeft),
            E::BottomLeft => zone
                .bottom_0()
                .left_0()
                .size(px(8.))
                .cursor(C::ResizeUpRightDownLeft),
            E::BottomRight => zone
                .bottom_0()
                .right_0()
                .size(px(8.))
                .cursor(C::ResizeUpLeftDownRight),
        };
        zone.on_mouse_down(MouseButton::Left, move |_, window, cx| {
            window.start_window_resize(edge);
            cx.stop_propagation();
        })
        .into_any_element()
    })
    .collect()
}

/// Empty header regions drag the window; controls keep their own click handlers.
pub(super) fn drag_window(event: &MouseDownEvent, window: &mut Window, cx: &mut App) {
    if event.click_count == 2 {
        window.zoom_window();
    } else {
        window.start_window_move();
    }
    cx.stop_propagation();
}

/// Only panes touching the top of the workspace share the window titlebar.
pub(super) fn on_top_edge(node: &SplitNode, id: PanelId) -> bool {
    match node {
        SplitNode::Leaf(leaf) => *leaf == id,
        SplitNode::Split {
            axis: Axis::Vertical,
            a,
            ..
        } => on_top_edge(a, id),
        SplitNode::Split { a, b, .. } => on_top_edge(a, id) || on_top_edge(b, id),
    }
}

#[cfg(test)]
mod tests {
    use super::on_top_edge;
    use crate::workspace::{Axis, PanelId, SplitNode};

    #[test]
    fn nested_splits_only_put_topmost_panes_in_window_header() {
        let leaf = |id| Box::new(SplitNode::Leaf(PanelId(id)));
        let tree = SplitNode::Split {
            axis: Axis::Horizontal,
            ratio: 0.5,
            a: Box::new(SplitNode::Split {
                axis: Axis::Vertical,
                ratio: 0.5,
                a: leaf(1),
                b: leaf(2),
            }),
            b: Box::new(SplitNode::Split {
                axis: Axis::Vertical,
                ratio: 0.5,
                a: leaf(3),
                b: leaf(4),
            }),
        };
        assert!(on_top_edge(&tree, PanelId(1)));
        assert!(on_top_edge(&tree, PanelId(3)));
        assert!(!on_top_edge(&tree, PanelId(2)));
        assert!(!on_top_edge(&tree, PanelId(4)));
    }
}
