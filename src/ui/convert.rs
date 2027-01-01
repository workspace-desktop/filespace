//! Convert / Compress dialog. The probe worker also resolves name collisions for the
//! live preview, so even a slow source directory never stalls dialog rendering.
use super::{
    Shared, Theme, dialogs, palette,
    tips::{Tip, one_line},
};
use crate::commands::Action;
use crate::fs::media_edit::{
    self as media, Audio, AudioCodec, Container, Encoders, Job, MediaInfo, Mode, Save, Video,
    VideoCodec,
};
use crate::workspace::Tab;
use crossbeam_channel::{Receiver, Sender, unbounded};
use egui::{Id, Key, RichText, Ui, vec2};
use egui_phosphor::regular as ph;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::sync::{
    Arc,
    atomic::{AtomicBool, Ordering},
};

pub(super) fn eligible(tab: &Tab, paths: &[PathBuf]) -> bool {
    !paths.is_empty()
        && paths.iter().all(|p| {
            tab.entry(p).is_some_and(|e| {
                !e.is_symlink
                    && e.kind == crate::model::EntryKind::File
                    && !crate::fs::tracker::is_module_name(p)
                    && !crate::fs::midi::is_midi_name(p)
                    && (mime_guess::from_path(p)
                        .first_raw()
                        .is_some_and(|m| m.starts_with("audio/") || m.starts_with("video/"))
                        || matches!(e.ext().as_str(), "mkv" | "m4v" | "opus" | "m4a" | "aac"))
            })
        })
}
pub(crate) fn disabled(tab: &Tab) -> Option<String> {
    if !eligible(tab, &tab.targets()) {
        return Some("Select regular audio or video files".into());
    }
    media::tools_missing().map(|name| format!("Install {name} to convert media"))
}

#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize)]
enum VideoFormat {
    #[default]
    H264,
    Hevc,
    Av1,
    AudioOnly,
}
impl VideoFormat {
    const ALL: [Self; 4] = [Self::H264, Self::Hevc, Self::Av1, Self::AudioOnly];
    fn codec(self) -> Option<VideoCodec> {
        match self {
            Self::H264 => Some(VideoCodec::H264),
            Self::Hevc => Some(VideoCodec::Hevc),
            Self::Av1 => Some(VideoCodec::Av1),
            Self::AudioOnly => None,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize)]
enum AudioFormat {
    #[default]
    Mp3,
    Opus,
    Flac,
    Wav,
}
impl AudioFormat {
    const ALL: [Self; 4] = [Self::Mp3, Self::Opus, Self::Flac, Self::Wav];
    fn codec(self) -> AudioCodec {
        match self {
            Self::Mp3 => AudioCodec::Mp3,
            Self::Opus => AudioCodec::Opus,
            Self::Flac => AudioCodec::Flac,
            Self::Wav => AudioCodec::Wav,
        }
    }
    fn container(self) -> Container {
        match self {
            Self::Mp3 => Container::Mp3,
            Self::Opus => Container::Opus,
            Self::Flac => Container::Flac,
            Self::Wav => Container::Wav,
        }
    }
}
#[derive(Clone, Copy, PartialEq, Debug, Default, Serialize, Deserialize)]
enum AudioSetting {
    #[default]
    Encode,
    Keep,
    Remove,
}
#[derive(Clone, Copy, PartialEq, Debug, Serialize, Deserialize)]
#[serde(default)]
pub struct Settings {
    video: VideoFormat,
    audio: AudioFormat,
    soundtrack: AudioSetting,
    quality: u8,
    height: Option<u32>,
    replace: bool,
}
impl Default for Settings {
    fn default() -> Self {
        Self {
            video: Default::default(),
            audio: Default::default(),
            soundtrack: Default::default(),
            quality: 65,
            height: None,
            replace: false,
        }
    }
}
impl Settings {
    fn kbps(self) -> u32 {
        [64, 96, 128, 160, 192, 256, 320][self.quality.min(100) as usize * 6 / 100]
    }
    fn video(self, all_video: bool) -> Option<Video> {
        all_video
            .then(|| self.video.codec())
            .flatten()
            .map(|codec| Video {
                codec,
                quality: self.quality,
                max_height: self.height,
            })
    }
    fn soundtrack_codec(self) -> AudioCodec {
        if self.video == VideoFormat::Av1 {
            AudioCodec::Opus
        } else {
            AudioCodec::Aac
        }
    }
    pub(super) fn job(self, source: PathBuf, all_video: bool) -> Job {
        let video = self.video(all_video);
        let (container, audio) = if video.is_some() {
            let codec = self.soundtrack_codec();
            (
                if self.video == VideoFormat::Av1 {
                    Container::Webm
                } else {
                    Container::Mp4
                },
                match self.soundtrack {
                    AudioSetting::Encode => Audio::Encode {
                        codec,
                        kbps: Some(160),
                    },
                    AudioSetting::Keep => Audio::Keep,
                    AudioSetting::Remove => Audio::Remove,
                },
            )
        } else {
            let codec = self.audio.codec();
            (
                self.audio.container(),
                Audio::Encode {
                    codec,
                    kbps: matches!(codec, AudioCodec::Mp3 | AudioCodec::Opus).then(|| self.kbps()),
                },
            )
        };
        Job {
            source,
            trim: None,
            mode: Mode::Encode {
                video,
                audio,
                container,
            },
            save: if self.replace {
                Save::ReplaceOriginal
            } else {
                Save::NewCopy
            },
        }
    }

