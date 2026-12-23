//! Native GPUI frontend; filesystem and workspace behaviour remain shared with Cockpit.
use crate::{
    app::CockpitApp,
    commands::{Action, CommandId},
    model::{Entry, ViewMode},
    workspace::{Axis, Destination, PanelId, SplitNode, TabId},
};
use gpui::{prelude::*, *};
use gpui_component::input::{Input, InputEvent, InputState};
use gpui_component::slider::{SliderEvent, SliderState};
use std::{
    collections::{HashMap, HashSet},
    path::PathBuf,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};
mod automation;
mod batch;
mod chooser;
mod chrome;
mod columns;
mod component_assets;
mod dialogs;
mod inspector;
mod menus;
mod navigation;
mod operations;
mod properties;
mod resize;
mod scroll;
mod selection;
mod settings;
mod sidebar;
mod views;
use gpui_component::menu::ContextMenuExt;
use operations::{FileDrag, TabDrag};
use resize::Resize;

pub(super) fn color(c: egui::Color32) -> Rgba {
    let [r, g, b, a] = c.to_srgba_unmultiplied();
    rgba(u32::from_be_bytes([r, g, b, a]))
}
pub(super) struct Cockpit {
    window_rounded: bool,
    core: CockpitApp,
    automation: automation::Automation,
    bridge: egui::Context,
    dirty: Arc<AtomicBool>,
    wake: Arc<crate::ui::wake::NativeWake>,
    scale: f32,
    background_tx: std::sync::mpsc::Sender<String>,
    background_rx: std::sync::mpsc::Receiver<String>,
    images: HashMap<egui::TextureId, Arc<RenderImage>>,
    retired_images: Vec<Arc<RenderImage>>,
    tinted_icons: HashMap<(egui::TextureId, egui::Color32), Arc<RenderImage>>,
    focus: FocusHandle,
    scrolls: HashMap<PanelId, ListState>,
    display_rows: HashMap<PanelId, Arc<Vec<views::Row>>>,
    layout_keys: HashMap<PanelId, views::LayoutKey>,
    panel_bounds: HashMap<PanelId, Bounds<Pixels>>,
    column_scrolls: HashMap<PanelId, ScrollHandle>,
    finder_scroll: HashMap<TabId, ScrollHandle>,
    finder_depths: HashMap<TabId, usize>,
    finder_vertical: HashMap<TabId, UniformListScrollHandle>,
    column_widths: [f32; 4],
    resize: Option<Resize>,
    band: Option<selection::Band>,
    split_bounds: HashMap<Vec<bool>, Bounds<Pixels>>,
    filters: HashMap<TabId, Entity<InputState>>,
    filter_subscriptions: HashMap<TabId, Subscription>,
    input: Entity<InputState>,
    modal: Option<dialogs::Modal>,
    drop_prompt_open: bool,
    modal_index: usize,
    app_choices: Option<(
        Vec<crate::fs::launch::DesktopApp>,
        Vec<crate::fs::launch::DesktopApp>,
    )>,
    app_choices_pending: Arc<
        std::sync::Mutex<
            Option<(
                Vec<crate::fs::launch::DesktopApp>,
                Vec<crate::fs::launch::DesktopApp>,
            )>,
        >,
    >,
    goto: crate::ui::goto::GoToState,
    go_items: Vec<crate::ui::goto::GoItem>,
    fields: HashMap<String, Entity<InputState>>,
    field_subscriptions: HashMap<String, Subscription>,
    properties: properties::Properties,
    preview: inspector::Preview,
    seek_slider: Entity<SliderState>,
    volume_slider: Entity<SliderState>,
    _subscriptions: Vec<Subscription>,
    _ticker: Task<()>,
    _worker_wake: Task<()>,
    wheel_motions: HashMap<PanelId, scroll::WheelMotion>,
}
impl Cockpit {
    fn new(window: &mut Window, cx: &mut Context<Self>, start: Option<PathBuf>) -> Self {
        let (background_tx, background_rx) = std::sync::mpsc::channel();
        let bridge = egui::Context::default();
        let dirty = Arc::new(AtomicBool::new(true));
        let wake = dirty.clone();
        bridge.set_request_repaint_callback(move |_| {
            wake.store(true, Ordering::Relaxed);
        });
        let native_wake = crate::ui::wake::NativeWake::install(&bridge, dirty.clone());
        let core = CockpitApp::new_with_context(bridge.clone(), start, false);

        let input = cx.new(|cx| InputState::new(window, cx));
        let seek_slider = cx.new(|_| SliderState::new().min(0.).max(1000.).step(1.));
        let volume_slider = cx.new(|_| {
            SliderState::new()
                .min(0.)
                .max(100.)
                .step(1.)
                .default_value(80.)
        });
        let subscriptions = vec![
            cx.subscribe(&seek_slider, |this, _, event: &SliderEvent, _| {
                let SliderEvent::Change(value) = event;
                this.preview.seek(value.start() as f64 / 1000.);
            }),
            cx.subscribe(&volume_slider, |this, _, event: &SliderEvent, _| {
                let SliderEvent::Change(value) = event;
                this.preview.volume(value.start() as f64);
            }),
            cx.subscribe_in(&input, window, |this, _, event, window, cx| {
                if matches!(event, InputEvent::PressEnter { .. }) {
                    this.submit(window, cx);
                } else {
                    if matches!(event, InputEvent::Change) {
                        this.modal_index = 0;
                    }
                    cx.notify();
                }
            }),
        ];
        let ticker = cx.spawn(async move |this, cx| {
            loop {
                cx.background_executor()
                    .timer(Duration::from_millis(40))
                    .await;
                if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                    break;
                }
            }
        });
        let worker_signal = native_wake.clone();
        let worker_wake = cx.spawn(async move |this, cx| {
            loop {
                worker_signal.wait().await;
                if this.update(cx, |this, cx| this.tick(cx)).is_err() {
                    break;
                }
            }
        });
        let goto = crate::ui::goto::GoToState::new(core.ws.tab().location.clone());
        let focus = cx.focus_handle();
        focus.focus(window);
        Self {
            window_rounded: false,
            core,
            automation: automation::Automation::from_env(),
            bridge,
            dirty,
            wake: native_wake,
            scale: window.scale_factor(),
            background_tx,
            background_rx,
            images: HashMap::new(),
            retired_images: Vec::new(),
            tinted_icons: HashMap::new(),
            focus,
            scrolls: HashMap::new(),
            display_rows: HashMap::new(),
            layout_keys: HashMap::new(),
            panel_bounds: HashMap::new(),
            column_scrolls: HashMap::new(),
            finder_scroll: HashMap::new(),
            finder_depths: HashMap::new(),
            finder_vertical: HashMap::new(),
            column_widths: [200., 135., 100., 85.],
            resize: None,
            band: None,
            split_bounds: HashMap::new(),
            filters: HashMap::new(),
            filter_subscriptions: HashMap::new(),
            input,
            modal: None,
            drop_prompt_open: false,
            modal_index: 0,
            app_choices: None,
            app_choices_pending: Default::default(),
            goto,
            go_items: Vec::new(),
            fields: HashMap::new(),
            field_subscriptions: HashMap::new(),
            properties: Default::default(),
            preview: Default::default(),
            seek_slider,
            volume_slider,
            _subscriptions: subscriptions,
            _ticker: ticker,
            _worker_wake: worker_wake,
            wheel_motions: HashMap::new(),
        }
    }
    fn tick(&mut self, cx: &mut Context<Self>) {
        while let Ok(message) = self.background_rx.try_recv() {
            self.core.actions.push(Action::Toast(message));
        }
        if let Some(choices) = self.app_choices_pending.lock().unwrap().take() {
            self.app_choices = Some(choices);
        }
        let toast_count = self.core.toasts.len();
        self.core.native_tick();
        if toast_count != self.core.toasts.len() {
            cx.notify();
        }
        self.finder_scroll
            .retain(|id, _| self.core.ws.all_tabs().any(|t| t.id == *id));
        self.finder_depths
            .retain(|id, _| self.core.ws.all_tabs().any(|t| t.id == *id));
        self.finder_vertical
            .retain(|id, _| self.core.ws.all_tabs().any(|t| t.id == *id));
        self.filters
            .retain(|id, _| self.core.ws.all_tabs().any(|tab| tab.id == *id));
        self.filter_subscriptions
            .retain(|id, _| self.filters.contains_key(id));
        self.scrolls
            .retain(|id, _| self.core.ws.panel(*id).is_some());
        self.display_rows
            .retain(|id, _| self.core.ws.panel(*id).is_some());
        self.layout_keys
            .retain(|id, _| self.core.ws.panel(*id).is_some());
        self.panel_bounds
            .retain(|id, _| self.core.ws.panel(*id).is_some());
        self.column_scrolls
            .retain(|id, _| self.core.ws.panel(*id).is_some());
        self.core.assets.poll();
        if self.core.cfg.show_diagnostics && self.core.diagnostics.due() {
            let content = crate::ui::diagnostics::content_bytes(&self.core.ws, &self.bridge)
                + self.preview.content_bytes();
            self.core.diagnostics.sample(content);
            cx.notify();
        }
        let commands = self.bridge.output_mut(|o| std::mem::take(&mut o.commands));
        for command in commands {
            if let egui::OutputCommand::CopyText(text) = command {
                cx.write_to_clipboard(ClipboardItem::new_string(text));
            }
        }
        self.preview.poll(&mut self.core, &self.bridge);
        self.properties.poll();
        if matches!(self.modal, Some(dialogs::Modal::GoTo)) {
            self.go_items = self.goto.native_items(
                &self.input.read(cx).value(),
                &self.bridge,
                self.core.cfg.show_hidden,
                &self.core.user,
                &self.core.places,
                &self.core.mounts_cache,
            );
        }
        let mut delta = self.bridge.tex_manager().write().take_delta();
        let changed = !delta.set.is_empty() || !delta.free.is_empty();
        let replaced: HashSet<_> = delta.set.keys().chain(delta.free.iter()).copied().collect();
        let trim_tints = self.tinted_icons.len() > 128;
        self.tinted_icons.retain(|(id, _), image| {
            if trim_tints || replaced.contains(id) {
                self.retired_images.push(image.clone());
                false
            } else {
                true
            }
        });
        for (id, deltas) in delta.set.drain() {
            for delta in deltas {
                // The shared decoder produces complete RGBA images; GPUI's raster API takes BGRA.
                let egui::ImageData::Color(data) = delta.image;
                let mut pixels = Vec::with_capacity(data.pixels.len() * 4);
                for p in &data.pixels {
                    let [r, g, b, a] = p.to_array();
                    pixels.extend([b, g, r, a]);
                }
                if let Some(image) =
                    image::RgbaImage::from_raw(data.size[0] as u32, data.size[1] as u32, pixels)
                {
                    if let Some(old) = self.images.insert(
                        id,
                        Arc::new(RenderImage::new(vec![image::Frame::new(image)])),
                    ) {
                        self.retired_images.push(old);
                    }
                }
            }
        }
        for id in delta.free.drain() {
            if let Some(old) = self.images.remove(&id) {
                self.retired_images.push(old);
            }
        }
        if changed
            || self.wake.take_ready()
            || self.preview.actively_playing()
            || self.automation.pending()
        {
            cx.notify();
        }
    }
    fn action(&mut self, action: Action, window: &mut Window, cx: &mut Context<Self>) {
        self.core.actions.push(action);
        self.tick(cx);
        self.consume_popup(window, cx);
        cx.notify();
    }
    fn command(&mut self, id: CommandId, window: &mut Window, cx: &mut Context<Self>) {
        if id == CommandId::Quit {
            self.core.native_save();
            cx.quit();
            return;
        }
        if id == CommandId::TypeFilter {
            self.open_types(cx);
            return;
        }
        if id == CommandId::Filter {
            if let Some(filter) = self.filters.get(&self.core.ws.tab().id) {
                filter.update(cx, |s, cx| s.focus(window, cx));
            }
            return;
        }
        crate::ui::palette::push_recent_command(&self.bridge, id);
        self.focus.focus(window);
        if id == CommandId::Refresh {
            self.preview.invalidate();
        }
        self.action(Action::Run(id), window, cx);
    }
    fn button(
        &self,
        id: impl Into<ElementId>,
        label: impl Into<SharedString>,
        command: CommandId,
        cx: &mut Context<Self>,
    ) -> impl IntoElement {
        let hover = color(self.core.theme.hover);
        let label = label.into();
        let glyph = match command {
            CommandId::GoBack => Some(egui_phosphor::regular::ARROW_LEFT),
            CommandId::GoForward => Some(egui_phosphor::regular::ARROW_RIGHT),
            CommandId::GoUp => Some(egui_phosphor::regular::ARROW_UP),
            CommandId::AddBookmark => Some(egui_phosphor::regular::STAR),
            CommandId::ViewDetails if label == "☷" => Some(egui_phosphor::regular::LIST),
            CommandId::ViewGrid => Some(egui_phosphor::regular::SQUARES_FOUR),
            CommandId::ToggleInspector if label == "ⓘ" => Some(egui_phosphor::regular::INFO),
            CommandId::CommandPalette => Some(egui_phosphor::regular::LIST),
            CommandId::ToggleSidebar => Some(egui_phosphor::regular::SIDEBAR_SIMPLE),
            CommandId::ClosePanel => Some(egui_phosphor::regular::X),
            CommandId::GoTo => Some(egui_phosphor::regular::PENCIL_SIMPLE),
            CommandId::NewTab => Some(egui_phosphor::regular::PLUS),
            CommandId::ToggleInspector => Some(egui_phosphor::regular::X),
            CommandId::ToggleInspectorDock => Some(
                if self.core.cfg.inspector_dock == crate::config::InspectorDock::Right {
                    egui_phosphor::regular::ROWS
                } else {
                    egui_phosphor::regular::COLUMNS
                },
            ),
            CommandId::TypeFilter => Some(egui_phosphor::regular::FUNNEL),
            CommandId::ToggleFiles => Some(egui_phosphor::regular::FILE),
            CommandId::ToggleFolders => Some(egui_phosphor::regular::FOLDER_SIMPLE),
            CommandId::ToggleExpand => Some(egui_phosphor::regular::TREE_STRUCTURE),
            _ => None,
        };
        div()
            .id(id)
            .px_2()
            .h(px(32.))
            .flex()
            .items_center()
            .rounded(px(5.))
            .cursor_pointer()
            .hover(move |s| s.bg(hover))
            .child(
                div()
                    .when(glyph.is_some(), |s| {
                        s.font_family("Phosphor").text_size(px(18.))
                    })
                    .child(glyph.map(SharedString::from).unwrap_or(label)),
            )
            .when(self.core.cfg.show_tooltips, |s| {
                s.tooltip(move |w, cx| {
                    gpui_component::tooltip::Tooltip::new(command.description()).build(w, cx)
                })
            })
            .on_click(cx.listener(move |this, _, w, cx| this.command(command, w, cx)))
    }
    fn select(
        &mut self,
        panel: PanelId,
        index: usize,
        modifiers: Modifiers,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        self.core.ws.focused = panel;
        if let Some(panel) = self.core.ws.panel_mut(panel) {
            let tab = panel.tab_mut();
            let paths: Vec<_> = tab.visible_paths().cloned().collect();
            if let Some(path) = paths.get(index) {
                use crate::ui::views::{ClickKind, click_select};
                let kind = match (modifiers.control, modifiers.shift) {
                    (true, true) => ClickKind::RangeAdd,
                    (true, false) => ClickKind::Toggle,
                    (false, true) => ClickKind::Range,
                    _ => ClickKind::Replace,
                };
                let refs: Vec<_> = paths.iter().map(|p| p.as_path()).collect();
                click_select(&mut tab.selection, &mut tab.anchor, &refs, index, kind);
                tab.cursor = Some(path.clone());
            }
        }
        self.focus.focus(window);
        self.dirty.store(true, Ordering::Relaxed);
        self.tick(cx);
        cx.notify();
    }
    fn key(&mut self, e: &KeyDownEvent, window: &mut Window, cx: &mut Context<Self>) {
        if e.keystroke.key == "escape" {
            if self.modal.is_none() && self.focus.is_focused(window) {
                let tab = self.core.ws.tab_mut();
                if tab.query.text.is_empty() {
                    tab.selection.clear();
                } else {
                    tab.query.text.clear();
                    tab.visible_dirty = true;
                }
                self.dirty.store(true, Ordering::Relaxed);
            }
            self.modal = None;
            self.core.popup = None;
            self.focus.focus(window);
            cx.notify();
            return;
        }
        if self.modal.is_some() {
            if matches!(self.modal, Some(dialogs::Modal::Palette))
                && e.keystroke.modifiers.control
                && e.keystroke.key == "d"
            {
                if let Some(command) = crate::ui::palette::native_commands(
                    &self.input.read(cx).value(),
                    &self.core.cfg,
                    &self.bridge,
                )
                .get(self.modal_index)
                .copied()
                {
                    let favorites = &mut self.core.cfg.favorite_commands;
                    if favorites.contains(&command) {
                        favorites.retain(|c| *c != command);
                    } else {
                        favorites.push(command);
                    }
                    self.core.native_config_changed();
                    cx.notify();
                }
                cx.stop_propagation();
                return;
            }
            if e.keystroke.key == "enter"
                && (!matches!(self.modal, Some(dialogs::Modal::Batch(_)))
                    || e.keystroke.modifiers.control)
            {
                cx.stop_propagation();
                use crate::ui::dialogs::Dialog;
                if !matches!(
                    self.modal,
                    Some(dialogs::Modal::Dialog(Dialog::Confirm { enter: false, .. }))
                ) {
                    self.submit(window, cx);
                }
                return;
            }
            if matches!(self.modal, Some(dialogs::Modal::Batch(_)))
                && e.keystroke.modifiers.control
                && matches!(e.keystroke.key.as_str(), "z" | "y")
            {
                if let Some(dialogs::Modal::Batch(state)) = &mut self.modal {
                    if e.keystroke.key == "y" || e.keystroke.modifiers.shift {
                        state.redo();
                    } else {
                        state.undo();
                    }
                    state.recompute();
                }
                self.fields.clear();
                self.field_subscriptions.clear();
                cx.stop_propagation();
                cx.notify();
                return;
            }
            if let Some(rows) =
                self.chooser(self.modal.as_ref().unwrap(), &self.input.read(cx).value())
            {
                let count = rows.len();
                match e.keystroke.key.as_str() {
                    "up" => {
                        self.modal_index = self.modal_index.saturating_sub(1);
                        cx.stop_propagation();
                        cx.notify();
                    }
                    "down" => {
                        self.modal_index = (self.modal_index + 1).min(count.saturating_sub(1));
                        cx.stop_propagation();
                        cx.notify();
                    }
                    "tab" if matches!(self.modal, Some(dialogs::Modal::GoTo)) => {
                        if let Some(item) = self.go_items.get(self.modal_index) {
                            let text = item
                                .complete_to
                                .clone()
                                .unwrap_or_else(|| item.path.to_string_lossy().into_owned());
                            self.input.update(cx, |s, cx| s.set_value(text, window, cx));
                        }
                        cx.stop_propagation();
                    }
                    _ => {}
                }
            }
            return;
        }
        let restricted = !self.focus.is_focused(window);
        let key = match e.keystroke.key.as_str() {
            "enter" => "Enter",
            "space" => "Space",
            "backspace" => "Backspace",
            "delete" => "Delete",
            "left" => "Left",
            "right" => "Right",
            "up" => "Up",
            "down" => "Down",
            "tab" => "Tab",
            "home" => "Home",
            "end" => "End",
            "pageup" => "PageUp",
            "pagedown" => "PageDown",
            "," => "Comma",
            "+" => "Plus",
            "=" => "Equals",
            "-" => "Minus",
            s => s,
        };
        let m = e.keystroke.modifiers;
        if let Some(id) = self
            .core
            .bindings
            .iter()
            .find(|(c, _)| {
                c.key.eq_ignore_ascii_case(key)
                    && c.ctrl == m.control
                    && c.alt == m.alt
                    && c.shift == m.shift
            })
            .map(|(_, id)| *id)
        {
            if !restricted
                || matches!(
                    id,
                    CommandId::GoTo
                        | CommandId::CommandPalette
                        | CommandId::Options
                        | CommandId::NewTab
                        | CommandId::CloseTab
                )
            {
                cx.stop_propagation();
                self.command(id, window, cx);
            }
            return;
        }
        if restricted {
            return;
        }
        if !m.alt && matches!(key, "Left" | "Right") && self.core.ws.tab().columns_active() {
            if key == "Left" {
                self.command(CommandId::GoUp, window, cx);
            } else if self
                .core
                .ws
                .tab()
                .cursor_entry()
                .is_some_and(|e| e.is_dir())
            {
                self.command(CommandId::OpenItem, window, cx);
            }
            return;
        }
        if !m.alt && matches!(key, "Left" | "Right") && self.core.ws.tab().tree_active() {
            if let Some(path) = self.core.ws.tab().cursor.clone() {
                let tab = self.core.ws.tab();
                let expanded = tab.tree_expanded.contains(&path);
                if tab.entry(&path).is_some_and(|e| e.is_dir())
                    && ((key == "Right" && !expanded) || (key == "Left" && expanded))
                {
                    self.toggle_tree(path, cx);
                    return;
                }
            }
        }
        if !m.alt
            && matches!(
                key,
                "Up" | "Down" | "Left" | "Right" | "Home" | "End" | "PageUp" | "PageDown"
            )
        {
            let tab = self.core.ws.tab();
            let paths: Vec<_> = tab.visible_paths().cloned().collect();
            if paths.is_empty() {
                return;
            }
            let position = tab
                .cursor
                .as_ref()
                .and_then(|p| paths.iter().position(|x| x == p));
            let index = position.unwrap_or(0);
            let columns = if tab.prefs.mode == ViewMode::Grid {
                self.grid_columns(window)
            } else {
                1
            };
            use crate::ui::views::{Nav, step_columns, step_grid, step_linear};
            let nav = match key {
                "Up" => Nav::Up,
                "Down" => Nav::Down,
                "Left" => Nav::Left,
                "Right" => Nav::Right,
                "Home" => Nav::Home,
                "End" => Nav::End,
                "PageUp" => Nav::PageUp,
                _ => Nav::PageDown,
            };
            let height = self
                .panel_bounds
                .get(&self.core.ws.focused)
                .map(|b| f32::from(b.size.height))
                .unwrap_or(500.);
            let page = (height / self.core.theme.row_height.max(30.))
                .floor()
                .max(1.) as usize;
            let tree_target = if tab.tree_active() {
                position.and_then(|k| {
                    let depth = tab.tree_rows[k].0;
                    match key {
                        "Left" if depth > 0 => (0..k).rev().find(|&i| tab.tree_rows[i].0 < depth),
                        "Right"
                            if k + 1 < tab.tree_rows.len() && tab.tree_rows[k + 1].0 > depth =>
                        {
                            Some(k + 1)
                        }
                        _ => None,
                    }
                })
            } else {
                None
            };
            let next = if let Some(target) = tree_target {
                target
            } else if position.is_none() {
                if key == "End" { paths.len() - 1 } else { 0 }
            } else {
                match tab.prefs.mode {
                    ViewMode::Grid => step_grid(index, paths.len(), columns, page, nav),
                    ViewMode::List => step_columns(index, paths.len(), page, nav),
                    _ => step_linear(index, paths.len(), nav, page),
                }
                .unwrap_or(index)
            };

            let panel = self.core.ws.focused;
            let tab = self.core.ws.tab_mut();
            let refs: Vec<_> = paths.iter().map(|p| p.as_path()).collect();
            crate::ui::views::move_select(
                &mut tab.selection,
                &mut tab.anchor,
                &refs,
                position,
                next,
                m.shift,
                m.control,
            );
            tab.cursor = Some(paths[next].clone());
            if self.core.ws.tab().columns_active() {
                if let Some(scroll) = self.finder_vertical.get(&self.core.ws.tab().id) {
                    scroll.scroll_to_item(next, ScrollStrategy::Top);
                }
            }
            if let Some(scroll) = self.scrolls.get(&panel) {
                let row = self
                    .display_rows
                    .get(&panel)
                    .and_then(|rows| {
                        rows.iter().position(
                            |r| matches!(r,views::Row::Items(range) if range.contains(&next)),
                        )
                    })
                    .unwrap_or(next / columns);
                scroll.scroll_to_reveal_item(row);
            }
            if self.core.ws.tab().prefs.mode == ViewMode::List {
                if let Some(scroll) = self.column_scrolls.get(&panel) {
                    scroll.set_offset(point(px(-((next / page) as f32) * 260.), px(0.)));
                }
            }
            self.dirty.store(true, Ordering::Relaxed);
            self.tick(cx);
            cx.notify();
            return;
        }
        if !m.control && !m.alt && !m.platform {
            if let Some(text) = &e.keystroke.key_char {
                if !text.chars().any(char::is_control) {
                    if let Some(filter) = self.filters.get(&self.core.ws.tab().id) {
                        filter.update(cx, |s, cx| {
                            s.set_value(text.clone(), window, cx);
                            s.focus(window, cx);
                        });
                        cx.stop_propagation();
                    }
                }
            }
        }
    }
    fn grid_columns(&self, window: &Window) -> usize {
        self.columns_for(self.core.ws.focused, window)
    }
    fn icon(&mut self, e: &Entry, size: f32) -> AnyElement {
        let asset = if self.core.cfg.show_thumbnails && !e.is_dir() {
            self.core
                .assets
                .thumbnail(&e.path, e.modified, (size * self.scale) as u32)
        } else {
            crate::ui::assets::Asset::None
        };
        let texture = match asset {
            crate::ui::assets::Asset::Ready { tex, .. } => Some(tex),
            _ => self
                .core
                .assets
                .icons
                .entry_icon(e, size * self.scale, false)
                .map(|i| i.tex),
        };
        let mut icon = div()
            .relative()
            .size(px(size))
            .flex_shrink_0()
            .flex()
            .items_center()
            .justify_center();
        let folder_image = texture
            .as_ref()
            .and_then(|t| self.images.get(&t.id()).cloned());
        if let Some(image) = folder_image.clone() {
            icon = icon.child(img(image).size(px(size)).object_fit(ObjectFit::Contain));
        } else {
            icon = icon
                .text_color(color(self.core.theme.folder))
                .child(if e.is_dir() { "▰" } else { "◇" });
        }
        if e.is_dir()
            && size >= crate::ui::folder_preview::MIN_PREVIEW_ICON
            && self.core.cfg.show_thumbnails
            && self.core.cfg.preload_folder_previews
        {
            if let crate::ui::assets::FolderPreview::Ready { thumbs, .. } =
                self.core.assets.folder_preview(
                    &e.path,
                    e.modified,
                    crate::ui::folder_preview::picture_px(size * self.scale),
                )
            {
                let has_thumbs = !thumbs.is_empty();
                for (index, (texture, _)) in thumbs.into_iter().enumerate() {
                    if let Some(image) = self.images.get(&texture.id()).cloned() {
                        icon = icon.child(
                            div()
                                .absolute()
                                .left(px(size * (0.22 + index as f32 * 0.12)))
                                .top(px(size * (0.18 + index as f32 * 0.035)))
                                .w(px(size * 0.44))
                                .h(px(size * 0.44))
                                .border_1()
                                .border_color(rgb(0xffffff))
                                .bg(rgb(0x222222))
                                .child(img(image).size_full().object_fit(ObjectFit::Contain)),
                        );
                    }
                }
                if has_thumbs {
                    if let Some(image) = folder_image {
                        icon = icon.child(
                            div()
                                .absolute()
                                .left_0()
                                .top(px(size * 0.60))
                                .w(px(size))
                                .h(px(size * 0.40))
                                .overflow_hidden()
                                .child(
                                    img(image)
                                        .absolute()
                                        .top(px(-size * 0.60))
                                        .left_0()
                                        .size(px(size))
                                        .object_fit(ObjectFit::Contain),
                                ),
                        );
                    }
                }
            }
        }
        icon.into_any_element()
    }

    fn entry(
        &mut self,
        panel: PanelId,
        index: usize,
        e: Entry,
        grid: bool,
        zoom: f32,
        depth: usize,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let tab = self.core.ws.panel(panel).unwrap().tab();
        let selected = tab.selection.contains(&e.path);
        let cursor = tab.cursor.as_ref() == Some(&e.path);
        let bg = if selected {
            self.core.theme.selection
        } else if self.core.cfg.alternating_rows && !grid && index % 2 == 1 {
            self.core.theme.alt_row
        } else {
            self.core.theme.bg
        };
        let hover = color(self.core.theme.hover);
        let drag = FileDrag(if selected {
            tab.targets()
        } else {
            vec![e.path.clone()]
        });
        let tree = tab.tree_active();
        let expanded = tab.tree_expanded.contains(&e.path);
        let icon = self.icon(&e, if grid { zoom } else { 20. });
        let path = e.path.clone();
        let dir = e.is_dir();
        let drop_path = e.path.clone();
        let tree_path = e.path.clone();
        let size = if dir && self.core.cfg.calculate_folder_sizes {
            self.core.dirs.request_stats(&e.path);
            self.core.dirs.stats(&e.path).map(|s| s.bytes)
        } else {
            e.size
        };
        let list_mode = matches!(
            self.core.ws.panel(panel).unwrap().tab().prefs.mode,
            ViewMode::List | ViewMode::Columns
        );
        let flatten = self.core.ws.panel(panel).unwrap().tab().query.flatten;
        let widths = self.metadata_widths(panel);
        let cut = self
            .core
            .clipboard
            .peek()
            .is_some_and(|clip| clip.cut && clip.paths.contains(&e.path));
        let name = if self.core.cfg.show_extensions || dir {
            e.name.clone()
        } else {
            crate::ui::batch_rename::split_ext(&e.name).0.to_owned()
        };
        let mut item = div()
            .id(("entry", index))
            .when(self.core.cfg.show_tooltips, |item| {
                let full_name = e.name.clone();
                item.tooltip(move |w, cx| {
                    gpui_component::tooltip::Tooltip::new(full_name.clone()).build(w, cx)
                })
            })
            .flex()
            .when(cut, |s| s.opacity(0.5))
            .bg(color(bg))
            .rounded(px(if grid {
                10.
            } else {
                self.core.theme.corner_radius as f32
            }))
            .border_1()
            .border_color(if cursor {
                color(self.core.theme.cursor)
            } else {
                rgba(0)
            })
            .hover(move |s| if selected { s } else { s.bg(hover) })
            .cursor_pointer()
            .on_drag(drag, |drag: &FileDrag, _, _, cx| cx.new(|_| drag.clone()))
            .when(dir, |s| {
                let external_path = drop_path.clone();
                s.on_drop(cx.listener(move |this, files: &ExternalPaths, w, cx| {
                    this.drop_external(files, external_path.clone(), w, cx);
                }))
                .on_drop(cx.listener(move |this, files: &FileDrag, w, cx| {
                    this.drop_files(files, drop_path.clone(), w, cx)
                }))
            })
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, event: &MouseDownEvent, w, cx| {
                    cx.stop_propagation();
                    this.select(panel, index, event.modifiers, w, cx);
                    if event.click_count == 2
                        || ((this.core.cfg.click_mode == crate::config::ClickMode::Single
                            || (dir
                                && this.core.cfg.click_mode
                                    == crate::config::ClickMode::SingleFolders))
                            && !event.modifiers.control
                            && !event.modifiers.shift)
                    {
                        this.action(
                            Action::Open {
                                path: path.clone(),
                                dest: Destination::CurrentTab,
                            },
                            w,
                            cx,
                        );
                    }
                }),
            );
        if grid {
            // GPUI's line_clamp can leave an over-wide final line, which centered
            // text then clips at both ends. Measure and elide each line explicitly.
            let label_width = px(zoom + 46.);
            let mut wrapper = cx.text_system().line_wrapper(
                font(self.core.desktop.font_family.clone()),
                px(self.core.cfg.ui_font_size),
            );
            let label = name.replace(['\n', '\r', '\t'], " ");
            let fragments = [LineFragment::text(&label)];
            let split = wrapper
                .wrap_line(&fragments, label_width)
                .next()
                .map_or(label.len(), |boundary| boundary.ix);
            let lines = [&label[..split], &label[split..]].map(|line| {
                wrapper.truncate_line(
                    line.trim().to_owned().into(),
                    label_width,
                    "…",
                    &mut Vec::new(),
                )
            });
            item =
                item.flex_col()
                    .items_center()
                    .justify_center()
                    .gap_1()
                    .w(px(zoom + 58.))
                    .m(px(3.))
                    .flex_shrink_0()
                    .min_w_0()
                    .h(px(zoom + 62.))
                    .child(icon)
                    .child(
                        div()
                            .w(px(zoom + 46.))
                            .h(px(32.))
                            .flex_shrink_0()
                            .line_height(px(16.))
                            .text_center()
                            .overflow_hidden()
                            .children(lines.into_iter().map(|line| {
                                div().w_full().h(px(16.)).whitespace_nowrap().child(line)
                            })),
                    )
                    .child(
                        div()
                            .text_size(px(11.))
                            .line_height(px(14.))
                            .h(px(14.))
                            .flex_shrink_0()
                            .text_color(color(self.core.theme.text_dim))
                            .child(size.map(crate::ui::goto::fmt_size).unwrap_or_default()),
                    );
        } else {
            item = item
                .w_full()
                .h(px(self.core.theme.row_height.max(30.)))
                .items_center()
                .gap_2()
                .pl(px(8. + depth as f32 * 18.))
                .pr_3()
                .when(tree && dir, |s| {
                    s.child(
                        div()
                            .id("expand")
                            .w(px(16.))
                            .child(if expanded { "▾" } else { "▸" })
                            .on_mouse_down(
                                MouseButton::Left,
                                cx.listener(move |this, _, _, cx| {
                                    cx.stop_propagation();
                                    this.core.ws.focused = panel;
                                    this.toggle_tree(tree_path.clone(), cx);
                                }),
                            ),
                    )
                })
                .child(icon)
                .child(div().flex_1().truncate().child(name.clone()))
                .when(!list_mode || flatten, |s| {
                    s.when(flatten, |s| {
                        s.child(
                            div()
                                .w(px(widths[0]))
                                .flex_shrink_0()
                                .truncate()
                                .text_color(color(self.core.theme.text_dim))
                                .child(e.rel_parent.clone().unwrap_or_default()),
                        )
                    })
                    .child(
                        div()
                            .w(px(widths[1]))
                            .flex_shrink_0()
                            .truncate()
                            .text_color(color(self.core.theme.text_dim))
                            .child(crate::ui::dialogs::fmt_time(
                                e.modified,
                                &self.core.cfg.date_format,
                            )),
                    )
                    .child(
                        div()
                            .w(px(widths[2]))
                            .flex_shrink_0()
                            .truncate()
                            .text_color(color(self.core.theme.text_dim))
                            .child(if dir { "Folder".into() } else { e.ext() }),
                    )
                    .child(
                        div()
                            .w(px(widths[3]))
                            .flex_shrink_0()
                            .truncate()
                            .text_color(color(self.core.theme.text_dim))
                            .child(size.map(crate::ui::goto::fmt_size).unwrap_or_default()),
                    )
                });
        }

        let view = cx.entity().downgrade();
        item.on_mouse_down(
            MouseButton::Right,
            cx.listener(move |this, event: &MouseDownEvent, w, cx| {
                this.core.ws.focused = panel;
                if !this.core.ws.tab().selection.contains(
                    &this
                        .core
                        .ws
                        .tab()
                        .visible_paths()
                        .nth(index)
                        .cloned()
                        .unwrap_or_default(),
                ) {
                    this.select(panel, index, event.modifiers, w, cx);
                }
            }),
        )
        .context_menu(move |menu, w, cx| menus::file_menu(menu, view.clone(), w, cx))
        .into_any_element()
    }
    fn panel(&mut self, id: PanelId, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let panel = self.core.ws.panel(id).unwrap();
        let tab = panel.tab();
        let count = if tab.tree_active() {
            tab.tree_rows.len()
        } else {
            tab.visible.order.len()
        };
        let scan_state = tab.listing.state.clone();
        let details = !matches!(
            tab.prefs.mode,
            ViewMode::Grid | ViewMode::List | ViewMode::Columns
        ) || tab.query.flatten;
        let tab_id = tab.id;
        let filter_value = tab.query.text.clone();
        let drop_dir = tab.location.clone();
        let external_dir = drop_dir.clone();
        let selected = tab.selection.len();
        let folders = tab.visible.n_dirs;
        let files = tab.visible.n_files;
        let selected_bytes: u64 = tab
            .listing
            .entries
            .iter()
            .filter(|e| tab.selection.contains(&e.path))
            .filter_map(|e| {
                if e.is_dir() {
                    self.core.dirs.stats(&e.path).map(|s| s.bytes)
                } else {
                    e.size
                }
            })
            .sum();
        let panel_width = self
            .panel_bounds
            .get(&id)
            .map(|b| f32::from(b.size.width))
            .unwrap_or(320.);
        let compact_footer = panel_width < 560.;
        let toolbar = div()
            .h(px(46.))
            .flex()
            .items_center()
            .gap_1()
            .px_2()
            .bg(color(self.core.theme.surface))
            .border_b_1()
            .border_color(color(self.core.theme.separator))
            .child(self.button("back", "←", CommandId::GoBack, cx))
            .child(self.button("forward", "→", CommandId::GoForward, cx))
            .child(self.button("up", "↑", CommandId::GoUp, cx))
            .child(self.breadcrumbs(id, cx))
            .child(self.view_menu(cx))
            .when(panel_width >= 420., |s| {
                s.child(self.button("bookmark", "☆", CommandId::AddBookmark, cx))
            })
            .child(self.panel_menu(cx));
        let filter = if let Some(filter) = self.filters.get(&tab_id) {
            if filter.read(cx).value().as_ref() != filter_value {
                filter.update(cx, |s, cx| s.set_value(filter_value.clone(), window, cx));
            }
            filter.clone()
        } else {
            let filter = cx.new(|cx| {
                let mut s = InputState::new(window, cx).placeholder("Filter…");
                s.set_value(filter_value.clone(), window, cx);
                s
            });
            self.filter_subscriptions.insert(
                tab_id,
                cx.subscribe_in(&filter, window, move |this, input, event, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        if let Some(tab) = this.core.ws.find_tab_mut(tab_id) {
                            tab.query.text = input.read(cx).value().to_string();
                            tab.visible_dirty = true;
                        }
                        this.tick(cx);
                        cx.notify();
                    }
                }),
            );
            self.filters.insert(tab_id, filter.clone());
            filter
        };
        let list = if self.core.ws.panel(id).unwrap().tab().columns_active() {
            self.finder_columns(id, window, cx)
        } else if count == 0 {
            div()
                .size_full()
                .flex()
                .items_center()
                .justify_center()
                .text_color(color(self.core.theme.text_dim))
                .child(match scan_state {
                    crate::model::ScanState::Error(error) => error,
                    crate::model::ScanState::Loading | crate::model::ScanState::Partial => {
                        "Loading folder…".into()
                    }
                    _ => {
                        if filter_value.is_empty() {
                            "This folder is empty".into()
                        } else {
                            "No matching files".into()
                        }
                    }
                })
                .into_any_element()
        } else {
            self.files(id, window, cx)
        };
        let bounds_view = cx.entity().downgrade();
        let scroll_view = bounds_view.clone();
        let measure = canvas(
            move |bounds, _, cx| {
                let _ = bounds_view.update(cx, |this, cx| {
                    if this.panel_bounds.get(&id) != Some(&bounds) {
                        this.panel_bounds.insert(id, bounds);
                        cx.notify();
                    }
                });
            },
            move |bounds, _, window, _| {
                let view = scroll_view.clone();
                window.on_mouse_event(move |event: &ScrollWheelEvent, phase, window, cx| {
                    if phase != DispatchPhase::Capture || !bounds.contains(&event.position) {
                        return;
                    }
                    let _ = view.update(cx, |this, cx| {
                        if this.modal.is_some() {
                            return;
                        }
                        let delta = event.delta.pixel_delta(px(20.));
                        if event.modifiers.control {
                            this.core.ws.focused = id;
                            this.command(
                                if delta.y > px(0.) {
                                    CommandId::ZoomIn
                                } else {
                                    CommandId::ZoomOut
                                },
                                window,
                                cx,
                            );
                            cx.stop_propagation();
                        } else {
                            let lines = matches!(event.delta, ScrollDelta::Lines(_));
                            if (lines || (this.core.cfg.scroll_speed - 1.).abs() > 0.01)
                                && this.wheel_scroll(id, delta, lines, cx)
                            {
                                cx.stop_propagation();
                            }
                        }
                    });
                });
            },
        )
        .absolute()
        .size_full();
        let menu_view = cx.entity().downgrade();
        div()
            .id(("panel", id.0))
            .flex()
            .flex_col()
            .size_full()
            .min_w_0()
            .min_h_0()
            .on_mouse_down(
                MouseButton::Left,
                cx.listener(move |this, _, _, _| this.core.ws.focused = id),
            )
            .on_drop(cx.listener(move |this, files: &FileDrag, w, cx| {
                this.drop_files(files, drop_dir.clone(), w, cx)
            }))
            .on_drop(cx.listener(move |this, drag: &TabDrag, w, cx| {
                let bounds = this.panel_bounds.get(&id).copied();
                let position = w.mouse_position();
                let edge = bounds.and_then(|b| {
                    let x = f32::from(position.x - b.origin.x) / f32::from(b.size.width);
                    let y = f32::from(position.y - b.origin.y) / f32::from(b.size.height);
                    if x < 0.2 {
                        Some((Axis::Horizontal, true))
                    } else if x > 0.8 {
                        Some((Axis::Horizontal, false))
                    } else if y < 0.2 {
                        Some((Axis::Vertical, true))
                    } else if y > 0.8 {
                        Some((Axis::Vertical, false))
                    } else {
                        None
                    }
                });
                let action = if let Some((axis, new_first)) = edge {
                    Action::SplitWithTab {
                        from: drag.panel,
                        index: drag.index,
                        target: id,
                        axis,
                        new_first,
                    }
                } else {
                    Action::MoveTab {
                        from: drag.panel,
                        index: drag.index,
                        to: id,
                        to_index: this.core.ws.panel(id).unwrap().tabs.len(),
                    }
                };
                this.action(action, w, cx);
            }))
            .on_drop(cx.listener(move |this, files: &ExternalPaths, w, cx| {
                this.drop_external(files, external_dir.clone(), w, cx);
            }))
            .when(!chrome::on_top_edge(&self.core.ws.root, id), |s| {
                s.child(self.panel_tabs(id, cx))
            })
            .child(toolbar)
            .when(details, |s| s.child(self.sort_header(id, cx)))
            .child(
                div()
                    .id("file-area")
                    .bg(color(self.core.theme.bg))
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .on_mouse_down(
                        MouseButton::Left,
                        cx.listener(move |this, event: &MouseDownEvent, w, cx| {
                            this.begin_band(id, event, w, cx)
                        }),
                    )
                    .child(measure)
                    .child(
                        div()
                            .size_full()
                            .opacity(if self.core.ws.focused == id {
                                1.
                            } else {
                                self.core.cfg.inactive_panel_opacity
                            })
                            .child(list),
                    )
                    .context_menu(move |menu, _, _| {
                        menus::background_menu(menu, menu_view.clone())
                    }),
            )
            .child(self.panel_footer(
                &filter,
                compact_footer,
                selected,
                selected_bytes,
                folders,
                files,
                cx,
            ))
            .into_any_element()
    }
    fn workspace(
        &mut self,
        node: SplitNode,
        path: Vec<bool>,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        match node {
            SplitNode::Leaf(id) => self.panel(id, window, cx),
            SplitNode::Split { axis, ratio, a, b } => {
                let mut first_path = path.clone();
                first_path.push(false);
                let mut second_path = path.clone();
                second_path.push(true);
                let first = self.workspace(*a, first_path, window, cx);
                let second = self.workspace(*b, second_path, window, cx);
                let view = cx.entity().downgrade();
                let measure_path = path.clone();
                let measure = canvas(
                    move |bounds, _, cx| {
                        let _ = view.update(cx, |this, _| {
                            this.split_bounds.insert(measure_path.clone(), bounds);
                        });
                    },
                    |_, _, _, _| {},
                )
                .absolute()
                .size_full();
                let divider = self.resize_bar(Resize::Split(path), axis == Axis::Horizontal, cx);
                div()
                    .relative()
                    .flex()
                    .size_full()
                    .child(measure)
                    .bg(color(self.core.theme.separator))
                    .when(axis == Axis::Vertical, |s| s.flex_col())
                    .child(
                        div()
                            .min_w_0()
                            .min_h_0()
                            .map(|mut s| {
                                s.style().flex_grow = Some(ratio);
                                s
                            })
                            .flex_basis(px(0.))
                            .child(first),
                    )
                    .child(divider)
                    .child(
                        div()
                            .min_w_0()
                            .min_h_0()
                            .map(|mut s| {
                                s.style().flex_grow = Some(1. - ratio);
                                s
                            })
                            .flex_basis(px(0.))
                            .child(second),
                    )
                    .into_any_element()
            }
        }
    }
}
impl Render for Cockpit {
    fn render(&mut self, window: &mut Window, cx: &mut Context<Self>) -> impl IntoElement {
        self.automate(window, cx);
        self.animate_wheel(window);
        if self.core.cfg.show_diagnostics {
            self.core.diagnostics.frame();
        }
        for image in self.retired_images.drain(..) {
            let _ = window.drop_image(image);
        }
        self.scale = window.scale_factor();
        self.consume_popup(window, cx);
        if gpui_component::Theme::global(cx).is_dark() != self.core.theme.dark {
            gpui_component::Theme::change(
                if self.core.theme.dark {
                    gpui_component::ThemeMode::Dark
                } else {
                    gpui_component::ThemeMode::Light
                },
                Some(window),
                cx,
            );
        }
        let theme = gpui_component::Theme::global_mut(cx);
        theme.font_family = self.core.desktop.font_family.clone().into();
        theme.font_size = px(self.core.cfg.ui_font_size);
        theme.radius = px(self.core.theme.corner_radius as f32);
        theme.colors.background = gpui::transparent_black().into();
        theme.colors.window_border = gpui::transparent_black().into();
        theme.colors.foreground = color(self.core.theme.text).into();
        theme.colors.popover = color(self.core.theme.popup).into();
        theme.colors.popover_foreground = color(self.core.theme.text).into();
        theme.colors.accent = color(self.core.theme.hover).into();
        theme.colors.accent_foreground = color(self.core.theme.text).into();
        theme.colors.primary = color(self.core.theme.accent).into();
        theme.colors.primary_foreground = color(self.core.theme.selection_text).into();
        theme.colors.muted = color(self.core.theme.surface).into();
        theme.colors.muted_foreground = color(self.core.theme.text_dim).into();
        theme.colors.border = color(self.core.theme.separator).into();
        theme.colors.input = color(self.core.theme.separator).into();
        theme.colors.selection = color(self.core.theme.selection).into();
        theme.colors.caret = color(self.core.theme.text).into();
        theme.colors.slider_bar = color(self.core.theme.accent).into();

        let right = self.core.cfg.show_inspector
            && self.core.cfg.inspector_dock == crate::config::InspectorDock::Right;
        let width = f32::from(window.viewport_size().width) - 26.;
        self.core.cfg.sidebar_width = self
            .core
            .cfg
            .sidebar_width
            .clamp(140., 480.)
            .min((width - 320. - if right { 261. } else { 0. }).max(0.));
        let available = width
            - if self.core.cfg.show_sidebar {
                self.core.cfg.sidebar_width + 1.
            } else {
                0.
            };
        let maximum = if self.core.cfg.inspector_dock == crate::config::InspectorDock::Right {
            available - 321.
        } else {
            f32::from(window.viewport_size().height) - 280.
        };
        self.core.cfg.inspector_size = self.core.cfg.inspector_size.max(180.).min(maximum.max(0.));
        // Keep the same rounded shell when snapped or maximized as the egui edition.
        let rounded = !window.is_fullscreen();
        self.window_rounded = rounded;
        let mut body = div().flex().size_full().min_h_0();
        if self.core.cfg.show_sidebar {
            body = body
                .child(self.sidebar(cx))
                .child(self.resize_bar(Resize::Sidebar, true, cx));
        }
        let mut work = div().flex().flex_1().min_w_0().min_h_0().h_full().when(
            self.core.cfg.inspector_dock == crate::config::InspectorDock::Bottom,
            |s| s.flex_col(),
        );
        work = work.child(div().flex_1().min_w_0().min_h_0().child(self.workspace(
            self.core.ws.root.clone(),
            Vec::new(),
            window,
            cx,
        )));
        if self.core.cfg.show_inspector {
            work = work
                .child(self.resize_bar(
                    Resize::Inspector,
                    self.core.cfg.inspector_dock == crate::config::InspectorDock::Right,
                    cx,
                ))
                .child(self.inspector(window, cx));
        }
        body = body.child(work);
        let mut root = div()
            .relative()
            .size_full()
            .when(rounded, |s| s.rounded(px(12.)))
            .overflow_hidden()
            .font_family(self.core.desktop.font_family.clone())
            .text_size(px(self.core.cfg.ui_font_size))
            .bg(color(self.core.theme.bg))
            .text_color(color(self.core.theme.text))
            .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, w, cx| {
                this.resizing(event, w, cx);
                this.move_band(event, cx);
            }))
            .on_mouse_up(
                MouseButton::Left,
                cx.listener(|this, _, _, cx| {
                    this.resize = None;
                    this.band = None;
                    cx.notify();
                }),
            )
            .track_focus(&self.focus)
            .capture_key_down(cx.listener(Self::key))
            .flex()
            .flex_col()
            .child(self.titlebar(cx))
            .child(div().flex_1().min_h_0().child(body));
        for (direction, key) in [
            (NavigationDirection::Back, "Mouse4"),
            (NavigationDirection::Forward, "Mouse5"),
        ] {
            root = root.on_mouse_down(
                MouseButton::Navigate(direction),
                cx.listener(move |this, event: &MouseDownEvent, w, cx| {
                    if this.modal.is_some() {
                        return;
                    }
                    if let Some((&panel, _)) = this
                        .panel_bounds
                        .iter()
                        .find(|(_, bounds)| bounds.contains(&event.position))
                    {
                        this.core.ws.focused = panel;
                    }
                    let m = event.modifiers;
                    if let Some(command) = this
                        .core
                        .bindings
                        .iter()
                        .find(|(chord, _)| {
                            chord.key == key
                                && chord.ctrl == m.control
                                && chord.alt == m.alt
                                && chord.shift == m.shift
                        })
                        .map(|(_, command)| *command)
                    {
                        this.command(command, w, cx);
                        cx.stop_propagation();
                    }
                }),
            );
        }
        root = root.children(self.band_overlay()).child(self.jobs(cx));
        if self.core.cfg.show_diagnostics {
            root = root.child(
                div()
                    .id("performance-overlay")
                    .absolute()
                    .right_3()
                    .bottom(px(48.))
                    .p_3()
                    .rounded_md()
                    .bg(color(self.core.theme.popup))
                    .border_1()
                    .border_color(color(self.core.theme.separator))
                    .font_family("monospace")
                    .text_size(px(12.))
                    .children(
                        self.core
                            .diagnostics
                            .lines()
                            .into_iter()
                            .map(|line| div().child(line)),
                    )
                    .tooltip(|w, cx| {
                        gpui_component::tooltip::Tooltip::new(crate::ui::diagnostics::EXPLANATION)
                            .build(w, cx)
                    }),
            );
        }
        if self.modal.is_some() {
            root = root.child(self.dialog(window, cx));
        }
        if let Some(toast) = self.core.toasts.last() {
            root = root.child(
                div()
                    .absolute()
                    .bottom_4()
                    .left_4()
                    .p_3()
                    .rounded_md()
                    .bg(color(self.core.theme.popup))
                    .child(toast.text.clone()),
            );
        }
        root.children(chrome::resize_edges(window))
    }
}
impl Drop for Cockpit {
    fn drop(&mut self) {
        self.core.native_save();
    }
}
pub fn run() {
    // Keep simultaneous editions from overwriting each other's workspace and settings.
    if std::env::var_os("COCKPIT_CONFIG_DIR").is_none() {
        let original = crate::config::config_dir();
        let alternate = original.with_file_name("cockpit-gpui");
        if !alternate.exists() {
            let _ = std::fs::create_dir_all(&alternate);
            if let Ok(entries) = std::fs::read_dir(&original) {
                for entry in entries.flatten() {
                    if entry.path().is_file() {
                        let _ = std::fs::copy(entry.path(), alternate.join(entry.file_name()));
                    }
                }
            }
        }
        if !alternate.join("themes").exists() {
            if let Ok(entries) = std::fs::read_dir(original.join("themes")) {
                let _ = std::fs::create_dir_all(alternate.join("themes"));
                for entry in entries.flatten() {
                    if entry.path().extension().is_some_and(|ext| ext == "json") {
                        let _ = std::fs::copy(
                            entry.path(),
                            alternate.join("themes").join(entry.file_name()),
                        );
                    }
                }
            }
        }
        unsafe {
            std::env::set_var("COCKPIT_CONFIG_DIR", alternate);
        }
    }
    let start = std::env::args_os()
        .nth(1)
        .map(crate::launch_args::arg_to_path)
        .map(|path| {
            let path = if path.is_relative() {
                std::env::current_dir().unwrap_or_default().join(path)
            } else {
                path
            };
            crate::app::normalize(&path)
        });
    Application::new()
        .with_assets(component_assets::Assets)
        .run(move |cx| {
            gpui_component::init(cx);
            cx.text_system()
                .add_fonts(vec![std::borrow::Cow::Borrowed(
                    egui_phosphor::Variant::Regular.font_bytes(),
                )])
                .expect("load toolbar icons");
            cx.on_window_closed(|cx| {
                if cx.windows().is_empty() {
                    cx.quit();
                }
            })
            .detach();
            let bounds = Bounds::centered(None, size(px(1200.), px(760.)), cx);
            cx.open_window(
                WindowOptions {
                    window_bounds: Some(WindowBounds::Windowed(bounds)),
                    focus: std::env::var_os("COCKPIT_COMMANDS").is_none(),
                    titlebar: Some(TitlebarOptions {
                        title: Some("Cockpit - GPUI".into()),
                        appears_transparent: true,
                        ..Default::default()
                    }),
                    window_decorations: Some(WindowDecorations::Client),
                    window_background: WindowBackgroundAppearance::Transparent,
                    window_min_size: Some(size(px(800.), px(480.))),
                    ..Default::default()
                },
                move |window, cx| {
                    let view = cx.new(|cx| Cockpit::new(window, cx, start));
                    cx.new(|cx| gpui_component::Root::new(view, window, cx))
                },
            )
            .expect("open Cockpit GPUI window");
            if std::env::var_os("COCKPIT_COMMANDS").is_none() {
                cx.activate(true);
            }
        });
}

#[cfg(test)]
mod color_tests {
    #[test]
    fn translucent_theme_colors_are_not_premultiplied_twice() {
        let converted = super::color(egui::Color32::from_rgba_unmultiplied(255, 100, 0, 76));
        assert!((converted.r - 1.).abs() < 0.01);
        assert!((converted.g - 100. / 255.).abs() < 0.02);
        assert!((converted.a - 76. / 255.).abs() < 0.01);
    }
}
