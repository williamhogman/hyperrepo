//! Stock git over real overlays, answered by the library through
//! `hr-fsmonitor`, against a plain twin (R-TEST-ORACLE-GATES-EVERYTHING,
//! R-TEST-ON-THE-REAL-PLATFORM; INV-STATUS-EQUIV, INV-UNTRACKED-CACHE).
//!
//! Linux with root, on the VM. Each test builds a pair of trees from one
//! small repository: a plain clone (the twin, with no monitor and no
//! untracked cache) and a worktree whose files are an overlay over a
//! plain directory copy, with the pinned configuration of the
//! architecture (section 7.7), the hook `hr-fsmonitor --wt <id> --sock
//! <socket>` and a responder thread that answers it from
//! `hr_track::rules` over the real upper (`tests/support`). The same
//! shell commands run in both trees, and after a step five git commands
//! must print the same bytes in both: status in the configured mode,
//! status with `--untracked-files=all`, `diff --raw`, `diff --cached
//! --raw` and `ls-files -s`.
//!
//! - the 18 directed sequences of the git refutation, in the default
//!   mode, with `status.showUntrackedFiles=all` configured, and with
//!   rule 2 on every query;
//! - random sequences, one step in three not followed by a comparison;
//! - the same random steps over the read-only monorepo checkout
//!   `/var/lib/hyperrepo/plain` as the lower;
//! - a scripted agent session, for the share of `/` answers
//!   (B-SLASH-SHARE);
//! - stock git's stale directory after `/` (see `tests/model/git.rs`);
//! - stock git's stale listing of a directory that changed again in the
//!   second it was read, after `/` (the checker's finding of 2026-11-22;
//!   `dev/rig/experiments/slash-stale.sh` shows it with stock git alone).
//!
//! The hook binary is `hr-fsmonitor` beside this test's target
//! directory (`cargo build -p hr-fsmonitor`, which
//! `scripts/vm-test.sh` runs first), or `HR_FSMONITOR_BIN`.

// Test helpers outside `#[test]` functions may unwrap too: any failure
// here is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use hr_testkit::privilege::{Privileges, skip_unless};

#[cfg(target_os = "linux")]
mod support;

/// Run `body` when the machine allows it; print `SKIPPED` otherwise.
fn on_the_vm(allowed: bool, needs: &str, body: impl FnOnce()) {
    match skip_unless(allowed, needs) {
        Some(reason) => println!("{reason}"),
        None => body(),
    }
}

/// A test that needs Linux and root: runs `$body` there, prints
/// `SKIPPED` elsewhere.
macro_rules! root_test {
    ($name:ident, $body:path) => {
        #[test]
        fn $name() {
            let found = Privileges::detect();
            on_the_vm(found.linux && found.root, "Linux and root", || {
                #[cfg(target_os = "linux")]
                $body();
            });
        }
    };
}

root_test!(the_first_status_of_a_new_worktree_gets_an_empty_answer, linux::first_status);
root_test!(directed_sequences_in_the_default_mode, linux::directed_default);
root_test!(directed_sequences_with_all_untracked_files_configured, linux::directed_all);
root_test!(directed_sequences_with_rule_2_on_every_query, linux::directed_probe_every_query);
root_test!(random_steps_match_the_plain_twin, linux::random_small);
root_test!(random_steps_over_the_monorepo_checkout_match_the_plain_twin, linux::random_big);
root_test!(a_scripted_agent_session_rarely_gets_everything, linux::scripted_session);
root_test!(stock_git_lists_an_emptied_directory_after_everything, linux::stock_phantom);
root_test!(
    stock_git_trusts_a_directory_changed_again_in_the_second_it_was_read,
    linux::stock_stale_second
);
root_test!(
    git_mv_of_a_snapshot_directory_fails_whole_without_redirects,
    linux::git_mv_of_a_base_directory
);

#[cfg(target_os = "linux")]
mod linux {
    use std::collections::BTreeSet;
    use std::fs;
    use std::os::unix::ffi::OsStrExt;
    use std::path::{Path, PathBuf};
    use std::sync::Arc;
    use std::time::{Duration, Instant};

    use hr_common::{Token, WorktreeId};
    use hr_testkit::GitEnv;
    use hr_track::rules::RuleOptions;

    use super::support::{
        Cleanup, Responder, ResponderConfig, Said, ctime_ns, mount_overlay, rootless, tier_options,
        tier_xattrs, unique,
    };

    /// How a pair is configured.
    #[derive(Debug, Clone, Copy)]
    struct Setup {
        /// `status.showUntrackedFiles=all` in both trees.
        all: bool,
        /// The S2 fallback switch.
        probe_every_query: bool,
    }

    const DEFAULT: Setup = Setup { all: false, probe_every_query: false };

    /// Where the repository of a pair comes from.
    enum Source {
        /// The toy repository of the directed sequences, made here.
        Toy,
        /// The monorepo: objects from the bare clone, files from the
        /// plain checkout, both read-only.
        Monorepo,
    }

    const MONO_GIT: &str = "/var/lib/hyperrepo/mono.git";
    const MONO_PLAIN: &str = "/var/lib/hyperrepo/plain";
    const MONO_HEAD: &str = "deadbeef00000000000000000000000000000001";

    /// A hyperrepo-shaped worktree and its plain twin.
    struct Pair {
        env: GitEnv,
        /// The mounted worktree.
        subject: PathBuf,
        /// The plain twin.
        twin: PathBuf,
        upper: PathBuf,
        git_dir: PathBuf,
        responder: Arc<Responder>,
        id: WorktreeId,
        step: u64,
        /// Statuses that showed stock git's stale directory.
        stock_phantoms: u64,
        /// Comparisons made.
        compared: u64,
        setup: Setup,
        cleanup: Cleanup,
    }

    fn hook_binary() -> PathBuf {
        if let Some(path) = std::env::var_os("HR_FSMONITOR_BIN") {
            return PathBuf::from(path);
        }
        // target/<profile>/deps/<test binary>: the hook is two up.
        let exe = std::env::current_exe().unwrap();
        let profile = exe.ancestors().find(|dir| dir.join("hr-fsmonitor").is_file());
        profile
            .unwrap_or_else(|| panic!("no hr-fsmonitor near {}: build it first", exe.display()))
            .join("hr-fsmonitor")
    }

