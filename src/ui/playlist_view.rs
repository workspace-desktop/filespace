//! The songs or channels of a playlist in the Inspector, and which of them plays.
use crate::fs::playlist::{self, Entry, List, Playlist, Source};
use crate::fs::web::Address;
use crate::ui::Theme;
use egui::{Sense, TextStyle, TextWrapMode, WidgetText, pos2, vec2};
use egui_phosphor::regular as ph;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

/// Lists longer than this can be searched.
const SEARCH_FROM: usize = 12;

pub struct ListView {
    list: Arc<List>,
    chosen: Option<usize>,
    /// The hosts of the chosen entry if it is a stream in a file of its own, once that is read.
    stream: Option<Arc<OnceLock<Vec<String>>>>,
    /// An entry was chosen and [`Self::chosen`] has not been acted on.
    pub pressed: bool,
    /// The last entry that played had a picture, so the next one probably has, too.
    pub picture: bool,
    filter: String,
    /// The entries that match the filter, or none while there is no filter.
    found: Option<Vec<u32>>,
}

impl ListView {
    /// A single entry needs no choice. Of a list the user connected to, the first one plays.
    pub fn new(ctx: &egui::Context, list: Arc<List>, play: bool) -> Self {
        let texts = list
            .entries
            .iter()
            .flat_map(|e| [Some(&*e.title), e.group.as_deref()]);
        crate::ui::ensure_fonts_for_iter(ctx, texts.flatten());
        let first = play || list.entries.len() == 1;
        let first = first.then(|| playable(&list, 0)).flatten();
        let mut view = Self {
            list,
            chosen: None,
            stream: None,
            pressed: false,
            picture: false,
            filter: String::new(),
            found: None,
        };
        if let Some(first) = first {
            view.choose(ctx, first);
        }
        view
    }

    fn choose(&mut self, ctx: &egui::Context, at: usize) {
        self.chosen = Some(at);
        self.stream = match &self.list.entries[at].source {
            Source::File(path) if playlist::is_playlist_name(path) => Some(read_hosts(ctx, path)),
            _ => None,
        };
    }

    pub fn is_for(&self, list: &Arc<List>) -> bool {
        Arc::ptr_eq(&self.list, list)
    }

    /// The path or address that plays, and the hosts it connects to if it is on the web.
    pub fn chosen(&self) -> Option<(PathBuf, Vec<String>)> {
        match &self.list.entries[self.chosen?].source {
            Source::File(path) => {
                let hosts = match &self.stream {
                    Some(hosts) => hosts.get()?.clone(),
                    None => Vec::new(),
                };
                Some((path.to_path_buf(), hosts))
            }
            Source::Web(address) => {
                Some(((&**address).into(), vec![Address::parse(address)?.host()]))
            }
            Source::Unknown => None,
        }
    }

    pub fn title(&self) -> Option<String> {
        Some(self.list.entries[self.chosen?].title.to_string())
    }

    /// Move on to the entry after this one, if there is one.
    pub fn advance(&mut self, ctx: &egui::Context) -> bool {
        let next = self.chosen.and_then(|at| playable(&self.list, at + 1));
        if let Some(next) = next {
            self.choose(ctx, next);
            self.pressed = true;
        }
        next.is_some()
    }

    fn search(&mut self) {
        let filter = self.filter.trim().to_lowercase();
        let matches = |text: &str| text.to_lowercase().contains(&filter);
        self.found = (!filter.is_empty()).then(|| {
            let entries = self.list.entries.iter().enumerate();
            entries
                .filter(|(_, e)| matches(&e.title) || e.group.as_deref().is_some_and(matches))
                .map(|(at, _)| at as u32)
                .collect()
        });
    }

