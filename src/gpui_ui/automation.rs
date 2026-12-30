//! Deterministic command-level smoke checks, using the same environment protocol as egui.
use super::*;
#[derive(Default)]
pub(super) struct Automation {
    steps: std::collections::VecDeque<String>,
    next: Option<std::time::Instant>,
    finished: bool,
}
impl Automation {
    pub fn from_env() -> Self {
        Self {
            steps: crate::automation::command_steps()
                .into_iter()
                .filter(|s| !s.is_empty())
                .collect(),
            next: Some(std::time::Instant::now() + Duration::from_millis(250)),
            ..Default::default()
        }
    }
    pub fn pending(&self) -> bool {
        !self.finished && !self.steps.is_empty()
    }
}
impl Filespace {
    pub(super) fn automate(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.automation.finished {
            return;
        }
        if !matches!(
            self.core.ws.tab().listing.state,
            crate::model::ScanState::Done
        ) {
            return;
        }
        if self
            .automation
            .next
            .is_some_and(|t| t > std::time::Instant::now())
        {
            return;
        }
        let Some(step) = self.automation.steps.pop_front() else {
            self.automation.finished = true;
            return;
        };
        self.automation.next = Some(std::time::Instant::now() + Duration::from_millis(80));
        if let Some(n) = step.strip_prefix("wait_ms:") {
            self.automation.next =
                Some(std::time::Instant::now() + Duration::from_millis(n.parse().unwrap()));
        } else if let Some(path) = step.strip_prefix("open_dir:") {
            self.action(
                Action::Navigate {
                    tab: Some(self.core.ws.tab().id),
                    path: path.into(),
                    dest: Destination::CurrentTab,
                },
                window,
                cx,
            );
        } else if let Some(n) = step.strip_prefix("wait:") {
            self.automation.next = Some(
                std::time::Instant::now()
                    + Duration::from_millis(n.parse::<u64>().unwrap_or(1) * 40),
            );
        } else if let Some(name) = step.strip_prefix("select:") {
            let tab = self.core.ws.tab_mut();
            let path = tab
                .visible_paths()
                .find(|p| p.file_name().is_some_and(|n| n == name))
                .cloned();
            if let Some(path) = path {
                tab.selection.clear();
                tab.selection.insert(path.clone());
                tab.cursor = Some(path);
            }
        } else if let Some(text) = step.strip_prefix("filter:") {
            self.core.ws.tab_mut().query.text = text.into();
            self.core.ws.tab_mut().visible_dirty = true;
        } else if let Some(key) = step.strip_prefix("key:") {
            if let Ok(key) = Keystroke::parse(&key.replace('+', "-").to_lowercase()) {
                window.defer(cx, move |w, cx| {
                    w.dispatch_keystroke(key, cx);
                });
            }
        } else if let Some(text) = step.strip_prefix("text:") {
            for ch in text.chars().rev() {
                self.automation.steps.push_front(format!("char:{ch}"));
            }
        } else if let Some(text) = step.strip_prefix("char:") {
            let text = text.to_owned();
            window.defer(cx, move |w, cx| {
                w.dispatch_keystroke(
                    Keystroke {
                        modifiers: Modifiers::default(),
                        key: text.clone(),
                        key_char: Some(text),
                    },
                    cx,
                );
            });
        } else if let Some(fraction) = step.strip_prefix("seek:") {
            if let Ok(fraction) = fraction.parse::<f64>() {
                self.preview.seek(fraction.clamp(0., 1.));
            }
        } else if let Some(delta) = step.strip_prefix("scroll:") {
            if let Ok(delta) = delta.parse::<f32>() {
                self.wheel_scroll(self.core.ws.focused, point(px(0.), px(delta)), true, cx);
            }
        } else if let Some(delta) = step.strip_prefix("image-wheel:") {
            let delta: f32 = delta.parse().unwrap();
            self.preview
                .zoom_image(delta, self.preview.image_center(), window.scale_factor());
            cx.notify();
        } else if let Some(dimensions) = step.strip_prefix("resize:") {
            if let Some((w, h)) = dimensions.split_once('x') {
                window.resize(size(px(w.parse().unwrap()), px(h.parse().unwrap())));
            }
        } else if step == "play" {
            if std::env::var_os("FILESPACE_BENCHMARK").is_some() {
                self.preview.volume(0.);
            }
            self.preview.set_playing(true);
        } else if step == "pause" {
            self.preview.set_playing(false);
        } else if let Some(path) = step.strip_prefix("report:") {
            let tab = self.core.ws.tab();
            let report = serde_json::json!({"content_bytes": crate::ui::diagnostics::content_bytes(&self.core.ws, &self.bridge) + self.preview.content_bytes(), "frontend":"gpui", "image":self.preview.image_report(), "sidebar_width":self.core.cfg.sidebar_width,"inspector_size":self.core.cfg.inspector_size,"panel_widths":self.panel_bounds.values().map(|b|f32::from(b.size.width)).collect::<Vec<_>>(),"viewport":[f32::from(window.viewport_size().width),f32::from(window.viewport_size().height)],"location":tab.location,"visible":tab.visible.order.len(),"filter":tab.query.text,"selection":tab.targets(),"panels":self.core.ws.panels.len(),"tabs":self.core.ws.all_tabs().count(),"tree_rows":tab.tree_rows.len(),"cursor":tab.cursor,"jobs":self.core.ops.jobs().iter().map(|j|format!("{:?}",j.state)).collect::<Vec<_>>(),"inspector":self.core.cfg.show_inspector,"playback":self.preview.report(), "audio_visual":self.preview.audio_report(), "audio_view":self.core.cfg.inspector_audio_view, "column_paths":crate::ui::views::columns::frames(tab).iter().map(|c|c.path.clone()).collect::<Vec<_>>(), "preview_entries":tab.column_preview.as_ref().map(|c|c.entries.len()), "diagnostics":self.core.cfg.show_diagnostics, "render_fps":self.core.diagnostics.fps});
            if let Err(error) = std::fs::write(path, serde_json::to_vec_pretty(&report).unwrap()) {
                eprintln!("Smoke report failed: {error}");
            }
        } else if let Ok(command) =
            serde_json::from_value::<CommandId>(serde_json::Value::String(step.clone()))
        {
            self.command(command, window, cx);
        } else {
            eprintln!("Unsupported GPUI smoke step: {step}");
        }
        self.dirty.store(true, Ordering::Relaxed);
        cx.notify();
    }
}
