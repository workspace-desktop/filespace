//! Small modal dialogs.
//!
//! The `Dialog` variants are constructed by the app with fixed fields, so per-dialog caches
//! (metadata, application lists, list selection) live in egui temp memory via [`session`]; a
//! cache is dropped automatically when its dialog was not shown in the previous frame, so a
//! reopened dialog always starts fresh.

use crate::commands::{Action, CommandId};
use crate::fs::archive::{self, ArchiveFormat};
use crate::fs::launch::{self, DesktopApp};
use crate::fs::mounts;
use crate::fs::search::Fuzzy;
use crate::fs::templates::TemplateNode;
use crate::model::Entry;
use crate::ui::goto::{display_path, fmt_size};
use crate::ui::menu;
use crate::ui::palette::{self, row_colors};
use crate::ui::tips::{Tip, name_all};
use crate::ui::{Popup, Shared, Theme, about, icons, shortcuts, theme};
use crate::workspace::{Destination, Workspace};
use egui::text::LayoutJob;
use egui::{Id, Key, RichText, vec2};
use egui_phosphor::regular as ph;
use parking_lot::Mutex;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

pub enum PromptKind {
    NewFolder { dir: PathBuf },
    NewFile { dir: PathBuf },
    SaveLayout,
}

pub enum Dialog {
    Confirm {
        title: String,
        message: String,
        then: Action,
        /// Enter confirms. Not for a question that comes by itself: only a click of its own does
        /// then. A key, or the second half of a double click, may be meant for something else.
        enter: bool,
    },
    /// Run a program or script, or open it in an application.
    Run {
        file: launch::Runnable,
        /// In a terminal window. `None`: there is no terminal.
        terminal: Option<bool>,
        /// Run it without a question from now on.
        remember: bool,
        just_opened: bool,
    },
    /// Single-line text prompt (new folder name, layout name…). Validates as you type.
    Prompt {
        title: String,
        text: String,
        kind: PromptKind,
        just_opened: bool,
    },
    /// Properties of one or more items: name, location, type/mime, size (+ recursive stats for
    /// folders), counts, dates, permissions (rwx grid, editable via chmod), owner/group, link target.
    Properties {
        paths: Vec<PathBuf>,
    },
    /// Choose an application for the given files (apps_for_mime + "show all").
    OpenWith {
        paths: Vec<PathBuf>,
        show_all: bool,
        filter: String,
    },
    /// Search open and recently closed tabs.
    SearchTabs {
        text: String,
        selected: usize,
        just_opened: bool,
    },
    /// Pick / delete saved layouts.
    Layouts {
        selected: usize,
    },
    /// Pick a template to instantiate (palette "New Document").
    NewDocument {
        dir: PathBuf,
    },
    About {
        copied: bool,
    },
    /// All keys, and what they do.
    Shortcuts(shortcuts::State),
    /// Create an archive of `sources` in `dir`: name (without extension) and format.
    Compress {
        sources: Vec<PathBuf>,
        dir: PathBuf,
        name: String,
        format: ArchiveFormat,
        just_opened: bool,
    },
}

/// Per-dialog state kept in egui temp memory. `init` runs when the dialog (identified by `id`)
/// was not shown in the previous frame, i.e. when it is (re)opened.
pub fn session<T: Send + 'static>(
    ctx: &egui::Context,
    id: Id,
    init: impl FnOnce() -> T,
) -> Arc<Mutex<T>> {
    let now = ctx.cumulative_frame_nr();
    let prev = ctx.data(|d| d.get_temp::<(u64, Arc<Mutex<T>>)>(id));
    let s = match prev {
        Some((frame, s)) if frame + 1 >= now => s,
        _ => Arc::new(Mutex::new(init())),
    };
    ctx.data_mut(|d| d.insert_temp(id, (now, s.clone())));
    s
}

/// Returns false when the dialog should close.
pub fn show(ctx: &egui::Context, dialog: &mut Dialog, sh: &mut Shared, ws: &Workspace) -> bool {
    match dialog {
        Dialog::Confirm {
            title,
            message,
            then,
            enter,
        } => confirm(ctx, sh, title, message, then, *enter),
        Dialog::Run {
            file,
            terminal,
            remember,
            just_opened,
        } => run_or_open(ctx, sh, file, terminal, remember, just_opened),
        Dialog::Prompt {
            title,
            text,
            kind,
            just_opened,
        } => prompt(ctx, sh, title, text, kind, just_opened),
        Dialog::Properties { paths } => properties(ctx, sh, paths),
        Dialog::OpenWith {
            paths,
            show_all,
            filter,
        } => open_with(ctx, sh, paths, show_all, filter),
        Dialog::SearchTabs {
            text,
            selected,
            just_opened,
        } => search_tabs(ctx, sh, ws, text, selected, just_opened),
        Dialog::Layouts { selected } => layouts(ctx, sh, selected),
        Dialog::NewDocument { dir } => new_document(ctx, sh, dir),
        Dialog::About { copied } => about::show(ctx, sh, copied),
        Dialog::Shortcuts(state) => shortcuts::show(ctx, state, sh),
        Dialog::Compress {
            sources,
            dir,
            name,
            format,
            just_opened,
        } => compress(ctx, sh, sources, dir, name, format, just_opened),
    }
}

/// The text of a tooltip with the last two words of each line in it kept together, so that it doesn't wrap right before the
/// last one. Not if they are long, such as the name of a file: that could leave half of the line before empty. Nor if they
/// would be cut in the middle together. The name at the end of a path isn't cut either if there is room for it on a line.
/// [`Tip::hover_text`] does this.
pub fn no_lone_word(ctx: &egui::Context, text: &str) -> String {
    let style = ctx.global_style();
    let font = egui::TextStyle::Body.resolve(&style);
    keep_what_fits(ctx, text, &font, style.spacing.tooltip_width)
}

/// The same for a text in `ui`. Not for what people can copy if there is a name or a path in it, as it gets other spaces,
/// and a path can get a line break.
pub fn no_lone_word_in(ui: &egui::Ui, text: &str, style: egui::TextStyle) -> String {
    no_lone_word_within(ui, text, &style.resolve(ui.style()), ui.available_width())
}

/// The same for a text that is painted `room` wide.
pub fn no_lone_word_within(ui: &egui::Ui, text: &str, font: &egui::FontId, room: f32) -> String {
    keep_what_fits(ui.ctx(), text, font, room)
}

/// The same for a button as wide as there is room.
pub fn on_button(ui: &egui::Ui, text: &str) -> String {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let room = ui.available_width() - 2.0 * ui.spacing().button_padding.x;
    no_lone_word_within(ui, text, &font, room)
}

/// The same beside a check box or a radio button.
pub fn beside_icon(ui: &egui::Ui, text: &str) -> String {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let icon = ui.spacing().icon_width + ui.spacing().icon_spacing;
    no_lone_word_within(ui, text, &font, ui.available_width() - icon)
}

fn keep_what_fits(ctx: &egui::Context, text: &str, font: &egui::FontId, room: f32) -> String {
    in_each_line(text, |line| {
        // (the edges of letters are rounded, and a space at the end needs room as well)
        let fits = |from: usize| width_of(ctx, &line[from..], font) + 2.0 <= room;
        let words = last_two_words(line).filter(|words| fits(words.start));
        let words = words.or_else(|| last_name(line).filter(|name| fits(name.start)))?;
        let kept = join(line, &words);
        // With everything after the space before them, they go to the next line as a whole.
        let from = line[..words.start].rfind(' ').map_or(0, |at| at + 1);
        if fits(from) {
            return Some(kept);
        }
        // (the name of a file isn't cut at a `-` in it either)
        let name = line[from..words.start].rfind('/').map(|at| from + at + 1);
        let start = name.filter(|name| fits(*name)).unwrap_or(words.start);
        let place = (&line[..start], &line[start..words.end]);
        if stays_whole(ctx, &kept, place, font, room) {
            return Some(kept);
        }
        let (before, words) = kept.split_at(start);
        Some([before, words].join("\n"))
    })
}

/// Whether `part` is in one row if `line` is laid out, which is `before`, `part` and maybe spaces. (They are only counted, as
/// `line` has other spaces.) Without a space before it, a line ends at some punctuation, and that can be in it, such as the
/// dot in the name of a file.
fn stays_whole(
    ctx: &egui::Context,
    line: &str,
    (before, part): (&str, &str),
    font: &egui::FontId,
    room: f32,
) -> bool {
    let job = LayoutJob::simple(line.to_owned(), font.clone(), egui::Color32::WHITE, room);
    let drawn = ctx.fonts_mut(|fonts| fonts.layout_job(job));
    let rows = drawn.rows.iter().enumerate();
    let rows = rows.flat_map(|(n, row)| row.glyphs.iter().map(move |_| n));
    let rows = rows.skip(before.chars().count());
    let mut rows = rows.take(part.chars().count());
    rows.next()
        .is_some_and(|row| rows.all(|other| other == row))
}

/// How wide `text` is on one line, with spaces that don't break. It is laid out for that, as some letters are closer together
/// or further apart than the sum of their widths says.
fn width_of(ctx: &egui::Context, text: &str, font: &egui::FontId) -> f32 {
    let (text, color) = (text.replace(' ', "\u{a0}"), egui::Color32::WHITE);
    let drawn = ctx.fonts_mut(|fonts| fonts.layout_no_wrap(text, font.clone(), color));
    drawn.size().x
}

/// `line` with spaces that don't break in these words.
fn join(line: &str, words: &std::ops::Range<usize>) -> String {
    let joined = line[words.clone()].replace(' ', "\u{a0}");
    [&line[..words.start], &joined, &line[words.end..]].concat()
}

fn in_each_line(text: &str, change: impl Fn(&str) -> Option<String>) -> String {
    let lines = text.split('\n');
    let lines = lines.map(|line| change(line).unwrap_or_else(|| line.to_owned()));
    lines.collect::<Vec<_>>().join("\n")
}

/// Where the last two words of `line` are, if they aren't too long. An icon isn't a word.
fn last_two_words(line: &str) -> Option<std::ops::Range<usize>> {
    let end = line.trim_end_matches(' ').len();
    let last = line[..end].rfind(' ')? + 1;
    let before = line[..last].trim_end_matches(' ');
    // (a line can also end after these)
    let start = before.rfind([' ', '/', '-']).map_or(0, |at| at + 1);
    let fits = line[start..end].chars().count() <= 24;
    (fits && before.contains(char::is_alphanumeric)).then_some(start..end)
}

