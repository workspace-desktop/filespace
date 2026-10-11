# egui 0.36 API notes (Cockpit)

Versions: egui, eframe, egui_extras 0.36.2; egui-phosphor 0.14.0 (epaint/ecolor/emath 0.36.2).
Source: `~/.cargo/registry/src/index.crates.io-1949cf8c6b5b557f/`. All signatures were grepped from there.

No CHANGELOG.md exists for egui, eframe or egui_extras in the registry. Only egui-phosphor ships one, and it only records egui bumps (0.9=egui 0.31 ... 0.14=egui 0.36). "Changed" notes below come from the source: deprecations, removed symbols, renamed parameters.

Cockpit's eframe dep is `eframe = "0.36"` with default features only. That means wgpu renderer, **no `persistence`, no `glow`**. egui_extras uses `all_loaders`.

---

## 0. Old -> 0.36 map

| Older (0.27–0.31) | 0.36 | Notes |
|---|---|---|
| `SidePanel::left/right`, `TopBottomPanel::top/bottom` | `egui::Panel::left/right/top/bottom` | Both old types absent. |
| `Panel::show_inside(ui, f)`, `CentralPanel::show_inside` | `.show(ui, f)` | `show_inside` is `#[deprecated]`. |
| `ui.close_menu()` | `ui.close()` | `ui.close_kind(UiKind)` for a specific container. |
| `ctx.style_mut(f)` | `ctx.global_style_mut(f)`, `ctx.all_styles_mut(f)`, `ctx.style_mut_of(Theme, f)` | No `Context::style_mut`. `ui.style_mut()` is per Ui. |
| `ui.allocate_new_ui(..)` | `ui.allocate_ui(size, f)`, `ui.scope_builder(UiBuilder, f)`, `ui.new_child(UiBuilder)` | `allocate_new_ui` absent. |
| `egui::Rounding`, `rounding:` | `egui::CornerRadius` (u8 fields), `corner_radius:` | `Rounding` absent. `From<f32>` and `From<u8>` work. |
| `Margin` with f32 fields | `Margin` with i8 fields | `Margin::same(i8)`, `From<f32>`, `From<i8>`, `From<Vec2>`. |
| `painter.rect_stroke(r, rounding, stroke)` | `rect_stroke(r, radius, stroke, StrokeKind)` | 4th arg required. |
| `ScrollArea::id_source` | `ScrollArea::id_salt` | `id_source` absent on ScrollArea. |
| `visuals.window_rounding`, `widgets.*.rounding`, `menu_rounding` | `window_corner_radius`, `widgets.*.corner_radius`, `menu_corner_radius` | |
| `Window::new(impl Into<WidgetText>)`, `ui.button(impl Into<WidgetText>)` | `impl IntoAtoms<'a>` | String literals still work. |
| `frame.close()` (eframe) | `ctx.send_viewport_cmd(ViewportCommand::Close)` | eframe `Frame` has no `close`. |
| `fn update(&mut self, ctx, frame)` | `fn ui(&mut self, ui, frame)` + optional `fn logic(&mut self, ctx, frame)` | `update` absent. |
| `ui.image_button(..)` | `ui.add(egui::Button::image(..))` | `image_button` absent. |
| `Frame::rounding(..)` | `Frame::corner_radius(..)` | |
| `TextEdit::id_source` | `id_salt` | `id_source` still exists; use `id_salt`. |

Deprecated in 0.36 (the only `#[deprecated]` items in egui): `Panel::show_inside`, `Panel::show_animated_inside` (use `show_collapsible`), `Panel::show_animated_between_inside` (use `show_switched`), `CentralPanel::show_inside`, `ime_event` items, and one unused `style.rs` item.

---

## 1. eframe: App, run_native, NativeOptions, CreationContext

```rust
pub trait App {
    fn logic(&mut self, ctx: &egui::Context, frame: &mut Frame) {}   // no UI; also runs while hidden
    fn ui(&mut self, ui: &mut egui::Ui, frame: &mut Frame);          // REQUIRED. Ui has no margin/bg
    fn save(&mut self, storage: &mut dyn Storage) {}                 // only with "persistence" feature
    fn on_exit(&mut self) {}                                         // with "glow": (&mut self, gl: Option<&glow::Context>)
    fn auto_save_interval(&self) -> Duration { /* 30 s */ }
    fn clear_color(&self, visuals: &egui::Visuals) -> [f32; 4] { /* default */ }
    fn persist_egui_memory(&self) -> bool { true }
    fn raw_input_hook(&mut self, ctx: &egui::Context, raw_input: &mut egui::RawInput) {}
}
```

```rust
use eframe::egui;

struct MyApp { query: String }

impl eframe::App for MyApp {
    fn ui(&mut self, ui: &mut egui::Ui, _frame: &mut eframe::Frame) {
        egui::CentralPanel::default().show(ui, |ui| {   // margin + background
            ui.label(&self.query);
        });
    }
    // Never called in Cockpit: "persistence" is not enabled.
    fn save(&mut self, storage: &mut dyn eframe::Storage) {
        eframe::set_value(storage, "query", &self.query);   // get_value::<T>(storage, key) to read
    }
}

fn main() -> eframe::Result {                               // Result<(), eframe::Error>
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_title("Cockpit")
            .with_app_id("cockpit")                         // also the persistence folder name
            .with_inner_size([1280.0, 800.0])               // impl Into<Vec2>
            .with_min_inner_size([640.0, 400.0])
            .with_drag_and_drop(true),                      // Option<bool>; on Windows drops are empty if off
        ..Default::default()
    };
    eframe::run_native("Cockpit", options, Box::new(|cc: &eframe::CreationContext<'_>| {
        egui_extras::install_image_loaders(&cc.egui_ctx);
        Ok(Box::new(MyApp { query: String::new() }))
    }))
}
```

