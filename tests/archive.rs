//! Frames and archive files, on the small fixture replays and, if present,
//! the real replays under `testdata/`.

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};

use aoe2_replay_compressor::archive::{
    Archive, ArchiveOptions, ArchiveReader, FrameId, MAX_FRAME_HEADER_LEN, ReadAt, TRAILER_LEN,
    decode_anchor, decode_frame, encode_frame, is_good_anchor, read_frame_info, read_index,
    read_trailer, replay_build,
};
use aoe2_replay_compressor::replay::END_MARKER;
use aoe2_replay_compressor::{Error, HeaderMode, content_sha256};

fn fixture(name: &str) -> Vec<u8> {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name);
    std::fs::read(&path).unwrap_or_else(|e| panic!("reading {}: {e}", path.display()))
}

/// Fast settings: the format does not depend on the level.
fn options() -> ArchiveOptions {
    ArchiveOptions::default().with_level(3)
}

fn temp_path(dir: &tempfile::TempDir) -> PathBuf {
    dir.path().join("test.a2ra")
}

#[test]
fn frames_round_trip_against_an_anchor() {
    let (g1, g2) = (fixture("g1.aoe2record"), fixture("g2.aoe2record"));
    assert!(replay_build(&g1).is_some());
    assert!(is_good_anchor(&g1));

    let first = encode_frame(&g1, &options(), None).unwrap();
    let anchor = first.anchor().expect("a frame stored alone is an anchor");
    assert_eq!(anchor.id(), FrameId::of(&g1));
    let second = encode_frame(&g2, &options(), Some(&anchor)).unwrap();
    let alone = encode_frame(&g2, &options(), None).unwrap();
    assert!(second.bytes().len() < alone.bytes().len());

    let info = read_frame_info(&second.bytes()[..MAX_FRAME_HEADER_LEN]).unwrap();
    assert_eq!(&info, second.info());
    assert_eq!(info.reference, Some(anchor.id()));
    assert!(!info.exact);
    assert!(second.anchor().is_none(), "anchors are never chained");
    assert_eq!(info.len, second.bytes().len() as u64);

    let decoded_anchor = decode_anchor(first.bytes()).unwrap();
    assert_eq!(decoded_anchor.id(), anchor.id());
    let decoded = decode_frame(second.bytes(), Some(&decoded_anchor)).unwrap();
    assert_eq!(content_sha256(&decoded), content_sha256(&g2));
    assert_eq!(
        content_sha256(&decode_frame(first.bytes(), None).unwrap()),
        content_sha256(&g1)
    );
}

#[test]
fn frames_need_their_anchor() {
    let (g1, g2) = (fixture("g1.aoe2record"), fixture("g2.aoe2record"));
    let anchor = encode_frame(&g1, &options(), None)
        .unwrap()
        .anchor()
        .unwrap();
    let other = encode_frame(&g2, &options(), None)
        .unwrap()
        .anchor()
        .unwrap();
    let frame = encode_frame(&g2, &options(), Some(&anchor)).unwrap();

    assert!(matches!(
        decode_frame(frame.bytes(), None),
        Err(Error::WrongReference { actual: None, .. })
    ));
    assert!(matches!(
        decode_frame(frame.bytes(), Some(&other)),
        Err(Error::WrongReference {
            actual: Some(_),
            ..
        })
    ));
    // Anchors are never chained.
    assert!(matches!(
        decode_anchor(frame.bytes()),
        Err(Error::NotAnAnchor(_))
    ));
}

#[test]
fn exact_frames_decode_byte_for_byte() {
    let g1 = fixture("g1.aoe2record");
    let options = options().with_headers(HeaderMode::Preflate);
    let frame = encode_frame(&g1, &options, None).unwrap();
    assert!(frame.info().exact);
    assert_eq!(decode_frame(frame.bytes(), None).unwrap(), g1);
}

#[test]
fn corrupt_frames_fail() {
    let g1 = fixture("g1.aoe2record");
    let bytes = encode_frame(&g1, &options(), None).unwrap().into_bytes();
    for at in (0..MAX_FRAME_HEADER_LEN).chain([bytes.len() / 2, bytes.len() - 1]) {
        let mut corrupt = bytes.clone();
        corrupt[at] ^= 0x55;
        assert!(decode_frame(&corrupt, None).is_err(), "byte {at}");
    }
    assert!(decode_frame(&bytes[..bytes.len() - 1], None).is_err());
}

#[test]
fn archives_deduplicate_and_choose_anchors() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_path(&dir);
    let (g1, g2) = (fixture("g1.aoe2record"), fixture("g2.aoe2record"));
    let mut archive = Archive::create(&path, options()).unwrap();
    let ids = archive.append_all(&[&g1, &g2, &g1]).unwrap();
    assert_eq!(ids, [FrameId::of(&g1), FrameId::of(&g2), FrameId::of(&g1)]);
    assert_eq!(archive.append(&g2).unwrap(), ids[1]);

    let entries = archive.entries();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].reference, None);
    assert_eq!(entries[1].reference, Some(ids[0]));
    assert_eq!(archive.current_anchor(), Some(ids[0]));
    assert_eq!(entries[1].offset, entries[0].range().end);
    assert_eq!(
        content_sha256(&archive.get(&ids[1]).unwrap()),
        content_sha256(&g2)
    );
    assert!(matches!(
        archive.get(&FrameId([0; 32])),
        Err(Error::NotFound(_))
    ));
    assert!(
        Archive::create(&path, options()).is_err(),
        "create must not overwrite"
    );
}

