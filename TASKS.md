# Frontload priorities

## P0 — Preservation

- [x] Recover before parsing and planning mutations, including copy fallback. Test interrupted public edits.
- [x] Bind journals to file identity and validate recovery bytes. Refuse same-length replacements.
- [x] Apply verification exceptions before truncating diagnostics. Test more than 32 differences.
- [x] Reject removal of every track. Verify the source stays intact.
- [x] Document logical removal and test that ordinary copies retain unreferenced samples.

## P1 — Reliable editing and network performance

- [x] Define editing versus normalization policy including reserve exhaustion. Test tail indexes and small reserves.
- [x] Make probing lightweight with fallback for missing duration. Test read boundaries.
- [x] Centralize transaction staging, unique temporary paths, cleanup, synchronization and replacement. Test collisions and failure paths.
- [x] Validate edited structure independently of layout before publication. Test invalid edits and rollback.
- [x] Instrument read calls, byte counts and offsets. Establish repeatable performance regression checks.

## P2 — Architecture and coverage

- [x] Extract shared MP4 box, layout and editing code from chapters and tags. Split subtitle conversion and container logic.
- [x] Preserve structured errors and source chains across modules.
- [x] Plan combined edits with write method, temporary space, bytes changed, warnings and remaining reserve.
- [x] Coordinate simultaneous editors across applications and test interrupted network writes.
- [x] Compare track packets directly and benchmark streaming verification for long files.
- [x] Expand independent fixtures from cameras, phones, QuickTime, Resolve, FFmpeg and MKVToolNix. Cover unknown vendor boxes, 4 GiB offsets, mixed edits and repeated generations.
- [x] Measure NAS folder scans, metadata reads, first seek, edit costs, copy throughput and peak verification memory.

## P3 — Compaction

- [ ] Add explicit media compaction to remove unreferenced samples and independently verify retained content.
  - [x] Hard trims: keep only the packets of one range (`trim::hard`), in the same container.

## P4 — [Switchblade and Abner migration](MIGRATION.md)

- [x] F1. [Shared revision, fixture manifest and compatibility results](benchmarks/migration-f1.md) for both apps.
- [x] F2. Matroska header and optional block inspection with separate declared and measured timing, cancellation and range budgets.
- [x] F2. Explicit indexed inspection for MP4/MOV and MKV/WebM, with shared chapter reads, cancellation and logical I/O limits.
- [x] F2. Add bounded progressive MP4/MOV video inspection with raw nclx, nclc, ICC and codec declarations.
- [x] F2. Expose track edits and separate presentation from media duration. Compare 16 real files on SSD and Tower SMB in both clients.
- [x] F2. Share the bounded video source with movie text inspection and measure SMB open, stat and read phases in Switchblade.
- [x] F2. Reuse job-local readers in both clients and compare Switchblade full directory ingest and cache artifacts on SSD and Tower.
- [x] F2. Resolve the Switchblade durationless AV1 WebM poster timeout and verify Tower coverage across both policies (717340c).
- [x] F2. Expand colour and fallback coverage, verify cold SSD inputs and compare memory with matched policies (Abner 3d1e2ce, Switchblade b2aca40).
- [x] F2. Profile probe and first-tile latency, sample child I/O and measure server disk reads with verified cold files (Abner c975b46, Switchblade 08f3290).
- [x] F2. Evaluate coalescing on large DJI movie headers, repeat first-frame and seek tails and decide defaults per client.
- [x] F3. Test combined metadata edits against Abner pipeline documents, targeted tags, rotation, chapters, reserve exhaustion and interrupted replacement. Close any gaps.
- [x] F4. Implement reversible crop, trim and rotation planning, original-bound reads and copy or replacement transactions. Verify packet preservation and player compatibility.
  - [x] First Abner integration for a single Matroska ordered trim. Withdrawn: Matroska takes no soft trim, only a hard one.
  - [x] Say which files take a soft trim (`trim::soft_refusal`), and carry chapters with one in MP4/MOV.
  - [x] Add MP4/MOV presentation timing, aperture and matrix edits, Matroska PixelCrop and Abner rotation copies. Verify packet identity, expandable bounds and player behavior on real files.
  - [x] Preview write costs and verify local disk-full, interrupted publication and collision-safe recovery in Abner.
  - [x] Extend chapter, timing and geometry support (032b841). See MIGRATION.md for the FFmpeg and mpv results and remaining format limits.
