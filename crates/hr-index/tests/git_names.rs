//! The names stock git refuses to put in an index.
//!
//! A tree object can hold any name without a `/`. Git checks a name only
//! when an entry enters an index (`verify_path` in `read-cache.c`) and
//! trusts every index it reads afterwards: a checkout from an index that
//! holds `.git/hooks/pre-commit` writes into the repository's own
//! directory. The native writer puts entries into an index without git, so
//! it has to refuse what git refuses there. This file asks stock git, name
//! by name and shape by shape, and requires the writer to give the same
//! answer: the same refusal, or the same bytes.
//!
//! Git refuses one more thing in an index, which is not a name: an entry
//! with the all-zero object id. The last tests ask stock git about it.

// Test helpers outside `#[test]` functions may unwrap too: any failure here
// is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::path::Path;

use hr_core::{Mode, Oid};
use hr_index::{Index, IndexWriter, Tail, Trailer, WriteError, WriteVersion, ZERO_STAT};

use common::{Repo, TreeItem, entries_of, first_difference, try_report_walk};

/// The settings whose rules the writer applies: git's defaults on Linux.
/// They are passed explicitly so that the comparison is the same on every
/// host; `the_rules_are_git_s_defaults_on_linux` checks that they are the
/// defaults.
const LINUX_DEFAULTS: [&str; 2] = ["core.protectNTFS=true", "core.protectHFS=false"];

const NAMES: &[&[u8]] = &[
    // `.git` in any letter case: refused in every repository.
    b".git",
    b".GIT",
    b".Git",
    b".gIT",
    // Spellings Windows reads as `.git` (`core.protectNTFS`).
    b".git ",
    b".git.",
    b".git. .",
    b".git...",
    b"git~1",
    b"GIT~1",
    b"Git~1",
    b"git~1 ",
    b"git~1.",
    b"git~1. .",
    b".git:stream",
    b".git :x",
    b"git~1:x",
    b".git\\x",
    b"git~1\\",
    b"x\\.git",
    b"x\\git~1",
    b"a\\b\\.GIT . ",
    b"x\\.git:y",
    b"\\\\.git",
    // Near misses of those. A `\` that starts a name separates nothing.
    b"\\.git",
    b"\\git~1",
    b".gitx",
    b".git x",
    b".git.x",
    b".gi",
    b"git",
    b"git~",
    b"git~2",
    b"git~10",
    b".git~1",
    b"agit~1",
    b"x.git",
    b"..git",
    b"x\\.gitx",
    b"x\\git",
    b".github",
    b".gitignore",
    // `.gitmodules` and what Windows reads as it: refused as a symbolic
    // link, an ordinary name otherwise.
    b".gitmodules",
    b".GITMODULES",
    b".gitModules",
    b".gitmodules ",
    b".gitmodules.",
    b".gitmodules. .",
    b".gitmodules:x",
    b"gitmod~1",
    b"GITMOD~4",
    b"gitmod~1 .",
    b"gitmod~1:x",
    b"gi7eba~1",
    b"GI7EBA~9",
    b"gi7eb~10",
    b"gi7~1234",
    b"~1234567",
    b"x\\.gitmodules",
    b"x\\gitmod~2",
    // Near misses of those.
    b"\\.gitmodules",
    b".gitmodulesx",
    b".gitmodule",
    b"gitmodules",
    b"gitmod~5",
    b"gitmod~0",
    b"gitmod~1x",
    b"gi7eba~0",
    b"gi7ebb~1",
    b"gi7eba~1x",
    b"~123456",
    // What macOS reads as `.git` (`core.protectHFS`, off on Linux): a
    // zero-width non-joiner inside the name.
    b".g\xe2\x80\x8cit",
    // Ordinary names.
    b"README",
    b"a b",
    b"trail.",
    b"back\\slash",
    b"~",
];

/// Where a name is put in the tree.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// A regular file `NAME` in the root.
    File,
    /// A symbolic link `NAME` in the root.
    Link,
    /// A gitlink `NAME` in the root.
    Gitlink,
    /// A regular file `d/NAME`.
    FileInDir,
    /// A symbolic link `d/NAME`.
    LinkInDir,
    /// A directory: `NAME/f`, a regular file.
    DirWithFile,
    /// A directory: `NAME/l`, a symbolic link.
    DirWithLink,
    /// A directory two levels above a symbolic link: `NAME/sub/l`.
    DirAboveLink,
}

