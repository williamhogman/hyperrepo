//! A segment: one immutable file of frames with a sorted index in its
//! footer (FORMAT.md, "Blob segment").
//!
//! A segment is complete in itself: it carries the index of its frames.
//! It is what a batch insert writes and what a compaction produces. No
//! other code writes one, and a store takes no segment file from outside:
//! what a server sends a node is frames, which go through a batch.

use std::collections::HashSet;
use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};

use hr_core::ContentId;

use super::frame::{
    FRAME_HEADER_LEN, Frame, FrameEncoder, KEY_LEN, Key, hash_mismatch, id_of, key_of,
};
use crate::dir::{FileId, open_with_len};
use crate::error::{FrameError, StoreError};
use crate::hash::check_content;
use crate::mmap::Mmap;
use crate::table::{
    FANOUT_LEN, FileError, PRELUDE_LEN, Table, check_prelude, checksum, encode_fanout,
    encode_prelude, u32_at, u64_at, usize_at,
};

/// Extension of segment files.
pub(crate) const SEGMENT_EXT: &str = "seg";

const MAGIC: &[u8; 8] = b"HRSTBSEG";
/// Last bytes of every segment.
const END_MAGIC: &[u8; 8] = b"HRSTBEND";
/// Bytes of the trailer at the end of a segment.
const TRAILER_LEN: usize = 64;
/// Bytes of one index slot, in a segment footer and in an index run.
pub(crate) const SLOT_LEN: usize = 64;

/// Offsets inside the trailer.
const AT_FRAMES_END: usize = 0;
const AT_FRAME_COUNT: usize = 8;
const AT_STORED_BYTES: usize = 16;
const AT_REAL_BYTES: usize = 24;
const AT_FILE_LEN: usize = 32;
const AT_INDEX_CHECKSUM: usize = 40;
const AT_TRAILER_CHECKSUM: usize = 48;
const AT_END_MAGIC: usize = 56;

pub(crate) type SlotTable<'a> = Table<'a, SLOT_LEN, KEY_LEN>;

/// Where one blob's frame is: an index entry, decoded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Slot {
    pub(crate) key: Key,
    pub(crate) flags: u8,
    /// Number of the segment that holds the frame. Zero on disk in a
    /// segment's own footer, where it is implied.
    pub(crate) segment: u32,
    /// Offset of the frame header in the segment.
    pub(crate) offset: u64,
    pub(crate) stored_len: u64,
    pub(crate) real_len: u64,
}

impl Slot {
    pub(crate) fn encode(&self, segment: u32, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.key);
        out.push(self.flags);
        out.extend_from_slice(&[0; 2]);
        out.extend_from_slice(&segment.to_le_bytes());
        out.extend_from_slice(&self.offset.to_le_bytes());
        out.extend_from_slice(&self.stored_len.to_le_bytes());
        out.extend_from_slice(&self.real_len.to_le_bytes());
    }

    pub(crate) fn decode(entry: &[u8; SLOT_LEN]) -> Slot {
        // The fixed offsets below are all inside the 64-byte entry, so
        // these reads cannot fail; `unwrap_or` only satisfies the types.
        Slot {
            key: entry.first_chunk().copied().unwrap_or([0; KEY_LEN]),
            flags: entry[33],
            segment: u32_at(entry, 36).unwrap_or(0),
            offset: u64_at(entry, 40).unwrap_or(0),
            stored_len: u64_at(entry, 48).unwrap_or(0),
            real_len: u64_at(entry, 56).unwrap_or(0),
        }
    }
}

/// Totals of one segment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SegmentInfo {
    /// The segment's number in its store.
    pub number: u32,
    /// The segment file.
    pub path: PathBuf,
    /// Frames in the segment.
    pub frames: u64,
    /// Bytes the frames store, headers excluded.
    pub stored_bytes: u64,
    /// Bytes of content the frames decode to.
    pub real_bytes: u64,
    /// Length of the segment file.
    pub file_bytes: u64,
}

/// Writes one segment file: for a batch insert, and for a compaction.
///
/// The file is complete and synced when
/// [`SegmentBuilder::finish_with_slots`] returns; dropping the builder
/// before that removes the file. Content or a frame that is refused
/// leaves the builder as it was. A failed write to the file ends it: the
/// file is removed and every later call fails.
#[derive(Debug)]
pub(crate) struct SegmentBuilder {
    path: PathBuf,
    out: Option<BufWriter<File>>,
    /// `None` only while a call has it out; see `add`.
    encoder: Option<FrameEncoder>,
    slots: Vec<Slot>,
    keys: HashSet<Key>,
    offset: u64,
    stored_bytes: u64,
    real_bytes: u64,
}

