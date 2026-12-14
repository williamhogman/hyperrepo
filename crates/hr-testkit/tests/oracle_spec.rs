//! The provider spec the differential oracle uses for hyperrepo
//! worktrees must load with the oracle's own reader, and must keep the
//! rules that make its events mean something.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use hr_oracle::ops::Op;
use hr_oracle::provider::{CommandSpec, SubjectSpec};
use hr_oracle::replay::ReplayFile;

/// An event is one `&&` chain: no step's failure is passed over. A
/// remount or a session loss whose `hr detach` failed, because a
/// worktree is busy or for any other reason, did not happen, and the
/// event fails with what `hr` said. It is not turned into an attach of
/// what is still mounted with a note in a log the oracle deletes
/// (`mod stubbed` runs the snippets, on Linux).
fn no_event_passes_over_a_failure(events: &BTreeMap<String, String>) {
    for (name, snippet) in events {
        assert!(!snippet.contains("||"), "{name}: {snippet}");
        assert!(!snippet.contains(';') && !snippet.trim().contains('\n'), "{name}: {snippet}");
        assert!(!snippet.contains("events.log"), "{name}: {snippet}");
    }
    for name in ["remount", "session-loss"] {
        let snippet = &events[name];
        let detach = snippet.find("hr --config \"$HR_CONFIG\" detach >&2 && ");
        let attach = snippet.find("hr --config \"$HR_CONFIG\" attach");
        assert!(detach.is_some_and(|at| attach.is_some_and(|then| at < then)), "{name}: {snippet}");
    }
}

#[test]
fn the_hyperrepo_provider_spec_loads() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle/hyperrepo.toml");
    let spec = CommandSpec::from_file(&path).unwrap();
    assert!(spec.create.contains("hr-oracle-stack start"));
    assert!(spec.create.contains("--link \"$HR_ORACLE_WORKTREE\""));
    assert!(spec.remove.contains("remove --force"));
    // A provider that needs a settle step to be correct is defective.
    assert_eq!(spec.settle, None);
    let events: Vec<&str> = spec.events.keys().map(String::as_str).collect();
    assert_eq!(
        events,
        [
            "agent-start",
            "agent-stop",
            "audit",
            "drop-caches",
            "remount",
            "session-loss",
            "snapfs-kill"
        ]
    );
    // The oracle runs events inside the worktree: a snippet that stays
    // there keeps the mount busy and turns an unmount into a no-op.
    for (name, snippet) in &spec.events {
        assert!(snippet.starts_with("cd / && "), "{name}: {snippet}");
    }
    // The generator draws events in any order, also one that asks the
    // agent right after `agent-stop`: such a snippet starts what that
    // event stopped before its first `hr` call, or the run ends with an
    // environment error (found by the first run against the real stack).
    for (name, snippet) in &spec.events {
        if let Some(first_call) = snippet.find("hr --config") {
            let started = snippet.find("hr-oracle-stack start");
            assert!(started.is_some_and(|at| at < first_call), "{name}: {snippet}");
        }
    }
    // The oracle's fixture is not bare: the source is asked with `-C`.
    // With `--git-dir` the branch test always failed, the worktree was
    // made detached and every run diverged at step 0.
    assert!(spec.create.contains("git -C \"$HR_ORACLE_SOURCE\" show-ref"));
    assert!(!spec.create.contains("--git-dir=\"$HR_ORACLE_SOURCE\""));
    no_event_passes_over_a_failure(&spec.events);
    // The end of a run stops the stack last, so its exit code is the
    // stack script's: 3 when a process died on its own.
    assert!(spec.remove.trim_end().ends_with("\nhr-oracle-stack stop"));
    assert_eq!(spec.env["HR_CONFIG"], "${HR_ORACLE_SCRATCH}/config.toml");
    // The socket has one home, the configuration.
    assert!(!spec.env.contains_key("HR_AGENT_SOCK"));
}

