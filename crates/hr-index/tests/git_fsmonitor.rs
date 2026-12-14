//! The fsmonitor extension against stock git.
//!
//! A native index with a token and every entry marked valid, except the
//! gitlinks, which git never marks valid, must be accepted by git as it
//! is: git asks the `core.fsmonitor` hook once, with that token, and looks
//! at no file the hook did not name and at no other entry but the
//! gitlinks. After git itself rewrites the index, the reader must still
//! understand all of it.

// Test helpers outside `#[test]` functions may unwrap too: any failure here
// is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::{MetadataExt, PermissionsExt};
use std::path::Path;

use hr_core::{IndexStat, Mode, Oid, StatFields};
use hr_index::{Checksum, Index, Tail, Trailer, Version};

use common::{
    Repo, TreeItem, assert_same_bytes, cache_tree_of, entries_of, touch_into_the_past, write_native,
};

const TOKEN: &[u8] = b"hr1:test-worktree:0:0";
const FILES: u64 = 150;

/// The stat words of the stat contract for a real file: seconds, inode,
/// owner and size from `lstat`, nanoseconds and device zero.
fn lstat_words(work: &Path, item: &TreeItem) -> IndexStat {
    let meta =
        std::fs::symlink_metadata(work.join(std::ffi::OsStr::from_bytes(&item.path))).unwrap();
    StatFields {
        ino: meta.ino(),
        mode: meta.mode(),
        size: meta.size(),
        mtime_sec: meta.mtime(),
        ctime_sec: meta.ctime(),
        uid: meta.uid(),
        gid: meta.gid(),
    }
    .index_stat()
}

/// Configures a `core.fsmonitor` hook (protocol version 2) that logs its
/// arguments and prints the content of an answer file.
fn install_hook(repo: &Repo) {
    let hook = repo.scratch("fsmonitor-hook");
    let script = format!(
        "#!/bin/sh\nprintf '%s %s\\n' \"$1\" \"$2\" >> '{}'\ncat '{}'\n",
        repo.scratch("hook.log").display(),
        repo.scratch("hook.answer").display()
    );
    std::fs::write(&hook, script).unwrap();
    std::fs::set_permissions(&hook, std::fs::Permissions::from_mode(0o755)).unwrap();
    repo.git(&["config", "core.fsmonitor", hook.to_str().unwrap()], b"");
    repo.git(&["config", "core.fsmonitorHookVersion", "2"], b"");
}

/// A repository with a checkout of 150 files and a `core.fsmonitor` hook
/// that logs its arguments and prints the content of an answer file.
struct Fixture {
    repo: Repo,
    commit: Oid,
    items: Vec<TreeItem>,
}

impl Fixture {
    fn new(label: &str) -> Fixture {
        let repo = Repo::init(label);
        let mut files = Vec::new();
        for number in 0..FILES {
            let content = format!("file {number}\n");
            let path = format!("dir-{}/sub-{}/file-{number:03}.txt", number % 5, number % 3);
            files.push((Mode::Regular, repo.blob(content.as_bytes()), path.into_bytes()));
        }
        let commit = repo.commit(&files);
        repo.git(&["config", "index.version", "4"], b"");
        repo.git(&["config", "index.skipHash", "true"], b"");
        repo.git(&["reset", "--quiet", "--hard", &commit.to_string()], b"");

        install_hook(&repo);

        let items = repo.ls_tree(&commit);
        touch_into_the_past(&repo, &items);
        Fixture { repo, commit, items }
    }

    /// What the hook will print: a new token and the paths that changed.
    fn answer(&self, token: &str, paths: &[&str]) {
        let mut answer = format!("{token}\0");
        for path in paths {
            answer.push_str(path);
            answer.push('\0');
        }
        std::fs::write(self.repo.scratch("hook.answer"), answer).unwrap();
    }

    /// The hook's log since the last call of this function: one line per
    /// run, protocol version and the token git passed.
    fn hook_calls(&self) -> Vec<String> {
        let log = self.repo.scratch("hook.log");
        let text = std::fs::read_to_string(&log).unwrap_or_default();
        let _ = std::fs::remove_file(&log);
        text.lines().map(str::to_owned).collect()
    }

    /// Installs the native index: stat words of the checkout, the token,
    /// every entry valid.
    fn install_native_index(&self) -> Vec<u8> {
        let work = self.repo.work();
        let tail = Tail { fsmonitor_token: Some(TOKEN), ..Tail::plain(Trailer::Zero) };
        let bytes = write_native(
            &self.repo.root_tree(&self.commit),
            &self.items,
            |item| lstat_words(&work, item),
            &tail,
        );
        std::fs::write(self.repo.index_path(), &bytes).unwrap();
        bytes
    }

