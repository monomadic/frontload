//! MP4 box parsing, construction and layout.
use crate::tags::{Error, Family, Result, unsupported};
use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
pub(crate) fn malformed<T>(why: impl Into<String>) -> Result<T> {
    Err(Error::Malformed(why.into().into()))
}

// ---- Boxes ----------------------------------------------------------------------------------

/// A box's kind, header length and whole length, from the start of `b`, which has `rest`
/// bytes left in its parent.
pub(crate) fn header(b: &[u8], rest: u64) -> Result<([u8; 4], usize, u64)> {
    if b.len() < 8 {
        return malformed("a box header is cut short");
    }
    let kind = [b[4], b[5], b[6], b[7]];
    let (hl, size) = match u32::from_be_bytes([b[0], b[1], b[2], b[3]]) {
        0 => (8, rest),
        1 => {
            let Some(s) = b.get(8..16) else { return malformed("a 64-bit box header is cut short") };
            (16, u64::from_be_bytes(s.try_into().unwrap_or_default()))
        }
        n => (8, u64::from(n)),
    };
    if size < hl as u64 || size > rest {
        return malformed(format!("the {} box has a bad size", latin1(&kind)));
    }
    Ok((kind, hl, size))
}

pub(crate) fn latin1(k: &[u8]) -> String {
    k.iter().map(|&c| c as char).collect()
}

/// One box. `open` holds its children once something needs to look inside or change them.
#[derive(Clone, Debug)]
pub(crate) struct Bx {
    pub(crate) kind: [u8; 4],
    pub(crate) raw: Vec<u8>,
    pub(crate) hl: usize,
    pub(crate) open: Option<(Vec<u8>, Vec<Bx>)>,
}

impl Bx {
    /// The stored payload; empty for a box made here.
    pub(crate) fn payload(&self) -> &[u8] {
        self.raw.get(self.hl..).unwrap_or_default()
    }

    pub(crate) fn new(kind: &[u8; 4], prefix: Vec<u8>, kids: Vec<Bx>) -> Bx {
        Bx { kind: *kind, raw: Vec::new(), hl: 8, open: Some((prefix, kids)) }
    }

    pub(crate) fn leaf(kind: &[u8; 4], payload: &[u8]) -> Bx {
        let mut raw = Vec::with_capacity(payload.len() + 8);
        put_header(&mut raw, kind, payload.len() as u64);
        raw.extend(payload);
        Bx { kind: *kind, raw, hl: 8, open: None }
    }

    /// Open the box, `prefix` bytes in, and return its children.
    pub(crate) fn kids(&mut self, prefix: usize) -> Result<&mut Vec<Bx>> {
        if self.open.is_none() {
            let p = self.payload();
            let Some(pre) = p.get(..prefix) else { return malformed(format!("the {} box is cut short", latin1(&self.kind))) };
            let kids = parse(&p[prefix..])?;
            self.open = Some((pre.to_vec(), kids));
        }
        match &mut self.open {
            Some((_, kids)) => Ok(kids),
            None => malformed("a box could not be opened"),
        }
    }

    pub(crate) fn bytes(&self) -> Vec<u8> {
        match &self.open {
            None => self.raw.clone(),
            Some((prefix, kids)) => {
                let body: Vec<u8> = prefix.iter().copied().chain(kids.iter().flat_map(Bx::bytes)).collect();
                let mut out = Vec::with_capacity(body.len() + 16);
                put_header(&mut out, &self.kind, body.len() as u64);
                out.extend(body);
                out
            }
        }
    }
}

pub(crate) fn put_header(out: &mut Vec<u8>, kind: &[u8; 4], payload: u64) {
    if payload + 8 <= u64::from(u32::MAX) {
        out.extend(((payload + 8) as u32).to_be_bytes());
        out.extend(kind);
    } else {
        out.extend(1u32.to_be_bytes());
        out.extend(kind);
        out.extend((payload + 16).to_be_bytes());
    }
}

pub(crate) fn parse(body: &[u8]) -> Result<Vec<Bx>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < body.len() {
        // Some writers end a list with a 32-bit zero.
        if body.len() - at < 8 && body[at..].iter().all(|&b| b == 0) {
            out.push(Bx { kind: [0; 4], raw: body[at..].to_vec(), hl: body.len() - at, open: None });
            break;
        }
        let (kind, hl, size) = header(&body[at..], (body.len() - at) as u64)?;
        let end = at + size as usize;
        out.push(Bx { kind, raw: body[at..end].to_vec(), hl, open: None });
        at = end;
    }
    Ok(out)
}

/// The bytes before a `meta` box's children: QuickTime's is a plain box, ISO's a full box.
pub(crate) fn meta_prefix(payload: &[u8]) -> usize {
    if payload.get(4..8) == Some(b"hdlr") { 0 } else { 4 }
}

/// A `meta` box's handler type.
pub(crate) fn handler(meta: &Bx) -> Option<[u8; 4]> {
    let parsed;
    let kids = match &meta.open {
        Some((_, kids)) => kids,
        None => {
            let p = meta.payload();
            parsed = parse(p.get(meta_prefix(p)..)?).ok()?;
            &parsed
        }
    };
    let hdlr = kids.iter().find(|k| &k.kind == b"hdlr")?;
    hdlr.payload().get(8..12)?.try_into().ok()
}

