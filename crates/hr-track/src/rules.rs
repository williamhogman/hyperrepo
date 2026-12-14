//! The answer rules (architecture, section 7.5).
//!
//! For an honoured token, outside unvouched roots, the answer is the
//! union of:
//!
//! 1. every non-directory entry in the upper except the root `.git`
//!    file, whiteouts included, as a path;
//! 2. a probe path `<dir>/.hr-probe` for every upper directory whose
//!    change time is not older than the token's stamp, and for every
//!    upper directory when the token is a repair token;
//! 3. every opaque or redirected upper directory as a prefix, with a
//!    probe path for each directory of the merged subtree below a
//!    redirect;
//! 4. every path in the seen set that is no longer in the upper;
//! 5. every upper directory whose change time is not older than the
//!    token's stamp, as a prefix;
//! 6. every unvouched root present in the upper as a prefix and a probe
//!    path.
//!
//! When rule 5 names the upper root, or the token is not honoured, the
//! answer is `/` alone, with a repair token.
//!
//! "Not older than the stamp" is: change time `>=` the stamp's instant
//! minus `judge::STAMP_SLACK_NS`. A change in the same clock tick as the
//! cookie is reported again, never missed, and so is a change that an
//! undetected small backward step of the clock put just before the
//! stamp.
//!
//! ## Verdicts first
//!
//! An unvouched root (rule 6) needs stock git's word that it is ignored,
//! and this crate never runs git. [`answer`] therefore has two outcomes.
//! When the walk meets a candidate root without a current verdict it
//! stops caring about the answer, collects every such root and returns
//! [`Outcome::NeedVerdicts`]: nothing is recorded, no token is issued.
//! The caller gets the verdicts in one git subprocess, with no lock
//! held, stores them in the [`UnvouchedCache`], touches the cookie again
//! and calls [`answer`] again. New roots are rare (a package install),
//! so the second walk is rare; a caller that gets `NeedVerdicts` three
//! times in a row fails the query, and git scans.
//!
//! Before the answer is returned, every rule 1 path is added to the seen
//! set and the set's record is written. The new token carries the
//! current epoch and the walk stamp. The upper is walked for every
//! query, also when the answer is `/`.
//!
//! What a verdict is valid under is hashed from the external inputs and
//! from the `.gitignore` entries of the upper on the way from the
//! worktree root down to the root's parent; a walk visits a `.gitignore`
//! before its siblings so that they are known in time. An ignore file
//! that changed in the clock tick of the walk's cookie, or later, can
//! change again without a new change time: the walk stamp then joins the
//! inputs, and the verdict is asked for again by the next walk.
//!
//! ## What `/` does not do
//!
//! `/` makes git check every tracked entry. For untracked files it only
//! turns the monitor's word off for that process: git 2.53 then
//! validates its untracked cache by the stat data of each directory,
//! and in the default status mode that leaves an untracked directory
//! listed after it was emptied, when its parent did not change
//! [measured on the VM: `tests/vm_git.rs`]. The repair token makes the
//! answer after a `/` probe every upper directory, which corrects the
//! cache; the status that received the `/` itself can still print the
//! stale line. No answer can prevent that.
//!
//! Status of the rules: deferred pending spike S2. If the model or the
//! oracle rejects the narrowed rule 2, [`RuleOptions::probe_every_query`]
//! returns rule 2 to every query; that switch exists for that outcome
//! only and is removed when S2 closes.

use std::collections::HashSet;

use hr_common::durable::checksum64;
use hr_common::{Stamp, Token};

use crate::TrackError;
use crate::answer::{Answer, PathList, Paths};
use crate::judge::{EpochBinding, Judgement, STAMP_SLACK_NS, TrackState, judge};
use crate::seen::SeenSet;
use crate::unvouched::{UnvouchedCache, UnvouchedNames, VerdictRequest};
use crate::upper::{BaseDirs, UpperEntry, UpperKind, UpperView, Walk};

/// The fallback switch of spike S2.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct RuleOptions {
    /// Apply rule 2 to every upper directory on every query, as the
    /// refuters ran it. Costs one index write per status.
    pub probe_every_query: bool,
}

/// Everything one answer is computed from.
pub struct Inputs<'a> {
    /// The token git passed, verbatim.
    pub token: &'a [u8],
    /// The worktree's tracking state for this query. `walk_stamp` is the
    /// change time of the cookie, touched before `upper` is walked.
    pub state: TrackState,
    /// The binding to store with the answer.
    pub binding: EpochBinding,
    /// The worktree's upper.
    pub upper: &'a dyn UpperView,
    /// The directories of the snapshot below it.
    pub base: &'a dyn BaseDirs,
    /// The worktree's seen set.
    pub seen: &'a mut dyn SeenSet,
    /// Candidate names of unvouched roots.
    pub unvouched: &'a UnvouchedNames,
    /// Verdicts kept between answers. Read only: the caller records new
    /// ones between two calls.
    pub verdicts: &'a UnvouchedCache,
    /// A hash of everything that decides ignore results outside the
    /// worktree: `info/exclude` and `core.excludesFile`, by content. The
    /// agent computes it before it takes the worktree's lock.
    pub external_inputs: u64,
    /// The S2 fallback switch.
    pub options: RuleOptions,
}

impl std::fmt::Debug for Inputs<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Inputs").field("state", &self.state).finish_non_exhaustive()
    }
}

/// What an answer cost, for the `hook.answer` event and the counters.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AnswerStats {
    /// Upper entries visited.
    pub walked: u64,
    /// Paths added to the seen set.
    pub seen_added: u64,
    /// Unvouched roots reported by rule 6.
    pub unvouched_roots: u64,
    /// Why the token was not honoured, if it was not.
    pub not_honoured: Option<crate::judge::NotHonoured>,
}

