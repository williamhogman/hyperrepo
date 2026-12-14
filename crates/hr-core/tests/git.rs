//! hr-core against stock git.
//!
//! The unit tests compare each rule with a model written from git's source.
//! These tests ask git itself: they build trees and indexes with the stock
//! `git` binary in a temporary repository and require hr-core to predict
//! what git produced.

// Test helpers outside `#[test]` functions may unwrap too: any failure here
// is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::{BTreeMap, BTreeSet};
use std::os::unix::fs::MetadataExt;
use std::time::{Duration, SystemTime};

use hr_core::tree_object::{entries, write_entry};
use hr_core::{
    Mode, Oid, TreeEntryRef, TreeParseError, index_ino, index_size, index_time, path,
    tree_order_cmp,
};
use proptest::prelude::*;
use proptest::test_runner::{TestCaseError, TestRunner};

use common::{PathRules, RawIndexEntry, Repo, git_config, read_index_v2};

/// The blob every file entry points at. Only names, modes and order matter
/// here, so the content can be the empty blob.
const EMPTY_BLOB: &str = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391";
const EMPTY_TREE: &str = "4b825dc642cb6eb9a060e54bf8d69288fbee4904";
/// A commit id for gitlink entries. Git never looks the commit up.
const SOME_COMMIT: &str = "1111111111111111111111111111111111111111";

/// A tree as nested maps: a leaf with its mode, or a non-empty directory.
#[derive(Debug, Clone)]
enum Node {
    Leaf(Mode),
    Dir(BTreeMap<Vec<u8>, Node>),
}

type Tree = BTreeMap<Vec<u8>, Node>;

/// A listing as git prints it: (mode, path) per entry.
type Listing = Vec<(u32, Vec<u8>)>;

fn mode_of(node: &Node) -> Mode {
    match node {
        Node::Leaf(mode) => *mode,
        Node::Dir(_) => Mode::Tree,
    }
}

/// What hr-core says `git ls-tree -r -t` prints: every entry, depth first,
/// each tree's entries in tree order.
fn predicted_ls_tree(tree: &Tree, prefix: &mut Vec<u8>, out: &mut Listing) {
    let mut entries: Vec<(&Vec<u8>, &Node)> = tree.iter().collect();
    entries.sort_by(|a, b| tree_order_cmp(a.0, mode_of(a.1), b.0, mode_of(b.1)));
    for (name, node) in entries {
        let base = prefix.len();
        path::push(prefix, name);
        out.push((mode_of(node).as_u32(), prefix.clone()));
        if let Node::Dir(children) = node {
            predicted_ls_tree(children, prefix, out);
        }
        prefix.truncate(base);
    }
}

/// Builds the tree with stock git and returns what `git ls-files` and
/// `git ls-tree -r -t` print for it, and the id of its root tree.
fn ask_git(repo: &Repo, files: &[(u32, Vec<u8>)]) -> (Vec<Vec<u8>>, Listing, String) {
    repo.git(&["read-tree", "--empty"], b"");
    let mut input = Vec::new();
    // Reverse order, so that the order of the result is git's doing.
    for (mode, path) in files.iter().rev() {
        let id = if *mode == Mode::Gitlink.as_u32() { SOME_COMMIT } else { EMPTY_BLOB };
        input.extend_from_slice(format!("{mode:o} {id}\t").as_bytes());
        input.extend_from_slice(path);
        input.push(0);
    }
    repo.git(&["update-index", "-z", "--index-info"], &input);

    let ls_files = repo.git(&["ls-files", "-z"], b"");
    let ls_files: Vec<Vec<u8>> = records(&ls_files).map(<[u8]>::to_vec).collect();

    let tree = repo.git_text(&["write-tree", "--missing-ok"], b"");
    let ls_tree = repo.git(&["ls-tree", "-r", "-t", "-z", &tree], b"");
    let ls_tree = records(&ls_tree)
        .map(|record| {
            // `<mode> <type> <oid>\t<path>`
            let tab = record.iter().position(|&b| b == b'\t').unwrap();
            let space = record.iter().position(|&b| b == b' ').unwrap();
            let mode = u32::from_str_radix(std::str::from_utf8(&record[..space]).unwrap(), 8);
            (mode.unwrap(), record[tab + 1..].to_vec())
        })
        .collect();
    (ls_files, ls_tree, tree)
}

/// One entry of a tree object as `git ls-tree` prints it and as hr-core
/// reads it: the canonical mode, the id in hex and the name.
type TreeListing = Vec<(u32, String, Vec<u8>)>;