/// Where the last name in a path is at the end of `line`.
fn last_name(line: &str) -> Option<std::ops::Range<usize>> {
    let end = line.trim_end_matches(' ').len();
    let before = line[..end].trim_end_matches('/');
    let start = before.rfind([' ', '/'])? + 1;
    line[..start].ends_with('/').then_some(start..end)
}

/// A check box with a sentence.
pub fn check_box(ui: &mut egui::Ui, on: &mut bool, text: &str) -> egui::Response {
    let shown = beside_icon(ui, text);
    ui.checkbox(on, shown).called(text)
}

/// What is drawn with a single word on the last line of a paragraph, where there was room for the one before as well, or
/// with the last two words kept together and cut in the middle.
#[cfg(test)]
pub fn bad_last_lines(drawn: &[egui::epaint::ClippedShape]) -> Vec<String> {
    fn texts_in<'a>(shape: &'a egui::Shape, to: &mut Vec<&'a egui::Galley>) {
        match shape {
            egui::Shape::Text(text) => to.push(&text.galley),
            egui::Shape::Vec(all) => all.iter().for_each(|shape| texts_in(shape, to)),
            _ => {}
        }
    }
    let is_bad = |text: &&egui::Galley| {
        let paragraphs = text.rows.split_inclusive(|row| row.ends_with_newline);
        paragraphs.into_iter().any(|rows| {
            let rows = rows.iter().enumerate();
            let letters = rows.flat_map(|(n, row)| row.glyphs.iter().map(move |glyph| (glyph, n)));
            let letters: Vec<_> = letters.collect();
            let line: String = letters.iter().map(|(glyph, _)| glyph.chr).collect();
            let count = |bytes: usize| line[..bytes].chars().count();
            let end = line.trim_end_matches(' ').len();
            let last = line[..end].rfind(' ').map_or(0, |at| at + 1);
            let [first, after] = [count(last), count(end)];
            // (two words that are kept together can be all there is)
            if let Some(gap) = line[last..end].rfind('\u{a0}') {
                // (a line can also end after these)
                let pair = line[..last + gap].rfind([' ', '/', '-']);
                let first = count(pair.map_or(0, |at| at + 1));
                return letters[first].1 != letters[after - 1].1;
            }
            if last == 0 {
                return false;
            }
            let is_alone = letters[first].1 > letters[first - 1].1;
            let has_room = last_two_words(&line).is_some_and(|words| {
                let words = &letters[count(words.start)..after];
                let width: f32 = words.iter().map(|(glyph, _)| glyph.advance_width).sum();
                width + 4.0 <= text.job.wrap.max_width
            });
            is_alone && has_room
        })
    };
    let mut texts = vec![];
    drawn
        .iter()
        .for_each(|drawn| texts_in(&drawn.shape, &mut texts));
    let bad = texts.into_iter().filter(is_bad);
    bad.map(|text| text.text().to_owned()).collect()
}

/// A text whose lines are about as long as each other, so that no single word is left for the last one. None is narrower than
/// the longest word, or that would be cut.
pub(super) fn even_text(
    ui: &egui::Ui,
    text: &str,
    style: egui::TextStyle,
    color: egui::Color32,
) -> Arc<egui::Galley> {
    let font = style.resolve(ui.style());
    let text = no_lone_word_within(ui, text, &font, ui.available_width());
    let halign = ui.layout().horizontal_placement();
    let lay_out = |width: f32| {
        let mut job = LayoutJob::simple(text.clone(), font.clone(), color, width);
        job.halign = halign;
        ui.fonts_mut(|fonts| fonts.layout_job(job))
    };
    let words = text.split([' ', '\n']);
    let longest = words.map(|word| width_of(ui.ctx(), word, &font) + 2.0);
    let (mut narrow, mut wide) = (longest.fold(0.0, f32::max), ui.available_width());
    let rows = lay_out(wide).rows.len();
    while rows > 1 && wide - narrow > 4.0 {
        let middle = (narrow + wide) / 2.0;
        match lay_out(middle).rows.len() == rows {
            true => wide = middle,
            false => narrow = middle,
        }
    }
    lay_out(wide)
}

pub(super) fn title_row(
    ui: &mut egui::Ui,
    theme: &Theme,
    icon: &str,
    title: &str,
    color: egui::Color32,
) {
    ui.horizontal(|ui| {
        ui.label(RichText::new(icon).size(18.0).color(color));
        ui.label(RichText::new(title).heading().color(theme.text));
    });
    ui.add_space(6.0);
}

pub(super) fn accent_button(
    text: &str,
    fill: egui::Color32,
    fg: egui::Color32,
) -> egui::Button<'static> {
    egui::Button::new(RichText::new(text.to_string()).color(fg))
        .fill(fill)
        .min_size(vec2(84.0, 26.0))
}

/// The buttons at the end of a dialog, from the right. The row is only as high as they are: if it
/// took all that is left, the dialog would stay almost as high as the one before it.
pub(super) fn button_row(ui: &mut egui::Ui, add: impl FnOnce(&mut egui::Ui)) {
    let size = vec2(ui.available_width(), 26.0);
    let layout = egui::Layout::right_to_left(egui::Align::Center);
    ui.allocate_ui_with_layout(size, layout, add);
}

// ------------------------------------------------------------------ Confirm

fn is_destructive(title: &str, then: &Action) -> bool {
    matches!(then, Action::DeletePaths(_) | Action::TrashPaths(_))
        || title.to_lowercase().contains("delete")
}

fn confirm(
    ctx: &egui::Context,
    sh: &mut Shared,
    title: &str,
    message: &str,
    then: &Action,
    enter: bool,
) -> bool {
    let theme = sh.theme.clone();
    let destructive = is_destructive(title, then);
    // (held on from before the question, it is no answer)
    let entered = enter && palette::take_press(ctx, Key::Enter);
    let escape = !palette::take_key(ctx, Key::Escape).is_empty();
    if escape {
        return false;
    }
    let ready = then.can_be_confirmed();
    if entered && ready {
        sh.act(then.clone());
        return false;
    }
    if !ready {
        ctx.request_repaint_after(Duration::from_millis(100));
    }
    let mut result: Option<bool> = None;
    let (_, outside) =
        palette::dialog_shell(ctx, Id::new("filespace_confirm"), &theme, 420.0, |ui| {
            let (icon, color) = if destructive {
                (ph::WARNING, theme.error)
            } else {
                (ph::INFO, theme.accent)
            };
            title_row(ui, &theme, icon, title, color);
            ui.label(
                RichText::new(no_lone_word_in(ui, message, egui::TextStyle::Body))
                    .color(theme.text),
            );
            if !ready {
                let waiting = no_lone_word_in(
                    ui,
                    "Waiting for the drive to answer…",
                    egui::TextStyle::Body,
                );
                ui.label(RichText::new(waiting).color(theme.text_dim));
            }
            ui.add_space(14.0);
            button_row(ui, |ui| {
                let label = title
                    .split_whitespace()
                    .next()
                    .filter(|_| title.len() < 24)
                    .map(|_| title)
                    .unwrap_or("OK");
                let (fill, on_fill) = if destructive {
                    (theme.error, egui::Color32::WHITE)
                } else {
                    (theme.accent, theme.on_accent)
                };
                let mut button = accent_button(label, fill, on_fill);
                if !enter {
                    // (it can't get the focus, so no key reaches it)
                    button = button.sense(egui::Sense::CLICK);
                }
                let mut button = ui.add_enabled(ready, button);
                if enter {
                    button = button.tip("Enter");
                }
                if palette::answered(&button) {
                    result = Some(true);
                }
                if ui
                    .add(egui::Button::new("Cancel").min_size(vec2(84.0, 26.0)))
                    .on_hover_text("Escape")
                    .clicked()
                {
                    result = Some(false);
                }
            });
        });
    match result {
        Some(true) => {
            sh.act(then.clone());
            false
        }
        Some(false) => false,
        None => !outside,
    }
}

// ------------------------------------------------------------------ Run or open

pub const RUN_OR_OPEN: &str = "Run or Open?";
pub const IN_TERMINAL: &str = "Run it in a terminal window, to see what it prints";
pub const RUN_UNASKED: &str = "Next time, run it without asking, unless it has changed";

/// What there is to know before `file` runs.
pub fn run_warning(file: &launch::Runnable) -> String {
    let path = &file.file.path;
    let name = path.file_name().unwrap_or(path.as_os_str());
    // With line breaks in it, or signs that nobody sees, the question could seem to say something
    // else. (These are all that Unicode calls ignorable, but for those that choose how the sign
    // before them looks, as in emojis.)
    let unseen = |c: char| match c {
        '\u{ad}' | '\u{34f}' | '\u{61c}' | '\u{180e}' | '\u{feff}' => true,
        '\u{200b}'..='\u{200f}' | '\u{2028}'..='\u{202e}' | '\u{2060}'..='\u{206f}' => true,
        '\u{17b4}'..='\u{17b5}' | '\u{fff0}'..='\u{fffb}' | '\u{1bca0}'..='\u{1bca3}' => true,
        '\u{1d173}'..='\u{1d17a}' | '\u{e0000}'..='\u{e00ff}' => true,
        // (these look like a space)
        '\u{115f}'..='\u{1160}' | '\u{2800}' | '\u{3164}' | '\u{ffa0}' => true,
        _ => c.is_control(),
    };
    let plain = |text: &str| text.replace(unseen, "\u{fffd}");
    let name = plain(&name.to_string_lossy());
    let (what, many) = match &file.kind {
        launch::Kind::Program if file.enable => (
            "is a program, but not marked as executable yet. Filespace marks it if you run it.",
            "programs",
        ),
        launch::Kind::Program => ("is a program.", "programs"),
        launch::Kind::Script => ("is a script.", "scripts"),
        launch::Kind::Launcher(_) => ("starts a program.", "programs"),
    };
    let mut warning = format!(
        "\u{201c}{name}\u{201d} {what}\n\n\
         When it runs, it has access to everything your account can reach. Only run {many} from \
         sources you trust."
    );
    if let launch::Kind::Launcher(command) = &file.kind {
        warning += &format!("\n\nThis is the command:\n{}", plain(command));
    }
    warning
}

/// Only scripts have an application of their own to open them. For the others there is a choice.
pub fn open_label(file: &launch::Runnable) -> &'static str {
    match file.kind {
        launch::Kind::Script => "Open",
        _ => "Open With…",
    }
}

pub fn open_instead(file: &launch::Runnable) -> Action {
    Action::OpenInApp {
        path: file.file.path.clone(),
        choose: file.kind != launch::Kind::Script,
    }
}

