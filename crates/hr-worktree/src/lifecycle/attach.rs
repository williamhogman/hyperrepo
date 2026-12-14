//! Attach and detach.

use std::path::Path;

use hr_api::event::op;
use hr_common::durable::Durability;
use hr_common::error::Classify;
use hr_common::{Counter, Stamp, Token, WorktreeId, WorktreeState};
use hr_core::Oid;
use hr_track::rules::holds_work;

use super::{
    Attached, CREATION_UNDONE, Detached, Lifecycle, RECORD_UNREADABLE, SLOT_CONFLICT, Steps,
    io_error, remove_tree, upper_view,
};
use crate::WorktreeError;
use crate::gitdir::{self, GitDirSpec, Head};
use crate::mount::MountError;
use crate::record::Record;
use crate::template;

/// The text of a refusal: the code, a colon and a space, the message.
fn refusal(error: &WorktreeError) -> String {
    format!("{}: {error}", error.code())
}

/// What stock git said about the history a volume's worktrees need.
#[derive(Debug, Default)]
struct History {
    /// A local branch whose tip does not resolve: no record is mounted.
    broken_refs: Option<String>,
    /// Bases that do not resolve.
    missing: Vec<Oid>,
}

impl Lifecycle {
    /// Attach one parked worktree, or every live record when `id` is
    /// `None`: after a restart, a session loss, a reboot or a node move.
    ///
    /// With `None`, records in state `creating` and directories without
    /// a readable record are settled too, by what their uppers hold (see
    /// the module documentation).
    pub fn attach(&self, id: Option<WorktreeId>) -> Result<Vec<Attached>, WorktreeError> {
        self.ensure_loaded()?;
        let records: Vec<Record> = {
            let state = self.state();
            match id {
                Some(id) => {
                    let entry = state
                        .worktrees
                        .get(&id)
                        .ok_or_else(|| WorktreeError::Unknown(id.to_string()))?;
                    match entry.record.state {
                        WorktreeState::Live | WorktreeState::Parked | WorktreeState::Creating => {
                            vec![entry.record.clone()]
                        }
                        state => return Err(WorktreeError::WrongState { id, state }),
                    }
                }
                None => state
                    .worktrees
                    .values()
                    .map(|entry| entry.record.clone())
                    .filter(|record| {
                        matches!(record.state, WorktreeState::Live | WorktreeState::Creating)
                    })
                    .collect(),
            }
        };
        let history = self.history(&records)?;
        let mut outcomes = Vec::new();
        for record in records {
            let steps = Steps::start();
            let id = record.id;
            let outcome = self
                .attach_one(id, &history)
                .unwrap_or_else(|error| Attached::Refused(id, refusal(&error)));
            let counted = match &outcome {
                Attached::Mounted(_) => vec![(Counter::AttachCount, 1)],
                Attached::AlreadyMounted(_) => Vec::new(),
                Attached::Refused(..) => vec![(Counter::AttachRefused, 1)],
            };
            self.count(&counted);
            self.emit(op::WORKTREE_ATTACH, &steps, Some(id), Some(&record.base), &counted, None);
            outcomes.push(outcome);
        }
        if id.is_none() {
            for dir in self.unreadable() {
                if let Some(outcome) = self.settle_unreadable(&dir)? {
                    self.count(&[(Counter::AttachRefused, 1)]);
                    outcomes.push(outcome);
                }
            }
        }
        Ok(outcomes)
    }

