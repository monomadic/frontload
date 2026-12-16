# History

Completed tasks, newest first. Numbers are those from [TASKS.md](TASKS.md) and
are never reused.

---

### 18. Report duration mismatches as warnings — `done` (2026-12-05)

Check media, edited track and movie durations and report their values and
timescales without blocking publication.

### 17. Cross-check sample tables in finished movies — `done` (2026-12-05)

Check timing coverage, sample-description references and sync sample numbering
without reading media payloads. Fixture tests include signed composition offsets,
all-intra MOV and unknown sample-entry types.

### 16. Standalone output chunk validator — `done` (2026-12-04)

Read-only API and CLI check chunk extents across tracks and multiple media
boxes. This supplies the single-file part of task 4. Rewrite comparisons and
timing tables remain open.

### 1. Scaffold the crate — `done` (2026-09-04)
Cargo project, four-module skeleton (`boxes`, `tables`, `rewrite`, `verify`),
manifest, and README.

Decisions made here, recorded because they shaped everything after:

- **Build on `mp4-atom`, do not write a box parser.** It is actively
  maintained, deliberately semantics-free, and already models unrecognised
  boxes as `Any::Unknown(FourCC, Vec<u8>)` with a matching encode path — which
  is exactly the primitive this crate needs and the thing most MP4 libraries
  lack.
- **The gap this crate fills is offset fixup, not parsing.** `mp4-atom` will
  not do it; `mp4ameta` does, but bound to an iTunes audio-tagging API whose
  atom tree stops at `stsd → mp4a`. Nothing in Rust combines the two.
- **Name.** `moover` (available on crates.io; `boxcar`, `porter`, `graft`,
  `ballast` and `plumb` are all taken). It names the hard part — moving `moov`
  and everything after it — rather than the format, which matters because the
  box-level approach covers HEIF/AVIF too.
- **Verification is part of the contract, not a debug aid.** Measured: a file
  with every chunk offset shifted by 8 bytes still parses, still reports a
  correct 20.000 s duration and stream list, and decodes zero of 500 frames.
  Shifting one chunk leaves 499 frames decoding — structurally invisible, and
  caught only by the chunk-overlap invariant. Both numbers are reproducible
  from `tests/fixtures/breakstco.py`.
- **Measured data loss in the incumbent.** ffmpeg 8.1.2, `-map 0 -c copy`, on a
  file with a `tmcd` track and an Adobe XMP `uuid`: the remux fails outright on
  the timecode track, and the XMP is silently dropped even when it succeeds.
  That pair is the crate's reason to exist.

Carried in the fixture generators written while establishing the above:
`breakstco.py` (offset corruption, both whole-file and single-chunk) and
`deinterleave.py` (each track's chunks relocated into one contiguous block).
