//! The agent's side of a hook query, over the model's world: the epoch
//! binding, the cookie, `rules::answer`, verdicts, the seen set. It
//! follows `docs/design/02-crates-and-interfaces.md`, section 10.4,
//! "git status through the hook", step by step.
//!
//! A [`Mutation`] breaks one rule on purpose. The model must find a
//! counterexample for each (R-TEST-CHECK-THE-CHECKER).

use std::collections::BTreeMap;

use hr_common::{Epoch, Stamp, Token, WorktreeId};
use hr_track::answer::{Answer, PathList, Paths};
use hr_track::judge::{EpochBinding, STAMP_SLACK_NS, TrackState};
use hr_track::rules::{self, Inputs, Outcome, RuleOptions};
use hr_track::seen::MemSeen;
use hr_track::unvouched::{UnvouchedCache, UnvouchedNames};
use hr_track::upper::MemUpper;
use hr_track::{NotHonoured, PROBE_NAME, SeenSet, UpperKind};

use super::git::Entry;
use super::world::{P, World, within};

/// One rule, broken.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mutation {
    /// Rule 1 is dropped: upper files and whiteouts are not named.
    NoUpperPaths,
    /// No probe paths: rule 2 and the probes of rules 3 and 6.
    NoProbes,
    /// No prefixes: rule 5 and the prefixes of rules 3 and 6.
    NoPrefixes,
    /// A repair token is read as a plain one: rule 2 only for
    /// directories changed since the stamp.
    RepairIsPlain,
    /// No seen set: rule 4 is dropped.
    NoSeenSet,
    /// The worktree is found by the id in the token.
    TrustTokenId,
    /// A new boot, a new attach and a backward clock step keep the
    /// epoch.
    EpochNeverEnds,
    /// A verdict is kept whatever happens to the ignore rules.
    VerdictsNeverExpire,
}

/// Counters of a run.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct Stats {
    /// Hook queries.
    pub(crate) queries: u64,
    /// Answers that were `/`.
    pub(crate) everything: u64,
    /// Answers with no path.
    pub(crate) empty: u64,
    /// Walks that ended in a request for verdicts.
    pub(crate) verdict_rounds: u64,
    /// Queries the hook failed: three walks in a row needed verdicts.
    pub(crate) failed: u64,
    /// Epochs started after the first.
    pub(crate) epochs: u64,
    /// `/` answers by cause: empty token, unparsable, other worktree,
    /// epoch changed, future stamp; the rest named the root.
    pub(crate) not_honoured: [u64; 5],
}

pub(crate) struct Agent {
    pub(crate) id: WorktreeId,
    pub(crate) seen: MemSeen,
    pub(crate) verdicts: UnvouchedCache,
    pub(crate) names: UnvouchedNames,
    pub(crate) creation_epoch: Epoch,
    pub(crate) creation_stamp: Stamp,
    pub(crate) attach: u64,
    pub(crate) options: RuleOptions,
    pub(crate) mutation: Option<Mutation>,
    pub(crate) stats: Stats,
    next_epoch: u64,
    /// `VerdictsNeverExpire`: the first verdict of every root.
    sticky: BTreeMap<P, bool>,
    /// `TrustTokenId`: the worktree this one was forked from, as the
    /// fork left it.
    source: Option<Box<(Agent, MemUpper)>>,
}

pub(crate) fn worktree_id(n: u8) -> WorktreeId {
    WorktreeId::from_bytes([n; 16])
}

pub(crate) fn binding_now(world: &World, attach: u64) -> EpochBinding {
    EpochBinding::now(&world.clock, attach).expect("the manual clock reads steadily")
}

impl Agent {
    /// The agent's state for a worktree just created in `world`. The
    /// creation stamp is the cookie's change time: taken after the upper
    /// was written, and later than it by more than the slack.
    pub(crate) fn create(
        world: &mut World,
        options: RuleOptions,
        mutation: Option<Mutation>,
    ) -> Agent {
        world.clock.advance(world.tick.max(STAMP_SLACK_NS + 1) + world.tick);
        let epoch = Epoch(0x1000);
        Agent {
            id: worktree_id(1),
            seen: MemSeen::new(epoch, binding_now(world, 1)),
            verdicts: UnvouchedCache::new(),
            names: UnvouchedNames::new(&["nm".to_owned()]),
            creation_epoch: epoch,
            creation_stamp: Stamp::from_ctime_ns(world.fs_time()),
            attach: 1,
            options,
            mutation,
            stats: Stats::default(),
            next_epoch: 0x1000,
            sticky: BTreeMap::new(),
            source: None,
        }
    }

