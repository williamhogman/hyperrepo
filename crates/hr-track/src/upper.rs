//! The overlay upper, as change tracking sees it.
//!
//! How overlayfs represents changes in an upper directory
//! (overlay-erofs summary, "Upper representation"):
//!
//! - a new or copied-up file, symlink or directory is itself;
//! - a deleted lower name is a whiteout: a character device 0:0, or a
//!   zero-size file with the `overlay.whiteout` attribute;
//! - a directory that replaces a lower one carries `overlay.opaque`;
//! - a renamed lower directory carries `overlay.redirect` and has no
//!   children of its own for what was not changed.
//!
//! The attributes are `trusted.overlay.*` in the privileged tier, which
//! only root can read, and `user.overlay.*` in the rootless tier.

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::os::unix::ffi::OsStringExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::{Path, PathBuf};

use crate::TrackError;

/// The name of git's per-directory ignore file. A walk visits it before
/// its siblings.
const GITIGNORE: &[u8] = b".gitignore";

/// The order of two sibling names in a walk: `.gitignore` first, then
/// byte order.
fn sibling_order(a: &[u8], b: &[u8]) -> Ordering {
    (a != GITIGNORE, a).cmp(&(b != GITIGNORE, b))
}

/// What an upper entry is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum UpperKind {
    /// A directory.
    Directory,
    /// A regular file.
    File,
    /// A symbolic link.
    Symlink,
    /// A whiteout: the name is deleted.
    Whiteout,
    /// Anything else (a socket, a FIFO, a device): reported like a file.
    Other,
}

/// One entry of an upper.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UpperEntry<'a> {
    /// The path below the upper root, without a leading `/`.
    pub path: &'a [u8],
    /// What it is.
    pub kind: UpperKind,
    /// Its change time, nanoseconds since the Unix epoch. For a
    /// directory, the kernel sets it whenever an entry is added to or
    /// removed from it.
    pub ctime_ns: u64,
    /// A directory with `overlay.opaque`: nothing of the lower shows
    /// through.
    pub opaque: bool,
    /// A directory with `overlay.redirect`: the attribute's value, which
    /// names the lower directory it merges with. Absolute values start
    /// with `/` and are relative to the lower root; others are relative
    /// to the lower path of the parent.
    pub redirect: Option<&'a [u8]>,
}

/// What a walk does after an entry.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Walk {
    /// Continue; descend into a directory.
    Continue,
    /// Do not descend into this directory.
    SkipChildren,
    /// End the walk.
    Stop,
}

/// An overlay upper.
pub trait UpperView {
    /// The change time of the upper's root directory.
    fn root_ctime_ns(&self) -> Result<u64, TrackError>;

    /// Visit every entry below the root, depth first, a directory before
    /// its children. Siblings come in byte order of their names, except
    /// that an entry named `.gitignore` comes before its siblings: what
    /// decides ignore results in a directory is known before anything
    /// below that directory is visited (`rules::answer` hashes it into
    /// the inputs of a verdict). The root itself is not visited.
    fn walk(&self, visit: &mut dyn FnMut(&UpperEntry<'_>) -> Walk) -> Result<(), TrackError>;
}

/// The directories of the snapshot below the upper: what a redirected
/// upper directory merges with (rule 3). The agent implements it over the
/// tree store.
pub trait BaseDirs {
    /// Call `visit` with the path, relative to `base_dir`, of every
    /// directory strictly below `base_dir` in the snapshot. An absent
    /// `base_dir` visits nothing.
    fn subdirectories(
        &self,
        base_dir: &[u8],
        visit: &mut dyn FnMut(&[u8]),
    ) -> Result<(), TrackError>;
}

/// The directories of a snapshot, as a list: the fake for the model and
/// the property tests.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemBase {
    /// Every directory path of the snapshot, without a leading or
    /// trailing `/`.
    pub directories: Vec<Vec<u8>>,
}

impl BaseDirs for MemBase {
    fn subdirectories(
        &self,
        base_dir: &[u8],
        visit: &mut dyn FnMut(&[u8]),
    ) -> Result<(), TrackError> {
        for directory in &self.directories {
            let below = if base_dir.is_empty() {
                Some(directory.as_slice())
            } else {
                directory.strip_prefix(base_dir).and_then(|rest| rest.strip_prefix(b"/"))
            };
            if let Some(relative) = below.filter(|relative| !relative.is_empty()) {
                visit(relative);
            }
        }
        Ok(())
    }
}

/// Reads overlay attributes of one entry. The seam between the portable
/// directory reader and `lgetxattr(2)`.
pub trait OverlayXattrs {
    /// `overlay.opaque` is `y`.
    fn opaque(&self, path: &Path) -> std::io::Result<bool>;

