//! Seeded generation of operations.
//!
//! The generator draws one operation per step from a weighted table. Every
//! recipe checks that it applies to the current state of the reference twin
//! and picks its targets from that state, so a run spends its steps on
//! operations that do something instead of on commands that fail the same
//! boring way in both twins.

use std::collections::VecDeque;
use std::str::FromStr;

use crate::ops::{Content, GitOp, Op, ResetMode};
use crate::rng::Rng;
use crate::state::{FileInfo, InProgress, RefState};

/// Which families of operations a run draws from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Profile {
    Files,
    Git,
    All,
}

impl FromStr for Profile {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "files" => Ok(Self::Files),
            "git" => Ok(Self::Git),
            "all" => Ok(Self::All),
            other => Err(format!("unknown ops profile {other:?}; expected files, git or all")),
        }
    }
}

impl Profile {
    #[must_use]
    pub fn name(self) -> &'static str {
        match self {
            Self::Files => "files",
            Self::Git => "git",
            Self::All => "all",
        }
    }
}

/// One recipe for making an operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Create,
    CreateNested,
    CreateIgnored,
    Overwrite,
    Append,
    Truncate,
    RewriteSameSize,
    RewriteRestoreMtime,
    Delete,
    DeleteIgnored,
    RenameFile,
    RenameOver,
    RenameDir,
    Mkdir,
    Rmdir,
    ChmodPlus,
    ChmodMinus,
    Symlink,
    RetargetSymlink,
    FileToDir,
    DirToFile,
    HardLink,
    MmapWrite,
    HandleOpen,
    HandleWrite,
    HandleClose,
    Touch,
    ReplaceWithSymlink,
    ReplaceWithFile,
    CopyPreserve,
    EditGitignore,
    EditGitattributes,
    GitStatus,
    GitAdd,
    GitAddAll,
    GitAddUpdate,
    GitRm,
    GitRmDir,
    GitMv,
    GitMvDir,
    GitCommit,
    GitCommitAll,
    GitCommitAmend,
    GitCheckoutNewBranch,
    GitSwitch,
    GitCheckoutDetached,
    GitCheckoutTag,
    GitCheckoutPath,
    GitRestoreStaged,
    GitResetSoft,
    GitResetMixed,
    GitResetHard,
    GitStashPush,
    GitStashPushUntracked,
    GitStashPop,
    GitStashApply,
    GitStashDrop,
    GitCleanFd,
    GitCleanFdx,
    GitMerge,
    GitRebase,
    GitCherryPick,
    GitRevert,
    GitTag,
    GitWriteTree,
    GitUpdateIndexRefresh,
    /// The biased sequence of the architecture's oracle description: an
    /// untracked file appears in a directory, status, the file goes away,
    /// possibly an index-writing command, status again.
    UntrackedProbe,
    /// Two commits that rewrite one file, then a revert of the first: the
    /// one way to a revert that conflicts, which random edits almost never
    /// produce.
    ConflictingRevert,
    /// An event the subject's provider declared.
    SubjectEvent,
    // Only drawn while there are unmerged paths.
    ResolveByAdd,
    ResolveByOverwrite,
    // Only drawn while an operation is in progress.
    Continue,
    ConcludeEmpty,
    Abort,
    Skip,
}

impl Kind {
    /// Operations that start a merge-like operation or move HEAD to another
    /// branch or commit.
    fn moves_history(self) -> bool {
        matches!(
            self,
            Self::GitMerge
                | Self::GitRebase
                | Self::GitCherryPick
                | Self::GitRevert
                | Self::GitSwitch
                | Self::GitCheckoutDetached
                | Self::GitCheckoutTag
        )
    }

    /// Operations git refuses, or that would derail the operation, while a
    /// merge, rebase, cherry-pick or revert is unfinished.
    fn needs_nothing_in_progress(self) -> bool {
        self.moves_history() || self == Self::GitCommitAmend
    }
}

const FILE_KINDS: &[(Kind, u32)] = &[
    (Kind::Create, 10),
    (Kind::CreateNested, 3),
    (Kind::CreateIgnored, 3),
    (Kind::Overwrite, 9),
    (Kind::Append, 5),
    (Kind::Truncate, 2),
    (Kind::RewriteSameSize, 3),
    (Kind::RewriteRestoreMtime, 2),
    (Kind::Delete, 4),
    (Kind::DeleteIgnored, 2),
    (Kind::RenameFile, 3),
    (Kind::RenameOver, 2),
    (Kind::RenameDir, 1),
    (Kind::Mkdir, 2),
    (Kind::Rmdir, 2),
    (Kind::ChmodPlus, 2),
    (Kind::ChmodMinus, 2),
    (Kind::Symlink, 2),
    (Kind::RetargetSymlink, 1),
    (Kind::FileToDir, 1),
    (Kind::DirToFile, 1),
    (Kind::HardLink, 1),
    (Kind::MmapWrite, 2),
    (Kind::HandleOpen, 1),
    (Kind::HandleWrite, 3),
    (Kind::HandleClose, 2),
    (Kind::Touch, 2),
    (Kind::ReplaceWithSymlink, 1),
    (Kind::ReplaceWithFile, 1),
    (Kind::CopyPreserve, 2),
    (Kind::EditGitignore, 2),
    (Kind::EditGitattributes, 1),
];

const GIT_KINDS: &[(Kind, u32)] = &[
    (Kind::GitStatus, 2),
    (Kind::GitAdd, 8),
    (Kind::GitAddAll, 4),
    (Kind::GitAddUpdate, 3),
    (Kind::GitRm, 2),
    (Kind::GitRmDir, 1),
    (Kind::GitMv, 2),
    (Kind::GitMvDir, 1),
    (Kind::GitCommit, 9),
    (Kind::GitCommitAll, 4),
    (Kind::GitCommitAmend, 1),
    (Kind::GitCheckoutNewBranch, 2),
    (Kind::GitSwitch, 3),
    (Kind::GitCheckoutDetached, 1),
    (Kind::GitCheckoutTag, 1),
    (Kind::GitCheckoutPath, 2),
    (Kind::GitRestoreStaged, 2),
    (Kind::GitResetSoft, 1),
    (Kind::GitResetMixed, 1),
    (Kind::GitResetHard, 1),
    (Kind::GitStashPush, 2),
    (Kind::GitStashPushUntracked, 1),
    (Kind::GitStashPop, 2),
    (Kind::GitStashApply, 1),
    (Kind::GitStashDrop, 1),
    (Kind::GitCleanFd, 1),
    (Kind::GitCleanFdx, 1),
    (Kind::GitMerge, 4),
    (Kind::GitRebase, 3),
    (Kind::GitCherryPick, 2),
    (Kind::GitRevert, 2),
    (Kind::GitTag, 1),
    (Kind::GitWriteTree, 1),
    (Kind::GitUpdateIndexRefresh, 1),
];

/// Patterns the generator writes into `.gitignore` files.
const IGNORE_PATTERNS: &[&str] = &[
    "*.log",
    "build/",
    "*.tmp",
    "node_modules/",
    ".cache/",
    "!keep.log",
    "/local-*",
    "*.o",
    "out/",
    "*.bak",
];

