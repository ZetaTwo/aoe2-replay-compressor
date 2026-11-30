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

#[cfg(test)]
mod tests {
    use super::*;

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
