//! The tree store: augmented tree records keyed by git tree oid.
//!
//! Records live in immutable runs. A batch insert writes one new run; a
//! compaction merges runs into one. Readers hold a [`TreeSnapshot`], the
//! set of runs at one moment, and never block or are blocked: a writer
//! publishes a new snapshot with one atomic pointer swap, and a run stays
//! mapped for as long as any snapshot or view refers to it, even after a
//! compaction has removed its file.

mod record;
mod run;

use std::cmp::Reverse;
use std::collections::HashMap;
use std::collections::hash_map::Entry;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, PoisonError};

use arc_swap::ArcSwap;
use hr_core::{Oid, TreeEntryRef};

pub use self::record::{RecordBuilder, TreeView};
use self::run::{IndexItem, RUN_EXT, Run, write_run};
use crate::dir::{Listed, Recovery, StoreDir};
use crate::error::{ObjectId, RecordError, StoreError};
use crate::snapshot::Snapshot;
use crate::table::{FORMAT_VERSION, FileError};

/// How often a read-only open retries when files vanish under it because
/// a writer is compacting.
const OPEN_ATTEMPTS: usize = 8;

/// Totals of a tree store at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeStats {
    /// Number of runs a lookup may have to search.
    pub runs: usize,
    /// Records in all runs. A tree present in two runs counts twice until
    /// a compaction merges them.
    pub records: u64,
    /// Bytes of all run files.
    pub bytes: u64,
}

/// What a committed batch did.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TreeBatchReport {
    /// Number of the run that was published, or `None` if the batch held
    /// nothing new and no file was written.
    pub run: Option<u32>,
    /// Records written.
    pub records: u64,
    /// Records skipped because the store or the batch already held an
    /// identical record for the tree.
    pub duplicates: u64,
    /// Length of the published run file in bytes.
    pub bytes: u64,
}

/// What a compaction did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct TreeCompaction {
    /// Runs merged into one. 0 when there was nothing to do.
    pub merged_runs: usize,
    /// Number of the run that replaced them.
    pub run: Option<u32>,
    /// Records in the new run.
    pub records: u64,
    /// Records dropped because another merged run held an intact copy of
    /// the same tree.
    pub dropped_duplicates: u64,
    /// Copies not kept because their bytes are damaged. Where a merged
    /// run held an intact copy of the tree, that copy was kept and the
    /// tree stays readable.
    pub dropped_damaged: u64,
    /// Trees whose every copy in the merged runs was damaged. Their
    /// records are gone from the new run, so the trees read as missing
    /// instead of corrupt, and inserting them again repairs them.
    pub lost_trees: u64,
    /// Bytes of the merged run files.
    pub bytes_before: u64,
    /// Bytes of the new run file.
    pub bytes_after: u64,
}

/// The runs of a tree store at one moment. Everything read through one
/// snapshot is consistent, and stays readable whatever the writer does.
#[derive(Debug, Default)]
pub struct TreeSnapshot {
    /// Newest first: the order compaction merges in.
    runs: Vec<Arc<Run>>,
    /// The same runs, the one with the most records first: the order a
    /// lookup searches in. Nearly every tree of a commit is old and lives
    /// in the largest run, so a lookup that starts there usually ends
    /// there, and the small young runs cost only the lookups that miss
    /// it. Which copy answers does not matter: equal keys have equal
    /// content.
    search: Vec<Arc<Run>>,
}

impl TreeSnapshot {
    fn assemble(mut runs: Vec<Arc<Run>>) -> TreeSnapshot {
        runs.sort_unstable_by_key(|run| Reverse(run.number()));
        let mut search = runs.clone();
        search.sort_by_key(|run| Reverse(run.record_count()));
        TreeSnapshot { runs, search }
    }

    fn find(&self, oid: &Oid) -> Result<(&Run, TreeView<'_>), StoreError> {
        let mut damaged = None;
        for run in &self.search {
            match run.get(oid) {
                Ok(Some(view)) => return Ok((run, view)),
                Ok(None) => {}
                // An older run may hold an intact copy: a damaged record
                // is repaired by inserting it again, which lands in a
                // newer run, and a crash can leave a tree in two runs.
                Err(error) => damaged = damaged.or(Some(error)),
            }
        }
        Err(damaged.unwrap_or(StoreError::Missing { id: ObjectId::Tree(*oid) }))
    }

