//! The archive file: frames back to back, sealed with an index.

use std::collections::{HashMap, HashSet};
use std::fs::File;
use std::io::{self, Seek, SeekFrom, Write};
use std::ops::Range;
use std::path::Path;
use std::sync::Mutex;

use binrw::io::{Cursor, NoSeek};
use binrw::{BinRead, BinWrite, binrw};
use rayon::prelude::*;

use super::frame::{
    Anchor, ArchiveOptions, Frame, FrameHeader, FrameId, MAX_HEADER_LEN, decode_anchor,
    decode_frame, encode_frame, is_good_anchor, read_frame_info,
};
use crate::Error;

/// Current archive format version.
const ARCHIVE_VERSION: u8 = 1;
/// Length of the [`ArchiveHeader`].
const HEADER_LEN: u64 = 6;
/// Length of the trailer at the end of a sealed archive, which locates the
/// index (see [`read_trailer`]).
pub const TRAILER_LEN: u64 = 20;
/// Length of one [`IndexEntry`].
const ENTRY_LEN: usize = 32 + 8 + 8 + 8 + 4 + 1 + 4;
/// [`IndexEntry::flags`]: the frame decodes to the original bytes.
const ENTRY_EXACT: u8 = 1;
/// [`IndexEntry::reference`] for a frame without a reference.
const NO_REFERENCE: u32 = u32::MAX;

#[binrw]
#[brw(little, magic = b"A2RA")]
#[derive(Debug)]
struct ArchiveHeader {
    version: u8,
    flags: u8,
}

/// The index written when an archive is sealed: one entry per frame.
#[binrw]
#[brw(little, magic = b"A2RI")]
#[derive(Debug)]
struct Index {
    #[bw(try_calc = u32::try_from(entries.len()))]
    count: u32,
    #[br(count = count)]
    entries: Vec<IndexEntry>,
}

#[binrw]
#[brw(little)]
#[derive(Debug)]
struct IndexEntry {
    id: [u8; 32],
    offset: u64,
    len: u64,
    original_len: u64,
    build: u32,
    flags: u8,
    /// Position in the index of the anchor this frame references.
    reference: u32,
}

/// The last [`TRAILER_LEN`] bytes of a sealed archive.
#[binrw]
#[brw(little)]
#[derive(Debug)]
struct Trailer {
    index_offset: u64,
    index_len: u64,
    #[brw(magic = b"A2RE")]
    end: (),
}

/// A frame in an archive.
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct ArchiveEntry {
    /// The frame's id: the SHA-256 of the original replay.
    pub id: FrameId,
    /// Where the frame starts in the archive.
    pub offset: u64,
    /// Length of the frame in bytes.
    pub len: u64,
    /// Length of the original replay in bytes.
    pub original_len: u64,
    /// The game build, as metadata.
    pub build: Option<u32>,
    /// The anchor this frame was compressed against, if any.
    pub reference: Option<FrameId>,
    /// Whether decoding gives the original bytes, rather than the same content.
    pub exact: bool,
}

impl ArchiveEntry {
    /// The frame's byte range in the archive, for a ranged read.
    pub fn range(&self) -> Range<u64> {
        self.offset..self.offset + self.len
    }
}

/// Reads the index location from the last [`TRAILER_LEN`] bytes of a sealed
/// archive of `size` bytes.
///
/// With [`read_index`], [`decode_frame`] and [`decode_anchor`], this reads an
/// archive with ranged reads alone, for example from object storage: the
/// trailer, the index, then a frame and its anchor.
///
/// # Errors
///
/// Returns [`Error::NotSealed`] if the archive has no index.
pub fn read_trailer(tail: &[u8], size: u64) -> Result<Range<u64>, Error> {
    let start = tail
        .len()
        .checked_sub(TRAILER_LEN as usize)
        .ok_or(Error::NotSealed)?;
    let trailer = Trailer::read(&mut NoSeek::new(Cursor::new(&tail[start..])))
        .map_err(|_| Error::NotSealed)?;
    let end = trailer
        .index_offset
        .checked_add(trailer.index_len)
        .filter(|&end| {
            trailer.index_offset >= HEADER_LEN && end.checked_add(TRAILER_LEN) == Some(size)
        })
        .ok_or(Error::Malformed("index outside the archive"))?;
    Ok(trailer.index_offset..end)
}

