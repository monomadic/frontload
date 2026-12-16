# frontload

One codebase for reading and writing MKV, WebM, MP4 and MOV, with the index and spare room
reserved at the front of every file it writes. See [POLICY.md](POLICY.md) for the rules.

```rust
use frontload::{check, probe};

let info = probe(path)?;           // container, and duration (None when unknown or 0)
let report = check(path)?;         // every policy rule the file breaks
```

Writers: `frontload::mkv::Writer` and `frontload::mp4::Writer`, each told ahead of time how long
the file will be (`Plan`) so the reserve fits.

## Layout

| Path | What |
|---|---|
| `crates/frontload` | The crate apps depend on: policy writers, `probe`, `check`. |
| `crates/media` | `craft-media`, forked from [storytold/craft-libs](https://github.com/storytold/craft-libs): the demuxers and muxers. Patched here for the policy; otherwise kept close to upstream. |
| `crates/media-testkit`, `crates/testkit` | Test support for `crates/media`, from the same place. |

## Upstream

`UPSTREAM` names the craft-libs commit `crates/media` matches. To bring in later upstream changes:

```bash
scripts/sync-upstream
```

It applies the upstream diff of the forked paths as one commit and lists the upstream commits it
covers. Conflicts with the policy patches are left for you to resolve, as with any merge.

## License

MIT OR Apache-2.0, as upstream.
