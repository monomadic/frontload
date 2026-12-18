//! Timing the headers do not state, read from the blocks.
//!
//! `Info\Duration` is missing from live captures, and a muxer that writes
//! it first and fills it in at the end leaves 0 when it never gets there.
//! `DefaultDuration` is optional, and many muxers leave it out for video.
//! Players (ffmpeg, mpv, VLC) answer both from the blocks: the length is
//! where the last block ends, the frame rate is the spacing of the first
//! pictures. [`measure`] does the same while reading a few megabytes from
//! each end of the file, however long it is.

use std::fs::File;
use std::path::Path;

use crate::ebml::{self, header};
use crate::error::Result;
use crate::scan::{self, read_at};
use crate::stream::{Track, TrackKind};

/// What the blocks say. `None` where they do not settle it.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Timing {
    /// Seconds from the start of the segment to where its last complete
    /// picture or sound ends. Subtitles are left out: a cue shown for a
    /// few seconds after the last picture would only hold that picture.
    pub duration: Option<f64>,
    /// Pictures per second of the first video track: its `DefaultDuration`
    /// when it has one, else the typical spacing of its first pictures.
    pub frame_rate: Option<f64>,
}

/// Read from the start for the frame rate: enough pictures for a typical
/// spacing even at 4K, where a cluster can hold a single picture.
const HEAD_WINDOW: u64 = 8 << 20;
/// Read from the end for the last cluster, growing while none is found.
const TAIL_WINDOWS: [u64; 3] = [1 << 20, 8 << 20, 32 << 20];
/// Pictures to take the spacing from: enough to see past B-frame reordering.
const RATE_SAMPLES: usize = 120;

/// Measure the length and frame rate of a Matroska file from its blocks.
///
/// Refuses only what is not Matroska at all; anything the blocks cannot
/// settle is `None`.
pub fn measure(path: impl AsRef<Path>) -> Result<Timing> {
    let mut f = File::open(path)?;
    let file_len = f.metadata()?.len();
    let found = scan::locate(&mut f)?;
    let info = crate::load_info(&mut f, &found.elements, false)?;
    let scale = info.as_ref().map_or(1_000_000, |i| i.timestamp_scale());
    let tracks = crate::load_tracks(&mut f, &found.elements);
    from_blocks(&mut f, file_len, found.first_cluster, scale, &tracks, true)
}

pub(crate) fn from_blocks(
    f: &mut impl scan::Source,
    file_len: u64,
    first_cluster: Option<u64>,
    scale: u64,
    tracks: &[Track],
    need_duration: bool,
) -> Result<Timing> {
    let video = tracks.iter().find(|t| t.kind == TrackKind::Video);
    let Some(first) = first_cluster else {
        return Ok(Timing {
            duration: None,
            frame_rate: video.and_then(Track::frame_rate),
        });
    };

    let frame_rate = match video {
        Some(v) => match v.frame_rate() {
            Some(r) => Some(r),
            None => {
                let head = read_at(f, first, HEAD_WINDOW.min(file_len - first) as usize)?;
                picture_spacing(&head, v.number).map(|ticks| 1e9 / (ticks * scale as f64))
            }
        },
        None => None,
    };

    if !need_duration {
        return Ok(Timing {
            duration: None,
            frame_rate,
        });
    }

    // What a block without a duration of its own lasts, in ticks; `None`
    // for a track that does not count towards the length.
    let lasts = |number: u64| -> Option<f64> {
        let t = tracks.iter().find(|t| t.number == number);
        if t.is_some_and(|t| !matches!(t.kind, TrackKind::Video | TrackKind::Audio)) {
            return None;
        }
        Some(
            match t.and_then(|t| t.default_duration).filter(|&d| d > 0) {
                Some(ns) => ns as f64 / scale as f64,
                None if t.is_some_and(|t| t.kind == TrackKind::Video) => {
                    frame_rate.map_or(0.0, |r| 1e9 / r / scale as f64)
                }
                None => 0.0,
            },
        )
    };

    let mut end = None;
    for window in TAIL_WINDOWS {
        let from = file_len.saturating_sub(window).max(first);
        let tail = read_at(f, from, (file_len - from) as usize)?;
        end = last_cluster_end(&tail, &lasts);
        if end.is_some() || from == first {
            break;
        }
    }
    Ok(Timing {
        duration: end
            .map(|ticks| ticks * scale as f64 / 1e9)
            .filter(|&s| s > 0.0),
        frame_rate,
    })
}

/// One block's start in ticks, its track, and its own duration if it has one.
struct Stamp {
    track: u64,
    at: i64,
    duration: Option<u64>,
}

/// A cluster parsed leniently: its timestamp, its complete blocks, and
/// where the next top-level element starts.
struct Cluster {
    stamps: Vec<Stamp>,
    next: usize,
}

/// Top-level elements that end an unknown-size cluster.
fn top_level(id: u32) -> bool {
    matches!(
        id,
        ebml::CLUSTER
            | ebml::CUES
            | ebml::TAGS
            | ebml::CHAPTERS
            | ebml::ATTACHMENTS
            | ebml::SEEK_HEAD
            | ebml::INFO
            | ebml::TRACKS
    )
}

