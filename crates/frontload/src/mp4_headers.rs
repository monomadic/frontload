//! Movie layout and capture times (TAGFORM-MIGRATION.md, M10).
//! Inspect top-level headers without reading media. Only an edit transaction
//! may patch the timestamps, on its private remux before XMP verification.

use super::boxes::{self, Top};
use crate::Cause;
use frontload_containers::isobmff::boxes::{BoxIter, BoxRef, Reader};
use std::fs::File;
use std::os::unix::fs::FileExt;
use std::path::Path;

const MAX_TOPS: usize = 100_000;

/// Physical ordering only. A faststart file may still need padding or repair.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Layout {
    FastStart,
    MoovAtEnd,
    Fragmented,
    Inconclusive,
}

impl Layout {
    pub fn is_faststart(self) -> bool {
        self == Self::FastStart
    }
}

fn movie(tops: &[Top]) -> Result<&Top, Cause> {
    let mut movies = tops.iter().filter(|t| &t.kind == b"moov");
    let first = movies.next().ok_or("missing moov")?;
    if movies.next().is_some() {
        return Err("ambiguous moov".into());
    }
    Ok(first)
}

/// Compare the movie index with the first media box. Even a fragment
/// following the first mdat changes the answer. An unreadable or incomplete
/// top-level chain cannot establish faststart.
pub fn layout(path: &Path) -> Layout {
    let Ok(mut file) = File::open(path) else { return Layout::Inconclusive };
    let Ok(tops) = boxes::top_level_bounded(&mut file, MAX_TOPS) else { return Layout::Inconclusive };
    if tops.iter().any(|t| &t.kind == b"moof") {
        return Layout::Fragmented;
    }
    match (movie(&tops), tops.iter().find(|t| &t.kind == b"mdat")) {
        (Ok(m), Some(d)) if m.offset < d.offset => Layout::FastStart,
        (Ok(_), Some(_)) => Layout::MoovAtEnd,
        _ => Layout::Inconclusive,
    }
}

/// Raw seconds since 1904-01-01 UTC. A zero field is unset.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct MovieTimes {
    pub creation: u64,
    pub modification: u64,
}

/// Read the movie header's two time fields without interpreting them as tags.
pub fn movie_times(path: &Path) -> Result<MovieTimes, Cause> {
    let (start, raw) = read_movie(&mut File::open(path)?)?;
    let root = one(BoxIter::new(&raw), b"moov")?;
    Ok(field(start, one(BoxIter::within(&raw, root.payload_range()), b"mvhd")?)?.times)
}

struct Field {
    at: u64,
    wide: bool,
    times: MovieTimes,
}

fn field(start: u64, header: BoxRef<'_>) -> Result<Field, Cause> {
    let mut r = Reader::new(header.payload);
    let (version, _) = r.full_header()?;
    let times = match version {
        0 => MovieTimes { creation: r.u32()?.into(), modification: r.u32()?.into() },
        1 => MovieTimes { creation: r.u64()?, modification: r.u64()? },
        _ => return Err(format!("unknown {} version {version}", header.kind).into()),
    };
    Ok(Field { at: start + header.payload_range().start as u64 + 4, wide: version == 1, times })
}

fn one<'a>(children: BoxIter<'a>, kind: &[u8; 4]) -> Result<BoxRef<'a>, Cause> {
    let mut found = None;
    for child in children {
        let child = child?;
        if child.kind == kind && found.replace(child).is_some() {
            return Err(format!("duplicate {}", boxes::latin1(kind)).into());
        }
    }
    found.ok_or_else(|| format!("missing {}", boxes::latin1(kind)).into())
}

fn read_movie(file: &mut File) -> Result<(u64, Vec<u8>), Cause> {
    let tops = boxes::top_level_bounded(file, MAX_TOPS)?;
    let m = movie(&tops)?;
    if m.size > 128 * 1024 * 1024 {
        return Err("movie header exceeds 128 MiB".into());
    }
    Ok((m.offset, boxes::read_at(file, m.offset, m.size)?))
}

// BoxIter::within keeps offsets relative to the original buffer, including
// extended-size headers. Never interpret similarly named user data as headers.
fn fields(file: &mut File) -> Result<Vec<Field>, Cause> {
    let (start, raw) = read_movie(file)?;
    let root = one(BoxIter::new(&raw), b"moov")?;
    let children = || BoxIter::within(&raw, root.payload_range());
    let mut out = vec![field(start, one(children(), b"mvhd")?)?];
    for child in children() {
        let track = child?;
        if track.kind != b"trak" {
            continue;
        }
        let entries = || BoxIter::within(&raw, track.payload_range());
        out.push(field(start, one(entries(), b"tkhd")?)?);
        let media = one(entries(), b"mdia")?;
        out.push(field(start, one(BoxIter::within(&raw, media.payload_range()), b"mdhd")?)?);
    }
    Ok(out)
}

pub(crate) fn verify(file: &mut File, expected: MovieTimes) -> Result<(), Cause> {
    for f in fields(file)? {
        if f.times != expected {
            return Err(format!("movie timestamps at {}: expected {expected:?}, found {:?}", f.at, f.times).into());
        }
    }
    Ok(())
}

