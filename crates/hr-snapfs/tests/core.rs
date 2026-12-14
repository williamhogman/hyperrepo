//! The request core over a fake kernel: every opcode, in the bytes the
//! kernel would write and read.

// Helpers outside a test function unwrap too: a failed step of a test is
// a failed test.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use hr_common::{Counter, View};
use hr_core::{ContentId, InoClass, InoKey, Oid, PathHash, StatFields, replacement_ino};
use hr_fuse::abi::{self, Errno, Opcode, OutHeader};
use hr_fuse::fake::FakeKernel;
use hr_fuse::holder::RequestAge;
use hr_fuse::{HeapMem, NodeMem, ThreadBuffers, Transport, TransportError};
use hr_snapfs::core::{Handled, MissOutcome, serve};
use hr_snapfs::node::{NewNode, NodeKind, NodeTable, view_dir_key};
use hr_store::BlobEncoder;

use support::{Fixture, SharedMem, VIEW, read_in, request_bytes};

const FOREVER: u64 = u64::MAX;

fn errno(errno: Errno) -> i32 {
    -errno.0
}

#[test]
fn the_namespace_is_a_view_then_a_commit() {
    let mut fx = Fixture::new("namespace", 1);
    let one = fx.one.clone();

    // The mount root is a directory of root's.
    let (valid, root) = fx.getattr(abi::ROOT_ID).unwrap();
    assert_eq!(valid, FOREVER);
    assert_eq!((root.ino, root.mode, root.uid, root.gid, root.nlink), (1, 0o040_755, 0, 0, 2));

    // A view of this build's contract is a directory of the view's owner.
    let view = fx.lookup(abi::ROOT_ID, "v1-1000-1001").unwrap();
    let key = view_dir_key(VIEW);
    assert_eq!(view.nodeid, key.natural_ino());
    assert_eq!((view.entry_valid, view.attr_valid, view.generation), (FOREVER, FOREVER, 0));
    let expected = StatFields::for_root_tree(&Oid::ZERO, view.nodeid, VIEW.owner()).unwrap();
    view.attr.assert_is(&expected, "view directory");
    assert_eq!((view.attr.uid, view.attr.gid, view.attr.mode), (1000, 1001, 0o040_755));
    fx.getattr(view.nodeid).unwrap().1.assert_is(&expected, "view directory, GETATTR");

    // Any other name at the root is absent, and not cached as absent: a
    // later snapfs may serve it.
    for name in ["v2-1000-1001", "v01-1000-1001", "v1-1000", "lost+found", "v1-1000-1001-0"] {
        assert_eq!(fx.lookup(abi::ROOT_ID, name), Err(errno(Errno::ENOENT)), "{name}");
    }

    // A commit whose trees are complete is a directory under its view.
    let root = fx.lookup(view.nodeid, &one.id.to_string()).unwrap();
    let key = InoKey::Dir { owner: VIEW.owner(), commit: one.id, path: PathHash::ROOT };
    assert_eq!(root.nodeid, key.natural_ino());
    assert_eq!((root.entry_valid, root.attr_valid), (FOREVER, FOREVER));
    root.attr.assert_is(&one.stat(""), "commit root");
    fx.getattr(root.nodeid).unwrap().1.assert_is(&one.stat(""), "commit root, GETATTR");

    // An incomplete commit is absent with no timeout, so that it is asked
    // again; it appears when its closure is complete.
    let later = support::store_commit(&fx.trees, &fx.blobs, Oid::from_bytes([0xc3; 20]), &[]);
    assert_eq!(fx.lookup(view.nodeid, &later.id.to_string()), Err(errno(Errno::ENOENT)));
    fx.catalog.complete(&later);
    let appeared = fx.lookup(view.nodeid, &later.id.to_string()).unwrap();
    appeared.attr.assert_is(&later.stat(""), "the commit that became complete");

    // One commit has one name.
    let upper = one.id.to_string().to_uppercase();
    assert_eq!(fx.lookup(view.nodeid, &upper), Err(errno(Errno::ENOENT)));
    assert_eq!(fx.lookup(view.nodeid, "HEAD"), Err(errno(Errno::ENOENT)));
    assert_eq!(fx.lookup(view.nodeid, &one.id.to_string()[..39]), Err(errno(Errno::ENOENT)));

    // Neither level lists anything: a commit is reached by name.
    for dir in [abi::ROOT_ID, view.nodeid] {
        let names: Vec<Vec<u8>> =
            fx.list(dir, 4096, true).into_iter().map(|entry| entry.name).collect();
        assert_eq!(names, [b".".to_vec(), b"..".to_vec()]);
    }
    assert_eq!(fx.count(Counter::SnapfsLookupNegative), 0);
    assert_eq!(fx.count(Counter::SnapfsEio), 0);
}

#[test]
fn every_stat_field_is_the_stat_contracts() {
    let mut fx = Fixture::new("stat", 1);
    for commit in [fx.one.clone(), fx.two.clone()] {
        let paths: Vec<String> =
            commit.paths.keys().map(|path| String::from_utf8(path.clone()).unwrap()).collect();
        assert!(paths.len() > 310);
        for path in &paths {
            let expected = commit.stat(path);
            // LOOKUP, by walking from the root.
            let entry = fx.walk(&commit, path);
            assert_eq!(entry.nodeid, expected.ino, "{path}");
            assert_eq!(entry.nodeid, entry.attr.ino, "{path}");
            assert_eq!((entry.entry_valid, entry.attr_valid), (FOREVER, FOREVER), "{path}");
            assert_eq!(
                (entry.generation, entry.entry_valid_nsec, entry.attr_valid_nsec),
                (0, 0, 0)
            );
            entry.attr.assert_is(&expected, path);
            // GETATTR, from the node id alone.
            let (valid, attr) = fx.getattr(entry.nodeid).unwrap();
            assert_eq!(valid, FOREVER);
            attr.assert_is(&expected, path);
            // What git would store in its index after this lstat is what
            // the index writer stores with no mount at all.
            if let Some(model) = commit.at(path).entry.as_ref().filter(|_| !path.is_empty()) {
                let dir = match path.rsplit_once('/') {
                    Some((dir, _)) => PathHash::of_path(dir.as_bytes()),
                    None => PathHash::ROOT,
                };
                let index = hr_core::IndexStat::for_entry(&model.as_ref(), &dir, VIEW.owner());
                if let Some(index) = index {
                    assert_eq!(attr.stat_fields().index_stat(), index, "{path}");
                }
            }
        }
    }
    // The kinds, by their mode and size: the contract's table.
    let one = fx.one.clone();
    let mode_and_size = |fx: &mut Fixture, path: &str| {
        let attr = fx.walk(&one, path).attr;
        (attr.mode, attr.size)
    };
    assert_eq!(mode_and_size(&mut fx, "README.md"), (0o100_644, 6));
    assert_eq!(mode_and_size(&mut fx, "run.sh"), (0o100_755, 17));
    assert_eq!(mode_and_size(&mut fx, "link"), (0o120_777, 9));
    assert_eq!(mode_and_size(&mut fx, "src"), (0o040_755, 0));
    assert_eq!(mode_and_size(&mut fx, "sub"), (0o040_755, 0));
    assert_eq!(mode_and_size(&mut fx, "empty"), (0o100_644, 0));
    // An LFS file reports the size of its content, not of its pointer.
    assert_eq!(mode_and_size(&mut fx, "lfs.bin"), (0o100_644, 3000));
    assert_eq!(fx.count(Counter::SnapfsEio), 0);
}

