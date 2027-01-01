//! Hands egui one press at a time, however many come in one frame.
//!
//! What happens in a frame is seen together: a press is given to what is under the pointer at the
//! end of it, and Delete takes what is selected at the end of it. After a slow frame, that can be
//! another file than the user meant. So each press and each release gets a pass of its own, as if
//! the computer had been fast enough. Only the last pass is painted, though, and the user meant
//! what was on the screen. So the rest of a frame is forgotten once a question or a menu opens, or
//! once something else is under the pointer than was there on the screen. To know that, a press
//! waits until everything is where a click or a command before it has put it. Then nothing stays
//! selected, either: Delete in the next frame is for the file that the click was meant for.

use egui::{
    AreaState, Context, DragAndDrop, Event, FullOutput, Id, LayerId, PointerButton, RawInput,
    WidgetRect,
};
use std::num::NonZeroUsize;

use super::TabDrag;

/// What was on the screen where a button was pressed or let go, see [`under`], and which folders were shown.
type There = (Option<Under>, u64);

#[derive(Clone, Copy, PartialEq)]
struct Under {
    id: Id,
    /// The pointer isn't on it, but so near that a click is for it.
    beside: bool,
}

/// Enough for five clicks. What is still left then comes with the next frame.
const MAX_PASSES: NonZeroUsize = NonZeroUsize::new(16).unwrap();

#[derive(Default)]
pub struct Presses {
    /// The events that no pass has seen yet, with what the screen had under the pointer when its
    /// button was pressed or let go.
    waiting: Vec<(Event, There)>,
    /// The folders that the last pass has drawn, see [`shows`].
    folders: u64,
    /// Other buttons that were let go while something is dragged.
    let_go: Vec<PointerButton>,
    /// What the pointer was on when a button was pressed, and whether that wasn't drawn since.
    pressed_on: Option<Id>,
    gone: bool,
    /// It was a button on the side, which doesn't click it.
    by_side: bool,
    /// Other buttons that were pressed on something else meanwhile, which doesn't count.
    ignored: Vec<PointerButton>,
    /// All of a frame goes to one pass.
    together: bool,
    /// The last pass had a press. What that opened gets the keyboard only in the next one.
    pressed: bool,
    /// The last pass had a click or a command.
    aimed: bool,
    /// The last pass had anything that can change where something is.
    changed: bool,
    /// The last pass had the release of a button.
    released: bool,
    /// A press was forgotten because something else was there, or a click because it was gone.
    lost: bool,
    /// No events were left for this pass: something else asked for it, such as a new layout.
    again: bool,
    /// How often any button was let go so far, wherever that was.
    let_go_count: u64,
}

#[derive(Clone, Copy, PartialEq)]
enum Kind {
    /// The button is pressed or let go.
    Click,
    Command,
    /// Letters are typed. They don't need a pass for each,
    Text,
    /// nor does a key for each repeat while it is held.
    Held,
}

impl egui::Plugin for Presses {
    fn debug_name(&self) -> &'static str {
        "presses"
    }

    fn setup(&mut self, ctx: &Context) {
        ctx.options_mut(|o| o.max_passes = MAX_PASSES);
    }

    fn input_hook(&mut self, ctx: &Context, input: &mut RawInput) {
        let pass = ctx.current_pass_index();
        self.again = pass > 0 && self.waiting.is_empty();
        if self.again {
            // (egui must know that this is the last one, or it leaves out what is painted)
            ctx.options_mut(|o| o.max_passes = NonZeroUsize::MIN.saturating_add(pass));
        }
        if pass == 0 && self.waiting.is_empty() && ctx.text_edit_focused() {
            // (Typing goes on in the field. Anything else waits, also in the next frame.)
            self.pressed = false;
        }
        let folders = self.folders;
        let events = std::mem::take(&mut input.events).into_iter();
        self.waiting.extend(events.map(|e| {
            let there = under(ctx, &e);
            (e, (there, folders))
        }));
        self.keep_dragging(ctx);
        let (mut count, mut kind) = self.next(ctx);
        let presses = |(e, _): &(Event, _)| matches!(e, Event::PointerButton { pressed: true, .. });
        while let Some(at) = (0..count).find(|&at| self.is_ignored(ctx, at)) {
            if presses(&self.waiting.remove(at)) {
                // (what comes next is for what this one was meant for)
                self.lost = true;
                self.forget(ctx);
            }
            (count, kind) = self.next(ctx);
        }
        let dropping = DragAndDrop::has_any_payload(ctx);
        let aims =
            |e: &(Event, _)| presses(e) || dropping && matches!(e.0, Event::PointerButton { .. });
        if self.changed && !self.together && self.waiting[..count].iter().any(aims) {
            // (this pass draws what the last one has changed, such as another tab)
            (count, kind) = (0, None);
        }
        if self.waiting[..count]
            .iter()
            .any(|e| self.moved_away(ctx, e))
        {
            self.lost |= self.waiting[..count].iter().any(presses);
            // (files that are dragged stay where they are)
            DragAndDrop::clear_payload(ctx);
            self.forget(ctx);
            (count, kind) = self.next(ctx);
        }
        self.changed = kind.is_some();
        if let Some((press, (there, _))) = self.waiting[..count].iter().rfind(|e| presses(e)) {
            self.pressed_on = there.map(|on| on.id);
            (self.gone, self.by_side) = (false, is_side(press));
        }
        self.aimed = match kind {
            Some(Kind::Click | Kind::Command) => true,
            // (a letter can be a shortcut)
            Some(Kind::Text) => !ctx.text_edit_focused(),
            Some(Kind::Held) | None => false,
        };
        input.events = self.waiting.drain(..count).map(|(e, _)| e).collect();
        let press = |e: &Event| matches!(e, Event::PointerButton { .. }) || is_press(e);
        self.pressed = input.events.iter().any(press);
        let released = |e: &&Event| matches!(e, Event::PointerButton { pressed: false, .. });
        let count = input.events.iter().filter(released).count();
        self.released = count > 0;
        self.let_go_count += count as u64;
    }

    fn on_end_pass(&mut self, ui: &mut egui::Ui) {
        let ctx = ui.ctx();
        // (a list can scroll away one pass after the key for it: egui gives such a click to nothing)
        let is_drawn = |id| ctx.viewport(|v| v.this_pass.widgets.contains(id));
        let is_gone = self.pressed_on.is_some_and(|id| !is_drawn(id));
        if is_gone && self.by_side {
            self.pressed_on = None;
        } else {
            self.gone |= is_gone;
        }
        if self.released {
            if self.gone && !self.together && ctx.input(|i| i.pointer.any_click()) {
                self.lost = true;
                self.forget(ctx);
                ctx.request_discard("a click was lost");
            }
            // (for egui, that ends the clicks of the other buttons as well)
            (self.pressed_on, self.gone) = (None, false);
        }
        if !self.waiting.is_empty() {
            // (after the last pass, this is ignored; the next frame comes as after any press)
            ui.ctx().request_discard("more was pressed in this frame");
        }
    }

    fn output_hook(&mut self, ctx: &Context, output: &mut FullOutput) {
        // as without this: a layout gets one more pass, even if it is never content
        if self.again {
            output.platform_output.request_discard_reasons.clear();
            ctx.options_mut(|o| o.max_passes = MAX_PASSES);
        }
    }
}

