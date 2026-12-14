//! The world of the model: a snapshot, a plain twin, and an overlay
//! upper kept in step with the twin by the rules of overlayfs.
//!
//! Every operation is applied twice: to `plain`, the working tree a
//! stock checkout would have, and to `upper`, the directory overlayfs
//! would write with `redirect_dir=on,index=off,metacopy=off`. After
//! every operation the merged view of snapshot and upper is derived and
//! must equal the plain tree, so a mistake in the upper rules shows up
//! at once ([`World::check`]). The same rules are compared with the
//! kernel on the Linux VM (`tests/vm_overlay.rs`).
//!
//! What the upper rules are (overlayfs `dir.c`, `copy_up.c`, checked on
//! the VM):
//!
//! - a change inside a directory needs that directory in the upper;
//!   copying a directory up creates it in its parent, which changes the
//!   parent's change time;
//! - creating, removing or renaming an entry sets the change time of
//!   the upper directory that holds it; writing a file in place sets
//!   only the file's;
//! - deleting a name the snapshot has leaves a whiteout;
//! - a new directory is opaque when it replaces a whiteout or when its
//!   parent merges with the snapshot;
//! - a renamed directory that merges with the snapshot keeps doing so
//!   through a redirect: its old name when it stays in its parent, an
//!   absolute path otherwise; a renamed directory that does not merge
//!   becomes opaque when its new parent merges.

use std::collections::{BTreeMap, BTreeSet};

use hr_common::ManualClock;
use hr_common::clock::Clock;
use hr_track::upper::{MemBase, MemEntry, MemUpper};
use hr_track::{UpperKind, UpperView};

/// A path below the worktree root, `/`-separated, never empty.
pub(crate) type P = Vec<u8>;

/// One node of a tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Node {
    /// A file with a content version.
    File(u64),
    /// A directory with its stat identity: it changes whenever an entry
    /// is added to or removed from the directory, which is what git's
    /// untracked cache checks when no monitor vouches.
    Dir(u64),
}

/// A file system operation, as a tool in the worktree would make it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum FsOp {
    /// Create a file, or write an existing one in place.
    Write(P),
    /// Save atomically: a new file under the name, by rename.
    Replace(P),
    /// Delete a file.
    Delete(P),
    /// Make a directory.
    Mkdir(P),
    /// Delete a directory and everything below it.
    RemoveTree(P),
    /// Rename a file, onto nothing or onto another file.
    RenameFile(P, P),
    /// Rename a directory onto a free name.
    RenameDir(P, P),
    /// Open a file for writing and close it: copied up, not changed.
    CopyUp(P),
    /// Rewrite the root `.gitignore` so that directories of this name
    /// are, or are not, ignored.
    SetIgnore(P, bool),
}

pub(crate) fn parent(path: &[u8]) -> &[u8] {
    path.iter().rposition(|byte| *byte == b'/').map_or(&path[..0], |slash| &path[..slash])
}

pub(crate) fn name(path: &[u8]) -> &[u8] {
    path.iter().rposition(|byte| *byte == b'/').map_or(path, |slash| &path[slash + 1..])
}

pub(crate) fn join(dir: &[u8], name: &[u8]) -> P {
    let mut path = dir.to_vec();
    if !path.is_empty() {
        path.push(b'/');
    }
    path.extend_from_slice(name);
    path
}

/// Whether `path` is `dir` or lies below it.
pub(crate) fn within(path: &[u8], dir: &[u8]) -> bool {
    dir.is_empty() || path == dir || (path.starts_with(dir) && path.get(dir.len()) == Some(&b'/'))
}

/// The direct children of `dir` in a tree, in byte order of full paths.
pub(crate) fn children<'a, V>(
    tree: &'a BTreeMap<P, V>,
    dir: &'a [u8],
) -> impl Iterator<Item = (&'a P, &'a V)> + 'a {
    tree.iter().filter(move |(path, _)| parent(path) == dir)
}

pub(crate) struct World {
    /// The snapshot: never changes.
    pub(crate) lower: BTreeMap<P, Node>,
    /// The plain twin's working tree.
    pub(crate) plain: BTreeMap<P, Node>,
    /// The overlay upper of the worktree.
    pub(crate) upper: MemUpper,
    /// Content versions of the upper's files.
    upper_version: BTreeMap<P, u64>,
    pub(crate) clock: ManualClock,
    /// Granularity of file system time stamps, in nanoseconds.
    pub(crate) tick: u64,
    /// Directory names the root `.gitignore` ignores.
    pub(crate) ignored: BTreeSet<P>,
    next: u64,
    /// The stat identity of the plain root directory.
    pub(crate) root_stat: u64,
    /// Whether the overlay has `redirect_dir=on`: the privileged tier,
    /// and what [`World::new`] makes. Without it (the rootless tier:
    /// `userxattr`, and index, metacopy and xino off) overlayfs differs
    /// in two rules, both checked against the kernel by
    /// `tests/vm_overlay.rs` in a user namespace: a rename of a
    /// directory that merges with the snapshot is refused (`EXDEV`),
    /// and a new directory is opaque only when it replaces a whiteout,
    /// not because its parent merges (`ovl_allow_offline_changes`).
    pub(crate) redirects: bool,
}

