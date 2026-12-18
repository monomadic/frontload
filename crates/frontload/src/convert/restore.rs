//! Converting back: the manifest a conversion leaves in the new file, and reading the sidecars it
//! names, so that a file converted one way and back is the file it started as.
//!
//! The manifest is a short text tag, `com.frontload.convert` in MP4 and `FRONTLOAD_CONVERT` in
//! Matroska, written only when the conversion left something beside the file. One line each:
//!
//! ```text
//! frontload-convert 1
//! track 0 0 1234        this file's track 0 was the original's track 0, TrackUID 1234
//! sidecar 2 5678 film.2.fre.mka   the original's track 2 is in that file
//! original 3 film.3.ger.ass       the original subtitles of a translated track
//! extra film.extra.mkv            Matroska elements MP4 has no place for
//! ref 2 cdsc 0                    the original's track 2 referred to track 0 (MP4 `tref`)
//! ```
//!
//! Sidecars are looked for beside the file being converted, by the names the manifest gives.

use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::{Path, PathBuf};

use frontload_containers::matroska::{self, MkvFile, TrackKind, TrackSpec};
use fastmkv::ebml;

use super::{Error, Result};
use crate::tags::{self, Scope};

pub(super) const MP4_KEY: &str = "com.frontload.convert";
pub(super) const MKV_KEY: &str = "FRONTLOAD_CONVERT";
const FIRST_LINE: &str = "frontload-convert 1";

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(super) struct Manifest {
    /// (track here, track in the original, its Matroska TrackUID or 0).
    pub tracks: Vec<(usize, usize, u64)>,
    /// (track in the original, its TrackUID or 0, sidecar file name).
    pub sidecars: Vec<(usize, u64, String)>,
    /// (track in the original, file name of its original subtitles).
    pub originals: Vec<(usize, String)>,
    pub extra: Option<String>,
    /// (track in the original, reference kind, the tracks it refers to, in the original).
    pub refs: Vec<(usize, [u8; 4], Vec<usize>)>,
}

impl Manifest {
    /// Whether converting back needs it: something is beside the file, or tracks refer to others.
    pub fn needed(&self) -> bool {
        !self.sidecars.is_empty() || !self.originals.is_empty() || self.extra.is_some() || !self.refs.is_empty()
    }

    pub fn render(&self) -> String {
        let mut out = vec![FIRST_LINE.to_string()];
        out.extend(self.tracks.iter().map(|(h, o, u)| format!("track {h} {o} {u}")));
        out.extend(self.sidecars.iter().map(|(o, u, n)| format!("sidecar {o} {u} {n}")));
        out.extend(self.originals.iter().map(|(o, n)| format!("original {o} {n}")));
        out.extend(self.extra.iter().map(|n| format!("extra {n}")));
        for (o, k, to) in &self.refs {
            let to: Vec<String> = to.iter().map(usize::to_string).collect();
            out.push(format!("ref {o} {} {}", String::from_utf8_lossy(k), to.join(",")));
        }
        out.join("\n")
    }

    pub fn parse(text: &str) -> Option<Manifest> {
        let mut lines = text.lines();
        if lines.next()?.trim() != FIRST_LINE {
            return None;
        }
        let mut m = Manifest::default();
        for line in lines {
            let mut w = line.splitn(2, ' ');
            let (kind, rest) = (w.next()?, w.next().unwrap_or(""));
            let mut f = rest.splitn(3, ' ');
            match kind {
                "track" => m.tracks.push((f.next()?.parse().ok()?, f.next()?.parse().ok()?, f.next()?.parse().ok()?)),
                "sidecar" => m.sidecars.push((f.next()?.parse().ok()?, f.next()?.parse().ok()?, f.next()?.to_string())),
                "original" => {
                    let mut f = rest.splitn(2, ' ');
                    m.originals.push((f.next()?.parse().ok()?, f.next()?.to_string()));
                }
                "extra" => m.extra = Some(rest.to_string()),
                "ref" => {
                    let o = f.next()?.parse().ok()?;
                    let k: [u8; 4] = f.next()?.as_bytes().try_into().ok()?;
                    let to = f.next()?.split(',').map(str::parse).collect::<std::result::Result<Vec<usize>, _>>().ok()?;
                    m.refs.push((o, k, to));
                }
                _ => {}
            }
        }
        Some(m)
    }

