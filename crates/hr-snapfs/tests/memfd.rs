//! The node table in the memory it lives in on a node: the holder's
//! memfd, mapped by one snapfs after another (`hr_fuse::linux`). Linux
//! only; it needs no root.

#![cfg(target_os = "linux")]
// Helpers outside a test function unwrap too: a failed step of a test is
// a failed test.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use hr_common::View;
use hr_core::{InoKey, Oid, PathHash};
use hr_fuse::linux::{map_node_memfd, node_memfd};
use hr_snapfs::SnapfsError;
use hr_snapfs::node::{NewNode, NodeKind, NodeTable};
use hr_store::TreeStore;

const VIEW: View = View { contract: hr_core::STAT_CONTRACT_VERSION, uid: 1000, gid: 1001 };

/// A directory of commit `commit` at `dir/<n>`, issued in `table`.
fn issue(table: &NodeTable, trees: &hr_store::TreeSnapshot, snapshot: u32, n: u32) -> u64 {
    let path = PathHash::of_path(format!("dir/{n}").as_bytes());
    let key = InoKey::Dir { owner: VIEW.owner(), commit: Oid::from_bytes([1; 20]), path };
    let node = NewNode {
        key: &key,
        kind: NodeKind::Directory,
        lfs: false,
        view: VIEW,
        snapshot,
        tree: Oid::from_bytes([2; 20]),
        entry_index: 0,
        path_hash: path,
        parent: None,
    };
    table.lookup(&node, trees).unwrap()
}

#[test]
fn a_table_in_the_holders_memfd_is_adopted_by_the_next_mapping() {
    let dir = std::env::temp_dir().join(format!("hr-snapfs-memfd-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = TreeStore::open(&dir.join("trees")).unwrap();
    let trees = store.snapshot();
    // 8 MiB of address space: the header, 1,024 snapshot entries and
    // room for about 100,000 slots. The memfd starts empty.
    let reserve = 8 << 20;
    let fd = node_memfd(reserve).unwrap();
    let first = NodeTable::open(map_node_memfd(&fd, reserve).unwrap(), 3, 1024).unwrap();
    assert_eq!(first.reserve_bytes(), reserve);
    assert_eq!(first.table_bytes(), (512 + 1024 * 8) * 8);
    let snapshot =
        first.snapshot(VIEW, &Oid::from_bytes([1; 20]), &Oid::from_bytes([3; 20])).unwrap();
    // 50,000 nodes: 4 MB of slots, grown into the memfd as they come.
    let inos: Vec<u64> = (0..50_000).map(|n| issue(&first, &trees, snapshot, n)).collect();
    assert_eq!(first.len(), 50_000);
    let bytes = first.table_bytes();
    assert!(bytes >= 50_000 * 80 && bytes < reserve, "{bytes} bytes in use");
    for ino in inos.iter().step_by(3) {
        first.forget(*ino, 1);
    }
    let live = first.len();
    drop(first);

    // The next snapfs maps the same memfd: its size is the table's, and
    // every node the kernel holds resolves.
    let second = NodeTable::open(map_node_memfd(&fd, reserve).unwrap(), 3, 1024).unwrap();
    assert_eq!((second.len(), second.table_bytes(), second.session()), (live, bytes, 3));
    for (n, ino) in inos.iter().enumerate() {
        let node = second.get(*ino);
        assert_eq!(node.is_some(), n % 3 != 0, "node {n}");
        if let Some(node) = node {
            assert_eq!(node.path_hash, PathHash::of_path(format!("dir/{n}").as_bytes()));
            assert_eq!((node.view, node.commit), (VIEW, Oid::from_bytes([1; 20])));
        }
    }
    // Dead slots are reused before the memfd grows again.
    for n in 50_000..60_000 {
        issue(&second, &trees, snapshot, n);
    }
    assert_eq!((second.len(), second.table_bytes()), (live + 10_000, bytes));
    // The reservation is the limit: beyond it a new node is refused, and
    // the table keeps what it has.
    let mut n = 60_000;
    let refused = loop {
        let path = PathHash::of_path(format!("dir/{n}").as_bytes());
        let key = InoKey::Dir { owner: VIEW.owner(), commit: Oid::from_bytes([1; 20]), path };
        let node = NewNode {
            key: &key,
            kind: NodeKind::Directory,
            lfs: false,
            view: VIEW,
            snapshot,
            tree: Oid::from_bytes([2; 20]),
            entry_index: 0,
            path_hash: path,
            parent: None,
        };
        match second.lookup(&node, &trees) {
            Ok(_) => n += 1,
            Err(error) => break error,
        }
    };
    assert!(matches!(refused, SnapfsError::NodeTableFull(_)));
    let slots = (reserve - (512 + 1024 * 8) * 8) / 80;
    assert_eq!(second.len(), slots);
    assert_eq!(second.table_bytes(), reserve);
    assert!(second.get(inos[1]).is_some());
    // A table of another session is not this one's.
    assert!(NodeTable::open(map_node_memfd(&fd, reserve).unwrap(), 4, 1024).is_err());
    drop(second);
    drop(trees);
    drop(store);
    std::fs::remove_dir_all(&dir).unwrap();
}