impl SegmentBuilder {
    /// Creates the file at `path`, which must not exist.
    pub(crate) fn create(path: &Path) -> Result<SegmentBuilder, StoreError> {
        let file = File::create_new(path).map_err(StoreError::io("create segment", path))?;
        let mut prelude = Vec::with_capacity(PRELUDE_LEN);
        encode_prelude(MAGIC, &mut prelude);
        let mut builder = SegmentBuilder {
            path: path.to_owned(),
            out: Some(BufWriter::with_capacity(1 << 20, file)),
            encoder: Some(FrameEncoder::new()),
            slots: Vec::new(),
            keys: HashSet::new(),
            offset: 0,
            stored_bytes: 0,
            real_bytes: 0,
        };
        builder.write(&[&prelude])?;
        Ok(builder)
    }

    /// Appends `pieces` to the file. After a failed write the file may end
    /// in half a frame, so the builder gives the file up: it is removed,
    /// and every later call fails too.
    fn write(&mut self, pieces: &[&[u8]]) -> Result<(), StoreError> {
        let Some(out) = self.out.as_mut() else { return self.writable() };
        for piece in pieces {
            if let Err(source) = out.write_all(piece) {
                self.out = None;
                let _ = std::fs::remove_file(&self.path);
                return Err(StoreError::Io {
                    op: "write segment",
                    path: self.path.clone(),
                    source,
                });
            }
            self.offset += piece.len() as u64;
        }
        Ok(())
    }

    /// The error of a builder that gave its file up after a failed write.
    /// A batch asks before it commits: frames added before the failure
    /// are gone with the file, and so is a batch whose first write failed.
    pub(crate) fn writable(&self) -> Result<(), StoreError> {
        if self.out.is_some() {
            return Ok(());
        }
        Err(StoreError::Io {
            op: "write segment",
            path: self.path.clone(),
            source: io::Error::other("an earlier write to this segment failed"),
        })
    }

    /// True if this segment already holds a frame for `id`.
    pub(crate) fn contains(&self, id: &ContentId) -> bool {
        self.keys.contains(&key_of(id))
    }

    /// Frames added so far.
    pub(crate) fn frames(&self) -> u64 {
        self.slots.len() as u64
    }

    /// Bytes written so far: the size the file would have without its
    /// footer.
    pub(crate) fn bytes(&self) -> u64 {
        self.offset
    }

    /// Adds `content` under `id` after checking that it hashes to `id`
    /// ([`StoreError::HashMismatch`] otherwise; nothing is written then).
    /// Compresses it with zstd unless that does not make it smaller.
    /// Returns `false`, and writes nothing, if the segment already holds
    /// `id`.
    pub(crate) fn add(&mut self, id: &ContentId, content: &[u8]) -> Result<bool, StoreError> {
        if self.contains(id) {
            return Ok(false);
        }
        check_content(id, content).map_err(|actual| hash_mismatch(id, actual))?;
        // The encoder is moved out for the call so that the frame it
        // returns can borrow it while `self` is written to.
        let mut encoder = self.encoder.take().unwrap_or_else(FrameEncoder::new);
        let result = encoder.encode(id, content).and_then(|(header, stored)| {
            let flags = header[5];
            self.append(key_of(id), flags, content.len() as u64, &header, stored)
        });
        self.encoder = Some(encoder);
        result.map(|()| true)
    }

    /// Adds a frame exactly as it is, after decoding it and checking that
    /// the content hashes to the frame's id ([`StoreError::InvalidFrame`]
    /// otherwise). This is how a node stores what a server sent: verified,
    /// and never compressed again. Returns `false` if the segment already
    /// holds the id.
    pub(crate) fn add_frame(&mut self, frame: &Frame<'_>) -> Result<bool, StoreError> {
        if self.contains(&frame.id()) {
            return Ok(false);
        }
        frame.verify_content()?;
        self.add_frame_unverified(frame).map(|()| true)
    }