/// The tree object `tree` four ways: its entries as `git ls-tree` lists
/// them, its entries as `tree_object::entries` reads its body, the body
/// as `git cat-file` prints it, and the body rebuilt with
/// `tree_object::write_entry` from what `entries` returned.
fn tree_object_both_ways(repo: &Repo, tree: &str) -> (TreeListing, TreeListing, Vec<u8>, Vec<u8>) {
    let listed = repo.git(&["ls-tree", "-z", tree], b"");
    let listed = records(&listed)
        .map(|record| {
            // `<mode> <type> <oid>\t<name>`
            let tab = record.iter().position(|&b| b == b'\t').unwrap();
            let mut fields = std::str::from_utf8(&record[..tab]).unwrap().split(' ');
            let mode = u32::from_str_radix(fields.next().unwrap(), 8).unwrap();
            let oid = fields.nth(1).unwrap().to_owned();
            (mode, oid, record[tab + 1..].to_vec())
        })
        .collect();
    let body = repo.git(&["cat-file", "tree", tree], b"");
    let mut read = TreeListing::new();
    let mut rebuilt = Vec::new();
    for entry in entries(&body) {
        let entry = entry.unwrap();
        read.push((entry.mode.as_u32(), entry.oid.to_string(), entry.name.to_vec()));
        write_entry(entry.raw_mode, entry.name, &entry.oid, |piece| {
            rebuilt.extend_from_slice(piece);
        });
    }
    (listed, read, body, rebuilt)
}

/// Splits NUL-terminated records.
fn records(output: &[u8]) -> impl Iterator<Item = &[u8]> {
    output.split(|&b| b == 0).filter(|record| !record.is_empty())
}

/// Checks every order hr-core defines against what git did with `tree`.
/// Failures are returned, not panicked, so that proptest can shrink them.
fn check_against_git(repo: &Repo, tree: &Tree) -> Result<(), TestCaseError> {
    let mut predicted_tree = Vec::new();
    predicted_ls_tree(tree, &mut Vec::new(), &mut predicted_tree);
    let files: Vec<(u32, Vec<u8>)> =
        predicted_tree.iter().filter(|(mode, _)| *mode != Mode::Tree.as_u32()).cloned().collect();

    let (git_ls_files, git_ls_tree, root) = ask_git(repo, &files);

    // The tree object codec: hr-core reads the root tree's bytes as git
    // lists them, and rebuilds them byte for byte.
    let (listed, read, body, rebuilt) = tree_object_both_ways(repo, &root);
    prop_assert_eq!(&read, &listed, "tree_object::entries differs from git ls-tree");
    prop_assert_eq!(&rebuilt, &body, "tree_object::write_entry does not rebuild git's bytes");

    // Tree order: git's listing is the predicted depth-first listing.
    prop_assert_eq!(&git_ls_tree, &predicted_tree, "tree order differs from git ls-tree");

    // Index order: git's listing is the paths sorted as bytes.
    let mut by_index_order: Vec<Vec<u8>> = files.iter().map(|(_, path)| path.clone()).collect();
    by_index_order.sort_unstable();
    prop_assert_eq!(&git_ls_files, &by_index_order, "index order differs from git ls-files");

    // And the two fit: a depth-first walk in tree order is index order.
    let walk_order: Vec<Vec<u8>> = files.into_iter().map(|(_, path)| path).collect();
    prop_assert_eq!(&walk_order, &by_index_order, "tree walk does not yield index order");

    // Every mode git printed is one hr-core knows.
    for (mode, _) in &git_ls_tree {
        prop_assert!(Mode::from_u32(*mode).is_ok(), "git printed mode {:o}", mode);
    }
    Ok(())
}

fn leaf(mode: Mode) -> Node {
    Node::Leaf(mode)
}

fn dir<const N: usize>(children: [(&[u8], Node); N]) -> Node {
    Node::Dir(children.into_iter().map(|(name, node)| (name.to_vec(), node)).collect())
}

/// The names where the two orders part ways, and where a wrong rule for
/// gitlinks or for bytes around `/` would show.
#[test]
fn tricky_names_sort_like_stock_git() {
    let repo = Repo::init("tricky");
    let file = || leaf(Mode::Regular);
    let Node::Dir(tree) = dir([
        (b"a", dir([(b"x", file()), (b"y", dir([(b"z", leaf(Mode::Executable))]))])),
        (b"a.b", file()),
        (b"a-b", file()),
        (b"a b", file()),
        (b"a0", file()),
        (b"a\x01", file()),
        (b"a\xff", file()),
        (b"A", file()),
        (b"b", file()),
        (b"b.d", dir([(b"f", file())])),
        (b"b0", dir([(b"f", leaf(Mode::Symlink))])),
        (b"sub", leaf(Mode::Gitlink)),
        (b"sub.x", file()),
        (b"sub0", file()),
        (b"sub-dir", dir([(b"f", file())])),
        (b"link", leaf(Mode::Symlink)),
        (b"link.d", dir([(b"f", file())])),
        (b"\xc3\xa9", file()),
        (b"tab\tname", file()),
        (b"new\nline", file()),
        (b"\"quoted\"", file()),
        (b"back\\slash", file()),
    ]) else {
        unreachable!("dir() builds a directory");
    };
    check_against_git(&repo, &tree).unwrap();
}

#[test]
fn an_empty_tree_is_fine() {
    let repo = Repo::init("empty");
    check_against_git(&repo, &Tree::new()).unwrap();
}

