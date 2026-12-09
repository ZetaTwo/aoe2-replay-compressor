#![doc = include_str!("../README.md")]

pub mod archive;
mod codec;
pub mod commands;
mod container;
mod delta;
mod header;
pub mod replay;
mod transpose;

use binrw::io::{Cursor, NoSeek};
use binrw::{BinRead, BinWrite};
use sha2::{Digest, Sha256};
use std::borrow::Cow;
use tracing::debug;

pub use codec::{Codec, Compression};
use container::{Body, EntryHeader, FLAG_CONTENT_HASH, FORMAT_VERSION, FileHeader, StoredHeader};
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
    /// The decoded replay does not have the original content (for files
    /// encoded with [`HeaderMode::Redeflate`]).
    #[error("{name:?}: decoded content hash {actual} does not match original {expected}")]
    ContentMismatch {
        /// Name of the replay.
        name: String,
        /// Content hash recorded in the header, in hex.
        expected: String,
        /// Content hash of the decoded output, in hex.
        actual: String,
    },
    /// Binary (de)serialization failed; the source has the details.
    #[error("binary format error")]
    Binary(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// A chapter header could not be inflated or recreated; the source has
    /// the details.
    #[error("deflate reconstruction failed")]
    Preflate(#[source] Box<dyn std::error::Error + Send + Sync>),
    /// A frame needs a different anchor than the one given.
    #[error("frame needs anchor {expected} but was given {actual:?}")]
    WrongReference {
        /// Id of the anchor the frame was compressed against.
        expected: String,
        /// Id of the anchor given, if any.
        actual: Option<String>,
    },
    /// A frame cannot be an anchor: it was stored with a reference itself.
    #[error("replay {0} has a reference, so it cannot be an anchor")]
    NotAnAnchor(String),
    /// The archive has no index; it was not sealed with
    /// [`archive::Archive::finish`].
    #[error("archive is not sealed")]
    NotSealed,
    /// The archive does not hold the requested replay.
    #[error("no replay {0} in the archive")]
    NotFound(String),
    /// Reading, writing, compression or decompression failed.
    #[error("I/O or compression error")]
    Io(#[from] std::io::Error),
}

impl Error {
    /// Converts a binrw error, reporting running out of data as [`Error::Truncated`].
    pub(crate) fn from_binrw(e: binrw::Error) -> Self {
        let e = without_rewinds(e);
        if e.is_eof() {
            Self::Truncated
        } else {
            Self::Binary(Box::new(e))
        }
    }

    /// Converts a preflate error.
    pub(crate) fn from_preflate(e: preflate_rs::PreflateError) -> Self {
        Self::Preflate(Box::new(e))
    }
}

/// How chapter headers, the bulk of an encoded replay, are stored.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub enum HeaderMode {
    /// As the original deflate bytes. Fastest, but compresses poorly.
    Raw,
    /// Inflated, plus preflate corrections that recreate the original deflate
    /// bytes exactly. Decoded replays are byte-identical to the originals.
    #[default]
    Preflate,
    /// Inflated only; decoding deflates the headers again. Smaller and faster
    /// than [`HeaderMode::Preflate`], but decoded replays are not
    /// byte-identical: their headers are a different deflate stream of the
    /// same content, and chapter offsets move to match. Decoding verifies
    /// [`content_sha256`] instead of the original hash.
    Redeflate,
}

/// Undoes binrw's failed rewinds, so a parse error is the error that happened.
///
/// After a failed read, binrw seeks back to where the struct started. Every
/// reader here is a [`NoSeek`], which refuses that seek, so binrw reports the
/// seek error and keeps the original error as the frame after a "rewinding
/// after a failure" message. This peels off every such layer. A rewind only
/// follows a failure, so dropping it hides nothing. Ported from aoe2rec.
pub(crate) fn without_rewinds(error: binrw::Error) -> binrw::Error {
    use binrw::error::BacktraceFrame;
    let binrw::Error::Backtrace(mut bt) = error else {
        return error;
    };
    loop {
        if let [
            BacktraceFrame::Message(reason),
            BacktraceFrame::Custom(_),
            ..,
        ] = &bt.frames[..]
            && reason == "rewinding after a failure"
        {
            let BacktraceFrame::Custom(previous) = bt.frames.remove(1) else {
                unreachable!("matched above")
            };
            match previous.downcast::<binrw::Error>() {
                Ok(previous) => {
                    bt.frames.remove(0);
                    bt.error = previous;
                    continue;
                }
                Err(previous) => bt.frames.insert(1, BacktraceFrame::Custom(previous)),
            }
        }
        return match *bt.error {
            binrw::Error::Backtrace(mut inner) => {
                inner.frames.append(&mut bt.frames);
                bt = inner;
                continue;
            }
            error if bt.frames.is_empty() => error,
            error => {
                bt.error = Box::new(error);
                binrw::Error::Backtrace(bt)
            }
        };
    }
}

/// Settings for [`encode`].
///
/// Start from [`Options::default`] or [`Options::new`] and adjust with the
/// `with_*` methods; fields may be added in future versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct Options {
    /// How the container body is compressed.
    pub compression: Compression,
    /// How chapter headers are stored.
    pub headers: HeaderMode,
}

