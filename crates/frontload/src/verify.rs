//! Prove a copy lost nothing: compare a file written by frontload with the file it came from.
//!
//! Two checks:
//!
//! - **Packets.** Every packet of every track has the same bytes, time, duration and keyframe
//!   flag. Times may differ by up to one tick of the coarser timebase, which is what a
//!   conversion between MKV and MP4 rounds to.
//! - **Inventory.** Every box or element that describes the file (tracks, tags, chapters,
//!   attachments, unknown ones) is in the copy with the same bytes. Only what a copy rewrites by
//!   design is left out: chunk offsets, seek indexes, padding and checksums. Media data is
//!   covered by the packet check instead. The inventory is compared only between files of the
//!   same family, MKV with MKV or MP4 with MOV.
//!
//! Hashes are only compared within one run of the program, never stored.

use std::collections::HashMap;
use std::collections::hash_map::DefaultHasher;
use std::fs::File;
use std::hash::{Hash, Hasher};
use std::path::Path;

use frontload_containers::ByteSource;
use frontload_containers::matroska::ebml::{Size, read_id, read_size};

use crate::probe::{Error, sniff};

/// Differences listed in full; past this many, only the count grows.
const LISTED: usize = 32;

/// One packet, reduced to what a copy must keep.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Packet {
    /// Presentation time in nanoseconds (MP4: edit lists not applied).
    pub pts_ns: i64,
    /// Duration in nanoseconds, or 0 when the file does not say.
    pub duration_ns: u64,
    #[allow(missing_docs)]
    pub keyframe: bool,
    /// Size in bytes.
    pub size: usize,
    /// Hash of the bytes.
    pub hash: u64,
}

/// One track's packets, in decode order.
#[derive(Clone, Debug)]
pub struct Track {
    /// `video`, `audio`, `subtitle` and so on.
    pub kind: String,
    /// Length of one tick of the track's timebase, in nanoseconds.
    pub tick_ns: u64,
    #[allow(missing_docs)]
    pub packets: Vec<Packet>,
}

/// A box or element and the hash of its bytes. Its path names it by its parents, such as
/// `moov/udta/meta/ilst/©nam/data` or `Tags/Tag/SimpleTag/TagName`.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct Item {
    #[allow(missing_docs)]
    pub path: String,
    #[allow(missing_docs)]
    pub hash: u64,
}

/// One way a copy differs from its source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Difference {
    /// A different number of tracks.
    TrackCount {
        #[allow(missing_docs)]
        source: usize,
        #[allow(missing_docs)]
        copy: usize,
    },
    /// A track of another kind.
    TrackKind {
        #[allow(missing_docs)]
        track: usize,
        #[allow(missing_docs)]
        source: String,
        #[allow(missing_docs)]
        copy: String,
    },
    /// A track with a different number of packets.
    PacketCount {
        #[allow(missing_docs)]
        track: usize,
        #[allow(missing_docs)]
        source: usize,
        #[allow(missing_docs)]
        copy: usize,
    },
    /// A packet whose bytes, time, duration or keyframe flag changed.
    Packet {
        #[allow(missing_docs)]
        track: usize,
        /// Index in decode order.
        index: usize,
        /// `bytes`, `time`, `duration` or `keyframe`.
        field: &'static str,
    },
    /// A box or element of the source that the copy does not have with the same bytes.
    Missing(Item),
    /// The copy's media cannot be read at all.
    Unreadable(String),
}

/// What [`verify`] found.
#[derive(Clone, Debug, Default)]
pub struct Comparison {
    /// The first differences found, at most 32.
    pub differences: Vec<Difference>,
    /// How many differences there are in all.
    pub total: usize,
    /// Boxes or elements the copy has that the source does not, such as an edited tag. They are
    /// not a loss, so [`Comparison::lossless`] does not count them.
    pub added: Vec<Item>,
}

impl Comparison {
    /// True when the copy has every packet and every box or element of the source.
    pub fn lossless(&self) -> bool {
        self.total == 0
    }

    fn push(&mut self, d: Difference) {
        if self.differences.len() < LISTED {
            self.differences.push(d);
        }
        self.total += 1;
    }
}

fn hash(bytes: &[u8]) -> u64 {
    let mut h = DefaultHasher::new();
    bytes.hash(&mut h);
    h.finish()
}

/// Compare `copy` with `source`, the file it was made from.
pub fn verify(source: &Path, copy: &Path) -> Result<Comparison, Error> {
    verify_except(source, copy, &|_| false)
}

