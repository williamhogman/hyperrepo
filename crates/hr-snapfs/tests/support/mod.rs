//! What the tests of the core are built from: a small repository in
//! temporary stores, a core over a fake kernel, and the kernel's side of
//! the wire format.
//!
//! The repository is made with hr-store alone, so the tests need no git:
//! every tree is stored under the oid its entries hash to and every blob
//! under the id of its content, exactly as an ingest would.

#![allow(dead_code, reason = "each test binary uses its own part of the support code")]
#![allow(unreachable_pub, reason = "a module of a test binary: nothing outside it exists")]

use std::collections::{BTreeMap, HashMap};
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use hr_api::config::SnapfsConfig;
use hr_api::event::MemorySink;
use hr_common::{Counter, Counters, View};
use hr_core::{
    ContentId, InoKey, Mode, Oid, Owner, PathHash, Sha256, StatFields, TreeEntry, tree_order_cmp,
};
use hr_fuse::abi::{self, InHeader, Opcode};
use hr_fuse::fake::{FakeKernel, FakeReply};
use hr_fuse::session::Negotiated;
use hr_fuse::{FuseError, HeapMem, NodeMem, ThreadBuffers, Transport};
use hr_snapfs::core::{Handled, Miss, MissOutcome, ParkedRead};
use hr_snapfs::node::NodeTable;
use hr_snapfs::{MissHandler, Snapfs, SnapfsDeps, SnapshotCatalog};
use hr_store::{BlobStore, RecordBuilder, TreeStore, TreeView, content_id_of};

/// The view the tests look through.
pub const VIEW: View = View { contract: hr_core::STAT_CONTRACT_VERSION, uid: 1000, gid: 1001 };

/// Words of table memory a fixture reserves: room for the header, a
/// small snapshot area and a few thousand slots.
pub const TABLE_WORDS: usize = 1 << 16;

/// Snapshot entries a fixture's table holds.
pub const SNAPSHOTS: u32 = 16;

/// One thing in a directory of the fixture repository.
#[derive(Debug, Clone)]
pub enum Item {
    /// A regular file.
    File(String, Vec<u8>),
    /// An executable file.
    Exec(String, Vec<u8>),
    /// A symbolic link and its target.
    Link(String, String),
    /// A directory.
    Dir(String, Vec<Item>),
    /// A gitlink to a commit.
    Gitlink(String, Oid),
    /// A file whose blob is a git-lfs pointer that the mount resolves:
    /// the pointer text and the real content.
    Lfs(String, Vec<u8>, Vec<u8>),
    /// A regular file whose blob the store does not hold.
    Absent(String, Vec<u8>),
    /// A symbolic link whose blob the store does not hold.
    AbsentLink(String, String),
}

/// What the model knows of one path of a commit.
#[derive(Debug, Clone)]
pub struct Expected {
    /// The directory's tree, or the root tree for the empty path.
    pub entry: Option<TreeEntry>,
    /// The tree that lists the path; the root tree's own oid for the root.
    pub listed_in: Oid,
    /// For a directory: its own tree.
    pub tree: Option<Oid>,
    /// For a file or symlink: its content.
    pub content: Option<Vec<u8>>,
    /// Whether the store holds the content.
    pub present: bool,
}

/// One commit of the fixture: its id, root tree and every path.
#[derive(Debug, Clone)]
pub struct Commit {
    /// The commit id (made up: the store keys nothing by it).
    pub id: Oid,
    /// The root tree.
    pub root: Oid,
    /// Every path, the root as the empty path.
    pub paths: BTreeMap<Vec<u8>, Expected>,
}

impl Commit {
    /// The model's entry of a path.
    pub fn at(&self, path: &str) -> &Expected {
        self.paths.get(path.as_bytes()).unwrap_or_else(|| panic!("no path {path:?} in the model"))
    }

    /// What `lstat` must report for a path in [`VIEW`]: the stat contract
    /// applied to the model's entry, with the natural inode number.
    pub fn stat(&self, path: &str) -> StatFields {
        self.stat_in(path, VIEW)
    }

