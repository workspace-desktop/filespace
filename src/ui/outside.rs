//! Lets a menu reach past the edge of the window if it doesn't fit in there.
//!
//! For egui, it stays an area like any other, only that it gets the room that the desktop has given
//! it (see [`crate::native_menu`]), which can be outside of the window. What egui draws there goes
//! to a surface of the desktop instead of the window, and what the pointer does on that surface
//! comes back as events of the window. So the keyboard, menus in menus and screen readers know
//! nothing of it.

mod canvas;

use crate::native_menu::{Command, Desktop, Event, Key, Picture, Place, Side};
use crate::ui::glass;
use canvas::Canvas;
use eframe::egui_glow;
use egui::epaint::{ClippedShape, Primitive, RectShape};
use egui::{
    AreaState, Context, LayerId, Order, Popup, Pos2, RawInput, Rect, Response, Tooltip, Vec2, pos2,
};
use std::collections::HashMap;
use std::sync::{Arc, Mutex};

/// Where a menu is until the desktop has said where it goes. Nobody can see or click it there.
const NOWHERE: Pos2 = pos2(-20_000.0, -20_000.0);
/// How long the desktop has for that, in seconds. Then the menu opens in the window.
const PATIENCE: f64 = 0.3;
/// The most space around a menu for its shadow.
const MAX_MARGIN: f32 = 64.0;

type Connect = Box<dyn Fn(&Context) -> Result<Desktop, String> + Send + Sync>;

struct Outside {
    connect: Connect,
    is_on: bool,
    /// Only while there are menus outside.
    desktop: Option<Desktop>,
    /// In the order in which they were opened.
    menus: Vec<Menu>,
    last_key: Key,
    /// The menu that the pointer is on, and where.
    pointer: Option<(Key, Pos2)>,
    /// The pointer is in the window itself.
    in_window: bool,
    /// The finger that also counts as the pointer.
    finger: Option<u64>,
    painted: Painted,
}

/// What each surface shows.
type Painted = Arc<Mutex<HashMap<Key, (Arc<Vec<ClippedShape>>, f32)>>>;

struct Menu {
    key: Key,
    layer: LayerId,
    /// The menu that it belongs to, if that is outside too.
    parent: Option<LayerId>,
    /// In points of egui.
    place: Place,
    state: State,
    since: f64,
    /// Its room is new.
    has_moved: bool,
    /// It is drawn in this pass.
    is_shown: bool,
}

#[derive(Clone, Copy, PartialEq)]
enum State {
    New,
    /// The desktop has been asked for a surface,
    Asked,
    /// and has given it this room.
    Open(Rect),
    /// There is none, so the menu is in the window.
    Refused,
}

impl Menu {
    fn is_outside(&self) -> bool {
        self.state != State::Refused
    }

    fn room(&self) -> Option<Rect> {
        match self.state {
            State::New | State::Asked => Some(Rect::from_min_size(NOWHERE, self.place.size)),
            State::Open(room) => Some(room),
            State::Refused => None,
        }
    }
}

/// Let menus reach past the edge of this window.
pub fn install(ctx: &Context, window: &Arc<winit::window::Window>) {
    let window = Arc::downgrade(window);
    install_with(
        ctx,
        Box::new(move |ctx| {
            let window = window.upgrade().ok_or("the window is closed")?;
            Desktop::connect(&window, ctx.clone())
        }),
    );
}

fn install_with(ctx: &Context, connect: Connect) {
    ctx.add_plugin(Outside {
        connect,
        is_on: true,
        desktop: None,
        menus: Vec::new(),
        last_key: 0,
        pointer: None,
        in_window: false,
        finger: None,
        painted: Default::default(),
    });
}

/// Whether menus may do that.
pub fn set_on(ctx: &Context, is_on: bool) {
    ctx.with_plugin(|outside: &mut Outside| outside.is_on = is_on);
}

/// Call from `App::on_exit`, before the threads are joined.
pub fn close(ctx: &Context) {
    ctx.with_plugin(Outside::close);
}

