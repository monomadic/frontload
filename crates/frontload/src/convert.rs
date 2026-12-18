//! Conversion between Matroska and MP4/MOV.
//!
//! The packets are moved, never re-encoded: every video and audio packet in the new file has the
//! same bytes as in the old one, and the conversion checks it before it keeps the result. What
//! both formats can say is translated: codec configuration, timing, language, track names, text
//! tags, the flat list of chapters, and text subtitles (which become the target's text track).
//!
//! What the target has no place for goes to a sidecar beside the new file, named after it:
//!
//! - a track the target cannot hold, in a file of its own: `film.3.eng.mka` for a Vorbis track,
//!   `film.4.eng.sup` for PGS subtitles;
//! - the original subtitles, when translating them lost styling: `film.2.eng.ass`;
//! - everything else Matroska holds that MP4 has no room for, attachments and fonts, chapter
//!   editions and nesting, targeted or nested tags, in `film.extra.mkv`, as the original elements
//!   byte for byte.
//!
//! The [`Report`] lists every track and what happened to it, and every sidecar written.

use std::fs::{self, File};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};

use craft_media::isobmff::{
    self, Av1Config, AvcConfig, Brand, CodecConfig, ColorInfo, Edit, FlacConfig, FourCc, HevcConfig, MasteringDisplay, Mp4Writer, OpusConfig,
    PcmConfig, SampleEntry, TrackConfig, VpcConfig, WriteSample, WriterOptions,
};
use craft_media::matroska::{self, Codec, MkvFile, MkvWriter, MuxOptions, TrackKind, TrackSpec};

use crate::subtitles::{self, Format};
use crate::tags::{self, Change, Names, Scope, System, Value};

/// The container to write.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Target {
    Mp4,
    Mov,
    Mkv,
}

impl Target {
    /// The target its extension names: `mp4`, `m4v`, `m4a`, `mov`, `mkv`, `mka`, `mks`, `webm`.
    pub fn from_path(path: &Path) -> Option<Target> {
        match path.extension()?.to_str()?.to_ascii_lowercase().as_str() {
            "mp4" | "m4v" | "m4a" => Some(Target::Mp4),
            "mov" | "qt" => Some(Target::Mov),
            "mkv" | "mka" | "mks" | "webm" => Some(Target::Mkv),
            _ => None,
        }
    }
}

/// How to convert.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Options {
    /// The container to write; `None` takes it from the destination's extension.
    pub target: Option<Target>,
    /// Write sidecars for what the target cannot hold. When off, such tracks and data are left
    /// out, and the report still names them.
    pub sidecars: bool,
}

impl Default for Options {
    fn default() -> Self {
        Options { target: None, sidecars: true }
    }
}

/// What became of one track of the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum Outcome {
    /// The same packets in the new file.
    Moved,
    /// Translated to another form the target holds: text subtitles become `tx3g` in MP4 and
    /// `S_TEXT/UTF8` in Matroska. `sidecar` is the original, when translating lost something.
    Translated { to: String, sidecar: Option<PathBuf> },
    /// The target cannot hold it: written to a sidecar of its own.
    Sidecar(PathBuf),
    /// The target cannot hold it and sidecars were turned off, or it is held another way (an
    /// MP4 chapter track becomes Matroska chapters).
    Left { why: String },
}

/// One track of the source.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TrackReport {
    /// The track's place among the source's tracks, from 0.
    pub index: usize,
    /// `video`, `audio`, `subtitle` and so on.
    pub kind: String,
    /// The codec, as the source names it (`V_MPEG4/ISO/AVC`, `avc1`).
    pub codec: String,
    pub outcome: Outcome,
}

/// What [`convert`] did.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct Report {
    pub tracks: Vec<TrackReport>,
    /// Every sidecar written, the per-track ones included.
    pub sidecars: Vec<PathBuf>,
    /// Tags translated, and tags carried in the extra sidecar (or left out without one).
    pub tags_translated: usize,
    pub tags_carried: usize,
    /// Chapters translated to the flat list the target holds.
    pub chapters: usize,
    /// Anything else worth knowing, such as a flag the target has no place for.
    pub notes: Vec<String>,
}

#[derive(Debug)]
pub enum Error {
    Io(io::Error),
    /// The source is neither Matroska nor MP4/MOV, the target is unknown, or the destination
    /// exists.
    Unsupported(String),
    /// The source could not be read.
    Read(String),
    /// Writing the new file failed.
    Write(String),
    /// The new file does not hold the same packets; it was deleted.
    NotLossless(String),
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Error::Io(e) => write!(f, "{e}"),
            Error::Unsupported(s) => write!(f, "cannot convert: {s}"),
            Error::Read(s) => write!(f, "cannot read the source: {s}"),
            Error::Write(s) => write!(f, "cannot write the new file: {s}"),
            Error::NotLossless(s) => write!(f, "the new file lost packets, so it was deleted: {s}"),
        }
    }
}

impl std::error::Error for Error {}

impl From<io::Error> for Error {
    fn from(e: io::Error) -> Self {
        Error::Io(e)
    }
}

pub type Result<T> = std::result::Result<T, Error>;

fn is_matroska(path: &Path) -> Result<bool> {
    use std::io::Read;
    let mut head = [0u8; 4];
    let n = File::open(path)?.read(&mut head)?;
    Ok(n == 4 && head == [0x1A, 0x45, 0xDF, 0xA3])
}

/// Convert the file at `src` to a new file at `dst`, which must not exist.
pub fn convert(src: &Path, dst: &Path, opts: &Options) -> Result<Report> {
    let target = opts
        .target
        .or_else(|| Target::from_path(dst))
        .ok_or_else(|| Error::Unsupported(format!("no container has the extension of {}", dst.display())))?;
    if dst.exists() {
        return Err(Error::Unsupported(format!("{} exists", dst.display())));
    }
    let from_mkv = is_matroska(src)?;
    match (from_mkv, target) {
        (true, Target::Mp4 | Target::Mov) => mkv_to_mp4(src, dst, target == Target::Mov, opts),
        (false, Target::Mkv) => mp4_to_mkv(src, dst, opts),
        (true, Target::Mkv) | (false, Target::Mp4 | Target::Mov) => {
            Err(Error::Unsupported("the source is already in that container: copy it with mkv::copy or mp4::copy".into()))
        }
    }
}

// ---- Shared -----------------------------------------------------------------------------------

/// `film.mp4` → `film.<middle>.<ext>` beside it.
fn sidecar_path(dst: &Path, middle: &str, ext: &str) -> PathBuf {
    let stem = dst.file_stem().map(|s| s.to_string_lossy().into_owned()).unwrap_or_default();
    dst.with_file_name(format!("{stem}.{middle}.{ext}"))
}

fn temp_beside(dst: &Path, what: &str) -> PathBuf {
    let name = dst.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default();
    dst.with_file_name(format!(".{name}.frontload-{what}"))
}

/// Delete `paths` on the way out of a failed conversion.
struct Cleanup(Vec<PathBuf>);

impl Cleanup {
    fn keep(mut self) {
        self.0.clear();
    }
}

impl Drop for Cleanup {
    fn drop(&mut self) {
        for p in &self.0 {
            let _ = fs::remove_file(p);
        }
    }
}

/// A language code the target accepts: three lower-case letters, else `und`.
fn iso639(lang: &str) -> String {
    let l = lang.trim();
    if l.len() == 3 && l.bytes().all(|b| b.is_ascii_lowercase()) { l.to_string() } else { "und".into() }
}

/// Every video and audio packet of `moved` source tracks must be in the new file, in order, with
/// the same bytes and key frame flags.
fn check_packets(src: &Path, dst: &Path, moved: &[(usize, usize)]) -> Result<()> {
    let a = crate::verify::packets(src).map_err(|e| Error::Read(e.to_string()))?;
    let b = crate::verify::packets(dst).map_err(|e| Error::Write(e.to_string()))?;
    for &(i, j) in moved {
        let (Some(x), Some(y)) = (a.get(i), b.get(j)) else { return Err(Error::NotLossless(format!("track {i} is missing"))) };
        if x.packets.len() != y.packets.len() {
            return Err(Error::NotLossless(format!("track {i} has {} packets, the new file {}", x.packets.len(), y.packets.len())));
        }
        if let Some(n) = x.packets.iter().zip(&y.packets).position(|(p, q)| p.hash != q.hash || p.size != q.size || p.keyframe != q.keyframe) {
            return Err(Error::NotLossless(format!("packet {n} of track {i} differs")));
        }
    }
    Ok(())
}

