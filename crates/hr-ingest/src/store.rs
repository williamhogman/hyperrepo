//! The destination: a tree store and a blob store under one directory,
//! bound to one LFS policy.
//!
//! ```text
//! <root>/INGEST     which LFS policy filled this store
//!        REPAIR     present while the closure rule cannot be assumed
//!        trees/     hr-store tree runs
//!        blobs/     hr-store blob segments
//! ```
//!
//! Ingest relies on one invariant of a store it fills, the closure rule:
//! **a tree record is in the tree store only if every tree record below
//! it and the content of every file below it are in the stores too.** It
//! is what lets a walk stop at a tree the store holds, and it holds
//! because ingest writes blobs first and then all tree records of a
//! batch in one atomic run. A store filled any other way (lazily, by a
//! node) does not keep the rule, so ingest refuses a directory that holds
//! data and does not carry its marker.
//!
//! Damage breaks the rule from below: a segment set aside at open takes
//! its blobs with it, and the trees above them stay. So the rule is not
//! taken on trust. Every open looks for damage ([`StoreDamage`]), and
//! what it finds is recorded in the `REPAIR` marker. While the marker is
//! there, [`IngestStore::needs_repair`] is true and every ingest walks
//! its commits in full, putting back what is missing; the caller removes
//! the marker with [`IngestStore::mark_repaired`] once every commit it
//! serves has been ingested again.
//!
//! **The loss is recorded first and the damaged data dropped second.**
//! An open looks at the stores without changing them, writes the marker
//! for what it sees, and only then opens them for writing, which sets
//! the damaged files aside. An open that cannot write the marker fails
//! and leaves the damaged files where the next open finds them. A
//! compaction can only say what it dropped after it dropped it
//! ([`IngestStore::maintain`]); the process then knows at once, and no
//! ingest and no further maintenance is done until the marker is on
//! disk.

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};

use std::sync::atomic::{AtomicBool, Ordering};

use hr_store::{BlobCompaction, BlobStore, CompactOptions, TreeCompaction, TreeStore};

use crate::error::{IngestError, StoreDamage};

/// What a mount shows for a file that is a git-lfs pointer in git.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum LfsPolicy {
    /// The pointer itself, exactly as a checkout with
    /// `GIT_LFS_SKIP_SMUDGE=1` has it: the entry's size is the pointer's
    /// size and its content is the git blob. No blob is parsed.
    #[default]
    Pointer,
    /// The content the pointer names, where a plain checkout with
    /// git-lfs has it: for a file whose path the commit's attributes give
    /// `filter=lfs` (judged by stock `git check-attr`) and whose blob
    /// git-lfs decodes as a pointer (`hr_core::LfsPointer::recognize`).
    /// The content is taken from a local git-lfs object directory,
    /// checked against the pointer's SHA-256, and stored under that id;
    /// the entry's size is the content's size. Every other file is the
    /// blob it is, pointer text included.
    ///
    /// Provisional. A tree record holds one answer per entry and is
    /// keyed by the tree alone, so one store cannot hold two commits
    /// that have the same tree under attributes that give a pointer in
    /// it different answers (the directory moved, or a `.gitattributes`
    /// above it changed without the tree changing). The second of them
    /// is refused (`IngestError::LfsAnswersDiffer`), never shown with
    /// the answers of the first; and because a stored record does not
    /// say which place it was made for, every ingest walks every tree
    /// of its commits. See the crate's README, "LFS policies".
    Resolve {
        /// git-lfs's storage directory, `<git dir>/lfs`: the object with
        /// SHA-256 `aabbcc...` is the file `objects/aa/bb/aabbcc...`
        /// below it.
        lfs_dir: PathBuf,
    },
}

impl LfsPolicy {
    /// The name the store's marker records, which is also what the
    /// command line calls the policy.
    #[must_use]
    pub fn name(&self) -> &'static str {
        match self {
            LfsPolicy::Pointer => POINTER,
            LfsPolicy::Resolve { .. } => RESOLVE,
        }
    }
}

const POINTER: &str = "pointer";
const RESOLVE: &str = "resolve";

