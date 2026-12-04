//! Conversion between a parsed replay and the container [`Body`].
//!
//! With the `transpose` feature, commands are split into a type stream plus one
//! payload stream per kind (delta-encoded with the `delta` feature). Without
//! it, each chapter's commands are stored as one raw block. Decoding handles
//! both layouts regardless of features.

use std::borrow::Cow;

use rayon::prelude::*;

use crate::container::{Body, ChapterMeta, StoredHeader, Stream};
use crate::replay::{Chapter, CommandKind, END_MARKER, Replay};
use crate::{Error, Options, delta, header};

/// Builds the container body for a replay.
///
/// Chapter headers are stored as `options.headers` asks.
pub fn transpose(replay: &Replay<'_>, options: &Options) -> Body {
    let headers: Vec<StoredHeader> = replay
        .chapters
        .par_iter()
        .map(|c| header::store(c.zheader, options.headers))
        .collect();

    let (chapters, types, streams) = if cfg!(feature = "transpose") {
        split_commands(replay, headers)
    } else {
        keep_commands(replay, headers)
    };

    Body {
        chapters,
        trailing: replay.trailing.into(),
        types: types.into(),
        streams,
    }
}

type Parts = (Vec<ChapterMeta>, Vec<u8>, Vec<Stream>);

fn chapter_meta(
    chapter: &Chapter<'_>,
    header: StoredHeader,
    n_commands: usize,
    tail: Vec<u8>,
) -> ChapterMeta {
    ChapterMeta {
        header_end: chapter.header_end,
        next_chapter: chapter.next_chapter,
        header,
        n_commands: u32::try_from(n_commands)
            .expect("commands are at least 4 bytes and chapters use u32 offsets"),
        tail: tail.into(),
    }
}

/// Stores each chapter's commands, in their original encoding, as its tail.
fn keep_commands(replay: &Replay<'_>, headers: Vec<StoredHeader>) -> Parts {
    let chapters = replay
        .chapters
        .iter()
        .zip(headers)
        .map(|(chapter, header)| {
            let mut raw = Vec::new();
            for command in &chapter.commands {
                match command.kind.type_word() {
                    None => raw.extend_from_slice(&END_MARKER),
                    Some(word) => {
                        raw.extend_from_slice(&word.to_le_bytes());
                        raw.extend_from_slice(command.payload);
                    }
                }
            }
            raw.extend_from_slice(chapter.tail);
            chapter_meta(chapter, header, 0, raw)
        })
        .collect();
    (chapters, Vec::new(), Vec::new())
}

/// Splits the commands into a type stream and one payload stream per kind.
fn split_commands(replay: &Replay<'_>, headers: Vec<StoredHeader>) -> Parts {
    let n_commands = replay.chapters.iter().map(|c| c.commands.len()).sum();
    let mut types = Vec::with_capacity(n_commands);
    let mut streams: [Vec<u8>; CommandKind::ALL.len()] = Default::default();
    let mut chapters = Vec::with_capacity(replay.chapters.len());

    for (chapter, header) in replay.chapters.iter().zip(headers) {
        for command in &chapter.commands {
            types.push(command.kind.to_byte());
            streams[command.kind.index()].extend_from_slice(command.payload);
        }
        chapters.push(chapter_meta(
            chapter,
            header,
            chapter.commands.len(),
            chapter.tail.to_vec(),
        ));
    }

    let streams = CommandKind::ALL
        .into_iter()
        .zip(streams)
        .filter(|(_, data)| !data.is_empty())
        .map(|(kind, data)| {
            let (transform, data) = transform_stream(kind, data);
            Stream {
                kind,
                transform,
                data: data.into(),
            }
        })
        .collect();
    (chapters, types, streams)
}

#[cfg(feature = "delta")]
fn transform_stream(kind: CommandKind, data: Vec<u8>) -> (delta::Transform, Vec<u8>) {
    delta::forward(kind, &data)
}

#[cfg(not(feature = "delta"))]
fn transform_stream(_kind: CommandKind, data: Vec<u8>) -> (delta::Transform, Vec<u8>) {
    (delta::Transform::Raw, data)
}

