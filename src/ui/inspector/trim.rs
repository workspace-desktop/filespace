//! Per-file trim session. The source selection, probe and output-name worker
//! have the same lifetime as the edit, including when a pinned preview changes.
use super::{MediaKind, timestamp};
use crate::commands::Action;
use crate::fs::media_edit::{self as media, Container, Job, MediaInfo, Mode, Save};
use crate::ui::{
    Shared, Theme, convert, dialogs,
    media::{Player, Status},
};
use egui::{Color32, Rect, RichText, Sense, Stroke, Ui, pos2, vec2};
use egui_phosphor::regular as ph;
use std::path::Path;

const MIN_KEEP: f64 = 0.1;

#[derive(Clone, Copy, PartialEq, Debug)]
enum Handle {
    Start,
    End,
}

#[derive(Clone, Copy, Debug)]
struct Range {
    start: f64,
    end: f64,
    duration: f64,
}

impl Range {
    fn full(duration: f64) -> Result<Self, String> {
        if !duration.is_finite() || duration < MIN_KEEP {
            return Err("Trimming needs a known duration of at least 0.1 seconds.".into());
        }
        Ok(Self {
            start: 0.,
            end: duration,
            duration,
        })
    }

    fn set(&mut self, handle: Handle, seconds: f64) -> f64 {
        match handle {
            Handle::Start => {
                if seconds.is_finite() {
                    self.start = seconds.clamp(0., (self.end - MIN_KEEP).max(0.));
                }
                self.start
            }
            Handle::End => {
                if seconds.is_finite() {
                    self.end =
                        seconds.clamp((self.start + MIN_KEEP).min(self.duration), self.duration);
                }
                self.end
            }
        }
    }
}

fn parse_time(input: &str) -> Option<f64> {
    let (last, prefix) = input
        .trim()
        .rsplit_once(':')
        .map_or((input.trim(), None), |(p, s)| (s, Some(p)));
    let digits = |s: &str| !s.is_empty() && s.bytes().all(|c| c.is_ascii_digit());
    let (whole, fraction) = last
        .split_once('.')
        .map_or((last, None), |(w, f)| (w, Some(f)));
    if !digits(whole) || fraction.is_some_and(|s| !digits(s)) {
        return None;
    }
    let mut time = last.parse::<f64>().ok()?;
    if let Some(prefix) = prefix {
        if time >= 60. {
            return None;
        }
        let mut fields = prefix.rsplit(':');
        let minutes = fields.next()?;
        if !digits(minutes) {
            return None;
        }
        let minutes: f64 = minutes.parse().ok()?;
        time += minutes * 60.;
        if let Some(hours) = fields.next() {
            if minutes >= 60. || !digits(hours) || fields.next().is_some() {
                return None;
            }
            time += hours.parse::<f64>().ok()? * 3600.;
        }
    }
    time.is_finite().then_some(time)
}

fn format_time(seconds: f64) -> String {
    let tenths = (seconds * 10.).round() as u64;
    format!("{}.{}", timestamp((tenths / 10) as f64), tenths % 10)
}

fn total_time(seconds: f64) -> String {
    let time = format_time(seconds);
    time.strip_suffix(".0").unwrap_or(&time).to_owned()
}

struct Edit {
    info: MediaInfo,
    range: Range,
    fields: [String; 2],
    fast: Result<Container, String>,
    exact: bool,
    replace: bool,
    settings: convert::Settings,
    drag: Option<Handle>,
    last_seek: f64,
    encode_validation: Option<(convert::Settings, Option<String>)>,
}

impl Edit {
    fn new(info: MediaInfo, path: &Path) -> Result<Self, String> {
        let range = Range::full(info.duration)?;
        let fast = Container::for_fast_trim(path, &info).and_then(|container| {
            let job = Job {
                source: path.into(),
                mode: Mode::Copy { container },
                save: Save::NewCopy,
                trim: Some((0., range.duration)),
            };
            media::arguments(&job, &info, media::encoders(), Path::new("preview"))
                .map(|_| container)
        });
        Ok(Self {
            info,
            range,
            fields: [format_time(0.), format_time(range.end)],
            exact: fast.is_err(),
            fast,
            replace: false,
            settings: Default::default(),
            drag: None,
            last_seek: f64::NEG_INFINITY,
            encode_validation: None,
        })
    }