const LEAF_SHAPES: [Shape; 5] =
    [Shape::File, Shape::Link, Shape::Gitlink, Shape::FileInDir, Shape::LinkInDir];
const DIR_SHAPES: [Shape; 3] = [Shape::DirWithFile, Shape::DirWithLink, Shape::DirAboveLink];

struct Leaves {
    blob: Oid,
    link: Oid,
    commit: Oid,
}

impl Leaves {
    fn new(repo: &Repo) -> Leaves {
        Leaves {
            blob: repo.blob(b"content\n"),
            link: repo.blob(b"target"),
            commit: "0123456789abcdef0123456789abcdef01234567".parse().unwrap(),
        }
    }
}

/// One tree object with one entry, made by `git mktree`, which takes any
/// name.
fn mktree(repo: &Repo, mode: Mode, oid: &Oid, name: &[u8]) -> Oid {
    let kind = match mode {
        Mode::Tree => "tree",
        Mode::Gitlink => "commit",
        _ => "blob",
    };
    let mut input = format!("{:o} {kind} {oid}\t", mode.as_u32()).into_bytes();
    input.extend_from_slice(name);
    input.push(0);
    repo.git_text(&["mktree", "-z", "--missing"], &input).parse().unwrap()
}

/// The root tree that holds `name` in `shape`, and its listing as
/// `git ls-tree -r -t` would give it.
fn tree_of(repo: &Repo, leaves: &Leaves, name: &[u8], shape: Shape) -> (Oid, Vec<TreeItem>) {
    let (components, mode, leaf): (Vec<&[u8]>, Mode, Oid) = match shape {
        Shape::File => (vec![name], Mode::Regular, leaves.blob),
        Shape::Link => (vec![name], Mode::Symlink, leaves.link),
        Shape::Gitlink => (vec![name], Mode::Gitlink, leaves.commit),
        Shape::FileInDir => (vec![b"d", name], Mode::Regular, leaves.blob),
        Shape::LinkInDir => (vec![b"d", name], Mode::Symlink, leaves.link),
        Shape::DirWithFile => (vec![name, b"f"], Mode::Regular, leaves.blob),
        Shape::DirWithLink => (vec![name, b"l"], Mode::Symlink, leaves.link),
        Shape::DirAboveLink => (vec![name, b"sub", b"l"], Mode::Symlink, leaves.link),
    };
    // From the leaf up: each step wraps what is below in one more tree.
    let mut items = Vec::new();
    let (mut mode, mut oid) = (mode, leaf);
    for depth in (0..components.len()).rev() {
        items.push(TreeItem { mode, oid, path: components[..=depth].join(&b'/') });
        oid = mktree(repo, mode, &oid, components[depth]);
        mode = Mode::Tree;
    }
    items.reverse();
    (oid, items)
}

/// The index stock git writes for `tree`, or `None` when git refuses to
/// read the tree into an index because of a path in it.
fn git_index(repo: &Repo, tree: &Oid, settings: Option<&[&str]>) -> Option<Vec<u8>> {
    let index = repo.scratch("names-index");
    let _ = std::fs::remove_file(&index);
    let tree = tree.to_string();
    let mut args = vec!["-c", "index.version=4", "-c", "index.skipHash=true"];
    for setting in settings.unwrap_or_default() {
        args.extend_from_slice(&["-c", setting]);
    }
    args.extend_from_slice(&["read-tree", &tree]);
    let env = [("GIT_INDEX_FILE", index.as_path())];
    let output = match settings {
        Some(_) => repo.git_output(&env, &args, b""),
        None => repo.git_output_with_stock_name_rules(&env, &args, b""),
    };
    if output.status.success() {
        return Some(std::fs::read(&index).unwrap());
    }
    let stderr = String::from_utf8_lossy(&output.stderr);
    assert!(stderr.contains("invalid path"), "git read-tree failed for another reason: {stderr}");
    None
}

fn native_index(tree: &Oid, items: &[TreeItem]) -> Result<Vec<u8>, WriteError> {
    let mut writer = IndexWriter::new();
    let mut session = writer.begin(WriteVersion::V4, tree);
    try_report_walk(&mut session, items, |_| ZERO_STAT)?;
    Ok(session.finish(&Tail::plain(Trailer::Zero))?.to_vec())
}

fn shown(name: &[u8]) -> String {
    hr_index::Escaped(name).to_string()
}

