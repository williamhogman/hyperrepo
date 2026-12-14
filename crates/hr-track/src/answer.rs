//! The answer to a hook query, and its encoding for git.
//!
//! Git's hook protocol version 2 reads from the hook's stdout
//! `<new token> NUL (<path> NUL)*`. A path names a file; a path that ends
//! in `/` names a directory and everything below it; the single path `/`
//! means anything may have changed (architecture, section 7.5, "What git
//! does with an answer").

use hr_common::Token;

/// A list of paths and prefixes, each terminated by NUL, as git reads
/// them. Paths are relative to the worktree root and never start with
/// `/`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PathList {
    bytes: Vec<u8>,
    count: u64,
}

impl PathList {
    /// An empty list.
    #[must_use]
    pub fn new() -> PathList {
        PathList::default()
    }

    /// Add a file path.
    pub fn push_path(&mut self, path: &[u8]) {
        self.bytes.extend_from_slice(path);
        self.bytes.push(0);
        self.count += 1;
    }

    /// Add a directory prefix: the directory's path with `/` appended.
    pub fn push_prefix(&mut self, dir: &[u8]) {
        self.bytes.extend_from_slice(dir);
        self.bytes.extend_from_slice(b"/\0");
        self.count += 1;
    }

    /// Add the probe path of a directory: `<dir>/.hr-probe`, or
    /// `.hr-probe` for the root (the empty path).
    pub fn push_probe(&mut self, dir: &[u8]) {
        if !dir.is_empty() {
            self.bytes.extend_from_slice(dir);
            self.bytes.push(b'/');
        }
        self.bytes.extend_from_slice(crate::PROBE_NAME);
        self.bytes.push(0);
        self.count += 1;
    }

    /// Number of entries.
    #[must_use]
    pub fn len(&self) -> u64 {
        self.count
    }

    /// Whether the list has no entry.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.count == 0
    }

    /// The entries, NUL-terminated, in insertion order.
    #[must_use]
    pub fn as_bytes(&self) -> &[u8] {
        &self.bytes
    }

    /// The entries, without their terminators.
    pub fn iter(&self) -> impl Iterator<Item = &[u8]> {
        self.bytes.split(|byte| *byte == 0).filter(|entry| !entry.is_empty())
    }
}

/// What an answer names.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Paths {
    /// `/` alone: every tracked entry is checked by git and the untracked
    /// cache is suspended for that process. Never combined with other
    /// paths: git would discard them.
    Everything,
    /// The listed paths and prefixes; possibly none, which vouches for
    /// everything.
    Listed(PathList),
}

/// One answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Answer {
    /// The token git stores in the index and sends with the next query.
    /// A repair token whenever `paths` is [`Paths::Everything`].
    pub token: Token,
    /// What may have changed since the query's token.
    pub paths: Paths,
}

impl Answer {
    /// The bytes git expects on the hook's stdout, appended to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) {
        out.extend_from_slice(&self.token.encode());
        out.push(0);
        match &self.paths {
            Paths::Everything => out.extend_from_slice(b"/\0"),
            Paths::Listed(list) => out.extend_from_slice(list.as_bytes()),
        }
    }

    /// Whether the invariant between token and paths holds: `/` carries a
    /// repair token, and only `/` does.
    #[must_use]
    pub fn is_well_formed(&self) -> bool {
        matches!(self.paths, Paths::Everything) == self.token.stamp.is_repair()
    }
}

#[cfg(test)]
mod tests {
    use hr_common::{Epoch, Stamp, WorktreeId};

    use super::*;

    fn token(repair: bool) -> Token {
        let stamp = Stamp::from_ctime_ns(1_000);
        Token {
            worktree: "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse::<WorktreeId>().unwrap(),
            epoch: Epoch(9),
            stamp: if repair { stamp.repair() } else { stamp },
        }
    }

    #[test]
    fn encodings_are_what_git_reads() {
        let mut list = PathList::new();
        list.push_path(b"src/main.rs");
        list.push_prefix(b"docs");
        list.push_probe(b"src");
        list.push_probe(b"");
        assert_eq!(list.len(), 4);
        assert_eq!(list.as_bytes(), b"src/main.rs\0docs/\0src/.hr-probe\0.hr-probe\0");
        assert_eq!(list.iter().count(), 4);

        let mut out = Vec::new();
        Answer { token: token(false), paths: Paths::Listed(list) }.encode(&mut out);
        assert!(out.starts_with(b"hr1:01ARZ3NDEKTSV4RRFFQ69G5FAV:"));
        assert_eq!(out[hr_common::Token::LEN], 0);
        assert!(out.ends_with(b"\0.hr-probe\0"));

        out.clear();
        Answer { token: token(true), paths: Paths::Everything }.encode(&mut out);
        assert!(out.ends_with(b"\0/\0"));

        out.clear();
        Answer { token: token(false), paths: Paths::Listed(PathList::new()) }.encode(&mut out);
        assert_eq!(out.len(), hr_common::Token::LEN + 1);
    }

    #[test]
    fn slash_and_repair_go_together() {
        assert!(Answer { token: token(true), paths: Paths::Everything }.is_well_formed());
        assert!(!Answer { token: token(false), paths: Paths::Everything }.is_well_formed());
        assert!(
            !Answer { token: token(true), paths: Paths::Listed(PathList::new()) }.is_well_formed()
        );
    }
}
