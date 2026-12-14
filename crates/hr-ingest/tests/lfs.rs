//! The two LFS policies on a repository with hand-made pointer files, a
//! `.gitattributes` file that says which paths git-lfs filters, and a
//! hand-made LFS object directory. `tests/review_git.rs` compares the
//! `Resolve` policy with the files of a real git-lfs checkout.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};

use hr_core::{ContentId, LfsPointer, LfsPointerError, Oid, Sha256};
use hr_ingest::{
    IngestError, IngestOptions, IngestStats, IngestStore, Ingester, LfsObjectState, LfsPolicy,
    SourceRepo,
};
use sha2::Digest;

use common::{
    Change, Closure, Repo, Resolved, assert_reads_equal, compare_with_git, content, options, write,
    write_mode,
};

/// An LFS object: its content, its pointer and where git-lfs keeps it.
struct Object {
    content: Vec<u8>,
    pointer: LfsPointer,
    path: PathBuf,
}

impl Object {
    fn new(repo: &Repo, content: Vec<u8>) -> Object {
        let sha256 = Sha256::from_bytes(sha2::Sha256::digest(&content).into());
        let hex = sha256.to_string();
        let path = lfs_dir(repo).join("objects").join(&hex[..2]).join(&hex[2..4]).join(&hex);
        Object { pointer: LfsPointer { sha256, size: content.len() as u64 }, content, path }
    }

    /// Puts the object where git-lfs would.
    fn place(&self) {
        std::fs::create_dir_all(self.path.parent().unwrap()).unwrap();
        std::fs::write(&self.path, &self.content).unwrap();
    }

    fn pointer_bytes(&self) -> Vec<u8> {
        self.pointer.encode()
    }
}

fn lfs_dir(repo: &Repo) -> PathBuf {
    repo.git_dir().join("lfs")
}

struct Fixture {
    repo: Repo,
    commit: Oid,
    large: Object,
    small: Object,
    empty: Object,
    /// What the store must show under the `Resolve` policy.
    resolved: Resolved,
}

/// What the fixture's `.gitattributes` says: every `.bin` file and the
/// one tool are LFS files, as `git lfs track` would have written it.
const ATTRIBUTES: &str = "*.bin filter=lfs diff=lfs merge=lfs -text\nbin/tool filter=lfs\n";

fn changes(large: &Object, small: &Object, empty: &Object) -> Vec<Change> {
    vec![
        write(".gitattributes", ATTRIBUTES),
        write("assets/model.bin", large.pointer_bytes()),
        // The same pointer at a second path: one blob, one object.
        write("assets/copy.bin", large.pointer_bytes()),
        write_mode("bin/tool", 0o100_755, small.pointer_bytes()),
        write("assets/empty.bin", empty.pointer_bytes()),
        // A symlink whose target text is a pointer: git-lfs never
        // filters a link, so it stays what it is under both policies.
        write_mode("link-not-a-pointer", 0o120_000, small.pointer_bytes()),
        write("docs/readme.md", content(1, 5000)),
        // Ordinary files of a size a pointer could have, and files too
        // short to be one. None is at a path git-lfs filters.
        write("docs/small.txt", content(2, 130)),
        write("docs/tiny.txt", content(4, 60)),
        write("docs/short.txt", "hi\n"),
        write("docs/long.txt", content(5, 1025)),
    ]
}

fn fixture(label: &str) -> Fixture {
    let repo = Repo::init(label);
    let large = Object::new(&repo, content(6, 50_000));
    let small = Object::new(&repo, b"small lfs\n".to_vec());
    let empty = Object::new(&repo, Vec::new());
    for object in [&large, &small, &empty] {
        object.place();
    }
    let commit = repo.commit(changes(&large, &small, &empty));
    let mut resolved = Resolved::new();
    for object in [&large, &small, &empty] {
        let blob = repo.oid(&["hash-object", "--stdin"], &object.pointer_bytes());
        resolved.insert(blob, (object.pointer.sha256, object.content.clone()));
    }
    Fixture { repo, commit, large, small, empty, resolved }
}

fn resolve_policy(repo: &Repo) -> LfsPolicy {
    LfsPolicy::Resolve { lfs_dir: lfs_dir(repo) }
}

fn assert_equals_git(store: &IngestStore, fixture: &Fixture, commit: &Oid, resolved: &Resolved) {
    let differences = compare_with_git(store, &fixture.repo, commit, resolved);
    assert!(differences.is_empty(), "store differs from git:\n{}", differences.join("\n"));
}

fn without_time(stats: IngestStats) -> IngestStats {
    IngestStats { elapsed: Default::default(), ..stats }
}

#[test]
fn the_pointer_policy_stores_pointers_as_the_blobs_they_are() {
    let fixture = fixture("pointer");
    let source = SourceRepo::open(&fixture.repo.path()).unwrap();
    let store = IngestStore::open(&fixture.repo.beside("store"), LfsPolicy::default()).unwrap();
    assert_eq!(store.lfs(), &LfsPolicy::Pointer);
    let stats = Ingester::new(&source, &store, options(2)).ingest_commit(&fixture.commit).unwrap();
    // Every file is its git blob: size and content of the pointer text.
    assert_equals_git(&store, &fixture, &fixture.commit, &Resolved::new());
    // No blob was parsed, no LFS object looked for.
    assert_reads_equal(&stats, &Closure::of(&fixture.repo, &fixture.commit), "pointer policy");
    for object in [&fixture.large, &fixture.small, &fixture.empty] {
        assert!(!store.blobs().contains(&ContentId::Lfs(object.pointer.sha256)));
    }
    // The checker would notice resolved content, and its absence.
    let differences = compare_with_git(&store, &fixture.repo, &fixture.commit, &fixture.resolved);
    assert!(differences.iter().any(|d| d.contains("assets/model.bin")), "{differences:?}");
}

