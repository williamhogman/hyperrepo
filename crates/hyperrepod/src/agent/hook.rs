//! The hook answer (`docs/design/02-crates-and-interfaces.md`, section
//! 10.4, "git status through the hook").
//!
//! One query is: find the worktree's cell; hash the external ignore
//! inputs with no lock held; under the worktree's mutex check the epoch
//! binding, touch the cookie, walk the upper and record the answer
//! (`hr_track::rules::answer`); with roots that lack a verdict, release
//! the mutex, ask stock git once about all of them and walk again, three
//! rounds at most.
//!
//! Every failure is an `Err`: the hook exits non-zero and git scans the
//! worktree itself, which is slow and always correct.

use std::path::Path;
use std::time::Instant;

use hr_api::Event;
use hr_api::control::WorktreeRef;
use hr_api::event::op;
use hr_common::durable::checksum64;
use hr_common::frame::HOOK_PROTOCOL_VERSION;
use hr_common::{Counter, ErrorInfo, Stamp, Tier, Token, WorktreeId, WorktreeState};
use hr_core::{EntryKind, Oid};
use hr_store::TreeSnapshot;
use hr_track::answer::Paths;
use hr_track::judge::{EpochEnd, NotHonoured, TrackState};
use hr_track::rules::{self, AnswerStats, Inputs, Outcome, RuleOptions};
use hr_track::seen::{Opened, SeenFile};
use hr_track::unvouched::VerdictRequest;
use hr_track::upper::{BaseDirs, DirUpper};
use hr_track::{SeenSet, TrackError};
use hr_worktree::git::{GitCall, NO_HOOK};
use hr_worktree::lifecycle::{FileStamps, StampSource};
use hr_worktree::{Record, WorktreeError};

use super::{Agent, PROCESS, Peer, Track, elapsed_ns, lock};
use crate::AgentError;

/// Readings of the clock a hook query takes at most before it calls the
/// clock unsteady; each is up to eight bracketed readings.
pub(super) const CLOCK_TRIES: u32 = 3;

/// Walks one query makes at most: the third walk that still meets a
/// root without a verdict fails the query.
const VERDICT_ROUNDS: u32 = 3;

/// The most bytes of root paths one `git check-ignore` is given as
/// arguments. A walk that meets more roots than this asks in several
/// processes.
const IGNORE_ARGUMENT_BYTES: usize = 64 * 1024;

/// The ignore check, after the arguments that turn the hook off: paths
/// are printed as they were given, one per line, with bytes above ASCII
/// left as they are.
const IGNORE_CHECK: [&str; 4] = ["-c", "core.quotePath=false", "check-ignore", "--"];

/// Whether git would print a path that holds this byte in quotes: a
/// control character, a double quote or a backslash.
const fn needs_quoting(byte: u8) -> bool {
    byte < 0x20 || byte == 0x7f || byte == b'"' || byte == b'\\'
}

/// What an answer was, for the event and the counters.
#[derive(Debug, Clone, Copy, Default)]
struct Told {
    stats: AnswerStats,
    /// `empty`, `paths` or `slash`.
    kind: &'static str,
    /// Paths and prefixes in the answer.
    paths: u64,
    /// Bytes of the answer.
    bytes: u64,
    /// The token of the answer is a repair token.
    repair: bool,
    /// `git check-ignore` processes run.
    ignore_checks: u64,
    /// The epoch ended at this query.
    epoch_ended: Option<EpochEnd>,
    /// The answer was the fixed one of a template bake.
    baking: bool,
}

/// The directories of a snapshot, read from the tree store: what a
/// redirected upper directory merges with (rule 3).
struct StoreBase<'a> {
    trees: &'a TreeSnapshot,
    root_tree: Oid,
}