#[test]
fn archives_let_the_caller_choose_anchors() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_path(&dir);
    let (g1, g2) = (fixture("g1.aoe2record"), fixture("g2.aoe2record"));
    // Trailing bytes make a replay a poor anchor, but it can still be stored.
    let odd = [g2.as_slice(), b"trailing"].concat();
    assert!(!is_good_anchor(&odd));

    let mut archive = Archive::create(&path, options()).unwrap();
    let ids = archive.append_all(&[&odd, &g1]).unwrap();
    assert_eq!(
        archive.current_anchor(),
        Some(ids[1]),
        "the first good replay"
    );
    assert_eq!(archive.entries()[0].reference, None);

    // A new anchor takes over for later appends.
    let id2 = archive.append_anchor(&g2).unwrap();
    assert_eq!(archive.current_anchor(), Some(id2));
    let third = [g1.as_slice(), b"x"].concat();
    let id3 = archive.append(&third).unwrap();
    assert_eq!(archive.entries()[3].reference, Some(id2));

    // An explicit anchor, or none, for one replay.
    let fourth = [g1.as_slice(), b"y"].concat();
    let id4 = archive.append_against(&fourth, Some(&ids[1])).unwrap();
    assert_eq!(archive.entries()[4].reference, Some(ids[1]));
    assert_eq!(archive.current_anchor(), Some(id2));
    assert!(
        matches!(
            archive.append_against(&g1, Some(&id3)),
            Ok(id) if id == ids[1]
        ),
        "already stored: nothing to do"
    );
    let fifth = [g1.as_slice(), b"z"].concat();
    assert!(matches!(
        archive.append_against(&fifth, Some(&id3)),
        Err(Error::NotAnAnchor(_))
    ));
    assert!(matches!(
        archive.set_anchor(&id4),
        Err(Error::NotAnAnchor(_))
    ));
    assert!(matches!(
        archive.set_anchor(&FrameId([1; 32])),
        Err(Error::NotFound(_))
    ));
    archive.set_anchor(&ids[0]).unwrap();
    drop(archive);

    // Reopened, the current anchor is the last one used.
    let mut archive = Archive::open(&path, options()).unwrap();
    assert_eq!(archive.current_anchor(), Some(ids[1]));
    for (id, replay) in [(ids[0], &odd), (id3, &third), (id4, &fourth)] {
        assert_eq!(
            content_sha256(&archive.get(&id).unwrap()),
            content_sha256(replay)
        );
    }
}

#[test]
fn archives_reopen_seal_and_read() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_path(&dir);
    let (g1, g2) = (fixture("g1.aoe2record"), fixture("g2.aoe2record"));

    let mut archive = Archive::create(&path, options()).unwrap();
    let id1 = archive.append(&g1).unwrap();
    archive.finish().unwrap();
    let sealed_once = std::fs::read(&path).unwrap();

    // Reopening drops the index; the anchor is found again.
    let mut archive = Archive::open(&path, options()).unwrap();
    assert_eq!(archive.entries().len(), 1);
    let id2 = archive.append(&g2).unwrap();
    assert_eq!(archive.entries()[1].reference, Some(id1));
    drop(archive);

    // Unsealed: read by walking the frames.
    let unsealed = std::fs::read(&path).unwrap();
    let index_start = read_trailer(&sealed_once, sealed_once.len() as u64)
        .unwrap()
        .start;
    assert_eq!(
        unsealed[..index_start as usize],
        sealed_once[..index_start as usize]
    );
    let reader = ArchiveReader::new(unsealed).unwrap();
    assert_eq!(reader.entries().len(), 2);
    assert_eq!(
        content_sha256(&reader.get(&id2).unwrap()),
        content_sha256(&g2)
    );

    // Sealed: read through the index, from a file and with ranged reads.
    Archive::open(&path, options()).unwrap().finish().unwrap();
    let file = File::open(&path).unwrap();
    let reader = ArchiveReader::new(file).unwrap();
    let from_index = reader.entries().to_vec();
    assert_eq!(
        from_index,
        ArchiveReader::new(unsealed_prefix(&path))
            .unwrap()
            .entries()
    );
    assert_eq!(
        content_sha256(&reader.get(&id1).unwrap()),
        content_sha256(&g1)
    );

    let file = File::open(&path).unwrap();
    let size = file.size().unwrap();
    let tail = file
        .read_at(size - TRAILER_LEN, TRAILER_LEN as usize)
        .unwrap();
    let range = read_trailer(&tail, size).unwrap();
    let index = file
        .read_at(range.start, (range.end - range.start) as usize)
        .unwrap();
    let entries = read_index(&index).unwrap();
    assert_eq!(entries, from_index);
    let frame = |i: usize| {
        let r = entries[i].range();
        file.read_at(r.start, (r.end - r.start) as usize).unwrap()
    };
    let anchor = decode_anchor(&frame(0)).unwrap();
    let decoded = decode_frame(&frame(1), Some(&anchor)).unwrap();
    assert_eq!(content_sha256(&decoded), content_sha256(&g2));
}

