//! Pattern and sample views for tracker modules in the Inspector: the scrolling pattern
//! with the playing row in the middle, a level meter per channel, the order list, and the
//! sample or instrument names (which often carry the author's message).

use crate::fs::tracker::{CELL_CHARS, Cell, Part, Pattern};
use crate::ui::Theme;
use crate::ui::media::TrackerStatus;
use egui::{Align2, Color32, FontId, Id, Rect, RichText, Sense, Stroke, pos2, vec2};

/// What the user asked for in a module view this frame.
#[derive(Default)]
pub struct Actions {
    /// Seek to this many seconds.
    pub seek: Option<f64>,
    /// Silence or restore a channel.
    pub mute: Option<(usize, bool)>,
    pub toggle_compact: bool,
}

/// Rows searched backwards for the instrument a sounding channel is playing.
const INSTRUMENT_LOOKBACK: usize = 256;
/// A channel counts as sounding above this level (of 255).
const SOUNDING: u8 = 24;

struct Palette {
    note: Color32,
    instrument: Color32,
    volume: Color32,
    effect: Color32,
    empty: Color32,
}

impl Palette {
    fn new(t: &Theme) -> Self {
        Self {
            note: t.text,
            instrument: if t.dark {
                Color32::from_rgb(0x78, 0xb4, 0xec)
            } else {
                Color32::from_rgb(0x1f, 0x6f, 0xb5)
            },
            volume: t.success,
            effect: t.warning,
            empty: t.text_dim.gamma_multiply(0.45),
        }
    }
    fn of(&self, part: Part) -> Color32 {
        match part {
            Part::Note => self.note,
            Part::Instrument => self.instrument,
            Part::Volume => self.volume,
            Part::Effect => self.effect,
            Part::Empty => self.empty,
        }
    }
}

/// Which characters of a cell are shown: note and instrument only when compact, and no
/// volume column for songs that never use it.
fn shown_columns(compact: bool, volume_column: bool) -> Vec<usize> {
    if compact {
        (0..6).collect()
    } else if volume_column {
        (0..CELL_CHARS).collect()
    } else {
        (0..6).chain(9..CELL_CHARS).collect()
    }
}

fn compact_switch(ui: &mut egui::Ui, compact: bool) -> bool {
    let switch = ui
        .selectable_label(compact, RichText::new("Compact").small())
        .on_hover_text("Show only notes and instruments, to fit more channels");
    if switch.clicked() {
        switch.surrender_focus();
    }
    switch.clicked()
}

