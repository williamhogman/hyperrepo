//! A run: one immutable file of tree records with a sorted index
//! (FORMAT.md, "Tree run").
//!
//! The header, fanout and index are checked once, when the run is opened.
//! A record is checked on every read: its checksum and its key always, and
//! on its first read in a process every rule of its encoding as well. A
//! bit per record remembers that the rules were checked; it never excuses
//! the checksum, so bytes that change under the mapping after the first
//! read are an error and not a tree.

use std::fs::File;
use std::io::{self, BufWriter, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use hr_core::Oid;

use super::record::TreeView;
use crate::dir::{FileId, open_with_len};
use crate::error::{RecordError, StoreError};
use crate::mmap::Mmap;
use crate::table::{
    FANOUT_LEN, FileError, PRELUDE_LEN, Table, check_prelude, checksum, encode_fanout,
    encode_prelude, u32_at, u64_at, usize_at,
};

/// Extension of run files.
pub(crate) const RUN_EXT: &str = "run";

const MAGIC: &[u8; 8] = b"HRSTTRUN";
/// Bytes of the run header, prelude included.
const HEADER_LEN: usize = 64;
/// Bytes of one index entry: tree oid, record length, record offset.
const INDEX_ENTRY_LEN: usize = 32;

/// Offsets inside the run header.
const AT_RECORD_COUNT: usize = PRELUDE_LEN;
const AT_FILE_LEN: usize = 32;
const AT_INDEX_CHECKSUM: usize = 40;
/// Eight reserved zero bytes sit at 48, inside the header checksum.
const AT_HEADER_CHECKSUM: usize = 56;

type RunTable<'a> = Table<'a, INDEX_ENTRY_LEN, { Oid::LEN }>;

/// Where one record goes in a run that is being written.
#[derive(Debug, Clone, Copy)]
pub(crate) struct IndexItem {
    pub(crate) oid: Oid,
    /// Offset of the record from the start of the records area.
    pub(crate) offset: u64,
    pub(crate) len: u32,
}

/// Writes a complete run to `path` and syncs it. `index` names every
/// record with its place in the records area; `write_records` then writes
/// that area, in its own order, as exactly the bytes the index describes.
/// Returns the file length.
pub(crate) fn write_run(
    path: &Path,
    index: &mut [IndexItem],
    write_records: impl FnOnce(&mut BufWriter<File>) -> io::Result<()>,
) -> Result<u64, StoreError> {
    index.sort_unstable_by_key(|item| item.oid);
    let records_len: u64 = index.iter().map(|item| u64::from(item.len)).sum();
    let records_off = (HEADER_LEN + FANOUT_LEN + index.len() * INDEX_ENTRY_LEN) as u64;
    let file_len = records_off + records_len;

    let mut table = Vec::with_capacity(FANOUT_LEN + index.len() * INDEX_ENTRY_LEN);
    encode_fanout(index.iter().map(|item| item.oid.as_bytes()[0]), &mut table);
    for item in index.iter() {
        table.extend_from_slice(item.oid.as_bytes());
        table.extend_from_slice(&item.len.to_le_bytes());
        table.extend_from_slice(&(records_off + item.offset).to_le_bytes());
    }

    let mut header = Vec::with_capacity(HEADER_LEN);
    encode_prelude(MAGIC, &mut header);
    header.extend_from_slice(&(index.len() as u64).to_le_bytes());
    header.extend_from_slice(&file_len.to_le_bytes());
    header.extend_from_slice(&checksum(&table).to_le_bytes());
    header.extend_from_slice(&[0; 8]);
    let header_sum = checksum(&header[PRELUDE_LEN..]);
    header.extend_from_slice(&header_sum.to_le_bytes());

    let write = || -> io::Result<()> {
        let mut out = BufWriter::with_capacity(1 << 20, File::create_new(path)?);
        out.write_all(&header)?;
        out.write_all(&table)?;
        write_records(&mut out)?;
        // The file must be on disk before it gets its final name, or a
        // crash could leave a final name over missing bytes.
        out.into_inner().map_err(io::IntoInnerError::into_error)?.sync_all()
    };
    write().map_err(StoreError::io("write run", path))?;
    Ok(file_len)
}

/// An open run.
#[derive(Debug)]
pub(crate) struct Run {
    number: u32,
    path: PathBuf,
    /// Which file `path` named when the run was opened.
    file_id: FileId,
    map: Mmap,
    record_count: usize,
    /// One bit per record, in index order: set once the record has passed
    /// the full check in this process. A set bit saves the walk over the
    /// entries on later reads, never the checksum.
    verified: Box<[AtomicU64]>,
}

impl Run {
    /// Maps the run at `path` and checks its header, fanout and index.
    pub(crate) fn open(path: PathBuf, number: u32) -> Result<Run, FileError> {
        let (file, len, file_id) = open_with_len(&path).map_err(FileError::Io)?;
        let len = usize::try_from(len).map_err(|_| FileError::Damaged("too large to map"))?;
        let map = Mmap::map(&file, len).map_err(FileError::Io)?;
        let bytes = map.as_slice();
        check_prelude(bytes, MAGIC)?;
        let Some(header) = bytes.first_chunk::<HEADER_LEN>() else {
            return Err(FileError::Damaged("shorter than a run header"));
        };
        if u64_at(header, AT_HEADER_CHECKSUM)
            != Some(checksum(&header[PRELUDE_LEN..AT_HEADER_CHECKSUM]))
        {
            return Err(FileError::Damaged("header checksum mismatch"));
        }
        // A complete write never leaves a final name on a short file, so a
        // length that disagrees with the header is damage, not a torn tail.
        if usize_at(header, AT_FILE_LEN) != Some(len) {
            return Err(FileError::Damaged("file length differs from the header"));
        }
        let record_count = usize_at(header, AT_RECORD_COUNT)
            .filter(|&count| u32::try_from(count).is_ok())
            .ok_or(FileError::Damaged("record count out of range"))?;
        let table_bytes = record_count
            .checked_mul(INDEX_ENTRY_LEN)
            .and_then(|index_len| bytes.get(HEADER_LEN..HEADER_LEN + FANOUT_LEN + index_len))
            .ok_or(FileError::Damaged("index does not fit the file"))?;
        if u64_at(header, AT_INDEX_CHECKSUM) != Some(checksum(table_bytes)) {
            return Err(FileError::Damaged("index checksum mismatch"));
        }
        if RunTable::new(table_bytes, record_count).is_none() {
            return Err(FileError::Damaged("fanout does not match the record count"));
        }
        let verified = (0..record_count.div_ceil(64)).map(|_| AtomicU64::new(0)).collect();
        Ok(Run { number, path, file_id, map, record_count, verified })
    }

    pub(crate) fn number(&self) -> u32 {
        self.number
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// The same run under the name it was renamed to. A run is opened and
    /// mapped under its temporary name, so that nothing that can fail
    /// stands between the rename and the snapshot that holds the run.
    pub(crate) fn published_as(mut self, path: PathBuf) -> Run {
        self.path = path;
        self
    }

    /// True if the run's path still names the file this run has mapped.
    pub(crate) fn is_current(&self) -> bool {
        FileId::of_path(&self.path) == Some(self.file_id)
    }

    pub(crate) fn record_count(&self) -> usize {
        self.record_count
    }

    pub(crate) fn file_len(&self) -> u64 {
        self.map.as_slice().len() as u64
    }

    /// The index. `None` only if the mapped file changed after `open`
    /// checked it, which the format forbids.
    fn table(&self) -> Option<RunTable<'_>> {
        let end = HEADER_LEN + FANOUT_LEN + self.record_count * INDEX_ENTRY_LEN;
        RunTable::new(self.map.as_slice().get(HEADER_LEN..end)?, self.record_count)
    }

    fn record_bytes(&self, entry: &[u8; INDEX_ENTRY_LEN]) -> Option<&[u8]> {
        let len = usize::try_from(u32_at(entry, 20)?).ok()?;
        let offset = usize_at(entry, 24)?;
        self.map.as_slice().get(offset..offset.checked_add(len)?)
    }

    fn corrupt(&self, tree: &Oid, error: RecordError) -> StoreError {
        StoreError::CorruptRecord { tree: *tree, path: self.path.clone(), error }
    }

    /// True if the index names `oid`. Does not read the record.
    pub(crate) fn contains(&self, oid: &Oid) -> bool {
        self.table().is_some_and(|table| table.find(oid.as_bytes()).is_some())
    }

    /// The record of `oid`, or `None` if this run does not hold it.
    pub(crate) fn get(&self, oid: &Oid) -> Result<Option<TreeView<'_>>, StoreError> {
        let Some((position, entry)) = self.table().and_then(|table| table.find(oid.as_bytes()))
        else {
            return Ok(None);
        };
        let bytes =
            self.record_bytes(entry).ok_or_else(|| self.corrupt(oid, RecordError::Layout))?;
        let (word, bit) = (position / 64, 1u64 << (position % 64));
        let known_good =
            self.verified.get(word).is_some_and(|w| w.load(Ordering::Relaxed) & bit != 0);
        let view = if known_good {
            // The rules were checked once; the bytes are checked again,
            // every time: a record damaged after its first read must not
            // be handed out, and must not count as held when the same
            // record is offered again to repair it.
            TreeView::intact(bytes).map_err(|error| self.corrupt(oid, error))?
        } else {
            let view = TreeView::parse(bytes).map_err(|error| self.corrupt(oid, error))?;
            if let Some(w) = self.verified.get(word) {
                w.fetch_or(bit, Ordering::Relaxed);
            }
            view
        };
        // The index and the record must agree on the key, or a damaged
        // offset could hand out another tree's entries.
        if view.oid() != *oid {
            return Err(self.corrupt(oid, RecordError::Key));
        }
        Ok(Some(view))
    }

    /// Every record in index order (sorted by oid), as its key and raw
    /// bytes. `None` bytes mean the index entry points outside the file.
    pub(crate) fn records(&self) -> impl Iterator<Item = (Oid, Option<&[u8]>)> + '_ {
        self.table().into_iter().flat_map(|table| table.iter()).map(|entry| {
            let oid = Oid::from_bytes(entry[..20].first_chunk().copied().unwrap_or([0; 20]));
            (oid, self.record_bytes(entry))
        })
    }

    /// Every record's key, offset in the file and length, in index order.
    pub(crate) fn index(&self) -> impl Iterator<Item = (Oid, u64, u32)> + '_ {
        self.table().into_iter().flat_map(|table| table.iter()).map(|entry| {
            let oid = Oid::from_bytes(entry[..20].first_chunk().copied().unwrap_or([0; 20]));
            (oid, u64_at(entry, 24).unwrap_or(0), u32_at(entry, 20).unwrap_or(0))
        })
    }

    /// The bytes of the whole file, for copying records during a merge.
    pub(crate) fn bytes(&self) -> &[u8] {
        self.map.as_slice()
    }
}