#[test]
fn the_stack_script_waits_for_answers_and_shares_no_global_path() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle/hr-oracle-stack");
    let script = std::fs::read_to_string(path).unwrap();
    // Readiness by answer: no test for the existence of a socket file.
    assert!(!script.contains("[ -e "), "readiness must not be a file test");
    assert!(script.contains("until_ok \"the node\" node_up"));
    assert!(script.contains("until_ok \"the server\" server_up"));
    // Each process starts when the one before it says it is ready: an
    // agent started right after snapfs found no tree store and left.
    assert!(script.contains("hr-holder) echo \"listens on\""));
    assert!(script.contains("snapfs) echo \"serves on\""));
    assert!(script.contains("await_line \"$1\" \"$ready\" \"$before\""));
    // The mount root under /tmp is the script's own, and `stop` removes
    // it: 26 of them were left by the first runs. Nothing is unmounted
    // lazily to get there.
    assert!(script.contains("rm -rf \"$mounts\""));
    assert!(!script.contains("umount -l") && !script.contains("--lazy"));
    // A process that died on its own is never started again without a
    // word: `start` and `kill` look first and exit 3, `stop` exits 3
    // when it is done (`mod stubbed` runs the script, on Linux).
    assert_eq!(script.matches("    none_died || exit 3\n").count(), 2);
    assert!(script.contains("    none_died || lost=1\n"));
    assert!(script.contains("    [ \"$lost\" -eq 0 ] || exit 3\n"));
    // Mount points are derived from the scratch directory.
    assert!(script.contains("mounts=\"/tmp/hr-oracle-$tag\""));
    assert!(!script.contains("/tmp/hr-oracle/"));
}

/// The first `remount` or `session-loss` of a stored list that comes
/// while a `handle_open` is held, as its step and the step that opened
/// the handle: the provider fails that event, so a replay through it
/// ends there with an environment error.
fn first_event_with_a_handle_held(ops: &[Op]) -> Option<(usize, usize)> {
    let mut held: BTreeMap<u8, usize> = BTreeMap::new();
    for (step, op) in (1..).zip(ops) {
        match op {
            Op::HandleOpen { slot, .. } => {
                held.entry(*slot).or_insert(step);
            }
            Op::HandleClose { slot } => {
                held.remove(slot);
            }
            Op::SubjectEvent { name } if name == "remount" || name == "session-loss" => {
                if let Some(opened) = held.values().min() {
                    return Some((step, *opened));
                }
            }
            _ => {}
        }
    }
    None
}

