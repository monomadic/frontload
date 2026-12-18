//! Read-only Matroska inspection with a shared budget for headers and blocks.
use crate::scan::{self, Source};
use crate::{timing, Metadata, Result, Timing};
use std::fs::File;
use std::io;
use std::path::Path;

#[derive(Clone, Copy, Debug)]
pub struct Limits {
    /// Sum of requested range lengths, including overlapping windows.
    pub bytes: usize,
    /// Number of range requests (each normally one seek and one read).
    pub ranges: usize,
    /// Sample blocks only for timing fields absent from the headers.
    pub measure_missing: bool,
}

#[derive(Debug, Default, Clone, Copy)]
pub struct Usage {
    pub bytes: usize,
    pub ranges: usize,
}

#[derive(Debug)]
pub struct Inspection {
    /// Declared fields, including the original duration and per-track rate.
    pub metadata: Metadata,
    /// Only values inferred from blocks. Never overrides declared values.
    pub measured: Timing,
    pub usage: Usage,
}

struct Reader<F> {
    file: File,
    len: u64,
    limits: Limits,
    usage: Usage,
    cancelled: F,
    stopped: Option<io::ErrorKind>,
}

impl<F: FnMut() -> bool> Source for Reader<F> {
    fn file_len(&self) -> io::Result<u64> {
        Ok(self.len)
    }

    fn range(&mut self, offset: u64, len: usize) -> Result<Vec<u8>> {
        // The tolerant parser can skip malformed fields. Latch policy failures
        // so it can neither resume I/O nor report partial metadata as success.
        if self.stopped.is_none() {
            if (self.cancelled)() {
                self.stopped = Some(io::ErrorKind::Interrupted);
            } else if self.usage.ranges >= self.limits.ranges
                || len > self.limits.bytes - self.usage.bytes
            {
                self.stopped = Some(io::ErrorKind::QuotaExceeded);
            }
        }
        if let Some(kind) = self.stopped {
            return Err(io::Error::from(kind).into());
        }
        self.usage.bytes += len;
        self.usage.ranges += 1;
        self.file.range(offset, len)
    }
}

/// Open once and reuse the header walk for optional timing. Cancellation is
/// cooperative between ranges and cannot interrupt a blocked OS read.
/// Returns Interrupted on cancellation or QuotaExceeded on budget exhaustion.
pub fn inspect(
    path: &Path,
    limits: Limits,
    mut cancelled: impl FnMut() -> bool,
) -> Result<Inspection> {
    if cancelled() {
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    let file = File::open(path)?;
    let len = file.metadata()?.len();
    let mut reader = Reader {
        file,
        len,
        limits,
        usage: Usage::default(),
        cancelled,
        stopped: None,
    };
    let result = inspect_reader(&mut reader);
    match reader.stopped {
        Some(kind) => Err(io::Error::from(kind).into()),
        None => result,
    }
}

fn inspect_reader(reader: &mut Reader<impl FnMut() -> bool>) -> Result<Inspection> {
    let found = scan::locate(reader)?;
    let first = found.first_cluster;
    let (metadata, scale) = crate::metadata(reader, found)?;
    let mut measured = Timing::default();
    if reader.limits.measure_missing {
        let need_duration = metadata.duration.is_none();
        let need_rate = metadata.video().is_some_and(|v| v.frame_rate().is_none());
        if need_duration || need_rate {
            let timing = timing::from_blocks(
                reader,
                reader.len,
                first,
                scale,
                &metadata.tracks,
                need_duration,
            )?;
            measured.duration = timing.duration;
            if need_rate {
                measured.frame_rate = timing.frame_rate;
            }
        }
    }
    Ok(Inspection {
        metadata,
        measured,
        usage: reader.usage,
    })
}