    impl Pair {
        fn new(label: &str, source: &Source, setup: Setup) -> Pair {
            let name = unique(label);
            let data = PathBuf::from("/var/lib/hyperrepo/p5-track").join(&name);
            let mount_root = PathBuf::from(format!("/tmp/hr-p5-track-{name}"));
            let mut cleanup = Cleanup::new();
            cleanup.tree(&data);
            cleanup.tree(&mount_root);
            let subject = mount_root.join("wt");
            let (upper, work, state) = (data.join("upper"), data.join("work"), data.join("state"));
            for dir in [&upper, &work, &state, &subject, &data.join("env")] {
                fs::create_dir_all(dir).unwrap();
            }
            let env = GitEnv::prepare(&data.join("env"), &data).unwrap();
            let git = |cwd: &Path, args: &[&str]| {
                let out = env.git(cwd, 0, args, &[]).unwrap();
                assert!(out.ok(), "git {args:?}: {}", String::from_utf8_lossy(&out.stderr));
                out.stdout_text()
            };

            let twin = data.join("twin");
            let seed = data.join("seed");
            let lower = match source {
                Source::Toy => {
                    let origin = data.join("origin");
                    toy_repository(&env, &origin);
                    git(&data, &["clone", "-q", origin.to_str().unwrap(), "twin"]);
                    git(&data, &["clone", "-q", origin.to_str().unwrap(), "seed"]);
                    seed.clone()
                }
                Source::Monorepo => {
                    for tree in ["twin", "seed"] {
                        git(&data, &["clone", "-q", "--shared", "--no-checkout", MONO_GIT, tree]);
                    }
                    git(&twin, &["checkout", "-q", "--detach", MONO_HEAD]);
                    git(&seed, &["update-ref", "--no-deref", "HEAD", MONO_HEAD]);
                    git(&seed, &["read-tree", MONO_HEAD]);
                    PathBuf::from(MONO_PLAIN)
                }
            };
            let git_dir = data.join("repo.git");
            fs::rename(seed.join(".git"), &git_dir).unwrap();

            // The upper as creation writes it: the gitfile and the
            // top-level directories.
            fs::write(upper.join(".git"), format!("gitdir: {}\n", git_dir.display())).unwrap();
            for entry in fs::read_dir(&lower).unwrap().flatten() {
                if entry.file_type().unwrap().is_dir() {
                    fs::create_dir(upper.join(entry.file_name())).unwrap();
                }
            }
            mount_overlay(&lower, &upper, &work, &subject, tier_options());
            cleanup.mount(&subject);
            // One look at every directory creation made, so that the
            // kernel's attribute writes are behind the creation stamp
            // (`vm_overlay`, the first lookup of a made directory).
            for entry in fs::read_dir(&subject).unwrap().flatten() {
                let _ = entry.metadata();
            }

            // The pinned configuration (architecture, section 7.7).
            let id = WorktreeId::from_bytes(*b"hr-track-vm-test");
            let socket = data.join("hook.sock");
            let hook = format!(
                "{} --wt {} --sock {}",
                hook_binary().display(),
                String::from_utf8_lossy(&id.to_text()),
                socket.display()
            );
            let mut pinned = vec![
                ("core.untrackedCache", "true"),
                ("core.fsmonitorHookVersion", "2"),
                ("index.version", "4"),
                ("index.skipHash", "true"),
                ("core.splitIndex", "false"),
                ("core.fsmonitor", hook.as_str()),
            ];
            if setup.all {
                git(&twin, &["config", "status.showUntrackedFiles", "all"]);
                pinned.push(("status.showUntrackedFiles", "all"));
            }
            for (key, value) in pinned {
                git(&subject, &["config", key, value]);
            }

            let responder = Responder::start(ResponderConfig {
                socket,
                worktree: id,
                upper: upper.clone(),
                lower,
                state: state.clone(),
                mount: subject.clone(),
                git_dir: git_dir.clone(),
                namespace: tier_xattrs(),
                unvouched: vec!["node_modules".to_owned(), "target".to_owned()],
                options: RuleOptions { probe_every_query: setup.probe_every_query },
                git: (env.git_program().to_owned(), env.vars(0)),
            });
            let mut pair = Pair {
                env,
                subject,
                twin,
                upper,
                git_dir,
                responder,
                id,
                step: 0,
                stock_phantoms: 0,
                compared: 0,
                setup,
                cleanup,
            };
            pair.deliver_the_index();
            pair
        }

        /// What template delivery does, with stock git doing the bake:
        /// one status fills the index (every entry valid, the untracked
        /// cache complete), then the token is overwritten in place with
        /// the creation token and the creation stamp is taken.
        fn deliver_the_index(&mut self) {
            for tree in [&self.subject, &self.twin] {
                let out = self.env.git(tree, 0, &["status", "--porcelain"], &[]).unwrap();
                assert!(out.ok() && out.stdout.is_empty(), "the pair does not start clean");
            }
            let index = self.git_dir.join("index");
            let mut bytes = fs::read(&index).unwrap();
            let at = bytes
                .windows(4)
                .rposition(|window| window == Token::PREFIX)
                .expect("the index has an hr1 token after the first status");
            let token = Token::parse(&bytes[at..at + Token::LEN]).unwrap();
            assert!(token.stamp.is_repair(), "the first answer was not /");
            bytes[at..at + Token::LEN].copy_from_slice(&Token::creation(self.id).encode());
            fs::write(&index, bytes).unwrap();
            // The creation stamp leads everything creation wrote by more
            // than the slack.
            let newest = ctime_ns(&self.upper);
            loop {
                std::thread::sleep(Duration::from_millis(2));
                let stamp = self.responder.mark_created();
                if stamp.ctime_ns() > newest + hr_track::judge::STAMP_SLACK_NS {
                    break;
                }
            }
            self.responder.clear_log();
        }

