//! Frames: one replay each, storable anywhere, optionally compressed against
//! an anchor: another frame, stored without a reference, named by its id.

use std::fmt;
use std::str::FromStr;
use std::sync::Arc;

use binrw::io::{Cursor, NoSeek};
use binrw::{BinRead, BinWrite, binrw};
use sha2::{Digest, Sha256};

use std::borrow::Cow;

use crate::container::StoredHeader;
use crate::{Error, Expected, HeaderMode, Options, codec, header, replay};

/// [`FrameHeader::flags`]: the frame is compressed against a reference.
const REFERENCE: u8 = 1;
/// [`FrameHeader::flags`]: the frame carries a content hash (redeflate mode).
const CONTENT: u8 = 2;
/// Current frame format version.
const FRAME_VERSION: u8 = 1;
/// The longest frame header: every optional field present.
pub(crate) const MAX_HEADER_LEN: usize = 4 + 1 + 1 + 32 + 8 + 4 + 32 + 32 + 8 + 8 + CHECK_LEN;
/// Length of the check that ends a frame header.
const CHECK_LEN: usize = 4;

/// The check that ends a frame header: the first bytes of the SHA-256 of the
/// header before it. Decoding verifies the replay but, in redeflate mode,
/// not its original bytes, so this guards the id and lengths.
fn header_check(header: &[u8]) -> [u8; CHECK_LEN] {
    Sha256::digest(header)[..CHECK_LEN]
        .try_into()
        .expect("length")
}

/// The uncompressed header in front of every frame's zstd data, followed by
/// its [`header_check`].
#[binrw]
#[brw(little, magic = b"A2RF")]
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct FrameHeader {
    pub version: u8,
    pub flags: u8,
    /// SHA-256 of the original replay; the frame's id.
    pub id: [u8; 32],
    pub original_len: u64,
    /// The game build read from the replay's header, as metadata; 0 if unknown.
    pub build: u32,
    #[br(if(flags & CONTENT != 0))]
    #[bw(assert(content_sha256.is_some() == (flags & CONTENT != 0)))]
    pub content_sha256: Option<[u8; 32]>,
    #[br(if(flags & REFERENCE != 0))]
    #[bw(assert(reference.is_some() == (flags & REFERENCE != 0)))]
    pub reference: Option<[u8; 32]>,
    /// Length of the decompressed body.
    pub body_len: u64,
    /// Length of the zstd data after this header.
    pub data_len: u64,
}

impl FrameHeader {
    /// Reads and checks a frame header from the start of `bytes`, returning it
    /// and its length.
    pub(crate) fn parse(bytes: &[u8]) -> Result<(Self, usize), Error> {
        let mut reader = NoSeek::new(Cursor::new(bytes));
        let header = Self::read(&mut reader).map_err(|e| match crate::without_rewinds(e) {
            binrw::Error::BadMagic { .. } => Error::BadMagic,
            e => Error::from_binrw(e),
        })?;
        if header.version != FRAME_VERSION {
            return Err(Error::UnsupportedVersion(header.version));
        }
        if header.flags & !(REFERENCE | CONTENT) != 0 {
            return Err(Error::UnsupportedFlags(header.flags));
        }
        let len = usize::try_from(reader.into_inner().position()).map_err(|_| Error::Truncated)?;
        let check = bytes.get(len..len + CHECK_LEN).ok_or(Error::Truncated)?;
        if check != header_check(&bytes[..len]) {
            return Err(Error::Malformed("frame header check failed"));
        }
        Ok((header, len + CHECK_LEN))
    }

    pub(crate) fn info(&self, header_len: usize) -> FrameInfo {
        FrameInfo {
            id: FrameId(self.id),
            original_len: self.original_len,
            build: (self.build != 0).then_some(self.build),
            reference: self.reference.map(FrameId),
            exact: self.content_sha256.is_none(),
            len: header_len as u64 + self.data_len,
        }
    }
}

