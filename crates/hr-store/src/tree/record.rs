//! The encoded tree record: one git tree with what the mount needs.
//!
//! A record is the tree's entries in git tree order, as fixed-width
//! headers followed by an LFS table and a name area (FORMAT.md, "Tree
//! record"). [`TreeView`] reads one straight from mapped bytes: a lookup is
//! a binary search over the headers and allocates nothing; iteration is a
//! linear scan. [`RecordBuilder`] is the only encoder.
//!
//! The encoded record is also the unit a server sends to a node: it names
//! its own tree oid, carries its checksum, and can reproduce the exact git
//! tree object, so the receiver can check it against the oid.

use std::cmp::Ordering;

use hr_core::{Mode, Oid, Sha256, TreeEntryRef, tree_object, tree_order_cmp};

use crate::error::RecordError;
use crate::hash::{finish_oid, git_object_hasher};
use crate::table::{checksum, u16_at, u32_at, u64_at};

/// Bytes of the record header.
pub(crate) const HEADER_LEN: usize = 40;
/// Bytes of one entry header.
const ENTRY_LEN: usize = 40;
/// Bytes of one LFS table row: a SHA-256.
const LFS_LEN: usize = 32;
/// The LFS slot of an entry that has no LFS content.
const NO_LFS: u32 = u32::MAX;
/// Records are padded to this many bytes, so that every record starts
/// aligned in its run.
const ALIGN: usize = 8;

/// Offsets inside the record header.
const AT_CHECKSUM: usize = 0;
const AT_OID: usize = 8;
const AT_ENTRY_COUNT: usize = 28;
const AT_LFS_COUNT: usize = 32;
const AT_NAMES_LEN: usize = 36;

/// One entry header, decoded. Plain values; the name and the LFS id are
/// still references into the record.
#[derive(Clone, Copy)]
struct RawEntry {
    size: u64,
    name_off: u32,
    name_len: u16,
    raw_mode: u16,
    oid: Oid,
    lfs_slot: u32,
}

impl RawEntry {
    fn decode(header: &[u8; ENTRY_LEN]) -> RawEntry {
        // The fixed offsets below are all inside the 40-byte header, so
        // these reads cannot fail; `unwrap_or` only satisfies the types.
        RawEntry {
            size: u64_at(header, 0).unwrap_or(0),
            name_off: u32_at(header, 8).unwrap_or(0),
            name_len: u16_at(header, 12).unwrap_or(0),
            raw_mode: u16_at(header, 14).unwrap_or(0),
            oid: Oid::from_bytes(header[16..36].first_chunk().copied().unwrap_or([0; 20])),
            lfs_slot: u32_at(header, 36).unwrap_or(NO_LFS),
        }
    }

    fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.size.to_le_bytes());
        out.extend_from_slice(&self.name_off.to_le_bytes());
        out.extend_from_slice(&self.name_len.to_le_bytes());
        out.extend_from_slice(&self.raw_mode.to_le_bytes());
        out.extend_from_slice(self.oid.as_bytes());
        out.extend_from_slice(&self.lfs_slot.to_le_bytes());
    }

    fn is_tree(&self) -> bool {
        Mode::raw_is_tree(u32::from(self.raw_mode))
    }

    /// The mode to order this entry by: only a tree gets the implicit
    /// trailing slash, so every other kind orders like a regular file.
    fn order_mode(&self) -> Mode {
        if self.is_tree() { Mode::Tree } else { Mode::Regular }
    }
}

/// A zero-copy view of one encoded tree record.
///
/// `Copy`, and nothing on the heap. Accessors return an error instead of
/// panicking if the bytes turn out to be damaged. A view made by
/// [`TreeView::parse`] was checked in full; a view handed out by the store
/// passed its checksum at that moment, on every read, and was checked in
/// full before it was stored. An error after that means the underlying
/// file changed while the view was held.
#[derive(Debug, Clone, Copy)]
pub struct TreeView<'a> {
    bytes: &'a [u8],
    entries: &'a [u8],
    lfs: &'a [u8],
    names: &'a [u8],
}

