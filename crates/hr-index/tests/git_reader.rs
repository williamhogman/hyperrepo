//! The reader against index files stock git writes in states the native
//! writer never produces: flags, conflict stages, invalidated cache-tree
//! records, extensions it keeps as opaque bytes, and the formats it
//! refuses. Each test pins one line of the table in `README.md`.

// Test helpers outside `#[test]` functions may unwrap too: any failure here
// is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use hr_core::{Mode, Oid};
use hr_index::{
    Checksum, EntryError, EntryFlags, ExtensionError, Index, OffsetTableError, ReadError, Tail,
    Trailer, Version, ZERO_STAT,
};

use common::{
    Repo, assert_same_bytes, cache_tree_of, entries_of, touch_into_the_past, write_native,
};

/// A repository with three committed files, checked out.
fn checked_out(label: &str, settings: &[(&str, &str)]) -> (Repo, Oid) {
    let repo = Repo::init(label);
    for (key, value) in settings {
        repo.git(&["config", key, value], b"");
    }
    let files = [
        (Mode::Regular, repo.blob(b"one\n"), b"a.txt".to_vec()),
        (Mode::Regular, repo.blob(b"two\n"), b"dir/b.txt".to_vec()),
        (Mode::Executable, repo.blob(b"three\n"), b"dir/sub/c.sh".to_vec()),
    ];
    let commit = repo.commit(&files);
    repo.git(&["reset", "--quiet", "--hard", &commit.to_string()], b"");
    touch_into_the_past(&repo, &repo.ls_tree(&commit));
    repo.git(&["update-index", "--refresh"], b"");
    (repo, commit)
}

fn index_bytes(repo: &Repo) -> Vec<u8> {
    std::fs::read(repo.index_path()).unwrap()
}

fn flags_of(bytes: &[u8]) -> Vec<(String, EntryFlags)> {
    let index = Index::parse(bytes).unwrap();
    entries_of(&index)
        .into_iter()
        .map(|entry| (String::from_utf8(entry.path).unwrap(), entry.flags))
        .collect()
}

fn signatures(bytes: &[u8]) -> Vec<String> {
    Index::parse(bytes)
        .unwrap()
        .extensions()
        .map(|extension| String::from_utf8_lossy(&extension.signature).into_owned())
        .collect()
}

const NO_FLAGS: EntryFlags =
    EntryFlags { assume_valid: false, stage: 0, skip_worktree: false, intent_to_add: false };

/// `git add -N` and `--skip-worktree` need the extended flags word: git
/// moves a version 2 index to version 3 and keeps a version 4 index.
#[test]
fn extended_flags_in_version_3_and_4() {
    for (settings, version) in
        [(&[][..], Version::V3), (&[("index.version", "4")][..], Version::V4)]
    {
        let (repo, _) = checked_out("flags", settings);
        std::fs::write(repo.work().join("new.txt"), b"new\n").unwrap();
        repo.git(&["add", "-N", "new.txt"], b"");
        repo.git(&["update-index", "--skip-worktree", "dir/b.txt"], b"");
        repo.git(&["update-index", "--assume-unchanged", "a.txt"], b"");

        let bytes = index_bytes(&repo);
        assert_eq!(Index::parse(&bytes).unwrap().version(), version);
        assert_eq!(
            flags_of(&bytes),
            [
                ("a.txt".to_owned(), EntryFlags { assume_valid: true, ..NO_FLAGS }),
                ("dir/b.txt".to_owned(), EntryFlags { skip_worktree: true, ..NO_FLAGS }),
                ("dir/sub/c.sh".to_owned(), NO_FLAGS),
                ("new.txt".to_owned(), EntryFlags { intent_to_add: true, ..NO_FLAGS }),
            ]
        );
        Index::parse(&bytes).unwrap().check_cache_tree().unwrap();
    }
}

