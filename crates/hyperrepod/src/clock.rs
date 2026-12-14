//! The system clock.
//!
//! The one implementation of `hr_common::Clock` that reads the machine.
//! It lives here because the boot clock (`CLOCK_BOOTTIME`) needs a system
//! call that the standard library does not have, and `hr-common`, which
//! the hook links, takes no libc.
//!
//! On Linux:
//!
//! - `realtime_ns`: `clock_gettime(CLOCK_REALTIME)`;
//! - `boottime_ns`: `clock_gettime(CLOCK_BOOTTIME)`, which counts suspend;
//! - `boot_id`: `/proc/sys/kernel/random/boot_id`, read once at
//!   construction (it cannot change while the process lives);
//! - `offset`: boot clock, realtime clock, boot clock, all three through
//!   the vDSO, about 100 ns together, minus the deficit of the step
//!   watch (below).
//!
//! Its test, on the VM (`tests/vm.rs`): 10,000 `EpochBinding::check`
//! calls on this clock end no epoch, and the spread of the offset over
//! them is reported, so that `hr_track::judge::CLOCK_STEP_TOLERANCE_NS`
//! rests on a measurement.
//!
//! ## The step watch
//!
//! `hr_track::judge::EpochBinding::check` ends an epoch when the offset
//! of the realtime clock from the boot clock fell by more than the
//! tolerance since the binding was stored. A reading sees a backward
//! step only while it lasts: a step back that is undone before the next
//! reading leaves the offset where it was, and a file changed in between
//! carries a change time older than the stamps issued before the step
//! (`hr-track` pins this in its model,
//! `a_backward_clock_step_undone_before_the_next_answer_is_a_limit_of_the_design`).
//!
//! [`SystemClock::watch_steps`] closes that while the agent runs. A
//! thread blocks on a timer descriptor armed with
//! `TFD_TIMER_CANCEL_ON_SET`; the kernel wakes it at every set of the
//! realtime clock, whatever the size and the direction. After each wake
//! the watch raises a **deficit**, a number of nanoseconds that
//! `offset` subtracts from every reading, so that the reported offset
//! is lower than before the set by more than twice the tolerance:
//!
//! ```text
//! reported = realtime - boottime - deficit
//! deficit += max(0, moved + error + 2 * tolerance + 1)
//!     moved: how far the true offset moved, signed, as the watch read it
//!     error: the uncertainty of the watch's two readings
//! ```
//!
//! Twice, because a check compares two readings and accepts each with
//! an uncertainty of up to half the tolerance: a fall of twice the
//! tolerance shows as more than the tolerance to every check. A
//! backward step larger than that needs no deficit: the true offset
//! fell by itself. Any other set (a forward step, a step back and forth
//! that the watch saw as one or as two wakes, a small step) lowers the
//! reported offset by twice the tolerance and one nanosecond. So every
//! binding stored before a set finds the offset fallen at its next
//! check and ends its epoch, once, and a binding stored after it holds.
//! Nothing but `EpochBinding` compares offsets, and each worktree
//! compares with its own stored binding, so one number serves them all:
//! the `Clock` seam is unchanged.
//!
//! The deficit is kept in `<run>/clock-steps` and read back at start.
//! Without that, a restarted agent would report an offset higher by the
//! old deficit than the one the bindings were stored under, and a real
//! backward step smaller than the deficit that happened while no agent
//! ran would not show as a fall. The file dies with the boot, like the
//! attach instance; a file that cannot be read counts as a deficit
//! larger than any step, which ends every epoch once.
//!
//! What the watch does not see: a step back that is undone while no
//! agent runs. A step that lasts until the agent is back is seen by the
//! reading itself, as before.
//!
//! Cost: a clock that is set often (a host where two time keepers
//! fight, as the rig was until 2026-11-21) ends every epoch at every
//! set, and each worktree's next answer is `/`.

// Off Linux no clock of this type exists (`SystemClock::new` fails), so
// the step watch's parts are used by their tests only.
#![cfg_attr(not(target_os = "linux"), allow(dead_code, unused_imports))]

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use hr_common::clock::{BootId, Clock, ClockOffset};
use hr_track::judge::CLOCK_STEP_TOLERANCE_NS;

