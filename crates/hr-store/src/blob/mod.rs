//! The blob store: content by id (git blob oid, or SHA-256 for LFS).
//!
//! Content lives in segments: immutable files of frames, one frame per
//! blob, each segment with its own sorted index. A batch insert writes one
//! segment. A compaction merges small segments and writes an index run,
//! the merged index of several segments, so that a lookup searches a few
//! tables instead of one per segment. Index runs are kept in tiers of
//! growing size, like the runs of the tree store: a compaction rewrites
//! the young, small ones and leaves the large ones alone, so its cost
//! follows what was added and not what the store holds. Segments
//! published after the last compaction are searched through their own
//! indexes until the next one.
//!
//! Readers hold a [`BlobSnapshot`] and never block or are blocked, exactly
//! as in the tree store.

mod frame;
mod index;
mod segment;

use std::cmp::Reverse;
use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex, PoisonError};

use arc_swap::ArcSwap;
use hr_core::ContentId;

pub use self::frame::{BlobEncoder, EncodedBlob, Frame};
use self::frame::{Key, key_of};
use self::index::{INDEX_EXT, IndexRun, write_index};
use self::segment::SegmentBuilder;
pub use self::segment::SegmentInfo;
use self::segment::{SEGMENT_EXT, Segment, Slot};
use crate::dir::{Listed, Recovery, StoreDir};
use crate::error::{FrameError, StoreError};
use crate::snapshot::Snapshot;
use crate::table::{FORMAT_VERSION, FileError};

/// How often a read-only open retries when files vanish under it because
/// a writer is compacting.
const OPEN_ATTEMPTS: usize = 8;

/// What the store knows about one blob without reading it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BlobInfo {
    /// Length of the content in bytes.
    pub real_len: u64,
    /// Length of the stored bytes.
    pub stored_len: u64,
    /// True if the stored bytes are one zstd frame.
    pub compressed: bool,
    /// True if the blob is stored in chunks (content over 256 KiB): a
    /// ranged read decodes only the chunks it touches.
    pub chunked: bool,
}

/// Totals of a blob store at one moment.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlobStats {
    /// Segment files.
    pub segments: usize,
    /// Index runs in use. A lookup searches each, the largest first.
    pub index_runs: usize,
    /// Segments no index run covers: each costs every lookup that misses
    /// the index runs one more search, until the next compaction.
    pub unindexed_segments: usize,
    /// Frames in those segments: what the next tiered compaction has to
    /// index.
    pub unindexed_frames: u64,
    /// Frames in all segments. A blob present in two segments counts twice
    /// until a compaction merges them.
    pub frames: u64,
    /// Bytes the frames store, headers excluded.
    pub stored_bytes: u64,
    /// Bytes of content the frames decode to.
    pub real_bytes: u64,
    /// Bytes of all segment files and index runs.
    pub file_bytes: u64,
}

/// What a committed batch did.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BlobBatchReport {
    /// The segment that was published, or `None` if the batch held nothing
    /// new and no file was written.
    pub segment: Option<SegmentInfo>,
    /// Blobs skipped because the store or the batch already held them.
    pub duplicates: u64,
}

/// How [`BlobStore::compact`] and [`BlobStore::compact_tiered`] treat
/// segments.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CompactOptions {
    /// Segments smaller than this many bytes are merged with each other.
    /// 0 merges none and only writes the index run.
    pub merge_segments_below: u64,
    /// A merged segment is closed once it reaches this many bytes, so one
    /// compaction can produce several.
    pub target_segment_bytes: u64,
}

impl Default for CompactOptions {
    /// Segments under 4 MiB are merged into segments of about 32 MiB: a
    /// commit's batch is tens of kilobytes, and the store-formats spike
    /// found segments of 4 to 16 MB a good unit for transfer and reading.
    fn default() -> CompactOptions {
        CompactOptions { merge_segments_below: 4 << 20, target_segment_bytes: 32 << 20 }
    }
}

/// What a compaction did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct BlobCompaction {
    /// Small segments that were merged and removed.
    pub merged_segments: usize,
    /// Segments written in their place.
    pub new_segments: usize,
    /// Frames not copied because another segment holds the same blob.
    pub dropped_duplicates: u64,
    /// Frames of merged segments not copied because their bytes are
    /// damaged: every one, whether or not another copy of the blob is
    /// intact. A blob whose every copy was damaged is then missing
    /// instead of unreadable, and a fetch repairs it.
    pub dropped_damaged: u64,
    /// Index runs that the new one replaced.
    pub merged_index_runs: usize,
    /// True if a new index run was written.
    pub index_rebuilt: bool,
    /// Blobs in the index run that was written: what the compaction had
    /// to sort and write, whatever the store holds beside them.
    pub indexed_blobs: u64,
}

/// The files of a blob store at one moment. Everything read through one
/// snapshot is consistent, and stays readable whatever the writer does.
#[derive(Debug, Default)]
pub struct BlobSnapshot {
    /// The index runs in use, the one with the most slots first: where a
    /// blob most likely is. No two cover the same segment.
    index: Vec<Arc<IndexRun>>,
    /// Every segment, by ascending number.
    segments: Vec<Arc<Segment>>,
    /// The segments no index run covers, newest first.
    unindexed: Vec<Arc<Segment>>,
}

impl BlobSnapshot {
    fn assemble(mut index: Vec<Arc<IndexRun>>, mut segments: Vec<Arc<Segment>>) -> BlobSnapshot {
        index.sort_by_key(|run| (Reverse(run.slot_count()), Reverse(run.number())));
        segments.sort_unstable_by_key(|segment| segment.number());
        let unindexed = segments
            .iter()
            .rev()
            .filter(|segment| !index.iter().any(|run| run.covers(segment.number())))
            .cloned()
            .collect();
        BlobSnapshot { index, segments, unindexed }
    }

    fn segment(&self, number: u32) -> Option<&Segment> {
        let at = self.segments.binary_search_by_key(&number, |segment| segment.number()).ok()?;
        self.segments.get(at).map(|segment| &**segment)
    }

