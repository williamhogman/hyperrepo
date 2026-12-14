//! A damaged source: every way an object of the repository can be wrong
//! must surface as a typed error that names the object, leave no tree
//! record of the commit behind, and be gone once the object is repaired.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::path::Path;

use hr_core::{EntryError, Oid, PathError};
use hr_ingest::{
    IngestError, IngestStore, Ingester, LfsPolicy, ObjectKind, SourceRepo, TreeParseError,
    UnsupportedTree,
};
use hr_store::RecordError;

use common::{Repo, assert_store_equals_git, content, git_raw, options, write, write_mode};

/// A small repository of loose objects: three directories deep, with a
/// file that compresses, one that does not, a symlink and an executable.
fn loose_repo(label: &str) -> (Repo, Oid) {
    let repo = Repo::init(label);
    let commit = repo.commit(vec![
        write("README.md", content(1, 600)),
        write("dir/text.txt", content(2, 900)),
        write("dir/random.bin", content(3, 900)),
        write("dir/sub/deep.txt", "deep\n"),
        write_mode("dir/run.sh", 0o100_755, "#!/bin/sh\n"),
        write_mode("link", 0o120_000, "README.md"),
    ]);
    repo.loosen();
    (repo, commit)
}

/// Ingests `commit` into a new store named `name`, with a repository
/// handle opened now: what a server sees after the damage happened.
fn ingest(repo: &Repo, commit: &Oid, name: &str) -> (IngestStore, Result<(), IngestError>) {
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside(name), LfsPolicy::Pointer).unwrap();
    let result = Ingester::new(&source, &store, options(2)).ingest_commit(commit).map(|_| ());
    (store, result)
}

/// Replaces the content of a loose object file, which git keeps read-only.
fn overwrite(path: &Path, bytes: &[u8]) {
    let mut permissions = std::fs::metadata(path).unwrap().permissions();
    #[allow(clippy::permissions_set_readonly_false)]
    permissions.set_readonly(false);
    std::fs::set_permissions(path, permissions).unwrap();
    std::fs::write(path, bytes).unwrap();
}

/// The object an object error is about.
fn object_of(error: &IngestError) -> Option<Oid> {
    match error {
        IngestError::ObjectMissing { oid, .. }
        | IngestError::ObjectUnreadable { oid, .. }
        | IngestError::ObjectCorrupt { oid, .. }
        | IngestError::ObjectKindMismatch { oid, .. }
        | IngestError::ObjectSizeMismatch { oid, .. } => Some(*oid),
        IngestError::MalformedTree { tree, .. } | IngestError::UnsupportedTree { tree, .. } => {
            Some(*tree)
        }
        _ => None,
    }
}

#[test]
fn a_cut_or_altered_loose_object_is_an_error_or_harmless() {
    let (repo, commit) = loose_repo("loose");
    let root = repo.tree_of(&commit);
    let rev = |spec: &str| repo.oid(&["rev-parse", &format!("{commit}{spec}")], b"");
    let victims = [
        ("commit", commit),
        ("root tree", root),
        ("tree", rev(":dir")),
        ("text blob", rev(":dir/text.txt")),
        ("random blob", rev(":dir/random.bin")),
        ("symlink blob", rev(":link")),
    ];
    let (mut errors, mut harmless, mut case) = (0, 0, 0);
    for (label, victim) in victims {
        let path = repo.loose_path(&victim);
        let original = std::fs::read(&path).unwrap();
        let len = original.len();
        // Cut at every interesting length, then flip one bit of bytes
        // spread over the file: the zlib header, the stream, its check.
        // The flag says whether the damage can never be harmless: half an
        // object is not the object, whatever the decoder forgives.
        let mut damaged: Vec<(String, Vec<u8>, bool)> =
            [0, 1, 2, len / 4, len / 2, len - 5, len - 1]
                .into_iter()
                .map(|at| (format!("cut at {at} of {len}"), original[..at].to_vec(), at <= len / 2))
                .collect();
        for at in [0, 1, 2, 3, len / 3, len / 2, len - 6, len - 2, len - 1] {
            let mut bytes = original.clone();
            bytes[at] ^= 0x10;
            damaged.push((format!("bit flipped in byte {at} of {len}"), bytes, false));
        }
        for (what, bytes, must_fail) in damaged {
            case += 1;
            overwrite(&path, &bytes);
            let (store, result) = ingest(&repo, &commit, &format!("store-{case}"));
            match result {
                Err(error) => {
                    errors += 1;
                    assert_eq!(object_of(&error), Some(victim), "{label}, {what}: {error}");
                    assert!(error.to_string().contains(&victim.to_string()), "{error}");
                    assert!(!store.trees().contains(&root), "{label}, {what}: a tree was stored");
                }
                // Damage that does not change what the object decodes to
                // (a bit of the stream's trailing check, say) is allowed
                // to pass, and then the store must be right.
                Ok(()) => {
                    harmless += 1;
                    overwrite(&path, &original);
                    assert_store_equals_git(&store, &repo, &commit);
                }
            }
            assert!(!(must_fail && store.trees().contains(&root)), "{label}, {what}: accepted");
            overwrite(&path, &original);
        }
    }
    assert!(errors >= 60, "{errors} errors and {harmless} harmless cases of {case}");

    // Repaired, the same commit ingests.
    let (store, result) = ingest(&repo, &commit, "repaired");
    result.unwrap();
    assert_store_equals_git(&store, &repo, &commit);
}

