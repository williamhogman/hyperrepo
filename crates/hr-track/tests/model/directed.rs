//! The 18 directed sequences of the git refutation
//! (`docs/design/proposals/reconciled-refutation-git-and-change-tracking.md`,
//! "Claims I tried to break and could not"), against the model.
//!
//! Each sequence runs in every combination of the two untracked modes,
//! fine and coarse time stamps, the narrowed and the every-query rule 2,
//! and four spacings of the steps in time, from "all in one instant" to
//! well apart. After every git command the model compares status and
//! the index with the plain twin; the assertions in the sequences check
//! in addition that the twin itself shows what the sequence is about.
//!
//! The same 18, with stock git on real overlays, are `tests/vm_git.rs`.

use std::collections::BTreeSet;

use hr_track::rules::RuleOptions;

use super::git::{Cmd, Hook, Mode, Report};
use super::sim::{Config, Sim, Step, git, p, status, tree};
use super::world::FsOp;

/// The snapshot of the directed sequences: the shape of the refuter's
/// toy repository.
pub(crate) fn base(mode: Mode, tick: u64, probe_every_query: bool) -> Config {
    Config {
        lower: tree(&[
            ".gitignore",
            "top",
            "a/",
            "a/b/",
            "a/b/t",
            "a/b/sub/",
            "a/b/sub/s",
            "a/c/",
            "a/c/x",
            "d/",
            "d/x",
            "e/",
            "e/f/",
            "e/f/g/",
            "e/f/g/t1",
        ]),
        ignored: BTreeSet::from([p("nm")]),
        mode,
        tick,
        options: RuleOptions { probe_every_query },
        mutation: None,
    }
}

/// One run of a sequence.
pub(crate) struct Driver {
    pub(crate) sim: Sim,
    gap: u64,
    label: String,
    steps: usize,
}

impl Driver {
    pub(crate) fn new(config: &Config, gap: u64, label: String) -> Driver {
        Driver { sim: Sim::new(config), gap, label, steps: 0 }
    }

    pub(crate) fn step(&mut self, step: &Step) {
        self.steps += 1;
        self.sim.world.clock.advance(self.gap);
        if let Err(violation) = self.sim.step(step) {
            panic!(
                "{}: step {} ({step:?}): {}\nupper: {:#?}",
                self.label,
                self.steps,
                violation.0,
                self.sim.world.upper_listing()
            );
        }
    }

    pub(crate) fn fs(&mut self, op: FsOp) {
        self.step(&Step::Fs(op));
    }

    pub(crate) fn write(&mut self, path: &str) {
        self.fs(FsOp::Write(p(path)));
    }

    pub(crate) fn delete(&mut self, path: &str) {
        self.fs(FsOp::Delete(p(path)));
    }

    pub(crate) fn mkdir(&mut self, path: &str) {
        self.fs(FsOp::Mkdir(p(path)));
    }

    pub(crate) fn remove_tree(&mut self, path: &str) {
        self.fs(FsOp::RemoveTree(p(path)));
    }

    pub(crate) fn git(&mut self, cmd: Cmd) {
        self.step(&git(cmd));
    }

    /// `git status`, compared with the twin, and what it printed.
    pub(crate) fn status(&mut self) -> Report {
        self.step(&status(true));
        self.sim.last_report.clone().unwrap()
    }

    /// A status that must print these lines: `code path` for tracked
    /// changes, `?? path` for untracked ones. `normal` is the default
    /// mode's untracked list and `all` the other mode's.
    pub(crate) fn expect(&mut self, tracked: &[&str], normal: &[&str], all: &[&str]) {
        let report = self.status();
        let untracked = if self.sim.git.mode == Mode::Normal { normal } else { all };
        let printed: Vec<String> = report
            .tracked
            .iter()
            .map(|(path, code)| format!("{code} {}", String::from_utf8_lossy(path)))
            .collect();
        assert_eq!(printed, tracked, "{}: tracked lines at step {}", self.label, self.steps);
        let printed: Vec<String> = report
            .untracked
            .iter()
            .map(|path| String::from_utf8_lossy(path).into_owned())
            .collect();
        assert_eq!(printed, untracked, "{}: untracked lines at step {}", self.label, self.steps);
    }

    /// A status that must print nothing.
    pub(crate) fn clean(&mut self) {
        self.expect(&[], &[], &[]);
    }
}

