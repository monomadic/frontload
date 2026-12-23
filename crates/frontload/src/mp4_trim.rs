//! The MP4 and MOV half of [`crate::trim`]: the source's `moov` with its sample tables cut to a
//! range, and the bytes of the samples they still name.
use super::{Error, Node, Top, find_raw, full, has_iloc, header, parse_children, put_box, put_header, read_at, rebuild_stbl};
use super::{File, OpenOptions, Path, serialize, set_duration, top_level, track_id, write_copy};
use crate::tags::{Error as TagError, Result as TagResult};
use crate::trim::{Report as Trimmed, unsupported, video_range};
use frontload_containers::isobmff::{self, Sample, Track, TrackKind};
use std::hash::Hasher;
use std::os::unix::fs::FileExt;

fn plain(e: Error) -> TagError {
    match e {
        Error::Io(e) => TagError::Io(e),
        Error::Refused(why) => TagError::Unsupported(why),
        Error::Malformed(why) => TagError::Malformed(why),
        e => TagError::Copy(e.into()),
    }
}

/// Where a track's media sits on the movie's clock.
#[derive(Clone, Copy, Default)]
struct Placed {
    /// Media time shown at 0; below 0 when the track starts late.
    origin: i64,
    /// Media time its edit list ends at.
    end: Option<i64>,
}

fn placed(children: &mut [Node], movie_ts: u32, ts: u32) -> TagResult<Placed> {
    let Some(edts) = find_raw(children, b"edts") else { return Ok(Placed::default()) };
    let (_, hl, _) = header(edts, edts.len() as u64).map_err(plain)?;
    let list = &edts[hl..];
    let (kind, hl, size) = header(list, list.len() as u64).map_err(plain)?;
    if &kind != b"elst" {
        return unsupported("an edit list this code does not read");
    }
    let edits = isobmff::edit_list(&list[hl..size as usize]).map_err(|e| TagError::Malformed(e.into()))?;
    let media = |d: u64| (i128::from(d) * i128::from(ts) / i128::from(movie_ts.max(1))) as i64;
    let late: i64 = edits.iter().take_while(|e| e.media_time < 0).map(|e| media(e.segment_duration)).sum();
    match edits.iter().skip_while(|e| e.media_time < 0).collect::<Vec<_>>()[..] {
        [] => Ok(Placed { origin: -late, end: None }),
        [e] if e.media_rate == 65536 => {
            Ok(Placed { origin: e.media_time - late, end: (e.segment_duration > 0).then(|| e.media_time + media(e.segment_duration)) })
        }
        _ => unsupported("a track whose edit list rearranges it"),
    }
}

/// Uncompressed audio, read a chunk at a time, cut at its own samples.
fn cut_pcm(t: &Track, lo: i64, hi: i64) -> TagResult<Vec<Sample>> {
    let mut out = Vec::new();
    for s in &t.samples {
        if s.duration == 0 || !s.size.is_multiple_of(s.duration) {
            return unsupported("uncompressed audio this code cannot divide");
        }
        let width = s.size / s.duration;
        let first = (lo - s.dts).clamp(0, i64::from(s.duration)) as u32;
        let last = (hi - s.dts).clamp(0, i64::from(s.duration)) as u32;
        if last > first {
            let mut c = *s;
            c.offset += u64::from(first) * u64::from(width);
            c.size = (last - first) * width;
            c.duration = last - first;
            c.dts += i64::from(first);
            c.pts += i64::from(first);
            out.push(c);
        }
    }
    Ok(out)
}

fn stbl(trak: &mut Node) -> Option<&mut Vec<Node>> {
    match trak.child_mut(b"mdia")?.child_mut(b"minf")?.child_mut(b"stbl")? {
        Node::Container { children, .. } => Some(children),
        _ => None,
    }
}