impl<'a> TreeView<'a> {
    /// Checks only what is needed to read fields safely: the length and
    /// the three counts. O(1). Never enough to hand a record out: the
    /// checksum of [`TreeView::intact`] comes after it.
    fn layout(bytes: &'a [u8]) -> Result<TreeView<'a>, RecordError> {
        if bytes.len() < HEADER_LEN
            || !bytes.len().is_multiple_of(ALIGN)
            || u32::try_from(bytes.len()).is_err()
        {
            return Err(RecordError::Length { len: bytes.len() });
        }
        let count = |at| u32_at(bytes, at).and_then(|n| usize::try_from(n).ok());
        let (Some(entry_count), Some(lfs_count), Some(names_len)) =
            (count(AT_ENTRY_COUNT), count(AT_LFS_COUNT), count(AT_NAMES_LEN))
        else {
            return Err(RecordError::Layout);
        };
        let body = &bytes[HEADER_LEN..];
        let split = |bytes: &'a [u8], len: Option<usize>| bytes.split_at_checked(len?);
        let Some((entries, rest)) = split(body, entry_count.checked_mul(ENTRY_LEN)) else {
            return Err(RecordError::Layout);
        };
        let Some((lfs, rest)) = split(rest, lfs_count.checked_mul(LFS_LEN)) else {
            return Err(RecordError::Layout);
        };
        let Some((names, padding)) = split(rest, Some(names_len)) else {
            return Err(RecordError::Layout);
        };
        if padding.len() >= ALIGN || padding.iter().any(|&b| b != 0) {
            return Err(RecordError::Layout);
        }
        Ok(TreeView { bytes, entries, lfs, names })
    }

    /// Checks that the bytes are the bytes that were written: the layout
    /// and the checksum, nothing else. O(record length) at memory speed.
    /// A record that passes was checked in full before it was written,
    /// so a read after the first one and a compaction that copies the
    /// record need no more than this, and no read gets less.
    pub(crate) fn intact(bytes: &'a [u8]) -> Result<TreeView<'a>, RecordError> {
        let view = TreeView::layout(bytes)?;
        if u64_at(bytes, AT_CHECKSUM) != Some(checksum(&bytes[AT_OID..])) {
            return Err(RecordError::Checksum);
        }
        Ok(view)
    }

    /// Checks an encoded record in full: checksum, layout, every entry's
    /// rules, git tree order and the canonical encoding. O(entries).
    ///
    /// This does not prove that the entries are those of the git tree the
    /// record names; [`TreeView::verify_git_hash`] does.
    pub fn parse(bytes: &'a [u8]) -> Result<TreeView<'a>, RecordError> {
        let view = TreeView::intact(bytes)?;
        let mut name_off = 0usize;
        let mut lfs_slot = 0u32;
        let mut previous: Option<(&[u8], Mode)> = None;
        for index in 0..view.len() {
            let raw = view.raw(index)?;
            let entry = view.decode_checked(index, &raw)?;
            // Canonical encoding: names and LFS rows are laid out in entry
            // order with no gaps, so one tree has exactly one encoding.
            if usize::try_from(raw.name_off).ok() != Some(name_off) {
                return Err(RecordError::Reference { index });
            }
            name_off += entry.name().len();
            if entry.lfs().is_some() {
                if raw.lfs_slot != lfs_slot {
                    return Err(RecordError::Reference { index });
                }
                lfs_slot += 1;
            }
            let order_mode = raw.order_mode();
            if let Some((prev_name, prev_mode)) = previous
                && tree_order_cmp(prev_name, prev_mode, entry.name(), order_mode) != Ordering::Less
            {
                return Err(RecordError::Order { index });
            }
            // A directory `a` sorts as `a/`, away from a file `a`, so the
            // order check alone lets both through. Git cannot check out
            // such a tree; refuse it.
            if raw.is_tree() && view.search(entry.name(), Mode::Regular, 0)?.is_ok() {
                return Err(RecordError::DuplicateName { index });
            }
            previous = Some((entry.name(), order_mode));
        }
        if name_off != view.names.len() || usize::try_from(lfs_slot).ok() != Some(view.lfs_len()) {
            return Err(RecordError::Layout);
        }
        Ok(view)
    }

    /// The git tree oid this record is stored under.
    #[must_use]
    pub fn oid(&self) -> Oid {
        Oid::from_bytes(self.bytes[AT_OID..AT_OID + 20].first_chunk().copied().unwrap_or([0; 20]))
    }

    /// Number of entries.
    #[must_use]
    pub fn len(&self) -> usize {
        self.entries.len() / ENTRY_LEN
    }

    /// True for the empty tree.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// The encoded record: what a run stores and what a server sends.
    #[must_use]
    pub fn as_bytes(&self) -> &'a [u8] {
        self.bytes
    }

    fn lfs_len(&self) -> usize {
        self.lfs.len() / LFS_LEN
    }

    fn raw(&self, index: usize) -> Result<RawEntry, RecordError> {
        index
            .checked_mul(ENTRY_LEN)
            .and_then(|at| self.entries.get(at..))
            .and_then(|rest| rest.first_chunk::<ENTRY_LEN>())
            .map(RawEntry::decode)
            .ok_or(RecordError::Reference { index })
    }

    fn name_of(&self, index: usize, raw: &RawEntry) -> Result<&'a [u8], RecordError> {
        let start = usize::try_from(raw.name_off).ok();
        start
            .and_then(|start| self.names.get(start..start.checked_add(usize::from(raw.name_len))?))
            .ok_or(RecordError::Reference { index })
    }

    /// The parts of an entry that live outside its header: name, canonical
    /// mode and LFS id. Bound-checked, so damaged bytes give an error.
    fn parts(
        &self,
        index: usize,
        raw: &RawEntry,
    ) -> Result<(&'a [u8], Mode, Option<Sha256>), RecordError> {
        let name = self.name_of(index, raw)?;
        let mode = Mode::canonicalize(u32::from(raw.raw_mode))
            .map_err(|_| RecordError::Mode { index, raw: u32::from(raw.raw_mode) })?;
        let lfs = if raw.lfs_slot == NO_LFS {
            None
        } else {
            let row = usize::try_from(raw.lfs_slot)
                .ok()
                .and_then(|slot| slot.checked_mul(LFS_LEN))
                .and_then(|at| self.lfs.get(at..))
                .and_then(|rest| rest.first_chunk::<LFS_LEN>())
                .ok_or(RecordError::Reference { index })?;
            Some(Sha256::from_bytes(*row))
        };
        Ok((name, mode, lfs))
    }

    /// Decodes an entry and checks every rule of a tree entry. Only the
    /// full check of a record pays for this.
    fn decode_checked(
        &self,
        index: usize,
        raw: &RawEntry,
    ) -> Result<TreeEntryRef<'a>, RecordError> {
        let (name, mode, lfs) = self.parts(index, raw)?;
        TreeEntryRef::new(name, mode, raw.oid, raw.size, lfs)
            .map_err(|error| RecordError::Entry { index, error })
    }