pub(crate) fn restore(file: &mut File, expected: MovieTimes) -> Result<(), Cause> {
    let headers = fields(file)?;
    // A version-1 movie may contain version-0 tracks. Check every width
    // before touching even the first byte of the private copy.
    let wide = [expected.creation.to_be_bytes(), expected.modification.to_be_bytes()].concat();
    let narrow = if headers.iter().any(|f| !f.wide) {
        let fit = |v| u32::try_from(v).map_err(|_| "movie timestamps do not fit a version-0 header");
        [fit(expected.creation)?.to_be_bytes(), fit(expected.modification)?.to_be_bytes()].concat()
    } else {
        Vec::new()
    };
    for f in headers.iter().filter(|f| f.times != expected) {
        file.write_all_at(if f.wide { &wide } else { &narrow }, f.at)?;
    }
    verify(file, expected)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use tempfile::NamedTempFile;

    fn atom(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        boxes::Bx::leaf(kind, body).raw
    }

    fn extended(kind: &[u8; 4], body: &[u8]) -> Vec<u8> {
        let mut raw = 1u32.to_be_bytes().to_vec();
        raw.extend(kind);
        raw.extend((body.len() as u64 + 16).to_be_bytes());
        raw.extend(body);
        raw
    }

    #[test]
    fn layout_requires_a_complete_chain_and_detects_late_fragments() {
        let file = NamedTempFile::new().unwrap();
        let moov = extended(b"moov", &[]);
        let data = atom(b"mdat", b"sample");
        let fragment = atom(b"moof", &[]);
        let check = |parts: &[&[u8]], expected| {
            fs::write(file.path(), parts.concat()).unwrap();
            assert_eq!(layout(file.path()), expected);
        };
        check(&[&moov, &data], Layout::FastStart);
        check(&[&data, &moov], Layout::MoovAtEnd);
        check(&[&moov, &fragment, &data], Layout::Fragmented);
        check(&[&moov, &data, &fragment], Layout::Fragmented);
        check(&[&moov, b"\0\0\0\0mdatbytes"], Layout::FastStart);
        check(&[&moov, &data, b"short"], Layout::Inconclusive);
        check(&[&moov, &data[..8]], Layout::Inconclusive);
        check(&[&moov, &data, &moov], Layout::Inconclusive);
        check(&[&data], Layout::Inconclusive);
        check(&[&moov], Layout::Inconclusive);
        check(&[b"\0\0\0\x03ftyp"], Layout::Inconclusive);
        check(&[b"garbage bytes"], Layout::Inconclusive);
        assert_eq!(layout(&file.path().join("missing")), Layout::Inconclusive);
    }

    fn header(kind: &[u8; 4], version: u8, times: MovieTimes) -> Vec<u8> {
        let mut body = vec![version, 0, 0, 3];
        for v in [times.creation, times.modification] {
            body.extend(&v.to_be_bytes()[if version == 0 { 4 } else { 0 }..]);
        }
        body.extend([0xaa; 88]);
        if kind == b"tkhd" { extended(kind, &body) } else { atom(kind, &body) }
    }

    fn movie_bytes(times: MovieTimes, track_version: u8) -> Vec<u8> {
        let track = [header(b"tkhd", track_version, times), atom(b"mdia", &header(b"mdhd", 1, times))].concat();
        let opaque = atom(b"udta", &atom(b"mvhd", b"keep"));
        let body = [header(b"mvhd", 1, times), atom(b"trak", &track), opaque, extended(b"trak", &track)].concat();
        [atom(b"mdat", b"unchanged"), extended(b"moov", &body)].concat()
    }

    const ZERO: MovieTimes = MovieTimes { creation: 0, modification: 0 };
    const SHOT: MovieTimes = MovieTimes { creation: 3_790_000_739, modification: 3_790_000_740 };
    const WIDE: MovieTimes = MovieTimes { creation: 1 << 34, modification: (1 << 34) + 9 };

    #[test]
    fn restores_only_the_two_time_fields_in_every_header() {
        let mut file = NamedTempFile::new().unwrap();
        for (version, times) in [(0, SHOT), (1, WIDE), (0, MovieTimes { creation: 0, modification: 17 })] {
            fs::write(file.path(), movie_bytes(ZERO, version)).unwrap();
            assert_eq!(movie_times(file.path()).unwrap(), ZERO);
            for expected in [times, times, ZERO] {
                restore(file.as_file_mut(), expected).unwrap();
                assert_eq!(movie_times(file.path()).unwrap(), expected);
                assert_eq!(fs::read(file.path()).unwrap(), movie_bytes(expected, version));
            }
        }
    }

    #[test]
    fn failed_preflight_leaves_even_the_stage_unmodified() {
        let mut file = NamedTempFile::new().unwrap();
        let check = |file: &mut NamedTempFile, bytes: Vec<u8>, times| {
            fs::write(file.path(), &bytes).unwrap();
            assert!(restore(file.as_file_mut(), times).is_err());
            assert_eq!(fs::read(file.path()).unwrap(), bytes);
        };
        check(&mut file, movie_bytes(ZERO, 0), WIDE);
        check(&mut file, movie_bytes(ZERO, 2), SHOT);
        let mut short = movie_bytes(ZERO, 0);
        short.pop();
        check(&mut file, short, SHOT);
        let mvhd = header(b"mvhd", 0, ZERO);
        for bad in [atom(b"mdhd", &[1; 12]), atom(b"free", &[])] {
            let track = [header(b"tkhd", 0, ZERO), atom(b"mdia", &bad)].concat();
            check(&mut file, atom(b"moov", &[mvhd.clone(), atom(b"trak", &track)].concat()), SHOT);
        }
        check(&mut file, atom(b"moov", &[mvhd.clone(), mvhd].concat()), SHOT);
    }
}
