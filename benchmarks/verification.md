# Packet verification

Run the same release example at 55cbe0e and with streaming comparison. Copy the example
source into the earlier checkout for the baseline. The program compares a file with itself
and includes both packet and inventory passes. On macOS use a fresh process for each run
and record peak resident bytes with Python resource.getrusage(RUSAGE_CHILDREN).ru_maxrss.

```sh
ffmpeg -v error -f lavfi -i color=s=32x32:r=25:d=7200 -c:v libx264 -preset ultrafast -threads 2 long.mkv
cargo build --release -p frontload --example verify_bench
python3 -c 'import subprocess,resource; subprocess.run(["target/release/examples/verify_bench","long.mkv"],check=True);print(resource.getrusage(resource.RUSAGE_CHILDREN).ru_maxrss)'
```

Three alternating runs on local storage, 180,000 synthetic video frames, zero differences.

| Implementation | Verification milliseconds | Peak RSS bytes |
|---|---|---|
| Buffered | 248.39, 247.06, 246.92 | 45957120, 45842432, 45842432 |
| Streaming | 223.68, 223.55, 221.26 | 2719744, 2752512, 2719744 |

This fixture stresses packet count with very small payloads. MP4 still loads sample tables.
Different interleaving or container families fall back to buffered per-track comparison.