/// Run a sequence in every configuration.
pub(crate) fn every_config(name: &str, sequence: impl Fn(&mut Driver)) {
    for mode in [Mode::Normal, Mode::All] {
        for tick in [1, 4_000_000] {
            for probe_every_query in [false, true] {
                for gap in [0, 1_000, 1_000_000, 10_000_000] {
                    let label = format!(
                        "{name} [{mode:?}, tick {tick} ns, probe every query {probe_every_query}, \
                         gap {gap} ns]"
                    );
                    let mut driver = Driver::new(&base(mode, tick, probe_every_query), gap, label);
                    sequence(&mut driver);
                    assert!(driver.sim.compared > 0, "{name}: nothing was compared");
                }
            }
        }
    }
}

fn hooked(cmd: Cmd, hook: Hook, cache_off: bool, persist: bool) -> Step {
    Step::Git { cmd, hook, cache_off, persist, during: Vec::new() }
}

#[test]
fn d01_the_last_upper_entry_of_a_directory_is_deleted() {
    every_config("d01", |d| {
        d.clean();
        d.write("a/b/u");
        d.expect(&[], &["a/b/u"], &["a/b/u"]);
        d.delete("a/b/u");
        d.clean();
        d.clean();
        // The same in a directory the snapshot does not have.
        d.mkdir("a/new");
        d.write("a/new/f");
        d.expect(&[], &["a/new/"], &["a/new/f"]);
        d.delete("a/new/f");
        d.clean();
        d.remove_tree("a/new");
        d.clean();
    });
}

#[test]
fn d02_everything_is_consumed_by_a_command_that_is_not_a_status() {
    let consumers = [Cmd::AddAll, Cmd::AddUpdate, Cmd::Refresh, Cmd::Status { flag_all: true }];
    for consumer in consumers {
        every_config("d02", |d| {
            // A scratch file at the root: its creation and its deletion
            // change the root, which only `/` can say.
            d.write("s");
            d.expect(&[], &["s"], &["s"]);
            d.delete("s");
            d.git(consumer.clone());
            d.clean();
            // A scratch file in a directory, with the hook failing once
            // so that the consumer gets `/` for the empty token.
            d.write("a/b/s");
            d.expect(&[], &["a/b/s"], &["a/b/s"]);
            d.step(&hooked(Cmd::Refresh, Hook::Fails, false, true));
            d.delete("a/b/s");
            d.git(consumer.clone());
            d.clean();
        });
    }
}

#[test]
fn d03_create_add_status_delete() {
    every_config("d03", |d| {
        d.write("a/b/n");
        d.git(Cmd::Add(p("a/b/n")));
        d.clean();
        d.delete("a/b/n");
        d.expect(&["D a/b/n"], &[], &[]);
        d.git(Cmd::AddUpdate);
        d.clean();
    });
}

#[test]
fn d04_add_and_delete_in_a_fresh_top_level_directory_with_no_status_between() {
    every_config("d04", |d| {
        d.mkdir("fresh");
        d.write("fresh/f");
        d.git(Cmd::Add(p("fresh/f")));
        d.delete("fresh/f");
        d.expect(&["D fresh/f"], &[], &[]);
        d.remove_tree("fresh");
        d.expect(&["D fresh/f"], &[], &[]);
        d.git(Cmd::AddUpdate);
        d.clean();
    });
}

#[test]
fn d05_the_hook_fails_across_a_deletion() {
    every_config("d05", |d| {
        d.write("a/b/tmp");
        d.expect(&[], &["a/b/tmp"], &["a/b/tmp"]);
        // The hook starts failing: git scans, correctly.
        d.step(&hooked(Cmd::Status { flag_all: false }, Hook::Fails, false, true));
        d.delete("a/b/tmp");
        d.step(&hooked(Cmd::Status { flag_all: false }, Hook::Fails, false, false));
        // It recovers, and the first command to ask is not a status.
        d.git(Cmd::AddUpdate);
        d.clean();
        d.clean();
    });
}

