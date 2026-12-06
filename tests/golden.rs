//! Guards the file format: encoded fixtures committed in `tests/fixtures/`
//! must keep decoding to the original bytes.
//!
//! A failure here means a change (in this crate or a dependency such as
//! preflate-rs) broke decoding of existing files. Fix the regression, or bump
//! the format version and keep the old decoder. Only regenerate the fixtures
//! after such a bump:
//! `cargo test --test golden -- --ignored regenerate_golden_fixtures`.

use std::io::Write;
use std::path::PathBuf;

use aoe2_replay_compressor::archive::{Archive, ArchiveOptions, ArchiveReader, FrameId};
use aoe2_replay_compressor::internals::{StoredHeader, transpose};
use aoe2_replay_compressor::replay::{self, END_MARKER};
use aoe2_replay_compressor::{
    Compression, Entry, HeaderMode, Options, content_sha256, decode, decode_collection, encode,
    encode_collection,
};

fn fixture(name: &str) -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn read(name: &str) -> Vec<u8> {
    std::fs::read(fixture(name)).unwrap_or_else(|e| panic!("reading fixture {name}: {e}"))
}

fn le(words: &[u32]) -> Vec<u8> {
    words.iter().flat_map(|w| w.to_le_bytes()).collect()
}

fn op(ty: u32, payload: &[u8]) -> Vec<u8> {
    [ty.to_le_bytes().as_slice(), payload].concat()
}

/// A small synthetic replay with a real raw-deflate header and every command kind.
fn synthetic_replay(seed: u32) -> Vec<u8> {
    // Header plain text: a version string and repetitive player-like records.
    let mut plain = b"VER 9.4\0".to_vec();
    for i in 0..400u32 {
        plain.extend_from_slice(&le(&[i % 8, 1000 + i * seed, 0x3f80_0000, i / 3]));
        plain.extend_from_slice(format!("player{}-civ{}\0", i % 8, (i * 7) % 45).as_bytes());
    }
    let mut encoder = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(6));
    encoder.write_all(&plain).unwrap();
    let zheader = encoder.finish().unwrap();

    let mut commands = op(5, &[1; 28]);
    let mut world_time = 0;
    for i in 0..300u32 {
        world_time += 33 + i % 5;
        commands.extend(op(2, &le(&[33 + i % 5])));
        let x = (40.0 + (i / 10) as f32 * 0.5).to_bits();
        let y = (60.0 - (i / 20) as f32 * 0.25).to_bits();
        commands.extend(op(3, &le(&[x, y, 1])));
        if i % 25 == 0 {
            let body = [3, 1, 0, (i % 256) as u8, seed as u8];
            let mut payload = le(&[body.len() as u32]);
            payload.extend_from_slice(&body);
            payload.extend(le(&[world_time]));
            commands.extend(op(1, &payload));
        }
        if i % 100 == 0 {
            let checksum: Vec<u8> = (0..356u32).map(|b| (b * (i + seed) % 251) as u8).collect();
            commands.extend(op(0, &checksum));
        }
    }
    let text = br#"{"player":1,"channel":0,"message":"gg"}"#;
    let mut chat = le(&[0xFFFF_FFFF, text.len() as u32]);
    chat.extend_from_slice(text);
    commands.extend(op(4, &chat));
    let mut postgame = le(&[world_time, 4, 1, 1, 3]);
    postgame.extend_from_slice(&[1, 0]);
    postgame.extend(le(&[2, 0, 1500, 7, 1, 1400, 9, 38, 2, 2, 1]));
    commands.extend(op(6, &postgame));
    commands.extend_from_slice(&END_MARKER);

    let header_end = 8 + zheader.len() as u32;
    [le(&[header_end, 0]), zheader, commands].concat()
}

const SERIES: [&str; 2] = ["g1.aoe2record", "g2.aoe2record"];

#[test]
#[ignore = "rewrites the committed fixtures; only run after a format version bump"]
fn regenerate_golden_fixtures() {
    let g1 = synthetic_replay(1);
    let g2 = synthetic_replay(2);
    std::fs::create_dir_all(fixture("")).unwrap();
    let write = |name: &str, data: &[u8]| std::fs::write(fixture(name), data).unwrap();
    write("g1.aoe2record", &g1);
    write("g2.aoe2record", &g2);
    write("g1-zstd.a2rc", &encode(&g1, Options::default()).unwrap());
    write(
        "g1-xz.a2rc",
        &encode(&g1, Options::new(Compression::Xz { level: 6 })).unwrap(),
    );
    write(
        "g1-redeflate.a2rc",
        &encode(&g1, Options::default().with_headers(HeaderMode::Redeflate)).unwrap(),
    );
    let series = encode_collection(&[(SERIES[0], &g1), (SERIES[1], &g2)], Options::default());
    write("series-zstd.a2rc", &series.unwrap());

    let path = fixture("series.a2ra");
    let _ = std::fs::remove_file(&path);
    let mut archive = Archive::create(&path, ArchiveOptions::default()).unwrap();
    archive.append_all(&[&g1, &g2]).unwrap();
    archive.finish().unwrap();
}

#[test]
fn fixtures_exercise_header_inflation() {
    let g1 = read("g1.aoe2record");
    let parsed = replay::parse(&g1);
    let body = transpose(&parsed, &Options::default());
    assert!(matches!(
        body.chapters[0].header,
        StoredHeader::Inflated { .. }
    ));
}

#[test]
fn single_replay_fixtures_decode() {
    let g1 = read("g1.aoe2record");
    assert_eq!(decode(&read("g1-zstd.a2rc")).unwrap(), g1);
    assert_eq!(decode(&read("g1-xz.a2rc")).unwrap(), g1);
}

#[test]
fn redeflate_fixture_decodes_to_the_same_content() {
    // Re-deflated headers may change with the deflate implementation, so this
    // checks content rather than bytes; decode itself verifies it as well.
    let g1 = read("g1.aoe2record");
    let decoded = decode(&read("g1-redeflate.a2rc")).unwrap();
    assert_eq!(content_sha256(&decoded), content_sha256(&g1));
}

#[test]
fn series_fixture_decodes() {
    let expected = vec![
        Entry {
            name: SERIES[0].into(),
            data: read("g1.aoe2record"),
        },
        Entry {
            name: SERIES[1].into(),
            data: read("g2.aoe2record"),
        },
    ];
    assert_eq!(
        decode_collection(&read("series-zstd.a2rc")).unwrap(),
        expected
    );
}

#[test]
fn archive_fixture_decodes() {
    let reader = ArchiveReader::new(read("series.a2ra")).unwrap();
    let entries = reader.entries();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].reference, None);
    assert_eq!(entries[1].reference, Some(entries[0].id));
    for name in SERIES {
        let original = read(name);
        let decoded = reader.get(&FrameId::of(&original)).unwrap();
        assert_eq!(
            content_sha256(&decoded),
            content_sha256(&original),
            "{name}"
        );
    }
}
