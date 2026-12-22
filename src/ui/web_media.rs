//! Web media in the Inspector: what is open, what the user allowed, and the card that asks
//! before anything connects. The Inspector draws the content itself with its usual views.
use crate::commands::Action;
use crate::config::Config;
use crate::fs::web::{self, Address, Fetched, WebAccess};
use crate::ui::{Shared, Theme};
use egui::{Rect, RichText, vec2};
use egui_phosphor::regular as ph;
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

type Answer = Result<Fetched, String>;

/// The web address shown in the Inspector.
pub struct Item {
    pub address: Address,
    pub step: Step,
}

pub enum Step {
    /// Not connected: waiting for the user.
    Ask,
    Loading {
        answer: Arc<Mutex<Option<Answer>>>,
        cancel: Arc<AtomicBool>,
    },
    Ready(Answer),
}

impl Item {
    fn connect(&mut self, ctx: &egui::Context) {
        let answer = Arc::new(Mutex::new(None));
        let cancel = Arc::new(AtomicBool::new(false));
        let (address, out, stop, ctx) = (
            self.address.clone(),
            answer.clone(),
            cancel.clone(),
            ctx.clone(),
        );
        let started = std::thread::Builder::new()
            .name("web-fetch".into())
            .spawn(move || {
                let result = web::fetch(&address, &stop);
                *out.lock().unwrap_or_else(|e| e.into_inner()) = Some(result);
                crate::ui::wake::request(&ctx);
            });
        self.step = match started {
            Ok(_) => Step::Loading { answer, cancel },
            Err(e) => Step::Ready(Err(format!("Could not connect: {e}"))),
        };
    }

    fn poll(&mut self) {
        if let Step::Loading { answer, .. } = &self.step {
            let done = answer.lock().unwrap_or_else(|e| e.into_inner()).take();
            if let Some(result) = done {
                self.step = Step::Ready(result);
            }
        }
    }
}

impl Drop for Item {
    fn drop(&mut self) {
        if let Step::Loading { cancel, .. } = &self.step {
            cancel.store(true, Ordering::Relaxed);
        }
    }
}

#[derive(Default)]
pub struct WebState {
    pub item: Option<Item>,
    /// Playlist files the user connected in this session, with the hosts named at the time.
    allowed: HashSet<(PathBuf, Vec<String>)>,
    never_ask: bool,
    /// Tooltip of the toolbar's globe while what is shown comes from the web.
    pub online: Option<String>,
}

impl WebState {
    pub fn open(&mut self, address: Address) {
        self.never_ask = false;
        self.item = Some(Item {
            address,
            step: Step::Ask,
        });
    }

    /// Move the open address along. Returns the downloaded file once there is one.
    pub fn advance(&mut self, ctx: &egui::Context, cfg: &Config) -> Option<&Path> {
        let item = self.item.as_mut()?;
        if matches!(item.step, Step::Ask) && cfg.web_access == WebAccess::Allow {
            item.connect(ctx);
        }
        item.poll();
        match &item.step {
            Step::Ready(Ok(Fetched::File { path, .. })) => Some(path),
            _ => None,
        }
    }

    pub fn connect(&mut self, ctx: &egui::Context) {
        if let Some(item) = &mut self.item {
            item.connect(ctx);
        }
    }

    /// Whether a playlist file may connect to the hosts it names.
    pub fn allows(&self, path: &Path, hosts: &[String], cfg: &Config) -> bool {
        match cfg.web_access {
            WebAccess::Allow => true,
            WebAccess::Off => false,
            WebAccess::Ask => self.allowed.contains(&(path.to_path_buf(), hosts.to_vec())),
        }
    }

    pub fn allow(&mut self, path: &Path, hosts: &[String]) {
        self.allowed.insert((path.to_path_buf(), hosts.to_vec()));
    }

