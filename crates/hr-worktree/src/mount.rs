//! The mount seam.
//!
//! Every mount call of a worktree goes through [`Mounter`], so that the
//! lifecycle is tested on any OS with [`FakeMounter`] and the kernel
//! calls live in one small Linux module.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::Mutex;

use hr_common::error::{Classify, ErrorKind};
use hr_common::{Stamp, Tier};

use crate::copy::{PlainCopy, copy_tree};

/// Why a mount call failed.
#[derive(Debug, thiserror::Error)]
pub enum MountError {
    /// A plain unmount found the mount, or a copy propagated into a pod,
    /// in use (`EBUSY`). Removal refuses on this; it never falls back to
    /// a lazy detach without force.
    #[error("{0} is busy")]
    Busy(PathBuf),
    /// Nothing is mounted there.
    #[error("{0} is not a mount point")]
    NotMounted(PathBuf),
    /// The caller lacks the capability.
    #[error("not permitted to mount at {0}")]
    Permission(PathBuf),
    /// The kernel refused an option: the tier probe was wrong or the
    /// kernel changed.
    #[error("the kernel refused overlay option {0}")]
    Option(String),
    /// Any other failure of a mount system call.
    #[error("{op} {path}: {source}")]
    Os {
        /// The call.
        op: &'static str,
        /// The path.
        path: PathBuf,
        /// The system error.
        source: std::io::Error,
    },
    /// A skeleton stub. Nothing in this crate returns it any more; the
    /// variant stays while other crates of the workspace are being
    /// written against this enum.
    #[error("{0} is not implemented")]
    NotImplemented(&'static str),
}

impl Classify for MountError {
    fn kind(&self) -> ErrorKind {
        match self {
            MountError::Busy(_) => ErrorKind::Refused,
            MountError::NotMounted(_) => ErrorKind::Missing,
            MountError::Permission(_) | MountError::Option(_) => ErrorKind::Unsupported,
            MountError::Os { .. } => ErrorKind::Unavailable,
            MountError::NotImplemented(_) => ErrorKind::NotImplemented,
        }
    }

    fn code(&self) -> &'static str {
        match self {
            MountError::Busy(_) => "mount.busy",
            MountError::NotMounted(_) => "mount.not_mounted",
            MountError::Permission(_) => "mount.permission",
            MountError::Option(_) => "mount.option",
            MountError::Os { .. } => "mount.os",
            MountError::NotImplemented(_) => "mount.not_implemented",
        }
    }
}

/// One worktree overlay.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct OverlaySpec {
    /// The slot path to mount at.
    pub target: PathBuf,
    /// The snapshot directory: `<snap mount>/<view>/<commit>`.
    pub lower: PathBuf,
    /// The upper directory on the volume.
    pub upper: PathBuf,
    /// The work directory beside it, on the same file system.
    pub work: PathBuf,
    /// The tier, which decides the options. Every tier has an overlay:
    /// a node without a tier makes no worktree.
    pub tier: Tier,
}

impl OverlaySpec {
    /// The overlay options, as key and value pairs for `fsconfig(2)`
    /// (architecture, section 6.1). Fixed per tier; never `volatile`,
    /// which removes fsync durability.
    #[must_use]
    pub fn options(&self) -> Vec<(&'static str, String)> {
        let path = |path: &Path| path.display().to_string();
        let mut options = vec![
            ("lowerdir", path(&self.lower)),
            ("upperdir", path(&self.upper)),
            ("workdir", path(&self.work)),
            ("index", "off".to_owned()),
            ("metacopy", "off".to_owned()),
        ];
        match self.tier {
            Tier::Privileged => {
                options.push(("redirect_dir", "on".to_owned()));
                options.push(("xino", "auto".to_owned()));
            }
            // `redirect_dir=on` cannot be combined with `userxattr`, so a
            // rename of a base directory returns EXDEV in this tier.
            Tier::Rootless => {
                options.push(("userxattr", String::new()));
                options.push(("xino", "off".to_owned()));
            }
        }
        options
    }

    /// The same options as the data string of `mount(2)`, for logs and
    /// for `hr doctor`.
    #[must_use]
    pub fn options_string(&self) -> String {
        self.options()
            .into_iter()
            .map(
                |(key, value)| {
                    if value.is_empty() { key.to_owned() } else { format!("{key}={value}") }
                },
            )
            .collect::<Vec<_>>()
            .join(",")
    }
}

/// What is mounted at a path.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MountInfo {
    /// The file system type, `overlay` for a worktree.
    pub fs_type: String,
    /// The `lowerdir` of an overlay.
    pub lower: Option<PathBuf>,
    /// The `upperdir` of an overlay.
    pub upper: Option<PathBuf>,
}

/// The mount calls of a worktree's life.
pub trait Mounter: Send + Sync {
    /// Mount one overlay with the fixed options, `nosuid,nodev`, through
    /// the new mount API (`fsopen`, `fsconfig`, `fsmount`, `move_mount`).
    /// 0.26 to 0.28 ms, and one STATFS to snapfs (architecture, section
    /// 11.1, step 5).
    fn mount_overlay(&self, spec: &OverlaySpec) -> Result<(), MountError>;

    /// Bind the overlay at `target` to `hold`, a private directory of the
    /// agent: the hold mount keeps the superblock alive, so that the
    /// unmount of the slot does not sync (removal, step 3).
    fn hold(&self, target: &Path, hold: &Path) -> Result<(), MountError>;

    /// A plain `umount2` with no flags. Returns [`MountError::Busy`] when
    /// the mount or any copy propagated into a pod is in use; otherwise
    /// unmounts them all (removal, step 4). Never `MNT_EXPIRE`, never
    /// `MNT_DETACH`. A busy mount is tried again for a few milliseconds
    /// before it is called busy (`linux::KernelMounter`).
    fn unmount(&self, target: &Path) -> Result<(), MountError>;

    /// A lazy detach (`MNT_DETACH`). Only for a forced removal of a busy
    /// worktree, which is then condemned.
    fn detach_lazily(&self, target: &Path) -> Result<(), MountError>;