    /// The original track of this file's track `here`.
    pub fn original(&self, here: usize) -> Option<usize> {
        self.tracks.iter().find(|t| t.0 == here).map(|t| t.1)
    }

    /// The Matroska TrackUID of this file's track `here`, when it had one.
    pub fn uid(&self, here: usize) -> Option<u64> {
        self.tracks.iter().find(|t| t.0 == here).map(|t| t.2).filter(|&u| u != 0)
    }

    /// The original subtitles of the original track `orig`, when they are beside `src`.
    pub fn original_subtitles(&self, src: &Path, orig: usize) -> Option<PathBuf> {
        self.originals.iter().find(|o| o.0 == orig).and_then(|(_, n)| beside(src, n))
    }
}

pub(super) fn is_manifest(key: &str) -> bool {
    key == MP4_KEY || key == MKV_KEY
}

/// The manifest among a file's tags, if a conversion left one.
pub(super) fn find(found: &tags::Tags) -> Option<Manifest> {
    found.tags.iter().filter(|t| t.scope == Scope::File && is_manifest(&t.key)).find_map(|t| match &t.value {
        tags::Value::Text(s) => Manifest::parse(s),
        _ => None,
    })
}

pub(super) fn file_name(p: &Path) -> String {
    p.file_name().map(|n| n.to_string_lossy().into_owned()).unwrap_or_default()
}

/// The file `name` beside `src`, if it is there. Only a plain file name is taken: a manifest
/// cannot point anywhere else.
pub(super) fn beside(src: &Path, name: &str) -> Option<PathBuf> {
    if name.is_empty() || name.contains('/') || name.contains('\\') || name == "." || name == ".." {
        return None;
    }
    let p = src.parent().unwrap_or(Path::new(".")).join(name);
    p.is_file().then_some(p)
}

// ---- Matroska elements ------------------------------------------------------------------------

/// Whole elements, each with its id.
pub(super) type Elements = Vec<(u32, Vec<u8>)>;

/// The EBML header and the level-1 elements with `ids` of the Matroska file at `path`, each whole,
/// in file order. Reads only those, skipping the rest by their sizes.
pub(super) fn level1(path: &Path, ids: &[u32]) -> Result<(Vec<u8>, Elements)> {
    let f = File::open(path)?;
    let len = f.metadata()?.len();
    let mut head = vec![0u8; 16];
    let read_head = |at: u64, head: &mut Vec<u8>| -> Result<ebml::Header> {
        head.resize(16.min((len - at) as usize), 0);
        f.read_exact_at(head, at)?;
        ebml::header(head, at).map_err(|e| Error::Read(e.into()))
    };
    let doc = read_head(0, &mut head)?;
    let head_len = doc.width() + doc.size.unwrap_or(0);
    let mut doc_bytes = vec![0u8; head_len as usize];
    f.read_exact_at(&mut doc_bytes, 0)?;
    let seg = read_head(head_len, &mut head)?;
    let start = head_len + seg.width();
    let end = seg.size.map_or(len, |s| (start + s).min(len));
    let mut out = Vec::new();
    let mut at = start;
    while at < end {
        let Ok(h) = read_head(at, &mut head) else { break };
        let Some(size) = h.size else { break };
        let total = h.width() + size;
        if at + total > end {
            break;
        }
        if ids.contains(&h.id) {
            let mut b = vec![0u8; total as usize];
            f.read_exact_at(&mut b, at)?;
            out.push((h.id, b));
        }
        at += total;
    }
    Ok((doc_bytes, out))
}

/// The children of a whole element: (id, payload).
pub(super) fn children(element: &[u8]) -> Vec<(u32, &[u8])> {
    let mut out = Vec::new();
    let Ok(h) = ebml::header(element, 0) else { return out };
    let mut at = h.width() as usize;
    while at < element.len() {
        let Ok(c) = ebml::header(&element[at..], at as u64) else { break };
        let Some(size) = c.size else { break };
        let (s, e) = (at + c.width() as usize, at + c.width() as usize + size as usize);
        if e > element.len() {
            break;
        }
        out.push((c.id, &element[s..e]));
        at = e;
    }
    out
}

