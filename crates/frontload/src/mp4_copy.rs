//! Lossless MP4/MOV copy: the same file with the `moov` at the front and spare room after it.
//!
//! The copy moves bytes, it does not remux. Every top-level box but the `moov` and padding is
//! carried byte for byte, media included, and so is every box inside the `moov` except the chunk
//! offset tables, which are corrected to where the media now is. Tracks this crate has no model
//! of, such as Apple's `mebx` or GoPro's `gpmd`, survive because nothing opens them.
//!
//! The layout written is `ftyp`, `moov`, a `free` box of spare room, then every other top-level
//! box in its original order. Padding (`free`, `skip`, `wide`) is dropped, since the new `free`
//! box replaces it. Chunk offsets past 4 GiB turn every `stco` into a `co64`.
//!
//! A fragmented file becomes a normal one: its fragments' sample tables are rebuilt into each
//! track's `stbl`, and the `moof`, `mvex`, `sidx`, `mfra` and `styp` boxes are left out, which
//! the report says. The samples and their timing are unchanged.
//!
//! Refused rather than guessed at: media in another file (`dref`), offsets this code cannot
//! correct (`saio`, `iloc`), and a chunk that is not inside a box carried over. The copy is checked with [`crate::verify`] before it is kept: a copy that
//! lost a packet or a box is deleted and reported.

use std::fs::{self, File, OpenOptions};
use std::io::{self, BufWriter, Read, Seek, SeekFrom, Write};
use std::path::Path;

use crate::verify::{Comparison, verify};

/// Options for [`copy`].
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Bytes of spare room after the `moov`, in a `free` box, for metadata to grow into.
    pub room: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self { room: crate::mp4::DEFAULT_METADATA_ROOM }
    }
}

/// What [`copy`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Bytes of `free`, `skip` and `wide` padding left out.
    pub padding_dropped: u64,
    /// Chunk offsets corrected.
    pub offsets: u64,
    /// The chunk offset tables had to become 64-bit (`co64`).
    pub widened: bool,
    /// Bytes of spare room after the `moov`.
    pub room: u64,
    /// The source was fragmented, and these boxes were left out after their samples were indexed
    /// in the `moov`: `moof`, `mvex` and the like, with how many of each.
    pub defragmented: Vec<(String, usize)>,
}

/// Errors from [`copy`].
#[derive(Debug)]
pub enum Error {
    /// Reading or writing failed. No copy is left behind.
    Io(io::Error),
    /// The source is not an MP4 or MOV file this code can read.
    Malformed(String),
    /// The file holds something a copy could not keep correct. Nothing was written.
    Refused(String),
    /// The copy was written but lost something, so it was deleted.
    NotLossless(Box<Comparison>),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Malformed(why) => write!(f, "not a readable MP4/MOV file: {why}"),
            Error::Refused(why) => write!(f, "refused: {why}"),
            Error::NotLossless(c) => write!(f, "the copy lost {} things, so it was deleted: {:?}", c.total, c.differences),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

type Result<T> = std::result::Result<T, Error>;

fn malformed<T>(why: impl Into<String>) -> Result<T> {
    Err(Error::Malformed(why.into()))
}

fn refused<T>(why: impl Into<String>) -> Result<T> {
    Err(Error::Refused(why.into()))
}

/// A box's type, header length and whole length, read from the front of `b`. `rest` is how far
/// its parent runs, for a box whose size field says "to the end".
fn header(b: &[u8], rest: u64) -> Result<([u8; 4], usize, u64)> {
    let Some(size) = b.get(..4) else { return malformed("a box header is cut short") };
    let size = u64::from(u32::from_be_bytes([size[0], size[1], size[2], size[3]]));
    let Some(kind) = b.get(4..8) else { return malformed("a box header is cut short") };
    let kind = [kind[0], kind[1], kind[2], kind[3]];
    let (size, hl) = match size {
        0 => (rest, 8),
        1 => match b.get(8..16) {
            Some(l) => (u64::from_be_bytes([l[0], l[1], l[2], l[3], l[4], l[5], l[6], l[7]]), 16),
            None => return malformed("a 64-bit box header is cut short"),
        },
        n => (n, 8),
    };
    let hl = if &kind == b"uuid" { hl + 16 } else { hl };
    if size < hl as u64 || size > rest {
        return malformed(format!("the {} box has an impossible size", fourcc(&kind)));
    }
    Ok((kind, hl, size))
}

fn fourcc(k: &[u8; 4]) -> String {
    k.iter().map(|&c| char::from(c)).collect()
}

/// A box of the `moov` tree. Only the boxes on the way to the chunk offsets are opened; every
/// other box is kept as the bytes it was read from.
enum Node {
    Raw(Vec<u8>),
    Container { kind: [u8; 4], children: Vec<Node> },
    Offsets(Vec<u64>),
}

const OPENED: &[&[u8; 4]] = &[b"trak", b"mdia", b"minf", b"stbl", b"dinf"];

impl Node {
    fn kind(&self) -> Option<[u8; 4]> {
        match self {
            Node::Raw(b) => b.get(4..8).map(|k| [k[0], k[1], k[2], k[3]]),
            Node::Container { kind, .. } => Some(*kind),
            Node::Offsets(_) => Some(*b"stco"),
        }
    }

