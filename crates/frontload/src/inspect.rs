//! Explicit indexed inspection. Unlike a folder probe this can walk every
//! cluster. Budgets cover logical reads, including QuickTime chapter samples.
//! They do not cap index memory or interrupt a blocked filesystem call.
mod movie;
pub use movie::{MovieVideo, movie_metadata_source, movie_video, movie_video_source};

use crate::chapters::{self, Chapters, Source};
use crate::probe::{Error, Info, ReadStats};
use crate::{mkv, mp4};
use frontload_containers::ByteSource;
use std::{cell::Cell, fs::File, io, path::Path};

#[derive(Debug, Clone, Copy)]
pub struct Limits {
    pub bytes: u64,
    pub calls: u64,
}

/// Keep the native time bases, edits, raw colour declarations and sample
/// tables. MP4 Track::presentation_pts applies the track's edit mapping.
pub enum Index {
    Mp4(Box<mp4::Mp4File>),
    Matroska(Box<mkv::MkvFile>),
}

pub struct Indexed {
    pub info: Info,
    pub index: Index,
    pub chapters: Chapters,
    pub usage: ReadStats,
}

struct Budget<'a, S, F> {
    source: &'a S,
    len: u64,
    limits: Limits,
    cancelled: F,
    usage: Cell<ReadStats>,
    stopped: Cell<Option<io::ErrorKind>>,
}

impl<S: ByteSource, F: Fn() -> bool> ByteSource for Budget<'_, S, F> {
    fn len(&self) -> u64 {
        self.len
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        let mut used = self.usage.get();
        let n = buf.len() as u64;
        let stop = self.stopped.get().or_else(|| {
            if (self.cancelled)() {
                Some(io::ErrorKind::Interrupted)
            } else if used.calls >= self.limits.calls || n > self.limits.bytes - used.bytes {
                Some(io::ErrorKind::QuotaExceeded)
            } else {
                None
            }
        });
        if let Some(kind) = stop {
            self.stopped.set(stop);
            return Err(kind.into());
        }
        used.calls += 1;
        used.bytes += n;
        used.end = used.end.max(offset.saturating_add(n));
        self.usage.set(used);
        self.source.read_at(offset, buf)
    }
}

/// Open once. Cancellation is checked before open and between read requests.
pub fn indexed(path: &Path, limits: Limits, cancelled: impl Fn() -> bool) -> Result<Indexed, Error> {
    if cancelled() {
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    indexed_source(&File::open(path)?, limits, cancelled)
}

/// Inspect a random-access source. Charge every attempted read even when a
/// tolerant parser would otherwise skip a failed optional metadata field.
pub fn indexed_source(src: &impl ByteSource, limits: Limits, cancelled: impl Fn() -> bool) -> Result<Indexed, Error> {
    let ((info, index, chapters), usage) = bounded(src, limits, cancelled, |file| parse(file))?;
    Ok(Indexed { info, index, chapters, usage })
}

fn bounded<S: ByteSource, F: Fn() -> bool, T>(
    src: &S,
    limits: Limits,
    cancelled: F,
    read: impl FnOnce(&Budget<'_, S, F>) -> Result<T, Error>,
) -> Result<(T, ReadStats), Error> {
    let file = Budget { source: src, len: src.len(), limits, cancelled, usage: Cell::default(), stopped: Cell::default() };
    let result = read(&file);
    if let Some(kind) = file.stopped.get() {
        return Err(io::Error::from(kind).into());
    }
    // A small file may fit in the last read, with no later I/O checkpoint.
    if (file.cancelled)() {
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    Ok((result?, file.usage.get()))
}

fn parse(file: &impl ByteSource) -> Result<(Info, Index, Chapters), Error> {
    let mut head = [0; 8];
    if file.len() < 8 {
        return Err(Error::Unrecognised);
    }
    file.read_at(0, &mut head)?;
    if head.starts_with(&[0x1a, 0x45, 0xdf, 0xa3]) {
        let m = mkv::open(file).map_err(Error::Mkv)?;
        let info = Info::from_mkv(&m);
        let found_in = if m.chapters.is_empty() { vec![] } else { vec![Source::Matroska] };
        let chapters = Chapters { editions: m.chapters.clone(), found_in };
        return Ok((info, Index::Matroska(Box::new(m)), chapters));
    }
    if !matches!(&head[4..], b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip") {
        return Err(Error::Unrecognised);
    }
    let m = mp4::open(file).map_err(Error::Mp4)?;
    let chapters = chapters::from_mp4(&m, file).map_err(Error::Mp4)?;
    Ok((Info::from_mp4(&m), Index::Mp4(Box::new(m)), chapters))
}
