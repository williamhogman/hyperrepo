//! The uids and gids a process can name: the map of its user namespace.
//!
//! On real root every id exists. In a user namespace only the mapped ids
//! do: a `chown` to any other fails with `EINVAL`, and a file of any
//! other reads as the overflow id (65534). The rootless tier of a rootless user namespace
//! runs in a namespace with exactly ONE mapped pair (`unshare -Urm`, no
//! setuid helper): the user outside is uid 0 and gid 0 inside, and no
//! other owner exists [measured: Linux 6.12, 2026-11-21,
//! rootless user-namespace probes].
//!
//! Whoever carries an owner (a view, the repository's owner in the
//! configuration) asks here whether the owner exists, and refuses when
//! it does not, before anything is written (R-ENG-FAIL-CLOSED). The map
//! is read from `/proc/self/uid_map` and `/proc/self/gid_map`, never
//! assumed from the uid (R-ENG-PROBE-DONT-ASSUME). A map that is there
//! and cannot be read or understood maps nothing: every owner is then
//! refused, none is guessed.

use std::sync::OnceLock;

/// The number of ids of the initial user namespace: every `u32` but the
/// last, which the kernel keeps as "no id".
const EVERY_ID: u32 = u32::MAX;

/// The ids a user namespace maps, as seen from inside it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct IdMap {
    /// Ranges of uids: the first id inside and the count.
    uids: Vec<(u32, u32)>,
    /// Ranges of gids, likewise.
    gids: Vec<(u32, u32)>,
}

impl IdMap {
    /// The map of the initial user namespace: every id exists.
    #[must_use]
    pub fn all() -> IdMap {
        IdMap { uids: vec![(0, EVERY_ID)], gids: vec![(0, EVERY_ID)] }
    }

    /// A map of exactly one pair: what `unshare -Ur` gives.
    #[must_use]
    pub fn one(uid: u32, gid: u32) -> IdMap {
        IdMap { uids: vec![(uid, 1)], gids: vec![(gid, 1)] }
    }

    /// Parse the text of `uid_map` and `gid_map`: lines of
    /// `<inside> <outside> <count>`. `None` when a line is not that.
    #[must_use]
    pub fn parse(uid_map: &str, gid_map: &str) -> Option<IdMap> {
        let ranges = |text: &str| {
            text.lines()
                .filter(|line| !line.trim().is_empty())
                .map(|line| {
                    let mut fields = line.split_ascii_whitespace();
                    let inside = fields.next()?.parse::<u32>().ok()?;
                    let _outside = fields.next()?.parse::<u32>().ok()?;
                    let count = fields.next()?.parse::<u32>().ok()?;
                    fields.next().is_none().then_some((inside, count))
                })
                .collect::<Option<Vec<(u32, u32)>>>()
        };
        Some(IdMap { uids: ranges(uid_map)?, gids: ranges(gid_map)? })
    }

    /// A map of nothing: no owner exists. What a map that cannot be
    /// read is taken for, so that every owner is refused.
    #[must_use]
    pub fn none() -> IdMap {
        IdMap { uids: Vec::new(), gids: Vec::new() }
    }

