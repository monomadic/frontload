//! One chapter interface over Matroska chapters, the MP4 chapter list (`chpl`) and QuickTime
//! chapter tracks.
//!
//! [`read`] gives Matroska's full model: editions, nesting, UIDs, hidden and ordered flags and a
//! title per language. Most apps want [`Chapters::marks`], a flat list of start, end and title.
//! [`write`] takes the full model, and [`set_marks`] the flat list.
//!
//! MP4 and MOV files get both forms players read: the `chpl` list and a chapter track. They
//! hold one flat list, so a model with more than one edition or with nested chapters is
//! refused for them rather than flattened. A chapter track's samples go in a small `mdat` at
//! the end of the spare room after the `moov`, so the `moov` keeps its own room to grow into.
//!
//! As with tags, a change that fits is written in place through [`crate::inplace`]; one that
//! does not goes through a checked copy with fresh room that then replaces the file.

use std::collections::hash_map::RandomState;
use std::fs::File;
use std::hash::{BuildHasher, Hasher};
use std::path::Path;

pub use craft_media::matroska::{Chapter, ChapterDisplay, Edition};

use crate::inplace::{self, Patch};
use crate::tags::mp4::{Bx, child, family, header, put, put_header, read_at, top_level, track_id};
pub use crate::tags::{Error, Result, Written};
use crate::tags::{Family, replace_with_copy};

/// A chapter in the flat view: where it starts and ends, in nanoseconds, and its title.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Mark {
    pub start_ns: u64,
    /// `None` when the file does not say: the chapter runs to the next one, or the end.
    pub end_ns: Option<u64>,
    pub title: String,
}

/// Where chapters were found.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Source {
    Matroska,
    /// A QuickTime chapter track: a text track named by another track's `tref/chap`.
    ChapterTrack,
    /// The Nero chapter list, `moov/udta/chpl`.
    Chpl,
}

/// A file's chapters.
#[derive(Clone, Debug, Default, PartialEq)]
pub struct Chapters {
    pub editions: Vec<Edition>,
    /// Every form the file holds chapters in. An MP4 with both a chapter track and a `chpl`
    /// list is read from the track.
    pub found_in: Vec<Source>,
}

impl Chapters {
    /// The flat view: the top-level chapters of the default edition (or the first one shown),
    /// leaving out hidden and disabled ones, each with its first title.
    pub fn marks(&self) -> Vec<Mark> {
        let shown = |e: &&Edition| !e.hidden;
        let Some(e) = self.editions.iter().filter(shown).find(|e| e.default).or_else(|| self.editions.iter().find(shown)).or(self.editions.first())
        else {
            return Vec::new();
        };
        e.chapters
            .iter()
            .filter(|c| !c.hidden && c.enabled)
            .map(|c| Mark { start_ns: c.start_ns, end_ns: c.end_ns, title: c.title().unwrap_or_default().to_string() })
            .collect()
    }

    /// One edition holding `marks`, each chapter titled in an undetermined language. UIDs are
    /// made when the chapters are written.
    pub fn from_marks(marks: &[Mark]) -> Chapters {
        let chapters = marks
            .iter()
            .map(|m| Chapter {
                uid: 0,
                string_uid: None,
                start_ns: m.start_ns,
                end_ns: m.end_ns,
                hidden: false,
                enabled: true,
                displays: vec![ChapterDisplay {
                    string: m.title.clone(),
                    languages: vec!["und".into()],
                    languages_bcp47: Vec::new(),
                    countries: Vec::new(),
                }],
                children: Vec::new(),
            })
            .collect();
        let editions =
            if marks.is_empty() { Vec::new() } else { vec![Edition { uid: None, hidden: false, default: true, ordered: false, chapters }] };
        Chapters { editions, found_in: Vec::new() }
    }
}

