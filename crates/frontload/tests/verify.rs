//! A copy is proven lossless, damage to it is caught, and tag edits go through the safe write.

use std::fs::OpenOptions as FsOpen;
use std::os::unix::fs::FileExt;
use std::path::PathBuf;

use frontload::media::isobmff::AvcConfig;
use frontload::mkv::{self, MuxOptions, TrackKind, TrackSpec};
use frontload::mp4::{self, Brand, SampleEntry, TrackConfig, WriteSample, WriterOptions};
use frontload::verify::{Difference, verify};
use frontload::{Finding, check, inplace};

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("frontload-verify-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    let _ = std::fs::remove_file(&p);
    p
}

fn rw(path: &PathBuf) -> std::fs::File {
    FsOpen::new().read(true).write(true).create(true).truncate(true).open(path).unwrap()
}

fn write_mkv(path: &PathBuf) {
    let mut v = TrackSpec::new(TrackKind::Video, "V_UNCOMPRESSED");
    v.default_duration_ns = Some(40_000_000);
    v.video_size = Some((16, 16));
    let mut w = mkv::Writer::new(rw(path), vec![v], MuxOptions::default(), mkv::Plan::new(4_000_000_000)).unwrap();
    for i in 0..100u64 {
        w.write_frame(0, (i * 40_000_000) as i64, i % 25 == 0, &[i as u8; 64], None).unwrap();
    }
    w.finish().unwrap();
}

fn write_mp4(path: &PathBuf) {
    let entry = SampleEntry::avc(AvcConfig::new(vec![vec![0x67, 0x42, 0, 0x1E]], vec![vec![0x68, 0xCE]], 4), 64, 48);
    let mut w = mp4::Writer::new(rw(path), WriterOptions::new(Brand::Mp4), mp4::Plan::new(100, 1)).unwrap();
    let v = w.add_track(TrackConfig::new(entry, 25)).unwrap();
    for i in 0..100u32 {
        w.write_sample(v, WriteSample { data: &[i as u8; 64], duration: 1, composition_offset: 0, is_sync: i % 25 == 0 }).unwrap();
    }
    w.finish().unwrap();
}

fn flip(path: &PathBuf, at: u64) {
    let f = FsOpen::new().read(true).write(true).open(path).unwrap();
    let mut b = [0u8];
    f.read_exact_at(&mut b, at).unwrap();
    f.write_all_at(&[b[0] ^ 0xFF], at).unwrap();
}

#[test]
fn a_file_matches_itself_and_a_reseated_mkv_matches_its_source() {
    let src = temp("src.mkv");
    write_mkv(&src);
    let same = verify(&src, &src).unwrap();
    assert!(same.lossless(), "{:?}", same.differences);
    let copy = temp("reseated.mkv");
    mkv::edit::open(&src).unwrap().reseat(&copy, Default::default()).unwrap();
    let c = verify(&src, &copy).unwrap();
    assert!(c.lossless(), "{:?}", c.differences);
}

#[test]
fn one_changed_byte_of_media_is_caught() {
    for (name, write) in [("damaged.mkv", write_mkv as fn(&PathBuf)), ("damaged.mp4", write_mp4)] {
        let src = temp(name);
        write(&src);
        let copy = temp(&format!("copy-{name}"));
        std::fs::copy(&src, &copy).unwrap();
        // The last bytes of the file are the last frame's.
        let len = std::fs::metadata(&copy).unwrap().len();
        flip(&copy, len - 10);
        let c = verify(&src, &copy).unwrap();
        assert!(!c.lossless());
        assert!(c.differences.iter().any(|d| matches!(d, Difference::Packet { field: "bytes", .. })), "{name}: {:?}", c.differences);
    }
}

#[test]
fn one_wrong_chunk_offset_is_caught() {
    let src = temp("offset.mp4");
    write_mp4(&src);
    let copy = temp("offset-copy.mp4");
    std::fs::copy(&src, &copy).unwrap();
    let bytes = std::fs::read(&copy).unwrap();
    let stco = bytes.windows(4).position(|w| w == b"stco").unwrap();
    // The first entry: after the type, version and flags, and the entry count.
    let first = stco + 4 + 4 + 4;
    let old = u32::from_be_bytes(bytes[first..first + 4].try_into().unwrap());
    FsOpen::new().write(true).open(&copy).unwrap().write_all_at(&(old + 8).to_be_bytes(), first as u64).unwrap();
    let c = verify(&src, &copy).unwrap();
    assert!(c.differences.iter().any(|d| matches!(d, Difference::Packet { field: "bytes", .. })), "{:?}", c.differences);
}