fn name_byte() -> impl Strategy<Value = u8> {
    prop_oneof![
        6 => proptest::sample::select(b"ab.-0 A\xff\x80\x01\t\n".to_vec()),
        1 => (1u8..=255).prop_map(|b| if b == b'/' { b'_' } else { b }),
    ]
}

/// A name git accepts in a tree and an index: no `/`, no NUL, and none of
/// the names git refuses in any repository (`.`, `..`, `.git` in any
/// case). These tests run with both path protections off, and the
/// alphabet cannot spell `.gitmodules`.
fn name() -> impl Strategy<Value = Vec<u8>> {
    proptest::collection::vec(name_byte(), 1..4).prop_map(|mut name| {
        if name == b"." || name == b".." || name.eq_ignore_ascii_case(b".git") {
            name.push(b'd');
        }
        name
    })
}

fn any_tree() -> impl Strategy<Value = Tree> {
    let leaf_mode = proptest::sample::select(vec![
        Mode::Regular,
        Mode::Executable,
        Mode::Symlink,
        Mode::Gitlink,
    ]);
    let node = leaf_mode.prop_map(Node::Leaf).prop_recursive(4, 40, 6, |inner| {
        proptest::collection::btree_map(name(), inner, 1..6).prop_map(Node::Dir)
    });
    proptest::collection::btree_map(name(), node, 0..10)
}

/// Random trees, all built in one repository: `ask_git` empties the index
/// first, and nothing else carries over from case to case.
#[test]
fn random_trees_sort_like_stock_git() {
    let repo = Repo::init("random");
    let mut runner = TestRunner::new(git_config(64));
    runner.run(&any_tree(), |tree| check_against_git(&repo, &tree)).unwrap();
}

/// `Mode::canonicalize` is what stock git does with odd modes in old trees.
#[test]
fn canonical_modes_match_stock_git() {
    let repo = Repo::init("modes");
    let raw_modes: [u32; 14] = [
        0o100_644, 0o100_755, 0o100_664, 0o100_775, 0o100_600, 0o100_700, 0o100_611, 0o100_444,
        0o120_000, 0o120_777, 0o040_000, 0o040_755, 0o160_000, 0o160_755,
    ];
    // A raw tree object: `<octal mode> <name>\0<20 byte oid>` per entry.
    let mut raw_tree = Vec::new();
    for (i, raw) in raw_modes.iter().enumerate() {
        let id = match raw >> 12 {
            0o04 => EMPTY_TREE,
            0o16 => SOME_COMMIT,
            _ => EMPTY_BLOB,
        };
        raw_tree.extend_from_slice(format!("{raw:o} entry{i:02}\0").as_bytes());
        raw_tree.extend_from_slice(id.parse::<Oid>().unwrap().as_bytes());
    }
    // `--literally` skips the format check, which refuses odd modes in new
    // objects. Old repositories hold such trees all the same.
    let tree =
        repo.git_text(&["hash-object", "-t", "tree", "-w", "--stdin", "--literally"], &raw_tree);
    let listing = repo.git_text(&["ls-tree", &tree], b"");
    let printed: Vec<u32> = listing
        .lines()
        .map(|line| u32::from_str_radix(line.split(' ').next().unwrap(), 8).unwrap())
        .collect();
    let predicted: Vec<u32> =
        raw_modes.iter().map(|&raw| Mode::canonicalize(raw).unwrap().as_u32()).collect();
    assert_eq!(printed, predicted);

    // The index agrees for everything that can be in an index.
    repo.git(&["read-tree", &tree], b"");
    let staged = repo.git_text(&["ls-files", "--stage"], b"");
    for line in staged.lines() {
        let mode = u32::from_str_radix(line.split(' ').next().unwrap(), 8).unwrap();
        let name = line.rsplit('\t').next().unwrap();
        let i: usize = name.trim_start_matches("entry").parse().unwrap();
        assert_eq!(mode, Mode::canonicalize(raw_modes[i]).unwrap().as_u32(), "{name}");
    }
}

