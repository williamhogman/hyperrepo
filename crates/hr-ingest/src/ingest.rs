//! Ingest: from commits in a git repository to tree records and blob
//! content in the stores.
//!
//! One batch of commits goes through these steps, in this order:
//!
//! 1. **Find the new trees.** Walk down from each root tree, level by
//!    level, and stop at every tree the tree store holds and can read.
//!    By the closure rule (see [`crate::store`]) everything below such a
//!    tree is in the stores already, so the walk reads exactly the trees
//!    that are new. A repair does not stop: it walks the whole commit.
//!    Neither does any ingest under the `Resolve` policy: there a
//!    stored record is right for one place only, and the store does not
//!    say which, so no tree record is taken on trust.
//! 2. **Size every file of the new trees.** A blob the blob store holds
//!    has its size in the store's index; a blob it does not hold is new,
//!    and its size comes from the object header.
//! 3. **Store the new blobs**, in batches bounded by bytes.
//! 4. **Resolve LFS pointers** (policy `Resolve` only): ask stock git
//!    which files of the walked trees git-lfs filters, at every place
//!    such a tree stands at in the batch; decode their blobs as git-lfs
//!    would, check that the objects exist, store the objects. A tree
//!    that gets different answers at two places fails the batch.
//! 5. **Store the tree records**, all of them in one atomic run. A
//!    record that differs from the one the store holds for its tree
//!    fails the batch.
//!
//! Blobs go first and trees last because the closure rule must hold at
//! every instant, also after a crash: a tree record that is visible
//! promises that its content is. A crash before step 5 leaves blobs that
//! no tree refers to yet; the next ingest finds them present and goes on
//! from there.
//!
//! Under the `Pointer` policy the cost of a batch is proportional to
//! what is new; under `Resolve` it is proportional to the trees of its
//! commits (the files are read once, as under `Pointer`). [`IngestStats`]
//! counts every object read from the source, so that a test (and a
//! budget) can hold ingest to it. Ingest does not compact the stores:
//! [`IngestStore::maintain`] does, when the owner of the store calls it.

use std::collections::hash_map::Entry;
use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::path::PathBuf;
use std::time::{Duration, Instant};

use hr_core::lfs::LFS_POINTER_SIZE_CUTOFF;
use hr_core::{ContentId, EntryKind, LfsPointer, LfsPointerError, Mode, Oid, Sha256, TreeEntryRef};
use hr_store::{BlobEncoder, EncodedBlob, ObjectId, RecordBuilder, StoreError};

use crate::error::{
    IngestError, LfsObjectState, LfsUnresolved, Location, MissingLfsObject, ObjectKind,
    UnsupportedPointer, UnsupportedTree,
};
use crate::pool::Pool;
use crate::repo::{CommitInfo, Odb, SourceRepo};
use crate::store::{IngestStore, LfsPolicy};
use crate::tree::TreeBytes;

/// The most threads [`IngestOptions::default`] uses: the store-formats
/// spike measured blob reads at 12 threads (9 times one thread) and
/// nothing beyond.
const DEFAULT_MAX_THREADS: usize = 12;

/// A thread is added to a step for every this many objects it has to
/// read. Reading and checking a tree or a blob header takes microseconds
/// and starting a thread tens of them, so a typical commit (about ten
/// trees and blobs) stays on the calling thread.
const OBJECTS_PER_THREAD: usize = 64;

/// A thread is added to a blob step for every this many bytes of content:
/// hashing and compressing them takes about a millisecond, well above the
/// cost of the thread.
const BYTES_PER_THREAD: u64 = 256 << 10;

/// The SHA-256 of no bytes: the id of the content of an empty file. A
/// pointer that states size 0 is smudged by git-lfs to an empty file
/// without looking for any object, whatever id it names.
const SHA256_OF_EMPTY: Sha256 = Sha256::from_bytes([
    0xe3, 0xb0, 0xc4, 0x42, 0x98, 0xfc, 0x1c, 0x14, 0x9a, 0xfb, 0xf4, 0xc8, 0x99, 0x6f, 0xb9, 0x24,
    0x27, 0xae, 0x41, 0xe4, 0x64, 0x9b, 0x93, 0x4c, 0xa4, 0x95, 0x99, 0x1b, 0x78, 0x52, 0xb8, 0x55,
]);

/// The name of the file git reads a directory's attributes from. Used
/// only to tell whether two places of one tree are the same place to
/// git's attributes ([`places`]), never to decide that git need not be
/// asked.
const ATTRIBUTES_FILE: &[u8] = b".gitattributes";

/// The most places one batch may have ([`places`]). Git stores a tree
/// once however many paths lead to it, so a commit of a few objects can
/// have more directories than can ever be listed; a batch that goes over
/// the limit fails with [`IngestError::TooManyPlaces`]. The number is
/// the one hr-server's attribute walk has for tree entries, about fifty
/// times the directories of the monorepo (Proposed; no budget names it).
const MAX_PLACES: usize = 1 << 20;

/// How an [`Ingester`] works.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct IngestOptions {
    /// The most threads to read, hash and compress on. Store writes stay
    /// on the calling thread whatever this is. At least 1.
    pub threads: usize,
    /// Bytes of blob content (uncompressed) per blob batch: what is held
    /// in memory at once, and about what one blob segment holds. A blob
    /// larger than this is a batch of its own.
    pub blob_batch_bytes: u64,
    /// How many commits of a range are ingested as one batch. A batch
    /// costs a fixed number of file syncs however many commits it holds,
    /// and its tree records become visible together.
    pub commits_per_batch: usize,
}

impl Default for IngestOptions {
    /// As many threads as the machine has, up to 12; blob batches of
    /// 32 MiB, the size the blob store compacts small segments into; 64
    /// commits per batch of a range.
    fn default() -> IngestOptions {
        let cores = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
        IngestOptions {
            threads: cores.min(DEFAULT_MAX_THREADS),
            blob_batch_bytes: 32 << 20,
            commits_per_batch: 64,
        }
    }
}

