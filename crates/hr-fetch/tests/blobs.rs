//! Rules 2 to 8 of the fetcher: misses, their neighbours, one fetch per
//! blob, the bulk switch, bounded waits, completion from verified
//! memory, the full store, cancel and shutdown. Also the faults a blob
//! batch can meet.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::mpsc::channel;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use hr_api::config::FetchConfig;
use hr_api::event::{Outcome, op};
use hr_common::Counter;
use hr_common::error::{Classify, ErrorKind};
use hr_core::{ContentId, Oid};
use hr_fetch::fake::{Call, Fault};
use hr_fetch::fetcher::{BlobOutcome, BlobWant, FetchError, MAX_BULK_STREAMS, SEGMENT_CALLS};
use hr_fetch::upstream::{BlobsDone, SegmentMode};
use hr_fetch::{Upstream, UpstreamError};
use hr_store::Frame;
use support::{
    Answer, Built, Entry, FAR, FORGED_NAMES, Hooked, Node, Signal, SynthServer, answer, commit_id,
    dir, ended, far, file, flat, forged_frame, lone, wait_idle,
};

/// Three directories below the root and one file in it.
fn tree() -> Entry {
    dir(vec![
        (
            "a",
            dir(vec![
                ("1.txt", file("a one\n")),
                ("2.txt", file("a two\n")),
                ("3.txt", file("a three\n")),
            ]),
        ),
        ("b", dir(vec![("1.txt", file("b one\n")), ("2.txt", file("b two\n"))])),
        ("c", dir(vec![("only.txt", file("c only\n"))])),
        ("top.txt", file("top\n")),
    ])
}

/// A server with one commit and a node that holds the commit's trees.
fn setup(name: &str, tree: &Entry, config: FetchConfig) -> (SynthServer, Node, Oid, Built) {
    let server = SynthServer::new(&format!("hr-fetch-{name}"));
    let (commit, built) = server.commit(1, tree);
    let node = Node::new(&format!("hr-fetch-{name}-node"), server.upstream(), config);
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    (server, node, commit, built)
}

fn blob_batches(server: &SynthServer) -> Vec<Vec<ContentId>> {
    server
        .upstream
        .calls()
        .into_iter()
        .filter_map(|call| match call {
            Call::GetBlobs(ids) => Some(ids),
            _ => None,
        })
        .collect()
}

fn segment_calls(server: &SynthServer) -> usize {
    server.upstream.calls().iter().filter(|call| matches!(call, Call::GetSegments(..))).count()
}

/// The content of an answer that carries a frame.
fn frame_of(answer: Answer) -> Arc<[u8]> {
    match answer {
        Ok(BlobOutcome::Unstored(frame)) => frame,
        other => panic!("expected a frame, got {other:?}"),
    }
}

fn content_of(frame: &[u8], id: &ContentId) -> Vec<u8> {
    let frame = Frame::parse(frame).unwrap();
    assert_eq!(frame.id(), *id);
    frame.verify_content().unwrap();
    let mut content = Vec::new();
    frame.decode_into(&mut content).unwrap();
    content
}

#[test]
fn a_miss_takes_its_neighbours_with_it_and_every_blob_is_fetched_once() {
    let (server, node, commit, built) = setup("neighbours", &tree(), FetchConfig::default());
    let want = built.want(commit, "a/1.txt");
    let frame = frame_of(node.read(&want, 1));
    assert_eq!(content_of(&frame, &want.id), b"a one\n");

    // The same directory first, then the sibling directories. The file
    // in the parent is not a neighbour.
    let expected: Vec<ContentId> =
        ["a/1.txt", "a/2.txt", "a/3.txt", "b/1.txt", "b/2.txt", "c/only.txt"]
            .map(|path| built.id(path))
            .to_vec();
    assert_eq!(blob_batches(&server), std::slice::from_ref(&expected));

    // When the batch has ended, its blobs are in the store and reading
    // one of them asks the server nothing.
    node.events.wait_for(op::FETCH_BLOBS, 1);
    for id in &expected {
        assert!(node.blobs.contains(id));
    }
    assert!(!node.blobs.contains(&built.id("top.txt")));
    assert_eq!(node.read(&built.want(commit, "b/2.txt"), 2).unwrap(), BlobOutcome::Stored);
    assert_eq!(node.read(&want, 3).unwrap(), BlobOutcome::Stored);
    assert_eq!(blob_batches(&server).len(), 1);
    assert_eq!(node.content(&built.id("c/only.txt")), b"c only\n");

    // A want that names no parent stays within its directory, and what
    // the node holds is not asked for again.
    let top = built.want(commit, "top.txt");
    assert_eq!(top.parent_tree, None);
    frame_of(node.read(&top, 4));
    assert_eq!(blob_batches(&server)[1], [built.id("top.txt")]);
    node.events.wait_for(op::FETCH_BLOBS, 2);

    // The node counted what the server saw: one tree call, two batches.
    assert_eq!(server.upstream.request_count(), 3);
    assert_eq!(node.counters.get(Counter::FetchRequests), 3);
    assert_eq!(node.counters.get(Counter::FetchBlobBatches), 2);
    assert_eq!(node.counters.get(Counter::FetchBlobs), 7);
    let content: u64 = built.files.values().map(|(_, size)| size).sum();
    assert_eq!(node.counters.get(Counter::FetchBlobContentBytes), content);
    assert!(node.counters.get(Counter::FetchBlobWireBytes) >= content);
    assert_eq!(node.counters.get(Counter::FetchFailures), 0);
    let events = node.events.of(op::FETCH_BLOBS);
    assert_eq!(events[0].outcome, Outcome::Ok);
    assert_eq!(events[0].fields["reason"], "miss");
    assert_eq!(events[0].counters["fetch.requests"], 1);
    assert_eq!(events[0].counters["fetch.blob.count"], 6);
}

#[test]
fn two_waiters_of_one_blob_get_one_request_and_the_same_frame() {
    let (server, node, commit, built) = setup("two-waiters", &tree(), FetchConfig::default());
    let base = server.upstream.request_count();
    let want = built.want(commit, "a/1.txt");
    server.upstream.pause();
    let first = node.ask(&want, 1);
    assert!(server.upstream.wait_for_requests(base + 1, FAR));
    // The batch is in flight. A second reader of the blob, and a reader
    // of a blob that went along as a neighbour, join it.
    let second = node.ask(&want, 2);
    let neighbour = node.ask(&built.want(commit, "b/1.txt"), 3);
    server.upstream.resume();

    let first = frame_of(answer(&first));
    let second = frame_of(answer(&second));
    assert!(Arc::ptr_eq(&first, &second), "both waiters share one allocation");
    assert_eq!(content_of(&first, &want.id), b"a one\n");
    assert_eq!(content_of(&frame_of(answer(&neighbour)), &built.id("b/1.txt")), b"b one\n");
    let batches = blob_batches(&server);
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].iter().filter(|id| **id == want.id).count(), 1);
}

#[test]
fn a_waiter_is_answered_before_the_store_commit_and_later_wants_share_its_frame() {
    let (server, node, commit, built) = setup("before-commit", &tree(), FetchConfig::default());
    let want = built.want(commit, "a/2.txt");
    let (answers, receiver) = channel();
    let (later_answers, later) = channel();
    let blobs = node.blobs.clone();
    let fetcher = node.fetcher.clone();
    node.fetcher.request_blob(
        &want,
        far(),
        1,
        Box::new(move |answer| {
            // On the worker, at the moment the frame verified: the store
            // does not hold the blob yet, so no sync was waited for.
            let stored = blobs.contains(&want.id);
            // A want that arrives now is answered from the same frame,
            // at once.
            fetcher.request_blob(
                &want,
                far(),
                2,
                Box::new(move |answer| later_answers.send(answer).unwrap()),
            );
            answers.send((answer, stored)).unwrap();
        }),
    );
    let (first, stored_at_completion) = receiver.recv_timeout(FAR).unwrap();
    assert!(!stored_at_completion);
    let first = frame_of(first);
    let second = frame_of(later.recv_timeout(FAR).unwrap());
    assert!(Arc::ptr_eq(&first, &second));
    assert_eq!(content_of(&first, &want.id), b"a two\n");

    // The commit follows on the worker; afterwards the answer is the
    // store.
    node.events.wait_for(op::FETCH_BLOBS, 1);
    assert!(node.blobs.contains(&want.id));
    assert_eq!(node.read(&want, 3).unwrap(), BlobOutcome::Stored);
    assert_eq!(blob_batches(&server).len(), 1);
}