    /// The value of `overlay.redirect`, if set.
    fn redirect(&self, path: &Path) -> std::io::Result<Option<Vec<u8>>>;

    /// `overlay.whiteout` is set (the attribute form of a whiteout).
    fn whiteout(&self, path: &Path) -> std::io::Result<bool>;
}

/// No attributes: for uppers on a file system without them, in tests.
#[derive(Debug, Clone, Copy, Default)]
pub struct NoXattrs;

impl OverlayXattrs for NoXattrs {
    fn opaque(&self, _path: &Path) -> std::io::Result<bool> {
        Ok(false)
    }

    fn redirect(&self, _path: &Path) -> std::io::Result<Option<Vec<u8>>> {
        Ok(None)
    }

    fn whiteout(&self, _path: &Path) -> std::io::Result<bool> {
        Ok(false)
    }
}

/// A real upper directory, read with plain system calls. A walk of 10
/// dirty paths takes about 3 ms and of 50,000 about 123 to 146 ms
/// (overlay-erofs summary); the walk never follows a symlink and never
/// leaves the upper's file system.
#[derive(Debug)]
pub struct DirUpper<X: OverlayXattrs> {
    root: PathBuf,
    xattrs: X,
}

impl<X: OverlayXattrs> DirUpper<X> {
    /// A reader of the upper at `root`.
    pub fn new(root: &Path, xattrs: X) -> DirUpper<X> {
        DirUpper { root: root.to_path_buf(), xattrs }
    }

    /// The upper's root.
    pub fn root(&self) -> &Path {
        &self.root
    }

    /// The attribute reader.
    pub fn xattrs(&self) -> &X {
        &self.xattrs
    }
}

impl<X: OverlayXattrs> DirUpper<X> {
    fn error(path: &Path, source: io::Error) -> TrackError {
        TrackError::Upper { path: path.display().to_string(), source }
    }

