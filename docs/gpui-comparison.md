# GPUI comparison

Status: egui is the primary Filespace edition. GPUI remains an optional experimental
build for comparison; ongoing feature parity is not a release requirement. The
measurements below describe the builds at the time of testing.

Measured on 2026-10-11 using the release editions on this machine: AMD Ryzen 9
3900X, Linux 7.1.8-1-cachyos, GNOME Wayland. Each workload used three trials per
edition, alternating their order, fresh matching default profiles, an eight-second
warm-up and seven samples one second apart. Values below are medians of the trial
medians. Both windows requested 1200 × 760 logical pixels.

| Workload | Edition | RSS MiB | PSS MiB | USS MiB | CPU, one core |
| --- | --- | ---: | ---: | ---: | ---: |
| 10,000 files, Details | egui | 184.8 | 142.3 | 132.2 | 0.5% |
| 10,000 files, Details | gpui | 79.9 | 57.9 | 51.7 | 2.7% |
| 12 mixed entries, Grid + image inspector | egui | 185.9 | 142.9 | 132.7 | 0.3% |
| 12 mixed entries, Grid + image inspector | gpui | 79.8 | 56.9 | 50.3 | 2.0% |

GPUI used about 57% less resident host RAM in these two workloads. Its idle CPU
use was higher. RSS counts resident pages, PSS apportions shared pages between
processes, and USS counts pages private to the process. These figures exclude
GPU VRAM and helper processes; they are not a claim about total GPU/media costs
or about every folder and codec. No swap was reported in these runs. CPU figures
are short samples, not a controlled CPU benchmark.

Both applications share the file model, operations, search, decoding and media
services. GPUI renders the interface and text natively; the shared CPU texture
adapter still uses an egui context, without drawing egui frames. This is an
application comparison, not an isolated comparison of toolkit overhead.

The image workload used the generated `image0.png`, with Grid view and the
inspector open. The large-folder workload used 10,000 generated entries. Raw
samples and per-trial results are in [gpui-memory-results.json](gpui-memory-results.json).

Reproduce with:

```sh
cargo build --release --features gpui-ui --bins
python3 scripts/gen-testdata.py /tmp/filespace-compare --flat 10000 --deep 1000
python3 scripts/compare-memory.py /tmp/filespace-compare/flat \
  --commands ViewDetails --warmup 8 --seconds 6 --trials 3
python3 scripts/compare-memory.py /tmp/filespace-compare/mixed \
  --commands 'ViewGrid,select:image0.png,ToggleInspector' \
  --warmup 8 --seconds 6 --trials 3
```

## Validation

- Both release binaries build, with GPUI remaining an optional Cargo feature.
- egui unit/headless suite: 232 passed, eight ignored.
- GPUI unit/shared suite: 233 passed, eight ignored.
- Native desktop smoke: selection, filtering, create, rename, tree expansion,
  parent/child navigation, Escape, tabs/splits, clipboard copy, continued playback
  across files, and paused playback across files.
- Native player and preferences were checked visually. These checks do not replace
  testing every desktop integration against every installed external application.

Install the second launcher with `./packaging/install-gpui.sh`, or launch
`./target/release/filespace-gpui`. Its independent profile is
`~/.config/filespace-gpui`; the default egui profile remains `~/.config/filespace`.
