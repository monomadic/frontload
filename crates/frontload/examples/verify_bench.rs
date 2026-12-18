//! Run once per process under /usr/bin/time -l (macOS) or -v (Linux).
use std::{path::PathBuf, time::Instant};
fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut args = std::env::args_os().skip(1);
    let src = PathBuf::from(args.next().ok_or("supply a source path")?);
    let dst = args.next().map(PathBuf::from).unwrap_or_else(|| src.clone());
    let start = Instant::now();
    let report = frontload::verify::verify(&src, &dst)?;
    println!("verification {:?}, {} differences", start.elapsed(), report.total);
    if !report.lossless() {
        return Err("verification failed".into());
    }
    Ok(())
}
