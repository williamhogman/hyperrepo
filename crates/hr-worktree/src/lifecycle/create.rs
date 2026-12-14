//! Create and fork: the six steps and their rollback.

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::DirBuilderExt;
use std::path::{Path, PathBuf};
use std::time::{Duration, UNIX_EPOCH};

use hr_api::event::{op, step};
use hr_common::durable::Durability;
use hr_common::{Counter, Epoch, Slot, Stamp, Token, WorktreeId, WorktreeState};
use hr_core::{EntryKind, Oid};
use hr_track::judge::STAMP_SLACK_NS;
use hr_track::seen::SeenFile;

use super::{
    Claim, CreateSpec, Created, Entry, Lifecycle, Steps, io_error, remove_file, remove_tree,
};
use crate::WorktreeError;
use crate::gitdir::{self, GitDirSpec, Head};
use crate::mount::MountError;
use crate::record::Record;
use crate::template::{self, TemplateKey};

/// The shortest sleeps of the two stamp waits. The first sleeps only
/// what is missing, which is enough where time stamps are fine-grained.
/// Where they are coarse the stamp then still carries the tick of what
/// creation wrote; a tick is 1 to 10 ms and not known here, so the
/// second wait is as long as the longest.
const STAMP_WAITS_NS: [u64; 2] = [0, 10_000_000];

/// Touches after a wait, at most: see `creation_stamp`.
const STAMP_TOUCHES: u32 = 4;

/// The mode of the directories creation makes in an upper: what the
/// stat contract reports for a directory.
const DIR_MODE: u32 = 0o755;

/// The old value that makes stock `git update-ref` create a ref and
/// fail when it exists.
const NO_OID: &str = "0000000000000000000000000000000000000000";

/// What a fork adds to a creation.
#[derive(Debug)]
pub(super) struct ForkPlan {
    /// The source's upper.
    pub(super) upper: PathBuf,
    /// The source's seen set.
    pub(super) seen: PathBuf,
    /// The source's index, as read before the copy.
    pub(super) index: Vec<u8>,
    /// The commit of the source's HEAD.
    pub(super) head: Oid,
}

/// What a creation is asked to make.
#[derive(Debug, Clone, Copy)]
struct Plan<'a> {
    spec: &'a CreateSpec,
    /// The source's state, for a fork.
    fork: Option<&'a ForkPlan>,
    /// The process that must see the overlay at the slot.
    caller: Option<u32>,
}

/// What a creation has made so far: what a failure removes, in reverse
/// order.
#[derive(Debug, Default)]
struct Made {
    /// The branch stock git created for it.
    branch: Option<String>,
    worktree_dir: bool,
    gitdir: bool,
    mounted: bool,
    link: Option<PathBuf>,
}

impl Lifecycle {
    /// Create a worktree. See the module documentation.
    pub fn create(&self, spec: &CreateSpec) -> Result<Created, WorktreeError> {
        self.ensure_loaded()?;
        self.make(spec, None, None, op::WORKTREE_CREATE)
    }

    /// Create a worktree to hand to process `caller`, which must see
    /// it: as [`Lifecycle::create`], and right after the overlay is
    /// mounted the process is asked for at the slot
    /// ([`Mounter::seen_by`](crate::mount::Mounter::seen_by)). A caller
    /// that does not see the overlay there, or of which that cannot be
    /// told, gets [`WorktreeError::Unseen`] or the mount error, and the
    /// creation is taken back whole (R-ENG-FAIL-CLOSED).
    ///
    /// The mount of a worktree does not exist before its creation, so
    /// no question asked earlier answers this one: a process that took
    /// a private copy of the mount table sees every mount that was
    /// there then and none made later. For it the slot is the bare
    /// directory under the mount, which takes files no worktree holds
    /// and no removal looks at (R-ENG-NO-WORK-LOST).
    pub fn create_for(&self, spec: &CreateSpec, caller: u32) -> Result<Created, WorktreeError> {
        self.ensure_loaded()?;
        self.make(spec, None, Some(caller), op::WORKTREE_CREATE)
    }