/// A conflict: three stages of one path, a cache-tree invalidated up to
/// the root, and after `git add` the resolve-undo extension, which the
/// reader keeps as opaque bytes.
#[test]
fn conflict_stages_and_resolve_undo() {
    let (repo, _) = checked_out("conflict", &[]);
    let base = repo.blob(b"base\n");
    let ours = repo.blob(b"ours\n");
    let theirs = repo.blob(b"theirs\n");
    let stages = format!(
        "0 {zero}\tdir/b.txt\n100644 {base} 1\tdir/b.txt\n100644 {ours} 2\tdir/b.txt\n100644 {theirs} 3\tdir/b.txt\n",
        zero = "0".repeat(40)
    );
    repo.git(&["update-index", "--index-info"], stages.as_bytes());

    let bytes = index_bytes(&repo);
    let index = Index::parse(&bytes).unwrap();
    let staged: Vec<(String, u8, Oid)> = entries_of(&index)
        .into_iter()
        .map(|entry| (String::from_utf8(entry.path).unwrap(), entry.flags.stage, entry.oid))
        .collect();
    assert_eq!(staged.len(), 5);
    assert_eq!(staged[0].0, "a.txt");
    assert_eq!(
        staged[1..4],
        [
            ("dir/b.txt".to_owned(), 1, base),
            ("dir/b.txt".to_owned(), 2, ours),
            ("dir/b.txt".to_owned(), 3, theirs),
        ]
    );
    // The records above the conflicted path are invalidated, the one
    // beside it is not.
    let tree: Vec<(String, bool)> = cache_tree_of(&index)
        .into_iter()
        .map(|(path, tree)| (String::from_utf8(path).unwrap(), tree.is_some()))
        .collect();
    assert_eq!(
        tree,
        [(String::new(), false), ("dir".to_owned(), false), ("dir/sub".to_owned(), true)]
    );
    index.check_cache_tree().unwrap();

    std::fs::write(repo.work().join("dir/b.txt"), b"resolved\n").unwrap();
    repo.git(&["add", "dir/b.txt"], b"");
    let bytes = index_bytes(&repo);
    assert_eq!(signatures(&bytes), ["TREE", "REUC"]);
    assert_eq!(flags_of(&bytes).len(), 3);
    Index::parse(&bytes).unwrap().check_cache_tree().unwrap();
}

/// The untracked cache: opaque to the reader, which says where it lies.
/// Taking the extension out of git's file at that place leaves the native
/// index, byte for byte: the reader accounted for every byte around an
/// extension it does not look into. A baked template is the file stock
/// git wrote, taken whole, and patched at such a place.
#[test]
fn untracked_cache_is_kept_as_opaque_bytes() {
    let (repo, commit) =
        checked_out("untracked", &[("index.version", "4"), ("index.skipHash", "true")]);
    std::fs::write(repo.work().join("untracked.txt"), b"u\n").unwrap();
    repo.git(&["update-index", "--untracked-cache"], b"");
    assert_eq!(repo.git_text(&["status", "--porcelain"], b""), "?? untracked.txt");

    let bytes = index_bytes(&repo);
    let index = Index::parse(&bytes).unwrap();
    assert_eq!(signatures(&bytes), ["TREE", "UNTR"]);
    assert_eq!(index.checksum(), Checksum::Skipped);
    let untracked = index.extensions().find(|extension| &extension.signature == b"UNTR").unwrap();
    // The cache names the directory it was made for.
    let location = format!("Location {}", repo.work().display());
    assert!(
        untracked.data.windows(location.len()).any(|window| window == location.as_bytes()),
        "no {location:?} in the extension"
    );
    let start = untracked.offset - 8;
    let end = untracked.offset + untracked.data.len();
    assert_eq!(&bytes[start..start + 4], b"UNTR");
    assert_eq!(end + 20, bytes.len(), "the cache is the last extension");
    let without = [&bytes[..start], &bytes[end..]].concat();
    let stats: std::collections::HashMap<_, _> =
        entries_of(&index).into_iter().map(|entry| (entry.path, entry.stat)).collect();
    let native = write_native(
        &repo.root_tree(&commit),
        &repo.ls_tree(&commit),
        |item| stats[&item.path],
        &Tail::plain(Trailer::Zero),
    );
    assert_same_bytes(&native, &without, "git's index without its untracked cache");
}

