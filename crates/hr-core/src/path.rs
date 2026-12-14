//! Repository paths as bytes.
//!
//! Git paths are byte strings. They are not required to be UTF-8, so no
//! function here goes through `str` or `std::path`. Two shapes exist:
//!
//! - a NAME is one path component, as stored in a tree entry;
//! - a PATH is one or more names joined by `/`, relative to the root of the
//!   repository, as stored in the index. The root itself is the empty path.
//!   It is accepted by the helpers that take a directory, and rejected by
//!   [`validate_path`], because nothing in a tree or an index has it as its
//!   own path.
//!
//! The split and join helpers do not allocate, except [`join`], and do not
//! validate: validate once, where data enters the system.
//!
//! Three checks live here, and they answer different questions:
//!
//! - [`validate_name`] and [`validate_path`]: is this a name, or a path, at
//!   all (not empty, no NUL, no `.` or `..`), and is it not `.git`. They
//!   see one name at a time and no mode.
//! - [`judge`] and [`judge_path`]: does stock git refuse an index entry at
//!   this path. Git judges the whole path of an entry together with the
//!   mode of the entry, so this answer needs every component above the
//!   entry and cannot be given for one tree entry alone.
//! - [`validate_link_target`]: can a plain checkout create a symbolic link
//!   whose blob holds these bytes.

use std::iter::FusedIterator;

use crate::mode::Mode;

/// The component separator of repository paths, on every platform.
pub const SEPARATOR: u8 = b'/';

/// Why a byte string is not a valid name or path.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum PathError {
    /// The name or path is empty.
    #[error("empty name or path")]
    Empty,
    /// A NUL byte. Git ends names with NUL in trees and in the index.
    #[error("NUL byte at offset {offset}")]
    Nul {
        /// Offset of the first NUL byte.
        offset: usize,
    },
    /// A `/` inside a single name.
    #[error("'/' inside a name at offset {offset}")]
    Separator {
        /// Offset of the first `/`.
        offset: usize,
    },
    /// A path that starts or ends with `/`, or contains `//`.
    #[error("empty path component at offset {offset}")]
    EmptyComponent {
        /// Offset at which the empty component sits.
        offset: usize,
    },
    /// A component that is `.` or `..`.
    #[error("'.' or '..' component at offset {offset}")]
    DotComponent {
        /// Offset at which the component starts.
        offset: usize,
    },
    /// A component that is `.git` in any letter case.
    #[error("'.git' component at offset {offset}")]
    DotGit {
        /// Offset at which the component starts.
        offset: usize,
    },
}

fn is_dot_or_dot_dot(name: &[u8]) -> bool {
    name == b"." || name == b".."
}

/// True for `.git` in any ASCII letter case. Stock git refuses every index
/// entry at or below such a component, on every platform and whatever its
/// settings (`verify_dotfile` in git's `read-cache.c`).
fn is_dot_git(name: &[u8]) -> bool {
    matches!(name, [b'.', rest @ ..] if rest.eq_ignore_ascii_case(b"git"))
}

/// True for `.gitmodules` in any ASCII letter case. Stock git refuses a
/// symbolic link of that name, and every symbolic link below a directory
/// of that name, in every repository (`verify_dotfile`); as a regular
/// file it is an ordinary name. [`crate::TreeEntryRef::new`] knows the
/// mode of one entry and applies the first half; [`judge`] has both.
pub(crate) fn is_dot_gitmodules(name: &[u8]) -> bool {
    matches!(name, [b'.', rest @ ..] if rest.eq_ignore_ascii_case(b"gitmodules"))
}

/// Checks one path component: not empty, no `/`, no NUL, not `.` or `..`,
/// and not `.git` in any letter case.
///
/// This is not all stock git refuses. Git judges the path of an index
/// entry with the entry's mode ([`judge`]), which one name cannot answer.
/// `.git` is here all the same, for every kind of entry: git refuses every
/// entry at or below such a name, so the only tree it accepts under that
/// name is one without files (git reads a commit that holds an empty tree
/// called `.git`, which git itself never writes; this check refuses it,
/// fail closed).
pub fn validate_name(name: &[u8]) -> Result<(), PathError> {
    if name.is_empty() {
        return Err(PathError::Empty);
    }
    for (offset, &byte) in name.iter().enumerate() {
        match byte {
            0 => return Err(PathError::Nul { offset }),
            SEPARATOR => return Err(PathError::Separator { offset }),
            _ => {}
        }
    }
    if is_dot_or_dot_dot(name) {
        return Err(PathError::DotComponent { offset: 0 });
    }
    if is_dot_git(name) {
        return Err(PathError::DotGit { offset: 0 });
    }
    Ok(())
}

/// Checks a repository path: one or more valid names joined by single `/`.
///
/// The error names the first offending component, or the first NUL in it.
pub fn validate_path(path: &[u8]) -> Result<(), PathError> {
    if path.is_empty() {
        return Err(PathError::Empty);
    }
    let mut offset = 0;
    for name in components(path) {
        if name.is_empty() {
            return Err(PathError::EmptyComponent { offset });
        }
        if let Some(i) = name.iter().position(|&b| b == 0) {
            return Err(PathError::Nul { offset: offset + i });
        }
        if is_dot_or_dot_dot(name) {
            return Err(PathError::DotComponent { offset });
        }
        if is_dot_git(name) {
            return Err(PathError::DotGit { offset });
        }
        offset += name.len() + 1;
    }
    Ok(())
}