/// A big-endian bit writer for configuration records.
#[derive(Default)]
struct Bits {
    out: Vec<u8>,
    n: u32,
}

impl Bits {
    fn put(&mut self, v: u32, width: u32) {
        for i in (0..width).rev() {
            if self.n.is_multiple_of(8) {
                self.out.push(0);
            }
            if (v >> i) & 1 == 1 {
                let last = self.out.len() - 1;
                self.out[last] |= 0x80 >> (self.n % 8);
            }
            self.n += 1;
        }
    }
}

/// A big-endian bit reader.
struct Reader<'a> {
    b: &'a [u8],
    n: usize,
}

impl Reader<'_> {
    fn get(&mut self, width: usize) -> Option<u32> {
        let mut v = 0;
        for _ in 0..width {
            let byte = *self.b.get(self.n / 8)?;
            v = v << 1 | u32::from((byte >> (7 - self.n % 8)) & 1);
            self.n += 1;
        }
        Some(v)
    }
}

/// The `dac3` payload for an AC-3 stream, from its first frame.
fn dac3(frame: &[u8]) -> Option<Vec<u8>> {
    if frame.get(..2)? != [0x0B, 0x77] {
        return None;
    }
    let mut r = Reader { b: frame, n: 32 };
    let fscod = r.get(2)?;
    let frmsizecod = r.get(6)?;
    let bsid = r.get(5)?;
    let bsmod = r.get(3)?;
    let acmod = r.get(3)?;
    if acmod & 1 == 1 && acmod != 1 {
        r.get(2)?;
    }
    if acmod & 4 != 0 {
        r.get(2)?;
    }
    if acmod == 2 {
        r.get(2)?;
    }
    let lfeon = r.get(1)?;
    let mut w = Bits::default();
    for (v, n) in [(fscod, 2), (bsid, 5), (bsmod, 3), (acmod, 3), (lfeon, 1), (frmsizecod >> 1, 5), (0, 5)] {
        w.put(v, n);
    }
    Some(w.out)
}

/// The `dec3` payload for an E-AC-3 stream of one independent substream, from its first packet.
/// `None` for a packet with dependent substreams, whose channel locations this does not read.
fn dec3(packet: &[u8]) -> Option<Vec<u8>> {
    if packet.get(..2)? != [0x0B, 0x77] {
        return None;
    }
    let mut r = Reader { b: packet, n: 16 };
    let _strmtyp = r.get(2)?;
    let _substream = r.get(3)?;
    let frmsiz = r.get(11)?;
    let fscod = r.get(2)?;
    let (rate, blocks) = if fscod == 3 {
        let fscod2 = r.get(2)?;
        ([24000, 22050, 16000].get(fscod2 as usize).copied()?, 6)
    } else {
        let numblkscod = r.get(2)?;
        ([48000, 44100, 32000][fscod as usize], [1, 2, 3, 6][numblkscod as usize])
    };
    let acmod = r.get(3)?;
    let lfeon = r.get(1)?;
    let bsid = r.get(5)?;
    let bytes = (frmsiz as usize + 1) * 2;
    if packet.len() > bytes {
        return None;
    }
    let data_rate = (bytes as u64 * 8 * rate / (256 * blocks) / 1000) as u32;
    let mut w = Bits::default();
    for (v, n) in [(data_rate, 13), (0, 3), (fscod, 2), (bsid, 5), (0, 1), (0, 1), (0, 3), (acmod, 3), (lfeon, 1), (0, 3), (0, 4), (0, 1)] {
        w.put(v, n);
    }
    Some(w.out)
}

// ---- Matroska to MP4 --------------------------------------------------------------------------

/// The MP4 sample entry for a Matroska track, or why there is none.
fn mp4_entry(t: &matroska::Track, first: Option<&[u8]>) -> std::result::Result<SampleEntry, String> {
    let (w, h) = t.video.as_ref().map_or((0, 0), |v| (v.pixel_width.min(65535) as u16, v.pixel_height.min(65535) as u16));
    let (rate, channels, bits) =
        t.audio.as_ref().map_or((0.0, 0, 16), |a| (a.sampling_frequency, a.channels as u32, a.bit_depth.unwrap_or(16) as u16));
    let bad = |what: &str, e: &dyn std::fmt::Display| format!("its {what} does not parse: {e}");
    let mut e = match &t.codec {
        Codec::Avc { avcc } => SampleEntry::avc(AvcConfig::parse(avcc).map_err(|e| bad("avcC", &e))?, w, h),
        Codec::Hevc { hvcc } => {
            let cfg = HevcConfig::parse(hvcc).map_err(|e| bad("hvcC", &e))?;
            let inband = cfg.vps().is_empty() || cfg.sps().is_empty() || cfg.pps().is_empty();
            let mut e = SampleEntry::hevc(cfg, w, h);
            if inband {
                e.format = FourCc(*b"hev1");
            }
            e
        }
        Codec::Av1 { av1c } => SampleEntry::av1(Av1Config::parse(av1c).map_err(|e| bad("av1C", &e))?, w, h),
        Codec::Vp9 { private } => {
            let f = matroska::vp9_features(private);
            let c = t.video.as_ref().and_then(|v| v.color.clone()).unwrap_or_default();
            let profile = if private.is_empty() { first.and_then(|b| b.first()).map_or(0, |b| ((b >> 5) & 1) | ((b >> 4) & 2)) } else { f.profile };
            let cfg = VpcConfig {
                profile,
                level: f.level,
                bit_depth: if private.is_empty() && profile >= 2 { 10 } else { f.bit_depth },
                chroma_subsampling: f.chroma_subsampling,
                full_range: c.full_range(),
                colour_primaries: c.primaries.unwrap_or(2) as u8,
                transfer_characteristics: c.transfer_characteristics.unwrap_or(2) as u8,
                matrix_coefficients: c.matrix_coefficients.unwrap_or(2) as u8,
                codec_init: Vec::new(),
            };
            SampleEntry::video(FourCc(*b"vp09"), CodecConfig::Vp9(cfg), w, h)
        }
        Codec::ProRes { fourcc } => SampleEntry::prores(FourCc(fourcc.unwrap_or(*b"apcn")), w, h),
        Codec::Mjpeg => SampleEntry::jpeg(w, h),
        Codec::Apv { apvc } => SampleEntry::apv(isobmff::ApvConfig::parse(apvc).map_err(|e| bad("apvC", &e))?, w, h),
        Codec::Aac { asc } => SampleEntry::aac(asc.clone(), channels, rate as u32),
        Codec::Opus { head } => {
            let h = head.get(8..19).ok_or("its OpusHead is cut short")?;
            let cfg = OpusConfig {
                output_channels: h[1],
                pre_skip: u16::from_le_bytes([h[2], h[3]]),
                input_sample_rate: u32::from_le_bytes([h[4], h[5], h[6], h[7]]),
                output_gain: i16::from_le_bytes([h[8], h[9]]),
                channel_mapping_family: h[10],
                channel_mapping: head.get(19..).unwrap_or_default().to_vec(),
            };
            SampleEntry::audio(FourCc(*b"Opus"), CodecConfig::Opus(cfg), channels, 48000.0, 16)
        }
        Codec::Flac { private } => {
            let mut full = vec![0; 4];
            full.extend_from_slice(private.get(4..).ok_or("its FLAC header is cut short")?);
            let cfg = FlacConfig::parse(&full).map_err(|e| bad("FLAC header", &e))?;
            let (c, r, b) = (u32::from(cfg.channels), f64::from(cfg.sample_rate), u16::from(cfg.bits_per_sample));
            SampleEntry::audio(FourCc(*b"fLaC"), CodecConfig::Flac(cfg), c, r, b)
        }
        Codec::Mp3 | Codec::Mp2 => SampleEntry::audio(FourCc(*b"mp4a"), CodecConfig::Mp3, channels, rate, 16),
        Codec::Pcm { float, big_endian, bits } => SampleEntry::pcm(PcmConfig {
            bits: *bits,
            float: *float,
            big_endian: *big_endian,
            signed: *float || *bits > 8,
            channels,
            sample_rate: rate,
        }),
        Codec::Ac3 => {
            let d = first.and_then(dac3).ok_or("its first frame is not an AC-3 frame")?;
            SampleEntry::audio(FourCc(*b"ac-3"), CodecConfig::Ac3 { dac3: d }, channels, rate, 16)
        }
        Codec::Eac3 => {
            let d = first.and_then(dec3).ok_or("it has dependent substreams, whose layout is not read yet")?;
            SampleEntry::audio(FourCc(*b"ec-3"), CodecConfig::Eac3 { dec3: d }, channels, rate, 16)
        }
        Codec::Other(id) if id == "V_MPEG4/ISO/ASP" || id == "V_MPEG4/ISO/SP" || id == "V_MPEG4/ISO/AP" => {
            SampleEntry::video(FourCc(*b"mp4v"), CodecConfig::Unknown { fourcc: FourCc(*b"mp4v"), raw: mp4v_payload(w, h, &t.codec_private) }, w, h)
        }
        other => return Err(format!("MP4 has no place for {}", other.name())),
    };
    let _ = bits;
    if let (Some(v), Some(info)) = (e.video.as_mut(), t.video.as_ref()) {
        if let Some(c) = &info.color {
            if c.primaries.is_some() || c.transfer_characteristics.is_some() || c.matrix_coefficients.is_some() {
                v.color = Some(ColorInfo::Nclx {
                    primaries: c.primaries.unwrap_or(2) as u16,
                    transfer: c.transfer_characteristics.unwrap_or(2) as u16,
                    matrix: c.matrix_coefficients.unwrap_or(2) as u16,
                    full_range: c.full_range(),
                });
            }
            if let (Some(cll), Some(fall)) = (c.max_cll, c.max_fall) {
                v.content_light = Some((cll.min(65535) as u16, fall.min(65535) as u16));
            }
            if let Some(m) = &c.mastering {
                let q = |x: f64| (x * 50000.0).round() as u16;
                v.mastering_display = Some(MasteringDisplay {
                    primaries: [
                        (q(m.primaries[1].0), q(m.primaries[1].1)),
                        (q(m.primaries[2].0), q(m.primaries[2].1)),
                        (q(m.primaries[0].0), q(m.primaries[0].1)),
                    ],
                    white_point: (q(m.white_point.0), q(m.white_point.1)),
                    max_luminance: (m.luminance_max * 10000.0).round() as u32,
                    min_luminance: (m.luminance_min * 10000.0).round() as u32,
                });
            }
        }
        if let (Some(dw), Some(dh)) = (info.display_width, info.display_height)
            && info.display_unit == 0
            && info.pixel_width > 0
            && info.pixel_height > 0
        {
            // Pixel aspect = display aspect / storage aspect.
            let (num, den) = (u64::from(dw) * u64::from(info.pixel_height), u64::from(dh) * u64::from(info.pixel_width));
            if num != den {
                let g = gcd(num, den);
                v.pixel_aspect = Some(((num / g) as u32, (den / g) as u32));
            }
        }
    }
    Ok(e)
}

