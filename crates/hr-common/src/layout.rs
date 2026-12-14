//! Where every path lives.
//!
//! Three roots, each a plain struct with one method per path, so that no
//! crate joins path strings on its own:
//!
//! - [`NodeLayout`]: node state that the server can supply again, default
//!   `/var/lib/hyperrepo`;
//! - [`RunLayout`]: sockets and mount points that die with the boot,
//!   default `/run/hyperrepo`;
//! - [`VolumeLayout`]: what cannot be rebuilt, `<volume>/.hyperrepo`.
//!
//! ```text
//! <node>/agent.lock                      held by hyperrepod (flock)
//!        store/VERSION                   node store format (hr-snapfs)
//!        store/trees/  store/blobs/      hr-store; snapfs is the only writer
//!        store/roots                     commits whose closure is complete (hr-fetch)
//!        store/collisions                replacement inode numbers (hr-snapfs)
//!        templates/<view>/<commit>.<env>.tpl   index templates (hr-worktree)
//!        mirror.git/                     node mirror, written by stock git
//!        refs.cursor                     last ref event handled (hyperrepod)
//!        events/<process>.jsonl          structured events
//! <run>/holder.sock  snapfs.sock  agent.sock
//!       snap/                            the snapfs mount: <view>/<commit>/
//!       hold/<worktree id>/              hold mounts during removal
//!       private/                         scratch mounts (compaction, bake)
//!       attach                           the volume attach instance (hr-worktree)
//!       clock-steps                      clock sets the agent saw (hyperrepod)
//! <volume>/.hyperrepo/VOLUME             volume format and id
//!        repo.git/                       common dir; worktrees/<id>/ gitdirs
//!        wt/<id>/record  seen  cookie  upper/  work/
//! <slot root>/s000 .. s999               worktree mount points
//! ```
//!
//! Ownership on the volume: `wt/<id>/` and `upper/` belong to the
//! worktree's owner; `record`, `seen` and `cookie` are written by the
//! agent and readable by the owner, so that `hr salvage` and `hr eject`
//! run as the owner with no agent.

use std::path::{Path, PathBuf};

use crate::id::{Slot, SnapshotId, View, WorktreeId};

/// Node state: rebuildable from the server.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NodeLayout {
    /// The root, default `/var/lib/hyperrepo`.
    pub root: PathBuf,
}

impl NodeLayout {
    /// The layout below `root`.
    pub fn new(root: impl Into<PathBuf>) -> NodeLayout {
        NodeLayout { root: root.into() }
    }

    /// The agent's lock file. Two agents never run on one node state.
    #[must_use]
    pub fn agent_lock(&self) -> PathBuf {
        self.root.join("agent.lock")
    }

    /// The node store directory.
    #[must_use]
    pub fn store(&self) -> PathBuf {
        self.root.join("store")
    }

    /// The node store's format version file.
    #[must_use]
    pub fn store_version(&self) -> PathBuf {
        self.store().join("VERSION")
    }

    /// The tree store (`hr_store::TreeStore`).
    #[must_use]
    pub fn trees(&self) -> PathBuf {
        self.store().join("trees")
    }

    /// The blob store (`hr_store::BlobStore`).
    #[must_use]
    pub fn blobs(&self) -> PathBuf {
        self.store().join("blobs")
    }

    /// The roots file: commits whose tree closure is complete.
    #[must_use]
    pub fn roots(&self) -> PathBuf {
        self.store().join("roots")
    }

    /// The collisions table.
    #[must_use]
    pub fn collisions(&self) -> PathBuf {
        self.store().join("collisions")
    }

    /// The directory that holds every view's index templates.
    #[must_use]
    pub fn templates_root(&self) -> PathBuf {
        self.root.join("templates")
    }

    /// The directory of index templates for one view.
    #[must_use]
    pub fn templates(&self, view: View) -> PathBuf {
        self.templates_root().join(view.to_string())
    }

