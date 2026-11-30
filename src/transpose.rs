//! Conversion between a parsed replay and the transposed [`Body`].

use rayon::prelude::*;

use crate::container::{Body, ChapterMeta, StoredHeader, Stream};
use crate::replay::{CommandKind, END_MARKER, Replay};
use crate::{Error, header};

/// Splits the replay's commands into a type stream plus one payload stream per kind.
///
/// With `inflate_headers`, chapter headers are inflated with preflate where
/// that is lossless; otherwise they are kept as raw deflate.
pub fn transpose(replay: &Replay<'_>, inflate_headers: bool) -> Body {
    let headers: Vec<StoredHeader> = replay
        .chapters
        .par_iter()
        .map(|c| {
            if inflate_headers {
                header::store(c.zheader)
            } else {
                StoredHeader::Raw(c.zheader.into())
            }
        })
        .collect();

    let n_commands = replay.chapters.iter().map(|c| c.commands.len()).sum();
    let mut types = Vec::with_capacity(n_commands);
    let mut streams: [Vec<u8>; CommandKind::ALL.len()] = Default::default();
    let mut chapters = Vec::with_capacity(replay.chapters.len());

    for (chapter, header) in replay.chapters.iter().zip(headers) {
        for command in &chapter.commands {
            types.push(command.kind.to_byte());
            streams[command.kind.index()].extend_from_slice(command.payload);
        }
        chapters.push(ChapterMeta {
            header_end: chapter.header_end,
            next_chapter: chapter.next_chapter,
            header,
            n_commands: u32::try_from(chapter.commands.len())
                .expect("commands are at least 4 bytes and chapters use u32 offsets"),
            tail: chapter.tail.into(),
        });
    }

    let streams = CommandKind::ALL
        .into_iter()
        .zip(streams)
        .filter(|(_, data)| !data.is_empty())
        .map(|(kind, data)| Stream {
            kind: kind.to_byte(),
            data: data.into(),
        })
        .collect();

    Body {
        chapters,
        trailing: replay.trailing.into(),
        types: types.into(),
        streams,
    }
}

/// Rebuilds the original replay bytes from a transposed body.
///
/// # Errors
///
/// Returns [`Error::Malformed`] or [`Error::Truncated`] if the streams are
/// inconsistent with each other.
pub fn untranspose(body: &Body) -> Result<Vec<u8>, Error> {
    let mut streams: [&[u8]; CommandKind::ALL.len()] = [&[]; CommandKind::ALL.len()];
    for stream in &body.streams {
        let kind =
            CommandKind::from_byte(stream.kind).ok_or(Error::Malformed("unknown stream kind"))?;
        streams[kind.index()] = &stream.data.bytes;
    }

    let headers = body
        .chapters
        .par_iter()
        .map(|c| header::restore(&c.header))
        .collect::<Result<Vec<_>, _>>()?;

    let mut out = Vec::with_capacity(body_size_hint(body, &headers));
    let mut types = body.types.bytes.iter();
    for (chapter, zheader) in body.chapters.iter().zip(&headers) {
        out.extend_from_slice(&chapter.header_end.to_le_bytes());
        out.extend_from_slice(&chapter.next_chapter.to_le_bytes());
        out.extend_from_slice(zheader);
        for _ in 0..chapter.n_commands {
            let byte = types
                .next()
                .ok_or(Error::Malformed("type stream too short"))?;
            let kind =
                CommandKind::from_byte(*byte).ok_or(Error::Malformed("unknown command kind"))?;
            if kind == CommandKind::End {
                out.extend_from_slice(&END_MARKER);
                continue;
            }
            let stream = &mut streams[kind.index()];
            let len = kind.payload_len(stream)?;
            let (payload, rest) = stream.split_at(len);
            out.extend_from_slice(&u32::from(kind.to_byte()).to_le_bytes());
            out.extend_from_slice(payload);
            *stream = rest;
        }
        out.extend_from_slice(&chapter.tail.bytes);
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

fn body_size_hint(body: &Body, headers: &[Vec<u8>]) -> usize {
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

    #[test]
    fn round_trips_all_kinds_over_chapters() {
        let file = build_replay(&[
            (b"first", [chat(b"hi"), action(&[1, 2], 9)].concat()),
            (b"second", all_kinds()),
        ]);
        let body = transpose(&replay::parse(&file), false);
        assert_eq!(body.types.bytes.len(), 10);
        assert_eq!(untranspose(&body).unwrap(), file);
    }

    #[test]
    fn round_trips_tails_and_trailing() {
        let mut file = build_replay(&[(b"h", [chat(b"x"), vec![9, 9, 9]].concat())]);
        let parsed = replay::parse(&file);
        assert_eq!(parsed.chapters[0].tail, [9, 9, 9]);
        assert_eq!(untranspose(&transpose(&parsed, false)).unwrap(), file);

        file.truncate(3);
        assert_eq!(
            untranspose(&transpose(&replay::parse(&file), false)).unwrap(),
            file
        );
    }

    #[test]
    fn rejects_inconsistent_streams() {
        let file = build_replay(&[(b"h", all_kinds())]);
        let mut body = transpose(&replay::parse(&file), false);
        body.types.bytes.push(CommandKind::Sync.to_byte());
        assert!(untranspose(&body).is_err());

        let mut body = transpose(&replay::parse(&file), false);
        body.streams[0].data.bytes.push(0);
        assert!(matches!(
            untranspose(&body),
            Err(Error::Malformed("payload stream not fully consumed"))
        ));
    }
}
