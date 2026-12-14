//! Real stat data: the native index against the index stock git writes
//! after it checked a commit out and refreshed.
//!
//! The stat words of the native index come from `lstat` of the checkout,
//! passed through `hr_core::StatFields::index_stat`, the function the
//! snapshot mount's index is built with. Every field of every entry must
//! equal what git stored, and the whole file must be the same bytes. For
//! git's default format, version 2, which the writer does not write, the
//! fields are compared with what the reader finds in git's file.
//!
//! What git 2.53 stores (`fill_stat_data` in `statinfo.c`), on macOS and
//! on Linux alike: ctime and mtime seconds, ctime and mtime nanoseconds
//! (stored always; compared only by a git built with `USE_NSEC`, which
//! neither platform's packages are), `st_dev` and `st_ino` truncated to 32
//! bits (`st_dev` is compared only with `USE_STDEV`), uid, gid, and the
//! size truncated to 32 bits. `StatFields::index_stat` fixes nanoseconds
//! and dev at zero, the values of the stat contract; a real file system
//! has others, so this test puts the `lstat` values in those three words.
//! With that the comparison is exact on both platforms.

// Test helpers outside `#[test]` functions may unwrap too: any failure here
// is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::path::Path;

use hr_core::{IndexStat, Mode, Oid, StatFields};
use hr_index::{EntryFlags, Index, Tail, Trailer};

use common::{
    PAST_MTIME, Repo, TreeItem, assert_same_bytes, entries_of, rewrite, touch_into_the_past,
    write_native,
};

/// The low 32 bits, as git keeps them (`(unsigned int)` casts in
/// `fill_stat_data`).
#[allow(clippy::cast_possible_truncation)]
fn low32(value: u64) -> u32 {
    value as u32
}

/// The stat words git records for the file at `item.path` in `work`.
fn lstat_words(work: &Path, item: &TreeItem) -> IndexStat {
    let path = work.join(std::ffi::OsStr::from_bytes(&item.path));
    let meta = std::fs::symlink_metadata(&path).unwrap();
    let fields = StatFields {
        ino: meta.ino(),
        mode: meta.mode(),
        size: meta.size(),
        mtime_sec: meta.mtime(),
        ctime_sec: meta.ctime(),
        uid: meta.uid(),
        gid: meta.gid(),
    };
    let mut words = fields.index_stat();
    // Outside the stat contract a file system reports real nanoseconds and
    // a real device number, and git stores them.
    words.ctime_nsec = u32::try_from(meta.ctime_nsec()).unwrap();
    words.mtime_nsec = u32::try_from(meta.mtime_nsec()).unwrap();
    words.dev = low32(meta.dev());
    words
}

/// Files of several kinds in nested directories.
fn fixture(repo: &Repo) -> Oid {
    let script = repo.blob(b"#!/bin/sh\necho run\n");
    let target = repo.blob(b"src/main.rs");
    let empty = repo.blob(b"");
    let mut files = vec![
        (Mode::Regular, repo.blob(b"# readme\n"), b"README.md".to_vec()),
        (Mode::Regular, empty, b"empty".to_vec()),
        (Mode::Executable, script, b"bin/run.sh".to_vec()),
        (Mode::Symlink, target, b"main-link".to_vec()),
        (Mode::Regular, repo.blob(b"fn main() {}\n"), b"src/main.rs".to_vec()),
        (Mode::Symlink, target, b"src/deep/er/link".to_vec()),
    ];
    for number in 0..200 {
        let content = format!("module {number}\n").repeat(number + 1);
        let path = format!("src/modules/group-{}/mod-{number:03}.rs", number % 9);
        files.push((Mode::Regular, repo.blob(content.as_bytes()), path.into_bytes()));
    }
    repo.commit(&files)
}

/// Checks the commit out with stock git and lets git settle its index.
fn checkout(repo: &Repo, commit: &Oid, settings: &[(&str, &str)]) -> Vec<TreeItem> {
    for (key, value) in settings {
        repo.git(&["config", key, value], b"");
    }
    repo.git(&["reset", "--quiet", "--hard", &commit.to_string()], b"");
    let items = repo.ls_tree(commit);

    touch_into_the_past(repo, &items);

    repo.git(&["update-index", "--refresh"], b"");
    assert_eq!(repo.git_text(&["status", "--porcelain"], b""), "");
    items
}

/// The value of a trace2 `data` event of `git status`, as a number.
fn trace_counter(trace: &str, key: &str) -> u64 {
    let needle = format!("\"key\":\"{key}\",\"value\":\"");
    let at = trace.find(&needle).unwrap_or_else(|| panic!("no {key} in the trace:\n{trace}"));
    let digits: String =
        trace[at + needle.len()..].chars().take_while(char::is_ascii_digit).collect();
    digits.parse().unwrap()
}