    /// Every place a frame of `key` is stored, cheapest first: the index
    /// runs' answers, then the segments they do not cover. Lazy: a caller
    /// that is content with the first pays for the searches up to it.
    fn locations(&self, key: Key) -> impl Iterator<Item = (&Segment, Slot)> + '_ {
        let indexed = self.index.iter().filter_map(move |index| {
            let slot = index.find(&key)?;
            Some((self.segment(slot.segment)?, slot))
        });
        let unindexed = self
            .unindexed
            .iter()
            .filter_map(move |segment| Some((&**segment, segment.find(&key)?)));
        indexed.chain(unindexed)
    }

    fn corrupt(id: &ContentId, segment: &Segment, error: FrameError) -> StoreError {
        StoreError::CorruptFrame { id: (*id).into(), path: segment.path().to_owned(), error }
    }

    /// True if the store indexes a frame for `id`. Reads no frame, so it
    /// can be true for a blob that [`BlobSnapshot::get`] then reports
    /// damaged.
    #[must_use]
    pub fn contains(&self, id: &ContentId) -> bool {
        self.locations(key_of(id)).next().is_some()
    }

    /// True if some frame of `key` passes its checksums, every byte of
    /// it: one that a read of the blob would reach.
    fn holds_intact(&self, key: &Key) -> bool {
        self.read_frame(*key, true, |_| Ok(())).is_ok()
    }

    /// Sizes of the blob `id`, read from a frame of it that passes the
    /// checks of a read: the frame checksum (over the stored bytes, or
    /// over the chunk table of a chunked frame) and the comparison of the
    /// frame with its index slot. `None` if the store holds no such
    /// frame: the id is missing, or every copy is damaged, which
    /// [`BlobSnapshot::get`] tells apart. A damaged blob is not held;
    /// inserting it again repairs it.
    ///
    /// An index is checked when its file is opened and its bytes can
    /// change under the mapping afterwards, so a length is never handed
    /// out from a slot alone: a caller writes it into tree records as a
    /// file size.
    #[must_use]
    pub fn info(&self, id: &ContentId) -> Option<BlobInfo> {
        let read = |frame: Frame<'_>| {
            Ok(BlobInfo {
                real_len: frame.real_len(),
                stored_len: frame.stored_len(),
                compressed: frame.flags() & frame::FLAG_ZSTD != 0,
                chunked: frame.flags() & frame::FLAG_CHUNKED != 0,
            })
        };
        self.with_frame(id, false, read).ok()
    }

    /// Runs `read` on a frame of `key`, on the next copy if one fails:
    /// another segment may hold an intact copy, because a damaged blob is
    /// repaired by inserting it again. `check_chunks` says whether every
    /// chunk of a chunked frame is checked before `read` sees it.
    ///
    /// The copies the indexes name come first ([`BlobSnapshot::locations`]).
    /// An index run has one slot per key, so when two of its segments
    /// hold the blob it names one copy and the other has no slot there.
    /// If every named copy fails, the footers of the segments that were
    /// not tried are searched, newest first: an intact copy in any other
    /// segment of the store is read. That search costs one footer lookup
    /// per segment and is paid only by a read that met damage.
    ///
    /// Fails with `None` if no index names the key, without that search,
    /// and otherwise with the first failure and the segment it was in.
    fn read_frame<'s, T>(
        &'s self,
        key: Key,
        check_chunks: bool,
        mut read: impl FnMut(Frame<'s>) -> Result<T, FrameError>,
    ) -> Result<T, Option<(&'s Segment, FrameError)>> {
        let mut read_at = |segment: &'s Segment, slot: &Slot| {
            let frame =
                if check_chunks { segment.frame(slot) } else { segment.frame_for_read(slot) };
            frame.and_then(&mut read)
        };
        let mut damaged = None;
        // The segments whose copy failed. Empty, and not allocated, on
        // every read that meets no damage.
        let mut tried: Vec<u32> = Vec::new();
        for (segment, slot) in self.locations(key) {
            match read_at(segment, &slot) {
                Ok(value) => return Ok(value),
                Err(error) => {
                    tried.push(segment.number());
                    damaged = damaged.or(Some((segment, error)));
                }
            }
        }
        if damaged.is_none() {
            return Err(None);
        }
        for segment in self.segments.iter().rev() {
            if tried.contains(&segment.number()) {
                continue;
            }
            if let Some(slot) = segment.find(&key)
                && let Ok(value) = read_at(segment, &slot)
            {
                return Ok(value);
            }
        }
        Err(damaged)
    }

    /// [`BlobSnapshot::read_frame`] for the blob `id`, with the errors a
    /// caller sees: [`StoreError::Missing`] if no index names it, and
    /// [`StoreError::CorruptFrame`] if every copy a read can reach fails.
    fn with_frame<'s, T>(
        &'s self,
        id: &ContentId,
        check_chunks: bool,
        read: impl FnMut(Frame<'s>) -> Result<T, FrameError>,
    ) -> Result<T, StoreError> {
        self.read_frame(key_of(id), check_chunks, read).map_err(|failure| match failure {
            Some((segment, error)) => Self::corrupt(id, segment, error),
            None => StoreError::Missing { id: (*id).into() },
        })
    }

    /// The frame of `id` as stored, every byte checked against a
    /// checksum: what a server sends for a batch read. Zero copy.
    ///
    /// Fails with [`StoreError::Missing`] if the store holds no frame for
    /// the id, and with [`StoreError::CorruptFrame`] if it holds one and
    /// every copy is damaged.
    pub fn frame(&self, id: &ContentId) -> Result<Frame<'_>, StoreError> {
        self.with_frame(id, true, Ok)
    }

    /// Reads the content of `id` into `out`, replacing what it held.
    ///
    /// One index search, a checksum over the stored bytes, and a decode
    /// from the mapped frame straight into `out`. Nothing is allocated
    /// when `out` has the capacity. Errors as for [`BlobSnapshot::frame`].
    pub fn get(&self, id: &ContentId, out: &mut Vec<u8>) -> Result<(), StoreError> {
        let result = self.with_frame(id, false, |frame| frame.decode_into(out));
        if result.is_err() {
            out.clear();
        }
        result
    }

    /// Reads content of `id` from byte `offset` on into `out` and returns
    /// how many bytes it wrote: `out.len()`, or fewer when the content
    /// ends first (0 at or past its end). This is the read a mount
    /// performs for one READ request. Nothing is allocated.
    ///
    /// Content over 256 KiB is stored in chunks of that size, and only
    /// the chunks the range touches are checked and decoded. Smaller
    /// content is one frame and is decoded whole. Beside its range, a
    /// read of a chunked blob checks the blob's chunk table: 16 bytes per
    /// chunk, so that part of the cost grows with the blob (FORMAT.md,
    /// "Chunked frame"). Errors as for [`BlobSnapshot::frame`].
    pub fn read_range(
        &self,
        id: &ContentId,
        offset: u64,
        out: &mut [u8],
    ) -> Result<usize, StoreError> {
        self.with_frame(id, false, |frame| frame.read_range(offset, out))
    }

    /// The segments, by ascending number.
    #[must_use]
    pub fn segments(&self) -> Vec<SegmentInfo> {
        self.segments.iter().map(|segment| segment.info()).collect()
    }

    /// Totals over all segments. Reads counters only: no path is copied.
    #[must_use]
    pub fn stats(&self) -> BlobStats {
        let mut stats = BlobStats {
            segments: self.segments.len(),
            index_runs: self.index.len(),
            unindexed_segments: self.unindexed.len(),
            unindexed_frames: self.unindexed.iter().map(|segment| segment.frame_count()).sum(),
            file_bytes: self.index.iter().map(|index| index.file_len()).sum(),
            ..BlobStats::default()
        };
        // Every term was checked against its file when the file was
        // opened; the sums saturate so that no set of files makes a
        // counter a reason to panic.
        for segment in &self.segments {
            stats.frames = stats.frames.saturating_add(segment.frame_count());
            stats.stored_bytes = stats.stored_bytes.saturating_add(segment.stored_bytes());
            stats.real_bytes = stats.real_bytes.saturating_add(segment.real_bytes());
            stats.file_bytes = stats.file_bytes.saturating_add(segment.file_len());
        }
        stats
    }

    /// Checks every frame of every segment in full: checksum, and that the
    /// decoded content hashes to its id. Returns the number of frames
    /// checked, or the first failure. `threads` bounds the threads used
    /// per segment.
    pub fn verify(&self, threads: usize) -> Result<u64, StoreError> {
        let mut checked = 0u64;
        for segment in &self.segments {
            segment.verify(threads)?;
            checked += segment.frame_count();
        }
        Ok(checked)
    }
}

