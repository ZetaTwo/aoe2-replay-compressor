# Notes for agents working on this repository

Background, decisions and research results that are not obvious from the code.
User-facing documentation lives in README.md.

## Workflow

- `cargo test --release`: unit tests plus `tests/corpus.rs`, which round-trips every
  real replay in `testdata/`. It also asserts that every command parses and
  re-serializes exactly, that every header inflates, and that streams which
  support delta transforms get one. It is skipped if `testdata/` is missing.
- `cargo clippy --all-targets` and `cargo fmt --check` must stay clean. CI runs
  stable with `-D warnings`, and the local default toolchain is an older
  nightly that misses newer lints, so check with `cargo +stable clippy
  --all-targets -- -D warnings` before pushing. Lints are
  configured in `Cargo.toml` (`missing_docs`, `unsafe_code = "forbid"`, the
  default clippy groups). README.md is the crate documentation
  (`#![doc = include_str!]`), so its `rust` examples are compiled as doctests and
  must build. `rust-version` is 1.89, the minimum preflate-rs needs.
- **Features:** `cli` (default) enables the binary and its dependencies (`clap`,
  `anyhow`, `tracing-subscriber`); without it, only the library is built.
  `transpose` and `delta` (`delta` implies `transpose`), both on by
  default. They only gate *encoding*: without `transpose`, each chapter's commands
  go untouched into its `tail` blob (same container format). Decoding is never
  gated, so every build decodes every file. Test all three combinations: default,
  `--no-default-features`, and `--no-default-features --features transpose`.
- `scripts/fetch-testdata.sh [count] [gs-prefix]` fills `testdata/` (gitignored)
  from `gs://aoe2-tournament-replays/tcc3/` by default, plus aoe2rec's 9-chapter
  sample `Fallingstar_vs_Eden_multichapter.aoe2record`.
- **The full corpus is local** in `../aoe2rec/corpus/`: the whole bucket as it
  was on 2026-12-01 (13 tournament folders, 4570 series zips, plus 190 loose
  replays in `bench/`; builds 2024-11 to 2026-11, save versions 63.0–68.9). It is
  the user's aoe2rec checkout; read it, never write to it. ttlc is all 63.0,
  and has the single-player campaign replays with triggers (`TriggerSync`).
- `aoe2-replay-compressor roundtrip [--headers MODE] [--all] <files|zips|dirs>`
  encodes and decodes every replay (zips as in the corpus are read directly)
  and prints, for each one that fails, the first differing section and file
  offset (chapter offsets, header, command *n*, tail, trailing bytes). It also
  counts headers stored raw and chapters with unframed tails, which round-trip
  but compress badly, so it doubles as a parser health check. It compresses at
  zstd-3, since the level does not affect correctness. Whole corpus:
  `roundtrip ../aoe2rec/corpus/*/`. Last run (2026-12-04, `--headers
  redeflate`, 11 minutes on 8 cores): all 14054 replays round-trip, no raw
  headers, no unframed tails, no trailing bytes; 2044 fakes skipped; 2 known
  broken archives in spec-2-nomad (truncated; PPMd) listed as unreadable. A
  preflate-mode run would take about 2 hours (preflate costs ~4 s a replay).
- `cargo run --release -- bench testdata` compares the plain file with this
  build's encoding. `scripts/bench-steps.sh` builds each feature set into
  `target/steps-*` and prints the combined per-step table used in the README.
  It takes about 5 minutes on 8 cores.
- Explore new transforms with a throwaway Python script (zstd CLI, `python3 -I`)
  before implementing them in Rust. This is how all the numbers below were
  obtained.

## Releasing

- Bump `version` in Cargo.toml, commit, then push a matching tag:
  `git tag v0.2.0 && git push origin v0.2.0`. `.github/workflows/release.yml`
  first runs the whole CI workflow (`ci.yml`, via `workflow_call`) on the
  tagged commit. Only if every CI job passes does it check that the tag matches
  the version, publish to crates.io and create a GitHub release with
  generated notes. If the version is already
  on crates.io, it skips publishing and still creates the release.
