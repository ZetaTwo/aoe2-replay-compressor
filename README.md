# aoe2-replay-compressor

[![CI](https://github.com/ZetaTwo/aoe2-replay-compressor/actions/workflows/ci.yml/badge.svg)](https://github.com/ZetaTwo/aoe2-replay-compressor/actions/workflows/ci.yml)

Losslessly re-encodes Age of Empires II: Definitive Edition replay files
(`.aoe2record`) so they compress much better. Decoding gives back the original
file byte for byte, verified with a SHA-256 checksum.

Across a whole tournament, replays shrink to **6.6%** of their original size, or
**5.1%** when each series is compressed together into one file. Compressing the
replay files directly with zstd gives 14.9%. If decoded replays only need the
same content rather than the same bytes (see below), the figures drop to
**5.8%** and **4.3%**.

## How it works

A replay is a series of chapters, each with a compressed header followed by a
stream of game commands. The encoder:

1. decompresses the headers with [preflate-rs], which can recreate the original
   compressed bytes exactly. The game's own compression keeps zstd from shrinking
   the headers, so this step gives most of the savings;
2. groups the commands by type, so similar data sits together;
3. delta-encodes the command fields that change slowly, such as camera position;
4. compresses the result with zstd (the default) or xz.

Anything it does not recognise is stored unchanged, so any input round-trips.

### Same content instead of same bytes

If you only need replays that hold the same game, not the identical file, the
redeflate header mode skips preflate. It stores only the decompressed headers.
When decoding, it compresses them again with ordinary deflate, which produces
different bytes for the same header content. The chapter offsets are adjusted
to match. Decoding checks a SHA-256 of the replay's content (headers
decompressed) instead of the hash of the original file. Across a whole
tournament, files come out 12% smaller one by one and 15% smaller when each
series is compressed together.

## Command-line tool

```sh
cargo install --path .

aoe2-replay-compressor encode game.aoe2record            # writes game.aoe2record.a2rc
aoe2-replay-compressor encode -c xz game.aoe2record      # smaller, slower
aoe2-replay-compressor encode --headers redeflate game.aoe2record  # same content, not same bytes
aoe2-replay-compressor decode game.aoe2record.a2rc       # writes game.aoe2record
aoe2-replay-compressor encode g1.aoe2record g2.aoe2record g3.aoe2record -o series.a2rc
aoe2-replay-compressor decode series.a2rc                # writes series/g1.aoe2record, ...
aoe2-replay-compressor inspect game.aoe2record           # chapters and command counts
aoe2-replay-compressor roundtrip replays/ series.zip     # check that replays round-trip
aoe2-replay-compressor bench replays/                    # compare compression methods

# An archive: many replays, each readable on its own (see "Storing many replays")
aoe2-replay-compressor archive add 2026-12-06.a2ra replays/ --seal  # prints each replay's id
aoe2-replay-compressor archive add --new-anchor 2026-12-06.a2ra new-patch/   # first replay is the new anchor
aoe2-replay-compressor archive list 2026-12-06.a2ra
aoe2-replay-compressor archive get 2026-12-06.a2ra 7e8358 -o game.aoe2record
```

Run `aoe2-replay-compressor <command> --help` to see all options, including the
compression level. Add `-v` for log output.

## Library

```rust,no_run
use aoe2_replay_compressor::{
    Compression, Options, decode, decode_collection, encode, encode_collection,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let original = std::fs::read("game.aoe2record")?;

    let packed = encode(&original, Options::default())?;
    let packed_xz = encode(&original, Options::new(Compression::Xz { level: 9 }))?;
    assert_eq!(decode(&packed)?, original);
    assert_eq!(decode(&packed_xz)?, original);

    // Several replays in one file; each is verified separately on decode.
    let g1 = std::fs::read("g1.aoe2record")?;
    let g2 = std::fs::read("g2.aoe2record")?;
    let series = encode_collection(
        &[("g1.aoe2record", &g1), ("g2.aoe2record", &g2)],
        Options::default(),
    )?;
    for entry in decode_collection(&series)? {
        println!("{}: {} bytes", entry.name, entry.data.len());
    }
    Ok(())
}
```

For the redeflate mode, use `Options::default().with_headers(HeaderMode::Redeflate)`.
`content_sha256` computes the content hash that decoding checks, so you can
compare a decoded replay with its original.

The replay parser is public too:

```rust,no_run
use aoe2_replay_compressor::{commands::ParsedCommand, replay};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let data = std::fs::read("game.aoe2record")?;
    let replay = replay::parse(&data);
    for command in replay.chapters.iter().flat_map(|c| &c.commands) {
        if let ParsedCommand::Viewlock(v) = command.parse()? {
            println!("camera at {}, {}", v.x, v.y);
        }
    }
    Ok(())
}
```

Grouping and delta encoding are Cargo features, `transpose` and `delta`, both on
by default. Turning them off only changes what `encode` produces: every build can
decode every file. The command-line tool is behind the `cli` feature, also on by
default; use `default-features = false, features = ["delta"]` to depend on the
library alone.

## Storing many replays

Replays share most of their data. Compressing them together saves about 30%
over compressing each alone, but a collection (`encode_collection`) must be
decoded from the start and cannot grow. The `archive` module keeps the gain
with random access and appending: each replay is its own *frame*, compressed
against an *anchor*, another frame stored alone, which the frame names by its
id. Reading a replay takes at most two frame decodes. On 1000 corpus replays
this costs about 0.17 MB per replay, 3.8% of the original. Frames use the
redeflate mode by default.

Which anchor a replay uses is up to you; one similar replay is enough, and
one per game era is plenty. A frame's id is the SHA-256 of its original
replay, so frames can be stored under their ids:

```rust,no_run
use aoe2_replay_compressor::archive::{
    ArchiveOptions, decode_anchor, decode_frame, encode_frame, read_frame_info,
};

fn main() -> Result<(), Box<dyn std::error::Error>> {
    let options = ArchiveOptions::default();
    let first = encode_frame(&std::fs::read("g1.aoe2record")?, &options, None)?;
    let anchor = first.anchor().expect("stored alone, so usable as an anchor");
    let second = encode_frame(&std::fs::read("g2.aoe2record")?, &options, Some(&anchor))?;
    // Store first.bytes() and second.bytes() under first.info().id, second.info().id.

    // Reading: the frame header names the anchor it needs.
    let info = read_frame_info(second.bytes())?;
    assert_eq!(info.reference, Some(first.info().id));
    let anchor = decode_anchor(first.bytes())?;
    let replay = decode_frame(second.bytes(), Some(&anchor))?;
    println!("{} bytes", replay.len());
    Ok(())
}
```

`is_good_anchor` rejects replays that make poor anchors (several chapters,
unparsed data), and `replay_build` reads the game build, for choosing anchors
by game version. [`examples/s3-store`](examples/s3-store) stores one object per
replay in S3-compatible storage this way, with a pointer to the current anchor.

`archive::Archive` writes frames to an append-only file (`.a2ra`) that dedupes
replays and keeps a current anchor: the first good replay, until you start a
new one with `append_anchor`. It is meant for a bounded set, such as a day's
replays, and survives a crash mid-append. `Archive::finish` seals it with an
index; `ArchiveReader` reads it from a file or any `ReadAt` source, and
`read_trailer` and `read_index` locate frames for ranged reads.

## File format stability

The `.a2rc`, frame and `.a2ra` formats are not stable yet. During 0.x, files may need the same minor
version of this crate to decode (0.2.x for files written by 0.2.x). Keep the
original replays if you need long-term storage. The aim is to freeze format
version 1 soon. After that, new releases will always decode files written by
older ones.

## Benchmark

### A whole tournament

These results cover all of TCC3: 1,354 replays in 498 series, 6.45 GB in total.
Fake replays and duplicate copies are excluded. Sizes are shares of the original
size. Every replay was verified to decode byte for byte (exact mode) or to the
same content (redeflate mode).

| Games per series | Series | Replays | zstd-19 on the replay files | One by one | As a series | One by one, redeflate | As a series, redeflate |
|---|---|---|---|---|---|---|---|
| 2 | 226 | 452 | 15.1% | 6.7% | 5.5% | 5.9% | 4.7% |
| 3 | 209 | 627 | 14.4% | 6.4% | 5.0% | 5.7% | 4.2% |
| 4 | 35 | 140 | 15.6% | 6.9% | 4.9% | 6.1% | 4.1% |
| 5 or more | 26 | 133 | 15.8% | 6.9% | 4.8% | 6.1% | 3.9% |
| **All** (including 2 single games) | 498 | 1,354 | **14.9%** (961 MB) | **6.6%** (428 MB) | **5.1%** (331 MB) | **5.8%** (377 MB) | **4.3%** (281 MB) |

Games in a series share most of their header data, so the longer the series,
the more compressing it as one file helps: 22.5% smaller than one by one in
exact mode, 25.5% with redeflate. Encoding takes about 4 seconds of CPU time
per replay, most of it spent on the headers. Decoding takes about 0.2 seconds,
a little more with redeflate.

### Gain per step

On a smaller sample of 16 replays (67.9 MB), each column adds one encoding step.
The last column swaps exact header recompression for redeflate:

| Compressor | Replay files | Headers decompressed | + grouped by type | + delta encoded | Redeflate |
|---|---|---|---|---|---|
| zstd-19 | 21.7% | 9.0% | 8.6% | 8.0% | 6.8% |
| xz -9e | 21.4% | 8.0% | 7.6% | 7.2% | 5.9% |

### Reproducing

Both benchmarks need access to the replay bucket.

```sh
# A whole tournament, single files and series
gsutil -m cp "gs://aoe2-tournament-replays/tcc3/*" raw/
python3 -I scripts/prepare-series.py raw/ series/
cargo run --release -- bench --series series/
cargo run --release -- bench --series --headers redeflate series/

# Gain per step on a small sample (builds the tool once per step)
scripts/fetch-testdata.sh
scripts/bench-steps.sh
```

## Acknowledgements

The replay format is based on [aoe2rec](https://github.com/aoe2ct/aoe2rec).

## License

Copyright 2026 Carl Svensson

Licensed under the [Apache License, Version 2.0](https://www.apache.org/licenses/LICENSE-2.0); see `LICENSE`.

[preflate-rs]: https://crates.io/crates/preflate-rs