        /// Run a shell command in both trees. Returns the exit codes.
        fn sh(&mut self, script: &str) -> (i32, i32) {
            self.step += 1;
            let mut codes = [0; 2];
            for (at, tree) in [&self.subject, &self.twin].into_iter().enumerate() {
                let out = self
                    .env
                    .command("sh", self.step)
                    .args(["-c", script])
                    .current_dir(tree)
                    .output()
                    .unwrap();
                codes[at] = out.status.code().unwrap_or(-1);
            }
            assert_eq!(
                codes[0],
                codes[1],
                "step {} `{script}` ended differently in the worktree and in the twin\n{}",
                self.step,
                self.context()
            );
            (codes[0], codes[1])
        }

        fn context(&self) -> String {
            let log = self.responder.log();
            let tail: Vec<String> = log
                .iter()
                .rev()
                .take(8)
                .rev()
                .map(|line| {
                    format!(
                        "{:?} for token {:?} ({:?}, walked {}, {} verdict rounds, error {:?}, \
                         epoch ended {:?})",
                        line.said,
                        String::from_utf8_lossy(&line.token),
                        line.not_honoured,
                        line.walked,
                        line.verdict_rounds,
                        line.error,
                        line.epoch_ended
                    )
                })
                .collect();
            format!("setup: {:?}\nlast answers: {tail:#?}", self.setup)
        }

        /// The five observations, in the worktree and in the twin.
        fn compare(&mut self, what: &str) {
            const FORMS: [&[&str]; 5] = [
                &["status", "--porcelain", "-z"],
                &["status", "--porcelain", "-z", "--untracked-files=all"],
                &["diff", "--raw", "--no-renames"],
                &["diff", "--cached", "--raw", "--no-renames"],
                &["ls-files", "-s"],
            ];
            self.compared += 1;
            for form in FORMS {
                let asked_before = self.responder.log().len();
                let ours = self.env.git(&self.subject, self.step, form, &[]).unwrap();
                let theirs = self.env.git(&self.twin, self.step, form, &[]).unwrap();
                if (ours.code, &ours.stdout) == (theirs.code, &theirs.stdout) {
                    assert!(
                        ours.stderr.is_empty(),
                        "git {form:?} wrote to stderr in the worktree: {}",
                        String::from_utf8_lossy(&ours.stderr)
                    );
                    continue;
                }
                if form.len() == 3
                    && self.is_stock_phantom(&ours.stdout, &theirs.stdout, asked_before)
                {
                    self.stock_phantoms += 1;
                    continue;
                }
                let lines = |bytes: &[u8]| {
                    bytes
                        .split(|byte| *byte == 0 || *byte == b'\n')
                        .filter(|line| !line.is_empty())
                        .map(|line| String::from_utf8_lossy(line).into_owned())
                        .collect::<Vec<_>>()
                };
                panic!(
                    "after step {} ({what}): git {form:?} differs\n  worktree ({}): {:#?}\n  twin ({}): \
                     {:#?}\n{}",
                    self.step,
                    ours.code,
                    lines(&ours.stdout),
                    theirs.code,
                    lines(&theirs.stdout),
                    self.context()
                );
            }
        }

        /// Whether a status differs from the twin's only by untracked
        /// directories that hold nothing, printed by a git that was not
        /// using the monitor's word: the defect of stock git that
        /// `stock_git_lists_an_emptied_directory_after_everything` pins.
        fn is_stock_phantom(&self, ours: &[u8], theirs: &[u8], asked_before: usize) -> bool {
            let set = |bytes: &[u8]| -> BTreeSet<Vec<u8>> {
                bytes.split(|b| *b == 0).filter(|l| !l.is_empty()).map(<[u8]>::to_vec).collect()
            };
            let (ours, theirs) = (set(ours), set(theirs));
            let log = self.responder.log();
            let without_the_monitor = log[asked_before..]
                .iter()
                .any(|line| matches!(line.said, Said::Everything | Said::Failed));
            let extra: Vec<&Vec<u8>> = ours.difference(&theirs).collect();
            without_the_monitor
                && !self.setup.all
                && theirs.is_subset(&ours)
                && !extra.is_empty()
                && extra.iter().all(|line| {
                    line.strip_prefix(b"?? ").and_then(|path| path.strip_suffix(b"/")).is_some_and(
                        |dir| {
                            let dir = self.twin.join(std::ffi::OsStr::from_bytes(dir));
                            dir.is_dir() && holds_no_file(&dir)
                        },
                    )
                })
        }

        /// A step of a directed sequence. A line that starts with `!`
        /// is not followed by a comparison; `@fail`, `@work` and
        /// `@restart` act on the responder.
        fn directed(&mut self, line: &str) {
            match line {
                "@fail" => self.responder.fail(true),
                "@work" => self.responder.fail(false),
                "@restart" => self.responder.restart(),
                _ => match line.strip_prefix('!') {
                    Some(script) => {
                        self.sh(script);
                    }
                    None => {
                        self.sh(line);
                        self.compare(line);
                    }
                },
            }
        }

        fn stop(mut self) -> (u64, u64) {
            self.responder.stop();
            self.cleanup.unmount(&self.subject.clone());
            (self.compared, self.stock_phantoms)
        }
    }

    fn holds_no_file(dir: &Path) -> bool {
        fs::read_dir(dir)
            .unwrap()
            .flatten()
            .all(|entry| entry.file_type().unwrap().is_dir() && holds_no_file(&entry.path()))
    }

    /// The repository of the directed sequences: the shape of the
    /// refuter's, with a second commit on a branch.
    fn toy_repository(env: &GitEnv, dir: &Path) {
        fs::create_dir_all(dir).unwrap();
        let run = |script: &str| {
            let out = env.command("sh", 0).args(["-ec", script]).current_dir(dir).output().unwrap();
            assert!(out.status.success(), "{script}: {}", String::from_utf8_lossy(&out.stderr));
        };
        run("git init -q . && mkdir -p a/b/sub a/c d e/f/g \
             && printf 'node_modules/\\ntarget/\\n*.ignored\\n' > .gitignore \
             && echo 5 > top.txt && echo t > a/b/t && echo s > a/b/sub/s && echo x > a/c/x \
             && echo dx > d/x && echo t1 > e/f/g/t1 && ln -s x a/c/link \
             && printf '#!/bin/sh\\n' > d/run.sh && chmod +x d/run.sh \
             && git add . && git commit -q -m one");
        run("git checkout -q -b other && echo t-two > a/b/t && echo new > a/c/added \
             && git rm -q a/c/x && echo t1-two > e/f/g/t1 && mkdir -p g/h && echo deep > g/h/i \
             && git add . && git commit -q -m two && git checkout -q main");
    }

