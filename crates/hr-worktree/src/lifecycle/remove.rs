//! Remove, reap, and the deletion of condemned worktrees.

use std::path::{Path, PathBuf};

use hr_api::event::op;
use hr_common::durable::Durability;
use hr_common::{Counter, Stamp, WorktreeId, WorktreeState};
use hr_track::rules::changed_since;

use super::{Lifecycle, ReapJob, Reaped, Removal, Steps, io_error, remove_step, upper_view};
use crate::WorktreeError;
use crate::gitdir;
use crate::mount::MountError;
use crate::record::Record;

/// The name of the file that says in which boot a worktree was
/// condemned starts with this; the boot id follows as 32 hex digits.
const CONDEMNED_PREFIX: &str = "condemned.";

/// The directory in `wt/<id>/` that holds the scratch layers of the
/// reaper's question to the kernel (`Mounter::upper_in_use`).
const PROBE_DIR: &str = "probe";

/// The arguments of the guard's status: the untracked cache off, so
/// that git reads every directory itself. The hook is off by
/// `git::NO_HOOK`, which every call under a claim carries.
const GUARD_STATUS: [&str; 4] = ["-c", "core.untrackedCache=false", "status", "--porcelain=v2"];

/// Cut what git printed to a detail that fits a message.
fn detail(what: &str, output: &[u8]) -> String {
    let text = String::from_utf8_lossy(output);
    let first = text.lines().next().unwrap_or_default();
    let mut first = first.to_owned();
    first.truncate(first.floor_char_boundary(200));
    format!("{what}: {first}")
}

impl Lifecycle {
    /// Remove a worktree up to the reply: steps 1 to 4. See the module
    /// documentation.
    pub fn remove(&self, id: WorktreeId, force: bool) -> Result<Removal, WorktreeError> {
        self.ensure_loaded()?;
        let mut steps = Steps::start();
        let mut counted = Vec::new();
        let result = self.remove_steps(id, force, &mut steps);
        match &result {
            Ok(removal) => {
                counted.push((Counter::RemoveCount, 1));
                if removal.condemned {
                    counted.push((Counter::RemoveCondemned, 1));
                }
            }
            Err(_) => counted.push((Counter::RemoveRefused, 1)),
        }
        self.count(&counted);
        self.emit(op::WORKTREE_REMOVE, &steps, Some(id), None, &counted, result.as_ref().err());
        result
    }