    /// Adds a frame whose content this process has verified before: a
    /// compaction copies frames between segments of one store.
    pub(crate) fn add_frame_unverified(&mut self, frame: &Frame<'_>) -> Result<(), StoreError> {
        let bytes = frame.as_bytes();
        let (header, stored) = bytes.split_at_checked(FRAME_HEADER_LEN).unwrap_or((bytes, &[]));
        self.append(key_of(&frame.id()), frame.flags(), frame.real_len(), header, stored)
    }

    fn append(
        &mut self,
        key: Key,
        flags: u8,
        real_len: u64,
        header: &[u8],
        stored: &[u8],
    ) -> Result<(), StoreError> {
        let slot = Slot {
            key,
            flags,
            segment: 0,
            offset: self.offset,
            stored_len: stored.len() as u64,
            real_len,
        };
        self.write(&[header, stored])?;
        self.keys.insert(key);
        self.slots.push(slot);
        self.stored_bytes += slot.stored_len;
        self.real_bytes += real_len;
        Ok(())
    }

    /// Writes the footer and syncs the file. Returns its totals and where
    /// each frame went, in key order.
    pub(crate) fn finish_with_slots(mut self) -> Result<(SegmentInfo, Vec<Slot>), StoreError> {
        let frames_end = self.offset;
        let mut slots = std::mem::take(&mut self.slots);
        slots.sort_unstable_by_key(|slot| slot.key);
        let mut footer = Vec::with_capacity(FANOUT_LEN + slots.len() * SLOT_LEN);
        encode_fanout(slots.iter().map(|slot| slot.key[0]), &mut footer);
        for slot in &slots {
            slot.encode(0, &mut footer);
        }
        let file_len = frames_end + (footer.len() + TRAILER_LEN) as u64;
        let mut trailer = Vec::with_capacity(TRAILER_LEN);
        for field in [frames_end, slots.len() as u64, self.stored_bytes, self.real_bytes, file_len]
        {
            trailer.extend_from_slice(&field.to_le_bytes());
        }
        trailer.extend_from_slice(&checksum(&footer).to_le_bytes());
        let trailer_sum = checksum(&trailer);
        trailer.extend_from_slice(&trailer_sum.to_le_bytes());
        trailer.extend_from_slice(END_MAGIC);
        self.write(&[&footer, &trailer])?;

        // `write` succeeded, so the file is still open.
        let Some(out) = self.out.take() else {
            return Err(StoreError::Io {
                op: "finish segment",
                path: self.path.clone(),
                source: io::Error::other("an earlier write to this segment failed"),
            });
        };
        // The file must be on disk before it gets a final name.
        out.into_inner()
            .map_err(io::IntoInnerError::into_error)
            .and_then(|file| file.sync_all())
            .map_err(|source| {
            // `Drop` no longer sees the file as open; remove it here.
            let _ = std::fs::remove_file(&self.path);
            StoreError::Io { op: "sync segment", path: self.path.clone(), source }
        })?;
        let info = SegmentInfo {
            number: 0,
            path: self.path.clone(),
            frames: slots.len() as u64,
            stored_bytes: self.stored_bytes,
            real_bytes: self.real_bytes,
            file_bytes: file_len,
        };
        Ok((info, slots))
    }
}

impl Drop for SegmentBuilder {
    fn drop(&mut self) {
        // Still open means never finished: the file is a torn segment.
        if self.out.take().is_some() {
            let _ = std::fs::remove_file(&self.path);
        }
    }
}

/// An open segment.
#[derive(Debug)]
pub(crate) struct Segment {
    number: u32,
    path: PathBuf,
    /// Which file `path` named when the segment was opened.
    file_id: FileId,
    map: Mmap,
    frames_end: usize,
    frame_count: usize,
    stored_bytes: u64,
    real_bytes: u64,
}