fn is_matroska(path: &Path) -> Result<bool> {
    use std::io::Read;
    let mut head = [0u8; 4];
    let n = File::open(path)?.read(&mut head)?;
    Ok(n == 4 && head == [0x1A, 0x45, 0xDF, 0xA3])
}

/// The chapters of the file at `path`.
pub fn read(path: &Path) -> Result<Chapters> {
    if is_matroska(path)? {
        let f = crate::mkv::open(File::open(path)?).map_err(|e| Error::Malformed(e.to_string()))?;
        let found_in = if f.chapters.is_empty() { Vec::new() } else { vec![Source::Matroska] };
        return Ok(Chapters { editions: f.chapters, found_in });
    }
    let file = File::open(path)?;
    let m = craft_media::isobmff::open(&file).map_err(|e| Error::Malformed(e.to_string()))?;
    let marks = m.read_chapters(&file).map_err(|e| Error::Malformed(e.to_string()))?;
    let mut found_in = Vec::new();
    let has_track = m.tracks.iter().any(|t| t.references.iter().any(|(k, _)| k == b"chap"));
    if has_track && !marks.is_empty() {
        found_in.push(Source::ChapterTrack);
    }
    if !m.chpl_chapters.is_empty() {
        found_in.push(Source::Chpl);
    }
    let ts = u128::from(m.timescale.max(1));
    let ns = |t: u64| (u128::from(t) * 1_000_000_000 / ts) as u64;
    let end = (m.duration > 0).then(|| ns(m.duration));
    let flat: Vec<Mark> = marks
        .iter()
        .enumerate()
        .map(|(i, c)| Mark { start_ns: ns(c.start), end_ns: marks.get(i + 1).map(|n| ns(n.start)).or(end), title: c.title.clone() })
        .collect();
    let mut chapters = Chapters::from_marks(&flat);
    chapters.found_in = found_in;
    Ok(chapters)
}

/// Write `chapters` to the file at `path`, in place of any it has. No editions removes them.
pub fn write(path: &Path, chapters: &Chapters) -> Result<Written> {
    crate::inplace::recover(path).map_err(Error::InPlace)?;
    if is_matroska(path)? { write_mkv(path, chapters) } else { write_mp4(path, chapters) }
}

/// Write `marks` as the file's chapters: [`write`] with [`Chapters::from_marks`].
pub fn set_marks(path: &Path, marks: &[Mark]) -> Result<Written> {
    write(path, &Chapters::from_marks(marks))
}

// ---- Matroska -------------------------------------------------------------------------------

mod id {
    pub const EDITION_ENTRY: u32 = 0x45B9;
    pub const EDITION_UID: u32 = 0x45BC;
    pub const EDITION_HIDDEN: u32 = 0x45BD;
    pub const EDITION_DEFAULT: u32 = 0x45DB;
    pub const EDITION_ORDERED: u32 = 0x45DD;
    pub const ATOM: u32 = 0xB6;
    pub const UID: u32 = 0x73C4;
    pub const STRING_UID: u32 = 0x5654;
    pub const START: u32 = 0x91;
    pub const END: u32 = 0x92;
    pub const HIDDEN: u32 = 0x98;
    pub const ENABLED: u32 = 0x4598;
    pub const DISPLAY: u32 = 0x80;
    pub const STRING: u32 = 0x85;
    pub const LANGUAGE: u32 = 0x437C;
    pub const LANGUAGE_BCP47: u32 = 0x437D;
    pub const COUNTRY: u32 = 0x437E;
}

/// A random UID, never 0.
pub(crate) fn new_uid() -> u64 {
    let mut h = RandomState::new().build_hasher();
    h.write_u128(std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_nanos()));
    h.finish().max(1)
}

