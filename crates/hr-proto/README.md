# hr-proto

The node-to-server wire schema: `proto/hyperrepo/v1/hyperrepo.proto`, the
tonic client and server stubs generated from it at build time, and the
conversions between protobuf bytes fields and `hr-core` ids.

Status: Proposed. Design: [crates and interfaces](../../docs/design/02-crates-and-interfaces.md), section 6; [architecture](../../docs/design/01-architecture.md), section 9.2.

## Responsibility

- The schema of the six calls: `ResolveRef`, `WatchRefs`, `GetTrees`,
  `GetBlobs`, `GetSegments`, `Lease`.
- Limits both ends share: message size, chunk size, HTTP/2 windows, have
  roots, blob streams. These are the protocol's, not settings: no
  configuration key repeats them.
- The names of the version metadata every call carries, and of the
  refusal trailer.
- Packing of ids: 20-byte oids and 32-byte LFS ids, concatenated.

Generated code lives in `OUT_DIR` and is never checked in. The build uses
`protox`, a protobuf compiler in Rust, so no `protoc` binary is needed.

## Dependency wall

May depend on: `hr-core`. Must not depend on: any other workspace crate.
Outside: `tonic` (codegen and client channel only), `tonic-prost`, `prost`.
Named as a dependency by `hr-fetch` and `hr-server` only. `hr-snapfs` and
`hyperrepod` link it, and tonic's client side, through `hr-fetch`. The hook,
the CLI, `hr-track` and `hr-worktree` must stay free of both; the rows of
`crates/hr-testkit/walls.toml` are the check.

## Threading

None of its own. Generated clients and servers run on the caller's tokio
runtime.

## Failure behaviour

A bytes field of the wrong length is a `ProtoError`, never a truncated id.
`ProtoError` carries no kind of the error taxonomy; the receiver gives it
one. `hr-server` answers a request that holds one with `invalid`. `hr-fetch`
reports one in a message of the server as `corrupt`.

Names are UTF-8. Ref names and ref patterns are proto3 `string` fields. Git
accepts a ref name that is not valid UTF-8; such a name cannot cross this
protocol, and the call fails with a decoding error. Whether that limit
stays is not decided: no north-star document states it.

## Changing the schema

A field is never renumbered or reused. A new field must keep an old peer
correct with its default. An unknown enum value reads as unspecified and
fails its item; a stream message with no known part is an error. Anything
else is a new package served beside `hyperrepo.v1`.

The gate is `tests/wire_lock.rs`: it compiles the schema and compares
every field, enum value and method with `proto/hyperrepo/v1/wire.lock`. A
removed or changed line fails. A new part of a oneof that the lock already
holds fails, and no bless records it: an old peer finds no part it knows
in such a message. Any other addition fails until it is recorded with
`HR_PROTO_BLESS=1 cargo test -p hr-proto --test wire_lock`, which only
adds lines. The same file feeds the gate edited copies of the schema (13
removals and changes, 3 further breaking edits, 3 new parts, 3 allowed
additions) and requires the verdict for each. The architecture names Buf
for this; the lock does the same job with no tool outside cargo (design
document, section 15).

The lock does not cover the constants of `src/lib.rs` (limits, metadata
names, the protocol version). A unit test states each value; changing one
means changing that line.

## Tests

All run on macOS and Linux, no root:

- `tests/roundtrip.rs`: the round-trip property. For each of the 19
  messages, 2,000 generated values encode and decode to an equal value,
  with the forecast length and a stable second encoding. The test compiles
  the schema and fails when a message has no generator. The generator is
  this file's own and seeded; a second test feeds the property bytes that
  do not encode the value and requires it to refuse them.
- `tests/wire_lock.rs`: the gate, and the gate under edited schemas.
- Unit tests: id packing; every id helper at every length from 0 to 360
  bytes, with the exact error; the pinned constants; how a chunk with an
  unknown part and an unknown enum value decode.

## Performance obligations

None of its own. The chunk sizes here are what B-MISS-REQUESTS and
B-COLD-FETCH-REQUESTS assume; changing them is a budget change.