    /// The map of this process, read once ([`IdMap::from_reads`]).
    #[must_use]
    pub fn of_process() -> &'static IdMap {
        static MAP: OnceLock<IdMap> = OnceLock::new();
        MAP.get_or_init(|| {
            let read = |name: &str| std::fs::read_to_string(format!("/proc/self/{name}"));
            IdMap::from_reads(read("uid_map"), read("gid_map"))
        })
    }

    /// The map that two reads of `uid_map` and `gid_map` describe.
    ///
    /// Where neither file exists the kernel has no user namespaces (not
    /// Linux, or Linux built without them): there is one namespace and
    /// every id exists. A file that is there and cannot be read, or
    /// whose text is not a map, describes a namespace this process
    /// knows nothing about: no id is taken to exist, so every owner is
    /// refused instead of guessed (R-ENG-FAIL-CLOSED).
    #[must_use]
    pub fn from_reads(uid_map: std::io::Result<String>, gid_map: std::io::Result<String>) -> IdMap {
        use std::io::ErrorKind::NotFound;
        match (uid_map, gid_map) {
            (Ok(uids), Ok(gids)) => IdMap::parse(&uids, &gids).unwrap_or_else(IdMap::none),
            (Err(uids), Err(gids)) if uids.kind() == NotFound && gids.kind() == NotFound => {
                IdMap::all()
            }
            _ => IdMap::none(),
        }
    }

    /// Whether every id exists: the initial user namespace, or one that
    /// maps all of it.
    #[must_use]
    pub fn is_all(&self) -> bool {
        self.uids == [(0, EVERY_ID)] && self.gids == [(0, EVERY_ID)]
    }

    /// Whether an owner exists here: both its uid and its gid are mapped.
    #[must_use]
    pub fn maps(&self, uid: u32, gid: u32) -> bool {
        let within = |ranges: &[(u32, u32)], id: u32| {
            ranges.iter().any(|(first, count)| id >= *first && id - *first < *count)
        };
        within(&self.uids, uid) && within(&self.gids, gid)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_initial_namespace_maps_every_owner() {
        let map = IdMap::parse("         0          0 4294967295\n", "0 0 4294967295\n").unwrap();
        assert_eq!(map, IdMap::all());
        assert!(map.is_all());
        for (uid, gid) in [(0, 0), (1000, 1001), (65534, 65534), (u32::MAX - 1, 7)] {
            assert!(map.maps(uid, gid), "{uid}:{gid}");
        }
    }

    #[test]
    fn a_namespace_of_one_identity_maps_that_owner_and_no_other() {
        // What `unshare -Urm` writes for uid 1000, gid 1000 outside.
        let map = IdMap::parse("         0       1000          1\n", "0 1000 1\n").unwrap();
        assert_eq!(map, IdMap::one(0, 0));
        assert!(!map.is_all());
        assert!(map.maps(0, 0));
        for (uid, gid) in [(1000, 1000), (0, 1000), (1000, 0), (65534, 65534), (1, 0)] {
            assert!(!map.maps(uid, gid), "{uid}:{gid}");
        }
    }

    #[test]
    fn several_ranges_are_each_a_range_and_damage_is_no_map() {
        // A namespace made with a setuid helper: the user and a
        // subordinate range.
        let map = IdMap::parse("0 1000 1\n1 100000 65536\n", "0 1000 1\n1 100000 65536\n").unwrap();
        assert!(!map.is_all());
        assert!(map.maps(0, 0) && map.maps(65536, 1) && !map.maps(65537, 0));
        // An empty map (a namespace whose map is not written yet) maps
        // nothing.
        let empty = IdMap::parse("", "").unwrap();
        assert!(!empty.is_all() && !empty.maps(0, 0));
        for damaged in ["0 0", "0 0 x", "0 0 1 2", "-1 0 1"] {
            assert_eq!(IdMap::parse(damaged, "0 0 1"), None, "{damaged:?}");
            assert_eq!(IdMap::parse("0 0 1", damaged), None, "{damaged:?}");
        }
        // The map of this very process parses, whatever it is.
        let own = IdMap::of_process();
        assert!(own.is_all() || !own.maps(u32::MAX - 1, u32::MAX - 1));
    }

    #[test]
    fn a_map_that_cannot_be_read_maps_nothing_and_a_kernel_without_maps_maps_all() {
        use std::io::{Error, ErrorKind};
        let text = |map: &str| Ok(map.to_owned());
        let absent = || Err(Error::from(ErrorKind::NotFound));
        let denied = || Err(Error::from(ErrorKind::PermissionDenied));
        // What was read is what counts.
        assert_eq!(IdMap::from_reads(text("0 1000 1\n"), text("0 1000 1\n")), IdMap::one(0, 0));
        assert!(IdMap::from_reads(text("0 0 4294967295\n"), text("0 0 4294967295\n")).is_all());
        // No such files at all: a kernel without user namespaces.
        assert!(IdMap::from_reads(absent(), absent()).is_all());
        // Everything else is a namespace nobody could read: no owner
        // exists, so each one is refused.
        for unknown in [
            IdMap::from_reads(denied(), denied()),
            IdMap::from_reads(text("0 0 4294967295\n"), denied()),
            IdMap::from_reads(absent(), text("0 0 4294967295\n")),
            IdMap::from_reads(text("0 0 4294967295\n"), absent()),
            IdMap::from_reads(text("0 0 x\n"), text("0 0 4294967295\n")),
            IdMap::from_reads(text("garbage"), text("garbage")),
        ] {
            assert_eq!(unknown, IdMap::none());
            assert!(!unknown.is_all());
            for (uid, gid) in [(0, 0), (1000, 1000), (65534, 65534)] {
                assert!(!unknown.maps(uid, gid), "{uid}:{gid}");
            }
        }
    }
}