impl Options {
    /// Options with the given compressor, lossless header inflation and all
    /// compiled-in re-encoding steps.
    pub fn new(compression: Compression) -> Self {
        Self {
            compression,
            headers: HeaderMode::default(),
        }
    }

    /// Sets how the container body is compressed.
    #[must_use]
    pub fn with_compression(mut self, compression: Compression) -> Self {
        self.compression = compression;
        self
    }

    /// Sets how chapter headers are stored.
    #[must_use]
    pub fn with_headers(mut self, headers: HeaderMode) -> Self {
        self.headers = headers;
        self
    }
}

impl Default for Options {
    fn default() -> Self {
        Self::new(Compression::default())
    }
}

/// Building blocks used by this crate's benchmark and integration tests.
///
/// Not part of the stable API: anything here may change in any release.
#[doc(hidden)]
pub mod internals {
    pub use crate::codec::{compress, compress_with_prefix, decompress_with_prefix};
    pub use crate::container::{Body, StoredHeader, Stream};
    pub use crate::delta::Transform;
    pub use crate::transpose::transpose;
    pub use crate::transpose_bytes;

    /// Inflates a chapter header if it is exactly one raw-deflate stream.
    pub fn inflate_header(zheader: &[u8]) -> Option<Vec<u8>> {
        crate::header::inflate_plain(zheader)
    }

    /// Transposes a replay, serializes and reads back the body, and rebuilds
    /// the replay: [`crate::encode`] and [`crate::decode`] without compression
    /// or verification, for diagnosing round-trip failures.
    ///
    /// # Errors
    ///
    /// Returns an error if the body cannot be written, read or rebuilt.
    pub fn reencode(original: &[u8], options: &crate::Options) -> Result<Vec<u8>, crate::Error> {
        use binrw::BinRead;
        let bytes = transpose_bytes(original, options)?;
        let mut reader = binrw::io::NoSeek::new(binrw::io::Cursor::new(bytes.as_slice()));
        let body = Body::read(&mut reader).map_err(crate::Error::from_binrw)?;
        crate::transpose::untranspose(&body)
    }
}

/// Builds the uncompressed container body for a replay: the data [`encode`]
/// compresses.
///
/// # Errors
///
/// Returns [`Error::Binary`] if a stream exceeds 4 GiB.
#[doc(hidden)]
pub fn transpose_bytes(original: &[u8], options: &Options) -> Result<Vec<u8>, Error> {
    body_bytes(
        &transpose::transpose(&replay::parse(original), options),
        original.len(),
    )
}

