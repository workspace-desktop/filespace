//! Developer automation for visual checks (no effect unless the env vars are set):
//!
//! - `FILESPACE_COMMANDS="ViewGrid,ToggleInspector"` runs command ids (comma separated) once the
//!   first listing has loaded; `wait:N` pauses N frames between steps, `select:NAME` puts
//!   the cursor on an item of the focused tab, `filter:TEXT` types into the filter box,
//!   `click:X:Y` / `rclick:X:Y` / `dclick:X:Y` / `move:X:Y` / `drag:X1:Y1:X2:Y2` inject
//!   pointer input (in points),
//!   `key:NAME` / `key:ctrl+shift+NAME` inject a key press, `text:STR` injects typed text.
//!   After `ToggleInspectorTrim`, use `trim_range:START:END` (seconds), `trim_exact`,
//!   `trim_replace` and `trim_save` to operate the editor independently of window size.
//!   `capture:PATH` saves an intermediate PNG before continuing the sequence.
//! - `FILESPACE_SCREENSHOT=/tmp/shot.png` saves a screenshot of the window after the commands
//!   ran and the UI settled; `FILESPACE_EXIT=1` quits afterwards.

use crate::commands::CommandId;

pub struct Automation {
    steps: Vec<Step>,
    /// Raw input events to inject on upcoming frames (one batch per frame).
    raw: std::collections::VecDeque<Vec<egui::Event>>,
    screenshot: Option<std::path::PathBuf>,
    intermediate: Option<std::path::PathBuf>,
    exit: bool,
    frame: u64,
    wait_until: u64,
    wall_wait: Option<std::time::Instant>,
    requested: bool,
    pub done: bool,
}

enum Step {
    Do(AutoAction),
    Wait(u64),
    WaitMs(u64),
    Input(Vec<Vec<egui::Event>>),
    Capture(std::path::PathBuf),
}

pub enum TrimStep {
    Range(f64, f64),
    Exact,
    Replace,
    Options(bool),
    Zoom(f64),
    Save,
}

pub enum AutoAction {
    Trim(TrimStep),
    Run(CommandId),
    Select(String),
    Filter(String),
    OpenDir(std::path::PathBuf),
    Report(std::path::PathBuf),
    Play(bool),
}

impl Automation {
    pub fn from_env() -> Option<Automation> {
        let cmds = std::env::var("FILESPACE_COMMANDS").ok();
        let shot = std::env::var("FILESPACE_SCREENSHOT").ok();
        if cmds.is_none() && shot.is_none() {
            return None;
        }
        let mut steps = Vec::new();
        for part in command_steps() {
            let part = part.trim();
            if part.is_empty() {
                continue;
            }
            if let Some(n) = part.strip_prefix("wait_ms:") {
                steps.push(Step::WaitMs(n.parse().expect("wait_ms must be an integer")));
            } else if let Some(path) = part.strip_prefix("open_dir:") {
                steps.push(Step::Do(AutoAction::OpenDir(path.into())));
                steps.push(Step::Wait(3));
            } else if let Some(path) = part.strip_prefix("capture:") {
                steps.push(Step::Capture(path.into()));
            } else if let Some(path) = part.strip_prefix("report:") {
                steps.push(Step::Do(AutoAction::Report(path.into())));
            } else if let Some(range) = part.strip_prefix("trim_range:") {
                let (a, b) = range.split_once(':').expect("trim_range:START:END");
                steps.push(Step::Do(AutoAction::Trim(TrimStep::Range(
                    a.parse().expect("start seconds"),
                    b.parse().expect("end seconds"),
                ))));
            } else if let Some(z) = part.strip_prefix("trim_zoom:") {
                steps.push(Step::Do(AutoAction::Trim(TrimStep::Zoom(
                    z.parse().expect("trim_zoom factor"),
                ))));
            } else if let Some(step) = match part {
                "trim_exact" => Some(TrimStep::Exact),
                "trim_replace" => Some(TrimStep::Replace),
                "trim_options" => Some(TrimStep::Options(true)),
                "trim_options_close" => Some(TrimStep::Options(false)),
                "trim_save" => Some(TrimStep::Save),
                _ => None,
            } {
                steps.push(Step::Do(AutoAction::Trim(step)));
            } else if part == "play" || part == "pause" {
                steps.push(Step::Do(AutoAction::Play(part == "play")));
            } else if let Some(n) = part.strip_prefix("wait:") {
                steps.push(Step::Wait(n.parse().unwrap_or(10)));
            } else if let Some(n) = part.strip_prefix("select:") {
                steps.push(Step::Do(AutoAction::Select(n.to_string())));
                steps.push(Step::Wait(3));
            } else if let Some(batches) = parse_input(part) {
                steps.push(Step::Input(batches));
                steps.push(Step::Wait(4));
            } else if let Some(n) = part.strip_prefix("filter:") {
                steps.push(Step::Do(AutoAction::Filter(n.to_string())));
                steps.push(Step::Wait(3));
            } else {
                match serde_json::from_str::<CommandId>(&format!("\"{part}\"")) {
                    Ok(id) => {
                        steps.push(Step::Do(AutoAction::Run(id)));
                        steps.push(Step::Wait(3));
                    }
                    Err(_) => eprintln!("filespace: unknown command in FILESPACE_COMMANDS: {part}"),
                }
            }
        }
        Some(Automation {
            steps,
            raw: Default::default(),
            screenshot: shot.map(Into::into),
            intermediate: None,
            exit: std::env::var("FILESPACE_EXIT").is_ok_and(|v| v == "1"),
            frame: 0,
            wait_until: 20,
            wall_wait: None,
            requested: false,
            done: false,
        })
    }

