//! Tags in MP4 and MOV: reading every system, and editing `mdta`, `ilst` and `udta` text.
//!
//! Edits rewrite the `moov`. When the new `moov` fits in its old place plus the `free` box
//! after it, it is written there in place and the media does not move. Otherwise the file is
//! copied with the edited `moov` in front, checked, and renamed over the original.

use crate::mp4::boxes::{
    Bx, child, family, fits_front, full_leaf, handler, header, latin1, malformed, meta_prefix, parse, put, put_header, read_at, top_level, track_id,
};
use std::fs::File;
use std::path::Path;

use super::{Change, Error, Family, ImageFormat, Result, Scope, System, Tag, Tags, Value, Written, unsupported};
use crate::inplace::{self, Patch};
use crate::mp4::copy as mp4_copy;

pub(crate) const XMP_UUID: [u8; 16] = [0xBE, 0x7A, 0xCF, 0xCB, 0x97, 0xA9, 0x42, 0xE8, 0x9C, 0x71, 0x99, 0x94, 0x91, 0xE3, 0xAF, 0xAC];
/// `und`, packed as ISO 639-2 in a QuickTime language field.
const UND: u16 = 0x55C4;

/// A key's bytes in a four-character code, or `None` if it is not four Latin-1 characters.
fn fourcc(key: &str) -> Option<[u8; 4]> {
    let b: Vec<u8> = key.chars().map(|c| u8::try_from(u32::from(c)).ok()).collect::<Option<_>>()?;
    b.try_into().ok()
}

pub(super) fn read(path: &Path) -> Result<Tags> {
    Ok(read_movie(path, false)?.0)
}

/// File-wide observations collected during the same box walk. Duplicate
/// tables stay readable, but an editor cannot guess which one to change.
#[derive(Default)]
pub(crate) struct MovieInfo {
    pub special: bool,
    pub ambiguous: bool,
}

pub(crate) fn read_movie(path: &Path, snapshot: bool) -> Result<(Tags, MovieInfo)> {
    let mut info = MovieInfo::default();
    let mut f = File::open(path)?;
    let tops = top_level(&mut f)?;
    let movies = tops.iter().filter(|t| &t.kind == b"moov").count();
    info.ambiguous = movies > 1;
    if snapshot && movies == 0 {
        return malformed("missing movie box");
    }
    let family = family(&mut f, &tops)?;
    let mut tags = Vec::new();
    for t in &tops {
        if snapshot && matches!(&t.kind, b"moov" | b"uuid") && t.size > 128 * 1024 * 1024 {
            return unsupported("metadata element exceeds 128 MiB");
        }
        match &t.kind {
            b"moov" => {
                let raw = read_at(&mut f, t.offset, t.size)?;
                let (_, hl, _) = header(&raw, t.size)?;
                read_moov(&raw[hl..], &mut tags, &mut info)?;
            }
            b"XMP_" | b"udta" if snapshot => info.ambiguous = true,
            b"uuid" if t.size >= 24 => {
                let (_, hl, _) = header(&read_at(&mut f, t.offset, 16)?, t.size)?;
                if t.size < hl as u64 + 16 || read_at(&mut f, t.offset + hl as u64, 16)? != XMP_UUID {
                    continue;
                }
                let raw = read_at(&mut f, t.offset, t.size)?;
                let packet = String::from_utf8_lossy(&raw[hl + 16..]).into_owned();
                tags.push(tag(System::Xmp, Scope::File, "XMP", Value::Text(packet), None, raw));
            }
            _ => {}
        }
    }
    Ok((Tags { family, tags }, info))
}

fn tag(system: System, scope: Scope, key: &str, value: Value, language: Option<String>, raw: Vec<u8>) -> Tag {
    Tag { system, scope, key: key.to_string(), value, language, nested: Vec::new(), raw }
}