    /// The record of the git tree `oid`, as a zero-copy view.
    ///
    /// Every read checks the record's checksum, so its cost is one index
    /// search per run searched and a checksum over the record at memory
    /// speed; the first read of a record in a process also checks every
    /// rule of its encoding. Fails with [`StoreError::Missing`] if no run
    /// holds the tree and with [`StoreError::CorruptRecord`] if one does
    /// and its bytes are damaged, whenever the damage happened.
    pub fn get(&self, oid: &Oid) -> Result<TreeView<'_>, StoreError> {
        self.find(oid).map(|(_, view)| view)
    }

    /// True if a run's index names `oid`. Reads no record, so it can be
    /// true for a record that [`TreeSnapshot::get`] then reports damaged.
    #[must_use]
    pub fn contains(&self, oid: &Oid) -> bool {
        self.search.iter().any(|run| run.contains(oid))
    }

    /// The entry called `name` in the tree `tree`: the lookup a mount
    /// performs. No allocation and no parsing.
    pub fn lookup(&self, tree: &Oid, name: &[u8]) -> Result<Option<TreeEntryRef<'_>>, StoreError> {
        Ok(self.lookup_position(tree, name)?.map(|(_, entry)| entry))
    }

    /// [`TreeSnapshot::lookup`], also returning the position of the entry
    /// in its tree. A mount stores the position with the node it creates
    /// for a file; later requests for the file read the entry with
    /// [`TreeSnapshot::get`] and [`TreeView::entry`], in O(1) and without
    /// a second search by name.
    pub fn lookup_position(
        &self,
        tree: &Oid,
        name: &[u8],
    ) -> Result<Option<(usize, TreeEntryRef<'_>)>, StoreError> {
        let (run, view) = self.find(tree)?;
        let found = view.position(name).and_then(|at| {
            at.map(|index| view.entry(index).map(|entry| (index, entry))).transpose()
        });
        found.map_err(|error| StoreError::CorruptRecord {
            tree: *tree,
            path: run.path().to_owned(),
            error,
        })
    }

    /// Totals over all runs.
    #[must_use]
    pub fn stats(&self) -> TreeStats {
        TreeStats {
            runs: self.runs.len(),
            records: self.runs.iter().map(|run| run.record_count() as u64).sum(),
            bytes: self.runs.iter().map(|run| run.file_len()).sum(),
        }
    }

    /// The trees that no run can read any more: at least one stored
    /// record of the tree fails its checksum and no run holds an intact
    /// one. Reads every record of every run once, at memory speed (the
    /// checksum, not the full check), so it is for an open or a health
    /// check, never for a request. Empty for a healthy store.
    #[must_use]
    pub fn unreadable(&self) -> Vec<Oid> {
        let mut unreadable = Vec::new();
        for run in &self.runs {
            for (oid, bytes) in run.records() {
                let intact = bytes
                    .and_then(|bytes| TreeView::intact(bytes).ok())
                    .is_some_and(|view| view.oid() == oid);
                if !intact && self.get(&oid).is_err() && !unreadable.contains(&oid) {
                    unreadable.push(oid);
                }
            }
        }
        unreadable
    }

    /// Checks every record of every run in full: checksum, encoding, and
    /// that its entries hash to the git tree oid it is stored under.
    /// Returns the number of records checked, or the first failure.
    pub fn verify(&self) -> Result<u64, StoreError> {
        let mut checked = 0u64;
        for run in &self.runs {
            for (oid, bytes) in run.records() {
                let corrupt = |error| StoreError::CorruptRecord {
                    tree: oid,
                    path: run.path().to_owned(),
                    error,
                };
                let view = TreeView::parse(bytes.ok_or_else(|| corrupt(RecordError::Layout))?)
                    .map_err(corrupt)?;
                if view.oid() != oid {
                    return Err(corrupt(RecordError::Key));
                }
                view.verify_git_hash().map_err(corrupt)?;
                checked += 1;
            }
        }
        Ok(checked)
    }
}

/// The tree store. See the module documentation.
#[derive(Debug)]
pub struct TreeStore {
    dir: StoreDir,
    snapshot: ArcSwap<TreeSnapshot>,
    /// Held while a new snapshot is derived from the current one and
    /// swapped in, so that two publishers cannot lose each other's runs,
    /// and while a batch is checked against what was published since it
    /// was filled.
    publish: Mutex<()>,
    /// Counts publications. A batch remembers the count it started at, so
    /// that its commit knows whether anything was published meanwhile.
    generation: AtomicU64,
    /// Held for the whole of a compaction: one at a time.
    compaction: Mutex<()>,
    recovery: Mutex<Recovery>,
}

/// What a scan of the directory found.
struct Scan {
    runs: Vec<Arc<Run>>,
    recovery: Recovery,
}

impl TreeStore {
    /// Opens the store in `dir` for reading and writing, creating it if
    /// needed. Only one process can hold a store open this way
    /// ([`StoreError::Locked`]).
    ///
    /// Leftovers of interrupted writes are removed and damaged runs are set
    /// aside; [`TreeStore::recovery`] says what was found. A run of an
    /// unknown format version makes the open fail and changes nothing.
    pub fn open(dir: &Path) -> Result<TreeStore, StoreError> {
        let dir = StoreDir::open_writer(dir)?;
        let scan = scan(&dir, &HashMap::new())?;
        for path in scan.recovery.incomplete.iter().chain(&scan.recovery.obsolete) {
            dir.remove(path)?;
        }
        for (path, _) in &scan.recovery.damaged {
            dir.set_aside(path)?;
        }
        Ok(TreeStore::from_scan(dir, scan))
    }