    /// Runs git with a trace2 event file and returns its output and the
    /// number of entries it called lstat for while refreshing the index.
    fn traced(&self, extra_env: &[(&str, &Path)], args: &[&str]) -> (String, u64) {
        let trace_file = self.repo.scratch("trace2.json");
        let _ = std::fs::remove_file(&trace_file);
        let mut env = vec![("GIT_TRACE2_EVENT", trace_file.as_path())];
        env.extend_from_slice(extra_env);
        let output = self.repo.git_env(&env, args, b"");
        let trace = std::fs::read_to_string(&trace_file).unwrap();
        let needle = "\"key\":\"refresh/sum_lstat\",\"value\":\"";
        let at = trace.find(needle).unwrap_or_else(|| panic!("no lstat count in:\n{trace}"));
        let digits: String =
            trace[at + needle.len()..].chars().take_while(char::is_ascii_digit).collect();
        (String::from_utf8(output).unwrap(), digits.parse().unwrap())
    }
}

#[test]
fn git_trusts_a_native_index_with_every_entry_valid() {
    let fixture = Fixture::new("fsmn-clean");
    let repo = &fixture.repo;
    let native = fixture.install_native_index();
    fixture.answer("token-after-status", &[]);

    // Clean, the hook asked exactly once with the native token, and not
    // one lstat on a tracked file.
    let (status, lstats) = fixture.traced(&[], &["status", "--porcelain"]);
    assert_eq!(status, "");
    assert_eq!(lstats, 0, "git must not look at any tracked file");
    assert_eq!(fixture.hook_calls(), [format!("2 {}", String::from_utf8_lossy(TOKEN))]);
    // Git found nothing to change in the file it was given.
    assert_eq!(std::fs::read(repo.index_path()).unwrap(), native, "git rewrote the native index");

    // Git's own view of the extension: every entry "fsmonitor valid"
    // (a lower-case tag in `ls-files -f`).
    let listing = repo.git_text(&["ls-files", "-f"], b"");
    assert_eq!(listing.lines().count() as u64, FILES);
    assert!(listing.lines().all(|line| line.starts_with("h ")), "{listing}");
    fixture.hook_calls();

    // The cache-tree is trusted too: the tree git writes from this index
    // is the commit's, and the index equals HEAD. On a copy, because
    // write-tree may rewrite the index it reads.
    let copy = repo.scratch("index-copy");
    std::fs::write(&copy, &native).unwrap();
    let env = [("GIT_INDEX_FILE", copy.as_path())];
    let tree = String::from_utf8(repo.git_env(&env, &["write-tree"], b"")).unwrap();
    assert_eq!(tree.trim_end(), repo.root_tree(&fixture.commit).to_string());
    repo.git_env(&env, &["diff-index", "--cached", "--quiet", "HEAD"], b"");
    fixture.hook_calls();

    // Make git write the index itself, with the hook handing back the
    // same token: git's file must be the native file, extension included.
    fixture.answer(std::str::from_utf8(TOKEN).unwrap(), &[]);
    repo.git(&["update-index", "--force-write"], b"");
    assert_same_bytes(&native, &std::fs::read(repo.index_path()).unwrap(), "after --force-write");
    assert_eq!(fixture.hook_calls(), [format!("2 {}", String::from_utf8_lossy(TOKEN))]);

    // Check the checker: without the hook the same command does call
    // lstat for every entry, so a zero above means something.
    let no_locks = [("GIT_OPTIONAL_LOCKS", Path::new("0"))];
    let (status, lstats) = fixture.traced(
        &no_locks,
        &["-c", "core.fsmonitor=false", "-c", "core.preloadIndex=false", "status", "--porcelain"],
    );
    assert_eq!(status, "");
    assert_eq!(lstats, FILES);
    assert_eq!(fixture.hook_calls(), Vec::<String>::new());
}

