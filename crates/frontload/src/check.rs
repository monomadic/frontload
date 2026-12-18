//! Check a file against the container policy, reading only its headers.

use std::fs::File;
use std::path::Path;

use frontload_containers::ByteSource;
use frontload_containers::matroska::ebml::{Children, Size, float, read_id, read_size};
use frontload_containers::matroska::element_ids::{CLUSTER, CUES, DURATION, EBML, INFO, SEEK_HEAD, SEGMENT, TAGS, TRACKS, VOID};

use crate::probe::{Container, Error, sniff};

/// One way a file breaks the policy.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Finding {
    /// MKV: no Cues before the first Cluster.
    CuesNotAtFront,
    /// MKV: no Void (or Tags plus a Void) before the first Cluster, so tags cannot be edited in
    /// place.
    NoFrontVoid,
    /// MKV: Duration is 0, which readers take as unknown.
    DurationZero,
    /// MKV: no Duration.
    NoDuration,
    /// MKV: SeekHead, Info or Tracks missing before the first Cluster.
    HeaderIncomplete,
    /// MP4: `moov` comes after `mdat`.
    MoovNotAtFront,
    /// MP4: no `free` box right after `moov`, so metadata cannot grow in place.
    NoFreeAfterMoov,
    /// MP4: the file is fragmented (`mvex` in `moov`, or `moof` boxes).
    Fragmented,
    /// MP4: `mvhd` states a duration of 0.
    MovieDurationZero,
    /// Fewer than [`MIN_SPARE_ROOM`] bytes of spare room at the front (MKV: Void before the first
    /// Cluster; MP4: the `free` box after `moov`), so a tag edit is likely not to fit.
    LittleRoom {
        /// Bytes of spare room found.
        bytes: u64,
    },
    /// The file ends before its last element or box does: it was cut short.
    Truncated,
    /// MKV: the Segment has an unknown size, as a live recording leaves it.
    UnknownSize,
    /// A safe write in place was interrupted and its journal is still beside the file. Run
    /// [`crate::inplace::recover`] before reading the file.
    PendingJournal,
    /// The structure could not be read far enough to tell.
    Unreadable(String),
}

/// Least spare room at the front that counts as room for tag edits.
pub const MIN_SPARE_ROOM: u64 = 4096;

/// What [`check`] found.
#[derive(Clone, Debug)]
pub struct Report {
    /// The container.
    pub container: Container,
    /// Every way the file breaks the policy; empty when it follows it.
    pub findings: Vec<Finding>,
}

impl Report {
    /// True when the file follows the policy.
    pub fn ok(&self) -> bool {
        self.findings.is_empty()
    }
}

/// Check the file at `path` against the policy.
pub fn check(path: &Path) -> Result<Report, Error> {
    let mut file = File::open(path)?;
    let mut report = if sniff(&mut file)? { check_mkv(&file)? } else { check_mp4(&file)? };
    if crate::inplace::journal_path(path).exists() {
        report.findings.push(Finding::PendingJournal);
    }
    Ok(report)
}

fn read(src: &File, at: u64, len: u64) -> Result<Vec<u8>, Error> {
    let len = len.min(src.len().saturating_sub(at));
    let mut buf = vec![0u8; usize::try_from(len).map_err(|_| Error::Unrecognised)?];
    src.read_at(at, &mut buf)?;
    Ok(buf)
}

/// Element header at `at`: (id, data start, data size if known).
fn header(src: &File, at: u64) -> Result<Option<(u32, u64, Option<u64>)>, Error> {
    let h = read(src, at, 12)?;
    let Some((id, il)) = read_id(&h) else { return Ok(None) };
    let Some((size, sl)) = h.get(il..).and_then(read_size) else { return Ok(None) };
    let size = match size {
        Size::Known(n) => Some(n),
        Size::Unknown => None,
    };
    Ok(Some((id, at + (il + sl) as u64, size)))
}

