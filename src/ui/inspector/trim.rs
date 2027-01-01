//! Per-file media editor (trim & convert) embedded in the Inspector.
//!
//! Single-column layout: preview stage (or compact audio header), full-width zoomable
//! waveform timeline with ruler and overview strip, transport row, collapsible options
//! card, and a pinned action footer. The source selection, probe and output-name worker
//! are shared with the Convert dialog in `crate::ui::convert`.

use super::{MediaKind, timestamp};
use crate::{
    commands::Action,
    fs::media_edit::{
        self as media, Audio, AudioCodec, Container, Job, MediaInfo, Mode, Save, VideoCodec,
    },
    ui::{
        Shared,
        audio_visual::{DetailVisual, MAX_SECONDS, TimeZoom, VisualKey, fraction},
        convert,
        dialogs::{no_lone_word_in, no_lone_word_within},
        media::{Player, Status},
        menu::{self, Row},
        theme::Theme,
        tips::{Tip, one_line},
    },
};
use egui::{
    Align2, Color32, CornerRadius, CursorIcon, FontId, Key, Margin, Rect, RichText, Sense, Stroke,
    StrokeKind, Ui, Vec2, WidgetInfo, WidgetType, pos2, vec2,
};
use egui_phosphor::regular as ph;
use std::{
    path::Path,
    sync::{
        Arc,
        atomic::{AtomicBool, Ordering},
    },
    time::Duration,
};

const MIN_KEEP: f64 = 0.1;
const BODY_PAD: f32 = 12.0;
const SECTION_GAP: f32 = 10.0;
const CARD_RADIUS: f32 = 8.0;
const TWO_COL_MIN_WIDTH: f32 = 560.0;
const STAGE_MIN_WIDE: f32 = 160.0;
const STAGE_MIN_NARROW: f32 = 140.0;
const RULER_HEIGHT: f32 = 20.0;
const VIDEO_TRACK_HEIGHT: f32 = 74.0;
const AUDIO_TRACK_MIN_HEIGHT: f32 = 158.0;
const TRACK_INSET: f32 = 14.0;
const HANDLE_WIDTH: f32 = 14.0;
const HANDLE_HIT_WIDTH: f32 = 20.0;
const MINIMAP_HEIGHT: f32 = 18.0;
const MINIMAP_MIN_THUMB: f32 = 28.0;
const TL_HEAD_HEIGHT: f32 = 22.0;
const TL_GAP: f32 = 6.0;
const OPTS_BAR_HEIGHT: f32 = 36.0;
const FOOTER_HEIGHT: f32 = 48.0;
const FOOTER_BTN_HEIGHT: f32 = 30.0;
const COVER_SIZE: f32 = 56.0;
const SPINNER_SIZE: f32 = 28.0;
const EDGE_PAN_ZONE: f32 = 24.0;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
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

// ------------------------------------------------------------------ pure layout & formatting helpers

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
    let clamped = if seconds.is_finite() {
        seconds.max(0.0)
    } else {
        0.0
    };
    let tenths = (clamped * 10.).round() as u64;
    format!("{}.{}", timestamp((tenths / 10) as f64), tenths % 10)
}

fn total_time(seconds: f64) -> String {
    let time = format_time(seconds);
    time.strip_suffix(".0").unwrap_or(&time).to_owned()
}

fn options_two_columns(panel_width: f32) -> bool {
    panel_width >= TWO_COL_MIN_WIDTH
}

fn stage_min_height(panel_width: f32) -> f32 {
    if options_two_columns(panel_width) {
        STAGE_MIN_WIDE
    } else {
        STAGE_MIN_NARROW
    }
}

fn transport_single_row(available_width: f32, needed_width: f32) -> bool {
    needed_width <= available_width
}

fn fast_unavailable_note(source_has_video: bool) -> &'static str {
    if source_has_video {
        "This video's format can't be cut without re-encoding."
    } else {
        "This audio format can't be cut without re-encoding."
    }
}

#[derive(Clone, Debug, PartialEq)]
struct SizeEstimate {
    bytes: u64,
    original_bytes: u64,
    detail: String,
    rough: bool,
}

fn audio_codec_label(codec: AudioCodec) -> &'static str {
    match codec {
        AudioCodec::Aac => "AAC",
        AudioCodec::Mp3 => "MP3",
        AudioCodec::Opus => "Opus",
        AudioCodec::Flac => "FLAC",
        AudioCodec::Wav => "WAV",
    }
}

