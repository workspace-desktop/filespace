//! Tooltips where egui alone shows none, two, or the wrong one.
//!
//! A label that is cut off (`egui::Label::truncate`) shows all of its text by itself, and that can end with a single word:
//! [`one_line`] is for those. One with another tooltip needs `show_tooltip_when_elided(false)`, or both of them appear.

use crate::ui::{dialogs, outside};
use egui::accesskit::{Node, Role};
use egui::epaint::TextShape;
use egui::text_selection::LabelSelectionState;
use egui::{
    Galley, Label, Rect, Response, Stroke, Tooltip, Ui, Widget, WidgetInfo, WidgetText, WidgetType,
};

pub trait Tip {
    /// Whether the pointer is on something else in the place of this item: a button inside of it, or what hides a part of
    /// it, such as the header of a list. egui would keep the tooltip of the item open there, and not show the other one.
    fn is_covered(&self) -> bool;
    /// A tooltip that leaves room for those of buttons inside, and also says what a button does while it is switched off.
    /// None without a text. It is also the name for screen readers, if there is no other.
    fn tip(self, text: impl Into<WidgetText>) -> Response;
    /// The same for the row of a menu whose own menu is open beside it. (egui shows no tooltips behind a menu.)
    fn tip_beside_menu(self, text: impl Into<WidgetText>) -> Response;
    /// All of the text that is painted at `rect` in this item if it is cut off, while the pointer is there.
    fn tip_if_cut(&self, rect: Rect, text: &Galley);
    /// Like `on_hover_text`, with the last two words kept together. The item gets no name from it.
    fn hover_text(self, text: &str) -> Response;
    /// The same while the item is switched off.
    fn disabled_hover_text(self, text: &str) -> Response;
    /// What a screen reader says for a button that is only an icon, or for a field, if there is no name yet.
    fn named(self, name: &str) -> Response;
    /// What a screen reader says instead of the text on a button, which has an icon or its keys in it.
    fn called(self, name: &str) -> Response;
    /// What a screen reader says after the name.
    fn described(self, text: &str) -> Response;
    /// The same for a row whose icon is a check box or a radio button (`role`), and shows whether it is `on`.
    fn shows(self, role: Role, on: bool) -> Response;
}

/// Whether there is a tooltip already: the pointer can be on the edge of two items, and two lines of one can overlap with
/// a large font. (egui only looks at the frame before this one, so both would open at once, and stay.)
fn is_second(item: &Response) -> bool {
    let has_one = item.ctx.viewport(|now| {
        let layer = now.this_pass.layers.get(&item.layer_id);
        layer.is_some_and(|layer| layer.widget_with_tooltip.is_some())
    });
    has_one && !item.ctx.memory(|memory| memory.everything_is_visible())
}

/// Whether a screen reader has something to say: the icons are letters without a meaning.
fn says_something(name: &str) -> bool {
    name.contains(|c: char| !c.is_whitespace() && !('\u{e000}'..='\u{f8ff}').contains(&c))
}

/// Give a button or a field this name, if it has none.
fn give_name(node: &mut Node, name: &str) {
    // (the name of a text is what it says)
    let needs_one = !matches!(
        node.role(),
        Role::Unknown | Role::Label | Role::GenericContainer
    );
    if needs_one && !node.label().is_some_and(says_something) && !name.is_empty() {
        node.set_label(name);
    }
}

/// Everything in `add` that has no name for screen readers gets this one: the fields of a setting.
pub fn name_all<R>(ui: &mut Ui, name: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    for_all(ui, add, |node| give_name(node, name))
}

/// The names of everything in `add` say at the end which of several alike it belongs to.
pub fn tell_apart<R>(ui: &mut Ui, which: &str, add: impl FnOnce(&mut Ui) -> R) -> R {
    for_all(ui, add, |node| {
        if let Some(name) = node.label().filter(|name| says_something(name)) {
            node.set_label(format!("{name}, {which}"));
        }
    })
}

