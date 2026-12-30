#!/usr/bin/env python3
"""Compare original and modified release builds using the same saved media manifest."""
import argparse
import hashlib
import importlib.util
import json
import os
import platform
from pathlib import Path
import tempfile
from types import SimpleNamespace

spec = importlib.util.spec_from_file_location("benchmark", Path(__file__).with_name("benchmark-media.py"))
benchmark = importlib.util.module_from_spec(spec)
spec.loader.exec_module(benchmark)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--manifest", type=Path, required=True)
    parser.add_argument("--before-dir", type=Path, required=True)
    parser.add_argument("--after-dir", type=Path, default=Path("target/release"))
    parser.add_argument("--output", type=Path)
    parser.add_argument("--trials", type=int, default=2)
    parser.add_argument("--cycles", type=int, default=2)
    options = parser.parse_args()
    if min(options.trials, options.cycles) < 1:
        parser.error("trials and cycles must be positive")
    root = (options.output or Path(tempfile.mkdtemp(prefix="filespace-paired-"))).resolve()
    root.mkdir(exist_ok=True, parents=True)
    source = json.loads(options.manifest.read_text())
    args = SimpleNamespace(cycles=options.cycles, dwell_ms=1200, recovery=[5, 15], interval=.25, dry_run=False)
    builds = {"before": options.before_dir.resolve(), "after": options.after_dir.resolve()}
    manifest = {"cases": source["cases"], "settings": vars(args), "trials": options.trials,
                "system": {"platform": platform.platform(), "display": {k: os.environ.get(k)
                           for k in ("XDG_SESSION_TYPE", "DISPLAY", "WAYLAND_DISPLAY")}}, "binaries": {}}
    for variant, directory in builds.items():
        for edition, name in [("egui", "filespace"), ("gpui", "filespace-gpui")]:
            binary = directory / name
            with binary.open("rb") as file:
                digest = hashlib.file_digest(file, "sha256").hexdigest()
            manifest["binaries"][variant + "-" + edition] = {"path": str(binary), "sha256": digest}
    (root / "manifest.json").write_text(json.dumps(manifest, indent=2))
    results = []
    for trial in range(1, options.trials + 1):
        for case in source["cases"]:
            for entry in case["files"]:
                stat = (Path(case["folder"]) / entry["name"]).stat()
                if stat.st_size != entry["bytes"] or stat.st_mtime_ns != entry["mtime_ns"]:
                    raise RuntimeError("Media changed since manifest creation; prepare a new manifest")
            variants = ["before", "after"]
            editions = [("egui", "filespace"), ("gpui", "filespace-gpui")]
            if trial % 2 == 0:
                variants.reverse()
                editions.reverse()
            for variant in variants:
                for edition, name in editions:
                    label = f"{case['name']}-{variant}-{edition}-{trial}"
                    result = benchmark.run(builds[variant] / name, Path(case["folder"]),
                                           [f["name"] for f in case["files"]], root / label, args)
                    results.append({"case": case["name"], "variant": variant, "edition": edition,
                                    "trial": trial, **result})
                    (root / "results.json").write_text(json.dumps(results, indent=2))
    print(f"Controlled comparison complete: {root}")


if __name__ == "__main__":
    main()
