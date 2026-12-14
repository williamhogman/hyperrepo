//! `hr-fsmonitor`: git's `core.fsmonitor` hook for hyperrepo worktrees.
//!
//! Git runs `<core.fsmonitor> <version> <token>` through the shell, with
//! the worktree root as the working directory. `core.fsmonitor` is
//! `<bin>/hr-fsmonitor --wt <worktree id>`, so the full command line is
//!
//! ```text
//! hr-fsmonitor --wt <id> [--sock <path>] <version> <token>
//! ```
//!
//! The hook connects to the agent, sends the worktree id from its
//! argument and git's token verbatim, and copies the answer to stdout:
//! `<new token> NUL (<path> NUL)*`. It parses neither. The agent answers
//! for the worktree in the argument, never for an id inside the token
//! (architecture, section 7.5, "Who is asking").
//!
//! Every failure exits non-zero. Git then scans the worktree itself,
//! which is slow and always correct: the hook can fail, it can never
//! under-report.
//!
//! What a failure prints. Git passes the hook's stderr through to its
//! own, with exit 0 [measured: git 2.53.0, a hook that prints and exits
//! 1 under `git status --porcelain`, 2026-11-19]. A line there would put
//! noise into every git command of every worktree for as long as the
//! agent is down, and would fail `hr status`, which treats any stderr
//! output as a failed status. So a query the agent could not answer
//! (down, slow, or an error reply) prints nothing unless
//! `HR_FSMONITOR_VERBOSE` is set; the agent's own events and `hr doctor`
//! are where that state is seen. A wrong command line always prints: it
//! is a configuration defect, not a state.
//!
//! The socket is `--sock`, else `/run/hyperrepo/agent.sock`. No
//! environment variable names it: the agent writes `--sock` into the
//! hook command when its run directory is not the default
//! (`hr_api::Config::hook_command`), so the socket has one home.

use std::ffi::OsString;
use std::io::Write;
use std::os::unix::ffi::OsStrExt;
use std::path::PathBuf;
use std::process::ExitCode;

use hr_common::frame::{FsmonitorQuery, HOOK_PROTOCOL_VERSION, hook_query};

/// The agent socket of the default run directory.
const DEFAULT_SOCKET: &str = "/run/hyperrepo/agent.sock";

/// What the command line said.
struct Args {
    worktree: OsString,
    socket: PathBuf,
    version: OsString,
    token: OsString,
}

fn parse(mut args: impl Iterator<Item = OsString>) -> Result<Args, &'static str> {
    const USAGE: &str = "usage: hr-fsmonitor --wt <id> [--sock <path>] <version> <token>";
    let mut worktree = None;
    let mut socket = None;
    let mut positional = Vec::new();
    while let Some(arg) = args.next() {
        if arg == "--wt" {
            worktree = Some(args.next().ok_or(USAGE)?);
        } else if arg == "--sock" {
            socket = Some(PathBuf::from(args.next().ok_or(USAGE)?));
        } else {
            positional.push(arg);
        }
    }
    // Git passes an empty token after a failed hook call; it is still an
    // argument.
    let [version, token] = <[OsString; 2]>::try_from(positional).map_err(|_| USAGE)?;
    let socket = socket.unwrap_or_else(|| PathBuf::from(DEFAULT_SOCKET));
    Ok(Args { worktree: worktree.ok_or(USAGE)?, socket, version, token })
}

/// Why the hook failed.
enum Failure {
    /// The command line is wrong: always reported.
    Usage(String),
    /// The agent did not answer the query: reported only when asked.
    Agent(String),
}

fn run() -> Result<(), Failure> {
    let args = parse(std::env::args_os().skip(1)).map_err(|usage| Failure::Usage(usage.into()))?;
    if args.version.as_bytes() != [b'0' + HOOK_PROTOCOL_VERSION] {
        return Err(Failure::Usage(format!(
            "hook protocol version {:?} is not supported; set core.fsmonitorHookVersion=2",
            args.version
        )));
    }
    let query = FsmonitorQuery {
        worktree: args.worktree.as_bytes(),
        hook_version: HOOK_PROTOCOL_VERSION,
        token: args.token.as_bytes(),
    };
    let mut stdout = std::io::stdout().lock();
    hook_query(&args.socket, &query, &mut stdout)
        .map_err(|error| Failure::Agent(format!("agent at {}: {error}", args.socket.display())))
}

fn main() -> ExitCode {
    let message = match run() {
        Ok(()) => return ExitCode::SUCCESS,
        Err(Failure::Usage(message)) => Some(message),
        Err(Failure::Agent(message)) => {
            std::env::var_os("HR_FSMONITOR_VERBOSE").is_some().then_some(message)
        }
    };
    if let Some(message) = message {
        // Stderr may be closed; there is nothing more to do then.
        let _ = writeln!(std::io::stderr(), "hr-fsmonitor: {message}");
    }
    ExitCode::FAILURE
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args(list: &[&str]) -> Result<Args, &'static str> {
        parse(list.iter().map(OsString::from))
    }

    #[test]
    fn the_pinned_command_line_parses() {
        let parsed = args(&["--wt", "01ARZ3NDEKTSV4RRFFQ69G5FAV", "2", "hr1:x"]).unwrap();
        assert_eq!(parsed.worktree, "01ARZ3NDEKTSV4RRFFQ69G5FAV");
        assert_eq!(
            (parsed.version.as_os_str(), parsed.token.as_os_str()),
            ("2".as_ref(), "hr1:x".as_ref())
        );
        let with_socket = args(&["--wt", "X", "--sock", "/tmp/a.sock", "2", ""]).unwrap();
        assert_eq!(with_socket.socket, PathBuf::from("/tmp/a.sock"));
        assert_eq!(with_socket.token, "");
    }

    #[test]
    fn a_wrong_command_line_is_refused() {
        assert!(args(&["2", "token"]).is_err());
        assert!(args(&["--wt", "X", "2"]).is_err());
        assert!(args(&["--wt", "X", "2", "t", "extra"]).is_err());
        assert!(args(&["--wt"]).is_err());
    }
}