/// An MPEG-4 descriptor: tag, then a length in 7-bit groups.
fn descriptor(tag: u8, body: &[u8]) -> Vec<u8> {
    let n = body.len() as u32;
    let mut out = vec![tag, 0x80 | (n >> 21) as u8 & 0x7F, 0x80 | (n >> 14) as u8 & 0x7F, 0x80 | (n >> 7) as u8 & 0x7F, n as u8 & 0x7F];
    out.extend_from_slice(body);
    out
}

/// The payload of an `mp4v` sample entry: the visual fields, then an `esds` naming MPEG-4
/// Visual with `dsi` as its decoder configuration.
fn mp4v_payload(w: u16, h: u16, dsi: &[u8]) -> Vec<u8> {
    let mut p = vec![0; 6];
    p.extend(1u16.to_be_bytes());
    p.extend([0; 16]);
    p.extend(w.to_be_bytes());
    p.extend(h.to_be_bytes());
    p.extend(0x0048_0000u32.to_be_bytes());
    p.extend(0x0048_0000u32.to_be_bytes());
    p.extend([0; 4]);
    p.extend(1u16.to_be_bytes());
    p.extend([0; 32]);
    p.extend(0x18u16.to_be_bytes());
    p.extend((-1i16).to_be_bytes());
    let mut dc = vec![0x20, 0x11, 0, 0, 0];
    dc.extend([0; 8]);
    if !dsi.is_empty() {
        dc.extend(descriptor(5, dsi));
    }
    let mut es = vec![0, 1, 0];
    es.extend(descriptor(4, &dc));
    es.extend(descriptor(6, &[2]));
    let mut esds = vec![0; 4];
    esds.extend(descriptor(3, &es));
    p.extend(((esds.len() + 8) as u32).to_be_bytes());
    p.extend(b"esds");
    p.extend(esds);
    p
}

/// From an `esds` payload: the object type and the decoder configuration.
fn esds_config(esds: &[u8]) -> Option<(u8, Vec<u8>)> {
    fn walk(b: &[u8], want: u8) -> Option<&[u8]> {
        let mut at = 0;
        while at < b.len() {
            let tag = b[at];
            let mut n = 0usize;
            let mut i = at + 1;
            loop {
                let c = *b.get(i)?;
                n = n << 7 | usize::from(c & 0x7F);
                i += 1;
                if c & 0x80 == 0 {
                    break;
                }
            }
            let body = b.get(i..i + n)?;
            if tag == want {
                return Some(body);
            }
            at = i + n;
        }
        None
    }
    let es = walk(esds.get(4..)?, 3)?;
    let flags = *es.get(2)?;
    let mut at = 3 + if flags & 0x80 != 0 { 2 } else { 0 };
    if flags & 0x40 != 0 {
        at += 1 + usize::from(*es.get(at)?);
    }
    if flags & 0x20 != 0 {
        at += 2;
    }
    let dc = walk(es.get(at..)?, 4)?;
    let dsi = walk(dc.get(13..)?, 5).map(<[u8]>::to_vec).unwrap_or_default();
    Some((*dc.first()?, dsi))
}

fn gcd(mut a: u64, mut b: u64) -> u64 {
    while b != 0 {
        (a, b) = (b, a % b);
    }
    a.max(1)
}

/// Decode times, composition offsets and durations for samples given in decode order with these
/// presentation times, and the edit that shows them from the first presentation time.
struct Timing {
    dts: Vec<i64>,
    offsets: Vec<i32>,
    durations: Vec<u32>,
    first_pts: i64,
    /// Media time of the first sample shown.
    shift: i64,
    /// From the first presentation time to the end of the last frame shown.
    shown: i64,
}

fn timing(pts: &[i64], stated: &[u64], fallback: u64) -> Timing {
    let mut sorted = pts.to_vec();
    sorted.sort_unstable();
    let first_pts = sorted.first().copied().unwrap_or(0);
    let dts: Vec<i64> = sorted.iter().map(|p| p - first_pts).collect();
    let shift = pts.iter().zip(&dts).map(|(p, d)| d - (p - first_pts)).max().unwrap_or(0).max(0);
    let offsets = pts.iter().zip(&dts).map(|(p, d)| (p - first_pts + shift - d) as i32).collect();
    let mut durations: Vec<u32> = dts.windows(2).map(|w| (w[1] - w[0]) as u32).collect();
    if !pts.is_empty() {
        let last =
            stated.last().copied().filter(|d| *d > 0).unwrap_or(if fallback > 0 { fallback } else { durations.last().copied().map_or(0, u64::from) });
        durations.push(last as u32);
    }
    let shown = sorted.last().map_or(0, |l| l - first_pts + i64::from(durations.last().copied().unwrap_or(0)));
    Timing { dts, offsets, durations, first_pts, shift, shown }
}

/// One planned MP4 track: the source track, its config and the timing of its samples.
struct Planned {
    source: usize,
    cfg: TrackConfig,
    timing: Timing,
}

