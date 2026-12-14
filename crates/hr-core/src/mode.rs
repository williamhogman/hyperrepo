//! Git tree entry modes.
//!
//! A git tree stores a mode with every entry. Stock git knows exactly five
//! canonical values, and [`Mode`] is exactly those five. Two different mode
//! numbers must not be confused:
//!
//! - the GIT mode ([`Mode::as_u32`]), stored in trees and in the index:
//!   `100644`, `100755`, `120000`, `040000`, `160000` (octal);
//! - the LSTAT mode ([`Mode::lstat_mode`]), which the mount reports as
//!   `st_mode`: `0100644`, `0100755`, `0120777`, `040755`.

/// Why a number is not a git tree entry mode.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ModeError {
    /// The number is not one of the five canonical git modes.
    #[error("{raw:#o} is not a canonical git tree entry mode")]
    NotCanonical {
        /// The rejected value.
        raw: u32,
    },
    /// The file type bits name no type git can store.
    #[error("{raw:#o} has a file type git cannot store")]
    UnknownType {
        /// The rejected value.
        raw: u32,
    },
}

/// What kind of thing a tree entry is, without the executable bit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EntryKind {
    /// A regular file, executable or not.
    File,
    /// A symbolic link. Its blob holds the link target.
    Symlink,
    /// A directory. Its oid names a git tree.
    Tree,
    /// A submodule. Its oid names a commit in another repository; a
    /// checkout shows it as a directory.
    Gitlink,
}

/// The mode of a git tree entry: one of the five values stock git writes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u32)]
pub enum Mode {
    /// `100644`: a regular file that is not executable.
    Regular = 0o100_644,
    /// `100755`: a regular file with the executable bit.
    Executable = 0o100_755,
    /// `120000`: a symbolic link.
    Symlink = 0o120_000,
    /// `040000`: a directory (a git tree).
    Tree = 0o040_000,
    /// `160000`: a submodule (a gitlink).
    Gitlink = 0o160_000,
}

/// File type mask and type values of `st_mode`, as in `<sys/stat.h>`. They
/// are the same on Linux and macOS, and git hard-codes them too, because
/// they are part of its object format.
const S_IFMT: u32 = 0o170_000;
const S_IFREG: u32 = 0o100_000;
const S_IFLNK: u32 = 0o120_000;
const S_IFDIR: u32 = 0o040_000;
const S_IFGITLINK: u32 = 0o160_000;

impl Mode {
    /// All five modes, for tests and tables.
    pub const ALL: [Mode; 5] =
        [Mode::Regular, Mode::Executable, Mode::Symlink, Mode::Tree, Mode::Gitlink];

