//! File-operation progress overlay (bottom-right) and conflict resolution dialog.

use crate::fs::ops::{Conflict, ConflictChoice, JobId, JobState, JobStatus, OpService};
use crate::ui::Theme;
use crate::ui::dialogs::{check_box, no_lone_word, no_lone_word_in};
use crate::ui::palette::answered;
use crate::ui::tips::Tip;
use egui::{Color32, Id, Margin, Rect, RichText, Sense, Stroke, pos2, vec2};
use egui_phosphor::regular as ph;
use std::path::Path;
use std::time::SystemTime;

/// Successful jobs disappear on their own after this many seconds.
const AUTO_DISMISS_SECS: f64 = 5.0;
const CARD_WIDTH: f32 = 310.0;
const MAX_CARDS: usize = 5;

pub fn show(ctx: &egui::Context, ops: &mut OpService, theme: &Theme) {
    let jobs = ops.jobs();
    if jobs.is_empty() {
        return;
    }
    let now = ctx.input(|i| i.time);

    // remember when each job was first seen / finished (for speed and auto-dismiss)
    let mut to_dismiss = Vec::new();
    for j in &jobs {
        let started = Id::new(("job-start", j.id));
        if ctx.data(|d| d.get_temp::<f64>(started)).is_none() {
            ctx.data_mut(|d| d.insert_temp(started, now));
        }
        if j.state.is_finished() {
            let fin = Id::new(("job-finished", j.id));
            let t = ctx.data_mut(|d| *d.get_temp_mut_or_insert_with(fin, || now));
            if j.state == JobState::Completed && j.errors.is_empty() && j.skipped.is_empty() {
                if now - t > AUTO_DISMISS_SECS {
                    to_dismiss.push(j.id);
                } else {
                    ctx.request_repaint_after(std::time::Duration::from_secs_f64(
                        AUTO_DISMISS_SECS - (now - t) + 0.05,
                    ));
                }
            }
        }
    }
    for id in to_dismiss {
        forget(ctx, id);
        ops.dismiss(id);
    }

    let mut actions: Vec<CardAction> = Vec::new();
    let visible: Vec<&JobStatus> = jobs
        .iter()
        .rev()
        .take(MAX_CARDS)
        .collect::<Vec<_>>()
        .into_iter()
        .rev()
        .collect();
    let hidden = jobs.len().saturating_sub(MAX_CARDS);

    egui::Area::new(Id::new("filespace-jobs"))
        .anchor(egui::Align2::RIGHT_BOTTOM, vec2(-12.0, -40.0))
        .order(egui::Order::Foreground)
        .show(ctx, |ui| {
            ui.set_width(CARD_WIDTH);
            ui.spacing_mut().item_spacing.y = 6.0;
            if hidden > 0 {
                ui.label(
                    RichText::new(format!("+{hidden} more operations"))
                        .small()
                        .color(theme.text_dim),
                );
            }
            for j in visible {
                card(ui, j, theme, now, &mut actions);
            }
        });

    for a in actions {
        match a {
            CardAction::Cancel(id) => ops.cancel(id),
            CardAction::Dismiss(id) => {
                forget(ctx, id);
                ops.dismiss(id);
            }
        }
    }

    let pending = jobs.iter().find_map(|j| match &j.state {
        JobState::AwaitingDecision(c) => Some((j.id, c)),
        _ => None,
    });
    if let Some((id, c)) = pending {
        conflict_modal(ctx, ops, theme, id, c);
    }
}

enum CardAction {
    Cancel(JobId),
    Dismiss(JobId),
}

fn forget(ctx: &egui::Context, id: JobId) {
    ctx.data_mut(|d| {
        d.remove::<f64>(Id::new(("job-start", id)));
        d.remove::<f64>(Id::new(("job-finished", id)));
    });
}