impl StoreBase<'_> {
    fn unreadable(path: &[u8], error: &dyn std::fmt::Display) -> TrackError {
        TrackError::Upper {
            path: format!("{} (in the snapshot)", String::from_utf8_lossy(path)),
            source: std::io::Error::other(error.to_string()),
        }
    }

    fn below(
        &self,
        tree: &Oid,
        relative: &mut Vec<u8>,
        visit: &mut dyn FnMut(&[u8]),
    ) -> Result<(), TrackError> {
        let view = self.trees.get(tree).map_err(|error| Self::unreadable(relative, &error))?;
        for entry in view.iter() {
            let entry = entry.map_err(|error| Self::unreadable(relative, &error))?;
            if entry.kind() != EntryKind::Tree {
                continue;
            }
            let length = relative.len();
            if length != 0 {
                relative.push(b'/');
            }
            relative.extend_from_slice(entry.name());
            visit(relative);
            self.below(entry.oid(), relative, visit)?;
            relative.truncate(length);
        }
        Ok(())
    }
}

impl BaseDirs for StoreBase<'_> {
    fn subdirectories(
        &self,
        base_dir: &[u8],
        visit: &mut dyn FnMut(&[u8]),
    ) -> Result<(), TrackError> {
        let mut tree = self.root_tree;
        for name in base_dir.split(|byte| *byte == b'/').filter(|name| !name.is_empty()) {
            let found = self
                .trees
                .lookup(&tree, name)
                .map_err(|error| Self::unreadable(base_dir, &error))?;
            match found {
                Some(entry) if entry.kind() == EntryKind::Tree => tree = *entry.oid(),
                // Absent, or not a directory: nothing shows through.
                _ => return Ok(()),
            }
        }
        self.below(&tree, &mut Vec::new(), visit)
    }
}

/// The reader of a worktree's upper, with the attributes of its tier.
#[cfg(target_os = "linux")]
fn upper_view(upper: &Path, tier: Tier) -> DirUpper<hr_track::upper::linux::KernelXattrs> {
    use hr_track::upper::linux::{KernelXattrs, XattrNamespace};
    let namespace = match tier {
        Tier::Privileged => XattrNamespace::Trusted,
        Tier::Rootless => XattrNamespace::User,
    };
    DirUpper::new(upper, KernelXattrs::new(namespace))
}

/// The reader of a worktree's upper on a system without overlays.
#[cfg(not(target_os = "linux"))]
fn upper_view(upper: &Path, _tier: Tier) -> DirUpper<hr_track::upper::NoXattrs> {
    DirUpper::new(upper, hr_track::upper::NoXattrs)
}

/// A failure of the ignore check for one worktree.
fn ignore_failed(worktree: &Path, detail: &str) -> AgentError {
    let mut detail = detail.to_owned();
    detail.truncate(detail.floor_char_boundary(400));
    AgentError::Track(TrackError::Ignore { path: worktree.display().to_string(), detail })
}