/// Name of the marker file in the store root.
const MARKER: &str = "INGEST";
/// Name of the file that says the closure rule cannot be assumed.
const REPAIR_MARKER: &str = "REPAIR";

/// What [`IngestStore::maintain`] did.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Maintenance {
    /// The tree store's tiered compaction.
    pub trees: TreeCompaction,
    /// The blob store's tiered compaction.
    pub blobs: BlobCompaction,
}

impl Maintenance {
    /// True if a compaction had to drop something for good: a tree whose
    /// every copy was damaged, or a damaged frame. The store then needs
    /// repair, and [`IngestStore::maintain`] has said so in the marker.
    #[must_use]
    pub fn lost_data(&self) -> bool {
        self.trees.lost_trees > 0 || self.blobs.dropped_damaged > 0
    }
}
/// First line of the marker. The number changes when the meaning of a
/// store's content changes in a way an older ingest would get wrong.
const MARKER_HEADER: &str = "hr-ingest store 1";

/// The stores ingest fills. See the module documentation.
#[derive(Debug)]
pub struct IngestStore {
    root: PathBuf,
    trees: TreeStore,
    blobs: BlobStore,
    lfs: LfsPolicy,
    /// What this open found damaged.
    damage: StoreDamage,
    /// True while the `REPAIR` marker exists, and from the moment a
    /// compaction reports a loss.
    needs_repair: AtomicBool,
    /// True while a loss a compaction reported is not in the `REPAIR`
    /// marker yet: writing the marker failed.
    unrecorded: AtomicBool,
}

impl IngestStore {
    /// Opens the stores under `root` for writing, creating them if
    /// needed, and binds them to the policy `lfs`.
    ///
    /// Fails with [`IngestError::PolicyMismatch`] if the store was filled
    /// under the other policy, and with [`IngestError::StoreMarker`] if
    /// it holds data without a marker. As with any hr-store, only one
    /// process can hold a store open for writing.
    pub fn open(root: &Path, lfs: LfsPolicy) -> Result<IngestStore, IngestError> {
        // The policy first: a store of the other policy is refused
        // before anything in it is touched.
        let marker = root.join(MARKER);
        let bound = match std::fs::read_to_string(&marker) {
            Ok(text) => {
                let stored = parse_marker(&text).ok_or(IngestError::StoreMarker {
                    path: marker.clone(),
                    reason: "unknown content",
                })?;
                if stored != lfs.name() {
                    return Err(IngestError::PolicyMismatch {
                        path: root.to_owned(),
                        stored,
                        requested: lfs.name(),
                    });
                }
                true
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => false,
            Err(source) => {
                return Err(IngestError::Io { op: "read", path: marker, source });
            }
        };
        // Then the damage, recorded before anything is set aside: a look
        // at the stores that changes nothing says which files a writer
        // will set aside, and the marker is written for them first. An
        // open that ends between the two steps leaves either the marker
        // or the damaged files, never neither. A store that is in repair
        // already has nothing more to record.
        let (tree_dir, blob_dir) = (root.join("trees"), root.join("blobs"));
        let repair_marker = root.join(REPAIR_MARKER);
        if !repair_marker.exists() {
            let mut ahead = StoreDamage::default();
            if tree_dir.is_dir() {
                ahead.tree_files = TreeStore::open_read_only(&tree_dir)?.recovery().damaged;
            }
            if blob_dir.is_dir() {
                ahead.blob_files = BlobStore::open_read_only(&blob_dir)?.recovery().damaged;
            }
            if !ahead.is_empty() {
                write_repair_marker(root, &repair_marker, &ahead)?;
            }
        }
        let trees = TreeStore::open(&tree_dir)?;
        let blobs = BlobStore::open(&blob_dir)?;
        if !bound {
            if trees.stats().records != 0 || blobs.stats().frames != 0 {
                return Err(IngestError::StoreMarker {
                    path: marker,
                    reason: "the stores hold data that no ingest vouches for",
                });
            }
            write_marker(root, &marker, lfs.name())?;
        }
        // What the stores set aside, and the trees no run can read any
        // more (those stay where they are, so every open finds them
        // again). Looked for on every open: the closure rule is the basis
        // of every "this commit is present", and damage is how it breaks.
        let damage = StoreDamage {
            tree_files: trees.recovery().damaged,
            blob_files: blobs.recovery().damaged,
            unreadable_trees: trees.snapshot().unreadable(),
        };
        if !damage.is_empty() {
            write_repair_marker(root, &repair_marker, &damage)?;
        }
        let needs_repair = AtomicBool::new(repair_marker.exists());
        Ok(IngestStore {
            root: root.to_owned(),
            trees,
            blobs,
            lfs,
            damage,
            needs_repair,
            unrecorded: AtomicBool::new(false),
        })
    }

    /// What this open found damaged in the stores: files that were set
    /// aside and trees that no longer read. Empty for a healthy store.
    /// Whatever is listed here is also why [`IngestStore::needs_repair`]
    /// is true; log it and count it.
    #[must_use]
    pub fn damage(&self) -> &StoreDamage {
        &self.damage
    }

    /// True while the store may hold a tree without everything below it:
    /// this open or an earlier one found damage, or a compaction had to
    /// drop damaged data, and [`IngestStore::mark_repaired`] has not been
    /// called since. While it is true, an ingest does not stop at a tree
    /// the store holds; it walks the whole commit and puts back whatever
    /// is missing or does not read, which costs in proportion to the
    /// commit and not to the difference.
    #[must_use]
    pub fn needs_repair(&self) -> bool {
        self.needs_repair.load(Ordering::Acquire)
    }

    /// Declares the store whole again and removes the marker. Call it
    /// after every commit the store is meant to serve has been ingested
    /// (or repaired with `Ingester::repair_commit`) since the damage was
    /// found: ingest cannot know that set, its caller does.
    pub fn mark_repaired(&self) -> Result<(), IngestError> {
        let marker = self.root.join(REPAIR_MARKER);
        match std::fs::remove_file(&marker) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(source) => return Err(IngestError::Io { op: "remove", path: marker, source }),
        }
        sync_dir(&self.root)?;
        self.unrecorded.store(false, Ordering::Release);
        self.needs_repair.store(false, Ordering::Release);
        Ok(())
    }