/// Trees that stock git reads but does not write. An old mode (`100664`)
/// is a number the reader keeps, so the tree rebuilds to its bytes. A mode
/// with a leading zero is the same number as the mode without it: hr-core
/// reads the tree as git lists it, and the rebuilt tree is another object
/// with another id, which is how a caller that compares ids finds out
/// (`tree_object`'s module text). Git itself calls such a tree malformed.
#[test]
fn trees_git_reads_but_does_not_write() {
    let repo = Repo::init("odd-trees");
    let blob: Oid = EMPTY_BLOB.parse().unwrap();
    let empty_tree: Oid = EMPTY_TREE.parse().unwrap();
    repo.git(&["hash-object", "-w", "--stdin"], b"");
    let raw_tree = |listed: &[(&str, &str, &Oid)]| {
        let mut body = Vec::new();
        for (mode, name, oid) in listed {
            body.extend_from_slice(format!("{mode} {name}\0").as_bytes());
            body.extend_from_slice(oid.as_bytes());
        }
        // `--literally` skips the format check of new objects.
        repo.git_text(&["hash-object", "-t", "tree", "-w", "--stdin", "--literally"], &body)
    };

    let old_modes = raw_tree(&[
        ("100664", "group-writable", &blob),
        ("100775", "group-runnable", &blob),
        ("100600", "private", &blob),
        ("40755", "sub", &empty_tree),
    ]);
    let (listed, read, body, rebuilt) = tree_object_both_ways(&repo, &old_modes);
    assert_eq!(read, listed, "old modes: entries differs from git ls-tree");
    let modes: Vec<u32> = listed.iter().map(|entry| entry.0).collect();
    assert_eq!(modes, [0o100_644, 0o100_755, 0o100_644, 0o40_000]);
    assert_eq!(rebuilt, body, "old modes: the tree does not rebuild to its bytes");

    let zero_padded = raw_tree(&[("040000", "dir", &empty_tree), ("100644", "file", &blob)]);
    let (listed, read, body, rebuilt) = tree_object_both_ways(&repo, &zero_padded);
    assert_eq!(read, listed, "zero-padded mode: entries differs from git ls-tree");
    assert_eq!(listed.len(), 2);
    let rebuilt_id =
        repo.git_text(&["hash-object", "-t", "tree", "--stdin", "--literally"], &rebuilt);
    println!(
        "zero-padded tree {zero_padded}: {} bytes; rebuilt from entries() with write_entry: {} bytes, id {rebuilt_id}",
        body.len(),
        rebuilt.len()
    );
    assert_eq!(rebuilt, [&b"40000 dir\0"[..], empty_tree.as_bytes(), &body[31..]].concat());
    assert_ne!(rebuilt_id, zero_padded, "the id check must tell the two trees apart");
    // Reading the rebuilt tree gives the same entries: nothing but the
    // spelling of the mode was lost.
    let (relisted, reread, ..) = {
        repo.git(&["hash-object", "-t", "tree", "-w", "--stdin", "--literally"], &rebuilt);
        tree_object_both_ways(&repo, &rebuilt_id)
    };
    assert_eq!((relisted, reread), (listed, read));
    let fsck = repo.git_fsck_report();
    assert!(
        fsck.contains(&format!("warning in tree {zero_padded}: zeroPaddedFilemode")),
        "git fsck no longer reports the zero-padded mode: {fsck}"
    );
}

/// hr-core's answer for an index entry of `mode` at `path`: the shape of
/// the path, then git's judgment of it.
fn hr_core_accepts(path_bytes: &[u8], mode: Mode) -> bool {
    path::validate_path(path_bytes).is_ok() && !path::judge_path(path_bytes).refuses(mode)
}

/// What `TreeEntryRef::new` says about the entries along `path`: every
/// directory as a tree, the last name with `mode`. It sees one name at a
/// time, so it refuses less than git does.
fn every_entry_is_built(path_bytes: &[u8], mode: Mode, oid: Oid) -> bool {
    let (dir, name) = path::split_parent(path_bytes);
    path::components(dir).all(|name| TreeEntryRef::new(name, Mode::Tree, oid, 0, None).is_ok())
        && TreeEntryRef::new(name, mode, oid, u64::from(mode != Mode::Gitlink), None).is_ok()
}

/// Puts every path into an empty index as an entry of `mode`, in one
/// `git update-index`, and returns the paths git kept. Git ignores a path
/// it refuses and exits 0, so the index says what it did. The paths of one
/// call have the same depth, so none replaces another.
fn paths_git_accepts(
    repo: &Repo,
    rules: PathRules,
    mode: Mode,
    blob: &str,
    paths: &[Vec<u8>],
) -> BTreeSet<Vec<u8>> {
    repo.git(&["read-tree", "--empty"], b"");
    let id = if mode == Mode::Gitlink { SOME_COMMIT } else { blob };
    let mut input = Vec::new();
    for path_bytes in paths {
        input.extend_from_slice(format!("{:o} {id}\t", mode.as_u32()).as_bytes());
        input.extend_from_slice(path_bytes);
        input.push(0);
    }
    let (ok, _, stderr) = repo.git_under(rules, &["update-index", "-z", "--index-info"], &input);
    assert!(ok, "git update-index failed: {stderr}");
    let listed = repo.git(&["ls-files", "-z"], b"");
    records(&listed).map(<[u8]>::to_vec).collect()
}

