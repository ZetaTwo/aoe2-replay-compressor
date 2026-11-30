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
aoe2-replay-compressor inspect game.aoe2record           # chapters and command counts
aoe2-replay-compressor bench replays/                    # compare compression methods
```

Run `aoe2-replay-compressor <command> --help` to see all options, including the
compression level. Add `-v` for log output.

## Library

```rust
use aoe2_replay_compressor::{decode, encode, Compression, Options};

let original = std::fs::read("game.aoe2record")?;

let packed = encode(&original, Options::default())?;
let packed_xz = encode(
    &original,
    Options { compression: Compression::Xz { level: 9 }, ..Options::default() },
)?;

assert_eq!(decode(&packed)?, original);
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

## Benchmark

These numbers come from 16 tournament replays, 67.9 MB in total. Each column
shows the total compressed size and its share of the original size.

| Compressor | Original file | Re-encoded | Smaller by |
|---|---|---|---|
| zstd-19 | 14.7 MB (21.7%) | 5.5 MB (8.0%) | 63% |
| xz -9e | 14.5 MB (21.4%) | 4.9 MB (7.2%) | 66% |

Encoding takes about 4 seconds per replay, most of it spent on the headers.
Decoding takes about 0.2 seconds.

To reproduce, fetch the test replays (this needs access to the replay bucket)
and run the benchmark:

```sh
scripts/fetch-testdata.sh
cargo run --release -- bench testdata
```

## Acknowledgements

The replay format is based on [aoe2rec](https://github.com/aoe2ct/aoe2rec).

## License

Copyright 2026 Carl Svensson

Licensed under the [Apache License, Version 2.0](LICENSE).

[preflate-rs]: https://crates.io/crates/preflate-rs