    fn child_mut(&mut self, kind: &[u8; 4]) -> Option<&mut Node> {
        match self {
            Node::Container { children, .. } => children.iter_mut().find(|c| c.kind().as_ref() == Some(kind)),
            _ => None,
        }
    }
}

fn find_raw<'a>(nodes: &'a mut [Node], kind: &[u8; 4]) -> Option<&'a mut Vec<u8>> {
    nodes.iter_mut().find_map(|n| match n {
        Node::Raw(b) if b.get(4..8) == Some(kind) => Some(b),
        _ => None,
    })
}

fn parse_children(body: &[u8]) -> Result<Vec<Node>> {
    let mut nodes = Vec::new();
    let mut at = 0usize;
    while at < body.len() {
        if body.len() - at < 8 {
            // Trailing bytes too short for a box: kept, as some writers leave a zero terminator.
            nodes.push(Node::Raw(body[at..].to_vec()));
            break;
        }
        let (kind, hl, size) = header(&body[at..], (body.len() - at) as u64)?;
        let whole = &body[at..at + size as usize];
        let payload = &whole[hl..];
        nodes.push(match &kind {
            k if OPENED.contains(&k) => Node::Container { kind, children: parse_children(payload)? },
            b"stco" | b"co64" => Node::Offsets(parse_offsets(&kind, payload)?),
            b"saio" => return refused("the file has auxiliary sample offsets (saio), which a copy cannot correct yet"),
            b"dref" => {
                check_dref(payload)?;
                Node::Raw(whole.to_vec())
            }
            _ => Node::Raw(whole.to_vec()),
        });
        at += size as usize;
    }
    Ok(nodes)
}

fn parse_offsets(kind: &[u8; 4], p: &[u8]) -> Result<Vec<u64>> {
    let wide = kind == b"co64";
    let Some(n) = p.get(4..8) else { return malformed("a chunk offset table is cut short") };
    let n = u32::from_be_bytes([n[0], n[1], n[2], n[3]]) as usize;
    let w = if wide { 8 } else { 4 };
    let Some(table) = p.get(8..8 + n.saturating_mul(w)) else { return malformed("a chunk offset table is cut short") };
    Ok(table
        .chunks_exact(w)
        .map(|c| {
            if wide { u64::from_be_bytes(c.try_into().unwrap_or_default()) } else { u64::from(u32::from_be_bytes(c.try_into().unwrap_or_default())) }
        })
        .collect())
}

/// Every data reference must say the media is in this file.
fn check_dref(p: &[u8]) -> Result<()> {
    let Some(n) = p.get(4..8) else { return malformed("dref is cut short") };
    let n = u32::from_be_bytes([n[0], n[1], n[2], n[3]]);
    let mut at = 8usize;
    for _ in 0..n {
        let Some(rest) = p.get(at..) else { return malformed("dref is cut short") };
        let (_, _, size) = header(rest, rest.len() as u64)?;
        let flags = rest.get(9..12).map_or(0, |f| u32::from_be_bytes([0, f[0], f[1], f[2]]));
        if flags & 1 == 0 {
            return refused("the media is in another file (dref), which a copy cannot carry");
        }
        at += size as usize;
    }
    Ok(())
}

fn each_offset(nodes: &[Node], f: &mut impl FnMut(u64)) {
    for n in nodes {
        match n {
            Node::Container { children, .. } => each_offset(children, f),
            Node::Offsets(o) => o.iter().copied().for_each(&mut *f),
            Node::Raw(_) => {}
        }
    }
}

fn put_header(out: &mut Vec<u8>, kind: &[u8; 4], payload_len: u64) {
    let size = payload_len + 8;
    if let Ok(s) = u32::try_from(size) {
        out.extend_from_slice(&s.to_be_bytes());
        out.extend_from_slice(kind);
    } else {
        out.extend_from_slice(&1u32.to_be_bytes());
        out.extend_from_slice(kind);
        out.extend_from_slice(&(size + 8).to_be_bytes());
    }
}

/// The bytes of `nodes`, chunk offsets passed through `map`, as 64-bit when `wide`.
fn serialize(nodes: &[Node], wide: bool, map: &impl Fn(u64) -> u64) -> Vec<u8> {
    let mut out = Vec::new();
    for n in nodes {
        match n {
            Node::Raw(b) => out.extend_from_slice(b),
            Node::Container { kind, children } => {
                let body = serialize(children, wide, map);
                put_header(&mut out, kind, body.len() as u64);
                out.extend(body);
            }
            Node::Offsets(o) => {
                let mut body = vec![0u8; 4];
                body.extend_from_slice(&(o.len() as u32).to_be_bytes());
                for &v in o {
                    let v = map(v);
                    if wide {
                        body.extend_from_slice(&v.to_be_bytes());
                    } else {
                        body.extend_from_slice(&(v as u32).to_be_bytes());
                    }
                }
                put_header(&mut out, if wide { b"co64" } else { b"stco" }, body.len() as u64);
                out.extend(body);
            }
        }
    }
    out
}

