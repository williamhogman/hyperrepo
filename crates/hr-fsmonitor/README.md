# hr-fsmonitor

Git's `core.fsmonitor` hook for hyperrepo worktrees: version and token in, the agent's answer out.

Status: Proposed. Design: [crates and interfaces](../../docs/design/02-crates-and-interfaces.md), section 5; [architecture](../../docs/design/01-architecture.md).

## Responsibility

`hr-fsmonitor --wt <id> [--sock <path>] <version> <token>`: connect to the agent (at `--sock`, else `/run/hyperrepo/agent.sock`; no environment variable), send the worktree id and git's token verbatim, copy the answer to stdout. It parses neither.

Implemented in full.

## Dependency wall

May depend on: `hr-common`. Must not depend on: anything else in the workspace or outside it. No serde, no runtime, no allocation beyond the answer buffer.

## Threading

One thread; one connect, one write, one read, one write to stdout.

## Failure behaviour

Every failure exits non-zero: no agent, a timeout after 5 s, a refused query, a wrong hook protocol version. Git then scans the worktree itself. The hook can fail; it can never under-report. A query the agent did not answer prints nothing unless `HR_FSMONITOR_VERBOSE` is set: git passes the hook's stderr through, and a line there would be in every git command while the agent is down and would fail `hr status`. A wrong command line always prints.

## Tests

- macOS and Linux, no root: the command line, including git's empty token. The socket exchange is tested in `hr-common`.
- Linux with root: under stock git in a real worktree, with the agent up, down and slow.

## Performance obligations

The hook process is 0.5 to 1.7 ms of B-R0 (measured process cost 0.24 ms). The binary is built with the workspace release profile and must not grow a dependency.
