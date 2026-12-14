//! The two stages and the watch, over fakes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use hr_api::control::{CreateRequest, Reply, Request};
use hr_api::event::{Outcome, op};
use hr_api::snapfs::{SnapfsReply, SnapfsRequest};
use hr_common::clock::Clock;
use hr_common::error::{Classify, ErrorKind};
use hr_common::{Counter, ErrorInfo};
use hr_fetch::fake::{Call, Fault};
use hr_worktree::git::{GitOutput, NO_HOOK};
use hr_worktree::template::TemplateKey;

use super::*;
use crate::agent::Peer;
use crate::agent::testing::{Fakes, StopAtEnd, commit, recovered};

const MAIN: &str = "refs/heads/main";
const ALICE: Peer = Peer { uid: 1000, gid: 1000, pid: 11 };

/// Wait until `done` holds, at most ten seconds.
fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

/// The reply of an `EnsureSnapshot` and of the `Unpin` after it.
fn snapshot_then_unpin(fakes: &Fakes, root_tree: Oid, pin: u64) {
    fakes.snapfs.then(SnapfsReply::Snapshot { root_tree, net_requests: 1, trees_fetched: 3, pin });
    fakes.snapfs.then(SnapfsReply::Done);
}

fn event_at(cursor: u64, old: Option<Oid>, new: Oid, root_tree: Oid) -> RefEvent {
    RefEvent {
        cursor,
        name: Some(MAIN.to_owned()),
        old_commit: old,
        new_commit: Some(new),
        root_tree: Some(root_tree),
        ingested_unix_ms: 0,
        reset: false,
    }
}

/// The `ref.event` events of one stage.
fn stage_events(fakes: &Fakes, stage: &str) -> Vec<hr_api::Event> {
    fakes
        .events
        .events()
        .into_iter()
        .filter(|event| event.op == op::REF_EVENT && event.fields["stage"] == stage)
        .collect()
}

fn step_names(event: &hr_api::Event) -> Vec<&str> {
    event.steps.iter().map(|step| step.name.as_str()).collect()
}

/// Make the mirror lack every commit until a fetch has run.
fn mirror_lacks_until_fetched(fakes: &Fakes) -> Arc<AtomicBool> {
    let fetched = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&fetched);
    fakes.git.rule(move |args| {
        if args.contains(&"fetch") {
            seen.store(true, Ordering::SeqCst);
        }
        (args.contains(&"cat-file") && !seen.load(Ordering::SeqCst)).then(|| GitOutput {
            code: Some(1),
            stdout: Vec::new(),
            stderr: Vec::new(),
        })
    });
    fetched
}

fn create_at(base: &str) -> Request {
    Request::Create(CreateRequest { base: base.to_owned(), branch: None, name: None, link: None })
}