#[test]
fn at_most_four_batches_are_in_flight_and_misses_that_arrive_meanwhile_share_the_next() {
    let (server, node, commit, built) = setup("four", &flat(8, "four"), FetchConfig::default());
    let base = server.upstream.request_count();
    server.upstream.pause();
    let mut waiting = Vec::new();
    for number in 0..4 {
        waiting.push(node.ask(&lone(&built, commit, number), number as u64));
        // Each miss goes out at once, alone.
        assert!(server.upstream.wait_for_requests(base + number + 1, FAR));
    }
    // Four are in flight: these two wait, and leave together.
    waiting.push(node.ask(&lone(&built, commit, 4), 4));
    waiting.push(node.ask(&lone(&built, commit, 5), 5));
    server.upstream.resume();
    for answers in &waiting {
        frame_of(answer(answers));
    }
    let batches = blob_batches(&server);
    assert_eq!(batches.len(), 5);
    for (number, batch) in batches[..4].iter().enumerate() {
        assert_eq!(*batch, [lone(&built, commit, number).id]);
    }
    assert_eq!(batches[4], [lone(&built, commit, 4).id, lone(&built, commit, 5).id]);
}

#[test]
fn the_bulk_switch_comes_at_exactly_thirty_two_batches_of_one_commit() {
    let (server, node, commit, built) =
        setup("bulk-batches", &flat(40, "bulk"), FetchConfig::default());
    assert_eq!(FetchConfig::default().bulk_after_batches, 32);
    for number in 0..32 {
        frame_of(node.read(&lone(&built, commit, number), number as u64));
        assert_eq!(segment_calls(&server), 0, "after batch {}", number + 1);
    }
    assert_eq!(blob_batches(&server).len(), 32);
    assert_eq!(node.counters.get(Counter::FetchBulkSwitches), 0);
    // A read returns when its frame verified; the batches are stored a
    // moment later. Waiting for that makes the counts below exact: the
    // stream then brings 8 blobs the store lacks and 32 it skips.
    node.events.wait_for(op::FETCH_BLOBS, 32);

    // The miss that would be batch 33 moves the commit to a segment
    // stream, which answers it with its frame.
    let want = lone(&built, commit, 32);
    let frame = frame_of(node.read(&want, 32));
    assert_eq!(content_of(&frame, &want.id), b"bulk 32\n");
    assert_eq!(blob_batches(&server).len(), 32);
    assert_eq!(segment_calls(&server), 1);
    assert_eq!(node.counters.get(Counter::FetchBulkSwitches), 1);

    // The stream made the whole commit present: no later read of it
    // asks the server anything.
    node.events.wait_for(op::FETCH_SEGMENTS, 1);
    for number in 33..40 {
        assert_eq!(node.read(&lone(&built, commit, number), 99).unwrap(), BlobOutcome::Stored);
    }
    assert_eq!(server.upstream.request_count(), 1 + 32 + 1);
    assert_eq!(node.counters.get(Counter::FetchRequests), 34);
    assert_eq!(node.counters.get(Counter::FetchSegmentCalls), 1);
    assert_eq!(node.counters.get(Counter::FetchBlobs), 40);
    let event = &node.events.of(op::FETCH_SEGMENTS)[0];
    assert_eq!(event.outcome, Outcome::Ok);
    assert_eq!(event.fields["reason"], "miss");
    assert_eq!(event.commit, Some(commit.to_string()));
}

#[test]
fn the_bulk_switch_counts_per_commit_not_across_commits() {
    let (server, node, commit, built) =
        setup("bulk-commits", &flat(60, "per"), FetchConfig::default());
    // The same tree under a second commit: a want names the commit its
    // file's node was first issued under.
    let other = commit_id(2);
    for number in 0..40 {
        let named = if number % 2 == 0 { commit } else { other };
        frame_of(node.read(&lone(&built, named, number), number as u64));
    }
    // Forty batches, twenty of each commit: no switch.
    assert_eq!((blob_batches(&server).len(), segment_calls(&server)), (40, 0));
    assert_eq!(node.counters.get(Counter::FetchBulkSwitches), 0);

    // Twelve more of the first commit make its thirty-two; the next
    // one switches it, and only it.
    for number in 40..52 {
        frame_of(node.read(&lone(&built, commit, number), number as u64));
    }
    assert_eq!((blob_batches(&server).len(), segment_calls(&server)), (52, 0));
    frame_of(node.read(&lone(&built, commit, 52), 52));
    assert_eq!((blob_batches(&server).len(), segment_calls(&server)), (52, 1));
    assert_eq!(node.counters.get(Counter::FetchBulkSwitches), 1);
}

#[test]
fn the_bulk_switch_comes_at_exactly_two_thousand_missed_blobs_of_one_commit() {
    let server = SynthServer::new("hr-fetch-bulk-blobs");
    let (commit, built) = server.commit(1, &flat(2001, "many"));
    let (decoy_commit, decoys) = server.commit(2, &flat(4, "decoy"));
    for (name, wants) in [("at", 2000usize), ("over", 2001)] {
        let node = Node::new(
            &format!("hr-fetch-bulk-blobs-{name}"),
            server.upstream(),
            FetchConfig::default(),
        );
        assert_eq!(FetchConfig::default().bulk_after_blobs, 2_000);
        node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
        let base = server.upstream.calls().len();

        // Four batches of another commit are held in flight, so that the
        // wants of this one pile up without a batch going out.
        server.upstream.pause();
        let mut held = Vec::new();
        for number in 0..4 {
            held.push(node.ask(&lone(&decoys, decoy_commit, number), 10_000 + number as u64));
            assert!(server.upstream.wait_for_requests(base + number + 1, FAR));
        }
        let waiting: Vec<_> = (0..wants)
            .map(|number| node.ask(&lone(&built, commit, number), number as u64))
            .collect();
        server.upstream.resume();
        for answers in held.iter().chain(&waiting) {
            assert!(answer(answers).is_ok());
        }

        let calls = server.upstream.calls().split_off(base + 4);
        let batched: Vec<ContentId> = calls
            .iter()
            .filter_map(|call| match call {
                Call::GetBlobs(ids) => Some(ids.clone()),
                _ => None,
            })
            .flatten()
            .collect();
        let streams = calls.iter().filter(|call| matches!(call, Call::GetSegments(..))).count();
        // The first 2,000 missed blobs leave in batches of at most 256,
        // far fewer than 32 of them. The next one switches the commit.
        let first: Vec<ContentId> =
            (0..2000).map(|number| lone(&built, commit, number).id).collect();
        assert_eq!(batched, first, "{name}");
        assert_eq!(calls.len() - streams, 8, "{name}");
        assert_eq!(streams, wants - 2000, "{name}");
        assert_eq!(node.counters.get(Counter::FetchBulkSwitches), (wants - 2000) as u64);
    }
}

#[test]
fn a_want_ends_at_its_deadline_and_the_batch_still_publishes() {
    let (server, node, commit, built) = setup("deadline", &tree(), FetchConfig::default());
    let base = server.upstream.request_count();
    let want = built.want(commit, "a/1.txt");
    server.upstream.pause();
    let soon = node.ask_until(&want, 1, Instant::now() + Duration::from_millis(10));
    let patient = node.ask(&want, 2);
    let error = answer(&soon).unwrap_err();
    assert!(matches!(&error, FetchError::Timeout { what } if what.contains("blob")), "{error}");
    assert_eq!((error.kind(), error.code()), (ErrorKind::Unavailable, "fetch.timeout"));
    // It ended once: the completion is gone with its one answer.
    ended(&soon);
    assert_eq!(node.counters.get(Counter::FetchWaitTimeouts), 1);
    assert!(server.upstream.wait_for_requests(base + 1, FAR));

    // The request was not stopped: the other waiter is served, and the
    // blob is stored.
    server.upstream.resume();
    frame_of(answer(&patient));
    node.events.wait_for(op::FETCH_BLOBS, 1);
    assert_eq!(node.read(&want, 3).unwrap(), BlobOutcome::Stored);
    assert_eq!(blob_batches(&server).len(), 1);
    assert_eq!(node.counters.get(Counter::FetchWaitTimeouts), 1);
}

