# frontload

One codebase for reading and writing MKV, WebM, MP4 and MOV, with the index and spare room
reserved at the front of every file it writes. See [POLICY.md](POLICY.md) for the rules.

```rust
use frontload::{check, probe};

let info = probe(path)?;           // container, and duration (None when unknown or 0)
let report = check(path)?;         // every policy rule the file breaks
let diff = frontload::verify::verify(source, copy)?;   // did the copy keep every packet and tag?
frontload::mkv::write_plan(&edit_plan)?;              // a tag edit that survives a power cut
frontload::mp4::copy::copy(src, dst, Default::default())?; // lossless copy, moov in front
frontload::mkv::copy::copy(src, dst, Default::default())?; // lossless copy, Cues in front
frontload::tags::set_common(path, &Names::default(), "title", "A title")?; // every tag system
frontload::chapters::set_marks(path, &marks)?;           // MKV chapters, or chpl + a chapter track
```

`frontload::inplace` makes small edits safe. On APFS it clones the file, edits the clone and
renames it over the original, so a failure leaves the file fully old or fully new. Elsewhere
(exFAT, SMB, NFS) it saves the old bytes to a hidden journal beside the file first, and
`inplace::recover` puts them back after a failure.

`frontload::mp4::copy` copies an MP4 or MOV file without remuxing: every box but the `moov` and
padding is carried byte for byte, chunk offsets are corrected (and widened to `co64` past 4 GiB),
and the `moov` goes in front with spare room after it. Fragmented files come out as normal ones.
Each copy is checked with `verify` before it is kept.

`frontload::mkv::copy` does the same for MKV and WebM: clusters are carried byte for byte, the
`Cues` and tags move in front of them with spare room after, and a file without `Cues` gets them,
one for the first video keyframe in each cluster. Files with an unknown Segment size or a
Segment cut short are refused; those are repairs.

`frontload::tags` reads every tag system (Matroska SimpleTag, QuickTime `mdta`, iTunes `ilst`,
QuickTime `udta` text, XMP and ID3) into one list, each tag with the bytes it was stored as, and
writes `mdta`, `ilst`, `udta` and Matroska tags. A change that fits the spare room is written
in place; one that does not goes through a checked copy that replaces the file. `Names` maps
common names such as `title` to each system's keys.

`frontload::chapters` reads Matroska chapters (editions, nesting and UIDs included), the MP4
`chpl` list and QuickTime chapter tracks, and writes them back: MP4 and MOV get both forms, with
the chapter track's samples in the spare room after the `moov`. `Chapters::marks` is the flat
view most apps want.

`frontload::subtitles` lists every subtitle track, picture formats included, and reads text
tracks (SubRip, WebVTT and ASS in MKV; timed text and WebVTT in MP4) as cues. It reads and writes
`.srt`, `.vtt`, `.ass` and `.ssa` files and converts between them; a converted cue keeps what it
was, so converting back restores ASS styling exactly. `subtitles::add` puts a sidecar's cues into a file as a
new track: timed text in an MP4 or MOV, in the room after the `moov` or through a checked copy;
SubRip, WebVTT or ASS in an MKV, through a checked copy whose clusters gain the new blocks at
their ends.

`frontload::tracks` sets any track's language, name, default and forced flags, reorders tracks,
and removes them from MP4 and MOV, all in one write that never touches the media. **Removal is logical.** The original samples
remain recoverable in the file and in ordinary copies. Do not use track removal for redaction.

`frontload::repair` diagnoses and repairs Matroska, MP4 and MOV files. Safe fixes (unknown Segment and cluster
sizes, a missing duration, a missing index) are always made; salvage fixes (a file cut short,
damaged stretches, clusters whose checksum fails) keep every complete block and are made only
when asked. For MP4 and MOV the safe fixes are an index at the end or in fragments, a duration of 0,
and HEVC tagged `hev1` when `hvc1` would do; a file cut short after its `moov` keeps the samples
that are there, and bytes after the last box are left out.