- `run_native(app_name: &str, native_options: NativeOptions, app_creator: AppCreator<'_>) -> Result`. `run_native_ext` also takes `Option<egui::Context>`.
- `AppCreator = Box<dyn FnOnce(&CreationContext<'_>) -> Result<Box<dyn App>, DynError>>`. The closure needs the `&eframe::CreationContext<'_>` annotation.
- Default renderer is **wgpu**. Glow is opt-in.
- `CreationContext`: `egui_ctx: egui::Context`, `integration_info`, `storage: Option<&dyn Storage>` (always `None` without `persistence`, verified in `create_storage`), `wgpu_render_state: Option<egui_wgpu::RenderState>`. `gl` and `get_proc_address` exist only with `glow`.
- `NativeOptions`: `viewport`, `renderer`, `centered`, `persist_window`, `persistence_path`, `dithering`, `run_and_return`, `multisampling`, `window_builder` / `event_loop_builder` hooks, `glow_options`, `wgpu_options`.
- `eframe::Frame`: `info`, `storage`, `storage_mut`, `winit_window`, `gl` (glow), `wgpu_render_state`, `is_web`, `register_native_glow_texture`. No `close()`.
- `ViewportBuilder` setters (`with_*`): `title(impl Into<String>)`, `app_id(impl Into<String>)`, `inner_size(impl Into<Vec2>)`, `min_inner_size`, `max_inner_size`, `position(impl Into<Pos2>)`, `drag_and_drop(bool)`, `resizable`, `decorations`, `transparent`, `maximized`, `fullscreen`, `visible`, `icon(impl Into<Arc<IconData>>)`, `always_on_top()`, `close_button`, `minimize_button`, `maximize_button`.
- Veto a close: `ctx.input(|i| i.viewport().close_requested())`, then `ViewportCommand::CancelClose`. The `on_exit` doc comment mentions `on_close_event`, which does not exist.

---

## 2. Panels

```rust
// Side/top/bottom panels first, CentralPanel last (it takes the remainder).
egui::Panel::top("menu_bar").show(ui, |ui| { /* MenuBar */ });

egui::Panel::left("nav")
    .resizable(true)
    .default_size(220.0)          // initial OUTER width, incl. margins
    .min_size(120.0)
    .max_size(400.0)              // or .size_range(120.0..=400.0)
    .show(ui, |ui| { /* ... */ });

egui::Panel::bottom("status").exact_size(24.0).show(ui, |ui| { ui.label("ready"); });

egui::CentralPanel::default().show(ui, |ui| { /* ... */ });
egui::CentralPanel::no_frame().show(ui, |ui| { /* no margin/bg */ });
```

```rust
impl Panel {
    pub fn left(id: impl Into<Id>) -> Self;                // also right / top / bottom
    pub fn resizable(self, resizable: bool) -> Self;
    pub fn default_size(self, default_size: f32) -> Self;
    pub fn min_size(self, min_size: f32) -> Self;
    pub fn max_size(self, max_size: f32) -> Self;
    pub fn size_range(self, size_range: impl Into<Rangef>) -> Self;
    pub fn exact_size(self, size: f32) -> Self;
    pub fn frame(self, frame: Frame) -> Self;
    pub fn show_separator_line(self, show_separator_line: bool) -> Self;
    pub fn drag_to_open(self, drag_to_open: bool) -> Self;
    pub fn show<R>(self, ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R>;
    pub fn show_collapsible<R>(..);   // animated collapse (replaces show_animated_inside)
    pub fn show_switched<R>(..);      // replaces show_animated_between_inside
}
impl CentralPanel {
    pub fn no_frame() -> Self;  pub fn default_margins() -> Self;  // also Default
    pub fn frame(self, frame: Frame) -> Self;
    pub fn show<R>(self, ui: &mut Ui, add_contents: impl FnOnce(&mut Ui) -> R) -> InnerResponse<R>;
}
```

- Panels take `&mut Ui`, so `App::ui` passes its `ui` straight in. `Window`, `Modal` and `Area` take `&egui::Context` instead (`ui.ctx()`).
- Panel styling: `.frame(egui::Frame::side_top_panel(ui.style()))`. Other constructors: `Frame::central_panel`, `window`, `menu`, `popup`, `group`.

---

## 3. Context menus, menu bar, popups, close

```rust
// Context menu on any widget that senses clicks
let resp = ui.add(egui::Label::new(&row.name).sense(egui::Sense::click()));
resp.context_menu(|ui| {                       // -> Option<InnerResponse<()>>
    if ui.button("Copy name").clicked() {
        ui.ctx().copy_text(row.name.clone());
        ui.close();
    }
});
let open: bool = resp.context_menu_opened();
```