#[test]
fn stage_a_makes_a_commit_creatable_in_order_and_releases_its_pin() {
    let (agent, fakes, _) = recovered("refs-stage-a", |_| {});
    // snapfs fetches the trees of the new commit through its own handle;
    // the agent's handle has not seen them.
    let root_tree = fakes.commit_trees(9);
    assert!(!fakes.trees.snapshot().contains(&root_tree));
    let new = commit(0xc1);
    fakes.upstream.set_mirror_url("https://server.invalid/mirror.git");
    let fetched = mirror_lacks_until_fetched(&fakes);
    snapshot_then_unpin(&fakes, root_tree, 9);
    // While git writes the remote-tracking ref, the pin is still held.
    let snapfs = fakes.snapfs.clone();
    let pinned_at_update_ref = Arc::new(AtomicBool::new(false));
    let seen = Arc::clone(&pinned_at_update_ref);
    fakes.git.on_call(move |args| {
        if args.contains(&"update-ref") {
            let unpinned =
                snapfs.requests().iter().any(|r| matches!(r, SnapfsRequest::Unpin { .. }));
            seen.store(!unpinned, Ordering::SeqCst);
        }
    });

    let mut event = event_at(1, None, new, root_tree);
    event.ingested_unix_ms = fakes.clock.realtime_ns() / 1_000_000 - 1_500;
    let warm = make_creatable(&agent, &event).unwrap();
    assert_eq!(warm, Some(Warm { name: MAIN.to_owned(), commit: new, root_tree }));

    // Step 1: one fetch from the URL the server reported, with the three
    // refspecs and without a prune.
    assert!(fetched.load(Ordering::SeqCst));
    let fetches = fakes.git.calls_of("fetch");
    assert_eq!(fetches.len(), 1, "{fetches:?}");
    let fetch = &fetches[0];
    assert!(fetch.windows(2).any(|pair| pair == ["-c", "fetch.unpackLimit=1"]), "{fetch:?}");
    assert!(fetch.contains(&"https://server.invalid/mirror.git".to_owned()));
    for refspec in crate::mirror::FETCH_REFSPECS {
        assert!(fetch.contains(&refspec.to_owned()), "{fetch:?}");
    }
    assert!(!fetch.iter().any(|arg| arg.contains("prune")));
    // Step 2: the snapshot in the repository owner's view, with the root
    // tree the event named; the handle was refreshed.
    let requests = fakes.snapfs.requests();
    assert!(matches!(
        &requests[0],
        SnapfsRequest::EnsureSnapshot(ensure)
            if ensure.commit == new && ensure.root_tree == Some(root_tree)
                && (ensure.view.uid, ensure.view.gid) == (1000, 1000)
    ));
    assert!(fakes.trees.snapshot().contains(&root_tree));
    // Step 3: live by the ref, the remote-tracking ref written by stock
    // git with the hook off, and only then the pin released.
    assert_eq!(agent.pinned(), [(MAIN.to_owned(), new, root_tree)]);
    let updates = fakes.git.calls_of("update-ref");
    assert_eq!(updates.len(), 1);
    assert!(updates[0].windows(2).any(|pair| pair == NO_HOOK));
    assert_eq!(updates[0][updates[0].len() - 2..], ["refs/remotes/origin/main", &new.to_string()]);
    assert!(pinned_at_update_ref.load(Ordering::SeqCst));
    assert_eq!(requests.last(), Some(&SnapfsRequest::Unpin { pin: 9 }));
    assert_eq!(requests.len(), 2);

    // The event: three steps, and how long after the ingest.
    let events = stage_events(&fakes, "creatable");
    assert_eq!(events.len(), 1);
    assert_eq!(step_names(&events[0]), [step::MIRROR, step::SNAPSHOT, step::REFS]);
    assert_eq!(events[0].commit, Some(new.to_string()));
    assert_eq!(events[0].fields["since_ms"], 1_500);

    // A create at the ref takes the short way now: no call leaves the
    // agent.
    let server_calls = fakes.upstream.request_count();
    for base in ["main", MAIN, &new.to_string()] {
        let Reply::Created(created) = agent.handle(&create_at(base), ALICE).unwrap() else {
            panic!("not a creation");
        };
        assert_eq!((created.worktree.base, created.net_requests), (new, 0));
    }
    assert_eq!(fakes.snapfs.requests().len(), 2);
    assert_eq!(fakes.upstream.request_count(), server_calls);
    drop(agent);
    fakes.clean();
}

