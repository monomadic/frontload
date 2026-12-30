//! Publish a verified movie through its existing inode (migration M9).
//! Keep the v2 container journal's equal-size byte pairs. A CRC-covered
//! trailer gives the two real EOFs and the timestamp to restore. A missing
//! suffix is represented by zeroes only in the journal, never in the media.

use super::{Entry, Error, Recovery, Result, Stop, encode, journal_path, sync_dir};
use crate::edit;
use std::fs::{self, File};
use std::io::Write;
use std::os::unix::fs::{FileExt, MetadataExt};
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

// Moover validates finished, unfragmented movies. For an existing
// fragmented input require a complete native walk, fixed fragment offsets
// and the normal per-packet and opaque-box verification before publication.
fn fragments(path: &Path) -> std::io::Result<Vec<(u64, u64)>> {
    let mut f = File::open(path)?;
    let tops = crate::mp4::boxes::top_level(&mut f).map_err(std::io::Error::other)?;
    Ok(tops.iter().filter(|t| &t.kind == b"moof").map(|t| (t.offset, t.size)).collect())
}

fn validate(path: &Path) -> std::io::Result<()> {
    let layout = fragments(path)?;
    if layout.is_empty() {
        return super::validate_container(path);
    }
    let movie = crate::mp4::open(&File::open(path)?).map_err(std::io::Error::other)?;
    if !movie.fragmented || movie.fragment_count != layout.len() || movie.tracks.is_empty() {
        return Err(std::io::Error::other("incomplete movie fragments"));
    }
    Ok(())
}

pub(crate) fn validate_stage(path: &Path, stage: &Path) -> std::io::Result<()> {
    if fragments(path)? != fragments(stage)? {
        return Err(std::io::Error::other("movie fragment layout changed"));
    }
    validate(stage)
}

pub(super) struct Resize {
    end: u64,
    modified: SystemTime,
}

impl Resize {
    pub(super) fn encode(&self, b: &mut Vec<u8>) {
        b.extend_from_slice(b"MTIME001");
        b.extend_from_slice(&self.end.to_le_bytes());
        let nanos = match self.modified.duration_since(UNIX_EPOCH) {
            Ok(d) => d.as_nanos() as i128,
            Err(e) => -(e.duration().as_nanos() as i128),
        };
        b.extend_from_slice(&nanos.to_le_bytes());
    }

    pub(super) fn decode(bytes: &[u8]) -> Option<Self> {
        let bytes = bytes.strip_prefix(b"MTIME001")?;
        let end = u64::from_le_bytes(bytes.get(..8)?.try_into().ok()?);
        let nanos = i128::from_le_bytes(bytes[8..].try_into().ok()?);
        let n = nanos.unsigned_abs();
        let d = Duration::new((n / 1_000_000_000).try_into().ok()?, (n % 1_000_000_000) as u32);
        let modified = if nanos < 0 { UNIX_EPOCH.checked_sub(d)? } else { UNIX_EPOCH.checked_add(d)? };
        Some(Self { end, modified })
    }
}

fn present(offset: u64, len: u64, n: usize) -> usize {
    len.saturating_sub(offset).min(n as u64) as usize
}

// A tight movie may require a shifted index. Bound the journal rather than
// turning a metadata edit into an unbounded backup of the media.
fn changes(old: &File, new: &File, len: u64, end: u64) -> Result<Vec<Entry>> {
    const BLOCK: usize = 64 * 1024;
    let mut left = vec![0; BLOCK];
    let mut right = vec![0; BLOCK];
    let mut entries = Vec::new();
    let mut budget = 64usize * 1024 * 1024;
    for offset in (0..len.max(end)).step_by(BLOCK) {
        let a = present(offset, len, BLOCK);
        let b = present(offset, end, BLOCK);
        old.read_exact_at(&mut left[..a], offset)?;
        new.read_exact_at(&mut right[..b], offset)?;
        if left[..a] == right[..b] {
            continue;
        }
        let shared = a.min(b);
        let start = left[..shared].iter().zip(&right).take_while(|(x, y)| x == y).count();
        let mut stop = a.max(b);
        left[a..stop].fill(0);
        right[b..stop].fill(0);
        if a == b {
            while stop > start && left[stop - 1] == right[stop - 1] {
                stop -= 1;
            }
        }
        budget = budget.checked_sub(stop - start + 12).ok_or_else(|| Error::Patches("movie journal exceeds the 64 MiB change limit".into()))?;
        entries.push(Entry { offset: offset + start as u64, old: left[start..stop].to_vec(), new: right[start..stop].to_vec() });
    }
    Ok(entries)
}