    /// Called once per frame; returns commands to run now. `ready` = initial listings loaded.
    pub fn tick(&mut self, ctx: &egui::Context, ready: bool) -> Vec<AutoAction> {
        if self.done {
            return Vec::new();
        }
        if let Some(deadline) = self.wall_wait {
            if std::time::Instant::now() < deadline {
                ctx.request_repaint_after(std::time::Duration::from_millis(40));
                return Vec::new();
            }
            self.wall_wait = None;
        }
        self.frame += 1;
        ctx.request_repaint();
        let mut out = Vec::new();
        if self.intermediate.is_some() || !ready || self.frame < self.wait_until {
            self.check_screenshot(ctx);
            return out;
        }
        while !self.steps.is_empty() {
            match self.steps.remove(0) {
                Step::Do(a) => out.push(a),
                Step::Capture(path) => {
                    self.intermediate = Some(path);
                    ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
                    return out;
                }
                Step::Input(batches) => self.raw.extend(batches),
                Step::WaitMs(n) => {
                    self.wall_wait =
                        Some(std::time::Instant::now() + std::time::Duration::from_millis(n));
                    return out;
                }
                Step::Wait(n) => {
                    self.wait_until = self.frame + n;
                    return out;
                }
            }
        }
        if self.screenshot.is_some() && !self.requested {
            self.requested = true;
            ctx.send_viewport_cmd(egui::ViewportCommand::Screenshot(Default::default()));
        } else if self.screenshot.is_none() {
            self.finish(ctx);
        }
        self.check_screenshot(ctx);
        out
    }

    /// Feed queued synthetic events into this frame's raw input.
    pub fn inject(&mut self, raw: &mut egui::RawInput) {
        if let Some(batch) = self.raw.pop_front() {
            raw.events.extend(batch);
        }
    }

    fn check_screenshot(&mut self, ctx: &egui::Context) {
        let Some(path) = self.intermediate.as_ref().or(self.screenshot.as_ref()) else {
            return;
        };
        let image = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = image {
            let [w, h] = img.size;
            let bytes: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
            match image::RgbaImage::from_raw(w as u32, h as u32, bytes).map(|b| b.save(path)) {
                Some(Ok(())) => eprintln!("filespace: screenshot saved to {}", path.display()),
                Some(Err(e)) => eprintln!("filespace: screenshot failed: {e}"),
                None => eprintln!("filespace: screenshot buffer size mismatch"),
            }
            if self.intermediate.take().is_none() {
                self.finish(ctx);
            }
        }
    }

