# Site screenshots

The screenshots in `site/img/` are real captures of the release build, taken against a
generated demo home (the egui app driven by its built-in `COCKPIT_SCREENSHOT`
automation). They are not AI-generated and contain no user files.

```sh
cargo build --release
sh scripts/site-screenshots/make-demo-home.sh   # builds /tmp/cockpit-demo/home/demo
sh scripts/site-screenshots/shot.sh hero "" "ToggleSidebar,ViewDetails,select:Pictures,OpenInSplitRight,wait:20,ViewGrid,select:Iceland,OpenItem,wait:30,select:DSC_041.jpg,ToggleInspector,wait:60"
magick /tmp/cockpit-demo/shots/hero.png -quality 90 site/img/hero.webp
```

`make-demo-home.sh` also seeds bookmarks so the sidebar's Drives section (which lists the
machine's real mounts) stays below the fold. Requires ImageMagick, ffmpeg and
unprivileged user namespaces.