```rust
// Menu bar (in App::ui)
egui::MenuBar::new().ui(ui, |ui| {             // MenuBar::ui(self, ui: &mut Ui, content) -> InnerResponse<R>
    ui.menu_button("File", |ui| {              // -> InnerResponse<Option<R>>
        if ui.button("Quit").clicked() {
            ui.send_viewport_cmd(egui::ViewportCommand::Close);   // Ui: Deref<Target = Context>
            ui.close();
        }
        ui.menu_button("Recent", |ui| { ui.label("..."); });      // nested -> submenu automatically
    });
});
```

Submenus: `ui.menu_button` inside a menu becomes a `SubMenuButton` (`menu::is_in_menu`). Explicit forms: `egui::MenuButton::new(atoms).ui(ui, f)`, `egui::SubMenuButton::new(atoms).ui(ui, f)`.

Closing:
- `ui.close()`: closes the nearest closable ancestor (menu, popup, context menu, window). Does not cross an `Area`.
- `ui.close_kind(UiKind::Window)`: closes the nearest ancestor of that kind.
- `ui.should_close()`, `ui.will_parent_close()`, `response.set_close()`, `response.should_close()`.

Popup API (`egui::Popup`):

```rust
let btn = ui.button("Options");
egui::Popup::menu(&btn).show(|ui| { ui.label("body"); });     // open on click, top_down_justified

// Explicit open state
let id = egui::Id::new("filter_popup");
egui::Popup::new(id, ui.ctx().clone(), &btn, ui.layer_id())
    .open_bool(&mut self.filter_open)
    .close_behavior(egui::PopupCloseBehavior::CloseOnClickOutside)
    .at_pointer()
    .show(|ui| { ui.label("..."); });                          // -> Option<InnerResponse<R>>

egui::Popup::is_id_open(ctx, id);  egui::Popup::open_id(ctx, id);
egui::Popup::close_id(ctx, id);    egui::Popup::close_all(ctx);  egui::Popup::is_any_open(ctx);
```

- Constructors: `Popup::menu(&Response)`, `Popup::context_menu(&Response)` (opens at pointer), `Popup::from_toggle_button_response(&Response)`, `Popup::from_response(&Response)`, `Popup::new(id, ctx, anchor: impl Into<PopupAnchor>, layer_id)`.
- Builders: `kind`, `open(bool)`, `open_bool(&mut bool)`, `open_memory`, `at_pointer()`, `at_position(Pos2)`, `anchor`, `align(RectAlign)`, `gap(f32)`, `frame`, `width`, `layout`, `sense`, `interactable`, `id`.
- `PopupCloseBehavior`: `CloseOnClick`, `CloseOnClickOutside`, `IgnoreClicks`.

---

## 4. Modal, Window, Area, Tooltip

```rust
// Modal: show takes &Context
let m = egui::Modal::new(egui::Id::new("confirm_delete"))
    .show(ui.ctx(), |ui| {                     // -> ModalResponse<T>
        ui.label("Delete this file?");
        ui.button("Delete").clicked()          // T = bool
    });
if m.inner { /* confirmed */ }
if m.should_close() { self.confirm_open = false; }   // backdrop click, or Esc on the top modal
```

`ModalResponse<T> { response, backdrop_response, inner: T, is_top_modal, any_popup_open }`. `Modal::new(id)`, `frame`, `backdrop_color`, `area(Area)`, `Modal::default_area(id)`.

```rust
// Window: show(&Context) -> Option<InnerResponse<Option<R>>>; None when `open` is false
let mut open = self.settings_open;
egui::Window::new("Settings")                  // title: impl IntoAtoms<'a>
    .open(&mut open)
    .resizable(true)
    .default_size([420.0, 300.0])
    .collapsible(false)
    .show(ui.ctx(), |ui| { /* ... */ });
self.settings_open = open;
```

Window extras: `anchor(Align2, offset)`, `fixed_pos`, `default_pos`, `fixed_size`, `auto_sized()`, `scroll(impl Into<Vec2b>)`, `title_bar(bool)`, `movable(bool)`, `order(Order)`, `from_viewport(ViewportId, ViewportBuilder)`.

```rust
// Area: floating, no frame
let r = egui::Area::new(egui::Id::new("overlay"))
    .order(egui::Order::Foreground)
    .anchor(egui::Align2::RIGHT_TOP, [-8.0, 8.0])
    .show(ui.ctx(), |ui| { ui.label("..."); });   // -> InnerResponse<R>
```

Tooltips:

```rust
let r = ui.button("Save")
    .on_hover_text("Ctrl+S")                       // impl Into<WidgetText>
    .on_hover_text_at_pointer("at pointer")
    .on_hover_ui(|ui| { ui.strong("Save"); })
    .on_disabled_hover_text("Needs a file open")
    .on_hover_cursor(egui::CursorIcon::PointingHand);

egui::Tooltip::for_widget(&r).at_pointer().show(|ui| { ui.label("..."); });   // manual
r.is_tooltip_open();
```

---

## 5. ScrollArea, Sense, Response, allocation

```rust
let row_h = ui.text_style_height(&egui::TextStyle::Body);
egui::ScrollArea::vertical()
    .id_salt("log")                                  // NOT id_source
    .auto_shrink([false, false])
    .show_rows(ui, row_h, self.lines.len(), |ui, range| {
        for i in range { ui.label(&self.lines[i]); }
    });                                              // -> ScrollAreaOutput<R>

egui::ScrollArea::both().show_viewport(ui, |ui, viewport: egui::Rect| { /* ... */ });
```