fn card(ui: &mut egui::Ui, j: &JobStatus, t: &Theme, now: f64, actions: &mut Vec<CardAction>) {
    let finished = j.state.is_finished();
    egui::Frame::new()
        .fill(t.popup)
        .stroke(Stroke::new(1.0, t.separator))
        .corner_radius(t.round(6.0))
        .inner_margin(Margin::symmetric(10, 8))
        .shadow(egui::Shadow {
            offset: [0, 3],
            blur: 10,
            spread: 0,
            color: Color32::from_black_alpha(if t.dark { 70 } else { 25 }),
        })
        .show(ui, |ui| {
            ui.set_width(CARD_WIDTH - 20.0);
            ui.spacing_mut().item_spacing.y = 3.0;
            // header: state icon, title, close/cancel
            ui.horizontal(|ui| {
                ui.spacing_mut().item_spacing.x = 6.0;
                state_icon(ui, &j.state, t);
                let close_w = 20.0;
                let title_w = (ui.available_width() - close_w - 6.0).max(20.0);
                ui.add_sized(
                    vec2(title_w, 18.0),
                    egui::Label::new(RichText::new(&j.title).color(t.text)).truncate(),
                );
                let (glyph, tip) = if finished {
                    (ph::X, "Dismiss")
                } else {
                    (ph::X, "Cancel")
                };
                let b = ui
                    .add(
                        egui::Button::new(RichText::new(glyph).color(t.text_dim))
                            .frame(false)
                            .min_size(vec2(close_w, 18.0)),
                    )
                    .tip(tip)
                    .described(&j.title);
                if b.clicked() {
                    actions.push(if finished {
                        CardAction::Dismiss(j.id)
                    } else {
                        CardAction::Cancel(j.id)
                    });
                }
            });

            if !finished {
                let frac = progress_fraction(j);
                progress_bar(ui, frac, t);
                let mut parts = Vec::new();
                if let Some(fraction) = j.item_fraction {
                    parts.push(format!("{:.0}% of this file", fraction * 100.));
                }
                if j.total_bytes > 0 {
                    parts.push(format!(
                        "{} of {}",
                        crate::query::format_size(j.done_bytes),
                        crate::query::format_size(j.total_bytes)
                    ));
                }
                if j.total_items > 0 {
                    parts.push(format!("{} of {} items", j.done_items, j.total_items));
                }
                let started = ui
                    .ctx()
                    .data(|d| d.get_temp::<f64>(Id::new(("job-start", j.id))))
                    .unwrap_or(now);
                let elapsed = now - started;
                if j.done_bytes > 0 && elapsed > 1.0 {
                    let speed = j.done_bytes as f64 / elapsed;
                    parts.push(format!("{}/s", crate::query::format_size(speed as u64)));
                    if j.total_bytes > j.done_bytes && speed > 0.0 {
                        parts.push(format!(
                            "{} left",
                            format_eta((j.total_bytes - j.done_bytes) as f64 / speed)
                        ));
                    }
                }
                match &j.state {
                    JobState::Preparing => parts.insert(0, "Preparing…".into()),
                    JobState::AwaitingDecision(_) => {
                        parts.insert(0, "Waiting for your decision".into())
                    }
                    _ => {}
                }
                if !parts.is_empty() {
                    let text = no_lone_word_in(ui, &parts.join("  ·  "), egui::TextStyle::Small);
                    ui.label(RichText::new(text).small().color(t.text_dim));
                }
                if !j.current.is_empty() {
                    ui.add(
                        egui::Label::new(RichText::new(&j.current).small().color(t.text_dim))
                            .truncate(),
                    );
                }
                ui.ctx()
                    .request_repaint_after(std::time::Duration::from_millis(100));
            } else {
                let (mut summary, color) = summary(j, t);
                // (people copy what went wrong, and there can be a path in it)
                if !matches!(j.state, JobState::Failed(_)) {
                    summary = no_lone_word_in(ui, &summary, egui::TextStyle::Small);
                }
                ui.add(egui::Label::new(RichText::new(summary).small().color(color)).wrap());
                if !j.errors.is_empty() {
                    let n = j.errors.len();
                    egui::CollapsingHeader::new(
                        RichText::new(format!("{n} error{}", if n == 1 { "" } else { "s" }))
                            .small()
                            .color(t.error),
                    )
                    .id_salt(("job-errors", j.id))
                    .show(ui, |ui| {
                        egui::ScrollArea::vertical()
                            .max_height(140.0)
                            .id_salt(("job-err-scroll", j.id))
                            .show(ui, |ui| {
                                for (p, msg) in j.errors.iter().take(500) {
                                    let name = p
                                        .file_name()
                                        .map(|n| n.to_string_lossy().into_owned())
                                        .unwrap_or_else(|| p.display().to_string());
                                    ui.add(
                                        egui::Label::new(
                                            RichText::new(format!("{name}: {msg}"))
                                                .small()
                                                .color(t.text),
                                        )
                                        .wrap(),
                                    )
                                    .on_hover_text(no_lone_word(&p.display().to_string()));
                                }
                            });
                    });
                }
            }
        });
}

