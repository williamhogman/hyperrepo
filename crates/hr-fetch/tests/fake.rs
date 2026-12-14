//! The fake server itself: what the tests of this crate and of the
//! agent rely on when they script it. A fake that is wrong makes every
//! test over it worthless (R-TEST-CHECK-THE-CHECKER).

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use std::time::Duration;

use hr_common::error::{Classify, ErrorKind};
use hr_fetch::fake::{Call, Fault};
use hr_fetch::upstream::{Flow, IngestState, RefEvent, RefQuery};
use hr_fetch::{Upstream, UpstreamError};
use support::{SynthServer, commit_id, dir, file};

fn server(name: &str) -> SynthServer {
    let server = SynthServer::new(&format!("hr-fetch-fake-{name}"));
    server.upstream.set_heartbeat(Duration::from_millis(1));
    server
}

fn named(event: &RefEvent) -> (u64, Option<&str>) {
    (event.cursor, event.name.as_deref())
}

#[test]
fn a_watch_replays_the_log_and_then_follows_it_between_heartbeats() {
    let server = server("watch");
    let fake = &server.upstream;
    let (first, second, third) = (commit_id(1), commit_id(2), commit_id(3));
    let root = commit_id(100);
    fake.set_ref("refs/heads/main", first, root);
    fake.set_ref("refs/heads/topic", second, root);
    fake.set_ref("refs/tags/v1", second, root);

    let mut seen = Vec::new();
    fake.watch_refs(&["refs/heads/main".to_owned(), "refs/tags/*".to_owned()], 0, &mut |event| {
        seen.push(event.clone());
        match seen.len() {
            // After the backlog comes a heartbeat. The ref moves while
            // the watch is open.
            3 => {
                assert_eq!(named(&event), (3, None));
                fake.set_ref("refs/heads/main", third, root);
                Flow::Continue
            }
            4 => Flow::Stop,
            _ => Flow::Continue,
        }
    })
    .unwrap();
    assert_eq!(
        seen.iter().map(named).collect::<Vec<_>>(),
        [
            (1, Some("refs/heads/main")),
            (3, Some("refs/tags/v1")),
            (3, None),
            (4, Some("refs/heads/main"))
        ]
    );
    assert_eq!(
        (seen[0].old_commit, seen[0].new_commit, seen[0].root_tree),
        (None, Some(first), Some(root))
    );
    assert_eq!((seen[3].old_commit, seen[3].new_commit), (Some(first), Some(third)));
    assert!(seen.iter().all(|event| !event.reset));

    // A watch resumes after the cursor it stored; no pattern matches
    // nothing but heartbeats.
    let mut resumed = Vec::new();
    fake.watch_refs(&["refs/*".to_owned()], 3, &mut |event| {
        let heartbeat = event.name.is_none();
        resumed.push(event);
        if heartbeat { Flow::Stop } else { Flow::Continue }
    })
    .unwrap();
    assert_eq!(
        resumed.iter().map(named).collect::<Vec<_>>(),
        [(4, Some("refs/heads/main")), (4, None)]
    );
    let mut silent = Vec::new();
    fake.watch_refs(&[], 0, &mut |event| {
        silent.push(event);
        Flow::Stop
    })
    .unwrap();
    assert_eq!(named(&silent[0]), (4, None));
    assert_eq!(fake.calls(), [Call::WatchRefs(0), Call::WatchRefs(3), Call::WatchRefs(0)]);
}

#[test]
fn a_watch_from_before_the_log_is_told_to_reset_once() {
    let server = server("reset");
    let fake = &server.upstream;
    let root = commit_id(100);
    for number in 1..=4 {
        fake.set_ref("refs/heads/main", commit_id(number), root);
    }
    fake.forget_events_through(2);
    let watch = |cursor: u64, count: usize| {
        let mut seen = Vec::new();
        fake.watch_refs(&["refs/heads/*".to_owned()], cursor, &mut |event| {
            seen.push((event.cursor, event.reset));
            if seen.len() == count { Flow::Stop } else { Flow::Continue }
        })
        .unwrap();
        seen
    };
    // Events 1 and 2 are gone: a node that stopped at 1 missed one.
    assert_eq!(watch(1, 3), [(3, true), (4, false), (4, false)]);
    // A node that stopped at 2 missed nothing.
    assert_eq!(watch(2, 2), [(3, false), (4, false)]);
    // With nothing left to replay the first heartbeat says it.
    fake.forget_events_through(4);
    assert_eq!(watch(0, 2), [(4, true), (4, false)]);
}

