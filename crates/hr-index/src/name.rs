//! The names stock git refuses to put in an index, as the writer reports
//! them.
//!
//! Git checks a path when an entry enters an index (`verify_path` in
//! `read-cache.c`) and never again: a checkout trusts the index it reads.
//! The writer puts entries into an index without git, so it applies the
//! same check. The rules themselves are in `hr-core`:
//! `hr_core::path::validate_name` refuses `.`, `..` and `.git` in any
//! letter case, and `hr_core::path::judge` says what one component means
//! for the entries at or below it, with git's default settings on Linux
//! (`core.protectNTFS` on, `core.protectHFS` off). This module names the
//! rule an entry breaks.
//!
//! `tests/git_names.rs` holds the writer to the `git` binary, name by
//! name and shape by shape.

use std::fmt;

use hr_core::Mode;
use hr_core::path::Refusal;

/// The rule of stock git that a path breaks, so that git would not put it
/// in an index (`verify_path` in git's `read-cache.c`, with git's default
/// settings on Linux).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NameRule {
    /// A component of the path is a name Windows would resolve to `.git`:
    /// `.git` or `git~1`, then spaces and dots, then the end of the
    /// component, a `:` or a `\`; at the start of the component or after
    /// a `\` in it. Git refuses it while `core.protectNTFS` is on, which
    /// is its default on every platform.
    DotGit,
    /// The entry is a symbolic link, and its name is one Windows would
    /// resolve to `.gitmodules`, or a directory above it is named
    /// `.gitmodules` or such a name followed by a `:`.
    GitmodulesLink,
}

impl fmt::Display for NameRule {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            NameRule::DotGit => "a component is a spelling of .git",
            NameRule::GitmodulesLink => "a symbolic link at or below .gitmodules",
        })
    }
}

/// The rule an entry of `mode` breaks, if git refuses it. `refusal` is
/// what the entry's own name and the names of the directories above it
/// mean together.
pub(crate) fn broken_rule(refusal: Refusal, mode: Mode) -> Option<NameRule> {
    if refusal.every_entry {
        Some(NameRule::DotGit)
    } else if refusal.symlinks && mode == Mode::Symlink {
        Some(NameRule::GitmodulesLink)
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_rule_an_entry_breaks() {
        let refusal = |every_entry, symlinks| Refusal { every_entry, symlinks };
        for mode in [Mode::Regular, Mode::Executable, Mode::Symlink, Mode::Gitlink] {
            assert_eq!(broken_rule(refusal(false, false), mode), None);
            assert_eq!(broken_rule(refusal(true, false), mode), Some(NameRule::DotGit));
            // Both rules: the one that holds for every entry is named.
            assert_eq!(broken_rule(refusal(true, true), mode), Some(NameRule::DotGit));
            let link = (mode == Mode::Symlink).then_some(NameRule::GitmodulesLink);
            assert_eq!(broken_rule(refusal(false, true), mode), link);
        }
        // The rule agrees with `hr-core` on what is refused.
        for mode in [Mode::Regular, Mode::Symlink] {
            for (every_entry, symlinks) in [(false, false), (true, false), (false, true)] {
                let refusal = refusal(every_entry, symlinks);
                assert_eq!(broken_rule(refusal, mode).is_some(), refusal.refuses(mode));
            }
        }
    }
}
