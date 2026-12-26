//! Double clicks on the items and on the background of every view.

use super::drop_tests::{DropView, VIEWS, press};
use super::*;
use crate::desktop::DesktopSettings;
use crate::model::{SortKey, ViewMode};
use egui::{Event, pos2};

impl DropView {
    /// Click on `pos` at each of `times`, in seconds.
    fn click(&mut self, pos: Pos2, times: &[f64]) {
        for time in times {
            self.time = Some(*time);
            self.frame(vec![Event::PointerMoved(pos), press(pos, true)]);
            self.frame(vec![press(pos, false)]);
        }
    }

    fn click_with(&mut self, modifiers: Modifiers, pos: Pos2, times: &[f64]) {
        self.frame(vec![Event::ModifiersChanged(modifiers)]);
        self.click(pos, times);
        self.frame(vec![Event::ModifiersChanged(Modifiers::NONE)]);
    }

    /// That is what the clicks since the last call opened. ".." is the folder above.
    #[track_caller]
    fn opened(&mut self, expected: &[&Path]) {
        let name = |action| match action {
            Action::Open { path, .. } => path,
            Action::Run(CommandId::GoUp) => "..".into(),
            other => panic!("{other:?}"),
        };
        let opened: Vec<PathBuf> = self.actions.drain(..).map(name).collect();
        let (mode, time) = (self.tab.prefs.mode, self.time);
        assert_eq!(opened, expected, "{mode:?}, {time:?}");
    }
}

#[test]
fn a_double_click_may_be_as_slow_as_on_the_desktop() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let file = view.file.clone();
        let pos = view.row(&file).center();
        for (start, double_click_ms) in [(100., 400), (200., 900)] {
            let desktop = DesktopSettings {
                double_click_ms,
                ..Default::default()
            };
            crate::ui::theme::apply(&view.ctx, &view.cfg, &desktop);
            let limit = f64::from(double_click_ms) / 1000.;
            view.click(pos, &[start, start + limit - 0.05]);
            view.opened(&[&file]);
            view.click(pos, &[start + 10., start + 10. + limit + 0.05]);
            view.opened(&[]);
        }
    }
}

#[test]
fn quick_double_clicks_open_one_folder_after_the_other() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let outer = view.folder.clone();
        let inner = outer.join("inner");
        std::fs::create_dir(&inner).unwrap();
        let pos = view.row(&outer).center();
        view.click(pos, &[100., 100.1]);
        view.opened(&[&outer]);
        view.show(&outer, &[&inner]);
        assert!(view.row(&inner).contains(pos), "{mode:?}");
        view.click(pos, &[100.3, 100.4]);
        view.opened(&[&inner]);
        // the same on the background, which goes up
        let below = pos2(300., 500.);
        view.click(below, &[200., 200.1]);
        let above = outer.parent().unwrap().to_path_buf();
        view.show(&above, &[&outer]);
        view.click(below, &[200.3, 200.4]);
        // (columns show the folders above anyway)
        let up = |times| vec![Path::new(".."); if mode == ViewMode::Columns { 0 } else { times }];
        view.opened(&up(2));
        // from a folder to its own background
        view.click(pos, &[300., 300.1]);
        view.opened(&[&outer]);
        view.show(&outer, &[]);
        view.click(pos, &[300.2]);
        view.opened(&[]);
        view.click(pos, &[300.3]);
        view.opened(&up(1));
    }
}

#[test]
fn only_the_second_click_on_the_same_item_opens_it() {
    let mut view = DropView::new(ViewMode::List, SortKey::Name, false);
    let (folder, file) = (view.folder.clone(), view.file.clone());
    let (on_folder, on_file) = (view.row(&folder).center(), view.row(&file).center());
    // two items, one after the other
    view.click(on_folder, &[100.]);
    view.click(on_file, &[100.1]);
    view.opened(&[]);
    assert_eq!(view.tab.selection, [file.clone()].into());
    // more than two clicks
    view.click(on_file, &[200., 200.1, 200.2, 200.3, 200.4]);
    view.opened(&[&file]);
    // with Ctrl or Shift, which select more
    for (start, modifiers) in [(300., Modifiers::CTRL), (330., Modifiers::SHIFT)] {
        view.click_with(modifiers, on_file, &[start, start + 0.1]);
        view.opened(&[]);
        // the same between two clicks, on another item or on this one
        for (start, between) in [(start + 10., on_folder), (start + 20., on_file)] {
            view.click(on_file, &[start]);
            view.click_with(modifiers, between, &[start + 0.1]);
            view.click(on_file, &[start + 0.2]);
            view.opened(&[]);
        }
    }
    // a click elsewhere in the window between two clicks
    view.click(on_file, &[360.]);
    view.click(pos2(1000., 10.), &[360.1]);
    view.click(on_file, &[360.2]);
    view.opened(&[]);
    view.click(on_file, &[360.3]);
    view.opened(&[&file]);

    // Folders open with one click. A click right after that is for what they show there.
    view.cfg.click_mode = ClickMode::SingleFolders;
    view.click(on_folder, &[400.]);
    view.opened(&[&folder]);
    let inner = folder.join("inner");
    std::fs::write(&inner, "").unwrap();
    view.show(&folder, &[&inner]);
    view.click(on_folder, &[400.1]);
    view.opened(&[]);
    assert_eq!(view.tab.selection, [inner.clone()].into());
    view.click(on_folder, &[400.2]);
    view.opened(&[&inner]);
    let above = folder.parent().unwrap().to_path_buf();
    view.show(&above, &[&folder]);
    view.click(on_folder, &[500.]);
    view.opened(&[&folder]);
    view.show(&folder, &[]);
    view.click(on_folder, &[500.1]);
    view.opened(&[]);
}

#[test]
fn a_window_that_was_busy_gets_both_clicks_at_once() {
    let mut view = DropView::new(ViewMode::List, SortKey::Name, false);
    let (folder, file) = (view.folder.clone(), view.file.clone());
    let (on_folder, on_file) = (view.row(&folder).center(), view.row(&file).center());
    let click = |pos| {
        [
            Event::PointerMoved(pos),
            press(pos, true),
            press(pos, false),
        ]
    };
    let once: &[&Path] = &[&file];
    for (time, clicks, opened) in [
        (100., vec![on_file; 2], once),
        (200., vec![on_file; 5], once),
        (300., vec![on_folder, on_file], &[]),
        (400., vec![on_file], &[]),
        // the rest of them
        (400.1, vec![on_file; 3], once),
    ] {
        view.time = Some(time);
        view.frame(clicks.into_iter().flat_map(click).collect());
        view.opened(opened);
    }
}