fn read_moov(body: &[u8], out: &mut Vec<Tag>, info: &mut MovieInfo) -> Result<()> {
    for b in parse(body)? {
        match &b.kind {
            b"mvhd" => {
                // ffprobe contributes a nonzero movie creation time to format_tags.
                let p = b.payload();
                let end = if p.first() == Some(&1) { 12 } else { 8 };
                info.special |= p.get(4..end).is_none_or(|t| t.iter().any(|b| *b != 0));
            }
            _ if misplaced_packet(&b) => info.ambiguous = true,
            b"udta" => read_udta(b.payload(), Scope::File, out, info)?,
            b"meta" => read_meta(&b, Scope::File, out, info)?,
            b"trak" => {
                let scope = Scope::Track(track_id(&b).unwrap_or(0));
                for k in parse(b.payload())? {
                    match &k.kind {
                        b"udta" => {
                            read_udta(k.payload(), scope, out, info)?;
                        }
                        b"meta" => read_meta(&k, scope, out, info)?,
                        _ if misplaced_packet(&k) => info.ambiguous = true,
                        _ => {}
                    }
                }
            }
            _ => {}
        }
    }
    Ok(())
}

// Only a top-level Adobe UUID or moov/udta/XMP_ has a file-wide writer.
fn misplaced_packet(b: &Bx) -> bool {
    &b.kind == b"XMP_" || (&b.kind == b"uuid" && b.payload().starts_with(&XMP_UUID))
}

fn read_udta(p: &[u8], scope: Scope, out: &mut Vec<Tag>, info: &mut MovieInfo) -> Result<()> {
    for b in parse(p)? {
        if &b.kind == b"meta" {
            read_meta(&b, scope, out, info)?;
        } else if &b.kind == b"XMP_" {
            let packet = String::from_utf8_lossy(b.payload()).into_owned();
            out.push(tag(System::Xmp, scope, "XMP_", Value::Text(packet), None, b.raw.clone()));
        } else if misplaced_packet(&b) {
            info.ambiguous = true;
        } else if b.kind[0] == 0xA9 {
            let key = latin1(&b.kind);
            match udta_texts(b.payload()) {
                Some(texts) => {
                    for (lang, text) in texts {
                        out.push(tag(System::Udta, scope, &key, Value::Text(text), language(lang), b.raw.clone()));
                    }
                }
                None => out.push(tag(System::Udta, scope, &key, Value::Binary(b.payload().to_vec()), None, b.raw.clone())),
            }
        } else if !matches!(&b.kind, b"free" | b"skip") {
            info.special |= scope == Scope::File;
        }
    }
    Ok(())
}

/// A QuickTime text item: one or more of (length, language, text).
fn udta_texts(p: &[u8]) -> Option<Vec<(u16, String)>> {
    let mut out = Vec::new();
    let mut at = 0usize;
    while at < p.len() {
        let n = u16::from_be_bytes(p.get(at..at + 2)?.try_into().ok()?) as usize;
        let lang = u16::from_be_bytes(p.get(at + 2..at + 4)?.try_into().ok()?);
        let text = p.get(at + 4..at + 4 + n)?;
        out.push((lang, String::from_utf8(text.to_vec()).ok()?));
        at += 4 + n;
    }
    (!out.is_empty()).then_some(out)
}

/// A QuickTime language field: ISO 639-2 packed in 15 bits, or an old Macintosh code.
fn language(code: u16) -> Option<String> {
    match code {
        0x7FFF => None,
        0 => Some("eng".into()),
        c if c < 0x400 => Some(format!("mac:{c}")),
        c => Some([(c >> 10) & 31, (c >> 5) & 31, c & 31].iter().map(|&x| char::from(x as u8 + 0x60)).collect()),
    }
}