pub(crate) fn verify_except(source: &Path, copy: &Path, expected: &dyn Fn(&str) -> bool) -> Result<Comparison, Error> {
    let mut c = Comparison::default();
    if let Some(streamed) = stream_compare(source, copy)? {
        c = streamed;
    } else {
        let theirs = packets(source)?;
        match packets(copy) {
            Ok(ours) => compare_packets(&theirs, &ours, &mut c),
            Err(e) => c.push(Difference::Unreadable(e.to_string())),
        }
    }
    let (a, b) = (inventory(source)?, inventory(copy)?);
    if let (Some(a), Some(b)) = (a, b)
        && a.0 == b.0
    {
        let (missing, added) = diff(&a.1, &b.1);
        record_missing(&mut c, missing, expected);
        c.added = added;
    }
    Ok(c)
}

fn record_missing(c: &mut Comparison, missing: Vec<Item>, expected: &dyn Fn(&str) -> bool) {
    for m in missing {
        if !expected(&m.path) {
            c.push(Difference::Missing(m));
        }
    }
}

#[test]
fn expected_edits_do_not_hide_later_losses() {
    let mut c = Comparison::default();
    let edits = vec![Item { path: "Tags".into(), hash: 0 }; LISTED + 1];
    record_missing(&mut c, edits, &|p| p == "Tags");
    assert!(c.lossless());
    record_missing(&mut c, vec![Item { path: "Tracks".into(), hash: 1 }], &|p| p == "Tags");
    assert_eq!(c.total, 1);
    assert!(matches!(&c.differences[..],[Difference::Missing(i)] if i.path=="Tracks"));
}

pub(crate) fn same_packets(before: &[Track], after: &[Track], order: Option<&[usize]>) -> bool {
    before.len() == after.len()
        && order.is_none_or(|o| o.len() == before.len())
        && after.iter().enumerate().all(|(i, t)| before.get(order.map_or(i, |o| o[i])).is_some_and(|b| b.packets == t.packets))
}

fn compare_one(track: usize, index: usize, pa: &Packet, pb: &Packet, slack: u64, c: &mut Comparison) {
    let mut field = |field| c.push(Difference::Packet { track, index, field });
    if pa.size == usize::MAX || pa.size != pb.size || pa.hash != pb.hash {
        field("bytes");
    }
    if pa.pts_ns.abs_diff(pb.pts_ns) > slack {
        field("time");
    }
    if pa.duration_ns != 0 && pb.duration_ns != 0 && pa.duration_ns.abs_diff(pb.duration_ns) > slack {
        field("duration");
    }
    if pa.keyframe != pb.keyframe {
        field("keyframe");
    }
}

// Ordinary copies preserve packet order. If interleaving differs, start again
// using per-track vectors so a different mux order is still accepted.
fn stream_compare(source: &Path, copy: &Path) -> Result<Option<Comparison>, Error> {
    let mut a = File::open(source)?;
    let mut b = File::open(copy)?;
    let mkv = sniff(&mut a)?;
    if sniff(&mut b).ok() != Some(mkv) {
        return Ok(None);
    }
    let mut c = Comparison::default();
    if mkv {
        let open = |f| crate::mkv::Demuxer::with_options(f, crate::mkv::OpenOptions { index: false, ..Default::default() });
        let mut x = open(a).map_err(Error::Mkv)?;
        let Ok(mut y) = open(b) else { return Ok(None) };
        if x.tracks().len() != y.tracks().len() || x.tracks().iter().zip(y.tracks()).any(|(a, b)| a.kind != b.kind) {
            return Ok(None);
        }
        let mut counts = vec![0; x.tracks().len()];
        let slack = x.file().info.timestamp_scale.max(y.file().info.timestamp_scale);
        loop {
            match (x.next_packet().map_err(Error::Mkv)?, y.next_packet()) {
                (None, Ok(None)) => break,
                (Some(p), Ok(Some(q))) if p.track == q.track => {
                    let i = p.track;
                    let digest = |p: crate::mkv::Packet| Packet {
                        pts_ns: p.pts_ns,
                        duration_ns: p.duration_ns,
                        keyframe: p.keyframe,
                        size: p.data.len(),
                        hash: hash(&p.data),
                    };
                    compare_one(i, counts[i], &digest(p), &digest(q), slack, &mut c);
                    counts[i] += 1;
                }
                _ => return Ok(None),
            }
        }
    } else {
        let x = crate::mp4::open(&a).map_err(Error::Mp4)?;
        let Ok(y) = crate::mp4::open(&b) else { return Ok(None) };
        if x.tracks.len() != y.tracks.len() {
            return Ok(None);
        }
        for (i, (l, r)) in x.tracks.iter().zip(&y.tracks).enumerate() {
            if l.kind != r.kind || l.samples.len() != r.samples.len() {
                return Ok(None);
            }
            let slack = 1_000_000_000u64.div_ceil(u64::from(l.timescale.min(r.timescale).max(1)));
            for n in 0..l.samples.len() {
                let p = mp4_packet(&x, &a, i, n);
                let q = mp4_packet(&y, &b, i, n);
                compare_one(i, n, &p, &q, slack, &mut c);
            }
        }
    }
    Ok(Some(c))
}

