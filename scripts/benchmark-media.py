#!/usr/bin/env python3
"""Repeat identical media browsing cycles in egui and GPUI; measure natural RAM retention.

Read-only media workload. Uses isolated app profiles and muted playback. Desktop windows
must remain unobscured and receive no user input during a run. No OS cache flushing,
allocator trimming, or GPU-memory claims. See docs/media-benchmark.md.
"""
import argparse
import csv
import hashlib
import importlib.util
import json
import os
import platform
from pathlib import Path
import statistics
import subprocess
import tempfile
import time

spec = importlib.util.spec_from_file_location("memory", Path(__file__).with_name("compare-memory.py"))
mem = importlib.util.module_from_spec(spec)
spec.loader.exec_module(mem)
AUDIO = {".mp3", ".flac", ".ogg", ".opus", ".wav", ".m4a", ".aac"}
VIDEO = {".mp4", ".mkv", ".webm", ".mov", ".avi", ".m4v"}


def process_tree(pid):
    found, pending = set(), [pid]
    while pending:
        current = pending.pop()
        if current in found:
            continue
        found.add(current)
        for task in Path(f"/proc/{current}/task").glob("*/children"):
            try:
                pending.extend(map(int, task.read_text().split()))
            except (FileNotFoundError, ProcessLookupError, PermissionError):
                pass
    return found


def sample(pid):
    values = {}
    for child in process_tree(pid):
        try:
            values[child] = mem.memory(child)
        except (FileNotFoundError, ProcessLookupError, PermissionError):
            pass
    if pid not in values:
        raise RuntimeError("Application exited during sampling")
    return {"time": time.monotonic(), "main": values[pid],
            "tree": {key: sum(v[key] for v in values.values())
                     for key in ("rss_mib", "pss_mib", "uss_mib", "swap_mib")},
            "cpu": {str(p): v["cpu_seconds"] for p, v in values.items()},
            "processes": len(values)}


def workload(folder, names, empty, output, cycles, dwell_ms, recovery):
    commands, phases = ["ViewGrid", "wait_ms:3000"], []
    def mark(name, expected):
        path = output / (name + ".json")
        phases.append({"name": name, "path": str(path), "location": str(expected)})
        commands.append("report:" + str(path))
    mark("baseline", empty)
    for cycle in range(1, cycles + 1):
        prefix = f"cycle-{cycle}"
        commands.extend(["open_dir:" + str(folder), "wait_ms:1500"])
        mark(prefix + "-loaded", folder)
        # Two complete down/up sweeps of 8,000 logical pixels in each direction.
        for _ in range(2):
            for delta in (-400, 400):
                for _ in range(20):
                    commands.extend([f"scroll:{delta}", "wait_ms:80"])
        mark(prefix + "-scrolled", folder)
        commands.extend(["ToggleInspector", "play"])
        for mode in ("Waveform", "Spectrogram"):
            commands.append("AudioView" + mode)
            for name in names:
                commands.extend(["select:" + name, f"wait_ms:{dwell_ms}"])
            mark(prefix + "-" + mode.lower(), folder)
        commands.extend(["pause", "ToggleInspector", "open_dir:" + str(empty), "wait_ms:250"])
        mark(prefix + "-left", empty)
        last = 0
        for seconds in recovery:
            commands.append(f"wait_ms:{(seconds - last) * 1000}")
            mark(f"{prefix}-recovery-{seconds}s", empty)
            last = seconds
    return commands, phases