/// Parses an archive's index, the bytes at the range [`read_trailer`] gives.
///
/// # Errors
///
/// Returns an error if the index is malformed.
pub fn read_index(index: &[u8]) -> Result<Vec<ArchiveEntry>, Error> {
    // Check the count against the length before binrw allocates for it.
    let count = index
        .get(4..8)
        .and_then(|b| b.try_into().ok())
        .map(u32::from_le_bytes)
        .ok_or(Error::Truncated)?;
    if (count as usize)
        .checked_mul(ENTRY_LEN)
        .and_then(|n| n.checked_add(8))
        != Some(index.len())
    {
        return Err(Error::Malformed("index length does not match its count"));
    }
    let raw = Index::read(&mut NoSeek::new(Cursor::new(index))).map_err(Error::from_binrw)?;
    raw.entries
        .iter()
        .map(|e| {
            let reference = match e.reference {
                NO_REFERENCE => None,
                i => Some(FrameId(
                    raw.entries
                        .get(i as usize)
                        .ok_or(Error::Malformed("index reference out of range"))?
                        .id,
                )),
            };
            Ok(ArchiveEntry {
                id: FrameId(e.id),
                offset: e.offset,
                len: e.len,
                original_len: e.original_len,
                build: (e.build != 0).then_some(e.build),
                reference,
                exact: e.flags & ENTRY_EXACT != 0,
            })
        })
        .collect()
}

fn write_index(entries: &[ArchiveEntry]) -> Result<Vec<u8>, Error> {
    let position: HashMap<FrameId, u32> = entries
        .iter()
        .enumerate()
        .map(|(i, e)| (e.id, i as u32))
        .collect();
    let index = Index {
        entries: entries
            .iter()
            .map(|e| IndexEntry {
                id: e.id.0,
                offset: e.offset,
                len: e.len,
                original_len: e.original_len,
                build: e.build.unwrap_or(0),
                flags: if e.exact { ENTRY_EXACT } else { 0 },
                reference: e.reference.map_or(NO_REFERENCE, |r| position[&r]),
            })
            .collect(),
    };
    let mut out = NoSeek::new(Vec::with_capacity(8 + entries.len() * ENTRY_LEN));
    index.write(&mut out).map_err(Error::from_binrw)?;
    Ok(out.into_inner())
}

/// A source of bytes that can be read at any offset: a file, a buffer, or
/// an adapter over ranged reads from object storage.
pub trait ReadAt {
    /// Total length in bytes.
    ///
    /// # Errors
    ///
    /// Returns the source's I/O error.
    fn size(&self) -> io::Result<u64>;

    /// Reads exactly `len` bytes at `offset`.
    ///
    /// # Errors
    ///
    /// Returns [`io::ErrorKind::UnexpectedEof`] if the source ends first, or
    /// the source's I/O error.
    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>>;
}

impl ReadAt for [u8] {
    fn size(&self) -> io::Result<u64> {
        Ok(self.len() as u64)
    }

    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        usize::try_from(offset)
            .ok()
            .and_then(|start| self.get(start..start.checked_add(len)?))
            .map(<[u8]>::to_vec)
            .ok_or_else(|| io::ErrorKind::UnexpectedEof.into())
    }
}

impl ReadAt for Vec<u8> {
    fn size(&self) -> io::Result<u64> {
        self.as_slice().size()
    }

    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        self.as_slice().read_at(offset, len)
    }
}

impl ReadAt for File {
    fn size(&self) -> io::Result<u64> {
        Ok(self.metadata()?.len())
    }

    fn read_at(&self, offset: u64, len: usize) -> io::Result<Vec<u8>> {
        let mut buf = vec![0; len];
        #[cfg(unix)]
        std::os::unix::fs::FileExt::read_exact_at(self, &mut buf, offset)?;
        #[cfg(windows)]
        {
            let mut done = 0;
            while done < len {
                let n = std::os::windows::fs::FileExt::seek_read(
                    self,
                    &mut buf[done..],
                    offset + done as u64,
                )?;
                if n == 0 {
                    return Err(io::ErrorKind::UnexpectedEof.into());
                }
                done += n;
            }
        }
        Ok(buf)
    }
}