struct Top {
    kind: [u8; 4],
    offset: u64,
    size: u64,
}

fn read_at(f: &mut File, at: u64, len: u64) -> Result<Vec<u8>> {
    let mut buf = vec![0u8; usize::try_from(len).map_err(|_| Error::Refused("a box too large to hold in memory".into()))?];
    f.seek(SeekFrom::Start(at))?;
    f.read_exact(&mut buf)?;
    Ok(buf)
}

fn top_level(f: &mut File) -> Result<Vec<Top>> {
    let len = f.metadata()?.len();
    let mut boxes = Vec::new();
    let mut at = 0u64;
    while at < len {
        if len - at < 8 {
            return malformed(format!("{} stray bytes at the end", len - at));
        }
        let h = read_at(f, at, (len - at).min(32))?;
        let (kind, _, size) = header(&h, len - at)?;
        boxes.push(Top { kind, offset: at, size });
        at += size;
    }
    Ok(boxes)
}

/// Whether the top-level `meta` box holds item locations (`iloc`), which point into the file.
fn has_iloc(meta: &[u8]) -> Result<bool> {
    let (_, hl, _) = header(meta, meta.len() as u64)?;
    let body = &meta[hl..];
    let body = if body.get(4..8) == Some(b"hdlr") { body } else { body.get(4..).unwrap_or_default() };
    let mut at = 0usize;
    while at + 8 <= body.len() {
        let (kind, _, size) = header(&body[at..], (body.len() - at) as u64)?;
        if &kind == b"iloc" {
            return Ok(true);
        }
        at += size as usize;
    }
    Ok(false)
}

/// Copy the MP4 or MOV file at `src` to `dst`, which must not exist, with the `moov` at the
/// front and `opts.room` bytes of spare room after it. The source is only read.
pub fn copy(src: &Path, dst: &Path, opts: Options) -> Result<Report> {
    copy_edited(src, dst, opts, None, &|_| false)
}

/// A change to the `moov`'s body made on the way through a copy: the body in, the new body out.
pub(crate) type MoovEdit<'a> = &'a dyn Fn(&[u8]) -> Result<Vec<u8>>;

/// [`copy`], with the `moov`'s body changed by `edit` first. A box missing from the copy is a
/// loss unless `changed` names its path.
pub(crate) fn copy_edited(src: &Path, dst: &Path, opts: Options, edit: Option<MoovEdit<'_>>, changed: &dyn Fn(&str) -> bool) -> Result<Report> {
    let mut f = File::open(src)?;
    let tops = top_level(&mut f)?;
    for t in &tops {
        match &t.kind {
            b"meta" if has_iloc(&read_at(&mut f, t.offset, t.size)?)? => {
                return refused("the file has item locations (iloc), as HEIF does, which a copy cannot correct yet");
            }
            _ => {}
        }
    }
    let mut moovs = tops.iter().filter(|t| &t.kind == b"moov");
    let Some(moov) = moovs.next() else { return malformed("no moov") };
    if moovs.next().is_some() {
        return malformed("two moov boxes");
    }
    let raw = read_at(&mut f, moov.offset, moov.size)?;
    let (_, hl, _) = header(&raw, moov.size)?;
    let edited;
    let body = match edit {
        Some(edit) => {
            edited = edit(&raw[hl..])?;
            &edited[..]
        }
        None => &raw[hl..],
    };
    let mut tree = parse_children(body)?;

    let fragmented = tops.iter().any(|t| &t.kind == b"moof");
    let dropped_kinds: &[&[u8; 4]] = if fragmented { &[b"moof", b"mfra", b"sidx", b"styp"] } else { &[] };
    let mut defragmented = Vec::new();
    if fragmented {
        defragment(&f, &mut tree)?;
        defragmented.push(("moov/mvex".to_string(), 1));
        for k in dropped_kinds {
            let n = tops.iter().filter(|t| &&t.kind == k).count();
            if n > 0 {
                defragmented.push((fourcc(k), n));
            }
        }
    }

    let padding = |k: &[u8; 4]| matches!(k, b"free" | b"skip" | b"wide");
    let ftyp = tops.iter().find(|t| &t.kind == b"ftyp");
    let carried: Vec<&Top> =
        tops.iter().filter(|t| !matches!(&t.kind, b"ftyp" | b"moov") && !padding(&t.kind) && !dropped_kinds.contains(&&t.kind)).collect();
    let padding_dropped = tops.iter().filter(|t| padding(&t.kind)).map(|t| t.size).sum();

    // Every chunk must lie inside a box that is carried over.
    let mut count = 0u64;
    let mut stray = None;
    each_offset(&tree, &mut |o| {
        count += 1;
        if !carried.iter().any(|t| o >= t.offset && o < t.offset + t.size) {
            stray.get_or_insert(o);
        }
    });
    if let Some(o) = stray {
        return refused(format!("a chunk at {o} is not inside a box the copy carries"));
    }

    let room = opts.room.clamp(8, u64::from(u32::MAX));
    let head = ftyp.map_or(0, |t| t.size);
    let layout = |moov_len: u64| -> Vec<(u64, u64, u64)> {
        let mut at = head + moov_len + room;
        carried
            .iter()
            .map(|t| {
                let placed = (t.offset, t.offset + t.size, at);
                at += t.size;
                placed
            })
            .collect()
    };
    let mapper = |places: Vec<(u64, u64, u64)>| move |o: u64| places.iter().find(|p| o >= p.0 && o < p.1).map_or(o, |p| p.2 + (o - p.0));
    // The moov's length decides where the media goes, and the offsets' width decides the moov's
    // length: try 32-bit first.
    let boxed = |body: Vec<u8>| body.len() as u64 + if body.len() as u64 + 8 > u64::from(u32::MAX) { 16 } else { 8 };
    let map = mapper(layout(boxed(serialize(&tree, false, &|o| o))));
    let mut widened = false;
    each_offset(&tree, &mut |o| widened |= map(o) > u64::from(u32::MAX));
    let body = if widened {
        let map = mapper(layout(boxed(serialize(&tree, true, &|o| o))));
        serialize(&tree, true, &map)
    } else {
        serialize(&tree, false, &map)
    };
    let mut moov_bytes = Vec::with_capacity(body.len() + 16);
    put_header(&mut moov_bytes, b"moov", body.len() as u64);
    moov_bytes.extend(body);

    let out = OpenOptions::new().write(true).create_new(true).open(dst)?;
    let written = write_copy(&mut f, out, ftyp, &moov_bytes, room, &carried);
    let kept = written.and_then(|()| {
        let c = verify(src, dst).map_err(|e| Error::Malformed(e.to_string()))?;
        let c = if fragmented { allow_rebuilt(c) } else { c };
        let c = allow(c, changed);
        if c.lossless() { Ok(()) } else { Err(Error::NotLossless(Box::new(c))) }
    });
    if let Err(e) = kept {
        let _ = fs::remove_file(dst);
        return Err(e);
    }
    Ok(Report { padding_dropped, offsets: count, widened, room, defragmented })
}