    pub(super) fn first_status() {
        let mut pair = Pair::new("first", &Source::Toy, DEFAULT);
        pair.compare("creation");
        let log = pair.responder.log();
        // Five commands asked; none got `/`, none named a path, and the
        // seen set was not written.
        assert_eq!(log.len(), 5, "{}", pair.context());
        assert!(log.iter().all(|line| line.said == Said::Nothing), "{}", pair.context());
        assert!(log[0].token.ends_with(b":0000000000000000:0000000000000000"));
        assert!(pair.responder.seen_paths().is_empty());
        // An edit two levels down: paths, not `/`.
        pair.directed("echo edit >> e/f/g/t1");
        let log = pair.responder.log();
        assert!(
            log[5..].iter().all(|line| matches!(line.said, Said::Paths(_))),
            "{}",
            pair.context()
        );
        assert_eq!(pair.responder.seen_paths(), [b"e/f/g/t1".to_vec()]);
        pair.stop();
    }

    /// The 18 directed sequences of the git refutation.
    const DIRECTED: &[(&str, &[&str])] = &[
        (
            "d01 the last upper entry of a directory is deleted",
            &[
                "echo x > a/b/u.txt",
                "rm a/b/u.txt",
                "git status --porcelain",
                "!mkdir newdir && echo y > newdir/f",
                "git status --porcelain",
                "rm newdir/f",
                "git status --porcelain",
                "rmdir newdir",
            ],
        ),
        (
            "d02 everything is consumed by a command that is not a status",
            &[
                "echo x > scratch.txt",
                "!rm scratch.txt && git add -A",
                "git status --porcelain",
                "echo x > scratch2.txt",
                "!rm scratch2.txt && git commit -q --allow-empty -m empty",
                "git status --porcelain",
                "echo x > scratch3.txt",
                "!rm scratch3.txt && git diff --quiet",
                "git status --porcelain",
                "echo x > scratch4.txt",
                "!rm scratch4.txt && git status --porcelain --untracked-files=no",
                "git status --porcelain",
            ],
        ),
        (
            "d03 create, add, status, delete",
            &[
                "!echo n > a/b/n && git add a/b/n",
                "git status --porcelain",
                "rm a/b/n",
                "git add -u",
            ],
        ),
        (
            "d04 add and delete in a fresh top-level directory with no status between",
            &[
                "!mkdir fresh && echo f > fresh/f && git add fresh/f && rm fresh/f",
                "git status --porcelain",
                "rmdir fresh",
                "git add -u",
            ],
        ),
        (
            "d05 the hook fails across a deletion",
            &[
                "echo x > a/b/tmp.txt",
                "@fail",
                "git status --porcelain",
                "!rm a/b/tmp.txt",
                "@work",
                "!git add -u",
                "git status --porcelain",
            ],
        ),
        (
            "d06 ignore rules are edited around an unvouched root",
            &[
                "mkdir -p web/node_modules/dep && echo a > web/node_modules/dep/a.js",
                "!sed -i /node_modules/d .gitignore",
                "git status --porcelain",
                "echo b > web/node_modules/dep/b.js",
                "git add web/node_modules/dep/a.js",
                "mkdir web/node_modules/sub && echo d > web/node_modules/sub/d",
                "echo node_modules/ >> .gitignore",
                "echo e > web/node_modules/sub/e && echo changed > web/node_modules/dep/a.js",
                "!sed -i /node_modules/d .gitignore",
                "git status --porcelain",
                "mkdir -p e/f/node_modules && echo x > e/f/node_modules/x",
                "echo /e/f/node_modules/ >> .gitignore",
                "echo y > e/f/node_modules/y",
                "echo web/node_modules/ > \"$(git rev-parse --git-dir)/info/exclude\"",
                "echo f > web/node_modules/sub/f",
                ": > \"$(git rev-parse --git-dir)/info/exclude\"",
            ],
        ),
        (
            "d07 a tracked file is replaced by a directory and back",
            &[
                "rm a/b/t && mkdir a/b/t && echo inner > a/b/t/inner",
                "rm -r a/b/t && echo back > a/b/t",
                "rm a/b/t",
                "mkdir a/b/t",
                "echo inner > a/b/t/inner",
                "rm -r a/b/t",
                "git checkout -q -- a/b/t",
            ],
        ),
        (
            "d08 a tracked directory is replaced by a file",
            &[
                "rm -r a/b && echo file > a/b",
                "rm a/b && mkdir a/b && echo t > a/b/t",
                "mkdir a/b/sub && echo other > a/b/sub/other",
                "git add -A",
            ],
        ),
        (
            "d09 a base directory is renamed and back without a commit",
            &[
                "mv a/b a/z",
                "echo new > a/z/sub/new",
                "mv a/z a/b",
                "mv a/b e/moved",
                "mv e/moved a/b",
                "rm a/b/sub/new",
            ],
        ),
        (
            "d10 a base directory is renamed and back with commits",
            &[
                "git mv a/b a/z",
                "git commit -q -m moved",
                "echo change >> a/z/t && echo new > a/z/sub/new",
                "rm a/z/sub/s",
                "git add -A && git commit -q -m changed",
                "mv a/z a/b",
                "git add -A && git commit -q -m back",
                "rm a/b/sub/new",
            ],
        ),
        (
            "d11 a directory is removed and made again",
            &[
                "rm -r a/b",
                "mkdir -p a/b/sub && echo t > a/b/t && echo s > a/b/sub/s",
                "rm -r a/b && mkdir a/b && echo u > a/b/u",
                "rm -r a/b",
                "git checkout -q -- a/b",
            ],
        ),
        (
            "d12 a checkout across commits with untracked files",
            &[
                "echo u > a/b/u && mkdir e/scratch && echo v > e/scratch/v",
                "git checkout -q other",
                "rm a/b/u",
                "echo w > g/h/w",
                "git checkout -q main",
                "echo local >> a/b/t",
                "git checkout -q other",
                "git checkout -q -f other",
                "git checkout -q main",
            ],
        ),
        (
            "d13 stash with untracked files and pop",
            &[
                "echo change >> a/b/t && echo u > a/b/u && mkdir fresh && echo v > fresh/v",
                "git stash -q -u",
                "git stash pop -q",
                "git stash -q",
                "git stash pop -q",
            ],
        ),
        (
            "d14 rm --cached, reset --mixed and read-tree",
            &[
                "git rm -q --cached a/b/t",
                "git rm -q --cached a/b/sub/s",
                "git reset -q --mixed",
                "echo change >> a/b/t",
                "git read-tree HEAD",
                "rm a/b/t",
                "git reset -q --hard",
            ],
        ),
        (
            "d15 commands without the monitor, without the cache and without locks",
            &[
                "echo u > a/b/u",
                "!git -c core.fsmonitor=false status --porcelain",
                "!rm a/b/u && echo change >> a/b/t",
                "git status --porcelain",
                "echo v > a/c/v",
                "!git -c core.untrackedCache=false status --porcelain",
                "!rm a/c/v",
                "git status --porcelain",
                "!echo w > e/f/w && GIT_OPTIONAL_LOCKS=0 git status --porcelain",
                "!GIT_OPTIONAL_LOCKS=0 git status --porcelain",
                "!rm e/f/w && echo change >> e/f/g/t1 && GIT_OPTIONAL_LOCKS=0 git status --porcelain",
                "GIT_OPTIONAL_LOCKS=0 git status --porcelain",
                "!git -c core.fsmonitor=false add -A",
                "git status --porcelain",
            ],
        ),
        (
            "d16 clean",
            &[
                "mkdir -p junk/deep && echo a > junk/a && echo b > junk/deep/b && echo j > a/b/junkfile",
                "echo x > keep.ignored && git clean -fdq",
                "git status --porcelain --ignored",
                "mkdir -p target/debug && echo o > target/debug/o && git clean -fdxq",
            ],
        ),
        (
            "d17 empty and nested untracked directories",
            &[
                "mkdir a/b/empty",
                "mkdir a/b/empty/deeper",
                "echo f > a/b/empty/deeper/f",
                "rm a/b/empty/deeper/f",
                "echo g > a/b/empty/g",
                "rm -r a/b/empty",
                "mkdir -p a/b/empty/deeper",
                "mkdir -p x1/y",
                "echo z > x1/y/z",
                "rm -r x1/y",
            ],
        ),
        (
            "d18 symlinks and mode changes",
            &[
                "chmod +x a/b/t",
                "chmod -x a/b/t",
                ": >> a/c/x",
                "rm e/f/g/t1 && ln -s ../../../top.txt e/f/g/t1",
                "git add -u",
                "ln -s x a/c/link2",
                "ln -sfn /nowhere a/c/link2",
                "rm a/c/link2 && rm a/c/link && echo file > a/c/link",
                "chmod -x d/run.sh && git add d/run.sh && chmod +x d/run.sh",
            ],
        ),
    ];

