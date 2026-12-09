//! Body compression backends.

use std::io::{Read, Write};

use crate::Error;

/// Largest body that is decompressed, as a guard against decompression bombs.
const MAX_BODY_LEN: u64 = 4 << 30;

/// zstd window used with long-distance matching (128 MiB).
const LONG_WINDOW_LOG: u32 = 27;

/// A compressor and its settings.
///
/// More compressors may be added in future versions.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Compression {
    /// zstd; fast to decode.
    Zstd {
        /// Compression level (1–22).
        level: i32,
        /// Long-distance matching with a 128 MiB window.
        long_window: bool,
    },
    /// xz (LZMA2) with the extreme preset; smaller but slower.
    Xz {
        /// Preset level (0–9).
        level: u32,
    },
}

impl Compression {
    /// The compressor family, as recorded in the file header.
    pub fn codec(self) -> Codec {
        match self {
            Self::Zstd { .. } => Codec::Zstd,
            Self::Xz { .. } => Codec::Xz,
        }
    }
}

/// The compressor family recorded in a file header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum Codec {
    /// zstd (id 0).
    Zstd,
    /// xz (id 1).
    Xz,
}

impl Codec {
    /// The id stored in the file header.
    pub(crate) fn to_byte(self) -> u8 {
        match self {
            Self::Zstd => 0,
            Self::Xz => 1,
        }
    }

    /// Parses the id stored in the file header.
    pub(crate) fn from_byte(id: u8) -> Result<Self, UnknownCodec> {
        match id {
            0 => Ok(Self::Zstd),
            1 => Ok(Self::Xz),
            id => Err(UnknownCodec(id)),
        }
    }

    /// Short lowercase name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Zstd => "zstd",
            Self::Xz => "xz",
        }
    }
}

/// A compressor id that this version does not know.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unknown compressor id {0}")]
pub(crate) struct UnknownCodec(pub(crate) u8);

impl Default for Compression {
    fn default() -> Self {
        Self::Zstd {
            level: 19,
            long_window: true,
        }
    }
}