    pub(super) fn has_video_output(self, source_has_video: bool) -> bool {
        self.video(source_has_video).is_some()
    }

    pub(super) fn quality_word(self) -> &'static str {
        match self.quality {
            0..=33 => "Compact",
            34..=75 => "Good",
            _ => "High",
        }
    }

    /// Plain-language description of the chosen re-encode settings for summary lines.
    pub(super) fn exact_summary(self, source_has_video: bool) -> String {
        let quality = self.quality_word();
        if source_has_video {
            match self.video {
                VideoFormat::H264 | VideoFormat::Hevc | VideoFormat::Av1 => {
                    let format = match self.video {
                        VideoFormat::H264 => "MP4 (H.264)",
                        VideoFormat::Hevc => "MP4 (HEVC)",
                        VideoFormat::Av1 => "WebM (AV1)",
                        VideoFormat::AudioOnly => unreachable!(),
                    };
                    let mut parts = vec![format.to_string(), quality.to_string()];
                    if let Some(h) = self.height {
                        parts.push(format!("{h}p"));
                    }
                    if self.soundtrack == AudioSetting::Remove {
                        parts.push("no audio".into());
                    }
                    parts.join(", ")
                }
                VideoFormat::AudioOnly => {
                    let fmt = audio_format_name(self.audio);
                    if matches!(self.audio, AudioFormat::Flac | AudioFormat::Wav) {
                        format!("Audio only, {fmt}")
                    } else {
                        format!("Audio only, {fmt}, {quality}")
                    }
                }
            }
        } else {
            let fmt = audio_format_name(self.audio);
            if matches!(self.audio, AudioFormat::Flac | AudioFormat::Wav) {
                fmt.to_string()
            } else {
                format!("{fmt}, {quality}")
            }
        }
    }
}

fn audio_format_name(format: AudioFormat) -> &'static str {
    match format {
        AudioFormat::Mp3 => "MP3",
        AudioFormat::Opus => "Opus",
        AudioFormat::Flac => "FLAC",
        AudioFormat::Wav => "WAV",
    }
}

pub(super) struct MediaInputs {
    pub selected: crate::fs::ops::SelectedSources,
    probes: Receiver<Result<Vec<MediaInfo>, String>>,
    pub names: OutputName,
    cancel: Arc<AtomicBool>,
}

pub(super) struct OutputName {
    requests: Sender<Job>,
    replies: Receiver<(PathBuf, PathBuf)>,
    requested: Option<PathBuf>,
    name: Option<PathBuf>,
}

impl OutputName {
    pub fn preview(&mut self, job: &Job) -> String {
        let candidate = job.candidate(1);
        if self.requested.as_ref() != Some(&candidate) {
            self.requested = Some(candidate.clone());
            self.name = None;
            let _ = self.requests.send(job.clone());
        }
        for (request, path) in self.replies.try_iter() {
            if request == candidate {
                self.name = Some(path);
            }
        }
        self.name
            .as_deref()
            .map(file_name)
            .unwrap_or_else(|| "Checking name…".into())
    }
}

impl Drop for MediaInputs {
    fn drop(&mut self) {
        self.cancel.store(true, Ordering::Relaxed);
    }
}
impl MediaInputs {
    pub fn poll(&self) -> Option<Result<Vec<MediaInfo>, String>> {
        self.probes.try_recv().ok()
    }

