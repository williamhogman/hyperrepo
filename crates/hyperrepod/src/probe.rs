//! Tier probing by trial (architecture, section 6.4;
//! R-ENG-PROBE-DONT-ASSUME).
//!
//! The agent tries, in a scratch directory under the run directory, what
//! a tier needs and reports each step. For the privileged tier:
//!
//! 1. the holder's session is up and served: snapfs answers `Hello`, and
//!    the INIT flags it reports hold zero-message opens and the resend
//!    notification;
//! 2. an overlay over a probe snapshot with the production options
//!    mounts;
//! 3. a directory rename inside it works (`redirect_dir=on`);
//! 4. a copy-up works and the file keeps the view's owner;
//! 5. `trusted.overlay.*` attributes of the probe upper are readable.
//!
//! The rootless tier (user and mount namespace, `userxattr`) is the same
//! without step 3. Kernel version numbers are reported and never used to
//! decide.
//!
//! ## Three results, not two
//!
//! A step passes, is **unsupported** (this machine cannot do it: a flag
//! the kernel refused, an option the mount rejected, a missing
//! capability) or is **unavailable** (it could not be tried now: snapfs
//! did not answer, the session is being handed over). Only *unsupported*
//! moves the probe to the next tier. *Unavailable* ends the probe with no
//! verdict: the agent serves hook answers and existing worktrees, refuses
//! creates with kind `unavailable`, and probes again with a back-off. A
//! snapfs restart, whose target is 2 s, must not turn a node into one
//! that refuses to make worktrees until its agent restarts.
//!
//! When no tier is supported the agent makes no worktree: `hr create`
//! fails with `unsupported` and code `agent.no_tier`, and `hr doctor`
//! names the step. The architecture's plain tier (stock
//! `git worktree add`) is not a code path of `hr`: it is what a caller
//! does without hyperrepo, and what the oracle's twin is.
//!
//! ## The floor
//!
//! Records carry the tier they were made in, and attach mounts each in
//! its own tier. A probe that finds a lower tier than a record on the
//! volume uses is not a fallback, it is a broken node: the outcome is
//! [`ProbeOutcome::Unsupported`] with a failure finding, never a silent
//! change of tier.

use std::collections::BTreeMap;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use hr_api::Config;
use hr_api::control::{Finding, Severity};
use hr_api::snapfs::{SnapfsReply, SnapfsRequest};
use hr_common::Tier;
use hr_worktree::mount::{Mounter, OverlaySpec};

use crate::snapfs::SnapfsApi;

/// Check ids of the probe, reported by `hr doctor`.
pub mod check {
    /// The snapfs session and its INIT flags.
    pub const SESSION: &str = "doctor.probe.session";
    /// An overlay mount with the production options.
    pub const OVERLAY: &str = "doctor.probe.overlay";
    /// A rename of a base directory.
    pub const DIR_RENAME: &str = "doctor.probe.dir_rename";
    /// A copy-up.
    pub const COPY_UP: &str = "doctor.probe.copy_up";
    /// Reading overlay attributes of an upper.
    pub const XATTRS: &str = "doctor.probe.xattrs";
    /// The kernel release, for the record.
    pub const KERNEL: &str = "doctor.probe.kernel";
    /// The tier of the records on the volume against the probed tier.
    pub const FLOOR: &str = "doctor.probe.floor";
}

/// The steps a tier needs, in the order they are tried.
#[must_use]
pub const fn steps_of(tier: Tier) -> &'static [&'static str] {
    match tier {
        Tier::Privileged => {
            &[check::SESSION, check::OVERLAY, check::DIR_RENAME, check::COPY_UP, check::XATTRS]
        }
        Tier::Rootless => &[check::SESSION, check::OVERLAY, check::COPY_UP, check::XATTRS],
    }
}

/// The result of one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StepResult {
    /// The step works.
    Pass,
    /// This machine cannot do it, with the reason. The next tier is
    /// tried.
    Unsupported(String),
    /// It could not be tried now, with the reason. Nothing is concluded.
    Unavailable(String),
}

/// What a probe came to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProbeOutcome {
    /// Every step of this tier passed.
    Ready(Tier),
    /// A step could not be tried: probe again later. Creates are refused
    /// with `unavailable` meanwhile.
    Unavailable,
    /// No tier is supported, or only one below the floor. Creates are
    /// refused with `unsupported`.
    Unsupported,
}