/// Show a menu, or one that belongs to the menu in the layer `parent`. `show` returns the size that
/// it has if nothing is in its way, or None if it is closed. `place` says where it goes with that.
pub fn show(
    ctx: &Context,
    layer: LayerId,
    parent: Option<LayerId>,
    show: impl FnOnce() -> Option<Vec2>,
    place: impl FnOnce(Vec2) -> Option<Place>,
) {
    let room = ctx.with_plugin(|outside: &mut Outside| outside.room(layer));
    let size = match room.flatten() {
        Some(room) => in_room(ctx, room, show),
        None => show(),
    };
    let Some(size) = size else {
        return;
    };
    let is_too_high = size.y > ctx.content_rect().height();
    // (one pixel more than it needs, as in `menu::measure_width`)
    let size = (size + Vec2::splat(1.0 / ctx.pixels_per_point())).ceil();
    let now = ctx.input(|i| i.time);
    ctx.with_plugin(|outside: &mut Outside| {
        let parent = parent.filter(|parent| outside.is_outside(*parent));
        if let Some(menu) = outside.menus.iter_mut().find(|menu| menu.layer == layer) {
            menu.is_shown = true;
            if std::mem::take(&mut menu.has_moved) {
                // (egui placed it with the size that it had before)
                ctx.request_discard("a menu has a new room");
            }
            if (menu.place.size.y - size.y).abs() > 1.0 {
                // (it stays as wide as it is, as in the window)
                menu.place.size.y = size.y;
                if let (State::Open(_), Some(desktop)) = (menu.state, &outside.desktop) {
                    let place = scaled(menu.place, ctx.zoom_factor());
                    desktop.outbox().send(Command::Move(menu.key, place));
                }
            }
        } else if outside.is_on
            && (is_too_high || parent.is_some())
            && let Some(place) = place(size)
        {
            outside.last_key += 1;
            outside.menus.push(Menu {
                key: outside.last_key,
                layer,
                parent,
                place,
                state: State::New,
                since: now,
                has_moved: false,
                is_shown: true,
            });
            ctx.request_repaint();
        }
    });
}

/// Show the tooltip of `item`. That of a menu outside of the window is outside, too.
pub fn tooltip(item: &Response, show_it: impl FnOnce(&Response)) {
    let ctx = &item.ctx;
    let parent = item.layer_id;
    if ctx.with_plugin(|outside: &mut Outside| outside.is_outside(parent)) != Some(true) {
        return show_it(item);
    }
    let next = || Tooltip::next_tooltip_id(ctx, item.id);
    let id = next();
    let place = |size| {
        Some(Place {
            beside: item.interact_rect,
            side: Side::Below,
            gap: 4.0,
            size,
        })
    };
    let size = || {
        show_it(item);
        let is_shown = next() != id;
        AreaState::load(ctx, id)?.size.filter(|_| is_shown)
    };
    show(
        ctx,
        LayerId::new(Order::Tooltip, id),
        Some(parent),
        size,
        place,
    );
}

/// Call from `App::raw_input_hook`: what the pointer does on the menus.
pub fn inject(ctx: &Context, raw: &mut RawInput) {
    let (zoom, modifiers) = (ctx.zoom_factor(), ctx.input(|i| i.modifiers));
    let is_dismissed =
        ctx.with_plugin(|outside: &mut Outside| outside.inject(raw, zoom, modifiers));
    if is_dismissed == Some(true) {
        Popup::close_all(ctx);
    }
}

fn scaled(place: Place, by: f32) -> Place {
    Place {
        beside: place.beside * by,
        gap: place.gap * by,
        size: place.size * by,
        ..place
    }
}

/// For what is shown now, the window is this large and here.
fn in_room<R>(ctx: &Context, room: Rect, show: impl FnOnce() -> R) -> R {
    let options = ctx.options(|options| options.input_options);
    let window = ctx.input_mut(|input| {
        let raw = RawInput {
            screen_rect: Some(room),
            time: Some(input.time),
            events: Vec::new(),
            ..input.raw.clone()
        };
        let mut wide = input
            .clone()
            .begin_pass(raw, false, input.pixels_per_point, options);
        // (this pass goes on in there)
        wide.pointer = input.pointer.clone();
        wide.events = input.events.clone();
        wide.keys_down = input.keys_down.clone();
        wide.smooth_scroll_delta = input.smooth_scroll_delta;
        (wide.stable_dt, wide.unstable_dt) = (input.stable_dt, input.unstable_dt);
        std::mem::replace(input, wide)
    });
    let shown = show();
    ctx.input_mut(|input| {
        let wide = std::mem::replace(input, window);
        input.pointer = wide.pointer;
        input.events = wide.events;
        input.keys_down = wide.keys_down;
        input.smooth_scroll_delta = wide.smooth_scroll_delta;
    });
    shown
}

impl Outside {
    fn room(&self, layer: LayerId) -> Option<Rect> {
        self.menus.iter().find(|menu| menu.layer == layer)?.room()
    }

    fn is_outside(&self, layer: LayerId) -> bool {
        self.room(layer).is_some()
    }