fn mkv_to_mp4(src: &Path, dst: &Path, mov: bool, opts: &Options) -> Result<Report> {
    let f = File::open(src)?;
    let mkv = matroska::open(&f).map_err(|e| Error::Read(e.to_string()))?;
    let tick_ns = mkv.info.timestamp_scale.max(1);
    // Ticks per second of a timescale that holds every Matroska timestamp exactly.
    let g = gcd(tick_ns, 1_000_000_000);
    let movie_ts = (1_000_000_000 / g) as u32;
    let mut report = Report::default();
    let mut cleanup = Cleanup(Vec::new());
    let mut planned: Vec<Planned> = Vec::new();
    let mut subtitle_tracks = Vec::new();
    for (i, t) in mkv.tracks.iter().enumerate() {
        let kind = format!("{:?}", t.kind).to_lowercase();
        let codec = t.codec_id.clone();
        if t.kind == TrackKind::Subtitle {
            subtitle_tracks.push(i);
            continue;
        }
        let first = if t.samples.is_empty() { None } else { mkv.read_sample(&f, i, 0).ok() };
        let entry = if !t.frames_readable() {
            Err("its frames are compressed or encrypted".to_string())
        } else if !matches!(t.kind, TrackKind::Video | TrackKind::Audio) {
            Err("MP4 has no place for it".to_string())
        } else {
            mp4_entry(t, first.as_deref())
        };
        let entry = match entry {
            Ok(e) => e,
            Err(why) => {
                let outcome = mkv_track_sidecar(&mkv, &f, i, dst, opts, &mut report, &mut cleanup, why)?;
                report.tracks.push(TrackReport { index: i, kind, codec, outcome });
                continue;
            }
        };
        let pcm = matches!(t.codec, Codec::Pcm { .. });
        let media_ts = if pcm { t.audio.as_ref().map_or(movie_ts, |a| a.sampling_frequency as u32) } else { movie_ts };
        // Source ticks to media ticks: tick_ns / g ticks of the movie timescale each.
        let scale = if pcm { (tick_ns * u64::from(media_ts), 1_000_000_000) } else { (tick_ns / g, 1) };
        let conv = |v: i64| (i128::from(v) * i128::from(scale.0) / i128::from(scale.1)) as i64;
        let pts: Vec<i64> = t.samples.iter().map(|s| conv(s.pts)).collect();
        let stated: Vec<u64> = t.samples.iter().map(|s| conv(s.duration as i64) as u64).collect();
        let fallback = t.default_duration_ns.map_or(0, |d| conv((d / tick_ns) as i64) as u64);
        let timing = timing(&pts, &stated, fallback);
        let mut cfg = TrackConfig::new(entry, media_ts);
        cfg.language = iso639(&t.language);
        cfg.name = (!t.name.is_empty()).then(|| t.name.clone());
        if matches!(t.codec, Codec::Aac { .. }) {
            cfg.roll_distance = Some(-1);
        }
        if timing.first_pts != 0 || timing.shift != 0 {
            let to_movie = |v: i64| (i128::from(v) * i128::from(movie_ts) / i128::from(media_ts.max(1))) as u64;
            if timing.first_pts > 0 {
                cfg.edits.push(Edit { segment_duration: to_movie(timing.first_pts), media_time: -1, media_rate: 0x1_0000 });
            }
            let media_time = timing.shift + (-timing.first_pts).max(0);
            let hidden = (-timing.first_pts).max(0);
            cfg.edits.push(Edit { segment_duration: to_movie(timing.shown - hidden).max(1), media_time, media_rate: 0x1_0000 });
        }
        if t.forced {
            report.notes.push(format!("track {i} is forced, which MP4 cannot say"));
        }
        planned.push(Planned { source: i, cfg, timing });
        report.tracks.push(TrackReport { index: i, kind, codec, outcome: Outcome::Moved });
    }
    if planned.is_empty() {
        return Err(Error::Unsupported("no track of the source can go into MP4".into()));
    }

    // Write the media, interleaved in half-second runs, to a file beside the destination, then
    // copy it into the policy layout.
    let tmp = temp_beside(dst, "convert");
    let _ = fs::remove_file(&tmp);
    cleanup.0.push(tmp.clone());
    let mut wopts = WriterOptions::new(if mov { Brand::Mov } else { Brand::Mp4 });
    wopts.movie_timescale = movie_ts;
    let mut w = Mp4Writer::new(BufWriter::with_capacity(1 << 20, File::create_new(&tmp)?), wopts).map_err(|e| Error::Write(e.to_string()))?;
    let mut ids = Vec::new();
    for p in &planned {
        ids.push(w.add_track(p.cfg.clone()).map_err(|e| Error::Write(e.to_string()))?);
    }
    let mut order: Vec<(i64, usize, usize)> = Vec::new();
    for (k, p) in planned.iter().enumerate() {
        let ts = i128::from(p.cfg.timescale.max(1));
        for (n, d) in p.timing.dts.iter().enumerate() {
            let ns = (i128::from(*d + p.timing.first_pts) * 1_000_000_000 / ts) as i64;
            order.push((ns.div_euclid(500_000_000), k, n));
        }
    }
    order.sort_unstable();
    for (_, k, n) in order {
        let p = &planned[k];
        let data = mkv.read_sample(&f, p.source, n).map_err(|e| Error::Read(e.to_string()))?;
        let s = WriteSample {
            data: &data,
            duration: p.timing.durations[n],
            composition_offset: p.timing.offsets[n],
            is_sync: mkv.tracks[p.source].samples[n].keyframe,
        };
        w.write_sample(ids[k], s).map_err(|e| Error::Write(e.to_string()))?;
    }
    let out = w.finish().map_err(|e| Error::Write(e.to_string()))?;
    out.into_inner().map_err(|e| Error::Io(e.into_error()))?.sync_all()?;
    cleanup.0.push(dst.to_path_buf());
    crate::mp4::copy::copy(&tmp, dst, Default::default()).map_err(|e| Error::Write(e.to_string()))?;
    let _ = fs::remove_file(&tmp);
    let pcm = |p: &Planned| matches!(mkv.tracks[p.source].codec, Codec::Pcm { .. });
    let moved: Vec<(usize, usize)> = planned.iter().enumerate().filter(|(_, p)| !pcm(p)).map(|(k, p)| (p.source, k)).collect();
    check_packets(src, dst, &moved)?;
    for (k, p) in planned.iter().enumerate().filter(|(_, p)| pcm(p)) {
        if track_bytes(src, p.source)? != track_bytes(dst, k)? {
            return Err(Error::NotLossless(format!("the audio of track {} differs", p.source)));
        }
    }

    mkv_subtitles_to_mp4(src, dst, &mkv, &f, &subtitle_tracks, opts, &mut report, &mut cleanup)?;
    let leftover = mkv_metadata_to_mp4(src, dst, mkv.info.title.as_deref(), &mut report)?;
    if opts.sidecars && (leftover || !mkv.attachments.is_empty()) {
        let path = sidecar_path(dst, "extra", "mkv");
        extra_mkv(src, &path, leftover)?;
        cleanup.0.push(path.clone());
        report.sidecars.push(path);
        if !mkv.attachments.is_empty() {
            report.notes.push(format!("{} attachments are in the extra sidecar", mkv.attachments.len()));
        }
    }
    cleanup.keep();
    Ok(report)
}

