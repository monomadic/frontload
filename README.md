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
| `crates/fastmkv` | MKV tag, title and rotation edits in place, and `measure`; `frontload::mkv::edit`. Folded in from monomadic/fastmkv with its history (`git subtree pull --prefix=crates/fastmkv`). |
| `crates/moover` | Lossless MP4/MOV copy and remux, and output validation; `frontload::mp4::copy`. Folded in from monomadic/moover with its history (`git subtree pull --prefix=crates/moover`). |
| `crates/mp4tags` | tagform's `mdta` key writer; `frontload::mp4::tags`. |
| `crates/media-testkit`, `crates/testkit` | Test support for `crates/media`, from the same place. |

## Upstream

`crates/media` carries craft-media's own history: its 253 upstream commits, split out of
craft-libs with `git subtree`. `UPSTREAM` names the craft-libs commit the last sync reached. To
bring in later upstream changes:

```bash
scripts/sync-upstream
```

It merges craft-media's new upstream commits into `crates/media` as history, and applies the
test support crates' upstream diff as one commit. The first run clones craft-libs (blobless,
about ten minutes); every run spends a few minutes on the split. Conflicts with the policy
patches are left for you to resolve, as with any merge.

## License

MIT OR Apache-2.0, as upstream.
