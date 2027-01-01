use super::*;
use crate::ui::{
    assets::{Asset, AssetCache},
    inspector::{Content, Inspection, MediaKind},
    media::{Player, StartOptions},
};
use gpui_component::{checkbox::Checkbox, slider::Slider};
use std::sync::mpsc;

pub(super) struct Preview {
    path: Option<PathBuf>,
    stamp: Option<(Option<std::time::SystemTime>, Option<u64>)>,
    reload: bool,
    tx: mpsc::Sender<(PathBuf, Arc<AtomicBool>)>,
    rx: mpsc::Receiver<(PathBuf, Inspection)>,
    cancel: Arc<AtomicBool>,
    data: Option<Inspection>,
    lines: Arc<Vec<String>>,
    player: Option<Player>,
    audio: crate::ui::audio_visual::AudioVisual,
    audio_bounds: Bounds<Pixels>,
    // User intent survives EOF so auditioning the next file still starts playback.
    pub playing: bool,
    volume: f64,
    pinned: bool,
    zoom: f32,
    fit: bool,
    show_properties: bool,
    image_scroll: ScrollHandle,
    checker: bool,
    viewport: Size<Pixels>,
    image_bounds: Bounds<Pixels>,
    image_dims: egui::Vec2,
    image_pan: egui::Vec2,
    pan: Option<(Point<Pixels>, Point<Pixels>)>,
}
impl Default for Preview {
    fn default() -> Self {
        let (tx, requests) = mpsc::channel::<(PathBuf, Arc<AtomicBool>)>();
        let (results, rx) = mpsc::channel();
        std::thread::spawn(move || {
            while let Ok(mut request) = requests.recv() {
                while let Ok(next) = requests.try_recv() {
                    request = next;
                }
                let (path, cancel) = request;
                let data = crate::ui::inspector::inspect(
                    &path,
                    AssetCache::is_image(&path),
                    // this edition has no 3D view: show model files as text, never mesh them
                    true,
                    &cancel,
                );
                if !cancel.load(Ordering::Relaxed) && results.send((path, data)).is_err() {
                    break;
                }
            }
        });
        Self {
            path: None,
            stamp: None,
            reload: false,
            tx,
            rx,
            cancel: Arc::new(AtomicBool::new(false)),
            data: None,
            lines: Arc::new(Vec::new()),
            player: None,
            audio: Default::default(),
            audio_bounds: Bounds::default(),
            playing: false,
            volume: 80.,
            pinned: false,
            zoom: 1.,
            fit: true,
            show_properties: true,
            image_scroll: ScrollHandle::new(),
            checker: true,
            viewport: Size::default(),
            image_bounds: Bounds::default(),
            image_dims: egui::Vec2::ZERO,
            image_pan: egui::Vec2::ZERO,
            pan: None,
        }
    }
}
impl Drop for Preview {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
impl Preview {
    pub fn image_report(&self) -> serde_json::Value {
        serde_json::json!({"fit":self.fit,"zoom":self.zoom,"dimensions":[self.image_dims.x,self.image_dims.y],"pan":[self.image_pan.x,self.image_pan.y],"bounds":[f32::from(self.image_bounds.origin.x),f32::from(self.image_bounds.origin.y),f32::from(self.image_bounds.size.width),f32::from(self.image_bounds.size.height)]})
    }
    pub fn zoom_image(&mut self, delta: f32, pointer: Point<Pixels>, scale: f32) {
        let bounds = self.image_bounds;
        let (rect, old) = image_geometry(self, bounds, scale);
        let center = bounds.center();
        let pan = rect.center() - egui::pos2(f32::from(center.x), f32::from(center.y));
        let next = (old * (delta * 0.004).exp()).clamp(0.01, 32.);
        let pointer = pointer - center;
        self.image_pan = crate::ui::inspector::zoom_pan(
            pan,
            egui::vec2(f32::from(pointer.x), f32::from(pointer.y)),
            old / scale,
            next / scale,
        );
        self.zoom = next;
        self.fit = false;
    }
    pub fn image_center(&self) -> Point<Pixels> {
        self.image_bounds.center()
    }
    pub fn content_bytes(&self) -> u64 {
        self.data
            .as_ref()
            .map_or(0, |data| data.content.estimated_bytes())
            + self
                .lines
                .iter()
                .map(|line| line.capacity() as u64)
                .sum::<u64>()
    }
    pub fn invalidate(&mut self) {
        self.reload = true;
    }
    pub fn set_playing(&mut self, playing: bool) {
        self.playing = playing;
        if let Some(player) = &self.player {
            if playing && player.status().eof {
                player.seek(0.);
            }
            player.pause(!playing);
        }
    }
    pub fn actively_playing(&self) -> bool {
        self.playing
            && self.player.as_ref().is_some_and(|player| {
                let status = player.status();
                !status.eof && status.error.is_none()
            })
    }
    pub fn audio_report(&self) -> serde_json::Value {
        match self.audio.result() {
            Some(Ok(texture)) => serde_json::json!({"ready":true,"size":texture.size()}),
            Some(Err(error)) => serde_json::json!({"ready":false,"error":error}),
            None => serde_json::json!({"ready":false}),
        }
    }
    pub fn report(&self) -> serde_json::Value {
        self.player.as_ref().map(|p|{let s=p.status();serde_json::json!({"playing":self.playing,"eof":s.eof,"loaded":s.loaded,"position":s.position,"duration":s.duration,"error":s.error})}).unwrap_or(serde_json::Value::Null)
    }