fn estimate_output_size(info: &MediaInfo, job: &Job) -> Option<SizeEstimate> {
    let kept = job.trim.map_or(info.duration, |(s, e)| (e - s).max(0.0));
    if !kept.is_finite() || kept <= 0.0 {
        return None;
    }
    match job.mode {
        Mode::Copy { .. } => {
            if info.duration <= 0.0 || info.size == 0 {
                return None;
            }
            let frac = (kept / info.duration).clamp(0.0, 1.0);
            let bytes = ((info.size as f64) * frac).round().max(1.0) as u64;
            Some(SizeEstimate {
                bytes,
                original_bytes: info.size,
                detail: format!(
                    "Stream copy · {} of {}",
                    format_time(kept),
                    total_time(info.duration)
                ),
                rough: false,
            })
        }
        Mode::Encode {
            video,
            audio,
            container,
        } => {
            let (video_bytes, video_note) = match (video, info.video()) {
                (Some(v), Some(vs)) => {
                    let src_w = f64::from(vs.width.max(1));
                    let src_h = f64::from(vs.height.max(1));
                    let (out_w, out_h) = match v.max_height {
                        Some(mh) if vs.height > mh && vs.height > 0 => {
                            let scale = f64::from(mh) / src_h;
                            ((src_w * scale).round().max(2.0), f64::from(mh))
                        }
                        _ => (src_w, src_h),
                    };
                    let fps = vs.frame_rate.unwrap_or(30.0).clamp(1.0, 120.0);
                    let pixel_scale =
                        ((out_w * out_h) / (1920.0 * 1080.0)).powf(0.85) * (fps / 30.0).powf(0.65);
                    let crf = f64::from(v.crf());
                    let (ref_crf, base_bps, cname) = match v.codec {
                        VideoCodec::H264 => (23.0, 4_500_000.0, "H.264"),
                        VideoCodec::Hevc => (26.0, 2_800_000.0, "HEVC"),
                        VideoCodec::Av1 => (30.0, 2_000_000.0, "AV1"),
                    };
                    let crf_scale = 2.0_f64.powf((ref_crf - crf) / 6.0);
                    let vbps = (base_bps * pixel_scale * crf_scale).max(64_000.0);
                    (
                        vbps / 8.0 * kept,
                        Some(format!(
                            "{cname} CRF {} · {}p",
                            v.crf(),
                            out_h.round() as u32
                        )),
                    )
                }
                _ => (0.0, None),
            };
            let (audio_bytes, audio_note) = match (audio, info.audio()) {
                (Audio::Remove, _) => (0.0, Some("no audio".into())),
                (Audio::Keep, Some(a)) => {
                    let bps = a.bit_rate.map(|b| b as f64).unwrap_or_else(|| {
                        if info.video().is_none() && info.duration > 0.0 && info.size > 0 {
                            (info.size as f64 * 8.0 / info.duration).max(64_000.0)
                        } else {
                            160_000.0
                        }
                    });
                    (bps / 8.0 * kept, Some("original audio".into()))
                }
                (Audio::Encode { codec, kbps }, Some(a)) => match codec {
                    AudioCodec::Aac | AudioCodec::Mp3 | AudioCodec::Opus => {
                        let k = kbps.unwrap_or(160);
                        (
                            f64::from(k) * 1000.0 / 8.0 * kept,
                            Some(format!("{} {k} kbps", audio_codec_label(codec))),
                        )
                    }
                    AudioCodec::Wav => {
                        let sr = a.sample_rate.unwrap_or(44_100).max(8_000);
                        let ch = a.channels.unwrap_or(2).clamp(1, 8);
                        (
                            f64::from(sr) * f64::from(ch) * 2.0 * kept + 44.0,
                            Some(format!("PCM 16-bit · {} Hz", sr)),
                        )
                    }
                    AudioCodec::Flac => {
                        if info.video().is_none()
                            && a.codec == "flac"
                            && info.duration > 0.0
                            && info.size > 0
                        {
                            (
                                info.size as f64 * (kept / info.duration).clamp(0.0, 1.0),
                                Some("Lossless FLAC".into()),
                            )
                        } else {
                            let sr = a.sample_rate.unwrap_or(44_100).max(8_000);
                            let ch = a.channels.unwrap_or(2).clamp(1, 8);
                            (
                                f64::from(sr) * f64::from(ch) * 2.0 * 0.58 * kept,
                                Some("Lossless FLAC (~58% of PCM)".into()),
                            )
                        }
                    }
                },
                (_, None) => (0.0, None),
            };
            let raw = video_bytes + audio_bytes;
            if raw <= 0.0 {
                return None;
            }
            let overhead = match container {
                Container::Wav => 0.0,
                _ => (raw * 0.01).max(4096.0),
            };
            let bytes = (raw + overhead).round().max(1.0) as u64;
            let mut parts = Vec::new();
            if let Some(v) = video_note {
                parts.push(v);
            }
            if let Some(a) = audio_note {
                parts.push(a);
            }
            let rough = video.is_some()
                || matches!(
                    audio,
                    Audio::Encode {
                        codec: AudioCodec::Flac,
                        ..
                    }
                );
            Some(SizeEstimate {
                bytes,
                original_bytes: info.size,
                detail: parts.join(" · "),
                rough,
            })
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct OptionsSummary {
    lead: String,
    size_note: Option<String>,
}

impl OptionsSummary {
    fn plain_text(&self) -> String {
        if let Some(size) = &self.size_note {
            format!("{} · {size}", self.lead)
        } else {
            self.lead.clone()
        }
    }
}

fn options_summary(
    exact: bool,
    settings: convert::Settings,
    source_has_video: bool,
    estimate: Option<&SizeEstimate>,
    compact: bool,
) -> OptionsSummary {
    let lead = if !exact {
        if compact {
            "Fast cut".to_string()
        } else {
            "Fast cut, no quality loss".to_string()
        }
    } else {
        format!("Exact cut · {}", settings.exact_summary(source_has_video))
    };
    let size_note = estimate.map(|e| format!("~{}", crate::query::format_size(e.bytes)));
    OptionsSummary { lead, size_note }
}

/// Middle-elide `text` to fit within `max_width`, preserving the trailing suffix and extension.
fn middle_elide(text: &str, max_width: f32, measure: impl Fn(&str) -> f32) -> String {
    if text.is_empty() || measure(text) <= max_width {
        return text.to_string();
    }
    if max_width <= 0.0 || measure("…") >= max_width {
        return "…".to_string();
    }
    let chars: Vec<char> = text.chars().collect();
    let total = chars.len();
    if total <= 2 {
        return "…".to_string();
    }
    // Prefer keeping a suffix such as " (trimmed).mov" or ".flac" intact when budget allows.
    let suffix_chars = suffix_anchor_chars(text, total);

    let build = |kept: usize| -> String {
        let tail = suffix_chars
            .min(kept.saturating_sub(kept.min(4) / 2))
            .max(kept / 2);
        let tail = tail.min(kept);
        let head = kept - tail;
        let mut out = String::with_capacity(text.len());
        for &c in &chars[..head] {
            out.push(c);
        }
        out.push('…');
        for &c in &chars[total - tail..] {
            out.push(c);
        }
        out
    };

    let mut lo = 0usize;
    let mut hi = total - 1;
    let mut best = "…".to_string();
    while lo <= hi {
        let mid = (lo + hi) / 2;
        let candidate = build(mid);
        if measure(&candidate) <= max_width {
            best = candidate;
            lo = mid + 1;
        } else if mid == 0 {
            break;
        } else {
            hi = mid - 1;
        }
    }
    best
}

fn suffix_anchor_chars(text: &str, total_chars: usize) -> usize {
    let dot_byte = text.rfind('.');
    let anchor_byte = match dot_byte {
        Some(dot) if dot > 0 => {
            // Keep " (trimmed).ext" or " (converted).ext" together if present right before the dot.
            let stem = &text[..dot];
            if stem.ends_with(')')
                && let Some(open) = stem.rfind(" (")
            {
                open
            } else {
                dot
            }
        }
        _ => return total_chars / 2,
    };
    let prefix_chars = text[..anchor_byte].chars().count();
    total_chars.saturating_sub(prefix_chars)
}

/// Map a media time (in seconds) to an x coordinate inside `inner_left..inner_left+inner_width`.
/// Does not clamp to the visible window so off-screen handles/cuts compute accurately.
fn time_to_x(time: f64, duration: f64, zoom: TimeZoom, inner_left: f32, inner_width: f32) -> f32 {
    if !duration.is_finite() || duration <= 0.0 || zoom.len() <= 0.0 || inner_width <= 0.0 {
        return inner_left;
    }
    let frac = (time / duration).clamp(0.0, 1.0);
    let norm = (frac - zoom.start) / zoom.len();
    inner_left + inner_width * norm as f32
}

/// Map an x coordinate inside the track back to a clamped media time in `0..=duration`.
fn x_to_time(x: f32, duration: f64, zoom: TimeZoom, inner_left: f32, inner_width: f32) -> f64 {
    if !duration.is_finite() || duration <= 0.0 || inner_width <= 0.0 {
        return 0.0;
    }
    let norm = f64::from((x - inner_left) / inner_width);
    (zoom.at(norm) * duration).clamp(0.0, duration)
}

type XSpan = (f32, f32);

/// Compute non-overlapping horizontal hit ranges for the start and end handles.
fn handle_hit_ranges(
    start_x: f32,
    end_x: f32,
    track_left: f32,
    track_right: f32,
) -> (Option<XSpan>, Option<XSpan>) {
    let pad = (HANDLE_HIT_WIDTH - HANDLE_WIDTH) * 0.5;
    let mid = (start_x + end_x) * 0.5;
    let start_vis = start_x >= track_left && start_x <= track_right + HANDLE_WIDTH;
    let end_vis = end_x >= track_left - HANDLE_WIDTH && end_x <= track_right;

    let start_range = start_vis.then(|| {
        let l = (start_x - HANDLE_WIDTH - pad).max(track_left);
        let r = (start_x + pad).min(mid).min(track_right);
        (l, r.max(l + 1.0))
    });
    let end_range = end_vis.then(|| {
        let l = (end_x - pad).max(mid).max(track_left);
        let r = (end_x + HANDLE_WIDTH + pad).min(track_right);
        (l.min(r - 1.0), r)
    });
    (start_range, end_range)
}

/// Auto-pan delta (in track fractions) while dragging a handle near the edge of a zoomed view.
fn edge_pan_delta(
    pointer_x: f32,
    inner_left: f32,
    inner_right: f32,
    zoom_len: f64,
    dt: f32,
) -> f64 {
    if zoom_len >= 0.999 || dt <= 0.0 || inner_right <= inner_left {
        return 0.0;
    }
    let dt = f64::from(dt.min(0.1));
    let speed = 0.65 * zoom_len * dt;
    if pointer_x < inner_left + EDGE_PAN_ZONE {
        let strength = ((inner_left + EDGE_PAN_ZONE - pointer_x) / EDGE_PAN_ZONE).clamp(0.0, 2.0);
        -f64::from(strength) * speed
    } else if pointer_x > inner_right - EDGE_PAN_ZONE {
        let strength =
            ((pointer_x - (inner_right - EDGE_PAN_ZONE)) / EDGE_PAN_ZONE).clamp(0.0, 2.0);
        f64::from(strength) * speed
    } else {
        0.0
    }
}

/// Compute the overview minimap thumb `(left, width)` with a minimum width of 28 pt.
fn overview_thumb(strip_left: f32, strip_width: f32, zoom: TimeZoom) -> (f32, f32) {
    let thumb_w = (strip_width * zoom.len() as f32)
        .max(MINIMAP_MIN_THUMB)
        .min(strip_width);
    let free = (strip_width - thumb_w).max(0.0);
    let span = (1.0 - zoom.len()).max(1e-9);
    let thumb_x = strip_left + free * (zoom.start / span).clamp(0.0, 1.0) as f32;
    (thumb_x, thumb_w)
}

#[derive(Clone, Debug, PartialEq)]
struct RulerTick {
    /// Position in `[0.0, 1.0]` across the ruler inner span.
    frac: f32,
    major: bool,
    label: Option<String>,
}

#[derive(Clone, Debug, PartialEq)]
struct RulerLayout {
    major_step: f64,
    ticks: Vec<RulerTick>,
    start_label: String,
    end_label: String,
}

fn format_ruler_time(seconds: f64, show_tenths: bool) -> String {
    if show_tenths || (seconds - seconds.round()).abs() > 0.05 {
        format_time(seconds)
    } else {
        timestamp(seconds.round().max(0.0))
    }
}

/// Choose major/minor tick spacing and labels for the visible time span `view_start..view_end`.
fn ruler_ticks(view_start: f64, view_end: f64, inner_width: f32) -> RulerLayout {
    const STEPS: &[(f64, u32)] = &[
        (0.1, 2),
        (0.2, 4),
        (0.5, 5),
        (1.0, 4),
        (2.0, 4),
        (5.0, 5),
        (10.0, 5),
        (15.0, 3),
        (30.0, 3),
        (60.0, 4),
        (120.0, 4),
        (300.0, 5),
        (600.0, 4),
        (1800.0, 3),
    ];
    let span = (view_end - view_start).max(1e-6);
    let width = inner_width.max(1.0);
    let min_major_px = 64.0_f32;
    let &(major_step, subdivs) = STEPS
        .iter()
        .find(|&&(step, _)| (step / span) as f32 * width >= min_major_px)
        .unwrap_or(&STEPS[STEPS.len() - 1]);
    let major_step = if major_step == 1800. {
        major_step.max(span / f64::from((width / min_major_px).max(1.)))
    } else {
        major_step
    };
    let minor_step = major_step / f64::from(subdivs);
    let show_tenths = major_step < 2.0;

    let first_idx = (view_start / minor_step).ceil() as i64;
    let last_idx = (view_end / minor_step).floor() as i64;
    let edge_guard = (44.0 / width).clamp(0.05, 0.35);

    let mut ticks = Vec::new();
    for idx in first_idx..=last_idx {
        let t = idx as f64 * minor_step;
        let frac = ((t - view_start) / span) as f32;
        if !(-1e-4..=1.0001).contains(&frac) {
            continue;
        }
        let frac = frac.clamp(0.0, 1.0);
        let major = idx.rem_euclid(i64::from(subdivs)) == 0;
        let label = (major && frac > edge_guard && frac < 1.0 - edge_guard)
            .then(|| format_ruler_time(t, show_tenths));
        ticks.push(RulerTick { frac, major, label });
    }

    RulerLayout {
        major_step,
        ticks,
        start_label: format_ruler_time(view_start, show_tenths),
        end_label: format_ruler_time(view_end, show_tenths),
    }
}

fn pretty_codec(codec: &str) -> String {
    match codec.to_ascii_lowercase().as_str() {
        "h264" => "H.264".into(),
        "hevc" | "h265" => "HEVC".into(),
        "av1" => "AV1".into(),
        "vp9" => "VP9".into(),
        "vp8" => "VP8".into(),
        "mpeg4" => "MPEG-4".into(),
        "mjpeg" => "MJPEG".into(),
        "prores" => "ProRes".into(),
        "aac" => "AAC".into(),
        "mp3" => "MP3".into(),
        "opus" => "Opus".into(),
        "flac" => "FLAC".into(),
        "vorbis" => "Vorbis".into(),
        "alac" => "ALAC".into(),
        c if c.starts_with("pcm_") => "WAV".into(),
        other => other.to_uppercase(),
    }
}

fn video_meta_summary(info: &MediaInfo, compact: bool) -> String {
    let mut parts = Vec::new();
    if let Some(v) = info.video() {
        if compact {
            if v.height > 0 {
                parts.push(format!("{}p", v.height));
            }
        } else {
            if v.width > 0 && v.height > 0 {
                parts.push(format!("{}×{}", v.width, v.height));
            }
            if let Some(fps) = v.frame_rate {
                if (fps - fps.round()).abs() < 0.05 {
                    parts.push(format!("{} fps", fps.round() as u32));
                } else {
                    parts.push(format!("{fps:.1} fps"));
                }
            }
            parts.push(pretty_codec(&v.codec));
        }
    }
    parts.push(total_time(info.duration));
    parts.join(" · ")
}

fn audio_meta_summary(info: &MediaInfo) -> String {
    let mut parts = Vec::new();
    if let Some(a) = info.audio() {
        parts.push(pretty_codec(&a.codec));
        if let Some(sr) = a.sample_rate {
            if sr % 1000 == 0 {
                parts.push(format!("{} kHz", sr / 1000));
            } else {
                parts.push(format!("{:.1} kHz", sr as f64 / 1000.0));
            }
        }
        if let Some(ch) = a.channels {
            parts.push(match ch {
                1 => "Mono".into(),
                2 => "Stereo".into(),
                n => format!("{n} ch"),
            });
        }
        if let Some(br) = a.bit_rate
            && br >= 1000
            && !matches!(a.codec.as_str(), "flac" | "alac")
            && !a.codec.starts_with("pcm_")
        {
            parts.push(format!("{} kbps", (br + 500) / 1000));
        }
    }
    parts.push(total_time(info.duration));
    parts.join(" · ")
}

fn zoom_range_label(zoom: TimeZoom, duration: f64) -> String {
    let start = zoom.start * duration;
    let end = zoom.end * duration;
    format!(
        "Showing {} – {} of {}",
        format_time(start),
        format_time(end),
        total_time(duration)
    )
}

fn file_title(path: &Path) -> String {
    path.file_stem()
        .or_else(|| path.file_name())
        .map(|s| s.to_string_lossy().into_owned())
        .unwrap_or_default()
}

// ------------------------------------------------------------------ editor state

struct Edit {
    info: MediaInfo,
    range: Range,
    fields: [String; 2],
    fast: Result<Container, String>,
    exact: bool,
    replace: bool,
    settings: convert::Settings,
    drag: Option<Handle>,
    // Playback intent at the first scrub, and the last position in case pointer capture is lost.
    scrub: Option<(bool, f64)>,
    grab_offset: f32,
    overview_grab: Option<f32>,
    pending_seek: Option<(f64, f64)>,
    last_seek: f64,
    zoom: TimeZoom,
    zoom_changed: f64,
    detail_pixel_width: usize,
    follow_suspended: bool,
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
            scrub: None,
            grab_offset: 0.,
            overview_grab: None,
            pending_seek: None,
            last_seek: f64::NEG_INFINITY,
            zoom: TimeZoom::default(),
            zoom_changed: 0.0,
            detail_pixel_width: 0,
            follow_suspended: false,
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

    fn validation(&mut self, job: &Job) -> Option<String> {
        if self.fields.iter().any(|text| parse_time(text).is_none()) {
            return Some("Enter a time in seconds, m:ss or h:mm:ss.".into());
        }
        if !self.exact {
            return (self.range.start == 0. && self.range.end == self.range.duration)
                .then(|| "Move a handle to trim the file.".into());
        }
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

    fn seek_paused(&mut self, player: &Player, target: f64) {
        self.follow_suspended = false;
        self.pending_seek = None;
        pause(player);
        player.seek(target);
    }

    fn drag_seek(&mut self, player: &Player, target: f64, playing: bool, released: bool) {
        let (resume, last) = self.scrub.get_or_insert_with(|| {
            pause(player);
            (playing, target)
        });
        *last = target;
        let resume = *resume;
        self.follow_suspended = false;
        self.pending_seek = None;
        if released {
            self.scrub = None;
        }
        if released && resume {
            // The out-point is exclusive. Audition its last second so there is
            // something to play before mpv reaches the new cut.
            let position = if target >= self.range.end {
                (self.range.end - 1.0).max(self.range.start)
            } else {
                target.max(self.range.start)
            };
            player.seek(position);
            player.end(Some(self.range.end));
            player.pause(false);
        } else {
            player.seek(target);
        }
    }

    fn play(&mut self, player: &Player, status: &Status) {
        self.pending_seek = None;
        player.end(Some(self.range.end));
        if status.eof || !(self.range.start..self.range.end).contains(&status.position) {
            self.follow_suspended = false;
            player.seek(self.range.start);
        }
        player.pause(false);
    }

    fn min_zoom_len(&self) -> f64 {
        if self.range.duration > 0.0 {
            (0.25 / self.range.duration).min(1.0)
        } else {
            1.0
        }
    }

    fn cut_control(&mut self, ui: &mut Ui, theme: &Theme) {
        let source_has_video = self.info.video().is_some();
        let disabled = [self.fast.as_ref().err().cloned(), None];
        let selected = usize::from(self.exact);
        if let Some(i) = convert::segmented_row(
            ui,
            theme,
            "Cut",
            &[("", "Fast, no quality loss"), ("", "Exact, re-encode")],
            selected,
            &disabled,
        ) {
            self.exact = i == 1;
        }
        if let Err(reason) = &self.fast {
            ui.label(
                RichText::new(no_lone_word_in(
                    ui,
                    fast_unavailable_note(source_has_video),
                    egui::TextStyle::Small,
                ))
                .small()
                .color(theme.text_dim),
            )
            .hover_text(reason);
        } else if !self.exact && source_has_video {
            ui.label(
                RichText::new(no_lone_word_in(
                    ui,
                    "Video may start earlier, at the preceding keyframe.",
                    egui::TextStyle::Small,
                ))
                .small()
                .color(theme.text_dim),
            );
        }
    }

    fn estimated_size_control(&self, ui: &mut Ui, theme: &Theme, estimate: Option<&SizeEstimate>) {
        ui.add_space(if ui.min_rect().height() < 1.0 {
            2.0
        } else {
            6.0
        });
        ui.label(
            RichText::new("Estimated size")
                .small()
                .strong()
                .color(theme.text_dim),
        );
        let Some(est) = estimate else {
            ui.label(
                RichText::new(no_lone_word_in(
                    ui,
                    "Size unavailable for this selection.",
                    egui::TextStyle::Small,
                ))
                .small()
                .color(theme.text_dim),
            );
            return;
        };
        let est_text = format!("~{}", crate::query::format_size(est.bytes));
        let orig_text = crate::query::format_size(est.original_bytes);
        ui.horizontal_wrapped(|ui| {
            ui.spacing_mut().item_spacing.x = 6.0;
            // (each goes to the next line as a whole)
            let whole = |ui: &mut Ui, text: RichText| ui.add(egui::Label::new(text).extend());
            whole(ui, RichText::new(&est_text).strong().color(theme.text));
            if est.original_bytes > 0 {
                let pct = ((est.bytes as f64 - est.original_bytes as f64)
                    / est.original_bytes as f64
                    * 100.0)
                    .round() as i64;
                let (delta, color) = if pct <= -2 {
                    (format!("−{}%", pct.unsigned_abs()), theme.success)
                } else if pct >= 2 {
                    (format!("+{pct}%"), theme.warning)
                } else {
                    ("same size".to_string(), theme.text_dim)
                };
                whole(ui, RichText::new(delta).small().strong().color(color));
                let of = RichText::new(format!("of {orig_text}")).small();
                whole(ui, of.color(theme.text_dim));
            }
        });
        if est.original_bytes > 0 {
            let ratio = (est.bytes as f32 / est.original_bytes as f32).clamp(0.0, 1.0);
            let larger = est.bytes > est.original_bytes;
            let bar_w = ui.available_width().clamp(60.0, 260.0);
            let (bar, _) = ui.allocate_exact_size(vec2(bar_w, 6.0), Sense::hover());
            let painter = ui.painter();
            painter.rect_filled(bar, 3.0, theme.text.gamma_multiply(0.10));
            let fill_w = (bar.width() * ratio.max(0.03)).min(bar.width());
            let fill = Rect::from_min_size(bar.min, vec2(fill_w, bar.height()));
            painter.rect_filled(fill, 3.0, if larger { theme.warning } else { theme.accent });
        }
        if !est.detail.is_empty() {
            let detail = no_lone_word_in(ui, &est.detail, egui::TextStyle::Small);
            ui.label(RichText::new(detail).small().color(theme.text_dim));
        }
        if est.rough {
            let about = "Approximate — actual size varies with scene complexity.";
            let about = no_lone_word_in(ui, about, egui::TextStyle::Small);
            let color = theme.text_dim.gamma_multiply(0.8);
            ui.label(RichText::new(about).small().color(color));
        }
    }

    fn options_body(
        &mut self,
        ui: &mut Ui,
        theme: &Theme,
        two_columns: bool,
        estimate: Option<&SizeEstimate>,
    ) {
        let enc = media::encoders();
        let has_video = self.info.video().is_some();

        if two_columns {
            let total_w = ui.available_width().max(1.0);
            let gap = 16.0;
            let usable = (total_w - gap).max(2.0);
            let left_w = (usable * 0.57).floor();
            let right_w = (usable - left_w).max(1.0);
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = gap;
                ui.allocate_ui_with_layout(
                    vec2(left_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(left_w);
                        ui.spacing_mut().item_spacing.y = 4.0;
                        self.cut_control(ui, theme);
                        if self.exact {
                            convert::format_controls(ui, theme, &mut self.settings, has_video, enc);
                            if self.settings.has_video_output(has_video) {
                                convert::quality_control(ui, theme, &mut self.settings, has_video);
                            }
                        }
                    },
                );
                ui.allocate_ui_with_layout(
                    vec2(right_w, 0.0),
                    egui::Layout::top_down(egui::Align::LEFT),
                    |ui| {
                        ui.set_width(right_w);
                        ui.spacing_mut().item_spacing.y = 4.0;
                        if self.exact {
                            if self.settings.has_video_output(has_video) {
                                convert::resolution_control(
                                    ui,
                                    theme,
                                    &mut self.settings,
                                    std::slice::from_ref(&self.info),
                                );
                                convert::audio_control(ui, theme, &mut self.settings, enc);
                            } else {
                                convert::quality_control(ui, theme, &mut self.settings, has_video);
                            }
                        }
                        self.estimated_size_control(ui, theme, estimate);
                    },
                );
            });
        } else {
            ui.spacing_mut().item_spacing.y = 4.0;
            self.cut_control(ui, theme);
            if self.exact {
                convert::controls(
                    ui,
                    theme,
                    &mut self.settings,
                    std::slice::from_ref(&self.info),
                    has_video,
                    enc,
                );
            }
            self.estimated_size_control(ui, theme, estimate);
        }
    }
}

pub(super) struct Trim {
    widget_id: egui::Id,
    inputs: convert::MediaInputs,
    edit: Option<Result<Edit, String>>,
    cover_cancel: Arc<AtomicBool>,
    save_requested: bool,
    last_options_body_h: f32,
}

impl Drop for Trim {
    fn drop(&mut self) {
        self.cover_cancel.store(true, Ordering::Relaxed);
    }
}

impl Trim {
    pub fn new(path: &Path, ctx: &egui::Context) -> Self {
        Self {
            // A reopened editor gets fresh text undo stacks, focus IDs and drawer scroll state.
            widget_id: egui::Id::new(("trim-editor", path, ctx.cumulative_pass_nr())),
            inputs: convert::MediaInputs::new(vec![path.into()], ctx.clone()),
            edit: None,
            cover_cancel: Arc::new(AtomicBool::new(false)),
            save_requested: false,
            last_options_body_h: 0.0,
        }
    }

    pub fn poll_waveform_eligibility(&mut self, path: &Path) -> bool {
        if let Some(result) = self.inputs.poll() {
            self.edit = Some(result.and_then(|infos| {
                Edit::new(infos.into_iter().next().expect("single trim source"), path)
            }));
        }

        self.edit
            .as_ref()
            .and_then(|r| r.as_ref().ok())
            .is_some_and(|e| e.info.audio().is_some() && e.range.duration <= MAX_SECONDS)
    }

    pub fn resume_follow(&mut self) -> bool {
        self.edit
            .as_mut()
            .and_then(|r| r.as_mut().ok())
            .is_some_and(|e| std::mem::take(&mut e.follow_suspended))
    }

    pub fn cover_cancel(&mut self) -> &Arc<AtomicBool> {
        if self.cover_cancel.load(Ordering::Relaxed) {
            self.cover_cancel = Default::default();
        }
        &self.cover_cancel
    }

    pub fn play(&mut self, player: &Player) {
        if let Some(Ok(edit)) = &mut self.edit {
            edit.play(player, &player.status());
        }
    }

    pub fn set_range(&mut self, start: f64, end: f64, player: &Player) {
        if let Some(Ok(edit)) = &mut self.edit {
            edit.set(Handle::End, edit.range.duration);
            edit.set(Handle::Start, start);
            edit.set(Handle::End, end);
            edit.seek_paused(player, edit.range.start);
        }
    }

    pub fn set_exact(&mut self) {
        if let Some(Ok(edit)) = &mut self.edit {
            edit.exact = true;
        }
    }

    pub fn replace(&mut self) {
        if let Some(Ok(edit)) = &mut self.edit {
            edit.replace = true;
        }
    }

    pub fn set_zoom(&mut self, factor: f64) {
        if let Some(Ok(edit)) = &mut self.edit {
            edit.zoom = TimeZoom::default();
            if factor > 1.0 {
                let min_len = edit.min_zoom_len();
                let anchor = (edit.range.start / edit.range.duration).clamp(0.0, 1.0);
                edit.zoom.zoom(factor, anchor, min_len);
            }
        }
    }

    pub fn save(&mut self) {
        self.save_requested = true;
    }

    #[allow(clippy::too_many_arguments)]
    pub fn show(
        &mut self,
        ui: &mut Ui,
        sh: &mut Shared,
        player: &Player,
        status: &Status,
        kind: MediaKind,
        key: Option<&VisualKey>,
        wave: Option<Result<egui::TextureHandle, String>>,
        cover: Option<&egui::TextureHandle>,
        detail: &mut DetailVisual,
        options_open: &mut bool,
    ) -> bool {
        let path = self.inputs.selected.paths()[0].clone();

        let theme = sh.theme;
        let available = ui.available_rect_before_wrap();
        let panel_w = available.width();
        let foot_top = (available.bottom() - FOOTER_HEIGHT).max(available.top());
        let body_rect = Rect::from_min_max(available.min, pos2(available.right(), foot_top));
        let foot_rect = Rect::from_min_max(pos2(available.left(), foot_top), available.max);

        let mut open = true;
        let mut save = std::mem::take(&mut self.save_requested);

        // ---- Loading or probe-error states
        let Some(Ok(edit)) = &mut self.edit else {
            let stage_rect = body_rect.shrink(BODY_PAD);
            if stage_rect.width() > 2.0 && stage_rect.height() > 2.0 {
                let mut body_ui = ui.new_child(
                    egui::UiBuilder::new()
                        .id_salt(self.widget_id.with("trim-loading-body"))
                        .max_rect(stage_rect),
                );
                body_ui.set_clip_rect(body_rect.intersect(ui.clip_rect()));
                paint_stage_frame(&body_ui, theme, stage_rect, false);
                match &self.edit {
                    Some(Err(err)) => paint_stage_error(&body_ui, theme, stage_rect, err),
                    None => paint_stage_loading(
                        &mut body_ui,
                        theme,
                        stage_rect,
                        "Reading media information…",
                    ),
                    Some(Ok(_)) => unreachable!(),
                }
            }
            let status_text = if self.edit.is_none() {
                "Preparing editor…"
            } else {
                ""
            };
            let mut foot_ui = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt(self.widget_id.with("trim-footer-loading"))
                    .max_rect(foot_rect.shrink2(vec2(12.0, 9.0))),
            );
            let (clicked_cancel, _) = draw_footer(
                &mut foot_ui,
                theme,
                FooterContent::Loading(status_text),
                false,
                None,
            );
            if clicked_cancel {
                open = false;
            }
            ui.advance_cursor_after_rect(available);
            return open;
        };

        // ---- Active editing state
        let is_video = kind == MediaKind::Video;
        let two_cols = options_two_columns(panel_w);
        let compact = panel_w < 460.0;
        let body_inner = body_rect.shrink(BODY_PAD);

        // Compute transport single-row decision ahead of layout so stage/track heights are exact.
        let field_w = measure_time_field_width(ui, edit.range.duration);
        let transport_needed = measure_transport_single_row_width(ui, edit.range.duration, field_w);
        let single_row_transport = transport_single_row(body_inner.width(), transport_needed);
        let row_h = transport_row_height(ui);
        let transport_h = if single_row_transport {
            row_h
        } else {
            row_h + 4.0 + row_h
        };

        let zoomed = edit.zoom.zoomed();
        let minimap_extra = if zoomed { TL_GAP + MINIMAP_HEIGHT } else { 0.0 };

        let estimated_opts_body = if *options_open {
            if self.last_options_body_h > 0.0 {
                self.last_options_body_h
            } else {
                estimate_options_body_height(edit.exact, is_video, two_cols)
            }
        } else {
            0.0
        };

        let mut body_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(self.widget_id.with("trim-body"))
                .ui_stack_info(
                    egui::UiStackInfo::default().with_tag(crate::ui::panel::TRIM_OPTIONS),
                )
                .max_rect(body_inner)
                .layout(egui::Layout::top_down(egui::Align::LEFT)),
        );
        body_ui.set_clip_rect(body_rect.intersect(ui.clip_rect()));
        body_ui.spacing_mut().item_spacing = vec2(6.0, SECTION_GAP);

        let stage_min = stage_min_height(panel_w);
        let (stage_h, track_h, opts_drawer_max_h) = if is_video {
            let tl_total_h =
                TL_HEAD_HEIGHT + TL_GAP + RULER_HEIGHT + 1.0 + VIDEO_TRACK_HEIGHT + minimap_extra;
            let fixed_non_stage = tl_total_h + transport_h + OPTS_BAR_HEIGHT + 3.0 * SECTION_GAP;
            let max_for_opts = (body_inner.height() - fixed_non_stage - stage_min).max(110.0);
            let used_opts = if *options_open {
                (estimated_opts_body + 1.0).min(max_for_opts)
            } else {
                0.0
            };
            let stage_h = (body_inner.height() - fixed_non_stage - used_opts)
                .max(stage_min.min((body_inner.height() - fixed_non_stage).max(60.0)));
            (stage_h, VIDEO_TRACK_HEIGHT, max_for_opts)
        } else {
            let header_h = COVER_SIZE + 4.0;
            let non_track = header_h
                + RULER_HEIGHT
                + 1.0
                + minimap_extra
                + transport_h
                + OPTS_BAR_HEIGHT
                + 3.0 * SECTION_GAP;
            let max_for_opts =
                (body_inner.height() - non_track - AUDIO_TRACK_MIN_HEIGHT).max(110.0);
            let used_opts = if *options_open {
                (estimated_opts_body + 1.0).min(max_for_opts)
            } else {
                0.0
            };
            let track_h = (body_inner.height() - non_track - used_opts)
                .max(AUDIO_TRACK_MIN_HEIGHT.min((body_inner.height() - non_track).max(74.0)));
            (0.0, track_h, max_for_opts)
        };

        // 1. Preview stage (video) OR compact audio header (audio)
        if is_video {
            let (stage_rect, _) =
                body_ui.allocate_exact_size(vec2(body_inner.width(), stage_h), Sense::hover());
            paint_stage_frame(&body_ui, theme, stage_rect, status.error.is_none());
            if let Some(err) = &status.error {
                paint_stage_error(&body_ui, theme, stage_rect, err);
            } else if let Some(tex) = &status.texture {
                let inner = stage_rect.shrink(1.0);
                let size = tex.size_vec2();
                if size.x > 0.0 && size.y > 0.0 {
                    let scale = (inner.width() / size.x).min(inner.height() / size.y);
                    body_ui.painter_at(inner).image(
                        tex.id(),
                        Rect::from_center_size(inner.center(), size * scale),
                        Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
                        Color32::WHITE,
                    );
                }
            } else if !status.loaded {
                paint_stage_loading(&mut body_ui, theme, stage_rect, "Loading preview…");
            }
        } else {
            draw_audio_header(&mut body_ui, theme, &path, edit, status, cover, sh);
        }

        // 2. Timeline section (video tl-head + ruler + track + zoomed overview strip)
        draw_timeline_section(
            &mut body_ui,
            theme,
            sh.cfg.inspector_follow_playhead,
            edit,
            player,
            status,
            is_video,
            compact,
            track_h,
            key,
            wave.as_ref(),
            detail,
        );

        // 3. Transport row
        draw_transport_row(
            &mut body_ui,
            theme,
            edit,
            player,
            status,
            field_w,
            single_row_transport,
        );

        // 4. Collapsible Options card (with live estimated output size)
        let preview_job = edit.job(&path);
        let size_estimate = estimate_output_size(&edit.info, &preview_job);
        let measured_body_h = draw_options_card(
            &mut body_ui,
            theme,
            edit,
            is_video,
            two_cols,
            compact,
            opts_drawer_max_h,
            options_open,
            &path,
            size_estimate.as_ref(),
        );
        if let Some(h) = measured_body_h {
            self.last_options_body_h = h;
        }

        // 5. Pinned action footer
        let mut copy_job = edit.job(&path);
        copy_job.save = Save::NewCopy;
        let validation_err = edit.validation(&copy_job);
        let copy_name = self.inputs.names.preview(&copy_job);
        let orig_name = path
            .file_name()
            .unwrap_or_default()
            .to_string_lossy()
            .into_owned();
        let footer_content = FooterContent::Output {
            copy_name,
            orig_name,
            is_video,
            hint: (!edit.exact).then_some(validation_err.as_deref()).flatten(),
        };
        let mut foot_ui = ui.new_child(
            egui::UiBuilder::new()
                .id_salt(self.widget_id.with("trim-footer"))
                .max_rect(foot_rect.shrink2(vec2(12.0, 9.0))),
        );
        let (clicked_cancel, save_choice) = draw_footer(
            &mut foot_ui,
            theme,
            footer_content,
            validation_err.is_none(),
            validation_err.as_deref(),
        );
        if clicked_cancel {
            open = false;
        }
        if let Some(choice) = save_choice {
            edit.replace = choice == SaveChoice::Replace;
            save = true;
        }

        if save && validation_err.is_none() {
            let job = edit.job(&path);
            sh.act(Action::ConvertMedia {
                selected: self.inputs.selected.clone(),
                jobs: vec![job],
                settings: None,
            });
            open = false;
        }

        ui.advance_cursor_after_rect(available);
        open
    }
}

