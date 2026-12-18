//! MP4/MOV copies keep every packet and box, put the moov in front, and defragment.

use std::fs::OpenOptions as FsOpen;
use std::io::Write;
use std::path::PathBuf;

use frontload::media::isobmff::{AvcConfig, FragmentedWriter, Mp4Writer};
use frontload::mp4::copy::{self, Error, Options};
use frontload::mp4::{Brand, SampleEntry, TrackConfig, WriteSample, WriterOptions};
use frontload::verify::{inventory, verify};
use frontload::{Finding, check};

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("frontload-mp4copy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    let _ = std::fs::remove_file(&p);
    p
}

fn rw(path: &PathBuf) -> std::fs::File {
    FsOpen::new().read(true).write(true).create(true).truncate(true).open(path).unwrap()
}

fn entry() -> SampleEntry {
    SampleEntry::avc(AvcConfig::new(vec![vec![0x67, 0x42, 0, 0x1E]], vec![vec![0x68, 0xCE]], 4), 64, 48)
}

/// 100 frames with B-frame style composition offsets.
fn sample(i: u32) -> WriteSample<'static> {
    static DATA: [[u8; 48]; 100] = {
        let mut d = [[0u8; 48]; 100];
        let mut i = 0;
        while i < 100 {
            d[i] = [i as u8; 48];
            i += 1;
        }
        d
    };
    WriteSample { data: &DATA[i as usize], duration: 1, composition_offset: if i % 3 == 1 { 2 } else { 0 }, is_sync: i.is_multiple_of(25) }
}

/// The moov after the media, as most cameras and ffmpeg leave it, and an XMP box at the end.
fn moov_last(path: &PathBuf) {
    let mut w = Mp4Writer::new(rw(path), WriterOptions::new(Brand::Mp4)).unwrap();
    let v = w.add_track(TrackConfig::new(entry(), 25)).unwrap();
    for i in 0..100 {
        w.write_sample(v, sample(i)).unwrap();
    }
    w.finish().unwrap();
    let mut f = FsOpen::new().append(true).open(path).unwrap();
    let payload = b"<x:xmpmeta>only copy</x:xmpmeta>";
    f.write_all(&(8 + 16 + payload.len() as u32).to_be_bytes()).unwrap();
    f.write_all(b"uuid").unwrap();
    f.write_all(&[0xBE, 0x7A, 0xCF, 0xCB, 0x97, 0xA9, 0x42, 0xE8, 0x9C, 0x71, 0x99, 0x94, 0x91, 0xE3, 0xAF, 0xAC]).unwrap();
    f.write_all(payload).unwrap();
}

#[test]
fn a_copy_puts_the_moov_in_front_and_keeps_everything() {
    let src = temp("last.mp4");
    moov_last(&src);
    assert!(check(&src).unwrap().findings.contains(&Finding::MoovNotAtFront));
    let dst = temp("last-copy.mp4");
    let r = copy::copy(&src, &dst, Options::default()).unwrap();
    assert!(r.offsets > 0 && !r.widened && r.defragmented.is_empty());
    assert!(check(&dst).unwrap().ok(), "{:?}", check(&dst).unwrap().findings);
    let c = verify(&src, &dst).unwrap();
    assert!(c.lossless() && c.added.is_empty(), "{:?} {:?}", c.differences, c.added);
    let (_, items) = inventory(&dst).unwrap().unwrap();
    assert!(items.iter().any(|i| i.path.starts_with("uuid:be7acfcb")));
    // A copy of the copy is the same file.
    let again = temp("last-copy-2.mp4");
    copy::copy(&dst, &again, Options::default()).unwrap();
    assert_eq!(std::fs::read(&dst).unwrap(), std::fs::read(&again).unwrap());
}

#[test]
fn offsets_past_4_gib_widen_the_chunk_tables() {
    let src = temp("wide.mp4");
    moov_last(&src);
    let dst = temp("wide-copy.mp4");
    // A reserve of almost 4 GiB pushes the media past 32-bit offsets. It is skipped, not
    // written, so the file is sparse where the file system allows it.
    let r = copy::copy(&src, &dst, Options { room: u64::from(u32::MAX) - 1024 }).unwrap();
    assert!(r.widened);
    assert!(std::fs::metadata(&dst).unwrap().len() > u64::from(u32::MAX));
    assert!(verify(&src, &dst).unwrap().lossless());
    let read = || frontload::mp4::open(std::fs::File::open(&dst).unwrap()).unwrap().tracks[0].samples[0].offset;
    let offset = read();
    assert!(offset > u64::from(u32::MAX));
    frontload::tags::set_common(&dst, &Default::default(), "title", "Large").unwrap();
    assert_eq!(read(), offset);
    assert_eq!(frontload::verify::packets(&src).unwrap()[0].packets, frontload::verify::packets(&dst).unwrap()[0].packets);
    std::fs::remove_file(&dst).unwrap();
}

#[test]
fn a_fragmented_file_is_defragmented() {
    let src = temp("frag.mp4");
    let mut w = FragmentedWriter::new(rw(&src), WriterOptions::new(Brand::Mp4));
    let v = w.add_track(TrackConfig::new(entry(), 25)).unwrap();
    for i in 0..100 {
        w.write_sample(v, sample(i)).unwrap();
    }
    w.finish().unwrap();
    assert!(check(&src).unwrap().findings.contains(&Finding::Fragmented));
    let dst = temp("frag-copy.mp4");
    let r = copy::copy(&src, &dst, Options::default()).unwrap();
    assert!(r.defragmented.iter().any(|(k, n)| k == "moof" && *n > 0), "{:?}", r.defragmented);
    assert!(check(&dst).unwrap().ok(), "{:?}", check(&dst).unwrap().findings);
    let c = verify(&src, &dst).unwrap();
    assert_eq!(c.differences.iter().filter(|d| matches!(d, frontload::verify::Difference::Packet { .. })).count(), 0);
    let f = frontload::mp4::open(std::fs::File::open(&dst).unwrap()).unwrap();
    assert_eq!(f.tracks[0].samples.len(), 100);
    assert!(!f.fragmented && f.duration > 0);
}

#[test]
fn a_bad_source_or_an_existing_destination_writes_nothing() {
    let src = temp("bad.mp4");
    moov_last(&src);
    let mut bytes = std::fs::read(&src).unwrap();
    let stco = bytes.windows(4).position(|w| w == b"stco").unwrap() + 12;
    bytes[stco..stco + 4].copy_from_slice(&u32::MAX.to_be_bytes());
    std::fs::write(&src, &bytes).unwrap();
    let dst = temp("bad-copy.mp4");
    assert!(matches!(copy::copy(&src, &dst, Options::default()), Err(Error::Refused(_))));
    assert!(!dst.exists());

    let good = temp("good.mp4");
    moov_last(&good);
    std::fs::write(&dst, b"mine").unwrap();
    assert!(matches!(copy::copy(&good, &dst, Options::default()), Err(Error::Io(_))));
    assert_eq!(std::fs::read(&dst).unwrap(), b"mine");
}
