//! `GetSegments`: checkpoint and delta streams, resume, and the refusal
//! of a resume once the store's segments changed.

use std::collections::BTreeSet;

use hr_core::{ContentId, Oid};
use hr_proto::v1::SegmentMode;
use tonic::Code;

use crate::support::{Rig, decode_frames};

fn blob_ids(blobs: &[(ContentId, Vec<u8>)]) -> Vec<Oid> {
    blobs
        .iter()
        .map(|(id, _)| match id {
            ContentId::Blob(oid) => *oid,
            ContentId::Lfs(_) => panic!("the fixture has no LFS objects"),
        })
        .collect()
}

#[test]
fn a_checkpoint_holds_every_file_once_in_path_order() {
    let rig = Rig::new(61, 40, 4);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let up = &rig.upstream;
    let root = up.tree_of(&up.rev("main"));
    let closure = up.closure(&root);

    // Have roots are ignored in checkpoint mode.
    let answer = running.try_segments(&root, &[root], SegmentMode::Checkpoint, 0, &[]).unwrap();
    let blobs = decode_frames(&answer.bytes);
    let ids = blob_ids(&blobs);
    // Path order: the order git lists the files in, a blob at its first
    // path.
    let mut seen = BTreeSet::new();
    let by_path: Vec<Oid> =
        closure.files.iter().map(|(_, oid)| *oid).filter(|oid| seen.insert(*oid)).collect();
    assert_eq!(ids, by_path);
    for (oid, (_, content)) in ids.iter().zip(&blobs) {
        assert_eq!(content, &up.blob(oid), "blob {oid}");
    }
    let done = answer.done.unwrap();
    assert_eq!(done.frames, closure.blobs.len() as u64);
    assert_eq!(done.bytes, answer.bytes.len() as u64);
    assert!(!answer.stream_id.is_empty());
    assert!(answer.stream_id.len() <= hr_proto::MAX_STREAM_ID_BYTES);
}

#[test]
fn a_delta_holds_the_frames_the_have_roots_lack() {
    let rig = Rig::new(62, 50, 10);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let up = &rig.upstream;
    let chain = up.first_parents("main");
    running.resolve(&[], &chain, true);
    let roots: Vec<Oid> = chain.iter().map(|commit| up.tree_of(commit)).collect();
    let blobs_of: Vec<BTreeSet<Oid>> = roots.iter().map(|root| up.closure(root).blobs).collect();
    let tip = roots.len() - 1;
    for have in [0, 4, tip - 1] {
        let answer = running.segments(&roots[tip], &[roots[have]], SegmentMode::Delta);
        let ids = blob_ids(&decode_frames(&answer.bytes));
        let sent: BTreeSet<Oid> = ids.iter().copied().collect();
        assert_eq!(sent.len(), ids.len(), "a frame was sent twice");
        let lacking: BTreeSet<Oid> = blobs_of[tip].difference(&blobs_of[have]).copied().collect();
        // Never short, and nothing from outside the wanted closure.
        assert!(sent.is_superset(&lacking), "have {have}");
        assert!(sent.is_subset(&blobs_of[tip]));
        // What is sent beyond need is content the have root holds at a
        // path the walk did not open (an identical file elsewhere).
        let extra: Vec<&Oid> = sent.difference(&lacking).collect();
        assert!(extra.iter().all(|oid| blobs_of[have].contains(*oid)));
        assert!(extra.len() <= 2, "{} frames beyond need for have {have}", extra.len());
        assert_eq!(answer.done.unwrap().frames, ids.len() as u64);
    }
    // Two have roots, and a node that holds the root already.
    let answer = running.segments(&roots[tip], &[roots[0], roots[4]], SegmentMode::Delta);
    let sent: BTreeSet<Oid> = blob_ids(&decode_frames(&answer.bytes)).into_iter().collect();
    let held: BTreeSet<Oid> = blobs_of[0].union(&blobs_of[4]).copied().collect();
    assert!(sent.is_superset(&blobs_of[tip].difference(&held).copied().collect()));
    let nothing = running.segments(&roots[tip], &[roots[tip]], SegmentMode::Delta);
    assert!(nothing.bytes.is_empty());
    let done = nothing.done.unwrap();
    assert_eq!((done.frames, done.bytes), (0, 0));
}

