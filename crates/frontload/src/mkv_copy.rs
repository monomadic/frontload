//! Lossless MKV/WebM copy: the same file with its index, tags and spare room in front of the
//! clusters.
//!
//! Built on fastmkv's re-seating: every cluster is carried byte for byte, the `Cues` and tags go
//! in front, and the three kinds of position a cluster move breaks (`Cues`, `SeekHead`, a
//! cluster's own `Position`) are corrected. A file with no `Cues` gets them, one cue per cluster
//! for each video track's first keyframe in it (every track's, when there is no video). The
//! copy is checked with [`crate::verify`] before it is kept.
//!
//! fastmkv refuses what it cannot copy safely, such as a live recording whose Segment has no
//! size, data after the Segment, or a checksum over the whole Segment. Those are repairs.

use std::fs::{self, File};
use std::path::Path;

use frontload_containers::matroska::{Demuxer, TrackKind};
use fastmkv::{CuePoint, Padding};

use crate::verify::{Comparison, verify};

/// Options for [`copy`].
#[derive(Clone, Copy, Debug)]
pub struct Options {
    /// Bytes of spare room after the tags, for them to grow into.
    pub room: u64,
}

impl Default for Options {
    fn default() -> Self {
        Self { room: crate::mkv::DEFAULT_TAG_ROOM }
    }
}

/// What [`copy`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    /// Cue points made for a file that had no `Cues`; 0 when it had them.
    pub cues_built: usize,
    /// Bytes of spare room after the tags.
    pub room: u64,
}

/// Errors from [`copy`].
#[derive(Debug)]
pub enum Error {
    /// Reading or writing failed. No copy is left behind.
    Io(std::io::Error),
    /// fastmkv will not copy this file, and says why. Nothing was written.
    Refused(fastmkv::Error),
    /// The media could not be read to build `Cues`.
    Unreadable(crate::Cause),
    /// The copy was written but lost something, so it was deleted.
    NotLossless(Box<Comparison>),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Refused(e) => write!(f, "refused: {e}"),
            Error::Unreadable(why) => write!(f, "the media could not be read: {why}"),
            Error::NotLossless(c) => write!(f, "the copy lost {} things, so it was deleted: {:?}", c.total, c.differences),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Refused(e) => Some(e),
            Self::Unreadable(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

impl From<std::io::Error> for Error {
    fn from(e: std::io::Error) -> Self {
        Error::Io(e)
    }
}

/// Copy the MKV or WebM file at `src` to `dst`, which must not exist, with the `Cues` and tags
/// in front of the clusters and `opts.room` bytes of spare room after the tags. The source is
/// only read.
pub fn copy(src: &Path, dst: &Path, opts: Options) -> Result<Report, Error> {
    let mkv = fastmkv::open(src).map_err(Error::Refused)?;
    let has_cues = mkv.survey.elements.iter().any(|e| e.id == fastmkv::ebml::CUES);
    let points = if has_cues { Vec::new() } else { cue_points(src, &mkv.survey.cluster_offsets)? };
    let padding = Padding { tags: opts.room, ..Padding::default() };
    mkv.reseat_with_cues(dst, padding, &points).map_err(|e| match e {
        fastmkv::Error::Io(e) => Error::Io(e),
        other => Error::Refused(other),
    })?;
    let kept = verify(src, dst).map_err(|e| Error::Unreadable(e.into())).and_then(|c| {
        // A Cues element the source lacked is an addition, never a loss.
        if c.lossless() { Ok(()) } else { Err(Error::NotLossless(Box::new(c))) }
    });
    if let Err(e) = kept {
        let _ = fs::remove_file(dst);
        return Err(e);
    }
    Ok(Report { cues_built: points.len(), room: opts.room })
}

/// The first keyframe of each cued track in each cluster.
fn cue_points(src: &Path, clusters: &[u64]) -> Result<Vec<CuePoint>, Error> {
    let mut d = Demuxer::new(File::open(src)?).map_err(|e| Error::Unreadable(e.into()))?;
    let tracks: Vec<(u64, TrackKind)> = d.tracks().iter().map(|t| (t.number, t.kind)).collect();
    let video = tracks.iter().any(|t| t.1 == TrackKind::Video);
    let cued = |i: usize| tracks.get(i).is_some_and(|t| !video || t.1 == TrackKind::Video);
    let mut points: Vec<CuePoint> = Vec::new();
    let mut seen: Vec<(u64, u64)> = Vec::new();
    while let Some(p) = d.next_packet().map_err(|e| Error::Unreadable(e.into()))? {
        if !p.keyframe || !cued(p.track) || p.pts < 0 {
            continue;
        }
        let i = clusters.partition_point(|&c| c <= p.offset);
        let Some(&cluster) = i.checked_sub(1).and_then(|i| clusters.get(i)) else { continue };
        let track = tracks[p.track].0;
        if seen.contains(&(cluster, track)) {
            continue;
        }
        seen.push((cluster, track));
        points.push(CuePoint { time: p.pts as u64, track, cluster });
    }
    points.sort_by_key(|p| (p.time, p.track));
    Ok(points)
}
