//! Shared surfaces and command rows for egui menus.
use super::{Shared, glass, outside, theme, tips::Tip};
use crate::commands::CommandId;
use crate::native_menu::{Place, Side};
use egui::containers::menu::{MenuState, SubMenu};
use egui::{
    Align2, Atom, AtomExt, Button, Color32, FontId, Frame, Id, LayerId, Margin, Order, Popup,
    Response, ScrollArea, Shape, Stroke, Style, TextStyle, Ui, Vec2, Widget, WidgetText, vec2,
};
use egui_phosphor::regular as ph;

const MARGIN: i8 = 6;
const PADDING: f32 = 10.0;
const ROW_HEIGHT: f32 = 32.0;

pub fn style(style: &mut Style) {
    egui::containers::menu::menu_style(style);
    style.spacing.menu_margin = Margin::same(MARGIN);
    style.spacing.item_spacing.y = 1.0;
    style.spacing.button_padding = vec2(PADDING, 3.0);
    style.spacing.interact_size.y = ROW_HEIGHT;
    let v = &mut style.visuals;
    v.disabled_alpha = 1.0; // rows use the theme's muted foreground directly
    v.window_stroke = Stroke::new(1.0, theme::mix(v.window_stroke.color, v.text_color(), 0.09));
    v.widgets.noninteractive.bg_stroke = v.window_stroke;
    v.popup_shadow.blur = 18;
    v.popup_shadow.offset = [0, 5];
}

/// A popup can be wider than its trigger (especially a compact combo box).
/// Measure the rows against the viewport before egui fixes the popup's position.
fn measure_width<R>(ui: &mut Ui, add: impl FnOnce(&mut Ui) -> R) -> R {
    flat_rows(ui);
    if !ui.is_sizing_pass() {
        return add(ui);
    }
    let frame = Frame::menu(ui.style());
    let limit = (ui.ctx().content_rect().width() - frame.total_margin().sum().x).max(0.0);
    ui.set_max_width(limit);
    let result = add(ui);
    // The area and its scroll viewport round to device pixels independently.
    // Leave one pixel for that rounding so the widest label keeps its last glyph.
    ui.set_min_width((ui.min_rect().width().ceil() + 1.0 / ui.pixels_per_point()).min(limit));
    result
}

/// Returns the size of the menu if nothing is in its way.
fn contents(ui: &mut Ui, add: impl FnOnce(&mut Ui)) -> Vec2 {
    let around = Frame::menu(ui.style()).total_margin().sum();
    let height = (ui.ctx().content_rect().height() - around.y).max(0.0);
    ui.set_max_height(height);
    let rows = measure_width(ui, |ui| {
        let rows = ScrollArea::vertical().max_height(height).show(ui, add);
        room_for_bar(ui, rows.content_size.y > height);
        rows.content_size.y
    });
    around + vec2(ui.min_rect().width(), rows)
}

/// The scroll bar comes beside the rows only in the frame after they are measured.
fn room_for_bar(ui: &mut Ui, scrolls: bool) {
    if ui.is_sizing_pass() && scrolls {
        let bar = ui.spacing().scroll.allocated_width();
        ui.set_min_width(ui.min_rect().width() + bar);
    }
}

/// Only buttons are raised, not the rows of a menu.
pub fn flat_rows(ui: &mut Ui) {
    let Some(parts) = glass::parts(ui.ctx()) else {
        return;
    };
    let v = ui.visuals_mut();
    for row in [
        &mut v.widgets.hovered,
        &mut v.widgets.active,
        &mut v.widgets.open,
    ] {
        row.weak_bg_fill = parts.menu_row_hovered;
        row.bg_stroke = Stroke::NONE;
    }
    v.selection.bg_fill = v.widgets.open.weak_bg_fill;
    v.widgets.noninteractive.bg_stroke.color = parts.menu_line;
}

pub fn combo(ui: &mut Ui, combo: egui::ComboBox, add: impl FnOnce(&mut Ui)) {
    combo.popup_style(style.into()).show_ui(ui, |ui| {
        measure_width(ui, add);
        room_for_bar(ui, ui.min_rect().height() > ui.spacing().combo_height);
    });
}

pub fn popup(popup: Popup<'_>, add: impl FnOnce(&mut Ui)) {
    show(popup, Side::Below, 0.0, None, add);
}