/// Rebuilds the replay bytes from a transposed body.
///
/// The result is the original replay unless a header is stored as
/// [`StoredHeader::Plain`]. Such headers are deflated again, so their length
/// changes, and every chapter's offsets are recomputed from the new layout.
///
/// # Errors
///
/// Returns [`Error::Malformed`] or [`Error::Truncated`] if the streams are
/// inconsistent with each other.
pub fn untranspose(body: &Body) -> Result<Vec<u8>, Error> {
    let mut decoded: [Vec<u8>; CommandKind::ALL.len()] = Default::default();
    for stream in &body.streams {
        decoded[stream.kind.index()] =
            delta::inverse(stream.kind, stream.transform, &stream.data.bytes)?;
    }
    let mut streams: [&[u8]; CommandKind::ALL.len()] = decoded.each_ref().map(Vec::as_slice);

    let headers = body
        .chapters
        .par_iter()
        .map(|c| header::restore(&c.header))
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(body_size_hint(body, &headers));
    let mut types = body.types.bytes.iter();
    let relayout = body
        .chapters
        .iter()
        .any(|c| matches!(c.header, StoredHeader::Plain(_)));
    for (chapter, zheader) in body.chapters.iter().zip(&headers) {
        let start = out.len();
        out.extend_from_slice(&chapter.header_end.to_le_bytes());
        out.extend_from_slice(&chapter.next_chapter.to_le_bytes());
        out.extend_from_slice(zheader);
        for _ in 0..chapter.n_commands {
            let byte = types
                .next()
                .ok_or(Error::Malformed("type stream too short"))?;
            let kind =
                CommandKind::from_byte(*byte).ok_or(Error::Malformed("unknown command kind"))?;
            let Some(word) = kind.type_word() else {
                out.extend_from_slice(&END_MARKER);
                continue;
            };
            let stream = &mut streams[kind.index()];
            let len = kind.payload_len(stream)?;
            let (payload, rest) = stream.split_at(len);
            out.extend_from_slice(&word.to_le_bytes());
            out.extend_from_slice(payload);
            *stream = rest;
        }
        out.extend_from_slice(&chapter.tail.bytes);
        if relayout {
            let offset =
                |n: usize| u32::try_from(n).map_err(|_| Error::Malformed("replay exceeds 4 GiB"));
            let header_end = offset(start + 8 + zheader.len())?;
            // 0 marks the last chapter; otherwise the next one starts here.
            let next_chapter = match chapter.next_chapter {
                0 => 0,
                _ => offset(out.len())?,
            };
            out[start..start + 4].copy_from_slice(&header_end.to_le_bytes());
            out[start + 4..start + 8].copy_from_slice(&next_chapter.to_le_bytes());
        }
    }
    out.extend_from_slice(&body.trailing.bytes);

    if types.next().is_some() {
        return Err(Error::Malformed("type stream too long"));
    }
    if streams.iter().any(|s| !s.is_empty()) {
        return Err(Error::Malformed("payload stream not fully consumed"));
    }
    Ok(out)
}

fn body_size_hint(body: &Body, headers: &[Cow<'_, [u8]>]) -> usize {
    let payloads: usize = body.streams.iter().map(|s| s.data.bytes.len()).sum();
    let chapters: usize = body
        .chapters
        .iter()
        .zip(headers)
        .map(|(c, h)| 8 + h.len() + c.tail.bytes.len())
        .sum();
    payloads + chapters + body.trailing.bytes.len() + 4 * body.types.bytes.len()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::{self, tests::*};

    const RAW: Options = Options {
        compression: crate::Compression::Zstd {
            level: 3,
            long_window: false,
        },
        headers: crate::HeaderMode::Raw,
    };

    #[test]
    fn round_trips_all_kinds_over_chapters() {
        let file = build_replay(&[
            (b"first", [chat(b"hi"), action(&[1, 2], 9)].concat()),
            (b"second", later_kinds()),
        ]);
        let body = transpose(&replay::parse(&file), &RAW);
        assert_eq!(untranspose(&body).unwrap(), file);
    }

    #[test]
    fn layout_follows_features() {
        let commands = [all_kinds(), later_kinds(), later_kinds()].concat();
        let file = build_replay(&[(b"h", commands.clone())]);
        let body = transpose(&replay::parse(&file), &RAW);
        if cfg!(feature = "transpose") {
            assert_eq!(body.types.bytes.len(), 25);
            assert!(body.chapters[0].tail.bytes.is_empty());
        } else {
            assert!(body.types.bytes.is_empty() && body.streams.is_empty());
            assert_eq!(body.chapters[0].tail.bytes.len(), commands.len());
        }
        let transformed = body
            .streams
            .iter()
            .any(|s| s.transform != delta::Transform::Raw);
        assert_eq!(transformed, cfg!(feature = "delta"));
    }

    #[test]
    fn round_trips_tails_and_trailing() {
        let mut file = build_replay(&[(b"h", [chat(b"x"), vec![9, 9, 9]].concat())]);
        let parsed = replay::parse(&file);
        assert_eq!(parsed.chapters[0].tail, [9, 9, 9]);
        assert_eq!(untranspose(&transpose(&parsed, &RAW)).unwrap(), file);

        file.truncate(3);
        assert_eq!(
            untranspose(&transpose(&replay::parse(&file), &RAW)).unwrap(),
            file
        );
    }

    #[test]
    #[cfg(feature = "transpose")]
    fn rejects_inconsistent_streams() {
        let file = build_replay(&[(b"h", all_kinds())]);
        let mut body = transpose(&replay::parse(&file), &RAW);
        body.types.bytes.push(CommandKind::Sync.to_byte());
        assert!(untranspose(&body).is_err());

        let mut body = transpose(&replay::parse(&file), &RAW);
        body.streams[0].data.bytes.push(0);
        assert!(untranspose(&body).is_err());
    }
}
