//! Example tests for the rules of the store's API: what is refused, what
//! each open mode may do, and what the reports say.

// Test helpers outside `#[test]` functions may unwrap and panic too.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use hr_core::{ContentId, Mode, Oid, Sha256, TreeEntry, TreeEntryRef};
use hr_store::{
    BlobEncoder, BlobStore, CompactOptions, EncodedBlob, FORMAT_VERSION, Frame, FrameError,
    ObjectId, RecordBuilder, RecordError, StoreError, TreeStore, TreeView, content_id_of,
};

use common::{
    TempDir, Tree, assert_blob_missing, assert_blobs_match, assert_tree_missing, content_id,
    file_names, files_with_extension, git_blob_oid, synthetic_blob, synthetic_tree,
};

#[test]
fn a_tree_record_must_hash_to_its_key() {
    let dir = TempDir::new("tree-hash");
    let store = TreeStore::open(dir.path()).unwrap();
    let tree = synthetic_tree(1, 5);
    let wrong_key = Oid::from_bytes([0x11; 20]);

    // The same entries under another key: refused, with both oids named.
    let mut builder = RecordBuilder::new();
    for entry in &tree.entries {
        builder.push(&entry.as_ref()).unwrap();
    }
    let forged = builder.finish(&wrong_key).unwrap().to_vec();
    let mut batch = store.batch().unwrap();
    match batch.add(&forged) {
        Err(StoreError::HashMismatch { expected, actual }) => {
            assert_eq!(expected, ObjectId::Tree(wrong_key));
            assert_eq!(actual, ObjectId::Tree(tree.oid));
        }
        other => panic!("expected a hash mismatch, got {other:?}"),
    }
    // Bytes that are no record at all.
    assert!(matches!(
        batch.add(&forged[..forged.len() - 8]),
        Err(StoreError::InvalidRecord(RecordError::Checksum | RecordError::Layout))
    ));
    assert!(matches!(batch.add(b""), Err(StoreError::InvalidRecord(RecordError::Length { .. }))));
    // Entries out of order through the convenience call.
    let reversed = tree.entries.iter().rev().map(TreeEntry::as_ref);
    assert!(matches!(
        batch.add_entries(&tree.oid, reversed),
        Err(StoreError::InvalidRecord(RecordError::Order { .. }))
    ));
    // The batch survived every refusal and still takes the real record.
    assert!(batch.is_empty());
    assert!(batch.add(&tree.record()).unwrap());
    let report = batch.commit().unwrap();
    assert_eq!((report.records, report.duplicates), (1, 0));
    assert_eq!(store.snapshot().get(&tree.oid).unwrap().len(), tree.entries.len());
    assert_tree_missing(&store.snapshot(), &wrong_key);
}

#[test]
fn a_tree_stored_twice_must_be_stored_alike() {
    let dir = TempDir::new("tree-conflict");
    let store = TreeStore::open(dir.path()).unwrap();
    let blob = Oid::from_bytes([7; 20]);
    let entry = |size, lfs| TreeEntry::new(b"file.bin", Mode::Regular, blob, size, lfs).unwrap();
    // Git hashes names, modes and oids only, so these three are one tree.
    let plain = Tree::new(vec![entry(130, None)]);
    let resized = Tree::new(vec![entry(131, None)]);
    let resolved = Tree::new(vec![entry(5000, Some(Sha256::from_bytes([9; 32])))]);
    assert_eq!(plain.oid, resized.oid);
    assert_eq!(plain.oid, resolved.oid);

    let mut batch = store.batch().unwrap();
    assert!(batch.add(&plain.record()).unwrap());
    assert!(!batch.add(&plain.record()).unwrap(), "identical: a duplicate");
    for other in [&resized, &resolved] {
        match batch.add(&other.record()) {
            Err(StoreError::Conflict { tree }) => assert_eq!(tree, plain.oid),
            result => panic!("expected a conflict inside the batch, got {result:?}"),
        }
    }
    assert_eq!(batch.commit().unwrap().duplicates, 1);

    let mut batch = store.batch().unwrap();
    assert!(!batch.add(&plain.record()).unwrap());
    assert!(matches!(batch.add(&resolved.record()), Err(StoreError::Conflict { .. })));
    assert_eq!(batch.commit().unwrap().run, None);
    let snapshot = store.snapshot();
    assert_eq!(snapshot.lookup(&plain.oid, b"file.bin").unwrap().unwrap().size(), 130);
}

