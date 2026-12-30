//! MP4 and MOV: reading, and a writer that puts the `moov` at the front in reserved space.
//! Fragmented MP4 is never written.

use std::io::{Read, Seek, Write};

pub use frontload_containers::isobmff::{
    Brand, Chapter, CodecConfig, Edit, Error, Metadata, Mp4File, Result, Sample, SampleEntry, TimecodeConfig, Track, TrackConfig, TrackKind,
    WriteSample, WriterOptions, open,
};

use frontload_containers::isobmff::Mp4Writer;

#[path = "mp4_boxes.rs"]
pub(crate) mod boxes;
/// Lossless copy with the `moov` at the front and spare room after it.
#[path = "mp4_copy.rs"]
pub mod copy;
#[path = "mp4_edit.rs"]
pub(crate) mod edit;
#[path = "mp4_headers.rs"]
pub(crate) mod headers;
pub use headers::{Layout, MovieTimes, layout, movie_times};

/// Structural checks of finished MP4/MOV output: [`moover`].
pub use moover as validate;

/// Write `mdta` keys (Apple's `moov/meta` or ffmpeg's `moov/udta/meta`) with each key and its
/// item kept together: [`mp4tags`], from tagform.
pub use mp4tags as tags;

/// Bytes of sample table allowed per sample: `stsz` (4), `stts` (8), `ctts` (8), `stss` (4) and a
/// 64-bit chunk offset (8), as if no two samples shared an entry. Real tables are smaller, so a
/// reserve sized with this always holds the `moov`, and what is left stays free for metadata.
pub const BYTES_PER_SAMPLE: u64 = 32;

/// Room for the boxes of one track that do not grow with its samples.
const TRACK_HEADER_BYTES: u64 = 4096;

/// Room for metadata left in the reserve by default.
pub const DEFAULT_METADATA_ROOM: u64 = 64 * 1024;

/// What the writer is told about the file ahead of time, to size the `moov` reserve.
#[derive(Clone, Copy, Debug)]
pub struct Plan {
    /// Samples expected across all tracks: video frames plus audio frames (packets).
    pub expected_samples: u64,
    /// Tracks expected, including timecode and chapter tracks.
    pub tracks: u64,
    /// Room for metadata on top of the `moov`.
    pub metadata_room: u64,
}

impl Plan {
    /// A plan for `expected_samples` over `tracks`, with the default metadata room.
    pub fn new(expected_samples: u64, tracks: u64) -> Self {
        Self { expected_samples, tracks, metadata_room: DEFAULT_METADATA_ROOM }
    }
}

/// Bytes to reserve for the `moov` and the `free` box after it.
pub fn moov_reserve_for(plan: &Plan) -> u64 {
    plan.expected_samples
        .saturating_mul(BYTES_PER_SAMPLE)
        .saturating_add(plan.tracks.max(1).saturating_add(1).saturating_mul(TRACK_HEADER_BYTES))
        .saturating_add(plan.metadata_room)
}

/// A progressive MP4/MOV writer with the `moov` reserved at the front.
pub struct Writer<W: Read + Write + Seek> {
    inner: Mp4Writer<W>,
}

impl<W: Read + Write + Seek> Writer<W> {
    /// Start a file. The reserve is the larger of `opts.reserve_moov` and what `plan` needs.
    pub fn new(w: W, mut opts: WriterOptions, plan: Plan) -> Result<Self> {
        opts.reserve_moov = opts.reserve_moov.max(moov_reserve_for(&plan));
        Ok(Self { inner: Mp4Writer::new(w, opts)? })
    }

    /// Set the creation time; see [`Mp4Writer::set_creation_time`].
    pub fn set_creation_time(&mut self, created: Option<u64>) {
        self.inner.set_creation_time(created);
    }

    /// Add a track; see [`Mp4Writer::add_track`].
    pub fn add_track(&mut self, cfg: TrackConfig) -> Result<usize> {
        self.inner.add_track(cfg)
    }

    /// Replace a track's sample entry; see [`Mp4Writer::set_sample_entry`].
    pub fn set_sample_entry(&mut self, track: usize, entry: SampleEntry) -> Result<()> {
        self.inner.set_sample_entry(track, entry)
    }

    /// Add a timecode track; see [`Mp4Writer::add_timecode_track`].
    pub fn add_timecode_track(&mut self, video_track: usize, tc: TimecodeConfig, start_frame: u32) -> Result<usize> {
        self.inner.add_timecode_track(video_track, tc, start_frame)
    }

    /// Add one sample; see [`Mp4Writer::write_sample`].
    pub fn write_sample(&mut self, track: usize, s: WriteSample) -> Result<()> {
        self.inner.write_sample(track, s)
    }

    /// Finish with the `moov` at the front: in the reserve with a `free` box after it when it
    /// fits, which it does when the plan held. If more samples came than planned, the media is
    /// shifted to put the `moov` in front anyway, which is slow on a large file.
    pub fn finish(self) -> Result<W> {
        self.inner.finish_faststart()
    }
}
