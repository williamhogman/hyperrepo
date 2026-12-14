//! Closure deltas against a model: stock git's listing of every tree.

use std::collections::{BTreeSet, HashSet};

use hr_core::{ContentId, Oid};
use hr_proto::v1::{IngestState, SegmentMode};
use hr_server::server::ServerOptions;

use crate::support::{Closure, Objects, Rig, decode_frames};

fn unique(trees: &[Oid]) -> BTreeSet<Oid> {
    let set: BTreeSet<Oid> = trees.iter().copied().collect();
    assert_eq!(set.len(), trees.len(), "a tree record was sent twice");
    set
}

/// The blobs of the ignore and attribute files of a closure, as git
/// lists them: regular files only.
fn aux_of(closure: &Closure) -> BTreeSet<Oid> {
    closure
        .files
        .iter()
        .filter(|(path, _)| {
            let name = path.rsplit(|byte| *byte == b'/').next().unwrap();
            name == b".gitignore" || name == b".gitattributes"
        })
        .map(|(_, oid)| *oid)
        .collect()
}

#[test]
fn a_delta_is_what_git_says_the_node_lacks() {
    let rig = Rig::new(21, 60, 14);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let up = &rig.upstream;
    let chain = up.first_parents("main");
    assert_eq!(chain.len(), 14);
    running.resolve(&[], &chain, true);
    let roots: Vec<Oid> = chain.iter().map(|commit| up.tree_of(commit)).collect();
    let closures: Vec<Closure> = roots.iter().map(|root| up.closure(root)).collect();

    // With no have root, the whole closure, each tree once.
    for (root, closure) in roots.iter().zip(&closures) {
        let answer = running.trees(root, &[], None);
        assert_eq!(unique(&answer.trees()), closure.trees);
        assert_eq!(answer.trees()[0], *root, "a parent comes before what is below it");
        assert!(answer.aux.is_empty(), "no commit, no ignore and attribute blobs");
    }

    // With one have root, for every ordered pair of commits: forwards,
    // backwards, adjacent and far apart.
    let mut pairs = 0;
    let mut sent_records = 0usize;
    for (have, have_closure) in roots.iter().zip(&closures) {
        for (want, want_closure) in roots.iter().zip(&closures) {
            let answer = running.trees(want, &[*have], None);
            let sent = unique(&answer.trees());
            let lacking: BTreeSet<Oid> =
                want_closure.trees.difference(&have_closure.trees).copied().collect();
            // Never short, never outside the wanted closure, and in this
            // history never long either: nothing was copied out of a
            // directory that did not change.
            assert_eq!(sent, lacking, "want {want} have {have}");
            pairs += 1;
            sent_records += sent.len();
        }
    }
    assert_eq!(pairs, 14 * 14);
    assert!(sent_records > 0);

    // With several have roots: what none of them reaches. A have root
    // the server does not know prunes nothing and breaks nothing.
    let stranger = Oid::from_bytes([0x77; 20]);
    let tip = roots.len() - 1;
    for haves in [vec![0, 6], vec![6, 0, 12], vec![3]] {
        let mut have_roots: Vec<Oid> = haves.iter().map(|index| roots[*index]).collect();
        have_roots.push(stranger);
        let held: BTreeSet<Oid> =
            haves.iter().flat_map(|index| closures[*index].trees.iter().copied()).collect();
        let answer = running.trees(&roots[tip], &have_roots, None);
        let lacking: BTreeSet<Oid> = closures[tip].trees.difference(&held).copied().collect();
        assert_eq!(unique(&answer.trees()), lacking, "have roots {haves:?}");
    }
    assert_eq!(unique(&running.trees(&roots[tip], &[stranger], None).trees()), closures[tip].trees);

    // A node that holds the root lacks nothing.
    let nothing = running.trees(&roots[tip], &[roots[0], roots[tip]], Some(&chain[tip]));
    assert!(nothing.records.is_empty() && nothing.aux.is_empty());
    assert_eq!(nothing.messages, 1, "only TreesDone");
}