    /// The entry at `index`, in git tree order.
    pub fn entry(&self, index: usize) -> Result<TreeEntryRef<'a>, RecordError> {
        let raw = self.raw(index)?;
        let (name, mode, lfs) = self.parts(index, &raw)?;
        // The rules of a tree entry were checked when the record was
        // checked in full, and the record's checksum was checked when
        // this view was handed out; a lookup does not scan the name again.
        Ok(TreeEntryRef::from_validated(name, mode, raw.oid, raw.size, lfs))
    }

    /// All entries in git tree order. The item is a `Result` because the
    /// bytes are read lazily; see [`TreeView`].
    pub fn iter(
        &self,
    ) -> impl ExactSizeIterator<Item = Result<TreeEntryRef<'a>, RecordError>> + use<'a> {
        let view = *self;
        (0..view.len()).map(move |index| view.entry(index))
    }

    /// What entry `index` is ordered by: its name and whether it is a
    /// tree. A search probe reads these three header fields and the name,
    /// and leaves the rest of the entry alone.
    fn order_key(&self, index: usize) -> Result<(&'a [u8], Mode), RecordError> {
        let fields = index
            .checked_mul(ENTRY_LEN)
            .and_then(|at| self.entries.get(at + 8..at + 16))
            .ok_or(RecordError::Reference { index })?;
        let name_off = u32_at(fields, 0).and_then(|off| usize::try_from(off).ok());
        let name_len = u16_at(fields, 4).map(usize::from);
        let raw_mode = u16_at(fields, 6).unwrap_or(0);
        let name = name_off
            .zip(name_len)
            .and_then(|(start, len)| self.names.get(start..start.checked_add(len)?))
            .ok_or(RecordError::Reference { index })?;
        let mode = if Mode::raw_is_tree(u32::from(raw_mode)) { Mode::Tree } else { Mode::Regular };
        Ok((name, mode))
    }

    /// Binary search in `from..len` for `name` ordered as an entry of mode
    /// `as_mode`. `Ok(index)` is an entry that compares equal, `Err(index)`
    /// the insertion point.
    fn search(
        &self,
        name: &[u8],
        as_mode: Mode,
        from: usize,
    ) -> Result<Result<usize, usize>, RecordError> {
        let (mut lo, mut hi) = (from, self.len());
        while lo < hi {
            let mid = lo + (hi - lo) / 2;
            let (entry_name, entry_mode) = self.order_key(mid)?;
            match tree_order_cmp(entry_name, entry_mode, name, as_mode) {
                Ordering::Less => lo = mid + 1,
                Ordering::Greater => hi = mid,
                Ordering::Equal => return Ok(Ok(mid)),
            }
        }
        Ok(Err(lo))
    }

    /// The position of the entry called `name` among the entries, in git
    /// tree order, or `None` if the tree has no such entry. No
    /// allocation, no parsing: a binary search over the entry headers.
    /// [`TreeView::entry`] reads the entry at a position in O(1), so a
    /// mount that keeps the position of a file's entry answers later
    /// requests for it without searching again.
    ///
    /// Git orders a directory as if its name ended in `/`, so the position
    /// of `name` depends on a kind the caller does not know. The search
    /// first looks for `name` as a file; a directory of that name can only
    /// sit at or after the point where the file would be, so a second
    /// search over that tail finds it. Most lookups end in the first.
    pub fn position(&self, name: &[u8]) -> Result<Option<usize>, RecordError> {
        let found = match self.search(name, Mode::Regular, 0)? {
            Ok(index) => Some(index),
            Err(insertion) => self.search(name, Mode::Tree, insertion)?.ok(),
        };
        let Some(index) = found else { return Ok(None) };
        // The order treats a directory `a` and the bytes `a/` alike. No
        // entry name holds a slash, so such a query matches nothing.
        let (entry_name, _) = self.order_key(index)?;
        Ok((entry_name == name).then_some(index))
    }

    /// Finds the entry called `name`: [`TreeView::position`], then
    /// [`TreeView::entry`].
    pub fn lookup(&self, name: &[u8]) -> Result<Option<TreeEntryRef<'a>>, RecordError> {
        match self.position(name)? {
            Some(index) => self.entry(index).map(Some),
            None => Ok(None),
        }
    }

    /// Feeds the body of the git tree object these entries encode to
    /// `sink`, piece by piece, without building it.
    fn git_tree_body(&self, mut sink: impl FnMut(&[u8])) -> Result<(), RecordError> {
        for index in 0..self.len() {
            let raw = self.raw(index)?;
            let name = self.name_of(index, &raw)?;
            tree_object::write_entry(u32::from(raw.raw_mode), name, &raw.oid, &mut sink);
        }
        Ok(())
    }

    /// The oid of the git tree object these entries encode: the SHA-1 of
    /// `tree <length>\0` and, per entry, the mode in octal, a space, the
    /// name, a NUL and the 20-byte oid. Sizes and LFS ids play no part.
    pub fn git_tree_oid(&self) -> Result<Oid, RecordError> {
        let mut len = 0u64;
        self.git_tree_body(|piece| len += piece.len() as u64)?;
        let mut hasher = git_object_hasher(b"tree", len);
        self.git_tree_body(|piece| sha1::Digest::update(&mut hasher, piece))?;
        Ok(finish_oid(hasher))
    }

    /// Appends the body of the git tree object these entries encode (what
    /// `git cat-file tree` prints) to `out`.
    pub fn write_git_tree(&self, out: &mut Vec<u8>) -> Result<(), RecordError> {
        self.git_tree_body(|piece| out.extend_from_slice(piece))
    }

    /// Checks that the entries are those of the git tree the record names:
    /// rebuilds the tree object and compares its SHA-1 with the key.
    pub fn verify_git_hash(&self) -> Result<(), RecordError> {
        let actual = self.git_tree_oid()?;
        let expected = self.oid();
        if actual == expected { Ok(()) } else { Err(RecordError::GitHash { expected, actual }) }
    }
}