- [x] F5. Extend streaming writers for mixed packets, reserve sizing, progress, cancellation and recovery. Verify front layout, conversion fidelity and large-file write costs.
  - [x] Integrate the single-range MP4/MOV hard trim in Abner and compare packet payloads.
  - [x] Check edited and deleted MP4/MOV chapters, packet hashes and Switchblade seeks on disposable Tower files.
  - [x] Adopt Matroska streaming and multi-range movie writing in Abner for compatible layouts. Verify live playback, checkpoint recovery, selected packet hashes and large SSD/SMB copies (Abner aa8f2eb).
  - [x] Verify both reserve overflows, mixed encoded/copied movies, video-only exports, 18 conversion cases and SSD/Tower device writes (Abner c8699a0).
  - [x] Cover subtitle-bearing movie renders, remaining audio and auxiliary tracks, and post-export pipeline stamp layout on large real files.
- [x] F6. Trial shared demuxing against both playback baselines. Retain FilmCraft production playback (MIGRATION.md).
  - [x] Compare MP4/MOV indexes, selected packets and Abner display times on VFR, Main 10 and real movies.
  - [x] Compare Abner decoded seeks, VFR stepping, Main 10 precision and AAC timing using FilmCraft's sample interface.
  - [x] Test cancellation, concurrent playback, cache reuse and cold/warm latency. Verify Switchblade decoder parity and hover behaviour separately.

## Progressive Matroska and integrity

- [x] Add mkv::progressive for finite, already muxed streams. Create recovery space, retain complete Clusters, alternate BLAKE3-protected records, verify committed prefixes and seal the Segment before indexed copy. Test splits and torn records.
- [ ] Protect active recovery space from in-place tag edits. Test interrupted initialisation, sealing and network-volume recovery.
- [x] Add a progressive cluster writer for independent packet streams. Support exact input Cluster restart, open-ended checkpoints, deterministic headers and append after restart. The yt-download paired fixture verifies reordered H.264 and delayed AAC, recovery and indexed finalisation via repair.
- [ ] Finalise progressive mux output in place with Cues, Duration and SeekHead. Test interruption during publication and reserve overflow.
- [ ] Define permanent per-track BLAKE3 leaves and roots independent of mutable metadata. Test remux, edits, truncation and corruption localisation. Expose hash and verify-hash operations separately from transient transfer checkpoints.

## Portable recovery shared by Abner and yt-download

- [x] Extract container-independent dual-slot checksums, generation selection and durable publication into `recovery`. Preserve raw FLPART01 payloads. Add a bounded FLRECOV1 envelope carrying owner, schema, committed byte boundary, BLAKE3 prefix digest and opaque application state.
- [x] Start `mkv::progressive::Mux` from encoder track specifications. Publish portable checkpoints, verify a copied prefix and return rolling hash state at the safe append boundary. Test torn records, corruption, unknown versions and capacity limits.
- [x] Add bounded, checksummed in-file pages for larger recipes and append-only frame maps. Validate offsets, lengths and chain depth before allocating. Check torn appends and corrupted records. Preserve encoder timestamp scale when repackaging.
- [ ] Test multi-hour VFR jobs and interrupted compaction. Define compaction and retention limits before enabling automatic writes.
- [ ] Expose a cheap read-only probe for incomplete files, owner, schema, progress and playable time. Keep prefix verification explicit for long files on network drives. Reject unsafe edits while a checkpoint is active.
- [ ] Integrate Abner task 42 and migrate yt-download writers with legacy v2/v3 readers. Keep application recipes and source validation outside Frontload. Test cross-application detection, owner/schema mismatch, competing writers, source relinking and recovery on a second Mac.
- [ ] Retire transient records only after successful finalisation. Preserve permanent integrity and provenance separately. Evaluate MOV/MP4 recovery storage after the MKV pilot.

