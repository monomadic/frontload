//! Raw movie restoration (M15). An ilst index is meaningful only with its
//! own handler and key table. Move the complete meta box, never individual
//! values. File XMP and QuickTime text boxes are independent groups.

use super::{Restoration, diff, movie, packet, transaction::Transaction};
use crate::mp4::{
    boxes::{self, Bx},
    edit::trak_handler,
};
use crate::{
    Cause, edit,
    tags::{self, Family},
};
use std::{
    collections::{BTreeMap, BTreeSet},
    fs::File,
    path::Path,
};

struct Group {
    track: Option<u64>,
    udta: bool,
    atom: Bx,
}

struct Movie {
    family: Family,
    fragmented: bool,
    uuids: usize,
    tracks: BTreeMap<u64, Option<[u8; 4]>>,
    groups: BTreeMap<String, Group>,
}

impl Movie {
    fn read(path: &Path) -> Result<Self, Cause> {
        let mut file = File::open(path)?;
        let tops = boxes::top_level(&mut file)?;
        let mut out = Self {
            family: boxes::family(&mut file, &tops)?,
            fragmented: tops.iter().any(|t| &t.kind == b"moof"),
            uuids: 0,
            tracks: BTreeMap::new(),
            groups: BTreeMap::new(),
        };
        if tops.iter().filter(|t| &t.kind == b"moov").count() != 1 {
            return Err("restoration requires exactly one moov box".into());
        }
        for t in tops.iter().filter(|t| matches!(&t.kind, b"moov" | b"uuid")) {
            let raw = diff::bounded_read(&mut file, t.offset, t.size)?;
            let (_, hl, _) = boxes::header(&raw, t.size)?;
            if &t.kind == b"moov" {
                out.collect("/moov[0]", &raw[hl..], None, false)?;
            } else {
                if raw[hl..].starts_with(&tags::mp4::XMP_UUID) {
                    let atom = Bx { kind: t.kind, raw, hl, open: None };
                    out.groups.insert(format!("/uuid[{}]", out.uuids), Group { track: None, udta: false, atom });
                }
                out.uuids += 1;
            }
        }
        Ok(out)
    }

    fn collect(&mut self, parent: &str, body: &[u8], track: Option<u64>, udta: bool) -> Result<(), Cause> {
        let mut seen = BTreeSet::new();
        for atom in boxes::parse(body)? {
            match &atom.kind {
                b"trak" if track.is_none() && !udta => {
                    let id = boxes::track_id(&atom).filter(|id| *id != 0).ok_or("missing track ID")?;
                    if self.tracks.insert(id, trak_handler(&atom)).is_some() {
                        return Err("duplicate track ID".into());
                    }
                    self.collect(&format!("{parent}/trak#{id}[0]"), atom.payload(), Some(id), false)?;
                    continue;
                }
                b"udta" if !udta => {}
                b"meta" => {}
                b"XMP_" if udta && track.is_none() => {}
                [0xa9, ..] if udta => {}
                _ => continue,
            }
            let path = format!("{parent}/{}[0]", diff::raw_name(&atom.kind));
            if !seen.insert(atom.kind) {
                return Err(format!("ambiguous movie group at {path}").into());
            }
            if &atom.kind == b"udta" {
                self.collect(&path, atom.payload(), track, true)?;
            } else {
                self.groups.insert(path, Group { track, udta, atom });
            }
        }
        Ok(())
    }
}

// A diff path alone cannot detect unused keys, names longer than the
// printable path limit, or two iTunes freeform items with different names.
#[derive(Ord, PartialOrd, Eq, PartialEq)]
enum Identity {
    Key(std::sync::Arc<[u8]>),
    Indexed(std::sync::Arc<[u8]>),
    Item([u8; 4]),
    Freeform(Vec<u8>, Vec<u8>),
}

