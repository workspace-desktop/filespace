//! Batch rename (design doc 6.7): an edit session separate from the filesystem operation.
//! Each entry has original + proposed name. Tools: find/replace (optional regex-free literal),
//! remove first/last N chars, insert text at position (start/end/before extension), case
//! (lower/UPPER/Title), trim whitespace, numbering token with padding/start/step, date tokens
//! (modified/created/now with format), unique id; extension protected unless "include
//! extension" is checked. Per-row editable names with live validation (fs::ops::validate_renames)
//! and status; text-edit undo/redo of the session. Commit emits Action::RenameMany.
//!
//! The transform pipeline is always re-derived from the original names, so it is
//! deterministic: the same steps give the same preview and the same committed names.
//! Tokens usable in inserted/replacement text: `{n}` (1-based index, zero-padded to the item
//! count width), `{date}` (modified date, %Y-%m-%d), `{name}` (original name without
//! extension), `{id}` (8 hex chars derived from the original path; stable).

use crate::commands::Action;
use crate::ui::dialogs::no_lone_word_in;
use crate::ui::goto::display_path;
use crate::ui::menu;
use crate::ui::palette;
use crate::ui::tips::{Tip, name_all, tell_apart};
use crate::ui::{Shared, Theme};
use egui::{Id, Key, RichText, vec2};
use egui_phosphor::regular as ph;
use std::collections::HashMap;
use std::path::PathBuf;
use std::time::SystemTime;

// =====================================================================================
// Pipeline (pure)
// =====================================================================================

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum InsertAt {
    Start,
    End,
    /// Character index into the (stem of the) name; clamped.
    Position(usize),
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum CaseMode {
    Lower,
    Upper,
    Title,
    Sentence,
}

#[derive(Clone, Copy, Debug, PartialEq)]
pub enum DateSource {
    Modified,
    Created,
    Today,
}

#[derive(Clone, Debug, PartialEq)]
pub enum Step {
    Replace {
        find: String,
        replace: String,
        case_sensitive: bool,
    },
    Remove {
        first: usize,
        last: usize,
    },
    Insert {
        text: String,
        at: InsertAt,
    },
    Case(CaseMode),
    Trim {
        collapse: bool,
    },
    /// Inserts `template` with `{n}` = start + index*step, zero-padded to `pad` digits.
    Number {
        start: i64,
        step: i64,
        pad: usize,
        at: InsertAt,
        template: String,
    },
    /// Inserts `template` with `{date}` = the chosen date formatted with `format` (chrono).
    Date {
        source: DateSource,
        format: String,
        at: InsertAt,
        template: String,
    },
}

impl Step {
    pub fn title(&self) -> &'static str {
        match self {
            Step::Replace { .. } => "Find & Replace",
            Step::Remove { .. } => "Remove",
            Step::Insert { .. } => "Insert",
            Step::Case(_) => "Case",
            Step::Trim { .. } => "Trim",
            Step::Number { .. } => "Number",
            Step::Date { .. } => "Date",
        }
    }
}

/// Per-item inputs for tokens.
#[derive(Clone, Debug)]
pub struct TokenCtx {
    pub index: usize,
    pub total: usize,
    pub modified: Option<SystemTime>,
    pub created: Option<SystemTime>,
    /// Fixed when the session starts so previews and commit agree.
    pub now: SystemTime,
    /// Original name without extension.
    pub stem: String,
    /// Stable per-item id source (hash of the original path).
    pub id: u64,
}

impl TokenCtx {
    #[cfg(test)]
    pub fn simple(index: usize, total: usize) -> TokenCtx {
        TokenCtx {
            index,
            total,
            modified: None,
            created: None,
            now: SystemTime::UNIX_EPOCH,
            stem: String::new(),
            id: 0,
        }
    }
}

/// Split "name.ext" into ("name", ".ext"); dotfiles and names without a dot have no extension.
pub fn split_ext(name: &str) -> (&str, &str) {
    match name.rfind('.') {
        Some(i) if i > 0 && i + 1 < name.len() => (&name[..i], &name[i..]),
        _ => (name, ""),
    }
}

/// FNV-1a 64-bit (stable across runs, unlike `DefaultHasher`).
pub fn stable_hash(bytes: &[u8]) -> u64 {
    let mut h: u64 = 0xcbf2_9ce4_8422_2325;
    for b in bytes {
        h ^= *b as u64;
        h = h.wrapping_mul(0x0100_0000_01b3);
    }
    h
}

fn fmt_date(t: Option<SystemTime>, fmt: &str) -> String {
    use std::fmt::Write;
    let Some(t) = t else { return String::new() };
    let dt: chrono::DateTime<chrono::Local> = t.into();
    let mut s = String::new();
    if write!(s, "{}", dt.format(fmt)).is_err() {
        s.clear();
    }
    s
}

fn pad_num(v: i64, pad: usize) -> String {
    if v < 0 {
        format!("-{:0pad$}", -v, pad = pad)
    } else {
        format!("{:0pad$}", v, pad = pad)
    }
}