// ------------------------------------------------------------------ rendering helpers

fn paint_stage_frame(ui: &Ui, theme: &Theme, rect: Rect, cinema_backdrop: bool) {
    let fill = if cinema_backdrop {
        if theme.dark {
            Color32::from_black_alpha(122)
        } else {
            Color32::from_rgb(0x1b, 0x1f, 0x26)
        }
    } else if theme.dark {
        Color32::from_black_alpha(100)
    } else {
        theme.surface
    };
    ui.painter().rect(
        rect,
        CornerRadius::same(CARD_RADIUS as u8),
        fill,
        Stroke::new(1.0, theme.separator),
        StrokeKind::Inside,
    );
}

fn paint_stage_loading(ui: &mut Ui, theme: &Theme, rect: Rect, label: &str) {
    let block_h = SPINNER_SIZE + 10.0 + 18.0;
    let block =
        Rect::from_center_size(rect.center(), vec2((rect.width() - 24.0).max(1.0), block_h));
    let mut child = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("trim-stage-loading")
            .max_rect(block)
            .layout(egui::Layout::top_down(egui::Align::Center)),
    );
    child.spacing_mut().item_spacing.y = 10.0;
    child.add(egui::Spinner::new().size(SPINNER_SIZE).color(theme.accent));
    let label = no_lone_word_in(&child, label, egui::TextStyle::Body);
    child.label(RichText::new(label).color(theme.text_dim));
}

fn paint_stage_error(ui: &Ui, theme: &Theme, rect: Rect, error: &str) {
    let painter = ui.painter_at(rect.shrink(12.0));
    let center = rect.center();
    painter.text(
        pos2(center.x, center.y - 16.0),
        Align2::CENTER_CENTER,
        ph::WARNING_CIRCLE,
        FontId::proportional(SPINNER_SIZE),
        theme.error,
    );
    let (font, width) = (FontId::proportional(13.0), (rect.width() - 48.0).max(80.0));
    let error = no_lone_word_within(ui, error, &font, width);
    let galley = painter.layout(error, font, theme.text, width);
    painter.galley(
        pos2(center.x - galley.size().x * 0.5, center.y + 8.0),
        galley,
        theme.text,
    );
}

fn draw_audio_header(
    ui: &mut Ui,
    theme: &Theme,
    path: &Path,
    edit: &mut Edit,
    status: &Status,
    cover: Option<&egui::TextureHandle>,
    sh: &Shared,
) {
    let width = ui.available_width();
    let row_h = COVER_SIZE + 4.0;
    let (row_rect, _) = ui.allocate_exact_size(vec2(width, row_h), Sense::hover());

    // 56x56 cover art box
    let cover_rect = Rect::from_min_size(
        pos2(row_rect.left(), row_rect.center().y - COVER_SIZE * 0.5),
        vec2(COVER_SIZE, COVER_SIZE),
    );
    ui.painter().rect_filled(cover_rect, 7.0, theme.surface);
    if let Some(tex) = cover {
        let sz = tex.size_vec2();
        let inner = cover_rect.shrink(1.0);
        if sz.x > 0.0 && sz.y > 0.0 {
            // Center-crop to square inside the 56x56 cover box.
            let uv = if sz.x > sz.y {
                let inset = (1.0 - sz.y / sz.x) * 0.5;
                Rect::from_min_max(pos2(inset, 0.0), pos2(1.0 - inset, 1.0))
            } else {
                let inset = (1.0 - sz.x / sz.y) * 0.5;
                Rect::from_min_max(pos2(0.0, inset), pos2(1.0, 1.0 - inset))
            };
            ui.painter_at(inner)
                .image(tex.id(), inner, uv, Color32::WHITE);
        }
    } else {
        ui.painter().text(
            cover_rect.center(),
            Align2::CENTER_CENTER,
            ph::MUSIC_NOTES,
            FontId::proportional(24.0),
            theme.text_dim,
        );
    }
    ui.painter().rect_stroke(
        cover_rect,
        7.0,
        Stroke::new(1.0, theme.separator),
        StrokeKind::Inside,
    );

    // Zoom cluster anchored on the right of the audio header
    let cluster_w = zoom_cluster_width(edit.zoom.zoomed());
    let zoom_rect = Rect::from_min_max(
        pos2(
            (row_rect.right() - cluster_w).max(cover_rect.right() + 12.0),
            row_rect.center().y - TL_HEAD_HEIGHT * 0.5,
        ),
        pos2(row_rect.right(), row_rect.center().y + TL_HEAD_HEIGHT * 0.5),
    );
    let mut zoom_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("trim-audio-zoom")
            .max_rect(zoom_rect)
            .layout(egui::Layout::right_to_left(egui::Align::Center)),
    );
    draw_zoom_cluster(
        &mut zoom_ui,
        theme,
        edit,
        status,
        sh.cfg.inspector_follow_playhead,
    );

    // Title & metadata in the middle
    let meta_left = cover_rect.right() + 12.0;
    let meta_right = (zoom_rect.left() - 8.0).max(meta_left + 1.0);
    let meta_rect = Rect::from_min_max(
        pos2(meta_left, row_rect.top()),
        pos2(meta_right, row_rect.bottom()),
    );
    let mut meta_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("trim-audio-meta")
            .max_rect(meta_rect)
            .layout(egui::Layout::top_down(egui::Align::LEFT)),
    );
    meta_ui.set_clip_rect(meta_rect.intersect(ui.clip_rect()));
    meta_ui.add_space(10.0);
    let title = file_title(path);
    meta_ui.add(one_line(egui::Label::new(
        RichText::new(&title).size(13.5).strong().color(theme.text),
    )));
    meta_ui.add_space(2.0);
    let sub = if let Some(err) = &status.error {
        meta_ui.add(one_line(egui::Label::new(
            RichText::new(err).small().color(theme.error),
        )));
        None
    } else if edit.zoom.zoomed() {
        Some(zoom_range_label(edit.zoom, edit.range.duration))
    } else {
        Some(audio_meta_summary(&edit.info))
    };
    if let Some(sub) = sub {
        meta_ui.add(one_line(egui::Label::new(
            RichText::new(sub).small().color(theme.text_dim),
        )));
    }
}

fn zoom_cluster_width(zoomed: bool) -> f32 {
    let buttons = 3.0 * 24.0 + 2.0 * 2.0;
    if zoomed {
        buttons + 46.0
    } else {
        buttons + 4.0
    }
}

