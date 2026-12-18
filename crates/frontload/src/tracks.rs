//! Track-level edits that never touch the media: language, name, default and forced flags,
//! removing tracks and putting them in another order. They work on any kind of track, and are
//! what [`crate::subtitles`] uses for subtitle tracks.
//!
//! Tracks are named by their place in the file, counting from 0, as
//! [`crate::subtitles::Track::index`] gives it. All the changes in one [`Changes`] are made in
//! one write, and their indices all refer to the file as it was before it.

use std::path::Path;

use crate::mp4::boxes::Bx;
pub use crate::tags::{Error, Result, Written};

/// Changes to one track. `None` leaves a field as it is.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Edit {
    /// An ISO 639-2 code such as `eng`. In Matroska a BCP 47 tag such as `pt-BR` works too.
    pub language: Option<String>,
    /// `Some(None)` removes the name.
    pub name: Option<Option<String>>,
    /// Chosen when the viewer has not picked a track. In MP4 this is the track's enabled flag.
    pub default: Option<bool>,
    /// Shown even when subtitles are off. Matroska only: MP4 has no such flag on a track.
    pub forced: Option<bool>,
}

/// Everything to change, made in one write.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Changes {
    pub edits: Vec<(usize, Edit)>,
    /// The tracks to keep, in their new order. A track left out is removed. `None` keeps every
    /// track where it is.
    pub order: Option<Vec<usize>>,
}

/// Make `changes` to the file at `path`: in place when the headers have room, else through a
/// checked copy renamed over it.
///
/// Removing a track from an MP4 leaves its samples in the `mdat` with nothing pointing at them;
/// ordinary copies retain those bytes. Do not use this for redaction. Removing one from a Matroska file is refused for now, because its
/// blocks would stay in the clusters; reordering Matroska tracks only reorders their entries.
pub fn change(path: &Path, changes: &Changes) -> Result<Written> {
    crate::inplace::recover(path).map_err(Error::InPlace)?;
    validate_changes(changes)?;
    if is_matroska(path)? { change_mkv(path, changes) } else { change_mp4(path, changes) }
}

pub(crate) fn validate_changes(changes: &Changes) -> Result<()> {
    if let Some(order) = &changes.order {
        if order.is_empty() {
            return Err(Error::Unsupported("at least one track must remain".into()));
        }
        let mut seen = order.clone();
        seen.sort_unstable();
        seen.dedup();
        if seen.len() != order.len() {
            return Err(Error::Unsupported("a track is listed twice in the new order".into()));
        }
    }
    for (_, e) in &changes.edits {
        if let Some(Some(n)) = &e.name
            && n.contains('\0')
        {
            return Err(Error::Unsupported("a track name cannot hold a NUL".into()));
        }
    }
    Ok(())
}
fn is_matroska(path: &Path) -> Result<bool> {
    use std::io::Read;
    let mut head = [0u8; 4];
    let n = std::fs::File::open(path)?.read(&mut head)?;
    Ok(n == 4 && head == [0x1A, 0x45, 0xDF, 0xA3])
}

fn iso639(l: &str) -> Option<[u8; 3]> {
    let b: [u8; 3] = l.as_bytes().try_into().ok()?;
    b.iter().all(u8::is_ascii_lowercase).then_some(b)
}

// ---- Matroska -------------------------------------------------------------------------------

const FLAG_DEFAULT: u32 = 0x88;
const FLAG_FORCED: u32 = 0x55AA;
const LANGUAGE: u32 = 0x22_B59C;
const LANGUAGE_BCP47: u32 = 0x22_B59D;
const NAME: u32 = 0x53_6E;

