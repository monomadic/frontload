//! Only derived, disposable outputs are edited. External sources stay local.
use frontload::{chapters, edit, mkv, mp4, tags, tracks, verify};
use std::{
    fs::{self, OpenOptions},
    io::Write,
    path::Path,
    process::Command,
};

fn independent_copy(src: &Path, out: &Path) {
    let info = frontload::probe(src).unwrap();
    assert!(info.duration_ns.is_some());
    match info.container {
        frontload::Container::Mkv | frontload::Container::WebM => {
            mkv::copy::copy(src, out, Default::default()).unwrap();
        }
        _ => {
            mp4::copy::copy(src, out, Default::default()).unwrap();
        }
    }
    assert!(verify::verify(src, out).unwrap().lossless());
    assert_eq!(frontload::probe(out).unwrap().duration_ns, info.duration_ns);
    let counts = |file: &Path| {
        let result = Command::new("ffprobe")
            .args(["-v", "error", "-count_packets", "-show_entries", "stream=codec_type,nb_read_packets", "-of", "csv=p=0"])
            .arg(file)
            .output()
            .unwrap();
        assert!(result.status.success() && !result.stdout.is_empty() && result.stderr.is_empty());
        result.stdout
    };
    assert_eq!(counts(src), counts(out));
}

#[test]
#[ignore = "requires local corpus paths and ffprobe, see benchmarks/corpus.md"]
fn external_producers() {
    let dir = tempfile::tempdir().unwrap();
    for key in ["CAMERA", "PHONE", "QUICKTIME", "RESOLVE"] {
        let src = std::env::var_os(format!("FRONTLOAD_{key}")).expect("set all four fixture paths");
        eprintln!("checking {key}");
        independent_copy(Path::new(&src), &dir.path().join(key));
    }
}

#[test]
fn ffmpeg_and_mkvtoolnix() {
    if ["ffmpeg", "mkvmerge", "ffprobe"].iter().any(|p| Command::new(p).arg("-version").output().is_err()) {
        eprintln!("install ffmpeg and mkvtoolnix to exercise the generator test");
        return;
    }
    let dir = tempfile::tempdir().unwrap();
    let p = dir.path();
    let mp = p.join("input.mp4");
    let mk = p.join("input.mkv");
    assert!(
        Command::new("ffmpeg")
            .args(["-v", "error", "-f", "lavfi", "-i", "testsrc2=s=160x90:r=24:d=3", "-c:v", "mpeg4"])
            .arg(&mp)
            .status()
            .unwrap()
            .success()
    );
    assert!(Command::new("mkvmerge").args(["-q", "-o"]).arg(&mk).arg(&mp).status().unwrap().success());
    independent_copy(&mk, &p.join("out.mkv"));
    let vendor = b"\0\0\0\x10XYZ1raw-data";
    OpenOptions::new().append(true).open(&mp).unwrap().write_all(vendor).unwrap();
    let out = p.join("out.mp4");
    independent_copy(&mp, &out);
    let packets = verify::packets(&out).unwrap();
    let mut changes = edit::Changes {
        chapters: Some(chapters::Chapters::from_marks(&[chapters::Mark { start_ns: 0, end_ns: None, title: "Start".into() }])),
        ..Default::default()
    };
    changes.tracks.edits.push((0, tracks::Edit { language: Some("fra".into()), ..Default::default() }));
    changes.tags = tags::read(&out).unwrap().set_common(&tags::Names::default(), "title", "000").unwrap();
    changes.plan(&out).unwrap().apply().unwrap();
    let len = fs::metadata(&out).unwrap().len();
    for i in 1..=100 {
        let title = format!("{i:03}");
        tags::set_common(&out, &tags::Names::default(), "title", &title).unwrap();
        assert_eq!(fs::metadata(&out).unwrap().len(), len);
        assert_eq!(tags::read(&out).unwrap().get_common(&tags::Names::default(), "title").unwrap().value, tags::Value::Text(title));
    }
    assert_eq!(chapters::read(&out).unwrap().marks()[0].title, "Start");
    assert_eq!(mp4::open(fs::File::open(&out).unwrap()).unwrap().tracks[0].language, "fra");
    assert_eq!(verify::packets(&out).unwrap()[0].packets, packets[0].packets);
    assert!(fs::read(out).unwrap().ends_with(vendor));
}
