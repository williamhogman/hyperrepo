//! What the machine allows a test to do.
//!
//! A test that needs Linux, root, FUSE or a user namespace asks here and
//! returns early with a printed reason when the answer is no. Such a
//! test is platform-tagged: it only counts as run when it ran on the VM
//! (R-TEST-ON-THE-REAL-PLATFORM), and the gate checks that it did.
//!
//! ## Two kinds of root
//!
//! A mount suite runs as uid 0 in one of two places, and [`Namespace`]
//! says which:
//!
//! - **real root** (the rig): every uid and gid exists, the privileged
//!   tier is the one the machine gives, and a suite does exactly what it
//!   always did;
//! - **namespace root with one identity** (an unprivileged user namespace:
//!   `unshare -Urm`, no setuid helper): the user outside is uid 0 and
//!   gid 0 inside and no other owner exists. A `chown` to another id
//!   fails with `EINVAL`, `setgroups` is denied, and an overlay mounts
//!   only with the rootless options. A suite there uses the one owner
//!   ([`Namespace::owner`]) and the rootless tier, and a test of
//!   something only the privileged tier has prints `SKIPPED` with the
//!   reason ([`skip_in_one_identity`]).

use std::process::Command;

/// The privileges of the test process.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Privileges {
    /// The kernel is Linux.
    pub linux: bool,
    /// The effective uid is 0.
    pub root: bool,
    /// `/dev/fuse` exists.
    pub fuse: bool,
    /// An unprivileged user and mount namespace can be entered
    /// (`unshare -Urm true`). False on the rig, which sets
    /// `kernel.apparmor_restrict_unprivileged_userns=1`: the rootless
    /// tier is tested there through the confined helper of the prototype.
    pub user_namespace: bool,
    /// The user namespace the test process itself is in.
    pub namespace: Namespace,
}

/// The user namespace of the test process, as far as owners go: read
/// from `/proc/self/uid_map` and `/proc/self/gid_map`, never assumed
/// from the uid.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Namespace {
    /// Every uid and gid exists: the initial user namespace (the rig and
    /// every plain machine), or one that maps all of it. Also what is
    /// reported where the kernel has no such files.
    Initial,
    /// Exactly one uid and one gid are mapped: these, as seen inside.
    /// What `unshare -Ur` makes.
    OneIdentity {
        /// The one uid, 0 after `unshare -Ur`.
        uid: u32,
        /// The one gid.
        gid: u32,
    },
    /// Some other map: several ranges, as a setuid helper writes them.
    /// No suite runs in one yet.
    Partial,
}

impl Namespace {
    /// The namespace of this process.
    #[must_use]
    pub fn detect() -> Namespace {
        let read = |name: &str| std::fs::read_to_string(format!("/proc/self/{name}")).ok();
        match (read("uid_map"), read("gid_map")) {
            (Some(uids), Some(gids)) => Namespace::parse(&uids, &gids),
            _ => Namespace::Initial,
        }
    }

    /// The namespace two map files describe.
    #[must_use]
    pub fn parse(uid_map: &str, gid_map: &str) -> Namespace {
        // One line of `<inside> <outside> <count>`, as (inside, count).
        let only_range = |text: &str| {
            let mut lines = text.lines().filter(|line| !line.trim().is_empty());
            let mut fields = lines.next()?.split_ascii_whitespace();
            let inside = fields.next()?.parse::<u32>().ok()?;
            let count = fields.nth(1)?.parse::<u32>().ok()?;
            lines.next().is_none().then_some((inside, count))
        };
        match (only_range(uid_map), only_range(gid_map)) {
            (Some((0, u32::MAX)), Some((0, u32::MAX))) => Namespace::Initial,
            (Some((uid, 1)), Some((gid, 1))) => Namespace::OneIdentity { uid, gid },
            _ => Namespace::Partial,
        }
    }

    /// Whether exactly one owner exists here.
    #[must_use]
    pub fn one_identity(self) -> bool {
        matches!(self, Namespace::OneIdentity { .. })
    }

    /// The owner a test gives its files and views to: `wanted` where
    /// every owner exists, and the one owner there is in a namespace of
    /// one identity.
    #[must_use]
    pub fn owner(self, wanted: (u32, u32)) -> (u32, u32) {
        match self {
            Namespace::OneIdentity { uid, gid } => (uid, gid),
            Namespace::Initial | Namespace::Partial => wanted,
        }
    }
}

/// The owner a test uses for `wanted`: [`Namespace::owner`] of this
/// process's namespace.
#[must_use]
pub fn owner_here(wanted: (u32, u32)) -> (u32, u32) {
    Namespace::detect().owner(wanted)
}

