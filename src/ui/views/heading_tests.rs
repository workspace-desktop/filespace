use super::drop_tests::DropView;
use super::star_tests::drawn;
use crate::model::{SortKey, ViewMode};
use egui::Event;
use egui_phosphor::regular as ph;

/// The icons in the heading of the Details view with the pointer on `column`.
fn icons(view: &mut DropView, column: &str) -> Vec<&'static str> {
    let at = drawn(&view.frame(vec![]), column)[0].center();
    view.frame(vec![Event::PointerMoved(at)]);
    let output = view.frame(vec![]);
    let all = [ph::ARROW_UP, ph::ARROW_DOWN, ph::MAGNIFYING_GLASS].into_iter();
    all.filter(|icon| !drawn(&output, icon).is_empty())
        .collect()
}

#[test]
fn the_arrow_shows_the_order() {
    let mut view = DropView::new(ViewMode::Details, SortKey::Name, false);
    assert_eq!(icons(&mut view, "Name"), [ph::ARROW_UP]);
    // (what a click there would do)
    assert_eq!(icons(&mut view, "Size"), [ph::ARROW_UP, ph::ARROW_DOWN]);
    view.tab.prefs.sort.ascending = false;
    assert_eq!(icons(&mut view, "Name"), [ph::ARROW_DOWN]);
    assert_eq!(icons(&mut view, "Type"), [ph::ARROW_UP, ph::ARROW_DOWN]);
    view.tab.query.text = "b".into();
    assert_eq!(icons(&mut view, "Name"), [ph::MAGNIFYING_GLASS]);
    view.tab.prefs.sort.key = SortKey::Size;
    assert_eq!(icons(&mut view, "Size"), [ph::ARROW_DOWN]);
}
