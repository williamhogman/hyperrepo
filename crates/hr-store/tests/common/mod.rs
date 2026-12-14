//! Shared helpers for the store's integration tests.
//!
//! Every test makes what it needs in its own temporary directory and
//! removes it when it ends, also when it fails. The reference hashes here
//! are written out independently of the crate (plain `format!` and the
//! hash crates), so that a test never checks the store against itself.

// Not every test binary uses every helper.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use hr_core::{ContentId, Mode, Oid, Sha256, TreeEntry};
use hr_store::{BlobSnapshot, RecordBuilder, StoreError, TreeSnapshot};
use proptest::prelude::*;
use proptest::test_runner::{Config, RngSeed};
use sha1::{Digest, Sha1};

/// The seed every property test starts from, so that a run is repeatable
/// (R-TEST-DETERMINISTIC). Set `PROPTEST_RNG_SEED` to explore other cases
/// and `PROPTEST_CASES` to run more of them.
const SEED: u64 = 0x0068_722d_7374_6f72;

/// Fixed seed, a stated number of cases (each case syncs files, which is
/// slow on macOS), and no regression files next to the sources: a failing
/// case is shrunk, printed, and added as an example test by hand.
pub(crate) fn config(cases: u32) -> Config {
    let base = Config::default();
    let rng_seed =
        if base.rng_seed == RngSeed::Random { RngSeed::Fixed(SEED) } else { base.rng_seed };
    let cases = if std::env::var_os("PROPTEST_CASES").is_some() { base.cases } else { cases };
    Config { cases, rng_seed, failure_persistence: None, ..base }
}

/// A directory under the system temp directory, removed on drop.
pub(crate) struct TempDir {
    path: PathBuf,
}

impl TempDir {
    pub(crate) fn new(label: &str) -> TempDir {
        static NEXT: AtomicU32 = AtomicU32::new(0);
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let path = std::env::temp_dir()
            .join(format!("hr-store-test-{}-{unique}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        TempDir { path }
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }

    /// A subdirectory path (not created).
    pub(crate) fn join(&self, name: &str) -> PathBuf {
        self.path.join(name)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        // Best effort: a leftover directory must not turn a pass into a failure.
        let _ = std::fs::remove_dir_all(&self.path);
    }
}

/// Copies every regular file of `from` into `to`, which is created.
pub(crate) fn copy_dir(from: &Path, to: &Path) {
    std::fs::create_dir_all(to).unwrap();
    for entry in std::fs::read_dir(from).unwrap() {
        let entry = entry.unwrap();
        std::fs::copy(entry.path(), to.join(entry.file_name())).unwrap();
    }
}

/// The file names in `dir`, sorted, without the writer's lock file.
pub(crate) fn file_names(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().into_string().unwrap())
        .filter(|name| name != "LOCK")
        .collect();
    names.sort();
    names
}

/// The file names in `dir` with the given extension, sorted.
pub(crate) fn files_with_extension(dir: &Path, extension: &str) -> Vec<String> {
    let suffix = format!(".{extension}");
    file_names(dir).into_iter().filter(|name| name.ends_with(&suffix)).collect()
}

/// The oid git gives a blob with this content.
pub(crate) fn git_blob_oid(content: &[u8]) -> Oid {
    let mut hasher = Sha1::new();
    hasher.update(format!("blob {}\0", content.len()));
    hasher.update(content);
    Oid::from_bytes(hasher.finalize().into())
}

/// The id LFS gives this content.
pub(crate) fn lfs_id(content: &[u8]) -> Sha256 {
    Sha256::from_bytes(<sha2::Sha256 as sha2::Digest>::digest(content).into())
}

/// The body of the git tree object with these entries, which must be in
/// git tree order.
pub(crate) fn git_tree_body(entries: &[TreeEntry]) -> Vec<u8> {
    let mut body = Vec::new();
    for entry in entries {
        let entry = entry.as_ref();
        body.extend_from_slice(format!("{:o} ", entry.mode().as_u32()).as_bytes());
        body.extend_from_slice(entry.name());
        body.push(0);
        body.extend_from_slice(entry.oid().as_bytes());
    }
    body
}

/// The oid git gives the tree with these entries.
pub(crate) fn git_tree_oid(entries: &[TreeEntry]) -> Oid {
    let body = git_tree_body(entries);
    let mut hasher = Sha1::new();
    hasher.update(format!("tree {}\0", body.len()));
    hasher.update(&body);
    Oid::from_bytes(hasher.finalize().into())
}

/// One tree as a test holds it: the key and the entries in tree order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Tree {
    pub(crate) oid: Oid,
    pub(crate) entries: Vec<TreeEntry>,
}