    /// Opens the store in `dir` for reading only: takes no lock and
    /// changes nothing on disk, so it can run beside a writer in another
    /// process. It sees the runs that exist now; [`TreeStore::refresh`]
    /// picks up later ones.
    pub fn open_read_only(dir: &Path) -> Result<TreeStore, StoreError> {
        let dir = StoreDir::open_reader(dir);
        let scan = scan_retrying(&dir, &HashMap::new())?;
        Ok(TreeStore::from_scan(dir, scan))
    }

    fn from_scan(dir: StoreDir, scan: Scan) -> TreeStore {
        TreeStore {
            dir,
            snapshot: ArcSwap::from_pointee(TreeSnapshot::assemble(scan.runs)),
            publish: Mutex::new(()),
            generation: AtomicU64::new(0),
            compaction: Mutex::new(()),
            recovery: Mutex::new(scan.recovery),
        }
    }

    /// Re-reads the directory of a store opened read-only, so that runs a
    /// writer published since become visible. A run already open is kept
    /// as long as its name still leads to the same file.
    /// On a store opened for writing this does nothing: it is the writer.
    pub fn refresh(&self) -> Result<(), StoreError> {
        if self.dir.is_writer() {
            return Ok(());
        }
        let _publishing = self.publish.lock().unwrap_or_else(PoisonError::into_inner);
        let open: HashMap<u32, Arc<Run>> =
            self.snapshot.load().runs.iter().map(|run| (run.number(), Arc::clone(run))).collect();
        let scan = scan_retrying(&self.dir, &open)?;
        *self.recovery.lock().unwrap_or_else(PoisonError::into_inner) = scan.recovery;
        self.snapshot.store(Arc::new(TreeSnapshot::assemble(scan.runs)));
        Ok(())
    }

    /// The store directory.
    #[must_use]
    pub fn path(&self) -> &Path {
        self.dir.path()
    }

    /// What the open (or the last refresh) found and did about it.
    #[must_use]
    pub fn recovery(&self) -> Recovery {
        self.recovery.lock().unwrap_or_else(PoisonError::into_inner).clone()
    }