fn draw_zoom_cluster(
    ui: &mut Ui,
    theme: &Theme,
    edit: &mut Edit,
    status: &Status,
    follow_enabled: bool,
) {
    ui.spacing_mut().item_spacing.x = 2.0;
    let now = ui.input(|i| i.time);
    let dur = edit.range.duration;
    let min_len = edit.min_zoom_len();
    let zoomed = edit.zoom.zoomed();
    let playing = status.loaded && !status.paused && !status.eof;
    let pf = f64::from(fraction(status.position, dur));
    let anchor = (playing && follow_enabled && !edit.follow_suspended).then_some(pf);

    let btn_size = vec2(24.0, TL_HEAD_HEIGHT);
    let fit = ui
        .add_enabled(
            zoomed,
            egui::Button::new(ph::ARROWS_OUT_LINE_HORIZONTAL)
                .frame(false)
                .min_size(btn_size),
        )
        .tip("Show whole file (double-click)");
    fit.widget_info(|| WidgetInfo::labeled(WidgetType::Button, zoomed, "Show whole file"));

    let can_zoom_in = edit.zoom.len() > min_len + 1e-9;
    let zin = ui
        .add_enabled(
            can_zoom_in,
            egui::Button::new(ph::MAGNIFYING_GLASS_PLUS)
                .frame(false)
                .min_size(btn_size),
        )
        .tip("Zoom in (scroll over timeline)");
    zin.widget_info(|| WidgetInfo::labeled(WidgetType::Button, can_zoom_in, "Zoom in"));

    let zout = ui
        .add_enabled(
            zoomed,
            egui::Button::new(ph::MAGNIFYING_GLASS_MINUS)
                .frame(false)
                .min_size(btn_size),
        )
        .tip("Zoom out");
    zout.widget_info(|| WidgetInfo::labeled(WidgetType::Button, zoomed, "Zoom out"));

    let before = edit.zoom;
    if fit.clicked() {
        edit.zoom = TimeZoom::default();
        edit.follow_suspended = false;
    }
    if zin.clicked() {
        edit.zoom.zoom_at(2.0, 0.5, min_len, anchor);
    }
    if zout.clicked() {
        edit.zoom.zoom_at(0.5, 0.5, min_len, anchor);
    }
    for r in [fit, zin, zout] {
        if r.clicked_by(egui::PointerButton::Primary) {
            r.surrender_focus();
        }
    }
    if edit.zoom != before {
        edit.zoom_changed = now;
    }

    if edit.zoom.zoomed() {
        ui.add_space(4.0);
        ui.label(
            RichText::new(format!("{:.1}×", 1.0 / edit.zoom.len()))
                .small()
                .color(theme.text_dim),
        );
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_timeline_section(
    ui: &mut Ui,
    theme: &Theme,
    follow_enabled: bool,
    edit: &mut Edit,
    player: &Player,
    status: &Status,
    is_video: bool,
    compact: bool,
    track_h: f32,
    key: Option<&VisualKey>,
    wave: Option<&Result<egui::TextureHandle, String>>,
    detail: &mut DetailVisual,
) {
    let duration = edit.range.duration;
    let now = ui.input(|i| i.time);
    let playing = status.loaded && !status.paused && !status.eof;

    ui.vertical(|ui| {
        ui.spacing_mut().item_spacing.y = TL_GAP;

        // Video timeline header row (audio places its zoom cluster in the audio header).
        if is_video {
            let (head_rect, _) = ui.allocate_exact_size(
                vec2(ui.available_width(), TL_HEAD_HEIGHT),
                Sense::hover(),
            );
            let cluster_w = zoom_cluster_width(edit.zoom.zoomed());
            let zoom_rect = Rect::from_min_max(
                pos2(
                    (head_rect.right() - cluster_w).max(head_rect.left()),
                    head_rect.top(),
                ),
                head_rect.max,
            );
            let mut zoom_ui = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("trim-video-zoom")
                    .max_rect(zoom_rect)
                    .layout(egui::Layout::right_to_left(egui::Align::Center)),
            );
            draw_zoom_cluster(&mut zoom_ui, theme, edit, status, follow_enabled);

            let meta_rect = Rect::from_min_max(
                head_rect.min,
                pos2((zoom_rect.left() - 8.0).max(head_rect.left() + 1.0), head_rect.bottom()),
            );
            let meta_text = if edit.zoom.zoomed() {
                zoom_range_label(edit.zoom, duration)
            } else {
                video_meta_summary(&edit.info, compact)
            };
            let mut meta_ui = ui.new_child(
                egui::UiBuilder::new()
                    .id_salt("trim-video-meta")
                    .max_rect(meta_rect)
                    .layout(egui::Layout::left_to_right(egui::Align::Center)),
            );
            meta_ui.set_clip_rect(meta_rect.intersect(ui.clip_rect()));
            meta_ui.add(
                one_line(egui::Label::new(RichText::new(meta_text).small().color(theme.text_dim))),
            );
        }

        // Main timeline container (ruler + track)
        let tl_h = RULER_HEIGHT + 1.0 + track_h;
        let (tl_rect, _) =
            ui.allocate_exact_size(vec2(ui.available_width(), tl_h), Sense::hover());
        let ruler_rect =
            Rect::from_min_size(tl_rect.min, vec2(tl_rect.width(), RULER_HEIGHT));
        let track_rect = Rect::from_min_max(
            pos2(tl_rect.left(), ruler_rect.bottom() + 1.0),
            tl_rect.max,
        );
        let track_inner = track_rect.shrink2(vec2(TRACK_INSET, 0.0));
        let ruler_inner = ruler_rect.shrink2(vec2(TRACK_INSET, 0.0));

        let min_len = edit.min_zoom_len();
        let pf = f64::from(fraction(status.position, duration));

        // Handle scroll-wheel zoom / pan anywhere over the timeline container
        let before_zoom = edit.zoom;
        if duration > 0.0 && ui.rect_contains_pointer(tl_rect) {
            let (scroll, pinch, pointer, shift) = ui.input(|i| {
                (
                    i.smooth_scroll_delta,
                    i.zoom_delta(),
                    i.pointer.hover_pos(),
                    i.modifiers.shift,
                )
            });
            let norm_x = pointer
                .map(|p| f64::from((p.x - track_inner.left()) / track_inner.width().max(1.0)))
                .unwrap_or(0.5);
            let pan_px = if shift && scroll.x == 0.0 && scroll.y != 0.0 {
                scroll.y
            } else {
                scroll.x
            };
            let zoom_scroll = if shift && scroll.x == 0.0 { 0.0 } else { scroll.y };
            let factor = f64::from(pinch) * (f64::from(zoom_scroll) * 0.004).exp();
            if (factor - 1.0).abs() > 1e-6 {
                edit.zoom.zoom(factor, norm_x, min_len);
                if playing {
                    edit.follow_suspended = follow_enabled;
                }
            }
            if pan_px != 0.0 && edit.zoom.zoomed() {
                edit.follow_suspended = follow_enabled;
                edit.zoom
                    .pan(-f64::from(pan_px / track_inner.width().max(1.0)) * edit.zoom.len());
            }
            if scroll != Vec2::ZERO {
                ui.input_mut(|i| i.smooth_scroll_delta = Vec2::ZERO);
            }
        }

        // Interactive track/ruler (registered first so handles on top win pointer priority)
        let track_resp = ui
            .interact(tl_rect, ui.id().with("trim-timeline"), Sense::click_and_drag())
            .tip(
                "Click to seek · Drag handles to trim · Scroll to zoom · Middle-drag or Shift+scroll to pan · Double-click to fit",
            );
        track_resp.widget_info(|| {
            WidgetInfo::slider(true, status.position, "Timeline")
        });

        // Compute handle positions and interactive hit targets
        let start_x = time_to_x(
            edit.range.start,
            duration,
            edit.zoom,
            track_inner.left(),
            track_inner.width(),
        );
        let end_x = time_to_x(
            edit.range.end,
            duration,
            edit.zoom,
            track_inner.left(),
            track_inner.width(),
        );
        let (mut start_hit, mut end_hit) =
            handle_hit_ranges(start_x, end_x, track_rect.left(), track_rect.right());
        // Keep an active drag registered even if auto-panning shifts the handle briefly to the edge.
        if edit.drag == Some(Handle::Start) && start_hit.is_none() {
            start_hit = Some((track_rect.left(), track_rect.left() + HANDLE_WIDTH));
        }
        if edit.drag == Some(Handle::End) && end_hit.is_none() {
            end_hit = Some((track_rect.right() - HANDLE_WIDTH, track_rect.right()));
        }

        let start_id = ui.id().with("trim-handle-start");
        let end_id = ui.id().with("trim-handle-end");

        let start_resp = start_hit.map(|(l, r)| {
            let resp = ui.interact(
                Rect::from_x_y_ranges(l..=r, track_rect.y_range()),
                start_id,
                Sense::click_and_drag(),
            );
            resp.widget_info(|| {
                WidgetInfo::slider(true, edit.range.start, "Trim start handle")
            });
            resp.on_hover_text(format!("Start: {}", format_time(edit.range.start)))
        });
        let end_resp = end_hit.map(|(l, r)| {
            let resp = ui.interact(
                Rect::from_x_y_ranges(l..=r, track_rect.y_range()),
                end_id,
                Sense::click_and_drag(),
            );
            resp.widget_info(|| WidgetInfo::slider(true, edit.range.end, "Trim end handle"));
            resp.on_hover_text(format!("End: {}", format_time(edit.range.end)))
        });

        for resp in [Some(&track_resp), start_resp.as_ref(), end_resp.as_ref()].into_iter().flatten() {
            lock_horizontal_keys(ui, resp);
        }
        // Keyboard nudging on focused handles and timeline
        for (resp_opt, handle) in [(&start_resp, Handle::Start), (&end_resp, Handle::End)] {
            if let Some(resp) = resp_opt
                && resp.has_focus()
            {
                let step = if ui.input(|i| i.modifiers.shift) {
                    1.0
                } else {
                    0.1
                };
                let delta = if ui.input(|i| i.key_pressed(Key::ArrowLeft)) {
                    -step
                } else if ui.input(|i| i.key_pressed(Key::ArrowRight)) {
                    step
                } else {
                    0.0
                };
                if delta != 0.0 {
                    let cur = match handle {
                        Handle::Start => edit.range.start,
                        Handle::End => edit.range.end,
                    };
                    let pos = edit.set(handle, cur + delta);
                    edit.seek_paused(player, pos);
                }
            }
        }
        if track_resp.has_focus() {
            let step = if ui.input(|i| i.modifiers.shift) {
                2.0
            } else {
                0.5
            };
            if ui.input(|i| i.key_pressed(Key::ArrowLeft)) {
                edit.seek_paused(player, (status.position - step).clamp(0.0, duration));
            } else if ui.input(|i| i.key_pressed(Key::ArrowRight)) {
                edit.seek_paused(player, (status.position + step).clamp(0.0, duration));
            }
        }

        // A gesture belongs to the widget under the original press. Keep the offset from
        // the cut line so grabbing the outside of its handle never jumps the boundary.
        let primary = egui::PointerButton::Primary;
        let dt = ui.input(|i| i.stable_dt);
        let mut seek = None;
        let mut handle_active = false;
        for (resp, handle, cut_x) in [
            (&start_resp, Handle::Start, start_x),
            (&end_resp, Handle::End, end_x),
        ] {
            let Some(resp) = resp else { continue };
            if resp.hovered() || resp.dragged() {
                ui.ctx().set_cursor_icon(CursorIcon::ResizeHorizontal);
            }
            handle_active |= resp.is_pointer_button_down_on();
            let stopped = resp.drag_stopped_by(primary);
            if !(resp.dragged_by(primary) || stopped) { continue; }
            handle_active = true;
            edit.pending_seek = None;
            if let Some(p) = resp.interact_pointer_pos() {
                if edit.drag != Some(handle) {
                    let origin = ui.input(|i| i.pointer.press_origin()).unwrap_or(p);
                    edit.grab_offset = cut_x - origin.x;
                    edit.drag = Some(handle);
                }
                let x = p.x + edit.grab_offset;
                let seconds_at = |zoom| {
                    x_to_time(x, duration, zoom, track_inner.left(), track_inner.width())
                };
                let (min, max) = match handle {
                    Handle::Start => (0., edit.range.end - MIN_KEEP),
                    Handle::End => (edit.range.start + MIN_KEEP, duration),
                };
                if !stopped {
                    let pos = seconds_at(edit.zoom);
                    let pan = edge_pan_delta(p.x, track_inner.left(), track_inner.right(), edit.zoom.len(), dt)
                        .clamp(((min - pos) / duration).min(0.), ((max - pos) / duration).max(0.));
                    let prev = edit.zoom;
                    edit.zoom.pan(pan);
                    if edit.zoom != prev {
                        ui.ctx().request_repaint();
                    }
                }
                let target = edit.set(handle, seconds_at(edit.zoom));
                if stopped || now - edit.last_seek >= 0.075 {
                    seek = Some(target);
                }
            }
        }

        let scrubbing = track_resp.dragged_by(primary) || track_resp.drag_stopped_by(primary);
        let panning = track_resp.dragged_by(egui::PointerButton::Middle);
        if panning {
            edit.follow_suspended = follow_enabled;
            edit.zoom.pan(-f64::from(track_resp.drag_delta().x / track_inner.width().max(1.)) * edit.zoom.len());
        } else if track_resp.double_clicked() {
            edit.pending_seek = None;
            edit.zoom = TimeZoom::default();
            edit.follow_suspended = false;
        } else if (scrubbing || track_resp.clicked_by(primary))
            && let Some(p) = track_resp.interact_pointer_pos()
        {
            let target = x_to_time(p.x, duration, edit.zoom, track_inner.left(), track_inner.width());
            if scrubbing {
                edit.pending_seek = None;
                if track_resp.drag_stopped() || now - edit.last_seek >= 0.075 {
                    seek = Some(target);
                }
            } else {
                // Both releases of a double click are reported as clicks. Defer the first
                // seek until egui can distinguish it from a fit gesture.
                let delay = ui.ctx().options(|o| o.input_options.max_double_click_delay);
                edit.pending_seek = Some((now + delay, target));
            }
        }
        if let Some((deadline, target)) = edit.pending_seek {
            if now >= deadline {
                edit.pending_seek = None;
                seek = Some(target);
            } else {
                ui.ctx().request_repaint_after(Duration::from_secs_f64(deadline - now));
            }
        }
        let released = !ui.input(|i| i.pointer.primary_down());
        if released {
            edit.drag = None;
            if let Some((_, last)) = edit.scrub {
                seek.get_or_insert(last);
            }
        }
        if let Some(target) = seek {
            if handle_active || scrubbing || edit.scrub.is_some() {
                edit.drag_seek(player, target, playing, released);
            } else {
                edit.seek_paused(player, target);
            }
            edit.last_seek = now;
        }

        if edit.zoom != before_zoom {
            edit.zoom_changed = now;
        }

        // Follow playhead while playing (same suspend-on-pan rule as Waveform view)
        let following = follow_enabled && !edit.follow_suspended;
        if !handle_active && !scrubbing && seek.is_none() && edit.overview_grab.is_none()
            && playing && following && edit.zoom.zoomed() {
            edit.zoom = edit.zoom.following(pf, true, true);
        }

        // Recompute coordinates after any zoom/drag updates this frame
        let z = edit.zoom;
        let start_x = time_to_x(
            edit.range.start,
            duration,
            z,
            track_inner.left(),
            track_inner.width(),
        );
        let end_x = time_to_x(
            edit.range.end,
            duration,
            z,
            track_inner.left(),
            track_inner.width(),
        );
        let playhead_x = time_to_x(
            status.position,
            duration,
            z,
            track_inner.left(),
            track_inner.width(),
        );

        // ---- Paint timeline container
        let painter = ui.painter_at(tl_rect);
        let radius = CornerRadius::same(CARD_RADIUS as u8);
        let track_bg = if theme.dark { theme.bg } else { theme.surface };
        let ruler_bg = if theme.dark {
            Color32::from_black_alpha(36)
        } else {
            Color32::from_black_alpha(12)
        };
        painter.rect_filled(tl_rect, radius, theme.surface);
        painter.rect_filled(
            ruler_rect,
            CornerRadius {
                nw: CARD_RADIUS as u8,
                ne: CARD_RADIUS as u8,
                sw: 0,
                se: 0,
            },
            ruler_bg,
        );
        painter.rect_filled(
            track_rect,
            CornerRadius {
                nw: 0,
                ne: 0,
                sw: CARD_RADIUS as u8,
                se: CARD_RADIUS as u8,
            },
            track_bg,
        );
        painter.hline(
            tl_rect.x_range(),
            ruler_rect.bottom() + 0.5,
            Stroke::new(1.0, theme.separator),
        );

        // Paint ruler ticks & labels
        let view_start = z.start * duration;
        let view_end = z.end * duration;
        let ruler = ruler_ticks(view_start, view_end, ruler_inner.width());
        let label_font = FontId::proportional(10.0);
        for tick in &ruler.ticks {
            let x = ruler_inner.left() + tick.frac * ruler_inner.width();
            let h = if tick.major { 6.0 } else { 4.0 };
            let alpha = if tick.major { 0.72 } else { 0.42 };
            painter.vline(
                x,
                (ruler_rect.bottom() - h)..=ruler_rect.bottom(),
                Stroke::new(1.0, theme.text_dim.linear_multiply(alpha)),
            );
            if let Some(lbl) = &tick.label {
                painter.text(
                    pos2(x, ruler_rect.top() + 2.0),
                    Align2::CENTER_TOP,
                    lbl,
                    label_font.clone(),
                    theme.text_dim,
                );
            }
        }
        painter.text(
            pos2(ruler_inner.left(), ruler_rect.top() + 2.0),
            Align2::LEFT_TOP,
            &ruler.start_label,
            label_font.clone(),
            theme.text_dim,
        );
        painter.text(
            pos2(ruler_inner.right(), ruler_rect.top() + 2.0),
            Align2::RIGHT_TOP,
            &ruler.end_label,
            label_font,
            theme.text_dim,
        );

        // Calm center baseline inside the track
        let track_painter = ui.painter_at(track_rect);
        track_painter.hline(
            track_inner.x_range(),
            track_rect.center().y,
            Stroke::new(1.0, theme.separator.linear_multiply(0.75)),
        );

        // Waveform picture (whole-track cropped + sharp zoomed detail overlay)
        let wave_pad_y = if is_video { 6.0 } else { 10.0 };
        let wave_rect = track_inner.shrink2(vec2(0.0, wave_pad_y));
        if let Some(Ok(tex)) = wave {
            track_painter.image(
                tex.id(),
                wave_rect,
                Rect::from_min_max(pos2(z.start as f32, 0.0), pos2(z.end as f32, 1.0)),
                Color32::WHITE,
            );
            if z.zoomed() && duration > 0.0 && duration <= MAX_SECONDS && let Some(key) = key {
                let (s, e) = (z.start * duration, z.end * duration);
                if let Some((ds, de, dtex)) = detail.ready(key, s..e, ui.ctx()) {
                    let (a, b) = (s.max(ds), e.min(de));
                    if b > a {
                        let sx = |v: f64| {
                            wave_rect.left() + ((v - s) / (e - s)) as f32 * wave_rect.width()
                        };
                        let u = |v: f64| ((v - ds) / (de - ds)) as f32;
                        let r = Rect::from_x_y_ranges(sx(a)..=sx(b), wave_rect.y_range());
                        track_painter.rect_filled(r, 0.0, track_bg);
                        track_painter.hline(
                            r.x_range(),
                            track_rect.center().y,
                            Stroke::new(1.0, theme.separator.linear_multiply(0.75)),
                        );
                        track_painter.image(
                            dtex.id(),
                            r,
                            Rect::from_min_max(pos2(u(a), 0.0), pos2(u(b), 1.0)),
                            Color32::WHITE,
                        );
                    }
                }
                let px = wave_rect.width() * ui.ctx().pixels_per_point();
                let width_bucket = (px.ceil() as usize).div_ceil(64);
                if width_bucket != edit.detail_pixel_width {
                    edit.detail_pixel_width = width_bucket;
                    edit.zoom_changed = now;
                }
                let remaining = edit.zoom_changed + 0.25 - now;
                if remaining <= 0.0 {
                    if let Some((start, end, width)) = detail.next_window(
                        key,
                        s..e,
                        duration,
                        px,
                        playing && following,
                        ui.input(|i| i.max_texture_side),
                    ) {
                        detail.request(key, start, end, width, ui.ctx());
                    }
                } else {
                    ui.ctx()
                        .request_repaint_after(Duration::from_secs_f64(remaining));
                }
            } else {
                detail.cancel();
            }
        } else {
            detail.cancel();
        }

        // Cut shading (black ~58% on dark, softer on light)
        let cut_fill = if theme.dark {
            Color32::from_black_alpha(148)
        } else {
            Color32::from_black_alpha(108)
        };
        let left_cut_r = start_x.clamp(track_rect.left(), track_rect.right());
        if left_cut_r > track_rect.left() {
            track_painter.rect_filled(
                Rect::from_x_y_ranges(track_rect.left()..=left_cut_r, track_rect.y_range()),
                0.0,
                cut_fill,
            );
        }
        let right_cut_l = end_x.clamp(track_rect.left(), track_rect.right());
        if right_cut_l < track_rect.right() {
            track_painter.rect_filled(
                Rect::from_x_y_ranges(right_cut_l..=track_rect.right(), track_rect.y_range()),
                0.0,
                cut_fill,
            );
        }

        // Kept range: faint accent wash + 2.5 pt top & bottom rails
        let keep_l = start_x.clamp(track_rect.left(), track_rect.right());
        let keep_r = end_x.clamp(track_rect.left(), track_rect.right());
        if keep_r > keep_l {
            let keep_rect = Rect::from_x_y_ranges(keep_l..=keep_r, track_rect.y_range());
            track_painter.rect_filled(keep_rect, 0.0, theme.accent.linear_multiply(0.09));
            let rail = 2.5;
            track_painter.rect_filled(
                Rect::from_min_max(keep_rect.min, pos2(keep_rect.right(), keep_rect.top() + rail)),
                0.0,
                theme.accent,
            );
            track_painter.rect_filled(
                Rect::from_min_max(
                    pos2(keep_rect.left(), keep_rect.bottom() - rail),
                    keep_rect.max,
                ),
                0.0,
                theme.accent,
            );
        }

        // Trim handles: 14 pt wide sitting OUTSIDE the kept range
        let grip_half_h = if is_video { 9.0 } else { 13.0 };
        let draw_handle = |rect: Rect, corners: CornerRadius, resp: Option<&egui::Response>| {
            let hot = resp.is_some_and(|r| r.hovered() || r.dragged());
            let focused = resp.is_some_and(egui::Response::has_focus);
            let (fill, label) = if hot {
                (theme.cursor, theme.cursor_label())
            } else {
                (theme.accent, theme.accent_label())
            };
            track_painter.rect_filled(rect, corners, fill);
            if focused {
                track_painter.rect_stroke(
                    rect,
                    corners,
                    Stroke::new(1.5, label),
                    StrokeKind::Inside,
                );
            }
            let cx = rect.center().x;
            let cy = rect.center().y;
            let grip = Stroke::new(1.5, label.linear_multiply(0.88));
            track_painter.vline(cx - 1.75, (cy - grip_half_h)..=(cy + grip_half_h), grip);
            track_painter.vline(cx + 1.75, (cy - grip_half_h)..=(cy + grip_half_h), grip);
        };

        if start_x >= track_rect.left() && start_x <= track_rect.right() + HANDLE_WIDTH {
            let rect = Rect::from_x_y_ranges(
                (start_x - HANDLE_WIDTH)..=start_x,
                track_rect.y_range(),
            );
            draw_handle(
                rect,
                CornerRadius {
                    nw: 5,
                    sw: 5,
                    ne: 0,
                    se: 0,
                },
                start_resp.as_ref(),
            );
        }
        if end_x >= track_rect.left() - HANDLE_WIDTH && end_x <= track_rect.right() {
            let rect = Rect::from_x_y_ranges(end_x..=(end_x + HANDLE_WIDTH), track_rect.y_range());
            draw_handle(
                rect,
                CornerRadius {
                    nw: 0,
                    sw: 0,
                    ne: 5,
                    se: 5,
                },
                end_resp.as_ref(),
            );
        }

        // Playhead painted over BOTH ruler and track
        if playhead_x >= track_inner.left() - 1.0 && playhead_x <= track_inner.right() + 1.0 {
            let halo = if theme.dark {
                Color32::from_black_alpha(155)
            } else {
                Color32::from_white_alpha(185)
            };
            painter.vline(playhead_x, track_rect.y_range(), Stroke::new(4.0, halo));
            painter.vline(playhead_x, track_rect.y_range(), Stroke::new(2.0, theme.text));
            let cap_top = track_rect.top() - 6.0;
            let cap_tip = track_rect.top() + 0.5;
            painter.add(egui::Shape::convex_polygon(
                vec![
                    pos2(playhead_x - 5.0, cap_top),
                    pos2(playhead_x + 5.0, cap_top),
                    pos2(playhead_x, cap_tip),
                ],
                theme.text,
                Stroke::NONE,
            ));
        }

        // Outer border of timeline container (plus subtle focus ring when focused)
        let border = if track_resp.has_focus() {
            Stroke::new(1.5, theme.cursor)
        } else {
            Stroke::new(1.0, theme.separator)
        };
        painter.rect_stroke(tl_rect, radius, border, StrokeKind::Inside);

        // ---- 18 pt zoomed overview strip (minimap)
        if z.zoomed() {
            draw_overview_strip(ui, theme, edit, status, follow_enabled, wave);
        } else {
            edit.overview_grab = None;
        }
    });
}

fn lock_horizontal_keys(ui: &Ui, response: &egui::Response) {
    if response.has_focus() {
        ui.memory_mut(|m| {
            m.set_focus_lock_filter(
                response.id,
                egui::EventFilter {
                    horizontal_arrows: true,
                    ..Default::default()
                },
            )
        });
    }
}

fn draw_overview_strip(
    ui: &mut Ui,
    theme: &Theme,
    edit: &mut Edit,
    status: &Status,
    follow_enabled: bool,
    wave: Option<&Result<egui::TextureHandle, String>>,
) {
    let now = ui.input(|i| i.time);
    let duration = edit.range.duration;
    let (strip, bar) = ui.allocate_exact_size(
        vec2(ui.available_width(), MINIMAP_HEIGHT),
        Sense::click_and_drag(),
    );
    bar.widget_info(|| WidgetInfo::labeled(WidgetType::Slider, true, "Timeline overview"));

    let z = edit.zoom;
    let (thumb_x, thumb_w) = overview_thumb(strip.left(), strip.width(), z);
    let free = (strip.width() - thumb_w).max(1.0);
    let span = (1.0 - z.len()).max(1e-9);
    let thumb = Rect::from_x_y_ranges(thumb_x..=thumb_x + thumb_w, strip.y_range());

    lock_horizontal_keys(ui, &bar);
    if bar.has_focus() {
        let step = 0.1 * z.len();
        if ui.input(|i| i.key_pressed(Key::ArrowLeft)) {
            edit.zoom.pan(-step);
            edit.follow_suspended = follow_enabled;
            edit.zoom_changed = now;
        } else if ui.input(|i| i.key_pressed(Key::ArrowRight)) {
            edit.zoom.pan(step);
            edit.follow_suspended = follow_enabled;
            edit.zoom_changed = now;
        }
    }

    let primary = egui::PointerButton::Primary;
    if (bar.is_pointer_button_down_on() && ui.input(|i| i.pointer.primary_down())
        || bar.drag_stopped_by(primary)
        || bar.clicked_by(primary))
        && let Some(p) = bar.interact_pointer_pos()
    {
        let offset = edit.overview_grab.get_or_insert_with(|| {
            let press = ui.input(|i| i.pointer.press_origin()).unwrap_or(p);
            if thumb.contains(press) {
                press.x - thumb_x
            } else {
                thumb_w * 0.5
            }
        });
        let start = f64::from((p.x - strip.left() - *offset) / free) * span;
        edit.zoom.pan(start.clamp(0.0, span) - edit.zoom.start);
    }
    if !ui.input(|i| i.pointer.primary_down()) {
        edit.overview_grab = None;
    }

    if edit.zoom != z {
        edit.follow_suspended = follow_enabled;
        edit.zoom_changed = now;
        ui.ctx().request_repaint();
    }
    if bar.drag_stopped() && bar.contains_pointer() {
        bar.surrender_focus();
    }

    let active = bar.hovered() || bar.dragged();
    if bar.dragged() {
        ui.ctx().set_cursor_icon(CursorIcon::Grabbing);
    } else if active {
        ui.ctx().set_cursor_icon(CursorIcon::Grab);
    }

    let painter = ui.painter_at(strip);
    painter.rect_filled(strip, 5.0, theme.surface);

    // Whole-file faint waveform inside the overview strip
    if let Some(Ok(tex)) = wave {
        painter.image(
            tex.id(),
            strip.shrink2(vec2(2.0, 3.0)),
            Rect::from_min_max(pos2(0.0, 0.0), pos2(1.0, 1.0)),
            Color32::from_white_alpha(90),
        );
    }

    // Kept range highlight across the whole file
    if duration > 0.0 {
        let kl =
            strip.left() + strip.width() * (edit.range.start / duration).clamp(0.0, 1.0) as f32;
        let kr = strip.left() + strip.width() * (edit.range.end / duration).clamp(0.0, 1.0) as f32;
        let keep_r = Rect::from_x_y_ranges(kl..=kr, strip.y_range());
        painter.rect_filled(keep_r, 0.0, theme.accent.linear_multiply(0.22));
        painter.vline(kl, strip.y_range(), Stroke::new(2.0, theme.accent));
        painter.vline(kr, strip.y_range(), Stroke::new(2.0, theme.accent));

        // Playhead hairline
        let px = strip.left() + strip.width() * fraction(status.position, duration);
        painter.vline(
            px,
            strip.y_range(),
            Stroke::new(1.5, theme.text.linear_multiply(0.85)),
        );
    }

    // Draggable viewport thumb
    let (tx, tw) = overview_thumb(strip.left(), strip.width(), edit.zoom);
    let view_thumb =
        Rect::from_x_y_ranges(tx..=tx + tw, (strip.top() + 1.0)..=(strip.bottom() - 1.0));
    painter.rect_filled(view_thumb, 4.0, theme.text.linear_multiply(0.12));
    painter.rect_stroke(
        view_thumb,
        4.0,
        Stroke::new(1.5, if active { theme.accent } else { theme.text }),
        StrokeKind::Inside,
    );

    let border = if bar.has_focus() {
        Stroke::new(1.5, theme.cursor)
    } else {
        Stroke::new(1.0, theme.separator)
    };
    painter.rect_stroke(strip, 5.0, border, StrokeKind::Inside);
}

fn measure_text(ui: &Ui, text: &str, font: FontId) -> f32 {
    ui.painter()
        .layout_no_wrap(text.to_string(), font, Color32::WHITE)
        .size()
        .x
}

fn measure_time_field_width(ui: &Ui, duration: f64) -> f32 {
    let font = egui::TextStyle::Body.resolve(ui.style());
    (measure_text(ui, &format_time(duration), font) + 18.0).max(58.0)
}

fn transport_row_height(ui: &Ui) -> f32 {
    30.0_f32.max(ui.spacing().interact_size.y)
}

fn transport_button_size(ui: &Ui) -> Vec2 {
    let font = egui::TextStyle::Button.resolve(ui.style());
    let width = measure_text(ui, &format!("{} Pause", ph::PAUSE), font.clone()).max(measure_text(
        ui,
        &format!("{} Play", ph::PLAY),
        font,
    ));
    vec2(
        (width + 2. * ui.spacing().button_padding.x + 4.).ceil(),
        transport_row_height(ui),
    )
}

fn transport_clock_width(ui: &Ui, duration: f64) -> f32 {
    measure_text(
        ui,
        &format_time(duration),
        egui::TextStyle::Monospace.resolve(ui.style()),
    )
    .ceil()
}

fn measure_transport_single_row_width(ui: &Ui, duration: f64, field_w: f32) -> f32 {
    let body = egui::TextStyle::Body.resolve(ui.style());
    let mark_font = FontId::proportional(12.0);
    let small = egui::TextStyle::Small.resolve(ui.style());
    let pad = 2.0 * ui.spacing().button_padding.x;
    let sample_t = format_time(duration);
    let total_t = total_time(duration);
    let play_w = transport_button_size(ui).x;
    let clock_w =
        transport_clock_width(ui, duration) + measure_text(ui, &format!("/ {total_t}"), body) + 3.;
    let marks_w = measure_text(ui, "Set start", mark_font.clone())
        + pad
        + field_w
        + 4.0
        + 10.0
        + measure_text(ui, "Set end", mark_font)
        + pad
        + field_w
        + 4.0;
    let keeps_w = measure_text(ui, &format!("Keeps {sample_t} of {total_t}"), small) + 16.0;
    play_w + clock_w + marks_w + keeps_w + 46.0
}

fn draw_transport_row(
    ui: &mut Ui,
    theme: &Theme,
    edit: &mut Edit,
    player: &Player,
    status: &Status,
    field_w: f32,
    single_row: bool,
) {
    let duration = edit.range.duration;
    let playing = status.loaded && !status.paused && !status.eof;
    let row_h = transport_row_height(ui);

    let draw_play = |ui: &mut Ui, edit: &mut Edit| {
        let label = if playing {
            format!("{} Pause", ph::PAUSE)
        } else {
            format!("{} Play", ph::PLAY)
        };
        let can_play = status.loaded && status.error.is_none();
        let size = transport_button_size(ui);
        // Fixed-size custom paint avoids egui's stroke/padding delta between inactive and active
        // button states, so pressing Play/Pause never shifts the rows below by 2 pt.
        let btn = ui
            .add_enabled_ui(can_play, |ui| {
                let (rect, response) = ui.allocate_exact_size(size, Sense::click());
                if ui.is_rect_visible(rect) {
                    let pressed = response.is_pointer_button_down_on();
                    let fill = if !can_play {
                        theme.surface.gamma_multiply(0.75)
                    } else if pressed {
                        theme.accent.gamma_multiply(0.32)
                    } else if response.hovered() {
                        theme.hover
                    } else {
                        theme.surface
                    };
                    let stroke = if response.has_focus() {
                        Stroke::new(1.5, theme.cursor)
                    } else if pressed {
                        Stroke::new(1.0, theme.accent.gamma_multiply(0.6))
                    } else {
                        Stroke::new(1.0, theme.separator)
                    };
                    let text_color = if can_play { theme.text } else { theme.text_dim };
                    let painter = ui.painter();
                    painter.rect_filled(rect, 6.0, fill);
                    painter.rect_stroke(rect, 6.0, stroke, StrokeKind::Inside);
                    let font = egui::TextStyle::Button.resolve(ui.style());
                    let galley = painter.layout_no_wrap(label, font, text_color);
                    painter.galley(rect.center() - galley.size() * 0.5, galley, text_color);
                }
                response
            })
            .inner;
        btn.widget_info(|| {
            WidgetInfo::labeled(
                WidgetType::Button,
                can_play,
                if playing { "Pause" } else { "Play" },
            )
        });
        if clicked(btn) {
            if playing {
                pause(player);
            } else {
                edit.play(player, status);
            }
        }
    };

    let draw_clock = |ui: &mut Ui| {
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 3.0;
            let size = vec2(
                transport_clock_width(ui, duration),
                ui.text_style_height(&egui::TextStyle::Monospace),
            );
            ui.add_sized(
                size,
                one_line(
                    egui::Label::new(
                        RichText::new(format_time(status.position))
                            .monospace()
                            .color(theme.text),
                    )
                    .halign(egui::Align::Min),
                ),
            );
            ui.add(
                egui::Label::new(
                    RichText::new(format!("/ {}", total_time(duration))).color(theme.text_dim),
                )
                .wrap_mode(egui::TextWrapMode::Extend),
            );
        });
    };

    let time_field_id = ui.id().with("trim-time");
    let draw_mark = |ui: &mut Ui, edit: &mut Edit, handle: Handle| {
        let (idx, btn_label, field_label, tip) = match handle {
            Handle::Start => (
                0,
                "Set start",
                "Start time",
                "Set start to current playhead",
            ),
            Handle::End => (1, "Set end", "End time", "Set end to current playhead"),
        };
        ui.horizontal(|ui| {
            ui.spacing_mut().item_spacing.x = 4.0;
            let btn = ui
                .add_enabled(
                    status.loaded,
                    egui::Button::new(RichText::new(btn_label).size(12.0).color(theme.text))
                        .fill(theme.surface)
                        .corner_radius(6.0)
                        .min_size(vec2(0.0, 28.0)),
                )
                .tip(tip);
            if clicked(btn) {
                let pos = edit.set(handle, status.position);
                edit.seek_paused(player, pos);
            }
            let response = ui.add_sized(
                vec2(field_w, 28.0),
                egui::TextEdit::singleline(&mut edit.fields[idx])
                    .id(time_field_id.with(idx))
                    .horizontal_align(egui::Align::Center)
                    .vertical_align(egui::Align::Center)
                    .font(egui::TextStyle::Body),
            );
            response.widget_info(|| WidgetInfo::labeled(WidgetType::TextEdit, true, field_label));
            if parse_time(&edit.fields[idx]).is_none() {
                ui.painter().rect_stroke(
                    response.rect,
                    3.,
                    Stroke::new(1.5, theme.error),
                    StrokeKind::Inside,
                );
                response
                    .clone()
                    .hover_text("Enter seconds, m:ss or h:mm:ss.");
            }
            if response.lost_focus() {
                let old = [edit.range.start, edit.range.end][idx];
                let text = &edit.fields[idx];
                if *text != format_time(old) {
                    let Some(time) = parse_time(text) else { return };
                    let pos = edit.set(handle, time);
                    edit.seek_paused(player, pos);
                }
            }
        });
    };

    let kept_text = format_time(edit.range.end - edit.range.start);
    let total_text = total_time(duration);

    if single_row {
        ui.horizontal(|ui| {
            ui.set_min_height(row_h);
            ui.spacing_mut().item_spacing.x = 8.0;
            draw_play(ui, edit);
            draw_clock(ui);

            // Subtle 1 x 18 pt vertical divider
            let (div, _) = ui.allocate_exact_size(vec2(5.0, 18.0), Sense::hover());
            ui.painter().vline(
                div.center().x,
                div.y_range(),
                Stroke::new(1.0, theme.separator),
            );

            draw_mark(ui, edit, Handle::Start);
            draw_mark(ui, edit, Handle::End);

            ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                ui.spacing_mut().item_spacing.x = 3.0;
                ui.add(
                    egui::Label::new(
                        RichText::new(format!("of {total_text}"))
                            .small()
                            .color(theme.text_dim),
                    )
                    .wrap_mode(egui::TextWrapMode::Extend),
                );
                ui.add(
                    egui::Label::new(RichText::new(&kept_text).small().strong().color(theme.text))
                        .wrap_mode(egui::TextWrapMode::Extend),
                );
                ui.add(
                    egui::Label::new(RichText::new("Keeps").small().color(theme.text_dim))
                        .wrap_mode(egui::TextWrapMode::Extend),
                );
            });
        });
    } else {
        // Two tidy balanced rows in narrow Inspector
        ui.vertical(|ui| {
            ui.spacing_mut().item_spacing.y = 4.0;
            ui.horizontal(|ui| {
                ui.set_min_height(row_h);
                ui.spacing_mut().item_spacing.x = 6.0;
                draw_play(ui, edit);
                draw_clock(ui);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    ui.spacing_mut().item_spacing.x = 3.0;
                    ui.add(
                        egui::Label::new(
                            RichText::new(&kept_text).small().strong().color(theme.text),
                        )
                        .wrap_mode(egui::TextWrapMode::Extend),
                    );
                    ui.add(
                        egui::Label::new(RichText::new("Keeps").small().color(theme.text_dim))
                            .wrap_mode(egui::TextWrapMode::Extend),
                    );
                });
            });
            ui.horizontal(|ui| {
                ui.set_min_height(row_h);
                draw_mark(ui, edit, Handle::Start);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    draw_mark(ui, edit, Handle::End);
                });
            });
        });
    }
}