    /// What is mounted exactly at `target`, from the mount table.
    fn mounted(&self, target: &Path) -> Result<Option<MountInfo>, MountError>;

    /// Whether the snapfs session behind a lower directory is alive: one
    /// `statfs` of the lower. An overlay over a dead session is never
    /// mounted over again (architecture, section 5.7).
    fn lower_alive(&self, lower: &Path) -> Result<bool, MountError>;

    /// Remove the overlay origin attribute from the files of an
    /// unmounted upper, so that a copied-up file keeps the upper's own
    /// inode number (INV-INODE-STABLE). Returns the number of files
    /// changed. Called by attach, fork and compaction.
    ///
    /// With `since` (the record's attach stamp), only the entries of
    /// directories whose change time is not older than `since` minus
    /// `hr_track::judge::STAMP_SLACK_NS` are looked at; every directory
    /// is still entered. That is complete: a file gains the attribute
    /// only by a copy-up, and a file that has it arrives in a directory
    /// only by a copy-up or a rename, and both change the directory's
    /// change time. The cost is then one `lstat` per upper directory and
    /// one attribute call per entry of a changed directory, not one per
    /// upper file (B-ATTACH-CONTENT-READS speaks of the files copied up
    /// since the last attach). `None` looks at every file: a fork, a
    /// compaction, or an upper that was never attached.
    fn strip_origin(
        &self,
        upper: &Path,
        tier: Tier,
        since: Option<Stamp>,
    ) -> Result<u64, MountError>;

    /// Whether the overlay mounted at `target` still reaches its lower:
    /// one lookup, through the mount, of a name that was never looked up
    /// before, which the kernel must pass to the lower. An overlay stays
    /// bound to the snapfs session it was mounted over, so after a
    /// session loss it fails here even when a new session is mounted at
    /// the same path, where [`Mounter::lower_alive`] of the same lower
    /// path already succeeds again (architecture, section 5.7). Attach
    /// and `hr doctor` ask this of a slot that is mounted, and the agent
    /// of a worktree whose health is asked for.
    fn overlay_alive(&self, target: &Path) -> Result<bool, MountError>;

    /// Whether an overlay that uses `upper` is alive anywhere: in this
    /// mount namespace or in one that holds a private copy of a mount of
    /// it, which no mount table of this process shows and no plain
    /// unmount here sees. The reaper asks after it unmounted the last
    /// mount it knows of, and deletes nothing when the answer is yes.
    ///
    /// The kernel marks the upper directory of a live overlay as in use
    /// and refuses a second overlay over it that asks for the inode
    /// index. The question is such an overlay, set up and never mounted,
    /// with its work directory in `elsewhere`, which is on another mount
    /// than `upper`: over an upper in use it is refused as busy, over a
    /// free one it is refused for its work directory, before anything is
    /// written. Either way the upper is as it was. `scratch` is a
    /// directory beside the upper for a control: an overlay of its own
    /// that the same question must find in use, or the answer is an
    /// error and nothing is concluded [measured: Linux 7.0, 2026-11-19,
    /// `scripts/vm-exp-inuse.sh`].
    fn upper_in_use(
        &self,
        upper: &Path,
        scratch: &Path,
        elsewhere: &Path,
    ) -> Result<bool, MountError>;

    /// Whether process `pid` sees at `target` what this process sees
    /// there: the same file of the same file system, or nothing where
    /// this process sees nothing, looked up through the root of that
    /// process (`/proc/<pid>/root`). Three `stat` calls.
    ///
    /// Asked of a mount point of this process, it says whether the mount
    /// is in the other process's mount namespace. A mount made in the
    /// mount namespace of a user namespace never reaches the namespace
    /// it was made from: a process outside sees the bare directory under
    /// the mount, or nothing. A process whose root this one may not look
    /// through (one outside its user namespace), and one that is gone,
    /// is not shown to see anything: the answer is no [measured: Linux
    /// 6.12, 2026-11-22: for the root of a one-identity namespace a
    /// process outside it is `EACCES`; one in a mount namespace forked
    /// from this one, also with a nested user namespace, sees the mount;
    /// one that unmounted it in a private copy does not]. A process
    /// with a private copy of the mount table sees what was mounted
    /// when it took the copy and nothing mounted later [measured: Linux
    /// 6.12 in the rootless tier and Linux 7.0 in both tiers,
    /// 2026-11-22, `unshare --mount`: a mount older than the copy is
    /// seen, a worktree made after it is the bare slot directory]. The
    /// agent asks twice before it hands a worktree of
    /// the rootless tier to a caller: about the snapfs mount point
    /// before anything is made, and about the worktree's own slot right
    /// after its overlay is mounted (`Lifecycle::create_for`).
    fn seen_by(&self, target: &Path, pid: u32) -> Result<bool, MountError>;

    /// Write everything of the file system that holds `path` to its
    /// disk (`syncfs`): the sync of `hr detach`, after the last unmount.
    fn sync(&self, path: &Path) -> Result<(), MountError>;

    /// Copy an upper for a fork: every file, symlink, directory and
    /// whiteout, with modes, owners and modification times, and the
    /// overlay attributes that carry meaning in an unmounted upper
    /// (opaque and redirect of directories). The origin attribute is not
    /// copied (INV-INODE-STABLE). `to` must not exist. Returns the
    /// number of entries copied that are not directories.
    fn copy_upper(&self, from: &Path, to: &Path, tier: Tier) -> Result<u64, MountError>;
}

/// Whether an upper entry is a whiteout: a character device 0/0, which
/// is how overlayfs marks a deleted name.
#[must_use]
pub fn is_whiteout(meta: &std::fs::Metadata) -> bool {
    use std::os::unix::fs::{FileTypeExt, MetadataExt};
    meta.file_type().is_char_device() && meta.rdev() == 0
}

/// A mounter that only keeps a table: for lifecycle tests on any OS.
#[derive(Debug, Default)]
pub struct FakeMounter {
    state: Mutex<FakeMounts>,
}