/// Track number and relative timestamp from the front of a `Block` or
/// `SimpleBlock`.
fn block_head(data: &[u8]) -> Option<(u64, i16)> {
    let first = *data.first()?;
    let len = first.leading_zeros() as usize + 1;
    if len > 8 || data.len() < len + 2 {
        return None;
    }
    let raw = data[..len].iter().fold(0u64, |a, &b| a << 8 | b as u64);
    let track = raw & !(1u64 << (7 * len as u32));
    Some((track, i16::from_be_bytes([data[len], data[len + 1]])))
}

/// The cluster whose header starts at `buf[at]`, or `None` when that is
/// not one: a match of the ID inside media data has no `Timestamp` first.
/// A block cut off by the end of `buf` (or of the file) is left out.
fn cluster_at(buf: &[u8], at: usize) -> Option<Cluster> {
    let h = header(&buf[at..], 0).ok()?;
    if h.id != ebml::CLUSTER {
        return None;
    }
    let start = at + h.width() as usize;
    let end = h.size.map_or(buf.len(), |s| {
        (start as u64).saturating_add(s).min(buf.len() as u64) as usize
    });
    let mut pos = start;
    let mut ts: Option<i64> = None;
    let mut stamps = Vec::new();
    while pos < end {
        let Ok(c) = header(&buf[pos..end], 0) else {
            break;
        };
        if top_level(c.id) {
            break;
        }
        let Some(size) = c.size else { break };
        let data_at = pos + c.width() as usize;
        let Some(data_end) = (data_at as u64)
            .checked_add(size)
            .filter(|&e| e <= end as u64)
        else {
            break;
        };
        let data = &buf[data_at..data_end as usize];
        match c.id {
            ebml::TIMESTAMP => ts = ebml::read_uint(data).map(|t| t as i64),
            ebml::CRC32 | ebml::VOID => {}
            // Every block comes after the cluster's timestamp.
            _ if ts.is_none() => return None,
            ebml::SIMPLE_BLOCK => {
                if let Some((track, rel)) = block_head(data) {
                    stamps.push(Stamp {
                        track,
                        at: ts? + rel as i64,
                        duration: None,
                    });
                }
            }
            ebml::BLOCK_GROUP => {
                let kids = ebml::children(data, 0).ok()?;
                let head = kids
                    .iter()
                    .find(|k| k.id == ebml::BLOCK)
                    .and_then(|k| block_head(k.data));
                let duration = kids
                    .iter()
                    .find(|k| k.id == ebml::BLOCK_DURATION)
                    .and_then(|k| ebml::read_uint(k.data));
                if let Some((track, rel)) = head {
                    stamps.push(Stamp {
                        track,
                        at: ts? + rel as i64,
                        duration,
                    });
                }
            }
            _ => {}
        }
        pos = data_end as usize;
    }
    ts?;
    let next = match h.size {
        Some(s) => (start as u64).saturating_add(s).min(buf.len() as u64) as usize,
        None => pos,
    };
    Some(Cluster { stamps, next })
}

/// Where the last complete block of the last cluster in `tail` that
/// holds a counted one ends, in ticks. Clusters are searched for from the end, so a file cut off
/// mid-cluster still answers from what it holds.
fn last_cluster_end(tail: &[u8], lasts: &dyn Fn(u64) -> Option<f64>) -> Option<f64> {
    let id = ebml::CLUSTER.to_be_bytes();
    let mut upto = tail.len();
    while let Some(at) = tail[..upto].windows(4).rposition(|w| w == id) {
        upto = at;
        let Some(c) = cluster_at(tail, at) else {
            continue;
        };
        let end = c
            .stamps
            .iter()
            .filter_map(|s| {
                let own = lasts(s.track)?;
                Some(s.at as f64 + s.duration.map_or(own, |d| d as f64))
            })
            .fold(None, |m: Option<f64>, e| Some(m.map_or(e, |m| m.max(e))));
        if end.is_some() {
            return end;
        }
    }
    None
}

/// The typical spacing of `track`'s pictures, in ticks, from the clusters
/// at the front of `head`. Pictures are stored in decode order, so their
/// times are sorted before they are differenced. The steps near the
/// median are averaged: a dropped or repeated frame is left out, and a
/// rate the timestamp scale rounds (29.97 fps in milliseconds steps 33,
/// 33, 34) comes back whole.
fn picture_spacing(head: &[u8], track: u64) -> Option<f64> {
    let mut times = Vec::new();
    let mut at = 0;
    while at < head.len() && times.len() < RATE_SAMPLES {
        let Some(c) = cluster_at(head, at) else { break };
        times.extend(c.stamps.iter().filter(|s| s.track == track).map(|s| s.at));
        if c.next <= at {
            break;
        }
        at = c.next;
    }
    times.sort_unstable();
    let mut steps: Vec<i64> = times
        .windows(2)
        .map(|w| w[1] - w[0])
        .filter(|&d| d > 0)
        .collect();
    if steps.len() < 2 {
        return None;
    }
    steps.sort_unstable();
    let median = steps[steps.len() / 2] as f64;
    let near: Vec<f64> = steps
        .iter()
        .map(|&d| d as f64)
        .filter(|d| (median * 0.5..=median * 1.5).contains(d))
        .collect();
    Some(near.iter().sum::<f64>() / near.len() as f64)
}
