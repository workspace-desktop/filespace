"""Takes the pictures of the website, see README.md. usage: shots.py OUT [NAME…]"""

import glob, json, os, subprocess, sys, tempfile, time

H = "/home/demo"
out = os.path.abspath(sys.argv[1])
os.makedirs(out, exist_ok=True)


def tab(path, mode="Details", zoom=96.0, text="", flatten=False, key="Name", up=True):
    return {
        "location": H + path,
        "prefs": {
            "mode": mode,
            "sort": {"key": key, "ascending": up},
            "group": "None",
            "zoom": zoom,
            "free_placement": False,
        },
        "query": {
            "text": text,
            "flatten": flatten,
            "show_files": True,
            "show_folders": True,
            "types": None,
        },
        "locked": False,
    }


def panel(i, *tabs, active=0):
    return {"id": i, "tabs": list(tabs), "active": active}


def split(axis, ratio, a, b):
    return {"Split": {"axis": axis, "ratio": ratio, "a": a, "b": b}}


leaf = lambda i: {"Leaf": i}


def one(t):
    return {"root": leaf(1), "panels": [panel(1, t)], "focused": 1}


ICE = "/Pictures/Iceland"
SHOTS = {
    "hero": (
        dict(
            root=split("Horizontal", 0.53, leaf(1), leaf(2)),
            panels=[
                panel(1, tab("")),
                panel(2, tab("/Pictures", "Grid", 80.0)),
            ],
            focused=2,
        ),
        dict(
            show_sidebar=False,
            show_inspector=True,
            inspector_size=270.0,
        ),
        "drag:268:108:281:108,wait:20,click:700:690,wait:10,select:Northern lights.jpg,move:800:746",
    ),
    "inspect-image": (
        one(tab(ICE, "Grid", 128.0)),
        dict(show_inspector=True, inspector_size=420.0),
        "select:DSC_043.jpg",
    ),
    "inspect-audio": (
        one(tab("/Music")),
        dict(show_inspector=True, inspector_size=420.0),
        "select:Northern Line.mp3",
    ),
    "inspect-trim": (
        one(tab("/Videos")),
        dict(show_sidebar=False, show_inspector=True, inspector_size=560.0),
        "select:Aurora timelapse.mp4,wait:60,ToggleInspectorTrim,wait:60,trim_range:2.4:9.1",
    ),
    "inspect-tracker": (
        one(tab("/Music")),
        dict(show_sidebar=False, show_inspector=True, inspector_size=520.0),
        "select:Polar Night.mod,wait:60,click:875:70,wait:30,click:905:697,wait:30,move:300:600",
    ),
    "inspect-3d": (
        one(tab("/Projects/aurora/assets")),
        dict(show_inspector=True, inspector_size=420.0),
        "select:knot.glb",
    ),
    "inspect-font": (
        one(tab("/Downloads")),
        dict(show_inspector=True, inspector_size=420.0),
        "select:NotoSerifDisplay-Medium.ttf",
    ),
    "inspect-code": (
        one(tab("/Projects/aurora/src")),
        dict(show_inspector=True, inspector_size=460.0),
        "select:main.rs",
    ),
    "palette": (one(tab(ICE, "Grid", 128.0)), {}, "CommandPalette,wait:10,text:split"),
    "expand": (one(tab("")), {}, "ToggleExpand,wait:60,filter:jpg"),
    "workspace": (
        dict(
            root=split(
                "Horizontal", 0.5, leaf(1), split("Vertical", 0.5, leaf(2), leaf(3))
            ),
            panels=[
                panel(1, tab("")),
                panel(2, tab(ICE, "Grid", 96.0)),
                panel(3, tab("/Projects/website"), tab("/Projects/aurora"), active=1),
            ],
            focused=3,
        ),
        {},
        "select:README.md",
    ),
}
MARKS = [
    "/Projects/aurora",
    "/Projects/website",
    "/Projects/dotfiles",
    ICE,
    "/Pictures/Studio",
    "/Documents/Invoices",
]
# an empty place in the footer or header for the pointer, so that nothing looks hovered
POINTER = {
    "hero": "800:746",
    "inspect-trim": "300:600",
    "palette": "600:700",
    "workspace": "560:741",
}
run_dir = f"/run/user/{os.getuid()}"
xauth = [os.environ.get("XAUTHORITY"), *glob.glob(run_dir + "/.mutter-Xwaylandauth*")]
xauth = next(filter(None, xauth), None)
if not xauth:
    sys.exit("No GNOME session of this user is running, or it has no Xwayland")
env = dict(
    os.environ,
    HOME=H,
    XDG_RUNTIME_DIR=run_dir,
    DBUS_SESSION_BUS_ADDRESS=f"unix:path={run_dir}/bus",
    DISPLAY=os.environ.get("DISPLAY", ":0"),
    XAUTHORITY=xauth,
    XDG_CURRENT_DESKTOP="GNOME",
    XDG_SESSION_TYPE="x11",
    WINIT_X11_SCALE_FACTOR="1.33333",
    FILESPACE_MPV_AO="null",
    LANG="en_US.UTF-8",
)
# Without these, the program keeps everything in the demo home.
for name in ["WAYLAND_DISPLAY", "XDG_DATA_HOME", "XDG_CACHE_HOME", "XDG_STATE_HOME"]:
    env.pop(name, None)
for name in sys.argv[2:] or SHOTS:
    layout, cfg, steps = SHOTS[name]
    options = dict(
        appearance_version=1,
        show_sidebar=True,
        show_inspector=False,
        sidebar_width=188.0,
    )
    user = dict(
        schema_version=1,
        bookmarks=[dict(path=H + m) for m in MARKS],
        starred=[H + ICE, H + "/Projects/aurora"],
        recents=[],
        layouts={},
        folder_rules={},
    )
    with tempfile.TemporaryDirectory(prefix=f"shots-{name}-") as settings:
        for file, content in {
            "config.json": options | cfg,
            "session.json": dict(layout=layout),
            "userdata.json": user,
        }.items():
            with open(f"{settings}/{file}", "w") as f:
                json.dump(content, f)
        # The bars that show how large a folder is take their time to grow to their length.
        pointer = POINTER.get(name, "640:20")
        steps = f"wait:20,move:{pointer},wait:20,{steps},wait:120"
        e = env | dict(
            FILESPACE_CONFIG_DIR=settings,
            FILESPACE_COMMANDS=steps,
            FILESPACE_SCREENSHOT=f"{out}/{name}.png",
            FILESPACE_EXIT="1",
        )
        start = time.time()
        subprocess.run(["filespace"], env=e, cwd=H, timeout=75, check=True)
        print(f"{name}: {time.time() - start:.0f} s", flush=True)
