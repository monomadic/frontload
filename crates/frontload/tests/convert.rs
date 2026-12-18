//! Conversion between Matroska and MP4/MOV: every packet moves with the same bytes, what both
//! formats can say is translated, and the rest goes to sidecars.

use std::path::{Path, PathBuf};
use std::process::Command;

use frontload::convert::{self, Options, Outcome};
use frontload::verify;

fn dir() -> PathBuf {
    let d = std::env::temp_dir().join(format!("frontload-convert-{}", std::process::id()));
    std::fs::create_dir_all(&d).unwrap();
    d
}

fn temp(name: &str) -> PathBuf {
    let p = dir().join(name);
    let _ = std::fs::remove_file(&p);
    p
}

/// Run ffmpeg on test sources; `None` when ffmpeg or an encoder it needs is missing.
fn ffmpeg(out: &Path, args: &[&str]) -> Option<()> {
    let ok = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-f", "lavfi", "-i", "testsrc=s=128x96:d=4:r=24000/1001", "-f", "lavfi", "-i", "sine=d=4"])
        .args(args)
        .arg(out)
        .status()
        .is_ok_and(|s| s.success());
    ok.then_some(())
}

/// Each track's packet hashes and presentation times, sorted by time.
fn packets(path: &Path) -> Vec<Vec<(i64, u64)>> {
    verify::packets(path)
        .unwrap()
        .into_iter()
        .map(|t| {
            let mut v: Vec<(i64, u64)> = t.packets.iter().map(|p| (p.pts_ns, p.hash)).collect();
            v.sort_unstable();
            v
        })
        .collect()
}

/// Same bytes in the same order, at times no further apart than `tolerance_ns` once each track
/// is lined up by its first packet (MP4 edit lists are not applied in the raw times).
fn same(a: &[(i64, u64)], b: &[(i64, u64)], tolerance_ns: i64) {
    assert_eq!(a.len(), b.len());
    let (a0, b0) = (a[0].0, b[0].0);
    for (x, y) in a.iter().zip(b) {
        assert_eq!(x.1, y.1, "a packet's bytes differ");
        assert!(((x.0 - a0) - (y.0 - b0)).abs() <= tolerance_ns, "{} vs {}", x.0 - a0, y.0 - b0);
    }
}

fn source_mkv(name: &str) -> Option<PathBuf> {
    let d = dir().join(name);
    std::fs::create_dir_all(&d).unwrap();
    std::fs::write(d.join("a.srt"), "1\n00:00:01,000 --> 00:00:02,000\n<i>Hello</i> there\n\n2\n00:00:02,500 --> 00:00:03,500\nSecond\n").unwrap();
    let ok = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-y", "-i"])
        .arg(d.join("a.srt"))
        .arg(d.join("a.ass"))
        .status()
        .is_ok_and(|s| s.success());
    if !ok {
        return None;
    }
    std::fs::write(
        d.join("meta.txt"),
        ";FFMETADATA1\ntitle=Test film\nartist=Someone\nMYTAG=custom value\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=0\nEND=2000\ntitle=Opening\n[CHAPTER]\nTIMEBASE=1/1000\nSTART=2000\nEND=4000\ntitle=End\n",
    )
    .unwrap();
    std::fs::write(d.join("font.ttf"), b"not really a font").unwrap();
    let src = d.join("src.mkv");
    let _ = std::fs::remove_file(&src);
    let (srt, ass, meta, font) = (d.join("a.srt"), d.join("a.ass"), d.join("meta.txt"), d.join("font.ttf"));
    #[rustfmt::skip]
    let args = [
        "-f", "lavfi", "-i", "sine=f=600:d=4", "-i", srt.to_str()?, "-i", ass.to_str()?, "-i", meta.to_str()?,
        "-map", "0", "-map", "1", "-map", "2", "-map", "3", "-map", "4", "-map_metadata", "5",
        "-c:v", "libx264", "-bf", "2", "-g", "24", "-c:a:0", "aac", "-c:a:1", "vorbis", "-strict", "-2", "-ac:a:1", "2", "-c:s", "copy",
        "-metadata:s:a:0", "language=eng", "-metadata:s:a:0", "title=Main audio", "-metadata:s:a:1", "language=fre",
        "-metadata:s:s:0", "language=eng", "-metadata:s:s:1", "language=ger",
        "-attach", font.to_str()?, "-metadata:s:t", "mimetype=font/ttf",
    ];
    ffmpeg(&src, &args)?;
    Some(src)
}

