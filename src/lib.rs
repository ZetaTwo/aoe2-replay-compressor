//! Lossless re-encoding of Age of Empires II: DE replays for better compression.
//!
//! A replay is a list of chapters, each a compressed header followed by
//! commands. [`encode`] inflates the headers (recreating their exact deflate
//! bytes on decode via preflate), groups the commands by type so similar data
//! sits together, and compresses the result with zstd or xz. [`decode`]
//! reverses this and checks the output against the SHA-256 of the original.
//!
//! # Features
//!
//! - `transpose` (default): group commands by type into separate streams.
//! - `delta` (default, implies `transpose`): delta-encode those streams.
//!
//! They only affect encoding; every build decodes every file.

pub mod codec;
pub mod commands;
pub mod container;
pub mod delta;
pub mod header;
pub mod replay;
pub mod transpose;

use binrw::io::Cursor;
use binrw::{BinRead, BinWrite};
use sha2::{Digest, Sha256};
use tracing::debug;

pub use codec::Compression;
use container::{Body, EntryHeader, FORMAT_VERSION, FileHeader};
use rayon::prelude::*;

/// Errors from encoding or decoding.
#[derive(Debug, thiserror::Error)]
#[non_exhaustive]
pub enum Error {
    /// The input does not start with the container magic.
    #[error("not a re-encoded replay")]
    BadMagic,
    /// The container was written by a newer format version.
    #[error("unsupported format version {0}")]
    UnsupportedVersion(u8),
    /// The container uses a compressor this version does not support.
    #[error("unsupported compression {0}")]
    UnsupportedCompression(u8),
    /// The container uses flags this version does not support.
    #[error("unsupported format flags {0:#04x}")]
    UnsupportedFlags(u8),
    /// A length runs past the end of its data.
    #[error("data is truncated")]
    Truncated,
    /// The container is internally inconsistent.
    #[error("malformed container: {0}")]
    Malformed(&'static str),
    /// [`decode`] was given a file that does not hold exactly one replay.
    #[error("expected one replay but the file holds {0}")]
    EntryCount(usize),
    /// The decoded replay does not have the original length.
    #[error("{name:?}: decoded {actual} bytes but the original was {expected} bytes")]
    LengthMismatch {
        /// Name of the replay.
        name: String,
        /// Length recorded in the header.
        expected: u64,
        /// Length of the decoded output.
        actual: u64,
    },
    /// The decoded replay does not have the original hash.
    #[error("{name:?}: decoded SHA-256 {actual} does not match original {expected}")]
    HashMismatch {
        /// Name of the replay.
        name: String,
        /// Hash recorded in the header, in hex.
        expected: String,
        /// Hash of the decoded output, in hex.
        actual: String,
    },
    /// Binary (de)serialization failed.
    #[error("binary format error")]
    Binary(#[from] binrw::Error),
    /// A chapter header could not be inflated or recreated.
    #[error("deflate reconstruction failed")]
    Preflate(#[from] preflate_rs::PreflateError),
    /// Compression or decompression failed.
    #[error("compression error")]
    Io(#[from] std::io::Error),
}

/// Settings for [`encode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// How the container body is compressed.
    pub compression: Compression,
    /// Store chapter headers inflated (via preflate) where that is lossless.
    pub inflate_headers: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            compression: Compression::default(),
            inflate_headers: true,
        }
    }
}

/// Transposes a replay into the uncompressed container body.
///
/// This is the data [`encode`] compresses; it is exposed for benchmarking
/// other compressors on it.
///
/// # Errors
///
/// Returns [`Error::Binary`] if a stream exceeds 4 GiB.
pub fn transpose_bytes(original: &[u8], options: &Options) -> Result<Vec<u8>, Error> {
    let body = transpose::transpose(&replay::parse(original), options);
    let mut out = Cursor::new(Vec::with_capacity(original.len()));
    body.write(&mut out)?;
    Ok(out.into_inner())
}

/// A replay in a collection: its file name and original bytes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Entry {
    /// File name as stored in the container; may be empty.
    pub name: String,
    /// The original replay bytes.
    pub data: Vec<u8>,
}

/// Re-encodes and compresses a single replay.
///
/// Equivalent to [`encode_collection`] with one unnamed replay.
///
/// # Errors
///
/// See [`encode_collection`].
pub fn encode(original: &[u8], options: Options) -> Result<Vec<u8>, Error> {
    encode_collection(&[("", original)], options)
}