    /// As [`Commit::stat`], in another view.
    pub fn stat_in(&self, path: &str, view: View) -> StatFields {
        let owner = view.owner();
        if path.is_empty() {
            let key = InoKey::Dir { owner, commit: self.id, path: PathHash::ROOT };
            return StatFields::for_root_tree(&self.root, key.natural_ino(), owner).unwrap();
        }
        let expected = self.at(path);
        let entry = expected.entry.as_ref().unwrap().as_ref();
        let dir = match path.rsplit_once('/') {
            Some((dir, _)) => PathHash::of_path(dir.as_bytes()),
            None => PathHash::ROOT,
        };
        let key = entry.ino_key(owner, &self.id, &dir);
        StatFields::for_entry(&entry, key.natural_ino(), owner).unwrap()
    }
}

/// A patterned blob that does not compress to nothing: `len` bytes that
/// depend on `seed`.
pub fn pattern(seed: u32, len: usize) -> Vec<u8> {
    let mut state = seed.wrapping_mul(2_654_435_761).wrapping_add(1);
    (0..len)
        .map(|_| {
            state ^= state << 13;
            state ^= state >> 17;
            state ^= state << 5;
            (state >> 24) as u8
        })
        .collect()
}

/// The items of the first fixture commit.
pub fn tree_one() -> Vec<Item> {
    let file = |name: &str, content: &[u8]| Item::File(name.into(), content.to_vec());
    let wide = (0..300).map(|n| file(&format!("f{n:03}"), format!("file {n}\n").as_bytes()));
    vec![
        file("README.md", b"hello\n"),
        Item::Exec("run.sh".into(), b"#!/bin/sh\nexit 0\n".to_vec()),
        Item::Link("link".into(), "README.md".into()),
        Item::AbsentLink("dangling".into(), "a/target/that/is/not/here".into()),
        // Over 256 KiB: stored in chunks.
        file("big.bin", &pattern(7, 600 * 1024)),
        // One frame that compresses: a ranged read decodes it aside.
        file("text.txt", &b"the quick brown fox jumps over the lazy dog\n".repeat(2000)),
        file("empty", b""),
        file("dup-a", b"same\n"),
        file("dup-b", b"same\n"),
        Item::Lfs(
            "lfs.bin".into(),
            b"version https://git-lfs.github.com/spec/v1\noid sha256:x\nsize 3000\n".to_vec(),
            pattern(9, 3000),
        ),
        Item::Gitlink("sub".into(), Oid::from_bytes([0x5b; 20])),
        Item::Absent("absent.txt".into(), b"not here yet\n".to_vec()),
        Item::Dir(
            "src".into(),
            vec![
                file("main.rs", b"fn main() {}\n"),
                file("lib.rs", b"pub fn lib() {}\n"),
                Item::Absent("later.rs".into(), b"pub fn later() {}\n".to_vec()),
                Item::Dir("deep".into(), vec![file("mod.rs", b"mod deep;\n")]),
            ],
        ),
        Item::Dir("wide".into(), wide.collect()),
    ]
}

/// The second fixture commit: the first with one file changed at the
/// root, so that `src` and `wide` are the same trees under another root.
pub fn tree_two() -> Vec<Item> {
    let mut items = tree_one();
    items[0] = Item::File("README.md".into(), b"hello again\n".to_vec());
    items
}

/// The oid of the git tree with these entries, which must be in tree
/// order.
fn tree_oid(builder: &mut RecordBuilder, entries: &[TreeEntry]) -> Oid {
    for entry in entries {
        builder.push(&entry.as_ref()).unwrap();
    }
    let record = builder.finish(&Oid::ZERO).unwrap();
    TreeView::parse(record).unwrap().git_tree_oid().unwrap()
}

struct Builder<'s> {
    trees: hr_store::TreeBatch<'s>,
    blobs: hr_store::BlobBatch<'s>,
    records: RecordBuilder,
    paths: BTreeMap<Vec<u8>, Expected>,
}