fn write_copy(src: &mut File, out: File, ftyp: Option<&Top>, moov: &[u8], room: u64, carried: &[&Top]) -> Result<()> {
    let mut w = BufWriter::with_capacity(1 << 20, out);
    if let Some(t) = ftyp {
        w.write_all(&read_at(src, t.offset, t.size)?)?;
    }
    w.write_all(moov)?;
    let mut free = Vec::with_capacity(16);
    put_header(&mut free, b"free", room - 8);
    let zeros = room - 8;
    w.write_all(&free)?;
    // Skipped rather than written, so a large reserve costs no disk where files can be sparse.
    w.seek(SeekFrom::Current(i64::try_from(zeros).unwrap_or(i64::MAX)))?;
    for t in carried {
        src.seek(SeekFrom::Start(t.offset))?;
        let n = io::copy(&mut (&mut *src).take(t.size), &mut w)?;
        if n != t.size {
            return malformed("the file ended while copying");
        }
    }
    let out = w.into_inner().map_err(|e| Error::Io(e.into_error()))?;
    out.sync_all()?;
    Ok(())
}

/// What a defragmented copy rebuilds or leaves out by design, taken off the list of losses:
/// the fragments, and the tables and durations that now describe their samples.
fn allow(mut c: Comparison, changed: &dyn Fn(&str) -> bool) -> Comparison {
    let before = c.differences.len();
    c.differences.retain(|d| !matches!(d, crate::verify::Difference::Missing(i) if changed(&i.path)));
    c.total -= before - c.differences.len();
    c
}

fn allow_rebuilt(mut c: Comparison) -> Comparison {
    const REBUILT: &[&str] = &["/elst", "/stts", "/ctts", "/stss", "/stsz", "/stz2", "/stsc", "/sbgp", "/sdtp", "/mvhd", "/tkhd", "/mdhd", "/mehd"];
    let gone = |p: &str| {
        ["moof", "mfra", "sidx", "styp", "moov/mvex"].iter().any(|k| p == *k || p.starts_with(&format!("{k}/")))
            || REBUILT.iter().any(|r| p.ends_with(r))
    };
    let before = c.differences.len();
    c.differences.retain(|d| !matches!(d, crate::verify::Difference::Missing(i) if gone(&i.path)));
    c.total -= before - c.differences.len();
    c
}

fn put_box(kind: &[u8; 4], body: &[u8]) -> Node {
    let mut b = Vec::with_capacity(body.len() + 16);
    put_header(&mut b, kind, body.len() as u64);
    b.extend_from_slice(body);
    Node::Raw(b)
}