#[test]
fn the_resolve_policy_stores_the_content_pointers_name() {
    let fixture = fixture("resolve");
    let repo = &fixture.repo;
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(repo)).unwrap();
    let mut ingester = Ingester::new(&source, &store, options(2));
    let before = repo.fingerprint();
    let stats = ingester.ingest_commit(&fixture.commit).unwrap();
    // Asking stock git about the attributes wrote nothing to the source,
    // and left no lock behind in its directory.
    assert_eq!(repo.fingerprint(), before, "the ingest changed the source repository");
    assert_equals_git(&store, &fixture, &fixture.commit, &fixture.resolved);

    // Git objects read: exactly the commit's, as under the other policy.
    let closure = Closure::of(repo, &fixture.commit);
    assert_eq!(stats.trees_read, closure.trees.len() as u64);
    assert_eq!(stats.blobs_read, closure.blobs.len() as u64);
    assert_eq!(stats.blob_headers_read, closure.blobs.len() as u64);
    // Git was asked about the regular files that are long enough to be a
    // pointer (114 bytes): the four pointer files, readme.md, small.txt
    // and long.txt. Not the symlink, not tiny.txt, short.txt or
    // `.gitattributes` itself.
    assert_eq!(stats.lfs_attribute_queries, 7);
    // Read back: the blobs at the paths git-lfs filters, each once. Two
    // paths share the large pointer.
    assert_eq!(stats.lfs_probes, 3);
    assert_eq!(stats.lfs_pointers, 3);
    assert_eq!((stats.lfs_objects_read, stats.lfs_objects_inserted), (3, 3));
    assert_eq!(stats.lfs_bytes, 50_000 + 10);
    assert_eq!(stats.objects_read(), (closure.trees.len() + closure.blobs.len() + 3) as u64);

    // The entry of a resolved file: real size, the LFS id, and the
    // pointer blob's oid, which is what git has for the path.
    let trees = store.trees().snapshot();
    let assets = *trees.lookup(&repo.tree_of(&fixture.commit), b"assets").unwrap().unwrap().oid();
    let model = trees.lookup(&assets, b"model.bin").unwrap().unwrap();
    assert_eq!(model.size(), 50_000);
    assert_eq!(model.lfs(), Some(&fixture.large.pointer.sha256));
    assert_eq!(model.content_id(), Some(ContentId::Lfs(fixture.large.pointer.sha256)));
    let empty = trees.lookup(&assets, b"empty.bin").unwrap().unwrap();
    assert_eq!((empty.size(), empty.lfs()), (0, Some(&fixture.empty.pointer.sha256)));
    drop(trees);
    assert_eq!(store.blobs().snapshot().verify(1).unwrap(), closure.blobs.len() as u64 + 3);

    // Twice writes nothing and reads no file. Under `Resolve` it is not
    // a no-op: no tree record is taken on trust, so every tree is read
    // and git is asked again, and each record equals the stored one.
    //
    // (Until round 3 of the review this test required
    // `commits_present: 1` and nothing read. That was the walk stopping
    // at a held tree, which is what showed a later commit with the
    // answers of an older one; see
    // `a_held_tree_under_other_attributes_is_refused_by_the_calls_a_server_makes`.)
    let again = ingester.ingest_commit(&fixture.commit).unwrap();
    let checked = IngestStats {
        commits: 1,
        trees_read: closure.trees.len() as u64,
        lfs_attribute_queries: 7,
        lfs_probes: 3,
        lfs_pointers: 3,
        ..IngestStats::default()
    };
    assert_eq!(without_time(again), checked);

    // A child that edits one ordinary file beside the pointers and adds a
    // known pointer at a new path: the LFS objects are in the store and
    // are not read again, even with the object directory gone.
    std::fs::rename(lfs_dir(repo), repo.beside("lfs-moved-away")).unwrap();
    let child = repo.commit(vec![
        write("docs/readme.md", content(7, 4000)),
        write("assets/third.bin", fixture.large.pointer_bytes()),
    ]);
    let stats = ingester.ingest_commit(&child).unwrap();
    assert_equals_git(&store, &fixture, &child, &fixture.resolved);
    // Every tree of the child is read (root, assets, bin, docs); the
    // three that changed are stored, and the one new file is read.
    assert_eq!((stats.trees_read, stats.trees_inserted), (4, 3));
    assert_eq!((stats.blobs_read, stats.blob_headers_read), (1, 1));
    // The files of the commit that are long enough: four in `assets`,
    // one in `bin`, three in `docs`. Five of them are filtered, and
    // their three distinct blobs are read back from the blob store, not
    // from git. (This used to be 7 and 2: `bin` was a held tree and was
    // not looked at.)
    assert_eq!(stats.lfs_attribute_queries, 8);
    assert_eq!((stats.lfs_probes, stats.lfs_pointers), (3, 3));
    assert_eq!((stats.lfs_objects_read, stats.lfs_objects_inserted, stats.lfs_bytes), (0, 0, 0));
}

#[test]
fn a_missing_lfs_object_is_an_error_that_lists_what_is_missing() {
    let fixture = fixture("lfs-missing");
    let repo = &fixture.repo;
    let root = repo.tree_of(&fixture.commit);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(repo)).unwrap();
    let mut ingester = Ingester::new(&source, &store, options(1));
    let pointer_blob =
        |object: &Object| repo.oid(&["hash-object", "--stdin"], &object.pointer_bytes());

    // Two objects are not there: one absent, one cut short.
    std::fs::remove_file(&fixture.large.path).unwrap();
    std::fs::write(&fixture.small.path, b"small").unwrap();
    let error = ingester.ingest_commit(&fixture.commit).unwrap_err();
    let IngestError::LfsUnresolved(unresolved) = &error else {
        panic!("expected unresolved LFS objects, got {error:?}");
    };
    assert!(unresolved.unsupported.is_empty());
    let mut missing = unresolved.missing.clone();
    missing.sort_by_key(|object| object.size);
    assert_eq!(missing.len(), 2, "each object once, though one has two pointers: {missing:?}");
    assert_eq!(missing[0].sha256, fixture.small.pointer.sha256);
    assert_eq!(missing[0].state, LfsObjectState::WrongSize { found: 5 });
    assert_eq!(missing[0].path, fixture.small.path);
    assert_eq!(missing[0].pointer, pointer_blob(&fixture.small));
    assert_eq!(
        (missing[0].location.commit, &missing[0].location.path[..]),
        (fixture.commit, &b"bin/tool"[..])
    );
    assert_eq!(missing[1].sha256, fixture.large.pointer.sha256);
    assert_eq!((missing[1].size, missing[1].state), (50_000, LfsObjectState::Absent));
    assert!(
        [&b"assets/model.bin"[..], b"assets/copy.bin"].contains(&&missing[1].location.path[..]),
        "{:?}",
        missing[1].location
    );
    let text = error.to_string();
    assert!(text.starts_with("2 LFS object(s) are missing"), "{text}");
    assert!(text.contains(&fixture.large.pointer.sha256.to_string()), "{text}");
    assert!(text.contains(&format!("{} has 5 bytes", fixture.small.path.display())), "{text}");
    // No silent fallback: nothing of the commit's trees is visible, and
    // no LFS object was stored.
    assert!(!store.trees().contains(&root));
    assert!(!store.blobs().contains(&ContentId::Lfs(fixture.empty.pointer.sha256)));

    // One object back: the error lists the other only.
    fixture.small.place();
    match ingester.ingest_commit(&fixture.commit) {
        Err(IngestError::LfsUnresolved(unresolved)) => {
            assert_eq!(unresolved.missing.len(), 1);
            assert_eq!(unresolved.missing[0].sha256, fixture.large.pointer.sha256);
        }
        other => panic!("expected one unresolved LFS object, got {other:?}"),
    }
    assert!(!store.trees().contains(&root));

    // The right length and the wrong content: caught by its SHA-256.
    let mut forged = fixture.large.content.clone();
    forged[100] ^= 1;
    std::fs::create_dir_all(fixture.large.path.parent().unwrap()).unwrap();
    std::fs::write(&fixture.large.path, &forged).unwrap();
    match ingester.ingest_commit(&fixture.commit) {
        Err(IngestError::LfsObjectCorrupt { sha256, path, actual }) => {
            assert_eq!((sha256, &path), (fixture.large.pointer.sha256, &fixture.large.path));
            assert_eq!(actual, Sha256::from_bytes(sha2::Sha256::digest(&forged).into()));
        }
        other => panic!("expected a corrupt LFS object, got {other:?}"),
    }
    assert!(!store.trees().contains(&root));
    assert!(!store.blobs().contains(&ContentId::Lfs(fixture.large.pointer.sha256)));

    // Everything in place: the ingest completes, reading from git only
    // what the failed attempts had not stored (nothing: blobs go first).
    fixture.large.place();
    let stats = ingester.ingest_commit(&fixture.commit).unwrap();
    assert_equals_git(&store, &fixture, &fixture.commit, &fixture.resolved);
    assert_eq!((stats.blobs_read, stats.lfs_objects_read), (0, 3));
}

#[test]
fn a_pointer_must_state_the_size_its_object_has() {
    // Two pointers name one object, and one of them states a size the
    // object does not have. An entry made from it would report a size its
    // content does not have, so it is unresolved: with the honest pointer
    // met first in the same commit (`bin/tool` comes before `zz`), and
    // with the object already in the store.
    let fixture = fixture("lfs-size");
    let repo = &fixture.repo;
    let lying = LfsPointer { sha256: fixture.small.pointer.sha256, size: 11 };
    let commit = repo.commit(vec![write("zz/lying.bin", lying.encode())]);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let expect_wrong_size = |result: Result<IngestStats, IngestError>| match result {
        Err(IngestError::LfsUnresolved(unresolved)) => {
            assert_eq!(unresolved.missing.len(), 1, "{unresolved:?}");
            let missing = &unresolved.missing[0];
            assert_eq!((missing.sha256, missing.size), (lying.sha256, 11));
            assert_eq!(missing.state, LfsObjectState::WrongSize { found: 10 });
            assert_eq!(missing.location.path, b"zz/lying.bin");
        }
        other => panic!("expected a pointer with a wrong size, got {other:?}"),
    };

    let store = IngestStore::open(&repo.beside("both-new"), resolve_policy(repo)).unwrap();
    let mut ingester = Ingester::new(&source, &store, options(1));
    expect_wrong_size(ingester.ingest_commit(&commit));
    assert!(!store.trees().contains(&repo.tree_of(&commit)));

    let store = IngestStore::open(&repo.beside("object-held"), resolve_policy(repo)).unwrap();
    let mut ingester = Ingester::new(&source, &store, options(1));
    ingester.ingest_commit(&fixture.commit).unwrap();
    assert!(store.blobs().contains(&ContentId::Lfs(lying.sha256)));
    expect_wrong_size(ingester.ingest_commit(&commit));
    assert!(!store.trees().contains(&repo.tree_of(&commit)));
}