#[test]
fn d06_ignore_rules_are_edited_around_an_unvouched_root() {
    every_config("d06", |d| {
        d.mkdir("a/nm");
        d.write("a/nm/a");
        d.clean();
        // The rule goes: the directory shows, and so does what is added
        // to it later.
        d.fs(FsOp::SetIgnore(p("nm"), false));
        d.expect(&["M .gitignore"], &["a/nm/"], &["a/nm/a"]);
        d.write("a/nm/b");
        d.expect(&["M .gitignore"], &["a/nm/"], &["a/nm/a", "a/nm/b"]);
        d.git(Cmd::Add(p("a/nm/a")));
        d.expect(&["M .gitignore"], &["a/nm/b"], &["a/nm/b"]);
        d.mkdir("a/nm/sub");
        d.write("a/nm/sub/d");
        d.expect(&["M .gitignore"], &["a/nm/b", "a/nm/sub/"], &["a/nm/b", "a/nm/sub/d"]);
        // The rule comes back: nothing below shows, tracked files still
        // do.
        d.fs(FsOp::SetIgnore(p("nm"), true));
        d.write("a/nm/sub/e");
        d.write("a/nm/a");
        d.expect(&["M .gitignore", "M a/nm/a"], &[], &[]);
        // And goes again, with a file added while it was there.
        d.fs(FsOp::SetIgnore(p("nm"), false));
        d.expect(
            &["M .gitignore", "M a/nm/a"],
            &["a/nm/b", "a/nm/sub/"],
            &["a/nm/b", "a/nm/sub/d", "a/nm/sub/e"],
        );
        // A second instance of the name, where no rule was ever checked.
        d.mkdir("e/f/nm");
        d.write("e/f/nm/x");
        d.expect(
            &["M .gitignore", "M a/nm/a"],
            &["a/nm/b", "a/nm/sub/", "e/f/nm/"],
            &["a/nm/b", "a/nm/sub/d", "a/nm/sub/e", "e/f/nm/x"],
        );
    });
}

#[test]
fn d07_a_tracked_file_is_replaced_by_a_directory_and_back() {
    every_config("d07", |d| {
        d.delete("a/b/t");
        d.mkdir("a/b/t");
        d.write("a/b/t/inner");
        d.expect(&["D a/b/t"], &["a/b/t/"], &["a/b/t/inner"]);
        d.remove_tree("a/b/t");
        d.write("a/b/t");
        d.expect(&["M a/b/t"], &[], &[]);
        // Again with a status at every step.
        d.delete("a/b/t");
        d.expect(&["D a/b/t"], &[], &[]);
        d.mkdir("a/b/t");
        d.expect(&["D a/b/t"], &[], &[]);
        d.write("a/b/t/inner");
        d.expect(&["D a/b/t"], &["a/b/t/"], &["a/b/t/inner"]);
        d.remove_tree("a/b/t");
        d.expect(&["D a/b/t"], &[], &[]);
    });
}

#[test]
fn d08_a_tracked_directory_is_replaced_by_a_file() {
    every_config("d08", |d| {
        d.remove_tree("a/b");
        d.write("a/b");
        d.expect(&["D a/b/sub/s", "D a/b/t"], &["a/b"], &["a/b"]);
        d.delete("a/b");
        d.mkdir("a/b");
        d.write("a/b/t");
        d.expect(&["D a/b/sub/s", "M a/b/t"], &[], &[]);
        d.mkdir("a/b/sub");
        d.write("a/b/sub/other");
        d.expect(&["D a/b/sub/s", "M a/b/t"], &["a/b/sub/other"], &["a/b/sub/other"]);
    });
}

#[test]
fn d09_a_base_directory_is_renamed_and_back_without_a_commit() {
    every_config("d09", |d| {
        d.fs(FsOp::RenameDir(p("a/b"), p("a/z")));
        d.expect(&["D a/b/sub/s", "D a/b/t"], &["a/z/"], &["a/z/sub/s", "a/z/t"]);
        d.write("a/z/sub/new");
        d.expect(&["D a/b/sub/s", "D a/b/t"], &["a/z/"], &["a/z/sub/new", "a/z/sub/s", "a/z/t"]);
        d.fs(FsOp::RenameDir(p("a/z"), p("a/b")));
        d.expect(&[], &["a/b/sub/new"], &["a/b/sub/new"]);
        // To another parent and back.
        d.fs(FsOp::RenameDir(p("a/b"), p("e/moved")));
        d.expect(
            &["D a/b/sub/s", "D a/b/t"],
            &["e/moved/"],
            &["e/moved/sub/new", "e/moved/sub/s", "e/moved/t"],
        );
        d.fs(FsOp::RenameDir(p("e/moved"), p("a/b")));
        d.delete("a/b/sub/new");
        d.clean();
    });
}

