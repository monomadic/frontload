use frontload::{mkv, mp4, presentation::Edit, verify};
use std::{
    fs::{self, File},
    process::Command,
};

fn exercise(ext: &str) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join(format!("clip.{ext}"));
    if Command::new("ffmpeg").arg("-version").output().is_err() {
        return;
    }
    assert!(
        Command::new("ffmpeg")
            .args([
                "-v",
                "error",
                "-f",
                "lavfi",
                "-i",
                "testsrc2=size=160x90:rate=10",
                "-f",
                "lavfi",
                "-i",
                "sine=frequency=440:sample_rate=48000",
                "-t",
                "4",
                "-c:v",
                "libx264",
                "-g",
                "10",
                "-c:a",
                "aac"
            ])
            .arg(&path)
            .status()
            .unwrap()
            .success()
    );
    let packets = verify::packets(&path).unwrap();
    assert_eq!(packets.len(), 2);
    let apply = |op: Edit| {
        let estimate = op.preview(&path).unwrap();
        let plan = op.plan(&path).unwrap_or_else(|e| panic!("{ext} {op:?} plan {e}"));
        assert_eq!(estimate.method, plan.method);
        assert_eq!(estimate.temporary_bytes, plan.temporary_bytes);
        assert_eq!(estimate.remaining_reserve, plan.remaining_reserve);
        plan.apply().unwrap_or_else(|e| panic!("{ext} {op:?} apply {e}"));
        let after = verify::packets(&path).unwrap();
        assert_eq!(after.len(), packets.len());
        for (a, b) in packets.iter().zip(after) {
            assert_eq!(a.tick_ns, b.tick_ns);
            assert!(a.packets == b.packets, "changed packets {op:?}");
        }
    };
    let movie = || mp4::open(&File::open(&path).unwrap()).unwrap();
    let video = || mkv::open(File::open(&path).unwrap()).unwrap().tracks[0].video.clone().unwrap();
    let before = fs::read(&path).unwrap();
    let journal = frontload::inplace::journal_path(&path);
    fs::write(&journal, b"pending").unwrap();
    assert!(Edit::Rotate(90).preview(&path).is_err());
    assert_eq!(fs::read(&journal).unwrap(), b"pending");
    fs::remove_file(journal).unwrap();
    assert!(Edit::Crop(Some([150, 1, 20, 20])).plan(&path).is_err());
    assert!(Edit::Rotate(12).plan(&path).is_err());
    assert!(before == fs::read(&path).unwrap());
    apply(Edit::Crop(Some([10, 6, 120, 64])));
    if ext == "mkv" {
        let v = video();
        assert_eq!(v.crop, (6, 20, 10, 30));
        assert_eq!((v.display_width, v.display_height), (Some(120), Some(64)));
    } else {
        let t = &movie().tracks[0];
        let clap = t.entries[0].video.as_ref().unwrap().clean_aperture.as_ref().unwrap();
        assert_eq!((clap.width, clap.height, clap.horiz_offset, clap.vert_offset), ((120, 1), (64, 1), (-20, 2), (-14, 2)));
        assert_eq!((t.width, t.height), (120, 64));
    }
    apply(Edit::Rotate(90));
    if ext == "mkv" {
        assert_eq!(video().projection.unwrap().roll, 90.);
        assert_eq!(video().crop, (6, 20, 10, 30));
    } else {
        assert_eq!(movie().tracks[0].matrix[1], -65536);
    }
    apply(Edit::Rotate(0));
    apply(Edit::Crop(None));
    if ext == "mkv" {
        assert_eq!(video().crop, (0, 0, 0, 0));
        return;
    }
    let hashes = || {
        let out = Command::new("ffmpeg")
            .args(["-v", "error", "-i"])
            .arg(&path)
            .args(["-map", "0:v", "-fps_mode", "passthrough", "-f", "framemd5", "-"])
            .output()
            .unwrap();
        assert!(out.status.success());
        String::from_utf8(out.stdout)
            .unwrap()
            .lines()
            .filter(|l| !l.starts_with('#'))
            .map(|l| l.rsplit(',').next().unwrap().trim().to_owned())
            .collect::<Vec<_>>()
    };
    let frames = hashes();
    assert_eq!(frames.len(), 40);
    let original = movie();
    assert!(original.tracks[0].entries[0].video.as_ref().unwrap().clean_aperture.is_none());
    for (start, end) in [(1., 3.), (0.5, 3.5)] {
        apply(Edit::Trim(Some((start, end))));
        let m = movie();
        let duration = ((end - start) * m.timescale as f64) as u64;
        assert_eq!(m.duration, duration);
        let mut data = fs::read(&path).unwrap();
        let at = m.moov_offset as usize;
        let len = u32::from_be_bytes(data[at..at + 4].try_into().unwrap()) as usize;
        assert_eq!(frontload::presentation::original_timeline(&mut data[at + 8..at + len]).unwrap(), Some((start, end)));
        assert_eq!(hashes(), frames[(start * 10.) as usize..(end * 10.) as usize]);
        for (t, o) in m.tracks.iter().zip(&original.tracks) {
            assert_eq!(t.tkhd_duration, duration);
            assert_eq!(t.edits[0].media_time, o.edits[0].media_time + (start * t.timescale as f64) as i64);
        }
    }
    assert!(Edit::Trim(Some((0., 5.))).plan(&path).is_err());
    apply(Edit::Trim(None));
    let restored = movie();
    assert_eq!(restored.duration, original.duration);
    for (t, o) in restored.tracks.iter().zip(original.tracks) {
        assert_eq!(t.edits, o.edits);
    }
}
#[test]
fn mp4_edits() {
    exercise("mp4")
}
#[test]
fn mov_edits() {
    exercise("mov")
}
#[test]
fn mkv_edits() {
    exercise("mkv")
}
