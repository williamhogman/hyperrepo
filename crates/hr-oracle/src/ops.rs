//! The operation vocabulary.
//!
//! An operation is pure data: it names paths relative to the worktree root and
//! carries everything needed to apply it again. That is what makes a recorded
//! run replayable and shrinkable without the generator.

use serde::{Deserialize, Serialize};

use crate::rng::Rng;

/// Deterministic file content, stored as a recipe instead of bytes so that
/// replay files stay small and readable.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Content {
    pub seed: u64,
    pub len: u32,
    pub kind: ContentKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ContentKind {
    /// Short lines of words. Line oriented so that merges and rebases have
    /// something to merge.
    Text,
    /// Arbitrary bytes, NUL included, so git treats the file as binary.
    Binary,
}

const WORDS: &[&str] = &[
    "alpha", "bravo", "charlie", "delta", "echo", "foxtrot", "golf", "hotel", "india", "juliet",
    "kilo", "lima", "mike", "november", "oscar", "papa", "quebec", "romeo", "sierra", "tango",
    "uniform", "victor", "whiskey", "xray", "yankee", "zulu", "const", "let", "fn", "return",
    "import", "export", "=>", "{", "}", "();", "//", "0", "1", "42",
];

impl Content {
    #[must_use]
    pub fn text(seed: u64, len: u32) -> Self {
        Self { seed, len, kind: ContentKind::Text }
    }

    #[must_use]
    pub fn binary(seed: u64, len: u32) -> Self {
        Self { seed, len, kind: ContentKind::Binary }
    }

    /// The bytes this recipe stands for. Exactly `len` bytes.
    #[must_use]
    pub fn bytes(&self) -> Vec<u8> {
        let len = self.len as usize;
        let mut rng = Rng::new(self.seed);
        match self.kind {
            ContentKind::Binary => {
                let mut buf = vec![0u8; len];
                rng.fill(&mut buf);
                // A leading NUL makes git classify even a tiny file as binary.
                if let Some(first) = buf.first_mut() {
                    *first = 0;
                }
                buf
            }
            ContentKind::Text => {
                let mut buf = Vec::with_capacity(len + 16);
                while buf.len() < len {
                    let words = rng.between(1, 8);
                    for i in 0..words {
                        if i > 0 {
                            buf.push(b' ');
                        }
                        buf.extend_from_slice(WORDS[rng.index(WORDS.len())].as_bytes());
                    }
                    buf.push(b'\n');
                }
                buf.truncate(len);
                if let Some(last) = buf.last_mut() {
                    *last = b'\n';
                }
                buf
            }
        }
    }
}