/// What an ingest did. Every field but `elapsed` is a deterministic
/// counter: it depends on the repository and on what the store held, not
/// on the machine or the number of threads.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct IngestStats {
    /// Commits asked for.
    pub commits: u64,
    /// Commits for which nothing was read beyond the commit object: the
    /// store held their root tree when their batch began, or an older
    /// commit of the same batch has the same root tree. (Where batches
    /// end changes this count in one case only: a commit whose root tree
    /// is also a subtree of an older commit of the same call, which for
    /// real histories means the empty tree.) Under the `Resolve` policy
    /// and in a repair a held root tree is walked all the same, so only
    /// a second commit with the same root tree in one batch counts.
    pub commits_present: u64,
    /// Tree objects read from the source: the new trees, and under the
    /// `Resolve` policy and in a repair every tree of the commits.
    pub trees_read: u64,
    /// Tree records inserted into the tree store.
    pub trees_inserted: u64,
    /// Bytes of the inserted tree records.
    pub tree_record_bytes: u64,
    /// Blob headers read from the source to learn a size.
    pub blob_headers_read: u64,
    /// Blobs whose content was read from the source.
    pub blobs_read: u64,
    /// Blobs inserted into the blob store under their git id.
    pub blobs_inserted: u64,
    /// Bytes of content of the blobs read.
    pub blob_bytes: u64,
    /// Paths stock `git check-attr` was asked about: the regular files
    /// of the commits that are long enough to be an LFS pointer, once
    /// for every place their tree stands at in a batch (policy `Resolve`
    /// only).
    pub lfs_attribute_queries: u64,
    /// Blobs whose first bytes were read back from the blob store to see
    /// whether git-lfs decodes them as pointers: the distinct blobs at
    /// paths with `filter=lfs` (policy `Resolve` only).
    pub lfs_probes: u64,
    /// Distinct blobs among them that are pointers and were resolved.
    pub lfs_pointers: u64,
    /// LFS object files read.
    pub lfs_objects_read: u64,
    /// LFS objects inserted into the blob store under their SHA-256.
    pub lfs_objects_inserted: u64,
    /// Bytes of content of the LFS objects read.
    pub lfs_bytes: u64,
    /// Bytes written to blob segments for the inserted blobs and LFS
    /// objects: frame headers and compressed content.
    pub stored_bytes: u64,
    /// Wall-clock time of the call.
    pub elapsed: Duration,
}

impl IngestStats {
    /// Objects read from the source: trees, blobs and LFS objects.
    #[must_use]
    pub fn objects_read(&self) -> u64 {
        self.trees_read + self.blobs_read + self.lfs_objects_read
    }

    /// Adds every counter of `other`, and its time, to this one: the
    /// total of two calls.
    pub fn add(&mut self, other: &IngestStats) {
        self.commits += other.commits;
        self.commits_present += other.commits_present;
        self.trees_read += other.trees_read;
        self.trees_inserted += other.trees_inserted;
        self.tree_record_bytes += other.tree_record_bytes;
        self.blob_headers_read += other.blob_headers_read;
        self.blobs_read += other.blobs_read;
        self.blobs_inserted += other.blobs_inserted;
        self.blob_bytes += other.blob_bytes;
        self.lfs_attribute_queries += other.lfs_attribute_queries;
        self.lfs_probes += other.lfs_probes;
        self.lfs_pointers += other.lfs_pointers;
        self.lfs_objects_read += other.lfs_objects_read;
        self.lfs_objects_inserted += other.lfs_objects_inserted;
        self.lfs_bytes += other.lfs_bytes;
        self.stored_bytes += other.stored_bytes;
        self.elapsed += other.elapsed;
    }
}

/// What each thread owns: its handle to the object database (with its
/// own delta cache), a buffer objects are read into, and a compressor.
#[derive(Debug)]
struct Worker {
    odb: Odb,
    buf: Vec<u8>,
    encoder: BlobEncoder,
}

/// Where a new tree was found: what an error message shows as its path.
#[derive(Debug, Clone)]
enum Origin {
    /// The root tree of this commit.
    Root(Oid),
    /// An entry of another new tree: its index in the list of new trees
    /// and where the entry's name is in that tree's bytes.
    Child { parent: usize, name: Range<usize> },
}

/// A tree of the walk: the object's bytes, checked against its id. It
/// is one the store does not hold yet or, where no stored record is
/// taken on trust (a repair, the `Resolve` policy), any tree of the
/// commits. The lists and comments below call these the new trees.
#[derive(Debug)]
struct NewTree {
    oid: Oid,
    data: TreeBytes,
    origin: Origin,
}

/// A file entry of a new tree, remembered by where it is so that an error
/// about its blob can name a path.
#[derive(Debug, Clone)]
struct FileRef {
    oid: Oid,
    tree: usize,
    name: Range<usize>,
}

/// What step 2 learns about the files of the new trees.
#[derive(Debug)]
struct Sizes {
    /// The size of every file and symlink blob the new trees refer to.
    by_oid: HashMap<Oid, u64>,
    /// The blobs among them that the blob store does not hold, each with
    /// its size and one place it is at, in the order the walk met them (a
    /// directory's files stay together).
    new_blobs: Vec<(FileRef, u64)>,
}

/// Content to read, encode and store.
#[derive(Debug)]
enum Job {
    /// A git blob of this size, by its header.
    Blob { oid: Oid, size: u64 },
    /// An LFS object file of this size, by its directory entry.
    Lfs { sha256: Sha256, size: u64, path: PathBuf },
    /// The content of an empty file, which needs no object file.
    EmptyLfs,
}

impl Job {
    fn size(&self) -> u64 {
        match self {
            Job::Blob { size, .. } | Job::Lfs { size, .. } => *size,
            Job::EmptyLfs => 0,
        }
    }
}

/// The path of `leaf` (or of the tree itself) below the commit that led
/// the walk to `origin`.
fn location(trees: &[NewTree], origin: &Origin, leaf: Option<&[u8]>) -> Location {
    let mut names: Vec<&[u8]> = leaf.into_iter().collect();
    let mut origin = origin;
    let commit = loop {
        match origin {
            Origin::Root(commit) => break *commit,
            Origin::Child { parent, name } => {
                // A parent index always names an earlier tree of the same
                // list; a list that breaks this gives a shorter path, not
                // a panic.
                let Some(tree) = trees.get(*parent) else { break Oid::ZERO };
                names.push(tree.data.name(name.clone()));
                origin = &tree.origin;
            }
        }
    };
    names.reverse();
    Location { commit, path: names.join(&b'/') }
}

/// The path of the file entry `file`.
fn file_location(trees: &[NewTree], file: &FileRef) -> Location {
    match trees.get(file.tree) {
        Some(tree) => location(trees, &tree.origin, Some(tree.data.name(file.name.clone()))),
        None => Location { commit: Oid::ZERO, path: Vec::new() },
    }
}

/// One place a tree stands at in a batch: below one commit, at one
/// path. Under the `Resolve` policy what a tree's files are shown as
/// depends on the place, and one tree object can stand at several.
#[derive(Debug, Clone)]
struct Place {
    /// The tree, by its index in the list of new trees.
    tree: usize,
    /// The commit below which the place is.
    commit: Oid,
    /// The place of the directory above and where this entry's name is
    /// in that directory's bytes; `None` for a root tree.
    parent: Option<(usize, Range<usize>)>,
    /// What decides the attributes of the files in the tree here.
    context: u32,
}

/// What git's attributes of the files of a directory depend on, beside
/// the repository itself: the directory's path and the `.gitattributes`
/// entry (mode and id) of every directory from the root down to it
/// (gitattributes(5): attributes come from the `.gitattributes` file of
/// the path's directory and of the directories above it, and from files
/// of the repository). Two places with one context get one answer from
/// git for every file, so git is asked about one of them.
#[derive(Debug, Default)]
struct Contexts {
    ids: HashMap<ContextKey, u32>,
}