impl Segment {
    /// Maps the segment at `path` and checks its prelude, trailer and
    /// footer index. Frames are checked when they are read.
    pub(crate) fn open(path: PathBuf, number: u32) -> Result<Segment, FileError> {
        let (file, len, file_id) = open_with_len(&path).map_err(FileError::Io)?;
        let len = usize::try_from(len).map_err(|_| FileError::Damaged("too large to map"))?;
        let map = Mmap::map(&file, len).map_err(FileError::Io)?;
        let bytes = map.as_slice();
        check_prelude(bytes, MAGIC)?;
        let Some(trailer) = bytes.last_chunk::<TRAILER_LEN>() else {
            return Err(FileError::Damaged("shorter than a segment trailer"));
        };
        // A segment is written front to back and renamed only when synced,
        // so a missing or wrong trailer on a final name is damage.
        if trailer[AT_END_MAGIC..] != END_MAGIC[..] {
            return Err(FileError::Damaged("no end marker"));
        }
        if u64_at(trailer, AT_TRAILER_CHECKSUM) != Some(checksum(&trailer[..AT_TRAILER_CHECKSUM])) {
            return Err(FileError::Damaged("trailer checksum mismatch"));
        }
        if usize_at(trailer, AT_FILE_LEN) != Some(len) {
            return Err(FileError::Damaged("file length differs from the trailer"));
        }
        let frames_end = usize_at(trailer, AT_FRAMES_END)
            .filter(|&end| end >= PRELUDE_LEN)
            .ok_or(FileError::Damaged("frames end before they start"))?;
        let frame_count = usize_at(trailer, AT_FRAME_COUNT)
            .filter(|&count| u32::try_from(count).is_ok())
            .ok_or(FileError::Damaged("frame count out of range"))?;
        let footer = bytes
            .get(frames_end..len - TRAILER_LEN)
            .ok_or(FileError::Damaged("footer does not fit the file"))?;
        if u64_at(trailer, AT_INDEX_CHECKSUM) != Some(checksum(footer)) {
            return Err(FileError::Damaged("footer checksum mismatch"));
        }
        let Some(table) = SlotTable::new(footer, frame_count) else {
            return Err(FileError::Damaged("footer does not match the frame count"));
        };
        // The two sums of the trailer repeat what the slots state. They
        // are handed out as totals (`BlobStats`), so they are taken from
        // the slots, and a trailer that states other sums, or slots whose
        // lengths do not add up in 64 bits, is not a segment.
        let (mut stored_bytes, mut real_bytes) = (Some(0u64), Some(0u64));
        for entry in table.iter() {
            let slot = Slot::decode(entry);
            stored_bytes = stored_bytes.and_then(|sum| sum.checked_add(slot.stored_len));
            real_bytes = real_bytes.and_then(|sum| sum.checked_add(slot.real_len));
        }
        let (Some(stored_bytes), Some(real_bytes)) = (stored_bytes, real_bytes) else {
            return Err(FileError::Damaged("slot lengths overflow"));
        };
        if u64_at(trailer, AT_STORED_BYTES) != Some(stored_bytes)
            || u64_at(trailer, AT_REAL_BYTES) != Some(real_bytes)
        {
            return Err(FileError::Damaged("trailer sums differ from the slots"));
        }
        Ok(Segment {
            number,
            path,
            file_id,
            map,
            frames_end,
            frame_count,
            stored_bytes,
            real_bytes,
        })
    }

    pub(crate) fn number(&self) -> u32 {
        self.number
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The same segment under the name it was renamed to. A segment is
    /// opened and mapped under its temporary name, so that nothing that
    /// can fail stands between the rename and the snapshot that holds it.
    pub(crate) fn published_as(mut self, path: PathBuf) -> Segment {
        self.path = path;
        self
    }

    /// True if the segment's path still names the file this segment has
    /// mapped.
    pub(crate) fn is_current(&self) -> bool {
        FileId::of_path(&self.path) == Some(self.file_id)
    }

    pub(crate) fn file_len(&self) -> u64 {
        self.map.as_slice().len() as u64
    }

    /// Frames in the segment.
    pub(crate) fn frame_count(&self) -> u64 {
        self.frame_count as u64
    }

    /// Bytes the frames store, headers excluded.
    pub(crate) fn stored_bytes(&self) -> u64 {
        self.stored_bytes
    }

    /// Bytes of content the frames decode to.
    pub(crate) fn real_bytes(&self) -> u64 {
        self.real_bytes
    }

    pub(crate) fn info(&self) -> SegmentInfo {
        SegmentInfo {
            number: self.number,
            path: self.path.clone(),
            frames: self.frame_count as u64,
            stored_bytes: self.stored_bytes,
            real_bytes: self.real_bytes,
            file_bytes: self.file_len(),
        }
    }

    /// The footer index. `None` only if the mapped file changed after
    /// `open` checked it, which the format forbids.
    fn table(&self) -> Option<SlotTable<'_>> {
        let bytes = self.map.as_slice();
        SlotTable::new(bytes.get(self.frames_end..bytes.len() - TRAILER_LEN)?, self.frame_count)
    }