fn estimate_options_body_height(exact: bool, is_video: bool, two_cols: bool) -> f32 {
    match (exact, is_video, two_cols) {
        (false, _, true) => 96.0,
        (false, _, false) => 165.0,
        (true, true, true) => 228.0,
        (true, false, true) => 162.0,
        (true, true, false) => 360.0,
        (true, false, false) => 260.0,
    }
}

#[allow(clippy::too_many_arguments)]
fn draw_options_card(
    ui: &mut Ui,
    theme: &Theme,
    edit: &mut Edit,
    is_video: bool,
    two_cols: bool,
    compact: bool,
    drawer_max_h: f32,
    options_open: &mut bool,
    path: &Path,
    estimate: Option<&SizeEstimate>,
) -> Option<f32> {
    let summary = options_summary(edit.exact, edit.settings, is_video, estimate, compact);
    let mut measured_body_h = None;

    egui::Frame::new()
        .fill(if *options_open {
            theme.surface
        } else {
            Color32::TRANSPARENT
        })
        .corner_radius(CornerRadius::same(CARD_RADIUS as u8))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 0.0;

            // Clickable 36 pt summary bar
            let (bar_rect, bar_resp) =
                ui.allocate_exact_size(vec2(ui.available_width(), OPTS_BAR_HEIGHT), Sense::click());
            bar_resp.widget_info(|| {
                WidgetInfo::selected(
                    WidgetType::Button,
                    true,
                    *options_open,
                    format!("Options: {}", summary.plain_text()),
                )
            });
            if bar_resp.hovered() {
                ui.painter().rect_filled(
                    bar_rect,
                    if *options_open {
                        CornerRadius {
                            nw: CARD_RADIUS as u8,
                            ne: CARD_RADIUS as u8,
                            sw: 0,
                            se: 0,
                        }
                    } else {
                        CornerRadius::same(CARD_RADIUS as u8)
                    },
                    theme.hover,
                );
            }
            if bar_resp.has_focus() {
                ui.painter().rect_stroke(
                    bar_rect,
                    CornerRadius::same(CARD_RADIUS as u8),
                    Stroke::new(1.5, theme.cursor),
                    StrokeKind::Inside,
                );
            }
            if clicked(bar_resp.clone()) {
                *options_open = !*options_open;
            }

            // Paint summary bar contents
            let inner = bar_rect.shrink2(vec2(12.0, 0.0));
            let cy = inner.center().y;
            let painter = ui.painter_at(inner);

            // Left sliders icon
            painter.text(
                pos2(inner.left(), cy),
                Align2::LEFT_CENTER,
                ph::SLIDERS_HORIZONTAL,
                FontId::proportional(15.0),
                theme.text_dim,
            );

            // Right disclosure label + chevron
            let chev = if *options_open {
                ph::CARET_UP
            } else {
                ph::CARET_DOWN
            };
            let right_font = FontId::proportional(12.5);
            let chev_galley = painter.layout_no_wrap(
                chev.to_string(),
                FontId::proportional(13.0),
                theme.text_dim,
            );
            let opts_galley = painter.layout_no_wrap("Options".into(), right_font, theme.text);
            let chev_x = inner.right() - chev_galley.size().x;
            let opts_x = chev_x - 4.0 - opts_galley.size().x;
            painter.galley(
                pos2(chev_x, cy - chev_galley.size().y * 0.5),
                chev_galley,
                theme.text_dim,
            );
            painter.galley(
                pos2(opts_x, cy - opts_galley.size().y * 0.5),
                opts_galley,
                theme.text,
            );

            // Middle summary text (mode + estimated output size)
            let sum_left = inner.left() + 23.0;
            let sum_right = (opts_x - 10.0).max(sum_left + 1.0);
            let sum_rect =
                Rect::from_min_max(pos2(sum_left, inner.top()), pos2(sum_right, inner.bottom()));
            let sum_painter = ui.painter_at(sum_rect);
            let sum_font = FontId::proportional(12.5);
            let mut x = sum_left;

            let lead_g =
                sum_painter.layout_no_wrap(summary.lead.clone(), sum_font.clone(), theme.text);
            let size_str = summary
                .size_note
                .as_deref()
                .map(|s| format!(" · {s}"))
                .unwrap_or_default();
            let size_g = sum_painter.layout_no_wrap(size_str, sum_font.clone(), theme.text_dim);
            let avail = sum_right - x;
            if lead_g.size().x + size_g.size().x <= avail {
                let lw = lead_g.size().x;
                sum_painter.galley(pos2(x, cy - lead_g.size().y * 0.5), lead_g, theme.text);
                x += lw;
                sum_painter.galley(pos2(x, cy - size_g.size().y * 0.5), size_g, theme.text_dim);
            } else {
                let combined = summary.plain_text();
                bar_resp.hover_text(&combined);
                let elided = middle_elide(&combined, avail, |s| {
                    sum_painter
                        .layout_no_wrap(s.to_string(), sum_font.clone(), theme.text)
                        .size()
                        .x
                });
                let g = sum_painter.layout_no_wrap(elided, sum_font, theme.text);
                sum_painter.galley(pos2(x, cy - g.size().y * 0.5), g, theme.text);
            }

            // Expanded options drawer
            if *options_open {
                let sep_y = ui.cursor().top();
                ui.painter()
                    .hline(bar_rect.x_range(), sep_y, Stroke::new(1.0, theme.separator));
                ui.add_space(1.0);
                let out = egui::ScrollArea::vertical()
                    .id_salt("trim-options")
                    .max_height(drawer_max_h)
                    .auto_shrink([false, true])
                    .show(ui, |ui| {
                        egui::Frame::new()
                            .inner_margin(Margin {
                                left: 14,
                                right: 14,
                                top: 6,
                                bottom: 12,
                            })
                            .show(ui, |ui| {
                                ui.set_width(ui.available_width());
                                edit.options_body(ui, theme, two_cols, estimate);
                                if edit.exact
                                    && let Some(err) = edit.validation(&edit.job(path))
                                {
                                    ui.add_space(6.0);
                                    let err = no_lone_word_in(ui, &err, egui::TextStyle::Body);
                                    ui.colored_label(theme.error, err);
                                }
                            });
                    });
                measured_body_h = Some(out.content_size.y);
            }
        });

    measured_body_h
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum SaveChoice {
    Replace,
    Copy,
}

