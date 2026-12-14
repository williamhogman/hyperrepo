//! Independent review harness (correctness and durability lens).
//!
//! Written by a reviewer, not by the crate's builder, and sharing no helper
//! with the builder's tests: ids are computed here with the hash crates.
//! The first three tests are the review's findings: each asserted the
//! behaviour the crate documents and failed until the defect was
//! repaired. They are kept, under names that state the rule, as the
//! regression tests of those repairs. The others are probes that passed
//! from the start and are kept as regression cover.

// A review harness: demonstrations, not product code. Test helpers outside
// `#[test]` functions may unwrap and panic, and style lints are off.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::semicolon_if_nothing_returned,
    clippy::collapsible_if,
    clippy::useless_vec,
    clippy::needless_pass_by_value,
    clippy::type_complexity,
    clippy::too_many_lines
)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};

use hr_core::{ContentId, Mode, Oid, Sha256, TreeEntryRef, tree_order_cmp};
use hr_store::{BlobStore, CompactOptions, Frame, StoreError, TreeStore};
use sha1::{Digest, Sha1};

// ---------------------------------------------------------------- helpers

struct Tmp(PathBuf);

impl Tmp {
    fn new(label: &str) -> Tmp {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let n = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("hr-store-review-{}-{n}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Tmp(path)
    }
    fn join(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// xorshift: deterministic, seeded, no dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n as u64)).unwrap()
    }
    fn bytes(&mut self, len: usize) -> Vec<u8> {
        (0..len).map(|_| self.next().to_le_bytes()[3]).collect()
    }
}

fn blob_oid(content: &[u8]) -> Oid {
    let mut h = Sha1::new();
    h.update(format!("blob {}\0", content.len()));
    h.update(content);
    Oid::from_bytes(h.finalize().into())
}

fn lfs_id(content: &[u8]) -> Sha256 {
    Sha256::from_bytes(<sha2::Sha256 as sha2::Digest>::digest(content).into())
}

#[derive(Clone, Debug, PartialEq, Eq)]
struct E {
    name: Vec<u8>,
    mode: Mode,
    oid: Oid,
    size: u64,
    lfs: Option<Sha256>,
}

impl E {
    fn file(name: &[u8], size: u64) -> E {
        E { name: name.to_vec(), mode: Mode::Regular, oid: blob_oid(name), size, lfs: None }
    }
    fn tree(name: &[u8]) -> E {
        E { name: name.to_vec(), mode: Mode::Tree, oid: blob_oid(name), size: 0, lfs: None }
    }
    fn as_ref(&self) -> TreeEntryRef<'_> {
        TreeEntryRef::new(&self.name, self.mode, self.oid, self.size, self.lfs).unwrap()
    }
}

fn sort_tree(entries: &mut [E]) {
    entries.sort_by(|a, b| tree_order_cmp(&a.name, a.mode, &b.name, b.mode));
}

/// The oid stock git gives a tree with these entries (already sorted).
fn tree_oid(entries: &[E]) -> Oid {
    let mut body = Vec::new();
    for e in entries {
        body.extend_from_slice(format!("{:o} ", e.mode.as_u32()).as_bytes());
        body.extend_from_slice(&e.name);
        body.push(0);
        body.extend_from_slice(e.oid.as_bytes());
    }
    let mut h = Sha1::new();
    h.update(format!("tree {}\0", body.len()));
    h.update(&body);
    Oid::from_bytes(h.finalize().into())
}

fn add_tree(store: &TreeStore, entries: &[E]) -> Oid {
    let oid = tree_oid(entries);
    let mut batch = store.batch().unwrap();
    batch.add_entries(&oid, entries.iter().map(E::as_ref)).unwrap();
    batch.commit().unwrap();
    oid
}

fn check_tree(store: &TreeStore, oid: &Oid, entries: &[E]) -> Result<(), StoreError> {
    let snap = store.snapshot();
    let view = snap.get(oid)?;
    assert_eq!(view.len(), entries.len(), "entry count of {oid}");
    for (got, want) in view.iter().zip(entries) {
        let got = got.unwrap();
        assert_eq!(got.name(), &want.name[..]);
        assert_eq!(got.mode(), want.mode);
        assert_eq!(got.oid(), &want.oid);
        assert_eq!(got.size(), want.size);
        assert_eq!(got.lfs().copied(), want.lfs);
    }
    Ok(())
}

fn files(dir: &Path) -> BTreeMap<String, Vec<u8>> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap())
        .filter(|e| e.file_name() != "LOCK")
        .map(|e| (e.file_name().into_string().unwrap(), std::fs::read(e.path()).unwrap()))
        .collect()
}

fn materialize(root: &Tmp, files: &BTreeMap<&String, &Vec<u8>>) -> PathBuf {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let dir = root.join(&format!("state-{}", NEXT.fetch_add(1, Ordering::Relaxed)));
    std::fs::create_dir_all(&dir).unwrap();
    for (name, bytes) in files {
        std::fs::write(dir.join(name), bytes).unwrap();
    }
    dir
}

fn flip(path: &Path, at: usize, mask: u8) {
    let mut bytes = std::fs::read(path).unwrap();
    bytes[at] ^= mask;
    std::fs::write(path, bytes).unwrap();
}

/// A blob workload with raw, compressed, empty and LFS content.
fn blob_set(rng: &mut Rng, count: usize) -> Vec<(ContentId, Vec<u8>)> {
    let mut out = Vec::new();
    for i in 0..count {
        let (short, long) = (rng.below(200), 65 + rng.below(3000));
        let content = match i % 4 {
            0 => rng.bytes(short),
            1 => format!("line {i} of repetitive text\n").repeat(1 + rng.below(300)).into_bytes(),
            2 => rng.bytes(long),
            _ => format!("lfs object {i}\n").repeat(1 + rng.below(50)).into_bytes(),
        };
        let id = if i % 4 == 3 {
            ContentId::Lfs(lfs_id(&content))
        } else {
            ContentId::Blob(blob_oid(&content))
        };
        out.push((id, content));
    }
    out.push((ContentId::Blob(blob_oid(b"")), Vec::new()));
    out.push((ContentId::Lfs(lfs_id(b"")), Vec::new()));
    out
}

