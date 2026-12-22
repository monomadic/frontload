//! Progressive movie inspection. Skip media, chunk offsets, sync and composition
//! tables. Sum stts runs and stsz sizes without allocating an entry per sample.
use super::{ByteSource, Error, File, Limits, Path, ReadStats, bounded, io, mp4};
use crate::mp4::boxes::header;
use frontload_containers::isobmff::{FourCc, video_description};
use std::ops::Range;

#[derive(Debug)]
pub struct MovieVideo {
    /// Movie carries a Frontload original-time marker.
    pub editable_trim: bool,
    /// Original sample description, including container colour and codec configuration separately.
    pub entry: mp4::SampleEntry,
    pub quicktime: bool,
    pub rotation: Option<u8>,
    /// Number of trak boxes, including non-video tracks.
    pub track_count: usize,
    pub movie_scale: u32,
    /// Raw track edits. Empty edits consume presentation time without consuming samples.
    pub edits: Vec<mp4::Edit>,
    pub track_duration: u64,
    pub media_scale: u32,
    pub media_duration: u64,
    pub samples: u32,
    pub sample_ticks: u64,
    pub sample_bytes: u64,
    pub usage: ReadStats,
}

impl MovieVideo {
    pub fn frame_rate(&self) -> f64 {
        self.samples as f64 * f64::from(self.media_scale) / self.sample_ticks as f64
    }
    pub fn media_seconds(&self) -> f64 {
        self.media_duration as f64 / f64::from(self.media_scale)
    }
    /// Video presentation on the movie clock, including gaps. This is not format duration.
    pub fn seconds(&self) -> f64 {
        let ticks: u128 = self.edits.iter().map(|e| u128::from(e.segment_duration)).sum();
        if ticks > 0 && self.movie_scale > 0 {
            return ticks as f64 / f64::from(self.movie_scale);
        }
        if self.track_duration > 0 && self.movie_scale > 0 {
            self.track_duration as f64 / f64::from(self.movie_scale)
        } else {
            self.media_duration as f64 / f64::from(self.media_scale)
        }
    }
}

/// Read the first video track. Callers should fall back for unsupported
/// layouts such as fragmented movies and multiple sample descriptions.
pub fn movie_video(path: &Path, limits: Limits, cancelled: impl Fn() -> bool) -> Result<MovieVideo, Error> {
    if cancelled() {
        return Err(io::Error::from(io::ErrorKind::Interrupted).into());
    }
    movie_video_source(&File::open(path)?, limits, cancelled)
}

pub fn movie_video_source(source: &impl ByteSource, limits: Limits, cancelled: impl Fn() -> bool) -> Result<MovieVideo, Error> {
    scan(source, limits, cancelled, None)
}

/// Read video and movie-level text with a single source, window and I/O budget.
/// Track names are deliberately excluded from format tags.
pub fn movie_metadata_source(source: &impl ByteSource, limits: Limits, cancelled: impl Fn() -> bool) -> Result<(MovieVideo, mp4::Metadata), Error> {
    let mut tags = mp4::Metadata::default();
    let video = scan(source, limits, cancelled, Some(&mut tags))?;
    Ok((video, tags))
}

fn scan(source: &impl ByteSource, limits: Limits, cancelled: impl Fn() -> bool, tags: Option<&mut mp4::Metadata>) -> Result<MovieVideo, Error> {
    let (mut video, usage) =
        bounded(source, limits, cancelled, |src| Reader { src, window: Vec::new(), base: 0, movie: 0..0, remaining: 4096 }.parse(tags))?;
    video.usage = usage;
    Ok(video)
}

type Span = Range<u64>;
fn unsupported() -> Error {
    Error::Mp4(mp4::Error::Unsupported("movie needs indexed inspection".into()))
}

struct Reader<'a, S> {
    src: &'a S,
    // Coalesce adjacent small reads on network drives, never across moov's end.
    window: Vec<u8>,
    base: u64,
    movie: Span,
    remaining: usize,
}