/// The context of the directory above (`None` for a root), the
/// directory's name, and its own `.gitattributes` entry.
type ContextKey = (Option<u32>, Vec<u8>, Option<(u32, Oid)>);

impl Contexts {
    fn id(&mut self, above: Option<u32>, name: &[u8], tree: &NewTree) -> u32 {
        let own = tree
            .data
            .entries()
            .find(|entry| entry.name == ATTRIBUTES_FILE)
            .map(|entry| (entry.raw_mode, entry.oid));
        let next = u32::try_from(self.ids.len()).unwrap_or(u32::MAX);
        *self.ids.entry((above, name.to_vec(), own)).or_insert(next)
    }
}

/// For every tree of the list, whether git has to be asked about a file
/// in it or below it: a regular file that is long enough to be a
/// pointer. A tree without one is the same record at every place.
fn asked_below(
    trees: &[NewTree],
    index_of: &HashMap<Oid, usize>,
    sizes: &HashMap<Oid, u64>,
) -> Vec<bool> {
    let own = |tree: &NewTree| {
        tree.data.entries().any(|entry| {
            entry.mode.kind() == EntryKind::File
                && sizes.get(&entry.oid).is_some_and(|&size| LfsPointer::possible_at_len(size))
        })
    };
    let subtrees = |tree: &NewTree| {
        let entries = tree.data.entries().filter(|entry| entry.mode == Mode::Tree);
        entries.filter_map(|entry| index_of.get(&entry.oid).copied()).collect::<Vec<usize>>()
    };
    // Trees name trees by hash, so there is no cycle: a tree is answered
    // when the trees below it are, with a stack in place of recursion.
    let mut known: Vec<Option<bool>> = vec![None; trees.len()];
    let mut stack: Vec<(usize, bool)> = Vec::new();
    for start in 0..trees.len() {
        stack.push((start, false));
        while let Some((tree, below_known)) = stack.pop() {
            if known[tree].is_some() {
                continue;
            }
            if own(&trees[tree]) {
                known[tree] = Some(true);
            } else if below_known {
                let below = subtrees(&trees[tree]);
                known[tree] = Some(below.iter().any(|&child| known[child] == Some(true)));
            } else {
                stack.push((tree, true));
                let below = subtrees(&trees[tree]);
                stack.extend(
                    below.into_iter().filter(|&child| known[child].is_none()).map(|c| (c, false)),
                );
            }
        }
    }
    known.into_iter().map(|answer| answer == Some(true)).collect()
}

/// Every place below the commits of a batch at which git has to be
/// asked about a file, and the directories above those places, a
/// directory before what is in it. A tree that stands at several places
/// with one context is listed once. A tree with no file that could be a
/// pointer in it or below it ([`asked_below`]) has no place: however
/// many paths lead to it, there is nothing to ask at any of them. A
/// tree that is not in the list is not looked below.
///
/// Fails with [`IngestError::TooManyPlaces`] when there are more than
/// `limit` places.
fn places(
    trees: &[NewTree],
    commits: &[CommitInfo],
    sizes: &HashMap<Oid, u64>,
    limit: usize,
) -> Result<Vec<Place>, IngestError> {
    let index_of: HashMap<Oid, usize> =
        trees.iter().enumerate().map(|(index, tree)| (tree.oid, index)).collect();
    let asked = asked_below(trees, &index_of, sizes);
    let mut contexts = Contexts::default();
    let mut listed: HashSet<(usize, u32)> = HashSet::new();
    let mut places: Vec<Place> = Vec::new();
    for commit in commits {
        if let Some(&tree) = index_of.get(&commit.tree).filter(|&&tree| asked[tree]) {
            let context = contexts.id(None, b"", &trees[tree]);
            if listed.insert((tree, context)) {
                places.push(Place { tree, commit: commit.commit, parent: None, context });
            }
        }
    }
    let mut next = 0;
    while let Some(place) = places.get(next) {
        let (tree, commit, above) = (place.tree, place.commit, place.context);
        for entry in trees[tree].data.entries() {
            if entry.mode != Mode::Tree {
                continue;
            }
            let Some(&child) = index_of.get(&entry.oid).filter(|&&child| asked[child]) else {
                continue;
            };
            let context = contexts.id(Some(above), entry.name, &trees[child]);
            if listed.insert((child, context)) {
                if places.len() >= limit {
                    return Err(IngestError::TooManyPlaces { commit, limit });
                }
                let parent = Some((next, entry.name_range()));
                places.push(Place { tree: child, commit, parent, context });
            }
        }
        next += 1;
    }
    Ok(places)
}

/// The path of `leaf` (or of the tree itself) at the place `place`.
fn place_location(
    trees: &[NewTree],
    places: &[Place],
    place: usize,
    leaf: Option<&[u8]>,
) -> Location {
    let mut names: Vec<&[u8]> = leaf.into_iter().collect();
    let mut at = places.get(place);
    let commit = at.map_or(Oid::ZERO, |place| place.commit);
    while let Some(Place { parent: Some((above, name)), .. }) = at {
        at = places.get(*above);
        if let Some(tree) = at.and_then(|place| trees.get(place.tree)) {
            names.push(tree.data.name(name.clone()));
        }
    }
    names.reverse();
    Location { commit, path: names.join(&b'/') }
}

/// Where git said `filter=lfs` for a file entry of a new tree, and where
/// it said something else: the first place of each kind.
#[derive(Debug, Clone, Copy, Default)]
struct Verdict {
    filtered_at: Option<usize>,
    plain_at: Option<usize>,
}

/// Reads the tree `oid`, checks it against its id and checks that every
/// entry parses.
fn read_tree(worker: &mut Worker, oid: &Oid) -> Result<TreeBytes, IngestError> {
    let data = worker.odb.read_verified(oid, ObjectKind::Tree, &mut worker.buf)?;
    TreeBytes::parse(data).map_err(|(offset, error)| IngestError::MalformedTree {
        tree: *oid,
        offset,
        error,
        location: None,
    })
}

/// Reads the content of `job`, checks it against its id and encodes it
/// for the blob store.
fn encode(worker: &mut Worker, job: &Job) -> Result<EncodedBlob, IngestError> {
    match job {
        Job::Blob { oid, size } => {
            let content = worker.odb.read(oid, ObjectKind::Blob, &mut worker.buf)?;
            if content.len() as u64 != *size {
                // The record would state a size the content does not have.
                return Err(IngestError::ObjectSizeMismatch {
                    oid: *oid,
                    header: *size,
                    actual: content.len() as u64,
                    location: None,
                });
            }
            worker.encoder.encode(&ContentId::Blob(*oid), content).map_err(|error| match error {
                StoreError::HashMismatch { actual: ObjectId::Blob(actual), .. } => {
                    IngestError::ObjectCorrupt {
                        kind: ObjectKind::Blob,
                        oid: *oid,
                        actual,
                        location: None,
                    }
                }
                other => other.into(),
            })
        }
        Job::EmptyLfs => Ok(worker.encoder.encode(&ContentId::Lfs(SHA256_OF_EMPTY), &[])?),
        Job::Lfs { sha256, size, path } => {
            let unreadable = |source| IngestError::LfsObjectUnreadable {
                sha256: *sha256,
                path: path.clone(),
                source,
            };
            let content = std::fs::read(path).map_err(unreadable)?;
            if content.len() as u64 != *size {
                return Err(unreadable(std::io::Error::other(format!(
                    "the file had {size} bytes when it was found and has {} now",
                    content.len()
                ))));
            }
            worker.encoder.encode(&ContentId::Lfs(*sha256), &content).map_err(|error| match error {
                StoreError::HashMismatch { actual: ObjectId::Lfs(actual), .. } => {
                    IngestError::LfsObjectCorrupt { sha256: *sha256, path: path.clone(), actual }
                }
                other => other.into(),
            })
        }
    }
}