    pub fn seek(&self, fraction: f64) {
        if let Some(player) = &self.player {
            player.seek(player.status().duration * fraction);
        }
    }
    pub fn volume(&mut self, value: f64) {
        self.volume = value;
        if let Some(player) = &self.player {
            player.volume(value);
        }
    }

    pub fn poll(&mut self, core: &mut FilespaceApp, bridge: &egui::Context) {
        let path = if !core.cfg.show_inspector {
            None
        } else if self.pinned {
            self.path.clone()
        } else {
            core.ws.tab().cursor.clone()
        };
        let stamp = path
            .as_ref()
            .and_then(|p| core.ws.all_tabs().find_map(|t| t.entry(p)))
            .map(|e| (e.modified, e.size));
        if path != self.path || stamp != self.stamp || self.reload {
            self.stamp = stamp;
            self.reload = false;
            self.cancel.store(true, Ordering::Relaxed);
            self.cancel = Arc::new(AtomicBool::new(false));
            self.player = None;
            self.audio = Default::default();
            self.data = None;
            if !core.cfg.inspector_keep_playing || path.is_none() {
                self.playing = false;
            }
            if !core.cfg.inspector_keep_view || path.is_none() || self.path.is_none() {
                self.fit = true;
                self.zoom = 1.;
                self.image_pan = egui::Vec2::ZERO;
                self.image_scroll.set_offset(point(px(0.), px(0.)));
            }
            self.path = path.clone();
            if let Some(path) = path {
                let _ = self.tx.send((path, self.cancel.clone()));
            }
            crate::ui::wake::request(&bridge);
        }
        while let Ok((path, data)) = self.rx.try_recv() {
            if Some(&path) == self.path.as_ref() {
                if let Content::Media(kind) = data.content {
                    let options = StartOptions {
                        soundfont: core.cfg.midi_soundfont.as_str().into(),
                        video: kind == MediaKind::Video,
                        playing: self.playing,
                        volume: self.volume,
                        graphics_card: core.cfg.inspector_graphics_card,
                        ..Default::default()
                    };
                    self.player = Some(Player::start(bridge, path, options));
                }
                self.lines = Arc::new(match &data.content {
                    Content::Text(doc) => doc
                        .text
                        .lines()
                        .map(|s| {
                            s.chars()
                                .take(4000)
                                .collect::<String>()
                                .replace('\t', "    ")
                        })
                        .collect(),
                    Content::Preview { text, .. } => text.lines().map(str::to_owned).collect(),
                    Content::Hex { lines, .. } => lines.clone(),
                    Content::Playlist(list) => {
                        list.entries.iter().map(|e| e.title.to_string()).collect()
                    }
                    _ => Vec::new(),
                });
                self.data = Some(data);
                crate::ui::wake::request(&bridge);
            }
        }
        if matches!(
            self.data.as_ref().map(|d| &d.content),
            Some(Content::Media(MediaKind::Audio | MediaKind::Module))
        ) {
            if let (Some(path), Some(player)) = (&self.path, &self.player) {
                self.audio.sync(
                    path,
                    core.cfg.inspector_audio_view,
                    player.status().duration,
                    bridge,
                );
            }
        }
    }
}
impl Filespace {
    pub(super) fn inspector(&mut self, window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        let bottom = self.core.cfg.inspector_dock == crate::config::InspectorDock::Bottom;
        let mut pane = div()
            .when(bottom, |s| s.w_full().h(px(self.core.cfg.inspector_size)))
            .when(!bottom, |s| s.w(px(self.core.cfg.inspector_size)).h_full())
            .flex_shrink_0()
            .flex()
            .flex_col();
        let title = self
            .preview
            .path
            .as_ref()
            .and_then(|p| p.file_name())
            .map(|s| s.to_string_lossy().into_owned())
            .unwrap_or_else(|| "Inspector".into());
        pane = pane.child(
            div()
                .h(px(46.))
                .flex_shrink_0()
                .flex()
                .items_center()
                .gap_1()
                .px_2()
                .bg(color(self.core.theme.surface))
                .border_b_1()
                .border_color(color(self.core.theme.separator))
                .child(self.button("close-inspector", "×", CommandId::ToggleInspector, cx))
                .child(
                    div()
                        .id("pin")
                        .px_2()
                        .cursor_pointer()
                        .font_family("Phosphor")
                        .text_size(px(18.))
                        .child(if self.preview.pinned {
                            egui_phosphor::regular::PUSH_PIN_SLASH
                        } else {
                            egui_phosphor::regular::PUSH_PIN
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.preview.pinned = !this.preview.pinned;
                            cx.notify();
                        })),
                )
                .child(div().flex_1().truncate().child(title))
                .child(self.button("inspector-dock", "⇥", CommandId::ToggleInspectorDock, cx))
                .child(
                    div()
                        .id("properties-toggle")
                        .px_2()
                        .font_family("Phosphor")
                        .text_size(px(18.))
                        .child(egui_phosphor::regular::INFO)
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.preview.show_properties = !this.preview.show_properties;
                            cx.notify();
                        })),
                ),
        );
        let mut media_controls = None;
        let mut content = div()
            .id("preview")
            .relative()
            .flex_1()
            .min_h_0()
            .overflow_scroll()
            .track_scroll(&self.preview.image_scroll)
            .p_4();
        if let Some(data) = &self.preview.data {
            if let Some(error) = &data.error {
                content = content.child(
                    div()
                        .text_color(color(self.core.theme.error))
                        .child(error.clone()),
                );
            }
            let texture = match &data.content {
                Content::Image => match self.core.assets.image(
                    self.preview.path.as_ref().unwrap(),
                    data.entry.as_ref().and_then(|e| e.modified),
                    if self.preview.fit {
                        1600
                    } else {
                        (self.preview.image_dims.max_elem() * self.preview.zoom).clamp(1600., 4096.)
                            as u32
                    },
                ) {
                    Asset::Ready { tex, .. } => Some(tex),
                    _ => None,
                },
                Content::Media(_) => self
                    .preview
                    .player
                    .as_ref()
                    .and_then(|p| p.status().texture),
                _ => None,
            };
            if let Some(image) = texture.and_then(|t| self.images.get(&t.id()).cloned()) {
                if matches!(data.content, Content::Image) {
                    let dims = self
                        .core
                        .assets
                        .image_dims(self.preview.path.as_ref().unwrap())
                        .unwrap_or([image.size(0).width.0 as u32, image.size(0).height.0 as u32]);
                    self.preview.image_dims = egui::vec2(dims[0] as f32, dims[1] as f32);
                    content = image_canvas(&self.preview, image, window, cx);
                } else {
                    content = content.child(img(image).size_full().object_fit(ObjectFit::Contain));
                }
            }
            if matches!(data.content, Content::Image) {
                pane =
                    pane.child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .px_3()
                            .py_1()
                            .bg(color(self.core.theme.surface))
                            .child(
                                div()
                                    .id("image-fit")
                                    .px_2()
                                    .child("Fit")
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.preview.fit = true;
                                        this.preview.image_pan = egui::Vec2::ZERO;
                                        cx.notify();
                                    })),
                            )
                            .child(div().id("image-actual").px_2().child("1:1").on_click(
                                cx.listener(|this, _, _, cx| {
                                    this.preview.fit = false;
                                    this.preview.zoom = 1.;
                                    this.preview.image_pan = egui::Vec2::ZERO;
                                    cx.notify();
                                }),
                            ))
                            .child(
                                div()
                                    .id("image-out")
                                    .px_2()
                                    .child("−")
                                    .on_click(cx.listener(|this, _, window, cx| {
                                        let (_, zoom) = image_geometry(
                                            &this.preview,
                                            this.preview.image_bounds,
                                            window.scale_factor(),
                                        );
                                        this.preview.fit = false;
                                        this.preview.zoom = (zoom / 1.25).max(0.01);
                                        cx.notify();
                                    })),
                            )
                            .child(
                                div()
                                    .id("image-checker")
                                    .px_2()
                                    .font_family("Phosphor")
                                    .child(egui_phosphor::regular::CHECKERBOARD)
                                    .on_click(cx.listener(|this, _, _, cx| {
                                        this.preview.checker = !this.preview.checker;
                                        cx.notify();
                                    })),
                            )
                            .child(div().id("image-in").px_2().child("+").on_click(cx.listener(
                                |this, _, window, cx| {
                                    let (_, zoom) = image_geometry(
                                        &this.preview,
                                        this.preview.image_bounds,
                                        window.scale_factor(),
                                    );
                                    this.preview.fit = false;
                                    this.preview.zoom = (zoom * 1.25).min(32.);
                                    cx.notify();
                                },
                            ))),
                    );
            }
            match &data.content {
                Content::Text(_)
                | Content::Preview { .. }
                | Content::Hex { .. }
                | Content::Playlist(_) => {
                    let lines = self.preview.lines.clone();
                    let font_size = self.core.cfg.inspector_font_size;
                    let dim = color(self.core.theme.text_dim);
                    let note = match &data.content {
                        Content::Text(doc) => format!(
                            "{} lines · {} · {:?}{}{}",
                            doc.lines.len(),
                            doc.encoding,
                            doc.ending,
                            if doc.truncated { " · truncated" } else { "" },
                            if doc.lossy {
                                " · invalid characters replaced"
                            } else {
                                ""
                            }
                        ),
                        Content::Preview { title, .. } => title.to_string(),
                        Content::Hex { total, .. } => format!("Hex · {total} bytes"),
                        Content::Playlist(list) => {
                            format!("Playlist · {} entries", list.entries.len())
                        }
                        _ => String::new(),
                    };
                    let copy = match &data.content {
                        Content::Text(doc) => doc.text.clone(),
                        // (the note about its length has a space that doesn't break)
                        Content::Preview { text, .. } => match text.strip_suffix("512\u{a0}KB") {
                            Some(text) => format!("{text}512 KB"),
                            None => text.clone(),
                        },
                        _ => self.preview.lines.join("\n"),
                    };
                    pane = pane.child(
                        div()
                            .flex()
                            .items_center()
                            .justify_between()
                            .px_3()
                            .py_2()
                            .child(div().text_size(px(11.)).child(note))
                            .child(div().id("copy-preview").px_2().child("Copy text").on_click(
                                move |_, _, cx| {
                                    cx.write_to_clipboard(ClipboardItem::new_string(copy.clone()))
                                },
                            )),
                    );
                    if matches!(
                        data.content,
                        Content::Preview {
                            thumbnail: true,
                            ..
                        }
                    ) {
                        if let Asset::Ready { tex, .. } = self.core.assets.thumbnail(
                            self.preview.path.as_ref().unwrap(),
                            data.entry.as_ref().and_then(|e| e.modified),
                            600,
                        ) {
                            if let Some(image) = self.images.get(&tex.id()) {
                                pane = pane.child(
                                    img(image.clone())
                                        .w_full()
                                        .h(px(180.))
                                        .object_fit(ObjectFit::Contain),
                                );
                            }
                        }
                    }
                    let list = uniform_list("preview-lines", lines.len(), move |range, _, _| {
                        range
                            .map(|index| {
                                div()
                                    .h(px(font_size * 1.5))
                                    .flex()
                                    .gap_3()
                                    .font_family("monospace")
                                    .text_size(px(font_size))
                                    .child(
                                        div()
                                            .w(px(48.))
                                            .text_right()
                                            .text_color(dim)
                                            .child((index + 1).to_string()),
                                    )
                                    .child(lines[index].clone())
                            })
                            .collect::<Vec<_>>()
                    })
                    .with_horizontal_sizing_behavior(ListHorizontalSizingBehavior::Unconstrained)
                    .size_full();
                    content = div().id("preview-text").flex_1().min_h_0().child(list);
                }
                Content::Folder {
                    children,
                    truncated,
                    error,
                } => {
                    let n_dirs = children.iter().filter(|e| e.is_dir()).count();
                    let n_files = children.len() - n_dirs;
                    let children = Arc::new(children.clone());
                    pane = pane.child(div().px_3().py_2().child(format!(
                        "{n_dirs} folders · {n_files} files{}",
                        if *truncated { " · truncated" } else { "" }
                    )));
                    if let Some(error) = error {
                        pane = pane.child(
                            div()
                                .px_3()
                                .text_color(color(self.core.theme.error))
                                .child(error.clone()),
                        );
                    }
                    let list = uniform_list(
                        "preview-folder",
                        children.len(),
                        cx.processor(move |_this, range: std::ops::Range<usize>, _, cx| {
                            range
                                .map(|index| {
                                    let path = children[index].path.clone();
                                    div()
                                        .id(index)
                                        .h(px(30.))
                                        .px_3()
                                        .child(children[index].name.clone())
                                        .on_click(cx.listener(move |this, _, w, cx| {
                                            this.action(
                                                Action::Open {
                                                    path: path.clone(),
                                                    dest: Destination::CurrentTab,
                                                },
                                                w,
                                                cx,
                                            )
                                        }))
                                })
                                .collect::<Vec<_>>()
                        }),
                    )
                    .size_full();
                    content = div()
                        .id("preview-folder-content")
                        .flex_1()
                        .min_h_0()
                        .child(list);
                }
                Content::Font(font) => {
                    content = content.child(format!(
                        "{} · {} · Font specimens are available in the main egui edition.",
                        font.family, font.style
                    ));
                }
                Content::Model(_) => {
                    content = content
                        .child("Interactive 3D preview is available in the main egui edition.");
                }
                Content::Unsupported { reason } => {
                    content = content.child(
                        reason
                            .clone()
                            .unwrap_or_else(|| "No preview available".into()),
                    );
                }
                Content::Media(_) => {
                    if let Some(player) = &self.preview.player {
                        let status = player.status();
                        if status.duration > 0. {
                            let value = (status.position / status.duration * 1000.) as f32;
                            if (self.seek_slider.read(cx).value().start() - value).abs() > 1. {
                                self.seek_slider
                                    .update(cx, |s, cx| s.set_value(value, window, cx));
                            }
                        }
                        if status.seeking && status.instruments.is_some() {
                            content = content.child("Seeking…");
                        }
                        if let Some((label, _)) = status.instruments {
                            content = content.child(
                                div()
                                    .text_size(px(12.))
                                    .child(format!("Instruments: {label}")),
                            );
                        }
                        if let Some(error) = status.error {
                            content = content
                                .child(div().text_color(color(self.core.theme.error)).child(error));
                        }
                        media_controls = Some(
                            div()
                                .flex_shrink_0()
                                .p_3()
                                .flex()
                                .flex_col()
                                .child(div().mt_3().child(Slider::new(&self.seek_slider)))
                                .child(
                                    div()
                                        .mt_4()
                                        .flex()
                                        .items_center()
                                        .gap_3()
                                        .child(
                                            div()
                                                .id("play")
                                                .px_3()
                                                .py_2()
                                                .rounded_md()
                                                .bg(color(self.core.theme.hover))
                                                .child(if self.preview.playing {
                                                    "Pause"
                                                } else {
                                                    "Play"
                                                })
                                                .on_click(cx.listener(|this, _, w, cx| {
                                                    this.preview.set_playing(!this.preview.playing);
                                                    this.focus.focus(w);
                                                    cx.notify();
                                                })),
                                        )
                                        .child(format!(
                                            "{} / {}",
                                            time(status.position),
                                            time(status.duration)
                                        )),
                                )
                                .child(
                                    div()
                                        .mt_2()
                                        .flex()
                                        .gap_3()
                                        .child(
                                            div()
                                                .id("rewind")
                                                .px_2()
                                                .py_1()
                                                .child("−10 s")
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    if let Some(p) = &this.preview.player {
                                                        p.seek((p.status().position - 10.).max(0.));
                                                    }
                                                })),
                                        )
                                        .child(
                                            div()
                                                .id("forward-media")
                                                .px_2()
                                                .py_1()
                                                .child("+10 s")
                                                .on_click(cx.listener(|this, _, _, _| {
                                                    if let Some(p) = &this.preview.player {
                                                        p.seek(
                                                            (p.status().position + 10.)
                                                                .min(p.status().duration),
                                                        );
                                                    }
                                                })),
                                        ),
                                )
                                .child(
                                    div()
                                        .mt_3()
                                        .flex()
                                        .items_center()
                                        .gap_3()
                                        .child("Volume")
                                        .child(
                                            div().flex_1().child(Slider::new(&self.volume_slider)),
                                        ),
                                )
                                .child(
                                    Checkbox::new("keep-playing")
                                        .mt_4()
                                        .py_2()
                                        .label("Keep playing when switching files")
                                        .checked(self.core.cfg.inspector_keep_playing)
                                        .on_click(cx.listener(|this, _, w, cx| {
                                            this.command(
                                                CommandId::ToggleInspectorKeepPlaying,
                                                w,
                                                cx,
                                            )
                                        })),
                                )
                                .into_any_element(),
                        );
                    }
                }
                _ => {}
            }
        } else {
            content = content.child(if self.preview.path.is_some() {
                "Loading preview…"
            } else {
                "Select a file to preview"
            });
        }
        if matches!(
            self.preview.data.as_ref().map(|d| &d.content),
            Some(Content::Media(MediaKind::Audio | MediaKind::Module))
        ) {
            content = content.child(self.audio_visualization(cx));
        }
        let view = cx.entity().downgrade();
        let measure = canvas(
            move |bounds, _, cx| {
                let _ = view.update(cx, |this, _| this.preview.viewport = bounds.size);
            },
            |_, _, _, _| {},
        )
        .absolute()
        .size_full();
        pane = pane
            .child(
                div()
                    .relative()
                    .flex_1()
                    .min_h_0()
                    .flex()
                    .flex_col()
                    .child(measure)
                    .child(content),
            )
            .children(media_controls);
        if let Some(path) = self.preview.path.clone() {
            pane = pane.child(
                div()
                    .id("inspector-properties")
                    .when(self.window_rounded, |s| s.rounded_br(px(12.)))
                    .max_h(px(210.))
                    .overflow_y_scroll()
                    .flex_shrink_0()
                    .p_3()
                    .bg(color(self.core.theme.surface))
                    .flex()
                    .flex_col()
                    .gap_2()
                    .child(
                        div()
                            .id("open-default")
                            .px_3()
                            .py_2()
                            .rounded_md()
                            .bg(color(self.core.theme.hover))
                            .child("↗  Open in default app")
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.action(
                                    Action::Open {
                                        path: path.clone(),
                                        dest: Destination::CurrentTab,
                                    },
                                    w,
                                    cx,
                                )
                            })),
                    )
                    .children(
                        self.preview
                            .data
                            .as_ref()
                            .filter(|_| self.preview.show_properties)
                            .into_iter()
                            .flat_map(|data| {
                                let mut lines = vec![
                                    format!(
                                        "Path   {}",
                                        self.preview.path.as_ref().unwrap().display()
                                    ),
                                    format!("Type   {}", data.mime),
                                    format!("Owner   {} · {}", data.owner, data.group),
                                ];
                                if let Some(e) = &data.entry {
                                    lines.push(format!(
                                        "Size   {}",
                                        crate::ui::goto::fmt_size(e.size.unwrap_or(0))
                                    ));
                                    lines.push(format!(
                                        "Modified   {}",
                                        crate::ui::dialogs::fmt_time(e.modified, "%Y-%m-%d %H:%M")
                                    ));
                                    lines.push(format!(
                                        "Created   {}",
                                        crate::ui::dialogs::fmt_time(e.created, "%Y-%m-%d %H:%M")
                                    ));
                                    lines.push(format!(
                                        "Accessed   {}",
                                        crate::ui::dialogs::fmt_time(e.accessed, "%Y-%m-%d %H:%M")
                                    ));
                                    lines.push(format!("Permissions   {:o}", e.mode & 0o7777));
                                }
                                lines
                                    .into_iter()
                                    .map(|line| div().text_size(px(12.)).child(line))
                            }),
                    ),
            );
        }
        pane.into_any_element()
    }
}
fn time(seconds: f64) -> String {
    let seconds = seconds.max(0.) as u64;
    format!("{}:{:02}", seconds / 60, seconds % 60)
}

