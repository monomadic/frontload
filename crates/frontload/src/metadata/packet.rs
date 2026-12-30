//! File-level XMP placement on a private transaction output. Work from
//! source bytes even if the container writer discarded the entire packet.

use super::{Inventory, Span, xmp};
use crate::Cause;
use crate::mp4::{
    boxes::{self, Bx},
    edit::{self, Mp4Edit},
};
use crate::tags::{Family, mp4::XMP_UUID};
use std::fs::{File, OpenOptions};
use std::io::{Seek, SeekFrom, Write};
use std::path::Path;

pub(super) fn payload(raw: &[u8]) -> Result<&[u8], Cause> {
    let (kind, hl, _) = boxes::header(raw, raw.len() as u64)?;
    match &kind {
        b"uuid" => raw[hl..].strip_prefix(&XMP_UUID).ok_or_else(|| "invalid XMP UUID".into()),
        b"XMP_" => Ok(&raw[hl..]),
        _ => Err("unsupported XMP box".into()),
    }
}

fn packet(path: &Path) -> Result<Option<Span>, Cause> {
    let inventory = Inventory::read(path)?;
    if let Some(reason) = inventory.incomplete {
        return Err(reason.into());
    }
    let mut found = None;
    for (key, r) in inventory.records {
        if r.is_xmp() {
            if found.is_some() || !(key.starts_with("/uuid[") || key == "/moov[0]/udta[0]/XMP_[0]") {
                return Err(format!("ambiguous or unsupported XMP at {key}").into());
            }
            found = Some(r.data);
        }
    }
    Ok(found)
}

pub(super) fn stage(source: &Path, path: &Path, changes: &[(String, Vec<String>)]) -> Result<(), Cause> {
    let mut file = File::open(source)?;
    let tops = boxes::top_level(&mut file)?;
    let old = packet(source)?;
    let original = old.as_ref().map(|s| payload(&s.bytes)).transpose()?;
    let expected = xmp::update(original, changes)?;
    let current = packet(path)?;
    let Some(xml) = expected else {
        if current.is_some() {
            return Err("unexpected new XMP packet".into());
        }
        return Ok(());
    };
    let mov = match &old {
        Some(s) => &s.bytes[4..8] == b"XMP_",
        None => boxes::family(&mut file, &tops)? == Family::QuickTime,
    };
    if let Some(s) = &current {
        if mov != (&s.bytes[4..8] == b"XMP_") {
            return Err("XMP storage changed".into());
        }
        if payload(&s.bytes)? == xml {
            return Ok(());
        }
    }
    if mov {
        edit::place(path, &|body, _, _| {
            let mut kids = boxes::parse(body)?;
            let udta = boxes::child(&mut kids, b"udta", 0)?;
            boxes::put(udta, |b| &b.kind == b"XMP_", Some(Bx::leaf(b"XMP_", &xml)));
            let body: Vec<_> = kids.iter().flat_map(Bx::bytes).collect();
            Ok(Mp4Edit { body: Box::new(move |_| Ok(body.clone())), samples: vec![] })
        })?;
    } else {
        uuid(path, current, &xml)?;
    }
    let actual = packet(path)?.ok_or("missing staged XMP")?;
    if payload(&actual.bytes)? != xml {
        return Err("staged XMP packet differs".into());
    }
    Ok(())
}

// Never shift media offsets. Reuse a trailing packet or turn its old
// allocation into zeroed free space before appending the new packet.
fn uuid(path: &Path, current: Option<Span>, xml: &[u8]) -> Result<(), Cause> {
    let mut file = OpenOptions::new().read(true).write(true).open(path)?;
    let tops = boxes::top_level(&mut file)?;
    let last = tops.last().ok_or("empty movie")?;
    let mut at = file.metadata()?.len();
    if let Some(s) = current {
        if s.offset == last.offset || s.bytes.len() == xml.len() + 24 {
            at = s.offset;
        } else {
            file.seek(SeekFrom::Start(s.offset))?;
            let mut free = Vec::new();
            boxes::put_header(&mut free, b"free", s.bytes.len() as u64 - 8);
            free.resize(s.bytes.len(), 0);
            file.write_all(&free)?;
        }
    }
    if at == file.metadata()?.len() && boxes::read_at(&mut file, last.offset, 4)? == [0; 4] {
        return Err("cannot append XMP after an open-ended box".into());
    }
    let mut header = Vec::new();
    boxes::put_header(&mut header, b"uuid", 16 + xml.len() as u64);
    file.seek(SeekFrom::Start(at))?;
    file.write_all(&header)?;
    file.write_all(&XMP_UUID)?;
    file.write_all(xml)?;
    if at >= last.offset {
        let end = file.stream_position()?;
        file.set_len(end)?;
    }
    Ok(())
}