/// Runs `git status` on the work tree and returns (porcelain output,
/// number of entries git called lstat for, number whose content it read).
fn status_counters(repo: &Repo) -> (String, u64, u64) {
    let trace_file = repo.scratch("trace2.json");
    let _ = std::fs::remove_file(&trace_file);
    // Without optional locks git does not rewrite the index, so the file
    // under test is still the native one afterwards.
    let env = [("GIT_TRACE2_EVENT", trace_file.as_path()), ("GIT_OPTIONAL_LOCKS", Path::new("0"))];
    let output =
        repo.git_env(&env, &["-c", "core.preloadIndex=false", "status", "--porcelain"], b"");
    let trace = std::fs::read_to_string(&trace_file).unwrap();
    (
        String::from_utf8(output).unwrap(),
        trace_counter(&trace, "refresh/sum_lstat"),
        trace_counter(&trace, "refresh/sum_scan"),
    )
}

/// Checks a commit out with stock git under `settings` and compares
/// every field of every entry of git's index with the words made from
/// `lstat`. With `native`, the trailer of a format the writer writes, it
/// also compares the native index with git's file byte for byte and has
/// stock git use the native index.
fn compare_with_checkout(label: &str, settings: &[(&str, &str)], native: Option<Trailer>) {
    let repo = Repo::init(label);
    let commit = fixture(&repo);
    let items = checkout(&repo, &commit, settings);
    let work = repo.work();

    let git_bytes = std::fs::read(repo.index_path()).unwrap();
    let git = Index::parse(&git_bytes).unwrap();

    // Field by field first, so that a failure names the entry and field.
    let git_entries = entries_of(&git);
    let files: Vec<&TreeItem> = items.iter().filter(|item| item.mode != Mode::Tree).collect();
    assert_eq!(git_entries.len(), 206);
    assert_eq!(files.len(), git_entries.len());
    for (git, item) in git_entries.iter().zip(&files) {
        assert_eq!(
            (&git.path, git.mode, git.oid, git.stat, git.flags),
            (&item.path, item.mode, item.oid, lstat_words(&work, item), EntryFlags::default()),
            "entry {}",
            hr_index::Escaped(&git.path)
        );
    }
    // The test must not pass on zeros: git stored real values.
    let sample = &git_entries[0].stat;
    assert_eq!(sample.mtime_sec, PAST_MTIME, "the touched time");
    assert!(sample.ctime_sec > 1_700_000_000 && sample.ino != 0 && sample.size != 0, "{sample:?}");
    assert!(git_entries.iter().any(|entry| entry.stat.ctime_nsec != 0), "nanoseconds are stored");
    assert!(git_entries.iter().all(|entry| entry.stat.dev != 0), "st_dev is stored");

    let Some(trailer) = native else {
        return;
    };
    // Then the whole file, cache-tree and trailer included.
    let native_bytes = write_native(
        &repo.root_tree(&commit),
        &items,
        |item| lstat_words(&work, item),
        &Tail::plain(trailer),
    );
    assert_same_bytes(&native_bytes, &git_bytes, label);
    assert_same_bytes(&rewrite(&git), &git_bytes, &format!("rewrite of {label}"));

    // Stock git on the native index: clean, every entry checked by lstat
    // alone, no content read.
    std::fs::write(repo.index_path(), &native_bytes).unwrap();
    assert_eq!(status_counters(&repo), (String::new(), 206, 0), "{label}: native index");

    // Check the checker: with one stat word off by one git must read
    // exactly that file, and still call the work tree clean.
    let victim = b"src/main.rs";
    let skewed = write_native(
        &repo.root_tree(&commit),
        &items,
        |item| {
            let mut words = lstat_words(&work, item);
            if item.path == victim {
                words.ino ^= 1;
            }
            words
        },
        &Tail::plain(trailer),
    );
    std::fs::write(repo.index_path(), &skewed).unwrap();
    assert_eq!(status_counters(&repo), (String::new(), 206, 1), "{label}: one inode off");
}

#[test]
fn version_4_without_hash_equals_git_after_checkout() {
    compare_with_checkout(
        "stat-v4",
        &[("index.version", "4"), ("index.skipHash", "true")],
        Some(Trailer::Zero),
    );
}

#[test]
fn version_4_with_hash_equals_git_after_checkout() {
    compare_with_checkout(
        "stat-v4-sha1",
        &[("index.version", "4"), ("index.skipHash", "false")],
        Some(Trailer::Sha1),
    );
}

/// Git's default format. The writer does not write it; the reader must
/// find the stat words git stored in it.
#[test]
fn the_reader_finds_the_stat_words_of_a_version_2_checkout() {
    compare_with_checkout("stat-v2", &[("index.version", "2")], None);
}
