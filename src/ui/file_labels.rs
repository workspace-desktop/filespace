//! Per-tab listing index and the pixel fitting used by the egui file views.
use super::name_elision::{self, Cuts, Name, Prefixes, stem_end};
use crate::config::{Config, LongNames};
use crate::model::Entry;
use crate::ui::tips::{Tip, one_line};
use crate::workspace::{BrowserColumn, Tab};
use egui::accesskit::{Node, Role};
use egui::text::{LayoutJob, TextWrapping};
use egui::{Color32, Context, FontId, Id};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};

fn entry_name(e: &Entry) -> Name<'_> {
    Name {
        text: &e.name,
        stem: if e.is_dir() {
            e.name.len()
        } else {
            stem_end(&e.name)
        },
    }
}

#[derive(Debug, Default)]
pub(crate) enum Groups {
    #[default]
    None,
    Flat(Prefixes),
    Tree(HashMap<PathBuf, Prefixes>),
    Columns(HashMap<PathBuf, Prefixes>),
}

// Keep the entry storage alive while a large listing is indexed off the UI thread.
// Only the flat view's filtered indices need copying.
enum Snapshot {
    Flat(Arc<Vec<Entry>>, Vec<usize>),
    Tree(Arc<Vec<(usize, Entry)>>),
    Columns(Vec<BrowserColumn>),
}

impl Snapshot {
    fn from_tab(tab: &Tab) -> Self {
        if tab.columns_active() {
            Self::Columns(super::views::columns::frames(tab))
        } else if tab.tree_active() {
            Self::Tree(tab.tree_rows.clone())
        } else {
            Self::Flat(tab.listing.entries.clone(), tab.visible.order.clone())
        }
    }

    fn len(&self) -> usize {
        match self {
            Self::Columns(columns) => columns.iter().map(|c| c.entries.len()).sum(),
            Self::Tree(rows) => rows.len(),
            Self::Flat(_, order) => order.len(),
        }
    }

    fn index(&self, n: usize, minimum: usize) -> Groups {
        let index = |names| name_elision::prefixes(names, n, minimum);
        match self {
            Self::Columns(columns) => Groups::Columns(
                columns
                    .iter()
                    .map(|c| {
                        (
                            c.path.clone(),
                            index(c.entries.iter().map(entry_name).collect()),
                        )
                    })
                    .collect(),
            ),
            Self::Tree(rows) => {
                let mut siblings: HashMap<&Path, Vec<Name<'_>>> = HashMap::new();
                for (_, entry) in rows.iter() {
                    if let Some(parent) = entry.path.parent() {
                        siblings.entry(parent).or_default().push(entry_name(entry));
                    }
                }
                Groups::Tree(
                    siblings
                        .into_iter()
                        .map(|(p, names)| (p.to_owned(), index(names)))
                        .collect(),
                )
            }
            Self::Flat(entries, order) => Groups::Flat(index(
                order
                    .iter()
                    .filter_map(|&i| entries.get(i))
                    .map(entry_name)
                    .collect(),
            )),
        }
    }
}

impl Groups {
    pub fn prefix(&self, entry: &Entry, column: Option<&Path>) -> usize {
        let group = match self {
            Self::None => None,
            Self::Flat(group) => Some(group),
            Self::Tree(groups) => entry.path.parent().and_then(|p| groups.get(p)),
            Self::Columns(groups) => column.and_then(|p| groups.get(p)),
        };
        group
            .and_then(|g| g.get(entry.name.as_str()))
            .copied()
            .unwrap_or(0)
    }
}

#[derive(Debug, Default)]
pub(crate) struct ListingCache {
    key: Option<(u64, usize, usize)>,
    preview: Option<PathBuf>,
    groups: Arc<OnceLock<Arc<Groups>>>,
}

impl ListingCache {
    pub fn for_tab(ctx: &Context, tab: &mut Tab, cfg: &Config) -> Arc<Groups> {
        if !cfg.shorten_shared_beginnings {
            return Default::default();
        }
        let key = (
            tab.visible_gen,
            cfg.shared_beginning_min_files,
            cfg.shared_beginning_min_length,
        );
        let preview = tab.column_preview.as_ref().map(|c| &c.path);
        if tab.label_cache.key != Some(key) || tab.label_cache.preview.as_ref() != preview {
            let snapshot = Snapshot::from_tab(tab);
            let groups = Arc::new(OnceLock::new());
            if snapshot.len() >= 2048 {
                let destination = Arc::downgrade(&groups);
                let ctx = ctx.clone();
                rayon::spawn(move || {
                    if destination.strong_count() > 0 {
                        let index = Arc::new(snapshot.index(key.1, key.2));
                        if let Some(slot) = destination.upgrade() {
                            let _ = slot.set(index);
                            ctx.request_repaint();
                        }
                    }
                });
            } else {
                groups.get_or_init(|| Arc::new(snapshot.index(key.1, key.2)));
            }
            tab.label_cache = Self {
                key: Some(key),
                preview: preview.cloned(),
                groups,
            };
        }
        tab.label_cache.groups.get().cloned().unwrap_or_default()
    }
}