    /// The node mirror: a bare repository written only by stock git.
    #[must_use]
    pub fn mirror(&self) -> PathBuf {
        self.root.join("mirror.git")
    }

    /// The cursor of the last ref event the agent handled.
    #[must_use]
    pub fn refs_cursor(&self) -> PathBuf {
        self.root.join("refs.cursor")
    }

    /// The event log of one process (`hyperrepod`, `snapfs`, `hr-holder`).
    #[must_use]
    pub fn events(&self, process: &str) -> PathBuf {
        self.root.join("events").join(format!("{process}.jsonl"))
    }
}

/// Run-time state: sockets and mount points. Gone after a reboot.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RunLayout {
    /// The root, default `/run/hyperrepo`, mode 0700, owned by the agent's
    /// user. On the rig it is `/tmp/hyperrepo-run`: the AppArmor profile of
    /// `fusermount3` refuses mount points under `/var/lib` and `/run`
    /// (lazy-worktree-prototype summary).
    pub root: PathBuf,
}

impl RunLayout {
    /// The layout below `root`.
    pub fn new(root: impl Into<PathBuf>) -> RunLayout {
        RunLayout { root: root.into() }
    }

    /// The holder's socket: snapfs connects here to take over the session.
    #[must_use]
    pub fn holder_socket(&self) -> PathBuf {
        self.root.join("holder.sock")
    }

    /// The snapfs control socket: the agent connects here.
    #[must_use]
    pub fn snapfs_socket(&self) -> PathBuf {
        self.root.join("snapfs.sock")
    }

    /// The agent's control socket: `hr` and the hook connect here.
    #[must_use]
    pub fn agent_socket(&self) -> PathBuf {
        self.root.join("agent.sock")
    }

    /// The snapfs mount point. Only the agent's user can enter it.
    #[must_use]
    pub fn snap_mount(&self) -> PathBuf {
        self.root.join("snap")
    }

    /// The directory of one snapshot: an overlay's lower.
    #[must_use]
    pub fn snapshot(&self, snapshot: &SnapshotId) -> PathBuf {
        snapshot.path(&self.snap_mount())
    }

    /// The hold mount of a worktree under removal.
    #[must_use]
    pub fn hold(&self, worktree: WorktreeId) -> PathBuf {
        self.root.join("hold").join(worktree.to_string())
    }

    /// The directory that holds every hold mount: listed at agent start
    /// to find removals whose reap was cut short.
    #[must_use]
    pub fn holds(&self) -> PathBuf {
        self.root.join("hold")
    }

    /// A private scratch mount point for the agent.
    #[must_use]
    pub fn private(&self, name: &str) -> PathBuf {
        self.root.join("private").join(name)
    }

    /// The volume attach instance: a random 64-bit number in 16 hex
    /// digits, drawn by the agent when it loads a volume and this file is
    /// absent. It lives as long as the volume stays attached to this
    /// boot: `hr detach` removes it, and so does a reboot. Every seen-set
    /// epoch is bound to it (`hr_track::judge::EpochBinding`).
    #[must_use]
    pub fn attach_instance(&self) -> PathBuf {
        self.root.join("attach")
    }

    /// What the agent's watch of the realtime clock has added to the
    /// clock offset it reports (`hyperrepod::clock`): a decimal number
    /// of nanoseconds. It lives and dies with the boot, like the attach
    /// instance, so that an agent restart reports the same offset as
    /// the agent before it.
    #[must_use]
    pub fn clock_steps(&self) -> PathBuf {
        self.root.join("clock-steps")
    }
}

/// Volume state: what cannot be rebuilt.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct VolumeLayout {
    /// `<volume>/.hyperrepo`.
    pub root: PathBuf,
}

impl VolumeLayout {
    /// The layout of the volume mounted or located at `volume`.
    #[must_use]
    pub fn of_volume(volume: &Path) -> VolumeLayout {
        VolumeLayout { root: volume.join(".hyperrepo") }
    }