#[test]
fn d10_a_base_directory_is_renamed_and_back_with_commits() {
    every_config("d10", |d| {
        d.fs(FsOp::RenameDir(p("a/b"), p("a/z")));
        d.git(Cmd::AddAll);
        d.clean();
        d.write("a/z/t");
        d.write("a/z/sub/new");
        d.expect(&["M a/z/t"], &["a/z/sub/new"], &["a/z/sub/new"]);
        d.delete("a/z/sub/s");
        d.expect(&["D a/z/sub/s", "M a/z/t"], &["a/z/sub/new"], &["a/z/sub/new"]);
        d.git(Cmd::AddAll);
        d.clean();
        d.fs(FsOp::RenameDir(p("a/z"), p("a/b")));
        d.expect(&["D a/z/sub/new", "D a/z/t"], &["a/b/"], &["a/b/sub/new", "a/b/t"]);
        d.git(Cmd::AddAll);
        d.clean();
        d.delete("a/b/sub/new");
        d.expect(&["D a/b/sub/new"], &[], &[]);
    });
}

#[test]
fn d11_a_directory_is_removed_and_made_again() {
    every_config("d11", |d| {
        d.remove_tree("a/b");
        d.expect(&["D a/b/sub/s", "D a/b/t"], &[], &[]);
        d.mkdir("a/b");
        d.write("a/b/t");
        d.mkdir("a/b/sub");
        d.write("a/b/sub/s");
        d.expect(&["M a/b/sub/s", "M a/b/t"], &[], &[]);
        // With no status in between, and an untracked file inside.
        d.remove_tree("a/b");
        d.mkdir("a/b");
        d.write("a/b/u");
        d.expect(&["D a/b/sub/s", "D a/b/t"], &["a/b/u"], &["a/b/u"]);
        d.remove_tree("a/b");
        d.expect(&["D a/b/sub/s", "D a/b/t"], &[], &[]);
    });
}

#[test]
fn d12_a_checkout_across_commits_with_untracked_files() {
    every_config("d12", |d| {
        d.write("a/b/u");
        d.mkdir("e/scratch");
        d.write("e/scratch/v");
        d.expect(&[], &["a/b/u", "e/scratch/"], &["a/b/u", "e/scratch/v"]);
        // The other commit changes two files, deletes one and adds one.
        let there = Cmd::Checkout {
            write: vec![p("a/b/t"), p("e/f/g/t1"), p("a/c/added")],
            delete: vec![p("a/c/x")],
            force: false,
        };
        d.git(there);
        d.expect(&[], &["a/b/u", "e/scratch/"], &["a/b/u", "e/scratch/v"]);
        d.delete("a/b/u");
        d.expect(&[], &["e/scratch/"], &["e/scratch/v"]);
        // And back: the added file goes, the deleted one returns.
        let back = Cmd::Checkout {
            write: vec![p("a/b/t"), p("e/f/g/t1"), p("a/c/x")],
            delete: vec![p("a/c/added")],
            force: false,
        };
        d.git(back);
        d.expect(&[], &["e/scratch/"], &["e/scratch/v"]);
        // A local change makes the next checkout refuse, here and on the
        // twin alike.
        d.write("a/b/t");
        d.git(Cmd::Checkout { write: vec![p("a/b/t")], delete: Vec::new(), force: false });
        d.expect(&["M a/b/t"], &["e/scratch/"], &["e/scratch/v"]);
    });
}

#[test]
fn d13_stash_with_untracked_files_and_pop() {
    every_config("d13", |d| {
        d.write("a/b/t");
        d.write("a/b/u");
        d.mkdir("fresh");
        d.write("fresh/v");
        d.expect(&["M a/b/t"], &["a/b/u", "fresh/"], &["a/b/u", "fresh/v"]);
        // `git stash -u`: tracked files go back, untracked files go.
        d.git(Cmd::Checkout {
            write: vec![p("a/b/t")],
            delete: vec![p("a/b/u"), p("fresh/v")],
            force: true,
        });
        d.remove_tree("fresh");
        d.clean();
        // `git stash pop`: all of it returns.
        d.git(Cmd::Checkout { write: vec![p("a/b/t")], delete: Vec::new(), force: true });
        d.fs(FsOp::Replace(p("a/b/t")));
        d.write("a/b/u");
        d.mkdir("fresh");
        d.write("fresh/v");
        d.expect(&["M a/b/t"], &["a/b/u", "fresh/"], &["a/b/u", "fresh/v"]);
    });
}

