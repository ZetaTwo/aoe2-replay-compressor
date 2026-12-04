//! Parsing of the original `.aoe2record` layout into chapters and framed commands.
//!
//! Each command is split into its type and its raw payload bytes; typed
//! payloads are in [`crate::commands`]. Framing reads forward through the
//! bytes and only skips over them: it never seeks back, and untrusted length
//! fields never cause allocations. Anything that cannot be framed is kept
//! verbatim as a tail.

use tracing::warn;

use crate::Error;

/// Marker that terminates a replay, stored as a pseudo-command.
pub const END_MARKER: [u8; 8] = [0xCE, 0xA4, 0x59, 0xB1, 0x05, 0xDB, 0x7B, 0x43];

/// The kind of a command in the operation stream.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
#[non_exhaustive]
pub enum CommandKind {
    /// Type 0: per-player checkpoint, after every `checksum_interval`-th sync.
    Checksum,
    /// Type 1: player action.
    Action,
    /// Type 2: game time advance.
    Sync,
    /// Type 3: camera position.
    Viewlock,
    /// Type 4: chat message.
    Chat,
    /// Type 5 as the replay's first command: pre-game settings.
    PreGame,
    /// Type 6: post-game summary.
    PostGame,
    /// Type 5 after the replay's first command: a recorded trigger condition
    /// outcome. Seen in single-player campaign replays.
    TriggerSync,
    /// The end-of-replay marker; has no type word and no payload.
    End,
}

impl CommandKind {
    /// All kinds, in stream order.
    pub const ALL: [Self; 9] = [
        Self::Checksum,
        Self::Action,
        Self::Sync,
        Self::Viewlock,
        Self::Chat,
        Self::PreGame,
        Self::PostGame,
        Self::TriggerSync,
        Self::End,
    ];

    /// Maps the u32 type word of a regular command to its kind. Type 5 is
    /// [`CommandKind::PreGame`] only as the replay's `first` command.
    pub fn from_type(ty: u32, first: bool) -> Option<Self> {
        Some(match ty {
            0 => Self::Checksum,
            1 => Self::Action,
            2 => Self::Sync,
            3 => Self::Viewlock,
            4 => Self::Chat,
            5 if first => Self::PreGame,
            5 => Self::TriggerSync,
            6 => Self::PostGame,
            _ => return None,
        })
    }

    /// The u32 type word written before the payload, or `None` for
    /// [`CommandKind::End`], which has none.
    pub fn type_word(self) -> Option<u32> {
        match self {
            Self::TriggerSync => Some(5),
            Self::End => None,
            k => Some(u32::from(k.to_byte())),
        }
    }

    /// Maps a byte from the re-encoded type stream to its kind.
    pub fn from_byte(b: u8) -> Option<Self> {
        Self::ALL.into_iter().find(|k| k.to_byte() == b)
    }

    /// The byte stored in the re-encoded type stream: the type word, except
    /// 7 for [`CommandKind::TriggerSync`] and `0xFF` for [`CommandKind::End`].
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
            Self::TriggerSync => "triggersync",
            Self::End => "end",
        }
    }

    /// Length of the payload of this kind at the start of `data`.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Truncated`] if `data` ends before the payload does.
    pub fn payload_len(self, data: &[u8]) -> Result<usize, Error> {
        let mut r = Forward::new(data);
        match self {
            Self::Checksum => r.skip(356)?,
            Self::Action => {
                // `u32 len`, the body, `u32 world_time`.
                let len = r.len()?;
                r.skip(len)?;
                r.skip(4)?;
            }
            Self::Sync => r.skip(4)?,
            Self::Viewlock => r.skip(12)?,
            Self::Chat => {
                // `i32 channel`, `u32 len`, the text.
                r.skip(4)?;
                let len = r.len()?;
                r.skip(len)?;
            }
            Self::PreGame => r.skip(28)?,
            Self::PostGame => {
                // Game length, two unknowns, the leaderboards, four unknowns.
                r.skip(12)?;
                for _ in 0..r.u32()? {
                    // `u32 id`, two flag bytes, `u32 players`, 12 bytes each.
                    r.skip(6)?;
                    let players = r.len()?;
                    r.skip(players.checked_mul(12).ok_or(Error::Truncated)?)?;
                }
                r.skip(16)?;
            }
            Self::TriggerSync => r.skip(8)?,
            Self::End => {}
        }
        Ok(r.pos)
    }
}

/// A reader that only moves forward through a byte slice and never allocates.
struct Forward<'a> {
    data: &'a [u8],
    pos: usize,
}

impl<'a> Forward<'a> {
    fn new(data: &'a [u8]) -> Self {
        Self { data, pos: 0 }
    }