/// The README's table of stored replays says what a replay of each file
/// returns through the provider under test. A file whose list meets a
/// `remount` or a `session-loss` with a handle held ends there with
/// exit 2 and never shows the divergence it stores: the table must say
/// so of that file, with the step, and of no other.
#[test]
fn the_readme_names_the_stored_replays_that_end_at_a_busy_worktree() {
    let crate_dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    let replays = crate_dir.join("oracle/replays");
    let mut files = Vec::new();
    for entry in std::fs::read_dir(&replays).unwrap() {
        let path = entry.unwrap().path();
        if path.is_dir() && path.file_name().unwrap() != "recorded" {
            files.extend(std::fs::read_dir(&path).unwrap().map(|entry| entry.unwrap().path()));
        } else if path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    assert!(files.len() >= 11, "{files:?}");
    let readme = std::fs::read_to_string(crate_dir.join("README.md")).unwrap();
    let rows: Vec<&str> = readme.lines().filter(|line| line.starts_with("| `")).collect();
    let mut ending_early = BTreeSet::new();
    for path in &files {
        let name = path.strip_prefix(&replays).unwrap().to_str().unwrap().to_owned();
        let stored = ReplayFile::load(path).unwrap();
        let Some((step, opened)) = first_event_with_a_handle_held(&stored.ops) else {
            continue;
        };
        let row = rows.iter().find(|row| row.starts_with(&format!("| `{name}` ")));
        let row = row.unwrap_or_else(|| panic!("{name} ends at step {step}: no row of its own"));
        for needed in ["Exit 2", &format!("at step {step}"), &format!("operation {opened} opened")]
        {
            assert!(row.contains(needed), "{name}: the row lacks {needed:?}: {row}");
        }
        assert!(!row.contains("Exit 1"), "{name}: {row}");
        ending_early.insert(name);
    }
    // What the table says today. A file that `dev/rig/check/oracle.sh`
    // writes over one of these changes it: then the table changes too.
    assert_eq!(ending_early, BTreeSet::from(["seed-2.replay.json".to_owned()]));
    for row in &rows {
        if row.contains("Exit 2") {
            assert!(
                ending_early.iter().any(|name| row.starts_with(&format!("| `{name}` "))),
                "{row}"
            );
        }
    }
}

/// The replay this provider's change stored is replayed as stored by
/// whoever does not pass `--subject`: the provider it carries keeps the
/// rules of the provider under test. Its first form carried a `remount`
/// that passed over a failed `hr detach`.
#[test]
fn the_replay_written_through_this_provider_carries_no_event_that_passes_over_a_failure() {
    let path = Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("oracle/replays/eintr-under-load/seed-11.replay.json");
    let stored = ReplayFile::load(&path).unwrap();
    let SubjectSpec::Command(carried) = &stored.subject else {
        panic!("{}: not a command provider", path.display());
    };
    no_event_passes_over_a_failure(&carried.events);
    // No operation: a replay does what `run --seed 11 --steps 0` does,
    // and the divergence it stores is the one the README names.
    assert!(stored.ops.is_empty());
    let divergence = stored.divergence.unwrap();
    assert_eq!(divergence.step, 0);
    assert!(divergence.detail.contains("os error 4 (Interrupted)"), "{}", divergence.detail);
}

/// The provider's snippets and its stack script, run as the oracle runs
/// them, against stand-ins for the product's binaries: what an event
/// does when `hr detach` fails, and what the script does about a
/// process that died on its own. Linux only: the script keeps its mount
/// root under `/tmp` and reads `/proc`, and the host is not written to
/// outside this repository. No root, no mount.
// Helpers outside a test function unwrap too: a failed step of a test is
// a failed test.
#[cfg(target_os = "linux")]
#[allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]
mod stubbed {
    use std::ffi::OsString;
    use std::os::unix::fs::PermissionsExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, Output};
    use std::time::{Duration, Instant};

    use hr_oracle::provider::CommandSpec;

    /// `hr`: answers what the stack script and the snippets ask, writes
    /// every call to `hr.calls`, and exits from `detach` with the code
    /// in `detach.exit`, after saying on stdout what the real one says.
    const HR: &str = r#"#!/bin/sh
here=$(dirname "$0")
echo "$*" >> "$here/hr.calls"
[ "$1" = --config ] && shift 2
case "$*" in
"--json stats") printf '"up": true\n"up": true\n"up": true\n' ;;
"--json hello") echo '"server_up": true' ;;
detach)
    code=$(cat "$here/detach.exit" 2>/dev/null || echo 0)
    [ "$code" = 0 ] || echo "still mounted: a worktree is in use (stand-in, exit $code)"
    exit "$code"
    ;;
esac
"#;

    /// A process of the stack: says its ready line and stays.
    const STAYS: &str =
        "#!/bin/sh\necho \"$(basename \"$0\") listens on and serves on nothing\"\nexec sleep 600\n";

    /// snapfs ends with its session: when the holder is gone, it leaves
    /// with the code of `snapfs.daemon.session_gone`.
    const SNAPFS: &str = r#"#!/bin/sh
echo "snapfs serves on nothing"
holder=$(cat "$HR_ORACLE_SCRATCH/pids/hr-holder")
while kill -0 "$holder" 2>/dev/null; do sleep 0.05; done
exit 6
"#;

    /// snapfs of a build whose agent does not outlive a new snapfs: it
    /// kills the agent the pid file names, behind the script's back,
    /// before it says it is ready. The first start finds no agent yet.
    const SNAPFS_TAKES_THE_AGENT: &str = r#"#!/bin/sh
agent=$(cat "$HR_ORACLE_SCRATCH/pids/hyperrepod" 2>/dev/null)
if [ -n "$agent" ]; then
    kill -9 "$agent"
    while kill -0 "$agent" 2>/dev/null; do sleep 0.05; done