/// `change` is for what a screen reader knows of each item in `add` that can be used, or that is switched off.
fn for_all<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R, change: impl Fn(&mut Node)) -> R {
    let (ctx, layer) = (ui.ctx().clone(), ui.layer_id());
    let drawn = |from| {
        ctx.viewport(|now| {
            let Some(said) = &now.this_pass.accesskit_state else {
                return vec![];
            };
            let is_off = |id| said.nodes.get(id).is_some_and(Node::is_disabled);
            let all = now.this_pass.widgets.get_layer(layer).skip(from);
            all.filter(|item| item.sense.interactive() || is_off(&item.id))
                .map(|item| item.id)
                .collect::<Vec<_>>()
        })
    };
    let before = ctx.viewport(|now| now.this_pass.widgets.get_layer(layer).count());
    let result = add(ui);
    for id in drawn(before) {
        ctx.accesskit_node_builder(id, &change);
    }
    result
}

fn show(item: &Response, text: WidgetText) {
    if text.is_empty() || item.is_covered() || is_second(item) {
        return;
    }
    let text = no_lone_word(item, text);
    outside::tooltip(item, |item| {
        let item = item.clone();
        match item.enabled() {
            true => item.on_hover_text(text),
            false => item.on_disabled_hover_text(text),
        };
    });
}

/// See [`dialogs::no_lone_word`]. Only a tooltip that can show needs that.
fn no_lone_word(item: &Response, text: WidgetText) -> WidgetText {
    match text {
        WidgetText::Text(text) if item.contains_pointer() => {
            dialogs::no_lone_word(&item.ctx, &text).into()
        }
        text => text,
    }
}

impl Tip for Response {
    fn is_covered(&self) -> bool {
        let pointer = self.ctx.input(|i| i.pointer.hover_pos());
        let is_reached = match self.enabled() {
            true => self.hovered(),
            false => self.contains_pointer(),
        };
        !is_reached && pointer.is_some_and(|at| self.rect.contains(at))
    }

    fn tip(self, text: impl Into<WidgetText>) -> Response {
        let text = text.into();
        let item = self.named(text.text());
        show(&item, text);
        item
    }

    fn tip_beside_menu(self, text: impl Into<WidgetText>) -> Response {
        let text = text.into();
        if text.is_empty() || !self.contains_pointer() || is_second(&self) {
            return self;
        }
        let delay = self.ctx.global_style().interaction.tooltip_delay;
        let rested = self.ctx.input(|i| i.pointer.time_since_last_movement());
        if rested < delay && !self.is_tooltip_open() {
            self.ctx.request_repaint_after_secs(delay - rested);
            return self;
        }
        let text = no_lone_word(&self, text);
        outside::tooltip(&self, |item| {
            let mut tooltip = Tooltip::for_widget(item);
            tooltip.popup = tooltip.popup.open(true);
            tooltip.show(|ui| {
                // (as `on_hover_text` does)
                ui.set_max_width(ui.spacing().tooltip_width);
                ui.label(text);
            });
        });
        self
    }

    fn tip_if_cut(&self, rect: Rect, text: &Galley) {
        if text.elided && self.ctx.rect_contains_pointer(self.layer_id, rect) {
            show(self, text.text().into());
        }
    }

    fn hover_text(self, text: &str) -> Response {
        let text = no_lone_word(&self, text.into());
        self.on_hover_text(text)
    }

    fn disabled_hover_text(self, text: &str) -> Response {
        let text = no_lone_word(&self, text.into());
        self.on_disabled_hover_text(text)
    }

    fn named(self, name: &str) -> Response {
        self.ctx.accesskit_node_builder(self.id, |node| {
            if node.role() == Role::Unknown && self.sense.senses_click() {
                node.set_role(Role::Button);
            }
            give_name(node, name);
        });
        self
    }

    fn called(self, name: &str) -> Response {
        self.ctx
            .accesskit_node_builder(self.id, |node| node.set_label(name));
        self
    }

