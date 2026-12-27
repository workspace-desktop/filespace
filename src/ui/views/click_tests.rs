//! Double clicks on the items and on the background of every view.

use super::drop_tests::{DropView, VIEWS, press};
use super::*;
use crate::desktop::DesktopSettings;
use crate::model::{SortKey, ViewMode};
use egui::{Event, PointerButton, pos2};

impl DropView {
    /// Click on `pos` at each of `times`, in seconds.
    fn click(&mut self, pos: Pos2, times: &[f64]) {
        self.click_with(Modifiers::NONE, pos, times);
    }

    fn click_with(&mut self, modifiers: Modifiers, pos: Pos2, times: &[f64]) {
        self.frame(vec![Event::ModifiersChanged(modifiers)]);
        let button = |pressed| Event::PointerButton {
            pos,
            button: PointerButton::Primary,
            pressed,
            modifiers,
        };
        for time in times {
            self.time = Some(*time);
            self.frame(vec![Event::PointerMoved(pos), button(true)]);
            self.frame(vec![button(false)]);
        }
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
        for (start, double_click_ms) in [(100., 400), (200., 900), (300., 200)] {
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
    // two places on the same one
    let (left, right) = (on_file - egui::vec2(9., 0.), on_file + egui::vec2(9., 0.));
    view.click(left, &[150.]);
    view.click(right, &[150.1]);
    view.opened(&[]);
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
    // with another button in between
    for (time, button) in [
        (353., PointerButton::Middle),
        (356., PointerButton::Secondary),
        (359., PointerButton::Extra1),
    ] {
        view.click(on_file, &[time]);
        view.time = Some(time + 0.1);
        for pressed in [true, false] {
            view.frame(vec![Event::PointerButton {
                pos: on_file,
                button,
                pressed,
                modifiers: Modifiers::NONE,
            }]);
        }
        view.click(on_file, &[time + 0.2]);
        view.opened(&[]);
    }
    // a click elsewhere in the window between two clicks
    view.click(on_file, &[363.]);
    view.click(pos2(1000., 10.), &[363.1]);
    view.click(on_file, &[363.2]);
    view.opened(&[]);
    view.click(on_file, &[363.3]);
    view.opened(&[&file]);
    // or at the same place, but in another tab
    let mut other = Tab::new(view.tab.location.clone(), Default::default());
    other.prefs.mode = ViewMode::List;
    view.click(on_file, &[366.]);
    std::mem::swap(&mut view.tab, &mut other);
    let above = view.tab.location.clone();
    view.show(&above, &[&folder, &file]);
    view.frame(vec![]);
    assert!(view.row(&file).contains(on_file));
    view.click(on_file, &[366.1]);
    std::mem::swap(&mut view.tab, &mut other);
    view.frame(vec![]);
    view.click(on_file, &[366.2]);
    view.opened(&[]);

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
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let (folder, file) = (view.folder.clone(), view.file.clone());
        let (on_folder, on_file) = (view.row(&folder).center(), view.row(&file).center());
        let below = pos2(300., 500.);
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
            // two others, too late for this one
            (500., vec![on_file], &[]),
            (500.5, vec![on_file; 2], once),
            // Each click counts for what it was on.
            (600., vec![on_folder, on_file, on_file], once),
            (700., vec![on_file, on_file, on_folder], once),
            (800., vec![on_file, on_file, below], once),
            (900., vec![on_file], &[]),
            (900.1, vec![on_folder, on_file], &[]),
            (900.2, vec![on_file, on_folder], once),
            (900.3, vec![on_file], &[]),
            (1000., vec![on_file], &[]),
            (1000.1, vec![on_folder, on_folder, on_file], &[&folder]),
        ] {
            view.time = Some(time);
            view.frame(clicks.into_iter().flat_map(click).collect());
            view.opened(opened);
        }
        if matches!(mode, ViewMode::Grid | ViewMode::Columns) {
            continue;
        }
        // on both sides of the edge between two rows
        let (upper, lower) = (view.row(&folder), view.row(&file));
        let x = upper.center().x;
        let (last, first) = (pos2(x, upper.bottom() - 1.), pos2(x, lower.top() + 1.));
        assert!(
            lower.contains(first) && last.distance(first) < 6.,
            "{mode:?}"
        );
        view.time = Some(1100.);
        view.frame([last, first].into_iter().flat_map(click).collect());
        view.opened(&[]);
        view.time = Some(1200.);
        view.frame([last, last, first].into_iter().flat_map(click).collect());
        view.opened(&[&folder]);
        // or between the last row and the background
        let edge = [lower.bottom() - 1., lower.bottom() + 1.].map(|y| pos2(x, y));
        view.time = Some(1300.);
        view.frame([on_folder, edge[0], edge[1]].map(click).concat());
        view.opened(&[]);
        assert!(view.tab.selection.is_empty(), "{mode:?}");
        view.time = Some(1400.);
        view.frame([on_folder, edge[1], edge[1]].map(click).concat());
        view.opened(&[Path::new("..")]);
    }
}

