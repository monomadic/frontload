//! Subtitles: sidecar files round trip, conversions come back unchanged, and text tracks in
//! MKV and MP4 read as cues.

use std::path::{Path, PathBuf};
use std::process::Command;

use frontload::mkv::{self, MuxOptions, TrackKind, TrackSpec};
use frontload::subtitles::{self, Cue, Format, Subtitles};

fn temp(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("frontload-subtitles-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let p = dir.join(name);
    let _ = std::fs::remove_file(&p);
    p
}

const SRT: &str =
    "1\n00:00:00,500 --> 00:00:02,000\nHello <i>there</i>\n\n2\n00:00:02,500 --> 00:01:04,250\nTwo lines\n& a second, with <b>bold</b>\n\n";

const ASS: &str = "[Script Info]
ScriptType: v4.00+
PlayResX: 384

[V4+ Styles]
Format: Name, Fontname, Fontsize, PrimaryColour, SecondaryColour, OutlineColour, BackColour, Bold, Italic, Underline, StrikeOut, ScaleX, ScaleY, Spacing, Angle, BorderStyle, Outline, Shadow, Alignment, MarginL, MarginR, MarginV, Encoding
Style: Default,Arial,20,&H00FFFFFF,&H000000FF,&H00000000,&H00000000,0,0,0,0,100,100,0,0,1,2,0,2,10,10,10,1
Style: Sign,Arial,30,&H0000FFFF,&H000000FF,&H00000000,&H00000000,1,0,0,0,100,100,0,0,1,2,0,8,10,10,10,1

[Events]
Format: Layer, Start, End, Style, Name, MarginL, MarginR, MarginV, Effect, Text
Dialogue: 0,0:00:00.50,0:00:02.00,Default,Bob,0,0,0,,Hello {\\i1}there{\\i0}, friend
Dialogue: 1,0:00:02.50,0:00:04.00,Sign,,0,0,0,,{\\pos(100,50)\\c&H00FF00&}A sign\\Nsecond line
Comment: 0,0:00:03.00,0:00:04.00,Default,,0,0,0,,a note
";

const VTT: &str = "WEBVTT - a title

STYLE
::cue { color: yellow }

NOTE a comment, not a cue

intro
00:00.500 --> 00:02.000 align:start line:10%
Hello <i>there</i> &amp; <v Bob>you</v>

00:01:02.500 --> 00:01:04.000
Two
";

#[test]
fn sidecar_files_round_trip() {
    let srt = subtitles::parse(SRT, Format::SubRip).unwrap();
    assert_eq!(srt.cues.len(), 2);
    assert_eq!(srt.cues[1].end_ns, 64_250_000_000);
    assert_eq!(srt.render().unwrap(), SRT);

    let ass = subtitles::parse(ASS, Format::Ass { ssa: false }).unwrap();
    assert_eq!(ass.cues.len(), 3);
    assert_eq!(ass.cues[1].ass.as_ref().unwrap().get("Style"), Some("Sign"));
    assert_eq!(ass.cues[2].ass.as_ref().unwrap().kind, "Comment");
    assert_eq!(ass.render().unwrap(), ASS);

    let vtt = subtitles::parse(VTT, Format::WebVtt).unwrap();
    assert_eq!(vtt.cues.len(), 2);
    assert_eq!(vtt.cues[0].id.as_deref(), Some("intro"));
    assert_eq!(vtt.cues[0].settings.as_deref(), Some("align:start line:10%"));
    assert!(vtt.header.as_deref().unwrap().contains("::cue"));
    let again = subtitles::parse(&vtt.render().unwrap(), Format::WebVtt).unwrap();
    assert_eq!(again, vtt);

    // A byte order mark and Windows line ends are read too.
    let windows = format!("\u{feff}{}", SRT.replace('\n', "\r\n"));
    assert_eq!(subtitles::parse(&windows, Format::SubRip).unwrap(), srt);
}

#[test]
fn a_conversion_and_back_restores_the_original() {
    let ass = subtitles::parse(ASS, Format::Ass { ssa: false }).unwrap();
    let srt = ass.convert(Format::SubRip);
    let texts: Vec<&str> = srt.cues.iter().map(|c| c.text.as_str()).collect();
    assert_eq!(texts, ["Hello <i>there</i>, friend", "A sign\nsecond line", "a note"]);
    assert_eq!(srt.convert(Format::Ass { ssa: false }).render().unwrap(), ASS);

    // An edited cue takes the edit, in the target's markup, and keeps its ASS fields.
    let mut edited = srt.clone();
    edited.cues[0].text = "Changed <i>here</i>".into();
    let back = edited.convert(Format::Ass { ssa: false });
    assert_eq!(back.cues[0].text, "Changed {\\i1}here{\\i0}");
    assert_eq!(back.cues[0].ass.as_ref().unwrap().get("Name"), Some("Bob"));
    assert_eq!(back.cues[1], subtitles::parse(ASS, Format::Ass { ssa: false }).unwrap().cues[1]);

    let srt = subtitles::parse(SRT, Format::SubRip).unwrap();
    let vtt = srt.convert(Format::WebVtt);
    assert_eq!(vtt.cues[1].text, "Two lines\n&amp; a second, with <b>bold</b>");
    assert_eq!(vtt.convert(Format::SubRip).render().unwrap(), SRT);

    let from_vtt = subtitles::parse(VTT, Format::WebVtt).unwrap().convert(Format::SubRip);
    assert_eq!(from_vtt.cues[0].text, "Hello <i>there</i> & you");

    // Cues made from nothing get a default script header.
    let fresh = Subtitles { format: Format::SubRip, header: None, cues: vec![Cue::new(0, 1_000_000_000, "<b>Hi</b>")], original_header: None };
    let made = fresh.convert(Format::Ass { ssa: false }).render().unwrap();
    assert!(made.contains("[V4+ Styles]") && made.ends_with("Dialogue: 0,0:00:00.00,0:00:01.00,Default,,0,0,0,,{\\b1}Hi{\\b0}\n"), "{made}");
}

#[test]
fn bad_input_is_refused() {
    assert!(subtitles::parse("1\nno timing\ntext\n", Format::SubRip).is_err());
    assert!(subtitles::parse("not a header\n\n00:01.000 --> 00:02.000\nx\n", Format::WebVtt).is_err());
    assert!(subtitles::parse("[Script Info]\n", Format::Ass { ssa: false }).is_err());
}

/// An MKV with a video track, a SubRip track and an ASS track.
fn mkv_with_subtitles(path: &Path) {
    let mut v = TrackSpec::new(TrackKind::Video, "V_UNCOMPRESSED");
    v.default_duration_ns = Some(40_000_000);
    v.video_size = Some((16, 16));
    let mut s = TrackSpec::new(TrackKind::Subtitle, "S_TEXT/UTF8");
    s.language = Some("eng".into());
    s.name = Some("English".into());
    let mut a = TrackSpec::new(TrackKind::Subtitle, "S_TEXT/ASS");
    a.codec_private = ASS.split("Dialogue:").next().unwrap().trim_end().as_bytes().to_vec();
    let mut w = mkv::Writer::new(std::fs::File::create(path).unwrap(), vec![v, s, a], MuxOptions::default(), mkv::Plan::new(4_000_000_000)).unwrap();
    let srt = subtitles::parse(SRT, Format::SubRip).unwrap();
    let ass = subtitles::parse(ASS, Format::Ass { ssa: false }).unwrap();
    for i in 0..100u64 {
        let t = i * 40_000_000;
        w.write_frame(0, t as i64, i % 25 == 0, &[i as u8; 64], None).unwrap();
        for c in srt.cues.iter().filter(|c| c.start_ns > t && c.start_ns <= t + 40_000_000) {
            w.write_frame(1, c.start_ns as i64, true, c.text.as_bytes(), Some(c.end_ns - c.start_ns)).unwrap();
        }
        let shown = ass.cues.iter().filter(|c| c.ass.as_ref().unwrap().kind == "Dialogue").enumerate();
        for (n, c) in shown.filter(|(_, c)| c.start_ns > t && c.start_ns <= t + 40_000_000) {
            let f = c.ass.as_ref().unwrap();
            let line = format!(
                "{n},{},{},{},{},{},{},{},{}",
                f.get("Layer").unwrap(),
                f.get("Style").unwrap(),
                f.get("Name").unwrap(),
                f.get("MarginL").unwrap(),
                f.get("MarginR").unwrap(),
                f.get("MarginV").unwrap(),
                f.get("Effect").unwrap(),
                c.text
            );
            w.write_frame(2, c.start_ns as i64, true, line.as_bytes(), Some(c.end_ns - c.start_ns)).unwrap();
        }
    }
    w.finish().unwrap();
}

#[test]
fn text_tracks_in_mkv_read_as_cues() {
    let p = temp("subs.mkv");
    mkv_with_subtitles(&p);
    let tracks = subtitles::tracks(&p).unwrap();
    assert_eq!(tracks.iter().map(|t| (t.index, &t.format)).collect::<Vec<_>>(), [(1, &Format::SubRip), (2, &Format::Ass { ssa: false })]);
    assert_eq!((tracks[0].language.as_deref(), tracks[0].name.as_deref()), (Some("eng"), Some("English")));

    let srt = subtitles::read(&p, 1).unwrap();
    assert_eq!(srt.render().unwrap(), SRT);
    let ass = subtitles::read(&p, 2).unwrap();
    // The Comment event was never muxed: Matroska holds only what is shown.
    let shown: String = ASS.lines().filter(|l| !l.starts_with("Comment:")).map(|l| format!("{l}\n")).collect();
    assert_eq!(ass.render().unwrap(), shown);
    assert!(matches!(subtitles::read(&p, 0), Err(subtitles::Error::Unsupported(_))));
    let out = temp("extracted.ass");
    subtitles::extract(&p, 2, &out).unwrap();
    assert_eq!(std::fs::read_to_string(&out).unwrap(), shown);
    let out = temp("extracted.vtt");
    subtitles::extract(&p, 1, &out).unwrap();
    assert!(std::fs::read_to_string(&out).unwrap().starts_with("WEBVTT\n\n00:00:00.500 --> 00:00:02.000\nHello <i>there</i>\n"));
}

fn ffmpeg(args: &[&str]) -> bool {
    Command::new("ffmpeg").args(["-nostdin", "-v", "error", "-y"]).args(args).status().is_ok_and(|s| s.success())
}

#[test]
fn tracks_ffmpeg_wrote_read_as_cues() {
    let srt = temp("in.srt");
    std::fs::write(&srt, SRT).unwrap();
    let vtt = temp("in.vtt");
    std::fs::write(&vtt, VTT).unwrap();
    let ass = temp("in.ass");
    std::fs::write(&ass, ASS).unwrap();
    let (mkv, mp4, wv) = (temp("ff.mkv"), temp("ff.mp4"), temp("ffvtt.mkv"));
    let s = |p: &PathBuf| p.to_str().unwrap().to_string();
    let lavfi = ["-f", "lavfi", "-i", "color=c=black:s=16x16:d=70:r=5"];
    let made = ffmpeg(
        &[&lavfi[..], &["-i", &s(&srt), "-i", &s(&ass), "-map", "0", "-map", "1", "-map", "2", "-c:v", "rawvideo", "-c:s", "copy", &s(&mkv)]]
            .concat(),
    ) && ffmpeg(&[&lavfi[..], &["-i", &s(&srt), "-map", "0", "-map", "1", "-c:v", "mpeg4", "-c:s", "mov_text", &s(&mp4)]].concat())
        && ffmpeg(&[&lavfi[..], &["-i", &s(&vtt), "-map", "0", "-map", "1", "-c:v", "rawvideo", "-c:s", "copy", &s(&wv)]].concat());
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        eprintln!("ffmpeg is not installed: skipped");
        return;
    }
    assert!(made, "ffmpeg could not make the test files");
    let want = subtitles::parse(SRT, Format::SubRip).unwrap();
    let plain = |s: &Subtitles| s.cues.iter().map(|c| (c.start_ns, c.end_ns, c.text.clone())).collect::<Vec<_>>();
    assert_eq!(plain(&subtitles::read(&mkv, 1).unwrap()), plain(&want));
    let ass_track = subtitles::read(&mkv, 2).unwrap();
    assert_eq!(
        ass_track.cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(),
        ["Hello {\\i1}there{\\i0}, friend", "{\\pos(100,50)\\c&H00FF00&}A sign\\Nsecond line"]
    );
    assert!(ass_track.header.unwrap().contains("Style: Sign"));

    let mp4_tracks = subtitles::tracks(&mp4).unwrap();
    assert_eq!(mp4_tracks[0].format, Format::TimedText);
    // mov_text keeps no markup.
    let timed = subtitles::read(&mp4, mp4_tracks[0].index).unwrap();
    let stripped: Vec<_> = want
        .cues
        .iter()
        .map(|c| (c.start_ns, c.end_ns, c.text.replace("<i>", "").replace("</i>", "").replace("<b>", "").replace("</b>", "")))
        .collect();
    assert_eq!(plain(&timed), stripped);

    let w = subtitles::read(&wv, 1).unwrap();
    assert_eq!(w.format, Format::WebVtt);
    assert_eq!(w.cues[0].text, "Hello <i>there</i> &amp; <v Bob>you</v>");
    assert_eq!((w.cues[0].id.as_deref(), w.cues[0].settings.as_deref()), (Some("intro"), Some("align:start line:10%")));
}