#[test]
fn ignore_and_attribute_blobs_travel_with_the_delta_of_a_commit() {
    let rig = Rig::new(22, 40, 3);
    let running = rig.start(&["refs/heads/main"]);
    let up = &rig.upstream;
    let before = up.rev("main");
    let after = up.commit_file("docs/.gitignore", b"*.draft\n", "ignore drafts");
    let later = up.commit_file("docs/guide.md", b"a guide\n", "a guide");
    running.poll();
    running.resolve(&[], &[before, after], true);
    let (root_before, root_after, root_later) =
        (up.tree_of(&before), up.tree_of(&after), up.tree_of(&later));

    // The whole commit: every ignore and attribute file, each once.
    let whole = running.trees(&root_after, &[], Some(&after));
    let blobs = decode_frames(&whole.aux);
    let ids: BTreeSet<Oid> = blobs
        .iter()
        .map(|(id, _)| match id {
            ContentId::Blob(oid) => *oid,
            ContentId::Lfs(_) => panic!("an ignore file is not an LFS object"),
        })
        .collect();
    assert_eq!(ids.len(), blobs.len());
    let wanted = aux_of(&up.closure(&root_after));
    assert!(wanted.len() >= 3, "the fixture has nested ignore files and an attribute file");
    assert_eq!(ids, wanted);
    assert_eq!(whole.done.as_ref().unwrap().aux_blobs, wanted.len() as u64);
    for (id, content) in &blobs {
        let ContentId::Blob(oid) = id else { unreachable!() };
        assert_eq!(content, &up.blob(oid));
    }

    // A delta: only the ignore file the have root does not reach.
    let delta = running.trees(&root_after, &[root_before], Some(&after));
    let blobs = decode_frames(&delta.aux);
    assert_eq!(blobs.len(), 1);
    assert_eq!(blobs[0].1, b"*.draft\n");
    assert_eq!(delta.done.as_ref().unwrap().aux_blobs, 1);

    // A delta that changes no such file carries none, and so does a
    // request that names no commit.
    let unchanged = running.trees(&root_later, &[root_after], Some(&later));
    assert!(!unchanged.records.is_empty());
    assert!(unchanged.aux.is_empty());
    assert!(running.trees(&root_after, &[root_before], None).aux.is_empty());
}

