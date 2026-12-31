use super::*;
use crate::config::{Config, UserData};
use crate::fs::dirload::DirService;
use crate::model::{SortKey, ViewMode};
use crate::ui::assets::AssetCache;
use crate::workspace::BrowserColumn;
use egui::{Context, Event, PointerButton, RawInput};

const PANEL: PanelId = PanelId(1);

pub(super) const VIEWS: [ViewMode; 5] = [
    ViewMode::Details,
    ViewMode::List,
    ViewMode::Grid,
    ViewMode::Tree,
    ViewMode::Columns,
];

pub(super) struct DropView {
    pub(super) ctx: Context,
    pub(super) cfg: Config,
    pub(super) user: UserData,
    pub(super) time: Option<f64>,
    pub(super) width: f32,
    theme: Theme,
    assets: AssetCache,
    dirs: DirService,
    pub(super) tab: Tab,
    pub(super) folder: PathBuf,
    pub(super) file: PathBuf,
    pub(super) actions: Vec<Action>,
    native_hover: bool,
    _temp: tempfile::TempDir,
}

impl DropView {
    pub(super) fn new(mode: ViewMode, sort: SortKey, free: bool) -> Self {
        let temp = tempfile::tempdir().unwrap();
        let dir = temp.path();
        let folder = dir.join("a");
        std::fs::create_dir(&folder).unwrap();
        let file = dir.join("b");
        std::fs::write(&file, "").unwrap();
        let ctx = Context::default();
        ctx.add_plugin(crate::ui::presses::Presses::default());
        crate::ui::install_fonts(&ctx);
        let cfg = Config {
            drop_action: DropChoice::Move,
            show_thumbnails: false,
            ..Default::default()
        };
        let mut tab = Tab::new(dir.into(), Default::default());
        tab.prefs.mode = mode;
        tab.prefs.free_placement = free;
        tab.prefs.sort.key = sort;
        fill(&mut tab, &[&folder, &file]);
        if free {
            use crate::fs::canvas::{Canvas, Point};
            let mut canvas = Canvas::empty(4, 1.);
            canvas.points.insert("a".into(), Point::from_cells(2., 1.));
            canvas.points.insert("b".into(), Point::from_cells(1., 1.));
            tab.canvas = Some(Arc::new(canvas));
        }
        let mut view = Self {
            assets: AssetCache::new(ctx.clone(), 32),
            dirs: DirService::new(ctx.clone()),
            theme: crate::ui::theme::apply(&ctx, &cfg, &Default::default()),
            ctx,
            cfg,
            user: UserData::default(),
            time: None,
            width: 900.,
            tab,
            folder,
            file,
            actions: vec![],
            native_hover: false,
            _temp: temp,
        };
        for _ in 0..3 {
            view.frame(vec![]);
        }
        view
    }

    /// Go to `folder` and show `items` there.
    pub(super) fn show(&mut self, folder: &Path, items: &[&PathBuf]) {
        self.tab.location = folder.into();
        fill(&mut self.tab, items);
        self.frame(vec![]);
    }

    pub(super) fn frame(&mut self, events: Vec<Event>) -> egui::FullOutput {
        let input = RawInput {
            screen_rect: Some(Rect::from_min_size(Pos2::ZERO, vec2(self.width, 620.))),
            events,
            hovered_files: if self.native_hover {
                vec![Default::default()]
            } else {
                vec![]
            },
            time: self.time,
            ..Default::default()
        };
        let mut out = self.ctx.run_ui(input, |ui| {
            let mut sh = Shared {
                cfg: &self.cfg,
                user: &self.user,
                theme: &self.theme,
                dirs: &self.dirs,
                clipboard: &Default::default(),
                templates: &[],
                mounts: &[],
                places: &[],
                assets: &mut self.assets,
                actions: &mut self.actions,
                open_popup: &mut None,
                focused_panel: PANEL,
            };
            egui::CentralPanel::default().show(ui, |ui| {
                let env = ViewEnv::new(ui, &sh, &mut self.tab, true, PANEL);
                match self.tab.prefs.mode {
                    ViewMode::Details => details::show_with(ui, &mut self.tab, &mut sh, &env),
                    ViewMode::List => list::show_with(ui, &mut self.tab, &mut sh, &env),
                    ViewMode::Grid => grid::show_with(ui, &mut self.tab, &mut sh, &env),
                    ViewMode::Tree => tree::show_with(ui, &mut self.tab, &mut sh, &env),
                    ViewMode::Columns => columns::show_with(ui, &mut self.tab, &mut sh, &env),
                }
            });
        });
        out.textures_delta.clear();
        out
    }

