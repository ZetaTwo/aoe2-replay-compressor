# aoe2-replay-compressor

Losslessly re-encodes Age of Empires II: Definitive Edition replay files
(`.aoe2record`) so they compress much better. Decoding gives back the original
file byte for byte, verified with a SHA-256 checksum.

Replays shrink to about **8%** of their original size, against about 22% when
compressed directly with zstd.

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

## Command-line tool

```sh
cargo install --path .

aoe2-replay-compressor encode game.aoe2record            # writes game.aoe2record.a2rc
aoe2-replay-compressor encode -c xz game.aoe2record      # smaller, slower
aoe2-replay-compressor decode game.aoe2record.a2rc       # writes game.aoe2record
aoe2-replay-compressor encode g1.aoe2record g2.aoe2record g3.aoe2record -o series.a2rc
aoe2-replay-compressor decode series.a2rc                # writes series/g1.aoe2record, ...
aoe2-replay-compressor inspect game.aoe2record           # chapters and command counts
aoe2-replay-compressor bench replays/                    # compare compression methods
```

Run `aoe2-replay-compressor <command> --help` to see all options, including the
compression level. Add `-v` for log output.

## Library

```rust
use aoe2_replay_compressor::{
    decode, decode_collection, encode, encode_collection, Compression, Options,
};

let original = std::fs::read("game.aoe2record")?;

let packed = encode(&original, Options::default())?;
let packed_xz = encode(
    &original,
    Options { compression: Compression::Xz { level: 9 }, ..Options::default() },
)?;

assert_eq!(decode(&packed)?, original);

// Several replays in one file; each is verified separately on decode.
let series = encode_collection(&[("g1.aoe2record", &g1), ("g2.aoe2record", &g2)], Options::default())?;
for entry in decode_collection(&series)? {
    println!("{}: {} bytes", entry.name, entry.data.len());
}
```

The replay parser is public too:

```rust
use aoe2_replay_compressor::{commands::ParsedCommand, replay};

let replay = replay::parse(&original);
for command in replay.chapters.iter().flat_map(|c| &c.commands) {
    if let ParsedCommand::Viewlock(v) = command.parse()? {
        println!("camera at {}, {}", v.x, v.y);
    }
}
```

Grouping and delta encoding are Cargo features, `transpose` and `delta`, both on
by default. Turning them off only changes what `encode` produces: every build can
decode every file.

## Benchmark

These numbers come from 16 tournament replays, 67.9 MB in total. Each column
adds one encoding step and shows the total compressed size, with its share of the
original size.

| Compressor | Original file | Headers decompressed | + grouped by type | + delta encoded |
|---|---|---|---|---|
| zstd-19 | 14.7 MB (21.7%) | 6.1 MB (9.0%) | 5.8 MB (8.6%) | 5.5 MB (8.0%) |
| xz -9e | 14.5 MB (21.4%) | 5.4 MB (8.0%) | 5.2 MB (7.6%) | 4.9 MB (7.2%) |

Encoding takes about 4 seconds per replay, most of it spent on the headers.
Decoding takes about 0.2 seconds.

Games that are compressed together share data, especially their headers. A
three-game series in one file is about 20% smaller than three separate files,
and 14 games from different matches together are 27% smaller. That brings the
zstd-19 result from 7.9% to 5.8% of the original size.

To reproduce, fetch the test replays (this needs access to the replay bucket)
and run the benchmark. The script builds the tool once per step:

```sh
scripts/fetch-testdata.sh
scripts/bench-steps.sh
```

## Acknowledgements

The replay format is based on [aoe2rec](https://github.com/aoe2ct/aoe2rec).

## License

Copyright 2026 Carl Svensson

Licensed under the [Apache License, Version 2.0](LICENSE).

[preflate-rs]: https://crates.io/crates/preflate-rs