fn state_icon(ui: &mut egui::Ui, s: &JobState, t: &Theme) {
    let size = 16.0;
    match s {
        JobState::Preparing | JobState::Running => {
            ui.add(egui::Spinner::new().size(size - 2.0).color(t.accent));
        }
        _ => {
            let (glyph, color, name) = match s {
                JobState::AwaitingDecision(_) => (ph::WARNING, t.warning, "Waiting for an answer"),
                JobState::Completed => (ph::CHECK_CIRCLE, t.success, "Done"),
                JobState::Partial => (ph::WARNING_CIRCLE, t.warning, "Partly done"),
                JobState::Failed(_) => (ph::X_CIRCLE, t.error, "Failed"),
                _ => (ph::PROHIBIT, t.text_dim, "Canceled"),
            };
            let icon = ui.label(RichText::new(glyph).size(size).color(color));
            icon.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, name));
        }
    }
}

fn progress_bar(ui: &mut egui::Ui, frac: Option<f32>, t: &Theme) {
    let (rect, _) = ui.allocate_exact_size(vec2(ui.available_width(), 4.0), Sense::hover());
    let track = if t.dark {
        Color32::from_white_alpha(20)
    } else {
        Color32::from_black_alpha(20)
    };
    ui.painter().rect_filled(rect, 2.0, track);
    match frac {
        Some(f) => {
            let mut fill = rect;
            fill.set_right(rect.left() + rect.width() * f.clamp(0.0, 1.0));
            ui.painter().rect_filled(fill, 2.0, t.accent);
        }
        None => {
            // indeterminate: a sliding segment
            let time = ui.input(|i| i.time) as f32;
            let w = rect.width() * 0.3;
            let x = rect.left() + ((time * 0.8).fract() * (rect.width() + w)) - w;
            let seg = Rect::from_min_max(
                pos2(x.max(rect.left()), rect.top()),
                pos2((x + w).min(rect.right()), rect.bottom()),
            );
            if seg.width() > 0.0 {
                ui.painter().rect_filled(seg, 2.0, t.accent);
            }
            ui.ctx().request_repaint();
        }
    }
}

/// Progress in 0..1 by bytes when known, else by items; `None` = indeterminate.
pub fn progress_fraction(j: &JobStatus) -> Option<f32> {
    if let Some(f) = j.item_fraction
        && j.total_items > 0
    {
        return Some(((j.done_items as f32 + f) / j.total_items as f32).min(1.));
    }
    if j.total_bytes > 0 {
        Some((j.done_bytes as f64 / j.total_bytes as f64).clamp(0.0, 1.0) as f32)
    } else if j.total_items > 0 {
        Some((j.done_items as f64 / j.total_items as f64).clamp(0.0, 1.0) as f32)
    } else {
        None
    }
}