/// The file an LFS object is kept in below git-lfs's storage directory.
fn lfs_object_path(lfs_dir: &std::path::Path, sha256: &Sha256) -> PathBuf {
    let hex = sha256.to_string();
    lfs_dir.join("objects").join(&hex[..2]).join(&hex[2..4]).join(&hex)
}

/// Ingests commits of one repository into one store.
///
/// An ingester keeps its threads' object database handles and buffers, so
/// a server keeps one per repository and calls it for every new commit.
#[derive(Debug)]
pub struct Ingester<'a> {
    repo: &'a SourceRepo,
    store: &'a IngestStore,
    options: IngestOptions,
    pool: Pool<Worker>,
}

impl<'a> Ingester<'a> {
    /// An ingester from `repo` into `store`.
    #[must_use]
    pub fn new(repo: &'a SourceRepo, store: &'a IngestStore, options: IngestOptions) -> Self {
        let pool = Pool::new(options.threads, || Worker {
            odb: repo.odb(),
            buf: Vec::new(),
            encoder: BlobEncoder::new(),
        });
        Ingester { repo, store, options, pool }
    }

    /// Makes the commit `commit` complete in the store: the record of
    /// every tree of the commit and the content of every file.
    ///
    /// Only what the store does not hold is written, and under the
    /// `Pointer` policy only that is read: a second call for the same
    /// commit does nothing, and a commit whose parent is in the store
    /// costs in proportion to the difference. After an error the store
    /// holds no tree record of the commit that it did not hold before;
    /// blobs that were stored stay, and the next call skips them.
    ///
    /// "Holds" means holds and can read: a tree whose record fails its
    /// checksum is read from the source again and stored again. While the
    /// store needs repair ([`IngestStore::needs_repair`]) the call is
    /// [`Ingester::repair_commit`].
    ///
    /// Under the `Resolve` policy no tree record is taken on trust: what
    /// a file is shown as depends on the attributes of the place its
    /// tree stands at, and a record the store holds may have been made
    /// for another place. Every tree of the commit is read from the
    /// source, stock git is asked about every place, and each record is
    /// compared with the one the store holds. The call fails with
    /// [`IngestError::LfsAnswersDiffer`], and stores no tree record, if
    /// one differs: such a commit cannot be held beside the one the
    /// record was made for. The cost is in proportion to the trees of
    /// the commit, not to a difference; file content the store holds is
    /// not read again.
    pub fn ingest_commit(&mut self, commit: &Oid) -> Result<IngestStats, IngestError> {
        self.store.record_loss()?;
        let full = self.store.needs_repair();
        self.ingest_one(commit, full)
    }

    /// Makes the commit complete in the store without taking anything the
    /// store holds on trust: every tree of the commit is read from the
    /// source and its record stored again where the store's copy is
    /// missing or damaged, and every file's content is checked against
    /// its checksum and stored again where it is missing or does not
    /// pass. Costs in proportion to the commit, not to a difference.
    ///
    /// This is the repair for a store that lost data below trees it still
    /// holds, and the check that a commit is servable. It fails, and
    /// changes no record, if a stored tree record differs from what this
    /// commit gives (under the `Resolve` policy: other LFS answers,
    /// [`IngestError::LfsAnswersDiffer`]).
    pub fn repair_commit(&mut self, commit: &Oid) -> Result<IngestStats, IngestError> {
        self.store.record_loss()?;
        self.ingest_one(commit, true)
    }

    fn ingest_one(&mut self, commit: &Oid, full: bool) -> Result<IngestStats, IngestError> {
        let started = Instant::now();
        let info = self.pool.first().commit(commit)?;
        let mut stats = IngestStats { commits: 1, ..IngestStats::default() };
        self.ingest_batch(std::slice::from_ref(&info), full, &mut stats)?;
        stats.elapsed = started.elapsed();
        Ok(stats)
    }

    /// Ingests the commits from `to` back along first parents, down to
    /// and not including `from_exclusive` (down to the root commit for
    /// `None`), oldest first.
    ///
    /// Commits are ingested in batches of
    /// [`IngestOptions::commits_per_batch`]. A batch that fails is tried
    /// again one commit at a time, so after an error every commit older
    /// than the one the error is about is complete in the store, and a
    /// second call goes on from there. Under the `Pointer` policy a
    /// commit the store already holds costs one commit object. While the
    /// store needs repair, and always under the `Resolve` policy, the
    /// trees of every batch are walked in full (see
    /// [`Ingester::ingest_commit`]); what the call returns and what the
    /// store holds afterwards do not depend on where batches end.
    pub fn ingest_range(
        &mut self,
        from_exclusive: Option<&Oid>,
        to: &Oid,
    ) -> Result<IngestStats, IngestError> {
        let started = Instant::now();
        self.store.record_loss()?;
        let full = self.store.needs_repair();
        let chain = self.repo.first_parent_range(from_exclusive, to)?;
        let mut stats = IngestStats { commits: chain.len() as u64, ..IngestStats::default() };
        for batch in chain.chunks(self.options.commits_per_batch.max(1)) {
            let present = stats.commits_present;
            match self.ingest_batch(batch, full, &mut stats) {
                Ok(()) => {}
                Err(_) if batch.len() > 1 => {
                    // Find the commit the failure belongs to, and keep
                    // what is older: the same work in batches of one.
                    // What the failed attempt read stays counted; the
                    // commits it found present are counted again below.
                    stats.commits_present = present;
                    for commit in batch {
                        self.ingest_batch(std::slice::from_ref(commit), full, &mut stats)?;
                    }
                }
                Err(error) => return Err(error),
            }
        }
        stats.elapsed = started.elapsed();
        Ok(stats)
    }

    /// How many threads a step over `objects` objects and `bytes` bytes
    /// of content is worth.
    fn threads_for(&self, objects: usize, bytes: u64) -> usize {
        let by_bytes = usize::try_from(bytes / BYTES_PER_THREAD).unwrap_or(usize::MAX);
        (objects / OBJECTS_PER_THREAD).max(by_bytes).clamp(1, self.pool.threads())
    }