/// The result of a probe.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProbeReport {
    /// What the probe came to.
    pub outcome: ProbeOutcome,
    /// The kernel release string (`uname -r`).
    pub kernel: String,
    /// One finding per step tried, in order, then the floor when it was
    /// broken.
    pub findings: Vec<Finding>,
}

/// The system calls of a probe, behind a trait so that the decision
/// logic is tested with faked results on any OS.
pub trait ProbeSteps: Send + Sync {
    /// The kernel release string.
    fn kernel(&self) -> String;

    /// Try one step for one tier.
    fn step(&self, check: &'static str, tier: Tier) -> StepResult;

    /// Whether this process can read the overlay attributes of an upper
    /// in the namespace of a tier, or why not. It needs no mount and no
    /// snapfs, so the agent asks it at every start, also when the probe
    /// could not finish: without the attributes a redirected or opaque
    /// directory reads as an ordinary one, and a hook answer built on
    /// that would under-report. The default says yes: a fake has no
    /// kernel to ask.
    fn attributes_readable(&self, tier: Tier) -> Result<(), String> {
        let _ = tier;
        Ok(())
    }

    /// The session generation snapfs named when the session step last
    /// asked it, if it answered. The default knows none: a fake asks no
    /// snapfs.
    fn session_generation(&self) -> Option<u64> {
        None
    }
}

/// Run the probe: the privileged steps, then the rootless ones. `floor`
/// is the highest tier a record on the volume uses. Pure decision logic
/// over [`ProbeSteps`].
#[must_use]
pub fn probe(steps: &dyn ProbeSteps, floor: Option<Tier>) -> ProbeReport {
    let finding = |check: &str, severity, message: String| Finding {
        check: check.to_owned(),
        severity,
        message,
    };
    let mut findings = vec![finding(check::KERNEL, Severity::Ok, steps.kernel())];
    let mut outcome = ProbeOutcome::Unsupported;
    'tiers: for tier in [Tier::Privileged, Tier::Rootless] {
        for check in steps_of(tier) {
            match steps.step(check, tier) {
                StepResult::Pass => {
                    findings.push(finding(check, Severity::Ok, format!("{tier}: works")));
                }
                StepResult::Unsupported(reason) => {
                    findings.push(finding(check, Severity::Warning, format!("{tier}: {reason}")));
                    continue 'tiers;
                }
                StepResult::Unavailable(reason) => {
                    let message = format!("{tier}: could not be tried: {reason}");
                    findings.push(finding(check, Severity::Failure, message));
                    outcome = ProbeOutcome::Unavailable;
                    break 'tiers;
                }
            }
        }
        outcome = ProbeOutcome::Ready(tier);
        break;
    }
    // Privileged is the higher tier: its number is the lower one.
    if let (ProbeOutcome::Ready(tier), Some(floor)) = (outcome, floor)
        && (tier as u8) > (floor as u8)
    {
        let message = format!(
            "worktrees on the volume were made in the {floor} tier and this node now offers \
             only {tier}; nothing is created until that is repaired"
        );
        findings.push(finding(check::FLOOR, Severity::Failure, message));
        outcome = ProbeOutcome::Unsupported;
    }
    ProbeReport { outcome, kernel: steps.kernel(), findings }
}

/// Probe steps with scripted results: the fake for the decision logic
/// and for agent tests. A step with no scripted result passes.
#[derive(Debug, Default)]
pub struct ScriptedProbe {
    results: Mutex<BTreeMap<(&'static str, u8), StepResult>>,
}

impl ScriptedProbe {
    /// Every step passes.
    #[must_use]
    pub fn new() -> ScriptedProbe {
        ScriptedProbe::default()
    }

    /// Set the result of one step for one tier, until it is set again.
    pub fn set(&self, check: &'static str, tier: Tier, result: StepResult) {
        self.results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .insert((check, tier as u8), result);
    }
}

impl ProbeSteps for ScriptedProbe {
    fn kernel(&self) -> String {
        "0.0.0-scripted".to_owned()
    }

