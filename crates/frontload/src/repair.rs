//! Repair: [`diagnose`] lists what is wrong with a file and changes nothing; [`repair`] writes
//! a repaired copy to a new file.
//!
//! Every problem has a [`Class`]. A **safe** fix computes the right answer from the file and
//! is always made. A **salvage** fix keeps what is left where data is already gone, and is made
//! only when [`Options::salvage`] asks for it. A **report only** problem has no right answer,
//! so a file with one is not repaired.
//!
//! MKV repair is two passes. The first reads the file as far as it can be read and writes a
//! well-formed one: real sizes for an unknown-size Segment and clusters, only the complete
//! blocks of a cluster cut short or damaged, damaged stretches skipped to the next good
//! cluster, the duration measured when it is missing, and the old index dropped. The second is
//! [`crate::mkv::copy`], which gives that file the policy layout, builds its `Cues` and checks
//! that every packet arrived.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::Path;

use fastmkv::ebml;

/// How a problem is fixed.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Class {
    /// The fix is computed from the file. Always made.
    Safe,
    /// Data is gone; the fix keeps what is left. Made only when asked.
    Salvage,
    /// The right answer cannot be known, so the file is not repaired.
    ReportOnly,
}

/// What is wrong.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Kind {
    /// The Segment's size was never written, as when a recording is stopped by a crash.
    UnknownSegmentSize,
    /// Clusters whose sizes were never written, as live recorders write them.
    UnknownClusterSizes { count: usize },
    /// The duration is missing or 0.
    NoDuration,
    /// No `Cues`, so a player cannot seek without reading the whole file.
    NoCues,
    /// The file ends in the middle of an element: `lost` bytes of it are missing.
    CutShort { at: u64, lost: u64 },
    /// Bytes that are not Matroska elements, skipped to the next good cluster.
    Damaged { at: u64, skipped: u64 },
    /// Blocks of a cluster dropped because the cluster's contents stop parsing.
    DamagedCluster { at: u64 },
    /// A cluster whose CRC-32 does not match its contents: some of its blocks are damaged,
    /// and which ones cannot be told. Its blocks are kept.
    BadChecksum { at: u64 },
    /// Bytes after the Segment's end.
    TrailingData { at: u64, len: u64 },
    /// An element other than a cluster has no size, so where it ends cannot be known.
    UnknownElementSize { id: u32, at: u64 },
    /// The file is too damaged to read: no `Tracks`, or no Segment.
    Unreadable(String),
}

/// One problem and how it is fixed.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Problem {
    pub kind: Kind,
    pub class: Class,
}