pub(super) fn wrapping(width: f32, rows: usize) -> TextWrapping {
    TextWrapping {
        max_width: width.max(1.),
        max_rows: rows,
        break_anywhere: rows <= 1,
        overflow_character: Some('…'),
    }
}

#[derive(Default, Clone)]
struct FitCache {
    entries: HashMap<Id, Cuts>,
    font_change_pass: Option<u64>,
}

fn cache_id() -> Id {
    Id::new("filename fit cache")
}

pub(super) fn fonts_changed(ctx: &Context) {
    let pass = ctx.cumulative_pass_nr();
    ctx.data_mut(|d| {
        d.insert_temp(
            cache_id(),
            FitCache {
                font_change_pass: Some(pass),
                ..Default::default()
            },
        )
    });
}

#[derive(Clone, Copy)]
pub struct Space<'a> {
    pub font: &'a FontId,
    pub width: f32,
    pub rows: usize,
}

impl Space<'_> {
    pub(super) fn fit(
        self,
        ctx: &Context,
        name: &str,
        stem: usize,
        prefix: usize,
        mode: LongNames,
    ) -> Cuts {
        let key = Id::new((
            name,
            stem,
            prefix,
            mode,
            &self.font.family,
            self.font.size.to_bits(),
            self.width.to_bits(),
            self.rows,
            ctx.pixels_per_point().to_bits(),
        ));
        if let Some(cuts) = ctx.data_mut(|d| {
            d.get_temp_mut_or_default::<FitCache>(cache_id())
                .entries
                .get(&key)
                .copied()
        }) {
            return cuts;
        }
        let cuts = name_elision::fit(name, stem, prefix, mode, |text| {
            let mut job = LayoutJob::simple(
                text.to_owned(),
                self.font.clone(),
                Color32::WHITE,
                self.width,
            );
            job.wrap = wrapping(self.width, self.rows);
            let galley = ctx.fonts_mut(|f| f.layout_job(job));
            !galley.elided && galley.size().x <= self.width
        });
        let pass = ctx.cumulative_pass_nr();
        ctx.data_mut(|d| {
            let cache = d.get_temp_mut_or_default::<FitCache>(cache_id());
            // set_fonts takes effect next pass. Skip inserts during the transition.
            if cache.font_change_pass != Some(pass) {
                if cache.entries.len() >= 1024 {
                    cache.entries.clear();
                }
                cache.entries.insert(key, cuts);
            }
        });
        cuts
    }
}

pub(super) fn plain(
    ctx: &Context,
    name: &str,
    font: &FontId,
    width: f32,
    mode: LongNames,
    stem: usize,
) -> String {
    Space {
        font,
        width,
        rows: 1,
    }
    .fit(ctx, name, stem, 0, mode)
    .text(name)
}

/// Folder name at the top of a Finder column.
pub(super) fn column_heading(ui: &mut egui::Ui, path: &Path, cfg: &Config) {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let font = egui::TextStyle::Body.resolve(ui.style());
    let text = plain(
        ui.ctx(),
        &name,
        &font,
        ui.available_width(),
        cfg.long_names,
        name.len(),
    );
    let shortened = text != name;
    let label = egui::Label::new(egui::RichText::new(text).font(font).strong());
    let resp = match shortened {
        true => ui.add(label.truncate().show_tooltip_when_elided(false)),
        false => ui.add(one_line(label)),
    };
    resp.widget_info(|| egui::WidgetInfo::labeled(egui::WidgetType::Label, true, &name));
    if shortened && cfg.show_tooltips {
        resp.hover_text(name.as_ref());
    }
}

#[derive(Clone, Copy)]
pub(crate) struct Label<'a> {
    pub text: &'a str,
    pub full: &'a str,
    pub(super) cuts: Cuts,
}

impl<'a> Label<'a> {
    pub(super) fn new(
        ctx: &Context,
        e: &'a Entry,
        space: Space<'_>,
        prefix: usize,
        mode: LongNames,
        show_ext: bool,
    ) -> Self {
        let name = entry_name(e);
        let text = if show_ext {
            name.text
        } else {
            &name.text[..name.stem]
        };
        // Flattened results can contain a dotted directory and a file with the same name.
        let prefix = if prefix < name.stem { prefix } else { 0 };
        Self {
            text,
            full: name.text,
            cuts: space.fit(ctx, text, name.stem, prefix, mode),
        }
    }
}

