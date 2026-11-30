//! Parsing of the original `.aoe2record` layout into chapters and framed commands.
//!
//! Each command is split into its type and its raw payload bytes; typed
//! payloads are in [`crate::commands`]. Framing only skips
//! over bytes, so untrusted length fields never cause allocations. Anything
//! that cannot be framed is kept verbatim as a tail.

use binrw::io::Cursor;
use binrw::{BinRead, binread};
use tracing::warn;

use crate::Error;

/// Marker that terminates a replay, stored as a pseudo-command.
pub const END_MARKER: [u8; 8] = [0xCE, 0xA4, 0x59, 0xB1, 0x05, 0xDB, 0x7B, 0x43];

/// The kind of a command in the operation stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum CommandKind {
    /// Type 0: sync checksum block.
    Checksum,
    /// Type 1: player action.
    Action,
    /// Type 2: game time advance.
    Sync,
    /// Type 3: camera position.
    Viewlock,
    /// Type 4: chat message.
    Chat,
    /// Type 5: pre-game settings.
    PreGame,
    /// Type 6: post-game summary.
    PostGame,
    /// The end-of-replay marker; has no type word and no payload.
    End,
}

impl CommandKind {
    /// All kinds, in stream order.
    pub const ALL: [Self; 8] = [
        Self::Checksum,
        Self::Action,
        Self::Sync,
        Self::Viewlock,
        Self::Chat,
        Self::PreGame,
        Self::PostGame,
        Self::End,
    ];

    /// Maps the u32 type word of a regular command to its kind.
    pub fn from_type(ty: u32) -> Option<Self> {
        Self::ALL
            .get(usize::try_from(ty).ok()?)
            .copied()
            .filter(|k| *k != Self::End)
    }

    /// Maps a byte from the re-encoded type stream to its kind.
    pub fn from_byte(b: u8) -> Option<Self> {
        match b {
            0xFF => Some(Self::End),
            _ => Self::from_type(u32::from(b)),
        }
    }

    /// The byte stored in the re-encoded type stream.
    pub fn to_byte(self) -> u8 {
        match self {
            Self::End => 0xFF,
            k => k as u8,
        }
    }

    /// Index into per-kind tables.
    pub fn index(self) -> usize {
        self as usize
    }

    /// Short human-readable name.
    pub fn name(self) -> &'static str {
        match self {
            Self::Checksum => "checksum",
            Self::Action => "action",
            Self::Sync => "sync",
            Self::Viewlock => "viewlock",
            Self::Chat => "chat",
            Self::PreGame => "pregame",
            Self::PostGame => "postgame",
            Self::End => "end",
        }
    }

    /// Length of the payload of this kind at the start of `data`.
    ///
    /// # Errors
    ///
    /// Returns an error if `data` is too short or the framing cannot be read.
    pub fn payload_len(self, data: &[u8]) -> Result<usize, Error> {
        let fixed = |n: usize| {
            if data.len() >= n {
                Ok(n)
            } else {
                Err(Error::Truncated)
            }
        };
        match self {
            Self::Checksum => fixed(356),
            Self::Action => framed_len::<ActionFrame>(data),
            Self::Sync => fixed(4),
            Self::Viewlock => fixed(12),
            Self::Chat => framed_len::<ChatFrame>(data),
            Self::PreGame => fixed(28),
            Self::PostGame => framed_len::<PostGameFrame>(data),
            Self::End => Ok(0),
        }
    }
}

/// `u32 len`, `len` bytes of action data, `u32 world_time`.
#[binread]
#[br(little)]
struct ActionFrame {
    #[br(temp)]
    len: u32,
    #[br(pad_before = len)]
    _world_time: u32,
}

/// `u32 padding`, `u32 len`, `len` bytes of text.
#[binread]
#[br(little)]
struct ChatFrame {
    _padding: u32,
    #[br(temp)]
    len: u32,
    #[br(pad_before = len)]
    _text: (),
}

/// Game length and two unknowns, leaderboards, then four unknown u32s.
#[binread]
#[br(little)]
struct PostGameFrame {
    _header: [u32; 3],
    #[br(temp)]
    count: u32,
    #[br(parse_with = skip_leaderboards, args(count))]
    _leaderboards: (),
    _trailer: [u32; 4],
}

/// `u32 id`, two flag bytes, `u32 players`, then 12 bytes per player.
#[binread]
#[br(little)]
struct LeaderboardFrame {
    _id: u32,
    _flags: [u8; 2],
    #[br(temp)]
    players: u32,
    #[br(pad_before = u64::from(players) * 12)]
    _players: (),
}

#[binrw::parser(reader, endian)]
fn skip_leaderboards(count: u32) -> binrw::BinResult<()> {
    for _ in 0..count {
        LeaderboardFrame::read_options(reader, endian, ())?;
    }
    Ok(())
}

