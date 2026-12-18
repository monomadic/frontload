//! Backend for scripts/storage-bench.py. Only edits private copies in a fresh directory.
use frontload::{edit, mkv, mp4, subtitles, tags};
use std::{
    fs::{self, File},
    path::Path,
    time::Instant,
};
type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;
fn timed<T>(label: &str, op: impl FnOnce() -> Result<T>) -> Result<T> {
    let start = Instant::now();
    let output = op()?;
    println!("{label} {:.3} ms", start.elapsed().as_secs_f64() * 1e3);
    Ok(output)
}
fn scan(root: &Path, count: usize) -> Result<()> {
    let mut found = 0;
    for entry in fs::read_dir(root)? {
        let info = frontload::probe(&entry?.path())?;
        if info.duration_ns.is_none() {
            return Err("missing duration".into());
        }
        found += 1;
    }
    if found != count {
        return Err("wrong folder count".into());
    }
    Ok(())
}
fn copy(src: &Path, dst: &Path, mkv: bool) -> Result<()> {
    if mkv {
        mkv::copy::copy(src, dst, Default::default())?;
    } else {
        mp4::copy::copy(src, dst, Default::default())?;
    }
    Ok(())
}
fn first_seek(path: &Path, mkv: bool) -> Result<()> {
    let file = File::open(path)?;
    let size = if mkv {
        let mut d = mkv::Demuxer::with_options(file, mkv::OpenOptions { index: false, ..Default::default() })?;
        let half = d.file().duration_ns().ok_or("no duration")? / 2;
        d.seek(0, half as i64)?;
        d.next_packet()?.ok_or("no packet")?.data.len()
    } else {
        let movie = mp4::open(&file)?;
        let track = movie.tracks.first().ok_or("missing video")?;
        let n = track.sample_at_presentation_time((track.duration / 2) as i64).ok_or("no sample")?;
        movie.read_sample(&file, 0, track.sync_sample_before(n))?.len()
    };
    if size == 0 {
        return Err("empty packet".into());
    }
    Ok(())
}
fn main() -> Result<()> {
    let args: Vec<_> = std::env::args_os().skip(1).collect();
    if args.len() != 4 {
        return Err("expected volume, fixture directory, file count, repeats".into());
    }
    let dir = tempfile::Builder::new().prefix(".frontload-bench-").tempdir_in(&args[0])?;
    let local = tempfile::tempdir()?;
    let root = dir.path();
    let count = args[2].to_str().ok_or("count")?.parse::<usize>()?;
    let runs = args[3].to_str().ok_or("runs")?.parse::<usize>()?;
    if count == 0 || runs == 0 {
        return Err("positive counts required".into());
    }
    for ext in ["mp4", "mkv"] {
        let mkv = ext == "mkv";
        let name = format!("large.{ext}");
        let normalized = local.path().join(&name);
        copy(&Path::new(&args[1]).join(&name), &normalized, mkv)?;
        let path = root.join(&name);
        let bytes = fs::copy(&normalized, &path)?;
        File::open(&path)?.sync_all()?;
        println!("{ext} {bytes} bytes");
        for i in 0..runs {
            timed("metadata", || Ok(tags::read(&path)?))?;
            timed("seek", || first_seek(&path, mkv))?;
            let names = tags::Names::default();
            let title = format!("Edit {i:03}");
            let plan = edit::Changes { tags: tags::read(&path)?.set_common(&names, "title", &title)?, ..Default::default() }.plan(&path)?;
            let written = timed("edit", || Ok(tags::set_common(&path, &names, "title", &title)?))?;
            println!("{written:?} {} patch bytes", plan.bytes_changed);
            if tags::read(&path)?.get_common(&names, "title").and_then(|t| t.value.text()) != Some(title.as_str()) {
                return Err("incorrect title".into());
            }
            let dst = root.join("copy");
            timed("filesystem", || {
                fs::copy(&path, &dst)?;
                File::open(&dst)?.sync_all()?;
                Ok(())
            })?;
            fs::remove_file(&dst)?;
            timed("checked", || copy(&path, &dst, mkv))?;
            let exe = std::env::current_exe()?.with_file_name("verify_bench");
            let status=std::process::Command::new("python3").args(["-c","import resource,subprocess,sys;subprocess.run(sys.argv[1:],check=True); print('peak RSS',resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss)"]).arg(exe).arg(&path).arg(&dst).status()?;
            if !status.success() {
                return Err("verification failed".into());
            }
            if mkv {
                let subs = subtitles::parse("1\n00:00:01,000 --> 00:00:02,000\nTower\n", subtitles::Format::SubRip)?;
                timed("subtitle", || Ok(subtitles::add(&dst, &subs, &Default::default())?))?;
                let added = subtitles::read(&dst, 1)?;
                if added.cues.len() != 1
                    || added.cues[0].text != "Tower"
                    || added.cues[0].start_ns != 1_000_000_000
                    || added.cues[0].end_ns != 2_000_000_000
                {
                    return Err("subtitle did not round-trip".into());
                }
            }
            fs::remove_file(dst)?;
        }
    }
    let folder = root.join("scan");
    fs::create_dir(&folder)?;
    let seeds = ["mp4", "mkv"].map(|ext| -> Result<Vec<u8>> {
        let name = format!("seed.{ext}");
        let dst = local.path().join(&name);
        copy(&Path::new(&args[1]).join(&name), &dst, ext == "mkv")?;
        Ok(fs::read(dst)?)
    });
    let [a, b] = seeds;
    let seeds = [a?, b?];
    for i in 0..count {
        fs::write(folder.join(i.to_string()), &seeds[i % 2])?;
    }
    for _ in 0..runs {
        timed("scan", || scan(&folder, count))?;
    }
    dir.close()?;
    Ok(())
}

#[test]
fn folder_scan_checks_counts_and_corruption() {
    let d = tempfile::tempdir().unwrap();
    assert!(scan(d.path(), 0).is_ok());
    assert!(scan(d.path(), 1).is_err());
    fs::write(d.path().join("bad"), b"corrupt").unwrap();
    assert!(scan(d.path(), 1).is_err());
}