/// Serializes a container body.
pub(crate) fn body_bytes(body: &Body, capacity: usize) -> Result<Vec<u8>, Error> {
    let mut out = NoSeek::new(Vec::with_capacity(capacity));
    body.write(&mut out).map_err(Error::from_binrw)?;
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
    let lossy = options.headers == HeaderMode::Redeflate;
    let entries = replays
        .par_iter()
        .zip(&bodies)
        .map(|((name, data), body)| EntryHeader {
            name: name.as_bytes().to_vec(),
            sha256: Sha256::digest(data).into(),
            original_len: data.len() as u64,
            body_len: body.len() as u64,
            content_sha256: lossy.then(|| content_sha256(data)),
        })
        .collect();
    let header = FileHeader {
        version: FORMAT_VERSION,
        flags: if lossy { FLAG_CONTENT_HASH } else { 0 },
        compression: options.compression.codec(),
        entries,
    };
    let mut out = NoSeek::new(Vec::new());
    header.write(&mut out).map_err(Error::from_binrw)?;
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

/// SHA-256 of a replay's content: its chapters with headers inflated, its
/// commands and any unparsed bytes, but not the deflate encoding of the
/// headers or the chapter offsets that depend on it.
///
/// Two replays with the same content hash differ at most in how their
/// headers are compressed. This is what decoding verifies for files encoded
/// with [`HeaderMode::Redeflate`].
pub fn content_sha256(replay: &[u8]) -> [u8; 32] {
    content_sha256_of(&replay::parse(replay), |_, zheader| {
        header::inflate_plain(zheader).map(Cow::Owned)
    })
}

/// [`content_sha256`] of a parsed replay, given each chapter's inflated
/// header (`None` if it does not inflate) by chapter index and deflated bytes.
pub(crate) fn content_sha256_of<'a>(
    parsed: &replay::Replay<'_>,
    plain: impl Fn(usize, &[u8]) -> Option<Cow<'a, [u8]>>,
) -> [u8; 32] {
    fn blob(hasher: &mut Sha256, bytes: &[u8]) {
        hasher.update((bytes.len() as u64).to_le_bytes());
        hasher.update(bytes);
    }
    let mut hasher = Sha256::new();
    hasher.update(b"aoe2 replay content v1");
    hasher.update((parsed.chapters.len() as u64).to_le_bytes());
    for (i, chapter) in parsed.chapters.iter().enumerate() {
        match plain(i, chapter.zheader) {
            Some(plain) => {
                hasher.update([1]);
                blob(&mut hasher, &plain);
            }
            None => {
                hasher.update([0]);
                blob(&mut hasher, chapter.zheader);
            }
        }
        hasher.update((chapter.commands.len() as u64).to_le_bytes());
        for command in &chapter.commands {
            hasher.update([command.kind.to_byte()]);
            blob(&mut hasher, command.payload);
        }
        blob(&mut hasher, chapter.tail);
    }
    blob(&mut hasher, parsed.trailing);
    hasher.finalize().into()
}

/// The index of an encoded file: what it holds, read without decompressing.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Index {
    /// Container format version.
    pub format_version: u8,
    /// Compressor of the replay data.
    pub codec: Codec,
    /// Whether decoding gives byte-identical originals. False for files
    /// encoded with [`HeaderMode::Redeflate`].
    pub exact: bool,
    /// The replays, in stored order.
    pub entries: Vec<IndexEntry>,
}

/// One replay listed in an [`Index`].
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct IndexEntry {
    /// File name as stored; may be empty. Invalid UTF-8 is replaced.
    pub name: String,
    /// Length of the original replay in bytes.
    pub original_len: u64,
    /// SHA-256 of the original replay.
    pub sha256: [u8; 32],
    /// [`content_sha256`] of the original replay, for inexact files.
    pub content_sha256: Option<[u8; 32]>,
}

