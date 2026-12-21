//! What a file is and how long it runs, with a Duration of 0 read as unknown.

use frontload_containers::ByteSource;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// The container a file uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    /// Matroska.
    Mkv,
    /// WebM (Matroska with the `webm` DocType).
    WebM,
    /// ISO MP4.
    Mp4,
    /// QuickTime.
    Mov,
}

/// What [`probe`] found.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Info {
    /// The container.
    pub container: Container,
    /// How long the file runs, in nanoseconds, or `None` when unknown. A Duration of 0 is
    /// unknown, never a length.
    pub duration_ns: Option<u64>,
}

impl Info {
    pub(crate) fn from_mkv(mkv: &crate::mkv::MkvFile) -> Self {
        let container = if mkv.is_webm() { Container::WebM } else { Container::Mkv };
        Self { container, duration_ns: mkv.duration_ns().filter(|&d| d > 0) }
    }
    pub(crate) fn from_mp4(mp4: &crate::mp4::Mp4File) -> Self {
        let container = if mp4.is_quicktime { Container::Mov } else { Container::Mp4 };
        let duration_ns = (mp4.duration > 0 && mp4.timescale > 0)
            .then(|| (u128::from(mp4.duration) * 1_000_000_000 / u128::from(mp4.timescale)).min(u128::from(u64::MAX)) as u64);
        Self { container, duration_ns }
    }
}