/// Compares the writer with stock git for every name in every given
/// shape. Returns, per name, the shapes git refused.
fn compare(label: &str, shapes: &[Shape]) -> Vec<(&'static [u8], Vec<Shape>)> {
    let repo = Repo::init(label);
    let leaves = Leaves::new(&repo);
    let mut differences = Vec::new();
    let mut refused = Vec::new();
    for &name in NAMES {
        let mut refused_shapes = Vec::new();
        for &shape in shapes {
            let (tree, items) = tree_of(&repo, &leaves, name, shape);
            let git = git_index(&repo, &tree, Some(&LINUX_DEFAULTS));
            let native = native_index(&tree, &items);
            let what = format!("{} as {shape:?}", shown(name));
            match (git, native) {
                (Some(git), Ok(native)) => {
                    if native != git {
                        differences.push(format!(
                            "{what}: bytes differ, {}",
                            first_difference(&native, &git)
                        ));
                    }
                }
                (None, Err(_)) => refused_shapes.push(shape),
                (Some(_), Err(error)) => {
                    differences
                        .push(format!("{what}: git indexes it, the writer refuses: {error}"));
                }
                (None, Ok(_)) => {
                    refused_shapes.push(shape);
                    differences.push(format!("{what}: git refuses it, the writer indexes it"));
                }
            }
        }
        println!("RESULT names.{label} {:<24} git refuses {refused_shapes:?}", shown(name));
        refused.push((name, refused_shapes));
    }
    assert!(
        differences.is_empty(),
        "{} of {} cases differ from stock git:\n{}",
        differences.len(),
        NAMES.len() * shapes.len(),
        differences.join("\n")
    );
    refused
}

fn refused_shapes<'r>(refused: &'r [(&[u8], Vec<Shape>)], name: &[u8]) -> &'r [Shape] {
    &refused.iter().find(|(known, _)| *known == name).unwrap().1
}

#[test]
fn files_links_and_gitlinks_are_refused_where_git_refuses_them() {
    let refused = compare("leaves", &LEAF_SHAPES);
    // What stock git answered, for the names the rules are about: a
    // comparison in which git refused nothing would show nothing.
    for name in [&b".git"[..], b".GIT", b".git ", b".git.", b"git~1", b".git:stream", b"x\\.git"] {
        assert_eq!(refused_shapes(&refused, name), LEAF_SHAPES, "{}", shown(name));
    }
    for name in [&b".gitmodules"[..], b".GITMODULES", b".gitmodules ", b"gitmod~1", b"gi7eba~1"] {
        assert_eq!(
            refused_shapes(&refused, name),
            [Shape::Link, Shape::LinkInDir],
            "{}",
            shown(name)
        );
    }
    for name in [&b".gitx"[..], b"git~2", b".gitignore", b".g\xe2\x80\x8cit", b"README"] {
        assert!(refused_shapes(&refused, name).is_empty(), "{}", shown(name));
    }
}

#[test]
fn directories_are_refused_where_git_refuses_what_is_below_them() {
    let refused = compare("directories", &DIR_SHAPES);
    for name in [&b".git"[..], b".GIT", b".git ", b"git~1", b"x\\.git"] {
        assert_eq!(refused_shapes(&refused, name), DIR_SHAPES, "{}", shown(name));
    }
    // A directory `.gitmodules` holds no symbolic link, at any depth.
    for name in [&b".gitmodules"[..], b".GITMODULES"] {
        assert_eq!(
            refused_shapes(&refused, name),
            [Shape::DirWithLink, Shape::DirAboveLink],
            "{}",
            shown(name)
        );
    }
    for name in [&b".gitx"[..], b"git~2", b"gitmod~1", b"README"] {
        assert!(refused_shapes(&refused, name).is_empty(), "{}", shown(name));
    }
}

