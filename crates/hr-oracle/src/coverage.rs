//! What a run exercised: how often each operation kind was applied, how it
//! ended, and why it failed when it did.
//!
//! A pass says little unless the operations did something. These counters
//! are how a test, or a person, checks that they did.

use std::collections::BTreeMap;

use serde::Serialize;

use crate::ops::{GitOp, Op};
use crate::twin::OpOutcome;

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct KindStats {
    /// Times an operation of this kind was applied.
    pub applied: u64,
    /// Times it reported failure in the reference twin (a non-zero exit of a
    /// git command, an error from a file operation).
    pub failed: u64,
    /// Why it failed: the first line the reference twin printed, with
    /// numbers and quoted names masked so that equal reasons count as one.
    #[serde(skip_serializing_if = "BTreeMap::is_empty")]
    pub reasons: BTreeMap<String, u64>,
}

impl KindStats {
    /// The most frequent reason, with its count.
    #[must_use]
    pub fn top_reason(&self) -> Option<(&str, u64)> {
        self.reasons
            .iter()
            .max_by_key(|(reason, count)| (**count, std::cmp::Reverse(reason.as_str())))
            .map(|(reason, count)| (reason.as_str(), *count))
    }

    pub fn absorb(&mut self, other: &Self) {
        self.applied += other.applied;
        self.failed += other.failed;
        for (reason, count) in &other.reasons {
            *self.reasons.entry(reason.clone()).or_default() += count;
        }
    }
}

/// Counters of one run, by operation kind and by outcome.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Coverage {
    pub kinds: BTreeMap<String, KindStats>,
    /// How often git operations ended in each notable way in the reference
    /// twin, for example `merge:conflict`. See [`outcome_tag`].
    pub outcomes: BTreeMap<String, u64>,
}

impl Coverage {
    /// Count one applied operation with what it did in the reference twin.
    pub fn record(&mut self, op: &Op, reference: &OpOutcome) {
        let stats = self.kinds.entry(op.kind().to_owned()).or_default();
        stats.applied += 1;
        if reference.code != 0 {
            stats.failed += 1;
            *stats.reasons.entry(failure_reason(reference)).or_default() += 1;
        }
        if let Some(tag) = outcome_tag(op, reference) {
            *self.outcomes.entry(tag.to_owned()).or_default() += 1;
        }
    }

    pub fn absorb(&mut self, other: &Self) {
        for (kind, stats) in &other.kinds {
            self.kinds.entry(kind.clone()).or_default().absorb(stats);
        }
        for (tag, count) in &other.outcomes {
            *self.outcomes.entry(tag.clone()).or_default() += count;
        }
    }

    /// Times operations of `kind` were applied and did not fail.
    #[must_use]
    pub fn succeeded(&self, kind: &str) -> u64 {
        self.kinds.get(kind).map_or(0, |s| s.applied - s.failed)
    }

    #[must_use]
    pub fn outcome(&self, tag: &str) -> u64 {
        self.outcomes.get(tag).copied().unwrap_or(0)
    }

    /// A table for humans: one line per kind, least often successful first,
    /// then the outcomes.
    #[must_use]
    pub fn render(&self) -> String {
        let mut out = format!("{:30} {:>8} {:>8}  {}\n", "kind", "applied", "failed", "top reason");
        let mut kinds: Vec<(&String, &KindStats)> = self.kinds.iter().collect();
        kinds.sort_by_key(|(kind, stats)| (stats.applied - stats.failed, kind.as_str()));
        for (kind, stats) in kinds {
            let reason = stats
                .top_reason()
                .map_or_else(String::new, |(reason, count)| format!("{count}x {reason}"));
            out.push_str(&format!("{kind:30} {:8} {:8}  {reason}\n", stats.applied, stats.failed));
        }
        if !self.outcomes.is_empty() {
            out.push_str("outcomes:\n");
            for (tag, count) in &self.outcomes {
                out.push_str(&format!("  {tag:28} {count:8}\n"));
            }
        }
        out
    }
}

const MAX_REASON: usize = 90;

/// The first line of what the reference twin said, with digits masked and
/// quoted names removed.
#[must_use]
pub fn failure_reason(outcome: &OpOutcome) -> String {
    let text = if outcome.stderr.is_empty() { &outcome.stdout } else { &outcome.stderr };
    let line = String::from_utf8_lossy(text).lines().next().unwrap_or("(no output)").to_owned();
    let mut out = String::new();
    let mut in_quote = false;
    for ch in line.chars() {
        match ch {
            '\'' | '"' => {
                in_quote = !in_quote;
                if in_quote {
                    out.push_str("'..'");
                }
            }
            _ if in_quote => {}
            c if c.is_ascii_digit() => out.push('#'),
            c => out.push(c),
        }
    }
    out.chars().take(MAX_REASON).collect()
}