fn summary(j: &JobStatus, t: &Theme) -> (String, Color32) {
    let items = |n: u64| format!("{n} item{}", if n == 1 { "" } else { "s" });
    match &j.state {
        JobState::Completed => (
            format!("Done · {}", items(j.done_items.max(j.total_items))),
            t.text_dim,
        ),
        JobState::Partial => {
            let mut parts = vec![format!("{} done", items(j.done_items))];
            if !j.errors.is_empty() {
                parts.push(format!("{} failed", j.errors.len()));
            }
            if !j.skipped.is_empty() {
                parts.push(format!("{} skipped", j.skipped.len()));
            }
            (parts.join(", "), t.warning)
        }
        JobState::Failed(msg) => (format!("Failed: {msg}"), t.error),
        JobState::Canceled => (
            format!(
                "Canceled after {} of {}",
                j.done_items,
                items(j.total_items)
            ),
            t.text_dim,
        ),
        _ => (String::new(), t.text_dim),
    }
}

/// "5 s", "3 min", "1 h 20 min".
pub fn format_eta(secs: f64) -> String {
    let s = secs.max(0.0).round() as u64;
    if s < 60 {
        format!("{s} s")
    } else if s < 3600 {
        format!("{} min", s.div_ceil(60))
    } else {
        format!("{} h {} min", s / 3600, (s % 3600) / 60)
    }
}

// ---------------------------------------------------------------------- conflicts

#[derive(Clone)]
struct SideInfo {
    size: Option<u64>,
    modified: Option<SystemTime>,
    is_dir: bool,
}

fn side_info(p: &Path) -> Option<SideInfo> {
    let m = std::fs::metadata(p).ok()?;
    Some(SideInfo {
        size: if m.is_dir() { None } else { Some(m.len()) },
        modified: m.modified().ok(),
        is_dir: m.is_dir(),
    })
}

