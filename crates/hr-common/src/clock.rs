//! The clock seam.
//!
//! Change tracking depends on three clocks: the realtime clock, the boot
//! clock and the boot id. Code that reads them takes a [`Clock`], so that a
//! test can step the realtime clock backwards or start a new boot without
//! a machine (architecture, section 7.5, "Token").
//!
//! The offset of the realtime clock from the boot clock is one reading,
//! [`Clock::offset`], not two: read separately, the two clocks give an
//! offset that moves by the gap between the reads, and that jitter looks
//! like a backward step. On the development host 6 % of plain pairs
//! decreased; no bracketed reading fell by more than 100 µs
//! [measured: 20,000 pairs, macOS host, 2026-11-19].
//!
//! Implementations: [`ManualClock`] for tests on any OS; the system clock
//! is `hyperrepod::clock::SystemClock`, because the boot clock needs a
//! system call that the standard library does not have and this crate
//! links no libc.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};

/// The kernel's random id of the current boot
/// (`/proc/sys/kernel/random/boot_id`), as 16 raw bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct BootId(pub [u8; 16]);

/// One reading of the realtime clock against the boot clock.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ClockOffset {
    /// Realtime clock minus boot clock, in nanoseconds. Both clocks run
    /// off one timekeeper and are slewed alike, so this changes only when
    /// the realtime clock is stepped.
    pub offset_ns: i128,
    /// Half the time the reading took: the true offset lies within this
    /// distance of `offset_ns`.
    pub uncertainty_ns: u64,
}

/// Time as change tracking sees it.
pub trait Clock: Send + Sync {
    /// Nanoseconds since the Unix epoch on the realtime clock
    /// (`CLOCK_REALTIME`).
    fn realtime_ns(&self) -> u64;

    /// Nanoseconds since boot, suspend included (`CLOCK_BOOTTIME`). Never
    /// steps backwards within one boot.
    fn boottime_ns(&self) -> u64;

    /// The id of the current boot. A change means every kernel cache and
    /// every mount is gone.
    fn boot_id(&self) -> BootId;

    /// The offset of the realtime clock from the boot clock, read as one
    /// bracket: boot clock, realtime clock, boot clock. The offset is the
    /// realtime reading minus the middle of the bracket; the uncertainty
    /// is half the bracket. Callers compare offsets through
    /// `hr_track::judge::EpochBinding`, never by hand.
    fn offset(&self) -> ClockOffset {
        let before = self.boottime_ns();
        let realtime = self.realtime_ns();
        let after = self.boottime_ns().max(before);
        let middle = i128::from(before) + i128::from(after - before) / 2;
        ClockOffset {
            offset_ns: i128::from(realtime) - middle,
            uncertainty_ns: (after - before).div_ceil(2),
        }
    }
}

/// A clock a test moves by hand. Every method takes `&self`, so one clock
/// is shared by the code under test and the test.
#[derive(Debug)]
pub struct ManualClock {
    realtime: AtomicU64,
    boottime: AtomicU64,
    boot: AtomicU64,
    read_gap: AtomicU64,
    step: AtomicI64,
}

impl ManualClock {
    /// A clock in its first boot, at the given readings.
    #[must_use]
    pub fn new(realtime_ns: u64, boottime_ns: u64) -> ManualClock {
        ManualClock {
            realtime: AtomicU64::new(realtime_ns),
            boottime: AtomicU64::new(boottime_ns),
            boot: AtomicU64::new(1),
            read_gap: AtomicU64::new(0),
            step: AtomicI64::new(0),
        }
    }

    /// Let time pass on both clocks.
    pub fn advance(&self, ns: u64) {
        self.realtime.fetch_add(ns, Ordering::Relaxed);
        self.boottime.fetch_add(ns, Ordering::Relaxed);
    }

    /// Step the realtime clock alone, forwards or backwards: what an
    /// administrator or a time daemon does.
    pub fn step_realtime(&self, delta_ns: i64) {
        self.step.fetch_add(delta_ns, Ordering::Relaxed);
    }

    /// Start a new boot: a new boot id and a boot clock at zero.
    pub fn reboot(&self) {
        self.boot.fetch_add(1, Ordering::Relaxed);
        self.boottime.store(0, Ordering::Relaxed);
    }

    /// Make every clock read take this long: both clocks advance by `ns`
    /// after each read. This is the jitter a real pair of reads has.
    pub fn set_read_gap(&self, ns: u64) {
        self.read_gap.store(ns, Ordering::Relaxed);
    }

    fn after_read(&self) {
        let gap = self.read_gap.load(Ordering::Relaxed);
        if gap != 0 {
            self.advance(gap);
        }
    }
}

impl Clock for ManualClock {
    fn realtime_ns(&self) -> u64 {
        let base = self.realtime.load(Ordering::Relaxed);
        let step = self.step.load(Ordering::Relaxed);
        self.after_read();
        base.saturating_add_signed(step)
    }

    fn boottime_ns(&self) -> u64 {
        let now = self.boottime.load(Ordering::Relaxed);
        self.after_read();
        now
    }

    fn boot_id(&self) -> BootId {
        let mut id = [0u8; 16];
        id[..8].copy_from_slice(&self.boot.load(Ordering::Relaxed).to_le_bytes());
        BootId(id)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_offset_is_one_bracketed_reading() {
        let clock = ManualClock::new(1_000_000_000, 5_000);
        assert_eq!(clock.offset(), ClockOffset { offset_ns: 999_995_000, uncertainty_ns: 0 });
        // Reads that take time move a plain pair, not the bracket's middle.
        clock.set_read_gap(400);
        let reading = clock.offset();
        assert_eq!(reading.uncertainty_ns, 400);
        assert!((reading.offset_ns - 999_995_000).unsigned_abs() <= 400, "{reading:?}");
    }

    #[test]
    fn steps_and_boots_are_visible() {
        let clock = ManualClock::new(10_000, 1_000);
        let first = clock.offset();
        clock.advance(500);
        assert_eq!(clock.offset(), first);
        clock.step_realtime(-300);
        assert_eq!(clock.offset().offset_ns, first.offset_ns - 300);
        let boot = clock.boot_id();
        clock.reboot();
        assert_ne!(clock.boot_id(), boot);
        assert_eq!(clock.boottime_ns(), 0);
    }
}