fn full(version: u8) -> Vec<u8> {
    vec![version, 0, 0, 0]
}

/// Write `value` into the duration field of an `mvhd`, `mdhd` or `tkhd` box.
fn set_duration(b: &mut [u8], value: u64) -> Result<()> {
    let kind = [b[4], b[5], b[6], b[7]];
    let hl = if u32::from_be_bytes([b[0], b[1], b[2], b[3]]) == 1 { 16 } else { 8 };
    let Some(&version) = b.get(hl) else { return malformed("a header box is cut short") };
    let at = match (&kind, version) {
        (b"tkhd", 1) => 28,
        (b"tkhd", _) => 20,
        (_, 1) => 24,
        _ => 16,
    } + hl;
    if version == 1 {
        let Some(f) = b.get_mut(at..at + 8) else { return malformed("a header box is cut short") };
        f.copy_from_slice(&value.to_be_bytes());
    } else {
        let Ok(v) = u32::try_from(value) else { return refused(format!("the {} duration needs a 64-bit field", fourcc(&kind))) };
        let Some(f) = b.get_mut(at..at + 4) else { return malformed("a header box is cut short") };
        f.copy_from_slice(&v.to_be_bytes());
    }
    Ok(())
}

fn track_id(trak: &mut Node) -> Option<u32> {
    let Node::Container { children, .. } = trak else { return None };
    let tkhd = find_raw(children, b"tkhd")?;
    let hl = if u32::from_be_bytes(tkhd.get(..4)?.try_into().ok()?) == 1 { 16 } else { 8 };
    let at = hl + if *tkhd.get(hl)? == 1 { 20 } else { 12 };
    Some(u32::from_be_bytes(tkhd.get(at..at + 4)?.try_into().ok()?))
}

/// Index every track's samples, wherever its fragments put them, in its own `stbl`.
fn defragment(f: &File, tree: &mut Vec<Node>) -> Result<()> {
    let m = craft_media::isobmff::open(f).map_err(|e| Error::Malformed(e.to_string()))?;
    if m.tracks.iter().any(|t| t.pcm_chunked) {
        return refused("a track of uncompressed audio is read a chunk at a time, so its samples cannot be indexed one by one");
    }
    tree.retain(|n| n.kind() != Some(*b"mvex"));
    let mut movie_duration = 0u64;
    for trak in tree.iter_mut().filter(|n| n.kind() == Some(*b"trak")) {
        let Some(id) = track_id(trak) else { return malformed("a track without a tkhd") };
        let Some(t) = m.tracks.iter().find(|t| t.id == id) else { return malformed(format!("track {id} is not in the file")) };
        let media = rebuild_stbl(trak, t)?;
        let Node::Container { children, .. } = &mut *trak else { continue };
        let edits = match find_raw(children, b"edts") {
            Some(b) => close_open_edits(b, media, m.timescale, t.timescale)?,
            None => 0,
        };
        let shown = if edits > 0 { edits } else { (u128::from(media) * u128::from(m.timescale) / u128::from(t.timescale.max(1))) as u64 };
        movie_duration = movie_duration.max(shown);
        if let Some(b) = find_raw(children, b"tkhd") {
            set_duration(b, shown)?;
        }
        if let Some(Node::Container { children, .. }) = trak.child_mut(b"mdia")
            && let Some(b) = find_raw(children, b"mdhd")
        {
            set_duration(b, media)?;
        }
    }
    if let Some(b) = find_raw(tree, b"mvhd") {
        set_duration(b, movie_duration)?;
    }
    Ok(())
}