- Publishing uses crates.io trusted publishing, not a stored token. One-time
  setup:
  1. Publish 0.1.0 manually with `cargo publish`, because trusted publishing can
     only be configured for an existing crate.
  2. On crates.io, open the crate's Settings → Trusted Publishing and add
     GitHub with the repository `ZetaTwo/aoe2-replay-compressor`, the workflow
     `release.yml` and the environment `release`.
  3. On GitHub, create the `release` environment (Settings → Environments),
     optionally with required reviewers or a `v*` tag rule.
  4. Push `v0.1.0`. The workflow skips the publish and creates the release.

## Replay format

- The authoritative source is the user's aoe2rec fork in `../aoe2rec`: its
  AGENT.md ("Format") and `crates/aoe2rec/src/lib.rs` (`Operation`), verified on
  14k corpus replays. Upstream aoe2rec `main` is outdated. (Earlier, aoe2rec
  PR #23's `patterns/aoe2record.bt` was the source; three layouts below were
  corrected from the fork on 2026-12-03.)
- The command type is a **u32**, not a u8. Types are 0–6. The end marker
  `CE A4 59 B1 05 DB 7B 43` is a separate 8-byte pseudo-command (type byte `0xFF`
  in our type stream).
- Payloads after the type word:
  - 0 Checksum (aoe2rec: Checkpoint): 356 bytes, 8 lanes (one per lobby slot) of
    11 u32, then `u32 world_time` (absolute). It follows every
    `checksum_interval`-th sync. It used to be read one word off (a leading
    zero u32, then the lanes).
  - 1 Action: `u32 len`, the body (`len` bytes), `u32 world_time`. The body starts
    with the action type byte and the player id.
  - 2 Sync: one u32, `time_increment`.
  - 3 Viewlock: `f32 x`, `f32 y`, `u32 player_id`.
  - 4 Chat: `i32 channel` (-1 in every replay; not the JSON's `channel`),
    `u32 len`, JSON text.
  - 5 is PreGame (seven u32) **only as the replay's first command** (once per
    file, not per chapter). Any later type 5 is `TriggerSync`, 8 bytes
    (`i32 condition`, `i32 trigger`): seen only in single-player campaign
    replays with triggers. Reading every type 5 as 28 bytes misframed those
    replays and stored the rest of the chapter raw. In our type stream,
    TriggerSync is byte 7, so byte 5 keeps meaning PreGame in old files.
  - 6 PostGame: `u32 game_length`, `unknown1`, `unknown2`, `count`; then `count`
    leaderboards of {`u32 id`, `[u8; 2]`, `u32 n`, `n` × (i32, i32, i32)}; then
    `[u32; 4]`.
- Chapter layout: `u32 header_end` (absolute offset), `u32 next_chapter` (absolute,
  0 = last chapter), the raw-deflate header in `[start+8, header_end)`, then the
  commands up to `next_chapter` or the end of the file.
- **Fake replays:** files produced by the user's `../aoe2-replay-packer` are
  padded and end with `DUMMYREC` instead of the end marker. Exclude them from test
  and benchmark data. The fetch script, the bench and the corpus test all check
  the last 8 bytes.
- In the tournament archives, the G1a and G1b files are identical copies. Exclude
  G1b when measuring, to avoid double-counting.

## Design decisions

- **Framing never allocates from untrusted lengths.** binrw's `Vec<u8>` with
  `count` calls `reserve_exact(len)` up front, so a garbage length could request
  4 GB. Framing in `replay.rs` is a small forward-only slice reader (`Forward`),
  not binrw. The typed structs in `commands.rs` are only applied to payload
  slices that are already bounded.
- **No seeking** (adopted from aoe2rec). Parsing only reads forward: no
  `pad_*`, `seek_before`, `restore_position` or peeking. If a parser needs to
  seek, the model of the format is wrong. Enforced: every binrw read and
  write (container, typed commands) goes through `binrw::io::NoSeek`, which
  refuses any seek except to the current position.
  - binrw rewinds after a failed read; `NoSeek` refuses, and binrw then wraps
    the real error. `without_rewinds` (`lib.rs`, ported from aoe2rec) peels
    those layers off in `Error::from_binrw`, so `Truncated`, `BadMagic` and
    unknown-codec errors still come through.
  - binrw also rewinds after each failed variant of an enum with data, so
    such enums (`StoredHeader`) take their tag from the parent
    (`#[br(temp)] header_tag`, `#[br(import(tag))]`, `pre_assert(tag == N)`,
    `#[bw(magic = N)]`). The bytes are the same as before.
