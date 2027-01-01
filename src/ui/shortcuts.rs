//! All keys in a window of their own: those that run a command, as the person has them, and those
//! that only work in the list of files.

use crate::commands::{Chord, CommandId};
use crate::config::Config;
use crate::ui::options::{Category, OptionsState};
use crate::ui::palette::{
    ListRoom, chip_width, follow_keyboard, paint_chip, plain_job, search_field, take_key,
};
use crate::ui::tips::{Tip, with_cut};
use crate::ui::{Popup, Shared, Theme, dialogs, glass};
use egui::{
    Align2, Event, FocusDirection, Id, Key, Rect, Response, RichText, Sense, Stroke, TextStyle, Ui,
    WidgetInfo, WidgetType, vec2,
};
use egui_phosphor::regular as ph;

/// The name of a section and the room around it are about as high as this many lines.
const HEADING: f32 = 1.6;
/// With less room than this, one column is easier to read.
const TWO_COLUMNS: f32 = 680.0;

/// All four of them.
const ARROWS: &str = "Arrow keys";

/// What the keys do in the list of files, unless they are set for a command. These can't be changed.
const IN_FILES: &[(&str, &str, &[&str])] = &[
    ("Go to another item", "", &["Arrow keys"]),
    (
        "Select several",
        "Everything from the item where you started",
        &["Shift+Arrow keys"],
    ),
    ("First and last item", "", &["Home", "End"]),
    ("One page up and down", "", &["PageUp", "PageDown"]),
    (
        "Find an item",
        "Only what matches stays. With free placement, the first item that begins with it is selected.",
        &["Type its name"],
    ),
    ("Clear the filter, then the selection", "", &["Escape"]),
];

#[derive(Default)]
pub struct State {
    search: String,
    opened: bool,
    /// Where the shortcuts are that can be changed.
    rows: Vec<(Id, Rect)>,
}

/// What some keys do.
struct Line {
    label: &'static str,
    about: &'static str,
    keys: Vec<String>,
    /// The command they run.
    id: Option<CommandId>,
}

struct Section {
    name: &'static str,
    lines: Vec<Line>,
}

impl Section {
    /// In lines.
    fn height(&self) -> f32 {
        HEADING + self.lines.len() as f32
    }
}

fn line_height(ctx: &egui::Context) -> f32 {
    let font = TextStyle::Body.resolve(&ctx.global_style());
    let text = ctx.fonts_mut(|fonts| fonts.row_height(&font));
    (text.ceil() + 4.0).max(26.0)
}

/// The keys that there are for `search`: each of its words is in the name, the section or the keys.
fn sections(cfg: &Config, search: &str) -> Vec<Section> {
    let words: Vec<String> = search.split_whitespace().map(str::to_lowercase).collect();
    let mut all: Vec<Section> = Vec::new();
    let mut add = |name, line: Line| {
        let text = format!("{name} {} {}", line.label, line.keys.join(" ")).to_lowercase();
        if line.keys.is_empty() || !words.iter().all(|word| text.contains(word)) {
            return;
        }
        match all.iter_mut().find(|section| section.name == name) {
            Some(section) => section.lines.push(line),
            None => all.push(Section {
                name,
                lines: vec![line],
            }),
        }
    };
    let used = cfg.keymap.bindings();
    let is_free = |key: &str| {
        let chord = Chord::parse(key);
        !used.iter().any(|(used, _)| Some(used) == chord.as_ref())
    };
    let free = |key: &&str| {
        let arrows = key.strip_suffix(ARROWS);
        let mut all = match arrows {
            Some(held) => ["Up", "Down", "Left", "Right"]
                .map(|key| format!("{held}{key}"))
                .to_vec(),
            None => vec![key.to_string()],
        };
        let number = all.len();
        all.retain(|key| is_free(key));
        match arrows {
            Some(_) if all.len() == number => vec![key.to_string()],
            _ => all,
        }
    };
    for &(label, about, keys) in IN_FILES {
        let line = Line {
            label,
            about,
            keys: keys.iter().flat_map(free).collect(),
            id: None,
        };
        add("In the list of files", line);
    }
    for &id in CommandId::ALL {
        let line = Line {
            label: id.label(),
            about: id.description(),
            keys: cfg.keymap.working_keys(id),
            id: Some(id),
        };
        add(id.category(), line);
    }
    all
}