#[test]
fn blob_content_must_hash_to_its_id() {
    let dir = TempDir::new("blob-hash");
    let store = BlobStore::open(dir.path()).unwrap();
    let content = synthetic_blob(5, 4000);
    let blob = content_id(&content, false);
    let lfs = content_id(&content, true);
    let wrong = ContentId::Blob(Oid::from_bytes([0x22; 20]));

    let mut batch = store.batch().unwrap();
    match batch.add(&wrong, &content) {
        Err(StoreError::HashMismatch { expected, actual }) => {
            assert_eq!(expected, wrong.into());
            assert_eq!(actual, blob.into());
        }
        other => panic!("expected a hash mismatch, got {other:?}"),
    }
    // An LFS id over the same bytes is a SHA-256, not a git blob oid.
    let ContentId::Blob(oid) = blob else { unreachable!() };
    let mut padded = [0u8; 32];
    padded[..20].copy_from_slice(oid.as_bytes());
    assert!(matches!(
        batch.add(&ContentId::Lfs(Sha256::from_bytes(padded)), &content),
        Err(StoreError::HashMismatch { .. })
    ));
    assert!(batch.is_empty());
    assert!(batch.add(&blob, &content).unwrap());
    assert!(batch.add(&lfs, &content).unwrap(), "the same bytes under the other kind");
    assert!(!batch.add(&blob, &content).unwrap());
    let report = batch.commit().unwrap();
    assert_eq!(report.duplicates, 1);
    let segment = report.segment.unwrap();
    assert_eq!(segment.frames, 2);
    assert_eq!(segment.real_bytes, 2 * content.len() as u64);

    let snapshot = store.snapshot();
    assert_blobs_match(&snapshot, [(&content[..], false), (&content[..], true)]);
    assert_blob_missing(&snapshot, &wrong);
    assert_eq!(content_id_of(&blob, &content), blob);
    assert_eq!(content_id_of(&lfs, &content), lfs);
    assert_eq!(blob, ContentId::Blob(git_blob_oid(&content)));
}

#[test]
fn blobs_encoded_on_other_threads_are_stored_as_a_batch_add_stores_them() {
    let dir = TempDir::new("blob-encoded");
    let store = BlobStore::open(dir.path()).unwrap();
    // Empty, raw (64 bytes or less), compressible and not compressible.
    let contents: Vec<(Vec<u8>, bool)> = vec![
        (Vec::new(), false),
        (b"tiny".to_vec(), false),
        (synthetic_blob(1, 9000), false),
        (synthetic_blob(3, 9000), false),
        (synthetic_blob(4, 9000), true),
    ];

    // The encoder refuses content that is not the id, as `add` does.
    let wrong = ContentId::Blob(Oid::from_bytes([0x33; 20]));
    match BlobEncoder::new().encode(&wrong, &contents[2].0) {
        Err(StoreError::HashMismatch { expected, actual }) => {
            assert_eq!(expected, wrong.into());
            assert_eq!(actual, content_id(&contents[2].0, false).into());
        }
        other => panic!("expected a hash mismatch, got {other:?}"),
    }

    // Each thread has its own encoder; the batch stays with one writer.
    let encoded: Vec<EncodedBlob> = std::thread::scope(|scope| {
        let workers: Vec<_> = contents
            .chunks(2)
            .map(|part| {
                scope.spawn(move || {
                    let mut encoder = BlobEncoder::new();
                    part.iter()
                        .map(|(content, lfs)| {
                            encoder.encode(&content_id(content, *lfs), content).unwrap()
                        })
                        .collect::<Vec<_>>()
                })
            })
            .collect();
        workers.into_iter().flat_map(|worker| worker.join().unwrap()).collect()
    });
    let mut batch = store.batch().unwrap();
    for (blob, (content, lfs)) in encoded.iter().zip(&contents) {
        assert_eq!(blob.id(), content_id(content, *lfs));
        assert_eq!(blob.real_len(), content.len() as u64);
        assert!(batch.add_encoded(blob).unwrap());
    }
    assert!(!batch.add_encoded(&encoded[2]).unwrap(), "already in the batch");
    assert_eq!(batch.len(), 5);
    let report = batch.commit().unwrap();
    assert_eq!(report.duplicates, 1);
    assert_blobs_match(&store.snapshot(), contents.iter().map(|(c, lfs)| (&c[..], *lfs)));
    assert_eq!(store.snapshot().verify(2).unwrap(), 5);

    // The frame is byte for byte what `add` writes for the same content.
    let other = TempDir::new("blob-encoded-reference");
    let reference = BlobStore::open(other.path()).unwrap();
    let mut batch = reference.batch().unwrap();
    for (content, lfs) in &contents {
        batch.add(&content_id(content, *lfs), content).unwrap();
    }
    batch.commit().unwrap();
    for blob in &encoded {
        let stored = reference.snapshot().frame(&blob.id()).unwrap().as_bytes().to_vec();
        assert_eq!(blob.frame().as_bytes(), &stored[..]);
        assert_eq!(store.snapshot().frame(&blob.id()).unwrap().as_bytes(), &stored[..]);
    }

    // A blob the store already holds is skipped, also in a later batch.
    let mut batch = store.batch().unwrap();
    assert!(!batch.add_encoded(&encoded[0]).unwrap());
    assert!(batch.commit().unwrap().segment.is_none());
}

