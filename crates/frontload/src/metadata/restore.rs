//! Raw Matroska restoration (M5). Tag is the smallest independently movable
//! unit: its Targets, duplicate names, child order and nested data travel
//! together. No key mapping, retargeting or text round trip is allowed.

use super::{Diff, diff, transaction::Transaction};
use crate::{Cause, edit};
use fastmkv::{
    SimpleTag, Tag, TagValue, ebml,
    model::{TagChild, TagsChild},
};
use std::{collections::BTreeSet, fs::File, path::Path};

pub struct Restoration {
    pub changed: bool,
    pub remaining: Diff,
}

/// Restore selected byte groups on an existing copy of the same container family.
/// Paths come from [`diff`]. An empty selection requests all differing source groups.
pub fn restore(source: &Path, target: &Path, groups: &[String]) -> Result<Restoration, Cause> {
    let mkv = crate::probe::sniff(&mut File::open(source)?)?;
    if mkv != crate::probe::sniff(&mut File::open(target)?)? {
        return Err("restoration requires the same container family".into());
    }
    if mkv { restore_matroska(source, target, groups) } else { super::restore_movie(source, target, groups) }
}

const TITLE: &str = "Segment/Info[0]/Title[0]";

/// Restore exact groups such as Segment/Tags[0]/Tag[0], or the title.
/// Empty selection requests every differing source group. Never remove
/// destination-only records or silently accept an unrepresentable group.
pub fn restore_matroska(source: &Path, target: &Path, groups: &[String]) -> Result<Restoration, Cause> {
    edit::require_clean(source)?;
    let original = edit::identity(source)?;
    let tx = Transaction::begin(target)?;
    let mut dst = fastmkv::open(target)?;
    crate::mkv::progressive::guard_edit(target, &dst.survey.elements)?;
    let (tags, title) = match fastmkv::open(source) {
        Ok(m) => {
            let title = m.title();
            (m.tags, title)
        }
        Err(fastmkv::Error::Refused(_)) => {
            let m = fastmkv::read(source)?;
            (m.tags, m.title)
        }
        Err(e) => return Err(e.into()),
    };
    let before = diff(source, target)?;
    let mut wanted: BTreeSet<String> = groups.iter().cloned().collect();
    if groups.is_empty() {
        for d in before.differences.iter().filter(|d| d.left.is_some()) {
            wanted.insert(if d.path == TITLE { TITLE.into() } else { d.path.rsplit_once('/').ok_or("unknown record")?.0.into() });
        }
    }
    let selected = |path: &str| wanted.contains(path) || path.rsplit_once('/').is_some_and(|(p, _)| wanted.contains(p));
    if let Some(d) = before.differences.iter().find(|d| selected(&d.path) && d.left.is_none()) {
        return Err(format!("would discard destination record {}", d.path).into());
    }
    let mut missing = wanted.clone();
    if title.is_some() && missing.remove(TITLE) {
        dst.set_title(title.as_deref())?;
    }
    let mut checks = Checks::new(target)?;
    for (i, at) in tags.iter().enumerate() {
        for (j, tag) in at.tags.tags().enumerate() {
            let group = format!("Segment/Tags[{i}]/Tag[{j}]");
            if !missing.remove(&group) {
                continue;
            }
            if at.tags.crc.as_ref().is_some_and(|c| !c.valid) {
                return Err(format!("{group}: invalid Tags CRC").into());
            }
            checks.validate(tag).map_err(|e| format!("{group}: {e}"))?;
            if i == dst.tags.len() {
                let mut new = at.clone();
                new.tags.children.clear();
                dst.tags.push(new);
            }
            let out = dst.tags.get_mut(i).ok_or("restore earlier Tags elements first")?;
            out.element = None;
            let mut entries = out.tags.children.iter_mut().filter(|c| matches!(c, TagsChild::Tag(_)));
            let entry = TagsChild::Tag(tag.clone());
            if let Some(slot) = entries.nth(j) {
                *slot = entry;
            } else if j == out.tags.tags().count() {
                out.tags.children.push(entry);
            } else {
                return Err(format!("{group}: restore earlier groups first").into());
            }
        }
    }
    if !missing.is_empty() {
        return Err(format!("unknown or unsupported source records: {missing:?}").into());
    }
    let check_source = || -> Result<(), Cause> {
        edit::require_clean(source)?;
        if edit::identity(source)? != original {
            return Err("source changed during restoration".into());
        }
        Ok(())
    };
    check_source()?;
    if !before.differences.iter().any(|d| selected(&d.path)) {
        return Ok(Restoration { changed: false, remaining: before });
    }
    dst.reseat(tx.output(), fastmkv::Padding::default())?;
    let remaining = diff(source, tx.output())?;
    let changed = diff(target, tx.output())?;
    if remaining.incomplete[1].is_some() || changed.incomplete.iter().any(Option::is_some) {
        return Err("incomplete destination scan".into());
    }
    if let Some(d) = remaining.differences.iter().find(|d| selected(&d.path)) {
        return Err(format!("could not restore {} exactly", d.path).into());
    }
    if let Some(d) = changed.differences.iter().find(|d| !selected(&d.path)) {
        return Err(format!("unexpected change to {}", d.path).into());
    }
    check_source()?;
    tx.finish(check_source, &|p| p.starts_with("Tags/") || p == "Tags" || (wanted.contains(TITLE) && p == "Info/7BA9"))?;
    Ok(Restoration { changed: true, remaining })
}

