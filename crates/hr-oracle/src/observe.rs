//! Observations: everything the oracle looks at in a twin after a step.
//!
//! An observation is an ordered list of named records. The two twins'
//! observations must be equal record by record. Git state is read through
//! the stock git binary; the working tree is read through plain system
//! calls, so that the manifest does not depend on git being right.
//!
//! The order of the queries matters, because looking can change what is
//! looked at. See [`observe`].

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{FileTypeExt, MetadataExt};
use std::path::Path;

use sha2::{Digest, Sha256};

use crate::error::{Error, Result};
use crate::exec::{error_label, is_executable};
use crate::gitenv::GitEnv;
use crate::twin::Twin;

/// How the items of a record are separated, for diffs.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Separator {
    Nul,
    Line,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Record {
    pub name: &'static str,
    /// Exit code of the command behind the record, 0 for records the oracle
    /// computes itself.
    pub code: i32,
    pub data: Vec<u8>,
    pub stderr: Vec<u8>,
    pub separator: Separator,
}

/// Type and content of one working-tree path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Entry {
    File {
        exec: bool,
        size: u64,
        /// Names the inode has, inside the worktree or not. A count above
        /// one for a file with a single name in the tree means a write in
        /// place changes something outside it.
        links: u64,
        /// `None` when the content was not read.
        hash: Option<String>,
    },
    Dir,
    Symlink {
        target: Vec<u8>,
    },
    /// Neither file, directory nor symlink: `fifo`, `socket`, `char-device`,
    /// `block-device`.
    Special {
        kind: &'static str,
    },
    /// The path could not be read. `kind` says what it is as far as that is
    /// known; the label is the error number and kind.
    Unreadable {
        kind: &'static str,
        error: String,
    },
}

/// The working tree as plain system calls see it. Keys are paths relative to
/// the worktree root, as bytes.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Manifest {
    pub entries: BTreeMap<Vec<u8>, Entry>,
    /// Sets of paths that share an inode, each sorted, the list sorted.
    pub hard_links: Vec<Vec<Vec<u8>>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Observation {
    pub records: Vec<Record>,
    pub manifest: Manifest,
}

/// How much to observe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Depth {
    /// Everything, with the same commands a user would run. Compared.
    Full,
    /// Only what the generator needs, read without taking any lock, so that
    /// looking at the reference twin between compared observations cannot
    /// change it. Never compared.
    Probe,
}

/// Which regular files the manifest reads in full.
#[derive(Debug, Clone, Copy)]
pub enum Hashing<'a> {
    /// Every file.
    All,
    /// Only files at or below one of these paths. Reading a file makes a
    /// lazy mount fetch it, so a run that wants operations to meet files
    /// nobody has read yet hashes only what operations already touched.
    Only(&'a BTreeSet<String>),
    /// No file: type, mode, size, link count and link target only.
    None,
}

impl Hashing<'_> {
    fn reads(&self, rel: &[u8]) -> bool {
        match self {
            Self::All => true,
            Self::None => false,
            Self::Only(touched) => {
                let Ok(rel) = std::str::from_utf8(rel) else {
                    return true;
                };
                // The path itself or any directory above it.
                touched.contains(rel)
                    || rel.match_indices('/').any(|(cut, _)| touched.contains(&rel[..cut]))
            }
        }
    }
}

/// What to look at in one observation.
#[derive(Debug, Clone, Copy)]
pub struct Look<'a> {
    pub step: u64,
    pub depth: Depth,
    pub hashing: Hashing<'a>,
    /// Ask for the `index-stat` record. Only a full observation has one.
    pub index_stat: bool,
}

impl Look<'static> {
    /// A compared observation that reads every file.
    #[must_use]
    pub fn full(step: u64) -> Self {
        Self { step, depth: Depth::Full, hashing: Hashing::All, index_stat: true }
    }

    /// The generator's view of the reference twin.
    #[must_use]
    pub fn probe(step: u64) -> Self {
        Self { step, depth: Depth::Probe, hashing: Hashing::None, index_stat: false }
    }
}

#[derive(Debug, Clone, Default)]
pub struct ObserveConfig {
    /// Paths relative to the worktree root that the manifest skips, together
    /// with everything below them, and that are dropped from the untracked
    /// and ignored entries of the status records. For state a provider
    /// keeps inside the worktree that has no counterpart in a plain
    /// checkout.
    pub excluded_roots: Vec<String>,
    /// Ref name prefixes left out of the `refs` record, for refs a provider
    /// keeps for itself.
    pub ignored_ref_prefixes: Vec<String>,
}