/// Git checks the path of an entry. A directory without entries has none,
/// so its name is never judged, by git or by the writer's own rules. The
/// one exception is `.git`: `hr_core::path::validate_name` refuses that
/// name for every tree entry, also for an empty tree, which git itself
/// never writes.
#[test]
fn a_directory_without_entries_is_not_judged_by_its_name() {
    let repo = Repo::init("empty-directories");
    let leaves = Leaves::new(&repo);
    let empty: Oid = repo.git_text(&["mktree"], b"").parse().unwrap();
    for name in [&b"git~1"[..], b".git.", b".gitmodules", b".git"] {
        // The root holds the empty tree and one file.
        let mut input = format!("40000 tree {empty}\t").into_bytes();
        input.extend_from_slice(name);
        input.push(0);
        input.extend_from_slice(format!("100644 blob {}\tzz\0", leaves.blob).as_bytes());
        let root: Oid = repo.git_text(&["mktree", "-z"], &input).parse().unwrap();
        let items = [
            TreeItem { mode: Mode::Tree, oid: empty, path: name.to_vec() },
            TreeItem { mode: Mode::Regular, oid: leaves.blob, path: b"zz".to_vec() },
        ];
        let git = git_index(&repo, &root, Some(&LINUX_DEFAULTS)).expect("git reads the tree");
        match native_index(&root, &items) {
            Ok(native) => {
                assert_ne!(name, b".git");
                assert!(native == git, "{}: {}", shown(name), first_difference(&native, &git));
            }
            Err(error) => {
                assert_eq!(name, b".git", "{error}");
                assert!(matches!(error, WriteError::Name { .. }), "{error}");
            }
        }
    }
}

/// A tree made by `git mktree --missing`, which takes any object id.
fn tree_of_any_ids(repo: &Repo, listing: &str) -> Oid {
    repo.git_text(&["mktree", "-z", "--missing"], listing.as_bytes()).parse().unwrap()
}

/// The id next to the all-zero one.
const ONE: &str = "0000000000000000000000000000000000000001";

/// A tree can hold an entry with the all-zero object id (`git mktree
/// --missing` makes one), and for a gitlink nothing ever reads the commit
/// it names. Stock git does not write an index that holds such an entry
/// ("cache entry has null sha1"), so `git read-tree` of the commit fails
/// and there is no index of stock git for a native one to equal. The
/// writer refuses the entry; for the id next to it, it writes git's
/// bytes.
#[test]
fn an_entry_with_the_all_zero_id_is_refused_where_git_refuses_it() {
    let repo = Repo::init("null-id");
    let leaves = Leaves::new(&repo);
    let one: Oid = ONE.parse().unwrap();
    let mut git_refused = 0;
    for mode in [Mode::Gitlink, Mode::Regular, Mode::Executable, Mode::Symlink] {
        for (oid, in_dir) in [(Oid::ZERO, false), (Oid::ZERO, true), (one, false), (one, true)] {
            // The entry `broken`, in the root or in `d`, and a file `zz`.
            let kind = if mode == Mode::Gitlink { "commit" } else { "blob" };
            let broken = format!("{:o} {kind} {oid}\tbroken\0", mode.as_u32());
            let file = format!("100644 blob {}\tzz\0", leaves.blob);
            let mut items = Vec::new();
            let root = if in_dir {
                let dir = tree_of_any_ids(&repo, &broken);
                items.push(TreeItem { mode: Mode::Tree, oid: dir, path: b"d".to_vec() });
                items.push(TreeItem { mode, oid, path: b"d/broken".to_vec() });
                tree_of_any_ids(&repo, &format!("40000 tree {dir}\td\0{file}"))
            } else {
                items.push(TreeItem { mode, oid, path: b"broken".to_vec() });
                tree_of_any_ids(&repo, &format!("{broken}{file}"))
            };
            items.push(TreeItem { mode: Mode::Regular, oid: leaves.blob, path: b"zz".to_vec() });
            let what = format!("{mode:?} {oid} in_dir={in_dir}");

            // Stock git with its own settings: nothing here is about names.
            let index = repo.scratch("null-id-index");
            let _ = std::fs::remove_file(&index);
            let env = [("GIT_INDEX_FILE", index.as_path())];
            let root_id = root.to_string();
            let args =
                ["-c", "index.version=4", "-c", "index.skipHash=true", "read-tree", &root_id];
            let output = repo.git_output_with_stock_name_rules(&env, &args, b"");
            let native = native_index(&root, &items);
            if oid.is_zero() {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(!output.status.success(), "{what}: git read-tree made an index");
                assert!(stderr.contains("cache entry has null sha1: "), "{what}: {stderr}");
                assert!(!index.exists(), "{what}: git read-tree left an index file");
                let path = items.iter().find(|item| item.oid.is_zero()).unwrap().path.clone();
                assert_eq!(native, Err(WriteError::NullId { path }), "{what}");
                git_refused += 1;
            } else {
                let stderr = String::from_utf8_lossy(&output.stderr);
                assert!(output.status.success(), "{what}: git read-tree failed: {stderr}");
                let git = std::fs::read(&index).unwrap();
                let native = native.unwrap_or_else(|error| panic!("{what}: {error}"));
                assert!(native == git, "{what}: {}", first_difference(&native, &git));
            }
        }
    }
    // A comparison in which git refused nothing would show nothing.
    assert_eq!(git_refused, 8);
}

