# Frontload on SMB

Run `python3 scripts/storage-bench.py /Volumes/Tower` on macOS with Python 3, Cargo
and FFmpeg with libx264 installed. Use `--count 10 --runs 1` for a smoke test.
The harness generates local inputs, normalizes their layout, creates a temporary
directory on the selected volume and removes it after the run. Only those temporary
copies are edited. Timing uses the release build.

## Tower rerun after closing MKV writers before validation

The median checked MKV copy took **1.273 s**, down from **3.665 s** in the
paired baseline. That puts MKV within 3% of MP4 throughput on this run. Adding a
subtitle took **1.263 s**, down from **4.227 s**.

| Operation | Baseline median | Fixed median | Change |
|---|---:|---:|---:|
| Checked MKV copy | 6.48 MiB/s | 18.65 MiB/s | 2.88× throughput |
| Add one MKV subtitle track | 4,226.967 ms | 1,262.716 ms | 70.1% less time |
| Checked MP4 copy, unchanged code | 17.99 MiB/s | 19.17 MiB/s | 6.5% higher throughput |

Both runs used the same generated inputs and the same benchmark harness. The
baseline used the library at `9a35cf6`. The second build changed the MKV writer
lifetime only. In both MKV paths the writer now syncs and closes before the
structural validator opens the new file. All packet and inventory checks remain.
The baseline ran first. Network and caching effects can vary between trials.

An earlier alternating test on the same share timed the first verification
separately. Its median fell from 2,399 ms to 24 ms when the writer closed before
validation. The outputs were byte-identical. The exact SMB caching mechanism
was not measured.

### Matched runs on 2026-12-19

Each row gives all three timings in milliseconds, in run order. MP4 and MKV
inputs were 24,944,269 and 24,899,246 bytes respectively. The original fixture
and timing details are below.

| Operation | Baseline | Fixed |
|---|---|---|
| MKV checked copy | 4231.905 / 3665.089 / 3245.050 | 1283.345 / 1273.116 / 885.210 |
| MKV subtitle insertion | 4018.941 / 4836.261 / 4226.967 | 1262.716 / 1479.914 / 1209.364 |
| MP4 checked copy | 1760.943 / 1322.035 / 954.899 | 899.143 / 1241.080 / 1245.540 |
| MKV filesystem copy and sync | 2605.691 / 1856.540 / 2144.084 | 2109.961 / 2192.573 / 2212.534 |
| MP4 filesystem copy and sync | 2650.515 / 2377.289 / 1983.747 | 1794.615 / 2441.495 / 2565.005 |

After the independent verification of each checked MKV copy, the harness times
`subtitles::add` on that copy. It inserts one SubRip cue from 1 to 2 seconds.
The timer includes internal packet checks, validation and replacement. A separate
read then checks cue count, text and timing. All six subtitle checks passed.
All twelve additional copy verifications reported zero differences.

### Other fixed-build measurements

| Operation | MP4 | MKV |
|---|---|---|
| Read all tags, ms | 18.129 / 5.987 / 4.144 | 20.681 / 6.554 / 9.168 |
| First seek per open, ms | 6.051 / 0.057 / 0.063 | 75.176 / 0.097 / 0.094 |
| Journaled title edit, ms | 334.527 / 408.723 / 338.065 | 410.838 / 329.625 / 251.181 |
| Additional verification, ms | 18.601 / 22.390 / 22.417 | 23.182 / 24.304 / 23.232 |
| Verifier peak RSS, bytes | 2211840 / 2293760 / 2293760 | 2752512 / 2605056 / 2605056 |

The fixed build scanned 1,000 files in 34.832, 32.799 and 32.910 seconds.
The median was 30.4 files/s, close to the original 30.5 files/s. Only the fixed
build ran the full folder scan in this comparison.

## Original Tower measurements

Three sequential trials over SMB on 2026-12-19. Each format contained the same
30 seconds of synthetic 1280 × 720 H.264 video at 25 fps with a keyframe each second.
The MP4 was 24,944,269 bytes and the MKV was 24,899,246 bytes. Times include opening
files. No caches were cleared, and metadata reads preceded seeks. First refers to
the first trial after staging each file. These results describe one client and share.

| Operation | MP4, ms in run order | MKV, ms in run order |
|---|---|---|
| Read all tags | 22.617 / 0.084 / 4.418 | 30.866 / 0.085 / 0.150 |
| Open and read a midpoint keyframe | 12.450 / 0.060 / 0.074 | 76.239 / 0.093 / 0.094 |
| Set title with journaling | 355.037 / 350.973 / 342.979 | 226.985 / 282.889 / 394.340 |
| Filesystem copy and sync | 1698.917 / 2226.009 / 2116.134 | 1622.103 / 1717.953 / 2002.743 |
| Frontload checked copy | 916.253 / 1066.102 / 1419.784 | 3528.620 / 3736.431 / 3559.908 |
| Additional verification | 26.481 / 20.498 / 21.745 | 24.514 / 21.237 / 73.508 |

The seek stops at compressed packet delivery. Decoding and display are outside the
measurement. The edit includes the public setter, recovery, validation and journal
syncs. The separate planning and read-back checks are outside that timer. All edits
used journals with 4,348 MP4 or 16,643 MKV logical patch bytes per edit.

| Median input throughput | MP4 | MKV |
|---|---:|---:|
| Filesystem copy and sync | 11.24 MiB/s | 13.82 MiB/s |
| Frontload checked copy | 22.31 MiB/s | 6.67 MiB/s |

The filesystem operation ran first each time. Copy implementations and cache state
differ. Each Frontload timing includes its built-in preservation check. A separate
verification immediately followed in a fresh process. All six comparisons had zero
differences. Peak resident bytes for those verifier processes were 2,244,608 /
2,162,688 / 2,195,456 for MP4 and 2,424,832 / 2,424,832 / 2,441,216 for MKV,
measured using macOS getrusage. See [long-file results](verification.md) for
a packet-count stress test.

### Original folder scans

The benchmark creates 500 files per format from two normalized three-second
160 × 90 fixtures. Each timed pass lists the same directory and serially probes
all 1,000 paths, requiring a duration for every file. Fixture creation and cleanup
are excluded.

The three passes took 34.576, 32.771 and 32.594 seconds. The median was 32.77 ms
per file, or 30.5 files per second. Repeat scans remained close to the first pass
even though repeatedly opening a single file was much faster. The benchmark
does not isolate directory enumeration, per-file opens or SMB round trips.