/// A Matroska track the target cannot hold, written to a sidecar of its own: PGS as a `.sup`,
/// anything else as a one-track Matroska file.
#[allow(clippy::too_many_arguments)]
fn mkv_track_sidecar(
    mkv: &MkvFile,
    f: &File,
    i: usize,
    dst: &Path,
    opts: &Options,
    report: &mut Report,
    cleanup: &mut Cleanup,
    why: String,
) -> Result<Outcome> {
    if !opts.sidecars {
        return Ok(Outcome::Left { why });
    }
    let t = &mkv.tracks[i];
    let lang = iso639(&t.language);
    let tick_ns = mkv.info.timestamp_scale.max(1);
    if t.codec_id == "S_HDMV/PGS" {
        let path = sidecar_path(dst, &format!("{i}.{lang}"), "sup");
        let mut out = Vec::new();
        for (n, s) in t.samples.iter().enumerate() {
            let data = mkv.read_sample(f, i, n).map_err(|e| Error::Read(e.to_string()))?;
            let pts90 = ((i128::from(s.pts) * i128::from(tick_ns) * 9 / 100_000) as u32).to_be_bytes();
            let mut at = 0;
            while at + 3 <= data.len() {
                let len = usize::from(u16::from_be_bytes([data[at + 1], data[at + 2]]));
                let end = (at + 3 + len).min(data.len());
                out.extend_from_slice(b"PG");
                out.extend_from_slice(&pts90);
                out.extend_from_slice(&[0; 4]);
                out.extend_from_slice(&data[at..end]);
                at = end;
            }
        }
        fs::write(&path, out)?;
        cleanup.0.push(path.clone());
        report.sidecars.push(path.clone());
        return Ok(Outcome::Sidecar(path));
    }
    let ext = match t.kind {
        TrackKind::Audio => "mka",
        TrackKind::Subtitle => "mks",
        _ => "mkv",
    };
    let path = sidecar_path(dst, &format!("{i}.{lang}"), ext);
    let mut spec = TrackSpec::new(t.kind, t.codec_id.clone());
    spec.codec_private = t.codec_private.clone();
    spec.default_duration_ns = t.default_duration_ns;
    spec.language = Some(t.language.clone());
    spec.name = (!t.name.is_empty()).then(|| t.name.clone());
    spec.video_size = t.video.as_ref().map(|v| (v.pixel_width, v.pixel_height));
    spec.color = t.video.as_ref().and_then(|v| v.color.clone());
    spec.audio = t.audio.as_ref().map(|a| (a.sampling_frequency, a.channels, a.bit_depth));
    spec.codec_delay_ns = t.codec_delay_ns;
    spec.seek_pre_roll_ns = t.seek_pre_roll_ns;
    let mopts = MuxOptions { timestamp_scale: tick_ns, writing_app: "frontload".into(), ..Default::default() };
    let mut w = MkvWriter::new(BufWriter::new(File::create_new(&path)?), vec![spec], mopts).map_err(|e| Error::Write(e.to_string()))?;
    cleanup.0.push(path.clone());
    for (n, s) in t.samples.iter().enumerate() {
        let data = mkv.read_sample(f, i, n).map_err(|e| Error::Read(e.to_string()))?;
        let dur = (s.duration > 0).then(|| s.duration * tick_ns);
        w.write_frame(0, s.pts * tick_ns as i64, s.keyframe, &data, dur).map_err(|e| Error::Write(e.to_string()))?;
    }
    w.finish().map_err(|e| Error::Write(e.to_string()))?.into_inner().map_err(|e| Error::Io(e.into_error()))?.sync_all()?;
    report.sidecars.push(path.clone());
    report.notes.push(format!("track {i}: {why}"));
    Ok(Outcome::Sidecar(path))
}

#[allow(clippy::too_many_arguments)]
fn mkv_subtitles_to_mp4(
    src: &Path,
    dst: &Path,
    mkv: &MkvFile,
    f: &File,
    which: &[usize],
    opts: &Options,
    report: &mut Report,
    cleanup: &mut Cleanup,
) -> Result<()> {
    let listed = subtitles::tracks(src).map_err(|e| Error::Read(e.to_string()))?;
    for &i in which {
        let t = &mkv.tracks[i];
        let (kind, codec) = ("subtitle".to_string(), t.codec_id.clone());
        let format = listed.iter().find(|s| s.index == i).map(|s| s.format.clone());
        let text = matches!(format, Some(Format::SubRip | Format::WebVtt | Format::Ass { .. }));
        if !text {
            let outcome = mkv_track_sidecar(mkv, f, i, dst, opts, report, cleanup, "MP4 has no place for picture subtitles".into())?;
            report.tracks.push(TrackReport { index: i, kind, codec, outcome });
            continue;
        }
        let subs = subtitles::read(src, i).map_err(|e| Error::Read(e.to_string()))?;
        let topts =
            subtitles::TrackOptions { language: Some(iso639(&t.language)), name: (!t.name.is_empty()).then(|| t.name.clone()), default: t.default };
        let added = subtitles::add(dst, &subs, &topts).map_err(|e| Error::Write(e.to_string()))?;
        let lossy = matches!(subs.format, Format::Ass { .. }) || added.markup_dropped > 0 || added.overlaps_joined > 0;
        let sidecar = if lossy && opts.sidecars {
            let ext = subs.format.extension().unwrap_or("txt");
            let path = sidecar_path(dst, &format!("{i}.{}", iso639(&t.language)), ext);
            fs::write(&path, subs.render().map_err(|e| Error::Write(e.to_string()))?)?;
            cleanup.0.push(path.clone());
            report.sidecars.push(path.clone());
            Some(path)
        } else {
            None
        };
        if t.forced {
            report.notes.push(format!("track {i} is forced, which MP4 cannot say"));
        }
        report.tracks.push(TrackReport { index: i, kind, codec, outcome: Outcome::Translated { to: "tx3g".into(), sidecar } });
    }
    Ok(())
}

/// Whole-file text tags and the flat chapter list. Returns whether anything was left for the
/// extra sidecar.
fn mkv_metadata_to_mp4(src: &Path, dst: &Path, title: Option<&str>, report: &mut Report) -> Result<bool> {
    let mut leftover = false;
    let names = Names::default();
    let found = tags::read(src).map_err(|e| Error::Read(e.to_string()))?;
    let mut changes = Vec::new();
    // The Segment's title is the file's title; a TITLE tag, when there is one, wins.
    let has_title = found.tags.iter().any(|t| t.scope == Scope::File && t.key.eq_ignore_ascii_case("TITLE"));
    if let Some(title) = title.filter(|t| !t.is_empty() && !has_title) {
        changes.push(Change::Set {
            system: System::Mdta,
            scope: Scope::File,
            key: "com.apple.quicktime.title".into(),
            value: Value::Text(title.into()),
        });
        report.tags_translated += 1;
    }
    for t in &found.tags {
        let text = match &t.value {
            Value::Text(s) => Some(s.clone()),
            Value::Integer(n) => Some(n.to_string()),
            Value::Float(x) => Some(x.to_string()),
            _ => None,
        };
        match (t.scope, text) {
            (Scope::File, Some(v)) if t.nested.is_empty() => {
                match names.common(System::Matroska, &t.key) {
                    Some(common) => {
                        let ks = names.keys(common);
                        if let Some((s, k)) = ks.iter().find(|(s, _)| *s == System::Mdta) {
                            changes.push(Change::Set { system: *s, scope: Scope::File, key: k.clone(), value: Value::Text(v) });
                        }
                    }
                    None => changes.push(Change::Set { system: System::Mdta, scope: Scope::File, key: t.key.clone(), value: Value::Text(v) }),
                }
                report.tags_translated += 1;
            }
            _ => {
                report.tags_carried += 1;
                leftover = true;
            }
        }
    }
    if !changes.is_empty() {
        tags::write(dst, &changes).map_err(|e| Error::Write(e.to_string()))?;
    }
    let ch = crate::chapters::read(src).map_err(|e| Error::Read(e.to_string()))?;
    let marks = ch.marks();
    if !marks.is_empty() {
        crate::chapters::set_marks(dst, &marks).map_err(|e| Error::Write(e.to_string()))?;
        report.chapters = marks.len();
    }
    let nested = ch.editions.iter().any(|e| e.chapters.iter().any(|c| !c.children.is_empty()));
    if ch.editions.len() > 1 || nested {
        leftover = true;
        report.notes.push("chapter editions or nested chapters are in the extra sidecar".into());
    }
    Ok(leftover)
}

/// `film.extra.mkv`: the source's EBML header and a Segment of its Info, Attachments, and,
/// when `metadata`, Chapters and Tags, each byte for byte.
fn extra_mkv(src: &Path, out: &Path, metadata: bool) -> Result<()> {
    use fastmkv::ebml;
    let d = fs::read(src)?;
    let bad = |e: &dyn std::fmt::Display| Error::Read(e.to_string());
    let doc = ebml::header(&d, 0).map_err(|e| bad(&e))?;
    let head_len = (doc.width() + doc.size.unwrap_or(0)) as usize;
    let seg = ebml::header(d.get(head_len..).unwrap_or_default(), 0).map_err(|e| bad(&e))?;
    let start = head_len + seg.width() as usize;
    let end = seg.size.map_or(d.len(), |s| (start + s as usize).min(d.len()));
    let wanted: &[u32] = if metadata { &[ebml::INFO, ebml::ATTACHMENTS, ebml::CHAPTERS, ebml::TAGS] } else { &[ebml::INFO, ebml::ATTACHMENTS] };
    let mut body = Vec::new();
    let mut at = start;
    while at < end {
        let Ok(h) = ebml::header(&d[at..end], 0) else { break };
        let Some(size) = h.size else { break };
        let len = h.width() as usize + size as usize;
        if at + len > end {
            break;
        }
        if wanted.contains(&h.id) {
            body.extend_from_slice(&d[at..at + len]);
        }
        at += len;
    }
    let mut file = d[..head_len].to_vec();
    file.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x01]);
    file.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
    file.extend(body);
    fs::write(out, file)?;
    Ok(())
}

