//! Absolute presentation edits over the original samples. One operation per transaction.
use crate::{
    edit::{Changes, Plan},
    mkv,
    mp4::{
        boxes::{Bx, parse, put},
        edit::{MATRIX, Mp4Edit, trak_handler},
    },
    tags::{Error, Result},
};
use std::{fs::File, path::Path};

/// Rectangles are coded pixels. Angles are absolute counterclockwise degrees.
/// Trim bounds are seconds on the original presentation clock.
#[derive(Clone, Copy, Debug)]
pub enum Edit {
    /// Left, top, width, height. None restores full frame.
    Crop(Option<[u32; 4]>),
    /// A multiple of 90 degrees.
    Rotate(i16),
    /// A soft trim: every sample stays, and the file says which to play. Half-open range; None
    /// restores original timing. MP4 and MOV only ([`crate::trim::soft_refusal`]); chapters are
    /// moved with it, and come back with it. [`crate::trim::hard`] leaves the rest out instead.
    Trim(Option<(f64, f64)>),
}
/// Ordered chapters are no substitute: they take over the file's own chapters, and many players
/// ignore them.
pub(crate) const NO_MATROSKA_TRIM: &str = "Matroska cannot say where playback starts and ends";
fn unsupported(msg: &str) -> Error {
    Error::Unsupported(msg.to_owned().into())
}
fn require(ok: bool, msg: &str) -> Result<()> {
    if ok { Ok(()) } else { Err(unsupported(msg)) }
}
fn one<'a>(kids: &'a mut [Bx], id: &[u8; 4]) -> Result<&'a mut Bx> {
    let mut matches = kids.iter_mut().filter(|k| &k.kind == id);
    let b = matches.next().ok_or_else(|| unsupported("missing movie field"))?;
    require(matches.next().is_none(), "duplicate movie field")?;
    Ok(b)
}
fn u32at(b: &[u8], i: usize) -> Result<u32> {
    Ok(u32::from_be_bytes(b.get(i..i + 4).ok_or_else(|| unsupported("short movie field"))?.try_into().unwrap()))
}
fn ticks(value: f64) -> Result<u32> {
    require(value.is_finite() && value >= 0. && value.round() < u32::MAX as f64, "time outside version-zero bounds")?;
    Ok(value.round() as u32)
}
fn header(b: &Bx, min: usize) -> Result<Vec<u8>> {
    let p = b.payload();
    require(p.len() >= min && p[0] <= 1 && p.len() >= min + wide(p), "incomplete or unsupported movie header")?;
    Ok(p.to_vec())
}
// Version one widens creation time, modification time and duration.
// Keep the original bytes and only replace the low word of bounded durations.
fn wide(p: &[u8]) -> usize {
    12 * usize::from(p[0])
}
fn id_or_scale(p: &[u8]) -> Result<u32> {
    u32at(p, if p[0] == 1 { 20 } else { 12 })
}
fn duration_at(p: &[u8], offset: usize) -> Result<u32> {
    require(p[0] == 0 || u32at(p, offset + 8)? == 0, "duration exceeds reversible marker range")?;
    u32at(p, offset + wide(p))
}
impl Edit {
    /// Preview placement and workspace. Applying checks source identity again.
    pub fn plan(self, path: &Path) -> Result<Plan> {
        self.validate()?;
        Changes::default().prepare(path, None, Some(self))
    }

    /// Estimate costs without taking a write lock or recovering pending journals.
    pub fn preview(self, path: &Path) -> Result<crate::edit::Preview> {
        self.validate()?;
        Changes::default().preview_with(path, None, Some(self))
    }

