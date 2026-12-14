//! What the generator knows: a model of the REFERENCE twin, parsed from one
//! of its observations.
//!
//! The generator must never look at the subject. If it did, a defect in the
//! subject could steer the run away from the very operations that expose it.

use std::collections::BTreeSet;

use crate::observe::{Entry, Observation};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InProgress {
    Merge,
    Rebase,
    CherryPick,
    Revert,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FileInfo {
    pub path: String,
    pub size: u64,
    pub exec: bool,
}

/// What the generator needs to know about history. The compared
/// observations do not hold it, so it is asked of the reference twin alone.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct History {
    /// HEAD and its first few ancestors, newest first.
    pub recent: Vec<String>,
    /// Local branches with commits HEAD does not have. Merging or rebasing
    /// onto any other branch does nothing.
    pub no_merged: Vec<String>,
}

#[derive(Debug, Clone, Default)]
pub struct RefState {
    /// Regular files in the working tree.
    pub files: Vec<FileInfo>,
    pub symlinks: Vec<String>,
    /// Symlinks whose target is a directory of the working tree. A path
    /// through one of them reaches a real directory by another name.
    pub dir_links: Vec<String>,
    /// Directories in the working tree, the root excluded.
    pub dirs: Vec<String>,
    /// Directories with nothing in them.
    pub empty_dirs: Vec<String>,
    /// Paths in the index.
    pub tracked: BTreeSet<String>,
    /// Directories with at least one path of the index below them.
    pub tracked_dirs: Vec<String>,
    /// Paths with conflict stages in the index.
    pub unmerged: BTreeSet<String>,
    /// Paths with a staged change (index differs from HEAD).
    pub staged: Vec<String>,
    /// Tracked paths with an unstaged change (worktree differs from index).
    pub unstaged: Vec<String>,
    pub untracked: Vec<String>,
    pub ignored: Vec<String>,
    /// Branch HEAD points at, or None when detached.
    pub head_branch: Option<String>,
    pub head_oid: Option<String>,
    /// Local branches with their tips.
    pub branches: Vec<(String, String)>,
    pub tags: Vec<String>,
    pub stash_depth: usize,
    /// HEAD and its first few ancestors, newest first.
    pub recent: Vec<String>,
    /// See [`History::no_merged`].
    pub no_merged: Vec<String>,
    pub in_progress: Option<InProgress>,
    /// Slots with a handle opened by an earlier `HandleOpen`.
    pub open_slots: Vec<u8>,
}

fn text(bytes: &[u8]) -> Option<String> {
    // Operations carry paths as strings. A path that is not UTF-8 stays in
    // the observations but is never picked as an operation target.
    std::str::from_utf8(bytes).ok().map(str::to_owned)
}

fn nul_items(data: &[u8]) -> impl Iterator<Item = &[u8]> {
    data.split(|b| *b == 0).filter(|i| !i.is_empty())
}

fn lines(data: &[u8]) -> impl Iterator<Item = &str> {
    data.split(|b| *b == b'\n')
        .filter_map(|l| std::str::from_utf8(l).ok())
        .filter(|l| !l.is_empty())
}

/// The path is the last of `fields` space separated fields; it may itself
/// contain spaces.
fn nth_field(item: &[u8], fields: usize) -> Option<&[u8]> {
    item.splitn(fields, |b| *b == b' ').nth(fields - 1)
}

/// Where a symlink at `link` with `target` leads, read as text: the path
/// relative to the root, or `None` when it climbs out or is absolute.
fn link_destination(link: &str, target: &[u8]) -> Option<String> {
    let target = std::str::from_utf8(target).ok()?;
    if target.starts_with('/') {
        return None;
    }
    let mut parts: Vec<&str> = link.split('/').collect();
    parts.pop();
    for comp in target.split('/') {
        match comp {
            "" | "." => {}
            ".." => {
                parts.pop()?;
            }
            name => parts.push(name),
        }
    }
    Some(parts.join("/"))
}