fn add_blobs(store: &BlobStore, blobs: &[(ContentId, Vec<u8>)]) {
    let mut batch = store.batch().unwrap();
    for (id, content) in blobs {
        batch.add(id, content).unwrap();
    }
    batch.commit().unwrap();
}

/// Every blob reads back exactly; panics with the id otherwise.
fn assert_all_blobs(store: &BlobStore, blobs: &[(ContentId, Vec<u8>)], what: &str) {
    let mut out = Vec::new();
    for (id, content) in blobs {
        match store.get(id, &mut out) {
            Ok(()) => assert_eq!(&out, content, "{what}: wrong content for {id:?}"),
            Err(error) => panic!("{what}: acknowledged blob {id:?} lost: {error}"),
        }
    }
}

// ------------------------------------------------- findings (expected red)

/// FORMAT.md: "readers fall through from the damaged copy to the intact
/// one. The next compaction keeps the intact copy." Tree compaction copies
/// record bytes without checking them and keeps the copy from the newest
/// run, so when the newest copy is the damaged one, compaction deletes the
/// only intact copy: a readable tree becomes unreadable.
/// Review finding (repaired): compaction copied the newest copy of a tree
/// unchecked and removed the runs it merged, so a damaged newer copy
/// replaced the only intact one. It now keeps the newest copy that passes
/// its checksum.
#[test]
fn tree_compaction_keeps_the_intact_copy_of_a_tree_held_twice() {
    let tmp = Tmp::new("tree-compact-damaged");
    let dir = tmp.join("trees");
    let entries = vec![E::file(b"a.txt", 3), E::file(b"b.txt", 4)];
    let oid = tree_oid(&entries);
    {
        let store = TreeStore::open(&dir).unwrap();
        // The same tree lands in two runs: two batches filled side by side,
        // which the API allows ("several batches can be filled at once").
        let mut one = store.batch().unwrap();
        let mut two = store.batch().unwrap();
        assert!(one.add_entries(&oid, entries.iter().map(E::as_ref)).unwrap());
        assert!(two.add_entries(&oid, entries.iter().map(E::as_ref)).unwrap());
        one.commit().unwrap();
        two.commit().unwrap();
        assert_eq!(store.stats().runs, 2);
    }
    // One flipped bit inside the record of the NEWER run (run 2). A run
    // with one record is header 64 + fanout 1032 + index 32, then the record.
    flip(&dir.join("0000000002.run"), 64 + 1032 + 32 + 45, 0x10);

    let store = TreeStore::open(&dir).unwrap();
    assert!(store.recovery().is_clean(), "record damage is not file damage");
    check_tree(&store, &oid, &entries).expect("before compaction the intact copy in run 1 is read");
    let compaction = store.compact_all().unwrap();
    check_tree(&store, &oid, &entries)
        .expect("after compaction the tree must still be readable: an intact copy existed");
    // The fallback is visible: one copy was dropped as damaged, none lost.
    assert_eq!(
        (compaction.records, compaction.dropped_damaged, compaction.lost_trees),
        (1, 1, 0),
        "{compaction:?}"
    );
    assert_eq!(compaction.dropped_duplicates, 0);
    assert_eq!(store.snapshot().verify().unwrap(), 1);
    drop(store);
    let store = TreeStore::open(&dir).unwrap();
    check_tree(&store, &oid, &entries).expect("and after a reopen");
}

/// The other side of the same repair: when every copy of a tree is
/// damaged, compaction drops the record and says so. The tree then reads
/// as missing, never as another tree's entries, and inserting it again
/// repairs it.
#[test]
fn tree_compaction_reports_a_tree_whose_every_copy_is_damaged() {
    let tmp = Tmp::new("tree-compact-lost");
    let dir = tmp.join("trees");
    let damaged = vec![E::file(b"a.txt", 3), E::file(b"b.txt", 4)];
    let healthy = vec![E::file(b"c.txt", 5)];
    let oid = tree_oid(&damaged);
    let healthy_oid = tree_oid(&healthy);
    {
        let store = TreeStore::open(&dir).unwrap();
        add_tree(&store, &damaged);
        add_tree(&store, &healthy);
        assert_eq!(store.stats().runs, 2);
    }
    flip(&dir.join("0000000001.run"), 64 + 1032 + 32 + 45, 0x10);

    let store = TreeStore::open(&dir).unwrap();
    assert!(matches!(store.snapshot().get(&oid), Err(StoreError::CorruptRecord { .. })));
    let compaction = store.compact_all().unwrap();
    assert_eq!(
        (compaction.records, compaction.dropped_damaged, compaction.lost_trees),
        (1, 1, 1),
        "{compaction:?}"
    );
    assert!(store.snapshot().get(&oid).unwrap_err().is_missing());
    check_tree(&store, &healthy_oid, &healthy).unwrap();
    // Inserting the tree again is the repair.
    assert_eq!(add_tree(&store, &damaged), oid);
    check_tree(&store, &oid, &damaged).unwrap();
}