// ---- MP4 to Matroska --------------------------------------------------------------------------

/// Matroska ticks of 0.1 ms: ten times finer than the usual millisecond, so a 23.976 fps frame
/// lands within 0.05 ms of its time, and clusters can still run 3.2 seconds.
const MKV_TICK_NS: u64 = 100_000;

/// The Matroska track for an MP4 sample entry, or why there is none.
fn mkv_spec(t: &isobmff::Track, e: &SampleEntry, first: Option<&[u8]>) -> std::result::Result<TrackSpec, String> {
    let (kind, id, private): (TrackKind, &str, Vec<u8>) = match &e.codec {
        CodecConfig::Avc(_) => (TrackKind::Video, "V_MPEG4/ISO/AVC", e.codec.extradata()),
        CodecConfig::Hevc(_) => (TrackKind::Video, "V_MPEGH/ISO/HEVC", e.codec.extradata()),
        CodecConfig::Av1(_) => (TrackKind::Video, "V_AV1", e.codec.extradata()),
        CodecConfig::Vp9(_) => (TrackKind::Video, "V_VP9", Vec::new()),
        CodecConfig::Apv(_) => (TrackKind::Video, "V_APV", e.codec.extradata()),
        CodecConfig::ProRes { fourcc } => (TrackKind::Video, "V_PRORES", fourcc.0.to_vec()),
        CodecConfig::Jpeg { .. } => (TrackKind::Video, "V_MJPEG", Vec::new()),
        CodecConfig::Aac(_) => (TrackKind::Audio, "A_AAC", e.codec.extradata()),
        CodecConfig::Alac { .. } => (TrackKind::Audio, "A_ALAC", e.codec.extradata()),
        CodecConfig::Opus(_) => (TrackKind::Audio, "A_OPUS", e.codec.extradata()),
        CodecConfig::Flac(_) => (TrackKind::Audio, "A_FLAC", e.codec.extradata()),
        CodecConfig::Ac3 { .. } => (TrackKind::Audio, "A_AC3", Vec::new()),
        CodecConfig::Eac3 { .. } => (TrackKind::Audio, "A_EAC3", Vec::new()),
        CodecConfig::Mp3 => {
            let layer = first.and_then(|b| b.get(1)).map_or(1, |b| (b >> 1) & 3);
            (TrackKind::Audio, ["A_MPEG/L3", "A_MPEG/L3", "A_MPEG/L2", "A_MPEG/L1"][usize::from(layer)], Vec::new())
        }
        CodecConfig::Pcm(p) => {
            let id = match (p.float, p.big_endian) {
                (true, false) => "A_PCM/FLOAT/IEEE",
                (true, true) => return Err("Matroska has no big-endian floating-point PCM".into()),
                (false, false) => "A_PCM/INT/LIT",
                (false, true) => "A_PCM/INT/BIG",
            };
            if !p.signed && p.bits > 8 || p.signed && p.bits == 8 {
                return Err("Matroska PCM of this signedness does not exist".into());
            }
            (TrackKind::Audio, id, Vec::new())
        }
        CodecConfig::Unknown { fourcc, raw } if &fourcc.0 == b"mp4v" => {
            let mut at = 78;
            let mut found = None;
            while at + 8 <= raw.len() {
                let size = u32::from_be_bytes([raw[at], raw[at + 1], raw[at + 2], raw[at + 3]]) as usize;
                if size < 8 || at + size > raw.len() {
                    break;
                }
                if &raw[at + 4..at + 8] == b"esds" {
                    found = esds_config(&raw[at + 8..at + size]);
                }
                at += size;
            }
            match found {
                Some((0x20, dsi)) => (TrackKind::Video, "V_MPEG4/ISO/ASP", dsi),
                Some((0x60..=0x65, dsi)) => (TrackKind::Video, "V_MPEG2", dsi),
                Some((0x6A, dsi)) => (TrackKind::Video, "V_MPEG1", dsi),
                _ => return Err("its esds names no video codec Matroska maps".into()),
            }
        }
        other => return Err(format!("Matroska has no mapping for {}", other.name())),
    };
    let mut spec = TrackSpec::new(kind, id);
    spec.codec_private = private;
    spec.language = Some(iso639(&t.language));
    spec.name = t.name.clone().filter(|n| !n.is_empty());
    if let Some(v) = &e.video {
        spec.video_size = Some((u32::from(v.width), u32::from(v.height)));
        let mut c = matroska::Color::default();
        match v.color {
            Some(ColorInfo::Nclx { primaries, transfer, matrix, full_range }) => {
                (c.primaries, c.transfer_characteristics, c.matrix_coefficients) =
                    (Some(primaries.into()), Some(transfer.into()), Some(matrix.into()));
                c.range = Some(if full_range { 2 } else { 1 });
            }
            Some(ColorInfo::Nclc { primaries, transfer, matrix }) => {
                (c.primaries, c.transfer_characteristics, c.matrix_coefficients) =
                    (Some(primaries.into()), Some(transfer.into()), Some(matrix.into()));
            }
            _ => {}
        }
        if let CodecConfig::Vp9(p) = &e.codec {
            (c.primaries, c.transfer_characteristics, c.matrix_coefficients) =
                (Some(p.colour_primaries.into()), Some(p.transfer_characteristics.into()), Some(p.matrix_coefficients.into()));
            c.range = Some(if p.full_range { 2 } else { 1 });
        }
        if let Some((cll, fall)) = v.content_light {
            (c.max_cll, c.max_fall) = (Some(cll.into()), Some(fall.into()));
        }
        if let Some(m) = &v.mastering_display {
            let q = |x: u16| f64::from(x) / 50000.0;
            let [g, b, r] = m.primaries;
            c.mastering = Some(matroska::MasteringMetadata {
                primaries: [(q(r.0), q(r.1)), (q(g.0), q(g.1)), (q(b.0), q(b.1))],
                white_point: (q(m.white_point.0), q(m.white_point.1)),
                luminance_max: f64::from(m.max_luminance) / 10000.0,
                luminance_min: f64::from(m.min_luminance) / 10000.0,
            });
        }
        if c != matroska::Color::default() {
            spec.color = Some(c);
        }
    }
    if let Some(a) = &e.audio {
        let rate = if a.sample_rate > 0.0 { a.sample_rate } else { f64::from(t.timescale) };
        let bits = matches!(e.codec, CodecConfig::Pcm(_) | CodecConfig::Flac(_) | CodecConfig::Alac { .. }).then_some(u64::from(a.sample_size));
        let bits = match &e.codec {
            CodecConfig::Pcm(p) => Some(u64::from(p.bits)),
            _ => bits,
        };
        spec.audio = Some((rate, u64::from(a.channels.max(1)), bits));
    }
    if let CodecConfig::Opus(o) = &e.codec {
        spec.codec_delay_ns = u64::from(o.pre_skip) * 1_000_000_000 / 48000;
        spec.seek_pre_roll_ns = 80_000_000;
    }
    Ok(spec)
}

/// One planned Matroska track.
struct MkvPlanned {
    source: usize,
    /// Each frame: the source samples it joins (PCM samples join into blocks), its time and key
    /// flag.
    frames: Vec<(std::ops::Range<usize>, i64, bool)>,
    joined: bool,
}

