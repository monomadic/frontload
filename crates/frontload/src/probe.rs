//! What a file is and how long it runs, with a Duration of 0 read as unknown.

use std::fs::File;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

/// The container a file uses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Container {
    /// Matroska.
    Mkv,
    /// WebM (Matroska with the `webm` DocType).
    WebM,
    /// ISO MP4.
    Mp4,
    /// QuickTime.
    Mov,
}

/// What [`probe`] found.
#[derive(Clone, Debug)]
pub struct Info {
    /// The container.
    pub container: Container,
    /// How long the file runs, in nanoseconds, or `None` when unknown. A Duration of 0 is
    /// unknown, never a length.
    pub duration_ns: Option<u64>,
}

/// Errors from [`probe`] and [`crate::check`].
#[derive(Debug)]
pub enum Error {
    /// Reading the file failed.
    Io(std::io::Error),
    /// The file is not MKV, WebM, MP4 or MOV.
    Unrecognised,
    /// The Matroska demuxer refused the file.
    Mkv(craft_media::matroska::Error),
    /// The MP4 demuxer refused the file.
    Mp4(craft_media::isobmff::Error),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Unrecognised => write!(f, "not an MKV, WebM, MP4 or MOV file"),
            Error::Mkv(e) => write!(f, "{e}"),
            Error::Mp4(e) => write!(f, "{e}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

/// Whether the file at `path` starts like Matroska (`true`) or ISO BMFF (`false`).
pub(crate) fn sniff(file: &mut File) -> Result<bool, Error> {
    let mut head = [0u8; 8];
    file.seek(SeekFrom::Start(0))?;
    let n = file.read(&mut head)?;
    if n >= 4 && head[..4] == [0x1A, 0x45, 0xDF, 0xA3] {
        return Ok(true);
    }
    if n == 8 && matches!(&head[4..8], b"ftyp" | b"moov" | b"mdat" | b"free" | b"wide" | b"skip") {
        return Ok(false);
    }
    Err(Error::Unrecognised)
}

/// Read the container and duration of the file at `path`.
pub fn probe(path: &Path) -> Result<Info, Error> {
    let mut file = File::open(path)?;
    if sniff(&mut file)? {
        let mkv = craft_media::matroska::open(file).map_err(Error::Mkv)?;
        let container = if mkv.is_webm() { Container::WebM } else { Container::Mkv };
        Ok(Info { container, duration_ns: mkv.duration_ns().filter(|&d| d > 0) })
    } else {
        let mp4 = craft_media::isobmff::open(file).map_err(Error::Mp4)?;
        let container = if mp4.is_quicktime { Container::Mov } else { Container::Mp4 };
        let duration_ns = (mp4.duration > 0 && mp4.timescale > 0)
            .then(|| (u128::from(mp4.duration) * 1_000_000_000 / u128::from(mp4.timescale)).min(u128::from(u64::MAX)) as u64);
        Ok(Info { container, duration_ns })
    }
}