use crate::AgentError;

/// The deficit a file that cannot be read stands for: larger than any
/// step, small enough that the reported offset of this century still
/// fits the seen set's 64-bit field.
const UNKNOWN_DEFICIT_NS: u64 = 1 << 59;

/// What the step watch has added up: see the module documentation.
#[derive(Debug, Default)]
struct Steps {
    deficit_ns: AtomicU64,
}

/// How far every set of the clock lowers the reported offset, at
/// least: more than the tolerance by the error two accepted readings
/// can have together (`EpochBinding::now` accepts half the tolerance
/// each).
const FALL_PER_SET_NS: i128 = 2 * CLOCK_STEP_TOLERANCE_NS as i128 + 1;

/// Readings the watch takes of the offset, at most, to find a tight one.
const WATCH_READS: u32 = 16;

/// The deficit after a set of the clock that moved the true offset by
/// `moved_ns`, read with an error of at most `error_ns`: never lower
/// than before, and such that the reported offset fell by
/// [`FALL_PER_SET_NS`] or more.
fn deficit_after_set(deficit_ns: u64, moved_ns: i128, error_ns: u64) -> u64 {
    let raise = (moved_ns + i128::from(error_ns) + FALL_PER_SET_NS).max(0);
    deficit_ns.saturating_add(u64::try_from(raise).unwrap_or(u64::MAX))
}

/// Read a deficit file. An absent file is no deficit; one that does not
/// hold a number is the unknown deficit.
fn read_deficit(path: &Path) -> Result<u64, AgentError> {
    match std::fs::read_to_string(path) {
        Ok(text) => Ok(text.trim_end().parse().unwrap_or(UNKNOWN_DEFICIT_NS)),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(0),
        Err(source) => Err(AgentError::Io { op: "read", path: path.display().to_string(), source }),
    }
}

/// Publish a deficit, by rename. Not synced: the file dies with the
/// boot, and so does every epoch.
fn write_deficit(path: &Path, deficit_ns: u64) -> Result<(), AgentError> {
    use hr_common::durable::{Durability, write_atomic};
    write_atomic(path, format!("{deficit_ns}\n").as_bytes(), Durability::None).map_err(|error| {
        AgentError::Io {
            op: "write",
            path: path.display().to_string(),
            source: std::io::Error::other(error.to_string()),
        }
    })
}

/// The clocks of this machine.
#[derive(Debug, Clone)]
pub struct SystemClock {
    boot_id: BootId,
    steps: Arc<Steps>,
}

/// Where Linux keeps the id of the current boot.
#[cfg(target_os = "linux")]
const BOOT_ID_FILE: &str = "/proc/sys/kernel/random/boot_id";

/// Parse the kernel's boot id: 32 hex digits in the five groups of a
/// UUID, and a newline.
#[cfg_attr(not(target_os = "linux"), allow(dead_code))]
fn parse_boot_id(text: &str) -> Option<BootId> {
    let hex: String = text.trim_end().chars().filter(|c| *c != '-').collect();
    if hex.len() != 32 {
        return None;
    }
    u128::from_str_radix(&hex, 16).ok().map(|id| BootId(id.to_be_bytes()))
}