#[test]
fn two_views_give_two_nodes_with_their_own_owners() {
    let mut fx = Fixture::new("views", 1);
    let one = fx.one.clone();
    let other = View { contract: VIEW.contract, uid: 2000, gid: 2002 };
    for path in ["", "README.md", "src", "src/main.rs", "link", "sub"] {
        let here = fx.walk(&one, path);
        let there = fx.walk_in(other, &one, path);
        assert_ne!(here.nodeid, there.nodeid, "{path}");
        here.attr.assert_is(&one.stat(path), path);
        there.attr.assert_is(&one.stat_in(path, other), path);
        assert_eq!((there.attr.uid, there.attr.gid), (2000, 2002), "{path}");
        // GETATTR knows the owner from the node id alone.
        let (_, attr) = fx.getattr(there.nodeid).unwrap();
        assert_eq!((attr.uid, attr.gid), (2000, 2002), "{path}");
    }
    // The content is the same blob, read through either node.
    let here = fx.walk(&one, "README.md").nodeid;
    let there = fx.walk_in(other, &one, "README.md").nodeid;
    assert_eq!(fx.read(here, 0, 4096).unwrap(), b"hello\n");
    assert_eq!(fx.read(there, 0, 4096).unwrap(), b"hello\n");
}

#[test]
fn a_file_is_one_node_in_every_commit_and_a_directory_is_not() {
    let mut fx = Fixture::new("sharing", 1);
    let (one, two) = (fx.one.clone(), fx.two.clone());
    // Unchanged files: one node, whether their directory's tree is the
    // same (src) or another (the root, where README.md changed).
    for path in ["src/main.rs", "src/deep/mod.rs", "run.sh", "big.bin", "link", "lfs.bin"] {
        assert_eq!(fx.walk(&one, path).nodeid, fx.walk(&two, path).nodeid, "{path}");
    }
    // The changed file is another node; so is every directory, although
    // `src` is the same tree in both commits.
    for path in ["README.md", "", "src", "src/deep", "wide", "sub"] {
        assert_ne!(fx.walk(&one, path).nodeid, fx.walk(&two, path).nodeid, "{path}");
    }
    assert_eq!(one.at("src").tree, two.at("src").tree);
    // Equal content at two paths is two nodes (INV-INODE-UNIQUE): a write
    // through one name must not show through the other.
    let (a, b) = (fx.walk(&one, "dup-a"), fx.walk(&one, "dup-b"));
    assert_ne!(a.nodeid, b.nodeid);
    let blob = |path: &str| *one.at(path).entry.as_ref().unwrap().as_ref().oid();
    assert_eq!(blob("dup-a"), blob("dup-b"));
    // No two paths of a commit share a node.
    let mut seen = std::collections::HashMap::new();
    for path in one.paths.keys() {
        let path = String::from_utf8(path.clone()).unwrap();
        let ino = fx.walk(&one, &path).nodeid;
        assert_eq!(seen.insert(ino, path.clone()), None, "{path}");
    }
    assert_eq!(fx.count(Counter::SnapfsNodesReplaced), 0);
}

#[test]
fn an_absent_name_is_a_negative_entry_for_ever() {
    let mut fx = Fixture::new("negative", 1);
    let one = fx.one.clone();
    let root = fx.walk(&one, "").nodeid;
    let src = fx.walk(&one, "src").nodeid;
    let before = fx.count(Counter::SnapfsLookupNegative);
    for (parent, name) in [(root, ".gitignore"), (src, ".rgignore"), (root, "README.md~")] {
        let entry = fx.lookup(parent, name).unwrap();
        assert!(entry.is_negative(), "{name}");
        assert_eq!(entry.attr_valid, 0, "{name}");
    }
    // A gitlink is an empty directory.
    let sub = fx.walk(&one, "sub").nodeid;
    assert!(fx.lookup(sub, "anything").unwrap().is_negative());
    assert_eq!(fx.count(Counter::SnapfsLookupNegative) - before, 4);
    // A file has no entries; an id the table does not hold is stale.
    let file = fx.walk(&one, "README.md").nodeid;
    assert_eq!(fx.lookup(file, "x"), Err(errno(Errno::ENOTDIR)));
    assert_eq!(fx.lookup(1 << 60, "x"), Err(errno(Errno::ESTALE)));
    assert_eq!(fx.getattr((1 << 61) + 5), Err(errno(Errno::ESTALE)));
    // A name no directory can hold.
    assert_eq!(fx.lookup(root, &"n".repeat(256)), Err(-36));
    assert!(fx.lookup(root, &"n".repeat(255)).unwrap().is_negative());
    assert_eq!(fx.count(Counter::SnapfsEio), 0);
}

#[test]
fn readdirplus_lists_a_tree_in_git_order_and_counts_every_entry() {
    let mut fx = Fixture::new("readdir", 1);
    let one = fx.one.clone();
    let root = fx.walk(&one, "");
    let wide = fx.walk(&one, "wide");
    let live = fx.fs.deps().nodes.len();

    // 300 files through a buffer that holds about 25 of them.
    let listing = fx.list(wide.nodeid, 4096, true);
    assert_eq!(listing.len(), 302);
    assert!(fx.count(Counter::SnapfsReaddirplus) >= 12);
    for (index, entry) in listing.iter().enumerate() {
        assert_eq!(entry.off, index as u64 + 1);
    }
    // `.` and `..`: named, typed, and without a node of their own, so
    // that the kernel takes no reference for them.
    let (dot, dotdot) = (&listing[0], &listing[1]);
    assert_eq!((dot.name.as_slice(), dot.ino, dot.kind), (&b"."[..], wide.nodeid, 4));
    assert_eq!((dotdot.name.as_slice(), dotdot.ino, dotdot.kind), (&b".."[..], root.nodeid, 4));
    assert_eq!((dot.entry.unwrap().nodeid, dotdot.entry.unwrap().nodeid), (0, 0));
    assert_eq!(dot.entry.unwrap().entry_valid, 0);
    // The entries, in the tree's order, each with its full attributes.
    for (n, entry) in listing[2..].iter().enumerate() {
        let path = format!("wide/f{n:03}");
        assert_eq!(entry.name, format!("f{n:03}").into_bytes());
        let plus = entry.entry.unwrap();
        assert_eq!((plus.entry_valid, plus.attr_valid), (FOREVER, FOREVER));
        assert_eq!((entry.ino, entry.kind), (plus.nodeid, 8));
        plus.attr.assert_is(&one.stat(&path), &path);
    }
    assert_eq!(fx.count(Counter::SnapfsDirEntries), 300);
    // Every entry is a lookup the kernel holds: one FORGET each lets the
    // node go, and not before.
    assert_eq!(fx.fs.deps().nodes.len(), live + 300);
    for entry in &listing[2..] {
        fx.forget(entry.ino, 1);
    }
    assert_eq!(fx.fs.deps().nodes.len(), live);

    // The root, in one reply: files, a symlink, directories and the
    // gitlink, in git's tree order, where `src` sorts as `src/`.
    let listing = fx.list(root.nodeid, 1 << 16, true);
    let names: Vec<String> =
        listing.iter().map(|entry| String::from_utf8(entry.name.clone()).unwrap()).collect();
    let expected = [
        ".",
        "..",
        "README.md",
        "absent.txt",
        "big.bin",
        "dangling",
        "dup-a",
        "dup-b",
        "empty",
        "lfs.bin",
        "link",
        "run.sh",
        "src",
        "sub",
        "text.txt",
        "wide",
    ];
    assert_eq!(names, expected);
    let kinds: Vec<u32> = listing[2..].iter().map(|entry| entry.kind).collect();
    assert_eq!(kinds, [8, 8, 8, 10, 8, 8, 8, 8, 10, 8, 4, 4, 8, 4]);
    for entry in &listing[2..] {
        let path = String::from_utf8(entry.name.clone()).unwrap();
        entry.entry.unwrap().attr.assert_is(&one.stat(&path), &path);
    }
    // `..` of a commit's root is its view directory; of a view, the root.
    let view = fx.view(VIEW);
    assert_eq!(listing[1].ino, view);
    assert_eq!(fx.list(view, 4096, true)[1].ino, abi::ROOT_ID);

    // A gitlink lists nothing; a file is not a directory.
    let sub = fx.walk(&one, "sub").nodeid;
    assert_eq!(fx.list(sub, 4096, true).len(), 2);
    let file = fx.walk(&one, "README.md").nodeid;
    assert_eq!(fx.readdir(file, 0, 4096, true), Err(errno(Errno::ENOTDIR)));
    assert_eq!(fx.readdir(1 << 61, 0, 4096, true), Err(errno(Errno::ESTALE)));
    // A buffer that holds no entry is the caller's mistake, not an end.
    assert_eq!(fx.readdir(wide.nodeid, 2, 100, true), Err(errno(Errno::EINVAL)));
    // Past the end there is nothing.
    assert_eq!(fx.readdir(wide.nodeid, 302, 4096, true).unwrap(), []);
    assert_eq!(fx.readdir(wide.nodeid, 9_999, 4096, true).unwrap(), []);
}