- **Never fail on input.** Unknown types, unframeable commands or non-replay files
  become a chapter `tail` or the body's `trailing` bytes, and are stored verbatim.
- **Headers:** `HeaderMode` is `Raw`, `Preflate` (default) or `Redeflate`.
  - In preflate mode, preflate's own verification is turned off.
    `header::inflate` recreates the stream and compares it itself, falling back
    to the raw bytes.
  - In both modes, a header with data after its deflate stream is stored raw.
- **Redeflate mode** (requested by the user as an alternative to preflate):
  - It stores only the plain header (tag 2). Decoding deflates it with flate2
    at level 6, the miniz_oxide backend.
  - It is not byte-exact, so `untranspose` recomputes every chapter's
    `header_end` and `next_chapter` whenever any header is tag 2.
  - Verification uses `content_sha256`, which hashes the chapters with their
    headers inflated, the command kinds and payloads, the tails and the
    trailing bytes. Header deflate bytes and offsets are left out.
  - Because the output depends on the deflate implementation, its golden test
    checks content, not bytes.
  - None of the multi-chapter sample's inflated headers contains a chapter
    offset, so moving the chapters is safe as far as the format goes.
  - The user has not yet confirmed that the game plays back re-deflated
    replays.
- **Decompression bounds:** zstd frames must declare their content size, and
  exactly that much is read. Bodies are capped at 4 GiB for both backends. The
  body can be much larger than the original, because inflated headers are about
  8× their deflate size, so the cap must not be derived from `original_len`.
- **Format version** is 1, released as unstable in 0.x. The README promises
  that 0.2.x reads 0.2.x files (0.2 also reads 0.1 files). The plan is to freeze v1 soon. After that, any
  layout change bumps `FORMAT_VERSION`, and the decoder must keep reading old
  versions.
- **Golden fixtures:** `tests/golden.rs` checks that the committed files in
  `tests/fixtures/` (a synthetic replay with a real deflate header; zstd, xz and
  2-replay series encodings) still decode. Never regenerate them to make a
  failure go away; only regenerate after a format bump (the `#[ignore]`d
  `regenerate_golden_fixtures` test).
- **preflate-rs is pinned (`=0.7.6`)** because its correction data, serialized
  with `bitcode`, is stored in our files and may change between versions. Any
  upgrade (including `bitcode` via `cargo update`) must pass the golden tests.
- **Public API:** `replay`, `commands`, `encode`/`decode`(`_collection`),
  `read_index`, `Options`, `Compression`, `Codec`, `Entry`, `Index`, `Error`.
  `container`, `delta`, `header`, `transpose` and `codec` are private. The
  benchmark and integration tests reach internals through the `#[doc(hidden)]`
  `internals` module, which is not covered by semver. Public enums and parser
  structs that may grow are `#[non_exhaustive]`.

### Container format (version 1)

All integers are little-endian. A blob is a `u32` length followed by the bytes.

- **Uncompressed header:**
  - `A2RC`, `u8` version, `u8` flags, `u8` compression (0 = zstd, 1 = xz),
    `u32` entry count.
  - Flags: bit 0 means the file was written in redeflate mode and every entry
    carries a content hash. Any other bit is rejected. 0.1.1 decoders reject
    any non-zero flags, so they refuse these files.
  - Each entry has a `u16` name length and UTF-8 name (a file name, may be
    empty), a `[u8; 32]` SHA-256 of the original, a `u64` original length, a
    `u64` body length, and, with flag bit 0, a `[u8; 32]` content hash.
- **One compressed stream** follows: the entries' bodies back to back. A single
  replay is just a collection of one. `decode` requires exactly one entry, and
  `decode_collection` returns all of them, each verified separately. The CLI
  rejects duplicate input names and refuses to extract names that are not plain
  file names. All replays go through a single zstd window (128 MiB); beyond
  that, later games no longer see the early ones.
