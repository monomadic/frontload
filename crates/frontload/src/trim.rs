//! Hard trims: a new file that holds only the packets inside a range.
//!
//! Nothing is re-encoded, and the source is only read. The new file keeps the source's own
//! track headers, tags and attachments byte for byte; its chapters move with the range.
//!
//! A soft trim is the other kind: every packet stays, and the file says where playback starts
//! and ends ([`crate::presentation::Edit::Trim`]). MP4 and MOV can say that; Matroska cannot.
//! Ask [`soft_refusal`].

use std::collections::HashSet;
use std::fs::File;
use std::io::{BufWriter, Seek, SeekFrom, Write};
use std::os::unix::fs::FileExt;
use std::path::Path;

use fastmkv::ebml::{self, Child, element, element_min, encode_uint, read_uint};

use crate::chapters::{Chapters, Edition, Mark};
use crate::mkv::{self, TrackKind};
use crate::tags::{Error, Result};

/// How to trim.
#[derive(Clone, Copy)]
pub struct Options<'a> {
    /// Chapters to use in place of the source's own, on the source's clock. MP4 holds one flat
    /// list, so there only the default edition counts.
    pub chapters: Option<&'a [Edition]>,
    /// Asked between reads; the trim stops, leaving nothing behind, once it says yes.
    pub stop: &'a dyn Fn() -> bool,
}

impl Default for Options<'_> {
    fn default() -> Self {
        Self { chapters: None, stop: &|| false }
    }
}

/// What [`hard`] did.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Packets kept, over all tracks. A run of uncompressed audio in an MP4 counts as one.
    pub packets: u64,
    /// Video frames kept from after the range, because frames inside it are decoded from them.
    /// At most one, the keyframe at the end. MP4 and MOV hide it; Matroska shows it.
    pub extra_frames: u64,
}

pub(crate) fn unsupported<T>(why: impl Into<String>) -> Result<T> {
    Err(Error::Unsupported(why.into().into()))
}

/// Why the file at `path` cannot take a soft trim, or `None` when it can. Reads headers only.
pub fn soft_refusal(path: &Path) -> Result<Option<String>> {
    if crate::probe::sniff(&mut File::open(path)?).map_err(|e| Error::Malformed(e.into()))? {
        return Ok(Some(crate::presentation::NO_MATROSKA_TRIM.into()));
    }
    match crate::presentation::check_trim(path) {
        Ok(()) => Ok(None),
        Err(Error::Unsupported(why)) => Ok(Some(why.to_string())),
        Err(e) => Err(e),
    }
}

/// Write the packets of `src` inside `range`, in seconds on the source's own clock, to `dst`,
/// which must not exist, in the same container. With video, the range must start on a keyframe
/// (or before the first frame), and end on one or at the end of the video.
///
/// Audio is cut at packets. An MP4 or MOV says exactly where in the first and last one it plays;
/// Matroska cannot, so there audio can start up to a packet late and end up to one late.
pub fn hard(src: &Path, dst: &Path, range: (f64, f64), opts: &Options<'_>) -> Result<Report> {
    let (a, b) = range;
    if !(a.is_finite() && b.is_finite() && a >= 0. && b > a) {
        return unsupported("the range must run forward from 0 or later");
    }
    if dst.exists() {
        return unsupported(format!("{} exists", dst.display()));
    }
    let matroska = crate::probe::sniff(&mut File::open(src)?).map_err(|e| Error::Malformed(e.into()))?;
    let made = if matroska { matroska_trim(src, dst, range, opts) } else { movie_trim(src, dst, range, opts) };
    if made.is_err() {
        let _ = std::fs::remove_file(dst);
    }
    made
}

/// A movie as it is without its soft trim, whose chapters are on the trimmed clock.
struct Original(File);

impl frontload_containers::ByteSource for Original {
    fn len(&self) -> u64 {
        self.0.metadata().map_or(0, |m| m.len())
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        self.0.read_exact_at(buf, offset)?;
        if buf.starts_with(crate::presentation::TRIM_HEADER) && offset >= 8 {
            let mut head = [0; 8];
            self.0.read_exact_at(&mut head, offset - 8)?;
            if head[4..] == *b"moov" && u32::from_be_bytes([head[0], head[1], head[2], head[3]]) as usize == buf.len() + 8 {
                crate::presentation::original_timeline(buf).map_err(std::io::Error::other)?;
            }
        }
        Ok(())
    }
}