/// The components the name rules of git and of hr-core look for, and
/// their near misses.
const NAME_PIECES: [&[u8]; 44] = [
    b".",
    b"..",
    b"...",
    b".git",
    b".GIT",
    b".gIt",
    b".git.",
    b".git ",
    b".git. .",
    b".git x",
    b"git~1",
    b"GIT~1",
    b"git~1 .",
    b"git~2",
    b".gitx",
    b".gi",
    b"..git",
    b"git",
    b".github",
    b".gitignore",
    b".gitmodules",
    b".GitModules",
    b".gitmodules.",
    b".gitmodules ",
    b".gitmodulesx",
    b".gitmodule",
    b"gitmodules",
    b"gitmod~1",
    b"GITMOD~4",
    b"gitmod~5",
    b"gi7eba~1",
    b"gi7eb~10",
    b"~1234567",
    b".git:stream",
    b".gitmodules:x",
    b"gitmod~1 :",
    b"a\\.git",
    b"a\\git~1\\x",
    b"x\\.gitmodules",
    b"\\.git",
    b".g\xe2\x80\x8cit",
    b"ok",
    b"sub",
    b"x y",
];

/// The pieces used as the outer components of three-component paths.
const OUTER_PIECES: [&[u8]; 9] = [
    b".gitmodules",
    b".GitModules",
    b".gitmodules:x",
    b".git",
    b"git~1",
    b"x\\.gitmodules",
    b".gitx",
    b"..",
    b"sub",
];

/// Every path of one and of two components over [`NAME_PIECES`], and the
/// three-component paths whose first two are from [`OUTER_PIECES`]: by
/// depth, so that one `git update-index` can take a whole group.
fn name_fixture() -> [Vec<Vec<u8>>; 3] {
    let one: Vec<Vec<u8>> = NAME_PIECES.iter().map(|name| name.to_vec()).collect();
    let mut two = Vec::new();
    let mut three = Vec::new();
    for outer in NAME_PIECES {
        for name in NAME_PIECES {
            two.push(path::join(outer, name));
        }
    }
    for first in OUTER_PIECES {
        for second in OUTER_PIECES {
            for name in NAME_PIECES {
                three.push(path::join(&path::join(first, second), name));
            }
        }
    }
    [one, two, three]
}

/// The paths stock git refuses to put in an index, with the settings it
/// has on Linux when nothing is configured (`core.protectNTFS` on,
/// `core.protectHFS` off), are the paths `path::validate_path` and
/// `path::judge_path` refuse, for files, symbolic links and gitlinks.
///
/// This test replaces `names_git_refuses_in_every_repository_are_refused`,
/// which was wrong in two ways that review round 2 found. It ran git with
/// both protections off, so it could not fail on a name the reference
/// checkout refuses. And its 31 hand-picked paths had no symbolic link
/// below a directory `.gitmodules`, which git refuses under every setting
/// and which no check of one tree entry can see.
#[test]
fn paths_git_refuses_are_refused() {
    let repo = Repo::init("names");
    let blob = repo.git_text(&["hash-object", "-w", "--stdin"], b"x");
    let oid: Oid = blob.parse().unwrap();
    let mut cases = 0;
    let mut refused = 0;
    let mut refused_with_protections_off = 0;
    let mut refused_only_by_judge = 0;
    let mut differences = Vec::new();
    for mode in [Mode::Regular, Mode::Symlink, Mode::Gitlink] {
        for paths in name_fixture() {
            let git = paths_git_accepts(&repo, PathRules::LinuxDefaults, mode, &blob, &paths);
            // On Linux the pinned settings are what the binary does when
            // nothing is set, which is how a worktree runs it.
            #[cfg(target_os = "linux")]
            assert_eq!(
                paths_git_accepts(&repo, PathRules::Unset, mode, &blob, &paths),
                git,
                "git's own defaults differ from the pinned Linux defaults ({mode:?})"
            );
            let lenient = paths_git_accepts(&repo, PathRules::Off, mode, &blob, &paths);
            for path_bytes in &paths {
                cases += 1;
                let shown = String::from_utf8_lossy(path_bytes).into_owned();
                let git_accepts = git.contains(path_bytes);
                let hr_accepts = hr_core_accepts(path_bytes, mode);
                if hr_accepts != git_accepts {
                    differences.push(format!(
                        "{shown:?} as {mode:?}: stock git accepts: {git_accepts}; hr-core: {hr_accepts}"
                    ));
                }
                refused += usize::from(!git_accepts);
                refused_with_protections_off += usize::from(!lenient.contains(path_bytes));
                // Whatever git refuses under every setting, it refuses
                // with its defaults.
                assert!(lenient.contains(path_bytes) || !git_accepts, "{shown:?} as {mode:?}");
                // `TreeEntryRef::new` is sound: an entry it refuses is on
                // no path git accepts. It is not complete.
                let built = every_entry_is_built(path_bytes, mode, oid);
                assert!(built || !git_accepts, "{shown:?} as {mode:?}: refused by new alone");
                refused_only_by_judge += usize::from(built && !git_accepts);
            }
        }
    }
    println!(
        "{cases} cases; stock git with Linux defaults refused {refused}, with both protections \
         off {refused_with_protections_off}; TreeEntryRef::new built every entry of \
         {refused_only_by_judge} refused paths; differences: {}",
        differences.len()
    );
    for difference in differences.iter().take(40) {
        println!("{difference}");
    }
    assert!(differences.is_empty(), "hr-core and stock git differ on {} paths", differences.len());
    // The fixture must keep its meaning: paths of each class.
    assert_eq!(cases, 3 * (44 + 44 * 44 + 9 * 9 * 44));
    assert!(refused_with_protections_off > 1000 && refused > refused_with_protections_off);
    assert!(refused_only_by_judge > 1000 && cases - refused > 1000);
}

