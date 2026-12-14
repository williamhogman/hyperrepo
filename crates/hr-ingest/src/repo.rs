//! The source: a git repository opened read-only through gix.
//!
//! Ingest reads the object database in process (the store-formats spike
//! measured it at 1.8 times `git cat-file --batch` on one core and found
//! a per-commit `git rev-list` subprocess a thousand times slower than a
//! walk of the new trees). Nothing here writes to the repository or
//! takes a lock in it: gix opens pack indexes, packs and loose objects
//! for reading only. Attributes are stock git's to judge
//! ([`crate::git`]).

use std::path::{Path, PathBuf};

use gix::objs::commit::ref_iter::Token;
use gix::prelude::*;
use hr_core::Oid;

use crate::error::{IngestError, ObjectKind, SourceError};
use crate::git::StockGit;

/// The id of the tree with no entries. Git knows this object without any
/// object file for it (`empty_tree` in git's `object-file.c`): a commit of
/// nothing and an empty directory entry both name it, and `git ls-tree`,
/// `git fsck` and a checkout read them in a repository that never stored
/// the object.
const EMPTY_TREE: Oid = Oid::from_bytes([
    0x4b, 0x82, 0x5d, 0xc6, 0x42, 0xcb, 0x6e, 0xb9, 0xa0, 0x60, 0xe5, 0x4b, 0xf8, 0xd6, 0x92, 0x88,
    0xfb, 0xee, 0x49, 0x04,
]);

/// A commit as far as ingest needs it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CommitInfo {
    /// The commit.
    pub commit: Oid,
    /// Its root tree.
    pub tree: Oid,
    /// Its first parent, or `None` for a root commit.
    pub first_parent: Option<Oid>,
}

/// A git repository, bare or not, opened for reading.
pub struct SourceRepo {
    repo: gix::Repository,
    path: PathBuf,
    git: StockGit,
}

impl std::fmt::Debug for SourceRepo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SourceRepo").field("path", &self.path).finish_non_exhaustive()
    }
}

fn kind_of(kind: gix::objs::Kind) -> ObjectKind {
    match kind {
        gix::objs::Kind::Commit => ObjectKind::Commit,
        gix::objs::Kind::Tree => ObjectKind::Tree,
        gix::objs::Kind::Blob => ObjectKind::Blob,
        gix::objs::Kind::Tag => ObjectKind::Tag,
    }
}

fn gix_kind(kind: ObjectKind) -> gix::objs::Kind {
    match kind {
        ObjectKind::Commit => gix::objs::Kind::Commit,
        ObjectKind::Tree => gix::objs::Kind::Tree,
        ObjectKind::Blob => gix::objs::Kind::Blob,
        ObjectKind::Tag => gix::objs::Kind::Tag,
    }
}

fn to_gix(oid: &Oid) -> gix::ObjectId {
    gix::ObjectId::from(*oid.as_bytes())
}

/// The id as hyperrepo holds it, or `None` for an id that is not SHA-1.
/// The git library's id type is open to other hashes, so the conversion
/// can fail by its type. This crate builds the library for SHA-1 alone
/// (see `Cargo.toml`), and a repository of another object format is
/// refused when it is opened.
fn from_gix(id: &gix::oid) -> Option<Oid> {
    Oid::from_slice(id.as_bytes()).ok()
}

impl SourceRepo {
    /// Opens the repository at `path`: a bare repository, a `.git`
    /// directory, or the root of a work tree. Attributes are judged by
    /// the `git` found in the search path; see
    /// [`SourceRepo::open_with_git`].
    ///
    /// The user's and the system's git configuration are not read, so the
    /// same repository ingests the same way on every machine.
    pub fn open(path: &Path) -> Result<SourceRepo, IngestError> {
        SourceRepo::open_with_git(path, Path::new("git"))
    }

