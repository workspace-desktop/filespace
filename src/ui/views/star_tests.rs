//! The star on a starred file, in every view.

use super::drop_tests::{DropView, VIEWS, press};
use super::*;
use crate::model::{SortKey, ViewMode};
use egui::{Event, FullOutput, Shape};
use egui_phosphor::regular as ph;

/// Where `text` was drawn.
pub(super) fn drawn(output: &FullOutput, text: &str) -> Vec<Rect> {
    let shapes = output.shapes.iter().filter_map(|s| match &s.shape {
        Shape::Text(t) if t.galley.text() == text => Some(t.visual_bounding_rect()),
        _ => None,
    });
    shapes.collect()
}

#[test]
fn every_view_shows_which_files_have_a_star() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let (folder, file) = (view.folder.clone(), view.file.clone());
        assert!(drawn(&view.frame(vec![]), ph::STAR).is_empty(), "{mode:?}");
        for path in [&file, &folder] {
            view.user.starred.add(path.clone());
            let output = view.frame(vec![]);
            let [star] = drawn(&output, ph::STAR)[..] else {
                panic!("{mode:?}: not one star");
            };
            assert!(view.row(path).contains_rect(star), "{mode:?}: {star:?}");
            let name = path.file_name().unwrap().to_str().unwrap();
            let name = drawn(&output, name)[0];
            if mode == ViewMode::Grid {
                assert!(star.max.y < name.min.y, "{star:?}, {name:?}");
            } else {
                let gap = star.min.x - name.max.x;
                assert!((0. ..10.).contains(&gap), "{mode:?}: {gap}");
            }
            view.user.starred.remove(path);
            assert!(drawn(&view.frame(vec![]), ph::STAR).is_empty(), "{mode:?}");
        }
        view.user.starred.add(file);
        view.cfg.show_stars = false;
        assert!(drawn(&view.frame(vec![]), ph::STAR).is_empty(), "{mode:?}");
    }
}

#[test]
fn a_long_name_leaves_room_for_the_star() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let folder = view.folder.clone();
        let long = folder.join("a name that is too long ".repeat(9));
        std::fs::write(&long, "").unwrap();
        view.user.starred.add(long.clone());
        view.show(&folder, &[&long]);
        let output = view.frame(vec![]);
        let row = view.row(&long);
        let star = drawn(&output, ph::STAR)[0];
        assert!(row.contains_rect(star), "{mode:?}: {star:?} in {row:?}");
        let names = output.shapes.iter().filter_map(|s| match &s.shape {
            Shape::Text(t) if t.galley.text().starts_with("a name") => {
                Some(t.visual_bounding_rect())
            }
            _ => None,
        });
        let names: Vec<_> = names.collect();
        assert!(!names.is_empty(), "{mode:?}");
        for name in names {
            assert!(!name.intersects(star), "{mode:?}: {name:?} on {star:?}");
        }
    }
}

#[test]
fn the_star_stays_on_the_tile_of_a_large_icon_in_a_narrow_panel() {
    let mut view = DropView::new(ViewMode::Grid, SortKey::Name, false);
    view.tab.prefs.zoom = 256.;
    let [folder, file] = [view.folder.clone(), view.file.clone()];
    let link = folder.join("link");
    std::os::unix::fs::symlink(&file, &link).unwrap();
    for path in [folder, file, link.clone()] {
        view.show(path.parent().unwrap(), &[&path]);
        view.user.starred.add(path.clone());
        for width in [70., 100., 160., 200., 272., 300., 600.] {
            view.width = width;
            view.frame(vec![]);
            let output = view.frame(vec![]);
            let star = drawn(&output, ph::STAR)[0];
            let tile = view.row(&path);
            assert!(tile.contains_rect(star), "{width}: {star:?} in {tile:?}");
            let arrow = drawn(&output, ph::ARROW_UP_RIGHT);
            assert_eq!(arrow.len(), (path == link) as usize);
            for arrow in arrow {
                assert!(tile.contains_rect(arrow), "{width}: {arrow:?} in {tile:?}");
                assert!(arrow.max.x < star.min.x, "{width}: {arrow:?}, {star:?}");
            }
        }
        view.user.starred.remove(&path);
    }
}

#[test]
fn a_narrow_panel_shows_the_star_in_its_rows() {
    for mode in [ViewMode::Details, ViewMode::Tree] {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let folder = view.folder.clone();
        let file = folder.join("a longer name.txt");
        std::fs::write(&file, "").unwrap();
        view.show(&folder, &[&file]);
        view.user.starred.add(file.clone());
        for width in (70..400).step_by(10) {
            view.width = width as f32;
            view.frame(vec![]);
            let star = drawn(&view.frame(vec![]), ph::STAR)[0];
            let row = view.row(&file);
            assert!(row.width() <= view.width, "{mode:?} {width}: {row:?}");
            assert!(
                row.contains_rect(star),
                "{mode:?} {width}: {star:?} {row:?}"
            );
        }
    }
}

#[test]
fn deep_in_a_narrow_tree_the_star_leaves_the_room_to_the_name() {
    let mut view = DropView::new(ViewMode::Tree, SortKey::Name, false);
    let file = view.file.clone();
    let entry = Entry::from_path(&file).unwrap();
    for (width, depth, is_on_icon) in [(196., 4, true), (196., 0, false), (900., 4, false)] {
        view.width = width;
        view.tab.tree_rows = Arc::new(vec![(depth, entry.clone())]);
        view.frame(vec![]);
        let name = drawn(&view.frame(vec![]), "b")[0];
        view.user.starred.add(file.clone());
        let output = view.frame(vec![]);
        let star = drawn(&output, ph::STAR)[0];
        assert_eq!(drawn(&output, "b"), [name], "{width} {depth}");
        assert_eq!(
            star.max.x < name.min.x,
            is_on_icon,
            "{width} {depth}: {star:?}"
        );
        assert!(
            view.row(&file).contains_rect(star),
            "{width} {depth}: {star:?}"
        );
        view.user.starred.remove(&file);
    }
}