    fn step(&self, check: &'static str, tier: Tier) -> StepResult {
        self.results
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get(&(check, tier as u8))
            .cloned()
            .unwrap_or(StepResult::Pass)
    }
}

/// The INIT flags a session must have, with the names the kernel's
/// header gives them: zero-message opens and the resend notification
/// (architecture, sections 5.3 and 5.7). The bits are the kernel's
/// (`include/uapi/linux/fuse.h`); snapfs reports them in its `Hello`.
const SESSION_FLAGS: [(u64, &str); 3] = [
    (1 << 17, "FUSE_NO_OPEN_SUPPORT"),
    (1 << 24, "FUSE_NO_OPENDIR_SUPPORT"),
    (1 << 39, "FUSE_HAS_RESEND"),
];

/// The bound of the probe's `Hello`.
const HELLO_TIMEOUT: Duration = Duration::from_secs(2);

/// The probe by trial on this machine: a scratch overlay with the
/// production options of a tier, a base directory rename, a copy-up,
/// and the attributes of the scratch upper.
///
/// The scratch layers are on the volume, because the upper of a
/// worktree is, and the mount point is under the run directory. The
/// lower is a plain scratch directory, not a snapshot: no commit is
/// known when a node starts, and the session is checked by its own
/// step. The overlay is mounted by the `overlay` step and unmounted by
/// the last step of the tier or by the first step that does not pass.
pub struct SystemProbe {
    mounter: Arc<dyn Mounter>,
    snapfs: Arc<dyn SnapfsApi>,
    /// The scratch layers: `<volume>/probe`.
    scratch: PathBuf,
    /// The mount point: `<run>/private/probe`.
    target: PathBuf,
    /// A directory on another mount than the volume, for the question
    /// whether an upper is in use.
    elsewhere: PathBuf,
    /// The owner the lower file is given, when this process can give
    /// files away: a copy-up must keep it.
    owner: (u32, u32),
    /// The session generation of the last `Hello` snapfs answered.
    session: std::sync::Mutex<Option<u64>>,
}

impl std::fmt::Debug for SystemProbe {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SystemProbe").field("scratch", &self.scratch).finish_non_exhaustive()
    }
}

impl SystemProbe {
    /// The probe of the node a configuration describes.
    #[must_use]
    pub fn new(
        config: &Config,
        mounter: Arc<dyn Mounter>,
        snapfs: Arc<dyn SnapfsApi>,
    ) -> SystemProbe {
        let run = config.run_layout();
        SystemProbe {
            mounter,
            snapfs,
            scratch: config.volume.path.join("probe"),
            target: run.private("probe"),
            elsewhere: run.holds(),
            owner: (config.repo.owner_uid, config.repo.owner_gid),
            session: std::sync::Mutex::new(None),
        }
    }

    fn lower(&self) -> PathBuf {
        self.scratch.join("lower")
    }

    fn upper(&self) -> PathBuf {
        self.scratch.join("upper")
    }

    /// Unmount the scratch overlay and remove the scratch layers.
    fn clean(&self) {
        if self.mounter.mounted(&self.target).is_ok_and(|mount| mount.is_some())
            && self.mounter.unmount(&self.target).is_err()
        {
            // Nothing but the probe uses it: a lazy detach loses nothing.
            let _ = self.mounter.detach_lazily(&self.target);
        }
        let _ = std::fs::remove_dir_all(&self.scratch);
    }

    /// Make the scratch layers and mount the overlay of a tier.
    fn mount(&self, tier: Tier) -> Result<(), String> {
        self.clean();
        let made = || -> std::io::Result<()> {
            let lower = self.lower();
            for dir in [lower.join("dir"), self.upper(), self.scratch.join("work")] {
                std::fs::create_dir_all(dir)?;
            }
            std::fs::create_dir_all(&self.target)?;
            std::fs::create_dir_all(&self.elsewhere)?;
            std::fs::write(lower.join("dir").join("inside"), b"probe\n")?;
            std::fs::write(lower.join("file"), b"probe\n")?;
            // Not being root is not a failure of this step: the copy-up
            // step then compares with this process's own owner.
            let _ = std::os::unix::fs::chown(
                lower.join("file"),
                Some(self.owner.0),
                Some(self.owner.1),
            );
            Ok(())
        };
        made().map_err(|error| format!("scratch layers at {}: {error}", self.scratch.display()))?;
        let spec = OverlaySpec {
            target: self.target.clone(),
            lower: self.lower(),
            upper: self.upper(),
            work: self.scratch.join("work"),
            tier,
        };
        self.mounter.mount_overlay(&spec).map_err(|error| error.to_string())
    }

    fn session(&self) -> StepResult {
        match self.snapfs.call(&SnapfsRequest::Hello, HELLO_TIMEOUT) {
            Ok(SnapfsReply::Hello { fuse_flags, session, .. }) => {
                *self.session.lock().unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(session);
                let missing: Vec<&str> = SESSION_FLAGS
                    .iter()
                    .filter(|(bit, _)| fuse_flags & bit == 0)
                    .map(|(_, name)| *name)
                    .collect();
                if missing.is_empty() {
                    StepResult::Pass
                } else {
                    StepResult::Unsupported(format!(
                        "the kernel did not grant {}",
                        missing.join(", ")
                    ))
                }
            }
            Ok(_) => StepResult::Unavailable("snapfs answered Hello with another reply".into()),
            Err(error) => StepResult::Unavailable(format!("snapfs did not answer: {error}")),
        }
    }

