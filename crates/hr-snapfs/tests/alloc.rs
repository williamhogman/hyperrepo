//! The hot opcodes allocate nothing: LOOKUP, GETATTR, READDIRPLUS and a
//! READ of a present blob, counted by an allocator that counts.
//!
//! `Snapfs::handle` is called with request bytes built beforehand, so
//! that the count is the core's alone: the fake kernel allocates for
//! every request and reply, and a `/dev/fuse` descriptor does not.
//! Allocations are counted per thread, so the tests of this binary do not
//! disturb each other.

#![allow(unsafe_code, reason = "a counting global allocator cannot be written without it")]
// Helpers outside a test function unwrap too: a failed step of a test is
// a failed test.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::alloc::{GlobalAlloc, Layout, System};
use std::cell::Cell;
use std::sync::Arc;

use hr_common::Counter;
use hr_fuse::abi::{self, Opcode, OutHeader};
use hr_fuse::{ThreadBuffers, Transport};
use hr_snapfs::Snapfs;
use hr_snapfs::core::Handled;

use support::{Fixture, VIEW, read_in, request_bytes};

thread_local! {
    /// Allocations and reallocations made by this thread.
    static ALLOCATIONS: Cell<u64> = const { Cell::new(0) };
}

/// The system allocator, counting every allocation of the calling thread.
struct Counting;

fn count() {
    // A thread that is being torn down has no counter left to add to.
    let _ = ALLOCATIONS.try_with(|count| count.set(count.get() + 1));
}

// SAFETY: every method forwards its arguments unchanged to the system
// allocator, whose contract is the one `GlobalAlloc` states; the counter
// is a thread-local `Cell` with a constant initializer, which neither
// allocates nor unwinds.
unsafe impl GlobalAlloc for Counting {
    unsafe fn alloc(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller upholds `GlobalAlloc::alloc`'s contract.
        unsafe { System.alloc(layout) }
    }

    unsafe fn alloc_zeroed(&self, layout: Layout) -> *mut u8 {
        count();
        // SAFETY: the caller upholds `GlobalAlloc::alloc_zeroed`'s contract.
        unsafe { System.alloc_zeroed(layout) }
    }

    unsafe fn realloc(&self, pointer: *mut u8, layout: Layout, size: usize) -> *mut u8 {
        count();
        // SAFETY: the caller upholds `GlobalAlloc::realloc`'s contract.
        unsafe { System.realloc(pointer, layout, size) }
    }

    unsafe fn dealloc(&self, pointer: *mut u8, layout: Layout) {
        // SAFETY: the caller upholds `GlobalAlloc::dealloc`'s contract.
        unsafe { System.dealloc(pointer, layout) }
    }
}

#[global_allocator]
static ALLOCATOR: Counting = Counting;

fn allocations() -> u64 {
    ALLOCATIONS.with(Cell::get)
}

/// What one measured request did: its allocations, the error of its
/// reply and the length of the reply.
struct Measured {
    allocations: u64,
    error: i32,
    reply: usize,
}

/// A core, a transport and the buffers of one request thread, with
/// requests handled directly and their allocations counted.
struct Bench {
    fs: Arc<Snapfs>,
    transport: Arc<dyn Transport>,
    buffers: ThreadBuffers,
}

impl Bench {
    fn handle(&mut self, request: &[u8]) -> Measured {
        let before = allocations();
        let handled = self.fs.handle(request, &mut self.buffers, &self.transport);
        let allocations = allocations() - before;
        assert_eq!(handled, Handled::Reply);
        let header = OutHeader::parse(&self.buffers.reply).unwrap();
        assert_eq!(header.len as usize, self.buffers.reply.len());
        Measured { allocations, error: header.error, reply: self.buffers.reply.len() }
    }

    /// Handle `request` `rounds` times and return the allocations of all
    /// rounds together.
    fn repeat(&mut self, request: &[u8], rounds: u32) -> u64 {
        (0..rounds)
            .map(|_| {
                let measured = self.handle(request);
                assert_eq!(measured.error, 0);
                measured.allocations
            })
            .sum()
    }
}

fn lookup(parent: u64, name: &str) -> Vec<u8> {
    let mut body = name.as_bytes().to_vec();
    body.push(0);
    request_bytes(Opcode::Lookup, 1, parent, &body)
}

