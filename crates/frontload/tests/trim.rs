//! Hard and soft trims of files made by ffmpeg, checked by decoding them with it.
use frontload::chapters::{self, Mark};
use frontload::presentation::Edit;
use frontload::trim::{Options, hard, soft_refusal};
use frontload::{mp4, verify};
use std::{fs, path::Path, path::PathBuf, process::Command};

fn ffmpeg(args: &[&str], out: &Path) -> bool {
    Command::new("ffmpeg").args(["-v", "error", "-y"]).args(args).arg(out).status().is_ok_and(|s| s.success())
}

/// 4 s at 10 fps, a keyframe a second, with a rising tone, two chapters and a subtitle over 0.5 to 1.5 s.
fn clip(dir: &Path, name: &str, codec: &[&str]) -> Option<PathBuf> {
    let (srt, meta) = (dir.join("s.srt"), dir.join("m.txt"));
    fs::write(&srt, "1\n00:00:00,500 --> 00:00:01,500\nacross\n\n2\n00:00:03,500 --> 00:00:03,900\nlate\n").unwrap();
    fs::write(
        &meta,
        ";FFMETADATA1\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=2000\ntitle=One\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=2000\nEND=4000\ntitle=Two\n",
    )
    .unwrap();
    let path = dir.join(name);
    let subs = if name.ends_with("mkv") { "srt" } else { "mov_text" };
    let mut args = vec!["-f", "lavfi", "-i", "testsrc2=size=160x90:rate=10", "-f", "lavfi", "-i", "aevalsrc=0.5*sin(2*PI*(200+100*t)*t):s=48000"];
    args.extend(["-i", srt.to_str().unwrap(), "-i", meta.to_str().unwrap(), "-map", "0:v", "-map", "1:a", "-map", "2:s", "-map_metadata", "3"]);
    args.extend(["-map_chapters", "3", "-t", "4", "-g", "10", "-c:s", subs]);
    args.extend(codec);
    ffmpeg(&args, &path).then_some(path)
}
const H264: &[&str] = &["-c:v", "libx264", "-bf", "2", "-c:a", "aac"];

fn frames(path: &Path) -> Vec<String> {
    let out = Command::new("ffmpeg")
        .args(["-v", "error", "-i"])
        .arg(path)
        .args(["-map", "0:v", "-fps_mode", "passthrough", "-f", "framemd5", "-"])
        .output()
        .unwrap();
    assert!(out.stderr.is_empty(), "{}", String::from_utf8_lossy(&out.stderr));
    String::from_utf8(out.stdout).unwrap().lines().filter(|l| !l.starts_with('#')).map(|l| l.rsplit(',').next().unwrap().trim().to_owned()).collect()
}
fn sound(path: &Path) -> Vec<f32> {
    let out = Command::new("ffmpeg").args(["-v", "error", "-i"]).arg(path).args(["-map", "0:a", "-f", "f32le", "-"]).output().unwrap();
    out.stdout.as_chunks::<4>().0.iter().map(|c| f32::from_le_bytes(*c)).collect()
}
/// How far `new` starts from `at` in `old`, in samples, by the best match of a stretch of it.
fn offset(old: &[f32], new: &[f32], at: usize) -> i64 {
    let part = &new[8000..12000];
    let error = |shift: i64| -> f32 {
        let from = (at as i64 + 8000 + shift) as usize;
        part.iter().zip(&old[from..]).map(|(a, b)| (a - b) * (a - b)).sum()
    };
    (-1200..1200).min_by(|a, b| error(*a).total_cmp(&error(*b))).unwrap()
}
fn titles(path: &Path) -> Vec<(u64, String)> {
    chapters::read(path).unwrap().marks().into_iter().map(|m| (m.start_ns / 1_000_000, m.title)).collect()
}
fn subtitle_times(path: &Path) -> Vec<(String, String)> {
    let out = Command::new("ffprobe")
        .args(["-v", "error", "-select_streams", "s", "-show_entries", "packet=pts_time,duration_time,size", "-of", "csv=p=0"])
        .arg(path)
        .output()
        .unwrap();
    String::from_utf8(out.stdout)
        .unwrap()
        .lines()
        .map(|l| l.split(',').map(str::to_owned).collect::<Vec<_>>())
        .filter(|f| f[2].parse::<u32>().unwrap() > 2)
        .map(|f| (f[0].clone(), f[1].clone()))
        .collect()
}

