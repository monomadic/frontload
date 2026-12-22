//! Chapters: written in place when they fit, through a checked copy when not, and read back
//! from every form.

use std::path::{Path, PathBuf};

use frontload::chapters::{self, Chapter, ChapterDisplay, Chapters, Edition, Mark, Source};
use frontload::media::isobmff::{AvcConfig, Mp4Writer};
use frontload::mkv::{self, MuxOptions, TrackKind, TrackSpec};
use frontload::mp4::{self, Brand, SampleEntry, TrackConfig, WriteSample, WriterOptions};
use frontload::tags::{Error, Written};
use frontload::verify::packets;

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("frontload-chapters-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    let _ = std::fs::remove_file(&p);
    p
}

fn rw(path: &Path) -> std::fs::File {
    std::fs::OpenOptions::new().read(true).write(true).create(true).truncate(true).open(path).unwrap()
}

fn entry() -> SampleEntry {
    SampleEntry::avc(AvcConfig::new(vec![vec![0x67, 0x42, 0, 0x1E]], vec![vec![0x68, 0xCE]], 4), 64, 48)
}

fn sample(i: u32) -> WriteSample<'static> {
    static DATA: [u8; 64] = [7; 64];
    WriteSample { data: &DATA, duration: 1, composition_offset: 0, is_sync: i.is_multiple_of(25) }
}

/// Four seconds of video at 25 frames a second, with the moov in front and room after it.
fn roomy(path: &Path, brand: Brand) {
    let mut w = mp4::Writer::new(rw(path), WriterOptions::new(brand), mp4::Plan::new(100, 1)).unwrap();
    let v = w.add_track(TrackConfig::new(entry(), 25)).unwrap();
    for i in 0..100 {
        w.write_sample(v, sample(i)).unwrap();
    }
    w.finish().unwrap();
}

/// The same with the moov at the end and no room.
fn tight(path: &Path) {
    let mut w = Mp4Writer::new(rw(path), WriterOptions::new(Brand::Mp4)).unwrap();
    let v = w.add_track(TrackConfig::new(entry(), 25)).unwrap();
    for i in 0..100 {
        w.write_sample(v, sample(i)).unwrap();
    }
    w.finish().unwrap();
}

fn mkv_file(path: &Path) {
    let mut v = TrackSpec::new(TrackKind::Video, "V_UNCOMPRESSED");
    v.default_duration_ns = Some(40_000_000);
    v.video_size = Some((16, 16));
    let mut w = mkv::Writer::new(rw(path), vec![v], MuxOptions::default(), mkv::Plan::new(4_000_000_000)).unwrap();
    for i in 0..100u64 {
        w.write_frame(0, (i * 40_000_000) as i64, i % 25 == 0, &[i as u8; 64], None).unwrap();
    }
    w.finish().unwrap();
}

fn mark(s: f64, title: &str) -> Mark {
    Mark { start_ns: (s * 1e9) as u64, end_ns: None, title: title.into() }
}

fn titles(path: &Path) -> Vec<(u64, String)> {
    chapters::read(path).unwrap().marks().into_iter().map(|m| (m.start_ns, m.title)).collect()
}

/// The video's packets, which no chapter edit may touch.
fn video(path: &Path) -> Vec<frontload::verify::Packet> {
    packets(path).unwrap().into_iter().find(|t| t.kind == "video").unwrap().packets
}