/// The body of a `Chapters` element.
pub fn matroska_body(editions: &[Edition]) -> Vec<u8> {
    use fastmkv::ebml::{element_min, encode_uint};
    let uint = |id: u32, v: u64| element_min(id, &encode_uint(v));
    fn atom(c: &Chapter, uint: &dyn Fn(u32, u64) -> Vec<u8>) -> Vec<u8> {
        let mut b = uint(id::UID, if c.uid == 0 { new_uid() } else { c.uid });
        if let Some(s) = &c.string_uid {
            b.extend(element_min(id::STRING_UID, s.as_bytes()));
        }
        b.extend(uint(id::START, c.start_ns));
        if let Some(e) = c.end_ns {
            b.extend(uint(id::END, e));
        }
        if c.hidden {
            b.extend(uint(id::HIDDEN, 1));
        }
        if !c.enabled {
            b.extend(uint(id::ENABLED, 0));
        }
        for d in &c.displays {
            let mut db = element_min(id::STRING, d.string.as_bytes());
            for l in &d.languages {
                db.extend(element_min(id::LANGUAGE, l.as_bytes()));
            }
            for l in &d.languages_bcp47 {
                db.extend(element_min(id::LANGUAGE_BCP47, l.as_bytes()));
            }
            for k in &d.countries {
                db.extend(element_min(id::COUNTRY, k.as_bytes()));
            }
            b.extend(element_min(id::DISPLAY, &db));
        }
        for k in &c.children {
            b.extend(atom(k, uint));
        }
        element_min(id::ATOM, &b)
    }
    let mut out = Vec::new();
    for e in editions {
        let mut b = uint(id::EDITION_UID, e.uid.filter(|&u| u != 0).unwrap_or_else(new_uid));
        if e.hidden {
            b.extend(uint(id::EDITION_HIDDEN, 1));
        }
        if e.default {
            b.extend(uint(id::EDITION_DEFAULT, 1));
        }
        if e.ordered {
            b.extend(uint(id::EDITION_ORDERED, 1));
        }
        for c in &e.chapters {
            b.extend(atom(c, &uint));
        }
        out.extend(element_min(id::EDITION_ENTRY, &b));
    }
    out
}

fn write_mkv(path: &Path, chapters: &Chapters) -> Result<Written> {
    let body = (!chapters.editions.is_empty()).then(|| matroska_body(&chapters.editions));
    let refused = |e: fastmkv::Error| Error::Unsupported(e.to_string());
    let mut mkv = fastmkv::open(path).map_err(refused)?;
    mkv.set_chapters(body.clone()).map_err(refused)?;
    match crate::mkv::plan_and_write(&mkv) {
        Ok(None) => Ok(Written::Unchanged),
        Ok(Some(m)) => Ok(Written::InPlace(m)),
        Err(crate::mkv::Planned::NeedsCopy) => {
            replace_with_copy(path, |tmp| {
                // Copy with fresh room, then make the change in the copy, which nothing reads yet.
                mkv.reseat(tmp, fastmkv::Padding::default()).map_err(|e| e.to_string())?;
                let mut copy = fastmkv::open(tmp).map_err(|e| e.to_string())?;
                copy.set_chapters(body).map_err(|e| e.to_string())?;
                copy.plan().and_then(|p| p.apply()).map_err(|e| e.to_string())?;
                let c = crate::verify::verify(path, tmp).map_err(|e| e.to_string())?;
                let lost: Vec<_> =
                    c.differences.iter().filter(|d| !matches!(d, crate::verify::Difference::Missing(i) if i.path.starts_with("Chapters"))).collect();
                if lost.is_empty() { Ok(()) } else { Err(format!("the copy lost {lost:?}")) }
            })?;
            Ok(Written::Copied)
        }
        Err(crate::mkv::Planned::InPlace(e)) => Err(Error::InPlace(e)),
        Err(crate::mkv::Planned::Refused(e)) => Err(Error::Unsupported(e.to_string())),
    }
}

// ---- MP4 and MOV ----------------------------------------------------------------------------

/// Most chapters an MP4 holds: the `chpl` count is one byte.
pub const MAX_MP4_CHAPTERS: usize = 255;
/// Longest chapter title an MP4 holds, in bytes: the `chpl` length is one byte.
pub const MAX_MP4_TITLE_BYTES: usize = 255;