    pub(crate) fn creation_token(&self) -> Vec<u8> {
        Token::creation(self.id).encode().to_vec()
    }

    /// Replace the seen set by one that holds the paths `keep` accepts.
    fn rebuild_seen(&mut self, epoch: Epoch, binding: EpochBinding, keep: impl Fn(&[u8]) -> bool) {
        let mut kept = PathList::new();
        self.seen.for_each(&mut |path| {
            if keep(path) {
                kept.push_path(path);
            }
        });
        let mut fresh = MemSeen::new(epoch, binding);
        fresh.record_answer(&kept, 0, binding).expect("a memory set does not fail");
        self.seen = fresh;
    }

    fn new_incarnation(&mut self, world: &World, keep: impl Fn(&[u8]) -> bool) {
        self.next_epoch += 1;
        self.stats.epochs += 1;
        self.rebuild_seen(Epoch(self.next_epoch), binding_now(world, self.attach), keep);
    }

    /// A reboot or a detach of the volume loses what was not synced:
    /// every path of the seen set that `keep` rejects. The epoch ends,
    /// because the boot id or the attach instance changed.
    pub(crate) fn lose_page_cache(&mut self, world: &World, keep: impl Fn(&[u8]) -> bool) {
        if self.mutation == Some(Mutation::EpochNeverEnds) {
            self.rebuild_seen(self.seen.epoch(), self.seen.binding(), keep);
        } else {
            self.new_incarnation(world, keep);
        }
    }

    /// A fork: the upper and the index were copied, and this state
    /// becomes the fork's. Its seen set is a copy under a new epoch.
    pub(crate) fn fork(&mut self, world: &World) {
        if self.mutation == Some(Mutation::TrustTokenId) {
            let source = Agent {
                id: self.id,
                seen: self.seen.clone(),
                verdicts: self.verdicts.clone(),
                names: self.names.clone(),
                creation_epoch: self.creation_epoch,
                creation_stamp: self.creation_stamp,
                attach: self.attach,
                options: self.options,
                mutation: None,
                stats: Stats::default(),
                next_epoch: self.next_epoch,
                sticky: BTreeMap::new(),
                source: None,
            };
            self.source = Some(Box::new((source, world.upper.clone())));
        }
        self.id = worktree_id(self.id.as_bytes()[0] + 1);
        self.new_incarnation(world, |_| true);
        self.creation_epoch = self.seen.epoch();
        self.creation_stamp = Stamp::from_ctime_ns(world.fs_time());
        self.verdicts = UnvouchedCache::new();
        self.sticky.clear();
    }

    /// An agent restart: what lived in memory is gone.
    pub(crate) fn restart(&mut self) {
        self.verdicts = UnvouchedCache::new();
    }

    /// Answer one hook query. `index` is the index on disk, which stock
    /// `git check-ignore` reads. `Err` is a hook that exits non-zero.
    pub(crate) fn query(
        &mut self,
        world: &World,
        token: &[u8],
        index: &BTreeMap<P, Entry>,
    ) -> Result<Vec<u8>, ()> {
        self.stats.queries += 1;
        if let Some(source) = &mut self.source
            && Token::parse(token).is_ok_and(|token| token.worktree == source.0.id)
        {
            // The defect of finding 2: the token names the source, so the
            // source's upper answers.
            let (agent, upper) = &mut **source;
            return agent.answer_from(world, upper, token, index);
        }
        self.answer_from(world, &world.upper, token, index)
    }

