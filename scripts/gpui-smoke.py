#!/usr/bin/env python3
"""Exercise the native GPUI window without sending input to the user's desktop.

Requires a graphical session. Events are dispatched inside the app, and each scenario
uses a disposable config and filesystem. No changes are made to the user's settings.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import subprocess
import tempfile
import time


def run(binary, root, name, commands):
    report = root / f"{name}.json"
    report.unlink(missing_ok=True)
    env = dict(os.environ, FILESPACE_CONFIG_DIR=tempfile.mkdtemp(prefix=f"config-{name}-", dir=root),
               FILESPACE_COMMANDS=f"{commands},wait:10,report:{report}")
    with (root / f"{name}.log").open("w") as log:
        proc = subprocess.Popen([str(binary), str(root / "files")], env=env, stdout=log, stderr=log)
        try:
            deadline = time.monotonic() + 45
            while not report.exists():
                if proc.poll() is not None:
                    raise RuntimeError(f"{name}: app exited with {proc.returncode}; see {log.name}")
                if time.monotonic() > deadline:
                    raise RuntimeError(f"{name}: timed out; see {log.name}")
                time.sleep(.1)
            result = json.loads(report.read_text())
            print(f"CHECK {name}: {result}", flush=True)
            return result
        finally:
            proc.terminate()
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def check_short_clip_playback(binary, root):
    """EOF must not cancel the user's intent to audition subsequent selections."""
    files = root / "files"
    files.mkdir(parents=True, exist_ok=True)
    for name, duration in [("clip-a.wav", 0.3), ("clip-b.wav", 5)]:
        subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i",
                        "anullsrc=r=22050:cl=mono", "-t", str(duration), "-y",
                        str(files / name)], check=True)
    start = "ViewDetails,select:clip-a.wav,ToggleInspector,wait:25,ToggleInspectorKeepPlaying,play,wait:30"
    result = run(binary, root, "short-clip-ended", start)
    assert result["playback"]["eof"] and result["playback"]["playing"], result
    for name, switch in [("arrow", "key:down"), ("selection", "select:clip-b.wav")]:
        result = run(binary, root, f"short-clip-next-{name}", start + "," + switch + ",wait:20")
        assert result["cursor"].endswith("clip-b.wav"), result
        assert result["playback"]["playing"] and result["playback"]["position"] > 0, result
    for name, stop in [("pause", "pause"), ("disabled", "ToggleInspectorKeepPlaying")]:
        result = run(binary, root, f"short-clip-{name}", start + "," + stop + ",key:down,wait:20")
        assert not result["playback"]["playing"] and result["playback"]["position"] < .1, result


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--binary", type=Path, default=Path("target/debug/filespace-gpui"))
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    binary = args.binary.resolve()
    root = args.output or Path(tempfile.mkdtemp(prefix="filespace-gpui-smoke-"))
    root.mkdir(parents=True, exist_ok=True)
    files = root / "files"
    files.mkdir(exist_ok=True)
    (files / "folder").mkdir(exist_ok=True)
    (files / "folder" / "child.txt").write_text("child\n")
    for name in ["alpha.txt", "beta.txt", "gamma.txt"]:
        (files / name).write_text(f"{name}\nA plain text fixture.\n")
    result = run(binary, root, "selection", "ViewDetails,key:down,key:shift+down,key:ctrl+down")
    assert len(result["selection"]) == 2, result
    result = run(binary, root, "filter", "key:ctrl+f,text:alpha,key:escape")
    assert result["visible"] == 1, result
    result = run(binary, root, "create", "NewFolder,text:created-by-gpui,key:enter,wait:15")
    assert (files / "created-by-gpui").is_dir(), result
    result = run(binary, root, "rename", "select:beta.txt,key:f2,key:ctrl+a,text:renamed.txt,key:enter,wait:15")
    assert (files / "renamed.txt").is_file() and not (files / "beta.txt").exists(), result
    result = run(binary, root, "tree", "ViewTree,select:folder,key:right,wait:15")
    assert result["tree_rows"] == result["visible"] + 1, result
    result = run(binary, root, "tree-navigation", "ViewTree,select:folder,key:right,wait:15,key:right,key:left")
    assert result["cursor"].endswith("/folder") and len(result["selection"]) == 1, result
    result = run(binary, root, "escape-filter", "filter:alpha,key:escape,wait:5")
    assert result["filter"] == "" and result["visible"] > 1, result
    result = run(binary, root, "columns-preview", "ViewColumns,select:folder,wait:15")
    assert len(result["column_paths"]) == 2 and result["preview_entries"] == 1, result
    result = run(binary, root, "columns-navigation", "ViewColumns,select:folder,wait:15,key:right,wait:15,key:left,wait:15")
    assert result["location"] == str(files) and result["cursor"].endswith("/folder"), result
    result = run(binary, root, "close-split", "SplitRight,SplitBottom,ClosePanel,wait:10")
    assert result["panels"] == 2, result
    result = run(binary, root, "diagnostics", "ToggleDiagnostics,wait:30")
    assert result["diagnostics"], result
    result = run(binary, root, "workspace", "NewTab,SplitRight,SplitBottom,wait:10")
    assert result["panels"] == 3 and result["tabs"] == 4, result
    result = run(binary, root, "copy", "select:alpha.txt,key:ctrl+c,select:folder,key:enter,key:ctrl+v,wait:20")
    assert (files / "folder" / "alpha.txt").read_text() == (files / "alpha.txt").read_text(), result
    if shutil.which("ffmpeg"):
        check_short_clip_playback(binary, root)
        subprocess.run(["ffmpeg", "-loglevel", "error", "-y", "-f", "lavfi", "-i", "testsrc2=size=320x180:rate=24", "-t", "20", "-c:v", "libx264", "-pix_fmt", "yuv420p", str(files / "video-a.mp4")], check=True)
        shutil.copy2(files / "video-a.mp4", files / "video-b.mp4")
        result = run(binary, root, "media-playing", "ViewDetails,select:video-a.mp4,ToggleInspector,wait:35,play,ToggleInspectorKeepPlaying,key:down,wait:35")
        assert result["playback"]["loaded"] and result["playback"]["playing"] and result["playback"]["position"] > 0, result
        assert result["cursor"].endswith("video-b.mp4"), result
        result = run(binary, root, "media-paused", "ViewDetails,select:video-a.mp4,ToggleInspector,wait:35,play,ToggleInspectorKeepPlaying,pause,key:down,wait:35")
        assert result["playback"]["loaded"] and not result["playback"]["playing"], result
        subprocess.run(["ffmpeg", "-v", "error", "-f", "lavfi", "-i", "sine=frequency=440:duration=2", "-y", str(files / "audio.wav")], check=True)
        for mode in ["Waveform", "Spectrogram"]:
            result = run(binary, root, f"audio-{mode.lower()}", f"select:audio.wav,ToggleInspector,AudioView{mode},wait:50,seek:0.4,wait:15")
            assert result["audio_view"] == mode and result["audio_visual"]["ready"], result
            assert not result["playback"]["playing"] and abs(result["playback"]["position"] - .8) < .2, result
        result = run(binary, root, "audio-disable", "filter:,select:audio.wav,ToggleInspector,wait:30,AudioViewSpectrogram,AudioViewWaveform,AudioViewNone,wait:20")
        assert result["audio_view"] == "None" and not result["audio_visual"]["ready"] and result["playback"]["loaded"], result
    print(f"All GPUI smoke checks passed. Reports and fixtures: {root}")


if __name__ == "__main__":
    main()
