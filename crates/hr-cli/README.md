# hr-cli

The `hr` command: create, remove, list, status, fork, attach, detach, eject, salvage, doctor, prefetch, stats, hello, shutdown, holder-args and help.

Status: Proposed. Design: [crates and interfaces](../../docs/design/02-crates-and-interfaces.md), section 7.8; [architecture](../../docs/design/01-architecture.md).

## Responsibility

Parse the command line, send one request to the agent, print the reply, exit with the code of the error taxonomy. `hr status` wraps stock `git status` and is truthful where stock git is not. `hr status`, `hr eject` and `hr salvage` run in the caller's own process and need no agent; `hr holder-args` prints the holder's command line for the configuration. There is no plain tier: without a tier `hr create` fails with `agent.no_tier`.

## Dependency wall

May depend on: `hr-common`, `hr-api`, `hr-worktree`. Must not depend on: `hyperrepod`, `hr-fetch`, `hr-proto`, `hr-snapfs`, `hr-store` directly, tokio, tonic. Outside: `thiserror`, `serde_json`. No argument parsing library: the grammar is sixteen commands. The agent socket is the configuration's; no environment variable names it.

## Threading

One thread, synchronous.

## Failure behaviour

Every error prints `hr: <code> (<kind>): <message>` on stderr, or one JSON object with `--json`, and exits with `ErrorKind::exit_code`. Exit 1 means the command ran and the answer is no (a dirty status or one that cannot be trusted, a failed doctor check, an attach refusal, a detach that left a worktree mounted). `hr status` prints git's output unchanged and exits non-zero when git wrote anything to stderr, when the session behind the worktree is not healthy, and when the agent does not answer (then with the exit code of `unavailable`): the exit code of `git status` alone is not proof of a clean tree. `hr create` and `hr fork` print the new worktree's path and nothing else.

## Tests

- macOS and Linux, no root: the parser (every command, every mistake), the usage text against the list of commands (`hr help`, `--help` and `-h` print it and exit 0 with no agent and no configuration), the text form of every reply, exit codes, whole commands against a scripted agent socket in text and JSON, `status` against a scripted git (clean, dirty, stderr output, a dead session, the agent down).
- Linux with root: the built binary against the agent on real overlays (`crates/hyperrepod/tests/vm.rs`), and against the whole stack as an ordinary user (`dev/rig/e2e.sh`: create, fork, remove, status, doctor, and as root attach and shutdown). Through the oracle provider: not yet.

## Performance obligations

Process start and one socket round trip are inside B-CREATE-WARM and B-R0 as measured end to end; the binary must stay free of anything that initialises at start.

## Skeleton status

Implemented: the parser, every agent command with text and JSON output (`shutdown` included), `status`, `eject`, `salvage`, `holder-args`, `help`, exit codes. Nothing is stubbed.