#[test]
fn a_hard_trim_holds_the_range_and_nothing_else() {
    let dir = tempfile::tempdir().unwrap();
    for (name, codec) in [
        ("a.mp4", H264),
        ("a.mov", &["-c:v", "libx264", "-bf", "2", "-c:a", "pcm_s16le"]),
        ("a.mkv", H264),
        ("frag.mp4", &["-c:v", "libx264", "-bf", "0", "-c:a", "aac", "-movflags", "frag_keyframe+empty_moov+delay_moov"]),
    ] {
        let Some(src) = clip(dir.path(), name, codec) else { return };
        let before = fs::read(&src).unwrap();
        let (all, heard) = (frames(&src), sound(&src));
        assert_eq!(all.len(), 40);
        for (a, b) in [(0., 2.), (1., 3.), (2., 4.)] {
            let what = format!("{name} {a}..{b}");
            let dst = dir.path().join(format!("out-{a}-{name}"));
            let report = hard(&src, &dst, (a, b), &Options::default()).unwrap_or_else(|e| panic!("{what}: {e}"));
            assert_eq!(report.extra_frames, 0, "{what}");
            assert_eq!(frames(&dst), all[a as usize * 10..b as usize * 10], "{what}");
            let info = frontload::probe(&dst).unwrap();
            assert!((info.duration_ns.unwrap() as f64 / 1e9 - 2.).abs() < 0.03, "{what} {info:?}");
            let new = sound(&dst);
            assert!((new.len() as i64 - 96000).abs() < 2100, "{what} {}", new.len());
            // Matroska starts on a whole packet, and ffmpeg does not pad the gap in raw output.
            let slack = if name.ends_with("mkv") { 1024 } else { 48 };
            assert!(offset(&heard, &new, a as usize * 48000).abs() <= slack, "{what} {}", offset(&heard, &new, a as usize * 48000));
            let expected: &[(u64, &str)] = if a == 0. {
                &[(0, "One")]
            } else if a == 1. {
                &[(0, "One"), (1000, "Two")]
            } else {
                &[(0, "Two")]
            };
            assert_eq!(titles(&dst), expected.iter().map(|t| (t.0, t.1.to_owned())).collect::<Vec<_>>(), "{what}");
            assert_eq!(frontload::check(&dst).unwrap().findings, [], "{what}");
            assert!(fs::metadata(&dst).unwrap().len() < before.len() as u64 * 7 / 10 + 80_000, "{what}");
        }
        assert!(before == fs::read(&src).unwrap(), "the source is only read");
        let out = dir.path().join(format!("no-{name}"));
        for range in [(0.5, 2.), (1., 2.5), (3., 1.), (f64::NAN, 1.)] {
            assert!(hard(&src, &out, range, &Options::default()).is_err() && !out.exists(), "{name} {range:?}");
        }
        assert!(hard(&src, &out, (1., 2.), &Options { stop: &|| true, ..Default::default() }).is_err() && !out.exists());
    }
}

#[test]
fn a_subtitle_across_the_cut_is_clipped() {
    let dir = tempfile::tempdir().unwrap();
    let Some(src) = clip(dir.path(), "a.mkv", H264) else { return };
    let dst = dir.path().join("b.mkv");
    hard(&src, &dst, (1., 3.), &Options::default()).unwrap();
    assert_eq!(subtitle_times(&dst), [("0.000000".to_owned(), "0.500000".to_owned())]);
    // Counts muxers noted per track are no longer true, so they go; other tags stay.
    let tags = String::from_utf8_lossy(&fs::read(&dst).unwrap()).into_owned();
    assert!(!tags.contains("DURATION") && tags.contains("ENCODER"));
}

/// Frames shown before the end keyframe can be decoded from it, so it has to stay.
#[test]
fn an_open_group_keeps_the_keyframe_it_needs() {
    let dir = tempfile::tempdir().unwrap();
    let x265 =
        &["-c:v", "libx265", "-x265-params", "open-gop=1:bframes=3:b-adapt=0:keyint=10:min-keyint=10:scenecut=0:log-level=none", "-c:a", "aac"];
    for name in ["o.mp4", "o.mkv"] {
        let Some(src) = clip(dir.path(), name, x265) else { return };
        let all = frames(&src);
        let dst = dir.path().join(format!("cut-{name}"));
        let report = hard(&src, &dst, (1., 3.), &Options::default()).unwrap();
        assert_eq!(report.extra_frames, 1);
        let shown = 20 + usize::from(name.ends_with("mkv"));
        assert_eq!(frames(&dst), all[10..10 + shown], "{name}");
    }
}

#[test]
fn only_movies_take_a_soft_trim() {
    let dir = tempfile::tempdir().unwrap();
    let Some(mkv) = clip(dir.path(), "a.mkv", H264) else { return };
    assert!(soft_refusal(&mkv).unwrap().unwrap().contains("Matroska"));
    let before = fs::read(&mkv).unwrap();
    assert!(Edit::Trim(Some((1., 3.))).plan(&mkv).is_err() && before == fs::read(&mkv).unwrap());
    let subtitled = clip(dir.path(), "s.mp4", H264).unwrap();
    assert!(soft_refusal(&subtitled).unwrap().is_some(), "subtitles would not move with it");
}