    /// Fork a worktree: a new worktree on the same snapshot with a copy
    /// of the upper (without origin attributes), the seen set under a new
    /// epoch, and the index with a token that is never current. HEAD and
    /// index identity of the source are checked before and after the
    /// copy; a git operation in progress refuses.
    ///
    /// HEAD of the fork is detached at the commit of the source's HEAD,
    /// or on `branch`, which must be new.
    pub fn fork(
        &self,
        source: WorktreeId,
        branch: Option<&str>,
        name: Option<&str>,
        link: Option<&Path>,
    ) -> Result<Created, WorktreeError> {
        self.fork_seen(source, branch, name, link, None)
    }

    /// Fork a worktree to hand to process `caller`, which must see the
    /// fork: as [`Lifecycle::fork`], with the question of
    /// [`Lifecycle::create_for`] after the fork's overlay is mounted.
    pub fn fork_for(
        &self,
        source: WorktreeId,
        branch: Option<&str>,
        name: Option<&str>,
        link: Option<&Path>,
        caller: u32,
    ) -> Result<Created, WorktreeError> {
        self.fork_seen(source, branch, name, link, Some(caller))
    }

    fn fork_seen(
        &self,
        source: WorktreeId,
        branch: Option<&str>,
        name: Option<&str>,
        link: Option<&Path>,
        caller: Option<u32>,
    ) -> Result<Created, WorktreeError> {
        self.ensure_loaded()?;
        let (_claim, record) = self.claim(source, "fork")?;
        let slot = match (record.state, record.slot) {
            (WorktreeState::Live, Some(slot)) if self.overlay_at_slot(&record)? => slot,
            _ => return Err(WorktreeError::WrongState { id: source, state: record.state }),
        };
        let (gitdir, slot_path) = (self.volume.gitdir(source), self.slot_path(slot));
        let owner = self.owner_of(&record);
        let identity = || -> Result<(Oid, Vec<u8>), WorktreeError> {
            if gitdir::operation_in_progress(&gitdir).is_some() {
                return Err(WorktreeError::OperationInProgress(source));
            }
            let head = self.git(&slot_path, &gitdir::REV_PARSE_HEAD, owner)?;
            let commit = String::from_utf8_lossy(&head.stdout).trim().parse::<Oid>();
            let (true, Ok(commit)) = (head.success(), commit) else {
                return Err(Self::git_failed(&gitdir::REV_PARSE_HEAD, &head));
            };
            let index = gitdir::index_path(&gitdir);
            Ok((commit, std::fs::read(&index).map_err(io_error("read", &index))?))
        };
        let (head, index) = identity()?;
        let plan = ForkPlan {
            upper: self.volume.upper(source),
            seen: self.volume.seen(source),
            index,
            head,
        };
        let spec = CreateSpec {
            tier: record.tier,
            snapshot: record.snapshot(),
            root_tree: record.root_tree,
            branch: branch.map(str::to_owned),
            name: name.map(str::to_owned),
            link: link.map(Path::to_path_buf),
        };
        let created = self.make(&spec, Some(&plan), caller, op::WORKTREE_FORK)?;
        // The source moved while it was copied: the copy is of no one
        // state. The fork is taken back.
        let after = identity();
        if !matches!(&after, Ok((head, index)) if *head == plan.head && *index == plan.index) {
            let fork = created.record.id;
            let undone = self.claim(fork, "fork").and_then(|(claim, record)| {
                let made = Made {
                    branch: spec.branch.clone(),
                    worktree_dir: true,
                    gitdir: true,
                    mounted: true,
                    link: record.link.clone(),
                };
                self.undo(&claim, &record, &made, plan.head)
            });
            return Err(match (after, undone) {
                (Err(error), _) | (Ok(_), Err(error)) => error,
                (Ok(_), Ok(())) => WorktreeError::OperationInProgress(source),
            });
        }
        Ok(created)
    }