/// Encodes tree records. One builder encodes any number of records, one
/// after the other, and reuses its buffers.
///
/// ```
/// use hr_core::{Mode, Oid, TreeEntryRef};
/// use hr_store::{RecordBuilder, TreeView};
///
/// let blob: Oid = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391".parse()?;
/// let mut builder = RecordBuilder::new();
/// builder.push(&TreeEntryRef::new(b"empty.txt", Mode::Regular, blob, 0, None)?)?;
/// // The key is the oid of the git tree with exactly these entries.
/// let tree: Oid = "c5a4a5f2a4b5c0c6d1b5f0d4d0f0c2c3d3d0e3a4".parse()?;
/// let record = builder.finish(&tree)?;
/// let view = TreeView::parse(record)?;
/// assert_eq!(view.lookup(b"empty.txt")?.map(|e| e.size()), Some(0));
/// assert!(view.verify_git_hash().is_err(), "the key above is made up");
/// # Ok::<(), Box<dyn std::error::Error>>(())
/// ```
#[derive(Debug, Default)]
pub struct RecordBuilder {
    entries: Vec<u8>,
    lfs: Vec<u8>,
    names: Vec<u8>,
    out: Vec<u8>,
}

impl RecordBuilder {
    /// A builder with empty buffers.
    #[must_use]
    pub fn new() -> RecordBuilder {
        RecordBuilder::default()
    }