    fn close(&mut self) {
        self.menus.clear();
        self.desktop = None;
        (self.pointer, self.finger) = (None, None);
        self.painted.lock().unwrap().clear();
    }

    /// The menus that are open now go on in the window, and so do those after them.
    fn give_up(&mut self, why: &str) {
        eprintln!("filespace: menus stay in the window: {why}");
        self.is_on = false;
        self.close();
    }

    /// The place on a menu, in the window.
    fn in_window(&self, key: Key, at: Pos2, zoom: f32) -> Option<Pos2> {
        let menu = self.menus.iter().find(|menu| menu.key == key)?;
        match menu.state {
            State::Open(room) => Some(room.min + at.to_vec2() / zoom),
            _ => None,
        }
    }

    /// Whether the menus are to be closed.
    fn inject(&mut self, raw: &mut RawInput, zoom: f32, modifiers: egui::Modifiers) -> bool {
        use egui::Event as To;
        let moves = |event: &To| match event {
            To::PointerMoved(_) => Some(true),
            To::PointerGone => Some(false),
            _ => None,
        };
        let last_move = raw.events.iter().rev().find_map(moves);
        self.in_window = last_move.unwrap_or(self.in_window);
        let Some(desktop) = &self.desktop else {
            return false;
        };
        let events = desktop.events().take();
        let mut dismissed = raw.events.contains(&To::WindowFocused(false));
        // (the window may only now say that the pointer has left it for the menu)
        let mut is_gone = last_move == Some(false);
        for event in events {
            match event {
                Event::Placed(key, room) => {
                    if let Some(menu) = self.menus.iter_mut().find(|menu| menu.key == key)
                        && menu.is_outside()
                    {
                        menu.state = State::Open(room / zoom);
                        menu.has_moved = true;
                    }
                }
                Event::Pointer(key, at) => {
                    self.pointer = Some((key, at));
                    is_gone = false;
                    let at = self.in_window(key, at, zoom);
                    raw.events.extend(at.map(To::PointerMoved));
                }
                Event::PointerLeft(key) => {
                    if self.pointer.is_some_and(|(on, _)| on == key) {
                        self.pointer = None;
                    }
                    if self.pointer.is_none() && !self.in_window {
                        raw.events.push(To::PointerGone);
                    }
                }
                Event::Button(button, pressed) => {
                    let at = self
                        .pointer
                        .and_then(|(key, at)| self.in_window(key, at, zoom));
                    raw.events.extend(at.map(|pos| To::PointerButton {
                        pos,
                        button,
                        pressed,
                        modifiers,
                    }));
                }
                Event::Wheel(unit, delta) => raw.events.push(To::MouseWheel {
                    unit,
                    delta: match unit {
                        egui::MouseWheelUnit::Point => delta / zoom,
                        _ => delta,
                    },
                    phase: egui::TouchPhase::Move,
                    modifiers,
                }),
                Event::Touch(key, finger, phase, at) => {
                    if let Some(at) = self.in_window(key, at, zoom) {
                        self.touch(raw, finger, phase, at, modifiers);
                    }
                }
                Event::Dismissed => dismissed = true,
                Event::Failed(why) => {
                    self.give_up(&why);
                    return false;
                }
            }
        }
        if let Some((key, at)) = self.pointer
            && is_gone
        {
            let at = self.in_window(key, at, zoom);
            raw.events.extend(at.map(To::PointerMoved));
        }
        if dismissed {
            self.close();
        }
        dismissed
    }

    /// As egui-winit does it: the first finger is the pointer as well.
    fn touch(
        &mut self,
        raw: &mut RawInput,
        finger: u64,
        phase: egui::TouchPhase,
        pos: Pos2,
        modifiers: egui::Modifiers,
    ) {
        use egui::TouchPhase::{Cancel, End, Move, Start};
        raw.events.push(egui::Event::Touch {
            device_id: egui::TouchDeviceId(0),
            id: finger.into(),
            phase,
            pos,
            force: None,
        });
        if *self.finger.get_or_insert(finger) != finger {
            return;
        }
        let button = |pressed| egui::Event::PointerButton {
            pos,
            button: egui::PointerButton::Primary,
            pressed,
            modifiers,
        };
        match phase {
            Start => raw
                .events
                .extend([egui::Event::PointerMoved(pos), button(true)]),
            Move => raw.events.push(egui::Event::PointerMoved(pos)),
            End => raw.events.extend([button(false), egui::Event::PointerGone]),
            Cancel => raw.events.push(egui::Event::PointerGone),
        }
        if matches!(phase, End | Cancel) {
            self.finger = None;
        }
    }

