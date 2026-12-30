#!/usr/bin/env python3
"""Compare release editions under identical folders/configs on the current desktop.

Reports main-process RSS, PSS and USS (MiB) from /proc/PID/smaps_rollup. These are
host RAM measurements, not GPU VRAM. Samples begin after a configurable warm-up;
external helper processes are not included. Run several trials and compare medians.
"""
import argparse
import json
import os
from pathlib import Path
import shutil
import statistics
import subprocess
import tempfile
import time


def memory(pid):
    values = {}
    for line in Path(f"/proc/{pid}/smaps_rollup").read_text().splitlines():
        key, _, value = line.partition(":")
        if key in {"Rss", "Pss", "Private_Clean", "Private_Dirty", "Private_Hugetlb", "Swap"}:
            values[key] = int(value.split()[0]) / 1024
    stat = Path(f"/proc/{pid}/stat").read_text().rsplit(")", 1)[1].split()
    return {"rss_mib": values["Rss"], "pss_mib": values["Pss"],
            "uss_mib": sum(values.get(key, 0) for key in ("Private_Clean", "Private_Dirty", "Private_Hugetlb")),
            "swap_mib": values.get("Swap", 0),
            "cpu_seconds": (int(stat[11]) + int(stat[12])) / os.sysconf("SC_CLK_TCK"),
            "monotonic": time.monotonic()}


def measure(binary, folder, config, commands, warmup, seconds, output, label):
    config_dir = Path(tempfile.mkdtemp(prefix=f"config-{label}-", dir=output))
    if config:
        shutil.copy2(config, config_dir / "config.json")
    else:
        (config_dir / "config.json").write_text("{}\n")
    env = dict(os.environ, FILESPACE_CONFIG_DIR=str(config_dir), FILESPACE_COMMANDS=commands)
    for key in ("FILESPACE_SCREENSHOT", "FILESPACE_EXIT", "FILESPACE_TIMING"):
        env.pop(key, None)
    with (output / f"{label}.log").open("w") as log:
        proc = subprocess.Popen([str(binary), str(folder)], env=env, stdout=log, stderr=log)
        try:
            deadline = time.monotonic() + warmup
            while time.monotonic() < deadline:
                if proc.poll() is not None:
                    raise RuntimeError(f"{label} exited ({proc.returncode}); see {log.name}")
                time.sleep(.2)
            samples = []
            for _ in range(seconds + 1):
                if proc.poll() is not None:
                    raise RuntimeError(f"{label} exited during sampling; see {log.name}")
                samples.append(memory(proc.pid))
                time.sleep(1)
            elapsed = samples[-1]["monotonic"] - samples[0]["monotonic"]
            result = {"edition": label, "binary": str(binary), "folder": str(folder),
                      "commands": commands, "warmup_seconds": warmup, "samples": samples,
                      "median": {key: statistics.median(sample[key] for sample in samples)
                                 for key in ("rss_mib", "pss_mib", "uss_mib", "swap_mib")},
                      "cpu_percent_one_core": 100 * (samples[-1]["cpu_seconds"] - samples[0]["cpu_seconds"]) / elapsed}
            print(label, json.dumps(result["median"]), f"CPU {result['cpu_percent_one_core']:.2f}%", flush=True)
            return result
        finally:
            proc.terminate()
            try:
                proc.wait(5)
            except subprocess.TimeoutExpired:
                proc.kill()
                proc.wait()


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("folder", type=Path)
    parser.add_argument("--egui", type=Path, default=Path("target/release/filespace"))
    parser.add_argument("--gpui", type=Path, default=Path("target/release/filespace-gpui"))
    parser.add_argument("--config", type=Path, help="Copy this config.json into each isolated profile")
    parser.add_argument("--commands", default="ViewDetails")
    parser.add_argument("--warmup", type=int, default=12)
    parser.add_argument("--seconds", type=int, default=10)
    parser.add_argument("--trials", type=int, default=3)
    parser.add_argument("--output", type=Path)
    args = parser.parse_args()
    if min(args.warmup, args.seconds, args.trials) < 1:
        parser.error("warmup, seconds and trials must be positive")
    if not args.folder.is_dir():
        parser.error("folder must exist")
    output = args.output or Path(tempfile.mkdtemp(prefix="filespace-memory-"))
    output.mkdir(parents=True, exist_ok=True)
    results = []
    for trial in range(args.trials):
        editions = [("egui", args.egui), ("gpui", args.gpui)]
        if trial % 2:
            editions.reverse()
        for label, binary in editions:
            results.append(measure(binary.resolve(), args.folder.resolve(), args.config, args.commands,
                                   args.warmup, args.seconds, output, f"{label}-{trial + 1}"))
    summary = {}
    for edition in ("egui", "gpui"):
        trials = [result for result in results if result["edition"].startswith(edition + "-")]
        summary[edition] = {key: statistics.median(result["median"][key] for result in trials)
                            for key in ("rss_mib", "pss_mib", "uss_mib", "swap_mib")}
        summary[edition]["cpu_percent_one_core"] = statistics.median(result["cpu_percent_one_core"] for result in trials)
        print(f"Median across trials ({edition}): {json.dumps(summary[edition])}", flush=True)
    report = {"units": "MiB", "scope": "main-process host RAM; excludes GPU VRAM and helper processes",
              "display": {key: os.environ.get(key) for key in ("XDG_SESSION_TYPE", "DISPLAY", "WAYLAND_DISPLAY")},
              "results": results, "summary": summary}
    (output / "results.json").write_text(json.dumps(report, indent=2) + "\n")
    print(f"Results: {output / 'results.json'}")


if __name__ == "__main__":
    main()
