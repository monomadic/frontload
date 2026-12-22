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
    /// Half-open range. None restores original timing.
    Trim(Option<(f64, f64)>),
}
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
    require(p.len() >= min && p[0] == 0, "requires complete version-zero movie headers")?;
    Ok(p.to_vec())
}
impl Edit {
    /// Preview placement and workspace. Applying checks source identity again.
    pub fn plan(self, path: &Path) -> Result<Plan> {
        if let Self::Rotate(angle) = self {
            require(angle % 90 == 0, "expected quarter turns")?;
        }
        Changes::default().prepare(path, None, Some(self))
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
            Self::Trim(_) => return Err(unsupported("use ordered chapters for Matroska trims")),
        }
        .map_err(|e| Error::Unsupported(e.into()))
    }
    pub(crate) fn movie(self, body: &[u8]) -> Result<Mp4Edit> {
        let mut moov = parse(body)?;
        require(!moov.iter().any(|k| &k.kind == b"mvex"), "fragmented movie")?;
        let mut mv = header(one(&mut moov, b"mvhd")?, 100)?;
        let scale = u32at(&mv, 12)?;
        let duration = u32at(&mv, 16)?;
        require(scale > 0 && duration > 0, "invalid movie timing")?;
        let prior = if moov.iter().any(|b| &b.kind == b"fltv") {
            let p = one(&mut moov, b"fltv")?.payload();
            require(p.len() == 12 && p.starts_with(b"FLV1") && u32at(p, 8)? == duration, "invalid movie trim marker")?;
            Some(u32at(p, 4)?)
        } else {
            None
        };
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
                require(video || &kind == b"soun", "trim requires only video and audio tracks")?;
                let has = kids.iter().any(|b| &b.kind == b"fltr");
                require(marked.replace(has).is_none_or(|v| v == has), "partial trim markers")?;
                let result = trim(kids, scale, duration, range)?;
                if let Some(prev) = timing {
                    require(prev == result, "inconsistent track edits")?;
                }
                timing = Some(result);
            } else if video {
                geometry(kids, self)?;
            }
        }
        require(video_count == 1, "expected one video track")?;
        if let Some(((_, prior_start), new_duration)) = timing {
            require(prior.is_some() == marked.unwrap_or(false) && prior.unwrap_or(0) == prior_start, "stale movie trim marker")?;
            moov.retain(|b| &b.kind != b"fltv");
            if let Self::Trim(Some((start, _))) = self {
                let mut p = b"FLV1".to_vec();
                p.extend(ticks(start * f64::from(scale))?.to_be_bytes());
                p.extend(new_duration.to_be_bytes());
                moov.insert(0, Bx::leaf(b"fltv", &p));
            }
            mv[16..20].copy_from_slice(&new_duration.to_be_bytes());
            *one(&mut moov, b"mvhd")? = Bx::leaf(b"mvhd", &mv);
        }
        let bytes = moov.iter().flat_map(Bx::bytes).collect::<Vec<_>>();
        Ok(Mp4Edit { body: Box::new(move |_| Ok(bytes.clone())), samples: vec![] })
    }
}