/// How many of the sections are in the first of two columns, so that both are about as high.
fn first_column(sections: &[Section]) -> usize {
    let height = |sections: &[Section]| sections.iter().map(Section::height).sum::<f32>();
    let highest = |n: &usize| height(&sections[..*n]).max(height(&sections[*n..]));
    let all = 0..=sections.len();
    all.min_by(|a, b| highest(a).total_cmp(&highest(b)))
        .unwrap_or_default()
}

/// The nearest of `rows` in this direction from the one at `from`.
fn next_row(rows: &[(Id, Rect)], from: Rect, way: Key) -> Option<Id> {
    let same_column = |to: &Rect| to.left() == from.left();
    let is_there = |(_, to): &&(Id, Rect)| match way {
        Key::ArrowUp => same_column(to) && to.top() < from.top(),
        Key::ArrowDown => same_column(to) && to.top() > from.top(),
        Key::ArrowLeft => to.left() < from.left(),
        _ => to.left() > from.left(),
    };
    let far = |(_, to): &&(Id, Rect)| to.center().distance_sq(from.center());
    let there = rows.iter().filter(is_there);
    Some(there.min_by(|a, b| far(a).total_cmp(&far(b)))?.0)
}

/// The next press of an arrow key, if none for the button comes before it.
fn take_arrow(ctx: &egui::Context) -> Option<Key> {
    ctx.input_mut(|i| {
        let pressed = |event: &Event| match event {
            Event::Key {
                key:
                    key @ (Key::ArrowUp
                    | Key::ArrowDown
                    | Key::ArrowLeft
                    | Key::ArrowRight
                    | Key::Enter
                    | Key::Space),
                pressed: true,
                ..
            } => Some(*key),
            _ => None,
        };
        let mut all = i.events.iter().enumerate();
        let (at, key) = all.find_map(|(at, event)| Some((at, pressed(event)?)))?;
        if matches!(key, Key::Enter | Key::Space) {
            return None;
        }
        i.events.remove(at);
        Some(key)
    })
}

/// The arrow keys lead from one shortcut to the next. (egui would also go to what is behind the window, if that is nearer,
/// and nothing there can have the keyboard.)
fn arrow_keys(ctx: &egui::Context, rows: &[(Id, Rect)], field: Id) {
    loop {
        let now = ctx.memory(|m| m.focused());
        let Some(&(_, from)) = rows.iter().find(|(id, _)| Some(*id) == now) else {
            return;
        };
        let Some(way) = take_arrow(ctx) else { return };
        let above = (way == Key::ArrowUp).then_some(field);
        let to = next_row(rows, from, way).or(above);
        ctx.memory_mut(|m| {
            m.move_focus(FocusDirection::None);
            if let Some(to) = to {
                m.request_focus(to);
            }
        });
    }
}

/// The options with the keys, those of `id` or all of them.
fn change(sh: &mut Shared, id: Option<CommandId>) {
    let mut options = OptionsState::new(sh.cfg);
    options.category = Category::KeyBindings;
    options.reveal = id;
    *sh.open_popup = Some(Popup::Options(Box::new(options)));
}