`frontload::convert` converts between Matroska and MP4/MOV without re-encoding: every video and
audio packet keeps its bytes, and the conversion checks it. Codec configuration, timing, language,
track names, text tags, the flat chapter list and text subtitles are translated. What the target
cannot hold goes to sidecars named after the new file: a track of its own (`film.2.fre.mka`,
`film.4.eng.sup`), the original subtitles when translating lost styling (`film.3.ger.ass`), and
attachments, chapter editions and targeted tags in `film.extra.mkv`. The new file gets a short manifest tag naming
its sidecars; converting it back reads them, so a file converted there and back has its tracks
in their places with their ids, its original subtitles, attachments, chapters and tags again.
Rotation, cover art (an MKV `cover.jpg` attachment), and E-AC-3 7.1 (dependent substreams) are
translated too. The repaired file is written in the policy layout and its packets checked. Every write recovers first, and `check`
reports a journal left behind.

Writers: `frontload::mkv::Writer` and `frontload::mp4::Writer`, each told ahead of time how long
the file will be (`Plan`) so the reserve fits.

## Editing transactions

Build an `edit::Changes` with tags, track changes and optional chapters. Call
`changes.plan(path)?` to preview the method, logical write bytes, estimated temporary
storage, front padding and warnings. Call `plan.apply()?` to publish once.
Planning recovers pending journals. Applying refuses stale plans. Allow extra disk space
for allocation and temporary journals. Editors using Frontload lock the source from
recovery through publication. Other software must cooperate with advisory locks.
Set `FRONTLOAD_SHARE` to a writable share directory when running the
`interrupted_share_write` test to exercise recovery on a network volume.

## Probe I/O

Run `cargo test -p frontload --test policy probe_read_budget -- --nocapture` to compare
logical reads for a probe and a full open on the same MKV and MP4 fixtures.
`probe::Measured` counts successful read calls, total bytes including repeated ranges,
and the highest exclusive end offset. The 4 KiB budget applies to the test fixtures.
Larger headers, fragment indexes and missing durations may require additional reads.
These counts do not predict physical network requests or elapsed time.

## Layout

| Path | What |
|---|---|
| `crates/frontload` | The crate apps depend on: policy writers, `probe`, `check`, `verify`, `inplace`. |
| `crates/media` | `craft-media`, forked from [storytold/craft-libs](https://github.com/storytold/craft-libs): the demuxers and muxers. Patched here for the policy; otherwise kept close to upstream. |
| `crates/fastmkv` | MKV tag, title and rotation edits in place, and `measure`; `frontload::mkv::edit`. A new `Tags` element goes into front padding when there is some. Folded in from monomadic/fastmkv with its history (`git subtree pull --prefix=crates/fastmkv`). |
| `crates/moover` | Structural validation of finished MP4/MOV output; `frontload::mp4::validate`. Folded in from monomadic/moover with its history (`git subtree pull --prefix=crates/moover`). |
| `crates/mp4tags` | tagform's `mdta` key writer; `frontload::mp4::tags`. |
| `crates/media-testkit`, `crates/testkit` | Test support for `crates/media`, from the same place. |

## Upstream

`crates/media` carries craft-media's own history: its 253 upstream commits, split out of
craft-libs with `git subtree`. `UPSTREAM` names the craft-libs commit the last sync reached. To
bring in later upstream changes:

```bash
scripts/sync-upstream
```

It merges craft-media's new upstream commits into `crates/media` as history, and applies the
test support crates' upstream diff as one commit. The first run clones craft-libs (blobless,
about ten minutes); every run spends a few minutes on the split. Conflicts with the policy
patches are left for you to resolve, as with any merge.

## License

MIT OR Apache-2.0, as upstream.

## Validation and benchmarks

- [Independent media fixtures and repeated edits](benchmarks/corpus.md)
- [Streaming verification time and peak memory](benchmarks/verification.md)
- [SMB folder scans, first seeks, edits and copies](benchmarks/storage.md)
