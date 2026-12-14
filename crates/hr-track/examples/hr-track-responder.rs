//! A stand-in for the agent's hook path, as a process: it answers
//! `hr-fsmonitor` for one worktree from `hr_track::rules` over a real
//! overlay upper, until it is killed. Test support only: the
//! differential oracle's provider for hr-track
//! (`scripts/oracle-provider.toml`) starts one per subject worktree.
//!
//! ```text
//! hr-track-responder --socket <path> --wt <id> --upper <dir> --lower <dir>
//!     --state <dir> --mount <dir> --git-dir <dir> [--probe-every-query]
//! ```
//!
//! `git check-ignore` runs with this process's environment.

// A failure here is a failure of the test that started it.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

#[cfg(target_os = "linux")]
#[path = "../tests/support/mod.rs"]
mod support;

#[cfg(target_os = "linux")]
fn main() {
    use std::path::PathBuf;

    use hr_track::rules::RuleOptions;
    use hr_track::upper::linux::XattrNamespace;

    let mut args = std::env::args().skip(1);
    let mut value = std::collections::BTreeMap::new();
    let mut probe_every_query = false;
    while let Some(key) = args.next() {
        if key == "--probe-every-query" {
            probe_every_query = true;
        } else {
            value.insert(key, args.next().expect("an option without a value"));
        }
    }
    let path =
        |key: &str| PathBuf::from(value.get(key).unwrap_or_else(|| panic!("{key} is missing")));
    let responder = support::Responder::start(support::ResponderConfig {
        socket: path("--socket"),
        worktree: value.get("--wt").expect("--wt is missing").parse().expect("a worktree id"),
        upper: path("--upper"),
        lower: path("--lower"),
        state: path("--state"),
        mount: path("--mount"),
        git_dir: path("--git-dir"),
        namespace: XattrNamespace::Trusted,
        unvouched: vec!["node_modules".to_owned(), "target".to_owned()],
        options: RuleOptions { probe_every_query },
        git: (
            "git".into(),
            std::env::vars_os()
                .filter_map(|(key, value)| Some((key.into_string().ok()?, value)))
                .collect(),
        ),
    });
    // Serve until killed; the answers so far go to stdout on SIGTERM's
    // way out only through the log file the provider keeps, so print as
    // they come.
    let mut printed = 0;
    loop {
        std::thread::sleep(std::time::Duration::from_millis(200));
        let log = responder.log();
        for line in &log[printed..] {
            println!(
                "{:?} {:?} walked={} error={:?} epoch_ended={:?}",
                line.said, line.not_honoured, line.walked, line.error, line.epoch_ended
            );
        }
        printed = log.len();
    }
}

#[cfg(not(target_os = "linux"))]
fn main() {
    eprintln!("hr-track-responder reads overlay uppers: Linux only");
    std::process::exit(2);
}