    /// Ask stock git, once for the volume, whether every local branch
    /// tip and every base resolves. What they reach beyond the tip is
    /// the mirror's to hold: the agent fetches it before it attaches.
    fn history(&self, records: &[Record]) -> Result<History, WorktreeError> {
        let common = self.volume.common_dir();
        let owner = self.repo_owner();
        let mut history = History::default();
        // A ref whose object is absent makes for-each-ref fail.
        let tips = self.git(
            &common,
            &["for-each-ref", "--format=%(objecttype) %(refname)", "refs/heads/"],
            owner,
        )?;
        if !tips.success() || !tips.stderr.is_empty() {
            let mut said = String::from_utf8_lossy(&tips.stderr).trim().to_owned();
            said.truncate(said.floor_char_boundary(300));
            history.broken_refs = Some(said);
            return Ok(history);
        }
        let mut bases: Vec<Oid> = records.iter().map(|record| record.base).collect();
        bases.sort_unstable();
        bases.dedup();
        if bases.is_empty() {
            return Ok(history);
        }
        let texts: Vec<String> = bases.iter().map(ToString::to_string).collect();
        let mut args = vec!["rev-list", "--no-walk", "--quiet"];
        args.extend(texts.iter().map(String::as_str));
        args.push("--");
        if self.git(&common, &args, owner)?.success() {
            return Ok(history);
        }
        // One of them is absent: ask for each.
        for (base, text) in bases.iter().zip(&texts) {
            let one = ["rev-list", "--no-walk", "--quiet", text.as_str(), "--"];
            if !self.git(&common, &one, owner)?.success() {
                history.missing.push(*base);
            }
        }
        Ok(history)
    }

    fn attach_one(&self, id: WorktreeId, history: &History) -> Result<Attached, WorktreeError> {
        let (_claim, mut record) = self.claim(id, "attach")?;
        if self.state().conflicts.contains(&id) {
            return Ok(Attached::Refused(
                id,
                format!("{SLOT_CONFLICT}: another record names slot {:?} too", record.slot),
            ));
        }
        // A record of an owner that does not exist in this user
        // namespace (a volume made on another node, or outside the
        // namespace): its files cannot be owned or read as that owner
        // here, so nothing is mounted and nothing is touched.
        if let Err(error) = self.check_owner(record.view.uid, record.view.gid) {
            return Ok(Attached::Refused(id, refusal(&error)));
        }
        if record.state == WorktreeState::Creating {
            // A crash during create, or a power loss after it.
            let upper = self.volume.upper(id);
            let work = upper.is_dir() && holds_work(&upper_view(&upper, record.tier))?;
            if !work {
                return self.undo_creation(&record);
            }
            self.repair(&record)?;
            record.state = WorktreeState::Live;
            self.write_record(&record, Durability::None)?;
        }

        // A parked worktree comes back at the lowest free slot.
        let parked = record.state == WorktreeState::Parked;
        let slot = match record.slot {
            Some(slot) => slot,
            None => self
                .state()
                .slots
                .claim(id)
                .ok_or(WorktreeError::NoSlot(hr_common::Slot::COUNT - 1))?,
        };
        let outcome = self.mount_record(&mut record, slot, history);
        if parked && !matches!(outcome, Ok(Attached::Mounted(_) | Attached::AlreadyMounted(_))) {
            // Still parked: it holds no slot.
            let kept = Record { state: WorktreeState::Parked, slot: None, ..record };
            self.write_record(&kept, Durability::None)?;
            self.state().slots.release(slot, id);
        }
        outcome
    }