#[derive(Debug, Default)]
struct FakeMounts {
    mounts: BTreeMap<PathBuf, FakeMount>,
    /// Hold mounts: the hold directory and the overlay bound there.
    holds: BTreeMap<PathBuf, FakeMount>,
    busy: Vec<PathBuf>,
    dead_lowers: Vec<PathBuf>,
    /// Uppers an overlay in another mount namespace keeps alive.
    in_use: Vec<PathBuf>,
    /// Processes that do not see the mounts of this table.
    blind: Vec<u32>,
    /// Processes with a private copy of this table: the overlays that
    /// were mounted when each took it, by target and upper.
    copies: BTreeMap<u32, BTreeMap<PathBuf, PathBuf>>,
    /// Calls that fail once, by name.
    failing: Vec<String>,
    calls: Vec<String>,
}

/// One overlay of the fake.
#[derive(Debug, Clone)]
struct FakeMount {
    spec: OverlaySpec,
    /// The session it was mounted over is gone.
    stale: bool,
}

impl FakeMounter {
    /// No mounts.
    #[must_use]
    pub fn new() -> FakeMounter {
        FakeMounter::default()
    }

    /// Make a mount point busy or not: a process "inside" it.
    pub fn set_busy(&self, target: &Path, busy: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.busy.retain(|path| path != target);
            if busy {
                state.busy.push(target.to_path_buf());
            }
        }
    }

    /// Declare the session behind a lower dead: the lower fails, and
    /// every overlay mounted over it stays bound to the dead session.
    pub fn kill_lower(&self, lower: &Path) {
        if let Ok(mut state) = self.state.lock() {
            state.dead_lowers.push(lower.to_path_buf());
            let state = &mut *state;
            for mount in state.mounts.values_mut().chain(state.holds.values_mut()) {
                mount.stale |= mount.spec.lower.starts_with(lower);
            }
        }
    }

    /// A new session is mounted at the path of a dead one: the lower
    /// answers again, and the overlays of the dead session stay stale.
    pub fn revive_lower(&self, lower: &Path) {
        if let Ok(mut state) = self.state.lock() {
            state.dead_lowers.retain(|dead| dead != lower);
        }
    }

    /// An overlay over this upper is alive, or no longer, in a mount
    /// namespace this process does not see: a process made itself a
    /// private copy of the mount table while the worktree was mounted.
    pub fn set_upper_in_use(&self, upper: &Path, in_use: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.in_use.retain(|path| path != upper);
            if in_use {
                state.in_use.push(upper.to_path_buf());
            }
        }
    }

    /// Process `pid` sees the mounts of this table, or does not: it is
    /// in a mount namespace they do not reach.
    pub fn set_blind(&self, pid: u32, blind: bool) {
        if let Ok(mut state) = self.state.lock() {
            state.blind.retain(|known| *known != pid);
            if blind {
                state.blind.push(pid);
            }
        }
    }

    /// Process `pid` takes a private copy of this table now: it sees
    /// the mounts that are here at this moment and none made later.
    pub fn take_private_copy(&self, pid: u32) {
        if let Ok(mut state) = self.state.lock() {
            let copy = state
                .mounts
                .iter()
                .map(|(target, mount)| (target.clone(), mount.spec.upper.clone()))
                .collect();
            state.copies.insert(pid, copy);
        }
    }

    /// Make the next call of this name (`mount`, `hold`, `unmount`,
    /// `detach`, `strip_origin`, `copy_upper`, `sync`, `seen_by`) fail
    /// once with an I/O error: for rollback tests.
    pub fn fail_next(&self, call: &str) {
        if let Ok(mut state) = self.state.lock() {
            state.failing.push(call.to_owned());
        }
    }

    /// A reboot: every mount and every hold is gone, and so is what kept
    /// them busy or dead.
    pub fn reboot(&self) {
        if let Ok(mut state) = self.state.lock() {
            state.mounts.clear();
            state.holds.clear();
            state.busy.clear();
            state.dead_lowers.clear();
            state.in_use.clear();
        }
    }

    /// Every call so far, as `<name> <path>`, in order.
    #[must_use]
    pub fn calls(&self) -> Vec<String> {
        self.state.lock().map(|state| state.calls.clone()).unwrap_or_default()
    }

    fn with<T>(
        &self,
        call: &str,
        path: &Path,
        action: impl FnOnce(&mut FakeMounts) -> Result<T, MountError>,
    ) -> Result<T, MountError> {
        let mut state = self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
        state.calls.push(format!("{call} {}", path.display()));
        if let Some(at) = state.failing.iter().position(|name| name == call) {
            state.failing.remove(at);
            return Err(MountError::Os {
                op: "fake",
                path: path.to_path_buf(),
                source: std::io::Error::other(format!("injected {call} failure")),
            });
        }
        action(&mut state)
    }
}

impl Mounter for FakeMounter {
    fn mount_overlay(&self, spec: &OverlaySpec) -> Result<(), MountError> {
        self.with("mount", &spec.target, |state| {
            if state.mounts.contains_key(&spec.target) {
                return Err(MountError::Busy(spec.target.clone()));
            }
            if state.dead_lowers.iter().any(|dead| spec.lower.starts_with(dead)) {
                return Err(MountError::Os {
                    op: "mount",
                    path: spec.target.clone(),
                    source: std::io::Error::other("the lower's session is gone"),
                });
            }
            state
                .mounts
                .insert(spec.target.clone(), FakeMount { spec: spec.clone(), stale: false });
            Ok(())
        })
    }

    fn hold(&self, target: &Path, hold: &Path) -> Result<(), MountError> {
        self.with("hold", target, |state| {
            let Some(mount) = state.mounts.get(target).cloned() else {
                return Err(MountError::NotMounted(target.to_path_buf()));
            };
            state.holds.insert(hold.to_path_buf(), mount);
            Ok(())
        })
    }