/// The question comes by itself, so only a click runs the file: no key, as in [`Dialog::Confirm`].
fn run_or_open(
    ctx: &egui::Context,
    sh: &mut Shared,
    file: &launch::Runnable,
    terminal: &mut Option<bool>,
    remember: &mut bool,
    just_opened: &mut bool,
) -> bool {
    let theme = sh.theme.clone();
    if !palette::take_key(ctx, Key::Escape).is_empty() {
        return false;
    }
    let mut chosen = None;
    let mut cancel = false;
    let (_, outside) = palette::dialog_shell(ctx, Id::new("filespace_run"), &theme, 420.0, |ui| {
        title_row(ui, &theme, ph::WARNING, RUN_OR_OPEN, theme.error);
        ui.scope(|ui| {
            // (a command can be long; the bar shows that there is more)
            ui.spacing_mut().scroll = theme::scroll_style(true);
            let area = egui::ScrollArea::vertical().auto_shrink([false, true]);
            let mut area = area.max_height(260.0);
            if std::mem::take(just_opened) {
                // (wherever the question before was left)
                area = area.vertical_scroll_offset(0.0);
            }
            area.show(ui, |ui| {
                // (the bar takes some of the width)
                let warning = no_lone_word_in(ui, &run_warning(file), egui::TextStyle::Body);
                ui.label(RichText::new(warning).color(theme.text))
            });
        });
        ui.add_space(8.0);
        if let Some(terminal) = terminal {
            check_box(ui, terminal, IN_TERMINAL);
        }
        check_box(ui, remember, RUN_UNASKED);
        ui.add_space(14.0);
        button_row(ui, |ui| {
            // (it can't get the focus, so no key reaches it)
            let run = accent_button("Run", theme.error, egui::Color32::WHITE);
            if palette::answered(&ui.add(run.sense(egui::Sense::CLICK))) {
                chosen = Some(Action::RunProgram {
                    file: file.clone(),
                    terminal: *terminal == Some(true),
                    remember: *remember,
                });
            }
            let size = vec2(84.0, 26.0);
            let open = egui::Button::new(open_label(file)).min_size(size);
            if palette::answered(&ui.add(open)) {
                chosen = Some(open_instead(file));
            }
            let button = egui::Button::new("Cancel").min_size(size);
            cancel = ui.add(button).on_hover_text("Escape").clicked();
        });
    });
    match chosen {
        Some(action) => {
            sh.act(action);
            false
        }
        None => !cancel && !outside,
    }
}

// ------------------------------------------------------------------ Prompt

/// Whether something is at `path`, or that the drive of its folder doesn't answer.
fn exists(path: &Path) -> Result<bool, String> {
    let (folder, path) = (path.parent().unwrap_or(path).into(), path.to_path_buf());
    // (this runs on every frame, and asks for no more than the system may still remember)
    let found = mounts::look(&[folder], move |_| path.symlink_metadata().is_ok())?;
    Ok(found == [true])
}

/// Validate a prompt value. `Err` blocks submitting; `Ok(Some(_))` is a non-blocking warning.
pub fn validate_prompt(
    kind: &PromptKind,
    text: &str,
    layouts: &[String],
) -> Result<Option<String>, String> {
    let name = text.trim();
    if name.is_empty() {
        return Err("Enter a name".into());
    }
    match kind {
        PromptKind::NewFolder { dir } | PromptKind::NewFile { dir } => {
            if name.contains('/') {
                return Err("Names cannot contain '/'".into());
            }
            if name == "." || name == ".." {
                return Err("\".\" and \"..\" are reserved".into());
            }
            if name.contains('\0') {
                return Err("Names cannot contain NUL".into());
            }
            if name.len() > 255 {
                return Err("Name is too long (max 255 bytes)".into());
            }
            if exists(&dir.join(name))? {
                return Err(format!("\"{name}\" already exists here"));
            }
            if name.starts_with('.') {
                return Ok(Some("Names starting with '.' are hidden".into()));
            }
            Ok(None)
        }
        PromptKind::SaveLayout => {
            if layouts.iter().any(|l| l == name) {
                Ok(Some(format!("Replaces the saved layout \"{name}\"")))
            } else {
                Ok(None)
            }
        }
    }
}

fn prompt(
    ctx: &egui::Context,
    sh: &mut Shared,
    title: &str,
    text: &mut String,
    kind: &PromptKind,
    just_opened: &mut bool,
) -> bool {
    let theme = sh.theme.clone();
    let layouts: Vec<String> = sh.user.layouts.keys().cloned().collect();
    let valid = validate_prompt(kind, text, &layouts);
    let escape = !palette::take_key(ctx, Key::Escape).is_empty();
    if escape {
        return false;
    }
    let mut submit = !palette::take_key(ctx, Key::Enter).is_empty();
    let id = Id::new("filespace_prompt");
    let edit_id = id.with("edit");
    let first = std::mem::replace(just_opened, false);
    if first {
        palette::set_text_cursor(ctx, edit_id, text, true);
    }
    let mut cancel = false;
    let (_, outside) = palette::dialog_shell(ctx, id, &theme, 400.0, |ui| {
        let icon = match kind {
            PromptKind::NewFolder { .. } => ph::FOLDER_PLUS,
            PromptKind::NewFile { .. } => ph::FILE_PLUS,
            PromptKind::SaveLayout => ph::SQUARES_FOUR,
        };
        title_row(ui, &theme, icon, title, theme.accent);
        if let PromptKind::NewFolder { dir } | PromptKind::NewFile { dir } = kind {
            let place = no_lone_word_in(
                ui,
                &format!("in {}", display_path(dir)),
                egui::TextStyle::Small,
            );
            ui.label(RichText::new(place).small().color(theme.text_dim));
        }
        let r = egui::TextEdit::singleline(text)
            .id(edit_id)
            .desired_width(f32::INFINITY)
            .return_key(None)
            .margin(vec2(6.0, 5.0))
            .show(ui)
            .response
            .response
            .named("Name");
        if first || ui.ctx().memory(|m| m.focused().is_none()) {
            r.request_focus();
        }
        match &valid {
            Err(e) => {
                let text = no_lone_word_in(
                    ui,
                    &format!("{} {e}", ph::WARNING_CIRCLE),
                    egui::TextStyle::Body,
                );
                ui.colored_label(theme.error, text);
            }
            Ok(Some(w)) => {
                let text = no_lone_word_in(ui, &format!("{} {w}", ph::INFO), egui::TextStyle::Body);
                ui.colored_label(theme.warning, text);
            }
            Ok(None) => {
                ui.label(" ");
            }
        }
        ui.add_space(8.0);
        button_row(ui, |ui| {
            let label = if matches!(kind, PromptKind::SaveLayout) {
                "Save"
            } else {
                "Create"
            };
            if ui
                .add_enabled(
                    valid.is_ok(),
                    accent_button(label, theme.accent, theme.on_accent),
                )
                .clicked()
            {
                submit = true;
            }
            if ui
                .add(egui::Button::new("Cancel").min_size(vec2(84.0, 26.0)))
                .clicked()
            {
                cancel = true;
            }
        });
    });
    if cancel {
        return false;
    }
    if submit && valid.is_ok() {
        let name = text.trim().to_string();
        sh.act(match kind {
            PromptKind::NewFolder { dir } => Action::CreateFolder {
                dir: dir.clone(),
                name,
            },
            PromptKind::NewFile { dir } => Action::CreateFile {
                dir: dir.clone(),
                name,
            },
            PromptKind::SaveLayout => Action::SaveLayout(name),
        });
        return false;
    }
    !outside
}

// ------------------------------------------------------------------ Compress

/// The archive file name for `name` in `format` ("photos" → "photos.zip"; an already typed
/// matching extension is kept as is).
pub fn archive_file_name(name: &str, format: ArchiveFormat) -> String {
    let name = name.trim();
    if ArchiveFormat::from_path(Path::new(name)) == Some(format) {
        name.to_string()
    } else {
        format!("{name}{}", format.extension())
    }
}

/// Validate the archive name; `Ok` is the path to create.
pub fn validate_compress(dir: &Path, name: &str, format: ArchiveFormat) -> Result<PathBuf, String> {
    let name = name.trim();
    if name.is_empty() {
        return Err("Enter a name".into());
    }
    if name.contains('/') {
        return Err("Names cannot contain '/'".into());
    }
    if name.contains('\0') {
        return Err("Names cannot contain NUL".into());
    }
    if name == "." || name == ".." {
        return Err("\".\" and \"..\" are reserved".into());
    }
    let file = archive_file_name(name, format);
    if file.len() > 255 {
        return Err("Name is too long (max 255 bytes)".into());
    }
    let path = dir.join(&file);
    if exists(&path)? {
        return Err(format!("\"{file}\" already exists here"));
    }
    Ok(path)
}