    /// Adds the next entry in git tree order, with the mode git would
    /// write for it today.
    pub fn push(&mut self, entry: &TreeEntryRef<'_>) -> Result<(), RecordError> {
        self.push_with_raw_mode(entry, entry.mode().as_u32())
    }

    /// Adds the next entry in git tree order, with the mode exactly as the
    /// git tree object states it.
    ///
    /// Old trees hold modes such as `100664`, which git reads as `100644`.
    /// The record keeps the raw mode so that it can reproduce the tree
    /// object and its hash; `raw_mode` must canonicalize to the entry's
    /// mode.
    pub fn push_with_raw_mode(
        &mut self,
        entry: &TreeEntryRef<'_>,
        raw_mode: u32,
    ) -> Result<(), RecordError> {
        if Mode::canonicalize(raw_mode) != Ok(entry.mode()) {
            return Err(RecordError::RawMode { raw: raw_mode });
        }
        let raw_mode =
            u16::try_from(raw_mode).map_err(|_| RecordError::RawMode { raw: raw_mode })?;
        let name = entry.name();
        let name_len =
            u16::try_from(name.len()).map_err(|_| RecordError::NameTooLong { len: name.len() })?;
        let name_off = u32::try_from(self.names.len()).map_err(|_| RecordError::TooLarge)?;
        let lfs_slot = match entry.lfs() {
            None => NO_LFS,
            Some(sha256) => {
                let slot = u32::try_from(self.lfs.len() / LFS_LEN)
                    .ok()
                    .filter(|&slot| slot != NO_LFS)
                    .ok_or(RecordError::TooLarge)?;
                self.lfs.extend_from_slice(sha256.as_bytes());
                slot
            }
        };
        RawEntry { size: entry.size(), name_off, name_len, raw_mode, oid: *entry.oid(), lfs_slot }
            .encode(&mut self.entries);
        self.names.extend_from_slice(name);
        Ok(())
    }