pub(crate) const MATRIX: [i32; 9] = [0x10000, 0, 0, 0, 0x10000, 0, 0, 0, 0x4000_0000];

pub(crate) fn u32b(v: u32) -> [u8; 4] {
    v.to_be_bytes()
}

/// The movie's timescale, duration and next track ID, from `mvhd`.
pub(crate) fn mvhd(moov: &[Bx]) -> Result<(u32, u64, u32)> {
    let Some(b) = moov.iter().find(|b| &b.kind == b"mvhd") else { return Err(Error::Malformed("no mvhd".into())) };
    let p = b.payload();
    let short = || Error::Malformed("the mvhd is cut short".into());
    let at = |r: std::ops::Range<usize>| p.get(r).ok_or_else(short);
    let (ts, dur) = if p.first() == Some(&1) {
        (u32::from_be_bytes(at(20..24)?.try_into().unwrap_or_default()), u64::from_be_bytes(at(24..32)?.try_into().unwrap_or_default()))
    } else {
        (u32::from_be_bytes(at(12..16)?.try_into().unwrap_or_default()), u64::from(u32::from_be_bytes(at(16..20)?.try_into().unwrap_or_default())))
    };
    let next = u32::from_be_bytes(at(p.len().saturating_sub(4)..p.len())?.try_into().unwrap_or_default());
    Ok((ts.max(1), dur, next))
}

/// A trak's handler type.
pub(crate) fn trak_handler(trak: &Bx) -> Option<[u8; 4]> {
    let kids = crate::tags::mp4::parse(trak.payload()).ok()?;
    let mdia = kids.iter().find(|k| &k.kind == b"mdia")?;
    let kids = crate::tags::mp4::parse(mdia.payload()).ok()?;
    kids.iter().find(|k| &k.kind == b"hdlr")?.payload().get(8..12)?.try_into().ok()
}

pub(crate) fn trak_enabled(trak: &Bx) -> bool {
    let Ok(kids) = crate::tags::mp4::parse(trak.payload()) else { return false };
    kids.iter().find(|k| &k.kind == b"tkhd").and_then(|t| t.payload().get(3)).is_some_and(|f| f & 1 != 0)
}

/// The IDs a trak's `tref/chap` names.
fn chap_refs(trak: &Bx) -> Vec<u32> {
    let Ok(kids) = crate::tags::mp4::parse(trak.payload()) else { return Vec::new() };
    let Some(tref) = kids.iter().find(|k| &k.kind == b"tref") else { return Vec::new() };
    let Ok(refs) = crate::tags::mp4::parse(tref.payload()) else { return Vec::new() };
    refs.iter()
        .filter(|r| &r.kind == b"chap")
        .flat_map(|r| r.payload().as_chunks::<4>().0.iter().map(|c| u32::from_be_bytes(*c)).collect::<Vec<_>>())
        .collect()
}

/// The `chpl` box for chapters starting at `starts` (100 ns units).
fn chpl(marks: &[(u64, &str)]) -> Bx {
    let mut p = vec![1, 0, 0, 0, 0, 0, 0, 0, marks.len() as u8];
    for (start, title) in marks {
        p.extend(start.to_be_bytes());
        p.push(title.len() as u8);
        p.extend(title.as_bytes());
    }
    Bx::leaf(b"chpl", &p)
}

fn text_sample(title: &str) -> Vec<u8> {
    let mut s = (title.len() as u16).to_be_bytes().to_vec();
    s.extend(title.as_bytes());
    s.extend(u32b(12));
    s.extend(b"encd");
    s.extend(u32b(0x100));
    s
}