/// Spellings of a pointer that are not the canonical one. What git-lfs
/// 3.8.1 does with each was recorded with `git lfs smudge` (hr-core's
/// `tests/lfs.rs` repeats that comparison): it smudges the first two,
/// passes the third and fourth through, and fails on the fifth. The
/// store must show the first four as a checkout does and refuse the
/// fifth by name.
#[test]
fn odd_pointer_spellings_are_treated_as_git_lfs_treats_them() {
    let fixture = fixture("lfs-odd");
    let repo = &fixture.repo;
    let canonical = String::from_utf8(fixture.small.pointer_bytes()).unwrap();
    let trailing = format!("{canonical}\n");
    let padded = canonical.replace("size 10", "size 010");
    // An extension line whose value is not an object id: git-lfs does
    // not decode the blob, so it is no pointer.
    let broken = canonical.replace("\noid ", "\next-0-foo sha256:0000\noid ");
    let prose = "version 2 of the plan\noid sha256:nope\nsize 10\n";
    let smudged = vec![
        write("odd/trailing.bin", &trailing),
        write("odd/size.bin", &padded),
        write("odd/broken-extension.bin", &broken),
        write("odd/prose.bin", prose),
    ];
    let commit = repo.commit(smudged);
    let blob = |text: &str| repo.oid(&["hash-object", "--stdin"], text.as_bytes());
    let source = SourceRepo::open(&repo.path()).unwrap();

    let store = IngestStore::open(&repo.beside("resolve"), resolve_policy(repo)).unwrap();
    let mut ingester = Ingester::new(&source, &store, options(1));
    ingester.ingest_commit(&commit).unwrap();
    // The two odd spellings show the object; the other two are blobs.
    let mut resolved = fixture.resolved.clone();
    for text in [&trailing, &padded] {
        resolved.insert(blob(text), (fixture.small.pointer.sha256, fixture.small.content.clone()));
    }
    assert_equals_git(&store, &fixture, &commit, &resolved);

    // A well-formed extension line makes a pointer whose content only
    // the extension's program can produce: refused, by path.
    let extended = canonical
        .replace("\noid ", &format!("\next-0-foo sha256:{}\noid ", fixture.large.pointer.sha256));
    let with_extension = repo.commit(vec![write("odd/extended.bin", &extended)]);
    let error = ingester.ingest_commit(&with_extension).unwrap_err();
    let IngestError::LfsUnresolved(unresolved) = &error else {
        panic!("expected an unresolved pointer, got {error:?}");
    };
    assert!(unresolved.missing.is_empty(), "{unresolved:?}");
    let found: Vec<(Vec<u8>, Oid, LfsPointerError)> = unresolved
        .unsupported
        .iter()
        .map(|pointer| (pointer.location.path.clone(), pointer.blob, pointer.error))
        .collect();
    assert_eq!(
        found,
        [(b"odd/extended.bin".to_vec(), blob(&extended), LfsPointerError::Extension)]
    );
    assert!(error.to_string().contains(&format!("{with_extension}:odd/extended.bin")), "{error}");
    assert!(!store.trees().contains(&repo.tree_of(&with_extension)));

    // Under the pointer policy they are blobs like any other.
    let store = IngestStore::open(&repo.beside("pointer"), LfsPolicy::Pointer).unwrap();
    Ingester::new(&source, &store, options(1)).ingest_commit(&with_extension).unwrap();
    assert_equals_git(&store, &fixture, &with_extension, &Resolved::new());
}

/// Which files are LFS files is the commit's attributes' to say, path by
/// path, as stock git reads them: a pattern in a nested `.gitattributes`
/// overrides the one above it, an unset attribute wins, and pointer text
/// at a path without the attribute is a file like any other.
#[test]
fn only_the_paths_git_lfs_filters_are_resolved() {
    let fixture = fixture("lfs-attributes");
    let repo = &fixture.repo;
    let pointer = fixture.small.pointer_bytes();
    let commit = repo.commit(vec![
        // Unset below `docs`: the root's `*.bin` rule does not apply.
        write("docs/.gitattributes", "*.bin -filter\n"),
        write("docs/example.bin", &pointer),
        // Another filter below `other`.
        write("other/.gitattributes", "*.bin filter=crypt\n"),
        write("other/secret.bin", &pointer),
        // Everything below `vendor` is an LFS file: a pointer is
        // resolved, a file that is no pointer is passed through.
        write("vendor/.gitattributes", "* filter=lfs\n"),
        write("vendor/lib", &pointer),
        write("vendor/notes", content(8, 400)),
        // Pointer text where no rule names the path.
        write("notes/pointer.txt", &pointer),
        // A directory rule from the root file.
        write("deep/a/b/c.bin", &pointer),
    ]);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(repo)).unwrap();
    Ingester::new(&source, &store, options(2)).ingest_commit(&commit).unwrap();

    let trees = store.trees().snapshot();
    let shown = |path: &str| {
        let mut tree = repo.tree_of(&commit);
        let mut parts = path.split('/').peekable();
        loop {
            let name = parts.next().unwrap();
            let entry = trees.lookup(&tree, name.as_bytes()).unwrap().unwrap();
            if parts.peek().is_none() {
                return (entry.size(), entry.lfs().copied());
            }
            tree = *entry.oid();
        }
    };
    let as_object = (10, Some(fixture.small.pointer.sha256));
    let as_blob = (pointer.len() as u64, None);
    assert_eq!(shown("bin/tool"), as_object);
    assert_eq!(shown("vendor/lib"), as_object);
    assert_eq!(shown("deep/a/b/c.bin"), as_object);
    assert_eq!(shown("docs/example.bin"), as_blob);
    assert_eq!(shown("other/secret.bin"), as_blob);
    assert_eq!(shown("notes/pointer.txt"), as_blob);
    assert_eq!(shown("vendor/notes"), (400, None));
    // And the answers are the ones stock git gives for those paths.
    let asked = "bin/tool\0vendor/lib\0deep/a/b/c.bin\0docs/example.bin\0other/secret.bin\0notes/pointer.txt\0vendor/notes\0";
    let source_arg = format!("--source={commit}");
    let answers =
        repo.git(&["check-attr", &source_arg, "-z", "--stdin", "filter"], asked.as_bytes());
    let values: Vec<&[u8]> = answers.split(|&b| b == 0).skip(2).step_by(3).collect();
    assert_eq!(values, [&b"lfs"[..], b"lfs", b"lfs", b"unset", b"crypt", b"unspecified", b"lfs"]);
}

