//! Inflation of chapter headers.
//!
//! The game stores each chapter header as raw deflate, which general-purpose
//! compressors cannot shrink further, so headers are stored inflated:
//!
//! - [`HeaderMode::Preflate`]: preflate splits the deflate stream into its
//!   plain text and a corrections blob from which the exact original bytes
//!   can be recreated.
//! - [`HeaderMode::Redeflate`]: only the plain text is kept and decoding
//!   deflates it again. The output differs from the original but holds the
//!   same header content.

use std::borrow::Cow;
use std::io::Write;

use flate2::{Decompress, FlushDecompress, Status};
use preflate_rs::{PreflateConfig, preflate_whole_deflate_stream, recreate_whole_deflate_stream};
use tracing::{debug, warn};

use crate::container::{Blob, StoredHeader};
use crate::{Error, HeaderMode};

/// Deflate level used when re-deflating headers on decode.
const REDEFLATE_LEVEL: u32 = 6;

/// Stores a header as `mode` asks where that is possible, otherwise raw.
pub fn store(zheader: &[u8], mode: HeaderMode) -> StoredHeader {
    let stored = match mode {
        HeaderMode::Raw => None,
        HeaderMode::Preflate => inflate(zheader).unwrap_or_else(|error| {
            warn!(%error, "cannot inflate chapter header; storing it raw");
            None
        }),
        HeaderMode::Redeflate => {
            inflate_plain(zheader).map(|plain| StoredHeader::Plain(plain.into()))
        }
    };
    stored.unwrap_or_else(|| StoredHeader::Raw(zheader.into()))
}

/// Recreates the header bytes: the original ones, or for
/// [`StoredHeader::Plain`] a new deflate stream of the same content.
///
/// # Errors
///
/// Returns [`Error::Preflate`] if the corrections do not apply to the plain text.
pub fn restore(header: &StoredHeader) -> Result<Cow<'_, [u8]>, Error> {
    match header {
        StoredHeader::Raw(Blob { bytes }) => Ok(Cow::Borrowed(bytes)),
        StoredHeader::Inflated { plain, corrections } => Ok(Cow::Owned(
            recreate_whole_deflate_stream(&plain.bytes, &corrections.bytes)
                .map_err(Error::from_preflate)?,
        )),
        StoredHeader::Plain(plain) => {
            let mut encoder = flate2::write::DeflateEncoder::new(
                Vec::with_capacity(plain.bytes.len() / 3),
                flate2::Compression::new(REDEFLATE_LEVEL),
            );
            encoder.write_all(&plain.bytes)?;
            Ok(Cow::Owned(encoder.finish()?))
        }
    }
}

/// Inflates `zheader` if it is exactly one complete raw-deflate stream.
pub fn inflate_plain(zheader: &[u8]) -> Option<Vec<u8>> {
    let mut inflater = Decompress::new(false);
    let mut plain = Vec::with_capacity(zheader.len().saturating_mul(4).max(1024));
    loop {
        if plain.len() == plain.capacity() {
            plain.reserve(plain.len());
        }
        let (read, written) = (inflater.total_in(), inflater.total_out());
        let consumed = usize::try_from(read).ok()?;
        let status = inflater
            .decompress_vec(&zheader[consumed..], &mut plain, FlushDecompress::None)
            .ok()?;
        if status == Status::StreamEnd {
            break;
        }
        if inflater.total_in() == read && inflater.total_out() == written {
            // No progress despite free output space: the stream is truncated.
            return None;
        }
    }
    if usize::try_from(inflater.total_in()).ok()? != zheader.len() {
        debug!("header has data after its deflate stream");
        return None;
    }
    Some(plain)
}

/// The first `n` inflated bytes of a raw-deflate header, without inflating
/// the rest.
pub fn inflate_prefix(zheader: &[u8], n: usize) -> Option<Vec<u8>> {
    let mut inflater = Decompress::new(false);
    let mut plain = Vec::with_capacity(n);
    while plain.len() < n {
        let consumed = usize::try_from(inflater.total_in()).ok()?;
        let written = inflater.total_out();
        let status = inflater
            .decompress_vec(&zheader[consumed..], &mut plain, FlushDecompress::None)
            .ok()?;
        if status == Status::StreamEnd || inflater.total_out() == written {
            break;
        }
    }
    // The buffer may have room for more than `n`.
    (plain.len() >= n).then(|| {
        plain.truncate(n);
        plain
    })
}

