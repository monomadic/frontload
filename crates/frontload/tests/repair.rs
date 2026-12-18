//! MKV repair: streamed and live recordings get real sizes, an index and a duration with every
//! packet kept; files cut short or damaged keep every complete block, and only when salvage is
//! asked for.

use std::path::{Path, PathBuf};
use std::process::Command;

use fastmkv::ebml;
use frontload::repair::{self, Class, Kind, Options};

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("frontload-repair-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    let _ = std::fs::remove_file(&p);
    p
}

/// What ffmpeg writes to a pipe: a Segment of unknown size, no Cues and no duration.
/// `None` when ffmpeg is not installed.
fn streamed(name: &str) -> Option<PathBuf> {
    let p = temp(name);
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc=s=64x48:d=20:r=10", "-f", "lavfi", "-i", "sine=d=20"])
        .args(["-c:v", "mpeg4", "-g", "10", "-c:a", "aac", "-f", "matroska", "-"])
        .output()
        .ok()?;
    assert!(out.status.success());
    std::fs::write(&p, out.stdout).unwrap();
    Some(p)
}

/// Every packet's hash, time, duration and flags, as ffmpeg reads them.
fn packets(path: &Path) -> Vec<String> {
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i", path.to_str().unwrap(), "-map", "0", "-c", "copy", "-f", "framemd5", "-"])
        .output()
        .unwrap();
    String::from_utf8(out.stdout).unwrap().lines().filter(|l| !l.starts_with('#')).map(str::to_string).collect()
}

fn kinds(problems: &[repair::Problem]) -> Vec<Kind> {
    problems.iter().map(|p| p.kind.clone()).collect()
}

/// The file with every cluster's size made unknown, as live recorders leave them.
fn unknown_cluster_sizes(path: &Path) -> usize {
    let mut d = std::fs::read(path).unwrap();
    let doc = ebml::header(&d, 0).unwrap();
    let seg_at = (doc.width() + doc.size.unwrap()) as usize;
    let seg = ebml::header(&d[seg_at..], 0).unwrap();
    let mut at = seg_at + seg.width() as usize;
    let mut n = 0;
    while at < d.len() {
        let h = ebml::header(&d[at..], 0).unwrap();
        let size = h.size.unwrap() as usize;
        if h.id == ebml::CLUSTER {
            let s = at + h.id_len as usize;
            d[s] = 0xFF >> (h.size_len - 1);
            d[s + 1..s + h.size_len as usize].fill(0xFF);
            n += 1;
        }
        at += h.width() as usize + size;
    }
    std::fs::write(path, d).unwrap();
    n
}

#[test]
fn a_streamed_recording_is_repaired_with_every_packet() {
    let Some(src) = streamed("streamed.mkv") else { return };
    let clusters = unknown_cluster_sizes(&src);
    assert!(clusters > 10);
    let found = repair::diagnose(&src).unwrap();
    assert_eq!(kinds(&found), [Kind::UnknownSegmentSize, Kind::UnknownClusterSizes { count: clusters }, Kind::NoCues, Kind::NoDuration]);
    assert!(found.iter().all(|p| p.class == Class::Safe));
    // mkv::copy refuses it as it is.
    assert!(frontload::mkv::copy::copy(&src, &temp("refused.mkv"), Default::default()).is_err());

    let out = temp("streamed-fixed.mkv");
    let done = repair::repair(&src, &out, Options::default()).unwrap();
    assert_eq!(done.blocks_lost, 0);
    assert_eq!(packets(&out), packets(&src));
    assert!(repair::diagnose(&out).unwrap().is_empty(), "{:?}", repair::diagnose(&out));
    let m = fastmkv::read(&out).unwrap();
    assert!((m.duration.unwrap() - 20.0).abs() < 0.1, "{:?}", m.duration);
    // A repaired file copies.
    frontload::mkv::copy::copy(&out, &temp("copied.mkv"), Default::default()).unwrap();
}

#[test]
fn a_file_cut_short_keeps_its_complete_blocks_only_when_salvage_is_asked_for() {
    let Some(src) = streamed("whole.mkv") else { return };
    let all = packets(&src);
    let cut = temp("cut.mkv");
    let bytes = std::fs::read(&src).unwrap();
    std::fs::write(&cut, &bytes[..bytes.len() * 7 / 10]).unwrap();

    let found = repair::diagnose(&cut).unwrap();
    assert!(matches!(found[0], repair::Problem { kind: Kind::CutShort { .. }, class: Class::Salvage }), "{found:?}");
    let out = temp("cut-fixed.mkv");
    assert!(matches!(repair::repair(&cut, &out, Options::default()), Err(repair::Error::NotRepaired(_))));
    assert!(!out.exists());
    let done = repair::repair(&cut, &out, Options { salvage: true }).unwrap();
    let kept = packets(&out);
    assert_eq!(kept.len() as u64, done.blocks_kept);
    assert!(kept.len() > all.len() / 2 && kept.len() < all.len());
    assert!(kept.iter().all(|p| all.contains(p)), "a kept packet is not one of the original's");
}

#[test]
fn damage_in_the_middle_is_skipped_to_the_next_good_cluster() {
    let Some(src) = streamed("good.mkv") else { return };
    let all = packets(&src);
    let mut bytes = std::fs::read(&src).unwrap();
    let mid = bytes.len() / 2;
    bytes[mid..mid + 3000].fill(0x55);
    let bad = temp("damaged.mkv");
    std::fs::write(&bad, &bytes).unwrap();

    let found = repair::diagnose(&bad).unwrap();
    assert!(found.iter().any(|p| matches!(p.kind, Kind::Damaged { .. } | Kind::DamagedCluster { .. })), "{found:?}");
    let out = temp("damaged-fixed.mkv");
    repair::repair(&bad, &out, Options { salvage: true }).unwrap();
    let kept = packets(&out);
    // What is lost is near the damage: everything after the next good cluster is there.
    assert!(kept.len() + 60 > all.len() && kept.len() < all.len(), "{} of {}", kept.len(), all.len());
    assert_eq!(kept.last(), all.last());
}

#[test]
fn a_bad_cluster_checksum_is_reported() {
    // ffmpeg writing to a file puts a CRC-32 in every cluster.
    let src = temp("crc.mkv");
    let ok = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc=s=64x48:d=10:r=10", "-c:v", "mpeg4", src.to_str().unwrap()])
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return;
    }
    assert!(repair::diagnose(&src).unwrap().is_empty());
    let mut bytes = std::fs::read(&src).unwrap();
    let n = bytes.len();
    // A byte inside a picture, well past the headers.
    bytes[n * 3 / 4] ^= 0xFF;
    std::fs::write(&src, bytes).unwrap();
    let found = repair::diagnose(&src).unwrap();
    assert!(found.iter().any(|p| matches!(p.kind, Kind::BadChecksum { .. })), "{found:?}");
}

#[test]
fn a_file_that_is_not_matroska_is_refused() {
    let p = temp("not.mkv");
    std::fs::write(&p, b"not a matroska file at all").unwrap();
    assert!(matches!(repair::diagnose(&p), Err(repair::Error::Unsupported(_))));
}