    /// The volume's format version and id.
    #[must_use]
    pub fn volume_file(&self) -> PathBuf {
        self.root.join("VOLUME")
    }

    /// The common dir: one real, writable git directory per volume.
    #[must_use]
    pub fn common_dir(&self) -> PathBuf {
        self.root.join("repo.git")
    }

    /// The gitdir (admin directory) of one worktree.
    #[must_use]
    pub fn gitdir(&self, worktree: WorktreeId) -> PathBuf {
        self.common_dir().join("worktrees").join(worktree.to_string())
    }

    /// The directory that holds every worktree's own directory.
    #[must_use]
    pub fn worktrees(&self) -> PathBuf {
        self.root.join("wt")
    }

    /// One worktree's directory.
    #[must_use]
    pub fn worktree(&self, worktree: WorktreeId) -> PathBuf {
        self.worktrees().join(worktree.to_string())
    }

    /// One worktree's record.
    #[must_use]
    pub fn record(&self, worktree: WorktreeId) -> PathBuf {
        self.worktree(worktree).join("record")
    }

    /// One worktree's seen set.
    #[must_use]
    pub fn seen(&self, worktree: WorktreeId) -> PathBuf {
        self.worktree(worktree).join("seen")
    }

    /// One worktree's cookie file: touched before every walk; its change
    /// time is the stamp.
    #[must_use]
    pub fn cookie(&self, worktree: WorktreeId) -> PathBuf {
        self.worktree(worktree).join("cookie")
    }

    /// One worktree's overlay upper directory.
    #[must_use]
    pub fn upper(&self, worktree: WorktreeId) -> PathBuf {
        self.worktree(worktree).join("upper")
    }

    /// One worktree's overlay work directory.
    #[must_use]
    pub fn work(&self, worktree: WorktreeId) -> PathBuf {
        self.worktree(worktree).join("work")
    }
}

/// The mount path of a slot below the slot root (default `/hr/wt`).
#[must_use]
pub fn slot_path(slot_root: &Path, slot: Slot) -> PathBuf {
    slot.path(slot_root)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn paths_match_the_documented_tree() {
        let id: WorktreeId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
        let node = NodeLayout::new("/var/lib/hyperrepo");
        assert_eq!(node.trees(), Path::new("/var/lib/hyperrepo/store/trees"));
        assert_eq!(node.collisions(), Path::new("/var/lib/hyperrepo/store/collisions"));
        assert_eq!(
            node.templates(View { contract: 1, uid: 1000, gid: 1000 }),
            Path::new("/var/lib/hyperrepo/templates/v1-1000-1000")
        );
        assert_eq!(node.events("snapfs"), Path::new("/var/lib/hyperrepo/events/snapfs.jsonl"));
        let run = RunLayout::new("/run/hyperrepo");
        assert_eq!(run.agent_socket(), Path::new("/run/hyperrepo/agent.sock"));
        assert_eq!(run.hold(id), Path::new("/run/hyperrepo/hold/01ARZ3NDEKTSV4RRFFQ69G5FAV"));
        assert!(run.hold(id).starts_with(run.holds()));
        assert_eq!(run.attach_instance(), Path::new("/run/hyperrepo/attach"));
        assert!(
            node.templates(View { contract: 1, uid: 0, gid: 0 }).starts_with(node.templates_root())
        );
        let volume = VolumeLayout::of_volume(Path::new("/vol"));
        assert_eq!(
            volume.gitdir(id),
            Path::new("/vol/.hyperrepo/repo.git/worktrees/01ARZ3NDEKTSV4RRFFQ69G5FAV")
        );
        assert_eq!(
            volume.upper(id),
            Path::new("/vol/.hyperrepo/wt/01ARZ3NDEKTSV4RRFFQ69G5FAV/upper")
        );
        assert_eq!(slot_path(Path::new("/hr/wt"), Slot::new(7).unwrap()), Path::new("/hr/wt/s007"));
    }
}
