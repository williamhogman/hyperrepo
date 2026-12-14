# hr-fuse

The FUSE session of a node: the kernel wire format, INIT negotiation, the owned transport, the node table memory, the descriptor holder and its handover protocol, a fake kernel. Also the `hr-holder` binary.

Status: Proposed. Design: [crates and interfaces](../../docs/design/02-crates-and-interfaces.md), section 7.3; [architecture](../../docs/design/01-architecture.md), sections 5.3 and 5.7.

## Responsibility

- `abi`: the FUSE kernel wire format snapfs uses: opcodes, headers, INIT flags and their kernel names, Linux errno values, the resend bit, the fixed replies (STATFS, the resend notification).
- `session`: INIT negotiation and configuration c5; the check that the kernel's own request timeout is off.
- `transport`: the `Transport` trait and per-thread buffers, and the kernel rule every user follows: a reply is accepted only on the descriptor its request was read from.
- `mem`: `NodeMem`, shared memory as atomic words, and `HeapMem`.
- `holder`: the handover protocol (packets, `HandoverBatch::packets`, `HandoverReader`) and `HolderCore`, the holder's logic while no snapfs is attached; `HolderArgs`.
- `fake`: `FakeKernel`, several descriptors over one queue, with the kernel's rules for replies and resends.
- `linux`: `mount(2)` and `open_session` (mount, INIT, clones), `DevFuse`, the node table memfd, the `SOCK_SEQPACKET` socket with descriptor passing, `attach` (the snapfs side of a handover), and what a one-thread `poll` loop needs.
- `hr-holder`: keeps the session.

The transport is owned, not a library's: fuser and libfuse cannot attach to a session past INIT, which the holder design needs (architecture, section 5.3).

## Dependency wall

May depend on: `hr-common`, and nothing else of the workspace. Must not link: `hr-store`, `hr-api`, serde, toml, tokio, tonic, zstd, anyhow. Outside: `thiserror`, `libc` (Linux only). `hr-holder` is the one process whose death loses the session; whatever this crate links, it links. The holder reads no configuration file: its numbers are arguments, rendered from the configuration by `hr holder-args`.

`unsafe` is in `linux.rs` only, each block with its invariant.

## Threading

`hr-holder` is one thread in a `poll` loop. `Transport` is used by many request threads at once.

## The holder

Start: check that `fs.fuse.default_request_timeout` and `fs.fuse.max_request_timeout` are 0 or absent, create `<run>` (0711: searchable, so that the hook and `hr` reach `<run>/agent.sock` as any user; not listable), lock it (one holder per run directory; the lock goes with the process), detach the mount of a dead holder at `<run>/snap`, mount, complete INIT, clone, create the node table memfd, listen on `<run>/holder.sock` (0600). A kernel that lacks a required INIT flag is refused with the flag's name, exit 7, and the mount is removed.

Descriptors: the mount's own and `threads - 1` clones are what a snapfs gets, as duplicates. One more clone is the holder's own: it is non-blocking, no snapfs ever gets it, and it is the only one the holder reads and answers on.

Stop: SIGTERM or SIGINT unmounts, removes the socket and exits 0. A mount that is busy (overlays over it) is detached lazily, and the holder says that those mounts are dead. A mount that someone else unmounted ends the holder with exit 6.

## Failure behaviour

With snapfs gone the holder writes the resend notification, answers IOCTL (`ENOTTY`), STATFS and FLUSH (`ENOSYS`), keeps FORGET messages, and remembers every other request by key and first-seen time; each fails with `EIO` one park timeout after it was first read. A handover carries the age of every key the holder knows, also of the READs a draining snapfs named that the holder has not read back yet: a snapfs that attaches right after a drain reads those itself and must know their first time. No request that expects a reply crosses the holder socket in either direction: whoever takes over writes the resend notification and reads the requests again. A snapfs that goes away before `Serving` is a close like any other; the FORGET messages it was sent are kept for the next one. A send to a snapfs that does not read fails after one park timeout. A handover of another major version, like a node table of another major layout, is a session change.

## Kernel facts

All [measured: `crates/hr-fuse/scripts/vm.sh root-test -- --nocapture` in the VM, Linux 7.0.0-15-generic arm64, 2026-11-19]. Each line is an assertion of the named test; `KERNEL-FACT` lines of the output carry the values.