- **Each body:**
  - `u32` chapter count. Each chapter has `u32` header_end, `u32` next_chapter, a
    header (a `u8` tag: 0 = raw blob, 1 = plain blob + preflate corrections
    blob, 2 = plain blob to re-deflate), `u32`
    command count, and a tail blob.
  - The trailing-bytes blob.
  - The type-stream blob.
  - `u8` stream count. Each stream has a `u8` kind, a `u8` transform (0 raw,
    1 columns, 2 action time column) and a data blob.
- **Kind bytes** (type stream and stream kinds): the type word for 0–6, 7 for
  TriggerSync (written back as type 5), `0xFF` for the end marker. Byte 7 is new
  in 0.3; older decoders reject files that contain it ("unknown command
  kind").

### Frames and archives (`src/archive/`)

- **Frame** (`frame.rs`): `A2RF`, `u8` version 1, `u8` flags (1 = has a
  reference, 2 = has a content hash), `[32]` id (SHA-256 of the original),
  `u64` original length, `u32` build (metadata only; 0 = unknown), optional
  `[32]` content hash, optional `[32]` reference id, `u64` body length, `u64`
  zstd data length, then a 4-byte check (truncated SHA-256 of the header so
  far) and one zstd frame (window 2^27, LDM, checksum, content size) of a
  single-entry container body, compressed with `ref_prefix` = the anchor's
  body. The check exists because redeflate decoding cannot verify the id or
  the original length.
- **Anchors** are just frames without a reference, named by their id. The
  user decided (2026-12-06) that anchors must not be tied to game builds: the
  caller chooses them. `is_good_anchor` (one chapter, fully parsed, ends with
  the end marker, header inflates) and `replay_build` (the `u32` at offset 16
  of the inflated first header) are helpers for that choice. On the 14
  testdata replays, one anchor for two builds 9k apart was 3.3% smaller in
  total than one anchor per build.
- **Archive file** (`store.rs`): `A2RA`, `u8` version 1, `u8` flags 0, frames
  back to back, and when sealed an index (`A2RI`, `u32` count, 65-byte
  entries: id, offset, length, original length, build, flags 1 = exact,
  `u32` reference as an index position) plus a 20-byte trailer (`u64` index
  offset, `u64` index length, `A2RE`). `Archive::open` walks the frames,
  truncates a torn last frame and drops the index; readers check each
  frame's id against the index, since the index has no checksum of its own.
  The current anchor is not stored: on open it is the reference of the last
  referenced frame, else the first standalone frame that decodes to a good
  anchor. Each archive is self-contained: anchors never cross archives.
- **examples/s3-store:** a separate crate (own `[workspace]` and lock file,
  outside the package `include`). One object per frame (`frames/<id>`) and a
  pointer to the current anchor (`anchor`), written after the frame: created
  with `PutMode::Create` for the first anchor, overwritten by
  `put --new-anchor`. `smoke-test.sh` runs it against SeaweedFS in a
  container (the `minio/minio` image is no longer published); CI runs it in
  the `s3-example` job.

## Research results

Measured with zstd-19 unless noted, on 15 TCC3 replays (G1b excluded) plus the
multi-chapter sample.

- **Per step** (zstd-19 totals, all 16 files): plain 21.7% → headers
  decompressed 9.0% → + grouped by type 8.6% → + delta 8.0% → redeflate
  instead of preflate 6.8%. For xz -9e: 21.4% → 8.0% → 7.6% → 7.2% → 5.9%.
  `scripts/bench-steps.sh` runs the redeflate column with the default build
  and `--headers redeflate`.
- **Where the bytes are.** A deflated header is about 20% of a raw replay but
  close to 90% of a zstd-compressed replay. Inflated, a header is 3.7–7 MB and
  compresses to 130–230 KB. A replay's command stream compresses to 60–180 KB.
- Plain zlib at levels 1–9 does not reproduce the game's deflate bytes, hence
  preflate.
- **What preflate costs** (16-file sample, zstd-19-long):
  - Preflate's corrections are 0.87 MB for 13.7 MB of deflated headers, and
    they barely compress.
  - Dropping them (redeflate mode) shrinks single files from 5.43 MB to
    4.56 MB (−16%) and the collection from 3.57 MB to 2.78 MB (−22%).
    Corrections do not share data across games, so collections gain more.
  - Decoding CPU rises from 2.0 s to 2.8 s, for the deflate step and the
    content-hash check.
  - Re-deflated headers at level 6 total 12.8 MB, smaller than the game's own.
- **Stream transforms** (sizes summed over the corpus):

  | Stream | Raw | Zigzag delta + byte planes |
  |---|---|---|
  | Viewlock | 931 KB | 713 KB |
  | Checksum | 142 KB | 87 KB |
  | Action, `world_time` as a separate delta column | 351 KB | 290 KB |

  For Sync, byte planes without delta are best; delta makes it worse. Of the
  delta variants, plain subtraction beat XOR.
- **Tried and rejected** (no gain, or not worth the complexity):
  - Field-aware checksum ordering (the same field from all 8 player slots next to
    each other): 87.0 KB vs 86.8 KB.
  - Chat column split: 5.37 KB vs 5.32 KB raw.
  - Splitting actions by action type, with type and length columns: 0.4–3% worse
    with zstd, and no better with xz.
  - Per action type, transposing the common prefix bytes into byte columns:
    −5.7% on the action stream, only about 0.3% of total output. The user chose
    to leave it out.
  - xz settings for 4-byte data (`lc=0,lp=2,pb=2`): +1.7%, because the body is
    mostly unaligned header bytes. The best setting tried, `lc=4,pb=0`, gains
    only 0.6%.
  - Release profile with `lto = "fat"` and `codegen-units = 1`: no measurable
    change. On the 10 MB multi-chapter replay, single-threaded, encoding took
    4.6–5.2 s and decoding about 0.47 s with or without it, because the time is
    spent in preflate and zstd. It only makes the binary smaller (4.6 → 3.7
    MB), so there is no release profile.
  - LEB128 varints instead of u32: for action lengths and `world_time`
    deltas, and in place of byte planes for the viewlock and checksum delta
    columns. Per stream it changes size by −2.4% to +2.6%. Net over the corpus:
    about 16 KB worse with zstd-19, 13 KB better with xz. Byte planes already
    make the zero high bytes nearly free, and varints break the fixed stride
    that zstd matches on.
- **xz -9e** is about 10% smaller than zstd-19 on the re-encoded body, roughly 4×
  slower to encode, and about as fast to decode. zstd stays the default.

### Reference header across game versions

Tested on 47 distinct replays: 2–10 per build, 14 builds from 2024-11 to 2026-11,
4 from each tournament folder in the bucket. Each first-chapter header was
compressed with zstd-19 against a single reference header (`--patch-from`), and
the size compared with zstd-19 alone. Lower is better.

- **Same build:** 21–55% of the standalone size, typically 30–45%.
- **The builds fall into eras** in which a reference stays good (about 30–50%):
  128442–133431 (2024-11 to 2025-02), 141935–147949 (2025-04 to 2025-07),
  155976–162286 (2025-09 to 2026-02), 170934–180059 (2026-03 to 2026-07), and
  188329 (2026-11). The eras presumably match major game patches.
- **Across eras:** 60–90%. A stale reference still saves 10–40%, and the
  further apart the builds, the less it saves.
- It is roughly symmetric: a newer reference helps an older target about as much
  as the other way round.
- **Takeaway:** ship one reference per era and pick the nearest build. A new era
  every 2–4 months means updating the references at about that rate. Older
  files stay decodable as long as old references are kept, so the container
  must record which reference it used. Same-series archives (−20%, see above)
  need no references at all.

Scripts used: `refheader.py` and `refbuild.py`, written during the session and not
kept in the repo. They decompress the first chapter header, dedupe by SHA-256,
read the build (u32 at null-terminator + 9 of the inflated header), and take the
date from the Discord snowflake in the archive name:
`((id >> 22) + 1420070400000) / 1000`.

### Same-series compression (implemented as collections)

Compressing a match's 2–3 re-encoded bodies as one stream, compared with
compressing them one by one: −20% with both zstd-19 and xz (13 games, 5
matches). All 13 games from different matches in one stream: −31%. With the
implemented collections, `bench` on the 14 distinct testdata replays gives
−26.5% (7.9% → 5.8% of the original size). Run `bench` without the G1b
duplicates: identical files inflate the gain (−34% with them).

### Full TCC3 benchmark (`bench --series`)

All 494 zip archives plus the loose files: 1,354 replays in 498 series, 6.45 GB.
326 fakes and 17 duplicates within a series were removed, and 2 rar archives
were skipped (no extractor installed). `scripts/prepare-series.py` prepares the
data. The run took 15.5 minutes on 8 cores and logged no warnings, so every
replay parsed fully and every header inflated losslessly.

| Games per series | Series | Replay files, zstd-19 | One by one | As one collection | Gain |
|---|---|---|---|---|---|
| 2 | 226 | 15.1% | 6.7% | 5.5% | −17.3% |
| 3 | 209 | 14.4% | 6.4% | 5.0% | −22.6% |
| 4 | 35 | 15.6% | 6.9% | 4.9% | −29.2% |
| 5+ | 26 | 15.8% | 6.9% | 4.8% | −31.0% |
| all | 498 | 14.9% | 6.6% | 5.1% | −22.5% |

The plain zstd-19 baseline here is 14.9%, lower than the 21.7% on the 16-file
sample, so compare ratios within the same data set.

The same data with `--headers redeflate` (same 1,354 replays, all verified by
content hash; 22 minutes wall, 2.3 CPU-hours on 8 cores, 1.9 GB peak RSS):

| Games per series | One by one | As one collection | Gain |
|---|---|---|---|
| 2 | 5.9% | 4.7% | −19.6% |
| 3 | 5.7% | 4.2% | −25.6% |
| 4 | 6.1% | 4.1% | −33.2% |
| 5+ | 6.1% | 3.9% | −35.3% |
| all | 5.8% (377 MB) | 4.3% (281 MB) | −25.5% |

Against exact mode: −12% one by one (428 → 377 MB), −15% as series
(331 → 281 MB). That is less than the 16-file sample's −16%/−22%, so use
the tournament numbers when quoting the gain.

### Storage backend: per-replay frames with references (2026-12-03)

Question: can a replay store keep appending and reading single replays at
random, and still get the collection gain? Design tested: every replay is its
own zstd frame (level 19, 128 MiB window), optionally compressed against
earlier replays' bodies as a zstd prefix (`ref_prefix`, like `--patch-from`).
Reading one replay then decodes at most its references plus itself.

Data: the first 1000 replays of the corpus in upload order (Discord snowflake
of the series zip), fakes and byte-identical duplicates removed. These turn
out to be all wwcc: 395 series, mostly builds 128442 (784) and 130746 (213).
Bodies in redeflate mode. Strategies, all causal (only earlier replays):

- **anchor:** the first replay of each game build is stored alone; every later
  replay of that build references it. At most 2 decodes.
- **series first:** reference the series' first game (or, for a first game,
  the build anchor).