/// A frame's id: the SHA-256 of its original replay, shown as hex.
#[derive(Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct FrameId(pub [u8; 32]);

impl FrameId {
    /// The id of `replay`: its SHA-256.
    pub fn of(replay: &[u8]) -> Self {
        Self(Sha256::digest(replay).into())
    }
}

impl fmt::Display for FrameId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&crate::hex(&self.0))
    }
}

impl fmt::Debug for FrameId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "FrameId({self})")
    }
}

impl FromStr for FrameId {
    type Err = Error;

    /// Parses 64 hex digits.
    fn from_str(s: &str) -> Result<Self, Error> {
        let bytes = s.as_bytes();
        if bytes.len() != 64 {
            return Err(Error::Malformed("a frame id is 64 hex digits"));
        }
        let mut id = [0; 32];
        for (out, pair) in id.iter_mut().zip(bytes.as_chunks::<2>().0) {
            let pair = std::str::from_utf8(pair).map_err(|_| Error::Malformed("not hex"))?;
            *out = u8::from_str_radix(pair, 16).map_err(|_| Error::Malformed("not hex"))?;
        }
        Ok(Self(id))
    }
}

/// What a frame's header says, read without decompressing it.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct FrameInfo {
    /// The frame's id: the SHA-256 of the original replay.
    pub id: FrameId,
    /// Length of the original replay in bytes.
    pub original_len: u64,
    /// The game build, as metadata (see [`replay_build`]).
    pub build: Option<u32>,
    /// The anchor this frame was compressed against; decoding needs it. A
    /// frame without one can serve as an anchor itself.
    pub reference: Option<FrameId>,
    /// Whether decoding gives the original bytes, rather than the same
    /// content (see [`HeaderMode::Redeflate`]).
    pub exact: bool,
    /// Length of the whole frame in bytes.
    pub len: u64,
}

/// Settings for frames and archives.
///
/// Start from [`ArchiveOptions::default`] and adjust with the `with_*`
/// methods; fields may be added in future versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct ArchiveOptions {
    /// How chapter headers are stored. Defaults to [`HeaderMode::Redeflate`]:
    /// smaller and faster to encode; replays decode to the same content.
    pub headers: HeaderMode,
    /// zstd level, 1–22 (default 19).
    pub level: i32,
    /// zstd match-finder search depth (`searchLog`), or `None` for the level's
    /// default. Only changes how hard the encoder looks, not the format.
    pub search_log: Option<u32>,
}

impl Default for ArchiveOptions {
    fn default() -> Self {
        Self {
            headers: HeaderMode::Redeflate,
            level: 19,
            search_log: None,
        }
    }
}

impl ArchiveOptions {
    /// Sets how chapter headers are stored.
    #[must_use]
    pub fn with_headers(mut self, headers: HeaderMode) -> Self {
        self.headers = headers;
        self
    }

    /// Sets the zstd level.
    #[must_use]
    pub fn with_level(mut self, level: i32) -> Self {
        self.level = level;
        self
    }

    /// Sets the zstd search depth (`searchLog`); `None` keeps the level's.
    #[must_use]
    pub fn with_search_log(mut self, search_log: Option<u32>) -> Self {
        self.search_log = search_log;
        self
    }
}

/// The decoded body of an anchor: a frame stored without a reference, which
/// other frames are compressed against. Cheap to clone.
#[derive(Clone)]
pub struct Anchor {
    id: FrameId,
    body: Arc<[u8]>,
}

impl Anchor {
    /// The anchor frame's id.
    pub fn id(&self) -> FrameId {
        self.id
    }

    /// The decompressed body used as the zstd prefix, for benchmarks.
    #[doc(hidden)]
    pub fn body(&self) -> &[u8] {
        &self.body
    }
}

impl fmt::Debug for Anchor {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Anchor")
            .field("id", &self.id)
            .field("body_len", &self.body.len())
            .finish()
    }
}