/// TreeBatch::add documents: "A record that differs from the one already
/// held for the tree is refused (StoreError::Conflict)" and FORMAT.md relies
/// on it ("equal keys have equal content"). The check runs at add time
/// against the snapshot of that moment only, so two batches open at once
/// both commit different records for one tree oid.
///
/// Review finding (repaired): the commit now compares its records with
/// whatever was published since the batch was started, under the publish
/// lock, and publishes nothing when one differs.
#[test]
fn a_second_open_batch_cannot_commit_a_different_record_for_a_tree() {
    let tmp = Tmp::new("tree-conflict");
    let store = TreeStore::open(&tmp.join("trees")).unwrap();
    // Sizes are "the supplier's word": same git tree, two different records.
    let small = vec![E::file(b"f", 5)];
    let large = vec![E { size: 7, ..small[0].clone() }];
    let oid = tree_oid(&small);
    assert_eq!(oid, tree_oid(&large));

    let mut one = store.batch().unwrap();
    let mut two = store.batch().unwrap();
    assert!(one.add_entries(&oid, small.iter().map(E::as_ref)).unwrap());
    let second = two.add_entries(&oid, large.iter().map(E::as_ref));
    one.commit().unwrap();
    let committed = second.and_then(|_| two.commit().map(|_| ()));

    let size_now = store.snapshot().lookup(&oid, b"f").unwrap().unwrap().size();
    assert!(
        matches!(committed, Err(StoreError::Conflict { .. })),
        "the second, different record for {oid} was accepted ({committed:?}); the store now \
         answers size {size_now} where it answered 5 after the first commit"
    );
    // Nothing of the refused batch was published or left behind, and the
    // answer a reader already had stands.
    assert_eq!(size_now, 5);
    assert_eq!(store.stats().runs, 1);
    let names: Vec<String> = files(&tmp.join("trees")).into_keys().collect();
    assert_eq!(names, ["0000000001.run"], "no temporary file is left");

    // A batch with other trees beside the conflicting one publishes none
    // of them: a commit is all or nothing.
    let other = vec![E::file(b"g", 1)];
    let other_oid = tree_oid(&other);
    let mut mixed = store.batch().unwrap();
    let mut first = store.batch().unwrap();
    let fresh = vec![E::file(b"h", 2)];
    let fresh_oid = tree_oid(&fresh);
    let fresh_large = vec![E { size: 9, ..fresh[0].clone() }];
    assert!(mixed.add_entries(&other_oid, other.iter().map(E::as_ref)).unwrap());
    assert!(mixed.add_entries(&fresh_oid, fresh_large.iter().map(E::as_ref)).unwrap());
    assert!(first.add_entries(&fresh_oid, fresh.iter().map(E::as_ref)).unwrap());
    first.commit().unwrap();
    assert!(matches!(mixed.commit(), Err(StoreError::Conflict { tree }) if tree == fresh_oid));
    assert!(!store.contains(&other_oid));
    check_tree(&store, &fresh_oid, &fresh).unwrap();

    // Two open batches with the same record for a tree both commit: equal
    // keys with equal content are harmless, and a compaction merges them.
    let mut one = store.batch().unwrap();
    let mut two = store.batch().unwrap();
    assert!(one.add_entries(&other_oid, other.iter().map(E::as_ref)).unwrap());
    assert!(two.add_entries(&other_oid, other.iter().map(E::as_ref)).unwrap());
    one.commit().unwrap();
    two.commit().unwrap();
    check_tree(&store, &other_oid, &other).unwrap();
    assert_eq!(store.compact_all().unwrap().dropped_duplicates, 1);
}

/// FORMAT.md: numbers are "never reused, whatever the extension". A file set
/// aside as `<name>.damaged` no longer counts, so its number is handed out
/// again. A read-only process that still has the old file open keeps it
/// under that number on refresh and never sees the new, acknowledged run.
///
/// Review finding (repaired): a name that starts with a file number keeps
/// the number taken whatever follows it, and a refresh keeps an open file
/// only while its name still leads to the same file.
#[test]
fn a_set_aside_number_is_not_reused_and_a_refreshed_reader_sees_new_runs() {
    let tmp = Tmp::new("number-reuse");
    let dir = tmp.join("trees");
    let first = vec![E::file(b"one", 1)];
    let second = vec![E::file(b"two", 2)];
    let third = vec![E::file(b"three", 3)];
    {
        let store = TreeStore::open(&dir).unwrap();
        add_tree(&store, &first);
        add_tree(&store, &second);
    }
    let reader = TreeStore::open_read_only(&dir).unwrap();
    assert_eq!(reader.stats().runs, 2);

    // Run 2's header is damaged on disk; the next writer sets it aside.
    flip(&dir.join("0000000002.run"), 30, 0x01);
    let first_writer = TreeStore::open(&dir).unwrap();
    assert_eq!(first_writer.recovery().damaged.len(), 1);
    drop(first_writer);
    // The writer restarts: now only `0000000002.run.damaged` carries the 2.
    let writer = TreeStore::open(&dir).unwrap();
    let third_oid = add_tree(&writer, &third);
    let names: Vec<String> = files(&dir).into_keys().collect();

    reader.refresh().unwrap();
    let seen = check_tree(&reader, &third_oid, &third);
    assert!(
        seen.is_ok(),
        "an acknowledged tree is invisible to a refreshed reader ({:?}); directory: {names:?}",
        seen.err()
    );
    // The number of the file that was set aside stays taken.
    assert_eq!(
        names,
        ["0000000001.run", "0000000002.run.damaged", "0000000003.run"],
        "the new run must not take the number of the damaged one"
    );
}