    /// Open and close surfaces for the menus that this pass has shown.
    fn update(&mut self, ctx: &Context) {
        let (zoom, now) = (ctx.zoom_factor(), ctx.input(|i| i.time));
        if let Some(first) = self.menus.iter().position(|menu| !menu.is_shown) {
            // The desktop only closes the last one. So those after it open again.
            for menu in self.menus[first..].iter_mut().rev() {
                if let (State::Asked | State::Open(_), Some(desktop)) = (menu.state, &self.desktop)
                {
                    desktop.outbox().send(Command::Close(menu.key));
                    self.painted.lock().unwrap().remove(&menu.key);
                    self.last_key += 1;
                    (menu.key, menu.state, menu.since) = (self.last_key, State::New, now);
                }
            }
            self.menus.retain(|menu| menu.is_shown);
        }
        if self.menus.is_empty() {
            if self.desktop.is_some() {
                self.close();
            }
            return;
        }
        for at in 0..self.menus.len() {
            let menu = &self.menus[at];
            let parent = menu.parent.and_then(|parent| {
                let mut before = self.menus[..at].iter();
                before.find(|menu| menu.layer == parent)
            });
            let parent = parent.filter(|menu| menu.is_outside());
            match menu.state {
                State::New => {
                    if self.desktop.is_none() {
                        match (self.connect)(ctx) {
                            Ok(desktop) => self.desktop = Some(desktop),
                            Err(why) => return self.give_up(&why),
                        }
                    }
                    let command = Command::Open {
                        key: menu.key,
                        parent: parent.map(|menu| menu.key),
                        place: scaled(menu.place, zoom),
                        passive: menu.layer.order == Order::Tooltip,
                    };
                    if let Some(desktop) = &self.desktop {
                        desktop.outbox().send(command);
                    }
                    self.menus[at].state = State::Asked;
                    ctx.request_repaint_after_secs(PATIENCE as f32);
                }
                State::Asked if now - menu.since > PATIENCE => {
                    if let Some(desktop) = &self.desktop {
                        desktop.outbox().send(Command::Close(menu.key));
                    }
                    self.menus[at].state = State::Refused;
                    ctx.request_repaint();
                }
                State::Asked => {
                    let left = PATIENCE - (now - menu.since);
                    ctx.request_repaint_after_secs(left as f32 + 0.01);
                }
                State::Open(_) | State::Refused => {}
            }
        }
    }

    /// Take what egui has drawn for the menus outside, and paint it there if it has changed.
    fn take_shapes(&mut self, ui: &egui::Ui) {
        let ctx = ui.ctx();
        let scale = ctx.pixels_per_point();
        let mut jobs = Vec::new();
        for menu in &self.menus {
            let Some(room) = menu.room() else {
                continue;
            };
            let shapes = ctx.graphics_mut(|layers| std::mem::take(layers.entry(menu.layer)));
            if !matches!(menu.state, State::Open(_)) {
                continue;
            }
            let mut shapes: Vec<ClippedShape> = shapes.all_entries().cloned().collect();
            for shape in &mut shapes {
                // Only the shadow reaches past the room.
                if shape.clip_rect.contains_rect(room.shrink(1.0)) {
                    shape.clip_rect = Rect::EVERYTHING;
                }
            }
            glass::light(ctx, &mut shapes);
            if let Some(below) = below_see_through(ctx, menu.layer) {
                shapes.insert(0, below);
            }
            let painted = self.painted.lock().unwrap();
            if painted
                .get(&menu.key)
                .is_none_or(|(old, at_scale)| **old != shapes || *at_scale != scale)
            {
                jobs.push(Job {
                    key: menu.key,
                    room,
                    shapes: Arc::new(shapes),
                });
            }
        }
        let Some(desktop) = self.desktop.as_ref().filter(|_| !jobs.is_empty()) else {
            return;
        };
        let (outbox, events) = (desktop.outbox().clone(), desktop.events().clone());
        let (painted, ctx) = (self.painted.clone(), ctx.clone());
        // (only then does OpenGL have the letters that are new in this frame)
        let paint = egui_glow::CallbackFn::new(move |_, window| {
            for job in &jobs {
                match job.paint(&ctx, window, scale) {
                    Ok(picture) => {
                        outbox.send(Command::Paint(job.key, picture));
                        let shows = (job.shapes.clone(), scale);
                        painted.lock().unwrap().insert(job.key, shows);
                    }
                    Err(why) => events.push(Event::Failed(why)),
                }
            }
        });
        ui.painter().add(egui::PaintCallback {
            rect: ui.ctx().content_rect(),
            callback: Arc::new(paint),
        });
    }
}

