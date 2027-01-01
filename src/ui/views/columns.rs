//! Finder-style directory columns. The focused directory remains the normal tab listing,
//! so commands, selection, clipboard and the inspector keep their existing semantics.
use super::*;
use crate::{config::Config, fs::dirload::DirService, workspace::BrowserColumn};

pub fn prepare(
    tab: &mut Tab,
    cfg: &Config,
    dirs: &DirService,
    changed: bool,
    arrangements: &crate::fs::arrangements::Arrangements,
) {
    if !tab.columns_active() {
        return;
    }
    if changed || tab.column_current.is_none() {
        if tab.prefs.sort.key == crate::model::SortKey::Manual {
            let enabled = crate::fs::arrangements::unavailable(tab).is_none();
            for column in &mut tab.column_ancestors {
                let ranks = if enabled && column.entries.len() <= crate::fs::arrangements::MAX_ITEMS
                {
                    arrangements.ranks(&column.path)
                } else {
                    Default::default()
                };
                let rank = |e: &Entry| {
                    e.path
                        .file_name()
                        .and_then(|n| ranks.get(Path::new(n)))
                        .copied()
                        .unwrap_or(usize::MAX)
                };
                Arc::make_mut(&mut column.entries).sort_by(|a, b| {
                    rank(a)
                        .cmp(&rank(b))
                        .then_with(|| crate::query::natural_cmp(&a.name, &b.name))
                        .then_with(|| a.path.cmp(&b.path))
                });
            }
        }
        if !tab.listing_before {
            tab.column_current = Some(BrowserColumn::from_tab(tab, &tab.visible));
        } else if tab.column_current.is_none() {
            // (the tab still has the items of the folder before, which are in the column beside it)
            let mut new = Tab::new(tab.location.clone(), tab.prefs.clone());
            new.listing.state = ScanState::Loading;
            tab.column_current = Some(BrowserColumn::from_tab(&new, &new.visible));
        }
    }
    let next = tab
        .cursor_entry()
        .filter(|entry| entry.is_dir())
        .map(|entry| entry.path.clone());
    let different = tab.column_preview.as_ref().map(|column| &column.path) != next.as_ref();
    if different {
        tab.tree_expanded.clear();
        tab.tree_children.clear();
        tab.column_preview = None;
        if let Some(path) = &next {
            tab.tree_expanded.insert(path.clone());
            tab.tree_children.insert(
                path.clone(),
                crate::model::Listing {
                    state: ScanState::Loading,
                    ..Default::default()
                },
            );
            dirs.load_children(tab.id, tab.generation, path.clone(), cfg.show_hidden);
        }
    }
    if (different || changed)
        && let Some(path) = next
        && let Some(listing) = tab.tree_children.get(&path)
    {
        let mut child = Tab::new(path.clone(), tab.prefs.clone());
        child.listing = listing.clone();
        if tab.prefs.sort.key == crate::model::SortKey::Manual {
            child.query.text.clone_from(&tab.query.text);
        }
        child.query.show_files = tab.query.show_files;
        child.query.show_folders = tab.query.show_folders;
        child.query.types = tab.query.types.clone();
        let visible = crate::query::compute_visible(&child, cfg, &|p| dirs.stats(p), arrangements);
        tab.column_preview = Some(BrowserColumn::from_tab(&child, &visible));
    }
}

pub fn frames(tab: &Tab) -> Vec<BrowserColumn> {
    tab.column_ancestors
        .iter()
        .chain(tab.column_current.iter())
        .chain(tab.column_preview.iter())
        .cloned()
        .collect()
}