    fn remove_steps(
        &self,
        id: WorktreeId,
        force: bool,
        steps: &mut Steps,
    ) -> Result<Removal, WorktreeError> {
        let (_claim, before) = self.claim(id, "remove")?;
        match before.state {
            WorktreeState::Live => {}
            // Unmounted and kept because it holds work: only force takes
            // it, and then there is no overlay to unmount.
            WorktreeState::Parked if force => {}
            state => return Err(WorktreeError::WrongState { id, state }),
        }
        let slot_path = before.slot.map(|slot| self.slot_path(slot));
        let mounted = self.overlay_at_slot(&before)?;
        let owner = self.owner_of(&before);

        // Step 1: the guard.
        let mut guard = None;
        if !force {
            let Some(slot_path) = slot_path.as_deref().filter(|_| mounted) else {
                return Err(WorktreeError::WorkExists {
                    id,
                    detail: "it is not mounted, so stock git cannot look".to_owned(),
                });
            };
            let binding = self.binding()?;
            let cookie = self.volume.cookie(id);
            let stamp = self.stamps.touch(&cookie).map_err(io_error("touch", &cookie))?;
            self.guard(id, slot_path, owner)?;
            guard = Some((Stamp::from_ctime_ns(stamp), binding));
        }
        steps.end(remove_step::GUARD);

        // Step 2: the record says a removal is under way.
        let mut record = Record {
            state: WorktreeState::Removing,
            guard_stamp: guard.map(|(stamp, _)| stamp),
            forced: force,
            deleting: false,
            ..before.clone()
        };
        self.write_record(&record, Durability::None)?;
        steps.end(remove_step::RECORD);
        self.checkpoint("remove.record")?;

        if let (true, Some(slot_path)) = (mounted, &slot_path) {
            // Step 3: the hold keeps the superblock, so that step 4 does
            // not sync.
            let hold = self.run.hold(id);
            // A hold that an earlier, refused removal could not release
            // goes first: two binds on one directory would leave one.
            let held = self
                .release_hold(id)
                .and_then(|()| std::fs::create_dir_all(&hold).map_err(io_error("create", &hold)))
                .and_then(|()| Ok(self.deps.mounter.hold(slot_path, &hold)?));
            if let Err(error) = held {
                self.write_record(&before, Durability::None)?;
                return Err(error);
            }
            steps.end(remove_step::HOLD);
            self.checkpoint("remove.hold")?;

            // Step 4: the kernel refuses when anyone is inside.
            match self.deps.mounter.unmount(slot_path) {
                Ok(()) | Err(MountError::NotMounted(_)) => {}
                Err(MountError::Busy(_)) if force => {
                    self.release_hold(id)?;
                    self.condemn(record, before.slot)?;
                    steps.end(remove_step::UNMOUNT);
                    return Ok(Removal {
                        record: before,
                        condemned: true,
                        steps: steps.steps.clone(),
                        reap: None,
                    });
                }
                Err(error) => {
                    // The worktree stays as it was, whatever becomes of
                    // the hold: the next removal, or a detach, releases
                    // one that is left.
                    let released = self.release_hold(id);
                    self.write_record(&before, Durability::None)?;
                    return Err(match (error, before.slot) {
                        (MountError::Busy(_), Some(slot)) => WorktreeError::Busy { id, slot },
                        (error, _) => released.err().unwrap_or_else(|| error.into()),
                    });
                }
            }
            steps.end(remove_step::UNMOUNT);
            self.checkpoint("remove.unmount")?;
        }

        // The guard's stamp vouches only while the clock did not step
        // back between the guard and the unmount.
        if let Some((_, binding)) = guard
            && !self.binding_holds(&binding)
        {
            record.guard_stamp = None;
            self.write_record(&record, Durability::None)?;
        }
        if let Some(slot) = before.slot {
            self.state().slots.release(slot, id);
        }
        if let Some(slot_path) = &slot_path {
            self.remove_link(&before, slot_path);
        }
        Ok(Removal {
            record: before,
            condemned: false,
            steps: steps.steps.clone(),
            reap: Some(ReapJob { id }),
        })
    }

    /// The guard's judgment: stock git with the hook and the untracked
    /// cache off. Anything printed, on either stream, refuses.
    fn guard(
        &self,
        id: WorktreeId,
        slot_path: &Path,
        owner: Option<(u32, u32)>,
    ) -> Result<(), WorktreeError> {
        let refuse = |detail: String| Err(WorktreeError::WorkExists { id, detail });
        let status = self.git(slot_path, &GUARD_STATUS, owner)?;
        if !status.stdout.is_empty() {
            return refuse(detail("uncommitted or untracked", &status.stdout));
        }
        if !status.success() || !status.stderr.is_empty() {
            return refuse(detail("stock git could not vouch for the tree", &status.stderr));
        }
        let unpushed = self.git(slot_path, &gitdir::UNPUSHED, owner)?;
        if !unpushed.stdout.is_empty() {
            return refuse(detail("HEAD is on no branch of origin, commit", &unpushed.stdout));
        }
        if !unpushed.success() || !unpushed.stderr.is_empty() {
            return refuse(detail(
                "stock git could not tell whether HEAD is pushed",
                &unpushed.stderr,
            ));
        }
        Ok(())
    }

    /// Unmount the hold of a worktree, if one is mounted, and remove its
    /// directory.
    pub(super) fn release_hold(&self, id: WorktreeId) -> Result<(), WorktreeError> {
        let hold = self.run.hold(id);
        match self.deps.mounter.unmount(&hold) {
            Ok(()) | Err(MountError::NotMounted(_)) => {}
            Err(error) => return Err(error.into()),
        }
        let _ = std::fs::remove_dir(&hold);
        Ok(())
    }

