//! Mount helpers with cleanup.
//!
//! A leaked mount poisons every later test on the machine. A test that
//! mounts takes a [`MountTable`] snapshot first and compares at the end,
//! and registers every mount point with a [`MountGuard`], which unmounts
//! in reverse order on drop, also when the test panics.

use std::path::{Path, PathBuf};
use std::process::Command;

/// The mount points of the current mount namespace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountTable {
    points: Vec<PathBuf>,
}

impl MountTable {
    /// Read `/proc/self/mountinfo`. Empty on a system without it.
    #[must_use]
    pub fn snapshot() -> MountTable {
        let text = std::fs::read_to_string("/proc/self/mountinfo").unwrap_or_default();
        MountTable { points: text.lines().filter_map(mount_point).collect() }
    }

    /// Mount points present now that were not in `self`.
    #[must_use]
    pub fn leaked_since(&self) -> Vec<PathBuf> {
        MountTable::snapshot()
            .points
            .into_iter()
            .filter(|point| !self.points.contains(point))
            .collect()
    }

    /// Whether `path` is a mount point in this snapshot.
    #[must_use]
    pub fn contains(&self, path: &Path) -> bool {
        self.points.iter().any(|point| point == path)
    }
}

/// The mount point of one `mountinfo` line: the fifth field, with the
/// kernel's octal escapes decoded.
fn mount_point(line: &str) -> Option<PathBuf> {
    let field = line.split(' ').nth(4)?;
    let mut bytes = Vec::with_capacity(field.len());
    let raw = field.as_bytes();
    let mut at = 0;
    while at < raw.len() {
        let escape = (raw[at] == b'\\')
            .then(|| raw.get(at + 1..at + 4))
            .flatten()
            .and_then(|digits| std::str::from_utf8(digits).ok())
            .and_then(|digits| u8::from_str_radix(digits, 8).ok());
        match escape {
            Some(byte) => {
                bytes.push(byte);
                at += 4;
            }
            None => {
                bytes.push(raw[at]);
                at += 1;
            }
        }
    }
    Some(PathBuf::from(String::from_utf8_lossy(&bytes).into_owned()))
}

/// Unmounts registered mount points on drop, last registered first.
#[derive(Debug, Default)]
pub struct MountGuard {
    points: Vec<PathBuf>,
}

impl MountGuard {
    /// A guard with nothing registered.
    #[must_use]
    pub fn new() -> MountGuard {
        MountGuard::default()
    }

    /// Register a mount point the test is about to mount.
    pub fn register(&mut self, point: &Path) {
        self.points.push(point.to_path_buf());
    }
}

impl Drop for MountGuard {
    fn drop(&mut self) {
        for point in self.points.iter().rev() {
            // A point that was never mounted makes umount fail: fine.
            // A busy one is detached, so that the next test starts clean.
            let plain = Command::new("umount").arg(point).output();
            if !plain.is_ok_and(|output| output.status.success()) {
                let _ = Command::new("umount").arg("-l").arg(point).output();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn mountinfo_lines_parse_with_escapes() {
        let line = "36 35 98:0 /mnt1 /mnt/with\\040space rw,noatime master:1 - ext3 /dev/root rw";
        assert_eq!(mount_point(line), Some(PathBuf::from("/mnt/with space")));
        assert_eq!(mount_point("too short"), None);
    }

    #[test]
    fn nothing_leaks_when_nothing_is_mounted() {
        let before = MountTable::snapshot();
        let mut guard = MountGuard::new();
        guard.register(Path::new("/no/such/hyperrepo/mount"));
        drop(guard);
        assert_eq!(before.leaked_since(), Vec::<PathBuf>::new());
        assert!(!before.contains(Path::new("/no/such/hyperrepo/mount")));
    }
}
