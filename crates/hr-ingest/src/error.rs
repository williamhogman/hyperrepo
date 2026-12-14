//! Typed errors of ingest.
//!
//! Every error names the object it is about and, where ingest knows it,
//! one place in the commit that refers to the object, so that whoever
//! reads the message can look at the same path with stock git.

use std::fmt;
use std::io;
use std::path::PathBuf;

use hr_core::{EntryError, LfsPointerError, Oid, Sha256, TreeParseError};
use hr_store::{RecordError, StoreError};

/// The error of a library ingest depends on, kept as the cause.
pub type SourceError = Box<dyn std::error::Error + Send + Sync + 'static>;

/// The kinds of object a git object database holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ObjectKind {
    /// A commit.
    Commit,
    /// A tree.
    Tree,
    /// A blob.
    Blob,
    /// An annotated tag.
    Tag,
}

impl fmt::Display for ObjectKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            ObjectKind::Commit => "commit",
            ObjectKind::Tree => "tree",
            ObjectKind::Blob => "blob",
            ObjectKind::Tag => "tag",
        })
    }
}

/// One place that refers to an object: a path below the root tree of a
/// commit. An object can be referred to from many places; an error names
/// the first one ingest came across.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Location {
    /// The commit whose tree was being walked.
    pub commit: Oid,
    /// The path below the root tree, as git stores it: bytes, with `/`
    /// between components. Empty for the root tree itself.
    pub path: Vec<u8>,
}

impl fmt::Display for Location {
    /// `<commit>:<path>`, the form `git cat-file -p` and `git show` take.
    /// Bytes that are not UTF-8 are shown as the replacement character.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{}:{}", self.commit, String::from_utf8_lossy(&self.path))
    }
}

/// Writes ` (at <location>)` if there is a location.
struct At<'a>(&'a Option<Box<Location>>);

impl fmt::Display for At<'_> {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self.0 {
            Some(location) => write!(f, " (at {location})"),
            None => Ok(()),
        }
    }
}

/// Why a well-formed git tree cannot be turned into a tree record.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum UnsupportedTree {
    /// An entry breaks a rule every tree entry must keep
    /// (`hr_core::EntryError`): a name that is empty, has a `/` in it,
    /// is `.` or `..`, or is `.git` in any case; a symbolic link named
    /// `.gitmodules`. Stock git lists such a tree (`git ls-tree`)
    /// and refuses to check it out (`git read-tree`: "invalid path").
    #[error("entry {name:?} is not a valid tree entry: {error}", name = String::from_utf8_lossy(name))]
    Entry {
        /// The entry's name.
        name: Vec<u8>,
        /// The rule that was broken.
        error: EntryError,
    },
    /// The entries cannot be encoded as one record: out of git's order, a
    /// name used twice, or a name longer than a record can hold.
    #[error("{0}")]
    Record(RecordError),
    /// The tree object is not written the way git writes it (a mode with
    /// leading zeros, for example), so a record cannot reproduce its
    /// bytes and its id.
    #[error("the tree object is not in git's canonical encoding")]
    Encoding,
}

/// What is wrong with an LFS object that a pointer names.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LfsObjectState {
    /// The LFS object directory has no file for it.
    Absent,
    /// The file is there with another length than the pointer states.
    WrongSize {
        /// Length of the file found.
        found: u64,
    },
}

/// An LFS object that the `Resolve` policy needs and cannot use.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MissingLfsObject {
    /// The SHA-256 the pointer names.
    pub sha256: Sha256,
    /// The size the pointer states.
    pub size: u64,
    /// Where the file was looked for.
    pub path: PathBuf,
    /// What was found there.
    pub state: LfsObjectState,
    /// The pointer blob.
    pub pointer: Oid,
    /// One place in the commit where the pointer is.
    pub location: Location,
}

/// A blob at a path git-lfs filters that git-lfs would treat as a
/// pointer and that the `Resolve` policy does not resolve: a pointer with
/// extension lines and a size other than 0, which a checkout turns into
/// content by running the extension programs of its own configuration.
/// (With size 0 git-lfs writes an empty file and runs nothing, and so
/// the pointer is resolved.)
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct UnsupportedPointer {
    /// The blob.
    pub blob: Oid,
    /// Why it is not resolved.
    pub error: LfsPointerError,
    /// The path of the file in the commit.
    pub location: Location,
}

/// Everything the `Resolve` policy could not resolve in one ingest.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct LfsUnresolved {
    /// LFS objects that are absent or have the wrong length, in the order
    /// their pointers were found.
    pub missing: Vec<MissingLfsObject>,
    /// Pointers of a kind that is not resolved.
    pub unsupported: Vec<UnsupportedPointer>,
}