    /// [`SourceRepo::open`] with the git binary to start named by the
    /// caller: a path, or a name to look up in the search path. A server
    /// passes the binary its configuration names, so that one process
    /// runs one git (ADR 0041 makes the git version part of the
    /// contract). Git is started only under the `Resolve` policy, for
    /// `git check-attr`, and when the repository cannot be opened, to
    /// say why.
    ///
    /// Fails with [`IngestError::UnsupportedObjectFormat`] for a
    /// repository that stock git reads and that does not use SHA-1.
    pub fn open_with_git(path: &Path, git: &Path) -> Result<SourceRepo, IngestError> {
        let repo = match gix::open_opts(path, gix::open::Options::isolated()) {
            Ok(repo) => repo,
            Err(error) => {
                // The library reads SHA-1 repositories only and does not
                // say so in its error. Stock git knows what the
                // repository is.
                return Err(match crate::git::object_format(git, path) {
                    Some(format) if format != "sha1" => {
                        IngestError::UnsupportedObjectFormat { path: path.to_owned(), format }
                    }
                    _ => IngestError::OpenRepository {
                        path: path.to_owned(),
                        source: Box::new(error),
                    },
                });
            }
        };
        let git = StockGit::new(git, repo.git_dir());
        Ok(SourceRepo { repo, path: path.to_owned(), git })
    }

    /// Stock git for this repository.
    pub(crate) fn stock_git(&self) -> &StockGit {
        &self.git
    }

    /// Reads the commit `commit`: its root tree and first parent. The
    /// commit object is checked against its id.
    pub fn commit(&self, commit: &Oid) -> Result<CommitInfo, IngestError> {
        self.odb().commit(commit, &mut Vec::new())
    }

    /// The commits from `to` back along first parents, down to and not
    /// including `from_exclusive` (or down to the root commit for
    /// `None`), oldest first. Fails if `from_exclusive` is not on that
    /// chain. `from_exclusive == to` gives an empty range.
    pub fn first_parent_range(
        &self,
        from_exclusive: Option<&Oid>,
        to: &Oid,
    ) -> Result<Vec<CommitInfo>, IngestError> {
        let odb = self.odb();
        let mut buf = Vec::new();
        let mut chain = Vec::new();
        let mut current = *to;
        loop {
            if from_exclusive == Some(&current) {
                break;
            }
            let info = odb.commit(&current, &mut buf)?;
            chain.push(info);
            match (info.first_parent, from_exclusive) {
                (Some(parent), _) => current = parent,
                (None, None) => break,
                (None, Some(from)) => {
                    return Err(IngestError::NotFirstParentAncestor { from: *from, to: *to });
                }
            }
        }
        chain.reverse();
        Ok(chain)
    }

    /// A new handle to the object database: its own caches, the same
    /// mapped packs. One per thread.
    pub(crate) fn odb(&self) -> Odb {
        Odb { handle: self.repo.objects.clone() }
    }
}

/// A handle to the object database of a [`SourceRepo`]. Not shared
/// between threads: each worker has its own.
pub(crate) struct Odb {
    handle: gix::OdbHandle,
}

impl std::fmt::Debug for Odb {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Odb").finish_non_exhaustive()
    }
}