/// What one path component means to stock git for the index entries at
/// or below it. See [`judge`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct Refusal {
    /// Git refuses every entry whose path has the component.
    pub every_entry: bool,
    /// Git refuses a symbolic link whose path has the component.
    pub symlinks: bool,
}

impl Refusal {
    /// What holds below both components: a walk keeps the `or` of the
    /// directories it is in.
    #[must_use]
    pub const fn or(self, other: Refusal) -> Refusal {
        Refusal {
            every_entry: self.every_entry || other.every_entry,
            symlinks: self.symlinks || other.symlinks,
        }
    }

    /// True if git refuses an index entry of `mode` at a path judged so.
    /// A tree has no index entry; for [`Mode::Tree`] the answer is the one
    /// for the files below it.
    #[must_use]
    pub const fn refuses(self, mode: Mode) -> bool {
        self.every_entry || (self.symlinks && matches!(mode, Mode::Symlink))
    }
}

/// Judges one component of the path of an index entry as stock git does
/// when the entry enters an index (`verify_path` in git's `read-cache.c`),
/// with the settings git has on Linux when nothing is configured:
/// `core.protectNTFS` on and `core.protectHFS` off. `last` says whether
/// `name` is the name of the entry itself or of a directory above it.
///
/// Git checks a path at that moment and never again: a checkout trusts
/// the index. A commit with a path git refuses has no plain checkout
/// (`git read-tree` fails with `invalid path`). The rules, beyond what
/// [`validate_name`] refuses:
///
/// - every entry at or below a component Windows would resolve to `.git`:
///   `.git` or `git~1` in any letter case, then any number of spaces and
///   dots, then the end of the component, a `:` or a `\`
///   (`is_ntfs_dotgit` in git's `path.c`; plain `.git` is refused
///   whatever the settings, by `verify_dotfile`);
/// - a symbolic link below a directory called `.gitmodules` in any letter
///   case (`verify_dotfile`, whatever the settings);
/// - a symbolic link whose own name Windows would resolve to
///   `.gitmodules`: that name, `gitmod~1` to `gitmod~4`, or a short name
///   made from `gi7eba`, then spaces and dots, then the end of the path or
///   a `:` (`is_ntfs_dotgitmodules`). A directory above the link counts
///   under this rule only when its name goes on with a `:`.
///
/// With `core.protectNTFS` on, git reads a `\` as a second separator for
/// the two Windows rules, so each also applies to what follows a `\`
/// inside a component. A `\` that is the first byte of a component is not
/// read that way: `\.git` is an ordinary name to git, `x\.git` is not.
///
/// The choice of settings is an agent default: no document rules which
/// settings the reference checkout runs with (crate README, rule 3).
#[must_use]
pub fn judge(name: &[u8], last: bool) -> Refusal {
    let mut refusal = judge_at(name, last);
    // As the name of the link itself, `judge_at` covers `.gitmodules`.
    refusal.symlinks |= !last && is_dot_gitmodules(name);
    // Git takes the first byte of a component before it looks for a `\`.
    let mut rest = name.get(1..).unwrap_or_default();
    while let Some(at) = rest.iter().position(|&byte| byte == b'\\') {
        rest = &rest[at + 1..];
        refusal = refusal.or(judge_at(rest, last));
    }
    refusal
}

/// [`judge`] for every component of `path`: what git says about an index
/// entry at `path`. The path's shape is for [`validate_path`] to check.
#[must_use]
pub fn judge_path(path: &[u8]) -> Refusal {
    let mut refusal = Refusal::default();
    let mut rest = path;
    loop {
        let (name, tail) = split_first(rest);
        refusal = refusal.or(judge(name, tail.is_none()));
        match tail {
            Some(tail) => rest = tail,
            None => return refusal,
        }
    }
}

/// The two Windows rules for a name that starts here. Every spelling they
/// know starts with one of four bytes, so almost every name is done after
/// one comparison: an index writer asks this for each entry.
fn judge_at(name: &[u8], last: bool) -> Refusal {
    match name.first() {
        Some(b'.' | b'g' | b'G' | b'~') => {
            Refusal { every_entry: ntfs_dot_git(name), symlinks: ntfs_dot_gitmodules(name, last) }
        }
        _ => Refusal::default(),
    }
}

/// Git's `is_ntfs_dotgit`, for a name that ends where its component ends.
fn ntfs_dot_git(name: &[u8]) -> bool {
    let rest = match name {
        [b'.', g, i, t, rest @ ..] if [*g, *i, *t].eq_ignore_ascii_case(b"git") => rest,
        [g, i, t, b'~', b'1', rest @ ..] if [*g, *i, *t].eq_ignore_ascii_case(b"git") => rest,
        _ => return false,
    };
    for &byte in rest {
        match byte {
            b'\\' | b':' => return true,
            b'.' | b' ' => {}
            _ => return false,
        }
    }
    true
}