/// The blob store. See the module documentation.
#[derive(Debug)]
pub struct BlobStore {
    dir: StoreDir,
    snapshot: ArcSwap<BlobSnapshot>,
    /// Held while a new snapshot is derived from the current one and
    /// swapped in, so that two publishers cannot lose each other's files.
    publish: Mutex<()>,
    /// Held for the whole of a compaction: one at a time.
    compaction: Mutex<()>,
    recovery: Mutex<Recovery>,
}

/// What a scan of the directory found.
struct Scan {
    index: Vec<Arc<IndexRun>>,
    segments: Vec<Arc<Segment>>,
    recovery: Recovery,
}

fn file_error(error: FileError, op: &'static str, path: PathBuf) -> StoreError {
    match error {
        FileError::Io(source) => StoreError::Io { op, path, source },
        FileError::Version(found) => {
            StoreError::UnsupportedVersion { path, found, supported: FORMAT_VERSION }
        }
        FileError::Damaged(reason) => StoreError::InvalidFile { path, reason },
    }
}

impl BlobStore {
    /// Opens the store in `dir` for reading and writing, creating it if
    /// needed. Only one process can hold a store open this way
    /// ([`StoreError::Locked`]).
    ///
    /// Leftovers of interrupted writes and index runs made redundant by a
    /// compaction are removed, and damaged files are set aside;
    /// [`BlobStore::recovery`] says what was found. A file of an unknown
    /// format version makes the open fail and changes nothing.
    pub fn open(dir: &Path) -> Result<BlobStore, StoreError> {
        let dir = StoreDir::open_writer(dir)?;
        let scan = scan(&dir, &BlobSnapshot::default())?;
        for path in &scan.recovery.incomplete {
            dir.remove(path)?;
        }
        // Their numbers stay taken (README rule 7).
        dir.remove_obsolete(&scan.recovery.obsolete)?;
        for (path, _) in &scan.recovery.damaged {
            dir.set_aside(path)?;
        }
        Ok(BlobStore::from_scan(dir, scan))
    }

    /// Opens the store in `dir` for reading only: takes no lock and
    /// changes nothing on disk, so it can run beside a writer in another
    /// process. It sees the files that exist now; [`BlobStore::refresh`]
    /// picks up later ones.
    pub fn open_read_only(dir: &Path) -> Result<BlobStore, StoreError> {
        let dir = StoreDir::open_reader(dir);
        let scan = scan_retrying(&dir, &BlobSnapshot::default())?;
        Ok(BlobStore::from_scan(dir, scan))
    }

    fn from_scan(dir: StoreDir, scan: Scan) -> BlobStore {
        BlobStore {
            dir,
            snapshot: ArcSwap::from_pointee(BlobSnapshot::assemble(scan.index, scan.segments)),
            publish: Mutex::new(()),
            compaction: Mutex::new(()),
            recovery: Mutex::new(scan.recovery),
        }
    }