    /// Ingests the commits of one batch as a unit (see the module
    /// documentation for the steps) and adds what it did to `stats`.
    /// `full` makes it a repair: nothing the store holds is taken on
    /// trust.
    fn ingest_batch(
        &mut self,
        commits: &[CommitInfo],
        full: bool,
        stats: &mut IngestStats,
    ) -> Result<(), IngestError> {
        // Under `Resolve` a held tree does not end the walk: its record
        // is right for the place it was made for, and this commit may
        // have the tree at another. Step 5 compares every record with
        // the one the store holds. Content the store holds is trusted as
        // under `Pointer`; only a repair checks it.
        let every_tree = full || matches!(self.store.lfs(), LfsPolicy::Resolve { .. });
        let trees = self.new_trees(commits, every_tree, stats)?;
        if trees.is_empty() {
            return Ok(());
        }
        let Sizes { by_oid: sizes, new_blobs } = self.sizes(&trees, full, stats)?;

        let jobs: Vec<Job> =
            new_blobs.iter().map(|(file, size)| Job::Blob { oid: file.oid, size: *size }).collect();
        stats.blobs_read += jobs.len() as u64;
        stats.blob_bytes += jobs.iter().map(Job::size).sum::<u64>();
        let (inserted, stored) = self.store_content(&jobs, |index| {
            new_blobs.get(index).map(|(file, _)| file_location(&trees, file))
        })?;
        stats.blobs_inserted += inserted;
        stats.stored_bytes += stored;
        drop(jobs);

        let store = self.store;
        let pointers = match store.lfs() {
            LfsPolicy::Pointer => Pointers::new(),
            LfsPolicy::Resolve { lfs_dir } => {
                self.resolve_pointers(commits, &trees, &sizes, lfs_dir, full, stats)?
            }
        };
        self.store_records(&trees, &sizes, &pointers, stats)
    }

    /// Step 1: the trees below the commits' root trees that the tree
    /// store does not hold, each read once, a tree before the trees
    /// first met in it. With `every_tree`, every tree below the roots.
    fn new_trees(
        &mut self,
        commits: &[CommitInfo],
        every_tree: bool,
        stats: &mut IngestStats,
    ) -> Result<Vec<NewTree>, IngestError> {
        let held = self.store.trees().snapshot();
        // Held means held and readable: an index entry over a record that
        // fails its checksum is a tree to store again, and the store takes
        // the new copy as the repair. Reading the record costs an index
        // search and, the first time in a process, its checksum.
        let is_held = |oid: &Oid| !every_tree && held.get(oid).is_ok();
        let mut seen: HashSet<Oid> = HashSet::new();
        let mut trees: Vec<NewTree> = Vec::new();
        let mut level: Vec<(Oid, Origin)> = Vec::new();
        for commit in commits {
            // A tree seen earlier in this batch counts as present too, so
            // that the counter does not depend on where batches end.
            if is_held(&commit.tree) || !seen.insert(commit.tree) {
                stats.commits_present += 1;
            } else {
                level.push((commit.tree, Origin::Root(commit.commit)));
            }
        }
        while !level.is_empty() {
            let threads = self.threads_for(level.len(), 0);
            let read = self
                .pool
                .map(threads, &level, |worker, (oid, _)| read_tree(worker, oid))
                .map_err(|(index, error)| error.at(|| location(&trees, &level[index].1, None)))?;
            let first = trees.len();
            trees.extend(level.drain(..).zip(read).map(|((oid, origin), data)| NewTree {
                oid,
                data,
                origin,
            }));
            for (index, tree) in trees.iter().enumerate().skip(first) {
                for entry in tree.data.entries() {
                    if entry.mode == Mode::Tree && seen.insert(entry.oid) && !is_held(&entry.oid) {
                        let name = entry.name_range();
                        level.push((entry.oid, Origin::Child { parent: index, name }));
                    }
                }
            }
        }
        stats.trees_read += trees.len() as u64;
        Ok(trees)
    }

    /// Step 2: the size of every file and symlink blob of the new trees,
    /// and which of the blobs are new to the blob store. In a repair
    /// (`full`), a blob counts as held only if its stored bytes pass
    /// their checksums.
    fn sizes(
        &mut self,
        trees: &[NewTree],
        full: bool,
        stats: &mut IngestStats,
    ) -> Result<Sizes, IngestError> {
        let held = self.store.blobs().snapshot();
        let mut sizes: HashMap<Oid, u64> = HashMap::new();
        let mut new_blobs: Vec<FileRef> = Vec::new();
        for (index, tree) in trees.iter().enumerate() {
            for entry in tree.data.entries() {
                if !matches!(entry.mode.kind(), EntryKind::File | EntryKind::Symlink) {
                    continue;
                }
                if let Entry::Vacant(slot) = sizes.entry(entry.oid) {
                    // The store's index knows the length of what it
                    // holds, and it only holds content that was hashed.
                    let id = ContentId::Blob(entry.oid);
                    match held.info(&id).filter(|_| !full || held.frame(&id).is_ok()) {
                        Some(info) => {
                            slot.insert(info.real_len);
                        }
                        None => {
                            slot.insert(0);
                            let name = entry.name_range();
                            new_blobs.push(FileRef { oid: entry.oid, tree: index, name });
                        }
                    }
                }
            }
        }
        drop(held);
        let threads = self.threads_for(new_blobs.len(), 0);
        let headers = self
            .pool
            .map(threads, &new_blobs, |worker, file| worker.odb.blob_size(&file.oid))
            .map_err(|(index, error)| error.at(|| file_location(trees, &new_blobs[index])))?;
        stats.blob_headers_read += new_blobs.len() as u64;
        for (file, size) in new_blobs.iter().zip(&headers) {
            sizes.insert(file.oid, *size);
        }
        Ok(Sizes { by_oid: sizes, new_blobs: new_blobs.into_iter().zip(headers).collect() })
    }

    /// Steps 3 and 4b: reads, checks, encodes and stores the content of
    /// `jobs` in batches of at most [`IngestOptions::blob_batch_bytes`].
    /// Each batch is encoded on several threads and written, in the order
    /// of `jobs`, by this one. Returns how many were inserted and the
    /// bytes their frames take.
    fn store_content(
        &mut self,
        jobs: &[Job],
        locate: impl Fn(usize) -> Option<Location>,
    ) -> Result<(u64, u64), IngestError> {
        let (mut inserted, mut stored) = (0u64, 0u64);
        let mut start = 0;
        while start < jobs.len() {
            let mut end = start;
            let mut bytes = 0u64;
            while let Some(job) = jobs.get(end)
                && (end == start || bytes + job.size() <= self.options.blob_batch_bytes)
            {
                bytes += job.size();
                end += 1;
            }
            let threads = self.threads_for(end - start, bytes);
            let encoded =
                self.pool.map(threads, &jobs[start..end], encode).map_err(|(index, error)| {
                    match locate(start + index) {
                        Some(location) => error.at(|| location),
                        None => error,
                    }
                })?;
            let mut batch = self.store.blobs().batch()?;
            for blob in &encoded {
                if batch.add_encoded(blob)? {
                    inserted += 1;
                    stored += blob.frame().as_bytes().len() as u64;
                }
            }
            batch.commit()?;
            start = end;
        }
        Ok((inserted, stored))
    }