    fn set(&mut self, handle: Handle, value: f64) -> f64 {
        let value = self.range.set(handle, value);
        self.fields[handle as usize] = format_time(value);
        value
    }

    fn job(&self, path: &Path) -> Job {
        let mut job = self.settings.job(path.into(), self.info.video().is_some());
        if !self.exact
            && let Ok(container) = self.fast
        {
            job.mode = Mode::Copy { container };
        }
        job.trim = Some((self.range.start, self.range.end));
        job.save = if self.replace {
            Save::ReplaceOriginal
        } else {
            Save::NewCopy
        };
        job
    }

    fn cut_controls(&mut self, ui: &mut Ui, theme: &Theme, reveal: bool) {
        convert::section(ui, theme, "Cut");
        let fast = ui.add_enabled(
            self.fast.is_ok(),
            egui::RadioButton::new(!self.exact, "Fast, no quality loss"),
        );
        if let Err(reason) = &self.fast {
            fast.on_disabled_hover_text(reason);
            ui.small(reason);
        } else {
            if clicked(fast) {
                self.exact = false;
            }
            if self.info.video().is_some() {
                ui.small("Video may start earlier, at the preceding keyframe.");
            }
        }
        let exact = ui.radio(self.exact, "Exact, re-encode");
        if reveal {
            exact.scroll_to_me(Some(egui::Align::Min));
        }
        if clicked(exact) {
            self.exact = true;
        }
        if self.exact {
            convert::controls(
                ui,
                theme,
                &mut self.settings,
                std::slice::from_ref(&self.info),
                self.info.video().is_some(),
                media::encoders(),
            );
        }
    }
    fn save_options(
        &mut self,
        ui: &mut Ui,
        theme: &Theme,
        path: &Path,
        names: &mut convert::OutputName,
    ) {
        convert::section(ui, theme, "Save as");
        if clicked(ui.radio(!self.replace, "New copy next to the file")) {
            self.replace = false;
        }
        let name = names.preview(&self.job(path));
        ui.label(
            RichText::new(name)
                .small()
                .monospace()
                .color(theme.text_dim),
        );
        if clicked(ui.radio(self.replace, "Replace the original")) {
            self.replace = true;
        }
        ui.small("The original goes to the Trash. Undo restores it.");
    }
    fn validation(&mut self, job: &Job) -> Option<String> {
        if !self.exact {
            return (self.range.start == 0. && self.range.end == self.range.duration)
                .then(|| "Move a handle to trim the file.".into());
        }
        // Every range produced by the editor is valid. Only encoder settings
        // change stream compatibility after the probe.
        if self
            .encode_validation
            .as_ref()
            .is_none_or(|(settings, _)| *settings != self.settings)
        {
            let error =
                media::arguments(job, &self.info, media::encoders(), Path::new("preview")).err();
            self.encode_validation = Some((self.settings, error));
        }
        self.encode_validation
            .as_ref()
            .and_then(|(_, error)| error.clone())
    }

    fn play(&self, player: &Player, status: &Status) {
        player.end(Some(self.range.end));
        if status.eof || !(self.range.start..self.range.end).contains(&status.position) {
            player.seek(self.range.start);
        }
        player.pause(false);
    }
}

pub(super) struct Trim {
    inputs: convert::MediaInputs,
    edit: Option<Result<Edit, String>>,
    save_requested: bool,
    reveal_controls: bool,
}

impl Trim {
    pub fn new(path: &Path, ctx: &egui::Context) -> Self {
        Self {
            inputs: convert::MediaInputs::new(vec![path.into()], ctx.clone()),
            edit: None,
            save_requested: false,
            reveal_controls: false,
        }
    }

    pub fn play(&self, player: &Player) {
        if let Some(Ok(edit)) = &self.edit {
            edit.play(player, &player.status());
        }
    }