#[test]
fn readdir_lists_without_issuing_nodes() {
    let mut fx = Fixture::new("plain-readdir", 1);
    let one = fx.one.clone();
    let src = fx.walk(&one, "src");
    let live = fx.fs.deps().nodes.len();
    let listing = fx.list(src.nodeid, 4096, false);
    let names: Vec<&[u8]> = listing.iter().map(|entry| entry.name.as_slice()).collect();
    assert_eq!(names, [&b"."[..], b"..", b"deep", b"later.rs", b"lib.rs", b"main.rs"]);
    for entry in &listing[2..] {
        let path = format!("src/{}", String::from_utf8(entry.name.clone()).unwrap());
        assert_eq!(entry.ino, one.stat(&path).ino, "{path}");
        assert!(entry.entry.is_none());
    }
    assert_eq!(fx.fs.deps().nodes.len(), live);
    assert_eq!(fx.count(Counter::SnapfsReaddir), 2);
}

#[test]
fn read_returns_the_range_and_nothing_else() {
    let mut fx = Fixture::new("read", 1);
    let one = fx.one.clone();
    let content = |path: &str| one.at(path).content.clone().unwrap();
    let mut bytes = 0u64;
    let cases: [(&str, u64, u32); 16] = [
        ("README.md", 0, 4096),
        ("README.md", 2, 2),
        ("run.sh", 0, 131_072),
        ("empty", 0, 4096),
        ("lfs.bin", 0, 4096),
        ("lfs.bin", 2999, 4096),
        // One compressed frame: whole, and ranges of it.
        ("text.txt", 0, 1 << 20),
        ("text.txt", 4096, 4096),
        ("text.txt", 87_999, 10),
        // Chunked content: within a chunk, across chunks, to the end.
        ("big.bin", 0, 4096),
        ("big.bin", 262_144 - 100, 200),
        ("big.bin", 131_072, 131_072),
        ("big.bin", 0, 1 << 20),
        ("big.bin", 600 * 1024 - 5, 4096),
        // At and past the end: nothing, and no error.
        ("big.bin", 600 * 1024, 4096),
        ("README.md", 1 << 40, 4096),
    ];
    for (path, offset, size) in cases {
        let whole = content(path);
        let start = usize::try_from(offset).unwrap().min(whole.len());
        let end = (start + size as usize).min(whole.len());
        let ino = fx.walk(&one, path).nodeid;
        let read = fx.read(ino, offset, size).unwrap();
        assert!(read == whole[start..end], "{path} at {offset} for {size}");
        bytes += read.len() as u64;
    }
    assert_eq!(fx.count(Counter::SnapfsReadBytes), bytes);
    assert_eq!(fx.count(Counter::SnapfsRead), 16);
    // A request for more than a reply can carry gets what one carries.
    let big = fx.walk(&one, "big.bin").nodeid;
    assert_eq!(fx.read(big, 0, u32::MAX).unwrap().len(), 600 * 1024);

    // A symlink is read with READLINK, a file is not.
    let link = fx.walk(&one, "link").nodeid;
    assert_eq!(fx.call(Opcode::Readlink, link, &[]), (0, b"README.md".to_vec()));
    assert_eq!(fx.call(Opcode::Readlink, big, &[]).0, errno(Errno::EINVAL));
    assert_eq!(fx.read(link, 0, 4096), Err(errno(Errno::EINVAL)));
    let src = fx.walk(&one, "src").nodeid;
    assert_eq!(fx.read(src, 0, 4096), Err(errno(Errno::EISDIR)));
    assert_eq!(fx.read((1 << 60) + 9, 0, 4096), Err(errno(Errno::ESTALE)));
    assert_eq!(fx.count(Counter::SnapfsEio), 0);
    assert_eq!(fx.count(Counter::SnapfsMissParked), 0);
}

#[test]
fn a_read_of_an_absent_blob_parks_and_ends_in_one_of_four_ways() {
    let mut fx = Fixture::new("miss", 3);
    let one = fx.one.clone();
    let absent = fx.walk(&one, "absent.txt").nodeid;
    let later = fx.walk(&one, "src/later.rs").nodeid;
    let content = one.at("absent.txt").content.clone().unwrap();
    let blob = |path: &str| ContentId::Blob(*one.at(path).entry.as_ref().unwrap().as_ref().oid());
    let on = |fx: &Fixture, index: usize| fx.kernel.transport(index);

    // The READ parks: nothing is written, and the miss says what to
    // fetch, for which commit, and where its neighbours are.
    let started = Instant::now();
    let second = on(&fx, 1);
    let (handled, reply) = fx.send_on(&second, Opcode::Read, absent, &read_in(4, 4096));
    assert_eq!((handled, reply), (Handled::Parked, None));
    let (handled, _) = fx.send_on(&second, Opcode::Read, later, &read_in(0, 4096));
    assert_eq!(handled, Handled::Parked);
    let mut parked = fx.misses.take();
    assert_eq!(parked.len(), 2);
    let (miss, read) = parked.remove(0);
    assert_eq!(miss.id, blob("absent.txt"));
    assert_eq!((miss.commit, miss.dir_tree, miss.parent_tree), (one.id, one.root, None));
    assert_eq!(miss.key, read.key());
    let bound = Duration::from_millis(fx.fs.config().park_timeout_ms);
    assert!(miss.deadline >= started + bound && miss.deadline <= Instant::now() + bound);
    let (below, read_below) = parked.remove(0);
    assert_eq!(below.id, blob("src/later.rs"));
    assert_eq!(below.dir_tree, one.at("src").tree.unwrap());
    assert_eq!((below.commit, below.parent_tree), (one.id, Some(one.root)));
    assert_eq!(fx.count(Counter::SnapfsMissParked), 2);

    // 1. Content, from the shared frame of the fetch, before the store
    // has it: answered on the descriptor the READ was read from, by
    // whichever thread ends the fetch.
    let mut encoder = BlobEncoder::new();
    let encoded = encoder.encode(&miss.id, &content).unwrap();
    let frame: Arc<[u8]> = Arc::from(encoded.frame().as_bytes());
    let unique = read.unique();
    std::thread::spawn(move || read.complete(MissOutcome::Frame(frame))).join().unwrap();
    let reply = fx.kernel.reply(unique).unwrap();
    assert_eq!((reply.header.error, reply.descriptor), (0, 1));
    assert_eq!(reply.payload, content[4..]);
    assert_eq!(fx.count(Counter::SnapfsReadBytes), content.len() as u64 - 4);

    // A frame of another blob is never served as this one.
    let wrong = encoder.encode(&miss.id, &content).unwrap();
    let wrong: Arc<[u8]> = Arc::from(wrong.frame().as_bytes());
    let unique = read_below.unique();
    read_below.complete(MissOutcome::Frame(wrong));
    assert_eq!(fx.kernel.reply(unique).unwrap().header.error, errno(Errno::EIO));
    assert_eq!(fx.count(Counter::SnapfsEio), 1);

    // 2. Content, from the store, once the batch is committed.
    let third = on(&fx, 2);
    fx.send_on(&third, Opcode::Read, absent, &read_in(0, 5));
    let (_, read) = fx.misses.take().remove(0);
    let mut batch = fx.blobs.batch().unwrap();
    batch.add(&miss.id, &content).unwrap();
    batch.commit().unwrap();
    let unique = read.unique();
    read.complete(MissOutcome::Stored);
    let reply = fx.kernel.reply(unique).unwrap();
    assert_eq!(
        (reply.header.error, reply.descriptor, reply.payload),
        (0, 2, content[..5].to_vec())
    );
    // The next READ needs no fetch.
    assert_eq!(fx.read(absent, 0, 4096).unwrap(), content);

    // 3. A failed fetch, or the bound: EIO, which the kernel does not
    // cache. Before the bound it is not counted as a timeout.
    fx.send(Opcode::Read, later, &read_in(0, 4096));
    let (_, read) = fx.misses.take().remove(0);
    let unique = read.unique();
    read.complete(MissOutcome::Failed);
    assert_eq!(fx.kernel.reply(unique).unwrap().header.error, errno(Errno::EIO));
    assert_eq!(fx.count(Counter::SnapfsMissTimeouts), 0);
    // "Stored" for a blob the store still lacks is a failure too.
    fx.send(Opcode::Read, later, &read_in(0, 4096));
    let (_, read) = fx.misses.take().remove(0);
    let unique = read.unique();
    read.complete(MissOutcome::Stored);
    assert_eq!(fx.kernel.reply(unique).unwrap().header.error, errno(Errno::EIO));

    // 4. An INTERRUPT names the READ; the handler ends it with EINTR.
    let (handled, _) = fx.send(Opcode::Read, later, &read_in(0, 4096));
    assert_eq!(handled, Handled::Parked);
    let key = fx.misses.keys()[0];
    let (handled, reply) = fx.send(Opcode::Interrupt, 0, &key.to_le_bytes());
    assert_eq!((handled, reply), (Handled::NoReply, None));
    assert_eq!(fx.misses.cancelled(), [key]);
    assert_eq!(fx.kernel.reply(key).unwrap().header.error, errno(Errno::EINTR));
    assert_eq!(fx.count(Counter::SnapfsMissInterrupted), 1);
    assert_eq!(fx.count(Counter::SnapfsInterrupt), 1);

    // A drain: nothing is written, and the READ stays in flight for the
    // holder's resend.
    let (handled, _) = fx.send(Opcode::Read, later, &read_in(0, 4096));
    assert_eq!(handled, Handled::Parked);
    let replies = fx.kernel.reply_count();
    let (_, read) = fx.misses.take().remove(0);
    read.abandon();
    assert_eq!((fx.kernel.reply_count(), fx.kernel.in_flight()), (replies, 1));
    assert_eq!(fx.count(Counter::SnapfsMissAbandoned), 1);
    assert!(fx.fs.parked_ages(Instant::now()).is_empty());
    assert_eq!(fx.kernel.rejected(), 0);
}

