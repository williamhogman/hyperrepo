//! Unvouched roots: ignored build state that walks skip.
//!
//! Directories such as `node_modules` and `target` hold hundreds of
//! thousands of files that git ignores. Walking them on every status
//! would dominate the answer. A listed root is therefore never walked,
//! and is reported as one prefix and one probe path (rule 6). That is
//! sound only while git ignores the directory as a whole, so stock
//! `git check-ignore` confirms it at query time: for every root instance
//! seen for the first time, and for every root whose inputs changed since
//! the last answer. A root that fails the check is walked like any other
//! directory (architecture, section 7.5, "Unvouched roots").
//!
//! This crate never runs git and never asks for a verdict while it
//! computes an answer. `rules::answer` reports the roots it found
//! without a current verdict ([`VerdictRequest`]) and records nothing;
//! the agent then asks stock git about all of them in **one** subprocess
//! (`git -c core.fsmonitor=false check-ignore --stdin -z`), outside the
//! worktree's lock, stores the verdicts here and asks for the answer
//! again. A package install that makes one `node_modules` per package
//! costs one subprocess, not one per package, and no lock is held while
//! git runs (which matters: a git that loads an index with the fsmonitor
//! extension calls the hook, and the hook would wait on that lock).

use std::collections::BTreeMap;

/// A root instance the walk met without a current verdict.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord)]
pub struct VerdictRequest {
    /// The root's path below the worktree root.
    pub root: Vec<u8>,
    /// The inputs a verdict is valid under: the external inputs
    /// (`rules::Inputs::external_inputs`) combined with the change times
    /// of the `.gitignore` files in the upper on the chain from the
    /// root's parent up to the worktree root.
    pub inputs: u64,
}

/// The directory names that may be unvouched: from the agent's
/// repository configuration (`repo.unvouched_roots`).
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnvouchedNames {
    names: Vec<Vec<u8>>,
}

impl UnvouchedNames {
    /// The listed names. A name is one path component.
    #[must_use]
    pub fn new(names: &[String]) -> UnvouchedNames {
        UnvouchedNames { names: names.iter().map(|name| name.clone().into_bytes()).collect() }
    }

    /// Whether a directory with this name is a candidate root.
    #[must_use]
    pub fn is_candidate(&self, name: &[u8]) -> bool {
        self.names.iter().any(|listed| listed == name)
    }
}

/// What the agent remembers about one root instance between answers.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RootVerdict {
    /// Whether stock git ignores the directory as a whole.
    pub ignored: bool,
    /// The inputs the verdict was made under.
    pub inputs: u64,
}

/// Verdicts per worktree, by root path. In memory only: after an agent
/// restart every root is seen for the first time and checked again.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct UnvouchedCache {
    verdicts: BTreeMap<Vec<u8>, RootVerdict>,
}

impl UnvouchedCache {
    /// An empty cache.
    #[must_use]
    pub fn new() -> UnvouchedCache {
        UnvouchedCache::default()
    }

    /// The verdict for a root under the given inputs: `Some(true)` means
    /// the root is unvouched (not walked, reported by rule 6),
    /// `Some(false)` that it is walked, `None` that git must be asked: the
    /// root is new or its inputs changed.
    #[must_use]
    pub fn verdict(&self, root: &[u8], inputs: u64) -> Option<bool> {
        self.verdicts.get(root).filter(|verdict| verdict.inputs == inputs).map(|v| v.ignored)
    }

    /// Store what stock git said about a request.
    pub fn record(&mut self, request: &VerdictRequest, ignored: bool) {
        self.verdicts.insert(request.root.clone(), RootVerdict { ignored, inputs: request.inputs });
    }

    /// Forget roots that are no longer in the upper.
    pub fn retain(&mut self, mut present: impl FnMut(&[u8]) -> bool) {
        self.verdicts.retain(|root, _| present(root));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_root_needs_a_verdict_when_new_and_when_its_inputs_change() {
        let mut cache = UnvouchedCache::new();
        let root = b"web/node_modules";
        assert_eq!(cache.verdict(root, 1), None);
        cache.record(&VerdictRequest { root: root.to_vec(), inputs: 1 }, true);
        assert_eq!(cache.verdict(root, 1), Some(true));
        // A .gitignore edit changes the inputs: git is asked again, and a
        // root that is no longer ignored is walked.
        assert_eq!(cache.verdict(root, 2), None);
        cache.record(&VerdictRequest { root: root.to_vec(), inputs: 2 }, false);
        assert_eq!(cache.verdict(root, 2), Some(false));
        cache.retain(|_| false);
        assert_eq!(cache.verdict(root, 2), None);
        let names = UnvouchedNames::new(&["node_modules".into(), "target".into()]);
        assert!(names.is_candidate(b"target") && !names.is_candidate(b"targets"));
    }
}
