use super::*;
use gpui_component::menu::PopupMenuItem;
impl Filespace {
    pub(super) fn sidebar(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut side = div()
            .id("sidebar")
            .when(self.window_rounded, |s| s.rounded_bl(px(12.)))
            .w(px(self.core.cfg.sidebar_width))
            .h_full()
            .flex_shrink_0()
            .p_2()
            .bg(color(self.core.theme.surface))
            .overflow_y_scroll();
        for (heading, items) in [
            ("PLACES", self.core.places.clone()),
            (
                "BOOKMARKS",
                self.core
                    .user
                    .bookmarks
                    .iter()
                    .map(|b| {
                        (
                            b.label.clone().unwrap_or_else(|| {
                                b.path
                                    .file_name()
                                    .unwrap_or_default()
                                    .to_string_lossy()
                                    .into_owned()
                            }),
                            b.path.clone(),
                        )
                    })
                    .collect(),
            ),
            (
                "DRIVES",
                self.core
                    .mounts_cache
                    .iter()
                    .map(|m| (m.label.clone(), m.mount_point.clone()))
                    .collect(),
            ),
            (
                "RECENT",
                self.core
                    .user
                    .recents
                    .iter()
                    .take(12)
                    .map(|p| {
                        (
                            p.file_name()
                                .unwrap_or_default()
                                .to_string_lossy()
                                .into_owned(),
                            p.clone(),
                        )
                    })
                    .collect(),
            ),
        ] {
            if heading == "RECENT"
                && !(self.core.cfg.track_recents && self.core.cfg.show_recent_locations)
            {
                continue;
            }
            side = side.child(
                div()
                    .id(heading)
                    .pt_5()
                    .pb_2()
                    .px_2()
                    .text_color(color(self.core.theme.text_dim))
                    .text_size(px(11.))
                    .child(heading)
                    .on_drop(cx.listener(move |this, files: &FileDrag, w, cx| {
                        if heading == "BOOKMARKS" {
                            for path in &files.0 {
                                this.action(Action::AddBookmark(path.clone()), w, cx);
                            }
                        }
                    })),
            );
            if heading == "BOOKMARKS" && items.is_empty() {
                side = side.child(
                    div()
                        .id("bookmark-drop")
                        .py_3()
                        .text_size(px(12.))
                        .text_color(color(self.core.theme.text_dim))
                        .child("Drag folders here")
                        .on_drop(cx.listener(|this, files: &FileDrag, w, cx| {
                            for path in &files.0 {
                                this.action(Action::AddBookmark(path.clone()), w, cx);
                            }
                        })),
                );
            }
            for (index, (label, path)) in items.into_iter().enumerate() {
                let selected = self.core.ws.tab().location == path;
                let hover = color(self.core.theme.hover);
                let trash = crate::fs::trash::is_trash_dir(&path);
                let drop_path = path.clone();
                let menu_path = path.clone();
                use egui_phosphor::regular as ph;
                let glyph = match heading {
                    "BOOKMARKS" => ph::BOOKMARK_SIMPLE,
                    "RECENT" => ph::CLOCK_COUNTER_CLOCKWISE,
                    "DRIVES" => self
                        .core
                        .mounts_cache
                        .iter()
                        .find(|m| m.mount_point == path)
                        .map(|m| {
                            if m.removable {
                                ph::USB
                            } else if m.mount_point == std::path::Path::new("/") {
                                ph::HARD_DRIVES
                            } else {
                                ph::HARD_DRIVE
                            }
                        })
                        .unwrap_or(ph::HARD_DRIVE),
                    _ if trash => ph::TRASH,
                    _ => crate::ui::sidebar::place_icon(&label, &path),
                };
                let names: &[&str] = match heading {
                    "BOOKMARKS" => crate::ui::sidebar::bookmark_sys_icon(&self.core.places, &path),
                    "RECENT" => &["document-open-recent-symbolic"],
                    "DRIVES" => self
                        .core
                        .mounts_cache
                        .iter()
                        .find(|m| m.mount_point == path)
                        .map(|m| {
                            if m.removable {
                                &["drive-removable-media-symbolic"][..]
                            } else if crate::ui::sysicons::is_network_fs(&m.fs_type) {
                                &["folder-remote-symbolic"][..]
                            } else {
                                &["drive-harddisk-symbolic"][..]
                            }
                        })
                        .unwrap_or(&["drive-harddisk-symbolic"]),
                    _ if trash => &["user-trash-symbolic"],
                    _ => crate::ui::sidebar::place_sys_icon(&label, &path),
                };
                let sys = self.core.assets.icons.named_icon(names, 18. * self.scale);
                let mut icon = div()
                    .size(px(18.))
                    .flex_shrink_0()
                    .font_family("Phosphor")
                    .text_size(px(18.));
                let tint = if selected {
                    self.core.theme.selection_text
                } else {
                    self.core.theme.text
                };
                if let Some(image) = sys.and_then(|ic| self.sidebar_image(&ic, tint)) {
                    icon = icon.child(img(image).size_full().object_fit(ObjectFit::Contain));
                } else {
                    icon = icon.child(glyph);
                }

                let mut row = div()
                    .id((heading, index))
                    .min_h(px(34.))
                    .px_2()
                    .py_1()
                    .flex()
                    .flex_col()
                    .rounded(px(5.))
                    .when(selected, |s| s.bg(color(self.core.theme.selection)))
                    .hover(move |s| s.bg(hover))
                    .child(
                        div()
                            .flex()
                            .items_center()
                            .gap_2()
                            .child(icon)
                            .child(div().flex_1().truncate().child(label)),
                    )
                    .on_click(cx.listener(move |this, _, w, cx| {
                        this.action(
                            Action::Navigate {
                                tab: None,
                                path: path.clone(),
                                dest: Destination::CurrentTab,
                            },
                            w,
                            cx,
                        )
                    }))
                    .on_drop(cx.listener(move |this, files: &FileDrag, w, cx| {
                        cx.stop_propagation();
                        this.drop_files(files, drop_path.clone(), w, cx);
                    }));
                if heading == "DRIVES" {
                    if let Some(mount) = self
                        .core
                        .mounts_cache
                        .iter()
                        .find(|m| m.mount_point == menu_path)
                        .cloned()
                    {
                        let fraction = mount.used_fraction();
                        row = row
                            .child(
                                div()
                                    .ml(px(26.))
                                    .mt_1()
                                    .h(px(3.))
                                    .w_full()
                                    .bg(color(self.core.theme.hover))
                                    .child(
                                        div()
                                            .h_full()
                                            .w(relative(fraction))
                                            .bg(color(self.core.theme.usage)),
                                    ),
                            )
                            .child(
                                div()
                                    .ml(px(26.))
                                    .text_size(px(10.))
                                    .text_color(color(self.core.theme.text_dim))
                                    .child(format!(
                                        "{} free of {}",
                                        crate::ui::goto::fmt_size(mount.free),
                                        crate::ui::goto::fmt_size(mount.total)
                                    )),
                            );
                        if mount.removable || !mount.device.starts_with("/dev/") {
                            row = row.child(
                                div()
                                    .id(("eject", index))
                                    .py_1()
                                    .text_size(px(11.))
                                    .child("Eject")
                                    .on_mouse_down(
                                        MouseButton::Left,
                                        cx.listener(move |this, _, _, cx| {
                                            cx.stop_propagation();
                                            let mount = mount.clone();
                                            let tx = this.background_tx.clone();
                                            let bridge = this.bridge.clone();
                                            std::thread::spawn(move || {
                                                let result = crate::fs::mounts::eject(&mount)
                                                    .map(|_| format!("Ejected {}", mount.label))
                                                    .unwrap_or_else(|e| {
                                                        format!("Eject failed: {e}")
                                                    });
                                                let _ = tx.send(result);
                                                crate::ui::wake::request(&bridge);
                                            });
                                        }),
                                    ),
                            );
                        }
                    }
                }
                let view = cx.entity().downgrade();
                side = side.child(row.context_menu(move |menu, _, _| {
                    let view = view.clone();
                    let path = menu_path.clone();
                    if heading == "BOOKMARKS" {
                        menu.item(PopupMenuItem::new("Remove bookmark").on_click(
                            move |_, w, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.action(Action::RemoveBookmark(path.clone()), w, cx)
                                });
                            },
                        ))
                    } else if trash {
                        menu.item(menus::command_item(view, CommandId::EmptyTrash))
                    } else {
                        menu.item(PopupMenuItem::new("Open in new tab").on_click(
                            move |_, w, cx| {
                                let _ = view.update(cx, |this, cx| {
                                    this.action(
                                        Action::Navigate {
                                            tab: None,
                                            path: path.clone(),
                                            dest: Destination::NewTab,
                                        },
                                        w,
                                        cx,
                                    )
                                });
                            },
                        ))
                    }
                }));
            }
        }
        side.child(div().mt_5().child(self.button(
            "preferences",
            "Preferences",
            CommandId::Options,
            cx,
        )))
        .into_any_element()
    }
}

impl Filespace {
    fn sidebar_image(
        &mut self,
        icon: &crate::ui::sysicons::SysIcon,
        tint: egui::Color32,
    ) -> Option<Arc<RenderImage>> {
        let image = self.images.get(&icon.tex.id())?.clone();
        if !icon.symbolic {
            return Some(image);
        }
        let key = (icon.tex.id(), tint);
        if let Some(image) = self.tinted_icons.get(&key) {
            return Some(image.clone());
        }
        let mut bytes = image.as_bytes(0)?.to_vec();
        let [r, g, b, a] = tint.to_array();
        for pixel in bytes.chunks_exact_mut(4) {
            for (channel, value) in pixel.iter_mut().zip([b, g, r, a]) {
                *channel = (*channel as u16 * value as u16 / 255) as u8;
            }
        }
        let size = image.size(0);
        let buffer = image::RgbaImage::from_raw(size.width.0 as u32, size.height.0 as u32, bytes)?;
        let result = Arc::new(RenderImage::new(vec![image::Frame::new(buffer)]));
        self.tinted_icons.insert(key, result.clone());
        Some(result)
    }
}