impl Observation {
    #[must_use]
    pub fn record(&self, name: &str) -> Option<&Record> {
        self.records.iter().find(|r| r.name == name)
    }

    /// A digest of every record, for comparing whole runs.
    #[must_use]
    pub fn digest(&self) -> String {
        let mut hasher = Sha256::new();
        for r in &self.records {
            hasher.update(r.name.as_bytes());
            hasher.update(r.code.to_le_bytes());
            hasher.update((r.data.len() as u64).to_le_bytes());
            hasher.update(&r.data);
            hasher.update((r.stderr.len() as u64).to_le_bytes());
            hasher.update(&r.stderr);
        }
        hex(&hasher.finalize())
    }
}

pub(crate) fn hex(bytes: &[u8]) -> String {
    use std::fmt::Write;
    let mut s = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        let _ = write!(s, "{b:02x}");
    }
    s
}

fn is_excluded(rel: &[u8], excluded: &[String]) -> bool {
    excluded.iter().any(|root| {
        let root = root.trim_end_matches('/').as_bytes();
        !root.is_empty()
            && rel.starts_with(root)
            && (rel.len() == root.len() || rel[root.len()] == b'/')
    })
}

struct Walk<'a> {
    hashing: Hashing<'a>,
    excluded: &'a [String],
    manifest: Manifest,
    inodes: BTreeMap<(u64, u64), Vec<Vec<u8>>>,
}

impl Walk<'_> {
    /// Record everything below `dir` and return the entry for `dir` itself:
    /// a directory, or unreadable when it could not be listed in full.
    fn dir(&mut self, dir: &Path, rel: &[u8]) -> Entry {
        let entries = match std::fs::read_dir(dir) {
            Ok(entries) => entries,
            Err(err) => return Entry::Unreadable { kind: "dir", error: error_label(&err) },
        };
        let mut failure = None;
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) => {
                    // The listing broke off: names may be missing, and
                    // which ones is unknown.
                    failure = Some(error_label(&err));
                    break;
                }
            };
            let mut child_rel = rel.to_vec();
            if !child_rel.is_empty() {
                child_rel.push(b'/');
            }
            child_rel.extend_from_slice(entry.file_name().as_bytes());
            // The repository's own git directory (or gitfile) is not content.
            if child_rel == b".git" || is_excluded(&child_rel, self.excluded) {
                continue;
            }
            let item = self.path(&entry.path(), &child_rel);
            self.manifest.entries.insert(child_rel, item);
        }
        match failure {
            Some(error) => Entry::Unreadable { kind: "dir", error },
            None => Entry::Dir,
        }
    }

    fn path(&mut self, path: &Path, rel: &[u8]) -> Entry {
        let meta = match std::fs::symlink_metadata(path) {
            Ok(meta) => meta,
            Err(err) => return Entry::Unreadable { kind: "entry", error: error_label(&err) },
        };
        let file_type = meta.file_type();
        if file_type.is_dir() {
            self.dir(path, rel)
        } else if file_type.is_symlink() {
            match std::fs::read_link(path) {
                Ok(target) => Entry::Symlink { target: target.as_os_str().as_bytes().to_vec() },
                Err(err) => Entry::Unreadable { kind: "symlink", error: error_label(&err) },
            }
        } else if file_type.is_file() {
            if meta.nlink() > 1 {
                self.inodes.entry((meta.dev(), meta.ino())).or_default().push(rel.to_vec());
            }
            let hash = if self.hashing.reads(rel) {
                match std::fs::read(path) {
                    Ok(bytes) => Some(hex(&Sha256::digest(&bytes))),
                    Err(err) => {
                        return Entry::Unreadable { kind: "file", error: error_label(&err) };
                    }
                }
            } else {
                None
            };
            Entry::File { exec: is_executable(&meta), size: meta.len(), links: meta.nlink(), hash }
        } else {
            let kind = if file_type.is_fifo() {
                "fifo"
            } else if file_type.is_socket() {
                "socket"
            } else if file_type.is_char_device() {
                "char-device"
            } else if file_type.is_block_device() {
                "block-device"
            } else {
                "unknown"
            };
            Entry::Special { kind }
        }
    }
}

