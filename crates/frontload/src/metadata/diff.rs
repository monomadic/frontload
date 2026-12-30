//! One byte comparison for stored metadata (TAGFORM-MIGRATION.md, M3).
//! A path identifies a slot in a metadata collection. Absolute offsets are
//! for inspection only. Decoding is deliberately deferred until a caller
//! requests an annotation, including for records with no known text form.

use crate::mp4::boxes::{self, Bx};
use crate::tags::{Error, Result};
use fastmkv::{ebml, scan};
use std::collections::BTreeMap;
use std::fs::File;
use std::path::Path;
use std::sync::Arc;

/// An exact stored byte range, including the record's header.
#[derive(Clone, Debug)]
pub struct Span {
    pub offset: u64,
    pub bytes: Arc<[u8]>,
}

#[derive(Clone, Debug)]
enum Encoding {
    Title,
    SimpleTag,
    Item,
    Xmp,
    Opaque,
}

/// A stored record. The context is part of its value: for example, the
/// indexed mdta key or a Matroska Targets element. Spans may be shared.
#[derive(Clone, Debug)]
pub struct Record {
    pub data: Span,
    pub context: Option<Span>,
    /// Ordinal within a SimpleTag or ilst collection, independent of layout.
    pub position: Option<usize>,
    encoding: Encoding,
}

/// Best-effort display data. A missing annotation says nothing about whether
/// the underlying record can be compared.
#[derive(Debug, PartialEq)]
pub struct Annotation {
    pub name: String,
    pub value: Option<String>,
}

impl Record {
    // A full table replacement may also drop unused keys. Compare every
    // unedited entry in order, including namespaces and duplicates.
    pub(super) fn untouched_keys(&self, edits: &[(String, String)]) -> Result<Vec<Arc<[u8]>>> {
        let (kind, hl, _) = boxes::header(&self.data.bytes, self.data.bytes.len() as u64)?;
        let table = Bx { kind, hl, raw: self.data.bytes.to_vec(), open: None };
        Ok(key_entries(&table, 0)?
            .into_iter()
            .filter(|k| &k.bytes[4..8] != b"mdta" || !edits.iter().any(|(key, _)| k.bytes[8..].eq_ignore_ascii_case(key.as_bytes())))
            .map(|k| k.bytes)
            .collect())
    }

    pub(super) fn is_xmp(&self) -> bool {
        matches!(self.encoding, Encoding::Xmp)
    }
    pub(super) fn is_indexed_item(&self) -> bool {
        matches!(self.encoding, Encoding::Item) && self.context.is_some()
    }

    pub(super) fn global_targets(&self) -> bool {
        let data = if matches!(self.encoding, Encoding::Opaque) {
            &self.data
        } else if let Some(t) = &self.context {
            t
        } else {
            return true;
        };
        let Ok(h) = ebml::header(&data.bytes, 0) else {
            return false;
        };
        h.id == ebml::TARGETS
            && ebml::children(&data.bytes[h.width() as usize..], 0).is_ok_and(|kids| {
                kids.iter().all(|c| match c.id {
                    ebml::TARGET_TYPE_VALUE => ebml::read_uint(c.data) == Some(50),
                    ebml::TARGET_TYPE | ebml::CRC32 | ebml::VOID => true,
                    _ => ebml::read_uint(c.data) == Some(0),
                })
            })
    }

    fn same_bytes(&self, other: &Self) -> bool {
        self.position == other.position
            && self.data.bytes == other.data.bytes
            && self.context.as_ref().map(|s| &s.bytes) == other.context.as_ref().map(|s| &s.bytes)
    }

    /// Decode only on demand. Binary, nested and unrecognised data remain
    /// available in full through the original spans.
    pub fn annotation(&self) -> Option<Annotation> {
        let raw = &*self.data.bytes;
        let text = |b: &[u8]| std::str::from_utf8(b).ok().map(str::to_owned);
        match self.encoding {
            Encoding::Opaque => None,
            Encoding::Xmp => Some(Annotation { name: "XMP".into(), value: None }),
            Encoding::Title | Encoding::SimpleTag => {
                let h = ebml::header(raw, self.data.offset).ok()?;
                let payload = raw.get(h.width() as usize..)?;
                if h.id == ebml::TITLE {
                    return Some(Annotation { name: "Info/Title".into(), value: text(payload) });
                }
                let kids = ebml::children(payload, 0).ok()?;
                let get = |id| kids.iter().find(|c| c.id == id).and_then(|c| text(c.data));
                Some(Annotation { name: get(ebml::TAG_NAME)?, value: get(ebml::TAG_STRING) })
            }
            Encoding::Item => {
                let (kind, hl, _) = boxes::header(raw, raw.len() as u64).ok()?;
                let name = match &self.context {
                    Some(key) => text(key.bytes.get(8..)?)?,
                    None => boxes::latin1(&kind),
                };
                let value = boxes::parse(raw.get(hl..)?).ok()?.into_iter().find(|b| &b.kind == b"data").and_then(|data| {
                    let p = data.payload();
                    let ty = u32::from_be_bytes(p.get(..4)?.try_into().ok()?) & 0xffffff;
                    match crate::tags::mp4::decode(ty, p.get(8..)?) {
                        crate::tags::Value::Text(s) => Some(s),
                        crate::tags::Value::Integer(v) => Some(v.to_string()),
                        crate::tags::Value::Float(v) => Some(v.to_string()),
                        _ => None,
                    }
                });
                Some(Annotation { name, value })
            }
        }
    }
}