/// Name the way a history operation ended, read off what stock git said
/// in the reference twin. Coverage by operation kind alone cannot tell a
/// fast-forward from a conflict; a suite that claims to exercise both has to
/// be able to check that it did.
#[must_use]
pub fn outcome_tag(op: &Op, outcome: &OpOutcome) -> Option<&'static str> {
    let Op::Git(git) = op else { return None };
    let said = |needle: &str| {
        let needle = needle.as_bytes();
        [&outcome.stdout, &outcome.stderr]
            .iter()
            .any(|stream| stream.windows(needle.len()).any(|w| w == needle))
    };
    let ok = outcome.code == 0;
    let conflict = said("CONFLICT");
    // (conflict, clean, refused) names for the operations that have just
    // those three endings.
    let three_way = |names: [&'static str; 3]| {
        if conflict {
            names[0]
        } else if ok {
            names[1]
        } else {
            names[2]
        }
    };
    // (ok, stopped) names for the operations that conclude something.
    let concluded = |names: [&'static str; 2]| if ok { names[0] } else { names[1] };
    Some(match git {
        GitOp::Merge { .. } if conflict => "merge:conflict",
        GitOp::Merge { .. } if !ok => "merge:refused",
        GitOp::Merge { .. } if said("Fast-forward") => "merge:fast-forward",
        GitOp::Merge { .. } if said("Already up to date") => "merge:up-to-date",
        GitOp::Merge { .. } => "merge:merge-commit",
        GitOp::Rebase { .. } if conflict => "rebase:conflict",
        GitOp::Rebase { .. } if !ok => "rebase:refused",
        GitOp::Rebase { .. } if said("Successfully rebased") => "rebase:clean",
        GitOp::Rebase { .. } => "rebase:nothing-to-do",
        GitOp::RebaseContinue if conflict => "rebase-continue:conflict",
        GitOp::RebaseContinue => concluded(["rebase-continue:ok", "rebase-continue:stopped"]),
        GitOp::RebaseSkip if conflict => "rebase-skip:conflict",
        GitOp::RebaseSkip => concluded(["rebase-skip:ok", "rebase-skip:stopped"]),
        GitOp::CherryPick { .. } => {
            three_way(["cherry-pick:conflict", "cherry-pick:clean", "cherry-pick:refused"])
        }
        GitOp::CherryPickContinue => {
            concluded(["cherry-pick-continue:ok", "cherry-pick-continue:stopped"])
        }
        GitOp::Revert { .. } => three_way(["revert:conflict", "revert:clean", "revert:refused"]),
        GitOp::RevertContinue => concluded(["revert-continue:ok", "revert-continue:stopped"]),
        GitOp::StashPop => {
            three_way(["stash-pop:conflict", "stash-pop:clean", "stash-pop:refused"])
        }
        GitOp::StashApply => {
            three_way(["stash-apply:conflict", "stash-apply:clean", "stash-apply:refused"])
        }
        _ => return None,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn outcome(code: i32, stdout: &str, stderr: &str) -> OpOutcome {
        OpOutcome { code, stdout: stdout.as_bytes().to_vec(), stderr: stderr.as_bytes().to_vec() }
    }

    #[test]
    fn reasons_mask_what_varies() {
        let a =
            outcome(1, "", "error: pathspec 'a b.txt' did not match any file(s) known to git\n");
        let b = outcome(1, "", "error: pathspec 'c' did not match any file(s) known to git\nmore");
        assert_eq!(failure_reason(&a), failure_reason(&b));
        assert_eq!(
            failure_reason(&a),
            "error: pathspec '..' did not match any file(s) known to git"
        );
        assert_eq!(
            failure_reason(&outcome(1, "", "os error 20 (NotADirectory)")),
            "os error ## (NotADirectory)"
        );
        assert_eq!(failure_reason(&outcome(1, "", "")), "(no output)");
        assert_eq!(failure_reason(&outcome(1, "said on stdout\n", "")), "said on stdout");
    }

    #[test]
    fn coverage_counts_kinds_reasons_and_outcomes() {
        let mut cov = Coverage::default();
        let merge = Op::Git(GitOp::Merge { branch: "b".into() });
        cov.record(&merge, &outcome(0, "Fast-forward\n", ""));
        cov.record(&merge, &outcome(1, "CONFLICT (content): x\n", ""));
        cov.record(&merge, &outcome(128, "", "fatal: refusing\n"));
        cov.record(&Op::Delete { path: "x".into() }, &outcome(0, "", ""));
        assert_eq!(cov.kinds["git_merge"].applied, 3);
        assert_eq!(cov.kinds["git_merge"].failed, 2);
        assert_eq!(cov.succeeded("git_merge"), 1);
        assert_eq!(cov.succeeded("git_rebase"), 0);
        assert_eq!(cov.outcome("merge:fast-forward"), 1);
        assert_eq!(cov.outcome("merge:conflict"), 1);
        assert_eq!(cov.outcome("merge:refused"), 1);
        assert_eq!(cov.kinds["git_merge"].top_reason(), Some(("CONFLICT (content): x", 1)));

        let mut twice = cov.clone();
        twice.absorb(&cov);
        assert_eq!(twice.kinds["git_merge"].applied, 6);
        assert_eq!(twice.outcome("merge:conflict"), 2);
        let table = twice.render();
        assert!(table.contains("git_merge"), "{table}");
        assert!(table.contains("merge:refused"), "{table}");
        // Equally often successful: by name.
        assert!(table.find("git_merge").unwrap() > table.find("delete").unwrap());
    }

    #[test]
    fn conclusions_are_named() {
        let tag =
            |op: GitOp, code: i32, text: &str| outcome_tag(&Op::Git(op), &outcome(code, text, ""));
        assert_eq!(tag(GitOp::RebaseContinue, 0, ""), Some("rebase-continue:ok"));
        assert_eq!(tag(GitOp::RebaseContinue, 1, "CONFLICT x"), Some("rebase-continue:conflict"));
        assert_eq!(tag(GitOp::RebaseSkip, 0, ""), Some("rebase-skip:ok"));
        assert_eq!(tag(GitOp::RevertContinue, 1, ""), Some("revert-continue:stopped"));
        assert_eq!(tag(GitOp::StashApply, 0, ""), Some("stash-apply:clean"));
        assert_eq!(tag(GitOp::Status, 0, ""), None);
        assert_eq!(outcome_tag(&Op::Delete { path: "x".into() }, &outcome(0, "", "")), None);
    }
}
