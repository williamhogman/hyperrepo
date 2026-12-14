//! The fsmonitor hook command, as stock git and the shell read it.
//!
//! `Config::hook_command` is written into every `config.worktree` as
//! `[core]\n\tfsmonitor = <command>\n` (hr-worktree, `gitdir.rs`), and
//! git runs the value through `sh`. If git or the shell read another
//! command than hr-api rendered, the hook fails or another program runs,
//! and `git status` no longer equals stock git. `Config::load` therefore
//! refuses the paths that either would misread. This test holds that
//! rule to the git and sh binaries: needs `git` and `sh`, no root.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::path::{Path, PathBuf};
use std::process::Command;

use hr_api::{Config, ConfigError};
use hr_common::WorktreeId;

fn scratch(name: &str) -> PathBuf {
    let dir = std::env::temp_dir().join(format!("hr-api-hook-{}-{name}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).unwrap();
    dir
}

fn id() -> WorktreeId {
    "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap()
}

/// What stock git reads as `core.fsmonitor` from a `config.worktree`
/// that holds `hook` the way hr-worktree writes it. `None` when git
/// refuses the file.
fn git_reads(dir: &Path, hook: &str) -> Option<String> {
    let file = dir.join("config.worktree");
    std::fs::write(&file, format!("[core]\n\tfsmonitor = {hook}\n")).unwrap();
    let output = Command::new("git")
        .args(["config", "--file"])
        .arg(&file)
        .args(["--get", "core.fsmonitor"])
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .output()
        .expect("this test needs git");
    let text = String::from_utf8_lossy(&output.stdout);
    output.status.success().then(|| text.strip_suffix('\n').unwrap_or(&text).to_owned())
}

/// The words the shell makes of `hook`, as git's `sh -c` would. `None`
/// when the shell refuses the text.
fn sh_words(hook: &str) -> Option<Vec<String>> {
    let output = Command::new("sh")
        .args(["-c", &format!("printf '%s\\n' {hook}")])
        .output()
        .expect("this test needs sh");
    let text = String::from_utf8_lossy(&output.stdout);
    output.status.success().then(|| text.lines().map(str::to_owned).collect())
}

/// Whether git and the shell both read `hook` as the words it was
/// rendered from.
fn read_as_written(dir: &Path, hook: &str, words: &[String]) -> bool {
    git_reads(dir, hook).as_deref() == Some(hook) && sh_words(hook).as_deref() == Some(words)
}

/// The words of the hook command for a configuration: the program, the
/// worktree, and the socket when the run directory is not the default.
fn words(config: &Config) -> Vec<String> {
    let mut words = vec![
        config.node.bin_dir.join("hr-fsmonitor").to_str().unwrap().to_owned(),
        "--wt".to_owned(),
        id().to_string(),
    ];
    if config.node.run_dir != Config::default().node.run_dir {
        words.push("--sock".to_owned());
        words.push(config.run_layout().agent_socket().to_str().unwrap().to_owned());
    }
    words
}

/// Load a configuration whose two hook paths hold `c`, written as a TOML
/// escape so that every character can be named.
fn load_with(dir: &Path, c: char) -> Result<Config, ConfigError> {
    let escaped = format!("\\u{:04x}", u32::from(c));
    let path = dir.join("config.toml");
    let text =
        format!("[node]\nbin_dir = \"/opt/a{escaped}b/bin\"\nrun_dir = \"/run/a{escaped}b\"\n");
    std::fs::write(&path, text).unwrap();
    Config::load(Some(&path), &|_| None)
}

#[test]
fn a_configuration_that_loads_renders_a_command_git_and_the_shell_read_back() {
    let dir = scratch("loads");
    let mut accepted = String::new();
    // Every ASCII character but NUL and the separator.
    for c in (1u8..=127).map(char::from).filter(|c| *c != '/') {
        match load_with(&dir, c) {
            Ok(config) => {
                let hook = config.hook_command(id());
                assert_eq!(hook, words(&config).join(" "));
                assert!(
                    read_as_written(&dir, &hook, &words(&config)),
                    "{c:?} loads, and {hook:?} is read as {:?} by git and as {:?} by sh",
                    git_reads(&dir, &hook),
                    sh_words(&hook)
                );
                accepted.push(c);
            }
            Err(ConfigError::Value { key, .. }) => assert_eq!(key, "node.bin_dir", "{c:?}"),
            Err(other) => panic!("{c:?}: {other}"),
        }
    }
    // The rule is not empty: these load, and nothing else of ASCII does.
    assert_eq!(accepted, "+,-.0123456789:@ABCDEFGHIJKLMNOPQRSTUVWXYZ_abcdefghijklmnopqrstuvwxyz");
    // The default configuration and a rig-like one, as files.
    for text in
        ["", "[node]\nrun_dir = \"/tmp/hyperrepo/run\"\nbin_dir = \"/var/lib/hyperrepo/bin\"\n"]
    {
        let path = dir.join("config.toml");
        std::fs::write(&path, text).unwrap();
        let config = Config::load(Some(&path), &|_| None).unwrap();
        assert!(read_as_written(&dir, &config.hook_command(id()), &words(&config)), "{text}");
    }
    std::fs::remove_dir_all(&dir).unwrap();
}

#[test]
fn the_paths_the_load_refuses_include_the_ones_git_or_the_shell_misread() {
    // The check of the checker: for these characters the comparison above
    // does see a difference when the command is rendered from a
    // configuration built in code, which nothing checks.
    let dir = scratch("refused");
    let misread = ['#', ';', '"', '\\', ' ', '\t', '\n', '$', '\'', '&', '|', '(', '<', '>', '`'];
    for c in misread {
        for run in [false, true] {
            let mut config = Config::default();
            if run {
                config.node.run_dir = format!("/run/a{c}b").into();
            } else {
                config.node.bin_dir = format!("/opt/a{c}b/bin").into();
            }
            let hook = config.hook_command(id());
            assert!(
                !read_as_written(&dir, &hook, &words(&config)),
                "{c:?} (run_dir: {run}) is read back as written; the test cannot see a misread"
            );
        }
        assert!(load_with(&dir, c).is_err(), "{c:?} loads");
    }
    // A relative program path loads no more: git would run it from the
    // top of the worktree, where the repository may hold a file of
    // that name.
    let path = dir.join("config.toml");
    std::fs::write(&path, "[node]\nbin_dir = \"tools\"\n").unwrap();
    let error = Config::load(Some(&path), &|_| None).unwrap_err();
    assert!(matches!(error, ConfigError::Value { key: "node.bin_dir", .. }), "{error}");
    std::fs::remove_dir_all(&dir).unwrap();
}