/// The background of the window goes below a menu that lets it through: the desktop would be hard
/// to read on.
fn below_see_through(ctx: &Context, layer: LayerId) -> Option<ClippedShape> {
    let style = ctx.global_style();
    let visuals = &style.visuals;
    if visuals.window_fill.is_opaque() || layer.order == Order::Tooltip {
        return None;
    }
    let area = AreaState::load(ctx, layer.id)?;
    // (egui fades the menu in like this)
    let age = ctx.input(|i| i.time - area.last_became_visible_at.unwrap_or(i.time));
    let part = egui::remap_clamp(age as f32, 0.0..=style.animation_time, 0.0..=1.0);
    let color = visuals.panel_fill.gamma_multiply(part);
    let shape = RectShape::filled(area.rect(), visuals.menu_corner_radius, color);
    Some(ClippedShape {
        clip_rect: Rect::EVERYTHING,
        shape: shape.into(),
    })
}

impl egui::Plugin for Outside {
    fn debug_name(&self) -> &'static str {
        "outside"
    }

    fn on_begin_pass(&mut self, _: &mut egui::Ui) {
        for menu in &mut self.menus {
            menu.is_shown = false;
        }
    }

    fn on_end_pass(&mut self, ui: &mut egui::Ui) {
        self.update(ui.ctx());
        self.take_shapes(ui);
    }
}

/// A menu to paint.
struct Job {
    key: Key,
    room: Rect,
    shapes: Arc<Vec<ClippedShape>>,
}

/// How far the shapes reach out of the room, in whole points of the desktop.
fn margin(shapes: &[ClippedShape], room: Rect, zoom: f32) -> f32 {
    let drawn = shapes
        .iter()
        .map(|shape| {
            shape
                .shape
                .visual_bounding_rect()
                .intersect(shape.clip_rect)
        })
        .filter(|rect| rect.is_positive())
        .fold(room, Rect::union);
    let (before, after) = (room.min - drawn.min, drawn.max - room.max);
    (before.max(after).max_elem().min(MAX_MARGIN) * zoom).ceil()
}