    pub fn new(paths: Vec<PathBuf>, ctx: egui::Context) -> Self {
        let (tx, probes) = unbounded();
        let (names, requests) = unbounded::<Job>();
        let (reply, preview) = unbounded();
        let cancel = Arc::new(AtomicBool::new(false));
        let stop = cancel.clone();
        let sources = paths.clone();
        let selected = crate::fs::ops::SelectedSources::capture(paths);
        std::thread::spawn(move || {
            let info = (|| {
                if let Some(error) = &media::encoders().error {
                    return Err(error.clone());
                }
                sources
                    .iter()
                    .map(|p| {
                        if stop.load(Ordering::Relaxed) {
                            return Err("Canceled".into());
                        }
                        media::probe_cancel(p, &stop).map_err(|e| format!("{} · {e}", file_name(p)))
                    })
                    .collect()
            })();
            if tx.send(info).is_err() {
                return;
            }
            super::wake::request(&ctx);
            while let Ok(job) = requests.recv() {
                let job = requests.try_iter().last().unwrap_or(job);
                let name = job.preview_name();
                if reply.send((job.candidate(1), name)).is_err() {
                    break;
                }
                super::wake::request(&ctx);
            }
        });
        Self {
            selected,
            probes,
            names: OutputName {
                requests: names,
                replies: preview,
                requested: None,
                name: None,
            },
            cancel,
        }
    }
}

pub struct Dialog {
    inputs: MediaInputs,
    settings: Settings,
    result: Option<Result<Vec<MediaInfo>, String>>,
    validation: Option<(Settings, Option<String>)>,
}

impl Dialog {
    pub fn new(paths: Vec<PathBuf>, settings: Settings, ctx: egui::Context) -> Self {
        Self {
            inputs: MediaInputs::new(paths, ctx),
            settings,
            result: None,
            validation: None,
        }
    }

    /// One that knows its video already, which isn't there.
    #[cfg(test)]
    pub fn of_video(path: PathBuf, settings: Settings, ctx: egui::Context) -> Self {
        let stream = |kind, codec: &str| media::Stream {
            index: 0,
            kind,
            codec: codec.into(),
            width: 1280,
            height: 720,
            pixel_format: "yuv420p".into(),
            frame_rate: None,
            channels: None,
            sample_rate: None,
            bit_rate: None,
        };
        let info = MediaInfo {
            duration: 1.0,
            format: "mp4".into(),
            size: 1,
            streams: vec![
                stream(media::Kind::Video, "h264"),
                stream(media::Kind::Audio, "aac"),
            ],
        };
        let dialog = Self::new(vec![path], settings, ctx);
        // (that there is no such file)
        let _ = dialog.inputs.probes.recv();
        Self {
            result: Some(Ok(vec![info])),
            ..dialog
        }
    }