fn compress(
    ctx: &egui::Context,
    sh: &mut Shared,
    sources: &[PathBuf],
    dir: &Path,
    name: &mut String,
    format: &mut ArchiveFormat,
    just_opened: &mut bool,
) -> bool {
    let theme = sh.theme.clone();
    if !palette::take_key(ctx, Key::Escape).is_empty() {
        return false;
    }
    let mut submit = !palette::take_key(ctx, Key::Enter).is_empty();
    let id = Id::new("filespace_compress");
    let edit_id = id.with("edit");
    let first = std::mem::replace(just_opened, false);
    if first {
        palette::set_text_cursor(ctx, edit_id, name, true);
    }
    let tools = archive::available_tools();
    let formats: Vec<ArchiveFormat> = ArchiveFormat::ALL
        .into_iter()
        .filter(|&f| tools.can_compress(f))
        .collect();
    let mut cancel = false;
    let mut valid = validate_compress(dir, name, *format);
    let (_, outside) = palette::dialog_shell(ctx, id, &theme, 440.0, |ui| {
        title_row(ui, &theme, ph::FILE_ZIP, "Compress", theme.accent);
        let what = match sources {
            [one] => format!(
                "“{}”",
                one.file_name().unwrap_or_default().to_string_lossy()
            ),
            many => format!("{} items", many.len()),
        };
        let what = no_lone_word_in(
            ui,
            &format!("{what} in {}", display_path(dir)),
            egui::TextStyle::Small,
        );
        ui.label(RichText::new(what).small().color(theme.text_dim));
        ui.add_space(4.0);
        ui.horizontal(|ui| {
            let ext = RichText::new(format.extension()).color(theme.text_dim);
            let ext_w = ui.fonts_mut(|f| {
                f.layout_no_wrap(
                    format.extension().to_string(),
                    egui::TextStyle::Body.resolve(ui.style()),
                    theme.text_dim,
                )
                .size()
                .x
            });
            let r = egui::TextEdit::singleline(name)
                .id(edit_id)
                .desired_width(
                    (ui.available_width() - ext_w - ui.spacing().item_spacing.x).max(60.0),
                )
                .return_key(None)
                .margin(vec2(6.0, 5.0))
                .show(ui)
                .response
                .response
                .named("Name");
            if first || ui.ctx().memory(|m| m.focused().is_none()) {
                r.request_focus();
            }
            ui.label(ext);
        });
        ui.add_space(2.0);
        ui.horizontal(|ui| {
            ui.label(RichText::new("Format").color(theme.text));
            let list = egui::ComboBox::from_id_salt(id.with("format"))
                .selected_text(format.label())
                .width(220.0);
            name_all(ui, "Format", |ui| {
                menu::combo(ui, list, |ui| {
                    for f in &formats {
                        menu::select_value(ui, format, *f, f.label());
                    }
                });
            });
        });
        // the format may just have changed
        valid = validate_compress(dir, name, *format);
        match &valid {
            Err(e) => {
                let text = no_lone_word_in(
                    ui,
                    &format!("{} {e}", ph::WARNING_CIRCLE),
                    egui::TextStyle::Body,
                );
                ui.colored_label(theme.error, text);
            }
            Ok(p) => {
                let file = p.file_name().unwrap_or_default().to_string_lossy();
                let note = if file.starts_with('.') {
                    format!("{} Creates hidden “{file}”", ph::INFO)
                } else {
                    format!("Creates “{file}”")
                };
                let note = no_lone_word_in(ui, &note, egui::TextStyle::Body);
                ui.label(RichText::new(note).color(theme.text_dim));
            }
        }
        ui.add_space(8.0);
        button_row(ui, |ui| {
            if ui
                .add_enabled(
                    valid.is_ok(),
                    accent_button("Create", theme.accent, theme.on_accent),
                )
                .tip("Enter")
                .clicked()
            {
                submit = true;
            }
            if ui
                .add(egui::Button::new("Cancel").min_size(vec2(84.0, 26.0)))
                .on_hover_text("Escape")
                .clicked()
            {
                cancel = true;
            }
        });
    });
    if cancel {
        return false;
    }
    if submit && let Ok(dest) = valid {
        sh.act(Action::Compress {
            sources: sources.to_vec(),
            dest,
            format: *format,
        });
        return false;
    }
    !outside
}

// ------------------------------------------------------------------ Properties

pub(crate) struct PropItem {
    pub(crate) path: PathBuf,
    pub(crate) entry: Option<Entry>,
    pub(crate) error: Option<String>,
    pub(crate) mime: String,
    pub(crate) owner: String,
    pub(crate) group: String,
}

/// Result slot of a background loader.
type Pending<T> = Arc<Mutex<Option<T>>>;

/// Run `f` on a new background thread; its result appears in the returned slot and a repaint
/// is requested. One thread per dialog open, so a hung NSS lookup or network mount only
/// leaves that dialog showing placeholders; the UI thread never blocks.
fn spawn_loader<T: Send + 'static>(
    ctx: &egui::Context,
    name: &str,
    f: impl FnOnce() -> T + Send + 'static,
) -> Pending<T> {
    let slot: Pending<T> = Arc::new(Mutex::new(None));
    let (s2, ctx) = (slot.clone(), ctx.clone());
    let _ = std::thread::Builder::new()
        .name(name.into())
        .spawn(move || {
            let v = f();
            *s2.lock() = Some(v);
            crate::ui::wake::request(&ctx);
        });
    slot
}

/// Session for one Properties dialog, kept in egui temp memory under (dialog id, paths).
struct PropsSession {
    /// `None` while the background loader is still running.
    items: Option<Vec<PropItem>>,
    pending: Pending<Vec<PropItem>>,
    chmod_error: Option<String>,
}

impl PropsSession {
    /// Move the loader's result in once it is ready.
    fn poll(&mut self) {
        if self.items.is_none() {
            self.items = self.pending.lock().take();
        }
    }
}

/// Metadata, MIME type and owner/group names for each path. Runs on a background thread
/// (stat, NSS lookups and content sniffing can all block).
pub(crate) fn load_prop_items(paths: &[PathBuf]) -> Vec<PropItem> {
    paths
        .iter()
        .map(|p| match Entry::from_path(p) {
            Ok(e) => PropItem {
                path: p.clone(),
                mime: launch::mime_of(p),
                owner: user_name(e.uid),
                group: group_name(e.gid),
                entry: Some(e),
                error: None,
            },
            Err(err) => PropItem {
                path: p.clone(),
                entry: None,
                error: Some(err.to_string()),
                mime: String::new(),
                owner: String::new(),
                group: String::new(),
            },
        })
        .collect()
}

/// Placeholder shown while a value is loading.
const LOADING: &str = "…";

/// User name for a uid (falls back to the number).
pub fn user_name(uid: u32) -> String {
    let mut buf = vec![0 as libc::c_char; 4096];
    let mut pwd: libc::passwd = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::passwd = std::ptr::null_mut();
    // SAFETY: all pointers refer to live, correctly sized buffers owned by this frame.
    let rc = unsafe { libc::getpwuid_r(uid, &mut pwd, buf.as_mut_ptr(), buf.len(), &mut result) };
    if rc == 0 && !result.is_null() && !pwd.pw_name.is_null() {
        // SAFETY: pw_name points into `buf`, NUL-terminated by getpwuid_r.
        unsafe { std::ffi::CStr::from_ptr(pwd.pw_name) }
            .to_string_lossy()
            .into_owned()
    } else {
        uid.to_string()
    }
}

/// Group name for a gid (falls back to the number).
pub fn group_name(gid: u32) -> String {
    let mut buf = vec![0 as libc::c_char; 4096];
    let mut grp: libc::group = unsafe { std::mem::zeroed() };
    let mut result: *mut libc::group = std::ptr::null_mut();
    // SAFETY: as above.
    let rc = unsafe { libc::getgrgid_r(gid, &mut grp, buf.as_mut_ptr(), buf.len(), &mut result) };
    if rc == 0 && !result.is_null() && !grp.gr_name.is_null() {
        // SAFETY: gr_name points into `buf`, NUL-terminated.
        unsafe { std::ffi::CStr::from_ptr(grp.gr_name) }
            .to_string_lossy()
            .into_owned()
    } else {
        gid.to_string()
    }
}

/// Format a time with the configured strftime format (never panics on bad formats).
pub fn fmt_time(t: Option<std::time::SystemTime>, fmt: &str) -> String {
    use std::fmt::Write;
    let Some(t) = t else { return "—".into() };
    let dt: chrono::DateTime<chrono::Local> = t.into();
    let mut s = String::new();
    if write!(s, "{}", dt.format(fmt)).is_err() {
        s.clear();
        let _ = write!(s, "{}", dt.format("%Y-%m-%d %H:%M"));
    }
    s
}

