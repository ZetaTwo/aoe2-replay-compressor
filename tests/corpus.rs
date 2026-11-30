//! Round-trips every real replay under `testdata/` (see `scripts/fetch-testdata.sh`).

use std::path::Path;

use aoe2_replay_compressor::container::StoredHeader;
use aoe2_replay_compressor::replay::{self, END_MARKER};
use aoe2_replay_compressor::transpose::transpose;
use aoe2_replay_compressor::{Compression, Options, decode, encode};

#[test]
fn corpus_round_trips_losslessly() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let Ok(entries) = std::fs::read_dir(&dir) else {
        eprintln!("no testdata/ directory; skipping");
        return;
    };
    let mut checked = 0;
    for entry in entries {
        let path = entry.unwrap().path();
        if path.extension().is_none_or(|e| e != "aoe2record") {
            continue;
        }
        let data = std::fs::read(&path).unwrap();
        if !data.ends_with(&END_MARKER) {
            eprintln!("skipping fake replay {}", path.display());
            continue;
        }

        let parsed = replay::parse(&data);
        assert!(
            !parsed.chapters.is_empty(),
            "{}: no chapters",
            path.display()
        );
        assert!(
            parsed.trailing.is_empty(),
            "{}: trailing bytes",
            path.display()
        );
        for chapter in &parsed.chapters {
            assert!(
                chapter.tail.is_empty(),
                "{}: unframed chapter tail",
                path.display()
            );
        }

        for command in parsed.chapters.iter().flat_map(|c| &c.commands) {
            let typed = command
                .parse()
                .unwrap_or_else(|e| panic!("{}: {:?}: {e}", path.display(), command.kind));
            assert_eq!(
                typed.to_payload().unwrap(),
                command.payload,
                "{}",
                path.display()
            );
        }

        let body = transpose(&parsed, &Options::default());
        for chapter in &body.chapters {
            assert!(
                matches!(chapter.header, StoredHeader::Inflated { .. }),
                "{}: header not inflated",
                path.display()
            );
        }

        assert!(
            !cfg!(feature = "delta")
                || body
                    .streams
                    .iter()
                    .all(|s| s.transform != 0 || !matches!(s.kind, 0..=3)),
            "{}: a delta-capable stream was stored raw",
            path.display()
        );

        let options = Options {
            compression: Compression::Zstd {
                level: 3,
                long_window: false,
            },
            ..Options::default()
        };
        let encoded = encode(&data, options).unwrap();
        assert_eq!(decode(&encoded).unwrap(), data, "{}", path.display());
        checked += 1;
    }
    eprintln!("round-tripped {checked} replays");
}