    /// Step 4: which file entries of the walked trees a plain checkout
    /// with git-lfs shows as LFS content, and that content into the blob
    /// store.
    ///
    /// An entry is resolved when both hold, as for git-lfs's smudge
    /// filter: the commit's attributes give its path `filter=lfs` (stock
    /// `git check-attr` says), and git-lfs decodes its blob as a pointer
    /// ([`LfsPointer::recognize`]). The same blob at a path without the
    /// attribute stays the blob it is.
    ///
    /// Git is asked about every regular file of the walked trees that
    /// is long enough to be a pointer, at every place its tree stands at
    /// in the batch ([`places`]): one process per commit that brings a
    /// place, and none for a batch without such files. Which paths have attributes is never
    /// judged here. The blobs are read back from the blob store, which
    /// holds every one of them by now: the new ones since step 3, the
    /// others by the closure rule.
    ///
    /// A tree record holds one answer per entry. Fails with
    /// [`IngestError::LfsAnswersDiffer`] if a pointer is filtered at one
    /// place of its tree and not at another, and, before any LFS object
    /// is stored, if a pointer has extensions or names an object that is
    /// not in `lfs_dir` with the size the pointer states.
    fn resolve_pointers(
        &mut self,
        commits: &[CommitInfo],
        trees: &[NewTree],
        sizes: &HashMap<Oid, u64>,
        lfs_dir: &std::path::Path,
        full: bool,
        stats: &mut IngestStats,
    ) -> Result<Pointers, IngestError> {
        let places = places(trees, commits, sizes, MAX_PLACES)?;

        // The entries to ask git about, by commit, each with its place.
        let mut group_of: HashMap<Oid, usize> = HashMap::new();
        let mut asked: Vec<(Oid, Vec<(usize, FileRef)>)> = Vec::new();
        for (at, place) in places.iter().enumerate() {
            for entry in trees[place.tree].data.entries() {
                if entry.mode.kind() != EntryKind::File
                    || !sizes.get(&entry.oid).is_some_and(|&size| LfsPointer::possible_at_len(size))
                {
                    continue;
                }
                let file = FileRef { oid: entry.oid, tree: place.tree, name: entry.name_range() };
                let group = *group_of.entry(place.commit).or_insert_with(|| {
                    asked.push((place.commit, Vec::new()));
                    asked.len() - 1
                });
                asked[group].1.push((at, file));
            }
        }
        // What git says, per entry: the entries it filters somewhere, in
        // the order they were met, and where it says what.
        let mut verdicts: HashMap<(usize, usize), Verdict> = HashMap::new();
        let mut filtered: Vec<FileRef> = Vec::new();
        for (commit, files) in asked {
            let paths: Vec<Vec<u8>> = files
                .iter()
                .map(|(at, file)| {
                    let name = trees[file.tree].data.name(file.name.clone());
                    place_location(trees, &places, *at, Some(name)).path
                })
                .collect();
            stats.lfs_attribute_queries += paths.len() as u64;
            let answers = self.repo.stock_git().lfs_filtered(&commit, &paths)?;
            for ((at, file), lfs) in files.into_iter().zip(answers) {
                let verdict = verdicts.entry((file.tree, file.name.start)).or_default();
                if !lfs {
                    verdict.plain_at.get_or_insert(at);
                } else if verdict.filtered_at.is_none() {
                    verdict.filtered_at = Some(at);
                    filtered.push(file);
                }
            }
        }

        // What git-lfs makes of each distinct blob at a filtered path: it
        // reads the first 1,024 bytes and decodes those.
        let mut seen: HashSet<Oid> = HashSet::new();
        let probes: Vec<Oid> =
            filtered.iter().map(|file| file.oid).filter(|oid| seen.insert(*oid)).collect();
        let held = self.store.blobs().snapshot().into_arc();
        let threads = self.threads_for(probes.len(), 0);
        let decoded = self
            .pool
            .map(threads, &probes, |worker, oid| {
                worker.buf.resize(LFS_POINTER_SIZE_CUTOFF, 0);
                let read = held.read_range(&ContentId::Blob(*oid), 0, &mut worker.buf)?;
                Ok(LfsPointer::recognize(&worker.buf[..read]))
            })
            .map_err(|(_, error): (usize, StoreError)| error)?;
        stats.lfs_probes += probes.len() as u64;
        let decoded: HashMap<Oid, Result<Option<LfsPointer>, LfsPointerError>> =
            probes.into_iter().zip(decoded).collect();

        let mut pointers = Pointers::new();
        let mut unresolved = LfsUnresolved::default();
        let mut jobs: Vec<Job> = Vec::new();
        // Checked once per object and stated size: two pointers that name
        // one object with different sizes cannot both be right.
        let mut objects: HashSet<(Sha256, u64)> = HashSet::new();
        let mut pointer_blobs: HashSet<Oid> = HashSet::new();
        // In a repair an object counts as held only if it reads.
        let held_len = |sha256: &Sha256| {
            let id = ContentId::Lfs(*sha256);
            held.info(&id).filter(|_| !full || held.frame(&id).is_ok()).map(|info| info.real_len)
        };
        for file in &filtered {
            let found = match decoded.get(&file.oid) {
                // What git-lfs passes through is the blob it is, at a
                // filtered place as at any other.
                Some(Ok(None)) | None => continue,
                Some(found) => found,
            };
            let verdict = verdicts.get(&(file.tree, file.name.start)).copied().unwrap_or_default();
            let name = trees[file.tree].data.name(file.name.clone());
            let filtered_at = verdict.filtered_at.unwrap_or_default();
            if let Some(plain_at) = verdict.plain_at {
                // A checkout writes the object at one place and the
                // pointer text at the other, and the tree has one record.
                return Err(IngestError::LfsAnswersDiffer {
                    tree: trees[file.tree].oid,
                    location: Box::new(place_location(
                        trees,
                        &places,
                        plain_at.max(filtered_at),
                        None,
                    )),
                });
            }
            let location = || place_location(trees, &places, filtered_at, Some(name));
            let pointer = match found {
                Ok(Some(pointer)) => *pointer,
                Ok(None) => continue,
                Err(error) => {
                    unresolved.unsupported.push(UnsupportedPointer {
                        blob: file.oid,
                        error: *error,
                        location: location(),
                    });
                    continue;
                }
            };
            pointer_blobs.insert(file.oid);
            let key = (file.tree, file.name.start);
            if pointer.size == 0 {
                // An empty file, whatever object the pointer names.
                pointers.insert(key, LfsPointer { sha256: SHA256_OF_EMPTY, size: 0 });
                if objects.insert((SHA256_OF_EMPTY, 0)) && held_len(&SHA256_OF_EMPTY) != Some(0) {
                    jobs.push(Job::EmptyLfs);
                }
                continue;
            }
            pointers.insert(key, pointer);
            if !objects.insert((pointer.sha256, pointer.size)) {
                continue;
            }
            let path = lfs_object_path(lfs_dir, &pointer.sha256);
            // An object counts only with exactly the size its pointer
            // states, in the store as on disk: git-lfs treats a local
            // file of another length as absent.
            let on_disk = || match std::fs::metadata(&path) {
                Ok(found) if found.is_file() => Ok(Some(found.len())),
                Ok(_) => Ok(None),
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(None),
                Err(source) => Err(source),
            };
            let state = match held_len(&pointer.sha256) {
                Some(len) if len == pointer.size => continue,
                Some(len) => LfsObjectState::WrongSize { found: len },
                None => match on_disk() {
                    Ok(Some(len)) if len == pointer.size => {
                        jobs.push(Job::Lfs { sha256: pointer.sha256, size: pointer.size, path });
                        continue;
                    }
                    Ok(Some(len)) => LfsObjectState::WrongSize { found: len },
                    Ok(None) => LfsObjectState::Absent,
                    Err(source) => {
                        return Err(IngestError::LfsObjectUnreadable {
                            sha256: pointer.sha256,
                            path,
                            source,
                        });
                    }
                },
            };
            unresolved.missing.push(MissingLfsObject {
                sha256: pointer.sha256,
                size: pointer.size,
                path,
                state,
                pointer: file.oid,
                location: location(),
            });
        }
        drop(held);
        stats.lfs_pointers += pointer_blobs.len() as u64;
        if !unresolved.missing.is_empty() || !unresolved.unsupported.is_empty() {
            return Err(IngestError::LfsUnresolved(Box::new(unresolved)));
        }

        stats.lfs_objects_read += jobs.len() as u64;
        stats.lfs_bytes += jobs.iter().map(Job::size).sum::<u64>();
        // The errors of an LFS job name the object's file, not a path in
        // the commit.
        let (inserted, stored) = self.store_content(&jobs, |_| None)?;
        stats.lfs_objects_inserted += inserted;
        stats.stored_bytes += stored;
        Ok(pointers)
    }