/// With `index.threads` set to something other than 1, git writes its
/// entries in blocks, lists the blocks in the `IEOT` extension, and starts
/// the path compression of version 4 again at every block: the first path
/// of a block is written in full. The same entries then take more bytes
/// than in the native index, so an index stock git wrote over a native one
/// does not have its extensions where the native one had them. The reader
/// reads the blocks as what they are, one run of entries, and checks the
/// table against them.
#[test]
fn index_threads_move_the_end_of_the_entries() {
    let repo = Repo::init("threads");
    let blob = repo.blob(b"content\n");
    let files: Vec<(Mode, Oid, Vec<u8>)> = (0..150)
        .map(|number| {
            let path = format!("dir-{}/sub-{}/file-{number:03}.txt", number % 5, number % 3);
            (Mode::Regular, blob, path.into_bytes())
        })
        .collect();
    let commit = repo.commit(&files);
    let native = write_native(
        &repo.root_tree(&commit),
        &repo.ls_tree(&commit),
        |_| ZERO_STAT,
        &Tail::plain(Trailer::Zero),
    );
    let native_index = Index::parse(&native).unwrap();
    // Where the entries end: eight bytes of header before the first payload.
    let entries_end = |index: &Index<'_>| index.extensions().next().unwrap().offset - 8;

    for (threads, blocks) in
        [("index.threads=1", false), ("index.threads=2", true), ("index.threads=8", true)]
    {
        let git = repo.read_tree(&commit, &["index.version=4", "index.skipHash=true", threads]);
        let index = Index::parse(&git).unwrap();
        assert_eq!(entries_of(&index), entries_of(&native_index), "{threads}");
        index.check_cache_tree().unwrap();
        assert_eq!(signatures(&git).contains(&"IEOT".to_owned()), blocks, "{threads}");
        if blocks {
            assert!(entries_end(&index) > entries_end(&native_index), "{threads}");
        } else {
            assert_same_bytes(&native, &git, threads);
        }
    }
}

/// What stock git lists from an index file with the given setting, or
/// `None` if it fails.
fn listing(repo: &Repo, bytes: &[u8], setting: &str) -> Option<Vec<String>> {
    let file = repo.scratch("listed-index");
    std::fs::write(&file, bytes).unwrap();
    let output =
        repo.git_output(&[("GIT_INDEX_FILE", file.as_path())], &["-c", setting, "ls-files"], b"");
    std::fs::remove_file(&file).unwrap();
    output
        .status
        .success()
        .then(|| String::from_utf8_lossy(&output.stdout).lines().map(str::to_owned).collect())
}