#[test]
fn the_star_of_an_icon_that_is_out_of_view_is_not_on_the_arrow_that_opens_the_folder() {
    let mut view = DropView::new(ViewMode::Tree, SortKey::Name, false);
    let folder = view.folder.clone();
    let entry = Entry::from_path(&folder).unwrap();
    view.user.starred.add(folder);
    view.width = 160.;
    for depth in 0..12 {
        view.tab.tree_rows = Arc::new(vec![(depth, entry.clone())]);
        view.frame(vec![]);
        let output = view.frame(vec![]);
        let [star, arrow] = [ph::STAR, ph::CARET_RIGHT].map(|glyph| drawn(&output, glyph)[0]);
        assert!(star.min.x > arrow.max.x, "{depth}: {star:?}, {arrow:?}");
    }
}

#[test]
fn a_click_on_the_star_only_selects_the_file() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let file = view.file.clone();
        view.user.starred.add(file.clone());
        let at = drawn(&view.frame(vec![]), ph::STAR)[0].center();
        for event in [Event::PointerMoved(at), press(at, true), press(at, false)] {
            view.frame(vec![event]);
        }
        assert_eq!(view.tab.selection, [file].into(), "{mode:?}");
        assert!(view.actions.is_empty(), "{mode:?}: {:?}", view.actions);
    }
}

#[test]
fn a_file_can_be_dragged_by_its_star() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let folder = view.folder.clone();
        let file = folder.join("a longer name.txt");
        std::fs::write(&file, "").unwrap();
        view.show(&folder, &[&file]);
        view.user.starred.add(file.clone());
        let at = drawn(&view.frame(vec![]), ph::STAR)[0].center();
        let to = at + vec2(3., 30.);
        for event in [
            Event::PointerMoved(at),
            press(at, true),
            Event::PointerMoved(to),
        ] {
            view.frame(vec![event]);
        }
        let dragged = egui::DragAndDrop::payload::<FileDrag>(&view.ctx);
        let paths = dragged.map(|drag| drag.paths.clone());
        assert_eq!(paths, Some(vec![file]), "{mode:?}");
    }
}

#[test]
fn a_screen_reader_says_that_a_file_has_a_star() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        view.ctx.enable_accesskit();
        view.user.starred.add(view.file.clone());
        view.user.starred.add(view.folder.clone());
        let output = view.frame(vec![]);
        let tree = output.platform_output.accesskit_update.unwrap();
        let said = |name: &str| {
            let mut nodes = tree.nodes.iter().map(|(_, node)| node);
            let node = nodes.find(|node| node.label() == Some(name)).unwrap();
            node.description().map(str::to_owned)
        };
        assert_eq!(said("b").as_deref(), Some("Starred"), "{mode:?}");
        let folder = match mode {
            ViewMode::Tree => "Folder, collapsed, Starred",
            _ => "Folder, Starred",
        };
        assert_eq!(said("a").as_deref(), Some(folder), "{mode:?}");
    }
}

#[test]
fn badges_stay_on_their_tile_and_beside_each_other() {
    let ctx = egui::Context::default();
    crate::ui::install_fonts(&ctx);
    let theme = Theme::filespace_dark();
    let icons = [
        vec2(16., 16.),
        vec2(96., 96.),
        vec2(256., 256.),
        // a narrow and a flat picture
        vec2(9., 256.),
        vec2(256., 9.),
    ];
    let tiles = [8., 22., 40., 70., 600.];
    let marks = [(true, true), (true, false), (false, true)];
    for (size, tile) in icons.iter().flat_map(|i| tiles.map(|t| (*i, t))) {
        let icon = Rect::from_center_size(egui::pos2(400., 400.), size);
        let tile = Rect::from_center_size(icon.center(), vec2(tile, 300.));
        for (link, star) in marks {
            let place = format!("{size:?} {tile:?} {link} {star}");
            let size = size.max_elem();
            let mut output = ctx.run_ui(Default::default(), |ui| {
                let star = star.then_some((StarShape::Star, size));
                let link = link.then_some(size);
                icons::paint_badges(ui.painter(), (icon, tile), link, star, &theme);
            });
            output.textures_delta.clear();
            let badges = output.shapes.iter().filter_map(|s| match &s.shape {
                Shape::Rect(badge) => Some(badge.rect),
                _ => None,
            });
            let badges: Vec<_> = badges.collect();
            let glyphs = [(link, ph::ARROW_UP_RIGHT), (star, ph::STAR)];
            let glyphs = glyphs.iter().filter(|(shown, _)| *shown);
            assert_eq!(badges.len(), glyphs.clone().count(), "{place}");
            for (badge, (_, glyph)) in badges.iter().zip(glyphs) {
                let glyph = drawn(&output, glyph)[0];
                // (each begins at a whole pixel, and a tenth of it is beside the icon)
                assert!(badge.expand(0.5).contains_rect(glyph), "{place}: {glyph:?}");
                let edge = badge.width() * 0.1 + 0.6;
                assert!(
                    tile.expand(edge).contains_rect(*badge),
                    "{place}: {badge:?}"
                );
                assert!(badge.intersects(icon), "{place}: {badge:?}");
            }
            if let [link, star] = badges[..] {
                assert!(link.max.x <= star.min.x + 1., "{place}: {link:?}, {star:?}");
            }
        }
    }
}