fn mp4_to_mkv(src: &Path, dst: &Path, opts: &Options) -> Result<Report> {
    let f = File::open(src)?;
    let mp4 = isobmff::open(&f).map_err(|e| Error::Read(e.to_string()))?;
    let mut report = Report::default();
    let mut cleanup = Cleanup(Vec::new());
    // Text tracks another track names as its chapters become Matroska chapters.
    let chapter_ids: Vec<u32> =
        mp4.tracks.iter().flat_map(|t| t.references.iter().filter(|(k, _)| &k.0 == b"chap").flat_map(|(_, ids)| ids.clone())).collect();
    let mut specs = Vec::new();
    let mut planned: Vec<MkvPlanned> = Vec::new();
    let mut text_tracks = Vec::new();
    let mut timecode = None;
    for (i, t) in mp4.tracks.iter().enumerate() {
        let kind = format!("{:?}", t.kind).to_lowercase();
        let codec = t.entries.first().map_or_else(String::new, |e| String::from_utf8_lossy(&e.format.0).into_owned());
        if chapter_ids.contains(&t.id) {
            report.tracks.push(TrackReport {
                index: i,
                kind,
                codec,
                outcome: Outcome::Left { why: "a chapter track: its chapters are Matroska chapters".into() },
            });
            continue;
        }
        if t.kind == isobmff::TrackKind::Subtitle {
            text_tracks.push(i);
            continue;
        }
        if let (isobmff::TrackKind::Timecode, Some(SampleEntry { codec: CodecConfig::Timecode(tc), .. })) = (t.kind, t.entries.first())
            && let Ok(first) = mp4.read_sample(&f, i, 0)
            && let Some(b) = first.get(..4)
        {
            timecode.get_or_insert_with(|| tc.format_frame(u32::from_be_bytes([b[0], b[1], b[2], b[3]])));
        }
        let first = if t.samples.is_empty() { None } else { mp4.read_sample(&f, i, 0).ok() };
        let spec = match t.entries.as_slice() {
            [e] => mkv_spec(t, e, first.as_deref()),
            [] => Err("it has no sample description".into()),
            _ => Err("it changes sample description part way, which a Matroska track cannot".into()),
        };
        let spec = match spec {
            Ok(s) if matches!(t.kind, isobmff::TrackKind::Video | isobmff::TrackKind::Audio) => s,
            Ok(_) => TrackSpec::new(TrackKind::Video, ""),
            Err(why) => {
                let outcome = mp4_track_sidecar(&mp4, &f, i, dst, opts, &mut report, &mut cleanup, why)?;
                report.tracks.push(TrackReport { index: i, kind, codec, outcome });
                continue;
            }
        };
        if spec.codec_id.is_empty() {
            let outcome = mp4_track_sidecar(&mp4, &f, i, dst, opts, &mut report, &mut cleanup, "Matroska has no place for it".into())?;
            report.tracks.push(TrackReport { index: i, kind, codec, outcome });
            continue;
        }
        let ts = i128::from(t.timescale.max(1));
        let ns = |v: i64| (i128::from(v + t.edit_offset) * 1_000_000_000 / ts) as i64;
        let pcm = matches!(t.entries[0].codec, CodecConfig::Pcm(_));
        let mut frames: Vec<(std::ops::Range<usize>, i64, bool)> = Vec::new();
        for (n, s) in t.samples.iter().enumerate() {
            if pcm
                && let Some((r, _, _)) = frames.last_mut()
                && t.samples[r.end - 1].offset + u64::from(t.samples[r.end - 1].size) == s.offset
                && t.samples[r.start..r.end].iter().map(|x| u64::from(x.size)).sum::<u64>() + u64::from(s.size) <= 65536
            {
                r.end = n + 1;
                continue;
            }
            frames.push((n..n + 1, ns(s.pts), s.is_sync));
        }
        let mut spec = spec;
        // A constant frame duration becomes the track's DefaultDuration.
        let d0 = t.samples.first().map(|s| s.duration);
        if !pcm && d0.is_some_and(|d| d > 0) && t.samples.iter().all(|s| Some(s.duration) == d0) {
            spec.default_duration_ns = d0.map(|d| (u128::from(d) * 1_000_000_000 / ts as u128) as u64);
        }
        specs.push(spec);
        planned.push(MkvPlanned { source: i, frames, joined: pcm });
        report.tracks.push(TrackReport { index: i, kind, codec, outcome: Outcome::Moved });
    }
    if planned.is_empty() {
        return Err(Error::Unsupported("no track of the source can go into Matroska".into()));
    }
    // Video an edit list starts before zero (a camera's pre-roll) cannot be hidden in Matroska:
    // the whole file moves later by the same amount, so the tracks stay in sync. Audio that
    // still starts before zero is the codec's start-up, which Matroska states as CodecDelay.
    let start = |p: &MkvPlanned| p.frames.iter().map(|f| f.1).min().unwrap_or(0);
    let early = planned.iter().zip(&specs).filter(|(_, s)| s.kind != TrackKind::Audio).map(|(p, _)| start(p)).min().unwrap_or(0).min(0);
    if early < 0 {
        for p in &mut planned {
            for fr in &mut p.frames {
                fr.1 -= early;
            }
        }
        report.notes.push(format!(
            "the video starts {:.3} s before zero, hidden by an edit list; the file was moved {:.3} s later to keep it",
            -early as f64 / 1e9,
            -early as f64 / 1e9
        ));
    }
    for (p, s) in planned.iter().zip(specs.iter_mut()) {
        let min = start(p);
        if min < 0 {
            s.codec_delay_ns = s.codec_delay_ns.max((-min) as u64);
        }
    }
    for (k, p) in planned.iter().enumerate() {
        let t = &mp4.tracks[p.source];
        if !t.enabled {
            report.notes.push(format!("track {} is disabled in the MP4; Matroska track {} is not default", p.source, k + 1));
        }
        if t.matrix != [0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000] && t.kind == isobmff::TrackKind::Video {
            report.notes.push(format!("track {} has a display matrix (rotation), which is not translated yet", p.source));
        }
    }

    let tmp = temp_beside(dst, "convert");
    let _ = fs::remove_file(&tmp);
    cleanup.0.push(tmp.clone());
    let mopts =
        MuxOptions { timestamp_scale: MKV_TICK_NS, writing_app: "frontload".into(), cluster_duration_ns: 2_000_000_000, ..Default::default() };
    let mut w = MkvWriter::new(BufWriter::with_capacity(1 << 20, File::create_new(&tmp)?), specs, mopts).map_err(|e| Error::Write(e.to_string()))?;
    // Interleaved by decode time.
    let mut order: Vec<(i64, usize, usize)> = Vec::new();
    for (k, p) in planned.iter().enumerate() {
        let t = &mp4.tracks[p.source];
        let ts = i128::from(t.timescale.max(1));
        for (n, (r, _, _)) in p.frames.iter().enumerate() {
            let dts = (i128::from(t.samples[r.start].dts + t.edit_offset) * 1_000_000_000 / ts) as i64;
            order.push((dts, k, n));
        }
    }
    order.sort_unstable();
    for (_, k, n) in order {
        let p = &planned[k];
        let (r, pts, key) = &p.frames[n];
        let data = if r.len() == 1 {
            mp4.read_sample(&f, p.source, r.start).map_err(|e| Error::Read(e.to_string()))?
        } else {
            use std::os::unix::fs::FileExt;
            let ss = &mp4.tracks[p.source].samples[r.clone()];
            let mut d = vec![0u8; ss.iter().map(|x| x.size as usize).sum()];
            f.read_exact_at(&mut d, ss[0].offset)?;
            d
        };
        w.write_frame(k, *pts, *key, &data, None).map_err(|e| Error::Write(e.to_string()))?;
    }
    w.finish().map_err(|e| Error::Write(e.to_string()))?.into_inner().map_err(|e| Error::Io(e.into_error()))?.sync_all()?;
    cleanup.0.push(dst.to_path_buf());
    crate::mkv::copy::copy(&tmp, dst, Default::default()).map_err(|e| Error::Write(e.to_string()))?;
    let _ = fs::remove_file(&tmp);
    let moved: Vec<(usize, usize)> = planned.iter().enumerate().filter(|(_, p)| !p.joined).map(|(k, p)| (p.source, k)).collect();
    check_packets(src, dst, &moved)?;
    for (k, p) in planned.iter().enumerate().filter(|(_, p)| p.joined) {
        if track_bytes(src, p.source)? != track_bytes(dst, k)? {
            return Err(Error::NotLossless(format!("the audio of track {} differs", p.source)));
        }
    }
    let mut edits = Vec::new();
    for (k, p) in planned.iter().enumerate() {
        edits.push((k, crate::tracks::Edit { default: Some(mp4.tracks[p.source].enabled), ..Default::default() }));
    }
    crate::tracks::change(dst, &crate::tracks::Changes { edits, order: None }).map_err(|e| Error::Write(e.to_string()))?;

    mp4_subtitles_to_mkv(src, dst, &mp4, &text_tracks, opts, &mut report, &mut cleanup)?;
    mp4_metadata_to_mkv(src, dst, timecode, &mut report)?;
    cleanup.keep();
    Ok(report)
}