    fn validate(self) -> Result<()> {
        if let Self::Rotate(angle) = self {
            require(angle % 90 == 0, "expected quarter turns")?;
        }
        Ok(())
    }
    pub(crate) fn matroska(self, path: &Path, file: &mut fastmkv::Mkv) -> Result<()> {
        let f =
            mkv::open_with(File::open(path)?, &mkv::OpenOptions { index: false, ..Default::default() }).map_err(|e| Error::Malformed(e.into()))?;
        require(f.doc_type == "matroska", "requires Matroska")?;
        let mut videos = f.tracks.iter().filter(|t| t.kind == mkv::TrackKind::Video);
        let n = videos.next().ok_or_else(|| unsupported("missing video"))?.number;
        require(videos.next().is_none(), "multiple video tracks")?;
        match self {
            Self::Crop(rect) => file.set_crop(n, rect),
            Self::Rotate(angle) => {
                let a = angle.rem_euclid(360);
                file.set_rotation(
                    n,
                    match a {
                        0 => None,
                        270 => Some(-90.),
                        _ => Some(f64::from(a)),
                    },
                )
            }
            Self::Trim(_) => return Err(unsupported(NO_MATROSKA_TRIM)),
        }
        .map_err(|e| Error::Unsupported(e.into()))
    }
    pub(crate) fn movie(self, body: &[u8]) -> Result<Mp4Edit> {
        let mut moov = parse(body)?;
        require(!moov.iter().any(|k| &k.kind == b"mvex"), "fragmented movie")?;
        let mut mv = header(one(&mut moov, b"mvhd")?, 100)?;
        let scale = id_or_scale(&mv)?;
        let duration = duration_at(&mv, 16)?;
        require(scale > 0 && duration > 0, "invalid movie timing")?;
        let prior = if moov.iter().any(|b| &b.kind == b"fltv") {
            let p = one(&mut moov, b"fltv")?.payload();
            require(p.len() == 12 && p.starts_with(b"FLV1") && u32at(p, 8)? == duration, "invalid movie trim marker")?;
            Some(u32at(p, 4)?)
        } else {
            None
        };
        let chapter_ids: Vec<u32> = moov.iter().filter(|k| &k.kind == b"trak").flat_map(crate::chapters::chap_refs).collect();
        let mut video_count = 0;
        let mut timing = None;
        let mut marked = None;
        for track in moov.iter_mut().filter(|k| &k.kind == b"trak") {
            let kind = trak_handler(track).ok_or_else(|| unsupported("missing handler"))?;
            let video = &kind == b"vide";
            if video {
                video_count += 1;
            }
            let kids = track.kids(0)?;
            if let Self::Trim(range) = self {
                let chapters = chapter_ids.contains(&id_or_scale(&header(one(kids, b"tkhd")?, 84)?)?);
                require(
                    video || &kind == b"soun" || chapters,
                    "it has a track that is not video, sound or chapters, which would not move with the trim",
                )?;
                let has = kids.iter().any(|b| &b.kind == b"fltr");
                require(marked.replace(has).is_none_or(|v| v == has), "partial trim markers")?;
                let result = trim(kids, scale, duration, range, chapters)?;
                if let Some(prev) = timing {
                    require(prev == result, "inconsistent track edits")?;
                }
                timing = Some(result);
            } else if video {
                geometry(kids, self)?;
            }
        }
        require(video_count == 1, "it does not have exactly one video track")?;
        if let Some(((_, prior_start), new_duration)) = timing {
            require(prior.is_some() == marked.unwrap_or(false) && prior.unwrap_or(0) == prior_start, "stale movie trim marker")?;
            if let Self::Trim(range) = self {
                chapter_list(&mut moov, scale, prior.map(|start| (start, start + duration)), range)?;
            }
            moov.retain(|b| &b.kind != b"fltv");
            if let Self::Trim(Some((start, _))) = self {
                let mut p = b"FLV1".to_vec();
                p.extend(ticks(start * f64::from(scale))?.to_be_bytes());
                p.extend(new_duration.to_be_bytes());
                moov.insert(0, Bx::leaf(b"fltv", &p));
            }
            let at = 16 + wide(&mv);
            mv[at..at + 4].copy_from_slice(&new_duration.to_be_bytes());
            *one(&mut moov, b"mvhd")? = Bx::leaf(b"mvhd", &mv);
        }
        let bytes = moov.iter().flat_map(Bx::bytes).collect::<Vec<_>>();
        Ok(Mp4Edit { body: Box::new(move |_| Ok(bytes.clone())), samples: vec![] })
    }
}