fn movie_trim(src: &Path, dst: &Path, (a, b): (f64, f64), opts: &Options<'_>) -> Result<Report> {
    let source = Original(File::open(src)?);
    let own =
        frontload_containers::isobmff::open(&source).and_then(|m| crate::chapters::from_mp4(&m, &source)).map_err(|e| Error::Malformed(e.into()))?;
    let had = !own.found_in.is_empty();
    let chapters = opts.chapters.map_or(own, |e| Chapters { editions: e.to_vec(), found_in: Vec::new() });
    let report = crate::mp4::copy::trim::write(src, dst, (a, b), opts.stop)?;
    let marks = cut_marks(&chapters.marks(), (a * 1e9).round() as u64, (b * 1e9).round() as u64);
    if had || !marks.is_empty() {
        crate::chapters::set_marks(dst, &marks)?;
    }
    Ok(report)
}

/// The chapters inside `a..b`, moved to start at 0. The one running at `a` starts the new file.
fn cut_marks(marks: &[Mark], a: u64, b: u64) -> Vec<Mark> {
    let mut out = Vec::new();
    for (i, m) in marks.iter().enumerate() {
        let end = m.end_ns.filter(|e| *e > m.start_ns).or_else(|| marks.get(i + 1).map(|n| n.start_ns));
        if m.start_ns < b && end.is_none_or(|e| e > a) {
            out.push(Mark {
                start_ns: m.start_ns.saturating_sub(a),
                end_ns: m.end_ns.filter(|e| *e > m.start_ns).map(|e| e.min(b) - a),
                title: m.title.clone(),
            });
        }
    }
    out
}

/// Which video frames a range keeps. `frames` are `(presentation time, keyframe)` in decode
/// order. Returns the kept ones' places, and how many of them are from after the range.
pub(crate) fn video_range(frames: &[(i64, bool)], a: i64, b: i64, slack: i64) -> Result<(Vec<usize>, u64)> {
    let at = |t: i64| frames.iter().position(|f| f.1 && (f.0 - t).abs() <= slack);
    // From before the first frame, when the video starts late.
    let late = || frames.first().filter(|f| f.1 && frames.iter().all(|g| g.0 >= f.0) && f.0 > a).map(|_| 0);
    let Some(first) = at(a).or_else(late) else { return unsupported("the range does not start on a keyframe") };
    let a = frames[first].0;
    let next = at(b);
    let b = match next {
        Some(i) => frames[i].0,
        None if frames.iter().all(|f| f.0 < b) => b,
        None => return unsupported("the range does not end on a keyframe"),
    };
    let mut kept: Vec<usize> = (first..frames.len()).filter(|&i| (a..b).contains(&frames[i].0)).collect();
    if kept.is_empty() {
        return unsupported("the range holds no video");
    }
    // Frames shown before the end keyframe but decoded after it need it.
    let extra = next.filter(|n| kept.last().is_some_and(|l| l > n));
    if let Some(n) = extra {
        kept.insert(kept.partition_point(|&i| i < n), n);
    }
    Ok((kept, u64::from(extra.is_some())))
}

// ---- Matroska -------------------------------------------------------------------------------

const REFERENCE_BLOCK: u32 = 0xFB;
const EDITION: u32 = 0x45B9;
const EDITION_ORDERED: u32 = 0x45DD;
const ATOM: u32 = 0xB6;
const ATOM_UID: u32 = 0x73C4;
const ATOM_START: u32 = 0x91;
const ATOM_END: u32 = 0x92;
/// Largest cluster read whole.
const MAX_CLUSTER: u64 = 1 << 30;

fn bad(e: fastmkv::Error) -> Error {
    match e {
        fastmkv::Error::Io(e) => Error::Io(e),
        e => Error::Unsupported(e.into()),
    }
}

/// One block and where it goes: its new time and, when it changes, its new duration.
struct Block {
    cluster: usize,
    child: usize,
    track: u64,
    time: i64,
    key: bool,
    duration: Option<i64>,
}