#[test]
fn a_symlink_whose_blob_is_absent_parks_like_a_read() {
    let mut fx = Fixture::new("readlink-miss", 1);
    let one = fx.one.clone();
    let target = one.at("dangling").content.clone().unwrap();
    let link = fx.walk(&one, "dangling");
    assert_eq!((link.attr.mode, link.attr.size), (0o120_777, target.len() as u64));
    let (handled, reply) = fx.send(Opcode::Readlink, link.nodeid, &[]);
    assert_eq!((handled, reply), (Handled::Parked, None));
    let (miss, read) = fx.misses.take().remove(0);
    assert_eq!((miss.commit, miss.dir_tree, miss.parent_tree), (one.id, one.root, None));
    let mut encoder = BlobEncoder::new();
    let encoded = encoder.encode(&miss.id, &target).unwrap();
    let unique = read.unique();
    read.complete(MissOutcome::Frame(Arc::from(encoded.frame().as_bytes())));
    let reply = fx.kernel.reply(unique).unwrap();
    assert_eq!((reply.header.error, reply.payload), (0, target));
    assert_eq!(fx.count(Counter::SnapfsReadlink), 1);
}

/// One request by the caller `pid`, through the request path. With
/// `at_its_bound` the core is first told an age for it, as the holder
/// tells it for a request it kept: the request has then waited out the
/// park timeout when it parks.
fn ask_as(
    fx: &mut Fixture,
    pid: u32,
    (opcode, nodeid, body): (Opcode, u64, &[u8]),
    at_its_bound: bool,
) -> (Handled, u64) {
    let unique = fx.kernel.request(opcode, nodeid, body);
    if at_its_bound {
        let age_ms = u32::try_from(fx.fs.config().park_timeout_ms).unwrap();
        let age = RequestAge { key: abi::request_key(unique), age_ms };
        fx.fs.seed_ages(&[age], Instant::now());
    }
    let mut request = vec![0u8; abi::MIN_READ_BUFFER];
    let len = fx.transport.recv(&mut request).unwrap();
    // The caller's pid, in the header the kernel wrote.
    request[32..36].copy_from_slice(&pid.to_le_bytes());
    let transport = Arc::clone(&fx.transport);
    let handled = fx.fs.handle(&request[..len], &mut fx.buffers, &transport);
    if handled == Handled::Reply {
        transport.send(&[&fx.buffers.reply]).unwrap();
    }
    (handled, unique)
}

/// The error of a READ that failed at its bound is not cached (ADR 0009,
/// item 1): the next READ of that node parks and a fetch is made for
/// it, whoever asks and however soon. The kernel asks a second time
/// inside the `read(2)` whose READ was answered `EIO`, and a caller
/// that reads again sends one READ more; the request does not say which
/// of the two it is, so neither is answered from a memory of the first.
#[test]
fn a_read_that_failed_at_its_bound_fails_no_later_request() {
    let mut fx = Fixture::new("uncached", 1);
    let one = fx.one.clone();
    let absent = fx.walk(&one, "absent.txt").nodeid;
    let link = fx.walk(&one, "dangling").nodeid;
    let read = |nodeid: u64| (Opcode::Read, nodeid, read_in(0, 4096));
    let counted =
        |fx: &Fixture| (fx.count(Counter::SnapfsMissParked), fx.count(Counter::SnapfsMissTimeouts));
    // A request that must park and make a fetch, which then fails: at
    // the bound, or before it. `EIO` either way.
    let parks = |fx: &mut Fixture, pid: u32, what: (Opcode, u64, [u8; 40]), at_its_bound: bool| {
        let (handled, unique) = ask_as(fx, pid, (what.0, what.1, &what.2), at_its_bound);
        assert_eq!(handled, Handled::Parked, "caller {pid}, {:?} of node {}", what.0, what.1);
        let (_, parked) = fx.misses.take().remove(0);
        assert_eq!(parked.unique(), unique);
        parked.complete(MissOutcome::Failed);
        assert_eq!(fx.kernel.reply(unique).unwrap().header.error, errno(Errno::EIO));
    };

    // Caller 77 reads, and the READ waits out the bound.
    parks(&mut fx, 77, read(absent), true);
    assert_eq!(counted(&fx), (1, 1));
    // Its next READ of that file, at once: the kernel's second ask, or
    // the caller's retry. It parks, and it too can wait out the bound.
    parks(&mut fx, 77, read(absent), true);
    assert_eq!(counted(&fx), (2, 2));
    // And the one after that, and another caller's.
    parks(&mut fx, 77, read(absent), false);
    parks(&mut fx, 78, read(absent), false);
    assert_eq!(counted(&fx), (4, 2));
    // A caller the session cannot name (pid 0), and a READLINK.
    parks(&mut fx, 0, read(absent), true);
    parks(&mut fx, 0, read(absent), false);
    for at_its_bound in [true, false] {
        let (handled, unique) = ask_as(&mut fx, 77, (Opcode::Readlink, link, &[]), at_its_bound);
        assert_eq!(handled, Handled::Parked);
        let (_, parked) = fx.misses.take().remove(0);
        parked.complete(MissOutcome::Failed);
        assert_eq!(fx.kernel.reply(unique).unwrap().header.error, errno(Errno::EIO));
    }
    // Every request parked; the four that waited out the bound are the
    // timeouts; each was told `EIO` once.
    assert_eq!(counted(&fx), (8, 4));
    assert_eq!(fx.count(Counter::SnapfsEio), 8);
    assert_eq!(fx.kernel.rejected(), 0);
}