fn geometry(kids: &mut [Bx], op: Edit) -> Result<()> {
    let mut full = header(one(kids, b"tkhd")?, 84)?;
    let offset = wide(&full);
    let tk = &mut full[offset..];
    let matrix = |angle: i16, w: u32, h: u32| {
        let (c, s): (i32, i32) = match angle.rem_euclid(360) {
            90 => (0, 65536),
            180 => (-65536, 0),
            270 => (0, -65536),
            _ => (65536, 0),
        };
        let (x, y) = match angle.rem_euclid(360) {
            90 => (0, w),
            180 => (w, h),
            270 => (h, 0),
            _ => (0, 0),
        };
        [c, -s, 0, s, c, 0, x as i32, y as i32, MATRIX[8]].into_iter().flat_map(i32::to_be_bytes).collect::<Vec<_>>()
    };
    let translated = tk[64..72] != [0; 8];
    let dims = |p: &[u8]| -> Result<(u32, u32)> {
        if !translated {
            return Ok((0, 0));
        }
        let (w, h) = (u32at(p, 76)?, u32at(p, 80)?);
        require(w <= i32::MAX as u32 && h <= i32::MAX as u32, "translation overflow")?;
        Ok((w, h))
    };
    let (w, h) = dims(tk)?;
    let angle = [0, 90, 180, 270].into_iter().find(|&a| matrix(a, w, h) == tk[40..76]).ok_or_else(|| unsupported("noncanonical track transform"))?;
    match op {
        Edit::Rotate(_) => (),
        Edit::Crop(rect) => {
            let aperture = kids.iter().any(|b| &b.kind == b"tapt");
            let mut boxes = &mut *kids;
            for id in [b"mdia", b"minf", b"stbl"] {
                boxes = one(boxes, id)?.kids(0)?;
            }
            let stsd = one(boxes, b"stsd")?;
            require(u32at(stsd.payload(), 4)? == 1, "multiple sample descriptions")?;
            let [entry] = stsd.kids(8)?.as_mut_slice() else { return Err(unsupported("ambiguous sample entry")) };
            require(
                matches!(&entry.kind, b"avc1" | b"avc3" | b"hvc1" | b"hev1" | b"apch" | b"apcn" | b"apcs" | b"apco" | b"ap4h" | b"av01" | b"vp09"),
                "unsupported visual sample entry",
            )?;
            let wh = u32at(entry.payload(), 24)?;
            let (w, h) = (wh >> 16, wh & 65535);
            let fields = entry.kids(78)?;
            let mut aspect = None;
            let (mut old_w, mut old_h) = (w, h);
            for b in fields.iter() {
                if &b.kind == b"pasp" {
                    let (n, d) = (u32at(b.payload(), 0)?, u32at(b.payload(), 4)?);
                    require(b.payload().len() == 8 && n > 0 && d > 0 && aspect.replace((n, d)).is_none(), "invalid pixel aspect")?;
                }
                if &b.kind == b"clap" {
                    let p = b.payload();
                    require(
                        p.len() == 32 && u32at(p, 4)? == 1 && u32at(p, 12)? == 1 && u32at(p, 20)? == 2 && u32at(p, 28)? == 2,
                        "unsupported clean aperture",
                    )?;
                    old_w = u32at(p, 0)?;
                    old_h = u32at(p, 8)?;
                    require(old_w > 0 && old_h > 0 && old_w <= w && old_h <= h, "invalid clean aperture")?;
                    for (span, at) in [(w - old_w, 16), (h - old_h, 24)] {
                        let pos = i64::from(span) + i64::from(u32at(p, at)? as i32);
                        require(pos % 2 == 0 && (0..=2 * i64::from(span)).contains(&pos), "invalid aperture offset")?;
                    }
                }
            }
            let (n, d) = aspect.unwrap_or((1, 1));
            let display = |width: u32| -> Result<u32> {
                let v = (u64::from(width) << 16) * u64::from(n) / u64::from(d);
                require(v > 0 && v <= u64::from(u32::MAX), "invalid display width")?;
                Ok(v as u32)
            };
            require(
                fields.iter().filter(|b| &b.kind == b"clap").count() <= 1
                    && u32at(tk, 76)? == (if aperture { old_w << 16 } else { display(old_w)? })
                    && u32at(tk, 80)? == old_h << 16,
                "unsupported track display geometry",
            )?;
            let [x, y, cw, ch] = rect.unwrap_or([0, 0, w, h]);
            require(
                cw > 0 && ch > 0 && x.checked_add(cw).is_some_and(|v| v <= w) && y.checked_add(ch).is_some_and(|v| v <= h),
                "crop outside coded image",
            )?;
            let p = [cw, 1, ch, 1, (2 * x + cw).wrapping_sub(w), 2, (2 * y + ch).wrapping_sub(h), 2]
                .into_iter()
                .flat_map(u32::to_be_bytes)
                .collect::<Vec<_>>();
            put(fields, |b| &b.kind == b"clap", rect.map(|_| Bx::leaf(b"clap", &p)));
            // QuickTime stores coded dimensions in tkhd and square-pixel
            // dimensions in clef. Leave production and encoded apertures intact.
            let width = if aperture {
                let fields = one(kids, b"tapt")?.kids(0)?;
                require(fields.len() == 3, "unsupported aperture layout")?;
                for (id, width, height) in [(b"prof", display(w)? >> 16, h), (b"enof", w, h), (b"clef", display(old_w)? >> 16, old_h)] {
                    let p = one(fields, id)?.payload();
                    require(
                        p.len() == 12 && u32at(p, 0)? == 0 && u32at(p, 4)? == width << 16 && u32at(p, 8)? == height << 16,
                        "unsupported QuickTime aperture",
                    )?;
                }
                let clean = display(cw)? & 0xffff0000;
                require(clean > 0, "empty clean aperture")?;
                *one(fields, b"clef")? = Bx::leaf(b"clef", &[0, clean, ch << 16].into_iter().flat_map(u32::to_be_bytes).collect::<Vec<_>>());
                cw << 16
            } else {
                display(cw)?
            };
            tk[76..80].copy_from_slice(&width.to_be_bytes());
            tk[80..84].copy_from_slice(&(ch << 16).to_be_bytes());
        }
        _ => unreachable!(),
    }
    let (w, h) = dims(tk)?;
    let out = if let Edit::Rotate(a) = op { a } else { angle };
    tk[40..76].copy_from_slice(&matrix(out, w, h));
    *one(kids, b"tkhd")? = Bx::leaf(b"tkhd", &full);
    Ok(())
}