fn read_meta(meta: &Bx, scope: Scope, out: &mut Vec<Tag>, info: &mut MovieInfo) -> Result<()> {
    let p = meta.payload();
    let kids = parse(p.get(meta_prefix(p)..).unwrap_or_default())?;
    if scope == Scope::File {
        for kind in [b"hdlr", b"keys", b"ilst"] {
            info.ambiguous |= kids.iter().filter(|k| &k.kind == kind).nth(1).is_some();
        }
    }
    match &handler(meta).unwrap_or_default() {
        b"mdir" => {
            if let Some(ilst) = kids.iter().find(|k| &k.kind == b"ilst") {
                read_ilst(ilst.payload(), None, scope, out)?;
            }
        }
        b"mdta" => {
            let keys = kids.iter().find(|k| &k.kind == b"keys").map(|k| mdta_keys(k.payload())).transpose()?.unwrap_or_default();
            if scope == Scope::File {
                let mut seen = std::collections::HashSet::new();
                info.ambiguous |= keys.iter().any(|key| !seen.insert(key));
            }
            if let Some(ilst) = kids.iter().find(|k| &k.kind == b"ilst") {
                read_ilst(ilst.payload(), Some(&keys), scope, out)?;
            }
        }
        b"ID32" => {
            for k in kids.iter().filter(|k| &k.kind == b"ID32") {
                let p = k.payload();
                let lang = p.get(4..6).map(|l| u16::from_be_bytes([l[0], l[1]]));
                let data = p.get(6..).unwrap_or_default().to_vec();
                out.push(tag(System::Id3, scope, "ID32", Value::Binary(data), lang.and_then(language), k.raw.clone()));
            }
        }
        _ => {}
    }
    Ok(())
}

/// The names in an `mdta` `keys` box, in order: item `n` names key `n - 1`.
fn mdta_keys(p: &[u8]) -> Result<Vec<(u32, String)>> {
    let short = || Error::Malformed("the keys box is cut short".into());
    let n = u32::from_be_bytes(p.get(4..8).ok_or_else(short)?.try_into().map_err(|_| short())?);
    let mut out = Vec::new();
    let mut at = 8usize;
    for _ in 0..n {
        let size = u32::from_be_bytes(p.get(at..at + 4).ok_or_else(short)?.try_into().map_err(|_| short())?) as usize;
        let ns = u32::from_be_bytes(p.get(at + 4..at + 8).ok_or_else(short)?.try_into().map_err(|_| short())?);
        let name = p.get(at + 8..at + size.max(8)).ok_or_else(short)?;
        out.push((ns, String::from_utf8_lossy(name).into_owned()));
        at += size.max(8);
    }
    Ok(out)
}

/// An `ilst` item's key: its `mdta` key name, `----:mean:name`, or its four characters.
fn item_key(item: &Bx, keys: Option<&[(u32, String)]>) -> Option<String> {
    if let Some(keys) = keys {
        let i = u32::from_be_bytes(item.kind) as usize;
        return i.checked_sub(1).and_then(|i| keys.get(i)).map(|k| k.1.clone());
    }
    if &item.kind == b"----" {
        let whole = item.bytes();
        let (_, hl, _) = header(&whole, whole.len() as u64).ok()?;
        let kids = parse(&whole[hl..]).ok()?;
        let text =
            |k: &[u8; 4]| kids.iter().find(|b| &b.kind == k).map(|b| String::from_utf8_lossy(b.payload().get(4..).unwrap_or_default()).into_owned());
        return Some(format!("----:{}:{}", text(b"mean")?, text(b"name")?));
    }
    Some(latin1(&item.kind))
}

fn read_ilst(p: &[u8], keys: Option<&[(u32, String)]>, scope: Scope, out: &mut Vec<Tag>) -> Result<()> {
    let system = if keys.is_some() { System::Mdta } else { System::Ilst };
    for item in parse(p)? {
        let Some(key) = item_key(&item, keys) else { continue };
        for d in parse(item.payload())?.iter().filter(|b| &b.kind == b"data") {
            let p = d.payload();
            if p.len() < 8 {
                continue;
            }
            let ty = u32::from_be_bytes([p[0], p[1], p[2], p[3]]) & 0xFF_FFFF;
            out.push(tag(system, scope, &key, decode(ty, &p[8..]), None, item.raw.clone()));
        }
    }
    Ok(())
}