/// Returns false when the window should close.
pub fn show(ctx: &egui::Context, state: &mut State, sh: &mut Shared) -> bool {
    if !take_key(ctx, Key::Escape).is_empty() {
        return false;
    }
    let theme = sh.theme.clone();
    let id = Id::new("filespace_shortcuts");
    let field = id.with("search");
    let width = (ctx.content_rect().width() - 48.0).min(880.0);
    let room = ListRoom::new(ctx, id);
    let list_height = room.height.min(620.0);
    let line = line_height(ctx);
    arrow_keys(ctx, &std::mem::take(&mut state.rows), field);
    // (the keyboard stays in the field, so these are free)
    let mut scroll = 0.0;
    if ctx.memory(|m| m.has_focus(field)) {
        for (key, by) in [
            (Key::ArrowDown, line * 2.0),
            (Key::ArrowUp, line * -2.0),
            (Key::PageDown, list_height - line),
            (Key::PageUp, line - list_height),
        ] {
            scroll += take_key(ctx, key).len() as f32 * by;
        }
        // (the field would keep it, as it does in lists where Tab takes the chosen row)
        for modifiers in take_key(ctx, Key::Tab) {
            let way = match modifiers.shift {
                true => FocusDirection::Previous,
                false => FocusDirection::Next,
            };
            ctx.memory_mut(|m| m.move_focus(way));
        }
    }
    let all = sections(sh.cfg, &state.search);
    let mut close = false;
    let mut chosen = None;
    let (_, outside) = super::palette::dialog_shell(ctx, id, &theme, width, |ui| {
        dialogs::title_row(ui, &theme, ph::KEYBOARD, "Keyboard Shortcuts", theme.accent);
        let first = !std::mem::replace(&mut state.opened, true);
        let hint = "Search shortcuts…";
        search_field(ui, &theme, field, &mut state.search, hint, first);
        ui.add_space(6.0);
        let width = ui.available_width();
        egui::ScrollArea::vertical()
            .id_salt("shortcuts")
            .max_height(list_height)
            .min_scrolled_height(list_height)
            // (or the window would jump while something is typed)
            .auto_shrink([false, false])
            .show(ui, |ui| {
                if scroll != 0.0 {
                    ui.scroll_with_delta(vec2(0.0, -scroll));
                }
                if all.is_empty() {
                    super::palette::no_matches_row(ui, &theme, "No matching shortcuts");
                }
                let mut column = |ui: &mut Ui, sections: &[Section]| {
                    ui.spacing_mut().item_spacing.y = 0.0;
                    for section in sections {
                        if let Some(id) = show_section(ui, &theme, section, &mut state.rows) {
                            chosen = Some(id);
                        }
                    }
                };
                if width < TWO_COLUMNS {
                    column(ui, &all);
                } else {
                    let (left, right) = all.split_at(first_column(&all));
                    ui.spacing_mut().item_spacing.x = 20.0;
                    ui.columns(2, |columns| {
                        column(&mut columns[0], left);
                        column(&mut columns[1], right);
                    });
                }
            });
        ui.add_space(10.0);
        dialogs::button_row(ui, |ui| {
            let button = dialogs::accent_button("Close", theme.accent, theme.on_accent);
            close = ui.add(button).clicked();
            if ui.button("Change Shortcuts…").clicked() {
                chosen = Some(None);
            }
            ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                let hint = RichText::new("Click a shortcut to change it").small();
                ui.add(egui::Label::new(hint.color(theme.text_dim)).truncate());
            });
        });
        room.measure(ui, list_height);
    });
    if let Some(id) = chosen {
        change(sh, id);
        return false;
    }
    !(close || outside)
}

/// Returns the command whose keys should be changed.
fn show_section(
    ui: &mut Ui,
    theme: &Theme,
    section: &Section,
    rows: &mut Vec<(Id, Rect)>,
) -> Option<Option<CommandId>> {
    let mut chosen = None;
    ui.add_space(6.0);
    let name = RichText::new(section.name).small().strong();
    ui.label(name.color(theme.text_dim));
    ui.add_space(4.0);
    let mut lines = |ui: &mut Ui| {
        for line in &section.lines {
            let row = show_line(ui, theme, line);
            if row.clicked() {
                chosen = Some(line.id);
            }
            if line.id.is_some() {
                rows.push((row.id, row.rect));
            }
        }
    };
    match glass::card(theme) {
        Some(card) => {
            card.inner_margin(4).show(ui, lines);
        }
        None => lines(ui),
    }
    ui.add_space(8.0);
    chosen
}