enum FooterContent<'a> {
    Loading(&'a str),
    Output {
        copy_name: String,
        orig_name: String,
        is_video: bool,
        hint: Option<&'a str>,
    },
}

fn draw_footer(
    ui: &mut Ui,
    theme: &Theme,
    content: FooterContent<'_>,
    can_save: bool,
    disabled_reason: Option<&str>,
) -> (bool, Option<SaveChoice>) {
    let mut cancel = false;
    let mut save_choice = None;
    let row_rect = ui.max_rect();

    // Right-aligned Cancel and Save ⌄ buttons (30 pt high)
    let cancel_w = 72.0;
    let save_w = 88.0;
    let btns_w = cancel_w + 8.0 + save_w;
    let btns_rect = Rect::from_min_max(
        pos2(
            (row_rect.right() - btns_w).max(row_rect.left()),
            row_rect.top(),
        ),
        row_rect.max,
    );
    let mut btns_ui = ui.new_child(
        egui::UiBuilder::new()
            .id_salt("trim-footer-buttons")
            .max_rect(btns_rect)
            .layout(egui::Layout::left_to_right(egui::Align::Center)),
    );
    btns_ui.spacing_mut().item_spacing.x = 8.0;

    let back = btns_ui.add(
        egui::Button::new(RichText::new("Cancel").color(theme.text))
            .fill(theme.text.gamma_multiply(0.08))
            .corner_radius(6.0)
            .min_size(vec2(cancel_w, FOOTER_BTN_HEIGHT)),
    );
    if clicked(back) {
        cancel = true;
    }

    let save_fill = if can_save {
        theme.accent
    } else {
        theme.accent.linear_multiply(0.38)
    };
    let save_fg = if can_save {
        theme.accent_label()
    } else {
        theme.selection_text.linear_multiply(0.65)
    };
    let mut go = btns_ui.add_enabled(
        can_save,
        egui::Button::new(
            RichText::new(format!("Save  {}", ph::CARET_DOWN))
                .strong()
                .color(save_fg),
        )
        .fill(save_fill)
        .corner_radius(6.0)
        .min_size(vec2(save_w, FOOTER_BTN_HEIGHT)),
    );
    go.widget_info(|| WidgetInfo::labeled(WidgetType::Button, can_save, "Save"));
    if let Some(reason) = disabled_reason {
        go = go.disabled_hover_text(reason);
    }
    if can_save {
        let (replace_tip, copy_tip) = match &content {
            FooterContent::Output {
                copy_name,
                orig_name,
                ..
            } => (
                format!("Replace {orig_name} (original moves to Trash; Undo restores it)"),
                format!("Save a new copy as {copy_name}"),
            ),
            FooterContent::Loading(_) => (
                "Replace original (moves original to Trash; Undo restores it)".to_string(),
                "Save a new copy next to the original file".to_string(),
            ),
        };
        menu::popup(
            egui::Popup::menu(&go).align(egui::RectAlign::TOP_END),
            |ui| {
                let row = Row::new(ph::FLOPPY_DISK, "Save").trailing("Replace");
                let save_orig = ui.add(row.tip(replace_tip));
                if save_orig.clicked() {
                    save_choice = Some(SaveChoice::Replace);
                    ui.close();
                }
                let row = Row::new(ph::COPY, "Save as copy").trailing("New file");
                let save_copy = ui.add(row.tip(copy_tip));
                if save_copy.clicked() {
                    save_choice = Some(SaveChoice::Copy);
                    ui.close();
                }
            },
        );
    }

    // Left-aligned single-line middle-elided output filename
    let left_rect = Rect::from_min_max(
        row_rect.min,
        pos2(
            (btns_rect.left() - 10.0).max(row_rect.left() + 1.0),
            row_rect.bottom(),
        ),
    );
    let font = FontId::proportional(12.0);
    let cy = left_rect.center().y;
    let painter = ui.painter_at(left_rect);

    match content {
        FooterContent::Loading(text) => {
            if !text.is_empty() {
                painter.text(
                    pos2(left_rect.left(), cy),
                    Align2::LEFT_CENTER,
                    text,
                    font,
                    theme.text_dim,
                );
            }
        }
        FooterContent::Output {
            copy_name,
            is_video,
            hint,
            ..
        } => {
            let icon = if is_video {
                ph::FILE_VIDEO
            } else {
                ph::FILE_AUDIO
            };
            painter.text(
                pos2(left_rect.left(), cy),
                Align2::LEFT_CENTER,
                icon,
                FontId::proportional(14.0),
                theme.text_dim,
            );
            let text_left = left_rect.left() + 20.0;
            let avail = (left_rect.right() - text_left).max(1.0);
            let display_full = if let Some(hint) = hint {
                let with_hint = format!("{copy_name} · {hint}");
                if measure_text(ui, &with_hint, font.clone()) <= avail {
                    with_hint
                } else {
                    copy_name.clone()
                }
            } else {
                copy_name.clone()
            };
            let elided = middle_elide(&display_full, avail, |s| measure_text(ui, s, font.clone()));
            painter.text(
                pos2(text_left, cy),
                Align2::LEFT_CENTER,
                &elided,
                font,
                theme.text.linear_multiply(0.88),
            );
            let tip = match hint {
                Some(h) => format!("{copy_name}\n{h}"),
                None => copy_name,
            };
            ui.interact(left_rect, ui.id().with("trim-footer-name"), Sense::hover())
                .hover_text(&tip);
        }
    }

    (cancel, save_choice)
}

pub(super) fn pause(player: &Player) {
    player.pause(true);
    player.end(None);
}