fn conflict_modal(ctx: &egui::Context, ops: &OpService, t: &Theme, id: JobId, c: &Conflict) {
    // metadata is read once per conflict, not every frame
    let info_id = Id::new(("conflict-info", id, &c.source, &c.dest));
    let infos: (Option<SideInfo>, Option<SideInfo>) = match ctx.data(|d| d.get_temp(info_id)) {
        Some(v) => v,
        None => {
            let info = |path: &Path| {
                crate::fs::mounts::answers(path).ok()?;
                side_info(path)
            };
            let v = (info(&c.source), info(&c.dest));
            ctx.data_mut(|d| d.insert_temp(info_id, v.clone()));
            v
        }
    };
    let all_id = Id::new(("conflict-apply-all", id));
    let mut apply_all = ctx.data(|d| d.get_temp::<bool>(all_id)).unwrap_or(false);
    let mut choice: Option<ConflictChoice> = None;

    let frame = egui::Frame::new()
        .fill(t.popup)
        .stroke(Stroke::new(1.0, t.separator))
        .corner_radius(t.round(8.0))
        .inner_margin(Margin::same(16));
    egui::Modal::new(Id::new(("conflict-modal", id)))
        .frame(frame)
        .show(ctx, |ui| {
            ui.set_width(440.0);
            ui.horizontal(|ui| {
                let icon = RichText::new(ph::WARNING).size(20.0).color(t.warning);
                // (or a screen reader says that there is something to click)
                ui.add(egui::Label::new(icon).selectable(false));
                ui.label(
                    RichText::new(if c.dest_is_dir {
                        "Folder already exists"
                    } else {
                        "File already exists"
                    })
                    .heading()
                    .color(t.text),
                );
            });
            ui.add_space(4.0);
            let name = c
                .dest
                .file_name()
                .map(|n| n.to_string_lossy().into_owned())
                .unwrap_or_default();
            let dir = c
                .dest
                .parent()
                .map(|p| p.display().to_string())
                .unwrap_or_default();
            let text = format!("“{name}” already exists in {dir}.");
            let text = no_lone_word_in(ui, &text, egui::TextStyle::Body);
            ui.add(
                egui::Label::new(RichText::new(text).color(t.text_dim))
                    .wrap()
                    // (the whole paths are below)
                    .selectable(false),
            );
            ui.add_space(8.0);

            egui::Grid::new(("conflict-grid", id))
                .striped(false)
                .num_columns(2)
                .spacing([16.0, 4.0])
                .show(ui, |ui| {
                    side_rows(ui, t, "Incoming", &c.source, infos.0.as_ref());
                    side_rows(ui, t, "Existing", &c.dest, infos.1.as_ref());
                });
            ui.add_space(10.0);
            if c.permanent {
                ui.add(
                    egui::Label::new(
                        RichText::new(no_lone_word_in(
                            ui,
                            "The existing item can’t go to the Trash here. Overwrite deletes it permanently.",
                            egui::TextStyle::Body,
                        ))
                        .color(t.warning),
                    )
                    .wrap(),
                );
                ui.add_space(8.0);
            }
            const ALL: &str = "Apply to all remaining conflicts";
            check_box(ui, &mut apply_all, ALL);
            ui.add_space(8.0);

            ui.horizontal(|ui| {
                let both_dirs = c.source_is_dir && c.dest_is_dir;
                let mut offer = |button: egui::Response, answer| {
                    if answered(&button) {
                        choice = Some(answer);
                    }
                };
                if both_dirs {
                    let merge = ui.button(format!("{}  Merge", ph::FOLDER_OPEN));
                    let tip = "Combine the folders' contents";
                    offer(merge.on_hover_text(no_lone_word(tip)), ConflictChoice::Merge);
                }
                let tip = if c.permanent {
                    "Delete the existing item permanently and put the incoming one in its place"
                } else {
                    "Move the existing item to the Trash and put the incoming one in its place"
                };
                let overwrite = ui.button("Overwrite").on_hover_text(no_lone_word(tip));
                offer(overwrite, ConflictChoice::Overwrite);
                let both = ui.button("Keep Both");
                let tip = "Give the incoming item a new name";
                offer(both.on_hover_text(no_lone_word(tip)), ConflictChoice::KeepBoth);
                offer(ui.button("Skip"), ConflictChoice::Skip);
                ui.with_layout(egui::Layout::right_to_left(egui::Align::Center), |ui| {
                    let cancel = ui.button(RichText::new("Cancel").color(t.error));
                    let tip = "Stop the whole operation";
                    offer(cancel.on_hover_text(no_lone_word(tip)), ConflictChoice::Cancel);
                });
            });
        });

    if let Some(ch) = choice {
        // (the next question can come at once, and what was pressed for this one isn't an answer to that)
        crate::ui::presses::forget(ctx);
        ops.resolve(id, ch, apply_all);
        ctx.data_mut(|d| {
            d.remove::<bool>(all_id);
            d.remove::<(Option<SideInfo>, Option<SideInfo>)>(info_id);
        });
    } else {
        ctx.data_mut(|d| d.insert_temp(all_id, apply_all));
    }
}

fn side_rows(ui: &mut egui::Ui, t: &Theme, label: &str, path: &Path, info: Option<&SideInfo>) {
    ui.label(RichText::new(label).strong().color(t.text));
    ui.add(
        egui::Label::new(
            RichText::new(path.display().to_string())
                .small()
                .color(t.text_dim),
        )
        .truncate(),
    );
    ui.end_row();
    ui.label("");
    let text = match info {
        None => "unavailable".to_string(),
        Some(i) => {
            let size = if i.is_dir {
                "Folder".to_string()
            } else {
                i.size.map(crate::query::format_size).unwrap_or_default()
            };
            let date = i
                .modified
                .map(|m| {
                    chrono::DateTime::<chrono::Local>::from(m)
                        .format("%Y-%m-%d %H:%M")
                        .to_string()
                })
                .unwrap_or_default();
            format!("{size}  ·  modified {date}")
        }
    };
    ui.label(RichText::new(text).small().color(t.text));
    ui.end_row();
}

