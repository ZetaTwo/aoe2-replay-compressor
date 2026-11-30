//! Lossless re-encoding of Age of Empires II: DE replays for better compression.
//!
//! A replay is a list of chapters, each a compressed header followed by
//! commands. [`encode`] transposes the commands into a stream of command types
//! plus one payload stream per type, so similar data sits together, and then
//! compresses the result with zstd. [`decode`] reverses this and checks the
//! output against the SHA-256 of the original.

pub mod commands;
pub mod container;
pub mod delta;
pub mod header;
pub mod replay;
pub mod transpose;

use std::io::{Read, Write};

use binrw::io::Cursor;
use binrw::{BinRead, BinWrite};
use sha2::{Digest, Sha256};
use tracing::debug;

use container::{Body, FORMAT_VERSION, FileHeader};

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
    /// The container uses flags this version does not support.
    #[error("unsupported format flags {0:#04x}")]
    UnsupportedFlags(u8),
    /// A length runs past the end of its data.
    #[error("data is truncated")]
    Truncated,
    /// The container is internally inconsistent.
    #[error("malformed container: {0}")]
    Malformed(&'static str),
    /// The decoded replay does not have the original length.
    #[error("decoded {actual} bytes but the original was {expected} bytes")]
    LengthMismatch {
        /// Length recorded in the header.
        expected: u64,
        /// Length of the decoded output.
        actual: u64,
    },
    /// The decoded replay does not have the original hash.
    #[error("decoded SHA-256 {actual} does not match original {expected}")]
    HashMismatch {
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

/// zstd settings for [`encode`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Options {
    /// zstd compression level (1–22).
    pub level: i32,
    /// Use long-distance matching with a 128 MiB window.
    pub long_window: bool,
    /// Store chapter headers inflated (via preflate) where that is lossless.
    pub inflate_headers: bool,
    /// Delta-encode and column-split payload streams.
    pub delta_streams: bool,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            level: 19,
            long_window: true,
            inflate_headers: true,
            delta_streams: true,
        }
    }
}

const LONG_WINDOW_LOG: u32 = 27;

/// Largest body [`decode`] accepts, as a guard against decompression bombs.
const MAX_BODY_LEN: u64 = 4 << 30;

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

/// Re-encodes and compresses a replay.
///
/// Any input is accepted; parts that cannot be parsed are stored verbatim.
///
/// # Errors
///
/// Returns [`Error::Binary`] if a stream exceeds 4 GiB, or [`Error::Io`] if
/// zstd rejects the options.
pub fn encode(original: &[u8], options: Options) -> Result<Vec<u8>, Error> {
    let body = transpose_bytes(original, &options)?;
    let header = FileHeader {
        version: FORMAT_VERSION,
        flags: 0,
        sha256: Sha256::digest(original).into(),
        original_len: original.len() as u64,
    };
    let mut out = Cursor::new(Vec::with_capacity(original.len() / 4));
    header.write(&mut out)?;
    let compressed = zstd_compress(out.into_inner(), &body, options.level, options.long_window)?;
    debug!(
        original = original.len(),
        transposed = body.len(),
        encoded = compressed.len(),
        "encoded replay"
    );
    Ok(compressed)
}

/// Compresses `data` with zstd, appending to `out`.
///
/// `long_window` enables long-distance matching with a 128 MiB window.
///
/// # Errors
///
/// Returns [`Error::Io`] if zstd rejects the options.
pub fn zstd_compress(
    out: Vec<u8>,
    data: &[u8],
    level: i32,
    long_window: bool,
) -> Result<Vec<u8>, Error> {
    let mut encoder = zstd::stream::Encoder::new(out, level)?;
    encoder.set_pledged_src_size(Some(data.len() as u64))?;
    encoder.include_contentsize(true)?;
    if long_window {
        encoder.long_distance_matching(true)?;
        encoder.window_log(LONG_WINDOW_LOG)?;
    }
    encoder.write_all(data)?;
    Ok(encoder.finish()?)
}

/// Reads the uncompressed header of an encoded file.
///
/// # Errors
///
/// Returns [`Error::BadMagic`] if `encoded` is not a re-encoded replay.
pub fn read_header(encoded: &[u8]) -> Result<FileHeader, Error> {
    FileHeader::read(&mut Cursor::new(encoded)).map_err(|e| match e {
        binrw::Error::BadMagic { .. } => Error::BadMagic,
        e if e.is_eof() => Error::Truncated,
        e => e.into(),
    })
}

/// Decompresses and decodes a replay, verifying it against the stored hash.
///
/// # Errors
///
/// Returns an error if the input is not a supported container, is corrupt, or
/// decodes to something other than the original replay.
pub fn decode(encoded: &[u8]) -> Result<Vec<u8>, Error> {
    let header = read_header(encoded)?;
    if header.version != FORMAT_VERSION {
        return Err(Error::UnsupportedVersion(header.version));
    }
    if header.flags != 0 {
        return Err(Error::UnsupportedFlags(header.flags));
    }

    let frame = &encoded[FileHeader::SIZE..];
    // Decompress exactly the size the frame declares, never more.
    let body_len = zstd::zstd_safe::get_frame_content_size(frame)
        .ok()
        .flatten()
        .filter(|&n| n <= MAX_BODY_LEN)
        .ok_or(Error::Malformed("missing or oversized body size"))?;
    let mut decoder = zstd::stream::Decoder::new(frame)?;
    decoder.window_log_max(31)?;
    let mut raw = Vec::new();
    decoder.take(body_len).read_to_end(&mut raw)?;
    if raw.len() as u64 != body_len {
        return Err(Error::Truncated);
    }

    let body = Body::read(&mut Cursor::new(&raw)).map_err(|e| {
        if e.is_eof() {
            Error::Truncated
        } else {
            e.into()
        }
    })?;
    let decoded = transpose::untranspose(&body)?;

    if decoded.len() as u64 != header.original_len {
        return Err(Error::LengthMismatch {
            expected: header.original_len,
            actual: decoded.len() as u64,
        });
    }
    let actual: [u8; 32] = Sha256::digest(&decoded).into();
    if actual != header.sha256 {
        return Err(Error::HashMismatch {
            expected: hex(&header.sha256),
            actual: hex(&actual),
        });
    }
    Ok(decoded)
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
                level: 3,
                long_window: false,
                ..Options::default()
            },
        )
        .unwrap();
        assert_eq!(decode(&encoded).unwrap(), file);
    }

    #[test]
    fn detects_hash_mismatch() {
        let mut encoded = encode(&sample(), Options::default()).unwrap();
        encoded[6] ^= 0xFF; // first byte of the stored hash
        assert!(matches!(decode(&encoded), Err(Error::HashMismatch { .. })));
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
    }

    #[test]
    fn hex_encodes() {
        assert_eq!(hex(&[0x00, 0xab, 0x10]), "00ab10");
    }
}