impl World {
    /// A world over `lower`, as creation leaves it: the upper holds the
    /// `.git` file and one empty directory per top-level directory of
    /// the snapshot, all older than the creation stamp.
    pub(crate) fn new(lower: BTreeMap<P, Node>, tick: u64, ignored: BTreeSet<P>) -> World {
        let clock = ManualClock::new(1_700_000_000_000_000_000, 5_000_000_000);
        let mut world = World {
            plain: lower.clone(),
            lower,
            upper: MemUpper::default(),
            upper_version: BTreeMap::new(),
            clock,
            tick,
            ignored,
            next: 1_000,
            root_stat: 1,
            redirects: true,
        };
        // Every directory of the twin is its own inode: git tells a
        // directory from another that took its name by its stat data.
        let directories: Vec<P> = world
            .plain
            .iter()
            .filter(|(_, node)| matches!(node, Node::Dir(_)))
            .map(|(path, _)| path.clone())
            .collect();
        for path in directories {
            let stat = world.fresh();
            world.plain.insert(path, Node::Dir(stat));
        }
        let now = world.fs_time();
        world.upper.root_ctime_ns = now;
        world.upper.entries.insert(b".git".to_vec(), entry(UpperKind::File, now));
        let top: Vec<P> = children(&world.lower, b"")
            .filter(|(_, node)| matches!(node, Node::Dir(_)))
            .map(|(path, _)| path.clone())
            .collect();
        for path in top {
            world.upper.entries.insert(path, entry(UpperKind::Directory, now));
        }
        world
    }

    pub(crate) fn now(&self) -> u64 {
        self.clock.realtime_ns()
    }

    /// The time the file system would stamp a change with now: the
    /// realtime clock as it stood at the last timer tick. Ticks follow
    /// the boot clock, so a step of the realtime clock moves this time
    /// by the step and by no more (the kernel's coarse clock is the
    /// timekeeper's value at the last tick, not a rounding of the
    /// realtime clock).
    pub(crate) fn fs_time(&self) -> u64 {
        self.now() - self.clock.boottime_ns() % self.tick
    }

    fn fresh(&mut self) -> u64 {
        self.next += 1;
        self.next
    }

    pub(crate) fn is_dir(&self, path: &[u8]) -> bool {
        path.is_empty() || matches!(self.plain.get(path), Some(Node::Dir(_)))
    }

    pub(crate) fn file_version(&self, path: &[u8]) -> Option<u64> {
        match self.plain.get(path) {
            Some(Node::File(version)) => Some(*version),
            _ => None,
        }
    }

    /// The stat identity of a plain directory, or `None` when it does
    /// not exist.
    pub(crate) fn dir_stat(&self, path: &[u8]) -> Option<u64> {
        if path.is_empty() {
            return Some(self.root_stat);
        }
        match self.plain.get(path) {
            Some(Node::Dir(stat)) => Some(*stat),
            _ => None,
        }
    }

    /// Whether git ignores a directory of this path: its name is listed
    /// in the root `.gitignore`, or it lies below such a directory.
    pub(crate) fn ignored_dir(&self, path: &[u8]) -> bool {
        path.split(|byte| *byte == b'/').any(|component| self.ignored.contains(component))
    }

    /// The snapshot's directories, as the agent reads them from the
    /// tree store.
    pub(crate) fn base_dirs(&self) -> MemBase {
        MemBase {
            directories: self
                .lower
                .iter()
                .filter(|(_, node)| matches!(node, Node::Dir(_)))
                .map(|(path, _)| path.clone())
                .collect(),
        }
    }

    fn touch_plain_dir(&mut self, dir: &[u8]) {
        let stat = self.fresh();
        if dir.is_empty() {
            self.root_stat = stat;
        } else if let Some(Node::Dir(old)) = self.plain.get_mut(dir) {
            *old = stat;
        }
    }

    // ----- the upper -------------------------------------------------

    fn upper_is_dir(&self, path: &[u8]) -> bool {
        path.is_empty()
            || self.upper.entries.get(path).is_some_and(|e| e.kind == UpperKind::Directory)
    }