impl Job {
    fn paint(
        &self,
        ctx: &Context,
        window: &egui_glow::Painter,
        scale: f32,
    ) -> Result<Picture, String> {
        let zoom = ctx.zoom_factor();
        let menu = (self.room.size() * zoom).round().max(Vec2::splat(1.0));
        let margin = margin(&self.shapes, self.room, zoom);
        let size = menu + Vec2::splat(2.0 * margin);
        let pixels = [size.x, size.y].map(|side| (side * scale / zoom).round() as u32);
        let corner = self.room.min - Vec2::splat(margin / zoom);
        let mut shapes = (*self.shapes).clone();
        for shape in &mut shapes {
            shape.transform(egui::emath::TSTransform::from_translation(
                -corner.to_vec2(),
            ));
        }
        let mut primitives = ctx.tessellate(shapes, scale);
        let rgba = Canvas::with(window, |canvas| {
            for primitive in &mut primitives {
                if let Primitive::Mesh(mesh) = &mut primitive.primitive {
                    mesh.texture_id = canvas.texture(window, mesh.texture_id);
                }
            }
            canvas.paint(pixels, scale, &primitives)
        })??;
        // OpenGL starts at the bottom.
        let rows = rgba.chunks_exact(pixels[0] as usize * 4).rev().flatten();
        let mut bgra: Vec<u8> = rows.copied().collect();
        bgra.chunks_exact_mut(4).for_each(|pixel| pixel.swap(0, 2));
        Ok(Picture {
            menu,
            margin,
            pixels,
            bgra,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::ui::menu::{self, Row};
    use crossbeam_channel::Receiver;
    use egui::{Event as To, Key as Keyboard, PointerButton, Sense, vec2};

    const WINDOW: Vec2 = vec2(800.0, 300.0);
    const POINTER: Pos2 = pos2(100.0, 200.0);
    const ROWS: usize = 20;

    /// A window with a menu, on a desktop that only does what the test says.
    struct Test {
        ctx: Context,
        time: f64,
        asked: Arc<Mutex<Option<Receiver<Command>>>>,
        /// The rows that were clicked.
        clicked: Vec<usize>,
        /// How many rows there are, of which the first one has a menu, too.
        rows: usize,
        /// Where they are, and that of the inner menu.
        at: Vec<Rect>,
        inner: Option<Rect>,
        /// The texts that went to the window.
        in_window: Vec<String>,
    }

    impl Test {
        fn new() -> Self {
            let ctx = Context::default();
            ctx.add_plugin(crate::ui::presses::Presses::default());
            let asked: Arc<Mutex<Option<Receiver<Command>>>> = Arc::default();
            let kept = asked.clone();
            let connect = move |ctx: &Context| {
                let (desktop, commands) = Desktop::pretend(ctx.clone());
                *kept.lock().unwrap() = Some(commands);
                Ok(desktop)
            };
            install_with(&ctx, Box::new(connect));
            Self {
                ctx,
                time: 0.0,
                asked,
                clicked: vec![],
                rows: ROWS,
                at: vec![],
                inner: None,
                in_window: vec![],
            }
        }

        /// With the menu open.
        fn open() -> Self {
            let mut test = Self::new();
            test.open_menu();
            test
        }

        fn open_menu(&mut self) {
            self.frame(vec![To::PointerMoved(POINTER)]);
            for pressed in [true, false] {
                self.frame(vec![button(POINTER, PointerButton::Secondary, pressed)]);
            }
        }

        fn frame(&mut self, events: Vec<To>) {
            self.time += 0.05;
            let mut input = RawInput {
                time: Some(self.time),
                screen_rect: Some(Rect::from_min_size(Pos2::ZERO, WINDOW)),
                events,
                ..Default::default()
            };
            inject(&self.ctx, &mut input);
            let ctx = self.ctx.clone();
            let mut output = ctx.run_ui(input, |ui| {
                (self.at, self.inner) = Default::default();
                let folder = ui.interact(ui.max_rect(), "folder".into(), Sense::click());
                menu::context(&folder, |ui| {
                    for n in 0..self.rows {
                        if n == 0 {
                            Row::new("", "More").submenu(ui, |ui| {
                                self.inner = Some(ui.add(Row::new("", "Inner")).rect);
                            });
                            continue;
                        }
                        let row = ui.add(Row::new("", format!("Row {n}")));
                        self.at.push(row.rect);
                        if row.clicked() {
                            self.clicked.push(n);
                            ui.close();
                        }
                    }
                });
            });
            output.textures_delta.clear();
            let texts = output.shapes.iter().filter_map(|shape| match &shape.shape {
                egui::Shape::Text(text) => Some(text.galley.text().to_owned()),
                _ => None,
            });
            self.in_window = texts.collect();
        }

        fn is_open(&self) -> bool {
            Popup::is_any_open(&self.ctx)
        }

        /// What was asked of the desktop since the last time.
        fn asked(&self) -> Vec<Command> {
            let asked = self.asked.lock().unwrap();
            asked.iter().flat_map(Receiver::try_iter).collect()
        }

        /// The only surface that was asked for.
        fn opened(&self) -> (Key, Option<Key>, Place) {
            let opened = self
                .asked()
                .into_iter()
                .filter_map(|command| match command {
                    Command::Open {
                        key, parent, place, ..
                    } => Some((key, parent, place)),
                    _ => None,
                });
            let opened: Vec<_> = opened.collect();
            assert_eq!(opened.len(), 1);
            opened[0]
        }

        fn says(&mut self, events: impl IntoIterator<Item = Event>) {
            self.ctx.with_plugin(|outside: &mut Outside| {
                let desktop = outside.desktop.as_ref().expect("a menu outside");
                events
                    .into_iter()
                    .for_each(|event| desktop.events().push(event));
            });
            self.frame(vec![]);
        }

        /// Give the menu that was asked for a room with this corner.
        fn place(&mut self, corner: Pos2) -> (Key, Rect) {
            let (key, _, place) = self.opened();
            let room = Rect::from_min_size(corner, place.size);
            self.says([Event::Placed(key, room)]);
            (key, room)
        }
    }

    fn button(pos: Pos2, button: PointerButton, pressed: bool) -> To {
        To::PointerButton {
            pos,
            button,
            pressed,
            modifiers: Default::default(),
        }
    }

    #[test]
    fn a_menu_that_fits_stays_in_the_window() {
        let mut test = Test::new();
        test.rows = 5;
        test.open_menu();
        test.frame(vec![]);
        assert!(test.is_open() && test.asked.lock().unwrap().is_none());
        assert!(test.in_window.contains(&"Row 3".into()));
    }

    #[test]
    fn a_menu_that_is_too_high_gets_its_full_height_outside() {
        let mut test = Test::open();
        let (key, parent, place) = test.opened();
        assert_eq!((parent, place.side), (None, Side::Below));
        assert_eq!(place.beside, Rect::from_pos(POINTER));
        assert!(place.size.y > ROWS as f32 * 32.0, "{place:?}");
        // until it has its place, nobody can see it or click it
        test.frame(vec![]);
        assert!(test.in_window.is_empty(), "{:?}", test.in_window);
        assert!(test.at.iter().all(|row| row.right() < -1000.0));
        let room = Rect::from_min_size(pos2(100.0, -50.0), place.size);
        test.says([Event::Placed(key, room)]);
        // it is where it belongs from the first frame on
        assert!(test.is_open() && test.in_window.is_empty());
        assert_eq!(test.at.len(), ROWS - 1);
        assert!(test.at.iter().all(|row| room.contains_rect(*row)));
        assert!(test.at.iter().all(|row| row.height() == 32.0));
        assert!(test.at.last().unwrap().bottom() > WINDOW.y + 100.0);
        // it is the same menu, so nothing else is asked for
        assert!(test.asked().is_empty());
        // for all but the menu, the window is as large as it was
        assert_eq!(test.ctx.content_rect().size(), WINDOW);
    }

    #[test]
    fn a_click_outside_is_for_the_row_that_is_there() {
        for zoom in [1.0, 1.25] {
            let mut test = Test::new();
            test.ctx.set_zoom_factor(zoom);
            test.open_menu();
            let (key, room) = test.place(pos2(130.0, 60.0));
            test.frame(vec![]);
            let row = test.at[14];
            assert!(row.top() > WINDOW.y);
            let at = (row.center() * zoom - room.min).to_pos2();
            test.says([Event::Pointer(key, at)]);
            test.says([Event::Button(PointerButton::Primary, true)]);
            assert!(test.clicked.is_empty());
            test.says([Event::Button(PointerButton::Primary, false)]);
            assert_eq!(test.clicked, [15], "{zoom}");
            test.frame(vec![]);
            assert!(!test.is_open());
            assert!(matches!(
                test.asked()[..],
                [Command::Close(closed), Command::End] if closed == key
            ));
            assert_eq!(test.clicked, [15]);
        }
    }

    #[test]
    fn the_keyboard_works_as_in_the_window() {
        let mut test = Test::open();
        test.place(pos2(100.0, 0.0));
        test.frame(vec![]);
        let row = test.at[9].center();
        test.ctx.memory_mut(|memory| {
            let layer = memory.layer_id_at(row).unwrap();
            assert_eq!(layer.order, Order::Foreground);
        });
        let press = |key, pressed| To::Key {
            key,
            physical_key: None,
            pressed,
            repeat: false,
            modifiers: Default::default(),
        };
        test.frame(vec![press(Keyboard::Escape, true)]);
        test.frame(vec![press(Keyboard::Escape, false)]);
        assert!(!test.is_open());
        assert!(matches!(test.asked().last(), Some(Command::End)));
    }

    #[test]
    fn a_menu_in_a_menu_outside_is_outside_too() {
        let mut test = Test::open();
        let (key, room) = test.place(pos2(100.0, 0.0));
        test.frame(vec![]);
        test.says([Event::Pointer(key, pos2(50.0, 20.0))]);
        for _ in 0..3 {
            test.frame(vec![]);
        }
        let (inner, parent, place) = test.opened();
        assert_eq!((parent, place.side), (Some(key), Side::Right));
        assert!(room.contains_rect(place.beside), "{place:?}");
        // it closes before the other one
        let corner = pos2(room.right() + 5.0, 0.0);
        test.says([Event::Placed(
            inner,
            Rect::from_min_size(corner, place.size),
        )]);
        test.frame(vec![]);
        assert!(test.inner.unwrap().left() > room.right());
        test.says([Event::Pointer(inner, pos2(50.0, 20.0))]);
        test.frame(vec![]);
        assert!(test.inner.is_some() && test.is_open());
        test.says([
            Event::Button(PointerButton::Primary, true),
            Event::Button(PointerButton::Primary, false),
        ]);
        test.frame(vec![]);
        assert!(!test.is_open() && test.clicked.is_empty());
        let closed: Vec<_> = test
            .asked()
            .into_iter()
            .filter_map(|command| match command {
                Command::Close(key) => Some(key),
                _ => None,
            })
            .collect();
        assert_eq!(closed, [inner, key]);
    }

    #[test]
    fn without_a_surface_the_menu_is_in_the_window() {
        // no answer
        let mut test = Test::open();
        for _ in 0..8 {
            test.frame(vec![]);
        }
        assert!(test.is_open() && test.in_window.contains(&"Row 3".into()));
        let asked = test.asked();
        assert!(matches!(
            asked[..],
            [Command::Open { .. }, Command::Close(_)]
        ));
        // an error, also later
        let mut test = Test::open();
        test.place(pos2(100.0, 0.0));
        test.says([Event::Failed("gone".into())]);
        test.frame(vec![]);
        assert!(test.is_open() && test.in_window.contains(&"Row 3".into()));
        // switched off
        let mut test = Test::new();
        set_on(&test.ctx, false);
        test.open_menu();
        test.frame(vec![]);
        assert!(test.asked.lock().unwrap().is_none());
        assert!(test.is_open() && test.in_window.contains(&"Row 3".into()));
    }

    #[test]
    fn a_click_elsewhere_closes_it() {
        // on another window
        let mut test = Test::open();
        test.place(pos2(100.0, 0.0));
        test.frame(vec![To::WindowFocused(false)]);
        assert!(!test.is_open());
        assert!(matches!(test.asked()[..], [Command::End]));
        // the desktop knows
        let mut test = Test::open();
        test.place(pos2(100.0, 0.0));
        test.says([Event::Dismissed]);
        assert!(!test.is_open());
        // in the window, beside the menu
        let mut test = Test::open();
        test.place(pos2(100.0, 0.0));
        test.frame(vec![To::PointerMoved(pos2(20.0, 20.0))]);
        for pressed in [true, false] {
            let at = pos2(20.0, 20.0);
            test.frame(vec![button(at, PointerButton::Primary, pressed)]);
        }
        test.frame(vec![]);
        assert!(!test.is_open() && test.clicked.is_empty());
    }

    #[test]
    fn the_pointer_is_never_lost_between_the_window_and_the_menu() {
        let mut test = Test::open();
        let (key, room) = test.place(pos2(100.0, 0.0));
        let on_menu = pos2(50.0, 100.0);
        let pointer = |test: &Test| test.ctx.input(|i| i.pointer.latest_pos());
        // the window says only later that the pointer has left it
        test.says([Event::Pointer(key, on_menu)]);
        test.frame(vec![To::PointerGone]);
        assert_eq!(pointer(&test), Some(room.min + on_menu.to_vec2()));
        // and first that it is back
        let back = pos2(20.0, 20.0);
        test.frame(vec![To::PointerMoved(back)]);
        test.says([Event::PointerLeft(key)]);
        assert_eq!(pointer(&test), Some(back));
        // to nowhere
        test.says([Event::Pointer(key, on_menu)]);
        test.frame(vec![To::PointerGone]);
        test.says([Event::PointerLeft(key)]);
        assert_eq!(pointer(&test), None);
    }

    #[test]
    fn a_finger_is_a_pointer_as_well() {
        use egui::TouchPhase::{End, Start};
        let mut test = Test::open();
        let (key, room) = test.place(pos2(100.0, 0.0));
        test.frame(vec![]);
        let at = (test.at[14].center() - room.min).to_pos2();
        for phase in [Start, End] {
            // (the second finger only does what egui makes of two)
            test.says([Event::Touch(key, 1, phase, at)]);
        }
        assert_eq!(test.clicked, [15]);
    }

    #[test]
    fn a_menu_that_grows_asks_for_more_room() {
        let mut test = Test::open();
        let (key, _) = test.place(pos2(100.0, 0.0));
        test.frame(vec![]);
        test.rows += 1;
        test.frame(vec![]);
        test.frame(vec![]);
        let asked = test.asked();
        let [Command::Move(moved, place)] = asked[..] else {
            panic!("{}", asked.len());
        };
        assert_eq!(moved, key);
        assert!(place.size.y > (ROWS + 1) as f32 * 32.0);
    }

    #[test]
    fn the_shadow_makes_the_picture_larger() {
        let room = Rect::from_min_size(pos2(10.0, 10.0), vec2(100.0, 100.0));
        let shape = |rect: Rect, clip_rect| ClippedShape {
            clip_rect,
            shape: RectShape::filled(rect, 0.0, egui::Color32::BLACK).into(),
        };
        let shadow = room.expand(12.0).translate(vec2(0.0, 5.0));
        let shapes = [
            shape(shadow, Rect::EVERYTHING),
            shape(room.expand(40.0), room),
        ];
        assert_eq!(margin(&shapes, room, 1.0), 17.0);
        assert_eq!(margin(&shapes, room, 1.5), 26.0);
        assert_eq!(margin(&shapes[1..], room, 1.0), 0.0);
    }
}
