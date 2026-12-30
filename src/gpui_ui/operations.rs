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
impl Filespace {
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
        self.core.external_drop(
            sources,
            Some(dest_dir.into()),
            m.shift,
            m.alt || (m.control && m.shift),
            None,
            None,
        );
        self.tick(cx);
        self.show_drop_prompt(window, cx);
        cx.notify();
    }
    pub(super) fn drop_files(
        &mut self,
        files: &FileDrag,
        dest: PathBuf,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) {
        let m = window.modifiers();
        let mods = egui::Modifiers {
            alt: m.alt,
            ctrl: m.control,
            shift: m.shift,
            ..Default::default()
        };
        if let Some(action) =
            crate::ui::views::internal_drop_action(files.0.clone(), dest, &mods, &self.core.cfg)
        {
            self.action(action, window, cx);
            self.show_drop_prompt(window, cx);
        }
    }

    fn show_drop_prompt(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        use crate::ui::views::DropOp;
        if self.drop_prompt_open {
            return;
        }
        let Some((sources, dest)) = self.core.drop_menu_paths() else {
            return;
        };
        let mut detail = sources
            .iter()
            .take(12)
            .map(|p| p.display().to_string())
            .collect::<Vec<_>>();
        if sources.len() > detail.len() {
            detail.push(format!("and {} more", sources.len() - detail.len()));
        }
        let answer = window.prompt(
            PromptLevel::Info,
            &format!("Drop into {}", dest.display()),
            Some(&detail.join("\n")),
            &["Cancel", "Copy Here", "Move Here", "Link Here"],
            cx,
        );
        self.drop_prompt_open = true;
        cx.spawn_in(window, async move |this, cx| {
            let op = match answer.await {
                Ok(1) => Some(DropOp::Copy),
                Ok(2) => Some(DropOp::Move),
                Ok(3) => Some(DropOp::Link),
                _ => None,
            };
            let _ = this.update_in(cx, |this, window, cx| {
                this.drop_prompt_open = false;
                this.core.close_drop_menu(op);
                this.show_drop_prompt(window, cx);
                cx.notify();
            });
        })
        .detach();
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
                if conflict.permanent {
                    card = card.child(
                        "The existing item can’t go to the Trash here. Replace deletes it permanently.",
                    );
                }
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
