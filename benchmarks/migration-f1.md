# F1 dependency baseline

Use Frontload `dbe1025e56133c966b8ea282086ee75a2d8dcaed` for both clients.
The app revisions below precede the change. FilmCraft revisions remain pinned.

| Client | Baseline | FilmCraft | Previous fastmkv |
| --- | --- | --- | --- |
| Switchblade | 91f6ec8 | 2612079088c6 | sibling checkout 8998661e4ade |
| Abner | 70f2807 | 85543e2399c2 | dbcd85c93e14 |

Abner's processing crate and app tests also use the moover package from
this Frontload revision. Its src tree matches standalone moover 51e3be9130a7.
Keep these pins together when updating the integration.

## Fixture manifest

Generate fixtures in the owning suites. Run from each repository root with
FFmpeg, ffprobe and MKVToolNix installed and VideoToolbox available on macOS.

| Suite | Cases and checks |
| --- | --- |
| Switchblade sb-media, probe_mkv_matches_ffprobe | H.264, 10-bit HEVC, tags and rotation. Compare Meta fields with ffprobe and duration within 10 ms. |
| Switchblade sb-media, probe_mkv_measures_what_the_headers_leave_out | Zero Duration and void DefaultDuration. Recover two seconds and 25 fps from blocks. |
| Abner media_io and media_metadata | Matroska track tags, attachments, chapter targets, WebM Opus packets, title and rotation. Check movie validation, partial retention and duration warnings. |
| Abner pipeline, exports_record_their_pipeline_and_lineage | Read back global source and pipeline tags across two generations. |
| Frontload corpus, ffmpeg_and_mkvtoolnix | Independent reads after copy and repeated metadata edits, including an opaque MP4 box. |
| Frontload mp4_copy, offsets_past_4_gib_widen_the_chunk_tables | Exercise large offsets and chunk table widening. |

Run `cargo test --locked -p frontload -p fastmkv` here, `cargo test --locked
-p sb-media --lib` in Switchblade and `cargo test --locked --lib` in Abner.
See [corpus.md](corpus.md) for optional external producers. The F1 checks do
not establish parity for indexed inspection, reversible edits or playback.

## Sequential probe comparison

Use the same probescan example from Switchblade on both revisions. Copy
the example into the baseline checkout before building. Use one temporary
directory for both runs so the serialized source paths match. Generate once.

```sh
dir=$(mktemp -d)
ffmpeg -loglevel error -f lavfi -i testsrc=size=160x96:rate=25:duration=2 \
  -pix_fmt yuv420p -c:v libx264 "$dir/0.mkv"
for n in $(seq 1 99); do cp "$dir/0.mkv" "$dir/$n.mkv"; done
# Run from each checkout with label=before or label=after.
cargo run --locked -p sb-media --example probescan -- "$dir"/*.mkv \
  > "$dir/$label.jsonl" 2> "$dir/$label.log"
cmp "$dir/before.jsonl" "$dir/after.jsonl"
```

The example times only sequential probe calls and collection, excluding
serialization. Pass zero warms the files. Compare the median of passes 1–10.
These synthetic local copies do not measure cold storage, SMB, thumbnails
or concurrent folder ingest. Repeat those separately for F2.

## Results on 2026-12-19

All 100 serialized Meta records matched byte for byte. Median time per
100 files was 4.68 ms before and 4.28 ms after in the dev profile. The
runs were separate and other builds were active. Treat this as a smoke
test only. No speedup is established.

Both revisions passed the same 53 sb-media and 468 Abner library tests.
The consolidated processing validator passed the processing suite (39 tests).
Frontload and bundled fastmkv passed 171 tests. The optional external corpus
was not run.