/// Chapters move with a soft trim, and come back exactly when it comes off.
#[test]
fn a_soft_trim_carries_chapters() {
    let dir = tempfile::tempdir().unwrap();
    for ext in ["mp4", "mov"] {
        let path = dir.path().join(format!("c.{ext}"));
        let input = ["-f", "lavfi", "-i", "testsrc2=size=160x90:rate=10", "-f", "lavfi", "-i", "sine=sample_rate=48000"];
        // The sound ends before the picture, as it often does.
        if !ffmpeg(&[&input[..], &["-filter:a", "atrim=end=3.9", "-t", "4", "-g", "10", "-c:v", "libx264", "-c:a", "aac"]].concat(), &path) {
            return;
        }
        let mark = |s: u64, t: &str| Mark { start_ns: s * 1_000_000_000, end_ns: None, title: t.into() };
        chapters::set_marks(&path, &[mark(0, "One"), mark(2, "Two"), mark(3, "Three")]).unwrap();
        assert_eq!(soft_refusal(&path).unwrap(), None);
        let moov = |p: &Path| {
            let m = mp4::open(&fs::File::open(p).unwrap()).unwrap();
            let data = fs::read(p).unwrap();
            let at = m.moov_offset as usize;
            data[at + 8..at + u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize].to_vec()
        };
        let (original, all, packets) = (moov(&path), frames(&path), verify::packets(&path).unwrap());
        let probed = |p: &Path| {
            let out = Command::new("ffprobe")
                .args(["-v", "error", "-show_entries", "chapter=start_time:chapter_tags=title", "-of", "csv=p=0"])
                .arg(p)
                .output();
            String::from_utf8(out.unwrap().stdout).unwrap().lines().map(str::to_owned).collect::<Vec<_>>()
        };
        for (range, expected) in [
            ((1., 4.), vec!["0.000000,One", "1.000000,Two", "2.000000,Three"]),
            ((0.5, 2.5), vec!["0.000000,One", "1.500000,Two"]),
            ((0.5, 1.5), vec!["0.000000,One"]),
        ] {
            Edit::Trim(Some(range)).plan(&path).unwrap().apply().unwrap();
            assert_eq!(frames(&path), all[(range.0 * 10.) as usize..(range.1 * 10.) as usize], "{ext} {range:?}");
            assert_eq!(probed(&path), expected, "{ext} {range:?}");
            assert_eq!(soft_refusal(&path).unwrap(), None, "it can be moved");
        }
        // A hard trim of a soft-trimmed file is on the original clock.
        let dst = dir.path().join(format!("h.{ext}"));
        hard(&path, &dst, (2., 4.), &Options::default()).unwrap();
        assert_eq!(frames(&dst), all[20..40]);
        assert_eq!(titles(&dst), [(0, "Two".to_owned()), (1000, "Three".to_owned())], "{ext}");
        Edit::Trim(None).plan(&path).unwrap().apply().unwrap();
        assert!(original == moov(&path), "{ext}: the header is as it was");
        assert!(packets.iter().zip(verify::packets(&path).unwrap()).all(|(a, b)| a.packets == b.packets));
    }
}

/// FFmpeg leaves the next track's number at 2 in a fragmented file; a chapter track that took it
/// would hide the sound.
#[test]
fn a_new_chapter_track_gets_a_number_of_its_own() {
    let dir = tempfile::tempdir().unwrap();
    let Some(path) = clip(dir.path(), "f.mp4", &["-c:v", "libx264", "-c:a", "aac", "-movflags", "frag_keyframe+empty_moov+delay_moov"]) else {
        return;
    };
    chapters::set_marks(&path, &[Mark { start_ns: 0, end_ns: None, title: "One".into() }]).unwrap();
    let mut ids: Vec<u32> = mp4::open(&fs::File::open(&path).unwrap()).unwrap().tracks.iter().map(|t| t.id).collect();
    let n = ids.len();
    ids.sort_unstable();
    ids.dedup();
    assert!(n == 4 && ids.len() == n, "{ids:?}");
    assert!(!sound(&path).is_empty());
}

/// Without an edit list FFmpeg starts the video after the sound's lead-in, at 0.021 s.
#[test]
fn a_video_that_starts_late_still_does() {
    let dir = tempfile::tempdir().unwrap();
    let Some(src) = clip(dir.path(), "l.mp4", &["-c:v", "libx264", "-bf", "0", "-c:a", "aac", "-movflags", "frag_keyframe+empty_moov"]) else {
        return;
    };
    let late = |p: &Path| {
        let out = Command::new("ffprobe")
            .args(["-v", "error", "-select_streams", "v", "-show_entries", "packet=pts_time", "-of", "csv=p=0"])
            .arg(p)
            .output();
        String::from_utf8(out.unwrap().stdout).unwrap().lines().map(|l| l.trim_end_matches(',').parse::<f64>().unwrap()).collect::<Vec<_>>()
    };
    let mkv = dir.path().join("l.mkv");
    assert!(ffmpeg(
        &["-itsoffset", "0.05", "-i", src.to_str().unwrap(), "-i", src.to_str().unwrap(), "-map", "0:v", "-map", "1:a", "-c", "copy"],
        &mkv
    ));
    for src in [src, mkv] {
        let (times, all) = (late(&src), frames(&src));
        let dst = dir.path().join(format!("cut.{}", src.extension().unwrap().to_str().unwrap()));
        hard(&src, &dst, (0., times[20]), &Options::default()).unwrap();
        assert_eq!(frames(&dst), all[..20]);
        assert!(late(&dst).iter().zip(&times).all(|(a, b)| (a - b).abs() < 0.002), "{:?} {times:?}", late(&dst));
    }
}