#[test]
fn a_slow_server_is_waited_for_within_the_bound() {
    let (server, node, commit, built) = setup("slow", &tree(), FetchConfig::default());
    let want = built.want(commit, "c/only.txt");
    let delay = Duration::from_millis(30);
    server.upstream.inject(Fault::Delay(delay));
    // Slow is not failed: the read waits, and is answered. What a read
    // gets when its bound passes first is the test above, which holds
    // the server instead of racing a clock.
    let started = Instant::now();
    assert_eq!(content_of(&frame_of(node.read(&want, 1)), &want.id), b"c only\n");
    assert!(started.elapsed() >= delay);
    assert_eq!(node.counters.get(Counter::FetchWaitTimeouts), 0);
    node.events.wait_for(op::FETCH_BLOBS, 1);
    assert_eq!(node.read(&want, 2).unwrap(), BlobOutcome::Stored);
    assert_eq!(blob_batches(&server).len(), 1);
}

#[test]
fn a_cancel_ends_one_want_once_and_does_not_stop_the_fetch() {
    let (server, node, commit, built) = setup("cancel", &tree(), FetchConfig::default());
    let base = server.upstream.request_count();
    let want = built.want(commit, "b/1.txt");
    server.upstream.pause();
    let interrupted = node.ask(&want, 7);
    let other = node.ask(&want, 8);
    assert!(server.upstream.wait_for_requests(base + 1, FAR));
    node.fetcher.cancel(7);
    let error = answer(&interrupted).unwrap_err();
    assert!(matches!(error, FetchError::Cancelled), "{error}");
    assert_eq!((error.kind(), error.code()), (ErrorKind::Unavailable, "fetch.cancelled"));
    // A second cancel of the key, and a key that never waited, are
    // ignored; the want ended once.
    node.fetcher.cancel(7);
    node.fetcher.cancel(999);
    ended(&interrupted);

    server.upstream.resume();
    frame_of(answer(&other));
    node.events.wait_for(op::FETCH_BLOBS, 1);
    assert!(node.blobs.contains(&want.id));

    // A key whose want was answered is unknown: nothing happens.
    let answered = node.ask(&built.want(commit, "top.txt"), 9);
    frame_of(answer(&answered));
    node.fetcher.cancel(9);
    ended(&answered);
}

#[test]
fn a_shutdown_abandons_every_want_and_every_later_call() {
    let (server, node, commit, built) =
        setup("shutdown", &flat(8, "drain"), FetchConfig::default());
    let base = server.upstream.request_count();
    server.upstream.pause();
    let mut waiting = Vec::new();
    for number in 0..4 {
        waiting.push(node.ask(&lone(&built, commit, number), number as u64));
        assert!(server.upstream.wait_for_requests(base + number + 1, FAR));
    }
    // One more that waits for a batch, and one that joins a batch in
    // flight.
    waiting.push(node.ask(&lone(&built, commit, 4), 4));
    waiting.push(node.ask(&lone(&built, commit, 0), 5));

    node.fetcher.shutdown();
    for answers in &waiting {
        let error = answer(answers).unwrap_err();
        assert!(matches!(error, FetchError::Abandoned), "{error}");
        assert_eq!((error.kind(), error.code()), (ErrorKind::Unavailable, "fetch.abandoned"));
        ended(answers);
    }
    // Afterwards every want and every call ends the same way, at once.
    let late = answer(&node.ask(&lone(&built, commit, 6), 6)).unwrap_err();
    assert!(matches!(late, FetchError::Abandoned));
    let other = commit_id(2);
    assert!(matches!(
        node.fetcher.ensure_snapshot(&other, None, far()),
        Err(FetchError::Abandoned)
    ));
    assert!(matches!(node.fetcher.prefetch_blobs(&commit, far()), Err(FetchError::Abandoned)));
    node.fetcher.shutdown();

    // The batches in flight were not stopped: they are verified and
    // stored when they arrive. The want that waited for a batch was
    // never sent.
    server.upstream.resume();
    node.events.wait_for(op::FETCH_BLOBS, 4);
    for number in 0..4 {
        assert!(node.blobs.contains(&lone(&built, commit, number).id));
    }
    assert!(!node.blobs.contains(&lone(&built, commit, 4).id));
    assert_eq!(blob_batches(&server).len(), 4);
}

#[test]
fn a_server_that_is_down_fails_the_read_and_the_next_read_asks_again() {
    let (server, node, commit, built) = setup("down", &tree(), FetchConfig::default());
    let want = built.want(commit, "a/1.txt");
    server.upstream.inject(Fault::Down);
    let error = node.read(&want, 1).unwrap_err();
    assert!(matches!(error, FetchError::Upstream(UpstreamError::Unavailable(_))), "{error}");
    assert_eq!((error.kind(), error.code()), (ErrorKind::Unavailable, "upstream.unavailable"));
    node.events.wait_for(op::FETCH_BLOBS, 1);
    assert_eq!(node.events.of(op::FETCH_BLOBS)[0].outcome, Outcome::Error);
    assert_eq!(node.counters.get(Counter::FetchFailures), 1);
    assert_eq!(node.blobs.stats().frames, 0);

    // Nothing was remembered about the failure.
    server.upstream.clear_faults();
    frame_of(node.read(&want, 2));
    assert_eq!(blob_batches(&server).len(), 2);
}

#[test]
fn a_cut_batch_keeps_what_verified_and_fails_the_rest() {
    let (server, node, commit, built) = setup("cut", &tree(), FetchConfig::default());
    let base = server.upstream.request_count();
    let frame_len = |path: &str| {
        server.blobs.snapshot().frame(&built.id(path)).unwrap().as_bytes().len() as u64
    };
    // The stream breaks ten bytes into its third frame.
    let cut = frame_len("a/1.txt") + frame_len("a/2.txt") + 10;
    server.upstream.pause();
    let first = node.ask(&built.want(commit, "a/1.txt"), 1);
    assert!(server.upstream.wait_for_requests(base + 1, FAR));
    let third = node.ask(&built.want(commit, "a/3.txt"), 3);
    let fifth = node.ask(&built.want(commit, "b/2.txt"), 5);
    server.upstream.inject(Fault::CutAfter(cut));
    server.upstream.set_piece_bytes(7);
    server.upstream.resume();

    frame_of(answer(&first));
    for cut_off in [&third, &fifth] {
        let error = answer(cut_off).unwrap_err();
        assert!(matches!(error, FetchError::Upstream(UpstreamError::Unavailable(_))), "{error}");
    }
    node.events.wait_for(op::FETCH_BLOBS, 1);
    for (path, id) in built.files.iter().map(|(path, (id, _))| (path, id)) {
        let whole = matches!(path.as_str(), "a/1.txt" | "a/2.txt");
        assert_eq!(node.blobs.contains(id), whole, "{path}");
    }
    assert_eq!(node.counters.get(Counter::FetchFailures), 1);

    // The next read asks for what is still absent, and gets it.
    server.upstream.clear_faults();
    frame_of(node.read(&built.want(commit, "a/3.txt"), 6));
    let again = &blob_batches(&server)[1];
    assert_eq!(*again, ["a/3.txt", "b/1.txt", "b/2.txt", "c/only.txt"].map(|path| built.id(path)));
}