fn identities(meta: &Bx) -> Result<Vec<Identity>, Cause> {
    let p = meta.payload();
    let kids = boxes::parse(p.get(boxes::meta_prefix(p)..).ok_or("short meta")?)?;
    let mut seen = BTreeSet::new();
    for k in &kids {
        if matches!(&k.kind, b"free" | b"skip") {
            continue;
        }
        if !matches!(&k.kind, b"hdlr" | b"keys" | b"ilst") || !seen.insert(k.kind) {
            return Err(format!("unsupported or repeated meta child {}", diff::raw_name(&k.kind)).into());
        }
    }
    let table = kids.iter().find(|k| &k.kind == b"keys");
    let keys = match (boxes::handler(meta).as_ref(), table) {
        (Some(b"mdta"), Some(k)) => Some(diff::key_entries(k, 0)?),
        (Some(b"mdir"), None) => None,
        _ => return Err("unsupported movie metadata handler or key table".into()),
    };
    let mut ids: Vec<_> = keys.iter().flatten().map(|k| Identity::Key(k.bytes.clone())).collect();
    if let Some(ilst) = kids.iter().find(|k| &k.kind == b"ilst") {
        for item in boxes::parse(ilst.payload())? {
            ids.push(if let Some(keys) = &keys {
                let key = u32::from_be_bytes(item.kind).checked_sub(1).and_then(|i| keys.get(i as usize)).ok_or("invalid mdta index")?;
                Identity::Indexed(key.bytes.clone())
            } else if &item.kind == b"----" {
                let parts = boxes::parse(item.payload())?;
                let part = |kind: &[u8; 4]| -> Result<Vec<u8>, Cause> {
                    let mut found = parts.iter().filter(|p| &p.kind == kind);
                    let bytes = found.next().ok_or("missing freeform identity")?.payload();
                    if found.next().is_some() {
                        return Err("ambiguous freeform identity".into());
                    }
                    Ok(bytes.to_vec())
                };
                Identity::Freeform(part(b"mean")?, part(b"name")?)
            } else {
                Identity::Item(item.kind)
            });
        }
    }
    Ok(ids)
}

fn check_meta(src: &Bx, dst: Option<&Bx>) -> Result<(), Cause> {
    let mut counts = BTreeMap::new();
    for id in identities(src)? {
        *counts.entry(id).or_insert(0usize) += 1;
    }
    if let Some(dst) = dst {
        if boxes::handler(src) != boxes::handler(dst) {
            return Err("different meta handlers".into());
        }
        for id in identities(dst)? {
            let n = counts.get_mut(&id).filter(|n| **n > 0).ok_or("would discard a destination metadata key or item")?;
            *n -= 1;
        }
    }
    Ok(())
}

fn group(path: &str) -> &str {
    match path.find("/meta[0]/") {
        Some(at) => &path[..at + "/meta[0]".len()],
        None => path,
    }
}

fn apply(body: &[u8], groups: &[&Group]) -> tags::Result<Vec<u8>> {
    let mut kids = boxes::parse(body)?;
    for g in groups {
        let scope = if let Some(id) = g.track {
            let Some(trak) = kids.iter_mut().find(|k| &k.kind == b"trak" && boxes::track_id(k) == Some(id)) else {
                return boxes::malformed("missing destination track");
            };
            trak.kids(0)?
        } else {
            &mut kids
        };
        let holder = if g.udta { boxes::child(scope, b"udta", 0)? } else { scope };
        boxes::put(holder, |b| b.kind == g.atom.kind, Some(g.atom.clone()));
    }
    Ok(kids.iter().flat_map(Bx::bytes).collect())
}

