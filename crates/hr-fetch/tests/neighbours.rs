//! Rule 2 of the fetcher, the neighbour set, against a model.
//!
//! The model restates the rule of `src/neighbours.rs` over a tree that
//! is plain data, with none of the fetcher's code: directories sorted as
//! git sorts them, a list of what the node holds, and the two passes.
//! The fetcher is driven through its public interface: the batch it
//! sends is read from the fake server's call log.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::collections::{BTreeMap, BTreeSet, HashSet};

use hr_api::config::FetchConfig;
use hr_core::{ContentId, Oid};
use hr_fetch::fake::Call;
use hr_fetch::fetcher::BlobWant;
use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed};
use support::{Built, Entry, FAR, Node, SynthServer, answer, blob_id, dir, far, file, flat, lone};

/// Fixed seed and no regression files beside the sources: a failing case
/// is shrunk, printed, and added as an example test by hand
/// (R-TEST-SHRINK-AND-KEEP). `PROPTEST_RNG_SEED` explores other cases.
const SEED: u64 = 0x0068_722d_6665_7463;

fn config(cases: u32) -> Config {
    let base = Config::with_cases(cases);
    let rng_seed =
        if base.rng_seed == RngSeed::Random { RngSeed::Fixed(SEED) } else { base.rng_seed };
    Config { rng_seed, failure_persistence: None, ..base }
}

/// One directory of the model: its files and subdirectories, each in
/// git tree order.
#[derive(Debug, Default)]
struct ModelDir {
    files: Vec<(ContentId, u64)>,
    subdirs: Vec<String>,
}

/// The tree as the model sees it: every directory by path.
fn model_dirs(tree: &Entry) -> BTreeMap<String, ModelDir> {
    fn visit(path: &str, entries: &[(String, Entry)], dirs: &mut BTreeMap<String, ModelDir>) {
        // Git compares a directory as if its name ended in a slash.
        let mut sorted: Vec<&(String, Entry)> = entries.iter().collect();
        sorted.sort_by_key(|(name, entry)| match entry {
            Entry::File(_) => name.clone().into_bytes(),
            Entry::Dir(_) => format!("{name}/").into_bytes(),
        });
        let mut model = ModelDir::default();
        for (name, entry) in sorted {
            let below = if path.is_empty() { name.clone() } else { format!("{path}/{name}") };
            match entry {
                Entry::File(content) => {
                    model.files.push((blob_id(content), content.len() as u64));
                }
                Entry::Dir(children) => {
                    visit(&below, children, dirs);
                    model.subdirs.push(below);
                }
            }
        }
        dirs.insert(path.to_owned(), model);
    }
    let Entry::Dir(entries) = tree else { panic!("the root is a directory") };
    let mut dirs = BTreeMap::new();
    visit("", entries, &mut dirs);
    dirs
}

/// One want of the model: the file's path and whether its READ names
/// the parent of its directory.
#[derive(Debug, Clone)]
struct ModelWant {
    path: String,
    with_parent: bool,
}

fn dir_of(path: &str) -> &str {
    path.rsplit_once('/').map_or("", |(dir, _)| dir)
}

/// The batch the rule asks for: the wants, then their neighbours.
fn model_batch(
    tree: &Entry,
    built: &Built,
    present: &HashSet<ContentId>,
    wants: &[ModelWant],
    max_blobs: usize,
    max_bytes: u64,
) -> Vec<ContentId> {
    let dirs = model_dirs(tree);
    let mut batch: Vec<ContentId> = wants.iter().map(|want| built.id(&want.path)).collect();
    let mut blobs_left = max_blobs.saturating_sub(batch.len());
    let mut bytes_left = max_bytes;
    for want in wants {
        bytes_left = bytes_left.saturating_sub(built.files[&want.path].1);
    }
    // A directory is scanned once; two directories with the same
    // content are one tree.
    let mut scanned: BTreeSet<Oid> = BTreeSet::new();
    let mut scan = |path: &str, batch: &mut Vec<ContentId>| {
        if blobs_left == 0 || bytes_left == 0 || !scanned.insert(built.dirs[path]) {
            return;
        }
        for (id, size) in &dirs[path].files {
            if blobs_left == 0 || bytes_left == 0 {
                return;
            }
            if *size > bytes_left || batch.contains(id) || present.contains(id) {
                continue;
            }
            batch.push(*id);
            blobs_left -= 1;
            bytes_left -= size;
        }
    };
    for want in wants {
        scan(dir_of(&want.path), &mut batch);
    }
    for want in wants.iter().filter(|want| want.with_parent) {
        let own = dir_of(&want.path);
        if own.is_empty() {
            continue;
        }
        for sibling in &dirs[dir_of(own)].subdirs {
            if built.dirs[sibling] != built.dirs[own] {
                scan(sibling, &mut batch);
            }
        }
    }
    batch
}