/// A commit without any `.gitattributes` file: stock git is asked all
/// the same, because only git knows every source of attributes. Here it
/// answers that nothing is filtered, and pointer text stays text.
///
/// (This test used to require that git was not asked at all. That was
/// the hand-made rule "no `.gitattributes` above a file, no attributes",
/// which is false for `core.attributesFile` of the repository
/// configuration; the review refuted it and the rule is gone.)
#[test]
fn a_commit_without_attributes_resolves_nothing() {
    let repo = Repo::init("lfs-no-attributes");
    let pointer = LfsPointer { sha256: Sha256::from_bytes([7; 32]), size: 1234 }.encode();
    let commit = repo.commit(vec![
        write("assets/model.bin", &pointer),
        write("docs/readme.md", content(1, 5000)),
    ]);
    assert_eq!(
        filters(&repo, &commit, &["assets/model.bin", "docs/readme.md"]),
        ["unspecified", "unspecified"],
        "stock git"
    );
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(&repo)).unwrap();
    let stats = Ingester::new(&source, &store, options(1)).ingest_commit(&commit).unwrap();
    // Both files are long enough to be a pointer, so git is asked about
    // both; no blob is read back.
    assert_eq!(
        (stats.lfs_attribute_queries, stats.lfs_probes, stats.lfs_pointers, stats.lfs_objects_read),
        (2, 0, 0, 0)
    );
    let differences = compare_with_git(&store, &repo, &commit, &Resolved::new());
    assert!(differences.is_empty(), "{differences:?}");

    // A commit without a file that could be a pointer starts no git.
    let short = repo.commit(vec![
        common::delete("assets/model.bin"),
        common::delete("docs/readme.md"),
        write("short.txt", "hi\n"),
    ]);
    let stats = Ingester::new(&source, &store, options(1)).ingest_commit(&short).unwrap();
    assert_eq!(stats.lfs_attribute_queries, 0);

    // The repository's own `info/attributes` counts as stock git counts
    // it: with it, the same path is an LFS file, and its object is missing.
    std::fs::create_dir_all(repo.git_dir().join("info")).unwrap();
    std::fs::write(repo.git_dir().join("info/attributes"), "*.bin filter=lfs\n").unwrap();
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store-2"), resolve_policy(&repo)).unwrap();
    match Ingester::new(&source, &store, options(1)).ingest_commit(&commit) {
        Err(IngestError::LfsUnresolved(unresolved)) => {
            assert_eq!(unresolved.missing.len(), 1);
            assert_eq!(unresolved.missing[0].location.path, b"assets/model.bin");
        }
        other => panic!("expected a missing LFS object, got {other:?}"),
    }
}

/// A tree record is keyed by the tree alone, and under `Resolve` its
/// answers belong to the place the tree stood at when it was stored.
/// When a later commit gives the same tree other attributes, a stock
/// checkout shows other content for it than the stored record does. The
/// store has one record per tree, so the later commit is refused by
/// name, by `ingest_commit` as by `repair_commit`, and the commit the
/// record was made for stays whole.
///
/// (Until round 3 of the review this test pinned a gap: it required
/// `ingest_commit` to return success here and the comparison with git to
/// find a difference. The gap is closed, so the test now requires the
/// refusal.)
#[test]
fn a_held_tree_is_not_shown_with_the_answers_of_another_commit() {
    let fixture = fixture("lfs-context");
    let repo = &fixture.repo;
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(repo)).unwrap();
    let mut ingester = Ingester::new(&source, &store, options(1));
    ingester.ingest_commit(&fixture.commit).unwrap();

    // The attributes change at the root; `assets` and `bin` do not.
    let untracked = repo.commit(vec![write(".gitattributes", "# nothing is an LFS file now\n")]);
    assert_eq!(
        repo.ls_tree(&untracked).iter().find(|listed| listed.path == b"assets").map(|l| l.oid),
        repo.ls_tree(&fixture.commit).iter().find(|listed| listed.path == b"assets").map(|l| l.oid),
        "the fixture needs an unchanged subtree"
    );
    // A stock checkout of this commit has pointer text in `assets` and
    // `bin`; the records the store holds for those trees show objects.
    for attempt in ["ingest_commit", "repair_commit"] {
        let result = if attempt == "ingest_commit" {
            ingester.ingest_commit(&untracked)
        } else {
            ingester.repair_commit(&untracked)
        };
        match result {
            Err(IngestError::LfsAnswersDiffer { tree, location }) => {
                assert_eq!(location.commit, untracked, "{attempt}");
                let listed = repo.ls_tree(&untracked);
                let named = listed.iter().find(|l| l.oid == tree).expect("a tree of the commit");
                assert!([&b"assets"[..], b"bin"].contains(&&named.path[..]), "{:?}", named.path);
            }
            other => panic!("{attempt}: expected differing LFS answers, got {other:?}"),
        }
        assert!(!store.trees().contains(&repo.tree_of(&untracked)), "{attempt}");
    }
    // The commit it was first ingested for is whole, and shown as a
    // stock checkout has it.
    ingester.repair_commit(&fixture.commit).unwrap();
    assert_equals_git(&store, &fixture, &fixture.commit, &fixture.resolved);
}

/// What stock `git check-attr --source=<commit>` says the `filter`
/// attribute of each path is.
fn filters(repo: &Repo, commit: &Oid, paths: &[&str]) -> Vec<String> {
    let asked: String = paths.iter().map(|path| format!("{path}\0")).collect();
    let source_arg = format!("--source={commit}");
    let answers =
        repo.git(&["check-attr", &source_arg, "-z", "--stdin", "filter"], asked.as_bytes());
    answers
        .split(|&b| b == 0)
        .skip(2)
        .step_by(3)
        .map(|value| String::from_utf8_lossy(value).into_owned())
        .collect()
}

/// One tree object at two places of one commit, and stock git gives the
/// pointer in it `filter=lfs` at one place only. A tree record holds one
/// answer, so the commit cannot be stored as a stock checkout has it:
/// the ingest fails and names the tree, whichever place the walk meets
/// first, and so does the repair walk.
#[test]
fn one_tree_at_two_places_with_different_answers_is_refused() {
    for attr_dir in ["assets", "media"] {
        let repo = Repo::init(&format!("lfs-two-places-{attr_dir}"));
        let object = Object::new(&repo, content(9, 4000));
        object.place();
        let with_rule = format!("{attr_dir}/pack/a.bin");
        let commit = repo.commit(vec![
            write(format!("{attr_dir}/.gitattributes"), "*.bin filter=lfs\n"),
            write(&with_rule, object.pointer_bytes()),
            write("docs/pack/a.bin", object.pointer_bytes()),
        ]);
        let pack = repo.oid(&["rev-parse", &format!("{commit}:docs/pack")], b"");
        assert_eq!(pack, repo.oid(&["rev-parse", &format!("{commit}:{attr_dir}/pack")], b""));
        assert_eq!(
            filters(&repo, &commit, &[&with_rule, "docs/pack/a.bin"]),
            ["lfs", "unspecified"],
            "stock git"
        );

        let source = SourceRepo::open(&repo.path()).unwrap();
        let store = IngestStore::open(&repo.beside("store"), resolve_policy(&repo)).unwrap();
        let mut ingester = Ingester::new(&source, &store, options(1));
        for attempt in ["ingest_commit", "repair_commit"] {
            let result = if attempt == "ingest_commit" {
                ingester.ingest_commit(&commit)
            } else {
                ingester.repair_commit(&commit)
            };
            match result {
                Err(IngestError::LfsAnswersDiffer { tree, location }) => {
                    assert_eq!((tree, location.commit), (pack, commit), "{attr_dir}, {attempt}");
                    let places = [format!("{attr_dir}/pack").into_bytes(), b"docs/pack".to_vec()];
                    assert!(places.contains(&location.path), "{:?}", location.path);
                }
                other => panic!("{attr_dir}, {attempt}: expected differing answers, got {other:?}"),
            }
            assert!(!store.trees().contains(&repo.tree_of(&commit)), "{attr_dir}, {attempt}");
        }
    }
}

/// One tree object at two places is no reason to refuse a commit: when
/// stock git gives both places the same answer, or the file is not a
/// pointer, the one record is right for both.
#[test]
fn one_tree_at_two_places_with_one_answer_is_stored() {
    let repo = Repo::init("lfs-two-places-same");
    let object = Object::new(&repo, content(9, 4000));
    object.place();
    let plain = content(10, 300);
    let commit = repo.commit(vec![
        // Both copies of `pack` are under the rule.
        write("assets/.gitattributes", "*.bin filter=lfs\n"),
        write("assets/pack/a.bin", object.pointer_bytes()),
        write("assets/more/pack/a.bin", object.pointer_bytes()),
        // The two copies of `text` get different answers, and the file is
        // no pointer: git-lfs passes it through at either place.
        write("assets/text/b.bin", &plain),
        write("docs/text/b.bin", &plain),
    ]);
    assert_eq!(
        filters(
            &repo,
            &commit,
            &[
                "assets/pack/a.bin",
                "assets/more/pack/a.bin",
                "assets/text/b.bin",
                "docs/text/b.bin"
            ]
        ),
        ["lfs", "lfs", "lfs", "unspecified"],
        "stock git"
    );
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(&repo)).unwrap();
    let mut ingester = Ingester::new(&source, &store, options(1));
    let stats = ingester.ingest_commit(&commit).unwrap();
    assert_eq!(stats.lfs_pointers, 1);
    let mut resolved = Resolved::new();
    let blob = repo.oid(&["hash-object", "--stdin"], &object.pointer_bytes());
    resolved.insert(blob, (object.pointer.sha256, object.content.clone()));
    let differences = compare_with_git(&store, &repo, &commit, &resolved);
    assert!(differences.is_empty(), "{differences:?}");
    ingester.repair_commit(&commit).unwrap();
}