/// Track, time relative to the cluster, and where the time is, from a block's payload.
fn block_head(data: &[u8]) -> Option<(u64, i16, usize)> {
    let w = data.first()?.leading_zeros() as usize + 1;
    let id = data.get(..w)?.iter().fold(0u64, |a, &b| a << 8 | u64::from(b)) & !(1u64 << (7 * w));
    Some((id, i16::from_be_bytes([*data.get(w)?, *data.get(w + 1)?]), w))
}

struct Clusters<'a> {
    file: &'a File,
    at: &'a [u64],
}

impl Clusters<'_> {
    fn header(&self, i: usize) -> Result<ebml::Header> {
        let mut head = [0; 12];
        self.file.read_exact_at(&mut head, self.at[i])?;
        ebml::header(&head, self.at[i]).map_err(bad)
    }
    fn body(&self, i: usize) -> Result<Vec<u8>> {
        let h = self.header(i)?;
        let Some(size) = h.size.filter(|s| *s <= MAX_CLUSTER) else { return unsupported("a cluster without a usable size") };
        let mut body = vec![0; size as usize];
        self.file.read_exact_at(&mut body, self.at[i] + h.width())?;
        Ok(body)
    }
    /// The cluster's time, from its first bytes.
    fn time(&self, i: usize) -> Result<Option<i64>> {
        let h = self.header(i)?;
        let mut head = vec![0; h.size.unwrap_or(0).min(64) as usize];
        self.file.read_exact_at(&mut head, self.at[i] + h.width())?;
        let mut at = 0;
        while let Some(c) = head.get(at..).filter(|r| !r.is_empty()).and_then(|r| ebml::header(r, 0).ok()) {
            let start = at + c.width() as usize;
            let Some(end) = c.size.and_then(|s| start.checked_add(s as usize)) else { break };
            if c.id == ebml::TIMESTAMP {
                return Ok(head.get(start..end).and_then(read_uint).map(|t| t as i64));
            }
            at = end;
        }
        Ok(None)
    }
}