impl Agent {
    /// Answer one hook query: the bytes git expects on the hook's stdout.
    ///
    /// `worktree` is the hook's `--wt` argument, verbatim; `token` is
    /// git's token, verbatim, possibly empty. Sequence:
    ///
    /// 1. Find the worktree. With no lock held, hash the external ignore
    ///    inputs (`info/exclude`; stock git runs here with no user or
    ///    system configuration, so no `core.excludesFile` applies).
    /// 2. Take the worktree's mutex; check the epoch binding against the
    ///    clock and the attach instance; touch the cookie and read its
    ///    change time (the walk stamp); `hr_track::rules::answer`.
    /// 3. `Outcome::Answer`: the seen-set record was written inside
    ///    `answer`; encode, release the mutex, reply.
    /// 4. `Outcome::NeedVerdicts`: release the mutex; ask stock git about
    ///    every root in one subprocess
    ///    (`git -c core.fsmonitor=false check-ignore`, counted in
    ///    `hook.ignore_checks`); take the mutex, store the verdicts,
    ///    and go to step 2. A third `NeedVerdicts` in one query fails it.
    ///
    /// Any `Err` makes the hook exit non-zero and git scan without it.
    /// The hook itself gives up after `hr_common::frame::HOOK_TIMEOUT`;
    /// an answer that comes later was recorded in the seen set and is
    /// read by nobody, which reports too much and never too little.
    pub fn fsmonitor(
        &self,
        worktree: &[u8],
        hook_version: u8,
        token: &[u8],
        peer: Peer,
    ) -> Result<Vec<u8>, ErrorInfo> {
        let started = Instant::now();
        let counters = &self.deps.counters;
        counters.inc(Counter::HookQueries);
        let id = WorktreeId::from_text(worktree).ok();
        let mut told = Told::default();
        let result = match id {
            Some(id) => self.answer(id, hook_version, token, peer, &mut told),
            None => Err(AgentError::Invalid(format!(
                "{:?} is not a worktree id",
                String::from_utf8_lossy(worktree)
            ))),
        };

        let mut event =
            Event::ok(PROCESS, op::HOOK_ANSWER, self.deps.clock.realtime_ns(), elapsed_ns(started));
        event.worktree = id.map(|id| id.to_string());
        let mut counted = vec![
            (Counter::HookWalkEntries, told.stats.walked),
            (Counter::HookSeenAppended, told.stats.seen_added),
            (Counter::HookIgnoreChecks, told.ignore_checks),
        ];
        if let Some(ended) = told.epoch_ended {
            event.fields.insert("epoch_ended".to_owned(), format!("{ended:?}").into());
        }
        match &result {
            Ok(_) => {
                counters.inc(match told.kind {
                    "slash" => Counter::HookAnswersSlash,
                    "paths" => Counter::HookAnswersPaths,
                    _ => Counter::HookAnswersEmpty,
                });
                counted.push((Counter::HookAnswerBytes, told.bytes));
                counted.push((Counter::HookAnswerPaths, told.paths));
                event.fields.insert("answer".to_owned(), told.kind.into());
                event.fields.insert("repair".to_owned(), told.repair.into());
                if told.baking {
                    event.fields.insert("bake".to_owned(), true.into());
                }
                if let Some(why) = told.stats.not_honoured {
                    event.fields.insert("not_honoured".to_owned(), not_honoured_name(why).into());
                }
            }
            Err(error) => {
                counters.inc(Counter::HookErrors);
                event = event.failed(error);
            }
        }
        for (counter, amount) in counted {
            if amount != 0 {
                counters.add(counter, amount);
                event.counters.insert(counter.name().to_owned(), amount);
            }
        }
        self.deps.events.emit(&event);
        result.map_err(|error| ErrorInfo::of(&error))
    }