    /// Encodes the entries pushed since the last `finish` as the record of
    /// `tree`, checks it with [`TreeView::parse`], and returns the bytes.
    /// The builder is empty again afterwards, also on error.
    ///
    /// The check covers order, names and sizes. It does not hash: whether
    /// the entries really are the git tree `tree` is checked when the
    /// record is inserted into a store.
    pub fn finish(&mut self, tree: &Oid) -> Result<&[u8], RecordError> {
        let result = self.encode(tree);
        self.entries.clear();
        self.lfs.clear();
        self.names.clear();
        result?;
        TreeView::parse(&self.out)?;
        Ok(&self.out)
    }

    fn encode(&mut self, tree: &Oid) -> Result<(), RecordError> {
        let entry_count =
            u32::try_from(self.entries.len() / ENTRY_LEN).map_err(|_| RecordError::TooLarge)?;
        let lfs_count =
            u32::try_from(self.lfs.len() / LFS_LEN).map_err(|_| RecordError::TooLarge)?;
        let names_len = u32::try_from(self.names.len()).map_err(|_| RecordError::TooLarge)?;
        let out = &mut self.out;
        out.clear();
        out.extend_from_slice(&[0; AT_OID]);
        out.extend_from_slice(tree.as_bytes());
        out.extend_from_slice(&entry_count.to_le_bytes());
        out.extend_from_slice(&lfs_count.to_le_bytes());
        out.extend_from_slice(&names_len.to_le_bytes());
        out.extend_from_slice(&self.entries);
        out.extend_from_slice(&self.lfs);
        out.extend_from_slice(&self.names);
        out.resize(out.len().next_multiple_of(ALIGN), 0);
        if u32::try_from(out.len()).is_err() {
            return Err(RecordError::TooLarge);
        }
        let sum = checksum(&out[AT_OID..]);
        out[AT_CHECKSUM..AT_OID].copy_from_slice(&sum.to_le_bytes());
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use hr_core::{EntryError, PathError};

    use super::*;

    fn oid(byte: u8) -> Oid {
        Oid::from_bytes([byte; 20])
    }

    fn entry(name: &[u8], mode: Mode) -> TreeEntryRef<'_> {
        let size = if matches!(mode, Mode::Tree | Mode::Gitlink) { 0 } else { name.len() as u64 };
        TreeEntryRef::new(name, mode, oid(name[0]), size, None).unwrap()
    }