fn show_line(ui: &mut Ui, theme: &Theme, line: &Line) -> Response {
    let can_change = line.id.is_some();
    let sense = match can_change {
        true => Sense::click(),
        false => Sense::hover(),
    };
    let size = vec2(ui.available_width(), line_height(ui.ctx()));
    let (rect, row) = ui.allocate_exact_size(size, sense);
    follow_keyboard(&row);
    if can_change && (row.hovered() || row.has_focus()) {
        let round = theme.round(5.0);
        ui.painter().rect_filled(rect, round, theme.hover);
        if row.has_focus() {
            let edge = Stroke::new(1.0, theme.accent);
            let inside = egui::StrokeKind::Inside;
            ui.painter().rect_stroke(rect, round, edge, inside);
        }
    }
    // (the name needs room, too: what doesn't fit beside it is in the tooltip)
    let mut room = rect.width() * 0.6;
    let fits = |key: &&String| {
        room -= chip_width(ui, key) + 4.0;
        room >= 0.0
    };
    let shown = line.keys.iter().take_while(fits).count();
    let has_more = shown < line.keys.len();
    let mut right = rect.right() - 6.0;
    let more = has_more.then_some("…").into_iter();
    for key in more.chain(line.keys[..shown].iter().rev().map(String::as_str)) {
        right = paint_chip(ui, theme, right, rect.center().y, key, theme.text_dim) - 4.0;
    }
    let left = rect.left() + 8.0;
    let font = TextStyle::Body.resolve(ui.style());
    let mut job = plain_job(line.label, font, theme.text);
    job.wrap = egui::text::TextWrapping::truncate_at_width((right - left - 4.0).max(0.0));
    let label = ui.painter().layout_job(job);
    let at = Align2::LEFT_CENTER.anchor_size(egui::pos2(left, rect.center().y), label.size());
    ui.painter().galley(at.min, label.clone(), theme.text);
    let keys = line.keys.join(", ");
    let about = match has_more {
        true => format!("{keys}\n{}", line.about),
        false => line.about.to_owned(),
    };
    let (kind, name, more) = match can_change {
        true => (
            WidgetType::Button,
            line.label.to_owned(),
            format!("{keys}, {}", line.about),
        ),
        // (screen readers say a text, and nothing that belongs to it)
        false => (
            WidgetType::Label,
            format!("{}: {keys}. {}", line.label, line.about),
            String::new(),
        ),
    };
    row.widget_info(|| WidgetInfo::labeled(kind, true, name.clone()));
    row.described(&more).tip(with_cut(&label, about.trim_end()))
}

