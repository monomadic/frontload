use std::{env, path::PathBuf, process::ExitCode};
fn main() -> ExitCode {
    let paths: Vec<PathBuf> = env::args_os().skip(1).map(PathBuf::from).collect();
    if paths.is_empty() {
        eprintln!("usage: moover-validate FILE [FILE ...]");
        return ExitCode::from(2);
    }
    let mut status = ExitCode::SUCCESS;
    for path in paths {
        match moover::verify::validate_output(&path) {
            Ok(r) => {
                for warning in &r.warnings {
                    eprintln!("{}: warning: {warning}", path.display());
                }
                println!(
                    "{}: {} tracks, {} chunks, {} samples",
                    path.display(),
                    r.tracks,
                    r.chunks,
                    r.samples
                );
            }
            Err(e) => {
                eprintln!("{}: {e}", path.display());
                status = ExitCode::FAILURE;
            }
        }
    }
    status
}
