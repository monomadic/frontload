# Frontload on SMB

Run `python3 scripts/storage-bench.py /Volumes/Tower` on macOS with Python 3, Cargo
and FFmpeg with libx264 installed. Use `--count 10 --runs 1` for a smoke test.
The harness generates local inputs, normalizes their layout, creates a temporary
directory on the selected volume and removes it after the run. Only those temporary
copies are edited. Timing uses the release build.

## Tower measurements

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

## Folder scans

The benchmark creates 500 files per format from two normalized three-second
160 × 90 fixtures. Each timed pass lists the same directory and serially probes
all 1,000 paths, requiring a duration for every file. Fixture creation and cleanup
are excluded.

The three passes took 34.576, 32.771 and 32.594 seconds. The median was 32.77 ms
per file, or 30.5 files per second. Repeat scans remained close to the first pass
even though repeatedly opening a single file was much faster. The benchmark
does not isolate directory enumeration, per-file opens or SMB round trips.
