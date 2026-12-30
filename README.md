<p align="center"><img src="assets/banner-on-white.png" alt="frontload: index first, room to spare" width="100%"></p>

# frontload

One codebase for reading and writing MKV, WebM, MP4 and MOV, with the index and spare room
reserved at the front of every file it writes. See [POLICY.md](POLICY.md) for the rules.

```rust
use frontload::{check, probe};

let info = probe(path)?;           // container, and duration (None when unknown or 0)
// Matroska and WebM only. Bound the whole operation, including optional block reads.
let limits = frontload::mkv::Limits { bytes: 64 << 20, ranges: 512, measure_missing: true };
let scan = frontload::mkv::inspect(path, limits, || false)?;
let seconds = scan.metadata.duration.or(scan.measured.duration);
let report = check(path)?;         // every policy rule the file breaks
let diff = frontload::verify::verify(source, copy)?;   // did the copy keep every packet and tag?
frontload::mkv::write_plan(&edit_plan)?;              // a tag edit that survives a power cut
frontload::mp4::copy::copy(src, dst, Default::default())?; // lossless copy, moov in front
frontload::mkv::copy::copy(src, dst, Default::default())?; // lossless copy, Cues in front
frontload::tags::set_common(path, &Names::default(), "title", "A title")?; // every tag system
frontload::chapters::set_marks(path, &marks)?;           // MKV chapters, or chpl + a chapter track
frontload::subtitles::add(path, &subtitles::parse_file(srt)?, &opts)?; // a sidecar as a new track
frontload::tracks::change(path, &changes)?;              // language, name, flags, order, removal
let plan = edits.plan(path)?; plan.apply()?;             // tags, tracks and chapters in one write
frontload::repair::repair(src, dst, Default::default())?; // fix a broken file into a new one
frontload::convert::convert(src, dst, &Default::default())?; // MKV <-> MP4/MOV, no re-encoding
frontload::trim::hard(src, dst, (10., 20.), &Default::default())?; // only those seconds, no re-encoding
```

| Module | What it does |
|---|---|
| `inspect::indexed` | Explicit packet tables and chapters for MP4/MOV and MKV/WebM. Limits cover logical read calls and bytes. Index memory and blocking OS reads require separate caller safeguards. |
| `probe`, `check` | Container and duration from the first bytes; every policy rule a file breaks. |
| `verify` | Proves a copy kept every packet, tag and chapter. |
| `inplace` | Safe small writes: clone and rename on APFS, a journal elsewhere. |
| `mkv`, `mp4` | Policy writers, lossless copies (`mkv::copy`, `mp4::copy`), in-place edit plans. |
| `metadata` | Compare raw tag records with optional annotations. Resolve field values and edits with the explicit Tagform profile. |
| `tags` | Every tag system read into one list; Matroska, `mdta`, `ilst` and `udta` written. |
| `chapters` | Matroska chapters, MP4 `chpl` and QuickTime chapter tracks, read and written. |
| `subtitles` | Subtitle tracks and `.srt`/`.vtt`/`.ass` files: read, convert, extract, add. |
| `tracks` | Track language, name, default and forced flags, order and removal. |
| `edit` | Several kinds of edit planned and applied as one transaction. |
| `repair` | Diagnoses and fixes damaged or badly laid out files. |
| `trim`, `presentation` | Hard trims into a new file; soft trims, crops and rotation the file only describes. |
| `convert` | MKV to MP4/MOV and back, with sidecars for what the target cannot hold. |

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
and removes them from MP4 and MOV (removing one from MKV is refused for now), all in one write
that never touches the media. **Removal is logical.** The original samples
remain recoverable in the file and in ordinary copies. Do not use track removal for redaction.

`frontload::repair` diagnoses and repairs Matroska, MP4 and MOV files. Safe fixes (unknown Segment and cluster
sizes, a missing duration, a missing index) are always made; salvage fixes (a file cut short,
damaged stretches, clusters whose checksum fails) keep every complete block and are made only
when asked. For MP4 and MOV the safe fixes are an index at the end or in fragments, a duration of 0,
and HEVC tagged `hev1` when `hvc1` would do; a file cut short after its `moov` keeps the samples
that are there, and bytes after the last box are left out. The repaired file is written in the
policy layout and its packets checked. A pending journal requires recovery before a new review.