/// What [`answer`] came to.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Outcome {
    /// The answer, recorded in the seen set.
    Answer(Answer, AnswerStats),
    /// These roots have no current verdict. Nothing was recorded. Get the
    /// verdicts, store them and ask again. Sorted, without duplicates.
    NeedVerdicts(Vec<VerdictRequest>),
}

/// Compute the answer to one hook query and record it in the seen set.
///
/// On `Ok(Outcome::Answer)` the answer is a superset of what changed
/// since the token, or `/`. On `Ok(Outcome::NeedVerdicts)` and on `Err`
/// nothing was recorded; after an `Err` the hook must exit non-zero.
///
/// The upper is walked for every query, also when the answer will be
/// `/`: the seen set then holds every rule 1 path that was in the upper
/// at any walk of the epoch, whatever the token was.
pub fn answer(inputs: &mut Inputs<'_>) -> Result<Outcome, TrackError> {
    let (since, repair, not_honoured) = match judge(inputs.token, &inputs.state) {
        Judgement::Honoured { since, repair } => (Some(since), repair, None),
        Judgement::NotHonoured(reason) => (None, false, Some(reason)),
    };
    // "Not older than the stamp", as a lower bound on change times.
    let threshold = since.map(|stamp| stamp.ctime_ns().saturating_sub(STAMP_SLACK_NS));
    let probe_all = repair || inputs.options.probe_every_query;

    // Rule 5 at the root has no prefix form: it is `/`.
    let root_ctime = inputs.upper.root_ctime_ns()?;
    let root_changed = threshold.is_some_and(|bound| root_ctime >= bound);

    let mut walker = Walker {
        threshold,
        probe_all,
        walk_stamp: inputs.state.walk_stamp,
        external_inputs: inputs.external_inputs,
        base: inputs.base,
        unvouched: inputs.unvouched,
        verdicts: inputs.verdicts,
        stack: vec![Frame { path: Vec::new(), lower: Some(Vec::new()), gitignore: None }],
        list: PathList::new(),
        present: PathList::new(),
        unvouched_roots: Vec::new(),
        need: Vec::new(),
        walked: 0,
        error: None,
    };
    if probe_all && !root_changed {
        walker.list.push_probe(b"");
    }
    inputs.upper.walk(&mut |entry| walker.visit(entry))?;
    let Walker { mut list, present, unvouched_roots, mut need, walked, error, .. } = walker;
    if let Some(error) = error {
        return Err(error);
    }
    if !need.is_empty() {
        need.sort();
        need.dedup();
        return Ok(Outcome::NeedVerdicts(need));
    }

    // Rule 4, and what this answer adds to the seen set.
    let current: HashSet<&[u8]> = present.iter().collect();
    let mut added = PathList::new();
    for path in present.iter() {
        if !inputs.seen.contains(path) {
            added.push_path(path);
        }
    }
    let skipped: HashSet<&[u8]> = unvouched_roots.iter().map(Vec::as_slice).collect();
    inputs.seen.for_each(&mut |path| {
        if !current.contains(path) && !below_any(path, &skipped) {
            list.push_path(path);
        }
    });

    let everything = not_honoured.is_some() || root_changed;
    let stamp = Stamp::from_ctime_ns(inputs.state.walk_stamp.ctime_ns());
    let token = Token {
        worktree: inputs.state.caller,
        epoch: inputs.state.epoch,
        stamp: if everything { stamp.repair() } else { stamp },
    };
    inputs.seen.record_answer(&added, token.stamp.raw(), inputs.binding)?;
    let stats = AnswerStats {
        walked,
        seen_added: added.len(),
        unvouched_roots: unvouched_roots.len() as u64,
        not_honoured,
    };
    let paths = if everything { Paths::Everything } else { Paths::Listed(list) };
    Ok(Outcome::Answer(Answer { token, paths }, stats))
}

/// Whether `path` lies below one of `roots`.
fn below_any(path: &[u8], roots: &HashSet<&[u8]>) -> bool {
    !roots.is_empty()
        && path.iter().enumerate().any(|(at, byte)| *byte == b'/' && roots.contains(&path[..at]))
}

/// One upper directory on the way from the root to the entry a walk is
/// at.
struct Frame {
    /// The directory's path below the upper root; empty for the root.
    path: Vec<u8>,
    /// The snapshot directory it merges with, if any: `None` below an
    /// opaque directory and for a directory the snapshot never had as
    /// far as the upper tells (the caller's `BaseDirs` decides whether a
    /// path exists).
    lower: Option<Vec<u8>>,
    /// The `.gitignore` entry of this directory in the upper: a tag for
    /// what it is and its change time.
    gitignore: Option<(u8, u64)>,
}

/// The state of one walk.
struct Walker<'a> {
    threshold: Option<u64>,
    probe_all: bool,
    walk_stamp: Stamp,
    external_inputs: u64,
    base: &'a dyn BaseDirs,
    unvouched: &'a UnvouchedNames,
    verdicts: &'a UnvouchedCache,
    stack: Vec<Frame>,
    /// The answer for an honoured token, rule 4 excepted.
    list: PathList,
    /// Every rule 1 path of this walk.
    present: PathList,
    /// Roots reported by rule 6 and not walked.
    unvouched_roots: Vec<Vec<u8>>,
    need: Vec<VerdictRequest>,
    walked: u64,
    error: Option<TrackError>,
}