    /// Re-reads the directory of a store opened read-only, so that files a
    /// writer published since become visible. A file already open is kept
    /// as long as its name still leads to the same file.
    /// On a store opened for writing this does nothing: it is the writer.
    pub fn refresh(&self) -> Result<(), StoreError> {
        if self.dir.is_writer() {
            return Ok(());
        }
        let _publishing = self.publish.lock().unwrap_or_else(PoisonError::into_inner);
        let scan = scan_retrying(&self.dir, &self.snapshot.load())?;
        *self.recovery.lock().unwrap_or_else(PoisonError::into_inner) = scan.recovery;
        self.snapshot.store(Arc::new(BlobSnapshot::assemble(scan.index, scan.segments)));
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

    /// The current set of files. Loading it takes no lock and writes to no
    /// shared memory; a reader takes one per request and reads through it.
    #[must_use]
    pub fn snapshot(&self) -> Snapshot<BlobSnapshot> {
        Snapshot::new(self.snapshot.load())
    }

    /// True if the store indexes a frame for `id`.
    #[must_use]
    pub fn contains(&self, id: &ContentId) -> bool {
        self.snapshot.load().contains(id)
    }

    /// Reads the content of `id` into `out`; see [`BlobSnapshot::get`].
    pub fn get(&self, id: &ContentId, out: &mut Vec<u8>) -> Result<(), StoreError> {
        self.snapshot.load().get(id, out)
    }

    /// Totals over all segments.
    #[must_use]
    pub fn stats(&self) -> BlobStats {
        self.snapshot.load().stats()
    }

    /// Starts a batch. Nothing is visible until [`BlobBatch::commit`].
    /// Several batches can be filled at once (one per fetch stream); their
    /// commits are serialized.
    pub fn batch(&self) -> Result<BlobBatch<'_>, StoreError> {
        self.dir.require_writer()?;
        Ok(BlobBatch { store: self, builder: None, duplicates: 0 })
    }

    /// Gives the complete, synced segment file at `tmp` its final name,
    /// makes the name durable and swaps in a snapshot that has the
    /// segment. The caller holds the publish lock.
    ///
    /// The segment is opened and mapped under its temporary name, so a
    /// failure to do that comes before the rename and leaves only the
    /// temporary file. After the rename only the directory sync can fail,
    /// and a writer whose directory sync failed stops writing
    /// (`StoreDir::sync`).
    fn install_segment(&self, tmp: &Path) -> Result<SegmentInfo, StoreError> {
        // A batch that was started before a directory sync failed ends
        // here.
        self.dir.require_writer()?;
        let number = self.dir.reserve_number()?;
        let path = self.dir.final_path(number, SEGMENT_EXT);
        let segment = Segment::open(tmp.to_owned(), number)
            .map_err(|error| file_error(error, "open segment", tmp.to_owned()))?;
        self.dir.publish(tmp, &path)?;
        self.dir.sync()?;
        let segment = segment.published_as(path);
        let info = segment.info();
        let current = self.snapshot.load();
        let mut segments = current.segments.clone();
        segments.push(Arc::new(segment));
        self.snapshot.store(Arc::new(BlobSnapshot::assemble(current.index.clone(), segments)));
        Ok(info)
    }

    /// Merges every small segment and replaces every index run by one
    /// over all segments. Lookups then search a single table.
    ///
    /// Segments smaller than `options.merge_segments_below` are rewritten
    /// into larger ones, frame for frame and without decoding; a frame
    /// whose blob another segment also holds is dropped. Readers are never
    /// blocked and keep whatever they hold; batches can be committed
    /// meanwhile. Does nothing if no segments qualify and one index run
    /// already covers every segment.
    ///
    /// The cost is linear in the number of blobs the store holds, so this
    /// is for idle moments and for whoever owns the store's maintenance.
    /// After a batch, call [`BlobStore::compact_tiered`].
    pub fn compact(&self, options: &CompactOptions) -> Result<BlobCompaction, StoreError> {
        self.compact_runs(options, |snapshot| snapshot.index.clone())
    }

    /// Indexes the segments published since the last compaction, at a
    /// cost that follows their size and not the store's.
    ///
    /// The new index run takes in the existing index runs for as long as
    /// the next larger one is smaller than twice everything taken so far,
    /// and leaves the rest alone. Called whenever segments have piled up,
    /// this keeps the number of index runs logarithmic in the store size
    /// while each slot is rewritten only a logarithmic number of times.
    /// Small segments are merged as in [`BlobStore::compact`], but only
    /// among the segments the new index run covers. Does nothing when
    /// every segment is covered by an index run.
    pub fn compact_tiered(&self, options: &CompactOptions) -> Result<BlobCompaction, StoreError> {
        self.compact_runs(options, |snapshot| {
            let mut taken: u64 = snapshot.unindexed.iter().map(|s| s.frame_count()).sum();
            let mut by_size: Vec<&Arc<IndexRun>> = snapshot.index.iter().collect();
            by_size.sort_by_key(|run| run.slot_count());
            let mut chosen = Vec::new();
            for run in by_size {
                let slots = run.slot_count() as u64;
                if slots >= taken.saturating_mul(2) {
                    break;
                }
                taken += slots;
                chosen.push(Arc::clone(run));
            }
            chosen
        })
    }

    /// One compaction: `choose` names the index runs the new one replaces.
    fn compact_runs(
        &self,
        options: &CompactOptions,
        choose: impl FnOnce(&BlobSnapshot) -> Vec<Arc<IndexRun>>,
    ) -> Result<BlobCompaction, StoreError> {
        self.dir.require_writer()?;
        let _compacting = self.compaction.lock().unwrap_or_else(PoisonError::into_inner);
        let snapshot = self.snapshot.load_full();
        self.compact_from(&snapshot, options, choose)
    }