/// Missing on the left means added. Missing on the right means removed.
#[derive(Debug)]
pub struct Difference {
    pub path: String,
    pub left: Option<Record>,
    pub right: Option<Record>,
}

#[derive(Default, Debug)]
pub struct Diff {
    pub differences: Vec<Difference>,
    /// Reasons a file could only be partially inspected, in argument order.
    pub incomplete: [Option<String>; 2],
}

impl Diff {
    /// Equal only when both reads were complete.
    pub fn identical(&self) -> bool {
        self.differences.is_empty() && self.incomplete.iter().all(Option::is_none)
    }
}

/// Compare stored tags, independent of media packets and physical layout.
/// MP4 and Matroska use distinct paths. No cross-format translation happens.
pub fn diff(left: &Path, right: &Path) -> Result<Diff> {
    let a = Inventory::read(left)?;
    let mut b = Inventory::read(right)?;
    let mut differences = Vec::new();
    for (path, record) in a.records {
        let other = b.records.remove(&path);
        if !other.as_ref().is_some_and(|r| record.same_bytes(r)) {
            differences.push(Difference { path, left: Some(record), right: other });
        }
    }
    differences.extend(b.records.into_iter().map(|(path, r)| Difference { path, left: None, right: Some(r) }));
    Ok(Diff { differences, incomplete: [a.incomplete, b.incomplete] })
}

/// Exact metadata records, keyed by path, scope and occurrence.
#[derive(Debug, Default)]
pub struct Inventory {
    pub records: BTreeMap<String, Record>,
    /// A partial walk cannot establish that an absent record is missing.
    pub incomplete: Option<String>,
}

fn malformed(e: impl Into<crate::Cause>) -> Error {
    Error::Malformed(e.into())
}

impl Inventory {
    pub(super) fn read(path: &Path) -> Result<Self> {
        let mut file = File::open(path)?;
        let mut inv = Self::default();
        if crate::probe::sniff(&mut file).map_err(malformed)? {
            inv.matroska(path, &mut file)?;
        } else {
            inv.movie(&mut file)?;
        }
        Ok(inv)
    }

    fn add(&mut self, path: String, offset: u64, bytes: &[u8], context: Option<Span>, encoding: Encoding) -> Result<()> {
        self.item(path, None, Span { offset, bytes: bytes.into() }, context, encoding)
    }

    // Match by the stored name bytes and occurrence, never by a display
    // string. Retain collection order even when two keys trade places.
    fn item(&mut self, path: String, position: Option<usize>, data: Span, context: Option<Span>, encoding: Encoding) -> Result<()> {
        let record = Record { data, context, encoding, position };
        if self.records.insert(path, record).is_some() {
            return Err(malformed("duplicate metadata item path"));
        }
        Ok(())
    }

    fn matroska(&mut self, path: &Path, file: &mut File) -> Result<()> {
        let elements = match scan::survey(file) {
            Ok(s) => s.elements,
            Err(fastmkv::Error::Refused(reason)) => {
                // Even a broken tail can have a working SeekHead. Never
                // infer the absence of metadata from this partial walk.
                if reason.kind == fastmkv::Kind::UnknownSize
                    && let Some(elements) = crate::repair::streamed_elements(path).map_err(malformed)?
                {
                    elements
                } else {
                    self.incomplete = Some(format!("Matroska survey refused: {reason:?}"));
                    scan::locate(file).map_err(malformed)?.elements
                }
            }
            Err(e) => return Err(malformed(e)),
        };
        let mut counts = BTreeMap::new();
        for e in elements.into_iter().filter(|e| matches!(e.id, ebml::INFO | ebml::TAGS)) {
            let data = bounded_read(file, e.data_offset(), e.size)?;
            let kind = if e.id == ebml::INFO { "Info" } else { "Tags" };
            let parent = next_path("Segment", kind, &mut counts);
            let mut children = BTreeMap::new();
            for (at, c) in ebml_children(&data, e.data_offset())? {
                if e.id == ebml::INFO {
                    if c.id == ebml::TITLE {
                        self.add(next_path(&parent, "Title", &mut children), at, c.whole, None, Encoding::Title)?;
                    }
                } else if c.id == ebml::TAG {
                    let path = next_path(&parent, "Tag", &mut children);
                    self.tag_group(&path, at, c)?;
                } else {
                    self.unknown_element(&parent, at, c, &mut children)?;
                }
            }
        }
        Ok(())
    }