pub fn show_with(ui: &mut Ui, tab: &mut Tab, sh: &mut Shared, env: &ViewEnv) {
    let columns = frames(tab);
    let active = tab.column_ancestors.len();
    let row_h = env.row_h;
    let height = ui.available_height();
    // The rows have gaps between them.
    let step = row_h + ui.spacing().item_spacing.y;
    let bar = ui.spacing().scroll.allocated_width();
    let page = ((height - 30. - bar) / step).max(1.) as usize;
    if keyboard_allowed(ui, tab, env.focused) {
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowLeft)) {
            sh.run(CommandId::GoUp);
        }
        if ui.input_mut(|i| i.consume_key(Modifiers::NONE, Key::ArrowRight))
            && tab.cursor_entry().is_some_and(|e| e.is_dir())
        {
            sh.run(CommandId::OpenItem);
        }
    }
    if let Some(column) = columns.get(active) {
        let items = column.entries.iter().collect::<Vec<_>>();
        keyboard(ui, tab, &items, env.focused, &|pos, nav| {
            step_linear(pos, items.len(), nav, page)
        });
    }
    egui::ScrollArea::horizontal()
        .id_salt(("finder-columns", tab.id))
        .auto_shrink([false, false])
        .stick_to_right(true)
        .show(ui, |ui| {
            // (above the scroll bar)
            let height = ui.available_height();
            ui.horizontal_top(|ui| {
                ui.spacing_mut().item_spacing.x = 1.;
                for (index, column) in columns.iter().enumerate() {
                    ui.allocate_ui_with_layout(
                        vec2(260., height),
                        egui::Layout::top_down(Align::Min),
                        |ui| {
                            ui.set_width(260.);
                            file_labels::column_heading(ui, &column.path, sh.cfg);
                            ui.separator();
                            let items = column.entries.iter().collect::<Vec<_>>();
                            match &column.source.listing.state {
                                ScanState::Error(error) => {
                                    let error = crate::ui::dialogs::no_lone_word_in(
                                        ui,
                                        error,
                                        egui::TextStyle::Body,
                                    );
                                    ui.colored_label(sh.theme.error, error);
                                }
                                ScanState::Loading | ScanState::Idle => {
                                    ui.weak("Loading…");
                                }
                                _ if items.is_empty() => {
                                    ui.weak("Empty folder");
                                }
                                _ => {}
                            }
                            let mut scroll = egui::ScrollArea::vertical();
                            let view = vec2(258., height - 35.);
                            if index == active
                                && (tab.scroll_to_cursor || tab.reveal)
                                && let Some(row) = cursor_pos(tab, &items)
                                && let top = row as f32 * step
                                && let size = vec2(258., row_h)
                                && let place = Rect::from_min_size(egui::pos2(0., top), size)
                                && wants_scroll(tab, place, view)
                            {
                                scroll = scroll.vertical_scroll_offset((top - view.y / 2.).max(0.));
                            }
                            let last_row = items.len().saturating_sub(1) as f32 * step;
                            let (files, scroll) = FileArea::new(ui, scroll, view.y, last_row, 1);
                            let area = scroll
                                .id_salt(("finder-column", tab.id, &column.path))
                                .auto_shrink([false, false])
                                .show_rows(ui, row_h, items.len(), |ui, range| {
                                    // (beside the scroll bar)
                                    let width = ui.available_width().min(258.);
                                    if index == active {
                                        // (`ui` has only the rows in view)
                                        let above = range.start as f32 * step;
                                        let min = ui.max_rect().min - vec2(0., above);
                                        let gap = ui.spacing().item_spacing.y;
                                        let all = vec2(width, items.len() as f32 * step - gap);
                                        files.jump(ui, tab, Rect::from_min_size(min, all));
                                    }
                                    for k in range {
                                        let entry = items[k];
                                        let size = vec2(width, row_h);
                                        let (rect, _) =
                                            ui.allocate_exact_size(size, Sense::hover());
                                        let response = ui.interact(
                                            rect,
                                            Id::new(("row", tab.id, &entry.path)),
                                            Sense::click_and_drag(),
                                        );
                                        if index == active {
                                            let outcome = item_interact(
                                                ui, sh, tab, env, &items, k, &response, rect,
                                                rect.min,
                                            );
                                            if outcome.drop_ok {
                                                drop_logic(
                                                    ui,
                                                    sh,
                                                    tab,
                                                    env,
                                                    rect,
                                                    Some(&entry.path),
                                                );
                                            }
                                            if tab.scroll_to_cursor
                                                && tab.cursor.as_ref() == Some(&entry.path)
                                            {
                                                ui.scroll_to_rect(rect, Some(Align::Center));
                                                tab.scroll_to_cursor = false;
                                            }
                                        } else {
                                            ui.ctx().accesskit_node_builder(response.id, |node| {
                                                say_file(node, sh, tab, entry);
                                            });
                                            if response.clicked() {
                                                sh.act(Action::SelectColumnItem {
                                                    tab: tab.id,
                                                    dir: column.path.clone(),
                                                    path: entry.path.clone(),
                                                });
                                                // (it can be drawn like this again before the second one)
                                                open_on_double_click(ui, sh, tab, entry, &response);
                                            }
                                        }
                                        let selected = if index == active {
                                            tab.selection.contains(&entry.path)
                                                || tab.cursor.as_ref() == Some(&entry.path)
                                        } else {
                                            columns
                                                .get(index + 1)
                                                .is_some_and(|next| next.path == entry.path)
                                        };
                                        let p = &paint_item(
                                            ui,
                                            tab,
                                            entry,
                                            (rect, sh.theme.round(4.0)),
                                            Look {
                                                selected,
                                                hovered: response.hovered(),
                                                ..Default::default()
                                            },
                                            true,
                                            sh.theme,
                                        );
                                        let icon = Rect::from_center_size(
                                            egui::pos2(rect.left() + 15., rect.center().y),
                                            vec2(20., 20.),
                                        );
                                        crate::ui::icons::paint_entry_icon(p, icon, entry, sh, 20.);
                                        let star = sh.star(&entry.path);
                                        let text_rect = Rect::from_min_max(
                                            egui::pos2(rect.left() + 30., rect.top()),
                                            egui::pos2(rect.right() - 20., rect.bottom()),
                                        );
                                        if index == active
                                            && tab
                                                .rename
                                                .as_ref()
                                                .is_some_and(|r| r.path == entry.path)
                                        {
                                            rename_editor(ui, sh, tab, text_rect, &env.font);
                                        } else {
                                            let text_w =
                                                text_rect.width() - star_room(star, &env.font);
                                            let galley = p.layout_job(env.name_job(
                                                env.label(
                                                    entry,
                                                    &response,
                                                    rect,
                                                    Space {
                                                        font: &env.font,
                                                        width: text_w,
                                                        rows: 1,
                                                    },
                                                    Some(&column.path),
                                                ),
                                                sh.theme.text,
                                                sh.theme.accent,
                                                &env.font,
                                                text_w,
                                                1,
                                                Align::LEFT,
                                            ));
                                            let end = egui::pos2(
                                                text_rect.left() + galley.size().x,
                                                rect.center().y,
                                            );
                                            let theme = sh.theme;
                                            // (names have the same color there)
                                            let chosen = selected.then_some(theme.text);
                                            paint_row_star(p, star, end, &env.font, chosen, theme);
                                            p.galley(
                                                egui::pos2(
                                                    text_rect.left(),
                                                    rect.center().y - galley.size().y / 2.,
                                                ),
                                                galley,
                                                sh.theme.text,
                                            );
                                        }
                                        if entry.is_dir() {
                                            p.text(
                                                egui::pos2(rect.right() - 12., rect.center().y),
                                                egui::Align2::CENTER_CENTER,
                                                egui_phosphor::regular::CARET_RIGHT,
                                                env.font.clone(),
                                                sh.theme.text_dim,
                                            );
                                        }
                                    }
                                });
                            if index == active {
                                files.note(tab, &area);
                                rename_housekeeping(ui, sh, tab, &items);
                            }
                        },
                    );
                }
            });
        });
}

