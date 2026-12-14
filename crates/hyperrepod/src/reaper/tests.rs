//! The two workers, the live set, leases and collection, over fakes.

use std::time::{Duration, Instant};

use hr_api::control::{CreateRequest, RemoveRequest, Reply, Request, WorktreeRef};
use hr_api::event::Outcome;
use hr_common::error::{Classify, ErrorKind};
use hr_common::{ErrorInfo, View};
use hr_core::Owner;
use hr_fetch::fake::{Call, Fault};
use hr_worktree::template::TemplateKey;

use super::*;
use crate::agent::Peer;
use crate::agent::testing::{Fakes, StopAtEnd, commit, recovered};

const MAIN: &str = "refs/heads/main";
const ALICE: Peer = Peer { uid: 1000, gid: 1000, pid: 11 };

fn until(what: &str, done: impl Fn() -> bool) {
    let deadline = Instant::now() + Duration::from_secs(10);
    while !done() {
        assert!(Instant::now() < deadline, "timed out waiting until {what}");
        std::thread::sleep(Duration::from_millis(2));
    }
}

fn create(agent: &Agent, base: &str) -> hr_api::control::CreateReply {
    let request = Request::Create(CreateRequest {
        base: base.to_owned(),
        branch: None,
        name: None,
        link: None,
    });
    match agent.handle(&request, ALICE).unwrap() {
        Reply::Created(created) => created,
        other => panic!("not a creation: {other:?}"),
    }
}

fn remove(agent: &Agent, id: WorktreeId) {
    let request = Request::Remove(RemoveRequest { worktree: WorktreeRef::Id(id), force: false });
    assert!(matches!(agent.handle(&request, ALICE).unwrap(), Reply::Removed(_)));
}

fn events_of(fakes: &Fakes, operation: &str) -> Vec<hr_api::Event> {
    fakes.events.events().into_iter().filter(|event| event.op == operation).collect()
}

/// A create at a commit that is not live: the server knows it, and
/// snapfs pins it for the length of the create.
fn create_cold(agent: &Agent, fakes: &Fakes, at: Oid, root_tree: Oid) -> WorktreeId {
    fakes.upstream.set_commit(at, root_tree);
    fakes.snapfs.then(SnapfsReply::Snapshot {
        root_tree,
        net_requests: 0,
        trees_fetched: 0,
        pin: 1,
    });
    fakes.snapfs.then(SnapfsReply::Done);
    create(agent, &at.to_string()).worktree.id
}

#[test]
fn the_reap_worker_takes_the_queue_and_finishes_removals() {
    let (agent, fakes, root_tree) = recovered("reaper-reaps", |_| {});
    agent.set_pinned(MAIN, commit(0xa1), root_tree);
    let volume = hr_common::VolumeLayout::of_volume(&fakes.config.volume.path);
    let first = create(&agent, "main").worktree.id;
    let second = create(&agent, "main").worktree.id;
    // A removal that was answered before the worker started.
    remove(&agent, first);
    assert_eq!(agent.reaps_queued(), 1);
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| reap_worker(&agent));
        let stop = StopAtEnd(&agent);
        until("the first worktree is reaped", || !volume.worktree(first).exists());
        // The worker has the queue: a connection thread leaves it alone
        // after its reply, and the worker ends the removal.
        remove(&agent, second);
        agent.after_reply();
        until("the second worktree is reaped", || !volume.worktree(second).exists());
        drop(stop);
        worker.join().unwrap();
    });
    assert!(agent.deps().lifecycle.list().unwrap().is_empty());
    assert_eq!(agent.reaps_queued(), 0);
    let reaps = events_of(&fakes, op::WORKTREE_REAP);
    assert_eq!(reaps.iter().filter(|event| event.outcome == Outcome::Ok).count(), 2);
    drop(agent);
    fakes.clean();
}