- **anchor + series first:** both, concatenated as one prefix.
- **chain:** the previous game of the series, else the build anchor. Chains
  get up to 7 deep.
- **solid:** today's collection, one stream over everything (zstd CLI,
  `-T6`), for comparison; no random access.

| Replays | Original | Independent frames | anchor | series first | anchor + series | chain | solid |
|---|---|---|---|---|---|---|---|
| 10 | 61.8 MB | 4.42% | 3.44% (−22.2%) | 3.44% (−22.2%) | 3.43% (−22.3%) | 3.44% (−22.1%) | 3.13% (−29.1%) |
| 100 | 457 MB | 5.22% | 3.78% (−27.6%) | 3.77% (−27.8%) | 3.77% (−27.9%) | 3.75% (−28.2%) | 3.62% (−30.6%) |
| 1000 | 4.38 GB | 5.33% | 3.79% (−28.8%) | 3.78% (−29.1%) | 3.77% (−29.2%) | 3.77% (−29.2%) | 3.73% (−30.0%) |

Percentages are of the original size; in brackets, the change against
independent frames.

- **Per replay** (redeflate): about 0.17 MB, against 4.4 MB originals here
  (3.6–3.8%). Solid batches of 100: 16.5 MB per 100, ~0.165 MB each.
  Build-anchor frames: 166 MB per 1000, ~0.166 MB each. Independent frames:
  ~0.23 MB. Expect about 3.6–3.8% of each replay's size; on TCC3's 4.8 MB
  average that is ~0.18 MB. Plain zstd-19 on replay files is ~15% (TCC3), so
  about 4× larger. Preflate (exact) mode would add ~12–15%: its corrections
  do not share between replays.