#[test]
fn the_reader_understands_what_git_writes_next() {
    let fixture = Fixture::new("fsmn-rewrite");
    let repo = &fixture.repo;
    fixture.install_native_index();

    // The agent edits one file and the hook reports it.
    let edited = "dir-2/sub-1/file-007.txt";
    std::fs::write(repo.work().join(edited), b"edited content, longer than before\n").unwrap();
    fixture.answer("token-2", &[edited]);
    let (status, lstats) = fixture.traced(&[], &["status", "--porcelain"]);
    assert_eq!(status, format!(" M {edited}\n"));
    assert_eq!(lstats, 1, "only the reported path is looked at");

    // git add rewrites the index.
    fixture.answer("token-3", &[edited]);
    repo.git(&["add", edited], b"");
    let bytes = std::fs::read(repo.index_path()).unwrap();
    let index = Index::parse(&bytes).unwrap();
    assert_eq!(index.version(), Version::V4);
    assert_eq!(index.checksum(), Checksum::Skipped);
    assert_eq!(u64::from(index.entry_count()), FILES);

    // Entries: only the edited one changed, to the new blob and the
    // file's real stat data.
    let entries = entries_of(&index);
    let position = entries.iter().position(|entry| entry.path == edited.as_bytes()).unwrap();
    let new_blob: Oid = repo.git_text(&["hash-object", edited], b"").parse().unwrap();
    for (at, (entry, item)) in entries.iter().zip(&fixture.items_without_trees()).enumerate() {
        assert_eq!(entry.path, item.path);
        let words = lstat_words(&repo.work(), item);
        if at == position {
            assert_eq!(entry.oid, new_blob);
            assert_eq!(
                (entry.stat.mtime_sec, entry.stat.ino, entry.stat.size),
                (words.mtime_sec, words.ino, words.size)
            );
        } else {
            assert_eq!((entry.oid, entry.stat), (item.oid, words), "{at}");
        }
    }

    // The token's place in the file git wrote, as a template finds it:
    // the offset of the extension's payload and the fixed offset in it.
    let fsmn = index.extensions().find(|ext| ext.signature == *b"FSMN").unwrap();
    let token_at = fsmn.offset + hr_index::Fsmonitor::TOKEN_OFFSET;
    assert_eq!(&bytes[token_at..token_at + 7], b"token-3");

    // Fsmonitor: the extension survived git's rewrite.
    let fsmonitor = index.fsmonitor().expect("git dropped the fsmonitor extension");
    let token = String::from_utf8_lossy(fsmonitor.token).into_owned();
    // Git stored the token the hook printed while `git add` ran, and
    // marks the entry it just replaced as one to check itself.
    assert_eq!(token, "token-3");
    let dirty: Vec<u64> = fsmonitor.dirty.iter().collect();
    assert_eq!(dirty, [position as u64]);
    // And the reader agrees with git's own listing of the valid bits.
    let listing = repo.git_text(&["ls-files", "-f"], b"");
    let dirty_in_git: Vec<u64> = (0u64..)
        .zip(listing.lines())
        .filter(|(_, line)| line.starts_with("H "))
        .map(|(at, _)| at)
        .collect();
    assert_eq!(dirty, dirty_in_git);

    // Cache-tree: coherent with the entries; the directories above the
    // edited file are invalidated, every other record is untouched.
    index.check_cache_tree().unwrap();
    let before: Vec<(Vec<u8>, Oid)> =
        std::iter::once((Vec::new(), repo.root_tree(&fixture.commit)))
            .chain(
                fixture
                    .items
                    .iter()
                    .filter(|item| item.mode == Mode::Tree)
                    .map(|item| (item.path.clone(), item.oid)),
            )
            .collect();
    let after = cache_tree_of(&index);
    assert_eq!(after.len(), before.len());
    for (path, tree) in after {
        let invalidated = [&b""[..], b"dir-2", b"dir-2/sub-1"].contains(&path.as_slice());
        let recorded = before.iter().find(|(known, _)| *known == path).map(|(_, oid)| *oid);
        match tree {
            None => assert!(invalidated, "{} was invalidated", hr_index::Escaped(&path)),
            Some((_, oid)) => {
                assert!(!invalidated, "{} is still valid", hr_index::Escaped(&path));
                assert_eq!(Some(oid), recorded);
            }
        }
    }

    assert_eq!(repo.git_text(&["status", "--porcelain"], b""), format!("M  {edited}"));
}