#[test]
fn a_reap_that_fails_is_reported_and_retried_until_it_ends() {
    let (agent, fakes, root_tree) = recovered("reaper-retry", |_| {});
    agent.set_pinned(MAIN, commit(0xa1), root_tree);
    let volume = hr_common::VolumeLayout::of_volume(&fakes.config.volume.path);
    let id = create(&agent, "main").worktree.id;
    remove(&agent, id);
    assert_eq!(agent.reaps_queued(), 1);
    // The removal's own unmount is done: the next one is the reap's.
    fakes.mounter.fail_next("unmount");
    let started = Instant::now();
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| reap_worker(&agent));
        let stop = StopAtEnd(&agent);
        until("the worktree is reaped", || !volume.worktree(id).exists());
        drop(stop);
        worker.join().unwrap();
    });
    let reaps = events_of(&fakes, op::WORKTREE_REAP);
    let outcomes: Vec<Outcome> = reaps.iter().map(|event| event.outcome).collect();
    assert_eq!(outcomes, [Outcome::Error, Outcome::Ok], "{reaps:?}");
    // The second try waited for the back-off.
    assert!(started.elapsed() >= BACKOFF.0);
    drop(agent);
    fakes.clean();
}

#[test]
fn the_live_set_is_pinned_refs_record_bases_and_creates_in_flight() {
    let (agent, fakes, root_tree) = recovered("reaper-live", |_| {});
    assert!(live_commits(&agent).unwrap().is_empty());
    let (main, other, flying) = (commit(0x30), commit(0x20), commit(0x10));
    agent.set_pinned(MAIN, main, root_tree);
    let at_main = create(&agent, "main").worktree.id;
    let at_other = create_cold(&agent, &fakes, other, root_tree);
    agent.enter_create(flying, root_tree);
    let live = |agent: &Agent| -> Vec<(Oid, bool)> {
        live_commits(agent).unwrap().into_iter().map(|live| (live.commit, live.pinned)).collect()
    };
    // By commit; a commit that a pinned ref and a record both name is
    // pinned.
    assert_eq!(live(&agent), [(flying, false), (other, false), (main, true)]);

    // A removal that was answered and is not reaped keeps its base: the
    // worktree may still be parked.
    remove(&agent, at_other);
    assert_eq!(agent.reaps_queued(), 1);
    assert!(live(&agent).contains(&(other, false)));
    agent.drain_reaps();
    assert_eq!(live(&agent), [(flying, false), (main, true)]);
    // A ref that moved on leaves its old commit live while a record is
    // on it.
    agent.set_pinned(MAIN, commit(0x31), root_tree);
    assert_eq!(live(&agent), [(flying, false), (main, false), (commit(0x31), true)]);
    remove(&agent, at_main);
    agent.drain_reaps();
    assert_eq!(live(&agent), [(flying, false), (commit(0x31), true)]);
    drop(agent);
    fakes.clean();
}

#[test]
fn leases_are_renewed_for_every_live_commit_in_one_call() {
    let (agent, fakes, root_tree) = recovered("reaper-lease", |config| {
        config.lease.duration_secs = 1234;
    });
    // Nothing is live: nothing is asked.
    run(&agent, &Job::Lease).unwrap();
    assert_eq!(fakes.upstream.request_count(), 0);

    let (main, other) = (commit(0x51), commit(0x52));
    agent.set_pinned(MAIN, main, root_tree);
    create(&agent, "main");
    create_cold(&agent, &fakes, other, root_tree);
    let before = fakes.upstream.request_count();
    run(&agent, &Job::Lease).unwrap();
    // One call, with both commits: the server has the base of the
    // record and has never heard of the pinned commit.
    assert_eq!(fakes.upstream.request_count(), before + 1);
    assert_eq!(fakes.upstream.calls().last(), Some(&Call::Lease(vec![main, other])));
    assert_eq!(fakes.counters.get(Counter::FetchLeaseCalls), 1);
    let renewal = events_of(&fakes, OP_LEASE).pop().unwrap();
    assert_eq!(renewal.outcome, Outcome::Ok);
    assert_eq!(renewal.fields["commits"], 2);
    assert_eq!(renewal.fields["unknown"], 1);

    // A server that is down fails the renewal, and the agent knows.
    fakes.upstream.inject(Fault::Down);
    let error = run(&agent, &Job::Lease).unwrap_err();
    assert_eq!(error.kind(), ErrorKind::Unavailable);
    assert_eq!(events_of(&fakes, OP_LEASE).pop().unwrap().outcome, Outcome::Error);
    let Reply::Hello(hello) = agent.handle(&Request::Hello, ALICE).unwrap() else {
        panic!("not a hello");
    };
    assert!(!hello.server_up);
    drop(agent);
    fakes.clean();
}

