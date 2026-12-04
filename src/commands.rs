//! Typed command payloads.
//!
//! Every payload is read and written with binrw and round-trips byte for byte.
//! Field names follow aoe2rec where the meaning is known; the rest are
//! `unknown*`. Action bodies are kept as raw bytes. Reading only moves
//! forward: it goes through [`NoSeek`], which refuses any seek.

use binrw::io::{Cursor, NoSeek};
use binrw::{BinRead, BinWrite, binrw};

use crate::Error;
use crate::replay::{Command, CommandKind};

/// Type 0: a per-player state checkpoint, after every `checksum_interval`-th
/// sync (aoe2rec: `Checkpoint`).
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Checksum {
    /// One lane per lobby slot; unused slots are all zero.
    pub players: [PlayerChecksum; 8],
    /// Absolute world time in milliseconds, also in a restored game.
    pub world_time: u32,
}

/// One lobby slot's lane of a [`Checksum`].
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlayerChecksum {
    /// Unknown values.
    pub values: [u32; 11],
}

/// Type 1: a player action. The body is not parsed.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Action {
    #[bw(try_calc = u32::try_from(body.len()))]
    len: u32,
    /// Action type, player and action-specific data.
    #[br(count = len)]
    pub body: Vec<u8>,
    /// Game time at which the action was issued.
    pub world_time: u32,
}

/// Type 2: game time advance.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Sync {
    /// Milliseconds since the previous sync.
    pub time_increment: u32,
}

/// Type 3: the recording player's camera position.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Viewlock {
    /// Camera x in tiles.
    pub x: f32,
    /// Camera y in tiles.
    pub y: f32,
    /// Player whose view this is.
    pub player_id: u32,
}

/// Type 4: chat message.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chat {
    /// The chat channel, -1 in observed replays; not the JSON's `channel`.
    pub channel: i32,
    #[bw(try_calc = u32::try_from(text.len()))]
    len: u32,
    /// Message text; JSON in DE replays.
    #[br(count = len)]
    pub text: Vec<u8>,
}

/// Type 5: pre-game settings. Flags are kept as u32 to stay lossless.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PreGame {
    /// Commands between sync checksums.
    pub checksum_interval: u32,
    /// Non-zero for multiplayer games.
    pub multiplayer: u32,
    /// Player number of the recording player.
    pub rec_owner: u32,
    /// Non-zero if the map is revealed.
    pub reveal_map: u32,
    /// Whether sequence numbers are used.
    pub use_sequence_numbers: u32,
    /// Number of chapters in the file.
    pub number_of_chapters: u32,
    /// Distinguishes AoK from DE recordings.
    pub aok_or_de: u32,
}

/// Type 5 after the replay's first command: the recorded outcome of a trigger
/// condition the replay cannot recompute. Seen in single-player campaigns.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TriggerSync {
    /// Index of the condition within its trigger, or -1 when it does not hold.
    pub condition: i32,
    /// Index of the trigger.
    pub trigger: i32,
}

/// Type 6: post-game summary.
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PostGame {
    /// Total game length.
    pub game_length: u32,
    /// Unknown.
    pub unknown1: u32,
    /// Unknown.
    pub unknown2: u32,
    #[bw(try_calc = u32::try_from(leaderboards.len()))]
    count: u32,
    /// Rating changes per leaderboard.
    #[br(count = count)]
    pub leaderboards: Vec<Leaderboard>,
    /// Unknown.
    pub trailer: [u32; 4],
}

/// One leaderboard in a [`PostGame`].
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Leaderboard {
    /// Leaderboard id.
    pub id: u32,
    /// Unknown.
    pub unknown: [u8; 2],
    #[bw(try_calc = u32::try_from(players.len()))]
    count: u32,
    /// Per-player entries.
    #[br(count = count)]
    pub players: Vec<LeaderboardPlayer>,
}

/// A player's entry in a [`Leaderboard`].
#[binrw]
#[brw(little)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LeaderboardPlayer {
    /// Player number.
    pub player_number: i32,
    /// Leaderboard rank.
    pub rank: i32,
    /// Rating.
    pub elo: i32,
}

/// A command with its payload parsed.
#[derive(Debug, Clone, PartialEq)]
#[non_exhaustive]
pub enum ParsedCommand {
    /// See [`Checksum`].
    Checksum(Box<Checksum>),
    /// See [`Action`].
    Action(Action),
    /// See [`Sync`].
    Sync(Sync),
    /// See [`Viewlock`].
    Viewlock(Viewlock),
    /// See [`Chat`].
    Chat(Chat),
    /// See [`PreGame`].
    PreGame(PreGame),
    /// See [`PostGame`].
    PostGame(PostGame),
    /// See [`TriggerSync`].
    TriggerSync(TriggerSync),
    /// The end-of-replay marker.
    End,
}