    /// One compaction of the files of `snapshot`, which was taken earlier.
    /// Batches may have been committed since: the new snapshot is made
    /// from the current one, which holds their segments. The caller holds
    /// the compaction lock.
    fn compact_from(
        &self,
        snapshot: &BlobSnapshot,
        options: &CompactOptions,
        choose: impl FnOnce(&BlobSnapshot) -> Vec<Arc<IndexRun>>,
    ) -> Result<BlobCompaction, StoreError> {
        let replaced = choose(snapshot);
        // The segments in play: those no index run covers, and those of
        // the index runs being replaced. Every other segment, and the
        // index run over it, is left exactly as it is.
        let in_play: Vec<&Arc<Segment>> = snapshot
            .segments
            .iter()
            .filter(|segment| {
                let number = segment.number();
                replaced.iter().any(|run| run.covers(number))
                    || !snapshot.index.iter().any(|run| run.covers(number))
            })
            .collect();
        let mut merged: Vec<&Arc<Segment>> = in_play
            .iter()
            .copied()
            .filter(|segment| segment.file_len() < options.merge_segments_below)
            .collect();
        if merged.len() < 2 {
            merged.clear();
        }
        if merged.is_empty() && snapshot.unindexed.is_empty() && replaced.len() < 2 {
            return Ok(BlobCompaction::default());
        }
        let merged_numbers: HashSet<u32> = merged.iter().map(|segment| segment.number()).collect();
        let mut report = BlobCompaction {
            merged_segments: merged.len(),
            merged_index_runs: replaced.len(),
            ..BlobCompaction::default()
        };

        // Temporary files this compaction wrote; removed again unless it
        // gets as far as renaming them.
        let mut written: Vec<PathBuf> = Vec::new();
        let plan = Plan { snapshot, in_play: &in_play, merged: &merged, replaced: &replaced };
        let result = self.compact_into(options, &plan, &merged_numbers, &mut report, &mut written);
        if result.is_err() {
            for path in &written {
                // Best effort: the next writer open removes them otherwise.
                let _ = self.dir.remove(path);
            }
        }
        result.map(|()| report)
    }

    fn compact_into(
        &self,
        options: &CompactOptions,
        plan: &Plan<'_>,
        merged_numbers: &HashSet<u32>,
        report: &mut BlobCompaction,
        written: &mut Vec<PathBuf>,
    ) -> Result<(), StoreError> {
        let Plan { snapshot, in_play, merged, replaced } = *plan;
        // The slots of the segments in play that stay, read from their own
        // footers: the start of the new index run, and where step 1 looks
        // for another copy of a frame. (The replaced index runs hold one
        // slot per key, the newest; with that copy's segment merged away,
        // an older copy in a segment that stays would lose its only slot.)
        // A blob that two of these segments hold has two slots here, until
        // step 2 keeps one; `intact_in_kept` reads them, the newest first,
        // until one passes.
        let kept = in_play.iter().filter(|s| !merged_numbers.contains(&s.number()));
        let mut covered: Vec<u32> = kept.clone().map(|segment| segment.number()).collect();
        let mut slots: Vec<Slot> = kept.flat_map(|segment| segment.slots()).collect();
        let by_key_newest_first = |slot: &Slot| (slot.key, Reverse(slot.segment));
        slots.sort_unstable_by_key(by_key_newest_first);
        let intact_in_kept = |key: &Key| {
            let first = slots.partition_point(|slot| slot.key < *key);
            slots[first..].iter().take_while(|slot| slot.key == *key).any(|slot| {
                snapshot.segment(slot.segment).is_some_and(|segment| segment.frame(slot).is_ok())
            })
        };

        // Step 1: copy the frames of the small segments into new ones.
        // New segments: temporary path, reserved number, slots.
        let mut new_segments: Vec<(PathBuf, u32, Vec<Slot>)> = Vec::new();
        let mut builder: Option<SegmentBuilder> = None;
        let mut copied: HashSet<Key> = HashSet::new();
        let finish = |builder: SegmentBuilder,
                      new_segments: &mut Vec<(PathBuf, u32, Vec<Slot>)>|
         -> Result<(), StoreError> {
            let number = self.dir.reserve_number()?;
            let (info, slots) = builder.finish_with_slots()?;
            new_segments.push((info.path, number, slots));
            Ok(())
        };
        for segment in merged {
            // File order: sequential reads, and neighbours stay neighbours.
            let mut merged_slots: Vec<Slot> = segment.slots().collect();
            merged_slots.sort_unstable_by_key(|slot| slot.offset);
            for slot in merged_slots {
                // A frame is not copied if a copy that stays is read and
                // passes: one in a segment in play (`intact_in_kept`), or
                // one of `BlobSnapshot::locations`, which reach a segment
                // outside play that another index run answers for.
                let elsewhere = intact_in_kept(&slot.key)
                    || snapshot.locations(slot.key).any(|(other, other_slot)| {
                        !merged_numbers.contains(&other.number())
                            && other.frame(&other_slot).is_ok()
                    });
                let duplicate = elsewhere || copied.contains(&slot.key);
                // Every frame of a merged segment is read, also one that
                // is not copied: the segment is removed below, and the
                // report says what went with it. A damaged frame counts
                // as damaged, never as a duplicate.
                let frame = match segment.frame(&slot) {
                    Ok(_) if duplicate => {
                        report.dropped_duplicates += 1;
                        continue;
                    }
                    Ok(frame) => frame,
                    Err(_) => {
                        report.dropped_damaged += 1;
                        continue;
                    }
                };
                if builder.is_none() {
                    let tmp = self.dir.tmp_path(SEGMENT_EXT);
                    written.push(tmp.clone());
                    builder = Some(SegmentBuilder::create(&tmp)?);
                }
                if let Some(open) = builder.as_mut() {
                    open.add_frame_unverified(&frame)?;
                    copied.insert(slot.key);
                    if open.bytes() >= options.target_segment_bytes
                        && let Some(full) = builder.take()
                    {
                        finish(full, &mut new_segments)?;
                    }
                }
            }
        }
        if let Some(last) = builder.take() {
            finish(last, &mut new_segments)?;
        }
        report.new_segments = new_segments.len();

        // Step 2: one index over the segments in play that remain and the
        // new ones, with one slot per key: the copy in the segment with
        // the highest number, damaged or not. A new segment has a higher
        // number than every kept one, so where both hold a key the copy
        // in the new segment, which was read a moment ago, is the one the
        // index names. Where two kept segments hold a key and the named
        // copy is damaged, a read finds the other through its segment's
        // footer (`BlobSnapshot::read_frame`).
        for (_, number, new_slots) in &new_segments {
            covered.push(*number);
            slots.extend(new_slots.iter().map(|slot| Slot { segment: *number, ..*slot }));
        }
        covered.sort_unstable();
        slots.sort_unstable_by_key(by_key_newest_first);
        slots.dedup_by_key(|slot| slot.key);
        let index_tmp = self.dir.tmp_path(INDEX_EXT);
        written.push(index_tmp.clone());
        write_index(&index_tmp, &covered, &slots)?;
        let index_number = self.dir.reserve_number()?;
        report.index_rebuilt = true;
        report.indexed_blobs = slots.len() as u64;

        // Step 3: publish. Every new file is opened and mapped under its
        // temporary name first: a process that is out of mappings or
        // descriptors then fails here, before any rename, and the
        // temporary files are removed. Segments are renamed before the
        // index: the index names them, and a crash between the renames
        // must not leave an index over nothing. A rename that fails after
        // an earlier one succeeded leaves the segments already renamed:
        // they hold copies of frames whose segments stay, the duplicates
        // a crash at that point leaves too.
        let replaced_numbers: HashSet<u32> = replaced.iter().map(|run| run.number()).collect();
        let mut opened = Vec::with_capacity(new_segments.len());
        for (tmp, number, _) in &new_segments {
            let segment = Segment::open(tmp.clone(), *number)
                .map_err(|error| file_error(error, "open segment", tmp.clone()))?;
            opened.push((tmp, segment, self.dir.final_path(*number, SEGMENT_EXT)));
        }
        let index = IndexRun::open(index_tmp.clone(), index_number)
            .map_err(|error| file_error(error, "open index", index_tmp.clone()))?;
        let index_path = self.dir.final_path(index_number, INDEX_EXT);
        {
            let _publishing = self.publish.lock().unwrap_or_else(PoisonError::into_inner);
            self.dir.require_writer()?;
            let mut published = Vec::with_capacity(opened.len());
            for (tmp, segment, path) in opened {
                self.dir.publish(tmp, &path)?;
                published.push(Arc::new(segment.published_as(path)));
            }
            self.dir.publish(&index_tmp, &index_path)?;
            self.dir.sync()?;
            let index = index.published_as(index_path);
            // Batches may have been committed since `snapshot` was taken:
            // derive from the current set, which holds their segments.
            let current = self.snapshot.load();
            let segments = current
                .segments
                .iter()
                .filter(|segment| !merged_numbers.contains(&segment.number()))
                .cloned()
                .chain(published)
                .collect();
            let runs = current
                .index
                .iter()
                .filter(|run| !replaced_numbers.contains(&run.number()))
                .cloned()
                .chain([Arc::new(index)])
                .collect();
            self.snapshot.store(Arc::new(BlobSnapshot::assemble(runs, segments)));
        }

        // Step 4: the new files are durable and visible; remove what they
        // replace. A crash before this leaves redundant files that the
        // next open (index runs) or a later compaction (segments) removes.
        for run in replaced {
            self.dir.remove(run.path())?;
        }
        for segment in merged {
            self.dir.remove(segment.path())?;
        }
        Ok(())
    }
}