    /// The six steps, for a creation and for a fork.
    fn make(
        &self,
        spec: &CreateSpec,
        fork: Option<&ForkPlan>,
        caller: Option<u32>,
        operation: &'static str,
    ) -> Result<Created, WorktreeError> {
        let mut steps = Steps::start();
        let mut counted = Vec::new();
        let base = spec.snapshot.commit;
        let result = self.make_steps(spec, fork, caller, &mut steps, &mut counted);
        match &result {
            Ok(created) => {
                counted.push((
                    if fork.is_some() { Counter::ForkCount } else { Counter::CreateCount },
                    1,
                ));
                self.count(&counted);
                self.emit(operation, &steps, Some(created.record.id), Some(&base), &counted, None);
            }
            Err(error) => {
                counted.push((Counter::CreateFailed, 1));
                self.count(&counted);
                self.emit(operation, &steps, None, Some(&base), &counted, Some(error));
            }
        }
        result
    }

    fn make_steps(
        &self,
        spec: &CreateSpec,
        fork: Option<&ForkPlan>,
        caller: Option<u32>,
        steps: &mut Steps,
        counted: &mut Vec<(Counter, u64)>,
    ) -> Result<Created, WorktreeError> {
        // What needs nothing made: the name, the snapshot, the symlink.
        if let Some(name) = &spec.name
            && !Record::valid_name(name)
        {
            return Err(WorktreeError::BadName(name.clone()));
        }
        // The view's owner must exist in this user namespace: in the
        // rootless tier only the agent's own does.
        self.check_owner(spec.snapshot.view.uid, spec.snapshot.view.gid)?;
        let lower = self.run.snapshot(&spec.snapshot);
        if !self.deps.mounter.lower_alive(&lower)? {
            return Err(WorktreeError::SnapshotAbsent(spec.snapshot.to_string()));
        }
        if let Some(link) = &spec.link {
            self.check_link(link)?;
        }
        let binding = self.binding()?;

        // Step 1: an id and a slot, under the index mutex; the entry in
        // the index holds the name and the claim from here on.
        let created_unix_ms = self.deps.clock.realtime_ns() / 1_000_000;
        let (record, epoch) = {
            let mut state = self.state();
            if let Some(name) = &spec.name
                && state.worktrees.values().any(|entry| {
                    entry.record.name == *name
                        && matches!(
                            entry.record.state,
                            WorktreeState::Live | WorktreeState::Creating
                        )
                })
            {
                return Err(WorktreeError::NameTaken(name.clone()));
            }
            if let Some(branch) = &spec.branch
                && !state.branches.insert(branch.clone())
            {
                return Err(WorktreeError::BranchInUse {
                    branch: branch.clone(),
                    reason: "another creation is taking it".to_owned(),
                });
            }
            let id = state.ids.next_id(created_unix_ms);
            let Some(slot) = state.slots.claim(id) else {
                if let Some(branch) = &spec.branch {
                    state.branches.remove(branch);
                }
                return Err(WorktreeError::NoSlot(Slot::COUNT - 1));
            };
            let epoch = state.fresh_epoch();
            let record = Record {
                id,
                name: spec.name.clone().unwrap_or_else(|| id.to_string()),
                state: WorktreeState::Creating,
                tier: spec.tier,
                slot: Some(slot),
                view: spec.snapshot.view,
                base: spec.snapshot.commit,
                root_tree: spec.root_tree,
                creation_epoch: epoch,
                creation_stamp: Stamp::CREATION,
                created_unix_ms,
                guard_stamp: None,
                attach_stamp: None,
                forced: false,
                deleting: false,
                link: spec.link.clone(),
            };
            state.worktrees.insert(id, Entry { record: record.clone(), claim: Some("create") });
            (record, epoch)
        };
        let claim = Claim { lifecycle: self, id: record.id };
        let head_commit = fork.map_or(record.base, |fork| fork.head);

        let mut made = Made::default();
        let plan = Plan { spec, fork, caller };
        let result =
            self.make_rest(&plan, record.clone(), epoch, binding, steps, counted, &mut made);
        if let Some(branch) = &spec.branch {
            self.state().branches.remove(branch);
        }
        match result {
            Ok(created) => Ok(created),
            Err(error) => {
                // The first failure is the one reported.
                let _ = self.undo(&claim, &record, &made, head_commit);
                Err(error)
            }
        }
    }