impl Builder<'_> {
    fn blob(&mut self, content: &[u8], present: bool) -> Oid {
        let id = content_id_of(&ContentId::Blob(Oid::ZERO), content);
        if present {
            self.blobs.add(&id, content).unwrap();
        }
        match id {
            ContentId::Blob(oid) => oid,
            ContentId::Lfs(_) => unreachable!("a blob id was asked for"),
        }
    }

    /// Store the tree of `items` at `prefix` and return its oid.
    fn tree(&mut self, prefix: &str, items: &[Item]) -> Oid {
        let mut entries: Vec<(TreeEntry, Expected)> = Vec::new();
        for item in items {
            let path = |name: &str| {
                if prefix.is_empty() { name.to_owned() } else { format!("{prefix}/{name}") }
            };
            let file = |entry: TreeEntry, content: &[u8], present: bool| {
                let expected = Expected {
                    entry: Some(entry.clone()),
                    listed_in: Oid::ZERO,
                    tree: None,
                    content: Some(content.to_vec()),
                    present,
                };
                (entry, expected)
            };
            let made = match item {
                Item::File(name, content) | Item::Absent(name, content) => {
                    let present = matches!(item, Item::File(..));
                    let oid = self.blob(content, present);
                    let size = content.len() as u64;
                    let entry = TreeEntry::new(name.as_bytes(), Mode::Regular, oid, size, None);
                    file(entry.unwrap(), content, present)
                }
                Item::Exec(name, content) => {
                    let oid = self.blob(content, true);
                    let size = content.len() as u64;
                    let entry = TreeEntry::new(name.as_bytes(), Mode::Executable, oid, size, None);
                    file(entry.unwrap(), content, true)
                }
                Item::Link(name, target) | Item::AbsentLink(name, target) => {
                    let present = matches!(item, Item::Link(..));
                    let oid = self.blob(target.as_bytes(), present);
                    let size = target.len() as u64;
                    let entry = TreeEntry::new(name.as_bytes(), Mode::Symlink, oid, size, None);
                    file(entry.unwrap(), target.as_bytes(), present)
                }
                Item::Lfs(name, pointer, real) => {
                    let pointer_oid = self.blob(pointer, true);
                    let id = content_id_of(&ContentId::Lfs(Sha256::ZERO), real);
                    self.blobs.add(&id, real).unwrap();
                    let ContentId::Lfs(sha256) = id else {
                        unreachable!("an LFS id was asked for")
                    };
                    let size = real.len() as u64;
                    let entry = TreeEntry::new(
                        name.as_bytes(),
                        Mode::Regular,
                        pointer_oid,
                        size,
                        Some(sha256),
                    );
                    file(entry.unwrap(), real, true)
                }
                Item::Gitlink(name, commit) => {
                    let entry = TreeEntry::new(name.as_bytes(), Mode::Gitlink, *commit, 0, None);
                    let entry = entry.unwrap();
                    let expected = Expected {
                        entry: Some(entry.clone()),
                        listed_in: Oid::ZERO,
                        tree: None,
                        content: None,
                        present: true,
                    };
                    (entry, expected)
                }
                Item::Dir(name, below) => {
                    let oid = self.tree(&path(name), below);
                    let entry = TreeEntry::new(name.as_bytes(), Mode::Tree, oid, 0, None).unwrap();
                    let expected = Expected {
                        entry: Some(entry.clone()),
                        listed_in: Oid::ZERO,
                        tree: Some(oid),
                        content: None,
                        present: true,
                    };
                    (entry, expected)
                }
            };
            entries.push(made);
        }
        entries.sort_by(|(a, _), (b, _)| {
            let (a, b) = (a.as_ref(), b.as_ref());
            tree_order_cmp(a.name(), a.mode(), b.name(), b.mode())
        });
        let only: Vec<TreeEntry> = entries.iter().map(|(entry, _)| entry.clone()).collect();
        let oid = tree_oid(&mut self.records, &only);
        self.trees.add_entries(&oid, only.iter().map(TreeEntry::as_ref)).unwrap();
        for (entry, mut expected) in entries {
            let name = String::from_utf8(entry.as_ref().name().to_vec()).unwrap();
            let path = if prefix.is_empty() { name } else { format!("{prefix}/{name}") };
            expected.listed_in = oid;
            self.paths.insert(path.into_bytes(), expected);
        }
        oid
    }
}