/// The same as plain text, for the edition without this window.
#[allow(dead_code)]
pub fn text(cfg: &Config) -> String {
    let mut text = String::new();
    for section in sections(cfg, "") {
        text += &format!("{}\n", section.name);
        for line in section.lines {
            text += &format!("    {}: {}\n", line.label, line.keys.join(", "));
        }
    }
    text
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::palette::smoke::Env;
    use egui::Modifiers;

    fn labels(cfg: &Config, search: &str) -> Vec<&'static str> {
        let lines = sections(cfg, search).into_iter().flat_map(|s| s.lines);
        lines.map(|line| line.label).collect()
    }

    #[test]
    fn every_command_with_a_key_is_there_with_the_keys_it_has() {
        let mut cfg = Config::default();
        let own = &mut cfg.keymap.overrides;
        own.insert(CommandId::SelectNone, vec!["Ctrl+Shift+K".into()]);
        own.insert(CommandId::GoHome, vec!["Ctrl+D".into()]);
        own.insert(CommandId::Quit, vec![]);
        let all = sections(&cfg, "");
        for &id in CommandId::ALL {
            let mut lines = all.iter().flat_map(|section| &section.lines);
            let keys = lines
                .find(|line| line.id == Some(id))
                .map(|line| &line.keys);
            let has = cfg.keymap.working_keys(id);
            assert_eq!(keys, Some(&has).filter(|has| !has.is_empty()), "{id:?}");
        }
        let has = |label| labels(&cfg, "").contains(&label);
        assert!(has("Select None") && !has("Quit") && !has("Duplicate"));
    }

    /// Those of a line that can't be changed.
    fn keys(cfg: &Config, name: &str) -> Option<Vec<String>> {
        let lines = sections(cfg, "").into_iter().flat_map(|s| s.lines);
        let mut lines = lines.filter(|line| line.id.is_none() && line.label == name);
        lines.next().map(|line| line.keys)
    }

    #[test]
    fn a_key_that_is_set_for_a_command_only_has_that_meaning() {
        let mut cfg = Config::default();
        let ends = "First and last item";
        assert_eq!(keys(&cfg, ends).unwrap(), ["Home", "End"]);
        let own = &mut cfg.keymap.overrides;
        own.insert(CommandId::GoHome, vec!["Home".into(), "Escape".into()]);
        assert_eq!(keys(&cfg, ends).unwrap(), ["End"]);
        assert!(keys(&cfg, "Clear the filter, then the selection").is_none());

        let arrows = ["Go to another item", "Select several"];
        assert_eq!(keys(&cfg, arrows[0]).unwrap(), ["Arrow keys"]);
        assert_eq!(keys(&cfg, arrows[1]).unwrap(), ["Shift+Arrow keys"]);
        let mut set = |own: &[&str]| {
            let own = own.iter().map(|key| key.to_string()).collect();
            cfg.keymap.overrides.insert(CommandId::Quit, own);
            arrows.map(|name| keys(&cfg, name))
        };
        let left = |keys: &[&str]| Some(keys.iter().map(|key| key.to_string()).collect::<Vec<_>>());
        let some = set(&["Down", "Shift+Up", "Shift+Left"]);
        assert_eq!(some[0], left(&["Up", "Left", "Right"]));
        assert_eq!(some[1], left(&["Shift+Down", "Shift+Right"]));
        let all = set(&["Up", "Down", "Left", "Right"]);
        assert_eq!(all, [None, left(&["Shift+Arrow keys"])]);
    }

    #[test]
    fn the_search_looks_at_names_sections_and_keys() {
        let cfg = Config::default();
        assert_eq!(labels(&cfg, "copy ctrl+shift"), ["Copy As Path"]);
        assert_eq!(labels(&cfg, "EXPAND"), ["Toggle Expand Folder"]);
        assert!(labels(&cfg, " panels ").contains(&"Split Right"));
        assert!(labels(&cfg, "no such key").is_empty());
    }

    #[test]
    fn both_columns_are_about_as_high() {
        let all = sections(&Config::default(), "");
        let height = |part: &[Section]| part.iter().map(Section::height).sum::<f32>();
        let (left, right) = all.split_at(first_column(&all));
        let highest = all.iter().map(Section::height).fold(0.0, f32::max);
        assert!((height(left) - height(right)).abs() <= highest);
        assert_eq!(first_column(&[]), 0);
    }

    #[test]
    fn it_fits_into_a_low_window_with_any_font() {
        for (font, height) in [(13.0, 800.0), (13.0, 480.0), (24.0, 480.0), (32.0, 480.0)] {
            let mut env = Env::new(std::path::Path::new("/"));
            env.use_font(font);
            env.screen = vec2(800.0, height);
            let mut state = State::default();
            for _ in 0..5 {
                env.frame(vec![], |ctx, sh, _| show(ctx, &mut state, sh));
            }
            let id = "filespace_shortcuts";
            let area = env.ctx.memory(|m| m.area_rect(id)).unwrap();
            assert!(
                area.top() >= 0.0 && area.bottom() <= height,
                "{font} {height}: {area}"
            );
            let text = env
                .ctx
                .fonts_mut(|f| f.row_height(&egui::FontId::proportional(font)));
            assert!(line_height(&env.ctx) > text);
        }
    }

    #[test]
    fn the_arrow_keys_never_lead_out_of_view() {
        let mut env = Env::new(std::path::Path::new("/"));
        env.screen = vec2(800.0, 480.0);
        let at_once = egui::style::ScrollAnimation::none();
        env.ctx
            .all_styles_mut(|style| style.scroll_animation = at_once);
        let mut state = State::default();
        let mut press = |key: Option<Key>| {
            let event = key.map(|key| Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            let events = event.into_iter().collect();
            env.frame(events, |ctx, sh, _| show(ctx, &mut state, sh));
            let at = env.ctx.memory(|m| m.focused())?;
            env.ctx.read_response(at)
        };
        press(None);
        press(Some(Key::Tab));
        let mut rows = std::collections::HashSet::new();
        for (way, times) in [
            (Key::ArrowDown, 30),
            (Key::ArrowRight, 1),
            (Key::ArrowUp, 15),
        ] {
            for _ in 0..times {
                press(Some(way));
                let row = (0..5).filter_map(|_| press(None)).last().unwrap();
                let (shown, all) = (row.interact_rect.height(), row.rect.height());
                assert!(shown > all - 1.0, "{row:?}");
                rows.insert(row.id);
            }
        }
        assert!(rows.len() > 25);
    }

    #[test]
    fn the_keyboard_leads_to_a_shortcut_and_to_its_setting() {
        let mut env = Env::new(std::path::Path::new("/"));
        let mut state = State::default();
        let mut press = |key: Option<Key>| {
            let event = key.map(|key| Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            });
            let events = event.into_iter().collect();
            env.frame(events, |ctx, sh, _| show(ctx, &mut state, sh))
        };
        assert!(press(None) && press(None));
        assert!(press(Some(Key::Tab)) && press(Some(Key::ArrowDown)));
        assert!(!press(Some(Key::Enter)));
        match env.open_popup.take() {
            // (the lines before it, in the list of files, can't be changed)
            Some(Popup::Options(mut options)) => {
                let mut show = |enter: Option<bool>| {
                    // (egui knows itself whether it is pressed or still held)
                    let enter = enter.map(|pressed| Event::Key {
                        key: Key::Enter,
                        physical_key: None,
                        pressed,
                        repeat: false,
                        modifiers: Modifiers::NONE,
                    });
                    env.frame(enter.into_iter().collect(), |ctx, sh, _| {
                        crate::ui::options::show(ctx, &mut options, sh).0
                    });
                    (options.reveal, options.capturing)
                };
                let id = Some(CommandId::GoForward);
                assert_eq!(show(None).1, None);
                // (until the list has scrolled there)
                assert!((0..60).any(|_| show(None).0.is_none()));
                // (Enter that is still held presses nothing, and isn't taken for the new key)
                assert_eq!(show(Some(true)).1, None);
                assert_eq!(show(Some(false)).1, None);
                assert_eq!(show(Some(true)).1, id);
                assert_eq!(show(Some(true)).1, id);
            }
            _ => panic!("no options"),
        }
    }

    #[test]
    fn keys_that_come_at_once_work_one_after_the_other() {
        let keys = |keys: &[Key]| {
            let event = |&key: &Key| Event::Key {
                key,
                physical_key: None,
                pressed: true,
                repeat: false,
                modifiers: Modifiers::NONE,
            };
            keys.iter().map(event).collect::<Vec<_>>()
        };
        let (up, down, enter) = (Key::ArrowUp, Key::ArrowDown, Key::Enter);
        for (pressed, command) in [
            (&[enter][..], CommandId::GoBack),
            (&[down, enter], CommandId::GoForward),
            (&[down, down, enter], CommandId::GoUp),
            (&[down, down, up, enter], CommandId::GoForward),
            (&[down, up, down, down, enter], CommandId::GoUp),
            (&[down, enter, down], CommandId::GoForward),
        ] {
            let mut env = Env::new(std::path::Path::new("/"));
            let mut state = State::default();
            for events in [vec![], vec![], keys(&[Key::Tab]), vec![], keys(pressed)] {
                env.frame(events, |ctx, sh, _| show(ctx, &mut state, sh));
            }
            match env.open_popup.take() {
                Some(Popup::Options(options)) => assert_eq!(options.reveal, Some(command)),
                _ => panic!("no options after {pressed:?}"),
            }
        }
    }
}