/// Restore complete meta boxes, QuickTime copyright-prefixed user data
/// and file XMP. Use parent paths such as /moov[0]/udta[0]/meta[0].
/// Empty selection requests every differing source group.
pub fn restore_movie(source: &Path, target: &Path, groups: &[String]) -> Result<Restoration, Cause> {
    edit::require_clean(source)?;
    let original = edit::identity(source)?;
    if original[..2] == edit::identity(target)?[..2] {
        return Err("restoration requires a separate destination".into());
    }
    let check_source = || -> Result<(), Cause> {
        edit::require_clean(source)?;
        if edit::identity(source)? != original {
            return Err("source changed during restoration".into());
        }
        Ok(())
    };
    let tx = Transaction::begin(target)?;
    let src = Movie::read(source)?;
    let dst = Movie::read(target)?;
    if dst.fragmented {
        return Err("cannot restore into a fragmented movie".into());
    }
    if src.family != dst.family {
        return Err("restoration requires the same movie family".into());
    }
    let before = diff(source, target)?;
    if before.incomplete.iter().any(Option::is_some) {
        return Err("cannot restore from an incomplete movie comparison".into());
    }
    let differing: BTreeSet<_> = before.differences.iter().filter(|d| d.left.is_some()).map(|d| group(&d.path)).collect();
    let wanted = if groups.is_empty() { differing.clone() } else { groups.iter().map(String::as_str).collect() };
    let selected = |path: &str| wanted.contains(group(path));
    if let Some(d) = before.differences.iter().find(|d| selected(&d.path) && d.left.is_none()) {
        return Err(format!("would discard destination record {}", d.path).into());
    }
    let mut edits = Vec::new();
    let mut uuid = None;
    for &path in &wanted {
        let g = src.groups.get(path).ok_or_else(|| format!("unknown or unsupported source group {path}"))?;
        let atom = &g.atom;
        if atom.raw.starts_with(&[0; 4]) {
            return Err(format!("cannot relocate open-ended group {path}").into());
        }
        if let Some(id) = g.track {
            let handler = src.tracks[&id].ok_or("missing source track handler")?;
            if dst.tracks.get(&id) != Some(&Some(handler)) {
                return Err(format!("missing or incompatible destination track {id}").into());
            }
        }
        let current = dst.groups.get(path);
        match &atom.kind {
            b"meta" => check_meta(atom, current.map(|c| &c.atom)).map_err(|e| format!("{path}: {e}"))?,
            b"uuid" | b"XMP_" => {
                packet::packet(source)?.ok_or("missing source packet")?;
                let present = packet::packet(target)?.is_some();
                if current.is_none() && (present || (&atom.kind == b"uuid" && path != format!("/uuid[{}]", dst.uuids))) {
                    return Err("XMP packet storage or occurrence differs".into());
                }
            }
            _ => {}
        }
        if differing.contains(path) {
            if &atom.kind == b"uuid" {
                uuid = Some(&atom.raw);
            } else {
                edits.push(g);
            }
        }
    }
    check_source()?;
    if edits.is_empty() && uuid.is_none() {
        return Ok(Restoration { changed: false, remaining: before });
    }
    drop(dst);
    let output = tx.output();
    reflink_copy::reflink_or_copy(target, output)?;
    if !edits.is_empty() {
        movie::replace_moov(output, &|body, _| apply(body, &edits))?;
    }
    if let Some(raw) = uuid {
        packet::uuid(output, packet::packet(output)?, raw)?;
    }

    // The byte comparison includes every item but not the meta wrapper.
    // Check that too, including extended headers, padding and child order.
    let staged = Movie::read(output)?;
    for &path in wanted.intersection(&differing) {
        if !staged.groups.get(path).is_some_and(|g| g.atom.raw == src.groups[path].atom.raw) {
            return Err(format!("staged group differs at {path}").into());
        }
    }
    drop(staged);
    let remaining = diff(source, output)?;
    let changes = diff(target, output)?;
    if remaining.incomplete.iter().chain(&changes.incomplete).any(Option::is_some) {
        return Err("incomplete staged movie comparison".into());
    }
    if let Some(d) = remaining.differences.iter().find(|d| selected(&d.path)) {
        return Err(format!("failed to restore {}", d.path).into());
    }
    if let Some(d) = changes.differences.iter().find(|d| !selected(&d.path)) {
        return Err(format!("unexpected change at {}", d.path).into());
    }
    // The packet verifier uses fourcc paths without occurrences or track IDs.
    // The raw comparisons above already checked those finer distinctions.
    let allowed: Vec<_> = edits
        .iter()
        .map(|g| {
            let root = if g.track.is_some() { "moov/trak" } else { "moov" };
            let parent = if g.udta { "/udta" } else { "" };
            format!("{root}{parent}/{}", boxes::latin1(&g.atom.kind))
        })
        .collect();
    tx.finish(check_source, &|p| {
        (uuid.is_some() && p == "uuid:be7acfcb97a942e89c71999491e3afac")
            || allowed.iter().any(|a| p == a || (a.ends_with("/meta") && p.strip_prefix(a).is_some_and(|tail| tail.starts_with('/'))))
    })?;
    Ok(Restoration { changed: true, remaining })
}