impl ParsedCommand {
    /// The kind of this command.
    pub fn kind(&self) -> CommandKind {
        match self {
            Self::Checksum(_) => CommandKind::Checksum,
            Self::Action(_) => CommandKind::Action,
            Self::Sync(_) => CommandKind::Sync,
            Self::Viewlock(_) => CommandKind::Viewlock,
            Self::Chat(_) => CommandKind::Chat,
            Self::PreGame(_) => CommandKind::PreGame,
            Self::PostGame(_) => CommandKind::PostGame,
            Self::TriggerSync(_) => CommandKind::TriggerSync,
            Self::End => CommandKind::End,
        }
    }

    /// Serializes the payload (without the u32 type word).
    ///
    /// # Errors
    ///
    /// Returns [`Error::Binary`] if a length does not fit in a u32.
    pub fn to_payload(&self) -> Result<Vec<u8>, Error> {
        let mut out = NoSeek::new(Vec::new());
        match self {
            Self::Checksum(c) => c.write(&mut out),
            Self::Action(c) => c.write(&mut out),
            Self::Sync(c) => c.write(&mut out),
            Self::Viewlock(c) => c.write(&mut out),
            Self::Chat(c) => c.write(&mut out),
            Self::PreGame(c) => c.write(&mut out),
            Self::PostGame(c) => c.write(&mut out),
            Self::TriggerSync(c) => c.write(&mut out),
            Self::End => Ok(()),
        }
        .map_err(Error::from_binrw)?;
        Ok(out.into_inner())
    }
}

impl Command<'_> {
    /// Parses this command's payload.
    ///
    /// # Errors
    ///
    /// Returns an error if the payload does not match its kind's layout or has
    /// bytes left over.
    pub fn parse(&self) -> Result<ParsedCommand, Error> {
        let data = self.payload;
        Ok(match self.kind {
            CommandKind::Checksum => ParsedCommand::Checksum(Box::new(read_exact(data)?)),
            CommandKind::Action => ParsedCommand::Action(read_exact(data)?),
            CommandKind::Sync => ParsedCommand::Sync(read_exact(data)?),
            CommandKind::Viewlock => ParsedCommand::Viewlock(read_exact(data)?),
            CommandKind::Chat => ParsedCommand::Chat(read_exact(data)?),
            CommandKind::PreGame => ParsedCommand::PreGame(read_exact(data)?),
            CommandKind::PostGame => ParsedCommand::PostGame(read_exact(data)?),
            CommandKind::TriggerSync => ParsedCommand::TriggerSync(read_exact(data)?),
            CommandKind::End if data.is_empty() => ParsedCommand::End,
            CommandKind::End => return Err(Error::Malformed("end marker with a payload")),
        })
    }
}

fn read_exact<T>(data: &[u8]) -> Result<T, Error>
where
    T: for<'a> BinRead<Args<'a> = ()>,
{
    let mut reader = NoSeek::new(Cursor::new(data));
    let value = T::read_le(&mut reader).map_err(Error::from_binrw)?;
    if reader.into_inner().position() != data.len() as u64 {
        return Err(Error::Malformed("payload has trailing bytes"));
    }
    Ok(value)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::replay::{self, tests::*};

    #[test]
    fn parses_and_reserializes_every_kind() {
        let file = build_replay(&[(b"h", all_kinds())]);
        let parsed = replay::parse(&file);
        for command in &parsed.chapters[0].commands {
            let typed = command.parse().unwrap();
            assert_eq!(typed.kind(), command.kind);
            assert_eq!(typed.to_payload().unwrap(), command.payload);
        }
    }

    #[test]
    fn decodes_fields() {
        let file = build_replay(&[(
            b"h",
            [chat(b"gg wp"), postgame(2), action(&[3, 1], 77)].concat(),
        )]);
        let parsed = replay::parse(&file);
        let typed: Vec<_> = parsed.chapters[0]
            .commands
            .iter()
            .map(|c| c.parse().unwrap())
            .collect();
        let [
            ParsedCommand::Chat(chat),
            ParsedCommand::PostGame(post),
            ParsedCommand::Action(action),
        ] = typed.as_slice()
        else {
            panic!("unexpected commands: {typed:?}");
        };
        assert_eq!(chat.text, b"gg wp");
        assert_eq!(chat.channel, -1);
        assert_eq!(post.game_length, 2_038_965);
        assert_eq!(post.leaderboards[0].players[1].rank, 1001);
        assert_eq!(
            (action.body.as_slice(), action.world_time),
            (&[3u8, 1][..], 77)
        );
    }

    #[test]
    fn checkpoint_ends_with_world_time() {
        let mut payload = vec![0u8; 352];
        payload.extend_from_slice(&123_456u32.to_le_bytes());
        let command = Command {
            kind: CommandKind::Checksum,
            payload: &payload,
        };
        let ParsedCommand::Checksum(checkpoint) = command.parse().unwrap() else {
            panic!("expected a checkpoint");
        };
        assert_eq!(checkpoint.world_time, 123_456);
    }

    #[test]
    fn rejects_trailing_bytes() {
        let command = Command {
            kind: CommandKind::Sync,
            payload: &[1, 0, 0, 0, 9],
        };
        assert!(matches!(command.parse(), Err(Error::Malformed(_))));
    }
}
