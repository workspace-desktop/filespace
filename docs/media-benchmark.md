# Media browsing and memory reclamation benchmark

The same workload runs in the release egui and GPUI editions with fresh, isolated
profiles. Music comes from `~/Music`; videos are selected
from files directly in `~` (override with `--music` and `--videos`). Nothing in those
folders is modified. Playback is muted.

Build both editions first:

```sh
cargo build --release --features gpui-ui --bins
```

Prepare and inspect the exact workload without opening windows:

```sh
python3 scripts/benchmark-media.py --dry-run --trials 1 --output /tmp/filespace-bench-plan
```

Short smoke comparison (validates execution, not long-term retention):

```sh
python3 scripts/benchmark-media.py --trials 1 --cycles 1 --files 2 --dwell-ms 500 --recovery 2 5
```

Full comparison:

```sh
python3 scripts/benchmark-media.py --trials 3 --cycles 3 --output /tmp/filespace-media-results
```

Allow roughly an hour for the full run, depending on decoding and directory load
latency. Leave the desktop idle with the benchmark windows visible. Other apps can
remain open, but do not type, click, resize, minimize, or cover the benchmark windows.
Desktop focus behavior has interfered with previous automation runs. The runner
rejects unexpected location/filter changes, but cannot detect every outside input.
These runs are not a background benchmark while you work.

## Workload

For each folder, trial order alternates egui-first and GPUI-first. Each trial starts
in an empty temporary folder. Each of three cycles:

1. Enters the target folder in grid view and allows its listing to settle.
2. Scrolls 8,000 logical pixels down and back up twice, using 400-pixel steps.
3. Opens the inspector and selects up to 12 files evenly spaced across the sorted
   media names, spending 1.2 seconds on each with waveform, then spectrogram mode.
   For videos these modes do not produce audio plots: the workload exercises the
   same embedded video player twice.
4. Pauses playback, closes the inspector, and navigates back to the empty folder.
5. Samples recovery after 5, 15, and 30 seconds before repeating.

Commands use wall-clock waits, not frame counts. Each frontend still has its own
render/input scheduling; actual phase durations are recorded in result markers.
All files in the folder participate in browsing/thumbnails, including non-media
files; only the sampled media files participate in inspector selection. The manifest
records selected filenames, sizes, modification times, binary hashes and settings.
The initial empty-folder baseline is not a cold-start/disk-I/O measurement. Subsequent
trials benefit from OS and persistent thumbnail caches. We do not clear those caches.

## Measurements and interpretation

Every 250 ms the runner records `/proc` memory counters for the app and its currently
live descendants, including FFmpeg helpers. Main-process and combined process-tree
numbers are kept separately. **Use combined PSS as the primary comparison**: RSS
summed across processes double-counts shared pages. USS records private resident RAM.
Neither includes dedicated GPU VRAM. System filesystem cache is not separately
attributed. Short-lived helpers can escape between samples, so peaks are sampled
peaks, not exact maxima.

`medians.csv` compares the editions using medians across trials for each folder and
cycle. `comparison.csv` contains every individual trial/cycle, with:

- Peak process-tree PSS while browsing and previewing.
- PSS after each recovery interval.
- Retained PSS above the original empty-folder baseline.
- Memory released from the peak and percentage of peak growth released. The
  percentage is omitted when growth is at most 1 MiB; it is not clamped, so negative
  values expose memory that continued growing after leaving the folder.

Each trial's `result.json` also reports first-to-last cycle retention growth, sampled
CPU-seconds (a lower bound for transient helpers), and app snapshots with logical
content/cache estimates. `samples.jsonl` preserves all main/tree memory measurements
and per-PID CPU samples. `workload.json` records the exact commands and phase markers.
Take medians across trials for each case, edition and cycle; do not combine music and
video peaks into one score.

Retained memory is **not automatically a leak**. Allocators and thumbnails may keep
reusable memory. Retention that rises in cycle 1 and then levels off is different from
steady growth on every repeat. Compare both retained RAM and CPU cost: aggressive
cache eviction can lower idle RAM while making the next browse more expensive.
This benchmark observes natural release; it does not call `malloc_trim`, clear app
caches, or drop OS caches to manufacture a lower number. It does not claim scrolling
FPS or audible startup latency from these memory measurements.

## Comparing a change against saved builds

Keep copies of both original release executables before changing code. After building
the modified versions, use the same prepared media manifest for both:

```sh
python3 scripts/compare-media-builds.py \
  --manifest /tmp/filespace-bench-plan/manifest.json \
  --before-dir /path/to/original-binaries \
  --after-dir target/release \
  --trials 2 --cycles 2 \
  --output /tmp/filespace-paired-results
python3 scripts/summarize-media-builds.py /tmp/filespace-paired-results
```

The original-binaries directory must contain `filespace` and `filespace-gpui`.
The paired runner reverses both build and edition order in alternate trials, verifies
that the selected media have not changed, and records executable hashes. Its current
comparison preset uses 1.2-second file dwell times and recovery checks at 5 and 15
seconds. Do not build software or run other performance probes alongside the timed
workloads. A peak summary uses each trial's maximum across its cycles; the recovery
summary uses the final cycle, giving each trial equal weight.