- **Batches vs anchors:** the same size per replay, but a batch must be read
  up to the wanted replay (most of 100 bodies, several hundred MB, on the
  order of a second) and must fill up or be recompressed as it grows.
  Anchor frames read in at most 2 frame decodes and are final on arrival.
  The user found this very promising (2026-12-04); anchors are the
  recommended design.
- One reference per build captures nearly all of the solid stream's gain:
  −28.8% against −30.0% at 1000 replays. Series references add only
  0.1–0.4 points, so the anchor alone is the design to build on.
- The gain grows with N only because more replays share an anchor; once a
  build has its anchor, each new replay costs the same.
- Not tested here: drift within a build over months, or many builds. The
  earlier reference-header study (above) saw references stay good within an
  era and lose much of their value across eras, so a store should start a
  new anchor per build (as here) or per era.
- Cost (single thread, CLI, 20 bodies): 1.2 s per frame alone, 1.4 s with an
  anchor reference (+15%). Decoding with the reference is fast. Transposing a
  body in redeflate mode is milliseconds. Ingesting a replay is about 1.5 s
  of CPU at zstd-19.
- The experiment compressed every replay 5 times (one per strategy) with a
  decompression check each, about 2.5 hours on 6 threads for 1000 replays;
  most of that is the 5× work, not the design. The code was a throwaway
  example (`storage_experiment.rs`, not kept); the data prep took the series
  zips in snowflake order across all corpus folders.