#[test]
fn what_is_not_a_move_of_a_pinned_ref_needs_no_stage() {
    let (agent, fakes, root_tree) = recovered("refs-nothing", |_| {});
    let heartbeat = RefEvent { name: None, ..event_at(7, None, commit(1), root_tree) };
    assert_eq!(make_creatable(&agent, &heartbeat).unwrap(), None);
    let other = RefEvent {
        name: Some("refs/heads/topic".to_owned()),
        ..event_at(8, None, commit(1), root_tree)
    };
    assert_eq!(make_creatable(&agent, &other).unwrap(), None);
    assert!(fakes.git.calls_of("fetch").is_empty() && fakes.snapfs.requests().is_empty());
    assert!(stage_events(&fakes, "creatable").is_empty());

    // A deletion: the ref names no live commit any more, and nothing is
    // fetched or removed.
    agent.set_pinned(MAIN, commit(1), root_tree);
    let deleted =
        RefEvent { new_commit: None, root_tree: None, ..event_at(9, None, commit(1), root_tree) };
    assert_eq!(make_creatable(&agent, &deleted).unwrap(), None);
    assert!(agent.pinned().is_empty());
    assert!(fakes.snapfs.requests().is_empty());
    assert!(fakes.git.calls_of("update-ref").is_empty());
    assert_eq!(stage_events(&fakes, "creatable").len(), 1);
    drop(agent);
    fakes.clean();
}

#[test]
fn each_step_of_stage_a_that_fails_stops_it() {
    let (agent, fakes, root_tree) = recovered("refs-a-fails", |_| {});
    fakes.upstream.set_mirror_url("https://server.invalid/mirror.git");
    let event = event_at(1, None, commit(0xd1), root_tree);
    let failed_with = |code: &str, kind: ErrorKind| {
        let error = make_creatable(&agent, &event).unwrap_err();
        assert_eq!((error.code(), error.kind()), (code, kind), "{error}");
        let last = stage_events(&fakes, "creatable").pop().unwrap();
        assert_eq!(last.outcome, Outcome::Error);
        assert_eq!(last.error.unwrap().code, code);
        last.steps.iter().map(|step| step.name.clone()).collect::<Vec<_>>()
    };

    // An event that names a commit and no root tree is refused whole.
    let rootless = RefEvent { root_tree: None, ..event.clone() };
    assert_eq!(make_creatable(&agent, &rootless).unwrap_err().code(), "upstream.malformed");
    assert!(fakes.git.calls_of("cat-file").is_empty());

    // Step 1: the mirror lacks the commit and the fetch fails. Nothing
    // is asked of snapfs, and the ref does not move.
    fakes.git.fail("cat-file", "");
    fakes.git.fail("fetch", "fatal: unable to access the server");
    let steps = failed_with("agent.mirror", ErrorKind::Unavailable);
    assert!(steps.is_empty());
    assert!(fakes.snapfs.requests().is_empty());
    assert!(agent.pinned().is_empty());
    assert!(fakes.git.calls_of("update-ref").is_empty());
    fakes.git.clear_rules();

    // Step 2: snapfs is down.
    let steps = failed_with("agent.snapfs", ErrorKind::Unavailable);
    assert_eq!(steps, [step::MIRROR]);
    assert!(agent.pinned().is_empty());
    assert!(fakes.git.calls_of("update-ref").is_empty());

    // Step 2: snapfs serves another root tree than the event named. The
    // pin it gave is released, and nothing is mounted from the commit.
    snapshot_then_unpin(&fakes, commit(0xee), 3);
    let steps = failed_with("agent.root_mismatch", ErrorKind::Corrupt);
    assert_eq!(steps, [step::MIRROR]);
    assert_eq!(fakes.snapfs.requests().last(), Some(&SnapfsRequest::Unpin { pin: 3 }));
    assert!(agent.pinned().is_empty());

    // Step 3: stock git cannot write the remote-tracking ref. The pin is
    // released all the same, and the ref is not pinned to the commit:
    // the event is not done, and its replay must not pass for handled.
    snapshot_then_unpin(&fakes, root_tree, 4);
    fakes.git.fail("update-ref", "fatal: cannot lock ref");
    let steps = failed_with("worktree.git", ErrorKind::Internal);
    assert_eq!(steps, [step::MIRROR, step::SNAPSHOT]);
    assert_eq!(fakes.snapfs.requests().last(), Some(&SnapfsRequest::Unpin { pin: 4 }));
    assert!(agent.pinned().is_empty());
    fakes.git.clear_rules();

    // The same event again, with nothing failing, ends it.
    snapshot_then_unpin(&fakes, root_tree, 5);
    assert!(make_creatable(&agent, &event).unwrap().is_some());
    drop(agent);
    fakes.clean();
}