/// The same question asked the way ingest meets it: a tree object that
/// holds the path. `git read-tree` fails with `invalid path` exactly when
/// hr-core refuses, with one exception that this test pins: a tree
/// without files called `.git`, which git reads (it has no entry to
/// judge) and `TreeEntryRef::new` refuses, fail closed.
#[test]
fn trees_git_cannot_read_into_an_index_are_refused() {
    let repo = Repo::init("name-trees");
    let blob = repo.git_text(&["hash-object", "-w", "--stdin"], b"x");
    let oid: Oid = blob.parse().unwrap();
    assert_eq!(repo.git_text(&["mktree"], b""), EMPTY_TREE);
    // The root tree that holds one entry of `mode` at `path`.
    let tree_with = |path_bytes: &[u8], mode: Mode| {
        let mut names: Vec<&[u8]> = path::components(path_bytes).collect();
        let name = names.pop().unwrap();
        let kind = if mode == Mode::Tree { "tree" } else { "blob" };
        let id = if mode == Mode::Tree { EMPTY_TREE } else { blob.as_str() };
        let mut line = format!("{:06o} {kind} {id}\t", mode.as_u32()).into_bytes();
        line.extend_from_slice(name);
        line.push(0);
        let mut tree = repo.git_text(&["mktree", "-z"], &line);
        for dir in names.into_iter().rev() {
            let mut line = format!("040000 tree {tree}\t").into_bytes();
            line.extend_from_slice(dir);
            line.push(0);
            tree = repo.git_text(&["mktree", "-z"], &line);
        }
        tree
    };
    let cases: [(&[u8], Mode); 16] = [
        (b".gitmodules/x", Mode::Symlink),
        (b".GitModules/deep/er/x", Mode::Symlink),
        (b"sub/.gitmodules/x", Mode::Symlink),
        (b".gitmodules/x", Mode::Regular),
        (b".gitmodulesx/x", Mode::Symlink),
        (b".gitmodules", Mode::Symlink),
        (b".gitmodules", Mode::Regular),
        (b"git~1/config", Mode::Regular),
        (b".git./config", Mode::Regular),
        (b"sub/.git . ./x", Mode::Executable),
        (b"a\\.git", Mode::Regular),
        (b"gitmod~1", Mode::Symlink),
        (b"gitmod~1", Mode::Regular),
        (b".git/config", Mode::Regular),
        (b"git~2/config", Mode::Regular),
        (b"ok/fine", Mode::Symlink),
    ];
    let mut refused = 0;
    for (path_bytes, mode) in cases {
        let shown = String::from_utf8_lossy(path_bytes).into_owned();
        let tree = tree_with(path_bytes, mode);
        let (git_reads, _, stderr) =
            repo.git_under(PathRules::LinuxDefaults, &["read-tree", &tree], b"");
        println!("{shown:?} as {mode:?}: git read-tree ok={git_reads} ({stderr:?})");
        assert!(git_reads || stderr.contains("invalid path"), "{shown:?}: {stderr}");
        assert_eq!(hr_core_accepts(path_bytes, mode), git_reads, "{shown:?} as {mode:?}");
        refused += usize::from(!git_reads);
    }
    assert_eq!(refused, 10, "the fixture lost its meaning");

    // Git judges the paths of entries. A directory without entries has
    // none, so git reads these trees whatever the directory is called.
    for name in [&b"git~1"[..], b".gitmodules", b".git"] {
        let mut line = format!("100644 blob {blob}\tzz\0").into_bytes();
        line.extend_from_slice(format!("040000 tree {EMPTY_TREE}\t").as_bytes());
        line.extend_from_slice(name);
        line.push(0);
        let tree = repo.git_text(&["mktree", "-z"], &line);
        let (git_reads, _, stderr) =
            repo.git_under(PathRules::LinuxDefaults, &["read-tree", &tree], b"");
        assert!(git_reads, "{name:?}: {stderr}");
        let built = TreeEntryRef::new(name, Mode::Tree, oid, 0, None).is_ok();
        println!(
            "an empty tree named {:?}: git read-tree ok={git_reads}; TreeEntryRef::new ok={built}",
            String::from_utf8_lossy(name)
        );
        // The pinned difference: hr-core refuses `.git` for every entry.
        assert_eq!(built, name != b".git", "{name:?}");
    }
}

