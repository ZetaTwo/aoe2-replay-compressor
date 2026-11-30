//! The re-encoded file format.
//!
//! A file is an uncompressed [`FileHeader`] followed by a zstd frame holding a
//! [`Body`]. All integers are little-endian.

use binrw::binrw;

/// Current container format version.
pub const FORMAT_VERSION: u8 = 1;

/// Uncompressed file header used to validate the decoded output.
#[binrw]
#[brw(little, magic = b"A2RC")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHeader {
    /// Format version, see [`FORMAT_VERSION`].
    pub version: u8,
    /// Feature flags; must be 0 in this version.
    pub flags: u8,
    /// Body compressor: 0 = zstd, 1 = xz.
    pub compression: u8,
    /// SHA-256 of the original replay.
    pub sha256: [u8; 32],
    /// Length of the original replay in bytes.
    pub original_len: u64,
}

impl FileHeader {
    /// Encoded size of the header in bytes.
    pub const SIZE: usize = 4 + 1 + 1 + 1 + 32 + 8;
}

/// The transposed replay.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Body {
    #[bw(try_calc = u32::try_from(chapters.len()))]
    n_chapters: u32,
    /// Per-chapter layout, in file order.
    #[br(count = n_chapters)]
    pub chapters: Vec<ChapterMeta>,
    /// Bytes after the last chapter.
    pub trailing: Blob,
    /// One byte per command across all chapters (see `CommandKind::to_byte`).
    pub types: Blob,
    #[bw(try_calc = u8::try_from(streams.len()))]
    n_streams: u8,
    /// Concatenated payloads, one stream per command kind present.
    #[br(count = n_streams)]
    pub streams: Vec<Stream>,
}

/// Everything about a chapter except its command payloads.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChapterMeta {
    /// Original absolute header end offset.
    pub header_end: u32,
    /// Original absolute next-chapter offset.
    pub next_chapter: u32,
    /// The chapter header.
    pub header: StoredHeader,
    /// Number of entries this chapter takes from the type stream.
    pub n_commands: u32,
    /// Unframed bytes after the last command.
    pub tail: Blob,
}

/// A chapter header, either as stored by the game or inflated.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredHeader {
    /// The original raw-deflate bytes.
    #[brw(magic = 0u8)]
    Raw(Blob),
    /// Inflated plain text plus preflate corrections to recreate the deflate bytes.
    #[brw(magic = 1u8)]
    Inflated {
        /// The inflated header.
        plain: Blob,
        /// Preflate reconstruction data.
        corrections: Blob,
    },
}

/// Payloads of one command kind, concatenated in order.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    /// The kind byte, as in the type stream.
    pub kind: u8,
    /// How `data` is transformed (see `delta::Transform`).
    pub transform: u8,
    /// Concatenated payloads.
    pub data: Blob,
}

/// A u32-length-prefixed byte string.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Blob {
    #[bw(try_calc = u32::try_from(bytes.len()))]
    len: u32,
    /// The bytes.
    #[br(count = len)]
    pub bytes: Vec<u8>,
}

impl From<&[u8]> for Blob {
    fn from(bytes: &[u8]) -> Self {
        Self {
            bytes: bytes.to_vec(),
        }
    }
}

impl From<Vec<u8>> for Blob {
    fn from(bytes: Vec<u8>) -> Self {
        Self { bytes }
    }
}