/// Walk the working tree. `hashing` says which regular files are read in
/// full.
#[must_use]
pub fn manifest(worktree: &Path, hashing: Hashing<'_>, excluded: &[String]) -> Manifest {
    let mut walk =
        Walk { hashing, excluded, manifest: Manifest::default(), inodes: BTreeMap::new() };
    let root = walk.dir(worktree, b"");
    if root != Entry::Dir {
        // The root has no name of its own; `.` cannot clash with a child.
        walk.manifest.entries.insert(b".".to_vec(), root);
    }
    let mut groups: Vec<Vec<Vec<u8>>> = walk
        .inodes
        .into_values()
        .filter(|paths| paths.len() > 1)
        .map(|mut paths| {
            paths.sort();
            paths
        })
        .collect();
    groups.sort();
    walk.manifest.hard_links = groups;
    walk.manifest
}

/// A path or link target as one token: no space, no NUL, nothing a terminal
/// would act on. `%`, the space and every byte outside printable ASCII
/// become `%XX`. Fields of a manifest line are separated by spaces, so with
/// this no two different manifests render to the same bytes.
fn quote(bytes: &[u8], out: &mut Vec<u8>) {
    for &b in bytes {
        if b == b'%' || !(0x21..=0x7e).contains(&b) {
            out.extend_from_slice(format!("%{b:02X}").as_bytes());
        } else {
            out.push(b);
        }
    }
}

impl Manifest {
    /// NUL separated lines, one per path, then one per hard-link group.
    #[must_use]
    pub fn render(&self) -> Vec<u8> {
        let mut out = Vec::new();
        for (path, entry) in &self.entries {
            match entry {
                Entry::File { exec, size, links, hash } => {
                    let x = if *exec { 'x' } else { '-' };
                    let hash = hash.as_deref().unwrap_or("-");
                    out.extend_from_slice(format!("file {x} {size} {links} {hash} ").as_bytes());
                    quote(path, &mut out);
                }
                Entry::Dir => {
                    out.extend_from_slice(b"dir ");
                    quote(path, &mut out);
                }
                Entry::Symlink { target } => {
                    out.extend_from_slice(b"symlink ");
                    quote(path, &mut out);
                    out.extend_from_slice(b" -> ");
                    quote(target, &mut out);
                }
                Entry::Special { kind } => {
                    out.extend_from_slice(kind.as_bytes());
                    out.push(b' ');
                    quote(path, &mut out);
                }
                Entry::Unreadable { kind, error } => {
                    // The error label has spaces; it comes last, after the
                    // one-token path.
                    out.extend_from_slice(format!("unreadable {kind} ").as_bytes());
                    quote(path, &mut out);
                    out.push(b' ');
                    out.extend_from_slice(error.as_bytes());
                }
            }
            out.push(0);
        }
        for group in &self.hard_links {
            out.extend_from_slice(b"hardlinks");
            for path in group {
                out.push(b' ');
                quote(path, &mut out);
            }
            out.push(0);
        }
        out
    }
}

/// Markers git leaves in the git directory while an operation is unfinished.
fn in_progress(gitdir: &Path) -> Vec<u8> {
    let mut out = String::new();
    for name in ["MERGE_HEAD", "CHERRY_PICK_HEAD", "REVERT_HEAD", "BISECT_LOG"] {
        if let Ok(text) = std::fs::read_to_string(gitdir.join(name)) {
            out.push_str(name);
            for word in text.split_whitespace() {
                out.push(' ');
                out.push_str(word);
            }
            out.push('\n');
        }
    }
    for name in ["rebase-merge", "rebase-apply", "sequencer"] {
        let dir = gitdir.join(name);
        if dir.is_dir() {
            out.push_str(name);
            // Where a rebase stands: which commit of how many.
            for file in ["msgnum", "end", "next", "last"] {
                if let Ok(text) = std::fs::read_to_string(dir.join(file)) {
                    out.push_str(&format!(" {file}={}", text.trim()));
                }
            }
            out.push('\n');
        }
    }
    out.into_bytes()
}

struct GitQuery {
    name: &'static str,
    args: &'static [&'static str],
    separator: Separator,
}

/// The entries whose stat data in the index differs from the file, asked
/// without refreshing and without a lock. `git diff-files` is plumbing: it
/// reports such an entry as changed without reading the file.
const INDEX_STAT: GitQuery = GitQuery {
    name: "index-stat",
    args: &["diff-files", "--raw", "-z", "--no-abbrev"],
    separator: Separator::Nul,
};