/// The reader's view of the valid bits against git's, for bit patterns
/// that make git's bitmap writer use runs, literal words and both.
#[test]
fn dirty_bits_written_by_git_are_read_back() {
    let fixture = Fixture::new("fsmn-bits");
    let repo = &fixture.repo;
    fixture.install_native_index();
    fixture.answer("token-bits", &[]);
    let paths: Vec<String> = fixture
        .items_without_trees()
        .iter()
        .map(|item| String::from_utf8(item.path.clone()).unwrap())
        .collect();

    // Sets of entry positions to mark "not valid".
    let patterns: [Vec<usize>; 5] = [
        vec![0],
        vec![149],
        (0..128).collect(),
        (64..150).collect(),
        (0..150).filter(|at| at % 7 == 3 || (70..=133).contains(at)).collect(),
    ];
    for pattern in patterns {
        let mut args = vec!["update-index", "--fsmonitor-valid"];
        args.extend(paths.iter().map(String::as_str));
        repo.git(&args, b"");
        let mut args = vec!["update-index", "--no-fsmonitor-valid"];
        args.extend(pattern.iter().map(|&at| paths[at].as_str()));
        repo.git(&args, b"");

        let bytes = std::fs::read(repo.index_path()).unwrap();
        let index = Index::parse(&bytes).unwrap();
        let fsmonitor = index.fsmonitor().unwrap();
        let dirty: Vec<usize> =
            fsmonitor.dirty.iter().map(|at| usize::try_from(at).unwrap()).collect();
        assert_eq!(dirty, pattern);
        assert_eq!(fsmonitor.all_valid(), pattern.is_empty());
        index.check_cache_tree().unwrap();
    }
}

/// Stock git never trusts the fsmonitor hook for a gitlink: it leaves the
/// "valid" flag off such an entry whatever the hook says, and its bitmap
/// of entries to check itself has every gitlink in it. The native index
/// must say the same, bit for bit, in every shape git's bitmap writer
/// has: literal words, words of ones, runs of both and gaps.
#[test]
fn gitlinks_are_entries_git_checks_itself() {
    let repo = Repo::init("fsmn-gitlinks");
    repo.git(&["config", "index.version", "4"], b"");
    repo.git(&["config", "index.skipHash", "true"], b"");
    install_hook(&repo);
    let token = std::str::from_utf8(TOKEN).unwrap();
    std::fs::write(repo.scratch("hook.answer"), format!("{token}\0")).unwrap();
    let blob = repo.blob(b"content\n");
    let submodule: Oid = "1234567890123456789012345678901234567890".parse().unwrap();

    // Entry count, and the positions of the gitlinks among the entries.
    let patterns: [(usize, Vec<usize>); 10] = [
        (5, vec![]),
        (7, vec![6]),
        (7, vec![0]),
        (64, (0..64).collect()),
        (70, (0..70).collect()),
        (130, (0..128).collect()),
        (200, vec![0, 199]),
        (200, vec![199]),
        (200, (0..200).filter(|at| at % 7 == 3 || (64..128).contains(at)).collect()),
        (300, (130..=140).chain(192..300).collect()),
    ];
    for (count, gitlinks) in patterns {
        let files: Vec<(Mode, Oid, Vec<u8>)> = (0..count)
            .map(|at| {
                let path = format!("dir/entry-{at:03}").into_bytes();
                if gitlinks.contains(&at) {
                    (Mode::Gitlink, submodule, path)
                } else {
                    (Mode::Regular, blob, path)
                }
            })
            .collect();
        let commit = repo.commit(&files);
        let tail = Tail { fsmonitor_token: Some(TOKEN), ..Tail::plain(Trailer::Zero) };
        let native = write_native(
            &repo.root_tree(&commit),
            &repo.ls_tree(&commit),
            |_| hr_index::ZERO_STAT,
            &tail,
        );
        let what = format!("{count} entries, gitlinks at {gitlinks:?}");

        // The reader's view of the native file.
        let index = Index::parse(&native).unwrap();
        let dirty: Vec<usize> = index
            .fsmonitor()
            .unwrap()
            .dirty
            .iter()
            .map(|at| usize::try_from(at).unwrap())
            .collect();
        assert_eq!(dirty, gitlinks, "{what}: the reader");

        // Git's view of it: an upper-case tag is "not valid".
        std::fs::write(repo.index_path(), &native).unwrap();
        let listing = repo.git_text(&["ls-files", "-f"], b"");
        let not_valid: Vec<usize> = listing
            .lines()
            .enumerate()
            .filter(|(_, line)| line.starts_with("H "))
            .map(|(at, _)| at)
            .collect();
        assert_eq!(listing.lines().count(), count, "{what}");
        assert_eq!(not_valid, gitlinks, "{what}: git ls-files -f");

        // And the file git writes from it is the native file.
        repo.git(&["update-index", "--force-write"], b"");
        let git = std::fs::read(repo.index_path()).unwrap();
        assert_same_bytes(&native, &git, &what);
    }
}

impl Fixture {
    fn items_without_trees(&self) -> Vec<TreeItem> {
        self.items.iter().filter(|item| item.mode != Mode::Tree).cloned().collect()
    }
}
