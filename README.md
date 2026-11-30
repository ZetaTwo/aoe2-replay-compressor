# aoe2-replay-compressor

Lossless re-encoding of Age of Empires II: Definitive Edition replay files
(`.aoe2record`) so that they compress better. Decoding gives back the original file
byte for byte, and the result is checked against a SHA-256 of the original.

On a corpus of 16 tournament replays (67.9 MB), the default settings shrink files
to **8.0%** of their original size, against 21.7% for the plain file with zstd-19.
With xz the figure is **7.2%**.

## How it works

A replay is a list of chapters. Each chapter is a raw-deflate compressed header
followed by a stream of commands. A command is a 4-byte type and a payload whose
layout depends on the type: checksum, action, sync, viewlock, chat, pre-game or
post-game. A replay ends with an 8-byte end marker. Encoding has four stages:

1. **Transposition.** The command stream is split into a *type stream* with one
   byte per command, plus one *payload stream* per command type. Commands of the
   same type end up next to each other. To decode, the type stream is read in
   order and each payload is taken from the front of its type's stream.
2. **Header inflation.** General-purpose compressors cannot shrink the
   deflate-compressed chapter headers further. [preflate-rs] splits each header
   into its inflated plain text and a small corrections blob, from which the exact
   original deflate bytes can be rebuilt. A header that cannot be rebuilt bit for
   bit is stored as-is.
3. **Stream transforms.** Payload streams with fixed-size records (viewlock,
   checksum, sync) are split into 4-byte columns, delta-encoded with zigzag (except
   sync), and written as byte planes. In the action stream, the `world_time` field
   moves into its own delta-encoded column. Each stream records which transform it
   used.
4. **Compression.** The resulting container body is compressed with zstd (the
   default) or xz.

Anything the parser does not recognise, such as unknown command types or files
that are not replays, is stored verbatim. Any input therefore round-trips, just
with less gain.

## Command-line tool

```sh
cargo install --path .

aoe2-replay-compressor encode game.aoe2record            # writes game.aoe2record.a2rc
aoe2-replay-compressor encode -c xz game.aoe2record      # smaller, slower
aoe2-replay-compressor decode game.aoe2record.a2rc       # writes game.aoe2record
aoe2-replay-compressor inspect game.aoe2record           # chapters and per-type command counts
aoe2-replay-compressor bench testdata/                   # compression comparison
```

| Command | Options |
|---|---|
| `encode <input>` | `-o/--output` (default `<input>.a2rc`), `-c/--compressor zstd\|xz`, `-l/--level` (zstd 1–22, default 19; xz 0–9, default 9), `--no-long` (disable zstd long-distance matching), `--no-inflate` (skip header inflation), `--no-delta` (skip stream transforms), `-f/--force` |
| `decode <input>` | `-o/--output` (default: input without `.a2rc`), `-f/--force` |
| `inspect <file>` | Shows chapters and per-type command counts and sizes for a replay, or the header fields of an encoded file |
| `bench <paths…>` | Compares compressors on plain and re-encoded data, for the given files or directories of `.aoe2record` files |

Logging goes to stderr. Use `-v`, `-vv` or `-vvv` for more detail, or set
`RUST_LOG`.

## Library

```rust
use aoe2_replay_compressor::{decode, encode, Compression, Options};

let original = std::fs::read("game.aoe2record")?;

// Default: zstd-19 with long-distance matching, headers inflated, streams transformed.
let packed = encode(&original, Options::default())?;
let packed_xz = encode(
    &original,
    Options { compression: Compression::Xz { level: 9 }, ..Options::default() },
)?;

// Verifies the length and SHA-256 against the original.
assert_eq!(decode(&packed)?, original);
```

The parser is public as well:

```rust
use aoe2_replay_compressor::commands::ParsedCommand;
use aoe2_replay_compressor::replay;

let replay = replay::parse(&original); // never fails; unknown data is kept raw
for chapter in &replay.chapters {
    for command in &chapter.commands {
        if let ParsedCommand::Viewlock(v) = command.parse()? {
            println!("camera at {}, {}", v.x, v.y);
        }
    }
}
```

| Module | Contents |
|---|---|
| `replay` | Splits a file into chapters and framed commands (`Replay`, `Chapter`, `Command`, `CommandKind`) |
| `commands` | Typed binrw structs for every payload (`Checksum`, `Action`, `Sync`, `Viewlock`, `Chat`, `PreGame`, `PostGame`). Action bodies stay as raw bytes. All of them write back byte for byte. |
| `transpose` | Converts between a parsed replay and the container body |
| `header` | Header inflation and restoration with preflate |
| `delta` | Reversible stream transforms |
| `codec` | zstd and xz backends |
| `container` | The on-disk format |