/// An encoded frame.
#[derive(Debug, Clone)]
pub struct Frame {
    bytes: Vec<u8>,
    info: FrameInfo,
    /// Kept so an anchor frame can serve as a reference without decoding it.
    body: Arc<[u8]>,
}

impl Frame {
    /// The frame's bytes, to store.
    pub fn bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The frame's bytes, to store.
    pub fn into_bytes(self) -> Vec<u8> {
        self.bytes
    }

    /// What the frame's header says.
    pub fn info(&self) -> &FrameInfo {
        &self.info
    }

    /// This frame as an anchor for other frames, without decoding it again;
    /// `None` if it has a reference itself (anchors are never chained, so a
    /// read takes at most two frame decodes).
    pub fn anchor(&self) -> Option<Anchor> {
        self.info.reference.is_none().then(|| Anchor {
            id: self.info.id,
            body: Arc::clone(&self.body),
        })
    }
}

/// The game build in the replay's first chapter header, or `None` if it
/// cannot be read. Replays of nearby builds share the most data, so this can
/// help choose an anchor.
pub fn replay_build(replay: &[u8]) -> Option<u32> {
    let header_end = usize::try_from(u32::from_le_bytes(*replay.first_chunk::<4>()?)).ok()?;
    let plain = header::inflate_prefix(replay.get(8..header_end)?, 20)?;
    let build = u32::from_le_bytes(plain[16..20].try_into().ok()?);
    (build != 0).then_some(build)
}

/// Whether a replay makes a good anchor: one chapter that parses completely,
/// with a header that inflates. Any frame stored alone works as an anchor,
/// but an odd replay (a restored game, a damaged file) shares less with
/// typical replays.
pub fn is_good_anchor(replay: &[u8]) -> bool {
    let parsed = replay::parse(replay);
    parsed.trailing.is_empty()
        && matches!(parsed.chapters.as_slice(),
            [chapter] if chapter.tail.is_empty()
                && chapter.commands.last().is_some_and(|c| c.kind == replay::CommandKind::End)
                && header::inflate_plain(chapter.zheader).is_some())
}

/// Encodes a replay as a frame, compressed against `reference` if given.
///
/// Any anchor works; one similar to the replay (for example of the same or a
/// nearby game build) compresses best. A frame encoded without a reference
/// can serve as an anchor ([`Frame::anchor`]).
///
/// # Errors
///
/// Returns [`Error::Io`] if zstd rejects the level, or [`Error::Binary`] if
/// a stream exceeds 4 GiB.
pub fn encode_frame(
    replay: &[u8],
    options: &ArchiveOptions,
    reference: Option<&Anchor>,
) -> Result<Frame, Error> {
    // One parse and one inflate of each header serve the body, the content
    // hash and the build.
    let parsed = replay::parse(replay);
    let transposed =
        crate::transpose::transpose(&parsed, &Options::default().with_headers(options.headers));
    let plain = |i: usize| match &transposed.chapters[i].header {
        StoredHeader::Plain(plain) => Some(&plain.bytes[..]),
        _ => None,
    };
    let content = (options.headers == HeaderMode::Redeflate)
        .then(|| crate::content_sha256_of(&parsed, |i, _| plain(i).map(Cow::Borrowed)));
    let build = match transposed.chapters.first().and_then(|_| plain(0)) {
        Some(plain) => plain
            .get(16..20)
            .map(|b| u32::from_le_bytes(b.try_into().expect("4 bytes")))
            .filter(|&b| b != 0),
        None => replay_build(replay),
    };
    let body = crate::body_bytes(&transposed, replay.len())?;
    // Before the copy into the Arc: the body and its serialization are each the
    // size of the inflated replay.
    drop(transposed);
    let body: Arc<[u8]> = body.into();
    let prefix = reference.map(|a| Arc::clone(&a.body));
    let data = codec::compress_with_anchor(&body, prefix, options.level, options.search_log)?;

    let flags = if reference.is_some() { REFERENCE } else { 0 }
        | if content.is_some() { CONTENT } else { 0 };
    let header = FrameHeader {
        version: FRAME_VERSION,
        flags,
        id: FrameId::of(replay).0,
        original_len: replay.len() as u64,
        build: build.unwrap_or(0),
        content_sha256: content,
        reference: reference.map(|a| a.id.0),
        body_len: body.len() as u64,
        data_len: data.len() as u64,
    };
    let mut out = NoSeek::new(Vec::with_capacity(MAX_HEADER_LEN + data.len()));
    header.write(&mut out).map_err(Error::from_binrw)?;
    let mut bytes = out.into_inner();
    let check = header_check(&bytes);
    bytes.extend_from_slice(&check);
    let info = header.info(bytes.len());
    bytes.extend_from_slice(&data);
    Ok(Frame { bytes, info, body })
}

