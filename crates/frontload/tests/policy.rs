use std::fs::OpenOptions as FsOpen;
use std::io::{Seek, SeekFrom, Write};
use std::path::PathBuf;

use frontload::media::isobmff::{AvcConfig, FragmentedWriter};
use frontload::mkv::{self, MuxOptions, TrackKind, TrackSpec};
use frontload::mp4::{self, Brand, SampleEntry, TrackConfig, WriteSample, WriterOptions};
use frontload::{Container, Finding, check, probe};

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("frontload-tests-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    dir.join(name)
}

fn rw(path: &PathBuf) -> std::fs::File {
    FsOpen::new().read(true).write(true).create(true).truncate(true).open(path).unwrap()
}

fn video_spec() -> TrackSpec {
    let mut v = TrackSpec::new(TrackKind::Video, "V_UNCOMPRESSED");
    v.default_duration_ns = Some(40_000_000);
    v.video_size = Some((16, 16));
    v
}

/// Ten seconds of 25 fps video, a keyframe every 25 frames.
fn write_mkv(path: &PathBuf, frames: u64, plan_ns: u64) {
    let mut w = mkv::Writer::new(rw(path), vec![video_spec()], MuxOptions::default(), mkv::Plan::new(plan_ns)).unwrap();
    for i in 0..frames {
        w.write_frame(0, (i * 40_000_000) as i64, i % 25 == 0, &[i as u8; 32], None).unwrap();
    }
    w.finish().unwrap();
}

#[test]
fn mkv_writer_follows_the_policy() {
    let p = temp("policy.mkv");
    write_mkv(&p, 250, 10_000_000_000);
    let r = check(&p).unwrap();
    assert_eq!(r.container, Container::Mkv);
    assert!(r.ok(), "{:?}", r.findings);
    let info = probe(&p).unwrap();
    assert_eq!(info.duration_ns, Some(10_000_000_000));
}

#[test]
fn mkv_cues_that_outgrow_the_plan_go_last_and_check_says_so() {
    let p = temp("outgrown.mkv");
    // Planned for one second with no tag room, written for an hour of cues.
    let mut plan = mkv::Plan::new(1_000_000_000);
    plan.tag_room = 0;
    let mut w = mkv::Writer::new(rw(&p), vec![video_spec()], MuxOptions::default(), plan).unwrap();
    for i in 0..90_000u64 {
        w.write_frame(0, (i * 40_000_000) as i64, i % 25 == 0, &[1], None).unwrap();
    }
    w.finish().unwrap();
    let r = check(&p).unwrap();
    // No tag room was asked for, so check also reports how little there is.
    assert_eq!(r.findings, vec![Finding::CuesNotAtFront, Finding::LittleRoom { bytes: 144 }]);
    assert_eq!(probe(&p).unwrap().duration_ns, Some(3_600_000_000_000));
}

#[test]
fn unfinished_mkv_has_no_duration_rather_than_zero() {
    let p = temp("unfinished.mkv");
    let mut w = mkv::Writer::new(rw(&p), vec![video_spec()], MuxOptions::default(), mkv::Plan::new(1_000_000_000)).unwrap();
    w.write_frame(0, 0, true, &[1; 8], None).unwrap();
    drop(w);
    let r = check(&p).unwrap();
    assert!(r.findings.contains(&Finding::NoDuration), "{:?}", r.findings);
    assert!(!r.findings.contains(&Finding::DurationZero));
}

#[test]
fn mkv_duration_zero_reads_as_unknown() {
    let p = temp("zero.mkv");
    write_mkv(&p, 25, 1_000_000_000);
    // Overwrite the Duration value with 0.0, as other muxers leave it.
    let bytes = std::fs::read(&p).unwrap();
    let at = bytes.windows(3).position(|w| w == [0x44, 0x89, 0x88]).unwrap() + 3;
    let mut f = FsOpen::new().write(true).open(&p).unwrap();
    f.seek(SeekFrom::Start(at as u64)).unwrap();
    f.write_all(&0f64.to_be_bytes()).unwrap();
    drop(f);
    assert!(check(&p).unwrap().findings.contains(&Finding::DurationZero));
    // The reader falls back to the samples instead of reporting a length of 0.
    assert_eq!(probe(&p).unwrap().duration_ns, Some(1_000_000_000));
}

fn avc_entry() -> SampleEntry {
    SampleEntry::avc(AvcConfig::new(vec![vec![0x67, 0x42, 0, 0x1E]], vec![vec![0x68, 0xCE]], 4), 64, 48)
}

fn write_mp4(path: &PathBuf, samples: u32, planned: u64, brand: Brand) {
    let mut w = mp4::Writer::new(rw(path), WriterOptions::new(brand), mp4::Plan::new(planned, 1)).unwrap();
    let v = w.add_track(TrackConfig::new(avc_entry(), 25)).unwrap();
    for i in 0..samples {
        w.write_sample(v, WriteSample { data: &[i as u8; 64], duration: 1, composition_offset: 0, is_sync: i % 25 == 0 }).unwrap();
    }
    w.finish().unwrap();
}

