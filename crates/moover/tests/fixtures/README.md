# Fixture generators

Pathological files ffmpeg will not produce on its own, each one a case the
rewriter has to survive. All of them take a normal file and damage exactly one
property, leaving the rest valid — which is the point: every output here still
parses, still reports the right duration, and still lists the right streams.

| script | produces | what it tests |
|---|---|---|
| `breakstco.py IN OUT shift N` | every chunk offset moved by N | the whole-file fixup failure. Catchable by the past-EOF invariant |
| `breakstco.py IN OUT one N` | one chunk offset moved by N | the quiet failure. Structurally invisible except to the chunk-overlap invariant |
| `deinterleave.py IN OUT` | each track's chunks in one contiguous block | offset patching over a non-trivial chunk order; also a valid-but-awful layout |

Build the inputs with ffmpeg, e.g.

```sh
ffmpeg -f lavfi -i testsrc=size=320x240:rate=25:duration=20 \
       -f lavfi -i sine=duration=20 \
       -c:v libx264 -pix_fmt yuv420p -g 25 -c:a aac \
       -movflags +faststart base.mp4
```

Other cases worth generating, all of which exist as one-liners: truncate the
file mid-`mdat` (sample tables reference bytes that are not there); append
random bytes (a bogus box after intact media, not truncation — the two look
identical to a naive parser); mux with `-tag:v hev1`; splice a top-level
`uuid` box carrying XMP onto the end (ffmpeg drops it on remux).