fn mp4_packet(mp4: &crate::mp4::Mp4File, file: &File, i: usize, n: usize) -> Packet {
    let t = &mp4.tracks[i];
    let s = &t.samples[n];
    let ts = t.timescale.max(1);
    let (size, hash) = match mp4.read_sample(file, i, n) {
        Ok(data) => (data.len(), hash(&data)),
        Err(_) => (usize::MAX, 0),
    };
    Packet { pts_ns: to_ns(s.pts, ts), duration_ns: to_ns(i64::from(s.duration), ts) as u64, keyframe: s.is_sync, size, hash }
}

fn compare_packets(a: &[Track], b: &[Track], c: &mut Comparison) {
    if a.len() != b.len() {
        c.push(Difference::TrackCount { source: a.len(), copy: b.len() });
    }
    for (track, (ta, tb)) in a.iter().zip(b).enumerate() {
        if ta.kind != tb.kind {
            c.push(Difference::TrackKind { track, source: ta.kind.clone(), copy: tb.kind.clone() });
        }
        if ta.packets.len() != tb.packets.len() {
            c.push(Difference::PacketCount { track, source: ta.packets.len(), copy: tb.packets.len() });
        }
        let slack = ta.tick_ns.max(tb.tick_ns);
        for (index, (pa, pb)) in ta.packets.iter().zip(&tb.packets).enumerate() {
            compare_one(track, index, pa, pb, slack, c);
        }
    }
}

/// Items of `a` that `b` lacks, and items of `b` that `a` lacks, counting repeats.
pub fn diff(a: &[Item], b: &[Item]) -> (Vec<Item>, Vec<Item>) {
    let mut count: HashMap<&Item, i64> = HashMap::new();
    for i in a {
        *count.entry(i).or_default() += 1;
    }
    for i in b {
        *count.entry(i).or_default() -= 1;
    }
    let (mut missing, mut added) = (Vec::new(), Vec::new());
    for (item, n) in count {
        let to = if n > 0 { &mut missing } else { &mut added };
        to.extend(std::iter::repeat_n(item.clone(), n.unsigned_abs() as usize));
    }
    missing.sort();
    added.sort();
    (missing, added)
}

fn to_ns(t: i64, timescale: u32) -> i64 {
    (i128::from(t) * 1_000_000_000 / i128::from(timescale.max(1))) as i64
}

/// Every packet of the file at `path`, by track.
pub fn packets(path: &Path) -> Result<Vec<Track>, Error> {
    let mut file = File::open(path)?;
    if sniff(&mut file)? { mkv_packets(file) } else { mp4_packets(file) }
}

fn mkv_packets(file: File) -> Result<Vec<Track>, Error> {
    let mut d = frontload_containers::matroska::Demuxer::new(file).map_err(Error::Mkv)?;
    let tick_ns = d.file().info.timestamp_scale;
    let mut tracks: Vec<Track> =
        d.tracks().iter().map(|t| Track { kind: format!("{:?}", t.kind).to_lowercase(), tick_ns, packets: Vec::new() }).collect();
    while let Some(p) = d.next_packet().map_err(Error::Mkv)? {
        if let Some(t) = tracks.get_mut(p.track) {
            t.packets.push(Packet { pts_ns: p.pts_ns, duration_ns: p.duration_ns, keyframe: p.keyframe, size: p.data.len(), hash: hash(&p.data) });
        }
    }
    Ok(tracks)
}