fn properties(ctx: &egui::Context, sh: &mut Shared, paths: &[PathBuf]) -> bool {
    let theme = sh.theme.clone();
    let id = Id::new("filespace_properties");
    // keyed by the paths too, so a different selection never reuses another dialog's data
    let owned = paths.to_vec();
    let sess = session(ctx, id.with(paths), || PropsSession {
        items: None,
        pending: spawn_loader(ctx, "properties", move || load_prop_items(&owned)),
        chmod_error: None,
    });
    let mut s = sess.lock();
    s.poll();
    if !palette::take_key(ctx, Key::Escape).is_empty()
        || !palette::take_key(ctx, Key::Enter).is_empty()
    {
        return false;
    }
    let loading = s.items.is_none();
    // recursive folder stats come from DirService (its own workers)
    for it in s.items.iter().flatten() {
        if it.entry.as_ref().is_some_and(|e| e.is_dir()) {
            sh.dirs.request_stats(&it.path);
        }
    }
    let date_fmt = sh.cfg.date_format.clone();
    let mut close = false;
    let mut chmod: Option<(u32, bool)> = None;
    let (_, outside) = palette::dialog_shell(ctx, id, &theme, 460.0, |ui| {
        let n = paths.len();
        let items: &[PropItem] = s.items.as_deref().unwrap_or(&[]);
        let ok: Vec<&PropItem> = items.iter().filter(|i| i.entry.is_some()).collect();
        // header
        ui.horizontal(|ui| {
            let (glyph, color) = match (n, ok.first().and_then(|i| i.entry.as_ref())) {
                (1, Some(e)) => icons::icon_for(e, &theme),
                (1, None) => (ph::FILE, theme.text_dim),
                _ => (ph::FILES, theme.text_dim),
            };
            ui.label(RichText::new(glyph).size(32.0).color(color));
            ui.vertical(|ui| {
                let name = if n == 1 {
                    paths[0]
                        .file_name()
                        .map(|n| n.to_string_lossy().into_owned())
                        .unwrap_or_else(|| "/".into())
                } else {
                    format!("{n} items")
                };
                ui.label(RichText::new(name).heading().color(theme.text));
                let sub = if loading {
                    LOADING.to_string()
                } else if n == 1 {
                    ok.first()
                        .and_then(|i| i.entry.as_ref())
                        .map(|e| format!("{} · {}", icons::type_label(e), ok[0].mime))
                        .unwrap_or_default()
                } else {
                    let dirs = ok
                        .iter()
                        .filter(|i| i.entry.as_ref().is_some_and(|e| e.is_dir()))
                        .count();
                    format!("{} files, {} folders", ok.len() - dirs, dirs)
                };
                let sub = no_lone_word_in(ui, &sub, egui::TextStyle::Small);
                ui.label(RichText::new(sub).small().color(theme.text_dim));
            });
        });
        ui.separator();
        for it in items.iter().filter(|i| i.error.is_some()) {
            let text = format!(
                "{} {}: {}",
                ph::WARNING_CIRCLE,
                it.path.display(),
                it.error.as_deref().unwrap_or("")
            );
            let text = no_lone_word_in(ui, &text, egui::TextStyle::Body);
            ui.colored_label(theme.error, text);
        }
        egui::Grid::new(id.with("grid"))
            .striped(false)
            .num_columns(2)
            .spacing([12.0, 5.0])
            .show(ui, |ui| {
                let key = |ui: &mut egui::Ui, k: &str| {
                    ui.label(RichText::new(k).color(theme.text_dim));
                };
                // location
                let parents: Vec<&Path> = paths.iter().filter_map(|p| p.parent()).collect();
                key(ui, "Location");
                if let Some(first) = parents.first().filter(|f| parents.iter().all(|p| p == *f)) {
                    ui.label(display_path(first));
                } else {
                    ui.label("Multiple folders");
                }
                ui.end_row();
                // size
                let mut bytes = 0u64;
                let (mut files, mut dirs, mut pending) = (0u64, 0u64, false);
                for it in &ok {
                    let e = it.entry.as_ref().unwrap();
                    if e.is_dir() {
                        dirs += 1;
                        match sh.dirs.stats(&it.path) {
                            Some(st) => {
                                bytes += st.bytes;
                                files += st.files;
                                dirs += st.dirs;
                                pending |= !st.done;
                            }
                            None => pending = true,
                        }
                    } else {
                        files += 1;
                        bytes += e.size.unwrap_or(0);
                    }
                }
                key(ui, "Size");
                if loading {
                    ui.label(LOADING);
                } else {
                    ui.label(format!(
                        "{} ({} bytes){}",
                        fmt_size(bytes),
                        group_digits(bytes),
                        if pending { " — calculating…" } else { "" }
                    ));
                }
                ui.end_row();
                if loading && n > 1 {
                    key(ui, "Contains");
                    ui.label(LOADING);
                    ui.end_row();
                } else if ok
                    .iter()
                    .any(|i| i.entry.as_ref().is_some_and(|e| e.is_dir()))
                    || n > 1
                {
                    key(ui, "Contains");
                    ui.label(format!(
                        "{} files, {} folders{}",
                        group_digits(files),
                        group_digits(dirs),
                        if pending { "…" } else { "" }
                    ));
                    ui.end_row();
                }
                if n == 1 && loading {
                    for k in ["Modified", "Created", "Accessed", "Owner", "Group"] {
                        key(ui, k);
                        ui.label(LOADING);
                        ui.end_row();
                    }
                } else if n == 1
                    && let Some(e) = ok.first().and_then(|i| i.entry.as_ref())
                {
                    if let Some(t) = &e.link_target {
                        key(ui, "Link target");
                        ui.label(t.display().to_string());
                        ui.end_row();
                    }
                    key(ui, "Modified");
                    ui.label(fmt_time(e.modified, &date_fmt));
                    ui.end_row();
                    key(ui, "Created");
                    ui.label(fmt_time(e.created, &date_fmt));
                    ui.end_row();
                    key(ui, "Accessed");
                    ui.label(fmt_time(e.accessed, &date_fmt));
                    ui.end_row();
                    key(ui, "Owner");
                    ui.label(format!("{} ({})", ok[0].owner, e.uid));
                    ui.end_row();
                    key(ui, "Group");
                    ui.label(format!("{} ({})", ok[0].group, e.gid));
                    ui.end_row();
                }
            });
        if loading {
            ui.add_space(6.0);
            ui.horizontal(|ui| {
                ui.label(RichText::new("Permissions").strong().color(theme.text));
                ui.add(egui::Spinner::new().size(12.0).color(theme.text_dim));
            });
        }
        if !ok.is_empty() {
            ui.add_space(6.0);
            ui.label(RichText::new("Permissions").strong().color(theme.text));
            egui::Grid::new(id.with("perm"))
                .striped(false)
                .num_columns(4)
                .spacing([16.0, 3.0])
                .show(ui, |ui| {
                    ui.label("");
                    let rights = ["Read", "Write", "Execute"];
                    for h in rights {
                        ui.label(RichText::new(h).small().color(theme.text_dim));
                    }
                    ui.end_row();
                    for (row, who) in ["Owner", "Group", "Others"].iter().enumerate() {
                        ui.label(RichText::new(*who).color(theme.text_dim));
                        for (col, right) in rights.iter().enumerate() {
                            let bit = 1u32 << (8 - (row * 3 + col));
                            let set = ok
                                .iter()
                                .filter(|i| i.entry.as_ref().unwrap().mode & bit != 0)
                                .count();
                            let mut v = set == ok.len();
                            let mixed = set > 0 && set < ok.len();
                            if ui
                                .add(egui::Checkbox::without_text(&mut v).indeterminate(mixed))
                                .named(&format!("{who}: {right}"))
                                .changed()
                            {
                                chmod = Some((bit, v));
                            }
                        }
                        ui.end_row();
                    }
                });
            if n == 1 {
                let mode = ok[0].entry.as_ref().unwrap().mode;
                ui.label(
                    RichText::new(format!("{:04o}  {}", mode, mode_string(mode)))
                        .monospace()
                        .color(theme.text_dim),
                );
            }
        }
        if let Some(e) = &s.chmod_error {
            let text = no_lone_word_in(
                ui,
                &format!("{} {e}", ph::WARNING_CIRCLE),
                egui::TextStyle::Body,
            );
            ui.colored_label(theme.error, text);
        }
        ui.add_space(10.0);
        button_row(ui, |ui| {
            if ui
                .add(accent_button("Close", theme.accent, theme.on_accent))
                .clicked()
            {
                close = true;
            }
        });
    });
    if let Some((bit, on)) = chmod {
        let mut errors = Vec::new();
        for it in s.items.iter_mut().flatten() {
            let Some(e) = it.entry.as_mut() else { continue };
            match switch_permission(e, bit, on) {
                Ok(mode) => e.mode = mode,
                Err(err) => errors.push(format!("{}: {err}", it.path.display())),
            }
        }
        s.chmod_error = (!errors.is_empty()).then(|| errors.join("\n"));
    }
    !(close || outside)
}

/// Give the item that `shown` was made from one more or one less permission, but not another item that
/// has its name by now. Returns the permissions it has then.
fn switch_permission(shown: &Entry, bit: u32, on: bool) -> std::io::Result<u32> {
    use std::os::fd::AsRawFd;
    use std::os::unix::fs::{MetadataExt, OpenOptionsExt, PermissionsExt};
    let item = std::fs::File::options()
        .read(true)
        .custom_flags(libc::O_PATH)
        .open(&shown.path)?;
    let now = item.metadata()?;
    if (now.dev(), now.ino()) != shown.dev_ino {
        return Err(std::io::Error::other(
            "This is another item than before; open Properties again",
        ));
    }
    let mode = now.mode() & 0o7777;
    let mode = if on { mode | bit } else { mode & !bit };
    let path = format!("/proc/self/fd/{}", item.as_raw_fd());
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode))?;
    Ok(mode)
}

fn mode_string(mode: u32) -> String {
    let mut s = String::new();
    for i in (0..9).rev() {
        let c = ['x', 'w', 'r'][i % 3];
        s.push(if mode & (1 << i) != 0 { c } else { '-' });
    }
    s
}

fn group_digits(n: u64) -> String {
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i).is_multiple_of(3) {
            out.push(',');
        }
        out.push(c);
    }
    out
}

// ------------------------------------------------------------------ Open With

type AppList = Arc<Vec<DesktopApp>>;

struct OpenWithSession {
    /// (MIME type, matching apps) once the background loader is done.
    apps: Option<(String, AppList)>,
    apps_pending: Pending<(String, AppList)>,
    all: Option<AppList>,
    all_pending: Option<Pending<AppList>>,
    selected: usize,
    just_opened: bool,
    scroll: bool,
    fuzzy: Fuzzy,
}

impl OpenWithSession {
    fn poll(&mut self) {
        if self.apps.is_none() {
            self.apps = self.apps_pending.lock().take();
        }
        if self.all.is_none()
            && let Some(p) = &self.all_pending
        {
            self.all = p.lock().take();
        }
    }
}