impl Label<'_> {
    /// The tooltip, if the name is cut off, belongs to the part `at` of the item.
    pub(super) fn describe(&self, resp: &egui::Response, at: egui::Rect, tooltips: bool) {
        resp.widget_info(|| {
            egui::WidgetInfo::labeled(egui::WidgetType::SelectableLabel, resp.enabled(), self.full)
        });
        let say = |node: &mut Node| node.set_role(Role::ListItem);
        resp.ctx.accesskit_node_builder(resp.id, say);
        let is_there = || resp.ctx.rect_contains_pointer(resp.layer_id, at);
        if tooltips && self.cuts.changed() && resp.hovered() && is_there() {
            resp.clone().hover_text(self.full);
        }
    }

    /// Nucleo's Unicode indices count graphemes. Its ASCII fast path uses byte offsets,
    /// including when every grapheme starts with an ASCII character (e.g. decomposed é).
    pub(super) fn highlight(&self, indices: &[usize], mut emit: impl FnMut(&str, bool)) {
        use unicode_segmentation::UnicodeSegmentation;
        let byte_indices = self
            .full
            .graphemes(true)
            .all(|g| g.as_bytes()[0].is_ascii());
        let matched: Vec<_> = self
            .full
            .grapheme_indices(true)
            .enumerate()
            .filter_map(|(i, (byte, _))| {
                indices
                    .binary_search(&if byte_indices { byte } else { i })
                    .ok()
                    .map(|_| byte)
            })
            .collect();
        self.cuts.parts(self.text, |start, part| {
            let Some(start) = start else {
                emit(part, false);
                return;
            };
            let mut plain = 0;
            for (i, g) in part.grapheme_indices(true) {
                if matched.binary_search(&(start + i)).is_ok() {
                    if plain < i {
                        emit(&part[plain..i], false);
                    }
                    emit(g, true);
                    plain = i + g.len();
                }
            }
            if plain < part.len() {
                emit(&part[plain..], false);
            }
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::fs::search::Fuzzy;

    #[test]
    fn rename_filter_and_settings_invalidate_tab_index() {
        let ctx = Context::default();
        let dir = tempfile::tempdir().unwrap();
        let mut tab = Tab::new(dir.path().into(), Default::default());
        let mut cfg: Config = serde_json::from_str("{}").unwrap();
        assert!(cfg.shorten_shared_beginnings);
        assert_eq!(
            (
                cfg.long_names,
                cfg.shared_beginning_min_files,
                cfg.shared_beginning_min_length
            ),
            (LongNames::CutEnd, 3, 8)
        );
        let load = |name| {
            let path = dir.path().join(name);
            std::fs::write(&path, []).unwrap();
            Entry::from_path(&path).unwrap()
        };
        tab.listing.entries = Arc::new(
            ["Field sounds - A", "Field sounds - B", "Field sounds - C"]
                .map(load)
                .into(),
        );
        tab.visible.order = vec![0, 1, 2];
        let first = ListingCache::for_tab(&ctx, &mut tab, &cfg);
        assert!(Arc::ptr_eq(
            &first,
            &ListingCache::for_tab(&ctx, &mut tab, &cfg)
        ));
        assert_eq!(first.prefix(&tab.listing.entries[0], None), 15);
        Arc::make_mut(&mut tab.listing.entries)[0] = load("New title");
        tab.visible_gen += 1;
        assert_eq!(
            ListingCache::for_tab(&ctx, &mut tab, &cfg).prefix(&tab.listing.entries[1], None),
            0
        );
        cfg.shared_beginning_min_files = 2;
        assert_eq!(
            ListingCache::for_tab(&ctx, &mut tab, &cfg).prefix(&tab.listing.entries[1], None),
            15
        );
        tab.visible.order = vec![2];
        tab.visible_gen += 1;
        assert_eq!(
            ListingCache::for_tab(&ctx, &mut tab, &cfg).prefix(&tab.listing.entries[2], None),
            0
        );
    }

    #[test]
    fn tree_siblings_and_finder_columns_form_separate_groups() {
        let dir = tempfile::tempdir().unwrap();
        let base = tempfile::NamedTempFile::new_in(&dir).unwrap();
        let base = Entry::from_path(base.path()).unwrap();
        let make = |parent: &str, suffix: &str| {
            let name = format!("Common beginning - {suffix}");
            Entry {
                path: dir.path().join(parent).join(&name),
                name,
                ..base.clone()
            }
        };
        let left = vec![
            make("left", "Oak"),
            make("left", "Ash"),
            make("left", "Elm"),
        ];
        let right = vec![make("right", "Oak")];
        let tree = Snapshot::Tree(Arc::new(
            left.iter().chain(&right).map(|e| (1, e.clone())).collect(),
        ))
        .index(3, 8);
        assert!(tree.prefix(&left[0], None) > 0);
        assert_eq!(tree.prefix(&right[0], None), 0);
        let columns = [left, right].map(|entries| {
            let mut tab = Tab::new(entries[0].path.parent().unwrap().into(), Default::default());
            tab.visible.order = (0..entries.len()).collect();
            tab.listing.entries = Arc::new(entries);
            tab.listing.state = crate::model::ScanState::Done;
            BrowserColumn::from_tab(&tab, &tab.visible)
        });
        let index = Snapshot::Columns(columns.to_vec()).index(3, 8);
        for (i, column) in columns.iter().enumerate() {
            assert_eq!(
                index.prefix(&column.entries[0], Some(&column.path)) > 0,
                i == 0
            );
        }
    }

    #[test]
    fn fit_cache_responds_to_width_and_accesskit_reads_the_original() {
        let ctx = Context::default();
        ctx.enable_accesskit();
        let full = "Amiga music - Amber Causeway (lantern room take).mp3";
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join(full);
        std::fs::write(&path, []).unwrap();
        let entry = Entry::from_path(&path).unwrap();
        let mut output = ctx.run_ui(Default::default(), |ui| {
            let font = FontId::proportional(14.);
            for (width, shortened) in [(118., true), (600., false), (118., true)] {
                let space = Space {
                    font: &font,
                    width,
                    rows: 1,
                };
                let label = Label::new(&ctx, &entry, space, 14, LongNames::CutEnd, true);
                let text = label.cuts.text(label.text);
                assert_eq!(label.cuts.changed(), shortened, "{text}");
                assert!(text.contains("Ambe") && text.ends_with(".mp3"), "{text}");
                let (_, resp) =
                    ui.allocate_exact_size(egui::vec2(width, 20.), egui::Sense::click());
                label.describe(&resp, resp.rect, true);
            }
        });
        output.textures_delta.clear();
        let tree = output.platform_output.accesskit_update.unwrap();
        assert_eq!(
            tree.nodes
                .iter()
                .filter(|(_, n)| n.label() == Some(full))
                .count(),
            3
        );
    }

    #[test]
    fn twenty_thousand_visible_entries_are_indexed_off_thread_and_reused() {
        use std::time::{Duration, Instant};
        let ctx = Context::default();
        let cfg = Config::default();
        let dir = tempfile::tempdir().unwrap();
        let mut tab = Tab::new(dir.path().into(), Default::default());
        let file = tempfile::NamedTempFile::new_in(&dir).unwrap();
        let base = Entry::from_path(file.path()).unwrap();
        tab.listing.entries = Arc::new(
            (0..20_000)
                .map(|i| Entry {
                    name: format!("Studio collection {:05} south.wav", (i * 7919) % 20_000),
                    ..base.clone()
                })
                .collect(),
        );
        tab.visible.order = (0..20_000).collect();
        let start = Instant::now();
        ListingCache::for_tab(&ctx, &mut tab, &cfg);
        let submitted = start.elapsed();
        while tab.label_cache.groups.get().is_none() {
            assert!(start.elapsed() < Duration::from_secs(3));
            std::thread::sleep(Duration::from_millis(1));
        }
        let ready = start.elapsed();
        let start = Instant::now();
        for _ in 0..10_000 {
            std::hint::black_box(ListingCache::for_tab(&ctx, &mut tab, &cfg));
        }
        let reuse = start.elapsed() / 10_000;
        assert_eq!(
            tab.label_cache
                .groups
                .get()
                .unwrap()
                .prefix(&tab.listing.entries[0], None),
            18
        );
        eprintln!(
            "20,000 visible entries: UI submission {submitted:?}, ready {ready:?}, cached lookup {reuse:?}"
        );
    }

    #[test]
    fn hidden_matches_do_not_shift_visible_unicode_matches() {
        for full in [
            "Decomposed cafe\u{301} - Wave.txt",
            "音楽 library - Wave.txt",
        ] {
            let prefix = full.find("Wave").unwrap();
            let cuts = name_elision::fit(full, stem_end(full), prefix, LongNames::CutEnd, |s| {
                s.chars().count() <= 17
            });
            assert!(cuts.changed());
            let mut fuzzy = Fuzzy::default();
            let (_, indices) = fuzzy.indices("Wave", full).unwrap();
            let mut hit = String::new();
            Label {
                full,
                text: full,
                cuts,
            }
            .highlight(&indices, |s, h| {
                if h {
                    hit.push_str(s);
                }
            });
            assert_eq!(hit, "Wave");
            let term = if full.starts_with('音') {
                "library"
            } else {
                "composed"
            };
            let (_, indices) = fuzzy.indices(term, full).unwrap();
            Label {
                full,
                text: full,
                cuts,
            }
            .highlight(&indices, |s, h| {
                if h {
                    assert!(!s.contains("Wave") && s != "…");
                }
            });
        }
    }
}