/// Replace the sample tables of `trak` with ones built from `t`'s samples. Returns the media
/// duration in the track's timescale.
fn rebuild_stbl(trak: &mut Node, t: &craft_media::isobmff::Track) -> Result<u64> {
    let s = &t.samples;
    if s.first().is_some_and(|x| x.dts != 0) {
        return refused(format!("track {} starts at decode time {}, which the sample tables cannot say", t.id, s[0].dts));
    }
    // Durations from the decode times, so a gap between fragments survives; the last keeps its own.
    let mut durations: Vec<u64> = Vec::with_capacity(s.len());
    for (i, x) in s.iter().enumerate() {
        let d = match s.get(i + 1) {
            Some(n) => u64::try_from(n.dts - x.dts).map_err(|_| Error::Refused(format!("track {} goes back in decode time", t.id)))?,
            None => u64::from(x.duration),
        };
        if d > u64::from(u32::MAX) {
            return refused(format!("track {} has a gap too long for one sample", t.id));
        }
        durations.push(d);
    }
    let media: u64 = durations.iter().sum();

    let mut stts = full(0);
    let runs = run_lengths(&durations);
    stts.extend_from_slice(&(runs.len() as u32).to_be_bytes());
    for (n, d) in &runs {
        stts.extend_from_slice(&n.to_be_bytes());
        stts.extend_from_slice(&(*d as u32).to_be_bytes());
    }
    let offsets: Vec<i64> = s.iter().map(|x| x.pts - x.dts).collect();
    let ctts = offsets.iter().any(|&o| o != 0).then(|| {
        let signed = offsets.iter().any(|&o| o < 0);
        let mut b = full(u8::from(signed));
        let runs = run_lengths(&offsets);
        b.extend_from_slice(&(runs.len() as u32).to_be_bytes());
        for (n, o) in runs {
            b.extend_from_slice(&n.to_be_bytes());
            b.extend_from_slice(&(o as i32).to_be_bytes());
        }
        b
    });
    let stss = s.iter().any(|x| !x.is_sync).then(|| {
        let sync: Vec<u32> = s.iter().enumerate().filter(|(_, x)| x.is_sync).map(|(i, _)| i as u32 + 1).collect();
        let mut b = full(0);
        b.extend_from_slice(&(sync.len() as u32).to_be_bytes());
        sync.iter().for_each(|i| b.extend_from_slice(&i.to_be_bytes()));
        b
    });
    let mut stsz = full(0);
    stsz.extend_from_slice(&0u32.to_be_bytes());
    stsz.extend_from_slice(&(s.len() as u32).to_be_bytes());
    s.iter().for_each(|x| stsz.extend_from_slice(&x.size.to_be_bytes()));

    // A chunk is a run of samples that sit back to back and share a description.
    let mut chunks: Vec<(u64, u32, u32)> = Vec::new(); // (offset, samples, description)
    for (i, x) in s.iter().enumerate() {
        match chunks.last_mut() {
            Some(c) if i > 0 && s[i - 1].offset + u64::from(s[i - 1].size) == x.offset && c.2 == x.description_index => c.1 += 1,
            _ => chunks.push((x.offset, 1, x.description_index)),
        }
    }
    let mut stsc_entries: Vec<(u32, u32, u32)> = Vec::new();
    for (i, c) in chunks.iter().enumerate() {
        if stsc_entries.last().is_none_or(|e| e.1 != c.1 || e.2 != c.2) {
            stsc_entries.push((i as u32 + 1, c.1, c.2));
        }
    }
    let mut stsc = full(0);
    stsc.extend_from_slice(&(stsc_entries.len() as u32).to_be_bytes());
    for (first, n, d) in stsc_entries {
        for v in [first, n, d] {
            stsc.extend_from_slice(&v.to_be_bytes());
        }
    }

    let Some(Node::Container { children, .. }) = trak.child_mut(b"mdia").and_then(|m| m.child_mut(b"minf")).and_then(|m| m.child_mut(b"stbl")) else {
        return malformed(format!("track {} has no stbl", t.id));
    };
    const TABLES: &[&[u8; 4]] = &[b"stts", b"ctts", b"stss", b"stsz", b"stz2", b"stsc", b"stco", b"co64", b"sbgp", b"sdtp"];
    children.retain(|n| !n.kind().is_some_and(|k| TABLES.contains(&&k)));
    children.push(put_box(b"stts", &stts));
    if let Some(b) = ctts {
        children.push(put_box(b"ctts", &b));
    }
    if let Some(b) = stss {
        children.push(put_box(b"stss", &b));
    }
    children.push(put_box(b"stsz", &stsz));
    children.push(put_box(b"stsc", &stsc));
    children.push(Node::Offsets(chunks.iter().map(|c| c.0).collect()));
    Ok(media)
}

fn run_lengths<T: Copy + PartialEq>(v: &[T]) -> Vec<(u32, T)> {
    let mut runs: Vec<(u32, T)> = Vec::new();
    for &x in v {
        match runs.last_mut() {
            Some((n, y)) if *y == x => *n += 1,
            _ => runs.push((1, x)),
        }
    }
    runs
}

/// A fragmented file's edit list may give its edit a duration of 0, meaning "to the end, however
/// long that turns out". In a whole file 0 means 0, so the real length is written in. Returns the
/// edit list's total duration in the movie timescale.
fn close_open_edits(edts: &mut [u8], media: u64, movie_ts: u32, media_ts: u32) -> Result<u64> {
    let short = || Error::Malformed("an edit list is cut short".into());
    let hl = if u32::from_be_bytes(edts.get(..4).ok_or_else(short)?.try_into().map_err(|_| short())?) == 1 { 16 } else { 8 };
    let elst = hl;
    if edts.get(elst + 4..elst + 8) != Some(b"elst") {
        return Ok(0);
    }
    let v1 = *edts.get(elst + 8).ok_or_else(short)? == 1;
    let n = u32::from_be_bytes(edts.get(elst + 12..elst + 16).ok_or_else(short)?.try_into().map_err(|_| short())?) as usize;
    let ew = if v1 { 20 } else { 12 };
    let mut total = 0u64;
    for i in 0..n {
        let at = elst + 16 + i * ew;
        let e = edts.get_mut(at..at + ew).ok_or_else(short)?;
        let (dur, time) = if v1 {
            (u64::from_be_bytes(e[..8].try_into().unwrap_or_default()), i64::from_be_bytes(e[8..16].try_into().unwrap_or_default()))
        } else {
            (
                u64::from(u32::from_be_bytes(e[..4].try_into().unwrap_or_default())),
                i64::from(i32::from_be_bytes(e[4..8].try_into().unwrap_or_default())),
            )
        };
        let dur = if dur == 0 && time >= 0 {
            let left = media.saturating_sub(time as u64);
            let d = (u128::from(left) * u128::from(movie_ts) / u128::from(media_ts.max(1))) as u64;
            if v1 {
                e[..8].copy_from_slice(&d.to_be_bytes());
            } else {
                let Ok(d32) = u32::try_from(d) else { return refused("an edit needs a 64-bit duration") };
                e[..4].copy_from_slice(&d32.to_be_bytes());
            }
            d
        } else {
            dur
        };
        total += dur;
    }
    Ok(total)
}