    /// Steps 1 to 4 of [`Agent::fsmonitor`].
    fn answer(
        &self,
        id: WorktreeId,
        hook_version: u8,
        token: &[u8],
        peer: Peer,
        told: &mut Told,
    ) -> Result<Vec<u8>, AgentError> {
        if hook_version != HOOK_PROTOCOL_VERSION {
            return Err(AgentError::Invalid(format!(
                "hook protocol version {hook_version} is not supported; this agent speaks \
                 {HOOK_PROTOCOL_VERSION}"
            )));
        }
        let lifecycle = &self.deps.lifecycle;
        let volume = lifecycle.volume();
        let cell = self.cell(id);

        // The record, from the cell when it is filled: a hook query
        // reads no file to find its worktree.
        let cached = lock(&cell).as_ref().map(|track| track.record.clone());
        let record = match cached {
            Some(record) => record,
            None => {
                let record = match lifecycle.find(&WorktreeRef::Id(id)) {
                    Ok(record) => record,
                    Err(error) => {
                        // No cell is kept for an id no record has.
                        self.drop_cell(id);
                        return Err(error.into());
                    }
                };
                if record.state == WorktreeState::Live {
                    let mut guard = lock(&cell);
                    if guard.is_none() {
                        *guard = Some(self.open_track(record.clone())?);
                    }
                }
                record
            }
        };
        if peer.uid != 0 && peer.uid != record.view.uid {
            return Err(AgentError::NotPermitted {
                uid: peer.uid,
                what: "ask about a worktree of another user",
            });
        }
        // Only a live worktree is answered for: one under removal is
        // judged by stock git alone, and a condemned one is not this
        // agent's to vouch for any more.
        let Some(slot) = record.slot.filter(|_| record.state == WorktreeState::Live) else {
            return Err(WorktreeError::WrongState { id, state: record.state }.into());
        };
        if let Some(why) = self.blind_to(record.tier) {
            return Err(AgentError::Track(TrackError::Unsupported {
                path: volume.upper(id).display().to_string(),
                detail: why,
            }));
        }

        // A template bake: the creation token goes back as it came, with
        // no path (`Agent::begin_bake`).
        if lock(&self.baking).contains(&id) {
            let creation = Token::creation(id).encode();
            if token != creation {
                return Err(AgentError::Invalid(format!(
                    "worktree {id} is baking a template and was asked with another token than \
                     its creation token"
                )));
            }
            told.kind = "empty";
            told.baking = true;
            let mut bytes = creation.to_vec();
            bytes.push(0);
            told.bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
            return Ok(bytes);
        }

        // No lock is held for the hash, nor for git below.
        let exclude = volume.common_dir().join("info").join("exclude");
        let external_inputs = checksum64(&std::fs::read(&exclude).unwrap_or_default());
        let upper = upper_view(&volume.upper(id), record.tier);
        let trees = lifecycle.deps().trees.snapshot();
        let base = StoreBase { trees: &trees, root_tree: record.root_tree };
        let cookie = volume.cookie(id);
        let seen_path = volume.seen(id);
        let slot_path = lifecycle.slot_path(slot);

        for _round in 0..VERDICT_ROUNDS {
            let requests = {
                let mut guard = lock(&cell);
                let Some(track) = guard.as_mut() else {
                    // The cell was dropped by an operation on this
                    // worktree since the record was read.
                    return Err(WorktreeError::WrongState { id, state: record.state }.into());
                };
                let binding = match self.check_binding(track) {
                    Ok(binding) => binding,
                    Err(EpochEnd::ClockUnsteady) => {
                        return Err(WorktreeError::Clock(EpochEnd::ClockUnsteady).into());
                    }
                    Err(ended) => {
                        // The epoch ended: a new incarnation that keeps
                        // every path.
                        told.epoch_ended = Some(ended);
                        let now = self.binding_now().map_err(WorktreeError::from)?;
                        let fresh = self.fresh_epoch();
                        let (mut seen, opened) = SeenFile::open(&seen_path, id, now, fresh)?;
                        if opened == Opened::Continued {
                            // The reading that ended the epoch and the
                            // one the file was opened with disagree: the
                            // end stands.
                            seen = track.seen.fork_to(&seen_path, id, fresh, now)?;
                        }
                        track.seen = seen;
                        now
                    }
                };
                let walk_stamp = FileStamps.touch(&cookie).map_err(|source| TrackError::Upper {
                    path: cookie.display().to_string(),
                    source,
                })?;
                let state = TrackState {
                    caller: id,
                    epoch: track.seen.epoch(),
                    creation_epoch: track.record.creation_epoch,
                    creation_stamp: track.record.creation_stamp,
                    walk_stamp: Stamp::from_ctime_ns(walk_stamp),
                };
                let Track { seen, verdicts, .. } = track;
                let outcome = rules::answer(&mut Inputs {
                    token,
                    state,
                    binding,
                    upper: &upper,
                    base: &base,
                    seen,
                    unvouched: &self.unvouched,
                    verdicts,
                    external_inputs,
                    options: RuleOptions::default(),
                })?;
                match outcome {
                    Outcome::Answer(answer, stats) => {
                        told.stats = stats;
                        told.repair = answer.token.stamp.is_repair();
                        (told.kind, told.paths) = match &answer.paths {
                            Paths::Everything => ("slash", 1),
                            Paths::Listed(list) if list.is_empty() => ("empty", 0),
                            Paths::Listed(list) => ("paths", list.len()),
                        };
                        let mut bytes = Vec::new();
                        answer.encode(&mut bytes);
                        told.bytes = u64::try_from(bytes.len()).unwrap_or(u64::MAX);
                        return Ok(bytes);
                    }
                    Outcome::NeedVerdicts(requests) => requests,
                }
            };
            // The mutex is released: stock git runs with no lock held
            // and with the hook off.
            let verdicts = self.ignore_verdicts(&record, &slot_path, &requests, told)?;
            let mut guard = lock(&cell);
            let Some(track) = guard.as_mut() else {
                return Err(WorktreeError::WrongState { id, state: record.state }.into());
            };
            for (request, ignored) in requests.iter().zip(verdicts) {
                track.verdicts.record(request, ignored);
            }
        }
        Err(ignore_failed(&slot_path, "three walks in a row met roots without a verdict"))
    }