/// The second half of the same repair. A writer never gives a number
/// twice, but a store that is removed and made again starts at 1. A
/// reader that kept its files by number alone would go on serving the old
/// store and never see the new one.
#[test]
fn a_refreshed_reader_follows_a_store_that_was_made_again() {
    let tmp = Tmp::new("store-remade");
    let trees = tmp.join("trees");
    let blobs = tmp.join("blobs");
    let old_tree = vec![E::file(b"old", 1)];
    let new_tree = vec![E::file(b"new", 2)];
    let mut rng = Rng(0x5eed);
    let old_blobs = blob_set(&mut rng, 4);
    let new_blobs = blob_set(&mut rng, 4);
    let old_oid = {
        let store = TreeStore::open(&trees).unwrap();
        let blob_store = BlobStore::open(&blobs).unwrap();
        add_blobs(&blob_store, &old_blobs);
        blob_store.compact(&CompactOptions::default()).unwrap();
        add_tree(&store, &old_tree)
    };
    let tree_reader = TreeStore::open_read_only(&trees).unwrap();
    let blob_reader = BlobStore::open_read_only(&blobs).unwrap();
    check_tree(&tree_reader, &old_oid, &old_tree).unwrap();
    assert_all_blobs(&blob_reader, &old_blobs, "before");

    std::fs::remove_dir_all(&trees).unwrap();
    std::fs::remove_dir_all(&blobs).unwrap();
    let store = TreeStore::open(&trees).unwrap();
    let blob_store = BlobStore::open(&blobs).unwrap();
    add_blobs(&blob_store, &new_blobs);
    blob_store.compact(&CompactOptions::default()).unwrap();
    let new_oid = add_tree(&store, &new_tree);
    // The new files carry the numbers of the old ones.
    assert!(trees.join("0000000001.run").exists());
    assert!(blobs.join("0000000001.seg").exists());

    tree_reader.refresh().unwrap();
    blob_reader.refresh().unwrap();
    check_tree(&tree_reader, &new_oid, &new_tree).expect("the new store's tree");
    assert!(tree_reader.snapshot().get(&old_oid).unwrap_err().is_missing());
    assert_all_blobs(&blob_reader, &new_blobs, "after the store was made again");
    // (The generator puts some content, the empty blob for one, in every
    // set; what only the removed store held must be gone.)
    let only_old: Vec<&ContentId> = old_blobs
        .iter()
        .map(|(id, _)| id)
        .filter(|id| !new_blobs.iter().any(|(new_id, _)| new_id == *id))
        .collect();
    assert!(!only_old.is_empty(), "the fixture lost its meaning");
    for id in only_old {
        assert!(!blob_reader.contains(id), "a blob of the removed store is still served");
    }
}

// ----------------------------------------------------- probes (expected green)

/// Every directory state a crash can leave around a blob compaction: the
/// new files appear in any subset before the old ones are touched (one
/// directory sync covers several renames), and the old ones disappear in
/// any subset afterwards (removals are not synced). Each state must open as
/// a writer, hold every acknowledged blob, and survive another compaction.
#[test]
fn crash_states_around_blob_compaction_lose_nothing() {
    let tmp = Tmp::new("blob-crash");
    let dir = tmp.join("blobs");
    let mut rng = Rng(0x5eed_0001);
    let mut all = Vec::new();
    let store = BlobStore::open(&dir).unwrap();
    for _ in 0..4 {
        let set = blob_set(&mut rng, 12);
        add_blobs(&store, &set);
        all.extend(set);
    }
    // An index run over the first four segments, then two segments outside it.
    store
        .compact(&CompactOptions { merge_segments_below: 0, target_segment_bytes: 1 << 20 })
        .unwrap();
    for _ in 0..2 {
        let set = blob_set(&mut rng, 12);
        add_blobs(&store, &set);
        all.extend(set);
    }
    let pre = files(&dir);
    let report = store.compact(&CompactOptions::default()).unwrap();
    assert!(report.merged_segments >= 2 && report.index_rebuilt);
    assert_all_blobs(&store, &all, "live store after compaction");
    let post = files(&dir);
    drop(store);

    let only_pre: Vec<&String> = pre.keys().filter(|k| !post.contains_key(*k)).collect();
    let only_post: Vec<&String> = post.keys().filter(|k| !pre.contains_key(*k)).collect();
    assert!(only_pre.len() >= 3 && only_post.len() >= 2, "{only_pre:?} {only_post:?}");
    assert!(only_pre.len() <= 10, "state space too large: {only_pre:?}");

    let mut states = 0;
    let mut check = |state: BTreeMap<&String, &Vec<u8>>, torn: Option<(&str, &[u8])>| {
        let at = materialize(&tmp, &state);
        if let Some((name, bytes)) = torn {
            std::fs::write(at.join(name), bytes).unwrap();
        }
        let names: Vec<&&String> = state.keys().collect();
        let what = format!("state {names:?}");
        {
            let reader = BlobStore::open_read_only(&at).unwrap();
            assert_all_blobs(&reader, &all, &format!("read-only, {what}"));
        }
        let store = BlobStore::open(&at).unwrap();
        assert!(store.recovery().damaged.is_empty(), "{what}: {:?}", store.recovery());
        assert_all_blobs(&store, &all, &what);
        store.compact(&CompactOptions::default()).unwrap();
        assert_all_blobs(&store, &all, &format!("recompacted, {what}"));
        drop(store);
        let reopened = BlobStore::open(&at).unwrap();
        assert!(reopened.recovery().is_clean(), "{what}: {:?}", reopened.recovery());
        assert_all_blobs(&reopened, &all, &format!("reopened, {what}"));
        drop(reopened);
        std::fs::remove_dir_all(&at).unwrap();
        states += 1;
    };
    // Old files complete, any subset of the new ones (crash before the sync).
    for mask in 0u32..(1 << only_post.len()) {
        let mut state: BTreeMap<&String, &Vec<u8>> = pre.iter().collect();
        for (bit, name) in only_post.iter().enumerate() {
            if mask & (1 << bit) != 0 {
                state.insert(name, &post[*name]);
            }
        }
        let torn_source = &post[only_post[0]];
        check(state.clone(), None);
        check(state, Some(("tmp-999-0.seg", &torn_source[..torn_source.len() / 2])));
    }
    // New files complete, any subset of the old ones left (crash in removal).
    for mask in 0u32..(1 << only_pre.len()) {
        let mut state: BTreeMap<&String, &Vec<u8>> = post.iter().collect();
        for (bit, name) in only_pre.iter().enumerate() {
            if mask & (1 << bit) != 0 {
                state.insert(name, &pre[*name]);
            }
        }
        check(state, None);
    }
    assert!(states > 100, "{states}");
}

