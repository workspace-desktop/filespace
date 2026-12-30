//! Tooltips where egui alone shows none, two, or the wrong one.
//!
//! A label that is cut off (`egui::Label::truncate`) shows all of its text by itself. One with another tooltip needs
//! `show_tooltip_when_elided(false)`, or both of them appear.

use egui::{Galley, Rect, Response, WidgetText};

pub trait Tip {
    /// Whether the pointer is on a button inside of this item. egui would keep the tooltip of the item open there, and
    /// not show the one of the button.
    fn is_covered(&self) -> bool;
    /// A tooltip that leaves room for those of buttons inside, and also says what a button does while it is switched off.
    fn tip(self, text: impl Into<WidgetText>) -> Response;
    /// All of the text that is painted at `rect` in this item if it is cut off, while the pointer is there.
    fn tip_if_cut(&self, rect: Rect, text: &Galley);
}

impl Tip for Response {
    fn is_covered(&self) -> bool {
        self.enabled() && self.contains_pointer() && !self.hovered()
    }

    fn tip(self, text: impl Into<WidgetText>) -> Response {
        if self.is_covered() {
            return self;
        }
        let text = text.into();
        self.on_hover_text(text.clone())
            .on_disabled_hover_text(text)
    }

    fn tip_if_cut(&self, rect: Rect, text: &Galley) {
        if text.elided && self.ctx.rect_contains_pointer(self.layer_id, rect) {
            self.clone().tip(text.text());
        }
    }
}