/// Title, format and the live position of the song; only the position when the panel is
/// short (`roomy` is false). Returns true when the compact-columns switch was clicked (it
/// is only offered when `compact` is given).
fn song_header(
    ui: &mut egui::Ui,
    t: &Theme,
    status: &TrackerStatus,
    compact: Option<bool>,
    roomy: bool,
) -> bool {
    let info = &status.info;
    let mark = &status.mark;
    let mut toggled = false;
    egui::Frame::new()
        .inner_margin(egui::Margin::symmetric(10, if roomy { 6 } else { 3 }))
        .show(ui, |ui| {
            ui.set_width(ui.available_width());
            ui.spacing_mut().item_spacing.y = 2.0;
            if roomy {
                let title = if info.title.is_empty() {
                    "Untitled module"
                } else {
                    &info.title
                };
                let title = RichText::new(title).strong().size(15.0).color(t.text);
                // A fixed-height row: a bare right-to-left layout would take all the
                // height that is left.
                let row = vec2(ui.available_width(), 20.0);
                let layout = egui::Layout::right_to_left(egui::Align::Center);
                ui.allocate_ui_with_layout(row, layout, |ui| {
                    if let Some(compact) = compact {
                        toggled |= compact_switch(ui, compact);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.add(egui::Label::new(title).truncate());
                    });
                });
                let (voices, names) = info.voices();
                let mut facts = vec![
                    info.format.clone(),
                    format!("{} channels", info.channels),
                    format!("{} {}", names.len(), voices.to_lowercase()),
                ];
                if !info.artist.is_empty() {
                    facts.push(format!("by {}", info.artist));
                }
                facts.retain(|fact| !fact.is_empty());
                ui.add(
                    egui::Label::new(RichText::new(facts.join(" · ")).small().color(t.text_dim))
                        .truncate(),
                );
                ui.add_space(4.0);
            }
            let stats = |ui: &mut egui::Ui| {
                ui.spacing_mut().item_spacing.x = 4.0;
                let rows = status.patterns[1].as_ref().map_or(0, |p| p.rows);
                let width = |last: usize| last.to_string().len().max(2);
                let last_order = info.orders.len().saturating_sub(1);
                let (ow, rw) = (width(last_order), width(rows.saturating_sub(1)));
                // Short labels keep the line from wrapping in a narrow Inspector.
                let narrow = ui.available_width() < 400.0;
                let pairs = [
                    (
                        if narrow { "Ord" } else { "Order" },
                        format!("{:0ow$}/{:0ow$}", mark.order, last_order),
                    ),
                    (
                        if narrow { "Pat" } else { "Pattern" },
                        format!("{:02}", mark.pattern),
                    ),
                    (
                        "Row",
                        format!("{:0rw$}/{:0rw$}", mark.row, rows.saturating_sub(1)),
                    ),
                    (if narrow { "Spd" } else { "Speed" }, mark.speed.to_string()),
                    ("BPM", format!("{:.0}", mark.bpm)),
                ];
                for (label, value) in pairs {
                    ui.label(RichText::new(label).small().color(t.text_dim));
                    ui.label(RichText::new(value).small().monospace().color(t.text));
                    ui.add_space(if narrow { 2.0 } else { 6.0 });
                }
            };
            if roomy {
                ui.horizontal_wrapped(stats);
            } else {
                // One line: the switch on the right, the position clipped beside it.
                let row = vec2(ui.available_width(), 20.0);
                let layout = egui::Layout::right_to_left(egui::Align::Center);
                ui.allocate_ui_with_layout(row, layout, |ui| {
                    if let Some(compact) = compact {
                        toggled |= compact_switch(ui, compact);
                    }
                    ui.with_layout(egui::Layout::left_to_right(egui::Align::Center), |ui| {
                        ui.set_clip_rect(ui.max_rect().intersect(ui.clip_rect()));
                        stats(ui);
                    });
                });
            }
        });
    toggled
}

/// The row shown `delta` rows from the playing one: its pattern, its row number and whether
/// it belongs to the neighbouring position in the order list.
fn row_at(status: &TrackerStatus, delta: isize) -> Option<(&Pattern, usize, bool)> {
    let current = status.patterns[1].as_deref()?;
    let row = status.mark.row.min(current.rows.saturating_sub(1)) as isize + delta;
    if row < 0 {
        let previous = status.patterns[0].as_deref()?;
        let row = previous.rows as isize + row;
        (row >= 0).then_some((previous, row as usize, true))
    } else if (row as usize) < current.rows {
        Some((current, row as usize, false))
    } else {
        let next = status.patterns[2].as_deref()?;
        let row = row as usize - current.rows;
        (row < next.rows).then_some((next, row, true))
    }
}