fn mp4_packets(file: File) -> Result<Vec<Track>, Error> {
    let mp4 = frontload_containers::isobmff::open(&file).map_err(Error::Mp4)?;
    let mut tracks = Vec::new();
    for (i, t) in mp4.tracks.iter().enumerate() {
        let ts = t.timescale.max(1);
        let mut packets = Vec::with_capacity(t.samples.len());
        for n in 0..t.samples.len() {
            packets.push(mp4_packet(&mp4, &file, i, n));
        }
        tracks.push(Track { kind: format!("{:?}", t.kind).to_lowercase(), tick_ns: 1_000_000_000u64.div_ceil(u64::from(ts)), packets });
    }
    Ok(tracks)
}

/// Every box or element of the file at `path` that a copy must keep, and whether it is
/// Matroska (`true`) or MP4/MOV (`false`). `None` when the file cannot be walked.
pub fn inventory(path: &Path) -> Result<Option<(bool, Vec<Item>)>, Error> {
    let mut file = File::open(path)?;
    let mkv = sniff(&mut file)?;
    let items = if mkv { mkv_items(&file)? } else { mp4_items(&file)? };
    Ok(items.map(|i| (mkv, i)))
}

// Matroska element IDs.
const SEGMENT: u32 = 0x1853_8067;
const SEEK_HEAD: u32 = 0x114D_9B74;
const CUES: u32 = 0x1C53_BB6B;
const CLUSTER: u32 = 0x1F43_B675;
const VOID: u32 = 0xEC;
const CRC32: u32 = 0xBF;

/// Masters whose children are listed one by one, so an edit to one tag shows as that tag.
const MASTERS: &[u32] = &[
    0x1549_A966, // Info
    0x1654_AE6B, // Tracks
    0xAE,        // TrackEntry
    0xE0,        // Video
    0xE1,        // Audio
    0x55B0,      // Colour
    0x55D0,      // MasteringMetadata
    0x7670,      // Projection
    0x6D80,      // ContentEncodings
    0x6240,      // ContentEncoding
    0x41E4,      // BlockAdditionMapping
    0xE2,        // TrackOperation
    0x1254_C367, // Tags
    0x7373,      // Tag
    0x63C0,      // Targets
    0x67C8,      // SimpleTag
    0x1043_A770, // Chapters
    0x45B9,      // EditionEntry
    0xB6,        // ChapterAtom
    0x80,        // ChapterDisplay
    0x1941_A469, // Attachments
    0x61A7,      // AttachedFile
];

fn name(id: u32) -> String {
    let known = match id {
        0x1549_A966 => "Info",
        0x1654_AE6B => "Tracks",
        0xAE => "TrackEntry",
        0x1254_C367 => "Tags",
        0x7373 => "Tag",
        0x67C8 => "SimpleTag",
        0x45A3 => "TagName",
        0x4487 => "TagString",
        0x1043_A770 => "Chapters",
        0x1941_A469 => "Attachments",
        0x61A7 => "AttachedFile",
        _ => return format!("{id:X}"),
    };
    known.into()
}

fn ebml_header(b: &[u8]) -> Option<(u32, usize, Option<u64>)> {
    let (id, il) = read_id(b)?;
    let (size, sl) = b.get(il..).and_then(read_size)?;
    let size = match size {
        Size::Known(n) => Some(n),
        Size::Unknown => None,
    };
    Some((id, il + sl, size))
}

fn read(src: &File, at: u64, len: u64) -> Result<Vec<u8>, Error> {
    let len = len.min(src.len().saturating_sub(at));
    let mut buf = vec![0u8; usize::try_from(len).map_err(|_| Error::Unrecognised)?];
    src.read_at(at, &mut buf)?;
    Ok(buf)
}

fn mkv_items(src: &File) -> Result<Option<Vec<Item>>, Error> {
    let head = read(src, 0, 64)?;
    let Some((_, hl, Some(hs))) = ebml_header(&head) else { return Ok(None) };
    let seg_at = hl as u64 + hs;
    let Some((SEGMENT, sl, size)) = ebml_header(&read(src, seg_at, 12)?) else { return Ok(None) };
    let start = seg_at + sl as u64;
    let end = size.map_or(src.len(), |s| start.saturating_add(s).min(src.len()));
    let mut items = Vec::new();
    let mut at = start;
    while at < end {
        let Some((id, w, size)) = ebml_header(&read(src, at, 12)?) else { break };
        let data = at + w as u64;
        let Some(size) = size else {
            // An unknown-size element can only be a cluster; the rest is media.
            break;
        };
        if !matches!(id, SEEK_HEAD | CUES | CLUSTER | VOID | CRC32) {
            let body = read(src, data, size)?;
            walk_ebml(id, &body, &name(id), &mut items);
        }
        at = data.saturating_add(size);
    }
    Ok(Some(items))
}