/// A snapfs that prefetches: the reply of one `PrefetchBlobs`.
fn prefetched(fakes: &Fakes) {
    fakes.snapfs.then(SnapfsReply::Prefetched {
        net_requests: 2,
        blobs_fetched: 5,
        wire_bytes: 99,
    });
}

fn template_of(agent: &Agent, commit: Oid) -> Option<Arc<hr_worktree::template::Template>> {
    let lifecycle = &agent.deps().lifecycle;
    let key = TemplateKey {
        view: owner_view(agent),
        commit,
        env: lifecycle.template_env().unwrap().key(),
    };
    lifecycle.templates().get(&key).unwrap()
}

#[test]
fn three_events_in_a_row_warm_once() {
    let (agent, fakes, root_tree) = recovered("refs-coalesce", |_| {});
    fakes.bake_with_scripted_git();
    let commits = [commit(0xa1), commit(0xa2), commit(0xa3)];
    let mut old = None;
    for (cursor, new) in (1..).zip(commits) {
        snapshot_then_unpin(&fakes, root_tree, cursor);
        let warm = make_creatable(&agent, &event_at(cursor, old, new, root_tree)).unwrap();
        hand_over(&agent, warm.unwrap());
        old = Some(new);
    }
    // One slot per ref: the newest commit replaced the two before it.
    assert_eq!(waiting(&agent), [Warm { name: MAIN.to_owned(), commit: commits[2], root_tree }]);

    let dir = fakes.serve_snapshot(commits[2]);
    prefetched(&fakes);
    let warmed = warm_next(&agent, Duration::ZERO).unwrap().unwrap();
    assert_eq!(warmed.commit, commits[2]);
    // Nothing is left to warm.
    assert!(waiting(&agent).is_empty());
    assert!(warm_next(&agent, Duration::ZERO).is_none());

    // One prefetch, one walk and one bake, all of the newest commit.
    let prefetches: Vec<_> = fakes
        .snapfs
        .requests()
        .into_iter()
        .filter(|request| matches!(request, SnapfsRequest::PrefetchBlobs { .. }))
        .collect();
    assert_eq!(prefetches, [SnapfsRequest::PrefetchBlobs { commit: commits[2] }]);
    let walks: Vec<_> =
        fakes.events.events().into_iter().filter(|event| event.op == op::PREWARM).collect();
    assert_eq!(walks.len(), 1);
    assert_eq!(walks[0].commit, Some(commits[2].to_string()));
    // The root and `src`; two files; the five probe names in each.
    assert_eq!(walks[0].fields["directories"], 2);
    assert_eq!(walks[0].fields["files"], 2);
    assert_eq!(walks[0].fields["bytes"], 12);
    assert_eq!(walks[0].fields["probes"], 10);
    assert_eq!(fakes.counters.get(Counter::PrewarmCount), 1);
    assert_eq!(fakes.counters.get(Counter::TemplateBakes), 1);
    assert!(template_of(&agent, commits[2]).is_some());
    assert!(template_of(&agent, commits[0]).is_none() && template_of(&agent, commits[1]).is_none());
    assert_eq!(fakes.git.calls_of("status").len(), 1);
    assert!(dir.is_dir());

    let events = stage_events(&fakes, "warm");
    assert_eq!(events.len(), 1);
    assert_eq!(step_names(&events[0]), [step::BLOBS, step::PREWARM, step::TEMPLATE]);
    assert!(events[0].fields.contains_key("since_ms"));

    // A worktree at the ref gets the template.
    let Reply::Created(created) = agent.handle(&create_at("main"), ALICE).unwrap() else {
        panic!("not a creation");
    };
    assert!(created.template_hit);
    drop(agent);
    fakes.clean();
}