    fn touch_upper_dir(&mut self, dir: &[u8]) {
        let now = self.fs_time();
        if dir.is_empty() {
            self.upper.root_ctime_ns = now;
        } else if let Some(entry) = self.upper.entries.get_mut(dir) {
            entry.ctime_ns = now;
        }
    }

    /// The snapshot directory a merged directory shows through to.
    fn lower_of(&self, dir: &[u8]) -> Option<P> {
        if dir.is_empty() {
            return Some(Vec::new());
        }
        let above = self.lower_of(parent(dir));
        let candidate = match self.upper.entries.get(dir) {
            Some(entry) if entry.kind != UpperKind::Directory || entry.opaque => None,
            Some(entry) => match &entry.redirect {
                Some(redirect) => match redirect.strip_prefix(b"/") {
                    Some(absolute) => Some(absolute.to_vec()),
                    None => above.map(|above| join(&above, redirect)),
                },
                None => above.map(|above| join(&above, name(dir))),
            },
            None => above.map(|above| join(&above, name(dir))),
        };
        candidate.filter(|path| matches!(self.lower.get(path), Some(Node::Dir(_))))
    }

    /// Whether the snapshot has something under this name that would
    /// show if the upper had nothing there.
    fn lower_positive(&self, path: &[u8]) -> bool {
        self.lower_of(parent(path))
            .is_some_and(|above| self.lower.contains_key(&join(&above, name(path))))
    }

    /// Copy a directory up, its ancestors first.
    fn ensure_upper_dir(&mut self, dir: &[u8]) {
        if self.upper_is_dir(dir) {
            return;
        }
        self.ensure_upper_dir(parent(dir));
        let now = self.fs_time();
        self.upper.entries.insert(dir.to_vec(), entry(UpperKind::Directory, now));
        self.touch_upper_dir(parent(dir));
    }

    fn put_upper_file(&mut self, path: &[u8], version: u64) {
        let now = self.fs_time();
        self.upper.entries.insert(path.to_vec(), entry(UpperKind::File, now));
        self.upper_version.insert(path.to_vec(), version);
    }

    fn drop_upper(&mut self, path: &[u8]) {
        self.upper.entries.remove(path);
        self.upper_version.remove(path);
    }

    fn put_whiteout(&mut self, path: &[u8]) {
        let now = self.fs_time();
        self.upper.entries.insert(path.to_vec(), entry(UpperKind::Whiteout, now));
    }

    // ----- operations ------------------------------------------------

    /// Apply an operation to the twin and to the upper. `false` when it
    /// does not apply to the current tree; nothing changed then.
    pub(crate) fn apply(&mut self, op: &FsOp) -> bool {
        match op {
            FsOp::Write(path) => self.write(path, false),
            FsOp::Replace(path) => self.write(path, true),
            FsOp::Delete(path) => self.delete(path),
            FsOp::Mkdir(path) => self.mkdir(path),
            FsOp::RemoveTree(path) => self.remove_tree(path),
            FsOp::RenameFile(from, to) => self.rename_file(from, to),
            FsOp::RenameDir(from, to) => self.rename_dir(from, to),
            FsOp::CopyUp(path) => self.copy_up(path),
            FsOp::SetIgnore(name, on) => {
                let changed =
                    if *on { self.ignored.insert(name.clone()) } else { self.ignored.remove(name) };
                changed && self.write(b".gitignore", false)
            }
        }
    }

    fn write(&mut self, path: &[u8], replace: bool) -> bool {
        let dir = parent(path);
        if path.is_empty() || !self.is_dir(dir) || self.is_dir(path) || path == b".git" {
            return false;
        }
        let existed = self.plain.contains_key(path);
        let version = self.fresh();
        self.plain.insert(path.to_vec(), Node::File(version));
        if !existed || replace {
            self.touch_plain_dir(dir);
        }

        self.ensure_upper_dir(dir);
        let in_place = !replace
            && self.upper.entries.get(path).is_some_and(|entry| entry.kind == UpperKind::File);
        self.put_upper_file(path, version);
        if !in_place {
            self.touch_upper_dir(dir);
        }
        true
    }

    fn copy_up(&mut self, path: &[u8]) -> bool {
        let Some(version) = self.file_version(path) else { return false };
        if self.upper.entries.contains_key(path) {
            return true;
        }
        self.ensure_upper_dir(parent(path));
        self.put_upper_file(path, version);
        self.touch_upper_dir(parent(path));
        true
    }

