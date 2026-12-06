//! Archives: many replays stored together, each readable on its own.
//!
//! Replays share most of their data, so compressing them together saves
//! about 30% over compressing each alone. Archives keep that gain without
//! giving up random access: each replay is a separate *frame*, compressed
//! against an *anchor*, another frame that was stored without a reference
//! and that the frame names by its id. Anchors are never chained, so reading
//! any replay takes at most two frame decodes.
//!
//! Which anchor to use is up to you. Any anchor works; the more it has in
//! common with the replay, the smaller the frame. Replays of the same or a
//! nearby game version share the most (see [`replay_build`]), and an odd
//! replay makes a poor anchor (see [`is_good_anchor`]).
//!
//! There are two layers:
//!
//! - **Frames** ([`encode_frame`], [`decode_frame`], [`decode_anchor`]) are
//!   self-describing byte strings, for storage of your own: a key-value
//!   store, a database, one object per replay. You choose the anchors and
//!   keep them available.
//! - **Archive files** ([`Archive`], [`ArchiveReader`]) hold frames back to
//!   back and keep a current anchor, which you can replace. An archive is
//!   append-only and meant to hold a bounded set, such as an hour's or a
//!   day's replays; each archive is self-contained. Once
//!   [sealed](Archive::finish), it ends with an index, so it can be read with
//!   ranged reads ([`read_trailer`], [`read_index`]), for example from
//!   object storage.
//!
//! A frame's id ([`FrameId`]) is the SHA-256 of its original replay, so the
//! same replay is never stored twice in one archive.
//!
//! ```no_run
//! use aoe2_replay_compressor::archive::{Archive, ArchiveOptions, ArchiveReader};
//!
//! # fn main() -> Result<(), aoe2_replay_compressor::Error> {
//! let replay = std::fs::read("game.aoe2record")?;
//! let mut archive = Archive::create("2026-12-06.a2ra", ArchiveOptions::default())?;
//! let id = archive.append(&replay)?;
//! archive.finish()?;
//!
//! let reader = ArchiveReader::new(std::fs::File::open("2026-12-06.a2ra")?)?;
//! assert_eq!(reader.get(&id)?.len(), replay.len());
//! # Ok(())
//! # }
//! ```
//!
//! # File layout
//!
//! All integers are little-endian.
//!
//! ```text
//! header   "A2RA"  u8 version (1)  u8 flags (0)
//! frames   frame*                         appended in order
//! index    "A2RI"  u32 count  entry*      written when sealed
//! trailer  u64 index_offset  u64 index_len  "A2RE"
//!
//! frame    "A2RF"  u8 version (1)  u8 flags
//!          [32] id  u64 original_len  u32 build (metadata; 0 = unknown)
//!          [32] content_sha256        if flags & 2 (redeflated headers)
//!          [32] reference id          if flags & 1
//!          u64 body_len  u64 data_len
//!          [4] check                  SHA-256 of the header so far, truncated
//!          [data_len] zstd frame
//!
//! entry    [32] id  u64 offset  u64 len  u64 original_len  u32 build
//!          u8 flags (1 = exact)
//!          u32 reference (position in the index; 0xFFFFFFFF = none)
//! ```

mod frame;
mod store;

pub use frame::{
    Anchor, ArchiveOptions, Frame, FrameId, FrameInfo, decode_anchor, decode_frame, encode_frame,
    is_good_anchor, read_frame_info, replay_build,
};
pub use store::{
    Archive, ArchiveEntry, ArchiveReader, ReadAt, TRAILER_LEN, read_index, read_trailer,
};

/// The longest a frame header can be: enough bytes for [`read_frame_info`].
pub const MAX_FRAME_HEADER_LEN: usize = frame::MAX_HEADER_LEN;