    /// The git mode number, as stored in trees and index entries.
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }

    /// The exact inverse of [`Mode::as_u32`]: accepts the five canonical
    /// values and nothing else.
    pub const fn from_u32(raw: u32) -> Result<Mode, ModeError> {
        match raw {
            0o100_644 => Ok(Mode::Regular),
            0o100_755 => Ok(Mode::Executable),
            0o120_000 => Ok(Mode::Symlink),
            0o040_000 => Ok(Mode::Tree),
            0o160_000 => Ok(Mode::Gitlink),
            _ => Err(ModeError::NotCanonical { raw }),
        }
    }

    /// Maps a mode as it appears in a raw git tree object to the canonical
    /// mode stock git uses for it everywhere else.
    ///
    /// Old repositories hold trees with modes such as `100664`. Git reads
    /// them through `canon_mode` (`object.h`, git 2.53): a regular file
    /// becomes `100755` if its owner-execute bit is set and `100644`
    /// otherwise; permission bits of links, trees and gitlinks are dropped.
    /// Ingest must apply the same rule or the index and `git ls-tree` would
    /// disagree with the mount.
    ///
    /// Unlike git, which treats every unknown type as a gitlink, this fails
    /// on a type that is none of the four git can store.
    pub const fn canonicalize(raw: u32) -> Result<Mode, ModeError> {
        match raw & S_IFMT {
            S_IFREG => {
                if raw & 0o100 == 0 {
                    Ok(Mode::Regular)
                } else {
                    Ok(Mode::Executable)
                }
            }
            S_IFLNK => Ok(Mode::Symlink),
            S_IFDIR => Ok(Mode::Tree),
            S_IFGITLINK => Ok(Mode::Gitlink),
            _ => Err(ModeError::UnknownType { raw }),
        }
    }

    /// True if a raw mode from a tree object is a directory: the test
    /// git's tree order uses (`S_ISDIR`). Equal to
    /// `Mode::canonicalize(raw) == Ok(Mode::Tree)`, without the match on
    /// every type, for readers that order entries on a lookup path.
    #[must_use]
    pub const fn raw_is_tree(raw: u32) -> bool {
        raw & S_IFMT == S_IFDIR
    }

    /// The kind of entry this mode describes.
    #[must_use]
    pub const fn kind(self) -> EntryKind {
        match self {
            Mode::Regular | Mode::Executable => EntryKind::File,
            Mode::Symlink => EntryKind::Symlink,
            Mode::Tree => EntryKind::Tree,
            Mode::Gitlink => EntryKind::Gitlink,
        }
    }

    /// True only for [`Mode::Tree`]. A gitlink is not a tree: git orders it
    /// like a file (see [`crate::order`]).
    #[must_use]
    pub const fn is_tree(self) -> bool {
        matches!(self, Mode::Tree)
    }

    /// The `st_mode` the mount reports for an unmodified entry of this mode.
    ///
    /// - regular file: `0100644`; executable: `0100755`. Git compares only
    ///   the type and the owner-execute bit (`ce_match_stat_basic`).
    /// - symbolic link: `0120777`. Linux reports permission `0777` for
    ///   every symbolic link (symlink(7)), so this is what a plain checkout
    ///   shows. The GIT mode of a link stays `120000`.
    /// - tree and gitlink: `040755`, a directory. A checkout shows a
    ///   submodule as a directory.
    #[must_use]
    pub const fn lstat_mode(self) -> u32 {
        match self {
            Mode::Regular => 0o100_644,
            Mode::Executable => 0o100_755,
            Mode::Symlink => 0o120_777,
            Mode::Tree | Mode::Gitlink => 0o040_755,
        }
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::config;

    #[test]
    fn the_five_modes_round_trip_exactly() {
        let expected: [(Mode, u32, &str); 5] = [
            (Mode::Regular, 0o100_644, "100644"),
            (Mode::Executable, 0o100_755, "100755"),
            (Mode::Symlink, 0o120_000, "120000"),
            (Mode::Tree, 0o040_000, "40000"),
            (Mode::Gitlink, 0o160_000, "160000"),
        ];
        for (mode, raw, octal) in expected {
            assert_eq!(mode.as_u32(), raw);
            assert_eq!(format!("{:o}", mode.as_u32()), octal);
            assert_eq!(Mode::from_u32(raw), Ok(mode));
            assert_eq!(Mode::canonicalize(raw), Ok(mode));
        }
        assert_eq!(Mode::ALL.len(), 5);
    }

    #[test]
    fn kinds_and_flags() {
        assert_eq!(Mode::Regular.kind(), EntryKind::File);
        assert_eq!(Mode::Executable.kind(), EntryKind::File);
        assert_eq!(Mode::Symlink.kind(), EntryKind::Symlink);
        assert_eq!(Mode::Tree.kind(), EntryKind::Tree);
        assert_eq!(Mode::Gitlink.kind(), EntryKind::Gitlink);
        assert_eq!(Mode::ALL.map(Mode::is_tree), [false, false, false, true, false]);
    }

    #[test]
    fn lstat_modes() {
        assert_eq!(Mode::Regular.lstat_mode(), 0o100_644);
        assert_eq!(Mode::Executable.lstat_mode(), 0o100_755);
        assert_eq!(Mode::Symlink.lstat_mode(), 0o120_777);
        assert_eq!(Mode::Tree.lstat_mode(), 0o040_755);
        assert_eq!(Mode::Gitlink.lstat_mode(), 0o040_755);
        // The type bits of the lstat mode agree with the git mode, except
        // that a gitlink shows up as a directory.
        for mode in Mode::ALL {
            let expected_type =
                if mode == Mode::Gitlink { S_IFDIR } else { mode.as_u32() & S_IFMT };
            assert_eq!(mode.lstat_mode() & S_IFMT, expected_type);
        }
    }

    #[test]
    fn non_canonical_modes_are_rejected_exactly() {
        for raw in [0, 0o644, 0o100_664, 0o100_600, 0o100_775, 0o120_777, 0o040_755, 0o160_755] {
            assert_eq!(Mode::from_u32(raw), Err(ModeError::NotCanonical { raw }));
        }
    }

    #[test]
    fn canonicalize_examples() {
        assert_eq!(Mode::canonicalize(0o100_664), Ok(Mode::Regular));
        assert_eq!(Mode::canonicalize(0o100_600), Ok(Mode::Regular));
        assert_eq!(Mode::canonicalize(0o100_775), Ok(Mode::Executable));
        assert_eq!(Mode::canonicalize(0o100_700), Ok(Mode::Executable));
        // Only the owner-execute bit counts.
        assert_eq!(Mode::canonicalize(0o100_611), Ok(Mode::Regular));
        assert_eq!(Mode::canonicalize(0o120_777), Ok(Mode::Symlink));
        assert_eq!(Mode::canonicalize(0o040_755), Ok(Mode::Tree));
        assert_eq!(Mode::canonicalize(0o160_755), Ok(Mode::Gitlink));
        for raw in [0, 0o644, 0o010_644, 0o020_000, 0o060_000, 0o140_000] {
            assert_eq!(Mode::canonicalize(raw), Err(ModeError::UnknownType { raw }));
        }
    }

    /// git's `canon_mode` and `ce_permissions` from `object.h`, transcribed.
    fn git_canon_mode(mode: u32) -> u32 {
        match mode & S_IFMT {
            S_IFREG => S_IFREG | if mode & 0o100 != 0 { 0o755 } else { 0o644 },
            S_IFLNK => S_IFLNK,
            S_IFDIR => S_IFDIR,
            _ => S_IFGITLINK,
        }
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn from_u32_is_the_exact_inverse(raw in any::<u32>()) {
            let known = Mode::ALL.iter().any(|m| m.as_u32() == raw);
            match Mode::from_u32(raw) {
                Ok(mode) => {
                    prop_assert!(known);
                    prop_assert_eq!(mode.as_u32(), raw);
                }
                Err(e) => {
                    prop_assert!(!known);
                    prop_assert_eq!(e, ModeError::NotCanonical { raw });
                }
            }
        }

        /// Sixteen bits cover every type and permission bit a tree can hold.
        #[test]
        fn canonicalize_matches_git(raw in 0u32..0o200_000) {
            let storable = matches!(raw & S_IFMT, S_IFREG | S_IFLNK | S_IFDIR | S_IFGITLINK);
            match Mode::canonicalize(raw) {
                Ok(mode) => {
                    prop_assert!(storable);
                    prop_assert_eq!(mode.as_u32(), git_canon_mode(raw));
                }
                Err(e) => {
                    prop_assert!(!storable);
                    prop_assert_eq!(e, ModeError::UnknownType { raw });
                }
            }
        }
    }
}