/// The QuickTime text sample description: no styling, one font.
fn text_entry() -> Bx {
    let mut p = vec![0u8; 6];
    p.extend(1u16.to_be_bytes());
    p.extend([0; 4 + 4 + 6 + 8 + 8]);
    p.extend(1u16.to_be_bytes());
    p.extend([0; 2 + 1 + 2 + 6 + 1]);
    let name = b"Sans-Serif";
    let mut ftab = vec![0, 1, 0, 1, name.len() as u8];
    ftab.extend(name);
    p.extend(Bx::leaf(b"ftab", &ftab).bytes());
    Bx::leaf(b"text", &p)
}

/// A disabled text track whose samples are the chapter titles, starting at `starts` (movie
/// units) and running to the next or to `duration`. Its one chunk is at `base`, written as a
/// 64-bit offset when `wide`.
fn chapter_trak(id: u32, titles: &[&str], starts: &[u64], duration: u64, (ts, qt): (u32, bool), (base, wide): (u64, bool)) -> Bx {
    let durations: Vec<u32> = starts
        .iter()
        .enumerate()
        .map(|(i, &s)| u32::try_from(starts.get(i + 1).copied().unwrap_or(duration).saturating_sub(s).max(1)).unwrap_or(u32::MAX))
        .collect();
    let media: u64 = durations.iter().map(|&d| u64::from(d)).sum();
    let shown = media + starts[0];

    let mut tkhd = vec![0, 0, 0, 2];
    tkhd.extend([0; 8]);
    tkhd.extend(u32b(id));
    tkhd.extend([0; 4]);
    tkhd.extend(u32b(u32::try_from(shown).unwrap_or(u32::MAX)));
    tkhd.extend([0; 16]);
    MATRIX.iter().for_each(|v| tkhd.extend(v.to_be_bytes()));
    tkhd.extend([0; 8]);
    let mut kids = vec![Bx::leaf(b"tkhd", &tkhd)];
    if starts[0] > 0 {
        let mut elst = vec![0u8; 4];
        elst.extend(u32b(2));
        for (d, t) in [(starts[0], -1i32), (media, 0)] {
            elst.extend(u32b(u32::try_from(d).unwrap_or(u32::MAX)));
            elst.extend(t.to_be_bytes());
            elst.extend(u32b(0x10000));
        }
        kids.push(Bx::new(b"edts", Vec::new(), vec![Bx::leaf(b"elst", &elst)]));
    }

    let mut mdhd = vec![0u8; 12];
    mdhd.extend(u32b(ts));
    mdhd.extend(u32b(u32::try_from(media).unwrap_or(u32::MAX)));
    mdhd.extend(0x55C4u16.to_be_bytes());
    mdhd.extend([0; 2]);
    let mut hdlr = vec![0u8; 4];
    hdlr.extend(if qt { *b"mhlr" } else { [0; 4] });
    hdlr.extend(b"text");
    hdlr.extend([0; 12]);
    if qt {
        hdlr.push(8);
        hdlr.extend(b"Chapters");
    } else {
        hdlr.extend(b"Chapters\0");
    }
    let mut gmin = vec![0u8; 4];
    gmin.extend(0x40u16.to_be_bytes());
    [0x8000u16; 3].iter().for_each(|v| gmin.extend(v.to_be_bytes()));
    gmin.extend([0; 4]);
    let mut text = Vec::new();
    MATRIX.iter().for_each(|v| text.extend(v.to_be_bytes()));
    let mut minf = vec![Bx::new(b"gmhd", Vec::new(), vec![Bx::leaf(b"gmin", &gmin), Bx::leaf(b"text", &text)])];
    if qt {
        let mut dh = vec![0u8; 4];
        dh.extend(b"dhlrurl ");
        dh.extend([0; 13]);
        minf.push(Bx::leaf(b"hdlr", &dh));
    }
    let url = Bx::leaf(b"url ", &[0, 0, 0, 1]);
    minf.push(Bx::new(b"dinf", Vec::new(), vec![Bx::new(b"dref", [0, 0, 0, 0, 0, 0, 0, 1].to_vec(), vec![url])]));

    let n = titles.len() as u32;
    let mut stsd = [0u8; 4].to_vec();
    stsd.extend(u32b(1));
    let mut stts = u32b(0).to_vec();
    let mut runs: Vec<(u32, u32)> = Vec::new();
    for &d in &durations {
        match runs.last_mut() {
            Some((c, v)) if *v == d => *c += 1,
            _ => runs.push((1, d)),
        }
    }
    stts.extend(u32b(runs.len() as u32));
    runs.iter().for_each(|(c, d)| {
        stts.extend(u32b(*c));
        stts.extend(u32b(*d));
    });
    let mut stsc = u32b(0).to_vec();
    stsc.extend(u32b(1));
    [1, n, 1].iter().for_each(|v| stsc.extend(u32b(*v)));
    let mut stsz = u32b(0).to_vec();
    stsz.extend(u32b(0));
    stsz.extend(u32b(n));
    titles.iter().for_each(|t| stsz.extend(u32b(text_sample(t).len() as u32)));
    let mut stco = u32b(0).to_vec();
    stco.extend(u32b(1));
    let offsets = if wide {
        stco.extend(base.to_be_bytes());
        Bx::leaf(b"co64", &stco)
    } else {
        stco.extend(u32b(base as u32));
        Bx::leaf(b"stco", &stco)
    };
    let stbl = Bx::new(
        b"stbl",
        Vec::new(),
        vec![Bx::new(b"stsd", stsd, vec![text_entry()]), Bx::leaf(b"stts", &stts), Bx::leaf(b"stsc", &stsc), Bx::leaf(b"stsz", &stsz), offsets],
    );
    minf.push(stbl);
    let mdia = Bx::new(b"mdia", Vec::new(), vec![Bx::leaf(b"mdhd", &mdhd), Bx::leaf(b"hdlr", &hdlr), Bx::new(b"minf", Vec::new(), minf)]);
    kids.push(mdia);
    Bx::new(b"trak", Vec::new(), kids)
}