    pub fn set_range(&mut self, start: f64, end: f64, player: &Player) {
        if let Some(Ok(edit)) = &mut self.edit {
            edit.set(Handle::End, edit.range.duration);
            edit.set(Handle::Start, start);
            edit.set(Handle::End, end);
            pause(player);
            player.seek(edit.range.start);
        }
    }
    pub fn set_exact(&mut self) {
        if let Some(Ok(edit)) = &mut self.edit {
            edit.exact = true;
            self.reveal_controls = true;
        }
    }
    pub fn replace(&mut self) {
        if let Some(Ok(edit)) = &mut self.edit {
            edit.replace = true;
        }
    }
    pub fn save(&mut self) {
        self.save_requested = true;
    }

    pub fn show(
        &mut self,
        ui: &mut Ui,
        sh: &mut Shared,
        player: &Player,
        status: &Status,
        kind: MediaKind,
        wave: Option<Result<egui::TextureHandle, String>>,
    ) -> bool {
        let path = &self.inputs.selected.paths()[0];
        if let Some(result) = self.inputs.poll() {
            self.edit = Some(result.and_then(|infos| {
                Edit::new(infos.into_iter().next().expect("single trim source"), path)
            }));
        }
        let mut open = true;
        egui::Frame::new().inner_margin(10).show(ui, |ui| {
            ui.spacing_mut().item_spacing = vec2(6., 5.);
            let Some(Ok(edit)) = &mut self.edit else {
                if let Some(Err(e)) = &self.edit {
                    ui.colored_label(sh.theme.error, e);
                } else {
                    ui.spinner();
                    ui.label("Reading media information…");
                }
                open = !clicked(ui.button("Cancel"));
                return;
            };
            let wide = ui.available_width() > 610.;
            let bounds_beside_options = wide && ui.available_height() >= 190.;
            let mut save = std::mem::take(&mut self.save_requested);
            let theme = sh.theme;
            let mut options = |ui: &mut Ui, edit: &mut Edit| {
                let (job, error) = egui::ScrollArea::vertical()
                    .max_height(
                        (ui.available_height() - ui.spacing().interact_size.y.max(32.) - 6.)
                            .max(1.),
                    )
                    .id_salt("trim-options")
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        if !bounds_beside_options {
                            bounds_controls(ui, edit, player, status);
                        }
                        if let Some(error) = &status.error {
                            ui.colored_label(sh.theme.error, error);
                        }
                        edit.cut_controls(ui, theme, std::mem::take(&mut self.reveal_controls));
                        edit.save_options(ui, theme, path, &mut self.inputs.names);
                        let job = edit.job(path);
                        let error = edit.validation(&job);
                        if let Some(reason) = &error {
                            ui.small(reason);
                        }
                        (job, error)
                    })
                    .inner;
                ui.horizontal_wrapped(|ui| {
                    if clicked(ui.button("Cancel")) {
                        open = false;
                    }
                    let go = ui.add_enabled(
                        error.is_none(),
                        dialogs::accent_button("Save", sh.theme.accent, Color32::WHITE),
                    );
                    if clicked(go) {
                        save = true;
                    }
                });
                if save && error.is_none() {
                    sh.act(Action::ConvertMedia {
                        selected: self.inputs.selected.clone(),
                        jobs: vec![job],
                        settings: None,
                    });
                    open = false;
                }
            };
            if wide {
                ui.columns(2, |cols| {
                    preview(
                        &mut cols[0],
                        theme,
                        edit,
                        player,
                        status,
                        kind,
                        wave.as_ref(),
                    );
                    if bounds_beside_options {
                        bounds_controls(&mut cols[0], edit, player, status);
                    }
                    options(&mut cols[1], edit);
                });
            } else {
                preview(ui, theme, edit, player, status, kind, wave.as_ref());
                options(ui, edit);
            }
        });
        open
    }
}

pub(super) fn pause(player: &Player) {
    player.pause(true);
    player.end(None);
}

fn clicked(response: egui::Response) -> bool {
    if response.clicked() {
        response.surrender_focus();
        true
    } else {
        false
    }
}