fn write_entry(file: &File, e: &Entry, forward: bool, len: u64) -> Result<()> {
    let data = if forward { &e.new } else { &e.old };
    file.write_all_at(&data[..present(e.offset, len, data.len())], e.offset)?;
    Ok(())
}

fn finish(path: &Path, f: &File, len: u64, entries: &[Entry], resize: &Resize, forward: bool) -> Result<()> {
    if !forward {
        for e in entries {
            write_entry(f, e, false, len)?;
        }
    }
    f.set_len(len)?;
    f.set_modified(resize.modified)?;
    f.sync_all()?;
    for e in entries {
        let data = if forward { &e.new } else { &e.old };
        let n = present(e.offset, len, data.len());
        if super::read_exact_at(f, e.offset, n)? != data[..n] {
            return Err(Error::ReadBack);
        }
    }
    let live = fs::metadata(path)?;
    let held = f.metadata()?;
    if (live.dev(), live.ino()) != (held.dev(), held.ino()) {
        return Err(Error::ForeignJournal(journal_path(path)));
    }
    if held.len() != len {
        return Err(Error::ReadBack);
    }
    if forward {
        validate(path)?;
    }
    Ok(())
}

fn clear(path: &Path) -> Result<()> {
    fs::remove_file(journal_path(path))?;
    sync_dir(path)?;
    Ok(())
}

pub(crate) fn commit(path: &Path, f: &File, stage: &Path, original: edit::Identity, verified: edit::Identity, stop: Option<Stop>) -> Result<()> {
    let len = f.metadata()?.len();
    let file = File::open(stage)?;
    let resize = Resize { end: file.metadata()?.len(), modified: f.metadata()?.modified()? };
    let entries = changes(f, &file, len, resize.end)?;
    let check = || -> Result<()> {
        if edit::identity(path).map_err(std::io::Error::other)? != original || edit::identity(stage).map_err(std::io::Error::other)? != verified {
            return Err(Error::Changed { offset: 0 });
        }
        Ok(())
    };
    check()?;
    if entries.is_empty() {
        return Ok(());
    }
    let journal = journal_path(path);
    let mut tmp = tempfile::NamedTempFile::new_in(stage.parent().ok_or(Error::NeedsCopy)?)?;
    tmp.write_all(&encode(len, &f.metadata()?, &entries, true, Some(&resize)))?;
    tmp.as_file().sync_all()?;
    tmp.persist_noclobber(&journal).map_err(|e| e.error)?;
    sync_dir(path)?;
    if let Err(error) = check() {
        clear(path)?;
        return Err(error);
    }
    if stop == Some(Stop::AfterJournal) {
        return Ok(());
    }
    let apply = || -> Result<()> {
        for (i, e) in entries.iter().enumerate() {
            if stop == Some(Stop::HalfPatch) && i == entries.len() / 2 {
                let n = present(e.offset, resize.end, e.new.len()) / 2;
                f.write_all_at(&e.new[..n], e.offset)?;
                return Ok(());
            }
            write_entry(f, e, true, resize.end)?;
        }
        finish(path, f, resize.end, &entries, &resize, true)
    };
    if let Err(err) = apply() {
        finish(path, f, len, &entries, &resize, false)?;
        clear(path)?;
        return Err(err);
    }
    if matches!(stop, Some(Stop::HalfPatch | Stop::BeforeDelete)) {
        return Ok(());
    }
    clear(path)
}

pub(super) fn recover(path: &Path, f: &File, len: u64, entries: &[Entry], resize: &Resize) -> Result<Recovery> {
    let size = f.metadata()?.len();
    let foreign = || Error::ForeignJournal(journal_path(path));
    if !(len.min(resize.end)..=len.max(resize.end)).contains(&size) {
        return Err(foreign());
    }
    let mut landed = size == resize.end;
    let mut previous = 0;
    for e in entries {
        let end = e.offset.checked_add(e.old.len() as u64).ok_or_else(foreign)?;
        if e.offset < previous || end > len.max(resize.end) || e.offset > previous.max(len.min(resize.end)) {
            return Err(foreign());
        }
        previous = end;
        let current = super::read_exact_at(f, e.offset, present(e.offset, size, e.old.len()))?;
        if current.iter().enumerate().any(|(i, b)| *b != e.old[i] && *b != e.new[i]) {
            return Err(foreign());
        }
        landed &= current == e.new[..current.len()];
    }
    if len != resize.end && previous != len.max(resize.end) {
        return Err(foreign());
    }
    let completed = landed && validate(path).is_ok();
    finish(path, f, if completed { resize.end } else { len }, entries, resize, completed)?;
    clear(path)?;
    Ok(if completed { Recovery::Completed } else { Recovery::RolledBack })
}