#[test]
fn a_corrupt_blob_is_never_stored_and_never_handed_out() {
    let (server, node, commit, built) = setup("corrupt", &tree(), FetchConfig::default());
    let bad = built.want(commit, "a/2.txt");
    server.upstream.inject(Fault::CorruptBlob(bad.id));

    // Wanted itself: the reader gets a typed error.
    let error = node.read(&bad, 1).unwrap_err();
    assert!(matches!(error, FetchError::Corrupt(_)), "{error}");
    assert_eq!((error.kind(), error.code()), (ErrorKind::Corrupt, "fetch.corrupt"));
    node.events.wait_for(op::FETCH_BLOBS, 1);
    assert_eq!(node.blobs.stats().frames, 0);
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 1);

    // Along as a neighbour: the wanted blob before it is served, the
    // damaged frame ends the transfer, and nothing after it is trusted.
    frame_of(node.read(&built.want(commit, "a/1.txt"), 2));
    node.events.wait_for(op::FETCH_BLOBS, 2);
    for (path, (id, _)) in &built.files {
        assert_eq!(node.blobs.contains(id), path == "a/1.txt", "{path}");
    }
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 2);

    // Nothing is remembered: an intact copy is taken.
    server.upstream.clear_faults();
    assert_eq!(content_of(&frame_of(node.read(&bad, 3)), &bad.id), b"a two\n");
    node.events.wait_for(op::FETCH_BLOBS, 3);
    assert_eq!(node.blobs.snapshot().verify(1).unwrap(), node.blobs.stats().frames);
}

#[test]
fn a_blob_the_server_lacks_is_missing_and_its_neighbours_still_arrive() {
    let (server, node, commit, built) = setup("missing", &tree(), FetchConfig::default());
    let gone = built.want(commit, "a/2.txt");
    server.upstream.inject(Fault::MissingBlob(gone.id));
    let error = node.read(&gone, 1).unwrap_err();
    assert!(matches!(&error, FetchError::NotOnServer { what } if what.contains("blob")), "{error}");
    assert_eq!((error.kind(), error.code()), (ErrorKind::Missing, "fetch.not_on_server"));
    node.events.wait_for(op::FETCH_BLOBS, 1);
    // An absence the server states is an answer, not a failed call.
    assert_eq!(node.events.of(op::FETCH_BLOBS)[0].outcome, Outcome::Ok);
    for (path, (id, _)) in &built.files {
        let fetched = path != "a/2.txt" && path != "top.txt";
        assert_eq!(node.blobs.contains(id), fetched, "{path}");
    }
    // The next read asks again, and nothing else is asked for twice.
    assert!(node.read(&gone, 2).is_err());
    assert_eq!(blob_batches(&server)[1], [gone.id]);
}

#[test]
fn a_full_store_still_serves_and_stores_nothing() {
    let (server, node, commit, built) = setup("full", &flat(40, "full"), FetchConfig::default());
    node.fetcher.set_store_limit(Some(1));
    let want = lone(&built, commit, 0);
    for round in 0..2usize {
        let frame = frame_of(node.read(&want, round as u64));
        assert_eq!(content_of(&frame, &want.id), b"full 0\n");
        node.events.wait_for(op::FETCH_BLOBS, round + 1);
        assert!(!node.blobs.contains(&want.id));
    }
    assert_eq!(blob_batches(&server).len(), 2);
    assert_eq!(node.counters.get(Counter::FetchBlobs), 0);

    // Nothing a segment stream brought would stay, so the bulk switch
    // does not count while the store is full.
    for number in 1..40 {
        frame_of(node.read(&lone(&built, commit, number), 100 + number as u64));
    }
    assert_eq!((blob_batches(&server).len(), segment_calls(&server)), (41, 0));
    let error = node.fetcher.prefetch_blobs(&commit, far()).unwrap_err();
    assert!(matches!(error, FetchError::StoreFull(_)), "{error}");
    assert_eq!(segment_calls(&server), 0);

    // With room again the blob is stored on its next read.
    node.fetcher.set_store_limit(None);
    node.events.wait_for(op::FETCH_BLOBS, 41);
    frame_of(node.read(&want, 9));
    node.events.wait_for(op::FETCH_BLOBS, 42);
    assert!(node.blobs.contains(&want.id));
}

#[test]
fn a_failed_segment_stream_fails_its_readers_and_the_next_read_starts_another() {
    let (server, node, commit, built) =
        setup("bulk-fail", &flat(40, "retry"), FetchConfig::default());
    for number in 0..32 {
        frame_of(node.read(&lone(&built, commit, number), number as u64));
    }
    node.events.wait_for(op::FETCH_BLOBS, 32);
    server.upstream.inject(Fault::Down);
    let error = node.read(&lone(&built, commit, 32), 32).unwrap_err();
    assert!(matches!(error, FetchError::Upstream(UpstreamError::Unavailable(_))), "{error}");
    // A broken stream is resumed a bounded number of times.
    node.events.wait_for(op::FETCH_SEGMENTS, 1);
    assert_eq!(segment_calls(&server) as u64, SEGMENT_CALLS);
    assert_eq!(node.events.of(op::FETCH_SEGMENTS)[0].outcome, Outcome::Error);

    // The commit stays with its stream: the next read starts it again,
    // and no further batch goes out.
    server.upstream.clear_faults();
    let want = lone(&built, commit, 33);
    assert_eq!(content_of(&frame_of(node.read(&want, 33)), &want.id), b"retry 33\n");
    node.events.wait_for(op::FETCH_SEGMENTS, 2);
    assert_eq!(blob_batches(&server).len(), 32);
    assert_eq!(segment_calls(&server) as u64, SEGMENT_CALLS + 1);
    assert_eq!(node.counters.get(Counter::FetchBulkSwitches), 1);
    for number in 0..40 {
        assert!(node.blobs.contains(&lone(&built, commit, number).id));
    }
    let last = server.upstream.calls().pop().unwrap();
    assert!(matches!(last, Call::GetSegments(_, SegmentMode::Checkpoint, _)), "{last:?}");
}

#[test]
fn the_fetcher_keeps_the_stores_it_writes_searchable() {
    let (server, node, commit, built) =
        setup("maintain", &flat(30, "upkeep"), FetchConfig::default());
    // Thirty misses leave thirty segments. A lookup searches every
    // segment no index run covers, so the writer indexes them as it
    // goes: fewer than the threshold are ever left waiting.
    for number in 0..30 {
        frame_of(node.read(&lone(&built, commit, number), number as u64));
        node.events.wait_for(op::FETCH_BLOBS, number + 1);
    }
    // The upkeep follows the event of the batch that made it due.
    let deadline = far();
    while node.blobs.stats().unindexed_segments >= hr_fetch::fetcher::MAINTAIN_AFTER_SEGMENTS {
        assert!(Instant::now() < deadline, "the segments were never indexed");
        std::thread::sleep(Duration::from_millis(1));
    }
    assert!(node.blobs.stats().index_runs >= 1);
    for number in 0..30 {
        let want = lone(&built, commit, number);
        assert_eq!(node.read(&want, 99).unwrap(), BlobOutcome::Stored);
        assert_eq!(node.content(&want.id), format!("upkeep {number}\n").as_bytes());
    }
    assert_eq!(node.blobs.snapshot().verify(1).unwrap(), node.blobs.stats().frames);
    assert_eq!(blob_batches(&server).len(), 30);

    // Closure deltas leave one run each; the owner of idle time merges
    // them, and every tree stays readable.
    for number in 2..12u16 {
        let (commit, built) = server.commit(number, &flat(30, &format!("upkeep {number}")));
        node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    }
    let before = node.trees.stats();
    let done = node.fetcher.maintain().unwrap();
    let after = node.trees.stats();
    assert!(done.trees.merged_runs >= 2 && !done.lost_data(), "{done:?}");
    assert!(after.runs < before.runs, "{before:?} to {after:?}");
    assert_eq!(node.trees.snapshot().verify().unwrap(), after.records);
    assert_eq!(node.fetcher.maintain().unwrap().trees.merged_runs, 0);
    assert_eq!(node.counters.get(Counter::FetchFailures), 0);
}

/// The upkeep is not left undone by a burst. A transfer that finds
/// another thread at the upkeep leaves it to that thread, and the
/// segments that arrive during a pass are due when it ends: with one
/// want to a batch and four batches at a time, many arrive during one
/// pass, and no transfer comes after the burst to notice them.
#[test]
fn segments_that_arrive_during_an_upkeep_pass_are_indexed_when_the_burst_ends() {
    let config = FetchConfig {
        neighbour_max_blobs: 1,
        bulk_after_batches: u32::MAX,
        bulk_after_blobs: u32::MAX,
        ..FetchConfig::default()
    };
    let (server, node, commit, built) = setup("upkeep-burst", &flat(400, "burst"), config);
    let waiting: Vec<_> =
        (0..400).map(|number| node.ask(&lone(&built, commit, number), number as u64)).collect();
    for answers in &waiting {
        frame_of(answer(answers));
    }
    wait_idle(&node);
    assert_eq!(blob_batches(&server).len(), 400);
    let stats = node.blobs.stats();
    assert!(
        stats.unindexed_segments < hr_fetch::fetcher::MAINTAIN_AFTER_SEGMENTS,
        "{} segments wait for an index and no transfer is left to index them",
        stats.unindexed_segments
    );
    assert_eq!((stats.frames, node.counters.get(Counter::FetchFailures)), (400, 0));
}