    fn unmount(&self, target: &Path) -> Result<(), MountError> {
        self.with("unmount", target, |state| {
            if state.busy.iter().any(|path| path == target) {
                return Err(MountError::Busy(target.to_path_buf()));
            }
            if state.holds.remove(target).is_some() {
                return Ok(());
            }
            state
                .mounts
                .remove(target)
                .map(|_| ())
                .ok_or_else(|| MountError::NotMounted(target.to_path_buf()))
        })
    }

    fn detach_lazily(&self, target: &Path) -> Result<(), MountError> {
        self.with("detach", target, |state| {
            let mount = state
                .mounts
                .remove(target)
                .ok_or_else(|| MountError::NotMounted(target.to_path_buf()))?;
            // Detached while busy, the overlay lives on until whoever is
            // inside leaves (`set_upper_in_use`).
            if state.busy.iter().any(|path| path == target) {
                state.in_use.push(mount.spec.upper);
            }
            Ok(())
        })
    }

    fn mounted(&self, target: &Path) -> Result<Option<MountInfo>, MountError> {
        self.with("mounted", target, |state| {
            Ok(state.mounts.get(target).or_else(|| state.holds.get(target)).map(|mount| {
                MountInfo {
                    fs_type: "overlay".to_owned(),
                    lower: Some(mount.spec.lower.clone()),
                    upper: Some(mount.spec.upper.clone()),
                }
            }))
        })
    }

    fn lower_alive(&self, lower: &Path) -> Result<bool, MountError> {
        self.with("statfs", lower, |state| {
            Ok(!state.dead_lowers.iter().any(|dead| lower.starts_with(dead)))
        })
    }

    fn strip_origin(
        &self,
        upper: &Path,
        _tier: Tier,
        since: Option<Stamp>,
    ) -> Result<u64, MountError> {
        let call = if since.is_some() { "strip_origin_since" } else { "strip_origin" };
        self.with(call, upper, |_| Ok(0))
    }

    fn overlay_alive(&self, target: &Path) -> Result<bool, MountError> {
        self.with("probe", target, |state| {
            state
                .mounts
                .get(target)
                .or_else(|| state.holds.get(target))
                .map(|mount| !mount.stale)
                .ok_or_else(|| MountError::NotMounted(target.to_path_buf()))
        })
    }

    fn upper_in_use(
        &self,
        upper: &Path,
        _scratch: &Path,
        _elsewhere: &Path,
    ) -> Result<bool, MountError> {
        self.with("probe_upper", upper, |state| {
            let mounted = state
                .mounts
                .values()
                .chain(state.holds.values())
                .any(|mount| mount.spec.upper == upper);
            Ok(mounted || state.in_use.iter().any(|path| path == upper))
        })
    }

    fn seen_by(&self, target: &Path, pid: u32) -> Result<bool, MountError> {
        self.with("seen_by", target, |state| {
            if state.blind.contains(&pid) {
                return Ok(false);
            }
            // The overlay of this table at the target, if any, against
            // the one in the process's own copy of the table.
            let here = state.mounts.get(target).map(|mount| &mount.spec.upper);
            Ok(state.copies.get(&pid).is_none_or(|copy| copy.get(target) == here))
        })
    }

    fn sync(&self, path: &Path) -> Result<(), MountError> {
        self.with("sync", path, |_| Ok(()))
    }

    fn copy_upper(&self, from: &Path, to: &Path, _tier: Tier) -> Result<u64, MountError> {
        self.with("copy_upper", from, |_| Ok(()))?;
        copy_tree(from, to, &PlainCopy).map_err(|source| MountError::Os {
            op: "copy the upper",
            path: from.to_path_buf(),
            source,
        })
    }
}

/// The kernel's mount calls.
#[cfg(target_os = "linux")]
// One of the three places of the workspace that call the kernel
// directly: std has no mount, attribute or `syncfs` call.
#[allow(unsafe_code)]
pub mod linux {
    use std::ffi::{CStr, CString};
    use std::io;
    use std::os::fd::{AsRawFd, FromRawFd, OwnedFd, RawFd};
    use std::os::unix::ffi::OsStrExt;
    use std::os::unix::fs::MetadataExt;
    use std::path::{Path, PathBuf};
    use std::sync::atomic::{AtomicU64, Ordering};

    use hr_common::{Stamp, Tier};
    use hr_track::judge::STAMP_SLACK_NS;

    use super::{MountError, MountInfo, Mounter, OverlaySpec};
    use crate::copy::{CopyHooks, copy_tree};

    // The new mount API, from `include/uapi/linux/mount.h`. The libc
    // crate has the system call numbers and not these values.
    const FSOPEN_CLOEXEC: libc::c_uint = 1;
    const FSCONFIG_SET_FLAG: libc::c_uint = 0;
    const FSCONFIG_SET_STRING: libc::c_uint = 1;
    const FSCONFIG_CMD_CREATE: libc::c_uint = 6;
    const FSMOUNT_CLOEXEC: libc::c_uint = 1;
    const MOUNT_ATTR_NOSUID: libc::c_uint = 2;
    const MOUNT_ATTR_NODEV: libc::c_uint = 4;
    const MOVE_MOUNT_F_EMPTY_PATH: libc::c_uint = 4;

    /// The pauses before a busy mount is tried again, in microseconds.
    ///
    /// A mount can be busy for a moment with nobody inside. A process
    /// with several threads that forks gives the child a copy of every
    /// open descriptor, and close-on-exec closes them only when the
    /// child calls exec: a file one thread opened in a worktree and
    /// closed again, or the descriptor of a mount being made, stays
    /// open in a child another thread forked in between, for as long as
    /// that child needs to reach exec [measured: Linux 7.0, 2026-11-19,
    /// the removal tests of `tests/vm.rs` run on six threads: an unmount
    /// right after a close was refused in five runs of six, with no
    /// process holding anything below the mount a moment later]. A
    /// mount that someone uses is still busy after these 3.7 ms.
    const BUSY_PAUSES_US: [u64; 4] = [200, 500, 1_000, 2_000];

    /// The longest attribute value copied: a redirect is a path.
    const VALUE_MAX: usize = 4096;