    /// Step 5: one record per new tree, all inserted as one run.
    fn store_records(
        &mut self,
        trees: &[NewTree],
        sizes: &HashMap<Oid, u64>,
        pointers: &Pointers,
        stats: &mut IngestStats,
    ) -> Result<(), IngestError> {
        let mut batch = self.store.trees().batch()?;
        let mut builder = RecordBuilder::new();
        for (index, tree) in trees.iter().enumerate() {
            let unsupported = |reason| IngestError::UnsupportedTree {
                tree: tree.oid,
                reason,
                location: Some(Box::new(location(trees, &tree.origin, None))),
            };
            for entry in tree.data.entries() {
                let file_size = || {
                    sizes.get(&entry.oid).copied().ok_or(IngestError::ObjectMissing {
                        kind: ObjectKind::Blob,
                        oid: entry.oid,
                        location: Some(Box::new(location(trees, &tree.origin, Some(entry.name)))),
                    })
                };
                let (size, lfs) = match entry.mode.kind() {
                    EntryKind::Tree | EntryKind::Gitlink => (0, None),
                    EntryKind::Symlink => (file_size()?, None),
                    EntryKind::File => match pointers.get(&(index, entry.name_offset)) {
                        Some(pointer) => (pointer.size, Some(pointer.sha256)),
                        None => (file_size()?, None),
                    },
                };
                let view = TreeEntryRef::new(entry.name, entry.mode, entry.oid, size, lfs)
                    .map_err(|error| {
                        unsupported(UnsupportedTree::Entry { name: entry.name.to_vec(), error })
                    })?;
                builder
                    .push_with_raw_mode(&view, entry.raw_mode)
                    .map_err(|error| unsupported(UnsupportedTree::Record(error)))?;
            }
            let record = builder
                .finish(&tree.oid)
                .map_err(|error| unsupported(UnsupportedTree::Record(error)))?;
            match batch.add(record) {
                Ok(true) => {
                    stats.trees_inserted += 1;
                    stats.tree_record_bytes += record.len() as u64;
                }
                Ok(false) => {}
                // The tree object hashed to its id when it was read, so a
                // record that does not is one that cannot reproduce the
                // object's bytes: the object is not canonically encoded.
                Err(StoreError::HashMismatch { .. }) => {
                    return Err(unsupported(UnsupportedTree::Encoding));
                }
                Err(StoreError::InvalidRecord(error)) => {
                    return Err(unsupported(UnsupportedTree::Record(error)));
                }
                Err(StoreError::Conflict { .. }) => {
                    return Err(self.answers_differ(trees, tree));
                }
                Err(other) => return Err(other.into()),
            }
        }
        batch.commit().map_err(|error| match error {
            // Another writer published a different record for one of the
            // trees while this batch was being filled.
            StoreError::Conflict { tree } => match trees.iter().find(|new| new.oid == tree) {
                Some(new) => self.answers_differ(trees, new),
                None => StoreError::Conflict { tree }.into(),
            },
            other => other.into(),
        })?;
        Ok(())
    }

    /// The error for a tree whose stored record is not the one this
    /// ingest derived. Names, modes and ids are the tree's own, so what
    /// differs is a size or an LFS answer.
    fn answers_differ(&self, trees: &[NewTree], tree: &NewTree) -> IngestError {
        IngestError::LfsAnswersDiffer {
            tree: tree.oid,
            location: Box::new(location(trees, &tree.origin, None)),
        }
    }
}

/// The file entries the `Resolve` policy shows as LFS content, by the
/// index of their tree in the list of new trees and the offset of their
/// name in that tree's bytes, with what they are shown as.
type Pointers = HashMap<(usize, usize), LfsPointer>;

impl Worker {
    /// Reads the commit `oid` with this worker's handle and buffer.
    fn commit(&mut self, oid: &Oid) -> Result<CommitInfo, IngestError> {
        self.odb.commit(oid, &mut self.buf)
    }
}

#[cfg(test)]
mod tests {
    use std::path::Path;

    use hr_store::content_id_of;

    use super::*;

    /// A loose object file made by hand: `raw` (the object header and the
    /// content) as a zlib stream of one stored block.
    fn loose_file(raw: &[u8]) -> Vec<u8> {
        let len = u16::try_from(raw.len()).unwrap();
        let mut out = vec![0x78, 0x01, 0x01];
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(raw);
        let (mut a, mut b) = (1u32, 0u32);
        for &byte in raw {
            a = (a + u32::from(byte)) % 65_521;
            b = (b + a) % 65_521;
        }
        out.extend_from_slice(&((b << 16) | a).to_be_bytes());
        out
    }

    fn put(repo: &Path, oid: &Oid, raw: &[u8]) {
        let hex = oid.to_string();
        let dir = repo.join("objects").join(&hex[..2]);
        std::fs::create_dir_all(&dir).unwrap();
        std::fs::write(dir.join(&hex[2..]), loose_file(raw)).unwrap();
    }