/// Sample tables for uncompressed audio: one entry a sample, as players expect, not one a chunk.
fn pcm_tables(trak: &mut Node, s: &[Sample], unit: u32) -> TagResult<()> {
    let Some(children) = stbl(trak) else { return Err(TagError::Malformed("a track has no stbl".into())) };
    let total: u32 = s.iter().map(|c| c.duration).sum();
    let table = |fields: &[u32]| [vec![0; 4], fields.iter().flat_map(|v| v.to_be_bytes()).collect::<Vec<_>>()].concat();
    let width = s.first().map_or(0, |c| c.size / c.duration);
    children.retain(|n| !n.kind().is_some_and(|k| matches!(&k, b"stts" | b"stsz" | b"stsc" | b"stco")));
    children.push(put_box(b"stts", &if total > 0 { table(&[1, total, 1]) } else { table(&[0]) }));
    children.push(put_box(b"stsz", &table(&[if unit > 0 { unit } else { width }, total])));
    let mut runs: Vec<u32> = Vec::new();
    for (i, c) in s.iter().enumerate() {
        if i == 0 || s[i - 1].duration != c.duration || s[i - 1].description_index != c.description_index {
            runs.extend([i as u32 + 1, c.duration, c.description_index]);
        }
    }
    runs.insert(0, runs.len() as u32 / 3);
    children.push(put_box(b"stsc", &table(&runs)));
    children.push(Node::Offsets(s.iter().map(|c| c.offset).collect()));
    Ok(())
}

/// `edts` for `length` (movie clock) from `media_time`, after `late` of nothing.
fn edits(late: u64, length: u64, media_time: i64) -> Node {
    let list: Vec<(u64, i64)> = (late > 0).then_some((late, -1)).into_iter().chain([(length, media_time)]).collect();
    let wide = list.iter().any(|e| e.0 > u64::from(u32::MAX) || i32::try_from(e.1).is_err());
    let mut b = full(u8::from(wide));
    b.extend((list.len() as u32).to_be_bytes());
    for (d, t) in list {
        if wide {
            b.extend(d.to_be_bytes());
            b.extend(t.to_be_bytes());
        } else {
            b.extend((d as u32).to_be_bytes());
            b.extend((t as i32).to_be_bytes());
        }
        b.extend(65536u32.to_be_bytes());
    }
    let mut elst = Vec::new();
    put_header(&mut elst, b"elst", b.len() as u64);
    elst.extend(b);
    put_box(b"edts", &elst)
}