/// One step of a run. File operations act on the working tree through plain
/// system calls; `Git` runs the stock git binary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "op", rename_all = "snake_case")]
pub enum Op {
    /// Create a new file. Missing parent directories are created.
    Create {
        path: String,
        content: Content,
    },
    /// Write literal text, creating or replacing the file. Used for
    /// `.gitignore` edits, where the exact bytes matter to a reader.
    WriteText {
        path: String,
        text: String,
    },
    /// Truncate an existing file and write new content.
    Overwrite {
        path: String,
        content: Content,
    },
    Append {
        path: String,
        content: Content,
    },
    Truncate {
        path: String,
        len: u64,
    },
    /// Rewrite an existing file in place with different content of the same
    /// size. With `restore_mtime` the previous mtime is put back afterwards,
    /// as a timestamp-preserving copy would.
    RewriteSameSize {
        path: String,
        seed: u64,
        restore_mtime: bool,
    },
    Delete {
        path: String,
    },
    RenameFile {
        from: String,
        to: String,
    },
    /// Rename onto an existing file, replacing it.
    RenameOver {
        from: String,
        to: String,
    },
    RenameDir {
        from: String,
        to: String,
    },
    Mkdir {
        path: String,
    },
    Rmdir {
        path: String,
    },
    Chmod {
        path: String,
        exec: bool,
    },
    Symlink {
        path: String,
        target: String,
    },
    RetargetSymlink {
        path: String,
        target: String,
    },
    /// Replace a file with a directory that holds one new file.
    FileToDir {
        path: String,
        child: String,
        content: Content,
    },
    /// Replace a directory and everything in it with a file.
    DirToFile {
        path: String,
        content: Content,
    },
    HardLink {
        src: String,
        dst: String,
    },
    /// Write through a shared writable mapping, then msync and unmap.
    MmapWrite {
        path: String,
        offset: u64,
        seed: u64,
        len: u32,
    },
    /// Open a file for writing and keep the handle in `slot`. Together with
    /// `HandleWrite` this models a write through a handle that was opened
    /// before an earlier observation.
    HandleOpen {
        slot: u8,
        path: String,
    },
    HandleWrite {
        slot: u8,
        offset: u64,
        seed: u64,
        len: u32,
    },
    HandleClose {
        slot: u8,
    },
    /// Set mtime to now without changing content.
    Touch {
        path: String,
    },
    /// Replace a file or symlink with a symlink at the same path. Git
    /// reports a tracked path whose type changed this way as a type change.
    ReplaceWithSymlink {
        path: String,
        target: String,
    },
    /// Replace a symlink with a regular file at the same path.
    ReplaceWithFile {
        path: String,
        content: Content,
    },
    /// What `cp -p` does: copy content, executable bit and mtime of `src` to
    /// `dst`. An existing `dst` is rewritten in place and ends up with the
    /// mtime of another file, which may be older than the one it had.
    CopyPreserve {
        src: String,
        dst: String,
    },
    /// Run an event the subject's provider declared (a remount, an agent
    /// kill, a cache drop). Applied to the subject only; the reference twin
    /// does nothing. Afterwards the twins must still be equal.
    SubjectEvent {
        name: String,
    },
    Git(GitOp),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ResetMode {
    Soft,
    Mixed,
    Hard,
}

/// A stock git command. Exit code and output are observations.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "git", rename_all = "snake_case")]
pub enum GitOp {
    Status,
    Add {
        path: String,
    },
    AddAll,
    AddUpdate,
    Rm {
        path: String,
        cached: bool,
        force: bool,
        /// `-r`, for a directory. Absent in replay files written before
        /// directories could be removed.
        #[serde(default, skip_serializing_if = "std::ops::Not::not")]
        recursive: bool,
    },
    Mv {
        from: String,
        to: String,
    },
    Commit {
        message: String,
    },
    CommitAll {
        message: String,
    },
    CommitAmend {
        message: String,
    },
    /// Concludes a cherry-pick or revert whose resolution left nothing to
    /// commit.
    CommitAllowEmpty {
        message: String,
    },
    CheckoutNewBranch {
        name: String,
    },
    Switch {
        branch: String,
    },
    CheckoutDetached {
        rev: String,
    },
    CheckoutPath {
        path: String,
    },
    RestoreStaged {
        path: String,
    },
    Reset {
        mode: ResetMode,
        rev: String,
    },
    StashPush {
        include_untracked: bool,
    },
    StashPop,
    StashApply,
    StashDrop,
    Clean {
        ignored_too: bool,
    },
    Merge {
        branch: String,
    },
    MergeAbort,
    Rebase {
        upstream: String,
    },
    RebaseContinue,
    RebaseAbort,
    RebaseSkip,
    CherryPick {
        rev: String,
    },
    CherryPickContinue,
    CherryPickAbort,
    CherryPickSkip,
    Revert {
        rev: String,
    },
    RevertContinue,
    RevertAbort,
    RevertSkip,
    Tag {
        name: String,
        annotated: bool,
    },
    WriteTree,
    UpdateIndexRefresh,
}

fn strings(args: &[&str]) -> Vec<String> {
    args.iter().map(|s| (*s).to_owned()).collect()
}

impl GitOp {
    /// Arguments after `git`. Paths always follow `--` so that a path can
    /// never be read as an option or a revision.
    #[must_use]
    pub fn argv(&self) -> Vec<String> {
        match self {
            Self::Status => strings(&["status"]),
            Self::Add { path } => strings(&["add", "--", path]),
            Self::AddAll => strings(&["add", "-A"]),
            Self::AddUpdate => strings(&["add", "-u"]),
            Self::Rm { path, cached, force, recursive } => {
                let mut v = strings(&["rm"]);
                if *recursive {
                    v.push("-r".into());
                }
                if *cached {
                    v.push("--cached".into());
                }
                if *force {
                    v.push("-f".into());
                }
                v.extend(strings(&["--", path]));
                v
            }
            Self::Mv { from, to } => strings(&["mv", "--", from, to]),
            Self::Commit { message } => strings(&["commit", "-m", message]),
            Self::CommitAll { message } => strings(&["commit", "-a", "-m", message]),
            Self::CommitAmend { message } => strings(&["commit", "--amend", "-m", message]),
            Self::CommitAllowEmpty { message } => {
                strings(&["commit", "--allow-empty", "-m", message])
            }
            Self::CheckoutNewBranch { name } => strings(&["checkout", "-b", name]),
            Self::Switch { branch } => strings(&["switch", branch]),
            Self::CheckoutDetached { rev } => strings(&["checkout", rev, "--"]),
            Self::CheckoutPath { path } => strings(&["checkout", "--", path]),
            Self::RestoreStaged { path } => strings(&["restore", "--staged", "--", path]),
            Self::Reset { mode, rev } => {
                let flag = match mode {
                    ResetMode::Soft => "--soft",
                    ResetMode::Mixed => "--mixed",
                    ResetMode::Hard => "--hard",
                };
                strings(&["reset", flag, rev, "--"])
            }
            Self::StashPush { include_untracked } => {
                if *include_untracked {
                    strings(&["stash", "push", "-u"])
                } else {
                    strings(&["stash", "push"])
                }
            }
            Self::StashPop => strings(&["stash", "pop"]),
            Self::StashApply => strings(&["stash", "apply"]),
            Self::StashDrop => strings(&["stash", "drop"]),
            Self::Clean { ignored_too } => {
                strings(&["clean", if *ignored_too { "-fdx" } else { "-fd" }])
            }
            Self::Merge { branch } => strings(&["merge", "--no-edit", branch]),
            Self::MergeAbort => strings(&["merge", "--abort"]),
            Self::Rebase { upstream } => strings(&["rebase", upstream]),
            Self::RebaseContinue => strings(&["rebase", "--continue"]),
            Self::RebaseAbort => strings(&["rebase", "--abort"]),
            Self::RebaseSkip => strings(&["rebase", "--skip"]),
            Self::CherryPick { rev } => strings(&["cherry-pick", rev]),
            Self::CherryPickContinue => strings(&["cherry-pick", "--continue"]),
            Self::CherryPickAbort => strings(&["cherry-pick", "--abort"]),
            Self::CherryPickSkip => strings(&["cherry-pick", "--skip"]),
            Self::Revert { rev } => strings(&["revert", "--no-edit", rev]),
            Self::RevertContinue => strings(&["revert", "--continue"]),
            Self::RevertAbort => strings(&["revert", "--abort"]),
            Self::RevertSkip => strings(&["revert", "--skip"]),
            Self::Tag { name, annotated } => {
                if *annotated {
                    strings(&["tag", "-a", "-m", name, name])
                } else {
                    strings(&["tag", name])
                }
            }
            Self::WriteTree => strings(&["write-tree"]),
            Self::UpdateIndexRefresh => strings(&["update-index", "--refresh"]),
        }
    }
}

impl GitOp {
    /// Stable name of the command, `git_` plus the serialized tag.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Status => "git_status",
            Self::Add { .. } => "git_add",
            Self::AddAll => "git_add_all",
            Self::AddUpdate => "git_add_update",
            Self::Rm { .. } => "git_rm",
            Self::Mv { .. } => "git_mv",
            Self::Commit { .. } => "git_commit",
            Self::CommitAll { .. } => "git_commit_all",
            Self::CommitAmend { .. } => "git_commit_amend",
            Self::CommitAllowEmpty { .. } => "git_commit_allow_empty",
            Self::CheckoutNewBranch { .. } => "git_checkout_new_branch",
            Self::Switch { .. } => "git_switch",
            Self::CheckoutDetached { .. } => "git_checkout_detached",
            Self::CheckoutPath { .. } => "git_checkout_path",
            Self::RestoreStaged { .. } => "git_restore_staged",
            Self::Reset { .. } => "git_reset",
            Self::StashPush { .. } => "git_stash_push",
            Self::StashPop => "git_stash_pop",
            Self::StashApply => "git_stash_apply",
            Self::StashDrop => "git_stash_drop",
            Self::Clean { .. } => "git_clean",
            Self::Merge { .. } => "git_merge",
            Self::MergeAbort => "git_merge_abort",
            Self::Rebase { .. } => "git_rebase",
            Self::RebaseContinue => "git_rebase_continue",
            Self::RebaseAbort => "git_rebase_abort",
            Self::RebaseSkip => "git_rebase_skip",
            Self::CherryPick { .. } => "git_cherry_pick",
            Self::CherryPickContinue => "git_cherry_pick_continue",
            Self::CherryPickAbort => "git_cherry_pick_abort",
            Self::CherryPickSkip => "git_cherry_pick_skip",
            Self::Revert { .. } => "git_revert",
            Self::RevertContinue => "git_revert_continue",
            Self::RevertAbort => "git_revert_abort",
            Self::RevertSkip => "git_revert_skip",
            Self::Tag { .. } => "git_tag",
            Self::WriteTree => "git_write_tree",
            Self::UpdateIndexRefresh => "git_update_index_refresh",
        }
    }
}

