//! Matroska and WebM: reading, and a writer that always reserves room at the front.

use std::io::{Seek, Write};

pub use frontload_containers::matroska::{
    BlockAdditionMapping, Codec, Demuxer, Error, LacingMode, MkvFile, MuxOptions, OpenOptions, Packet, Result, Track, TrackKind, TrackSpec, open,
    open_with,
};

use frontload_containers::matroska::MkvWriter;

use crate::inplace;

/// Lossless copy with the `Cues` and tags in front of the clusters and spare room after them.
#[path = "mkv_copy.rs"]
pub mod copy;

/// Progressive transfer of finite Matroska streams.
#[path = "progressive.rs"]
pub mod progressive;

/// Edit tags, title and display rotation in place, and measure length and frame rate from the
/// blocks, without touching the clusters: [`fastmkv`].
pub use fastmkv as edit;
pub use fastmkv::inspect::{Inspection, Limits, Usage, inspect};

/// Bytes allowed for one cue point: CuePoint, CueTime and CueTrackPositions with an 8-byte
/// cluster position come to 27; the rest is slack.
const CUE_POINT_BYTES: u64 = 32;

/// Room for tags left in the reserve by default.
pub const DEFAULT_TAG_ROOM: u64 = 16 * 1024;

/// What the writer is told about the file ahead of time, to size the front reserve.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    /// How long the file is expected to run, in nanoseconds. Cues for a longer file may not fit
    /// the reserve, and then go after the clusters.
    pub expected_duration_ns: u64,
    /// Room for tags on top of the Cues.
    pub tag_room: u64,
}

impl Plan {
    /// A plan for a file of `expected_duration_ns`, with the default tag room.
    pub fn new(expected_duration_ns: u64) -> Self {
        Self { expected_duration_ns, tag_room: DEFAULT_TAG_ROOM }
    }
}

/// Bytes to reserve after `Tracks` for the Cues of a file of `expected_duration_ns`, plus
/// `tag_room`. The writer starts a cluster about every `cluster_duration_ns` and cues each cued
/// track once per cluster: video tracks, or every track when there is no video.
pub fn reserve_for(expected_duration_ns: u64, cluster_duration_ns: u64, cued_tracks: u64, tag_room: u64) -> u64 {
    let clusters = expected_duration_ns.div_ceil(cluster_duration_ns.max(1)) + 1;
    let cues = clusters.saturating_mul(cued_tracks.max(1)).saturating_mul(CUE_POINT_BYTES);
    // A quarter more for clusters cut short, and room for the Cues and Void headers.
    cues.saturating_add(cues / 4).saturating_add(tag_room).saturating_add(64)
}

/// A Matroska writer that reserves room after `Tracks` for the Cues and tags, and writes
/// Duration only once it is known.
pub struct Writer<W: Write + Seek> {
    inner: MkvWriter<W>,
}

impl<W: Write + Seek> Writer<W> {
    /// Start a file. The reserve is the larger of `opts.reserve_bytes` and what `plan` needs.
    pub fn new(w: W, tracks: Vec<TrackSpec>, mut opts: MuxOptions, plan: Plan) -> Result<Self> {
        let videos = tracks.iter().filter(|t| t.kind == TrackKind::Video).count() as u64;
        let cued = if videos > 0 { videos } else { tracks.len() as u64 };
        let need = reserve_for(plan.expected_duration_ns, opts.cluster_duration_ns, cued, plan.tag_room);
        opts.reserve_bytes = opts.reserve_bytes.max(need);
        if opts.writing_app == "frontload-containers" {
            opts.writing_app = "frontload".into();
        }
        Ok(Self { inner: MkvWriter::new(w, tracks, opts)? })
    }

    /// Add one frame; see [`MkvWriter::write_frame`].
    pub fn write_frame(&mut self, track: usize, pts_ns: i64, keyframe: bool, data: &[u8], duration_ns: Option<u64>) -> Result<()> {
        self.inner.write_frame(track, pts_ns, keyframe, data, duration_ns)
    }

    /// Add one frame with a `DiscardPadding`; see [`MkvWriter::write_frame_with_discard_padding`].
    pub fn write_frame_with_discard_padding(
        &mut self,
        track: usize,
        pts_ns: i64,
        keyframe: bool,
        data: &[u8],
        duration_ns: Option<u64>,
        discard_padding_ns: i64,
    ) -> Result<()> {
        self.inner.write_frame_with_discard_padding(track, pts_ns, keyframe, data, duration_ns, discard_padding_ns)
    }

    /// Write the Cues (into the reserve when they fit), the SeekHead and Duration.
    pub fn finish(self) -> Result<W> {
        self.inner.finish()
    }
}

/// Make a [`fastmkv`] edit with the safe write in place ([`crate::inplace`]), when it fits the
/// file as it is. An edit that would grow the file is refused with
/// [`inplace::Error::NeedsCopy`]: [`edit::Mkv::reseat`] makes a copy with room for it.
/// Why [`plan_and_write`] wrote nothing.
#[derive(Debug)]
pub(crate) enum Planned {
    /// The change does not fit the room: make it in a copy.
    NeedsCopy,
    InPlace(inplace::Error),
    Refused(fastmkv::Error),
}

/// Plan the staged changes and write them in place. `Ok(None)` when there is nothing to write.
pub(crate) fn plan_and_write(mkv: &fastmkv::Mkv) -> std::result::Result<Option<inplace::Method>, Planned> {
    progressive::guard_edit(&mkv.path, &mkv.survey.elements).map_err(|e| Planned::InPlace(e.into()))?;
    let plan = match mkv.plan() {
        Ok(p) => p,
        Err(e) if e.kind() == Some(fastmkv::Kind::NeedsReseat) => return Err(Planned::NeedsCopy),
        Err(e) => return Err(Planned::Refused(e)),
    };
    if plan.is_empty() {
        return Ok(None);
    }
    match write_locked(&plan) {
        Ok(m) => Ok(Some(m)),
        Err(inplace::Error::NeedsCopy) => Err(Planned::NeedsCopy),
        Err(e) => Err(Planned::InPlace(e)),
    }
}

pub fn write_plan(plan: &edit::Plan) -> std::result::Result<inplace::Method, inplace::Error> {
    let mut guard = inplace::begin(&plan.path)?;
    let survey = fastmkv::scan::survey(&mut guard).map_err(|e| inplace::Error::Patches(e.to_string()))?;
    progressive::guard_edit(&plan.path, &survey.elements)?;
    write_locked(plan)
}

fn write_locked(plan: &edit::Plan) -> std::result::Result<inplace::Method, inplace::Error> {
    if plan.new_len != plan.old_len {
        return Err(inplace::Error::NeedsCopy);
    }
    if std::fs::metadata(&plan.path)?.len() != plan.old_len {
        return Err(inplace::Error::Patches("the file is not the length the edit was planned for".into()));
    }
    let patches: Vec<inplace::Patch> = plan.patches.iter().map(|p| inplace::Patch::new(p.offset, p.bytes.clone())).collect();
    inplace::write_container(&plan.path, &patches)
}
