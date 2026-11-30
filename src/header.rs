//! Lossless inflation of chapter headers using preflate.
//!
//! The game stores each chapter header as raw deflate, which general-purpose
//! compressors cannot shrink further. Preflate splits a deflate stream into its
//! plain text and a small corrections blob from which the exact original bytes
//! can be recreated, so the plain text can be compressed with zstd instead.

use std::borrow::Cow;

use preflate_rs::{PreflateConfig, preflate_whole_deflate_stream, recreate_whole_deflate_stream};
use tracing::{debug, warn};

use crate::Error;
use crate::container::{Blob, StoredHeader};

/// Stores a header inflated if preflate can recreate it exactly, otherwise raw.
pub fn store(zheader: &[u8]) -> StoredHeader {
    match inflate(zheader) {
        Ok(Some(header)) => header,
        Ok(None) => StoredHeader::Raw(zheader.into()),
        Err(error) => {
            warn!(%error, "cannot inflate chapter header; storing it raw");
            StoredHeader::Raw(zheader.into())
        }
    }
}

/// Recreates the original header bytes.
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
    }
}

/// Returns the inflated header, or `None` if the stream is not exactly one
/// deflate stream that preflate recreates bit for bit.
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
        let stored = store(&zheader);
        let StoredHeader::Inflated { plain: p, .. } = &stored else {
            panic!("expected an inflated header");
        };
        assert_eq!(p.bytes, plain);
        assert_eq!(restore(&stored).unwrap(), zheader);
    }

    #[test]
    fn keeps_non_deflate_raw() {
        let stored = store(b"\xffnot deflate at all");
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
        let stored = store(&zheader);
        assert!(matches!(stored, StoredHeader::Raw(_)));
        assert_eq!(restore(&stored).unwrap(), zheader);
    }
}