/// What one compaction works on.
#[derive(Clone, Copy)]
struct Plan<'a> {
    snapshot: &'a BlobSnapshot,
    /// The segments the new index run is about.
    in_play: &'a [&'a Arc<Segment>],
    /// Those of them that are merged into new segments and removed.
    merged: &'a [&'a Arc<Segment>],
    /// The index runs the new one replaces.
    replaced: &'a [Arc<IndexRun>],
}

/// Reads the directory: opens every segment not already in `open`, picks
/// the index runs to use, and lists what there is to report. Changes
/// nothing.
fn scan(dir: &StoreDir, open: &BlobSnapshot) -> Result<Scan, StoreError> {
    // A file already open is kept only while its name leads to the file
    // it has mapped: a number is never given twice by one writer, but a
    // store that was removed and made again starts counting anew.
    let open_segments: HashMap<u32, &Arc<Segment>> = open
        .segments
        .iter()
        .filter(|segment| segment.is_current())
        .map(|segment| (segment.number(), segment))
        .collect();
    let mut segments = Vec::new();
    let mut index_numbers = Vec::new();
    let mut recovery = Recovery::default();
    for listed in dir.list()? {
        match listed {
            Listed::Tmp(path) => recovery.incomplete.push(path),
            Listed::Final(number, extension) => {
                if extension == INDEX_EXT {
                    index_numbers.push(number);
                } else if extension == SEGMENT_EXT {
                    if let Some(segment) = open_segments.get(&number) {
                        segments.push(Arc::clone(segment));
                        continue;
                    }
                    let path = dir.final_path(number, SEGMENT_EXT);
                    match Segment::open(path.clone(), number) {
                        Ok(segment) => segments.push(Arc::new(segment)),
                        Err(FileError::Damaged(reason)) => recovery.damaged.push((path, reason)),
                        Err(other) => return Err(file_error(other, "open segment", path)),
                    }
                }
            }
        }
    }
    // Newest first, an index run is used if its segments all exist and
    // none of them is covered by a newer run in use. Any other is a
    // leftover: of a compaction that crashed before it removed the runs
    // it replaced (the new run covers their segments), or of a segment
    // that was set aside.
    index_numbers.sort_unstable_by_key(|&number| Reverse(number));
    let present: HashSet<u32> = segments.iter().map(|segment| segment.number()).collect();
    let mut covered: HashSet<u32> = HashSet::new();
    let mut index = Vec::new();
    for number in index_numbers {
        let path = dir.final_path(number, INDEX_EXT);
        let run = match open.index.iter().find(|run| run.number() == number && run.is_current()) {
            Some(run) => Arc::clone(run),
            None => match IndexRun::open(path.clone(), number) {
                Ok(run) => Arc::new(run),
                Err(FileError::Damaged(reason)) => {
                    recovery.damaged.push((path, reason));
                    continue;
                }
                Err(other) => return Err(file_error(other, "open index", path)),
            },
        };
        let usable = run.covered().iter().all(|segment| present.contains(segment))
            && !run.covered().iter().any(|segment| covered.contains(segment));
        if usable {
            covered.extend(run.covered());
            index.push(run);
        } else {
            recovery.obsolete.push(path);
        }
    }
    recovery.incomplete.sort();
    recovery.damaged.sort();
    recovery.obsolete.sort();
    Ok(Scan { index, segments, recovery })
}