impl SystemClock {
    /// Read the boot id and check that both clocks can be read. Fails on
    /// a platform without a boot clock or a boot id: the agent runs on
    /// Linux only.
    #[cfg(target_os = "linux")]
    pub fn new() -> Result<SystemClock, AgentError> {
        use crate::sys::{ClockId, clock_ns};
        let io = |op: &'static str, path: &str| {
            let path = path.to_owned();
            move |source| AgentError::Io { op, path, source }
        };
        let text = std::fs::read_to_string(BOOT_ID_FILE).map_err(io("read", BOOT_ID_FILE))?;
        let boot_id = parse_boot_id(&text).ok_or_else(|| AgentError::Io {
            op: "parse",
            path: BOOT_ID_FILE.to_owned(),
            source: std::io::Error::other("not a boot id"),
        })?;
        clock_ns(ClockId::Realtime).map_err(io("read", "CLOCK_REALTIME"))?;
        clock_ns(ClockId::Boottime).map_err(io("read", "CLOCK_BOOTTIME"))?;
        Ok(SystemClock { boot_id, steps: Arc::new(Steps::default()) })
    }

    /// Start the step watch (module documentation): read the deficit
    /// kept in `file`, then follow every set of the realtime clock on a
    /// thread of its own until the process ends. Every clone of this
    /// clock reports the deficit.
    #[cfg(target_os = "linux")]
    pub fn watch_steps(&self, file: &Path) -> Result<(), AgentError> {
        let io = |op: &'static str, path: &str| {
            let path = path.to_owned();
            move |source| AgentError::Io { op, path, source }
        };
        let kept = read_deficit(file)?;
        if kept == UNKNOWN_DEFICIT_NS {
            // Kept as it is read, so that the next start agrees.
            write_deficit(file, kept)?;
        }
        self.steps.deficit_ns.fetch_max(kept, Ordering::SeqCst);
        // Armed before the first reading: a set after it is reported.
        let watch = crate::sys::clock_set_watch().map_err(io("watch", "CLOCK_REALTIME"))?;
        let clock = self.clone();
        let file = file.to_path_buf();
        let mut last = clock.tight_offset();
        std::thread::Builder::new()
            .name("hr-clock".to_owned())
            .spawn(move || {
                // An error ends the watch: the readings themselves still
                // see every step that lasts.
                while let Ok(set) = crate::sys::wait_for_clock_set(&watch) {
                    let now = clock.tight_offset();
                    if !set {
                        continue;
                    }
                    let before = clock.steps.deficit_ns.load(Ordering::SeqCst);
                    let error = now.uncertainty_ns.saturating_add(last.uncertainty_ns);
                    let after = deficit_after_set(before, now.offset_ns - last.offset_ns, error);
                    last = now;
                    // The file first: a crash between the two leaves a
                    // deficit that is too high, which ends epochs.
                    if let Err(error) = write_deficit(&file, after) {
                        eprintln!(
                            "hyperrepod: the clock step watch cannot keep its deficit: {error}"
                        );
                    }
                    clock.steps.deficit_ns.store(after, Ordering::SeqCst);
                }
            })
            .map_err(io("start", "the clock step watch"))?;
        Ok(())
    }

    /// The tightest of a few readings of the true offset: a thread that
    /// is preempted inside a bracket reads the offset wrong by half the
    /// pause.
    #[cfg(target_os = "linux")]
    fn tight_offset(&self) -> ClockOffset {
        let mut best = self.true_offset();
        for _ in 1..WATCH_READS {
            if best.uncertainty_ns <= CLOCK_STEP_TOLERANCE_NS / 16 {
                break;
            }
            let next = self.true_offset();
            if next.uncertainty_ns < best.uncertainty_ns {
                best = next;
            }
        }
        best
    }

    /// One bracketed reading of the realtime clock against the boot
    /// clock, as the machine has it.
    #[cfg(target_os = "linux")]
    fn true_offset(&self) -> ClockOffset {
        let before = self.boottime_ns();
        let realtime = self.realtime_ns();
        let after = self.boottime_ns().max(before);
        let middle = i128::from(before) + i128::from(after - before) / 2;
        ClockOffset {
            offset_ns: i128::from(realtime) - middle,
            uncertainty_ns: (after - before).div_ceil(2),
        }
    }

    /// The agent runs on Linux only: no other platform has a boot clock
    /// that counts suspend and a boot id.
    #[cfg(not(target_os = "linux"))]
    pub fn new() -> Result<SystemClock, AgentError> {
        Err(AgentError::Platform("the system clock needs CLOCK_BOOTTIME and a boot id (Linux)"))
    }
}

#[cfg(target_os = "linux")]
impl Clock for SystemClock {
    fn realtime_ns(&self) -> u64 {
        // `new` read both clocks once; a clock that could be read then
        // does not fail later. Zero would end every epoch, which is the
        // safe direction.
        crate::sys::clock_ns(crate::sys::ClockId::Realtime).unwrap_or(0)
    }

