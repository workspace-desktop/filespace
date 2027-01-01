use super::*;
use crate::ui::{
    Popup,
    dialogs::{self, Dialog, PromptKind},
    options::SETTINGS,
};
pub(super) enum Modal {
    GoTo,
    Palette,
    Settings,
    Dialog(Dialog),
    Rename(PathBuf),
    Setting(usize),
    KeyBinding(CommandId),
    Favorites,
    Types,
    Batch(crate::ui::batch_rename::BatchRenameState),
}
impl Filespace {
    pub(super) fn consume_popup(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        if self.modal.is_none() {
            self.core.next_prompt();
        }
        if let Some(popup) = self.core.popup.take() {
            let (modal, text) = match popup {
                Popup::GoTo(_) => (
                    Modal::GoTo,
                    self.core.ws.tab().location.to_string_lossy().into_owned(),
                ),
                Popup::Palette(_) => (Modal::Palette, String::new()),
                Popup::Options(_) => (Modal::Settings, String::new()),
                Popup::Dialog(dialog) => {
                    let text = match &dialog {
                        Dialog::Prompt { text, .. } => text.clone(),
                        Dialog::Compress { name, .. } => name.clone(),
                        _ => String::new(),
                    };
                    (Modal::Dialog(dialog), text)
                }
                Popup::Convert(_) => {
                    self.core
                        .toast("Convert / Compress is available in the egui edition");
                    return;
                }
                Popup::BatchRename(state) => (Modal::Batch(state), String::new()),
            };
            self.fields.clear();
            self.field_subscriptions.clear();
            if let Modal::Dialog(Dialog::Properties { paths }) = &modal {
                self.properties =
                    super::properties::Properties::load(paths.clone(), self.bridge.clone());
            }
            if let Modal::Dialog(Dialog::OpenWith { paths, .. }) = &modal {
                self.app_choices = None;
                self.app_choices_pending = Default::default();
                let slot = self.app_choices_pending.clone();
                let paths = paths.clone();
                let bridge = self.bridge.clone();
                std::thread::spawn(move || {
                    crate::fs::launch::refresh_apps();
                    let mime = paths
                        .first()
                        .map(|p| crate::fs::launch::mime_of(p))
                        .unwrap_or_default();
                    let choices = (
                        crate::fs::launch::apps_for_mime(&mime),
                        crate::fs::launch::all_apps(),
                    );
                    *slot.lock().unwrap() = Some(choices);
                    crate::ui::wake::request(&bridge);
                });
            }
            self.modal_index = 0;
            self.goto = crate::ui::goto::GoToState::new(self.core.ws.tab().location.clone());
            self.modal = Some(modal);
            self.input.update(cx, |s, cx| {
                s.set_value(text, window, cx);
                s.focus(window, cx);
            });
            window.on_next_frame(|w, cx| {
                w.dispatch_keystroke(Keystroke::parse("ctrl-a").unwrap(), cx);
            });
        }
        if let Some(rename) = self.core.ws.tab_mut().rename.take() {
            self.modal = Some(Modal::Rename(rename.path));
            self.input.update(cx, |s, cx| {
                s.set_value(rename.text, window, cx);
                s.focus(window, cx);
            });
            window.on_next_frame(|w, cx| {
                w.dispatch_keystroke(Keystroke::parse("ctrl-a").unwrap(), cx);
            });
        }
    }
    /// Some questions only take a click, no Enter (see [`Dialog::Confirm`]).
    pub(super) fn enter_submits(&self) -> bool {
        !matches!(
            &self.modal,
            Some(Modal::Dialog(
                Dialog::Confirm { enter: false, .. } | Dialog::Run { .. }
            ))
        )
    }
    pub(super) fn submit(&mut self, window: &mut Window, cx: &mut Context<Self>) {
        let text = self.input.read(cx).value().to_string();
        let Some(modal) = self.modal.take() else {
            return;
        };
        let picked = self
            .chooser(&modal, &text)
            .and_then(|rows| rows.into_iter().nth(self.modal_index))
            .map(|(_, action)| action);
        let action = match modal {
            Modal::GoTo => Some(Action::Navigate {
                tab: None,
                path: self
                    .go_items
                    .get(self.modal_index)
                    .map(|i| i.path.clone())
                    .unwrap_or_else(|| {
                        crate::ui::goto::resolve_input(&text, &self.core.ws.tab().location)
                    }),
                dest: Destination::CurrentTab,
            }),
            Modal::Palette => {
                crate::ui::palette::native_commands(&text, &self.core.cfg, &self.bridge)
                    .into_iter()
                    .nth(self.modal_index)
                    .map(Action::Run)
            }
            Modal::Batch(state) => {
                if state.error_count() > 0 {
                    self.modal = Some(Modal::Batch(state));
                    self.core.actions.push(Action::Toast(
                        "Resolve invalid or conflicting names before renaming".into(),
                    ));
                    self.tick(cx);
                    return;
                }
                Some(Action::RenameMany(state.changed()))
            }
            Modal::Setting(index) => {
                if let Err(error) = self.save_setting(index, &text) {
                    self.modal = Some(Modal::Setting(index));
                    self.core.actions.push(Action::Toast(error));
                    self.tick(cx);
                    return;
                }
                self.modal = Some(Modal::Settings);
                self.input.update(cx, |s, cx| s.set_value("", window, cx));
                None
            }
            Modal::KeyBinding(command) => {
                let keys: Vec<_> = text
                    .split(',')
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_owned)
                    .collect();
                if keys
                    .iter()
                    .any(|s| crate::commands::Chord::parse(s).is_none())
                {
                    self.modal = Some(Modal::KeyBinding(command));
                    self.core
                        .actions
                        .push(Action::Toast("Invalid shortcut".into()));
                    self.tick(cx);
                    return;
                }
                self.core.cfg.keymap.overrides.insert(command, keys);
                self.core.native_config_changed();
                self.modal = Some(Modal::Settings);
                self.input.update(cx, |s, cx| s.set_value("", window, cx));
                None
            }
            Modal::Rename(path) => Some(Action::RenameMany(vec![(path, text)])),
            Modal::Dialog(Dialog::Confirm { ref then, .. }) if !then.can_be_confirmed() => {
                self.modal = Some(modal);
                let text = "Waiting for the drive to answer".into();
                self.core.actions.push(Action::Toast(text));
                self.tick(cx);
                return;
            }
            Modal::Dialog(Dialog::Confirm { then, .. }) => Some(then),
            Modal::Dialog(Dialog::Run {
                file,
                terminal,
                remember,
                ..
            }) => Some(Action::RunProgram {
                file,
                terminal: terminal == Some(true),
                remember,
            }),
            Modal::Dialog(Dialog::Prompt { title, kind, .. }) => {
                let text = text.trim().to_owned();
                let layouts = self.core.user.layouts.keys().cloned().collect::<Vec<_>>();
                if let Err(error) = crate::ui::dialogs::validate_prompt(&kind, &text, &layouts) {
                    self.modal = Some(Modal::Dialog(Dialog::Prompt {
                        title,
                        text,
                        kind,
                        just_opened: false,
                    }));
                    self.core.actions.push(Action::Toast(error));
                    self.tick(cx);
                    return;
                }
                Some(match kind {
                    PromptKind::NewFolder { dir } => Action::CreateFolder { dir, name: text },
                    PromptKind::NewFile { dir } => Action::CreateFile { dir, name: text },
                    PromptKind::SaveLayout => Action::SaveLayout(text),
                })
            }
            Modal::Dialog(Dialog::Compress {
                sources,
                dir,
                format,
                ..
            }) => match crate::ui::dialogs::validate_compress(&dir, &text, format) {
                Ok(dest) => Some(Action::Compress {
                    sources,
                    dest,
                    format,
                }),
                Err(error) => Some(Action::Toast(error)),
            },
            _ => picked,
        };
        self.focus.focus(window);
        if let Some(action) = action {
            if let Action::Run(id) = action {
                self.command(id, window, cx);
            } else {
                self.action(action, window, cx);
            }
        }
        cx.notify();
    }
    pub(super) fn dialog(&mut self, _window: &mut Window, cx: &mut Context<Self>) -> AnyElement {
        if matches!(self.modal, Some(Modal::Types)) {
            return self.type_dialog(cx);
        }
        if matches!(self.modal, Some(Modal::Batch(_))) {
            return self.batch_dialog(_window, cx);
        }
        if matches!(self.modal, Some(Modal::Dialog(Dialog::Properties { .. }))) {
            return self.properties_dialog(cx);
        }
        let modal = self.modal.as_ref().unwrap();
        let title = match modal {
            Modal::GoTo => "Go to folder",
            Modal::Palette => "Commands",
            Modal::Settings => "Preferences",
            Modal::Rename(_) => "Rename",
            Modal::Setting(index) => SETTINGS[*index].label,
            Modal::KeyBinding(command) => command.label(),
            Modal::Favorites => "Favorite commands",
            Modal::Batch(_) => "Batch rename",
            Modal::Types => "File types",
            Modal::Dialog(dialog) => match dialog {
                Dialog::Confirm { title, .. } | Dialog::Prompt { title, .. } => title.as_str(),
                Dialog::About { .. } => CommandId::About.label(),
                Dialog::Shortcuts(_) => CommandId::KeyboardShortcuts.label(),
                Dialog::Run { .. } => dialogs::RUN_OR_OPEN,
                Dialog::Properties { .. } => "Properties",
                Dialog::OpenWith { .. } => "Open with",
                Dialog::SearchTabs { .. } => "Search tabs",
                Dialog::Layouts { .. } => "Saved layouts",
                Dialog::NewDocument { .. } => "New document",
                Dialog::Compress { .. } => "Create archive",
            },
        };
        let mut content = div()
            .flex()
            .flex_col()
            .gap_3()
            .p_5()
            .w(px(640.))
            .max_h(px(620.))
            .rounded_lg()
            .bg(color(self.core.theme.popup))
            .border_1()
            .border_color(color(self.core.theme.separator))
            .child(
                div()
                    .flex()
                    .justify_between()
                    .items_center()
                    .child(div().text_size(px(18.)).child(title.to_owned()))
                    .child(div().id("dismiss").px_2().child("×").on_click(cx.listener(
                        |this, _, w, cx| {
                            this.modal = None;
                            this.focus.focus(w);
                            cx.notify();
                        },
                    ))),
            );
        if matches!(
            modal,
            Modal::GoTo
                | Modal::Palette
                | Modal::Settings
                | Modal::Rename(_)
                | Modal::Setting(_)
                | Modal::KeyBinding(_)
                | Modal::Favorites
                | Modal::Dialog(
                    Dialog::Prompt { .. }
                        | Dialog::Compress { .. }
                        | Dialog::SearchTabs { .. }
                        | Dialog::OpenWith { .. }
                )
        ) {
            content = content.child(Input::new(&self.input));
        }
        let query = self.input.read(cx).value().to_lowercase();
        let mut rows = div()
            .id("modal-scroll")
            .overflow_y_scroll()
            .min_h_0()
            .flex_1()
            .flex()
            .flex_col()
            .gap_1();
        match modal {
            Modal::GoTo => {
                for (index, item) in self.go_items.iter().enumerate() {
                    let path = item.path.clone();
                    rows = rows.child(
                        div()
                            .id(index)
                            .px_2()
                            .py_2()
                            .when(index == self.modal_index, |s| {
                                s.bg(color(self.core.theme.selection))
                            })
                            .child(item.label.clone())
                            .child(
                                div()
                                    .text_size(px(11.))
                                    .text_color(color(self.core.theme.text_dim))
                                    .child(item.detail.clone()),
                            )
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.modal = None;
                                this.action(
                                    Action::Open {
                                        path: path.clone(),
                                        dest: Destination::CurrentTab,
                                    },
                                    w,
                                    cx,
                                );
                            })),
                    );
                }
            }
            Modal::Palette => {
                for (index, command) in
                    crate::ui::palette::native_commands(&query, &self.core.cfg, &self.bridge)
                        .into_iter()
                        .enumerate()
                {
                    rows = rows.child(
                        div()
                            .id(index)
                            .px_2()
                            .py_2()
                            .when(index == self.modal_index, |s| {
                                s.bg(color(self.core.theme.selection))
                            })
                            .hover(|s| s.bg(rgb(0x454548)))
                            .flex()
                            .justify_between()
                            .child(format!("{}  ·  {}", command.category(), command.label()))
                            .child(
                                div()
                                    .flex()
                                    .gap_3()
                                    .child(self.core.cfg.keymap.working_keys(command).join(", "))
                                    .child(
                                        div()
                                            .id(("favorite-command", index))
                                            .px_2()
                                            .child(
                                                if self
                                                    .core
                                                    .cfg
                                                    .favorite_commands
                                                    .contains(&command)
                                                {
                                                    "★"
                                                } else {
                                                    "☆"
                                                },
                                            )
                                            .on_mouse_down(
                                                MouseButton::Left,
                                                cx.listener(move |this, _, _, cx| {
                                                    cx.stop_propagation();
                                                    let favorites =
                                                        &mut this.core.cfg.favorite_commands;
                                                    if favorites.contains(&command) {
                                                        favorites.retain(|c| *c != command);
                                                    } else {
                                                        favorites.push(command);
                                                    }
                                                    this.core.native_config_changed();
                                                    cx.notify();
                                                }),
                                            ),
                                    ),
                            )
                            .on_click(cx.listener(move |this, _, w, cx| {
                                this.modal = None;
                                this.command(command, w, cx);
                            })),
                    );
                }
            }
            Modal::Settings => {
                for (index, setting) in SETTINGS.iter().enumerate().filter(|(_, s)| {
                    s.label.to_lowercase().contains(&query)
                        || s.description.to_lowercase().contains(&query)
                }) {
                    let value = self.setting_value(index);
                    rows = rows.child(
                        div()
                            .id(index)
                            .py_2()
                            .px_2()
                            .flex()
                            .gap_4()
                            .child(
                                div().flex_1().child(setting.label).child(
                                    div()
                                        .text_size(px(11.))
                                        .text_color(color(self.core.theme.text_dim))
                                        .child(setting.description),
                                ),
                            )
                            .child(value)
                            .on_click(
                                cx.listener(move |this, _, w, cx| this.edit_setting(index, w, cx)),
                            ),
                    );
                }
            }
            Modal::Dialog(Dialog::Confirm { message, .. }) => rows = rows.child(message.clone()),
            Modal::Dialog(Dialog::About { .. }) => {
                use crate::ui::about::{LICENSE, WHAT, details};
                rows = rows.child(format!("{}\n\n{WHAT}\n\n{LICENSE}", details()))
            }
            Modal::Dialog(Dialog::Shortcuts(_)) => {
                rows = rows.child(crate::ui::shortcuts::text(&self.core.cfg))
            }
            Modal::Dialog(Dialog::Run {
                file,
                terminal,
                remember,
                ..
            }) => {
                rows = rows.child(dialogs::run_warning(file));
                let boxes = [
                    (dialogs::IN_TERMINAL, *terminal),
                    (dialogs::RUN_UNASKED, Some(*remember)),
                ];
                for (index, (label, on)) in boxes.into_iter().enumerate() {
                    let Some(on) = on else { continue };
                    let sign = if on { "☑" } else { "☐" };
                    rows = rows.child(
                        div()
                            .id(index)
                            .py_2()
                            .child(format!("{sign} {label}"))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(Modal::Dialog(Dialog::Run {
                                    terminal, remember, ..
                                })) = &mut this.modal
                                {
                                    match index {
                                        0 => *terminal = Some(!on),
                                        _ => *remember = !on,
                                    }
                                }
                                cx.notify();
                            })),
                    );
                }
            }
            Modal::Dialog(Dialog::OpenWith { show_all, .. }) => {
                rows = rows.child(
                    div()
                        .id("all-apps")
                        .py_2()
                        .child(if *show_all {
                            "Show recommended apps"
                        } else {
                            "Show all apps"
                        })
                        .on_click(cx.listener(|this, _, _, cx| {
                            if let Some(Modal::Dialog(Dialog::OpenWith { show_all, .. })) =
                                &mut this.modal
                            {
                                *show_all = !*show_all;
                            }
                            cx.notify();
                        })),
                );
                if self.app_choices.is_none() {
                    rows = rows.child("Loading applications…");
                }
            }
            Modal::Dialog(Dialog::Compress { format, .. }) => {
                for (index, f) in crate::fs::archive::ArchiveFormat::ALL
                    .into_iter()
                    .enumerate()
                {
                    rows = rows.child(
                        div()
                            .id(index)
                            .py_2()
                            .child(format!(
                                "{} {}",
                                if f == *format { "●" } else { "○" },
                                f.label()
                            ))
                            .on_click(cx.listener(move |this, _, _, cx| {
                                if let Some(Modal::Dialog(Dialog::Compress { format, .. })) =
                                    &mut this.modal
                                {
                                    *format = f;
                                }
                                cx.notify();
                            })),
                    );
                }
            }
            Modal::Dialog(Dialog::Properties { paths }) => {
                for path in paths {
                    rows = rows.child(path.to_string_lossy().into_owned());
                }
            }
            _ => {}
        }
        if matches!(
            modal,
            Modal::Dialog(
                Dialog::OpenWith { .. }
                    | Dialog::SearchTabs { .. }
                    | Dialog::Layouts { .. }
                    | Dialog::NewDocument { .. }
            )
        ) {
            for (index, (label, action)) in self
                .chooser(modal, &query)
                .unwrap_or_default()
                .into_iter()
                .enumerate()
            {
                let layout = if let Action::LoadLayout(name) = &action {
                    Some(name.clone())
                } else {
                    None
                };
                rows = rows.child(
                    div()
                        .id(("choice", index))
                        .px_2()
                        .py_2()
                        .flex()
                        .justify_between()
                        .when(index == self.modal_index, |s| {
                            s.bg(color(self.core.theme.selection))
                        })
                        .child(label)
                        .when_some(layout, |s, name| {
                            s.child(
                                div()
                                    .id(("delete-layout", index))
                                    .px_2()
                                    .child("Delete")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, w, cx| {
                                            cx.stop_propagation();
                                            this.action(Action::DeleteLayout(name.clone()), w, cx);
                                        }),
                                    ),
                            )
                        })
                        .on_click(cx.listener(move |this, _, w, cx| {
                            this.modal = None;
                            this.action(action.clone(), w, cx);
                        })),
                );
            }
        }
        if matches!(modal, Modal::Settings) {
            rows = rows.child(
                div()
                    .flex()
                    .gap_3()
                    .py_2()
                    .child(
                        div()
                            .id("reset-settings")
                            .child("Reset to defaults")
                            .on_click(cx.listener(|this, _, _, cx| {
                                let favorites =
                                    std::mem::take(&mut this.core.cfg.favorite_commands);
                                this.core.cfg = crate::config::Config::default();
                                this.core.cfg.favorite_commands = favorites;
                                this.core.native_config_changed();
                                this.tick(cx);
                                cx.notify();
                            })),
                    )
                    .child(
                        div()
                            .id("open-config")
                            .child("Open config folder")
                            .on_click(cx.listener(|this, _, w, cx| {
                                let path = crate::config::config_dir();
                                if let Err(error) = std::fs::create_dir_all(&path) {
                                    this.action(Action::Toast(error.to_string()), w, cx);
                                } else {
                                    this.action(
                                        Action::Open {
                                            path,
                                            dest: Destination::CurrentTab,
                                        },
                                        w,
                                        cx,
                                    );
                                    this.modal = None;
                                }
                            })),
                    ),
            );
            rows =
                rows.child(div().mt_4().child(
                    "Keyboard shortcuts · click to edit; separate alternatives with commas",
                ));
            for (index, command) in CommandId::ALL
                .iter()
                .copied()
                .enumerate()
                .filter(|(_, c)| c.label().to_lowercase().contains(&query))
            {
                let keys = self.core.cfg.keymap.keys_for(command).join(", ");
                let conflicts: Vec<_> = self
                    .core
                    .cfg
                    .keymap
                    .conflicts(command)
                    .into_iter()
                    .map(|(_, other)| other.label())
                    .collect();
                let keys = if conflicts.is_empty() {
                    keys
                } else {
                    format!("{keys} · also {}", conflicts.join(", "))
                };
                rows = rows.child(
                    div()
                        .id(("binding", index))
                        .py_2()
                        .flex()
                        .justify_between()
                        .child(command.label())
                        .child(keys)
                        .when(self.core.cfg.keymap.overrides.contains_key(&command), |s| {
                            s.child(
                                div()
                                    .id(("reset-binding", index))
                                    .px_2()
                                    .child("Reset")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            this.core.cfg.keymap.overrides.remove(&command);
                                            this.core.native_config_changed();
                                            this.tick(cx);
                                            cx.notify();
                                        }),
                                    ),
                            )
                        })
                        .on_click(cx.listener(move |this, _, w, cx| {
                            let keys = this.core.cfg.keymap.keys_for(command).join(", ");
                            this.modal = Some(Modal::KeyBinding(command));
                            this.input.update(cx, |s, cx| {
                                s.set_value(keys, w, cx);
                                s.focus(w, cx);
                            });
                            cx.notify();
                        })),
                );
            }
        }
        if matches!(modal, Modal::Favorites) {
            for (index, command) in CommandId::ALL
                .iter()
                .copied()
                .enumerate()
                .filter(|(_, c)| c.label().to_lowercase().contains(&query))
            {
                rows = rows.child(
                    div()
                        .id(index)
                        .py_2()
                        .child(format!(
                            "{} {}",
                            if self.core.cfg.favorite_commands.contains(&command) {
                                "☑"
                            } else {
                                "☐"
                            },
                            command.label()
                        ))
                        .on_click(cx.listener(move |this, _, _, cx| {
                            let favorites = &mut this.core.cfg.favorite_commands;
                            if favorites.contains(&command) {
                                favorites.retain(|c| *c != command);
                            } else {
                                favorites.push(command);
                            }
                            this.core.native_config_changed();
                            cx.notify();
                        })),
                );
            }
        }
        let mut buttons = div().flex().justify_end().gap_2();
        if let Modal::Dialog(Dialog::Run { file, .. }) = modal {
            let action = dialogs::open_instead(file);
            buttons = buttons.child(
                div()
                    .id("open-instead")
                    .px_4()
                    .py_2()
                    .child(dialogs::open_label(file))
                    .on_click(cx.listener(move |this, event: &ClickEvent, w, cx| {
                        if event.click_count() < 2 {
                            this.modal = None;
                            this.action(action.clone(), w, cx);
                        }
                    })),
            );
        }
        content = content.child(rows).child(
            buttons.child(
                div()
                    .id("submit")
                    .px_4()
                    .py_2()
                    .rounded_md()
                    .bg(color(self.core.theme.selection))
                    .child(match modal {
                        Modal::Settings => "Done",
                        Modal::Dialog(Dialog::Run { .. }) => "Run",
                        _ => "Continue",
                    })
                    .on_click(cx.listener(|this, event: &ClickEvent, w, cx| {
                        // the second half of a double click would answer the next question
                        if event.click_count() < 2 {
                            this.submit(w, cx);
                        }
                    })),
            ),
        );
        div()
            .absolute()
            .inset_0()
            .flex()
            .items_center()
            .justify_center()
            .bg(rgba(0x00000088))
            .child(content)
            .into_any_element()
    }
}