    fn take(&mut self, n: usize) -> Result<&'a [u8], Error> {
        let end = self.pos.checked_add(n).ok_or(Error::Truncated)?;
        let bytes = self.data.get(self.pos..end).ok_or(Error::Truncated)?;
        self.pos = end;
        Ok(bytes)
    }

    fn skip(&mut self, n: usize) -> Result<(), Error> {
        self.take(n).map(drop)
    }

    fn u32(&mut self) -> Result<u32, Error> {
        let bytes = self.take(4)?.try_into().expect("took 4 bytes");
        Ok(u32::from_le_bytes(bytes))
    }

    /// A u32 length field.
    fn len(&mut self) -> Result<usize, Error> {
        usize::try_from(self.u32()?).map_err(|_| Error::Truncated)
    }
}

/// A parsed replay. Concatenating its parts reproduces the original file.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct Replay<'a> {
    /// Chapters in file order.
    pub chapters: Vec<Chapter<'a>>,
    /// Bytes after the last parseable chapter (normally empty).
    pub trailing: &'a [u8],
}

/// One chapter: offsets, compressed header and its commands.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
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
#[non_exhaustive]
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
        let Some((chapter, end)) = parse_chapter(data, pos, chapters.is_empty()) else {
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

/// Parses the chapter at `start`; `first` if it is the replay's first.
fn parse_chapter(data: &[u8], start: usize, first: bool) -> Option<(Chapter<'_>, usize)> {
    let mut prefix = Forward::new(data.get(start..)?);
    let (header_end_word, next_chapter) = (prefix.u32().ok()?, prefix.u32().ok()?);
    let header_start = start + 8;
    let header_end = usize::try_from(header_end_word).ok()?;
    let end = match next_chapter {
        0 => data.len(),
        n => usize::try_from(n).ok()?,
    };
    if header_end < header_start || end < header_end || end > data.len() {
        return None;
    }
    let (commands, tail) = parse_commands(&data[header_end..end], header_end, first);
    let chapter = Chapter {
        header_end: header_end_word,
        next_chapter,
        zheader: &data[header_start..header_end],
        commands,
        tail,
    };
    Some((chapter, end))
}

/// Frames the commands of a chapter; `first_chapter` if it is the replay's first.
fn parse_commands(region: &[u8], base: usize, first_chapter: bool) -> (Vec<Command<'_>>, &[u8]) {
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
        let first = first_chapter && commands.is_empty();
        let Some(kind) = CommandKind::from_type(ty, first) else {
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

    pub(crate) fn trigger_sync(condition: i32, trigger: i32) -> Vec<u8> {
        let mut p = condition.to_le_bytes().to_vec();
        p.extend_from_slice(&trigger.to_le_bytes());
        op(5, &p)
    }

    /// One command of every kind, in a plausible order, for a replay's first chapter.
    pub(crate) fn all_kinds() -> Vec<u8> {
        [op(5, &[7; 28]), later_kinds()].concat()
    }

    /// Every kind except the pre-game, for later chapters.
    pub(crate) fn later_kinds() -> Vec<u8> {
        [
            op(2, &le(&[100])),
            op(3, &[1; 12]),
            action(&[3, 1, 0, 9, 9], 1234),
            trigger_sync(-1, 2),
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
                PreGame,
                Sync,
                Viewlock,
                Action,
                TriggerSync,
                Checksum,
                Chat,
                PostGame,
                End
            ]
        );
        let lens: Vec<_> = chapter.commands.iter().map(|c| c.payload.len()).collect();
        // The post-game is 70 bytes in real replays, including its type word.
        assert_eq!(lens, [28, 4, 12, 13, 8, 356, 13, 66, 0]);
    }

    #[test]
    fn splits_multiple_chapters() {
        let file = build_replay(&[
            (b"one", [op(2, &le(&[1])), op(3, &[0; 12])].concat()),
            (b"two!", later_kinds()),
        ]);
        let replay = parse(&file);
        assert_eq!(replay.chapters.len(), 2);
        assert_eq!(replay.chapters[0].commands.len(), 2);
        assert_eq!(replay.chapters[1].zheader, b"two!");
        assert!(replay.chapters[1].tail.is_empty());
        assert!(replay.trailing.is_empty());
    }

    #[test]
    fn type_five_is_pregame_only_as_the_first_command() {
        let file = build_replay(&[
            (b"one", [op(5, &[7; 28]), trigger_sync(-1, 3)].concat()),
            (b"two", [trigger_sync(0, 1), op(2, &le(&[1]))].concat()),
        ]);
        let replay = parse(&file);
        let kinds: Vec<_> = replay
            .chapters
            .iter()
            .flat_map(|c| c.commands.iter().map(|c| (c.kind, c.payload.len())))
            .collect();
        use CommandKind::*;
        assert_eq!(
            kinds,
            [(PreGame, 28), (TriggerSync, 8), (TriggerSync, 8), (Sync, 4)]
        );
        assert!(replay.chapters.iter().all(|c| c.tail.is_empty()));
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
        assert_eq!(CommandKind::from_type(7, false), None);
        assert_eq!(CommandKind::from_byte(8), None);
        for kind in CommandKind::ALL {
            let first = kind == CommandKind::PreGame;
            if let Some(word) = kind.type_word() {
                assert_eq!(CommandKind::from_type(word, first), Some(kind));
            }
        }
    }
}