def summarize(samples, marks, cycles, recovery):
    def at(name):
        stamp = marks[name]["time"]
        near = [s for s in samples if stamp - 1 <= s["time"] <= stamp]
        return statistics.median(s["tree"]["pss_mib"] for s in near)
    baseline = at("baseline")
    rows = []
    for cycle in range(1, cycles + 1):
        start = marks["baseline" if cycle == 1 else f"cycle-{cycle-1}-recovery-{recovery[-1]}s"]["time"]
        end = marks[f"cycle-{cycle}-left"]["time"]
        peak = max(s["tree"]["pss_mib"] for s in samples if start <= s["time"] <= end)
        retained = at(f"cycle-{cycle}-recovery-{recovery[-1]}s")
        excess = peak - baseline
        rows.append({"cycle": cycle, "baseline_pss_mib": baseline, "peak_pss_mib": peak,
                     "recovered_pss_mib": retained, "retained_above_baseline_mib": retained - baseline,
                     "released_from_peak_mib": peak - retained,
                     "released_peak_growth_percent": 100 * (peak - retained) / excess if excess > 1 else None,
                     "recovery_pss_mib": {str(t): at(f"cycle-{cycle}-recovery-{t}s") for t in recovery}})
    # Count only CPU deltas for PIDs present in successive samples; short-lived helpers
    # can escape sampling, so this is explicitly a lower-bound estimate.
    cpu = sum(max(0, right["cpu"][p] - left["cpu"][p])
              for left, right in zip(samples, samples[1:]) for p in left["cpu"].keys() & right["cpu"].keys())
    return {"cycles": rows, "sampled_cpu_seconds_lower_bound": cpu,
            "peak_process_count": max(s["processes"] for s in samples),
            "retention_growth_first_to_last_mib": rows[-1]["recovered_pss_mib"] - rows[0]["recovered_pss_mib"]}