/// The frames found by walking an archive from the start.
struct Scan {
    entries: Vec<ArchiveEntry>,
    /// End of the last whole frame: where the next one goes.
    end: u64,
}

fn check_header<R: ReadAt + ?Sized>(source: &R, size: u64) -> Result<(), Error> {
    if size < HEADER_LEN {
        return Err(Error::BadMagic);
    }
    let bytes = source.read_at(0, HEADER_LEN as usize)?;
    let header =
        ArchiveHeader::read(&mut NoSeek::new(Cursor::new(&bytes))).map_err(|_| Error::BadMagic)?;
    if header.version != ARCHIVE_VERSION {
        return Err(Error::UnsupportedVersion(header.version));
    }
    if header.flags != 0 {
        return Err(Error::UnsupportedFlags(header.flags));
    }
    Ok(())
}

/// Walks the frames from the start, stopping at an index or at a frame that
/// a crash cut short.
fn scan<R: ReadAt + ?Sized>(source: &R, size: u64) -> Result<Scan, Error> {
    let mut entries = Vec::new();
    let mut offset = HEADER_LEN;
    while offset < size {
        let available = usize::try_from((size - offset).min(MAX_HEADER_LEN as u64)).expect("small");
        let bytes = source.read_at(offset, available)?;
        if bytes.starts_with(b"A2RI") {
            break;
        }
        let (header, header_len) = match FrameHeader::parse(&bytes) {
            Ok(parsed) => parsed,
            // A header cut short at the end of the file: a torn write.
            Err(Error::Truncated) if available < MAX_HEADER_LEN => break,
            Err(error) => return Err(error),
        };
        let len = (header_len as u64)
            .checked_add(header.data_len)
            .ok_or(Error::Malformed("frame length overflows"))?;
        if offset.checked_add(len).is_none_or(|end| end > size) {
            break;
        }
        let info = header.info(header_len);
        entries.push(ArchiveEntry {
            id: info.id,
            offset,
            len,
            original_len: info.original_len,
            build: info.build,
            reference: info.reference,
            exact: info.exact,
        });
        offset += len;
    }
    Ok(Scan {
        entries,
        end: offset,
    })
}

/// Lookups shared by the writer and the reader.
#[derive(Debug, Default)]
struct Catalog {
    entries: Vec<ArchiveEntry>,
    by_id: HashMap<FrameId, usize>,
}

impl Catalog {
    fn new(entries: Vec<ArchiveEntry>) -> Self {
        let mut catalog = Self::default();
        for entry in entries {
            catalog.push(entry);
        }
        catalog
    }

    fn push(&mut self, entry: ArchiveEntry) {
        self.by_id.insert(entry.id, self.entries.len());
        self.entries.push(entry);
    }

    fn entry(&self, id: &FrameId) -> Result<&ArchiveEntry, Error> {
        self.by_id
            .get(id)
            .map(|&i| &self.entries[i])
            .ok_or_else(|| Error::NotFound(id.to_string()))
    }

    fn read_frame<R: ReadAt + ?Sized>(&self, source: &R, id: &FrameId) -> Result<Vec<u8>, Error> {
        let entry = self.entry(id)?;
        let len = usize::try_from(entry.len).map_err(|_| Error::Malformed("oversized frame"))?;
        let frame = source.read_at(entry.offset, len)?;
        // The index is not checksummed: check it against the frame's header.
        if read_frame_info(&frame)?.id != *id {
            return Err(Error::Malformed("index entry does not match its frame"));
        }
        Ok(frame)
    }

    /// The anchor `id`, from `cache` or decoded from `source`.
    fn anchor<R: ReadAt + ?Sized>(
        &self,
        source: &R,
        cache: &mut HashMap<FrameId, Anchor>,
        id: &FrameId,
    ) -> Result<Anchor, Error> {
        if let Some(anchor) = cache.get(id) {
            return Ok(anchor.clone());
        }
        let anchor = decode_anchor(&self.read_frame(source, id)?)?;
        cache.insert(*id, anchor.clone());
        Ok(anchor)
    }

