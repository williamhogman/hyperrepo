//! Whether a token is honoured.
//!
//! A token is honoured when its worktree id equals the hook's argument,
//! its epoch is current and its stamp is not in the future (architecture,
//! section 7.5, "Who is asking" and "Token"). Anything else is answered
//! with `/` and a repair token: on any doubt the answer is "everything"
//! (R-ENG-NEVER-UNDER-REPORT).

use hr_common::clock::{BootId, Clock};
use hr_common::{Epoch, Stamp, Token, TokenError, WorktreeId};

/// What the agent knows about one worktree's tracking state when a query
/// arrives. Built from the record and the seen set's header.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TrackState {
    /// The worktree named by the hook's `--wt` argument.
    pub caller: WorktreeId,
    /// The current epoch of that worktree's seen set.
    pub epoch: Epoch,
    /// The epoch in which the worktree was created: what a creation
    /// token's epoch stands for.
    pub creation_epoch: Epoch,
    /// The creation stamp in the record: what a creation token's stamp
    /// stands for.
    pub creation_stamp: Stamp,
    /// The stamp of the cookie touched for this query, before the walk.
    pub walk_stamp: Stamp,
}

/// Why a token is not honoured. Each is counted and reported in the
/// `hook.answer` event; all give the same answer, `/`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NotHonoured {
    /// The empty token git sends after a failed hook call.
    Empty,
    /// Not an `hr1:` token, or a malformed one.
    Unparsable,
    /// The token's worktree is not the caller: a fork's copied index, or
    /// `git fsck` passing another worktree's token.
    OtherWorktree,
    /// The token's epoch is not current: a new boot, a new attach of the
    /// volume, a new seen-set incarnation, a backward clock step, or the
    /// never-current epoch.
    EpochChanged,
    /// The token's stamp is later than the cookie touched for this query.
    FutureStamp,
}

/// The verdict on a token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Judgement {
    /// Honoured: answer with what changed since `since`.
    Honoured {
        /// The instant the token vouches up to, repair flag removed.
        since: Stamp,
        /// The token was a repair token: nothing vouches for the
        /// untracked cache git wrote after a `/`, so rule 2 probes every
        /// upper directory.
        repair: bool,
    },
    /// Not honoured: answer `/` with a repair token.
    NotHonoured(NotHonoured),
}

/// Judge the token of a query.
#[must_use]
pub fn judge(token: &[u8], state: &TrackState) -> Judgement {
    let token = match Token::parse(token) {
        Ok(token) => token,
        Err(TokenError::Empty) => return Judgement::NotHonoured(NotHonoured::Empty),
        Err(TokenError::Foreign | TokenError::Malformed) => {
            return Judgement::NotHonoured(NotHonoured::Unparsable);
        }
    };
    if token.worktree != state.caller {
        return Judgement::NotHonoured(NotHonoured::OtherWorktree);
    }
    let (epoch, stamp) = if token.is_creation() {
        (state.creation_epoch, state.creation_stamp)
    } else {
        (token.epoch, token.stamp)
    };
    if epoch != state.epoch || !epoch.is_issuable() {
        return Judgement::NotHonoured(NotHonoured::EpochChanged);
    }
    if stamp.ctime_ns() > state.walk_stamp.ctime_ns() {
        return Judgement::NotHonoured(NotHonoured::FutureStamp);
    }
    Judgement::Honoured { since: Stamp::from_ctime_ns(stamp.ctime_ns()), repair: stamp.is_repair() }
}

/// The largest fall of the clock offset that is not taken for a backward
/// step, in nanoseconds: 50 µs `[M]`.
///
/// The realtime clock and the boot clock run off one timekeeper, so
/// their offset is constant between steps and what moves between two
/// readings is only the time the readings took. A bracketed reading
/// (`Clock::offset`) keeps that below a microsecond on an idle machine;
/// the tolerance is the margin for a loaded one. A reading whose own
/// uncertainty is above half of it is taken again, and an epoch whose
/// clock cannot be read that steadily ends: on doubt, `/`.
pub const CLOCK_STEP_TOLERANCE_NS: u64 = 50_000;

/// How far before a token's stamp a change may lie and still be reported
/// by rules 2 and 5, in nanoseconds: three tolerances.
///
/// A backward step smaller than the tolerance is not detected, so a
/// change made after it can carry a change time earlier than a stamp
/// issued before it. The largest such distance is three tolerances: the
/// stored offset may lag the true one by a tolerance (a forward move
/// that small is not stored), the fall that goes undetected is below a
/// tolerance, and each of the two readings is uncertain by half of one.
/// "Not older than the stamp" therefore means: change time at or after
/// the stamp minus this slack. Creation keeps the same distance between
/// what it wrote and its stamp (`hr_worktree::lifecycle`, create step 6).
pub const STAMP_SLACK_NS: u64 = 3 * CLOCK_STEP_TOLERANCE_NS;