/// [`scan`] for a reader beside a live writer: a compaction may remove a
/// file between the listing and the open, so a missing file means "list
/// again", a bounded number of times.
fn scan_retrying(dir: &StoreDir, open: &BlobSnapshot) -> Result<Scan, StoreError> {
    for _ in 0..OPEN_ATTEMPTS {
        match scan(dir, open) {
            Err(StoreError::Io { source, .. })
                if source.kind() == std::io::ErrorKind::NotFound && dir.path().is_dir() => {}
            other => return other,
        }
    }
    Err(StoreError::Busy { path: dir.path().to_owned() })
}

/// A batch of blobs being inserted. Frames are written to a temporary
/// segment as they are added, so a batch of any size needs memory for one
/// blob at a time. Dropping the batch without [`BlobBatch::commit`]
/// removes the temporary file. A blob or frame that is refused leaves the
/// batch as it was. A failed write to the temporary file ends the batch:
/// the file is removed, every later `add` fails, and so does `commit`,
/// also when the write that failed was the batch's first.
#[derive(Debug)]
pub struct BlobBatch<'s> {
    store: &'s BlobStore,
    /// Created with the first blob that is new, so that a batch of nothing
    /// but duplicates touches no file.
    builder: Option<SegmentBuilder>,
    duplicates: u64,
}