impl Presses {
    /// How many events the next pass gets: up to a press or release, and what belongs to it. And
    /// of which kind they are.
    fn next(&self, ctx: &Context) -> (usize, Option<Kind>) {
        if self.together {
            return (self.waiting.len(), None);
        }
        // (files and tabs that are dragged only need the place where they are dropped)
        let dropping = DragAndDrop::has_any_payload(ctx);
        let mut held = ctx.input(|i| i.keys_down.clone());
        let is_down = ctx.input(|i| i.pointer.any_down());
        let (mut moved, mut before) = (false, None);
        for (at, (event, _)) in self.waiting.iter().enumerate() {
            let after = &self.waiting[at + 1..];
            let kind = match event {
                Event::PointerMoved(_) => {
                    moved = true;
                    continue;
                }
                // (egui only tells what is dragged where to while the button is down)
                Event::PointerButton { pressed: false, .. } if moved && !dropping => {
                    return (at, before);
                }
                // (nor that another button hasn't clicked what the pointer has left before)
                Event::PointerButton { pressed: true, .. } if moved && is_down => {
                    return (at, before);
                }
                Event::PointerButton { .. } => Kind::Click,
                Event::Key {
                    key,
                    pressed: false,
                    ..
                } => {
                    held.remove(key);
                    continue;
                }
                Event::Key { key, .. } if held.contains(key) => Kind::Held,
                // (only a held Ctrl+V comes without its key, see `crate::window`)
                Event::Copy | Event::Cut | Event::Paste(_) => Kind::Held,
                Event::Text(_) if at > 0 && is_key(&self.waiting[at - 1].0) => continue,
                // (some letters come without a key)
                Event::Text(_) | Event::Ime(_) => Kind::Text,
                Event::Key { modifiers, .. }
                    if !modifiers.alt && matches!(after, [(Event::Text(_), _), ..]) =>
                {
                    Kind::Text
                }
                Event::Key { .. } => Kind::Command,
                _ => continue,
            };
            let opening = match kind {
                Kind::Click | Kind::Held => false,
                Kind::Command | Kind::Text => self.pressed,
            };
            if opening || before.is_some_and(|k| k != kind) {
                return (at, before);
            }
            before = Some(kind);
            match kind {
                Kind::Click => return (at + 1, before),
                Kind::Command => {
                    let of_it = after.iter().take_while(|(e, _)| of_key(e)).count();
                    return (at + 1 + of_it, before);
                }
                Kind::Text | Kind::Held => {}
            }
        }
        (self.waiting.len(), before)
    }

    /// For egui, whatever is dragged is dropped when any button is let go. So the others have to wait for
    /// the first one, and what they press meanwhile doesn't count.
    fn keep_dragging(&mut self, ctx: &Context) {
        const FIRST: PointerButton = PointerButton::Primary;
        if !DragAndDrop::has_any_payload(ctx) || !ctx.input(|i| i.pointer.primary_down()) {
            let pos = ctx.pointer_latest_pos().unwrap_or_default();
            let let_go = self.let_go.drain(..).map(|button| {
                let event = Event::PointerButton {
                    pos,
                    button,
                    pressed: false,
                    modifiers: Default::default(),
                };
                let there = under(ctx, &event);
                (event, (there, self.folders))
            });
            self.waiting.splice(..0, let_go);
            return;
        }
        let mut dropped = false;
        self.waiting.retain(|(event, _)| match event {
            _ if dropped => true,
            Event::PointerButton {
                button, pressed, ..
            } if *button != FIRST => {
                if !pressed && ctx.input(|i| i.pointer.button_down(*button)) {
                    self.let_go.push(*button);
                }
                false
            }
            Event::PointerButton { pressed, .. } => {
                dropped = !pressed;
                true
            }
            _ => true,
        });
    }