    /// The file that says in which boot a worktree was condemned.
    fn condemned_marker(&self, id: WorktreeId) -> PathBuf {
        let boot: String =
            self.deps.clock.boot_id().0.iter().map(|byte| format!("{byte:02x}")).collect();
        self.volume.worktree(id).join(format!("{CONDEMNED_PREFIX}{boot}"))
    }

    /// Write a record as condemned: an overlay of its upper is alive
    /// where it cannot be unmounted, and the upper is deleted when that
    /// overlay is gone ([`Lifecycle::delete_condemned`]).
    ///
    /// `mounted_at` is the slot that still carries the worktree's own
    /// overlay, busy: it is detached lazily. A record under removal
    /// names a slot that is no longer its own, and that slot is not
    /// touched.
    pub(super) fn condemn(
        &self,
        mut record: Record,
        mounted_at: Option<hr_common::Slot>,
    ) -> Result<(), WorktreeError> {
        let id = record.id;
        // Before the record: the file says in which boot.
        let marker = self.condemned_marker(id);
        std::fs::write(&marker, b"").map_err(io_error("write", &marker))?;
        if let Some(slot) = mounted_at {
            let slot_path = self.slot_path(slot);
            match self.deps.mounter.detach_lazily(&slot_path) {
                Ok(()) | Err(MountError::NotMounted(_)) => {}
                Err(error) => return Err(error.into()),
            }
            self.remove_link(&record, &slot_path);
        }
        let named = record.slot;
        record.state = WorktreeState::Condemned;
        record.slot = None;
        record.guard_stamp = None;
        record.deleting = false;
        self.write_record(&record, Durability::None)?;
        if let Some(slot) = named {
            // Only if this worktree still holds it.
            self.state().slots.release(slot, id);
        }
        Ok(())
    }

    /// Ask the kernel whether an overlay of a worktree's upper is alive
    /// anywhere.
    pub(super) fn upper_in_use(&self, id: WorktreeId) -> Result<bool, WorktreeError> {
        let scratch = self.volume.worktree(id).join(PROBE_DIR);
        Ok(self.deps.mounter.upper_in_use(&self.volume.upper(id), &scratch, &self.run.holds())?)
    }

    /// Finish or resume a removal: steps 5 to 8, or what the table under
    /// "Resuming" says. Idempotent: a job whose record is gone is
    /// [`Reaped::Deleted`].
    pub fn reap(&self, job: &ReapJob) -> Result<Reaped, WorktreeError> {
        self.ensure_loaded()?;
        let steps = Steps::start();
        let mut counted = Vec::new();
        let result = self.reap_steps(job.id);
        match result {
            Ok(Reaped::Parked) => counted.push((Counter::RemoveParked, 1)),
            Ok(Reaped::Condemned) => counted.push((Counter::RemoveCondemned, 1)),
            _ => {}
        }
        self.count(&counted);
        self.emit(op::WORKTREE_REAP, &steps, Some(job.id), None, &counted, result.as_ref().err());
        result
    }