/// Reads the index of an encoded file without decompressing it.
///
/// # Errors
///
/// Returns [`Error::BadMagic`] if `encoded` is not a re-encoded file, or the
/// version, flag and compression errors of [`decode_collection`].
pub fn read_index(encoded: &[u8]) -> Result<Index, Error> {
    let (header, _) = parse_header(encoded)?;
    Ok(Index {
        format_version: header.version,
        codec: header.compression,
        exact: header.flags & FLAG_CONTENT_HASH == 0,
        entries: header
            .entries
            .into_iter()
            .map(|e| IndexEntry {
                name: String::from_utf8_lossy(&e.name).into_owned(),
                original_len: e.original_len,
                sha256: e.sha256,
                content_sha256: e.content_sha256,
            })
            .collect(),
    })
}

/// Returns the header and the offset of the compressed stream.
fn parse_header(encoded: &[u8]) -> Result<(FileHeader, usize), Error> {
    let mut reader = NoSeek::new(Cursor::new(encoded));
    let header = FileHeader::read(&mut reader).map_err(|e| {
        let e = without_rewinds(e);
        if let Some(codec::UnknownCodec(id)) = e.custom_err() {
            return Error::UnsupportedCompression(*id);
        }
        match e {
            binrw::Error::BadMagic { .. } => Error::BadMagic,
            e => Error::from_binrw(e),
        }
    })?;
    if header.version != FORMAT_VERSION {
        return Err(Error::UnsupportedVersion(header.version));
    }
    if header.flags & !FLAG_CONTENT_HASH != 0 {
        return Err(Error::UnsupportedFlags(header.flags));
    }
    let offset = usize::try_from(reader.into_inner().position()).map_err(|_| Error::Truncated)?;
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
/// Replays are byte-identical to the originals unless the file was encoded
/// with [`HeaderMode::Redeflate`] (see [`Index::exact`]); then each is
/// verified against its [`content_sha256`].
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
    let data = rebuild(
        body,
        &Expected {
            name: &name,
            sha256: &entry.sha256,
            original_len: entry.original_len,
            content_sha256: entry.content_sha256.as_ref(),
        },
    )?;
    Ok(Entry { name, data })
}

/// What a decoded replay is checked against.
pub(crate) struct Expected<'a> {
    /// Name for error messages.
    pub name: &'a str,
    /// SHA-256 of the original.
    pub sha256: &'a [u8; 32],
    /// Length of the original.
    pub original_len: u64,
    /// For inexact (redeflate) encodings: the content hash to check instead.
    pub content_sha256: Option<&'a [u8; 32]>,
}

/// Rebuilds a replay from its serialized body and verifies it.
pub(crate) fn rebuild(body: &[u8], expected: &Expected<'_>) -> Result<Vec<u8>, Error> {
    let body = Body::read(&mut NoSeek::new(Cursor::new(body))).map_err(Error::from_binrw)?;
    let data = transpose::untranspose(&body)?;
    let name = || expected.name.to_owned();

    if let Some(content) = expected.content_sha256 {
        // The headers' plain text is in the body: hash that instead of inflating the
        // headers that untranspose just deflated.
        let actual = content_sha256_of(&replay::parse(&data), |i, zheader| {
            match body.chapters.get(i).map(|c| &c.header) {
                Some(StoredHeader::Plain(plain)) => Some(Cow::Borrowed(&plain.bytes[..])),
                _ => header::inflate_plain(zheader).map(Cow::Owned),
            }
        });
        if actual != *content {
            return Err(Error::ContentMismatch {
                name: name(),
                expected: hex(content),
                actual: hex(&actual),
            });
        }
        return Ok(data);
    }
    if data.len() as u64 != expected.original_len {
        return Err(Error::LengthMismatch {
            name: name(),
            expected: expected.original_len,
            actual: data.len() as u64,
        });
    }
    let actual: [u8; 32] = Sha256::digest(&data).into();
    if actual != *expected.sha256 {
        return Err(Error::HashMismatch {
            name: name(),
            expected: hex(expected.sha256),
            actual: hex(&actual),
        });
    }
    Ok(data)
}