#[test]
fn mp4_writer_follows_the_policy() {
    for (brand, container) in [(Brand::Mp4, Container::Mp4), (Brand::Mov, Container::Mov)] {
        let p = temp(if brand == Brand::Mp4 { "policy.mp4" } else { "policy.mov" });
        write_mp4(&p, 250, 250, brand);
        let r = check(&p).unwrap();
        assert_eq!(r.container, container);
        assert!(r.ok(), "{:?}", r.findings);
        assert_eq!(probe(&p).unwrap().duration_ns, Some(10_000_000_000));
        // The media reads back.
        let f = frontload::mp4::open(std::fs::File::open(&p).unwrap()).unwrap();
        assert_eq!(f.tracks[0].samples.len(), 250);
    }
}

#[test]
fn mp4_that_outgrows_its_plan_still_gets_moov_in_front() {
    let p = temp("outgrown.mp4");
    let mut plan = mp4::Plan::new(0, 0);
    plan.metadata_room = 0;
    let mut w = mp4::Writer::new(rw(&p), WriterOptions::new(Brand::Mp4), plan).unwrap();
    let v = w.add_track(TrackConfig::new(avc_entry(), 25)).unwrap();
    for i in 0..20_000u32 {
        w.write_sample(v, WriteSample { data: &[1; 4], duration: 1 + i % 3, composition_offset: 0, is_sync: i % 7 == 0 }).unwrap();
    }
    w.finish().unwrap();
    let r = check(&p).unwrap();
    assert!(!r.findings.contains(&Finding::MoovNotAtFront), "{:?}", r.findings);
    let f = frontload::mp4::open(std::fs::File::open(&p).unwrap()).unwrap();
    assert_eq!(f.tracks[0].samples.len(), 20_000);
}

#[test]
fn check_flags_fragmented_mp4() {
    let p = temp("fragmented.mp4");
    let mut w = FragmentedWriter::new(rw(&p), WriterOptions::new(Brand::Mp4));
    let v = w.add_track(TrackConfig::new(avc_entry(), 25)).unwrap();
    for i in 0..50u32 {
        w.write_sample(v, WriteSample { data: &[1; 4], duration: 1, composition_offset: 0, is_sync: i % 25 == 0 }).unwrap();
    }
    w.finish().unwrap();
    assert!(check(&p).unwrap().findings.contains(&Finding::Fragmented));
}

#[test]
fn front_probe_needs_only_first_page() {
    struct Front(Vec<u8>);
    impl frontload::media::ByteSource for Front {
        fn len(&self) -> u64 {
            self.0.len() as u64
        }
        fn read_at(&self, at: u64, b: &mut [u8]) -> std::io::Result<()> {
            assert!(at + b.len() as u64 <= 4096, "read at {at}");
            self.0.read_at(at, b)
        }
    }
    let p = temp("prefix");
    for mkv in [true, false] {
        if mkv {
            write_mkv(&p, 250, 10_000_000_000);
        } else {
            write_mp4(&p, 250, 250, Brand::Mp4);
        }
        let src = Front(std::fs::read(&p).unwrap());
        assert_eq!(frontload::probe::probe_source(&src).unwrap().duration_ns, Some(10_000_000_000));
    }
}

#[test]
fn probe_read_budget() {
    use frontload::probe::{Measured, ReadStats, probe_source};
    let p = temp("budget");
    for mkv in [true, false] {
        if mkv {
            write_mkv(&p, 250, 10_000_000_000);
        } else {
            write_mp4(&p, 250, 250, Brand::Mp4);
        }
        let src = Measured::new(std::fs::File::open(&p).unwrap());
        let info = probe_source(&src).unwrap();
        let full = Measured::new(std::fs::File::open(&p).unwrap());
        if mkv {
            assert_eq!(mkv::open(&full).unwrap().duration_ns(), info.duration_ns);
        } else {
            let movie = mp4::open(&full).unwrap();
            assert_eq!(Some(movie.duration * 1_000_000_000 / u64::from(movie.timescale)), info.duration_ns);
        }
        println!("{:?} probe {:?}, full {:?}", info.container, src.stats(), full.stats());
        assert_eq!(src.stats(), ReadStats { calls: 1, bytes: 4096, end: 4096 });
        assert!(full.stats().end > src.stats().end);
    }
}

#[test]
fn read_stats_count_repeated_reads_and_exclude_errors() {
    use frontload::{
        media::ByteSource,
        probe::{Measured, ReadStats},
    };
    let s = Measured::new(vec![0; 32]);
    s.read_at(20, &mut [0; 4]).unwrap();
    s.read_at(0, &mut [0; 8]).unwrap();
    s.read_at(0, &mut [0; 8]).unwrap();
    assert!(s.read_at(31, &mut [0; 2]).is_err());
    assert_eq!(s.stats(), ReadStats { calls: 3, bytes: 20, end: 24 });
}
