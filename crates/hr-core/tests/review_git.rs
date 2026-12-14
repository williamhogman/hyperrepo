//! Independent review harness (correctness and durability lens).
//!
//! Compares hr-core with the stock tool it must agree with: `git mktree`
//! for tree order and `git ls-files` for index order, on names over a
//! hostile alphabet. Shares no helper with the builder's tests. It holds
//! one test. The review's comparison with `git lfs smudge` and the tests
//! that showed its findings are no longer here: the comparison lives in
//! `tests/lfs.rs`, and the findings were repaired.

// A review harness: demonstrations, not product code. Test helpers outside
// `#[test]` functions may unwrap and panic, and style lints are off.
#![allow(
    clippy::unwrap_used,
    clippy::expect_used,
    clippy::panic,
    clippy::cast_possible_truncation,
    clippy::semicolon_if_nothing_returned,
    clippy::collapsible_if,
    clippy::useless_vec,
    clippy::needless_pass_by_value,
    clippy::type_complexity,
    clippy::too_many_lines
)]

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use hr_core::{Mode, tree_order_cmp};

struct Tmp(PathBuf);

impl Tmp {
    fn new(label: &str) -> Tmp {
        let path =
            std::env::temp_dir().join(format!("hr-core-review-{}-{label}", std::process::id()));
        let _ = std::fs::remove_dir_all(&path);
        std::fs::create_dir_all(&path).unwrap();
        Tmp(path.canonicalize().unwrap())
    }
}

impl Drop for Tmp {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn git(dir: &Path, args: &[&str], stdin: &[u8]) -> Result<Vec<u8>, String> {
    let mut child = Command::new("git")
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", dir)
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("LC_ALL", "C")
        .args(["-c", "core.protectHFS=false", "-c", "core.protectNTFS=false"])
        .args(args)
        .current_dir(dir)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    let mut pipe = child.stdin.take().unwrap();
    let input = stdin.to_vec();
    let feeder = std::thread::spawn(move || {
        let _ = pipe.write_all(&input);
    });
    let output = child.wait_with_output().unwrap();
    feeder.join().unwrap();
    if output.status.success() {
        Ok(output.stdout)
    } else {
        Err(String::from_utf8_lossy(&output.stderr).into_owned())
    }
}

struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
    fn below(&mut self, n: usize) -> usize {
        usize::try_from(self.next() % (n as u64)).unwrap()
    }
}

/// Random names over bytes that sit on both sides of '/', as files,
/// directories, symlinks and gitlinks: sorting them with `tree_order_cmp`
/// gives the order `git mktree` stores, and flattening one level gives the
/// order `git ls-files` prints.
#[test]
fn orders_agree_with_git_on_a_hostile_alphabet() {
    let tmp = Tmp::new("order");
    git(&tmp.0, &["init", "--quiet", "--bare", "."], b"").unwrap();
    let blob =
        String::from_utf8(git(&tmp.0, &["hash-object", "-w", "--stdin"], b"x").unwrap()).unwrap();
    let blob = blob.trim();
    let inner = String::from_utf8(
        git(&tmp.0, &["mktree", "-z"], format!("100644 blob {blob}\tf\0").as_bytes()).unwrap(),
    )
    .unwrap();
    let inner = inner.trim();
    let commit = "0123456789abcdef0123456789abcdef01234567";
    let alphabet: &[u8] = b"a-.0+,! \x01\x7f\x80\xff";
    let mut rng = Rng(0xc0de_0001);
    for round in 0..40 {
        let mut entries: Vec<(Vec<u8>, Mode)> = Vec::new();
        for _ in 0..150 {
            let len = 1 + rng.below(4);
            let name: Vec<u8> = (0..len).map(|_| alphabet[rng.below(alphabet.len())]).collect();
            if name == b"." || name == b".." || entries.iter().any(|(n, _)| *n == name) {
                continue;
            }
            let mode = [
                Mode::Regular,
                Mode::Tree,
                Mode::Tree,
                Mode::Executable,
                Mode::Symlink,
                Mode::Gitlink,
            ][rng.below(6)];
            entries.push((name, mode));
        }
        let mut input = Vec::new();
        for (name, mode) in &entries {
            let (kind, oid) = match mode {
                Mode::Tree => ("tree", inner),
                Mode::Gitlink => ("commit", commit),
                _ => ("blob", blob),
            };
            input.extend_from_slice(format!("{:o} {kind} {oid}\t", mode.as_u32()).as_bytes());
            input.extend_from_slice(name);
            input.push(0);
        }
        let tree = String::from_utf8(git(&tmp.0, &["mktree", "-z", "--missing"], &input).unwrap())
            .unwrap();
        let tree = tree.trim();

        let listed = git(&tmp.0, &["ls-tree", "-z", "--name-only", tree], b"").unwrap();
        let from_git: Vec<&[u8]> = listed.split(|&b| b == 0).filter(|n| !n.is_empty()).collect();
        entries.sort_by(|a, b| tree_order_cmp(&a.0, a.1, &b.0, b.1));
        let ours: Vec<&[u8]> = entries.iter().map(|(n, _)| &n[..]).collect();
        assert!(ours == from_git, "round {round}: tree order differs from git mktree");

        // Index order: read the tree into an index and list it.
        let index = tmp.0.join("index");
        let _ = std::fs::remove_file(&index);
        let mut command_env = Command::new("git");
        command_env
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &tmp.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_INDEX_FILE", &index)
            .current_dir(&tmp.0);
        let read = command_env
            .args([
                "-c",
                "core.protectHFS=false",
                "-c",
                "core.protectNTFS=false",
                "read-tree",
                tree,
            ])
            .output()
            .unwrap();
        assert!(read.status.success(), "{}", String::from_utf8_lossy(&read.stderr));
        let listed = Command::new("git")
            .env_clear()
            .env("PATH", std::env::var_os("PATH").unwrap_or_default())
            .env("HOME", &tmp.0)
            .env("GIT_CONFIG_GLOBAL", "/dev/null")
            .env("GIT_CONFIG_NOSYSTEM", "1")
            .env("GIT_INDEX_FILE", &index)
            .current_dir(&tmp.0)
            .args(["ls-files", "-z"])
            .output()
            .unwrap();
        let from_git: Vec<&[u8]> =
            listed.stdout.split(|&b| b == 0).filter(|n| !n.is_empty()).collect();
        // The depth-first walk in tree order: a directory contributes `name/f`.
        let walk: Vec<Vec<u8>> = entries
            .iter()
            .map(|(name, mode)| {
                let mut path = name.clone();
                if *mode == Mode::Tree {
                    path.extend_from_slice(b"/f");
                }
                path
            })
            .collect();
        assert!(
            walk.iter().map(|p| &p[..]).eq(from_git.iter().copied()),
            "round {round}: walk order is not ls-files order"
        );
        assert!(walk.windows(2).all(|w| w[0] < w[1]));
    }
}