#[test]
fn a_restart_over_the_same_memory_resolves_what_the_kernel_holds() {
    let mut fx = Fixture::new("restart", 2);
    let (one, two) = (fx.one.clone(), fx.two.clone());
    let other = View { contract: VIEW.contract, uid: 7, gid: 8 };
    let held: Vec<(String, u64)> = ["", "src", "src/main.rs", "src/later.rs", "big.bin", "link"]
        .into_iter()
        .map(|path| (path.to_owned(), fx.walk(&one, path).nodeid))
        .collect();
    let theirs = fx.walk_in(other, &two, "src/lib.rs").nodeid;
    let live = fx.fs.deps().nodes.len();
    let bytes = fx.fs.deps().nodes.table_bytes();

    // A new snapfs over the memory the holder kept. The kernel sends no
    // LOOKUP again: it has the ids.
    fx.restart();
    let nodes = &fx.fs.deps().nodes;
    assert_eq!((nodes.len(), nodes.table_bytes(), nodes.session()), (live, bytes, 1));
    for (path, ino) in &held {
        let (_, attr) = fx.getattr(*ino).unwrap();
        attr.assert_is(&one.stat(path), path);
    }
    // The owner comes from the node, in either view.
    let (_, attr) = fx.getattr(theirs).unwrap();
    attr.assert_is(&two.stat_in("src/lib.rs", other), "another view after a restart");
    assert_eq!((attr.uid, attr.gid), (7, 8));

    // A READ of a present blob, and of a symlink, from the id alone.
    let ino = |path: &str| held.iter().find(|(held, _)| held == path).unwrap().1;
    assert_eq!(fx.read(ino("src/main.rs"), 3, 4).unwrap(), b"main");
    assert_eq!(fx.call(Opcode::Readlink, ino("link"), &[]).1, b"README.md");
    // A READ of an absent one yields a complete miss: the commit the
    // node was issued under and both trees.
    let (handled, _) = fx.send(Opcode::Read, ino("src/later.rs"), &read_in(0, 4096));
    assert_eq!(handled, Handled::Parked);
    let (miss, read) = fx.misses.take().remove(0);
    assert_eq!(miss.commit, one.id);
    assert_eq!(miss.dir_tree, one.at("src").tree.unwrap());
    assert_eq!(miss.parent_tree, Some(one.root));
    read.abandon();

    // The table goes on where it was: a LOOKUP counts on the slot the
    // node has, and as many FORGETs as there were lookups let it go.
    assert_eq!(fx.walk(&one, "src/main.rs").nodeid, ino("src/main.rs"));
    assert_eq!(fx.fs.deps().nodes.len(), live);
    fx.forget(ino("src/main.rs"), 1);
    assert_eq!(fx.fs.deps().nodes.len(), live);
    fx.forget(ino("src/main.rs"), 1);
    assert_eq!(fx.fs.deps().nodes.len(), live - 1);
    assert_eq!(fx.getattr(ino("big.bin")).unwrap().1.size, 600 * 1024);
    // The listing continues too, and its `..` still finds the parent.
    let listing = fx.list(ino("src"), 4096, true);
    assert_eq!((listing.len(), listing[1].ino), (6, ino("")));
    assert_eq!(fx.count(Counter::SnapfsEio), 0);

    // A table of another session is not adopted.
    let refused = NodeTable::open(Box::new(SharedMem(Arc::clone(&fx.mem))), 2, support::SNAPSHOTS);
    assert!(refused.is_err());
}

#[test]
fn a_hundred_thousand_rounds_of_lookup_and_forget_do_not_grow_the_table() {
    let mut fx = Fixture::new("churn", 1);
    let one = fx.one.clone();
    let wide = fx.walk(&one, "wide").nodeid;
    // The first round issues what the table needs; no later one may.
    let names: Vec<String> = (0..300).map(|n| format!("f{n:03}")).collect();
    let requests: Vec<Vec<u8>> = names
        .iter()
        .map(|name| {
            let mut body = name.clone().into_bytes();
            body.push(0);
            request_bytes(Opcode::Lookup, 1, wide, &body)
        })
        .collect();
    let transport = Arc::clone(&fx.transport);
    let mut buffers = ThreadBuffers::new();
    let mut held: std::collections::VecDeque<u64> = std::collections::VecDeque::new();
    let mut bytes_after_first_round = 0;
    let live = fx.fs.deps().nodes.len();
    for round in 0..100_000usize {
        // Seven nodes are held at any time, so that a slot is reused for
        // another file than the one it held.
        let request = &requests[(round * 7 + round / 300) % requests.len()];
        assert_eq!(fx.fs.handle(request, &mut buffers, &transport), Handled::Reply);
        let ino = u64::from_le_bytes(buffers.reply[16..24].try_into().unwrap());
        assert_ne!(ino, 0);
        held.push_back(ino);
        if held.len() > 7 {
            let forget =
                request_bytes(Opcode::Forget, 0, held.pop_front().unwrap(), &1u64.to_le_bytes());
            assert_eq!(fx.fs.handle(&forget, &mut buffers, &transport), Handled::NoReply);
        }
        if round == 300 {
            bytes_after_first_round = fx.fs.deps().nodes.table_bytes();
        }
    }
    let nodes = &fx.fs.deps().nodes;
    assert_eq!(nodes.table_bytes(), bytes_after_first_round);
    assert_eq!(nodes.len(), live + 7);
    // Dead slots were reused, not left behind: the table has one slot
    // more than the most nodes the kernel ever held at once.
    assert_eq!(nodes.len() + nodes.dead(), live + 8);
    assert!(fx.count(Counter::SnapfsNodesReused) > 90_000);
    assert_eq!(fx.count(Counter::SnapfsNodesForgotten), 100_000 - 7);
    // What is still held resolves, and to the right file.
    for ino in held {
        assert_eq!(fx.getattr(ino).unwrap().1.ino, ino);
    }
    assert_eq!(fx.count(Counter::SnapfsEio), 0);
}

#[test]
fn a_full_table_refuses_new_nodes_and_reuses_dead_slots_first() {
    let mut fx = Fixture::new("full", 1);
    let one = fx.one.clone();
    // A table with room for the header, the snapshot area and 40 slots.
    let words = 512 + 8 * support::SNAPSHOTS as usize + 40 * 10;
    fx.mem = Arc::new(HeapMem::new(words));
    fx.restart();
    let wide = fx.walk(&one, "wide").nodeid;
    let mut issued = Vec::new();
    let refused = loop {
        match fx.lookup(wide, &format!("f{:03}", issued.len())) {
            Ok(entry) => issued.push(entry.nodeid),
            Err(error) => break error,
        }
    };
    // The view, the commit and `wide` took three of the 40.
    assert_eq!((issued.len(), refused), (37, errno(Errno::EIO)));
    assert_eq!(fx.count(Counter::SnapfsEio), 1);
    let nodes = &fx.fs.deps().nodes;
    assert_eq!((nodes.table_bytes(), nodes.reserve_bytes()), (words as u64 * 8, words as u64 * 8));
    // Nothing is evicted: every node the kernel holds still resolves.
    for ino in &issued {
        assert!(fx.getattr(*ino).is_ok());
    }
    // A listing that cannot issue its first entry fails; one that can
    // issue some returns those.
    assert_eq!(fx.readdir(wide, 39, 4096, true), Err(errno(Errno::EIO)));
    // The kernel forgets one node: its slot serves the next new one.
    fx.forget(issued[5], 1);
    let next = fx.lookup(wide, "f100").unwrap();
    assert_eq!(fx.getattr(next.nodeid).unwrap().1.ino, next.nodeid);
    assert_eq!(fx.getattr(issued[5]), Err(errno(Errno::ESTALE)));
    assert_eq!(fx.lookup(wide, "f101"), Err(errno(Errno::EIO)));
    assert_eq!(fx.count(Counter::SnapfsNodesReused), 1);
}