/// Store a commit made of `items` and return its model.
pub fn store_commit(trees: &TreeStore, blobs: &BlobStore, id: Oid, items: &[Item]) -> Commit {
    let mut builder = Builder {
        trees: trees.batch().unwrap(),
        blobs: blobs.batch().unwrap(),
        records: RecordBuilder::new(),
        paths: BTreeMap::new(),
    };
    let root = builder.tree("", items);
    let Builder { trees, blobs, mut paths, .. } = builder;
    trees.commit().unwrap();
    blobs.commit().unwrap();
    paths.insert(
        Vec::new(),
        Expected { entry: None, listed_in: root, tree: Some(root), content: None, present: true },
    );
    Commit { id, root, paths }
}

/// The catalog of a fixture: commits are complete when the test says so.
#[derive(Debug, Default)]
pub struct Catalog {
    roots: Mutex<HashMap<Oid, Oid>>,
}

impl Catalog {
    /// Make a commit visible.
    pub fn complete(&self, commit: &Commit) {
        self.roots.lock().unwrap().insert(commit.id, commit.root);
    }

    /// Make a commit invisible again.
    pub fn drop_commit(&self, commit: &Oid) {
        self.roots.lock().unwrap().remove(commit);
    }
}

impl SnapshotCatalog for Catalog {
    fn root_tree(&self, commit: &Oid) -> Option<Oid> {
        self.roots.lock().unwrap().get(commit).copied()
    }
}

/// The miss handler of a fixture: it keeps every parked READ for the
/// test to end.
#[derive(Debug, Default)]
pub struct Misses {
    parked: Mutex<Vec<(Miss, ParkedRead)>>,
    cancelled: Mutex<Vec<u64>>,
}

impl Misses {
    /// Take every READ parked so far, oldest first.
    pub fn take(&self) -> Vec<(Miss, ParkedRead)> {
        std::mem::take(&mut self.parked.lock().unwrap())
    }

    /// Number of READs parked and not yet taken.
    pub fn len(&self) -> usize {
        self.parked.lock().unwrap().len()
    }

    /// The request keys of the READs parked and not yet taken.
    pub fn keys(&self) -> Vec<u64> {
        self.parked.lock().unwrap().iter().map(|(miss, _)| miss.key).collect()
    }

    /// The keys `cancel` was called with.
    pub fn cancelled(&self) -> Vec<u64> {
        self.cancelled.lock().unwrap().clone()
    }
}

impl MissHandler for Misses {
    fn blob_missing(&self, miss: Miss, read: ParkedRead) {
        self.parked.lock().unwrap().push((miss, read));
    }

    fn cancel(&self, key: u64) {
        self.cancelled.lock().unwrap().push(key);
        let mut parked = self.parked.lock().unwrap();
        if let Some(at) = parked.iter().position(|(miss, _)| miss.key == key) {
            let (_, read) = parked.remove(at);
            drop(parked);
            read.complete(MissOutcome::Interrupted);
        }
    }
}

/// Table memory that outlives the table: what the holder's memfd is to a
/// restarted snapfs.
#[derive(Debug, Clone)]
pub struct SharedMem(pub Arc<HeapMem>);

impl NodeMem for SharedMem {
    fn words(&self) -> &[std::sync::atomic::AtomicU64] {
        self.0.words()
    }

    fn grow(&self, words: usize) -> Result<(), FuseError> {
        self.0.grow(words)
    }

    fn reserved_words(&self) -> usize {
        self.0.reserved_words()
    }
}