    /// The card shown instead of web media until the user decides.
    pub fn ask(
        &mut self,
        ui: &mut egui::Ui,
        sh: &mut Shared,
        rect: Rect,
        hosts: &[String],
        address: Option<&Address>,
    ) -> Option<Choice> {
        let off = sh.cfg.web_access == WebAccess::Off;
        let place = place(hosts);
        let (title, text) = if off {
            (
                "Web media is turned off".to_owned(),
                "Change “Media from the web” in Options to open this.".to_owned(),
            )
        } else {
            (
                format!("Connect to {place}?"),
                format!(
                    "This comes from the web, not from your computer. {} will see your IP address.",
                    if hosts.len() > 1 {
                        "The servers"
                    } else {
                        "The server"
                    }
                ),
            )
        };
        let mut choice = None;
        let accent = sh.theme.accent;
        card(ui, sh.theme, rect, &title, &text, |ui| {
            if let Some(address) = address {
                ui.add(egui::Label::new(RichText::new(address.as_str()).small().weak()).truncate())
                    .on_hover_text(address.as_str());
            }
            if !off {
                ui.checkbox(&mut self.never_ask, "Never ask again")
                    .on_hover_text(
                        "Connect at once from now on, also when you select a playlist that streams from the web. You can change this in Options.",
                    );
                ui.add_space(4.0);
                if ui
                    .add(super::dialogs::accent_button(
                        "Connect",
                        accent,
                        egui::Color32::WHITE,
                    ))
                    .clicked()
                {
                    choice = Some(Choice::Connect);
                }
            }
            // A playlist file has nothing to cancel: selecting another file leaves it.
            if address.is_some()
                && ui
                    .add(
                        egui::Button::new(if off { "Close" } else { "Cancel" })
                            .min_size(vec2(84.0, 26.0)),
                    )
                    .clicked()
            {
                choice = Some(Choice::Close);
            }
        });
        if choice == Some(Choice::Connect) && std::mem::take(&mut self.never_ask) {
            sh.act(Action::SetWebAccess(WebAccess::Allow));
        }
        choice
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Choice {
    Connect,
    Close,
}

/// "example.com", "a and b", or "a and 3 others".
pub fn place(hosts: &[String]) -> String {
    match hosts {
        [] => "the web".into(),
        [one] => one.clone(),
        [one, two] => format!("{one} and {two}"),
        [first, rest @ ..] => format!("{first} and {} others", rest.len()),
    }
}

pub fn online_tip(hosts: &[String]) -> String {
    format!("You're connected to the web to view this\n{}", place(hosts))
}

/// A centered globe, a title, a sentence and controls below each other.
pub fn card(
    ui: &mut egui::Ui,
    theme: &Theme,
    rect: Rect,
    title: &str,
    text: &str,
    controls: impl FnOnce(&mut egui::Ui),
) {
    let width = (rect.width() - 32.0).clamp(40.0, 340.0);
    // Centered from the height of the last frame; the first one is laid out invisibly.
    let id = ui.id().with("web-card");
    let height: Option<f32> = ui.data(|d| d.get_temp(id));
    let top = (rect.center().y - height.unwrap_or(200.0) / 2.0).max(rect.top() + 8.0);
    let area = Rect::from_min_size(
        egui::pos2(rect.center().x - width / 2.0, top),
        vec2(width, (rect.bottom() - top).max(1.0)),
    );
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("web-card")
            .max_rect(area)
            .layout(egui::Layout::top_down(egui::Align::Center)),
    );
    if height.is_none() {
        child.set_invisible();
        ui.ctx().request_repaint();
    }
    child.spacing_mut().item_spacing.y = 8.0;
    child.label(RichText::new(ph::GLOBE).size(34.0).color(theme.accent));
    child.label(RichText::new(title).size(16.0).color(theme.text));
    child.label(RichText::new(text).color(theme.text_dim));
    controls(&mut child);
    let used = child.min_rect().height();
    if height != Some(used) {
        ui.data_mut(|d| d.insert_temp(id, used));
        ui.ctx().request_repaint();
    }
}