/// Returns the inflated header with preflate corrections, or `None` if the
/// stream is not exactly one deflate stream that preflate recreates bit for bit.
fn inflate(zheader: &[u8]) -> Result<Option<StoredHeader>, Error> {
    let config = PreflateConfig {
        // Checked below against the original bytes instead.
        verify_compression: false,
        ..PreflateConfig::default()
    };
    let (result, plain) =
        preflate_whole_deflate_stream(zheader, &config).map_err(Error::from_preflate)?;
    if result.compressed_size != zheader.len() {
        debug!(
            consumed = result.compressed_size,
            len = zheader.len(),
            "header has data after its deflate stream; storing it raw"
        );
        return Ok(None);
    }
    let plain = plain.text().to_vec();
    if recreate_whole_deflate_stream(&plain, &result.corrections).map_err(Error::from_preflate)?
        != zheader
    {
        warn!("preflate did not recreate the header exactly; storing it raw");
        return Ok(None);
    }
    debug!(
        deflated = zheader.len(),
        plain = plain.len(),
        corrections = result.corrections.len(),
        "inflated chapter header"
    );
    Ok(Some(StoredHeader::Inflated {
        plain: plain.into(),
        corrections: result.corrections.into(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn deflate_raw(data: &[u8]) -> Vec<u8> {
        use std::io::Write;
        let mut encoder =
            flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::new(6));
        encoder.write_all(data).unwrap();
        encoder.finish().unwrap()
    }

    #[test]
    fn inflates_and_restores_deflate() {
        let plain: Vec<u8> = (0..20_000u32)
            .flat_map(|i| (i % 251).to_le_bytes())
            .collect();
        let zheader = deflate_raw(&plain);
        let stored = store(&zheader, HeaderMode::Preflate);
        let StoredHeader::Inflated { plain: p, .. } = &stored else {
            panic!("expected an inflated header");
        };
        assert_eq!(p.bytes, plain);
        assert_eq!(restore(&stored).unwrap(), zheader);
    }

    #[test]
    fn keeps_non_deflate_raw() {
        let stored = store(b"\xffnot deflate at all", HeaderMode::Preflate);
        assert_eq!(
            stored,
            StoredHeader::Raw(b"\xffnot deflate at all".as_slice().into())
        );
        assert_eq!(*restore(&stored).unwrap(), *b"\xffnot deflate at all");
    }

    #[test]
    fn keeps_trailing_garbage_raw() {
        let mut zheader = deflate_raw(b"hello hello hello hello");
        zheader.extend_from_slice(b"junk");
        let stored = store(&zheader, HeaderMode::Preflate);
        assert!(matches!(stored, StoredHeader::Raw(_)));
        assert_eq!(restore(&stored).unwrap(), zheader);
    }

    #[test]
    fn redeflates_to_the_same_content() {
        let plain: Vec<u8> = (0..20_000u32)
            .flat_map(|i| (i % 97).to_le_bytes())
            .collect();
        let zheader = deflate_raw(&plain);
        let stored = store(&zheader, HeaderMode::Redeflate);
        assert_eq!(stored, StoredHeader::Plain(plain.clone().into()));
        assert_eq!(inflate_plain(&restore(&stored).unwrap()).unwrap(), plain);
        assert_eq!(
            store(&zheader, HeaderMode::Raw),
            StoredHeader::Raw(zheader.into())
        );
    }

    #[test]
    fn inflate_plain_needs_one_complete_stream() {
        let zheader = deflate_raw(&[7; 5000]);
        assert_eq!(inflate_plain(&zheader).unwrap(), [7; 5000]);
        assert_eq!(inflate_plain(&deflate_raw(b"")).unwrap(), b"");
        assert!(inflate_plain(&zheader[..zheader.len() - 1]).is_none());
        assert!(inflate_plain(&[zheader.as_slice(), b"junk"].concat()).is_none());
        assert!(inflate_plain(b"\xffnot deflate").is_none());
        let stored = store(b"\xffnot deflate", HeaderMode::Redeflate);
        assert!(matches!(stored, StoredHeader::Raw(_)));
    }
}
