//! Compatibility routes for MP4/MOV edits (TAGFORM-MIGRATION.md, M4).
//! The client reports its ExifTool capabilities. Never pick a bare remux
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
        self.check(path)?;
        let mut route = edit.route(native);
        if let MovieRoute::Remux { restore_xmp, .. } = &mut route {
            *restore_xmp |= self.has_xmp_packet();
        }
        Ok(route)
    }
}