    /// Steps 1 (the branch) to 6. On an error `made` says what exists.
    #[allow(clippy::too_many_arguments)]
    fn make_rest(
        &self,
        plan: &Plan<'_>,
        mut record: Record,
        epoch: Epoch,
        binding: hr_track::judge::EpochBinding,
        steps: &mut Steps,
        counted: &mut Vec<(Counter, u64)>,
        made: &mut Made,
    ) -> Result<Created, WorktreeError> {
        let Plan { spec, fork, caller } = *plan;
        let id = record.id;
        let slot = record.slot.ok_or(WorktreeError::NoSlot(Slot::COUNT - 1))?;
        let slot_path = self.slot_path(slot);
        let owner = self.owner_of(&record);
        let head_commit = fork.map_or(record.base, |fork| fork.head);

        let head = match &spec.branch {
            Some(branch) => {
                made.branch = self.take_branch(branch, head_commit, fork.is_some())?;
                steps.end(step::BRANCH);
                Head::Branch(branch.clone())
            }
            None => Head::Detached(head_commit),
        };

        // Step 2: the worktree's directory on the volume.
        let worktree_dir = self.volume.worktree(id);
        let (upper, work) = (self.volume.upper(id), self.volume.work(id));
        let mut dirs = std::fs::DirBuilder::new();
        dirs.mode(DIR_MODE);
        dirs.create(&worktree_dir).map_err(io_error("create", &worktree_dir))?;
        made.worktree_dir = true;
        gitdir::give(&worktree_dir, owner)?;
        dirs.create(&work).map_err(io_error("create", &work))?;
        match fork {
            None => {
                dirs.create(&upper).map_err(io_error("create", &upper))?;
                gitdir::give(&upper, owner)?;
                self.top_level_directories(&record, &upper, owner)?;
            }
            Some(fork) => {
                self.deps.mounter.copy_upper(&fork.upper, &upper, record.tier)?;
                // The copy brought the source's `.git` file.
                remove_file(&gitdir::dot_git_path(&upper))?;
            }
        }
        let seen = self.volume.seen(id);
        match fork {
            None => drop(SeenFile::create(&seen, id, epoch, binding)?),
            Some(fork) => {
                // A copy of the source's file, opened for this worktree:
                // the header names another worktree, so the open starts
                // a new incarnation under `epoch` and keeps every path
                // it could read. The source's file is not written.
                match std::fs::copy(&fork.seen, &seen) {
                    Ok(_) => {}
                    Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
                    Err(error) => return Err(io_error("copy", &fork.seen)(error)),
                }
                drop(SeenFile::open(&seen, id, binding, epoch)?);
            }
        }
        let cookie = self.volume.cookie(id);
        // Stat-ed here, so that a kernel with multigrain time stamps
        // gives the touch of step 6 a fine-grained time.
        self.stamps.touch(&cookie).map_err(io_error("touch", &cookie))?;
        self.write_record(&record, Durability::None)?;
        steps.end(step::UPPER);
        self.checkpoint("create.upper")?;

        // Step 3: the gitdir and the `.git` file.
        let gitdir = self.volume.gitdir(id);
        made.gitdir = true;
        gitdir::write_gitdir(&GitDirSpec {
            worktree: id,
            gitdir: gitdir.clone(),
            slot_path: slot_path.clone(),
            upper: upper.clone(),
            head,
            hook_command: self.deps.config.hook_command(id),
            owner,
        })?;
        steps.end(step::GITDIR);
        self.checkpoint("create.gitdir")?;

        // Step 4: the overlay, and the first lookup through it of every
        // directory step 2 made. The kernel writes its attributes to the
        // upper at the mount and at those lookups; they are made here,
        // before the index, so that the time the index takes separates
        // them from the creation stamp (`creation_stamp`).
        std::fs::create_dir_all(&slot_path).map_err(io_error("create", &slot_path))?;
        self.deps.mounter.mount_overlay(&self.overlay_spec(&record, slot))?;
        made.mounted = true;
        // The process this worktree is for must see the overlay at the
        // slot (`Lifecycle::create_for`). Asked here, as soon as there
        // is a mount to ask about and before anything is written
        // through it; a no takes the creation back.
        if let Some(pid) = caller
            && !self.deps.mounter.seen_by(&slot_path, pid)?
        {
            return Err(WorktreeError::Unseen { pid, path: slot_path });
        }
        let looked_up = match fork {
            None => self.first_lookups(&upper, &slot_path)?,
            Some(_) => Vec::new(),
        };
        steps.end(step::MOUNT);
        self.checkpoint("create.mount")?;

        // Step 5: the index.
        let index = gitdir::index_path(&gitdir);
        let mut template_hit = false;
        let index_bytes = match fork {
            Some(fork) => {
                template::write_fork_index(&fork.index, &index, id)?;
                fork.index.len() as u64
            }
            None => {
                let key = TemplateKey {
                    view: record.view,
                    commit: record.base,
                    env: self.template_env()?.key(),
                };
                if let Some(template) = self.templates.get(&key)? {
                    template_hit = true;
                    counted.push((Counter::CreateTemplateHits, 1));
                    template.deliver(&index, &slot_path, id)?
                } else {
                    counted.push((Counter::CreateTemplateMisses, 1));
                    let bytes = template::native_index(
                        &self.deps.trees.snapshot(),
                        &record.root_tree,
                        record.view,
                        &Token::creation(id),
                    )?;
                    template::write_index_file(&index, &bytes)?;
                    bytes.len() as u64
                }
            }
        };
        gitdir::give(&index, owner)?;
        counted.push((Counter::CreateIndexBytes, index_bytes));
        steps.end(step::INDEX);
        self.checkpoint("create.index")?;

        // Step 6: the stamp, the record, the symlink.
        // A fork's index carries a token that is never current: nothing
        // stands on its creation stamp, and nothing waits for it.
        let (stamp, waits) = match fork {
            None => self.creation_stamp(&record, &looked_up)?,
            Some(_) => {
                let cookie = self.volume.cookie(id);
                let stamp = self.stamps.touch(&cookie).map_err(io_error("touch", &cookie))?;
                (Stamp::from_ctime_ns(stamp), 0)
            }
        };
        if waits != 0 {
            counted.push((Counter::CreateStampWaits, waits));
        }
        record.state = WorktreeState::Live;
        record.creation_stamp = stamp;
        record.attach_stamp = Some(stamp);
        self.write_record(&record, Durability::None)?;
        self.checkpoint("create.live")?;
        if let Some(link) = &record.link {
            self.make_link(link, &slot_path)?;
            made.link = Some(link.clone());
        }
        steps.end(step::REPLY);
        Ok(Created { record, template_hit, steps: steps.steps.clone() })
    }

