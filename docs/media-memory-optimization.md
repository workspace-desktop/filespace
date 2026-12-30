# Real-media memory comparison — 2026-10-11

Measured the two Filespace implementations on this machine, then optimized the higher-memory egui edition. This is an implementation comparison, not a general ranking of egui and GPUI.

## Controlled workload

16 release-build runs: two trials for each combination of edition, original/candidate build, and media folder. Each trial contains two browse/preview/recovery cycles. Alternate trials reverse build and edition order. No builds or separate performance probes ran alongside these measurements.

- Music: `~/Music/Album`.
- Videos: MP4 files directly in `~`.
- Scroll the folder grid down and up; select four evenly spaced filenames, exercise waveform and spectrogram previews with 1.2-second dwell times, close the inspector and navigate to an empty folder.
- Sample process-tree memory every 250 ms, including helper processes. Recovery is measured at 5 and 15 seconds. PSS apportions shared host memory; GPU VRAM is excluded.
- No forced allocator trimming, app-cache purge, or OS-cache flush.

## Results and accepted changes

Values below are medians of two trials, in MiB PSS. Each trial contributes its maximum peak and its last-cycle recovery at 15 seconds.

| Workload | Edition | Original peak | Candidate peak | Original recovery | Candidate recovery |
| --- | --- | ---: | ---: | ---: | ---: |
| Music | egui | 405.9 | 363.5 | 279.0 | 250.0 |
| Videos | egui | 675.8 | 532.5 | 363.8 | 307.5 |
| Music | GPUI | 350.2 | 337.8 | 219.3 | 214.3 |
| Videos | GPUI | 547.4 | 468.6 | 238.6 | 280.9 |

Accepted for egui:

1. Store desktop and fallback font data behind shared `Arc`s instead of copying the font-file bytes into each composed font definition. The font files and appearance are unchanged. Baseline PSS fell by about 30 MiB.
2. Limit the embedded software video decoder to four threads. Automatic threading on this 24-logical-CPU machine can retain many full-resolution decode frames even though the inspector displays a smaller output. Preview dimensions are unchanged.

Together, egui video peak fell 21.2%, and final retained memory fell 15.5%. Music peak and retained memory each fell about 10.4%. Sampled CPU time was approximately unchanged for music (8.6 seconds) and fell from 27.8 to 26.4 seconds for videos.

**Rejected for GPUI:** the same decoder-thread limit lowered video peak but increased median retained RAM by 17.7%. Final GPUI keeps automatic decoder threading. Its candidate numbers above must not be described as the shipped result.

## Limits

There are only two trials per combination, and retention varies substantially. The egui video candidate peak range was 491.9–573.0 MiB, versus 667.2–684.5 originally. Recovery ranges were 279.6–335.3 versus 360.5–367.0 MiB. Full ranges for every row are in the JSON summary.

The music workload still retained about 49 MiB more after cycle two than cycle one in egui, with or without these changes. This work reduces baseline and video memory; it does not establish that every cache releases promptly or fix a proven leak. Longer runs are needed to distinguish a warm-cache plateau from continued growth.

Sampled cumulative CPU time is a lower bound for short-lived helpers. It is not a scrolling FPS score or an audible playback-start latency measurement. These runs do not establish a change in either of those metrics.

## Reproduction and evidence

See [benchmark instructions](media-benchmark.md) and [machine-readable medians and ranges](media-benchmark-results.json). The experimental candidate used four decoder threads in both editions; the final source applies this only in egui.

## Validation

Both release binaries built successfully. The unit suites passed (241 egui and 244 GPUI tests), and all four Python benchmark tests passed. The real embedded-player control test passed. An additional optimized-build test with `~/sample.mp4` delivered 300 preview frames in five seconds (59.9 FPS) using four decoder threads; the playback clock stayed current. This measures player texture production, not the complete UI presentation pipeline. An initial debug-build cadence run was slow, so cadence must be tested with `cargo test --release`.

The built applications are `target/release/filespace` and `target/release/filespace-gpui`. This benchmark task does not replace the installed launchers automatically; use the packaging install scripts to update those.

A final GPUI confirmation run with automatic decoder threading completed both video cycles: peak PSS 557.8 MiB, final recovery 263.3 MiB, and cycle-to-cycle recovery growth 6.3 MiB. This single run is a functional/configuration confirmation, not a replacement for the two-trial comparison; the variation reinforces the need for repeated retention measurements. See [final validation](benchmarks/final-gpui-validation.json).