/// Expand `{n}`, `{date}`, `{name}`, `{id}` in `text`.
pub fn expand_tokens(text: &str, ctx: &TokenCtx) -> String {
    if !text.contains('{') {
        return text.to_string();
    }
    let width = ctx.total.max(1).to_string().len();
    text.replace("{n}", &pad_num(ctx.index as i64 + 1, width))
        .replace("{date}", &fmt_date(ctx.modified, "%Y-%m-%d"))
        .replace("{name}", &ctx.stem)
        .replace(
            "{id}",
            &format!("{:08x}", ctx.id as u32 ^ (ctx.id >> 32) as u32),
        )
}

fn insert_at(s: &str, text: &str, at: InsertAt) -> String {
    match at {
        InsertAt::Start => format!("{text}{s}"),
        InsertAt::End => format!("{s}{text}"),
        InsertAt::Position(p) => {
            let byte = s.char_indices().nth(p).map(|(i, _)| i).unwrap_or(s.len());
            format!("{}{text}{}", &s[..byte], &s[byte..])
        }
    }
}

/// Byte range of the first case-insensitive occurrence of `needle` in `hay` at or after `from`.
fn find_ci(hay: &str, needle: &str, from: usize) -> Option<(usize, usize)> {
    for (i, _) in hay[from..].char_indices() {
        let start = from + i;
        let mut h = hay[start..].char_indices();
        let mut ok = true;
        let mut end = start;
        for nc in needle.chars() {
            match h.next() {
                Some((j, hc)) if hc == nc || hc.to_lowercase().eq(nc.to_lowercase()) => {
                    end = start + j + hc.len_utf8()
                }
                _ => {
                    ok = false;
                    break;
                }
            }
        }
        if ok {
            return Some((start, end));
        }
    }
    None
}

fn replace_all(s: &str, find: &str, with: &str, case_sensitive: bool) -> String {
    if find.is_empty() {
        return s.to_string();
    }
    if case_sensitive {
        return s.replace(find, with);
    }
    let mut out = String::new();
    let mut pos = 0;
    while let Some((a, b)) = find_ci(s, find, pos) {
        out.push_str(&s[pos..a]);
        out.push_str(with);
        pos = b;
        if pos >= s.len() {
            break;
        }
    }
    out.push_str(&s[pos..]);
    out
}

fn title_case(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    let mut start = true;
    for c in s.chars() {
        if c.is_alphanumeric() {
            if start {
                out.extend(c.to_uppercase());
            } else {
                out.extend(c.to_lowercase());
            }
            start = false;
        } else {
            out.push(c);
            start = c.is_whitespace() || c == '-' || c == '_' || c == '.' || c == '(' || c == '[';
        }
    }
    out
}

fn sentence_case(s: &str) -> String {
    let lower = s.to_lowercase();
    let mut out = String::with_capacity(s.len());
    let mut done = false;
    for c in lower.chars() {
        if !done && c.is_alphabetic() {
            out.extend(c.to_uppercase());
            done = true;
        } else {
            out.push(c);
        }
    }
    out
}

/// Apply one step to `s`.
pub fn apply_step(s: &str, step: &Step, ctx: &TokenCtx) -> String {
    match step {
        Step::Replace {
            find,
            replace,
            case_sensitive,
        } => replace_all(s, find, &expand_tokens(replace, ctx), *case_sensitive),
        Step::Remove { first, last } => {
            let n = s.chars().count();
            let keep_end = n.saturating_sub(*last);
            s.chars()
                .enumerate()
                .filter(|(i, _)| *i >= *first && *i < keep_end)
                .map(|(_, c)| c)
                .collect()
        }
        Step::Insert { text, at } => insert_at(s, &expand_tokens(text, ctx), *at),
        Step::Case(CaseMode::Lower) => s.to_lowercase(),
        Step::Case(CaseMode::Upper) => s.to_uppercase(),
        Step::Case(CaseMode::Title) => title_case(s),
        Step::Case(CaseMode::Sentence) => sentence_case(s),
        Step::Trim { collapse } => {
            let t = s.trim();
            if *collapse {
                t.split_whitespace().collect::<Vec<_>>().join(" ")
            } else {
                t.to_string()
            }
        }
        Step::Number {
            start,
            step,
            pad,
            at,
            template,
        } => {
            let v = start.saturating_add(step.saturating_mul(ctx.index as i64));
            let t = template.replace("{n}", &pad_num(v, *pad));
            insert_at(s, &expand_tokens(&t, ctx), *at)
        }
        Step::Date {
            source,
            format,
            at,
            template,
        } => {
            let t = match source {
                DateSource::Modified => ctx.modified,
                DateSource::Created => ctx.created.or(ctx.modified),
                DateSource::Today => Some(ctx.now),
            };
            let d = fmt_date(t, format);
            let t = template.replace("{date}", &d);
            insert_at(s, &expand_tokens(&t, ctx), *at)
        }
    }
}

/// Run the whole pipeline on an original name. With `protect_ext`, steps only see the stem
/// of files (folders are never split).
pub fn apply_pipeline(
    original: &str,
    is_dir: bool,
    steps: &[Step],
    protect_ext: bool,
    ctx: &TokenCtx,
) -> String {
    let (stem, ext) = if protect_ext && !is_dir {
        split_ext(original)
    } else {
        (original, "")
    };
    let mut s = stem.to_string();
    for st in steps {
        s = apply_step(&s, st, ctx);
    }
    s.push_str(ext);
    s
}

// =====================================================================================
// Session state
// =====================================================================================