/// Lines the generator writes into nested `.gitattributes` files. None of
/// them changes how content is converted between the working tree and the
/// index (`text`, `eol`, `binary`, filters): after such a change git only
/// notices a path once it happens to re-read it, which is a matter of
/// timing, and two plain twins could disagree.
const ATTRIBUTE_LINES: &[&str] =
    &["*.txt merge=union", "*.json -diff", "*.rs diff=rust", "*.ts -merge", "*.md diff=markdown"];

/// Weight of each event a subject declared, in the table of the mixed and
/// the git profile.
const EVENT_WEIGHT: u32 = 2;
/// Weight of the untracked-file sequence.
const UNTRACKED_PROBE_WEIGHT: u32 = 3;
/// Weight of the sequence that ends in a conflicting revert.
const CONFLICTING_REVERT_WEIGHT: u32 = 2;

const EXTENSIONS: &[&str] = &["txt", "rs", "ts", "md", "json", "sh", "bin"];
const WORDS: &[&str] = &["alpha", "beta", "gamma", "delta", "omega", "util", "index", "main"];

/// Above this many files, creation gives way to deletion so that a long run
/// does not grow the tree without bound.
const SOFT_FILE_LIMIT: usize = 400;
const HANDLE_SLOTS: u8 = 4;

#[derive(Debug)]
pub struct Generator {
    rng: Rng,
    profile: Profile,
    /// Makes generated names unique within a run.
    serial: u64,
    /// Events the subject's provider declared. Configuration, not state:
    /// the generator still never looks at the subject.
    events: Vec<String>,
    /// The rest of a sequence that was started and runs to its end before
    /// anything else is drawn.
    pending: VecDeque<Op>,
}

fn parent(path: &str) -> &str {
    path.rfind('/').map_or("", |i| &path[..i])
}

fn basename(path: &str) -> &str {
    path.rfind('/').map_or(path, |i| &path[i + 1..])
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() { name.to_owned() } else { format!("{dir}/{name}") }
}

fn is_within(path: &str, dir: &str) -> bool {
    path == dir || path.strip_prefix(dir).is_some_and(|rest| rest.starts_with('/'))
}

/// Files whose exact content steers git itself. The generator edits
/// `.gitignore` and `.gitattributes` only through their own recipes and
/// never removes or renames them, so that no draw changes how git converts
/// the content of paths it already has in the index.
fn is_plain(path: &str) -> bool {
    let name = basename(path);
    name != ".gitignore" && name != ".gitattributes"
}

impl Generator {
    #[must_use]
    pub fn new(seed: u64, profile: Profile) -> Self {
        Self {
            rng: Rng::new(seed),
            profile,
            serial: 0,
            events: Vec::new(),
            pending: VecDeque::new(),
        }
    }

    /// Let the generator draw the events a subject declared.
    #[must_use]
    pub fn with_events(mut self, events: Vec<String>) -> Self {
        self.events = events;
        self
    }

    fn serial(&mut self) -> u64 {
        self.serial += 1;
        self.serial
    }

    fn content(&mut self, binary: bool) -> Content {
        let seed = self.rng.next_u64();
        let len = match self.rng.below(100) {
            0..=2 => 0,
            3..=82 => self.rng.between(1, 600),
            83..=96 => self.rng.between(600, 6_000),
            _ => self.rng.between(20_000, 80_000),
        };
        let len = u32::try_from(len).unwrap_or(u32::MAX);
        if binary { Content::binary(seed, len) } else { Content::text(seed, len) }
    }

    fn fresh_name(&mut self) -> (String, bool) {
        let ext = EXTENSIONS[self.rng.index(EXTENSIONS.len())];
        let word = WORDS[self.rng.index(WORDS.len())];
        // Now and then a name with a space, which every tool must survive.
        let sep = if self.rng.chance(1, 8) { " " } else { "-" };
        (format!("n{}{sep}{word}.{ext}", self.serial()), ext == "bin")
    }

    /// The root (empty string) or an existing directory.
    fn pick_real_dir(&mut self, st: &RefState) -> String {
        if st.dirs.is_empty() || self.rng.chance(1, 5) {
            String::new()
        } else {
            st.dirs[self.rng.index(st.dirs.len())].clone()
        }
    }

    /// A directory to put something in, for file operations: now and then
    /// one reached through a symlink, which the system follows and git does
    /// not.
    fn pick_dir(&mut self, st: &RefState) -> String {
        if !st.dir_links.is_empty() && self.rng.chance(1, 8) {
            st.dir_links[self.rng.index(st.dir_links.len())].clone()
        } else {
            self.pick_real_dir(st)
        }
    }

    /// A regular file or, now and then, a symlink: something a rename can
    /// move.
    fn pick_movable(&mut self, st: &RefState, not: Option<&str>) -> Option<String> {
        let links: Vec<&String> = st.symlinks.iter().filter(|s| Some(s.as_str()) != not).collect();
        if !links.is_empty() && self.rng.chance(1, 5) {
            return self.rng.pick(&links).map(|s| (*s).clone());
        }
        self.pick_file(st, |f| Some(f.path.as_str()) != not).map(|f| f.path.clone())
    }