    /// The step of the directed sequences that renames a directory of
    /// the snapshot with stock git.
    const GIT_MV_OF_A_BASE_DIRECTORY: &str = "git mv a/b ";

    /// The rootless tier's own truth about a rename of a snapshot
    /// directory: `rename(2)` returns `EXDEV`, stock git stops there
    /// with exit 128 and has changed nothing, and every observation
    /// still equals the twin's, which was not touched. `mv`, which
    /// copies when a rename is refused, does the move, and the result
    /// equals the twin's rename. In the privileged tier the rename
    /// works, which the directed sequences d09 and d10 assert.
    pub(super) fn git_mv_of_a_base_directory() {
        if let Some(why) = hr_testkit::privilege::skip_unless_one_identity(
            "a rename of a snapshot directory that returns EXDEV",
        ) {
            println!("{why}");
            return;
        }
        assert!(DIRECTED.iter().any(|(_, lines)| {
            lines.iter().any(|line| line.starts_with(GIT_MV_OF_A_BASE_DIRECTORY))
        }));
        let mut pair = Pair::new("exdev", &Source::Toy, DEFAULT);
        pair.compare("start");
        let out = pair.env.git(&pair.subject, pair.step, &["mv", "a/b", "a/z"], &[]).unwrap();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert_eq!(out.code, 128, "{stderr}");
        assert!(
            stderr.contains("renaming 'a/b' to 'a/z' failed")
                && stderr.contains("Invalid cross-device link"),
            "{stderr}"
        );
        // Nothing moved and nothing was staged: the worktree still
        // equals the twin that never ran the command.
        assert!(pair.subject.join("a/b/t").is_file() && !pair.subject.join("a/z").exists());
        pair.compare("git mv refused");
        // The plain tools' way: a copy and a removal. Both trees end
        // the same, and git says the same in both.
        pair.directed("mv a/b a/z");
        pair.directed("git add -A && git commit -q -m moved");
        pair.directed("echo change >> a/z/t");
        pair.directed("mv a/z a/b");
        pair.directed("git add -A && git commit -q -m back");
        pair.compare("end");
        let (compared, _) = pair.stop();
        println!(
            "ROOTLESS-RENAME: git mv of a snapshot directory: exit 128, {}; {compared} \
             comparisons equal to the twin",
            stderr.trim()
        );
    }