#[test]
fn an_object_that_is_another_object_is_reported() {
    let (repo, commit) = loose_repo("swapped");
    let root = repo.tree_of(&commit);
    let rev = |spec: &str| repo.oid(&["rev-parse", &format!("{commit}{spec}")], b"");
    let (blob, other_blob) = (rev(":dir/text.txt"), rev(":dir/random.bin"));
    let (tree, other_tree) = (rev(":dir"), rev(":dir/sub"));
    let other_commit = repo.oid(&["commit-tree", "-m", "other", &root.to_string()], b"");
    let file_of = |oid: &Oid| std::fs::read(repo.loose_path(oid)).unwrap();

    // Each case puts the complete, valid file of one object where another
    // object's file is: it decodes, and it is the wrong object.
    let cases: [(&str, Oid, Oid); 5] = [
        ("blob for blob", blob, other_blob),
        ("tree for tree", tree, other_tree),
        ("blob for tree", tree, blob),
        ("tree for blob", blob, tree),
        ("commit for commit", commit, other_commit),
    ];
    for (index, (label, victim, substitute)) in cases.into_iter().enumerate() {
        let path = repo.loose_path(&victim);
        let original = file_of(&victim);
        overwrite(&path, &file_of(&substitute));
        let (store, result) = ingest(&repo, &commit, &format!("store-{index}"));
        let error = result.unwrap_err();
        match (label, &error) {
            ("blob for blob", IngestError::ObjectCorrupt { kind, oid, actual, location }) => {
                assert_eq!((*kind, *oid, *actual), (ObjectKind::Blob, blob, other_blob));
                assert_eq!(location.as_ref().unwrap().path, b"dir/text.txt");
                assert_eq!(location.as_ref().unwrap().commit, commit);
            }
            ("tree for tree", IngestError::ObjectCorrupt { kind, oid, actual, location }) => {
                assert_eq!((*kind, *oid, *actual), (ObjectKind::Tree, tree, other_tree));
                assert_eq!(location.as_ref().unwrap().path, b"dir");
            }
            (
                "blob for tree",
                IngestError::ObjectKindMismatch { oid, expected, found, location },
            ) => {
                assert_eq!((*oid, *expected, *found), (tree, ObjectKind::Tree, ObjectKind::Blob));
                assert_eq!(location.as_ref().unwrap().path, b"dir");
            }
            (
                "tree for blob",
                IngestError::ObjectKindMismatch { oid, expected, found, location },
            ) => {
                assert_eq!((*oid, *expected, *found), (blob, ObjectKind::Blob, ObjectKind::Tree));
                assert_eq!(location.as_ref().unwrap().path, b"dir/text.txt");
            }
            ("commit for commit", IngestError::ObjectCorrupt { kind, oid, actual, location }) => {
                assert_eq!((*kind, *oid, *actual), (ObjectKind::Commit, commit, other_commit));
                assert_eq!(*location, None);
            }
            _ => panic!("{label}: unexpected error {error:?}"),
        }
        assert!(!store.trees().contains(&root), "{label}");
        overwrite(&path, &original);
    }
}