    /// Writes the `REPAIR` marker for a loss that a compaction reported
    /// and that is not on disk yet. Every ingest and every maintenance
    /// starts with it: while the loss cannot be recorded, the next
    /// process could not know of it, so nothing is answered.
    pub(crate) fn record_loss(&self) -> Result<(), IngestError> {
        if self.unrecorded.load(Ordering::Acquire) {
            let lost = StoreDamage::default();
            write_repair_marker(&self.root, &self.root.join(REPAIR_MARKER), &lost)?;
            self.unrecorded.store(false, Ordering::Release);
        }
        Ok(())
    }

    /// A compaction dropped damaged data for good: the process knows
    /// from here on, whatever happens to the marker.
    fn note_loss(&self) -> Result<(), IngestError> {
        self.needs_repair.store(true, Ordering::Release);
        self.unrecorded.store(true, Ordering::Release);
        self.record_loss()
    }

    /// Keeps lookups in the stores cheap: merges tree runs by tier and
    /// indexes the blob segments written since the last call, both at a
    /// cost that follows what was added. Ingest does not do this itself,
    /// because a merge that crosses a tier rewrites a large part of a
    /// store while its caller waits: whoever owns the store calls it
    /// between ingests, after a bulk ingest and when idle. Without it
    /// every batch stays a run and a segment of its own, and every lookup
    /// searches each of them.
    ///
    /// A compaction that had to drop damaged data for good puts the store
    /// into repair ([`IngestStore::needs_repair`]); the report says so.
    /// A compaction learns of the damage by dropping it, so here the
    /// marker comes second. If it cannot be written the call fails,
    /// `needs_repair` is true all the same, and every later ingest and
    /// maintenance first tries the marker again and fails while it
    /// cannot be written.
    pub fn maintain(&self) -> Result<Maintenance, IngestError> {
        self.record_loss()?;
        // Each store's loss is noted before the other store is touched:
        // an error of the second must not take the first one's report
        // with it.
        let trees = self.trees.compact_tiered()?;
        if trees.lost_trees > 0 {
            self.note_loss()?;
        }
        let blobs = self.blobs.compact_tiered(&CompactOptions::default())?;
        if blobs.dropped_damaged > 0 {
            self.note_loss()?;
        }
        Ok(Maintenance { trees, blobs })
    }