fn template_of(agent: &Agent, commit: Oid) -> bool {
    let lifecycle = &agent.deps().lifecycle;
    let key = TemplateKey {
        view: View::current(Owner { uid: ALICE.uid, gid: ALICE.gid }),
        commit,
        env: lifecycle.template_env().unwrap().key(),
    };
    lifecycle.templates().get(&key).unwrap().is_some()
}

#[test]
fn a_create_without_a_template_queues_its_bake_once() {
    let (agent, fakes, root_tree) = recovered("reaper-bake-job", |_| {});
    fakes.bake_with_scripted_git();
    let main = commit(0x61);
    agent.set_pinned(MAIN, main, root_tree);
    let snapshot = SnapshotId { view: View::current(Owner { uid: 1000, gid: 1000 }), commit: main };
    let first = create(&agent, "main");
    let second = create(&agent, "main");
    assert!(!first.template_hit && !second.template_hit);
    // Two creates, one job.
    assert_eq!(queued(&agent), [Job::Bake(snapshot, root_tree)]);
    assert!(!queue(&agent, Job::Bake(snapshot, root_tree)));

    let job = next_job(&agent, Duration::ZERO).unwrap();
    run(&agent, &job).unwrap();
    assert!(template_of(&agent, main));
    // The two worktrees are untouched; the template worktree is gone.
    assert_eq!(agent.deps().lifecycle.list().unwrap().len(), 2);
    assert!(create(&agent, "main").template_hit);
    assert!(queued(&agent).is_empty());

    // A bake of a commit that is no longer live is skipped: nothing
    // keeps its snapshot.
    let gone = SnapshotId { commit: commit(0x62), ..snapshot };
    let statuses = fakes.git.calls_of("status").len();
    run(&agent, &Job::Bake(gone, root_tree)).unwrap();
    assert_eq!(fakes.git.calls_of("status").len(), statuses);
    assert!(!template_of(&agent, gone.commit));

    // The queue is bounded: a job that finds it full is dropped.
    for byte in 0..=u8::MAX {
        queue(&agent, Job::Bake(SnapshotId { commit: commit(byte), ..snapshot }, root_tree));
    }
    assert_eq!(queued(&agent).len(), MAX_JOBS);
    assert!(!queue(&agent, Job::Lease));
    drop(agent);
    fakes.clean();
}