/// Two commits of one range: the second takes the rule away and leaves
/// the directory with the pointer untouched, so the same tree needs two
/// records. The range fails at the second commit and names the tree; the
/// first commit is complete and shown as a stock checkout has it.
#[test]
fn one_tree_under_two_commits_of_a_range_with_different_answers_is_refused() {
    let repo = Repo::init("lfs-two-commits");
    let object = Object::new(&repo, content(9, 4000));
    object.place();
    let first = repo.commit(vec![
        write(".gitattributes", "*.bin filter=lfs\n"),
        write("d/a.bin", object.pointer_bytes()),
    ]);
    let second = repo.commit(vec![write(".gitattributes", "# no rule any more\n")]);
    let d = repo.oid(&["rev-parse", &format!("{first}:d")], b"");
    assert_eq!(d, repo.oid(&["rev-parse", &format!("{second}:d")], b""));
    assert_eq!(filters(&repo, &first, &["d/a.bin"]), ["lfs"], "stock git");
    assert_eq!(filters(&repo, &second, &["d/a.bin"]), ["unspecified"], "stock git");

    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(&repo)).unwrap();
    let mut ingester = Ingester::new(&source, &store, options(1));
    match ingester.ingest_range(None, &second) {
        Err(IngestError::LfsAnswersDiffer { tree, location }) => {
            assert_eq!((tree, location.commit, &location.path[..]), (d, second, &b"d"[..]));
        }
        other => panic!("expected differing answers, got {other:?}"),
    }
    assert!(!store.trees().contains(&repo.tree_of(&second)));
    let mut resolved = Resolved::new();
    let blob = repo.oid(&["hash-object", "--stdin"], &object.pointer_bytes());
    resolved.insert(blob, (object.pointer.sha256, object.content.clone()));
    let differences = compare_with_git(&store, &repo, &first, &resolved);
    assert!(differences.is_empty(), "{differences:?}");
}

/// Git warns once for every negated pattern of a `.gitattributes` file,
/// on standard error, and answers on standard output. Thousands of
/// warnings are more than a pipe holds; the ingest must take the answer
/// all the same.
#[test]
fn an_ingest_returns_when_git_warns_more_than_a_pipe_holds() {
    let repo = Repo::init("lfs-warnings");
    let attributes: String = (0..3000).map(|i| format!("!negated{i}.bin filter=lfs\n")).collect();
    let commit =
        repo.commit(vec![write(".gitattributes", attributes), write("data.bin", content(2, 200))]);
    assert_eq!(filters(&repo, &commit, &["data.bin"]), ["unspecified"], "stock git");
    let (repo_path, store_path, policy) =
        (repo.path(), repo.beside("store"), resolve_policy(&repo));
    let (sender, receiver) = std::sync::mpsc::channel();
    std::thread::spawn(move || {
        let source = SourceRepo::open(&repo_path).unwrap();
        let store = IngestStore::open(&store_path, policy).unwrap();
        let result = Ingester::new(&source, &store, options(1)).ingest_commit(&commit);
        let _ = sender.send(result.map(|stats| (stats.lfs_attribute_queries, stats.lfs_pointers)));
    });
    match receiver.recv_timeout(std::time::Duration::from_secs(60)) {
        Ok(result) => assert_eq!(result.unwrap(), (2, 0)),
        Err(_) => {
            // The thread is still blocked on git; the repository must
            // outlive it.
            std::mem::forget(repo);
            panic!("the ingest had not returned after 60 s");
        }
    }
}

/// The repository's own configuration can name an attribute file
/// (`core.attributesFile`). Stock git reads it for a commit that has no
/// `.gitattributes` file at all, so the store must show the content.
#[test]
fn the_attribute_file_of_the_repository_configuration_counts() {
    let repo = Repo::init("lfs-config-attributes");
    let object = Object::new(&repo, content(8, 4000));
    object.place();
    let attributes = repo.beside("attributes");
    std::fs::write(&attributes, "*.bin filter=lfs\n").unwrap();
    repo.git(&["config", "core.attributesFile", attributes.to_str().unwrap()], b"");
    let commit = repo.commit(vec![
        write("dir/a.bin", object.pointer_bytes()),
        write("dir/readme.txt", "hello\n"),
    ]);
    assert_eq!(filters(&repo, &commit, &["dir/a.bin"]), ["lfs"], "stock git");

    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(&repo)).unwrap();
    let stats = Ingester::new(&source, &store, options(1)).ingest_commit(&commit).unwrap();
    assert_eq!((stats.lfs_attribute_queries, stats.lfs_pointers), (1, 1));
    let mut resolved = Resolved::new();
    let blob = repo.oid(&["hash-object", "--stdin"], &object.pointer_bytes());
    resolved.insert(blob, (object.pointer.sha256, object.content.clone()));
    let differences = compare_with_git(&store, &repo, &commit, &resolved);
    assert!(differences.is_empty(), "{differences:?}");
}

/// A shell script in `dir` that stands in for git. A child process
/// writes it: a file this process had open for writing could still be
/// open in a child another test thread is starting, and then it cannot
/// be executed.
fn fake_git(dir: &Path, name: &str, body: &str) -> PathBuf {
    let path = dir.join(name);
    let _children = common::children();
    let mut writer = Command::new("sh")
        .args(["-c", "cat > \"$1\" && chmod +x \"$1\"", "sh"])
        .arg(&path)
        .stdin(Stdio::piped())
        .spawn()
        .unwrap();
    let text = format!("#!/bin/sh\n{body}\n");
    writer.stdin.take().unwrap().write_all(text.as_bytes()).unwrap();
    assert!(writer.wait().unwrap().success());
    path
}

/// The git that judges attributes is the one the caller names, and an
/// ingest takes nothing from a git that cannot be started, fails, or
/// answers in another shape than one record per path: it fails with the
/// typed error and stores no tree record.
#[test]
fn a_git_that_fails_or_answers_badly_fails_the_ingest() {
    let fixture = fixture("lfs-bad-git");
    let repo = &fixture.repo;
    let root = repo.tree_of(&fixture.commit);
    let programs = repo.beside("programs");
    std::fs::create_dir(&programs).unwrap();

    // The control: a program that hands everything to stock git.
    let passes = fake_git(&programs, "passes", "exec git \"$@\"");
    let source = SourceRepo::open_with_git(&repo.path(), &passes).unwrap();
    let store = IngestStore::open(&repo.beside("store-passes"), resolve_policy(repo)).unwrap();
    Ingester::new(&source, &store, options(1)).ingest_commit(&fixture.commit).unwrap();
    assert_equals_git(&store, &fixture, &fixture.commit, &fixture.resolved);

    let cases = [
        (
            "fails",
            "cat > /dev/null; echo 'fatal: no such thing' >&2; exit 3",
            "fatal: no such thing",
        ),
        ("silent", "cat > /dev/null", "not one record per path"),
        ("other", "cat > /dev/null; printf 'other\\0filter\\0lfs\\0'", "not one record per path"),
        ("more", "git \"$@\"; printf 'extra\\0filter\\0lfs\\0'", "not one record per path"),
        ("cut", "git \"$@\" | head -c 20", "not one record per path"),
    ];
    for (name, body, expected) in cases {
        let program = fake_git(&programs, name, body);
        let source = SourceRepo::open_with_git(&repo.path(), &program).unwrap();
        let store = IngestStore::open(&repo.beside(&format!("store-{name}")), resolve_policy(repo))
            .unwrap();
        match Ingester::new(&source, &store, options(1)).ingest_commit(&fixture.commit) {
            Err(IngestError::StockGit { what, detail }) => {
                assert_eq!(what, "git check-attr", "{name}");
                assert!(detail.contains(expected), "{name}: {detail}");
            }
            other => panic!("{name}: expected an error of stock git, got {other:?}"),
        }
        assert!(!store.trees().contains(&root), "{name}");
    }

    let nowhere = programs.join("no-such-program");
    let source = SourceRepo::open_with_git(&repo.path(), &nowhere).unwrap();
    let store = IngestStore::open(&repo.beside("store-nowhere"), resolve_policy(repo)).unwrap();
    match Ingester::new(&source, &store, options(1)).ingest_commit(&fixture.commit) {
        Err(IngestError::StockGit { detail, .. }) => {
            assert!(detail.contains("cannot start git"), "{detail}");
        }
        other => panic!("expected an error of stock git, got {other:?}"),
    }
    assert!(!store.trees().contains(&root));
    // Under the pointer policy no git is started at all.
    let store = IngestStore::open(&repo.beside("store-pointer"), LfsPolicy::Pointer).unwrap();
    Ingester::new(&source, &store, options(1)).ingest_commit(&fixture.commit).unwrap();
}