fn edit_list(edits: &[(u32, u32)], wide: bool) -> Bx {
    let mut bytes = vec![u8::from(wide), 0, 0, 0];
    bytes.extend((edits.len() as u32).to_be_bytes());
    for &(len, time) in edits {
        if wide {
            bytes.extend(0u32.to_be_bytes());
        }
        bytes.extend(len.to_be_bytes());
        if wide {
            bytes.extend(if time == u32::MAX { u32::MAX } else { 0 }.to_be_bytes());
        }
        bytes.extend(time.to_be_bytes());
        bytes.extend(65536u32.to_be_bytes());
    }
    Bx::new(b"edts", vec![], vec![Bx::leaf(b"elst", &bytes)])
}

/// The Nero chapter list, `moov/udta/chpl`, holds plain times that no edit list moves. It is
/// rewritten for the range, and its original waits in `flcp` for the trim to come off.
fn chapter_list(moov: &mut Vec<Bx>, scale: u32, prior: Option<(u32, u32)>, range: Option<(f64, f64)>) -> Result<()> {
    require(moov.iter().filter(|b| &b.kind == b"flcp").count() <= 1, "duplicate chapter marker")?;
    let saved = moov.iter().find(|b| &b.kind == b"flcp").map(|b| b.payload().to_vec());
    require(saved.is_none() || prior.is_some(), "stale chapter marker")?;
    require(moov.iter().filter(|b| &b.kind == b"udta").count() <= 1, "duplicate movie user data")?;
    let now = match moov.iter_mut().find(|b| &b.kind == b"udta") {
        Some(udta) => {
            let mut lists = udta.kids(0)?.iter().filter(|b| &b.kind == b"chpl");
            let first = lists.next().map(|b| b.payload().to_vec());
            require(lists.next().is_none(), "duplicate chapter list")?;
            first
        }
        None => None,
    };
    let units = |s: f64| (s * 1e7).round() as u64;
    if let Some((start, end)) = prior {
        let expected = saved
            .as_deref()
            .map(|p| shift_chapters(p, units(f64::from(start) / f64::from(scale)), units(f64::from(end) / f64::from(scale))))
            .transpose()?;
        require(expected == now, "the chapters changed since the trim")?;
    }
    let Some(original) = saved.or(now) else { return Ok(()) };
    moov.retain(|b| &b.kind != b"flcp");
    let new = match range {
        Some((a, b)) => {
            // On the movie's clock, as the marker says it.
            let on = |s: f64| Ok::<_, Error>(units(f64::from(ticks(s * f64::from(scale))?) / f64::from(scale)));
            let shifted = shift_chapters(&original, on(a)?, on(b)?)?;
            moov.push(Bx::leaf(b"flcp", &original));
            shifted
        }
        None => original,
    };
    put(one(moov, b"udta")?.kids(0)?, |b| &b.kind == b"chpl", Some(Bx::leaf(b"chpl", &new)));
    Ok(())
}