/// Compresses `data`, appending to `out`.
///
/// # Errors
///
/// Returns [`Error::Io`] if the compressor rejects its settings.
pub fn compress(out: Vec<u8>, data: &[u8], compression: Compression) -> Result<Vec<u8>, Error> {
    match compression {
        Compression::Zstd { level, long_window } => {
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
        Compression::Xz { level } => {
            let preset = level.min(9) | liblzma::stream::PRESET_EXTREME;
            let mut encoder = liblzma::write::XzEncoder::new(out, preset);
            encoder.write_all(data)?;
            Ok(encoder.finish()?)
        }
    }
}

/// Decompresses a body written by [`compress`] with a compressor of `codec`.
///
/// # Errors
///
/// Returns an error if the data is corrupt or larger than 4 GiB.
pub fn decompress(codec: Codec, data: &[u8]) -> Result<Vec<u8>, Error> {
    let mut out = Vec::new();
    match codec {
        Codec::Zstd => {
            // Decompress exactly the size the frame declares, never more.
            let len = zstd::zstd_safe::get_frame_content_size(data)
                .ok()
                .flatten()
                .filter(|&n| n <= MAX_BODY_LEN)
                .ok_or(Error::Malformed("missing or oversized body size"))?;
            let mut decoder = zstd::stream::Decoder::new(data)?;
            decoder.window_log_max(31)?;
            decoder.take(len).read_to_end(&mut out)?;
            if out.len() as u64 != len {
                return Err(Error::Truncated);
            }
        }
        Codec::Xz => {
            let decoder = liblzma::read::XzDecoder::new(data);
            decoder.take(MAX_BODY_LEN + 1).read_to_end(&mut out)?;
            if out.len() as u64 > MAX_BODY_LEN {
                return Err(Error::Malformed("oversized body"));
            }
        }
    }
    Ok(out)
}

/// Converts a zstd error code.
fn zstd_error(code: usize) -> Error {
    Error::Io(std::io::Error::other(zstd::zstd_safe::get_error_name(code)))
}

/// Compresses `data` as one zstd frame (long window, content checksum) that
/// may refer to `prefix`: the same bytes must be given to
/// [`decompress_with_prefix`]. An empty prefix means a standalone frame.
///
/// # Errors
///
/// Returns [`Error::Io`] if zstd rejects the level or the data.
pub fn compress_with_prefix(data: &[u8], prefix: &[u8], level: i32) -> Result<Vec<u8>, Error> {
    compress_with_prefix_search(data, prefix, level, None)
}

/// [`compress_with_prefix`] with the match finder's search depth (zstd's
/// `searchLog`) set instead of the level's default. The decoder does not
/// need to know it.
///
/// # Errors
///
/// Returns [`Error::Io`] if zstd rejects the level, the search log or the data.
pub fn compress_with_prefix_search(
    data: &[u8],
    prefix: &[u8],
    level: i32,
    search_log: Option<u32>,
) -> Result<Vec<u8>, Error> {
    use zstd::zstd_safe::{CCtx, CParameter};
    let mut cctx = CCtx::create();
    for parameter in [
        CParameter::CompressionLevel(level),
        CParameter::WindowLog(LONG_WINDOW_LOG),
        CParameter::EnableLongDistanceMatching(true),
        CParameter::ChecksumFlag(true),
        CParameter::ContentSizeFlag(true),
    ] {
        cctx.set_parameter(parameter).map_err(zstd_error)?;
    }
    if let Some(search_log) = search_log {
        cctx.set_parameter(CParameter::SearchLog(search_log))
            .map_err(zstd_error)?;
    }
    if !prefix.is_empty() {
        cctx.ref_prefix(prefix).map_err(zstd_error)?;
    }
    let mut out = Vec::with_capacity(zstd::zstd_safe::compress_bound(data.len()));
    cctx.compress2(&mut out, data).map_err(zstd_error)?;
    Ok(out)
}

/// Inputs above this get a context that is dropped afterwards: zstd sizes the
/// tables to the input, and keeping those of a 75 MB replay costs ~600 MB per thread.
const KEEP_CONTEXT_MAX_INPUT: usize = 16 << 20;

thread_local! {
    /// One compression context per thread, reused by [`compress_with_anchor`]:
    /// creating one allocates and clears the match tables (hundreds of MB at
    /// level 19 with a 2^27 window).
    static CCTX: std::cell::RefCell<Option<zstd_safe::CCtx<'static>>> =
        const { std::cell::RefCell::new(None) };
}

/// [`compress_with_prefix_search`] with a shared prefix, on this thread's
/// reused compression context.
///
/// # Errors
///
/// Returns [`Error::Io`] if zstd rejects the level, the search log or the data.
pub fn compress_with_anchor(
    data: &[u8],
    prefix: Option<std::sync::Arc<[u8]>>,
    level: i32,
    search_log: Option<u32>,
) -> Result<Vec<u8>, Error> {
    use zstd_safe::{CCtx, CParameter, ResetDirective};
    CCTX.with_borrow_mut(|slot| {
        let cctx = slot.get_or_insert_with(CCtx::create);
        // Also unloads the previous frame's prefix.
        cctx.reset(ResetDirective::SessionAndParameters)
            .map_err(zstd_error)?;
        for parameter in [
            CParameter::CompressionLevel(level),
            CParameter::WindowLog(LONG_WINDOW_LOG),
            CParameter::EnableLongDistanceMatching(true),
            CParameter::ChecksumFlag(true),
            CParameter::ContentSizeFlag(true),
        ] {
            cctx.set_parameter(parameter).map_err(zstd_error)?;
        }
        if let Some(search_log) = search_log {
            cctx.set_parameter(CParameter::SearchLog(search_log))
                .map_err(zstd_error)?;
        }
        if let Some(prefix) = prefix.filter(|p| !p.is_empty()) {
            cctx.set_prefix(prefix).map_err(zstd_error)?;
        }
        let mut out = Vec::with_capacity(zstd::zstd_safe::compress_bound(data.len()));
        let res = cctx.compress2(&mut out, data).map_err(zstd_error);
        if res.is_err() || data.len() > KEEP_CONTEXT_MAX_INPUT {
            // Don't keep a context in an unknown state, or the tables of a rare huge input.
            *slot = None;
        }
        res.map(|_| out)
    })
}

/// Decompresses a frame written by [`compress_with_prefix`] with the same
/// `prefix`, which must hold exactly `len` bytes.
///
/// # Errors
///
/// Returns an error if the frame is corrupt, was compressed against another
/// prefix (its checksum fails), or does not hold `len` bytes.
pub fn decompress_with_prefix(frame: &[u8], prefix: &[u8], len: u64) -> Result<Vec<u8>, Error> {
    use zstd::zstd_safe::{DCtx, DParameter};
    if len > MAX_BODY_LEN
        || zstd::zstd_safe::get_frame_content_size(frame)
            .ok()
            .flatten()
            != Some(len)
    {
        return Err(Error::Malformed("frame size does not match its header"));
    }
    let len = usize::try_from(len).map_err(|_| Error::Malformed("oversized body"))?;
    let mut dctx = DCtx::create();
    dctx.set_parameter(DParameter::WindowLogMax(LONG_WINDOW_LOG))
        .map_err(zstd_error)?;
    if !prefix.is_empty() {
        dctx.ref_prefix(prefix).map_err(zstd_error)?;
    }
    let mut out = Vec::with_capacity(len);
    dctx.decompress(&mut out, frame).map_err(zstd_error)?;
    if out.len() != len {
        return Err(Error::Truncated);
    }
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn prefix_frames_need_their_prefix() {
        let prefix: Vec<u8> = (0..50_000u32)
            .flat_map(|i| (i % 1000).to_le_bytes())
            .collect();
        let data: Vec<u8> = prefix
            .iter()
            .rev()
            .copied()
            .chain(prefix.iter().copied())
            .collect();
        let alone = compress_with_prefix(&data, &[], 3).unwrap();
        let referenced = compress_with_prefix(&data, &prefix, 3).unwrap();
        assert!(referenced.len() < alone.len());
        let len = data.len() as u64;
        assert_eq!(decompress_with_prefix(&alone, &[], len).unwrap(), data);
        assert_eq!(
            decompress_with_prefix(&referenced, &prefix, len).unwrap(),
            data
        );
        let wrong: Vec<u8> = prefix.iter().map(|b| b ^ 1).collect();
        assert!(decompress_with_prefix(&referenced, &wrong, len).is_err());
        assert!(decompress_with_prefix(&alone, &[], len + 1).is_err());
    }

    #[test]
    fn both_backends_round_trip() {
        let data: Vec<u8> = (0..10_000u32).flat_map(|i| (i / 7).to_le_bytes()).collect();
        for compression in [
            Compression::default(),
            Compression::Zstd {
                level: 3,
                long_window: false,
            },
            Compression::Xz { level: 6 },
        ] {
            let packed = compress(b"prefix".to_vec(), &data, compression).unwrap();
            assert_eq!(&packed[..6], b"prefix");
            assert_eq!(decompress(compression.codec(), &packed[6..]).unwrap(), data);
        }
    }

    #[test]
    fn codec_ids_round_trip() {
        for codec in [Codec::Zstd, Codec::Xz] {
            assert_eq!(Codec::from_byte(codec.to_byte()), Ok(codec));
        }
        assert_eq!(Codec::from_byte(7), Err(UnknownCodec(7)));
    }
}