/// What `git-lfs smudge` writes for `pointer` at `path`, with the
/// fixture's object directory. The test fails without git-lfs: a test
/// that returned early would be reported as passed.
fn smudged(repo: &Repo, path: &str, pointer: &[u8]) -> Vec<u8> {
    let _children = common::children();
    let mut child = Command::new("git-lfs")
        .args(["smudge", "--", path])
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("HOME", repo.beside("home"))
        .env("GIT_CONFIG_GLOBAL", "/dev/null")
        .env("GIT_CONFIG_NOSYSTEM", "1")
        .env("GIT_TERMINAL_PROMPT", "0")
        .current_dir(repo.path())
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("git-lfs is not installed: the comparison with git-lfs cannot run");
    child.stdin.take().unwrap().write_all(pointer).unwrap();
    let output = child.wait_with_output().unwrap();
    assert!(output.status.success(), "{path}: {}", String::from_utf8_lossy(&output.stderr));
    output.stdout
}

/// The content and the LFS id the store shows for `path` of `commit`.
fn shown(store: &IngestStore, repo: &Repo, commit: &Oid, path: &str) -> (Vec<u8>, bool) {
    let trees = store.trees().snapshot();
    let mut tree = repo.tree_of(commit);
    let mut names = path.split('/').peekable();
    while let Some(name) = names.next() {
        let entry = trees.lookup(&tree, name.as_bytes()).unwrap().expect("the path is stored");
        if names.peek().is_some() {
            tree = *entry.oid();
        } else {
            let mut out = Vec::new();
            store.blobs().get(&entry.content_id().unwrap(), &mut out).unwrap();
            assert_eq!(entry.size(), out.len() as u64, "{path}");
            return (out, entry.lfs().is_some());
        }
    }
    unreachable!("an empty path")
}

/// Pointers git-lfs smudges although they are not in the canonical
/// spelling, each compared with what `git-lfs smudge` itself writes:
/// CRLF line ends; size 0 with an extension line (an empty file, the
/// extension is not run); size 0 with the id of an object that does not
/// exist (an empty file, no object is looked for).
#[test]
fn pointers_are_resolved_where_git_lfs_smudges_them() {
    let fixture = fixture("lfs-smudge");
    let repo = &fixture.repo;
    let canonical = String::from_utf8(fixture.small.pointer_bytes()).unwrap();
    let crlf = canonical.replace('\n', "\r\n");
    let other_id = "ab".repeat(32);
    let empty_extended = format!(
        "version https://git-lfs.github.com/spec/v1\next-0-foo sha256:{other_id}\n\
         oid sha256:{other_id}\nsize 0\n"
    );
    let empty_unknown =
        format!("version https://git-lfs.github.com/spec/v1\noid sha256:{other_id}\nsize 0\n");
    let files = [
        ("odd/crlf.bin", crlf.as_str()),
        ("odd/empty-extended.bin", empty_extended.as_str()),
        ("odd/empty-unknown.bin", empty_unknown.as_str()),
    ];
    let commit = repo.commit(files.iter().map(|(path, text)| write(path, text)).collect());
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(repo)).unwrap();
    Ingester::new(&source, &store, options(1)).ingest_commit(&commit).unwrap();
    for (path, text) in files {
        let expected = smudged(repo, path, text.as_bytes());
        assert_ne!(expected, text.as_bytes(), "{path}: git-lfs smudged it");
        assert_eq!(shown(&store, repo, &commit, path), (expected, true), "{path}");
    }
}

/// Rule 8 under the `Resolve` policy: LFS content the store lost is put
/// back. The object is large enough to be stored in chunks, and one byte
/// of one chunk is flipped: the frame's own header still reads, so only
/// a walk that takes nothing on trust finds it.
#[test]
fn lost_lfs_content_is_put_back() {
    let repo = Repo::init("lfs-repair");
    let object = Object::new(&repo, content(11, 700_000));
    object.place();
    let commit = repo.commit(vec![
        write(".gitattributes", "*.bin filter=lfs\n"),
        write("big.bin", object.pointer_bytes()),
    ]);
    let mut resolved = Resolved::new();
    let blob = repo.oid(&["hash-object", "--stdin"], &object.pointer_bytes());
    resolved.insert(blob, (object.pointer.sha256, object.content.clone()));
    let root = repo.beside("store");
    let source = SourceRepo::open(&repo.path()).unwrap();
    let id = ContentId::Lfs(object.pointer.sha256);
    {
        let store = IngestStore::open(&root, resolve_policy(&repo)).unwrap();
        let stats = Ingester::new(&source, &store, options(1)).ingest_commit(&commit).unwrap();
        assert_eq!(stats.lfs_objects_inserted, 1);
        assert!(store.blobs().snapshot().info(&id).unwrap().chunked, "the fixture needs chunks");
    }
    // The LFS object is the one frame of the newest segment.
    let mut segments: Vec<PathBuf> = std::fs::read_dir(root.join("blobs"))
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .filter(|path| path.extension().is_some_and(|e| e == "seg"))
        .collect();
    segments.sort();
    let segment = segments.last().unwrap();
    let mut bytes = std::fs::read(segment).unwrap();
    let middle = bytes.len() / 2;
    bytes[middle] ^= 0x01;
    std::fs::write(segment, bytes).unwrap();

    let store =
        common::without_children(|| IngestStore::open(&root, resolve_policy(&repo))).unwrap();
    assert!(store.damage().is_empty() && !store.needs_repair(), "no open can see this");
    let mut out = Vec::new();
    assert!(store.blobs().get(&id, &mut out).is_err(), "the read fails closed");
    let mut ingester = Ingester::new(&source, &store, options(1));
    // An ingest trusts the content the store's index names: it reads the
    // commit's trees again (as every ingest under `Resolve` does) and
    // finds every record as stored, and it does not read the object.
    // (`commits_present` was 1 here while a held root tree ended the
    // walk under `Resolve`; it no longer does.)
    let trusting = ingester.ingest_commit(&commit).unwrap();
    assert_eq!((trusting.trees_inserted, trusting.lfs_objects_inserted), (0, 0));
    let repaired = ingester.repair_commit(&commit).unwrap();
    assert_eq!(
        (repaired.trees_inserted, repaired.blobs_inserted, repaired.lfs_objects_inserted),
        (0, 0, 1)
    );
    let differences = compare_with_git(&store, &repo, &commit, &resolved);
    assert!(differences.is_empty(), "{differences:?}");
}

/// The pointer blobs the store must show as LFS content for `commit`:
/// the pointer of `object`, if stock git gives `path` `filter=lfs` there.
fn expected_at(repo: &Repo, commit: &Oid, path: &str, object: &Object) -> Resolved {
    let mut resolved = Resolved::new();
    if filters(repo, commit, &[path]) == ["lfs"] {
        let blob = repo.oid(&["hash-object", "--stdin"], &object.pointer_bytes());
        resolved.insert(blob, (object.pointer.sha256, object.content.clone()));
    }
    resolved
}