    fn get<R: ReadAt + ?Sized>(
        &self,
        source: &R,
        cache: &mut HashMap<FrameId, Anchor>,
        id: &FrameId,
    ) -> Result<Vec<u8>, Error> {
        let frame = self.read_frame(source, id)?;
        let anchor = match self.entry(id)?.reference {
            Some(reference) => Some(self.anchor(source, cache, &reference)?),
            None => None,
        };
        decode_frame(&frame, anchor.as_ref())
    }
}

/// An archive file being written: replays are appended as frames, each
/// compressed against an anchor, an earlier frame of the archive stored
/// without a reference.
///
/// The archive keeps a *current anchor*. [`Archive::append`] compresses
/// against it; if there is none yet, the first replay that
/// [makes a good anchor](is_good_anchor) is stored alone and becomes it.
/// [`Archive::append_anchor`] starts a new current anchor, for example when
/// a new game version comes out, and [`Archive::append_against`] chooses the
/// anchor for one replay.
///
/// Appending is crash-safe: a frame cut short by a crash is discarded when
/// the archive is opened again. Call [`Archive::finish`] to seal it with an
/// index, so readers ([`ArchiveReader`], [`read_trailer`]) can find frames
/// without walking the file.
#[derive(Debug)]
pub struct Archive {
    file: File,
    options: ArchiveOptions,
    catalog: Catalog,
    cache: HashMap<FrameId, Anchor>,
    current: Option<FrameId>,
    /// Where the next frame goes.
    end: u64,
}

impl Archive {
    /// Creates a new archive file; fails if `path` exists.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the file cannot be created.
    pub fn create(path: impl AsRef<Path>, options: ArchiveOptions) -> Result<Self, Error> {
        let mut file = File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(path)?;
        let mut header = NoSeek::new(Vec::new());
        ArchiveHeader {
            version: ARCHIVE_VERSION,
            flags: 0,
        }
        .write(&mut header)
        .map_err(Error::from_binrw)?;
        file.write_all(&header.into_inner())?;
        file.sync_all()?;
        Ok(Self {
            file,
            options,
            catalog: Catalog::default(),
            cache: HashMap::new(),
            current: None,
            end: HEADER_LEN,
        })
    }

    /// Opens an archive file to append to it.
    ///
    /// Discards a frame cut short by a crash and, for a sealed archive, the
    /// index: call [`Archive::finish`] again after appending. The current
    /// anchor is the one the last frame with a reference used or, if no frame
    /// has a reference, the first frame that makes a good anchor. Call
    /// [`Archive::set_anchor`] to choose another.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BadMagic`] if the file is not an archive, or an error
    /// if a frame header is malformed.
    pub fn open(path: impl AsRef<Path>, options: ArchiveOptions) -> Result<Self, Error> {
        let file = File::options().read(true).write(true).open(path)?;
        let size = file.size()?;
        check_header(&file, size)?;
        let scan = scan(&file, size)?;
        if scan.end < size {
            file.set_len(scan.end)?;
            file.sync_all()?;
        }
        let current = scan.entries.iter().rev().find_map(|e| e.reference);
        let mut archive = Self {
            file,
            options,
            catalog: Catalog::new(scan.entries),
            cache: HashMap::new(),
            current,
            end: scan.end,
        };
        if archive.current.is_none() {
            archive.current = archive.first_good_anchor()?;
        }
        Ok(archive)
    }

    /// The first frame stored alone whose replay makes a good anchor, found
    /// by decoding: the anchor [`Archive::append_all`] chose before any frame
    /// used it.
    fn first_good_anchor(&mut self) -> Result<Option<FrameId>, Error> {
        let alone: Vec<FrameId> = self.catalog.entries.iter().map(|e| e.id).collect();
        for id in alone {
            let replay = self.catalog.get(&self.file, &mut self.cache, &id)?;
            if is_good_anchor(&replay) {
                return Ok(Some(id));
            }
        }
        Ok(None)
    }

    /// The frames in the archive, in the order they were appended.
    pub fn entries(&self) -> &[ArchiveEntry] {
        &self.catalog.entries
    }

    /// The anchor that [`Archive::append`] compresses against.
    pub fn current_anchor(&self) -> Option<FrameId> {
        self.current
    }

    /// Makes `id`, a frame of the archive stored without a reference, the
    /// current anchor.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] if the archive does not hold `id`, or
    /// [`Error::NotAnAnchor`] if that frame has a reference.
    pub fn set_anchor(&mut self, id: &FrameId) -> Result<(), Error> {
        self.check_anchor(id)?;
        self.current = Some(*id);
        Ok(())
    }