/// Cut one track to the range. Returns its samples, on the source's offsets, and its length on
/// the movie's clock.
fn cut_track(trak: &mut Node, t: &Track, movie_ts: u32, (a, b): (f64, f64), out: &mut Trimmed) -> TagResult<(Vec<Sample>, u64)> {
    let Node::Container { children, .. } = &mut *trak else { return Err(TagError::Malformed("no trak".into())) };
    let place = placed(children, movie_ts, t.timescale)?;
    let media = |s: f64| (s * f64::from(t.timescale)).round() as i64 + place.origin;
    let (lo, hi) = (media(a), media(b));
    let mut unit = 0;
    let (mut lo, mut end) = (lo, hi);
    let mut kept = if t.kind == TrackKind::Video {
        let frames: Vec<_> = t.samples.iter().map(|s| (s.pts, s.is_sync)).collect();
        // The caller's seconds and the edit list are both rounded.
        let slack = i64::from(t.timescale.div_ceil(movie_ts.max(1)).max(t.timescale / 10_000)) + 1;
        let (kept, extra) = video_range(&frames, lo, hi, slack)?;
        out.extra_frames += extra;
        if (frames[kept[0]].0 - lo).abs() <= slack {
            lo = frames[kept[0]].0;
        }
        kept.into_iter().map(|i| t.samples[i]).collect()
    } else if t.pcm_chunked {
        let sizes = stbl(trak).and_then(|c| find_raw(c, b"stsz")).and_then(|z| z.get(12..16)).map(|z| u32::from_be_bytes([z[0], z[1], z[2], z[3]]));
        unit = sizes.unwrap_or(0);
        cut_pcm(t, lo, hi)?
    } else {
        // Whole packets; the edit list says where in the first one to start. From the very
        // start, an encoder's lead-in stays too.
        let lead = a == 0.;
        t.samples.iter().filter(|s| (lead || s.pts + i64::from(s.duration) > lo) && s.pts < hi).copied().collect::<Vec<_>>()
    };
    out.packets += kept.len() as u64;
    end = end.min(place.end.unwrap_or(i64::MAX)).min(kept.iter().map(|s| s.pts + i64::from(s.duration)).max().unwrap_or(lo));
    let first = kept.first().map_or(0, |s| s.dts);
    for s in &mut kept {
        s.dts -= first;
        s.pts -= first;
    }
    let mut cut = t.clone();
    cut.samples = kept;
    let mut media_len = rebuild_stbl(trak, &cut).map_err(plain)?;
    if t.pcm_chunked {
        pcm_tables(trak, &cut.samples, unit)?;
        media_len = cut.samples.iter().map(|s| u64::from(s.duration)).sum();
    }
    // Tables about samples by number, which are no longer those samples.
    if let Some(children) = stbl(trak) {
        children.retain(|n| !n.kind().is_some_and(|k| matches!(&k, b"cslg" | b"stps" | b"stsh" | b"stdp" | b"padb" | b"subs")));
    }
    let movie =
        |d: i64| (i128::from(d.max(0)) * i128::from(movie_ts) + i128::from(t.timescale / 2)).div_euclid(i128::from(t.timescale.max(1))) as u64;
    let (late, begin) = ((first - lo).max(0), lo.max(first));
    let shown = if cut.samples.is_empty() { 0 } else { movie(end - begin) };
    let Node::Container { children, .. } = &mut *trak else { return Err(TagError::Malformed("no trak".into())) };
    children.retain(|n| n.kind() != Some(*b"edts"));
    let length = if shown > 0 {
        let at = children.iter().position(|n| n.kind() == Some(*b"mdia")).unwrap_or(children.len());
        children.insert(at, edits(movie(late), shown, begin - first));
        movie(late) + shown
    } else {
        0
    };
    if let Some(b) = find_raw(children, b"tkhd") {
        set_duration(b, length).map_err(plain)?;
    }
    if let Some(Node::Container { children, .. }) = trak.child_mut(b"mdia")
        && let Some(b) = find_raw(children, b"mdhd")
    {
        set_duration(b, media_len).map_err(plain)?;
    }
    Ok((cut.samples, length))
}