    pub(super) fn row(&self, path: &Path) -> Rect {
        let id = Id::new(("row", self.tab.id, path));
        self.ctx.read_response(id).unwrap().rect
    }
}

pub(super) fn fill(tab: &mut Tab, items: &[&PathBuf]) {
    let entries: Vec<_> = items.iter().map(|p| Entry::from_path(p).unwrap()).collect();
    tab.visible.order = (0..entries.len()).collect();
    tab.tree_rows = Arc::new(entries.iter().cloned().map(|e| (0, e)).collect());
    tab.listing.entries = Arc::new(entries);
    tab.listing.state = ScanState::Done;
    tab.column_current = Some(BrowserColumn::from_tab(tab, &tab.visible));
}

pub(super) fn press(pos: Pos2, pressed: bool) -> Event {
    Event::PointerButton {
        pos,
        button: PointerButton::Primary,
        pressed,
        modifiers: Modifiers::NONE,
    }
}

#[test]
fn flowing_drops_match_the_pre_arrangement_rule_in_every_view() {
    for mode in VIEWS {
        let mut view = DropView::new(mode, SortKey::Name, false);
        let folder = view.folder.clone();
        let file = view.file.clone();
        let rect = view.row(&folder);
        let file_rect = view.row(&file);
        let positions = [
            rect.center(),
            rect.left_center() + vec2(1., 0.),
            rect.right_center() - vec2(1., 0.),
            rect.center_top() + vec2(0., 1.),
            rect.center_bottom() - vec2(0., 1.),
            file_rect.center(),
            egui::pos2(230., 400.),
            egui::pos2(-10., -10.),
        ];
        for sort in [
            SortKey::Name,
            SortKey::Modified,
            SortKey::Size,
            SortKey::Created,
            SortKey::Activity,
            SortKey::Type,
        ] {
            view.tab.prefs.sort.key = sort;
            for source in [&file, &folder, &PathBuf::from("/elsewhere/incoming")] {
                for pos in positions {
                    // Former item_interact / drop_logic: the entire eligible folder
                    // row accepts. Elsewhere only non-column views accept into the
                    // current directory, and same-parent drops have no operation.
                    let dest = if !view.ctx.content_rect().contains(pos) {
                        None
                    } else if rect.contains(pos) && source != &folder {
                        Some(&folder)
                    } else if mode != ViewMode::Columns
                        && source.parent() != Some(&view.tab.location)
                    {
                        Some(&view.tab.location)
                    } else {
                        None
                    }
                    .cloned();
                    view.frame(vec![Event::PointerMoved(pos)]);
                    egui::DragAndDrop::set_payload(
                        &view.ctx,
                        FileDrag {
                            from_tab: view.tab.id,
                            from_panel: PANEL,
                            paths: vec![source.clone()],
                            anchor_path: source.clone(),
                            grab_fraction: Vec2::ZERO,
                        },
                    );
                    view.actions.clear();
                    view.frame(vec![press(pos, false)]);
                    let actual = match view.actions.as_slice() {
                        [] => None,
                        [Action::Move { sources, dest_dir }]
                            if sources == std::slice::from_ref(source) =>
                        {
                            Some(dest_dir.clone())
                        }
                        other => panic!("{mode:?} at {pos:?}: {other:?}"),
                    };
                    assert_eq!(actual, dest, "{mode:?} at {pos:?}, source {source:?}");
                }
            }
        }
    }
}

