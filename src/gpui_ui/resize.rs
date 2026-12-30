use super::*;
#[derive(Clone)]
pub(super) enum Resize {
    Sidebar,
    Inspector,
    Split(Vec<bool>),
    Column {
        index: usize,
        start: f32,
        initial: f32,
    },
}
impl Filespace {
    pub(super) fn resizing(
        &mut self,
        event: &MouseMoveEvent,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if event.pressed_button != Some(MouseButton::Left) {
            self.resize = None;
            return;
        }
        let Some(resize) = self.resize.clone() else {
            return;
        };
        match resize {
            Resize::Sidebar => {
                self.core.cfg.sidebar_width = f32::from(event.position.x).clamp(140., 480.);
                self.core.native_config_changed();
            }
            Resize::Inspector => {
                let value = if self.core.cfg.inspector_dock == crate::config::InspectorDock::Bottom
                {
                    window.viewport_size().height - event.position.y
                } else {
                    window.viewport_size().width - event.position.x
                };
                self.core.cfg.inspector_size = f32::from(value).clamp(180., 900.);
                self.core.native_config_changed();
            }
            Resize::Column {
                index,
                start,
                initial,
            } => {
                self.column_widths[index] =
                    (initial + f32::from(event.position.x) - start).clamp(45., 600.)
            }
            Resize::Split(path) => {
                if let Some(bounds) = self.split_bounds.get(&path) {
                    let mut node = &mut self.core.ws.root;
                    for second in path {
                        if let SplitNode::Split { a, b, .. } = node {
                            node = if second { b } else { a };
                        } else {
                            return;
                        }
                    }
                    if let SplitNode::Split { axis, ratio, .. } = node {
                        let (offset, length) = if *axis == Axis::Horizontal {
                            (event.position.x - bounds.origin.x, bounds.size.width)
                        } else {
                            (event.position.y - bounds.origin.y, bounds.size.height)
                        };
                        *ratio = (f32::from(offset) / f32::from(length)).clamp(0.15, 0.85);
                    }
                }
            }
        }
        cx.notify();
    }
    pub(super) fn resize_bar(
        &self,
        kind: Resize,
        vertical: bool,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        div()
            .id(match &kind {
                Resize::Sidebar => "sidebar-resize",
                Resize::Inspector => "inspector-resize",
                Resize::Split(_) => "split-resize",
                Resize::Column { .. } => "column-resize",
            })
            .relative()
            .flex_shrink_0()
            .when(vertical, |s| s.w(px(1.)).h_full())
            .when(!vertical, |s| s.h(px(1.)).w_full())
            .bg(color(self.core.theme.separator))
            // Keep a generous invisible hit target without painting a thick gutter.
            .child(gpui::deferred(
                div()
                    .absolute()
                    .when(vertical, |s| {
                        s.left(px(-3.))
                            .top_0()
                            .w(px(7.))
                            .h_full()
                            .cursor_col_resize()
                    })
                    .when(!vertical, |s| {
                        s.top(px(-3.))
                            .left_0()
                            .h(px(7.))
                            .w_full()
                            .cursor_row_resize()
                    })
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, _, _, cx| {
                            this.resize = Some(kind.clone());
                            cx.stop_propagation();
                        }),
                    ),
            ))
            .into_any_element()
    }
}