fn framed_len<T>(data: &[u8]) -> Result<usize, Error>
where
    T: for<'a> BinRead<Args<'a> = ()>,
{
    let mut cursor = Cursor::new(data);
    T::read_le(&mut cursor).map_err(|e| {
        if e.is_eof() {
            Error::Truncated
        } else {
            e.into()
        }
    })?;
    // Padding seeks without reading, so the cursor may have moved past the end.
    match usize::try_from(cursor.position()) {
        Ok(n) if n <= data.len() => Ok(n),
        _ => Err(Error::Truncated),
    }
}

/// The two offsets at the start of every chapter.
#[binread]
#[br(little)]
struct ChapterPrefix {
    header_end: u32,
    next_chapter: u32,
}

/// A parsed replay. Concatenating its parts reproduces the original file.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Replay<'a> {
    /// Chapters in file order.
    pub chapters: Vec<Chapter<'a>>,
    /// Bytes after the last parseable chapter (normally empty).
    pub trailing: &'a [u8],
}

/// One chapter: offsets, compressed header and its commands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chapter<'a> {
    /// Absolute offset where the compressed header ends.
    pub header_end: u32,
    /// Absolute offset of the next chapter, or 0 for the last one.
    pub next_chapter: u32,
    /// The raw-deflate header bytes.
    pub zheader: &'a [u8],
    /// Commands in order.
    pub commands: Vec<Command<'a>>,
    /// Bytes after the last command that could be framed (normally empty).
    pub tail: &'a [u8],
}

/// A single command with its type word stripped.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Command<'a> {
    /// The command kind.
    pub kind: CommandKind,
    /// Payload bytes following the u32 type word (empty for [`CommandKind::End`]).
    pub payload: &'a [u8],
}

impl Command<'_> {
    /// Size of this command in the original file.
    pub fn original_len(&self) -> usize {
        match self.kind {
            CommandKind::End => END_MARKER.len(),
            _ => 4 + self.payload.len(),
        }
    }
}

/// Parses a replay. Never fails: unparseable parts are kept as raw bytes.
pub fn parse(data: &[u8]) -> Replay<'_> {
    let mut chapters = Vec::new();
    let mut pos = 0;
    while pos < data.len() {
        let Some((chapter, end)) = parse_chapter(data, pos) else {
            warn!(
                offset = pos,
                "unparseable chapter; storing rest of file raw"
            );
            break;
        };
        let last = chapter.next_chapter == 0;
        chapters.push(chapter);
        pos = end;
        if last {
            break;
        }
    }
    Replay {
        chapters,
        trailing: &data[pos..],
    }
}

fn parse_chapter(data: &[u8], start: usize) -> Option<(Chapter<'_>, usize)> {
    let prefix = ChapterPrefix::read(&mut Cursor::new(data.get(start..)?)).ok()?;
    let header_start = start + 8;
    let header_end = usize::try_from(prefix.header_end).ok()?;
    let end = match prefix.next_chapter {
        0 => data.len(),
        n => usize::try_from(n).ok()?,
    };
    if header_end < header_start || end < header_end || end > data.len() {
        return None;
    }
    let (commands, tail) = parse_commands(&data[header_end..end], header_end);
    let chapter = Chapter {
        header_end: prefix.header_end,
        next_chapter: prefix.next_chapter,
        zheader: &data[header_start..header_end],
        commands,
        tail,
    };
    Some((chapter, end))
}