/// A `chpl` payload cut to `a..b`, in its own units of 100 ns. The chapter running at `a` starts
/// at 0.
fn shift_chapters(p: &[u8], a: u64, b: u64) -> Result<Vec<u8>> {
    let count = match p.first() {
        Some(0) => 4,
        Some(1) => 8,
        _ => return Err(unsupported("unsupported chapter list")),
    };
    require(p.len() > count, "short chapter list")?;
    let mut list: Vec<(u64, &[u8])> = Vec::new();
    let mut at = count + 1;
    for _ in 0..p[count] {
        let (start, rest) = p.get(at..).and_then(|e| e.split_first_chunk()).ok_or_else(|| unsupported("short chapter list"))?;
        let title = rest.first().and_then(|n| rest.get(..=usize::from(*n))).ok_or_else(|| unsupported("short chapter list"))?;
        list.push((u64::from_be_bytes(*start), title));
        at += 8 + title.len();
    }
    require(at == p.len() && list.windows(2).all(|w| w[0].0 <= w[1].0), "unsupported chapter list")?;
    let first = list.partition_point(|c| c.0 <= a).saturating_sub(1);
    let kept: Vec<_> = list[first.min(list.len())..].iter().filter(|c| c.0 < b).collect();
    let mut out = p[..count].to_vec();
    out.push(kept.len() as u8);
    for (start, title) in kept {
        out.extend(start.saturating_sub(a).to_be_bytes());
        out.extend(*title);
    }
    Ok(out)
}

