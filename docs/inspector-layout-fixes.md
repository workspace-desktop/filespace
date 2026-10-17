# Inspector and layout fixes — 2026-10-12

Both editions reserve 320 logical pixels for the file workspace when sizing the sidebar and right inspector, including restored panel sizes. A bottom inspector leaves 220 logical pixels for the workspace in egui; GPUI reserves space for its separate titlebar as well. Both windows now request an 800 × 480 minimum size. On GPUI the available side-panel sizes are recalculated during window resizing.

GPUI image behavior now uses a clipped canvas rather than a scroll container:

- Plain wheel scrolling zooms around the pointer, without requiring Ctrl.
- Dragging pans; double-click switches between Fit and 1:1.
- Fit centers the image. Actual size uses original image dimensions and display scaling, independently of the decoded preview resolution.
- The transparency checkerboard is confined to the image rectangle. Opaque JPEGs cover it completely.
- The overview tracks the visible image region and supports clicking to reposition.
- Larger previews can be decoded on zoom, capped at 4096 pixels as in the existing cache.

Folder media cards are enabled at the same 48-point icon threshold as egui and tucked behind the folder front. The running build showed previews for the user's Pictures subfolders. Floating GPUI windows use rounded corner surfaces and a transparent exterior; the app contents remain opaque. The styling follow-up also retains rounded shell corners when maximized or tiled; fullscreen stays square.

## Validation

Both release binaries build without the previous unused `Player::new` warning. Unit suites pass: 241 egui and 245 GPUI tests, including original-resolution/HiDPI image fit and pan bounds. `scripts/check-inspector-layout.py` creates an isolated config with oversized saved panels and a generated image, resizes the GPUI window, and checks preserved file width plus the fit-to-zoom transition. Run it with:

```sh
python3 scripts/check-inspector-layout.py
```

The fixture reported a 320-point file workspace at an 824 × 600 viewport. Sample reports are in `docs/validation/inspector-layout`.

Native window screenshots were inspected for the GPUI narrow layout, folder cards, opaque JPEG background and corners, and egui with oversized saved panels. X11 synthetic pointer input was not reliably delivered through the current desktop session, so the automated zoom check calls the same zoom-state method as the wheel handler. Physical wheel, drag, and double-click delivery remain unverified on this desktop; geometry and rendering were verified separately.

Builds are in `target/release`. Update installed launchers with `./packaging/install.sh` and `./packaging/install-gpui.sh`, then restart the applications.