impl BlobBatch<'_> {
    /// True if the blob need not be written: the batch holds it, or the
    /// store holds a frame for it that passes its checksum. A damaged copy
    /// does not count: adding the blob again is how it is repaired.
    fn held(&self, id: &ContentId) -> bool {
        self.builder.as_ref().is_some_and(|builder| builder.contains(id))
            || self.store.snapshot.load().holds_intact(&key_of(id))
    }

    fn builder(&mut self) -> Result<&mut SegmentBuilder, StoreError> {
        let builder = match self.builder.take() {
            Some(builder) => builder,
            None => SegmentBuilder::create(&self.store.dir.tmp_path(SEGMENT_EXT))?,
        };
        Ok(self.builder.insert(builder))
    }

    /// Adds `content` under `id`. The store hashes it, as a git blob for a
    /// blob id and with SHA-256 for an LFS id, and refuses content that
    /// does not hash to `id` ([`StoreError::HashMismatch`]); the batch is
    /// unchanged then and can go on. Returns `false` if the store or the
    /// batch already holds the blob.
    pub fn add(&mut self, id: &ContentId, content: &[u8]) -> Result<bool, StoreError> {
        if self.held(id) {
            self.duplicates += 1;
            return Ok(false);
        }
        self.builder()?.add(id, content)
    }

    /// Adds a frame as received from a server: `bytes` is exactly one
    /// frame ([`Frame::as_bytes`] on the sending side). The frame is
    /// decoded and its content checked against its id, then stored as it
    /// is, without compressing it again. A frame that fails any check is
    /// refused ([`StoreError::InvalidFrame`]); the batch is unchanged then
    /// and can go on. Returns `false` if the store or the batch already
    /// holds the blob.
    pub fn add_frame(&mut self, bytes: &[u8]) -> Result<bool, StoreError> {
        let frame = Frame::parse(bytes)?;
        if self.held(&frame.id()) {
            self.duplicates += 1;
            return Ok(false);
        }
        self.builder()?.add_frame(&frame)
    }

    /// Adds a blob that a [`BlobEncoder`] has already checked against its
    /// id and encoded, possibly on another thread. The frame is appended
    /// as it is: nothing is hashed or compressed here, which is what lets
    /// many threads prepare blobs for the one writer. Returns `false` if
    /// the store or the batch already holds the blob.
    pub fn add_encoded(&mut self, blob: &EncodedBlob) -> Result<bool, StoreError> {
        if self.held(&blob.id()) {
            self.duplicates += 1;
            return Ok(false);
        }
        self.builder()?.add_frame_unverified(&blob.frame()).map(|()| true)
    }

    /// Blobs added so far that are new.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.builder.as_ref().map_or(0, SegmentBuilder::frames)
    }

    /// True if nothing new was added.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Finishes the segment, syncs the file and the directory, and makes
    /// the blobs visible to readers. When this returns `Ok`, they survive
    /// a crash. A batch with nothing new writes no file.
    pub fn commit(mut self) -> Result<BlobBatchReport, StoreError> {
        let duplicates = self.duplicates;
        let Some(builder) = self.builder.take() else {
            return Ok(BlobBatchReport { segment: None, duplicates });
        };
        // A write to the temporary file failed and took the file with it:
        // the batch is lost, also when no frame was added before.
        builder.writable()?;
        if builder.frames() == 0 {
            return Ok(BlobBatchReport { segment: None, duplicates });
        }
        let (finished, _) = builder.finish_with_slots()?;
        let published = {
            let _publishing = self.store.publish.lock().unwrap_or_else(PoisonError::into_inner);
            self.store.install_segment(&finished.path)
        };
        match published {
            Ok(segment) => Ok(BlobBatchReport { segment: Some(segment), duplicates }),
            Err(error) => {
                // Best effort: the next writer open removes it otherwise.
                let _ = self.store.dir.remove(&finished.path);
                Err(error)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use hr_core::Oid;

    use super::*;
    use crate::dir::Fault;
    use crate::hash::content_id_of;

    /// A path for a store of this test; `done` removes it again.
    fn scratch(name: &str) -> PathBuf {
        let root =
            std::env::temp_dir().join(format!("hr-store-blob-unit-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        root
    }

    fn done(root: &Path) {
        std::fs::remove_dir_all(root).unwrap();
    }

    fn blob(seed: u8) -> (ContentId, Vec<u8>) {
        let content: Vec<u8> = (0..300u32).map(|i| seed ^ i.to_le_bytes()[0]).collect();
        (content_id_of(&ContentId::Blob(Oid::ZERO), &content), content)
    }

    fn commit(store: &BlobStore, seed: u8) -> Result<BlobBatchReport, StoreError> {
        let (id, content) = blob(seed);
        let mut batch = store.batch()?;
        batch.add(&id, &content)?;
        batch.commit()
    }

    fn reads(store: &BlobStore, seed: u8) -> bool {
        let (id, content) = blob(seed);
        let mut out = Vec::new();
        store.get(&id, &mut out).is_ok() && out == content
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

    /// Index only: no segment is small enough to merge.
    const INDEX_ONLY: CompactOptions =
        CompactOptions { merge_segments_below: 0, target_segment_bytes: 32 << 20 };
    /// Every segment of these tests is small enough to merge.
    const MERGE_ALL: CompactOptions =
        CompactOptions { merge_segments_below: 1 << 20, target_segment_bytes: 32 << 20 };

    #[test]
    fn a_commit_whose_rename_fails_leaves_nothing_behind() {
        let root = scratch("rename");
        let store = BlobStore::open(&root).unwrap();
        commit(&store, 1).unwrap();
        store.dir.fail_next(Fault::Rename);
        let failed = commit(&store, 2);
        assert!(
            matches!(failed, Err(StoreError::Io { op: "rename into place", .. })),
            "{failed:?}"
        );
        assert_eq!(names(&root), ["0000000001.seg"], "no segment and no temporary file");
        assert!(reads(&store, 1) && !store.contains(&blob(2).0));
        // The writer is sound: the same batch goes in.
        assert!(commit(&store, 2).unwrap().segment.is_some());
        assert!(reads(&store, 2));
        drop(store);
        let reopened = BlobStore::open(&root).unwrap();
        assert!(reopened.recovery().is_clean());
        assert_eq!(reopened.snapshot().verify(1).unwrap(), 2);
        drop(reopened);
        done(&root);
    }

    #[test]
    fn a_commit_whose_directory_sync_fails_stops_the_writer() {
        let root = scratch("sync");
        let store = BlobStore::open(&root).unwrap();
        commit(&store, 1).unwrap();
        store.dir.fail_next(Fault::SyncDirectory);
        let failed = commit(&store, 2);
        assert!(matches!(failed, Err(StoreError::Io { op: "sync directory", .. })), "{failed:?}");
        // Not acknowledged and not visible through this handle. The
        // segment has its final name: it may be there after a restart.
        assert!(!store.contains(&blob(2).0));
        assert_eq!(names(&root), ["0000000001.seg", "0000000002.seg"]);
        assert!(matches!(store.batch(), Err(StoreError::Unsynced { .. })));
        assert!(matches!(store.compact(&INDEX_ONLY), Err(StoreError::Unsynced { .. })));
        assert!(matches!(store.compact_tiered(&INDEX_ONLY), Err(StoreError::Unsynced { .. })));
        assert!(reads(&store, 1), "reads go on");
        drop(store);
        let reopened = BlobStore::open(&root).unwrap();
        assert!(reopened.recovery().is_clean());
        assert!(reads(&reopened, 1) && reads(&reopened, 2));
        assert!(commit(&reopened, 3).unwrap().segment.is_some());
        drop(reopened);
        done(&root);
    }

    /// A compaction that fails keeps what it was to replace, in the
    /// directory and in the snapshot.
    #[test]
    fn a_compaction_that_fails_keeps_its_inputs() {
        let root = scratch("compaction");
        let store = BlobStore::open(&root).unwrap();
        for seed in 1..=3 {
            commit(&store, seed).unwrap();
        }
        let three = ["0000000001.seg", "0000000002.seg", "0000000003.seg"];

        // The first rename is the one of the merged segment.
        store.dir.fail_next(Fault::Rename);
        let failed = store.compact(&MERGE_ALL);
        assert!(
            matches!(failed, Err(StoreError::Io { op: "rename into place", .. })),
            "{failed:?}"
        );
        assert_eq!(names(&root), three, "no file of the compaction is left");
        assert_eq!(store.stats().segments, 3);
        assert!((1..=3).all(|seed| reads(&store, seed)));

        store.dir.fail_next(Fault::SyncDirectory);
        let failed = store.compact(&MERGE_ALL);
        assert!(matches!(failed, Err(StoreError::Io { op: "sync directory", .. })), "{failed:?}");
        // The merged segment and the index run have final names beside
        // the segments they were to replace; this handle uses neither.
        assert_eq!(names(&root).len(), 5);
        assert_eq!((store.stats().segments, store.stats().index_runs), (3, 0));
        assert!((1..=3).all(|seed| reads(&store, seed)));
        assert!(matches!(store.compact(&MERGE_ALL), Err(StoreError::Unsynced { .. })));
        drop(store);
        let reopened = BlobStore::open(&root).unwrap();
        assert!(reopened.recovery().is_clean(), "{:?}", reopened.recovery());
        assert!((1..=3).all(|seed| reads(&reopened, seed)));
        assert_eq!(reopened.snapshot().verify(1).unwrap(), 6, "every blob twice until merged");
        drop(reopened);
        done(&root);
    }

    /// "Batches can be committed meanwhile": a compaction publishes a
    /// snapshot made from the current one, not from the one it started
    /// with. The batch here is committed between the two, which is where
    /// a compaction on another thread would meet it.
    #[test]
    fn a_batch_committed_while_a_compaction_runs_stays_visible() {
        for options in [INDEX_ONLY, MERGE_ALL] {
            let root = scratch("meanwhile");
            let store = BlobStore::open(&root).unwrap();
            commit(&store, 1).unwrap();
            commit(&store, 2).unwrap();
            let started_with = store.snapshot.load_full();
            commit(&store, 3).unwrap();

            let report = store
                .compact_from(&started_with, &options, |snapshot| snapshot.index.clone())
                .unwrap();
            assert!(report.index_rebuilt);
            assert_eq!(report.indexed_blobs, 2);
            assert!((1..=3).all(|seed| reads(&store, seed)), "{options:?}");
            let stats = store.stats();
            assert_eq!((stats.frames, stats.unindexed_segments), (3, 1), "{options:?}");
            drop(store);
            done(&root);
        }
    }
}
