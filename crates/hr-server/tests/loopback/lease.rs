//! Leases: durable grants, the lease ref in the mirror, and a leased
//! commit that outlives its branch.

use std::time::Duration;

use hr_common::error::{Classify, ErrorKind};
use hr_core::Oid;
use hr_proto::v1::{IngestState, LeaseState};
use hr_server::lease::{Leases, MAX_LEASE};
use hr_server::mirror::{LEASE_REF_PREFIX, Mirror};

use crate::support::{Rig, oid_of};

/// Bytes of the lease table's header (`hr_common::durable`).
const HEADER: usize = 32;

/// Bytes of the record of one grant to `node`, as `hr_server::lease`
/// lays it out: the record log's length and checksum around the commit,
/// the instant and the node's name.
fn record_len(node: &str) -> usize {
    4 + 20 + 8 + node.len() + 8
}

fn unix_now() -> u64 {
    std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
}

#[test]
fn a_leased_commit_outlives_its_branch_and_the_server() {
    let rig = Rig::new(51, 16, 3);
    let up = &rig.upstream;
    up.git(&["checkout", "-q", "-b", "doomed"]);
    let doomed = up.commit_file("doomed/work.txt", b"work\n", "work on a doomed branch");
    up.git(&["checkout", "-q", "main"]);
    let absent = Oid::from_bytes([0x5a; 20]);
    let lease_ref = format!("{LEASE_REF_PREFIX}{doomed}");
    let lease_refs =
        || rig.mirror_git(&["for-each-ref", "--format=%(refname) %(objectname)", "refs/hyperrepo"]);

    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    assert_eq!(
        running.resolve(&["refs/heads/doomed"], &[], false).items[0].state,
        IngestState::Pending as i32
    );
    let before = unix_now();
    let grants = running.try_lease("node-a", &[doomed, absent], 3600).unwrap().grants;
    let after = unix_now();
    assert_eq!(grants.len(), 2);
    assert_eq!(oid_of(&grants[0].commit), doomed);
    assert_eq!(grants[0].state, LeaseState::Granted as i32);
    assert!((before + 3600..=after + 3600).contains(&grants[0].kept_until_unix_secs));
    assert_eq!(oid_of(&grants[1].commit), absent);
    assert_eq!(grants[1].state, LeaseState::UnknownCommit as i32);
    assert_eq!(grants[1].kept_until_unix_secs, 0);
    // The grant is on disk and the commit is pinned in the mirror.
    assert_eq!(lease_refs(), format!("{lease_ref} {doomed}"));

    // No lease runs longer than the maximum, asked for or not.
    for asked in [0, 30 * 24 * 3600] {
        let grant = running.try_lease("node-b", &[doomed], asked).unwrap().grants.remove(0);
        let longest = unix_now() + MAX_LEASE.as_secs();
        assert!((longest - 5..=longest).contains(&grant.kept_until_unix_secs), "asked {asked}");
    }

    // Upstream deletes the branch. The next fetch prunes it from the
    // mirror; the lease ref, outside every fetch refspec, stays.
    up.git(&["branch", "-D", "doomed"]);
    running.poll();
    assert_eq!(rig.mirror_git(&["for-each-ref", "refs/heads/doomed"]), "");
    assert_eq!(lease_refs(), format!("{lease_ref} {doomed}"));
    assert_eq!(
        running.resolve(&["refs/heads/doomed"], &[], false).items[0].state,
        IngestState::Unknown as i32
    );
    // The commit is still served: a worktree on it attaches elsewhere.
    let item = running.resolve(&[], &[doomed], true).items.remove(0);
    assert_eq!(item.state, IngestState::Ingested as i32);
    assert_eq!(oid_of(&item.root_tree), up.tree_of(&doomed));
    // And a node mirror can still fetch its history from the mirror.
    let node = rig.scratch().join("node-mirror.git");
    up.git(&["init", "-q", "--bare", node.to_str().unwrap()]);
    let mirror = rig.state_dir().join("mirror.git");
    up.git(&[
        "--git-dir",
        node.to_str().unwrap(),
        "fetch",
        "-q",
        mirror.to_str().unwrap(),
        "+refs/heads/*:refs/remotes/origin/*",
        &format!("+{LEASE_REF_PREFIX}*:{LEASE_REF_PREFIX}*"),
    ]);
    let fetched =
        up.git(&["--git-dir", node.to_str().unwrap(), "cat-file", "-t", &doomed.to_string()]);
    assert_eq!(fetched, "commit");
    running.stop();

    // A crash while a grant was appended: the tail is dropped, and the
    // grants that were answered are all there.
    let table = rig.state_dir().join("leases");
    let mut bytes = std::fs::read(&table).unwrap();
    let whole = bytes.len();
    // One grant to node-a and two to node-b, which are one record when
    // both fell into one second. The names have one length.
    let records = (whole - HEADER) / record_len("node-a");
    assert_eq!(whole, HEADER + records * record_len("node-a"));
    assert!((2..=3).contains(&records), "{records} records");
    bytes.extend_from_slice(&[0x11; 50]);
    std::fs::write(&table, &bytes).unwrap();
    let running = rig.start(&["refs/heads/main"]);
    assert_eq!(std::fs::metadata(&table).unwrap().len(), whole as u64);
    let leases = running.server().leases();
    // A sweep keeps what is leased and drops what ran out: the grants
    // read back from the file are what decides.
    assert_eq!(leases.sweep(unix_now()).unwrap(), 0);
    assert_eq!(lease_refs(), format!("{lease_ref} {doomed}"));
    let long_after = unix_now() + MAX_LEASE.as_secs() + 1;
    assert_eq!(leases.sweep(long_after).unwrap(), 1);
    assert_eq!(lease_refs(), "");
}

