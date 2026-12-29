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
//!
//! When it leaves sidecars, the conversion also writes a short manifest tag into the new file
//! (`com.frontload.convert` or `FRONTLOAD_CONVERT`) naming them and where each track came from.
//! Converting that file back reads the manifest and the sidecars beside it, and puts back the
//! tracks, the original subtitles, the attachments, chapters and tags, the track order and the
//! Matroska track ids, so a file converted there and back holds what it started with.

use std::fs::{self, File};
use std::io::{self, BufWriter};
use std::path::{Path, PathBuf};

use frontload_containers::isobmff::{
    self, Av1Config, AvcConfig, Brand, CodecConfig, ColorInfo, Edit, FlacConfig, FourCc, HevcConfig, MasteringDisplay, Mp4Writer, OpusConfig,
    PcmConfig, SampleEntry, TrackConfig, VpcConfig, WriteSample, WriterOptions,
};
use frontload_containers::matroska::{self, Codec, MkvFile, MkvWriter, MuxOptions, TrackKind, TrackSpec};

use crate::subtitles::{self, Format};
use crate::tags::{self, Change, Names, Scope, System, Value};

mod restore;
pub(crate) use restore::spec_of;
use restore::Manifest;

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
    Read(crate::Cause),
    /// Writing the new file failed.
    Write(crate::Cause),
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

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Io(e) => Some(e),
            Self::Read(e) | Self::Write(e) => Some(e.as_ref()),
            _ => None,
        }
    }
}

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
    let a = crate::verify::packets(src).map_err(|e| Error::Read(e.into()))?;
    let b = crate::verify::packets(dst).map_err(|e| Error::Write(e.into()))?;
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
    // ETSI TS 102 366 annex E: a packet is one or more syncframes, each an independent substream
    // (stream type 0 or 2) or a dependent one (type 1) adding channels to the independent one
    // before it. The `dec3` box lists the independent substreams and, for each, how many
    // dependent ones follow and which channel locations they add (`chan_loc`, F.6).
    struct Ind {
        fscod: u32,
        bsid: u32,
        acmod: u32,
        lfeon: u32,
        deps: u32,
        chan_loc: u32,
    }
    let mut subs: Vec<Ind> = Vec::new();
    let mut at = 0;
    let mut rate = 0u64;
    let mut blocks = 6u64;
    while at < packet.len() {
        let frame = packet.get(at..)?;
        if frame.get(..2)? != [0x0B, 0x77] {
            return None;
        }
        let mut r = Reader { b: frame, n: 16 };
        let strmtyp = r.get(2)?;
        let _substreamid = r.get(3)?;
        let frmsiz = r.get(11)?;
        let fscod = r.get(2)?;
        if fscod == 3 {
            let fscod2 = r.get(2)?;
            rate = [24000, 22050, 16000].get(fscod2 as usize).copied()?;
            blocks = 6;
        } else {
            let numblkscod = r.get(2)?;
            rate = [48000, 44100, 32000][fscod as usize];
            blocks = [1, 2, 3, 6][numblkscod as usize];
        }
        let acmod = r.get(3)?;
        let lfeon = r.get(1)?;
        let bsid = r.get(5)?;
        let bytes = (frmsiz as usize + 1) * 2;
        if strmtyp == 1 {
            let ind = subs.last_mut()?;
            ind.deps += 1;
            // dialnorm, compre/compr, and the second set for 1+1 audio
            for _ in 0..if acmod == 0 { 2 } else { 1 } {
                r.get(5)?;
                if r.get(1)? == 1 {
                    r.get(8)?;
                }
            }
            if r.get(1)? == 1 {
                // chanmap, most significant bit first: 0 L, 1 C, 2 R, 3 Ls, 4 Rs, 5 Lc/Rc,
                // 6 Lrs/Rrs, 7 Cs, 8 Ts, 9 Lsd/Rsd, 10 Lw/Rw, 11 Lvh/Rvh, 12 Cvh, 13 reserved,
                // 14 LFE2, 15 LFE. chan_loc bits 0 to 7 are chanmap 5 to 12, and bit 8 is LFE2.
                let map = r.get(16)?;
                let bit = |p: u32| (map >> (15 - p)) & 1;
                ind.chan_loc |= (5..=12).map(|p| bit(p) << (p - 5)).sum::<u32>() | (bit(14) << 8);
            }
        } else {
            subs.push(Ind { fscod, bsid, acmod, lfeon, deps: 0, chan_loc: 0 });
        }
        at += bytes;
    }
    if subs.is_empty() || subs.len() > 8 || at != packet.len() {
        return None;
    }
    let data_rate = (packet.len() as u64 * 8 * rate / (256 * blocks) / 1000) as u32;
    let mut w = Bits::default();
    w.put(data_rate, 13);
    w.put(subs.len() as u32 - 1, 3);
    for s in &subs {
        for (v, n) in [(s.fscod, 2), (s.bsid, 5), (0, 1), (0, 1), (0, 3), (s.acmod, 3), (s.lfeon, 1), (0, 3), (s.deps.min(15), 4)] {
            w.put(v, n);
        }
        if s.deps > 0 { w.put(s.chan_loc, 9) } else { w.put(0, 1) }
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
    let mkv = matroska::open(&f).map_err(|e| Error::Read(e.into()))?;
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
        if let Some(v) = &t.video {
            match v.display_rotation() {
                Some(0) => {}
                Some(q) => cfg.matrix = Some(TrackConfig::rotation(q, v.pixel_width, v.pixel_height)),
                None => report.notes.push(format!("track {i} has a projection or pose that is not a quarter turn, which is not translated")),
            }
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

    // Converting back: the manifest an earlier conversion left, and the MP4 sidecars it names.
    let found = tags::read(src).map_err(|e| Error::Read(e.into()))?;
    let back = restore::find(&found);
    let sides = match &back {
        Some(m) => restore::mp4_sidecars(src, m, &mut report.notes)?,
        None => Vec::new(),
    };
    // The tracks in the original's order, when converting back; as they are, otherwise.
    let mut slots: Vec<(Option<usize>, Slot)> =
        planned.iter().enumerate().map(|(k, p)| (back.as_ref().and_then(|m| m.original(p.source)), Slot::Moved(k))).collect();
    slots.extend(sides.iter().enumerate().map(|(j, s)| (Some(s.orig), Slot::Side(j))));
    if back.is_some() {
        slots.sort_by_key(|(o, _)| o.unwrap_or(usize::MAX));
    }
    let mut configs: Vec<TrackConfig> = slots
        .iter()
        .map(|(_, slot)| match *slot {
            Slot::Moved(k) => planned[k].cfg.clone(),
            Slot::Side(j) => {
                let s = &sides[j];
                let t = &s.mp4.tracks[0];
                let mut cfg = TrackConfig::new(t.entries[0].clone(), t.timescale);
                cfg.language = iso639(&t.language);
                cfg.name = t.name.clone();
                cfg.edits = t.edits.clone();
                for e in &mut cfg.edits {
                    e.segment_duration = (u128::from(e.segment_duration) * u128::from(movie_ts) / u128::from(s.mp4.timescale.max(1))) as u64;
                }
                if t.matrix != [0x1_0000, 0, 0, 0, 0x1_0000, 0, 0, 0, 0x4000_0000] {
                    cfg.matrix = Some(t.matrix);
                }
                cfg
            }
        })
        .collect();
    // Track references the original had (a timecode track, metadata describing the video).
    if let Some(m) = &back {
        let pos = |orig: usize| slots.iter().position(|(o, _)| *o == Some(orig));
        for (from, kind, to) in &m.refs {
            let Some(at) = pos(*from) else { continue };
            let ids: Vec<u32> = to.iter().filter_map(|&o| pos(o)).map(|p| p as u32 + 1).collect();
            if !ids.is_empty() {
                configs[at].references.push((*kind, ids));
            }
        }
    }
    for s in &sides {
        report.notes.push(format!("the original's track {} came back from {}", s.orig, restore::file_name(&s.path)));
    }

    write_mp4_media(src, dst, mov, movie_ts, &mkv, &f, &planned, &sides, &slots, configs, &mut cleanup)?;

    let subs = mkv_subtitles_to_mp4(src, dst, &mkv, &f, &subtitle_tracks, opts, &mut report, &mut cleanup)?;
    let timecode_back = sides.iter().any(|s| s.mp4.tracks[0].kind == isobmff::TrackKind::Timecode);
    let leftover = mkv_metadata_to_mp4(src, dst, &found, mkv.info.title.as_deref(), timecode_back, &mut report)?;
    let from_attachments = attachment_tags(&mkv, &f)?;
    if !from_attachments.is_empty() {
        report.tags_translated += from_attachments.len();
        tags::write(dst, &from_attachments).map_err(|e| Error::Write(e.into()))?;
    }
    let mut extra = None;
    if opts.sidecars && (leftover || !mkv.attachments.is_empty()) {
        let path = sidecar_path(dst, "extra", "mkv");
        extra_mkv(src, &path, leftover)?;
        cleanup.0.push(path.clone());
        report.sidecars.push(path.clone());
        extra = Some(restore::file_name(&path));
        if !mkv.attachments.is_empty() {
            report.notes.push(format!("{} attachments are in the extra sidecar", mkv.attachments.len()));
        }
    }

    mp4_manifest(dst, &mkv, &planned, &slots, &subs, extra, &report)?;
    cleanup.keep();
    Ok(report)
}

/// Where a track of the new MP4 comes from: a moved track, or a sidecar coming back.
#[derive(Clone, Copy)]
enum Slot {
    Moved(usize),
    Side(usize),
}

/// Write the media of an MKV-to-MP4 conversion, interleaved in half-second runs, to a file beside
/// the destination, copy it into the policy layout, and check every packet.
#[allow(clippy::too_many_arguments)]
fn write_mp4_media(
    src: &Path,
    dst: &Path,
    mov: bool,
    movie_ts: u32,
    mkv: &MkvFile,
    f: &File,
    planned: &[Planned],
    sides: &[restore::Mp4SideTrack],
    slots: &[(Option<usize>, Slot)],
    configs: Vec<TrackConfig>,
    cleanup: &mut Cleanup,
) -> Result<()> {
    let stage = crate::inplace::Stage::beside(dst)?;
    let tmp = stage.path.clone();
    let mut wopts = WriterOptions::new(if mov { Brand::Mov } else { Brand::Mp4 });
    wopts.movie_timescale = movie_ts;
    let mut w = Mp4Writer::new(BufWriter::with_capacity(1 << 20, File::create_new(&tmp)?), wopts).map_err(|e| Error::Write(e.into()))?;
    let mut ids = Vec::new();
    for cfg in configs {
        ids.push(w.add_track(cfg).map_err(|e| Error::Write(e.into()))?);
    }
    let mut order: Vec<(i64, usize, usize)> = Vec::new();
    for (at, (_, slot)) in slots.iter().enumerate() {
        match *slot {
            Slot::Moved(k) => {
                let p = &planned[k];
                let ts = i128::from(p.cfg.timescale.max(1));
                for (n, d) in p.timing.dts.iter().enumerate() {
                    let ns = (i128::from(*d + p.timing.first_pts) * 1_000_000_000 / ts) as i64;
                    order.push((ns.div_euclid(500_000_000), at, n));
                }
            }
            Slot::Side(j) => {
                let t = &sides[j].mp4.tracks[0];
                let ts = i128::from(t.timescale.max(1));
                for (n, s) in t.samples.iter().enumerate() {
                    let ns = (i128::from(s.dts) * 1_000_000_000 / ts) as i64;
                    order.push((ns.div_euclid(500_000_000), at, n));
                }
            }
        }
    }
    order.sort_unstable();
    for (_, at, n) in order {
        match slots[at].1 {
            Slot::Moved(k) => {
                let p = &planned[k];
                let data = mkv.read_sample(f, p.source, n).map_err(|e| Error::Read(e.into()))?;
                let s = WriteSample {
                    data: &data,
                    duration: p.timing.durations[n],
                    composition_offset: p.timing.offsets[n],
                    is_sync: mkv.tracks[p.source].samples[n].keyframe,
                };
                w.write_sample(ids[at], s).map_err(|e| Error::Write(e.into()))?;
            }
            Slot::Side(j) => {
                let side = &sides[j];
                let s = &side.mp4.tracks[0].samples[n];
                let data = side.mp4.read_sample(&side.file, 0, n).map_err(|e| Error::Read(e.into()))?;
                let ws = WriteSample { data: &data, duration: s.duration, composition_offset: (s.pts - s.dts) as i32, is_sync: s.is_sync };
                w.write_sample(ids[at], ws).map_err(|e| Error::Write(e.into()))?;
            }
        }
    }
    let out = w.finish().map_err(|e| Error::Write(e.into()))?;
    out.into_inner().map_err(|e| Error::Io(e.into_error()))?.sync_all()?;
    cleanup.0.push(dst.to_path_buf());
    crate::mp4::copy::copy(&tmp, dst, Default::default()).map_err(|e| Error::Write(e.into()))?;
    let pcm = |p: &Planned| matches!(mkv.tracks[p.source].codec, Codec::Pcm { .. });
    let mut moved = Vec::new();
    for (at, (_, slot)) in slots.iter().enumerate() {
        match *slot {
            Slot::Moved(k) if pcm(&planned[k]) => {
                if track_bytes(src, planned[k].source)? != track_bytes(dst, at)? {
                    return Err(Error::NotLossless(format!("the audio of track {} differs", planned[k].source)));
                }
            }
            Slot::Moved(k) => moved.push((planned[k].source, at)),
            Slot::Side(j) => check_packets(&sides[j].path, dst, &[(0, at)])?,
        }
    }
    check_packets(src, dst, &moved)?;
    Ok(())
}

/// The manifest of an MKV-to-MP4 conversion, written when converting back would need it.
#[allow(clippy::too_many_arguments)]
fn mp4_manifest(
    dst: &Path,
    mkv: &MkvFile,
    planned: &[Planned],
    slots: &[(Option<usize>, Slot)],
    subs: &[usize],
    extra: Option<String>,
    report: &Report,
) -> Result<()> {
    let mut m = Manifest { extra, ..Default::default() };
    for (at, (_, slot)) in slots.iter().enumerate() {
        if let Slot::Moved(k) = *slot {
            let i = planned[k].source;
            m.tracks.push((at, i, mkv.tracks[i].uid));
        }
    }
    for (n, &i) in subs.iter().enumerate() {
        m.tracks.push((slots.len() + n, i, mkv.tracks[i].uid));
    }
    for t in &report.tracks {
        match &t.outcome {
            Outcome::Sidecar(p) => m.sidecars.push((t.index, mkv.tracks[t.index].uid, restore::file_name(p))),
            Outcome::Translated { sidecar: Some(p), .. } => m.originals.push((t.index, restore::file_name(p))),
            _ => {}
        }
    }
    if m.needed() {
        let c = Change::Set { system: System::Mdta, scope: Scope::File, key: restore::MP4_KEY.into(), value: Value::Text(m.render()) };
        tags::write(dst, &[c]).map_err(|e| Error::Write(e.into()))?;
    }
    Ok(())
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
            let data = mkv.read_sample(f, i, n).map_err(|e| Error::Read(e.into()))?;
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
    let spec = restore::spec_of(t);
    let mopts = MuxOptions { timestamp_scale: tick_ns, writing_app: "frontload".into(), ..Default::default() };
    let mut w = MkvWriter::new(BufWriter::new(File::create_new(&path)?), vec![spec], mopts).map_err(|e| Error::Write(e.into()))?;
    cleanup.0.push(path.clone());
    for (n, s) in t.samples.iter().enumerate() {
        let data = mkv.read_sample(f, i, n).map_err(|e| Error::Read(e.into()))?;
        let dur = (s.duration > 0).then(|| s.duration * tick_ns);
        w.write_frame(0, s.pts * tick_ns as i64, s.keyframe, &data, dur).map_err(|e| Error::Write(e.into()))?;
    }
    w.finish().map_err(|e| Error::Write(e.into()))?.into_inner().map_err(|e| Error::Io(e.into_error()))?.sync_all()?;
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
) -> Result<Vec<usize>> {
    let listed = subtitles::tracks(src).map_err(|e| Error::Read(e.into()))?;
    let mut added_tracks = Vec::new();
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
        let subs = subtitles::read(src, i).map_err(|e| Error::Read(e.into()))?;
        let topts = subtitles::TrackOptions {
            language: Some(iso639(&t.language)),
            name: (!t.name.is_empty()).then(|| t.name.clone()),
            default: t.default,
            uid: None,
        };
        let added = subtitles::add(dst, &subs, &topts).map_err(|e| Error::Write(e.into()))?;
        added_tracks.push(i);
        let lossy = matches!(subs.format, Format::Ass { .. }) || added.markup_dropped > 0 || added.overlaps_joined > 0;
        let sidecar = if lossy && opts.sidecars {
            let ext = subs.format.extension().unwrap_or("txt");
            let path = sidecar_path(dst, &format!("{i}.{}", iso639(&t.language)), ext);
            fs::write(&path, subs.render().map_err(|e| Error::Write(e.into()))?)?;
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
    Ok(added_tracks)
}

/// Whole-file text tags and the flat chapter list. Returns whether anything was left for the
/// extra sidecar.
/// A `TIMECODE` tag is left out when `timecode_back`: the timecode track it came from is back.
fn mkv_metadata_to_mp4(src: &Path, dst: &Path, found: &tags::Tags, title: Option<&str>, timecode_back: bool, report: &mut Report) -> Result<bool> {
    let mut leftover = false;
    let names = Names::default();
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
        if restore::is_manifest(&t.key) || (timecode_back && t.scope == Scope::File && t.key == "TIMECODE") {
            continue;
        }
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
        tags::write(dst, &changes).map_err(|e| Error::Write(e.into()))?;
    }
    let ch = crate::chapters::read(src).map_err(|e| Error::Read(e.into()))?;
    let marks = ch.marks();
    if !marks.is_empty() {
        crate::chapters::set_marks(dst, &marks).map_err(|e| Error::Write(e.into()))?;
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
    let wanted: &[u32] = if metadata { &[ebml::INFO, ebml::ATTACHMENTS, ebml::CHAPTERS, ebml::TAGS] } else { &[ebml::INFO, ebml::ATTACHMENTS] };
    let (head, elements) = restore::level1(src, wanted)?;
    let body: Vec<u8> = elements.into_iter().flat_map(|(_, b)| b).collect();
    let mut file = head;
    file.extend_from_slice(&[0x18, 0x53, 0x80, 0x67, 0x01]);
    file.extend_from_slice(&(body.len() as u64).to_be_bytes()[1..]);
    file.extend(body);
    fs::write(out, file)?;
    Ok(())
}

// ---- Attachments ------------------------------------------------------------------------------

/// What an attachment holding an MP4 tag says it is, so converting back restores the tag.
const TAG_ATTACHMENT: &str = "frontload: MP4 tag ";

fn ebml_size(n: u64) -> Vec<u8> {
    let mut v = vec![0x01];
    v.extend_from_slice(&n.to_be_bytes()[1..]);
    v
}

fn ebml_element(id: u32, body: &[u8]) -> Vec<u8> {
    let mut out: Vec<u8> = id.to_be_bytes().iter().copied().skip_while(|b| *b == 0).collect();
    out.extend(ebml_size(body.len() as u64));
    out.extend_from_slice(body);
    out
}

fn ebml_uint(id: u32, v: u64) -> Vec<u8> {
    let b: Vec<u8> = v.to_be_bytes().iter().copied().skip_while(|b| *b == 0).collect();
    ebml_element(id, if b.is_empty() { &[0] } else { &b })
}

/// An `AttachedFile` element.
fn attached_file(name: &str, mime: &str, description: Option<&str>, data: &[u8]) -> Vec<u8> {
    let mut body = Vec::new();
    if let Some(d) = description {
        body.extend(ebml_element(0x467E, d.as_bytes()));
    }
    body.extend(ebml_element(0x466E, name.as_bytes()));
    body.extend(ebml_element(0x4660, mime.as_bytes()));
    body.extend(ebml_element(0x465C, data));
    body.extend(ebml_uint(0x46AE, crate::chapters::new_uid()));
    ebml_element(0x61A7, &body)
}

/// Add level-1 `elements` at the end of the Segment of the Matroska file at `path`, which must
/// have a known Segment size.
fn append_to_segment(path: &Path, elements: &[u8]) -> Result<()> {
    use std::io::{Seek, SeekFrom, Write};
    use std::os::unix::fs::FileExt;
    let mut f = fs::OpenOptions::new().read(true).write(true).open(path)?;
    let mut head = vec![0u8; 64];
    let n = f.read_at(&mut head, 0)?;
    head.truncate(n);
    let bad = |what: &str| Error::Write(format!("the new file's {what} does not parse").into());
    let doc = fastmkv::ebml::header(&head, 0).map_err(|_| bad("EBML header"))?;
    let seg_at = (doc.width() + doc.size.unwrap_or(0)) as usize;
    let mut sh = vec![0u8; 16];
    f.read_exact_at(&mut sh, seg_at as u64)?;
    let seg = fastmkv::ebml::header(&sh, 0).map_err(|_| bad("Segment"))?;
    let size = seg.size.ok_or_else(|| bad("Segment size"))?;
    let new = size + elements.len() as u64;
    let w = usize::from(seg.size_len);
    if w < 8 && new >= (1u64 << (7 * w)) - 1 {
        return Err(Error::Write("the Segment's size field is too short to grow".into()));
    }
    let mut field = new.to_be_bytes()[8 - w..].to_vec();
    field[0] |= 0x80 >> (w - 1);
    f.write_all_at(&field, (seg_at + usize::from(seg.id_len)) as u64)?;
    f.seek(SeekFrom::Start(seg_at as u64 + seg.width() + size))?;
    f.write_all(elements)?;
    f.sync_all()?;
    Ok(())
}

/// The file name and media type for a picture.
fn picture_kind(format: tags::ImageFormat) -> (&'static str, &'static str) {
    match format {
        tags::ImageFormat::Jpeg => ("jpg", "image/jpeg"),
        tags::ImageFormat::Png => ("png", "image/png"),
        tags::ImageFormat::Bmp => ("bmp", "image/bmp"),
    }
}

/// MP4 tags that are not text, as Matroska attachments: cover art as `cover.jpg` (the name
/// Matroska players look for), anything else under a description that names the tag. Returns the
/// `AttachedFile` elements and how many tags they hold; a tag whose data `skip` accepts is left out.
fn tag_attachments(found: &tags::Tags, skip: &dyn Fn(&[u8]) -> bool) -> (Vec<u8>, usize) {
    let mut files = Vec::new();
    let mut n = 0;
    let mut covers = 0;
    for t in found.tags.iter().filter(|t| t.scope == Scope::File) {
        if let Value::Image { data, .. } | Value::Binary(data) = &t.value
            && skip(data)
        {
            continue;
        }
        match &t.value {
            Value::Image { format, data } if t.key == "covr" => {
                let (ext, mime) = picture_kind(*format);
                let name = if covers == 0 { format!("cover.{ext}") } else { format!("cover{}.{ext}", covers + 1) };
                covers += 1;
                files.extend(attached_file(&name, mime, Some(&format!("{TAG_ATTACHMENT}{:?} covr", t.system)), data));
            }
            Value::Image { format, data } => {
                let (ext, mime) = picture_kind(*format);
                files.extend(attached_file(
                    &format!("{}.{ext}", safe_name(&t.key)),
                    mime,
                    Some(&format!("{TAG_ATTACHMENT}{:?} {}", t.system, t.key)),
                    data,
                ));
            }
            Value::Binary(data) => {
                let d = format!("{TAG_ATTACHMENT}{:?} {}", t.system, t.key);
                files.extend(attached_file(&format!("{}.bin", safe_name(&t.key)), "application/octet-stream", Some(&d), data));
            }
            _ => continue,
        }
        n += 1;
    }
    (files, n)
}

fn safe_name(key: &str) -> String {
    key.chars().map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' }).collect()
}

fn system_named(s: &str) -> Option<System> {
    Some(match s {
        "Mdta" => System::Mdta,
        "Ilst" => System::Ilst,
        "Udta" => System::Udta,
        _ => return None,
    })
}

/// Matroska attachments that are MP4 tags: cover art (an image whose name starts `cover`), and
/// those an earlier conversion wrote with a description naming the tag.
fn attachment_tags(mkv: &MkvFile, f: &File) -> Result<Vec<Change>> {
    use std::os::unix::fs::FileExt;
    let mut changes = Vec::new();
    let mut cover_done = false;
    for a in &mkv.attachments {
        let named = a
            .description
            .as_deref()
            .and_then(|d| d.strip_prefix(TAG_ATTACHMENT))
            .and_then(|r| r.split_once(' '))
            .and_then(|(s, k)| Some((system_named(s)?, k.to_string())));
        let image = match a.media_type.as_str() {
            "image/jpeg" | "image/jpg" => Some(tags::ImageFormat::Jpeg),
            "image/png" => Some(tags::ImageFormat::Png),
            "image/bmp" => Some(tags::ImageFormat::Bmp),
            _ => None,
        };
        let cover = image.is_some() && a.name.to_ascii_lowercase().starts_with("cover");
        if named.is_none() && !(cover && !cover_done) {
            continue;
        }
        let mut data = vec![0u8; usize::try_from(a.data_size).map_err(|_| Error::Unsupported("an attachment too large to hold".into()))?];
        f.read_exact_at(&mut data, a.data_offset)?;
        let (system, key) = named.unwrap_or((System::Ilst, "covr".into()));
        let value = match image {
            Some(format) if key == "covr" || a.media_type.starts_with("image/") => Value::Image { format, data },
            _ => Value::Binary(data),
        };
        cover_done |= key == "covr";
        changes.push(Change::Set { system, scope: Scope::File, key, value });
    }
    Ok(changes)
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
    if t.kind == isobmff::TrackKind::Video {
        match t.display_rotation() {
            Some(0) => {}
            Some(q) => spec.projection = Some(matroska::Projection { projection_type: 0, yaw: 0.0, pitch: 0.0, roll: -90.0 * f64::from(q) }),
            None => {}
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
    let mp4 = isobmff::open(&f).map_err(|e| Error::Read(e.into()))?;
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

    // Converting back: the manifest an earlier conversion left, and the sidecars it names.
    let found = tags::read(src).map_err(|e| Error::Read(e.into()))?;
    let back = restore::find(&found);
    let sides = match &back {
        Some(m) => restore::mkv_sidecars(src, m, &mut report.notes)?,
        None => Vec::new(),
    };
    if let Some(m) = &back {
        for (spec, p) in specs.iter_mut().zip(&planned) {
            spec.uid = m.uid(p.source);
        }
    }
    let extra = Restored::read(src, back.as_ref(), &mut report)?;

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
        if t.kind == isobmff::TrackKind::Video && t.display_rotation().is_none() {
            report.notes.push(format!("track {} has a display matrix that mirrors or skews the picture, which Matroska cannot say", p.source));
        }
        if !t.enabled {
            report.notes.push(format!("track {} is disabled in the MP4; Matroska track {} is not default", p.source, k + 1));
        }
    }
    specs.extend(sides.iter().map(|s| s.spec.clone()));
    for s in &sides {
        if let restore::MkvSide::Mkv { path, .. } = &s.side {
            report.notes.push(format!("the original's track {} came back from {}", s.orig, restore::file_name(path)));
        } else {
            report.notes.push(format!("the original's track {} came back from its .sup", s.orig));
        }
    }

    let attached = write_mkv_media(src, dst, &mp4, &f, &planned, &sides, specs, early, &extra, &found, &mut cleanup)?;
    let mut edits = Vec::new();
    for (k, p) in planned.iter().enumerate() {
        edits.push((k, crate::tracks::Edit { default: Some(mp4.tracks[p.source].enabled), ..Default::default() }));
    }
    crate::tracks::change(dst, &crate::tracks::Changes { edits, order: None }).map_err(|e| Error::Write(e.into()))?;

    let subs = mp4_subtitles_to_mkv(src, dst, &mp4, &text_tracks, back.as_ref(), opts, &mut report, &mut cleanup)?;
    mp4_metadata_to_mkv(src, dst, &found, timecode, attached, &extra, &mut report)?;

    mkv_order_and_manifest(dst, &mp4, &planned, &sides, &subs, back.as_ref(), &report)?;
    cleanup.keep();
    Ok(report)
}

/// Write the media of an MP4-to-MKV conversion, with the tracks and elements that come back, to a
/// file beside the destination, copy it into the policy layout, and check every packet. Returns
/// how many MP4 tags became attachments.
#[allow(clippy::too_many_arguments)]
fn write_mkv_media(
    src: &Path,
    dst: &Path,
    mp4: &isobmff::Mp4File,
    f: &File,
    planned: &[MkvPlanned],
    sides: &[restore::MkvSideTrack],
    specs: Vec<TrackSpec>,
    early: i64,
    extra: &Restored,
    found: &tags::Tags,
    cleanup: &mut Cleanup,
) -> Result<usize> {
    let side_frames: Vec<Vec<(i64, bool)>> = sides.iter().map(restore::MkvSideTrack::frames).collect();
    let stage = crate::inplace::Stage::beside(dst)?;
    let tmp = stage.path.clone();
    let mopts = MuxOptions {
        timestamp_scale: MKV_TICK_NS,
        writing_app: "frontload".into(),
        cluster_duration_ns: 2_000_000_000,
        title: extra.title.clone(),
        ..Default::default()
    };
    let mut w = MkvWriter::new(BufWriter::with_capacity(1 << 20, File::create_new(&tmp)?), specs, mopts).map_err(|e| Error::Write(e.into()))?;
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
    for (j, frames) in side_frames.iter().enumerate() {
        order.extend(frames.iter().enumerate().map(|(n, f)| (f.0, planned.len() + j, n)));
    }
    order.sort_unstable();
    for (_, k, n) in order {
        if k >= planned.len() {
            let j = k - planned.len();
            let (data, dur) = sides[j].frame(n)?;
            let (pts, key) = side_frames[j][n];
            w.write_frame(k, pts - early, key, &data, dur).map_err(|e| Error::Write(e.into()))?;
            continue;
        }
        let p = &planned[k];
        let (r, pts, key) = &p.frames[n];
        let data = if r.len() == 1 {
            mp4.read_sample(f, p.source, r.start).map_err(|e| Error::Read(e.into()))?
        } else {
            use std::os::unix::fs::FileExt;
            let ss = &mp4.tracks[p.source].samples[r.clone()];
            let mut d = vec![0u8; ss.iter().map(|x| x.size as usize).sum()];
            f.read_exact_at(&mut d, ss[0].offset)?;
            d
        };
        w.write_frame(k, *pts, *key, &data, None).map_err(|e| Error::Write(e.into()))?;
    }
    w.finish().map_err(|e| Error::Write(e.into()))?.into_inner().map_err(|e| Error::Io(e.into_error()))?.sync_all()?;

    // Non-text tags become attachments, beside the attachments that come back, unless they came
    // from one of those.
    let came_back = restore::attachment_data(extra.attachments.as_deref().unwrap_or_default());
    let (files, attached) = tag_attachments(found, &|d| came_back.iter().any(|a| a == d));
    let mut elements = Vec::new();
    match &extra.attachments {
        Some(a) => {
            let mut body: Vec<u8> = restore::children(a).into_iter().flat_map(|(id, b)| ebml_element(id, b)).collect();
            body.extend(files);
            elements.extend(ebml_element(fastmkv::ebml::ATTACHMENTS, &body));
        }
        None if !files.is_empty() => elements.extend(ebml_element(fastmkv::ebml::ATTACHMENTS, &files)),
        None => {}
    }
    for e in [&extra.chapters, &extra.tags].into_iter().flatten() {
        elements.extend_from_slice(e);
    }
    if !elements.is_empty() {
        append_to_segment(&tmp, &elements)?;
    }
    cleanup.0.push(dst.to_path_buf());
    crate::mkv::copy::copy(&tmp, dst, Default::default()).map_err(|e| Error::Write(e.into()))?;
    let moved: Vec<(usize, usize)> = planned.iter().enumerate().filter(|(_, p)| !p.joined).map(|(k, p)| (p.source, k)).collect();
    check_packets(src, dst, &moved)?;
    for (k, p) in planned.iter().enumerate().filter(|(_, p)| p.joined) {
        if track_bytes(src, p.source)? != track_bytes(dst, k)? {
            return Err(Error::NotLossless(format!("the audio of track {} differs", p.source)));
        }
    }
    for (j, s) in sides.iter().enumerate() {
        if let restore::MkvSide::Mkv { path, .. } = &s.side {
            check_packets(path, dst, &[(0, planned.len() + j)])?;
        }
    }
    Ok(attached)
}

/// Put the tracks back in the original's order when converting back, and write the manifest
/// when converting back from this file would need it.
fn mkv_order_and_manifest(
    dst: &Path,
    mp4: &isobmff::Mp4File,
    planned: &[MkvPlanned],
    sides: &[restore::MkvSideTrack],
    subs: &[usize],
    back: Option<&Manifest>,
    report: &Report,
) -> Result<()> {
    // Where each track of the new file came from, in the original when converting back.
    let mut from: Vec<(usize, Option<usize>)> = planned.iter().map(|p| (p.source, back.and_then(|m| m.original(p.source)))).collect();
    from.extend(sides.iter().map(|s| (usize::MAX, Some(s.orig))));
    from.extend(subs.iter().map(|&i| (i, back.and_then(|m| m.original(i)))));
    let mut order: Vec<usize> = (0..from.len()).collect();
    if back.is_some() {
        order.sort_by_key(|&k| (from[k].1.unwrap_or(usize::MAX), k));
        if order.iter().enumerate().any(|(a, b)| a != *b) {
            crate::tracks::change(dst, &crate::tracks::Changes { edits: Vec::new(), order: Some(order.clone()) })
                .map_err(|e| Error::Write(e.into()))?;
        }
    }

    // The manifest, for converting back.
    let mut m = Manifest::default();
    for (here, &k) in order.iter().enumerate() {
        if from[k].0 != usize::MAX {
            m.tracks.push((here, from[k].0, 0));
        }
    }
    for t in &report.tracks {
        if let Outcome::Sidecar(p) = &t.outcome {
            m.sidecars.push((t.index, 0, restore::file_name(p)));
        }
    }
    for (i, t) in mp4.tracks.iter().enumerate() {
        for (kind, ids) in t.references.iter().filter(|(k, _)| &k.0 != b"chap") {
            let to: Vec<usize> = ids.iter().filter_map(|id| mp4.tracks.iter().position(|t| t.id == *id)).collect();
            if !to.is_empty() {
                m.refs.push((i, kind.0, to));
            }
        }
    }
    if m.needed() {
        let c = Change::Set { system: System::Matroska, scope: Scope::File, key: restore::MKV_KEY.into(), value: Value::Text(m.render()) };
        tags::write(dst, &[c]).map_err(|e| Error::Write(e.into()))?;
    }
    Ok(())
}

/// What comes back from an `extra.mkv` sidecar: the Segment title, and the Attachments, Chapters
/// and Tags elements whole. Chapters come back only when the MP4's chapters are still the ones
/// they became; if they were changed since, the MP4's win.
#[derive(Default)]
struct Restored {
    title: Option<String>,
    attachments: Option<Vec<u8>>,
    chapters: Option<Vec<u8>>,
    tags: Option<Vec<u8>>,
}

impl Restored {
    fn read(src: &Path, back: Option<&Manifest>, report: &mut Report) -> Result<Restored> {
        use fastmkv::ebml;
        let Some(name) = back.and_then(|m| m.extra.as_deref()) else { return Ok(Restored::default()) };
        let Some(path) = restore::beside(src, name) else {
            report.notes.push(format!("the sidecar {name} is not beside the file: its attachments, chapters and tags do not come back"));
            return Ok(Restored::default());
        };
        let (_, elements) = restore::level1(&path, &[ebml::INFO, ebml::ATTACHMENTS, ebml::CHAPTERS, ebml::TAGS])?;
        let get = |id: u32| elements.iter().find(|e| e.0 == id).map(|e| e.1.clone());
        let mut r = Restored {
            title: get(ebml::INFO).and_then(|i| restore::info_title(&i)),
            attachments: get(ebml::ATTACHMENTS),
            chapters: None,
            tags: get(ebml::TAGS),
        };
        if let Some(ch) = get(ebml::CHAPTERS) {
            let near = |a: &crate::chapters::Mark, b: &crate::chapters::Mark| a.title == b.title && a.start_ns.abs_diff(b.start_ns) <= 1_000_000;
            let now = crate::chapters::read(src).map(|c| c.marks()).unwrap_or_default();
            let then = crate::chapters::read(&path).map(|c| c.marks()).unwrap_or_default();
            if now.is_empty() || (now.len() == then.len() && now.iter().zip(&then).all(|(a, b)| near(a, b))) {
                r.chapters = Some(ch);
            } else {
                report.notes.push(format!("the chapters were changed since {name} was written, so the MP4's are used"));
            }
        }
        report.notes.push(format!("the Segment title, attachments, chapters and tags came back from {name}"));
        Ok(r)
    }
}

/// The length and hash of all of a track's bytes in order, read in runs of adjacent samples,
/// for PCM, whose packets the two formats divide differently.
fn track_bytes(path: &Path, track: usize) -> Result<(u64, u64)> {
    use std::hash::Hasher;
    use std::os::unix::fs::FileExt;
    let f = File::open(path)?;
    let spans: Vec<(u64, u64)> = if is_matroska(path)? {
        let m = matroska::open(&f).map_err(|e| Error::Read(e.into()))?;
        let t = m.tracks.get(track).ok_or_else(|| Error::Read(format!("no track {track}").into()))?;
        if t.frame_prefix_len() > 0 {
            return Err(Error::Unsupported("PCM with stripped headers".into()));
        }
        t.samples.iter().map(|s| (s.offset, u64::from(s.size))).collect()
    } else {
        let m = isobmff::open(&f).map_err(|e| Error::Read(e.into()))?;
        m.tracks
            .get(track)
            .ok_or_else(|| Error::Read(format!("no track {track}").into()))?
            .samples
            .iter()
            .map(|s| (s.offset, u64::from(s.size)))
            .collect()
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
/// Returns the tracks added, in order.
fn mp4_subtitles_to_mkv(
    src: &Path,
    dst: &Path,
    mp4: &isobmff::Mp4File,
    which: &[usize],
    back: Option<&Manifest>,
    opts: &Options,
    report: &mut Report,
    cleanup: &mut Cleanup,
) -> Result<Vec<usize>> {
    let f = File::open(src)?;
    let mut added = Vec::new();
    for &i in which {
        let t = &mp4.tracks[i];
        let kind = "subtitle".to_string();
        let codec = t.entries.first().map_or_else(String::new, |e| String::from_utf8_lossy(&e.format.0).into_owned());
        // The original subtitles, when translating them lost something and they are beside the file.
        if let Some(path) = back.and_then(|m| m.original_subtitles(src, m.original(i)?)) {
            let subs = subtitles::parse_file(&path).map_err(|e| Error::Read(e.into()))?;
            let t = &mp4.tracks[i];
            let topts = subtitles::TrackOptions {
                language: Some(iso639(&t.language)),
                name: t.name.clone(),
                default: t.enabled,
                uid: back.and_then(|m| m.uid(i)),
            };
            subtitles::add(dst, &subs, &topts).map_err(|e| Error::Write(e.into()))?;
            added.push(i);
            let to = format!("{:?}", subs.format);
            report.notes.push(format!("track {i}: the original subtitles came back from {}", restore::file_name(&path)));
            report.tracks.push(TrackReport { index: i, kind, codec, outcome: Outcome::Translated { to, sidecar: None } });
            continue;
        }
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
        let topts = subtitles::TrackOptions {
            language: Some(iso639(&t.language)),
            name: t.name.clone(),
            default: t.enabled,
            uid: back.and_then(|m| m.uid(i)),
        };
        subtitles::add(dst, &subs, &topts).map_err(|e| Error::Write(e.into()))?;
        added.push(i);
        let to = if to == Format::WebVtt { "S_TEXT/WEBVTT" } else { "S_TEXT/UTF8" };
        report.tracks.push(TrackReport { index: i, kind, codec, outcome: Outcome::Translated { to: to.into(), sidecar: None } });
    }
    Ok(added)
}

/// Text tags and the flat chapter list, and the timecode as a `TIMECODE` tag.
fn mp4_metadata_to_mkv(
    src: &Path,
    dst: &Path,
    found: &tags::Tags,
    timecode: Option<String>,
    attached: usize,
    extra: &Restored,
    report: &mut Report,
) -> Result<()> {
    let names = Names::default();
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
        if restore::is_manifest(&t.key) {
            continue;
        }
        match (t.scope, text) {
            (Scope::File, Some(v)) => {
                let key = match names.common(t.system, &t.key).and_then(|c| names.keys(c).iter().find(|(s, _)| *s == System::Matroska)) {
                    Some((_, k)) => k.clone(),
                    None => t.key.clone(),
                };
                // The title that came back as the Segment's title is not also a tag.
                if key == "TITLE" && extra.title.as_deref() == Some(v.as_str()) {
                    report.tags_translated += 1;
                    continue;
                }
                set(key, v, &mut changes);
                report.tags_translated += 1;
            }
            (Scope::File, None) if matches!(t.value, Value::Image { .. } | Value::Binary(_)) => {}
            _ => report.tags_carried += 1,
        }
    }
    report.tags_translated += attached;
    if attached > 0 {
        report.notes.push(format!("{attached} tags that are not text, such as cover art, are attachments"));
    }
    if let Some(tc) = timecode {
        set("TIMECODE".into(), tc, &mut changes);
    }
    if report.tags_carried > 0 {
        report.notes.push(format!("{} tags for single tracks are not carried yet", report.tags_carried));
    }
    if !changes.is_empty() {
        tags::write(dst, &changes).map_err(|e| Error::Write(e.into()))?;
    }
    let marks = crate::chapters::read(src).map_err(|e| Error::Read(e.into()))?.marks();
    if extra.chapters.is_some() {
        report.chapters = crate::chapters::read(dst).map(|c| c.marks().len()).unwrap_or(marks.len());
    } else if !marks.is_empty() {
        crate::chapters::set_marks(dst, &marks).map_err(|e| Error::Write(e.into()))?;
        report.chapters = marks.len();
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    /// An E-AC-3 syncframe header of `words` 16-bit words, 48 kHz, six blocks.
    fn frame(strmtyp: u32, acmod: u32, lfeon: u32, words: u32, chanmap: Option<u32>) -> Vec<u8> {
        let mut w = Bits::default();
        for (v, n) in [(0x0B77, 16), (strmtyp, 2), (0, 3), (words - 1, 11), (0, 2), (3, 2), (acmod, 3), (lfeon, 1), (16, 5), (0, 5), (0, 1)] {
            w.put(v, n);
        }
        if strmtyp == 1 {
            match chanmap {
                Some(m) => {
                    w.put(1, 1);
                    w.put(m, 16);
                }
                None => w.put(0, 1),
            }
        }
        let mut out = w.out;
        out.resize(words as usize * 2, 0);
        out
    }

    fn fields(b: &[u8], widths: &[u32]) -> Vec<u32> {
        let mut r = Reader { b, n: 0 };
        widths.iter().map(|&n| r.get(n as usize).unwrap()).collect()
    }

    #[test]
    fn dec3_of_a_single_substream() {
        let d = dec3(&frame(0, 7, 1, 384, None)).unwrap();
        // data_rate, num_ind_sub, fscod, bsid, reserved, asvc, bsmod, acmod, lfeon, reserved, num_dep_sub, reserved
        assert_eq!(fields(&d, &[13, 3, 2, 5, 1, 1, 3, 3, 1, 3, 4, 1]), [192, 0, 0, 16, 0, 0, 0, 7, 1, 0, 0, 0]);
    }

    /// 7.1 as Blu-ray and streaming services carry it: 5.1 in the independent substream, and the
    /// back surround pair (chanmap bit 6) in a dependent one, which dec3 states as chan_loc bit 1.
    #[test]
    fn dec3_of_seven_one() {
        let mut p = frame(0, 7, 1, 384, None);
        p.extend(frame(1, 2, 0, 128, Some(1 << (15 - 6))));
        let d = dec3(&p).unwrap();
        assert_eq!(fields(&d, &[13, 3, 2, 5, 1, 1, 3, 3, 1, 3, 4, 9]), [256, 0, 0, 16, 0, 0, 0, 7, 1, 0, 1, 2]);
        // A dependent substream with no independent one before it, or bytes left over, is refused.
        assert!(dec3(&frame(1, 2, 0, 128, Some(0))).is_none());
        assert!(dec3(&p[..p.len() - 1]).is_none());
    }
}