/// Whether a trim could be planned at all, whatever its range.
pub(crate) fn check_trim(path: &Path) -> Result<()> {
    let mut f = File::open(path)?;
    let tops = crate::mp4::boxes::top_level(&mut f)?;
    let moov = tops.iter().find(|t| &t.kind == b"moov").ok_or_else(|| Error::Malformed("no moov".into()))?;
    let raw = crate::mp4::boxes::read_at(&mut f, moov.offset, moov.size)?;
    let (_, hl, _) = crate::mp4::boxes::header(&raw, moov.size)?;
    let scale = id_or_scale(&header(one(&mut parse(&raw[hl..])?, b"mvhd")?, 100)?)?;
    Edit::Trim(Some((0., 1. / f64::from(scale.max(1))))).movie(&raw[hl..]).map(|_| ())
}

/// A moov body with its soft trim, if it has one, taken off.
pub(crate) fn without_trim(body: &[u8]) -> Result<Vec<u8>> {
    if body.starts_with(TRIM_HEADER) { (Edit::Trim(None).movie(body)?.body)(0) } else { Ok(body.to_vec()) }
}

// Store only scalar timing, never serialized boxes from an untrusted source. (`flcp` is the one
// exception: a chapter list, read through before it is put back.)
// Each track retains its own encoder delay and original presentation length.
/// Where each sample of a track starts, on its own clock.
fn sample_starts(stbl: &mut [Bx]) -> Result<Vec<u32>> {
    let p = one(stbl, b"stts")?.payload();
    require(p.len() >= 8 && p.len() as u64 == 8 + 8 * u64::from(u32at(p, 4)?), "invalid sample times")?;
    let (mut at, mut out) = (0u32, Vec::new());
    for run in p[8..].as_chunks::<8>().0 {
        for _ in 0..u32at(run, 0)? {
            require(out.len() < 1 << 16, "too many chapters")?;
            out.push(at);
            at = at.checked_add(u32at(run, 4)?).ok_or_else(|| unsupported("invalid sample times"))?;
        }
    }
    Ok(out)
}

/// The edits that show `length` from `start`, both on the movie's clock, of media that begins at
/// `base`. Chapters give their `starts`: one that is already running at `start` is shown from its
/// own beginning for what is left of it, because FFmpeg misplaces every sample after an edit that
/// begins inside one. The title is the same all through, so nothing else changes.
fn edits(base: u32, start: u32, length: u32, (scale, rate): (u32, u32), starts: &[u32]) -> Result<Vec<(u32, u32)>> {
    let time = ticks(f64::from(start) * f64::from(rate) / f64::from(scale))?;
    let time = base.checked_add(time).filter(|v| *v <= i32::MAX as u32).ok_or_else(|| unsupported("media offset overflow"))?;
    let next = starts.partition_point(|s| *s <= time);
    let Some(&running) = next.checked_sub(1).and_then(|i| starts.get(i)).filter(|s| **s < time) else { return Ok(vec![(length, time)]) };
    let left = match starts.get(next) {
        Some(n) => ticks(f64::from(n.saturating_sub(base)) * f64::from(scale) / f64::from(rate))?.saturating_sub(start),
        None => length,
    };
    Ok(match starts.get(next) {
        Some(&n) if left == 0 => vec![(length, n)],
        Some(&n) if left < length => vec![(left, running), (length - left, n)],
        _ => vec![(length, running)],
    })
}