def run(binary, folder, names, output, args):
    output.mkdir(parents=True)
    empty = output / "empty"
    empty.mkdir()
    config = output / "config"
    config.mkdir()
    (config / "config.json").write_text(json.dumps({"show_inspector": False, "show_diagnostics": False,
        "inspector_keep_playing": True, "inspector_audio_view": "Waveform", "show_hidden": False,
        "animations": True, "scroll_speed": 1.0, "inspector_size": 420.0}))
    commands, phases = workload(folder, names, empty, output, args.cycles, args.dwell_ms, args.recovery)
    (output / "workload.json").write_text(json.dumps({"commands": commands, "phases": phases}, indent=2))
    if args.dry_run:
        return None
    env = dict(os.environ, FILESPACE_CONFIG_DIR=str(config), FILESPACE_COMMANDS="",
               FILESPACE_COMMANDS_JSON=json.dumps(commands), FILESPACE_BENCHMARK="1")
    for key in ("FILESPACE_SCREENSHOT", "FILESPACE_EXIT", "FILESPACE_TIMING"):
        env.pop(key, None)
    samples, marks = [], {}
    with (output / "app.log").open("w") as log, (output / "samples.jsonl").open("w") as raw:
        proc = subprocess.Popen([str(binary), str(empty)], env=env, stdout=log, stderr=log)
        try:
            deadline = time.monotonic() + 120 + args.cycles * (70 + len(names) * args.dwell_ms / 500 + args.recovery[-1])
            while len(marks) < len(phases):
                if time.monotonic() > deadline:
                    raise RuntimeError("Benchmark timeout; see app.log")
                row = sample(proc.pid)
                samples.append(row)
                raw.write(json.dumps(row) + "\n")
                raw.flush()
                for phase in phases:
                    path = Path(phase["path"])
                    if phase["name"] in marks or not path.exists():
                        continue
                    try:
                        data = json.loads(path.read_text())
                    except json.JSONDecodeError:
                        continue
                    if data["location"] != phase["location"] or data.get("filter", ""):
                        raise RuntimeError("Workload diverged (possibly desktop input); discard this run")
                    marks[phase["name"]] = {"time": row["time"], "snapshot": data}
                    print(output.name, phase["name"], f"PSS {row['tree']['pss_mib']:.1f} MiB", flush=True)
                time.sleep(args.interval)
            result = {"binary": str(binary), "marks": marks, "summary": summarize(samples, marks, args.cycles, args.recovery)}
            (output / "result.json").write_text(json.dumps(result, indent=2))
            return result
        finally:
            proc.terminate()
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def main():
    p = argparse.ArgumentParser(description=__doc__)
    p.add_argument("--music", type=Path, default=Path.home() / "Music", help="Folder of audio files")
    p.add_argument("--videos", type=Path, default=Path.home(), help="Direct video files in this folder")
    p.add_argument("--egui", type=Path, default=Path("target/release/filespace"))
    p.add_argument("--gpui", type=Path, default=Path("target/release/filespace-gpui"))
    p.add_argument("--trials", type=int, default=3)
    p.add_argument("--cycles", type=int, default=3)
    p.add_argument("--files", type=int, default=12)
    p.add_argument("--dwell-ms", type=int, default=1200)
    p.add_argument("--recovery", type=int, nargs="+", default=[5, 15, 30])
    p.add_argument("--interval", type=float, default=.25)
    p.add_argument("--output", type=Path)
    p.add_argument("--dry-run", action="store_true", help="Write real-file manifests/workloads without opening apps")
    args = p.parse_args()
    if min(args.trials, args.cycles, args.files, args.dwell_ms) < 1 or args.interval <= 0 or not args.recovery or args.recovery != sorted(set(args.recovery)) or args.recovery[0] < 1:
        p.error("counts must be positive; recovery times must be positive and strictly increasing")
    output = (args.output or Path(tempfile.mkdtemp(prefix="filespace-media-benchmark-"))).resolve()
    output.mkdir(parents=True, exist_ok=True)
    cases = []
    for label, folder, extensions in [("music", args.music, AUDIO), ("videos", args.videos, VIDEO)]:
        folder = folder.resolve()
        files = sorted((f for f in folder.iterdir() if f.is_file() and f.suffix.lower() in extensions), key=lambda f: f.name)
        if not files:
            p.error(f"No {label} files in {folder}")
        # Evenly spaced samples cover the folder rather than only its first page.
        selected = [files[round(i * (len(files)-1) / max(1, min(args.files, len(files))-1))] for i in range(min(args.files, len(files)))]
        cases.append((label, folder, [f.name for f in selected]))
    manifest = {"cases": [{"name": label, "folder": str(folder), "files": [{"name": n, "bytes": (folder/n).stat().st_size, "mtime_ns": (folder/n).stat().st_mtime_ns} for n in names]} for label, folder, names in cases],
                "system": {"platform": platform.platform(), "display": {k: os.environ.get(k) for k in ("XDG_SESSION_TYPE", "DISPLAY", "WAYLAND_DISPLAY")}},
                "settings": vars(args).copy(), "scope": "Process-tree PSS/USS/RSS; host RAM, excludes VRAM. Natural cache retention, not forced flushing.",
                "binaries": {label: {"path": str(binary.resolve()), "sha256": hashlib.file_digest(binary.open('rb'), 'sha256').hexdigest()} for label, binary in [("egui", args.egui), ("gpui", args.gpui)]}}
    (output / "manifest.json").write_text(json.dumps(manifest, indent=2, default=str))
    rows = []
    for trial in range(args.trials):
        editions = [("egui", args.egui.resolve()), ("gpui", args.gpui.resolve())]
        if trial % 2:
            editions.reverse()
        for case, folder, names in cases:
            for edition, binary in editions:
                result = run(binary, folder, names, output/f"{case}-{edition}-{trial+1}", args)
                if result:
                    for row in result["summary"]["cycles"]:
                        rows.append({"case": case, "edition": edition, "trial": trial+1, **row})
    if rows:
        with (output / "comparison.csv").open("w") as f:
            writer = csv.DictWriter(f, fieldnames=list(rows[0]))
            writer.writeheader()
            writer.writerows(rows)
        medians = []
        for case in sorted({r["case"] for r in rows}):
            for edition in ("egui", "gpui"):
                for cycle in range(1, args.cycles + 1):
                    group = [r for r in rows if (r["case"], r["edition"], r["cycle"]) == (case, edition, cycle)]
                    entry = {"case": case, "edition": edition, "cycle": cycle, "trials": len(group)}
                    for key in ("baseline_pss_mib", "peak_pss_mib", "recovered_pss_mib", "retained_above_baseline_mib", "released_from_peak_mib"):
                        entry[key] = statistics.median(r[key] for r in group)
                    medians.append(entry)
        with (output / "medians.csv").open("w") as f:
            writer = csv.DictWriter(f, fieldnames=list(medians[0]))
            writer.writeheader()
            writer.writerows(medians)
        print(json.dumps(medians, indent=2))
    print(f"{'Prepared workloads' if args.dry_run else 'Results'}: {output}")


if __name__ == "__main__":
    main()