fn clicked(response: egui::Response) -> bool {
    if response.clicked() {
        if response.clicked_by(egui::PointerButton::Primary) {
            response.surrender_focus();
        }
        true
    } else {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::media_edit::{Kind, Stream};

    fn sample_video_info() -> MediaInfo {
        MediaInfo {
            duration: 32.6,
            format: "mov,mp4,m4a,3gp,3g2,mj2".into(),
            size: 10_000_000,
            streams: vec![
                Stream {
                    index: 0,
                    kind: Kind::Video,
                    codec: "h264".into(),
                    width: 1920,
                    height: 1080,
                    pixel_format: "yuv420p".into(),
                    frame_rate: Some(29.97),
                    channels: None,
                    sample_rate: None,
                    bit_rate: None,
                },
                Stream {
                    index: 1,
                    kind: Kind::Audio,
                    codec: "aac".into(),
                    width: 0,
                    height: 0,
                    pixel_format: String::new(),
                    frame_rate: None,
                    channels: Some(2),
                    sample_rate: Some(48000),
                    bit_rate: Some(160_000),
                },
            ],
        }
    }

    fn sample_audio_info() -> MediaInfo {
        MediaInfo {
            duration: 228.0,
            format: "flac".into(),
            size: 30_000_000,
            streams: vec![Stream {
                index: 0,
                kind: Kind::Audio,
                codec: "flac".into(),
                width: 0,
                height: 0,
                pixel_format: String::new(),
                frame_rate: None,
                channels: Some(2),
                sample_rate: Some(48000),
                bit_rate: None,
            }],
        }
    }

    #[test]
    fn editor_jobs_match_46a266c() {
        use media::{Audio, AudioCodec, Video, VideoCodec};

        for (path, info, copy_format) in [
            ("clip.mp4", sample_video_info(), Some(Container::Mp4)),
            ("song.flac", sample_audio_info(), Some(Container::Flac)),
            ("clip.avi", sample_video_info(), None),
        ] {
            let path = Path::new(path);
            let video_source = info.video().is_some();
            let mut edit = Edit::new(info, path).unwrap();
            // The old closed/default state ran the same copy preflight as the radio buttons.
            assert_eq!(edit.exact, copy_format.is_none());
            assert_eq!(edit.settings, convert::Settings::default());
            assert!(!edit.replace);
            for (video_name, video_codec) in [
                ("H264", Some(VideoCodec::H264)),
                ("Hevc", Some(VideoCodec::Hevc)),
                ("Av1", Some(VideoCodec::Av1)),
                ("AudioOnly", None),
            ] {
                for (audio_name, codec, audio_container) in [
                    ("Mp3", AudioCodec::Mp3, Container::Mp3),
                    ("Opus", AudioCodec::Opus, Container::Opus),
                    ("Flac", AudioCodec::Flac, Container::Flac),
                    ("Wav", AudioCodec::Wav, Container::Wav),
                ] {
                    for quality in 0..=100 {
                        let kbps = match quality {
                            0..=16 => 64,
                            17..=33 => 96,
                            34..=49 => 128,
                            50..=66 => 160,
                            67..=83 => 192,
                            84..=99 => 256,
                            _ => 320,
                        };
                        for height in [None, Some(1080), Some(720), Some(480)] {
                            for (track, soundtrack) in [
                                ("Keep", Audio::Keep),
                                ("Remove", Audio::Remove),
                                (
                                    "Encode",
                                    Audio::Encode {
                                        codec: if video_name == "Av1" {
                                            AudioCodec::Opus
                                        } else {
                                            AudioCodec::Aac
                                        },
                                        kbps: Some(160),
                                    },
                                ),
                            ] {
                                // Independent reference for Settings::job and the trim overrides
                                // in the pre-redesign Convert dialog and Inspector.
                                let encoded = match video_codec.filter(|_| video_source) {
                                    Some(codec) => Mode::Encode {
                                        video: Some(Video {
                                            codec,
                                            quality,
                                            max_height: height,
                                        }),
                                        audio: soundtrack,
                                        container: if codec == VideoCodec::Av1 {
                                            Container::Webm
                                        } else {
                                            Container::Mp4
                                        },
                                    },
                                    None => Mode::Encode {
                                        video: None,
                                        container: audio_container,
                                        audio: Audio::Encode {
                                            codec,
                                            kbps: matches!(
                                                codec,
                                                AudioCodec::Mp3 | AudioCodec::Opus
                                            )
                                            .then_some(kbps),
                                        },
                                    },
                                };
                                for replace in [false, true] {
                                    let settings: convert::Settings = serde_json::from_value(serde_json::json!({
                                    "video": video_name, "audio": audio_name, "quality": quality,
                                    "height": height, "soundtrack": track, "replace": replace,
                                }))
                                .unwrap();
                                    assert_eq!(
                                        settings.job(path.into(), video_source),
                                        Job {
                                            source: path.into(),
                                            mode: encoded,
                                            trim: None,
                                            save: if replace {
                                                Save::ReplaceOriginal
                                            } else {
                                                Save::NewCopy
                                            }
                                        }
                                    );
                                    edit.settings = settings;
                                }
                                for exact in [false, true] {
                                    edit.exact = exact || copy_format.is_none();
                                    for replace in [false, true] {
                                        edit.replace = replace;
                                        for (start, end) in
                                            [(0., edit.range.duration), (1.25, 4.75)]
                                        {
                                            edit.set(Handle::Start, start);
                                            edit.set(Handle::End, end);
                                            let mode = copy_format
                                                .filter(|_| !exact)
                                                .map_or(encoded, |container| Mode::Copy {
                                                    container,
                                                });
                                            assert_eq!(
                                                edit.job(path),
                                                Job {
                                                    source: path.into(),
                                                    trim: Some((start, end)),
                                                    mode,
                                                    save: if replace {
                                                        Save::ReplaceOriginal
                                                    } else {
                                                        Save::NewCopy
                                                    },
                                                }
                                            );
                                            if !edit.exact {
                                                assert_eq!(
                                                    edit.validation(&edit.job(path)).is_some(),
                                                    start == 0.
                                                );
                                            }
                                        }
                                    }
                                }
                            }
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn releasing_each_drag_restores_transport_and_the_edited_out_point() {
        use crate::ui::media::Command::{End, Pause, Seek};
        let mut edit = Edit::new(sample_video_info(), Path::new("clip.mp4")).unwrap();
        edit.set(Handle::Start, 3.);
        edit.set(Handle::End, 12.);
        for playing in [true, false] {
            for (target, resume_at) in [(3., 3.), (6., 6.), (12., 11.)] {
                let (player, commands) = Player::test_channel(Status::default());
                edit.drag_seek(&player, target, playing, false);
                assert_eq!(
                    commands.try_iter().collect::<Vec<_>>(),
                    [Pause(true), End(None), Seek(target)]
                );
                edit.drag_seek(&player, target, false, false);
                assert_eq!(commands.try_iter().collect::<Vec<_>>(), [Seek(target)]);
                edit.drag_seek(&player, target, false, true);
                let expected = if playing {
                    vec![Seek(resume_at), End(Some(12.)), Pause(false)]
                } else {
                    vec![Seek(target)]
                };
                assert_eq!(commands.try_iter().collect::<Vec<_>>(), expected);
                assert!(edit.scrub.is_none());
            }
        }
    }

    #[test]
    fn transport_geometry_is_independent_of_playback_state() {
        let desktop = crate::desktop::DesktopSettings::default();
        for (density, fs, ppp) in [
            (0u8, 13.0f32, 1.0f32),
            (1, 14.7, 1.0),
            (1, 14.7, 1.25),
            (1, 16.0, 1.25),
            (2, 14.7, 1.5),
        ] {
            let ctx = egui::Context::default();
            crate::ui::install_fonts(&ctx);
            let cfg = crate::config::Config {
                density,
                ui_font_size: fs,
                ui_font_follow_system: false,
                ..Default::default()
            };
            let theme = crate::ui::theme::apply(&ctx, &cfg, &desktop);
            ctx.set_pixels_per_point(ppp);
            let mut edit = Edit::new(sample_video_info(), Path::new("clip.mp4")).unwrap();
            for width in (320..=820).step_by(20) {
                let width = width as f32;
                let mut draw = |paused: bool, pos: f64, pointer: Option<(egui::Pos2, bool)>| {
                    let status = Status {
                        loaded: true,
                        paused,
                        position: pos,
                        ..Default::default()
                    };
                    let player = Player::with_test_status(status.clone());
                    let mut events = Vec::new();
                    if let Some((p, down)) = pointer {
                        events.push(egui::Event::PointerMoved(p));
                        if down {
                            events.push(egui::Event::PointerButton {
                                pos: p,
                                button: egui::PointerButton::Primary,
                                pressed: true,
                                modifiers: Default::default(),
                            });
                        }
                    }
                    let mut opts_y = None;
                    let mut play_rect = None;
                    let mut output = ctx.run_ui(
                        egui::RawInput {
                            screen_rect: Some(Rect::from_min_size(
                                egui::Pos2::ZERO,
                                vec2(width, 200.),
                            )),
                            events,
                            ..Default::default()
                        },
                        |ui| {
                            ui.set_max_width(width);
                            let field = measure_time_field_width(ui, edit.range.duration);
                            let single = transport_single_row(
                                width,
                                measure_transport_single_row_width(ui, edit.range.duration, field),
                            );
                            let top = ui.cursor().top();
                            draw_transport_row(
                                ui, &theme, &mut edit, &player, &status, field, single,
                            );
                            play_rect =
                                Some(Rect::from_min_size(pos2(20., top + 10.), vec2(40., 20.)));
                            opts_y = Some(ui.cursor().top());
                            ui.label("Options");
                        },
                    );
                    output.textures_delta.clear();
                    let mut rects = Vec::new();
                    let mut labels = Vec::new();
                    for shape in output.shapes {
                        match shape.shape {
                            egui::Shape::Rect(r) => rects.push(r.rect),
                            egui::Shape::Text(t)
                                if !t.galley.text().contains("Play")
                                    && !t.galley.text().contains("Pause")
                                    && !t.galley.text().contains(':') =>
                            {
                                labels.push((t.galley.text().to_owned(), t.pos))
                            }
                            _ => {}
                        }
                    }
                    (opts_y.unwrap(), rects, labels, play_rect.unwrap().center())
                };
                // Warmup frame so egui stabilizes child widths
                let _ = draw(true, 14.8, None);
                let base = draw(true, 14.8, None);
                let hover = draw(true, 14.8, Some((base.3, false)));
                let press = draw(true, 14.8, Some((base.3, true)));
                let playing = draw(false, 23.9, None);
                let playing_hover = draw(false, 23.9, Some((base.3, false)));
                let playing_start = draw(false, 0.0, None);
                for (tag, other) in [
                    ("hover", hover),
                    ("press", press),
                    ("playing", playing),
                    ("playing_hover", playing_hover),
                    ("playing_start", playing_start),
                ] {
                    if base.0 != other.0 || base.1 != other.1 || base.2 != other.2 {
                        panic!(
                            "MISMATCH ({tag}) at density={density} fs={fs} ppp={ppp} width={width}\n  base opts_y={} rects={:?} labels={:?}\n  {tag} opts_y={} rects={:?} labels={:?}",
                            base.0, base.1, base.2, other.0, other.1, other.2
                        );
                    }
                }
            }
        }
    }

    #[test]
    fn timeline_pointer_gestures_use_the_egui_hit_targets() {
        let ctx = egui::Context::default();
        let theme = Theme::filespace_dark();
        let status = Status {
            loaded: true,
            paused: true,
            ..Default::default()
        };
        let player = Player::with_test_status(status.clone());
        let mut detail = DetailVisual::default();
        let mut edit = Edit::new(sample_video_info(), Path::new("clip.mp4")).unwrap();
        let mut frame = |edit: &mut Edit, time, events| {
            let mut out = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(500., 200.))),
                    time: Some(time),
                    events,
                    ..Default::default()
                },
                |ui| {
                    draw_timeline_section(
                        ui,
                        &theme,
                        true,
                        edit,
                        &player,
                        &status,
                        false,
                        false,
                        74.,
                        None,
                        None,
                        &mut detail,
                    )
                },
            );
            out.textures_delta.clear();
            out.viewport_output[&egui::ViewportId::ROOT].repaint_delay
        };
        let button = |x, pressed| egui::Event::PointerButton {
            pos: pos2(x, 50.),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: egui::Modifiers::NONE,
        };
        let moved = |x| egui::Event::PointerMoved(pos2(x, 50.));
        frame(&mut edit, 0., vec![]);
        frame(&mut edit, 0.1, vec![moved(8.), button(8., true)]);
        frame(&mut edit, 0.12, vec![moved(58.)]);
        let first = edit.range.start;
        assert!(first > 3. && first < 4., "drag from handle margin: {first}");
        let sought = edit.last_seek;
        frame(&mut edit, 0.13, vec![moved(62.)]);
        assert!(edit.range.start > first);
        assert_eq!(edit.last_seek, sought);
        frame(&mut edit, 0.14, vec![button(62., false)]);
        assert!(edit.drag.is_none());
        assert_eq!(edit.last_seek, 0.14);
        edit.zoom.zoom(2., 0.5, 0.01);
        frame(&mut edit, 1., vec![moved(180.), button(180., true)]);
        frame(&mut edit, 1.02, vec![button(180., false)]);
        let (_, target) = edit.pending_seek.unwrap();
        assert!(
            (target
                - x_to_time(
                    180.,
                    edit.range.duration,
                    edit.zoom,
                    TRACK_INSET,
                    500. - 2. * TRACK_INSET
                ))
            .abs()
                < 0.01
        );
        frame(&mut edit, 1.1, vec![button(180., true)]);
        frame(&mut edit, 1.12, vec![button(180., false)]);
        frame(&mut edit, 1.6, vec![]);
        assert!(!edit.zoom.zoomed());
        assert!(edit.pending_seek.is_none());
        assert_eq!(
            edit.last_seek, 0.14,
            "fit must not send either click to the player"
        );
        frame(&mut edit, 2., vec![moved(300.), button(300., true)]);
        frame(&mut edit, 2.02, vec![button(300., false)]);
        frame(&mut edit, 2.5, vec![]);
        assert_eq!(edit.last_seek, 2.5);
        let pointer_fraction = (310. - f64::from(TRACK_INSET)) / f64::from(500. - 2. * TRACK_INSET);
        frame(
            &mut edit,
            3.,
            vec![
                moved(310.),
                egui::Event::MouseWheel {
                    unit: egui::MouseWheelUnit::Point,
                    delta: vec2(0., 120.),
                    modifiers: Default::default(),
                    phase: egui::TouchPhase::Move,
                },
            ],
        );
        assert!(edit.zoom.zoomed());
        assert!((edit.zoom.at(pointer_fraction) - pointer_fraction).abs() < 1e-6);
        for i in 1..25 {
            frame(&mut edit, 3. + f64::from(i) * 0.05, vec![]);
        }
        let overview = |x, pressed| egui::Event::PointerButton {
            pos: pos2(x, 109.),
            button: egui::PointerButton::Primary,
            pressed,
            modifiers: Default::default(),
        };
        let start = edit.zoom.start;
        frame(
            &mut edit,
            5.,
            vec![
                egui::Event::PointerMoved(pos2(230., 109.)),
                overview(230., true),
            ],
        );
        frame(
            &mut edit,
            5.02,
            vec![egui::Event::PointerMoved(pos2(255., 109.))],
        );
        frame(&mut edit, 5.04, vec![overview(255., false)]);
        assert!((edit.zoom.start - start - 25. / 500.).abs() < 1e-6);
        assert!(edit.follow_suspended);
        assert_eq!(edit.last_seek, 2.5, "overview panning must not scrub");
        frame(&mut edit, 6., vec![egui::Event::PointerGone]);
        frame(&mut edit, 7., vec![]);
        assert!(
            frame(&mut edit, 8., vec![]) >= Duration::from_secs(60),
            "paused timeline requested an idle repaint"
        );
        edit.seek_paused(&player, 2.);
        assert!(!edit.follow_suspended);
    }

    #[test]
    fn enter_commits_valid_time_and_rejects_bad_text_without_saving() {
        let ctx = egui::Context::default();
        let theme = Theme::filespace_dark();
        let status = Status {
            loaded: true,
            paused: true,
            ..Default::default()
        };
        let player = Player::with_test_status(status.clone());
        let path = Path::new("clip.mp4");
        let mut edit = Edit::new(sample_video_info(), path).unwrap();
        let frame = |edit: &mut Edit, focus, events| {
            let mut saved = false;
            ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(Rect::from_min_size(egui::Pos2::ZERO, vec2(750., 160.))),
                    events,
                    ..Default::default()
                },
                |ui| {
                    if focus {
                        ui.memory_mut(|m| m.request_focus(ui.id().with("trim-time").with(0usize)));
                    }
                    draw_transport_row(ui, &theme, edit, &player, &status, 70., true);
                    let error = edit.validation(&edit.job(path));
                    let (_, save) = draw_footer(
                        ui,
                        &theme,
                        FooterContent::Loading(""),
                        error.is_none(),
                        error.as_deref(),
                    );
                    saved |= save.is_some();
                },
            )
            .textures_delta
            .clear();
            assert!(!saved);
        };
        let key = |key, modifiers| egui::Event::Key {
            key,
            physical_key: None,
            pressed: true,
            repeat: false,
            modifiers,
        };
        let replace_text = |text: &str| {
            vec![
                key(Key::A, egui::Modifiers::COMMAND),
                egui::Event::Text(text.into()),
            ]
        };
        frame(&mut edit, true, vec![]);
        frame(&mut edit, false, replace_text("bad"));
        frame(
            &mut edit,
            false,
            vec![key(Key::Enter, egui::Modifiers::NONE)],
        );
        assert_eq!(edit.range.start, 0.);
        assert_eq!(edit.fields[0], "bad");
        assert!(
            edit.validation(&edit.job(path))
                .unwrap()
                .contains("Enter a time")
        );
        frame(&mut edit, true, vec![]);
        frame(&mut edit, false, replace_text("0:04.5"));
        frame(
            &mut edit,
            false,
            vec![key(Key::Enter, egui::Modifiers::NONE)],
        );
        assert_eq!(edit.range.start, 4.5);
        assert!(edit.validation(&edit.job(path)).is_none());
    }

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

    #[test]
    fn middle_elision_preserves_suffix_and_extension() {
        let measure = |s: &str| s.chars().count() as f32 * 7.0;
        let name = "DJI_20260718_coastline_take3 (trimmed).mov";

        // Fits untouched
        assert_eq!(middle_elide(name, 400.0, measure), name);

        // Elided keeps both prefix and "(trimmed).mov"
        let mid = middle_elide(name, 220.0, measure);
        assert!(measure(&mid) <= 220.0);
        assert!(mid.contains('…'));
        assert!(mid.starts_with("DJI_"));
        assert!(mid.ends_with(" (trimmed).mov"), "got {mid}");

        // Narrower still keeps ".mov"
        let tight = middle_elide(name, 120.0, measure);
        assert!(measure(&tight) <= 120.0);
        assert!(tight.contains('…'));
        assert!(tight.ends_with(".mov"), "got {tight}");

        // UTF-8 safe
        let utf8 = "日本語の録音ファイル名 (trimmed).flac";
        let elided_utf8 = middle_elide(utf8, 130.0, measure);
        assert!(measure(&elided_utf8) <= 130.0);
        assert!(elided_utf8.ends_with(".flac"), "got {elided_utf8}");

        // Extreme narrow
        assert_eq!(middle_elide(name, 5.0, measure), "…");
        assert_eq!(middle_elide("", 50.0, measure), "");
    }

    #[test]
    fn options_summary_covers_all_modes_and_size_estimates() {
        let s = convert::Settings::default();
        let est = SizeEstimate {
            bytes: 4_200_000,
            original_bytes: 10_000_000,
            detail: "Stream copy".into(),
            rough: false,
        };
        assert_eq!(
            options_summary(false, s, true, Some(&est), false).plain_text(),
            format!(
                "Fast cut, no quality loss · ~{}",
                crate::query::format_size(est.bytes)
            )
        );
        assert_eq!(
            options_summary(false, s, true, Some(&est), true).plain_text(),
            format!("Fast cut · ~{}", crate::query::format_size(est.bytes))
        );
        assert_eq!(
            options_summary(false, s, true, None, false).plain_text(),
            "Fast cut, no quality loss"
        );
        assert_eq!(
            options_summary(true, s, true, Some(&est), false).plain_text(),
            format!(
                "Exact cut · MP4 (H.264), Good · ~{}",
                crate::query::format_size(est.bytes)
            )
        );
        assert_eq!(
            options_summary(true, s, false, Some(&est), false).plain_text(),
            format!(
                "Exact cut · MP3, Good · ~{}",
                crate::query::format_size(est.bytes)
            )
        );
        assert_eq!(
            fast_unavailable_note(true),
            "This video's format can't be cut without re-encoding."
        );
        assert_eq!(
            fast_unavailable_note(false),
            "This audio format can't be cut without re-encoding."
        );
    }

    #[test]
    fn no_option_ends_with_a_single_word() {
        let (ctx, theme) = (egui::Context::default(), Theme::filespace_dark());
        let rough = SizeEstimate {
            bytes: 20_000_000,
            original_bytes: 50_000_000,
            detail: "H.264 CRF 23 · 1080p · AAC 192 kbps".into(),
            rough: true,
        };
        let mut edit = Edit::new(sample_video_info(), Path::new("clip.mp4")).unwrap();
        let small = (1.0, 150..420);
        let large = (2.4, 210..420);
        for (exact, estimate, (scale, widths)) in [
            (false, None, small.clone()),
            (true, None, small.clone()),
            (true, Some(&rough), small),
            (true, Some(&rough), large),
        ] {
            edit.exact = exact;
            ctx.all_styles_mut(|style| {
                let fonts = style.text_styles.values_mut();
                fonts.for_each(|font| font.size *= scale);
            });
            for width in widths {
                let mut output = ctx.run_ui(Default::default(), |ui| {
                    ui.set_max_width(width as f32);
                    edit.options_body(ui, &theme, false, estimate);
                });
                output.textures_delta.clear();
                let lone = crate::ui::dialogs::bad_last_lines(&output.shapes);
                assert!(lone.is_empty(), "{width}: {lone:?}");
            }
        }
    }

    #[test]
    fn estimated_size_scales_monotonically_with_trim_codec_quality_and_resolution() {
        let video = sample_video_info();
        let half_copy = Job {
            source: "clip.mp4".into(),
            trim: Some((0.0, video.duration * 0.5)),
            mode: Mode::Copy {
                container: Container::Mp4,
            },
            save: Save::NewCopy,
        };
        let copy_est = estimate_output_size(&video, &half_copy).unwrap();
        assert_eq!(copy_est.bytes, video.size / 2);
        assert!(!copy_est.rough);

        let enc_job = |codec, quality, max_height, audio| Job {
            source: "clip.mp4".into(),
            trim: Some((0.0, 20.0)),
            mode: Mode::Encode {
                video: Some(media::Video {
                    codec,
                    quality,
                    max_height,
                }),
                audio,
                container: if codec == VideoCodec::Av1 {
                    Container::Webm
                } else {
                    Container::Mp4
                },
            },
            save: Save::NewCopy,
        };
        let aac = Audio::Encode {
            codec: AudioCodec::Aac,
            kbps: Some(160),
        };
        let h264_hi = estimate_output_size(&video, &enc_job(VideoCodec::H264, 90, None, aac))
            .unwrap()
            .bytes;
        let h264_mid = estimate_output_size(&video, &enc_job(VideoCodec::H264, 65, None, aac))
            .unwrap()
            .bytes;
        let h264_lo = estimate_output_size(&video, &enc_job(VideoCodec::H264, 25, None, aac))
            .unwrap()
            .bytes;
        let h264_720 = estimate_output_size(&video, &enc_job(VideoCodec::H264, 65, Some(720), aac))
            .unwrap()
            .bytes;
        let h264_no_audio =
            estimate_output_size(&video, &enc_job(VideoCodec::H264, 65, None, Audio::Remove))
                .unwrap()
                .bytes;
        let hevc_mid = estimate_output_size(&video, &enc_job(VideoCodec::Hevc, 65, None, aac))
            .unwrap()
            .bytes;
        let av1_mid = estimate_output_size(&video, &enc_job(VideoCodec::Av1, 65, None, aac))
            .unwrap()
            .bytes;
        assert!(h264_hi > h264_mid && h264_mid > h264_lo);
        assert!(h264_mid > h264_720);
        assert!(h264_mid > h264_no_audio);
        assert!(h264_mid > hevc_mid && hevc_mid > av1_mid);

        let audio = sample_audio_info();
        let wav = estimate_output_size(
            &audio,
            &Job {
                source: "track.flac".into(),
                trim: Some((0.0, 10.0)),
                mode: Mode::Encode {
                    video: None,
                    audio: Audio::Encode {
                        codec: AudioCodec::Wav,
                        kbps: None,
                    },
                    container: Container::Wav,
                },
                save: Save::NewCopy,
            },
        )
        .unwrap();
        assert_eq!(wav.bytes, 48_000 * 2 * 2 * 10 + 44);
        assert!(!wav.rough);
    }

    #[test]
    fn save_dropdown_exposes_save_and_save_as_copy() {
        let ctx = egui::Context::default();
        crate::ui::install_fonts(&ctx);
        let theme = Theme::filespace_dark();
        let screen = Rect::from_min_size(egui::Pos2::ZERO, vec2(420.0, 240.0));
        let run = |events: Vec<egui::Event>| {
            let mut choice = None;
            let mut output = ctx.run_ui(
                egui::RawInput {
                    screen_rect: Some(screen),
                    events,
                    ..Default::default()
                },
                |ui| {
                    let foot = Rect::from_min_max(pos2(12.0, 190.0), pos2(408.0, 230.0));
                    let mut foot_ui = ui.new_child(egui::UiBuilder::new().max_rect(foot));
                    let (_, picked) = draw_footer(
                        &mut foot_ui,
                        &theme,
                        FooterContent::Output {
                            copy_name: "clip (trimmed).mp4".into(),
                            orig_name: "clip.mp4".into(),
                            is_video: true,
                            hint: None,
                        },
                        true,
                        None,
                    );
                    choice = picked;
                },
            );
            output.textures_delta.clear();
            let texts: Vec<(String, egui::Pos2)> = output
                .shapes
                .into_iter()
                .filter_map(|s| match s.shape {
                    egui::Shape::Text(t) => Some((t.galley.text().to_owned(), t.pos)),
                    _ => None,
                })
                .collect();
            (choice, texts)
        };
        let click = |pos: egui::Pos2| {
            vec![
                egui::Event::PointerMoved(pos),
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: true,
                    modifiers: Default::default(),
                },
                egui::Event::PointerButton {
                    pos,
                    button: egui::PointerButton::Primary,
                    pressed: false,
                    modifiers: Default::default(),
                },
            ]
        };
        // Initial frame: Save dropdown button present, menu closed.
        let (c0, texts0) = run(vec![]);
        assert_eq!(c0, None);
        let save_pos = texts0
            .iter()
            .find(|(t, _)| t.starts_with("Save"))
            .expect("Save button label")
            .1;
        // Click Save ⌄ to open menu; both "Save" and "Save as copy" appear.
        let (c1, _) = run(click(save_pos + vec2(10.0, 6.0)));
        assert_eq!(c1, None);
        let (_, texts_open) = run(vec![]);
        let copy_pos = texts_open
            .iter()
            .find(|(t, _)| t == "Save as copy")
            .expect("Save as copy menu row")
            .1;
        let replace_pos = texts_open
            .iter()
            .find(|(t, _)| t == "Save")
            .expect("Save menu row")
            .1;
        // Click "Save as copy"
        let (c_copy, _) = run(click(copy_pos + vec2(10.0, 6.0)));
        assert_eq!(c_copy, Some(SaveChoice::Copy));
        // Let the popup finish closing, then re-open and click "Save" (replace original)
        let _ = run(vec![]);
        let _ = run(click(save_pos + vec2(10.0, 6.0)));
        let _ = run(vec![]);
        let (c_replace, _) = run(click(replace_pos + vec2(10.0, 6.0)));
        assert_eq!(c_replace, Some(SaveChoice::Replace));
    }

    #[test]
    fn two_column_and_stage_height_thresholds() {
        assert!(!options_two_columns(559.0));
        assert!(options_two_columns(560.0));
        assert!(options_two_columns(860.0));
        assert_eq!(stage_min_height(380.0), 140.0);
        assert_eq!(stage_min_height(560.0), 160.0);
        assert!(transport_single_row(600.0, 540.0));
        assert!(!transport_single_row(380.0, 540.0));
    }

    #[test]
    fn time_x_roundtrip_through_zoom_window() {
        let dur = 40.0;
        let left = 24.0;
        let width = 400.0;

        // Full view (1x)
        let full = TimeZoom::default();
        assert!((time_to_x(0.0, dur, full, left, width) - left).abs() < 1e-4);
        assert!((time_to_x(20.0, dur, full, left, width) - (left + 200.0)).abs() < 1e-4);
        assert!((x_to_time(left + 100.0, dur, full, left, width) - 10.0).abs() < 1e-4);

        // Zoomed 4x showing 0.25..0.50 (10s..20s)
        let zoomed = TimeZoom {
            start: 0.25,
            end: 0.50,
        };
        assert!((time_to_x(10.0, dur, zoomed, left, width) - left).abs() < 1e-4);
        assert!((time_to_x(15.0, dur, zoomed, left, width) - (left + 200.0)).abs() < 1e-4);
        assert!((time_to_x(20.0, dur, zoomed, left, width) - (left + 400.0)).abs() < 1e-4);
        // Off-screen time maps cleanly outside inner bounds
        assert!(time_to_x(5.0, dur, zoomed, left, width) < left);
        assert!(time_to_x(30.0, dur, zoomed, left, width) > left + width);
        // Inverse maps back inside the zoom window
        for t in [10.0, 12.5, 15.0, 19.8, 20.0] {
            let x = time_to_x(t, dur, zoomed, left, width);
            let rt = x_to_time(x, dur, zoomed, left, width);
            assert!((rt - t).abs() < 1e-4, "t={t} -> x={x} -> rt={rt}");
        }
    }

    #[test]
    fn handle_hit_testing_and_tie_breaking() {
        let (tl, tr) = (0.0, 500.0);
        let (sx, ex) = (100.0, 400.0);

        let hits = |x, start, end| {
            let (left, right) = handle_hit_ranges(start, end, tl, tr);
            [(left, Handle::Start), (right, Handle::End)]
                .into_iter()
                .find(|(span, _)| span.is_some_and(|(lo, hi)| (lo..=hi).contains(&x)))
                .map(|(_, handle)| handle)
        };
        // Left handle sits at [86..100], 20 pt hit target is [83..103]
        assert_eq!(hits(82.0, sx, ex), None);
        assert_eq!(hits(83.5, sx, ex), Some(Handle::Start));
        assert_eq!(hits(93.0, sx, ex), Some(Handle::Start));
        assert_eq!(hits(102.5, sx, ex), Some(Handle::Start));
        assert_eq!(hits(104.0, sx, ex), None);

        // Right handle sits at [400..414], 20 pt hit target is [397..417]
        assert_eq!(hits(396.0, sx, ex), None);
        assert_eq!(hits(397.5, sx, ex), Some(Handle::End));
        assert_eq!(hits(407.0, sx, ex), Some(Handle::End));
        assert_eq!(hits(416.5, sx, ex), Some(Handle::End));
        assert_eq!(hits(418.0, sx, ex), None);

        // Handles at extremes stay inside track inset
        assert_eq!(hits(7.0, 14.0, 486.0), Some(Handle::Start));
        assert_eq!(hits(493.0, 14.0, 486.0), Some(Handle::End));

        // Very close handles tie-break cleanly at midpoint
        assert_eq!(hits(199.5, 200.0, 202.0), Some(Handle::Start));
        assert_eq!(hits(201.5, 200.0, 202.0), Some(Handle::End));
    }

    #[test]
    fn edge_auto_pan_and_overview_thumb_minimum() {
        // Middle of track does not pan
        assert_eq!(edge_pan_delta(200.0, 14.0, 486.0, 0.25, 0.016), 0.0);
        // Near left edge pans left (negative), near right edge pans right (positive)
        assert!(edge_pan_delta(20.0, 14.0, 486.0, 0.25, 0.016) < 0.0);
        assert!(edge_pan_delta(480.0, 14.0, 486.0, 0.25, 0.016) > 0.0);
        // Unzoomed never auto-pans
        assert_eq!(edge_pan_delta(5.0, 14.0, 486.0, 1.0, 0.016), 0.0);

        // Overview thumb obeys 28 pt minimum width even at deep zoom
        let deep = TimeZoom {
            start: 0.5,
            end: 0.51,
        };
        let (tx, tw) = overview_thumb(10.0, 400.0, deep);
        assert_eq!(tw, MINIMAP_MIN_THUMB);
        assert!(tx >= 10.0 && tx + tw <= 410.0);
    }

    #[test]
    fn ruler_tick_spacing_adapts_to_width_and_zoom() {
        let wide = ruler_ticks(0.0, 32.6, 800.0);
        assert_eq!(wide.major_step, 5.0);
        assert_eq!(wide.start_label, "0:00");
        assert_eq!(wide.end_label, "0:32.6");
        assert!(wide.ticks.iter().any(|t| t.major && t.label.is_some()));

        let narrow = ruler_ticks(0.0, 32.6, 320.0);
        assert!(narrow.major_step >= 10.0);

        let zoomed = ruler_ticks(4.0, 12.2, 800.0);
        assert_eq!(zoomed.major_step, 1.0);
        assert_eq!(zoomed.start_label, "0:04.0");
        assert_eq!(zoomed.end_label, "0:12.2");
    }

    #[test]
    fn metadata_summaries_format_cleanly() {
        let v = sample_video_info();
        assert_eq!(
            video_meta_summary(&v, false),
            "1920×1080 · 30 fps · H.264 · 0:32.6"
        );
        assert_eq!(video_meta_summary(&v, true), "1080p · 0:32.6");

        let a = sample_audio_info();
        assert_eq!(audio_meta_summary(&a), "FLAC · 48 kHz · Stereo · 3:48");

        let z = TimeZoom {
            start: 0.25,
            end: 0.5,
        };
        assert_eq!(zoom_range_label(z, 40.0), "Showing 0:10.0 – 0:20.0 of 0:40");
    }
}