    /// Is the event `at` about a button that is pressed on something else than another one that is still
    /// down, or that was? As long as that one could click, egui would click its target with both.
    fn is_ignored(&mut self, ctx: &Context, at: usize) -> bool {
        let (
            Event::PointerButton {
                button, pressed, ..
            },
            (there, _),
        ) = &self.waiting[at]
        else {
            return false;
        };
        let known = self.ignored.iter().position(|b| b == button);
        if let Some(i) = known {
            self.ignored.swap_remove(i);
        }
        if !pressed {
            return known.is_some();
        }
        let could_click =
            ctx.input(|i| i.pointer.could_any_button_be_click() && !i.pointer.button_down(*button));
        let on = there.map(|on| on.id);
        let ignored =
            could_click && !self.together && self.pressed_on.is_some_and(|id| on != Some(id));
        if ignored {
            self.ignored.push(*button);
        }
        ignored
    }

    /// Would this press, or this drop, be for something else than was there on the screen? (The free
    /// space of a view and the names in its path stay the same when it shows another folder.)
    fn moved_away(&self, ctx: &Context, (event, (there, folders)): &(Event, There)) -> bool {
        let is_drop =
            DragAndDrop::has_any_payload(ctx) && matches!(event, Event::PointerButton { .. });
        let (now, id) = (under(ctx, event), |on: Under| on.id);
        // (files are only dropped on what the pointer is on, while a tab also goes to an edge of the panel)
        let on_it = is_drop && !DragAndDrop::has_payload_of_type::<TabDrag>(ctx);
        let is_there = now.map(id) == there.map(id) && (!on_it || now == *there) || is_side(event);
        !is_there && (is_press(event) || is_drop) || is_drop && self.folders != *folders
    }

    /// Forget what was pressed. (A button that is let go still counts, and which keys are held.)
    fn forget(&mut self, ctx: &Context) {
        self.waiting.retain_mut(|(event, _)| match event {
            // (it does what egui would do only later, when it would undo what follows)
            Event::WindowFocused(false) => {
                ctx.input_mut(|i| i.keys_down.clear());
                *event = Event::ModifiersChanged(Default::default());
                true
            }
            // (egui has to know which keys are held, or a repeat would count as pressed)
            Event::Key { key, pressed, .. } => {
                ctx.input_mut(|i| match pressed {
                    true => i.keys_down.insert(*key),
                    false => i.keys_down.remove(key),
                });
                false
            }
            _ => !is_press(event) && !matches!(event, Event::Text(_) | Event::Ime(_)),
        });
    }
}

/// Does this come with the key before it?
fn of_key(event: &Event) -> bool {
    matches!(
        event,
        Event::Text(_)
            | Event::Copy
            | Event::Cut
            | Event::Paste(_)
            | Event::Key { pressed: false, .. }
    )
}

fn is_key(event: &Event) -> bool {
    matches!(event, Event::Key { pressed: true, .. })
}

fn is_press(event: &Event) -> bool {
    matches!(
        event,
        Event::PointerButton { pressed: true, .. }
            | Event::Key { pressed: true, .. }
            | Event::Copy
            | Event::Cut
            | Event::Paste(_)
    )
}

/// The buttons on the side go back and forward, wherever the pointer is.
fn is_side(event: &Event) -> bool {
    use PointerButton::{Extra1, Extra2};
    matches!(event, Event::PointerButton { button, .. } if [Extra1, Extra2].contains(button))
}

/// What egui gives the button to that is pressed or let go: what is under the pointer, or else the nearest.
fn under(ctx: &Context, event: &Event) -> Option<Under> {
    let Event::PointerButton { pos, pressed, .. } = event else {
        return None;
    };
    let mut layers: Vec<LayerId> = ctx.memory(|m| m.layer_ids().collect());
    // (clicks go through messages)
    layers.retain(|l| AreaState::load(ctx, l.id).is_none_or(|area| area.interactable));
    let radius = ctx.global_style().interaction.interact_radius;
    ctx.viewport(|v| {
        let widgets = |layer: &LayerId| v.prev_pass.widgets.get_layer(*layer);
        let near = || {
            let widgets = layers.iter().flat_map(widgets);
            let widgets = widgets.filter(|w| w.enabled && w.sense.interactive());
            let widgets = widgets.map(|w| (w.interact_rect.distance_to_pos(*pos), w));
            widgets.filter(|(away, _)| *away <= radius)
        };
        // (the last one is on top)
        let nearer = |a: &(f32, &WidgetRect), b: &(f32, &WidgetRect)| b.0.total_cmp(&a.0);
        let (away, nearest) = near().max_by(nearer)?;
        let on = Under {
            id: nearest.id,
            beside: away > 0.,
        };
        if !pressed || on.beside || nearest.sense.senses_click() {
            return Some(on);
        }
        // A list that is scrolled by touch is under its rows. A click between two of them is for the nearer one.
        let clicks = near().filter(|(_, w)| w.sense.senses_click());
        let row = clicks.max_by(nearer).filter(|(away, w)| {
            *away > 0.
                && w.layer_id == nearest.layer_id
                && nearest.interact_rect.contains_rect(w.interact_rect)
        });
        Some(row.map_or(on, |(_, w)| Under {
            id: w.id,
            beside: true,
        }))
    })
}

/// Whether all events of a frame go `together` to one pass, as egui does it: for a question or a
/// menu, where one press can't hit what another one brings up.
pub fn together(ctx: &Context, together: bool) {
    ctx.with_plugin(|p: &mut Presses| p.together = together);
}

/// This pass draws the folders with this number.
pub fn shows(ctx: &Context, folders: u64) {
    ctx.with_plugin(|p: &mut Presses| p.folders = folders);
}

/// What the pointer was on when a button was pressed, until that one is let go.
pub fn pressed_on(ctx: &Context) -> Option<Id> {
    ctx.with_plugin(|p: &mut Presses| p.pressed_on).flatten()
}