/// Git's `is_ntfs_dotgitmodules`. Git lets the name end at the end of the
/// whole path or at a `:`, not at a `/`: a directory matches only with a
/// `:`.
fn ntfs_dot_gitmodules(name: &[u8], last: bool) -> bool {
    let ends = |rest: &[u8]| {
        for &byte in rest {
            match byte {
                b':' => return true,
                b'.' | b' ' => {}
                _ => return false,
            }
        }
        last
    };
    if let [b'.', rest @ ..] = name
        && let Some((head, rest)) = rest.split_at_checked(10)
        && head.eq_ignore_ascii_case(b"gitmodules")
    {
        return ends(rest);
    }
    // The short name Windows makes first: six characters, `~`, 1 to 4.
    if let Some((head, rest)) = name.split_at_checked(8)
        && head[..6].eq_ignore_ascii_case(b"gitmod")
        && head[6] == b'~'
        && (b'1'..=b'4').contains(&head[7])
    {
        return ends(rest);
    }
    // The short name Windows falls back to: the start of `gi7eba`, `~`, a
    // digit from 1 to 9, then digits, eight characters in all.
    let mut at = 0;
    let mut saw_tilde = false;
    while at < 8 {
        let Some(&byte) = name.get(at) else {
            return false;
        };
        if saw_tilde {
            if !byte.is_ascii_digit() {
                return false;
            }
        } else if byte == b'~' {
            at += 1;
            if !matches!(name.get(at), Some(b'1'..=b'9')) {
                return false;
            }
            saw_tilde = true;
        } else if at >= 6 || !byte.eq_ignore_ascii_case(&b"gi7eba"[at]) {
            return false;
        }
        at += 1;
    }
    ends(&name[at..])
}

/// The longest target a symbolic link can have on Linux: `PATH_MAX - 1`
/// bytes. `symlink(2)` fails with `ENAMETOOLONG` beyond it.
pub const LINK_TARGET_MAX_LEN: usize = 4095;

/// Why the blob of a symbolic link entry has no link in a plain checkout.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LinkTargetError {
    /// The blob is empty. `symlink(2)` refuses an empty target, so a
    /// checkout leaves the path absent and git reports it as deleted.
    #[error("the link target is empty")]
    Empty,
    /// A NUL byte. A checkout makes a link to the bytes before it, so the
    /// link is shorter than the blob and git reports it as modified.
    #[error("NUL byte in a link target at offset {offset}")]
    Nul {
        /// Offset of the first NUL byte.
        offset: usize,
    },
    /// Longer than [`LINK_TARGET_MAX_LEN`]. A checkout cannot create the
    /// link and git reports the path as deleted.
    #[error("a link target of {len} bytes is longer than a link can hold")]
    TooLong {
        /// Length of the blob.
        len: usize,
    },
}

/// Checks the blob of a symbolic link entry: can a plain checkout on
/// Linux create a link whose target is exactly these bytes.
///
/// When it can, the link's `st_size` and the size git records in its
/// index are the blob's length, which is the size
/// [`crate::TreeEntryRef::new`] takes for a link. When it cannot, the
/// twin has no link, or a shorter one, that git reports as changed right
/// after the checkout, so the commit has no clean plain checkout to be
/// equal to. Whoever reads link blobs (ingest) must refuse it:
/// `TreeEntryRef::new` sees a size and no bytes.
///
/// The bound is that of Linux itself. A file system with a smaller one is
/// not covered.
pub fn validate_link_target(blob: &[u8]) -> Result<(), LinkTargetError> {
    if blob.is_empty() {
        return Err(LinkTargetError::Empty);
    }
    if blob.len() > LINK_TARGET_MAX_LEN {
        return Err(LinkTargetError::TooLong { len: blob.len() });
    }
    match blob.iter().position(|&byte| byte == 0) {
        Some(offset) => Err(LinkTargetError::Nul { offset }),
        None => Ok(()),
    }
}

/// Iterator over the components of a path. See [`components`].
#[derive(Debug, Clone)]
pub struct Components<'a> {
    /// `None` once the last component was returned.
    rest: Option<&'a [u8]>,
}

impl<'a> Iterator for Components<'a> {
    type Item = &'a [u8];

    fn next(&mut self) -> Option<&'a [u8]> {
        let rest = self.rest?;
        let (first, tail) = split_first(rest);
        self.rest = tail;
        Some(first)
    }
}

impl FusedIterator for Components<'_> {}

/// The components of `path`, front to back, without allocating.
///
/// The root (the empty path) has no components. For a valid path every
/// component is a valid name. An invalid path yields an empty slice for
/// each empty component, so `a//b` gives `a`, ``, `b`.
#[must_use]
pub fn components(path: &[u8]) -> Components<'_> {
    Components { rest: if path.is_empty() { None } else { Some(path) } }
}

/// Splits a path into its first component and the rest, if there is more.
///
/// `a/b/c` gives `(a, Some(b/c))`; `a` gives `(a, None)`.
fn split_first(path: &[u8]) -> (&[u8], Option<&[u8]>) {
    match path.iter().position(|&b| b == SEPARATOR) {
        Some(i) => (&path[..i], Some(&path[i + 1..])),
        None => (path, None),
    }
}

/// Splits a path into its parent directory and its last name.
///
/// `a/b/c` gives `(a/b, c)`; `a` gives `(, a)`: the parent of a top-level
/// entry is the root, the empty path.
#[must_use]
pub fn split_parent(path: &[u8]) -> (&[u8], &[u8]) {
    match path.iter().rposition(|&b| b == SEPARATOR) {
        Some(i) => (&path[..i], &path[i + 1..]),
        None => (&[], path),
    }
}