    /// The current set of runs. Loading it takes no lock and writes to no
    /// shared memory; a reader takes one per request and reads through it.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot<TreeSnapshot> {
        Snapshot::new(self.snapshot.load())
    }

    /// True if the store holds a record for `oid`.
    #[must_use]
    pub fn contains(&self, oid: &Oid) -> bool {
        self.snapshot.load().contains(oid)
    }

    /// Totals over all runs.
    #[must_use]
    pub fn stats(&self) -> TreeStats {
        self.snapshot.load().stats()
    }

    /// Starts a batch. Nothing is visible, or on disk, until
    /// [`TreeBatch::commit`]. Several batches can be filled at once; their
    /// commits are serialized.
    pub fn batch(&self) -> Result<TreeBatch<'_>, StoreError> {
        self.dir.require_writer()?;
        Ok(TreeBatch {
            store: self,
            generation: self.generation.load(Ordering::Acquire),
            arena: Vec::new(),
            index: Vec::new(),
            seen: HashMap::new(),
            duplicates: 0,
            builder: RecordBuilder::new(),
        })
    }

    /// Gives the complete, synced run file at `tmp` its final name, makes
    /// the name durable and swaps in a snapshot that has the run in front
    /// and no longer has the runs numbered in `replaced`. The caller holds
    /// the publish lock. Returns the run's number.
    ///
    /// The order is what makes a failure safe. The file is opened and
    /// mapped under its temporary name, so a failure to do that (the
    /// process is out of mappings or descriptors, the file does not read
    /// back) comes before the rename and leaves only a temporary file for
    /// the caller to remove. After the rename nothing is left that can
    /// fail but the directory sync, and a writer whose directory sync
    /// failed stops writing (`StoreDir::sync`). So a run under a final
    /// name is in the snapshot of the writer that goes on writing, and
    /// the comparison that keeps one record per tree sees it.
    fn publish_run(&self, tmp: &Path, replaced: &[u32]) -> Result<u32, StoreError> {
        // A batch or a compaction that was started before a directory
        // sync failed ends here.
        self.dir.require_writer()?;
        let number = self.dir.reserve_number()?;
        let path = self.dir.final_path(number, RUN_EXT);
        let run = Run::open(tmp.to_owned(), number).map_err(|error| match error {
            FileError::Io(source) => {
                StoreError::Io { op: "open run", path: tmp.to_owned(), source }
            }
            FileError::Version(found) => StoreError::UnsupportedVersion {
                path: tmp.to_owned(),
                found,
                supported: FORMAT_VERSION,
            },
            // The file was written by this process a moment ago; if it does
            // not read back, the write path is broken or the disk is.
            FileError::Damaged(reason) => StoreError::InvalidFile { path: tmp.to_owned(), reason },
        })?;
        self.dir.publish(tmp, &path)?;
        self.dir.sync()?;
        let current = self.snapshot.load();
        let mut runs = Vec::with_capacity(current.runs.len() + 1);
        runs.push(Arc::new(run.published_as(path)));
        runs.extend(current.runs.iter().filter(|run| !replaced.contains(&run.number())).cloned());
        self.snapshot.store(Arc::new(TreeSnapshot::assemble(runs)));
        self.generation.fetch_add(1, Ordering::Release);
        Ok(number)
    }

    /// Merges every run into one. Lookups then search a single index.
    /// Costs a rewrite of the whole store, so it is for idle moments and
    /// for whoever owns the store's maintenance, never for a request.
    pub fn compact_all(&self) -> Result<TreeCompaction, StoreError> {
        self.compact(<[Arc<Run>]>::len)
    }

    /// Merges the newest runs for as long as the next older run is smaller
    /// than twice everything newer. Called after every batch, this keeps
    /// the number of runs logarithmic in the store size while each record
    /// is rewritten only a logarithmic number of times. Does nothing when
    /// the newest run is already small against its predecessor.
    pub fn compact_tiered(&self) -> Result<TreeCompaction, StoreError> {
        self.compact(|runs| {
            let mut newer = 0u64;
            let mut take = 0;
            for run in runs {
                if take > 0 && run.file_len() >= newer.saturating_mul(2) {
                    break;
                }
                newer += run.file_len();
                take += 1;
            }
            take
        })
    }

    /// Merges the `choose(runs)` newest runs, if that is at least two.
    fn compact(
        &self,
        choose: impl FnOnce(&[Arc<Run>]) -> usize,
    ) -> Result<TreeCompaction, StoreError> {
        self.dir.require_writer()?;
        let _compacting = self.compaction.lock().unwrap_or_else(PoisonError::into_inner);
        let snapshot = self.snapshot.load_full();
        let take = choose(&snapshot.runs);
        if take < 2 {
            return Ok(TreeCompaction::default());
        }
        self.merge(&snapshot.runs[..take])
    }

    /// Merges `inputs`, the newest runs of a snapshot taken earlier,
    /// newest first, into one run. Batches may have been committed since
    /// that snapshot was taken: the new snapshot is made from the current
    /// one, which holds their runs. The caller holds the compaction lock.
    fn merge(&self, inputs: &[Arc<Run>]) -> Result<TreeCompaction, StoreError> {
        let take = inputs.len();

        // One item per record: its key, its run (0 is the newest) and its
        // bytes. Sorting by key and then run puts the copies of each tree
        // together, newest first.
        let mut items: Vec<(Oid, usize, u64, Option<&[u8]>)> = Vec::new();
        for (age, run) in inputs.iter().enumerate() {
            for (oid, offset, len) in run.index() {
                // An index entry that points outside its file has no
                // bytes to offer: one more damaged copy.
                let bytes = usize::try_from(offset).ok().and_then(|at| {
                    run.bytes().get(at..at.checked_add(usize::try_from(len).ok()?)?)
                });
                items.push((oid, age, offset, bytes));
            }
        }
        let total = items.len();
        items.sort_unstable_by_key(|&(oid, age, ..)| (oid, age));
        // Of each tree keep the newest copy that is intact: the inputs are
        // removed below, so a damaged copy kept here would be the only
        // one left. The check is the record's checksum and its key, as on
        // a read; what passes was checked in full before it was written.
        let (mut dropped_damaged, mut lost_trees) = (0u64, 0u64);
        let mut kept: Vec<(Oid, usize, u64, &[u8])> = Vec::with_capacity(items.len());
        for copies in items.chunk_by(|a, b| a.0 == b.0) {
            // Every copy is checked, also the ones behind the copy that is
            // kept: a tree held twice is rare, and the report then says
            // truthfully how many damaged copies the merge removed.
            let mut keep = None;
            for &(oid, age, offset, bytes) in copies {
                let intact = bytes
                    .and_then(|bytes| TreeView::intact(bytes).ok())
                    .is_some_and(|view| view.oid() == oid);
                match (intact, bytes) {
                    (true, Some(bytes)) if keep.is_none() => keep = Some((oid, age, offset, bytes)),
                    (true, _) => {}
                    (false, _) => dropped_damaged += 1,
                }
            }
            match keep {
                Some(copy) => kept.push(copy),
                None => lost_trees += 1,
            }
        }
        let dropped_duplicates = (total - kept.len()) as u64 - dropped_damaged;
        // Lay records out oldest run first and in their old order: trees
        // inserted together are read together, and input is read forward.
        kept.sort_unstable_by_key(|&(_, age, offset, _)| (Reverse(age), offset));
        let mut index = Vec::with_capacity(kept.len());
        let mut at = 0u64;
        for &(oid, _, _, bytes) in &kept {
            // A record's length was read from a 32-bit field.
            let len = u32::try_from(bytes.len()).unwrap_or(u32::MAX);
            index.push(IndexItem { oid, offset: at, len });
            at += u64::from(len);
        }
        let items = kept;

        let tmp = self.dir.tmp_path(RUN_EXT);
        let written = write_run(&tmp, &mut index, |out| {
            items.iter().try_for_each(|&(.., bytes)| out.write_all(bytes))
        });
        let replaced: Vec<u32> = inputs.iter().map(|run| run.number()).collect();
        let published = written.and_then(|bytes| {
            let _publishing = self.publish.lock().unwrap_or_else(PoisonError::into_inner);
            Ok((self.publish_run(&tmp, &replaced)?, bytes))
        });
        let (number, bytes_after) = match published {
            Ok(done) => done,
            Err(error) => {
                // Best effort: the next writer open removes it otherwise.
                let _ = self.dir.remove(&tmp);
                return Err(error);
            }
        };
        // The merged run is durable and visible; the inputs are redundant.
        // A crash before these removals leaves duplicates, which a later
        // compaction merges away.
        for run in inputs {
            self.dir.remove(run.path())?;
        }
        Ok(TreeCompaction {
            merged_runs: take,
            run: Some(number),
            records: items.len() as u64,
            dropped_duplicates,
            dropped_damaged,
            lost_trees,
            bytes_before: inputs.iter().map(|run| run.file_len()).sum(),
            bytes_after,
        })
    }
}