    /// One empty directory per top-level directory of the snapshot, with
    /// the mode and the modification time of the contract: without them
    /// the first edit below each would change the upper root and cost a
    /// `/` (architecture, section 7.2).
    fn top_level_directories(
        &self,
        record: &Record,
        upper: &Path,
        owner: Option<(u32, u32)>,
    ) -> Result<(), WorktreeError> {
        use std::os::unix::fs::PermissionsExt;
        let trees = self.deps.trees.snapshot();
        let root = trees.get(&record.root_tree)?;
        let mut dirs = std::fs::DirBuilder::new();
        dirs.mode(DIR_MODE);
        // Whether the process's file mode mask cut the mode: found at
        // the first directory.
        let mut masked = None;
        for entry in root.iter() {
            let entry = entry.map_err(hr_store::StoreError::from)?;
            if entry.kind() != EntryKind::Tree {
                continue;
            }
            let path = upper.join(std::ffi::OsStr::from_bytes(entry.name()));
            dirs.create(&path).map_err(io_error("create", &path))?;
            let dir = std::fs::File::open(&path).map_err(io_error("open", &path))?;
            let masked = match masked {
                Some(masked) => masked,
                None => {
                    let meta = dir.metadata().map_err(io_error("stat", &path))?;
                    *masked.insert(meta.permissions().mode() & 0o7777 != DIR_MODE)
                }
            };
            if masked {
                dir.set_permissions(std::fs::Permissions::from_mode(DIR_MODE))
                    .map_err(io_error("set the mode of", &path))?;
            }
            let seconds = u64::try_from(hr_core::clean_mtime(entry.oid())).unwrap_or(0);
            dir.set_modified(UNIX_EPOCH + Duration::from_secs(seconds))
                .map_err(io_error("set the time of", &path))?;
            gitdir::give(&path, owner)?;
        }
        Ok(())
    }

