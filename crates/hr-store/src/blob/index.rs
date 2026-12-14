//! An index run: the merged, sorted index of several segments in one
//! file (FORMAT.md, "Blob index run").
//!
//! Every segment carries its own index, so an index run holds nothing that
//! cannot be rebuilt. It exists so that a lookup searches one table
//! instead of one per segment. A store keeps a few of them, in tiers of
//! growing size, each over its own set of segments.

use std::fs::File;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use super::frame::Key;
use super::segment::{SLOT_LEN, Slot, SlotTable};
use crate::dir::{FileId, open_with_len};
use crate::error::StoreError;
use crate::mmap::Mmap;
use crate::table::{
    FANOUT_LEN, FileError, PRELUDE_LEN, check_prelude, checksum, encode_fanout, encode_prelude,
    u32_at, u64_at, usize_at,
};

/// Extension of index run files.
pub(crate) const INDEX_EXT: &str = "idx";

const MAGIC: &[u8; 8] = b"HRSTBIDX";
/// Bytes of the index run header, prelude included.
const HEADER_LEN: usize = 64;

/// Offsets inside the header.
const AT_SLOT_COUNT: usize = PRELUDE_LEN;
const AT_SEGMENT_COUNT: usize = 32;
const AT_FILE_LEN: usize = 40;
const AT_BODY_CHECKSUM: usize = 48;
const AT_HEADER_CHECKSUM: usize = 56;

/// Writes a complete index run to `path` and syncs it. `covered` are the
/// numbers of the segments it indexes, ascending; `slots` are sorted by
/// key with one slot per key.
pub(crate) fn write_index(path: &Path, covered: &[u32], slots: &[Slot]) -> Result<(), StoreError> {
    let mut body = Vec::with_capacity(covered.len() * 4 + 4 + FANOUT_LEN + slots.len() * SLOT_LEN);
    for number in covered {
        body.extend_from_slice(&number.to_le_bytes());
    }
    body.resize(body.len().next_multiple_of(8), 0);
    encode_fanout(slots.iter().map(|slot| slot.key[0]), &mut body);
    for slot in slots {
        slot.encode(slot.segment, &mut body);
    }
    let mut header = Vec::with_capacity(HEADER_LEN);
    encode_prelude(MAGIC, &mut header);
    header.extend_from_slice(&(slots.len() as u64).to_le_bytes());
    header.extend_from_slice(&(covered.len() as u64).to_le_bytes());
    header.extend_from_slice(&((HEADER_LEN + body.len()) as u64).to_le_bytes());
    header.extend_from_slice(&checksum(&body).to_le_bytes());
    let header_sum = checksum(&header[PRELUDE_LEN..]);
    header.extend_from_slice(&header_sum.to_le_bytes());

    let write = || -> io::Result<()> {
        let mut file = File::create_new(path)?;
        file.write_all(&header)?;
        file.write_all(&body)?;
        // The file must be on disk before it gets its final name.
        file.sync_all()
    };
    write().map_err(StoreError::io("write index", path))
}

/// An open index run.
#[derive(Debug)]
pub(crate) struct IndexRun {
    number: u32,
    path: PathBuf,
    /// Which file `path` named when the run was opened.
    file_id: FileId,
    map: Mmap,
    /// Numbers of the segments this run indexes, ascending.
    covered: Vec<u32>,
    slot_count: usize,
    /// Offset of the fanout in the file.
    table_at: usize,
}

impl IndexRun {
    /// Maps the index run at `path` and checks all of it.
    pub(crate) fn open(path: PathBuf, number: u32) -> Result<IndexRun, FileError> {
        let (file, len, file_id) = open_with_len(&path).map_err(FileError::Io)?;
        let len = usize::try_from(len).map_err(|_| FileError::Damaged("too large to map"))?;
        let map = Mmap::map(&file, len).map_err(FileError::Io)?;
        let bytes = map.as_slice();
        check_prelude(bytes, MAGIC)?;
        let Some(header) = bytes.first_chunk::<HEADER_LEN>() else {
            return Err(FileError::Damaged("shorter than an index header"));
        };
        if u64_at(header, AT_HEADER_CHECKSUM)
            != Some(checksum(&header[PRELUDE_LEN..AT_HEADER_CHECKSUM]))
        {
            return Err(FileError::Damaged("header checksum mismatch"));
        }
        if usize_at(header, AT_FILE_LEN) != Some(len) {
            return Err(FileError::Damaged("file length differs from the header"));
        }
        let body = &bytes[HEADER_LEN..];
        if u64_at(header, AT_BODY_CHECKSUM) != Some(checksum(body)) {
            return Err(FileError::Damaged("body checksum mismatch"));
        }
        let slot_count = usize_at(header, AT_SLOT_COUNT)
            .filter(|&count| u32::try_from(count).is_ok())
            .ok_or(FileError::Damaged("slot count out of range"))?;
        let covered_len = usize_at(header, AT_SEGMENT_COUNT)
            .and_then(|count| count.checked_mul(4))
            .and_then(|len| len.checked_next_multiple_of(8))
            .filter(|&len| len <= body.len())
            .ok_or(FileError::Damaged("segment list does not fit the file"))?;
        let segment_count = usize_at(header, AT_SEGMENT_COUNT).unwrap_or(0);
        let covered: Vec<u32> = (0..segment_count).filter_map(|i| u32_at(body, i * 4)).collect();
        if covered.len() != segment_count || !covered.is_sorted_by(|a, b| a < b) {
            return Err(FileError::Damaged("segment list is not ascending"));
        }
        let table_at = HEADER_LEN + covered_len;
        if SlotTable::new(&bytes[table_at..], slot_count).is_none() {
            return Err(FileError::Damaged("index does not match the slot count"));
        }
        Ok(IndexRun { number, path, file_id, map, covered, slot_count, table_at })
    }

    pub(crate) fn number(&self) -> u32 {
        self.number
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The same index run under the name it was renamed to; see
    /// `Segment::published_as`.
    pub(crate) fn published_as(mut self, path: PathBuf) -> IndexRun {
        self.path = path;
        self
    }

    /// True if the run's path still names the file this run has mapped.
    pub(crate) fn is_current(&self) -> bool {
        FileId::of_path(&self.path) == Some(self.file_id)
    }

    pub(crate) fn file_len(&self) -> u64 {
        self.map.as_slice().len() as u64
    }

    /// Slots in the run: one per blob of the segments it covers.
    pub(crate) fn slot_count(&self) -> usize {
        self.slot_count
    }

    /// Numbers of the segments this run indexes, ascending.
    pub(crate) fn covered(&self) -> &[u32] {
        &self.covered
    }

    pub(crate) fn covers(&self, segment: u32) -> bool {
        self.covered.binary_search(&segment).is_ok()
    }

    /// The slot table. `None` only if the mapped file changed after
    /// `open` checked it, which the format forbids.
    fn table(&self) -> Option<SlotTable<'_>> {
        SlotTable::new(self.map.as_slice().get(self.table_at..)?, self.slot_count)
    }

    /// Where the frame of `key` is, if a covered segment holds one.
    pub(crate) fn find(&self, key: &Key) -> Option<Slot> {
        let (_, entry) = self.table()?.find(key)?;
        Some(Slot::decode(entry))
    }
}