/// Re-encodes several replays and compresses them together in one file.
///
/// Games that share content, such as the games of one series, compress much
/// better together than one by one. Any input is accepted; parts that cannot
/// be parsed are stored verbatim. Names are stored as given.
///
/// # Errors
///
/// Returns [`Error::Binary`] if a name exceeds 65535 bytes or a stream exceeds
/// 4 GiB, or [`Error::Io`] if the compressor rejects its settings.
pub fn encode_collection(replays: &[(&str, &[u8])], options: Options) -> Result<Vec<u8>, Error> {
    let bodies = replays
        .par_iter()
        .map(|(_, data)| transpose_bytes(data, &options))
        .collect::<Result<Vec<_>, _>>()?;
    let entries = replays
        .iter()
        .zip(&bodies)
        .map(|((name, data), body)| EntryHeader {
            name: name.as_bytes().to_vec(),
            sha256: Sha256::digest(data).into(),
            original_len: data.len() as u64,
            body_len: body.len() as u64,
        })
        .collect();
    let header = FileHeader {
        version: FORMAT_VERSION,
        flags: 0,
        compression: options.compression.codec(),
        entries,
    };
    let mut out = Cursor::new(Vec::new());
    header.write(&mut out)?;
    let stream = bodies.concat();
    let encoded = codec::compress(out.into_inner(), &stream, options.compression)?;
    debug!(
        replays = replays.len(),
        original = replays.iter().map(|(_, d)| d.len()).sum::<usize>(),
        transposed = stream.len(),
        encoded = encoded.len(),
        "encoded"
    );
    Ok(encoded)
}

/// Reads the uncompressed header of an encoded file.
///
/// # Errors
///
/// Returns [`Error::BadMagic`] if `encoded` is not a re-encoded file.
pub fn read_header(encoded: &[u8]) -> Result<FileHeader, Error> {
    parse_header(encoded).map(|(header, _)| header)
}

/// Returns the header and the offset of the compressed stream.
fn parse_header(encoded: &[u8]) -> Result<(FileHeader, usize), Error> {
    let mut cursor = Cursor::new(encoded);
    let header = FileHeader::read(&mut cursor).map_err(|e| {
        if let Some(codec::UnknownCodec(id)) = e.custom_err() {
            return Error::UnsupportedCompression(*id);
        }
        match e {
            binrw::Error::BadMagic { .. } => Error::BadMagic,
            e if e.is_eof() => Error::Truncated,
            e => e.into(),
        }
    })?;
    if header.version != FORMAT_VERSION {
        return Err(Error::UnsupportedVersion(header.version));
    }
    if header.flags != 0 {
        return Err(Error::UnsupportedFlags(header.flags));
    }
    let offset = usize::try_from(cursor.position()).map_err(|_| Error::Truncated)?;
    Ok((header, offset))
}

/// Decodes a file holding exactly one replay.
///
/// # Errors
///
/// Returns [`Error::EntryCount`] if the file holds more or fewer than one
/// replay, and otherwise the errors of [`decode_collection`].
pub fn decode(encoded: &[u8]) -> Result<Vec<u8>, Error> {
    let entries = decode_collection(encoded)?;
    match <[Entry; 1]>::try_from(entries) {
        Ok([entry]) => Ok(entry.data),
        Err(entries) => Err(Error::EntryCount(entries.len())),
    }
}

/// Decodes every replay in a file, verifying each against its stored hash.
///
/// # Errors
///
/// Returns an error if the input is not a supported container, is corrupt, or
/// any replay decodes to something other than its original.
pub fn decode_collection(encoded: &[u8]) -> Result<Vec<Entry>, Error> {
    let (header, offset) = parse_header(encoded)?;
    let stream = codec::decompress(header.compression, &encoded[offset..])?;

    let mut rest = stream.as_slice();
    let mut bodies = Vec::new();
    for entry in &header.entries {
        let len = usize::try_from(entry.body_len).map_err(|_| Error::Truncated)?;
        let (body, tail) = rest.split_at_checked(len).ok_or(Error::Truncated)?;
        bodies.push(body);
        rest = tail;
    }
    if !rest.is_empty() {
        return Err(Error::Malformed("data after the last replay"));
    }

    header
        .entries
        .par_iter()
        .zip(bodies)
        .map(|(entry, body)| decode_entry(entry, body))
        .collect()
}

fn decode_entry(entry: &EntryHeader, body: &[u8]) -> Result<Entry, Error> {
    let name = String::from_utf8(entry.name.clone())
        .map_err(|_| Error::Malformed("replay name is not UTF-8"))?;
    let body = Body::read(&mut Cursor::new(body)).map_err(|e| {
        if e.is_eof() {
            Error::Truncated
        } else {
            e.into()
        }
    })?;
    let data = transpose::untranspose(&body)?;

    if data.len() as u64 != entry.original_len {
        return Err(Error::LengthMismatch {
            name,
            expected: entry.original_len,
            actual: data.len() as u64,
        });
    }
    let actual: [u8; 32] = Sha256::digest(&data).into();
    if actual != entry.sha256 {
        return Err(Error::HashMismatch {
            name,
            expected: hex(&entry.sha256),
            actual: hex(&actual),
        });
    }
    Ok(Entry { name, data })
}