/// One with more in it than rows, below the right end of its button. What is in it can change while
/// it is open. It never moves then, as it has room for `highest` from the start.
pub fn popover(popup: Popup<'_>, highest: f32, add: impl FnOnce(&mut Ui)) {
    const GAP: f32 = 6.0;
    let popup = popup.align(egui::RectAlign::BOTTOM_END).gap(GAP);
    show(popup, Side::BelowEnd, GAP, Some(highest.ceil()), add);
}

fn show(
    mut popup: Popup<'_>,
    side: Side,
    gap: f32,
    highest: Option<f32>,
    add: impl FnOnce(&mut Ui),
) {
    let (ctx, id, anchor) = (popup.ctx().clone(), popup.get_id(), popup.get_anchor());
    let show = || {
        // It is up as far as it ever has to be, in the window or in the room that it has outside.
        // (Else egui looks for another side each time that it gets too high.)
        if let (Some(highest), Some(button)) = (highest, anchor.rect(id, &ctx)) {
            let past = button.bottom() + gap + highest - ctx.content_rect().bottom();
            popup = popup.anchor(button.translate(vec2(0.0, -past.max(0.0))));
        }
        let shown = popup.style(style).show(|ui| contents(ui, add));
        shown.map(|menu| menu.inner)
    };
    // (where the pointer was is only known now)
    let place = |size| {
        Some(Place {
            beside: anchor.rect(id, &ctx)?,
            side,
            gap,
            size,
        })
    };
    let layer = LayerId::new(Order::Foreground, id);
    outside::show(&ctx, layer, None, highest, show, place);
}

pub fn context(response: &Response, add: impl FnOnce(&mut Ui)) {
    popup(Popup::context_menu(response), add);
}

pub fn separator(ui: &mut Ui) {
    ui.add(egui::Separator::default().horizontal().spacing(9.0));
}

pub struct Row<'a> {
    icon: &'a str,
    label: WidgetText,
    trailing: Option<WidgetText>,
    icon_color: Option<Color32>,
    danger: bool,
    selected: Option<bool>,
    about: String,
}

impl<'a> Row<'a> {
    pub fn new(icon: &'a str, label: impl Into<WidgetText>) -> Self {
        Self {
            icon,
            label: label.into(),
            trailing: None,
            icon_color: None,
            danger: false,
            selected: None,
            about: String::new(),
        }
    }

    pub fn choice(checked: bool, label: impl Into<WidgetText>) -> Self {
        Self::new(if checked { ph::CHECK } else { "" }, label).selected(checked)
    }

    pub fn trailing(mut self, text: impl Into<WidgetText>) -> Self {
        let text = text.into();
        self.trailing = (!text.text().is_empty()).then_some(text);
        self
    }

    pub fn icon_color(mut self, color: Color32) -> Self {
        self.icon_color = Some(color);
        self
    }

    pub fn destructive(mut self) -> Self {
        self.danger = true;
        self
    }

    pub fn selected(mut self, selected: bool) -> Self {
        self.selected = Some(selected);
        self
    }

    /// Its tooltip, which also has what is cut off in the row. (One that is added to the response would be a second one.)
    pub fn tip(mut self, about: impl Into<String>) -> Self {
        self.about = about.into();
        self
    }

    pub fn submenu(self, ui: &mut Ui, add: impl FnOnce(&mut Ui)) {
        let id = SubMenu::id_from_widget_id(ui.next_auto_id());
        let open = MenuState::from_ui(ui, |state, _| state.open_item == Some(id));
        let response = self.trailing(ph::CARET_RIGHT).show(ui, open);
        // (as `SubMenu` does it)
        let around = Frame::menu(ui.style()).total_margin().sum();
        let place = |size| {
            Some(Place {
                beside: response.interact_rect.expand2(vec2(0.0, around.y / 2.0)),
                side: Side::Right,
                // They touch: on a window between them, the pointer could give that the keyboard.
                // (The room is up to two points wider than what is in it.)
                gap: around.x / 2.0 - 2.0,
                size,
            })
        };
        let show = || {
            let shown = SubMenu::new().show(ui, &response, |ui| contents(ui, add));
            shown.map(|menu| menu.inner)
        };
        let layer = LayerId::new(Order::Foreground, id);
        outside::show(ui.ctx(), layer, Some(ui.layer_id()), None, show, place);
    }

