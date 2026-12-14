//! Tree entries: what a snapshot directory holds under one name.
//!
//! [`TreeEntryRef`] is the borrowed view every reader produces: a store
//! builds one from its own record layout on each lookup, with no
//! allocation. [`TreeEntry`] owns its name, for builders and tests.
//!
//! An entry carries what git stores (name, mode, oid) plus what the mount
//! needs and git does not store in the tree: the size the mount reports,
//! and, for a file whose blob is a resolved git-lfs pointer, the SHA-256 of
//! the real content.

use std::cmp::Ordering;

use crate::id::{Oid, Sha256};
use crate::ino::{ContentId, FileType, InoKey, PathHash};
use crate::mode::{EntryKind, Mode};
use crate::order::tree_order_cmp;
use crate::path::{self, PathError};
use crate::stat::{Owner, clean_mtime, clean_mtime_of_lfs};

/// The largest size an entry may report: `st_size` is a signed 64-bit
/// `off_t`, so nothing larger can be shown by a mount.
pub const MAX_ENTRY_SIZE: u64 = i64::MAX as u64;

/// Why the parts given do not form a tree entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EntryError {
    /// The name is not a valid path component.
    #[error("invalid entry name: {0}")]
    Name(#[from] PathError),
    /// A tree or gitlink entry with a size. Directories report size 0.
    #[error("{mode:?} entry has size {size}, directories report 0")]
    DirectoryWithSize {
        /// Mode of the entry.
        mode: Mode,
        /// The rejected size.
        size: u64,
    },
    /// LFS content on something that is not a regular file. Git-lfs only
    /// filters regular files.
    #[error("{mode:?} entry cannot have LFS content")]
    LfsOnNonFile {
        /// Mode of the entry.
        mode: Mode,
    },
    /// A size no mount can report.
    #[error("size {size} exceeds the largest file size a mount can report")]
    SizeTooLarge {
        /// The rejected size.
        size: u64,
    },
    /// A symbolic link named `.gitmodules`, in any letter case. Stock git
    /// refuses it in every index and every checkout.
    #[error("a symbolic link cannot be named .gitmodules")]
    GitmodulesSymlink,
}

/// A borrowed view of one tree entry. `Copy`, and nothing on the heap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct TreeEntryRef<'a> {
    name: &'a [u8],
    mode: Mode,
    oid: Oid,
    size: u64,
    lfs: Option<Sha256>,
}