#[test]
fn frames_from_outside_are_checked_before_they_are_stored() {
    let dir = TempDir::new("blob-frames");
    let server = BlobStore::open(&dir.join("server")).unwrap();
    let node = BlobStore::open(&dir.join("node")).unwrap();
    let contents: Vec<Vec<u8>> = (0..6).map(|seed| synthetic_blob(seed, 3000)).collect();
    let ids: Vec<ContentId> = contents.iter().map(|c| content_id(c, false)).collect();
    let mut batch = server.batch().unwrap();
    for (id, content) in ids.iter().zip(&contents) {
        batch.add(id, content).unwrap();
    }
    batch.commit().unwrap();

    // The server answers a batch read: frames for what it has, a typed
    // error per id for what it lacks.
    let absent = ContentId::Blob(Oid::from_bytes([3; 20]));
    let mut asked = ids.clone();
    asked.push(absent);
    let mut wire: Vec<u8> = Vec::new();
    let mut missing = Vec::new();
    let serving = server.snapshot();
    for id in &asked {
        match serving.frame(id) {
            Ok(frame) => wire.extend_from_slice(frame.as_bytes()),
            Err(error) => {
                assert!(error.is_missing());
                missing.push(*id);
            }
        }
    }
    drop(serving);
    assert_eq!(missing, [absent]);

    // The node splits the stream and stores each frame as received.
    let mut batch = node.batch().unwrap();
    let mut rest = &wire[..];
    let mut received = 0;
    while !rest.is_empty() {
        let (frame, after) = Frame::split_first(rest).unwrap();
        assert!(batch.add_frame(frame.as_bytes()).unwrap());
        rest = after;
        received += 1;
    }
    assert_eq!(received, ids.len());

    // A frame with one flipped bit, and half a frame: both refused, and
    // the batch goes on.
    let (first, _) = Frame::split_first(&wire).unwrap();
    let mut flipped = first.as_bytes().to_vec();
    let last = flipped.len() - 1;
    flipped[last] ^= 1;
    assert!(matches!(
        batch.add_frame(&flipped),
        Err(StoreError::InvalidFrame(FrameError::Checksum))
    ));
    assert!(matches!(
        batch.add_frame(&first.as_bytes()[..40]),
        Err(StoreError::InvalidFrame(FrameError::Length))
    ));
    batch.commit().unwrap();

    let snapshot = node.snapshot();
    assert_blobs_match(&snapshot, contents.iter().map(|c| (&c[..], false)));
    // Stored as received: the node's frames are the server's, byte for byte.
    for id in &ids {
        assert_eq!(
            snapshot.frame(id).unwrap().as_bytes(),
            server.snapshot().frame(id).unwrap().as_bytes()
        );
    }
}

