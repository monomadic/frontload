"""Generate disposable FFmpeg fixtures and run the Frontload storage benchmark."""
import argparse
from pathlib import Path
import subprocess
import tempfile

parser = argparse.ArgumentParser(description=__doc__)
parser.add_argument("volume", type=Path, help="existing writable directory")
parser.add_argument("--count", type=int, default=1000)
parser.add_argument("--runs", type=int, default=3)
args = parser.parse_args()
root = Path(__file__).resolve().parents[1]
volume = args.volume.resolve(strict=True)
if not volume.is_dir() or min(args.count, args.runs) < 1:
    parser.error("supply a directory and positive counts")


def run(*cmd):
    subprocess.run(cmd, cwd=root, check=True)


run("cargo", "build", "--release", "-p", "frontload", "--examples")
with tempfile.TemporaryDirectory() as work:
    for stem, source, options in [
        ("seed", "160x90:r=24:d=3", []),
        ("large", "1280x720:r=25:d=30", ["-preset", "ultrafast", "-g", "25"]),
    ]:
        mp4 = Path(work) / (stem + ".mp4")
        run("ffmpeg", "-v", "error", "-f", "lavfi", "-i",
            "testsrc2=s=" + source, "-c:v", "libx264", *options, mp4)
        run("ffmpeg", "-v", "error", "-i", mp4, "-c", "copy", mp4.with_suffix(".mkv"))
    run("target/release/examples/storage", volume, work, str(args.count), str(args.runs))