#[test]
fn a_sidecar_file_adds_a_timed_text_track_to_an_mp4() {
    let src = temp("plain.mp4");
    let made = ffmpeg(&["-f", "lavfi", "-i", "color=c=black:s=64x48:d=70:r=5", "-c:v", "mpeg4", src.to_str().unwrap()]);
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        eprintln!("ffmpeg is not installed: skipped");
        return;
    }
    assert!(made);
    let before = temp("plain-before.mp4");
    std::fs::copy(&src, &before).unwrap();
    // A file ffmpeg wrote has no room, so the first track goes through a copy; the copy has
    // room, so the second is written in place.
    let ass = subtitles::parse(ASS, Format::Ass { ssa: false }).unwrap();
    let opts = subtitles::TrackOptions { language: Some("fra".into()), name: Some("Signs".into()), default: true, uid: None };
    let added = subtitles::add(&src, &ass, &opts).unwrap();
    assert_eq!(added.written, subtitles::Written::Copied);
    assert_eq!((added.markup_dropped, added.overlaps_joined), (2, 0));
    let srt = subtitles::parse(SRT, Format::SubRip).unwrap();
    let second = subtitles::add(&src, &srt, &subtitles::TrackOptions::default()).unwrap();
    assert!(matches!(second.written, subtitles::Written::InPlace(_)), "{second:?}");
    assert_eq!(second.id, added.id + 1);

    let tracks = subtitles::tracks(&src).unwrap();
    assert_eq!(tracks.len(), 2);
    assert_eq!((tracks[0].language.as_deref(), tracks[0].name.as_deref(), tracks[0].default), (Some("fra"), Some("Signs"), true));
    assert_eq!(tracks[1].language, None);
    let back = subtitles::read(&src, tracks[1].index).unwrap();
    let plain: Vec<_> = back.cues.iter().map(|c| (c.start_ns, c.end_ns, c.text.as_str())).collect();
    assert_eq!(plain, [(500_000_000, 2_000_000_000, "Hello there"), (2_500_000_000, 64_250_000_000, "Two lines\n& a second, with bold")]);
    let signs = subtitles::read(&src, tracks[0].index).unwrap();
    assert_eq!(signs.cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["Hello there, friend", "A sign\nsecond line"]);

    // Cues shown at once share a sample.
    let both = Subtitles {
        format: Format::SubRip,
        header: None,
        cues: vec![Cue::new(0, 2_000_000_000, "one"), Cue::new(1_000_000_000, 3_000_000_000, "two")],
        original_header: None,
    };
    let third = subtitles::add(&src, &both, &subtitles::TrackOptions::default()).unwrap();
    assert_eq!(third.overlaps_joined, 1);
    let joined = subtitles::read(&src, subtitles::tracks(&src).unwrap()[2].index).unwrap();
    assert_eq!(joined.cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), ["one", "one\ntwo", "two"]);

    // ffmpeg reads the cues back too, and the video is untouched.
    let out =
        Command::new("ffmpeg").args(["-nostdin", "-v", "error", "-i", src.to_str().unwrap(), "-map", "0:s:1", "-f", "srt", "-"]).output().unwrap();
    assert_eq!(
        String::from_utf8_lossy(&out.stdout),
        "1\n00:00:00,500 --> 00:00:02,000\nHello there\n\n2\n00:00:02,500 --> 00:01:04,250\nTwo lines\n& a second, with bold\n\n"
    );
    let v = frontload::verify::packets(&before).unwrap();
    assert_eq!(format!("{:?}", frontload::verify::packets(&src).unwrap()[0].packets), format!("{:?}", v[0].packets));
}