#[test]
fn one_writer_many_readers() {
    let dir = TempDir::new("modes");
    let trees = TreeStore::open(&dir.join("trees")).unwrap();
    let blobs = BlobStore::open(&dir.join("blobs")).unwrap();
    // A second writer is refused, for either store.
    assert!(matches!(TreeStore::open(trees.path()), Err(StoreError::Locked { .. })));
    assert!(matches!(BlobStore::open(blobs.path()), Err(StoreError::Locked { .. })));

    let tree_reader = TreeStore::open_read_only(trees.path()).unwrap();
    let blob_reader = BlobStore::open_read_only(blobs.path()).unwrap();
    assert!(matches!(tree_reader.batch(), Err(StoreError::ReadOnly { .. })));
    assert!(matches!(tree_reader.compact_all(), Err(StoreError::ReadOnly { .. })));
    assert!(matches!(blob_reader.batch(), Err(StoreError::ReadOnly { .. })));
    assert!(matches!(
        blob_reader.compact(&CompactOptions::default()),
        Err(StoreError::ReadOnly { .. })
    ));

    // What the writer commits is invisible to a reader until it refreshes.
    let tree = synthetic_tree(3, 4);
    let content = synthetic_blob(3, 500);
    let id = content_id(&content, false);
    let mut batch = trees.batch().unwrap();
    batch.add(&tree.record()).unwrap();
    batch.commit().unwrap();
    let mut batch = blobs.batch().unwrap();
    batch.add(&id, &content).unwrap();
    batch.commit().unwrap();
    assert_tree_missing(&tree_reader.snapshot(), &tree.oid);
    assert_blob_missing(&blob_reader.snapshot(), &id);
    tree_reader.refresh().unwrap();
    blob_reader.refresh().unwrap();
    assert!(tree_reader.contains(&tree.oid));
    assert!(blob_reader.contains(&id));

    // A reader keeps reading what it holds while the writer compacts the
    // files away, and sees the new files after a refresh.
    let tree2 = synthetic_tree(4, 4);
    let mut batch = trees.batch().unwrap();
    batch.add(&tree2.record()).unwrap();
    batch.commit().unwrap();
    let content2 = synthetic_blob(4, 500);
    let mut batch = blobs.batch().unwrap();
    batch.add(&content_id(&content2, false), &content2).unwrap();
    batch.commit().unwrap();
    let held = tree_reader.snapshot();
    let view = held.get(&tree.oid).unwrap();
    assert_eq!(trees.compact_all().unwrap().merged_runs, 2);
    let options = CompactOptions { merge_segments_below: u64::MAX, ..CompactOptions::default() };
    assert_eq!(blobs.compact(&options).unwrap().merged_segments, 2);
    assert_eq!(files_with_extension(trees.path(), "run").len(), 1);
    assert_eq!(file_names(blobs.path()).len(), 2, "one segment and one index run");
    assert_eq!(view.len(), tree.entries.len());
    assert_blobs_match(&blob_reader.snapshot(), [(&content[..], false)]);
    tree_reader.refresh().unwrap();
    blob_reader.refresh().unwrap();
    assert!(tree_reader.contains(&tree2.oid));
    assert_blobs_match(&blob_reader.snapshot(), [(&content[..], false), (&content2[..], false)]);
    assert_eq!(blob_reader.stats(), blobs.stats());
    assert_eq!(tree_reader.stats(), trees.stats());

    // The lock goes with the writer.
    drop(trees);
    drop(TreeStore::open(tree_reader.path()).unwrap());
}