/// Lowercase hex encoding.
pub fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write as _;
    bytes
        .iter()
        .fold(String::with_capacity(bytes.len() * 2), |mut s, b| {
            let _ = write!(s, "{b:02x}");
            s
        })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::tests::{all_kinds, build_replay};

    fn sample() -> Vec<u8> {
        build_replay(&[(b"header", all_kinds().repeat(2)), (b"h2", all_kinds())])
    }

    #[test]
    fn encode_decode_round_trip() {
        let file = sample();
        let encoded = encode(&file, Options::default()).unwrap();
        assert_eq!(decode(&encoded).unwrap(), file);
    }

    #[test]
    fn round_trips_unparseable_input() {
        let file = b"not a replay".to_vec();
        let encoded = encode(
            &file,
            Options {
                compression: Compression::Xz { level: 6 },
                ..Options::default()
            },
        )
        .unwrap();
        assert_eq!(decode(&encoded).unwrap(), file);
    }

    /// Re-writes the header of `encoded` after applying `change`.
    fn edit_header(encoded: &[u8], change: impl FnOnce(&mut FileHeader)) -> Vec<u8> {
        let (mut header, offset) = parse_header(encoded).unwrap();
        change(&mut header);
        let mut out = Cursor::new(Vec::new());
        header.write(&mut out).unwrap();
        let mut out = out.into_inner();
        out.extend_from_slice(&encoded[offset..]);
        out
    }

    #[test]
    fn detects_hash_mismatch() {
        let encoded = encode(&sample(), Options::default()).unwrap();
        let encoded = edit_header(&encoded, |h| h.entries[0].sha256[0] ^= 0xFF);
        assert!(matches!(decode(&encoded), Err(Error::HashMismatch { .. })));
    }

    #[test]
    fn collection_round_trips_with_names() {
        let a = sample();
        let b = build_replay(&[(b"other", all_kinds())]);
        let replays: [(&str, &[u8]); 3] =
            [("g1.aoe2record", &a), ("g2.aoe2record", &b), ("", b"raw")];
        let encoded = encode_collection(&replays, Options::default()).unwrap();

        let header = read_header(&encoded).unwrap();
        assert_eq!(header.entries.len(), 3);
        assert_eq!(header.entries[1].name, b"g2.aoe2record");

        let decoded = decode_collection(&encoded).unwrap();
        let expected: Vec<_> = replays
            .iter()
            .map(|(name, data)| Entry {
                name: (*name).into(),
                data: data.to_vec(),
            })
            .collect();
        assert_eq!(decoded, expected);
        assert!(matches!(decode(&encoded), Err(Error::EntryCount(3))));
    }

    #[test]
    fn empty_collection_round_trips() {
        let encoded = encode_collection(&[], Options::default()).unwrap();
        assert!(decode_collection(&encoded).unwrap().is_empty());
        assert!(matches!(decode(&encoded), Err(Error::EntryCount(0))));
    }

    #[test]
    fn rejects_inconsistent_body_lengths() {
        let replays: [(&str, &[u8]); 2] = [("a", b"one"), ("b", b"two")];
        let encoded = encode_collection(&replays, Options::default()).unwrap();
        let shorter = edit_header(&encoded, |h| h.entries[1].body_len -= 1);
        assert!(matches!(
            decode_collection(&shorter),
            Err(Error::Malformed("data after the last replay"))
        ));
        let longer = edit_header(&encoded, |h| h.entries[1].body_len += 1);
        assert!(matches!(decode_collection(&longer), Err(Error::Truncated)));
    }

    #[test]
    fn rejects_bad_magic_and_versions() {
        let mut encoded = encode(&sample(), Options::default()).unwrap();
        assert!(matches!(decode(b"PK\x03\x04 zip"), Err(Error::BadMagic)));
        encoded[4] = 2;
        assert!(matches!(
            decode(&encoded),
            Err(Error::UnsupportedVersion(2))
        ));
        encoded[4] = FORMAT_VERSION;
        encoded[5] = 1;
        assert!(matches!(decode(&encoded), Err(Error::UnsupportedFlags(1))));
        encoded[5] = 0;
        encoded[6] = 7; // compressor id
        assert!(matches!(
            decode(&encoded),
            Err(Error::UnsupportedCompression(7))
        ));
    }

    #[test]
    fn hex_encodes() {
        assert_eq!(hex(&[0x00, 0xab, 0x10]), "00ab10");
    }
}