    fn described(self, text: &str) -> Response {
        if !text.is_empty() {
            let say = |node: &mut Node| node.set_description(text);
            self.ctx.accesskit_node_builder(self.id, say);
        }
        self
    }

    fn shows(self, role: Role, on: bool) -> Response {
        self.ctx.accesskit_node_builder(self.id, |node| {
            node.set_role(role);
            node.set_toggled(on.into());
        });
        self
    }
}

/// A label of one line. If it is cut off, a tooltip shows all of it. egui's own one can end with a single word, and only its
/// layout knows whether the label is cut off, so this also paints the label, as egui does. (`Label::selectable` and
/// `Label::show_tooltip_when_elided` have no effect here.)
pub fn one_line(label: Label) -> impl Widget {
    |ui: &mut Ui| {
        let (at, text, label) = label.truncate().layout_in_ui(ui);
        label.widget_info(|| WidgetInfo::labeled(WidgetType::Label, ui.is_enabled(), text.text()));
        if !ui.is_rect_visible(label.rect) {
            return label;
        }
        let color = ui.visuals().text_color();
        let underline = match label.has_focus() || label.highlighted() {
            true => Stroke::new(1.0, color),
            false => Stroke::NONE,
        };
        if ui.style().interaction.selectable_labels {
            let text = text.clone();
            LabelSelectionState::label_text_selection(ui, &label, at, text, color, underline);
        } else {
            let text = TextShape::new(at, text.clone(), color);
            ui.painter().add(text.with_underline(underline));
        }
        match text.elided {
            true => label.hover_text(text.text()),
            false => label,
        }
    }
}