#[test]
fn arrangement_drags_only_dispatch_the_chosen_drop_action() {
    for (mode, sort, free) in [
        (ViewMode::Details, SortKey::Manual, false),
        (ViewMode::List, SortKey::Manual, false),
        (ViewMode::Grid, SortKey::Manual, false),
        (ViewMode::Grid, SortKey::Manual, true),
        (ViewMode::Grid, SortKey::Name, true),
    ] {
        let mut view = DropView::new(mode, sort, free);
        let folder = view.folder.clone();
        let file = view.file.clone();
        let rect = view.row(&folder);
        let source = view.row(&file);
        let start = egui::pos2(source.left() + 16., source.center().y);
        let gap = if free {
            rect.center() + vec2(420., 220.)
        } else if mode == ViewMode::Grid {
            egui::pos2(rect.left() + 1., rect.center().y)
        } else {
            egui::pos2(rect.left() + 16., rect.top() + 1.)
        };
        for (pos, selected_folder) in [(gap, false), (rect.center(), false), (rect.center(), true)]
        {
            view.tab.selection = [file.clone()].into();
            if selected_folder {
                view.tab.selection.insert(folder.clone());
            }
            // A native hover hint must not override an internal drag's selection.
            view.native_hover = selected_folder && free;
            view.actions.clear();
            for events in [
                vec![Event::PointerMoved(start)],
                vec![press(start, true)],
                vec![Event::PointerMoved(start + vec2(9., 0.))],
                vec![Event::PointerMoved(pos)],
                vec![],
                vec![press(pos, false)],
            ] {
                view.frame(events);
            }
            let actions = view.actions.as_slice();
            if !selected_folder && pos == rect.center() {
                assert!(
                    matches!(actions, [Action::Move { sources, dest_dir }] if sources == std::slice::from_ref(&file) && dest_dir == &folder),
                    "{actions:?}"
                );
            } else if free {
                let [Action::SetCanvas { tab, canvas, .. }] = actions else {
                    panic!("expected placement, got {actions:?}");
                };
                assert_eq!(*tab, view.tab.id);
                assert!(canvas.valid());
                let original = view.tab.canvas.as_ref().unwrap();
                assert_ne!(canvas.point(&file), original.point(&file));
                assert_eq!(
                    canvas.point(&folder) != original.point(&folder),
                    selected_folder
                );
            } else {
                let expected = if selected_folder {
                    vec![folder.clone(), file.clone()]
                } else {
                    vec![file.clone()]
                };
                assert!(
                    matches!(actions, [Action::Reorder { tab, paths, before }] if *tab == view.tab.id && paths == &expected && (selected_folder || before.as_ref() == Some(&folder))),
                    "{mode:?}: {actions:?}"
                );
            }
        }
    }
}

/// A computer can be so slow for a moment that a whole drag comes in one frame.
#[test]
fn a_drag_takes_the_file_it_began_on_wherever_a_frame_ends() {
    for (mode, sort, free) in [
        (ViewMode::Details, SortKey::Name, false),
        (ViewMode::List, SortKey::Name, false),
        (ViewMode::Grid, SortKey::Name, false),
        (ViewMode::Tree, SortKey::Name, false),
        (ViewMode::Columns, SortKey::Name, false),
        // arranged by hand
        (ViewMode::Details, SortKey::Manual, false),
        (ViewMode::List, SortKey::Manual, false),
        (ViewMode::Grid, SortKey::Manual, false),
        (ViewMode::Grid, SortKey::Manual, true),
    ] {
        let mut view = DropView::new(mode, sort, free);
        let (folder, file) = (view.folder.clone(), view.file.clone());
        let (row, to) = (view.row(&file), view.row(&folder).center());
        // (on its icon)
        let left = if mode == ViewMode::Tree { 40. } else { 16. };
        let from = egui::pos2(row.left() + left, row.center().y);
        let events = [
            Event::PointerMoved(from),
            press(from, true),
            Event::PointerMoved(from + vec2(9., 0.)),
            Event::PointerMoved(to),
            press(to, false),
            Event::PointerMoved(from),
        ];
        for ends in 0..1 << (events.len() - 1) {
            view.tab.selection.clear();
            view.actions.clear();
            let mut frame = Vec::new();
            for (i, event) in events.iter().enumerate() {
                frame.push(event.clone());
                if ends & (1 << i) != 0 {
                    view.frame(std::mem::take(&mut frame));
                }
            }
            view.frame(frame);
            let actions = view.actions.as_slice();
            assert!(
                matches!(actions, [Action::Move { sources, dest_dir }] if sources == std::slice::from_ref(&file) && dest_dir == &folder),
                "{mode:?}, {sort:?}, {ends:b}: {actions:?}"
            );
        }
    }
}