/// A `TrackEntry` with `edit` made to it.
fn edit_entry(whole: &[u8], edit: &Edit) -> std::result::Result<Vec<u8>, crate::Cause> {
    use fastmkv::ebml;
    let outer = ebml::children(whole, 0).map_err(crate::Cause::from)?;
    let [entry] = outer.as_slice() else { return Err("a track entry is malformed".into()) };
    let kids = ebml::children(entry.data, 0).map_err(crate::Cause::from)?;
    let mut fields: Vec<(u32, Vec<u8>)> = kids.iter().map(|c| (c.id, c.whole.to_vec())).collect();
    let mut set = |id: u32, value: Option<&[u8]>| {
        let at = fields.iter().position(|(i, _)| *i == id);
        fields.retain(|(i, _)| *i != id);
        if let Some(v) = value {
            let new = (id, ebml::element_min(id, v));
            match at {
                Some(a) => fields.insert(a.min(fields.len()), new),
                None => fields.push(new),
            }
        }
    };
    if let Some(l) = &edit.language {
        match iso639(l) {
            Some(code) => {
                set(LANGUAGE, Some(&code));
                set(LANGUAGE_BCP47, None);
            }
            None => {
                set(LANGUAGE, Some(b"und"));
                set(LANGUAGE_BCP47, Some(l.as_bytes()));
            }
        }
    }
    if let Some(n) = &edit.name {
        set(NAME, n.as_deref().map(str::as_bytes));
    }
    if let Some(d) = edit.default {
        set(FLAG_DEFAULT, Some(&[u8::from(d)]));
    }
    if let Some(f) = edit.forced {
        set(FLAG_FORCED, Some(&[u8::from(f)]));
    }
    let body: Vec<u8> = fields.into_iter().flat_map(|(_, b)| b).collect();
    let width = ebml::header(whole, 0).map(|h| h.size_len).unwrap_or(8);
    Ok(ebml::element(ebml::TRACK_ENTRY, width, &body).unwrap_or_else(|| ebml::element_min(ebml::TRACK_ENTRY, &body)))
}

pub(crate) fn stage(mkv: &mut fastmkv::Mkv, changes: &Changes) -> std::result::Result<(), crate::Cause> {
    let mut failed = None;
    mkv.edit_track_entries(|entries| {
        for (i, e) in &changes.edits {
            match entries.get(*i).map(|w| edit_entry(w, e)) {
                Some(Ok(new)) => entries[*i] = new,
                Some(Err(err)) => failed = Some(err),
                None => failed = Some(format!("there is no track {i}").into()),
            }
        }
        if let Some(order) = &changes.order {
            *entries = order.iter().map(|i| entries[*i].clone()).collect();
        }
    })
    .map_err(crate::Cause::from)?;
    failed.map_or(Ok(()), Err)
}

fn change_mkv(path: &Path, changes: &Changes) -> Result<Written> {
    let refused = |e: crate::Cause| Error::Unsupported(e);
    let mut mkv = fastmkv::open(path).map_err(|e| refused(e.into()))?;
    let count = mkv.survey.elements.iter().any(|e| e.id == fastmkv::ebml::TRACKS);
    if !count {
        return Err(Error::Malformed("the file has no Tracks element".into()));
    }
    if let Some(order) = &changes.order {
        let tracks = crate::mkv::open(std::fs::File::open(path)?).map_err(|e| Error::Malformed(e.into()))?.tracks.len();
        if let Some(i) = order.iter().find(|i| **i >= tracks) {
            return Err(Error::Unsupported(format!("there is no track {i}").into()));
        }
        if order.len() != tracks {
            return Err(Error::Unsupported("removing a track from a Matroska file is not written yet: its blocks would stay in the clusters".into()));
        }
    }
    stage(&mut mkv, changes).map_err(refused)?;
    match crate::mkv::plan_and_write(&mkv) {
        Ok(None) => Ok(Written::Unchanged),
        Ok(Some(m)) => Ok(Written::InPlace(m)),
        Err(crate::mkv::Planned::NeedsCopy) => {
            crate::tags::replace_with_copy(path, |tmp| {
                // The copy is written with the staged track entries.
                mkv.reseat(tmp, fastmkv::Padding::default()).map_err(crate::Cause::from)?;
                // Every track's packets, in the new order.
                let (Ok(old), Ok(new)) = (crate::verify::packets(path), crate::verify::packets(tmp)) else {
                    return Err("the copy's packets could not be read".into());
                };
                let order: Vec<usize> = changes.order.clone().unwrap_or_else(|| (0..old.len()).collect());
                let want: Vec<String> = order.iter().filter_map(|i| old.get(*i)).map(|t| format!("{:?}", t.packets)).collect();
                let got: Vec<String> = new.iter().map(|t| format!("{:?}", t.packets)).collect();
                if want == got { Ok(()) } else { Err("the copy's packets differ from the file's".into()) }
            })?;
            Ok(Written::Copied)
        }
        Err(crate::mkv::Planned::InPlace(e)) => Err(Error::InPlace(e)),
        Err(crate::mkv::Planned::Refused(e)) => Err(Error::Unsupported(e.into())),
    }
}

// ---- MP4 and QuickTime ----------------------------------------------------------------------