    fn check_anchor(&self, id: &FrameId) -> Result<(), Error> {
        match self.catalog.entry(id)?.reference {
            None => Ok(()),
            Some(_) => Err(Error::NotAnAnchor(id.to_string())),
        }
    }

    /// Appends a replay against the current anchor and returns its id. A
    /// replay already in the archive is not stored again.
    ///
    /// # Errors
    ///
    /// See [`Archive::append_all`].
    pub fn append(&mut self, replay: &[u8]) -> Result<FrameId, Error> {
        Ok(self.append_all(&[replay])?[0])
    }

    /// Appends replays against the current anchor, encoding them in
    /// parallel, and returns their ids in order. Replays already in the
    /// archive are not stored again.
    ///
    /// Without a current anchor, the first replay that
    /// [makes a good anchor](is_good_anchor) is stored alone and becomes it;
    /// replays before it are stored alone.
    ///
    /// # Errors
    ///
    /// Returns an error if encoding fails or the file cannot be written.
    /// Frames written before the error stay in the archive.
    pub fn append_all(&mut self, replays: &[&[u8]]) -> Result<Vec<FrameId>, Error> {
        let ids: Vec<FrameId> = replays.par_iter().map(|r| FrameId::of(r)).collect();
        let new = self.new_replays(&ids);
        let rest = match self.current {
            Some(_) => &new[..],
            None => match new.iter().position(|&i| is_good_anchor(replays[i])) {
                Some(k) => {
                    let alone: Vec<_> = new[..=k].iter().map(|&i| (replays[i], None)).collect();
                    let anchor = self.write_frames(&alone)?.pop().and_then(|f| f.anchor());
                    let anchor = anchor.expect("a frame stored alone is an anchor");
                    self.current = Some(anchor.id());
                    self.cache.insert(anchor.id(), anchor);
                    &new[k + 1..]
                }
                None => &new[..],
            },
        };
        let plan: Vec<_> = rest.iter().map(|&i| (replays[i], self.current)).collect();
        self.write_frames(&plan)?;
        Ok(ids)
    }

    /// Stores a replay alone and makes it the current anchor. A replay
    /// already stored alone just becomes the current anchor.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotAnAnchor`] if the replay is already stored with a
    /// reference, and otherwise the errors of [`Archive::append_all`].
    pub fn append_anchor(&mut self, replay: &[u8]) -> Result<FrameId, Error> {
        let id = FrameId::of(replay);
        if self.catalog.by_id.contains_key(&id) {
            self.set_anchor(&id)?;
            return Ok(id);
        }
        let frame = self.write_frames(&[(replay, None)])?.pop();
        let anchor = frame.and_then(|f| f.anchor()).expect("stored alone");
        self.cache.insert(id, anchor);
        self.current = Some(id);
        Ok(id)
    }

    /// Appends a replay compressed against `anchor`, a frame of the archive
    /// stored without a reference, or alone if `None`. Does not change the
    /// current anchor. A replay already in the archive is not stored again.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] or [`Error::NotAnAnchor`] if `anchor`
    /// cannot be an anchor, and otherwise the errors of
    /// [`Archive::append_all`].
    pub fn append_against(
        &mut self,
        replay: &[u8],
        anchor: Option<&FrameId>,
    ) -> Result<FrameId, Error> {
        let id = FrameId::of(replay);
        if !self.catalog.by_id.contains_key(&id) {
            self.write_frames(&[(replay, anchor.copied())])?;
        }
        Ok(id)
    }

    /// Positions of the replays not yet in the archive, first copies only.
    fn new_replays(&self, ids: &[FrameId]) -> Vec<usize> {
        let mut seen = HashSet::new();
        (0..ids.len())
            .filter(|&i| !self.catalog.by_id.contains_key(&ids[i]) && seen.insert(ids[i]))
            .collect()
    }