/// Draw one cell as runs of equally coloured characters. Monospace, so a run starts at its
/// character index times the character width.
#[allow(clippy::too_many_arguments)]
fn paint_cell(
    painter: &egui::Painter,
    origin: egui::Pos2,
    char_w: f32,
    font: &FontId,
    cell: &Cell,
    columns: &[usize],
    palette: &Palette,
    fade: f32,
    current: Option<Color32>,
) {
    let tint = |color: Color32| {
        if fade < 1.0 {
            color.gamma_multiply(fade)
        } else {
            color
        }
    };
    let text = cell.text();
    let mut start = 0;
    while start < columns.len() {
        let part = cell.part(columns[start]);
        let mut end = start + 1;
        // A gap between two columns joins the run before it.
        while end < columns.len() {
            let next = cell.part(columns[end]);
            let gap = text.as_bytes()[columns[end]] == b' ';
            if next != part && !gap {
                break;
            }
            end += 1;
        }
        let run: String = columns[start..end]
            .iter()
            .map(|&i| text.as_bytes()[i] as char)
            .collect();
        if !run.trim().is_empty() {
            let color = match (part, current) {
                (Part::Note, Some(color)) => color,
                _ => palette.of(part),
            };
            painter.text(
                pos2(origin.x + start as f32 * char_w, origin.y),
                Align2::LEFT_TOP,
                run,
                font.clone(),
                tint(color),
            );
        }
        start = end;
    }
}

