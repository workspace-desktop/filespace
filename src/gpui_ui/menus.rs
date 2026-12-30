use super::*;
use gpui_component::menu::{PopupMenu, PopupMenuItem};
pub(super) fn command_item(view: WeakEntity<Filespace>, command: CommandId) -> PopupMenuItem {
    PopupMenuItem::new(command.label()).on_click(move |_, window, cx| {
        let _ = view.update(cx, |this, cx| this.command(command, window, cx));
    })
}
pub(super) fn file_menu(
    mut menu: PopupMenu,
    view: WeakEntity<Filespace>,
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    use CommandId::*;
    for command in [
        OpenItem,
        OpenWith,
        OpenInNewTab,
        OpenInSplitRight,
        ToggleInspector,
    ] {
        menu = menu.item(command_item(view.clone(), command));
    }
    menu = menu.separator();
    for command in [
        Copy,
        Cut,
        Paste,
        Rename,
        BatchRename,
        Duplicate,
        CreateSymlink,
        CopyPath,
    ] {
        menu = menu.item(command_item(view.clone(), command));
    }
    menu = menu.separator();
    for command in [
        Compress,
        ExtractHere,
        RestoreFromTrash,
        Trash,
        DeletePermanently,
        Properties,
    ] {
        menu = menu.item(command_item(view.clone(), command));
    }
    let scripts = crate::fs::scripts::cached();
    if !scripts.is_empty() {
        menu = menu.submenu("Scripts", window, cx, move |menu, window, cx| {
            script_menu(menu, view.clone(), &scripts, window, cx)
        });
    }
    menu
}
fn script_menu(
    mut menu: PopupMenu,
    view: WeakEntity<Filespace>,
    scripts: &[crate::fs::scripts::ScriptNode],
    window: &mut Window,
    cx: &mut Context<PopupMenu>,
) -> PopupMenu {
    for script in scripts {
        let view = view.clone();
        let path = script.path.clone();
        if script.is_dir {
            let children = script.children.clone();
            menu = menu.submenu(script.label.clone(), window, cx, move |menu, w, cx| {
                script_menu(menu, view.clone(), &children, w, cx)
            });
        } else {
            menu = menu.item(
                PopupMenuItem::new(script.label.clone()).on_click(move |_, w, cx| {
                    let _ = view.update(cx, |this, cx| {
                        this.action(Action::RunScript(path.clone()), w, cx)
                    });
                }),
            );
        }
    }
    menu
}
pub(super) fn background_menu(mut menu: PopupMenu, view: WeakEntity<Filespace>) -> PopupMenu {
    use CommandId::*;
    for command in [
        NewFolder,
        NewFile,
        NewFromTemplate,
        Paste,
        OpenTerminal,
        Refresh,
        AddBookmark,
        Properties,
    ] {
        menu = menu.item(command_item(view.clone(), command));
    }
    menu = menu.separator();
    for command in [
        ViewDetails,
        ViewList,
        ViewGrid,
        ViewTree,
        ViewColumns,
        SortByName,
        SortBySize,
        SortByModified,
        SortByType,
        GroupNone,
        GroupByType,
        GroupByDate,
        GroupBySize,
        ToggleHidden,
        ToggleExpand,
        SaveFolderView,
        SaveFolderViewTree,
        ResetFolderView,
    ] {
        menu = menu.item(command_item(view.clone(), command));
    }
    menu
}
