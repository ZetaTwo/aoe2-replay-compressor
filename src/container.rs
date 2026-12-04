//! The re-encoded file format.
//!
//! A file is an uncompressed [`FileHeader`] indexing one or more replays,
//! followed by one compressed stream holding their [`Body`]s back to back.
//! Compressing a collection as one stream lets similar games share data.
//! All integers are little-endian. Reading never seeks back: enums with data
//! take their tag from the parent, so a non-matching variant reads nothing.

use binrw::binrw;

use crate::codec::Codec;
use crate::delta::Transform;
use crate::replay::CommandKind;

/// Current container format version.
pub const FORMAT_VERSION: u8 = 1;

/// [`FileHeader::flags`] bit: headers may be re-deflated, so decoded replays
/// can differ from the originals; every entry carries a content hash.
pub const FLAG_CONTENT_HASH: u8 = 1;

/// Uncompressed file header: format, compressor and an index of the replays.
#[binrw]
#[brw(little, magic = b"A2RC")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileHeader {
    /// Format version, see [`FORMAT_VERSION`].
    pub version: u8,
    /// Feature flags: 0 or [`FLAG_CONTENT_HASH`].
    pub flags: u8,
    /// Body compressor, stored as one byte (0 = zstd, 1 = xz).
    #[br(try_map = Codec::from_byte)]
    #[bw(map = |c: &Codec| c.to_byte())]
    pub compression: Codec,
    #[bw(try_calc = u32::try_from(entries.len()))]
    count: u32,
    /// The replays, in the order their bodies appear in the stream.
    #[br(count = count, args { inner: (flags & FLAG_CONTENT_HASH != 0,) })]
    pub entries: Vec<EntryHeader>,
}

/// Index entry for one replay in a file.
#[binrw]
#[brw(little)]
#[br(import(content_hash: bool))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EntryHeader {
    #[bw(try_calc = u16::try_from(name.len()))]
    name_len: u16,
    /// File name of the replay (UTF-8, no directories); may be empty.
    #[br(count = name_len)]
    pub name: Vec<u8>,
    /// SHA-256 of the original replay.
    pub sha256: [u8; 32],
    /// Length of the original replay in bytes.
    pub original_len: u64,
    /// Length of this replay's [`Body`] in the decompressed stream.
    pub body_len: u64,
    /// SHA-256 of the replay's content with chapter headers inflated (see
    /// `content_sha256`); present when the file has [`FLAG_CONTENT_HASH`].
    #[br(if(content_hash))]
    pub content_sha256: Option<[u8; 32]>,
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
    #[br(temp)]
    #[bw(ignore)]
    header_tag: u8,
    /// The chapter header.
    #[br(args(header_tag))]
    pub header: StoredHeader,
    /// Number of entries this chapter takes from the type stream.
    pub n_commands: u32,
    /// Unframed bytes after the last command.
    pub tail: Blob,
}

/// A chapter header, either as stored by the game or inflated. Written with
/// a one-byte tag, which `ChapterMeta` reads and passes in.
#[binrw]
#[brw(little)]
#[br(import(tag: u8))]
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StoredHeader {
    /// The original raw-deflate bytes.
    #[br(pre_assert(tag == 0))]
    #[bw(magic = 0u8)]
    Raw(Blob),
    /// Inflated plain text plus preflate corrections to recreate the deflate bytes.
    #[br(pre_assert(tag == 1))]
    #[bw(magic = 1u8)]
    Inflated {
        /// The inflated header.
        plain: Blob,
        /// Preflate reconstruction data.
        corrections: Blob,
    },
    /// Inflated plain text only; decoding deflates it again, which gives
    /// different bytes with the same content.
    #[br(pre_assert(tag == 2))]
    #[bw(magic = 2u8)]
    Plain(Blob),
}

/// Payloads of one command kind, concatenated in order.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stream {
    /// The command kind, stored as in the type stream.
    #[br(try_map = |b: u8| CommandKind::from_byte(b).ok_or("unknown stream kind"))]
    #[bw(map = |k: &CommandKind| k.to_byte())]
    pub kind: CommandKind,
    /// How `data` is transformed.
    pub transform: Transform,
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