    /// Check a branch for a new worktree's HEAD and create it when it is
    /// new (architecture, section 7.2). Returns the branch when stock
    /// git created it here.
    fn take_branch(
        &self,
        branch: &str,
        commit: Oid,
        must_be_new: bool,
    ) -> Result<Option<String>, WorktreeError> {
        let owner = self.repo_owner();
        let in_use = |reason: &str| WorktreeError::BranchInUse {
            branch: branch.to_owned(),
            reason: reason.to_owned(),
        };
        let common = self.volume.common_dir();
        let name = format!("refs/heads/{branch}");
        let valid = self.git(&common, &["check-ref-format", &name], owner)?;
        if !valid.success() {
            return Err(in_use("it is not a branch name"));
        }
        let list = ["worktree", "list", "--porcelain"];
        let listed = self.git(&common, &list, owner)?;
        if !listed.success() {
            return Err(Self::git_failed(&list, &listed));
        }
        let taken = format!("branch {name}");
        if String::from_utf8_lossy(&listed.stdout).lines().any(|line| line == taken) {
            return Err(in_use("another worktree has it checked out"));
        }
        let text = commit.to_string();
        let created = self.git(&common, &["update-ref", &name, &text, NO_OID], owner)?;
        if created.success() {
            return Ok(Some(branch.to_owned()));
        }
        if must_be_new {
            return Err(in_use("it exists, and a fork takes a new branch"));
        }
        // It exists: usable only when it is at the base.
        let tip = format!("{name}^{{commit}}");
        let found = self.git(&common, &["rev-parse", "--verify", "--quiet", &tip], owner)?;
        if found.success() && String::from_utf8_lossy(&found.stdout).trim() == text {
            Ok(None)
        } else {
            Err(in_use("it exists and is not at the base"))
        }
    }

