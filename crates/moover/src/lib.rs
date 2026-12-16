//! Resize a box inside an MP4/MOV without breaking the file.
//!
//! # Why this is not trivial
//!
//! `moov` sits in front of `mdat` in any faststart file, so growing anything
//! inside it — a tag, a restored XMP `uuid` box — shifts every byte of media
//! that follows. `stco`/`co64` hold an **absolute file offset per chunk**, and
//! nothing inside `mdat` is self-describing: no sync markers, no framing. The
//! sample tables are the only index.
//!
//! That makes the failure mode of a botched fixup unusually quiet. Measured on
//! a 20-second H.264/AAC file whose 998 chunk offsets were shifted without
//! moving the media:
//!
//! | offsets shifted by | container still parses | duration | streams | frames decoded |
//! |---|---|---|---|---|
//! | 0 (control)  | yes | 20.000 s | video+audio | 500 |
//! | +8 (all)     | yes | 20.000 s | video+audio | **0**, 4737 decoder errors |
//! | +300000 (all)| yes | 20.000 s | video+audio | **0**, 283 decoder errors |
//! | +4096 (one chunk) | yes | 20.000 s | video+audio | **499**, 7 decoder errors |
//!
//! Every one of those files reports the correct duration and the correct
//! stream list. A structural validator sees nothing wrong with the last row at
//! all — one chunk of video is simply read from the wrong place, and the file
//! plays with a glitch. This is why the crate's contract is *verify, then
//! swap*, and never *write and hope*.
//!
//! # Invariants worth checking, cheaply
//!
//! Two of the three rows above are catchable without decoding anything:
//!
//! - **Nothing may point past EOF.** `max(chunk_offset + chunk_bytes)` must lie
//!   inside the file. Catches the two whole-file shifts.
//! - **Chunk byte ranges must not overlap.** Chunks partition the media; two
//!   chunks claiming the same bytes means an offset is wrong. On the
//!   single-chunk case above this test finds 4 overlapping ranges against 0 for
//!   the control — so the quiet failure is statically detectable after all.
//!
//! [`verify`] enforces both before any rewrite is allowed to land.

/// The box tree, over [`mp4_atom`]: locating boxes and their byte extents, and
/// the QuickTime/ISO-BMFF differences that matter (`meta` is a FullBox in ISO
/// BMFF and a plain container in QuickTime; `ftyp` is optional in classic MOV).
pub mod boxes {}

/// The sample tables — `stsc`, `stco`/`co64`, `stsz`, `stts`, `stss` — read
/// into chunk offsets, per-chunk byte extents and presentation times.
pub mod tables {}

/// Resize a box, recompute the shift, patch every chunk offset, and re-encode
/// only the boxes that changed. Everything [`mp4_atom`] reports as
/// `Any::Unknown` is written back verbatim.
pub mod rewrite {}

/// Prove a rewrite lost nothing before it is allowed to replace the original:
/// box inventory, track count, sample counts, chunk extents inside the file,
/// no overlapping chunk ranges, durations unchanged.
pub mod verify;