#[derive(Clone, Debug)]
struct ItemMeta {
    /// The name as text; lossy (U+FFFD) when `utf8` is false.
    original: String,
    /// The real name is valid UTF-8. Otherwise transforming the lossy text would replace
    /// the undecodable bytes, so such items cannot be renamed here.
    utf8: bool,
    is_dir: bool,
    modified: Option<SystemTime>,
    created: Option<SystemTime>,
    id: u64,
    /// The folder it is in, if another one has the same name. For screen readers.
    folder: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct Snapshot {
    steps: Vec<Step>,
    manual: Vec<Option<String>>,
    protect_ext: bool,
}

pub struct BatchRenameState {
    /// (original path, proposed name)
    pub items: Vec<(PathBuf, String)>,
    pub just_opened: bool,
    pub steps: Vec<Step>,
    /// Per-row manual names overriding the pipeline.
    pub manual: Vec<Option<String>>,
    /// Keep extensions out of the transforms.
    pub protect_ext: bool,
    meta: Vec<ItemMeta>,
    now: SystemTime,
    status: Vec<Option<String>>,
    validated: Vec<String>,
    undo: Vec<Snapshot>,
    redo: Vec<Snapshot>,
    last_edit: Option<String>,
}

impl BatchRenameState {
    /// Fails if a drive doesn't answer.
    pub fn new(paths: Vec<PathBuf>) -> Result<BatchRenameState, String> {
        let found = crate::fs::mounts::look(&paths, |p| std::fs::metadata(p).ok())?;
        let mut meta: Vec<ItemMeta> = paths
            .iter()
            .zip(found)
            .map(|(p, m)| ItemMeta {
                original: p
                    .file_name()
                    .map(|n| n.to_string_lossy().into_owned())
                    .unwrap_or_default(),
                utf8: p.file_name().is_none_or(|n| n.to_str().is_some()),
                is_dir: m.as_ref().is_some_and(|m| m.is_dir()),
                modified: m.as_ref().and_then(|m| m.modified().ok()),
                created: m.as_ref().and_then(|m| m.created().ok()),
                id: stable_hash(p.as_os_str().as_encoded_bytes()),
                folder: None,
            })
            .collect();
        let mut named = HashMap::<String, usize>::new();
        for m in &meta {
            *named.entry(m.original.clone()).or_default() += 1;
        }
        for (m, p) in meta.iter_mut().zip(&paths) {
            if named[&m.original] > 1 {
                m.folder = p.parent().map(display_path);
            }
        }
        let items: Vec<(PathBuf, String)> = paths
            .into_iter()
            .zip(meta.iter())
            .map(|(p, m)| (p, m.original.clone()))
            .collect();
        let n = items.len();
        let mut s = BatchRenameState {
            items,
            just_opened: true,
            steps: Vec::new(),
            manual: vec![None; n],
            protect_ext: true,
            meta,
            now: SystemTime::now(),
            status: vec![None; n],
            validated: Vec::new(),
            undo: Vec::new(),
            redo: Vec::new(),
            last_edit: None,
        };
        s.recompute();
        Ok(s)
    }

    fn ctx_for(&self, i: usize) -> TokenCtx {
        let m = &self.meta[i];
        TokenCtx {
            index: i,
            total: self.items.len(),
            modified: m.modified,
            created: m.created,
            now: self.now,
            stem: if m.is_dir {
                m.original.clone()
            } else {
                split_ext(&m.original).0.to_string()
            },
            id: m.id,
        }
    }

    /// Re-derive every proposed name from the originals and revalidate if anything changed.
    pub fn recompute(&mut self) {
        for i in 0..self.items.len() {
            let name = match &self.manual[i] {
                Some(m) => m.clone(),
                None => {
                    let ctx = self.ctx_for(i);
                    apply_pipeline(
                        &self.meta[i].original,
                        self.meta[i].is_dir,
                        &self.steps,
                        self.protect_ext,
                        &ctx,
                    )
                }
            };
            self.items[i].1 = name;
        }
        let names: Vec<String> = self.items.iter().map(|i| i.1.clone()).collect();
        if names != self.validated {
            self.status = crate::fs::ops::validate_renames(&self.items);
            self.status.resize(self.items.len(), None);
            for (i, m) in self.meta.iter().enumerate() {
                if !m.utf8 && self.items[i].1 != m.original {
                    self.status[i] = Some("This name contains bytes that are not valid text; it cannot be renamed here".into());
                }
            }
            self.validated = names;
        }
    }

    fn snapshot(&self) -> Snapshot {
        Snapshot {
            steps: self.steps.clone(),
            manual: self.manual.clone(),
            protect_ext: self.protect_ext,
        }
    }

    fn restore(&mut self, s: Snapshot) {
        self.steps = s.steps;
        self.manual = s.manual;
        self.protect_ext = s.protect_ext;
        self.last_edit = None;
    }

    /// Coalesced model edit used by native frontends, preserving the session undo contract.
    #[allow(dead_code)] // consumed by the optional GPUI binary
    pub(crate) fn edit(&mut self, key: String, change: impl FnOnce(&mut Self)) {
        let before = self.snapshot();
        change(self);
        if self.snapshot() != before {
            if self.last_edit.as_ref() != Some(&key) {
                self.undo.push(before);
                if self.undo.len() > 200 {
                    self.undo.remove(0);
                }
            }
            self.redo.clear();
            self.last_edit = Some(key);
        }
        self.recompute();
    }