#[test]
fn the_counter_counts() {
    let before = allocations();
    let boxed = std::hint::black_box(Box::new(7u64));
    let mut grown: Vec<u8> = Vec::with_capacity(8);
    grown.extend_from_slice(&[0; 64]);
    assert_eq!(allocations() - before, 3);
    assert_eq!(*boxed + grown.len() as u64, 71);
    // Work on the stack is not counted.
    let before = allocations();
    let hash = hr_core::PathHash::ROOT.child(b"name");
    assert_eq!(allocations() - before, 0);
    assert_ne!(hash, hr_core::PathHash::ROOT);
}

#[test]
fn the_hot_opcodes_allocate_nothing() {
    let mut fx = Fixture::new("alloc", 1);
    let one = fx.one.clone();
    let two = fx.two.clone();
    let root = fx.walk(&one, "").nodeid;
    let src = fx.walk(&one, "src").nodeid;
    let wide = fx.walk(&one, "wide").nodeid;
    let readme = fx.walk(&one, "README.md").nodeid;
    let text = fx.walk(&one, "text.txt").nodeid;
    let big = fx.walk(&one, "big.bin").nodeid;
    let lfs = fx.walk(&one, "lfs.bin").nodeid;
    let link = fx.walk(&one, "link").nodeid;
    let view = fx.view(VIEW);
    let root_two = fx.walk(&two, "").nodeid;
    let mut bench = Bench {
        fs: Arc::clone(&fx.fs),
        transport: Arc::clone(&fx.transport),
        buffers: ThreadBuffers::new(),
    };
    let rounds = 1000;
    let mut report: Vec<(&str, u64, u32)> = Vec::new();
    let mut measure = |bench: &mut Bench, what: &'static str, request: &[u8], rounds: u32| {
        // Once to warm what a thread keeps for itself (the store's
        // decoder, the snapshot guards), then counted.
        bench.handle(request);
        let allocations = bench.repeat(request, rounds);
        report.push((what, allocations, rounds));
        assert_eq!(allocations, 0, "{what}");
    };

    // LOOKUP: a file and a directory the kernel holds, at each level of
    // the namespace, and an absent name.
    measure(&mut bench, "lookup file", &lookup(root, "README.md"), rounds);
    measure(&mut bench, "lookup directory", &lookup(root, "src"), rounds);
    measure(&mut bench, "lookup in subdirectory", &lookup(src, "main.rs"), rounds);
    measure(&mut bench, "lookup gitlink", &lookup(root, "sub"), rounds);
    measure(&mut bench, "lookup negative", &lookup(root, ".gitignore"), rounds);
    measure(&mut bench, "lookup view", &lookup(abi::ROOT_ID, "v1-1000-1001"), rounds);
    measure(&mut bench, "lookup commit", &lookup(view, &one.id.to_string()), rounds);
    // A file of the second commit whose node the first issued, found
    // through another tree: the key is rebuilt from the store.
    measure(&mut bench, "lookup shared file", &lookup(root_two, "run.sh"), rounds);

    // GETATTR: every kind of node.
    let getattr = |ino: u64| request_bytes(Opcode::Getattr, 2, ino, &[0; 16]);
    measure(&mut bench, "getattr file", &getattr(readme), rounds);
    measure(&mut bench, "getattr lfs file", &getattr(lfs), rounds);
    measure(&mut bench, "getattr symlink", &getattr(link), rounds);
    measure(&mut bench, "getattr directory", &getattr(src), rounds);
    measure(&mut bench, "getattr commit root", &getattr(root), rounds);
    measure(&mut bench, "getattr view", &getattr(view), rounds);
    measure(&mut bench, "getattr mount root", &getattr(abi::ROOT_ID), rounds);

    // READDIRPLUS: a full 4 KiB reply and a 64 KiB one, entries the
    // kernel holds already.
    let readdirplus = |ino: u64, offset: u64, size: u32| {
        request_bytes(Opcode::Readdirplus, 3, ino, &read_in(offset, size))
    };
    measure(&mut bench, "readdirplus 4 KiB", &readdirplus(wide, 0, 4096), rounds);
    measure(&mut bench, "readdirplus 64 KiB", &readdirplus(wide, 2, 1 << 16), 100);
    measure(&mut bench, "readdirplus root", &readdirplus(root, 0, 1 << 16), rounds);
    measure(
        &mut bench,
        "readdir",
        &request_bytes(Opcode::Readdir, 3, wide, &read_in(0, 4096)),
        rounds,
    );

    // READ of present blobs: a small one, a range of one compressed
    // frame, ranges of chunked content, a whole megabyte reply.
    let read = |ino: u64, offset: u64, size: u32| {
        request_bytes(Opcode::Read, 4, ino, &read_in(offset, size))
    };
    measure(&mut bench, "read small", &read(readme, 0, 4096), rounds);
    measure(&mut bench, "read whole frame", &read(text, 0, 131_072), rounds);
    measure(&mut bench, "read range of a frame", &read(text, 40_960, 4096), rounds);
    measure(&mut bench, "read in a chunk", &read(big, 4096, 4096), rounds);
    measure(&mut bench, "read across chunks", &read(big, 262_144 - 4096, 8192), rounds);
    measure(&mut bench, "read 1 MiB", &read(big, 0, 1 << 20), 100);
    measure(&mut bench, "read lfs", &read(lfs, 0, 4096), rounds);
    measure(&mut bench, "readlink", &request_bytes(Opcode::Readlink, 5, link, &[]), rounds);
    measure(&mut bench, "statfs", &request_bytes(Opcode::Statfs, 6, abi::ROOT_ID, &[]), rounds);

    // A first crawl: 300 entries of a directory of the second commit
    // issued by READDIRPLUS, files the first commit's nodes serve.
    let wide_two = fx.walk(&two, "wide").nodeid;
    let mut fresh = 0;
    let mut replies = 0;
    let mut offset = 0u64;
    loop {
        let measured = bench.handle(&readdirplus(wide_two, offset, 1 << 16));
        assert_eq!(measured.error, 0);
        fresh += measured.allocations;
        replies += 1;
        if measured.reply == abi::OUT_HEADER_LEN {
            break;
        }
        // The offset of the last entry is where the next reply starts.
        let entries = support::parse_dirents(&bench.buffers.reply[abi::OUT_HEADER_LEN..], true);
        offset = entries.last().unwrap().off;
    }
    assert_eq!(offset, 302);
    report.push(("readdirplus of 300 files another commit's nodes serve", fresh, replies));
    assert_eq!(fresh, 0);

    // New nodes: 200 LOOKUPs that each issue a slot. The table's index
    // and free list are sized ahead, so these allocate nothing either
    // until the index doubles (at 768 nodes here, beyond this test).
    let other = hr_common::View { contract: VIEW.contract, uid: 4242, gid: 4242 };
    let theirs = fx.walk_in(other, &one, "wide").nodeid;
    let issued = fx.count(Counter::SnapfsNodesIssued);
    let mut issuing = 0;
    for n in 0..200 {
        let measured = bench.handle(&lookup(theirs, &format!("f{n:03}")));
        assert_eq!(measured.error, 0);
        issuing += measured.allocations;
    }
    assert_eq!(fx.count(Counter::SnapfsNodesIssued) - issued, 200);
    report.push(("lookup issuing a new node", issuing, 200));
    assert_eq!(issuing, 0);

    // FORGET, and the LOOKUP that revives the node.
    let forget = request_bytes(Opcode::Forget, 0, readme, &1u64.to_le_bytes());
    let again = lookup(root, "README.md");
    let before = allocations();
    for _ in 0..rounds {
        let handled = bench.fs.handle(&forget, &mut bench.buffers, &bench.transport);
        assert_eq!(handled, Handled::NoReply);
        assert_eq!(bench.handle(&again).error, 0);
    }
    let churn = allocations() - before;
    report.push(("forget and lookup again", churn, rounds));
    assert_eq!(churn, 0);

    for (what, allocations, rounds) in report {
        println!("RESULT snapfs_allocations {allocations} allocations op={what},requests={rounds}");
    }
    assert_eq!(fx.count(Counter::SnapfsEio), 0);
    assert_eq!(fx.count(Counter::SnapfsMissParked), 0);
}