    fn delete(&mut self, path: &[u8]) -> bool {
        if self.file_version(path).is_none() {
            return false;
        }
        let dir = parent(path);
        self.plain.remove(path);
        self.touch_plain_dir(dir);

        self.ensure_upper_dir(dir);
        let positive = self.lower_positive(path);
        self.drop_upper(path);
        if positive {
            self.put_whiteout(path);
        }
        self.touch_upper_dir(dir);
        true
    }

    fn mkdir(&mut self, path: &[u8]) -> bool {
        let dir = parent(path);
        if path.is_empty() || !self.is_dir(dir) || self.plain.contains_key(path) || path == b".git"
        {
            return false;
        }
        let stat = self.fresh();
        self.plain.insert(path.to_vec(), Node::Dir(stat));
        self.touch_plain_dir(dir);

        self.ensure_upper_dir(dir);
        let over_whiteout = self.upper.entries.contains_key(path);
        let parent_merges = self.lower_of(dir).is_some();
        let now = self.fs_time();
        let mut made = entry(UpperKind::Directory, now);
        made.opaque = over_whiteout || (self.redirects && parent_merges);
        self.upper.entries.insert(path.to_vec(), made);
        self.touch_upper_dir(dir);
        true
    }

    fn remove_tree(&mut self, path: &[u8]) -> bool {
        if path.is_empty() || !self.is_dir(path) {
            return false;
        }
        let dir = parent(path);
        self.plain.retain(|other, _| !within(other, path));
        self.touch_plain_dir(dir);

        self.ensure_upper_dir(dir);
        let positive = self.lower_positive(path);
        self.upper.entries.retain(|other, _| !within(other, path));
        self.upper_version.retain(|other, _| !within(other, path));
        if positive {
            self.put_whiteout(path);
        }
        self.touch_upper_dir(dir);
        true
    }

    fn rename_file(&mut self, from: &[u8], to: &[u8]) -> bool {
        let Some(version) = self.file_version(from) else { return false };
        let (from_dir, to_dir) = (parent(from), parent(to));
        if from == to || to.is_empty() || !self.is_dir(to_dir) || self.is_dir(to) || to == b".git" {
            return false;
        }
        self.plain.remove(from);
        self.plain.insert(to.to_vec(), Node::File(version));
        self.touch_plain_dir(from_dir);
        self.touch_plain_dir(to_dir);

        self.ensure_upper_dir(from_dir);
        self.ensure_upper_dir(to_dir);
        let positive = self.lower_positive(from);
        self.drop_upper(from);
        self.put_upper_file(to, version);
        if positive {
            self.put_whiteout(from);
        }
        self.touch_upper_dir(from_dir);
        self.touch_upper_dir(to_dir);
        true
    }

    /// Whether a rename of a directory applies to the current tree.
    fn can_rename_dir(&self, from: &[u8], to: &[u8]) -> bool {
        !(from.is_empty()
            || to.is_empty()
            || !self.is_dir(from)
            || !self.is_dir(parent(to))
            || self.plain.contains_key(to)
            || within(to, from)
            || to == b".git")
    }

    /// Whether a rename of this directory applies to the current tree
    /// and needs a redirect: the directory merges with the snapshot.
    /// Without redirects (the rootless tier) the kernel refuses exactly
    /// these renames with `EXDEV`, before it changes anything. Asked by
    /// `tests/vm_overlay.rs` in a user namespace.
    #[allow(dead_code)]
    pub(crate) fn rename_needs_a_redirect(&self, from: &[u8], to: &[u8]) -> bool {
        self.can_rename_dir(from, to) && self.lower_of(from).is_some()
    }

    fn rename_dir(&mut self, from: &[u8], to: &[u8]) -> bool {
        let (from_dir, to_dir) = (parent(from), parent(to));
        if !self.can_rename_dir(from, to) || (!self.redirects && self.lower_of(from).is_some()) {
            return false;
        }
        let moved: Vec<(P, Node)> = self
            .plain
            .iter()
            .filter(|(path, _)| within(path, from))
            .map(|(path, node)| (path.clone(), *node))
            .collect();
        for (path, node) in moved {
            self.plain.remove(&path);
            self.plain.insert([to, &path[from.len()..]].concat(), node);
        }
        self.touch_plain_dir(from_dir);
        self.touch_plain_dir(to_dir);

        self.ensure_upper_dir(from_dir);
        self.ensure_upper_dir(to_dir);
        self.ensure_upper_dir(from);
        let merges_with = self.lower_of(from);
        let positive = self.lower_positive(from);
        let new_parent_merges = self.lower_of(to_dir).is_some();
        let same_parent = from_dir == to_dir;

        let moved: Vec<P> =
            self.upper.entries.keys().filter(|path| within(path, from)).cloned().collect();
        for path in moved {
            let target = [to, &path[from.len()..]].concat();
            if let Some(entry) = self.upper.entries.remove(&path) {
                self.upper.entries.insert(target.clone(), entry);
            }
            if let Some(version) = self.upper_version.remove(&path) {
                self.upper_version.insert(target, version);
            }
        }
        let now = self.fs_time();
        if let Some(entry) = self.upper.entries.get_mut(to) {
            entry.ctime_ns = now;
            match merges_with {
                Some(lower) => {
                    let keep = entry
                        .redirect
                        .as_ref()
                        .is_some_and(|old| same_parent || old.starts_with(b"/"));
                    if !keep {
                        entry.redirect = Some(if same_parent {
                            name(&lower).to_vec()
                        } else {
                            [b"/", lower.as_slice()].concat()
                        });
                    }
                }
                None => entry.opaque |= new_parent_merges,
            }
        }
        if positive {
            self.put_whiteout(from);
        }
        self.touch_upper_dir(from_dir);
        self.touch_upper_dir(to_dir);
        true
    }