/// The reason to print when a test asserts something only a machine
/// with every owner and the privileged tier has, and this process is in
/// a user namespace of one identity; `None` to run it.
#[must_use]
pub fn skip_in_one_identity(what: &str) -> Option<String> {
    Namespace::detect().one_identity().then(|| {
        format!(
            "SKIPPED: needs {what}, which a user namespace of one identity does not have; \
             it runs on the privileged rig"
        )
    })
}

/// The reason to print when a test asserts something that is true only
/// in a user namespace of one identity (an unprivileged one-identity user namespace),
/// and this process is not in one; `None` to run it.
#[must_use]
pub fn skip_unless_one_identity(what: &str) -> Option<String> {
    (!Namespace::detect().one_identity()).then(|| {
        format!(
            "SKIPPED: {what} is true only in a user namespace of one identity; \
             run it inside `unshare -Urm` (rootless user-namespace test mode)"
        )
    })
}

impl Privileges {
    /// Detect, once per call, with two short subprocesses at most.
    #[must_use]
    pub fn detect() -> Privileges {
        let linux = cfg!(target_os = "linux");
        let output = |program: &str, args: &[&str]| {
            Command::new(program).args(args).output().ok().filter(|output| output.status.success())
        };
        let root = output("id", &["-u"]).is_some_and(|output| output.stdout.trim_ascii() == b"0");
        Privileges {
            linux,
            root,
            fuse: linux && std::path::Path::new("/dev/fuse").exists(),
            user_namespace: linux && output("unshare", &["-Urm", "true"]).is_some(),
            namespace: Namespace::detect(),
        }
    }

    /// Whether this process is root of a user namespace of one identity:
    /// it can mount FUSE and an overlay with the rootless options, and
    /// it can name one owner.
    #[must_use]
    pub fn namespace_root(&self) -> bool {
        self.linux && self.root && self.namespace.one_identity()
    }

    /// Whether a suite that mounts can run here: Linux, uid 0 and
    /// `/dev/fuse`. On real root that is the privileged tier. As
    /// namespace root ([`Privileges::namespace_root`]) the same suites
    /// run in the rootless tier with the one owner.
    #[must_use]
    pub fn privileged_tier(&self) -> bool {
        self.linux && self.root && self.fuse
    }

    /// Whether the rootless tier can be tested here without a helper.
    #[must_use]
    pub fn rootless_tier(&self) -> bool {
        self.linux && self.fuse && self.user_namespace
    }
}

/// The reason to print when a test is skipped, or `None` to run it.
#[must_use]
pub fn skip_unless(needed: bool, what: &str) -> Option<String> {
    (!needed).then(|| format!("SKIPPED: needs {what}; run it on the Linux VM"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detection_is_consistent() {
        let found = Privileges::detect();
        assert_eq!(found.linux, cfg!(target_os = "linux"));
        if !found.linux {
            assert!(!found.fuse && !found.user_namespace && !found.privileged_tier());
        }
        assert!(skip_unless(true, "root").is_none());
        assert!(skip_unless(false, "root").unwrap().contains("needs root"));
        assert_eq!(found.namespace, Namespace::detect());
        // Exactly one of the two skips applies anywhere.
        assert_ne!(
            skip_in_one_identity("two owners").is_some(),
            skip_unless_one_identity("one owner").is_some()
        );
    }

    #[test]
    fn the_namespace_is_read_from_the_maps() {
        let initial = "         0          0 4294967295\n";
        assert_eq!(Namespace::parse(initial, initial), Namespace::Initial);
        // `unshare -Urm` as uid 1000, gid 1000.
        let one = Namespace::parse("         0       1000          1\n", "0 1000 1\n");
        assert_eq!(one, Namespace::OneIdentity { uid: 0, gid: 0 });
        assert!(one.one_identity());
        // The one owner stands in for any owner a test wants; elsewhere
        // the test gets what it asked for.
        assert_eq!(one.owner((1000, 1001)), (0, 0));
        assert_eq!(Namespace::Initial.owner((1000, 1001)), (1000, 1001));
        // A map of several ranges, an empty one and damage are none of
        // the two.
        for (uids, gids) in [
            ("0 1000 1\n1 100000 65536\n", "0 1000 1\n"),
            ("", ""),
            ("0 0 x\n", "0 0 1\n"),
            ("0 1000 2\n", "0 1000 1\n"),
        ] {
            let found = Namespace::parse(uids, gids);
            assert_eq!(found, Namespace::Partial, "{uids:?} {gids:?}");
            assert!(!found.one_identity());
            assert_eq!(found.owner((7, 8)), (7, 8));
        }
    }
}