#[test]
fn a_collection_is_asked_of_snapfs_with_the_live_set() {
    let (agent, fakes, root_tree) = recovered("reaper-collect", |_| {});
    let main = commit(0x71);
    agent.set_pinned(MAIN, main, root_tree);
    // snapfs refuses until the store can drop by liveness: the job
    // fails, and says so in its event.
    fakes.snapfs.then_error(ErrorInfo {
        kind: ErrorKind::NotImplemented,
        code: "snapfs.collect.not_implemented".into(),
        message: "hr-store has no collection yet".into(),
    });
    let error = run(&agent, &Job::Collect).unwrap_err();
    assert_eq!(error.code(), "agent.snapfs");
    let live = vec![LiveCommit { commit: main, pinned: true }];
    assert_eq!(
        fakes.snapfs.requests().last(),
        Some(&SnapfsRequest::Collect { live: live.clone() })
    );
    assert_eq!(events_of(&fakes, op::STORE_COLLECT).pop().unwrap().outcome, Outcome::Error);

    // A snapfs that collects: the reply is in the event, and templates
    // beyond the retention rule go.
    fakes.snapfs.then(SnapfsReply::Collected {
        bytes_before: 900,
        bytes_after: 400,
        commits_dropped: 2,
    });
    run(&agent, &Job::Collect).unwrap();
    let collected = events_of(&fakes, op::STORE_COLLECT).pop().unwrap();
    assert_eq!(collected.outcome, Outcome::Ok);
    assert_eq!(collected.fields["bytes_after"], 400);
    assert_eq!(collected.fields["templates_pruned"], 0);

    // The store's size, as snapfs reports it, against the cap.
    let gauges = |bytes: u64| SnapfsReply::Stats {
        processes: Vec::new(),
        gauges: [("store.bytes".to_owned(), bytes)].into_iter().collect(),
    };
    let cap = fakes.config.store.max_bytes;
    assert!(!store_near_cap(&agent));
    fakes.snapfs.reporting(gauges(cap / 2));
    assert!(!store_near_cap(&agent));
    fakes.snapfs.reporting(gauges(cap / 10 * 9));
    assert!(store_near_cap(&agent));
    drop(agent);
    fakes.clean();
}

#[test]
fn the_background_worker_renews_at_start_and_on_its_period_and_runs_the_queue() {
    let (agent, fakes, root_tree) = recovered("reaper-work", |config| {
        config.lease.renew_secs = 1;
    });
    fakes.bake_with_scripted_git();
    let main = commit(0x81);
    agent.set_pinned(MAIN, main, root_tree);
    fakes.upstream.set_commit(main, root_tree);
    let leases = |fakes: &Fakes| {
        fakes.upstream.calls().iter().filter(|call| matches!(call, Call::Lease(_))).count()
    };
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| work(&agent));
        let stop = StopAtEnd(&agent);
        until("the leases are renewed at start", || leases(&fakes) == 1);
        // A create without a template: its bake runs off the request
        // path, on the worker.
        assert!(!create(&agent, "main").template_hit);
        until("the template is baked", || template_of(&agent, main));
        until("the leases are renewed again", || leases(&fakes) >= 2);
        drop(stop);
        worker.join().unwrap();
    });
    assert!(create_after_shutdown_is_refused(&agent));
    drop(agent);
    fakes.clean();
}

#[test]
fn a_node_with_nothing_live_at_start_leases_its_first_commit_soon() {
    // The period is an hour: only the second look can bring the lease.
    let (agent, fakes, root_tree) = recovered("reaper-first-lease", |_| {});
    assert!(Duration::from_secs(agent.deps().config.lease.renew_secs) > LEASE_RECHECK * 10);
    let leases = |fakes: &Fakes| {
        fakes
            .upstream
            .calls()
            .iter()
            .filter_map(|call| match call {
                Call::Lease(commits) => Some(commits.clone()),
                _ => None,
            })
            .collect::<Vec<_>>()
    };
    std::thread::scope(|scope| {
        let worker = scope.spawn(|| work(&agent));
        let stop = StopAtEnd(&agent);
        // Nothing is live when the worker starts, as on a new node and
        // as after any restart before the ref watch has resolved: no
        // call is made for nothing.
        std::thread::sleep(Duration::from_millis(300));
        assert!(leases(&fakes).is_empty());
        let main = commit(0x91);
        agent.set_pinned(MAIN, main, root_tree);
        until("the first live commit is leased", || leases(&fakes) == [vec![main]]);
        drop(stop);
        worker.join().unwrap();
    });
    // One call: the next is a period away.
    assert_eq!(leases(&fakes).len(), 1);
    drop(agent);
    fakes.clean();
}

fn create_after_shutdown_is_refused(agent: &Agent) -> bool {
    let request = Request::Create(CreateRequest {
        base: "main".to_owned(),
        branch: None,
        name: None,
        link: None,
    });
    agent.handle(&request, ALICE).is_err()
}