/// The content hash decides on the path into the store. A flipped byte
/// (`Fault::CorruptBlob`) is refused by the frame checksum before the
/// content is looked at; this frame passes the checksum and holds other
/// content than its id names.
#[test]
fn a_frame_with_a_right_checksum_and_other_content_is_refused_by_its_hash() {
    let forged = forged_frame();
    let server = SynthServer::new("hr-fetch-forged");
    let (commit, built) = server.commit(1, &dir(vec![("w.txt", file(FORGED_NAMES))]));
    let wanted = built.id("w.txt");
    let hooked = Hooked::new(&server.upstream);
    let node = Node::new("hr-fetch-forged-node", hooked.clone(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    hooked.on_blobs(move |_, _, sink| {
        sink.frames(&forged).map_err(UpstreamError::Rejected)?;
        Ok(BlobsDone { missing: Vec::new() })
    });
    let error = node.read(&built.want(commit, "w.txt"), 1).unwrap_err();
    assert!(
        matches!(&error, FetchError::Corrupt(reason) if reason.contains("hashes to")),
        "{error}"
    );
    node.events.wait_for(op::FETCH_BLOBS, 1);
    assert!(!node.blobs.contains(&wanted));
    assert_eq!(node.blobs.stats().frames, 0);
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 1);
    // The same with a store that takes nothing: the check in memory.
    node.fetcher.set_store_limit(Some(1));
    let error = node.read(&built.want(commit, "w.txt"), 2).unwrap_err();
    assert!(
        matches!(&error, FetchError::Corrupt(reason) if reason.contains("hashes to")),
        "{error}"
    );
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 2);
}

/// A frame header is 64 bytes from the wire. One that states more
/// stored bytes than its content can take is not a frame any writer
/// makes; a receiver that waited for the rest would keep every byte
/// that follows in memory.
#[test]
fn a_frame_header_that_states_a_terabyte_for_ten_bytes_is_refused() {
    let (_server, hooked, node, commit, built) = hooked_setup("header");
    let seen = Arc::new(Mutex::new((0usize, None::<String>)));
    hooked.on_blobs({
        let seen = seen.clone();
        move |_, ids, sink| {
            let ContentId::Blob(oid) = ids[0] else { panic!("a blob id") };
            let mut header = [0u8; 64];
            header[..4].copy_from_slice(b"HRFR");
            header[5] = 1; // the stored bytes are one zstd frame
            header[8..28].copy_from_slice(oid.as_bytes());
            header[40..48].copy_from_slice(&(1u64 << 40).to_le_bytes());
            header[48..56].copy_from_slice(&10u64.to_le_bytes());
            let piece = vec![0xabu8; 1 << 20];
            let mut taken = 0;
            let mut refused = sink.frames(&header).err();
            while refused.is_none() && taken < 8 << 20 {
                refused = sink.frames(&piece).err();
                taken += piece.len();
            }
            *seen.lock().unwrap() = (taken, refused.as_ref().map(|rejected| rejected.0.clone()));
            match refused {
                Some(rejected) => Err(UpstreamError::Rejected(rejected)),
                None => Err(UpstreamError::Unavailable("the server stopped".to_owned())),
            }
        }
    });
    let error = node.read(&built.want(commit, "a/1.txt"), 1).unwrap_err();
    wait_idle(&node);
    let (taken, refused) = seen.lock().unwrap().clone();
    assert!(refused.is_some(), "the fetcher took {taken} bytes for a frame of 10 bytes");
    assert_eq!(taken, 0, "the header alone says the frame is not one");
    assert!(matches!(error, FetchError::Corrupt(_)), "{error}");
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 1);
}