/// Readings [`EpochBinding::now`] takes at most to get a steady one.
const OFFSET_READS: u32 = 8;

/// What an epoch is bound to, stored in the seen set's header and with
/// each answer that moved it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct EpochBinding {
    /// The boot the epoch belongs to.
    pub boot_id: BootId,
    /// The volume attach instance the epoch belongs to
    /// (`hr_common::RunLayout::attach_instance`): changes when the volume
    /// was detached and attached again, also within one boot. Unsynced
    /// appends to the seen set can be lost then, with no torn record to
    /// show it.
    pub attach: u64,
    /// Realtime clock minus boot clock, in nanoseconds, when the binding
    /// was stored.
    pub clock_offset_ns: i128,
}

/// Why an epoch must end.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EpochEnd {
    /// The machine rebooted: every mount and kernel cache is gone, and
    /// writes after the last answer may have been lost with the page
    /// cache.
    NewBoot,
    /// The volume was detached and attached again: the tail of the seen
    /// set may be gone.
    NewAttach,
    /// The realtime clock stepped backwards by more than the tolerance: a
    /// later change can carry an earlier change time than a stamp
    /// already issued.
    ClockSteppedBack,
    /// No reading of the clock offset was steady enough to tell.
    ClockUnsteady,
}

impl EpochBinding {
    /// The binding for now: the boot id, `attach`, and the steadiest of
    /// up to eight bracketed readings of the clock offset. `Err` when
    /// none has an uncertainty of half the tolerance or less.
    pub fn now(clock: &dyn Clock, attach: u64) -> Result<EpochBinding, EpochEnd> {
        let mut best = clock.offset();
        for _ in 1..OFFSET_READS {
            if best.uncertainty_ns <= CLOCK_STEP_TOLERANCE_NS / 4 {
                break;
            }
            let next = clock.offset();
            if next.uncertainty_ns < best.uncertainty_ns {
                best = next;
            }
        }
        if best.uncertainty_ns > CLOCK_STEP_TOLERANCE_NS / 2 {
            return Err(EpochEnd::ClockUnsteady);
        }
        Ok(EpochBinding { boot_id: clock.boot_id(), attach, clock_offset_ns: best.offset_ns })
    }

    /// Whether the epoch bound by `self` is still valid now, and the
    /// binding to keep. A forward step is harmless: stamps issued before
    /// it are in the past.
    ///
    /// The returned binding is `self` unless the offset moved forward by
    /// more than the tolerance. A caller stores a binding only when it
    /// differs from the one it holds, so read jitter never writes the
    /// seen set and never accumulates.
    pub fn check(&self, clock: &dyn Clock, attach: u64) -> Result<EpochBinding, EpochEnd> {
        let now = EpochBinding::now(clock, attach)?;
        if now.boot_id != self.boot_id {
            return Err(EpochEnd::NewBoot);
        }
        if now.attach != self.attach {
            return Err(EpochEnd::NewAttach);
        }
        let tolerance = i128::from(CLOCK_STEP_TOLERANCE_NS);
        if now.clock_offset_ns < self.clock_offset_ns - tolerance {
            return Err(EpochEnd::ClockSteppedBack);
        }
        if now.clock_offset_ns > self.clock_offset_ns + tolerance { Ok(now) } else { Ok(*self) }
    }
}

#[cfg(test)]
mod tests {
    use hr_common::ManualClock;

    use super::*;

    fn id(text: &str) -> WorktreeId {
        text.parse().unwrap()
    }

    fn state() -> TrackState {
        TrackState {
            caller: id("01ARZ3NDEKTSV4RRFFQ69G5FAV"),
            epoch: Epoch(5),
            creation_epoch: Epoch(5),
            creation_stamp: Stamp::from_ctime_ns(100),
            walk_stamp: Stamp::from_ctime_ns(1_000),
        }
    }

    fn token(epoch: u64, stamp: Stamp) -> Vec<u8> {
        Token { worktree: state().caller, epoch: Epoch(epoch), stamp }.encode().to_vec()
    }