#[test]
fn a_changed_tag_shows_as_missing_from_the_copy() {
    let src = temp("tags.mkv");
    write_mkv(&src);
    let copy = temp("tags-edited.mkv");
    std::fs::copy(&src, &copy).unwrap();
    let mut m = mkv::edit::open(&copy).unwrap();
    m.set("TITLE", "first").unwrap();
    mkv::write_plan(&m.plan().unwrap()).unwrap();
    let c = verify(&src, &copy).unwrap();
    // Only tags differ: the copy has one the source does not.
    assert!(c.lossless(), "{:?}", c.differences);
    assert!(c.added.iter().any(|i| i.path.starts_with("Tags/")), "{:?}", c.added);

    let again = temp("tags-again.mkv");
    std::fs::copy(&copy, &again).unwrap();
    let mut m = mkv::edit::open(&again).unwrap();
    m.set("TITLE", "second").unwrap();
    mkv::write_plan(&m.plan().unwrap()).unwrap();
    let c = verify(&copy, &again).unwrap();
    assert!(!c.lossless());
    assert!(c.differences.iter().all(|d| matches!(d, Difference::Missing(i) if i.path.starts_with("Tags/"))), "{:?}", c.differences);
    assert_eq!(mkv::edit::read(&again).unwrap().get("TITLE"), Some("second"));
}

#[test]
fn a_tag_edit_that_fits_keeps_the_file_length_and_the_policy() {
    let p = temp("inplace.mkv");
    write_mkv(&p);
    let len = std::fs::metadata(&p).unwrap().len();
    let mut m = mkv::edit::open(&p).unwrap();
    m.set("COMMENT", &"x".repeat(2000)).unwrap();
    let method = mkv::write_plan(&m.plan().unwrap()).unwrap();
    assert_eq!(std::fs::metadata(&p).unwrap().len(), len);
    assert!(matches!(method, inplace::Method::Clone | inplace::Method::Journal));
    assert!(check(&p).unwrap().ok(), "{:?}", check(&p).unwrap().findings);
    assert_eq!(mkv::edit::read(&p).unwrap().get("COMMENT").map(str::len), Some(2000));
}

#[test]
fn a_tag_edit_too_big_for_the_room_needs_a_copy() {
    let p = temp("toobig.mkv");
    write_mkv(&p);
    let before = std::fs::read(&p).unwrap();
    let mut m = mkv::edit::open(&p).unwrap();
    m.set("COMMENT", &"x".repeat(100_000)).unwrap();
    let plan = m.plan().unwrap();
    assert!(matches!(mkv::write_plan(&plan), Err(inplace::Error::NeedsCopy)));
    assert_eq!(std::fs::read(&p).unwrap(), before);
}

#[test]
fn check_finds_truncation_little_room_and_a_pending_journal() {
    let p = temp("cut.mkv");
    write_mkv(&p);
    let len = std::fs::metadata(&p).unwrap().len();
    FsOpen::new().write(true).open(&p).unwrap().set_len(len - 100).unwrap();
    assert!(check(&p).unwrap().findings.contains(&Finding::Truncated));

    let p = temp("cut.mp4");
    write_mp4(&p);
    let len = std::fs::metadata(&p).unwrap().len();
    FsOpen::new().write(true).open(&p).unwrap().set_len(len - 100).unwrap();
    assert!(check(&p).unwrap().findings.contains(&Finding::Truncated));

    let p = temp("tight.mkv");
    let mut v = TrackSpec::new(TrackKind::Video, "V_UNCOMPRESSED");
    v.video_size = Some((16, 16));
    let mut plan = mkv::Plan::new(1_000_000_000);
    plan.tag_room = 0;
    let mut w = mkv::Writer::new(rw(&p), vec![v], MuxOptions::default(), plan).unwrap();
    w.write_frame(0, 0, true, &[1; 8], None).unwrap();
    w.finish().unwrap();
    assert!(check(&p).unwrap().findings.iter().any(|f| matches!(f, Finding::LittleRoom { .. })));

    let p = temp("journaled.mkv");
    write_mkv(&p);
    std::fs::write(inplace::journal_path(&p), b"cut short").unwrap();
    assert!(check(&p).unwrap().findings.contains(&Finding::PendingJournal));
    assert_eq!(inplace::recover(&p).unwrap(), inplace::Recovery::Discarded);
    assert!(check(&p).unwrap().ok());
}

#[test]
fn streaming_reports_late_packet_index_and_total_past_display_limit() {
    for (name, write) in [("many.mkv", write_mkv as fn(&PathBuf)), ("many.mp4", write_mp4)] {
        let src = temp(name);
        write(&src);
        let dst = temp(&format!("changed-{name}"));
        std::fs::copy(&src, &dst).unwrap();
        let offsets: Vec<_> = if name.ends_with("mkv") {
            mkv::open(std::fs::File::open(&src).unwrap()).unwrap().tracks[0].samples.iter().map(|s| s.offset).collect()
        } else {
            mp4::open(std::fs::File::open(&src).unwrap()).unwrap().tracks[0].samples.iter().map(|s| s.offset).collect()
        };
        for at in &offsets[60..] {
            flip(&dst, *at);
        }
        let c = verify(&src, &dst).unwrap();
        assert_eq!(c.total, 40);
        assert_eq!(c.differences.len(), 32);
        assert!(matches!(c.differences[0], Difference::Packet { track: 0, index: 60, field: "bytes" }));
    }
}