fn bounds_controls(ui: &mut Ui, edit: &mut Edit, player: &Player, status: &Status) {
    let measure = |text: String, style: egui::TextStyle| {
        ui.painter()
            .layout_no_wrap(text, style.resolve(ui.style()), Color32::WHITE)
            .size()
            .x
    };
    let field_width =
        (measure(format_time(edit.range.duration), egui::TextStyle::Monospace) + 12.).max(72.);
    let buttons = measure("Set start".into(), egui::TextStyle::Button)
        + measure("Set end".into(), egui::TextStyle::Button);
    let needed = 2. * field_width
        + buttons
        + 4. * ui.spacing().button_padding.x
        + 3. * ui.spacing().item_spacing.x;
    let fields = |ui: &mut Ui| {
        for (i, (handle, label)) in [(Handle::Start, "Set start"), (Handle::End, "Set end")]
            .into_iter()
            .enumerate()
        {
            ui.horizontal(|ui| {
                if clicked(ui.add_enabled(status.loaded, egui::Button::new(label))) {
                    pause(player);
                    let pos = edit.set(handle, status.position);
                    player.seek(pos);
                }
                let response = ui.add(
                    egui::TextEdit::singleline(&mut edit.fields[i])
                        .desired_width(field_width)
                        .font(egui::TextStyle::Monospace),
                );
                if response.lost_focus() {
                    let old = [edit.range.start, edit.range.end][i];
                    let text = &edit.fields[i];
                    if *text != format_time(old) {
                        let time = parse_time(text).unwrap_or(old);
                        let pos = edit.set(handle, time);
                        pause(player);
                        player.seek(pos);
                    }
                }
            });
        }
    };
    if needed <= ui.available_width() {
        ui.horizontal_wrapped(fields);
    } else {
        ui.vertical(fields);
    }
    let r = edit.range;
    ui.label(
        RichText::new(format!(
            "Keeps {} of {}",
            format_time(r.end - r.start),
            total_time(r.duration)
        ))
        .small(),
    );
}