/// A `data` box's value, by its well-known type.
pub(crate) fn decode(ty: u32, v: &[u8]) -> Value {
    let int = |signed: bool| -> Option<i64> {
        if v.is_empty() || v.len() > 8 {
            return None;
        }
        let mut x: u64 = 0;
        for &b in v {
            x = x << 8 | u64::from(b);
        }
        if signed {
            let shift = 64 - 8 * v.len() as u32;
            Some(((x << shift) as i64) >> shift)
        } else {
            i64::try_from(x).ok()
        }
    };
    let found = match ty {
        1 | 4 => String::from_utf8(v.to_vec()).ok().map(Value::Text),
        2 | 5 => {
            let (pairs, rest) = v.as_chunks::<2>();
            let units: Vec<u16> = pairs.iter().map(|c| u16::from_be_bytes(*c)).collect();
            rest.is_empty().then(|| String::from_utf16(&units).ok().map(Value::Text)).flatten()
        }
        13 => Some(Value::Image { format: ImageFormat::Jpeg, data: v.to_vec() }),
        14 => Some(Value::Image { format: ImageFormat::Png, data: v.to_vec() }),
        27 => Some(Value::Image { format: ImageFormat::Bmp, data: v.to_vec() }),
        21 | 65 | 66 | 67 | 74 => int(true).map(Value::Integer),
        22 | 75 | 76 | 77 | 78 => int(false).map(Value::Integer),
        23 => v.try_into().ok().map(|b: [u8; 4]| Value::Float(f64::from(f32::from_be_bytes(b)))),
        24 => v.try_into().ok().map(|b: [u8; 8]| Value::Float(f64::from_be_bytes(b))),
        _ => None,
    };
    found.unwrap_or_else(|| Value::Binary(v.to_vec()))
}

/// A `data` box for `value`.
fn data_box(value: &Value) -> Bx {
    let (ty, bytes): (u32, Vec<u8>) = match value {
        Value::Text(s) => (1, s.as_bytes().to_vec()),
        Value::Integer(i) => {
            let b = i.to_be_bytes();
            let n = if i8::try_from(*i).is_ok() {
                1
            } else if i16::try_from(*i).is_ok() {
                2
            } else if i32::try_from(*i).is_ok() {
                4
            } else {
                8
            };
            (21, b[8 - n..].to_vec())
        }
        Value::Float(x) => (24, x.to_be_bytes().to_vec()),
        Value::Image { format: ImageFormat::Jpeg, data } => (13, data.clone()),
        Value::Image { format: ImageFormat::Png, data } => (14, data.clone()),
        Value::Image { format: ImageFormat::Bmp, data } => (27, data.clone()),
        Value::Binary(b) => (0, b.clone()),
    };
    let mut p = ty.to_be_bytes().to_vec();
    p.extend([0; 4]);
    p.extend(bytes);
    Bx::leaf(b"data", &p)
}

/// A `hdlr` for a metadata handler.
fn hdlr(handler: &[u8; 4]) -> Bx {
    let mut b = 0u32.to_be_bytes().to_vec();
    b.extend(handler);
    b.extend(if handler == b"mdir" { *b"appl" } else { [0; 4] });
    b.extend([0; 8]);
    b.push(0);
    full_leaf(b"hdlr", &b)
}

/// The children of the `meta` in `kids` with this handler, made when there is none.
fn meta_with<'a>(kids: &'a mut Vec<Bx>, handler_kind: &[u8; 4], full: bool) -> Result<&'a mut Vec<Bx>> {
    let i = match kids.iter().position(|k| &k.kind == b"meta" && handler(k).as_ref() == Some(handler_kind)) {
        Some(i) => i,
        None => {
            let mut inner = vec![hdlr(handler_kind)];
            if handler_kind == b"mdta" {
                inner.push(full_leaf(b"keys", &0u32.to_be_bytes()));
            }
            inner.push(Bx::new(b"ilst", Vec::new(), Vec::new()));
            kids.push(Bx::new(b"meta", if full { vec![0; 4] } else { Vec::new() }, inner));
            kids.len() - 1
        }
    };
    // A box made here is open already, and its prefix is set.
    let prefix = if kids[i].open.is_some() { 0 } else { meta_prefix(kids[i].payload()) };
    kids[i].kids(prefix)
}