/// A loose object file made by hand: `raw` (the object header and the
/// content, as given) as a zlib stream of stored blocks. With this a test
/// can write an object whose header does not describe its content, which
/// git itself never writes.
fn loose_file(raw: &[u8]) -> Vec<u8> {
    let mut out = vec![0x78, 0x01];
    let mut chunks = raw.chunks(0xffff).peekable();
    while let Some(chunk) = chunks.next() {
        let len = u16::try_from(chunk.len()).unwrap();
        out.push(u8::from(chunks.peek().is_none()));
        out.extend_from_slice(&len.to_le_bytes());
        out.extend_from_slice(&(!len).to_le_bytes());
        out.extend_from_slice(chunk);
    }
    let (mut a, mut b) = (1u32, 0u32);
    for &byte in raw {
        a = (a + u32::from(byte)) % 65_521;
        b = (b + a) % 65_521;
    }
    out.extend_from_slice(&((b << 16) | a).to_be_bytes());
    out
}

#[test]
fn a_header_that_does_not_describe_its_content_is_an_error() {
    let (repo, commit) = loose_repo("header");
    let root = repo.tree_of(&commit);
    let victim = repo.oid(&["rev-parse", &format!("{commit}:dir/text.txt")], b"");
    let content = common::content(2, 900);
    let path = repo.loose_path(&victim);
    let original = std::fs::read(&path).unwrap();

    // The hand-made file with the true header is the object: the helper
    // writes what git reads.
    overwrite(&path, &loose_file(&[&b"blob 900\0"[..], &content[..]].concat()));
    assert_eq!(repo.git(&["cat-file", "blob", &victim.to_string()], b""), content);
    let (store, result) = ingest(&repo, &commit, "true-header");
    result.unwrap();
    assert_store_equals_git(&store, &repo, &commit);

    // Headers that state another size or another kind than the content
    // has. Were the stated size believed, the tree record would give the
    // file a size its content does not have.
    for (index, header) in
        [&b"blob 899\0"[..], b"blob 10\0", b"blob 901\0", b"blob 90000\0", b"tree 900\0"]
            .into_iter()
            .enumerate()
    {
        overwrite(&path, &loose_file(&[header, &content[..]].concat()));
        let (store, result) = ingest(&repo, &commit, &format!("store-{index}"));
        let error = result.unwrap_err();
        assert_eq!(object_of(&error), Some(victim), "{}: {error}", String::from_utf8_lossy(header));
        assert!(!store.trees().contains(&root));
    }
    overwrite(&path, &original);
}

#[test]
fn a_missing_object_is_reported_with_its_path_and_ingest_resumes() {
    let (repo, commit) = loose_repo("missing");
    let root = repo.tree_of(&commit);
    let rev = |spec: &str| repo.oid(&["rev-parse", &format!("{commit}{spec}")], b"");
    let cases = [
        (ObjectKind::Blob, rev(":dir/sub/deep.txt"), Some(&b"dir/sub/deep.txt"[..])),
        (ObjectKind::Blob, rev(":link"), Some(b"link")),
        (ObjectKind::Tree, rev(":dir/sub"), Some(b"dir/sub")),
        (ObjectKind::Tree, root, Some(b"")),
        (ObjectKind::Commit, commit, None),
    ];
    // One store for all cases: each failure leaves it without the
    // commit's trees, and the last ingest completes it.
    let store = IngestStore::open(&repo.beside("store"), LfsPolicy::Pointer).unwrap();
    let saved = repo.beside("saved");
    for (kind, victim, path) in cases {
        std::fs::rename(repo.loose_path(&victim), &saved).unwrap();
        let source = SourceRepo::open(&repo.path()).unwrap();
        match Ingester::new(&source, &store, options(1)).ingest_commit(&commit) {
            Err(IngestError::ObjectMissing { kind: found, oid, location }) => {
                assert_eq!((found, oid), (kind, victim));
                assert_eq!(location.as_ref().map(|l| &l.path[..]), path, "{kind} {victim}");
                assert!(location.is_none_or(|l| l.commit == commit));
            }
            other => panic!("{kind} {victim}: expected a missing object, got {other:?}"),
        }
        assert!(!store.trees().contains(&root));
        std::fs::rename(&saved, repo.loose_path(&victim)).unwrap();
    }
    let source = SourceRepo::open(&repo.path()).unwrap();
    let stats = Ingester::new(&source, &store, options(1)).ingest_commit(&commit).unwrap();
    assert_store_equals_git(&store, &repo, &commit);
    assert_eq!((stats.trees_read, stats.blobs_read), (3, 6));
}