    fn answer_from(
        &mut self,
        world: &World,
        upper: &MemUpper,
        token: &[u8],
        index: &BTreeMap<P, Entry>,
    ) -> Result<Vec<u8>, ()> {
        let binding = match self.seen.binding().check(&world.clock, self.attach) {
            Ok(binding) => binding,
            Err(_) if self.mutation == Some(Mutation::EpochNeverEnds) => self.seen.binding(),
            Err(_) => {
                self.new_incarnation(world, |_| true);
                self.seen.binding()
            }
        };
        let token = self.mutate_token(token);
        for _round in 0..3 {
            // The cookie is touched before the walk.
            let walk_stamp = Stamp::from_ctime_ns(world.fs_time());
            let state = TrackState {
                caller: self.id,
                epoch: self.seen.epoch(),
                creation_epoch: self.creation_epoch,
                creation_stamp: self.creation_stamp,
                walk_stamp,
            };
            let base = world.base_dirs();
            let before = self.seen.clone();
            let mut blank = MemSeen::new(before.epoch(), before.binding());
            let no_seen_set = self.mutation == Some(Mutation::NoSeenSet);
            let mut inputs = Inputs {
                token: &token,
                state,
                binding,
                upper,
                base: &base,
                seen: if no_seen_set { &mut blank } else { &mut self.seen },
                unvouched: &self.names,
                verdicts: &self.verdicts,
                external_inputs: 7,
                options: self.options,
            };
            match rules::answer(&mut inputs) {
                Err(_) => break,
                Ok(Outcome::NeedVerdicts(requests)) => {
                    assert_eq!(self.seen, before, "a walk that needs verdicts recorded something");
                    assert!(requests.is_sorted() && !requests.is_empty());
                    self.stats.verdict_rounds += 1;
                    for request in requests {
                        // Stock `git check-ignore <root>`: a rule ignores
                        // it and nothing below it is tracked.
                        let root = request.root.as_slice();
                        let tracked =
                            index.keys().any(|path| path.len() > root.len() && within(path, root));
                        let mut ignored = world.ignored_dir(root) && !tracked;
                        if self.mutation == Some(Mutation::VerdictsNeverExpire) {
                            ignored = *self.sticky.entry(request.root.clone()).or_insert(ignored);
                        }
                        self.verdicts.record(&request, ignored);
                    }
                }
                Ok(Outcome::Answer(answer, stats)) => {
                    assert!(answer.is_well_formed(), "{answer:?}");
                    assert_eq!(answer.token.worktree, self.id);
                    assert_eq!(answer.token.epoch, self.seen.epoch());
                    assert!(stats.not_honoured.is_none() || answer.paths == Paths::Everything);
                    if let Some(reason) = stats.not_honoured {
                        self.stats.not_honoured[match reason {
                            NotHonoured::Empty => 0,
                            NotHonoured::Unparsable => 1,
                            NotHonoured::OtherWorktree => 2,
                            NotHonoured::EpochChanged => 3,
                            NotHonoured::FutureStamp => 4,
                        }] += 1;
                    }
                    let answer = self.mutate_answer(answer, upper);
                    match &answer.paths {
                        Paths::Everything => self.stats.everything += 1,
                        Paths::Listed(list) if list.is_empty() => self.stats.empty += 1,
                        Paths::Listed(_) => {}
                    }
                    let mut bytes = Vec::new();
                    answer.encode(&mut bytes);
                    return Ok(bytes);
                }
            }
        }
        self.stats.failed += 1;
        Err(())
    }

    fn mutate_token(&self, token: &[u8]) -> Vec<u8> {
        let Ok(mut parsed) = Token::parse(token) else { return token.to_vec() };
        if self.mutation == Some(Mutation::RepairIsPlain) {
            parsed.stamp = Stamp::from_ctime_ns(parsed.stamp.ctime_ns());
        }
        parsed.encode().to_vec()
    }

    fn mutate_answer(&self, answer: Answer, upper: &MemUpper) -> Answer {
        let (Some(mutation), Paths::Listed(list)) = (self.mutation, &answer.paths) else {
            return answer;
        };
        let mut kept = PathList::new();
        for path in list.iter() {
            let probe = path == PROBE_NAME
                || path.strip_suffix(PROBE_NAME).is_some_and(|dir| dir.ends_with(b"/"));
            let prefix = path.ends_with(b"/");
            let in_upper =
                upper.entries.get(path).is_some_and(|entry| entry.kind != UpperKind::Directory);
            let dropped = match mutation {
                Mutation::NoProbes => probe,
                Mutation::NoPrefixes => prefix,
                Mutation::NoUpperPaths => in_upper,
                _ => false,
            };
            if dropped {
                continue;
            }
            match path.strip_suffix(b"/") {
                Some(dir) => kept.push_prefix(dir),
                None => kept.push_path(path),
            }
        }
        Answer { token: answer.token, paths: Paths::Listed(kept) }
    }
}