    /// The checks of an attach and the mount, for a record at a slot.
    fn mount_record(
        &self,
        record: &mut Record,
        slot: hr_common::Slot,
        history: &History,
    ) -> Result<Attached, WorktreeError> {
        let id = record.id;
        let parked = record.state == WorktreeState::Parked;
        record.slot = Some(slot);
        let spec = self.overlay_spec(record, slot);
        let refuse = |error: WorktreeError| Ok(Attached::Refused(id, refusal(&error)));

        if let Some(mounted) = self.deps.mounter.mounted(&spec.target)? {
            let ours = mounted.fs_type == "overlay"
                && mounted.upper.as_deref() == Some(spec.upper.as_path());
            if ours && self.deps.mounter.overlay_alive(&spec.target)? {
                if record.state != WorktreeState::Live {
                    record.state = WorktreeState::Live;
                    self.write_record(record, Durability::None)?;
                }
                return Ok(Attached::AlreadyMounted(record.clone()));
            }
            // An overlay of an earlier session, or of something else.
            return refuse(WorktreeError::StaleOverlay(slot));
        }
        if self.deps.mounter.mounted(&self.run.hold(id))?.is_some() {
            return refuse(WorktreeError::HoldAlive(id));
        }
        // Nor while an overlay of it lives where no mount table of this
        // process shows it. This is also what keeps the kernel's mark on
        // an upper in use truthful: an overlay mounted over an upper
        // that another one holds does not hold it itself.
        if self.upper_in_use(id)? {
            return refuse(WorktreeError::OverlayAlive(id));
        }
        if !self.deps.mounter.lower_alive(&spec.lower)? {
            return refuse(WorktreeError::SnapshotAbsent(record.snapshot().to_string()));
        }
        if let Some(said) = &history.broken_refs {
            return refuse(WorktreeError::HistoryAbsent(format!("of a local branch ({said})")));
        }
        if history.missing.contains(&record.base) {
            return refuse(WorktreeError::HistoryAbsent(record.base.to_string()));
        }

        if parked {
            // Its gitdir names the slot it had, which may be another
            // worktree's by now. And its record says where it is going
            // before the overlay is there: a crash in between leaves a
            // live record that the next attach mounts, never an overlay
            // at a slot the rebuilt table calls free.
            gitdir::set_slot_path(&self.volume.gitdir(id), &spec.target, self.owner_of(record))?;
            record.state = WorktreeState::Live;
            self.write_record(record, Durability::None)?;
        }
        // Unmounted: the one moment the origin attribute may go.
        self.deps.mounter.strip_origin(&spec.upper, record.tier, record.attach_stamp)?;
        let cookie = self.volume.cookie(id);
        let stamp = self.stamps.touch(&cookie).map_err(io_error("touch", &cookie))?;
        std::fs::create_dir_all(&spec.target).map_err(io_error("create", &spec.target))?;
        self.deps.mounter.mount_overlay(&spec)?;
        self.checkpoint("attach.mount")?;
        record.attach_stamp = Some(Stamp::from_ctime_ns(stamp));
        self.write_record(record, Durability::None)?;
        Ok(Attached::Mounted(record.clone()))
    }

    /// Remove what a creation made that was never handed out: its upper
    /// holds no more than creation wrote.
    fn undo_creation(&self, record: &Record) -> Result<Attached, WorktreeError> {
        let id = record.id;
        if let Some(slot) = record.slot
            && self.overlay_at_slot(record)?
        {
            match self.deps.mounter.unmount(&self.slot_path(slot)) {
                Ok(()) | Err(MountError::NotMounted(_)) => {}
                Err(MountError::Busy(_)) => {
                    return Ok(Attached::Refused(id, refusal(&WorktreeError::Busy { id, slot })));
                }
                Err(error) => return Err(error.into()),
            }
        }
        if self.upper_in_use(id)? {
            return Ok(Attached::Refused(id, refusal(&WorktreeError::OverlayAlive(id))));
        }
        gitdir::remove_gitdir(&self.volume.gitdir(id))?;
        self.delete_worktree_dir(id)?;
        let mut state = self.state();
        if let Some(slot) = record.slot {
            state.slots.release(slot, id);
        }
        state.worktrees.remove(&id);
        Ok(Attached::Refused(
            id,
            format!("{CREATION_UNDONE}: its creation did not finish and its upper held no work"),
        ))
    }

    /// Complete the gitdir and the index of a worktree that was handed
    /// out and whose creation is not on disk in full: the files that are
    /// absent, and a native index with a token that is never current
    /// when the index is not one git reads.
    fn repair(&self, record: &Record) -> Result<(), WorktreeError> {
        let id = record.id;
        let owner = self.owner_of(record);
        let gitdir = self.volume.gitdir(id);
        // Without a slot the file that names the worktree's path cannot
        // be written; a `creating` record always has one.
        let slot = record.slot.ok_or(WorktreeError::WrongState { id, state: record.state })?;
        gitdir::repair_gitdir(&GitDirSpec {
            worktree: id,
            gitdir: gitdir.clone(),
            slot_path: self.slot_path(slot),
            upper: self.volume.upper(id),
            head: Head::Detached(record.base),
            hook_command: self.deps.config.hook_command(id),
            owner,
        })?;
        let index = gitdir::index_path(&gitdir);
        if !template::index_intact(&index) {
            let bytes = template::native_index(
                &self.deps.trees.snapshot(),
                &record.root_tree,
                record.view,
                &Token::never_current(id),
            )?;
            template::write_index_file(&index, &bytes)?;
            gitdir::give(&index, owner)?;
        }
        Ok(())
    }