#[test]
fn missing_and_damaged_data_is_an_error_and_never_content() {
    let mut fx = Fixture::new("corrupt", 1);
    let one = fx.one.clone();
    let root = fx.walk(&one, "").nodeid;
    let readme = fx.walk(&one, "README.md").nodeid;
    let main = fx.walk(&one, "src/main.rs").nodeid;

    // A commit the catalog calls complete whose trees the store lacks:
    // its root is a directory, and everything below it is EIO.
    let hollow = support::Commit {
        id: Oid::from_bytes([0xdd; 20]),
        root: Oid::from_bytes([0xee; 20]),
        paths: std::collections::BTreeMap::new(),
    };
    fx.catalog.complete(&hollow);
    let view = fx.view(VIEW);
    let empty = fx.lookup(view, &hollow.id.to_string()).unwrap();
    assert_eq!(fx.lookup(empty.nodeid, "README.md"), Err(errno(Errno::EIO)));
    assert_eq!(fx.readdir(empty.nodeid, 0, 4096, true), Err(errno(Errno::EIO)));
    assert_eq!(fx.count(Counter::SnapfsEio), 2);

    // A slot that names another entry than the one its id was issued
    // for: the table memory was damaged. Word 6 of a slot holds the
    // entry's position in its high half.
    let mem = Arc::clone(&fx.mem);
    let words = mem.words();
    let first = 512 + 8 * support::SNAPSHOTS as usize;
    let slot = (0..)
        .map(|slot| first + slot * 10)
        .find(|base| words[*base].load(std::sync::atomic::Ordering::SeqCst) == readme)
        .unwrap();
    let position = &words[slot + 6];
    let good = position.load(std::sync::atomic::Ordering::SeqCst);
    position.store(good + (1 << 32), std::sync::atomic::Ordering::SeqCst);
    assert_eq!(fx.getattr(readme), Err(errno(Errno::EIO)));
    assert_eq!(fx.read(readme, 0, 4096), Err(errno(Errno::EIO)));
    position.store(good, std::sync::atomic::Ordering::SeqCst);
    assert_eq!(fx.read(readme, 0, 4096).unwrap(), b"hello\n");
    assert_eq!(fx.count(Counter::SnapfsEio), 4);

    // Damage on disk: one byte of a blob frame and one of a tree record.
    // The stores are opened again over the damaged files.
    let flip = |dir: &std::path::Path, needle: &[u8]| {
        let mut hits = 0;
        for file in std::fs::read_dir(dir).unwrap() {
            let path = file.unwrap().path();
            let mut bytes = std::fs::read(&path).unwrap();
            let found: Vec<usize> = bytes
                .windows(needle.len())
                .enumerate()
                .filter(|(_, window)| *window == needle)
                .map(|(at, _)| at)
                .collect();
            for at in &found {
                bytes[*at] ^= 0x20;
            }
            if !found.is_empty() {
                std::fs::write(&path, &bytes).unwrap();
                hits += found.len();
            }
        }
        assert!(hits > 0, "{needle:?} is in no file of {}", dir.display());
    };
    let (trees_dir, blobs_dir) = (fx.dir.join("trees"), fx.dir.join("blobs"));
    let (catalog, misses, counters) =
        (Arc::clone(&fx.catalog), Arc::clone(&fx.misses), Arc::clone(&fx.counters));
    let mem = Arc::clone(&fx.mem);
    let dir = fx.dir.clone();
    // Let go of the stores, damage them, and open them again.
    fx.dir = dir.join("nothing-to-remove");
    drop(fx);
    flip(&blobs_dir, b"fn main() {}\n");
    flip(&trees_dir, b"README.md");
    let mut fx = Fixture::new("corrupt-reopened", 1);
    fx.trees = Arc::new(hr_store::TreeStore::open(&trees_dir).unwrap());
    fx.blobs = Arc::new(hr_store::BlobStore::open(&blobs_dir).unwrap());
    (fx.catalog, fx.misses, fx.counters, fx.mem) = (catalog, misses, counters, mem);
    fx.restart();
    let before = fx.count(Counter::SnapfsEio);
    // The frame fails its checksum: EIO, not the flipped bytes, and not
    // a fetch either (the blob is present, and damaged).
    assert_eq!(fx.read(main, 0, 4096), Err(errno(Errno::EIO)));
    assert_eq!(fx.count(Counter::SnapfsMissParked), 0);
    // The root tree of both commits lists README.md: both are damaged.
    assert_eq!(fx.lookup(root, "src"), Err(errno(Errno::EIO)));
    assert_eq!(fx.getattr(readme), Err(errno(Errno::EIO)));
    assert_eq!(fx.readdir(root, 0, 4096, true), Err(errno(Errno::EIO)));
    assert_eq!(fx.count(Counter::SnapfsEio) - before, 4);
    // What is not damaged is still served.
    assert_eq!(fx.getattr(main).unwrap().1.size, 13);
    drop(fx);
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn every_other_opcode_has_its_fixed_answer_and_one_counter() {
    let mut fx = Fixture::new("opcodes", 1);
    let one = fx.one.clone();
    let file = fx.walk(&one, "README.md").nodeid;
    let dir = fx.walk(&one, "src").nodeid;
    let roundtrips = fx.counters.snapfs_roundtrips();
    let none = (0, Vec::new());

    // Opens are answered ENOSYS, once: the kernel stops sending them.
    assert_eq!(fx.call(Opcode::Open, file, &[0; 8]).0, errno(Errno::ENOSYS));
    assert_eq!(fx.call(Opcode::Opendir, dir, &[0; 8]).0, errno(Errno::ENOSYS));
    assert_eq!(fx.call(Opcode::Release, file, &[0; 24]), none);
    assert_eq!(fx.call(Opcode::Releasedir, dir, &[0; 24]), none);
    // One IOCTL per copy-up; one STATFS per overlay mount.
    assert_eq!(fx.call(Opcode::Ioctl, file, &[0; 32]).0, errno(Errno::ENOTTY));
    let (error, statfs) = fx.call(Opcode::Statfs, abi::ROOT_ID, &[]);
    assert_eq!((error, statfs.as_slice()), (0, &abi::statfs_reply(0)[abi::OUT_HEADER_LEN..]));
    // Attributes and access checks: not implemented, so not asked again.
    assert_eq!(fx.call(Opcode::Getxattr, file, b"\0\0\0\0\0\0\0\0user.x\0").0, -38);
    assert_eq!(fx.call(Opcode::Listxattr, file, &[0; 8]).0, errno(Errno::ENOSYS));
    assert_eq!(fx.call(Opcode::Access, file, &[0; 8]).0, errno(Errno::ENOSYS));
    assert_eq!(fx.call(Opcode::Destroy, 0, &[]), none);
    // Every opcode that would change something: a read-only file system.
    for write in [4, 6, 8, 9, 10, 11, 12, 13, 16, 21, 24, 35, 43, 45, 47, 51] {
        assert_eq!(fx.call(Opcode::Other(write), file, &[0; 16]).0, errno(Errno::EROFS), "{write}");
    }
    // The rest: FLUSH, FSYNC, GETLK, LSEEK, STATX, and what does not exist.
    for other in [20, 25, 30, 31, 46, 52, 999] {
        assert_eq!(fx.call(Opcode::Other(other), file, &[0; 16]).0, -38, "{other}");
    }
    assert_eq!(fx.call(Opcode::Init, 0, &[0; 64]).0, errno(Errno::EIO));

    let count = |fx: &Fixture, counter| fx.count(counter);
    assert_eq!(count(&fx, Counter::SnapfsOpen), 1);
    assert_eq!(count(&fx, Counter::SnapfsOpendir), 1);
    assert_eq!(count(&fx, Counter::SnapfsRelease), 2);
    assert_eq!(count(&fx, Counter::SnapfsIoctl), 1);
    assert_eq!(count(&fx, Counter::SnapfsStatfs), 1);
    assert_eq!(count(&fx, Counter::SnapfsXattr), 2);
    assert_eq!(count(&fx, Counter::SnapfsAccess), 1);
    assert_eq!(count(&fx, Counter::SnapfsOther), 1 + 16 + 7 + 1);
    // Each of the 34 requests is exactly one round trip.
    assert_eq!(fx.counters.snapfs_roundtrips() - roundtrips, 10 + 16 + 7 + 1);
    assert_eq!(count(&fx, Counter::SnapfsEio), 1);

    // Messages without a reply: counted, and not round trips.
    let roundtrips = fx.counters.snapfs_roundtrips();
    let live = fx.fs.deps().nodes.len();
    fx.forget(file, 1);
    let mut batch = 2u32.to_le_bytes().to_vec();
    batch.extend_from_slice(&[0; 4]);
    for (ino, lookups) in [(dir, 1u64), (1 << 60, 5)] {
        batch.extend_from_slice(&ino.to_le_bytes());
        batch.extend_from_slice(&lookups.to_le_bytes());
    }
    assert_eq!(fx.send(Opcode::BatchForget, 0, &batch), (Handled::NoReply, None));
    assert_eq!(fx.send(Opcode::Interrupt, 0, &77u64.to_le_bytes()), (Handled::NoReply, None));
    assert_eq!(fx.fs.deps().nodes.len(), live - 2);
    assert_eq!(count(&fx, Counter::SnapfsForget), 2);
    assert_eq!(count(&fx, Counter::SnapfsNodesForgotten), 2);
    assert_eq!(count(&fx, Counter::SnapfsInterrupt), 1);
    assert_eq!(fx.counters.snapfs_roundtrips(), roundtrips);
    assert_eq!(fx.misses.cancelled(), [77]);
    // A forgotten node is stale; the mount root is never forgotten.
    assert_eq!(fx.getattr(file), Err(errno(Errno::ESTALE)));
    fx.forget(abi::ROOT_ID, 1);
    assert!(fx.getattr(abi::ROOT_ID).is_ok());

    // A message too short to be a request is dropped; a request too
    // short for its opcode is refused.
    let mut buffers = ThreadBuffers::new();
    let transport = Arc::clone(&fx.transport);
    assert_eq!(fx.fs.handle(&[0; 12], &mut buffers, &transport), Handled::NoReply);
    let short = request_bytes(Opcode::Read, 5, file, &[0; 8]);
    assert_eq!(fx.fs.handle(&short, &mut buffers, &transport), Handled::Reply);
    let header = OutHeader::parse(&buffers.reply).unwrap();
    assert_eq!((header.unique, header.error), (5, errno(Errno::EINVAL)));
    let nameless = request_bytes(Opcode::Lookup, 6, dir, &[0]);
    assert_eq!(fx.fs.handle(&nameless, &mut buffers, &transport), Handled::Reply);
    assert_eq!(OutHeader::parse(&buffers.reply).unwrap().error, errno(Errno::EINVAL));
}

#[test]
fn a_collision_gets_a_replacement_and_keeps_it() {
    let mut fx = Fixture::new("collision", 1);
    let one = fx.one.clone();
    let root = fx.walk(&one, "");
    let natural = one.stat("README.md").ino;
    let collisions = fx.dir.join("collisions");
    assert_eq!(fx.fs.deps().nodes.attach_collisions(&collisions).unwrap(), 0);

    // Another key holds the number README.md hashes to: `src/main.rs`,
    // issued under that number as only a hash collision could.
    let main = one.at("src/main.rs").entry.clone().unwrap();
    let src = fx.walk(&one, "src");
    let src_tree = one.at("src").tree.unwrap();
    let nodes = &fx.fs.deps().nodes;
    let holder_key = main.as_ref().ino_key(VIEW.owner(), &one.id, &PathHash::of_path(b"src"));
    let position = fx.trees.snapshot().lookup_position(&src_tree, b"main.rs").unwrap().unwrap().0;
    let holder = NewNode {
        key: &holder_key,
        kind: NodeKind::Regular,
        lfs: false,
        view: VIEW,
        snapshot: nodes.find_snapshot(VIEW, &one.id).unwrap(),
        tree: src_tree,
        entry_index: u32::try_from(position).unwrap(),
        path_hash: PathHash::of_path(b"src/main.rs"),
        parent: nodes.get(src.nodeid).map(|node| node.at),
    };
    assert_eq!(nodes.lookup_at(natural, &holder, &fx.trees.snapshot()).unwrap(), natural);

    // README.md arrives second and gets a replacement: another number
    // with the low 32 bits git compares.
    let entry = fx.lookup(root.nodeid, "README.md").unwrap();
    assert_eq!(InoClass::of(entry.nodeid), Some(InoClass::Replacement));
    assert_eq!(entry.nodeid, replacement_ino(0, natural).unwrap());
    assert_eq!(entry.nodeid & 0xffff_ffff, natural & 0xffff_ffff);
    let expected = StatFields { ino: entry.nodeid, ..one.stat("README.md") };
    entry.attr.assert_is(&expected, "a replaced node");
    assert_eq!(expected.index_stat(), one.stat("README.md").index_stat());
    fx.getattr(entry.nodeid).unwrap().1.assert_is(&expected, "a replaced node, GETATTR");
    assert_eq!(fx.read(entry.nodeid, 0, 4096).unwrap(), b"hello\n");
    assert_eq!(fx.count(Counter::SnapfsNodesReplaced), 1);
    // Again, and in a listing: the same replacement, no second one.
    assert_eq!(fx.lookup(root.nodeid, "README.md").unwrap().nodeid, entry.nodeid);
    let listing = fx.list(root.nodeid, 1 << 16, true);
    assert_eq!(listing[2].ino, entry.nodeid);
    assert_eq!(fx.count(Counter::SnapfsNodesReplaced), 1);

    // A restart over the same memory, without the durable table: the
    // slot the replacement was issued in says whose it is.
    fx.restart();
    assert_eq!(fx.lookup(root.nodeid, "README.md").unwrap().nodeid, entry.nodeid);
    fx.getattr(entry.nodeid).unwrap().1.assert_is(&expected, "a replaced node after a restart");
    assert_eq!(fx.count(Counter::SnapfsNodesReplaced), 1);

    // A reboot: new memory, a new session, and the durable table. The
    // displaced key keeps its replacement although it is looked up
    // first now, and the other key keeps the natural number.
    fx.mem = Arc::new(HeapMem::new(support::TABLE_WORDS));
    fx.restart();
    assert_eq!(fx.fs.deps().nodes.attach_collisions(&collisions).unwrap(), 1);
    let root = fx.walk(&one, "");
    assert_eq!(fx.lookup(root.nodeid, "README.md").unwrap().nodeid, entry.nodeid);
    assert_eq!(fx.count(Counter::SnapfsNodesReplaced), 1);
    assert_eq!(std::fs::metadata(&collisions).unwrap().len(), 32 + 144);
}

#[test]
fn a_commit_directory_is_invalidated_before_its_trees_go() {
    let mut fx = Fixture::new("invalidate", 2);
    let (one, two) = (fx.one.clone(), fx.two.clone());
    let view = fx.view(VIEW);
    let root = fx.walk(&one, "").nodeid;
    let file = fx.walk(&one, "src/main.rs").nodeid;
    fx.walk(&two, "");
    let nodes = &fx.fs.deps().nodes;
    let index = nodes.find_snapshot(VIEW, &one.id).unwrap();
    assert!(nodes.snapshot_entry(index).unwrap().served);
    assert!(nodes.referenced_trees().contains(&one.root));

    // The notification names the view directory and the commit's name,
    // on whatever descriptor the caller has.
    let any = fx.kernel.transport(1);
    fx.fs.invalidate_commit(VIEW, &one.id, any.as_ref()).unwrap();
    let sent = fx.kernel.notifications();
    assert_eq!(sent.len(), 1);
    assert_eq!((sent[0].unique, sent[0].error), (0, abi::notify::INVAL_ENTRY));
    assert_eq!(sent[0].len as usize, abi::OUT_HEADER_LEN + 16 + 40 + 1);
    let entry = fx.fs.deps().nodes.snapshot_entry(index).unwrap();
    assert_eq!((entry.served, entry.commit, entry.root_tree), (false, one.id, one.root));
    // Nodes issued under it keep resolving for as long as the kernel
    // holds them, and their trees stay referenced.
    assert!(fx.getattr(root).is_ok() && fx.getattr(file).is_ok());
    let referenced = fx.fs.deps().nodes.referenced_trees();
    assert!(referenced.contains(&one.root) && referenced.contains(&two.root));
    assert!(referenced.contains(&one.at("src").tree.unwrap()));
    // Once the kernel forgot its root (looked up twice on the way
    // here), only the other commit keeps one.
    fx.forget(root, 2);
    assert!(!fx.fs.deps().nodes.referenced_trees().contains(&one.root));

    // A commit that was never looked up needs no notification, and one
    // in a view the kernel never entered neither.
    let never = View { contract: VIEW.contract, uid: 9, gid: 9 };
    fx.fs.invalidate_commit(VIEW, &Oid::from_bytes([0x77; 20]), any.as_ref()).unwrap();
    fx.fs.invalidate_commit(never, &one.id, any.as_ref()).unwrap();
    assert_eq!(fx.kernel.notifications().len(), 1);
    // The catalog decides whether the commit can be entered again; when
    // it can, the same entry serves it.
    fx.catalog.drop_commit(&one.id);
    assert_eq!(fx.lookup(view, &one.id.to_string()), Err(errno(Errno::ENOENT)));
    fx.catalog.complete(&one);
    assert_eq!(fx.lookup(view, &one.id.to_string()).unwrap().nodeid, root);
    assert_eq!(fx.fs.deps().nodes.find_snapshot(VIEW, &one.id), Some(index));
    assert!(fx.fs.deps().nodes.snapshot_entry(index).unwrap().served);
}

/// A transport that refuses every reply with a payload as the kernel
/// refuses a malformed one, and takes the rest.
struct RefuseContent(Arc<dyn Transport>);

impl Transport for RefuseContent {
    fn recv(&self, buffer: &mut [u8]) -> Result<usize, TransportError> {
        self.0.recv(buffer)
    }

    fn send(&self, parts: &[&[u8]]) -> Result<(), TransportError> {
        if parts.len() > 1 {
            return Err(TransportError::Io(std::io::Error::other("refused")));
        }
        self.0.send(parts)
    }
}

#[test]
fn a_parked_read_whose_reply_the_kernel_refuses_gets_an_error_instead() {
    let mut fx = Fixture::new("refused", 1);
    let one = fx.one.clone();
    let absent = fx.walk(&one, "absent.txt").nodeid;
    let content = one.at("absent.txt").content.clone().unwrap();
    let refusing: Arc<dyn Transport> = Arc::new(RefuseContent(Arc::clone(&fx.transport)));
    let (handled, _) = fx.send_on(&refusing, Opcode::Read, absent, &read_in(0, 4096));
    assert_eq!(handled, Handled::Parked);
    let (miss, read) = fx.misses.take().remove(0);
    let encoded = BlobEncoder::new().encode(&miss.id, &content).unwrap();
    let unique = read.unique();
    read.complete(MissOutcome::Frame(Arc::from(encoded.frame().as_bytes())));
    // No reader is left waiting for a reply that cannot be delivered.
    let reply = fx.kernel.reply(unique).unwrap();
    assert_eq!((reply.header.error, reply.payload.len()), (errno(Errno::EIO), 0));
    assert_eq!((fx.count(Counter::SnapfsEio), fx.kernel.in_flight()), (1, 0));
}

/// A transport that refuses its first reply as the kernel refuses one
/// for a request it has sent again.
struct RefuseFirst {
    inner: Arc<dyn Transport>,
    refused: std::sync::atomic::AtomicBool,
}

impl Transport for RefuseFirst {
    fn recv(&self, buffer: &mut [u8]) -> Result<usize, TransportError> {
        self.inner.recv(buffer)
    }

    fn send(&self, parts: &[&[u8]]) -> Result<(), TransportError> {
        if !self.refused.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return Err(TransportError::NotInFlight);
        }
        self.inner.send(parts)
    }
}