/// The scrolling pattern with a level meter per channel and the order list below it.
pub fn pattern(
    ui: &mut egui::Ui,
    t: &Theme,
    status: &TrackerStatus,
    compact: bool,
    font_size: f32,
) -> Actions {
    // A short panel keeps its rows for the pattern.
    let roomy = ui.available_height() >= 320.0;
    let mut actions = Actions {
        toggle_compact: song_header(ui, t, status, Some(compact), roomy),
        ..Default::default()
    };
    let info = &status.info;
    let mark = &status.mark;
    let font = FontId::monospace((font_size - 1.0).clamp(8.0, 28.0));
    let (row_h, char_w) = ui
        .ctx()
        .fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, '0')));
    let row_h = (row_h + 2.0).round();
    let columns = shown_columns(compact, info.volume_column);
    let palette = Palette::new(t);

    let strip_h = 30.0;
    let available = ui.available_rect_before_wrap();
    let grid = Rect::from_min_max(
        available.min,
        pos2(
            available.right(),
            (available.bottom() - strip_h).max(available.top()),
        ),
    );
    let most_rows = status.patterns.iter().flatten().map(|p| p.rows).max();
    let digits = most_rows
        .unwrap_or(64)
        .saturating_sub(1)
        .to_string()
        .len()
        .max(2);
    let gutter = (digits as f32 + 2.0) * char_w;
    let col_w = (columns.len() as f32 + 2.0) * char_w;
    let header_h = row_h + 7.0;
    let content_w = gutter + info.channels as f32 * col_w;

    let mut grid_ui = ui.new_child(egui::UiBuilder::new().max_rect(grid).id_salt("module-grid"));
    grid_ui.set_clip_rect(grid.intersect(ui.clip_rect()));
    egui::ScrollArea::horizontal()
        .id_salt("module-pattern")
        .auto_shrink([false, false])
        .show(&mut grid_ui, |ui| {
            let (rect, _) = ui.allocate_exact_size(
                vec2(content_w.max(ui.available_width()), ui.available_height()),
                Sense::hover(),
            );
            let clip = ui.clip_rect();
            let painter = ui.painter().clone();
            let shade = if t.dark { 70 } else { 12 };
            painter.rect_filled(clip.intersect(rect), 0.0, Color32::from_black_alpha(shade));

            // The gutter stays at the visible left edge; cells scroll underneath it.
            let pinned = clip.left().max(rect.left());
            let cells_clip = Rect::from_min_max(pos2(pinned + gutter, clip.top()), clip.max);
            let cells = painter.with_clip_rect(cells_clip.intersect(clip));
            let body_top = rect.top() + header_h;
            let visible = (((rect.bottom() - body_top) / row_h).floor() as isize).max(1);
            let middle = (visible - 1) / 2;
            let first_channel = (((cells_clip.left() - rect.left() - gutter) / col_w).floor()
                as isize)
                .max(0) as usize;
            let last_channel = ((((clip.right() - rect.left() - gutter) / col_w).ceil() as isize)
                .max(0) as usize)
                .min(info.channels);

            for line in 0..visible {
                let y = body_top + line as f32 * row_h;
                let Some((pattern, row, neighbour)) = row_at(status, line - middle) else {
                    continue;
                };
                let band = Rect::from_min_size(pos2(clip.left(), y), vec2(clip.width(), row_h));
                let playing = line == middle;
                let beat = row % pattern.rows_per_beat == 0;
                if playing {
                    painter.rect_filled(band, 0.0, t.selection);
                    painter.hline(band.x_range(), band.top() + 0.5, Stroke::new(1.0, t.cursor));
                    painter.hline(
                        band.x_range(),
                        band.bottom() - 0.5,
                        Stroke::new(1.0, t.cursor),
                    );
                } else if beat {
                    painter.rect_filled(band, 0.0, t.alt_row);
                }
                let fade = if neighbour { 0.4 } else { 1.0 };
                for channel in first_channel..last_channel {
                    let Some(cell) = pattern.cell(row, channel) else {
                        continue;
                    };
                    let x = rect.left() + gutter + channel as f32 * col_w;
                    let muted = status.muted.get(channel).copied().unwrap_or(false);
                    let origin = pos2(x + char_w, y + 1.0);
                    let fade = if muted { fade * 0.35 } else { fade };
                    if cell.is_empty() {
                        let dots: String = columns
                            .iter()
                            .map(|&i| cell.text.get(i).copied().unwrap_or(b' ') as char)
                            .collect();
                        cells.text(
                            origin,
                            Align2::LEFT_TOP,
                            dots,
                            font.clone(),
                            palette.empty.gamma_multiply(fade),
                        );
                    } else {
                        let current = playing.then_some(t.selection_text);
                        paint_cell(
                            &cells, origin, char_w, &font, cell, &columns, &palette, fade, current,
                        );
                    }
                }
                let number = if playing {
                    t.selection_text
                } else if beat {
                    t.text_dim.gamma_multiply(fade)
                } else {
                    t.text_dim.gamma_multiply(0.6 * fade)
                };
                painter.text(
                    pos2(pinned + gutter - char_w, y + 1.0),
                    Align2::RIGHT_TOP,
                    format!("{row:0digits$}"),
                    font.clone(),
                    number,
                );
            }

            // Channel headers: number, level meter, click to mute.
            let head =
                Rect::from_min_size(pos2(clip.left(), rect.top()), vec2(clip.width(), header_h));
            painter.rect_filled(head, 0.0, t.surface);
            painter.hline(
                head.x_range(),
                head.bottom() - 0.5,
                Stroke::new(1.0, t.separator),
            );
            for channel in first_channel..last_channel {
                let x = rect.left() + gutter + channel as f32 * col_w;
                let column = Rect::from_min_size(pos2(x, rect.top()), vec2(col_w, header_h));
                let muted = status.muted.get(channel).copied().unwrap_or(false);
                cells.vline(x, rect.y_range(), Stroke::new(1.0, t.separator));
                let mut label = t.text_dim;
                if status.can_mute {
                    let hit = column.intersect(cells_clip);
                    if hit.is_positive() {
                        let response = ui
                            .interact(hit, Id::new(("module-channel", channel)), Sense::click())
                            .on_hover_text(if muted {
                                format!("Unmute channel {}", channel + 1)
                            } else {
                                format!("Mute channel {}", channel + 1)
                            });
                        if response.hovered() {
                            cells.rect_filled(column, 0.0, t.hover);
                            label = t.text;
                        }
                        if response.clicked() {
                            actions.mute = Some((channel, !muted));
                        }
                    }
                }
                let name = if muted {
                    format!("{} off", channel + 1)
                } else {
                    (channel + 1).to_string()
                };
                cells.text(
                    pos2(x + char_w, rect.top() + 1.0),
                    Align2::LEFT_TOP,
                    name,
                    font.clone(),
                    if muted {
                        label.gamma_multiply(0.6)
                    } else {
                        label
                    },
                );
                let meter = Rect::from_min_size(
                    pos2(x + char_w, head.bottom() - 6.0),
                    vec2(col_w - 2.0 * char_w, 3.0),
                );
                cells.rect_filled(meter, 1.5, t.separator);
                let level = status.mark.levels.get(channel).copied().unwrap_or(0) as f32 / 255.0;
                if level > 0.0 && !muted {
                    let filled = Rect::from_min_size(meter.min, vec2(meter.width() * level, 3.0));
                    cells.rect_filled(filled, 1.5, t.accent);
                }
            }
        });

    // ---- order list
    let strip = Rect::from_min_max(pos2(available.left(), grid.bottom()), available.max);
    ui.painter().hline(
        strip.x_range(),
        strip.top() + 0.5,
        Stroke::new(1.0, t.separator),
    );
    let small = FontId::monospace((font_size - 2.0).clamp(8.0, 24.0));
    let width = info.orders.len().saturating_sub(1).to_string().len().max(2);
    let small_w = ui.ctx().fonts_mut(|f| f.glyph_width(&small, '0'));
    let box_w = (width as f32 + 1.4) * small_w;
    let label = ui.painter().text(
        pos2(strip.left() + 10.0, strip.center().y),
        Align2::LEFT_CENTER,
        "Order",
        FontId::proportional(11.5),
        t.text_dim,
    );
    let left = label.right() + 8.0;
    let fits = (((strip.right() - 8.0 - left) / (box_w + 3.0)).floor() as usize).max(1);
    // Keep the playing position about a third of the way in.
    let first = mark
        .order
        .saturating_sub(fits / 3)
        .min(info.orders.len().saturating_sub(fits));
    for (slot, order) in (first..info.orders.len()).take(fits).enumerate() {
        let rect = Rect::from_min_size(
            pos2(left + slot as f32 * (box_w + 3.0), strip.center().y - 9.0),
            vec2(box_w, 18.0),
        );
        let pattern = info.orders[order];
        let target = info.order_seek(order);
        let playing = order == mark.order;
        let mut fill = if playing { t.accent } else { t.surface };
        if let Some(target) = target {
            let response = ui
                .interact(rect, Id::new(("module-order", order)), Sense::click())
                .on_hover_text(format!("Go to position {order}"));
            if response.hovered() && !playing {
                fill = t.hover;
            }
            if response.clicked() {
                actions.seek = Some(target);
            }
        }
        ui.painter().rect_filled(rect, 4.0, fill);
        let text = match pattern {
            Some(pattern) => format!("{pattern:0width$}"),
            None => "--".into(),
        };
        let color = if playing {
            // The accent is a mid-tone in every built-in theme: pick the readable ink.
            if t.accent.intensity() > 0.55 {
                Color32::from_rgb(0x1c, 0x0f, 0x06)
            } else {
                Color32::WHITE
            }
        } else if pattern.is_some() {
            t.text_dim
        } else {
            t.text_dim.gamma_multiply(0.5)
        };
        ui.painter().text(
            rect.center(),
            Align2::CENTER_CENTER,
            text,
            small.clone(),
            color,
        );
    }
    ui.allocate_rect(available, Sense::hover());
    actions
}