    fn reap_steps(&self, id: WorktreeId) -> Result<Reaped, WorktreeError> {
        let (claim, mut record) = match self.claim(id, "reap") {
            Ok(claimed) => claimed,
            Err(WorktreeError::Unknown(_)) => {
                // The record is gone; a crash may have left the empty
                // directory.
                let _ = std::fs::remove_dir(self.volume.worktree(id));
                return Ok(Reaped::Deleted);
            }
            Err(error) => return Err(error),
        };
        match record.state {
            WorktreeState::Removing => {}
            WorktreeState::Parked => return Ok(Reaped::Parked),
            WorktreeState::Live => return Ok(Reaped::RolledBack),
            WorktreeState::Condemned => return Ok(Reaped::Condemned),
            state => return Err(WorktreeError::WrongState { id, state }),
        }
        let hold = self.run.hold(id);
        let held = self.deps.mounter.mounted(&hold)?.is_some();

        if self.overlay_at_slot(&record)? {
            // The removal was never answered: the overlay is where it
            // was, and so is everything else.
            self.release_hold(id)?;
            record.state = WorktreeState::Live;
            record.guard_stamp = None;
            record.forced = false;
            self.write_record(&record, Durability::None)?;
            if let Some(slot) = record.slot {
                let _ = self.state().slots.adopt(slot, id);
            }
            return Ok(Reaped::RolledBack);
        }

        if !record.deleting {
            if !record.forced {
                // Step 5: late work, or no way to rule it out, parks.
                let late = match (held, record.guard_stamp) {
                    (true, Some(stamp)) => {
                        changed_since(&upper_view(&self.volume.upper(id), record.tier), stamp)?
                    }
                    // The hold was lost with a reboot or a crash, or the
                    // clock stepped back under the guard.
                    _ => true,
                };
                self.checkpoint("reap.walk")?;
                if late {
                    self.release_hold(id)?;
                    record.state = WorktreeState::Parked;
                    record.slot = None;
                    record.guard_stamp = None;
                    self.write_record(&record, Durability::None)?;
                    return Ok(Reaped::Parked);
                }
            }
            // Step 6: the last mount of the overlay this process knows
            // of goes; this pays the sync.
            self.release_hold(id)?;
            self.checkpoint("reap.hold")?;
            // An overlay of this upper that lives on elsewhere can still
            // be written through.
            if self.upper_in_use(id)? {
                self.condemn(record, None)?;
                return Ok(Reaped::Condemned);
            }
            // Step 7: on disk before the first byte is deleted.
            record.deleting = true;
            self.write_record(&record, Durability::FileAndDirectory)?;
            self.checkpoint("reap.deleting")?;
        } else if held {
            self.release_hold(id)?;
        }

        // Step 8.
        self.delete(id)?;
        drop(claim);
        Ok(Reaped::Deleted)
    }

    /// Step 8 of a removal: the upper, the gitdir, the rest, the record
    /// last. Every part may be gone already.
    fn delete(&self, id: WorktreeId) -> Result<(), WorktreeError> {
        super::remove_tree(&self.volume.upper(id))?;
        super::remove_tree(&self.volume.work(id))?;
        self.checkpoint("reap.upper")?;
        gitdir::remove_gitdir(&self.volume.gitdir(id))?;
        self.checkpoint("reap.gitdir")?;
        self.delete_worktree_dir(id)?;
        self.state().worktrees.remove(&id);
        Ok(())
    }

    /// Delete the upper, gitdir and record of every condemned worktree
    /// whose overlay can no longer be alive: after a reboot, and in the
    /// boot that condemned it as soon as the kernel says that nothing
    /// uses its upper any more (the process that kept the mount busy, or
    /// the namespace that held a copy of it, is gone). Returns the
    /// number deleted; the agent calls it at start and from its reap
    /// worker.
    ///
    /// "After a reboot" is the `condemned.<boot id>` file naming another
    /// boot than the current one. In the same boot, or without the file,
    /// `Mounter::upper_in_use` decides.
    pub fn delete_condemned(&self) -> Result<u32, WorktreeError> {
        self.ensure_loaded()?;
        let condemned: Vec<WorktreeId> = self
            .state()
            .worktrees
            .values()
            .filter(|entry| entry.record.state == WorktreeState::Condemned)
            .map(|entry| entry.record.id)
            .collect();
        let mut deleted = 0;
        for id in condemned {
            let Ok((_claim, _)) = self.claim(id, "delete") else { continue };
            let this_boot = self.condemned_marker(id);
            let dir = self.volume.worktree(id);
            let other_boot = !this_boot.exists()
                && std::fs::read_dir(&dir).is_ok_and(|entries| {
                    entries.flatten().any(|entry| {
                        entry
                            .file_name()
                            .to_str()
                            .is_some_and(|name| name.starts_with(CONDEMNED_PREFIX))
                    })
                });
            if !other_boot && self.upper_in_use(id)? {
                continue;
            }
            self.delete(id)?;
            deleted += 1;
        }
        Ok(deleted)
    }
}