    /// The guards between what an object header says and what the object
    /// is. Through the public API they cannot be reached with a damaged
    /// repository, because gix refuses such objects first; they are here
    /// so that a record never states a size on the library's word alone.
    #[test]
    fn a_job_must_match_the_object_it_names() {
        /// Removes the directory when the test ends, also when it fails.
        struct Scratch(std::path::PathBuf);
        impl Drop for Scratch {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir_all(&self.0);
            }
        }
        let scratch =
            Scratch(std::env::temp_dir().join(format!("hr-ingest-unit-{}", std::process::id())));
        let root = &scratch.0;
        let _ = std::fs::remove_dir_all(root);
        // The least a bare repository is: HEAD, objects, refs.
        std::fs::create_dir_all(root.join("refs")).unwrap();
        std::fs::write(root.join("HEAD"), "ref: refs/heads/main\n").unwrap();
        let content = b"twelve bytes";
        let ContentId::Blob(blob) = content_id_of(&ContentId::Blob(Oid::ZERO), content) else {
            unreachable!()
        };
        put(root, &blob, &[&b"blob 12\0"[..], content].concat());
        let empty_tree: Oid = "4b825dc642cb6eb9a060e54bf8d69288fbee4904".parse().unwrap();
        put(root, &empty_tree, b"tree 0\0");

        let repo = SourceRepo::open(root).unwrap();
        let mut worker = Worker { odb: repo.odb(), buf: Vec::new(), encoder: BlobEncoder::new() };
        assert_eq!(worker.odb.blob_size(&blob).unwrap(), 12);
        let encoded = encode(&mut worker, &Job::Blob { oid: blob, size: 12 }).unwrap();
        assert_eq!((encoded.id(), encoded.real_len()), (ContentId::Blob(blob), 12));

        // A size that is not the content's length is refused.
        match encode(&mut worker, &Job::Blob { oid: blob, size: 11 }) {
            Err(IngestError::ObjectSizeMismatch { oid, header: 11, actual: 12, .. }) => {
                assert_eq!(oid, blob);
            }
            other => panic!("expected a size mismatch, got {other:?}"),
        }
        // A tree is not sized as a blob, and not read as one.
        for result in [
            worker.odb.blob_size(&empty_tree).map(|_| ()),
            encode(&mut worker, &Job::Blob { oid: empty_tree, size: 0 }).map(|_| ()),
        ] {
            match result {
                Err(IngestError::ObjectKindMismatch { oid, expected, found, .. }) => {
                    assert_eq!(
                        (oid, expected, found),
                        (empty_tree, ObjectKind::Blob, ObjectKind::Tree)
                    );
                }
                other => panic!("expected a kind mismatch, got {other:?}"),
            }
        }
        assert_eq!(read_tree(&mut worker, &empty_tree).unwrap().entries().count(), 0);
    }

    fn oid(n: u8) -> Oid {
        Oid::from_bytes([n; 20])
    }

    /// A tree of the list, made by hand: its id is not the hash of its
    /// bytes, which the functions under test do not look at.
    fn tree(id: u8, entries: &[(&str, &str, u8)]) -> NewTree {
        let mut data = Vec::new();
        for (mode, name, target) in entries {
            data.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            data.extend_from_slice(oid(*target).as_bytes());
        }
        NewTree {
            oid: oid(id),
            data: TreeBytes::parse(&data).unwrap(),
            origin: Origin::Root(oid(200)),
        }
    }

    /// Ten entries that name the tree `target`.
    fn ten(target: u8) -> Vec<(&'static str, &'static str, u8)> {
        ["d0", "d1", "d2", "d3", "d4", "d5", "d6", "d7", "d8", "d9"]
            .into_iter()
            .map(|name| ("40000", name, target))
            .collect()
    }

    /// One tree object at a hundred paths: a root of ten entries that
    /// name one directory of ten entries that name one leaf. The leaf
    /// holds one file, the blob 100.
    fn hundred_paths() -> (Vec<NewTree>, Vec<CommitInfo>) {
        let trees = vec![tree(3, &ten(2)), tree(2, &ten(1)), tree(1, &[("100644", "f", 100)])];
        (trees, vec![CommitInfo { commit: oid(200), tree: oid(3), first_parent: None }])
    }

    /// Places are for asking git about files that could be pointers. A
    /// tree with no such file in it or below it has none, however many
    /// paths lead to it; with one, every path is a place, up to the
    /// limit and not beyond.
    #[test]
    fn places_are_listed_only_where_git_is_asked_and_only_up_to_the_limit() {
        let (trees, commits) = hundred_paths();
        let short = HashMap::from([(oid(100), 2)]);
        assert_eq!(places(&trees, &commits, &short, MAX_PLACES).unwrap().len(), 0);

        // The same commit with a file of pointer length: the root, ten
        // directories and a hundred leaves.
        let long = HashMap::from([(oid(100), 200)]);
        let all = places(&trees, &commits, &long, MAX_PLACES).unwrap();
        assert_eq!(all.len(), 1 + 10 + 100);
        let last = all.len() - 1;
        assert_eq!(place_location(&trees, &all, last, Some(b"f")).path, b"d9/d9/f");
        assert_eq!(places(&trees, &commits, &long, 111).unwrap().len(), 111);
        match places(&trees, &commits, &long, 110) {
            Err(IngestError::TooManyPlaces { commit, limit: 110 }) => assert_eq!(commit, oid(200)),
            other => panic!("expected the limit, got {other:?}"),
        }
    }

    /// Whether git is asked below a tree does not depend on the order
    /// of the list: here the tree with the file comes before a tree
    /// that names it, as it does when one tree is met at two depths.
    #[test]
    fn a_tree_is_asked_about_when_a_tree_below_it_is() {
        let trees = vec![
            tree(3, &[("40000", "x", 1), ("40000", "y", 2), ("40000", "z", 4)]),
            tree(1, &[("100644", "f", 100)]),
            tree(2, &[("40000", "sub", 1)]),
            tree(4, &[("100644", "g", 101), ("40000", "held", 9)]),
        ];
        let index_of: HashMap<Oid, usize> =
            trees.iter().enumerate().map(|(index, tree)| (tree.oid, index)).collect();
        let sizes = |f: u64| HashMap::from([(oid(100), f), (oid(101), 113)]);
        assert_eq!(asked_below(&trees, &index_of, &sizes(114)), [true, true, true, false]);
        assert_eq!(asked_below(&trees, &index_of, &sizes(113)), [false; 4]);

        // The places: the root, `x`, `y` and `y/sub`; not `z`.
        let commits = [CommitInfo { commit: oid(200), tree: oid(3), first_parent: None }];
        let all = places(&trees, &commits, &sizes(114), MAX_PLACES).unwrap();
        let paths: Vec<Vec<u8>> =
            (0..all.len()).map(|at| place_location(&trees, &all, at, None).path).collect();
        assert_eq!(paths, [&b""[..], b"x", b"y", b"y/sub"]);
    }
}