The command layouts follow [aoe2rec PR #23](https://github.com/aoe2ct/aoe2rec/pull/23).

## File format (version 1)

All integers are little-endian. A *blob* is a `u32` length followed by that many
bytes.

**Uncompressed header (47 bytes):**

| Field | Type | Meaning |
|---|---|---|
| magic | 4 bytes | `A2RC` |
| version | u8 | Format version, currently 1 |
| flags | u8 | Must be 0 |
| compression | u8 | 0 = zstd, 1 = xz |
| sha256 | 32 bytes | SHA-256 of the original file |
| original_len | u64 | Length of the original file |

**Compressed body**, in order:

1. `u32` chapter count, then for each chapter:
   - `u32` header_end and `u32` next_chapter: the original offsets, stored verbatim
   - the header: a `u8` tag, then either `0` and a blob of raw deflate, or `1` and
     two blobs (plain text and preflate corrections)
   - `u32` number of commands the chapter takes from the type stream
   - a blob of tail bytes that could not be parsed
2. A blob of trailing bytes after the last chapter.
3. A blob holding the type stream: one byte per command, where 0–6 is the command
   type and `0xFF` is the end marker.
4. `u8` stream count, then for each stream: `u8` command type, `u8` transform
   (0 = raw, 1 = columns, 2 = action time column), and a blob of data.

zstd bodies must declare their content size, and bodies over 4 GiB are rejected
as a guard against decompression bombs.

## Benchmark

These are results on 16 replays: 15 one-chapter games from TCC3, plus aoe2rec's
9-chapter sample (67,897,038 bytes in total). Four pairs of files are identical
copies (the G1a and G1b entries in the archives). Every round trip was verified.

Each column feeds the compressor a different input:

- **plain**: the original file
- **transposed**: the container body with only transposition
- **+preflate**: transposition and header inflation
- **+delta**: everything, the default

Sizes are in bytes, with the percentage of the original size. Time is CPU time
for the compressor only, summed over all files.

| Compressor | plain | transposed | +preflate | +delta | Gain vs plain |
|---|---|---|---|---|---|
| zstd-3 | 15,807,644 (23.3%) | 15,308,053 (22.5%) | 9,221,235 (13.6%) | 8,885,953 (13.1%) | 43.8% |
| zstd-19 | 14,746,163 (21.7%) | 14,469,134 (21.3%) | 5,809,159 (8.6%) | 5,463,649 (8.0%) | 62.9% |
| zstd-22, long window | 14,718,224 (21.7%) | 14,457,690 (21.3%) | 5,731,023 (8.4%) | 5,368,746 (7.9%) | 63.5% |
| xz -9e | 14,537,684 (21.4%) | 14,284,596 (21.0%) | 5,166,220 (7.6%) | 4,888,132 (7.2%) | 66.4% |

`encode` with the defaults produces 5,433,160 bytes in total (8.0% of the
original). Encoding all 16 files took 59 s of CPU time, most of it in preflate's
analysis of the headers, and decoding took 3 s.

Single files shrink by 52–61% compared with plain zstd-19. The multi-chapter file
shrinks by 79%, because its nine headers are nearly identical once inflated.

What the results show:

- **Headers dominate.** In the original file, a chapter header is deflate data
  that zstd cannot shrink: it is roughly 20% of the file but close to 90% of the
  compressed output. Inflating the headers is the largest gain by far.
- **Transposition and stream transforms** help the command data: about 2% of
  total output for transposition, and another 6% for the transforms.
- **xz -9e** is about 10% smaller than zstd-19 on re-encoded data. It is several
  times slower to compress and about as fast to decode.

Things that were tried and gave no gain:

- Parsing the fixed-size commands field by field: the 4-byte columns already
  match their fields.
- Splitting actions by type: up to 3% larger with zstd, and no better with xz.
- Transposing the common prefix bytes of each action type into columns: 5.7%
  smaller action stream, but only about 0.3% of total output.

To reproduce:

```sh
scripts/fetch-testdata.sh 5     # needs gsutil access to the replay bucket
cargo run --release -- bench testdata
```

The script downloads replays into `testdata/` and skips padded fake replays,
which do not end with the replay end marker. `cargo test` round-trips every
replay found in `testdata/`.

## Possible future work

- **A reference dictionary for headers.** Inflated headers from *different*
  games share a lot of content. In a quick test, compressing one game's header
  with another game's header as a zstd reference halved its size
  (201 KB → 102 KB). Shipping a reference header per game version could cut
  total output by roughly a third.
- **Parsing the header** into its structures (map tiles, player data) for
  column-wise encoding.
- **Parsing action bodies** per action type.

## License

Copyright 2026 Carl Svensson

Licensed under the [Apache License, Version 2.0](LICENSE).

[preflate-rs]: https://crates.io/crates/preflate-rs