/// Errors from [`probe`] and [`crate::check`].
#[derive(Debug)]
pub enum Error {
    /// Reading the file failed.
    Io(std::io::Error),
    /// The file is not MKV, WebM, MP4 or MOV.
    Unrecognised,
    /// The Matroska demuxer refused the file.
    Mkv(frontload_containers::matroska::Error),
    /// The MP4 demuxer refused the file.
    Mp4(frontload_containers::isobmff::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Unrecognised => write!(f, "not an MKV, WebM, MP4 or MOV file"),
            Error::Mkv(e) => write!(f, "{e}"),
            Error::Mp4(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Mkv(e) => Some(e),
            Self::Mp4(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

/// Whether the file at `path` starts like Matroska (`true`) or ISO BMFF (`false`).
pub(crate) fn sniff(file: &mut File) -> Result<bool, Error> {
    let mut head = [0u8; 8];
    file.seek(SeekFrom::Start(0))?;
    let n = file.read(&mut head)?;
    if n >= 4 && head[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Ok(true);
    }
    if n == 8 && matches!(&head[4..8], b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip") {
        return Ok(false);
    }
    Err(Error::Unrecognised)
}

/// Read the container and duration of the file at `path`.
pub fn probe(path: &Path) -> Result<Info, Error> {
    probe_source(&File::open(path)?)
}

fn mkv_front(prefix: &[u8]) -> Option<Info> {
    use frontload_containers::matroska::{
        ebml::{Children, float, uint},
        element_ids::{DOC_TYPE, DURATION, INFO, SEGMENT, TIMESTAMP_SCALE},
    };
    let mut top = Children::new(prefix);
    let header = top.next()?;
    let doc = Children::new(header.data).find(|e| e.id == DOC_TYPE)?;
    let container = match doc.data {
        b"webm" => Container::WebM,
        b"matroska" => Container::Mkv,
        _ => return None,
    };
    let segment = top.find(|e| e.id == SEGMENT)?;
    let info = Children::new(segment.data).find(|e| e.id == INFO && !e.truncated)?;
    let mut scale = 1_000_000;
    let mut duration = 0.0;
    for e in Children::new(info.data) {
        match e.id {
            TIMESTAMP_SCALE => scale = uint(e.data)?,
            DURATION => duration = float(e.data),
            _ => {}
        }
    }
    let ns = duration * scale as f64;
    (ns.is_finite() && ns >= 1.0).then(|| Info { container, duration_ns: Some(ns.round() as u64) })
}

// Skip large sample tables by size. A fragment index requires the full demuxer.
fn mp4_front(src: &impl ByteSource, prefix: &[u8]) -> Option<Info> {
    use crate::mp4::boxes::header;
    let (kind, hl, size) = header(prefix, src.len()).ok()?;
    if &kind != b"ftyp" || size < hl as u64 + 4 {
        return None;
    }
    let container = if prefix.get(hl..hl + 4)? == b"qt  " { Container::Mov } else { Container::Mp4 };
    let (kind, hl, len) = header(prefix.get(size as usize..)?, src.len() - size).ok()?;
    if &kind != b"moov" {
        return None;
    }
    let end = size + len;
    let mut at = size + hl as u64;
    let mut duration_ns = None;
    for _ in 0..128 {
        if at == end {
            return Some(Info { container, duration_ns: Some(duration_ns?) });
        }
        let mut buf = [0; 16];
        let n = (end - at).min(16) as usize;
        let h = if let Some(h) = prefix.get(at as usize..).filter(|b| (*b).len() >= n) {
            h
        } else {
            src.read_at(at, &mut buf[..n]).ok()?;
            &buf[..n]
        };
        let (k, hl, s) = header(h, end - at).ok()?;
        if &k == b"mvex" {
            return None;
        }
        if &k == b"mvhd" {
            let body = prefix.get(at as usize + hl..(at + s) as usize)?;
            let (offset, d) = match body.first()? {
                0 => (12, u64::from(u32::from_be_bytes(body.get(16..20)?.try_into().ok()?))),
                1 => (20, u64::from_be_bytes(body.get(24..32)?.try_into().ok()?)),
                _ => return None,
            };
            let ts = u32::from_be_bytes(body.get(offset..offset + 4)?.try_into().ok()?);
            if d == 0 || ts == 0 {
                return None;
            }
            duration_ns = Some((u128::from(d) * 1_000_000_000 / u128::from(ts)).min(u128::from(u64::MAX)) as u64);
        }
        at += s;
    }
    None
}

/// Successful source reads, including repeated reads of the same range.
/// These are logical I/O requests. Filesystem caching can change physical I/O.
#[derive(Clone, Copy, Debug, Default, Eq, PartialEq)]
pub struct ReadStats {
    pub calls: u64,
    pub bytes: u64,
    /// Exclusive end of the highest range read.
    pub end: u64,
}

/// Wrap a byte source to measure a probe or a full demuxer open.
pub struct Measured<S> {
    source: S,
    stats: std::cell::Cell<ReadStats>,
}

impl<S> Measured<S> {
    pub fn new(source: S) -> Self {
        Self { source, stats: Default::default() }
    }
    pub fn stats(&self) -> ReadStats {
        self.stats.get()
    }
}

impl<S: ByteSource> ByteSource for Measured<S> {
    fn len(&self) -> u64 {
        self.source.len()
    }
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
        self.source.read_at(offset, buf)?;
        let old = self.stats.get();
        let n = buf.len() as u64;
        self.stats.set(ReadStats {
            calls: old.calls.saturating_add(1),
            bytes: old.bytes.saturating_add(n),
            end: old.end.max(offset.saturating_add(n)),
        });
        Ok(())
    }
}

/// Probe a random-access source. Unusual layouts and missing durations use the demuxer.
pub fn probe_source(file: &impl ByteSource) -> Result<Info, Error> {
    let mut buf = [0; 4096];
    let prefix = &mut buf[..file.len().min(4096) as usize];
    file.read_at(0, prefix)?;
    if prefix.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        if let Some(info) = mkv_front(prefix) {
            return Ok(info);
        }
        let mkv = frontload_containers::matroska::open(file).map_err(Error::Mkv)?;
        Ok(Info::from_mkv(&mkv))
    } else {
        if !matches!(prefix.get(4..8), Some(b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip")) {
            return Err(Error::Unrecognised);
        }
        if let Some(info) = mp4_front(file, prefix) {
            return Ok(info);
        }
        let mp4 = frontload_containers::isobmff::open(file).map_err(Error::Mp4)?;
        Ok(Info::from_mp4(&mp4))
    }
}
