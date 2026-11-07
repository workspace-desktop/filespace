use super::*;
use crate::fs::ops::{ConflictChoice, JobState};
#[derive(Clone)]
pub(super) struct FileDrag(pub Vec<PathBuf>);
impl Render for FileDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .px_3()
            .py_2()
            .rounded_md()
            .bg(rgb(0x454548))
            .text_color(rgb(0xffffff))
            .child(format!("{} items", self.0.len()))
    }
}
#[derive(Clone)]
pub(super) struct TabDrag {
    pub panel: PanelId,
    pub index: usize,
    pub title: String,
}
impl Render for TabDrag {
    fn render(&mut self, _: &mut Window, _: &mut Context<Self>) -> impl IntoElement {
        div()
            .p_2()
            .bg(rgb(0x454548))
            .text_color(rgb(0xffffff))
            .child(self.title.clone())
    }
}
impl Cockpit {
    pub(super) fn drop_external(
        &mut self,
        files: &ExternalPaths,
        dest_dir: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let sources = files.paths().to_vec();
        if !crate::ui::views::can_drop(&sources, &dest_dir) {
            return;
        }
        let m = window.modifiers();
        let action = if m.alt || (m.control && m.shift) {
            Action::Link { sources, dest_dir }
        } else if m.shift {
            Action::Move { sources, dest_dir }
        } else {
            Action::Copy { sources, dest_dir }
        };
        self.action(action, window, cx);
    }
    pub(super) fn drop_files(
        &mut self,
        files: &FileDrag,
        dest: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        if !crate::ui::views::can_drop(&files.0, &dest) {
            return;
        }
        let m = window.modifiers();
        let sources = files.0.clone();
        let action = if m.alt || (m.control && m.shift) {
            Action::Link {
                sources,
                dest_dir: dest,
            }
        } else if m.control {
            Action::Copy {
                sources,
                dest_dir: dest,
            }
        } else {
            Action::Move {
                sources,
                dest_dir: dest,
            }
        };
        self.action(action, window, cx);
    }
    pub(super) fn jobs(&self, cx: &mut Context<Self>) -> AnyElement {
        let mut cards = div()
            .absolute()
            .bottom_10()
            .right_3()
            .w(px(360.))
            .flex()
            .flex_col()
            .gap_2();
        for job in self.core.ops.jobs().iter().rev().take(5) {
            let id = job.id;
            let mut card = div()
                .p_3()
                .bg(color(self.core.theme.popup))
                .rounded_md()
                .border_1()
                .border_color(color(self.core.theme.separator))
                .flex()
                .flex_col()
                .gap_2()
                .child(job.title.clone())
                .child(div().text_size(px(12.)).child(format!(
                    "{} / {} items · {} / {}",
                    job.done_items,
                    job.total_items,
                    crate::ui::goto::fmt_size(job.done_bytes),
                    crate::ui::goto::fmt_size(job.total_bytes)
                )));
            if let JobState::AwaitingDecision(conflict) = &job.state {
                card = card.child(format!("Already exists: {}", conflict.dest.display()));
                for all in [false, true] {
                    let mut choices = div().flex().gap_2();
                    for (label, choice) in [
                        ("Replace", ConflictChoice::Overwrite),
                        ("Skip", ConflictChoice::Skip),
                        ("Keep both", ConflictChoice::KeepBoth),
                        ("Merge", ConflictChoice::Merge),
                    ] {
                        if choice == ConflictChoice::Merge
                            && !(conflict.source_is_dir && conflict.dest_is_dir)
                        {
                            continue;
                        }
                        choices = choices.child(
                            div()
                                .id(SharedString::from(format!("{id:?}-{label}-{all}")))
                                .px_2()
                                .py_1()
                                .bg(color(self.core.theme.hover))
                                .child(format!("{label}{}", if all { " all" } else { "" }))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    this.core.ops.resolve(id, choice, all);
                                    cx.notify();
                                })),
                        );
                    }
                    card = card.child(choices);
                }
            }
            if let JobState::Failed(error) = &job.state {
                card = card.child(error.clone());
            }
            for (path, error) in job.errors.iter().take(3) {
                card = card.child(format!("{}: {error}", path.display()));
            }
            let done = job.state.is_finished();
            card = card.child(
                div()
                    .id(SharedString::from(format!("job-{id:?}")))
                    .py_1()
                    .child(if done { "Dismiss" } else { "Cancel" })
                    .on_click(cx.listener(move |this, _, _, cx| {
                        if done {
                            this.core.ops.dismiss(id);
                        } else {
                            this.core.ops.cancel(id);
                        }
                        cx.notify();
                    })),
            );
            cards = cards.child(card);
        }
        cards.into_any_element()
    }
    pub(super) fn toggle_tree(&mut self, path: PathBuf, cx: &mut Context<Self>) {
        let tab = self.core.ws.tab_mut();
        if !tab.tree_expanded.remove(&path) {
            tab.tree_expanded.insert(path.clone());
            self.core
                .dirs
                .load_children(tab.id, tab.generation, path, self.core.cfg.show_hidden);
        }
        tab.visible_dirty = true;
        self.tick(cx);
        cx.notify();
    }
}