    /// Mounts through the new mount API. Needs `CAP_SYS_ADMIN` in the
    /// user namespace that owns the mount namespace: real root in the
    /// privileged tier, namespace root in the rootless tier.
    #[derive(Debug, Clone, Copy, Default)]
    pub struct KernelMounter;

    fn c_path(path: &Path) -> Result<CString, MountError> {
        CString::new(path.as_os_str().as_bytes()).map_err(|_| MountError::Os {
            op: "name",
            path: path.to_path_buf(),
            source: io::Error::new(io::ErrorKind::InvalidInput, "a path with a NUL byte"),
        })
    }

    fn c_text(text: &str) -> Result<CString, MountError> {
        CString::new(text).map_err(|_| MountError::Option(text.to_owned()))
    }

    /// The error of a failed call on `path`.
    fn os_error(op: &'static str, path: &Path) -> MountError {
        let source = io::Error::last_os_error();
        match source.raw_os_error() {
            Some(libc::EBUSY) => MountError::Busy(path.to_path_buf()),
            Some(libc::EPERM | libc::EACCES) => MountError::Permission(path.to_path_buf()),
            _ => MountError::Os { op, path: path.to_path_buf(), source },
        }
    }

    /// Take ownership of a descriptor a system call returned.
    fn owned(fd: libc::c_long, op: &'static str, path: &Path) -> Result<OwnedFd, MountError> {
        let fd =
            RawFd::try_from(fd).ok().filter(|fd| *fd >= 0).ok_or_else(|| os_error(op, path))?;
        // SAFETY: the kernel just returned `fd` as a new descriptor, and
        // nothing else owns it.
        Ok(unsafe { OwnedFd::from_raw_fd(fd) })
    }

    /// One `fsconfig(2)` call.
    fn fsconfig(
        fs: &OwnedFd,
        command: libc::c_uint,
        key: Option<&CStr>,
        value: Option<&CStr>,
    ) -> libc::c_long {
        let null = std::ptr::null::<libc::c_char>();
        // SAFETY: `fs` is an open file system context; `key` and `value`
        // are NUL-terminated strings that live across the call, or null
        // where the command takes none; the last argument is unused by
        // the three commands sent here.
        unsafe {
            libc::syscall(
                libc::SYS_fsconfig,
                fs.as_raw_fd(),
                command,
                key.map_or(null, CStr::as_ptr),
                value.map_or(null, CStr::as_ptr),
                0,
            )
        }
    }

    /// An overlay file system context with its options set and its
    /// superblock set up, not yet mounted anywhere. `path` is what an
    /// error names. A refused option is [`MountError::Option`] with its
    /// text, a refused set of options with an empty one.
    fn configured(path: &Path, options: &[(&str, String)]) -> Result<OwnedFd, MountError> {
        let kind = c_text("overlay")?;
        // SAFETY: `kind` is a NUL-terminated string that lives across
        // the call.
        let fs = owned(
            unsafe { libc::syscall(libc::SYS_fsopen, kind.as_ptr(), FSOPEN_CLOEXEC) },
            "fsopen",
            path,
        )?;
        for (key, value) in options {
            let (name, text) = (c_text(key)?, c_text(value)?);
            let status = if value.is_empty() {
                fsconfig(&fs, FSCONFIG_SET_FLAG, Some(&name), None)
            } else {
                fsconfig(&fs, FSCONFIG_SET_STRING, Some(&name), Some(&text))
            };
            if status != 0 {
                return Err(match io::Error::last_os_error().raw_os_error() {
                    Some(libc::EINVAL) => MountError::Option(format!("{key}={value}")),
                    _ => os_error("fsconfig", path),
                });
            }
        }
        if fsconfig(&fs, FSCONFIG_CMD_CREATE, None, None) != 0 {
            return Err(match io::Error::last_os_error().raw_os_error() {
                Some(libc::EINVAL) => MountError::Option(String::new()),
                _ => os_error("set up the overlay for", path),
            });
        }
        Ok(fs)
    }

    /// Whether `path` is the root of a mount: its device differs from
    /// its parent's. An overlay has a device of its own.
    fn is_mount_point(path: &Path) -> bool {
        let device = |path: &Path| std::fs::symlink_metadata(path).map(|meta| meta.dev());
        match (device(path), path.parent().map(device)) {
            (Ok(own), Some(Ok(parent))) => own != parent,
            _ => false,
        }
    }

    /// Undo the octal escapes of a `mountinfo` field.
    fn unescape(field: &str) -> PathBuf {
        let raw = field.as_bytes();
        let mut bytes = Vec::with_capacity(raw.len());
        let mut at = 0;
        while at < raw.len() {
            let escape = (raw[at] == b'\\')
                .then(|| raw.get(at + 1..at + 4))
                .flatten()
                .and_then(|digits| std::str::from_utf8(digits).ok())
                .and_then(|digits| u8::from_str_radix(digits, 8).ok());
            if let Some(byte) = escape {
                bytes.push(byte);
                at += 4;
            } else {
                bytes.push(raw[at]);
                at += 1;
            }
        }
        PathBuf::from(std::ffi::OsStr::from_bytes(&bytes))
    }

    /// What one line of `mountinfo` says is mounted at `target`.
    fn mount_of(line: &str, target: &Path) -> Option<MountInfo> {
        let (before, after) = line.split_once(" - ")?;
        if unescape(before.split(' ').nth(4)?) != target {
            return None;
        }
        let mut fields = after.split(' ');
        let fs_type = fields.next()?.to_owned();
        let options = fields.nth(1).unwrap_or_default();
        let option = |name: &str| {
            options.split(',').find_map(|option| option.strip_prefix(name)).map(unescape)
        };
        Some(MountInfo { fs_type, lower: option("lowerdir="), upper: option("upperdir=") })
    }

    /// The name of an overlay attribute in the tier's namespace.
    fn attribute(tier: Tier, name: &str) -> Result<CString, MountError> {
        let namespace = match tier {
            Tier::Privileged => "trusted",
            Tier::Rootless => "user",
        };
        c_text(&format!("{namespace}.overlay.{name}"))
    }