    /// The tree store.
    #[must_use]
    pub fn trees(&self) -> &TreeStore {
        &self.trees
    }

    /// The blob store.
    #[must_use]
    pub fn blobs(&self) -> &BlobStore {
        &self.blobs
    }

    /// The policy the store is bound to.
    #[must_use]
    pub fn lfs(&self) -> &LfsPolicy {
        &self.lfs
    }
}

impl Drop for IngestStore {
    /// A last try for a loss that could not be recorded while the store
    /// was open.
    fn drop(&mut self) {
        let _ = self.record_loss();
    }
}

/// The policy name a marker file states, if it is a marker this build
/// understands.
fn parse_marker(text: &str) -> Option<&'static str> {
    let mut lines = text.lines();
    if lines.next() != Some(MARKER_HEADER) {
        return None;
    }
    let policy = match lines.next()?.strip_prefix("lfs ")? {
        POINTER => POINTER,
        RESOLVE => RESOLVE,
        _ => return None,
    };
    lines.next().is_none().then_some(policy)
}

/// Writes the marker so that it is either complete or absent after a
/// crash: a temporary file, synced, renamed, and the directory synced.
fn write_marker(root: &Path, marker: &Path, policy: &str) -> Result<(), IngestError> {
    write_file_durably(root, marker, &format!("{MARKER_HEADER}\nlfs {policy}\n"))
}

/// Writes the repair marker: that it exists is what counts; what it says
/// is for whoever looks at the store by hand.
fn write_repair_marker(
    root: &Path,
    marker: &Path,
    damage: &StoreDamage,
) -> Result<(), IngestError> {
    let mut text = String::from(
        "hr-ingest repair 1\nThe stores lost data to damage. Ingest walks every commit in full\n\
         until the owner of the store calls mark_repaired.\n",
    );
    for (path, reason) in damage.tree_files.iter().chain(&damage.blob_files) {
        text.push_str(&format!("set aside {}: {reason}\n", path.display()));
    }
    for tree in &damage.unreadable_trees {
        text.push_str(&format!("unreadable tree {tree}\n"));
    }
    write_file_durably(root, marker, &text)
}

fn io_error(op: &'static str, path: &Path) -> impl FnOnce(std::io::Error) -> IngestError {
    let path = path.to_owned();
    move |source| IngestError::Io { op, path, source }
}

fn sync_dir(dir: &Path) -> Result<(), IngestError> {
    File::open(dir).and_then(|dir| dir.sync_all()).map_err(io_error("sync", dir))
}

/// A file that is either complete or absent after a crash: written under
/// a temporary name, synced, renamed, and the directory synced.
fn write_file_durably(root: &Path, path: &Path, text: &str) -> Result<(), IngestError> {
    let name = path.file_name().unwrap_or_default().to_string_lossy();
    let tmp = root.join(format!("{name}.tmp-{}", std::process::id()));
    let mut file = File::create(&tmp).map_err(io_error("create", &tmp))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .map_err(io_error("write", &tmp))?;
    drop(file);
    std::fs::rename(&tmp, path).map_err(io_error("rename", &tmp))?;
    sync_dir(root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn marker_text_round_trips_and_nothing_else_parses() {
        for policy in [POINTER, RESOLVE] {
            assert_eq!(parse_marker(&format!("{MARKER_HEADER}\nlfs {policy}\n")), Some(policy));
        }
        for text in [
            "",
            "hr-ingest store 1\n",
            "hr-ingest store 2\nlfs pointer\n",
            "hr-ingest store 1\nlfs smudge\n",
            "hr-ingest store 1\nlfs pointer\nextra\n",
            "hr-ingest store 1\npointer\n",
        ] {
            assert_eq!(parse_marker(text), None, "{text:?}");
        }
    }
}