/// Stock git with `index.threads` of 3 or more reads the entries from
/// the offsets the entry offset table gives, each block with no path
/// before it, and does not compare the result with anything. A table
/// that does not fit the entries makes it list other entries or fail. The
/// reader goes through the entries one after the other, so it must refuse
/// such a table: a file it accepts is one whose entries git reads as it
/// does. Two tables that do not fit: one with a block moved, and git's
/// own table on entries that were not written in blocks.
#[test]
fn an_offset_table_that_does_not_fit_the_entries_is_refused() {
    let repo = Repo::init("ieot");
    let blob = repo.blob(b"content\n");
    let paths: Vec<String> = (0..8).map(|number| format!("dir/file-{number}")).collect();
    let files: Vec<(Mode, Oid, Vec<u8>)> =
        paths.iter().map(|path| (Mode::Regular, blob, path.clone().into_bytes())).collect();
    let commit = repo.commit(&files);
    let settings = ["index.version=4", "index.skipHash=true", "index.threads=2"];
    let git = repo.read_tree(&commit, &settings);

    // Git's own file: the reader and git, with and without threads, list
    // the same entries.
    let index = Index::parse(&git).unwrap();
    let read: Vec<String> = entries_of(&index)
        .into_iter()
        .map(|entry| String::from_utf8(entry.path).unwrap())
        .collect();
    assert_eq!(read, paths);
    assert_eq!(signatures(&git), ["IEOT", "TREE", "EOIE"]);
    let table = index.extensions().find(|extension| &extension.signature == b"IEOT").unwrap();
    assert_eq!(table.data.len(), 4 + 2 * 8, "a version and two blocks");
    for threads in ["index.threads=1", "index.threads=3"] {
        assert_eq!(listing(&repo, &git, threads), Some(paths.clone()), "{threads}");
    }

    // The second block moved to where the first starts. The file has no
    // checksum, and the end-of-index-entries extension hashes only the
    // headers of the extensions, so nothing else changes.
    let mut moved = git.clone();
    let first = table.offset + 4;
    let offset_of = |block: usize| {
        let at = first + 8 * block;
        usize::try_from(u32::from_be_bytes(git[at..at + 4].try_into().unwrap())).unwrap()
    };
    assert_eq!(offset_of(0), 12, "the first block starts after the header");
    moved.copy_within(first..first + 4, first + 8);
    assert_ne!(
        listing(&repo, &moved, "index.threads=3"),
        Some(paths.clone()),
        "git no longer reads the moved block as it stands: requalify"
    );
    assert_eq!(
        Index::parse(&moved),
        Err(ReadError::Extension {
            signature: *b"IEOT",
            source: OffsetTableError::Offset { block: 1, recorded: 12, actual: offset_of(1) }
                .into(),
        })
    );

    // Git's table on the native entries, which compress every path
    // against the one before: the second block then starts at an entry
    // that is not whole.
    let native = write_native(
        &repo.root_tree(&commit),
        &repo.ls_tree(&commit),
        |_| ZERO_STAT,
        &Tail::plain(Trailer::Zero),
    );
    let entries_end =
        |bytes: &[u8]| Index::parse(bytes).unwrap().extensions().next().unwrap().offset - 8;
    let (native_end, git_end) = (entries_end(&native), entries_end(&git));
    assert!(native_end < git_end);
    let mut spliced = [&native[..native_end], &git[git_end..]].concat();
    // The end-of-index-entries extension is last: its payload, 24 bytes
    // before the trailer, starts with the offset of the first extension.
    let offset_at = spliced.len() - 20 - 24;
    spliced[offset_at..offset_at + 4]
        .copy_from_slice(&u32::try_from(native_end).unwrap().to_be_bytes());
    for threads in ["index.threads=1", "index.threads=2"] {
        assert_eq!(listing(&repo, &spliced, threads), Some(paths.clone()), "{threads}");
    }
    assert_ne!(
        listing(&repo, &spliced, "index.threads=3"),
        Some(paths.clone()),
        "git no longer starts a block inside the compressed run: requalify"
    );
    assert_eq!(
        Index::parse(&spliced),
        Err(ReadError::Extension {
            signature: *b"IEOT",
            source: OffsetTableError::Prefix { block: 1 }.into(),
        })
    );
}

/// A split index has the mandatory `link` extension. Hyperrepo never
/// splits an index, and the reader refuses one.
#[test]
fn a_split_index_is_refused() {
    let (repo, _) = checked_out("split", &[]);
    repo.git(&["update-index", "--split-index"], b"");
    assert_eq!(
        Index::parse(&index_bytes(&repo)),
        Err(ReadError::Extension { signature: *b"link", source: ExtensionError::Mandatory })
    );
}

/// A sparse index holds directory entries (mode 40000) and the mandatory
/// `sdir` extension. The reader refuses it at the first such entry.
#[test]
fn a_sparse_index_is_refused() {
    let (repo, _) = checked_out("sparse", &[]);
    repo.git(&["sparse-checkout", "init", "--cone", "--sparse-index"], b"");
    repo.git(&["sparse-checkout", "set", "nothing-here"], b"");
    let bytes = index_bytes(&repo);
    assert!(bytes.windows(4).any(|window| window == b"sdir"), "git wrote no sparse index");
    assert_eq!(
        Index::parse(&bytes),
        Err(ReadError::Entry { index: 1, source: EntryError::Mode { raw: 0o040_000 } })
    );
}

