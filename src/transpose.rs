//! Conversion between a parsed replay and the transposed [`Body`].

use crate::Error;
use crate::container::{Body, ChapterMeta, Stream};
use crate::replay::{CommandKind, END_MARKER, Replay};

/// Splits the replay's commands into a type stream plus one payload stream per kind.
pub fn transpose(replay: &Replay<'_>) -> Body {
    let n_commands = replay.chapters.iter().map(|c| c.commands.len()).sum();
    let mut types = Vec::with_capacity(n_commands);
    let mut streams: [Vec<u8>; CommandKind::ALL.len()] = Default::default();
    let mut chapters = Vec::with_capacity(replay.chapters.len());

    for chapter in &replay.chapters {
        for command in &chapter.commands {
            types.push(command.kind.to_byte());
            streams[command.kind.index()].extend_from_slice(command.payload);
        }
        chapters.push(ChapterMeta {
            header_end: chapter.header_end,
            next_chapter: chapter.next_chapter,
            zheader: chapter.zheader.into(),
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

    let mut out = Vec::with_capacity(body_size_hint(body));
    let mut types = body.types.bytes.iter();
    for chapter in &body.chapters {
        out.extend_from_slice(&chapter.header_end.to_le_bytes());
        out.extend_from_slice(&chapter.next_chapter.to_le_bytes());
        out.extend_from_slice(&chapter.zheader.bytes);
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

fn body_size_hint(body: &Body) -> usize {
    let payloads: usize = body.streams.iter().map(|s| s.data.bytes.len()).sum();
    let chapters: usize = body
        .chapters
        .iter()
        .map(|c| 8 + c.zheader.bytes.len() + c.tail.bytes.len())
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
        let body = transpose(&replay::parse(&file));
        assert_eq!(body.types.bytes.len(), 10);
        assert_eq!(untranspose(&body).unwrap(), file);
    }

    #[test]
    fn round_trips_tails_and_trailing() {
        let mut file = build_replay(&[(b"h", [chat(b"x"), vec![9, 9, 9]].concat())]);
        let parsed = replay::parse(&file);
        assert_eq!(parsed.chapters[0].tail, [9, 9, 9]);
        assert_eq!(untranspose(&transpose(&parsed)).unwrap(), file);

        file.truncate(3);
        assert_eq!(
            untranspose(&transpose(&replay::parse(&file))).unwrap(),
            file
        );
    }

    #[test]
    fn rejects_inconsistent_streams() {
        let file = build_replay(&[(b"h", all_kinds())]);
        let mut body = transpose(&replay::parse(&file));
        body.types.bytes.push(CommandKind::Sync.to_byte());
        assert!(untranspose(&body).is_err());

        let mut body = transpose(&replay::parse(&file));
        body.streams[0].data.bytes.push(0);
        assert!(matches!(
            untranspose(&body),
            Err(Error::Malformed("payload stream not fully consumed"))
        ));
    }
}