    /// A `wt/` directory without a readable record: removed when its
    /// upper holds no more than creation wrote, kept otherwise.
    fn settle_unreadable(&self, dir: &Path) -> Result<Option<Attached>, WorktreeError> {
        let Some(id) = dir
            .file_name()
            .and_then(|name| name.to_str())
            .and_then(|name| name.parse::<WorktreeId>().ok())
        else {
            return Ok(None);
        };
        let upper = self.volume.upper(id);
        // The tier is in the record that cannot be read: an entry that
        // only one tier's attributes would explain counts as work in
        // both.
        let work = upper.is_dir()
            && (holds_work(&upper_view(&upper, hr_common::Tier::Privileged))?
                || holds_work(&upper_view(&upper, hr_common::Tier::Rootless))?);
        if work {
            return Ok(Some(Attached::Refused(
                id,
                format!(
                    "{RECORD_UNREADABLE}: its record cannot be read and its upper holds work; \
                     it is kept, and `hr salvage {id}` copies the work out"
                ),
            )));
        }
        gitdir::remove_gitdir(&self.volume.gitdir(id))?;
        remove_tree(dir)?;
        self.state().unreadable.retain(|path| path != dir);
        Ok(Some(Attached::Refused(
            id,
            format!("{CREATION_UNDONE}: its record was never written and its upper held no work"),
        )))
    }

    /// Unmount every worktree of the volume and sync: before the volume
    /// is unmounted. A busy worktree stays mounted and is named in the
    /// result; `hr detach` then exits non-zero. Only when nothing stayed
    /// is the attach instance removed.
    ///
    /// The records stay `live`: the next attach mounts them again. After
    /// a detach that left nothing mounted the lifecycle is unloaded, and
    /// the next operation loads the volume under a new attach instance.
    pub fn detach(&self) -> Result<Detached, WorktreeError> {
        self.ensure_loaded()?;
        let records: Vec<Record> =
            self.state().worktrees.values().map(|entry| entry.record.clone()).collect();
        let mut detached = Detached { unmounted: 0, busy: Vec::new() };
        for record in records {
            let id = record.id;
            let Ok((_claim, record)) = self.claim(id, "detach") else {
                detached.busy.push(id);
                continue;
            };
            // An unfinished removal keeps an overlay alive through its
            // hold: the reap ends it, not a detach. A hold beside a
            // record that is not under removal is what a refused removal
            // could not release, and goes now.
            if self.deps.mounter.mounted(&self.run.hold(id))?.is_some()
                && (record.state == WorktreeState::Removing || self.release_hold(id).is_err())
            {
                detached.busy.push(id);
                continue;
            }
            let Some(slot) = record
                .slot
                .filter(|_| matches!(record.state, WorktreeState::Live | WorktreeState::Creating))
            else {
                continue;
            };
            if !self.overlay_at_slot(&record)? {
                continue;
            }
            match self.deps.mounter.unmount(&self.slot_path(slot)) {
                Ok(()) => detached.unmounted += 1,
                Err(MountError::NotMounted(_)) => {}
                Err(MountError::Busy(_)) => detached.busy.push(id),
                Err(error) => return Err(error.into()),
            }
        }
        if detached.busy.is_empty() {
            self.deps.mounter.sync(&self.volume.root)?;
            let attach = self.run.attach_instance();
            match std::fs::remove_file(&attach) {
                Ok(()) => {}
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                Err(error) => return Err(io_error("remove", &attach)(error)),
            }
            self.state().loaded = false;
        }
        Ok(detached)
    }
}