    fn dir_rename(&self) -> Result<(), String> {
        let (from, to) = (self.target.join("dir"), self.target.join("renamed"));
        std::fs::rename(&from, &to)
            .map_err(|error| format!("rename of a base directory: {error}"))?;
        std::fs::read(to.join("inside"))
            .map(|_| ())
            .map_err(|error| format!("read below a renamed base directory: {error}"))
    }

    fn copy_up(&self) -> Result<(), String> {
        use std::os::unix::fs::MetadataExt;
        let owner = |path: &Path| {
            std::fs::metadata(path)
                .map(|meta| (meta.uid(), meta.gid()))
                .map_err(|error| format!("stat {}: {error}", path.display()))
        };
        let before = owner(&self.lower().join("file"))?;
        std::fs::OpenOptions::new()
            .append(true)
            .open(self.target.join("file"))
            .and_then(|mut file| file.write_all(b"written\n"))
            .map_err(|error| format!("write to a base file: {error}"))?;
        let after = owner(&self.upper().join("file"))
            .map_err(|error| format!("the write did not reach the upper: {error}"))?;
        if before == after {
            Ok(())
        } else {
            Err(format!("a copy-up changed the owner from {before:?} to {after:?}"))
        }
    }

    fn attributes(&self, tier: Tier) -> Result<(), String> {
        self.attributes_readable(tier)?;
        // The question the reaper and attach rely on, asked of an upper
        // that is known to be in use.
        match self.mounter.upper_in_use(
            &self.upper(),
            &self.scratch.join("control"),
            &self.elsewhere,
        ) {
            Ok(true) => Ok(()),
            Ok(false) => {
                Err("the kernel does not report the upper of a live overlay in use".into())
            }
            Err(error) => Err(format!("asking whether an upper is in use: {error}")),
        }
    }
}

impl ProbeSteps for SystemProbe {
    fn kernel(&self) -> String {
        std::fs::read_to_string("/proc/sys/kernel/osrelease")
            .map_or_else(|_| "unknown".to_owned(), |release| release.trim_end().to_owned())
    }