- Constructors: `vertical()`, `horizontal()`, `both()`, `neither()`, `new(impl Into<Vec2b>)`.
- Builders: `id_salt(impl AsIdSalt)`, `max_height`, `max_width`, `auto_shrink(impl Into<Vec2b>)`, `stick_to_bottom`, `stick_to_right`, `scroll_offset(Vec2)`, `vertical_scroll_offset(f32)`, `scroll_bar_visibility`, `content_margin`, `animated(bool)`.
- `show(ui, |ui| ..)`, `show_rows(ui, row_height_sans_spacing: f32, total_rows: usize, |ui, Range<usize>| ..)`, `show_viewport(ui, |ui, Rect| ..)`.

Scrolling to content:

```rust
response.scroll_to_me(Some(egui::Align::Center));
ui.scroll_to_rect(rect, Some(egui::Align::Center));
ui.scroll_to_cursor(Some(egui::Align::BOTTOM));
ui.scroll_with_delta(egui::vec2(0.0, -40.0));
```

Sense: `Sense::hover()`, `click()`, `drag()`, `click_and_drag()`, `focusable_noninteractive()`.

Response (fields: `rect`, `id`, `layer_id`):

```rust
r.clicked()  r.double_clicked()  r.triple_clicked()  r.secondary_clicked()  r.middle_clicked()
r.clicked_by(PointerButton)  r.double_clicked_by(PointerButton)
r.hovered()  r.contains_pointer()  r.highlighted()  r.enabled()
r.has_focus()  r.gained_focus()  r.lost_focus()  r.request_focus()  r.surrender_focus()
r.dragged()  r.dragged_by(PointerButton)  r.drag_started()  r.drag_stopped()
r.drag_delta() -> Vec2   r.total_drag_delta() -> Option<Vec2>   r.drag_motion() -> Vec2
r.hover_pos() -> Option<Pos2>   r.interact_pointer_pos() -> Option<Pos2>
r.changed()  r.mark_changed()  r.interact(Sense) -> Response
```

Drag and drop (`Payload: Any + Send + Sync`):

```rust
if r.drag_started() { r.dnd_set_drag_payload(RowDrag { idx }); }           // source
if let Some(p) = r.dnd_hover_payload::<RowDrag>() { /* Option<Arc<RowDrag>>: show hint */ }
if let Some(p) = r.dnd_release_payload::<RowDrag>() { /* drop here */ }
```

Allocation and interaction:

```rust
let r: Response                 = ui.allocate_response(desired_size, Sense::click());
let (rect, r)                   = ui.allocate_exact_size(size, Sense::click());
let (rect, r)                   = ui.allocate_at_least(min_size, Sense::click());
let r: Response                 = ui.allocate_rect(rect, Sense::click());   // advances cursor
let r: Response                 = ui.interact(rect, id, Sense::click());    // no space allocated
let (r, painter)                = ui.allocate_painter(size, Sense::drag());
ui.allocate_ui(desired_size, |ui| ..);                                       // allocate_ui_with_layout(size, layout, f)
```

---

## 6. Painter, colours, shapes, corner radius, margin

```rust
let p = ui.painter();                          // ui.painter_at(rect) for a clipped one
p.rect_filled(rect, egui::CornerRadius::same(4), egui::Color32::from_gray(40));
p.rect_stroke(rect, 4.0, egui::Stroke::new(1.0, color), egui::StrokeKind::Inside);
p.rect(rect, egui::CornerRadius::same(4), fill, stroke, egui::StrokeKind::Middle);
p.circle_filled(center, 4.0, color);
p.line_segment([a, b], egui::Stroke::new(2.0, color));
p.hline(x_range, y, stroke);   p.vline(x, y_range, stroke);

let rect = p.text(pos, egui::Align2::LEFT_TOP, "label", egui::FontId::proportional(14.0), color);
let galley = p.layout_no_wrap(String::from("label"), font_id, color);   // Arc<Galley>
p.galley(pos, galley, color);                                             // fallback colour
let galley = p.layout(text, font_id, color, wrap_width);

p.image(texture.id(), dest_rect, uv_rect, egui::Color32::WHITE);          // TextureId, not handle
p.add(shape);                                                             // impl Into<Shape>
```

Painter signatures:
- `rect(&self, rect: Rect, corner_radius: impl Into<CornerRadius>, fill_color: impl Into<Color32>, stroke: impl Into<Stroke>, stroke_kind: StrokeKind) -> ShapeIdx`
- `rect_filled(&self, rect, corner_radius: impl Into<CornerRadius>, fill_color: impl Into<Color32>) -> ShapeIdx`
- `rect_stroke(&self, rect, corner_radius: impl Into<CornerRadius>, stroke: impl Into<Stroke>, stroke_kind: StrokeKind) -> ShapeIdx`
- `text(&self, pos: Pos2, anchor: Align2, text: impl ToString, font_id: FontId, text_color: Color32) -> Rect`
- `layout(&self, text: String, font_id: FontId, color: Color32, wrap_width: f32) -> Arc<Galley>`
- `galley(&self, pos: Pos2, galley: Arc<Galley>, fallback_color: Color32)`
- `image(&self, texture_id: TextureId, rect: Rect, uv: Rect, tint: Color32) -> ShapeIdx`