impl Walker<'_> {
    fn visit(&mut self, entry: &UpperEntry<'_>) -> Walk {
        match self.entry(entry) {
            Ok(next) => next,
            Err(error) => {
                self.error = Some(error);
                Walk::Stop
            }
        }
    }

    fn entry(&mut self, entry: &UpperEntry<'_>) -> Result<Walk, TrackError> {
        self.walked += 1;
        let path = entry.path;
        let (parent, name) = match path.iter().rposition(|byte| *byte == b'/') {
            Some(slash) => (&path[..slash], &path[slash + 1..]),
            None => (&path[..0], path),
        };
        // A walk is depth first: the parent of an entry is on the stack.
        while self.stack.last().is_some_and(|frame| frame.path != parent) {
            self.stack.pop();
        }
        if self.stack.is_empty() || name.is_empty() {
            return Err(TrackError::Unsupported {
                path: String::from_utf8_lossy(path).into_owned(),
                detail: "the upper walk is not depth first".to_owned(),
            });
        }
        if parent.is_empty() && name == b".git" {
            // The gitfile creation wrote: git ignores the name itself.
            return Ok(Walk::SkipChildren);
        }
        if entry.kind != UpperKind::Directory {
            if name == b".gitignore"
                && let Some(frame) = self.stack.last_mut()
            {
                let tag = if entry.kind == UpperKind::Whiteout { 2 } else { 1 };
                frame.gitignore = Some((tag, entry.ctime_ns));
            }
            // Rule 1.
            self.list.push_path(path);
            self.present.push_path(path);
            return Ok(Walk::Continue);
        }

        if self.unvouched.is_candidate(name) {
            let inputs = self.ignore_inputs();
            match self.verdicts.verdict(path, inputs) {
                Some(true) => {
                    // Rule 6.
                    self.list.push_prefix(path);
                    self.list.push_probe(path);
                    self.unvouched_roots.push(path.to_vec());
                    return Ok(Walk::SkipChildren);
                }
                Some(false) => {}
                None => {
                    self.need.push(VerdictRequest { root: path.to_vec(), inputs });
                    return Ok(Walk::SkipChildren);
                }
            }
        }

        let changed = self.threshold.is_some_and(|bound| entry.ctime_ns >= bound);
        if changed || self.probe_all {
            // Rule 2.
            self.list.push_probe(path);
        }
        if changed || entry.opaque || entry.redirect.is_some() {
            // Rules 3 and 5.
            self.list.push_prefix(path);
        }
        let parent_lower = self.stack.last().and_then(|frame| frame.lower.as_deref());
        let lower = lower_path(parent_lower, name, entry);
        if entry.redirect.is_some()
            && let Some(lower) = &lower
        {
            // Rule 3: the directories that show through the redirect.
            let list = &mut self.list;
            let mut below = path.to_vec();
            below.push(b'/');
            let prefix = below.len();
            self.base.subdirectories(lower, &mut |relative| {
                below.truncate(prefix);
                below.extend_from_slice(relative);
                list.push_probe(&below);
            })?;
        }
        self.stack.push(Frame { path: path.to_vec(), lower, gitignore: None });
        Ok(Walk::Continue)
    }

    /// What a verdict on a root below the current directory is valid
    /// under: the external inputs and the `.gitignore` entries of the
    /// upper from the worktree root down to the current directory.
    ///
    /// A `.gitignore` that changed in the clock tick of this walk's
    /// cookie, or later, can change again without a new change time. The
    /// walk stamp is then part of the inputs, so a verdict made under
    /// them is not reused by a later walk.
    fn ignore_inputs(&self) -> u64 {
        let racy_from = self.walk_stamp.ctime_ns().saturating_sub(STAMP_SLACK_NS);
        let mut bytes = Vec::with_capacity(16 + 9 * self.stack.len());
        bytes.extend_from_slice(&self.external_inputs.to_le_bytes());
        let mut racy = false;
        for frame in &self.stack {
            match frame.gitignore {
                None => bytes.push(0),
                Some((tag, ctime)) => {
                    bytes.push(tag);
                    bytes.extend_from_slice(&ctime.to_le_bytes());
                    racy |= ctime >= racy_from;
                }
            }
        }
        if racy {
            bytes.push(0xff);
            bytes.extend_from_slice(&self.walk_stamp.raw().to_le_bytes());
        }
        checksum64(&bytes)
    }
}

/// The snapshot directory an upper directory merges with (overlayfs
/// `ovl_lookup`): none when it is opaque; the redirect's target when it
/// has one; else its own name below its parent's.
fn lower_path(parent: Option<&[u8]>, name: &[u8], entry: &UpperEntry<'_>) -> Option<Vec<u8>> {
    if entry.opaque {
        return None;
    }
    let join = |parent: &[u8], name: &[u8]| {
        let mut path = parent.to_vec();
        if !path.is_empty() {
            path.push(b'/');
        }
        path.extend_from_slice(name);
        path
    };
    match entry.redirect {
        Some(redirect) => match redirect.strip_prefix(b"/") {
            Some(absolute) => Some(absolute.to_vec()),
            None => parent.map(|parent| join(parent, redirect)),
        },
        None => parent.map(|parent| join(parent, name)),
    }
}

/// Whether any entry of the upper changed at or after `since` minus
/// `judge::STAMP_SLACK_NS`: the late-work check of removal (architecture,
/// section 4.3, step 4). Unvouched roots are walked here: ignored work
/// is still work.
pub fn changed_since(upper: &dyn UpperView, since: Stamp) -> Result<bool, TrackError> {
    let bound = since.ctime_ns().saturating_sub(STAMP_SLACK_NS);
    if upper.root_ctime_ns()? >= bound {
        return Ok(true);
    }
    let mut changed = false;
    upper.walk(&mut |entry| {
        if entry.ctime_ns >= bound {
            changed = true;
            Walk::Stop
        } else {
            Walk::Continue
        }
    })?;
    Ok(changed)
}

