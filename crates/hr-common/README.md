# hr-common

What two hyperrepo processes on one node must agree on, with no serialization framework and no runtime: identities, the fsmonitor token, the error taxonomy, the control frame, the counter registry, the state layout and the rules of durable files.

Status: Proposed. Design: [crates and interfaces](../../docs/design/02-crates-and-interfaces.md), sections 3 to 5; [architecture](../../docs/design/01-architecture.md).

## Responsibility

- `id`: `View`, `SnapshotId`, `WorktreeId` (a ULID), `UlidGenerator`, `Slot`, `Tier` (privileged, rootless), `WorktreeState` (creating, live, parked, condemned, removing), each with one text form.
- `token`: `Token`, `Epoch`, `Stamp`: the 64-byte fsmonitor token and its patch.
- `error`: `ErrorKind` (missing, corrupt, unavailable, refused, invalid, unsupported, internal, not implemented), `Classify`, `ErrorInfo`, exit codes.
- `frame`: the control frame of the agent and snapfs sockets, and the whole of the hook's side: `hook_query`.
- `counter`: `Counter` and `Counters`: every counter a budget reads, by stable name.
- `layout`: `NodeLayout`, `RunLayout`, `VolumeLayout`: every path, in one place.
- `durable`: the 32-byte file header, `checksum64`, `write_atomic`.
- `clock`: the `Clock` trait, its bracketed offset reading, and `ManualClock` for tests. The system clock is in `hyperrepod`, because the boot clock needs libc.
- `identity`: `IdMap`, the uids and gids the user namespace of a process maps, read from `/proc/self/uid_map` and `gid_map`. Whoever carries an owner asks it whether the owner exists: in the one-identity namespace of the rootless tier only the process's own does, and any other is refused before anything is written. A map that is there and cannot be read or understood maps nothing, so every owner is refused; where the kernel has no such files every id exists.

Everything in this crate is implemented, not stubbed.

## Dependency wall

May depend on: `hr-core`. Must not depend on: any other workspace crate, serde, tokio, tonic, libc. Outside: `thiserror`, `blake3`. The hook links this crate and nothing else, so anything added here is added to the hook.

## Threading

No threads. `Counters` is lock-free; everything else is plain data. `hook_query` blocks on one socket with a 5 s bound.

## Failure behaviour

Parsers are strict and typed: a text form that is not canonical is refused, never repaired. An unknown error kind byte from a newer peer reads as `internal`, never as something milder. A durable header with a wrong magic, version or checksum is three different errors.

## Tests

All run on macOS and Linux, no root: golden text forms of ids and tokens, round trips, every refused form, the frame codec over a real Unix socket pair, header damage at every byte, atomic write.

## Performance obligations

`hook_query` is one connect, one write and one read: part of the 0.5 to 1.7 ms hook process inside B-R0. `Counters::add` is one relaxed atomic add: it is on every snapfs request path and must stay free of allocation and locks.
