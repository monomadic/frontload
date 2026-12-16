# moover

**Copy and remux MOV/MP4 files without losing metadata or unknown track data.**

Rewriting an MP4 — retagging it, moving `moov` to the front, re-interleaving it
— normally means handing it to a general-purpose tool that rebuilds the file
from the parts it understands and silently discards the rest. `moover` moves
only what it must move, patches the offsets that describe the media, and
carries everything else across byte for byte, including boxes it has never
heard of.

## The problem

Every widely used remuxer is a *reconstructor*: it parses a file into its own
model, then writes a new file out of that model. Anything the model has no slot
for does not survive the round trip. This is not a bug in those tools; it is
what "remux" means for them. It is simply the wrong shape for the job of
copying a file and keeping it.

Measured against ffmpeg 8.1.2, on a file carrying a timecode track, Apple
`com.apple.quicktime.*` keys, a `udta`, and an Adobe XMP packet in a top-level
`uuid` box:

| what the file carried | after `ffmpeg -i in.mp4 -map 0 -c copy out.mp4` |
|---|---|
| video, audio | preserved |
| `com.apple.quicktime.*` keys | preserved |
| container/track `creation_time` | preserved |
| **timecode (`tmcd`) track** | **the remux fails outright** — `Could not find tag for codec none in stream #2` |
| **Adobe XMP in a top-level `uuid`** | **silently dropped** |

Drop `-map 0` to get past the timecode failure and the XMP is still gone. The
same shape of loss reaches any box outside the muxer's vocabulary: a camera
vendor's private box, a `uuid` from a spec revision newer than the tool, a
sidecar track it has no writer for. What makes it dangerous is that the result
looks perfect — right duration, right streams, plays fine — and the loss is
only visible if you knew to look for the thing that is missing.

## What moover does instead

- **Unknown boxes are cargo.** Only boxes that actually change are re-encoded.
  Everything else round-trips untouched, with no requirement that this crate
  understand it.
- **Offsets are fixed up, and then proven.** Growing a box inside `moov` shifts
  every byte of media after it, and `stco`/`co64` hold absolute file offsets.
  `moover` patches them and then re-reads the result to check the fixup landed,
  before anything replaces the original.
- **Verify, then swap.** A rewrite that cannot be shown to have preserved the
  box inventory, the track and sample counts, and the durations is discarded,
  leaving the original byte-for-byte intact.

### Why the verification is not paranoia

A botched offset fixup fails quietly, because `mdat` has no framing — no sync
markers, no length prefixes. The sample tables are the only index into it, so
wrong offsets do not raise an error, they hand the decoder arbitrary bytes.
Measured on a 20-second H.264/AAC file with 998 chunks:

| chunk offsets shifted | parses | duration | streams | frames decoded |
|---|---|---|---|---|
| none (control) | yes | 20.000 s | video+audio | 500 |
| +8, every chunk | yes | 20.000 s | video+audio | **0** (4,737 decoder errors) |
| +300000, every chunk | yes | 20.000 s | video+audio | **0** (283 decoder errors) |
| +4096, **one chunk** | yes | 20.000 s | video+audio | **499** (7 decoder errors) |

Every row reports the correct duration and stream list, because `moov` is
intact — the pointers are broken, not the description. The last row is the one
that matters: it looks entirely healthy and plays with a glitch.

Two cheap invariants catch all of them without decoding anything, and
`moover::verify` enforces both:

- **Nothing points past EOF** — `max(chunk_offset + chunk_bytes)` must lie
  inside the file. Catches the whole-file shifts.
- **No chunk byte ranges overlap** — chunks partition the media, so two chunks
  claiming the same bytes means an offset is wrong. On the single-chunk case
  above: 4 overlapping ranges, against 0 for the control.

## Scope

MP4 and MOV are the same problem. ISO BMFF is derived from QuickTime, and the
rewriter works on the box tree rather than on semantics, so `.mp4`, `.mov`,
`.m4a`, `.m4v` and the other ISO BMFF descendants (HEIF/HEIC/AVIF) come along
for free. The real differences are a compatibility shim, not a fork: `meta` is
a FullBox in ISO BMFF and a plain container in QuickTime, and `ftyp` is
optional in classic MOV.

Not a muxer, not a demuxer, not a transcoder. The media payload is moved, never
rewritten.

## Layers

| | |
|---|---|
| [`mp4-atom`](https://crates.io/crates/mp4-atom) (dependency) | the wire format: box headers, typed boxes, and `Any::Unknown(FourCC, Vec<u8>)` for everything else |
| `moover::boxes` | locating boxes and their byte extents, plus the QuickTime/ISO-BMFF differences |
| `moover::tables` | the sample tables — `stsc`, `stco`/`co64`, `stsz`, `stts`, `stss` — as chunk offsets, byte extents and presentation times |
| `moover::rewrite` | resize a box, recompute the shift, patch every chunk offset, preserve every unknown box |
| `moover::verify` | prove nothing was lost before the result replaces the original |

## Prior art

Two crates each solve half of this and neither combines them:

- [`mp4-atom`](https://crates.io/crates/mp4-atom) is the right box layer and
  already preserves unknown atoms, but is deliberately semantics-free — it will
  happily write a file whose `stco` entries all point into the wrong place.
- [`mp4ameta`](https://crates.io/crates/mp4ameta) does implement chunk-offset
  fixup, but welded to an iTunes audio-tagging API whose modelled atom tree
  stops at `stsd → mp4a`: no `stss`, no `elst`, no `uuid`, no video sample
  entries, no sidecar tracks.

Outside Rust the same operation lives inside GPAC, Bento4, ExifTool and
mutagen — each time reimplemented, each time bound to its host tool.

## Validate a finished output

Run `cargo run --bin moover-validate -- export.mov [more.mp4 ...]` or call
`moover::verify::validate_output(path)`. The command reports track, chunk and
sample counts per file and exits unsuccessfully if any file fails. It reads
sample tables and skips media payloads. Each indexed chunk must fit in a
single `mdat` and nonempty chunks must be disjoint across all tracks.
The check covers self-contained, unfragmented movies with `stsz` sizes and
`stco` or `co64` offsets. It checks sample counts in `stts` and optional `ctts`,
`stsc` description references against `stsd`, and optional `stss` sample
numbers for range and strict ordering. It does not check decoding, timestamp values, source equivalence
or metadata preservation. A wrong offset into unused but in-bounds media can pass.

Duration discrepancies appear in `Report::warnings` and on the CLI’s stderr.
They do not fail validation. Media duration is checked against the decode-time
table; track presentation uses the sum of edit segment durations (including
empty edits and dwells), or the sample duration rescaled to movie time when
unedited. Either adjacent tick is accepted for fractional conversions.
Movie duration is compared with the longest calculated track presentation.
Unspecified header durations are skipped.

## Status

Early. Nothing is stable. See [TASKS.md](TASKS.md).

## License

MIT OR Apache-2.0