#[test]
fn a_file_of_another_format_version_stops_the_open() {
    let dir = TempDir::new("version");
    let tree = synthetic_tree(9, 3);
    let content = synthetic_blob(9, 300);
    {
        let trees = TreeStore::open(&dir.join("trees")).unwrap();
        let mut batch = trees.batch().unwrap();
        batch.add(&tree.record()).unwrap();
        batch.commit().unwrap();
        let blobs = BlobStore::open(&dir.join("blobs")).unwrap();
        let mut batch = blobs.batch().unwrap();
        batch.add(&content_id(&content, false), &content).unwrap();
        batch.commit().unwrap();
        blobs.compact(&CompactOptions::default()).unwrap();
    }
    assert_eq!(FORMAT_VERSION, 1);
    // An intact prelude that states version 2: the version at bytes 8..12
    // and the checksum of bytes 0..16 after it. The checksum here is
    // computed by the test with the same public algorithm (xxh3-64).
    let bump = |path: &std::path::Path| {
        let mut bytes = std::fs::read(path).unwrap();
        bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
        let sum = xxhash_rust::xxh3::xxh3_64(&bytes[..16]);
        bytes[16..24].copy_from_slice(&sum.to_le_bytes());
        std::fs::write(path, bytes).unwrap();
    };
    for (store_dir, extension) in [("trees", "run"), ("blobs", "seg"), ("blobs", "idx")] {
        let work = dir.join(&format!("work-{extension}"));
        common::copy_dir(&dir.join(store_dir), &work);
        let name = files_with_extension(&work, extension).remove(0);
        let path = work.join(&name);
        bump(&path);
        let before = file_names(&work);
        let check = |result: Result<(), StoreError>| match result {
            Err(StoreError::UnsupportedVersion { path: at, found, supported }) => {
                assert_eq!((at, found, supported), (path.clone(), 2, 1));
            }
            other => panic!("expected an unsupported version, got {other:?}"),
        };
        if store_dir == "trees" {
            check(TreeStore::open(&work).map(drop));
            check(TreeStore::open_read_only(&work).map(drop));
        } else {
            check(BlobStore::open(&work).map(drop));
            check(BlobStore::open_read_only(&work).map(drop));
        }
        // Refused, and nothing was removed, renamed or rewritten.
        assert_eq!(file_names(&work), before);
    }
}

#[test]
fn views_reproduce_git_tree_bytes_and_parse_refuses_garbage() {
    let tree = synthetic_tree(77, 40);
    let record = tree.record();
    let view = TreeView::parse(&record).unwrap();
    let mut body = Vec::new();
    view.write_git_tree(&mut body).unwrap();
    assert_eq!(body, common::git_tree_body(&tree.entries));
    assert_eq!(view.git_tree_oid().unwrap(), tree.oid);
    // The view type the mount gets is the core crate's entry view.
    let first: TreeEntryRef<'_> = view.entry(0).unwrap();
    assert_eq!(first, tree.entries[0].as_ref());
    assert!(TreeView::parse(&record[1..]).is_err());
    assert!(TreeView::parse(&[0u8; 40]).is_err(), "a zero checksum over zero bytes is wrong");
}

#[test]
fn an_empty_store_and_empty_batches() {
    let dir = TempDir::new("empty");
    let trees = TreeStore::open(&dir.join("trees")).unwrap();
    let blobs = BlobStore::open(&dir.join("blobs")).unwrap();
    assert!(trees.recovery().is_clean() && blobs.recovery().is_clean());
    assert_eq!(trees.batch().unwrap().commit().unwrap().run, None);
    assert_eq!(blobs.batch().unwrap().commit().unwrap().segment, None);
    assert_eq!(trees.compact_all().unwrap().merged_runs, 0);
    assert_eq!(trees.compact_tiered().unwrap().merged_runs, 0);
    assert!(!blobs.compact(&CompactOptions::default()).unwrap().index_rebuilt);
    assert_eq!(trees.stats().runs, 0);
    assert_eq!(blobs.stats().segments, 0);
    assert!(file_names(trees.path()).is_empty());
    assert!(file_names(blobs.path()).is_empty());
    assert_eq!(trees.snapshot().verify().unwrap(), 0);
    assert_eq!(blobs.snapshot().verify(4).unwrap(), 0);
    // The empty blob and the empty tree are ordinary values.
    let empty_blob = content_id(b"", false);
    let mut batch = blobs.batch().unwrap();
    assert!(batch.add(&empty_blob, b"").unwrap());
    batch.commit().unwrap();
    let mut out = vec![1];
    blobs.get(&empty_blob, &mut out).unwrap();
    assert!(out.is_empty());
    let empty_tree = Tree::new(Vec::new());
    assert_eq!(empty_tree.oid.to_string(), "4b825dc642cb6eb9a060e54bf8d69288fbee4904");
    let mut batch = trees.batch().unwrap();
    assert!(batch.add_entries(&empty_tree.oid, []).unwrap());
    batch.commit().unwrap();
    assert!(trees.snapshot().get(&empty_tree.oid).unwrap().is_empty());
}