    fn show(self, ui: &mut Ui, open: bool) -> Response {
        let v = ui.visuals();
        let muted = v.weak_text_color();
        let color = if !ui.is_enabled() {
            muted
        } else if self.danger {
            v.error_fg_color
        } else {
            v.text_color()
        };
        let icon_color = if self.danger || !ui.is_enabled() {
            color
        } else {
            // (a check mark is easy to see)
            let checked = self.selected == Some(true);
            self.icon_color
                .unwrap_or(if checked { color } else { muted })
        };
        let name = self.label.text().to_owned();
        // (an arrow there is only for the eyes)
        let is_icon = |c| ('\u{e000}'..='\u{f8ff}').contains(&c);
        let trailing = self.trailing.as_ref().map(|text| text.text().to_owned());
        let keys = trailing.filter(|text| !text.contains(is_icon));
        let more = keys.into_iter().chain([self.about.clone()]);
        let more = more.filter(|text| !text.is_empty()).collect::<Vec<_>>();
        let font = TextStyle::Button.resolve(ui.style());
        let icon_size = font.size.max(16.0);
        let slot = Id::new("menu-icon");
        let icon = Atom::custom(slot, vec2(icon_size, icon_size));
        let width = if ui.is_sizing_pass() {
            0.0
        } else {
            ui.available_width()
        };
        let mut button = Button::new((icon, self.label.color(color).atom_shrink(true)))
            .min_size(vec2(width, ROW_HEIGHT))
            .gap(PADDING)
            .corner_radius(v.menu_corner_radius - MARGIN as u8)
            .truncate();
        if let Some(text) = self.trailing {
            // Reserve room for the label even if a history path or user shortcut is very long.
            button = button.right_text(
                text.color(muted)
                    .atom_max_width(ui.available_width() * 0.45),
            );
        }
        if let Some(selected) = self.selected {
            button = button.selected(selected);
        }
        let hot = ui
            .ctx()
            .read_response(ui.next_auto_id())
            .is_some_and(|r| r.hovered() || r.has_focus() || r.is_pointer_button_down_on());
        if self.danger && ui.is_enabled() && hot {
            button = button.fill(v.error_fg_color.gamma_multiply(0.16));
        } else if open {
            button = button.fill(v.widgets.open.weak_bg_fill);
        } else if self.selected == Some(true) {
            // (not the color of chosen files: the text in it would need another color)
            button = button.fill(match self.icon {
                _ if hot => v.widgets.hovered.weak_bg_fill,
                // that says it already
                ph::CHECK => Color32::TRANSPARENT,
                _ => v.widgets.open.weak_bg_fill,
            });
        }
        let layer = ui.layer_id();
        let before = ui.ctx().graphics(|all| {
            let layer = all.get(layer);
            layer.map_or(0, |layer| layer.all_entries().len())
        });
        let row = button.atom_ui(ui);
        let mut about = self.about;
        if row.contains_pointer() {
            let mut cut = vec![];
            ui.ctx().graphics(|all| {
                let layer = all.get(layer).into_iter();
                for painted in layer.flat_map(|layer| layer.all_entries().skip(before)) {
                    if let Shape::Text(text) = &painted.shape
                        && text.galley.elided
                    {
                        cut.push(text.galley.text().to_owned());
                    }
                }
            });
            if !about.is_empty() {
                cut.push(about);
            }
            about = cut.join("\n");
        }
        if !self.icon.is_empty()
            && let Some(rect) = row.rect(slot)
        {
            ui.painter().text(
                rect.center(),
                Align2::CENTER_CENTER,
                self.icon,
                FontId::proportional(icon_size),
                icon_color,
            );
        }
        super::palette::follow_keyboard(&row);
        let response = row.response.called(&name).described(&more.join(", "));
        match open {
            true => response.tip_beside_menu(about),
            false => response.tip(about),
        }
    }
}

impl Widget for Row<'_> {
    fn ui(self, ui: &mut Ui) -> Response {
        self.show(ui, false)
    }
}

pub fn command(ui: &mut Ui, sh: &mut Shared, checked: Option<bool>, label: &str, cmd: CommandId) {
    let row = match checked {
        Some(on) => Row::choice(on, label),
        None => Row::new("", label),
    };
    if ui.add(row.trailing(sh.shortcut(cmd))).clicked() {
        sh.run(cmd);
        ui.close();
    }
}