    /// Visit the entries of one directory. `absolute` and `relative`
    /// name it and are restored before the return. `Ok(false)` ends the
    /// walk.
    fn walk_directory(
        &self,
        absolute: &mut PathBuf,
        relative: &mut Vec<u8>,
        device: u64,
        visit: &mut dyn FnMut(&UpperEntry<'_>) -> Walk,
    ) -> Result<bool, TrackError> {
        let reader = match fs::read_dir(&*absolute) {
            Ok(reader) => reader,
            // Deleted since its parent was read: the deletion changed the
            // parent after the cookie was touched, so the next answer
            // reports it.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(Self::error(absolute, error)),
        };
        let mut names = Vec::new();
        for entry in reader {
            let entry = entry.map_err(|error| Self::error(absolute, error))?;
            names.push(entry.file_name().into_vec());
        }
        names.sort_unstable_by(|a, b| sibling_order(a, b));

        let relative_len = relative.len();
        for name in names {
            if relative_len != 0 {
                relative.push(b'/');
            }
            relative.extend_from_slice(&name);
            absolute.push(OsString::from_vec(name));
            let proceed = self.visit_entry(absolute, relative, device, visit);
            absolute.pop();
            relative.truncate(relative_len);
            if !proceed? {
                return Ok(false);
            }
        }
        Ok(true)
    }

    fn visit_entry(
        &self,
        absolute: &mut PathBuf,
        relative: &mut Vec<u8>,
        device: u64,
        visit: &mut dyn FnMut(&UpperEntry<'_>) -> Walk,
    ) -> Result<bool, TrackError> {
        let meta = match fs::symlink_metadata(&*absolute) {
            Ok(meta) => meta,
            // Deleted since the directory was read; see `walk_directory`.
            Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(true),
            Err(error) => return Err(Self::error(absolute, error)),
        };
        let failed = |error: io::Error| Self::error(absolute, error);
        let file_type = meta.file_type();
        let mut opaque = false;
        let mut redirect = None;
        let kind = if file_type.is_dir() {
            opaque = self.xattrs.opaque(absolute).map_err(failed)?;
            redirect = self.xattrs.redirect(absolute).map_err(failed)?;
            UpperKind::Directory
        } else if file_type.is_symlink() {
            UpperKind::Symlink
        } else if file_type.is_file() {
            if meta.size() == 0 && self.xattrs.whiteout(absolute).map_err(failed)? {
                UpperKind::Whiteout
            } else {
                UpperKind::File
            }
        } else if file_type.is_char_device() && meta.rdev() == 0 {
            UpperKind::Whiteout
        } else {
            UpperKind::Other
        };
        let entry = UpperEntry {
            path: relative,
            kind,
            ctime_ns: ctime_ns(&meta),
            opaque,
            redirect: redirect.as_deref(),
        };
        match visit(&entry) {
            Walk::Stop => return Ok(false),
            Walk::SkipChildren => return Ok(true),
            Walk::Continue => {}
        }
        if kind != UpperKind::Directory {
            return Ok(true);
        }
        if meta.dev() != device {
            return Err(TrackError::Unsupported {
                path: absolute.display().to_string(),
                detail: "a directory of another file system inside the upper".to_owned(),
            });
        }
        self.walk_directory(absolute, relative, device, visit)
    }
}

/// The change time of a file in nanoseconds since the Unix epoch; zero
/// for a time before it.
fn ctime_ns(meta: &fs::Metadata) -> u64 {
    let seconds = u64::try_from(meta.ctime()).unwrap_or(0);
    let nanos = u64::try_from(meta.ctime_nsec()).unwrap_or(0);
    seconds.saturating_mul(1_000_000_000).saturating_add(nanos)
}

impl<X: OverlayXattrs> UpperView for DirUpper<X> {
    fn root_ctime_ns(&self) -> Result<u64, TrackError> {
        let meta = fs::symlink_metadata(&self.root).map_err(|e| Self::error(&self.root, e))?;
        Ok(ctime_ns(&meta))
    }

    fn walk(&self, visit: &mut dyn FnMut(&UpperEntry<'_>) -> Walk) -> Result<(), TrackError> {
        let meta = fs::symlink_metadata(&self.root).map_err(|e| Self::error(&self.root, e))?;
        if !meta.file_type().is_dir() {
            return Err(Self::error(&self.root, io::Error::from(io::ErrorKind::NotADirectory)));
        }
        let mut absolute = self.root.clone();
        let mut relative = Vec::new();
        self.walk_directory(&mut absolute, &mut relative, meta.dev(), visit).map(|_| ())
    }
}

/// Overlay attributes through `lgetxattr(2)`.
#[cfg(target_os = "linux")]
// The one place of this crate that calls the kernel directly: std has no
// extended attribute call.
#[allow(unsafe_code)]
pub mod linux {
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::unix::ffi::OsStrExt;
    use std::path::Path;

    use super::OverlayXattrs;

    /// Which attribute namespace the overlay uses.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub enum XattrNamespace {
        /// `trusted.overlay.*`: the privileged tier. Reading needs
        /// `CAP_SYS_ADMIN`; without it the attributes read as absent,
        /// which would under-report. The agent checks its capability at
        /// start ([`KernelXattrs::check_readable`]).
        Trusted,
        /// `user.overlay.*`: the rootless tier (`userxattr`).
        User,
    }

    /// The bit of `CAP_SYS_ADMIN` in a capability set.
    const CAP_SYS_ADMIN_BIT: u32 = 21;

    /// The longest attribute value read: a redirect is a path.
    const VALUE_MAX: usize = 4096;

    /// Reads overlay attributes from the file system.
    #[derive(Debug, Clone, Copy)]
    pub struct KernelXattrs {
        namespace: XattrNamespace,
    }

    impl KernelXattrs {
        /// A reader for one namespace.
        #[must_use]
        pub fn new(namespace: XattrNamespace) -> KernelXattrs {
            KernelXattrs { namespace }
        }

        /// The namespace read.
        #[must_use]
        pub fn namespace(&self) -> XattrNamespace {
            self.namespace
        }

        /// Whether this process can read the namespace at all. The kernel
        /// answers "no such attribute" for a `trusted.*` attribute read
        /// without `CAP_SYS_ADMIN`, so a reader without it would see no
        /// opaque and no redirected directory and never know. `Err` with
        /// `PermissionDenied` then.
        pub fn check_readable(&self) -> io::Result<()> {
            if self.namespace == XattrNamespace::User {
                return Ok(());
            }
            let status = std::fs::read_to_string("/proc/self/status")?;
            let effective = status
                .lines()
                .find_map(|line| line.strip_prefix("CapEff:"))
                .and_then(|hex| u64::from_str_radix(hex.trim(), 16).ok())
                .ok_or_else(|| io::Error::other("no CapEff line in /proc/self/status"))?;
            if effective & (1 << CAP_SYS_ADMIN_BIT) == 0 {
                return Err(io::Error::new(
                    io::ErrorKind::PermissionDenied,
                    "trusted.overlay attributes need CAP_SYS_ADMIN",
                ));
            }
            Ok(())
        }

        fn name(&self, attribute: Attribute) -> &'static CStr {
            match (self.namespace, attribute) {
                (XattrNamespace::Trusted, Attribute::Opaque) => c"trusted.overlay.opaque",
                (XattrNamespace::Trusted, Attribute::Redirect) => c"trusted.overlay.redirect",
                (XattrNamespace::Trusted, Attribute::Whiteout) => c"trusted.overlay.whiteout",
                (XattrNamespace::User, Attribute::Opaque) => c"user.overlay.opaque",
                (XattrNamespace::User, Attribute::Redirect) => c"user.overlay.redirect",
                (XattrNamespace::User, Attribute::Whiteout) => c"user.overlay.whiteout",
            }
        }

        /// The value of one attribute of `path` itself (a symlink is not
        /// followed), or `None` when it is not set.
        fn get(&self, path: &Path, attribute: Attribute) -> io::Result<Option<Vec<u8>>> {
            let path = CString::new(path.as_os_str().as_bytes())
                .map_err(|_| io::Error::from(io::ErrorKind::InvalidInput))?;
            let name = self.name(attribute);
            let mut value = vec![0u8; 256];
            loop {
                // SAFETY: `path` and `name` are NUL-terminated strings that
                // live across the call, and `value` is a writable buffer of
                // exactly the length passed.
                let read = unsafe {
                    libc::lgetxattr(
                        path.as_ptr(),
                        name.as_ptr(),
                        value.as_mut_ptr().cast::<libc::c_void>(),
                        value.len(),
                    )
                };
                if let Ok(length) = usize::try_from(read) {
                    value.truncate(length);
                    return Ok(Some(value));
                }
                let error = io::Error::last_os_error();
                match error.raw_os_error() {
                    Some(libc::ENODATA) => return Ok(None),
                    Some(libc::ERANGE) if value.len() < VALUE_MAX => value.resize(VALUE_MAX, 0),
                    _ => return Err(error),
                }
            }
        }
    }

    #[derive(Clone, Copy)]
    enum Attribute {
        Opaque,
        Redirect,
        Whiteout,
    }

    impl OverlayXattrs for KernelXattrs {
        fn opaque(&self, path: &Path) -> io::Result<bool> {
            match self.get(path, Attribute::Opaque)?.as_deref() {
                // `x` marks a directory that holds attribute-form
                // whiteouts; the lower still shows through it.
                None | Some(b"x") => Ok(false),
                Some(b"y") => Ok(true),
                Some(_) => Err(io::Error::new(
                    io::ErrorKind::InvalidData,
                    "overlay.opaque has a value this release does not know",
                )),
            }
        }

        fn redirect(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
            match self.get(path, Attribute::Redirect)? {
                Some(value) if value.is_empty() => {
                    Err(io::Error::new(io::ErrorKind::InvalidData, "overlay.redirect is empty"))
                }
                value => Ok(value),
            }
        }

        fn whiteout(&self, path: &Path) -> io::Result<bool> {
            Ok(self.get(path, Attribute::Whiteout)?.is_some())
        }
    }
}

/// One entry of a [`MemUpper`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MemEntry {
    /// What it is.
    pub kind: UpperKind,
    /// Its change time.
    pub ctime_ns: u64,
    /// `overlay.opaque`.
    pub opaque: bool,
    /// `overlay.redirect`.
    pub redirect: Option<Vec<u8>>,
}

/// An upper in memory: the fake for the model and the property tests. A
/// test mutates `entries` directly, as the kernel would mutate a
/// directory, including the change times of parents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MemUpper {
    /// Change time of the root.
    pub root_ctime_ns: u64,
    /// Every entry by path. The byte order of full paths is not the walk
    /// order; [`UpperView::walk`] sorts siblings by name.
    pub entries: BTreeMap<Vec<u8>, MemEntry>,
}