/// A server with one commit behind a [`Hooked`], and a node that holds
/// the commit's trees.
fn hooked_setup(name: &str) -> (SynthServer, Arc<Hooked>, Node, Oid, Built) {
    let server = SynthServer::new(&format!("hr-fetch-{name}"));
    let (commit, built) = server.commit(1, &tree());
    let hooked = Hooked::new(&server.upstream);
    let node = Node::new(&format!("hr-fetch-{name}-node"), hooked.clone(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    (server, hooked, node, commit, built)
}

/// `done` is called exactly once when the fetch failed: for every
/// waiter of a blob, not for the first.
#[test]
fn every_waiter_of_a_blob_whose_batch_failed_is_answered() {
    let (server, node, commit, built) = setup("fail-waiters", &tree(), FetchConfig::default());
    let base = server.upstream.request_count();
    let want = built.want(commit, "a/1.txt");
    server.upstream.pause();
    let waiting = [node.ask(&want, 1), node.ask(&want, 2), node.ask(&want, 3)];
    assert!(server.upstream.wait_for_requests(base + 1, FAR));
    // The batch is held at the server and fails when it is let go.
    server.upstream.inject(Fault::Down);
    server.upstream.resume();
    for answers in &waiting {
        let error = answer(answers).unwrap_err();
        assert!(matches!(error, FetchError::Upstream(UpstreamError::Unavailable(_))), "{error}");
        ended(answers);
    }
    assert_eq!(blob_batches(&server).len(), 1);
}

/// The same for the readers that wait for a segment stream: when it
/// fails, each of them is told.
#[test]
fn every_reader_that_waits_for_a_failed_segment_stream_is_answered() {
    let (server, node, commit, built) =
        setup("fail-stream-readers", &flat(40, "readers"), FetchConfig::default());
    for number in 0..32 {
        frame_of(node.read(&lone(&built, commit, number), number as u64));
    }
    node.events.wait_for(op::FETCH_BLOBS, 32);
    let base = server.upstream.request_count();
    server.upstream.pause();
    // The miss that would be batch 33 switches the commit: its stream
    // is held at the server, and the planner hands it two more readers.
    let mut waiting = vec![node.ask(&lone(&built, commit, 32), 32)];
    assert!(server.upstream.wait_for_requests(base + 1, FAR));
    waiting.push(node.ask(&lone(&built, commit, 33), 33));
    waiting.push(node.ask(&lone(&built, commit, 34), 34));
    // Time for the planner to hand them over. A run in which it had
    // none still passes: the two are then failed by a stream of their
    // own.
    std::thread::sleep(Duration::from_millis(100));
    server.upstream.inject(Fault::Down);
    server.upstream.resume();
    for answers in &waiting {
        let error = answer(answers).unwrap_err();
        assert!(matches!(error, FetchError::Upstream(UpstreamError::Unavailable(_))), "{error}");
        ended(answers);
    }
    assert_eq!(blob_batches(&server).len(), 32);
}

/// A want that every waiter left before its batch was formed is not
/// sent: nobody waits for the blob.
#[test]
fn a_want_that_was_cancelled_before_its_batch_is_not_fetched() {
    let (server, node, commit, built) =
        setup("cancel-queued", &flat(8, "queued"), FetchConfig::default());
    let base = server.upstream.request_count();
    server.upstream.pause();
    let mut waiting = Vec::new();
    for number in 0..4 {
        waiting.push(node.ask(&lone(&built, commit, number), number as u64));
        assert!(server.upstream.wait_for_requests(base + number + 1, FAR));
    }
    // Four batches are in flight. Two more wants wait for a batch; one
    // of them is cancelled.
    let cancelled = node.ask(&lone(&built, commit, 4), 4);
    waiting.push(node.ask(&lone(&built, commit, 5), 5));
    node.fetcher.cancel(4);
    assert!(matches!(answer(&cancelled), Err(FetchError::Cancelled)));
    server.upstream.resume();
    for answers in &waiting {
        frame_of(answer(answers));
    }
    node.events.wait_for(op::FETCH_BLOBS, 5);
    let gone = lone(&built, commit, 4).id;
    let batches = blob_batches(&server);
    assert_eq!(batches.len(), 5);
    assert!(
        batches.iter().flatten().all(|id| *id != gone),
        "a blob nobody waits for was asked for"
    );
    assert!(!node.blobs.contains(&gone));
}

/// Nothing is remembered about a failure, the count of the bulk switch
/// included: thirty-two reads of one file while the server is down do
/// not move the commit to a segment stream when the server is back.
#[test]
fn a_miss_batch_that_failed_does_not_count_for_the_bulk_switch() {
    let (server, node, commit, built) =
        setup("bulk-failed", &flat(40, "failed"), FetchConfig::default());
    assert_eq!(FetchConfig::default().bulk_after_batches, 32);
    let want = lone(&built, commit, 0);
    server.upstream.inject(Fault::Down);
    for key in 0..32 {
        let error = node.read(&want, key).unwrap_err();
        assert!(matches!(error, FetchError::Upstream(UpstreamError::Unavailable(_))), "{error}");
        // The count is given back when the batch has ended.
        node.events.wait_for(op::FETCH_BLOBS, usize::try_from(key).unwrap() + 1);
        wait_idle(&node);
    }
    assert_eq!((blob_batches(&server).len(), segment_calls(&server)), (32, 0));

    // The server is back: the next read is a miss batch like the first.
    server.upstream.clear_faults();
    frame_of(node.read(&want, 99));
    node.events.wait_for(op::FETCH_BLOBS, 33);
    assert_eq!((blob_batches(&server).len(), segment_calls(&server)), (33, 0));
    assert_eq!(node.counters.get(Counter::FetchBulkSwitches), 0);
    assert!(node.blobs.contains(&want.id));
    assert!(!node.blobs.contains(&lone(&built, commit, 1).id));

    // Batches that end well still count: thirty-one more make the
    // thirty-two of the commit, and the next miss switches it.
    for number in 1..32 {
        frame_of(node.read(&lone(&built, commit, number), 100 + number as u64));
    }
    assert_eq!(segment_calls(&server), 0);
    frame_of(node.read(&lone(&built, commit, 32), 132));
    assert_eq!(segment_calls(&server), 1);
    assert_eq!(node.counters.get(Counter::FetchBulkSwitches), 1);
}

/// A store that refuses a write during a miss batch still serves the
/// blob (rule 7), and the refusal is in the batch's event and counted:
/// a fallback is never silent.
#[cfg(unix)]
#[test]
fn a_store_failure_during_a_miss_batch_is_in_the_event_of_the_batch() {
    use std::os::unix::fs::PermissionsExt;

    let (server, node, commit, built) =
        setup("store-refuses", &flat(4, "refuse"), FetchConfig::default());
    let blobs_dir = node.dir.path().join("store/blobs");
    let mode = std::fs::metadata(&blobs_dir).unwrap().permissions().mode();
    std::fs::set_permissions(&blobs_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
    // A user that may write anywhere (root) cannot make the store
    // refuse this way.
    let probe = blobs_dir.join("probe");
    if std::fs::write(&probe, b"").is_ok() {
        std::fs::remove_file(&probe).unwrap();
        std::fs::set_permissions(&blobs_dir, std::fs::Permissions::from_mode(mode)).unwrap();
        println!("SKIPPED: this user can write into a read-only directory");
        return;
    }
    let want = lone(&built, commit, 0);
    let frame = frame_of(node.read(&want, 1));
    assert_eq!(content_of(&frame, &want.id), b"refuse 0\n");
    node.events.wait_for(op::FETCH_BLOBS, 1);
    std::fs::set_permissions(&blobs_dir, std::fs::Permissions::from_mode(mode)).unwrap();
    assert!(!node.blobs.contains(&want.id));
    assert_eq!(node.counters.get(Counter::FetchFailures), 1);
    assert_eq!(node.counters.get(Counter::FetchBlobs), 0);
    let event = &node.events.of(op::FETCH_BLOBS)[0];
    // The server call went well, so the event is not a failed call; the
    // store's refusal is named beside it.
    assert_eq!(event.outcome, Outcome::Ok);
    let named = event.fields["store_error"].as_str().unwrap();
    assert!(named.contains("store/blobs"), "{named}");
    assert!(!event.counters.contains_key("fetch.blob.count"));

    // The store takes writes again: the blob is fetched again and
    // stored, and that batch's event names no store failure.
    frame_of(node.read(&want, 2));
    node.events.wait_for(op::FETCH_BLOBS, 2);
    assert!(node.blobs.contains(&want.id));
    assert!(!node.events.of(op::FETCH_BLOBS)[1].fields.contains_key("store_error"));
    assert_eq!(blob_batches(&server).len(), 2);
}

/// Rule 3, the queue: a want that was queued, answered by another
/// transfer and not stored, and wanted again, has two entries in the
/// queue. The two stand for one blob: one batch asks for it once, and
/// the honest answer fails no read of the batch.
#[test]
fn a_blob_that_was_queued_twice_is_asked_for_once() {
    let server = SynthServer::new("hr-fetch-queued-twice");
    let (commit, built) = server.commit(1, &flat(8, "twice"));
    let (other, other_built) = server.commit(2, &flat(2, "other"));
    let hooked = Hooked::new(&server.upstream);
    let node = Node::new("hr-fetch-queued-twice-node", hooked.clone(), FetchConfig::default());
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    let base = server.upstream.request_count();
    // Four miss batches are held at the server: the next want waits in
    // the queue.
    server.upstream.pause();
    let mut held = Vec::new();
    for number in 0..4 {
        held.push(node.ask(&lone(&built, commit, number), 10 + number as u64));
        assert!(server.upstream.wait_for_requests(base + number + 1, FAR));
    }
    let x = lone(&built, commit, 4);
    let y = lone(&built, commit, 5);
    let x_first = node.ask(&x, 20);
    // The tree stream of another commit carries the frame of X among
    // its aux frames and then loses its final message: the READ of X is
    // answered from memory and X is not stored.
    let frame_x = server.blobs.snapshot().frame(&x.id).unwrap().as_bytes().to_vec();
    hooked.on_trees(move |_, _, sink| {
        sink.aux_frames(&frame_x)?;
        Err(UpstreamError::Unavailable("the tree stream lost its final message".to_owned()))
    });
    node.fetcher.ensure_snapshot(&other, Some(&other_built.root), far()).unwrap_err();
    assert_eq!(content_of(&frame_of(answer(&x_first)), &x.id), b"twice 4\n");
    assert!(!node.blobs.contains(&x.id));
    // X is read again, and Y after it. The server is honest from here.
    let x_second = node.ask(&x, 21);
    let y_only = node.ask(&y, 22);
    server.upstream.resume();
    assert_eq!(content_of(&frame_of(answer(&x_second)), &x.id), b"twice 4\n");
    assert_eq!(content_of(&frame_of(answer(&y_only)), &y.id), b"twice 5\n");
    for answers in &held {
        frame_of(answer(answers));
    }
    wait_idle(&node);
    let batches = blob_batches(&server);
    assert_eq!(batches.last().unwrap(), &[x.id, y.id]);
    assert_eq!(batches.iter().flatten().filter(|id| **id == x.id).count(), 1);
    assert_eq!(node.counters.get(Counter::FetchVerifyFailures), 0);
}

/// Rule 7 for a READ whose commit switched while the store had room:
/// its segment stream waits for a free place, and the store is at its
/// cap when the stream starts. The stream is refused, the READ is not:
/// it goes into a miss batch and is served unstored.
#[test]
fn a_read_whose_stream_meets_a_full_store_is_served_by_a_miss_batch() {
    let server = SynthServer::new("hr-fetch-full-meanwhile");
    let made: Vec<(Oid, Built)> = (1..=3u16)
        .map(|number| server.commit(number, &flat(4, &format!("meanwhile {number}"))))
        .collect();
    let hooked = Hooked::new(&server.upstream);
    let config = FetchConfig { bulk_after_batches: 1, ..FetchConfig::default() };
    let node = Node::new("hr-fetch-full-meanwhile-node", hooked.clone(), config);
    for (commit, built) in &made {
        node.fetcher.ensure_snapshot(commit, Some(&built.root), far()).unwrap();
        // The one miss batch each commit makes before it switches.
        frame_of(node.read(&lone(built, *commit, 0), 1));
    }
    node.events.wait_for(op::FETCH_BLOBS, 3);
    // The streams of the first two commits are held at the server: the
    // two places for segment streams are taken.
    let release = Signal::new();
    let entered = Arc::new(AtomicUsize::new(0));
    hooked.on_segments({
        let (release, entered) = (release.clone(), entered.clone());
        move |inner, request, mode, cursor, sink| {
            entered.fetch_add(1, Ordering::SeqCst);
            release.wait();
            inner.get_segments(request, mode, cursor, sink)
        }
    });
    let wait_for_streams = |count: usize| {
        let deadline = far();
        while entered.load(Ordering::SeqCst) < count {
            assert!(Instant::now() < deadline, "stream {count} did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
    };
    let first = node.ask(&lone(&made[0].1, made[0].0, 1), 11);
    wait_for_streams(1);
    let second = node.ask(&lone(&made[1].1, made[1].0, 1), 12);
    wait_for_streams(2);
    // The third commit switches too; its stream waits for a place.
    let want = lone(&made[2].1, made[2].0, 1);
    let waiting = node.ask(&want, 13);
    let deadline = far();
    while node.counters.get(Counter::FetchBulkSwitches) < 3 {
        assert!(Instant::now() < deadline, "the third commit did not switch");
        std::thread::sleep(Duration::from_millis(1));
    }
    let batches_before = blob_batches(&server).len();
    // Meanwhile the store reaches its cap.
    node.fetcher.set_store_limit(Some(1));
    release.set();
    assert_eq!(content_of(&frame_of(answer(&waiting)), &want.id), b"meanwhile 3 1\n");
    assert!(answer(&first).is_ok());
    assert!(answer(&second).is_ok());
    wait_idle(&node);
    // The stream of the third commit made no call, and the READ went
    // out in a miss batch.
    assert_eq!(entered.load(Ordering::SeqCst), 2);
    assert_eq!(blob_batches(&server).len(), batches_before + 1);
    assert_eq!(blob_batches(&server).last().unwrap(), &[want.id]);
    assert!(!node.blobs.contains(&want.id));
    let refused: Vec<String> = node
        .events
        .of(op::FETCH_SEGMENTS)
        .into_iter()
        .filter_map(|event| event.error.map(|error| error.code))
        .collect();
    assert_eq!(refused, ["fetch.store_full"]);
    hooked.clear();
}

/// A frame the miss batch did not ask for is refused and not stored.
#[test]
fn a_frame_the_batch_did_not_ask_for_is_refused_and_not_stored() {
    let (_server, hooked, node, commit, built) = hooked_setup("unasked");
    let asked = built.want(commit, "c/only.txt");
    let other = built.id("top.txt");
    hooked.on_blobs(move |inner, _, sink| {
        inner.get_blobs(&[other], sink)?;
        Ok(BlobsDone { missing: Vec::new() })
    });
    let error = node.read(&BlobWant { parent_tree: None, ..asked }, 1).unwrap_err();
    assert!(
        matches!(&error, FetchError::Corrupt(reason) if reason.contains("did not ask")),
        "{error}"
    );
    node.events.wait_for(op::FETCH_BLOBS, 1);
    assert!(!node.blobs.contains(&other));
}

/// A blob the server neither sends nor names missing fails when the
/// batch ends: its reader does not wait for its deadline.
#[test]
fn a_blob_neither_sent_nor_named_missing_fails_when_the_batch_ends() {
    let (_server, hooked, node, commit, built) = hooked_setup("neither");
    hooked.on_blobs(|_, _, _| Ok(BlobsDone { missing: Vec::new() }));
    // The deadline is the one a broken fetcher would end the want at.
    let deadline = Instant::now() + Duration::from_secs(5);
    let asked = node.ask_until(&built.want(commit, "top.txt"), 1, deadline);
    let error = answer(&asked).unwrap_err();
    assert!(matches!(&error, FetchError::Corrupt(reason) if reason.contains("neither")), "{error}");
    assert_eq!(node.counters.get(Counter::FetchWaitTimeouts), 0);
}

/// Rule 3, the pending frame: a neighbour whose frame verified and
/// whose batch has not committed is not asked for again.
#[test]
fn a_neighbour_whose_frame_is_pending_is_not_asked_for_again() {
    let tree = dir(vec![(
        "d",
        dir(vec![("1", file("one\n")), ("2", file("two\n")), ("3", file("three\n"))]),
    )]);
    let config = FetchConfig { neighbour_max_blobs: 2, ..FetchConfig::default() };
    let (server, node, commit, built) = setup("pending-neighbour", &tree, config);
    let base = server.upstream.request_count();
    let first = BlobWant { parent_tree: None, ..built.want(commit, "d/1") };
    let third = BlobWant { parent_tree: None, ..built.want(commit, "d/3") };
    let (answers, receiver) = channel();
    let fetcher = node.fetcher.clone();
    let upstream = server.upstream.clone();
    node.fetcher.request_blob(
        &first,
        far(),
        1,
        Box::new(move |answer| {
            // On the worker: the frames of d/1 and d/2 verified and are
            // pending, their batch has not committed. A read of d/3
            // misses now, and its batch is formed while this completion
            // holds the worker.
            let (later, later_answers) = channel();
            fetcher.request_blob(
                &third,
                far(),
                2,
                Box::new(move |answer| {
                    let _ = later.send(answer);
                }),
            );
            let sent = upstream.wait_for_requests(base + 2, FAR);
            let _ = answers.send((answer.is_ok(), sent, later_answers));
        }),
    );
    let (first_ok, second_sent, later_answers) = receiver.recv_timeout(FAR).unwrap();
    assert!(first_ok && second_sent);
    assert!(answer(&later_answers).is_ok());
    let batches = blob_batches(&server);
    assert_eq!(batches[0], [first.id, built.id("d/2")]);
    assert_eq!(batches[1], [third.id]);
}

/// At most `MAX_BULK_STREAMS` segment streams of switched commits run
/// at once: a third commit that switches waits for a place.
#[test]
fn at_most_two_segment_streams_of_switched_commits_run_at_once() {
    assert_eq!(MAX_BULK_STREAMS, 2);
    let server = SynthServer::new("hr-fetch-bulk-streams");
    let config = FetchConfig { bulk_after_batches: 1, ..FetchConfig::default() };
    let commits: Vec<(Oid, Built)> = (1..=3u16)
        .map(|number| server.commit(number, &flat(4, &format!("bulk {number}"))))
        .collect();
    let node = Node::new("hr-fetch-bulk-streams-node", server.upstream(), config);
    for (key, (commit, built)) in commits.iter().enumerate() {
        node.fetcher.ensure_snapshot(commit, Some(&built.root), far()).unwrap();
        // One batch of each commit: each count is at its threshold.
        frame_of(node.read(&lone(built, *commit, 0), key as u64));
    }
    node.events.wait_for(op::FETCH_BLOBS, 3);
    let base = server.upstream.request_count();
    server.upstream.pause();
    let waiting: Vec<_> = commits
        .iter()
        .enumerate()
        .map(|(key, (commit, built))| node.ask(&lone(built, *commit, 1), 10 + key as u64))
        .collect();
    assert!(server.upstream.wait_for_requests(base + 2, FAR));
    let deadline = far();
    while node.counters.get(Counter::FetchBulkSwitches) < 3 {
        assert!(Instant::now() < deadline, "the third commit did not switch");
        std::thread::sleep(Duration::from_millis(1));
    }
    // Time for a third stream to start, if anything let it.
    std::thread::sleep(Duration::from_millis(300));
    let held = server.upstream.calls().split_off(base);
    assert_eq!(held.len(), 2);
    assert!(held.iter().all(|call| matches!(call, Call::GetSegments(..))), "{held:?}");
    server.upstream.resume();
    for answers in &waiting {
        assert!(answer(answers).is_ok());
    }
    wait_idle(&node);
    assert_eq!(segment_calls(&server), 3);
}

/// Frames of a miss batch whose store commit failed are not counted as
/// stored: the READ was served from memory, the blob is not in the
/// store, and the event names the store's failure.
#[cfg(unix)]
#[test]
fn frames_of_a_batch_whose_commit_failed_are_not_counted_as_stored() {
    use std::os::unix::fs::PermissionsExt;

    let (_server, hooked, node, commit, built) = hooked_setup("lost-batch");
    let blobs_dir = node.dir.path().join("store/blobs");
    let mode = std::fs::metadata(&blobs_dir).unwrap().permissions().mode();
    hooked.on_blobs({
        let blobs_dir = blobs_dir.clone();
        move |inner, ids, sink| {
            let done = inner.get_blobs(ids, sink)?;
            // The frames verified and are in the batch. From here on
            // the store refuses a new file: the commit fails.
            std::fs::set_permissions(&blobs_dir, std::fs::Permissions::from_mode(0o555)).unwrap();
            Ok(done)
        }
    });
    let want = built.want(commit, "top.txt");
    let frame = frame_of(node.read(&want, 1));
    node.events.wait_for(op::FETCH_BLOBS, 1);
    std::fs::set_permissions(&blobs_dir, std::fs::Permissions::from_mode(mode)).unwrap();
    assert_eq!(content_of(&frame, &want.id), b"top\n");
    let event = &node.events.of(op::FETCH_BLOBS)[0];
    let Some(named) = event.fields.get("store_error").and_then(|value| value.as_str()) else {
        // A user that may write anywhere (root): the commit went well.
        println!("SKIPPED: the commit did not fail in a read-only directory");
        return;
    };
    assert!(named.contains("store/blobs"), "{named}");
    assert!(!node.blobs.contains(&want.id));
    assert_eq!(node.counters.get(Counter::FetchBlobs), 0);
    assert!(!event.counters.contains_key("fetch.blob.count"));
    assert_eq!(node.counters.get(Counter::FetchFailures), 1);
}

/// A store that refuses writes keeps nothing a segment stream brings.
/// The stream that finds this out gives the commit's count back, so
/// that the reads after it are miss batches again, served from memory,
/// until the count has crossed the threshold anew: one stream for
/// every `bulk_after_batches` batches, not one for every read.
#[cfg(unix)]
#[test]
fn a_stream_the_store_cannot_keep_gives_the_reads_back_to_miss_batches() {
    let config = FetchConfig { bulk_after_batches: 2, ..FetchConfig::default() };
    let (server, node, commit, built) = setup("unkept-stream", &flat(12, "unkept"), config);
    let Some(refusing) = support::refuse_blob_writes(&node) else { return };
    for number in 0..8 {
        let want = lone(&built, commit, number);
        let frame = frame_of(node.read(&want, number as u64));
        assert_eq!(content_of(&frame, &want.id), format!("unkept {number}\n").as_bytes());
        wait_idle(&node);
    }
    drop(refusing);
    // Reads 0 and 1, 3 and 4, 6 and 7 are batches; reads 2 and 5 cross
    // the threshold and are streams.
    assert_eq!((blob_batches(&server).len(), segment_calls(&server)), (6, 2));
    assert_eq!(node.counters.get(Counter::FetchBulkSwitches), 2);
    assert_eq!(node.blobs.stats().frames, 0);
    let failed: Vec<String> = node
        .events
        .of(op::FETCH_SEGMENTS)
        .into_iter()
        .filter_map(|event| event.error.map(|error| error.code))
        .collect();
    assert_eq!(failed, ["fetch.store", "fetch.store"]);
}

/// A want that a stream the store could not keep gave back goes into a
/// miss batch whatever the commit's count says. With
/// `bulk_after_batches` at zero every miss switches its commit, and a
/// want the stream did not answer would otherwise be handed from
/// stream to stream until its deadline.
#[cfg(unix)]
#[test]
fn a_want_given_back_by_a_stream_the_store_could_not_keep_ends_in_a_miss_batch() {
    let config = FetchConfig { bulk_after_batches: 0, ..FetchConfig::default() };
    let (server, node, commit, built) = setup("given-back", &flat(4, "given back"), config);
    let Some(refusing) = support::refuse_blob_writes(&node) else { return };
    let want = lone(&built, commit, 0);
    server.upstream.inject(Fault::MissingBlob(want.id));
    let asked = node.ask_until(&want, 1, Instant::now() + Duration::from_secs(5));
    let error = answer(&asked).unwrap_err();
    wait_idle(&node);
    drop(refusing);
    assert!(matches!(error, FetchError::NotOnServer { .. }), "{error}");
    assert_eq!((blob_batches(&server).len(), segment_calls(&server)), (1, 1));
}

/// A want that waits in the queue while a segment stream stores its
/// blob is answered from the store when the planner takes it, not
/// fetched again. The stream had no waiter for the frame, so it handed
/// it to nobody; and when it ended well the commit's count started
/// afresh, so the want would be a miss batch past the bulk threshold.
#[test]
fn a_want_whose_blob_a_stream_stored_while_it_was_queued_is_not_fetched_again() {
    let server = SynthServer::new("hr-fetch-queued-stored");
    let (commit, built) = server.commit(1, &flat(6, "stored meanwhile"));
    let others: Vec<(Oid, Built)> = (2..=4u16)
        .map(|number| server.commit(number, &flat(2, &format!("held {number}"))))
        .collect();
    let hooked = Hooked::new(&server.upstream);
    let config = FetchConfig { bulk_after_batches: 1, ..FetchConfig::default() };
    let node = Arc::new(Node::new("hr-fetch-queued-stored-node", hooked.clone(), config));
    node.fetcher.ensure_snapshot(&commit, Some(&built.root), far()).unwrap();
    for (other, other_built) in &others {
        node.fetcher.ensure_snapshot(other, Some(&other_built.root), far()).unwrap();
    }
    // The one miss batch the commit makes before it switches.
    frame_of(node.read(&lone(&built, commit, 0), 1));
    node.events.wait_for(op::FETCH_BLOBS, 1);
    // Three miss batches of other commits are held at the server.
    let release = Signal::new();
    let held_batches = Arc::new(AtomicUsize::new(0));
    hooked.on_blobs({
        let (release, held_batches) = (release.clone(), held_batches.clone());
        move |inner, ids, sink| {
            held_batches.fetch_add(1, Ordering::SeqCst);
            release.wait();
            inner.get_blobs(ids, sink)
        }
    });
    // One at a time: wants that are queued together share a batch.
    let mut held = Vec::new();
    for (key, (other, other_built)) in others.iter().enumerate() {
        held.push(node.ask(&lone(other_built, *other, 0), 10 + key as u64));
        let deadline = far();
        while held_batches.load(Ordering::SeqCst) <= key {
            assert!(Instant::now() < deadline, "batch {key} did not start");
            std::thread::sleep(Duration::from_millis(1));
        }
    }
    // The commit's stream is the fourth transfer. When its frames have
    // passed and are not committed yet, a READ of one of them arrives:
    // the planner has no transfer free to look at it.
    let late_want = lone(&built, commit, 3);
    let (late_answers, late) = channel();
    hooked.on_segments({
        let node = Arc::downgrade(&node);
        move |inner, request, mode, cursor, sink| {
            let done = inner.get_segments(request, mode, cursor, sink)?;
            let node = node.upgrade().expect("the node lives as long as its stream");
            let _ = late_answers.send(node.ask(&late_want, 99));
            Ok(done)
        }
    });
    frame_of(node.read(&lone(&built, commit, 1), 2));
    node.events.wait_for(op::FETCH_SEGMENTS, 1);
    // The stream ended well and stored the blob. The READ is answered
    // from the store, while the three batches are still held.
    let late = late.recv_timeout(FAR).unwrap();
    let answered = late.recv_timeout(Duration::from_secs(5));
    release.set();
    assert!(matches!(answered, Ok(Ok(BlobOutcome::Stored))), "{answered:?}");
    for answers in &held {
        frame_of(answer(answers));
    }
    wait_idle(&node);
    let batches = blob_batches(&server);
    assert_eq!(batches.len(), 4);
    assert!(batches.iter().flatten().all(|id| *id != late_want.id));
    assert_eq!(segment_calls(&server), 1);
    hooked.clear();
}