    fn tag_group(&mut self, parent: &str, at: u64, group: ebml::Child<'_>) -> Result<()> {
        let kids = ebml_children(group.data, at + (group.whole.len() - group.data.len()) as u64)?;
        let targets = kids.iter().find(|(_, c)| c.id == ebml::TARGETS).map(|(offset, c)| Span { offset: *offset, bytes: c.whole.into() });
        let mut counts = BTreeMap::new();
        let mut position = 0;
        for (offset, c) in kids {
            if c.id == ebml::SIMPLE_TAG {
                let name = ebml::children(c.data, offset)
                    .ok()
                    .and_then(|fields| fields.into_iter().find(|f| f.id == ebml::TAG_NAME).map(|f| raw_name(f.data)))
                    .unwrap_or_default();
                let path = next_path(parent, &format!("SimpleTag:{name}"), &mut counts);
                self.item(path, Some(position), Span { offset, bytes: c.whole.into() }, targets.clone(), Encoding::SimpleTag)?;
                position += 1;
            } else {
                self.unknown_element(parent, offset, c, &mut counts)?;
            }
        }
        Ok(())
    }

    fn unknown_element(&mut self, parent: &str, at: u64, c: ebml::Child<'_>, counts: &mut Counts) -> Result<()> {
        if !matches!(c.id, ebml::CRC32 | ebml::VOID) {
            let name = if c.id == ebml::TARGETS { "Targets".into() } else { format!("{:x}", c.id) };
            self.add(next_path(parent, &name, counts), at, c.whole, None, Encoding::Opaque)?;
        }
        Ok(())
    }

    fn movie(&mut self, file: &mut File) -> Result<()> {
        let mut counts = BTreeMap::new();
        let (tops, failure) = boxes::readable_prefix(file)?;
        self.incomplete = failure.map(|e| e.to_string());
        if !tops.iter().any(|t| &t.kind == b"moov") {
            return Err(malformed("missing movie box"));
        }
        for t in tops.iter().filter(|t| matches!(&t.kind, b"moov" | b"uuid" | b"meta" | b"udta" | b"XMP_")) {
            let raw = bounded_read(file, t.offset, t.size)?;
            let (_, hl, _) = boxes::header(&raw, t.size)?;
            let b = Bx { kind: t.kind, raw, hl, open: None };
            self.movie_box("", &b, t.offset, &mut counts, false)?;
        }
        Ok(())
    }

    fn movie_box(&mut self, parent: &str, b: &Bx, at: u64, counts: &mut Counts, user: bool) -> Result<()> {
        let kind = &b.kind;
        if matches!(kind, b"free" | b"skip" | b"wide") {
            return Ok(());
        }
        let name =
            if kind == b"trak" { format!("trak#{}", boxes::track_id(b).ok_or_else(|| malformed("missing track identity"))?) } else { raw_name(kind) };
        let path = next_path(parent, &name, counts);
        if kind == b"meta" {
            self.meta(&path, b, at)?;
        } else if matches!(kind, b"moov" | b"trak" | b"udta") && !user {
            let mut children = BTreeMap::new();
            for (offset, child) in boxes_at(b.payload(), at + b.hl as u64)? {
                if kind == b"udta" || matches!(&child.kind, b"meta" | b"udta" | b"uuid" | b"XMP_") || (kind == b"moov" && &child.kind == b"trak") {
                    self.movie_box(&path, &child, offset, &mut children, kind == b"udta")?;
                }
            }
        } else {
            let xmp = kind == b"XMP_" || (kind == b"uuid" && b.payload().starts_with(&crate::tags::mp4::XMP_UUID));
            self.add(path, at, &b.raw, None, if xmp { Encoding::Xmp } else { Encoding::Opaque })?;
        }
        Ok(())
    }