#[test]
fn track_flags_names_order_and_removal() {
    use frontload::tracks::{self, Changes, Edit};
    // MKV: flags, names and order change; removal is refused for now.
    let p = temp("edit.mkv");
    mkv_with_subtitles(&p);
    let before = frontload::verify::packets(&p).unwrap();
    let edit = Edit { language: Some("pt-BR".into()), name: Some(Some("Portuguese".into())), default: Some(true), forced: Some(true) };
    let w = tracks::change(&p, &Changes { edits: vec![(1, edit), (2, Edit { name: Some(None), ..Edit::default() })], order: Some(vec![0, 2, 1]) })
        .unwrap();
    assert!(!matches!(w, tracks::Written::Unchanged));
    let t = subtitles::tracks(&p).unwrap();
    assert_eq!(t.iter().map(|t| t.format.clone()).collect::<Vec<_>>(), [Format::Ass { ssa: false }, Format::SubRip]);
    assert_eq!((t[1].language.as_deref(), t[1].name.as_deref(), t[1].default, t[1].forced), (Some("pt-BR"), Some("Portuguese"), true, true));
    assert_eq!(t[0].name, None);
    assert_eq!(subtitles::read(&p, 2).unwrap().render().unwrap(), SRT);
    let after = frontload::verify::packets(&p).unwrap();
    assert_eq!(
        format!("{:?}", [&after[0].packets, &after[1].packets, &after[2].packets]),
        format!("{:?}", [&before[0].packets, &before[2].packets, &before[1].packets])
    );
    assert!(matches!(tracks::change(&p, &Changes { edits: vec![], order: Some(vec![0, 1]) }), Err(tracks::Error::Unsupported(_))));

    // MP4: add three subtitle tracks, then edit, reorder and remove them.
    let src = temp("edit.mp4");
    if !ffmpeg(&["-f", "lavfi", "-i", "color=c=black:s=64x48:d=70:r=5", "-c:v", "mpeg4", src.to_str().unwrap()]) {
        eprintln!("ffmpeg is not installed: skipped");
        return;
    }
    let srt = subtitles::parse(SRT, Format::SubRip).unwrap();
    for lang in ["eng", "fra", "deu"] {
        subtitles::add(
            &src,
            &srt,
            &subtitles::TrackOptions { language: Some(lang.into()), name: Some(lang.to_uppercase()), default: lang == "eng", uid: None },
        )
        .unwrap();
    }
    let video = frontload::verify::packets(&src).unwrap()[0].packets.clone();
    let edit = Edit { language: Some("spa".into()), name: Some(Some("Spanish".into())), default: Some(true), forced: None };
    let w =
        tracks::change(&src, &Changes { edits: vec![(1, Edit { default: Some(false), ..Edit::default() }), (2, edit)], order: Some(vec![0, 2, 1]) })
            .unwrap();
    assert!(matches!(w, tracks::Written::InPlace(_)), "{w:?}");
    let t = subtitles::tracks(&src).unwrap();
    let seen: Vec<_> = t.iter().map(|t| (t.index, t.language.clone().unwrap(), t.name.clone().unwrap(), t.default)).collect();
    assert_eq!(seen, [(1, "spa".into(), "Spanish".into(), true), (2, "eng".into(), "ENG".into(), false)]);
    assert_eq!(subtitles::read(&src, 1).unwrap().cues.len(), 2);
    assert_eq!(format!("{:?}", frontload::verify::packets(&src).unwrap()[0].packets), format!("{video:?}"));
    assert!(matches!(
        tracks::change(&src, &Changes { edits: vec![(1, Edit { forced: Some(true), ..Edit::default() })], order: None }),
        Err(tracks::Error::Unsupported(_))
    ));
    let out = Command::new("ffprobe")
        .args([
            "-v",
            "error",
            "-select_streams",
            "s",
            "-show_entries",
            "stream_tags=language:stream_disposition=default",
            "-of",
            "csv=p=0",
            src.to_str().unwrap(),
        ])
        .output()
        .unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), "1,spa\n0,eng\n");
}

