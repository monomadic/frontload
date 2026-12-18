# Independent container fixtures

Run `cargo test -p frontload --test corpus` with FFmpeg, ffprobe and MKVToolNix
on PATH. This generates MP4 and Matroska inputs and compares packet counts
from ffprobe before and after each copy. The MP4 receives an opaque top-level
box and 100 edits after a combined chapter, track and title edit.
The separate mp4_copy suite covers a metadata edit above the 32-bit offset boundary.

For local source media set these environment variables to existing files and run
`cargo test -p frontload --test corpus -- --ignored --nocapture`.
Only temporary outputs are written. Keep the originals outside Git.

| Variable | Source tested |
|---|---|
| FRONTLOAD_CAMERA | [Canon 6D MVI_9114](https://samples.ffmpeg.org/mov/canon_6d/mvi_9114.mov), SHA-256 a2d509db112f78808e94b8be67e65759d02bd525144072d266cbdeff8a544b7a |
| FRONTLOAD_PHONE | iPhone 15 Pro recording |
| FRONTLOAD_QUICKTIME | Apple AVFoundation QuickTime passthrough export |
| FRONTLOAD_RESOLVE | DaVinci Resolve Studio UHD ProRes HQ render |

Generate the Apple QuickTime sample on macOS with a fresh output path.

```sh
ffmpeg -f lavfi -i testsrc2=s=160x90:r=24:d=3 -c:v libx264 seed.mp4
swift scripts/quicktime-fixture.swift seed.mp4 quicktime.mov
```

All four local inputs passed copy, inventory, packet, duration and independent
ffprobe stream type and packet count checks. The Apple sample exercises AVFoundation,
without automating the QuickTime Player UI.