#[test]
fn a_damaged_pack_is_an_error_or_harmless() {
    let repo = Repo::init("pack");
    let commit = repo
        .commit((0..40).map(|i| write(format!("d{}/f{i}.txt", i % 6), content(i, 2000))).collect());
    let root = repo.tree_of(&commit);
    // `git fast-import` leaves a small import as loose objects.
    repo.git(&["repack", "-a", "-d", "-q"], b"");
    let pack = std::fs::read_dir(repo.git_dir().join("objects/pack"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .find(|path| path.extension().is_some_and(|ext| ext == "pack"))
        .unwrap();
    let original = std::fs::read(&pack).unwrap();
    let len = original.len();
    let mut damaged: Vec<(String, Vec<u8>)> = (1..40)
        .map(|step| {
            let at = step * len / 40;
            let mut bytes = original.clone();
            bytes[at] ^= 0x04;
            (format!("bit flipped in byte {at} of {len}"), bytes)
        })
        .collect();
    damaged.push(("cut in half".to_owned(), original[..len / 2].to_vec()));
    damaged.push(("cut to its header".to_owned(), original[..12].to_vec()));
    let (mut errors, mut harmless) = (0, 0);
    for (index, (what, bytes)) in damaged.iter().enumerate() {
        overwrite(&pack, bytes);
        let (store, result) = ingest(&repo, &commit, &format!("store-{index}"));
        match result {
            Err(error) => {
                errors += 1;
                assert!(object_of(&error).is_some(), "{what}: not an object error: {error:?}");
                assert!(!store.trees().contains(&root), "{what}");
            }
            Ok(()) => {
                harmless += 1;
                overwrite(&pack, &original);
                assert_store_equals_git(&store, &repo, &commit);
            }
        }
    }
    assert!(errors >= 30, "{errors} errors and {harmless} harmless cases");
    overwrite(&pack, &original);
    let (store, result) = ingest(&repo, &commit, "repaired");
    result.unwrap();
    assert_store_equals_git(&store, &repo, &commit);
}

#[test]
fn trees_that_cannot_be_stored_are_refused_by_name() {
    let repo = Repo::init("bad-trees");
    let blob = repo.oid(&["hash-object", "-w", "--stdin"], b"content\n");
    let entry = |mode: &str, name: &[u8]| {
        let mut bytes = format!("{mode} ").into_bytes();
        bytes.extend_from_slice(name);
        bytes.push(0);
        bytes.extend_from_slice(blob.as_bytes());
        bytes
    };
    let sub = repo.oid(&["mktree"], format!("100644 blob {blob}\tfile\n").as_bytes());
    let mut padded = b"040000 dir\0".to_vec();
    padded.extend_from_slice(sub.as_bytes());
    let cut = entry("100644", b"cut");

    type Check = fn(&IngestError) -> bool;
    let cases: Vec<(&str, Vec<u8>, Check)> = vec![
        // Names stock git lists and refuses to check out, in any case.
        ("a file named .git", entry("100644", b".git"), |error| {
            matches!(error, IngestError::UnsupportedTree {
                reason: UnsupportedTree::Entry { name, error: EntryError::Name(_) },
                ..
            } if name == b".git")
        }),
        ("a file named .GiT", entry("100644", b".GiT"), |error| {
            matches!(error, IngestError::UnsupportedTree {
                reason: UnsupportedTree::Entry { name, error: EntryError::Name(_) },
                ..
            } if name == b".GiT")
        }),
        ("a symbolic link named .gitmodules", entry("120000", b".gitmodules"), |error| {
            matches!(
                error,
                IngestError::UnsupportedTree {
                    reason: UnsupportedTree::Entry { error: EntryError::GitmodulesSymlink, .. },
                    ..
                }
            )
        }),
        ("a name with a slash", entry("100644", b"a/b"), |error| {
            matches!(error, IngestError::UnsupportedTree {
                reason: UnsupportedTree::Entry {
                    name,
                    error: EntryError::Name(PathError::Separator { offset: 1 }),
                },
                ..
            } if name == b"a/b")
        }),
        ("a name that is ..", entry("100644", b".."), |error| {
            matches!(
                error,
                IngestError::UnsupportedTree {
                    reason: UnsupportedTree::Entry {
                        error: EntryError::Name(PathError::DotComponent { .. }),
                        ..
                    },
                    ..
                }
            )
        }),
        (
            "entries out of order",
            [entry("100644", b"b"), entry("100644", b"a")].concat(),
            |error| {
                matches!(
                    error,
                    IngestError::UnsupportedTree {
                        reason: UnsupportedTree::Record(RecordError::Order { index: 1 }),
                        ..
                    }
                )
            },
        ),
        ("a name used twice", [entry("100644", b"a"), entry("100755", b"a")].concat(), |error| {
            matches!(
                error,
                IngestError::UnsupportedTree {
                    reason: UnsupportedTree::Record(
                        RecordError::Order { .. } | RecordError::DuplicateName { .. }
                    ),
                    ..
                }
            )
        }),
        ("a mode with a leading zero", padded, |error| {
            matches!(error, IngestError::UnsupportedTree { reason: UnsupportedTree::Encoding, .. })
        }),
        ("an entry cut short", cut[..cut.len() - 3].to_vec(), |error| {
            matches!(
                error,
                IngestError::MalformedTree { offset: 0, error: TreeParseError::ObjectId, .. }
            )
        }),
        ("a mode that is not octal", entry("100648", b"x"), |error| {
            matches!(error, IngestError::MalformedTree { error: TreeParseError::Mode, .. })
        }),
        ("a mode of no kind", entry("10644", b"x"), |error| {
            matches!(
                error,
                IngestError::MalformedTree {
                    error: TreeParseError::UnknownMode { raw: 0o10_644 },
                    ..
                }
            )
        }),
    ];
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), LfsPolicy::Pointer).unwrap();
    let mut ingester = Ingester::new(&source, &store, options(1));
    for (label, bytes, check) in cases {
        // `--literally` stores the bytes without git's own checks.
        let bad = repo.oid(&["hash-object", "-t", "tree", "--literally", "-w", "--stdin"], &bytes);
        let listing = format!("100644 blob {blob}\tgood\n040000 tree {bad}\tnested\n");
        let root = repo.oid(&["mktree", "--missing"], listing.as_bytes());
        let commit = repo.oid(&["commit-tree", "-m", label, &root.to_string()], b"");
        if label.contains(".git") || label.contains(".GiT") {
            // Stock git agrees that this tree cannot be checked out.
            let index = repo.beside("scratch-index");
            let output = format!("--index-output={}", index.display());
            let (ok, _, said) =
                git_raw(&repo.path(), &["read-tree", &output, &root.to_string()], b"");
            assert!(!ok && said.contains("invalid path"), "{label}: git read-tree: {said}");
        }
        let error = ingester.ingest_commit(&commit).unwrap_err();
        assert!(check(&error), "{label}: {error:?}");
        assert_eq!(object_of(&error), Some(bad), "{label}");
        match &error {
            IngestError::UnsupportedTree { location, .. }
            | IngestError::MalformedTree { location, .. } => {
                let location = location.as_ref().unwrap();
                assert_eq!((location.commit, &location.path[..]), (commit, &b"nested"[..]));
            }
            _ => unreachable!(),
        }
        assert!(error.to_string().contains(&format!("{commit}:nested")), "{error}");
        assert!(!store.trees().contains(&root), "{label}");
        assert!(!store.trees().contains(&bad), "{label}");
    }

    // The failures came after the blob was stored (a tree is only refused
    // when its record is built), and the blob stays: a commit that can be
    // stored finds it there and reads one tree.
    let root = repo.oid(&["mktree"], format!("100644 blob {blob}\tgood\n").as_bytes());
    let commit = repo.oid(&["commit-tree", "-m", "good", &root.to_string()], b"");
    let stats = ingester.ingest_commit(&commit).unwrap();
    assert_eq!((stats.trees_read, stats.blob_headers_read, stats.blobs_read), (1, 0, 0));
    assert_store_equals_git(&store, &repo, &commit);
}