impl Tree {
    /// Sorts `entries` into git tree order, drops entries whose name
    /// repeats, and keys the tree by its real git oid.
    pub(crate) fn new(mut entries: Vec<TreeEntry>) -> Tree {
        entries.sort_by(|a, b| a.as_ref().name().cmp(b.as_ref().name()));
        entries.dedup_by(|a, b| a.as_ref().name() == b.as_ref().name());
        entries.sort_by(|a, b| a.as_ref().cmp_tree_order(&b.as_ref()));
        Tree { oid: git_tree_oid(&entries), entries }
    }

    /// The encoded record of the tree.
    pub(crate) fn record(&self) -> Vec<u8> {
        let mut builder = RecordBuilder::new();
        for entry in &self.entries {
            builder.push(&entry.as_ref()).unwrap();
        }
        builder.finish(&self.oid).unwrap().to_vec()
    }
}

/// A deterministic tree for tests that need many: `seed` picks the names,
/// kinds and sizes of `width` entries.
pub(crate) fn synthetic_tree(seed: u64, width: usize) -> Tree {
    let mut state = seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let mut entries = Vec::with_capacity(width);
    for i in 0..width {
        let r = next();
        let mut oid = [0u8; 20];
        oid[..8].copy_from_slice(&r.to_le_bytes());
        oid[8..16].copy_from_slice(&next().to_le_bytes());
        let oid = Oid::from_bytes(oid);
        let name = format!("n{i:04}-{:x}", r & 0xffff);
        let entry = match r % 7 {
            0 => TreeEntry::new(name.as_bytes(), Mode::Tree, oid, 0, None),
            1 => TreeEntry::new(name.as_bytes(), Mode::Executable, oid, r % 10_000, None),
            2 => TreeEntry::new(name.as_bytes(), Mode::Symlink, oid, r % 100, None),
            3 => {
                let sha = Sha256::from_bytes([r.to_le_bytes()[1]; 32]);
                TreeEntry::new(name.as_bytes(), Mode::Regular, oid, r % 1_000_000_007, Some(sha))
            }
            _ => TreeEntry::new(name.as_bytes(), Mode::Regular, oid, r % 100_000, None),
        };
        entries.push(entry.unwrap());
    }
    Tree::new(entries)
}

/// Deterministic blob content: `seed` picks a length up to `max_len` and
/// bytes that are partly repetitive, so some blobs compress and some do
/// not.
pub(crate) fn synthetic_blob(seed: u64, max_len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x2545_f491_4f6c_dd1d) | 1;
    let mut next = move || {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        state
    };
    let len = usize::try_from(next() % (max_len as u64 + 1)).unwrap();
    let random = seed.is_multiple_of(3);
    let mut content = Vec::with_capacity(len);
    // The seed goes first so that two seeds never give equal content.
    content.extend_from_slice(format!("{seed}:").as_bytes());
    while content.len() < len {
        if random {
            content.extend_from_slice(&next().to_le_bytes());
        } else {
            content.extend_from_slice(b"fn main() { println!(\"hello hyperrepo\"); }\n");
        }
    }
    content
}

/// The id of `content` as a git blob, or as an LFS object when `lfs`.
pub(crate) fn content_id(content: &[u8], lfs: bool) -> ContentId {
    if lfs { ContentId::Lfs(lfs_id(content)) } else { ContentId::Blob(git_blob_oid(content)) }
}