fn preview(
    ui: &mut Ui,
    t: &Theme,
    edit: &mut Edit,
    player: &Player,
    status: &Status,
    kind: MediaKind,
    wave: Option<&Result<egui::TextureHandle, String>>,
) {
    let h = ui.available_height();
    if kind == MediaKind::Video {
        let height = if ui.available_width() > 350. {
            (h - 160.).clamp(20., 210.)
        } else {
            (h * 0.24).clamp(20., 155.)
        };
        let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::hover());
        ui.painter().rect_filled(rect, 4., Color32::BLACK);
        if let Some(tex) = &status.texture {
            let size = tex.size_vec2();
            let scale = (rect.width() / size.x).min(rect.height() / size.y);
            ui.painter().image(
                tex.id(),
                Rect::from_center_size(rect.center(), size * scale),
                Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
                Color32::WHITE,
            );
        }
    }
    let height = if kind == MediaKind::Video {
        32.
    } else {
        (h * 0.2).clamp(35., 92.)
    };
    let (rect, response) =
        ui.allocate_exact_size(vec2(ui.available_width(), height), Sense::click_and_drag());
    let track = rect.shrink2(vec2(5., 0.));
    let duration = edit.range.duration;
    let x = |time: f64| track.left() + track.width() * (time / duration).clamp(0., 1.) as f32;
    if response.is_pointer_button_down_on() || response.clicked() || response.drag_stopped() {
        let origin = ui.input(|i| i.pointer.press_origin());
        if edit.drag.is_none()
            && let Some(p) = origin
        {
            let start = (p.x - x(edit.range.start)).abs();
            let end = (p.x - x(edit.range.end)).abs();
            if start.min(end) <= 9. {
                edit.drag = Some(if start <= end {
                    Handle::Start
                } else {
                    Handle::End
                });
            }
        }
        if let Some(p) = response.interact_pointer_pos() {
            let pos =
                (f64::from((p.x - track.left()) / track.width()) * duration).clamp(0., duration);
            let target = edit.drag.map_or(pos, |handle| edit.set(handle, pos));
            let now = ui.input(|i| i.time);
            if now - edit.last_seek >= 0.075 || response.drag_stopped() || response.clicked() {
                pause(player);
                player.seek(target);
                edit.last_seek = now;
            }
        }
        if response.drag_stopped() || response.clicked() {
            response.surrender_focus();
            edit.drag = None;
        }
    }
    let painter = ui.painter();
    painter.rect_filled(rect, 4., t.surface);
    if let Some(Ok(tex)) = wave {
        painter.image(
            tex.id(),
            track,
            Rect::from_min_max(pos2(0., 0.), pos2(1., 1.)),
            Color32::WHITE,
        );
    } else {
        for i in 0..=20 {
            let at = x(duration * f64::from(i) / 20.);
            let mark = if i % 5 == 0 { 10. } else { 5. };
            painter.vline(
                at,
                rect.bottom() - mark..=rect.bottom(),
                Stroke::new(1., t.text_dim),
            );
        }
    }
    let start = x(edit.range.start);
    let end = x(edit.range.end);
    let slice = |a, b| Rect::from_x_y_ranges(a..=b, rect.y_range());
    for r in [slice(rect.left(), start), slice(end, rect.right())] {
        painter.rect_filled(r, 2., Color32::from_black_alpha(140));
    }
    painter.rect_filled(slice(start, end), 2., t.accent.linear_multiply(0.13));
    painter.rect_stroke(
        slice(start, end),
        2.,
        Stroke::new(2., t.accent),
        egui::StrokeKind::Inside,
    );
    for at in [start, end] {
        painter.rect_filled(slice(at - 5., at + 5.), 3., t.accent);
        painter.vline(
            at,
            rect.center().y - 6. ..=rect.center().y + 6.,
            Stroke::new(2., Color32::WHITE),
        );
    }
    painter.vline(
        x(status.position),
        rect.y_range(),
        Stroke::new(2., Color32::WHITE),
    );
    if let Some(Err(e)) = wave {
        ui.small(e);
    }
    ui.horizontal_wrapped(|ui| {
        let playing = status.loaded && !status.paused && !status.eof;
        let label = if playing {
            format!("{} Pause", ph::PAUSE)
        } else {
            format!("{} Play", ph::PLAY)
        };
        if clicked(ui.add_enabled(
            status.loaded && status.error.is_none(),
            egui::Button::new(label),
        )) {
            if playing {
                pause(player);
            } else {
                edit.play(player, status);
            }
        }
        ui.monospace(format!(
            "{} / {}",
            format_time(status.position),
            total_time(duration)
        ));
    });
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn editable_clocks() {
        for (text, seconds) in [
            ("8", 8.),
            (" 2.5 ", 2.5),
            ("2:18.7", 138.7),
            ("4:12", 252.),
            ("1:02:03.4", 3723.4),
        ] {
            assert_eq!(parse_time(text), Some(seconds));
            assert_eq!(parse_time(&format_time(seconds)), Some(seconds));
        }
        assert_eq!(format_time(59.96), "1:00.0");
        assert_eq!(total_time(0.4), "0:00.4");
        assert_eq!(total_time(252.), "4:12");
        for bad in [
            "", "-2", "NaN", "inf", "1e3", "1:60", "1:60:00", "1::02", "1.2:03", "1:2:3:4", "1.2.3",
        ] {
            assert_eq!(parse_time(bad), None);
        }
    }
    #[test]
    fn handles_stay_ordered_and_inside_file() {
        for bad in [0., 0.09, f64::INFINITY, f64::NAN] {
            assert!(Range::full(bad).is_err());
        }
        let mut r = Range::full(3.).unwrap();
        assert_eq!(r.set(Handle::Start, 4.), 2.9);
        assert_eq!(r.set(Handle::End, -2.), 3.);
        assert_eq!(r.set(Handle::Start, -5.), 0.);
        assert_eq!(r.set(Handle::End, 0.), 0.1);
        assert_eq!(r.set(Handle::Start, f64::NAN), 0.);
        assert_eq!(r.set(Handle::End, 8.), 3.);
    }
}
