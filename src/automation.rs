//! Developer automation for visual checks (no effect unless the env vars are set):
//!
//! - `COCKPIT_COMMANDS="ViewGrid,ToggleInspector"` runs command ids (comma separated) once the
//!   first listing has loaded; `wait:N` pauses N frames between steps, `select:NAME` puts
//!   the cursor on an item of the focused tab, `filter:TEXT` types into the filter box.
//! - `COCKPIT_SCREENSHOT=/tmp/shot.png` saves a screenshot of the window after the commands
//!   ran and the UI settled; `COCKPIT_EXIT=1` quits afterwards.

use crate::commands::CommandId;

pub struct Automation {
    steps: Vec<Step>,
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