fn open_with(
    ctx: &egui::Context,
    sh: &mut Shared,
    paths: &[PathBuf],
    show_all: &mut bool,
    filter: &mut String,
) -> bool {
    let theme = sh.theme.clone();
    let id = Id::new("filespace_open_with");
    // MIME sniffing and the desktop-entry database load happen off the UI thread
    let first_path = paths.first().cloned();
    let sess = session(ctx, id.with(paths), || OpenWithSession {
        apps: None,
        apps_pending: spawn_loader(ctx, "open-with", move || {
            launch::refresh_apps();
            let mime = first_path.map(|p| launch::mime_of(&p)).unwrap_or_default();
            let apps = Arc::new(launch::apps_for_mime(&mime));
            (mime, apps)
        }),
        all: None,
        all_pending: None,
        selected: 0,
        just_opened: true,
        scroll: true,
        fuzzy: Fuzzy::default(),
    });
    let mut s = sess.lock();
    if *show_all && s.all_pending.is_none() {
        s.all_pending = Some(spawn_loader(ctx, "open-with-all", || {
            launch::refresh_apps();
            Arc::new(launch::all_apps())
        }));
    }
    s.poll();
    let loading = if *show_all {
        s.all.is_none()
    } else {
        s.apps.is_none()
    };
    let mime = s
        .apps
        .as_ref()
        .map(|(m, _)| m.clone())
        .unwrap_or_else(|| LOADING.to_string());
    let source: AppList = if *show_all {
        s.all.clone().unwrap_or_default()
    } else {
        s.apps.as_ref().map(|(_, a)| a.clone()).unwrap_or_default()
    };
    let q = filter.trim().to_string();
    let mut rows: Vec<(usize, Vec<usize>)> = Vec::new();
    for (i, a) in source.iter().enumerate() {
        if q.is_empty() {
            rows.push((i, vec![]));
        } else if let Some((_, hl)) = s.fuzzy.indices(&q, &a.name) {
            rows.push((i, hl));
        } else if s.fuzzy.score(&q, &a.id).is_some() {
            rows.push((i, vec![]));
        }
    }
    let mut sel = s.selected;
    let keys = palette::list_keys(ctx, &mut sel, rows.len());
    s.selected = sel;
    if keys.moved {
        s.scroll = true;
    }
    if keys.escape {
        return false;
    }
    let mut chosen: Option<String> = None;
    if keys.accept.is_some() {
        chosen = rows.get(s.selected).map(|(i, _)| source[*i].id.clone());
    }
    let first = std::mem::replace(&mut s.just_opened, false);
    let scroll = std::mem::replace(&mut s.scroll, false);
    let mut toggled = false;
    let (_, outside) = palette::popup_shell(ctx, id, &theme, 520.0, |ui| {
        let what = if paths.len() == 1 {
            paths[0]
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default()
        } else {
            format!("{} files", paths.len())
        };
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            ui.label(
                RichText::new(format!("Open {what} with…"))
                    .strong()
                    .color(theme.text),
            );
            ui.label(RichText::new(&mime).small().color(theme.text_dim));
        });
        let r = palette::search_field(
            ui,
            &theme,
            id.with("q"),
            filter,
            "Filter applications…",
            first,
        );
        palette::keep_focus(&r);
        if r.changed() {
            s.selected = 0;
            s.scroll = true;
        }
        palette::list_area(ui, "open_with_list", palette::max_list_height(ctx), |ui| {
            if rows.is_empty() {
                let msg = if loading {
                    "Loading applications…"
                } else if source.is_empty() && !*show_all {
                    "No applications registered for this type — try \"Show all applications\""
                } else {
                    "No matches"
                };
                palette::no_matches_row(ui, &theme, msg);
            }
            let body = egui::TextStyle::Body.resolve(ui.style());
            let small = egui::TextStyle::Small.resolve(ui.style());
            for (ri, (i, hl)) in rows.iter().enumerate() {
                let a = &source[*i];
                let selected = ri == s.selected;
                let (resp, rect) =
                    palette::list_row(ui, &theme, (&a.id, &a.name), selected, 26.0, scroll);
                let (text, dim) = row_colors(&theme, selected);
                ui.painter().text(
                    egui::pos2(rect.left() + 16.0, rect.center().y),
                    egui::Align2::CENTER_CENTER,
                    if a.terminal {
                        ph::TERMINAL_WINDOW
                    } else {
                        ph::APP_WINDOW
                    },
                    body.clone(),
                    dim,
                );
                let mut right = rect.right() - 8.0;
                if a.is_default {
                    right = palette::paint_chip(ui, &theme, right, rect.center().y, "default", dim)
                        - 6.0;
                }
                let x1 = rect.left() + 32.0;
                let hlc = if selected {
                    theme.selection_text
                } else {
                    theme.accent
                };
                let lr = palette::paint_job_centered(
                    ui,
                    &resp,
                    rect,
                    x1,
                    palette::highlight_job(&a.name, hl, body.clone(), text, hlc),
                    (right - x1) * 0.6,
                );
                palette::paint_job_centered(
                    ui,
                    &resp,
                    rect,
                    lr.right() + 10.0,
                    palette::plain_job(&a.id, small.clone(), dim),
                    right - lr.right() - 16.0,
                );
                if resp.clicked() {
                    chosen = Some(a.id.clone());
                }
            }
        });
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            if ui.checkbox(show_all, "Show all applications").changed() {
                toggled = true;
            }
        });
        palette::key_hints(
            ui,
            &theme,
            &[
                ("Up Down", "navigate"),
                ("Enter", "open"),
                ("Escape", "dismiss"),
            ],
        );
    });
    if toggled {
        s.selected = 0;
        s.scroll = true;
    }
    if let Some(desktop_id) = chosen {
        sh.act(Action::OpenWithApp {
            paths: paths.to_vec(),
            desktop_id,
        });
        return false;
    }
    !outside
}

// ------------------------------------------------------------------ Search Tabs

struct TabRow {
    title: String,
    path: PathBuf,
    /// (panel, index) for open tabs; None for closed ones.
    open: Option<(crate::workspace::PanelId, usize)>,
    panel_no: usize,
    active: bool,
    hl: Vec<usize>,
}

struct FuzzySession {
    fuzzy: Fuzzy,
    scroll: bool,
    filter: String,
    selected: usize,
    just_opened: bool,
}

fn fuzzy_session(ctx: &egui::Context, id: Id) -> Arc<Mutex<FuzzySession>> {
    session(ctx, id, || FuzzySession {
        fuzzy: Fuzzy::default(),
        scroll: true,
        filter: String::new(),
        selected: 0,
        just_opened: true,
    })
}

fn search_tabs(
    ctx: &egui::Context,
    sh: &mut Shared,
    ws: &Workspace,
    text: &mut String,
    selected: &mut usize,
    just_opened: &mut bool,
) -> bool {
    let theme = sh.theme.clone();
    let id = Id::new("filespace_search_tabs");
    let sess = fuzzy_session(ctx, id);
    let mut s = sess.lock();
    let q = text.trim().to_string();
    let mut rows: Vec<TabRow> = Vec::new();
    for (pn, pid) in ws.panel_order().iter().enumerate() {
        let Some(p) = ws.panel(*pid) else { continue };
        for (i, t) in p.tabs.iter().enumerate() {
            rows.push(TabRow {
                title: t.title(),
                path: t.location.clone(),
                open: Some((p.id, i)),
                panel_no: pn + 1,
                active: ws.focused == p.id && p.active == i,
                hl: vec![],
            });
        }
    }
    let mut seen: Vec<PathBuf> = Vec::new();
    for c in ws.closed_tabs.iter().rev() {
        if seen.contains(&c.location) {
            continue;
        }
        seen.push(c.location.clone());
        let title = c
            .location
            .file_name()
            .map(|n| n.to_string_lossy().into_owned())
            .unwrap_or_else(|| c.location.display().to_string());
        rows.push(TabRow {
            title,
            path: c.location.clone(),
            open: None,
            panel_no: 0,
            active: false,
            hl: vec![],
        });
    }
    if !q.is_empty() {
        let mut scored: Vec<(u32, TabRow)> = Vec::new();
        for mut r in rows {
            let shown = display_path(&r.path);
            if let Some((sc, hl)) = palette::best_score(&mut s.fuzzy, &q, &r.title, &[&shown]) {
                r.hl = hl;
                scored.push((sc + if r.open.is_some() { 1 } else { 0 }, r));
            }
        }
        scored.sort_by_key(|row| std::cmp::Reverse(row.0));
        rows = scored.into_iter().map(|(_, r)| r).collect();
    }
    let keys = palette::list_keys(ctx, selected, rows.len());
    if keys.moved {
        s.scroll = true;
    }
    if keys.escape {
        return false;
    }
    let mut chosen: Option<usize> = None;
    if keys.accept.is_some() && *selected < rows.len() {
        chosen = Some(*selected);
    }
    let first = std::mem::replace(just_opened, false);
    let scroll = std::mem::replace(&mut s.scroll, false);
    let (_, outside) = palette::popup_shell(ctx, id, &theme, palette::POPUP_WIDTH, |ui| {
        let r = palette::search_field_with_icon(
            ui,
            &theme,
            id.with("q"),
            text,
            "Search open and closed tabs…",
            first,
            ph::TABS,
        );
        palette::keep_focus(&r);
        if r.changed() {
            *selected = 0;
            s.scroll = true;
        }
        palette::list_area(
            ui,
            "search_tabs_list",
            palette::max_list_height(ctx),
            |ui| {
                if rows.is_empty() {
                    palette::no_matches_row(ui, &theme, "No matches");
                }
                let body = egui::TextStyle::Body.resolve(ui.style());
                let small = egui::TextStyle::Small.resolve(ui.style());
                for (i, r) in rows.iter().enumerate() {
                    let sel = i == *selected;
                    let (resp, rect) = palette::list_row(
                        ui,
                        &theme,
                        ((r.open, &r.path), &r.title),
                        sel,
                        26.0,
                        scroll,
                    );
                    let (text_c, dim) = row_colors(&theme, sel);
                    let glyph = if r.open.is_some() {
                        ph::FOLDER
                    } else {
                        ph::CLOCK_COUNTER_CLOCKWISE
                    };
                    ui.painter().text(
                        egui::pos2(rect.left() + 16.0, rect.center().y),
                        egui::Align2::CENTER_CENTER,
                        glyph,
                        body.clone(),
                        if sel {
                            theme.selection_text
                        } else if r.open.is_some() {
                            theme.folder
                        } else {
                            theme.text_dim
                        },
                    );
                    let tag = match r.open {
                        Some(_) if r.active => format!("Panel {} · current", r.panel_no),
                        Some(_) => format!("Panel {}", r.panel_no),
                        None => "closed".to_string(),
                    };
                    let path = display_path(&r.path);
                    let resp = resp.described(&format!("{tag}, {path}"));
                    let right = palette::paint_chip(
                        ui,
                        &theme,
                        rect.right() - 8.0,
                        rect.center().y,
                        &tag,
                        dim,
                    ) - 8.0;
                    let x1 = rect.left() + 32.0;
                    let hlc = if sel {
                        theme.selection_text
                    } else {
                        theme.accent
                    };
                    let title_c = if r.open.is_some() { text_c } else { dim };
                    let lr = palette::paint_job_centered(
                        ui,
                        &resp,
                        rect,
                        x1,
                        palette::highlight_job(&r.title, &r.hl, body.clone(), title_c, hlc),
                        (right - x1) * 0.5,
                    );
                    palette::paint_job_centered(
                        ui,
                        &resp,
                        rect,
                        lr.right() + 10.0,
                        palette::plain_job(&path, small.clone(), dim),
                        right - lr.right() - 14.0,
                    );
                    if resp.clicked() {
                        chosen = Some(i);
                    }
                }
            },
        );
        palette::key_hints(
            ui,
            &theme,
            &[
                ("Up Down", "navigate"),
                ("Enter", "switch"),
                ("Escape", "dismiss"),
            ],
        );
    });
    if let Some(i) = chosen {
        let r = &rows[i];
        match r.open {
            Some((panel, index)) => sh.act(Action::ActivateTab { panel, index }),
            None => sh.act(Action::Navigate {
                tab: None,
                path: r.path.clone(),
                dest: Destination::NewTab,
            }),
        }
        return false;
    }
    !outside
}

// ------------------------------------------------------------------ Layouts

