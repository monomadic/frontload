# AGENTS.md

`moover` is a Rust library for copying and remuxing MOV/MP4 files without
losing metadata or unknown track data. Start with [README.md](README.md) for
what the project is and why it exists; this file is the working agreement for
changing it.

`AGENTS.md` is a symlink to this file — edit `CLAUDE.md`, never the symlink.

## The one thing to understand first

**This crate's value is entirely in what it does *not* touch.** Any tool can
parse an MP4 and write a new one. `moover` exists because every tool that does
that discards the boxes it has no model for. So the default for any box is:
carry it through byte for byte. Re-encoding a box is the exception, taken only
when that box actually changed, and it needs a reason.

If a change makes the crate understand more of the format but round-trip less
of it verbatim, that change is backwards.

## Non-negotiable invariants

Every rewrite must satisfy all of these before it is allowed to replace a file.
They are cheap — all are computed from the header and `moov`, none needs a
decode — and each one exists because a real failure mode gets past the others.

1. **Nothing points past EOF.** `max(chunk_offset + chunk_bytes)` across all
   tracks lies inside the file.
2. **No chunk byte ranges overlap.** Chunks partition the media; two chunks
   claiming the same bytes means an offset is wrong.
3. **The box inventory is preserved.** Every box present in the input is
   present in the output, unknown boxes included, unless it was deliberately
   removed.
4. **Track count, sample counts and durations are unchanged.**
5. **The original is never modified until a verified replacement exists.**
   Write to a sibling temp file, verify, then swap.

Invariants 1 and 2 are not academic. A file with every chunk offset shifted by
8 bytes still parses, still reports the right duration and stream list, and
decodes **zero** frames. Shift a single chunk and 499 of 500 frames still
decode — the file looks healthy and plays with a glitch. Invariant 1 catches
the first; only invariant 2 catches the second. The numbers are in the crate
docs and reproducible from `tests/fixtures/`.

## Layout

| Path | Purpose |
|---|---|
| `src/boxes.rs` | box tree over `mp4-atom`; byte extents; QuickTime/ISO-BMFF differences |
| `src/tables.rs` | `stsc`/`stco`/`co64`/`stsz`/`stts`/`stss` → chunk offsets, extents, times |
| `src/rewrite.rs` | resize a box, patch offsets, preserve unknown boxes |
| `src/verify.rs` | the invariants above |
| `tests/fixtures/` | generators for pathological files ffmpeg will not produce |

## Testing

The test suite is fixture-driven, because the failure modes this crate guards
against are invisible to unit tests over synthetic structs. Generators live in
`tests/fixtures/` and are documented in `tests/fixtures/README.md`.

```bash
cargo test
cargo test rewrite          # one module
cargo clippy -- -D warnings
```

Every fixture is a file that **still parses and still reports the right
duration** — that is what makes each one worth having. A test that only proves
we reject obviously broken input proves nothing.

When you fix a bug, add the fixture that would have caught it before you fix
the code.

## Dependencies

`mp4-atom` is the box layer and should stay the only hard dependency for the
core. Do not vendor a second MP4 parser. Do not add ffmpeg — the crate must
work on files no decoder will open, and shelling out to a remuxer would
reintroduce exactly the data loss this library exists to avoid. ffmpeg is
fine in dev-dependencies for *generating* fixtures.

## Conventions

- Commit messages: short imperative subject line, body explaining why. Commits
  are SSH-signed via 1Password; if the agent is unreachable, say so rather than
  committing unsigned.
- Public API items carry doc comments that say what is preserved, not just what
  is done.
- Prefer `Option<T>` and real enums over sentinel values. A missing sample
  table is `None`, never a zero.
- No `unsafe`.

## Related

- `tagform` — the tag editor this library was factored out for.
- `mp4doctor` (in the dotfiles repo, `config/zsh/bin/mp4doctor`) — the
  container structure checker whose checks are a working spec for
  `moover::tables` and `moover::verify`.