/// Appends `name` to the path in `buf`, adding a `/` unless `buf` is the
/// root. Reuse one buffer across a tree walk: push a name, descend, then
/// truncate back to the previous length.
pub fn push(buf: &mut Vec<u8>, name: &[u8]) {
    if !buf.is_empty() {
        buf.push(SEPARATOR);
    }
    buf.extend_from_slice(name);
}

/// The path of `name` inside the directory `dir`, as a new buffer. `dir`
/// may be the root. Prefer [`push`] in loops.
#[must_use]
pub fn join(dir: &[u8], name: &[u8]) -> Vec<u8> {
    let mut out = Vec::with_capacity(dir.len() + 1 + name.len());
    out.extend_from_slice(dir);
    push(&mut out, name);
    out
}

/// If `path` is the directory `dir` or lies inside it, returns the path
/// relative to `dir`: the empty path for `dir` itself.
///
/// The match is by whole components: `ab/c` is not inside `a`. Every path
/// is inside the root.
#[must_use]
pub fn strip_dir<'a>(path: &'a [u8], dir: &[u8]) -> Option<&'a [u8]> {
    if dir.is_empty() {
        return Some(path);
    }
    let rest = path.strip_prefix(dir)?;
    match rest.split_first() {
        None => Some(rest),
        Some((&SEPARATOR, inside)) => Some(inside),
        Some(_) => None,
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use std::ops::Range;

    use super::*;
    use crate::testing::{byte_string, config, valid_path};

    #[test]
    fn name_examples() {
        for good in [
            &b"a"[..],
            b"README.md",
            b"...",
            b".a",
            b"a b",
            b"\xff\xfe",
            b"\x01",
            // Close to `.git`, and refused by git only under `core.protectNTFS`.
            b"git",
            b".gi",
            b".gitx",
            b"..git",
            b".git.",
            b".git ",
            b"git~1",
            b".gitmodules",
        ] {
            assert_eq!(validate_name(good), Ok(()), "{good:?}");
        }
        for dot_git in [&b".git"[..], b".GIT", b".Git", b".gIt", b".giT"] {
            assert_eq!(validate_name(dot_git), Err(PathError::DotGit { offset: 0 }), "{dot_git:?}");
        }
        assert_eq!(validate_name(b""), Err(PathError::Empty));
        assert_eq!(validate_name(b"."), Err(PathError::DotComponent { offset: 0 }));
        assert_eq!(validate_name(b".."), Err(PathError::DotComponent { offset: 0 }));
        assert_eq!(validate_name(b"a/b"), Err(PathError::Separator { offset: 1 }));
        assert_eq!(validate_name(b"/"), Err(PathError::Separator { offset: 0 }));
        assert_eq!(validate_name(b"ab\0"), Err(PathError::Nul { offset: 2 }));
        assert_eq!(validate_name(b"\0/"), Err(PathError::Nul { offset: 0 }));
    }

    #[test]
    fn path_examples() {
        for good in [&b"a"[..], b"a/b", b"a/b/c.txt", b".../x", b"a/.b/..c", b"\xff/\x80"] {
            assert_eq!(validate_path(good), Ok(()), "{good:?}");
        }
        assert_eq!(validate_path(b""), Err(PathError::Empty));
        assert_eq!(validate_path(b"/a"), Err(PathError::EmptyComponent { offset: 0 }));
        assert_eq!(validate_path(b"a/"), Err(PathError::EmptyComponent { offset: 2 }));
        assert_eq!(validate_path(b"a//b"), Err(PathError::EmptyComponent { offset: 2 }));
        assert_eq!(validate_path(b"/"), Err(PathError::EmptyComponent { offset: 0 }));
        assert_eq!(validate_path(b"."), Err(PathError::DotComponent { offset: 0 }));
        assert_eq!(validate_path(b"a/./b"), Err(PathError::DotComponent { offset: 2 }));
        assert_eq!(validate_path(b"a/b/.."), Err(PathError::DotComponent { offset: 4 }));
        assert_eq!(validate_path(b"a/b\0c/d"), Err(PathError::Nul { offset: 3 }));
        assert_eq!(validate_path(b".git"), Err(PathError::DotGit { offset: 0 }));
        assert_eq!(validate_path(b".git/config"), Err(PathError::DotGit { offset: 0 }));
        assert_eq!(validate_path(b"sub/.GIT/config"), Err(PathError::DotGit { offset: 4 }));
        assert_eq!(validate_path(b"sub/.gIt"), Err(PathError::DotGit { offset: 4 }));
        for good in [&b"sub/.gitignore"[..], b".github/x", b"a/.git./b", b"git/.gi"] {
            assert_eq!(validate_path(good), Ok(()), "{good:?}");
        }
    }

    #[test]
    fn dot_gitmodules_in_any_case() {
        for name in [&b".gitmodules"[..], b".GITMODULES", b".gitModules"] {
            assert!(is_dot_gitmodules(name), "{name:?}");
        }
        for name in [&b"gitmodules"[..], b".gitmodule", b".gitmodules.", b".gitmodulesx", b".git"] {
            assert!(!is_dot_gitmodules(name), "{name:?}");
        }
    }

    const NOTHING: Refusal = Refusal { every_entry: false, symlinks: false };
    const EVERY_ENTRY: Refusal = Refusal { every_entry: true, symlinks: false };
    const SYMLINKS: Refusal = Refusal { every_entry: false, symlinks: true };

    /// What stock git answered for these names, in short. `tests/git.rs`
    /// asks the binary.
    #[test]
    fn judge_examples() {
        for name in [
            &b".git"[..],
            b".GIT",
            b".git ",
            b".git.",
            b".git. . ",
            b"git~1",
            b"GiT~1",
            b"git~1. ",
            b".git:stream",
            b".git .:x",
            b"git~1:x",
            b".git\\x",
            b"git~1\\",
            b"x\\.git",
            b"a\\b\\git~1 .",
            b"\\\\.git",
        ] {
            assert_eq!(judge(name, true), EVERY_ENTRY, "{name:?}");
            assert_eq!(judge(name, false), EVERY_ENTRY, "{name:?}");
        }
        for name in [
            &b".gitx"[..],
            b".git x",
            b".git.x",
            b".gi",
            b"git",
            b"git~",
            b"git~2",
            b"git~10",
            b".git~1",
            b"agit~1",
            b"x.git",
            b"..git",
            b"x\\.gitx",
            b".github",
            // Refused only with `core.protectHFS` on: a zero width joiner.
            b".g\xe2\x80\x8cit",
            // A `\` that starts the component separates nothing.
            b"\\.git",
            b"\\git~1",
            b"\\",
            b"",
            b".gitmodulesx",
            b".gitmodule",
            b"gitmodules",
            b"gitmod~5",
            b"gitmod~0",
            b"gitmod~1x",
            b"gi7eba~0",
            b"gi7ebb~1",
            b"gi7eba~1x",
            b"\\.gitmodules",
            b"~123456",
            b"~0234567",
            b"\xe7i7eba~1",
        ] {
            assert_eq!(judge(name, true), NOTHING, "{name:?}");
            assert_eq!(judge(name, false), NOTHING, "{name:?}");
        }
        // As the name of the link itself.
        for name in [
            &b".gitmodules"[..],
            b".GitModules",
            b".gitmodules ",
            b".gitmodules. .",
            b".gitmodules:x",
            b"gitmod~1",
            b"GITMOD~4",
            b"gitmod~3:x",
            b"gi7eba~1",
            b"gi7eb~10",
            b"~1234567",
            b"x\\.gitmodules",
            b"x\\gitmod~2",
        ] {
            assert_eq!(judge(name, true), SYMLINKS, "{name:?}");
        }
        // As a directory above the link: `.gitmodules` itself, or a
        // spelling that goes on with a `:`.
        for name in [&b".gitmodules"[..], b".GITMODULES", b".gitmodules:x", b"gitmod~1 :"] {
            assert_eq!(judge(name, false), SYMLINKS, "{name:?}");
        }
        for name in [&b".gitmodules "[..], b"gitmod~1", b"gi7eba~1", b"x\\.gitmodules"] {
            assert_eq!(judge(name, false), NOTHING, "{name:?}");
        }
    }

    /// The defects of review round 2: a link below a directory
    /// `.gitmodules`, and the names git's default settings refuse.
    #[test]
    fn judge_path_examples() {
        let refused = |path: &[u8], mode| judge_path(path).refuses(mode);
        for path in [&b".gitmodules/x"[..], b".GitModules/deep/er/x", b"sub/.gitmodules/x"] {
            assert!(refused(path, Mode::Symlink), "{path:?}");
            assert!(!refused(path, Mode::Regular), "{path:?}");
            assert!(!refused(path, Mode::Gitlink), "{path:?}");
        }
        assert!(!refused(b".gitmodulesx/x", Mode::Symlink));
        assert!(!refused(b"sub/.gitmodules", Mode::Regular));
        assert!(refused(b"sub/.gitmodules", Mode::Symlink));
        for path in [
            &b"git~1"[..],
            b"GIT~1/config",
            b".git.",
            b".git ",
            b"sub/.git . ./x",
            b".git:stream",
            b"a\\.git",
            b"a\\git~1\\x",
            b".git/config",
            b"sub/.GIT",
        ] {
            for mode in Mode::ALL {
                assert!(refused(path, mode), "{path:?} as {mode:?}");
            }
        }
        for path in [&b"ok"[..], b"git~2", b"sub/.gitx/y", b".github/workflows/ci.yml"] {
            for mode in Mode::ALL {
                assert!(!refused(path, mode), "{path:?} as {mode:?}");
            }
        }
        assert_eq!(judge_path(b""), NOTHING);
        assert_eq!(
            NOTHING.or(SYMLINKS).or(EVERY_ENTRY),
            Refusal { every_entry: true, symlinks: true }
        );
    }

    #[test]
    fn link_target_examples() {
        assert_eq!(validate_link_target(b"a"), Ok(()));
        assert_eq!(validate_link_target(b"../some dir/\xff"), Ok(()));
        assert_eq!(validate_link_target(b""), Err(LinkTargetError::Empty));
        assert_eq!(validate_link_target(b"abc\0def"), Err(LinkTargetError::Nul { offset: 3 }));
        assert_eq!(validate_link_target(b"\0"), Err(LinkTargetError::Nul { offset: 0 }));
        let longest = vec![b'a'; LINK_TARGET_MAX_LEN];
        assert_eq!(validate_link_target(&longest), Ok(()));
        let too_long = vec![b'a'; LINK_TARGET_MAX_LEN + 1];
        assert_eq!(validate_link_target(&too_long), Err(LinkTargetError::TooLong { len: 4096 }));
    }

    #[test]
    fn split_and_join_examples() {
        assert_eq!(split_parent(b"a/b/c"), (&b"a/b"[..], &b"c"[..]));
        assert_eq!(split_parent(b"a"), (&b""[..], &b"a"[..]));
        assert_eq!(split_first(b"a/b/c"), (&b"a"[..], Some(&b"b/c"[..])));
        assert_eq!(split_first(b"a"), (&b"a"[..], None));
        assert_eq!(join(b"", b"a"), b"a");
        assert_eq!(join(b"a/b", b"c"), b"a/b/c");
        let parts: Vec<&[u8]> = components(b"a/bb/c").collect();
        assert_eq!(parts, [&b"a"[..], b"bb", b"c"]);
        assert_eq!(components(b"").count(), 0);
        let empty: Vec<&[u8]> = components(b"a//b").collect();
        assert_eq!(empty, [&b"a"[..], b"", b"b"]);

        // The iterator stays finished.
        let mut walk = components(b"a/bb/c");
        assert_eq!(walk.by_ref().count(), 3);
        assert_eq!(walk.next(), None);
        assert_eq!(walk.next(), None);
    }

    #[test]
    fn strip_dir_examples() {
        assert_eq!(strip_dir(b"a/b/c", b"a"), Some(&b"b/c"[..]));
        assert_eq!(strip_dir(b"a/b/c", b"a/b"), Some(&b"c"[..]));
        assert_eq!(strip_dir(b"a/b", b"a/b"), Some(&b""[..]));
        assert_eq!(strip_dir(b"a/b", b""), Some(&b"a/b"[..]));
        assert_eq!(strip_dir(b"ab/c", b"a"), None);
        assert_eq!(strip_dir(b"a", b"a/b"), None);
        assert_eq!(strip_dir(b"b/a", b"a"), None);
    }

    /// Every spelling of `.git` that differs only in letter case.
    const DOT_GIT_SPELLINGS: [&[u8]; 8] =
        [b".git", b".giT", b".gIt", b".gIT", b".Git", b".GiT", b".GIt", b".GIT"];

    /// The rules of [`validate_name`], written the slow and obvious way.
    fn model_name_is_valid(name: &[u8]) -> bool {
        !name.is_empty()
            && !name.contains(&0)
            && !name.contains(&b'/')
            && name != b"."
            && name != b".."
            && !DOT_GIT_SPELLINGS.contains(&name)
    }

    /// The rules of [`validate_path`], written the slow and obvious way.
    fn model_path_is_valid(path: &[u8]) -> bool {
        !path.is_empty() && path.split(|&b| b == b'/').all(model_name_is_valid)
    }

    /// Git's C code reads a NUL-terminated string: the byte at `at`, or
    /// NUL past the end.
    fn c_char(path: &[u8], at: usize) -> u8 {
        path.get(at).copied().unwrap_or(0)
    }

    /// `is_ntfs_dotgit` of git's `path.c`, transcribed statement by
    /// statement, for the string that starts at `at`.
    fn c_is_ntfs_dotgit(path: &[u8], mut at: usize) -> bool {
        let mut next = || {
            at += 1;
            c_char(path, at - 1)
        };
        let c = next();
        if c == b'.' {
            for letter in *b"git" {
                if !next().eq_ignore_ascii_case(&letter) {
                    return false;
                }
            }
        } else if c == b'g' || c == b'G' {
            for letter in *b"it" {
                if !next().eq_ignore_ascii_case(&letter) {
                    return false;
                }
            }
            if next() != b'~' || next() != b'1' {
                return false;
            }
        } else {
            return false;
        }
        loop {
            let c = next();
            if c == 0 || c == b'\\' || c == b'/' || c == b':' {
                return true;
            }
            if c != b'.' && c != b' ' {
                return false;
            }
        }
    }

    /// `is_ntfs_dot_generic` of git's `path.c` for `.gitmodules`,
    /// transcribed, for the string that starts at `start`.
    fn c_is_ntfs_dotgitmodules(path: &[u8], start: usize) -> bool {
        let name = |i: usize| c_char(path, start + i);
        let only_spaces_and_periods = |mut i: usize| loop {
            let c = name(i);
            i += 1;
            if c == 0 || c == b':' {
                return true;
            }
            if c != b' ' && c != b'.' {
                return false;
            }
        };
        let starts_with = |from: usize, word: &[u8]| {
            word.iter().enumerate().all(|(i, letter)| name(from + i).eq_ignore_ascii_case(letter))
        };
        if name(0) == b'.' && starts_with(1, b"gitmodules") {
            return only_spaces_and_periods(11);
        }
        if starts_with(0, b"gitmod") && name(6) == b'~' && (b'1'..=b'4').contains(&name(7)) {
            return only_spaces_and_periods(8);
        }
        let mut saw_tilde = false;
        let mut i = 0;
        while i < 8 {
            if name(i) == 0 {
                return false;
            } else if saw_tilde {
                if !name(i).is_ascii_digit() {
                    return false;
                }
            } else if name(i) == b'~' {
                i += 1;
                if !(b'1'..=b'9').contains(&name(i)) {
                    return false;
                }
                saw_tilde = true;
            } else if i >= 6 || name(i) & 0x80 != 0 || name(i).to_ascii_lowercase() != b"gi7eba"[i]
            {
                return false;
            }
            i += 1;
        }
        only_spaces_and_periods(i)
    }

    /// `verify_dotfile` of git's `read-cache.c`, transcribed, for the
    /// string after a leading `.` that starts at `start`.
    fn c_verify_dotfile(path: &[u8], start: usize, symlink: bool) -> bool {
        let rest = |i: usize| c_char(path, start + i);
        let ends = |c: u8| c == 0 || c == b'/';
        if ends(rest(0)) {
            return false;
        }
        match rest(0) {
            b'g' | b'G' => {
                if !rest(1).eq_ignore_ascii_case(&b'i') || !rest(2).eq_ignore_ascii_case(&b't') {
                    return true;
                }
                if ends(rest(3)) {
                    return false;
                }
                let modules =
                    b"modules".iter().enumerate().all(|(i, l)| rest(3 + i).eq_ignore_ascii_case(l));
                if symlink && modules && ends(rest(10)) {
                    return false;
                }
            }
            b'.' if ends(rest(1)) => return false,
            _ => {}
        }
        true
    }

    /// `verify_path` of git's `read-cache.c`, transcribed, with
    /// `protect_ntfs` on and `protect_hfs` off, on a system whose only
    /// directory separator is `/`, for a mode that is not a directory.
    fn c_verify_path(path: &[u8], symlink: bool) -> bool {
        let ntfs_refuses = |at: usize| {
            c_is_ntfs_dotgit(path, at) || (symlink && c_is_ntfs_dotgitmodules(path, at))
        };
        let mut at = 0;
        let mut c = 0;
        // The C function enters its loop at the label `inside`.
        let mut inside = true;
        loop {
            if !inside && c == 0 {
                return true;
            }
            if inside || c == b'/' {
                inside = false;
                if ntfs_refuses(at) {
                    return false;
                }
                c = c_char(path, at);
                at += 1;
                if (c == b'.' && !c_verify_dotfile(path, at, symlink)) || c == b'/' || c == 0 {
                    return false;
                }
            } else if c == b'\\' && ntfs_refuses(at) {
                return false;
            }
            c = c_char(path, at);
            at += 1;
        }
    }

    /// Paths made of the pieces git's rules look for, so that the
    /// spellings they know are common.
    fn git_like_path() -> impl Strategy<Value = Vec<u8>> {
        let pieces: Vec<&[u8]> = vec![
            b".git",
            b".GIT",
            b"git~1",
            b"GiT~1",
            b".gitmodules",
            b".GitModules",
            b"gitmod~1",
            b"GITMOD~4",
            b"gitmod~5",
            b"gi7eba~1",
            b"gi7eb~10",
            b"gi7~1234",
            b"~1234567",
            b"modules",
            b"git",
            b"gi",
            b"7eba",
            b".",
            b"..",
            b" ",
            b":",
            b"\\",
            b"/",
            b"/",
            b"/",
            b"~",
            b"1",
            b"0",
            b"9",
            b"x",
            b"a",
            b"\xe7",
            b"\xff",
        ];
        proptest::collection::vec(proptest::sample::select(pieces), 0..7)
            .prop_map(|pieces| pieces.concat())
    }

    /// Byte strings over the letters of `.git`, in both cases, and `/`.
    fn dot_git_like(len: Range<usize>) -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(proptest::sample::select(b".gitGIT/".to_vec()), len)
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn validate_name_matches_the_model(name in byte_string(0..6)) {
            prop_assert_eq!(validate_name(&name).is_ok(), model_name_is_valid(&name));
        }

        /// The same on names and paths made of the letters of `.git`,
        /// which the general generator almost never spells.
        #[test]
        fn validation_matches_the_model_around_dot_git(bytes in dot_git_like(0..10)) {
            prop_assert_eq!(validate_path(&bytes).is_ok(), model_path_is_valid(&bytes));
            for name in bytes.split(|&b| b == b'/') {
                prop_assert_eq!(validate_name(name).is_ok(), model_name_is_valid(name));
            }
        }

        /// The three checks an index entry's path must pass, against
        /// git's own `verify_path`, transcribed from its source.
        #[test]
        fn judge_matches_git_s_verify_path(path in git_like_path()) {
            for mode in [Mode::Regular, Mode::Executable, Mode::Gitlink, Mode::Symlink] {
                let accepted = validate_path(&path).is_ok() && !judge_path(&path).refuses(mode);
                prop_assert_eq!(
                    accepted,
                    c_verify_path(&path, mode == Mode::Symlink),
                    "{:?} as {:?}", String::from_utf8_lossy(&path), mode
                );
            }
            // A walk that keeps the `or` of its directories gives the
            // same answer as the whole path.
            let (dir, name) = split_parent(&path);
            let below = components(dir).fold(Refusal::default(), |r, n| r.or(judge(n, false)));
            prop_assert_eq!(below.or(judge(name, true)), judge_path(&path));
        }

        /// The same on arbitrary bytes, where the shape rules decide.
        #[test]
        fn judge_matches_git_s_verify_path_on_any_bytes(bytes in byte_string(0..12)) {
            let path: Vec<u8> = bytes.into_iter().filter(|&b| b != 0).collect();
            for mode in [Mode::Regular, Mode::Symlink] {
                let accepted = validate_path(&path).is_ok() && !judge_path(&path).refuses(mode);
                prop_assert_eq!(accepted, c_verify_path(&path, mode == Mode::Symlink));
            }
        }

        #[test]
        fn link_targets_match_the_model(blob in byte_string(0..6), pad in 0usize..3) {
            let mut blob = blob;
            // Some blobs around the length bound.
            if pad == 2 {
                blob.resize(LINK_TARGET_MAX_LEN - 2 + blob.len(), b'a');
            }
            let fits = !blob.is_empty() && !blob.contains(&0) && blob.len() <= 4095;
            prop_assert_eq!(validate_link_target(&blob).is_ok(), fits);
        }

        #[test]
        fn validate_path_matches_the_model(path in byte_string(0..12)) {
            prop_assert_eq!(validate_path(&path).is_ok(), model_path_is_valid(&path));
        }

        /// A single name is a valid path exactly when it is a valid name.
        #[test]
        fn a_name_is_a_one_component_path(bytes in byte_string(0..6)) {
            let name: Vec<u8> = bytes.into_iter().filter(|&b| b != b'/').collect();
            prop_assert_eq!(validate_name(&name).is_ok(), validate_path(&name).is_ok());
        }

        /// The reported offset points at the defect.
        #[test]
        fn error_offsets_point_at_the_defect(path in byte_string(1..12)) {
            match validate_path(&path) {
                Ok(()) | Err(PathError::Empty | PathError::Separator { .. }) => {}
                Err(PathError::Nul { offset }) => prop_assert_eq!(path[offset], 0),
                Err(PathError::EmptyComponent { offset }) => {
                    prop_assert!(offset == path.len() || path[offset] == b'/');
                    prop_assert!(offset == 0 || path[offset - 1] == b'/');
                }
                Err(PathError::DotComponent { offset }) => {
                    prop_assert!(offset == 0 || path[offset - 1] == b'/');
                    let name = path[offset..].split(|&b| b == b'/').next().unwrap();
                    prop_assert!(name == b"." || name == b"..");
                }
                Err(PathError::DotGit { offset }) => {
                    prop_assert!(offset == 0 || path[offset - 1] == b'/');
                    let name = path[offset..].split(|&b| b == b'/').next().unwrap();
                    prop_assert!(name.eq_ignore_ascii_case(b".git"));
                }
            }
        }

        #[test]
        fn components_match_split(path in byte_string(0..12)) {
            let got: Vec<&[u8]> = components(&path).collect();
            let want: Vec<&[u8]> =
                if path.is_empty() { Vec::new() } else { path.split(|&b| b == b'/').collect() };
            prop_assert_eq!(got, want);
        }

        /// Pushing the components back together rebuilds a valid path, and
        /// every component of a valid path is a valid name.
        #[test]
        fn components_and_push_are_inverse(path in valid_path()) {
            prop_assert_eq!(validate_path(&path), Ok(()));
            let mut rebuilt = Vec::new();
            for name in components(&path) {
                prop_assert_eq!(validate_name(name), Ok(()));
                push(&mut rebuilt, name);
            }
            prop_assert_eq!(&rebuilt, &path);
        }

        #[test]
        fn split_parent_and_join_are_inverse(path in valid_path()) {
            let (dir, name) = split_parent(&path);
            prop_assert_eq!(validate_name(name), Ok(()));
            prop_assert!(dir.is_empty() || validate_path(dir).is_ok());
            prop_assert_eq!(join(dir, name), path.clone());
            prop_assert_eq!(strip_dir(&path, dir), Some(name));
            prop_assert_eq!(components(&path).last(), Some(name));
        }

        #[test]
        fn split_first_and_join_are_inverse(path in valid_path()) {
            let (first, rest) = split_first(&path);
            prop_assert_eq!(validate_name(first), Ok(()));
            match rest {
                Some(rest) => {
                    prop_assert_eq!(validate_path(rest), Ok(()));
                    let mut rebuilt = first.to_vec();
                    rebuilt.push(b'/');
                    rebuilt.extend_from_slice(rest);
                    prop_assert_eq!(rebuilt, path.clone());
                    prop_assert_eq!(strip_dir(&path, first), Some(rest));
                }
                None => prop_assert_eq!(first, &path[..]),
            }
        }

        /// `strip_dir` agrees with a model that compares component lists.
        #[test]
        fn strip_dir_matches_the_model(path in valid_path(), dir in valid_path()) {
            let p: Vec<&[u8]> = components(&path).collect();
            let d: Vec<&[u8]> = components(&dir).collect();
            let want = p.starts_with(&d).then(|| p[d.len()..].join(&b'/'));
            prop_assert_eq!(strip_dir(&path, &dir).map(<[u8]>::to_vec), want);
        }

        /// Joining two valid paths gives a valid path that is inside the first.
        #[test]
        fn join_stays_valid(dir in valid_path(), name in valid_path()) {
            let joined = join(&dir, &name);
            prop_assert_eq!(validate_path(&joined), Ok(()));
            prop_assert_eq!(strip_dir(&joined, &dir), Some(&name[..]));
        }
    }
}