fn cluster_time(kids: &[Child<'_>]) -> Result<i64> {
    match kids.iter().find(|c| c.id == ebml::TIMESTAMP).and_then(|c| read_uint(c.data)) {
        Some(t) => Ok(t as i64),
        None => Err(Error::Malformed("a cluster without a time".into())),
    }
}

fn matroska_trim(src: &Path, dst: &Path, (a, b): (f64, f64), opts: &Options<'_>) -> Result<Report> {
    let doc = fastmkv::open(src).map_err(bad)?;
    let file = File::open(src)?;
    let info = mkv::open_with(File::open(src)?, &mkv::OpenOptions { index: false, ..Default::default() }).map_err(|e| Error::Malformed(e.into()))?;
    let kind = |n: u64| info.tracks.iter().find(|t| t.number == n).map(|t| t.kind);
    let videos: Vec<u64> = info.tracks.iter().filter(|t| t.kind == TrackKind::Video).map(|t| t.number).collect();
    if videos.len() > 1 {
        return unsupported("more than one video track");
    }
    let subtitles = info.tracks.iter().any(|t| !matches!(t.kind, TrackKind::Video | TrackKind::Audio));
    let whole = |id: u32| -> Result<Option<Vec<u8>>> {
        let Some(e) = doc.survey.elements.iter().find(|e| e.id == id) else { return Ok(None) };
        let mut b = vec![0; e.size as usize];
        file.read_exact_at(&mut b, e.data_offset())?;
        Ok(Some(b))
    };
    let Some(info_body) = whole(ebml::INFO)? else { return Err(Error::Malformed("no Info".into())) };
    let info_kids = ebml::children(&info_body, 0).map_err(bad)?;
    let scale = info_kids.iter().find(|c| c.id == ebml::TIMESTAMP_SCALE).and_then(|c| read_uint(c.data)).filter(|s| *s > 0).unwrap_or(1_000_000);
    let ticks = |s: f64| (s * 1e9 / scale as f64).round() as i64;
    let (from, to) = (ticks(a), ticks(b));

    // Which clusters can hold the range. A subtitle can start any time before it.
    let clusters = Clusters { file: &file, at: &doc.survey.cluster_offsets };
    let n = clusters.at.len();
    let (mut lo, mut hi) = (0, n);
    if !subtitles {
        for i in 0..n {
            match clusters.time(i)? {
                Some(t) if t <= from => lo = i.saturating_sub(1),
                Some(t) if t > to => {
                    hi = (i + 2).min(n);
                    break;
                }
                _ => {}
            }
        }
    }
    let mut blocks = Vec::new();
    for i in lo..hi {
        if (opts.stop)() {
            return unsupported("stopped");
        }
        let body = clusters.body(i)?;
        let kids = ebml::children(&body, 0).map_err(bad)?;
        let base = cluster_time(&kids)?;
        for (child, c) in kids.iter().enumerate() {
            let (data, key, duration) = match c.id {
                ebml::SIMPLE_BLOCK => {
                    let flags = block_head(c.data).and_then(|h| c.data.get(h.2 + 2)).copied().unwrap_or(0);
                    (c.data, flags & 0x80 != 0, None)
                }
                ebml::BLOCK_GROUP => {
                    let g = ebml::children(c.data, 0).map_err(bad)?;
                    let Some(block) = g.iter().find(|c| c.id == ebml::BLOCK) else { continue };
                    let duration = g.iter().find(|c| c.id == ebml::BLOCK_DURATION).and_then(|c| read_uint(c.data)).map(|d| d as i64);
                    (block.data, !g.iter().any(|c| c.id == REFERENCE_BLOCK), duration)
                }
                _ => continue,
            };
            let Some((track, rel, _)) = block_head(data) else { return Err(Error::Malformed("a block is cut short".into())) };
            blocks.push(Block { cluster: i, child, track, time: base + i64::from(rel), key, duration });
        }
    }

    let mut report = Report::default();
    let mut keep = vec![false; blocks.len()];
    let (mut from, mut to) = (from, to);
    if let Some(&video) = videos.first() {
        let at: Vec<usize> = (0..blocks.len()).filter(|&i| blocks[i].track == video).collect();
        let frames: Vec<(i64, bool)> = at.iter().map(|&i| (blocks[i].time, blocks[i].key)).collect();
        // The times a caller has can be off by the file's own rounding.
        let (kept, extra) = video_range(&frames, from, to, 1)?;
        report.extra_frames = extra;
        if (frames[kept[0]].0 - from).abs() <= 1 {
            from = frames[kept[0]].0;
        }
        if let Some(f) = frames.iter().find(|f| f.1 && (f.0 - to).abs() <= 1) {
            to = f.0;
        }
        kept.iter().for_each(|&k| keep[at[k]] = true);
    }
    for (i, b) in blocks.iter_mut().enumerate() {
        match kind(b.track) {
            Some(TrackKind::Video) => {}
            Some(TrackKind::Audio) => keep[i] = (from..to).contains(&b.time),
            // A subtitle or the like that is on screen at either end is cut there.
            _ => {
                let end = b.time + b.duration.unwrap_or(0);
                if b.time < to && (b.time >= from || end > from) {
                    keep[i] = true;
                    b.time = b.time.max(from);
                    b.duration = b.duration.map(|_| end.min(to) - b.time);
                }
            }
        }
    }
    report.packets = keep.iter().filter(|k| **k).count() as u64;

    let stage = crate::inplace::Stage::beside(dst)?;
    let mut w = BufWriter::with_capacity(1 << 20, File::create_new(&stage.path)?);
    let mut head = vec![0; doc.survey.doc.end as usize];
    file.read_exact_at(&mut head, 0)?;
    w.write_all(&head)?;
    w.write_all(&ebml::encode_id(ebml::SEGMENT))?;
    let size_at = w.stream_position()?;
    w.write_all(&[0; 8])?;
    let start = w.stream_position()?;
    let mut new_info = Vec::new();
    for c in &info_kids {
        match c.id {
            ebml::CRC32 => {}
            ebml::DURATION => {
                let old = ebml::read_float(c.data).unwrap_or(f64::MAX);
                let length = (to as f64).min(old) - from as f64;
                if length > 0. {
                    new_info.extend(element_min(ebml::DURATION, &length.to_be_bytes()));
                }
            }
            _ => new_info.extend_from_slice(c.whole),
        }
    }
    w.write_all(&element_min(ebml::INFO, &new_info))?;
    let Some(tracks) = whole(ebml::TRACKS)? else { return Err(Error::Malformed("no Tracks".into())) };
    w.write_all(&element_min(ebml::TRACKS, &tracks))?;

    let mut next = 0;
    while next < blocks.len() {
        let i = blocks[next].cluster;
        let end = next + blocks[next..].partition_point(|b| b.cluster == i);
        let these: Vec<&Block> = (next..end).filter(|&k| keep[k]).map(|k| &blocks[k]).collect();
        next = end;
        let Some(base) = these.iter().map(|b| b.time - from).min() else { continue };
        if (opts.stop)() {
            return unsupported("stopped");
        }
        let body = clusters.body(i)?;
        let kids = ebml::children(&body, 0).map_err(bad)?;
        let mut out = element_min(ebml::TIMESTAMP, &encode_uint(base as u64));
        for b in these {
            let Ok(rel) = i16::try_from(b.time - from - base) else { return unsupported("a cluster is too long") };
            let c = &kids[b.child];
            let timed = |data: &[u8]| {
                let mut d = data.to_vec();
                if let Some((_, _, at)) = block_head(data) {
                    d[at..at + 2].copy_from_slice(&rel.to_be_bytes());
                }
                d
            };
            if c.id == ebml::SIMPLE_BLOCK {
                out.extend(element_min(ebml::SIMPLE_BLOCK, &timed(c.data)));
                continue;
            }
            let mut group = Vec::new();
            for g in ebml::children(c.data, 0).map_err(bad)? {
                match (g.id, b.duration) {
                    (ebml::BLOCK, _) => group.extend(element_min(ebml::BLOCK, &timed(g.data))),
                    (ebml::BLOCK_DURATION, Some(d)) => group.extend(element_min(ebml::BLOCK_DURATION, &encode_uint(d as u64))),
                    (ebml::CRC32, _) => {}
                    _ => group.extend_from_slice(g.whole),
                }
            }
            out.extend(element_min(ebml::BLOCK_GROUP, &group));
        }
        w.write_all(&element_min(ebml::CLUSTER, &out))?;
    }

    // Chapters keep whatever they hold; only their times change.
    let (a_ns, b_ns) = (from as u64 * scale, to as u64 * scale);
    let chapters = match opts.chapters {
        Some(e) => (!e.is_empty()).then(|| crate::chapters::matroska_body(e)),
        None => whole(ebml::CHAPTERS)?,
    };
    let mut gone = HashSet::new();
    if let Some(body) = chapters {
        let body = cut_editions(&body, a_ns, b_ns, &mut gone)?;
        if !body.is_empty() {
            w.write_all(&element_min(ebml::CHAPTERS, &body))?;
        }
    }
    const DONE: [u32; 7] = [ebml::INFO, ebml::TRACKS, ebml::CHAPTERS, ebml::SEEK_HEAD, ebml::CUES, ebml::VOID, ebml::CRC32];
    for e in doc.survey.elements.iter().filter(|e| !DONE.contains(&e.id)) {
        let mut body = vec![0; e.size as usize];
        file.read_exact_at(&mut body, e.data_offset())?;
        if e.id == ebml::TAGS {
            body = cut_tags(&body, &gone)?;
            if body.is_empty() {
                continue;
            }
        }
        w.write_all(&element_min(e.id, &body))?;
    }
    let size = w.stream_position()? - start;
    w.seek(SeekFrom::Start(size_at))?;
    let Some(field) = ebml::encode_size(size, 8) else { return unsupported("the file is too large") };
    w.write_all(&field)?;
    w.into_inner().map_err(|e| Error::Io(e.into_error()))?.sync_all()?;
    // The policy layout: an index and spare room in front. It checks every packet it copies.
    mkv::copy::copy(&stage.path, dst, Default::default()).map_err(|e| Error::Copy(e.into()))?;
    Ok(report)
}

fn cut_editions(body: &[u8], a: u64, b: u64, gone: &mut HashSet<u64>) -> Result<Vec<u8>> {
    let mut out = Vec::new();
    for e in ebml::children(body, 0).map_err(bad)? {
        if e.id != EDITION {
            continue;
        }
        let kids = ebml::children(e.data, 0).map_err(bad)?;
        if kids.iter().any(|c| c.id == EDITION_ORDERED && read_uint(c.data).unwrap_or(0) != 0) {
            return unsupported("the file's ordered chapters already choose what plays");
        }
        let (edition, atoms) = cut_atoms(&kids, a, b, u64::MAX, gone)?;
        if atoms > 0 {
            out.extend(element_min(EDITION, &edition));
        }
    }
    Ok(out)
}

/// The children of an edition or a chapter, with the chapters among them cut to `a..b`.
fn cut_atoms(kids: &[Child<'_>], a: u64, b: u64, until: u64, gone: &mut HashSet<u64>) -> Result<(Vec<u8>, usize)> {
    let mut out = Vec::new();
    let mut kept = 0;
    let field = |k: &[Child<'_>], id: u32| k.iter().find(|c| c.id == id).and_then(|c| read_uint(c.data));
    let atoms: Vec<Option<Vec<Child<'_>>>> =
        kids.iter().map(|c| (c.id == ATOM).then(|| ebml::children(c.data, 0).map_err(bad)).transpose()).collect::<Result<_>>()?;
    for (i, c) in kids.iter().enumerate() {
        let Some(atom) = &atoms[i] else {
            if c.id != ebml::CRC32 {
                out.extend_from_slice(c.whole);
            }
            continue;
        };
        let start = field(atom, ATOM_START).unwrap_or(0);
        let end = field(atom, ATOM_END).filter(|e| *e > start);
        let runs_to = end.or_else(|| atoms[i + 1..].iter().flatten().next().and_then(|n| field(n, ATOM_START))).unwrap_or(until);
        if start >= b || runs_to <= a {
            gone.extend(field(atom, ATOM_UID));
            continue;
        }
        let (rest, _) = cut_atoms(atom, a, b, runs_to, gone)?;
        let mut new = Vec::new();
        for c in ebml::children(&rest, 0).map_err(bad)? {
            match c.id {
                ATOM_START => new.extend(element_min(ATOM_START, &encode_uint(start.saturating_sub(a)))),
                ATOM_END => new.extend(end.into_iter().flat_map(|e| element_min(ATOM_END, &encode_uint(e.min(b) - a)))),
                _ => new.extend_from_slice(c.whole),
            }
        }
        out.extend(element_min(ATOM, &new));
        kept += 1;
    }
    Ok((out, kept))
}

/// Tags without the counts and lengths that muxers note per track, which are no longer true, and
/// without those about a chapter that is gone.
fn cut_tags(body: &[u8], gone: &HashSet<u64>) -> Result<Vec<u8>> {
    let counted = |name: &[u8]| matches!(name, b"BPS" | b"DURATION" | b"NUMBER_OF_FRAMES" | b"NUMBER_OF_BYTES") || name.starts_with(b"_STATISTICS_");
    let mut out = Vec::new();
    for tag in ebml::children(body, 0).map_err(bad)? {
        if tag.id != ebml::TAG {
            continue;
        }
        let kids = ebml::children(tag.data, 0).map_err(bad)?;
        let targets = match kids.iter().find(|c| c.id == ebml::TARGETS) {
            Some(t) => ebml::children(t.data, 0).map_err(bad)?,
            None => Vec::new(),
        };
        let chapters: Vec<u64> = targets.iter().filter(|c| c.id == ebml::TAG_CHAPTER_UID).filter_map(|c| read_uint(c.data)).collect();
        if !chapters.is_empty() && chapters.iter().all(|u| gone.contains(u)) {
            continue;
        }
        let track = targets.iter().any(|c| c.id == ebml::TAG_TRACK_UID);
        let (mut new, mut dropped, mut left) = (Vec::new(), false, false);
        for c in &kids {
            if c.id == ebml::CRC32 {
                continue;
            }
            if c.id == ebml::SIMPLE_TAG {
                let name = ebml::children(c.data, 0).map_err(bad)?;
                if track && name.iter().any(|n| n.id == ebml::TAG_NAME && counted(n.data)) {
                    dropped = true;
                    continue;
                }
                left = true;
            }
            new.extend_from_slice(c.whole);
        }
        if left || !dropped {
            out.extend(element(ebml::TAG, ebml::min_width(new.len() as u64), &new).unwrap_or_default());
        }
    }
    Ok(out)
}