    /// Whether the epoch of a worktree still holds, and the binding to
    /// record with the answer. An unsteady reading is taken again.
    fn check_binding(&self, track: &Track) -> Result<hr_track::judge::EpochBinding, EpochEnd> {
        let attach = self.deps.lifecycle.attach_instance();
        let mut checked = track.seen.binding().check(&*self.deps.clock, attach);
        for _ in 1..CLOCK_TRIES {
            if !matches!(checked, Err(EpochEnd::ClockUnsteady)) {
                break;
            }
            checked = track.seen.binding().check(&*self.deps.clock, attach);
        }
        checked
    }

    /// Ask stock git which of these roots it ignores as a whole. One
    /// process for all of them, unless their paths are longer than an
    /// argument list should be.
    ///
    /// The roots are arguments, and the answer is one path per line:
    /// the git runner of the lifecycle gives a process no standard
    /// input, and `git check-ignore -z` needs `--stdin` [measured: git
    /// 2.53.0, "-z only makes sense with --stdin"]. A root git cannot be
    /// asked about that way (a path that is not UTF-8, one that starts
    /// with `:`, which git reads as pathspec magic, or one with a
    /// character git would quote in its answer) gets the verdict "not
    /// ignored": it is then walked like any other directory, which is
    /// slower and reports everything.
    fn ignore_verdicts(
        &self,
        record: &Record,
        worktree: &Path,
        requests: &[VerdictRequest],
        told: &mut Told,
    ) -> Result<Vec<bool>, AgentError> {
        let askable: Vec<&str> = requests
            .iter()
            .filter_map(|request| std::str::from_utf8(&request.root).ok())
            .filter(|root| !root.starts_with(':') && !root.is_empty())
            .filter(|root| !root.bytes().any(needs_quoting))
            .collect();
        let mut ignored: Vec<Vec<u8>> = Vec::new();
        let mut rest = askable.as_slice();
        while !rest.is_empty() {
            let mut bytes = 0;
            let count = rest
                .iter()
                .take_while(|root| {
                    bytes += root.len() + 1;
                    bytes <= IGNORE_ARGUMENT_BYTES
                })
                .count()
                .max(1);
            let (batch, later) = rest.split_at(count);
            rest = later;
            let mut args: Vec<&str> = NO_HOOK.to_vec();
            args.extend_from_slice(&IGNORE_CHECK);
            args.extend_from_slice(batch);
            let call = GitCall {
                cwd: worktree,
                args: &args,
                env: &[],
                run_as: self.deps.lifecycle.git_user(Some(record)),
            };
            told.ignore_checks += 1;
            let output = self
                .deps
                .lifecycle
                .deps()
                .git
                .run(&call)
                .map_err(|error| ignore_failed(worktree, &error.to_string()))?;
            // 0: some are ignored and printed; 1: none is.
            if !matches!(output.code, Some(0 | 1)) || !output.stderr.is_empty() {
                return Err(ignore_failed(worktree, &String::from_utf8_lossy(&output.stderr)));
            }
            ignored.extend(
                output
                    .stdout
                    .split(|byte| *byte == b'\n')
                    .filter(|path| !path.is_empty())
                    .map(<[u8]>::to_vec),
            );
        }
        Ok(requests.iter().map(|request| ignored.contains(&request.root)).collect())
    }
}

/// The name of a reason in the `hook.answer` event.
const fn not_honoured_name(why: NotHonoured) -> &'static str {
    match why {
        NotHonoured::Empty => "empty",
        NotHonoured::Unparsable => "unparsable",
        NotHonoured::OtherWorktree => "other_worktree",
        NotHonoured::EpochChanged => "epoch_changed",
        NotHonoured::FutureStamp => "future_stamp",
    }
}