#[test]
fn each_step_of_stage_b_that_fails_stops_it() {
    let (agent, fakes, root_tree) = recovered("refs-b-fails", |_| {});
    let warm = Warm { name: MAIN.to_owned(), commit: commit(0xb7), root_tree };
    agent.set_pinned(MAIN, warm.commit, root_tree);
    let walks = |fakes: &Fakes| {
        fakes.events.events().into_iter().filter(|event| event.op == op::PREWARM).count()
    };
    let failed_steps = |fakes: &Fakes| {
        let last = stage_events(fakes, "warm").pop().unwrap();
        assert_eq!(last.outcome, Outcome::Error);
        last.steps.iter().map(|step| step.name.clone()).collect::<Vec<_>>()
    };

    // Step 1: snapfs cannot fetch the blobs. Nothing is walked or baked.
    fakes.snapfs.then_error(ErrorInfo {
        kind: ErrorKind::Refused,
        code: "fetch.store_full".into(),
        message: "the store is at its cap".into(),
    });
    let error = make_warm(&agent, &warm).unwrap_err();
    assert_eq!(error.code(), "agent.snapfs");
    assert!(failed_steps(&fakes).is_empty());
    assert_eq!(walks(&fakes), 0);
    assert!(fakes.git.calls_of("status").is_empty());

    // Step 2: the commit directory cannot be read. No template is baked
    // of a commit that is not warm.
    prefetched(&fakes);
    let error = make_warm(&agent, &warm).unwrap_err();
    assert_eq!(error.code(), "agent.io");
    assert_eq!(failed_steps(&fakes), [step::BLOBS]);
    assert_eq!(walks(&fakes), 1);
    assert_eq!(fakes.counters.get(Counter::PrewarmCount), 0);
    assert!(fakes.git.calls_of("status").is_empty());

    // Step 3: the status of the template worktree is not empty.
    fakes.serve_snapshot(warm.commit);
    prefetched(&fakes);
    fakes.git.rule(|args| {
        args.contains(&"status").then(|| GitOutput {
            code: Some(0),
            stdout: b"1 .M N... 100644 100644 100644 a b README.md\n".to_vec(),
            stderr: Vec::new(),
        })
    });
    let error = make_warm(&agent, &warm).unwrap_err();
    assert_eq!(error.code(), "agent.bake_failed");
    assert_eq!(failed_steps(&fakes), [step::BLOBS, step::PREWARM]);
    assert_eq!(fakes.counters.get(Counter::PrewarmCount), 1);
    assert!(template_of(&agent, warm.commit).is_none());
    assert!(agent.deps().lifecycle.list().unwrap().is_empty());
    fakes.git.clear_rules();

    // A warm-up that failed keeps its slot for the next try, unless a
    // newer commit of the ref has taken it.
    hand_over(&agent, warm.clone());
    assert!(warm_next(&agent, Duration::ZERO).unwrap().is_err());
    assert_eq!(waiting(&agent), std::slice::from_ref(&warm));
    fakes.bake_with_scripted_git();
    prefetched(&fakes);
    assert_eq!(warm_next(&agent, Duration::ZERO).unwrap().unwrap(), warm);
    assert!(waiting(&agent).is_empty());
    assert!(template_of(&agent, warm.commit).is_some());
    drop(agent);
    fakes.clean();
}

/// Run the watch on a thread for the length of `body`, then shut the
/// agent down and wait for the watch to end.
fn watching(agent: &Agent, body: impl FnOnce()) {
    std::thread::scope(|scope| {
        let watch = scope.spawn(|| watch(agent));
        let stop = StopAtEnd(agent);
        body();
        drop(stop);
        watch.join().unwrap().unwrap();
    });
}