## Future work, by expected value

0. **Storage backend format (the user's next goal).** The user plans a replay
   storage system on top of this crate. Design from the experiment above: one
   zstd frame per replay, compressed against its build's anchor (the first
   replay of that build, stored alone); a content-addressed index (SHA-256 →
   frame offset, length, anchor id) that also dedupes identical uploads.
   Open questions: a new anchor per build or per era; anchor drift over
   months (not measured); deletion (anchors must outlive the frames that
   reference them, so reference counting or re-encoding); whether the frames
   use preflate or redeflate mode; how this maps onto the container format
   (today one compressed stream per file). Implemented in 0.3 as
   `archive` (frames, `.a2ra` files) and `examples/s3-store` (one object per
   replay, the user's preferred layout); the caller picks anchors. Still
   open: when to start a new anchor (drift over months and patches, not
   measured), deletion, and measuring the S3 layout at scale.

Headers are about 85–90% of the output even in redeflate mode, so ideas that
leave them alone can gain only a few percent. Suggested order: the quick
measurements in 2 and 4 first, then the real effort on 1.

1. **Parsing the header** (map tiles, player and object data) for column-wise
   encoding, e.g. terrain and elevation as planes. The user's preferred
   long-term path. Largest expected gain, most work.
2. **Diffing chapter headers within a replay.** Each chapter of a multi-chapter
   replay holds a new copy of the save state, mostly unchanged from the last
   chapter. zstd's long window may already catch most of this. To measure,
   compress chapter N against chapter N−1 with `zstd --patch-from` on the
   9-chapter sample and compare with the current output.
3. **A reference header per game version** (see the research above:
   30–50% of the standalone size within an era). The user preferred header
   parsing over shipping reference blobs. A trained `zstd --train` dictionary
   is an untested variant, likely weaker than a whole reference header.
4. **Separate streams for headers and commands**, each with its own
   compressor (e.g. xz for headers, zstd for commands). Untested. Needs a
   small format change.
5. **Float-domain delta for viewlock x/y.** Integer subtraction and XOR on the
   bits were tried; subtracting as floats was not. Viewlock is only about
   0.7 MB raw on the corpus, so the gain is under 1% of total output.
6. **Context-mixing compressors** (zpaq, cmix/paq8) as a ceiling for how far
   zstd and xz are from the practical limit. A benchmark only, not something
   to ship: 10–100× slower.
7. **Parsing action bodies** per action type. The user explicitly kept action
   bodies opaque so far. The per-type prefix-column experiment gained only
   0.3% of total output.