    /// Remove one attribute of `path`, not following a symlink. Whether
    /// it was there.
    fn remove_attribute(path: &Path, name: &CStr) -> Result<bool, MountError> {
        let c = c_path(path)?;
        // SAFETY: both arguments are NUL-terminated strings that live
        // across the call.
        if unsafe { libc::lremovexattr(c.as_ptr(), name.as_ptr()) } == 0 {
            return Ok(true);
        }
        match io::Error::last_os_error().raw_os_error() {
            // Absent, or a kind of file that cannot carry one.
            Some(libc::ENODATA | libc::ENOTSUP | libc::EPERM) => Ok(false),
            _ => Err(os_error("remove an attribute of", path)),
        }
    }

    /// Strip the origin attribute below `dir`. Every directory is
    /// entered; the entries of a directory are looked at when `bound` is
    /// `None` or the directory's change time is at or after it.
    fn strip_below(dir: &Path, name: &CStr, bound: Option<u64>) -> Result<u64, MountError> {
        let os = |source| MountError::Os { op: "read", path: dir.to_path_buf(), source };
        let look = match bound {
            None => true,
            Some(bound) => {
                let meta = std::fs::symlink_metadata(dir).map_err(os)?;
                let ctime = u64::try_from(meta.ctime()).unwrap_or(0) * 1_000_000_000
                    + u64::try_from(meta.ctime_nsec()).unwrap_or(0);
                ctime >= bound
            }
        };
        let mut stripped = 0;
        for entry in std::fs::read_dir(dir).map_err(os)? {
            let entry = entry.map_err(os)?;
            if entry.file_type().map_err(os)?.is_dir() {
                stripped += strip_below(&entry.path(), name, bound)?;
            } else if look && remove_attribute(&entry.path(), name)? {
                stripped += 1;
            }
        }
        Ok(stripped)
    }

    /// The copy of an overlay upper: whiteouts and other special files
    /// by `mknod`, and the directory attributes opaque and redirect.
    struct UpperCopy {
        carried: [CString; 2],
    }

    impl CopyHooks for UpperCopy {
        fn special(&self, _from: &Path, to: &Path, meta: &std::fs::Metadata) -> io::Result<()> {
            let c = CString::new(to.as_os_str().as_bytes())?;
            // SAFETY: `c` is a NUL-terminated path that lives across the
            // call; mode and device are plain values.
            match unsafe { libc::mknod(c.as_ptr(), meta.mode(), meta.rdev()) } {
                0 => Ok(()),
                _ => Err(io::Error::last_os_error()),
            }
        }

        fn directory(&self, from: &Path, to: &Path) -> io::Result<()> {
            let (source, dest) = (
                CString::new(from.as_os_str().as_bytes())?,
                CString::new(to.as_os_str().as_bytes())?,
            );
            let mut value = [0u8; VALUE_MAX];
            for name in &self.carried {
                // SAFETY: the strings are NUL-terminated and live across
                // the call; `value` is writable for the length passed.
                let length = unsafe {
                    libc::lgetxattr(
                        source.as_ptr(),
                        name.as_ptr(),
                        value.as_mut_ptr().cast(),
                        value.len(),
                    )
                };
                let Ok(length) = usize::try_from(length) else {
                    match io::Error::last_os_error() {
                        error if error.raw_os_error() == Some(libc::ENODATA) => continue,
                        error => return Err(error),
                    }
                };
                // SAFETY: as above; `value` holds `length` bytes the
                // kernel just wrote.
                let status = unsafe {
                    libc::lsetxattr(dest.as_ptr(), name.as_ptr(), value.as_ptr().cast(), length, 0)
                };
                if status != 0 {
                    return Err(io::Error::last_os_error());
                }
            }
            Ok(())
        }
    }

    /// Counts liveness probes, so that no probe name is used twice.
    static PROBES: AtomicU64 = AtomicU64::new(0);

    impl Mounter for KernelMounter {
        fn mount_overlay(&self, spec: &OverlaySpec) -> Result<(), MountError> {
            // In `lowerdir` a colon separates layers and a backslash
            // escapes; a snapshot path has neither.
            let lower = spec.lower.as_os_str().as_bytes();
            if lower.contains(&b':') || lower.contains(&b'\\') {
                return Err(MountError::Option(format!("lowerdir={}", spec.lower.display())));
            }
            if is_mount_point(&spec.target) {
                return Err(MountError::Busy(spec.target.clone()));
            }
            let mut options = vec![("source", "overlay".to_owned())];
            options.extend(spec.options());
            let fs = configured(&spec.target, &options).map_err(|error| match error {
                // The kernel checks the options together when it sets
                // the superblock up.
                MountError::Option(option) if option.is_empty() => {
                    MountError::Option(spec.options_string())
                }
                other => other,
            })?;
            // SAFETY: `fs` is a created file system context; the other
            // arguments are plain flags.
            let mount = owned(
                unsafe {
                    libc::syscall(
                        libc::SYS_fsmount,
                        fs.as_raw_fd(),
                        FSMOUNT_CLOEXEC,
                        MOUNT_ATTR_NOSUID | MOUNT_ATTR_NODEV,
                    )
                },
                "fsmount",
                &spec.target,
            )?;
            let (empty, target) = (c_text("")?, c_path(&spec.target)?);
            // SAFETY: `mount` is a detached mount; both paths are
            // NUL-terminated strings that live across the call.
            let status = unsafe {
                libc::syscall(
                    libc::SYS_move_mount,
                    mount.as_raw_fd(),
                    empty.as_ptr(),
                    libc::AT_FDCWD,
                    target.as_ptr(),
                    MOVE_MOUNT_F_EMPTY_PATH,
                )
            };
            if status != 0 {
                return Err(os_error("move the overlay to", &spec.target));
            }
            Ok(())
        }