impl RefState {
    /// Build the model from an observation of the reference twin.
    #[must_use]
    pub fn from_observation(obs: &Observation, open_slots: Vec<u8>, history: History) -> Self {
        let History { recent, no_merged } = history;
        let mut st = Self { open_slots, recent, no_merged, ..Self::default() };
        let data = |name: &str| obs.record(name).map_or(&[][..], |r| r.data.as_slice());

        let mut parents: BTreeSet<&[u8]> = BTreeSet::new();
        for path in obs.manifest.entries.keys() {
            if let Some(cut) = path.iter().rposition(|b| *b == b'/') {
                parents.insert(&path[..cut]);
            }
        }
        for (path, entry) in &obs.manifest.entries {
            let Some(p) = text(path) else { continue };
            match entry {
                Entry::File { exec, size, .. } => {
                    st.files.push(FileInfo { path: p, size: *size, exec: *exec });
                }
                Entry::Symlink { target } => {
                    let leads_to_dir = link_destination(&p, target).is_some_and(|to| {
                        to.is_empty()
                            || matches!(obs.manifest.entries.get(to.as_bytes()), Some(Entry::Dir))
                    });
                    if leads_to_dir {
                        st.dir_links.push(p.clone());
                    }
                    st.symlinks.push(p);
                }
                Entry::Dir => {
                    if !parents.contains(path.as_slice()) {
                        st.empty_dirs.push(p.clone());
                    }
                    st.dirs.push(p);
                }
                Entry::Special { .. } | Entry::Unreadable { .. } => {}
            }
        }

        // Porcelain v2, NUL separated. A rename entry is followed by one
        // extra item holding the original path.
        let mut skip_next = false;
        for item in nul_items(data("status-ignored")) {
            if skip_next {
                skip_next = false;
                continue;
            }
            let (fields, renamed) = match item.first() {
                Some(b'1') => (9, false),
                Some(b'2') => (10, true),
                Some(b'u') => (11, false),
                Some(b'?' | b'!') => (2, false),
                _ => continue,
            };
            skip_next = renamed;
            let Some(path) = nth_field(item, fields).and_then(text) else {
                continue;
            };
            match item[0] {
                b'?' => st.untracked.push(path),
                b'!' => st.ignored.push(path),
                b'u' => {}
                _ => {
                    if item.get(2).is_some_and(|x| *x != b'.') {
                        st.staged.push(path.clone());
                    }
                    if item.get(3).is_some_and(|y| *y != b'.') {
                        st.unstaged.push(path);
                    }
                }
            }
        }

        // `<tag> <mode> <oid> <stage>\t<path>`
        for item in nul_items(data("ls-files-stage")) {
            let Some(tab) = item.iter().position(|b| *b == b'\t') else {
                continue;
            };
            let Some(path) = text(&item[tab + 1..]) else {
                continue;
            };
            if !item[..tab].ends_with(b" 0") {
                st.unmerged.insert(path.clone());
            }
            st.tracked.insert(path);
        }
        let mut tracked_dirs: BTreeSet<&str> = BTreeSet::new();
        for path in &st.tracked {
            for (cut, _) in path.match_indices('/') {
                tracked_dirs.insert(&path[..cut]);
            }
        }
        // Only directories that are really there: a tracked path may be
        // deleted, or its parent replaced by a file.
        st.tracked_dirs =
            st.dirs.iter().filter(|d| tracked_dirs.contains(d.as_str())).cloned().collect();

        // `<refname> <oid> <type> <symref>`, HEAD and pseudo refs included.
        for line in lines(data("refs")) {
            let mut parts = line.split(' ');
            let (Some(name), Some(oid)) = (parts.next(), parts.next()) else {
                continue;
            };
            if name == "HEAD" {
                st.head_oid = Some(oid.to_owned());
                st.head_branch =
                    parts.nth(1).and_then(|r| r.strip_prefix("refs/heads/")).map(str::to_owned);
            } else if let Some(branch) = name.strip_prefix("refs/heads/") {
                st.branches.push((branch.to_owned(), oid.to_owned()));
            } else if let Some(tag) = name.strip_prefix("refs/tags/") {
                st.tags.push(tag.to_owned());
            }
        }
        st.stash_depth = lines(data("stash")).count();

        let markers = String::from_utf8_lossy(data("in-progress")).into_owned();
        let has = |name: &str| markers.lines().any(|l| l.split(' ').next() == Some(name));
        // A rebase that stops on a conflict also leaves CHERRY_PICK_HEAD or
        // REVERT_HEAD behind, so the rebase check comes first.
        st.in_progress = if has("rebase-merge") || has("rebase-apply") {
            Some(InProgress::Rebase)
        } else if has("MERGE_HEAD") {
            Some(InProgress::Merge)
        } else if has("CHERRY_PICK_HEAD") {
            Some(InProgress::CherryPick)
        } else if has("REVERT_HEAD") {
            Some(InProgress::Revert)
        } else {
            None
        };
        st
    }