/// How often any button was let go in this window so far. So two clicks came right after each other
/// if the second one has the next number.
pub fn let_go_count(ctx: &Context) -> u64 {
    ctx.with_plugin(|p: &mut Presses| p.let_go_count)
        .unwrap_or_default()
}

/// Whether there is more to come in this frame.
pub fn waiting(ctx: &Context) -> bool {
    ctx.with_plugin(|p: &mut Presses| !p.waiting.is_empty()) == Some(true)
}

/// Whether this pass has a click or a command, or more is to come: that is for the files as they
/// were on the screen. (Not so what is typed into a field, or a key that is held. That can go on
/// for long. Nor what is pressed while a question or a menu is open.)
pub fn aimed(ctx: &Context) -> bool {
    ctx.with_plugin(|p: &mut Presses| p.aimed || !p.waiting.is_empty()) == Some(true)
}

/// Whether a press was forgotten since this was asked last, because something else was there.
pub fn lost(ctx: &Context) -> bool {
    ctx.with_plugin(|p: &mut Presses| std::mem::take(&mut p.lost)) == Some(true)
}

/// Forget what was pressed in this frame and no pass has seen yet.
pub fn forget(ctx: &Context) {
    ctx.with_plugin(|p: &mut Presses| p.forget(ctx));
}

#[cfg(test)]
mod tests {
    use super::*;
    use egui::{Key, Modifiers, Pos2, Rect, Sense, pos2, vec2};
    use std::cell::Cell;