        fn hold(&self, target: &Path, hold: &Path) -> Result<(), MountError> {
            // A bind of a plain directory would hold nothing.
            if !is_mount_point(target) {
                return Err(MountError::NotMounted(target.to_path_buf()));
            }
            let (source, dest) = (c_path(target)?, c_path(hold)?);
            // By `mount(2)` and not by `open_tree` and `move_mount`: a
            // descriptor of the clone would be inherited by every child
            // another thread forks in between, and would keep the hold
            // busy until that child calls exec (see `unmount`).
            // SAFETY: both paths are NUL-terminated strings that live
            // across the call; a bind takes no type and no data.
            let status = unsafe {
                libc::mount(
                    source.as_ptr(),
                    dest.as_ptr(),
                    std::ptr::null(),
                    libc::MS_BIND,
                    std::ptr::null(),
                )
            };
            if status != 0 {
                return Err(os_error("bind the hold at", hold));
            }
            Ok(())
        }

        fn unmount(&self, target: &Path) -> Result<(), MountError> {
            let c = c_path(target)?;
            let mut pauses = BUSY_PAUSES_US.iter();
            loop {
                // SAFETY: `c` is a NUL-terminated path that lives across
                // the call. No flag: the kernel refuses a mount in use.
                if unsafe { libc::umount2(c.as_ptr(), 0) } == 0 {
                    return Ok(());
                }
                match (io::Error::last_os_error().raw_os_error(), pauses.next()) {
                    (Some(libc::EINVAL | libc::ENOENT), _) => {
                        return Err(MountError::NotMounted(target.to_path_buf()));
                    }
                    // In use, maybe only for a moment: try again.
                    (Some(libc::EBUSY), Some(pause)) => {
                        std::thread::sleep(std::time::Duration::from_micros(*pause));
                    }
                    _ => return Err(os_error("unmount", target)),
                }
            }
        }

        fn detach_lazily(&self, target: &Path) -> Result<(), MountError> {
            let c = c_path(target)?;
            // SAFETY: `c` is a NUL-terminated path that lives across the
            // call.
            if unsafe { libc::umount2(c.as_ptr(), libc::MNT_DETACH) } == 0 {
                return Ok(());
            }
            match io::Error::last_os_error().raw_os_error() {
                Some(libc::EINVAL | libc::ENOENT) => {
                    Err(MountError::NotMounted(target.to_path_buf()))
                }
                _ => Err(os_error("detach", target)),
            }
        }

        fn mounted(&self, target: &Path) -> Result<Option<MountInfo>, MountError> {
            let table = Path::new("/proc/self/mountinfo");
            let text = std::fs::read_to_string(table).map_err(|source| MountError::Os {
                op: "read",
                path: table.to_path_buf(),
                source,
            })?;
            // The last line for a path is the mount on top.
            Ok(text.lines().rev().find_map(|line| mount_of(line, target)))
        }

        fn lower_alive(&self, lower: &Path) -> Result<bool, MountError> {
            let c = c_path(lower)?;
            let mut buffer = std::mem::MaybeUninit::<libc::statfs>::uninit();
            // SAFETY: `c` is a NUL-terminated path that lives across the
            // call, and `buffer` is writable for one `statfs`.
            Ok(unsafe { libc::statfs(c.as_ptr(), buffer.as_mut_ptr()) } == 0)
        }

        fn strip_origin(
            &self,
            upper: &Path,
            tier: Tier,
            since: Option<Stamp>,
        ) -> Result<u64, MountError> {
            let bound = since.map(|stamp| stamp.ctime_ns().saturating_sub(STAMP_SLACK_NS));
            strip_below(upper, &attribute(tier, "origin")?, bound)
        }

        fn overlay_alive(&self, target: &Path) -> Result<bool, MountError> {
            if !is_mount_point(target) {
                return Err(MountError::NotMounted(target.to_path_buf()));
            }
            // A name nobody looked up before: the kernel has no cached
            // answer, so the overlay must ask its lower. A lower whose
            // session is gone fails the lookup; a live one says the name
            // does not exist.
            let name = format!(
                ".hr-alive-{:x}-{:x}",
                std::process::id(),
                PROBES.fetch_add(1, Ordering::Relaxed)
            );
            match std::fs::symlink_metadata(target.join(name)) {
                Ok(_) => Ok(true),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(true),
                Err(_) => Ok(false),
            }
        }

        fn upper_in_use(
            &self,
            upper: &Path,
            scratch: &Path,
            elsewhere: &Path,
        ) -> Result<bool, MountError> {
            // An upper that is gone is used by nothing that could lose
            // work.
            if !upper.is_dir() {
                return Ok(false);
            }
            let [lower, control_upper, control_work] =
                ["lower", "upper", "work"].map(|name| scratch.join(name));
            for dir in [&lower, &control_upper, &control_work, &elsewhere.to_path_buf()] {
                std::fs::create_dir_all(dir).map_err(|source| MountError::Os {
                    op: "create",
                    path: dir.clone(),
                    source,
                })?;
            }
            let text = |path: &Path| path.display().to_string();
            // The question: refused as busy when `over` is in use, and
            // for its work directory when it is not.
            let ask = |over: &Path| {
                let options = [
                    ("source", "overlay".to_owned()),
                    ("lowerdir", text(&lower)),
                    ("upperdir", text(over)),
                    ("workdir", text(elsewhere)),
                    ("index", "on".to_owned()),
                ];
                match configured(over, &options) {
                    Err(MountError::Busy(_)) => Ok(true),
                    Err(MountError::Option(option)) if option.is_empty() => Ok(false),
                    Err(error) => Err(error),
                    Ok(_) => Err(MountError::Option(format!(
                        "workdir={}: on the mount of {}, where the question needs another",
                        elsewhere.display(),
                        over.display()
                    ))),
                }
            };
            // The control: an overlay that is alive for as long as this
            // context is, never mounted, over a scratch upper.
            let control = configured(
                &control_upper,
                &[
                    ("source", "overlay".to_owned()),
                    ("lowerdir", text(&lower)),
                    ("upperdir", text(&control_upper)),
                    ("workdir", text(&control_work)),
                ],
            )?;
            if !ask(&control_upper)? {
                return Err(MountError::Option(
                    "index=on: this kernel does not refuse a second overlay over an upper in use"
                        .to_owned(),
                ));
            }
            let answer = ask(upper);
            drop(control);
            answer
        }