#[test]
fn the_watch_resolves_at_start_follows_the_stream_and_stores_the_cursor_after_stage_a() {
    let (agent, fakes, root_tree) = recovered("refs-watch", |_| {});
    let (first, second, third) = (commit(0x11), commit(0x12), commit(0x13));
    fakes.upstream.set_ref(MAIN, first, root_tree);
    snapshot_then_unpin(&fakes, root_tree, 1);
    let pinned = || Pinned::of(&agent).commit_of(MAIN);
    watching(&agent, || {
        // The start: the pinned ref resolved and made creatable, before
        // any event. The replayed event of that commit needs nothing,
        // and the first heartbeat stores its cursor.
        until("the pinned ref is resolved", || pinned() == Some(first));
        until("the cursor of the replayed event is stored", || stored_cursor(&agent) == 1);
        assert_eq!(fakes.snapfs.requests().len(), 2);
        assert!(matches!(fakes.upstream.calls()[0], Call::Resolve(_)));

        // A move: stage A, the cursor, and the commit handed to stage B.
        snapshot_then_unpin(&fakes, root_tree, 2);
        fakes.upstream.set_ref(MAIN, second, root_tree);
        until("the second commit is creatable", || pinned() == Some(second));
        until("its cursor is stored", || stored_cursor(&agent) == 2);
        assert_eq!(waiting(&agent).last().map(|warm| warm.commit), Some(second));

        // A stage that fails: snapfs is down. The ref stays where it
        // was, the cursor stays before the event, and the event is
        // replayed after the back-off.
        fakes.upstream.set_ref(MAIN, third, root_tree);
        until("stage A has failed", || {
            stage_events(&fakes, "creatable").iter().any(|event| event.outcome == Outcome::Error)
        });
        assert_eq!((pinned(), stored_cursor(&agent)), (Some(second), 2));
        snapshot_then_unpin(&fakes, root_tree, 3);
        until("the third commit is creatable", || pinned() == Some(third));
        until("its cursor is stored", || stored_cursor(&agent) == 3);
        // The stream was started again from the stored cursor.
        let watches: Vec<u64> = fakes
            .upstream
            .calls()
            .iter()
            .filter_map(|call| match call {
                Call::WatchRefs(cursor) => Some(*cursor),
                _ => None,
            })
            .collect();
        assert_eq!(watches.first(), Some(&0));
        assert_eq!(watches.last(), Some(&2));
    });
    // Every stage A that ran is in the log, and one of them failed.
    let stages = stage_events(&fakes, "creatable");
    assert_eq!(stages.iter().filter(|event| event.outcome == Outcome::Ok).count(), 3);
    drop(agent);
    fakes.clean();
}

#[test]
fn a_remote_tracking_ref_that_could_not_be_written_is_written_by_the_replay() {
    let (agent, fakes, root_tree) = recovered("refs-ref-retry", |_| {});
    let (first, second) = (commit(0x51), commit(0x52));
    fakes.upstream.set_ref(MAIN, first, root_tree);
    snapshot_then_unpin(&fakes, root_tree, 1);
    let pinned = || Pinned::of(&agent).commit_of(MAIN);
    let written = |fakes: &Fakes, commit: Oid| {
        fakes
            .git
            .calls_of("update-ref")
            .iter()
            .filter(|call| call.last() == Some(&commit.to_string()))
            .count()
    };
    watching(&agent, || {
        until("the pinned ref is resolved", || pinned() == Some(first));
        until("the cursor of the replayed event is stored", || stored_cursor(&agent) == 1);

        // The ref moves, and git cannot write the remote-tracking ref.
        // The stage fails after its snapshot: the ref stays pinned where
        // it was and the cursor stays before the event.
        fakes.git.fail("update-ref", "fatal: cannot lock ref");
        snapshot_then_unpin(&fakes, root_tree, 2);
        fakes.upstream.set_ref(MAIN, second, root_tree);
        until("stage A has failed at its last step", || {
            stage_events(&fakes, "creatable").iter().any(|event| event.outcome == Outcome::Error)
        });
        assert_eq!((pinned(), stored_cursor(&agent)), (Some(first), 1));
        assert!(fakes.snapfs.requests().contains(&SnapfsRequest::Unpin { pin: 2 }));

        // Git works again: the replay runs the whole stage, and only then
        // is the commit the ref's.
        let failed = written(&fakes, second);
        assert!(failed >= 1);
        fakes.git.clear_rules();
        snapshot_then_unpin(&fakes, root_tree, 3);
        until("the second commit is creatable", || pinned() == Some(second));
        until("its cursor is stored", || stored_cursor(&agent) == 2);
        assert_eq!(written(&fakes, second), failed + 1);
    });
    drop(agent);
    fakes.clean();
}

