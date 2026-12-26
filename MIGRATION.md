# Moving Switchblade and Abner to Frontload

**F1–F6 complete for the supported formats.** Both clients pin Frontload
`032b841`. Switchblade uses the bounded movie reader on eligible thumbnail
cache misses. Abner keeps indexed movie inspection by default and uses
Frontload for supported metadata saves and streaming exports. FilmCraft
continues to handle production playback and codecs in both applications.
The F6 trial found no consistent seek benefit from a second index.

See the [Frontload checklist](TASKS.md), [Switchblade tasks](https://github.com/monomadic/switchblade/blob/master/TASKS.md)
and [Abner history](https://github.com/monomadic/abner/blob/main/HISTORY.md).
The stage notes below include earlier experiments and superseded pins.

## Rollout

### F1 — Baseline and dependency change

Record both app revisions, their FilmCraft pins and each current fastmkv source.
Choose a shared Frontload Git revision and commit each app's lockfile. Keep local
path overrides out of releases. Start in Switchblade's sb-media, then Abner's
media_io and pipeline modules and tests. Use `frontload::mkv::edit` for existing
fastmkv calls. Keep the behaviour change separate from the dependency change.

Build a repeatable corpus using the existing testkits and independent specimens.
Include incomplete MKV, missing duration or frame rate, late indexes, VFR,
nonzero starts, rotated phone MOV, fragmented MP4, files crossing 4 GiB,
multiple audio tracks, subtitles, attachments, nested chapters, HDR and
unknown boxes. Capture current app results before switching. Include unsupported
formats to check fallback. Record expected corrections against an independent
reader so existing bugs do not become requirements.

### F2 — Bounded inspection

Extend the current container and duration probe with explicit levels of work.

| Level | Caller and data |
| --- | --- |
| Quick | Folder scan. Identify container and available basic timing under a read budget. |
| Metadata | Tracks, codec, coded and display size, rotation, pixel format, bit depth, colour declarations, tags and chapters. |
| Indexed | Packet locations, sync points, decode and presentation times, time base and start offset. |
| Full | Explicit integrity scan with progress and cancellation. |

Expose missing, declared, measured and inferred values distinctly. Keep raw time
and the mapping to playback time. Bound reads and seeks, support cancellation,
and test I/O counts and offsets. Never silently escalate a scan to full indexing.
Opening media must leave it unchanged, including when recovery is pending.

Switchblade goes first. Map results to Meta, preserving title precedence,
rotation applied once, conditional block measurement and fallback for unknown
pixel formats. Compare cold and warm scans of the same folders on SSD and SMB
separately. Record read calls, bytes, peak memory, scan time, first thumbnail,
first playable frame and first seek over repeated runs. Report median and tail
latency, cache state, fallback counts and field differences. Investigate
regressions before changing defaults.

Then migrate Abner's probe and media_metadata readers. Preserve deadlines,
raw colour declarations, processor checks and fallback readers. Compare
timeline, playback and export positions for offset.mkv and VFR material.

#### MP4/MOV duration and real-library results

Frontload 7898229 exposes edit entries in bounded inspection. Use the sum
of edit durations on the movie clock for video presentation. An empty edit
consumes presentation time. The trimmed MOV decoded from 1.00 to 2.16 s,
with a 2.20 s presentation and 1.08 s media duration. Abner follows the
presentation clock. Switchblade keeps ffprobe format duration, which can
also extend beyond the video when another track ends later.

The [Abner benchmark](https://github.com/monomadic/abner/blob/main/docs/MOVIE-BENCH.md)
and [Switchblade comparison](https://github.com/monomadic/switchblade/blob/master/benchmarks/frontload-f2.md)
cover 16 matching SSD and SMB files. All video geometry, rate, codec and
rotation comparisons agreed. Both apps retain their default readers pending
cold storage measurements, broader coverage and end-to-end ingest checks.

Frontload f41ec12 adds movie-level text to the bounded video inspection
through `movie_metadata_source`. Switchblade b4ea025 matched tag fields
and pixel formats on all 16 files. Seven duration fallbacks remained.
Warm median sweep time including fallback went from 337 to 151 ms on SSD
and 643 to 321 ms on Tower. The separate Tower video-only measurements
attributed over 99% of first-sweep time to open and fstat. Abner e212d48 reuses the checked
reader through fallback and launch posters. Switchblade 41ac577 trials
job-local reader reuse through thumbnail extraction with
`SB_FRONTLOAD_MOVIE=1`.

The release headless app admitted 70 SSD fixtures and 98 Tower files across
two complete directory trees. All metadata and generated JPEGs matched
across policies. Switchblade 717340c resolved the shared 120 s timeout for
the durationless AV1 WebM by indexing a complete first cluster for the
poster. Four fresh Tower homes now agree on all 98 records, 97 video
posters and the single audio-only refusal. Sweeps drained in 3.81–6.45 s
with uncontrolled filesystem caches. Full playback indexing is unchanged.
See the Switchblade comparison above for latencies and memory methodology.

#### Cold SSD and matched memory checks

Abner 3d1e2ce and Switchblade b2aca40 document reference/trial/trial/reference
runs with fresh SSD copies verified nonresident before each pass. The
linked reports above include measurements and reproduction details.
Abner matched all 16 movies and reduced OS disk accounting from 828 to
652 KiB, with slower probe times. Switchblade matched 70 SSD posters and
97 Tower posters plus one audio-only refusal in every run. Peak RSS
ranged from 1076 to 1152 MiB locally and 1921 to 2218 MiB on Tower.
Trial first tiles were slower locally. Tower sweeps varied from 4.2 to
93.9 seconds. Client counters exclude server storage activity and the
app's disk counter excludes child processes.

New cases cover P3, sRGB, ICC, partial container colour over VUI,
PQ, HLG, RGB, alpha, unsupported sample entries and competing audio.
FilmCraft 2612079 could identify H.264 4:4:4 but could not decode the
HLG fixture on the test host. Keep both movie probes opt-in pending
the F2 decision below.

#### F2 latency and physical reads

Abner c975b46 traced the cold SSD latency gap to read time, with eight
sparse requests versus six indexed on each of four DJI files. Test
coalescing for large movie headers while retaining the inspection budget.
Switchblade 08f3290 found no repeatable first-tile regression. Without
sampling, 70-file median first tiles took 123 ms reference and 104 ms
trial. Including sampled direct children reduced the apparent SSD disk
gap to 33.68 versus 35.32 MiB.

Both apps matched metadata on 16 fresh Tower movies with zero server
residency verified per pass. Physical device counters showed 844 versus
796 KiB median reads for Abner probes and overlapping 9.70–10.70 MiB
for Switchblade ingest. The full Tower trees also retained all 97
posters. See both linked reports for limitations. Repeat first-frame
and seek tails and make separate default decisions for each client.
F3 can proceed independently.

#### F2 decisions, 2026-12-22

The decisions below supersede the earlier trial notes. Switchblade
658bce4 enables Frontload on eligible movie thumbnail cache misses.
Set SB_FRONTLOAD_MOVIE=0 for the previous path. Both paths matched all
70 SSD and 97 Tower posters under normal hardware access. Across 64
samples per policy and volume, the median probe-to-first-frame fell
from 59.2 to 41.9 ms on SSD and 82.6 to 45.1 ms on Tower. Exact seek
positions matched. The standalone comparison exercises the two probe
policies explicitly. The default change is scoped to thumbnail ingest.

Abner retains indexed inspection. The 128 KiB window saved eight calls
across the four DJI movies but increased requested bytes across the set
by 40%. The shared window remains 32 KiB. The reports linked above
include median and tail measurements and decoder limitations.

### F3 — Abner metadata transactions (complete)

Frontload 77ee78a supports planning Segment title and display rotation
alongside global tags, track edits and chapters with
`edit::Changes::plan_matroska`. TrackNumber identifies the rotation
target. The planner reserves existing edits' trailing padding before
placing adjacent edits. Chapter rewrites retain absent optional edition
IDs. After journal rollback the editor reacquires the live file and
checks the journal again before recording its identity.

Abner now delegates header placement and pipeline stamp replacement to
Frontload. It retains its own document, source lineage, restore logic
and warning policy. Two-generation MKV and WebM documents with 128 KiB
of processor data survived combined edits locally and on Tower. Checks
covered packet identity, chapter and edition IDs, rotation, title,
track and chapter targets, MKV attachment bytes and source hashes.
Frontload tests cover both reserve cases and stale plans. The interrupted
Matroska test verifies byte-for-byte rollback and the next successful
edit. Run with FRONTLOAD_SHARE set to a writable test directory for SMB.
MP4/MOV pipeline embedding remains an optional follow-up.

### F4 — Reversible Save

Plan edits against the original media. Return the write method, space needed,
reserve left and warnings before applying. Support writing a new copy and
explicit replacement. Test each container and operation separately.

| Operation | MP4 / MOV | Matroska |
| --- | --- | --- |
| Crop | Clean aperture and display geometry | PixelCrop and display geometry |
| Soft trim | Edit lists and track/movie timing | None: Matroska has no such field |
| Hard trim | New file holding only the range | New file holding only the range |
| Rotation | Track matrix | Projection metadata |

Preserve all original samples and keep audio aligned. Compose with existing edits
where safe, otherwise refuse before writing. Expose original bounds and effective
edits so Abner can reopen and expand a trim or crop. Verify first and last visible
frames, chapter mapping and display geometry in independent players. Document
player limitations and keep unsupported combinations disabled.

Abner retains Save to a new sibling, confirmation for Save In Place, undo and
on-disk state. Test repeated saves, cancellation, disk-full failure and recovery.
A soft trim leaves removed content recoverable. Never use it for redaction.

**Soft and hard trims.** A soft trim keeps every packet, and the file says where
playback starts and ends. MP4 and MOV can say that. Matroska cannot: an ordered
chapter edition only looks like it, takes over the file's own chapters, and many
players ignore it. Abner's first integration wrote such editions. It no longer
does, and only reads and removes the ones it wrote. `trim::soft_refusal(path)`
says whether a file can take a soft trim, or why not.

`trim::hard(src, dst, range, options)` leaves the rest out instead, in the same
container, without re-encoding. The range must start on a video keyframe and end
on one, or at the end. Track headers, tags and attachments are the source's own
bytes; chapters move with the range. Audio is cut at packets: an MP4 says where
in them to start and stop, a Matroska file cannot. Frames shown before the end
keyframe but decoded from it (open groups) keep that keyframe in the file;
`Report::extra_frames` counts it. Refused: more than one video track, a track
whose edit list rearranges it, ordered chapters, and what a copy refuses.

A soft trim also moves the chapters: the chapter track by its edit list, starting
at a chapter's own first sample because FFmpeg misplaces the rest otherwise, and
the `chpl` list by rewriting it, with the original kept in `moov/flcp`. Reset
restores both exactly.

**Movie timing and geometry, 48d3d80.** The presentation planner supports
MP4/MOV edits on a single video track with simple progressive timing.
Each audio and video track retains its own original media offset. Repeated
edits use that origin. The movie marker and per-track values allow an editor
to restore original timing in memory. Reset removes those markers.
Abner saves an upright fixed crop using clean aperture or Matroska PixelCrop
and updates display geometry. Rotation uses a track matrix or rectangular
ProjectionPoseRoll. The Abner menu saves rotation as a new sibling.

Tests with 160×90, 10 fps H.264 and audio covered repeated edits and
restoration, original frame times and per-packet hashes and timestamps.
Abner passed seven checks on disposable Tower files under sparse inspection.
FFmpeg matched every frame against a 120×64 crop at (10, 6) and a 90°
counterclockwise transpose in all three formats. mpv image output honored
rotation but produced 160×90 for MP4/MOV crops and 126×64 for MKV.
Use rendered export for consistent visible bounds.

**F4 reliability.** Both applications previously pinned `11c3ebd`, including
the trim work through `993f21d` and the SMB recovery fix from `77ee78a`.
Switchblade recovers before rating writes. Its earlier Tower rating and
interrupted Matroska recovery tests remain the network evidence.

Abner uses read-only presentation previews for staging size and reserve.
Combined edits use a conservative allowance. A disposable 32 MiB HFS+
image returned ENOSPC for sibling Save and both source replacement modes.
Source hashes survived all three. Two-step publication restores the original
after an install failure. After process exit between moves, `abner recover-save`
takes the held original and refuses a collision. These are local filesystem
checks. They do not simulate power loss or an SMB disconnect.

**F4 compatibility closeout, 032b841.** Version-zero and version-one
movie headers and edit lists retain their field widths. The reversible
markers still bound durations to 32 bits and media starts to signed
32 bits. A leading empty edit preserves a delayed track, even after
trimming across the delay and resetting. Both Nero chapter list versions
are covered. Movie crops preserve pixel aspect and update matching
QuickTime clean apertures while retaining production and encoded sizes.
Quarter turns accept zero translation or the translation that moves the
rotated picture into positive coordinates. Ambiguous transforms, stale
markers, arbitrary sequences of edits and unsupported apertures are refused.
Abner adds confirmed CLI replacement via
`abner rotate-in-place FILE DEGREES --confirm`.

With 4:3 pixel aspect, 160×90 H.264 and delayed AAC, both MOV and MP4
matched FFmpeg's decoded SHA-256 for a 120×64 crop at (10, 6), also
after trimming to 0.2–3.0 seconds. ffprobe reported the audio start moving
from 0.478667 to 0.278667 seconds. mpv image output showed the full
213×90 image. Abner warns before saving a crop. Render for player-independent
bounds. Rotation and reset on SSD copies of ProRes MOV, HEVC MP4 and AVC
MP4 preserved all packet hashes across the five tracks reported by the
verifier. The wide-header and translated-matrix tests use constructed
fixtures. These results do not establish compatibility with every player.

### F5 — Streaming exports

**Complete for supported layouts.** Abner uses `trim::hard` for one hard MP4/MOV interval with
matching extensions, all tracks and no geometry or pipeline work.
Unsupported cases use the prior copier. Recovery jobs keep their old path.
The staged movie is validated before publication. Tests compare H.264
and AAC packet hashes, front moov, duration, cancellation and no-clobber
publication. This route copies existing packets only.

Abner `32b3ea6` produced matched two-second local exports. Switchblade
`ef727da` records ten warm measurements per writer and container in
`benchmarks/frontload-f2.md`. All midpoint seeks landed. MP4 median seek
went from 3.94 to 3.81 ms and MOV from 3.92 to 3.88 ms, below the polling
resolution for a meaningful difference. Six metadata reads per file,
with 342 more bytes for MP4 and 428 more for MOV. Repeat at library scale
and on Tower before making performance claims.

**Chapter edits on Tower.** Abner selects the remaining chapters on the
output timeline and adds the cut origin for `trim::hard`. Explicitly empty
editions remove old chapters. Local and SMB tests covered replacing and
deleting chapters, reopening in Abner and comparing H.264 and AAC packets.
ffprobe confirmed both titles at 0.25 and 1.50 s on both writers. Switchblade
`b9e52d3` records the warm Tower results. Inspection used seven reads in
each case and midpoint seek medians differed by less than 0.1 ms. Large
real exports and cold server access still need separate measurements.

**Matroska and multiple ranges (Abner aa8f2eb).** Matroska renders,
live preview and remuxes now use `mkv::Writer`. Direct AVC/HEVC and AAC
copies with independent cuts avoid a movie intermediate. Abner restores
live Duration in the reserved Info slot and accepts completed MKV or older
intermediate movie checkpoints. For same-container MP4/MOV multi-range
copies, `mp4::Writer` takes compatible audio/video tracks after matching
both indexes. Other track layouts, video-only and conversion cases retain
the previous packet copier.

See Abner `docs/EXPORT-BENCH.md` for the two-range 1.09 GiB synthetic
workload, reproduction, SSD variability and peak RSS. One paired Tower
trial measured 184.629 to 95.867 seconds for MKV and 73.267 to 62.643
seconds for MP4. Repeat on real footage before drawing general speed conclusions.

**Mixed packets and conversions (Abner c8699a0).** Smart repair carries
the encoder's updated AVC or HEVC configuration into Frontload. Resumed
renders can write previously completed packets and new frames through
the same writer. Eighteen AVC/AAC cases cover all MP4, MOV and MKV
source and destination pairs with audio first, both keeping audio and
selecting video only. A separate MKV to MOV check covers asymmetric crop,
rotation and colour. At that point subtitle-bearing movie renders still used FilmCraft.

The MP4 overflow test checked every sample after the media moved. Abner
now recovers Matroska reserve overflow with a verified copy beside the
working file. A direct video-only MKV trial reduced physical writes from
443.56 to 221.67 MiB on SSD and 434.01 to 217.21 MiB on Tower. MOV
conversion stayed within 1 MiB of the previous writer on both volumes.
See Abner docs/EXPORT-BENCH.md for device counter scope and packet checks.

**Final F5 checks.** Abner now uses Frontload for captioned MP4 and MOV
renders, including gap samples. Intermediate GOP repairs leave captions
to the original source. A MOV cut with PCM, ALAC, AAC and captions advanced
a linked timecode counter by ten frames. Discontinuous counters and unmapped
auxiliary tracks are refused. Additional MP4 tests checked ordered packet
hashes and audio decode for Opus, AC-3, E-AC-3, FLAC and MP3. Keep the
existing fallback for incompatible indexes and specialized metadata work.

Abner's real_pipeline_layout test verified unchanged cluster hashes and front
indexes after stamping 3.29 GB and 1.29 GB MKVs. APFS used clone-and-swap,
leaving 80,374 and 83,534 bytes of tag padding respectively. Switchblade
a88e3f5 records the four warm midpoint seeks. See Abner docs/EXPORT-BENCH.md.

**Acceptance criteria.** Inventory gaps in the existing writers against Abner's packet requirements.
Accept copied and newly encoded packets with exact timestamps, codec configuration,
track metadata, chapters and progress. Abner owns interval selection, smart
rendering, GOP repair, cancellation policy, checkpoints and publication.

Reserve front space during the original write. Put SeekHead, Cues, metadata
and Void before clusters, or moov and free before media data. Size for pipeline
documents. Test reserve exhaustion and report any required rewrite. Benchmark
large exports for bytes written, elapsed time and peak memory. Avoid a routine
second full copy. Verify conversion separately and surface unsupported tracks,
metadata losses or sidecars before opting into a conversion.

Migrate one container and output mode at a time. Validate rewritten outputs after
final edits and before publication. Retain rejected partials with path and error,
duration warnings and resume behaviour. Check later pipeline stamps separately.
Keep literal file copies byte-identical. Editing, layout normalization and repair
remain distinct user actions. Measure Switchblade's first seek on Abner outputs.

### F6 — Decide whether to share playback demuxing

**Initial Abner prototype, test only.** The movie_trial reader takes the same
checked file handle as FilmCraft. It compares all sample offsets, sizes,
presentation times, decode clocks, durations and sync tables, then compares
target packets and sync predecessors at selected timestamps. It also checks
the complete display grid against FilmCraft playback. Generated VFR H.264
and HEVC Main 10 fixtures passed. Real HEVC with AAC, video-only HEVC and
ProRes with AAC matched 16,323, 27,059 and 1,774 display times respectively.
Run Abner's ignored real_movie_reader with ABNER_F6_REAL set to a movie.

**Decoded comparisons in Abner.** Both FilmCraft revisions expose
`VideoSamples` and `GopCache`. The Abner test adapter feeds Frontload's
index, codec configuration and packet bytes to those interfaces and uses
`PacketDecoder` for AAC. This avoids a FilmCraft fork change. A shared
reader inside FilmCraft could also keep its container-specific handling
of colour, apertures, clock rebasing and preroll in one place. Retain
the adapter for comparisons while evaluating that tradeoff. Abner's
85543e2 exposes video_times for frame stepping. Switchblade's 2612079
lacks that API and needs separate playback checks.

Two VFR fixtures matched sequential playback on 508 requests. All 60
HEVC Main 10 pictures also matched FFmpeg at native precision. A delayed
AAC tone crossed the threshold four samples after a one-second flash at
48 kHz. Sampled ProRes, HEVC and AVC seeks matched. See Abner
`docs/MOVIE-DECODE.md` for inputs and limits. The adapter remains test-only.

**Decision after the playback trials.** Keep both production players on
FilmCraft. The Frontload adapters passed the tested playback comparisons,
but they duplicate sample-description and timing logic. Switchblade also
needs the existing metadata open. Revisit adoption below FilmCraft when
one index can supply the metadata and packet paths on both revisions.
Earlier Frontload inspection, editing and export paths remain in place.

Abner cancelled before reading and during the fourth packet, resumed on
the correct frame and matched 360 pictures across three concurrent lanes.
Every repeated seek reused its decoded allocation. On three SSD movies,
144 matched pairs each, median paired cold differences were +0.076 ms
(ProRes), +0.193 ms (HEVC) and +0.221 ms (AVC). These are fresh decoder
requests with the file already open. See Abner docs/MOVIE-DECODE.md.

Switchblade matched static grabs, abort and retry, the first hover frame
and live queue pixels after superseded seeks. Its median paired cold
thumbnail differences ranged from −0.236 to +0.083 ms after open.
See Switchblade benchmarks/frontload-f2.md. Neither trial establishes
an end-to-end ingest improvement or a cold physical disk result.

**Original decision criteria.** Compare a FilmCraft packet-source adapter with sharing frontload-containers readers
underneath both libraries. Document fork differences, including Abner's frame
timing and Main 10 needs. Prototype one reader first. Retain app scheduling,
caches, seeking policy and Switchblade thumbnail workers. Keep existing readers
for other formats. Proceed per app only after exact seeks, VFR stepping, A/V
sync, cancellation, concurrent playback and cold and warm latency match baseline.
If neither approach improves maintenance without regressions, keep the current
FilmCraft playback path.

## Release and rollback

Ship each stage separately. Attach fixture results, revisions and benchmark
conditions to each change. For lossless edits compare packet payloads and
timing, allowing only documented presentation changes. Check preserved metadata
independently of layout. For rendered ranges verify decoded boundaries and sync.
Test failure before and during replacement, then reopen and verify recovery.

Run old and new readers on the same inputs in tests. Compare writers on separate
copies. Keep the previous implementation selectable in tests until parity passes.
Roll back by reverting the relevant adapter and dependency pin. Resolve pending
journals with the matching writer before downgrading. Never retry a failed
mutation through another writer on the same file.