    fn slot_here(&self, entry: &[u8; SLOT_LEN]) -> Slot {
        Slot { segment: self.number, ..Slot::decode(entry) }
    }

    /// Where the frame of `key` is, if this segment holds one.
    pub(crate) fn find(&self, key: &Key) -> Option<Slot> {
        let (_, entry) = self.table()?.find(key)?;
        Some(self.slot_here(entry))
    }

    /// Every frame's slot, in key order.
    pub(crate) fn slots(&self) -> impl Iterator<Item = Slot> + '_ {
        self.table().into_iter().flat_map(|table| table.iter()).map(|entry| self.slot_here(entry))
    }

    /// The frame `slot` points at, with every byte checked against a
    /// checksum and its header compared with the slot: the id, lengths
    /// and flags must be the ones the index promised.
    pub(crate) fn frame(&self, slot: &Slot) -> Result<Frame<'_>, FrameError> {
        self.frame_view(slot, true)
    }

    /// [`Segment::frame`] for a read: the chunks of a chunked frame are
    /// left for the read to check as it decodes them.
    pub(crate) fn frame_for_read(&self, slot: &Slot) -> Result<Frame<'_>, FrameError> {
        self.frame_view(slot, false)
    }

    fn frame_view(&self, slot: &Slot, check_chunks: bool) -> Result<Frame<'_>, FrameError> {
        let bytes = usize::try_from(slot.offset)
            .ok()
            .zip(usize::try_from(slot.stored_len).ok())
            .and_then(|(offset, stored)| {
                let end = offset.checked_add(FRAME_HEADER_LEN)?.checked_add(stored)?;
                if offset < PRELUDE_LEN || end > self.frames_end {
                    return None;
                }
                self.map.as_slice().get(offset..end)
            })
            .ok_or(FrameError::Mismatch)?;
        let (frame, []) = Frame::view(bytes, check_chunks)? else {
            return Err(FrameError::Length);
        };
        if Some(frame.id()) != id_of(&slot.key)
            || frame.real_len() != slot.real_len
            || frame.flags() != slot.flags
        {
            return Err(FrameError::Mismatch);
        }
        Ok(frame)
    }

    /// Checks the whole segment: the frames tile the frame area exactly,
    /// every frame matches its slot, and every frame's content hashes to
    /// its id. Uses up to `threads` threads for the decoding and hashing,
    /// which is nearly all of the work.
    pub(crate) fn verify(&self, threads: usize) -> Result<(), StoreError> {
        let mut slots: Vec<Slot> = self.slots().collect();
        slots.sort_unstable_by_key(|slot| slot.offset);
        let invalid = |reason| StoreError::InvalidFile { path: self.path.clone(), reason };
        let mut at = PRELUDE_LEN as u64;
        for slot in &slots {
            if slot.offset != at {
                return Err(invalid("frames do not tile the frame area"));
            }
            at = at
                .checked_add(FRAME_HEADER_LEN as u64)
                .and_then(|end| end.checked_add(slot.stored_len))
                .ok_or(invalid("frame lengths overflow"))?;
        }
        if at != self.frames_end as u64 {
            return Err(invalid("frames do not tile the frame area"));
        }
        let check = |slots: &[Slot]| -> Result<(), StoreError> {
            for slot in slots {
                self.frame(slot).and_then(|frame| frame.verify_content()).map_err(|error| {
                    match id_of(&slot.key) {
                        Some(id) => StoreError::CorruptFrame {
                            id: id.into(),
                            path: self.path.clone(),
                            error,
                        },
                        None => invalid("index names an id of an unknown kind"),
                    }
                })?;
            }
            Ok(())
        };
        let threads = threads.clamp(1, slots.len().max(1));
        if threads == 1 {
            return check(&slots);
        }
        // Frames are in file order, so each thread reads one contiguous
        // range of the file.
        let chunk = slots.len().div_ceil(threads);
        std::thread::scope(|scope| {
            let workers: Vec<_> =
                slots.chunks(chunk).map(|part| scope.spawn(move || check(part))).collect();
            workers.into_iter().try_for_each(|worker| {
                worker.join().unwrap_or_else(|_| Err(invalid("verification thread panicked")))
            })
        })
    }
}