pub fn select_value<T: PartialEq>(
    ui: &mut Ui,
    current: &mut T,
    option: T,
    label: impl Into<WidgetText>,
) {
    if ui.add(Row::choice(*current == option, label)).clicked() {
        *current = option;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::dialogs::no_lone_word;
    use egui::{Context, Event, Key, Layout, Pos2, RawInput, Rect, Shape, pos2};

    #[test]
    fn menu_measures_full_labels_and_keeps_keyboard_activation() {
        let ctx = Context::default();
        ctx.set_pixels_per_point(1.25);
        ctx.enable_accesskit();
        let screen = Rect::from_min_size(Pos2::ZERO, vec2(480.0, 200.0));
        let id = Id::new("test menu");
        let label = "Delete Permanently";
        let mut clicked = false;
        for frame in 0..5 {
            let input = RawInput {
                screen_rect: Some(screen),
                events: if frame == 4 {
                    vec![Event::Key {
                        key: Key::Enter,
                        physical_key: None,
                        pressed: true,
                        repeat: false,
                        modifiers: Default::default(),
                    }]
                } else {
                    Vec::new()
                },
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let menu = Popup::new(id, ctx.clone(), screen.left_top(), ui.layer_id())
                    .layout(Layout::top_down_justified(egui::Align::Min))
                    .open(true);
                popup(menu, |ui| {
                    let row = ui.add(
                        Row::new(ph::X_CIRCLE, label)
                            .destructive()
                            .trailing("Shift+Delete"),
                    );
                    if frame == 3 {
                        row.request_focus();
                    }
                    clicked |= row.clicked();
                    for i in 0..12 {
                        ui.add(Row::new("", format!("Item {i}")));
                    }
                    if frame >= 2 {
                        assert_eq!(row.rect.height(), ROW_HEIGHT);
                        assert!(ui.min_rect().height() > screen.height());
                    }
                });
            });
            output.textures_delta.clear();
            if frame >= 2 {
                let row_text = output
                    .shapes
                    .iter()
                    .find_map(|s| match &s.shape {
                        Shape::Text(text) if text.galley.text() == label => Some(text),
                        _ => None,
                    })
                    .expect("visible row");
                assert!(!row_text.galley.elided);
                let tree = output.platform_output.accesskit_update.as_ref().unwrap();
                assert!(
                    tree.nodes
                        .iter()
                        .any(|(_, node)| node.label().is_some_and(|s| s.contains(label)))
                );
                let menu = ctx.read_response(id).unwrap();
                assert!(
                    screen.expand(1.0).contains_rect(menu.rect),
                    "{:?}",
                    menu.rect
                );
            }
        }
        assert!(clicked);
    }

    #[test]
    fn a_check_mark_can_be_seen_in_each_theme() {
        for theme in theme::Theme::builtin() {
            let ctx = Context::default();
            let cfg = crate::config::Config {
                theme: match theme.dark {
                    true => crate::config::ThemeChoice::Dark,
                    false => crate::config::ThemeChoice::Light,
                },
                dark_scheme: theme.name.clone(),
                light_scheme: theme.name.clone(),
                ..Default::default()
            };
            let theme = theme::apply(&ctx, &cfg, &Default::default());
            let mut shapes = vec![];
            // (it fades in)
            for time in 0..4 {
                let input = RawInput {
                    time: Some(time.into()),
                    screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(320., 400.))),
                    ..Default::default()
                };
                let mut output = ctx.run_ui(input, |ui| {
                    let id = Id::new("test menu");
                    let menu = Popup::new(id, ctx.clone(), Pos2::ZERO, ui.layer_id()).open(true);
                    popup(menu, |ui| {
                        ui.add(Row::choice(true, "Sidebar"));
                    });
                });
                output.textures_delta.clear();
                shapes = output.shapes;
            }
            for text in [ph::CHECK, "Sidebar"] {
                // all that is painted there, one over the other
                let (mut below, mut color) = (theme.popup, None);
                let at = shapes.iter().find_map(|s| match &s.shape {
                    Shape::Text(t) if t.galley.text() == text => {
                        color = Some(t.galley.job.sections[0].format.color);
                        Some(t.visual_bounding_rect().center())
                    }
                    _ => None,
                });
                for shape in &shapes {
                    if let Shape::Rect(r) = &shape.shape
                        && r.rect.contains(at.unwrap())
                    {
                        below = below.blend(r.fill);
                    }
                }
                let contrast = crate::shell_theme::contrast(color.unwrap(), below);
                assert!(
                    contrast >= 4.5,
                    "{} {text}: {contrast} {color:?} {below:?}",
                    theme.name
                );
            }
        }
    }

    #[test]
    fn a_menu_beside_a_name_that_is_cut_off_leaves_it_its_tooltip() {
        const LONG: &str = "A folder of templates with a name that is too long for the window";
        let ctx = Context::default();
        let mut time = 0.;
        // the tooltips, and where the entry of the inner menu is
        let mut frame = |by: f64, at: Option<Pos2>| {
            time += by;
            let input = RawInput {
                time: Some(time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(320., 400.))),
                events: at.into_iter().map(Event::PointerMoved).collect(),
                ..Default::default()
            };
            let (mut tips, mut inner) = (vec![], None);
            let mut output = ctx.run_ui(input, |ui| {
                (tips, inner) = Default::default();
                let id = Id::new("test menu");
                let menu = Popup::new(id, ctx.clone(), Pos2::ZERO, ui.layer_id()).open(true);
                popup(menu, |ui| {
                    Row::new(ph::FOLDER, LONG).submenu(ui, |ui| {
                        inner = Some(ui.add(Row::new("", "Letter")).rect);
                    });
                    Row::new(ph::FOLDER, "Short").submenu(ui, |ui| {
                        inner = Some(ui.add(Row::new("", "Fax")).rect);
                    });
                });
                let count: usize = ctx.viewport(|now| {
                    let all = now.this_pass.tooltips.widget_tooltips.values();
                    all.map(|tips| tips.tooltip_count).sum()
                });
                tips.resize(count, String::new());
                let layers = ctx.memory(|memory| memory.layer_ids().collect::<Vec<_>>());
                ctx.graphics(|all| {
                    let layers = layers.iter().filter(|l| l.order == egui::Order::Tooltip);
                    let shapes = layers.filter_map(|layer| all.get(*layer));
                    for shape in shapes.flat_map(|layer| layer.all_entries()) {
                        if let Shape::Text(text) = &shape.shape {
                            tips[0].push_str(text.galley.text());
                        }
                    }
                });
            });
            output.textures_delta.clear();
            (tips, inner)
        };
        for _ in 0..3 {
            frame(0.05, None);
        }
        // (a short one doesn't need any)
        let row = pos2(100., 20.);
        for (at, by) in [(row + vec2(0., ROW_HEIGHT), 0.5), (row, 0.05)] {
            frame(1., Some(at));
            for _ in 0..3 {
                let (tips, inner) = frame(by, None);
                assert!(tips.is_empty() && inner.is_some(), "{tips:?}");
            }
        }
        // (nothing can be seen of it in its first frame)
        frame(0.5, None);
        for _ in 0..3 {
            let (tips, inner) = frame(0.5, None);
            assert_eq!(tips, [no_lone_word(&ctx, LONG)]);
            assert!(inner.is_some());
        }
        // it stays while the pointer moves there, but not in the menu beside it
        let (tips, inner) = frame(0.05, Some(row + vec2(5., 0.)));
        assert_eq!(tips, [no_lone_word(&ctx, LONG)]);
        frame(0.05, Some(inner.unwrap().center()));
        for _ in 0..3 {
            let (tips, inner) = frame(0.5, None);
            assert!(tips.is_empty() && inner.is_some(), "{tips:?}");
        }
    }

    #[test]
    fn a_long_list_has_room_for_its_scroll_bar() {
        let ctx = Context::default();
        crate::ui::theme::apply(&ctx, &Default::default(), &Default::default());
        let label = "The longest one of all of these names";
        let button = |pressed| Event::PointerButton {
            pos: pos2(20.0, 15.0),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        for frame in 0..8 {
            let input = RawInput {
                events: match frame {
                    1 => vec![Event::PointerMoved(pos2(20.0, 15.0)), button(true)],
                    2 => vec![button(false)],
                    _ => vec![],
                },
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(600.0, 600.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                combo(ui, egui::ComboBox::from_id_salt("combo"), |ui| {
                    ui.add(Row::new("", label));
                    for i in 0..40 {
                        ui.add(Row::new("", format!("Item {i}")));
                    }
                });
            });
            output.textures_delta.clear();
            if frame >= 6 {
                let mut texts = output.shapes.iter().filter_map(|s| match &s.shape {
                    Shape::Text(text) if text.galley.text() == label => {
                        Some((text.visual_bounding_rect(), s.clip_rect, text.galley.elided))
                    }
                    _ => None,
                });
                let (text, clip, elided) = texts.next().expect("the list is open");
                assert!(text.right() <= clip.right() && !elided, "{text:?} {clip:?}");
            }
        }
    }
}
