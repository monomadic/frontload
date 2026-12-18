# Container policy

Every app reads and writes MKV, MP4 and MOV through `frontload`, and new files and normalized copies follow
these rules. The point is fast seeking on slow network drives, where every seek to the end of a
file costs a round trip, and editing metadata in place, without rewriting the media.

## Writing

**Reserve space up front, always.**

- **MKV and WebM.** A Void right after `Tracks`, sized from the expected duration
  (`mkv::reserve_for`). At finish the Cues go into it, with a Void over the rest as room for tags.
  The SeekHead, Info, Tracks and Cues then sit in the first bytes of the file.
- **MP4 and MOV.** A `free` box right after `ftyp`, sized from the expected sample count
  (`mp4::moov_reserve_for`, 32 bytes a sample, more than any sample table needs). At finish the
  `moov` goes into it, followed by a `free` box over the rest. No media is moved.
- If more frames come than planned, MKV Cues go after the clusters (and `check` reports it), and
  the MP4 writer shifts the media to put the `moov` in front anyway.

**Never write a Matroska Duration of 0.** Readers take 0 as unknown. The writer holds Duration's
place with a Void and writes it at finish, only when the file has a length. A file that is never
finished has no Duration, which says the same thing honestly.

**Never write fragmented MP4.** `frontload::mp4` offers only the progressive writer.

## Reading

**A Duration of 0 is unknown.** `probe` returns `None` for it; the Matroska demuxer falls back to
the end of the last sample, as it does when Duration is missing.

## Checking

`frontload::check(path)` reads only the headers and lists every rule a file breaks.

## Editing existing files

Metadata edits preserve media bytes. A changed MP4 or MOV header must precede media and
leave at least 4096 bytes of contiguous padding. Otherwise the editor makes a checked
front-loaded copy with fresh room. Unchanged files are left alone. Matroska edits preserve
the existing layout while they fit and can consume the available Void. Use the MKV copy
operation to normalize the index or replenish padding. Low-level patch writes do not
normalize containers. Use check to inspect layout independently of structural validity.

## Converting

`frontload::convert` writes the new file through the policy writers and then the lossless copy,
so a converted file follows these rules like any other. Nothing is re-encoded, and nothing the
target cannot hold is dropped silently: it goes to a sidecar, and the report says so.
