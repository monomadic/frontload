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
- [ ] Plan combined edits with write method, temporary space, bytes changed, warnings and remaining reserve.
- [ ] Coordinate simultaneous editors across applications and test interrupted network writes.
- [ ] Compare track packets directly and benchmark streaming verification for long files.
- [ ] Expand independent fixtures from cameras, phones, QuickTime, Resolve, FFmpeg and MKVToolNix. Cover unknown vendor boxes, 4 GiB offsets, mixed edits and repeated generations.
- [ ] Measure NAS folder scans, metadata reads, first seek, edit costs, copy throughput and peak verification memory.

## P3 — Compaction

- [ ] Add explicit media compaction to remove unreferenced samples and independently verify retained content.
