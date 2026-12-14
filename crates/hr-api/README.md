# hr-api

The typed, serialized contracts of a node: the configuration file, the JSON control messages of the agent and snapfs sockets, and the structured event schema.

Status: Proposed. Design: [crates and interfaces](../../docs/design/02-crates-and-interfaces.md), sections 4, 5 and 9; [architecture](../../docs/design/01-architecture.md).

## Responsibility

- `config`: `Config`, loaded and checked by `Config::load` from defaults, one TOML file and six environment variables; `Config::rig` for the VM; the hook command string; `holder_args`, the command line of `hr-holder`. An empty `node.node_id` means the host name; this crate does not apply that rule, the process that sends the name does.
- `control`: `Request` and `Reply` of the agent socket, `AgentClient`, `call` (the one request and reply exchange both sockets use) and `serve_connection` (its server side, for snapfs and for fakes of either daemon). The agent's socket also carries hook queries, so `hyperrepod` has a loop of its own.
- `snapfs`: `SnapfsRequest` and `SnapfsReply` of the snapfs socket, and the pin rule that keeps a commit live between a create and its record.
- `event`: `Event`, operation and step names, `EventSink`, `JsonLinesSink`, `MemorySink`, `read_events`.
- `text` (private): serde adapters that carry ids as their text form: one, optional, or a list.

Everything in this crate is implemented, not stubbed.

## Dependency wall

May depend on: `hr-core`, `hr-common`. Must not depend on: any other workspace crate, tokio, tonic, libc. Outside: `serde`, `serde_json`, `toml`, `thiserror`. The hook must not depend on this crate.

## Threading

No threads. `AgentClient` blocks on one socket. `JsonLinesSink` owns one writer thread: `emit` puts a line in a bounded queue and never touches the file. The writer thread holds an exclusive lock on the log (`flock`) while it cuts or appends, and waits for it when another sink holds it.

## Failure behaviour

Configuration. An unknown key is an error, not a default. An environment override that is not UTF-8 is an error, not an unset variable. `node.bin_dir` and `node.run_dir` go into the fsmonitor hook command, which git reads from a configuration file and runs through the shell: `Config::load` refuses a relative `node.bin_dir` and any character in either path that is not an ASCII letter, a digit or one of `/._-+,:@`. A configuration built in code is not checked.

Control sockets. A reply is matched to its request by position only (no message carries a request id). `call` therefore shuts a stream down when it did not read one whole reply (a read bound that passed, a closed peer, a malformed frame); later calls on it fail as `unavailable` and never return an earlier request's reply. `serve_connection` answers a whole frame that is no valid request with an `invalid` error and stays usable; a reply that cannot be encoded with an `internal` error; a frame it cannot read (another protocol version: `unsupported`; a malformed header: `invalid`) with that error, and then closes.

Events. An event that is not written is dropped and counted (`events.dropped`): the queue was full, the sink was closed, or the write failed. It never fails or delays the operation that emitted it. A log holds whole lines except for a torn last line, which a process that died or a failed write leaves: `read_events` skips a torn last line, and `JsonLinesSink` cuts it off before every line it appends (and at open, when no other sink holds the lock at that moment), so no later line joins it. Any other malformed line is an error with its line number.

Several sinks may have one log open, in one process or in several: a second daemon that starts on the state of a running one opens the log before it is refused. Every cut and every append is made under an exclusive `flock` on the file, so a sink never cuts into a line another sink is writing, and no written line is lost. A sink that is stuck in a write keeps the lock; the other sinks then drop and count, and their `close` waits. `JsonLinesSink::open` never waits for the lock and takes it only for a log that does not end at a line; it fails on a log that cannot be opened for reading as well as appending. On a file that cannot be locked (a file system without `flock`) every event is dropped and counted. A writer that is not a `JsonLinesSink` takes no lock and is not covered.

Compatibility. A message field may be added with a default; nothing is removed or renamed within one `CONTROL_API_VERSION`. A reader ignores a field it does not know and refuses a variant, or an event outcome, it does not know. `CONTROL_API_VERSION` travels in the hello replies and no peer compares it; the checked version is the frame's version byte.

Limits. Every string and path in a message, and every configuration value, is UTF-8. A ref name, branch name or path that is not UTF-8 cannot be named in a request (encoding fails with an error); git and the kernel accept such names, and no north-star document states this limit yet.

## Tests

No root. Unit tests, on macOS and Linux unless marked:

- configuration: every default and the four paths of `Config::rig`, each written out a second time; each of the six environment overrides, over the defaults and over a file; the three sources of the file's path; an unknown key in every section; every rule of the checks with its refused case and its accepted edge; every ASCII character in the two hook paths; a child process that loads as the binaries do, with a value that is not UTF-8 in each variable;
- messages: the JSON text of every request and reply of both sockets, pinned literally and read back with an unknown field in every struct of it, the nested ones too (the helper has a known-bad test of its own); the text of each severity; which fields are required; a test fails to compile, then fails, when a variant is added without a pinned text;
- sockets: the client over a real socket; whole frames that are no request; frames that cannot be read (version, kind, reserved bytes, length, a peer that closes inside a header); a reply that cannot be encoded; a call after a call that ran into its bound; `AgentClient` against a silent peer, once in its read bound and once in its write bound; a peer that answers with a frame no request gets and goes on answering;
- events: the pinned text of an event and of every operation and step name; both rules of `read_events` with the line number of every position; a torn tail (short, longer than a block, ending inside a character) followed by a new sink, and one left while a sink has the log open; an open and an append while another holder has the lock; two open sinks that write in turns; one sink writing lines of more than a page while four threads open and close sinks on its log, with every event written or counted; a sink on `/dev/full`, a queue filled behind a FIFO that nobody reads, and a write that fails inside a line under a file size limit (these three on Linux only).

`tests/hook_git.rs` needs `git` and `sh`: every configuration that loads renders a hook command that stock git reads back from a `config.worktree` and that the shell splits into the same words, and the characters the load refuses include the ones either misreads.

Not tested: a log on a file system without `flock`; a log shared by two processes (the tests share it between sinks of one process, each with its own open file, which is what `flock` tells apart); anything on macOS in the review that added the lock.

## Performance obligations

None on a hot path: the hook's message is not JSON. A create request and reply are one small JSON object each, inside step 1 of the creation budget (B-CREATE-WARM). `emit` does not touch the file. The writer thread makes five system calls per line (lock, size, read of the last block, write, unlock) where it made one before the lock. Measured once on a shared Linux machine, an indication and no budget: about 5.6 µs per line against about 1.6 µs without the lock, so one writer takes about 180,000 lines a second before its queue fills and events are dropped and counted.