    #[must_use]
    pub fn exists(&self, path: &str) -> bool {
        self.files.iter().any(|f| f.path == path)
            || self.symlinks.iter().any(|s| s == path)
            || self.dirs.iter().any(|d| d == path)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::observe::{Manifest, Record, Separator};

    fn rec(name: &'static str, data: &[u8]) -> Record {
        Record { name, code: 0, data: data.to_vec(), stderr: Vec::new(), separator: Separator::Nul }
    }

    #[test]
    fn parses_status_index_refs_and_markers() {
        let mut manifest = Manifest::default();
        manifest
            .entries
            .insert(b"a.txt".to_vec(), Entry::File { exec: false, size: 3, links: 1, hash: None });
        manifest.entries.insert(b"d".to_vec(), Entry::Dir);
        manifest
            .entries
            .insert(b"d/x".to_vec(), Entry::File { exec: true, size: 0, links: 1, hash: None });
        manifest.entries.insert(b"d/up".to_vec(), Entry::Symlink { target: b"..".to_vec() });
        manifest.entries.insert(b"to-d".to_vec(), Entry::Symlink { target: b"./d".to_vec() });
        manifest.entries.insert(b"out".to_vec(), Entry::Symlink { target: b"../x".to_vec() });
        manifest.entries.insert(b"e".to_vec(), Entry::Dir);
        manifest.entries.insert(b"l".to_vec(), Entry::Symlink { target: b"a.txt".to_vec() });
        let oid = "1".repeat(40);
        let status = [
            &b"1 M. N... 100644 100644 100644 aaa bbb staged only.txt"[..],
            b"1 .M N... 100644 100644 100644 aaa bbb a.txt",
            b"2 R. N... 100644 100644 100644 aaa bbb R100 new name",
            b"old name",
            b"u UU N... 100644 100644 100644 100644 a b c conflict.txt",
            b"? new file",
            b"! build/out.o",
        ]
        .join(&0u8);
        let stage = [
            &b"H 100644 aaa 0\ta.txt"[..],
            b"H 100644 aaa 0\td/x",
            b"H 100644 aaa 0\tgone/y",
            b"M 100644 aaa 1\tconflict.txt",
            b"M 100644 bbb 2\tconflict.txt",
        ]
        .join(&0u8);
        let refs = format!(
            "HEAD {oid} commit refs/heads/main\nORIG_HEAD {oid} commit \nrefs/heads/main {oid} commit \nrefs/heads/f/x {oid} commit \nrefs/stash {oid} commit \nrefs/tags/v1 {oid} tag \n"
        );
        let obs = Observation {
            records: vec![
                rec("status-ignored", &status),
                rec("ls-files-stage", &stage),
                rec("refs", refs.as_bytes()),
                rec("stash", b"stash@{0} x y\nstash@{1} x y\n"),
                rec("in-progress", b"CHERRY_PICK_HEAD abc\nrebase-merge msgnum=1 end=2\n"),
            ],
            manifest,
        };
        let history =
            History { recent: vec![oid.clone(), oid.clone()], no_merged: vec!["f/x".into()] };
        let st = RefState::from_observation(&obs, vec![2], history);
        assert_eq!(st.files.len(), 2);
        assert_eq!(st.dirs, vec!["d", "e"]);
        assert_eq!(st.empty_dirs, vec!["e"]);
        assert_eq!(st.symlinks, vec!["d/up", "l", "out", "to-d"]);
        // `l` leads to a file and `out` out of the tree.
        assert_eq!(st.dir_links, vec!["d/up", "to-d"]);
        assert_eq!(st.tracked_dirs, vec!["d"]);
        assert_eq!(st.no_merged, vec!["f/x"]);
        assert_eq!(st.staged, vec!["staged only.txt", "new name"]);
        assert_eq!(st.unstaged, vec!["a.txt"]);
        assert_eq!(st.untracked, vec!["new file"]);
        assert_eq!(st.ignored, vec!["build/out.o"]);
        assert!(st.tracked.contains("a.txt") && st.tracked.contains("conflict.txt"));
        assert_eq!(st.unmerged.iter().collect::<Vec<_>>(), vec!["conflict.txt"]);
        assert_eq!(st.head_branch.as_deref(), Some("main"));
        assert_eq!(st.head_oid.as_deref(), Some(oid.as_str()));
        assert_eq!(st.branches.len(), 2);
        assert_eq!(st.branches[1].0, "f/x");
        assert_eq!(st.tags, vec!["v1"]);
        assert_eq!(st.stash_depth, 2);
        assert_eq!(st.recent.len(), 2);
        assert_eq!(st.in_progress, Some(InProgress::Rebase));
        assert_eq!(st.open_slots, vec![2]);
        assert!(st.exists("d") && st.exists("l") && !st.exists("nope"));
    }

    #[test]
    fn link_destinations_are_read_lexically() {
        assert_eq!(link_destination("a/b/l", b"../c").as_deref(), Some("a/c"));
        assert_eq!(link_destination("l", b"d/").as_deref(), Some("d"));
        assert_eq!(link_destination("a/l", b"..").as_deref(), Some(""));
        assert_eq!(link_destination("l", b".."), None);
        assert_eq!(link_destination("a/l", b"/etc"), None);
    }

    #[test]
    fn detached_head_has_no_branch() {
        let obs = Observation {
            records: vec![
                rec("refs", b"HEAD abc commit \nrefs/heads/main abc commit \n"),
                rec("in-progress", b"MERGE_HEAD abc\n"),
            ],
            manifest: Manifest::default(),
        };
        let st = RefState::from_observation(&obs, Vec::new(), History::default());
        assert_eq!(st.head_branch, None);
        assert_eq!(st.head_oid.as_deref(), Some("abc"));
        assert_eq!(st.in_progress, Some(InProgress::Merge));
    }
}
