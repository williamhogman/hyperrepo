//! The command line of `hr-holder`, on any OS, and its refusals where it
//! may not mount.

#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::Path;
use std::process::{Command, Output};

fn holder(args: &[&str]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_hr-holder")).args(args).output().unwrap()
}

fn valid(run_dir: &Path) -> Vec<String> {
    let line = "--threads 2 --max-background 256 --congestion-threshold 192 --park-timeout-ms 1000 \
                --node-table-reserve 1048576";
    let mut args = vec!["--run-dir".to_owned(), run_dir.to_str().unwrap().to_owned()];
    args.extend(line.split(' ').map(str::to_owned));
    args
}

#[test]
fn a_wrong_command_line_prints_the_usage_and_exits_2() {
    for args in [&[][..], &["--run-dir", "/run/hyperrepo"], &["--help", "1"]] {
        let output = holder(args);
        let said = String::from_utf8_lossy(&output.stderr);
        assert_eq!(output.status.code(), Some(2), "{said}");
        assert!(
            said.starts_with("hr-holder: ") && said.contains("usage: hr-holder --run-dir"),
            "{said}"
        );
        assert!(output.stdout.is_empty());
    }
}

#[test]
fn a_holder_that_cannot_keep_a_session_says_why_and_leaves_nothing() {
    let scratch =
        Path::new(env!("CARGO_TARGET_TMPDIR")).join(format!("cli-{}", std::process::id()));
    let run_dir = scratch.join("run");
    let args = valid(&run_dir);
    let args: Vec<&str> = args.iter().map(String::as_str).collect();
    let root = Command::new("id").arg("-u").output().unwrap().stdout == b"0\n";
    if cfg!(target_os = "linux") && root {
        println!("SKIPPED: root can mount; tests/holder.rs runs the holder as root");
        return;
    }
    let output = holder(&args);
    let said = String::from_utf8_lossy(&output.stderr);
    if cfg!(target_os = "linux") {
        // Not root: the mount is refused, which is a failed system call.
        assert_eq!(output.status.code(), Some(6), "{said}");
        assert!(said.contains("mount snapfs"), "{said}");
        assert!(!run_dir.join("holder.sock").exists());
    } else {
        assert_eq!(output.status.code(), Some(7), "{said}");
        assert!(said.contains("Linux"), "{said}");
        assert!(!run_dir.exists());
    }
    let _ = std::fs::remove_dir_all(&scratch);
}