    fn run_directed(setup: Setup) {
        let (mut compared, mut phantoms) = (0, 0);
        for (name, lines) in DIRECTED {
            // The rootless tier has no redirects: stock git's rename of
            // a snapshot directory fails there where the twin's works.
            // What the tier does instead has a test of its own,
            // `git_mv_of_a_snapshot_directory_fails_whole_without_redirects`.
            if rootless() && lines.iter().any(|line| line.starts_with(GIT_MV_OF_A_BASE_DIRECTORY)) {
                println!(
                    "SKIPPED: {name}: needs redirect_dir=on, which an overlay in a user namespace \
                     cannot have; it runs on the privileged rig"
                );
                continue;
            }
            let mut pair = Pair::new("directed", &Source::Toy, setup);
            pair.compare(name);
            for line in *lines {
                pair.directed(line);
            }
            // The last word: twice more, so that what a comparison wrote
            // is itself compared.
            pair.compare(name);
            pair.compare(name);
            let (made, stale) = pair.stop();
            compared += made;
            phantoms += stale;
        }
        println!(
            "DIRECTED {setup:?}: {} sequences, {compared} comparisons of five git commands each, 0 \
             differences, {phantoms} statuses with stock git's stale directory",
            DIRECTED.len()
        );
        assert_eq!(DIRECTED.len(), 18);
    }

    pub(super) fn directed_default() {
        run_directed(DEFAULT);
    }

    pub(super) fn directed_all() {
        run_directed(Setup { all: true, probe_every_query: false });
    }

    pub(super) fn directed_probe_every_query() {
        run_directed(Setup { all: false, probe_every_query: true });
        run_directed(Setup { all: true, probe_every_query: true });
    }