impl Filespace {
    fn audio_visualization(&mut self, cx: &mut Context<Self>) -> AnyElement {
        use crate::ui::audio_visual::AudioView;
        let mode = self.core.cfg.inspector_audio_view;
        let mut choices = div().flex().flex_wrap().gap_2();
        for (value, command) in [
            (AudioView::None, CommandId::AudioViewNone),
            (AudioView::Waveform, CommandId::AudioViewWaveform),
            (AudioView::Spectrogram, CommandId::AudioViewSpectrogram),
        ] {
            choices = choices.child(
                div()
                    .id(value.label())
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .when(mode == value, |s| s.bg(color(self.core.theme.selection)))
                    .child(value.label())
                    .on_click(cx.listener(move |this, _, w, cx| this.command(command, w, cx))),
            );
        }
        let mut body = div().flex_1().min_h_0().flex().flex_col().justify_center();
        if mode == AudioView::None {
            body = body.child("Audio");
        } else {
            match self.preview.audio.result() {
                Some(Ok(texture)) => {
                    if let Some(image) = self.images.get(&texture.id()).cloned() {
                        let status = self
                            .preview
                            .player
                            .as_ref()
                            .map(|p| p.status())
                            .unwrap_or_default();
                        let fraction =
                            crate::ui::audio_visual::fraction(status.position, status.duration);
                        let plot_height =
                            (f32::from(self.preview.viewport.height) - 125.).clamp(64., 260.);
                        let view = cx.entity().downgrade();
                        let measure = canvas(
                            move |bounds, _, cx| {
                                let _ =
                                    view.update(cx, |this, _| this.preview.audio_bounds = bounds);
                            },
                            move |bounds, _, window, _| {
                                let _ = window.paint_image(
                                    bounds,
                                    Corners::default(),
                                    image.clone(),
                                    0,
                                    false,
                                );
                            },
                        )
                        .absolute()
                        .size_full();
                        if mode == AudioView::Spectrogram {
                            body = body.child(
                                div()
                                    .text_size(px(12.))
                                    .child("Frequency: low → high (bottom to top)"),
                            );
                        }
                        body = body.child(
                            div()
                                .id("audio-plot")
                                .relative()
                                .w_full()
                                .h(px(plot_height))
                                .flex_shrink_0()
                                .bg(rgb(0x141418))
                                .overflow_hidden()
                                .child(measure)
                                .child(
                                    div()
                                        .absolute()
                                        .left(relative(fraction.min(0.997)))
                                        .top_0()
                                        .bottom_0()
                                        .w(px(3.))
                                        .bg(rgb(0xffffff))
                                        .border_l_1()
                                        .border_color(rgb(0x000000)),
                                )
                                .on_mouse_down(
                                    MouseButton::Left,
                                    cx.listener(|this, event: &MouseDownEvent, _, cx| {
                                        let b = this.preview.audio_bounds;
                                        if b.size.width > px(0.) {
                                            this.preview.seek(f64::from(
                                                ((event.position.x - b.origin.x) / b.size.width)
                                                    .clamp(0., 1.),
                                            ));
                                        }
                                        cx.stop_propagation();
                                        cx.notify();
                                    }),
                                ),
                        );
                        body = body.child(
                            div()
                                .flex()
                                .justify_between()
                                .text_size(px(12.))
                                .child("0:00")
                                .child(time(status.duration)),
                        );
                    } else {
                        body = body.child("Preparing audio picture…");
                    }
                }
                Some(Err(error)) => body = body.child(error),
                None => body = body.child("Analyzing audio…"),
            }
        }
        div()
            .size_full()
            .p_3()
            .flex()
            .flex_col()
            .gap_3()
            .child(choices)
            .child(body)
            .into_any_element()
    }
}