/// Whether the upper holds more than creation wrote: anything but the
/// root `.git` file and empty top-level directories. Attach never
/// deletes such an upper (INV-NO-WORK-LOST).
///
/// A top-level directory that is opaque or redirected counts as work:
/// creation makes plain directories, and those two hide or move what the
/// snapshot has there.
pub fn holds_work(upper: &dyn UpperView) -> Result<bool, TrackError> {
    let mut work = false;
    upper.walk(&mut |entry| {
        let top_level = !entry.path.contains(&b'/');
        let creation_wrote = top_level
            && match entry.kind {
                UpperKind::Directory => !entry.opaque && entry.redirect.is_none(),
                _ => entry.path == b".git",
            };
        if creation_wrote {
            Walk::Continue
        } else {
            work = true;
            Walk::Stop
        }
    })?;
    Ok(work)
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeSet;

    use hr_common::clock::BootId;
    use hr_common::error::Classify;
    use hr_common::{Epoch, WorktreeId};

    use super::*;
    use crate::judge::NotHonoured;
    use crate::seen::MemSeen;
    use crate::upper::{MemBase, MemEntry, MemUpper};

    const NOW: u64 = 1_700_000_000_000_000_000;
    /// Change time of what creation wrote.
    const CREATED: u64 = NOW - 60_000_000_000;
    /// The creation stamp.
    const CREATION_STAMP: u64 = NOW - 50_000_000_000;
    /// A change time after the creation stamp.
    const LATER: u64 = NOW - 10_000_000_000;

    fn id() -> WorktreeId {
        "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap()
    }

    fn binding() -> EpochBinding {
        EpochBinding { boot_id: BootId([1; 16]), attach: 1, clock_offset_ns: 0 }
    }

    fn state() -> TrackState {
        TrackState {
            caller: id(),
            epoch: Epoch(9),
            creation_epoch: Epoch(9),
            creation_stamp: Stamp::from_ctime_ns(CREATION_STAMP),
            walk_stamp: Stamp::from_ctime_ns(NOW),
        }
    }

    fn creation_token() -> Vec<u8> {
        Token::creation(id()).encode().to_vec()
    }

    fn token_at(ctime: u64) -> Vec<u8> {
        Token { worktree: id(), epoch: Epoch(9), stamp: Stamp::from_ctime_ns(ctime) }
            .encode()
            .to_vec()
    }

    /// What one test needs around a call of `answer`.
    struct Fixture {
        upper: MemUpper,
        base: MemBase,
        seen: MemSeen,
        names: UnvouchedNames,
        verdicts: UnvouchedCache,
        state: TrackState,
        options: RuleOptions,
        external: u64,
    }

    impl Fixture {
        /// An upper as creation leaves it: the `.git` file and two empty
        /// top-level directories, older than the creation stamp.
        fn new() -> Fixture {
            let mut fixture = Fixture {
                upper: MemUpper { root_ctime_ns: CREATED, ..MemUpper::default() },
                base: MemBase::default(),
                seen: MemSeen::new(Epoch(9), binding()),
                names: UnvouchedNames::new(&["node_modules".to_owned()]),
                verdicts: UnvouchedCache::new(),
                state: state(),
                options: RuleOptions::default(),
                external: 0,
            };
            fixture.put(".git", UpperKind::File, CREATED);
            fixture.put("src", UpperKind::Directory, CREATED);
            fixture.put("docs", UpperKind::Directory, CREATED);
            fixture
        }

        fn put(&mut self, path: &str, kind: UpperKind, ctime_ns: u64) -> &mut MemEntry {
            self.upper
                .entries
                .entry(path.as_bytes().to_vec())
                .insert_entry(MemEntry { kind, ctime_ns, opaque: false, redirect: None })
                .into_mut()
        }

        fn ask(&mut self, token: &[u8]) -> Result<Outcome, TrackError> {
            answer(&mut Inputs {
                token,
                state: self.state,
                binding: binding(),
                upper: &self.upper,
                base: &self.base,
                seen: &mut self.seen,
                unvouched: &self.names,
                verdicts: &self.verdicts,
                external_inputs: self.external,
                options: self.options,
            })
        }

        /// The answer to a query that needs no verdict.
        fn answer(&mut self, token: &[u8]) -> (Answer, AnswerStats) {
            match self.ask(token).unwrap() {
                Outcome::Answer(answer, stats) => (answer, stats),
                Outcome::NeedVerdicts(requests) => panic!("verdicts needed: {requests:?}"),
            }
        }

        /// The listed paths of an answer, sorted.
        fn listed(&mut self, token: &[u8]) -> Vec<String> {
            let (answer, _) = self.answer(token);
            assert!(answer.is_well_formed());
            match answer.paths {
                Paths::Listed(list) => {
                    let mut paths: Vec<String> = list
                        .iter()
                        .map(|path| String::from_utf8_lossy(path).into_owned())
                        .collect();
                    paths.sort();
                    paths
                }
                Paths::Everything => panic!("the answer is /"),
            }
        }

        fn seen_paths(&self) -> Vec<String> {
            let mut paths = Vec::new();
            self.seen.for_each(&mut |path| paths.push(String::from_utf8_lossy(path).into_owned()));
            paths
        }
    }

    #[test]
    fn a_clean_worktree_gets_an_empty_answer_and_the_seen_set_is_not_touched() {
        let mut fixture = Fixture::new();
        let before = fixture.seen.clone();
        let (answer, stats) = fixture.answer(&creation_token());
        assert_eq!(answer.paths, Paths::Listed(PathList::new()));
        assert_eq!(
            answer.token,
            Token { worktree: id(), epoch: Epoch(9), stamp: Stamp::from_ctime_ns(NOW) }
        );
        assert_eq!(stats, AnswerStats { walked: 3, ..AnswerStats::default() });
        assert_eq!(fixture.seen, before);
        // The token of that answer gets the same.
        assert!(fixture.listed(&answer.token.encode()).is_empty());
    }

    #[test]
    fn rule_1_names_every_file_symlink_whiteout_and_other_entry_but_the_git_file() {
        let mut fixture = Fixture::new();
        fixture.put("src/main.rs", UpperKind::File, CREATED);
        fixture.put("src/link", UpperKind::Symlink, CREATED);
        fixture.put("src/gone", UpperKind::Whiteout, CREATED);
        fixture.put("src/socket", UpperKind::Other, CREATED);
        fixture.put("src/.git", UpperKind::File, CREATED);
        let (answer, stats) = fixture.answer(&creation_token());
        let Paths::Listed(list) = answer.paths else { panic!() };
        // In walk order: byte order of names in each directory.
        assert_eq!(list.as_bytes(), b"src/.git\0src/gone\0src/link\0src/main.rs\0src/socket\0");
        assert_eq!((stats.walked, stats.seen_added), (8, 5));
        // Every rule 1 path is in the seen set before the answer leaves.
        assert_eq!(
            fixture.seen_paths(),
            ["src/.git", "src/gone", "src/link", "src/main.rs", "src/socket"]
        );
        // The same again adds nothing.
        let (_, stats) = fixture.answer(&creation_token());
        assert_eq!(stats.seen_added, 0);
    }

    #[test]
    fn rules_2_and_5_name_a_directory_changed_since_the_stamp_and_only_that() {
        let mut fixture = Fixture::new();
        fixture.put("src/old", UpperKind::Directory, CREATED);
        fixture.put("src/new", UpperKind::Directory, LATER);
        fixture.put("src/new/deeper", UpperKind::Directory, LATER + 5);
        fixture.put("docs", UpperKind::Directory, LATER);
        assert_eq!(
            fixture.listed(&creation_token()),
            [
                "docs/",
                "docs/.hr-probe",
                "src/new/",
                "src/new/.hr-probe",
                "src/new/deeper/",
                "src/new/deeper/.hr-probe"
            ]
        );
        // A token issued after the changes vouches for them.
        assert!(fixture.listed(&token_at(LATER + 1_000_000_000)).is_empty());
        // An older token does not, however often it is sent.
        assert_eq!(fixture.listed(&token_at(LATER - 1)).len(), 6);
    }

    #[test]
    fn not_older_than_the_stamp_reaches_back_by_the_slack() {
        let mut fixture = Fixture::new();
        fixture.put("src", UpperKind::Directory, LATER - STAMP_SLACK_NS);
        fixture.put("docs", UpperKind::Directory, LATER - STAMP_SLACK_NS - 1);
        assert_eq!(fixture.listed(&token_at(LATER)), ["src/", "src/.hr-probe"]);
        // The same tick as the cookie is reported again, never missed.
        fixture.put("docs", UpperKind::Directory, LATER);
        assert_eq!(fixture.listed(&token_at(LATER)).len(), 4);
    }

    #[test]
    fn a_changed_root_is_everything_with_a_repair_token() {
        let mut fixture = Fixture::new();
        fixture.put("scratch.txt", UpperKind::File, LATER);
        fixture.upper.root_ctime_ns = LATER;
        let (answer, stats) = fixture.answer(&creation_token());
        assert_eq!(answer.paths, Paths::Everything);
        assert!(answer.token.stamp.is_repair() && answer.is_well_formed());
        assert_eq!(answer.token.stamp.ctime_ns(), NOW);
        assert_eq!(stats.not_honoured, None);
        // The walk still ran: what it saw is in the seen set.
        assert_eq!(fixture.seen_paths(), ["scratch.txt"]);

        // The repair token: every upper directory is probed, the root
        // included, and the file is named as always.
        let listed = fixture.listed(&answer.token.encode());
        assert_eq!(listed, [".hr-probe", "docs/.hr-probe", "scratch.txt", "src/.hr-probe"]);
        // The plain token after it probes nothing.
        let plain = token_at(NOW);
        assert_eq!(fixture.listed(&plain), ["scratch.txt"]);
    }

    #[test]
    fn a_token_that_is_not_honoured_gets_everything_and_the_walk_is_recorded() {
        let other = Token::creation("01BX5ZZKBKACTAV9WEVGEMMVRZ".parse().unwrap()).encode();
        let old_epoch =
            Token { worktree: id(), epoch: Epoch(8), stamp: Stamp::from_ctime_ns(LATER) }.encode();
        let future = token_at(NOW + 2);
        let cases: [(&[u8], NotHonoured); 5] = [
            (b"", NotHonoured::Empty),
            (b"1700000000000000000", NotHonoured::Unparsable),
            (&other, NotHonoured::OtherWorktree),
            (&old_epoch, NotHonoured::EpochChanged),
            (&future, NotHonoured::FutureStamp),
        ];
        for (token, reason) in cases {
            let mut fixture = Fixture::new();
            fixture.put("src/a", UpperKind::File, CREATED);
            let (answer, stats) = fixture.answer(token);
            assert_eq!(answer.paths, Paths::Everything, "{reason:?}");
            assert_eq!(
                answer.token,
                Token {
                    worktree: id(),
                    epoch: Epoch(9),
                    stamp: Stamp::from_ctime_ns(NOW).repair()
                }
            );
            assert_eq!(stats.not_honoured, Some(reason));
            assert_eq!(fixture.seen_paths(), ["src/a"]);
        }
    }

    #[test]
    fn the_fallback_switch_probes_every_upper_directory_on_every_query() {
        let mut fixture = Fixture::new();
        fixture.options = RuleOptions { probe_every_query: true };
        assert_eq!(
            fixture.listed(&creation_token()),
            [".hr-probe", "docs/.hr-probe", "src/.hr-probe"]
        );
        fixture.options = RuleOptions::default();
        assert!(fixture.listed(&creation_token()).is_empty());
    }

    #[test]
    fn rule_3_names_opaque_and_redirected_directories_whatever_their_age() {
        let mut fixture = Fixture::new();
        fixture.base = MemBase {
            directories: ["src", "src/old", "src/old/a", "src/old/a/b", "docs", "docs/api"]
                .map(|dir| dir.as_bytes().to_vec())
                .to_vec(),
        };
        fixture.put("src/replaced", UpperKind::Directory, CREATED).opaque = true;
        // Renamed inside its parent: the redirect is the old name.
        fixture.put("src/new", UpperKind::Directory, CREATED).redirect = Some(b"old".to_vec());
        fixture.put("src/old", UpperKind::Whiteout, CREATED);
        // Renamed to another parent: the redirect is absolute.
        fixture.put("src/new/moved", UpperKind::Directory, CREATED).redirect =
            Some(b"/docs".to_vec());
        assert_eq!(
            fixture.listed(&creation_token()),
            [
                "src/new/",
                // The directories of `src/old`, which show below `src/new`.
                "src/new/a/.hr-probe",
                "src/new/a/b/.hr-probe",
                "src/new/moved/",
                // The directories of `docs`.
                "src/new/moved/api/.hr-probe",
                "src/old",
                "src/replaced/",
            ]
        );
    }

    #[test]
    fn a_redirect_resolves_below_its_parents_and_not_below_an_opaque_one() {
        let base = MemBase {
            directories: ["a", "a/b", "a/b/c", "x", "x/y"].map(|d| d.as_bytes().to_vec()).to_vec(),
        };
        let listed = |parent_opaque: bool| {
            let mut fixture = Fixture::new();
            fixture.base = base.clone();
            // `a` was renamed to `n`, then `n/b` to `n/q`.
            let renamed = fixture.put("n", UpperKind::Directory, CREATED);
            renamed.redirect = Some(b"a".to_vec());
            renamed.opaque = parent_opaque;
            fixture.put("n/q", UpperKind::Directory, CREATED).redirect = Some(b"b".to_vec());
            fixture.listed(&creation_token())
        };
        assert_eq!(
            listed(false),
            ["n/", "n/b/.hr-probe", "n/b/c/.hr-probe", "n/q/", "n/q/c/.hr-probe"]
        );
        // Below an opaque directory nothing of the snapshot shows.
        assert_eq!(listed(true), ["n/", "n/q/"]);
    }

    #[test]
    fn rule_4_names_what_was_seen_and_left_the_upper() {
        let mut fixture = Fixture::new();
        fixture.put("src/a", UpperKind::File, CREATED);
        fixture.put("src/b", UpperKind::File, CREATED);
        let first = fixture.answer(&creation_token()).0;
        fixture.upper.entries.remove(b"src/b".as_slice());
        // The file became a directory: as a file it left the upper.
        fixture.put("src/a", UpperKind::Directory, CREATED);
        let listed = fixture.listed(&first.token.encode());
        assert_eq!(listed, ["src/a", "src/b"]);
        // The seen set is never trimmed: the paths are named for good.
        assert_eq!(fixture.listed(&token_at(NOW)), ["src/a", "src/b"]);
        assert_eq!(fixture.seen_paths(), ["src/a", "src/b"]);
    }

    #[test]
    fn verdicts_come_first_and_a_walk_that_needs_them_records_nothing() {
        let mut fixture = Fixture::new();
        fixture.put("src/app.js", UpperKind::File, CREATED);
        fixture.put("src/node_modules", UpperKind::Directory, CREATED);
        fixture.put("src/node_modules/dep.js", UpperKind::File, CREATED);
        fixture.put("docs/node_modules", UpperKind::Directory, CREATED);
        let before = fixture.seen.clone();
        let Outcome::NeedVerdicts(requests) = fixture.ask(&creation_token()).unwrap() else {
            panic!("an answer without verdicts")
        };
        let roots: Vec<&[u8]> = requests.iter().map(|request| request.root.as_slice()).collect();
        assert_eq!(roots, [&b"docs/node_modules"[..], b"src/node_modules"]);
        assert_eq!(fixture.seen, before, "a request for verdicts recorded something");

        // Git ignores the first and not the second.
        fixture.verdicts.record(&requests[0], true);
        fixture.verdicts.record(&requests[1], false);
        let (answer, stats) = fixture.answer(&creation_token());
        let Paths::Listed(list) = &answer.paths else { panic!() };
        let mut listed: Vec<&[u8]> = list.iter().collect();
        listed.sort();
        assert_eq!(
            listed,
            [
                // Rule 6: a prefix and a probe, and nothing from inside.
                &b"docs/node_modules/"[..],
                b"docs/node_modules/.hr-probe",
                b"src/app.js",
                // The root git does not ignore is walked.
                b"src/node_modules/dep.js",
            ]
        );
        assert_eq!(stats.unvouched_roots, 1);
        assert_eq!(fixture.seen_paths(), ["src/app.js", "src/node_modules/dep.js"]);
    }

    #[test]
    fn an_unvouched_root_is_not_walked_and_hides_seen_paths_below_it() {
        let mut fixture = Fixture::new();
        fixture.put("src/node_modules", UpperKind::Directory, CREATED);
        fixture.put("src/node_modules/dep.js", UpperKind::File, CREATED);
        let Outcome::NeedVerdicts(requests) = fixture.ask(&creation_token()).unwrap() else {
            panic!()
        };
        // First walked, so that the file is seen.
        fixture.verdicts.record(&requests[0], false);
        assert_eq!(fixture.listed(&creation_token()), ["src/node_modules/dep.js"]);
        // Then ignored: the root's prefix covers what is below, the
        // seen path included, and the walk stays out.
        fixture.verdicts.record(&requests[0], true);
        let (answer, stats) = fixture.answer(&creation_token());
        let Paths::Listed(list) = &answer.paths else { panic!() };
        assert_eq!(list.as_bytes(), b"src/node_modules/\0src/node_modules/.hr-probe\0");
        assert_eq!(stats.walked, 4, "the root's children were visited");
    }

    #[test]
    fn a_verdict_expires_with_the_ignore_files_above_the_root() {
        let mut fixture = Fixture::new();
        fixture.put("src/node_modules", UpperKind::Directory, CREATED);
        let request = |fixture: &mut Fixture| match fixture.ask(&creation_token()).unwrap() {
            Outcome::NeedVerdicts(mut requests) => requests.remove(0),
            Outcome::Answer(..) => panic!("the verdict was still current"),
        };
        let first = request(&mut fixture);
        fixture.verdicts.record(&first, true);
        assert_eq!(fixture.listed(&creation_token()).len(), 2);

        // An ignore file appears next to the root, in the root's parent
        // chain: the verdict is asked for again.
        fixture.put("src/.gitignore", UpperKind::File, CREATED + 1);
        let second = request(&mut fixture);
        assert_ne!(second.inputs, first.inputs);
        fixture.verdicts.record(&second, true);
        // It changes.
        fixture.put("src/.gitignore", UpperKind::File, CREATED + 2);
        let third = request(&mut fixture);
        assert_ne!(third.inputs, second.inputs);
        fixture.verdicts.record(&third, true);
        // It is deleted: a whiteout is another state than a file.
        fixture.put("src/.gitignore", UpperKind::Whiteout, CREATED + 2);
        let fourth = request(&mut fixture);
        assert_ne!(fourth.inputs, third.inputs);
        fixture.verdicts.record(&fourth, true);
        // The one at the worktree root counts too, and so does what
        // decides ignore results outside the worktree.
        fixture.put(".gitignore", UpperKind::File, CREATED);
        let fifth = request(&mut fixture);
        fixture.verdicts.record(&fifth, true);
        fixture.external = 1;
        let sixth = request(&mut fixture);
        assert_ne!(sixth.inputs, fifth.inputs);
        fixture.verdicts.record(&sixth, true);
        // An ignore file elsewhere does not.
        fixture.put("docs/.gitignore", UpperKind::File, CREATED + 9);
        assert_eq!(fixture.listed(&creation_token()).len(), 5);
    }

    #[test]
    fn a_verdict_under_an_ignore_file_of_this_clock_tick_is_not_reused() {
        let mut fixture = Fixture::new();
        fixture.put("src/node_modules", UpperKind::Directory, CREATED);
        // The ignore file changed in the tick of the cookie: it can
        // change again with the same change time.
        fixture.put("src/.gitignore", UpperKind::File, NOW);
        let Outcome::NeedVerdicts(requests) = fixture.ask(&creation_token()).unwrap() else {
            panic!()
        };
        fixture.verdicts.record(&requests[0], true);
        // The same walk stamp: the verdict holds for this query.
        assert!(matches!(fixture.ask(&creation_token()).unwrap(), Outcome::Answer(..)));
        // A later walk asks again, and once the file is older than the
        // stamp by more than the slack the verdict is kept.
        fixture.state.walk_stamp = Stamp::from_ctime_ns(NOW + STAMP_SLACK_NS);
        let Outcome::NeedVerdicts(again) = fixture.ask(&creation_token()).unwrap() else {
            panic!()
        };
        assert_ne!(again[0].inputs, requests[0].inputs);
        fixture.state.walk_stamp = Stamp::from_ctime_ns(NOW + STAMP_SLACK_NS + 2);
        let Outcome::NeedVerdicts(settled) = fixture.ask(&creation_token()).unwrap() else {
            panic!()
        };
        fixture.verdicts.record(&settled[0], true);
        fixture.state.walk_stamp = Stamp::from_ctime_ns(NOW + 1_000_000_000);
        assert!(matches!(fixture.ask(&creation_token()).unwrap(), Outcome::Answer(..)));
    }

    /// An upper that cannot be read, and a seen set that cannot be
    /// written.
    struct Broken;

    impl UpperView for Broken {
        fn root_ctime_ns(&self) -> Result<u64, TrackError> {
            Ok(CREATED)
        }

        fn walk(&self, visit: &mut dyn FnMut(&UpperEntry<'_>) -> Walk) -> Result<(), TrackError> {
            let entry = |path: &'static [u8]| UpperEntry {
                path,
                kind: UpperKind::File,
                ctime_ns: CREATED,
                opaque: false,
                redirect: None,
            };
            visit(&entry(b"src/a"));
            Err(TrackError::Upper { path: "src".to_owned(), source: std::io::Error::other("gone") })
        }
    }

    impl SeenSet for Broken {
        fn epoch(&self) -> Epoch {
            Epoch(9)
        }

        fn binding(&self) -> EpochBinding {
            binding()
        }

        fn contains(&self, _path: &[u8]) -> bool {
            false
        }

        fn for_each(&self, _visit: &mut dyn FnMut(&[u8])) {}

        fn record_answer(
            &mut self,
            _paths: &PathList,
            _stamp_raw: u64,
            _binding: EpochBinding,
        ) -> Result<(), TrackError> {
            Err(TrackError::Upper {
                path: "seen".to_owned(),
                source: std::io::Error::other("full"),
            })
        }
    }

    #[test]
    fn a_failure_is_an_error_never_an_answer() {
        // The walk fails part way: nothing is recorded.
        let mut fixture = Fixture::new();
        let before = fixture.seen.clone();
        let failed = answer(&mut Inputs {
            token: &creation_token(),
            state: fixture.state,
            binding: binding(),
            upper: &Broken,
            base: &fixture.base,
            seen: &mut fixture.seen,
            unvouched: &fixture.names,
            verdicts: &fixture.verdicts,
            external_inputs: 0,
            options: RuleOptions::default(),
        });
        assert_eq!(failed.unwrap_err().code(), "track.upper");
        assert_eq!(fixture.seen, before);

        // The seen set cannot be written: no answer leaves.
        fixture.put("src/a", UpperKind::File, CREATED);
        let failed = answer(&mut Inputs {
            token: &creation_token(),
            state: fixture.state,
            binding: binding(),
            upper: &fixture.upper,
            base: &fixture.base,
            seen: &mut Broken,
            unvouched: &fixture.names,
            verdicts: &fixture.verdicts,
            external_inputs: 0,
            options: RuleOptions::default(),
        });
        assert!(failed.is_err());

        // An upper whose walk is not depth first is refused.
        fixture.put("ghost/child", UpperKind::File, CREATED);
        assert_eq!(fixture.ask(&creation_token()).unwrap_err().code(), "track.unsupported");
    }

    #[test]
    fn late_work_is_any_entry_changed_since_the_stamp() {
        let mut fixture = Fixture::new();
        let since = Stamp::from_ctime_ns(LATER);
        assert!(!changed_since(&fixture.upper, since).unwrap());
        // Ignored work is still work: unvouched roots are walked.
        fixture.put("src/node_modules", UpperKind::Directory, CREATED);
        fixture.put("src/node_modules/dep.js", UpperKind::File, LATER - STAMP_SLACK_NS);
        assert!(changed_since(&fixture.upper, since).unwrap());
        fixture.put("src/node_modules/dep.js", UpperKind::File, LATER - STAMP_SLACK_NS - 1);
        assert!(!changed_since(&fixture.upper, since).unwrap());
        fixture.upper.root_ctime_ns = LATER;
        assert!(changed_since(&fixture.upper, since).unwrap());
        assert!(changed_since(&Broken, Stamp::from_ctime_ns(NOW)).is_err());
    }

    #[test]
    fn an_upper_holds_work_when_it_has_more_than_creation_wrote() {
        let mut fixture = Fixture::new();
        assert!(!holds_work(&fixture.upper).unwrap());
        assert!(!holds_work(&MemUpper::default()).unwrap());
        let cases: [(&str, UpperKind); 5] = [
            ("src/main.rs", UpperKind::File),
            ("src/empty", UpperKind::Directory),
            ("README.md", UpperKind::File),
            ("gone", UpperKind::Whiteout),
            ("link", UpperKind::Symlink),
        ];
        for (path, kind) in cases {
            let mut with = Fixture::new();
            with.put(path, kind, CREATED);
            assert!(holds_work(&with.upper).unwrap(), "{path}");
        }
        // A top-level directory that hides or moves snapshot content.
        fixture.put("src", UpperKind::Directory, CREATED).opaque = true;
        assert!(holds_work(&fixture.upper).unwrap());
        let mut renamed = Fixture::new();
        renamed.put("lib", UpperKind::Directory, CREATED).redirect = Some(b"src".to_vec());
        assert!(holds_work(&renamed.upper).unwrap());
        assert!(holds_work(&Broken).is_err());
    }

    #[test]
    fn the_answer_is_what_the_union_of_the_rules_says_for_any_small_upper() {
        // Every subset of six entries, each old or new: the answer for a
        // plain token is exactly rules 1, 2 and 5 applied by hand.
        let entries: [(&str, UpperKind); 6] = [
            ("a", UpperKind::Directory),
            ("a/f", UpperKind::File),
            ("a/d", UpperKind::Directory),
            ("a/d/w", UpperKind::Whiteout),
            ("b", UpperKind::Directory),
            ("b/l", UpperKind::Symlink),
        ];
        for mask in 0u32..(1 << 12) {
            let mut fixture = Fixture::new();
            let mut expected = BTreeSet::new();
            for (at, (path, kind)) in entries.iter().enumerate() {
                let (present, new) = (mask & (1 << at) != 0, mask & (1 << (at + 6)) != 0);
                let parent = path.rsplit_once('/').map(|(parent, _)| parent);
                let orphan =
                    parent.is_some_and(|p| !fixture.upper.entries.contains_key(p.as_bytes()));
                if !present || orphan {
                    continue;
                }
                fixture.put(path, *kind, if new { LATER } else { CREATED });
                if *kind != UpperKind::Directory {
                    expected.insert((*path).to_owned());
                } else if new {
                    expected.insert(format!("{path}/"));
                    expected.insert(format!("{path}/.hr-probe"));
                }
            }
            let listed: BTreeSet<String> = fixture.listed(&creation_token()).into_iter().collect();
            assert_eq!(listed, expected, "mask {mask:#x}");
        }
    }
}
