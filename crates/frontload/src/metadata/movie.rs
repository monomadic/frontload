//! Compatibility routes for MP4/MOV edits (TAGFORM-MIGRATION.md, M4).
//! The profile supplies its existing-key policy. Never pick a bare remux
//! for a movie carrying XMP or a request that creates its first property.

use super::Values;
use super::snapshot::Source;
use crate::Cause;
use std::path::Path;

/// An ISO 6709 value must survive character for character. ExifTool changes
/// the representation even when the corresponding coordinates are unchanged.
pub const REWRITE_ONLY_KEYS: &[&str] = &["com.apple.quicktime.location.ISO6709"];

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MovieRoute {
    InPlace,
    Rewrite { adds_key: bool },
    Remux { reason: RewriteReason, restore_xmp: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RewriteReason {
    NewKey,
    UnsupportedKey,
    FastStart,
}

/// The expanded edits and capabilities for a single movie. The profile
/// selects the route, while the caller owns the command line and messages.
pub struct MovieEdit<'a> {
    pub existing: &'a Values,
    pub atoms: &'a [(String, String)],
    pub has_xmp: bool,
    pub edits_xmp: bool,
    pub move_index: bool,
    pub can_update: fn(&str) -> bool,
}

impl MovieEdit<'_> {
    /// Select a route for known capabilities without opening a file.
    pub fn route(&self, native: bool) -> MovieRoute {
        let adds_key = self.atoms.iter().any(|(key, _)| !self.existing.contains_key(&key.to_ascii_lowercase()));
        let reason = if adds_key {
            RewriteReason::NewKey
        } else if self.atoms.iter().any(|(key, _)| REWRITE_ONLY_KEYS.contains(&key.as_str()) || !(self.can_update)(key)) {
            RewriteReason::UnsupportedKey
        } else if self.move_index {
            RewriteReason::FastStart
        } else {
            return MovieRoute::InPlace;
        };
        if native { MovieRoute::Rewrite { adds_key } } else { MovieRoute::Remux { reason, restore_xmp: self.has_xmp || self.edits_xmp } }
    }
}

impl Source {
    /// Use the same native survey as the compatibility writer. Unsupported
    /// layouts may require a remux. A failed read never grants a fallback.
    pub fn preview_movie(&self, path: &Path, edit: &MovieEdit<'_>) -> Result<MovieRoute, Cause> {
        self.check(path)?;
        if let Some(reason) = self.read_only() {
            return Err(reason.into());
        }
        if crate::probe::sniff(&mut std::fs::File::open(path)?)? {
            return Err("movie edits require MP4 or MOV".into());
        }
        let native = crate::mp4::tags::survey(path)?.is_some();
        let mut route = edit.route(native);
        if route == MovieRoute::InPlace {
            existing_changes(path, edit.atoms)?;
        }
        self.check(path)?;
        if let MovieRoute::Remux { restore_xmp, .. } = &mut route {
            *restore_xmp |= self.has_xmp_packet();
        }
        Ok(route)
    }
}

// Edit only the existing file-wide text item. A format-level alias is not
// enough to identify the underlying table, type, language or track.
pub(super) fn update(path: &Path, atoms: &[(String, String)]) -> Result<Vec<(String, String)>, Cause> {
    let (stored, changes) = existing_changes(path, atoms)?;
    if !changes.is_empty() {
        replace_moov(path, &|body, family| crate::tags::mp4::edit_moov(body, &changes, family))?;
    }
    Ok(stored)
}

type ExistingChanges = (Vec<(String, String)>, Vec<crate::tags::Change>);