/// What a chapter edit does to the `moov` and the media after it.
pub(crate) struct Mp4Edit {
    /// The new `moov` body, given where the samples will be.
    pub(crate) body: Box<dyn Fn(u64) -> Result<Vec<u8>>>,
    /// The new samples, one after another.
    pub(crate) samples: Vec<u8>,
}

fn plan_mp4(moov_body: &[u8], chapters: &Chapters, family: Family, wide: bool) -> Result<Mp4Edit> {
    if chapters.editions.len() > 1 || chapters.editions.iter().any(|e| e.chapters.iter().any(|c| !c.children.is_empty())) {
        return Err(Error::Unsupported("an MP4 holds one flat chapter list: pass one edition without nested chapters, or use marks()".into()));
    }
    let marks = chapters.marks();
    if marks.len() > MAX_MP4_CHAPTERS {
        return Err(Error::Unsupported(format!("an MP4 holds at most {MAX_MP4_CHAPTERS} chapters")));
    }
    if let Some(m) = marks.iter().find(|m| m.title.len() > MAX_MP4_TITLE_BYTES) {
        return Err(Error::Unsupported(format!("the title {:?} is longer than the {MAX_MP4_TITLE_BYTES} bytes an MP4 holds", m.title)));
    }
    if marks.windows(2).any(|w| w[1].start_ns <= w[0].start_ns) {
        return Err(Error::Unsupported("chapter starts must increase".into()));
    }
    let moov = crate::tags::mp4::parse(moov_body)?;
    let (ts, duration, next_id) = mvhd(&moov)?;
    let movie = |ns: u64| (u128::from(ns) * u128::from(ts) / 1_000_000_000) as u64;
    if duration > 0
        && let Some(m) = marks.iter().find(|m| movie(m.start_ns) >= duration)
    {
        return Err(Error::Unsupported(format!("the chapter {:?} starts after the end", m.title)));
    }
    let titles: Vec<String> = marks.iter().map(|m| m.title.clone()).collect();
    // A chapter track needs a video or audio track to name it; without one, chpl alone carries
    // the chapters.
    let has_host = !titles.is_empty()
        && moov.iter().any(|b| &b.kind == b"trak" && trak_enabled(b) && matches!(&trak_handler(b).unwrap_or_default(), b"vide" | b"soun"));
    let starts: Vec<u64> = marks.iter().map(|m| movie(m.start_ns)).collect();
    let samples: Vec<u8> = titles.iter().flat_map(|t| text_sample(t)).collect();
    let qt = family == Family::QuickTime;
    let chpl_marks: Vec<(u64, String)> = marks.iter().map(|m| (m.start_ns / 100, m.title.clone())).collect();
    let moov_body = moov_body.to_vec();
    let body = move |base: u64| -> Result<Vec<u8>> {
        let mut moov = crate::tags::mp4::parse(&moov_body)?;
        // Take out the old chapter tracks and every reference to them.
        let old: Vec<u32> = moov.iter().filter(|b| &b.kind == b"trak").flat_map(chap_refs).collect();
        moov.retain(|b| !(&b.kind == b"trak" && track_id(b).is_some_and(|id| old.contains(&(id as u32)))));
        for trak in moov.iter_mut().filter(|b| &b.kind == b"trak") {
            if chap_refs(trak).is_empty() {
                continue;
            }
            let kids = trak.kids(0)?;
            let tref = child(kids, b"tref", 0)?;
            tref.retain(|r| &r.kind != b"chap");
            if tref.is_empty() {
                kids.retain(|k| &k.kind != b"tref");
            }
        }
        // The chpl list.
        let has_udta = moov.iter().any(|b| &b.kind == b"udta");
        if has_udta || !chpl_marks.is_empty() {
            let udta = child(&mut moov, b"udta", 0)?;
            let list: Vec<(u64, &str)> = chpl_marks.iter().map(|(s, t)| (*s, t.as_str())).collect();
            put(udta, |b| &b.kind == b"chpl", (!list.is_empty()).then(|| chpl(&list)));
        }
        // The chapter track, named by the first enabled video or audio track.
        let host =
            moov.iter().position(|b| &b.kind == b"trak" && trak_enabled(b) && matches!(&trak_handler(b).unwrap_or_default(), b"vide" | b"soun"));
        if let (false, Some(host)) = (titles.is_empty(), host) {
            let refs: Vec<&str> = titles.iter().map(String::as_str).collect();
            let shown = if duration > 0 { duration } else { starts.last().copied().unwrap_or(0) + 1 };
            let trak = chapter_trak(next_id, &refs, &starts, shown, (ts, qt), (base, wide));
            let kids = moov[host].kids(0)?;
            let at = kids.iter().position(|k| &k.kind == b"tkhd").map_or(0, |i| i + 1);
            let at = if kids.iter().any(|k| &k.kind == b"edts") { at + 1 } else { at };
            if !kids.iter().any(|k| &k.kind == b"tref") {
                kids.insert(at, Bx::new(b"tref", Vec::new(), Vec::new()));
            }
            child(kids, b"tref", 0)?.push(Bx::leaf(b"chap", &u32b(next_id)));
            let last = moov.iter().rposition(|b| &b.kind == b"trak").unwrap_or(moov.len() - 1);
            moov.insert(last + 1, trak);
            if let Some(m) = moov.iter_mut().find(|b| &b.kind == b"mvhd") {
                let end = m.raw.len();
                m.raw[end - 4..].copy_from_slice(&u32b(next_id.saturating_add(1)));
            }
        }
        Ok(moov.iter().flat_map(Bx::bytes).collect())
    };
    Ok(Mp4Edit { body: Box::new(body), samples: if has_host { samples } else { Vec::new() } })
}