/// `fuse_attr` as the kernel reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Attr {
    pub ino: u64,
    pub size: u64,
    pub blocks: u64,
    pub atime: u64,
    pub mtime: u64,
    pub ctime: u64,
    pub atimensec: u32,
    pub mtimensec: u32,
    pub ctimensec: u32,
    pub mode: u32,
    pub nlink: u32,
    pub uid: u32,
    pub gid: u32,
    pub rdev: u32,
    pub blksize: u32,
    pub flags: u32,
}

fn u32_at(bytes: &[u8], at: usize) -> u32 {
    u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap())
}

fn u64_at(bytes: &[u8], at: usize) -> u64 {
    u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap())
}

impl Attr {
    /// Decode the 88 bytes of a `fuse_attr`.
    pub fn parse(bytes: &[u8]) -> Attr {
        assert_eq!(bytes.len(), abi::ATTR_LEN);
        Attr {
            ino: u64_at(bytes, 0),
            size: u64_at(bytes, 8),
            blocks: u64_at(bytes, 16),
            atime: u64_at(bytes, 24),
            mtime: u64_at(bytes, 32),
            ctime: u64_at(bytes, 40),
            atimensec: u32_at(bytes, 48),
            mtimensec: u32_at(bytes, 52),
            ctimensec: u32_at(bytes, 56),
            mode: u32_at(bytes, 60),
            nlink: u32_at(bytes, 64),
            uid: u32_at(bytes, 68),
            gid: u32_at(bytes, 72),
            rdev: u32_at(bytes, 76),
            blksize: u32_at(bytes, 80),
            flags: u32_at(bytes, 84),
        }
    }

    /// The fields of the stat contract, as the kernel would report them.
    pub fn stat_fields(&self) -> StatFields {
        StatFields {
            ino: self.ino,
            mode: self.mode,
            size: self.size,
            mtime_sec: i64::try_from(self.mtime).unwrap(),
            ctime_sec: i64::try_from(self.ctime).unwrap(),
            uid: self.uid,
            gid: self.gid,
        }
    }

    /// Check every field of the attribute against the stat contract's
    /// fields and the constants the contract leaves to the mount.
    pub fn assert_is(&self, expected: &StatFields, what: &str) {
        assert_eq!(self.stat_fields(), *expected, "{what}");
        let directory = expected.mode & 0o170_000 == 0o040_000;
        assert_eq!(self.nlink, if directory { 2 } else { 1 }, "{what}: nlink");
        assert_eq!(self.blocks, expected.size.div_ceil(512), "{what}: blocks");
        assert_eq!(self.atime, self.mtime, "{what}: atime");
        assert_eq!((self.atimensec, self.mtimensec, self.ctimensec), (0, 0, 0), "{what}: nsec");
        assert_eq!((self.rdev, self.blksize, self.flags), (0, 4096, 0), "{what}");
    }
}

/// `fuse_entry_out` as the kernel reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub nodeid: u64,
    pub generation: u64,
    pub entry_valid: u64,
    pub attr_valid: u64,
    pub entry_valid_nsec: u32,
    pub attr_valid_nsec: u32,
    pub attr: Attr,
}

impl Entry {
    /// Decode the 128 bytes of a `fuse_entry_out`.
    pub fn parse(bytes: &[u8]) -> Entry {
        assert_eq!(bytes.len(), abi::ENTRY_OUT_LEN);
        Entry {
            nodeid: u64_at(bytes, 0),
            generation: u64_at(bytes, 8),
            entry_valid: u64_at(bytes, 16),
            attr_valid: u64_at(bytes, 24),
            entry_valid_nsec: u32_at(bytes, 32),
            attr_valid_nsec: u32_at(bytes, 36),
            attr: Attr::parse(&bytes[40..]),
        }
    }

    /// Whether the entry is a negative one: no node, cached for ever.
    pub fn is_negative(&self) -> bool {
        self.nodeid == 0 && self.entry_valid == u64::MAX
    }
}

