//! MKV copies keep every packet and tag, put the Cues in front, and give Cues to files that
//! had none.

use std::path::PathBuf;

use frontload::check;
use frontload::media::matroska::MkvWriter;
use frontload::mkv::copy::{self, Error, Options};
use frontload::mkv::{MuxOptions, TrackKind, TrackSpec};
use frontload::verify::verify;

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("frontload-mkvcopy-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    let _ = std::fs::remove_file(&p);
    p
}

/// Where the Cues are, and where the first cluster is.
fn layout(path: &PathBuf) -> (Option<u64>, u64) {
    let m = fastmkv::open(path).unwrap();
    let cues = m.survey.elements.iter().find(|e| e.id == fastmkv::ebml::CUES).map(|e| e.offset);
    (cues, m.survey.cluster_offsets[0])
}

/// A file with its Cues after the clusters, as most muxers leave them.
fn written(path: &PathBuf) {
    let mut v = TrackSpec::new(TrackKind::Video, "V_UNCOMPRESSED");
    v.default_duration_ns = Some(40_000_000);
    v.video_size = Some((16, 16));
    let opts = MuxOptions { cluster_duration_ns: 1_000_000_000, ..MuxOptions::default() };
    let mut w = MkvWriter::new(std::fs::File::create(path).unwrap(), vec![v], opts).unwrap();
    for i in 0..300u64 {
        w.write_frame(0, (i * 40_000_000) as i64, i % 25 == 0, &[i as u8; 40], None).unwrap();
    }
    w.finish().unwrap();
}

/// The same file without Cues, from mkvmerge; `None` when mkvmerge is not installed.
fn without_cues(path: &PathBuf) -> Option<()> {
    let src = temp("for-mkvmerge.mkv");
    written(&src);
    let out = std::process::Command::new("mkvmerge").arg("-q").arg("--no-cues").arg("-o").arg(path).arg(&src).output().ok()?;
    out.status.success().then_some(())
}

#[test]
fn a_copy_puts_the_cues_in_front_and_keeps_everything() {
    let src = temp("cues.mkv");
    written(&src);
    assert!(layout(&src).0.unwrap() > layout(&src).1);
    let dst = temp("cues-copy.mkv");
    let r = copy::copy(&src, &dst, Options::default()).unwrap();
    assert_eq!(r.cues_built, 0);
    let (cues, first) = layout(&dst);
    assert!(cues.unwrap() < first);
    assert!(check(&dst).unwrap().ok(), "{:?}", check(&dst).unwrap().findings);
    let c = verify(&src, &dst).unwrap();
    assert!(c.lossless() && c.added.is_empty(), "{:?} {:?}", c.differences, c.added);
}

#[test]
fn a_file_without_cues_gets_them() {
    let src = temp("bare.mkv");
    if without_cues(&src).is_none() {
        eprintln!("mkvmerge is not installed: skipped");
        return;
    }
    assert_eq!(layout(&src).0, None);
    let dst = temp("bare-copy.mkv");
    let r = copy::copy(&src, &dst, Options::default()).unwrap();
    assert!(r.cues_built > 0);
    let (cues, first) = layout(&dst);
    assert!(cues.unwrap() < first);
    let c = verify(&src, &dst).unwrap();
    assert!(c.lossless(), "{:?}", c.differences);
    assert!(c.added.iter().all(|i| i.path.starts_with("Cues")), "{:?}", c.added);
    // Each cue lands on a cluster that starts with the keyframe it names.
    let mut d = frontload::mkv::Demuxer::new(std::fs::File::open(&dst).unwrap()).unwrap();
    let cue_times: Vec<i64> = frontload::mkv::open(std::fs::File::open(&dst).unwrap()).unwrap().cues.iter().map(|c| c.time as i64).collect();
    let mut keys = Vec::new();
    while let Some(p) = d.next_packet().unwrap() {
        if p.keyframe {
            keys.push(p.pts);
        }
    }
    assert!(!cue_times.is_empty() && cue_times.iter().all(|t| keys.contains(t)));
}

#[test]
fn a_refused_file_writes_nothing() {
    let src = temp("live.mkv");
    written(&src);
    // An unknown Segment size, as a live recording leaves it.
    let mut bytes = std::fs::read(&src).unwrap();
    let seg = bytes.windows(4).position(|w| w == [0x18, 0x53, 0x80, 0x67]).unwrap() + 4;
    bytes[seg..seg + 8].copy_from_slice(&[0x01, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF, 0xFF]);
    std::fs::write(&src, &bytes).unwrap();
    let dst = temp("live-copy.mkv");
    assert!(matches!(copy::copy(&src, &dst, Options::default()), Err(Error::Refused(_))));
    assert!(!dst.exists());
}