    // ----- the self check --------------------------------------------

    /// The tree overlayfs would show for snapshot and upper.
    fn merged(&self) -> BTreeMap<P, Node> {
        let mut out = BTreeMap::new();
        self.merge_dir(b"", Some(&Vec::new()), &mut out);
        out
    }

    fn merge_dir(&self, dir: &[u8], lower: Option<&P>, out: &mut BTreeMap<P, Node>) {
        let mut names: BTreeSet<P> =
            children(&self.upper.entries, dir).map(|(path, _)| name(path).to_vec()).collect();
        if let Some(lower) = lower {
            names.extend(children(&self.lower, lower).map(|(path, _)| name(path).to_vec()));
        }
        for child in names {
            let path = join(dir, &child);
            let below = lower.map(|lower| join(lower, &child));
            match self.upper.entries.get(&path) {
                Some(entry) if entry.kind == UpperKind::Whiteout => {}
                Some(entry) if entry.kind == UpperKind::Directory => {
                    out.insert(path.clone(), Node::Dir(0));
                    self.merge_dir(&path, self.lower_of(&path).as_ref(), out);
                }
                Some(_) => {
                    if path != b".git" {
                        let version = self.upper_version.get(&path).copied().unwrap_or(0);
                        out.insert(path, Node::File(version));
                    }
                }
                None => match below.as_ref().and_then(|below| self.lower.get(below)) {
                    Some(Node::File(version)) => {
                        out.insert(path, Node::File(*version));
                    }
                    Some(Node::Dir(_)) => {
                        out.insert(path.clone(), Node::Dir(0));
                        self.merge_dir(&path, below.as_ref(), out);
                    }
                    None => {}
                },
            }
        }
    }

    /// The model's own invariant: the upper, merged with the snapshot,
    /// shows the plain twin's tree.
    pub(crate) fn check(&self) -> Result<(), String> {
        let merged = self.merged();
        let plain: BTreeMap<P, Node> = self
            .plain
            .iter()
            .map(|(path, node)| match node {
                Node::Dir(_) => (path.clone(), Node::Dir(0)),
                file => (path.clone(), *file),
            })
            .collect();
        if merged == plain {
            return Ok(());
        }
        let show = |tree: &BTreeMap<P, Node>| {
            tree.iter()
                .map(|(path, node)| format!("{} {node:?}", String::from_utf8_lossy(path)))
                .collect::<Vec<_>>()
                .join(", ")
        };
        Err(format!(
            "the upper does not merge to the twin\n merged: {}\n plain:  {}",
            show(&merged),
            show(&plain)
        ))
    }

    /// The upper as text, for a failure report and for the comparison
    /// with the kernel.
    pub(crate) fn upper_listing(&self) -> Vec<String> {
        let mut lines = Vec::new();
        let _ = self.upper.walk(&mut |entry| {
            let kind = match entry.kind {
                UpperKind::Directory => "dir",
                UpperKind::Whiteout => "whiteout",
                _ => "file",
            };
            let mut line = format!("{kind} {}", String::from_utf8_lossy(entry.path));
            if entry.opaque {
                line.push_str(" opaque");
            }
            if let Some(redirect) = entry.redirect {
                line.push_str(&format!(" redirect={}", String::from_utf8_lossy(redirect)));
            }
            lines.push(line);
            hr_track::upper::Walk::Continue
        });
        lines
    }
}

fn entry(kind: UpperKind, ctime_ns: u64) -> MemEntry {
    MemEntry { kind, ctime_ns, opaque: false, redirect: None }
}