pub(crate) fn edit_moov(body: &[u8], changes: &[Change], family: Family) -> Result<Vec<u8>> {
    let mut moov = parse(body)?;
    for c in changes {
        let (system, scope, key, value) = match c {
            Change::Set { system, scope, key, value } => (*system, *scope, key.as_str(), Some(value)),
            Change::Remove { system, scope, key } => (*system, *scope, key.as_str(), None),
        };
        let kids: &mut Vec<Bx> = match scope {
            Scope::File => &mut moov,
            Scope::Track(id) => {
                let Some(trak) = moov.iter_mut().find(|b| &b.kind == b"trak" && track_id(b) == Some(id)) else {
                    return unsupported(format!("there is no track {id}"));
                };
                trak.kids(0)?
            }
            Scope::Other => return unsupported("MP4 tags belong to the file or a track"),
        };
        match system {
            System::Udta => edit_udta(child(kids, b"udta", 0)?, key, value)?,
            System::Ilst => {
                let meta = meta_with(child(kids, b"udta", 0)?, b"mdir", true)?;
                let ilst = child(meta, b"ilst", 0)?;
                let new = value.map(|v| ilst_item(key, v)).transpose()?;
                put(ilst, |b| item_key(b, None).as_deref() == Some(key), new);
            }
            System::Mdta => {
                // Apple puts this meta in the moov or trak, ffmpeg in their udta. Use the one
                // that is there; make one in the moov or trak when there is none.
                let is_mdta = |b: &Bx| &b.kind == b"meta" && handler(b).as_ref() == Some(b"mdta");
                let in_udta = !kids.iter().any(is_mdta)
                    && kids.iter_mut().find(|b| &b.kind == b"udta").map(|u| u.kids(0).map(|k| k.iter().any(is_mdta))).transpose()?.unwrap_or(false);
                let holder = if in_udta { child(kids, b"udta", 0)? } else { kids };
                edit_mdta(meta_with(holder, b"mdta", family == Family::Mp4)?, key, value)?
            }
            System::Xmp | System::Id3 => return unsupported(format!("{system:?} tags are read only, for now")),
            System::Matroska => return unsupported("an MP4 file has no Matroska tags"),
        }
    }
    Ok(moov.iter().flat_map(Bx::bytes).collect())
}

fn ilst_item(key: &str, value: &Value) -> Result<Bx> {
    if let Some(rest) = key.strip_prefix("----:") {
        let Some((mean, name)) = rest.split_once(':') else { return unsupported(format!("{key:?} is not ----:mean:name")) };
        let kids = vec![full_leaf(b"mean", mean.as_bytes()), full_leaf(b"name", name.as_bytes()), data_box(value)];
        return Ok(Bx::new(b"----", Vec::new(), kids));
    }
    let Some(kind) = fourcc(key) else { return unsupported(format!("{key:?} is not four characters, as an ilst key must be")) };
    Ok(Bx::new(&kind, Vec::new(), vec![data_box(value)]))
}

fn edit_udta(udta: &mut Vec<Bx>, key: &str, value: Option<&Value>) -> Result<()> {
    let Some(kind) = fourcc(key) else { return unsupported(format!("{key:?} is not four characters, as a udta key must be")) };
    let new = match value {
        None => None,
        Some(Value::Text(t)) => {
            // A replaced item keeps its language.
            let lang =
                udta.iter().find(|b| b.kind == kind).and_then(|b| b.payload().get(2..4).map(|l| u16::from_be_bytes([l[0], l[1]]))).unwrap_or(UND);
            let Ok(n) = u16::try_from(t.len()) else { return unsupported("udta text is limited to 65535 bytes") };
            let mut p = n.to_be_bytes().to_vec();
            p.extend(lang.to_be_bytes());
            p.extend(t.as_bytes());
            Some(Bx::leaf(&kind, &p))
        }
        Some(Value::Binary(b)) => Some(Bx::leaf(&kind, b)),
        Some(_) => return unsupported("udta items hold text or raw bytes"),
    };
    put(udta, |b| b.kind == kind, new);
    Ok(())
}