#[test]
fn a_moved_directory_is_not_sent_again_and_a_copied_one_can_be() {
    let rig = Rig::new(23, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    let up = &rig.upstream;
    up.commit_file("zone/a/deep/x.txt", b"x\n", "x");
    up.commit_file("zone/a/deep/y.txt", b"y\n", "y");
    up.commit_file("zone/a/stays.txt", b"stays\n", "stays");
    let base = up.commit_file("zone/b/keep.txt", b"keep\n", "the base");
    let deep: Oid = up.git(&["rev-parse", "HEAD:zone/a/deep"]).parse().unwrap();
    // The directory moves: both its old and its new parent change.
    up.git(&["mv", "zone/a/deep", "zone/b/deep"]);
    up.git(&["commit", "-q", "-m", "move deep"]);
    let moved = up.rev("HEAD");
    // The directory is copied out of a parent that does not change.
    std::fs::create_dir_all(up.dir.join("zone/c")).unwrap();
    for name in ["x.txt", "y.txt"] {
        std::fs::copy(up.dir.join("zone/b/deep").join(name), up.dir.join("zone/c").join(name))
            .unwrap();
    }
    up.git(&["add", "zone/c"]);
    up.git(&["commit", "-q", "-m", "copy deep"]);
    let copied = up.rev("HEAD");
    assert_eq!(up.git(&["rev-parse", "HEAD:zone/c"]), deep.to_string());
    running.poll();
    running.resolve(&[], &[base, moved], true);
    let root = |commit: &Oid| up.tree_of(commit);
    let trees = |commit: &Oid| up.closure(&root(commit)).trees;

    // Moved: the walk opens zone/a and zone/b on both sides and finds
    // the tree named there. Exactly what the node lacks is sent.
    let sent = unique(&running.trees(&root(&moved), &[root(&base)], None).trees());
    let lacking: BTreeSet<Oid> = trees(&moved).difference(&trees(&base)).copied().collect();
    assert!(!lacking.contains(&deep));
    assert_eq!(sent, lacking);

    // Copied: the node holds the tree under zone/b, which did not
    // change and is not opened. The answer is long by that one record,
    // never short, and every record belongs to the wanted closure.
    let sent = unique(&running.trees(&root(&copied), &[root(&moved)], None).trees());
    let mut expected: BTreeSet<Oid> = trees(&copied).difference(&trees(&moved)).copied().collect();
    assert!(!expected.contains(&deep));
    expected.insert(deep);
    assert_eq!(sent, expected);
    assert!(sent.is_subset(&trees(&copied)));
}

#[test]
fn a_large_closure_is_cut_into_chunks() {
    let rig = Rig::new(24, 8, 2);
    let running = rig.start(&["refs/heads/main"]);
    let up = &rig.upstream;
    // Tree records of some 400 KiB: more than one chunk.
    for dir in 0..8 {
        let path = up.dir.join(format!("wide/d{dir}"));
        std::fs::create_dir_all(&path).unwrap();
        for file in 0..700 {
            let name =
                format!("a-file-with-a-long-name-to-fill-a-tree-record-{dir:02}-{file:04}.txt");
            std::fs::write(path.join(name), format!("{dir} {file}\n")).unwrap();
        }
    }
    up.git(&["add", "wide"]);
    up.git(&["commit", "-q", "-m", "wide"]);
    let tip = up.rev("HEAD");
    running.poll();
    let root = up.tree_of(&tip);
    let answer = running.trees(&root, &[], Some(&tip));
    assert_eq!(unique(&answer.trees()), up.closure(&root).trees);
    let bytes: usize = answer.records.iter().map(Vec::len).sum();
    assert!(bytes > hr_proto::CHUNK_BYTES, "the fixture is {bytes} bytes of records");
    // Records in at least two messages, then aux frames, then the end.
    assert!(answer.messages >= 4, "{} messages", answer.messages);
}

/// The blobs of a frame stream that are git blobs.
fn blob_ids(stream: &[u8]) -> BTreeSet<Oid> {
    decode_frames(stream)
        .into_iter()
        .filter_map(|(id, _)| match id {
            ContentId::Blob(oid) => Some(oid),
            ContentId::Lfs(_) => None,
        })
        .collect()
}

/// A submodule entry names a commit of another repository. A have root
/// with a submodule entry whose id is the id of a tree, or of a blob,
/// of this repository does not reach that tree or blob, and a node that
/// holds the have root's closure does not hold them. Stock git stores
/// and fetches such a commit (the model below is its `ls-tree`).
#[test]
fn a_submodule_entry_of_a_have_root_holds_nothing() {
    let rig = Rig::new(25, 10, 2);
    let running = rig.start(&["refs/heads/main"]);
    let up = &rig.upstream;

    // The content of the wanted commit, hashed first.
    std::fs::create_dir_all(up.dir.join("newdir")).unwrap();
    std::fs::write(up.dir.join("newdir/n1.txt"), b"new one\n").unwrap();
    std::fs::write(up.dir.join("newdir/n2.txt"), b"new two\n").unwrap();
    std::fs::write(up.dir.join("fresh.txt"), b"fresh content\n").unwrap();
    up.git(&["add", "-f", "--", "newdir", "fresh.txt"]);
    let tree: Oid = up.git(&["write-tree", "--prefix=newdir/"]).parse().unwrap();
    let blob: Oid = up.git(&["rev-parse", ":fresh.txt"]).parse().unwrap();
    up.git(&["rm", "-r", "-q", "--cached", "--", "newdir", "fresh.txt"]);

    // The have commit: two submodule entries with those ids.
    up.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{tree},sub-a")]);
    up.git(&["update-index", "--add", "--cacheinfo", &format!("160000,{blob},sub-b")]);
    up.git(&["commit", "-q", "-m", "two submodule entries"]);
    let have_commit = up.rev("HEAD");
    // The wanted commit: the directory and the file themselves.
    up.git(&["add", "-f", "--", "newdir", "fresh.txt"]);
    up.git(&["commit", "-q", "-m", "a directory and a file"]);
    let want_commit = up.rev("HEAD");
    assert_eq!(up.git(&["fsck", "--strict", "--no-dangling"]), "", "stock git takes both commits");

    running.poll();
    for item in &running.resolve(&[], &[have_commit, want_commit], true).items {
        assert_eq!(item.state, IngestState::Ingested as i32, "{}", item.refusal);
    }
    let (have, want) = (up.tree_of(&have_commit), up.tree_of(&want_commit));
    let (have_closure, want_closure) = (up.closure(&have), up.closure(&want));
    let lacking_trees: BTreeSet<Oid> =
        want_closure.trees.difference(&have_closure.trees).copied().collect();
    let lacking_blobs: BTreeSet<Oid> =
        want_closure.blobs.difference(&have_closure.blobs).copied().collect();
    assert!(lacking_trees.contains(&tree), "by stock git the have root does not reach the tree");
    assert!(lacking_blobs.contains(&blob), "by stock git the have root does not reach the blob");

    let sent_trees = unique(&running.trees(&want, &[have], Some(&want_commit)).trees());
    assert_eq!(sent_trees, lacking_trees);
    let sent_blobs = blob_ids(&running.segments(&want, &[have], SegmentMode::Delta).bytes);
    assert_eq!(sent_blobs, lacking_blobs);
    // And backwards: the submodule entries are sent as part of the root
    // record and name nothing the store could send.
    let back = unique(&running.trees(&have, &[want], None).trees());
    assert_eq!(back, BTreeSet::from([have]));
    assert!(running.segments(&have, &[want], SegmentMode::Delta).bytes.is_empty());
}

/// The SHA-256 of a file, in hex, by the system's tool.
pub(crate) fn sha256_hex(path: &std::path::Path) -> String {
    for (tool, args) in [("sha256sum", &[][..]), ("shasum", &["-a", "256"][..])] {
        if let Ok(out) = std::process::Command::new(tool).args(args).arg(path).output()
            && out.status.success()
        {
            return String::from_utf8(out.stdout)
                .unwrap()
                .split_whitespace()
                .next()
                .unwrap()
                .into();
        }
    }
    panic!("neither sha256sum nor shasum is on PATH")
}

/// Under the `Resolve` policy (the default of `service.resolve_lfs`) a
/// file is the LFS object when its path has `filter=lfs` and the
/// pointer text when it has not. One pointer blob is then two contents,
/// and a delta goes by what the node holds, not by the git id.
#[test]
fn a_delta_under_the_resolve_policy_goes_by_content() {
    let rig = Rig::new(26, 12, 2);
    let objects = Objects::new(&rig);
    // Only this test's branch is watched: the fixture's own files are
    // not judged under this policy.
    let options = ServerOptions { resolve_lfs: true, ..rig.options(&["refs/heads/lfs"]) };
    let running = rig.start_with(options);
    running.poll();
    // One LFS object in the mirror's own storage, and its pointer.
    let content = b"the content of the LFS object\n".repeat(50);
    let staged = rig.scratch().join("lfs-object");
    std::fs::write(&staged, &content).unwrap();
    let sha = sha256_hex(&staged);
    let home = rig.state_dir().join("mirror.git/lfs/objects").join(&sha[..2]).join(&sha[2..4]);
    std::fs::create_dir_all(&home).unwrap();
    std::fs::rename(&staged, home.join(&sha)).unwrap();
    let pointer_text = format!(
        "version https://git-lfs.github.com/spec/v1\noid sha256:{sha}\nsize {}\n",
        content.len()
    );
    let pointer = objects.blob(pointer_text.as_bytes());
    let tracked = objects.blob(b"*.bin filter=lfs diff=lfs merge=lfs -text\n");
    let untracked = objects.blob(b"# nothing is tracked by LFS any more\n");
    // H: the pointer is at an LFS path. W: the same blob, the rule gone
    // (what `git lfs untrack` leaves behind).
    let have_root = objects.tree(&[
        ("100644", b".gitattributes".to_vec(), tracked),
        ("100644", b"p.bin".to_vec(), pointer),
    ]);
    let want_root = objects.tree(&[
        ("100644", b".gitattributes".to_vec(), untracked),
        ("100644", b"p.bin".to_vec(), pointer),
    ]);
    let have_commit = objects.commit(&have_root, &[], "tracked");
    let want_commit = objects.commit(&want_root, &[have_commit], "untracked");
    objects.set_ref("refs/heads/lfs", &want_commit);
    running.poll();
    for item in &running.resolve(&[], &[have_commit, want_commit], true).items {
        assert_eq!(item.state, IngestState::Ingested as i32, "{}", item.refusal);
    }
    let ids = |frames: &[u8]| -> HashSet<ContentId> {
        decode_frames(frames).into_iter().map(|(id, _)| id).collect()
    };
    let whole_have = ids(&running.segments(&have_root, &[], SegmentMode::Checkpoint).bytes);
    let whole_want = ids(&running.segments(&want_root, &[], SegmentMode::Checkpoint).bytes);
    assert!(whole_have.iter().any(|id| matches!(id, ContentId::Lfs(_))), "H shows the object");
    assert!(whole_want.contains(&ContentId::Blob(pointer)), "W shows the pointer text");

    // A node that holds all of H and asks for W, and the other way.
    let forward = ids(&running.segments(&want_root, &[have_root], SegmentMode::Delta).bytes);
    let forward_lacks: HashSet<ContentId> = whole_want.difference(&whole_have).copied().collect();
    assert_eq!(forward, forward_lacks, "W given H");
    let backward = ids(&running.segments(&have_root, &[want_root], SegmentMode::Delta).bytes);
    let backward_lacks: HashSet<ContentId> = whole_have.difference(&whole_want).copied().collect();
    assert_eq!(backward, backward_lacks, "H given W");
    assert!(forward.contains(&ContentId::Blob(pointer)));
    assert!(backward.iter().any(|id| matches!(id, ContentId::Lfs(_))));
}

/// Stock git takes a tree up to 2,048 levels deep (`core.maxTreeDepth`).
/// The server ingests one of 2,000 and serves it: no walk of it keeps
/// one stack frame for each level.
#[test]
fn a_tree_as_deep_as_git_allows_is_ingested_and_served() {
    const DEPTH: usize = 2000;
    let rig = Rig::new(27, 12, 2);
    let up = &rig.upstream;
    // Two commits on a branch of their own: a file 2,000 directories
    // down, then a second file beside it.
    let dirs = "d/".repeat(DEPTH);
    let who = "committer T <t@example.invalid>";
    let stream = format!(
        "blob\nmark :1\ndata 5\nleaf\n\n\
         commit refs/heads/deep\n{who} 1700000000 +0000\ndata 4\ndeep\n\
         M 100644 :1 {dirs}f\n\n\
         commit refs/heads/deep\n{who} 1700000001 +0000\ndata 10\ndeep again\n\
         M 100644 inline {dirs}g\ndata 11\nother leaf\n\n"
    );
    up.fast_import(stream.as_bytes());
    let (commit, child) = (up.rev("deep~1"), up.rev("deep"));
    let (tree, changed) = (up.tree_of(&commit), up.tree_of(&child));
    let objects = Objects::new(&rig);
    let (blob, other) = (objects.blob(b"leaf\n"), objects.blob(b"other leaf\n"));
    let listed = up.git(&["rev-list", "--objects", &commit.to_string()]);
    assert_eq!(listed.lines().count(), DEPTH + 3, "stock git lists the commit whole");
    assert!(listed.contains(&blob.to_string()));
    assert_eq!(up.git(&["fsck", "--strict", "--no-dangling"]), "", "stock git takes both commits");

    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let main_root = up.tree_of(&up.rev("main"));
    let answer = running.resolve(&[], &[commit], true);
    assert_eq!(answer.items[0].state, IngestState::Ingested as i32, "{}", answer.items[0].refusal);
    // The attribute check asked about the one file, by its whole path.
    assert_eq!(rig.ingests().pop().unwrap().fields["attribute_paths"], 1);

    let whole = running.trees(&tree, &[], Some(&commit));
    assert_eq!(whole.records.len(), DEPTH + 1);
    let delta = running.trees(&tree, &[main_root], None);
    assert_eq!(delta.records.len(), DEPTH + 1);
    let frames = running.segments(&tree, &[main_root], SegmentMode::Delta);
    assert_eq!(blob_ids(&frames.bytes), BTreeSet::from([blob]));

    // The child: the attribute check walks both trees side by side to
    // their end, and so does the delta.
    let answer = running.resolve(&[], &[child], true);
    assert_eq!(answer.items[0].state, IngestState::Ingested as i32, "{}", answer.items[0].refusal);
    assert_eq!(rig.ingests().pop().unwrap().fields["attribute_paths"], 1, "only the added path");
    let records = running.trees(&changed, &[tree], Some(&child));
    assert_eq!(records.records.len(), DEPTH + 1, "every directory above the new file changed");
    let delta = running.segments(&changed, &[tree], SegmentMode::Delta);
    assert_eq!(blob_ids(&delta.bytes), BTreeSet::from([other]));
}

/// The walk is one pass: what a have root holds is noted when the walk
/// comes to its place. A directory that moved to a place the walk
/// reaches before the place it came from is sent again: the answer is
/// long by that directory and its files, never short, and holds nothing
/// from outside the wanted closure. (The move the other way is in
/// `a_moved_directory_is_not_sent_again_and_a_copied_one_can_be`.)
#[test]
fn a_directory_moved_towards_the_front_is_sent_again() {
    let rig = Rig::new(28, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    let up = &rig.upstream;
    up.commit_file("zone/b/deep/x.txt", b"moved x\n", "x");
    up.commit_file("zone/b/deep/y.txt", b"moved y\n", "y");
    up.commit_file("zone/b/stays.txt", b"stays\n", "stays");
    let base = up.commit_file("zone/a/keep.txt", b"keep\n", "the base");
    let deep: Oid = up.git(&["rev-parse", "HEAD:zone/b/deep"]).parse().unwrap();
    // `zone/a` sorts before `zone/b`: the walk comes to the new place
    // of the directory first.
    up.git(&["mv", "zone/b/deep", "zone/a/deep"]);
    up.git(&["commit", "-q", "-m", "move deep to the front"]);
    let moved = up.rev("HEAD");
    assert_eq!(up.git(&["rev-parse", "HEAD:zone/a/deep"]), deep.to_string());
    running.poll();
    running.resolve(&[], &[base, moved], true);
    let (base_root, moved_root) = (up.tree_of(&base), up.tree_of(&moved));
    let (base, moved) = (up.closure(&base_root), up.closure(&moved_root));

    let sent = unique(&running.trees(&moved_root, &[base_root], None).trees());
    let mut expected: BTreeSet<Oid> = moved.trees.difference(&base.trees).copied().collect();
    assert_eq!(expected.len(), 4, "the root, zone, zone/a and zone/b changed");
    assert!(!expected.contains(&deep), "the node holds the moved directory");
    expected.insert(deep);
    assert_eq!(sent, expected);
    assert!(sent.is_subset(&moved.trees));

    // Its files go with it: the frames are long by the two files.
    let frames = running.segments(&moved_root, &[base_root], SegmentMode::Delta);
    let sent = blob_ids(&frames.bytes);
    let lacking: BTreeSet<Oid> = moved.blobs.difference(&base.blobs).copied().collect();
    assert!(lacking.is_empty(), "a move adds no content");
    let files: BTreeSet<Oid> = ["x.txt", "y.txt"]
        .iter()
        .map(|name| up.git(&["rev-parse", &format!("HEAD:zone/a/deep/{name}")]).parse().unwrap())
        .collect();
    assert_eq!(sent, files);
    assert!(sent.is_subset(&moved.blobs));
}