#[test]
fn matroska_becomes_mp4_with_every_packet_and_sidecars_for_the_rest() {
    let Some(src) = source_mkv("film") else { return };
    let out = dir().join("film").join("film.mp4");
    let _ = std::fs::remove_file(&out);
    let r = convert::convert(&src, &out, &Options::default()).unwrap();
    let outcomes: Vec<&Outcome> = r.tracks.iter().map(|t| &t.outcome).collect();
    assert!(
        matches!(outcomes.as_slice(), [Outcome::Moved, Outcome::Moved, Outcome::Sidecar(_), Outcome::Translated { .. }, Outcome::Translated { .. }]),
        "{r:#?}"
    );
    // Vorbis has no place in MP4; the ASS styling and SRT italics are kept beside it.
    for name in ["film.2.fre.mka", "film.3.eng.srt", "film.4.ger.ass", "film.extra.mkv"] {
        assert!(dir().join("film").join(name).exists(), "{name} missing: {r:#?}");
    }
    let (a, b) = (packets(&src), packets(&out));
    same(&a[0], &b[0], 0);
    same(&a[1], &b[1], 0);
    // The Vorbis sidecar holds the same packets.
    same(&a[2], &packets(&dir().join("film").join("film.2.fre.mka"))[0], 0);

    let tags = frontload::tags::read(&out).unwrap();
    let text = |k: &str| tags.tags.iter().find(|t| t.key == k).and_then(|t| t.value.text().map(str::to_string));
    assert_eq!(text("com.apple.quicktime.title").as_deref(), Some("Test film"));
    assert_eq!(text("com.apple.quicktime.artist").as_deref(), Some("Someone"));
    assert_eq!(text("MYTAG").as_deref(), Some("custom value"));
    assert_eq!(frontload::chapters::read(&out).unwrap().marks().len(), 2);
    let subs = frontload::subtitles::tracks(&out).unwrap();
    assert_eq!(subs.iter().filter(|s| s.format == frontload::subtitles::Format::TimedText).count(), 2, "{subs:?}");
    assert!(frontload::repair::diagnose(&out).unwrap().is_empty());

    // And back: the sidecars beside the MP4 come back, so the file is the one it started as: every
    // track in its place with its id, the original subtitles, the attachment, chapters and tags.
    let back = temp("back.mkv");
    let r = convert::convert(&out, &back, &Options::default()).unwrap();
    assert!(r.sidecars.is_empty(), "{r:#?}");
    let c = packets(&back);
    assert_eq!(c.len(), a.len());
    for (x, y) in a.iter().zip(&c) {
        same(x, y, 50_000);
    }
    let open = |p: &Path| frontload_containers::matroska::open(std::fs::File::open(p).unwrap()).unwrap();
    let (m0, m1) = (open(&src), open(&back));
    assert_eq!(m1.info.title.as_deref(), Some("Test film"));
    let ids = |m: &frontload_containers::matroska::MkvFile| m.tracks.iter().map(|t| (t.uid, t.codec_id.clone(), t.language.clone())).collect::<Vec<_>>();
    assert_eq!(ids(&m0), ids(&m1));
    let files =
        |m: &frontload_containers::matroska::MkvFile| m.attachments.iter().map(|a| (a.name.clone(), a.media_type.clone(), a.data_size)).collect::<Vec<_>>();
    assert_eq!(files(&m0), files(&m1));
    for i in [3, 4] {
        let (x, y) = (frontload::subtitles::read(&src, i).unwrap(), frontload::subtitles::read(&back, i).unwrap());
        assert_eq!(x.render().unwrap(), y.render().unwrap(), "subtitle track {i}");
    }
    assert_eq!(frontload::chapters::read(&back).unwrap().marks(), frontload::chapters::read(&src).unwrap().marks());
    let tags = frontload::tags::read(&back).unwrap();
    let text = |k: &str| tags.tags.iter().filter(|t| t.key == k).filter_map(|t| t.value.text()).collect::<Vec<_>>();
    assert_eq!(text("ARTIST"), ["Someone"]);
    assert_eq!(text("MYTAG"), ["custom value"]);
    assert!(text("FRONTLOAD_CONVERT").is_empty() && text("com.frontload.convert").is_empty());
    assert!(frontload::repair::diagnose(&back).unwrap().is_empty());
}