impl fmt::Display for LfsUnresolved {
    /// Lists every object and pointer, one per line: the list is what the
    /// reader acts on.
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "{} LFS object(s) are missing and {} LFS pointer(s) are of a kind \
             that cannot be resolved",
            self.missing.len(),
            self.unsupported.len()
        )?;
        for object in &self.missing {
            write!(f, "\n  missing {} ({} bytes)", object.sha256, object.size)?;
            match object.state {
                LfsObjectState::Absent => write!(f, ": no file {}", object.path.display())?,
                LfsObjectState::WrongSize { found } => {
                    write!(f, ": {} has {found} bytes", object.path.display())?;
                }
            }
            write!(f, ", named by pointer {} at {}", object.pointer, object.location)?;
        }
        for pointer in &self.unsupported {
            write!(f, "\n  pointer {} at {}: {}", pointer.blob, pointer.location, pointer.error)?;
        }
        Ok(())
    }
}

/// What an open of the stores found damaged: the reasons the closure rule
/// (a tree record implies everything below it) can no longer be assumed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct StoreDamage {
    /// Run files of the tree store that failed their checks and were set
    /// aside, with the reason. Their records are gone.
    pub tree_files: Vec<(PathBuf, &'static str)>,
    /// Segment and index files of the blob store that failed their checks
    /// and were set aside, with the reason. A segment's blobs are gone.
    pub blob_files: Vec<(PathBuf, &'static str)>,
    /// Trees whose every stored record fails its checksum.
    pub unreadable_trees: Vec<Oid>,
}

impl StoreDamage {
    /// True when the open found nothing damaged.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.tree_files.is_empty() && self.blob_files.is_empty() && self.unreadable_trees.is_empty()
    }
}