impl UpperView for MemUpper {
    fn root_ctime_ns(&self) -> Result<u64, TrackError> {
        Ok(self.root_ctime_ns)
    }

    fn walk(&self, visit: &mut dyn FnMut(&UpperEntry<'_>) -> Walk) -> Result<(), TrackError> {
        type Child<'a> = (&'a [u8], &'a [u8], &'a MemEntry);
        let mut children: BTreeMap<&[u8], Vec<Child<'_>>> = BTreeMap::new();
        for (path, entry) in &self.entries {
            let (parent, name) = match path.iter().rposition(|byte| *byte == b'/') {
                Some(slash) => (&path[..slash], &path[slash + 1..]),
                None => (&path[..0], path.as_slice()),
            };
            children.entry(parent).or_default().push((name, path, entry));
        }
        for (parent, list) in &mut children {
            let is_directory = parent.is_empty()
                || self.entries.get(*parent).is_some_and(|e| e.kind == UpperKind::Directory);
            if !is_directory {
                return Err(TrackError::Unsupported {
                    path: String::from_utf8_lossy(parent).into_owned(),
                    detail: "an entry of the memory upper has no parent directory".to_owned(),
                });
            }
            list.sort_unstable_by(|a, b| sibling_order(a.0, b.0));
        }
        let level = |parent: &[u8]| children.get(parent).map_or(&[][..], Vec::as_slice).iter();
        let mut stack = vec![level(b"")];
        while let Some(siblings) = stack.last_mut() {
            let Some((_, path, entry)) = siblings.next() else {
                stack.pop();
                continue;
            };
            let seen = UpperEntry {
                path,
                kind: entry.kind,
                ctime_ns: entry.ctime_ns,
                opaque: entry.opaque,
                redirect: entry.redirect.as_deref(),
            };
            match visit(&seen) {
                Walk::Stop => return Ok(()),
                Walk::Continue if entry.kind == UpperKind::Directory => stack.push(level(path)),
                Walk::SkipChildren | Walk::Continue => {}
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap as Map;
    use std::os::unix::fs::symlink;

    use hr_common::error::{Classify, ErrorKind};
    use hr_testkit::TempDir;

    use super::*;

    #[test]
    fn the_memory_base_lists_what_is_strictly_below() {
        let base = MemBase {
            directories: [&b"a"[..], b"a/b", b"a/b/c", b"ab", b"d"].map(<[u8]>::to_vec).to_vec(),
        };
        let below = |dir: &[u8]| {
            let mut found = Vec::new();
            base.subdirectories(dir, &mut |path| found.push(path.to_vec())).unwrap();
            found
        };
        assert_eq!(below(b"a"), [b"b".to_vec(), b"b/c".to_vec()]);
        assert_eq!(below(b"").len(), 5);
        assert!(below(b"missing").is_empty() && below(b"a/b/c").is_empty());
    }

    /// The walk of an upper as lines: kind, path and attributes.
    fn listing(upper: &dyn UpperView, skip: &[&str], stop_at: Option<&str>) -> Vec<String> {
        let mut lines = Vec::new();
        upper
            .walk(&mut |entry| {
                let path = String::from_utf8_lossy(entry.path).into_owned();
                let kind = match entry.kind {
                    UpperKind::Directory => "dir",
                    UpperKind::File => "file",
                    UpperKind::Symlink => "symlink",
                    UpperKind::Whiteout => "whiteout",
                    UpperKind::Other => "other",
                };
                let mut line = format!("{kind} {path}");
                if entry.opaque {
                    line.push_str(" opaque");
                }
                if let Some(redirect) = entry.redirect {
                    line.push_str(&format!(" redirect={}", String::from_utf8_lossy(redirect)));
                }
                lines.push(line);
                if stop_at == Some(path.as_str()) {
                    Walk::Stop
                } else if skip.contains(&path.as_str()) {
                    Walk::SkipChildren
                } else {
                    Walk::Continue
                }
            })
            .unwrap();
        lines
    }

    fn mem(entries: &[(&str, UpperKind)]) -> MemUpper {
        let mut upper = MemUpper { root_ctime_ns: 5, ..MemUpper::default() };
        for (path, kind) in entries {
            let entry = MemEntry { kind: *kind, ctime_ns: 7, opaque: false, redirect: None };
            upper.entries.insert(path.as_bytes().to_vec(), entry);
        }
        upper
    }

    /// A tree whose byte order of full paths is not its walk order, with
    /// names around `.gitignore` and `/` in byte order.
    const TREE: &[(&str, UpperKind)] = &[
        ("a", UpperKind::Directory),
        ("a/z", UpperKind::File),
        ("a/.gitignore", UpperKind::File),
        ("a/-first", UpperKind::File),
        ("a/b", UpperKind::Directory),
        ("a/b/c", UpperKind::Symlink),
        ("a-b", UpperKind::File),
        ("a.b", UpperKind::Whiteout),
        ("!", UpperKind::Directory),
        ("!/x", UpperKind::File),
        (".gitignore", UpperKind::Whiteout),
        ("zz", UpperKind::Other),
    ];

    const TREE_ORDER: &[&str] = &[
        "whiteout .gitignore",
        "dir !",
        "file !/x",
        "dir a",
        "file a/.gitignore",
        "file a/-first",
        "dir a/b",
        "symlink a/b/c",
        "file a/z",
        "file a-b",
        "whiteout a.b",
        "other zz",
    ];

    #[test]
    fn the_memory_upper_walks_depth_first_with_the_ignore_file_first() {
        let mut upper = mem(TREE);
        assert_eq!(listing(&upper, &[], None), TREE_ORDER);
        assert_eq!(upper.root_ctime_ns().unwrap(), 5);
        // A skipped directory keeps its children to itself; a stop ends
        // the walk.
        let skipped = listing(&upper, &["a"], None);
        assert_eq!(skipped.len(), TREE_ORDER.len() - 5);
        assert!(!skipped.iter().any(|line| line.contains(" a/")));
        assert_eq!(listing(&upper, &[], Some("a/b")).len(), 7);
        assert!(listing(&MemUpper::default(), &[], None).is_empty());

        // Attributes come through.
        if let Some(dir) = upper.entries.get_mut(b"a/b".as_slice()) {
            dir.opaque = true;
            dir.redirect = Some(b"/elsewhere".to_vec());
        }
        assert!(
            listing(&upper, &[], None).contains(&"dir a/b opaque redirect=/elsewhere".to_owned())
        );

        // An entry below nothing, or below a file, is a broken fake.
        for orphan in ["nowhere/x", "a-b/x"] {
            let mut broken = mem(TREE);
            broken.entries.insert(
                orphan.as_bytes().to_vec(),
                MemEntry { kind: UpperKind::File, ctime_ns: 0, opaque: false, redirect: None },
            );
            let error = broken.walk(&mut |_| Walk::Continue).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Unsupported, "{orphan}");
        }
    }

    /// Overlay attributes from a table, by absolute path.
    #[derive(Default)]
    struct TableXattrs {
        opaque: Vec<PathBuf>,
        redirect: Map<PathBuf, Vec<u8>>,
        whiteout: Vec<PathBuf>,
        fails_at: Option<PathBuf>,
    }

    impl TableXattrs {
        fn check(&self, path: &Path) -> io::Result<()> {
            if self.fails_at.as_deref() == Some(path) {
                return Err(io::Error::from(io::ErrorKind::PermissionDenied));
            }
            Ok(())
        }
    }

    impl OverlayXattrs for TableXattrs {
        fn opaque(&self, path: &Path) -> io::Result<bool> {
            self.check(path)?;
            Ok(self.opaque.iter().any(|listed| listed == path))
        }

        fn redirect(&self, path: &Path) -> io::Result<Option<Vec<u8>>> {
            Ok(self.redirect.get(path).cloned())
        }

        fn whiteout(&self, path: &Path) -> io::Result<bool> {
            self.check(path)?;
            Ok(self.whiteout.iter().any(|listed| listed == path))
        }
    }

    /// Make `TREE` as real files below `root`. A whiteout is an empty
    /// file here (the attribute form); the device form needs root and
    /// is made by the kernel on the VM.
    fn plant(root: &Path) {
        for (path, kind) in TREE {
            let target = root.join(path);
            match kind {
                UpperKind::Directory => fs::create_dir(&target).unwrap(),
                UpperKind::File => fs::write(&target, b"content").unwrap(),
                UpperKind::Whiteout => fs::write(&target, b"").unwrap(),
                UpperKind::Symlink => symlink("/nowhere/at/all", &target).unwrap(),
                // A socket: neither file, directory nor symlink.
                UpperKind::Other => {
                    drop(std::os::unix::net::UnixListener::bind(&target).unwrap());
                }
            }
        }
    }

    #[test]
    fn a_real_directory_walks_like_the_memory_upper() {
        let dir = TempDir::new("hr-track-upper").unwrap();
        let root = dir.path().join("upper");
        fs::create_dir(&root).unwrap();
        plant(&root);
        let xattrs = TableXattrs {
            whiteout: vec![root.join(".gitignore"), root.join("a.b")],
            ..TableXattrs::default()
        };
        let upper = DirUpper::new(&root, xattrs);
        assert_eq!(listing(&upper, &[], None), TREE_ORDER);
        assert_eq!(upper.root(), root);
        assert_eq!(listing(&upper, &["a"], None).len(), TREE_ORDER.len() - 5);
        assert_eq!(listing(&upper, &[], Some("a/b")).len(), 7);

        // Without the attribute an empty file is a file.
        let plain = DirUpper::new(&root, NoXattrs);
        assert!(listing(&plain, &[], None).contains(&"file a.b".to_owned()));

        // Change times are the file system's, in nanoseconds.
        let meta = fs::symlink_metadata(root.join("a")).unwrap();
        let expected = ctime_ns(&meta);
        assert!(expected > 1_600_000_000_000_000_000);
        let mut seen = None;
        upper
            .walk(&mut |entry| {
                if entry.path == b"a" {
                    seen = Some(entry.ctime_ns);
                }
                Walk::Continue
            })
            .unwrap();
        assert_eq!(seen, Some(expected));
        assert_eq!(upper.root_ctime_ns().unwrap(), ctime_ns(&fs::symlink_metadata(&root).unwrap()));
    }

    #[test]
    fn overlay_attributes_come_from_the_reader_and_its_failure_fails_the_walk() {
        let dir = TempDir::new("hr-track-upper").unwrap();
        let root = dir.path().join("upper");
        fs::create_dir(&root).unwrap();
        plant(&root);
        let mut xattrs = TableXattrs::default();
        xattrs.opaque.push(root.join("a"));
        xattrs.redirect.insert(root.join("a/b"), b"old-name".to_vec());
        let upper = DirUpper::new(&root, xattrs);
        let lines = listing(&upper, &[], None);
        assert!(lines.contains(&"dir a opaque".to_owned()), "{lines:?}");
        assert!(lines.contains(&"dir a/b redirect=old-name".to_owned()), "{lines:?}");
        assert!(upper.xattrs().opaque(&root.join("a")).unwrap());

        // An attribute that cannot be read is an error, never "absent".
        let xattrs = TableXattrs { fails_at: Some(root.join("a/b")), ..TableXattrs::default() };
        let error = DirUpper::new(&root, xattrs).walk(&mut |_| Walk::Continue).unwrap_err();
        assert_eq!((error.kind(), error.code()), (ErrorKind::Unavailable, "track.upper"));
        assert!(error.to_string().contains("a/b"), "{error}");
        // The same for the attribute of an empty file.
        let xattrs = TableXattrs { fails_at: Some(root.join("a.b")), ..TableXattrs::default() };
        assert!(DirUpper::new(&root, xattrs).walk(&mut |_| Walk::Continue).is_err());
    }

    #[test]
    fn a_walk_never_follows_a_symlink_and_fails_on_a_missing_root() {
        let dir = TempDir::new("hr-track-upper").unwrap();
        let root = dir.path().join("upper");
        fs::create_dir_all(root.join("real/inner")).unwrap();
        fs::write(root.join("real/inner/file"), b"x").unwrap();
        // A link to a directory with content, and one that loops.
        symlink(root.join("real"), root.join("link")).unwrap();
        symlink(".", root.join("real/loop")).unwrap();
        let upper = DirUpper::new(&root, NoXattrs);
        assert_eq!(
            listing(&upper, &[], None),
            [
                "symlink link",
                "dir real",
                "dir real/inner",
                "file real/inner/file",
                "symlink real/loop"
            ]
        );

        let missing = DirUpper::new(&dir.path().join("absent"), NoXattrs);
        assert_eq!(missing.root_ctime_ns().unwrap_err().code(), "track.upper");
        assert!(missing.walk(&mut |_| Walk::Continue).is_err());
        // A root that is a file is not an upper.
        let file = DirUpper::new(&root.join("real/inner/file"), NoXattrs);
        assert!(file.walk(&mut |_| Walk::Continue).is_err());
    }
}