/// `trak` with `edit` made to it.
fn edit_trak(trak: &mut Bx, edit: &Edit) -> Result<()> {
    use crate::mp4::boxes::{child, put};
    if edit.forced.is_some() {
        return Err(Error::Unsupported("an MP4 track has no forced flag".into()));
    }
    let kids = trak.kids(0)?;
    if let Some(d) = edit.default {
        let Some(tkhd) = kids.iter_mut().find(|b| &b.kind == b"tkhd") else { return Err(Error::Malformed("a track has no tkhd".into())) };
        let at = tkhd.hl + 3;
        let Some(flags) = tkhd.raw.get_mut(at) else { return Err(Error::Malformed("a tkhd is cut short".into())) };
        *flags = if d { *flags | 1 } else { *flags & !1 };
    }
    if let Some(l) = &edit.language {
        let Some(code) = iso639(l) else { return Err(Error::Unsupported(format!("{l:?} is not an ISO 639-2 code, which is all MP4 holds").into())) };
        let packed = code.iter().fold(0u16, |acc, c| acc << 5 | u16::from(c - 0x60));
        let mdia = child(kids, b"mdia", 0)?;
        let Some(mdhd) = mdia.iter_mut().find(|b| &b.kind == b"mdhd") else { return Err(Error::Malformed("a track has no mdhd".into())) };
        let at = mdhd.hl + if mdhd.payload().first() == Some(&1) { 32 } else { 20 };
        let Some(slot) = mdhd.raw.get_mut(at..at + 2) else { return Err(Error::Malformed("an mdhd is cut short".into())) };
        slot.copy_from_slice(&packed.to_be_bytes());
        // An extended language box would contradict the new code.
        put(mdia, |b| &b.kind == b"elng", None);
    }
    if let Some(n) = &edit.name {
        let has_udta = kids.iter().any(|b| &b.kind == b"udta");
        if has_udta || n.is_some() {
            let udta = child(kids, b"udta", 0)?;
            put(udta, |b| &b.kind == b"name", n.as_deref().map(|n| Bx::leaf(b"name", n.as_bytes())));
        }
    }
    Ok(())
}

fn change_mp4(path: &Path, changes: &Changes) -> Result<Written> {
    crate::mp4::edit::place(path, &|body, _, _| plan_mp4(body, changes))
}

pub(crate) fn plan_mp4(body: &[u8], changes: &Changes) -> Result<crate::mp4::edit::Mp4Edit> {
    let mut moov = crate::mp4::boxes::parse(body)?;
    let slots: Vec<usize> = moov.iter().enumerate().filter(|(_, b)| &b.kind == b"trak").map(|(i, _)| i).collect();
    for (i, e) in &changes.edits {
        let Some(at) = slots.get(*i) else { return Err(Error::Unsupported(format!("there is no track {i}").into())) };
        edit_trak(&mut moov[*at], e)?;
    }
    if let Some(order) = &changes.order {
        if let Some(i) = order.iter().find(|i| **i >= slots.len()) {
            return Err(Error::Unsupported(format!("there is no track {i}").into()));
        }
        let traks: Vec<Bx> = slots.iter().map(|at| moov[*at].clone()).collect();
        let gone: Vec<u32> = (0..traks.len())
            .filter(|i| !order.contains(i))
            .filter_map(|i| crate::mp4::boxes::track_id(&traks[i]).and_then(|id| u32::try_from(id).ok()))
            .collect();
        let mut kept: Vec<Bx> = order.iter().map(|i| traks[*i].clone()).collect();
        for t in &mut kept {
            drop_references(t, &gone)?;
        }
        // The kept tracks take the first slots, in their new order.
        let first = slots.first().copied().unwrap_or(moov.len());
        moov.retain(|b| &b.kind != b"trak");
        let first = first.min(moov.len());
        moov.splice(first..first, kept);
    }
    let out: Vec<u8> = moov.iter().flat_map(Bx::bytes).collect();
    Ok(crate::mp4::edit::Mp4Edit { body: Box::new(move |_| Ok(out.clone())), samples: Vec::new() })
}

/// Take the removed tracks' IDs out of a track's `tref` entries, dropping entries and a `tref`
/// left empty.
fn drop_references(trak: &mut Bx, gone: &[u32]) -> Result<()> {
    if gone.is_empty() || !trak.clone().kids(0)?.iter().any(|b| &b.kind == b"tref") {
        return Ok(());
    }
    let kids = trak.kids(0)?;
    let tref = crate::mp4::boxes::child(kids, b"tref", 0)?;
    let mut kept = Vec::new();
    for r in tref.iter() {
        let ids: Vec<u8> = r.payload().as_chunks::<4>().0.iter().filter(|c| !gone.contains(&u32::from_be_bytes(**c))).flatten().copied().collect();
        if !ids.is_empty() {
            kept.push(Bx::leaf(&r.kind, &ids));
        }
    }
    *tref = kept;
    if tref.is_empty() {
        kids.retain(|b| &b.kind != b"tref");
    }
    Ok(())
}