/// The `FileData` of every attachment in an `Attachments` element.
pub(super) fn attachment_data(attachments: &[u8]) -> Vec<Vec<u8>> {
    let mut out = Vec::new();
    let Ok(h) = ebml::header(attachments, 0) else { return out };
    let mut at = h.width() as usize;
    while at < attachments.len() {
        let Ok(c) = ebml::header(&attachments[at..], 0) else { break };
        let Some(size) = c.size else { break };
        let e = at + c.width() as usize + size as usize;
        if e > attachments.len() {
            break;
        }
        if c.id == 0x61A7 {
            out.extend(children(&attachments[at..e]).into_iter().filter(|(id, _)| *id == 0x465C).map(|(_, d)| d.to_vec()));
        }
        at = e;
    }
    out
}

/// The `Title` in an `Info` element.
pub(super) fn info_title(info: &[u8]) -> Option<String> {
    children(info).into_iter().find(|(id, _)| *id == ebml::TITLE).map(|(_, d)| String::from_utf8_lossy(d).into_owned())
}

// ---- Track sidecars ---------------------------------------------------------------------------

/// A Matroska track as a [`TrackSpec`] for a new file, keeping everything the writer can say.
pub(super) fn spec_of(t: &matroska::Track) -> TrackSpec {
    let mut spec = TrackSpec::new(t.kind, t.codec_id.clone());
    spec.codec_private = t.codec_private.clone();
    spec.default_duration_ns = t.default_duration_ns;
    spec.language = Some(t.language.clone());
    spec.name = (!t.name.is_empty()).then(|| t.name.clone());
    spec.video_size = t.video.as_ref().map(|v| (v.pixel_width, v.pixel_height));
    spec.color = t.video.as_ref().and_then(|v| v.color.clone());
    spec.projection = t.video.as_ref().and_then(|v| v.projection.clone());
    spec.audio = t.audio.as_ref().map(|a| (a.sampling_frequency, a.channels, a.bit_depth));
    spec.codec_delay_ns = t.codec_delay_ns;
    spec.seek_pre_roll_ns = t.seek_pre_roll_ns;
    spec
}

/// A track coming back from a sidecar into a Matroska file.
pub(super) enum MkvSide {
    /// A one-track Matroska file.
    Mkv { path: PathBuf, file: File, mkv: Box<MkvFile> },
    /// PGS subtitles from a `.sup`: (time in ns, block).
    Sup(Vec<(i64, Vec<u8>)>),
}

pub(super) struct MkvSideTrack {
    pub orig: usize,
    pub spec: TrackSpec,
    pub side: MkvSide,
}

impl MkvSideTrack {
    /// Each frame: time in ns, key flag.
    pub fn frames(&self) -> Vec<(i64, bool)> {
        match &self.side {
            MkvSide::Mkv { mkv, .. } => {
                let tick = mkv.info.timestamp_scale.max(1) as i64;
                mkv.tracks[0].samples.iter().map(|s| (s.pts * tick, s.keyframe)).collect()
            }
            MkvSide::Sup(blocks) => blocks.iter().map(|b| (b.0, true)).collect(),
        }
    }

    pub fn frame(&self, n: usize) -> Result<(Vec<u8>, Option<u64>)> {
        match &self.side {
            MkvSide::Mkv { file, mkv, .. } => {
                let s = &mkv.tracks[0].samples[n];
                let tick = mkv.info.timestamp_scale.max(1);
                let data = mkv.read_sample(file, 0, n).map_err(|e| Error::Read(e.into()))?;
                Ok((data, (s.duration > 0).then(|| s.duration * tick)))
            }
            MkvSide::Sup(blocks) => Ok((blocks[n].1.clone(), None)),
        }
    }
}

/// PGS segments from a `.sup` (each `PG`, pts and dts at 90 kHz, then the segment) as Matroska
/// blocks: the segments that share a time make one block.
pub(super) fn sup_blocks(data: &[u8]) -> Option<Vec<(i64, Vec<u8>)>> {
    let mut out: Vec<(i64, Vec<u8>)> = Vec::new();
    let mut at = 0;
    let mut last_pts = None;
    while at < data.len() {
        let h = data.get(at..at + 13)?;
        if &h[..2] != b"PG" {
            return None;
        }
        let pts = u32::from_be_bytes([h[2], h[3], h[4], h[5]]);
        let len = usize::from(u16::from_be_bytes([h[11], h[12]]));
        let seg = data.get(at + 10..at + 13 + len)?;
        match out.last_mut() {
            Some(b) if last_pts == Some(pts) => b.1.extend_from_slice(seg),
            _ => out.push((i64::from(pts) * 100_000 / 9, seg.to_vec())),
        }
        last_pts = Some(pts);
        at += 13 + len;
    }
    Some(out)
}