/// One entry of a READDIR or READDIRPLUS reply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Dirent {
    /// The entry part, for READDIRPLUS.
    pub entry: Option<Entry>,
    pub ino: u64,
    pub off: u64,
    pub kind: u32,
    pub name: Vec<u8>,
}

/// Decode a READDIR (`plus` false) or READDIRPLUS reply payload.
pub fn parse_dirents(mut payload: &[u8], plus: bool) -> Vec<Dirent> {
    let mut out = Vec::new();
    while !payload.is_empty() {
        let entry = if plus {
            let entry = Entry::parse(&payload[..abi::ENTRY_OUT_LEN]);
            payload = &payload[abi::ENTRY_OUT_LEN..];
            Some(entry)
        } else {
            None
        };
        let namelen = u32_at(payload, 16) as usize;
        let name = payload[24..24 + namelen].to_vec();
        out.push(Dirent {
            entry,
            ino: u64_at(payload, 0),
            off: u64_at(payload, 8),
            kind: u32_at(payload, 20),
            name,
        });
        let whole = 24 + namelen.next_multiple_of(8);
        assert!(payload[24 + namelen..whole].iter().all(|byte| *byte == 0), "padding");
        payload = &payload[whole..];
    }
    out
}

/// The body of a READ, READDIR or READDIRPLUS request: `fuse_read_in`.
pub fn read_in(offset: u64, size: u32) -> [u8; 40] {
    let mut body = [0u8; 40];
    body[8..16].copy_from_slice(&offset.to_le_bytes());
    body[16..20].copy_from_slice(&size.to_le_bytes());
    body
}

/// A whole request as the kernel writes it.
pub fn request_bytes(opcode: Opcode, unique: u64, nodeid: u64, body: &[u8]) -> Vec<u8> {
    let len = u32::try_from(abi::IN_HEADER_LEN + body.len()).unwrap();
    let header = InHeader { len, opcode, unique, nodeid, uid: 0, gid: 0, pid: 1 };
    let mut request = header.encode().to_vec();
    request.extend_from_slice(body);
    request
}

/// A core over a fixture repository and a fake kernel.
pub struct Fixture {
    pub dir: PathBuf,
    pub fs: Arc<Snapfs>,
    pub kernel: Arc<FakeKernel>,
    pub transport: Arc<dyn Transport>,
    pub buffers: ThreadBuffers,
    pub trees: Arc<TreeStore>,
    pub blobs: Arc<BlobStore>,
    pub catalog: Arc<Catalog>,
    pub misses: Arc<Misses>,
    pub counters: Arc<Counters>,
    pub mem: Arc<HeapMem>,
    /// The two commits of the fixture, both complete.
    pub one: Commit,
    pub two: Commit,
}

static NEXT: AtomicU64 = AtomicU64::new(0);

/// What INIT would have negotiated.
pub fn negotiated() -> Negotiated {
    Negotiated {
        minor: 44,
        flags: abi::init_flags::REQUIRED,
        max_read: 1 << 20,
        max_pages: 256,
        max_background: 256,
        congestion_threshold: 192,
    }
}