    pub fn show(&mut self, ctx: &egui::Context, sh: &mut Shared) -> bool {
        if !palette::take_key(ctx, Key::Escape).is_empty() {
            return false;
        }
        let mut submit = !palette::take_key(ctx, Key::Enter).is_empty();
        let mut cancel = false;
        if let Some(result) = self.inputs.poll() {
            if let Ok(infos) = &result {
                self.settings.quality = self.settings.quality.min(100);
                if ![480, 720, 1080].contains(&self.settings.height.unwrap_or(0))
                    || self.settings.height > min_height(infos)
                {
                    self.settings.height = None;
                }
            }
            self.result = Some(result);
        }
        let mut all_video = false;
        let mut valid = false;
        let theme = sh.theme;
        let (_, outside) =
            palette::dialog_shell(ctx, Id::new("convert_media"), theme, 450., |ui| {
                dialogs::title_row(
                    ui,
                    theme,
                    ph::FILM_STRIP,
                    "Convert / Compress",
                    theme.accent,
                );
                egui::ScrollArea::vertical()
                    .max_height((ctx.content_rect().height() - 125.).max(95.))
                    .show(ui, |ui| {
                        ui.set_width(ui.available_width());
                        let infos = match &self.result {
                            Some(Ok(v)) => v,
                            Some(Err(e)) => {
                                let e = dialogs::no_lone_word_in(ui, e, egui::TextStyle::Body);
                                ui.colored_label(theme.error, e);
                                return;
                            }
                            None => {
                                ui.horizontal(|ui| {
                                    ui.spinner();
                                    ui.label("Reading media information…");
                                });
                                return;
                            }
                        };
                        all_video = infos.iter().all(|i| i.video().is_some());
                        header(ui, theme, self.inputs.selected.paths(), infos);
                        controls(
                            ui,
                            theme,
                            &mut self.settings,
                            infos,
                            all_video,
                            media::encoders(),
                        );
                        if self
                            .validation
                            .as_ref()
                            .is_none_or(|(settings, _)| *settings != self.settings)
                        {
                            let error = self.inputs.selected.paths().iter().zip(infos).find_map(
                                |(path, info)| {
                                    let job = self.settings.job(path.clone(), all_video);
                                    media::arguments(
                                        &job,
                                        info,
                                        media::encoders(),
                                        Path::new("preview"),
                                    )
                                    .err()
                                    .map(|e| {
                                        if infos.len() > 1 {
                                            format!("{} · {e}", file_name(path))
                                        } else {
                                            e
                                        }
                                    })
                                },
                            );
                            self.validation = Some((self.settings, error));
                        }
                        section(ui, theme, "Save as");
                        radio(
                            ui,
                            &mut self.settings.replace,
                            false,
                            "New copy next to the file",
                        );
                        let first = self
                            .settings
                            .job(self.inputs.selected.paths()[0].clone(), all_video);
                        let example = self.inputs.names.preview(&first);
                        let preview = if infos.len() > 1 {
                            format!("First file: {example}")
                        } else {
                            example
                        };
                        hint(ui, theme, &preview);
                        radio(ui, &mut self.settings.replace, true, "Replace the original");
                        hint(
                            ui,
                            theme,
                            "Moves the original to the Trash. Undo brings it back.",
                        );
                        if let Some((_, Some(e))) = &self.validation {
                            let e = dialogs::no_lone_word_in(ui, e, egui::TextStyle::Body);
                            ui.colored_label(theme.error, e);
                        } else {
                            valid = true;
                        }
                    });
                ui.add_space(10.);
                dialogs::button_row(ui, |ui| {
                    let go = ui.add_enabled(
                        valid,
                        dialogs::accent_button("Convert", theme.accent, theme.on_accent),
                    );
                    if go.clicked() {
                        go.surrender_focus();
                        submit = true;
                    }
                    let back = ui.add(egui::Button::new("Cancel").min_size(vec2(84., 26.)));
                    if back.clicked() {
                        back.surrender_focus();
                        cancel = true;
                    }
                });
            });
        if cancel || outside {
            return false;
        }
        if valid && submit {
            sh.act(Action::ConvertMedia {
                selected: self.inputs.selected.clone(),
                jobs: self
                    .inputs
                    .selected
                    .paths()
                    .iter()
                    .map(|p| self.settings.job(p.clone(), all_video))
                    .collect(),
                settings: Some(self.settings),
            });
            return false;
        }
        true
    }
}
fn file_name(p: &Path) -> String {
    p.file_name()
        .unwrap_or_default()
        .to_string_lossy()
        .into_owned()
}
fn min_height(infos: &[MediaInfo]) -> Option<u32> {
    infos
        .iter()
        .filter_map(|i| i.video().map(|v| v.height))
        .min()
}
fn header(ui: &mut Ui, theme: &Theme, paths: &[PathBuf], infos: &[MediaInfo]) {
    let line = if let [i] = infos {
        let mut fields = vec![file_name(&paths[0]), crate::query::format_size(i.size)];
        if let Some(v) = i.video() {
            fields.push(format!("{}×{}", v.width, v.height));
        }
        if let Some(s) = i.video().or_else(|| i.audio()) {
            fields.push(s.codec.to_uppercase());
        }
        let secs = i.duration.round() as u64;
        fields.push(format!("{}:{:02}", secs / 60, secs % 60));
        fields.join("  ·  ")
    } else {
        format!(
            "{} files  ·  {}",
            paths.len(),
            crate::query::format_size(infos.iter().map(|i| i.size).sum())
        )
    };
    let label = egui::Label::new(RichText::new(&line).small().color(theme.text_dim));
    if let [i] = infos {
        let r = ui.add(label.truncate().show_tooltip_when_elided(false));
        let mut details = vec![line, i.format.clone()];
        for s in &i.streams {
            let mut fields = vec![s.codec.clone()];
            if let Some(f) = s.frame_rate {
                fields.push(format!("{f:.2} fps"));
            }
            if let Some(n) = s.channels {
                fields.push(format!("{n} ch"));
            }
            if let Some(n) = s.sample_rate {
                fields.push(format!("{n} Hz"));
            }
            if let Some(n) = s.bit_rate {
                fields.push(format!("{} kbps", n / 1000));
            }
            details.push(fields.join(" · "));
        }
        r.hover_text(&details.join("\n"));
    } else {
        ui.add(one_line(label));
    }
}
fn radio(ui: &mut Ui, value: &mut bool, choice: bool, label: &str) {
    let shown = dialogs::beside_icon(ui, label);
    let r = ui.radio_value(value, choice, shown).called(label);
    if r.clicked() {
        r.surrender_focus();
    }
}
fn hint(ui: &mut Ui, t: &Theme, label: &str) {
    ui.horizontal(|ui| {
        ui.add_space(19.);
        ui.add(one_line(egui::Label::new(
            RichText::new(label).small().color(t.text_dim),
        )));
    });
}
pub(super) fn section(ui: &mut Ui, t: &Theme, label: &str) {
    ui.add_space(if super::panel::compact_media_controls(ui) {
        4.
    } else {
        6.
    });
    ui.label(RichText::new(label).small().strong().color(t.text_dim));
}