#[test]
fn request_threads_serve_until_the_session_is_gone() {
    let mut fx = Fixture::new("serve", 3);
    let one = fx.one.clone();
    let root = fx.walk(&one, "").nodeid;
    let absent = fx.walk(&one, "absent.txt").nodeid;
    let readme = fx.walk(&one, "README.md").nodeid;

    let kernel: Arc<FakeKernel> = Arc::clone(&fx.kernel);
    let before = kernel.reply_count();
    let start = |transport: Arc<dyn Transport>| {
        let fs = Arc::clone(&fx.fs);
        std::thread::spawn(move || serve(&fs, &transport))
    };
    let wait = |done: &dyn Fn() -> bool| {
        let deadline = Instant::now() + Duration::from_secs(120);
        while !done() {
            assert!(Instant::now() < deadline, "{} replies", kernel.reply_count());
            std::thread::yield_now();
        }
    };

    // One thread alone, on a descriptor whose first reply the kernel
    // refuses: the refusal is counted and the thread goes on.
    let refusing = RefuseFirst { inner: kernel.transport(2), refused: false.into() };
    let mut threads = vec![start(Arc::new(refusing))];
    let refused = kernel.request(Opcode::Getattr, readme, &[0; 16]);
    wait(&|| fx.count(Counter::SnapfsReplyNotInFlight) == 1);
    assert!(kernel.reply(refused).is_none());
    threads.push(start(kernel.transport(0)));
    threads.push(start(kernel.transport(1)));

    // 600 requests, answered by whichever thread reads them, each on
    // the descriptor it was read from; 200 messages without a reply.
    let mut sent = Vec::new();
    for round in 0..200u64 {
        let name = format!("f{:03}\0", round % 300);
        sent.push(kernel.request(Opcode::Getattr, readme, &[0; 16]));
        sent.push(kernel.request(Opcode::Read, readme, &read_in(0, 4096)));
        sent.push(kernel.request(Opcode::Lookup, root, name.as_bytes()));
        kernel.request(Opcode::Forget, root, &0u64.to_le_bytes());
    }
    let parked = kernel.request(Opcode::Read, absent, &read_in(0, 4096));
    wait(&|| kernel.reply_count() == before + sent.len() && fx.misses.len() == 1);
    for unique in &sent {
        assert_eq!(kernel.reply(*unique).unwrap().header.error, 0);
    }
    assert_eq!(kernel.rejected(), 0);
    assert_eq!(fx.count(Counter::SnapfsReplyNotInFlight), 1);
    assert_eq!(fx.count(Counter::SnapfsForget), 200);

    // The parked READ is answered by another thread, where it was read.
    assert!(kernel.reply(parked).is_none());
    let (_, read) = fx.misses.take().remove(0);
    read.complete(MissOutcome::Failed);
    assert_eq!(kernel.reply(parked).unwrap().header.error, errno(Errno::EIO));

    // The session ends: every thread returns, with no error.
    kernel.close();
    for thread in threads {
        assert!(matches!(thread.join().unwrap(), Ok(())));
    }
    assert_eq!(kernel.pending(), 0);
}