impl Fixture {
    /// A fixture in a fresh temporary directory, with both commits
    /// stored and visible, and `descriptors` cloned descriptors.
    pub fn new(name: &str, descriptors: usize) -> Fixture {
        let unique = NEXT.fetch_add(1, Ordering::Relaxed);
        let dir = std::env::temp_dir()
            .join(format!("hr-snapfs-test-{name}-{}-{unique}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        let trees = Arc::new(TreeStore::open(&dir.join("trees")).unwrap());
        let blobs = Arc::new(BlobStore::open(&dir.join("blobs")).unwrap());
        let one = store_commit(&trees, &blobs, Oid::from_bytes([0xc1; 20]), &tree_one());
        let two = store_commit(&trees, &blobs, Oid::from_bytes([0xc2; 20]), &tree_two());
        let catalog = Arc::new(Catalog::default());
        catalog.complete(&one);
        catalog.complete(&two);
        let misses = Arc::new(Misses::default());
        let counters = Arc::new(Counters::new());
        let mem = Arc::new(HeapMem::new(TABLE_WORDS));
        let kernel = FakeKernel::new(descriptors);
        let transport = kernel.transport(0);
        let fs = Fixture::core(&mem, &trees, &blobs, &catalog, &misses, &counters);
        Fixture {
            dir,
            fs,
            kernel,
            transport,
            buffers: ThreadBuffers::new(),
            trees,
            blobs,
            catalog,
            misses,
            counters,
            mem,
            one,
            two,
        }
    }

    fn core(
        mem: &Arc<HeapMem>,
        trees: &Arc<TreeStore>,
        blobs: &Arc<BlobStore>,
        catalog: &Arc<Catalog>,
        misses: &Arc<Misses>,
        counters: &Arc<Counters>,
    ) -> Arc<Snapfs> {
        let deps = SnapfsDeps {
            trees: Arc::clone(trees),
            blobs: Arc::clone(blobs),
            nodes: NodeTable::open(Box::new(SharedMem(Arc::clone(mem))), 1, SNAPSHOTS).unwrap(),
            catalog: Arc::clone(catalog) as Arc<dyn SnapshotCatalog>,
            misses: Arc::clone(misses) as Arc<dyn MissHandler>,
            counters: Arc::clone(counters),
            events: Arc::new(MemorySink::default()),
        };
        Snapfs::new(deps, negotiated(), SnapfsConfig::default()).unwrap()
    }

    /// Replace the core by a new one over the same table memory and the
    /// same stores: what a restart of snapfs is to the kernel.
    pub fn restart(&mut self) {
        self.fs = Fixture::core(
            &self.mem,
            &self.trees,
            &self.blobs,
            &self.catalog,
            &self.misses,
            &self.counters,
        );
    }

    /// The value of a counter.
    pub fn count(&self, counter: Counter) -> u64 {
        self.counters.get(counter)
    }

    /// Send a request through the fake kernel on the fixture's own
    /// descriptor and return what the core did with it and the reply the
    /// kernel accepted, if any.
    pub fn send(
        &mut self,
        opcode: Opcode,
        nodeid: u64,
        body: &[u8],
    ) -> (Handled, Option<FakeReply>) {
        let transport = Arc::clone(&self.transport);
        self.send_on(&transport, opcode, nodeid, body)
    }

    /// As [`Fixture::send`], on another descriptor.
    pub fn send_on(
        &mut self,
        transport: &Arc<dyn Transport>,
        opcode: Opcode,
        nodeid: u64,
        body: &[u8],
    ) -> (Handled, Option<FakeReply>) {
        let unique = self.kernel.request(opcode, nodeid, body);
        let mut request = vec![0u8; abi::MIN_READ_BUFFER];
        let len = transport.recv(&mut request).unwrap();
        let handled = self.fs.handle(&request[..len], &mut self.buffers, transport);
        if handled == Handled::Reply {
            transport.send(&[&self.buffers.reply]).unwrap();
        }
        (handled, self.kernel.reply(unique))
    }

    /// A request that must be answered: its error (0 or a negated errno)
    /// and its payload.
    pub fn call(&mut self, opcode: Opcode, nodeid: u64, body: &[u8]) -> (i32, Vec<u8>) {
        let (handled, reply) = self.send(opcode, nodeid, body);
        assert_eq!(handled, Handled::Reply, "{opcode:?}");
        let reply = reply.unwrap();
        assert_eq!(reply.header.len as usize, abi::OUT_HEADER_LEN + reply.payload.len());
        (reply.header.error, reply.payload)
    }

    /// LOOKUP: the entry, or the negated errno.
    pub fn lookup(&mut self, parent: u64, name: &str) -> Result<Entry, i32> {
        let mut body = name.as_bytes().to_vec();
        body.push(0);
        let (error, payload) = self.call(Opcode::Lookup, parent, &body);
        if error == 0 { Ok(Entry::parse(&payload)) } else { Err(error) }
    }

    /// GETATTR: the attributes and their timeout, or the negated errno.
    pub fn getattr(&mut self, ino: u64) -> Result<(u64, Attr), i32> {
        let (error, payload) = self.call(Opcode::Getattr, ino, &[0; 16]);
        if error != 0 {
            return Err(error);
        }
        assert_eq!(payload.len(), abi::ATTR_OUT_LEN);
        Ok((u64_at(&payload, 0), Attr::parse(&payload[16..])))
    }

    /// READ: the bytes, or the negated errno.
    pub fn read(&mut self, ino: u64, offset: u64, size: u32) -> Result<Vec<u8>, i32> {
        let (error, payload) = self.call(Opcode::Read, ino, &read_in(offset, size));
        if error == 0 { Ok(payload) } else { Err(error) }
    }

    /// READDIRPLUS or READDIR: the entries, or the negated errno.
    pub fn readdir(
        &mut self,
        ino: u64,
        offset: u64,
        size: u32,
        plus: bool,
    ) -> Result<Vec<Dirent>, i32> {
        let opcode = if plus { Opcode::Readdirplus } else { Opcode::Readdir };
        let (error, payload) = self.call(opcode, ino, &read_in(offset, size));
        if error != 0 {
            return Err(error);
        }
        assert!(payload.len() <= size as usize, "a reply larger than the caller's buffer");
        Ok(parse_dirents(&payload, plus))
    }

    /// The whole listing of a directory, read in replies of `size` bytes.
    pub fn list(&mut self, ino: u64, size: u32, plus: bool) -> Vec<Dirent> {
        let mut all: Vec<Dirent> = Vec::new();
        loop {
            let offset = all.last().map_or(0, |last| last.off);
            let more = self.readdir(ino, offset, size, plus).unwrap();
            if more.is_empty() {
                return all;
            }
            all.extend(more);
        }
    }

    /// FORGET: `count` lookups of a node.
    pub fn forget(&mut self, ino: u64, count: u64) {
        let (handled, reply) = self.send(Opcode::Forget, ino, &count.to_le_bytes());
        assert_eq!((handled, reply), (Handled::NoReply, None));
    }

    /// The node of a view directory.
    pub fn view(&mut self, view: View) -> u64 {
        self.lookup(abi::ROOT_ID, &view.to_string()).unwrap().nodeid
    }

    /// The node of a commit's root in a view.
    pub fn commit_root(&mut self, view: View, commit: &Commit) -> u64 {
        let parent = self.view(view);
        self.lookup(parent, &commit.id.to_string()).unwrap().nodeid
    }

    /// Walk to a path of a commit in [`VIEW`], one LOOKUP per level, and
    /// return the last entry.
    pub fn walk(&mut self, commit: &Commit, path: &str) -> Entry {
        self.walk_in(VIEW, commit, path)
    }

    /// As [`Fixture::walk`], in another view.
    pub fn walk_in(&mut self, view: View, commit: &Commit, path: &str) -> Entry {
        let parent = self.view(view);
        let mut entry = self.lookup(parent, &commit.id.to_string()).unwrap();
        for name in path.split('/').filter(|name| !name.is_empty()) {
            entry = self.lookup(entry.nodeid, name).unwrap();
        }
        entry
    }
}

impl Drop for Fixture {
    fn drop(&mut self) {
        // Parked reads hold the core; end them before the stores go.
        for (_, read) in self.misses.take() {
            read.abandon();
        }
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// The view of the tests that mount for real: [`VIEW`] where every
/// owner exists. In a user namespace of one identity (an unprivileged user namespace) it is
/// the view of the one owner there is: the kernel shows every other
/// owner as the overflow id, and the daemon serves no view of one.
pub fn mounted_view() -> View {
    let (uid, gid) = hr_testkit::privilege::owner_here((VIEW.uid, VIEW.gid));
    View { uid, gid, ..VIEW }
}

/// The owner of [`VIEW`].
pub fn owner() -> Owner {
    VIEW.owner()
}