    fn button(pos: Pos2, pressed: bool) -> Event {
        Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers: Modifiers::NONE,
        }
    }

    fn key(key: Key, pressed: bool) -> Event {
        Event::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Modifiers::NONE,
        }
    }

    fn with_alt(mut event: Event) -> Event {
        if let Event::Key { modifiers, .. } = &mut event {
            *modifiers = Modifiers::ALT;
        }
        event
    }

    fn context() -> Context {
        let ctx = Context::default();
        ctx.add_plugin(Presses::default());
        ctx
    }

    fn frame(ctx: &Context, events: Vec<Event>, ui: impl FnMut(&mut egui::Ui)) {
        let input = RawInput {
            events,
            ..Default::default()
        };
        ctx.run_ui(input, ui).textures_delta.clear();
    }

    /// Draw a frame with these events, and look at each pass: Move, Drag (further than a click
    /// may), Gone, Press and Release of the button, keys (`a` pressed, `A` let go, `!` with Alt),
    /// Text, Input method, `+` for Copy and `^` for modifiers.
    fn draw(ctx: &Context, events: &str, mut look: impl FnMut(&mut egui::Ui)) {
        let events = events.chars().map(|c| match c {
            'M' => Event::PointerMoved(Pos2::ZERO),
            'D' => Event::PointerMoved(pos2(0., 50.)),
            'G' => Event::PointerGone,
            'P' | 'R' => button(Pos2::ZERO, c == 'P'),
            'T' => Event::Text("t".into()),
            'I' => Event::Ime(egui::ImeEvent::Commit("i".into())),
            '+' => Event::Copy,
            '^' => Event::ModifiersChanged(Modifiers::NONE),
            '!' => with_alt(key(Key::Num1, true)),
            _ => {
                let name = c.to_uppercase().to_string();
                key(Key::from_name(&name).unwrap(), c.is_lowercase())
            }
        });
        frame(ctx, events.collect(), |ui| {
            ui.interact(Rect::EVERYTHING, Id::new("here"), Sense::click_and_drag());
            look(ui);
        });
    }

    /// The events that each pass of such a frame gets (`-` has none).
    fn passes(ctx: &Context, events: &str) -> String {
        let mut passes = Vec::new();
        draw(ctx, events, |ui| {
            let name = |e: &Event| match e {
                Event::PointerMoved(to) if *to == Pos2::ZERO => 'M',
                Event::PointerMoved(_) => 'D',
                Event::PointerGone => 'G',
                Event::PointerButton { pressed: true, .. } => 'P',
                Event::PointerButton { .. } => 'R',
                Event::Text(_) => 'T',
                Event::Ime(_) => 'I',
                Event::Copy => '+',
                Event::ModifiersChanged(_) => '^',
                Event::Key { modifiers, .. } if modifiers.alt => '!',
                Event::Key { key, pressed, .. } => {
                    let name = key.name().chars().next().unwrap();
                    if *pressed {
                        name.to_ascii_lowercase()
                    } else {
                        name
                    }
                }
                other => panic!("{other:?}"),
            };
            let seen: String = ui.input(|i| i.events.iter().map(name).collect());
            passes.push(if seen.is_empty() { "-".into() } else { seen });
        });
        passes.join(" ")
    }

    /// A list that is scrolled by touch, which can only be dragged, with two rows, and things on it and beside it.
    #[test]
    fn a_press_is_on_what_egui_clicks() {
        let [list, one, two, handle, button_below] = [
            (50., 50.0..=100., 200.),
            (50., 52.0..=70., 200.),
            (50., 74.0..=92., 200.),
            // (on the first row)
            (120., 52.0..=70., 130.),
            (50., 104.0..=120., 200.),
        ]
        .map(|(left, y, right)| Rect::from_x_y_ranges(left..=right, y));
        let things = [
            ("list", list, Sense::drag()),
            ("one", one, Sense::click_and_drag()),
            ("two", two, Sense::click_and_drag()),
            ("handle", handle, Sense::drag()),
            ("button", button_below, Sense::click()),
        ];
        for (x, y) in [60., 125., 202.]
            .into_iter()
            .flat_map(|x| (44..126).map(move |y| (x, y as f32)))
        {
            let ctx = Context::default();
            let clicked = Cell::new(None);
            let draw = |events| {
                frame(&ctx, events, |ui| {
                    for (name, rect, sense) in things {
                        if ui.interact(rect, Id::new(name), sense).clicked() {
                            clicked.set(Some(name));
                        }
                    }
                });
            };
            (0..3).for_each(|_| draw(vec![]));
            let at = pos2(x, y);
            let on = |pressed| {
                let on = under(&ctx, &button(at, pressed))?;
                let thing = things.iter().find(|(name, ..)| on.id == Id::new(name))?;
                assert_eq!(on.beside, !thing.1.contains(at), "{at}");
                Some(thing)
            };
            let (press, _) = (on(true), on(false));
            draw(vec![Event::PointerMoved(at), button(at, true)]);
            draw(vec![button(at, false)]);
            match clicked.get() {
                Some(name) => assert_eq!(press.unwrap().0, name, "{at}"),
                None => assert!(
                    press.is_none_or(|(.., sense)| !sense.senses_click()),
                    "{at}"
                ),
            }
        }
    }

    #[test]
    fn a_pass_has_one_press() {
        for (events, expected) in [
            ("", "-"),
            ("MMM", "MMM"),
            // a click, a double click and a drag
            ("MPRM", "MP R M"),
            ("PRMPR", "P R - MP R"),
            ("PMDRMG", "P MD R MG"),
            ("MGR", "MG R"),
            // Ctrl counts for the click it was held for
            ("^PR^", "^P R ^"),
            ("P^R", "P ^R"),
            // what a press opens is there before the next key
            ("aAbB", "aA - bB"),
            ("a+AbB", "a+A - bB"),
            ("!TPR", "!T - P R"),
            ("!TaT", "!T - aT"),
            ("PRa", "P R - a"),
            // typing
            ("aTAbTBcTC", "aTAbTBcTC"),
            ("aTbTABc", "aTbTAB - c"),
            ("aTPR", "aT - P R"),
            ("PRaTbT", "P R - aTbT"),
            ("IIaTI", "IIaTI"),
            ("IIa", "II a"),
            ("TTaT", "TTaT"),
            ("Ta", "T a"),
            ("aAT", "aAT"),
        ] {
            let ctx = context();
            passes(&ctx, "");
            assert_eq!(passes(&ctx, events), expected);
            assert!(!waiting(&ctx));
        }
        // a key is held on, let go and pressed again
        let ctx = context();
        assert_eq!(passes(&ctx, "a"), "a");
        assert_eq!(passes(&ctx, "aaab"), "aaa - b");
        assert_eq!(passes(&ctx, "aTcTAa"), "aT - cTA - a");
        assert_eq!(passes(&ctx, "aAa"), "aA - a");
        // (what a repeat changes is there before the next press, or before something is dropped)
        assert_eq!(passes(&ctx, "aPR"), "a - P R");
        passes(&ctx, "P");
        DragAndDrop::set_payload(&ctx, ());
        assert_eq!(passes(&ctx, "aR"), "a - R");
        DragAndDrop::clear_payload(&ctx);
        assert_eq!(passes(&ctx, "PR++"), "- P R ++");
        assert_eq!(passes(&ctx, "b"), "b");
        // a drag that goes on
        assert_eq!(passes(&ctx, "PD"), "- P D");
        assert_eq!(passes(&ctx, "MDR"), "MD R");
        DragAndDrop::set_payload(&ctx, ());
        assert_eq!(passes(&ctx, "MDR"), "- MDR");
        // as egui does it
        together(&ctx, true);
        assert_eq!(passes(&ctx, "PRMPRc"), "PRMPRc");
        together(&ctx, false);
        assert_eq!(passes(&ctx, "PR"), "P R");
    }

    #[test]
    fn only_the_first_button_ends_a_drag() {
        let other = |pressed, y| Event::PointerButton {
            pos: pos2(0., y),
            button: PointerButton::Middle,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let to = |y| Event::PointerMoved(pos2(0., y));
        let [press, release] = [true, false].map(|pressed| other(pressed, 30.));
        // (The other button is pressed before the first one, or after it.)
        for before in [true, false] {
            let (start, press) = match before {
                true => (press.clone(), to(30.)),
                false => (to(0.), press.clone()),
            };
            let steps = [
                start,
                button(Pos2::ZERO, true),
                to(20.),
                press,
                release.clone(),
                to(50.),
                button(pos2(0., 50.), false),
            ];
            // wherever a frame ends
            for ends in 0..1 << (steps.len() - 1) {
                let ctx = context();
                let (mut events, mut drops, mut clicks) = (vec![], vec![], 0);
                for (i, step) in [to(0.)].iter().chain(&steps).enumerate() {
                    events.push(step.clone());
                    if i > 0 && i < steps.len() && ends & (1 << (i - 1)) == 0 {
                        continue;
                    }
                    frame(&ctx, std::mem::take(&mut events), |ui| {
                        let sense = Sense::click_and_drag();
                        let all = ui.interact(Rect::EVERYTHING, Id::new("all"), sense);
                        if all.drag_started_by(PointerButton::Primary) {
                            DragAndDrop::set_payload(ui.ctx(), ());
                        }
                        if all.dnd_release_payload::<()>().is_some() {
                            drops.push(ui.input(|i| i.pointer.latest_pos()));
                        }
                        clicks += usize::from(all.middle_clicked());
                    });
                }
                let place = (before, ends);
                assert_eq!(drops, [Some(pos2(0., 50.))], "{place:?}");
                frame(&ctx, vec![], |_| {});
                assert!(!ctx.input(|i| i.pointer.any_down()), "{place:?}");
                assert_eq!(clicks, 0, "{place:?}");
            }
        }
    }

    #[test]
    fn a_click_or_a_command_is_for_what_was_on_the_screen() {
        let ctx = context();
        let field = Id::new("field");
        let mut text = String::new();
        let mut is_aimed = |events, typing: bool| {
            let mut passes = String::new();
            draw(&ctx, events, |ui| {
                if typing {
                    egui::TextEdit::singleline(&mut text).id(field).show(ui);
                    ui.memory_mut(|m| m.request_focus(field));
                }
                passes.push(if aimed(ui.ctx()) { '!' } else { '-' });
            });
            passes
        };
        for (events, typing, expected) in [
            ("", false, "-"),
            ("M", false, "-"),
            ("P", false, "!"),
            ("MR", false, "!!"),
            // (what was pressed in the frame before can have opened something)
            ("aA", false, "!!"),
            ("", false, "-"),
            ("aA", false, "!"),
            ("", false, "-"),
            // letters can be a shortcut
            ("aTAbTB", false, "!"),
            ("", true, "-"),
            ("aTAbTB", true, "-"),
            ("aTAb", true, "!!!"),
            // `b` is held
            ("bb", true, "-"),
            ("", false, "-"),
        ] {
            assert_eq!(is_aimed(events, typing), expected, "{events} {typing}");
        }
    }

    #[test]
    fn a_drag_goes_all_the_way() {
        let to = |y: f32| Event::PointerMoved(pos2(0., y));
        let (press, release) = (button(Pos2::ZERO, true), button(pos2(0., 50.), false));
        let steps = [press, to(10.), to(50.), release];
        // (what can't be clicked is dragged from the press on)
        for sense in [Sense::click_and_drag(), Sense::drag()] {
            // wherever a frame ends
            for ends in 0..8 {
                let ctx = context();
                let (mut events, mut moved) = (vec![], 0.);
                for (i, step) in [to(0.)].iter().chain(&steps).enumerate() {
                    events.push(step.clone());
                    if i == 0 || i == steps.len() || ends & (1 << (i - 1)) != 0 {
                        frame(&ctx, std::mem::take(&mut events), |ui| {
                            let line = ui.interact(Rect::EVERYTHING, Id::new("line"), sense);
                            moved = line.total_drag_delta().map_or(moved, |by| by.y);
                        });
                    }
                }
                assert_eq!(moved, 50., "{sense:?}, {ends:b}");
            }
        }
    }

    #[test]
    fn what_is_left_after_many_passes_comes_with_the_next_frame() {
        let ctx = context();
        passes(&ctx, "");
        assert_eq!(
            passes(&ctx, &"PR".repeat(10)),
            ["P R -"; 5].join(" ") + " P"
        );
        assert!(waiting(&ctx));
        assert!(ctx.has_requested_repaint());
        assert_eq!(
            passes(&ctx, "M"),
            "R".to_owned() + &" - P R".repeat(4) + " M"
        );
        assert!(!waiting(&ctx));
        // also if the last pass had none
        let events = "aA".to_owned() + &"PR".repeat(4) + "Pa";
        let expected = "aA".to_owned() + &" - P R".repeat(4) + " - P -";
        assert_eq!(passes(&ctx, &events), expected);
        assert!(waiting(&ctx) && ctx.has_requested_repaint());
        assert_eq!(passes(&ctx, ""), "a");
        assert_eq!(passes(&ctx, &"P".repeat(17)), ["- P"; 8].join(" "));
        forget(&ctx);
        assert_eq!(passes(&ctx, "R"), "R");
    }

    #[test]
    fn what_is_held_or_let_go_is_not_forgotten() {
        let ctx = context();
        let (press, release) = (button(Pos2::ZERO, true), button(Pos2::ZERO, false));
        let (held, again) = (key(Key::B, true), key(Key::C, true));
        frame(&ctx, vec![again.clone()], |_| {});
        frame(&ctx, vec![], |_| {});
        let events = vec![
            press.clone(),
            key(Key::A, true),
            Event::Text("a".into()),
            Event::Copy,
            key(Key::A, false),
            key(Key::C, false),
            held.clone(),
            again.clone(),
            release.clone(),
        ];
        let mut seen = Vec::new();
        frame(&ctx, events, |ui| {
            seen.push(ui.input(|i| i.events.clone()));
            // (as when a question comes up)
            forget(ui.ctx());
        });
        assert_eq!(seen, [vec![press], vec![release]]);
        assert!(!ctx.input(|i| i.pointer.any_down()));
        // what repeats was pressed before
        for (event, held) in [(held, true), (again, true), (key(Key::A, true), false)] {
            let mut repeats = None;
            frame(&ctx, vec![event], |ui| {
                repeats = ui.input(|i| match i.events[..] {
                    [Event::Key { repeat, .. }] => Some(repeat),
                    _ => None,
                });
            });
            assert_eq!(repeats, Some(held));
        }
    }

    /// egui forgets which keys are held once the window loses the focus.
    #[test]
    fn a_key_that_was_forgotten_is_held_also_after_the_window_was_left() {
        for (left, before, repeats) in [
            (true, true, false),
            (true, false, true),
            (false, true, true),
        ] {
            let ctx = context();
            let focus = [false, true].map(Event::WindowFocused).to_vec();
            let enter = vec![key(Key::Enter, true)];
            let order = match (left, before) {
                (false, _) => enter,
                (_, true) => [enter, focus].concat(),
                (_, false) => [focus, enter].concat(),
            };
            let first = vec![key(Key::A, true), key(Key::A, false)];
            frame(&ctx, [first, order].concat(), |ui| forget(ui.ctx()));
            frame(&ctx, vec![], |_| {});
            let mut seen = None;
            frame(&ctx, vec![key(Key::Enter, true)], |ui| {
                seen = seen.or(ui.input(|i| match i.events[..] {
                    [Event::Key { repeat, .. }] => Some(repeat),
                    _ => None,
                }));
            });
            assert_eq!(seen, Some(repeats), "{left} {before}");
        }
    }

    /// Two rows, with two buttons at once.
    #[test]
    fn a_button_does_not_click_what_another_one_was_pressed_on() {
        use PointerButton::{Extra1, Middle, Primary};
        let at = |row: usize| pos2(20., 10. + 20. * row as f32);
        let event = |button, pos, pressed| Event::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Modifiers::NONE,
        };
        // (the edge between them is at 20)
        let places = [
            (at(0), at(1), "b"),
            (pos2(20., 19.), pos2(20., 21.), ""),
            (pos2(20., 17.), pos2(20., 19.), "a"),
        ];
        let both = [Middle, Extra1].map(|other| places.map(|place| (other, place)));
        for (other, (from, to, expected)) in both.concat() {
            let steps = [
                event(other, from, true),
                Event::PointerMoved(to),
                event(Primary, to, true),
                event(Primary, to, false),
                // (this one isn't for the file that was selected before)
                key(Key::Delete, true),
            ];
            // wherever a frame ends
            for ends in 0..1 << (steps.len() - 1) {
                let ctx = context();
                let mut done = String::new();
                let mut draw = |events| {
                    frame(&ctx, events, |ui| {
                        if lost(ui.ctx()) {
                            done += "-";
                        }
                        if ui.input(|i| i.key_pressed(Key::Delete)) {
                            done += "!";
                        }
                        for (i, row) in ["a", "b"].iter().enumerate() {
                            let rect = Rect::from_center_size(at(i), vec2(40., 20.));
                            let sense = Sense::click_and_drag();
                            if ui.interact(rect, Id::new(row), sense).clicked() {
                                done += row;
                            }
                        }
                    });
                };
                draw(vec![Event::PointerMoved(from)]);
                let mut events = vec![];
                for (i, step) in steps.iter().enumerate() {
                    events.push(step.clone());
                    if i + 1 == steps.len() || ends & (1 << i) != 0 {
                        draw(std::mem::take(&mut events));
                    }
                }
                // the first one can stay down: the next clicks count
                let click = |row| {
                    let [press, release] = [true, false].map(|p| event(Primary, at(row), p));
                    vec![Event::PointerMoved(at(row)), press, release]
                };
                draw(click(1));
                draw(click(0));
                draw(vec![event(other, at(0), false)]);
                draw(click(1));
                // (a key in the same frame is forgotten with the click)
                let same_frame = ends >> 2 == 0;
                let first = match expected {
                    "" if same_frame => "-".to_owned(),
                    "" => "-!".to_owned(),
                    row => format!("{row}!"),
                };
                assert_eq!(done, first + "bab", "{other:?} {from:?} {ends:b}");
                assert!(!ctx.input(|i| i.pointer.any_down()));
            }
        }
    }

    /// What was pressed on is not on the screen for a moment: egui clicks nothing then, and what comes
    /// after that click in the same frame would be for something else.
    #[test]
    fn a_click_on_what_went_away_is_lost() {
        let there = pos2(10., 10.);
        let away = pos2(10., 90.);
        // (in which frames it is there, where the button is let go, and what comes of it)
        for (shown, to, (clicked, lost)) in [
            ([true, true, true], there, (true, false)),
            ([false, true, true], there, (false, true)),
            ([true, false, true], there, (false, true)),
            ([true, true, false], there, (false, true)),
            // a drag clicks nothing anyway
            ([true, false, true], away, (false, false)),
        ] {
            let ctx = context();
            let (clicks, deletes) = (Cell::new(0), Cell::new(0));
            let draw = |is_there: bool, events| {
                frame(&ctx, events, |ui| {
                    let rect = Rect::from_min_size(Pos2::ZERO, vec2(20., 20.));
                    if is_there {
                        let row = ui.interact(rect, Id::new("row"), Sense::click_and_drag());
                        clicks.set(clicks.get() + u32::from(row.clicked()));
                    }
                    let pressed = ui.input(|i| i.key_pressed(Key::Delete));
                    deletes.set(deletes.get() + u32::from(pressed));
                });
            };
            draw(true, vec![Event::PointerMoved(there)]);
            // (gone in the pass of the press already, or only in the one after it)
            draw(shown[0], vec![button(there, true)]);
            draw(shown[1], vec![Event::PointerMoved(to)]);
            let delete = [true, false].map(|pressed| key(Key::Delete, pressed));
            let mut events = vec![button(to, false)];
            events.extend(delete.clone());
            draw(shown[2], events);
            assert_eq!(
                (clicks.get(), deletes.get()),
                (clicked.into(), (!lost).into()),
                "{shown:?}"
            );
            assert_eq!(super::lost(&ctx), lost, "{shown:?}");
            // the next one counts again
            draw(true, delete.to_vec());
            assert_eq!(deletes.get(), u32::from(!lost) + 1, "{shown:?}");
        }
        // A button on the side isn't meant for what the pointer is on.
        let side = |pressed| Event::PointerButton {
            pos: there,
            button: PointerButton::Extra1,
            pressed,
            modifiers: Modifiers::NONE,
        };
        let (ctx, mut deletes) = (context(), 0);
        for (is_there, events) in [
            (true, vec![Event::PointerMoved(there)]),
            (true, vec![side(true)]),
            (false, vec![]),
            (false, vec![side(false), key(Key::Delete, true)]),
        ] {
            frame(&ctx, events, |ui| {
                if is_there {
                    let rect = Rect::from_min_size(Pos2::ZERO, vec2(20., 20.));
                    ui.interact(rect, Id::new("row"), Sense::click_and_drag());
                }
                deletes += u32::from(ui.input(|i| i.key_pressed(Key::Delete)));
            });
        }
        assert_eq!((deletes, super::lost(&ctx)), (1, false));
    }

    #[test]
    fn a_new_layout_gets_one_more_pass() {
        let ctx = context();
        let click = [button(Pos2::ZERO, true), button(Pos2::ZERO, false)];
        for (events, count) in [(vec![], 2), (click.to_vec(), 3), (vec![], 2)] {
            let mut discarded = Vec::new();
            frame(&ctx, events, |ui| {
                ui.ctx().request_discard("never content");
                discarded.push(ui.ctx().will_discard());
            });
            let last = discarded.pop();
            assert_eq!((discarded, last), (vec![true; count - 1], Some(false)));
        }
    }

    #[test]
    fn a_press_is_for_what_was_on_the_screen() {
        let ctx = context();
        // three rows, and a click on `a` turns them around
        let mut rows = ["a", "b", "c"];
        let at = |row: usize| pos2(20., 10. + 20. * row as f32);
        // (the corner of a button above the first one)
        const ABOVE: Pos2 = pos2(25., 5.);
        let mut done = String::new();
        let mut draw = |events: Vec<Event>| {
            let mut turn = false;
            frame(&ctx, events, |ui| {
                let back = Rect::from_min_max(Pos2::ZERO, pos2(40., 90.));
                ui.interact(back, Id::new("back"), Sense::click());
                for (i, row) in rows.iter().enumerate() {
                    let rect = Rect::from_center_size(at(i), vec2(40., 20.));
                    let response = ui.interact(rect, Id::new(row), Sense::click_and_drag());
                    if response.clicked() {
                        done += row;
                        turn |= *row == "a";
                    }
                    if response.drag_started() {
                        egui::DragAndDrop::set_payload(ui.ctx(), ());
                    }
                    if response.dnd_release_payload::<()>().is_some() {
                        done += "+";
                        done += row;
                    }
                }
                // (these can't be clicked)
                ui.interact(Rect::EVERYTHING, Id::new(("mark", rows)), Sense::hover());
                ui.add_enabled_ui(false, |ui| {
                    let first = Rect::from_center_size(at(0), vec2(40., 20.));
                    ui.interact(first, Id::new("disabled"), Sense::click_and_drag());
                });
                let above = egui::Area::new(Id::new("above")).fixed_pos(ABOVE);
                let button =
                    |ui: &mut egui::Ui| ui.allocate_response(vec2(10., 10.), Sense::click());
                if above.show(ui.ctx(), button).inner.clicked() {
                    done += "^";
                }
                if ui.input(|i| i.key_pressed(Key::Delete)) {
                    done += "!";
                }
                if ui.input(|i| i.pointer.button_pressed(PointerButton::Extra1)) {
                    done += "<";
                }
                if std::mem::take(&mut turn) {
                    rows.reverse();
                }
            });
            std::mem::take(&mut done)
        };
        // (with a frame after it, as egui asks for)
        let mut draw = |events: &[&[Event]]| {
            let done = draw(events.concat());
            assert_eq!(draw(vec![]), "");
            done
        };
        let click = |row| [button(at(row), true), button(at(row), false)];
        let above = [true, false].map(|pressed| button(ABOVE + vec2(5., 5.), pressed));
        let delete = [key(Key::Delete, true), key(Key::Delete, false)];
        let back = [true, false].map(|pressed| Event::PointerButton {
            pos: at(0),
            button: PointerButton::Extra1,
            pressed,
            modifiers: Modifiers::NONE,
        });
        let drag = |from, to| {
            let [press, release] = [button(at(from), true), button(at(to), false)];
            [press, Event::PointerMoved(at(to)), release]
        };
        draw(&[]);
        assert_eq!(draw(&[&click(1), &delete]), "b!");
        assert!(!lost(&ctx));
        // the second click was for `a` as well, which isn't there any more
        for row in [0, 2] {
            assert_eq!(draw(&[&click(row), &click(row), &delete]), "a");
            assert!(lost(&ctx) && !lost(&ctx));
        }
        assert_eq!(draw(&[&click(0), &click(1), &click(0), &delete]), "ab");
        assert_eq!(draw(&[&click(0), &click(1), &delete]), "cb!");
        // what is above the rows has not moved, nor has the one in the middle
        assert_eq!(draw(&[&click(2), &click(1), &above, &delete]), "ab^!");
        assert_eq!(draw(&[&click(0), &click(1), &click(1), &delete]), "abb!");
        // a click just beside a row is for this one, and one further away for none
        let beside = |row, away: f32| {
            let at = at(row) + vec2(20. + away, 0.);
            [button(at, true), button(at, false)]
        };
        for (first, next, away, expected) in [
            (2, 0, 3., "ab"),
            (0, 1, 3., "abb!"),
            (2, 0, 9., "ab!"),
            (0, 2, 9., "ab!"),
        ] {
            let steps = [&click(first), &click(1), &beside(next, away), &delete];
            assert_eq!(draw(&steps.map(|s| &s[..])), expected);
        }
        // the buttons on the side are for no row
        assert_eq!(draw(&[&click(2), &back, &back, &delete]), "a<<!");
        assert_eq!(draw(&[&click(0), &back, &click(2), &delete]), "a<");
        // nothing is dropped on what has only moved there
        assert_eq!(draw(&[&drag(0, 1), &delete]), "+b!");
        lost(&ctx);
        assert_eq!(draw(&[&click(2), &drag(1, 0), &delete]), "a");
        assert!(!lost(&ctx));
        assert_eq!(draw(&[&click(1), &drag(1, 0), &delete]), "b+a!");
        assert!(!egui::DragAndDrop::has_any_payload(&ctx));
    }
}
