# Moving Tagform metadata handling into Frontload

**M1–M11 and M15 are complete. M12–M14 are [planned](#roadmap-for-m10-through-m15).**

Frontload handles metadata reads, edits, byte comparisons, raw restoration,
field clones and conversion mapping. Tagform still owns CLI policy,
provider commands and stream copying. See the
[public API](README.md#tagform-field-edits) and [tested limits](#m15-results).

Track implementation in [Frontload](TASKS.md#tagform-metadata-migration) and
[Tagform](https://github.com/monomadic/tagform/blob/main/TASKS.md#frontload-metadata-migration).
For each stage, land the library changes first, pin the
tested Frontload revision in Tagform, then record both commits and the
comparison results before advancing. M1 captures the baseline before any switch.

## Why a field layer is needed

Two generated files exposed different answers at Tagform `d9c3704` and
Frontload `4a2c2e7`. Keep these as regression cases.

| Input and operation | Observed with Frontload `tags::set_common` | Required through the shared field API |
| --- | --- | --- |
| MKV with only `Info/Title`, then change title | Common lookup initially found no title. Setting one added a `TITLE` tag alongside the old segment title. | Read the segment title first. Change it and remove competing global title spellings together. |
| MP4 with different `mdta` and XMP titles, then change title | Only the atom changed. Tagform still showed the old XMP title. | Show the disagreement, prefer nonempty XMP and update or clear both copies together. |

Frontload already includes Tagform's native writer in `crates/mp4tags` and
fastmkv in `crates/fastmkv`. Reuse those implementations and the transaction
machinery in [edit.rs](crates/frontload/src/edit.rs). Keep the existing
[raw tag API](crates/frontload/src/tags.rs) and its common-name defaults
compatible for current callers. Adoption by Switchblade and Abner is separate.

## Ownership and proposed API

| Frontload, under `frontload::metadata` | Tagform |
| --- | --- |
| Stable field IDs, value shapes, ordered aliases, target keys, validation and normalisation | Labels, controls, row order, profile visibility, configured choices and formatting |
| File snapshot, identity, source values, disputes, custom keys and edit eligibility | Selection, mixed values, merge, backfill, undo, imports, geocoding and renaming |
| Edit expansion, conflict detection, clone selection by ID, conversion mapping and verification | CLI parsing, label-to-ID lookup, exit codes, confirmation, queue and progress display |

Use an explicit Tagform profile so a caller choosing a generic comment or album
never inherits the URL or Channel rules accidentally. Keep presentation details
out of the library. The following operations describe the intended contract.

1. `read` returns a snapshot with provenance and a distinction between absent,
   unreadable and incomplete metadata. Retain raw types and scope alongside
   logical text and lists. An incomplete snapshot cannot authorize a write.
2. `preview` takes the snapshot, explicit set/clear operations and layout
   preference. Return changed keys, conflicts, method, reason, warnings,
   estimated bytes and remaining reserve. Omitted fields stay untouched.
3. `apply` validates the confirmed preview against the source under the writer
   lock. Return a fresh snapshot or a structured failure. A changed file,
   changed write method or changed loss report requires review.
4. `diff` compares the exact bytes of stored metadata records. Each difference
   can carry an optional annotation when a decoder recognises the record.
5. Raw cloning restores selected records from the source where the destination
   can represent them exactly. Tagform's existing field-based `clone` and
   conversion mapping still use the field rules for intentional translations.

## M1 — Establish the baseline

Record exact revisions, tool versions and fixture commands. Start with
[Tagform's generated fixtures](https://github.com/monomadic/tagform/blob/main/src/tags/fixtures.rs)
and Frontload's tag, conversion and verification tests. Capture the 25 fields
from `--print-schema`, single and mixed `--print-json`, clone dry runs and
conversion refusals. Compare semantic JSON after normalising temporary paths.
Record expected differences explicitly. Include the two failures above.

Use independent ffprobe and ExifTool reads alongside raw container assertions.
Use generated files and disposable copies only. Keep Tagform's real-media
mutation scripts out of unattended runs. Save a fresh offscreen form, mixed
selection and write preview using Tagform's pseudo-terminal harness.

## M1 results

Baseline inputs were Frontload `fece2c6`, Tagform `9f32f9c` and the Tagform
sibling fastmkv `8998661`. Tested with Rust 1.98.1, FFmpeg and ffprobe 9.0.2,
ExifTool 13.55 and MKVToolNix 102.0. The [fixture test](crates/frontload/tests/tagform.rs)
generates all four specimens. Run `cargo test --locked -p frontload --test tagform`.
Set `TAGFORM_M1_DIR` to a new directory to retain them and require all tools.
The [Tagform replay](https://github.com/monomadic/tagform/tree/main/tests/metadata)
runs the generator itself and checks the CLI against the recorded outputs.

| Specimen | Raw evidence | Tagform result |
| --- | --- | --- |
| `segment.mkv` | After a common-title edit, `Info/Title` is still “Segment title” and global `TITLE` is “New title”. | Shows “Segment title”. |
| `ocean.mp4` | ffprobe reads “New title” and ExifTool reads “XMP title”. The common-title edit preserved the original XMP packet byte for byte. | Shows “XMP title” and reports both the title and 4 vs 3 rating disputes. |
| `damaged.mkv` | A broken Cues header precedes readable trailing tags indexed by SeekHead. Safe repair refuses it. | Reads “Blue Bay”, Quality 5, two keywords and a custom key. |
| `salvaged.mkv` | All 24 blocks survived but the SimpleTags disappeared. The segment title survived. | Field cloning restores every displayed value. A second clone proposes no edits, yet ffprobe still finds no track `DURATION`. |

These are baseline observations. Raw API compatibility and field precedence
have separate tests. Keep the before/after salvage specimens for M3 and M5
even when the final repair path restores the records. A matching CLI report
alone cannot establish byte preservation.

## M2 — Share the schema and pure field rules

Split storage definitions from `src/model/schema.rs`. Join Tagform's display
definitions by stable ID and assert one display definition per field. Move
the logical values from `src/model/value.rs` and the pure lookup, dispute and
key expansion rules from `src/tags/{probe,plan}.rs` into Frontload. First run
them over Tagform's existing reader output so changes in I/O are isolated.

Test list splitting, date aliases, unknown category values, separate Rating
and Quality, custom atom and XMP rows, and all five URL destinations. Preserve
the distinction between Tagform's 0–5 rating and Switchblade's QuickTime
`com.apple.quicktime.rating.user` float on a 0–100 scale. Never silently
rescale or overwrite a different rating key. Reject conflicting manual
Actors and Artist edits before confirmation. Require schema and JSON parity.

### M2 results

Frontload `6c93340` and Tagform `9aae35b` matched the M1 replay from
Tagform `e6a30ac` and Frontload `71c82a6`. The schema output and all three
offscreen PNGs matched byte for byte. Single and mixed JSON, clone dry runs,
conversion refusal and conflict tests passed using the original readers.

## M3 — Read complete snapshots and diff metadata bytes

**Read-only comparison available.** [The byte diff](crates/frontload/src/metadata/diff.rs)
reports the missing file and track tags even after the field clone. The
damaged source also yields a partial-coverage warning, so it cannot pass as
identical. Restoring exact records is part of M5.

Read MP4/MOV metadata through Frontload, including both metadata box locations,
iTunes and user-data aliases, typed values, duplicate keys and unknown atoms.
Keep the original spelling, namespace and payload for preservation. Use an
optional XMP provider backed initially by Tagform's ExifTool integration.
Frontload owns property names, precedence and the distinction between missing
XMP and a failed read. Raw Frontload users need no external process.

Detect Matroska by content. Use the full editable walk to find trailing tags
that a quick SeekHead lookup can miss. A refused full walk may supply a
read-only view with its reason. Prefer nonempty `Info/Title`, then global
`TITLE`. For case variants of a global key, the last value wins. Map the
location block and preserved filename through Tagform's MKV names.

Compare old and new snapshots on identical inputs, including per-field
sources and disagreements. Switch Tagform reads once they match. Keep the
old reader available to tests while migrating writes.

### One comparison, optional annotations

Compare metadata records byte for byte, including their encoded headers and
payloads. Match by container path, scope and occurrence. Include the actual
`mdta` key entry with its indexed `ilst` item, the complete XMP packet, MKV
`Info/Title`, tag targets, nested values, binary data and unknown records.
Retain duplicates and their order within each metadata collection. Moving
an intact collection during faststart changes its file offset only. Ignore
absolute offsets, media payloads, seek indexes and unrelated padding.

Report additions, removals and changes with both sides' byte ranges where
present. Provide the original bytes for inspection and restoration. If a
field is known, attach its name and decoded values to the same result.
Annotations never participate in matching, equality or filtering. Two
encodings of the same displayed rating still differ. Test that the exact
same differences appear with decoders enabled, disabled or failing. Mark
incomplete byte coverage explicitly so it can never yield a clean comparison.

### M3 results

Frontload `6d5282b` and Tagform `60192db` passed the M1 replay. Schema,
single and mixed JSON, clone previews and conversion refusal matched. The
three original offscreen PNGs were byte-identical. The new damaged-file
capture showed recovered fields and the reason for read-only access. Both
clone and dry run refused the partial target without changing its bytes.

[Snapshot::read](crates/frontload/src/metadata/snapshot.rs) binds typed tags
and form rows to one file revision. `source.records(path)` checks the revision
again when retrieving original bytes. The MP4/MOV client supplies ExifTool
for XMP and falls back to ffprobe for header dates, non-text values, duplicate
keys and uncommon mappings. Each write still gets independent verification.
The original readers remain in differential tests covering all 25 fields
and their disputes on five generated inputs. The library tests also cover
trailing tags absent from the MKV index and a file changed during the probe.

## M4 — Plan edits without touching the file

Generalise the read-only preview in `edit.rs`. Today's `Changes::plan` may
recover a journal. Opening a file, previewing and running `--dry-run` must
leave both media and journal unchanged. Report recovery required and require
a fresh read after recovery. Refuse active progressive transfers before any
writer can reuse their recovery space, including compatibility paths.

Plan MKV titles with `plan_matroska` and removal of global title variants in
one transaction. Collapse only edited global keys, keep their existing
spelling and uppercase new ones. Preserve targeted, named-language, nested
and binary tags. For MP4/MOV, synchronise existing XMP properties, create
XMP-only fields when needed and leave unrelated properties alone. Preserve
exact ISO 6709 text. Decline ambiguous duplicate boxes before mutation.

Exercise both states of Tagform's `F` and `clone --no-faststart` against
[Frontload's layout policy](POLICY.md). Test tail indexes, tight reserves,
MKV append versus reseat and unchanged files. Where Frontload cannot express
the requested layout, select the existing safe route at preview time.
Compare plans in tests without executing a second writer.

### M4 results

Frontload `67787f1` and Tagform `796e6d6` added Matroska placement previews.
Frontload `17a4429` and Tagform `d042fa5` added movie routing. Tagform pins
the latter library revision.

- [Read-only estimates](crates/frontload/src/edit.rs) cover method, bytes
  changed, temporary space, reserve and warnings. Use `Changes::preview`
  or `preview_matroska` for these estimates. `plan` can recover a journal.
  The application displays its existing route explanations. Cost estimates
  for the compatibility writers are outside the generic edit API.
- [Matroska previews](crates/frontload/src/metadata/matroska.rs) plan the
  segment title and removal of global aliases together. The replay changed
  padding on the salvage fixture and verified identical proposed keys with
  different placement. Sealed progressive storage, a journal arriving after
  probe and an unmapped property each prevented a write.
- [Movie previews](crates/frontload/src/metadata/movie.rs) matched all 32
  writer decisions across four generated inputs, four edits and both
  faststart preferences. The tests checked exact ISO 6709 text, existing
  XMP title synchronisation, XMP-only fields and a read-only duplicate key.
- The [CLI replay](https://github.com/monomadic/tagform/tree/d042fa5/tests/metadata)
  matched M1. The three original PNGs matched byte for byte. Additional
  captures covered incomplete and ambiguous inputs and faststart off.
  Tagform passed 360 tests and Frontload passed 121, with one ignored each.

The existing writer still stages its own operations. Reuse of a confirmed
preview under lock and comparing the original with a staged repair before
publication remain M5 work. A field clone can still miss raw tags.

## M5 — Publish and verify one file at a time

Use the M3 diff between the original and the staged repair before publishing.
If it is clean, continue with the existing container and packet checks.
Otherwise, show the differences and allow selected source records to be
cloned into the staged copy. Validate references and destination compatibility
before copying. Report anything that cannot be restored exactly. Re-run the
same diff and surface remaining changes for review, including intentional
repairs to technical tags. Never blindly restore a stale duration.

Reproduce the damaged MKV with readable tags after a broken element. Check
that restoring every visible Tagform field still exposes the missing file
`ENCODER` and track `DURATION` records. Verify that a complete raw restoration
leaves an empty diff and a repeat produces no edits.

Enable Matroska first, then MP4/MOV atom edits, then combined atom and XMP
edits. Recheck identity from open through confirmation and publication.
Use Frontload's existing locking, recovery and checked copy machinery. For
mixed XMP writes, apply the provider to the staged sibling and verify the
final result before replacement. Never follow a committed atom edit with
an independent XMP write to the original.

Preserve Tagform's existing inode and extended-attribute guarantees on the
ExifTool in-place route. Keep that route isolated until equivalent behaviour
is demonstrated. Check mode and modification time, including after failure.
For each route, verify edited values and deletions, untouched custom data,
duration, streams, chapters, layout and packet identity on the fixture corpus.
Include phone timed metadata, artwork, vendor boxes and unrelated XMP.

Test disk full, stale plans, competing writers, interrupted writes, failed
XMP processing, verification failures and recovery. Confirm original or
recoverable state, no leaked temporary output and no automatic retry through
another writer. Exercise Tagform queue edits, failures and rename-after-success
offscreen before enabling each route.

### M5 results

[Frontload `7c48ae3`](https://github.com/monomadic/frontload/commit/7c48ae374e8791261a5f55aac2905db0a9289753)
and [Tagform `8541d48`](https://github.com/monomadic/tagform/commit/8541d486e650614c09fd5803ed33acd6e419d15f)
were tested together. Both checklists record the switch.

* `repair::repair` requires a complete byte match. `repair::stage` keeps a
  checked copy private for review. The broken-Cues fixture lost eight
  records despite retaining all 24 packets. Restoring the file group left
  three track records. Restoring those left zero differences. The partial
  scan warning still required explicit acceptance. The intact reference
  matched exactly and a repeat produced no edit.
* `tagform restore` uses the same engine on an existing Matroska copy.
  Select whole Tag groups or the Info title. Missing UIDs, unsupported
  references, stale durations and destination-only records inside a
  replacement group abort the operation. Movie repairs support review.
  At M5 raw restoration was limited to Matroska. [M15](#m15-results) adds MP4 and MOV.
* Frontload stages the MKV and native movie rewrites and checks the final
  provider output, including remuxes. Tagform still invokes FFmpeg and
  ExifTool. The single in-place ExifTool command holds the editor lock
  and retains its original mid-write failure exposure.
* Tests exercised changing a source before publication, competing output,
  journal recovery after interruptions, provider failure, changed packets,
  cover art loss, a synthetic MOV timed track, vendor UUID, unrelated XMP,
  mode, mtime and macOS extended attributes. Low space was simulated at
  preflight. No physical full-volume or real phone recording test was run.
* Frontload passed 121 tests with one ignored. Clippy reported the same
  existing presentation and trim diagnostics as before M5. Tagform passed
  formatting, strict Clippy and 369 tests including the citation check,
  with one ignored. The 25-field CLI replay and six earlier offscreen PNGs
  matched. Two additional screens showed both jobs renamed using the
  committed tags, then one success and one stale-file refusal in a separate
  queue. The replay exposed a relative-path rename reporting error, now fixed.

## M6 — Move clone and conversion mapping

Move `source_rows`, key ownership, target comparison and loss classification
from Tagform's `clone.rs` and `convert.rs` into the shared layer. Preserve
target values absent from the source, exclude device identifiers, and handle distinct
Actors and Artist even with `--only=actors`. Test custom keys, repeated
clones, dry runs, no-space exit status and mixed MP4/MOV/MKV batches.

Apply the profile to MP4/MOV → MKV metadata, including XMP-only location
values and the single segment title. Preserve Tagform's source retention,
destination collision checks and explicit `--lossy` consent. Compare chapters,
streams, unsupported tracks and metadata after conversion. Keep stream
conversion separate from this migration. Frontload's additional formats,
subtitle translation and sidecars require a separate CLI decision.

### M6 results

[Frontload `6f67148`](https://github.com/monomadic/frontload/commit/6f67148abed788ba932485002d466fc184622106)
and [Tagform `2026f95`](https://github.com/monomadic/tagform/commit/2026f956a3de12b30ac2e32c6d3a76024ee5fded)
passed the [generated replay](https://github.com/monomadic/tagform/blob/2026f95/tests/metadata/README.md).

* `tagform::CloneSelection` resolves ownership against all source fields
  before applying the selected IDs. With separate Actors and Artist, the
  previous clone could leave an old XMP cast visible and still report a
  match on repeat. Updating that property alongside the actors atom keeps
  the separate Artist and makes the next clone a genuine no-op.
* The MP4, MOV and MKV batch retained target-only fields and local device
  IDs. Repeated selective and full clones retained bytes and inodes. The
  movie accepted a custom XMP property and Matroska refused it unchanged.
  Simulated low space returned 3 for clone and convert. A mixed failure
  returned 1.
* `tagform::MatroskaConversion` maps the metadata and reports unclaimed
  device keys, unmapped XMP and custom atoms that collide with reserved
  names. Edits and conversion share the Matroska staging code. The caller
  retains FFmpeg stream copying, collision protection and loss consent.
  The MOV fixture preserved both chapters, video, one segment title, cast,
  Artist, city and custom text. The preview and actual loss report agreed
  on subtitles, a timecode track, a device identifier and XMP rights.
  Changing the source or creating the output mid-conversion stopped publication.
* Frontload passed 125 tests and Tagform passed 365 including the citation
  check. Each suite had one ignored test. Tagform passed formatting and
  strict Clippy. Frontload's existing presentation and trim diagnostics
  were unchanged. All eight previous offscreen PNGs matched byte for byte.
  Two new captures showed the mixed clone and converted file.

## M7 — Retire duplicate paths

Run both suites on the pinned revision. In Tagform run `cargo fmt --check`,
`cargo clippy --all-targets -- -D warnings` and `cargo test --locked`.
In Frontload run `cargo test --locked -p frontload` and the affected workspace
crate tests. Compare the M1 fixtures, independent reads and fresh offscreen
captures. Record any remaining fallback by layout, reason and test.

Remove superseded schema tables, probes and writers after their replacements
pass. Remove direct fastmkv and mp4box dependencies when unused, commit
`Cargo.lock`, update CI's sibling checkout and test a clean build. Update
installation, runtime asset and design guidance. Keep required ExifTool
configuration and external tools documented while any path depends on them.

### M7 results

[Tagform `3130d77`](https://github.com/monomadic/tagform/commit/3130d776f5999bf9cd849bc229a867e4607fcfef)
keeps the M6 library pin [`6f67148`](https://github.com/monomadic/frontload/commit/6f67148abed788ba932485002d466fc184622106).
Only documentation changed in Frontload. The previous client was `2026f95`.
Tagform removed its test-only movie writer, old snapshot reader and duplicate
Matroska projection and placement logic. Cargo now reaches fastmkv and
mp4box only through Frontload. The form retains its controls and provider
capabilities. The shared schema remains the sole storage definition.

* An archive of the pinned revision passed 366 tests across `frontload`,
  `frontload-containers`, `fastmkv`, `moover` and `mp4tags`. Three ignored
  tests require an external corpus or generate fixtures.
* Tagform passed formatting, strict Clippy and 353 tests including citations.
  The real-camera test remains opt-in. The native byte tests run in
  `mp4tags`. The locked build and tests also passed from an isolated tree
  with no sibling repositories, an empty target directory and cached dependencies.
* The [generated replay](https://github.com/monomadic/tagform/tree/3130d776f5999bf9cd849bc229a867e4607fcfef/tests/metadata)
  passed before and after cleanup and with a separately installed test
  binary and ExifTool configuration. It checked all 25 fields, CLI reports,
  clone and conversion, incomplete reads, raw restoration and low space.
  All ten offscreen PNGs matched byte for byte. Live terminal fonts were
  outside this check.

#### Compatibility paths at M7

The [Tagform fixtures](https://github.com/monomadic/tagform/blob/3130d776f5999bf9cd849bc229a867e4607fcfef/src/tags/fixtures.rs)
exercise these paths on generated media. A preview selects the route once.
A failed write or verification stops the job.

| Layout or operation | Reason and limit | Regression coverage |
| --- | --- | --- |
| MP4/MOV with XMP or no known packet | ExifTool reads properties for every movie. A failed read cannot establish absence. | `snapshots_preserve_movie_and_matroska_inputs`, `malformed_xmp_output_is_not_an_empty_packet` |
| Header dates, uncommon or duplicate movie values | ffprobe supplies compatible format tags and checks writes independently. Ambiguous targets stay read only. | `a_cameras_creation_time_is_the_date_and_survives_a_remux`, `ambiguous_movie_tables_are_readable_but_not_writable` |
| Supported existing movie keys with no index move | One locked ExifTool edit preserves inode and extended attributes but cannot roll back. Custom keys need `assets/tagform.exiftool.cfg`. ISO 6709 requires a rewrite. | `an_in_place_write_verifies_its_xmp`, `exiftool_keeps_the_inode_and_extended_attributes`, `movie_preview_matches_the_compatibility_routes_without_writing` |
| Fragmented MP4 or unsupported movie tag layout needing a rewrite | When the survey declines, FFmpeg may remux. Existing or requested XMP requires a second ExifTool step on the same stage. Unplanned loss blocks publication. | `a_fragmented_file_is_declined_by_the_native_writer`, `xmp_written_to_a_file_without_any_is_not_dropped`, `artwork_loss_is_refused_before_replacement` |
| Matroska with a refused full walk | Indexed values can supply a field clone. The source stays read only and an incomplete byte comparison cannot prove equality. | `a_matroska_file_that_cannot_be_edited_is_left_alone`, damaged MKV replay |
| MP4/MOV to Matroska | Tagform uses FFmpeg to copy streams and chapters. Unmapped metadata and unsupported streams require explicit loss consent. | `a_conversion_that_would_lose_something_is_refused`, MOV transfer replay |

Real GoPro metadata and large files with 32-bit chunk offset overflow
remain unverified. The timed metadata test uses a synthetic MOV.

**Rollback.** Keep the last known-good Tagform commit and Frontload pin for
each stage. A regression disables the affected route for future plans by
reverting its integration commit and lockfile. Recover an interrupted
transaction with its owning writer before reopening. Never retry a failed
write through the old backend or silently discard a pending edit.

## M8 — Native movie XMP

Read the Tagform fields, Dublin Core creator and rights by namespace URI.
Treat a missing packet, an empty packet and an incomplete read separately.
For staged writes, take the original XML from the locked source. Edit only
the requested ranges, then check the staged packet and final revision.
Keep malformed XML, ambiguous targets and unsupported RDF structures from
triggering a destructive retry.

### M8 results

Frontload [`05789bc`](https://github.com/monomadic/frontload/commit/05789bcb2266a1a4474d0a69dc7f2b93507c1abc)
and Tagform [`0f5cca6`](https://github.com/monomadic/tagform/commit/0f5cca6b51321254f0dbfc623ceafcb376ac30ab)
cover top-level Adobe UUID and QuickTime `moov/udta/XMP_` packets.

* Native tests cover all profile properties, lists, XML escaping, translated
  titles, opaque siblings, date formatting, duplicate packets, extended
  headers, removals and changes after verification. A clear may leave an
  empty wrapper. Removing a translated title is refused.
* ExifTool agreed on five generated MP4/MOV inputs before and after edits.
  A real FFmpeg remux restored the MP4 packet byte for byte. A MOV remux
  changed an unrelated QuickTime title and was refused without publication.
  Five focused checks passed with FFmpeg and ffprobe available and no ExifTool.
* The four Frontload crates passed 238 tests. Tagform passed 314 tests with
  an empty tool search path and 360 with integration enabled. The local
  corpus and real-media tests stayed opt-in.
* The [replay](https://github.com/monomadic/tagform/tree/0f5cca6/tests/metadata)
  passed all 25 fields, CLI reports, clone, conversion, low space and raw
  restoration. All ten offscreen captures matched the pre-M8 run byte for
  byte. The renderer still substitutes placeholders for private font glyphs.

At M8 ExifTool still handled unknown properties and the locked in-place
edit. FFmpeg and ffprobe still handle compatibility remuxes, stream copying
and independent media checks. See the [M7 table](#compatibility-paths-at-m7)
for the other layout limits.

## M9 — In-place compatibility

Replace the ExifTool in-place path only after native edits demonstrate
equivalent inode and extended attribute preservation, independent read-back,
and recovery from interrupted mixed atom and XMP updates. Compare unsupported
custom names separately. Preserve the original when a safe edit is unavailable.

### M9 results

Frontload [`a41ba6f`](https://github.com/monomadic/frontload/commit/a41ba6f01bbab6910379f410dc921564ad501769)
and Tagform [`3fdbf13`](https://github.com/monomadic/tagform/commit/3fdbf13b00f17159c83832985bf34df6fc7f8899)
use journaled publication for existing movie keys. ffprobe checks the
proposed atom values. Native XMP edits and any required custom ExifTool
writes operate on a private clone or copy. The final checks cover raw
metadata, sample contents and timing, source identity and stage identity.

* Frontload passed 239 tests across the four affected crates. Simulated
  interruptions covered both file growth and shrinkage after the journal
  flush, during writes and before journal deletion. Recovery preserved hard
  links and modification times and refused unrelated changed bytes.
* Tagform passed 317 tests with no programs on the test search path and
  365 with integration enabled. Eight focused checks passed without
  ExifTool. The integration suite independently read atom and XMP values,
  checked macOS extended attributes and rejected an unknown custom name.
  Both projects kept their real-media checks opt-in.
* On disposable media, `tagform recover FILE` restored a partial update,
  retained a completed update and reported no pending work on repeat.
  Opening a movie or requesting a dry run never starts recovery.
* The 25-field CLI replay passed. Nine offscreen captures matched M8.
  The stale-file result now asks users to review failures before retrying.

The journal holds both versions of the changed ranges with a 64 MiB
change budget. A private copy may need space for the whole movie. A
fragmented title edit kept the original fragment positions. A resize that
would move fragments was refused. Unsupported XMP still uses ExifTool.
Local tests simulated interruptions on generated files. Physical power
cuts, network storage and live terminal font rendering remain untested.

## Roadmap for M10 through M15

M10 moved the movie parser into Frontload. M11 moved the write rules there too.
M12 supplies the native stream inventory for M13. M14 extends the XMP
editor delivered in M8. M15 shipped independently using the existing
byte diff and transaction.

The goal is to read, preview, edit, clone, compare, restore and convert
metadata through Frontload's Rust API. Keep Tagform responsible for the
form, CLI, multi-file edits, undo, imports, filenames, confirmation and
progress. Thumbnail extraction is separate. Keep default tests tool-free
with stored fixtures. Use ffprobe, FFmpeg and ExifTool for independent
checks in the optional integration suite.

## M10 — Movie layout and timestamps

**Complete.** Tagform now uses Frontload for layout previews, faststart
checks and capture time restoration. The former `src/tags/atoms.rs` parser
and header patcher are gone. Tagform keeps the disk space check with its
other preflight checks.

### M10 results

Frontload [`43914a8`](https://github.com/monomadic/frontload/commit/43914a830f1325e3e12783a5847bd77147c6e117)
and Tagform [`f36bdc0`](https://github.com/monomadic/tagform/commit/f36bdc059cd40116f7656f009a9ac233e85ed46f)
share the [movie header API](README.md#movie-layout-and-timestamps).

* `mp4::layout` inspects the full top-level chain, including fragments
  after the first media box. Missing, malformed or duplicate movie indexes
  cannot establish faststart. The scan stops at 100,000 top-level boxes.
* `mp4::movie_times` reads both raw `mvhd` dates. The reader limits the
  movie box to 128 MiB. `Transaction::restore_movie_times` checks the
  private remux before writing. It applies the source movie's pair to
  every `mvhd`, `tkhd` and `mdhd`, including zero fields. It verifies
  the result immediately and publication repeats the check after XMP.
* Mixed 32-bit and 64-bit fields, extended headers, unset timestamps,
  duplicate headers and truncation were tested. A timestamp too large
  for any header left the entire stage untouched. Changing just one
  media header after restoration blocked publication.
* Both faststart settings produced the expected plans for front, tail
  and fragmented fixtures. Two consecutive FFmpeg remuxes preserved
  the camera date without promoting `creation_time` to a stored key.
  The integration test uses a disposable XMP-free fixture to exercise
  the remux twice. The ordinary second edit uses the native writer.

Frontload and the three affected container crates passed 248 tests.
Tagform passed 315 tests without external tools and 364 with integrations.
The external corpus and real-media checks stayed opt-in. The 25-field
replay passed and all ten offscreen captures matched M15.

## M11 — Write eligibility and verification

**Complete.** Frontload now decides which movie keys can change in place,
which bookkeeping tags to remove on rewrite and which values must survive
the edit. Tagform keeps the confirmed plan with the file revision in the
write queue and displays the selected method or refusal.

### M11 results

Frontload [`dc9ac4b`](https://github.com/monomadic/frontload/commit/dc9ac4bc26488f2d792eadbd2e1c98843f39ff30)
and Tagform [`9d0964a`](https://github.com/monomadic/tagform/commit/9d0964a45fa721dd3894d8eb323c0007b13631d7)
use the [shared write plan](README.md#tagform-field-edits).

* In-place preview uses the writer's checks for a single writable text
  item. An ambiguous title fails before editing. Movie rewrites and
  FFmpeg remuxes apply the same cleanup before requested edits.
* The plan records requested properties, explicit clears and untouched
  XMP separately. Tests caught a missing creator, a failed deletion,
  reordered lists and disagreement with the independent format reader.
* Native writes and remuxes check the staged values before publication.
  Replacing a verified stage with a byte-identical copy blocked publication.
  Raw record and packet checks still run. In-place edits use the same
  logical verifier on the private copy. Matroska conversions check the
  fields mapped to the destination.
* Tagform still supplies ffprobe for format, stream and duration checks,
  FFmpeg for remuxes and conversion, and ExifTool for custom movie XMP.

Frontload and the three affected container crates passed 253 tests.
Tagform passed 316 tests with external tools unavailable and 365 with
integrations enabled. Five XMP checks also passed without ExifTool.
The external corpus and real-media tests stayed opt-in. The 25-field
replay passed and all ten offscreen captures matched M10 byte for byte.

## M12 — Native metadata and stream inspection

**Planned · High priority.** Replace Tagform's ffprobe calls for format
tags, header dates, duration, stream inventory and timecode. Frontload
should report stream order, type, codec, sample entry and attached artwork.
Distinguish an empty result from a failed or partial scan.

Compare snapshots, conversion loss reports and post-write checks against
the stored fixtures. Include duplicate keys, cover art, chapter tracks,
timecode, timed metadata and truncated inputs. Run the same operations
with ffprobe absent and retain ffprobe comparisons in integration tests.

## M13 — Native remux and Matroska conversion

**Planned · Medium priority.** Use Frontload's movie copy and conversion
APIs for supported rewrites and MP4/MOV to Matroska transfers. Combine
M12's stream inventory with the M6 metadata mapping. Report unsupported
streams and metadata before writing. Frontload's general converter can
produce sidecars or translate subtitles, so check those behaviors against
Tagform's single-output contract before enabling a route.

Verify packet bytes, timing, chapters, layout and carried metadata. Test
dry runs, explicit `--lossy` consent, existing destinations and failures
before publication. Document any remaining FFmpeg route in the preview.
Never retry a failed native write through a different backend.

## M14 — Custom XMP properties

**Planned · Medium priority.** Extend the native XMP reader and editor
to custom properties currently handled by ExifTool. Resolve names by
namespace URI and local name. Preserve list order, language alternatives
and unrelated packet bytes. Refuse ambiguous or unsupported edits safely.

Compare custom reads, sets and clears with ExifTool on disposable fixtures.
Exercise mixed atom and XMP writes and remuxes without ExifTool installed.
Once supported operations pass, remove the runtime provider and its
configuration asset from Tagform's install instructions and packaging.
Keep independent ExifTool checks opt-in.

## M15 — Raw movie restoration

**Complete.** `StagedRepair::restore` and `tagform restore` share the
M3 byte comparison and M5 transaction to restore metadata from a source
movie to a repaired copy.

### M15 results

Frontload [`e5b0610`](https://github.com/monomadic/frontload/commit/e5b0610da8f37df8ef42c832e3bdf1ee36ade2f4)
and Tagform [`7a71753`](https://github.com/monomadic/tagform/commit/7a71753c1751963579f011c2b891ceff11bad380)
use `metadata::restore` for existing copies. The report after restoration is
the same raw diff used for review. No semantic annotation or external tool
is required to restore movie groups.

* Select a whole `mdta` or iTunes `mdir` meta box, including its handler,
  keys and item order. Track groups require a matching track ID and handler.
  Destination-only items, unused keys and distinct iTunes freeform names
  are protected. An unrelated group in the copy remains in the report.
* QuickTime copyright-prefixed text boxes are separate groups. File XMP
  moves as one complete Adobe UUID or `moov/udta/XMP_` box. This replaces
  the packet, including any custom properties. Even non-XML payloads and
  extended UUID headers were restored byte for byte.
* Incomplete movie scans, mixed families, fragmented destinations,
  ambiguous layouts, other UUIDs selected for restoration and unsupported
  meta children stop the operation. The copy is replaced only after checking
  the selected bytes, unselected records and media packets. A repeat with
  no selected differences leaves the inode untouched.

The MP4 CLI fixture matched after separate table and XMP restores. The MOV
fixture retained four additional destination records and exited 1. Refusals
left the copy byte-identical. A staged MOV review accepted a matching group
without rewriting it and kept publication explicit.

Across Frontload, moover, mp4tags and fastmkv, 244 tests passed. Tagform
passed 320 tests with an empty tool search path and 368 with integrations
enabled. The external corpus and real-media cases stayed opt-in. The
25-field replay passed and all ten offscreen captures matched M9.