/// Checks that `snapshot` holds exactly the trees of `model`, entry for
/// entry, and answers every lookup as a linear scan of the model does.
pub(crate) fn assert_trees_match(snapshot: &TreeSnapshot, model: &BTreeMap<Oid, Tree>) {
    for (oid, tree) in model {
        assert!(snapshot.contains(oid), "{oid} should be present");
        let view = snapshot.get(oid).unwrap();
        assert_eq!(view.oid(), *oid);
        assert_eq!(view.len(), tree.entries.len());
        let stored: Vec<TreeEntry> = view.iter().map(|e| e.unwrap().to_owned()).collect();
        assert_eq!(stored, tree.entries, "entries of {oid}");
        assert_eq!(view.as_bytes(), &tree.record()[..], "record bytes of {oid}");
        view.verify_git_hash().unwrap();
        for (index, entry) in tree.entries.iter().enumerate() {
            let name = entry.as_ref().name();
            assert_eq!(view.lookup(name).unwrap(), Some(entry.as_ref()));
            assert_eq!(snapshot.lookup(oid, name).unwrap(), Some(entry.as_ref()));
            // The position a lookup reports is the entry's place in git
            // tree order, and reading that place gives the entry back.
            assert_eq!(view.position(name).unwrap(), Some(index));
            assert_eq!(view.entry(index).unwrap(), entry.as_ref());
            assert_eq!(snapshot.lookup_position(oid, name).unwrap(), Some((index, entry.as_ref())));
            // A name next to a real one must not resolve unless the model
            // holds it too.
            let mut near = name.to_vec();
            near.push(b'~');
            let expected = tree.entries.iter().find(|e| e.as_ref().name() == &near[..]);
            assert_eq!(view.lookup(&near).unwrap(), expected.map(TreeEntry::as_ref));
            let expected_at = tree.entries.iter().position(|e| e.as_ref().name() == &near[..]);
            assert_eq!(view.position(&near).unwrap(), expected_at);
        }
        assert!(view.entry(tree.entries.len()).is_err(), "no entry past the last");
    }
}

/// Checks that `oid` is reported missing, as a typed error.
pub(crate) fn assert_tree_missing(snapshot: &TreeSnapshot, oid: &Oid) {
    assert!(!snapshot.contains(oid));
    match snapshot.get(oid) {
        Err(StoreError::Missing { id }) => assert_eq!(id, hr_store::ObjectId::Tree(*oid)),
        other => panic!("expected {oid} to be missing, got {other:?}"),
    }
    assert!(snapshot.lookup(oid, b"x").unwrap_err().is_missing());
}

/// Checks that `snapshot` holds every given blob (content and whether it
/// is addressed as an LFS object) with exactly its content.
pub(crate) fn assert_blobs_match<'a>(
    snapshot: &BlobSnapshot,
    blobs: impl IntoIterator<Item = (&'a [u8], bool)>,
) {
    let mut out = vec![0xee; 3];
    for (content, lfs) in blobs {
        let id = content_id(content, lfs);
        assert!(snapshot.contains(&id), "{id:?} should be present");
        snapshot.get(&id, &mut out).unwrap();
        assert_eq!(&out[..], content, "content of {id:?}");
        let info = snapshot.info(&id).unwrap();
        assert_eq!(info.real_len, content.len() as u64);
        let frame = snapshot.frame(&id).unwrap();
        assert_eq!(frame.id(), id);
        assert_eq!(frame.real_len(), content.len() as u64);
        // The frame as it goes on the wire: a 64 byte header whose byte
        // 5 holds the flags (bit 0 zstd, bit 1 chunked), then the stored
        // bytes.
        let bytes = frame.as_bytes();
        assert_eq!((bytes.len() - 64) as u64, info.stored_len);
        assert_eq!(bytes[5] & 1 != 0, info.compressed);
        assert_eq!(bytes[5] & 2 != 0, info.chunked);
        assert_eq!(info.chunked, content.len() > 256 << 10);
        assert_ranges_match(snapshot, &id, content);
    }
}