/// Requires `result` to be the refusal of `commit` for the tree `tree`
/// at `path`.
fn assert_answers_differ(
    result: Result<IngestStats, IngestError>,
    tree: Oid,
    commit: Oid,
    path: &str,
    context: &str,
) {
    match result {
        Err(IngestError::LfsAnswersDiffer { tree: named, location }) => {
            assert_eq!(
                (named, location.commit, String::from_utf8_lossy(&location.path).as_ref()),
                (tree, commit, path),
                "{context}"
            );
        }
        other => panic!("{context}: expected differing LFS answers, got {other:?}"),
    }
}

/// The calls a server makes: `ingest_commit`, once per commit, oldest
/// first. The third commit changes only the root `.gitattributes`, so
/// the directory with the pointer is one tree object in all four
/// commits, and a stock checkout shows its file as the object in two of
/// them and as pointer text in the other two. One tree has one record:
/// the commits that need the other record are refused by name, and the
/// store never shows a commit with the answers of another.
///
/// (Round 3 of the review: these calls returned success and the store
/// showed the later commits with the first answers. The walk stopped at
/// the tree the store held.)
#[test]
fn a_held_tree_under_other_attributes_is_refused_by_the_calls_a_server_makes() {
    let cases = [
        ("removed", "*.bin filter=lfs\n", "# no rule any more\n", [1, 1, 0, 0]),
        ("added", "# no rule yet\n", "*.bin filter=lfs\n", [0, 0, 1, 1]),
    ];
    for (label, before, after, stock) in cases {
        let repo = Repo::init(&format!("lfs-later-{label}"));
        let object = Object::new(&repo, content(9, 4000));
        object.place();
        let commits = repo.commit_all(&[
            vec![
                write(".gitattributes", before),
                write("d/a.bin", object.pointer_bytes()),
                write("x.txt", "one\n"),
            ],
            vec![write("x.txt", "two\n")],
            vec![write(".gitattributes", after)],
            vec![write("x.txt", "four\n")],
        ]);
        let d = repo.oid(&["rev-parse", &format!("{}:d", commits[0])], b"");
        for commit in &commits {
            assert_eq!(d, repo.oid(&["rev-parse", &format!("{commit}:d")], b""), "one tree");
        }
        let expected: Vec<Resolved> =
            commits.iter().map(|commit| expected_at(&repo, commit, "d/a.bin", &object)).collect();
        assert_eq!(expected.iter().map(Resolved::len).collect::<Vec<_>>(), stock, "stock git");

        let source = SourceRepo::open(&repo.path()).unwrap();
        let store = IngestStore::open(&repo.beside("store"), resolve_policy(&repo)).unwrap();
        let mut ingester = Ingester::new(&source, &store, options(1));
        for (index, commit) in commits.iter().enumerate() {
            let context = format!("rule {label}, commit {}", index + 1);
            let result = ingester.ingest_commit(commit);
            if index < 2 {
                result.unwrap();
            } else {
                assert_answers_differ(result, d, *commit, "d", &context);
                assert!(!store.trees().contains(&repo.tree_of(commit)), "{context}");
            }
        }
        // What the store holds is shown as a stock checkout has it.
        for index in [0, 1] {
            let differences = compare_with_git(&store, &repo, &commits[index], &expected[index]);
            assert!(differences.is_empty(), "rule {label}, commit {}: {differences:?}", index + 1);
        }
        // A store that never held the tree under the other attributes
        // takes the third commit, and shows it as stock git does.
        let store = IngestStore::open(&repo.beside("store-fresh"), resolve_policy(&repo)).unwrap();
        Ingester::new(&source, &store, options(1)).ingest_commit(&commits[2]).unwrap();
        let differences = compare_with_git(&store, &repo, &commits[2], &expected[2]);
        assert!(differences.is_empty(), "rule {label}, commit 3 alone: {differences:?}");
    }
}

/// What a range does must not depend on where its batches end. Three
/// commits; the third takes the rule away above an unchanged directory.
/// With batches of 1, 2, 3 and 64 commits the range fails at the third
/// commit with the same error, and the two older commits are complete
/// and shown as a stock checkout has them.
///
/// (Round 3 of the review: with batches of 1 and of 2 the range returned
/// success and the store showed the third commit with the first answers.)
#[test]
fn a_range_refuses_the_same_commit_wherever_its_batches_end() {
    for per_batch in [1, 2, 3, 64] {
        let repo = Repo::init(&format!("lfs-batches-{per_batch}"));
        let object = Object::new(&repo, content(9, 4000));
        object.place();
        let commits = repo.commit_all(&[
            vec![
                write(".gitattributes", "*.bin filter=lfs\n"),
                write("d/a.bin", object.pointer_bytes()),
                write("x.txt", "one\n"),
            ],
            vec![write("x.txt", "two\n")],
            vec![write(".gitattributes", "# no rule any more\n")],
        ]);
        let d = repo.oid(&["rev-parse", &format!("{}:d", commits[0])], b"");
        assert_eq!(d, repo.oid(&["rev-parse", &format!("{}:d", commits[2])], b""));
        let expected: Vec<Resolved> =
            commits.iter().map(|commit| expected_at(&repo, commit, "d/a.bin", &object)).collect();
        assert_eq!(expected.iter().map(Resolved::len).collect::<Vec<_>>(), [1, 1, 0], "stock git");

        let source = SourceRepo::open(&repo.path()).unwrap();
        let store = IngestStore::open(&repo.beside("store"), resolve_policy(&repo)).unwrap();
        let options = IngestOptions { commits_per_batch: per_batch, ..options(1) };
        let context = format!("batches of {per_batch}");
        let result = Ingester::new(&source, &store, options).ingest_range(None, &commits[2]);
        assert_answers_differ(result, d, commits[2], "d", &context);
        assert!(!store.trees().contains(&repo.tree_of(&commits[2])), "{context}");
        for index in [0, 1] {
            let differences = compare_with_git(&store, &repo, &commits[index], &expected[index]);
            assert!(differences.is_empty(), "{context}, commit {}: {differences:?}", index + 1);
        }
    }
}

/// The path of a directory is part of its place, also when no
/// `.gitattributes` file differs between two places: a rule of the root
/// file that names a path gives one tree object at two paths two
/// answers, and the commit is refused whichever place the walk meets
/// first.
#[test]
fn the_path_of_a_tree_is_part_of_its_place() {
    for rule_dir in ["assets", "media"] {
        let repo = Repo::init(&format!("lfs-path-rule-{rule_dir}"));
        let object = Object::new(&repo, content(9, 4000));
        object.place();
        let with_rule = format!("{rule_dir}/pack/a.bin");
        let commit = repo.commit(vec![
            write(".gitattributes", format!("{rule_dir}/pack/*.bin filter=lfs\n")),
            write(&with_rule, object.pointer_bytes()),
            write("docs/pack/a.bin", object.pointer_bytes()),
        ]);
        let pack = repo.oid(&["rev-parse", &format!("{commit}:docs/pack")], b"");
        assert_eq!(pack, repo.oid(&["rev-parse", &format!("{commit}:{rule_dir}/pack")], b""));
        assert_eq!(
            filters(&repo, &commit, &[&with_rule, "docs/pack/a.bin"]),
            ["lfs", "unspecified"],
            "stock git"
        );
        let source = SourceRepo::open(&repo.path()).unwrap();
        let store = IngestStore::open(&repo.beside("store"), resolve_policy(&repo)).unwrap();
        match Ingester::new(&source, &store, options(1)).ingest_commit(&commit) {
            Err(IngestError::LfsAnswersDiffer { tree, location }) => {
                assert_eq!((tree, location.commit), (pack, commit), "{rule_dir}");
                let places = [format!("{rule_dir}/pack").into_bytes(), b"docs/pack".to_vec()];
                assert!(places.contains(&location.path), "{:?}", location.path);
            }
            other => panic!("{rule_dir}: expected differing answers, got {other:?}"),
        }
        assert!(!store.trees().contains(&repo.tree_of(&commit)), "{rule_dir}");
    }
}