fn parse_commands(region: &[u8], base: usize) -> (Vec<Command<'_>>, &[u8]) {
    let mut commands = Vec::new();
    let mut pos = 0;
    while pos < region.len() {
        let rest = &region[pos..];
        let offset = base + pos;
        if rest.starts_with(&END_MARKER) {
            commands.push(Command {
                kind: CommandKind::End,
                payload: &[],
            });
            pos += END_MARKER.len();
            continue;
        }
        let Some(type_word) = rest.first_chunk::<4>() else {
            warn!(
                offset,
                "truncated command type; storing rest of chapter raw"
            );
            break;
        };
        let ty = u32::from_le_bytes(*type_word);
        let Some(kind) = CommandKind::from_type(ty) else {
            warn!(
                offset,
                ty, "unknown command type; storing rest of chapter raw"
            );
            break;
        };
        let payload = &rest[4..];
        match kind.payload_len(payload) {
            Ok(len) => {
                commands.push(Command {
                    kind,
                    payload: &payload[..len],
                });
                pos += 4 + len;
            }
            Err(error) => {
                warn!(offset, kind = kind.name(), %error, "unframeable command; storing rest of chapter raw");
                break;
            }
        }
    }
    (commands, &region[pos..])
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;

    /// Builds a replay file from chapters of (header bytes, raw command bytes).
    pub(crate) fn build_replay(chapters: &[(&[u8], Vec<u8>)]) -> Vec<u8> {
        let mut out = Vec::new();
        for (i, (zheader, commands)) in chapters.iter().enumerate() {
            let start = out.len();
            let header_end = start + 8 + zheader.len();
            let end = header_end + commands.len();
            let next = if i + 1 == chapters.len() { 0 } else { end };
            out.extend_from_slice(&u32::try_from(header_end).unwrap().to_le_bytes());
            out.extend_from_slice(&u32::try_from(next).unwrap().to_le_bytes());
            out.extend_from_slice(zheader);
            out.extend_from_slice(commands);
        }
        out
    }

    fn op(ty: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = ty.to_le_bytes().to_vec();
        v.extend_from_slice(payload);
        v
    }

    fn le(words: &[u32]) -> Vec<u8> {
        words.iter().flat_map(|w| w.to_le_bytes()).collect()
    }

    pub(crate) fn action(data: &[u8], world_time: u32) -> Vec<u8> {
        let mut p = le(&[u32::try_from(data.len()).unwrap()]);
        p.extend_from_slice(data);
        p.extend_from_slice(&world_time.to_le_bytes());
        op(1, &p)
    }

    pub(crate) fn chat(text: &[u8]) -> Vec<u8> {
        let mut p = le(&[0xFFFF_FFFF, u32::try_from(text.len()).unwrap()]);
        p.extend_from_slice(text);
        op(4, &p)
    }

    pub(crate) fn postgame(players: u32) -> Vec<u8> {
        let mut p = le(&[2_038_965, 4, 1, 1]);
        p.extend_from_slice(&3u32.to_le_bytes());
        p.extend_from_slice(&[1, 0]);
        p.extend_from_slice(&players.to_le_bytes());
        for i in 0..players {
            p.extend_from_slice(&le(&[i, 1000 + i, 5]));
        }
        p.extend_from_slice(&le(&[38, 2, 2, 1]));
        op(6, &p)
    }

    /// One command of every kind, in a plausible order.
    pub(crate) fn all_kinds() -> Vec<u8> {
        [
            op(5, &[7; 28]),
            op(2, &le(&[100])),
            op(3, &[1; 12]),
            action(&[3, 1, 0, 9, 9], 1234),
            op(0, &[5; 356]),
            chat(b"gg wp"),
            postgame(2),
            END_MARKER.to_vec(),
        ]
        .concat()
    }

    #[test]
    fn frames_every_kind() {
        let file = build_replay(&[(b"zheader", all_kinds())]);
        let replay = parse(&file);
        assert!(replay.trailing.is_empty());
        let [chapter] = replay.chapters.as_slice() else {
            panic!("expected one chapter");
        };
        assert_eq!(chapter.zheader, b"zheader");
        assert!(chapter.tail.is_empty());
        let kinds: Vec<_> = chapter.commands.iter().map(|c| c.kind).collect();
        use CommandKind::*;
        assert_eq!(
            kinds,
            [
                PreGame, Sync, Viewlock, Action, Checksum, Chat, PostGame, End
            ]
        );
        let lens: Vec<_> = chapter.commands.iter().map(|c| c.payload.len()).collect();
        // The post-game is 70 bytes in real replays, including its type word.
        assert_eq!(lens, [28, 4, 12, 13, 356, 13, 66, 0]);
    }

    #[test]
    fn splits_multiple_chapters() {
        let file = build_replay(&[
            (b"one", [op(2, &le(&[1])), op(3, &[0; 12])].concat()),
            (b"two!", all_kinds()),
        ]);
        let replay = parse(&file);
        assert_eq!(replay.chapters.len(), 2);
        assert_eq!(replay.chapters[0].commands.len(), 2);
        assert_eq!(replay.chapters[1].zheader, b"two!");
        assert!(replay.trailing.is_empty());
    }

    #[test]
    fn unknown_type_becomes_tail() {
        let bad = [op(2, &le(&[1])), op(42, &[1, 2, 3])].concat();
        let file = build_replay(&[(b"h", bad)]);
        let replay = parse(&file);
        assert_eq!(replay.chapters[0].commands.len(), 1);
        assert_eq!(replay.chapters[0].tail, op(42, &[1, 2, 3]).as_slice());
    }

    #[test]
    fn overlong_lengths_are_truncated() {
        assert!(matches!(
            CommandKind::Action.payload_len(&le(&[100, 0])),
            Err(Error::Truncated)
        ));
        assert!(matches!(
            CommandKind::Chat.payload_len(&le(&[0, 5])),
            Err(Error::Truncated)
        ));
        assert!(CommandKind::Checksum.payload_len(&[0; 10]).is_err());
        let pg = postgame(3);
        assert!(
            CommandKind::PostGame
                .payload_len(&pg[4..pg.len() - 1])
                .is_err()
        );
    }

    #[test]
    fn garbage_is_kept_as_trailing() {
        let data = b"DUMMYREC not a replay at all".to_vec();
        let replay = parse(&data);
        assert!(replay.chapters.is_empty());
        assert_eq!(replay.trailing, data.as_slice());
    }

    #[test]
    fn kind_bytes_round_trip() {
        for kind in CommandKind::ALL {
            assert_eq!(CommandKind::from_byte(kind.to_byte()), Some(kind));
        }
        assert_eq!(CommandKind::from_type(7), None);
        assert_eq!(CommandKind::from_byte(7), None);
    }
}