    fn meta(&mut self, path: &str, b: &Bx, at: u64) -> Result<()> {
        let prefix = boxes::meta_prefix(b.payload());
        let start = b.hl + prefix;
        let body = b.raw.get(start..).ok_or_else(|| malformed("short meta"))?;
        let kids = boxes_at(body, at + start as u64)?;
        let mut keys = Vec::new();
        let mut counts = BTreeMap::new();
        if prefix != 0 {
            self.add(format!("{path}/version"), at + b.hl as u64, &b.raw[b.hl..start], None, Encoding::Opaque)?;
        }
        if boxes::handler(b) == Some(*b"mdta") {
            let mut tables = kids.iter().filter(|(_, k)| &k.kind == b"keys");
            if let Some((offset, table)) = tables.next() {
                if tables.next().is_some() {
                    return Err(malformed("ambiguous mdta key tables"));
                }
                keys = key_entries(table, *offset)?;
            }
        }
        for (offset, child) in kids {
            if matches!(&child.kind, b"free" | b"skip") {
                continue;
            }
            let item_path = next_path(path, &raw_name(&child.kind), &mut counts);
            if &child.kind == b"ilst" {
                let mut items = BTreeMap::new();
                for (index, (pos, item)) in boxes_at(child.payload(), offset + child.hl as u64)?.into_iter().enumerate() {
                    let key = u32::from_be_bytes(item.kind).checked_sub(1).and_then(|i| keys.get(i as usize)).cloned();
                    let name = key.as_ref().map_or_else(|| raw_name(&item.kind), |k| raw_name(&k.bytes[4..]));
                    let slot = next_path(&item_path, &name, &mut items);
                    self.item(slot, Some(index), Span { offset: pos, bytes: item.raw.into() }, key, Encoding::Item)?;
                }
            } else {
                // Keep the entire key table too, including unused entries.
                self.add(item_path, offset, &child.raw, None, Encoding::Opaque)?;
            }
        }
        Ok(())
    }
}

// Keep paths printable for arbitrary binary keys. Long names share a prefix
// bucket with distinct occurrence numbers. Equality still uses every byte.
pub(super) fn raw_name(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut name = String::new();
    for &b in bytes.iter().take(128) {
        if b.is_ascii_alphanumeric() || b"._-".contains(&b) {
            name.push(b as char);
        } else {
            let _ = write!(name, "%{b:02X}");
        }
    }
    name
}

type Counts = BTreeMap<String, usize>;

fn next_path(parent: &str, kind: &str, counts: &mut Counts) -> String {
    let count = counts.entry(kind.to_owned()).or_default();
    let path = format!("{parent}/{kind}[{count}]");
    *count += 1;
    path
}

// Bound individual allocations even when a file declares a giant header.
pub(super) fn bounded_read(file: &mut File, at: u64, len: u64) -> Result<Vec<u8>> {
    if len > 128 * 1024 * 1024 {
        return Err(Error::Unsupported("metadata element exceeds 128 MiB".into()));
    }
    boxes::read_at(file, at, len)
}

fn ebml_children(data: &[u8], mut at: u64) -> Result<Vec<(u64, ebml::Child<'_>)>> {
    Ok(ebml::children(data, at)
        .map_err(malformed)?
        .into_iter()
        .map(|child| {
            let pos = at;
            at += child.whole.len() as u64;
            (pos, child)
        })
        .collect())
}

fn boxes_at(data: &[u8], mut at: u64) -> Result<Vec<(u64, Bx)>> {
    Ok(boxes::parse(data)?
        .into_iter()
        .map(|child| {
            let pos = at;
            at += child.raw.len() as u64;
            (pos, child)
        })
        .collect())
}

pub(super) fn key_entries(table: &Bx, at: u64) -> Result<Vec<Span>> {
    let mut entries = Vec::new();
    let start = table.hl + 8;
    let body = table.raw.get(start..).ok_or_else(|| malformed("short keys table"))?;
    let mut offset = at + start as u64;
    let mut rest = body;
    while !rest.is_empty() {
        let len = u32::from_be_bytes(rest.get(..4).ok_or_else(|| malformed("short key size"))?.try_into().map_err(malformed)?) as usize;
        if !(8..=rest.len()).contains(&len) {
            return Err(malformed("invalid mdta key entry size"));
        }
        let (entry, tail) = rest.split_at(len);
        entries.push(Span { offset, bytes: entry.into() });
        offset += len as u64;
        rest = tail;
    }
    if table.raw[start - 4..start] != (entries.len() as u32).to_be_bytes() {
        return Err(malformed("wrong mdta key count"));
    }
    Ok(entries)
}