/// Lowercase hex encoding.
pub(crate) fn hex(bytes: &[u8]) -> String {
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
    use crate::replay::tests::{all_kinds, build_replay, later_kinds};

    fn sample() -> Vec<u8> {
        build_replay(&[
            (b"header", [all_kinds(), later_kinds()].concat()),
            (b"h2", later_kinds()),
        ])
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

        let index = read_index(&encoded).unwrap();
        assert_eq!(index.entries.len(), 3);
        assert_eq!(index.entries[1].name, "g2.aoe2record");
        assert_eq!(index.entries[1].original_len, b.len() as u64);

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

    fn deflate(data: &[u8], level: u32) -> Vec<u8> {
        use std::io::Write;
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(level));
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn redeflate_keeps_content_and_relayouts_chapters() {
        let z1 = deflate(&b"first chapter header ".repeat(400), 1);
        let z2 = deflate(&b"second ".repeat(300), 9);
        let file = build_replay(&[
            (&z1, all_kinds()),
            (b"not deflate", later_kinds()),
            (&z2, later_kinds()),
        ]);
        assert!(
            read_index(&encode(&file, Options::default()).unwrap())
                .unwrap()
                .exact
        );

        let options = Options::default().with_headers(HeaderMode::Redeflate);
        let encoded = encode(&file, options).unwrap();
        let index = read_index(&encoded).unwrap();
        assert!(!index.exact);
        assert_eq!(index.entries[0].content_sha256, Some(content_sha256(&file)));

        let decoded = decode(&encoded).unwrap();
        assert_ne!(
            decoded, file,
            "level 1 header should be re-deflated differently"
        );
        assert_eq!(content_sha256(&decoded), content_sha256(&file));
        let (before, after) = (replay::parse(&file), replay::parse(&decoded));
        assert_eq!(after.chapters.len(), 3);
        assert!(after.trailing.is_empty());
        for (a, b) in before.chapters.iter().zip(&after.chapters) {
            assert_eq!(a.commands, b.commands);
        }
        assert_eq!(after.chapters[1].zheader, b"not deflate");

        let tampered = edit_header(&encoded, |h| {
            h.entries[0].content_sha256.as_mut().unwrap()[0] ^= 0xFF;
        });
        assert!(matches!(
            decode(&tampered),
            Err(Error::ContentMismatch { .. })
        ));
    }

    #[test]
    fn content_hash_ignores_only_header_compression() {
        let plain = b"some header ".repeat(100);
        let a = build_replay(&[(&deflate(&plain, 1), all_kinds())]);
        let b = build_replay(&[(&deflate(&plain, 9), all_kinds())]);
        let c = build_replay(&[(&deflate(&plain, 9), [all_kinds(), later_kinds()].concat())]);
        assert_ne!(a, b);
        assert_eq!(content_sha256(&a), content_sha256(&b));
        assert_ne!(content_sha256(&b), content_sha256(&c));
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
        encoded[5] = 2;
        assert!(matches!(decode(&encoded), Err(Error::UnsupportedFlags(2))));
        encoded[5] = 0;
        encoded[6] = 7; // compressor id
        assert!(matches!(
            decode(&encoded),
            Err(Error::UnsupportedCompression(7))
        ));
    }

    #[test]
    fn options_builder_sets_fields() {
        let options = Options::new(Compression::Xz { level: 6 }).with_headers(HeaderMode::Raw);
        assert_eq!(options.compression, Compression::Xz { level: 6 });
        assert_eq!(options.headers, HeaderMode::Raw);
        let options = options.with_compression(Compression::default());
        assert_eq!(options, Options::default().with_headers(HeaderMode::Raw));
    }

    #[test]
    fn third_party_errors_are_kept_as_source() {
        let binrw = binrw::Error::AssertFail {
            pos: 0,
            message: "test".into(),
        };
        let error = Error::from_binrw(binrw);
        assert!(matches!(error, Error::Binary(_)));
        let source = std::error::Error::source(&error).expect("source is kept");
        assert!(source.to_string().contains("test"));
    }

    #[test]
    fn hex_encodes() {
        assert_eq!(hex(&[0x00, 0xab, 0x10]), "00ab10");
    }
}