/// The four forms of `git status` the status equivalence invariant names.
/// They differ in how they use the untracked cache: the first consults it,
/// the second consults it in its "all" mode, the last two bypass it.
const STATUS_FORMS: [GitQuery; 4] = [
    GitQuery {
        name: "status-default",
        args: &["status", "--porcelain=v2", "-z"],
        separator: Separator::Nul,
    },
    GitQuery {
        name: "status-config-all",
        args: &["-c", "status.showUntrackedFiles=all", "status", "--porcelain=v2", "-z"],
        separator: Separator::Nul,
    },
    GitQuery {
        name: "status",
        args: &["status", "--porcelain=v2", "-z", "--untracked-files=all"],
        separator: Separator::Nul,
    },
    GitQuery {
        name: "status-ignored",
        args: &["status", "--porcelain=v2", "-z", "--untracked-files=all", "--ignored"],
        separator: Separator::Nul,
    },
];

/// The status form the generator's model is parsed from.
const STATE_STATUS: usize = 3;

/// Queries that run after the index was refreshed. Every git process costs
/// milliseconds, and a run starts tens of thousands of them, so each query
/// has to earn its place. HEAD, the branches, the tags and the pseudo refs
/// (ORIG_HEAD, AUTO_MERGE and the like) all come from one `for-each-ref`.
const AFTER_REFRESH: [GitQuery; 4] = [
    GitQuery {
        name: "diff",
        args: &["diff", "--raw", "-z", "--no-abbrev"],
        separator: Separator::Nul,
    },
    GitQuery {
        name: "diff-cached",
        args: &["diff", "--cached", "--raw", "-z", "--no-abbrev"],
        separator: Separator::Nul,
    },
    // `-v` adds a tag column that shows the assume-unchanged and
    // skip-worktree bits. Not `-f`: the fsmonitor-valid bit legitimately
    // differs in a subject that runs a monitor.
    GitQuery {
        name: "ls-files-stage",
        args: &["ls-files", "-s", "-v", "-z"],
        separator: Separator::Nul,
    },
    GitQuery {
        name: "refs",
        args: &[
            "for-each-ref",
            "--include-root-refs",
            "--format=%(refname) %(objectname) %(objecttype) %(symref)",
        ],
        separator: Separator::Line,
    },
];

const STASH: &[&str] = &["stash", "list", "--format=%gd %H %gs"];

/// Which status form of an observation runs with locks on and refreshes the
/// index. It rotates with the step, by a multiplicative hash so that no
/// observation cadence keeps hitting the same form.
#[must_use]
pub fn lead_status(step: u64) -> usize {
    usize::try_from(step.wrapping_mul(0x9E37_79B9_7F4A_7C15) >> 62).unwrap_or(0)
}

fn git_record(
    twin: &Twin,
    env: &GitEnv,
    step: u64,
    query: &GitQuery,
    optional_locks: bool,
) -> Result<Record> {
    let out = twin.git(env, step, query.args, optional_locks)?;
    Ok(Record {
        name: query.name,
        code: out.code,
        data: out.stdout,
        stderr: twin.normalize(&out.stderr),
        separator: query.separator,
    })
}

fn computed(name: &'static str, data: Vec<u8>, separator: Separator) -> Record {
    Record { name, code: 0, data, stderr: Vec::new(), separator }
}

/// The entries of `ls-files -s -v -z` with a conflict stage, without the tag
/// column: exactly what `ls-files -u -z` prints. Derived instead of asked
/// for, to save a process per observation.
fn unmerged_entries(stage: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    for item in stage.split(|b| *b == 0).filter(|i| !i.is_empty()) {
        let meta = item.split(|b| *b == b'\t').next().unwrap_or(item);
        if !meta.ends_with(b" 0") {
            // `<tag> <mode> <oid> <stage>\t<path>`: drop the tag.
            out.extend_from_slice(item.get(2..).unwrap_or(item));
            out.push(0);
        }
    }
    out
}