#[test]
fn sidecar_files_add_tracks_to_an_mkv() {
    let p = temp("add.mkv");
    if !ffmpeg(&["-f", "lavfi", "-i", "color=c=black:s=64x48:d=70:r=5", "-c:v", "mpeg4", p.to_str().unwrap()]) {
        eprintln!("ffmpeg is not installed: skipped");
        return;
    }
    let video = frontload::verify::packets(&p).unwrap()[0].packets.clone();
    let srt = subtitles::parse(SRT, Format::SubRip).unwrap();
    let ass = subtitles::parse(ASS, Format::Ass { ssa: false }).unwrap();
    let vtt = subtitles::parse(VTT, Format::WebVtt).unwrap();
    let a =
        subtitles::add(&p, &srt, &subtitles::TrackOptions { language: Some("eng".into()), name: Some("English".into()), default: true, uid: None })
            .unwrap();
    assert_eq!((a.written, a.id), (subtitles::Written::Copied, 2));
    subtitles::add(&p, &ass, &subtitles::TrackOptions { language: Some("pt-BR".into()), ..Default::default() }).unwrap();
    subtitles::add(&p, &vtt, &subtitles::TrackOptions::default()).unwrap();

    let t = subtitles::tracks(&p).unwrap();
    let seen: Vec<_> = t.iter().map(|t| (t.index, t.format.clone(), t.language.clone(), t.name.clone(), t.default)).collect();
    assert_eq!(
        seen,
        [
            (1, Format::SubRip, Some("eng".into()), Some("English".into()), true),
            (2, Format::Ass { ssa: false }, Some("pt-BR".into()), None, false),
            (3, Format::WebVtt, Some("und".into()), None, false),
        ]
    );
    assert_eq!(subtitles::read(&p, 1).unwrap().render().unwrap(), SRT);
    let shown: String = ASS.lines().filter(|l| !l.starts_with("Comment:")).map(|l| format!("{l}\n")).collect();
    assert_eq!(subtitles::read(&p, 2).unwrap().render().unwrap(), shown);
    let back = subtitles::read(&p, 3).unwrap();
    assert_eq!(back.cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>(), vtt.cues.iter().map(|c| c.text.as_str()).collect::<Vec<_>>());
    assert!(back.header.unwrap().contains("::cue"));
    assert_eq!(format!("{:?}", frontload::verify::packets(&p).unwrap()[0].packets), format!("{video:?}"));

    assert_eq!(bad_checksums(&p), 0);

    // ffmpeg reads the new tracks as well.
    let out =
        Command::new("ffmpeg").args(["-nostdin", "-v", "error", "-i", p.to_str().unwrap(), "-map", "0:s:0", "-f", "srt", "-"]).output().unwrap();
    assert_eq!(String::from_utf8_lossy(&out.stdout), SRT);
    let out = Command::new("ffmpeg")
        .args(["-nostdin", "-v", "error", "-i", p.to_str().unwrap(), "-map", "0:s:1", "-c", "copy", "-f", "ass", "-"])
        .output()
        .unwrap();
    assert!(
        String::from_utf8_lossy(&out.stdout)
            .contains("Dialogue: 1,0:00:02.50,0:00:04.00,Sign,,0,0,0,,{\\pos(100,50)\\c&H00FF00&}A sign\\Nsecond line")
    );
}