impl Problem {
    fn new(kind: Kind) -> Problem {
        let class = match &kind {
            Kind::UnknownSegmentSize | Kind::UnknownClusterSizes { .. } | Kind::NoDuration | Kind::NoCues => Class::Safe,
            Kind::CutShort { .. } | Kind::Damaged { .. } | Kind::DamagedCluster { .. } | Kind::BadChecksum { .. } | Kind::TrailingData { .. } => {
                Class::Salvage
            }
            Kind::UnknownElementSize { .. } | Kind::Unreadable(_) => Class::ReportOnly,
        };
        Problem { kind, class }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct Options {
    /// Also make salvage fixes, which leave out data that is already damaged or gone.
    pub salvage: bool,
}

#[derive(Debug)]
pub enum Error {
    Io(std::io::Error),
    /// The file is not one this version can repair.
    Unsupported(String),
    /// The file has problems [`repair`] was not allowed to fix, or that cannot be fixed.
    NotRepaired(Vec<Problem>),
    /// The repaired copy failed its checks. Nothing was left at `out`.
    Copy(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Unsupported(s) | Error::Copy(s) => f.write_str(s),
            Error::NotRepaired(p) => write!(f, "not repaired: {p:?}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

/// What [`repair`] did.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Repaired {
    /// Every problem the file had; all of them are fixed in the copy.
    pub fixed: Vec<Problem>,
    /// Blocks kept, and blocks found but left out because they were incomplete.
    pub blocks_kept: u64,
    pub blocks_lost: u64,
}

fn is_matroska(path: &Path) -> Result<bool> {
    let mut head = [0u8; 4];
    let n = File::open(path)?.read(&mut head)?;
    Ok(n == 4 && head == [0x1A, 0x45, 0xDF, 0xA3])
}

/// Everything wrong with the file at `path`. Nothing is written.
pub fn diagnose(path: &Path) -> Result<Vec<Problem>> {
    if !is_matroska(path)? {
        return Err(Error::Unsupported("repair handles Matroska files for now".into()));
    }
    Ok(read_mkv(path)?.problems)
}

/// Write a repaired copy of `path` to `out`, which must not exist. Safe fixes are always made,
/// salvage fixes when `opts` allows them. A file with nothing wrong is still copied, in the
/// policy layout.
pub fn repair(path: &Path, out: &Path, opts: Options) -> Result<Repaired> {
    if !is_matroska(path)? {
        return Err(Error::Unsupported("repair handles Matroska files for now".into()));
    }
    let read = read_mkv(path)?;
    let refused: Vec<Problem> =
        read.problems.iter().filter(|p| p.class == Class::ReportOnly || (p.class == Class::Salvage && !opts.salvage)).cloned().collect();
    if !refused.is_empty() {
        return Err(Error::NotRepaired(refused));
    }
    if out.exists() {
        return Err(Error::Unsupported(format!("{} exists", out.display())));
    }
    let name = out.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    let tmp = out.with_file_name(format!(".{name}.frontload-repair"));
    let _ = std::fs::remove_file(&tmp);
    let done = (|| {
        write_mkv(path, &tmp, &read)?;
        crate::mkv::copy::copy(&tmp, out, crate::mkv::copy::Options::default()).map_err(|e| Error::Copy(e.to_string()))
    })();
    let _ = std::fs::remove_file(&tmp);
    done?;
    Ok(Repaired { fixed: read.problems, blocks_kept: read.blocks_kept, blocks_lost: read.blocks_lost })
}

// ---- Reading a damaged Matroska file --------------------------------------------------------

const LEVEL_ONE: [u32; 8] = [ebml::SEEK_HEAD, ebml::INFO, ebml::TRACKS, ebml::CUES, ebml::CHAPTERS, ebml::ATTACHMENTS, ebml::TAGS, ebml::CLUSTER];
const BLOCK_GROUP: u32 = 0xA0;
const ENCRYPTED_BLOCK: u32 = 0xAF;
const CLUSTER_CHILDREN: [u32; 9] = [ebml::TIMESTAMP, 0xA7, 0xAB, ebml::SIMPLE_BLOCK, BLOCK_GROUP, ENCRYPTED_BLOCK, 0x5854, ebml::VOID, ebml::CRC32];
/// The longest element this reads whole, other than a cluster's children one at a time.
const MAX_ELEMENT: u64 = 1 << 30;

/// Where a kept cluster's children are, and whether it is carried as it was.
struct Cluster {
    at: u64,
    /// The cluster exactly as it is in the file, when nothing about it changes.
    whole: Option<(u64, u64)>,
    /// Its children, `(offset, length)`, when it is rebuilt.
    children: Vec<(u64, u64)>,
    checksummed: bool,
}

struct Scan {
    problems: Vec<Problem>,
    /// The EBML header, as it is.
    header: (u64, u64),
    /// Level 1 elements to carry, other than clusters, `(id, offset, length)`.
    elements: Vec<(u32, u64, u64)>,
    clusters: Vec<Cluster>,
    /// The duration to write, in ticks, when the file has none.
    duration: Option<f64>,
    blocks_kept: u64,
    blocks_lost: u64,
}

fn read_upto(f: &mut File, at: u64, len: u64) -> std::io::Result<Vec<u8>> {
    f.seek(SeekFrom::Start(at))?;
    let mut buf = Vec::new();
    f.take(len).read_to_end(&mut buf)?;
    Ok(buf)
}

fn is_block(id: u32) -> bool {
    matches!(id, ebml::SIMPLE_BLOCK | BLOCK_GROUP | ENCRYPTED_BLOCK)
}

/// The next offset at or after `from` where a cluster with a timestamp starts, before `limit`.
fn resync(f: &mut File, from: u64, limit: u64) -> std::io::Result<Option<u64>> {
    const WINDOW: u64 = 1 << 20;
    let needle = [0x1F, 0x43, 0xB6, 0x75];
    let mut at = from;
    while at < limit {
        let buf = read_upto(f, at, WINDOW.min(limit - at) + 3)?;
        for i in 0..buf.len().saturating_sub(3) {
            if buf[i..i + 4] == needle {
                let probe = read_upto(f, at + i as u64, 24)?;
                if let Ok(h) = ebml::header(&probe, 0)
                    && let Ok(c) = ebml::header(&probe[h.width() as usize..], 0)
                    && matches!(c.id, ebml::TIMESTAMP | ebml::CRC32)
                {
                    return Ok(Some(at + i as u64));
                }
            }
        }
        at += WINDOW;
    }
    Ok(None)
}

fn read_mkv(path: &Path) -> Result<Scan> {
    let mut f = File::open(path)?;
    let file_len = f.metadata()?.len();
    let unreadable = |why: &str| -> Result<Scan> {
        Ok(Scan {
            problems: vec![Problem::new(Kind::Unreadable(why.into()))],
            header: (0, 0),
            elements: Vec::new(),
            clusters: Vec::new(),
            duration: None,
            blocks_kept: 0,
            blocks_lost: 0,
        })
    };
    let head = read_upto(&mut f, 0, 64)?;
    let Ok(h) = ebml::header(&head, 0) else { return unreadable("the EBML header does not parse") };
    let Some(size) = h.size else { return unreadable("the EBML header has no size") };
    let seg_at = h.width() + size;
    let seg_head = read_upto(&mut f, seg_at, 12)?;
    let Some(seg) = ebml::header(&seg_head, seg_at).ok().filter(|s| s.id == ebml::SEGMENT) else {
        return unreadable("there is no Segment after the EBML header");
    };
    let mut r = Scan {
        problems: Vec::new(),
        header: (0, seg_at),
        elements: Vec::new(),
        clusters: Vec::new(),
        duration: None,
        blocks_kept: 0,
        blocks_lost: 0,
    };
    let start = seg_at + seg.width();
    let declared_end = seg.size.map(|s| start + s);
    match declared_end {
        None => r.problems.push(Problem::new(Kind::UnknownSegmentSize)),
        Some(end) if end < file_len => r.problems.push(Problem::new(Kind::TrailingData { at: end, len: file_len - end })),
        _ => {}
    }
    let limit = declared_end.unwrap_or(file_len).min(file_len);
    let mut unknown_clusters = 0;
    let mut has_cues = false;
    let mut pos = start;
    while pos < limit {
        let buf = read_upto(&mut f, pos, 12)?;
        // A level 1 element this knows, a Void, or one it does not know with a four-byte ID
        // and a size, which is carried.
        let parsed = ebml::header(&buf, pos).ok().filter(|h| LEVEL_ONE.contains(&h.id) || h.id == ebml::VOID || (h.size.is_some() && h.id_len == 4));
        let Some(h) = parsed else {
            // Not an element: skip to the next good cluster.
            match resync(&mut f, pos + 1, limit)? {
                Some(next) => {
                    r.problems.push(Problem::new(Kind::Damaged { at: pos, skipped: next - pos }));
                    pos = next;
                    continue;
                }
                None => {
                    r.problems.push(Problem::new(Kind::Damaged { at: pos, skipped: limit - pos }));
                    break;
                }
            }
        };
        let data = pos + h.width();
        if h.id != ebml::CLUSTER {
            let Some(size) = h.size else {
                r.problems.push(Problem::new(Kind::UnknownElementSize { id: h.id, at: pos }));
                break;
            };
            let end = data + size;
            if end > limit {
                r.problems.push(Problem::new(Kind::CutShort { at: pos, lost: end - limit }));
                break;
            }
            has_cues |= h.id == ebml::CUES;
            // The old index is rebuilt by the copy; Voids are room the copy lays out afresh.
            if !matches!(h.id, ebml::SEEK_HEAD | ebml::CUES | ebml::VOID) {
                if size > MAX_ELEMENT {
                    return Err(Error::Unsupported(format!("the element at {pos} is {size} bytes")));
                }
                r.elements.push((h.id, pos, end - pos));
            }
            pos = end;
            continue;
        }
        if h.size.is_none() {
            unknown_clusters += 1;
        }
        let (next, cut) = scan_cluster(&mut f, &mut r, pos, h, limit)?;
        pos = next;
        if cut {
            break;
        }
    }
    if unknown_clusters > 0 {
        r.problems.push(Problem::new(Kind::UnknownClusterSizes { count: unknown_clusters }));
    }
    if !r.elements.iter().any(|(id, ..)| *id == ebml::TRACKS) {
        r.problems.push(Problem::new(Kind::Unreadable("no Tracks element could be read".into())));
    }
    if !has_cues {
        r.problems.push(Problem::new(Kind::NoCues));
    }
    // The duration, measured from the blocks when the file has none.
    let info = r.elements.iter().find(|(id, ..)| *id == ebml::INFO).copied();
    let stated = match info {
        Some((_, at, len)) => {
            let bytes = read_upto(&mut f, at, len)?;
            ebml::header(&bytes, at)
                .ok()
                .and_then(|h| ebml::children(&bytes[h.width() as usize..], 0).ok())
                .and_then(|kids| kids.iter().find(|c| c.id == ebml::DURATION).and_then(|c| ebml::read_float(c.data)))
        }
        None => None,
    };
    if !stated.is_some_and(|d| d > 0.0)
        && info.is_some()
        && let Some(seconds) = fastmkv::measure(path).ok().and_then(|t| t.duration)
    {
        r.problems.push(Problem::new(Kind::NoDuration));
        r.duration = Some(seconds);
    }
    r.problems.sort_by_key(|p| match p.class {
        Class::ReportOnly => 0,
        Class::Salvage => 1,
        Class::Safe => 2,
    });
    Ok(r)
}

/// Read the cluster at `pos` into `r`, and say where reading goes on and whether the file
/// ended inside it.
fn scan_cluster(f: &mut File, r: &mut Scan, pos: u64, h: ebml::Header, limit: u64) -> Result<(u64, bool)> {
    let data = pos + h.width();
    // A cluster: its children, one at a time.
    let end = h.size.map_or(u64::MAX, |s| data + s);
    let stop = end.min(limit);
    let mut children = Vec::new();
    let mut at = data;
    let mut checksummed = false;
    let mut broken = false;
    while at < stop {
        let buf = read_upto(f, at, 12)?;
        let Ok(c) = ebml::header(&buf, at) else {
            if at + (buf.len() as u64) >= limit && buf.len() < 12 {
                // The file ends inside a header.
                r.problems.push(Problem::new(Kind::CutShort { at, lost: 0 }));
                at = limit;
            } else {
                broken = true;
            }
            break;
        };
        if h.size.is_none() && (LEVEL_ONE.contains(&c.id) || c.id == ebml::SEGMENT) {
            // An unknown-size cluster ends where the next level 1 element starts.
            break;
        }
        if !CLUSTER_CHILDREN.contains(&c.id) {
            broken = true;
            break;
        }
        let Some(size) = c.size else {
            broken = true;
            break;
        };
        let next = at + c.width() + size;
        if next > stop {
            if next > limit && stop == limit {
                r.problems.push(Problem::new(Kind::CutShort { at, lost: next - limit }));
            } else {
                broken = true;
            }
            if is_block(c.id) {
                r.blocks_lost += 1;
            }
            at = stop;
            break;
        }
        checksummed |= c.id == ebml::CRC32 && children.is_empty();
        if is_block(c.id) {
            r.blocks_kept += 1;
        }
        children.push((at, next - at));
        at = next;
    }
    if broken {
        r.problems.push(Problem::new(Kind::DamagedCluster { at: pos }));
    }
    let cut = end > limit && end != u64::MAX;
    if cut && !r.problems.iter().any(|p| matches!(p.kind, Kind::CutShort { .. })) {
        r.problems.push(Problem::new(Kind::CutShort { at: pos, lost: end - limit }));
    }
    let unchanged = h.size.is_some() && !broken && !cut;
    if checksummed && unchanged && end - data <= MAX_ELEMENT {
        let body = read_upto(f, data, end - data)?;
        let kids = ebml::children(&body, 0).ok();
        let good = kids.as_ref().and_then(|k| k.first()).is_some_and(|crc| {
            let len = crc.whole.len();
            crc.data == fastmkv::crc::crc32(&body[len..]).to_le_bytes()
        });
        if !good {
            r.problems.push(Problem::new(Kind::BadChecksum { at: pos }));
        }
    }
    if !children.is_empty() {
        r.clusters.push(Cluster { at: pos, whole: unchanged.then_some((pos, end - pos)), children, checksummed });
    }
    let next = if broken {
        // Resume at the next good cluster.
        match resync(f, at.max(pos + 1), limit)? {
            Some(next) => {
                if next > at {
                    r.problems.push(Problem::new(Kind::Damaged { at, skipped: next - at }));
                }
                next
            }
            None => {
                if limit > at {
                    r.problems.push(Problem::new(Kind::Damaged { at, skipped: limit - at }));
                }
                limit
            }
        }
    } else if end == u64::MAX {
        at
    } else {
        end
    };
    Ok((next, cut))
}

// ---- Writing the well-formed file -----------------------------------------------------------

/// `Info` with `seconds` written as its duration, and a checksum summed again.
fn info_with_duration(bytes: &[u8], seconds: f64) -> Result<Vec<u8>> {
    let bad = |_| Error::Copy("the Info element does not parse".into());
    let h = ebml::header(bytes, 0).map_err(bad)?;
    let body = &bytes[h.width() as usize..];
    let kids = ebml::children(body, 0).map_err(bad)?;
    let scale = kids.iter().find(|c| c.id == ebml::TIMESTAMP_SCALE).and_then(|c| ebml::read_uint(c.data)).filter(|s| *s > 0).unwrap_or(1_000_000);
    let ticks = seconds * 1e9 / scale as f64;
    let checksummed = kids.first().is_some_and(|c| c.id == ebml::CRC32);
    let mut out: Vec<u8> = Vec::new();
    for c in kids.iter().filter(|c| c.id != ebml::DURATION && c.id != ebml::CRC32) {
        out.extend(c.whole);
    }
    out.extend(ebml::element_min(ebml::DURATION, &ticks.to_be_bytes()));
    Ok(ebml::element_min(ebml::INFO, &with_crc(checksummed, out)))
}

/// `body` with a CRC-32 element in front when `checksummed`.
fn with_crc(checksummed: bool, body: Vec<u8>) -> Vec<u8> {
    if !checksummed {
        return body;
    }
    let mut out = ebml::element_min(ebml::CRC32, &fastmkv::crc::crc32(&body).to_le_bytes());
    out.extend(body);
    out
}

fn write_mkv(path: &Path, tmp: &Path, r: &Scan) -> Result<()> {
    let mut src = File::open(path)?;
    let mut out = std::fs::OpenOptions::new().write(true).create_new(true).open(tmp)?;
    out.write_all(&read_upto(&mut src, r.header.0, r.header.1)?)?;
    let seg_size_at = r.header.1 + 4;
    out.write_all(&ebml::encode_id(ebml::SEGMENT))?;
    out.write_all(&[0x01, 0, 0, 0, 0, 0, 0, 0])?;
    let mut written = 0u64;
    let mut put = |out: &mut File, b: &[u8]| -> Result<()> {
        out.write_all(b)?;
        written += b.len() as u64;
        Ok(())
    };
    for (id, at, len) in &r.elements {
        let bytes = read_upto(&mut src, *at, *len)?;
        match (id, r.duration) {
            (&ebml::INFO, Some(d)) => put(&mut out, &info_with_duration(&bytes, d)?)?,
            _ => put(&mut out, &bytes)?,
        }
    }
    for c in &r.clusters {
        if let Some((at, len)) = c.whole {
            let mut s = read_upto(&mut src, at, len)?;
            if (s.len() as u64) != len {
                return Err(Error::Copy(format!("the cluster at {} could not be read", c.at)));
            }
            put(&mut out, &std::mem::take(&mut s))?;
            continue;
        }
        let mut body = Vec::new();
        for (at, len) in c.children.iter().skip(usize::from(c.checksummed)) {
            body.extend(read_upto(&mut src, *at, *len)?);
        }
        let body = with_crc(c.checksummed, body);
        let mut head = ebml::encode_id(ebml::CLUSTER);
        head.extend(ebml::encode_size(body.len() as u64, 8).ok_or_else(|| Error::Copy("a cluster is too large".into()))?);
        put(&mut out, &head)?;
        put(&mut out, &body)?;
    }
    out.seek(SeekFrom::Start(seg_size_at))?;
    out.write_all(&ebml::encode_size(written, 8).ok_or_else(|| Error::Copy("the file is too large".into()))?)?;
    out.sync_all()?;
    Ok(())
}