fn trim(kids: &mut Vec<Bx>, scale: u32, duration: u32, range: Option<(f64, f64)>, chapters: bool) -> Result<((u32, u32), u32)> {
    let mut tk = header(one(kids, b"tkhd")?, 84)?;
    let track = duration_at(&tk, 20)?;
    let md = header(one(one(kids, b"mdia")?.kids(0)?, b"mdhd")?, 24)?;
    let rate = id_or_scale(&md)?;
    let media = duration_at(&md, 16)?;
    require(rate > 0 && media > 0, "missing media timing")?;
    // mdhd measures decode time. Reordered video can present past that
    // duration by its composition delay, which the initial elst skips.
    let mut boxes = &mut *kids;
    for id in [b"mdia", b"minf", b"stbl"] {
        boxes = one(boxes, id)?.kids(0)?;
    }
    let mut delay = 0;
    if boxes.iter().any(|k| &k.kind == b"ctts") {
        let p = one(boxes, b"ctts")?.payload();
        require(p.len() >= 8 && p[0] <= 1 && p.len() as u64 == 8 + 8 * u64::from(u32at(p, 4)?), "invalid composition offsets")?;
        for entry in p[8..].chunks_exact(8) {
            let value = u32at(entry, 4)?;
            if p[0] == 0 || value <= i32::MAX as u32 {
                delay = delay.max(value);
            }
        }
    }
    let starts = if chapters { sample_starts(boxes)? } else { Vec::new() };
    let mut current = Vec::new();
    let mut wide_list = false;
    let edited = kids.iter().any(|b| &b.kind == b"edts");
    if edited {
        let boxes = one(kids, b"edts")?.kids(0)?;
        let [list] = boxes.as_slice() else { return Err(unsupported("complex edit container")) };
        let p = list.payload();
        require(&list.kind == b"elst" && p.len() >= 20 && matches!(u32at(p, 0)?, 0 | 0x01000000), "unsupported edit header")?;
        wide_list = p[0] == 1;
        let stride = if wide_list { 20 } else { 12 };
        require(p.len() as u64 == 8 + stride * u64::from(u32at(p, 4)?), "invalid edit count")?;
        for e in p[8..].chunks_exact(stride as usize) {
            let len = u32at(e, if wide_list { 4 } else { 0 })?;
            let time = u32at(e, e.len() - 8)?;
            require(
                len > 0
                    && u32at(e, e.len() - 4)? == 65536
                    && (time <= i32::MAX as u32 || time == u32::MAX)
                    && (!wide_list || (u32at(e, 0)? == 0 && u32at(e, 8)? == if time == u32::MAX { u32::MAX } else { 0 })),
                "unsupported edit timing",
            )?;
            current.push((len, time));
        }
        require(current.iter().map(|e| u64::from(e.0)).sum::<u64>() == u64::from(track), "a track already has an edit list of its own")?;
    }
    let marked = kids.iter().any(|b| &b.kind == b"fltr");
    let to_media = |v: u32| ticks(f64::from(v) * f64::from(rate) / f64::from(scale));
    // Empty edits are movie-clock delays. Only the intersecting media advances.
    let window = |base, lead: u32, start: u32, len: u32| -> Result<Vec<(u32, u32)>> {
        let empty = lead.saturating_sub(start).min(len);
        let mut v = Vec::new();
        if empty > 0 {
            v.push((empty, u32::MAX));
        }
        if len > empty {
            v.extend(edits(base, start.saturating_sub(lead), len - empty, (scale, rate), &starts)?);
        }
        Ok(v)
    };
    let (original, length, base, flag, prior_start, lead) = if marked {
        let p = one(kids, b"fltr")?.payload();
        require(matches!(p.len(), 24 | 28) && p.starts_with(b"FLT1") && edited && track <= duration, "foreign or stale trim marker")?;
        let start = u32at(p, 20)?;
        let base = u32at(p, 12)?;
        let flag = u32at(p, 16)?;
        let lead = if p.len() == 28 { u32at(p, 24)? } else { 0 };
        require(
            flag <= 2 && (flag == 2) == wide_list && (flag != 0 || (base == 0 && lead == 0)) && window(base, lead, start, track)? == current,
            "modified trim origin",
        )?;
        (u32at(p, 4)?, u32at(p, 8)?, base, flag, start, lead)
    } else {
        let (lead, base) = match current.as_slice() {
            [] => (0, 0),
            [(_, base)] => (0, *base),
            [(lead, u32::MAX), (_, base)] => (*lead, *base),
            _ => return Err(unsupported("a track already has an edit list of its own")),
        };
        (duration, track, base, u32::from(edited) + u32::from(wide_list), 0, lead)
    };
    require(
        length > lead
            && base <= i32::MAX as u32
            && length <= original
            && prior_start.checked_add(track).is_some_and(|end| end <= length)
            && u64::from(base) + u64::from(to_media(length - lead)?) <= u64::from(media) + u64::from(delay) + u64::from(rate.div_ceil(scale)),
        "inconsistent original duration",
    )?;
    let mut next = (flag != 0).then(|| {
        let mut v = vec![];
        if lead > 0 {
            v.push((lead, u32::MAX));
        }
        v.push((length - lead, base));
        edit_list(&v, wide_list)
    });
    let mut marker = None;
    let (mut movie_len, mut track_len) = (original, length);
    if let Some((a, b)) = range {
        let start = ticks(a * f64::from(scale))?;
        let end = ticks(b * f64::from(scale))?;
        // Audio and chapters can end a little before the video does.
        let stop = end.min(length);
        require(start < stop && end <= original, "trim exceeds original track bounds")?;
        movie_len = end - start;
        track_len = stop - start;
        next = Some(edit_list(&window(base, lead, start, track_len)?, wide_list));
        let mut payload = b"FLT1".to_vec();
        for v in [original, length, base, flag, start] {
            payload.extend(v.to_be_bytes());
        }
        if lead > 0 {
            payload.extend(lead.to_be_bytes());
        }
        marker = Some(Bx::leaf(b"fltr", &payload));
    } else {
        require(marked, "no Frontload trim to restore")?;
    }
    let at = 20 + wide(&tk);
    tk[at..at + 4].copy_from_slice(&track_len.to_be_bytes());
    *one(kids, b"tkhd")? = Bx::leaf(b"tkhd", &tk);
    put(kids, |k| &k.kind == b"edts", next);
    put(kids, |k| &k.kind == b"fltr", marker);
    Ok(((original, prior_start), movie_len))
}

