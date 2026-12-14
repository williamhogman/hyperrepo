# hr-snapfs

snapfs: the request core that answers FUSE requests from hr-store, the node table, and the daemon that joins them to the node store writer and the fetch client and serves the snapfs control socket. The `snapfs` binary.

Status: Proposed. Design: [crates and interfaces](../../docs/design/02-crates-and-interfaces.md), sections 7.3 and 10; [architecture](../../docs/design/01-architecture.md), section 5.

## Responsibility

- `core`: `Snapfs::handle`: one request in, one reply out, from hr-store; the seams `SnapshotCatalog` and `MissHandler`; `ParkedRead` and its four ends; the request loop.
- `node`: the node table, in memory the holder owns: layout, slot reuse, the snapshot area, the collisions table format.
- `adapters`: the two seams of the core over `hr-fetch`: `RootsCatalog` and `FetchMisses`.
- `control`: the snapfs socket (`hr_api::snapfs`): `ControlServer` (one accept thread, one thread per connection) and `handle`: hello, ensure a snapshot, unpin, prefetch blobs, statistics, drain; collect is refused until hr-store can drop by liveness. `Pins`. `HolderLink`: the holder as a drain and statistics reach it.
- `daemon`: start (`run`: take over the holder's session; `run_with` is the same over any `Upstream`), serve, drain; `store/VERSION`.

The kernel end (wire format, transport, node table memory, holder) is `hr-fuse`.

## Dependency wall

May depend on: `hr-core`, `hr-store`, `hr-common`, `hr-api`, `hr-fuse`, `hr-fetch`. Must not depend on: `hr-track`, `hr-worktree`, `hr-ingest`, `hyperrepod`, fuser or any FUSE library. Outside: `thiserror`, `arc-swap` (the node table's index; the crate hr-store links already), `anyhow` (binary). Inside the crate, `core` and `node` name nothing of `hr-fetch`: fetching is behind `MissHandler`.

## Threading

`snapfs.threads` plain request threads, one cloned descriptor each, each with its own `ThreadBuffers`. A READ of an absent blob parks and frees its thread; whoever completes the fetch sends the reply on the descriptor the READ came from. The fetcher's threads, one control accept thread and one thread per control connection, the event writer, one store upkeep thread while a closure delta is merged. The thread that called `daemon::run` waits in `poll(2)` for SIGTERM or SIGINT (a signal descriptor: the signals are blocked before the first thread starts), a packet of the holder (it is the connection's one reader, and passes a counters reply to whoever asked) and the end of a request thread. Lock-free: `NodeTable::get`, a lookup of a live node, `forget`. Shared through mmap: tree runs and blob segments (read-only), and the node table (written by snapfs, kept by the holder).

The process never closes its connection to the holder: the kernel does when the last thread is gone. The holder writes its resend notification when the connection closes, and a request thread that still ran would read what the resend returned to the queue and take it with it (seen on Linux 7.0.0-15 before this rule: a READ left by a drain never failed at its bound).

## Failure behaviour

Missing data after the bound, corrupt data and a full store are `EIO`, uncached: the next request for that data parks and is fetched, whoever asks it and however soon (ADR 0009). The bound is per request, not per `read(2)`. The kernel asks a second time inside the `read(2)` whose READ failed (the read-ahead, then the page again), so with a hung server the first `read(2)` of an absent file waits two park timeouts, a retry one, and a `readlink(2)` one (`tests/session.rs` prints the times). The failure table of the architecture names one bound: open, finding 8 of the [independent check of the full stack](../../docs/design/reports/check-full-stack.json). A memory of the failed READ, which failed its caller's next READ of that file at once, was tried and taken out: a request does not say whether it is the kernel's second ask or the caller's retry, so the memory also failed a retry that the server could have answered. One bound for a lone reader is a decision for ADR 0009. A commit whose closure is incomplete is `ENOENT`, uncached. An interrupted READ gets `EINTR`. A node table with no room refuses new nodes with `EIO`; dead slots are reused first.

The daemon ends with exit code 0 only after a drain. Otherwise the code is that of the error's kind (design document, section 4.1):

| What | Code | Exit |
| --- | --- | --- |
| A bad command line or configuration | `config.*` | 2 |
| Another snapfs holds the store's lock | `snapfs.daemon.store_locked` | 3 |
| The store holds data and no readable `VERSION` | `snapfs.daemon.store_version` | 5 |
| No holder, or the holder has a snapfs | `snapfs.daemon.no_holder` | 6 |
| The session ended: the holder's connection closed, or every request thread ended | `snapfs.daemon.session_gone` | 6 |
| A store of another format version; a handover or node table of another major version | `snapfs.daemon.store_format`, `fuse.unsupported`, `snapfs.node_table` | 7 or 5 |

It never mounts. On SIGTERM, SIGINT or `Drain` no reader gets an error: parked READs are left unanswered and the kernel sends them, and whatever a request thread had read, again to the next snapfs; control calls are refused with `unavailable` (`snapfs.draining`) from the moment the drain begins. A READ that nobody answers after a drain fails with `EIO` one park timeout after it was first read (the holder has its age); the kernel asks once more inside the same `read(2)`, so its reader waits two.

Control requests fail with the fetcher's error as it is (`fetch.*`, `upstream.*`), `snapfs.view_unsupported` for a view of another stat contract or of an owner that does not exist in the user namespace of snapfs (the one-identity namespace of the rootless tier has one owner; a LOOKUP of such a view directory is `ENOENT`), `snapfs.node_table_full`, `snapfs.collect.not_implemented`. A failed `EnsureSnapshot` leaves no pin.

## Tests

Run on macOS and Linux with no root (`cargo test -p hr-snapfs`):

- `tests/core.rs`, the core over `FakeKernel` with several descriptors and a small repository made with hr-store alone (`tests/support`): the namespace; every stat field of every path of two commits against `hr_core::StatFields`, by LOOKUP, GETATTR and READDIRPLUS; two views give two nodes with their own owners; a file is one node in every commit and a directory is not; negative entries; READDIRPLUS in git's tree order through a small buffer, with one lookup counted per entry; READ ranges of plain, compressed, chunked and LFS content; a READ and a READLINK of an absent blob park and end in each of the four ways, on the descriptor they were read from; after a READ failed at its bound the next request for that data parks and is fetched again, at once and at its bound, for the same caller, another caller, a caller with pid 0 and a READLINK; a restart over the same memory answers GETATTR and READ from node ids alone and yields a complete `Miss`; 100,000 rounds of lookup and forget leave the table one slot larger than what was held; a full table refuses with `EIO` and reuses a dead slot first; missing trees, a damaged slot, a damaged frame and a damaged tree record are `EIO`; every other opcode's fixed answer and counter; a collision through the core and across a restart and a reboot; `invalidate_commit`; the request loop on three threads.
- `tests/alloc.rs`: zero allocations on LOOKUP, GETATTR, READDIRPLUS, READ and READLINK of present data, counted by a counting global allocator, which has a test of its own.
- `src/node.rs`: the memory against the documented layout word by word; format, adopt and each refusal; what a crash leaves; counts; revival, reuse and the parent hint; the snapshot area; a file found through another tree; collisions with the durable table, its torn tail and its damage; growth of the index and the free list; six threads racing lookups, forgets and reads.
- `src/core.rs`, `src/adapters.rs`, `src/control.rs`: the ends of a parked READ, the ages, view and commit names against their text forms, the wire sizes, the adapter table, the pins.

Run on Linux with no root: `tests/memfd.rs`, the table in a memfd of `hr_fuse::linux` mapped twice: 50,000 nodes grown into it, adopted by the second mapping, dead slots reused before it grows, refusal at the reservation.

Run on the Linux VM as root (`crates/hr-snapfs/scripts/vm-root-tests.sh`; elsewhere each prints `SKIPPED`), and in an unprivileged user namespace as root of a user namespace of one identity (`unshare -Urm`). There the mounted view is that of the one owner, and one test of each file runs only there: a view of another owner is absent from the mount, and the daemon refuses `EnsureSnapshot` for it with `snapfs.view_unsupported`. The daemon tells the core which owners its user namespace maps (`Snapfs::serve_owners`); the core over a fake kernel is never told and serves every owner:

- `tests/mount.rs`, the core behind a real c5 mount made with `hr_fuse::linux`: `lstat` of every path of two commits against `hr_core::StatFields` in every field, listings, content and link targets; an entry and a negative entry are asked for once, an incomplete commit and an `EIO` every time; opens, FLUSH, STATX and extended attributes are each asked once per session; a read of an absent blob waits for its fetch, and its `EIO` is not cached; `find` and `rg -j1 -l` repeated until two passes send equal counts.

The daemon, on macOS and Linux with no root:

- `tests/control.rs`, the control requests and the adapters over the real `Fetcher`, a `FakeUpstream` that holds two commits, node stores that start empty and a `FakeKernel`: `EnsureSnapshot` makes one request with a known root, two without, none the second time, returns a pin and makes the directory answer its LOOKUP; a failed one leaves no pin and remembers nothing; the snapshot entry is made by the call, and a snapshot area with no room refuses it; a READ and a READLINK of an absent blob park and are completed by the fetcher, with their neighbours; 33 miss batches of one commit make one `GetSegments` call; `PrefetchBlobs` makes every blob present; `Stats` names every counter, the eight gauges and the holder, up or down; a create at a commit that is not live, raced with a collection's live list, is pinned before its trees arrive and stays live after its pin is released; the FORGET messages the holder kept are applied and a stray request among them is neither applied nor answered; the socket serves two connections at once and keeps one usable after an error; a drain with 1,000 parked READs answers `Drain`, refuses every later call, writes no reply to the kernel and gives the holder the 1,000 ages and then the release; a blob the server lost is `EIO` and the next read asks again.
- `src/daemon.rs`: `store/VERSION` is written at the first start, another version, a damaged file and a store without the file are refused, a second writer is refused; dropped events show in `events.dropped`.

The daemon behind the real `hr-holder`, on the Linux VM as root (`scripts/vm-daemon-tests.sh`; elsewhere each prints `SKIPPED`), `tests/session.rs`. The daemon is `daemon::run_with` over a `FakeUpstream` in a child process, so that a test can hold the server's answers back; the last test runs the `snapfs` binary:

- start behind the holder without mounting; hello; `EnsureSnapshot`; every path of two fixture commits against the stat contract, with content that was absent until its READ parked; blobs the server lacks fail closed; warm `find` and `rg -j1 -l` until two passes send equal counts; a drain; cached paths with no daemon; the next daemon adopts the node table and the store and the warm pass is still silent;
- a kill under load (spike S3): four readers parked on absent blobs, `SIGKILL`, a LOOKUP of a new name while no daemon runs, nobody fails and nobody returns meanwhile, the holder hands the five requests to the next daemon, all 2,000 files read right;
- a drain with 1,000 READs parked in the daemon (`max_background` raised above 1,000 for it): no reader returns during the drain, the next daemon is told 1,000 ages and answers all;
- the bound: a READ left by a drain with no next daemon fails with `EIO` after the bound, and the error is not cached; with a hung server one thread reads a file three times: the first read fails after two READs that each waited out the bound, the second after one, and the third parks at once and is served when the server answers; a `readlink(2)` of an absent target costs one READLINK and one park timeout, and the next one parks;
- the binary: no holder, another store format, a bad command line, a second snapfs, a server that is down, SIGTERM as a drain, and the end of the session when the holder is killed, each with its exit code.

The monorepo, on the Linux VM as root (`scripts/vm-monorepo.sh`): the `snapfs` binary over `GrpcUpstream` and a real `hyperrepo-server` on loopback that ingested `/var/lib/hyperrepo/mono.git`; every path of HEAD against the stock checkout (names, type, mode, size, content, link target); request counts of fresh and warm `find` and `rg -j1 -l TODO`.

Not written: FORGET from the real kernel (it needs a reclaim, which is global on the shared VM); the daemon under an overlay (P6); the rootless tier (user namespaces are blocked on the rig).

## Performance obligations

B-WARM-DAEMON-ROUNDTRIPS, B-WARM-WORKTREE-ROUNDTRIPS, B-SECOND-WORKTREE-ROUNDTRIPS, B-WRITE-PATH-ROUNDTRIPS, B-PREWARMED-CRAWL-ROUNDTRIPS, B-PAGECACHE-SHARE, B-FRESH-CRAWL; the thresholds are in `bench/budgets.toml`. No allocation and no shared lock on LOOKUP, GETATTR, READDIRPLUS and READ of a present blob; a READ costs its range, not its blob. Counters: `snapfs.*`; `snapfs.roundtrips` is the sum budgets read. Gauges: `snapfs.nodes`, `snapfs.nodes.dead`, `snapfs.nodes.table_bytes`, `snapfs.nodes.reserve_bytes`, `snapfs.pins`.

## Running it

As root, after `hr-holder $(hr holder-args)`: `snapfs [--config <file>]`. It is ready when standard error shows `snapfs: session <16 hex> serves on <n> threads, control at <run>/snapfs.sock`. The park timeout and the thread count are the holder's (they belong to the session); everything else is the configuration's: `node.state_dir` (store, events), `node.run_dir` (sockets), `server.*`, `repo.name`, `fetch.*`, `snapfs.pin_ttl_ms`, `store.max_bytes` (the fetcher's cap). Stop it with SIGTERM or the `drain` request.

## What the daemon is built from

- `daemon::check_store_version` and `open_stores`, then `hr_fuse::linux::attach`, `map_node_memfd`, `NodeTable::open(mem, session, DEFAULT_SNAPSHOT_CAPACITY)`, `attach_collisions`. The reservation must hold the header, the snapshot area (64 MiB at the default capacity) and one slot.
- `Fetcher::new`, `Snapfs::new(SnapfsDeps { .., catalog: RootsCatalog, misses: FetchMisses, .. })`, `daemon::apply_forgets`, `Snapfs::seed_ages`, the resend notification, `Serving`, one thread per descriptor in `core::serve`.
- `control::ControlServer::start(listener, ControlState::new(fs, fetcher, session, holder), drained)`; `control::handle` is the same without a socket.
- `daemon::drain(fs, fetcher, holder, now)`: steps 2 and 3 of a drain.

## Skeleton status

Implemented: everything. The core (`Snapfs::handle` for every opcode of the table in `core.rs`, the ends of a parked READ, `invalidate_commit`, `serve`), all of `NodeTable`, the adapters, the control socket and every request but `Collect`, `daemon::run`, the `snapfs` binary. Each has the tests above; the daemon has run behind the real holder on Linux 7.0.0-15, as the test child and as the binary, and on the monorepo.

Refused on purpose: `Collect` answers `not_implemented` (`snapfs.collect.not_implemented`) until hr-store can drop what a live set does not reach (milestone M4). `Pins::begin_collection`, `Pins::live`, `Fetcher::roots_in_use`, `NodeTable::referenced_trees` and `Snapfs::invalidate_commit` are what it will be built from, and are tested.

Not done, and why:

- The store cap is `store.max_bytes` whole: the mirror and the templates count against that budget too, and nothing tells snapfs their size.
- `PrefetchBlobs` carries no bound; the daemon uses 30 minutes (`control::PREFETCH_BOUND`).
- A READ that parks between the moment a drain takes the ages and the exit is abandoned without its age reaching the holder: it is bounded from its resend, as after a crash.
- Transfers in flight at a drain are not waited for.
- An absent name at the mount root or in a view directory is never cached, so a tool that looks for `.git` or ignore files above its root asks every time (16 lookups for one warm `rg` run on `<mount>/<view>/<commit>` itself). It does not matter for worktrees and is left as it is: a worktree is an overlay mounted at a slot, the directories above its root are not snapfs, and a warm `rg` and a warm `find` in a worktree of the monorepo send 0 requests [measured: `dev/rig/bench.sh rg-warm find-warm`, 2026-11-21]. A crawl of a snapshot path directly, which only root can do, still pays the 16.
- Under overlays it has run as the lower of real worktrees (`dev/rig/e2e.sh`): drained and killed with a reader walking a worktree, no reader error. It has not run in the rootless tier, or with a contract upgrade (two stat contracts in one session answer `EIO` for the older nodes).
