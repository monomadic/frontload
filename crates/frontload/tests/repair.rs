//! MKV repair: streamed and live recordings get real sizes, an index and a duration with every
//! packet kept; files cut short or damaged keep every complete block, and only when salvage is
//! asked for.

use std::path::{Path, PathBuf};
use std::process::Command;

use fastmkv::ebml;
use frontload::repair::{self, Class, Kind, Options};

// A readable prefix can prove what was carried, never what was missing.
fn accept_partial(src: &Path, out: &Path) -> repair::Repaired {
    let opts = Options { salvage: true };
    let review = repair::stage(src, out, opts).unwrap();
    assert!(review.metadata().differences.is_empty());
    assert!(review.metadata().incomplete[0].is_some());
    assert!(review.metadata().incomplete[1].is_none());
    assert!(!out.exists());
    review.publish_reviewed().unwrap()
}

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
    let done = accept_partial(&cut, &out);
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
    accept_partial(&bad, &out);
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
fn a_file_that_is_neither_matroska_nor_mp4_is_refused() {
    let p = temp("not.mkv");
    std::fs::write(&p, b"not a matroska file at all").unwrap();
    assert!(matches!(repair::diagnose(&p), Err(repair::Error::Unsupported(_))));
}

/// An MP4 made by ffmpeg with `args` after the inputs. `None` when ffmpeg cannot make it.
fn mp4(name: &str, args: &[&str]) -> Option<PathBuf> {
    let p = temp(name);
    let ok = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-f", "lavfi", "-i", "testsrc=s=64x48:d=10:r=10", "-f", "lavfi", "-i", "sine=d=10", "-c:a", "aac"])
        .args(args)
        .arg(&p)
        .status()
        .is_ok_and(|s| s.success());
    ok.then_some(p)
}

fn repaired(src: &Path, salvage: bool) -> (PathBuf, repair::Repaired) {
    let out = src.with_file_name(format!("fixed-{}", src.file_name().unwrap().to_string_lossy()));
    let _ = std::fs::remove_file(&out);
    let done = if salvage { accept_partial(src, &out) } else { repair::repair(src, &out, Options::default()).unwrap() };
    assert!(repair::diagnose(&out).unwrap().is_empty(), "{:?}", repair::diagnose(&out));
    (out, done)
}

#[test]
fn mp4_layout_problems_are_safe_fixes_that_keep_every_packet() {
    let Some(end) = mp4("end.mp4", &["-c:v", "mpeg4"]) else { return };
    assert_eq!(kinds(&repair::diagnose(&end).unwrap()), [Kind::IndexAtEnd]);
    let (out, _) = repaired(&end, false);
    assert_eq!(packets(&out), packets(&end));

    let frag = mp4("frag.mp4", &["-c:v", "mpeg4", "-movflags", "frag_keyframe+empty_moov"]).unwrap();
    assert_eq!(kinds(&repair::diagnose(&frag).unwrap()), [Kind::Fragmented]);
    let (out, _) = repaired(&frag, false);
    assert_eq!(packets(&out).len(), packets(&frag).len());

    // A duration of 0 in mvhd is worked out from the samples.
    let fast = mp4("fast.mp4", &["-c:v", "mpeg4", "-movflags", "+faststart"]).unwrap();
    assert!(repair::diagnose(&fast).unwrap().is_empty());
    let mut d = std::fs::read(&fast).unwrap();
    let i = d.windows(4).position(|w| w == b"mvhd").unwrap();
    let at = i + 4 + if d[i + 4] == 1 { 24 } else { 16 };
    d[at..at + 4].fill(0);
    let zero = temp("zero.mp4");
    std::fs::write(&zero, d).unwrap();
    assert_eq!(kinds(&repair::diagnose(&zero).unwrap()), [Kind::NoDuration]);
    let (out, _) = repaired(&zero, false);
    let m = frontload::mp4::open(std::fs::File::open(&out).unwrap()).unwrap();
    assert!(m.duration > 0, "{}", m.duration);
    assert_eq!(packets(&out), packets(&fast));
}

#[test]
fn hevc_tagged_hev1_is_retagged_hvc1() {
    let Some(hev) = mp4("hev.mp4", &["-c:v", "libx265", "-tag:v", "hev1", "-x265-params", "log-level=none", "-movflags", "+faststart"]) else {
        eprintln!("ffmpeg has no libx265: skipped");
        return;
    };
    assert_eq!(kinds(&repair::diagnose(&hev).unwrap()), [Kind::Hev1Tag]);
    let (out, _) = repaired(&hev, false);
    let tag = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "v", "-show_entries", "stream=codec_tag_string", "-of", "csv=p=0"])
        .arg(&out)
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&tag.stdout).trim(), "hvc1");
    assert_eq!(packets(&out), packets(&hev));
}

#[test]
fn an_mp4_cut_short_after_its_moov_keeps_the_samples_that_are_there() {
    let Some(fast) = mp4("whole.mp4", &["-c:v", "mpeg4", "-movflags", "+faststart"]) else { return };
    let all = packets(&fast);
    let bytes = std::fs::read(&fast).unwrap();
    let cut = temp("cut.mp4");
    std::fs::write(&cut, &bytes[..bytes.len() * 7 / 10]).unwrap();
    let found = repair::diagnose(&cut).unwrap();
    assert!(matches!(found[0], repair::Problem { kind: Kind::CutShort { .. }, class: Class::Salvage }), "{found:?}");
    assert!(matches!(repair::repair(&cut, &temp("no.mp4"), Options::default()), Err(repair::Error::NotRepaired(_))));
    let (out, done) = repaired(&cut, true);
    let kept = packets(&out);
    assert_eq!(kept.len() as u64, done.blocks_kept);
    assert!(done.blocks_lost > 0 && kept.len() > all.len() / 2);
    assert!(kept.iter().all(|p| all.contains(p)), "a kept packet is not one of the original's");

    // Cut before the end of its moov, the file has no index left: report only.
    std::fs::write(&cut, &bytes[..200]).unwrap();
    let found = repair::diagnose(&cut).unwrap();
    assert!(found.iter().any(|p| p.kind == Kind::NoIndex && p.class == Class::ReportOnly), "{found:?}");
    assert!(matches!(repair::repair(&cut, &temp("none.mp4"), Options { salvage: true }), Err(repair::Error::NotRepaired(_))));
}

#[test]
fn diagnostic_checkpoints_precede_slow_checks_and_can_stop_the_scan() {
    use repair::Check::*;
    let Some(path) = mp4("progress.mp4", &["-c:v", "mpeg4"]) else { return };
    let mut steps = Vec::new();
    let result = repair::diagnose_with_progress(&path, |step, findings| {
        steps.push(step);
        if step == TrackOverlap {
            assert_eq!(kinds(findings), [Kind::IndexAtEnd]);
        }
        Ok(())
    })
    .unwrap();
    assert_eq!(steps, [MovieIndex, TrackOverlap, Duration]);
    assert_eq!(result, repair::diagnose(&path).unwrap());
    let stopped = repair::diagnose_with_progress(&path, |_, _| Err(std::io::ErrorKind::Interrupted.into()));
    assert!(matches!(stopped, Err(repair::Error::Io(_))));
}