/// The same for a tiered blob compaction, where several index runs are
/// in use and only the young ones are replaced: a large index run that
/// the compaction leaves alone, a small one that it replaces, and
/// segments outside both. In every state a crash can leave, every
/// acknowledged blob is readable, a writer opens without calling
/// anything damaged, and both kinds of compaction go on from there.
#[test]
fn crash_states_around_tiered_blob_compaction_lose_nothing() {
    let tmp = Tmp::new("blob-crash-tiered");
    let dir = tmp.join("blobs");
    let mut rng = Rng(0x5eed_0002);
    let mut all = Vec::new();
    let store = BlobStore::open(&dir).unwrap();
    let keep = CompactOptions { merge_segments_below: 0, target_segment_bytes: 1 << 20 };
    let mut add_sets = |count: usize, all: &mut Vec<(ContentId, Vec<u8>)>| {
        for _ in 0..count {
            let set = blob_set(&mut rng, 12);
            add_blobs(&store, &set);
            all.extend(set);
        }
    };
    // A large index run over eight segments, a small one over two, then
    // two segments outside both.
    add_sets(8, &mut all);
    store.compact_tiered(&keep).unwrap();
    add_sets(2, &mut all);
    store.compact_tiered(&keep).unwrap();
    assert_eq!(store.stats().index_runs, 2, "the small run is a tier of its own");
    add_sets(2, &mut all);
    let pre = files(&dir);
    let report = store.compact_tiered(&CompactOptions::default()).unwrap();
    assert_eq!(report.merged_index_runs, 1, "the small run is replaced, the large one is not");
    assert!(report.merged_segments >= 4 && report.index_rebuilt, "{report:?}");
    assert_eq!(store.stats().index_runs, 2);
    assert_all_blobs(&store, &all, "live store after the tiered compaction");
    let post = files(&dir);
    drop(store);

    let only_pre: Vec<&String> = pre.keys().filter(|k| !post.contains_key(*k)).collect();
    let only_post: Vec<&String> = post.keys().filter(|k| !pre.contains_key(*k)).collect();
    assert!(only_pre.len() >= 5 && only_post.len() >= 2, "{only_pre:?} {only_post:?}");
    assert!(only_pre.len() <= 10, "state space too large: {only_pre:?}");

    let extra = blob_set(&mut Rng(0x5eed_0003), 6);
    let mut states = 0;
    let mut check = |state: BTreeMap<&String, &Vec<u8>>, torn: Option<(&str, &[u8])>| {
        let names: Vec<&&String> = state.keys().collect();
        let what = format!("state {names:?}");
        // Each state is recovered twice: once continued with a tiered
        // compaction, once with a full one.
        for full in [false, true] {
            let at = materialize(&tmp, &state);
            if let Some((name, bytes)) = torn {
                std::fs::write(at.join(name), bytes).unwrap();
            }
            {
                let reader = BlobStore::open_read_only(&at).unwrap();
                assert_all_blobs(&reader, &all, &format!("read-only, {what}"));
            }
            let store = BlobStore::open(&at).unwrap();
            assert!(store.recovery().damaged.is_empty(), "{what}: {:?}", store.recovery());
            assert_all_blobs(&store, &all, &what);
            // New work arrives, and the store compacts as it would have.
            add_blobs(&store, &extra);
            if full {
                store.compact(&CompactOptions::default()).unwrap();
                assert_eq!(store.stats().index_runs, 1, "{what}");
            } else {
                store.compact_tiered(&CompactOptions::default()).unwrap();
            }
            assert_eq!(store.stats().unindexed_segments, 0, "{what}");
            assert_all_blobs(&store, &all, &format!("recompacted, {what}"));
            assert_all_blobs(&store, &extra, &format!("new blobs, {what}"));
            drop(store);
            let reopened = BlobStore::open(&at).unwrap();
            assert!(reopened.recovery().is_clean(), "{what}: {:?}", reopened.recovery());
            assert_all_blobs(&reopened, &all, &format!("reopened, {what}"));
            assert_all_blobs(&reopened, &extra, &format!("reopened, new blobs, {what}"));
            drop(reopened);
            std::fs::remove_dir_all(&at).unwrap();
            states += 1;
        }
    };
    // Old files complete, any subset of the new ones (crash before the sync).
    for mask in 0u32..(1 << only_post.len()) {
        let mut state: BTreeMap<&String, &Vec<u8>> = pre.iter().collect();
        for (bit, name) in only_post.iter().enumerate() {
            if mask & (1 << bit) != 0 {
                state.insert(name, &post[*name]);
            }
        }
        let torn_source = &post[only_post[0]];
        check(state.clone(), None);
        check(state, Some(("tmp-999-0.seg", &torn_source[..torn_source.len() / 2])));
    }
    // New files complete, any subset of the old ones left (crash in removal).
    for mask in 0u32..(1 << only_pre.len()) {
        let mut state: BTreeMap<&String, &Vec<u8>> = post.iter().collect();
        for (bit, name) in only_pre.iter().enumerate() {
            if mask & (1 << bit) != 0 {
                state.insert(name, &pre[*name]);
            }
        }
        check(state, None);
    }
    assert!(states > 60, "{states}");
}