pub(super) fn segmented_row(
    ui: &mut Ui,
    t: &Theme,
    label: &str,
    items: &[(&str, &str)],
    selected: usize,
    disabled: &[Option<String>],
) -> Option<usize> {
    section(ui, t, label);
    // (screen readers only say "Remove" otherwise, and not what)
    super::tips::tell_apart(ui, label, |ui| {
        if ui.available_width()
            >= if super::panel::compact_media_controls(ui) {
                200.
            } else {
                400.
            }
        {
            return super::panel::segmented(
                ui,
                t,
                ui.id().with(label),
                items,
                Some(selected),
                false,
                disabled,
            );
        }
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing = vec2(5., 4.);
            let mut clicked = None;
            for (i, (_, text)) in items.iter().enumerate() {
                let reason = disabled.get(i).and_then(Option::as_ref);
                let button = egui::Button::selectable(selected == i, dialogs::on_button(ui, text));
                let response = ui.add_enabled(reason.is_none(), button).called(text);
                if let Some(reason) = reason {
                    response.disabled_hover_text(reason);
                } else if response.clicked() {
                    if response.clicked_by(egui::PointerButton::Primary) {
                        response.surrender_focus();
                    }
                    clicked = Some(i);
                }
            }
            clicked
        })
        .inner
    })
}

pub(super) fn format_controls(
    ui: &mut Ui,
    t: &Theme,
    s: &mut Settings,
    all_video: bool,
    enc: &Encoders,
) {
    if all_video {
        let disabled = VideoFormat::ALL.map(|f| f.codec().and_then(|c| enc.video(c).err()));
        if let Some(i) = segmented_row(
            ui,
            t,
            "Format",
            &[
                ("", "MP4 · H.264"),
                ("", "MP4 · HEVC"),
                ("", "WebM · AV1"),
                ("", "Audio only"),
            ],
            s.video as usize,
            &disabled,
        ) {
            s.video = VideoFormat::ALL[i];
        }
    }
    if s.video(all_video).is_none() {
        let disabled = AudioFormat::ALL.map(|f| enc.audio(f.codec()).err());
        if let Some(i) = segmented_row(
            ui,
            t,
            if all_video { "Audio format" } else { "Format" },
            &[("", "MP3"), ("", "Opus"), ("", "FLAC"), ("", "WAV")],
            s.audio as usize,
            &disabled,
        ) {
            s.audio = AudioFormat::ALL[i];
        }
    }
}