    /// The first lookup, through the mount, of every directory creation
    /// made in the upper. Returns their names.
    ///
    /// What creation changes last is not its own writes. The mount
    /// writes an attribute to the upper root, and the first lookup of a
    /// directory creation made, through the mount, writes one to that
    /// directory and one to the root [measured: Linux 7.0, 2026-11-19,
    /// `scripts/vm-exp-lookup.sh`; found by hr-track on the VM]. Left to
    /// the first status, those writes would follow the stamp, and the
    /// first answer would be `/`. So every such directory is looked up
    /// here, once, right after the mount.
    fn first_lookups(
        &self,
        upper: &Path,
        slot_path: &Path,
    ) -> Result<Vec<std::ffi::OsString>, WorktreeError> {
        let made: Vec<std::ffi::OsString> = std::fs::read_dir(upper)
            .map_err(io_error("list", upper))?
            .flatten()
            .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_dir()))
            .map(|entry| entry.file_name())
            .collect();
        for name in &made {
            // Under a mounter that mounts nothing there is nothing to
            // look up, and nothing that would write.
            let _ = std::fs::symlink_metadata(slot_path.join(name));
        }
        Ok(made)
    }

    /// Step 6: touch the cookie and keep the stamp ahead of every change
    /// creation made to the upper by more than the slack. Returns the
    /// stamp and the waits it took.
    ///
    /// The latest change is the kernel's own: the attributes it wrote at
    /// the mount and at the first lookups of step 4 (`first_lookups`).
    /// The stamp is taken after the latest change time among the root,
    /// the directories `looked_up` names and the `.git` file. Step 5
    /// lies between the two: where the index takes longer to deliver
    /// than the slack, the stamp leads without a wait, at the first
    /// touch or at one of the touches that follow it at once; a small
    /// index leaves a part of the slack to sleep (`create.stamp_waits`).
    ///
    /// The `.git` file of step 3 is read with them, because it can be
    /// the latest change in the upper: `put` makes the file, which
    /// changes the root, and then writes it, which changes the file
    /// alone. Where no mount writes to the root after that, nothing
    /// else is later. No answer rule names the file, but the reap of a
    /// removal walks every entry of the upper for a change since the
    /// guard's stamp (`hr_track::rules::changed_since`), and the
    /// guard's stamp is a later touch of the cookie. With the file a
    /// clock step later than the root and a removal right after the
    /// creation, a creation stamp that did not lead the file was
    /// followed by a guard stamp that did not either, and the reap
    /// parked a worktree that held no work [measured: Linux
    /// 6.12, tmpfs, over `FakeMounter`, 2026-11-22: the unit test that
    /// arranges it, 200 of 200 runs before the file was read here]. A
    /// fork's stamp is one touch and waits for nothing (`make_rest`).
    fn creation_stamp(
        &self,
        record: &Record,
        looked_up: &[std::ffi::OsString],
    ) -> Result<(Stamp, u64), WorktreeError> {
        let (upper, cookie) = (self.volume.upper(record.id), self.volume.cookie(record.id));
        let mut latest = self.stamps.ctime_ns(&upper).map_err(io_error("stat", &upper))?;
        for name in looked_up {
            let path = upper.join(name);
            latest = latest.max(self.stamps.ctime_ns(&path).map_err(io_error("stat", &path))?);
        }
        let dot_git = gitdir::dot_git_path(&upper);
        latest = latest.max(self.stamps.ctime_ns(&dot_git).map_err(io_error("stat", &dot_git))?);
        // The stamp's lowest bit is cleared when it is stored, so the
        // distance is taken one nanosecond wider.
        let needed = latest.saturating_add(STAMP_SLACK_NS).saturating_add(2);
        let touch = || self.stamps.touch(&cookie).map_err(io_error("touch", &cookie));
        let mut stamp = touch()?;
        // A touch can get a time older than the clock (below): before
        // anything waits, the cookie is touched again. Without this, 1
        // to 3 creations in 100 on the monorepo slept for a stamp that
        // the next touch had [measured: rig, 2026-11-22, three runs of
        // n=100].
        for _ in 1..STAMP_TOUCHES {
            if stamp >= needed {
                break;
            }
            stamp = touch()?;
        }
        let mut waits = 0;
        for least in STAMP_WAITS_NS {
            if stamp >= needed {
                break;
            }
            self.stamps.sleep((needed - stamp).max(least));
            waits += 1;
            // The time is past `needed` now, and a touch can still get
            // an older stamp: a kernel with multigrain time stamps hands
            // out the latest time it gave anyone, or the last tick, when
            // that is newer than what the file has. Each touch uses one
            // such time up; the next gets the clock.
            for _ in 0..STAMP_TOUCHES {
                stamp = touch()?;
                if stamp >= needed {
                    break;
                }
            }
        }
        Ok((Stamp::from_ctime_ns(stamp), waits))
    }

    /// Refuse a symlink path that holds anything but a symlink into the
    /// slot root.
    fn check_link(&self, link: &Path) -> Result<(), WorktreeError> {
        match std::fs::symlink_metadata(link) {
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error("stat", link)(error)),
            Ok(meta) if meta.file_type().is_symlink() => {
                let target = std::fs::read_link(link).map_err(io_error("read", link))?;
                if target.starts_with(&self.deps.config.node.slot_root) {
                    Ok(())
                } else {
                    Err(WorktreeError::LinkTaken(link.to_path_buf()))
                }
            }
            Ok(_) => Err(WorktreeError::LinkTaken(link.to_path_buf())),
        }
    }

    /// Make the caller's symlink to the slot, replacing by rename a
    /// symlink that points into the slot root.
    fn make_link(&self, link: &Path, slot_path: &Path) -> Result<(), WorktreeError> {
        self.check_link(link)?;
        let mut name = link.file_name().unwrap_or_default().to_os_string();
        name.push(format!(".hr-link.{}", std::process::id()));
        let temporary = link.with_file_name(name);
        remove_file(&temporary)?;
        std::os::unix::fs::symlink(slot_path, &temporary).map_err(io_error("link", link))?;
        std::fs::rename(&temporary, link).map_err(|error| {
            let _ = std::fs::remove_file(&temporary);
            io_error("link", link)(error)
        })
    }

    /// Remove a worktree's symlink, if it still points at `slot_path`.
    pub(super) fn remove_link(&self, record: &Record, slot_path: &Path) {
        if let Some(link) = &record.link
            && std::fs::read_link(link).is_ok_and(|target| target == slot_path)
        {
            let _ = std::fs::remove_file(link);
        }
    }

    /// Remove what a creation made, in reverse order, the record last,
    /// and free the slot. When the overlay cannot be unmounted the upper
    /// stays: the worktree is condemned instead.
    fn undo(
        &self,
        _claim: &Claim<'_>,
        record: &Record,
        made: &Made,
        head_commit: Oid,
    ) -> Result<(), WorktreeError> {
        let id = record.id;
        let slot_path = record.slot.map(|slot| self.slot_path(slot));
        if let (Some(link), Some(slot_path)) = (&made.link, &slot_path)
            && std::fs::read_link(link).is_ok_and(|target| target == *slot_path)
        {
            remove_file(link)?;
        }
        if let (true, Some(slot_path)) = (made.mounted, &slot_path) {
            match self.deps.mounter.unmount(slot_path) {
                Ok(()) | Err(MountError::NotMounted(_)) => {}
                Err(MountError::Busy(_)) => {
                    // Someone is inside already: the overlay stays alive
                    // and so does its upper.
                    return self.condemn(record.clone(), record.slot);
                }
                Err(error) => return Err(error.into()),
            }
            // Unmounted here, and alive in a namespace that copied the
            // mount table in between: the same.
            if self.upper_in_use(id)? {
                return self.condemn(record.clone(), None);
            }
        }
        if made.gitdir {
            gitdir::remove_gitdir(&self.volume.gitdir(id))?;
        }
        if let Some(branch) = &made.branch {
            // Only if it is still where creation put it.
            let name = format!("refs/heads/{branch}");
            let text = head_commit.to_string();
            let common = self.volume.common_dir();
            let _ = self.git(&common, &["update-ref", "-d", &name, &text], self.repo_owner());
        }
        if made.worktree_dir {
            self.delete_worktree_dir(id)?;
        }
        let mut state = self.state();
        if let Some(slot) = record.slot {
            state.slots.release(slot, id);
        }
        state.worktrees.remove(&id);
        Ok(())
    }

    /// Delete `wt/<id>/`: the upper and the work directory first, the
    /// record last.
    pub(super) fn delete_worktree_dir(&self, id: WorktreeId) -> Result<(), WorktreeError> {
        remove_tree(&self.volume.upper(id))?;
        remove_tree(&self.volume.work(id))?;
        remove_file(&self.volume.seen(id))?;
        remove_file(&self.volume.cookie(id))?;
        let dir = self.volume.worktree(id);
        let record = self.volume.record(id);
        if let Ok(entries) = std::fs::read_dir(&dir) {
            for entry in entries.flatten() {
                if entry.path() != record {
                    // Markers and temporary files of a cut-short write.
                    if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                        remove_tree(&entry.path())?;
                    } else {
                        remove_file(&entry.path())?;
                    }
                }
            }
        }
        remove_file(&record)?;
        match std::fs::remove_dir(&dir) {
            Ok(()) => Ok(()),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
            Err(error) => Err(io_error("remove", &dir)(error)),
        }
    }
}