/// `tree_object::entries` is stricter than stock git about modes, and
/// fails closed. Git reads any octal number as a mode and treats a type
/// it has no kind for as a gitlink; hr-core refuses the tree. An earlier
/// text of the crate said it reads "any octal mode" as git does, and no
/// test asked git (review round 2).
#[test]
fn modes_git_reads_as_gitlinks_are_refused() {
    let repo = Repo::init("odd-modes");
    let blob: Oid = EMPTY_BLOB.parse().unwrap();
    repo.git(&["hash-object", "-w", "--stdin"], b"");
    let mut read_as_gitlink = 0;
    for mode_text in
        ["10644", "0", "644", "20000", "60000", "140000", "200644", "77777777777", "100648"]
    {
        let mut body = format!("{mode_text} name\0").into_bytes();
        body.extend_from_slice(blob.as_bytes());
        let tree =
            repo.git_text(&["hash-object", "-t", "tree", "-w", "--stdin", "--literally"], &body);
        let (git_lists, listed, stderr) = repo.git_under(PathRules::Off, &["ls-tree", &tree], b"");
        let listed = String::from_utf8_lossy(&listed).trim_end().to_owned();
        let read: Vec<_> = entries(&body).collect();
        println!(
            "mode {mode_text:?}: git ls-tree ok={git_lists} {listed:?} {stderr:?}; entries: {read:?}"
        );
        assert_eq!(read.len(), 1);
        match read[0] {
            Err((0, TreeParseError::UnknownMode { .. } | TreeParseError::Mode)) => {}
            other => panic!("mode {mode_text:?}: hr-core read {other:?}"),
        }
        if git_lists {
            assert_eq!(listed, format!("160000 commit {EMPTY_BLOB}\tname"), "mode {mode_text:?}");
            read_as_gitlink += 1;
        } else {
            assert!(stderr.contains("malformed mode"), "{stderr}");
        }
    }
    // Eight modes git reads and hr-core refuses; one that both refuse.
    assert_eq!(read_as_gitlink, 8, "stock git changed what it reads");
}

/// `path::validate_link_target` accepts the blob of a symbolic link
/// exactly when a plain checkout has a link whose size is the blob's
/// size. For such a link the size hr-core takes for the entry (the blob
/// size, README rule 5) is what `lstat` reports and what git records.
/// For the others the twin has a shorter link (a NUL in the blob) or no
/// link (an empty blob, a target longer than a link can hold), and
/// rule 5 as it stood ("the blob size for a file or symlink") was false
/// (review round 2).
#[test]
fn link_blobs_match_a_plain_checkout() {
    let blobs: [Vec<u8>; 7] = [
        b"abc".to_vec(),
        b"../some dir/\xff\x01".to_vec(),
        vec![b'a'; path::LINK_TARGET_MAX_LEN],
        Vec::new(),
        b"abc\0def".to_vec(),
        b"\0".to_vec(),
        vec![b'a'; path::LINK_TARGET_MAX_LEN + 1],
    ];
    let mut accepted = 0;
    for (i, blob) in blobs.iter().enumerate() {
        let repo = Repo::init(&format!("link-{i}"));
        let id = repo.git_text(&["hash-object", "-w", "--stdin"], blob);
        let tree = repo.git_text(&["mktree"], format!("120000 blob {id}\tlink\n").as_bytes());
        let commit = repo.git_text(&["commit-tree", "-m", "c", &tree], b"");
        let (checked_out, _, stderr) =
            repo.git_under(PathRules::Off, &["checkout", "--quiet", "--force", &commit], b"");
        let link = repo.path().join("link");
        let on_disk = std::fs::symlink_metadata(&link).ok().map(|meta| meta.size());
        let target = std::fs::read_link(&link).ok();
        let status = repo.git_text(&["status", "--porcelain"], b"");
        let valid = path::validate_link_target(blob);
        println!(
            "link blob of {} bytes: validate_link_target {valid:?}; git checkout ok={checked_out} \
             ({stderr:?}); lstat size {on_disk:?}; git status {status:?}",
            blob.len()
        );
        let twin_has_the_link = on_disk == Some(blob.len() as u64);
        // `validate_link_target` answers for Linux, where the product
        // runs: a link there holds 1 to 4,095 bytes. On macOS a link
        // holds 0 to 1,023 bytes (`PATH_MAX` is 1,024 there), so for the
        // empty blob and for an accepted target of 1,024 bytes or more
        // the plain checkout of this host is not the twin. What this
        // host has instead is asserted (an empty link; no link), and the
        // twin of those blobs is asked on Linux only.
        let longer_than_macos_holds = valid.is_ok() && blob.len() >= 1024;
        if cfg!(target_os = "macos") && (blob.is_empty() || longer_than_macos_holds) {
            let here = if blob.is_empty() { Some(0) } else { None };
            assert_eq!(on_disk, here, "link blob {i}: {stderr}");
            assert_eq!(valid.is_ok(), !blob.is_empty(), "link blob {i}");
            accepted += usize::from(valid.is_ok());
            continue;
        }
        assert_eq!(valid.is_ok(), twin_has_the_link, "link blob {i}");
        if valid.is_ok() {
            accepted += 1;
            assert!(checked_out, "{stderr}");
            assert_eq!(target.unwrap().as_os_str().as_encoded_bytes(), &blob[..]);
            assert_eq!(status, "", "a link the twin has is clean");
            // The size the entry carries is what git recorded for the link.
            let entry = TreeEntryRef::new(
                b"link",
                Mode::Symlink,
                id.parse().unwrap(),
                blob.len() as u64,
                None,
            )
            .unwrap();
            let recorded = read_index_v2(&repo.path().join(".git/index"));
            assert_eq!(recorded[0].size, index_size(entry.size()), "link blob {i}");
        }
    }
    assert_eq!(accepted, 3, "the fixture lost its meaning");
}