/// Runs one case against a fetcher and returns the batch it sent for
/// the wants. Four batches of another commit are held in flight first,
/// so that the wants of the case leave together.
fn fetched_batch(
    tree: &Entry,
    present: &[Vec<u8>],
    wants: &[ModelWant],
    max_blobs: u32,
    max_bytes: u64,
) -> (Built, Vec<ContentId>) {
    let server = SynthServer::new("hr-fetch-neighbours");
    let (commit, built) = server.commit(1, tree);
    let (decoy_commit, decoys) = server.commit(2, &flat(4, "decoy"));
    let config = FetchConfig {
        neighbour_max_blobs: max_blobs,
        neighbour_max_bytes: max_bytes,
        ..FetchConfig::default()
    };
    let node = Node::new("hr-fetch-neighbours-node", server.upstream(), config);
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    // What the node holds from earlier reads.
    let mut held = node.blobs.batch().unwrap();
    for content in present {
        held.add(&blob_id(content), content).unwrap();
    }
    held.commit().unwrap();

    let base = server.upstream.request_count();
    server.upstream.pause();
    let mut waiting = Vec::new();
    for number in 0..4 {
        waiting.push(node.ask(&lone(&decoys, decoy_commit, number), 1000 + number as u64));
        assert!(server.upstream.wait_for_requests(base + number + 1, FAR));
    }
    for (key, want) in wants.iter().enumerate() {
        let full = built.want(commit, &want.path);
        let asked = BlobWant { parent_tree: full.parent_tree.filter(|_| want.with_parent), ..full };
        waiting.push(node.ask(&asked, key as u64));
    }
    server.upstream.resume();
    for answers in &waiting {
        assert!(answer(answers).is_ok());
    }
    let first = built.id(&wants[0].path);
    let batch = server
        .upstream
        .calls()
        .into_iter()
        .find_map(|call| match call {
            Call::GetBlobs(ids) if ids.contains(&first) => Some(ids),
            _ => None,
        })
        .expect("the wants were sent");
    (built, batch)
}

fn check(
    tree: &Entry,
    present: &[Vec<u8>],
    wants: &[ModelWant],
    max_blobs: u32,
    max_bytes: u64,
) -> Vec<ContentId> {
    let (built, batch) = fetched_batch(tree, present, wants, max_blobs, max_bytes);
    let present: HashSet<ContentId> = present.iter().map(|content| blob_id(content)).collect();
    let expected = model_batch(tree, &built, &present, wants, max_blobs as usize, max_bytes);
    assert_eq!(batch, expected, "wants {wants:?}, limits {max_blobs} blobs, {max_bytes} bytes");
    batch
}

fn want(path: &str) -> ModelWant {
    ModelWant { path: path.to_owned(), with_parent: true }
}

/// Two levels: `src` with two subdirectories and a file, and `docs`.
fn example() -> Entry {
    dir(vec![
        (
            "src",
            dir(vec![
                ("a", dir(vec![("1", file("a1")), ("2", file("a2")), ("3", file("a3"))])),
                ("b", dir(vec![("1", file("b1")), ("2", file("b2"))])),
                ("top", file("src top")),
            ]),
        ),
        ("docs", dir(vec![("guide", file("guide"))])),
        ("zz", file("root file")),
    ])
}

#[test]
fn the_same_directory_comes_first_and_then_the_siblings_in_tree_order() {
    let tree = example();
    let ids = |contents: &[&str]| -> Vec<ContentId> {
        contents.iter().map(|content| blob_id(content.as_bytes())).collect()
    };
    // The want, its directory, the sibling directory. Not the file of
    // the parent, and not the parent's siblings.
    let batch = check(&tree, &[], &[want("src/a/2")], 256, 8 << 20);
    assert_eq!(batch, ids(&["a2", "a1", "a3", "b1", "b2"]));
    // Without a parent the batch stays within the directory.
    let alone = ModelWant { with_parent: false, ..want("src/a/2") };
    assert_eq!(check(&tree, &[], &[alone], 256, 8 << 20), ids(&["a2", "a1", "a3"]));
    // What the node holds is passed over.
    let held = [b"a1".to_vec(), b"b1".to_vec()];
    assert_eq!(check(&tree, &held, &[want("src/a/2")], 256, 8 << 20), ids(&["a2", "a3", "b2"]));
    // A want in the root has no siblings to take.
    assert_eq!(check(&tree, &[], &[want("zz")], 256, 8 << 20), ids(&["root file"]));
    // A directory below the root: its siblings are the other top-level
    // directories.
    assert_eq!(check(&tree, &[], &[want("docs/guide")], 256, 8 << 20), ids(&["guide", "src top"]));
}