fi
echo "snapfs serves on nothing"
holder=$(cat "$HR_ORACLE_SCRATCH/pids/hr-holder")
while kill -0 "$holder" 2>/dev/null; do sleep 0.05; done
exit 6
"#;

    /// `hr` of a build whose agent dies when the node is asked. The two
    /// questions of `start` need the agent: with the file `agent.dies`
    /// beside this stand-in, the next of them kills the agent the pid
    /// file names, behind the script's back, and a dead agent does not
    /// answer. Everything else is `hr-answers` beside it (the `HR` above).
    const HR_ASKS_THE_AGENT: &str = r#"#!/bin/sh
here=$(dirname "$0")
case "$*" in
*"--json stats" | *"--json hello")
    agent=$(cat "$HR_ORACLE_SCRATCH/pids/hyperrepod" 2>/dev/null)
    if [ -e "$here/agent.dies" ] && [ -n "$agent" ]; then
        rm "$here/agent.dies"
        kill -9 "$agent"
        while kill -0 "$agent" 2>/dev/null; do sleep 0.05; done
    fi
    if [ -z "$agent" ] || ! kill -0 "$agent" 2>/dev/null; then
        echo "hr: the agent does not answer (stand-in)" >&2
        exit 69
    fi
    ;;
esac
exec "$here/hr-answers" "$@"
"#;

    struct Stack {
        dir: PathBuf,
        path: OsString,
        spec: CommandSpec,
    }

    impl Stack {
        fn new(name: &str) -> Stack {
            let dir = std::env::temp_dir()
                .join(format!("hr-testkit-oracle-{}-{name}", std::process::id()));
            let _ = std::fs::remove_dir_all(&dir);
            let bin = dir.join("bin");
            std::fs::create_dir_all(&bin).unwrap();
            let stubs = [
                ("hr", HR),
                ("hr-fsmonitor", "#!/bin/sh\n"),
                ("hyperrepo-server", STAYS),
                ("hr-holder", STAYS),
                ("snapfs", SNAPFS),
                ("hyperrepod", STAYS),
            ];
            for (file, text) in stubs {
                std::fs::write(bin.join(file), text).unwrap();
                std::fs::set_permissions(bin.join(file), std::fs::Permissions::from_mode(0o755))
                    .unwrap();
            }
            let oracle = Path::new(env!("CARGO_MANIFEST_DIR")).join("oracle");
            let mut path = OsString::from(&bin);
            path.push(":");
            path.push(&oracle);
            path.push(":");
            path.push(std::env::var_os("PATH").unwrap_or_else(|| OsString::from("/usr/bin:/bin")));
            let spec = CommandSpec::from_file(&oracle.join("hyperrepo.toml")).unwrap();
            Stack { dir, path, spec }
        }

        fn scratch(&self) -> PathBuf {
            self.dir.join("scratch")
        }

        /// Run a command line as the oracle runs a snippet.
        fn sh(&self, script: &str) -> Output {
            let scratch = self.scratch();
            let mut command = Command::new("sh");
            command.arg("-c").arg(script).current_dir(&self.dir).env_clear();
            command.env("PATH", &self.path);
            command.env("HR_ORACLE_SOURCE", self.dir.join("source"));
            command.env("HR_ORACLE_COMMIT", "main");
            command.env("HR_ORACLE_WORKTREE", self.dir.join("worktree"));
            command.env("HR_ORACLE_SCRATCH", &scratch);
            for (key, value) in &self.spec.env {
                let value = value.replace("${HR_ORACLE_SCRATCH}", scratch.to_str().unwrap());
                command.env(key, value);
            }
            command.output().unwrap()
        }

        fn script(&self, args: &str) -> Output {
            self.sh(&format!("hr-oracle-stack {args}"))
        }

        fn event(&self, name: &str) -> Output {
            self.sh(&self.spec.events[name])
        }

        fn pid(&self, process: &str) -> String {
            std::fs::read_to_string(self.scratch().join("pids").join(process))
                .unwrap_or_default()
                .trim()
                .to_owned()
        }

        /// Kill a process behind the script's back, as a crash does, and
        /// wait until it is gone.
        fn crash(&self, process: &str) -> String {
            let pid = self.pid(process);
            assert!(Command::new("kill").args(["-9", &pid]).status().unwrap().success());
            let deadline = Instant::now() + Duration::from_secs(10);
            while Path::new("/proc").join(&pid).exists() {
                assert!(Instant::now() < deadline, "{process} {pid} did not go");
                std::thread::sleep(Duration::from_millis(10));
            }
            pid
        }

        /// Put a stand-in into the stack's `bin`, before the first start.
        fn stand_in(&self, file: &str, text: &str) {
            let path = self.dir.join("bin").join(file);
            std::fs::write(&path, text).unwrap();
            std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
        }

        fn detach_exits(&self, code: i32) {
            std::fs::write(self.dir.join("bin/detach.exit"), code.to_string()).unwrap();
        }

        /// The calls of `hr` since the last look.
        fn calls(&self) -> Vec<String> {
            let file = self.dir.join("bin/hr.calls");
            let calls = std::fs::read_to_string(&file).unwrap_or_default();
            let _ = std::fs::remove_file(&file);
            calls
                .lines()
                .map(|call| call.split_once(' ').map_or("", |(_, rest)| rest))
                .map(|call| call.split_once(' ').map_or(String::new(), |(_, rest)| rest.to_owned()))
                .collect()
        }

        /// The script's mount root under /tmp, as it derives it.
        fn mount_root(&self) -> PathBuf {
            let tag = self.sh("printf '%s' \"$HR_ORACLE_SCRATCH\" | cksum | cut -d' ' -f1");
            PathBuf::from(format!(
                "/tmp/hr-oracle-{}",
                String::from_utf8(tag.stdout).unwrap().trim()
            ))
        }
    }

    impl Drop for Stack {
        fn drop(&mut self) {
            let _ = self.script("stop");
            for process in ["hyperrepo-server", "hr-holder", "snapfs", "hyperrepod"] {
                let pid = self.pid(process);
                if !pid.is_empty() {
                    let _ = Command::new("kill").args(["-9", &pid]).output();
                }
            }
            let _ = std::fs::remove_dir_all(self.mount_root());
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    fn said(output: &Output) -> String {
        format!(
            "exit {:?}; stdout: {}; stderr: {}",
            output.status.code(),
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        )
    }

    /// A product process that dies on its own is a failure of the build
    /// under test. A dead agent is invisible to the comparison (the hook
    /// is silent and git scans), so the provider is the only one who can
    /// see it: every step that looks at the stack fails, nothing is
    /// started again, and the run ends with it.
    #[test]
    fn a_process_that_died_on_its_own_fails_every_step_and_is_not_started_again() {
        for process in ["hyperrepod", "snapfs", "hr-holder", "hyperrepo-server"] {
            let stack = Stack::new(&format!("died-{process}"));
            let started = stack.script("start");
            assert!(started.status.success(), "{}", said(&started));
            stack.calls();
            let dead = stack.crash(process);
            for step in ["audit", "remount", "session-loss", "agent-start", "snapfs-kill"] {
                let output = stack.event(step);
                assert_eq!(output.status.code(), Some(3), "{process}, {step}: {}", said(&output));
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(
                    stderr.contains(&format!("{process} (pid {dead}) died")),
                    "{process}, {step}: {}",
                    said(&output)
                );
                assert_eq!(stack.pid(process), dead, "{process} was started again by {step}");
            }
            // `agent-stop` does not turn the death into a stop it made.
            let stopped = stack.event("agent-stop");
            assert_eq!(stopped.status.code(), Some(3), "{process}: {}", said(&stopped));
            // No event got as far as asking the product anything.
            assert_eq!(stack.calls(), [""; 0], "{process}");
            // The end of the run cleans up and still says so.
            let removed = stack.sh(&stack.spec.remove);
            assert_eq!(removed.status.code(), Some(3), "{process}: {}", said(&removed));
            assert!(
                String::from_utf8_lossy(&removed.stderr)
                    .contains(&format!("{process} (pid {dead}) died")),
                "{process}: {}",
                said(&removed)
            );
            assert!(!stack.mount_root().exists(), "{process}: the mount root stayed");
            for other in ["hyperrepo-server", "hr-holder", "snapfs", "hyperrepod"] {
                assert_eq!(stack.pid(other), "", "{process}: {other} was not stopped");
            }
        }
    }

    /// The same death inside an event, after `start` has looked: while
    /// it starts snapfs again (the agent is the last it would start),
    /// and while it waits for the node to answer. The agent is not
    /// started again and not waited for; the event, the next one and
    /// the end of the run exit 3.
    #[test]
    fn an_agent_that_dies_inside_an_event_fails_it_and_is_not_started_again() {
        let cases = [
            ("while snapfs starts", "snapfs-kill"),
            ("while snapfs starts", "session-loss"),
            ("while the node is asked", "audit"),
            ("while the node is asked", "snapfs-kill"),
        ];
        for (number, (moment, event)) in cases.into_iter().enumerate() {
            let stack = Stack::new(&format!("inside-{number}"));
            if moment == "while snapfs starts" {
                stack.stand_in("snapfs", SNAPFS_TAKES_THE_AGENT);
            } else {
                stack.stand_in("hr-answers", HR);
                stack.stand_in("hr", HR_ASKS_THE_AGENT);
            }
            let started = stack.script("start");
            assert!(started.status.success(), "{moment}, {event}: {}", said(&started));
            let agent = stack.pid("hyperrepod");
            assert!(
                !agent.is_empty() && Path::new("/proc").join(&agent).exists(),
                "{moment}, {event}: no agent"
            );
            if moment == "while the node is asked" {
                std::fs::write(stack.dir.join("bin/agent.dies"), "").unwrap();
            }

            let began = Instant::now();
            let output = stack.event(event);
            assert_eq!(output.status.code(), Some(3), "{moment}, {event}: {}", said(&output));
            let died = format!("hyperrepod (pid {agent}) died and no event stopped it");
            assert!(
                String::from_utf8_lossy(&output.stderr).contains(&died),
                "{moment}, {event}: {}",
                said(&output)
            );
            // The stand-in did kill it, and nothing took its place.
            assert!(!Path::new("/proc").join(&agent).exists(), "{moment}, {event}: it lives");
            assert_eq!(stack.pid("hyperrepod"), agent, "{moment}, {event}: started again");
            // Not the 20 s that `start` waits for an answer.
            assert!(began.elapsed() < Duration::from_secs(15), "{moment}, {event}: waited");

            let next = stack.event("audit");
            assert_eq!(next.status.code(), Some(3), "{moment}, {event}: {}", said(&next));
            let removed = stack.sh(&stack.spec.remove);
            assert_eq!(removed.status.code(), Some(3), "{moment}, {event}: {}", said(&removed));
            assert!(
                String::from_utf8_lossy(&removed.stderr).contains(&died),
                "{moment}, {event}: {}",
                said(&removed)
            );
            assert!(!stack.mount_root().exists(), "{moment}, {event}: the mount root stayed");
            for other in ["hyperrepo-server", "hr-holder", "snapfs", "hyperrepod"] {
                assert_eq!(stack.pid(other), "", "{moment}, {event}: {other} was not stopped");
            }
        }
    }

    /// What an event stopped is started again by the next one, and that
    /// is all `start` starts: the agent after `agent-stop`, snapfs after
    /// `snapfs-kill`, and after a session loss the holder and the snapfs
    /// that ended with its session.
    #[test]
    fn what_an_event_stopped_is_started_again_and_nothing_else() {
        let stack = Stack::new("asked");
        let started = stack.script("start");
        assert!(started.status.success(), "{}", said(&started));
        let pids = |stack: &Stack| {
            ["hyperrepo-server", "hr-holder", "snapfs", "hyperrepod"]
                .map(|process| stack.pid(process))
        };
        let first = pids(&stack);
        assert!(first.iter().all(|pid| !pid.is_empty()));

        let stopped = stack.event("agent-stop");
        assert!(stopped.status.success(), "{}", said(&stopped));
        assert_eq!(stack.pid("hyperrepod"), "");
        for event in ["audit", "remount"] {
            let output = stack.event(event);
            assert!(output.status.success(), "{event}: {}", said(&output));
        }
        let second = pids(&stack);
        assert_eq!(second[..3], first[..3]);
        assert!(!second[3].is_empty() && second[3] != first[3]);

        let killed = stack.event("snapfs-kill");
        assert!(killed.status.success(), "{}", said(&killed));
        let third = pids(&stack);
        assert_eq!((&third[..2], &third[3]), (&second[..2], &second[3]));
        assert!(!third[2].is_empty() && third[2] != second[2]);

        // The session loss: the holder is killed, snapfs ends with the
        // session on its own, and both are started again.
        let lost = stack.event("session-loss");
        assert!(lost.status.success(), "{}", said(&lost));
        let fourth = pids(&stack);
        assert_eq!((&fourth[0], &fourth[3]), (&third[0], &third[3]));
        assert!(fourth[1] != third[1] && fourth[2] != third[2]);
        assert!(fourth.iter().all(|pid| !pid.is_empty()));

        let removed = stack.sh(&stack.spec.remove);
        assert!(removed.status.success(), "{}", said(&removed));
        assert!(!stack.mount_root().exists());
    }

    /// `hr detach` exits 1 when a worktree stayed mounted and with the
    /// error's code for every error. Either way the remount or the
    /// session loss did not happen, and the event fails with what `hr`
    /// said: it is never counted as applied, and the holder is not
    /// killed under a mounted worktree.
    #[test]
    fn a_detach_that_fails_for_any_reason_fails_the_remount_and_the_session_loss() {
        let stack = Stack::new("detach");
        let started = stack.script("start");
        assert!(started.status.success(), "{}", said(&started));
        let holder = stack.pid("hr-holder");
        stack.calls();
        for code in [1, 6, 70] {
            stack.detach_exits(code);
            for event in ["remount", "session-loss"] {
                let output = stack.event(event);
                assert_eq!(output.status.code(), Some(code), "{event}: {}", said(&output));
                assert!(
                    String::from_utf8_lossy(&output.stderr).contains("still mounted"),
                    "{event} does not say why: {}",
                    said(&output)
                );
                // Nothing after the detach ran: no attach, no kill.
                assert_eq!(stack.calls(), ["--json stats", "--json hello", "detach"], "{event}");
                assert_eq!(stack.pid("hr-holder"), holder, "{event} killed the holder");
            }
        }
        assert!(!stack.scratch().join("log/events.log").exists());

        // And when it succeeds, the event is the whole event.
        stack.detach_exits(0);
        let output = stack.event("remount");
        assert!(output.status.success(), "{}", said(&output));
        assert_eq!(stack.calls(), ["--json stats", "--json hello", "detach", "attach"]);
        let output = stack.event("session-loss");
        assert!(output.status.success(), "{}", said(&output));
        assert_ne!(stack.pid("hr-holder"), holder);
        assert_eq!(stack.calls().last().map(String::as_str), Some("attach"));
    }

    /// A start and a stop of a stack that works say nothing on stderr:
    /// what the script prints there leads the oracle's error text when
    /// something else fails. (It printed `[: Illegal number:` whenever
    /// it looked for a ready line before the log file existed.)
    #[test]
    fn a_clean_start_and_stop_say_nothing_and_leave_no_mount_root() {
        for round in 0..10 {
            let stack = Stack::new(&format!("clean-{round}"));
            for step in ["start", "start", "stop"] {
                let output = stack.script(step);
                assert!(output.status.success(), "round {round}, {step}: {}", said(&output));
                assert_eq!(String::from_utf8_lossy(&output.stderr), "", "round {round}, {step}");
            }
            assert!(!stack.mount_root().exists(), "round {round}");
        }
    }
}