fn entry<'a>(entries: &'a [RawIndexEntry], path: &str) -> &'a RawIndexEntry {
    entries.iter().find(|e| e.path == path.as_bytes()).unwrap()
}

/// What git records for a path must be what the hr-core helpers compute
/// from `lstat` of the same path.
fn assert_matches_lstat(repo: &Repo, recorded: &RawIndexEntry, path: &str) {
    let stat = std::fs::symlink_metadata(repo.path().join(path)).unwrap();
    assert_eq!(recorded.mtime_sec, index_time(stat.mtime()), "{path}: mtime");
    assert_eq!(recorded.ctime_sec, index_time(stat.ctime()), "{path}: ctime");
    assert_eq!(recorded.ino, index_ino(stat.ino()), "{path}: ino");
    assert_eq!(recorded.size, index_size(stat.size()), "{path}: size");
    assert_eq!(recorded.uid, stat.uid(), "{path}: uid");
    assert_eq!(recorded.gid, stat.gid(), "{path}: gid");
    assert_eq!(
        Mode::from_u32(recorded.mode),
        Mode::canonicalize(stat.mode()),
        "{path}: the index mode is the canonical form of the lstat mode"
    );
}

/// The 32-bit truncations of `index_time`, `index_ino` and `index_size`
/// are the ones stock git applies when it fills an index entry.
#[test]
fn index_stat_data_matches_stock_git() {
    let repo = Repo::init("stat");
    let root = repo.path();

    std::fs::write(root.join("plain"), b"hello\n").unwrap();
    std::fs::write(root.join("empty"), b"").unwrap();
    std::fs::write(root.join("tool"), b"#!/bin/sh\n").unwrap();
    let mut permissions = std::fs::metadata(root.join("tool")).unwrap().permissions();
    std::os::unix::fs::PermissionsExt::set_mode(&mut permissions, 0o755);
    std::fs::set_permissions(root.join("tool"), permissions).unwrap();
    std::os::unix::fs::symlink("plain", root.join("link")).unwrap();

    // A time beyond 32 bits (the year 2106), so that the truncation of the
    // seconds is visible. A file system that cannot store it clamps the
    // value; the comparison below then still holds, on the clamped value.
    let far = (1u64 << 32) + 12_345;
    let file = std::fs::File::options().write(true).open(root.join("plain")).unwrap();
    file.set_modified(SystemTime::UNIX_EPOCH + Duration::from_secs(far)).unwrap();
    drop(file);

    repo.git(&["update-index", "--add", "plain", "empty", "tool", "link"], b"");
    let entries = read_index_v2(&root.join(".git/index"));
    assert_eq!(entries.len(), 4);

    for path in ["plain", "empty", "tool", "link"] {
        assert_matches_lstat(&repo, entry(&entries, path), path);
    }
    assert_eq!(entry(&entries, "plain").mode, Mode::Regular.as_u32());
    assert_eq!(entry(&entries, "tool").mode, Mode::Executable.as_u32());
    assert_eq!(entry(&entries, "link").mode, Mode::Symlink.as_u32());
    assert_eq!(entry(&entries, "empty").size, 0);
    assert_eq!(entry(&entries, "link").size, 5, "a symlink's size is its target's length");

    let stored = std::fs::symlink_metadata(root.join("plain")).unwrap().mtime();
    if u64::try_from(stored).unwrap() == far {
        assert_eq!(entry(&entries, "plain").mtime_sec, 12_345);
    } else {
        eprintln!("note: this file system stored mtime {stored}, not {far}; no 32-bit wrap seen");
    }
}

/// A non-empty file whose size is a multiple of 4 GiB is recorded as
/// 0x80000000, not 0. Ignored by default: git hashes 4 GiB (of a sparse
/// file, so no disk space is used), which takes about ten seconds.
#[test]
#[ignore = "slow: stock git hashes a 4 GiB sparse file"]
fn four_gib_file_size_matches_stock_git() {
    let repo = Repo::init("big");
    let path = repo.path().join("big");
    std::fs::File::create(&path).unwrap().set_len(1 << 32).unwrap();
    // `--info-only` records the entry without writing a 4 GiB object.
    repo.git(&["update-index", "--add", "--info-only", "big"], b"");
    let entries = read_index_v2(&repo.path().join(".git/index"));
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].size, 0x8000_0000);
    assert_eq!(entries[0].size, index_size(1 << 32));
    assert_matches_lstat(&repo, &entries[0], "big");
}