pub(super) fn quality_control(ui: &mut Ui, t: &Theme, s: &mut Settings, all_video: bool) {
    let video = s.video(all_video);
    section(ui, t, "Quality");
    if video.is_none() && matches!(s.audio, AudioFormat::Flac | AudioFormat::Wav) {
        let label = if s.audio == AudioFormat::Flac {
            "Lossless compression"
        } else {
            "Uncompressed · 16-bit PCM"
        };
        let is_compact = super::panel::compact_media_controls(ui);
        let style = match is_compact {
            true => egui::TextStyle::Small,
            false => egui::TextStyle::Body,
        };
        let label = RichText::new(dialogs::no_lone_word_in(ui, label, style.clone()));
        let label = label.text_style(style);
        ui.label(if is_compact {
            label.color(t.text_dim)
        } else {
            label
        });
        return;
    }
    ui.spacing_mut().slider_width = (ui.available_width() - 4.).max(40.);
    let slider = ui.add(egui::Slider::new(&mut s.quality, 0..=100).show_value(false));
    slider.widget_info(|| egui::WidgetInfo::slider(true, f64::from(s.quality), "Quality"));
    if slider.clicked_by(egui::PointerButton::Primary)
        || slider.drag_stopped_by(egui::PointerButton::Primary)
    {
        slider.surrender_focus();
    }
    let quality = s.quality_word();
    let label = if let Some(v) = video {
        format!("{quality} (CRF {})", v.crf())
    } else {
        format!("{quality} ({} kbps)", s.kbps())
    };
    let font = egui::TextStyle::Small.resolve(ui.style());
    let (rect, _) = ui.allocate_exact_size(
        vec2(ui.available_width(), font.size + 4.),
        egui::Sense::hover(),
    );
    for (pos, align, text) in [
        (
            rect.left_center(),
            egui::Align2::LEFT_CENTER,
            "Smaller file",
        ),
        (rect.center(), egui::Align2::CENTER_CENTER, label.as_str()),
        (
            rect.right_center(),
            egui::Align2::RIGHT_CENTER,
            "Better quality",
        ),
    ] {
        ui.painter()
            .text(pos, align, text, font.clone(), t.text_dim);
    }
}

pub(super) fn resolution_control(ui: &mut Ui, t: &Theme, s: &mut Settings, infos: &[MediaInfo]) {
    let heights = [None, Some(1080), Some(720), Some(480)];
    let limit = min_height(infos);
    let disabled = heights.map(|h| (h > limit).then(|| "Above the source height".into()));
    let index = heights.iter().position(|&h| h == s.height).unwrap_or(0);
    if let Some(i) = segmented_row(
        ui,
        t,
        "Resolution",
        &[("", "Original"), ("", "1080p"), ("", "720p"), ("", "480p")],
        index,
        &disabled,
    ) {
        s.height = heights[i];
    }
}

pub(super) fn audio_control(ui: &mut Ui, t: &Theme, s: &mut Settings, enc: &Encoders) {
    let codec = s.soundtrack_codec();
    let label = if codec == AudioCodec::Opus {
        "Opus 160k"
    } else {
        "AAC 160k"
    };
    let disabled = [enc.audio(codec).err(), None, None];
    if let Some(i) = segmented_row(
        ui,
        t,
        "Audio",
        &[("", label), ("", "Keep as is"), ("", "Remove")],
        s.soundtrack as usize,
        &disabled,
    ) {
        s.soundtrack = [
            AudioSetting::Encode,
            AudioSetting::Keep,
            AudioSetting::Remove,
        ][i];
    }
}

pub(super) fn controls(
    ui: &mut Ui,
    t: &Theme,
    s: &mut Settings,
    infos: &[MediaInfo],
    all_video: bool,
    enc: &Encoders,
) {
    format_controls(ui, t, s, all_video, enc);
    quality_control(ui, t, s, all_video);
    if s.has_video_output(all_video) {
        resolution_control(ui, t, s, infos);
        audio_control(ui, t, s, enc);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exact_summary_covers_video_and_audio_combinations() {
        let mut s = Settings::default();
        assert_eq!(s.exact_summary(true), "MP4 (H.264), Good");
        s.height = Some(1080);
        assert_eq!(s.exact_summary(true), "MP4 (H.264), Good, 1080p");
        s.video = VideoFormat::Hevc;
        s.quality = 85;
        s.height = Some(720);
        s.soundtrack = AudioSetting::Remove;
        assert_eq!(s.exact_summary(true), "MP4 (HEVC), High, 720p, no audio");
        s.video = VideoFormat::Av1;
        s.quality = 20;
        s.height = None;
        s.soundtrack = AudioSetting::Keep;
        assert_eq!(s.exact_summary(true), "WebM (AV1), Compact");
        s.video = VideoFormat::AudioOnly;
        s.audio = AudioFormat::Opus;
        s.quality = 65;
        assert_eq!(s.exact_summary(true), "Audio only, Opus, Good");
        s.audio = AudioFormat::Flac;
        assert_eq!(s.exact_summary(true), "Audio only, FLAC");
        assert_eq!(s.exact_summary(false), "FLAC");
        s.audio = AudioFormat::Mp3;
        assert_eq!(s.exact_summary(false), "MP3, Good");
        s.audio = AudioFormat::Wav;
        assert_eq!(s.exact_summary(false), "WAV");
    }
}
