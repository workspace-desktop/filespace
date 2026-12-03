//! Transient, per-tab feedback for names first seen in a completed directory refresh.
use crate::model::{Entry, Listing, ScanState};
use crate::workspace::Tab;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

const FADE_IN: Duration = Duration::from_millis(200);
const HOLD_UNTIL: Duration = Duration::from_millis(550);
const LIFETIME: Duration = Duration::from_secs(2);
const FADE_LIMIT: usize = 300;
const CAP: usize = 600;

#[derive(Debug, Default)]
pub struct NewFiles {
    /// Only replies to a refresh of an already-displayed plain directory may contribute.
    recording: bool,
    /// Borrow the superseded snapshots until filtering/tree/column projection completes.
    previous: HashMap<PathBuf, Arc<Vec<Entry>>>,
    active: HashMap<PathBuf, Animation>,
    next_expiry: Option<Instant>,
}

#[derive(Clone, Copy, Debug)]
struct Animation {
    start: Instant,
    animate: bool,
}

pub struct Sample {
    pub opacity: f32,
    pub tint: f32,
    pub repaint_after: Duration,
}

impl Animation {
    fn sample(self, now: Instant) -> Option<Sample> {
        let age = now.saturating_duration_since(self.start);
        if age >= LIFETIME {
            return None;
        }
        if !self.animate {
            return Some(Sample {
                opacity: 1.0,
                tint: 0.30,
                repaint_after: LIFETIME - age,
            });
        }
        let t = (age.as_secs_f32() / FADE_IN.as_secs_f32()).min(1.0);
        let opacity = 1.0 - (1.0 - t).powi(2);
        let t =
            age.saturating_sub(HOLD_UNTIL).as_secs_f32() / (LIFETIME - HOLD_UNTIL).as_secs_f32();
        Some(Sample {
            opacity,
            tint: 0.30 * opacity * (1.0 - t).powi(2),
            repaint_after: if opacity == 1.0 && age < HOLD_UNTIL {
                HOLD_UNTIL - age
            } else {
                Duration::ZERO
            },
        })
    }
}

impl NewFiles {
    pub fn begin_load(tab: &mut Tab, refresh: bool, enabled_and_visible: bool) {
        if refresh
            && enabled_and_visible
            && tab.listing.state == ScanState::Done
            && !tab.query.flatten
            && !crate::fs::starred::is_virtual(&tab.location)
        {
            tab.new_files.recording = true;
        } else {
            tab.new_files = Self::default();
        }
    }

    pub fn replacing(&mut self, dir: &Path, old: &Listing, new: &Listing) {
        if self.recording && old.state == ScanState::Done && new.state == ScanState::Done {
            self.previous
                .entry(dir.to_owned())
                .or_insert_with(|| old.entries.clone());
        }
    }

    pub fn update(
        tab: &mut Tab,
        changed: bool,
        visible: bool,
        cfg: &crate::config::Config,
        now: Instant,
    ) {
        if !visible || !cfg.highlight_new_files {
            tab.new_files = Self::default();
            return;
        }
        tab.new_files.expire(now);
        if changed && !(tab.new_files.previous.is_empty() && tab.new_files.active.is_empty()) {
            let mut state = std::mem::take(&mut tab.new_files);
            let columns = tab
                .column_preview
                .iter()
                .chain(&tab.column_ancestors)
                .filter(|_| tab.columns_active())
                .flat_map(|column| column.entries.iter().map(|e| &e.path));
            state.reconcile(
                tab.visible_paths().chain(columns).map(PathBuf::as_path),
                cfg.animations,
                now,
            );
            tab.new_files = state;
        }
    }

