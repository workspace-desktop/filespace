use super::*;
use crate::ui::dialogs::PropItem;
#[derive(Default)]
pub(super) struct Properties {
    items: Vec<PropItem>,
    pending: Option<Arc<std::sync::Mutex<Option<Vec<PropItem>>>>>,
    changes: Arc<std::sync::Mutex<Vec<(usize, Result<u32, String>)>>>,
    error: Option<String>,
}
impl Properties {
    pub fn load(paths: Vec<PathBuf>, bridge: egui::Context) -> Self {
        let pending = Arc::new(std::sync::Mutex::new(None));
        let output = pending.clone();
        std::thread::spawn(move || {
            let items = crate::ui::dialogs::load_prop_items(&paths);
            *output.lock().unwrap() = Some(items);
            crate::ui::wake::request(&bridge);
        });
        Self {
            pending: Some(pending),
            ..Default::default()
        }
    }
    pub fn poll(&mut self) {
        if let Some(pending) = &self.pending {
            if let Some(items) = pending.lock().unwrap().take() {
                self.items = items;
            }
        }
        for (index, result) in self.changes.lock().unwrap().drain(..) {
            match result {
                Ok(mode) => {
                    if let Some(entry) = self.items.get_mut(index).and_then(|i| i.entry.as_mut()) {
                        entry.mode = mode;
                    }
                    self.error = None;
                }
                Err(error) => self.error = Some(error),
            }
        }
    }
}
impl Filespace {
    pub(super) fn properties_dialog(&mut self, cx: &mut Context<Self>) -> AnyElement {
        let mut rows = div()
            .id("properties-scroll")
            .overflow_y_scroll()
            .max_h(px(500.))
            .flex()
            .flex_col()
            .gap_3();
        if let Some(error) = &self.properties.error {
            rows = rows.child(
                div()
                    .text_color(color(self.core.theme.error))
                    .child(error.clone()),
            );
        }
        if self.properties.items.is_empty() {
            rows = rows.child("Loading properties…");
        }
        for (index, item) in self.properties.items.iter().enumerate() {
            let mut row = div()
                .flex()
                .flex_col()
                .gap_2()
                .child(item.path.to_string_lossy().into_owned());
            if let Some(error) = &item.error {
                row = row.child(error.clone());
            }
            if let Some(entry) = &item.entry {
                let mut lines = vec![
                    format!("Type: {}", item.mime),
                    format!("Owner: {} · Group: {}", item.owner, item.group),
                    format!(
                        "Modified: {}",
                        crate::ui::dialogs::fmt_time(entry.modified, &self.core.cfg.date_format)
                    ),
                    format!(
                        "Created: {}",
                        crate::ui::dialogs::fmt_time(entry.created, &self.core.cfg.date_format)
                    ),
                    format!(
                        "Accessed: {}",
                        crate::ui::dialogs::fmt_time(entry.accessed, &self.core.cfg.date_format)
                    ),
                ];
                if let Some(target) = &entry.link_target {
                    lines.push(format!("Link target: {}", target.display()));
                }
                if entry.is_dir() {
                    self.core.dirs.request_stats(&entry.path);
                }
                let stats = self.core.dirs.stats(&entry.path);
                lines.push(if entry.is_dir() {
                    stats
                        .map(|s| {
                            format!(
                                "{} · {} files · {} folders{}",
                                crate::ui::goto::fmt_size(s.bytes),
                                s.files,
                                s.dirs,
                                if s.done { "" } else { " (counting…)" }
                            )
                        })
                        .unwrap_or_else(|| "Folder size: calculating…".into())
                } else {
                    format!(
                        "Size: {} ({} bytes)",
                        crate::ui::goto::fmt_size(entry.size.unwrap_or(0)),
                        entry.size.unwrap_or(0)
                    )
                });
                for line in lines {
                    row = row.child(div().text_size(px(12.)).child(line));
                }
                for (label, shift) in [("Owner", 6), ("Group", 3), ("Others", 0)] {
                    let mut permissions = div()
                        .flex()
                        .items_center()
                        .gap_3()
                        .child(div().w(px(65.)).child(label));
                    for (name, mask) in [("Read", 4), ("Write", 2), ("Execute", 1)] {
                        let bit = mask << shift;
                        let on = entry.mode & bit != 0;
                        let path = entry.path.clone();
                        let identity = entry.dev_ino;
                        permissions = permissions.child(
                            div()
                                .id(SharedString::from(format!("permission-{index}-{bit}")))
                                .py_1()
                                .child(format!("{} {name}", if on { "☑" } else { "☐" }))
                                .on_click(cx.listener(move |this, _, _, cx| {
                                    let path = path.clone();
                                    let bridge = this.bridge.clone();
                                    let changes = this.properties.changes.clone();
                                    std::thread::spawn(move || {
                                        use std::os::unix::fs::{MetadataExt, PermissionsExt};
                                        let result = (|| -> std::io::Result<u32> {
                                            use std::os::unix::fs::OpenOptionsExt;
                                            let file = std::fs::OpenOptions::new()
                                                .read(true)
                                                .custom_flags(libc::O_NOFOLLOW | libc::O_NONBLOCK)
                                                .open(&path)?;
                                            let meta = file.metadata()?;
                                            if (!meta.is_dir() && !meta.is_file())
                                                || (meta.dev(), meta.ino()) != identity
                                            {
                                                return Err(std::io::Error::other(
                                                    "File changed; reopen Properties",
                                                ));
                                            }
                                            let mode = if on {
                                                meta.mode() & !bit
                                            } else {
                                                meta.mode() | bit
                                            };
                                            file.set_permissions(std::fs::Permissions::from_mode(
                                                mode,
                                            ))?;
                                            Ok(mode)
                                        })()
                                        .map_err(|e| format!("{}: {e}", path.display()));
                                        changes.lock().unwrap().push((index, result));
                                        crate::ui::wake::request(&bridge);
                                    });
                                    cx.notify();
                                })),
                        );
                    }
                    row = row.child(permissions);
                }
            }
            rows = rows.child(row);
        }
        let content = div()
            .w(px(680.))
            .p_5()
            .rounded_lg()
            .bg(color(self.core.theme.popup))
            .flex()
            .flex_col()
            .gap_3()
            .child(div().text_size(px(18.)).child("Properties"))
            .child(rows)
            .child(
                div()
                    .id("close-properties")
                    .px_4()
                    .py_2()
                    .bg(color(self.core.theme.hover))
                    .rounded_md()
                    .child("Close")
                    .on_click(cx.listener(|this, _, w, cx| {
                        this.modal = None;
                        this.focus.focus(w);
                        cx.notify();
                    })),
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