/// Reads a frame's header without decompressing it. `bytes` needs to hold
/// only the header: at most [`MAX_FRAME_HEADER_LEN`](super::MAX_FRAME_HEADER_LEN) bytes.
///
/// # Errors
///
/// Returns [`Error::BadMagic`] if `bytes` is not a frame, or
/// [`Error::Truncated`] if it ends inside the header.
pub fn read_frame_info(bytes: &[u8]) -> Result<FrameInfo, Error> {
    let (header, len) = FrameHeader::parse(bytes)?;
    Ok(header.info(len))
}

/// Splits a whole frame into its header and its decompressed body.
fn frame_body(frame: &[u8], anchor: Option<&Anchor>) -> Result<(FrameHeader, Vec<u8>), Error> {
    let (header, header_len) = FrameHeader::parse(frame)?;
    let expected = header.reference.map(FrameId);
    if expected != anchor.map(|a| a.id) && expected.is_some() {
        return Err(Error::WrongReference {
            expected: expected.map(|id| id.to_string()).unwrap_or_default(),
            actual: anchor.map(|a| a.id.to_string()),
        });
    }
    let data_len = usize::try_from(header.data_len).map_err(|_| Error::Truncated)?;
    let data = frame
        .get(header_len..)
        .and_then(|rest| rest.get(..data_len))
        .ok_or(Error::Truncated)?;
    let prefix = match (expected, anchor) {
        (Some(_), Some(a)) => &a.body[..],
        _ => &[],
    };
    let body = codec::decompress_with_prefix(data, prefix, header.body_len)?;
    Ok((header, body))
}

fn rebuild(header: &FrameHeader, body: &[u8]) -> Result<Vec<u8>, Error> {
    let name = FrameId(header.id).to_string();
    crate::rebuild(
        body,
        &Expected {
            name: &name,
            sha256: &header.id,
            original_len: header.original_len,
            content_sha256: header.content_sha256.as_ref(),
        },
    )
}

/// Decodes a frame and verifies the replay against the frame's hashes.
///
/// A frame with a [`FrameInfo::reference`] needs that anchor (see
/// [`decode_anchor`]); other frames ignore `anchor`.
///
/// # Errors
///
/// Returns [`Error::WrongReference`] if the frame needs a different anchor,
/// and otherwise the errors of [`crate::decode`].
pub fn decode_frame(frame: &[u8], anchor: Option<&Anchor>) -> Result<Vec<u8>, Error> {
    let (header, body) = frame_body(frame, anchor)?;
    rebuild(&header, &body)
}

/// Decodes a frame stored without a reference into the anchor that frames
/// compressed against it need, verifying it like [`decode_frame`].
///
/// # Errors
///
/// Returns [`Error::NotAnAnchor`] if the frame has a reference, and
/// otherwise the errors of [`decode_frame`].
pub fn decode_anchor(frame: &[u8]) -> Result<Anchor, Error> {
    let (header, _) = FrameHeader::parse(frame)?;
    if header.reference.is_some() {
        return Err(Error::NotAnAnchor(FrameId(header.id).to_string()));
    }
    let (header, body) = frame_body(frame, None)?;
    rebuild(&header, &body)?;
    Ok(Anchor {
        id: FrameId(header.id),
        body: body.into(),
    })
}