/// Reads the directory: opens every run not already in `open`, and sorts
/// what it finds into usable runs and things to report. Changes nothing.
fn scan(dir: &StoreDir, open: &HashMap<u32, Arc<Run>>) -> Result<Scan, StoreError> {
    let mut runs = Vec::new();
    let mut recovery = Recovery::default();
    for listed in dir.list()? {
        match listed {
            Listed::Tmp(path) => recovery.incomplete.push(path),
            Listed::Final(number, extension) => {
                if extension != RUN_EXT {
                    continue;
                }
                // A run already open is kept only while its name leads to
                // the file it has mapped: a number is never given twice by
                // one writer, but a store that was removed and made again
                // starts counting anew.
                if let Some(run) = open.get(&number).filter(|run| run.is_current()) {
                    runs.push(Arc::clone(run));
                    continue;
                }
                let path = dir.final_path(number, RUN_EXT);
                match Run::open(path.clone(), number) {
                    Ok(run) => runs.push(Arc::new(run)),
                    Err(FileError::Damaged(reason)) => recovery.damaged.push((path, reason)),
                    Err(FileError::Version(found)) => {
                        return Err(StoreError::UnsupportedVersion {
                            path,
                            found,
                            supported: FORMAT_VERSION,
                        });
                    }
                    Err(FileError::Io(source)) => {
                        return Err(StoreError::Io { op: "open run", path, source });
                    }
                }
            }
        }
    }
    runs.sort_unstable_by_key(|run| Reverse(run.number()));
    recovery.incomplete.sort();
    recovery.damaged.sort();
    Ok(Scan { runs, recovery })
}

/// [`scan`] for a reader beside a live writer: a compaction may remove a
/// run between the listing and the open, so a missing file means "list
/// again", a bounded number of times.
fn scan_retrying(dir: &StoreDir, open: &HashMap<u32, Arc<Run>>) -> Result<Scan, StoreError> {
    for _ in 0..OPEN_ATTEMPTS {
        match scan(dir, open) {
            Err(StoreError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound && dir.path().is_dir() => {}
            other => return other,
        }
    }
    Err(StoreError::Busy { path: dir.path().to_owned() })
}

/// A batch of tree records being inserted. Dropping it without
/// [`TreeBatch::commit`] discards it; nothing was written.
#[derive(Debug)]
pub struct TreeBatch<'s> {
    store: &'s TreeStore,
    /// The store's publication count when the batch was started. Every
    /// record was compared with a snapshot at least that new when it was
    /// added.
    generation: u64,
    /// The encoded records, in insertion order.
    arena: Vec<u8>,
    index: Vec<IndexItem>,
    /// Trees already in this batch, with their position in `index`.
    seen: HashMap<Oid, usize>,
    duplicates: u64,
    builder: RecordBuilder,
}