/// What the only tooltip of an item says: `about`, and before it all of `text` if that is cut off.
pub fn with_cut(text: &Galley, about: &str) -> String {
    match (text.elided, about) {
        (true, "") => text.text().to_owned(),
        (true, _) if !about.contains(text.text()) => format!("{}\n{about}", text.text()),
        _ => about.to_owned(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Event, FontId, Pos2, Sense, pos2, vec2};

    /// The tooltips after the pointer has rested at one place after another. An item is there, with two lines that are cut
    /// off and overlap, and its upper half is hidden.
    fn tips_at(is_on: bool, places: &[Pos2]) -> Vec<Vec<String>> {
        let item = Rect::from_min_size(pos2(20., 20.), vec2(100., 40.));
        let ctx = egui::Context::default();
        let mut time = 0.;
        let mut frame = |event: Option<Event>| {
            time += 1.;
            let input = egui::RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(400., 300.))),
                events: event.into_iter().collect(),
                ..Default::default()
            };
            let mut tips = vec![];
            let mut output = ctx.run_ui(input, |ui| {
                ui.set_clip_rect(item.with_min_y(item.center().y));
                if !is_on {
                    ui.disable();
                }
                let row = ui.interact(item, ui.id().with("item"), Sense::click());
                for (n, (top, bottom)) in [(20., 50.), (45., 60.)].into_iter().enumerate() {
                    let text = format!("line {n} is longer than the item is wide");
                    let mut job = egui::text::LayoutJob::simple_singleline(
                        text,
                        FontId::default(),
                        egui::Color32::WHITE,
                    );
                    job.wrap = egui::text::TextWrapping::truncate_at_width(100.);
                    let text = ui.painter().layout_job(job);
                    row.tip_if_cut(item.with_min_y(top).with_max_y(bottom), &text);
                }
                let count = ui.ctx().viewport(|now| {
                    let all = &now.this_pass.tooltips.widget_tooltips;
                    all.get(&row.id).map_or(0, |tips| tips.tooltip_count)
                });
                tips.clear();
                for n in 0..count {
                    let id = Tooltip::tooltip_id(row.id, n);
                    let layer = egui::LayerId::new(egui::Order::Tooltip, id);
                    ui.ctx().graphics(|all| {
                        for shape in all.get(layer).into_iter().flat_map(|l| l.all_entries()) {
                            if let egui::Shape::Text(text) = &shape.shape {
                                tips.push(text.galley.text()[..6].to_owned());
                            }
                        }
                    });
                }
            });
            output.textures_delta.clear();
            tips
        };
        let mut rest = |at: &Pos2| {
            frame(Some(Event::PointerMoved(*at)));
            frame(None);
            frame(None)
        };
        places.iter().map(&mut rest).collect()
    }

    #[test]
    fn lines_that_overlap_have_one_tooltip() {
        for is_on in [true, false] {
            let tips = tips_at(is_on, &[pos2(50., 42.), pos2(50., 47.), pos2(50., 55.)]);
            assert_eq!(tips, [["line 0"], ["line 0"], ["line 1"]], "{is_on}");
        }
    }

    #[test]
    fn what_is_cut_off_comes_first_and_only_once() {
        let ctx = egui::Context::default();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            for (width, about, tip) in [
                (40., "", "a long name"),
                (40., "why", "a long name\nwhy"),
                (40., "/folder/a long name", "/folder/a long name"),
                (400., "why", "why"),
                (400., "", ""),
            ] {
                let mut job = egui::text::LayoutJob::simple_singleline(
                    "a long name".into(),
                    FontId::default(),
                    egui::Color32::WHITE,
                );
                job.wrap = egui::text::TextWrapping::truncate_at_width(width);
                assert_eq!(with_cut(&ui.painter().layout_job(job), about), tip);
            }
        });
        output.textures_delta.clear();
    }

    #[test]
    fn a_label_that_is_cut_off_shows_all_of_it() {
        let at = pos2(12., 15.);
        let long = "Moving “Summer holiday pictures” to Trash";
        for (size, text) in [
            (13., long),
            (28., long),
            (13., "two\nlines"),
            (13., "short"),
        ] {
            let ctx = egui::Context::default();
            ctx.global_style_mut(|style| {
                style.interaction.tooltip_delay = 0.;
                for font in style.text_styles.values_mut() {
                    font.size = size;
                }
            });
            let mut time = 0.;
            let mut seen = [0, 0];
            for width in (20..660).step_by(5) {
                let mut output = egui::FullOutput::default();
                for n in 0..3 {
                    time += 1.;
                    let input = egui::RawInput {
                        time: Some(time),
                        screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(1000., 600.))),
                        events: vec![Event::PointerMoved(at + vec2(n as f32, 0.))],
                        ..Default::default()
                    };
                    output.textures_delta.clear();
                    output = ctx.run_ui(input, |ui| {
                        ui.add_space(10.);
                        ui.set_max_width(width as f32);
                        ui.add(one_line(Label::new(text)));
                    });
                }
                output.textures_delta.clear();
                let drawn = output.shapes.iter().filter_map(|drawn| match &drawn.shape {
                    egui::Shape::Text(text) => Some(&text.galley),
                    _ => None,
                });
                let drawn: Vec<_> = drawn.collect();
                let (label, tips) = drawn.split_first().unwrap();
                let tips: Vec<_> = tips.iter().map(|tip| tip.text()).collect();
                let all = dialogs::no_lone_word(&ctx, text);
                let expected = if label.elided {
                    vec![all.as_str()]
                } else {
                    vec![]
                };
                assert_eq!(tips, expected, "{size} {width}");
                assert!(
                    dialogs::bad_last_lines(&output.shapes).is_empty(),
                    "{size} {width}"
                );
                seen[usize::from(label.elided)] += 1;
            }
            assert!(seen[1] > 0 || text == "short", "{text}: {seen:?}");
            assert!(seen[0] > 0 || text.contains('\n'), "{text}: {seen:?}");
        }
    }

    #[test]
    fn a_tooltip_closes_where_its_item_is_hidden() {
        for is_on in [true, false] {
            let tips = tips_at(is_on, &[pos2(50., 42.), pos2(50., 30.)]);
            assert_eq!(tips, [vec!["line 0"], vec![]], "{is_on}");
        }
    }
}