/// Three commits with one rule file. The later two change one ordinary
/// file each in `docs`.
fn three_commits_one_rule(repo: &Repo, object: &Object) -> Vec<Oid> {
    repo.commit_all(&[
        vec![
            write(".gitattributes", "*.bin filter=lfs\n"),
            write("d/a.bin", object.pointer_bytes()),
            write("docs/readme.md", content(1, 5000)),
            write("docs/notes.txt", content(2, 300)),
        ],
        vec![write("docs/readme.md", content(3, 5000))],
        vec![write("docs/notes.txt", content(4, 300))],
    ])
}

/// Places with one context are asked about once in a batch: the same
/// tree at the same path under the same `.gitattributes` files, below
/// three commits of one batch, is one place. Three files are long enough
/// to be a pointer in the first commit; each later commit brings a new
/// `docs` tree with two such files, and `d` is the place it was.
#[test]
fn one_place_is_asked_about_once_in_a_batch() {
    let repo = Repo::init("lfs-asked-once");
    let object = Object::new(&repo, content(9, 4000));
    object.place();
    let commits = three_commits_one_rule(&repo, &object);
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(&repo)).unwrap();
    let batched = IngestOptions { commits_per_batch: 64, ..options(1) };
    let stats = Ingester::new(&source, &store, batched).ingest_range(None, &commits[2]).unwrap();
    assert_eq!(stats.lfs_attribute_queries, 3 + 2 + 2);
    assert_eq!((stats.lfs_probes, stats.lfs_pointers, stats.lfs_objects_inserted), (1, 1, 1));
    assert_eq!((stats.trees_read, stats.trees_inserted), (7, 7));
    for commit in &commits {
        let expected = expected_at(&repo, commit, "d/a.bin", &object);
        let differences = compare_with_git(&store, &repo, commit, &expected);
        assert!(differences.is_empty(), "{differences:?}");
    }

    // The same range in batches of one commit stores the same records.
    // It costs more: every batch walks the trees of its commit and asks
    // about each of its three files again, because a batch takes no
    // stored record on trust.
    let store = IngestStore::open(&repo.beside("store-ones"), resolve_policy(&repo)).unwrap();
    let one_by_one = IngestOptions { commits_per_batch: 1, ..options(1) };
    let stats = Ingester::new(&source, &store, one_by_one).ingest_range(None, &commits[2]).unwrap();
    assert_eq!(stats.lfs_attribute_queries, 3 + 3 + 3);
    assert_eq!((stats.trees_read, stats.trees_inserted), (9, 7));
    assert_eq!((stats.lfs_probes, stats.lfs_pointers, stats.lfs_objects_inserted), (3, 3, 1));
    for commit in &commits {
        let expected = expected_at(&repo, commit, "d/a.bin", &object);
        let differences = compare_with_git(&store, &repo, commit, &expected);
        assert!(differences.is_empty(), "{differences:?}");
    }
}

/// A commit of `depth + 1` tree objects in which every directory has ten
/// entries that name the same tree, and the innermost holds `file`: ten
/// to the power of `depth` paths lead to it. Made with `git mktree`;
/// no index could hold it.
fn many_places(repo: &Repo, depth: u32, file: &[u8]) -> Oid {
    let blob = repo.oid(&["hash-object", "-w", "--stdin"], file);
    let mut tree = repo.oid(&["mktree"], format!("100644 blob {blob}\tf\n").as_bytes());
    for _ in 0..depth {
        let listing: String = (0..10).map(|i| format!("040000 tree {tree}\td{i}\n")).collect();
        tree = repo.oid(&["mktree"], listing.as_bytes());
    }
    repo.oid(&["commit-tree", &tree.to_string(), "-m", "many places"], b"")
}

/// One tree object at very many places costs by its objects, not by its
/// paths, when no file in it can be a pointer: there is nothing to ask
/// git about at any of its places. 2,111,110 paths lead to the seven
/// trees of this commit, and the file has two bytes.
///
/// (Round 3 of the review: the list of places was made for every path
/// before any file's length was looked at; this commit took 1.3 s and
/// 323 MiB under `Resolve` and 0.4 ms under `Pointer`.)
#[test]
fn many_places_without_a_possible_pointer_cost_by_objects() {
    let repo = Repo::init("lfs-many-places");
    let commit = many_places(&repo, 6, b"x\n");
    let source = SourceRepo::open(&repo.path()).unwrap();
    let mut both = Vec::new();
    for (name, policy) in [("pointer", LfsPolicy::Pointer), ("resolve", resolve_policy(&repo))] {
        let store = IngestStore::open(&repo.beside(&format!("store-{name}")), policy).unwrap();
        let stats = Ingester::new(&source, &store, options(1)).ingest_commit(&commit).unwrap();
        println!("many places, {name}: {:?}", stats.elapsed);
        assert_eq!((stats.trees_read, stats.trees_inserted, stats.blobs_read), (7, 7, 1), "{name}");
        assert_eq!(stats.lfs_attribute_queries, 0, "{name}");
        // The deepest path resolves.
        let trees = store.trees().snapshot();
        let mut tree = repo.tree_of(&commit);
        for _ in 0..6 {
            tree = *trees.lookup(&tree, b"d9").unwrap().unwrap().oid();
        }
        assert_eq!(trees.lookup(&tree, b"f").unwrap().unwrap().size(), 2, "{name}");
        both.push(stats.elapsed);
    }
    println!(
        "many places, resolve over pointer: {:.1}",
        both[1].as_secs_f64() / both[0].as_secs_f64()
    );
}

/// The same shape with a file that is long enough to be a pointer: ten
/// million directories would have to be asked about. The ingest fails
/// with the limit by name, before git is started and before any tree
/// record is stored. Under the `Pointer` policy, where no path is asked
/// about, the commit is seven objects like any other.
#[test]
fn more_places_than_can_be_asked_about_are_refused() {
    let repo = Repo::init("lfs-too-many-places");
    let commit = many_places(&repo, 7, &content(3, 200));
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(&repo)).unwrap();
    match Ingester::new(&source, &store, options(1)).ingest_commit(&commit) {
        Err(IngestError::TooManyPlaces { commit: named, limit }) => {
            assert_eq!((named, limit), (commit, 1 << 20));
        }
        other => panic!("expected the limit on places, got {other:?}"),
    }
    assert!(!store.trees().contains(&repo.tree_of(&commit)));

    let store = IngestStore::open(&repo.beside("store-pointer"), LfsPolicy::Pointer).unwrap();
    let stats = Ingester::new(&source, &store, options(1)).ingest_commit(&commit).unwrap();
    assert_eq!((stats.trees_read, stats.trees_inserted, stats.blobs_read), (8, 8, 1));
}

/// The attributes of the repository itself are read at every ingest. A
/// rule that appears in `info/attributes` after a commit was stored
/// changes what a stock checkout of that commit shows; the stored
/// records no longer fit it, and the next ingest of the commit says so
/// instead of reporting it present.
#[test]
fn a_change_of_the_repository_attributes_is_not_passed_over() {
    let repo = Repo::init("lfs-info-later");
    let object = Object::new(&repo, content(9, 4000));
    object.place();
    let commit = repo.commit(vec![write("d/a.bin", object.pointer_bytes())]);
    let d = repo.oid(&["rev-parse", &format!("{commit}:d")], b"");
    let source = SourceRepo::open(&repo.path()).unwrap();
    let store = IngestStore::open(&repo.beside("store"), resolve_policy(&repo)).unwrap();
    let mut ingester = Ingester::new(&source, &store, options(1));
    ingester.ingest_commit(&commit).unwrap();
    let differences = compare_with_git(&store, &repo, &commit, &Resolved::new());
    assert!(differences.is_empty(), "{differences:?}");

    std::fs::create_dir_all(repo.git_dir().join("info")).unwrap();
    std::fs::write(repo.git_dir().join("info/attributes"), "*.bin filter=lfs\n").unwrap();
    assert_eq!(filters(&repo, &commit, &["d/a.bin"]), ["lfs"], "stock git");
    assert_answers_differ(ingester.ingest_commit(&commit), d, commit, "d", "after the rule");
}