    fn reconcile<'a>(
        &mut self,
        shown: impl Iterator<Item = &'a Path>,
        animate: bool,
        now: Instant,
    ) {
        let previous = std::mem::take(&mut self.previous);
        let old: HashSet<&Path> = previous
            .values()
            .flat_map(|entries| entries.iter().map(|e| e.path.as_path()))
            .collect();
        let mut additions = Vec::new();
        let mut still_shown = HashSet::new();
        for path in shown {
            if self.active.contains_key(path) {
                still_shown.insert(path);
            }
            if additions.len() <= CAP
                && path.parent().is_some_and(|p| previous.contains_key(p))
                && !old.contains(path)
            {
                additions.push(path);
            }
        }
        self.active.retain(|p, _| still_shown.contains(p.as_path()));
        if additions.is_empty() || additions.len() > CAP {
            return;
        }
        if self.active.len() + additions.len() > CAP {
            self.active.clear();
        }
        let animation = Animation {
            start: now,
            animate: animate && additions.len() <= FADE_LIMIT,
        };
        self.active
            .extend(additions.into_iter().map(|p| (p.to_owned(), animation)));
        self.next_expiry = self.next_expiry.or(Some(now + LIFETIME));
    }

    fn expire(&mut self, now: Instant) {
        if self.next_expiry.is_some_and(|at| at <= now) {
            self.active.retain(|_, a| now < a.start + LIFETIME);
            self.next_expiry = self.active.values().map(|a| a.start + LIFETIME).min();
        }
    }

    pub fn sample(&self, path: &Path, now: Instant) -> Option<Sample> {
        self.active.get(path)?.sample(now)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{
        config::Config,
        model::{EntryKind, GroupBy, SortKey},
    };

    fn file(name: &str) -> Entry {
        Entry {
            path: Path::new("/dir").join(name),
            name: name.into(),
            kind: EntryKind::File,
            size: Some(0),
            modified: None,
            accessed: None,
            created: None,
            mode: 0o644,
            uid: 0,
            gid: 0,
            dev_ino: (1, 1),
            hidden: name.starts_with('.'),
            is_symlink: false,
            link_target: None,
            rel_parent: None,
        }
    }

    fn listing(names: &[&str]) -> Listing {
        Listing {
            entries: Arc::new(names.iter().map(|name| file(name)).collect()),
            state: ScanState::Done,
            error_count: 0,
        }
    }

    fn publish(t: &mut Tab, list: Listing, cfg: &Config, now: Instant) {
        t.new_files.replacing(&t.location, &t.listing, &list);
        t.listing = list;
        t.visible = crate::query::compute_visible(t, cfg, &|_| None, &Default::default());
        NewFiles::update(t, true, true, cfg, now);
    }

    #[test]
    fn only_a_displayed_addition_starts_a_clock() {
        let now = Instant::now();
        let cfg = Config::default();
        let mut t = Tab::new("/dir".into(), Default::default());
        t.query.types = Some(["txt".to_owned()].into_iter().collect());
        publish(&mut t, listing(&["saved.txt", "old.txt"]), &cfg, now);
        assert!(t.new_files.active.is_empty());
        NewFiles::begin_load(&mut t, true, true);
        let mut next = listing(&["saved.txt", "renamed.txt", ".hidden.txt", "other.png"]);
        // Atomic save replaces the inode; a rename carries its old inode to an absent name.
        Arc::make_mut(&mut next.entries)[0].dev_ino.1 = 2;
        publish(&mut t, next.clone(), &cfg, now);
        let renamed = Path::new("/dir/renamed.txt");
        assert_eq!(t.new_files.active.len(), 1);
        assert_eq!(t.new_files.sample(renamed, now).unwrap().opacity, 0.0);
        publish(&mut t, next, &cfg, now + FADE_IN);
        assert_eq!(
            t.new_files.sample(renamed, now + FADE_IN).unwrap().opacity,
            1.0
        );

        t.query.types = None;
        t.prefs.sort.key = SortKey::Modified;
        t.prefs.group = GroupBy::Type;
        let cfg = Config {
            show_hidden: true,
            ..cfg
        };
        NewFiles::begin_load(&mut t, false, true);
        let next = t.listing.clone();
        publish(&mut t, next, &cfg, now);
        assert!(t.new_files.active.is_empty());
    }

    #[test]
    fn navigation_first_load_search_virtual_and_background_loads_are_quiet() {
        for (dir, refresh, enabled, flat, state) in [
            ("/dir", false, true, false, ScanState::Done),
            ("/dir", true, true, false, ScanState::Loading),
            ("/dir", true, true, true, ScanState::Done),
            ("/dir", true, true, false, ScanState::Partial),
            ("starred://", true, true, false, ScanState::Done),
            ("recent://", true, true, false, ScanState::Done),
            ("/dir", true, false, false, ScanState::Done),
        ] {
            let mut t = Tab::new(dir.into(), Default::default());
            t.listing.state = state;
            t.query.flatten = flat;
            NewFiles::begin_load(&mut t, refresh, enabled);
            assert!(!t.new_files.recording, "{dir}");
        }
    }

    #[test]
    fn burst_limits_and_overlapping_refreshes_bound_retained_paths() {
        let now = Instant::now();
        let cfg = Config::default();
        for n in [FADE_LIMIT, FADE_LIMIT + 1, CAP, CAP + 1] {
            let mut t = Tab::new("/dir".into(), Default::default());
            publish(&mut t, listing(&[]), &cfg, now);
            for offset in [0, n] {
                NewFiles::begin_load(&mut t, true, true);
                let mut next = t.listing.clone();
                Arc::make_mut(&mut next.entries)
                    .extend((offset..offset + n).map(|i| file(&i.to_string())));
                publish(&mut t, next, &cfg, now);
                assert!(t.new_files.active.len() <= CAP);
                let sample = t
                    .new_files
                    .sample(&t.location.join(offset.to_string()), now);
                if n > CAP {
                    assert!(sample.is_none());
                } else {
                    let s = sample.unwrap();
                    assert_eq!(s.opacity, if n > FADE_LIMIT { 1.0 } else { 0.0 });
                    if n > FADE_LIMIT {
                        assert_eq!(s.repaint_after, LIFETIME);
                    }
                }
            }
        }
    }

    #[test]
    fn curve_sleeps_during_hold_and_stops_repainting_at_expiry() {
        let start = Instant::now();
        let a = Animation {
            start,
            animate: true,
        };
        let sample = |ms| a.sample(start + Duration::from_millis(ms)).unwrap();
        assert_eq!(sample(0).tint, 0.0);
        assert_eq!(sample(100).opacity, 0.75);
        assert_eq!(sample(200).repaint_after, Duration::from_millis(350));
        assert_eq!(sample(550).tint, 0.30);
        assert!((sample(1275).tint - 0.075).abs() < 0.0001);
        assert!(a.sample(start + LIFETIME).is_none());
        let mut t = Tab::new("/dir".into(), Default::default());
        t.listing = listing(&[]);
        NewFiles::begin_load(&mut t, true, true);
        publish(&mut t, listing(&["visible"]), &Config::default(), start);
        assert!(t.new_files.sample(Path::new("/dir/other"), start).is_none());
        NewFiles::update(&mut t, false, true, &Config::default(), start + LIFETIME);
        assert!(t.new_files.active.is_empty());
        assert!(t.new_files.next_expiry.is_none());
    }

    #[test]
    fn old_configs_default_on_and_the_off_setting_round_trips() {
        let old: Config = serde_json::from_str("{}").unwrap();
        assert!(old.highlight_new_files);
        let off = Config {
            highlight_new_files: false,
            ..old
        };
        let loaded: Config = serde_json::from_str(&serde_json::to_string(&off).unwrap()).unwrap();
        assert!(!loaded.highlight_new_files);
    }
}