    fn boottime_ns(&self) -> u64 {
        crate::sys::clock_ns(crate::sys::ClockId::Boottime).unwrap_or(0)
    }

    fn boot_id(&self) -> BootId {
        self.boot_id
    }

    /// The true offset minus the deficit of the step watch.
    fn offset(&self) -> ClockOffset {
        let mut reading = self.true_offset();
        reading.offset_ns -= i128::from(self.steps.deficit_ns.load(Ordering::SeqCst));
        reading
    }
}

#[cfg(not(target_os = "linux"))]
impl Clock for SystemClock {
    fn realtime_ns(&self) -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map_or(0, |since| u64::try_from(since.as_nanos()).unwrap_or(u64::MAX))
    }

    fn boottime_ns(&self) -> u64 {
        // No value of this type exists here: `new` does not succeed.
        0
    }

    fn boot_id(&self) -> BootId {
        self.boot_id
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_boot_id_is_32_hex_digits_in_groups() {
        let id = parse_boot_id("6f3d3c1e-9a4b-4c57-8d2e-0123456789ab\n").unwrap();
        assert_eq!(id.0[0], 0x6f);
        assert_eq!(id.0[15], 0xab);
        for bad in [
            "",
            "6f3d3c1e",
            "zz3d3c1e-9a4b-4c57-8d2e-0123456789ab",
            "6f3d3c1e9a4b4c578d2e0123456789abcd",
        ] {
            assert!(parse_boot_id(bad).is_none(), "{bad}");
        }
    }

    #[test]
    fn every_set_of_the_clock_lowers_the_reported_offset_by_more_than_two_tolerances() {
        let tolerance = i128::from(CLOCK_STEP_TOLERANCE_NS);
        // (the deficit before, how far the true offset moved, the error
        // of the two readings that say so)
        let cases: [(u64, i128, u64); 9] = [
            (0, 0, 0),
            (0, 5_000_000, 300),
            (0, -5_000_000, 300),
            (0, -2 * tolerance, 0),
            (0, -2 * tolerance - 1, 0),
            (0, -2 * tolerance - 1, 40),
            (7_000, 40, 12),
            (7_000, -30, 12),
            (1 << 40, 1 << 33, 1_000_000),
        ];
        for (deficit, moved, error) in cases {
            let after = deficit_after_set(deficit, moved, error);
            assert!(after >= deficit, "{deficit} {moved}: the deficit never falls");
            // How far the reported offset moved, at worst: the clock
            // may have moved up to `error` less far down than read.
            let reported = moved + i128::from(error) - (i128::from(after) - i128::from(deficit));
            assert!(
                reported <= -FALL_PER_SET_NS,
                "{deficit} {moved} {error}: the reported offset moved {reported}"
            );
            // Two accepted readings, each wrong by half the tolerance,
            // still show a fall of more than the tolerance.
            assert!(reported + tolerance < -tolerance);
            if moved + i128::from(error) <= -FALL_PER_SET_NS {
                assert_eq!(after, deficit, "{deficit} {moved}: a real fall needs no deficit");
            } else {
                assert_eq!(reported, -FALL_PER_SET_NS, "{deficit} {moved}: no more than needed");
            }
        }
        // A step back and its undoing, seen as two sets: a binding from
        // before both finds a fall, whenever it looks, and so does one
        // stored while the step lasted (every set ends every epoch).
        let during = deficit_after_set(0, -3_000_000, 0);
        let undone = deficit_after_set(during, 3_000_000, 0);
        assert_eq!(during, 0);
        assert_eq!(i128::from(undone), 3_000_000 + FALL_PER_SET_NS);
        assert_eq!(deficit_after_set(u64::MAX - 5, 1 << 40, 0), u64::MAX);
    }

    #[test]
    fn a_deficit_is_kept_in_a_file_and_an_unreadable_one_is_the_largest() {
        let dir = std::env::temp_dir().join(format!("hyperrepod-clock-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clock-steps");
        assert_eq!(read_deficit(&file).unwrap(), 0);
        write_deficit(&file, 50_001).unwrap();
        assert_eq!(std::fs::read_to_string(&file).unwrap(), "50001\n");
        assert_eq!(read_deficit(&file).unwrap(), 50_001);
        std::fs::write(&file, b"\0\0\0").unwrap();
        assert_eq!(read_deficit(&file).unwrap(), UNKNOWN_DEFICIT_NS);
        // The reported offset of this century fits the seen set's field.
        let offset_2100 = 4_102_444_800_i128 * 1_000_000_000;
        assert!(i64::try_from(offset_2100 - i128::from(UNKNOWN_DEFICIT_NS) - (1 << 40)).is_ok());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn the_clocks_of_this_machine_can_be_read() {
        let clock = SystemClock::new().unwrap();
        let first = clock.boottime_ns();
        assert!(clock.realtime_ns() > 1_600_000_000_000_000_000);
        assert!(clock.boottime_ns() >= first);
        assert_eq!(clock.boot_id(), SystemClock::new().unwrap().boot_id());
        // One bracketed reading takes far less than the tolerance.
        let reading = clock.offset();
        assert!(reading.offset_ns > 0);
    }

    /// The step watch on the real clock: needs root, which may set it.
    /// The clock is moved back by 5 ms and forward again at once, so
    /// the machine's time is the same afterwards.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_step_back_that_is_undone_ends_the_epochs_bound_before_it() {
        use std::os::unix::fs::MetadataExt;
        use std::time::{Duration, Instant};

        use hr_track::judge::{EpochBinding, EpochEnd};

        if std::fs::metadata("/proc/self").map(|meta| meta.uid()).ok() != Some(0) {
            println!("SKIPPED: setting the clock needs root");
            return;
        }
        let dir =
            std::env::temp_dir().join(format!("hyperrepod-clock-step-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let file = dir.join("clock-steps");
        let clock = SystemClock::new().unwrap();
        clock.watch_steps(&file).unwrap();
        let attach = 7;
        let before = EpochBinding::now(&clock, attach).unwrap();
        assert_eq!(before.check(&clock, attach), Ok(before));

        const STEP_NS: u64 = 5_000_000;
        crate::sys::set_realtime_ns(clock.realtime_ns() - STEP_NS).unwrap();
        crate::sys::set_realtime_ns(clock.realtime_ns() + STEP_NS).unwrap();
        // The true offset is where it was: a reading alone sees nothing.
        let plain = SystemClock::new().unwrap();
        let unwatched = EpochBinding::now(&plain, attach).unwrap();
        let tolerance = i128::from(CLOCK_STEP_TOLERANCE_NS);
        assert!(
            (unwatched.clock_offset_ns - before.clock_offset_ns).abs() < tolerance,
            "the undone step left the clock {} ns away",
            unwatched.clock_offset_ns - before.clock_offset_ns
        );

        // The watch saw it, a moment later.
        let waited = Instant::now();
        while clock.steps.deficit_ns.load(Ordering::SeqCst) == 0 {
            assert!(waited.elapsed() < Duration::from_secs(5), "the watch saw no set of the clock");
            std::thread::sleep(Duration::from_millis(1));
        }
        assert_eq!(before.check(&clock, attach), Err(EpochEnd::ClockSteppedBack));
        // A binding stored after the step holds.
        let after = EpochBinding::now(&clock, attach).unwrap();
        assert_eq!(after.check(&clock, attach), Ok(after));

        // An agent that starts later reads the deficit and judges both
        // bindings the same way.
        let deficit = clock.steps.deficit_ns.load(Ordering::SeqCst);
        assert_eq!(read_deficit(&file).unwrap(), deficit);
        let restarted = SystemClock::new().unwrap();
        restarted.watch_steps(&file).unwrap();
        assert_eq!(before.check(&restarted, attach), Err(EpochEnd::ClockSteppedBack));
        assert_eq!(after.check(&restarted, attach), Ok(after));
        println!(
            "RESULT clock.step_watch deficit_ns={deficit} seen_after_us={}",
            waited.elapsed().as_micros()
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn the_agent_clock_is_refused_off_linux() {
        use hr_common::error::{Classify, ErrorKind};
        let error = SystemClock::new().unwrap_err();
        assert_eq!((error.kind(), error.code()), (ErrorKind::Unsupported, "agent.platform"));
    }
}