        fn seen_by(&self, target: &Path, pid: u32) -> Result<bool, MountError> {
            let hidden = |error: &io::Error| {
                matches!(error.kind(), io::ErrorKind::NotFound | io::ErrorKind::PermissionDenied)
            };
            // The file at a path, or nothing there.
            let identity = |path: &Path| match std::fs::metadata(path) {
                Ok(meta) => Ok(Some((meta.dev(), meta.ino()))),
                Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
                Err(error) => Err(error),
            };
            let os = |path: &Path| {
                let path = path.to_path_buf();
                move |source| MountError::Os { op: "stat", path, source }
            };
            // The root of the other process: the kernel walks a path
            // below it in that process's mount namespace. A process this
            // one may not look into, or one that is gone, is not shown
            // to see anything.
            let root = PathBuf::from(format!("/proc/{pid}/root"));
            match std::fs::metadata(&root) {
                Ok(_) => {}
                Err(error) if hidden(&error) => return Ok(false),
                Err(source) => return Err(os(&root)(source)),
            }
            let own = identity(target).map_err(os(target))?;
            let theirs = root.join(target.strip_prefix("/").unwrap_or(target));
            match identity(&theirs) {
                Ok(seen) => Ok(seen == own),
                Err(error) if hidden(&error) => Ok(false),
                Err(source) => Err(os(&theirs)(source)),
            }
        }

        fn sync(&self, path: &Path) -> Result<(), MountError> {
            let os = |source| MountError::Os { op: "sync", path: path.to_path_buf(), source };
            let file = std::fs::File::open(path).map_err(os)?;
            // SAFETY: `file` is an open descriptor for the length of the
            // call.
            match unsafe { libc::syncfs(file.as_raw_fd()) } {
                0 => Ok(()),
                _ => Err(os(io::Error::last_os_error())),
            }
        }

        fn copy_upper(&self, from: &Path, to: &Path, tier: Tier) -> Result<u64, MountError> {
            let hooks =
                UpperCopy { carried: [attribute(tier, "opaque")?, attribute(tier, "redirect")?] };
            copy_tree(from, to, &hooks).map_err(|source| MountError::Os {
                op: "copy the upper",
                path: from.to_path_buf(),
                source,
            })
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn mountinfo_lines_name_the_overlay_and_its_layers() {
            let line = "812 30 0:77 / /tmp/hr\\040wt/s007 rw,nosuid,nodev,relatime shared:401 - \
                        overlay overlay rw,lowerdir=/run/snap/v1-0-0/ee,upperdir=/vol/wt/X/upper,\
                        workdir=/vol/wt/X/work,redirect_dir=on,uuid=on,xino=on";
            let info = mount_of(line, Path::new("/tmp/hr wt/s007")).unwrap();
            assert_eq!(info.fs_type, "overlay");
            assert_eq!(info.lower.as_deref(), Some(Path::new("/run/snap/v1-0-0/ee")));
            assert_eq!(info.upper.as_deref(), Some(Path::new("/vol/wt/X/upper")));
            assert_eq!(mount_of(line, Path::new("/tmp/hr")), None);
            let plain = "30 1 8:1 / / rw,relatime shared:1 - ext4 /dev/root rw";
            let root = mount_of(plain, Path::new("/")).unwrap();
            assert_eq!((root.fs_type.as_str(), root.lower, root.upper), ("ext4", None, None));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn spec(tier: Tier) -> OverlaySpec {
        OverlaySpec {
            target: "/hr/wt/s007".into(),
            lower: "/run/hyperrepo/snap/v1-1000-1000/ee".into(),
            upper: "/vol/.hyperrepo/wt/X/upper".into(),
            work: "/vol/.hyperrepo/wt/X/work".into(),
            tier,
        }
    }

    #[test]
    fn options_are_the_fixed_set_and_never_volatile() {
        assert_eq!(
            spec(Tier::Privileged).options_string(),
            "lowerdir=/run/hyperrepo/snap/v1-1000-1000/ee,upperdir=/vol/.hyperrepo/wt/X/upper,\
             workdir=/vol/.hyperrepo/wt/X/work,index=off,metacopy=off,redirect_dir=on,xino=auto"
        );
        let rootless = spec(Tier::Rootless).options_string();
        assert!(rootless.ends_with("index=off,metacopy=off,userxattr,xino=off"), "{rootless}");
        for tier in [Tier::Privileged, Tier::Rootless] {
            assert!(!spec(tier).options_string().contains("volatile"));
        }
    }

    #[test]
    fn the_fake_refuses_a_busy_unmount_and_keeps_the_hold() {
        let mounter = FakeMounter::new();
        let spec = spec(Tier::Privileged);
        let hold = Path::new("/run/hyperrepo/hold/X");
        mounter.mount_overlay(&spec).unwrap();
        assert!(matches!(mounter.mount_overlay(&spec), Err(MountError::Busy(_))));
        mounter.hold(&spec.target, hold).unwrap();
        mounter.set_busy(&spec.target, true);
        assert!(matches!(mounter.unmount(&spec.target), Err(MountError::Busy(_))));
        mounter.set_busy(&spec.target, false);
        mounter.unmount(&spec.target).unwrap();
        assert_eq!(mounter.mounted(&spec.target).unwrap(), None);
        // The hold keeps the overlay alive after the slot is free: attach
        // sees it and refuses a second mount over the same upper.
        assert_eq!(mounter.mounted(hold).unwrap().unwrap().upper, Some(spec.upper.clone()));
        mounter.unmount(hold).unwrap();
        assert_eq!(mounter.mounted(hold).unwrap(), None);
        assert!(matches!(mounter.unmount(hold), Err(MountError::NotMounted(_))));
        assert!(mounter.lower_alive(&spec.lower).unwrap());
        mounter.kill_lower(Path::new("/run/hyperrepo/snap"));
        assert!(!mounter.lower_alive(&spec.lower).unwrap());
        assert_eq!(mounter.calls()[0], "mount /hr/wt/s007");
    }
}