struct Checks<'a> {
    path: &'a Path,
    tracks: Vec<crate::mkv::Track>,
    timeline: Option<Timeline>,
}

impl<'a> Checks<'a> {
    fn new(path: &'a Path) -> Result<Self, Cause> {
        let opts = crate::mkv::OpenOptions { index: false, ..Default::default() };
        let tracks = crate::mkv::open_with(File::open(path)?, &opts)?.tracks;
        Ok(Self { path, tracks, timeline: None })
    }

    fn validate(&mut self, tag: &Tag) -> Result<(), Cause> {
        if tag.crc.as_ref().is_some_and(|c| !c.valid)
            || tag.children.iter().filter(|c| matches!(c, TagChild::Targets(_))).count() > 1
            || tag.children.iter().any(|c| matches!(c, TagChild::Raw(r) if matches!(r.id,ebml::TARGETS | ebml::SIMPLE_TAG)))
        {
            return Err("invalid or ambiguous Tag".into());
        }
        let mut track = None;
        if let Some(t) = tag.targets() {
            if !t.edition_uids.is_empty() || !t.chapter_uids.is_empty() || !t.attachment_uids.is_empty() {
                return Err("unverified chapter, edition or attachment reference".into());
            }
            for &uid in t.track_uids.iter().filter(|&&id| id != 0) {
                let mut found = self.tracks.iter().enumerate().filter(|(_, t)| t.uid == uid);
                let (i, _) = found.next().ok_or_else(|| format!("missing track UID {uid}"))?;
                if found.next().is_some() {
                    return Err("ambiguous track UID".into());
                }
                if t.track_uids.len() == 1 {
                    track = Some(i);
                }
            }
        }
        for s in tag.simple_tags() {
            self.simple(s, track)?;
        }
        Ok(())
    }

    fn simple(&mut self, s: &SimpleTag, track: Option<usize>) -> Result<(), Cause> {
        if s.crc.as_ref().is_some_and(|c| !c.valid) {
            return Err("invalid SimpleTag CRC".into());
        }
        if s.name().eq_ignore_ascii_case("DURATION") {
            let i = track.ok_or("cannot verify DURATION without a unique track")?;
            let TagValue::String(value) = s.value() else {
                return Err("non-text DURATION".into());
            };
            let ns = duration_ns(value).ok_or("invalid DURATION")?;
            if self.timeline.is_none() {
                self.timeline = Some(Timeline::measure(self.path)?);
            }
            let timeline = self.timeline.as_ref().ok_or("missing packet timeline")?;
            let end = timeline.end(i)?;
            if end.abs_diff(ns) > timeline.tick_ns {
                return Err(format!("stale DURATION {value:?}, packets end at {end} ns").into());
            }
        }
        for child in s.nested() {
            self.simple(child, track)?;
        }
        Ok(())
    }
}

// A feature-length file can have millions of packets. Stream once and
// retain only the final presentation time and width per track.
struct Timeline {
    tick_ns: u64,
    last: Vec<Option<(i64, u64)>>,
}

impl Timeline {
    fn measure(path: &Path) -> Result<Self, Cause> {
        let opts = crate::mkv::OpenOptions { index: false, ..Default::default() };
        let mut input = crate::mkv::Demuxer::with_options(File::open(path)?, opts)?;
        let mut last = vec![None; input.tracks().len()];
        let tick_ns = input.file().info.timestamp_scale;
        while let Some(packet) = input.next_packet()? {
            let slot = last.get_mut(packet.track).ok_or("unknown packet track")?;
            let width =
                if packet.duration_ns > 0 { packet.duration_ns } else { input.tracks()[packet.track].default_duration_ns.unwrap_or_default() };
            *slot = (*slot).max(Some((packet.pts_ns, width)));
        }
        Ok(Self { tick_ns, last })
    }

    fn end(&self, i: usize) -> Result<u64, Cause> {
        let (pts, width) = self.last.get(i).copied().flatten().ok_or("empty packet timeline")?;
        if width == 0 {
            return Err("unknown final packet duration".into());
        }
        pts.checked_add_unsigned(width).and_then(|n| u64::try_from(n).ok()).ok_or_else(|| "invalid packet timeline".into())
    }
}

fn duration_ns(value: &str) -> Option<u64> {
    let (h, rest) = value.trim_end_matches('\0').split_once(':')?;
    let (m, rest) = rest.split_once(':')?;
    let (s, frac) = rest.split_once('.').unwrap_or((rest, ""));
    let (m, s) = (m.parse::<u64>().ok()?, s.parse::<u64>().ok()?);
    if m >= 60 || s >= 60 || frac.len() > 9 || !frac.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    h.parse::<u64>().ok()?.checked_mul(3600)?.checked_add(m * 60 + s)?.checked_mul(1_000_000_000)?.checked_add(format!("{frac:0<9}").parse().ok()?)
}