impl<'a> TreeEntryRef<'a> {
    /// Builds an entry and checks every rule:
    ///
    /// - `name` is a valid path component ([`path::validate_name`]), and
    ///   a symbolic link is not named `.gitmodules` in any letter case:
    ///   together these are the names stock git refuses in every
    ///   repository (`verify_dotfile` in git's `read-cache.c`);
    /// - `size` is the size the MOUNT reports: the blob size for a file or
    ///   symlink, the real content size when `lfs` is set, and 0 for a tree
    ///   or gitlink; never above [`MAX_ENTRY_SIZE`];
    /// - `lfs` is set only for a regular or executable file whose blob is a
    ///   git-lfs pointer that the mount resolves to its content.
    ///
    /// What it cannot check, because it sees one name, one mode and no
    /// bytes, and what the caller that reads a commit must therefore check:
    ///
    /// - the rest of git's path rules, which need the directories above
    ///   the entry ([`path::judge`]): a symbolic link below a directory
    ///   `.gitmodules`, and the spellings git's default settings refuse;
    /// - that the blob of a symbolic link is a target a plain checkout
    ///   can create ([`path::validate_link_target`]). Only then is the
    ///   blob size the size of the link. A link of size 0, or of a size no
    ///   link can have, is accepted here though no checkout has it.
    /// - that `size` is the size of the object `lfs` names. The inode key
    ///   of an LFS file holds the object and not the size, so two entries
    ///   with one object and two sizes would be one inode with two sizes.
    pub fn new(
        name: &'a [u8],
        mode: Mode,
        oid: Oid,
        size: u64,
        lfs: Option<Sha256>,
    ) -> Result<TreeEntryRef<'a>, EntryError> {
        path::validate_name(name)?;
        match mode.kind() {
            EntryKind::File => {}
            EntryKind::Symlink => {
                if lfs.is_some() {
                    return Err(EntryError::LfsOnNonFile { mode });
                }
                if path::is_dot_gitmodules(name) {
                    return Err(EntryError::GitmodulesSymlink);
                }
            }
            EntryKind::Tree | EntryKind::Gitlink => {
                if lfs.is_some() {
                    return Err(EntryError::LfsOnNonFile { mode });
                }
                if size != 0 {
                    return Err(EntryError::DirectoryWithSize { mode, size });
                }
            }
        }
        if size > MAX_ENTRY_SIZE {
            return Err(EntryError::SizeTooLarge { size });
        }
        Ok(TreeEntryRef { name, mode, oid, size, lfs })
    }

    /// Builds an entry without checking, for readers of records that were
    /// checked with [`TreeEntryRef::new`] when they were written and whose
    /// integrity the store verifies. Lookups run this on every call, and
    /// re-validating a name there would be work per lookup for nothing.
    ///
    /// Passing parts that `new` would reject is a logic error. It cannot
    /// cause memory unsafety, but results derived from the entry are wrong.
    #[must_use]
    pub const fn from_validated(
        name: &'a [u8],
        mode: Mode,
        oid: Oid,
        size: u64,
        lfs: Option<Sha256>,
    ) -> TreeEntryRef<'a> {
        TreeEntryRef { name, mode, oid, size, lfs }
    }

    /// The entry's name: one path component, any bytes but `/` and NUL.
    #[must_use]
    pub const fn name(&self) -> &'a [u8] {
        self.name
    }

    /// The git mode.
    #[must_use]
    pub const fn mode(&self) -> Mode {
        self.mode
    }

    /// The kind of entry, without the executable bit.
    #[must_use]
    pub const fn kind(&self) -> EntryKind {
        self.mode.kind()
    }

    /// The git object id stored in the tree: a blob, a tree, or for a
    /// gitlink a commit. For LFS content this is the pointer blob.
    #[must_use]
    pub const fn oid(&self) -> &Oid {
        &self.oid
    }

    /// The size the mount reports in `st_size`.
    #[must_use]
    pub const fn size(&self) -> u64 {
        self.size
    }

    /// The SHA-256 of the real content, if the mount resolves this entry's
    /// LFS pointer.
    #[must_use]
    pub const fn lfs(&self) -> Option<&Sha256> {
        self.lfs.as_ref()
    }

    /// The mtime, and the ctime, the mount reports for this entry while it
    /// is unmodified, and the index records for it.
    ///
    /// It is the clean time of the entry's CONTENT, so that equal content
    /// has equal time (INV-CLEAN-TIME) and one inode has one time: the
    /// time of the LFS object for a file whose pointer the mount resolves,
    /// and [`clean_mtime`] of the object id in the tree (blob, tree or
    /// gitlink commit) for everything else. Two pointer blobs that name
    /// one LFS object are one inode key ([`TreeEntryRef::ino_key`]); with
    /// the pointer blob's time they would be one inode with two times.
    #[must_use]
    pub const fn clean_mtime(&self) -> i64 {
        // The cases of `content_id`, without building the id: this runs
        // for every `lstat` the mount answers, almost always with no LFS
        // object.
        match &self.lfs {
            Some(sha256) if !matches!(self.mode, Mode::Tree | Mode::Gitlink) => {
                clean_mtime_of_lfs(sha256)
            }
            _ => clean_mtime(&self.oid),
        }
    }

    /// What the mount serves as this entry's bytes: the LFS object if the
    /// pointer is resolved, the git blob otherwise. `None` for a tree or
    /// gitlink, which the mount shows as a directory.
    #[must_use]
    pub const fn content_id(&self) -> Option<ContentId> {
        match (self.mode.kind(), self.lfs) {
            (EntryKind::Tree | EntryKind::Gitlink, _) => None,
            (_, Some(sha256)) => Some(ContentId::Lfs(sha256)),
            (_, None) => Some(ContentId::Blob(self.oid)),
        }
    }

    /// The key of this entry's inode, for an entry of the directory whose
    /// path hash is `dir`, in the snapshot of `commit`, in the view of
    /// `owner`.
    ///
    /// A file or symlink is keyed by view, path, content and type, and
    /// `commit` plays no part. A tree or gitlink is keyed by view, commit
    /// and path. See [`crate::ino`]. Costs one BLAKE3 call for the path
    /// hash.
    #[must_use]
    pub fn ino_key(&self, owner: Owner, commit: &Oid, dir: &PathHash) -> InoKey {
        let path = dir.child(self.name);
        match (self.content_id(), FileType::of_mode(self.mode)) {
            (Some(content), Some(file_type)) => InoKey::File { owner, path, content, file_type },
            _ => InoKey::Dir { owner, commit: *commit, path },
        }
    }

    /// The natural inode number of a file or symlink entry of the
    /// directory whose path hash is `dir`, in the view of `owner`. `None`
    /// for a tree or gitlink.
    ///
    /// This is all an index writer needs: git compares only the low 32
    /// bits, which a collision replacement keeps. Costs one BLAKE3 call
    /// (the path hash) and one XXH3 call.
    #[must_use]
    pub fn file_ino(&self, owner: Owner, dir: &PathHash) -> Option<u64> {
        let content = self.content_id()?;
        let file_type = FileType::of_mode(self.mode)?;
        Some(crate::ino::file_ino(owner, &dir.child(self.name), &content, file_type))
    }

    /// Compares two entries of one tree in git's tree order
    /// ([`tree_order_cmp`]).
    #[must_use]
    pub fn cmp_tree_order(&self, other: &TreeEntryRef<'_>) -> Ordering {
        tree_order_cmp(self.name, self.mode, other.name, other.mode)
    }

    /// Copies the entry, name included, into an owned [`TreeEntry`].
    #[must_use]
    pub fn to_owned(&self) -> TreeEntry {
        TreeEntry {
            name: self.name.into(),
            mode: self.mode,
            oid: self.oid,
            size: self.size,
            lfs: self.lfs,
        }
    }
}

