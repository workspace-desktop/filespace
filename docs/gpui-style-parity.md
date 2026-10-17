# GPUI shell styling — 2026-10-12

The egui edition is the visual reference for this pass.

- Panes touching the top edge place their actual tabs and one new-tab button in the window header. Horizontal split ratios align those tab strips with their file panes; lower split panes keep local tab bars. The menu remains immediately before the window controls. New-tab and close-pane buttons target the pane containing the button, even when another pane has focus.
- The folder toolbar has a compact breadcrumb field, view-mode menu, bookmark button where space permits, and folder-options menu. Home ancestors are collapsed, and the active folder can truncate rather than pushing controls out of the pane. Ctrl+L and double-clicking the path field open location editing.
- The footer uses a visible rounded filter field and compact matching Phosphor icons. Selection size and separate folder/file counts replace the old combined item sentence. Panes narrower than 560 logical pixels put counts on a second row, preserving at least 120 pixels for the filter.
- Grid cards have spacing and rounded selection backgrounds closer to egui. Hover no longer replaces a selected background.
- The colour bridge converts premultiplied egui colours to straight RGBA for GPUI. This fixes the overly dark selection and hover colours rather than substituting different theme colours.

Validation: all 246 GPUI unit tests pass, including a regression for translucent theme colours. The native app was inspected with the actual Pictures folder and all seven items selected at viewport widths of 824, 1000 and 1400 logical pixels. The filter and selection/count labels remained readable in the two-row narrow footer and the single-row wide footer. The isolated inspector-layout/zoom check also passes. These changes are in the GPUI release binary; update with `./packaging/install-gpui.sh` and restart the app.

## Divider and header follow-up

- Sidebar, inspector and split dividers paint a one-point rule with a seven-point invisible resize target. The inspector no longer adds a second border.
- Empty titlebar space above the inspector and sidebar supports window dragging and double-click maximization. The redundant inspector spacer row is removed; controls retain their own actions.
- Breadcrumbs share one background. The current folder uses medium-weight text instead of a highlight stretched across the remaining path field. At minimum pane widths, the current folder takes priority over ancestor crumbs.
- The filter input is centered inside its 28-point field without extra vertical input padding.
- The shell keeps rounded corners when snapped or maximized, matching the requested egui styling. Fullscreen remains square.

Follow-up validation: 246 GPUI tests passed (10 ignored), release build passed, and native X11 screenshots were checked at 824/1000-point widths and with a horizontal split at 1400 points. The isolated inspector layout/zoom check passed under X11; the Wayland automation run timed out without producing a report. Physical titlebar dragging and divider resizing remain unverified in this automation environment.

## Tabs in the window header

Top-edge pane tab strips now render directly in the window titlebar, replacing the separate title/new-tab row. Stacked lower panes retain local tab strips; side-by-side top panes share the titlebar in the same proportions as their content. Each pane has one new-tab button, and split-close/new-tab actions explicitly target that pane. The inspector begins at toolbar height without an empty tab spacer. A nested-split regression test brings the GPUI suite to 247 passing tests (10 ignored).

Native X11 screenshots confirmed one tab strip per pane in stacked and mixed three-pane layouts, including multiple tabs in both top panes. Release build and isolated inspector sizing/zoom validation also passed after this change.