    /// A small generator with a fixed seed.
    struct Rng(u64);

    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 << 13;
            self.0 ^= self.0 >> 7;
            self.0 ^= self.0 << 17;
            self.0
        }

        fn below(&mut self, n: usize) -> usize {
            usize::try_from(self.next() % n as u64).unwrap()
        }

        fn pick<'a>(&mut self, list: &'a [String]) -> Option<&'a String> {
            (!list.is_empty()).then(|| &list[self.below(list.len())])
        }
    }

    /// The directories and files a generator draws from: the twin's, as
    /// they were scanned, plus what the run added. A path that is gone
    /// makes its step fail the same way in both trees.
    struct Names {
        dirs: Vec<String>,
        files: Vec<String>,
    }

    impl Names {
        fn scan(twin: &Path) -> Names {
            fn below(dir: &Path, relative: &str, names: &mut Names) {
                for entry in fs::read_dir(dir).unwrap().flatten() {
                    let name = entry.file_name().to_string_lossy().into_owned();
                    if name == ".git" || name.contains(['\'', '\n', ' ']) {
                        continue;
                    }
                    let path =
                        if relative.is_empty() { name } else { format!("{relative}/{name}") };
                    if entry.file_type().unwrap().is_dir() {
                        names.dirs.push(path.clone());
                        below(&entry.path(), &path, names);
                    } else {
                        names.files.push(path);
                    }
                }
            }
            let mut names = Names { dirs: Vec::new(), files: Vec::new() };
            below(twin, "", &mut names);
            names.dirs.sort();
            names.files.sort();
            names
        }
    }

    const NEW_NAMES: &[&str] =
        &["a", "b", "new.txt", "node_modules", "target", "-x", "f.ignored", "g", ".gitignore"];

    /// One random step as a shell command. Git commands that change the
    /// tree are rare, so that the lists stay mostly true.
    fn draw(rng: &mut Rng, names: &mut Names, root_share: usize) -> String {
        let dir = if rng.below(root_share) == 0 {
            ".".to_owned()
        } else {
            rng.pick(&names.dirs).cloned().unwrap_or_else(|| ".".to_owned())
        };
        let file = rng.pick(&names.files).cloned().unwrap_or_else(|| "top.txt".to_owned());
        let name = NEW_NAMES[rng.below(NEW_NAMES.len())];
        let fresh = format!("{dir}/{name}").trim_start_matches("./").to_owned();
        let serial = rng.next() % 1000;
        match rng.below(40) {
            0..=5 => {
                names.files.push(fresh.clone());
                format!("echo {serial} >> '{fresh}'")
            }
            6..=9 => format!("echo {serial} >> '{file}'"),
            10..=12 => format!("echo {serial} > '{file}.tmp~' && mv '{file}.tmp~' '{file}'"),
            13..=16 => format!("rm -f '{file}'"),
            17..=19 => {
                names.dirs.push(fresh.clone());
                format!("mkdir '{fresh}'")
            }
            20 | 21 => format!("rm -rf '{dir}' 2>/dev/null; true"),
            22 | 23 => {
                names.files.push(fresh.clone());
                format!("mv '{file}' '{fresh}'")
            }
            24 | 25 => {
                names.dirs.push(fresh.clone());
                format!("mv '{dir}' '{fresh}'")
            }
            26 => format!(": >> '{file}'"),
            27 => format!("chmod +x '{file}'"),
            28 => format!("git add '{file}'"),
            29 => "git add -A".to_owned(),
            30 => "git add -u".to_owned(),
            31 => format!("git rm -q --cached -f '{file}'"),
            32 => "git commit -q -m step".to_owned(),
            33 => "git diff --quiet".to_owned(),
            34 => "git -c core.fsmonitor=false status --porcelain".to_owned(),
            35 => "GIT_OPTIONAL_LOCKS=0 git status --porcelain".to_owned(),
            36 => "git stash -q -u".to_owned(),
            37 => "git stash pop -q".to_owned(),
            38 => "git reset -q --hard".to_owned(),
            _ => "git clean -fdq".to_owned(),
        }
    }

    fn run_random(pair: &mut Pair, seed: u64, steps: usize, root_share: usize) -> u64 {
        let mut rng = Rng(0x6872_2d74_7261_636b ^ (seed << 32));
        let mut names = Names::scan(&pair.twin);
        let mut ran = 0;
        let mut history: Vec<String> = Vec::new();
        for at in 0..steps {
            // Now and then the hook fails for a while, or the responder
            // restarts.
            match rng.below(120) {
                0 => pair.responder.fail(true),
                1..=12 => pair.responder.fail(false),
                13 => pair.responder.restart(),
                _ => {}
            }
            let script = draw(&mut rng, &mut names, root_share);
            history.push(script.clone());
            if history.len() > 30 {
                history.remove(0);
            }
            let codes = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                pair.sh(&script);
                // One step in three is not followed by a comparison.
                if rng.below(3) != 0 {
                    pair.compare(&script);
                }
            }));
            if let Err(panic) = codes {
                eprintln!("seed {seed}, step {at}; the last steps were: {history:#?}");
                std::panic::resume_unwind(panic);
            }
            ran += 1;
        }
        pair.responder.fail(false);
        pair.compare("the end");
        ran
    }

    fn steps_from_env(name: &str, default: usize) -> usize {
        std::env::var(name).ok().and_then(|text| text.parse().ok()).unwrap_or(default)
    }

    pub(super) fn random_small() {
        let steps = steps_from_env("HR_TRACK_GIT_STEPS", 250);
        let started = Instant::now();
        let (mut ran, mut compared, mut phantoms, mut epochs) = (0, 0, 0, 0);
        let mut said = [0u64; 4];
        for (seed, setup) in [
            (1, DEFAULT),
            (2, Setup { all: true, probe_every_query: false }),
            (3, Setup { all: false, probe_every_query: true }),
            (4, DEFAULT),
        ] {
            let mut pair = Pair::new("random", &Source::Toy, setup);
            ran += run_random(&mut pair, seed, steps, 6);
            for line in pair.responder.log() {
                epochs += u64::from(line.epoch_ended.is_some());
                said[match line.said {
                    Said::Everything => 0,
                    Said::Nothing => 1,
                    Said::Paths(_) => 2,
                    Said::Failed => 3,
                }] += 1;
            }
            let (made, stale) = pair.stop();
            compared += made;
            phantoms += stale;
        }
        println!(
            "RANDOM-GIT: {ran} random steps on the toy repository in {:.0} s, {compared} comparisons \
             of five git commands each, 0 differences; hook answers: {} /, {} empty, {} with paths, \
             {} failed on purpose; {epochs} epochs ended by the clock check; {phantoms} statuses \
             with stock git's stale directory",
            started.elapsed().as_secs_f64(),
            said[0],
            said[1],
            said[2],
            said[3],
        );
    }

    pub(super) fn random_big() {
        if !Path::new(MONO_PLAIN).join(".git").exists() || !Path::new(MONO_GIT).is_dir() {
            println!("SKIPPED: needs {MONO_PLAIN} and {MONO_GIT}; run it on the Linux VM");
            return;
        }
        let steps = steps_from_env("HR_TRACK_BIG_STEPS", 60);
        let started = Instant::now();
        let mut pair = Pair::new("big", &Source::Monorepo, DEFAULT);
        let made = started.elapsed();
        let ran = run_random(&mut pair, 7, steps, 40);
        let log = pair.responder.log();
        let walked = log.iter().map(|line| line.walked).max().unwrap_or(0);
        let slash = log.iter().filter(|line| line.said == Said::Everything).count();
        let mut times: Vec<Duration> = log.iter().map(|line| line.took).collect();
        times.sort();
        let (compared, phantoms) = pair.stop();
        println!(
            "RANDOM-GIT-BIG: {ran} random steps over {MONO_PLAIN} (setup {:.0} s, run {:.0} s), \
             {compared} comparisons of five git commands each, 0 differences; {} hook answers, {slash} \
             of them /, largest walk {walked} entries, answer time median {:.2} ms, max {:.2} ms; \
             {phantoms} statuses with stock git's stale directory",
            made.as_secs_f64(),
            (started.elapsed() - made).as_secs_f64(),
            log.len(),
            times.get(times.len() / 2).map_or(0.0, |t| t.as_secs_f64() * 1e3),
            times.last().map_or(0.0, |t| t.as_secs_f64() * 1e3),
        );
    }

    /// What an agent does in a session: edits below the top level, with
    /// a status after each, some new files and directories, commits, a
    /// few saves of root-level files.
    pub(super) fn scripted_session() {
        let mut pair = Pair::new("session", &Source::Toy, DEFAULT);
        let mut script: Vec<String> = Vec::new();
        for round in 0..40 {
            script.push(format!("echo {round} >> a/b/t"));
            script.push(format!("echo {round} >> e/f/g/t1"));
            script.push(format!(
                "mkdir -p a/c/feature{round} && echo new > a/c/feature{round}/mod.rs"
            ));
            script.push(format!("echo {round} > a/b/sub/s.tmp && mv a/b/sub/s.tmp a/b/sub/s"));
            script.push(format!("echo test > d/test{round}.txt"));
            script.push("git add -A".to_owned());
            script.push(format!("git commit -q -m round-{round}"));
            if round % 10 == 9 {
                // A manifest at the root, saved atomically, and a new
                // root-level file.
                script.push("echo 6 > top.txt.tmp && mv top.txt.tmp top.txt".to_owned());
                script.push(format!("echo notes > NOTES{round}.md"));
                script.push("git add -A && git commit -q -m root".to_owned());
            }
            script.push(format!("rm d/test{round}.txt"));
        }
        for line in &script {
            pair.sh(line);
            // The harness's own status after every step.
            let out =
                pair.env.git(&pair.subject, pair.step, &["status", "--porcelain"], &[]).unwrap();
            assert!(out.ok());
        }
        pair.compare("the session");
        let log = pair.responder.log();
        let slash = log.iter().filter(|line| line.said == Said::Everything).count();
        let empty = log.iter().filter(|line| line.said == Said::Nothing).count();
        let (_, phantoms) = pair.stop();
        let share = 100.0 * slash as f64 / log.len() as f64;
        println!(
            "SLASH-SHARE: {} shell steps ({} of them at the root), {} hook answers, {slash} of them \
             / ({share:.2} %), {empty} empty; {phantoms} stale directories",
            script.len(),
            script.iter().filter(|line| line.contains("top.txt") || line.contains("NOTES")).count(),
            log.len(),
        );
        // Every `/` here follows a change of the root: two git commands
        // see each of the twelve root-level steps at most.
        assert!(slash <= 2 * 12, "{slash} answers were /");
    }

    /// The defect of stock git that the model keeps apart
    /// (`tests/model/git.rs`): after `/`, an untracked directory that was
    /// emptied is still listed when its parent is unchanged and older
    /// than the index by a second or more.
    pub(super) fn stock_phantom() {
        let mut pair = Pair::new("phantom", &Source::Toy, DEFAULT);
        pair.directed("mkdir a/f && echo x > a/f/x");
        // The parent's change time falls behind the index's.
        std::thread::sleep(Duration::from_millis(1100));
        pair.directed("git status --porcelain");
        assert_eq!(pair.stock_phantoms, 0);
        // The directory is emptied, and a root-level file makes the next
        // answer `/`.
        pair.sh("rm a/f/x && echo r > rootfile");
        // Out of the clock tick of that change: a walk in the same tick
        // would make the answer after it `/` once more ("not older than
        // the stamp"), and the repair below would come one status later.
        std::thread::sleep(Duration::from_millis(20));
        let ours = pair.env.git(&pair.subject, 0, &["status", "--porcelain"], &[]).unwrap();
        let theirs = pair.env.git(&pair.twin, 0, &["status", "--porcelain"], &[]).unwrap();
        assert_eq!(theirs.stdout, b"?? rootfile\n");
        assert_eq!(
            String::from_utf8_lossy(&ours.stdout),
            "?? a/f/\n?? rootfile\n",
            "stock git no longer lists the emptied directory after /: the model's exception and \
             this test can go\n{}",
            pair.context()
        );
        assert_eq!(pair.responder.log().last().map(|line| line.said), Some(Said::Everything));
        // The repair token probes every upper directory: the next status
        // is right again.
        pair.compare("after the repair");
        assert_eq!(pair.stock_phantoms, 0, "{}", pair.context());
        // The same with the cache untrusted from the start: the twin's
        // own git with the cache on does it too, with no hook at all.
        pair.sh("mkdir a/g && echo x > a/g/x");
        std::thread::sleep(Duration::from_millis(1100));
        let cached = ["-c", "core.untrackedCache=true", "status", "--porcelain"];
        pair.env.git(&pair.twin, 0, &cached, &[]).unwrap();
        pair.env.git(&pair.twin, 0, &cached, &[]).unwrap();
        pair.sh("rm a/g/x");
        let stale = pair.env.git(&pair.twin, 0, &cached, &[]).unwrap();
        assert_eq!(String::from_utf8_lossy(&stale.stdout), "?? a/g/\n?? rootfile\n");
        pair.stop();
    }

    /// Sleep until the realtime clock is `ms` into a new second, and
    /// return that second.
    fn into_a_new_second(ms: u64) -> u64 {
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap();
        let next = Duration::from_secs(now.as_secs() + 1) + Duration::from_millis(ms);
        std::thread::sleep(next.checked_sub(now).unwrap());
        next.as_secs()
    }

    fn second_now() -> u64 {
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs()
    }

    /// A second defect of stock git behind `/`, wider than the emptied
    /// directory: git compares the modification time of a directory with
    /// its untracked cache in whole seconds, and distrusts only a
    /// directory that is not older than the index file. A directory that
    /// changes again in the second in which a status read it, followed by
    /// an index write in a later second, is trusted with the old
    /// listing by every git that is not using the monitor's word. Status
    /// then lists a file that is gone and misses one that exists.
    ///
    /// With paths answers the rules cover it (the directory is named).
    /// With `/` nothing does, for that one status. One git process at a
    /// time: no race between git commands is needed.
    ///
    /// This test pins the defect, as `stock_phantom` pins the other.
    /// When it fails because the status is right, the answer after a
    /// root-level change no longer rides on git's own validation (or git
    /// changed), and the design issue it stands for is closed.
    pub(super) fn stock_stale_second() {
        let mut pair = Pair::new("stale-second", &Source::Toy, DEFAULT);
        pair.compare("creation");
        // Second S: an untracked file below a tracked directory, and the
        // statuses that read that directory and write the index.
        let read_second = into_a_new_second(100);
        pair.directed("echo u > a/c/u1");
        // Still S: the directory changes again, and so does the root, so
        // that the next answers are `/`.
        pair.sh("mv a/c/u1 a/c/u1.moved && echo r > rootfile");
        let changed_second = second_now();
        // Second S+1 or later: a command that writes the index and reads
        // no directory. It gets `/` and stores the repair token.
        let add_second = into_a_new_second(100);
        pair.sh("echo more >> top.txt && git add top.txt");
        assert_eq!(pair.responder.log().last().map(|line| line.said), Some(Said::Everything));
        // The root changes once more: the status gets `/` too.
        pair.sh("echo r2 > rootfile2");
        std::thread::sleep(Duration::from_millis(20));
        let ours = pair.env.git(&pair.subject, 0, &["status", "--porcelain"], &[]).unwrap();
        let theirs = pair.env.git(&pair.twin, 0, &["status", "--porcelain"], &[]).unwrap();
        assert_eq!(pair.responder.log().last().map(|line| line.said), Some(Said::Everything));
        assert_eq!(
            String::from_utf8_lossy(&theirs.stdout),
            "M  top.txt\n?? a/c/u1.moved\n?? rootfile\n?? rootfile2\n"
        );
        if read_second != changed_second || add_second <= changed_second {
            // The machine was too slow to put the two changes into one
            // second: the sequence shows nothing either way.
            println!("SKIPPED: the steps did not fall into the seconds the sequence needs");
            pair.stop();
            return;
        }
        assert_eq!(
            String::from_utf8_lossy(&ours.stdout),
            "M  top.txt\n?? a/c/u1\n?? rootfile\n?? rootfile2\n",
            "stock git no longer trusts a directory that changed in the second it was read, or \
             the status after a root-level change no longer gets `/`: this test and the design \
             issue it pins can go\n{}",
            pair.context()
        );
        // The repair token probes every upper directory: the next status
        // is right again, and so is everything after it.
        pair.compare("after the repair");
        pair.directed("rm a/c/u1.moved rootfile rootfile2");
        assert_eq!(pair.stock_phantoms, 0, "{}", pair.context());
        pair.stop();
    }
}
