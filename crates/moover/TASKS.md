# Tasks

Numbered for reference; **numbers are permanent**. When a task is finished,
move its entry to [HISTORY.md](HISTORY.md) keeping its number, and do not reuse
the number. New tasks always take the next free number.

Status: `todo` · `wip` · `blocked` · `done` (done entries live in HISTORY.md)

---

## Foundations

### 2. Box tree over `mp4-atom` — `todo`
Locate boxes by path, with byte extents, without interpreting them. Must expose
`Any::Unknown` untouched. Include the QuickTime/ISO-BMFF differences: `meta` is
a FullBox in ISO BMFF and a plain container in QuickTime (probe both and pick
whichever parses); `ftyp` is optional in classic MOV.
Blocks 3, 4, 5.

### 3. Sample table reader — `todo`
`stsc`, `stco`/`co64`, `stsz`, `stts`, `stss` → per-chunk file offset, per-chunk
byte extent, per-chunk presentation time, and sync-sample times. Handle the
fixed-size `stsz` form. `mp4doctor`'s Python probe is a working reference.
Blocks 4, 6.
Depends on 2.

### 4. Verify: the five invariants — `todo`
Implement the invariants in CLAUDE.md as a single `verify(original, candidate)`
entry point. Write this *before* the rewriter, so the rewriter is developed
against a check that already works.
Depends on 2, 3.

### 5. Unknown-box round trip — `todo`
Read a file and write it back unchanged; assert byte equality. This is the
crate's core promise and should be the first test that exists.
Depends on 2.

---

## The rewriter

### 6. Resize a box and patch chunk offsets — `todo`
The central operation. Grow or shrink any box, compute the resulting shift for
everything after it, and patch every `stco`/`co64` entry. Must promote `stco` to
`co64` when an offset crosses 4 GiB. Read `mp4ameta`'s `UpdateChunkOffsets` for
prior art before writing this.
Depends on 3, 4.

### 7. Atomic write and swap — `todo`
Sibling temp file, verify, restore mtime/atime and creation date, then rename.
Never modify the original until the verified replacement exists.
Depends on 4, 6.

### 8. Faststart: move `moov` ahead of `mdat` — `todo`
The other reason to shift offsets. Falls out of 6 almost for free, and gives
`mp4doctor` a reason to depend on this crate rather than shell out to ffmpeg.
Depends on 6.

---

## Test fixtures

### 9. Fixture-driven test suite — `todo`
Wire `tests/fixtures/*.py` into `cargo test`, generating inputs with ffmpeg at
test time (dev-dependency only). Each fixture must still parse and still report
the right duration — see `tests/fixtures/README.md`.
Depends on 5.

### 10. Fixtures for the remaining loss modes — `todo`
Generators exist for offset corruption and de-interleaving. Still needed:
truncated mid-`mdat`; random bytes appended after intact media (looks identical
to truncation to a naive parser, and must not be conflated); `-tag:v hev1`;
top-level `uuid` carrying XMP; a `tmcd` timecode track; a GoPro `gpmd`
telemetry track if a sample can be sourced.
Depends on 9.

---

## Consumers

### 11. `tagform` migration — `todo`
Replace `tagform`'s own MP4 writer with this crate. The driving requirement:
resizing `udta`/`ilst` must not corrupt chunk offsets, and must not drop the
boxes `tagform` does not model.
Depends on 6, 7.

### 12. `mp4doctor` probe replacement — `todo`
Replace the Python heredoc probe in `config/zsh/bin/mp4doctor` with a `mp4probe`
binary over this crate, emitting JSON. Removes the python3 dependency, gives
real types, and allows parallel scanning. Keep the `--state` word-plus-exit-code
contract that `media-audit` reads.
Depends on 3.

### 13. Parallel scanning — `todo`
Scans are I/O-latency-bound over SMB, not CPU-bound. Parallelise the header and
`moov` read across files. Do **not** parallelise full decodes — one ffmpeg
already saturates every core.
Depends on 12.

---

## Open questions

### 14. Rewrite boxes *inside* `moov`, not just at top level — `todo`
Restoring a `uuid` inside `moov` (as opposed to a top-level one) is the case
that needs the full resize-and-patch path. Confirm this is the same code path as
6 and not a special case.
Depends on 6.

### 15. Decide the `mdat` streaming strategy — `todo`
`mp4-atom` reads `Mdat` fully into memory. For multi-gigabyte files the media
must be streamed, not buffered. Determine whether its incremental API covers
this or whether the payload copy bypasses `mp4-atom` entirely.
Depends on 2.