/// Write the chapters in place, or return `None` when they do not fit the room after the
/// `moov`.
/// A `moov` edit that may add media: the new `moov` body given where `samples` will be.
pub(crate) type Planner<'a> = &'a dyn Fn(&[u8], Family, bool) -> Result<Mp4Edit>;

/// Make the edit `plan` gives in place, with its samples in an `mdat` at the end of the spare
/// room after the `moov`. When it does not fit, nothing is written and the result is how many
/// bytes of room it needs.
pub(crate) fn place_in_room(path: &Path, plan: Planner<'_>) -> Result<std::result::Result<Written, u64>> {
    let mut f = File::open(path)?;
    let tops = top_level(&mut f)?;
    let fam = family(&mut f, &tops)?;
    let mut moovs = tops.iter().enumerate().filter(|(_, t)| &t.kind == b"moov");
    let Some((at, moov)) = moovs.next() else { return Err(Error::Malformed("no moov".into())) };
    if moovs.next().is_some() {
        return Err(Error::Malformed("two moov boxes".into()));
    }
    let raw = read_at(&mut f, moov.offset, moov.size)?;
    let (_, hl, _) = header(&raw, moov.size)?;
    let region: u64 = moov.size + tops[at + 1..].iter().take_while(|t| matches!(&t.kind, b"free" | b"skip")).map(|t| t.size).sum::<u64>();
    let wide = moov.offset + region > u64::from(u32::MAX);
    let edit = plan(&raw[hl..], fam, wide)?;
    let probe = (edit.body)(0)?;
    let mut new = Vec::with_capacity(probe.len() + 16);
    put_header(&mut new, b"moov", probe.len() as u64);
    let n = new.len() as u64 + probe.len() as u64;
    let mdat = if edit.samples.is_empty() { 0 } else { edit.samples.len() as u64 + 8 };
    if !(n + mdat == region || n + mdat + 8 <= region) {
        return Ok(Err(n + mdat));
    }
    let mdat_at = moov.offset + region - mdat;
    let body = (edit.body)(mdat_at + 8)?;
    if mdat == 0 && body == raw[hl..] {
        return Ok(Ok(Written::Unchanged));
    }
    new.extend(&body);
    if n + mdat < region {
        put_header(&mut new, b"free", region - n - mdat - 8);
    }
    let old = read_at(&mut f, moov.offset, new.len() as u64)?;
    let mut patches = vec![Patch::expecting(moov.offset, old, new)];
    if mdat > 0 {
        let mut m = Vec::with_capacity(mdat as usize);
        put_header(&mut m, b"mdat", edit.samples.len() as u64);
        m.extend(&edit.samples);
        let old = read_at(&mut f, mdat_at, mdat)?;
        patches.push(Patch::expecting(mdat_at, old, m));
    }
    drop(f);
    let method = inplace::write(path, &patches).map_err(Error::InPlace)?;
    Ok(Ok(Written::InPlace(method)))
}

/// [`place_in_room`], or when it does not fit, a lossless copy with enough room, checked, with
/// the edit made in it, renamed over the file.
pub(crate) fn place(path: &Path, plan: Planner<'_>) -> Result<Written> {
    let needed = match place_in_room(path, plan)? {
        Ok(w) => return Ok(w),
        Err(needed) => needed,
    };
    // Room for the edit, and the usual room after it for edits to come.
    let room = crate::mp4::DEFAULT_METADATA_ROOM.saturating_add(needed);
    replace_with_copy(path, |tmp| {
        crate::mp4::copy::copy(path, tmp, crate::mp4::copy::Options { room }).map_err(|e| e.to_string())?;
        match place_in_room(tmp, plan).map_err(|e| e.to_string())? {
            Ok(_) => Ok(()),
            Err(_) => Err("the edit does not fit even the copy's room".into()),
        }
    })?;
    Ok(Written::Copied)
}

fn write_mp4(path: &Path, chapters: &Chapters) -> Result<Written> {
    place(path, &|body, fam, wide| plan_mp4(body, chapters, fam, wide))
}