    fn finish(&mut self, ctx: &egui::Context) {
        self.done = true;
        if self.exit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

/// JSON avoids interpreting commas in real filenames as command separators.
pub fn command_steps() -> Vec<String> {
    if let Ok(value) = std::env::var("FILESPACE_COMMANDS_JSON") {
        serde_json::from_str(&value).expect("FILESPACE_COMMANDS_JSON must be a string array")
    } else {
        std::env::var("FILESPACE_COMMANDS")
            .unwrap_or_default()
            .split(',')
            .map(str::to_owned)
            .collect()
    }
}

fn parse_input(step: &str) -> Option<Vec<Vec<egui::Event>>> {
    let (kind, rest) = step.split_once(':')?;
    let point = |r: &str| -> Option<egui::Pos2> {
        let (x, y) = r.split_once(':')?;
        Some(egui::pos2(x.trim().parse().ok()?, y.trim().parse().ok()?))
    };
    let button = |pos, button, pressed| egui::Event::PointerButton {
        pos,
        button,
        pressed,
        modifiers: Default::default(),
    };
    match kind {
        "move" => Some(vec![vec![egui::Event::PointerMoved(point(rest)?)]]),
        "click" | "rclick" | "dclick" => {
            let pos = point(rest)?;
            let b = if kind == "rclick" {
                egui::PointerButton::Secondary
            } else {
                egui::PointerButton::Primary
            };
            let mut v = vec![
                vec![egui::Event::PointerMoved(pos)],
                vec![button(pos, b, true)],
                vec![button(pos, b, false)],
            ];
            if kind == "dclick" {
                v.push(vec![button(pos, b, true)]);
                v.push(vec![button(pos, b, false)]);
            }
            Some(v)
        }
        "drag" => {
            // drag:X1:Y1:X2:Y2 — press, move in steps, release
            let v: Vec<f32> = rest
                .split(':')
                .filter_map(|n| n.trim().parse().ok())
                .collect();
            if v.len() != 4 {
                return None;
            }
            let (a, b) = (egui::pos2(v[0], v[1]), egui::pos2(v[2], v[3]));
            let mut out = vec![
                vec![egui::Event::PointerMoved(a)],
                vec![button(a, egui::PointerButton::Primary, true)],
            ];
            for i in 1..=12 {
                out.push(vec![egui::Event::PointerMoved(a.lerp(b, i as f32 / 12.0))]);
            }
            out.push(vec![egui::Event::PointerMoved(b)]);
            out.push(vec![button(b, egui::PointerButton::Primary, false)]);
            Some(out)
        }
        "scroll_at" => {
            let (xy, delta) = rest.rsplit_once(':')?;
            Some(vec![vec![
                egui::Event::PointerMoved(point(xy)?),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0., delta.parse().ok()?),
                    modifiers: Default::default(),
                    phase: egui::TouchPhase::Move,
                },
            ]])
        }
        "scroll" => {
            let delta = rest.parse::<f32>().ok()?;
            Some(vec![vec![
                egui::Event::PointerMoved(egui::pos2(500., 350.)),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: egui::vec2(0., delta),
                    modifiers: Default::default(),
                    phase: egui::TouchPhase::Move,
                },
            ]])
        }
        "text" => Some(vec![vec![egui::Event::Text(rest.to_string())]]),
        "key" => {
            let mut mods = egui::Modifiers::default();
            let mut name = "";
            for part in rest.split('+') {
                match part.to_ascii_lowercase().as_str() {
                    "ctrl" => {
                        mods.ctrl = true;
                        mods.command = true;
                    }
                    "shift" => mods.shift = true,
                    "alt" => mods.alt = true,
                    _ => name = part,
                }
            }
            let key = egui::Key::from_name(name)?;
            let ev = |pressed| egui::Event::Key {
                key,
                physical_key: None,
                pressed,
                repeat: false,
                modifiers: mods,
            };
            Some(vec![vec![ev(true)], vec![ev(false)]])
        }
        _ => None,
    }
}

#[cfg(test)]
mod idle_tests {
    use super::*;
    #[test]
    fn finished_driver_does_not_keep_the_window_repainting() {
        let ctx = egui::Context::default();
        let mut driver = Automation {
            steps: Vec::new(),
            raw: Default::default(),
            screenshot: None,
            intermediate: None,
            exit: false,
            frame: 0,
            wait_until: 0,
            wall_wait: None,
            requested: false,
            done: true,
        };
        let baseline = egui::Context::default();
        for _ in 0..5 {
            let mut output = baseline.run_ui(Default::default(), |_| {});
            output.textures_delta.clear();
            let mut output = ctx.run_ui(Default::default(), |ui| {
                assert!(driver.tick(ui.ctx(), true).is_empty());
            });
            output.textures_delta.clear();
        }
        assert_eq!(
            ctx.repaint_causes().len(),
            baseline.repaint_causes().len(),
            "completed automation must not add repaint requests"
        );
    }
}