impl Op {
    /// Stable name of the operation kind, for coverage counts and reports.
    /// It is the serialized tag; a unit test keeps the two from drifting.
    #[must_use]
    pub fn kind(&self) -> &'static str {
        match self {
            Self::Create { .. } => "create",
            Self::WriteText { .. } => "write_text",
            Self::Overwrite { .. } => "overwrite",
            Self::Append { .. } => "append",
            Self::Truncate { .. } => "truncate",
            Self::RewriteSameSize { .. } => "rewrite_same_size",
            Self::Delete { .. } => "delete",
            Self::RenameFile { .. } => "rename_file",
            Self::RenameOver { .. } => "rename_over",
            Self::RenameDir { .. } => "rename_dir",
            Self::Mkdir { .. } => "mkdir",
            Self::Rmdir { .. } => "rmdir",
            Self::Chmod { .. } => "chmod",
            Self::Symlink { .. } => "symlink",
            Self::RetargetSymlink { .. } => "retarget_symlink",
            Self::FileToDir { .. } => "file_to_dir",
            Self::DirToFile { .. } => "dir_to_file",
            Self::HardLink { .. } => "hard_link",
            Self::MmapWrite { .. } => "mmap_write",
            Self::HandleOpen { .. } => "handle_open",
            Self::HandleWrite { .. } => "handle_write",
            Self::HandleClose { .. } => "handle_close",
            Self::Touch { .. } => "touch",
            Self::ReplaceWithSymlink { .. } => "replace_with_symlink",
            Self::ReplaceWithFile { .. } => "replace_with_file",
            Self::CopyPreserve { .. } => "copy_preserve",
            Self::SubjectEvent { .. } => "subject_event",
            Self::Git(git) => git.kind(),
        }
    }

    #[must_use]
    pub fn is_git(&self) -> bool {
        matches!(self, Self::Git(_))
    }

    /// One line for humans.
    #[must_use]
    pub fn describe(&self) -> String {
        match self {
            Self::Git(g) => format!("git {}", g.argv().join(" ")),
            other => serde_json::to_string(other).unwrap_or_else(|_| format!("{other:?}")),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn content_is_deterministic_and_exact() {
        for len in [0u32, 1, 2, 17, 4096] {
            for kind in [ContentKind::Text, ContentKind::Binary] {
                let c = Content { seed: 9, len, kind };
                assert_eq!(c.bytes().len(), len as usize);
                assert_eq!(c.bytes(), c.bytes());
            }
        }
        assert_ne!(Content::text(1, 64).bytes(), Content::text(2, 64).bytes());
        assert!(Content::text(5, 300).bytes().ends_with(b"\n"));
        assert_eq!(Content::binary(5, 300).bytes()[0], 0);
    }

    #[test]
    fn ops_round_trip_through_json() {
        let ops = vec![
            Op::Create { path: "a/b.txt".into(), content: Content::text(1, 10) },
            Op::RewriteSameSize { path: "x".into(), seed: 3, restore_mtime: true },
            Op::Git(GitOp::Commit { message: "step 4".into() }),
            Op::Git(GitOp::Reset { mode: ResetMode::Hard, rev: "HEAD".into() }),
            Op::Git(GitOp::StashPop),
        ];
        let json = serde_json::to_string(&ops).unwrap();
        let back: Vec<Op> = serde_json::from_str(&json).unwrap();
        assert_eq!(ops, back);
    }

    /// One operation of every kind the vocabulary has.
    pub(crate) fn one_of_each() -> Vec<Op> {
        let p = || "p".to_owned();
        let c = || Content::text(1, 4);
        let mut ops = vec![
            Op::Create { path: p(), content: c() },
            Op::WriteText { path: p(), text: p() },
            Op::Overwrite { path: p(), content: c() },
            Op::Append { path: p(), content: c() },
            Op::Truncate { path: p(), len: 1 },
            Op::RewriteSameSize { path: p(), seed: 1, restore_mtime: false },
            Op::Delete { path: p() },
            Op::RenameFile { from: p(), to: p() },
            Op::RenameOver { from: p(), to: p() },
            Op::RenameDir { from: p(), to: p() },
            Op::Mkdir { path: p() },
            Op::Rmdir { path: p() },
            Op::Chmod { path: p(), exec: true },
            Op::Symlink { path: p(), target: p() },
            Op::RetargetSymlink { path: p(), target: p() },
            Op::FileToDir { path: p(), child: p(), content: c() },
            Op::DirToFile { path: p(), content: c() },
            Op::HardLink { src: p(), dst: p() },
            Op::MmapWrite { path: p(), offset: 0, seed: 1, len: 1 },
            Op::HandleOpen { slot: 0, path: p() },
            Op::HandleWrite { slot: 0, offset: 0, seed: 1, len: 1 },
            Op::HandleClose { slot: 0 },
            Op::Touch { path: p() },
            Op::ReplaceWithSymlink { path: p(), target: p() },
            Op::ReplaceWithFile { path: p(), content: c() },
            Op::CopyPreserve { src: p(), dst: p() },
            Op::SubjectEvent { name: p() },
        ];
        let git = vec![
            GitOp::Status,
            GitOp::Add { path: p() },
            GitOp::AddAll,
            GitOp::AddUpdate,
            GitOp::Rm { path: p(), cached: false, force: false, recursive: true },
            GitOp::Mv { from: p(), to: p() },
            GitOp::Commit { message: p() },
            GitOp::CommitAll { message: p() },
            GitOp::CommitAmend { message: p() },
            GitOp::CommitAllowEmpty { message: p() },
            GitOp::CheckoutNewBranch { name: p() },
            GitOp::Switch { branch: p() },
            GitOp::CheckoutDetached { rev: p() },
            GitOp::CheckoutPath { path: p() },
            GitOp::RestoreStaged { path: p() },
            GitOp::Reset { mode: ResetMode::Soft, rev: p() },
            GitOp::StashPush { include_untracked: true },
            GitOp::StashPop,
            GitOp::StashApply,
            GitOp::StashDrop,
            GitOp::Clean { ignored_too: true },
            GitOp::Merge { branch: p() },
            GitOp::MergeAbort,
            GitOp::Rebase { upstream: p() },
            GitOp::RebaseContinue,
            GitOp::RebaseAbort,
            GitOp::RebaseSkip,
            GitOp::CherryPick { rev: p() },
            GitOp::CherryPickContinue,
            GitOp::CherryPickAbort,
            GitOp::CherryPickSkip,
            GitOp::Revert { rev: p() },
            GitOp::RevertContinue,
            GitOp::RevertAbort,
            GitOp::RevertSkip,
            GitOp::Tag { name: p(), annotated: true },
            GitOp::WriteTree,
            GitOp::UpdateIndexRefresh,
        ];
        ops.extend(git.into_iter().map(Op::Git));
        ops
    }

    /// `kind()` is written out as a match so that reading it costs nothing.
    /// It must stay equal to the tag the replay file format uses.
    #[test]
    fn kind_names_are_the_serialized_tags() {
        let ops = one_of_each();
        let mut seen = std::collections::BTreeSet::new();
        for op in &ops {
            let value = serde_json::to_value(op).unwrap();
            let tag = |key: &str| value.get(key).and_then(|v| v.as_str()).map(str::to_owned);
            let expected = match tag("op").unwrap().as_str() {
                "git" => format!("git_{}", tag("git").unwrap()),
                other => other.to_owned(),
            };
            assert_eq!(op.kind(), expected);
            assert!(seen.insert(op.kind()), "{} listed twice", op.kind());
            let back: Op = serde_json::from_value(value).unwrap();
            assert_eq!(&back, op);
        }
        // Every variant is in the list: a new one fails to compile in
        // `kind()` first and then has to be added here to be counted.
        assert_eq!(seen.len(), 27 + 38);
    }

    #[test]
    fn replay_files_from_before_recursive_rm_still_load() {
        let old = r#"{"op":"git","git":"rm","path":"a","cached":true,"force":false}"#;
        let op: Op = serde_json::from_str(old).unwrap();
        let expected = GitOp::Rm { path: "a".into(), cached: true, force: false, recursive: false };
        assert_eq!(op, Op::Git(expected));
        assert_eq!(serde_json::to_string(&op).unwrap(), old);
        let dir = GitOp::Rm { path: "d".into(), cached: false, force: true, recursive: true };
        assert_eq!(dir.argv(), vec!["rm", "-r", "-f", "--", "d"]);
    }

    #[test]
    fn paths_follow_a_double_dash() {
        let argv = GitOp::Add { path: "-n".into() }.argv();
        assert_eq!(argv, vec!["add", "--", "-n"]);
    }
}