/// A SHA-256 repository writes 32-byte object ids into the same file
/// format with the same version numbers. Nothing in the file says so; the
/// reader fails on the checksum.
#[test]
fn a_sha256_index_is_refused() {
    let repo = Repo::init("sha256");
    repo.git(&["init", "--quiet", "--object-format=sha256", "inner"], b"");
    let inner = repo.work().join("inner");
    std::fs::write(inner.join("file"), b"content\n").unwrap();
    repo.git(&["-C", "inner", "add", "file"], b"");
    let bytes = std::fs::read(inner.join(".git/index")).unwrap();
    assert_eq!(Index::parse(&bytes), Err(ReadError::Checksum));
}

/// Git checks the path of an entry and never the name of a directory
/// without entries. For a commit that holds an empty tree, `git read-tree`
/// and `git reset --hard` write a cache-tree record of the tree's name,
/// whatever the name is: also `.git`, `.` and `..`, which no entry can
/// have in its path. Stock git reads that index, so the reader must: a
/// worktree's owner can bring its own index into this state.
#[test]
fn a_cache_tree_record_of_an_empty_tree_is_read_whatever_its_name() {
    let repo = Repo::init("empty-tree-names");
    let blob = repo.blob(b"content\n");
    // `-w`: the empty tree as an object of the repository, for `git fsck`.
    let empty: Oid =
        repo.git_text(&["hash-object", "-t", "tree", "-w", "--stdin"], b"").parse().unwrap();
    for name in ["empty", "git~1", ".git", ".GIT", ".", ".."] {
        let listing = format!("40000 tree {empty}\t{name}\0100644 blob {blob}\tfile\0");
        let root: Oid = repo.git_text(&["mktree", "-z"], listing.as_bytes()).parse().unwrap();
        let commit = repo.commit_tree(&root.to_string()).to_string();
        let expected_tree =
            [(Vec::new(), Some((1, root))), (name.as_bytes().to_vec(), Some((0, empty)))];
        let check = |bytes: &[u8], what: &str| {
            let index = Index::parse(bytes)
                .unwrap_or_else(|error| panic!("{name:?} after {what}: the reader says {error}"));
            let paths: Vec<Vec<u8>> =
                entries_of(&index).into_iter().map(|entry| entry.path).collect();
            assert_eq!(paths, [b"file".to_vec()], "{name:?} after {what}");
            assert_eq!(cache_tree_of(&index), expected_tree, "{name:?} after {what}");
            assert_eq!(index.check_cache_tree(), Ok(()), "{name:?} after {what}");
        };

        // Stock git with its own name rules, in its default format and in
        // the format of a worktree.
        for settings in [&[][..], &["-c", "index.version=4", "-c", "index.skipHash=true"][..]] {
            let index = repo.scratch("empty-tree-index");
            let _ = std::fs::remove_file(&index);
            let env = [("GIT_INDEX_FILE", index.as_path())];
            let args = [settings, &["read-tree", &commit][..]].concat();
            let output = repo.git_output_with_stock_name_rules(&env, &args, b"");
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert!(output.status.success(), "{name:?}: git read-tree failed: {stderr}");
            check(&std::fs::read(&index).unwrap(), "git read-tree");
            // Git reads its own file: the entries, and the tree back.
            let listed = repo.git_output_with_stock_name_rules(&env, &["ls-files"], b"");
            assert_eq!(String::from_utf8_lossy(&listed.stdout), "file\n", "{name:?}");
            let tree = repo.git_output_with_stock_name_rules(&env, &["write-tree"], b"");
            assert_eq!(String::from_utf8_lossy(&tree.stdout).trim(), root.to_string(), "{name:?}");
        }

        // The same in a work tree, as its owner would get there.
        let reset = ["reset", "--quiet", "--hard", &commit];
        let output = repo.git_output_with_stock_name_rules(&[], &reset, b"");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "{name:?}: git reset --hard failed: {stderr}");
        check(&index_bytes(&repo), "git reset --hard");
        let status = repo.git_output_with_stock_name_rules(&[], &["status", "--porcelain"], b"");
        let changes = String::from_utf8_lossy(&status.stdout);
        assert!(status.status.success() && changes.is_empty(), "{name:?}: git status: {changes}");
        let fsck = repo.git_output_with_stock_name_rules(&[], &["fsck"], b"");
        let errors = String::from_utf8_lossy(&fsck.stderr);
        assert!(fsck.status.success(), "{name:?}: git fsck: {errors}");
    }
}