#[cfg(test)]
mod tests {
    use super::*;

    fn status(done_b: u64, total_b: u64, done_i: u64, total_i: u64) -> JobStatus {
        JobStatus {
            id: 1,
            title: String::new(),
            state: JobState::Running,
            item_fraction: None,
            total_bytes: total_b,
            done_bytes: done_b,
            total_items: total_i,
            done_items: done_i,
            current: String::new(),
            errors: vec![],
            skipped: vec![],
            no_trash: Default::default(),
        }
    }

    /// People can copy it, and it can end in a path.
    #[test]
    fn what_went_wrong_is_shown_as_it_is() {
        let msg = "Can't read /home/me/my notes";
        let failed = JobStatus {
            state: JobState::Failed(msg.into()),
            ..status(0, 0, 0, 1)
        };
        let (ctx, theme) = (egui::Context::default(), Theme::filespace_dark());
        let mut output = ctx.run_ui(Default::default(), |ui| {
            card(ui, &failed, &theme, 0.0, &mut vec![]);
        });
        output.textures_delta.clear();
        let is_it = |shape: &egui::Shape| match shape {
            egui::Shape::Text(text) => text.galley.text() == format!("Failed: {msg}"),
            _ => false,
        };
        assert!(output.shapes.iter().any(|drawn| is_it(&drawn.shape)));
    }

    #[test]
    fn no_card_ends_with_a_single_word() {
        const MB: u64 = 1_000_000;
        let (ctx, theme) = (egui::Context::default(), Theme::filespace_dark());
        let states = [
            JobState::Running,
            JobState::Partial,
            JobState::Completed,
            JobState::Canceled,
        ];
        for state in states {
            let job = JobStatus {
                state,
                skipped: vec!["/one".into()],
                ..status(20 * MB, 50 * MB, 1, 5)
            };
            let mut lines = 0;
            for size in 16..120 {
                let size = size as f32 / 2.0;
                let mut output = ctx.run_ui(Default::default(), |ui| {
                    // (for the speed and the time that is left)
                    ui.data_mut(|d| d.insert_temp(Id::new(("job-start", job.id)), 0.0));
                    let small = egui::FontId::proportional(size);
                    let styles = &mut ui.style_mut().text_styles;
                    styles.insert(egui::TextStyle::Small, small);
                    card(ui, &job, &theme, 10.0, &mut vec![]);
                });
                output.textures_delta.clear();
                let lone = crate::ui::dialogs::bad_last_lines(&output.shapes);
                assert!(lone.is_empty(), "{size}: {lone:?}");
                for drawn in &output.shapes {
                    if let egui::Shape::Text(text) = &drawn.shape {
                        lines = lines.max(text.galley.rows.len());
                    }
                }
            }
            assert!(lines > 1, "{:?} never wraps", job.state);
        }
    }

    #[test]
    fn fraction_prefers_bytes() {
        assert_eq!(progress_fraction(&status(50, 100, 0, 10)), Some(0.5));
        assert_eq!(progress_fraction(&status(0, 0, 3, 4)), Some(0.75));
        assert_eq!(progress_fraction(&status(0, 0, 0, 0)), None);
        assert_eq!(progress_fraction(&status(200, 100, 0, 0)), Some(1.0));
    }

    #[test]
    fn eta_format() {
        assert_eq!(format_eta(4.4), "4 s");
        assert_eq!(format_eta(61.0), "2 min");
        assert_eq!(format_eta(3600.0 + 20.0 * 60.0), "1 h 20 min");
    }
}