    /// Encodes replays against the given anchors in parallel and appends
    /// them in order.
    fn write_frames(&mut self, plan: &[(&[u8], Option<FrameId>)]) -> Result<Vec<Frame>, Error> {
        let mut anchors = HashMap::new();
        for id in plan.iter().filter_map(|(_, anchor)| *anchor) {
            if let std::collections::hash_map::Entry::Vacant(slot) = anchors.entry(id) {
                self.check_anchor(&id)?;
                slot.insert(self.catalog.anchor(&self.file, &mut self.cache, &id)?);
            }
        }
        let options = self.options;
        let frames: Vec<Frame> = plan
            .par_iter()
            .map(|(replay, anchor)| {
                encode_frame(replay, &options, anchor.as_ref().map(|id| &anchors[id]))
            })
            .collect::<Result<_, Error>>()?;

        self.file.seek(SeekFrom::Start(self.end))?;
        for frame in &frames {
            self.file.write_all(frame.bytes())?;
            let info = frame.info();
            self.catalog.push(ArchiveEntry {
                id: info.id,
                offset: self.end,
                len: info.len,
                original_len: info.original_len,
                build: info.build,
                reference: info.reference,
                exact: info.exact,
            });
            self.end += info.len;
        }
        self.file.sync_data()?;
        Ok(frames)
    }

    /// Decodes a replay from the archive.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] if the archive does not hold `id`, and
    /// otherwise the errors of [`decode_frame`].
    pub fn get(&mut self, id: &FrameId) -> Result<Vec<u8>, Error> {
        self.catalog.get(&self.file, &mut self.cache, id)
    }

    /// Seals the archive: writes the index and the trailer, and syncs.
    ///
    /// # Errors
    ///
    /// Returns [`Error::Io`] if the file cannot be written.
    pub fn finish(mut self) -> Result<(), Error> {
        let index = write_index(&self.catalog.entries)?;
        let mut trailer = NoSeek::new(Vec::new());
        Trailer {
            index_offset: self.end,
            index_len: index.len() as u64,
            end: (),
        }
        .write(&mut trailer)
        .map_err(Error::from_binrw)?;
        self.file.seek(SeekFrom::Start(self.end))?;
        self.file.write_all(&index)?;
        self.file.write_all(&trailer.into_inner())?;
        self.file.sync_all()?;
        Ok(())
    }
}

/// Reads replays from an archive over any [`ReadAt`] source, sealed or not.
///
/// A sealed archive is read through its index; an unsealed one is walked
/// from the start (ignoring a frame cut short by a crash). Decoded anchors
/// are cached, so reading many replays of one build decodes its anchor once.
#[derive(Debug)]
pub struct ArchiveReader<R> {
    source: R,
    catalog: Catalog,
    cache: Mutex<HashMap<FrameId, Anchor>>,
}

impl<R: ReadAt> ArchiveReader<R> {
    /// Reads the archive's index, or walks its frames if it is not sealed.
    ///
    /// # Errors
    ///
    /// Returns [`Error::BadMagic`] if the source is not an archive, or an
    /// error if its index or a frame header is malformed.
    pub fn new(source: R) -> Result<Self, Error> {
        let size = source.size()?;
        check_header(&source, size)?;
        let tail_len = TRAILER_LEN.min(size - HEADER_LEN);
        let tail = source.read_at(size - tail_len, tail_len as usize)?;
        let entries = match read_trailer(&tail, size) {
            Ok(range) => {
                let len = usize::try_from(range.end - range.start)
                    .map_err(|_| Error::Malformed("oversized index"))?;
                read_index(&source.read_at(range.start, len)?)?
            }
            Err(Error::NotSealed) => scan(&source, size)?.entries,
            Err(error) => return Err(error),
        };
        Ok(Self {
            source,
            catalog: Catalog::new(entries),
            cache: Mutex::new(HashMap::new()),
        })
    }

    /// The frames in the archive, in the order they were appended.
    pub fn entries(&self) -> &[ArchiveEntry] {
        &self.catalog.entries
    }

    /// Decodes a replay from the archive.
    ///
    /// # Errors
    ///
    /// Returns [`Error::NotFound`] if the archive does not hold `id`, and
    /// otherwise the errors of [`decode_frame`].
    pub fn get(&self, id: &FrameId) -> Result<Vec<u8>, Error> {
        let mut cache = self.cache.lock().unwrap_or_else(|e| e.into_inner());
        self.catalog.get(&self.source, &mut cache, id)
    }

    /// The source the archive is read from.
    pub fn into_inner(self) -> R {
        self.source
    }
}
