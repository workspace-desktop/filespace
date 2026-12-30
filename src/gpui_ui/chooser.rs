use super::dialogs::Modal;
use super::*;
use crate::ui::dialogs::Dialog;
impl Filespace {
    pub(super) fn chooser(&self, modal: &Modal, query: &str) -> Option<Vec<(String, Action)>> {
        let mut rows = Vec::new();
        match modal {
            Modal::Palette => {
                return Some(
                    crate::ui::palette::native_commands(query, &self.core.cfg, &self.bridge)
                        .into_iter()
                        .map(|id| {
                            (
                                format!("{} · {}", id.category(), id.label()),
                                Action::Run(id),
                            )
                        })
                        .collect(),
                );
            }
            Modal::GoTo => {
                return Some(
                    self.go_items
                        .iter()
                        .map(|item| {
                            (
                                item.label.clone(),
                                Action::Open {
                                    path: item.path.clone(),
                                    dest: Destination::CurrentTab,
                                },
                            )
                        })
                        .collect(),
                );
            }
            Modal::Dialog(Dialog::OpenWith {
                paths, show_all, ..
            }) => {
                if let Some((recommended, all)) = &self.app_choices {
                    for app in if *show_all { all } else { recommended } {
                        rows.push((
                            app.name.clone(),
                            Action::OpenWithApp {
                                paths: paths.clone(),
                                desktop_id: app.id.clone(),
                            },
                        ));
                    }
                }
            }
            Modal::Dialog(Dialog::SearchTabs { .. }) => {
                for panel in &self.core.ws.panels {
                    for (index, tab) in panel.tabs.iter().enumerate() {
                        rows.push((
                            tab.location.to_string_lossy().into_owned(),
                            Action::ActivateTab {
                                panel: panel.id,
                                index,
                            },
                        ));
                    }
                }
                for tab in self.core.ws.closed_tabs.iter().rev() {
                    rows.push((
                        format!("{} (closed)", tab.location.display()),
                        Action::Navigate {
                            tab: None,
                            path: tab.location.clone(),
                            dest: Destination::NewTab,
                        },
                    ));
                }
            }
            Modal::Dialog(Dialog::Layouts { .. }) => {
                for name in self.core.user.layouts.keys() {
                    rows.push((name.clone(), Action::LoadLayout(name.clone())));
                }
            }
            Modal::Dialog(Dialog::NewDocument { dir }) => {
                for (name, path) in crate::ui::dialogs::flatten_templates(&self.core.templates) {
                    rows.push((
                        name,
                        Action::CreateFromTemplate {
                            template: path,
                            dir: dir.clone(),
                        },
                    ));
                }
            }
            _ => return None,
        }
        let mut fuzzy = crate::fs::search::Fuzzy::default();
        Some(
            rows.into_iter()
                .filter(|(label, _)| query.is_empty() || fuzzy.score(query, label).is_some())
                .collect(),
        )
    }
}