/// How many level 1 elements of a Matroska file fail their CRC-32.
fn bad_checksums(path: &Path) -> usize {
    use fastmkv::ebml;
    let d = std::fs::read(path).unwrap();
    let doc = ebml::header(&d, 0).unwrap();
    let seg_at = (doc.width() + doc.size.unwrap()) as usize;
    let seg = ebml::header(&d[seg_at..], 0).unwrap();
    let body = &d[seg_at + seg.width() as usize..];
    let mut bad = 0;
    for c in ebml::children(body, 0).unwrap() {
        if let Ok(k) = ebml::children(c.data, 0)
            && let Some(crc) = k.first().filter(|k| k.id == ebml::CRC32)
        {
            let sum = fastmkv::crc::crc32(&c.data[crc.whole.len()..]).to_le_bytes();
            bad += usize::from(crc.data != sum);
        }
    }
    bad
}

#[test]
fn a_cue_far_from_any_cluster_start_gets_a_cluster_of_its_own() {
    // Microsecond ticks: a block can sit only 32 ms from its cluster's start.
    let p = temp("fine.mkv");
    let mut v = TrackSpec::new(TrackKind::Video, "V_UNCOMPRESSED");
    v.default_duration_ns = Some(40_000_000);
    v.video_size = Some((16, 16));
    let opts = MuxOptions { timestamp_scale: 1000, cluster_duration_ns: 1_000_000_000, ..MuxOptions::default() };
    let mut w = mkv::Writer::new(std::fs::File::create(&p).unwrap(), vec![v], opts, mkv::Plan::new(4_000_000_000)).unwrap();
    for i in 0..100u64 {
        w.write_frame(0, (i * 40_000_000) as i64, i % 25 == 0, &[i as u8; 64], None).unwrap();
    }
    w.finish().unwrap();
    let before = frontload::verify::packets(&p).unwrap();
    let srt = subtitles::parse(SRT, Format::SubRip).unwrap();
    subtitles::add(&p, &srt, &subtitles::TrackOptions::default()).unwrap();
    assert_eq!(subtitles::read(&p, 1).unwrap().render().unwrap(), SRT);
    assert_eq!(format!("{:?}", frontload::verify::packets(&p).unwrap()[0].packets), format!("{:?}", before[0].packets));
    assert_eq!(bad_checksums(&p), 0);
}