// Preview and application must agree even when a logical name resolves
// to several storage systems or a data item has a language qualifier.
fn existing_changes(path: &Path, atoms: &[(String, String)]) -> Result<ExistingChanges, Cause> {
    use crate::tags::{self, Change, Scope, System, Value};
    if atoms.is_empty() {
        return Ok(Default::default());
    }
    let (tags, info) = tags::mp4::read_movie(path, true)?;
    if info.ambiguous {
        return Err("ambiguous movie metadata".into());
    }
    let names = tags::Names::default();
    let mut changes = Vec::new();
    let mut stored = Vec::new();
    for (name, text) in atoms {
        let mut candidates = tags.tags.iter().filter(|t| {
            t.scope == Scope::File
                && match t.system {
                    System::Mdta => t.key.eq_ignore_ascii_case(name),
                    System::Udta | System::Ilst => names.common(t.system, &t.key) == Some(name.as_str()),
                    _ => false,
                }
        });
        let item = candidates.next().ok_or_else(|| format!("no existing movie text item for {name}"))?;
        if candidates.next().is_some() || !matches!(item.value, Value::Text(_)) || stored.iter().any(|(key, _)| key == &item.key) {
            return Err(format!("ambiguous or non-text movie item {name}").into());
        }
        if item.system != System::Udta {
            let (_, hl, _) = crate::mp4::boxes::header(&item.raw, item.raw.len() as u64)?;
            let children = crate::mp4::boxes::parse(&item.raw[hl..])?;
            if !matches!(children.as_slice(), [data] if &data.kind == b"data" && data.payload().starts_with(&[0, 0, 0, 1, 0, 0, 0, 0])) {
                return Err(format!("cannot safely replace qualified movie item {name}").into());
            }
        }
        let (system, scope, key) = (item.system, Scope::File, item.key.clone());
        stored.push((key.clone(), text.clone()));
        changes.push(if text.is_empty() {
            Change::Remove { system, scope, key }
        } else {
            Change::Set { system, scope, key, value: Value::Text(text.clone()) }
        });
    }
    Ok((stored, changes))
}

// This file is the private stage. Use its original moov offset and spare
// space whenever possible. A tail moov can grow without relocating media.
pub(super) fn replace_moov(path: &Path, edit: &impl Fn(&[u8], crate::tags::Family) -> crate::tags::Result<Vec<u8>>) -> Result<(), Cause> {
    use crate::mp4::{
        boxes,
        edit::{self, Mp4Edit},
    };
    use std::os::unix::fs::FileExt;
    let mut file = std::fs::OpenOptions::new().read(true).write(true).open(path)?;
    let tops = boxes::top_level(&mut file)?;
    let mut movies = tops.iter().enumerate().filter(|(_, t)| &t.kind == b"moov");
    let (i, moov) = movies.next().ok_or("missing moov")?;
    if movies.next().is_some() {
        return Err("ambiguous moov".into());
    }
    let raw = boxes::read_at(&mut file, moov.offset, moov.size)?;
    let (_, hl, _) = boxes::header(&raw, moov.size)?;
    let body = edit(&raw[hl..], boxes::family(&mut file, &tops)?)?;
    if body == raw[hl..] {
        return Ok(());
    }
    let mut bytes = boxes::Bx::leaf(b"moov", &body).bytes();
    let mut at = moov.offset;
    let end = at + moov.size + tops[i + 1..].iter().take_while(|t| &t.kind == b"free").map(|t| t.size).sum::<u64>();
    let tail = end == file.metadata()?.len();
    let fits = |space: u64| space == bytes.len() as u64 || space >= bytes.len() as u64 + 8;
    if !tail && !fits(end - at) && i > 0 && &tops[i - 1].kind == b"free" && tops[i - 1].size <= 64 * 1024 * 1024 {
        at = tops[i - 1].offset;
    }
    if !tail && !fits(end - at) {
        if tops.iter().any(|t| &t.kind == b"moof") {
            return Err("cannot resize metadata without moving movie fragments".into());
        }
        // Only the ordinary offset-aware writer may move media. The
        // journal size limit still applies to the resulting changed bytes.
        drop(file);
        edit::place(path, &|b, f, _| {
            let edited = edit(b, f)?;
            Ok(Mp4Edit { body: Box::new(move |_| Ok(edited.clone())), samples: vec![] })
        })?;
        return Ok(());
    }
    if !tail && end - at > bytes.len() as u64 {
        let free = end - at - bytes.len() as u64;
        boxes::put_header(&mut bytes, b"free", free - 8);
        // Clear any former metadata now covered by free space.
        bytes.resize(bytes.len().max((moov.offset + moov.size - at) as usize), 0);
    }
    file.write_all_at(&bytes, at)?;
    if tail {
        file.set_len(at + bytes.len() as u64)?;
    }
    Ok(())
}