Types:
- `StrokeKind`: `Inside | Middle | Outside`. `Stroke::new(width: f32, color: impl Into<Color32>)`.
- `Color32`: `from_rgb`, `from_rgba_unmultiplied`, `from_rgba_premultiplied`, `from_gray`, `from_black_alpha`, `from_white_alpha`, `gamma_multiply(f32)`, `linear_multiply(f32)`, `to_opaque()`, `to_normalized_gamma_f32()`.
- `Shape` variants: `Noop`, `Vec`, `Circle`, `Ellipse`, `LineSegment { points, stroke }`, `Path`, `Rect(RectShape)`, `Text`, `Mesh(Arc<Mesh>)`, `QuadraticBezier`, `CubicBezier`, `Callback`. `Shape::image(texture_id, rect, uv, tint)` builds a textured mesh.
- `CornerRadius { nw: u8, ne: u8, sw: u8, se: u8 }`: `same(u8)`, `is_same`, `at_least`, `at_most`, `From<u8>`, `From<f32>`. Float variant: `CornerRadiusF32`.
- `Margin { left: i8, right: i8, top: i8, bottom: i8 }`: `same(i8)`, `symmetric(i8, i8)`, `ZERO`, `From<i8>`, `From<f32>`, `From<Vec2>`. Float variant: `MarginF32`.

---

## 7. TextEdit, keyboard, events, dropped files

```rust
let out = egui::TextEdit::singleline(&mut self.query)  // &mut dyn TextBuffer (String works)
    .id_salt("search")                                 // or .id(Id)
    .hint_text("Search…")                              // impl IntoAtoms<'static>
    .desired_width(240.0)
    .char_limit(128)
    .show(ui);                                         // -> TextEditOutput
let resp: egui::Response = out.response.response;     // AtomLayoutResponse.response
if self.focus_search { resp.request_focus(); self.focus_search = false; }
if resp.lost_focus() && ui.input(|i| i.key_pressed(egui::Key::Enter)) { /* submit */ }
```

- Constructors: `singleline(&mut dyn TextBuffer)`, `multiline`, `code_editor()`.
- Builders: `id(Id)`, `id_salt`, `hint_text`, `prefix`, `suffix`, `password`, `font`, `text_color`, `frame`, `margin`, `desired_width`, `desired_rows`, `lock_focus`, `interactive`, `cursor_at_end`, `char_limit`, `clip_text`, `min_size`, `return_key(impl Into<Option<KeyboardShortcut>>)`, `show(ui) -> TextEditOutput`.
- `TextEditOutput { response: AtomLayoutResponse, galley, galley_pos, text_clip_rect, state: TextEditState, cursor_range: Option<CCursorRange> }`.

Setting a selection (select all on open):

```rust
use egui::text::{CCursor, CCursorRange};

let id = egui::Id::new("search");
let mut state = egui::TextEdit::load_state(ctx, id).unwrap_or_default();   // TextEditState: Default
let end = self.query.chars().count();
state.cursor.set_char_range(Some(CCursorRange::two(CCursor::new(0), CCursor::new(end))));
egui::TextEdit::store_state(ctx, id, state);
// Use the same .id(id) on the TextEdit, and call this before .show(ui).
```

`CCursor::new(impl Into<CharIndex>)`, and `CharIndex: From<usize>`. Alternative: `CCursorRange::select_all(&Galley)`.

Keyboard:

```rust
use egui::{Key, KeyboardShortcut, Modifiers};

ctx.input(|i| i.key_pressed(Key::Escape));          // includes key repeat
ctx.input(|i| i.key_down(Key::ArrowDown));
ctx.input(|i| i.modifiers.command && i.key_pressed(Key::K));

// Consume so no other widget sees it (needs &mut InputState)
let save = KeyboardShortcut::new(Modifiers::COMMAND, Key::S);
if ui.input_mut(|i| i.consume_shortcut(&save)) { /* save */ }
ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::Escape));
```

- `InputState`: `consume_shortcut(&mut self, &KeyboardShortcut) -> bool`, `consume_key(Modifiers, Key) -> bool`, `count_and_consume_key`, `key_pressed`, `num_presses`, `key_down`, `key_released`, `filtered_events(&EventFilter)`, `pointer: PointerState` (`latest_pos()`), `modifiers`, `events`, `raw: RawInput`.
- `KeyboardShortcut::new(modifiers: Modifiers, logical_key: Key)`.
- `Modifiers`: fields `alt`, `ctrl`, `shift`, `mac_cmd`, `command`. Consts `NONE`, `ALT`, `CTRL`, `SHIFT`, `COMMAND` (cmd on mac, ctrl elsewhere). `.plus(rhs)`.
- `Key` variants include `Escape`, `Enter`, `Delete`, `Space`, `ArrowDown`, `ArrowUp`, `S`, `K`.
- `Event` variants: `Copy`, `Cut`, `Paste(String)`, `Text(String)`, `Key { .. }`, `PointerMoved`, `PointerButton { .. }`, `MouseWheel { .. }`, `Zoom(f32)`, `Rotate(f32)`, `Touch { .. }`, `Ime`, `WindowFocused(bool)`, `Screenshot { .. }`.

Dropped and hovered files (`i.raw` is public):