fn layouts(ctx: &egui::Context, sh: &mut Shared, selected: &mut usize) -> bool {
    let theme = sh.theme.clone();
    let id = Id::new("filespace_layouts");
    let sess = fuzzy_session(ctx, id);
    let mut s = sess.lock();
    let q = s.filter.trim().to_string();
    let mut rows: Vec<(String, String, Vec<usize>)> = Vec::new();
    for (name, l) in sh.user.layouts.iter() {
        let tabs: usize = l.panels.iter().map(|p| p.tabs.len()).sum();
        let detail = format!(
            "{} panel{}, {} tab{}",
            l.panels.len(),
            plural(l.panels.len()),
            tabs,
            plural(tabs)
        );
        if q.is_empty() {
            rows.push((name.clone(), detail, vec![]));
        } else if let Some((_, hl)) = s.fuzzy.indices(&q, name) {
            rows.push((name.clone(), detail, hl));
        }
    }
    let keys = palette::list_keys(ctx, selected, rows.len());
    if keys.moved {
        s.scroll = true;
    }
    if keys.escape {
        return false;
    }
    let mut chosen: Option<String> = None;
    if keys.accept.is_some() {
        chosen = rows.get(*selected).map(|r| r.0.clone());
    }
    let first = std::mem::replace(&mut s.just_opened, false);
    let scroll = std::mem::replace(&mut s.scroll, false);
    let mut save_new = false;
    let mut delete: Option<String> = None;
    let (_, outside) = palette::popup_shell(ctx, id, &theme, 520.0, |ui| {
        let FuzzySession { filter, .. } = &mut *s;
        let r = palette::search_field_with_icon(
            ui,
            &theme,
            id.with("q"),
            filter,
            "Load a saved layout…",
            first,
            ph::SQUARES_FOUR,
        );
        palette::keep_focus(&r);
        if r.changed() {
            *selected = 0;
            s.scroll = true;
        }
        palette::list_area(ui, "layouts_list", palette::max_list_height(ctx), |ui| {
            if rows.is_empty() {
                let msg = if sh.user.layouts.is_empty() {
                    "No saved layouts yet"
                } else {
                    "No matches"
                };
                palette::no_matches_row(ui, &theme, msg);
            }
            let body = egui::TextStyle::Body.resolve(ui.style());
            let small = egui::TextStyle::Small.resolve(ui.style());
            for (i, (name, detail, hl)) in rows.iter().enumerate() {
                let sel = i == *selected;
                let (resp, rect) = palette::list_row(ui, &theme, (name, name), sel, 26.0, scroll);
                let (text_c, dim) = row_colors(&theme, sel);
                ui.painter().text(
                    egui::pos2(rect.left() + 16.0, rect.center().y),
                    egui::Align2::CENTER_CENTER,
                    ph::SQUARES_FOUR,
                    body.clone(),
                    dim,
                );
                let x1 = rect.left() + 32.0;
                let hlc = if sel {
                    theme.selection_text
                } else {
                    theme.accent
                };
                let lr = palette::paint_job_centered(
                    ui,
                    &resp,
                    rect,
                    x1,
                    palette::highlight_job(name, hl, body.clone(), text_c, hlc),
                    rect.width() * 0.5,
                );
                palette::paint_job_centered(
                    ui,
                    &resp,
                    rect,
                    lr.right() + 10.0,
                    palette::plain_job(detail, small.clone(), dim),
                    rect.right() - lr.right() - 18.0,
                );
                if resp.clicked() {
                    chosen = Some(name.clone());
                }
            }
        });
        ui.horizontal(|ui| {
            ui.add_space(6.0);
            if ui
                .button(format!("{} Save current layout…", ph::PLUS))
                .clicked()
            {
                save_new = true;
            }
            if let Some(name) = rows.get(*selected).map(|r| r.0.clone())
                && ui
                    .button(format!("{} Delete \"{name}\"", ph::TRASH))
                    .clicked()
            {
                delete = Some(name);
            }
        });
        palette::key_hints(
            ui,
            &theme,
            &[
                ("Up Down", "navigate"),
                ("Enter", "load"),
                ("Escape", "dismiss"),
            ],
        );
    });
    if let Some(name) = delete {
        sh.act(Action::DeleteLayout(name));
        *selected = 0;
    }
    if save_new {
        *sh.open_popup = Some(Popup::Dialog(Dialog::Prompt {
            title: "Save Layout".into(),
            text: String::new(),
            kind: PromptKind::SaveLayout,
            just_opened: true,
        }));
        return false;
    }
    if let Some(name) = chosen {
        sh.act(Action::LoadLayout(name));
        return false;
    }
    !outside
}

fn plural(n: usize) -> &'static str {
    if n == 1 { "" } else { "s" }
}

// ------------------------------------------------------------------ New Document

/// Flatten the template tree into ("Folder › Name", path) pairs.
pub fn flatten_templates(nodes: &[TemplateNode]) -> Vec<(String, PathBuf)> {
    fn walk(nodes: &[TemplateNode], prefix: &str, out: &mut Vec<(String, PathBuf)>) {
        for n in nodes {
            let label = if prefix.is_empty() {
                n.label.clone()
            } else {
                format!("{prefix} › {}", n.label)
            };
            if n.is_dir {
                walk(&n.children, &label, out);
            } else {
                out.push((label, n.path.clone()));
            }
        }
    }
    let mut out = Vec::new();
    walk(nodes, "", &mut out);
    out
}