/// Image coordinates are independent of decoded texture size, so 1:1 remains accurate.
fn image_geometry(preview: &Preview, bounds: Bounds<Pixels>, scale: f32) -> (egui::Rect, f32) {
    let view = egui::vec2(f32::from(bounds.size.width), f32::from(bounds.size.height));
    let fit = crate::ui::inspector::fit_zoom(preview.image_dims, view, scale);
    let zoom = if preview.fit { fit } else { preview.zoom };
    let display = preview.image_dims * (zoom / scale);
    let pan = if preview.fit {
        egui::Vec2::ZERO
    } else {
        preview.image_pan
    };
    let limit = ((display - view) * 0.5).max(egui::Vec2::ZERO);
    let pan = pan.clamp(-limit, limit);
    (
        egui::Rect::from_center_size(
            egui::pos2(f32::from(bounds.center().x), f32::from(bounds.center().y)) + pan,
            display,
        ),
        zoom,
    )
}
fn image_canvas(
    preview: &Preview,
    image: Arc<RenderImage>,
    window: &Window,
    cx: &mut Context<Filespace>,
) -> Stateful<Div> {
    let dims = preview.image_dims;
    let fit = preview.fit;
    let zoom = preview.zoom;
    let pan = preview.image_pan;
    let checker = preview.checker;
    let scale = window.scale_factor();
    let view = cx.entity().downgrade();
    let paint = canvas(
        move |bounds, _, cx| {
            let _ = view.update(cx, |this, _| this.preview.image_bounds = bounds);
        },
        move |bounds, _, window, _| {
            let view = egui::vec2(f32::from(bounds.size.width), f32::from(bounds.size.height));
            let zoom = if fit {
                crate::ui::inspector::fit_zoom(dims, view, scale)
            } else {
                zoom
            };
            let display = dims * (zoom / scale);
            let limit = ((display - view) * 0.5).max(egui::Vec2::ZERO);
            let pan = if fit {
                egui::Vec2::ZERO
            } else {
                pan.clamp(-limit, limit)
            };
            let image_bounds = Bounds::new(
                bounds.center() + point(px(pan.x - display.x / 2.), px(pan.y - display.y / 2.)),
                size(px(display.x), px(display.y)),
            );
            window.with_content_mask(Some(ContentMask { bounds }), |window| {
                if checker {
                    let shown = image_bounds.intersect(&bounds);
                    for y in 0..(f32::from(shown.size.height) / 12.).ceil() as usize {
                        for x in 0..(f32::from(shown.size.width) / 12.).ceil() as usize {
                            let cell = Bounds::new(
                                shown.origin + point(px(x as f32 * 12.), px(y as f32 * 12.)),
                                size(px(12.), px(12.)),
                            )
                            .intersect(&shown);
                            window.paint_quad(fill(
                                cell,
                                if (x + y) % 2 == 0 {
                                    rgb(0x454545)
                                } else {
                                    rgb(0x666666)
                                },
                            ));
                        }
                    }
                }
                let _ =
                    window.paint_image(image_bounds, Corners::default(), image.clone(), 0, false);
                if display.x > view.x + 1. || display.y > view.y + 1. {
                    let factor = (100. / display.x).min(75. / display.y);
                    let mini = Bounds::new(
                        bounds.bottom_right()
                            - point(px(display.x * factor + 8.), px(display.y * factor + 8.)),
                        size(px(display.x * factor), px(display.y * factor)),
                    );
                    window.paint_quad(fill(mini, rgb(0x222222)));
                    let _ = window.paint_image(mini, Corners::default(), image.clone(), 0, false);
                    let shown = image_bounds.intersect(&bounds);
                    let rect = Bounds::new(
                        mini.origin + (shown.origin - image_bounds.origin) * factor,
                        size(shown.size.width * factor, shown.size.height * factor),
                    );
                    window.paint_quad(outline(rect, rgb(0xffffff), BorderStyle::Solid));
                }
            });
        },
    )
    .size_full();
    div()
        .id("preview-image")
        .relative()
        .flex_1()
        .min_h_0()
        .overflow_hidden()
        .child(paint)
        .on_scroll_wheel(cx.listener(|this, event: &ScrollWheelEvent, window, cx| {
            let delta = f32::from(event.delta.pixel_delta(px(20.)).y);
            this.preview
                .zoom_image(delta, event.position, window.scale_factor());
            cx.stop_propagation();
            cx.notify();
        }))
        .on_mouse_down(
            MouseButton::Left,
            cx.listener(|this, event: &MouseDownEvent, window, cx| {
                let bounds = this.preview.image_bounds;
                let (display, _) = image_geometry(&this.preview, bounds, window.scale_factor());
                let factor = (100. / display.width()).min(75. / display.height());
                let mini = Bounds::new(
                    bounds.bottom_right()
                        - point(
                            px(display.width() * factor + 8.),
                            px(display.height() * factor + 8.),
                        ),
                    size(px(display.width() * factor), px(display.height() * factor)),
                );
                if (display.width() > f32::from(bounds.size.width) + 1.
                    || display.height() > f32::from(bounds.size.height) + 1.)
                    && mini.contains(&event.position)
                {
                    let local = event.position - mini.origin;
                    this.preview.image_pan = display.size() * 0.5
                        - egui::vec2(f32::from(local.x), f32::from(local.y)) / factor;
                    cx.stop_propagation();
                    cx.notify();
                    return;
                }
                if event.click_count == 2 {
                    this.preview.fit = !this.preview.fit;
                    this.preview.zoom = 1.;
                    this.preview.image_pan = egui::Vec2::ZERO;
                } else {
                    let (rect, _) = image_geometry(
                        &this.preview,
                        this.preview.image_bounds,
                        window.scale_factor(),
                    );
                    let center = this.preview.image_bounds.center();
                    this.preview.image_pan =
                        rect.center() - egui::pos2(f32::from(center.x), f32::from(center.y));
                    this.preview.pan = Some((
                        event.position,
                        point(px(this.preview.image_pan.x), px(this.preview.image_pan.y)),
                    ));
                }
                cx.stop_propagation();
                cx.notify();
            }),
        )
        .on_mouse_move(cx.listener(|this, event: &MouseMoveEvent, _, cx| {
            if event.pressed_button == Some(MouseButton::Left) {
                if let Some((start, offset)) = this.preview.pan {
                    let pan = offset + event.position - start;
                    this.preview.image_pan = egui::vec2(f32::from(pan.x), f32::from(pan.y));
                    cx.notify();
                }
            } else {
                this.preview.pan = None;
            }
        }))
        .on_mouse_up(
            MouseButton::Left,
            cx.listener(|this, _, _, _| this.preview.pan = None),
        )
}

#[cfg(test)]
mod image_tests {
    use super::{Preview, image_geometry};
    use gpui::{Bounds, point, px, size};
    #[test]
    fn image_fit_actual_size_and_pan_respect_original_pixels() {
        let mut preview = Preview::default();
        preview.image_dims = egui::vec2(4000., 2000.);
        let bounds = Bounds::new(point(px(20.), px(30.)), size(px(400.), px(300.)));
        let (fit, zoom) = image_geometry(&preview, bounds, 2.);
        assert_eq!(zoom, 0.2);
        assert_eq!(fit.size(), egui::vec2(400., 200.));
        assert_eq!(fit.center(), egui::pos2(220., 180.));
        preview.fit = false;
        preview.zoom = 1.;
        preview.image_pan = egui::vec2(9999., -9999.);
        let (actual, _) = image_geometry(&preview, bounds, 2.);
        assert_eq!(actual.size(), egui::vec2(2000., 1000.));
        assert_eq!(actual.left(), 20.);
        assert_eq!(actual.bottom(), 330.);
    }
}