```rust
let hovered: Vec<egui::HoveredFile> = ctx.input(|i| i.raw.hovered_files.clone());  // path: Option<PathBuf>, mime: String
let dropped: Vec<egui::DroppedFileHandle> = ctx.input(|i| i.raw.dropped_files.clone());
for f in &dropped {
    let p: &std::path::Path = f.path();          // absolute on native
    let bytes: Result<Vec<u8>, String> = f.bytes();   // also bytes_async()
}
```

`DroppedFileHandle = Arc<dyn DroppedFile + Send + Sync>` on native. `DroppedFile` is a trait with `path()`, `bytes()`, `bytes_async()`. On Windows, `with_drag_and_drop(true)` is required.

---

## 8. Textures and images

```rust
let img = egui::ColorImage::from_rgba_unmultiplied([w, h], &rgba);   // rgba: &[u8], len w*h*4
let tex: egui::TextureHandle = ctx.load_texture("icon", img, egui::TextureOptions::LINEAR);

ui.add(egui::Image::new(&tex).fit_to_exact_size(egui::vec2(24.0, 24.0)));
ui.add(egui::Image::from_texture(&tex).max_size(egui::vec2(64.0, 64.0)));   // From<&TextureHandle> for SizedTexture

ui.painter().image(tex.id(), dest, uv, egui::Color32::WHITE);
tex.set(new_image, egui::TextureOptions::LINEAR);                           // replace pixels in place
```

- `Context::load_texture(&self, name: impl Into<String>, image: impl Into<ImageData>, options: TextureOptions) -> TextureHandle`. `ColorImage` converts into `ImageData`.
- `ColorImage::new(size: [usize; 2], pixels: Vec<Color32>)`, `from_rgba_unmultiplied(size, &[u8])`, `from_rgba_premultiplied`, `from_rgb`, `from_gray`, `filled`.
- `TextureHandle`: `id() -> TextureId`, `set(image, options)`, `set_partial(pos, image, options)`, `size() -> [usize; 2]`, `size_vec2()`, `aspect_ratio()`, `name()`.
- `TextureOptions`: consts `LINEAR`, `NEAREST`, `LINEAR_REPEAT`, `LINEAR_MIRRORED_REPEAT`, `NEAREST_REPEAT`, `NEAREST_MIRRORED_REPEAT`. Fields `magnification`, `minification: TextureFilter`, `wrap_mode: TextureWrapMode`, `mipmap_mode`.
- `SizedTexture { id: TextureId, size: Vec2 }`: `new(id, size)`, `from_handle(&TextureHandle)`. Converts from `&TextureHandle` and `(TextureId, Vec2)`.
- `egui::Image`: `new(impl Into<ImageSource>)`, `from_uri(..)`, `from_bytes(uri, bytes)`, `from_texture(impl Into<SizedTexture>)`. Builders: `max_width`, `max_height`, `max_size`, `fit_to_exact_size`, `fit_to_original_size(scale)`, `fit_to_fraction`, `shrink_to_fit()`, `maintain_aspect_ratio`, `uv`, `tint`, `bg_fill`, `corner_radius`, `sense`, `rotate(f32, Vec2)`, `alt_text`, `show_loading_spinner`, `texture_options`.
- `ImageSource` converts from `&str`, `String`, `(uri, bytes)`, and any `T: Into<SizedTexture>`. Loading is async, so `Image::size()` is `None` until ready.
- `egui::include_image!("path")` is a macro in 0.36.

Loaders (egui_extras):

```rust
egui_extras::install_image_loaders(&cc.egui_ctx);   // idempotent; call once
ui.add(egui::Image::new("file:///home/user/pic.png"));
ui.add(egui::Image::new("https://example.com/x.png"));
```

Installs `file`, `http`, `image`, `gif`, `webp`, and `svg` (resvg) loaders according to enabled features. Cockpit's `all_loaders` enables all of them.

---

## 9. Style, visuals, fonts, phosphor

```rust
let mut v = egui::Visuals::dark();                  // Visuals::light() also exists
v.panel_fill = egui::Color32::from_rgb(18, 20, 24);
v.window_corner_radius = egui::CornerRadius::same(6);
v.widgets.hovered.corner_radius = egui::CornerRadius::same(4);
v.selection.bg_fill = egui::Color32::from_rgb(40, 90, 160);
ctx.set_visuals(v);                                 // active theme only
ctx.set_visuals_of(egui::Theme::Light, egui::Visuals::light());

ctx.all_styles_mut(|s| s.spacing.item_spacing = egui::vec2(8.0, 6.0));    // dark AND light
ctx.global_style_mut(|s| s.spacing.button_padding = egui::vec2(6.0, 3.0)); // active style only
ctx.style_mut_of(egui::Theme::Dark, |s| s.animation_time = 0.05);
ctx.set_theme(egui::Theme::Dark);                   // -> ThemePreference

ctx.global_style_mut(|s| {                          // text sizes
    s.text_styles.insert(egui::TextStyle::Body, egui::FontId::proportional(14.0));
    s.text_styles.insert(egui::TextStyle::Monospace, egui::FontId::monospace(13.0));
});
ui.style_mut().spacing.item_spacing.y = 4.0;        // one Ui subtree
ui.visuals_mut().override_text_color = None;
```