    fn record(entries: &[TreeEntryRef<'_>]) -> Vec<u8> {
        let mut builder = RecordBuilder::new();
        for e in entries {
            builder.push(e).unwrap();
        }
        builder.finish(&oid(0xaa)).unwrap().to_vec()
    }

    #[test]
    fn round_trips_every_kind_of_entry() {
        let sha = Sha256::from_bytes([7; 32]);
        let entries = [
            entry(b"a", Mode::Tree),
            entry(b"a.txt", Mode::Regular),
            TreeEntryRef::new(b"big.bin", Mode::Regular, oid(2), 5_000_000_000, Some(sha)).unwrap(),
            entry(b"link", Mode::Symlink),
            entry(b"run.sh", Mode::Executable),
            entry(b"sub", Mode::Gitlink),
        ];
        // `a` is a directory and sorts as `a/`, after `a.txt`.
        let mut sorted = entries.to_vec();
        sorted.sort_by(TreeEntryRef::cmp_tree_order);
        assert_eq!(sorted[0].name(), b"a.txt");
        let bytes = record(&sorted);
        assert_eq!(bytes.len() % 8, 0);
        let view = TreeView::parse(&bytes).unwrap();
        assert_eq!(view.oid(), oid(0xaa));
        assert_eq!(view.len(), 6);
        assert!(!view.is_empty());
        assert_eq!(view.as_bytes(), &bytes[..]);
        let read: Vec<_> = view.iter().map(Result::unwrap).collect();
        assert_eq!(read, sorted);
        for e in &sorted {
            assert_eq!(view.lookup(e.name()).unwrap(), Some(*e));
        }
        for absent in [&b"b"[..], b"", b"a.", b"a/", b"zzz", b"A"] {
            assert_eq!(view.lookup(absent).unwrap(), None);
        }
        assert!(view.entry(6).is_err());
    }

    #[test]
    fn the_empty_tree() {
        let bytes = record(&[]);
        assert_eq!(bytes.len(), HEADER_LEN);
        let view = TreeView::parse(&bytes).unwrap();
        assert!(view.is_empty());
        assert_eq!(view.lookup(b"x").unwrap(), None);
        // The well-known oid of git's empty tree.
        let empty: Oid = "4b825dc642cb6eb9a060e54bf8d69288fbee4904".parse().unwrap();
        assert_eq!(view.git_tree_oid().unwrap(), empty);
        assert_eq!(
            view.verify_git_hash(),
            Err(RecordError::GitHash { expected: oid(0xaa), actual: empty })
        );
    }

    #[test]
    fn lookup_finds_directories_past_names_that_sort_between() {
        // `d`, `d-x` and `d.y` all sort before the directory `d/`.
        let entries =
            [entry(b"d-x", Mode::Regular), entry(b"d.y", Mode::Regular), entry(b"d", Mode::Tree)];
        let bytes = record(&entries);
        let view = TreeView::parse(&bytes).unwrap();
        assert_eq!(view.lookup(b"d").unwrap().unwrap().mode(), Mode::Tree);
        assert_eq!(view.lookup(b"d-x").unwrap().unwrap().mode(), Mode::Regular);
        assert_eq!(view.lookup(b"d0").unwrap(), None);
    }

    #[test]
    fn out_of_order_and_duplicate_names_are_refused() {
        let mut builder = RecordBuilder::new();
        builder.push(&entry(b"b", Mode::Regular)).unwrap();
        builder.push(&entry(b"a", Mode::Regular)).unwrap();
        assert_eq!(builder.finish(&oid(1)).unwrap_err(), RecordError::Order { index: 1 });

        builder.push(&entry(b"a", Mode::Regular)).unwrap();
        builder.push(&entry(b"a", Mode::Regular)).unwrap();
        assert_eq!(builder.finish(&oid(1)).unwrap_err(), RecordError::Order { index: 1 });

        // A file and a directory of one name are in order, yet no tree.
        builder.push(&entry(b"a", Mode::Regular)).unwrap();
        builder.push(&entry(b"a-", Mode::Regular)).unwrap();
        builder.push(&entry(b"a", Mode::Tree)).unwrap();
        assert_eq!(builder.finish(&oid(1)).unwrap_err(), RecordError::DuplicateName { index: 2 });

        builder.push(&entry(b"a", Mode::Gitlink)).unwrap();
        builder.push(&entry(b"a", Mode::Tree)).unwrap();
        assert_eq!(builder.finish(&oid(1)).unwrap_err(), RecordError::DuplicateName { index: 1 });

        // The builder is usable after an error.
        builder.push(&entry(b"ok", Mode::Regular)).unwrap();
        assert!(builder.finish(&oid(1)).is_ok());
    }

    #[test]
    fn entries_that_break_the_rules_are_refused() {
        let mut builder = RecordBuilder::new();
        let bad_name = TreeEntryRef::from_validated(b"a/b", Mode::Regular, oid(1), 0, None);
        builder.push(&bad_name).unwrap();
        assert_eq!(
            builder.finish(&oid(1)).unwrap_err(),
            RecordError::Entry {
                index: 0,
                error: EntryError::Name(PathError::Separator { offset: 1 })
            }
        );
        let sized_dir = TreeEntryRef::from_validated(b"d", Mode::Tree, oid(1), 9, None);
        builder.push(&sized_dir).unwrap();
        assert!(matches!(
            builder.finish(&oid(1)).unwrap_err(),
            RecordError::Entry { index: 0, error: EntryError::DirectoryWithSize { .. } }
        ));
        let long = vec![b'n'; 70_000];
        let long_name = TreeEntryRef::from_validated(&long, Mode::Regular, oid(1), 0, None);
        assert_eq!(builder.push(&long_name), Err(RecordError::NameTooLong { len: 70_000 }));
    }

    #[test]
    fn raw_modes_are_kept_and_must_agree() {
        let mut builder = RecordBuilder::new();
        let file = entry(b"old", Mode::Regular);
        assert_eq!(
            builder.push_with_raw_mode(&file, 0o100_755),
            Err(RecordError::RawMode { raw: 0o100_755 })
        );
        assert_eq!(
            builder.push_with_raw_mode(&file, 0o1_100_644),
            Err(RecordError::RawMode { raw: 0o1_100_644 })
        );
        builder.push_with_raw_mode(&file, 0o100_664).unwrap();
        let bytes = builder.finish(&oid(1)).unwrap().to_vec();
        let view = TreeView::parse(&bytes).unwrap();
        assert_eq!(view.entry(0).unwrap().mode(), Mode::Regular);
        let mut body = Vec::new();
        view.write_git_tree(&mut body).unwrap();
        let mut expected = b"100664 old\0".to_vec();
        expected.extend_from_slice(oid(b'o').as_bytes());
        assert_eq!(body, expected);
    }

    #[test]
    fn every_single_bit_flip_is_detected_or_harmless() {
        let sha = Sha256::from_bytes([7; 32]);
        let entries = [
            entry(b"a.txt", Mode::Regular),
            TreeEntryRef::new(b"big", Mode::Regular, oid(2), 99, Some(sha)).unwrap(),
            entry(b"dir", Mode::Tree),
        ];
        let good = record(&entries);
        for at in 0..good.len() {
            for bit in 0..8 {
                let mut bad = good.clone();
                bad[at] ^= 1 << bit;
                assert!(TreeView::parse(&bad).is_err(), "flip at byte {at} bit {bit}");
                // So does the check of every read after the first.
                assert!(TreeView::intact(&bad).is_err(), "flip at byte {at} bit {bit}");
                // The layout check alone may accept the bytes (a view
                // that was handed out while the bytes were intact stands
                // on it); reading must then still never panic.
                if let Ok(view) = TreeView::layout(&bad) {
                    let _ = view.lookup(b"big");
                    let _ = view.iter().count();
                    let _ = view.git_tree_oid();
                }
            }
        }
        for len in 0..good.len() {
            assert!(TreeView::parse(&good[..len]).is_err(), "truncated to {len}");
        }
    }
}
