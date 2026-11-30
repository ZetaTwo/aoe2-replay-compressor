# aoe2-replay-compressor

Losslessly re-encodes Age of Empires II: Definitive Edition replay files
(`.aoe2record`) so they compress much better. Decoding gives back the original
file byte for byte, verified with a SHA-256 checksum.

Across a whole tournament, replays shrink to **6.6%** of their original size, or
**5.1%** when each series is compressed together into one file. Compressing the
replay files directly with zstd gives 14.9%.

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
decompressed) instead of the hash of the original file. On the 16-replay
sample, files are 16% smaller one by one and 22% smaller as one collection.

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
aoe2-replay-compressor bench replays/                    # compare compression methods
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

## File format stability

The `.a2rc` format is not stable yet. During 0.x, files may need the same minor
version of this crate to decode (0.1.x for files written by 0.1.x). Keep the
original replays if you need long-term storage. The aim is to freeze format
version 1 soon. After that, new releases will always decode files written by
older ones.

## Benchmark

### A whole tournament

These results cover all of TCC3: 1,354 replays in 498 series, 6.45 GB in total.
Fake replays and duplicate copies are excluded. Sizes are shares of the original
size, and every replay was verified to decode byte for byte.

| Games per series | Series | Replays | zstd-19 on the replay files | Encoded one by one | Encoded as a series | Series vs one by one |
|---|---|---|---|---|---|---|
| 2 | 226 | 452 | 15.1% | 6.7% | 5.5% | −17.3% |
| 3 | 209 | 627 | 14.4% | 6.4% | 5.0% | −22.6% |
| 4 | 35 | 140 | 15.6% | 6.9% | 4.9% | −29.2% |
| 5 or more | 26 | 133 | 15.8% | 6.9% | 4.8% | −31.0% |
| **All** (including 2 single games) | 498 | 1,354 | **14.9%** (961 MB) | **6.6%** (428 MB) | **5.1%** (331 MB) | **−22.5%** |

Games in a series share most of their header data, so the longer the series,
the more compressing it as one file helps. Encoding takes about 4 seconds of CPU
time per replay, most of it spent on the headers. Decoding takes about 0.2
seconds.

### Gain per step

On a smaller sample of 16 replays (67.9 MB), each column adds one encoding step:

| Compressor | Replay files | Headers decompressed | + grouped by type | + delta encoded |
|---|---|---|---|---|
| zstd-19 | 21.7% | 9.0% | 8.6% | 8.0% |
| xz -9e | 21.4% | 8.0% | 7.6% | 7.2% |

### Reproducing

Both benchmarks need access to the replay bucket.

```sh
# A whole tournament, single files and series
gsutil -m cp "gs://aoe2-tournament-replays/tcc3/*" raw/
python3 -I scripts/prepare-series.py raw/ series/
cargo run --release -- bench --series series/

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