/// For a commit whose tree has an entry named `a/b` (an empty tree here;
/// `git hash-object -t tree --literally` writes the bytes), `git read-tree`
/// and `git reset --hard` write a cache-tree record named `a/b`, and stock
/// git reads its own index. So the reader must. A tree entry with an empty
/// name git refuses.
#[test]
fn a_cache_tree_record_whose_name_holds_a_slash_is_read() {
    let repo = Repo::init("slash-in-a-tree-name");
    let blob = repo.blob(b"content\n");
    let literally = ["hash-object", "-t", "tree", "-w", "--literally", "--stdin"];
    let empty: Oid = repo.git_text(&literally, b"").parse().unwrap();
    // A tree object: the empty tree under `name`, then the file.
    let tree_with = |name: &[u8]| -> Oid {
        let (tree, file) = (empty.as_bytes(), blob.as_bytes());
        let bytes = [b"40000 ", name, b"\0", tree, b"100644 file\0", file].concat();
        repo.git_text(&literally, &bytes).parse().unwrap()
    };
    let root = tree_with(b"a/b");
    let commit = repo.commit_tree(&root.to_string()).to_string();
    let expected_tree = [(Vec::new(), Some((1, root))), (b"a/b".to_vec(), Some((0, empty)))];
    let check = |bytes: &[u8], what: &str| {
        let index = Index::parse(bytes)
            .unwrap_or_else(|error| panic!("after {what}: the reader says {error}"));
        let paths: Vec<Vec<u8>> = entries_of(&index).into_iter().map(|entry| entry.path).collect();
        assert_eq!(paths, [b"file".to_vec()], "after {what}");
        assert_eq!(cache_tree_of(&index), expected_tree, "after {what}");
        assert_eq!(index.check_cache_tree(), Ok(()), "after {what}");
    };

    // Stock git with its own name rules, in its default format and in the
    // format of a worktree.
    let index = repo.scratch("slash-index");
    let env = [("GIT_INDEX_FILE", index.as_path())];
    for settings in [&[][..], &["-c", "index.version=4", "-c", "index.skipHash=true"][..]] {
        let _ = std::fs::remove_file(&index);
        let args = [settings, &["read-tree", &commit][..]].concat();
        let output = repo.git_output_with_stock_name_rules(&env, &args, b"");
        let stderr = String::from_utf8_lossy(&output.stderr);
        assert!(output.status.success(), "git read-tree failed: {stderr}");
        check(&std::fs::read(&index).unwrap(), "git read-tree");
        // Git reads its own file: the entries, and the tree back.
        let listed = repo.git_output_with_stock_name_rules(&env, &["ls-files"], b"");
        assert_eq!(String::from_utf8_lossy(&listed.stdout), "file\n");
        let tree = repo.git_output_with_stock_name_rules(&env, &["write-tree"], b"");
        assert_eq!(String::from_utf8_lossy(&tree.stdout).trim(), root.to_string());
    }

    // The same in a work tree, as its owner would get there.
    let reset = ["reset", "--quiet", "--hard", &commit];
    let output = repo.git_output_with_stock_name_rules(&[], &reset, b"");
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(output.status.success(), "git reset --hard failed: {stderr}");
    check(&index_bytes(&repo), "git reset --hard");
    let status = repo.git_output_with_stock_name_rules(&[], &["status", "--porcelain"], b"");
    let changes = String::from_utf8_lossy(&status.stdout);
    assert!(status.status.success() && changes.is_empty(), "git status: {changes}");

    // A tree entry with an empty name: git reads no such tree into an index.
    let nameless = repo.commit_tree(&tree_with(b"").to_string()).to_string();
    let output = repo.git_output_with_stock_name_rules(&env, &["read-tree", &nameless], b"");
    assert!(!output.status.success(), "git read-tree took a tree entry with an empty name");
}