#[test]
fn a_replay_never_moves_a_ref_backwards_and_costs_no_stage() {
    let (agent, fakes, root_tree) = recovered("refs-replay", |_| {});
    let commits = [commit(0x21), commit(0x22), commit(0x23)];
    for new in commits {
        fakes.upstream.set_ref(MAIN, new, root_tree);
    }
    // A new node: no cursor. One stage A, of where the ref is now; a
    // second one would find snapfs down and fail the watch.
    snapshot_then_unpin(&fakes, root_tree, 1);
    let seen = std::sync::Mutex::new(Vec::new());
    watching(&agent, || {
        until("the three replayed events are behind the node", || {
            seen.lock().unwrap().push(Pinned::of(&agent).commit_of(MAIN));
            stored_cursor(&agent) == 3
        });
    });
    assert_eq!(Pinned::of(&agent).commit_of(MAIN), Some(commits[2]));
    // The ref was never seen at an older commit.
    assert!(seen.lock().unwrap().iter().all(|at| at.is_none() || *at == Some(commits[2])));
    assert_eq!(fakes.snapfs.requests().len(), 2);
    assert_eq!(stage_events(&fakes, "creatable").len(), 1);
    assert_eq!(fakes.git.calls_of("update-ref").len(), 1);
    drop(agent);
    fakes.clean();
}

#[test]
fn a_reset_and_a_stream_that_does_not_continue_resolve_the_refs_afresh() {
    let (agent, fakes, root_tree) = recovered("refs-reset", |_| {});
    let commits = [commit(0x31), commit(0x32), commit(0x33), commit(0x34)];
    for new in &commits[..3] {
        fakes.upstream.set_ref(MAIN, *new, root_tree);
    }
    // The node handled the first event long ago; the server has dropped
    // it and the second from its log since.
    agent.set_pinned(MAIN, commits[0], root_tree);
    std::fs::write(fakes.config.node_layout().refs_cursor(), "1\n").unwrap();
    fakes.upstream.forget_events_through(2);
    snapshot_then_unpin(&fakes, root_tree, 1);
    let resolves = |fakes: &Fakes| {
        fakes.upstream.calls().iter().filter(|call| matches!(call, Call::Resolve(_))).count()
    };
    let reset =
        Following { caught_up: BTreeSet::new(), behind: BTreeMap::new(), cursor: 1, stored: 1 };
    let mut following = reset;
    // The first thing the stream brings carries `reset`: the server is
    // asked where the ref is, and the event is then nothing new.
    let mut third = event_at(3, Some(commits[1]), commits[2], root_tree);
    third.reset = true;
    following.on_event(&agent, &third).unwrap();
    assert_eq!(resolves(&fakes), 1);
    assert_eq!(Pinned::of(&agent).commit_of(MAIN), Some(commits[2]));
    assert_eq!(fakes.snapfs.requests().len(), 2);
    assert!(following.caught_up.contains(MAIN));

    // A stream that does not continue from the pinned commit: the node
    // is at the third commit, and after a lost log the server publishes
    // the ref anew, as created at the fourth. The event is passed over;
    // when the stream goes idle the server is asked.
    let mut following =
        Following { caught_up: BTreeSet::new(), behind: BTreeMap::new(), cursor: 3, stored: 3 };
    fakes.upstream.set_ref(MAIN, commits[3], root_tree);
    following.on_event(&agent, &event_at(4, None, commits[3], root_tree)).unwrap();
    assert_eq!(Pinned::of(&agent).commit_of(MAIN), Some(commits[2]));
    assert_eq!(following.behind.get(MAIN), Some(&Some(commits[3])));
    assert_eq!(stored_cursor(&agent), 1);
    snapshot_then_unpin(&fakes, root_tree, 2);
    let heartbeat = RefEvent { name: None, ..event_at(4, None, commits[3], root_tree) };
    following.on_event(&agent, &heartbeat).unwrap();
    assert_eq!(resolves(&fakes), 2);
    assert_eq!(Pinned::of(&agent).commit_of(MAIN), Some(commits[3]));
    assert_eq!(stored_cursor(&agent), 4);

    // An event that continues from the pinned commit is handled as it
    // comes, and a cursor file that is not a number costs a replay.
    let next = commit(0x35);
    snapshot_then_unpin(&fakes, root_tree, 3);
    following.on_event(&agent, &event_at(5, Some(commits[3]), next, root_tree)).unwrap();
    assert_eq!(Pinned::of(&agent).commit_of(MAIN), Some(next));
    assert_eq!(stored_cursor(&agent), 5);
    std::fs::write(fakes.config.node_layout().refs_cursor(), "five\n").unwrap();
    assert_eq!(stored_cursor(&agent), 0);
    drop(agent);
    fakes.clean();
}