#[test]
fn codecs_move_both_ways() {
    #[rustfmt::skip]
    let cases: &[(&str, &[&str])] = &[
        ("hevc-opus.mp4", &["-c:v", "libx265", "-x265-params", "log-level=none", "-tag:v", "hvc1", "-c:a", "libopus"]),
        ("h264-flac.mp4", &["-c:v", "libx264", "-c:a", "flac", "-strict", "-2"]),
        ("h264-ac3.mp4", &["-c:v", "libx264", "-c:a", "ac3"]),
        ("h264-eac3.mp4", &["-c:v", "libx264", "-c:a", "eac3"]),
        ("mpeg4-mp3.mp4", &["-c:v", "mpeg4", "-c:a", "libmp3lame"]),
        ("hevc-eac3.mkv", &["-c:v", "libx265", "-x265-params", "log-level=none", "-c:a", "eac3"]),
        ("vp9-opus.mkv", &["-c:v", "libvpx-vp9", "-deadline", "realtime", "-c:a", "libopus"]),
        ("h264-mp3.mkv", &["-c:v", "libx264", "-c:a", "libmp3lame"]),
    ];
    for (name, args) in cases {
        let src = temp(name);
        if ffmpeg(&src, args).is_none() {
            eprintln!("{name}: ffmpeg cannot make it, skipped");
            continue;
        }
        let out = temp(&format!("converted-{}", if name.ends_with(".mkv") { name.replace(".mkv", ".mp4") } else { name.replace(".mp4", ".mkv") }));
        let r = convert::convert(&src, &out, &Options::default()).unwrap_or_else(|e| panic!("{name}: {e}"));
        assert!(r.tracks.iter().all(|t| t.outcome == Outcome::Moved), "{name}: {r:#?}");
        let tolerance = if name.ends_with(".mp4") { 50_000 } else { 0 };
        for (a, b) in packets(&src).iter().zip(&packets(&out)) {
            same(a, b, tolerance);
        }
        let decoded = Command::new("ffmpeg").args(["-nostdin", "-v", "error", "-i"]).arg(&out).args(["-f", "null", "-"]).output().unwrap();
        assert!(decoded.stderr.is_empty(), "{name}: {}", String::from_utf8_lossy(&decoded.stderr));
    }
}

#[test]
fn pcm_and_timecode_from_a_mov() {
    let src = temp("prores.mov");
    if ffmpeg(&src, &["-c:v", "prores_ks", "-c:a", "pcm_s24le", "-timecode", "01:00:00:00"]).is_none() {
        return;
    }
    let out = temp("prores.mkv");
    let r = convert::convert(&src, &out, &Options::default()).unwrap();
    // The PCM samples join into blocks; the check compares the bytes as one stream.
    assert_eq!(r.tracks[0].outcome, Outcome::Moved);
    assert_eq!(r.tracks[1].outcome, Outcome::Moved);
    assert!(matches!(r.tracks[2].outcome, Outcome::Sidecar(_)), "{r:#?}");
    let tags = frontload::tags::read(&out).unwrap();
    assert!(tags.tags.iter().any(|t| t.key == "TIMECODE" && t.value.text() == Some("01:00:00:00")), "{tags:#?}");
    // And back to MOV: PCM again, and the timecode track comes back from its sidecar, linked to
    // the video as it was, instead of staying a tag.
    let back = temp("prores-back.mov");
    let r = convert::convert(&out, &back, &Options::default()).unwrap();
    assert!(r.sidecars.is_empty(), "{r:#?}");
    let (a, b) = (packets(&src), packets(&back));
    assert_eq!(a.len(), b.len());
    // The PCM is packed differently in each format; the conversion compares it as one stream.
    for i in [0, 2] {
        same(&a[i], &b[i], 50_000);
    }
    let mov = frontload_containers::isobmff::open(std::fs::File::open(&back).unwrap()).unwrap();
    let kinds: Vec<_> = mov.tracks.iter().map(|t| t.kind).collect();
    use frontload_containers::isobmff::TrackKind;
    assert_eq!(kinds, [TrackKind::Video, TrackKind::Audio, TrackKind::Timecode]);
    assert!(mov.tracks[0].references.iter().any(|(k, ids)| &k.0 == b"tmcd" && ids == &[mov.tracks[2].id]), "{:?}", mov.tracks[0].references);
    let tags = frontload::tags::read(&back).unwrap();
    assert!(!tags.tags.iter().any(|t| t.key.contains("TIMECODE") || t.key.contains("frontload")), "{tags:#?}");
}

#[test]
fn refusals() {
    let Some(src) = source_mkv("refusals") else { return };
    assert!(matches!(convert::convert(&src, &temp("same.mkv"), &Options::default()), Err(convert::Error::Unsupported(_))));
    let exists = temp("exists.mp4");
    std::fs::write(&exists, b"x").unwrap();
    assert!(matches!(convert::convert(&src, &exists, &Options::default()), Err(convert::Error::Unsupported(_))));
    assert!(matches!(convert::convert(&src, &temp("what.xyz"), &Options::default()), Err(convert::Error::Unsupported(_))));
}