pub(crate) fn track_id(trak: &Bx) -> Option<u64> {
    let kids = parse(trak.payload()).ok()?;
    let tkhd = kids.iter().find(|k| &k.kind == b"tkhd")?;
    let p = tkhd.payload();
    let at = if p.first() == Some(&1) { 20 } else { 12 };
    Some(u64::from(u32::from_be_bytes(p.get(at..at + 4)?.try_into().ok()?)))
}

// ---- Reading --------------------------------------------------------------------------------

pub(crate) struct Top {
    pub(crate) kind: [u8; 4],
    pub(crate) offset: u64,
    pub(crate) size: u64,
}

/// Both ordinary metadata and edits carrying samples must leave usable front padding.
pub(crate) fn fits_front(tops: &[Top], at: usize, region: u64, used: u64) -> bool {
    !tops[..at].iter().any(|t| &t.kind == b"mdat")
        && !tops.iter().any(|t| &t.kind == b"moof")
        && region.saturating_sub(used) >= crate::check::MIN_SPARE_ROOM
}

pub(crate) fn top_level(f: &mut File) -> Result<Vec<Top>> {
    top_level_bounded(f, usize::MAX)
}

pub(crate) fn top_level_bounded(f: &mut File, limit: usize) -> Result<Vec<Top>> {
    let (tops, failure) = prefix(f, limit)?;
    if let Some(e) = failure {
        return Err(e);
    }
    Ok(tops)
}

pub(crate) fn readable_prefix(f: &mut File) -> Result<(Vec<Top>, Option<Error>)> {
    prefix(f, usize::MAX)
}

fn prefix(f: &mut File, limit: usize) -> Result<(Vec<Top>, Option<Error>)> {
    let len = f.metadata()?.len();
    let mut out = Vec::new();
    let mut at = 0u64;
    while at < len {
        if out.len() >= limit {
            return unsupported("too many top-level boxes");
        }
        if len - at < 8 {
            return Ok((out, Some(Error::Malformed(format!("{} stray bytes at the end", len - at).into()))));
        }
        let mut h = vec![0u8; (len - at).min(16) as usize];
        f.seek(SeekFrom::Start(at))?;
        f.read_exact(&mut h)?;
        let (kind, _, size) = match header(&h, len - at) {
            Ok(h) => h,
            Err(e) => return Ok((out, Some(e))),
        };
        out.push(Top { kind, offset: at, size });
        at += size;
    }
    Ok((out, None))
}

pub(crate) fn read_at(f: &mut File, at: u64, len: u64) -> Result<Vec<u8>> {
    let Ok(n) = usize::try_from(len) else { return unsupported("a box too large to hold in memory") };
    let mut buf = vec![0u8; n];
    f.seek(SeekFrom::Start(at))?;
    f.read_exact(&mut buf)?;
    Ok(buf)
}

pub(crate) fn family(f: &mut File, tops: &[Top]) -> Result<Family> {
    match tops.iter().find(|t| &t.kind == b"ftyp") {
        Some(t) if t.size >= 12 => Ok(if read_at(f, t.offset + 8, 4)? == b"qt  " { Family::QuickTime } else { Family::Mp4 }),
        Some(_) => Ok(Family::Mp4),
        None => Ok(Family::QuickTime),
    }
}

// ---- Editing --------------------------------------------------------------------------------

pub(crate) fn full_leaf(kind: &[u8; 4], body: &[u8]) -> Bx {
    let mut p = vec![0u8; 4];
    p.extend(body);
    Bx::leaf(kind, &p)
}

/// The children of the box of `kind` in `kids`, made empty at the end when there is none.
pub(crate) fn child<'a>(kids: &'a mut Vec<Bx>, kind: &[u8; 4], prefix: usize) -> Result<&'a mut Vec<Bx>> {
    let i = match kids.iter().position(|k| &k.kind == kind) {
        Some(i) => i,
        None => {
            kids.push(Bx::new(kind, vec![0; prefix], Vec::new()));
            kids.len() - 1
        }
    };
    kids[i].kids(prefix)
}

/// Replace the items `matches` picks with `new`, in the first one's place, or append `new`
/// when none matches. With `new` as `None`, remove them all.
pub(crate) fn put(items: &mut Vec<Bx>, matches: impl Fn(&Bx) -> bool, new: Option<Bx>) {
    match (items.iter().position(&matches), new) {
        (Some(first), Some(n)) => {
            items[first] = n;
            let mut i = 0;
            items.retain(|b| {
                let keep = i == first || !matches(b);
                i += 1;
                keep
            });
        }
        (None, Some(n)) => items.push(n),
        (_, None) => items.retain(|b| !matches(b)),
    }
}

#[test]
fn opening_children_preserves_unknown_extended_box() {
    let bytes = b"\0\0\0\x01vndr\0\0\0\0\0\0\0\x13abc";
    let mut parent = Bx::new(b"udta", vec![], parse(bytes).unwrap());
    assert_eq!(parent.kids(0).unwrap()[0].bytes(), bytes);
    assert_eq!(&parent.bytes()[8..], bytes);
}
