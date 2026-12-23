//! Shared MP4 movie editing and sample placement.
use super::boxes::{Bx, family, header, put_header, read_at, top_level};
use crate::inplace::{self, Patch};
use crate::tags::{Error, Family, Result, Written, replace_with_copy};
use std::{fs::File, path::Path};
pub(crate) const MATRIX: [i32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

pub(crate) fn u32b(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

/// The movie's timescale, duration and next track ID, from `mvhd`. The ID is one no track has,
/// whatever `mvhd` says: FFmpeg leaves it at 2 in a fragmented file.
pub(crate) fn mvhd(moov: &[Bx]) -> Result<(u32, u64, u32)> {
    let Some(b) = moov.iter().find(|b| &b.kind == b"mvhd") else { return Err(Error::Malformed("no mvhd".into())) };
    let p = b.payload();
    let short = || Error::Malformed("the mvhd is cut short".into());
    let at = |r: std::ops::Range<usize>| p.get(r).ok_or_else(short);
    let (ts, dur) = if p.first() == Some(&1) {
        (u32::from_be_bytes(at(20..24)?.try_into().unwrap_or_default()), u64::from_be_bytes(at(24..32)?.try_into().unwrap_or_default()))
    } else {
        (u32::from_be_bytes(at(12..16)?.try_into().unwrap_or_default()), u64::from(u32::from_be_bytes(at(16..20)?.try_into().unwrap_or_default())))
    };
    let next = u32::from_be_bytes(at(p.len().saturating_sub(4)..p.len())?.try_into().unwrap_or_default());
    let ids: Vec<u32> = moov.iter().filter(|b| &b.kind == b"trak").filter_map(crate::mp4::boxes::track_id).map(|id| id as u32).collect();
    let next = if next == 0 || ids.iter().any(|id| *id >= next) { ids.iter().max().map_or(1, |m| m.saturating_add(1)) } else { next };
    Ok((ts.max(1), dur, next))
}

/// A trak's handler type.
pub(crate) fn trak_handler(trak: &Bx) -> Option<[u8; 4]> {
    let kids = crate::mp4::boxes::parse(trak.payload()).ok()?;
    let mdia = kids.iter().find(|k| &k.kind == b"mdia")?;
    let kids = crate::mp4::boxes::parse(mdia.payload()).ok()?;
    kids.iter().find(|k| &k.kind == b"hdlr")?.payload().get(8..12)?.try_into().ok()
}

pub(crate) fn trak_enabled(trak: &Bx) -> bool {
    let Ok(kids) = crate::mp4::boxes::parse(trak.payload()) else { return false };
    kids.iter().find(|k| &k.kind == b"tkhd").and_then(|t| t.payload().get(3)).is_some_and(|f| f & 1 != 0)
}

/// What an edit does to the `moov` and the media after it.
pub(crate) struct Mp4Edit {
    /// The new `moov` body, given where the samples will be.
    pub(crate) body: Box<dyn Fn(u64) -> Result<Vec<u8>>>,
    /// The new samples, one after another.
    pub(crate) samples: Vec<u8>,
}

/// A `moov` edit that may add media: the new `moov` body given where `samples` will be.
pub(crate) type Planner<'a> = &'a dyn Fn(&[u8], Family, bool) -> Result<Mp4Edit>;

pub(crate) enum Placement {
    Fits(Vec<Patch>, u64),
    Copy(u64),
}

pub(crate) fn prepare(path: &Path, plan: Planner<'_>) -> Result<Placement> {
    let mut f = File::open(path)?;
    let tops = top_level(&mut f)?;
    let fam = family(&mut f, &tops)?;
    let mut moovs = tops.iter().enumerate().filter(|(_, t)| &t.kind == b"moov");
    let Some((at, moov)) = moovs.next() else { return Err(Error::Malformed("no moov".into())) };
    if moovs.next().is_some() {
        return Err(Error::Malformed("two moov boxes".into()));
    }
    let raw = read_at(&mut f, moov.offset, moov.size)?;
    let (_, hl, _) = header(&raw, moov.size)?;
    let region: u64 = moov.size + tops[at + 1..].iter().take_while(|t| matches!(&t.kind, b"free" | b"skip")).map(|t| t.size).sum::<u64>();
    let wide = moov.offset + region > u64::from(u32::MAX);
    let edit = plan(&raw[hl..], fam, wide)?;
    let probe = (edit.body)(0)?;
    let mut new = Vec::with_capacity(probe.len() + 16);
    put_header(&mut new, b"moov", probe.len() as u64);
    let n = new.len() as u64 + probe.len() as u64;
    let mdat = if edit.samples.is_empty() { 0 } else { edit.samples.len() as u64 + 8 };
    if mdat == 0 && probe == raw[hl..] {
        return Ok(Placement::Fits(vec![], region - moov.size));
    }
    if !crate::mp4::boxes::fits_front(&tops, at, region, n + mdat) {
        return Ok(Placement::Copy(n + mdat));
    }
    let mdat_at = moov.offset + region - mdat;
    let body = (edit.body)(mdat_at + 8)?;
    if mdat == 0 && body == raw[hl..] {
        return Ok(Placement::Fits(vec![], region - moov.size));
    }
    new.extend(&body);
    if n + mdat < region {
        put_header(&mut new, b"free", region - n - mdat - 8);
    }
    let old = read_at(&mut f, moov.offset, new.len() as u64)?;
    let mut patches = vec![Patch::expecting(moov.offset, old, new)];
    if mdat > 0 {
        let mut m = Vec::with_capacity(mdat as usize);
        put_header(&mut m, b"mdat", edit.samples.len() as u64);
        m.extend(&edit.samples);
        let old = read_at(&mut f, mdat_at, mdat)?;
        patches.push(Patch::expecting(mdat_at, old, m));
    }
    Ok(Placement::Fits(patches, region - n - mdat))
}

fn place_in_room(path: &Path, plan: Planner<'_>) -> Result<std::result::Result<Written, u64>> {
    let patches = match prepare(path, plan)? {
        Placement::Copy(n) => return Ok(Err(n)),
        Placement::Fits(p, _) if p.is_empty() => return Ok(Ok(Written::Unchanged)),
        Placement::Fits(p, _) => p,
    };
    let method = inplace::write_container(path, &patches).map_err(Error::InPlace)?;
    Ok(Ok(Written::InPlace(method)))
}

/// [`place_in_room`], or when it does not fit, a lossless copy with enough room, checked, with
/// the edit made in it, renamed over the file.
pub(crate) fn place(path: &Path, plan: Planner<'_>) -> Result<Written> {
    let needed = match place_in_room(path, plan)? {
        Ok(w) => return Ok(w),
        Err(needed) => needed,
    };
    // Room for the edit, and the usual room after it for edits to come.
    let room = crate::mp4::DEFAULT_METADATA_ROOM.saturating_add(needed);
    replace_with_copy(path, |tmp| {
        crate::mp4::copy::copy(path, tmp, crate::mp4::copy::Options { room }).map_err(crate::Cause::from)?;
        match place_in_room(tmp, plan).map_err(crate::Cause::from)? {
            Ok(_) => Ok(()),
            Err(_) => Err("the edit does not fit even the copy's room".into()),
        }
    })?;
    Ok(Written::Copied)
}