/// Why the writer must refuse: what stock git does with an index that
/// holds an entry with the all-zero id. It reads the index, and a command
/// that has to write it fails and leaves the file as it was. With
/// `GIT_ALLOW_NULL_SHA1`, the variable git's own tests set, git writes
/// such an entry itself, which is why the reader accepts the id.
#[test]
fn stock_git_reads_an_index_with_the_all_zero_id_and_does_not_write_it() {
    let repo = Repo::init("null-id-index");
    let leaves = Leaves::new(&repo);
    let one: Oid = ONE.parse().unwrap();
    // The native index for a gitlink with the id next to zero, and then
    // the same bytes with that id made zero: the file the writer refuses
    // to make. The trailer is zero bytes, so no checksum has to follow.
    let listing = format!("160000 commit {one}\tbroken\0100644 blob {}\tzz\0", leaves.blob);
    let root = tree_of_any_ids(&repo, &listing);
    let items = [
        TreeItem { mode: Mode::Gitlink, oid: one, path: b"broken".to_vec() },
        TreeItem { mode: Mode::Regular, oid: leaves.blob, path: b"zz".to_vec() },
    ];
    let mut bytes = native_index(&root, &items).unwrap();
    let at = bytes.windows(20).position(|window| window == one.as_bytes()).unwrap();
    bytes[at..at + 20].fill(0);
    let ids = |bytes: &[u8]| -> Vec<(Vec<u8>, Oid)> {
        let index = Index::parse(bytes).unwrap();
        entries_of(&index).into_iter().map(|entry| (entry.path, entry.oid)).collect()
    };
    assert_eq!(ids(&bytes), [(b"broken".to_vec(), Oid::ZERO), (b"zz".to_vec(), leaves.blob)]);

    std::fs::write(repo.index_path(), &bytes).unwrap();
    std::fs::write(repo.work().join("new.txt"), b"new\n").unwrap();
    let git = |env: &[(&str, &Path)], args: &[&str]| {
        let output = repo.git_output_with_stock_name_rules(env, args, b"");
        let text = |bytes: &[u8]| String::from_utf8_lossy(bytes).into_owned();
        (output.status.success(), text(&output.stdout), text(&output.stderr))
    };

    // Git reads it.
    let (listed, stdout, stderr) = git(&[], &["ls-files", "--stage"]);
    assert!(listed, "git ls-files: {stderr}");
    assert!(stdout.contains(&format!("160000 {} 0\tbroken\n", Oid::ZERO)), "{stdout}");
    // Git does not write it.
    let (added, _, stderr) = git(&[], &["add", "new.txt"]);
    assert!(!added, "git add wrote an index with the all-zero id");
    assert!(stderr.contains("cache entry has null sha1: broken"), "{stderr}");
    assert!(std::fs::read(repo.index_path()).unwrap() == bytes, "git add changed the index");

    // With the variable set, git writes the entry, and the reader reads
    // git's file.
    let allow = [("GIT_ALLOW_NULL_SHA1", Path::new("1"))];
    let (added, _, stderr) = git(&allow, &["add", "new.txt"]);
    assert!(added, "git add with GIT_ALLOW_NULL_SHA1: {stderr}");
    let written = std::fs::read(repo.index_path()).unwrap();
    let new = repo.blob(b"new\n");
    assert_eq!(
        ids(&written),
        [
            (b"broken".to_vec(), Oid::ZERO),
            (b"new.txt".to_vec(), new),
            (b"zz".to_vec(), leaves.blob)
        ]
    );
}

/// The settings the comparisons above pass are what stock git does on
/// Linux when nothing is configured, which is how a worktree runs it.
#[cfg(target_os = "linux")]
#[test]
fn the_rules_are_git_s_defaults_on_linux() {
    let repo = Repo::init("defaults");
    let leaves = Leaves::new(&repo);
    for &name in NAMES {
        for shape in [Shape::File, Shape::Link] {
            let (tree, _) = tree_of(&repo, &leaves, name, shape);
            let pinned = git_index(&repo, &tree, Some(&LINUX_DEFAULTS));
            let stock = git_index(&repo, &tree, None);
            assert!(pinned == stock, "{} as {shape:?}", shown(name));
        }
    }
}