/// Numbers of the instruments (or samples) that sounding channels are playing.
fn sounding(status: &TrackerStatus) -> Vec<usize> {
    let Some(pattern) = status.patterns[1].as_deref() else {
        return Vec::new();
    };
    let row = status.mark.row.min(pattern.rows.saturating_sub(1));
    let mut found = Vec::new();
    for channel in 0..pattern.channels {
        let level = status.mark.levels.get(channel).copied().unwrap_or(0);
        if level < SOUNDING || status.muted.get(channel).copied().unwrap_or(false) {
            continue;
        }
        // A note may still ring from the pattern before this one.
        let earlier = status.patterns[0].as_deref();
        let before = earlier
            .into_iter()
            .flat_map(|p| (0..p.rows).rev().filter_map(move |r| p.cell(r, channel)));
        let number = (0..=row)
            .rev()
            .filter_map(|r| pattern.cell(r, channel))
            .chain(before)
            .take(INSTRUMENT_LOOKBACK)
            .map(|cell| cell.instrument as usize)
            .find(|&instrument| instrument > 0);
        if let Some(number) = number
            && !found.contains(&number)
        {
            found.push(number);
        }
    }
    found
}

/// The song message and the sample or instrument names, with a dot beside those sounding.
pub fn samples(ui: &mut egui::Ui, t: &Theme, status: &TrackerStatus, font_size: f32) -> Actions {
    let roomy = ui.available_height() >= 320.0;
    song_header(ui, t, status, None, roomy);
    let info = &status.info;
    let (_, names) = info.voices();
    let playing = sounding(status);
    let font = FontId::monospace((font_size - 1.0).clamp(8.0, 28.0));
    let (row_h, char_w) = ui
        .ctx()
        .fonts_mut(|f| (f.row_height(&font), f.glyph_width(&font, '0')));
    let row_h = (row_h + 3.0).round();
    let digits = names.len().to_string().len().max(2);
    let palette = Palette::new(t);
    let area = ui.available_rect_before_wrap();
    let shade = if t.dark { 70 } else { 12 };
    ui.painter()
        .rect_filled(area, 0.0, Color32::from_black_alpha(shade));
    ui.painter().hline(
        area.x_range(),
        area.top() + 0.5,
        Stroke::new(1.0, t.separator),
    );
    egui::ScrollArea::vertical()
        .id_salt("module-samples")
        .auto_shrink([false, false])
        .show(ui, |ui| {
            ui.spacing_mut().item_spacing.y = 0.0;
            ui.add_space(4.0);
            if !info.tracker.is_empty() {
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(12, 2))
                    .show(ui, |ui| {
                        let made = format!("Made with {}", info.tracker);
                        ui.label(RichText::new(made).small().color(t.text_dim));
                    });
            }
            if !info.message.is_empty() {
                egui::Frame::new()
                    .inner_margin(egui::Margin::symmetric(12, 4))
                    .show(ui, |ui| {
                        ui.label(RichText::new("Message").small().color(t.text_dim));
                        ui.label(
                            RichText::new(info.message.replace('\r', "\n"))
                                .font(font.clone())
                                .color(t.text),
                        );
                    });
                ui.add_space(6.0);
            }
            for (index, name) in names.iter().enumerate() {
                let (rect, _) =
                    ui.allocate_exact_size(vec2(ui.available_width(), row_h), Sense::hover());
                if !ui.is_rect_visible(rect) {
                    continue;
                }
                let number = index + 1;
                let active = playing.contains(&number);
                let y = rect.top() + 1.0;
                if active {
                    ui.painter().circle_filled(
                        pos2(rect.left() + 10.0, rect.center().y),
                        3.0,
                        t.accent,
                    );
                }
                ui.painter().text(
                    pos2(rect.left() + 20.0, y),
                    Align2::LEFT_TOP,
                    format!("{number:0digits$}"),
                    font.clone(),
                    palette.instrument,
                );
                ui.painter().text(
                    pos2(rect.left() + 20.0 + (digits as f32 + 2.0) * char_w, y),
                    Align2::LEFT_TOP,
                    name,
                    font.clone(),
                    if active { t.text } else { t.text_dim },
                );
            }
            ui.add_space(4.0);
        });
    Actions::default()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::tracker::{self, Stream};
    use std::sync::Arc;

    fn status(stream: &Stream, offset: u64) -> TrackerStatus {
        let mark = stream.at(offset).unwrap();
        let info = stream.info().clone();
        let at = |order: Option<usize>| stream.pattern((*info.orders.get(order?)?)?);
        TrackerStatus {
            patterns: [
                at(mark.order.checked_sub(1)),
                stream.pattern(mark.pattern),
                at(mark.order.checked_add(1)),
            ],
            muted: stream.muted(),
            can_mute: stream.can_mute(),
            info,
            mark,
        }
    }

    #[test]
    fn columns_follow_the_view_options() {
        assert_eq!(shown_columns(true, true).len(), 6);
        assert_eq!(shown_columns(false, true).len(), CELL_CHARS);
        // without the volume column: note, instrument and effect
        let columns = shown_columns(false, false);
        assert_eq!(columns.len(), 10);
        assert!(!columns.contains(&7));
    }

    #[test]
    fn rows_continue_into_neighbouring_patterns() {
        if !tracker::available() {
            return;
        }
        let stream = Stream::from_bytes(&tracker::test_module("rows", 4)).unwrap();
        // the start of the song: nothing above row 0
        let start = status(&stream, 0);
        assert!(row_at(&start, -1).is_none());
        assert_eq!(
            row_at(&start, 0).map(|(_, row, n)| (row, n)),
            Some((0, false))
        );
        assert_eq!(
            row_at(&start, 63).map(|(_, row, n)| (row, n)),
            Some((63, false))
        );
        assert_eq!(
            row_at(&start, 64).map(|(_, row, n)| (row, n)),
            Some((0, true))
        );
        // the second position: rows above come from the first pattern
        let offset = (stream.info().order_seek(1).unwrap() * tracker::SAMPLE_RATE as f64) as u64
            * tracker::FRAME_BYTES;
        stream.seek(offset);
        let second = status(&stream, offset);
        assert_eq!(second.mark.order, 1);
        assert_eq!(
            row_at(&second, -1).map(|(_, row, n)| (row, n)),
            Some((63, true))
        );
        let (above, _, _) = row_at(&second, -1).unwrap();
        assert!(std::ptr::eq(above, second.patterns[0].as_deref().unwrap()));
    }

    #[test]
    fn sounding_instruments_come_from_playing_channels() {
        if !tracker::available() {
            return;
        }
        let stream = Stream::from_bytes(&tracker::test_module("sounding", 4)).unwrap();
        let mut pcm = vec![0u8; tracker::BYTES_PER_SECOND as usize];
        stream.read(&mut pcm);
        let mut playing = status(&stream, tracker::BYTES_PER_SECOND / 2);
        assert_eq!(sounding(&playing), [1]);
        playing.muted[0] = true;
        assert!(sounding(&playing).is_empty());
        playing.muted[0] = false;
        playing.mark.levels = Arc::from(vec![0u8; 4]);
        assert!(sounding(&playing).is_empty());
    }

    /// The views draw without panicking in a narrow and a wide panel, compact or not.
    #[test]
    fn views_render_headless() {
        if !tracker::available() {
            return;
        }
        let stream = Stream::from_bytes(&tracker::test_module("render", 16)).unwrap();
        let mut pcm = vec![0u8; tracker::BYTES_PER_SECOND as usize];
        stream.read(&mut pcm);
        let status = status(&stream, tracker::BYTES_PER_SECOND / 2);
        let theme = Theme::cockpit_dark();
        for (width, compact) in [(260.0, false), (900.0, false), (420.0, true)] {
            let ctx = egui::Context::default();
            let input = egui::RawInput {
                screen_rect: Some(Rect::from_min_size(pos2(0.0, 0.0), vec2(width, 500.0))),
                ..Default::default()
            };
            let mut output = ctx.run_ui(input, |ui| {
                let half = ui.available_height() / 2.0;
                ui.allocate_ui(vec2(ui.available_width(), half), |ui| {
                    pattern(ui, &theme, &status, compact, 13.0);
                });
                samples(ui, &theme, &status, 13.0);
            });
            assert!(!output.shapes.is_empty());
            output.textures_delta.clear();
        }
    }
}
