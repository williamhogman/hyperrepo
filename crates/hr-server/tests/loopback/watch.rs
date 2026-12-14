//! The ref log over the wire: replay, live events, heartbeats, reset,
//! and what a restart keeps.

use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

use hr_api::event::MemorySink;
use hr_common::error::{Classify, ErrorKind};
use hr_common::{Counter, Counters};
use hr_ingest::{IngestStore, LfsPolicy};
use hr_server::ingest::{IngestDeps, IngestWorker};
use hr_server::mirror::Mirror;
use hr_server::refs::{LoggedEvent, REPLAY_PAGE, RefHub, Replay};
use hr_server::server::Server;
use hr_server::upkeep::{Upkeep, UpkeepDeps};
use tonic::Code;

use crate::support::{Rig, oid_of};

#[test]
fn a_watch_replays_then_follows_and_filters_by_pattern() {
    let rig = Rig::new(41, 16, 3);
    let running = rig.start(&["refs/heads/*"]);
    let up = &rig.upstream;
    let branches = ["feature/clean", "feature/conflict", "feature/ff", "main", "release/old"]
        .map(|name| (format!("refs/heads/{name}"), up.rev(name)));
    assert_eq!(running.poll(), 5, "every watched branch is ingested and announced");
    assert_eq!(running.poll(), 0, "and announced once");

    // A new node replays the log from the start.
    let mut all = running.watch(&[], 0);
    for (index, (name, commit)) in branches.iter().enumerate() {
        let event = running.next_event(&mut all);
        assert_eq!(event.cursor, index as u64 + 1);
        assert_eq!(&event.r#ref, name);
        assert!(event.old_commit.is_empty(), "the ref is new to the log");
        assert_eq!(oid_of(&event.new_commit), *commit);
        assert_eq!(oid_of(&event.root_tree), up.tree_of(commit));
        assert!(event.ingested_unix_ms > 1_600_000_000_000);
        assert!(!event.reset);
        // An event names a commit that can be mounted now.
        let trees = running.trees(&up.tree_of(commit), &[], Some(commit));
        assert_eq!(oid_of(&event.root_tree), trees.trees()[0]);
    }
    // A watcher with a pattern sees only what matches.
    let mut only_main = running.watch(&["refs/heads/main"], 0);
    assert_eq!(running.next_event(&mut only_main).cursor, 4);
    let mut features = running.watch(&["refs/heads/feature/*", "refs/tags/*"], 1);
    assert_eq!(running.next_event(&mut features).cursor, 2);
    assert_eq!(running.next_event(&mut features).cursor, 3);

    // Live: a branch moves, another is deleted.
    let old_main = branches[3].1;
    let new_main = up.commit_file("docs/live.md", b"live\n", "a live commit");
    up.git(&["branch", "-D", "release/old"]);
    assert_eq!(running.poll(), 2);
    for stream in [&mut all, &mut only_main] {
        let event = running.next_event(stream);
        assert_eq!((event.cursor, event.r#ref.as_str()), (6, "refs/heads/main"));
        assert_eq!(oid_of(&event.old_commit), old_main);
        assert_eq!(oid_of(&event.new_commit), new_main);
        assert_eq!(oid_of(&event.root_tree), up.tree_of(&new_main));
    }
    let deleted = running.next_event(&mut all);
    assert_eq!((deleted.cursor, deleted.r#ref.as_str()), (7, "refs/heads/release/old"));
    assert_eq!(oid_of(&deleted.old_commit), branches[4].1);
    assert!(deleted.new_commit.is_empty() && deleted.root_tree.is_empty());

    // Idle: a heartbeat carries the newest cursor and no ref, also on a
    // stream whose pattern matched none of the last events.
    for stream in [&mut all, &mut only_main, &mut features] {
        let heartbeat = loop {
            let message = running.next_message(stream);
            if message.cursor == 7 {
                break message;
            }
        };
        assert!(heartbeat.r#ref.is_empty() && !heartbeat.reset);
        assert!(heartbeat.new_commit.is_empty() && heartbeat.old_commit.is_empty());
    }

    // A node that stored a cursor resumes after it.
    let mut resumed = running.watch(&[], 5);
    assert_eq!(running.next_event(&mut resumed).cursor, 6);
    assert_eq!(running.next_event(&mut resumed).cursor, 7);
    assert_eq!(running.server().counters().get(Counter::ServerRefEvents), 7);
}

#[test]
fn a_cursor_that_is_not_a_position_in_the_log_gets_a_reset() {
    let rig = Rig::new(42, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    // The node's cursor is from a log this server does not have.
    let mut watch = running.watch(&[], 40);
    let reset = running.next_event(&mut watch);
    assert!(reset.reset);
    assert_eq!(reset.cursor, 1, "the node continues from the newest cursor");
    assert!(reset.r#ref.is_empty());
    // And then follows the log as any other watcher.
    let moved = rig.upstream.commit_file("docs/next.md", b"next\n", "next");
    running.poll();
    let event = running.next_event(&mut watch);
    assert_eq!((event.cursor, oid_of(&event.new_commit)), (2, moved));
    assert!(!event.reset);
}

#[test]
fn the_log_survives_a_restart_and_a_crash_between_fetch_and_publish() {
    let rig = Rig::new(43, 12, 2);
    let up = &rig.upstream;
    let first = up.rev("main");
    let (second, third) = {
        let running = rig.start(&["refs/heads/main"]);
        assert_eq!(running.poll(), 1);
        let second = up.commit_file("docs/second.md", b"second\n", "second");
        assert_eq!(running.poll(), 1);
        // The mirror takes a third commit and the server dies before it
        // ingests and announces it.
        let third = up.commit_file("docs/third.md", b"third\n", "third");
        running.server().upkeep().fetch().unwrap();
        assert_eq!(running.server().refs().head(), 2);
        running.stop();
        (second, third)
    };

    let running = rig.start(&["refs/heads/main"]);
    assert_eq!(running.server().refs().head(), 2, "the log was read back");
    // Before any fetch, the next pass finds the ref the log lacks.
    assert_eq!(running.server().upkeep().sync().unwrap(), 1);
    let mut watch = running.watch(&[], 0);
    let commits: Vec<_> = (0..3).map(|_| running.next_event(&mut watch)).collect();
    assert_eq!(commits.iter().map(|event| event.cursor).collect::<Vec<_>>(), [1, 2, 3]);
    assert_eq!(oid_of(&commits[0].new_commit), first);
    assert_eq!(oid_of(&commits[1].old_commit), first);
    assert_eq!(oid_of(&commits[1].new_commit), second);
    assert_eq!(oid_of(&commits[2].old_commit), second);
    assert_eq!(oid_of(&commits[2].new_commit), third);
    // Only the third commit was ingested by this process.
    assert_eq!(running.server().counters().get(Counter::ServerIngestCommits), 1);
    assert_eq!(running.poll(), 0);
}

#[test]
fn a_stopping_server_ends_its_watches_without_an_error() {
    let rig = Rig::new(44, 12, 2);
    let mut running = rig.start(&["refs/heads/main"]);
    running.poll();
    let mut idle = running.watch(&[], 0);
    assert_eq!(running.next_event(&mut idle).cursor, 1);
    let mut filtered = running.watch(&["refs/heads/none"], 1);
    // Two open streams with no end of their own do not keep the server.
    running.stop_serving();
    for stream in [&mut idle, &mut filtered] {
        let end = running.runtime().block_on(async {
            loop {
                match stream.message().await {
                    // Heartbeats that were on their way.
                    Ok(Some(message)) => assert!(message.r#ref.is_empty()),
                    other => break other,
                }
            }
        });
        assert!(matches!(end, Ok(None)), "the watch ended with {end:?}");
    }
}

/// A ref pattern is a full ref name or has one `*`, as a refspec has.
/// Anything else is refused before it is matched against anything: no
/// pattern can cost more than its length, however it is written.
#[test]
fn a_pattern_that_is_not_a_name_or_one_star_is_refused() {
    let rig = Rig::new(45, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let mut honest = running.watch(&["refs/heads/*"], 0);
    assert_eq!(running.next_event(&mut honest).cursor, 1);

    let refused = |patterns: Vec<String>| -> (Code, Duration) {
        let started = Instant::now();
        let status = running.try_watch(patterns, 0).map(|_| ()).unwrap_err();
        (status.code(), started.elapsed())
    };
    for pattern in [
        // 50,000 stars: one stack frame each in a matcher that recurses.
        "*".repeat(50_000),
        // 40 stars and a byte no ref name ends in: every split is tried
        // by a matcher that backtracks.
        format!("{}!", "*".repeat(40)),
        "refs/heads/*/*".to_owned(),
        "refs/tags/v?.1".to_owned(),
        String::new(),
        format!("refs/heads/{}", "n".repeat(5000)),
    ] {
        let shown: String = pattern.chars().take(24).collect();
        let (code, took) = refused(vec!["refs/heads/main".into(), pattern]);
        assert_eq!(code, Code::InvalidArgument, "{shown}");
        assert!(took < Duration::from_secs(10), "{shown} took {took:?}");
    }
    // More patterns than one call carries.
    let many: Vec<String> = (0..300).map(|n| format!("refs/heads/b{n}")).collect();
    assert_eq!(refused(many).0, Code::InvalidArgument);

    // The server lives, publishes and tells the watcher that was there.
    let moved = rig.upstream.commit_file("docs/after.md", b"after\n", "after");
    assert_eq!(running.poll(), 1);
    let event = running.next_event(&mut honest);
    assert_eq!((event.cursor, oid_of(&event.new_commit)), (2, moved));
    // One star anywhere is a pattern, and a name is one.
    let mut middle = running.watch(&["refs/*/main", "refs/tags/v1"], 1);
    assert_eq!(running.next_event(&mut middle).cursor, 2);
    drop(running);

    // A server whose own watched refs are not patterns does not start.
    let error = Server::open(rig.options(&["refs/heads/**"]), rig.events.clone()).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Invalid);
    assert!(error.to_string().contains("service.watched_refs"), "{error}");
}

/// Git takes ref names that are not UTF-8; the protocol's `ref` field
/// is a string and cannot carry them. Such a ref is left out and said
/// so; it is never announced under a name git does not have, and two
/// of them never become one.
// Linux only: the file systems of macOS refuse such a file name, so
// stock git cannot create the ref there.
#[cfg(target_os = "linux")]
#[test]
fn a_ref_whose_name_is_not_utf8_is_left_out_and_never_renamed() {
    use std::os::unix::ffi::OsStrExt;

    let rig = Rig::new(46, 12, 3);
    let up = &rig.upstream;
    let chain = up.first_parents("main");
    let (first, second) = (chain[chain.len() - 1], chain[chain.len() - 2]);
    // Two branches whose names differ in one byte that is not UTF-8
    // (Latin-1 "café" and "cafè"), and one that is plain.
    let heads = up.dir.join(".git/refs/heads");
    for (name, commit) in [(&b"caf\xe9"[..], first), (&b"caf\xe8"[..], second)] {
        let file = heads.join(std::ffi::OsStr::from_bytes(name));
        std::fs::write(file, format!("{commit}\n")).unwrap();
    }
    up.git(&["branch", "cafe", "main"]);
    let listed = up.git_bytes(&["for-each-ref", "--format=%(refname)", "refs/heads/caf*"]);
    assert_eq!(listed.split(|byte| *byte == b'\n').filter(|line| !line.is_empty()).count(), 3);

    let running = rig.start(&["refs/heads/caf*"]);
    assert_eq!(running.poll(), 1, "the one ref the protocol can name");
    let mirror = std::process::Command::new("git")
        .arg("--git-dir")
        .arg(rig.state_dir().join("mirror.git"))
        .args(["for-each-ref", "--format=%(refname)", "refs/heads/caf*"])
        .output()
        .unwrap();
    assert_eq!(mirror.stdout, listed, "the mirror holds the three refs git has");
    let tips = running.server().refs().tips();
    assert_eq!(tips.keys().map(String::as_str).collect::<Vec<_>>(), ["refs/heads/cafe"]);
    assert_eq!(running.resolve(&["refs/heads/caf\u{fffd}"], &[], false).items[0].commit.len(), 0);
    // Said where an operator looks: the fetch's event counts them.
    let fetch = rig.events_of(hr_api::event::op::MIRROR_UPKEEP).pop().unwrap();
    assert_eq!(fetch.fields["refs_not_utf8"], 2);
    // Their commits are still served by id.
    let by_id = running.resolve(&[], &[second], true);
    assert_eq!(by_id.items[0].state, hr_proto::v1::IngestState::Ingested as i32);
}

/// The parts of a server that follow refs, over one state directory,
/// with a replay window of `keep` events.
struct Parts {
    upkeep: Upkeep,
    refs: Arc<RefHub>,
}

fn open_parts(rig: &Rig, state: &Path, keep: u64) -> Parts {
    std::fs::create_dir_all(state).unwrap();
    let mirror = Mirror::new(&state.join("mirror.git"), &rig.upstream.dir.to_string_lossy());
    let store = Arc::new(IngestStore::open(&state.join("store"), LfsPolicy::Pointer).unwrap());
    let counters = Arc::new(Counters::new());
    let events: Arc<MemorySink> = Arc::new(MemorySink::default());
    let ingest = Arc::new(
        IngestWorker::open(IngestDeps {
            store,
            mirror: mirror.clone(),
            commits: state.join("commits"),
            counters: Arc::clone(&counters),
            events: events.clone(),
            check: hr_server::ingest::CheckLimits::default(),
        })
        .unwrap(),
    );
    let refs = Arc::new(RefHub::open_keeping(&state.join("refs.log"), keep).unwrap());
    let upkeep = Upkeep::new(UpkeepDeps {
        mirror,
        ingest,
        refs: Arc::clone(&refs),
        // Two branches, so that every event of the log is one of
        // theirs: the fixture has other branches.
        watched: vec!["refs/heads/main".into(), "refs/heads/old".into()],
        counters,
        events,
    })
    .unwrap();
    Parts { upkeep, refs }
}

/// A branch is published, the log moves on until the branch's event is
/// cut from the file, and then the branch is deleted upstream. Returns
/// what a watcher that had read everything before the deletion is sent
/// afterwards, and the events the pass before the deletion published.
/// With `restart`, the parts are closed and opened again in between.
fn deletion_after_the_event_left_the_file(seed: u64, restart: bool) -> (Vec<LoggedEvent>, usize) {
    let rig = Rig::new(seed, 8, 2);
    let up = &rig.upstream;
    let state = rig.scratch().join("state-parts");
    let mut parts = open_parts(&rig, &state, 2);
    up.git(&["branch", "old", "main"]);
    assert_eq!(parts.upkeep.poll_once().unwrap(), 2);
    // Six more events: the file is rewritten with the last two, twice.
    for step in 0..6 {
        up.commit_file(&format!("step-{step}.txt"), b"step\n", "a step");
        assert_eq!(parts.upkeep.poll_once().unwrap(), 1);
    }
    let cursor = parts.refs.head();
    assert_eq!(cursor, 8);
    assert!(matches!(parts.refs.replay(1, &[]), Replay::Reset { .. }), "event 2 left the log");
    let tips = parts.refs.tips();
    if restart {
        drop(parts);
        parts = open_parts(&rig, &state, 2);
        assert_eq!(parts.refs.head(), cursor);
        assert_eq!(parts.refs.tips(), tips, "a restart keeps where every ref was published");
    }
    // Nothing moved: nothing is published again.
    let idle = parts.upkeep.poll_once().unwrap();
    up.git(&["branch", "-D", "old"]);
    assert_eq!(parts.upkeep.poll_once().unwrap(), 1, "the deletion");
    match parts.refs.replay(cursor, &[]) {
        Replay::Events { events, head } => {
            assert_eq!(head, cursor + 1);
            (events, idle)
        }
        Replay::Reset { .. } => panic!("cursor {cursor} is inside the replay window"),
    }
}

#[test]
fn a_ref_keeps_its_place_in_the_log_after_its_last_event_left_the_file() {
    for (seed, restart) in [(47, false), (48, true)] {
        let (events, idle) = deletion_after_the_event_left_the_file(seed, restart);
        assert_eq!(idle, 0, "restart {restart}: a ref that did not move was announced again");
        assert_eq!(events.len(), 1, "restart {restart}");
        let deleted = &events[0];
        assert_eq!(deleted.name, "refs/heads/old", "restart {restart}");
        assert!(deleted.old.is_some() && deleted.new.is_none(), "restart {restart}: {deleted:?}");
    }
}

/// A watcher far behind is sent the log page by page: every event, in
/// order, and with a pattern every event that matches. What the server
/// holds for it at one time is one page of the log.
#[test]
fn a_watcher_far_behind_gets_every_event_page_by_page() {
    let rig = Rig::new(48, 8, 2);
    let running = rig.start(&["refs/heads/main"]);
    assert_eq!(running.poll(), 1);
    // More than two pages, published straight into the log.
    let total = 2 * REPLAY_PAGE as u64 + 100;
    let hub = running.server().refs();
    let commit =
        |cursor: u64| hr_core::Oid::from_bytes([u8::try_from(cursor % 250).unwrap() + 1; 20]);
    for cursor in 2..=total {
        let event = LoggedEvent {
            cursor: 0,
            name: format!("refs/heads/n{}", cursor % 7),
            old: None,
            new: Some(commit(cursor)),
            root_tree: Some(commit(cursor + 1)),
            ingested_unix_ms: cursor,
        };
        assert_eq!(hub.publish(&event).unwrap(), cursor);
    }
    match hub.replay(0, &[]) {
        Replay::Events { events, head } => {
            assert_eq!((events.len(), head), (REPLAY_PAGE, REPLAY_PAGE as u64));
        }
        Replay::Reset { .. } => panic!("cursor 0 is inside the log"),
    }

    // A replay goes from page to page without a wait: no heartbeat
    // stands between two of its events.
    let mut watch = running.watch(&[], 0);
    for cursor in 1..=total {
        let event = running.next_message(&mut watch);
        assert!(!event.r#ref.is_empty(), "a heartbeat before event {cursor} of the replay");
        assert_eq!(event.cursor, cursor);
        if cursor > 1 {
            assert_eq!(oid_of(&event.new_commit), commit(cursor));
        }
    }
    // With a pattern: pages in which little matches are passed without
    // a wait as well, and the watcher ends at the head.
    let mut watch = running.watch(&["refs/heads/n3"], 5);
    let matching: Vec<u64> = (6..=total).filter(|cursor| cursor % 7 == 3).collect();
    assert!(matching.len() > 300);
    for cursor in matching {
        let event = running.next_message(&mut watch);
        assert!(!event.r#ref.is_empty(), "a heartbeat before event {cursor} of the replay");
        assert_eq!(event.cursor, cursor);
    }
    // Then heartbeats, at the newest cursor.
    let heartbeat = running.next_message(&mut watch);
    assert!(heartbeat.r#ref.is_empty());
    assert_eq!(heartbeat.cursor, total);
}