fn new_document(ctx: &egui::Context, sh: &mut Shared, dir: &Path) -> bool {
    let theme = sh.theme.clone();
    let id = Id::new("filespace_new_document");
    let sess = fuzzy_session(ctx, id);
    let mut s = sess.lock();
    let all = flatten_templates(sh.templates);
    let q = s.filter.trim().to_string();
    // row 0 is always "Empty File" (template None)
    let mut rows: Vec<(String, Option<PathBuf>, Vec<usize>)> = Vec::new();
    if q.is_empty() || s.fuzzy.score(&q, "Empty File").is_some() {
        let hl = if q.is_empty() {
            vec![]
        } else {
            s.fuzzy
                .indices(&q, "Empty File")
                .map(|x| x.1)
                .unwrap_or_default()
        };
        rows.push(("Empty File".into(), None, hl));
    }
    for (label, path) in &all {
        if q.is_empty() {
            rows.push((label.clone(), Some(path.clone()), vec![]));
        } else if let Some((_, hl)) = s.fuzzy.indices(&q, label) {
            rows.push((label.clone(), Some(path.clone()), hl));
        }
    }
    let mut sel = s.selected;
    let keys = palette::list_keys(ctx, &mut sel, rows.len());
    s.selected = sel;
    if keys.moved {
        s.scroll = true;
    }
    if keys.escape {
        return false;
    }
    let mut chosen: Option<Option<PathBuf>> = None;
    if keys.accept.is_some() {
        chosen = rows.get(s.selected).map(|r| r.1.clone());
    }
    let first = std::mem::replace(&mut s.just_opened, false);
    let scroll = std::mem::replace(&mut s.scroll, false);
    let mut open_folder = false;
    let (_, outside) = palette::popup_shell(ctx, id, &theme, 520.0, |ui| {
        let selected = s.selected;
        let FuzzySession {
            filter,
            selected: sel_mut,
            scroll: scroll_mut,
            ..
        } = &mut *s;
        let r = palette::search_field_with_icon(
            ui,
            &theme,
            id.with("q"),
            filter,
            "New document from template…",
            first,
            ph::FILE_PLUS,
        );
        palette::keep_focus(&r);
        if r.changed() {
            *sel_mut = 0;
            *scroll_mut = true;
        }
        ui.horizontal(|ui| {
            ui.add_space(8.0);
            ui.label(
                RichText::new(format!("in {}", display_path(dir)))
                    .small()
                    .color(theme.text_dim),
            );
        });
        palette::list_area(ui, "new_doc_list", palette::max_list_height(ctx), |ui| {
            if rows.is_empty() {
                palette::no_matches_row(ui, &theme, "No matches");
            }
            let body = egui::TextStyle::Body.resolve(ui.style());
            for (i, (label, path, hl)) in rows.iter().enumerate() {
                let sel = i == selected;
                let (resp, rect) =
                    palette::list_row(ui, &theme, ((label, path), label), sel, 26.0, scroll);
                let (text_c, _) = row_colors(&theme, sel);
                let (glyph, color) = match path {
                    Some(p) => icons::icon_for(&crate::ui::goto::fake_entry(p, false), &theme),
                    None => (ph::FILE_DASHED, theme.text_dim),
                };
                ui.painter().text(
                    egui::pos2(rect.left() + 16.0, rect.center().y),
                    egui::Align2::CENTER_CENTER,
                    glyph,
                    body.clone(),
                    if sel { theme.selection_text } else { color },
                );
                let hlc = if sel {
                    theme.selection_text
                } else {
                    theme.accent
                };
                palette::paint_job_centered(
                    ui,
                    &resp,
                    rect,
                    rect.left() + 32.0,
                    palette::highlight_job(label, hl, body.clone(), text_c, hlc),
                    rect.width() - 40.0,
                );
                if resp.clicked() {
                    chosen = Some(path.clone());
                }
            }
        });
        if all.is_empty() {
            ui.add_space(4.0);
            ui.vertical_centered(|ui| {
                let how = no_lone_word_in(
                    ui,
                    "Put files in ~/Templates to see them here",
                    egui::TextStyle::Body,
                );
                ui.label(RichText::new(how).color(theme.text_dim));
                let open = format!("{} Open Templates Folder", ph::FOLDER_OPEN);
                let shown = on_button(ui, &open);
                if ui.button(shown).called(&open).clicked() {
                    open_folder = true;
                }
            });
            ui.add_space(4.0);
        }
        palette::key_hints(
            ui,
            &theme,
            &[
                ("Up Down", "navigate"),
                ("Enter", "create"),
                ("Escape", "dismiss"),
            ],
        );
    });
    if open_folder {
        sh.run(CommandId::OpenTemplatesFolder);
        return false;
    }
    match chosen {
        Some(Some(template)) => {
            sh.act(Action::CreateFromTemplate {
                template,
                dir: dir.to_path_buf(),
            });
            false
        }
        Some(None) => {
            *sh.open_popup = Some(Popup::Dialog(Dialog::Prompt {
                title: "New Empty File".into(),
                text: "New File".into(),
                kind: PromptKind::NewFile {
                    dir: dir.to_path_buf(),
                },
                just_opened: true,
            }));
            false
        }
        None => !outside,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn together(text: &str) -> String {
        in_each_line(text, |line| {
            last_two_words(line).map(|words| join(line, &words))
        })
    }

    #[test]
    fn the_last_two_words_of_a_line_stay_together() {
        for (text, kept) in [
            ("one two three", "one two\u{a0}three"),
            ("one two\nthree four", "one\u{a0}two\nthree\u{a0}four"),
            ("one", "one"),
            ("", ""),
            ("one two ", "one\u{a0}two "),
            // (an icon isn't a word)
            ("\u{e270}  Appearance", "\u{e270}  Appearance"),
            ("\u{e270}  Cache & more", "\u{e270}  Cache &\u{a0}more"),
            ("one two  (three)", "one two\u{a0}\u{a0}(three)"),
            (
                "Show bookmarks/places/drives first",
                "Show bookmarks/places/drives\u{a0}first",
            ),
        ] {
            assert_eq!(together(text), kept);
        }
        // (they would need a line of their own, or be cut in the middle)
        let long = "Delete “the long name of a file-with-a-very-very-long-end.txt”";
        assert_eq!(together(long), long);
    }

    #[test]
    fn words_wider_than_a_tooltip_stay_apart() {
        let ctx = egui::Context::default();
        let name = "one MMMMMMMMMM WWWWWWWWWW";
        for (size, kept) in [(13., together(name)), (32., name.to_owned())] {
            ctx.global_style_mut(|style| {
                let body = egui::FontId::proportional(size);
                style.text_styles.insert(egui::TextStyle::Body, body);
            });
            let mut shown = String::new();
            let mut output = ctx.run_ui(Default::default(), |_| shown = no_lone_word(&ctx, name));
            output.textures_delta.clear();
            assert_eq!(shown, kept, "{size}");
        }
    }

    #[test]
    fn a_path_is_not_cut_in_the_name_of_the_file() {
        for (size, name) in [
            (13., "Financial Report.pdf"),
            (13., "Report.pdf"),
            (13., "a_folder-with.all/"),
            (13., "Report.pdf "),
            (13., "Financial- Report.pdf"),
            (13., "Screenshot_2027-01-01 12-00.png"),
            (26., "Financial Report.pdf"),
            (26., "Report.pdf"),
            (26., "Report.pdf "),
            (26., "Financial- Report.pdf"),
        ] {
            let ctx = egui::Context::default();
            let font = egui::FontId::proportional(size);
            ctx.global_style_mut(|style| {
                style
                    .text_styles
                    .insert(egui::TextStyle::Body, font.clone());
            });
            let mut moved = 0;
            // (an `x` is further away from the next one than its width says)
            let folders = ["projects/pictures/", "x"];
            let folders = folders.map(|folder| (5..110).map(move |count| (folder, count)));
            for (folder, count) in folders.into_iter().flatten() {
                let folder: String = folder.chars().cycle().take(count).collect();
                let path = format!("/home/somebody/{folder}/{name}");
                let mut last = String::new();
                let mut output = ctx.run_ui(Default::default(), |ui| {
                    let room = ui.spacing().tooltip_width;
                    let text = no_lone_word(ui.ctx(), &path);
                    moved += usize::from(text.contains('\n'));
                    let color = egui::Color32::WHITE;
                    let text = ui.painter().layout(text, font.clone(), color, room);
                    let row = text.rows.last().unwrap();
                    last = row.glyphs.iter().map(|glyph| glyph.chr).collect();
                });
                output.textures_delta.clear();
                let last = last.replace('\u{a0}', " ");
                assert!(last.ends_with(name), "{size} {count}: {last}");
            }
            assert!((1..90).contains(&moved), "{size} {name}: {moved}");
        }
    }

    #[test]
    fn even_lines_have_no_cut_words() {
        let ctx = egui::Context::default();
        for width in 100..400 {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                ui.set_max_width(width as f32);
                let text = "Filespace shows media only. A computer, another address.";
                let text = even_text(ui, text, egui::TextStyle::Heading, egui::Color32::WHITE);
                for rows in text.rows.windows(2) {
                    let end = rows[0].glyphs.last().unwrap().chr;
                    assert!(end == ' ', "{width}: cut after {end}");
                }
            });
            output.textures_delta.clear();
        }
    }

    #[test]
    fn words_stay_together_where_there_is_room() {
        let ctx = egui::Context::default();
        let lone = |text: &str, width: f32| {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                ui.set_max_width(width);
                ui.label(text);
            });
            output.textures_delta.clear();
            bad_last_lines(&output.shapes)
        };
        let text = "These are some words that wrap";
        let widths = || (40..250).map(|width| width as f32);
        assert!(widths().any(|width| lone(text, width) == [text]));
        // (in the narrowest of them, they would be cut in the middle)
        assert!(widths().any(|width| !lone(&together(text), width).is_empty()));
        for width in widths() {
            let mut output = ctx.run_ui(Default::default(), |ui| {
                ui.set_max_width(width);
                ui.label(no_lone_word_in(ui, text, egui::TextStyle::Body));
            });
            output.textures_delta.clear();
            assert!(bad_last_lines(&output.shapes).is_empty(), "{width}");
        }
        assert!(lone("one\ntwo", 200.).is_empty());
        // (the same if there are no other words)
        let pair = together("Delete permanently");
        assert!(lone(&pair, 250.).is_empty());
        assert_eq!(lone(&pair, 60.), [pair.as_str()]);
        // (a line may end at the dash)
        let pair = together("Left-handed people");
        assert!(widths().any(|width| !lone(&pair, width).is_empty()));
        assert!(lone(&pair, 90.).is_empty());
        // (in another paragraph than the last one)
        let two = format!("{text}\nand more");
        assert!(widths().any(|width| lone(&two, width) == [two.as_str()]));
    }

    #[test]
    fn prompt_validation() {
        let dir = std::env::temp_dir();
        let k = PromptKind::NewFolder { dir: dir.clone() };
        assert!(validate_prompt(&k, "", &[]).is_err());
        assert!(validate_prompt(&k, "a/b", &[]).is_err());
        assert!(validate_prompt(&k, "..", &[]).is_err());
        assert!(
            validate_prompt(&k, "filespace-surely-free-name-☃", &[])
                .unwrap()
                .is_none()
        );
        assert!(
            validate_prompt(&PromptKind::SaveLayout, "x", &["x".into()])
                .unwrap()
                .is_some()
        );
    }

    #[test]
    fn compress_validation() {
        let dir = std::env::temp_dir();
        assert!(validate_compress(&dir, " ", ArchiveFormat::Zip).is_err());
        assert!(validate_compress(&dir, "a/b", ArchiveFormat::Zip).is_err());
        assert!(validate_compress(&dir, "..", ArchiveFormat::Zip).is_err());
        assert!(validate_compress(&dir, &"x".repeat(252), ArchiveFormat::Zip).is_err());
        let name = "filespace-surely-free-archive-☃";
        assert_eq!(
            validate_compress(&dir, name, ArchiveFormat::TarGz).unwrap(),
            dir.join(format!("{name}.tar.gz"))
        );
        assert_eq!(archive_file_name("x.ZIP", ArchiveFormat::Zip), "x.ZIP");
        assert_eq!(
            archive_file_name("x.zip", ArchiveFormat::TarXz),
            "x.zip.tar.xz"
        );
        assert_eq!(archive_file_name(".zip", ArchiveFormat::Zip), ".zip.zip");
        // an existing target blocks
        let taken = dir.join(format!(
            "filespace-compress-taken-{}.zip",
            std::process::id()
        ));
        std::fs::write(&taken, "").unwrap();
        let stem = taken.file_stem().unwrap().to_string_lossy().into_owned();
        assert!(validate_compress(&dir, &stem, ArchiveFormat::Zip).is_err());
        let _ = std::fs::remove_file(taken);
    }

    #[test]
    fn flatten() {
        let t = vec![TemplateNode {
            label: "Office".into(),
            path: "/t/Office".into(),
            is_dir: true,
            children: vec![TemplateNode {
                label: "Sheet".into(),
                path: "/t/Office/Sheet.ods".into(),
                is_dir: false,
                children: vec![],
            }],
        }];
        assert_eq!(
            flatten_templates(&t),
            vec![(
                "Office › Sheet".to_string(),
                PathBuf::from("/t/Office/Sheet.ods")
            )]
        );
    }

    #[test]
    fn background_loaders() {
        let ctx = egui::Context::default();
        let d = std::env::temp_dir().join(format!("filespace-dlg-load-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        std::fs::write(d.join("a.txt"), "hello").unwrap();
        let fifo = d.join("pipe");
        let c = std::ffi::CString::new(fifo.to_string_lossy().as_bytes()).unwrap();
        // SAFETY: valid NUL-terminated path.
        assert_eq!(unsafe { libc::mkfifo(c.as_ptr(), 0o600) }, 0);
        let paths = vec![d.join("a.txt"), fifo.clone(), d.join("missing")];
        let gate = Arc::new(Mutex::new(()));
        let held = gate.lock();
        let (g2, p2) = (gate.clone(), paths.clone());
        let mut sess = PropsSession {
            items: None,
            pending: spawn_loader(&ctx, "test", move || {
                let _g = g2.lock(); // simulates a slow NSS lookup / mount
                load_prop_items(&p2)
            }),
            chmod_error: None,
        };
        // the caller is never blocked: nothing yet while the loader is stuck
        sess.poll();
        assert!(sess.items.is_none());
        drop(held);
        let t = std::time::Instant::now();
        while sess.items.is_none() {
            assert!(t.elapsed() < std::time::Duration::from_secs(5));
            std::thread::sleep(std::time::Duration::from_millis(5));
            sess.poll();
        }
        let items = sess.items.unwrap();
        assert_eq!(items[0].mime, "text/plain");
        assert!(!items[0].owner.is_empty());
        assert_eq!(items[1].mime, "inode/fifo"); // FIFO: metadata only, never opened
        assert!(items[2].entry.is_none() && items[2].error.is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn permissions_are_switched_for_the_item_shown() {
        use std::fs::{Permissions, metadata, rename, set_permissions, write};
        use std::os::unix::fs::PermissionsExt;
        let temp = tempfile::tempdir().unwrap();
        let [file, link, old] = ["file", "link", "old"].map(|name| temp.path().join(name));
        let mode = |p: &PathBuf| metadata(p).unwrap().permissions().mode() & 0o7777;
        write(&file, "").unwrap();
        set_permissions(&file, Permissions::from_mode(0o644)).unwrap();
        let shown = Entry::from_path(&file).unwrap();
        // another program has changed others of them
        set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
        assert_eq!(switch_permission(&shown, 0o100, true).unwrap(), 0o700);
        assert_eq!(mode(&file), 0o700);
        // those of a link are the ones of the item it leads to
        std::os::unix::fs::symlink("file", &link).unwrap();
        let shown = Entry::from_path(&link).unwrap();
        assert_eq!(switch_permission(&shown, 0o100, false).unwrap(), 0o600);
        assert_eq!(mode(&file), 0o600);
        // another file has its name now
        rename(&file, &old).unwrap();
        write(&file, "").unwrap();
        set_permissions(&file, Permissions::from_mode(0o600)).unwrap();
        assert!(switch_permission(&shown, 0o004, true).is_err());
        assert_eq!([mode(&file), mode(&old)], [0o600; 2]);
    }

    #[test]
    fn modes() {
        assert_eq!(mode_string(0o754), "rwxr-xr--");
        assert_eq!(group_digits(1234567), "1,234,567");
    }
}