#[test]
fn the_table_stays_small_and_refuses_damage() {
    let rig = Rig::new(52, 12, 2);
    let up = &rig.upstream;
    let mirror = Mirror::new(&rig.scratch().join("mirror.git"), up.dir.to_str().unwrap());
    mirror.fetch().unwrap();
    let chain = up.first_parents("main");
    let path = rig.scratch().join("leases");
    let leases = Leases::open(&path, &mirror).unwrap();
    let hour = Duration::from_secs(3600);

    // Hourly renewals of two nodes for a week: dead records are
    // rewritten away, the file does not grow with time.
    let start = 1_800_000_000u64;
    for renewal in 0..168u64 {
        for node in ["node-a", "node-b"] {
            let kept = leases.grant(node, &chain, hour, start + renewal * 3600).unwrap();
            assert_eq!(kept, vec![Some(start + renewal * 3600 + 3600); chain.len()]);
        }
    }
    let live = 2 * chain.len() as u64;
    // Both names have the same length, so every record has.
    let table_len = usize::try_from(std::fs::metadata(&path).unwrap().len()).unwrap();
    assert_eq!((table_len - HEADER) % record_len("node-a"), 0);
    let records = ((table_len - HEADER) / record_len("node-a")) as u64;
    assert!(records <= 2 * live + 16 + live, "{records} records for {live} leases");
    // A renewal that changes nothing writes nothing.
    let size = std::fs::metadata(&path).unwrap().len();
    let last = start + 167 * 3600;
    leases.grant("node-a", &chain, hour, last).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), size);
    drop(leases);

    // What was granted last is what a restart reads: one second before
    // the leases run out a sweep drops none of them.
    let leases = Leases::open(&path, &mirror).unwrap();
    assert_eq!(leases.sweep(last + 3599).unwrap(), 0);
    // One ref per leased commit, however many nodes lease it.
    let mut pinned = mirror.lease_refs().unwrap();
    pinned.sort_unstable();
    let mut leased = chain.clone();
    leased.sort_unstable();
    assert_eq!(pinned, leased);
    drop(leases);

    // A damaged record that is not the last is refused: the table is
    // never read around a hole.
    let mut bytes = std::fs::read(&path).unwrap();
    bytes[HEADER + 30] ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    let error = Leases::open(&path, &mirror).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Corrupt);
    // A damaged last record is a torn append: dropped.
    bytes[HEADER + 30] ^= 1;
    let end = bytes.len();
    bytes[end - 1] ^= 1;
    std::fs::write(&path, &bytes).unwrap();
    let leases = Leases::open(&path, &mirror).unwrap();
    assert_eq!(std::fs::metadata(&path).unwrap().len(), (end - record_len("node-b")) as u64);
    // At the second the leases run out, a sweep drops every one. The
    // record that was torn was one of two nodes' grants for a commit.
    assert_eq!(leases.sweep(last + 3600).unwrap(), chain.len());
    assert!(mirror.lease_refs().unwrap().is_empty());
}

#[test]
fn lease_refs_survive_a_pruning_fetch() {
    let rig = Rig::new(53, 12, 2);
    let up = &rig.upstream;
    let mirror = Mirror::new(&rig.scratch().join("mirror.git"), up.dir.to_str().unwrap());
    // The first fetch moves every branch and tag of the mirror.
    let moved = mirror.fetch().unwrap();
    let listed = up.git(&[
        "--git-dir",
        mirror.path().to_str().unwrap(),
        "for-each-ref",
        "refs/heads",
        "refs/tags",
    ]);
    assert_eq!(moved, listed.lines().count());
    assert!(mirror.refs().unwrap().iter().any(|(name, _)| name == "refs/heads/main"));
    assert_eq!(mirror.fetch().unwrap(), 0, "a second fetch moves nothing");
    let side = up.rev("feature/ff");
    assert!(mirror.refs().unwrap().contains(&("refs/heads/feature/ff".to_owned(), side)));
    // Whether some ref of the mirror reaches the commit, by stock git.
    // (`Mirror::is_reachable` asked the same question with the same
    // command; the server no longer asks it, so the test does.)
    let reachable = || {
        let contains = format!("--contains={side}");
        let mirror = mirror.path().to_str().unwrap();
        !up.git(&["--git-dir", mirror, "for-each-ref", "--count=1", &contains]).is_empty()
    };
    mirror.set_lease_refs(&[(side, true)]).unwrap();
    assert_eq!(mirror.lease_refs().unwrap(), [side]);
    assert!(reachable());

    up.git(&["branch", "-D", "feature/ff"]);
    // One ref moved: the deleted branch, which the mirror no longer
    // has (the names are read from the mirror, not from the fetch).
    assert_eq!(mirror.fetch().unwrap(), 1);
    // The branch is gone, the lease ref and the commit are not.
    assert!(!mirror.refs().unwrap().iter().any(|(name, _)| name == "refs/heads/feature/ff"));
    assert_eq!(mirror.lease_refs().unwrap(), [side]);
    assert_eq!(mirror.commits_present(&[side, Oid::from_bytes([9; 20])]).unwrap(), [true, false]);
    assert!(reachable());

    // Without the lease ref nothing reaches the commit any more.
    mirror.set_lease_refs(&[(side, false)]).unwrap();
    assert!(mirror.lease_refs().unwrap().is_empty());
    assert!(!reachable());
    // Removing a lease ref that is not there is not an error.
    mirror.set_lease_refs(&[(side, false)]).unwrap();
}