    /// A regular file, tracked ones preferred because git has more to say
    /// about them.
    fn pick_file<'a>(
        &mut self,
        st: &'a RefState,
        accept: impl Fn(&FileInfo) -> bool,
    ) -> Option<&'a FileInfo> {
        let all: Vec<&FileInfo> =
            st.files.iter().filter(|f| is_plain(&f.path) && accept(f)).collect();
        let tracked: Vec<&FileInfo> =
            all.iter().copied().filter(|f| st.tracked.contains(&f.path)).collect();
        let pool = if !tracked.is_empty() && self.rng.chance(3, 4) { &tracked } else { &all };
        self.rng.pick(pool).copied()
    }

    fn pick_string(&mut self, items: &[String]) -> Option<String> {
        self.rng.pick(items).cloned()
    }

    /// Another branch than the current one whose tip is not HEAD, mostly one
    /// that has commits HEAD lacks: merging or rebasing onto a branch HEAD
    /// already contains does nothing.
    fn other_branch(&mut self, st: &RefState) -> Option<String> {
        let others: Vec<&String> = st
            .branches
            .iter()
            .filter(|(name, oid)| {
                Some(name) != st.head_branch.as_ref() && Some(oid) != st.head_oid.as_ref()
            })
            .map(|(name, _)| name)
            .collect();
        let ahead: Vec<&String> =
            others.iter().copied().filter(|name| st.no_merged.contains(name)).collect();
        let pool = if !ahead.is_empty() && self.rng.chance(7, 8) { &ahead } else { &others };
        self.rng.pick(pool).map(|name| (*name).clone())
    }

    /// A target for a symlink at `link`.
    fn symlink_target(&mut self, st: &RefState, link: &str) -> String {
        if self.rng.chance(1, 4) {
            return format!("missing-{}", self.serial());
        }
        // Relative targets only, and none that climbs out of the tree: an
        // absolute target would name the twin's own root and differ between
        // twins by construction.
        let dir = parent(link);
        let siblings: Vec<&str> = st
            .files
            .iter()
            .map(|f| f.path.as_str())
            .chain(st.dirs.iter().map(String::as_str))
            .filter(|p| parent(p) == dir && *p != link)
            .collect();
        match self.rng.pick(&siblings) {
            Some(p) => basename(p).to_owned(),
            // The parent directory, where there is one inside the tree. A
            // directory reached through a symlink may be the root itself.
            None if st.dirs.iter().any(|d| d == dir) => "..".to_owned(),
            None => format!("missing-{}", self.serial()),
        }
    }

    fn weights(&self, st: &RefState) -> Vec<(Kind, u32)> {
        let mut table: Vec<(Kind, u32)> = Vec::new();
        let files = self.profile != Profile::Git;
        let git = self.profile != Profile::Files;

        if let Some(op) = st.in_progress.filter(|_| git) {
            // Steer towards finishing what was started, with enough noise
            // left that the unfinished state itself gets exercised.
            if st.unmerged.is_empty() {
                let picking = matches!(op, InProgress::CherryPick | InProgress::Revert);
                if op == InProgress::Rebase && !st.unstaged.is_empty() {
                    // Git refuses to continue a rebase over unstaged
                    // changes. Get rid of them first; keep a little weight
                    // on the refusal itself.
                    table.push((Kind::GitAddUpdate, 30));
                    table.push((Kind::GitCheckoutPath, 15));
                    table.push((Kind::Continue, 4));
                } else if picking && st.staged.is_empty() {
                    // The resolution left nothing to commit, which
                    // `--continue` refuses: skip, or commit the nothing.
                    table.push((Kind::Skip, 30));
                    table.push((Kind::ConcludeEmpty, 15));
                    table.push((Kind::Continue, 4));
                } else {
                    table.push((Kind::Continue, 50));
                }
            } else {
                table.push((Kind::ResolveByAdd, 40));
                if files {
                    table.push((Kind::ResolveByOverwrite, 15));
                }
                table.push((Kind::GitAddAll, 6));
            }
            table.push((Kind::Abort, 7));
            table.push((Kind::GitStatus, 4));
            if op != InProgress::Merge {
                table.push((Kind::Skip, 3));
            }
            if files {
                table.extend(FILE_KINDS.iter().map(|(k, w)| (*k, w.div_ceil(4))));
            }
            // Git refuses to start a history operation or to leave the branch
            // while another operation is unfinished, so those do not apply.
            table.extend(
                GIT_KINDS
                    .iter()
                    .filter(|(k, _)| !k.needs_nothing_in_progress())
                    .map(|(k, w)| (*k, w.div_ceil(8))),
            );
            return table;
        }

        if files {
            let crowded = st.files.len() > SOFT_FILE_LIMIT;
            for (kind, weight) in FILE_KINDS {
                let w = match kind {
                    Kind::Create | Kind::CreateNested | Kind::CreateIgnored if crowded => 1,
                    Kind::Delete | Kind::DirToFile if crowded => weight * 5,
                    _ => *weight,
                };
                table.push((*kind, w));
            }
        }
        if git {
            // History operations say most on a tree without local changes;
            // on a dirty tree they mostly refuse to start. Favour them when
            // the tree is clean, so that merges, rebases and their conflict
            // states get real coverage.
            let clean = st.staged.is_empty() && st.unstaged.is_empty();
            for (kind, weight) in GIT_KINDS {
                let history = kind.moves_history();
                table.push((*kind, if history && clean { weight * 5 } else { *weight }));
            }
            if !st.unmerged.is_empty() {
                // A stash that did not apply cleanly leaves unmerged paths
                // and nothing in progress. Almost every git command refuses
                // then, so resolve.
                table.push((Kind::ResolveByAdd, 40));
                if files {
                    table.push((Kind::ResolveByOverwrite, 10));
                }
            }
            table.extend(self.events.iter().map(|_| (Kind::SubjectEvent, EVENT_WEIGHT)));
        }
        if files && git {
            table.push((Kind::UntrackedProbe, UNTRACKED_PROBE_WEIGHT));
            table.push((Kind::ConflictingRevert, CONFLICTING_REVERT_WEIGHT));
        }
        table
    }

    /// The next operation for the reference state `st`.
    pub fn next(&mut self, st: &RefState, step: u64) -> Op {
        if let Some(op) = self.pending.pop_front() {
            return op;
        }
        let mut table = self.weights(st);
        while !table.is_empty() {
            let weights: Vec<u32> = table.iter().map(|(_, w)| *w).collect();
            let Some(i) = self.rng.weighted(&weights) else {
                break;
            };
            let (kind, _) = table.swap_remove(i);
            if let Some(op) = self.make(kind, st, step) {
                return op;
            }
        }
        // Nothing applies. These two always do.
        if self.profile == Profile::Git {
            Op::Git(GitOp::Status)
        } else {
            let (name, binary) = self.fresh_name();
            Op::Create { path: name, content: self.content(binary) }
        }
    }

    #[allow(clippy::too_many_lines)]
    fn make(&mut self, kind: Kind, st: &RefState, step: u64) -> Option<Op> {
        let message = format!("step {step}");
        Some(match kind {
            Kind::Create => {
                let dir = self.pick_dir(st);
                let (name, binary) = self.fresh_name();
                Op::Create { path: join(&dir, &name), content: self.content(binary) }
            }
            Kind::CreateNested => {
                let dir = self.pick_dir(st);
                let depth = self.rng.between(1, 3);
                let mut path = dir;
                for _ in 0..depth {
                    path = join(&path, &format!("d{}", self.serial()));
                }
                let (name, binary) = self.fresh_name();
                Op::Create { path: join(&path, &name), content: self.content(binary) }
            }
            Kind::CreateIgnored => {
                let dir = self.pick_dir(st);
                let n = self.serial();
                let path = match self.rng.below(3) {
                    0 => join(&dir, &format!("n{n}.log")),
                    1 => join(&dir, &format!("build/out{n}.o")),
                    _ => join(&dir, &format!("node_modules/pkg{n}/index.js")),
                };
                Op::Create { path, content: self.content(false) }
            }
            Kind::Overwrite => {
                let path = self.pick_file(st, |_| true)?.path.clone();
                let binary = path.ends_with(".bin");
                Op::Overwrite { path, content: self.content(binary) }
            }
            Kind::Append => {
                let path = self.pick_file(st, |_| true)?.path.clone();
                let len = u32::try_from(self.rng.between(1, 200)).unwrap_or(1);
                Op::Append { path, content: Content::text(self.rng.next_u64(), len) }
            }
            Kind::Truncate => {
                let file = self.pick_file(st, |f| f.size > 0)?;
                Op::Truncate { path: file.path.clone(), len: self.rng.below(file.size) }
            }
            Kind::RewriteSameSize | Kind::RewriteRestoreMtime => {
                let path = self.pick_file(st, |f| f.size > 0)?.path.clone();
                Op::RewriteSameSize {
                    path,
                    seed: self.rng.next_u64(),
                    restore_mtime: kind == Kind::RewriteRestoreMtime,
                }
            }
            Kind::Delete => {
                if st.files.len() < 6 {
                    return None;
                }
                if !st.symlinks.is_empty() && self.rng.chance(1, 6) {
                    Op::Delete { path: self.pick_string(&st.symlinks)? }
                } else {
                    Op::Delete { path: self.pick_file(st, |_| true)?.path.clone() }
                }
            }
            Kind::DeleteIgnored => {
                let ignored: Vec<String> = st
                    .ignored
                    .iter()
                    .filter(|p| st.files.iter().any(|f| &f.path == *p))
                    .cloned()
                    .collect();
                Op::Delete { path: self.pick_string(&ignored)? }
            }
            Kind::RenameFile => {
                let from = self.pick_movable(st, None)?;
                let dir = self.pick_dir(st);
                let (name, _) = self.fresh_name();
                Op::RenameFile { from, to: join(&dir, &name) }
            }
            Kind::RenameOver => {
                // Any pairing of file and symlink: a rename onto a path of
                // the other type changes the type git sees there.
                let from = self.pick_movable(st, None)?;
                let to = self.pick_movable(st, Some(&from))?;
                Op::RenameOver { from, to }
            }
            Kind::RenameDir => {
                let from = self.pick_string(&st.dirs)?;
                // Onto an existing empty directory, which rename(2) replaces.
                let empty: Vec<String> = st
                    .empty_dirs
                    .iter()
                    .filter(|d| !is_within(d, &from) && !is_within(&from, d))
                    .cloned()
                    .collect();
                if !empty.is_empty() && self.rng.chance(1, 3) {
                    return Some(Op::RenameDir { from, to: self.pick_string(&empty)? });
                }
                let homes: Vec<String> = std::iter::once(String::new())
                    .chain(st.dirs.iter().filter(|d| !is_within(d, &from)).cloned())
                    .collect();
                let home = self.pick_string(&homes)?;
                Op::RenameDir { from, to: join(&home, &format!("r{}", self.serial())) }
            }
            Kind::Mkdir => {
                let dir = self.pick_dir(st);
                let mut path = join(&dir, &format!("m{}", self.serial()));
                if self.rng.chance(1, 3) {
                    path = join(&path, &format!("m{}", self.serial()));
                }
                Op::Mkdir { path }
            }
            Kind::Rmdir => Op::Rmdir { path: self.pick_string(&st.empty_dirs)? },
            Kind::ChmodPlus => {
                Op::Chmod { path: self.pick_file(st, |f| !f.exec)?.path.clone(), exec: true }
            }
            Kind::ChmodMinus => {
                Op::Chmod { path: self.pick_file(st, |f| f.exec)?.path.clone(), exec: false }
            }
            Kind::Symlink => {
                let dir = self.pick_real_dir(st);
                let path = join(&dir, &format!("ln{}", self.serial()));
                let target = self.symlink_target(st, &path);
                Op::Symlink { path, target }
            }
            Kind::RetargetSymlink => {
                let path = self.pick_string(&st.symlinks)?;
                let target = self.symlink_target(st, &path);
                Op::RetargetSymlink { path, target }
            }
            Kind::ReplaceWithSymlink => {
                let path = self.pick_file(st, |_| true)?.path.clone();
                let target = self.symlink_target(st, &path);
                Op::ReplaceWithSymlink { path, target }
            }
            Kind::ReplaceWithFile => Op::ReplaceWithFile {
                path: self.pick_string(&st.symlinks)?,
                content: self.content(false),
            },
            Kind::CopyPreserve => {
                let src = self.pick_file(st, |_| true)?.path.clone();
                // Over another file, or to a new name.
                let over = if self.rng.chance(1, 2) {
                    self.pick_file(st, |f| f.path != src).map(|f| f.path.clone())
                } else {
                    None
                };
                let dst = match over {
                    Some(dst) => dst,
                    None => {
                        let dir = self.pick_dir(st);
                        join(&dir, &format!("cp{}.txt", self.serial()))
                    }
                };
                Op::CopyPreserve { src, dst }
            }
            Kind::FileToDir => {
                let path = self.pick_file(st, |_| true)?.path.clone();
                let (child, binary) = self.fresh_name();
                Op::FileToDir { path, child, content: self.content(binary) }
            }
            Kind::DirToFile => {
                // Small directories only, and never the last few: one draw
                // must not wipe out most of the tree.
                if st.dirs.len() < 4 {
                    return None;
                }
                let small: Vec<String> = st
                    .dirs
                    .iter()
                    .filter(|d| {
                        let below = st.files.iter().filter(|f| is_within(&f.path, d)).count();
                        below <= 6
                    })
                    .cloned()
                    .collect();
                Op::DirToFile { path: self.pick_string(&small)?, content: self.content(false) }
            }
            Kind::HardLink => {
                let src = self.pick_file(st, |_| true)?.path.clone();
                let dir = self.pick_dir(st);
                Op::HardLink { src, dst: join(&dir, &format!("hl{}.txt", self.serial())) }
            }
            Kind::MmapWrite => {
                let file = self.pick_file(st, |f| f.size > 0)?;
                let offset = self.rng.below(file.size);
                let len = self.rng.between(1, (file.size - offset).min(64));
                Op::MmapWrite {
                    path: file.path.clone(),
                    offset,
                    seed: self.rng.next_u64(),
                    len: u32::try_from(len).unwrap_or(1),
                }
            }
            Kind::HandleOpen => {
                let free: Vec<u8> =
                    (0..HANDLE_SLOTS).filter(|s| !st.open_slots.contains(s)).collect();
                let slot = *self.rng.pick(&free)?;
                Op::HandleOpen { slot, path: self.pick_file(st, |_| true)?.path.clone() }
            }
            Kind::HandleWrite => {
                let slot = *self.rng.pick(&st.open_slots)?;
                Op::HandleWrite {
                    slot,
                    offset: self.rng.below(400),
                    seed: self.rng.next_u64(),
                    len: u32::try_from(self.rng.between(1, 120)).unwrap_or(1),
                }
            }
            Kind::HandleClose => Op::HandleClose { slot: *self.rng.pick(&st.open_slots)? },
            Kind::Touch => Op::Touch { path: self.pick_file(st, |_| true)?.path.clone() },
            Kind::EditGitignore => {
                let dir = self.pick_dir(st);
                let count = self.rng.between(1, 4);
                let mut text = String::new();
                for _ in 0..count {
                    text.push_str(IGNORE_PATTERNS[self.rng.index(IGNORE_PATTERNS.len())]);
                    text.push('\n');
                }
                Op::WriteText { path: join(&dir, ".gitignore"), text }
            }
            Kind::EditGitattributes => {
                // Never the root: the file there carries the rules that
                // decide how tracked content is converted.
                let dir = self.pick_string(&st.dirs)?;
                let count = self.rng.between(1, 3);
                let mut text = String::new();
                for _ in 0..count {
                    text.push_str(ATTRIBUTE_LINES[self.rng.index(ATTRIBUTE_LINES.len())]);
                    text.push('\n');
                }
                Op::WriteText { path: join(&dir, ".gitattributes"), text }
            }
            Kind::GitStatus => Op::Git(GitOp::Status),
            Kind::GitAdd => {
                let candidates: Vec<String> =
                    st.unstaged.iter().chain(&st.untracked).cloned().collect();
                Op::Git(GitOp::Add { path: self.pick_string(&candidates)? })
            }
            Kind::GitAddAll => {
                if st.unstaged.is_empty() && st.untracked.is_empty() && st.unmerged.is_empty() {
                    return None;
                }
                Op::Git(GitOp::AddAll)
            }
            Kind::GitAddUpdate => {
                if st.unstaged.is_empty() {
                    return None;
                }
                Op::Git(GitOp::AddUpdate)
            }
            Kind::GitRm => {
                let tracked: Vec<String> =
                    st.tracked.iter().filter(|p| is_plain(p)).cloned().collect();
                Op::Git(GitOp::Rm {
                    path: self.pick_string(&tracked)?,
                    cached: self.rng.chance(1, 3),
                    force: self.rng.chance(1, 2),
                    recursive: false,
                })
            }
            Kind::GitRmDir => {
                // Small directories only: one draw must not remove most of
                // the tree.
                let small: Vec<String> = st
                    .tracked_dirs
                    .iter()
                    .filter(|d| st.tracked.iter().filter(|p| is_within(p, d)).count() <= 6)
                    .cloned()
                    .collect();
                Op::Git(GitOp::Rm {
                    path: self.pick_string(&small)?,
                    cached: self.rng.chance(1, 3),
                    force: self.rng.chance(1, 2),
                    recursive: true,
                })
            }
            Kind::GitMv => {
                let from = self.pick_file(st, |f| st.tracked.contains(&f.path))?.path.clone();
                let dir = self.pick_real_dir(st);
                let (name, _) = self.fresh_name();
                Op::Git(GitOp::Mv { from, to: join(&dir, &name) })
            }
            Kind::GitMvDir => {
                let from = self.pick_string(&st.tracked_dirs)?;
                let homes: Vec<String> = std::iter::once(String::new())
                    .chain(st.dirs.iter().filter(|d| !is_within(d, &from)).cloned())
                    .collect();
                let home = self.pick_string(&homes)?;
                Op::Git(GitOp::Mv { from, to: join(&home, &format!("gd{}", self.serial())) })
            }
            Kind::GitCommit => {
                if st.staged.is_empty() || !st.unmerged.is_empty() {
                    return None;
                }
                Op::Git(GitOp::Commit { message })
            }
            Kind::GitCommitAll => {
                if (st.staged.is_empty() && st.unstaged.is_empty()) || !st.unmerged.is_empty() {
                    return None;
                }
                Op::Git(GitOp::CommitAll { message })
            }
            Kind::GitCommitAmend => {
                if st.head_oid.is_none() || !st.unmerged.is_empty() || st.in_progress.is_some() {
                    return None;
                }
                Op::Git(GitOp::CommitAmend { message })
            }
            Kind::GitCheckoutNewBranch => {
                // Git refuses every kind of checkout over unmerged entries.
                if !st.unmerged.is_empty() {
                    return None;
                }
                st.head_oid.as_ref()?;
                Op::Git(GitOp::CheckoutNewBranch { name: format!("gen/b{}", self.serial()) })
            }
            Kind::GitSwitch => {
                if !st.unmerged.is_empty() {
                    return None;
                }
                let others: Vec<String> = st
                    .branches
                    .iter()
                    .map(|(name, _)| name.clone())
                    .filter(|name| Some(name) != st.head_branch.as_ref())
                    .collect();
                Op::Git(GitOp::Switch { branch: self.pick_string(&others)? })
            }
            Kind::GitCheckoutDetached => {
                if !st.unmerged.is_empty() {
                    return None;
                }
                let mut revs: Vec<String> = st.recent.iter().skip(1).cloned().collect();
                revs.extend(st.branches.iter().map(|(_, oid)| oid.clone()));
                Op::Git(GitOp::CheckoutDetached { rev: self.pick_string(&revs)? })
            }
            Kind::GitCheckoutTag => {
                if !st.unmerged.is_empty() {
                    return None;
                }
                Op::Git(GitOp::CheckoutDetached { rev: self.pick_string(&st.tags)? })
            }
            Kind::GitCheckoutPath => {
                Op::Git(GitOp::CheckoutPath { path: self.pick_string(&st.unstaged)? })
            }
            Kind::GitRestoreStaged => {
                Op::Git(GitOp::RestoreStaged { path: self.pick_string(&st.staged)? })
            }
            Kind::GitResetSoft | Kind::GitResetMixed | Kind::GitResetHard => {
                st.head_oid.as_ref()?;
                let mode = match kind {
                    Kind::GitResetSoft => ResetMode::Soft,
                    Kind::GitResetMixed => ResetMode::Mixed,
                    _ => ResetMode::Hard,
                };
                // A soft reset to HEAD does nothing, so it always moves back.
                let back =
                    st.recent.len() > 1 && (mode == ResetMode::Soft || self.rng.chance(1, 3));
                if mode == ResetMode::Soft && !back {
                    return None;
                }
                let rev = if back { "HEAD~1" } else { "HEAD" };
                Op::Git(GitOp::Reset { mode, rev: rev.to_owned() })
            }
            Kind::GitStashPush | Kind::GitStashPushUntracked => {
                let include_untracked = kind == Kind::GitStashPushUntracked;
                let dirty = !st.staged.is_empty()
                    || !st.unstaged.is_empty()
                    || (include_untracked && !st.untracked.is_empty());
                if !dirty || !st.unmerged.is_empty() || st.head_oid.is_none() {
                    return None;
                }
                Op::Git(GitOp::StashPush { include_untracked })
            }
            Kind::GitStashPop | Kind::GitStashApply | Kind::GitStashDrop => {
                if st.stash_depth == 0 {
                    return None;
                }
                Op::Git(match kind {
                    Kind::GitStashPop => GitOp::StashPop,
                    Kind::GitStashApply => GitOp::StashApply,
                    _ => GitOp::StashDrop,
                })
            }
            Kind::GitCleanFd => {
                if st.untracked.is_empty() {
                    return None;
                }
                Op::Git(GitOp::Clean { ignored_too: false })
            }
            Kind::GitCleanFdx => {
                if st.untracked.is_empty() && st.ignored.is_empty() {
                    return None;
                }
                Op::Git(GitOp::Clean { ignored_too: true })
            }
            Kind::GitMerge => {
                if !st.unmerged.is_empty() {
                    return None;
                }
                Op::Git(GitOp::Merge { branch: self.other_branch(st)? })
            }
            Kind::GitRebase => {
                // Rebase refuses to start on a dirty tree.
                if !st.staged.is_empty() || !st.unstaged.is_empty() || !st.unmerged.is_empty() {
                    return None;
                }
                Op::Git(GitOp::Rebase { upstream: self.other_branch(st)? })
            }
            Kind::GitCherryPick => {
                // Cherry-pick refuses to start over staged changes.
                if !st.unmerged.is_empty() || !st.staged.is_empty() {
                    return None;
                }
                let tips: Vec<String> = st
                    .branches
                    .iter()
                    .filter(|(_, oid)| !st.recent.contains(oid))
                    .map(|(_, oid)| oid.clone())
                    .collect();
                Op::Git(GitOp::CherryPick { rev: self.pick_string(&tips)? })
            }
            Kind::GitRevert => {
                if !st.staged.is_empty() || !st.unmerged.is_empty() {
                    return None;
                }
                let recent: Vec<String> = st.recent.iter().take(5).cloned().collect();
                Op::Git(GitOp::Revert { rev: self.pick_string(&recent)? })
            }
            Kind::GitTag => {
                st.head_oid.as_ref()?;
                Op::Git(GitOp::Tag {
                    name: format!("gen-t{}", self.serial()),
                    annotated: self.rng.chance(1, 2),
                })
            }
            Kind::GitWriteTree => {
                if !st.unmerged.is_empty() {
                    return None;
                }
                Op::Git(GitOp::WriteTree)
            }
            Kind::GitUpdateIndexRefresh => Op::Git(GitOp::UpdateIndexRefresh),
            Kind::UntrackedProbe => {
                // In a directory git already has a cached listing of, or in
                // a new one below it.
                let mut dir = self.pick_real_dir(st);
                if self.rng.chance(1, 3) {
                    dir = join(&dir, &format!("pd{}", self.serial()));
                }
                let path = join(&dir, &format!("probe{}.txt", self.serial()));
                let content = Content::text(self.rng.next_u64(), 40);
                self.pending.push_back(Op::Git(GitOp::Status));
                self.pending.push_back(Op::Delete { path: path.clone() });
                if self.rng.chance(1, 2) {
                    // Something other than status that consumes the
                    // fsmonitor answer and writes the index.
                    self.pending.push_back(Op::Git(GitOp::UpdateIndexRefresh));
                }
                self.pending.push_back(Op::Git(GitOp::Status));
                Op::Create { path, content }
            }
            Kind::ConflictingRevert => {
                // Needs an index with nothing staged, so that each commit
                // holds the one file and the revert is allowed to start.
                if st.head_oid.is_none() || !st.staged.is_empty() || !st.unmerged.is_empty() {
                    return None;
                }
                let path = self
                    .pick_file(st, |f| st.tracked.contains(&f.path) && !f.path.ends_with(".bin"))?
                    .path
                    .clone();
                let mut steps = VecDeque::new();
                for _ in 0..2 {
                    let len = u32::try_from(self.rng.between(40, 400)).unwrap_or(40);
                    let content = Content::text(self.rng.next_u64(), len);
                    steps.push_back(Op::Overwrite { path: path.clone(), content });
                    steps.push_back(Op::Git(GitOp::Add { path: path.clone() }));
                    steps.push_back(Op::Git(GitOp::Commit { message: message.clone() }));
                }
                let first = steps.pop_front()?;
                self.pending.extend(steps);
                self.pending.push_back(Op::Git(GitOp::Revert { rev: "HEAD~1".into() }));
                first
            }
            Kind::SubjectEvent => {
                Op::SubjectEvent { name: self.pick_string(&self.events.clone())? }
            }
            Kind::ResolveByAdd => {
                let unmerged: Vec<String> = st.unmerged.iter().cloned().collect();
                let path = self.pick_string(&unmerged)?;
                // A conflict where one side deleted the file is resolved by
                // removing it; everything else by adding what is there.
                if st.exists(&path) {
                    Op::Git(GitOp::Add { path })
                } else {
                    Op::Git(GitOp::Rm { path, cached: false, force: false, recursive: false })
                }
            }
            Kind::ResolveByOverwrite => {
                let present: Vec<String> = st
                    .unmerged
                    .iter()
                    .filter(|p| st.files.iter().any(|f| &f.path == *p))
                    .cloned()
                    .collect();
                Op::Overwrite { path: self.pick_string(&present)?, content: self.content(false) }
            }
            Kind::Continue => Op::Git(match st.in_progress? {
                // A merge is concluded by committing.
                InProgress::Merge => GitOp::Commit { message },
                InProgress::Rebase => GitOp::RebaseContinue,
                InProgress::CherryPick => GitOp::CherryPickContinue,
                InProgress::Revert => GitOp::RevertContinue,
            }),
            Kind::Abort => Op::Git(match st.in_progress? {
                InProgress::Merge => GitOp::MergeAbort,
                InProgress::Rebase => GitOp::RebaseAbort,
                InProgress::CherryPick => GitOp::CherryPickAbort,
                InProgress::Revert => GitOp::RevertAbort,
            }),
            Kind::ConcludeEmpty => {
                st.in_progress?;
                Op::Git(GitOp::CommitAllowEmpty { message })
            }
            Kind::Skip => Op::Git(match st.in_progress? {
                InProgress::Merge => return None,
                InProgress::Rebase => GitOp::RebaseSkip,
                InProgress::CherryPick => GitOp::CherryPickSkip,
                InProgress::Revert => GitOp::RevertSkip,
            }),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use super::*;

    fn state() -> RefState {
        let mut st = RefState::default();
        for (i, name) in
            ["a.txt", "src/b.rs", "src/deep/c.md", "run.sh", "x.bin", "y.txt"].iter().enumerate()
        {
            st.files.push(FileInfo { path: (*name).to_owned(), size: 100, exec: i == 3 });
            st.tracked.insert((*name).to_owned());
        }
        st.dirs = vec!["src".into(), "src/deep".into(), "empty".into(), "other".into()];
        st.empty_dirs = vec!["empty".into(), "other".into()];
        st.tracked_dirs = vec!["src".into(), "src/deep".into()];
        st.head_branch = Some("main".into());
        st.head_oid = Some("a".repeat(40));
        st.recent = vec!["a".repeat(40), "b".repeat(40)];
        st.branches = vec![("main".into(), "a".repeat(40)), ("feature".into(), "c".repeat(40))];
        st
    }

    /// A reference state with every shape the generator can act on: tracked
    /// and untracked files, local changes, symlinks to a file and to a
    /// directory, a stash, branches and tags.
    fn rich_state() -> RefState {
        let mut st = state();
        st.files.push(FileInfo { path: "u.txt".into(), size: 100, exec: false });
        st.symlinks = vec!["link-a".into(), "src/link-dir".into()];
        st.dir_links = vec!["src/link-dir".into()];
        st.tracked.insert("link-a".into());
        st.untracked = vec!["u.txt".into()];
        st.unstaged = vec!["a.txt".into()];
        st.staged = vec!["y.txt".into()];
        st.tags = vec!["v0.1".into()];
        st.stash_depth = 1;
        st
    }

    #[test]
    fn same_seed_same_operations() {
        let st = rich_state();
        let mut a = Generator::new(11, Profile::All);
        let mut b = Generator::new(11, Profile::All);
        for step in 0..300 {
            assert_eq!(a.next(&st, step), b.next(&st, step));
        }
        let mut c = Generator::new(12, Profile::All);
        let differs = (0..50).any(|step| a.next(&st, step) != c.next(&st, step));
        assert!(differs);
    }

    #[test]
    fn profiles_restrict_the_operation_family() {
        let st = rich_state();
        let mut files = Generator::new(1, Profile::Files);
        let mut git = Generator::new(1, Profile::Git);
        for step in 0..600 {
            assert!(!files.next(&st, step).is_git());
            assert!(git.next(&st, step).is_git());
        }
    }

    #[test]
    fn inapplicable_operations_are_not_generated() {
        // A clean tree with nothing staged, no stash, no symlinks, no
        // handles, no tags.
        let st = state();
        let mut g = Generator::new(5, Profile::All);
        let mut previous: Option<Op> = None;
        for step in 0..2000 {
            let op = g.next(&st, step);
            // A sequence brings about the state its later steps need: a
            // rewrite makes the add applicable, the add the commit.
            let prepared = match (&previous, &op) {
                (Some(Op::Overwrite { path: a, .. }), Op::Git(GitOp::Add { path: b })) => a == b,
                (Some(Op::Git(GitOp::Add { .. })), Op::Git(GitOp::Commit { .. })) => true,
                _ => false,
            };
            previous = Some(op.clone());
            if prepared {
                continue;
            }
            match op {
                Op::Git(
                    GitOp::Commit { .. }
                    | GitOp::CommitAll { .. }
                    | GitOp::CommitAllowEmpty { .. }
                    | GitOp::StashPop
                    | GitOp::StashApply
                    | GitOp::StashDrop
                    | GitOp::StashPush { .. }
                    | GitOp::RestoreStaged { .. }
                    | GitOp::CheckoutPath { .. }
                    | GitOp::Add { .. }
                    | GitOp::AddAll
                    | GitOp::AddUpdate
                    | GitOp::Clean { .. }
                    | GitOp::MergeAbort
                    | GitOp::RebaseContinue
                    | GitOp::RebaseAbort
                    | GitOp::RebaseSkip
                    | GitOp::CherryPickContinue
                    | GitOp::CherryPickAbort
                    | GitOp::CherryPickSkip
                    | GitOp::RevertContinue
                    | GitOp::RevertAbort
                    | GitOp::RevertSkip,
                ) => panic!("generated an operation that cannot apply at step {step}"),
                Op::RetargetSymlink { .. }
                | Op::ReplaceWithFile { .. }
                | Op::HandleWrite { .. }
                | Op::HandleClose { .. }
                | Op::SubjectEvent { .. } => {
                    panic!("generated an operation without a target at step {step}")
                }
                Op::Git(GitOp::Merge { branch } | GitOp::Rebase { upstream: branch }) => {
                    assert_eq!(branch, "feature");
                }
                Op::Git(GitOp::CheckoutDetached { rev }) => assert_eq!(rev.len(), 40, "no tags"),
                Op::WriteText { path, .. } => {
                    assert_ne!(path, ".gitattributes", "the root attributes are never rewritten");
                }
                Op::Symlink { path, target } | Op::ReplaceWithSymlink { path, target } => {
                    assert!(!parent(&path).is_empty() || target != "..", "{path} -> {target}");
                }
                Op::Git(GitOp::Rm { path, .. }) => assert!(is_plain(&path)),
                _ => {}
            }
        }
    }

    #[test]
    fn conflicts_steer_towards_resolution() {
        let mut st = state();
        st.in_progress = Some(InProgress::Rebase);
        st.unmerged.insert("a.txt".into());
        st.unmerged.insert("gone.txt".into());
        let mut g = Generator::new(9, Profile::All);
        let mut resolved = 0;
        let mut removed = 0;
        for step in 0..400 {
            match g.next(&st, step) {
                Op::Git(GitOp::Add { path }) if path == "a.txt" => resolved += 1,
                Op::Git(GitOp::Rm { path, .. }) if path == "gone.txt" => removed += 1,
                Op::Git(GitOp::RebaseContinue) => panic!("continue with unmerged paths"),
                Op::Git(
                    GitOp::Merge { .. }
                    | GitOp::Rebase { .. }
                    | GitOp::CherryPick { .. }
                    | GitOp::Revert { .. }
                    | GitOp::Switch { .. }
                    | GitOp::CheckoutDetached { .. }
                    | GitOp::CommitAmend { .. },
                ) => panic!("history operation generated while a rebase is unfinished"),
                _ => {}
            }
        }
        assert!(resolved > 20, "resolved {resolved}");
        assert!(removed > 20, "removed {removed}");

        st.unmerged.clear();
        let continues = (0..400)
            .filter(|step| matches!(g.next(&st, *step), Op::Git(GitOp::RebaseContinue)))
            .count();
        assert!(continues > 100, "continues {continues}");
    }

    fn count(st: &RefState, seed: u64, draws: u64, hit: impl Fn(&Op) -> bool) -> usize {
        let mut g = Generator::new(seed, Profile::All);
        (0..draws).filter(|step| hit(&g.next(st, *step))).count()
    }

    /// States in which the obvious conclusion is one git refuses. The
    /// generator must spend its draws on what gets the run out of them.
    #[test]
    fn stuck_states_steer_towards_what_git_accepts() {
        // A rebase with everything resolved and an unrelated unstaged
        // change: `rebase --continue` is refused until that is gone.
        let mut st = state();
        st.in_progress = Some(InProgress::Rebase);
        st.unstaged = vec!["a.txt".into()];
        let cleans = count(&st, 1, 400, |op| {
            matches!(op, Op::Git(GitOp::AddUpdate | GitOp::CheckoutPath { .. }))
        });
        let continues = count(&st, 1, 400, |op| matches!(op, Op::Git(GitOp::RebaseContinue)));
        assert!(cleans > 120, "cleans {cleans}");
        assert!(continues > 0 && continues < cleans / 4, "continues {continues}");

        // A cherry-pick or revert whose resolution left nothing staged:
        // `--continue` is refused, `--skip` and an empty commit are not.
        for (op, skip) in [
            (InProgress::CherryPick, GitOp::CherryPickSkip),
            (InProgress::Revert, GitOp::RevertSkip),
        ] {
            let mut st = state();
            st.in_progress = Some(op);
            let skips = count(&st, 2, 400, |o| *o == Op::Git(skip.clone()));
            let empties =
                count(&st, 2, 400, |o| matches!(o, Op::Git(GitOp::CommitAllowEmpty { .. })));
            assert!(skips > 80 && empties > 40, "{op:?}: skips {skips}, empties {empties}");
            st.staged = vec!["a.txt".into()];
            let continues = count(&st, 2, 400, |o| {
                matches!(o, Op::Git(GitOp::CherryPickContinue | GitOp::RevertContinue))
            });
            assert!(continues > 100, "{op:?}: continues {continues}");
        }

        // Unmerged paths and nothing in progress, as after a stash that did
        // not apply: only resolving gets out.
        let mut st = state();
        st.unmerged.insert("a.txt".into());
        let resolves = count(&st, 3, 400, |op| {
            matches!(op, Op::Git(GitOp::Add { path }) if path == "a.txt")
                || matches!(op, Op::Overwrite { path, .. } if path == "a.txt")
        });
        assert!(resolves > 60, "resolves {resolves}");
        let refused = count(&st, 3, 400, |op| {
            matches!(
                op,
                Op::Git(
                    GitOp::Switch { .. }
                        | GitOp::CheckoutDetached { .. }
                        | GitOp::CheckoutNewBranch { .. }
                        | GitOp::Merge { .. }
                        | GitOp::Commit { .. }
                )
            )
        });
        assert_eq!(refused, 0);
    }

    #[test]
    fn merges_and_rebases_prefer_branches_with_something_to_bring() {
        let mut st = state();
        st.branches.push(("merged".into(), "b".repeat(40)));
        st.no_merged = vec!["feature".into()];
        let onto = |name: &'static str| {
            move |op: &Op| {
                matches!(op, Op::Git(GitOp::Merge { branch } | GitOp::Rebase { upstream: branch })
                    if branch == name)
            }
        };
        let ahead = count(&st, 4, 1000, onto("feature"));
        let merged = count(&st, 4, 1000, onto("merged"));
        assert!(ahead > 6 * merged && merged > 0, "ahead {ahead}, merged {merged}");
    }

    /// Shapes stock git reports differently from anything else, each named
    /// in the research traps or in the architecture's description of the
    /// oracle. Every one must be reachable.
    #[test]
    fn every_listed_shape_is_generated() {
        let st = rich_state();
        let is_file = |p: &str| st.files.iter().any(|f| f.path == p);
        let is_symlink = |p: &str| st.symlinks.iter().any(|s| s == p);
        let is_dir = |p: &str| st.dirs.iter().any(|d| d == p);
        let wanted: [&str; 16] = [
            "file replaced by a symlink at the same path",
            "symlink replaced by a file at the same path",
            "rename of a symlink",
            "rename onto an existing symlink",
            "rename of a directory onto an existing empty directory",
            "create below a symlinked directory",
            "git mv of a directory",
            "git rm -r of a directory",
            "checkout of a tag",
            "commit --amend",
            "stash apply",
            ".gitattributes edit",
            "timestamp-preserving copy over an existing file",
            "untracked file, status, delete, status",
            "subject event",
            "two rewrites of one file, then a revert of the first",
        ];
        let mut seen: BTreeMap<&str, u64> = wanted.iter().map(|name| (*name, 0)).collect();
        let mut hit = |i: usize| *seen.entry(wanted[i]).or_default() += 1;

        // Half the draws with something staged, half with a clean index,
        // which some sequences need to start.
        let mut unstaged_only = st.clone();
        unstaged_only.staged.clear();
        for seed in 0..20 {
            let mut generator =
                Generator::new(seed, Profile::All).with_events(vec!["remount".into()]);
            let state = if seed % 2 == 0 { &st } else { &unstaged_only };
            let mut recent: Vec<Op> = Vec::new();
            for step in 0..1000 {
                let op = generator.next(state, step);
                match &op {
                    Op::ReplaceWithSymlink { path, .. } if is_file(path) => hit(0),
                    Op::ReplaceWithFile { path, .. } if is_symlink(path) => hit(1),
                    Op::RenameFile { from, .. } if is_symlink(from) => hit(2),
                    Op::RenameOver { from, to } => {
                        if is_symlink(from) {
                            hit(2);
                        }
                        if is_symlink(to) {
                            hit(3);
                        }
                    }
                    Op::RenameDir { from, to } if is_dir(to) => {
                        assert!(st.empty_dirs.contains(to) && from != to, "{from} -> {to}");
                        hit(4);
                    }
                    Op::Create { path, .. } if path.starts_with("src/link-dir/") => hit(5),
                    Op::Git(GitOp::Mv { from, .. }) if is_dir(from) => hit(6),
                    Op::Git(GitOp::Rm { path, recursive: true, .. }) if is_dir(path) => hit(7),
                    Op::Git(GitOp::CheckoutDetached { rev }) if rev == "v0.1" => hit(8),
                    Op::Git(GitOp::CommitAmend { .. }) => hit(9),
                    Op::Git(GitOp::StashApply) => hit(10),
                    Op::WriteText { path, .. } if path.ends_with("/.gitattributes") => hit(11),
                    Op::CopyPreserve { dst, .. } if is_file(dst) => hit(12),
                    Op::SubjectEvent { name } if name == "remount" => hit(14),
                    _ => {}
                }
                recent.push(op);
                // The sequence, in one piece: nothing is drawn in between.
                let tail = |n: usize| recent.len().checked_sub(n).map(|at| &recent[at..]);
                let short = matches!(
                    tail(4),
                    Some([
                        Op::Create { path, .. },
                        Op::Git(GitOp::Status),
                        Op::Delete { path: gone },
                        Op::Git(GitOp::Status),
                    ]) if path == gone
                );
                let long = matches!(
                    tail(5),
                    Some([
                        Op::Create { path, .. },
                        Op::Git(GitOp::Status),
                        Op::Delete { path: gone },
                        Op::Git(GitOp::UpdateIndexRefresh),
                        Op::Git(GitOp::Status),
                    ]) if path == gone
                );
                if short || long {
                    hit(13);
                }
                if let Some(
                    [
                        Op::Overwrite { path: a, .. },
                        Op::Git(GitOp::Add { .. }),
                        Op::Git(GitOp::Commit { .. }),
                        Op::Overwrite { path: b, .. },
                        Op::Git(GitOp::Add { .. }),
                        Op::Git(GitOp::Commit { .. }),
                        Op::Git(GitOp::Revert { rev }),
                    ],
                ) = tail(7)
                    && a == b
                    && rev == "HEAD~1"
                {
                    hit(15);
                }
            }
        }
        let never: Vec<&str> =
            seen.iter().filter(|(_, count)| **count == 0).map(|(name, _)| *name).collect();
        assert!(never.is_empty(), "never generated in 20,000 draws: {never:#?}\nseen: {seen:#?}");
    }

    #[test]
    fn events_are_only_drawn_when_declared() {
        let st = rich_state();
        assert_eq!(count(&st, 6, 2000, |op| matches!(op, Op::SubjectEvent { .. })), 0);
    }

    #[test]
    fn path_helpers() {
        assert_eq!(parent("a/b/c"), "a/b");
        assert_eq!(parent("c"), "");
        assert_eq!(basename("a/b/c"), "c");
        assert_eq!(join("", "x"), "x");
        assert_eq!(join("a", "x"), "a/x");
        assert!(is_within("a/b", "a") && is_within("a", "a") && !is_within("ab", "a"));
        assert!(!is_plain("x/.gitignore") && !is_plain(".gitattributes") && is_plain("x/y"));
    }
}