    pub fn undo(&mut self) {
        if let Some(s) = self.undo.pop() {
            let cur = self.snapshot();
            self.redo.push(cur);
            self.restore(s);
        }
    }

    pub fn redo(&mut self) {
        if let Some(s) = self.redo.pop() {
            let cur = self.snapshot();
            self.undo.push(cur);
            self.restore(s);
        }
    }

    pub fn changed(&self) -> Vec<(PathBuf, String)> {
        self.items
            .iter()
            .zip(&self.meta)
            .filter(|((_, new), m)| *new != m.original)
            .map(|((p, n), _)| (p.clone(), n.clone()))
            .collect()
    }

    #[allow(dead_code)] // consumed by the optional GPUI binary
    pub(crate) fn validation_errors(&self) -> &[Option<String>] {
        &self.status
    }

    pub fn error_count(&self) -> usize {
        self.status.iter().filter(|s| s.is_some()).count()
    }
}

// =====================================================================================
// UI
// =====================================================================================

fn at_combo(
    ui: &mut egui::Ui,
    salt: &str,
    at: &mut InsertAt,
    edit: &mut Option<String>,
    key: String,
) {
    let label = |a: &InsertAt| match a {
        InsertAt::Start => "at start",
        InsertAt::End => "at end",
        InsertAt::Position(_) => "at position",
    };
    let mut v = *at;
    name_all(ui, "Where", |ui| {
        menu::combo(
            ui,
            egui::ComboBox::from_id_salt(salt)
                .selected_text(label(at))
                .width(96.0),
            |ui| {
                for o in [InsertAt::Start, InsertAt::End, InsertAt::Position(0)] {
                    let sel = std::mem::discriminant(&v) == std::mem::discriminant(&o);
                    if ui.add(menu::Row::choice(sel, label(&o))).clicked() && !sel {
                        v = o;
                    }
                }
            },
        );
    });
    if let InsertAt::Position(p) = &mut v
        && number(ui, "Position", p, 0..=255)
    {
        *edit = Some(key.clone());
    }
    if v != *at {
        *at = v;
        *edit = Some(format!("{key}.combo"));
    }
}

/// `name`: what screen readers say, and `hint`: what it shows while it is empty.
fn text_field(
    ui: &mut egui::Ui,
    name: &str,
    s: &mut String,
    (width, hint): (f32, &str),
    edit: &mut Option<String>,
    key: String,
) {
    let field = egui::TextEdit::singleline(s).desired_width(width);
    if ui.add(field.hint_text(hint)).named(name).changed() {
        *edit = Some(key);
    }
}

/// Returns whether it has changed.
fn number<N: egui::emath::Numeric>(
    ui: &mut egui::Ui,
    name: &str,
    value: &mut N,
    range: std::ops::RangeInclusive<N>,
) -> bool {
    let field = egui::DragValue::new(value).range(range);
    ui.add(field).named(name).changed()
}

/// Draw the controls of one step; sets `edit` to a coalescing key when something changed.
fn step_ui(ui: &mut egui::Ui, i: usize, step: &mut Step, theme: &Theme, edit: &mut Option<String>) {
    let k = |f: &str| format!("step{i}.{f}");
    ui.label(RichText::new(step.title()).strong().color(theme.text));
    match step {
        Step::Replace {
            find,
            replace,
            case_sensitive,
        } => {
            text_field(ui, "Find", find, (140.0, "find"), edit, k("find"));
            ui.label("→");
            let hint = (140.0, "replace with");
            text_field(ui, "Replace with", replace, hint, edit, k("replace"));
            let about = "Case sensitive";
            if ui
                .toggle_value(case_sensitive, "Aa")
                .called(about)
                .tip(about)
                .changed()
            {
                *edit = Some(k("case"));
            }
        }
        Step::Remove { first, last } => {
            ui.label("first");
            if number(ui, "First characters to remove", first, 0..=255) {
                *edit = Some(k("first"));
            }
            ui.label("and last");
            if number(ui, "Last characters to remove", last, 0..=255) {
                *edit = Some(k("last"));
            }
            ui.label("characters");
        }
        Step::Insert { text, at } => {
            let hint = (160.0, "text, {n}, {date}, {name}, {id}");
            text_field(ui, "Text to insert", text, hint, edit, k("text"));
            at_combo(ui, &k("at"), at, edit, k("pos"));
        }
        Step::Case(mode) => {
            let mut v = *mode;
            for (m, l) in [
                (CaseMode::Lower, "lower"),
                (CaseMode::Upper, "UPPER"),
                (CaseMode::Title, "Title"),
                (CaseMode::Sentence, "Sentence"),
            ] {
                ui.selectable_value(&mut v, m, l);
            }
            if v != *mode {
                *mode = v;
                *edit = Some(k("mode"));
            }
        }
        Step::Trim { collapse } => {
            ui.label("leading/trailing whitespace");
            if ui.checkbox(collapse, "collapse inner spaces").changed() {
                *edit = Some(k("collapse"));
            }
        }
        Step::Number {
            start,
            step,
            pad,
            at,
            template,
        } => {
            let name = "Text with the number";
            text_field(ui, name, template, (70.0, "{n}"), edit, k("tpl"));
            ui.label("start");
            if number(ui, "First number", start, i64::MIN..=i64::MAX) {
                *edit = Some(k("start"));
            }
            ui.label("step");
            if number(
                ui,
                "Step from one number to the next",
                step,
                i64::MIN..=i64::MAX,
            ) {
                *edit = Some(k("step"));
            }
            ui.label("digits");
            if number(ui, "Digits", pad, 0..=12) {
                *edit = Some(k("pad"));
            }
            at_combo(ui, &k("at"), at, edit, k("pos"));
        }
        Step::Date {
            source,
            format,
            at,
            template,
        } => {
            let name = "Text with the date";
            text_field(ui, name, template, (80.0, "{date}"), edit, k("tpl"));
            let mut v = *source;
            name_all(ui, "Which date", |ui| {
                menu::combo(
                    ui,
                    egui::ComboBox::from_id_salt(k("src"))
                        .selected_text(match v {
                            DateSource::Modified => "modified",
                            DateSource::Created => "created",
                            DateSource::Today => "today",
                        })
                        .width(84.0),
                    |ui| {
                        menu::select_value(ui, &mut v, DateSource::Modified, "modified");
                        menu::select_value(ui, &mut v, DateSource::Created, "created");
                        menu::select_value(ui, &mut v, DateSource::Today, "today");
                    },
                );
            });
            if v != *source {
                *source = v;
                *edit = Some(k("src.combo"));
            }
            let hint = (90.0, "%Y-%m-%d");
            text_field(ui, "Format of the date", format, hint, edit, k("fmt"));
            at_combo(ui, &k("at"), at, edit, k("pos"));
        }
    }
}

pub fn show(ctx: &egui::Context, state: &mut BatchRenameState, sh: &mut Shared) -> bool {
    let theme = sh.theme.clone();
    // ---- keyboard: Escape cancels, Ctrl+Z / Ctrl+Shift+Z / Ctrl+Y undo/redo, Ctrl+Enter commits
    if !palette::take_key(ctx, Key::Escape).is_empty() {
        return false;
    }
    if palette::take_chord(ctx, true, false, false, Key::Z) {
        state.undo();
        state.recompute();
    }
    if palette::take_chord(ctx, true, true, false, Key::Z)
        || palette::take_chord(ctx, true, false, false, Key::Y)
    {
        state.redo();
        state.recompute();
    }
    let mut commit = palette::take_chord(ctx, true, false, false, Key::Enter);

    let before = state.snapshot();
    let mut edit: Option<String> = None;
    let mut cancel = false;
    let id = Id::new("filespace_batch_rename");
    let screen = ctx.content_rect();
    let size = vec2(
        (screen.width() - 48.0).min(1000.0),
        (screen.height() - 80.0).clamp(260.0, 680.0),
    );
    let (_, _outside) = palette::dialog_shell(ctx, id, &theme, size.x, |ui| {
        ui.set_height(size.y);
        ui.horizontal(|ui| {
            ui.label(
                RichText::new(ph::PENCIL_SIMPLE)
                    .size(18.0)
                    .color(theme.accent),
            );
            ui.label(
                RichText::new(format!("Batch Rename — {} items", state.items.len()))
                    .heading()
                    .color(theme.text),
            );
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                if ui
                    .add_enabled(
                        !state.redo.is_empty(),
                        egui::Button::new(ph::ARROW_CLOCKWISE),
                    )
                    .named("Redo")
                    .tip("Redo (Ctrl+Shift+Z)")
                    .clicked()
                {
                    state.redo();
                }
                if ui
                    .add_enabled(
                        !state.undo.is_empty(),
                        egui::Button::new(ph::ARROW_COUNTER_CLOCKWISE),
                    )
                    .named("Undo")
                    .tip("Undo (Ctrl+Z)")
                    .clicked()
                {
                    state.undo();
                }
            });
        });
        ui.add_space(4.0);
        // ---- toolbar
        ui.horizontal_wrapped(|ui| {
            ui.label(RichText::new("Add:").color(theme.text_dim));
            let mut add = |ui: &mut egui::Ui, icon: &str, label: &str, step: Step| {
                let button = ui.button(format!("{icon} {label}"));
                if button.called(&format!("Add step: {label}")).clicked() {
                    state.steps.push(step);
                    edit = Some(format!("add{}", state.steps.len()));
                }
            };
            add(
                ui,
                ph::MAGNIFYING_GLASS,
                "Find & Replace",
                Step::Replace {
                    find: String::new(),
                    replace: String::new(),
                    case_sensitive: false,
                },
            );
            add(ui, ph::ERASER, "Remove", Step::Remove { first: 0, last: 0 });
            add(
                ui,
                ph::TEXT_T,
                "Insert",
                Step::Insert {
                    text: String::new(),
                    at: InsertAt::Start,
                },
            );
            add(ui, ph::TEXT_AA, "Case", Step::Case(CaseMode::Lower));
            add(
                ui,
                ph::ARROWS_LEFT_RIGHT,
                "Trim",
                Step::Trim { collapse: false },
            );
            add(
                ui,
                ph::HASH,
                "Number",
                Step::Number {
                    start: 1,
                    step: 1,
                    pad: 2,
                    at: InsertAt::Start,
                    template: "{n} - ".into(),
                },
            );
            add(
                ui,
                ph::CALENDAR,
                "Date",
                Step::Date {
                    source: DateSource::Modified,
                    format: "%Y-%m-%d".into(),
                    at: InsertAt::Start,
                    template: "{date} ".into(),
                },
            );
            ui.separator();
            if ui
                .checkbox(&mut state.protect_ext, "Protect extensions")
                .hover_text("Transforms do not touch file extensions")
                .changed()
            {
                edit = Some("protect".into());
            }
        });
        // ---- steps
        let mut remove: Option<usize> = None;
        let mut swap: Option<(usize, usize)> = None;
        let n_steps = state.steps.len();
        for (i, step) in state.steps.iter_mut().enumerate() {
            ui.push_id(("step", i), |ui| {
                egui::Frame::new()
                    .fill(theme.surface)
                    .corner_radius(theme.round(4.0))
                    .inner_margin(egui::Margin::symmetric(8, 4))
                    .show(ui, |ui| {
                        ui.horizontal_wrapped(|ui| {
                            ui.label(RichText::new(format!("{}.", i + 1)).color(theme.text_dim));
                            let mut fields =
                                |ui: &mut egui::Ui| step_ui(ui, i, step, &theme, &mut edit);
                            match n_steps {
                                1 => fields(ui),
                                _ => tell_apart(ui, &format!("step {}", i + 1), fields),
                            }
                            ui.with_layout(
                                egui::Layout::right_to_left(egui::Align::Center),
                                |ui| {
                                    let n = i + 1;
                                    if ui
                                        .small_button(ph::X)
                                        .named(&format!("Remove step {n}"))
                                        .tip("Remove step")
                                        .clicked()
                                    {
                                        remove = Some(i);
                                    }
                                    if ui
                                        .add_enabled(
                                            i + 1 < n_steps,
                                            egui::Button::new(ph::CARET_DOWN).small(),
                                        )
                                        .named(&format!("Move step {n} down"))
                                        .tip("Move step down")
                                        .clicked()
                                    {
                                        swap = Some((i, i + 1));
                                    }
                                    if ui
                                        .add_enabled(i > 0, egui::Button::new(ph::CARET_UP).small())
                                        .named(&format!("Move step {n} up"))
                                        .tip("Move step up")
                                        .clicked()
                                    {
                                        swap = Some((i - 1, i));
                                    }
                                },
                            );
                        });
                    });
            });
        }
        if let Some(i) = remove {
            state.steps.remove(i);
            edit = Some(format!("remove{i}"));
        }
        if let Some((a, b)) = swap {
            state.steps.swap(a, b);
            edit = Some(format!("swap{a}"));
        }
        if state.steps.is_empty() {
            ui.label(
                RichText::new(no_lone_word_in(
                    ui,
                    "Add steps above, or edit names directly in the list below.",
                    egui::TextStyle::Small,
                ))
                .small()
                .color(theme.text_dim),
            );
        }
        ui.add_space(4.0);
        // ---- table
        let footer_h = 40.0;
        let row_h = 24.0;
        let avail = (ui.available_height() - footer_h).max(80.0);
        let w = ui.available_width();
        let col_status = 22.0;
        let col_name = ((w - col_status - 40.0) * 0.33).max(120.0);
        ui.horizontal(|ui| {
            ui.add_space(col_status);
            ui.add_sized(
                [col_name, 16.0],
                egui::Label::new(
                    RichText::new("Original")
                        .small()
                        .strong()
                        .color(theme.text_dim),
                ),
            );
            ui.add_space(20.0);
            ui.add_sized(
                [col_name, 16.0],
                egui::Label::new(
                    RichText::new("New name")
                        .small()
                        .strong()
                        .color(theme.text_dim),
                ),
            );
            ui.label(
                RichText::new("Status")
                    .small()
                    .strong()
                    .color(theme.text_dim),
            );
        });
        ui.separator();
        let n = state.items.len();
        egui::ScrollArea::vertical()
            .id_salt("br_rows")
            .max_height(avail)
            .auto_shrink([false, false])
            .show_rows(ui, row_h, n, |ui, range| {
                for i in range {
                    let original = state.meta[i].original.clone();
                    let mut name = state.items[i].1.clone();
                    let unchanged = name == original;
                    let err = state.status.get(i).cloned().flatten();
                    ui.push_id(("row", i), |ui| {
                        ui.horizontal(|ui| {
                            ui.set_height(row_h);
                            let (glyph, color, tip) = match (&err, unchanged) {
                                (Some(e), _) => (ph::WARNING_CIRCLE, theme.error, e.clone()),
                                (None, true) => {
                                    (ph::MINUS, theme.text_dim, "Unchanged".to_string())
                                }
                                (None, false) => {
                                    (ph::CHECK_CIRCLE, theme.success, "OK".to_string())
                                }
                            };
                            ui.add_sized(
                                [col_status, row_h],
                                egui::Label::new(RichText::new(glyph).color(color)),
                            )
                            .hover_text(&tip);
                            let oc = if unchanged {
                                theme.text_dim
                            } else {
                                theme.text
                            };
                            ui.add_sized(
                                [col_name, row_h],
                                egui::Label::new(RichText::new(&original).color(oc))
                                    .truncate()
                                    .show_tooltip_when_elided(false),
                            )
                            .hover_text(&state.items[i].0.display().to_string());
                            ui.label(RichText::new(ph::ARROW_RIGHT).color(theme.text_dim));
                            let tc = if unchanged {
                                theme.text_dim
                            } else {
                                theme.text
                            };
                            let r = ui.add(
                                egui::TextEdit::singleline(&mut name)
                                    .desired_width(col_name)
                                    .text_color(tc),
                            );
                            let called = match &state.meta[i].folder {
                                Some(folder) => format!("{original} in {folder}"),
                                None => original.clone(),
                            };
                            let r = r.named(&format!("New name for {called}"));
                            let r = r.described(err.as_deref().unwrap_or_default());
                            if r.changed() {
                                state.manual[i] = Some(name.clone());
                                edit = Some(format!("row{i}"));
                            }
                            if state.manual[i].is_some()
                                && ui
                                    .small_button(ph::ARROW_COUNTER_CLOCKWISE)
                                    .named(&format!("Discard the new name for {called}"))
                                    .tip("Discard manual edit (use the steps)")
                                    .clicked()
                            {
                                state.manual[i] = None;
                                edit = Some(format!("rowreset{i}"));
                            }
                            if let Some(e) = &err {
                                ui.add(
                                    egui::Label::new(RichText::new(e).small().color(theme.error))
                                        .truncate(),
                                );
                            } else if state.manual[i].is_some() {
                                ui.label(RichText::new("edited").small().color(theme.text_dim));
                            }
                        });
                    });
                }
            });
        // ---- footer
        ui.separator();
        let changed = state.changed().len();
        let errors = state.error_count();
        ui.horizontal(|ui| {
            let summary = format!("{changed} of {n} will be renamed");
            ui.label(RichText::new(summary).color(theme.text_dim));
            if errors > 0 {
                ui.colored_label(
                    theme.error,
                    format!(
                        "{} {errors} problem{}",
                        ph::WARNING_CIRCLE,
                        if errors == 1 { "" } else { "s" }
                    ),
                );
            }
            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                let ok = errors == 0 && changed > 0;
                let b = egui::Button::new(
                    RichText::new(format!(
                        "Rename {changed} item{}",
                        if changed == 1 { "" } else { "s" }
                    ))
                    .color(theme.on_accent),
                )
                .fill(theme.accent)
                .min_size(vec2(110.0, 26.0));
                if ui.add_enabled(ok, b).tip("Ctrl+Enter").clicked() {
                    commit = true;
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
    });
    if cancel {
        return false;
    }
    // ---- undo bookkeeping (coalesce consecutive edits of the same field)
    if state.snapshot() != before {
        if edit.is_none() || edit != state.last_edit {
            state.undo.push(before);
            if state.undo.len() > 200 {
                state.undo.remove(0);
            }
        }
        state.redo.clear();
        state.last_edit = edit;
    }
    state.recompute();
    if commit && state.error_count() == 0 {
        let items = state.changed();
        if !items.is_empty() {
            sh.act(Action::RenameMany(items));
            return false;
        }
    }
    state.just_opened = false;
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn run(name: &str, steps: &[Step], protect: bool, i: usize, total: usize) -> String {
        apply_pipeline(name, false, steps, protect, &TokenCtx::simple(i, total))
    }

    #[test]
    fn ext_split() {
        assert_eq!(split_ext("a.tar.gz"), ("a.tar", ".gz"));
        assert_eq!(split_ext(".bashrc"), (".bashrc", ""));
        assert_eq!(split_ext("noext"), ("noext", ""));
        assert_eq!(split_ext("trailing."), ("trailing.", ""));
    }

    #[test]
    fn replace_case_sensitivity() {
        let s = [Step::Replace {
            find: "wall".into(),
            replace: "Pic".into(),
            case_sensitive: false,
        }];
        assert_eq!(
            run("01 - Wallpaper.jpg", &s, true, 0, 1),
            "01 - Picpaper.jpg"
        );
        let s = [Step::Replace {
            find: "wall".into(),
            replace: "Pic".into(),
            case_sensitive: true,
        }];
        assert_eq!(
            run("01 - Wallpaper.jpg", &s, true, 0, 1),
            "01 - Wallpaper.jpg"
        );
        // extension protected: ".jpg" is not touched
        let s = [Step::Replace {
            find: "jpg".into(),
            replace: "png".into(),
            case_sensitive: true,
        }];
        assert_eq!(run("a.jpg", &s, true, 0, 1), "a.jpg");
        assert_eq!(run("a.jpg", &s, false, 0, 1), "a.png");
    }

    #[test]
    fn remove_and_insert() {
        let s = [Step::Remove { first: 5, last: 0 }];
        assert_eq!(run("01 - Wallpaper.jpg", &s, true, 0, 1), "Wallpaper.jpg");
        let s = [Step::Remove { first: 0, last: 3 }];
        assert_eq!(run("photo_001.png", &s, true, 0, 1), "photo_.png");
        let s = [Step::Remove {
            first: 10,
            last: 10,
        }];
        assert_eq!(run("short.txt", &s, true, 0, 1), ".txt");
        let s = [Step::Insert {
            text: "X".into(),
            at: InsertAt::Position(2),
        }];
        assert_eq!(run("abcd.txt", &s, true, 0, 1), "abXcd.txt");
        let s = [Step::Insert {
            text: "-end".into(),
            at: InsertAt::End,
        }];
        assert_eq!(run("abcd.txt", &s, true, 0, 1), "abcd-end.txt");
        let s = [Step::Insert {
            text: "é".into(),
            at: InsertAt::Position(99),
        }];
        assert_eq!(run("ü.txt", &s, true, 0, 1), "üé.txt");
    }

    #[test]
    fn case_and_trim() {
        assert_eq!(
            run(
                "hello wORLD.TXT",
                &[Step::Case(CaseMode::Title)],
                true,
                0,
                1
            ),
            "Hello World.TXT"
        );
        assert_eq!(
            run(
                "hello wORLD.TXT",
                &[Step::Case(CaseMode::Upper)],
                false,
                0,
                1
            ),
            "HELLO WORLD.TXT"
        );
        assert_eq!(
            run("HeLLo.txt", &[Step::Case(CaseMode::Lower)], true, 0, 1),
            "hello.txt"
        );
        assert_eq!(
            run(
                "hELLO world.txt",
                &[Step::Case(CaseMode::Sentence)],
                true,
                0,
                1
            ),
            "Hello world.txt"
        );
        assert_eq!(
            run(
                "  a   b  .txt",
                &[Step::Trim { collapse: false }],
                true,
                0,
                1
            ),
            "a   b.txt"
        );
        assert_eq!(
            run(
                "  a   b  .txt",
                &[Step::Trim { collapse: true }],
                true,
                0,
                1
            ),
            "a b.txt"
        );
    }

    #[test]
    fn numbering() {
        let s = [Step::Number {
            start: 1,
            step: 2,
            pad: 3,
            at: InsertAt::Start,
            template: "{n}_".into(),
        }];
        assert_eq!(run("a.jpg", &s, true, 0, 3), "001_a.jpg");
        assert_eq!(run("b.jpg", &s, true, 2, 3), "005_b.jpg");
        let s = [Step::Insert {
            text: " ({n})".into(),
            at: InsertAt::End,
        }];
        assert_eq!(run("x.txt", &s, true, 8, 12), "x (09).txt");
    }

    #[test]
    fn dates_and_tokens() {
        let t = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(86400 * 365);
        let ctx = TokenCtx {
            modified: Some(t),
            now: t,
            stem: "pic".into(),
            id: 0xdead_beef,
            ..TokenCtx::simple(0, 1)
        };
        let s = [Step::Date {
            source: DateSource::Today,
            format: "%Y".into(),
            at: InsertAt::Start,
            template: "{date}-".into(),
        }];
        assert_eq!(
            apply_pipeline("pic.png", false, &s, true, &ctx),
            "1971-pic.png"
        );
        let s = [Step::Insert {
            text: "{name}_{id}".into(),
            at: InsertAt::End,
        }];
        assert_eq!(
            apply_pipeline("pic.png", false, &s, true, &ctx),
            "picpic_deadbeef.png"
        );
        // invalid date formats do not panic
        let s = [Step::Date {
            source: DateSource::Modified,
            format: "%Q".into(),
            at: InsertAt::Start,
            template: "{date}".into(),
        }];
        assert_eq!(apply_pipeline("pic.png", false, &s, true, &ctx), "pic.png");
    }

    #[test]
    fn pipeline_order_and_dirs() {
        let steps = [
            Step::Remove { first: 5, last: 0 },
            Step::Case(CaseMode::Upper),
            Step::Number {
                start: 1,
                step: 1,
                pad: 2,
                at: InsertAt::Start,
                template: "{n} ".into(),
            },
        ];
        assert_eq!(
            run("01 - wallpaper.jpg", &steps, true, 0, 20),
            "01 WALLPAPER.jpg"
        );
        // folders are never split into stem/extension
        let ctx = TokenCtx::simple(0, 1);
        assert_eq!(
            apply_pipeline(
                "my.folder",
                true,
                &[Step::Case(CaseMode::Upper)],
                true,
                &ctx
            ),
            "MY.FOLDER"
        );
    }

    #[test]
    fn session_undo_redo_and_manual() {
        let mut s = BatchRenameState::new(vec![
            "/nonexistent/a.txt".into(),
            "/nonexistent/b.txt".into(),
        ])
        .unwrap();
        let before = s.snapshot();
        s.steps.push(Step::Case(CaseMode::Upper));
        s.undo.push(before);
        s.recompute();
        assert_eq!(s.items[0].1, "A.txt");
        s.manual[1] = Some("manual.txt".into());
        s.recompute();
        assert_eq!(s.items[1].1, "manual.txt");
        assert_eq!(s.changed().len(), 2);
        s.undo();
        s.recompute();
        assert_eq!(s.items[0].1, "a.txt");
        s.redo();
        s.recompute();
        assert_eq!(s.items[0].1, "A.txt");
    }

    #[test]
    fn non_utf8_names_are_refused_not_mangled() {
        use std::os::unix::ffi::OsStrExt;
        let bad = PathBuf::from(std::ffi::OsStr::from_bytes(b"/nonexistent/caf\xe9.txt"));
        let mut s = BatchRenameState::new(vec![bad, "/nonexistent/b.txt".into()]).unwrap();
        assert_eq!(s.error_count(), 0); // unchanged names are fine
        s.steps.push(Step::Case(CaseMode::Upper));
        s.recompute();
        assert!(
            s.validation_errors()[0]
                .as_ref()
                .is_some_and(|m| m.contains("not valid text"))
        );
        assert!(s.validation_errors()[1].is_none());
        assert_eq!(s.error_count(), 1); // commit is blocked
    }
}