/// The Matroska track sidecars the manifest names that are beside `src`, each with the spec to
/// write it with, its TrackUID and language restored.
pub(super) fn mkv_sidecars(src: &Path, m: &Manifest, notes: &mut Vec<String>) -> Result<Vec<MkvSideTrack>> {
    let mut out = Vec::new();
    for (orig, uid, name) in &m.sidecars {
        let Some(path) = beside(src, name) else {
            notes.push(format!("the sidecar {name} with the original's track {orig} is not beside the file"));
            continue;
        };
        let ext = path.extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        let mut track = if ext == "sup" {
            let data = std::fs::read(&path)?;
            let Some(blocks) = sup_blocks(&data) else {
                notes.push(format!("the sidecar {name} is not PGS subtitles"));
                continue;
            };
            let mut spec = TrackSpec::new(TrackKind::Subtitle, "S_HDMV/PGS");
            // film.4.eng.sup: the language is the part before the extension.
            spec.language = name.rsplit('.').nth(1).map(str::to_string);
            MkvSideTrack { orig: *orig, spec, side: MkvSide::Sup(blocks) }
        } else if matches!(ext.as_str(), "mka" | "mks" | "mkv" | "webm") {
            let file = File::open(&path)?;
            let mkv = matroska::open(&file).map_err(|e| Error::Read(format!("{name}: {e}").into()))?;
            if mkv.tracks.len() != 1 {
                notes.push(format!("the sidecar {name} does not hold one track"));
                continue;
            }
            let spec = spec_of(&mkv.tracks[0]);
            MkvSideTrack { orig: *orig, spec, side: MkvSide::Mkv { path, file, mkv: Box::new(mkv) } }
        } else {
            // An MP4 sidecar: it goes back into MP4, not here.
            continue;
        };
        track.spec.uid = Some(*uid).filter(|&u| u != 0);
        out.push(track);
    }
    Ok(out)
}

/// A track coming back from a one-track MP4/MOV sidecar into an MP4.
pub(super) struct Mp4SideTrack {
    pub orig: usize,
    pub path: PathBuf,
    pub file: File,
    pub mp4: frontload_containers::isobmff::Mp4File,
}

pub(super) fn mp4_sidecars(src: &Path, m: &Manifest, notes: &mut Vec<String>) -> Result<Vec<Mp4SideTrack>> {
    let mut out = Vec::new();
    for (orig, _, name) in &m.sidecars {
        let ext = Path::new(name).extension().and_then(|e| e.to_str()).unwrap_or("").to_ascii_lowercase();
        if !matches!(ext.as_str(), "mp4" | "mov" | "m4v" | "m4a") {
            continue;
        }
        let Some(path) = beside(src, name) else {
            notes.push(format!("the sidecar {name} with the original's track {orig} is not beside the file"));
            continue;
        };
        let file = File::open(&path)?;
        let mp4 = frontload_containers::isobmff::open(&file).map_err(|e| Error::Read(format!("{name}: {e}").into()))?;
        if mp4.tracks.len() != 1 || mp4.tracks[0].entries.len() != 1 {
            notes.push(format!("the sidecar {name} does not hold one track"));
            continue;
        }
        out.push(Mp4SideTrack { orig: *orig, path, file, mp4 });
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn manifest_round_trips() {
        let m = Manifest {
            tracks: vec![(0, 0, 11), (1, 2, 0)],
            sidecars: vec![(1, 12, "a film.1.fre.mka".into())],
            originals: vec![(3, "a film.3.ger.ass".into())],
            extra: Some("a film.extra.mkv".into()),
            refs: vec![(2, *b"cdsc", vec![0, 1])],
        };
        assert_eq!(Manifest::parse(&m.render()), Some(m));
        assert_eq!(Manifest::parse("something else"), None);
    }

    #[test]
    fn sidecar_names_stay_beside_the_file() {
        let src = Path::new("/tmp/film.mp4");
        assert_eq!(beside(src, "../etc/passwd"), None);
        assert_eq!(beside(src, "/etc/passwd"), None);
    }
}