#[test]
fn mp4_chapters_are_written_in_place_in_both_forms() {
    let p = temp("roomy.mp4");
    roomy(&p, Brand::Mp4);
    let media = video(&p);
    let len = std::fs::metadata(&p).unwrap().len();
    let marks = [mark(0.0, "Opening"), mark(1.5, "Middle — ünïcode"), mark(3.0, "End")];
    assert!(matches!(chapters::set_marks(&p, &marks).unwrap(), Written::InPlace(_)));
    assert_eq!(std::fs::metadata(&p).unwrap().len(), len);
    let read = chapters::read(&p).unwrap();
    assert_eq!(read.found_in, [Source::ChapterTrack, Source::Chpl]);
    assert_eq!(
        read.marks().iter().map(|m| (m.start_ns, m.title.as_str())).collect::<Vec<_>>(),
        [(0, "Opening"), (1_500_000_000, "Middle — ünïcode"), (3_000_000_000, "End")]
    );
    assert_eq!(read.marks()[2].end_ns, Some(4_000_000_000));
    assert_eq!(video(&p), media);
    assert!(frontload::check(&p).unwrap().ok(), "{:?}", frontload::check(&p).unwrap().findings);

    // Replacing them takes out the old chapter track rather than adding a second one.
    assert!(matches!(chapters::set_marks(&p, &[mark(0.5, "Late start"), mark(2.0, "Two")]).unwrap(), Written::InPlace(_)));
    assert_eq!(titles(&p), [(500_000_000, "Late start".to_string()), (2_000_000_000, "Two".to_string())]);
    let tracks = packets(&p).unwrap();
    assert_eq!(tracks.len(), 2, "{:?}", tracks.iter().map(|t| &t.kind).collect::<Vec<_>>());

    // And no chapters removes both forms.
    chapters::set_marks(&p, &[]).unwrap();
    let read = chapters::read(&p).unwrap();
    assert!(read.editions.is_empty() && read.found_in.is_empty());
    assert_eq!(packets(&p).unwrap().len(), 1);
    assert_eq!(video(&p), media);
    // Tags still fit in the room the chapters left.
    let t = frontload::tags::Change::Set {
        system: frontload::tags::System::Ilst,
        scope: frontload::tags::Scope::File,
        key: "©nam".into(),
        value: frontload::tags::Value::Text("t".into()),
    };
    assert!(matches!(frontload::tags::write(&p, &[t]).unwrap(), Written::InPlace(_)));
}

#[test]
fn chapters_too_big_for_the_room_go_through_a_copy() {
    let p = temp("tight.mp4");
    tight(&p);
    let media = video(&p);
    assert_eq!(chapters::set_marks(&p, &[mark(0.0, "A"), mark(2.0, "B")]).unwrap(), Written::Copied);
    assert_eq!(titles(&p), [(0, "A".to_string()), (2_000_000_000, "B".to_string())]);
    assert_eq!(video(&p), media);
    assert!(frontload::check(&p).unwrap().ok(), "{:?}", frontload::check(&p).unwrap().findings);
    assert!(matches!(chapters::set_marks(&p, &[mark(0.0, "C")]).unwrap(), Written::InPlace(_)));
}

#[test]
fn a_mov_gets_quicktime_chapters() {
    let p = temp("chapters.mov");
    roomy(&p, Brand::Mov);
    chapters::set_marks(&p, &[mark(0.0, "One"), mark(1.0, "Two")]).unwrap();
    assert_eq!(titles(&p), [(0, "One".to_string()), (1_000_000_000, "Two".to_string())]);
}

#[test]
fn what_an_mp4_cannot_hold_is_refused() {
    let p = temp("refuse.mp4");
    roomy(&p, Brand::Mp4);
    let before = std::fs::read(&p).unwrap();
    let two_editions = Chapters { editions: vec![Chapters::from_marks(&[mark(0.0, "a")]).editions[0].clone(); 2], found_in: Vec::new() };
    let too_many: Vec<Mark> = (0..256).map(|i| mark(f64::from(i) / 100.0, "x")).collect();
    let long = "x".repeat(256);
    for bad in [
        two_editions,
        Chapters::from_marks(&too_many),
        Chapters::from_marks(&[mark(1.0, "b"), mark(0.5, "a")]),
        Chapters::from_marks(&[mark(0.0, &long)]),
        Chapters::from_marks(&[mark(9.0, "after the end")]),
    ] {
        assert!(matches!(chapters::write(&p, &bad), Err(Error::Unsupported(_))));
    }
    assert_eq!(std::fs::read(&p).unwrap(), before);
}