/// An error of ingest.
///
/// A location is boxed to keep the error small: it is returned through
/// every call of the read path.
#[derive(Debug, thiserror::Error)]
pub enum IngestError {
    /// The path is not a git repository that can be opened.
    #[error("cannot open the git repository {path}: {source}", path = path.display())]
    OpenRepository {
        /// The path given.
        path: PathBuf,
        /// What the git library said.
        source: SourceError,
    },
    /// The repository does not use SHA-1 object ids, by stock git's own
    /// word (`git rev-parse --show-object-format`). Tree records and blob
    /// ids are SHA-1 throughout hyperrepo.
    #[error("{path} uses the {format} object format; only sha1 is supported", path = path.display())]
    UnsupportedObjectFormat {
        /// The repository.
        path: PathBuf,
        /// The object format it uses.
        format: String,
    },
    /// The object database does not hold an object that a commit or a
    /// tree refers to.
    #[error("{kind} {oid}{at} is not in the source repository", at = At(location))]
    ObjectMissing {
        /// The kind the referrer expects.
        kind: ObjectKind,
        /// The object id.
        oid: Oid,
        /// One place that refers to it, if known.
        location: Option<Box<Location>>,
    },
    /// The object is there and cannot be decoded: a truncated or damaged
    /// loose object or pack.
    #[error("{kind} {oid}{at} cannot be read from the source repository: {source}", at = At(location))]
    ObjectUnreadable {
        /// The kind the referrer expects.
        kind: ObjectKind,
        /// The object id.
        oid: Oid,
        /// One place that refers to it, if known.
        location: Option<Box<Location>>,
        /// What the git library said.
        source: SourceError,
    },
    /// The object decodes to content that does not hash to its id.
    #[error("{kind} {oid}{at} is corrupt in the source repository: its content hashes to {actual}", at = At(location))]
    ObjectCorrupt {
        /// The kind of the object.
        kind: ObjectKind,
        /// The id it is stored under.
        oid: Oid,
        /// What its content hashes to.
        actual: Oid,
        /// One place that refers to it, if known.
        location: Option<Box<Location>>,
    },
    /// The object is of another kind than its referrer says: a tree entry
    /// with a file mode that names a tree, for example.
    #[error("{oid}{at} is a {found}, not a {expected}", at = At(location))]
    ObjectKindMismatch {
        /// The object id.
        oid: Oid,
        /// The kind the referrer expects.
        expected: ObjectKind,
        /// The kind the object database holds.
        found: ObjectKind,
        /// One place that refers to it, if known.
        location: Option<Box<Location>>,
    },
    /// The size in a blob's header is not the length of its content.
    #[error("blob {oid}{at} has {actual} bytes of content but its header says {header}", at = At(location))]
    ObjectSizeMismatch {
        /// The blob.
        oid: Oid,
        /// The size the object header states.
        header: u64,
        /// The length of the content.
        actual: u64,
        /// One place that refers to it, if known.
        location: Option<Box<Location>>,
    },
    /// The bytes of a tree object are not a sequence of tree entries.
    #[error("tree {tree}{at} is malformed at byte {offset}: {error}", at = At(location))]
    MalformedTree {
        /// The tree.
        tree: Oid,
        /// Offset of the entry that could not be read.
        offset: usize,
        /// What is wrong with it.
        error: TreeParseError,
        /// One place the tree is at, if known.
        location: Option<Box<Location>>,
    },
    /// The tree is one stock git reads and hyperrepo cannot store.
    #[error("tree {tree}{at} cannot be stored: {reason}", at = At(location))]
    UnsupportedTree {
        /// The tree.
        tree: Oid,
        /// Why not.
        reason: UnsupportedTree,
        /// One place the tree is at, if known.
        location: Option<Box<Location>>,
    },
    /// The start of a range is not on the first-parent chain of its end.
    #[error("commit {from} is not a first-parent ancestor of {to}")]
    NotFirstParentAncestor {
        /// The exclusive start of the range.
        from: Oid,
        /// The end of the range.
        to: Oid,
    },
    /// The `Resolve` policy could not resolve every LFS pointer. Nothing
    /// of the commit's trees was stored.
    #[error("{0}")]
    LfsUnresolved(Box<LfsUnresolved>),
    /// One tree needs two records. A record is keyed by the tree alone
    /// and holds, beside what the git tree says, the size and the LFS
    /// answer of every file. Under the `Resolve` policy those answers
    /// follow the attributes of the place the tree stands at, so the
    /// same tree can need two records: it stands at two paths with other
    /// attributes, or a `.gitattributes` file above it changed. The
    /// error is returned when the store already holds a record for the
    /// tree that differs from the one this ingest derived (under
    /// `Resolve` every ingest derives the record of every tree of its
    /// commits again and compares), and when two places of one batch
    /// give the tree different answers. Such a commit cannot be stored
    /// beside the one the record was made for; no tree record of it is.
    #[error(
        "tree {tree} (at {location}) needs other sizes or LFS answers there than the record \
         the store holds for it, or than another place of the same ingest gives it"
    )]
    LfsAnswersDiffer {
        /// The tree.
        tree: Oid,
        /// One place of the tree in a commit being ingested, with the
        /// answers that differ from the others.
        location: Box<Location>,
    },
    /// Under the `Resolve` policy: the commits of one batch have more
    /// directories than ingest lists to ask git about their files. Git
    /// stores a tree once however many paths lead to it, so a commit of
    /// a few objects can have more paths than can ever be asked about.
    /// No tree record of the batch is stored.
    #[error(
        "more than {limit} directories with files that could be LFS pointers, at commit \
         {commit}: their attributes cannot all be asked for"
    )]
    TooManyPlaces {
        /// The commit at which the limit was passed.
        commit: Oid,
        /// The limit.
        limit: usize,
    },
    /// An LFS object file could not be read.
    #[error("cannot read LFS object {sha256} from {path}: {source}", path = path.display())]
    LfsObjectUnreadable {
        /// The SHA-256 the pointer names.
        sha256: Sha256,
        /// The file.
        path: PathBuf,
        /// The system's error.
        source: io::Error,
    },
    /// An LFS object file does not hold the content its name promises.
    #[error("LFS object file {path} is corrupt: its content hashes to {actual}, not to {sha256}", path = path.display())]
    LfsObjectCorrupt {
        /// The SHA-256 the pointer names.
        sha256: Sha256,
        /// The file.
        path: PathBuf,
        /// What the content hashes to.
        actual: Sha256,
    },
    /// The store was filled under another LFS policy. A tree record is
    /// keyed by tree id alone, so one store cannot hold both forms.
    #[error(
        "{path} was ingested with the LFS policy {stored:?} and cannot take {requested:?}; \
         use another store directory or rebuild this one",
        path = path.display()
    )]
    PolicyMismatch {
        /// The store directory.
        path: PathBuf,
        /// The policy the store records.
        stored: &'static str,
        /// The policy asked for.
        requested: &'static str,
    },
    /// The store directory is not one ingest can vouch for: its marker
    /// file is unreadable, or it holds data and no marker.
    #[error("{path} is not a store this ingest can use: {reason}", path = path.display())]
    StoreMarker {
        /// The marker file.
        path: PathBuf,
        /// What is wrong.
        reason: &'static str,
    },
    /// Stock git, asked for attributes, could not be started, failed,
    /// did not answer in time or answered something that cannot be read.
    #[error("{what} failed: {detail}")]
    StockGit {
        /// The git command.
        what: &'static str,
        /// What went wrong, with what git printed.
        detail: String,
    },
    /// A file system call outside the stores failed.
    #[error("cannot {op} {path}: {source}", path = path.display())]
    Io {
        /// What was being done.
        op: &'static str,
        /// The file or directory it was done to.
        path: PathBuf,
        /// The system's error.
        source: io::Error,
    },
    /// The tree store or the blob store failed.
    #[error(transparent)]
    Store(#[from] StoreError),
}

impl IngestError {
    /// Adds the place that refers to the object, for the errors that are
    /// about one object and do not know it yet.
    #[must_use]
    pub(crate) fn at(mut self, place: impl FnOnce() -> Location) -> IngestError {
        match &mut self {
            IngestError::ObjectMissing { location, .. }
            | IngestError::ObjectUnreadable { location, .. }
            | IngestError::ObjectCorrupt { location, .. }
            | IngestError::ObjectKindMismatch { location, .. }
            | IngestError::ObjectSizeMismatch { location, .. }
            | IngestError::MalformedTree { location, .. }
            | IngestError::UnsupportedTree { location, .. }
                if location.is_none() =>
            {
                *location = Some(Box::new(place()));
            }
            _ => {}
        }
        self
    }
}