- `Context`: `set_visuals(Visuals)`, `set_visuals_of(Theme, Visuals)`, `global_style_mut(f)`, `all_styles_mut(f)`, `style_mut_of(Theme, f)`, `set_global_style`, `set_style_of`, `global_style()`, `style_of(Theme)`, `set_theme(impl Into<ThemePreference>)`, `theme()`.
- `Visuals` fields: `dark_mode`, `panel_fill`, `window_fill`, `window_stroke`, `window_corner_radius`, `window_shadow`, `menu_corner_radius`, `popup_shadow`, `extreme_bg_color`, `faint_bg_color`, `code_bg_color`, `hyperlink_color`, `warn_fg_color`, `error_fg_color`, `override_text_color: Option<Color32>`, `weak_text_alpha`, `selection: Selection { bg_fill, stroke }`, `widgets: Widgets`, `striped`, `button_frame`, `handle_shape`, `interact_cursor`, `disabled_alpha`.
- `Widgets`: `noninteractive`, `inactive`, `hovered`, `active`, `open`. Each `WidgetVisuals { bg_fill, weak_bg_fill, bg_stroke, corner_radius, fg_stroke, expansion }`.
- `Style`: `text_styles: BTreeMap<TextStyle, FontId>`, `spacing: Spacing`, `interaction`, `visuals`, `animation_time`, `scroll_animation`, `explanation_tooltips`, `url_in_tooltip`, `compact_menu_style`, `override_text_style`, `override_font_id`, `wrap_mode`, `drag_value_text_style`.
- `Spacing`: `item_spacing`, `window_margin: Margin`, `button_padding`, `menu_margin: Margin`, `indent`, `interact_size`, `slider_width`, `combo_width`, `text_edit_width`, `icon_width`, `icon_spacing`, `tooltip_width`, `menu_width`, `menu_spacing`, `combo_height`, `scroll`.
- `TextStyle`: `Small`, `Body`, `Monospace`, `Button`, `Heading`, `Name(Arc<str>)`.
- `FontId::proportional(f32)`, `FontId::monospace(f32)`.

Fonts and Phosphor icons (egui-phosphor 0.14.0):

```rust
let mut fonts = egui::FontDefinitions::default();
egui_phosphor::add_to_fonts(&mut fonts, egui_phosphor::Variant::Regular);   // default feature "regular"
ctx.set_fonts(fonts);                                                       // by value

ui.button(format!("{} Open", egui_phosphor::regular::FOLDER_OPEN));
ui.label(egui::RichText::new(egui_phosphor::regular::TRASH).size(16.0));
```

- Icon constants are **`&'static str`** codepoint strings, not `char`. Examples: `regular::FOLDER`, `FOLDER_OPEN`, `TRASH`, `CHECK`, `PLUS`. Other variants: `thin`, `light`, `bold`, `fill` (each behind its feature).
- `add_to_fonts(fonts: &mut FontDefinitions, variant: Variant)` adds Phosphor as the second Proportional fallback, so text is not shadowed. `add_font_bytes_to_fonts(fonts, name, bytes)` and `add_font_bytes_as_family` are for custom fonts. `Variant::font_data()` returns `egui::FontData`.
- Feature `subset` enables `subset!` to embed only the named icons. It is off in Cockpit.

---

## 10. Misc: Id, scopes, layout, repaint, viewport, clipboard, Grid, Table

```rust
let id = egui::Id::new("row_editor");              // Id::new(impl AsId)
let child = id.with(row_index);                    // Id::with(impl AsIdSalt)
ui.push_id(i, |ui| { /* unique ids per i */ });    // push_id(impl AsIdSalt, f)
```

`IdSalt` is the new name for what used to be `id_source`. Use `push_id`, `UiBuilder::id_salt`, `ScrollArea::id_salt`, `TextEdit::id_salt`, `TableBuilder::id_salt`.

Scopes and child UIs:

```rust
// Scoped child that allocates space (replaces allocate_new_ui)
let r = ui.scope_builder(
    egui::UiBuilder::new()
        .id_salt("toolbar")
        .max_rect(rect)                                          // optional
        .layout(egui::Layout::left_to_right(egui::Align::Center))
        .sense(egui::Sense::click())
        .disabled(),                                             // also invisible(), style(..), closable()
    |ui| { /* ... */ },
);                                                               // -> InnerResponse<R>; r.response

let child = ui.new_child(egui::UiBuilder::new().max_rect(rect)); // allocates nothing
ui.scope(|ui| { ui.spacing_mut().slider_width = 200.0; });       // temporary style change
ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| { /* ... */ });
```

- `Ui`: `scope(f)`, `scope_builder(UiBuilder, f)`, `scope_dyn`, `new_child(UiBuilder) -> Ui`, `push_id(salt, f)`, `allocate_ui(Vec2, f)`, `allocate_ui_with_layout(Vec2, Layout, f)`, `with_layout(Layout, f)`.
- `Layout`: `left_to_right(Align)`, `right_to_left(Align)`, `top_down(Align)`, `top_down_justified(Align)`, `bottom_up(Align)`, `centered_and_justified(Direction)` (`Direction::{LeftToRight, RightToLeft, TopDown, BottomUp}`), `with_main_justify(bool)`, `with_cross_justify(bool)`, `with_main_align`, `with_cross_align`.
- `Sides` (left and right content in one row):

```rust
let (l, r) = egui::Sides::new().height(24.0).spacing(8.0)
    .show(ui, |ui| { ui.label("left"); }, |ui| ui.button("go").clicked());   // -> (RetL, RetR)
```

Repaint:

```rust
ctx.request_repaint();                              // immediate; Context is Clone and thread-safe
ctx.request_repaint_after(Duration::from_millis(500));
ctx.request_repaint_after_secs(0.5);
ctx.request_repaint_of(viewport_id);
```

Viewport commands (`ctx.send_viewport_cmd(cmd)`; `ui.send_viewport_cmd` works via Deref):

```rust
use egui::ViewportCommand as VC;
ctx.send_viewport_cmd(VC::Title("Cockpit – 3 files".into()));
ctx.send_viewport_cmd(VC::Close);                   // replaces frame.close()
ctx.send_viewport_cmd(VC::CancelClose);             // veto a close after close_requested()
ctx.send_viewport_cmd(VC::InnerSize(egui::vec2(1024.0, 768.0)));
ctx.send_viewport_cmd(VC::Minimized(true));  ctx.send_viewport_cmd(VC::Maximized(true));
ctx.send_viewport_cmd(VC::Fullscreen(true)); ctx.send_viewport_cmd(VC::Visible(true));
ctx.send_viewport_cmd(VC::Focus);            ctx.send_viewport_cmd(VC::StartDrag);
ctx.send_viewport_cmd(VC::RequestUserAttention(egui::UserAttentionType::Informational));
ctx.send_viewport_cmd(VC::Decorations(false));  ctx.send_viewport_cmd(VC::Resizable(true));
ctx.send_viewport_cmd(VC::OuterPosition(egui::pos2(100.0, 100.0)));
```

Other variants: `MinInnerSize`, `MaxInnerSize`, `WindowLevel`, `Transparent`, `Icon(Option<Arc<IconData>>)`, `CursorVisible`, `CursorGrab`, `CursorPosition`, `MousePassthrough`, `SetTheme`, `ContentProtected`, `RequestCut/Copy/Paste`, `Screenshot`, `EnableButtons`, `BeginResize`, `ResizeIncrements`, `SetMonitor`, IME variants.

Clipboard, cursor, links:

```rust
ctx.copy_text(text);                                       // String
ctx.set_cursor_icon(egui::CursorIcon::Grab);
ctx.output_mut(|o| o.cursor_icon = egui::CursorIcon::PointingHand);
ctx.open_url(egui::OpenUrl::new_tab("https://example.com"));
```

Per-Id state:

```rust
ctx.data_mut(|d| d.insert_temp(id, value));        // IdTypeMap (util/id_type_map.rs)
ctx.memory_mut(|m| m.request_focus(id));
```

Grid:

```rust
egui::Grid::new("meta_grid")                       // impl AsIdSalt
    .num_columns(2)
    .striped(true)
    .spacing([8.0, 4.0])                           // impl Into<Vec2>
    .min_col_width(80.0)
    .min_row_height(18.0)
    .show(ui, |ui| {                               // -> InnerResponse<R>
        ui.label("Name"); ui.label(&name); ui.end_row();
        ui.label("Size"); ui.label(size.to_string()); ui.end_row();
    });
```

### egui_extras::TableBuilder

```rust
use egui_extras::{Column, TableBuilder};

let mut clicked = None;
TableBuilder::new(ui)                                  // &mut Ui
    .striped(true)
    .resizable(true)
    .sense(egui::Sense::click())                       // cell sense; default hover()
    .column(Column::auto().at_least(80.0).resizable(true))
    .column(Column::remainder())
    .header(20.0, |mut header| {                       // header(f32, FnOnce(TableRow)) -> Table
        header.col(|ui| { ui.strong("Name"); });
        header.col(|ui| { ui.strong("Size"); });
    })
    .body(|mut body| {                                 // Table::body(FnOnce(TableBody))
        body.rows(18.0, self.items.len(), |mut row| {
            let i = row.index();
            row.set_selected(self.sel == Some(i));
            row.col(|ui| { ui.label(&self.items[i].name); });
            row.col(|ui| { ui.label(self.items[i].size.to_string()); });
            if row.response().clicked() { clicked = Some(i); }   // response() valid after col()
        });
    });
if let Some(i) = clicked { self.sel = Some(i); }
```

- `TableBuilder`: `new(&mut Ui)`, `id_salt`, `striped`, `sense`, `resizable`, `vscroll`, `stick_to_bottom`, `scroll_to_row(row, Option<Align>)`, `max_scroll_height`, `auto_shrink`, `cell_layout(Layout)`, `column(Column)`, `columns(Column, n)`, `header(f32, f)`, `body(f)`.
- `TableBody`: `rows(height, total, FnMut(TableRow))`, `row(height, FnOnce(TableRow))`, `heterogeneous_rows(heights, FnMut(TableRow))`, `ui_mut()`.
- `TableRow`: `col(FnOnce(&mut Ui)) -> (Rect, Response)`, `set_selected(bool)`, `set_hovered(bool)`, `set_overline(bool)`, `response() -> Response` (union of cells added so far), `index()`, `col_index()`.
- `Column`: `auto()`, `initial(f32)`, `exact(f32)`, `remainder()`, `auto_with_initial_suggestion(f32)`, with `.resizable(bool)`, `.clip(bool)`, `.at_least`, `.at_most`, `.range(impl Into<Rangef>)`.
- `set_selected` and `set_hovered` only style the row. Click detection needs `TableBuilder::sense(Sense::click())` plus `row.response().clicked()`.