#[test]
fn a_watch_ends_when_the_server_goes_down_and_a_paused_server_holds_its_calls() {
    let server = server("down");
    let fake = &server.upstream;
    let error = fake
        .watch_refs(&[], 0, &mut |_| {
            fake.inject(Fault::Down);
            Flow::Continue
        })
        .unwrap_err();
    assert!(matches!(error, UpstreamError::Unavailable(_)));
    assert_eq!(error.kind(), ErrorKind::Unavailable);
    assert!(fake.resolve(&RefQuery::default()).is_err());
    fake.clear_faults();

    // A paused call is in the log and does not return.
    assert!(!fake.wait_for_requests(3, Duration::from_millis(1)));
    fake.pause();
    std::thread::scope(|scope| {
        let held = scope.spawn(|| fake.resolve(&RefQuery::default()));
        assert!(fake.wait_for_requests(3, support::FAR));
        assert!(!held.is_finished());
        fake.resume();
        held.join().unwrap().unwrap();
    });
}

#[test]
fn a_resolve_answers_refs_then_commits_and_ingests_only_when_asked() {
    let server = server("resolve");
    let fake = &server.upstream;
    let (commit, built) = server.commit(1, &dir(vec![("f", file("content\n"))]));
    fake.set_ref("refs/heads/main", commit, built.root);
    let waiting = commit_id(2);
    fake.set_commit(waiting, built.root);
    fake.set_commit_state(waiting, IngestState::Pending, "");
    let refused = commit_id(3);
    fake.set_commit_state(refused, IngestState::Refused, "filter=crypt");

    let mut query = RefQuery {
        refs: vec!["refs/heads/none".into(), "refs/heads/main".into()],
        commits: vec![waiting, refused, commit_id(4)],
        ingest: false,
    };
    let resolution = fake.resolve(&query).unwrap();
    assert_eq!(resolution.server.protocol_version, hr_proto::PROTOCOL_VERSION);
    assert_eq!(resolution.server.store_format_version, hr_store::FORMAT_VERSION);
    let states: Vec<IngestState> = resolution.items.iter().map(|item| item.state).collect();
    assert_eq!(
        states,
        [
            IngestState::Unknown,
            IngestState::Ingested,
            IngestState::Pending,
            IngestState::Refused,
            IngestState::Unknown
        ]
    );
    let items = &resolution.items;
    assert_eq!((items[0].name.as_deref(), items[0].commit), (Some("refs/heads/none"), None));
    assert_eq!((items[1].commit, items[1].root_tree), (Some(commit), Some(built.root)));
    // A root tree is stated only for what can be mounted.
    assert_eq!((items[2].name.as_deref(), items[2].root_tree), (None, None));
    assert_eq!(items[3].refusal, "filter=crypt");

    // Asked to ingest, the server ingests what it can and answers then.
    query.ingest = true;
    let resolution = fake.resolve(&query).unwrap();
    assert_eq!(resolution.items[2].state, IngestState::Ingested);
    assert_eq!(resolution.items[2].root_tree, Some(built.root));
    assert_eq!(resolution.items[3].state, IngestState::Refused);

    // A lease is granted for what the server has ingested, in request
    // order.
    let grants = fake.lease(&[commit_id(4), commit, refused], Duration::from_secs(600)).unwrap();
    let kept: Vec<bool> = grants.iter().map(|grant| grant.kept_until_unix_secs.is_some()).collect();
    assert_eq!(kept, [false, true, false]);
    assert_eq!(grants[1].commit, commit);
    assert_eq!(fake.request_count(), 3);
}