/// An owned tree entry. Everything is read through [`TreeEntry::as_ref`].
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct TreeEntry {
    name: Box<[u8]>,
    mode: Mode,
    oid: Oid,
    size: u64,
    lfs: Option<Sha256>,
}

impl TreeEntry {
    /// Builds an owned entry. The rules are those of [`TreeEntryRef::new`].
    pub fn new(
        name: &[u8],
        mode: Mode,
        oid: Oid,
        size: u64,
        lfs: Option<Sha256>,
    ) -> Result<TreeEntry, EntryError> {
        Ok(TreeEntryRef::new(name, mode, oid, size, lfs)?.to_owned())
    }

    /// The borrowed view, which has all the accessors.
    #[must_use]
    pub fn as_ref(&self) -> TreeEntryRef<'_> {
        TreeEntryRef {
            name: &self.name,
            mode: self.mode,
            oid: self.oid,
            size: self.size,
            lfs: self.lfs,
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::{any_oid, any_sha256, byte_string, config};

    fn oid(byte: u8) -> Oid {
        Oid::from_bytes([byte; 20])
    }

    fn sha(byte: u8) -> Sha256 {
        Sha256::from_bytes([byte; 32])
    }

    const COMMIT: Oid = Oid::from_bytes([0xcc; 20]);
    const OWNER: Owner = Owner { uid: 1000, gid: 1001 };

    #[test]
    fn a_plain_file() {
        let e = TreeEntryRef::new(b"main.rs", Mode::Regular, oid(1), 42, None).unwrap();
        assert_eq!(e.name(), b"main.rs");
        assert_eq!(e.mode(), Mode::Regular);
        assert_eq!(e.kind(), EntryKind::File);
        assert_eq!(e.oid(), &oid(1));
        assert_eq!(e.size(), 42);
        assert_eq!(e.lfs(), None);
        assert_eq!(e.content_id(), Some(ContentId::Blob(oid(1))));

        let dir = PathHash::of_path(b"src");
        let key = InoKey::File {
            owner: OWNER,
            path: PathHash::of_path(b"src/main.rs"),
            content: ContentId::Blob(oid(1)),
            file_type: FileType::Regular,
        };
        assert_eq!(e.ino_key(OWNER, &COMMIT, &dir), key);
        assert_eq!(e.file_ino(OWNER, &dir), Some(key.natural_ino()));
        // The commit plays no part in a file's key.
        assert_eq!(e.ino_key(OWNER, &oid(9), &dir), key);
    }

    #[test]
    fn an_lfs_file_reports_the_real_size_and_content() {
        let e =
            TreeEntryRef::new(b"video.mp4", Mode::Executable, oid(2), 5_000_000_000, Some(sha(9)))
                .unwrap();
        assert_eq!(e.size(), 5_000_000_000);
        assert_eq!(e.oid(), &oid(2), "the oid stays the pointer blob");
        assert_eq!(e.lfs(), Some(&sha(9)));
        assert_eq!(e.content_id(), Some(ContentId::Lfs(sha(9))));
        assert_eq!(
            e.ino_key(OWNER, &COMMIT, &PathHash::ROOT),
            InoKey::File {
                owner: OWNER,
                path: PathHash::of_path(b"video.mp4"),
                content: ContentId::Lfs(sha(9)),
                file_type: FileType::Executable,
            }
        );
    }

    /// The clean time follows the content id, as the inode key does: the
    /// LFS object for a resolved pointer, the tree's object id otherwise.
    #[test]
    fn clean_time_is_the_time_of_the_content() {
        let plain = TreeEntryRef::new(b"f", Mode::Regular, oid(2), 9, None).unwrap();
        assert_eq!(plain.clean_mtime(), clean_mtime(&oid(2)));
        for mode in [Mode::Symlink, Mode::Tree, Mode::Gitlink] {
            let entry = TreeEntryRef::new(b"f", mode, oid(2), 0, None).unwrap();
            assert_eq!(entry.clean_mtime(), clean_mtime(&oid(2)), "{mode:?}");
        }
        // Two pointer blobs for one object: one time, and not a time of
        // either pointer blob.
        let a = TreeEntryRef::new(b"f", Mode::Regular, oid(2), 9, Some(sha(9))).unwrap();
        let b = TreeEntryRef::new(b"f", Mode::Regular, oid(3), 9, Some(sha(9))).unwrap();
        assert_eq!(a.clean_mtime(), b.clean_mtime());
        assert_eq!(a.clean_mtime(), clean_mtime_of_lfs(&sha(9)));
        // 0x09090909 modulo 2^25 is 0x01090909.
        assert_eq!(a.clean_mtime(), 1_000_000_000 + 0x0109_0909);
        assert_ne!(a.clean_mtime(), clean_mtime(&oid(2)));
        assert_ne!(a.clean_mtime(), clean_mtime(&oid(3)));
    }

    #[test]
    fn keys_by_mode() {
        let key = |mode, lfs| {
            TreeEntryRef::new(b"x", mode, oid(3), 0, lfs).unwrap().ino_key(
                OWNER,
                &COMMIT,
                &PathHash::ROOT,
            )
        };
        let path = PathHash::of_path(b"x");
        let file = |content, file_type| InoKey::File { owner: OWNER, path, content, file_type };
        let blob = ContentId::Blob(oid(3));
        let lfs = ContentId::Lfs(sha(1));
        assert_eq!(key(Mode::Regular, None), file(blob, FileType::Regular));
        assert_eq!(key(Mode::Executable, None), file(blob, FileType::Executable));
        assert_eq!(key(Mode::Symlink, None), file(blob, FileType::Symlink));
        assert_eq!(key(Mode::Regular, Some(sha(1))), file(lfs, FileType::Regular));
        assert_eq!(key(Mode::Executable, Some(sha(1))), file(lfs, FileType::Executable));
        assert_eq!(key(Mode::Tree, None), InoKey::Dir { owner: OWNER, commit: COMMIT, path });
        assert_eq!(key(Mode::Gitlink, None), InoKey::Dir { owner: OWNER, commit: COMMIT, path });

        for mode in [Mode::Tree, Mode::Gitlink] {
            let e = TreeEntryRef::new(b"x", mode, oid(3), 0, None).unwrap();
            assert_eq!(e.content_id(), None);
            assert_eq!(e.file_ino(OWNER, &PathHash::ROOT), None);
        }
    }

    #[test]
    fn invalid_parts_are_rejected() {
        let new = |name, mode, size, lfs| TreeEntryRef::new(name, mode, oid(4), size, lfs);
        assert_eq!(new(b"", Mode::Regular, 0, None), Err(EntryError::Name(PathError::Empty)));
        assert_eq!(
            new(b"a/b", Mode::Regular, 0, None),
            Err(EntryError::Name(PathError::Separator { offset: 1 }))
        );
        assert_eq!(
            new(b"..", Mode::Tree, 0, None),
            Err(EntryError::Name(PathError::DotComponent { offset: 0 }))
        );
        assert_eq!(
            new(b"a\0", Mode::Regular, 0, None),
            Err(EntryError::Name(PathError::Nul { offset: 1 }))
        );
        assert_eq!(
            new(b"d", Mode::Tree, 1, None),
            Err(EntryError::DirectoryWithSize { mode: Mode::Tree, size: 1 })
        );
        assert_eq!(
            new(b"d", Mode::Gitlink, 7, None),
            Err(EntryError::DirectoryWithSize { mode: Mode::Gitlink, size: 7 })
        );
        for mode in [Mode::Symlink, Mode::Tree, Mode::Gitlink] {
            assert_eq!(new(b"l", mode, 0, Some(sha(1))), Err(EntryError::LfsOnNonFile { mode }));
        }
        assert_eq!(
            new(b"big", Mode::Regular, MAX_ENTRY_SIZE + 1, None),
            Err(EntryError::SizeTooLarge { size: MAX_ENTRY_SIZE + 1 })
        );
        assert!(new(b"big", Mode::Regular, MAX_ENTRY_SIZE, None).is_ok());
    }

    /// The names git refuses in every repository: `.git` as anything, and
    /// `.gitmodules` as a symbolic link. `tests/git.rs` asks stock git.
    #[test]
    fn names_git_refuses_everywhere_are_rejected() {
        let new = |name, mode| TreeEntryRef::new(name, mode, oid(4), 0, None);
        for mode in Mode::ALL {
            for name in [&b".git"[..], b".GIT", b".gIt"] {
                assert_eq!(
                    new(name, mode),
                    Err(EntryError::Name(PathError::DotGit { offset: 0 })),
                    "{name:?} as {mode:?}"
                );
            }
            for name in [&b".gitmodules"[..], b".GITMODULES", b".GitModules"] {
                let refused = (mode == Mode::Symlink).then_some(EntryError::GitmodulesSymlink);
                assert_eq!(new(name, mode).err(), refused, "{name:?} as {mode:?}");
            }
            for name in [&b".gitmodulesx"[..], b".gitmodule", b"gitmodules", b".git."] {
                assert!(new(name, mode).is_ok(), "{name:?} as {mode:?}");
            }
        }
    }

    #[test]
    fn tree_order_of_entries() {
        let dir = TreeEntryRef::new(b"a", Mode::Tree, oid(1), 0, None).unwrap();
        let file = TreeEntryRef::new(b"a.b", Mode::Regular, oid(2), 3, None).unwrap();
        assert_eq!(file.cmp_tree_order(&dir), Ordering::Less);
        assert_eq!(dir.cmp_tree_order(&file), Ordering::Greater);
        assert_eq!(dir.cmp_tree_order(&dir), Ordering::Equal);
    }

    #[test]
    fn the_view_stays_small() {
        // The view is copied on every lookup; keep it within two cache lines.
        assert!(std::mem::size_of::<TreeEntryRef<'_>>() <= 96);
    }

    fn any_mode() -> impl Strategy<Value = Mode> {
        proptest::sample::select(Mode::ALL.to_vec())
    }

    proptest! {
        #![proptest_config(config())]

        /// `new` accepts exactly what the written rules allow, and an
        /// accepted entry gives back its parts unchanged.
        #[test]
        fn new_matches_the_rules(
            name in byte_string(0..5),
            mode in any_mode(),
            oid in any_oid(),
            size in prop_oneof![Just(0u64), any::<u64>()],
            lfs in proptest::option::of(any_sha256()),
        ) {
            let is_dir = matches!(mode, Mode::Tree | Mode::Gitlink);
            let is_file = matches!(mode, Mode::Regular | Mode::Executable);
            let gitmodules_link =
                mode == Mode::Symlink && name.eq_ignore_ascii_case(b".gitmodules");
            let allowed = path::validate_name(&name).is_ok()
                && (lfs.is_none() || is_file)
                && (!is_dir || size == 0)
                && size <= MAX_ENTRY_SIZE
                && !gitmodules_link;
            let made = TreeEntryRef::new(&name, mode, oid, size, lfs);
            prop_assert_eq!(made.is_ok(), allowed);
            if let Ok(e) = made {
                prop_assert_eq!(e.name(), &name[..]);
                prop_assert_eq!(e.mode(), mode);
                prop_assert_eq!(*e.oid(), oid);
                prop_assert_eq!(e.size(), size);
                prop_assert_eq!(e.lfs().copied(), lfs);
                prop_assert_eq!(e.content_id().is_some(), !is_dir);
                prop_assert_eq!(e.file_ino(OWNER, &PathHash::ROOT).is_some(), !is_dir);
                let key = e.ino_key(OWNER, &oid, &PathHash::ROOT);
                prop_assert_eq!(matches!(key, InoKey::Dir { .. }), is_dir);
                // The time follows the content id, whatever it is.
                let time = match e.content_id() {
                    Some(ContentId::Lfs(sha256)) => clean_mtime_of_lfs(&sha256),
                    Some(ContentId::Blob(blob)) => clean_mtime(&blob),
                    None => clean_mtime(&oid),
                };
                prop_assert_eq!(e.clean_mtime(), time);
                if !is_dir {
                    prop_assert_eq!(e.file_ino(OWNER, &PathHash::ROOT), Some(key.natural_ino()));
                }
                prop_assert_eq!(e, TreeEntryRef::from_validated(&name, mode, oid, size, lfs));
                // Owned and borrowed forms convert both ways without loss.
                let owned = e.to_owned();
                prop_assert_eq!(owned.as_ref(), e);
                prop_assert_eq!(TreeEntry::new(&name, mode, oid, size, lfs).unwrap(), owned);
            } else {
                prop_assert!(TreeEntry::new(&name, mode, oid, size, lfs).is_err());
            }
        }
    }
}