/// Drop the untracked and ignored entries of a porcelain v2 status that lie
/// at or below an excluded root. Entries of tracked paths stay: a provider
/// may keep state in the worktree, not change what is tracked there.
fn without_excluded(status: &[u8], excluded: &[String]) -> Vec<u8> {
    let mut out = Vec::with_capacity(status.len());
    // A rename entry is followed by one extra item, the original path,
    // which is not an entry of its own whatever it starts with.
    let mut original_path = false;
    for item in status.split(|b| *b == 0).filter(|i| !i.is_empty()) {
        let path = match item {
            _ if original_path => None,
            [b'?' | b'!', b' ', path @ ..] => Some(path.strip_suffix(b"/").unwrap_or(path)),
            _ => None,
        };
        original_path = !original_path && item.starts_with(b"2 ");
        if path.is_some_and(|p| is_excluded(p, excluded)) {
            continue;
        }
        out.extend_from_slice(item);
        out.push(0);
    }
    out
}

fn without_ignored_refs(refs: &[u8], prefixes: &[String]) -> Vec<u8> {
    let mut out = Vec::with_capacity(refs.len());
    for line in refs.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
        if !prefixes.iter().any(|p| !p.is_empty() && line.starts_with(p.as_bytes())) {
            out.extend_from_slice(line);
            out.push(b'\n');
        }
    }
    out
}

fn join<T>(handle: std::thread::ScopedJoinHandle<'_, T>) -> T {
    handle.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic))
}

/// Run `queries` side by side with optional locks off, so none of them can
/// write the index while another one reads it.
fn read_only(twin: &Twin, env: &GitEnv, step: u64, queries: &[&GitQuery]) -> Vec<Result<Record>> {
    std::thread::scope(|scope| {
        let handles: Vec<_> = queries
            .iter()
            .map(|query| scope.spawn(move || git_record(twin, env, step, query, false)))
            .collect();
        handles.into_iter().map(join).collect()
    })
}

/// Observe one twin.
///
/// A full observation has three phases, ordered so that nothing is repaired
/// before it was looked at:
///
/// 1. Without any lock and without refreshing: the stat state of the index
///    and three of the four status forms. They see the index exactly as the
///    last operation left it, the untracked cache included.
/// 2. The fourth status form, alone and with locks on, exactly as a user
///    would run it: it may refresh and rewrite the index, which is behaviour
///    worth exercising. Which form this is rotates with the step, because
///    the form that rewrites the index decides what the untracked cache and
///    the fsmonitor token hold afterwards.
/// 3. Everything else, read-only, and the working-tree manifest.
pub fn observe(
    twin: &Twin,
    env: &GitEnv,
    look: &Look<'_>,
    config: &ObserveConfig,
) -> Result<Observation> {
    let step = look.step;
    let full = look.depth == Depth::Full;
    let mut records = Vec::with_capacity(16);

    if full {
        let lead = lead_status(step);
        let mut before: Vec<&GitQuery> = Vec::with_capacity(4);
        if look.index_stat {
            before.push(&INDEX_STAT);
        }
        before.extend(STATUS_FORMS.iter().enumerate().filter(|(i, _)| *i != lead).map(|(_, q)| q));
        let mut unlocked = read_only(twin, env, step, &before).into_iter();
        if look.index_stat {
            records.push(unlocked.next().unwrap_or_else(|| Err(missing("index-stat")))?);
        }
        let led = git_record(twin, env, step, &STATUS_FORMS[lead], true)?;
        let mut led = Some(led);
        for (i, form) in STATUS_FORMS.iter().enumerate() {
            let record = if i == lead {
                led.take().ok_or_else(|| missing(form.name))?
            } else {
                unlocked.next().unwrap_or_else(|| Err(missing(form.name)))?
            };
            records.push(record);
        }
    } else {
        // A probe must not write, and the generator needs one form only.
        records.push(git_record(twin, env, step, &STATUS_FORMS[STATE_STATUS], false)?);
    }
    if !config.excluded_roots.is_empty() {
        for record in records.iter_mut().filter(|r| r.name.starts_with("status")) {
            record.data = without_excluded(&record.data, &config.excluded_roots);
        }
    }

    let after: Vec<&GitQuery> =
        AFTER_REFRESH.iter().filter(|q| full || !q.name.starts_with("diff")).collect();
    let (queried, tree) = std::thread::scope(|scope| {
        let queries = scope.spawn(|| read_only(twin, env, step, &after));
        let tree = manifest(&twin.worktree, look.hashing, &config.excluded_roots);
        (join(queries), tree)
    });
    for record in queried {
        let mut record = record?;
        if record.name == "refs" && !config.ignored_ref_prefixes.is_empty() {
            record.data = without_ignored_refs(&record.data, &config.ignored_ref_prefixes);
        }
        records.push(record);
    }

    let stage = records.iter().find(|r| r.name == "ls-files-stage");
    let unmerged = stage.map(|r| unmerged_entries(&r.data)).unwrap_or_default();
    let conflicted = !unmerged.is_empty();
    records.push(computed("ls-files-unmerged", unmerged, Separator::Nul));

    // The stash is a reflog, not a ref, so it needs its own query, but only
    // when there is a stash at all.
    let has_stash = records.iter().any(|r| {
        r.name == "refs" && r.data.split(|b| *b == b'\n').any(|l| l.starts_with(b"refs/stash "))
    });
    if full {
        records.push(if conflicted {
            // write-tree refuses an index with unmerged entries.
            computed("write-tree", b"(skipped: unmerged entries)\n".to_vec(), Separator::Line)
        } else {
            let query =
                GitQuery { name: "write-tree", args: &["write-tree"], separator: Separator::Line };
            git_record(twin, env, step, &query, true)?
        });
    }
    records.push(if has_stash {
        let query = GitQuery { name: "stash", args: STASH, separator: Separator::Line };
        git_record(twin, env, step, &query, false)?
    } else {
        computed("stash", Vec::new(), Separator::Line)
    });

    records.push(computed("in-progress", in_progress(&twin.gitdir), Separator::Line));
    records.push(computed("manifest", tree.render(), Separator::Nul));

    if twin.is_reference() {
        // A command that fails in the reference twin compares nothing: the
        // subject would only have to fail the same way to pass. The
        // reference is stock git on a plain checkout, so a failure there is
        // a broken environment, not a result.
        if let Some(failed) = records.iter().find(|r| r.code != 0) {
            return Err(Error::Environment(format!(
                "the observation command for `{}` failed in the reference twin (exit {}): {}",
                failed.name,
                failed.code,
                String::from_utf8_lossy(&failed.stderr).trim_end()
            )));
        }
    }
    Ok(Observation { records, manifest: tree })
}