impl<S: ByteSource> Reader<'_, S> {
    fn bytes(&mut self, span: &Span, at: u64, n: usize) -> Result<&[u8], Error> {
        if at.saturating_add(n as u64) > span.end - span.start {
            return Err(unsupported());
        }
        let pos = span.start + at;
        if pos < self.base || pos - self.base + n as u64 > self.window.len() as u64 {
            self.base = pos;
            let len = if self.movie.contains(&pos) { n.max((self.movie.end - pos).min(32768) as usize) } else { n };
            self.window.resize(len, 0);
            self.src.read_at(pos, &mut self.window)?;
        }
        let i = (pos - self.base) as usize;
        Ok(&self.window[i..i + n])
    }
    fn u32(&mut self, span: &Span, at: u64) -> Result<u32, Error> {
        Ok(u32::from_be_bytes(self.bytes(span, at, 4)?.try_into().map_err(|_| unsupported())?))
    }
    fn next(&mut self, rest: &mut Span) -> Result<([u8; 4], Span), Error> {
        self.remaining = self.remaining.checked_sub(1).ok_or_else(unsupported)?;
        let n = if self.bytes(rest, 0, 8)?[..4] == 1u32.to_be_bytes() { 16 } else { 8 };
        let (kind, hl, size) = header(self.bytes(rest, 0, n)?, rest.end - rest.start).map_err(|_| unsupported())?;
        let start = rest.start + hl as u64;
        rest.start += size;
        Ok((kind, start..rest.start))
    }
    fn find(&mut self, mut rest: Span, id: &[u8; 4]) -> Result<Span, Error> {
        while !rest.is_empty() {
            let (kind, span) = self.next(&mut rest)?;
            if &kind == id {
                return Ok(span);
            }
        }
        Err(unsupported())
    }
    fn version(&mut self, span: &Span) -> Result<bool, Error> {
        match self.bytes(span, 0, 1)?[0] {
            0 => Ok(false),
            1 => Ok(true),
            _ => Err(unsupported()),
        }
    }
    fn duration(&mut self, span: &Span, at: u64, wide: bool) -> Result<u64, Error> {
        if wide {
            Ok(u64::from_be_bytes(self.bytes(span, at, 8)?.try_into().map_err(|_| unsupported())?))
        } else {
            Ok(u64::from(self.u32(span, at)?))
        }
    }
    fn parse(mut self, mut tags: Option<&mut mp4::Metadata>) -> Result<MovieVideo, Error> {
        let mut rest = 0..self.src.len();
        let mut quicktime = true;
        let mut movie = None;
        while !rest.is_empty() {
            let (kind, span) = self.next(&mut rest)?;
            match &kind {
                b"ftyp" => quicktime = self.bytes(&span, 0, 4)? == b"qt  ",
                b"moov" if movie.is_none() => movie = Some(span),
                b"moof" | b"moov" => return Err(unsupported()),
                _ => (),
            }
        }
        let mut rest = movie.ok_or(Error::Unrecognised)?;
        self.movie = rest.clone();
        let mut scale = None;
        let mut selected = None;
        let mut editable_trim = false;
        let mut track_count = 0;
        let mut text_left = 4 << 20;
        let mut tag_bytes = 2usize << 20;
        while !rest.is_empty() {
            let (kind, span) = self.next(&mut rest)?;
            match &kind {
                b"fltv" => editable_trim=true,
                b"mvex" | b"cmov" => return Err(unsupported()),
                b"mvhd" => {
                    let at = if self.version(&span)? { 20 } else { 12 };
                    scale = Some(self.u32(&span, at)?);
                }
                b"udta" | b"meta" => {
                    if let Some(tags) = tags.as_deref_mut() {
                        let n = usize::try_from(span.end - span.start).map_err(|_| unsupported())?;
                        tag_bytes = tag_bytes.checked_sub(n).ok_or_else(unsupported)?;
                        tags.append_movie_text(FourCc(kind), self.bytes(&span, 0, n)?, &mut text_left).map_err(Error::Mp4)?;
                    }
                }
                b"trak" => {
                    track_count += 1;
                    if selected.is_some() {
                        continue;
                    }
                    let media = self.find(span.clone(), b"mdia")?;
                    let handler = self.find(media.clone(), b"hdlr")?;
                    if self.bytes(&handler, 8, 4)? == b"vide" {
                        selected = Some((span, media));
                    }
                }
                _ => (),
            }
        }
        let (track, media) = selected.ok_or_else(unsupported)?;
        let mut children = track;
        let mut tk = None;
        let mut edits = None;
        while !children.is_empty() {
            let (kind, span) = self.next(&mut children)?;
            match &kind {
                b"tkhd" => tk = Some(span),
                b"edts" => {
                    let list = self.find(span, b"elst")?;
                    let len = list.end - list.start;
                    if edits.is_some() || len > 256 * 1024 {
                        return Err(unsupported());
                    }
                    edits = Some(frontload_containers::isobmff::edit_list(self.bytes(&list, 0, len as usize)?).map_err(Error::Mp4)?);
                }
                _ => (),
            }
        }
        let tk = tk.ok_or_else(unsupported)?;
        let wide = self.version(&tk)?;
        let track_duration = self.duration(&tk, if wide { 28 } else { 20 }, wide)?;
        let matrix = if wide { 52 } else { 40 };
        let mut signs = [0; 4];
        for (s, off) in signs.iter_mut().zip([0, 4, 12, 16]) {
            *s = (self.u32(&tk, matrix + off)? as i32).signum();
        }
        let rotation = match signs {
            [1, 0, 0, 1] => Some(0),
            [0, 1, -1, 0] => Some(1),
            [-1, 0, 0, -1] => Some(2),
            [0, -1, 1, 0] => Some(3),
            _ => None,
        };
        let md = self.find(media.clone(), b"mdhd")?;
        let wide = self.version(&md)?;
        let at = if wide { 20 } else { 12 };
        let media_scale = self.u32(&md, at)?;
        let media_duration = self.duration(&md, at + 4, wide)?;
        let minf = self.find(media, b"minf")?;
        let mut table = self.find(minf, b"stbl")?;
        let (mut desc, mut timing, mut sizes) = (None, None, None);
        while !table.is_empty() {
            let (kind, span) = self.next(&mut table)?;
            match &kind {
                b"stsd" => desc = Some(span),
                b"stts" => timing = Some(span),
                b"stsz" => sizes = Some(span),
                _ => (),
            }
        }
        let mut desc = desc.ok_or_else(unsupported)?;
        if self.u32(&desc, 4)? != 1 {
            return Err(unsupported());
        }
        desc.start += 8;
        let (format, span) = self.next(&mut desc)?;
        let len = span.end - span.start;
        if len > 4 << 20 || !desc.is_empty() {
            return Err(unsupported());
        }
        let entry = video_description(FourCc(format), self.bytes(&span, 0, len as usize)?, quicktime).map_err(Error::Mp4)?;
        let sizes = sizes.ok_or_else(unsupported)?;
        let fixed = u64::from(self.u32(&sizes, 4)?);
        let samples = self.u32(&sizes, 8)?;
        let timing = timing.ok_or_else(unsupported)?;
        let runs = u64::from(self.u32(&timing, 4)?);
        let mut count = 0u64;
        let mut sample_ticks = 0u64;
        for i in 0..runs {
            let n = u64::from(self.u32(&timing, 8 + i * 8)?);
            count += n;
            if count > u64::from(samples) {
                return Err(unsupported());
            }
            sample_ticks += n * u64::from(self.u32(&timing, 12 + i * 8)?);
        }
        if count != u64::from(samples) || sample_ticks == 0 || media_duration == 0 || media_scale == 0 {
            return Err(unsupported());
        }
        let mut sample_bytes = fixed * count;
        if fixed == 0 {
            for i in 0..count {
                sample_bytes += u64::from(self.u32(&sizes, 12 + i * 4)?);
            }
        }
        Ok(MovieVideo {
            editable_trim,
            entry,
            quicktime,
            rotation,
            track_count,
            movie_scale: scale.ok_or_else(unsupported)?,
            edits: edits.unwrap_or_default(),
            track_duration,
            media_scale,
            media_duration,
            samples,
            sample_ticks,
            sample_bytes,
            usage: ReadStats::default(),
        })
    }
}