fn walk_ebml(id: u32, body: &[u8], path: &str, items: &mut Vec<Item>) {
    if !MASTERS.contains(&id) {
        items.push(Item { path: path.into(), hash: hash(body) });
        return;
    }
    let mut at = 0usize;
    while at < body.len() {
        let Some((cid, w, Some(size))) = ebml_header(&body[at..]) else {
            items.push(Item { path: format!("{path}/?"), hash: hash(&body[at..]) });
            return;
        };
        let end = at.saturating_add(w).saturating_add(size as usize).min(body.len());
        if !matches!(cid, VOID | CRC32) {
            walk_ebml(cid, &body[at + w..end], &format!("{path}/{}", name(cid)), items);
        }
        at = end;
    }
}

/// Boxes a copy rewrites or drops by design. Media data is checked packet by packet.
const SKIPPED: &[&[u8; 4]] = &[b"mdat", b"free", b"skip", b"wide", b"stco", b"co64", b"sidx", b"mfra"];

const CONTAINERS: &[&[u8; 4]] =
    &[b"moov", b"trak", b"mdia", b"minf", b"stbl", b"udta", b"edts", b"dinf", b"mvex", b"tref", b"meta", b"ilst", b"sinf", b"schi", b"gmhd", b"tapt"];

fn fourcc(k: &[u8]) -> String {
    k.iter().map(|&c| char::from(c)).collect()
}

/// (type, header length, total size) of the box at the start of `b`, given `rest` bytes remain.
fn box_header(b: &[u8], rest: u64) -> Option<([u8; 4], usize, u64)> {
    let size = u64::from(u32::from_be_bytes(b.get(..4)?.try_into().ok()?));
    let kind: [u8; 4] = b.get(4..8)?.try_into().ok()?;
    let (size, hl) = match size {
        0 => (rest, 8),
        1 => (u64::from_be_bytes(b.get(8..16)?.try_into().ok()?), 16),
        n => (n, 8),
    };
    let hl = if &kind == b"uuid" { hl + 16 } else { hl };
    (size >= hl as u64).then_some((kind, hl, size))
}

fn box_name(kind: &[u8; 4], b: &[u8], hl: usize) -> String {
    if kind == b"uuid" {
        let id: String = b.get(hl - 16..hl).unwrap_or_default().iter().map(|x| format!("{x:02x}")).collect();
        format!("uuid:{id}")
    } else {
        fourcc(kind)
    }
}

fn mp4_items(src: &File) -> Result<Option<Vec<Item>>, Error> {
    let len = src.len();
    let mut items = Vec::new();
    let mut at = 0u64;
    while at + 8 <= len {
        let h = read(src, at, 32)?;
        let Some((kind, hl, size)) = box_header(&h, len - at) else { break };
        if !SKIPPED.contains(&&kind) {
            let name = box_name(&kind, &h, hl);
            let body = read(src, at + hl as u64, size - hl as u64)?;
            walk_box(&kind, &body, &name, false, &mut items);
        }
        at = at.saturating_add(size);
    }
    Ok(Some(items))
}

fn walk_box(kind: &[u8; 4], body: &[u8], path: &str, in_ilst: bool, items: &mut Vec<Item>) {
    // Every item under `ilst` holds `data`, `mean` and `name` boxes.
    if !(CONTAINERS.contains(&kind) || in_ilst) {
        items.push(Item { path: path.into(), hash: hash(body) });
        return;
    }
    let mut body = body;
    if kind == b"meta" && body.get(4..8) != Some(b"hdlr") {
        // ISO `meta` is a full box; QuickTime's is not.
        items.push(Item { path: format!("{path}/(version)"), hash: hash(body.get(..4).unwrap_or_default()) });
        body = body.get(4..).unwrap_or_default();
    }
    let mut at = 0usize;
    while at + 8 <= body.len() {
        let Some((k, hl, size)) = box_header(&body[at..], (body.len() - at) as u64) else {
            items.push(Item { path: format!("{path}/?"), hash: hash(&body[at..]) });
            return;
        };
        let end = at.saturating_add(size as usize).min(body.len());
        if !SKIPPED.contains(&&k) {
            let child = format!("{path}/{}", box_name(&k, &body[at..], hl));
            walk_box(&k, &body[(at + hl).min(end)..end], &child, kind == b"ilst", items);
        }
        at = end;
    }
}