fn edit_mdta(meta: &mut Vec<Bx>, key: &str, value: Option<&Value>) -> Result<()> {
    let keys_at = meta.iter().position(|b| &b.kind == b"keys");
    let mut keys = match keys_at {
        Some(i) => mdta_keys(meta[i].payload())?,
        None => Vec::new(),
    };
    let found = keys.iter().position(|(ns, k)| ns.to_be_bytes() == *b"mdta" && k == key);
    let index = |i: usize| u32::try_from(i + 1).unwrap_or(u32::MAX).to_be_bytes();
    let ilst = child(meta, b"ilst", 0)?;
    match (found, value) {
        (Some(i), Some(v)) => {
            let item = Bx::new(&index(i), Vec::new(), vec![data_box(v)]);
            put(ilst, |b| b.kind == index(i), Some(item));
        }
        (None, Some(v)) => {
            keys.push((u32::from_be_bytes(*b"mdta"), key.to_string()));
            ilst.push(Bx::new(&index(keys.len() - 1), Vec::new(), vec![data_box(v)]));
        }
        (Some(i), None) => {
            put(ilst, |b| b.kind == index(i), None);
            // Later keys move down one, and their items with them.
            keys.remove(i);
            for b in ilst.iter_mut() {
                let n = u32::from_be_bytes(b.kind) as usize;
                if n > i + 1 {
                    b.kind = index(n - 2);
                    if b.open.is_none() {
                        b.raw[4..8].copy_from_slice(&b.kind);
                    }
                }
            }
        }
        (None, None) => return Ok(()),
    }
    let mut body = (keys.len() as u32).to_be_bytes().to_vec();
    for (ns, k) in &keys {
        body.extend(((k.len() + 8) as u32).to_be_bytes());
        body.extend(ns.to_be_bytes());
        body.extend(k.as_bytes());
    }
    let new_keys = full_leaf(b"keys", &body);
    match meta.iter().position(|b| &b.kind == b"keys") {
        Some(i) => meta[i] = new_keys,
        None => {
            let after_hdlr = meta.iter().position(|b| &b.kind == b"hdlr").map_or(0, |i| i + 1);
            meta.insert(after_hdlr, new_keys);
        }
    }
    Ok(())
}

// ---- Writing --------------------------------------------------------------------------------

/// Whether a box path is one a tag edit may change.
fn tag_path(p: &str) -> bool {
    ["moov/udta", "moov/meta", "moov/trak/udta", "moov/trak/meta"].iter().any(|k| p == *k || p.starts_with(&format!("{k}/")))
}

pub(super) fn write(path: &Path, changes: &[Change]) -> Result<Written> {
    let mut f = File::open(path)?;
    let tops = top_level(&mut f)?;
    let family = family(&mut f, &tops)?;
    let mut moovs = tops.iter().enumerate().filter(|(_, t)| &t.kind == b"moov");
    let Some((at, moov)) = moovs.next() else { return malformed("no moov") };
    if moovs.next().is_some() {
        return malformed("two moov boxes");
    }
    let raw = read_at(&mut f, moov.offset, moov.size)?;
    let (_, hl, _) = header(&raw, moov.size)?;
    let body = edit_moov(&raw[hl..], changes, family)?;
    if body == raw[hl..] {
        return Ok(Written::Unchanged);
    }
    let mut new = Vec::with_capacity(body.len() + 16);
    put_header(&mut new, b"moov", body.len() as u64);
    new.extend(&body);

    // The moov's old place and the padding right after it.
    let region: u64 = moov.size + tops[at + 1..].iter().take_while(|t| matches!(&t.kind, b"free" | b"skip")).map(|t| t.size).sum::<u64>();
    let n = new.len() as u64;
    if fits_front(&tops, at, region, n) {
        if n < region {
            put_header(&mut new, b"free", region - n - 8);
        }
        let old = read_at(&mut f, moov.offset, new.len() as u64)?;
        drop(f);
        let method = inplace::write_container(path, &[Patch::expecting(moov.offset, old, new)]).map_err(Error::InPlace)?;
        return Ok(Written::InPlace(method));
    }
    drop(f);
    let edit = |b: &[u8]| edit_moov(b, changes, family).map_err(|e| mp4_copy::Error::Refused(e.into()));
    super::replace_with_copy(path, |tmp| {
        mp4_copy::copy_edited(path, tmp, mp4_copy::Options::default(), Some(&edit), &tag_path).map(|_| ()).map_err(crate::Cause::from)
    })?;
    Ok(Written::Copied)
}