/// The same for the tree store: merged run present or not, inputs removed
/// in any subset.
#[test]
fn crash_states_around_tree_compaction_lose_nothing() {
    let tmp = Tmp::new("tree-crash");
    let dir = tmp.join("trees");
    let store = TreeStore::open(&dir).unwrap();
    let mut trees = Vec::new();
    for run in 0..4u8 {
        let mut batch = store.batch().unwrap();
        for t in 0..5u8 {
            let mut entries: Vec<E> = (0..(3 + t))
                .map(|i| E::file(format!("f{run}-{t}-{i}").as_bytes(), u64::from(i)))
                .collect();
            entries.push(E::tree(format!("d{run}-{t}").as_bytes()));
            sort_tree(&mut entries);
            let oid = tree_oid(&entries);
            batch.add_entries(&oid, entries.iter().map(E::as_ref)).unwrap();
            trees.push((oid, entries));
        }
        batch.commit().unwrap();
    }
    let pre = files(&dir);
    assert_eq!(pre.len(), 4);
    store.compact_all().unwrap();
    let post = files(&dir);
    assert_eq!(post.len(), 1);
    drop(store);
    let merged = post.iter().next().unwrap();
    let old: Vec<(&String, &Vec<u8>)> = pre.iter().collect();

    for with_merged in [false, true] {
        for mask in 0u32..(1 << old.len()) {
            // Without the merged run every input must still be there.
            if !with_merged && mask != (1 << old.len()) - 1 {
                continue;
            }
            let mut state: BTreeMap<&String, &Vec<u8>> = BTreeMap::new();
            if with_merged {
                state.insert(merged.0, merged.1);
            }
            for (bit, (name, bytes)) in old.iter().enumerate() {
                if mask & (1 << bit) != 0 {
                    state.insert(name, bytes);
                }
            }
            let at = materialize(&tmp, &state);
            std::fs::write(at.join("tmp-7-7.run"), &merged.1[..merged.1.len() - 3]).unwrap();
            let store = TreeStore::open(&at).unwrap();
            assert!(store.recovery().damaged.is_empty());
            for (oid, entries) in &trees {
                check_tree(&store, oid, entries).unwrap();
            }
            assert_eq!(store.snapshot().verify().unwrap(), store.stats().records);
            store.compact_all().unwrap();
            for (oid, entries) in &trees {
                check_tree(&store, oid, entries).unwrap();
            }
            // New work after recovery gets a number above everything seen.
            let extra = vec![E::file(b"after-recovery", 1)];
            let extra_oid = add_tree(&store, &extra);
            drop(store);
            let again = TreeStore::open(&at).unwrap();
            check_tree(&again, &extra_oid, &extra).unwrap();
            for (oid, entries) in &trees {
                check_tree(&again, oid, entries).unwrap();
            }
            drop(again);
            std::fs::remove_dir_all(&at).unwrap();
        }
    }
}

/// Random single-bit damage anywhere in any file of a blob store with
/// segments and an index run, and of a tree store with several runs: a read
/// returns the exact content or an error, never other bytes, and never
/// panics. Also truncation of each file to random lengths.
#[test]
fn random_damage_gives_errors_never_wrong_data() {
    let tmp = Tmp::new("damage");
    let mut rng = Rng(0x5eed_0002);

    let blob_dir = tmp.join("blobs");
    let mut blobs = Vec::new();
    {
        let store = BlobStore::open(&blob_dir).unwrap();
        for _ in 0..3 {
            let set = blob_set(&mut rng, 10);
            add_blobs(&store, &set);
            blobs.extend(set);
        }
        store
            .compact(&CompactOptions { merge_segments_below: 0, target_segment_bytes: 1 << 20 })
            .unwrap();
        let set = blob_set(&mut rng, 10);
        add_blobs(&store, &set);
        blobs.extend(set);
    }
    let tree_dir = tmp.join("trees");
    let mut trees = Vec::new();
    {
        let store = TreeStore::open(&tree_dir).unwrap();
        for run in 0..3u8 {
            let mut entries: Vec<E> = (0..40u8)
                .map(|i| {
                    let mut name = format!("n{run}").into_bytes();
                    name.extend_from_slice(&[0x80 + i, 0xff, b'-', i + 1]);
                    if i % 5 == 0 { E::tree(&name) } else { E::file(&name, u64::from(i)) }
                })
                .collect();
            sort_tree(&mut entries);
            trees.push((add_tree(&store, &entries), entries));
        }
    }

    let mut wrong_answers = Vec::new();
    let mut errors = 0usize;
    let mut out = Vec::new();
    for (dir, is_blob) in [(&blob_dir, true), (&tree_dir, false)] {
        let originals = files(dir);
        let names: Vec<&String> = originals.keys().collect();
        for round in 0..2500 {
            let name = names[rng.below(names.len())];
            let original = &originals[name];
            let mut damaged = original.clone();
            let what = if round % 10 == 9 {
                let len = rng.below(original.len());
                damaged.truncate(len);
                format!("{name} cut to {len}")
            } else {
                let at = rng.below(original.len());
                let mask = 1u8 << rng.below(8);
                damaged[at] ^= mask;
                format!("{name} byte {at} ^ {mask:#x}")
            };
            std::fs::write(dir.join(name), &damaged).unwrap();
            if is_blob {
                match BlobStore::open_read_only(dir) {
                    Ok(store) => {
                        for (id, content) in &blobs {
                            match store.get(id, &mut out) {
                                Ok(()) if &out == content => {}
                                Ok(()) => wrong_answers.push(format!("{what}: {id:?}")),
                                Err(_) => errors += 1,
                            }
                            if let Ok(frame) = store.snapshot().frame(id) {
                                if frame.verify_content().is_err() {
                                    wrong_answers.push(format!("{what}: frame of {id:?}"));
                                }
                            }
                        }
                    }
                    Err(_) => errors += 1,
                }
            } else {
                match TreeStore::open_read_only(dir) {
                    Ok(store) => {
                        for (oid, entries) in &trees {
                            let snap = store.snapshot();
                            for e in entries {
                                match snap.lookup(oid, &e.name) {
                                    Ok(Some(got)) => {
                                        if got.oid() != &e.oid
                                            || got.size() != e.size
                                            || got.mode() != e.mode
                                        {
                                            wrong_answers.push(format!("{what}: {oid}"));
                                        }
                                    }
                                    Ok(None) => wrong_answers.push(format!("{what}: lost name")),
                                    Err(_) => errors += 1,
                                }
                            }
                        }
                    }
                    Err(_) => errors += 1,
                }
            }
            std::fs::write(dir.join(name), original).unwrap();
        }
    }
    assert!(
        wrong_answers.is_empty(),
        "{} wrong answers: {:?}",
        wrong_answers.len(),
        &wrong_answers[..wrong_answers.len().min(5)]
    );
    assert!(errors > 1000, "the damage was hardly ever noticed: {errors}");
}