/// The length and hash of all of a track's bytes in order, read in runs of adjacent samples,
/// for PCM, whose packets the two formats divide differently.
fn track_bytes(path: &Path, track: usize) -> Result<(u64, u64)> {
    use std::hash::Hasher;
    use std::os::unix::fs::FileExt;
    let f = File::open(path)?;
    let spans: Vec<(u64, u64)> = if is_matroska(path)? {
        let m = matroska::open(&f).map_err(|e| Error::Read(e.to_string()))?;
        let t = m.tracks.get(track).ok_or_else(|| Error::Read(format!("no track {track}")))?;
        if t.frame_prefix_len() > 0 {
            return Err(Error::Unsupported("PCM with stripped headers".into()));
        }
        t.samples.iter().map(|s| (s.offset, u64::from(s.size))).collect()
    } else {
        let m = isobmff::open(&f).map_err(|e| Error::Read(e.to_string()))?;
        m.tracks.get(track).ok_or_else(|| Error::Read(format!("no track {track}")))?.samples.iter().map(|s| (s.offset, u64::from(s.size))).collect()
    };
    let mut runs: Vec<(u64, u64)> = Vec::new();
    for (o, n) in spans {
        match runs.last_mut() {
            Some((ro, rn)) if *ro + *rn == o => *rn += n,
            _ => runs.push((o, n)),
        }
    }
    let mut h = std::collections::hash_map::DefaultHasher::new();
    let mut total = 0;
    let mut buf = vec![0u8; 1 << 20];
    for (mut o, mut n) in runs {
        total += n;
        while n > 0 {
            let k = n.min(buf.len() as u64) as usize;
            f.read_exact_at(&mut buf[..k], o)?;
            h.write(&buf[..k]);
            o += k as u64;
            n -= k as u64;
        }
    }
    Ok((total, h.finish()))
}

/// An MP4 track Matroska cannot hold, in a one-track MP4 of its own.
#[allow(clippy::too_many_arguments)]
fn mp4_track_sidecar(
    mp4: &isobmff::Mp4File,
    f: &File,
    i: usize,
    dst: &Path,
    opts: &Options,
    report: &mut Report,
    cleanup: &mut Cleanup,
    why: String,
) -> Result<Outcome> {
    if !opts.sidecars {
        return Ok(Outcome::Left { why });
    }
    let t = &mp4.tracks[i];
    let Some(entry) = t.entries.first() else { return Ok(Outcome::Left { why }) };
    let path = sidecar_path(dst, &format!("{i}.{}", iso639(&t.language)), if mp4.is_quicktime { "mov" } else { "mp4" });
    let mut wopts = WriterOptions::new(if mp4.is_quicktime { Brand::Mov } else { Brand::Mp4 });
    wopts.movie_timescale = mp4.timescale.max(1);
    let mut cfg = TrackConfig::new(entry.clone(), t.timescale);
    cfg.language = iso639(&t.language);
    cfg.name = t.name.clone();
    cfg.edits = t.edits.clone();
    let written = (|| -> std::result::Result<(), String> {
        let mut w = Mp4Writer::new(BufWriter::new(File::create_new(&path).map_err(|e| e.to_string())?), wopts).map_err(|e| e.to_string())?;
        let id = w.add_track(cfg).map_err(|e| e.to_string())?;
        for (n, s) in t.samples.iter().enumerate() {
            let data = mp4.read_sample(f, i, n).map_err(|e| e.to_string())?;
            w.write_sample(id, WriteSample { data: &data, duration: s.duration, composition_offset: (s.pts - s.dts) as i32, is_sync: s.is_sync })
                .map_err(|e| e.to_string())?;
        }
        w.finish().map_err(|e| e.to_string())?.into_inner().map_err(|e| e.to_string())?.sync_all().map_err(|e| e.to_string())
    })();
    match written {
        Ok(()) => {
            cleanup.0.push(path.clone());
            report.sidecars.push(path.clone());
            report.notes.push(format!("track {i}: {why}"));
            Ok(Outcome::Sidecar(path))
        }
        Err(e) => {
            let _ = fs::remove_file(&path);
            Ok(Outcome::Left { why: format!("{why}, and its sidecar could not be written: {e}") })
        }
    }
}

#[allow(clippy::too_many_arguments)]
fn mp4_subtitles_to_mkv(
    src: &Path,
    dst: &Path,
    mp4: &isobmff::Mp4File,
    which: &[usize],
    opts: &Options,
    report: &mut Report,
    cleanup: &mut Cleanup,
) -> Result<()> {
    let f = File::open(src)?;
    for &i in which {
        let t = &mp4.tracks[i];
        let kind = "subtitle".to_string();
        let codec = t.entries.first().map_or_else(String::new, |e| String::from_utf8_lossy(&e.format.0).into_owned());
        let subs = match subtitles::read(src, i) {
            Ok(s) => s,
            Err(e) => {
                let outcome = mp4_track_sidecar(mp4, &f, i, dst, opts, report, cleanup, format!("its text could not be read: {e}"))?;
                report.tracks.push(TrackReport { index: i, kind, codec, outcome });
                continue;
            }
        };
        let to = if subs.format == Format::WebVtt { Format::WebVtt } else { Format::SubRip };
        let subs = subs.convert(to.clone());
        let topts = subtitles::TrackOptions { language: Some(iso639(&t.language)), name: t.name.clone(), default: t.enabled };
        subtitles::add(dst, &subs, &topts).map_err(|e| Error::Write(e.to_string()))?;
        let to = if to == Format::WebVtt { "S_TEXT/WEBVTT" } else { "S_TEXT/UTF8" };
        report.tracks.push(TrackReport { index: i, kind, codec, outcome: Outcome::Translated { to: to.into(), sidecar: None } });
    }
    Ok(())
}

/// Text tags and the flat chapter list, and the timecode as a `TIMECODE` tag.
fn mp4_metadata_to_mkv(src: &Path, dst: &Path, timecode: Option<String>, report: &mut Report) -> Result<()> {
    let names = Names::default();
    let found = tags::read(src).map_err(|e| Error::Read(e.to_string()))?;
    let mut changes: Vec<Change> = Vec::new();
    let set = |key: String, v: String, changes: &mut Vec<Change>| {
        if !changes.iter().any(|c| matches!(c, Change::Set { key: k, .. } if *k == key)) {
            changes.push(Change::Set { system: System::Matroska, scope: Scope::File, key, value: Value::Text(v) });
        }
    };
    for t in &found.tags {
        let text = match &t.value {
            Value::Text(s) => Some(s.clone()),
            Value::Integer(n) => Some(n.to_string()),
            Value::Float(x) => Some(x.to_string()),
            _ => None,
        };
        match (t.scope, text) {
            (Scope::File, Some(v)) => {
                let key = match names.common(t.system, &t.key).and_then(|c| names.keys(c).iter().find(|(s, _)| *s == System::Matroska)) {
                    Some((_, k)) => k.clone(),
                    None => t.key.clone(),
                };
                set(key, v, &mut changes);
                report.tags_translated += 1;
            }
            _ => report.tags_carried += 1,
        }
    }
    if let Some(tc) = timecode {
        set("TIMECODE".into(), tc, &mut changes);
    }
    if report.tags_carried > 0 {
        report.notes.push(format!("{} tags that are not text (such as cover art) are not carried yet", report.tags_carried));
    }
    if !changes.is_empty() {
        tags::write(dst, &changes).map_err(|e| Error::Write(e.to_string()))?;
    }
    let marks = crate::chapters::read(src).map_err(|e| Error::Read(e.to_string()))?.marks();
    if !marks.is_empty() {
        crate::chapters::set_marks(dst, &marks).map_err(|e| Error::Write(e.to_string()))?;
        report.chapters = marks.len();
    }
    Ok(())
}