Fact|Result|Test
---|---|---
Wire sizes, offsets, opcodes, flag bits, notify codes, errno values|96 values equal the header installed for user space and the header of the running kernel; protocol 7.45|`abi_header`
INIT of the rig's kernel|protocol 7.45, read-ahead 128 KiB, flags `0x5ff73fffffb`: every flag c5 requires or asks for is offered|`kernel_facts`: `init_offers_...`
The reply is applied|flags in effect `0xc041c62001`; `max_background` 256 and `congestion_threshold` 192 in `/sys/fs/fuse/connections`; mount `ro,nosuid,nodev`, no `allow_other`, `max_read=1048576`|the same
Infinite timeouts|one LOOKUP per name, present or absent; one GETATTR, of the mount root|`kernel_facts`: `c5_costs_...`
Zero-message open and opendir|one OPEN and one OPENDIR per session, no RELEASE, no RELEASEDIR; not a matter of a reply flag|the same, both arms
READDIRPLUS with cached readdir|no READDIR; a second listing sends nothing; listed names need no LOOKUP. Without the flag: READDIR, and one LOOKUP per name|the same, against the control arm
Cached symlinks|one READLINK per link; without the flag one per call|the same
Parallel directory operations|two LOOKUPs in one directory are in flight together; without the flag the second waits for the first|the same
Once per session, answered `ENOSYS`|FLUSH (at the first close of a file), and STATX for a caller that asks for a birth time|the same
A reply on another descriptor|`ENOENT`; the request stays in flight and the caller blocked; one pending request makes every descriptor readable|`a_reply_is_accepted_only_...`
`FUSE_NOTIFY_RESEND`|the write is taken whole; requests in flight on every clone return to the head of the one queue with bit 63 set in `unique`, before requests that were only pending; a second resend keeps the id; their order is not their age|`a_resend_returns_...`
INTERRUPT after a resend|names the id with bit 63; its own `unique` is that id with bit 0 set; a killed caller whose request was read does not die before the answer|`an_interrupt_names_...`
Copies of a clone|a request read through one copy is answered through a duplicate after the first closed; closing the last copy fails its requests with `ECONNABORTED`|`a_clone_keeps_...`
A READ answered `EIO`|the kernel asks the page a second time before the caller sees the error: a reader of a READ parked to the bound waits two park timeouts|`a_read_that_fails_...`
A serving process killed with a READ and a LOOKUP in flight on two descriptors|the callers stay blocked; after the holder's resend the next process reads both with bit 63 and answers them|`holder`: `a_snapfs_is_killed_...`
A memfd grown by one process|the next process maps it at the grown size and reads what was written; a shrink is refused by the seal|`holder` (three processes), `plumbing`
A file attribute IOCTL answered `ENOTTY`|the caller sees `EOPNOTSUPP` on this kernel|`holder`: `the_holder_alone_...`
A killed holder|its mount stays and fails first touches with `ENOTCONN`|`holder`: `a_new_holder_...`
One `SCM_RIGHTS` message|carries 253 descriptors|`plumbing`

Not run: a kernel below protocol 7.40 or without a required flag (the refusal is a host test over recorded bytes); the two request-timeout sysctls set to a value (read in source only: a change of a global setting on the shared VM); a user namespace (blocked on the rig).

## Tests

- macOS and Linux, no root: the wire codecs; `negotiate` against the recorded INIT of the rig (accepted, too old, each required flag missing by name); `HolderCore` over `FakeKernel`; the handover codecs and reader; `HolderArgs`; `HeapMem`; the command line of `hr-holder` (`tests/cli.rs`).
- Linux, no root: `tests/abi_header.rs` (needs `cc`), `tests/plumbing.rs`.
- Linux, root: `tests/kernel_facts.rs` (a mount served by the test) and `tests/holder.rs` (the real `hr-holder`, with a stand-in snapfs as a child process). Elsewhere each prints `SKIPPED`.
- Linux, root of a user namespace (unprivileged user namespace on Linux 6.12): the same two files; a FUSE mount needs no more than that. Two parts differ in a user namespace of one identity, and only there: without fusectl mounted, which such a namespace cannot do, the limits of the connection cannot be read and that part prints `SKIPPED`; without `lsattr` the test sends the file attribute ioctl itself. On real root a missing fusectl mount or a missing `lsattr` fails the test, as before.

`scripts/vm.sh` runs cargo for this crate in the VM; `root-test` builds as the user and runs the test binaries through sudo. `scripts/vm-repeat.sh N` repeats the root run and checks that no mount, process or directory is left.

## Performance obligations

None on a warm path: the holder reads nothing while a snapfs is attached. `holder.*` counters, read by a snapfs with a `Counters` packet.

## Skeleton status

Implemented: everything. `abi`, `session` (`negotiate`, `C5`), `transport`, `mem`, `holder`, `fake`, `linux`, and `hr-holder`.

Not here: the snapfs daemon that takes the session (`hr-snapfs`, package P4, second half); it starts from `linux::attach`.