#[test]
fn a_ref_the_server_does_not_know_or_refuses_is_pinned_to_nothing() {
    let (agent, fakes, root_tree) = recovered("refs-resolve", |config| {
        config.repo.pinned_refs =
            vec![MAIN.to_owned(), "refs/heads/green".to_owned(), "refs/heads/gone".to_owned()];
    });
    let (main, green) = (commit(0x41), commit(0x42));
    fakes.upstream.set_ref(MAIN, main, root_tree);
    fakes.upstream.set_ref("refs/heads/green", green, root_tree);
    fakes.upstream.set_commit_state(green, IngestState::Refused, "an eol attribute");
    agent.set_pinned("refs/heads/green", commit(0x40), root_tree);
    agent.set_pinned("refs/heads/gone", commit(0x40), root_tree);
    snapshot_then_unpin(&fakes, root_tree, 1);
    resolve_pinned(&agent).unwrap();
    // One call for every pinned ref; one stage A.
    assert_eq!(fakes.upstream.request_count(), 1);
    assert_eq!(agent.pinned(), [(MAIN.to_owned(), main, root_tree)]);
    assert_eq!(waiting(&agent).len(), 1);
    // A second resolve finds every ref where it is and does nothing.
    resolve_pinned(&agent).unwrap();
    assert_eq!(fakes.snapfs.requests().len(), 2);

    // A commit that is not ingested yet fails the resolve: it is tried
    // again. A server that is down is remembered as down.
    let pending = commit(0x43);
    fakes.upstream.set_ref(MAIN, pending, root_tree);
    fakes.upstream.set_commit_state(pending, IngestState::Pending, "");
    // The fake ingests a pending commit whose root it knows when asked.
    snapshot_then_unpin(&fakes, root_tree, 2);
    resolve_pinned(&agent).unwrap();
    assert_eq!(Pinned::of(&agent).commit_of(MAIN), Some(pending));
    fakes.upstream.inject(Fault::Down);
    let down = resolve_pinned(&agent).unwrap_err();
    assert_eq!(down.kind(), ErrorKind::Unavailable);
    let Reply::Hello(hello) = agent.handle(&Request::Hello, ALICE).unwrap() else {
        panic!("not a hello");
    };
    assert!(!hello.server_up);
    drop(agent);
    fakes.clean();
}