## Tagform metadata migration

Follow the [migration plan](TAGFORM-MIGRATION.md) alongside the
[Tagform checklist](https://github.com/monomadic/tagform/blob/main/TASKS.md#frontload-metadata-migration).
Record the tested revision and evidence for each stage. Keep raw tag callers compatible.

- [x] **M1.** [Baseline results](TAGFORM-MIGRATION.md#m1-results). Reproduce conflicting MKV and XMP titles. Share generated fixture inputs and expected raw and logical values with Tagform.
- [x] **M2.** Add `frontload::metadata` with the Tagform field profile, value shapes, aliases, precedence, normalisation, write destinations and conflict tests.
- [x] **M3.** Read complete, identity-bound snapshots. Cover trailing MKV tags, segment titles, MP4 namespaces, custom keys and optional XMP property reads with explicit failures.
- [x] **M3.** Diff stored metadata byte for byte. Preserve unknowns, scope and duplicate order. Test relocation, incomplete reads and equal decoded values with different bytes. Optional annotations must leave the diff unchanged.
- [x] **M4.** Expose read-only cost previews, protect journals and progressive recovery space, and preview MKV titles, key spelling and placement.
- [x] **M4.** Plan MP4/MOV routes, reject ambiguous boxes, and verify XMP synchronisation and exact coordinates with both layout preferences.
- [x] **M5.** Diff the original against the staged repair, clone selected raw records where compatible and diff again before publication. Reproduce the salvage loss of file and track tags.
- [x] **M5.** Apply and verify each file in one transaction. Test staged XMP edits, stale sources, recovery, filesystem attributes, packet preservation and insufficient space.
- [x] **M6.** Share selective cloning and conversion metadata mapping. Test device-key exclusions, field ownership, XMP-only fields, loss reporting and idempotence.
- [x] **M7.** [Tagform `3130d77`](https://github.com/monomadic/tagform/commit/3130d776f5999bf9cd849bc229a867e4607fcfef) uses Frontload `6f67148`. [API](README.md#tagform-field-edits) and [results](TAGFORM-MIGRATION.md#m7-results) cover the shared corpus, affected crates, standalone build and remaining external tools.
- [x] **M8.** [Native movie XMP](TAGFORM-MIGRATION.md#m8-results) for Tagform `0f5cca6` and Frontload `05789bc`. Test property reads, packet edits and byte preservation after a remux.
- [x] **M9.** [Journaled movie edits](TAGFORM-MIGRATION.md#m9-results) with Tagform `3fdbf13` and Frontload `a41ba6f`. Verify mixed edits, inode and xattr retention, interrupted resizes and explicit recovery.
- [x] **M10.** [Movie layout and timestamps](TAGFORM-MIGRATION.md#m10-results) with Tagform `f36bdc0` and Frontload `43914a8`. Verify layout, mixed-width capture times, repeated remuxes and every staged track header.
- [x] **M11.** [Write eligibility and verification](TAGFORM-MIGRATION.md#m11-results) with Tagform `9d0964a` and Frontload `dc9ac4b`. Share eligibility, cleanup and XMP expectations from preview through publication.
- [ ] **M12.** [Native metadata and stream inspection](TAGFORM-MIGRATION.md#m12--native-metadata-and-stream-inspection). Supply format tags, header dates, duration, stream details and timecode. Test incomplete scans and compare with ffprobe.
- [ ] **M13.** [Native remux and Matroska conversion](TAGFORM-MIGRATION.md#m13--native-remux-and-matroska-conversion). Reuse copy and conversion APIs for supported layouts. Report losses up front and verify packets, timing, chapters and metadata.
- [ ] **M14.** [Custom XMP properties](TAGFORM-MIGRATION.md#m14--custom-xmp-properties). Read and edit custom namespaces natively. Test preservation and safe refusals against ExifTool.
- [x] **M15.** [Raw MP4 and MOV restoration](TAGFORM-MIGRATION.md#m15-results) with Tagform `7a71753` and Frontload `e5b0610`. Share the engine between staged repair review and existing copies. Verify table identity, track scope, XMP bytes, unselected records and packets.