#[cfg(test)]
mod tests {
    use super::{BrowserColumn, Tab};
    use crate::model::{ViewMode, ViewPrefs};
    use std::path::Path;
    #[test]
    fn column_chain_descends_rewinds_and_resets_on_jump() {
        let mut tab = Tab::new(
            "/root".into(),
            ViewPrefs {
                mode: ViewMode::Columns,
                ..Default::default()
            },
        );
        tab.column_current = Some(BrowserColumn::from_tab(&tab, &tab.visible));
        tab.column_navigate(Path::new("/root/child"));
        assert_eq!(tab.column_ancestors.len(), 1);
        tab.location = "/root/child".into();
        tab.column_navigate(Path::new("/root"));
        assert!(tab.column_ancestors.is_empty());
        tab.location = "/root".into();
        tab.column_current = Some(BrowserColumn::from_tab(&tab, &tab.visible));
        tab.column_navigate(Path::new("/elsewhere"));
        assert!(tab.column_ancestors.is_empty());
        assert!(tab.column_current.is_none());
    }
    #[test]
    fn columns_and_diagnostics_have_backwards_compatible_config() {
        let cfg: crate::config::Config = serde_json::from_str("{}").unwrap();
        assert!(!cfg.show_diagnostics);
        let mode: ViewMode = serde_json::from_str("\"Columns\"").unwrap();
        assert_eq!(mode, ViewMode::Columns);
    }
}