/// Content that does not hash to its id cannot get in by any door: plain
/// add, a forged frame with a valid checksum, or a tree record under
/// another tree's oid. (A fourth door, a forged segment offered to
/// `import_segment`, was tested here until 2026-11-22; the door is gone,
/// and a store takes no segment file from outside.)
#[test]
fn a_mismatch_between_id_and_content_is_refused_at_every_door() {
    use xxhash_rust::xxh3::{xxh3_64, xxh3_64_with_seed};
    let tmp = Tmp::new("mismatch");
    let store = BlobStore::open(&tmp.join("blobs")).unwrap();
    let good = b"the content that is really stored, long enough to be compressed ".repeat(4);
    let good_id = ContentId::Blob(blob_oid(&good));
    let victim = ContentId::Blob(blob_oid(b"what the attacker wants replaced"));

    let mut batch = store.batch().unwrap();
    assert!(matches!(batch.add(&victim, &good), Err(StoreError::HashMismatch { .. })));
    assert!(batch.add(&good_id, &good).unwrap());
    batch.commit().unwrap();

    // A frame whose header names the victim id, with a correct checksum.
    let snap = store.snapshot();
    let mut forged = snap.frame(&good_id).unwrap().as_bytes().to_vec();
    let ContentId::Blob(victim_oid) = victim else { unreachable!() };
    forged[8..28].copy_from_slice(victim_oid.as_bytes());
    let sum = xxh3_64_with_seed(&forged[64..], xxh3_64(&forged[..56]));
    forged[56..64].copy_from_slice(&sum.to_le_bytes());
    let parsed = Frame::parse(&forged).expect("the forgery passes the checksum");
    assert_eq!(parsed.id(), victim);
    let mut batch = store.batch().unwrap();
    assert!(matches!(batch.add_frame(&forged), Err(StoreError::InvalidFrame(_))));
    assert!(batch.is_empty());
    drop(batch);

    // A tree record under an oid its entries do not hash to.
    let trees = TreeStore::open(&tmp.join("trees")).unwrap();
    let entries = vec![E::file(b"x", 1)];
    let wrong = Oid::from_bytes([0x42; 20]);
    let mut batch = trees.batch().unwrap();
    assert!(matches!(
        batch.add_entries(&wrong, entries.iter().map(E::as_ref)),
        Err(StoreError::HashMismatch { .. })
    ));
    assert!(batch.is_empty());
    batch.commit().unwrap();
    assert!(!trees.contains(&wrong));
}

/// Edge shapes: a tree with 100,000 entries whose names use bytes 0x80 to
/// 0xff and sort around '/', looked up one by one against a linear model;
/// names that are prefixes of each other with files and directories mixed.
#[test]
fn wide_tree_with_high_bytes_and_slash_neighbours_looks_up_exactly() {
    let tmp = Tmp::new("wide");
    let store = TreeStore::open(&tmp.join("trees")).unwrap();
    let mut rng = Rng(0x5eed_0003);
    let alphabet: &[u8] = &[b'-', b'.', b'0', b'a', 0x01, 0x7f, 0x80, 0xc3, 0xfe, 0xff, b' '];
    let mut names = std::collections::BTreeSet::new();
    while names.len() < 100_000 {
        let len = 1 + rng.below(9);
        let name: Vec<u8> = (0..len).map(|_| alphabet[rng.below(alphabet.len())]).collect();
        if name != b"." && name != b".." {
            names.insert(name);
        }
    }
    let mut entries: Vec<E> = names
        .iter()
        .map(|name| if rng.below(3) == 0 { E::tree(name) } else { E::file(name, rng.next() >> 1) })
        .collect();
    sort_tree(&mut entries);
    let oid = add_tree(&store, &entries);
    let snap = store.snapshot();
    let view = snap.get(&oid).unwrap();
    assert_eq!(view.len(), 100_000);
    view.verify_git_hash().unwrap();
    for e in &entries {
        let got = snap.lookup(&oid, &e.name).unwrap().unwrap_or_else(|| panic!("{:?}", e.name));
        assert_eq!((got.name(), got.mode(), got.size()), (&e.name[..], e.mode, e.size));
    }
    // Names that are absent, including every present name with one byte
    // appended or removed, and with a slash appended.
    let mut absent = 0;
    for e in entries.iter().step_by(7) {
        for extra in [b'/', b'.', b'0', 0x00, 0xff] {
            let mut probe = e.name.clone();
            probe.push(extra);
            let expected = names.contains(&probe);
            assert_eq!(snap.lookup(&oid, &probe).unwrap().is_some(), expected, "{probe:?}");
            absent += usize::from(!expected);
        }
    }
    assert!(absent > 10_000);
    drop(snap);
    store.compact_all().unwrap();
    drop(store);
    let again = TreeStore::open_read_only(&tmp.join("trees")).unwrap();
    check_tree(&again, &oid, &entries).unwrap();
}

/// A 200 MB blob of each kind (incompressible and compressible, git and
/// LFS) goes in, survives a reopen and a compaction, and reads back
/// exactly. Ignored by default: it writes about 250 MB.
#[test]
#[ignore = "writes about 250 MB; run with --ignored"]
fn two_hundred_megabyte_blobs_round_trip() {
    let tmp = Tmp::new("big");
    let dir = tmp.join("blobs");
    let mut rng = Rng(0x5eed_0004);
    let len = 200 << 20;
    let random: Vec<u8> = {
        let mut v = Vec::with_capacity(len);
        while v.len() < len {
            v.extend_from_slice(&rng.next().to_le_bytes());
        }
        v
    };
    let text: Vec<u8> = b"0123456789abcdef".iter().copied().cycle().take(len).collect();
    let cases =
        [(ContentId::Blob(blob_oid(&random)), &random), (ContentId::Lfs(lfs_id(&text)), &text)];
    {
        let store = BlobStore::open(&dir).unwrap();
        for (id, content) in &cases {
            let mut batch = store.batch().unwrap();
            assert!(batch.add(id, content).unwrap());
            batch.commit().unwrap();
        }
        store
            .compact(&CompactOptions {
                merge_segments_below: u64::MAX,
                target_segment_bytes: 1 << 20,
            })
            .unwrap();
    }
    let store = BlobStore::open(&dir).unwrap();
    assert!(store.recovery().is_clean());
    let mut out = Vec::new();
    for (id, content) in &cases {
        store.get(id, &mut out).unwrap();
        assert!(&out == *content, "200 MB content of {id:?} differs");
        store.snapshot().frame(id).unwrap().verify_content().unwrap();
    }
    assert_eq!(store.snapshot().verify(2).unwrap(), 2);
}