impl Odb {
    /// Reads the object `oid` into `buf` and returns its content. The
    /// object must be of kind `expected`. The content is not hashed here.
    pub(crate) fn read<'a>(
        &self,
        oid: &Oid,
        expected: ObjectKind,
        buf: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], IngestError> {
        // Looked at before the database is asked, so that the buffer is
        // not borrowed yet: git answers for the empty tree itself.
        let builtin_empty_tree =
            *oid == EMPTY_TREE && !matches!(self.handle.try_header(&to_gix(oid)), Ok(Some(_)));
        if builtin_empty_tree {
            buf.clear();
            return if expected == ObjectKind::Tree {
                Ok(&buf[..])
            } else {
                Err(IngestError::ObjectKindMismatch {
                    oid: *oid,
                    expected,
                    found: ObjectKind::Tree,
                    location: None,
                })
            };
        }
        match self.handle.try_find(&to_gix(oid), buf) {
            Ok(Some(object)) => {
                let found = kind_of(object.kind);
                if found == expected {
                    Ok(object.data)
                } else {
                    Err(IngestError::ObjectKindMismatch {
                        oid: *oid,
                        expected,
                        found,
                        location: None,
                    })
                }
            }
            Ok(None) => {
                Err(IngestError::ObjectMissing { kind: expected, oid: *oid, location: None })
            }
            Err(source) => Err(IngestError::ObjectUnreadable {
                kind: expected,
                oid: *oid,
                location: None,
                source: Box::new(source),
            }),
        }
    }

    /// [`Odb::read`], and the content must hash to `oid`. Used for
    /// commits and trees, which ingest interprets before any store has
    /// checked them; blob content is hashed when it is encoded for the
    /// blob store.
    pub(crate) fn read_verified<'a>(
        &self,
        oid: &Oid,
        expected: ObjectKind,
        buf: &'a mut Vec<u8>,
    ) -> Result<&'a [u8], IngestError> {
        let data = self.read(oid, expected, buf)?;
        // The hasher detects SHA-1 collision attacks, as git's own does,
        // and reports one as an error.
        let actual = gix::objs::compute_hash(gix::hash::Kind::Sha1, gix_kind(expected), data)
            .map_err(|error| IngestError::ObjectUnreadable {
                kind: expected,
                oid: *oid,
                location: None,
                source: Box::new(error),
            })?;
        match from_gix(&actual) {
            Some(actual) if actual == *oid => Ok(data),
            actual => Err(IngestError::ObjectCorrupt {
                kind: expected,
                oid: *oid,
                actual: actual.unwrap_or(Oid::ZERO),
                location: None,
            }),
        }
    }

    /// The size of the blob `oid` from its object header: for a packed
    /// object the pack entry headers along its delta chain, for a loose
    /// one the first bytes of the file. The content is not inflated.
    pub(crate) fn blob_size(&self, oid: &Oid) -> Result<u64, IngestError> {
        match self.handle.try_header(&to_gix(oid)) {
            // The empty tree without an object file is still a tree.
            Ok(None) if *oid == EMPTY_TREE => Err(IngestError::ObjectKindMismatch {
                oid: *oid,
                expected: ObjectKind::Blob,
                found: ObjectKind::Tree,
                location: None,
            }),
            Ok(Some(header)) => {
                let found = kind_of(header.kind());
                if found == ObjectKind::Blob {
                    Ok(header.size())
                } else {
                    Err(IngestError::ObjectKindMismatch {
                        oid: *oid,
                        expected: ObjectKind::Blob,
                        found,
                        location: None,
                    })
                }
            }
            Ok(None) => Err(IngestError::ObjectMissing {
                kind: ObjectKind::Blob,
                oid: *oid,
                location: None,
            }),
            Err(source) => Err(IngestError::ObjectUnreadable {
                kind: ObjectKind::Blob,
                oid: *oid,
                location: None,
                source: Box::new(source),
            }),
        }
    }

    /// Reads and checks the commit `oid` and takes its tree and first
    /// parent from the header lines.
    pub(crate) fn commit(&self, oid: &Oid, buf: &mut Vec<u8>) -> Result<CommitInfo, IngestError> {
        let data = self.read_verified(oid, ObjectKind::Commit, buf)?;
        let unreadable = |source: SourceError| IngestError::ObjectUnreadable {
            kind: ObjectKind::Commit,
            oid: *oid,
            location: None,
            source,
        };
        // The header starts with one `tree` line, then the `parent`
        // lines in order; the first parent is the first of them.
        let mut tokens = gix::objs::CommitRefIter::from_bytes(data, gix::hash::Kind::Sha1);
        let tree = match tokens.next() {
            Some(Ok(Token::Tree { id })) => from_gix(&id),
            Some(Err(error)) => return Err(unreadable(Box::new(error))),
            _ => None,
        }
        .ok_or_else(|| unreadable("the commit has no tree line".into()))?;
        let first_parent = match tokens.next() {
            Some(Ok(Token::Parent { id })) => Some(
                from_gix(&id).ok_or_else(|| unreadable("a parent id is not a SHA-1 id".into()))?,
            ),
            Some(Err(error)) => return Err(unreadable(Box::new(error))),
            _ => None,
        };
        Ok(CommitInfo { commit: *oid, tree, first_parent })
    }
}