/// The archive at `path` without its index and trailer.
fn unsealed_prefix(path: &Path) -> Vec<u8> {
    let bytes = std::fs::read(path).unwrap();
    let range = read_trailer(&bytes, bytes.len() as u64).unwrap();
    bytes[..range.start as usize].to_vec()
}

#[test]
fn unsealed_archives_have_no_trailer() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_path(&dir);
    let mut archive = Archive::create(&path, options()).unwrap();
    archive.append(&fixture("g1.aoe2record")).unwrap();
    drop(archive);
    let bytes = std::fs::read(&path).unwrap();
    assert!(matches!(
        read_trailer(&bytes, bytes.len() as u64),
        Err(Error::NotSealed)
    ));
}

#[test]
fn torn_appends_are_discarded() {
    let dir = tempfile::tempdir().unwrap();
    let path = temp_path(&dir);
    let (g1, g2) = (fixture("g1.aoe2record"), fixture("g2.aoe2record"));
    let mut archive = Archive::create(&path, options()).unwrap();
    archive.append(&g1).unwrap();
    drop(archive);
    let good = std::fs::read(&path).unwrap();

    // Cut a frame short at several points, as a crash mid-write would.
    let frame = encode_frame(&g2, &options(), None).unwrap().into_bytes();
    for cut in [1, 3, 10, MAX_FRAME_HEADER_LEN - 1, frame.len() - 1] {
        std::fs::write(&path, &good).unwrap();
        OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(&frame[..cut])
            .unwrap();
        let torn = std::fs::read(&path).unwrap();
        assert_eq!(
            ArchiveReader::new(torn).unwrap().entries().len(),
            1,
            "cut {cut}"
        );

        let mut archive = Archive::open(&path, options()).unwrap();
        assert_eq!(archive.entries().len(), 1, "cut {cut}");
        assert_eq!(std::fs::metadata(&path).unwrap().len(), good.len() as u64);
        archive.append(&g2).unwrap();
        assert_eq!(
            content_sha256(&archive.get(&FrameId::of(&g2)).unwrap()),
            content_sha256(&g2)
        );
    }
}

#[test]
fn other_files_are_not_archives() {
    assert!(matches!(
        ArchiveReader::new(fixture("g1.aoe2record")),
        Err(Error::BadMagic)
    ));
    assert!(matches!(
        ArchiveReader::new(Vec::new()),
        Err(Error::BadMagic)
    ));
    let dir = tempfile::tempdir().unwrap();
    let path = temp_path(&dir);
    std::fs::write(&path, fixture("g1-zstd.a2rc")).unwrap();
    assert!(matches!(
        Archive::open(&path, options()),
        Err(Error::BadMagic)
    ));
}

#[test]
fn corpus_archive_round_trips() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR")).join("testdata");
    let Ok(listing) = std::fs::read_dir(&dir) else {
        eprintln!("no testdata/ directory; skipping");
        return;
    };
    let mut paths: Vec<PathBuf> = listing
        .map(|e| e.unwrap().path())
        .filter(|p| p.extension().is_some_and(|e| e == "aoe2record"))
        .collect();
    paths.sort();
    let replays: Vec<Vec<u8>> = paths
        .iter()
        .map(|p| std::fs::read(p).unwrap())
        .filter(|data| data.ends_with(&END_MARKER))
        .collect();
    if replays.is_empty() {
        return;
    }

    let tmp = tempfile::tempdir().unwrap();
    let path = temp_path(&tmp);
    let mut archive = Archive::create(&path, options()).unwrap();
    let refs: Vec<&[u8]> = replays.iter().map(Vec::as_slice).collect();
    let ids = archive.append_all(&refs).unwrap();
    archive.finish().unwrap();

    let reader = ArchiveReader::new(File::open(&path).unwrap()).unwrap();
    let anchors = reader
        .entries()
        .iter()
        .filter(|e| e.reference.is_none())
        .count();
    let referenced = reader
        .entries()
        .iter()
        .filter(|e| e.reference.is_some())
        .count();
    eprintln!(
        "{} replays: {anchors} anchors, {referenced} referenced",
        ids.len()
    );
    let unique = reader.entries().len();
    assert_eq!((anchors, referenced), (1, unique - 1), "one anchor for all");
    for (id, replay) in ids.iter().zip(&replays) {
        assert_eq!(
            content_sha256(&reader.get(id).unwrap()),
            content_sha256(replay)
        );
    }
}