#[test]
fn d14_rm_cached_reset_mixed_and_read_tree() {
    every_config("d14", |d| {
        d.git(Cmd::RmCached(p("a/b/t")));
        d.expect(&[], &["a/b/t"], &["a/b/t"]);
        d.git(Cmd::RmCached(p("a/b/sub/s")));
        d.expect(&[], &["a/b/"], &["a/b/sub/s", "a/b/t"]);
        // `git reset --mixed`: the entries are back, the files untouched.
        d.git(Cmd::Add(p("a/b/t")));
        d.git(Cmd::Add(p("a/b/sub/s")));
        d.clean();
        d.write("a/b/t");
        // `git read-tree`: an index with no monitor data.
        d.step(&hooked(Cmd::Refresh, Hook::Off, false, true));
        d.expect(&["M a/b/t"], &[], &[]);
        d.delete("a/b/t");
        d.expect(&["D a/b/t"], &[], &[]);
    });
}

#[test]
fn d15_commands_without_the_monitor_without_the_cache_and_without_locks() {
    every_config("d15", |d| {
        // `-c core.fsmonitor=false`: the extension goes, the next
        // command starts it again.
        d.write("a/b/u");
        d.step(&hooked(Cmd::Status { flag_all: false }, Hook::Off, false, true));
        d.delete("a/b/u");
        d.write("a/b/t");
        d.expect(&["M a/b/t"], &[], &[]);
        // `-c core.untrackedCache=false`: the cache goes.
        d.write("a/c/v");
        d.step(&hooked(Cmd::Status { flag_all: false }, Hook::Asked, true, true));
        d.delete("a/c/v");
        d.expect(&["M a/b/t"], &[], &[]);
        // `GIT_OPTIONAL_LOCKS=0`: status never writes, so git keeps
        // sending one old token.
        d.write("e/f/w");
        for _ in 0..3 {
            d.step(&status(false));
        }
        d.delete("e/f/w");
        d.write("e/f/g/t1");
        for _ in 0..3 {
            d.step(&status(false));
        }
        d.expect(&["M a/b/t", "M e/f/g/t1"], &[], &[]);
    });
}

#[test]
fn d16_clean() {
    every_config("d16", |d| {
        d.mkdir("junk");
        d.write("junk/a");
        d.mkdir("junk/deep");
        d.write("junk/deep/b");
        d.write("a/b/junkfile");
        d.expect(&[], &["a/b/junkfile", "junk/"], &["a/b/junkfile", "junk/a", "junk/deep/b"]);
        // `git clean -fd`: one git process asks the hook and then
        // deletes.
        d.step(&Step::Git {
            cmd: Cmd::Refresh,
            hook: Hook::Asked,
            cache_off: false,
            persist: true,
            during: vec![FsOp::RemoveTree(p("junk")), FsOp::Delete(p("a/b/junkfile"))],
        });
        d.clean();
        d.clean();
    });
}

#[test]
fn d17_empty_and_nested_untracked_directories() {
    every_config("d17", |d| {
        d.mkdir("a/b/empty");
        d.clean();
        d.mkdir("a/b/empty/deeper");
        d.clean();
        d.write("a/b/empty/deeper/f");
        d.expect(&[], &["a/b/empty/"], &["a/b/empty/deeper/f"]);
        d.delete("a/b/empty/deeper/f");
        d.clean();
        d.write("a/b/empty/g");
        d.expect(&[], &["a/b/empty/"], &["a/b/empty/g"]);
        d.remove_tree("a/b/empty");
        d.clean();
        // The same directory again, empty this time.
        d.mkdir("a/b/empty");
        d.mkdir("a/b/empty/deeper");
        d.clean();
        // At the root.
        d.mkdir("x1");
        d.mkdir("x1/y");
        d.clean();
        d.write("x1/y/z");
        d.expect(&[], &["x1/"], &["x1/y/z"]);
        d.remove_tree("x1/y");
        d.clean();
    });
}

#[test]
fn d18_symlinks_and_mode_changes() {
    every_config("d18", |d| {
        // A file opened for writing and not changed: copied up, clean.
        d.fs(FsOp::CopyUp(p("a/b/t")));
        d.clean();
        // A mode change: the file is written in place.
        d.write("a/b/t");
        d.expect(&["M a/b/t"], &[], &[]);
        // A file becomes a symlink: a new file under the name.
        d.fs(FsOp::Replace(p("e/f/g/t1")));
        d.expect(&["M a/b/t", "M e/f/g/t1"], &[], &[]);
        d.git(Cmd::AddUpdate);
        d.clean();
        // And a new symlink, then gone.
        d.fs(FsOp::Replace(p("a/c/link")));
        d.expect(&[], &["a/c/link"], &["a/c/link"]);
        d.fs(FsOp::RenameFile(p("a/c/link"), p("a/c/link2")));
        d.expect(&[], &["a/c/link2"], &["a/c/link2"]);
        d.delete("a/c/link2");
        d.clean();
    });
}