fn geometry(kids: &mut [Bx], op: Edit) -> Result<()> {
    let mut tk = header(one(kids, b"tkhd")?, 84)?;
    let matrix = |angle: i16| {
        let (c, s): (i32, i32) = match angle.rem_euclid(360) {
            90 => (0, 65536),
            180 => (-65536, 0),
            270 => (0, -65536),
            _ => (65536, 0),
        };
        [c, -s, 0, s, c, 0, 0, 0, MATRIX[8]].into_iter().flat_map(i32::to_be_bytes).collect::<Vec<_>>()
    };
    require([0, 90, 180, 270].iter().any(|&a| matrix(a) == tk[40..76]), "noncanonical track transform")?;
    match op {
        Edit::Rotate(a) => tk[40..76].copy_from_slice(&matrix(a)),
        Edit::Crop(rect) => {
            require(!kids.iter().any(|b| &b.kind == b"tapt"), "existing track aperture")?;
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
            let (mut old_w, mut old_h) = (w, h);
            for b in fields.iter() {
                if &b.kind == b"pasp" {
                    require(u32at(b.payload(), 0)? == u32at(b.payload(), 4)?, "non-square pixel aspect")?;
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
                }
            }
            require(
                fields.iter().filter(|b| &b.kind == b"clap").count() <= 1 && u32at(&tk, 76)? == old_w << 16 && u32at(&tk, 80)? == old_h << 16,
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
            tk[76..80].copy_from_slice(&(cw << 16).to_be_bytes());
            tk[80..84].copy_from_slice(&(ch << 16).to_be_bytes());
        }
        _ => unreachable!(),
    }
    *one(kids, b"tkhd")? = Bx::leaf(b"tkhd", &tk);
    Ok(())
}

fn edit_list(duration: u32, offset: u32) -> Bx {
    let bytes = [0, 1, duration, offset, 65536].into_iter().flat_map(u32::to_be_bytes).collect::<Vec<_>>();
    Bx::new(b"edts", vec![], vec![Bx::leaf(b"elst", &bytes)])
}

// Store only scalar timing, never serialized boxes from an untrusted source.
// Each track retains its own encoder delay and original presentation length.
fn trim(kids: &mut Vec<Bx>, scale: u32, duration: u32, range: Option<(f64, f64)>) -> Result<((u32, u32), u32)> {
    let mut tk = header(one(kids, b"tkhd")?, 84)?;
    let track = u32at(&tk, 20)?;
    let md = header(one(one(kids, b"mdia")?.kids(0)?, b"mdhd")?, 24)?;
    let rate = u32at(&md, 12)?;
    let media = u32at(&md, 16)?;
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
    let mut offset = 0;
    let edited = kids.iter().any(|b| &b.kind == b"edts");
    if edited {
        let boxes = one(kids, b"edts")?.kids(0)?;
        let [list] = boxes.as_slice() else { return Err(unsupported("complex edit container")) };
        let p = list.payload();
        require(
            &list.kind == b"elst" && p.len() == 20 && u32at(p, 0)? == 0 && u32at(p, 4)? == 1 && u32at(p, 8)? == track && u32at(p, 16)? == 65536,
            "requires one normal-speed edit",
        )?;
        offset = u32at(p, 12)?;
        require(offset <= i32::MAX as u32, "empty or negative edit")?;
    }
    let marked = kids.iter().any(|b| &b.kind == b"fltr");
    let to_media = |v: u32| ticks(f64::from(v) * f64::from(rate) / f64::from(scale));
    let (original, length, base, had_edit, prior_start) = if marked {
        let p = one(kids, b"fltr")?.payload();
        require(p.len() == 24 && p.starts_with(b"FLT1") && edited && track == duration, "foreign or stale trim marker")?;
        let start = u32at(p, 20)?;
        let base = u32at(p, 12)?;
        let flag = u32at(p, 16)?;
        require(flag <= 1 && (flag == 1 || base == 0) && base.checked_add(to_media(start)?) == Some(offset), "modified trim origin")?;
        (u32at(p, 4)?, u32at(p, 8)?, base, flag == 1, start)
    } else {
        (duration, track, offset, edited, 0)
    };
    require(
        length > 0
            && length <= original
            && prior_start.checked_add(track).is_some_and(|end| end <= length)
            && u64::from(base) + u64::from(to_media(length)?) <= u64::from(media) + u64::from(delay) + u64::from(rate.div_ceil(scale)),
        "inconsistent original duration",
    )?;
    let mut next = had_edit.then(|| edit_list(length, base));
    let mut marker = None;
    let (mut movie_len, mut track_len) = (original, length);
    if let Some((a, b)) = range {
        let start = ticks(a * f64::from(scale))?;
        let end = ticks(b * f64::from(scale))?;
        require(start < end && end <= length, "trim exceeds original track bounds")?;
        let time = base.checked_add(to_media(start)?).filter(|v| *v <= i32::MAX as u32).ok_or_else(|| unsupported("media offset overflow"))?;
        movie_len = end - start;
        track_len = movie_len;
        next = Some(edit_list(movie_len, time));
        let mut payload = b"FLT1".to_vec();
        for v in [original, length, base, u32::from(had_edit), start] {
            payload.extend(v.to_be_bytes());
        }
        marker = Some(Bx::leaf(b"fltr", &payload));
    } else {
        require(marked, "no Frontload trim to restore")?;
    }
    tk[20..24].copy_from_slice(&track_len.to_be_bytes());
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