    fn session_generation(&self) -> Option<u64> {
        *self.session.lock().unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    #[cfg(target_os = "linux")]
    fn attributes_readable(&self, tier: Tier) -> Result<(), String> {
        use hr_track::upper::linux::{KernelXattrs, XattrNamespace};
        let namespace = match tier {
            Tier::Privileged => XattrNamespace::Trusted,
            Tier::Rootless => XattrNamespace::User,
        };
        KernelXattrs::new(namespace)
            .check_readable()
            .map_err(|error| format!("overlay attributes cannot be read: {error}"))
    }

    #[cfg(not(target_os = "linux"))]
    fn attributes_readable(&self, _tier: Tier) -> Result<(), String> {
        Err("overlay attributes exist on Linux only".to_owned())
    }

    fn step(&self, check: &'static str, tier: Tier) -> StepResult {
        let tried = match check {
            check::SESSION => return self.session(),
            check::OVERLAY => self.mount(tier),
            check::DIR_RENAME => self.dir_rename(),
            check::COPY_UP => self.copy_up(),
            check::XATTRS => self.attributes(tier),
            _ => Err(format!("{check} is not a step of the probe")),
        };
        // The scratch overlay ends with the last step of a tier and
        // with the first step that does not pass.
        if tried.is_err() || check == check::XATTRS {
            self.clean();
        }
        match tried {
            Ok(()) => StepResult::Pass,
            Err(reason) => StepResult::Unsupported(reason),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn unsupported() -> StepResult {
        StepResult::Unsupported("the kernel refused it".into())
    }

    #[test]
    fn the_best_tier_whose_steps_all_pass_is_chosen() {
        let steps = ScriptedProbe::new();
        let report = probe(&steps, None);
        assert_eq!(report.outcome, ProbeOutcome::Ready(Tier::Privileged));
        // The kernel, then the five privileged steps.
        assert_eq!(report.findings.len(), 6);

        // A base directory rename is the one thing the rootless tier
        // lacks: without it the privileged tier is out, rootless is in.
        steps.set(check::DIR_RENAME, Tier::Privileged, unsupported());
        let report = probe(&steps, None);
        assert_eq!(report.outcome, ProbeOutcome::Ready(Tier::Rootless));
        assert!(report.findings.iter().any(|finding| finding.severity == Severity::Warning));

        steps.set(check::OVERLAY, Tier::Rootless, unsupported());
        assert_eq!(probe(&steps, None).outcome, ProbeOutcome::Unsupported);
    }

    #[test]
    fn a_step_that_cannot_be_tried_never_lowers_the_tier() {
        let steps = ScriptedProbe::new();
        // snapfs is restarting while the agent starts.
        steps.set(check::SESSION, Tier::Privileged, StepResult::Unavailable("no answer".into()));
        let report = probe(&steps, None);
        assert_eq!(report.outcome, ProbeOutcome::Unavailable);
        // The rootless tier was not even tried.
        assert_eq!(report.findings.len(), 2);
        // The next probe, with snapfs back, finds the tier.
        steps.set(check::SESSION, Tier::Privileged, StepResult::Pass);
        assert_eq!(probe(&steps, None).outcome, ProbeOutcome::Ready(Tier::Privileged));
    }

    #[test]
    fn a_tier_below_the_records_is_an_error_not_a_fallback() {
        let steps = ScriptedProbe::new();
        steps.set(check::XATTRS, Tier::Privileged, unsupported());
        assert_eq!(
            probe(&steps, Some(Tier::Rootless)).outcome,
            ProbeOutcome::Ready(Tier::Rootless)
        );
        let report = probe(&steps, Some(Tier::Privileged));
        assert_eq!(report.outcome, ProbeOutcome::Unsupported);
        let last = report.findings.last().unwrap();
        assert_eq!((last.check.as_str(), last.severity), (check::FLOOR, Severity::Failure));
        // A node that offers more than the records need is fine.
        let all_pass = ScriptedProbe::new();
        assert_eq!(
            probe(&all_pass, Some(Tier::Rootless)).outcome,
            ProbeOutcome::Ready(Tier::Privileged)
        );
    }

    #[test]
    fn the_session_step_reads_the_flags_snapfs_reports() {
        use hr_api::snapfs::SnapfsReply;
        use hr_worktree::mount::FakeMounter;

        use crate::snapfs::FakeSnapfs;

        let dir = std::env::temp_dir().join(format!("hyperrepod-probe-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let mut config = Config::default();
        config.node.run_dir = dir.join("run");
        config.volume.path = dir.join("volume");
        let snapfs = Arc::new(FakeSnapfs::new());
        let mounter = Arc::new(FakeMounter::new());
        let system = SystemProbe::new(&config, mounter.clone(), snapfs.clone());
        let hello = |fuse_flags| SnapfsReply::Hello {
            api_version: 1,
            session: 1,
            store_format: 1,
            fuse_minor: 44,
            fuse_flags,
        };

        // snapfs is down: nothing is concluded, and no tier is lowered.
        assert!(matches!(
            system.step(check::SESSION, Tier::Privileged),
            StepResult::Unavailable(_)
        ));
        assert_eq!(probe(&system, None).outcome, ProbeOutcome::Unavailable);
        // A session without the resend notification is not one this
        // release can serve from, and the step names the flag.
        snapfs.serving(hello((1 << 17) | (1 << 24)));
        let StepResult::Unsupported(reason) = system.step(check::SESSION, Tier::Privileged) else {
            panic!("a session without FUSE_HAS_RESEND passed");
        };
        assert!(reason.contains("FUSE_HAS_RESEND") && !reason.contains("NO_OPEN"), "{reason}");
        snapfs.serving(hello((1 << 17) | (1 << 24) | (1 << 39)));
        assert_eq!(system.step(check::SESSION, Tier::Privileged), StepResult::Pass);

        // Over a mounter that only keeps a table the overlay "mounts" and
        // nothing shows through it: the next step fails, and the scratch
        // overlay and its layers are gone again.
        assert_eq!(system.step(check::OVERLAY, Tier::Privileged), StepResult::Pass);
        assert!(mounter.mounted(&config.run_layout().private("probe")).unwrap().is_some());
        assert!(matches!(
            system.step(check::DIR_RENAME, Tier::Privileged),
            StepResult::Unsupported(_)
        ));
        assert!(mounter.mounted(&config.run_layout().private("probe")).unwrap().is_none());
        assert!(!config.volume.path.join("probe").exists());
        assert_eq!(probe(&system, None).outcome, ProbeOutcome::Unsupported);
        assert!(mounter.mounted(&config.run_layout().private("probe")).unwrap().is_none());
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