impl TreeBatch<'_> {
    /// Adds one encoded record (from [`RecordBuilder`], or as received
    /// from a server). Returns `true` if it is new and `false` if the
    /// store or the batch already holds an identical record.
    ///
    /// The record is checked in full, and its entries must hash to the git
    /// tree oid it names ([`StoreError::HashMismatch`]): the names, modes
    /// and oids are then proven; sizes and LFS ids are the supplier's
    /// word. A record that differs from the one already held for the tree
    /// is refused ([`StoreError::Conflict`]); a record that differs from
    /// one another batch publishes before this one is committed is
    /// refused by [`TreeBatch::commit`]. After an error the batch is
    /// unchanged and can go on.
    pub fn add(&mut self, record: &[u8]) -> Result<bool, StoreError> {
        let view = TreeView::parse(record)?;
        view.verify_git_hash().map_err(|error| match error {
            RecordError::GitHash { expected, actual } => StoreError::HashMismatch {
                expected: ObjectId::Tree(expected),
                actual: ObjectId::Tree(actual),
            },
            other => StoreError::InvalidRecord(other),
        })?;
        let tree = view.oid();
        let held = match self.seen.get(&tree) {
            Some(&at) => {
                // Offsets and lengths in `index` were computed from `arena`.
                let item = &self.index[at];
                let start = usize::try_from(item.offset).unwrap_or(usize::MAX);
                let len = usize::try_from(item.len).unwrap_or(usize::MAX);
                self.arena.get(start..).and_then(|rest| rest.get(..len)).map(|held| held == record)
            }
            // A damaged copy in the store does not count as held: adding
            // the record again is how it is repaired.
            None => {
                self.store.snapshot.load().get(&tree).ok().map(|held| held.as_bytes() == record)
            }
        };
        match held {
            Some(true) => {
                self.duplicates += 1;
                return Ok(false);
            }
            Some(false) => return Err(StoreError::Conflict { tree }),
            None => {}
        }
        let len = u32::try_from(record.len()).map_err(|_| RecordError::TooLarge)?;
        let item = IndexItem { oid: tree, offset: self.arena.len() as u64, len };
        if let Entry::Vacant(slot) = self.seen.entry(tree) {
            slot.insert(self.index.len());
        }
        self.index.push(item);
        self.arena.extend_from_slice(record);
        Ok(true)
    }

    /// Encodes `entries`, which must be in git tree order, as the record
    /// of `tree` and adds it like [`TreeBatch::add`].
    pub fn add_entries<'e>(
        &mut self,
        tree: &Oid,
        entries: impl IntoIterator<Item = TreeEntryRef<'e>>,
    ) -> Result<bool, StoreError> {
        let mut builder = std::mem::take(&mut self.builder);
        let result = (|| {
            for entry in entries {
                builder.push(&entry)?;
            }
            let record = builder.finish(tree)?;
            self.add(record)
        })();
        // Dropping pushed entries on an error keeps the builder reusable.
        if result.is_err() {
            let _ = builder.finish(tree);
        }
        self.builder = builder;
        result
    }

    /// Records added so far that are new.
    #[must_use]
    pub fn len(&self) -> usize {
        self.index.len()
    }

    /// True if nothing new was added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.index.is_empty()
    }

    /// Compares every record of the batch with what the store holds now.
    /// Fails with [`StoreError::Conflict`] if the store holds another
    /// record for one of the trees. The caller holds the publish lock, so
    /// "now" cannot change before the batch is published.
    fn check_against_published(&self) -> Result<(), StoreError> {
        let snapshot = self.store.snapshot.load();
        for item in &self.index {
            // Offsets and lengths in `index` were computed from `arena`.
            let start = usize::try_from(item.offset).unwrap_or(usize::MAX);
            let len = usize::try_from(item.len).unwrap_or(usize::MAX);
            let ours = self.arena.get(start..).and_then(|rest| rest.get(..len));
            // A damaged copy in the store does not count, as in `add`: this
            // record replaces it.
            if let Ok(held) = snapshot.get(&item.oid)
                && Some(held.as_bytes()) != ours
            {
                return Err(StoreError::Conflict { tree: item.oid });
            }
        }
        Ok(())
    }

    /// Writes the batch as one run, syncs the file and the directory, and
    /// makes it visible to readers. When this returns `Ok`, the records
    /// survive a crash. A batch with nothing new writes no file.
    ///
    /// When this returns an error, the store this handle reads is as it
    /// was. In one case a file is left behind under a final name: the
    /// directory sync after the rename failed. The batch may then be
    /// there after a restart, and this handle refuses every further write
    /// ([`StoreError::Unsynced`]), so it cannot publish another record for
    /// one of the batch's trees. In every other case the temporary file
    /// is removed and nothing is left.
    ///
    /// Fails with [`StoreError::Conflict`], and publishes nothing, if
    /// another batch published a different record for one of this batch's
    /// trees while it was being filled: one tree has one record, whoever
    /// commits first. A record that another batch published identically
    /// is written again all the same; the next compaction merges the two.
    pub fn commit(self) -> Result<TreeBatchReport, StoreError> {
        let records = self.index.len() as u64;
        let duplicates = self.duplicates;
        if self.index.is_empty() {
            return Ok(TreeBatchReport { run: None, records, duplicates, bytes: 0 });
        }
        let dir = &self.store.dir;
        let tmp = dir.tmp_path(RUN_EXT);
        // The index is sorted for the file; the conflict check below reads
        // it in any order.
        let mut index = self.index.clone();
        let arena = &self.arena;
        let published = write_run(&tmp, &mut index, |out| out.write_all(arena)).and_then(|bytes| {
            let _publishing = self.store.publish.lock().unwrap_or_else(PoisonError::into_inner);
            // Each record was compared with the store when it was added.
            // That still stands unless something was published since.
            if self.store.generation.load(Ordering::Acquire) != self.generation {
                self.check_against_published()?;
            }
            let number = self.store.publish_run(&tmp, &[])?;
            Ok(TreeBatchReport { run: Some(number), records, duplicates, bytes })
        });
        if published.is_err() {
            // Best effort: the next writer open removes it otherwise.
            let _ = dir.remove(&tmp);
        }
        published
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use hr_core::Mode;

    use super::*;
    use crate::dir::Fault;

    /// An empty directory of this test, removed again by `done`.
    fn scratch(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("hr-store-tree-unit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    fn done(root: &Path) {
        std::fs::remove_dir_all(root).unwrap();
    }

    /// The record of the tree that holds one file `name`, with the size
    /// the supplier states for it, and the tree's git oid. Two sizes give
    /// two records for one tree.
    fn record(name: &[u8], size: u64) -> (Oid, Vec<u8>) {
        let entry =
            TreeEntryRef::new(name, Mode::Regular, Oid::from_bytes([7; 20]), size, None).unwrap();
        let mut builder = RecordBuilder::new();
        builder.push(&entry).unwrap();
        let draft = builder.finish(&Oid::ZERO).unwrap().to_vec();
        let oid = TreeView::parse(&draft).unwrap().git_tree_oid().unwrap();
        builder.push(&entry).unwrap();
        (oid, builder.finish(&oid).unwrap().to_vec())
    }

    fn commit(store: &TreeStore, record: &[u8]) -> Result<TreeBatchReport, StoreError> {
        let mut batch = store.batch()?;
        batch.add(record)?;
        batch.commit()
    }

    fn names(dir: &Path) -> Vec<String> {
        let mut names: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|entry| entry.unwrap().file_name().into_string().unwrap())
            .filter(|name| name != "LOCK")
            .collect();
        names.sort();
        names
    }

    /// A commit that fails before or at its rename leaves nothing: no
    /// file, nothing visible, and the same batch commits afterwards.
    #[test]
    fn a_commit_whose_rename_fails_leaves_nothing_behind() {
        let root = scratch("rename");
        let store = TreeStore::open(&root).unwrap();
        let (kept, kept_record) = record(b"kept", 1);
        commit(&store, &kept_record).unwrap();
        let (tree, bytes) = record(b"f", 10);

        store.dir.fail_next(Fault::Rename);
        let failed = commit(&store, &bytes);
        assert!(
            matches!(failed, Err(StoreError::Io { op: "rename into place", .. })),
            "{failed:?}"
        );
        assert_eq!(names(&root), ["0000000001.run"], "no run and no temporary file");
        assert!(!store.contains(&tree));
        assert!(store.contains(&kept));

        // The writer is sound: the same batch goes in, once.
        assert_eq!(commit(&store, &bytes).unwrap().records, 1);
        assert!(store.contains(&tree));
        assert_eq!(names(&root).len(), 2);
        drop(store);
        let reopened = TreeStore::open(&root).unwrap();
        assert!(reopened.recovery().is_clean());
        assert_eq!(reopened.snapshot().verify().unwrap(), 2);
        drop(reopened);
        done(&root);
    }

    /// The one failure after the rename is the directory sync. The run
    /// then has its final name and is in no snapshot. Rule 3 (one tree,
    /// one record) holds because the writer stops: it cannot take another
    /// record for a tree of that run, and the next open knows the run.
    #[test]
    fn a_commit_whose_directory_sync_fails_stops_the_writer() {
        let root = scratch("sync");
        let store = TreeStore::open(&root).unwrap();
        let (kept, kept_record) = record(b"kept", 1);
        commit(&store, &kept_record).unwrap();
        let (tree, with_10) = record(b"f", 10);
        let (same_tree, with_11) = record(b"f", 11);
        assert_eq!(tree, same_tree);

        store.dir.fail_next(Fault::SyncDirectory);
        let failed = commit(&store, &with_10);
        assert!(matches!(failed, Err(StoreError::Io { op: "sync directory", .. })), "{failed:?}");
        // Not acknowledged, not visible through this handle, and no
        // temporary file left.
        assert!(!store.contains(&tree));
        assert_eq!(names(&root), ["0000000001.run", "0000000002.run"]);

        // Every further write is refused, whatever it holds.
        assert!(matches!(store.batch(), Err(StoreError::Unsynced { .. })));
        assert!(matches!(commit(&store, &with_10), Err(StoreError::Unsynced { .. })));
        assert!(matches!(commit(&store, &with_11), Err(StoreError::Unsynced { .. })));
        assert!(matches!(store.compact_all(), Err(StoreError::Unsynced { .. })));
        assert!(matches!(store.compact_tiered(), Err(StoreError::Unsynced { .. })));
        assert_eq!(names(&root), ["0000000001.run", "0000000002.run"]);
        // Reads go on.
        assert!(store.snapshot().lookup(&kept, b"kept").unwrap().is_some());

        // The next open reads the directory: the run is there, and the
        // other record for its tree is refused.
        drop(store);
        let reopened = TreeStore::open(&root).unwrap();
        assert!(reopened.recovery().is_clean());
        assert_eq!(reopened.snapshot().lookup(&tree, b"f").unwrap().unwrap().size(), 10);
        assert!(matches!(commit(&reopened, &with_11), Err(StoreError::Conflict { .. })));
        assert_eq!(commit(&reopened, &with_10).unwrap().duplicates, 1);
        drop(reopened);
        done(&root);
    }

    /// A batch that was being filled when the directory sync of another
    /// one failed is refused at its commit.
    #[test]
    fn a_batch_filled_before_the_failure_is_refused_at_commit() {
        let root = scratch("filled");
        let store = TreeStore::open(&root).unwrap();
        let (_, first) = record(b"a", 1);
        let (other, second) = record(b"b", 2);
        let mut waiting = store.batch().unwrap();
        assert!(waiting.add(&second).unwrap());
        store.dir.fail_next(Fault::SyncDirectory);
        assert!(commit(&store, &first).is_err());
        assert!(matches!(waiting.commit(), Err(StoreError::Unsynced { .. })));
        assert!(!store.contains(&other));
        assert_eq!(names(&root), ["0000000001.run"], "the refused batch left no file");
        drop(store);
        done(&root);
    }

    /// A compaction that fails keeps its inputs, in the directory and in
    /// the snapshot, and leaves no file of its own behind unless it was
    /// the directory sync that failed.
    #[test]
    fn a_compaction_that_fails_keeps_its_inputs() {
        let root = scratch("compaction");
        let store = TreeStore::open(&root).unwrap();
        let trees: Vec<(Oid, Vec<u8>)> =
            [&b"a"[..], b"b", b"c"].iter().map(|name| record(name, 5)).collect();
        for (_, bytes) in &trees {
            commit(&store, bytes).unwrap();
        }
        let three = ["0000000001.run", "0000000002.run", "0000000003.run"];

        store.dir.fail_next(Fault::Rename);
        assert!(matches!(store.compact_all(), Err(StoreError::Io { op: "rename into place", .. })));
        assert_eq!(names(&root), three);
        assert_eq!(store.stats().runs, 3);

        store.dir.fail_next(Fault::SyncDirectory);
        assert!(matches!(store.compact_all(), Err(StoreError::Io { op: "sync directory", .. })));
        // The merged run has its final name beside its inputs: the
        // duplicates FORMAT.md describes for a crash at this point.
        assert_eq!(names(&root).len(), 4);
        assert_eq!(store.stats().runs, 3);
        assert!(matches!(store.compact_all(), Err(StoreError::Unsynced { .. })));
        for (oid, _) in &trees {
            assert!(store.snapshot().get(oid).is_ok());
        }
        drop(store);
        let reopened = TreeStore::open(&root).unwrap();
        assert!(reopened.recovery().is_clean());
        assert_eq!(reopened.compact_all().unwrap().dropped_duplicates, 3);
        assert_eq!(reopened.snapshot().verify().unwrap(), 3);
        drop(reopened);
        done(&root);
    }

    /// "Batches can be committed meanwhile": a compaction publishes a
    /// snapshot made from the current one, not from the one it started
    /// with. The batch here is committed between the two, which is where
    /// a compaction on another thread would meet it.
    #[test]
    fn a_batch_committed_while_a_compaction_runs_stays_visible() {
        let root = scratch("meanwhile");
        let store = TreeStore::open(&root).unwrap();
        let (a, a_record) = record(b"a", 1);
        let (b, b_record) = record(b"b", 2);
        let (c, c_record) = record(b"c", 3);
        commit(&store, &a_record).unwrap();
        commit(&store, &b_record).unwrap();
        let started_with = store.snapshot.load_full();
        commit(&store, &c_record).unwrap();

        let merged = store.merge(&started_with.runs).unwrap();
        assert_eq!((merged.merged_runs, merged.records), (2, 2));
        let snapshot = store.snapshot();
        for oid in [a, b, c] {
            assert!(snapshot.get(&oid).is_ok(), "{oid} was acknowledged");
        }
        assert_eq!(snapshot.stats().runs, 2, "the merged run and the batch's run");
        drop(snapshot);
        drop(store);
        done(&root);
    }
}