fn missing(name: &str) -> Error {
    Error::Environment(format!("internal: no result for the `{name}` query"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tmp::TempDir;

    #[test]
    fn unmerged_entries_are_the_conflict_stages_without_the_tag() {
        let stage = b"H 100644 aaa 0\ta 0\x00M 100644 bbb 1\tb\x00M 100644 ccc 3\tb\x00";
        assert_eq!(unmerged_entries(stage), b"100644 bbb 1\tb\x00100644 ccc 3\tb\x00".to_vec());
        assert!(unmerged_entries(b"H 100644 aaa 0\ta\x00").is_empty());
    }

    #[test]
    fn exclusion_matches_whole_components() {
        let ex = vec!["build".to_owned(), "a/b/".to_owned()];
        assert!(is_excluded(b"build", &ex));
        assert!(is_excluded(b"build/x", &ex));
        assert!(!is_excluded(b"builder", &ex));
        assert!(is_excluded(b"a/b", &ex));
        assert!(is_excluded(b"a/b/c", &ex));
        assert!(!is_excluded(b"a", &ex));
    }

    #[test]
    fn excluded_roots_leave_the_status_records() {
        let ex = vec![".provider".to_owned()];
        let status = [
            &b"1 .M N... 100644 100644 100644 aaa bbb .provider/tracked"[..],
            b"? .provider/",
            b"? .provider/state",
            b"! .provider/cache/x",
            b"? .providers",
            b"2 R. N... 100644 100644 100644 aaa bbb R100 new",
            b"? .provider/original path of the rename, not an entry",
            b"? other",
        ]
        .join(&0u8);
        let kept = without_excluded(&status, &ex);
        let kept: Vec<&[u8]> = kept.split(|b| *b == 0).filter(|i| !i.is_empty()).collect();
        assert_eq!(kept.len(), 5);
        assert!(kept[0].ends_with(b".provider/tracked"), "tracked entries stay");
        assert_eq!(kept[1], b"? .providers");
        assert_eq!(kept[4], b"? other");
    }

    #[test]
    fn ignored_ref_prefixes_leave_the_refs_record() {
        let refs = b"HEAD a commit refs/heads/main\nrefs/heads/main a commit \nrefs/hr/base a commit \nrefs/hrx a commit \n";
        let kept = without_ignored_refs(refs, &["refs/hr/".to_owned(), String::new()]);
        assert_eq!(
            kept,
            b"HEAD a commit refs/heads/main\nrefs/heads/main a commit \nrefs/hrx a commit \n"
        );
    }

    #[test]
    fn every_status_form_leads_at_every_cadence() {
        for cadence in [1u64, 2, 3, 4, 7, 8, 16, 25, 100] {
            let leads: BTreeSet<usize> = (0..40).map(|n| lead_status(n * cadence)).collect();
            assert_eq!(leads.len(), STATUS_FORMS.len(), "cadence {cadence}: {leads:?}");
        }
        assert_eq!(STATUS_FORMS[lead_status(0)].name, "status-default");
        assert_eq!(STATUS_FORMS[STATE_STATUS].name, "status-ignored");
    }

    #[test]
    fn manifest_sees_types_modes_links_and_skips_git() {
        use std::os::unix::fs::PermissionsExt;
        let t = TempDir::new("hr-oracle-manifest").unwrap();
        let r = t.path();
        std::fs::create_dir_all(r.join(".git/objects")).unwrap();
        std::fs::create_dir_all(r.join("d/empty")).unwrap();
        std::fs::create_dir_all(r.join("skip/me")).unwrap();
        std::fs::write(r.join("d/f"), b"hello").unwrap();
        std::fs::write(r.join("x"), b"run").unwrap();
        std::fs::set_permissions(r.join("x"), std::fs::Permissions::from_mode(0o755)).unwrap();
        std::fs::hard_link(r.join("d/f"), r.join("d/g")).unwrap();
        std::os::unix::fs::symlink("d", r.join("l")).unwrap();

        let m = manifest(r, Hashing::All, &["skip".to_owned()]);
        let keys: Vec<&[u8]> = m.entries.keys().map(Vec::as_slice).collect();
        let want: Vec<&[u8]> = vec![b"d", b"d/empty", b"d/f", b"d/g", b"l", b"x"];
        assert_eq!(keys, want);
        assert_eq!(m.entries[&b"l".to_vec()], Entry::Symlink { target: b"d".to_vec() });
        assert!(matches!(
            m.entries[&b"x".to_vec()],
            Entry::File { exec: true, size: 3, links: 1, .. }
        ));
        match &m.entries[&b"d/f".to_vec()] {
            Entry::File { exec: false, size: 5, links: 2, hash: Some(h) } => {
                assert_eq!(h, "2cf24dba5fb0a30e26e83b2ac5b9e29e1b161e5c1fa7425e73043362938b9824");
            }
            other => panic!("unexpected entry {other:?}"),
        }
        assert_eq!(m.hard_links, vec![vec![b"d/f".to_vec(), b"d/g".to_vec()]]);

        let unhashed = manifest(r, Hashing::None, &[]);
        assert!(matches!(unhashed.entries[&b"d/f".to_vec()], Entry::File { hash: None, .. }));
        assert!(unhashed.entries.contains_key(b"skip/me".as_slice()));
        assert_ne!(m.render(), unhashed.render());

        // Only what an operation touched, or what lies below it.
        let touched = BTreeSet::from(["d".to_owned()]);
        let some = manifest(r, Hashing::Only(&touched), &[]);
        assert!(matches!(some.entries[&b"d/f".to_vec()], Entry::File { hash: Some(_), .. }));
        assert!(matches!(some.entries[&b"x".to_vec()], Entry::File { hash: None, .. }));
        let other = BTreeSet::from(["x".to_owned(), "d/ff".to_owned()]);
        let some = manifest(r, Hashing::Only(&other), &[]);
        assert!(matches!(some.entries[&b"d/f".to_vec()], Entry::File { hash: None, .. }));
        assert!(matches!(some.entries[&b"x".to_vec()], Entry::File { hash: Some(_), .. }));
    }

    /// A file whose only other name is outside the worktree forms no group,
    /// so the link count itself has to be in the record.
    #[test]
    fn a_link_to_a_file_outside_the_tree_shows_in_the_link_count() {
        let t = TempDir::new("hr-oracle-manifest").unwrap();
        let (a, b) = (t.path().join("a"), t.path().join("b"));
        for dir in [&a, &b] {
            std::fs::create_dir(dir).unwrap();
            std::fs::write(dir.join("f"), b"same").unwrap();
        }
        std::fs::hard_link(b.join("f"), t.path().join("outside")).unwrap();
        let (ma, mb) = (manifest(&a, Hashing::All, &[]), manifest(&b, Hashing::All, &[]));
        assert!(mb.hard_links.is_empty());
        assert_ne!(ma, mb);
        assert_ne!(ma.render(), mb.render());
    }

    #[test]
    fn an_unreadable_directory_is_not_an_empty_directory() {
        use std::os::unix::fs::PermissionsExt;
        let tmp = TempDir::new("hr-oracle-manifest").unwrap();
        let (a, b) = (tmp.path().join("a"), tmp.path().join("b"));
        std::fs::create_dir_all(a.join("d")).unwrap();
        std::fs::create_dir_all(b.join("d")).unwrap();
        std::fs::write(b.join("d/hidden"), b"content the walk never sees\n").unwrap();
        let lock =
            |mode| std::fs::set_permissions(b.join("d"), std::fs::Permissions::from_mode(mode));
        lock(0o000).unwrap();
        let unreadable = std::fs::read_dir(b.join("d")).is_err();
        let (ma, mb) = (manifest(&a, Hashing::All, &[]), manifest(&b, Hashing::All, &[]));
        lock(0o755).unwrap();
        if !unreadable {
            // Running as root: the directory stays readable and proves nothing.
            return;
        }
        assert_eq!(ma.entries[&b"d".to_vec()], Entry::Dir);
        assert!(matches!(mb.entries[&b"d".to_vec()], Entry::Unreadable { kind: "dir", .. }));
        let rendered = String::from_utf8_lossy(&mb.render()).into_owned();
        assert!(rendered.starts_with("unreadable dir d os error "), "{rendered}");
        assert_ne!(ma.render(), mb.render());

        // The root itself.
        lock(0o755).unwrap();
        let gone = manifest(&tmp.path().join("no-such-dir"), Hashing::All, &[]);
        assert!(matches!(gone.entries[&b".".to_vec()], Entry::Unreadable { kind: "dir", .. }));
    }

    /// Twins are compared through the rendered record, so two different
    /// manifests must never render alike, whatever is in a name.
    #[test]
    fn rendering_is_unambiguous() {
        let file = || Entry::File { exec: false, size: 1, links: 2, hash: Some("00".into()) };
        let names: [&[u8]; 4] = [b"p", b"p q", b"q r", b"r"];
        let entries: BTreeMap<Vec<u8>, Entry> =
            names.iter().map(|n| (n.to_vec(), file())).collect();
        let linked = |a: &[u8], b: &[u8]| Manifest {
            entries: entries.clone(),
            hard_links: vec![vec![a.to_vec(), b.to_vec()]],
        };
        // `p q` and `r` share an inode in one, `p` and `q r` in the other.
        let (one, other) = (linked(b"p q", b"r"), linked(b"p", b"q r"));
        assert_ne!(one, other);
        assert_ne!(one.render(), other.render());

        let link = |name: &[u8], target: &[u8]| Manifest {
            entries: BTreeMap::from([(name.to_vec(), Entry::Symlink { target: target.to_vec() })]),
            hard_links: Vec::new(),
        };
        let (a, b) = (link(b"a -> b", b"c"), link(b"a", b"b -> c"));
        assert_ne!(a, b);
        assert_ne!(a.render(), b.render());
        assert_eq!(a.render(), b"symlink a%20->%20b -> c\0".to_vec());

        let special = |kind| Manifest {
            entries: BTreeMap::from([(b"s".to_vec(), Entry::Special { kind })]),
            hard_links: Vec::new(),
        };
        assert_ne!(special("fifo").render(), special("socket").render());

        let mut out = Vec::new();
        quote(b"a%b\0c\n\xff ~", &mut out);
        assert_eq!(out, b"a%25b%00c%0A%FF%20~".to_vec());
    }

    #[test]
    fn a_fifo_is_named_as_one() {
        let t = TempDir::new("hr-oracle-manifest").unwrap();
        let made = std::process::Command::new("mkfifo").arg(t.path().join("pipe")).status();
        if !made.is_ok_and(|s| s.success()) {
            return;
        }
        let m = manifest(t.path(), Hashing::All, &[]);
        assert_eq!(m.entries[&b"pipe".to_vec()], Entry::Special { kind: "fifo" });
        assert_eq!(m.render(), b"fifo pipe\0".to_vec());
    }
}