#[test]
fn the_limits_cut_the_neighbours_and_never_the_wants() {
    let tree = example();
    let id = |content: &str| blob_id(content.as_bytes());
    // Three blobs in all.
    assert_eq!(check(&tree, &[], &[want("src/a/2")], 3, 8 << 20), [id("a2"), id("a1"), id("a3")]);
    // Four bytes of content: the want takes two, one neighbour fits.
    assert_eq!(check(&tree, &[], &[want("src/a/2")], 256, 4), [id("a2"), id("a1")]);
    // A limit below the wants themselves sends the wants and nothing
    // else.
    assert_eq!(check(&tree, &[], &[want("src/a/2")], 1, 0), [id("a2")]);
    // An entry too large for what is left is passed over, and a smaller
    // one behind it still goes.
    let mixed = dir(vec![(
        "d",
        dir(vec![("1", file("want")), ("2", file("a large neighbour")), ("3", file("ok"))]),
    )]);
    assert_eq!(check(&mixed, &[], &[want("d/1")], 256, 7), [id("want"), id("ok")]);
    // Two wants leave together; their directories come before any
    // sibling, and a directory is scanned once.
    assert_eq!(
        check(&tree, &[], &[want("src/b/2"), want("src/a/3")], 256, 8 << 20),
        [id("b2"), id("a3"), id("b1"), id("a1"), id("a2")]
    );
}

/// Names that sort differently as a file and as a directory: `a` before
/// `a-` as a file, after it as a directory.
const NAMES: [&str; 6] = ["a", "a-", "a.b", "b", "c", "c0"];

fn any_content() -> impl Strategy<Value = Vec<u8>> {
    // Few distinct contents, so that one blob is listed at several paths
    // and in several directories; sizes from empty to well over a limit.
    (0u8..14, proptest::sample::select(vec![0usize, 1, 5, 40, 300, 2000]))
        .prop_map(|(byte, len)| vec![b'a' + byte; len])
}

fn any_entries(depth: u32) -> BoxedStrategy<Vec<(String, Entry)>> {
    let entry = if depth == 0 {
        any_content().prop_map(Entry::File).boxed()
    } else {
        prop_oneof![
            3 => any_content().prop_map(Entry::File),
            2 => any_entries(depth - 1).prop_map(Entry::Dir),
        ]
        .boxed()
    };
    proptest::collection::btree_map(proptest::sample::select(NAMES.to_vec()), entry, 1..=5)
        .prop_map(|entries| {
            entries.into_iter().map(|(name, entry)| (name.to_owned(), entry)).collect()
        })
        .boxed()
}

fn file_paths(tree: &Entry) -> Vec<(String, Vec<u8>)> {
    fn visit(path: &str, entries: &[(String, Entry)], files: &mut Vec<(String, Vec<u8>)>) {
        for (name, entry) in entries {
            let below = if path.is_empty() { name.clone() } else { format!("{path}/{name}") };
            match entry {
                Entry::File(content) => files.push((below, content.clone())),
                Entry::Dir(children) => visit(&below, children, files),
            }
        }
    }
    let Entry::Dir(entries) = tree else { panic!("the root is a directory") };
    let mut files = Vec::new();
    visit("", entries, &mut files);
    files
}

proptest! {
    #![proptest_config(config(48))]

    #[test]
    fn the_batch_of_a_miss_is_what_the_model_says(
        entries in any_entries(3),
        held in proptest::collection::vec(any::<proptest::sample::Index>(), 0..6),
        picks in proptest::collection::vec((any::<proptest::sample::Index>(), any::<bool>()), 1..=3),
        max_blobs in 3u32..12,
        max_bytes in proptest::sample::select(vec![0u64, 1, 50, 400, 5000, 1 << 20]),
    ) {
        let tree = Entry::Dir(entries);
        let files = file_paths(&tree);
        // The wants: files of distinct content.
        let mut wants: Vec<ModelWant> = Vec::new();
        let mut wanted: Vec<&Vec<u8>> = Vec::new();
        for (pick, with_parent) in &picks {
            let (path, content) = pick.get(&files);
            if !wanted.contains(&content) {
                wanted.push(content);
                wants.push(ModelWant { path: path.clone(), with_parent: *with_parent });
            }
        }
        // What the node holds: anything but the wants.
        let present: Vec<Vec<u8>> = held
            .iter()
            .map(|pick| pick.get(&files).1.clone())
            .filter(|content| !wanted.contains(&content))
            .collect();
        check(&tree, &present, &wants, max_blobs, max_bytes);
    }
}