#[test]
fn matroska_keeps_editions_nesting_and_uids() {
    let p = temp("chapters.mkv");
    mkv_file(&p);
    let display = |s: &str| ChapterDisplay { string: s.into(), languages: vec!["eng".into()], languages_bcp47: Vec::new(), countries: Vec::new() };
    let chapter = |uid: u64, start: u64, title: &str, children: Vec<Chapter>| Chapter {
        uid,
        string_uid: None,
        start_ns: start,
        end_ns: Some(start + 1_000_000_000),
        hidden: false,
        enabled: true,
        displays: vec![display(title)],
        children,
    };
    let model = Chapters {
        editions: vec![
            Edition {
                uid: Some(11),
                hidden: false,
                default: true,
                ordered: false,
                chapters: vec![chapter(1, 0, "Part one", vec![chapter(2, 0, "Scene", vec![])]), chapter(3, 2_000_000_000, "Part two", vec![])],
            },
            Edition { uid: Some(12), hidden: true, default: false, ordered: true, chapters: vec![chapter(4, 0, "Hidden edition", vec![])] },
        ],
        found_in: Vec::new(),
    };
    let w = chapters::write(&p, &model).unwrap();
    assert!(matches!(w, Written::InPlace(_) | Written::Copied));
    let read = chapters::read(&p).unwrap();
    assert_eq!(read.found_in, [Source::Matroska]);
    assert_eq!(read.editions, model.editions);
    assert_eq!(read.marks().iter().map(|m| m.title.as_str()).collect::<Vec<_>>(), ["Part one", "Part two"]);

    // A smaller edit fits where the chapters are now.
    assert!(matches!(chapters::set_marks(&p, &[mark(0.0, "Only")]).unwrap(), Written::InPlace(_)));
    assert_eq!(titles(&p), [(0, "Only".to_string())]);
    assert!(matches!(chapters::set_marks(&p, &[]).unwrap(), Written::InPlace(_)));
    assert!(chapters::read(&p).unwrap().editions.is_empty());
}

#[test]
fn indexed_inspection_bounds_the_whole_read_including_chapter_samples() {
    use frontload::inspect::{Index, Limits, indexed_source};
    use frontload::probe::{Error as ProbeError, Measured};
    use std::io::ErrorKind;
    for ext in ["mp4", "mov", "mkv"] {
        let path = temp(&format!("indexed.{ext}"));
        match ext {
            "mp4" => roomy(&path, Brand::Mp4),
            "mov" => roomy(&path, Brand::Mov),
            _ => mkv_file(&path),
        }
        chapters::set_marks(&path, &[mark(0.0, "Start"), mark(2.0, "Middle")]).unwrap();
        let bytes = std::fs::read(&path).unwrap();
        let src = Measured::new(&bytes);
        let result = indexed_source(&src, Limits { bytes: 8 << 20, calls: 8192 }, || false).unwrap();
        assert_eq!(result.usage, src.stats());
        assert_eq!(result.info, frontload::probe(&path).unwrap());
        assert_eq!(result.chapters, chapters::read(&path).unwrap());
        match result.index {
            Index::Mp4(m) => {
                assert_eq!(m.tracks[0].samples.len(), 100);
                assert_eq!(m.tracks[0].presentation_pts(25), Some(25));
            }
            Index::Matroska(m) => assert!(m.indexed),
        }
        let exact = Limits { bytes: result.usage.bytes, calls: result.usage.calls };
        indexed_source(&bytes, exact, || false).unwrap();
        for short in [Limits { bytes: exact.bytes - 1, ..exact }, Limits { calls: exact.calls - 1, ..exact }] {
            let measured = Measured::new(&bytes);
            assert!(matches!(indexed_source(&measured, short, || false), Err(ProbeError::Io(e)) if e.kind() == ErrorKind::QuotaExceeded));
            assert!(measured.stats().calls <= short.calls && measured.stats().bytes <= short.bytes);
        }
        let measured = Measured::new(&bytes);
        assert!(
            matches!(indexed_source(&measured, exact, || measured.stats().calls == 2), Err(ProbeError::Io(e)) if e.kind() == ErrorKind::Interrupted)
        );
        assert_eq!(measured.stats().calls, 2);
    }
}