/// Signature of an editable movie at the start of a moov payload.
pub const TRIM_HEADER: &[u8] = b"\0\0\0\x14fltvFLV1";

/// Restore original timing in an in-memory moov body for an editor. The
/// source file and all byte offsets are unchanged. Returns saved seconds.
pub fn original_timeline(body: &mut [u8]) -> Result<Option<(f64, f64)>> {
    if !body.starts_with(TRIM_HEADER) {
        return Ok(None);
    }
    let start = u32at(body, 12)?;
    let duration = u32at(body, 16)?;
    let original = (Edit::Trim(None).movie(body)?.body)(0)?;
    let (scale, _, _) = crate::mp4::edit::mvhd(&parse(&original)?)?;
    let spare = body.len().saturating_sub(original.len());
    require(spare >= 8 && spare <= u32::MAX as usize, "invalid restored moov size")?;
    let (header, padding) = body.split_at_mut(original.len());
    header.copy_from_slice(&original);
    padding.fill(0);
    padding[..4].copy_from_slice(&(spare as u32).to_be_bytes());
    padding[4..8].copy_from_slice(b"free");
    Ok(Some((f64::from(start) / f64::from(scale), (f64::from(start) + f64::from(duration)) / f64::from(scale))))
}

#[cfg(test)]
#[test]
fn nero_versions_keep_the_active_chapter() {
    for prefix in [vec![0; 4], vec![1, 0, 0, 0, 0, 0, 0, 0]] {
        let mut list = prefix.clone();
        list.push(2);
        for (time, title) in [(0u64, b'A'), (50, b'B')] {
            list.extend(time.to_be_bytes());
            list.extend([1, title]);
        }
        let mut expected = prefix;
        expected.push(1);
        expected.extend(0u64.to_be_bytes());
        expected.extend([1, b'B']);
        assert_eq!(shift_chapters(&list, 60, 100).unwrap(), expected);
        list.pop();
        assert!(shift_chapters(&list, 60, 100).is_err());
    }
}