#[test]
fn a_broken_transfer_resumes_at_any_offset_until_the_segments_change() {
    let rig = Rig::new(63, 40, 3);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    // The store is maintained once the worker is idle; after that its
    // segments stay until the next ingest.
    rig.settle();
    let up = &rig.upstream;
    let root = up.tree_of(&up.rev("main"));
    let full = running.segments(&root, &[], SegmentMode::Checkpoint);
    let total = full.bytes.len() as u64;
    let done = full.done.unwrap();
    assert!(total > 2_000);
    // The same request names the same stream.
    assert_eq!(running.segments(&root, &[], SegmentMode::Checkpoint).stream_id, full.stream_id);

    // A resume continues the same bytes: at a frame boundary, inside a
    // frame, at the last byte and at the end.
    let (first_frame, _) = hr_store::Frame::split_first(&full.bytes).unwrap();
    let boundary = first_frame.as_bytes().len() as u64;
    for offset in [1, boundary, boundary + 3, total / 2, total - 1, total] {
        let resumed = running
            .try_segments(&root, &[], SegmentMode::Checkpoint, offset, &full.stream_id)
            .unwrap();
        assert_eq!(resumed.stream_id, full.stream_id);
        let at = usize::try_from(offset).unwrap();
        assert!(resumed.bytes == full.bytes[at..], "resume at {offset}");
        // The totals are those of the whole stream.
        assert_eq!(resumed.done.unwrap(), done);
    }

    let refused_for = |status: &tonic::Status| {
        status
            .metadata()
            .get(hr_proto::META_REFUSED)
            .map(|value| value.to_str().unwrap().to_owned())
    };
    let fail = |offset: u64, stream_id: &[u8]| {
        running
            .try_segments(&root, &[], SegmentMode::Checkpoint, offset, stream_id)
            .map(|_| ())
            .unwrap_err()
    };
    // Past the end, or without the name of the stream: a wrong request.
    assert_eq!(fail(total + 1, &full.stream_id).code(), Code::InvalidArgument);
    assert_eq!(fail(10, &[]).code(), Code::InvalidArgument);
    // Another stream's name: refused, and the node starts again.
    let other = fail(10, &[7u8; 32]);
    assert_eq!(other.code(), Code::FailedPrecondition);
    assert_eq!(refused_for(&other).as_deref(), Some(hr_proto::REFUSED_STREAM));
    // The delta stream of the same root is another stream too.
    let delta = running.segments(&root, &[], SegmentMode::Delta);
    assert_ne!(delta.stream_id, full.stream_id);
    assert!(delta.bytes == full.bytes, "with no have root a delta is everything");

    // An ingest writes a segment: the stream the node was reading is
    // no longer what the server would produce.
    up.commit_file("docs/more.md", b"more content\n", "more");
    running.poll();
    rig.settle();
    let rewritten = fail(boundary, &full.stream_id);
    assert_eq!(rewritten.code(), Code::FailedPrecondition);
    assert_eq!(refused_for(&rewritten).as_deref(), Some(hr_proto::REFUSED_STREAM));
    // From offset zero the transfer works, under a new name, and the
    // frames of the old root are what they were.
    let again = running.segments(&root, &[], SegmentMode::Checkpoint);
    assert_ne!(again.stream_id, full.stream_id);
    assert!(again.bytes == full.bytes);
}

/// A delta stream resumes like a checkpoint: at any offset the rest of
/// the same bytes, under the name the stream began with. The have roots
/// are part of that name, their order is not.
#[test]
fn a_delta_transfer_resumes_at_any_offset_under_its_own_name() {
    let rig = Rig::new(64, 40, 6);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let up = &rig.upstream;
    let chain = up.first_parents("main");
    running.resolve(&[], &chain, true);
    rig.settle();
    let roots: Vec<Oid> = chain.iter().map(|commit| up.tree_of(commit)).collect();
    let (tip, have, other) = (roots[roots.len() - 1], roots[0], roots[1]);
    let full = running.segments(&tip, &[have], SegmentMode::Delta);
    let total = full.bytes.len() as u64;
    let done = full.done.unwrap();
    let frames = decode_frames(&full.bytes);
    assert!(frames.len() >= 2, "the delta is {} frame(s)", frames.len());
    // Not the whole closure: a resume that forgot the have root would
    // continue other bytes.
    let checkpoint = running.segments(&tip, &[], SegmentMode::Checkpoint);
    assert!(total < checkpoint.bytes.len() as u64);

    let (first_frame, _) = hr_store::Frame::split_first(&full.bytes).unwrap();
    let boundary = first_frame.as_bytes().len() as u64;
    for offset in [1, boundary, boundary + 3, total / 2, total - 1, total] {
        let resumed = running
            .try_segments(&tip, &[have], SegmentMode::Delta, offset, &full.stream_id)
            .unwrap();
        assert_eq!(resumed.stream_id, full.stream_id);
        let at = usize::try_from(offset).unwrap();
        assert!(resumed.bytes == full.bytes[at..], "resume at {offset}");
        assert_eq!(resumed.done.unwrap(), done);
    }
    // Two have roots in either order are one stream, and it resumes.
    let both = running.segments(&tip, &[have, other], SegmentMode::Delta);
    let swapped =
        running.try_segments(&tip, &[other, have], SegmentMode::Delta, 1, &both.stream_id).unwrap();
    assert!(swapped.bytes == both.bytes[1..]);

    // A resume names its stream: with another have set, with none, or
    // in the other mode it is another stream and is refused.
    let refused = |haves: &[Oid], mode: SegmentMode| {
        let status =
            running.try_segments(&tip, haves, mode, 1, &full.stream_id).map(|_| ()).unwrap_err();
        assert_eq!(status.code(), Code::FailedPrecondition, "{status:?}");
        let refused = status.metadata().get(hr_proto::META_REFUSED).unwrap().to_str().unwrap();
        assert_eq!(refused, hr_proto::REFUSED_STREAM);
    };
    refused(&[other], SegmentMode::Delta);
    refused(&[], SegmentMode::Delta);
    refused(&[have, other], SegmentMode::Delta);
    refused(&[], SegmentMode::Checkpoint);
    assert_eq!(
        running
            .try_segments(&tip, &[have], SegmentMode::Delta, total + 1, &full.stream_id)
            .map(|_| ())
            .unwrap_err()
            .code(),
        Code::InvalidArgument
    );
}