pub(crate) fn write(src: &Path, dst: &Path, range: (f64, f64), stop: &dyn Fn() -> bool) -> TagResult<Trimmed> {
    let mut f = File::open(src)?;
    let m = isobmff::open(&f).map_err(|e| TagError::Malformed(e.into()))?;
    if m.tracks.iter().filter(|t| t.kind == TrackKind::Video).count() > 1 {
        return unsupported("more than one video track");
    }
    let tops = top_level(&mut f).map_err(plain)?;
    for t in tops.iter().filter(|t| &t.kind == b"meta") {
        if has_iloc(&read_at(&mut f, t.offset, t.size).map_err(plain)?).map_err(plain)? {
            return unsupported("the file has item locations (iloc)");
        }
    }
    let Some(moov) = tops.iter().find(|t| &t.kind == b"moov") else { return Err(TagError::Malformed("no moov".into())) };
    let raw = read_at(&mut f, moov.offset, moov.size).map_err(plain)?;
    let (_, hl, _) = header(&raw, moov.size).map_err(plain)?;
    // The range is on the original clock, so an earlier soft trim comes off first.
    let body = crate::presentation::without_trim(&raw[hl..])?;
    let mut tree = parse_children(&body).map_err(plain)?;
    tree.retain(|n| n.kind() != Some(*b"mvex"));

    let mut out = Trimmed::default();
    let mut planned: Vec<(u32, Vec<Sample>)> = Vec::new();
    let mut length = 0;
    for trak in tree.iter_mut().filter(|n| n.kind() == Some(*b"trak")) {
        let t = track_id(trak).and_then(|id| m.tracks.iter().find(|t| t.id == id));
        let Some(t) = t else { return Err(TagError::Malformed("a track that is not in the file".into())) };
        let (samples, shown) = cut_track(trak, t, m.timescale, range, &mut out)?;
        length = length.max(shown);
        planned.push((t.id, samples));
    }
    if length == 0 {
        return unsupported("the range holds nothing");
    }
    if let Some(b) = find_raw(&mut tree, b"mvhd") {
        set_duration(b, length).map_err(plain)?;
    }

    // The samples' bytes, in the order the source has them, so its interleaving stays.
    let mut spans: Vec<(u64, u64)> = planned.iter().flat_map(|p| &p.1).map(|s| (s.offset, s.offset + u64::from(s.size))).collect();
    spans.sort_unstable();
    let mut pieces: Vec<(u64, u64, u64)> = Vec::new(); // (from, to, place in the new mdat)
    for (from, to) in spans {
        match pieces.last_mut() {
            Some(p) if from <= p.1 => p.1 = p.1.max(to),
            _ => pieces.push((from, to, 0)),
        }
    }
    let mut media = 0;
    for p in &mut pieces {
        p.2 = media;
        media += p.1 - p.0;
    }
    let place = |o: u64| pieces.get(pieces.partition_point(|p| p.1 <= o)).map_or(0, |p| p.2 + o.saturating_sub(p.0));

    let others: Vec<&Top> = tops
        .iter()
        .filter(|t| !matches!(&t.kind, b"ftyp" | b"moov" | b"mdat" | b"free" | b"skip" | b"wide" | b"moof" | b"mfra" | b"sidx" | b"styp"))
        .collect();
    let ftyp = tops.iter().find(|t| &t.kind == b"ftyp");
    let room = crate::mp4::DEFAULT_METADATA_ROOM;
    let mut mdat = Vec::new();
    put_header(&mut mdat, b"mdat", media);
    let base = |moov: u64| ftyp.map_or(0, |t| t.size) + 8 + moov + room + others.iter().map(|t| t.size).sum::<u64>() + mdat.len() as u64;
    let narrow = serialize(&tree, false, &|o| o).len() as u64;
    let wide = base(narrow) + media > u64::from(u32::MAX);
    let at = base(if wide { serialize(&tree, true, &|o| o).len() as u64 } else { narrow });
    let body = serialize(&tree, wide, &|o| at + place(o));
    let mut moov = Vec::with_capacity(body.len() + 8);
    put_header(&mut moov, b"moov", body.len() as u64);
    moov.extend(body);

    let file = OpenOptions::new().write(true).create_new(true).open(dst)?;
    write_copy(&mut f, file, ftyp, &moov, room, &others).map_err(plain)?;
    let file = OpenOptions::new().read(true).write(true).open(dst)?;
    file.write_all_at(&mdat, at - mdat.len() as u64)?;
    let mut sums = [std::hash::DefaultHasher::new(), std::hash::DefaultHasher::new()];
    let mut buf = vec![0; 1 << 20];
    for reading in [false, true] {
        for &(from, to, place) in &pieces {
            let mut done = 0;
            while from + done < to {
                if stop() {
                    return unsupported("stopped");
                }
                let part = &mut buf[..((to - from - done).min(1 << 20)) as usize];
                if reading {
                    file.read_exact_at(part, at + place + done)?;
                } else {
                    f.read_exact_at(part, from + done)?;
                    file.write_all_at(part, at + place + done)?;
                }
                sums[usize::from(reading)].write(part);
                done += part.len() as u64;
            }
        }
        file.sync_all()?;
    }
    // The bytes are the source's, and every track names the ones it was meant to.
    let new = isobmff::open(&file).map_err(|e| TagError::Copy(e.into()))?;
    let named = |s: &[Sample], map: &dyn Fn(u64) -> u64| {
        let mut runs: Vec<(u64, u64)> = Vec::new();
        for s in s {
            let from = map(s.offset);
            match runs.last_mut() {
                Some(r) if r.1 == from => r.1 += u64::from(s.size),
                _ => runs.push((from, from + u64::from(s.size))),
            }
        }
        runs
    };
    let same = sums[0].finish() == sums[1].finish()
        && planned.iter().all(|(id, s)| {
            new.tracks
                .iter()
                .find(|t| t.id == *id)
                .is_some_and(|t| (t.pcm_chunked || t.samples.len() == s.len()) && named(&t.samples, &|o| o) == named(s, &|o| at + place(o)))
        });
    if !same {
        return Err(TagError::Copy("the new file does not hold the packets it should".into()));
    }
    Ok(out)
}