#[test]
fn sparse_movie_preserves_colour_and_skips_media() {
    use frontload::inspect::{Limits, movie_video_source};
    use frontload::media::{
        ByteSource,
        isobmff::{ColorInfo, FourCc},
    };
    use frontload::probe::Measured;
    struct Guard(Vec<u8>, u64);
    impl ByteSource for Guard {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&self, offset: u64, buf: &mut [u8]) -> std::io::Result<()> {
            assert!(offset + buf.len() as u64 <= self.1 || offset >= self.1 + 6400);
            self.0.read_at(offset, buf)
        }
    }
    for (name, brand, color) in [
        ("sparse.mp4", Brand::Mp4, Some(ColorInfo::Nclx { primaries: 9, transfer: 16, matrix: 9, full_range: true })),
        ("sparse.mov", Brand::Mov, Some(ColorInfo::Nclc { primaries: 1, transfer: 2, matrix: 1 })),
        ("icc.mov", Brand::Mov, Some(ColorInfo::Icc { kind: FourCc(*b"prof"), profile: vec![3; 6000] })),
        ("tail.mp4", Brand::Mp4, None),
    ] {
        let path = temp(name);
        if color.is_none() {
            tight(&path)
        } else {
            let mut w = mp4::Writer::new(rw(&path), WriterOptions::new(brand), mp4::Plan::new(100, 1)).unwrap();
            let mut e = entry();
            e.video.as_mut().unwrap().color = color.clone();
            let v = w.add_track(TrackConfig::new(e, 25)).unwrap();
            for i in 0..100 {
                w.write_sample(v, sample(i)).unwrap();
            }
            w.finish().unwrap();
        }
        let bytes = std::fs::read(path).unwrap();
        let indexed = Measured::new(&bytes);
        let file = mp4::open(&indexed).unwrap();
        let t = &file.tracks[0];
        let src = Guard(bytes.clone(), t.samples[0].offset);
        let m = movie_video_source(&src, Limits { bytes: 1 << 20, calls: 100 }, || false).unwrap();
        eprintln!("{name} sparse {:?} indexed {:?}", m.usage, indexed.stats());
        assert_eq!(m.entry.video.as_ref().unwrap().color, color);
        assert_eq!(m.rotation, t.display_rotation());
        assert_eq!((m.samples, m.sample_bytes, m.frame_rate(), m.seconds()), (100, 6400, 25., 4.));
        let exact = Limits { bytes: m.usage.bytes, calls: m.usage.calls };
        movie_video_source(&src, exact, || false).unwrap();
        assert!(movie_video_source(&src, exact, || true).is_err());
        for short in [Limits { bytes: exact.bytes - 1, ..exact }, Limits { calls: exact.calls - 1, ..exact }] {
            assert!(movie_video_source(&src, short, || false).is_err());
        }
    }
}

#[test]
fn movie_empty_edit_keeps_presentation_separate_from_media() {
    use frontload::inspect::{Limits, movie_video};
    let p = temp("empty-edit.mov");
    let mut w = Mp4Writer::new(rw(&p), WriterOptions::new(Brand::Mov)).unwrap();
    let mut cfg = TrackConfig::new(entry(), 25);
    cfg.edits = vec![
        mp4::Edit { segment_duration: 1000, media_time: -1, media_rate: 65536 },
        mp4::Edit { segment_duration: 1200, media_time: 2, media_rate: 65536 },
    ];
    let v = w.add_track(cfg).unwrap();
    for i in 0..27 {
        w.write_sample(v, sample(i)).unwrap();
    }
    w.finish().unwrap();
    // Stale tkhd must not erase the empty edit.
    let mut bytes = std::fs::read(&p).unwrap();
    let tk = bytes.windows(4).position(|w| w == b"tkhd").unwrap() + 4;
    assert_eq!(bytes[tk], 0);
    bytes[tk + 20..tk + 24].copy_from_slice(&1080u32.to_be_bytes());
    std::fs::write(&p, bytes).unwrap();
    let m = movie_video(&p, Limits { bytes: 1 << 20, calls: 100 }, || false).unwrap();
    assert_eq!(m.edits.len(), 2);
    assert_eq!(m.edits[0].media_time, -1);
    assert_eq!(m.media_seconds(), 1.08);
    assert_eq!(m.seconds(), 2.2);
}

#[test]
fn sparse_text_shares_the_movie_budget() {
    use frontload::inspect::{Limits, movie_metadata_source};
    for brand in [Brand::Mp4, Brand::Mov] {
        let path = temp("movie-text.mov");
        let mut options = WriterOptions::new(brand);
        options.metadata = vec![("©nam".into(), "Title ★".into()), ("©ART".into(), "Artist".into())];
        let mut w = Mp4Writer::new(rw(&path), options).unwrap();
        let v = w.add_track(TrackConfig::new(entry(), 25)).unwrap();
        w.write_sample(v, sample(0)).unwrap();
        w.finish().unwrap();
        let bytes = std::fs::read(path).unwrap();
        let (m, t) = movie_metadata_source(&bytes, Limits { bytes: 1 << 20, calls: 100 }, || false).unwrap();
        assert_eq!(m.track_count, 1);
        assert_eq!(t, mp4::open(&bytes).unwrap().metadata);
        assert_eq!(t.title(), Some("Title ★"));
        assert_eq!(t.get("©ART"), Some("Artist"));
        let exact = Limits { bytes: m.usage.bytes, calls: m.usage.calls };
        assert!(movie_metadata_source(&bytes, exact, || true).is_err());
        assert!(movie_metadata_source(&bytes, Limits { bytes: exact.bytes - 1, ..exact }, || false).is_err());
    }
}