#[test]
fn a_file_that_comes_under_a_double_click_is_not_opened() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let (folder, file) = (view.folder.clone(), view.file.clone());
        let new = view.tab.location.join("aa");
        std::fs::write(&new, "").unwrap();
        let pos = view.row(&file).center();
        let click = [press(pos, true), press(pos, false)];
        view.time = Some(100.);
        // it is there before the clicks are looked at
        super::drop_tests::fill(&mut view.tab, &[&folder, &new, &file]);
        view.frame([&[Event::PointerMoved(pos)], &click[..], &click].concat());
        view.opened(&[]);
        assert!(view.row(&new).contains(pos), "{mode:?}");
    }
}

#[test]
fn a_drag_between_two_clicks_is_none_of_them() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let file = view.file.clone();
        let pos = view.row(&file).center();
        let aside = pos + egui::vec2(9., 0.);
        let click = [press(pos, true), press(pos, false)];
        let drag = [
            Event::PointerMoved(aside),
            press(aside, true),
            Event::PointerMoved(pos),
            press(pos, false),
        ];
        let all = [&[Event::PointerMoved(pos)], &click[..], &drag, &click].concat();
        view.time = Some(100.);
        view.frame(all);
        view.opened(&[]);
    }
}

#[test]
fn a_click_with_another_button_is_none_for_the_item() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let (folder, file) = (view.folder.clone(), view.file.clone());
        let (on_folder, on_file) = (view.row(&folder).center(), view.row(&file).center());
        let click = |pos, button| {
            let button = |pressed| Event::PointerButton {
                pos,
                button,
                pressed,
                modifiers: Modifiers::NONE,
            };
            [Event::PointerMoved(pos), button(true), button(false)]
        };
        for (time, other) in [(100., PointerButton::Middle), (200., PointerButton::Extra1)] {
            // all in one frame, on two items or on the same one
            for (time, first) in [(time, on_folder), (time + 10., on_file)] {
                view.time = Some(time);
                let clicks = [click(first, PointerButton::Primary), click(on_file, other)];
                view.frame(clicks.concat());
                view.actions.clear(); // (the middle button opens another tab)
                view.click(on_file, &[time + 0.1]);
                view.opened(&[]);
                view.click(on_file, &[time + 0.2]);
                view.opened(&[&file]);
            }
        }
    }
}

#[test]
fn the_pointer_may_go_on_after_a_click() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let (folder, file) = (view.folder.clone(), view.file.clone());
        let (row, on_folder) = (view.row(&file), view.row(&folder).center());
        let on_file = pos2(row.left() + 16., row.center().y);
        let further = on_file + egui::vec2(20., 0.);
        assert!(row.contains(further), "{mode:?}");
        let click = [press(on_file, true), press(on_file, false)];
        // (also to another item: each click has a pass of its own, see `Presses`)
        for (time, end) in [(100., further), (200., on_folder)] {
            for both in [true, false] {
                let time = time + if both { 0. } else { 50. };
                view.time = Some(time);
                let to = |pos| vec![Event::PointerMoved(pos)];
                let first = [to(on_file), click.to_vec()].concat();
                let mut second = [click.to_vec(), to(end)].concat();
                if both {
                    second.splice(..0, first);
                } else {
                    view.frame(first);
                    view.time = Some(time + 0.1);
                }
                view.frame(second);
                view.opened(&[&file]);
            }
        }
    }
}

#[test]
fn ctrl_counts_as_it_was_at_the_click() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let file = view.file.clone();
        let pos = view.row(&file).center();
        for (start, modifiers, opens) in [
            (100., Modifiers::CTRL, false),
            (110., Modifiers::SHIFT, false),
            (120., Modifiers::NONE, true),
        ] {
            let button = |pressed| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers,
            };
            // it is pressed, or let go, before the frame ends
            let (held, after) = match opens {
                true => (Modifiers::NONE, Modifiers::CTRL),
                false => (modifiers, Modifiers::NONE),
            };
            for time in [start, start + 0.35] {
                view.time = Some(time);
                view.frame(vec![
                    Event::ModifiersChanged(held),
                    Event::PointerMoved(pos),
                ]);
                view.frame(vec![button(true)]);
                view.frame(vec![button(false), Event::ModifiersChanged(after)]);
            }
            let expected: &[&Path] = if opens { &[&file] } else { &[] };
            view.opened(expected);
            view.frame(vec![Event::ModifiersChanged(Modifiers::NONE)]);
        }
        // all of them in one frame: the second one tells
        const PLAIN: Modifiers = Modifiers::NONE;
        for (time, held, opens) in [
            (130., vec![PLAIN, Modifiers::CTRL, PLAIN], false),
            (140., vec![PLAIN, PLAIN, Modifiers::CTRL], true),
            (150., vec![Modifiers::SHIFT, PLAIN], true),
        ] {
            let button = |pressed, modifiers| Event::PointerButton {
                pos,
                button: PointerButton::Primary,
                pressed,
                modifiers,
            };
            let clicks = held
                .iter()
                .map(|held| [button(true, *held), button(false, *held)]);
            view.time = Some(time);
            view.frame(clicks.flatten().collect());
            let expected: &[&Path] = if opens { &[&file] } else { &[] };
            view.opened(expected);
        }
        // nor does the folder above open like that
        let below = pos2(300., 500.);
        view.click_with(Modifiers::CTRL, below, &[200., 200.1]);
        view.opened(&[]);
    }
}