/// Ranged reads of `id` return exactly the bytes of `content`: the whole,
/// the ends, a few places in the middle and past the end.
pub(crate) fn assert_ranges_match(snapshot: &BlobSnapshot, id: &ContentId, content: &[u8]) {
    let len = content.len();
    let step = (len / 3).max(1);
    let mut ranges = vec![(0, len), (0, len + 7), (len, 4), (len + 1, 4), (0, 0)];
    for offset in (0..len).step_by(step) {
        ranges.extend([(offset, 1), (offset, step), (offset, len)]);
    }
    for (offset, want) in ranges {
        // A canary after the range shows a write past it.
        let mut out = vec![0xa5u8; want + 1];
        let read = snapshot.read_range(id, offset as u64, &mut out[..want]).unwrap();
        let expected = content.get(offset..).map_or(&[][..], |rest| &rest[..rest.len().min(want)]);
        assert_eq!(read, expected.len(), "{id:?}: offset {offset}, want {want}");
        assert!(out[..read] == *expected, "{id:?}: offset {offset}, want {want}");
        assert_eq!(out[want], 0xa5, "{id:?}: wrote past the range");
    }
}

/// Checks that `id` is reported missing, as a typed error.
pub(crate) fn assert_blob_missing(snapshot: &BlobSnapshot, id: &ContentId) {
    assert!(!snapshot.contains(id));
    assert!(snapshot.info(id).is_none());
    let mut out = vec![1, 2, 3];
    match snapshot.get(id, &mut out) {
        Err(StoreError::Missing { id: missing }) => assert_eq!(missing, (*id).into()),
        other => panic!("expected {id:?} to be missing, got {other:?}"),
    }
    assert!(out.is_empty(), "a failed read leaves no bytes behind");
    assert!(snapshot.frame(id).unwrap_err().is_missing());
}

/// A name byte: anything but `/` and NUL, biased towards bytes that
/// matter to git's tree order (bytes below and above `/`, case pairs).
fn name_byte() -> impl Strategy<Value = u8> {
    prop_oneof![
        6 => proptest::sample::select(b"ab.-0 A\xff\x80\x01".to_vec()),
        1 => (1u8..=255).prop_map(|b| if b == b'/' { b'_' } else { b }),
    ]
}

/// A valid entry name: short, so that shared prefixes are common.
fn entry_name() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(name_byte(), 1..5).prop_map(|mut name| {
        if name == b"." || name == b".." {
            name.push(b'd');
        }
        name
    })
}

/// Any valid tree entry: every mode, sizes up to the largest a mount can
/// report, LFS ids on some regular files.
fn tree_entry() -> impl Strategy<Value = TreeEntry> {
    let mode = proptest::sample::select(Mode::ALL.to_vec());
    let size = prop_oneof![Just(0u64), 0..10_000u64, Just(u64::MAX >> 1)];
    (entry_name(), mode, any::<[u8; 20]>(), size, proptest::option::of(any::<[u8; 32]>())).prop_map(
        |(name, mode, oid, size, lfs)| {
            let is_dir = matches!(mode, Mode::Tree | Mode::Gitlink);
            let is_file = matches!(mode, Mode::Regular | Mode::Executable);
            let size = if is_dir { 0 } else { size };
            let lfs = lfs.filter(|_| is_file).map(Sha256::from_bytes);
            TreeEntry::new(&name, mode, Oid::from_bytes(oid), size, lfs).unwrap()
        },
    )
}

/// Any tree of up to `max_width` entries, the empty tree included.
pub(crate) fn any_tree(max_width: usize) -> impl Strategy<Value = Tree> {
    proptest::collection::vec(tree_entry(), 0..=max_width).prop_map(Tree::new)
}

/// Blob content with its id kind: empty, tiny, compressible and not.
pub(crate) fn any_blob() -> impl Strategy<Value = (Vec<u8>, bool)> {
    let content = prop_oneof![
        2 => proptest::collection::vec(any::<u8>(), 0..200),
        2 => (any::<u8>(), 0..3000usize).prop_map(|(byte, len)| vec![byte; len]),
        1 => (any::<u64>(), 0..2000usize).prop_map(|(seed, len)| synthetic_blob(seed, len)),
    ];
    (content, any::<bool>())
}