// ---- Repairs made on the moov ----------------------------------------------------------------

/// A duration from `mvhd`, `tkhd` or `mdhd`.
fn get_duration(b: &[u8]) -> Option<u64> {
    let kind = b.get(4..8)?;
    let hl = if u32::from_be_bytes(b.get(..4)?.try_into().ok()?) == 1 { 16 } else { 8 };
    let version = *b.get(hl)?;
    let at = match (kind, version) {
        (b"tkhd", 1) => 28,
        (b"tkhd", _) => 20,
        (_, 1) => 24,
        _ => 16,
    } + hl;
    if version == 1 {
        Some(u64::from_be_bytes(b.get(at..at + 8)?.try_into().ok()?))
    } else {
        Some(u64::from(u32::from_be_bytes(b.get(at..at + 4)?.try_into().ok()?)))
    }
}

/// An edit list cut so it shows no more than `shown`, in the movie timescale. Returns its new
/// total.
fn clip_edits(edts: &mut [u8], shown: u64) -> Option<u64> {
    let hl = if u32::from_be_bytes(edts.get(..4)?.try_into().ok()?) == 1 { 16 } else { 8 };
    let elst = hl;
    if edts.get(elst + 4..elst + 8)? != b"elst" {
        return None;
    }
    let version = *edts.get(elst + 8)?;
    let n = u32::from_be_bytes(edts.get(elst + 12..elst + 16)?.try_into().ok()?) as usize;
    let w = if version == 1 { 20 } else { 12 };
    let mut total = 0u64;
    for i in 0..n {
        let at = elst + 16 + i * w;
        let d = if version == 1 {
            u64::from_be_bytes(edts.get(at..at + 8)?.try_into().ok()?)
        } else {
            u64::from(u32::from_be_bytes(edts.get(at..at + 4)?.try_into().ok()?))
        };
        let left = shown.saturating_sub(total);
        let d2 = d.min(left);
        if version == 1 {
            edts.get_mut(at..at + 8)?.copy_from_slice(&d2.to_be_bytes());
        } else {
            edts.get_mut(at..at + 4)?.copy_from_slice(&(d2 as u32).to_be_bytes());
        }
        total += d2;
    }
    Some(total)
}

/// What [`repair_moov`] changed.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct MoovRepairs {
    pub(crate) samples_dropped: u64,
    pub(crate) durations_set: usize,
    pub(crate) hev1_retagged: usize,
}

/// Whether an `hev1` sample entry's `hvcC` holds the video, sequence and picture parameter sets,
/// so the stream needs none of its own and the entry can say `hvc1`.
fn hev1_self_contained(entry: &[u8]) -> bool {
    // A visual sample entry's own fields take 78 bytes after its header.
    let Some(mut rest) = entry.get(8 + 78..) else { return false };
    while rest.len() >= 8 {
        let size = u32::from_be_bytes([rest[0], rest[1], rest[2], rest[3]]) as usize;
        if size < 8 || size > rest.len() {
            return false;
        }
        if &rest[4..8] == b"hvcC" {
            let c = &rest[8..size];
            let Some(&count) = c.get(22) else { return false };
            let mut at = 23usize;
            let mut found = [false; 3];
            for _ in 0..count {
                let (Some(&t), Some(n)) = (c.get(at), c.get(at + 1..at + 3)) else { return false };
                let n = u16::from_be_bytes([n[0], n[1]]);
                at += 3;
                for _ in 0..n {
                    let Some(l) = c.get(at..at + 2) else { return false };
                    at += 2 + usize::from(u16::from_be_bytes([l[0], l[1]]));
                }
                if let Some(i) = (t & 0x3F).checked_sub(32).filter(|i| *i < 3) {
                    found[usize::from(i)] |= n > 0;
                }
            }
            return found.iter().all(|f| *f);
        }
        rest = &rest[size..];
    }
    false
}