    #[test]
    fn a_current_token_is_honoured_from_its_stamp() {
        let verdict = judge(&token(5, Stamp::from_ctime_ns(500)), &state());
        assert_eq!(
            verdict,
            Judgement::Honoured { since: Stamp::from_ctime_ns(500), repair: false }
        );
        let verdict = judge(&token(5, Stamp::from_ctime_ns(500).repair()), &state());
        assert_eq!(verdict, Judgement::Honoured { since: Stamp::from_ctime_ns(500), repair: true });
        // The walk's own stamp is not the future.
        let verdict = judge(&token(5, Stamp::from_ctime_ns(1_000)), &state());
        assert!(matches!(verdict, Judgement::Honoured { .. }));
    }

    #[test]
    fn the_creation_token_stands_for_the_record() {
        let creation = Token::creation(state().caller).encode();
        assert_eq!(
            judge(&creation, &state()),
            Judgement::Honoured { since: Stamp::from_ctime_ns(100), repair: false }
        );
        // After a reboot the creation epoch is no longer current.
        let later = TrackState { epoch: Epoch(6), ..state() };
        assert_eq!(judge(&creation, &later), Judgement::NotHonoured(NotHonoured::EpochChanged));
    }

    #[test]
    fn every_doubt_is_not_honoured() {
        let s = state();
        assert_eq!(judge(b"", &s), Judgement::NotHonoured(NotHonoured::Empty));
        assert_eq!(judge(b"builtin:1:2", &s), Judgement::NotHonoured(NotHonoured::Unparsable));
        assert_eq!(judge(b"hr1:short", &s), Judgement::NotHonoured(NotHonoured::Unparsable));
        let other = Token::creation(id("01BX5ZZKBKACTAV9WEVGEMMVRZ")).encode();
        assert_eq!(judge(&other, &s), Judgement::NotHonoured(NotHonoured::OtherWorktree));
        assert_eq!(
            judge(&token(4, Stamp::from_ctime_ns(500)), &s),
            Judgement::NotHonoured(NotHonoured::EpochChanged)
        );
        let never = Token::never_current(s.caller).encode();
        assert_eq!(judge(&never, &s), Judgement::NotHonoured(NotHonoured::EpochChanged));
        assert_eq!(
            judge(&token(5, Stamp::from_ctime_ns(2_000)), &s),
            Judgement::NotHonoured(NotHonoured::FutureStamp)
        );
        // A state whose own epoch is not issuable honours nothing.
        let unset = TrackState { epoch: Epoch::CREATION, creation_epoch: Epoch::CREATION, ..s };
        assert_eq!(
            judge(&Token::creation(s.caller).encode(), &unset),
            Judgement::NotHonoured(NotHonoured::EpochChanged)
        );
    }

    #[test]
    fn an_epoch_ends_on_a_new_boot_a_new_attach_or_a_backward_step_only() {
        let clock = ManualClock::new(1_000_000_000, 1_000);
        let binding = EpochBinding::now(&clock, 7).unwrap();
        // Time passes on both clocks.
        clock.advance(500);
        assert_eq!(binding.check(&clock, 7), Ok(binding));
        // A forward step is harmless and becomes the new binding.
        clock.step_realtime(10_000_000);
        let stepped = binding.check(&clock, 7).unwrap();
        assert!(stepped.clock_offset_ns > binding.clock_offset_ns);
        // A fall within the tolerance is jitter: the binding is kept as
        // it was, so nothing is written and nothing accumulates.
        clock.step_realtime(-40_000);
        assert_eq!(stepped.check(&clock, 7), Ok(stepped));
        clock.step_realtime(-40_000);
        // Two small falls are one fall beyond the tolerance.
        assert_eq!(stepped.check(&clock, 7), Err(EpochEnd::ClockSteppedBack));
        // So is a detach and attach of the volume, and a reboot.
        assert_eq!(binding.check(&clock, 8), Err(EpochEnd::NewAttach));
        clock.reboot();
        assert_eq!(binding.check(&clock, 7), Err(EpochEnd::NewBoot));
    }

    #[test]
    fn read_jitter_never_ends_an_epoch_and_never_moves_the_binding() {
        // Every clock read takes 400 ns here: a plain pair of reads would
        // move the offset by that much from check to check.
        let clock = ManualClock::new(1_700_000_000_000_000_000, 5_000_000_000);
        clock.set_read_gap(400);
        let binding = EpochBinding::now(&clock, 1).unwrap();
        for round in 0..10_000u32 {
            clock.set_read_gap(u64::from(round % 7) * 150);
            assert_eq!(binding.check(&clock, 1), Ok(binding), "round {round}");
        }
        // A clock that cannot be read steadily ends the epoch: on doubt,
        // everything.
        clock.set_read_gap(CLOCK_STEP_TOLERANCE_NS);
        assert_eq!(binding.check(&clock, 1), Err(EpochEnd::ClockUnsteady));
    }
}