/// Readers in the same process and a read-only store beside the writer,
/// while the writer commits and compacts without pause: every blob and tree
/// acknowledged before a read (or before a refresh began) is there, exact.
#[test]
fn readers_see_every_acknowledged_object_during_compaction() {
    let tmp = Tmp::new("live");
    let blob_dir = tmp.join("blobs");
    let tree_dir = tmp.join("trees");
    let blobs = BlobStore::open(&blob_dir).unwrap();
    let trees = TreeStore::open(&tree_dir).unwrap();
    let acked_blobs: Mutex<Vec<(ContentId, Vec<u8>)>> = Mutex::new(Vec::new());
    let acked_trees: Mutex<Vec<(Oid, Vec<E>)>> = Mutex::new(Vec::new());
    let stop = AtomicBool::new(false);
    let reads = AtomicUsize::new(0);
    let failures: Mutex<Vec<String>> = Mutex::new(Vec::new());

    std::thread::scope(|scope| {
        // In-process readers.
        for seed in 1..=3u64 {
            let (blobs, trees) = (&blobs, &trees);
            let (acked_blobs, acked_trees, stop, reads, failures) =
                (&acked_blobs, &acked_trees, &stop, &reads, &failures);
            scope.spawn(move || {
                let mut rng = Rng(seed * 0x9e37_79b9);
                let mut out = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let pick = {
                        let acked = acked_blobs.lock().unwrap();
                        (!acked.is_empty()).then(|| acked[rng.below(acked.len())].clone())
                    };
                    if let Some((id, content)) = pick {
                        match blobs.get(&id, &mut out) {
                            Ok(()) if out == content => {}
                            other => {
                                failures.lock().unwrap().push(format!("blob {id:?}: {other:?}"))
                            }
                        }
                        reads.fetch_add(1, Ordering::Relaxed);
                    }
                    let pick = {
                        let acked = acked_trees.lock().unwrap();
                        (!acked.is_empty()).then(|| acked[rng.below(acked.len())].clone())
                    };
                    if let Some((oid, entries)) = pick {
                        if let Err(error) = check_tree(trees, &oid, &entries) {
                            failures.lock().unwrap().push(format!("tree {oid}: {error}"));
                        }
                    }
                }
            });
        }
        // A read-only store, as another process would hold it.
        {
            let (acked_blobs, acked_trees, stop, failures) =
                (&acked_blobs, &acked_trees, &stop, &failures);
            let (blob_dir, tree_dir) = (&blob_dir, &tree_dir);
            scope.spawn(move || {
                let ro_blobs = BlobStore::open_read_only(blob_dir).unwrap();
                let ro_trees = TreeStore::open_read_only(tree_dir).unwrap();
                let mut out = Vec::new();
                while !stop.load(Ordering::Relaxed) {
                    let known_blobs = acked_blobs.lock().unwrap().clone();
                    let known_trees = acked_trees.lock().unwrap().clone();
                    if let Err(error) = ro_blobs.refresh() {
                        failures.lock().unwrap().push(format!("blob refresh: {error}"));
                        continue;
                    }
                    if let Err(error) = ro_trees.refresh() {
                        failures.lock().unwrap().push(format!("tree refresh: {error}"));
                        continue;
                    }
                    for (id, content) in &known_blobs {
                        match ro_blobs.get(id, &mut out) {
                            Ok(()) if &out == content => {}
                            other => failures
                                .lock()
                                .unwrap()
                                .push(format!("read-only blob {id:?}: {other:?}")),
                        }
                    }
                    for (oid, entries) in &known_trees {
                        if let Err(error) = check_tree(&ro_trees, oid, entries) {
                            failures.lock().unwrap().push(format!("read-only tree {oid}: {error}"));
                        }
                    }
                }
            });
        }
        // The writer.
        let mut rng = Rng(0x5eed_0005);
        for round in 0..60u32 {
            let set = blob_set(&mut rng, 6);
            add_blobs(&blobs, &set);
            acked_blobs.lock().unwrap().extend(set);
            let mut entries: Vec<E> = (0..8u32)
                .map(|i| E::file(format!("r{round}-{i}").as_bytes(), u64::from(i)))
                .collect();
            sort_tree(&mut entries);
            let oid = add_tree(&trees, &entries);
            acked_trees.lock().unwrap().push((oid, entries));
            trees.compact_tiered().unwrap();
            if round % 3 == 2 {
                blobs.compact(&CompactOptions::default()).unwrap();
            }
            if round % 10 == 9 {
                trees.compact_all().unwrap();
            }
        }
        stop.store(true, Ordering::Relaxed);
    });
    let failures = failures.into_inner().unwrap();
    assert!(
        failures.is_empty(),
        "{} failures, first: {:?}",
        failures.len(),
        &failures[..failures.len().min(5)]
    );
    assert!(reads.load(Ordering::Relaxed) > 100);
    // Everything is still there after the dust settles and after a reopen.
    drop((blobs, trees));
    let blobs = BlobStore::open(&blob_dir).unwrap();
    assert!(blobs.recovery().is_clean(), "{:?}", blobs.recovery());
    assert_all_blobs(&blobs, &acked_blobs.into_inner().unwrap(), "after reopen");
    let _ = Arc::new(());
}
