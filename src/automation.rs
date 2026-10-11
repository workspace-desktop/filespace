//! Developer automation for visual checks (no effect unless the env vars are set):
//!
//! - `COCKPIT_COMMANDS="ViewGrid,ToggleInspector"` runs command ids (comma separated) once the
//!   first listing has loaded; `wait:N` pauses N frames between steps, `select:NAME` puts
//!   the cursor on an item of the focused tab, `filter:TEXT` types into the filter box,
//!   `click:X:Y` / `rclick:X:Y` / `dclick:X:Y` / `move:X:Y` / `drag:X1:Y1:X2:Y2` inject
//!   pointer input (in points),
//!   `key:NAME` / `key:ctrl+shift+NAME` inject a key press, `text:STR` injects typed text.
//! - `COCKPIT_SCREENSHOT=/tmp/shot.png` saves a screenshot of the window after the commands
//!   ran and the UI settled; `COCKPIT_EXIT=1` quits afterwards.

use crate::commands::CommandId;

pub struct Automation {
    steps: Vec<Step>,
    /// Raw input events to inject on upcoming frames (one batch per frame).
    raw: std::collections::VecDeque<Vec<egui::Event>>,
    screenshot: Option<std::path::PathBuf>,
    exit: bool,
    frame: u64,
    wait_until: u64,
    requested: bool,
    pub done: bool,
}

enum Step {
    Do(AutoAction),
    Wait(u64),
    Input(Vec<Vec<egui::Event>>),
}

pub enum AutoAction {
    Run(CommandId),
    Select(String),
    Filter(String),
}

impl Automation {
    pub fn from_env() -> Option<Automation> {
        let cmds = std::env::var("COCKPIT_COMMANDS").ok();
        let shot = std::env::var("COCKPIT_SCREENSHOT").ok();
        if cmds.is_none() && shot.is_none() {
            return None;
        }
        let mut steps = Vec::new();
        for part in cmds.unwrap_or_default().split(',').map(str::trim).filter(|s| !s.is_empty()) {
            if let Some(n) = part.strip_prefix("wait:") {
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
                    Err(_) => eprintln!("cockpit: unknown command in COCKPIT_COMMANDS: {part}"),
                }
            }
        }
        Some(Automation {
            steps,
            raw: Default::default(),
            screenshot: shot.map(Into::into),
            exit: std::env::var("COCKPIT_EXIT").is_ok_and(|v| v == "1"),
            frame: 0,
            wait_until: 20,
            requested: false,
            done: false,
        })
    }

    /// Called once per frame; returns commands to run now. `ready` = initial listings loaded.
    pub fn tick(&mut self, ctx: &egui::Context, ready: bool) -> Vec<AutoAction> {
        self.frame += 1;
        ctx.request_repaint();
        let mut out = Vec::new();
        if self.done || !ready || self.frame < self.wait_until {
            self.check_screenshot(ctx);
            return out;
        }
        while !self.steps.is_empty() {
            match self.steps.remove(0) {
                Step::Do(a) => out.push(a),
                Step::Input(batches) => self.raw.extend(batches),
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
        let Some(path) = self.screenshot.clone() else { return };
        let image = ctx.input(|i| {
            i.raw.events.iter().find_map(|e| match e {
                egui::Event::Screenshot { image, .. } => Some(image.clone()),
                _ => None,
            })
        });
        if let Some(img) = image {
            let [w, h] = img.size;
            let bytes: Vec<u8> = img.pixels.iter().flat_map(|c| c.to_array()).collect();
            match image::RgbaImage::from_raw(w as u32, h as u32, bytes).map(|b| b.save(&path)) {
                Some(Ok(())) => eprintln!("cockpit: screenshot saved to {}", path.display()),
                Some(Err(e)) => eprintln!("cockpit: screenshot failed: {e}"),
                None => eprintln!("cockpit: screenshot buffer size mismatch"),
            }
            self.finish(ctx);
        }
    }

    fn finish(&mut self, ctx: &egui::Context) {
        self.done = true;
        if self.exit {
            ctx.send_viewport_cmd(egui::ViewportCommand::Close);
        }
    }
}

fn parse_input(step: &str) -> Option<Vec<Vec<egui::Event>>> {
    let (kind, rest) = step.split_once(':')?;
    let point = |r: &str| -> Option<egui::Pos2> {
        let (x, y) = r.split_once(':')?;
        Some(egui::pos2(x.trim().parse().ok()?, y.trim().parse().ok()?))
    };
    let button = |pos, button, pressed| egui::Event::PointerButton { pos, button, pressed, modifiers: Default::default() };
    match kind {
        "move" => Some(vec![vec![egui::Event::PointerMoved(point(rest)?)]]),
        "click" | "rclick" | "dclick" => {
            let pos = point(rest)?;
            let b = if kind == "rclick" { egui::PointerButton::Secondary } else { egui::PointerButton::Primary };
            let mut v = vec![vec![egui::Event::PointerMoved(pos)], vec![button(pos, b, true)], vec![button(pos, b, false)]];
            if kind == "dclick" {
                v.push(vec![button(pos, b, true)]);
                v.push(vec![button(pos, b, false)]);
            }
            Some(v)
        }
        "drag" => {
            // drag:X1:Y1:X2:Y2 — press, move in steps, release
            let v: Vec<f32> = rest.split(':').filter_map(|n| n.trim().parse().ok()).collect();
            if v.len() != 4 {
                return None;
            }
            let (a, b) = (egui::pos2(v[0], v[1]), egui::pos2(v[2], v[3]));
            let mut out = vec![vec![egui::Event::PointerMoved(a)], vec![button(a, egui::PointerButton::Primary, true)]];
            for i in 1..=12 {
                out.push(vec![egui::Event::PointerMoved(a.lerp(b, i as f32 / 12.0))]);
            }
            out.push(vec![egui::Event::PointerMoved(b)]);
            out.push(vec![button(b, egui::PointerButton::Primary, false)]);
            Some(out)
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
            let ev = |pressed| egui::Event::Key { key, physical_key: None, pressed, repeat: false, modifiers: mods };
            Some(vec![vec![ev(true)], vec![ev(false)]])
        }
        _ => None,
    }
}