fn check_mkv(src: &File) -> Result<Report, Error> {
    let mut findings = Vec::new();
    let unreadable = |what: &str| Report { container: Container::Mkv, findings: vec![Finding::Unreadable(what.into())] };
    let Some((EBML, data, Some(size))) = header(src, 0)? else { return Ok(unreadable("EBML header")) };
    let doc = read(src, data, size)?;
    let webm = Children::new(&doc).any(|e| e.id == frontload_containers::matroska::element_ids::DOC_TYPE && e.data == b"webm");
    let container = if webm { Container::WebM } else { Container::Mkv };
    let Some((SEGMENT, seg_data, seg_size)) = header(src, data + size)? else { return Ok(unreadable("Segment")) };
    match seg_size {
        None => findings.push(Finding::UnknownSize),
        Some(s) if seg_data.saturating_add(s) > src.len() => findings.push(Finding::Truncated),
        Some(_) => {}
    }
    let seg_end = seg_size.map_or(src.len(), |s| seg_data.saturating_add(s).min(src.len()));
    let mut room = 0u64;
    let (mut seen_seek, mut seen_info, mut seen_tracks, mut seen_cues, mut seen_void) = (false, false, false, false, false);
    let mut duration = None;
    let mut at = seg_data;
    while at < seg_end {
        let Some((id, d, s)) = header(src, at)? else { break };
        if id == CLUSTER {
            break;
        }
        let Some(s) = s else { break };
        match id {
            SEEK_HEAD => seen_seek = true,
            INFO => {
                seen_info = true;
                let info = read(src, d, s)?;
                duration = Children::new(&info).find(|e| e.id == DURATION).map(|e| float(e.data));
            }
            TRACKS => seen_tracks = true,
            CUES => seen_cues = true,
            // A Void after Tracks is the room for tags; Tags written into it count too.
            VOID | TAGS if seen_tracks => {
                seen_void = true;
                if id == VOID {
                    room = room.saturating_add(d - at + s);
                }
            }
            _ => {}
        }
        at = d + s;
    }
    if !(seen_seek && seen_info && seen_tracks) {
        findings.push(Finding::HeaderIncomplete);
    }
    if !seen_cues {
        findings.push(Finding::CuesNotAtFront);
    }
    if !seen_void {
        findings.push(Finding::NoFrontVoid);
    } else if room < MIN_SPARE_ROOM {
        findings.push(Finding::LittleRoom { bytes: room });
    }
    match duration {
        None => findings.push(Finding::NoDuration),
        Some(d) if d <= 0.0 || !d.is_finite() => findings.push(Finding::DurationZero),
        Some(_) => {}
    }
    Ok(Report { container, findings })
}

fn check_mp4(src: &File) -> Result<Report, Error> {
    let mut findings = Vec::new();
    let len = src.len();
    let mut boxes: Vec<([u8; 4], u64, u64)> = Vec::new(); // (type, start, size)
    let mut at = 0u64;
    let mut quicktime = false;
    while at + 8 <= len {
        let h = read(src, at, 16)?;
        let mut size = u64::from(u32::from_be_bytes([h[0], h[1], h[2], h[3]]));
        let kind = [h[4], h[5], h[6], h[7]];
        if size == 1 && h.len() >= 16 {
            size = u64::from_be_bytes([h[8], h[9], h[10], h[11], h[12], h[13], h[14], h[15]]);
        } else if size == 0 {
            size = len - at;
        }
        if size < 8 {
            findings.push(Finding::Unreadable(format!("box at {at}")));
            break;
        }
        if size > len - at {
            findings.push(Finding::Truncated);
        }
        if &kind == b"ftyp" {
            quicktime = read(src, at + 8, 4)? == b"qt  ";
        }
        boxes.push((kind, at, size));
        at = at.saturating_add(size);
    }
    let container = if quicktime { Container::Mov } else { Container::Mp4 };
    let pos = |k: &[u8; 4]| boxes.iter().position(|b| &b.0 == k);
    let (moov, mdat) = (pos(b"moov"), pos(b"mdat"));
    match (moov, mdat) {
        (None, _) => findings.push(Finding::Unreadable("no moov".into())),
        (Some(m), Some(d)) if m > d => findings.push(Finding::MoovNotAtFront),
        _ => {}
    }
    if let Some(m) = moov {
        match boxes.get(m + 1) {
            Some((k, _, size)) if k == b"free" || k == b"skip" => {
                if *size < MIN_SPARE_ROOM {
                    findings.push(Finding::LittleRoom { bytes: *size });
                }
            }
            _ => findings.push(Finding::NoFreeAfterMoov),
        }
        let (_, start, size) = boxes[m];
        let body = read(src, start + 8, size.saturating_sub(8))?;
        let mut i = 0usize;
        while i + 8 <= body.len() {
            let s = u32::from_be_bytes([body[i], body[i + 1], body[i + 2], body[i + 3]]) as usize;
            let k = &body[i + 4..i + 8];
            if k == b"mvex" {
                findings.push(Finding::Fragmented);
            }
            if k == b"mvhd" && i + 32 <= body.len() {
                let v1 = body[i + 8] == 1;
                let d = if v1 && i + 40 <= body.len() {
                    u64::from_be_bytes(body[i + 32..i + 40].try_into().unwrap_or_default())
                } else {
                    u64::from(u32::from_be_bytes(body[i + 24..i + 28].try_into().unwrap_or_default()))
                };
                if d == 0 {
                    findings.push(Finding::MovieDurationZero);
                }
            }
            if s < 8 {
                break;
            }
            i += s;
        }
    }
    if pos(b"moof").is_some() && !findings.contains(&Finding::Fragmented) {
        findings.push(Finding::Fragmented);
    }
    Ok(Report { container, findings })
}