`repair::repair` publishes only when the byte comparison of stored metadata is complete
and equal. Otherwise `Error::Metadata` carries the report and leaves the destination absent.
Use `repair::stage(src, dst, options)?` to keep the checked copy private during review.
Inspect `review.metadata()` and call `review.restore(&["Segment/Tags[0]/Tag[0]".into()])?`
for a Matroska group, or `review.restore(&[])?` for all differing source groups.
Inspect the refreshed report. Use `review.publish()?` for a complete match.
Only `review.publish_reviewed()?` accepts remaining differences or incomplete coverage.
Dropping the review discards the copy. Publication needs hard-link support on the output volume.

For an existing copy, `metadata::restore(source, copy, groups)?` uses the same
checks as repair review. The result reports whether the file changed and includes
the remaining byte diff. The copy must be in the same container family.

* In Matroska, targets and all child tags travel together. Missing track UIDs,
  uncertain durations and unsupported targets block the replacement.
* For MP4 and MOV select a complete `meta` box such as `/moov[0]/udta[0]/meta[0]`
  or `/moov[0]/meta[0]`. Keep any track prefix from the diff. QuickTime text
  boxes and file XMP packets are separate groups. Select `/uuid[0]` only if
  the report identifies that occurrence as Adobe XMP. Selecting XMP replaces
  all properties in the packet. See [movie limits](TAGFORM-MIGRATION.md#m15-results).

A selected group cannot discard destination-only records. Other groups unique
to the copy remain visible in the diff. Publication requires the selected source
bytes, unchanged unrelated records and verification of the copy's packets.

`frontload::convert` converts between Matroska and MP4/MOV without re-encoding. Every video and
audio packet keeps its bytes, and the conversion checks that before it keeps the new file.
Timestamps are exact from MKV to MP4 and within 0.05 ms the other way.

- **Codecs:** H.264, HEVC, AV1, VP9, ProRes, MJPEG, APV and MPEG-4 Part 2 video; AAC, Opus,
  FLAC, MP3, PCM, AC-3 and E-AC-3 (7.1 included) audio.
- **Translated:** codec configuration, timing and start delays, colour and HDR metadata, pixel
  aspect, rotation, language, track names, text tags, cover art (an MKV `cover.jpg`
  attachment), the flat chapter list, and text subtitles. A timecode track becomes a `TIMECODE`
  tag.
- **Sidecars**, named after the new file, for what the target cannot hold: a track of its own
  (`film.2.fre.mka`, `film.4.eng.sup`), the original subtitles when translating lost styling
  (`film.3.ger.ass`), and attachments, chapter editions and targeted tags in `film.extra.mkv`.
- **Converting back:** a conversion that leaves sidecars writes a short manifest tag
  (`com.frontload.convert` or `FRONTLOAD_CONVERT`). Converting that file back reads the
  sidecars beside it and restores the tracks in their places with their ids and references,
  the original subtitles, attachments, chapters and tags.

Writers: `frontload::mkv::Writer` and `frontload::mp4::Writer`, each told ahead of time how long
the file will be (`Plan`) so the reserve fits.

## Comparing stored tags

`frontload::metadata::diff(source, copy)?` compares byte ranges in MP4/MOV
metadata boxes and Matroska tags and segment titles. Call `identical()` to
require complete coverage. Inspect `differences` for the paths and left/right
records. Each record has its stored bytes, offset and any associated key or
target. Call `annotation()` on demand for a display name and decoded value
where available. An unknown encoding still participates in the comparison.

Relocating intact records is harmless. Changes to record bytes, targeting,
duplicate occurrences and item order are reported. A partial MKV scan can
still find indexed tags after damage. Check `incomplete` before acting on
a missing record. An unreadable input or a selected box or element over
128 MiB returns an error. Use `verify` separately for packets and structural
inventory. The comparison never writes to either input.

## Movie layout and timestamps

`mp4::layout(path)` reports `FastStart`, `MoovAtEnd`, `Fragmented` or
`Inconclusive`. It checks top-level box order. Use `check` for layout policy
and `mp4::validate` for structural checks. `mp4::movie_times(path)?` reads
the raw creation and modification times from `mvhd` in seconds since
1904-01-01 UTC. Zero means unset.

## Tagform field edits

Use [`frontload::metadata::tagform`](crates/frontload/src/metadata/tagform.rs)
for Tagform’s field IDs, aliases and destinations. Callers of `frontload::tags`
keep their existing common names. The profile has no terminal or subprocess
dependency.

1. Read `Snapshot::read_with_native_xmp(path, provider)?` for scoped tags
   and file-wide `atoms` and `xmp` maps. Frontload decodes common movie
   properties. A `Provider` can supply unknown properties and uncommon
   format tags. Check `source.read_only()` before offering edits. A missing
   property reader for an unknown packet leaves `xmp` unset. The original
   `Snapshot::read` retains its provider-only movie property behaviour.
2. Use `lookup` and `dispute` to display values and disagreements. Check
   `conflicts` on staged fields. Create a [write plan](crates/frontload/src/metadata/write_plan.rs)
   with `tagform::WritePlan::new(&existing_xmp, &staged)` and keep it with
   the source through confirmation. For movies, pass
   `plan.movie_edit(&atoms, source.has_xmp_packet(), move_index)` by
   reference to `Source::preview_movie`. Use `mp4::layout(path).is_faststart()`
   to decide whether faststart needs an index move. A pending journal needs
   separate recovery. For Matroska, preview `plan.atoms()` and `plan.xmp()`
   with `Source::preview_matroska`.
3. For a staged edit, call `Source::begin_edit`. Use `Transaction::movie`
   or `Transaction::matroska` for native edits. A Matroska result of
   `false` means no change. Use `plan.rewrite_atoms()` for movie rewrites
   and remuxes to clear bookkeeping keys before applying edits.
   After an external movie remux, call
   `Transaction::restore_movie_times()` before any XMP work. This writes
   the source movie's two timestamps to the private copy's movie, track
   and media headers. Publication with `remux = true` checks them again.
   After a movie rewrite or external remux, call
   `Transaction::movie_xmp` with the property edits. An empty list restores
   the original packet unchanged. Use `movie_xmp_with` to supply a writer
   for custom properties. Call `tx.verify_metadata(&plan, provider)?` on
   the finished stage. This checks requested changes, deletions and
   retained XMP properties. With `Some(provider)` it also checks the
   provider's format tags. `Transaction::publish` checks the verified file
   revision, stored records and packets.
4. For an existing-key movie edit, call `Transaction::movie_in_place`
   instead of publishing by rename. It takes a custom XMP writer and a
   verification callback. Call `plan.verify(path, provider)` in the
   callback. Both receive only the private stage. Frontload
   journals the verified changes and updates the locked inode. The stage
   can require a full copy. The changed ranges have a 64 MiB budget.
   Use `inplace::recover_movie` explicitly after an interrupted operation.
   The older `Source::lock_in_place` only locks and provides no rollback.

`CloneSelection::changes` gives the field edits for each target.
`MatroskaConversion` reports metadata losses, writes mapped tags to a
separate output and checks layout. Use `MatroskaConversion::verify_metadata`
to check the mapped values. The client handles media copying,
stream losses, consent and final publication. To copy exact stored records,
use `metadata::diff` and `metadata::restore` for compatible Matroska,
MP4 or MOV groups.
See the [tested edit routes](TAGFORM-MIGRATION.md#m9-results) and the
[M10–M15 roadmap](TAGFORM-MIGRATION.md#roadmap-for-m10-through-m15) for
planned provider changes and shipped restoration support.

## Trims

A **soft trim** (`presentation::Edit::Trim`) keeps every packet; the file says where playback
starts and ends, and the trim can be widened or taken off. MP4 and MOV can say that. Matroska
cannot, and ordered chapters are no substitute: they take over the file's own chapters and many
players ignore them. `trim::soft_refusal` says why a file cannot take one.

A **hard trim** (`trim::hard`) writes a new file that holds only the range, in the same
container, without re-encoding. It starts on a keyframe, and ends on one or at the end.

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
| `crates/frontload` | The crate apps depend on: every module in the table above. |
| `crates/media` | `frontload-containers`, forked from the `craft-media` crate in [storytold/craft-libs](https://github.com/storytold/craft-libs): the demuxers and muxers. Patched here for the policy; otherwise kept close to upstream. |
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

### Progressive movie metadata

`inspect::movie_video_source` reads the first video description, rotation,
presentation duration, timing runs and sample byte totals under a logical
read budget. It skips media payloads and never builds a packet index.
Variable-size samples still require a linear scan of the size table.
The returned entry keeps codec configuration separate from container
colour declarations. Fragmented movies and multiple descriptions need
a caller-selected fallback. Use `inspect::movie_video` for a file path.
