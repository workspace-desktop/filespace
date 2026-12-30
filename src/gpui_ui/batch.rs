use super::dialogs::Modal;
use super::*;
use crate::ui::batch_rename::{CaseMode, DateSource, InsertAt, Step};
impl Filespace {
    fn field(
        &mut self,
        key: String,
        label: &str,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
        change: impl Fn(&mut Self, String) + 'static,
    ) -> AnyElement {
        let entity = if let Some(entity) = self.fields.get(&key) {
            if entity.read(cx).value().as_ref() != value
                && !entity.read(cx).focus_handle(cx).is_focused(window)
            {
                entity.update(cx, |s, cx| s.set_value(value, window, cx));
            }
            entity.clone()
        } else {
            let entity = cx.new(|cx| {
                let mut s = InputState::new(window, cx);
                s.set_value(value, window, cx);
                s
            });
            self.field_subscriptions.insert(
                key.clone(),
                cx.subscribe_in(&entity, window, move |this, input, event, _, cx| {
                    if matches!(event, InputEvent::Change) {
                        change(this, input.read(cx).value().to_string());
                        cx.notify();
                    }
                }),
            );
            self.fields.insert(key, entity.clone());
            entity
        };
        div()
            .flex()
            .items_center()
            .gap_2()
            .child(div().w(px(90.)).text_size(px(12.)).child(label.to_owned()))
            .child(div().flex_1().child(Input::new(&entity)))
            .into_any_element()
    }
    fn batch_edit(
        &mut self,
        key: String,
        change: impl FnOnce(&mut crate::ui::batch_rename::BatchRenameState),
    ) {
        if let Some(Modal::Batch(state)) = &mut self.modal {
            state.edit(key, change);
        }
    }
    fn step_field(
        &mut self,
        index: usize,
        field: &'static str,
        value: String,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let key = format!("step-{index}-{field}");
        self.field(key.clone(), field, value, window, cx, move |this, value| {
            this.batch_edit(key.clone(), |state| {
                if let Some(step) = state.steps.get_mut(index) {
                    match (step, field) {
                        (Step::Replace { find, .. }, "Find") => *find = value,
                        (Step::Replace { replace, .. }, "Replace") => *replace = value,
                        (Step::Remove { first, .. }, "First") => {
                            if let Ok(n) = value.parse() {
                                *first = n;
                            }
                        }
                        (Step::Remove { last, .. }, "Last") => {
                            if let Ok(n) = value.parse() {
                                *last = n;
                            }
                        }
                        (Step::Insert { text, .. }, "Text") => *text = value,
                        (Step::Number { start, .. }, "Start") => {
                            if let Ok(n) = value.parse() {
                                *start = n;
                            }
                        }
                        (Step::Number { step, .. }, "Step") => {
                            if let Ok(n) = value.parse() {
                                *step = n;
                            }
                        }
                        (Step::Number { pad, .. }, "Padding") => {
                            if let Ok(n) = value.parse::<usize>() {
                                *pad = n.min(64);
                            }
                        }
                        (
                            Step::Number { template, .. } | Step::Date { template, .. },
                            "Template",
                        ) => *template = value,
                        (Step::Date { format, .. }, "Format") => *format = value,
                        (
                            Step::Insert { at, .. }
                            | Step::Number { at, .. }
                            | Step::Date { at, .. },
                            "Position",
                        ) => {
                            *at = match value.as_str() {
                                "start" => InsertAt::Start,
                                "end" => InsertAt::End,
                                _ => InsertAt::Position(value.parse().unwrap_or(0)),
                            }
                        }
                        _ => {}
                    }
                }
            })
        })
    }
    pub(super) fn batch_dialog(
        &mut self,
        window: &mut Window,
        cx: &mut Context<Self>,
    ) -> AnyElement {
        let Some(Modal::Batch(state)) = &self.modal else {
            unreachable!()
        };
        let steps = state.steps.clone();
        let item_count = state.items.len();
        let errors = state.error_count();
        let protect = state.protect_ext;
        let mut body = div()
            .id("batch-body")
            .max_h(px(480.))
            .overflow_y_scroll()
            .flex()
            .flex_col()
            .gap_3();
        body = body.child(
            div()
                .flex()
                .gap_3()
                .child(
                    div()
                        .id("protect")
                        .py_2()
                        .child(format!(
                            "{} Protect extensions",
                            if protect { "☑" } else { "☐" }
                        ))
                        .on_click(cx.listener(|this, _, _, cx| {
                            this.batch_edit("protect".into(), |s| s.protect_ext = !s.protect_ext);
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .id("undo-rename")
                        .py_2()
                        .child("Undo")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(Modal::Batch(s)) = &mut this.modal {
                                s.undo();
                                s.recompute();
                            }
                            this.fields.clear();
                            this.field_subscriptions.clear();
                            cx.notify();
                        })),
                )
                .child(
                    div()
                        .id("redo-rename")
                        .py_2()
                        .child("Redo")
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(Modal::Batch(s)) = &mut this.modal {
                                s.redo();
                                s.recompute();
                            }
                            this.fields.clear();
                            this.field_subscriptions.clear();
                            cx.notify();
                        })),
                ),
        );
        let mut add = div().flex().flex_wrap().gap_2();
        let defaults = [
            Step::Replace {
                find: String::new(),
                replace: String::new(),
                case_sensitive: true,
            },
            Step::Insert {
                text: String::new(),
                at: InsertAt::Start,
            },
            Step::Remove { first: 0, last: 0 },
            Step::Case(CaseMode::Lower),
            Step::Trim { collapse: false },
            Step::Number {
                start: 1,
                step: 1,
                pad: 3,
                at: InsertAt::Start,
                template: "{n}_".into(),
            },
            Step::Date {
                source: DateSource::Modified,
                format: "%Y-%m-%d".into(),
                at: InsertAt::Start,
                template: "{date}_".into(),
            },
        ];
        for (index, step) in defaults.into_iter().enumerate() {
            add = add.child(
                div()
                    .id(index)
                    .px_2()
                    .py_1()
                    .rounded_md()
                    .bg(color(self.core.theme.hover))
                    .child(format!("+ {}", step.title()))
                    .on_click(cx.listener(move |this, _, _, cx| {
                        this.batch_edit(format!("add-{index}"), |s| s.steps.push(step.clone()));
                        cx.notify();
                    })),
            );
        }
        body = body.child(add);
        for (index, step) in steps.into_iter().enumerate() {
            let mut row = div()
                .flex()
                .flex_col()
                .gap_2()
                .p_3()
                .rounded_md()
                .bg(color(self.core.theme.surface))
                .child(
                    div()
                        .flex()
                        .justify_between()
                        .child(step.title())
                        .child(div().id(("step-up", index)).px_2().child("↑").on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.batch_edit(format!("up-{index}"), |s| {
                                    if index > 0 {
                                        s.steps.swap(index, index - 1);
                                    }
                                });
                                this.fields.clear();
                                this.field_subscriptions.clear();
                                cx.notify();
                            }),
                        ))
                        .child(div().id(("step-down", index)).px_2().child("↓").on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.batch_edit(format!("down-{index}"), |s| {
                                    if index + 1 < s.steps.len() {
                                        s.steps.swap(index, index + 1);
                                    }
                                });
                                this.fields.clear();
                                this.field_subscriptions.clear();
                                cx.notify();
                            }),
                        ))
                        .child(div().id(("remove-step", index)).child("Remove").on_click(
                            cx.listener(move |this, _, _, cx| {
                                this.batch_edit(format!("remove-{index}"), |s| {
                                    s.steps.remove(index);
                                });
                                this.fields.clear();
                                this.field_subscriptions.clear();
                                cx.notify();
                            }),
                        )),
                );
            let position = match &step {
                Step::Insert { at, .. } | Step::Number { at, .. } | Step::Date { at, .. } => {
                    Some(match at {
                        InsertAt::Start => "start".into(),
                        InsertAt::End => "end".into(),
                        InsertAt::Position(n) => n.to_string(),
                    })
                }
                _ => None,
            };
            let fields = match &step {
                Step::Replace { find, replace, .. } => {
                    vec![("Find", find.clone()), ("Replace", replace.clone())]
                }
                Step::Remove { first, last } => {
                    vec![("First", first.to_string()), ("Last", last.to_string())]
                }
                Step::Insert { text, .. } => vec![("Text", text.clone())],
                Step::Number {
                    start,
                    step,
                    pad,
                    template,
                    ..
                } => vec![
                    ("Start", start.to_string()),
                    ("Step", step.to_string()),
                    ("Padding", pad.to_string()),
                    ("Template", template.clone()),
                ],
                Step::Date {
                    format, template, ..
                } => vec![("Format", format.clone()), ("Template", template.clone())],
                _ => vec![],
            };
            for (field, value) in fields {
                row = row.child(self.step_field(index, field, value, window, cx));
            }
            if let Some(position) = position {
                row = row.child(self.step_field(index, "Position", position, window, cx)).child(
                    div()
                        .text_size(px(11.))
                        .child("Position: start, end, or character index. Tokens: {n}, {date}, {name}, {id}."),
                );
            }
            let choice = match step {
                Step::Case(mode) => Some(format!("Case: {mode:?}")),
                Step::Replace { case_sensitive, .. } => {
                    Some(format!("Case sensitive: {case_sensitive}"))
                }
                Step::Trim { collapse } => Some(format!("Collapse spaces: {collapse}")),
                Step::Date { source, .. } => Some(format!("Date: {source:?}")),
                _ => None,
            };
            if let Some(label) = choice {
                row = row.child(
                    div()
                        .id(("step-choice", index))
                        .py_2()
                        .child(label)
                        .on_click(cx.listener(move |this, _, _, cx| {
                            this.batch_edit(format!("choice-{index}"), |s| {
                                match &mut s.steps[index] {
                                    Step::Case(mode) => {
                                        *mode = match mode {
                                            CaseMode::Lower => CaseMode::Upper,
                                            CaseMode::Upper => CaseMode::Title,
                                            CaseMode::Title => CaseMode::Sentence,
                                            CaseMode::Sentence => CaseMode::Lower,
                                        }
                                    }
                                    Step::Replace { case_sensitive, .. } => {
                                        *case_sensitive = !*case_sensitive
                                    }
                                    Step::Trim { collapse } => *collapse = !*collapse,
                                    Step::Date { source, .. } => {
                                        *source = match source {
                                            DateSource::Modified => DateSource::Created,
                                            DateSource::Created => DateSource::Today,
                                            DateSource::Today => DateSource::Modified,
                                        }
                                    }
                                    _ => {}
                                }
                            });
                            cx.notify();
                        })),
                );
            }
            body = body.child(row);
        }
        body = body.child(
            div()
                .mt_2()
                .child(format!("Preview · {item_count} items · {errors} conflicts")),
        );
        let preview = uniform_list(
            "batch-preview",
            item_count,
            cx.processor(|this, range: std::ops::Range<usize>, window, cx| {
                let keep = range.clone();
                let expired: Vec<_> = this
                    .fields
                    .iter()
                    .filter_map(|(key, entity)| {
                        key.strip_prefix("manual-")
                            .and_then(|s| s.parse::<usize>().ok())
                            .filter(|index| {
                                !keep.contains(index)
                                    && !entity.read(cx).focus_handle(cx).is_focused(window)
                            })
                            .map(|_| key.clone())
                    })
                    .collect();
                for key in expired {
                    this.fields.remove(&key);
                    this.field_subscriptions.remove(&key);
                }
                range
                    .map(|index| {
                        let (path, name, error) = {
                            let Some(Modal::Batch(state)) = &this.modal else {
                                return div().into_any_element();
                            };
                            let (path, name) = state.items[index].clone();
                            (path, name, state.validation_errors()[index].clone())
                        };
                        let key = format!("manual-{index}");
                        let field = this.field(
                            key.clone(),
                            "New name",
                            name,
                            window,
                            cx,
                            move |this, name| {
                                this.batch_edit(key.clone(), |s| s.manual[index] = Some(name))
                            },
                        );
                        div()
                            .h(px(90.))
                            .child(
                                path.file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .into_owned(),
                            )
                            .child(field)
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(color(this.core.theme.error))
                                    .child(error.unwrap_or_default()),
                            )
                            .into_any_element()
                    })
                    .collect::<Vec<_>>()
            }),
        )
        .h(px(220.))
        .w_full();
        body = body.child(preview);
        let content = div()
            .w(px(720.))
            .max_h(px(650.))
            .p_5()
            .rounded_lg()
            .bg(color(self.core.theme.popup))
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_size(px(18.)).child("Batch rename"))
            .child(body)
            .child(
                div()
                    .flex()
                    .justify_end()
                    .gap_3()
                    .child(
                        div()
                            .id("batch-cancel")
                            .px_3()
                            .py_2()
                            .child("Cancel")
                            .on_click(cx.listener(|this, _, w, cx| {
                                this.modal = None;
                                this.focus.focus(w);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("batch-apply")
                            .px_3()
                            .py_2()
                            .bg(color(self.core.theme.selection))
                            .rounded_md()
                            .child("Rename files")
                            .on_click(cx.listener(|this, _, w, cx| this.submit(w, cx))),
                    ),
            );
        div()
            .absolute()
            .inset_0()
            .bg(rgba(0x00000088))
            .flex()
            .items_center()
            .justify_center()
            .child(content)
            .into_any_element()
    }
}