/// The `moov` body with the safe repairs made, and with every track's samples cut to those
/// inside the first `present` bytes of the file when `present` is given (a salvage).
pub(crate) fn repair_moov(f: &File, body: &[u8], present: Option<u64>, retag_hev1: bool) -> Result<(Vec<u8>, MoovRepairs)> {
    let m = craft_media::isobmff::open(f).map_err(|e| Error::Malformed(e.to_string()))?;
    let mut tree = parse_children(body)?;
    let mut done = MoovRepairs::default();
    let mut movie = 0u64;
    let movie_ts = m.timescale.max(1);
    for trak in tree.iter_mut().filter(|n| n.kind() == Some(*b"trak")) {
        let Some(id) = track_id(trak) else { return malformed("a track without a tkhd") };
        let Some(t) = m.tracks.iter().find(|t| t.id == id) else { return malformed(format!("track {id} is not in the file")) };
        let keep =
            present.map_or(t.samples.len(), |end| t.samples.iter().position(|s| s.offset + u64::from(s.size) > end).unwrap_or(t.samples.len()));
        let mut media = None;
        if keep < t.samples.len() {
            done.samples_dropped += (t.samples.len() - keep) as u64;
            let mut cut = t.clone();
            cut.samples.truncate(keep);
            // The last kept sample keeps its own duration.
            media = Some(rebuild_stbl(trak, &cut)?);
        }
        let Node::Container { children, .. } = &mut *trak else { continue };
        let samples_media: u64 = t.samples.iter().take(keep).map(|s| u64::from(s.duration)).sum();
        let media = media.unwrap_or(samples_media);
        let shown_media = (u128::from(media) * u128::from(movie_ts) / u128::from(t.timescale.max(1))) as u64;
        let cut = keep < t.samples.len();
        let shown = match find_raw(children, b"edts") {
            Some(e) if cut => clip_edits(e, shown_media).unwrap_or(shown_media),
            Some(e) => {
                let mut copy = e.clone();
                clip_edits(&mut copy, u64::MAX).filter(|d| *d > 0).unwrap_or(shown_media)
            }
            None => shown_media,
        };
        if let Some(b) = find_raw(children, b"tkhd")
            && (cut || get_duration(b) == Some(0))
            && media > 0
        {
            set_duration(b, shown)?;
            done.durations_set += 1;
        }
        let tkhd_now = find_raw(children, b"tkhd").and_then(|b| get_duration(b)).unwrap_or(shown);
        movie = movie.max(tkhd_now);
        if let Some(Node::Container { children, .. }) = trak.child_mut(b"mdia") {
            if let Some(b) = find_raw(children, b"mdhd")
                && (cut || get_duration(b) == Some(0))
                && media > 0
            {
                set_duration(b, media)?;
                done.durations_set += 1;
            }
            if retag_hev1
                && let Some(Node::Container { children, .. }) =
                    children.iter_mut().find(|c| c.kind() == Some(*b"minf")).and_then(|m| m.child_mut(b"stbl"))
                && let Some(stsd) = find_raw(children, b"stsd")
            {
                // stsd: header, version and flags, entry count, then the entries.
                let mut at = 16usize;
                while at + 8 <= stsd.len() {
                    let size = u32::from_be_bytes(stsd[at..at + 4].try_into().unwrap_or_default()) as usize;
                    if size < 8 || at + size > stsd.len() {
                        break;
                    }
                    if &stsd[at + 4..at + 8] == b"hev1" && hev1_self_contained(&stsd[at..at + size]) {
                        stsd[at + 4..at + 8].copy_from_slice(b"hvc1");
                        done.hev1_retagged += 1;
                    }
                    at += size;
                }
            }
        }
    }
    if let Some(b) = find_raw(&mut tree, b"mvhd")
        && (done.samples_dropped > 0 || get_duration(b) == Some(0))
        && movie > 0
    {
        set_duration(b, movie)?;
        done.durations_set += 1;
    }
    let mut wide = false;
    each_offset(&tree, &mut |o| wide |= o > u64::from(u32::MAX));
    Ok((serialize(&tree, wide, &|o| o), done))
}

/// Whether the `moov` body has an `hev1` sample entry that could say `hvc1`, and whether any
/// of `mvhd`, `tkhd` or `mdhd` has a duration of 0 while its track has samples.
pub(crate) fn moov_findings(f: &File, body: &[u8]) -> Result<(bool, bool)> {
    let (_, done) = repair_moov(f, body, None, true)?;
    Ok((done.hev1_retagged > 0, done.durations_set > 0))
}

/// [`copy_edited`] for repairs: losses under the boxes a repair rewrites are allowed.
pub(crate) fn copy_repaired(src: &Path, dst: &Path, opts: Options, edit: Option<MoovEdit<'_>>) -> Result<Report> {
    const REWRITTEN: &[&str] =
        &["/stsd", "/hev1", "/mvhd", "/tkhd", "/mdhd", "/elst", "/stts", "/ctts", "/stss", "/stsz", "/stz2", "/stsc", "/sbgp", "/sdtp"];
    copy_edited(src, dst, opts, edit, &|p| REWRITTEN.iter().any(|r| p.ends_with(r) || p.contains(&format!("{r}/"))))
}