    /// Draw the list into the rest of `ui`. Returns whether the user chose an entry.
    pub fn show(&mut self, ui: &mut egui::Ui, t: &Theme) -> bool {
        let total = self.list.entries.len();
        egui::Frame::new()
            .inner_margin(egui::Margin::symmetric(8, 5))
            .show(ui, |ui| {
                ui.set_width(ui.available_width());
                if total >= SEARCH_FROM {
                    let hint = format!("Search {total} entries");
                    let search = egui::TextEdit::singleline(&mut self.filter)
                        .hint_text(hint)
                        .desired_width(f32::INFINITY);
                    if ui.add(search).changed() {
                        self.search();
                    }
                }
                let note = if self.list.cut {
                    Some(format!("Only the first {total} entries are shown"))
                } else if self.found.as_ref().is_some_and(Vec::is_empty) {
                    Some("Nothing found".to_owned())
                } else {
                    None
                };
                if let Some(note) = note {
                    ui.label(egui::RichText::new(note).small().color(t.text_dim));
                }
            });
        let count = self.found.as_ref().map_or(total, Vec::len);
        let height = ui.text_style_height(&TextStyle::Body) + 10.0;
        ui.spacing_mut().item_spacing.y = 0.0;
        let mut clicked = None;
        egui::ScrollArea::vertical()
            .id_salt("playlist")
            .auto_shrink(false)
            .show_rows(ui, height, count, |ui, rows| {
                for row in rows {
                    let at = self.found.as_ref().map_or(row, |f| f[row] as usize);
                    let entry = &self.list.entries[at];
                    if self.row(ui, t, entry, self.chosen == Some(at), height) {
                        clicked = Some(at);
                    }
                }
            });
        if let Some(at) = clicked {
            self.choose(ui.ctx(), at);
            self.pressed = true;
        }
        clicked.is_some()
    }

    fn row(&self, ui: &mut egui::Ui, t: &Theme, entry: &Entry, chosen: bool, height: f32) -> bool {
        let size = vec2(ui.available_width(), height);
        let playable = entry.source != Source::Unknown;
        let sense = if playable {
            Sense::click()
        } else {
            Sense::hover()
        };
        let (rect, response) = ui.allocate_exact_size(size, sense);
        response.widget_info(|| {
            egui::WidgetInfo::selected(egui::WidgetType::Button, playable, chosen, &*entry.title)
        });
        let back = rect.shrink2(vec2(4.0, 1.0));
        if chosen {
            ui.painter().rect_filled(back, 4.0, t.selection);
        } else if playable && response.hovered() {
            ui.painter().rect_filled(back, 4.0, t.hover);
        }
        let color = match (chosen, playable) {
            (true, _) => t.selection_text,
            (_, true) => t.text,
            _ => t.text_dim,
        };
        let text = |text: &str, width: f32| {
            WidgetText::from(text).into_galley(
                ui,
                Some(TextWrapMode::Truncate),
                width,
                TextStyle::Body,
            )
        };
        let mut left = back.left() + 6.0;
        let mut right = back.right() - 8.0;
        let paint = |x: f32, galley: Arc<egui::Galley>, color| {
            let y = rect.center().y - galley.size().y / 2.0;
            ui.painter().galley(pos2(x, y), galley, color);
        };
        let icon = match (chosen, &entry.source) {
            (true, _) => ph::PLAY,
            (_, Source::Web(_)) => ph::GLOBE_SIMPLE,
            (_, Source::File(_)) => ph::MUSIC_NOTE,
            _ => ph::PROHIBIT,
        };
        let dim = if chosen { color } else { t.text_dim };
        paint(left, text(icon, 20.0), dim);
        left += 22.0;
        if let Some(group) = &entry.group {
            let galley = text(group, (right - left) * 0.4);
            right -= galley.size().x;
            paint(right, galley, dim);
            right -= 12.0;
        }
        let title = text(&entry.title, (right - left).max(0.0));
        let elided = title.elided;
        paint(left, title, color);
        let clicked = response.clicked();
        if !playable {
            response.on_hover_text("Cockpit cannot open this kind of address");
        } else if elided {
            response.on_hover_text(&*entry.title);
        }
        clicked
    }
}

/// Read on another thread, because the file may be on a drive that does not answer.
fn read_hosts(ctx: &egui::Context, path: &Path) -> Arc<OnceLock<Vec<String>>> {
    let hosts = Arc::new(OnceLock::new());
    let (answer, ctx, path) = (hosts.clone(), ctx.clone(), path.to_path_buf());
    let started = std::thread::Builder::new()
        .name("cockpit-playlist".into())
        .spawn(move || {
            let hosts = match playlist::read(&path) {
                Some(Playlist::Stream(hosts)) => hosts,
                // The player says what is wrong with anything else.
                _ => Vec::new(),
            };
            let _ = answer.set(hosts);
            crate::ui::wake::request(&ctx);
        });
    if started.is_err() {
        let _ = hosts.set(Vec::new());
    }
    hosts
}

/// The first entry from `from` on that the player can open.
fn playable(list: &List, from: usize) -> Option<usize> {
    (from..list.entries.len()).find(|at| list.entries[*at].source != Source::Unknown)
}
