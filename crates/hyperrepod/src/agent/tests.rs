//! The agent over fakes: the dispatcher, the permission table, the
//! short and the long way of a create, the hook answer, recovery, the
//! lanes.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::time::{Duration, Instant};

use hr_api::control::{
    AttachRequest, CreateReply, CreateRequest, ForkRequest, HealthReply, PrefetchRequest,
    RemoveRequest, Reply, Request, Severity, WorktreeInfo, WorktreeQuery, WorktreeRef,
};
use hr_api::event::{Outcome as EventOutcome, op, step};
use hr_api::snapfs::{SnapfsReply, SnapfsRequest};
use hr_common::clock::Clock;
use hr_common::error::ErrorKind;
use hr_common::frame::HOOK_PROTOCOL_VERSION;
use hr_common::{Counter, ErrorInfo, Tier, Token, WorktreeId, WorktreeState};
use hr_core::Oid;
use hr_fetch::upstream::IngestState;
use hr_store::TreeStore;
use hr_worktree::git::NO_HOOK;
use hr_worktree::mount::Mounter;

use super::testing::{Fakes, agent};
use super::*;
use crate::probe::{StepResult, check};
use crate::socket::SLOW_RUNNING;

/// The owner of the test worktrees.
const ALICE: Peer = Peer { uid: 1000, gid: 1000, pid: 11 };
/// Another user.
const BOB: Peer = Peer { uid: 2000, gid: 2000, pid: 22 };
/// Root.
const ROOT: Peer = Peer { uid: 0, gid: 0, pid: 1 };

fn commit(byte: u8) -> Oid {
    Oid::from_bytes([byte; 20])
}

fn create_at(base: &str, name: Option<&str>) -> Request {
    Request::Create(CreateRequest {
        base: base.to_owned(),
        branch: None,
        name: name.map(str::to_owned),
        link: None,
    })
}

fn remove(id: WorktreeId, force: bool) -> Request {
    Request::Remove(RemoveRequest { worktree: WorktreeRef::Id(id), force })
}

fn created(reply: Reply) -> CreateReply {
    match reply {
        Reply::Created(created) => created,
        other => panic!("not a creation: {other:?}"),
    }
}

/// An agent that has recovered an empty volume, found its tier and
/// knows one live commit: the current commit of the pinned ref `main`,
/// with its trees in the node store.
fn ready(name: &str) -> (Agent, Fakes, Oid, Oid) {
    let (agent, fakes) = agent(name);
    agent.recover().unwrap();
    assert_eq!(agent.tier(), TierState::Ready(Tier::Privileged));
    let root_tree = fakes.commit_trees(4);
    fakes.trees.refresh().unwrap();
    let main = commit(0xa1);
    agent.set_pinned("refs/heads/main", main, root_tree);
    (agent, fakes, main, root_tree)
}

/// The layout of the test volume.
fn volume(fakes: &Fakes) -> hr_common::VolumeLayout {
    hr_common::VolumeLayout::of_volume(&fakes.config.volume.path)
}

/// Create a worktree at the pinned ref, as Alice.
fn worktree(agent: &Agent, name: &str) -> WorktreeInfo {
    created(agent.handle(&create_at("refs/heads/main", Some(name)), ALICE).unwrap()).worktree
}

/// One hook query with the current protocol version.
fn hook(agent: &Agent, id: WorktreeId, token: &[u8], peer: Peer) -> Result<Vec<u8>, ErrorInfo> {
    agent.fsmonitor(&id.to_text(), HOOK_PROTOCOL_VERSION, token, peer)
}

/// The token and the paths of an answer.
fn parts(answer: &[u8]) -> (Token, Vec<String>) {
    let mut fields = answer.split(|byte| *byte == 0);
    let token = Token::parse(fields.next().unwrap()).unwrap();
    let paths = fields
        .filter(|path| !path.is_empty())
        .map(|path| String::from_utf8_lossy(path).into_owned())
        .collect();
    (token, paths)
}

/// The fields of the last `hook.answer` event.
fn last_hook_event(fakes: &Fakes) -> hr_api::Event {
    fakes.events.events().into_iter().rev().find(|event| event.op == op::HOOK_ANSWER).unwrap()
}

fn code_of(result: Result<Reply, ErrorInfo>) -> (ErrorKind, String) {
    let error = result.unwrap_err();
    (error.kind, error.code)
}

#[test]
fn creates_are_refused_until_a_tier_is_found_and_never_silently_lowered() {
    let (agent, fakes) = agent("tier");
    let peer = ALICE;
    // Before the probe, and while snapfs is restarting: unavailable,
    // and the agent keeps answering.
    fakes.probe.set(
        check::SESSION,
        Tier::Privileged,
        StepResult::Unavailable("snapfs did not answer".into()),
    );
    agent.probe(None);
    assert_eq!(agent.tier(), TierState::Unavailable);
    let refused = agent.handle(&create_at("refs/heads/main", None), peer).unwrap_err();
    assert_eq!(
        (refused.kind, refused.code.as_str()),
        (ErrorKind::Unavailable, "agent.tier_unavailable")
    );
    let hello = agent.handle(&Request::Hello, peer).unwrap();
    assert!(matches!(
        hello,
        Reply::Hello(hr_api::control::HelloReply { tier: None, snapfs_up: false, .. })
    ));

    // snapfs is back: the next probe finds the tier.
    fakes.probe.set(check::SESSION, Tier::Privileged, StepResult::Pass);
    agent.probe(None);
    assert_eq!(agent.tier(), TierState::Ready(Tier::Privileged));
    let hello = agent.handle(&Request::Hello, peer).unwrap();
    assert!(matches!(
        hello,
        Reply::Hello(hr_api::control::HelloReply {
            tier: Some(Tier::Privileged),
            snapfs_up: true,
            ..
        })
    ));
    // A tier, once found, stays for the life of the process.
    fakes.probe.set(check::OVERLAY, Tier::Privileged, StepResult::Unsupported("refused".into()));
    agent.probe(None);
    assert_eq!(agent.create_tier().unwrap(), Tier::Privileged);

    // Nothing here asked snapfs or the server for anything, and every
    // request left an event.
    assert!(fakes.snapfs.requests().is_empty());
    assert_eq!(fakes.upstream.request_count(), 0);
    assert_eq!(fakes.events.events().len(), 3);
    drop(agent);
    fakes.clean();
}

#[test]
fn a_node_without_a_tier_refuses_creates_as_unsupported() {
    let (agent, fakes) = agent("no-tier");
    for tier in [Tier::Privileged, Tier::Rootless] {
        fakes.probe.set(check::OVERLAY, tier, StepResult::Unsupported("no overlayfs".into()));
    }
    agent.probe(None);
    let refused = agent.handle(&create_at("refs/heads/main", None), ROOT).unwrap_err();
    assert_eq!((refused.kind, refused.code.as_str()), (ErrorKind::Unsupported, "agent.no_tier"));
    drop(agent);
    fakes.clean();
}

#[test]
fn the_probe_retry_finds_the_tier_once_snapfs_answers() {
    let (agent, fakes) = agent("retry");
    fakes.probe.set(check::SESSION, Tier::Privileged, StepResult::Unavailable("down".into()));
    agent.recover().unwrap();
    assert_eq!(agent.tier(), TierState::Unavailable);
    let agent = Arc::new(agent);
    let retry = {
        let agent = Arc::clone(&agent);
        std::thread::spawn(move || agent.probe_until_settled())
    };
    fakes.probe.set(check::SESSION, Tier::Privileged, StepResult::Pass);
    retry.join().unwrap();
    assert_eq!(agent.tier(), TierState::Ready(Tier::Privileged));
    drop(agent);
    fakes.clean();
}

#[test]
fn every_request_is_dispatched_and_leaves_one_event() {
    let (agent, fakes, main, _) = ready("dispatch");
    let events = |fakes: &Fakes| fakes.events.events().len();

    // Hello, list, stats, doctor: open to everyone.
    let before = events(&fakes);
    assert!(matches!(agent.handle(&Request::Hello, BOB).unwrap(), Reply::Hello(_)));
    assert!(matches!(
        agent.handle(&Request::List, BOB).unwrap(),
        Reply::List { worktrees } if worktrees.is_empty()
    ));
    let Reply::Stats(stats) = agent.handle(&Request::Stats, BOB).unwrap() else {
        panic!("not stats");
    };
    // The agent first, then the two processes that did not answer; every
    // counter is there, zeros included.
    let names: Vec<&str> = stats.processes.iter().map(|process| process.process.as_str()).collect();
    assert_eq!(names, ["hyperrepod", "snapfs", "hr-holder"]);
    assert!(stats.processes[0].up && !stats.processes[1].up && !stats.processes[2].up);
    assert_eq!(stats.processes[0].counters.len(), Counter::ALL.len());
    assert_eq!(stats.gauges["worktrees.live"], 0);
    let Reply::Doctor(report) = agent.handle(&Request::Doctor, BOB).unwrap() else {
        panic!("not a doctor report");
    };
    assert_eq!(report.tier, Some(Tier::Privileged));
    // The probe's steps, the agent's own checks and the lifecycle's.
    for check in [check::OVERLAY, super::check::SNAPFS, hr_worktree::doctor::check::RECORDS] {
        assert!(report.findings.iter().any(|finding| finding.check == check), "{check}");
    }
    let snapfs =
        report.findings.iter().find(|finding| finding.check == super::check::SNAPFS).unwrap();
    assert_eq!(snapfs.severity, Severity::Failure);
    assert_eq!(events(&fakes), before + 4);

    // Create, health, fork refused (no git answer for HEAD), remove.
    let info = worktree(&agent, "fix-login");
    assert_eq!((info.name.as_str(), info.state), ("fix-login", WorktreeState::Live));
    assert_eq!(info.base, main);
    assert_eq!(info.view, hr_common::View { contract: info.view.contract, uid: 1000, gid: 1000 });
    assert_eq!(info.path, Some(fakes.config.node.slot_root.join("s000")));
    let Reply::Health(HealthReply { mounted, session_current, snapfs_up, worktree }) = agent
        .handle(
            &Request::Health(WorktreeQuery { worktree: WorktreeRef::Name("fix-login".into()) }),
            ALICE,
        )
        .unwrap()
    else {
        panic!("not a health reply");
    };
    assert!(mounted && session_current && !snapfs_up);
    assert_eq!(worktree.id, info.id);
    // By a path below its slot, too.
    let by_path = WorktreeRef::Path(info.path.clone().unwrap().join("src"));
    assert!(agent.handle(&Request::Health(WorktreeQuery { worktree: by_path }), ALICE).is_ok());
    // A relative path names nothing the agent can see.
    let relative = WorktreeRef::Path("s000".into());
    assert_eq!(
        code_of(agent.handle(&Request::Health(WorktreeQuery { worktree: relative }), ALICE)),
        (ErrorKind::Invalid, "agent.invalid".to_owned())
    );
    // An overlay over a session that is gone is not healthy.
    fakes.mounter.kill_lower(&fakes.config.node.run_dir);
    let Reply::Health(dead) = agent
        .handle(&Request::Health(WorktreeQuery { worktree: WorktreeRef::Id(info.id) }), ALICE)
        .unwrap()
    else {
        panic!("not a health reply");
    };
    assert!(dead.mounted);
    fakes.mounter.revive_lower(&fakes.config.node.run_dir);

    let before = events(&fakes);
    let Reply::Removed(removed) = agent.handle(&remove(info.id, false), ALICE).unwrap() else {
        panic!("not a removal");
    };
    assert_eq!((removed.id, removed.condemned), (info.id, false));
    assert_eq!(removed.steps.len(), 4);
    assert_eq!(events(&fakes), before + 1);
    // The reap is queued; the connection thread runs it after the reply.
    assert_eq!(agent.reaps_queued(), 1);
    agent.after_reply();
    assert_eq!(agent.reaps_queued(), 0);
    assert!(!volume(&fakes).worktree(info.id).exists());
    assert!(matches!(
        agent.handle(&Request::List, ROOT).unwrap(),
        Reply::List { worktrees } if worktrees.is_empty()
    ));
    assert_eq!(
        code_of(agent.handle(&remove(info.id, false), ALICE)),
        (ErrorKind::Missing, "worktree.unknown".to_owned())
    );

    // A fork that the lifecycle refuses before it begins (the source is
    // gone from its slot) still leaves its one event.
    let parked_like =
        created(agent.handle(&create_at("refs/heads/main", Some("unmounted")), ALICE).unwrap())
            .worktree;
    fakes.mounter.unmount(&parked_like.path.clone().unwrap()).unwrap();
    let before = events(&fakes);
    let fork = Request::Fork(ForkRequest {
        source: WorktreeRef::Id(parked_like.id),
        branch: None,
        name: None,
        link: None,
    });
    assert_eq!(
        code_of(agent.handle(&fork, ALICE)),
        (ErrorKind::Refused, "worktree.wrong_state".to_owned())
    );
    assert_eq!(events(&fakes), before + 1);
    let last = fakes.events.events().pop().unwrap();
    assert_eq!((last.op.as_str(), last.outcome), (op::CONTROL_REQUEST, EventOutcome::Error));
    assert_eq!(last.fields["request"], "fork");

    // A shutdown is accepted from root, and nothing is taken after it.
    assert_eq!(agent.handle(&Request::Shutdown, ROOT).unwrap(), Reply::Done);
    assert!(agent.is_shutting_down());
    assert_eq!(
        code_of(agent.handle(&Request::List, ROOT)),
        (ErrorKind::Unavailable, "agent.shutting_down".to_owned())
    );
    drop(agent);
    fakes.clean();
}

/// In the rootless tier the socket reaches callers the mounts do not
/// reach. `Create` and `Fork` hand out a path to work in: a caller that
/// does not see the node's mounts gets a refusal and nothing is made,
/// instead of an empty directory that looks like a worktree.
#[test]
fn a_caller_that_does_not_see_the_mounts_is_handed_no_rootless_worktree() {
    let (agent, fakes) = agent("sight");
    // No privileged tier on this node.
    fakes.probe.set(check::OVERLAY, Tier::Privileged, StepResult::Unsupported("refused".into()));
    agent.recover().unwrap();
    assert_eq!(agent.tier(), TierState::Ready(Tier::Rootless));
    let root_tree = fakes.commit_trees(4);
    fakes.trees.refresh().unwrap();
    agent.set_pinned("refs/heads/main", commit(0xa1), root_tree);
    // The same user, in a process the mounts do not reach.
    let outside = Peer { pid: 4242, ..ALICE };
    fakes.mounter.set_blind(outside.pid, true);
    let caller_outside = (ErrorKind::Unsupported, "agent.caller_outside".to_owned());
    let mounts = |fakes: &Fakes| {
        fakes.mounter.calls().iter().filter(|call| call.starts_with("mount ")).count()
    };

    // Create: refused before anything is asked or made, with one event.
    let events = fakes.events.events().len();
    let refused = agent.handle(&create_at("refs/heads/main", Some("out")), outside).unwrap_err();
    assert_eq!((refused.kind, refused.code.clone()), caller_outside, "{refused:?}");
    assert!(refused.message.contains("pid 4242"), "{refused:?}");
    assert!(fakes.snapfs.requests().is_empty());
    assert_eq!(fakes.upstream.request_count(), 0);
    assert_eq!(mounts(&fakes), 0);
    assert!(agent.deps().lifecycle.list().unwrap().is_empty());
    assert!(std::fs::read_dir(volume(&fakes).worktrees()).unwrap().next().is_none());
    assert_eq!(fakes.events.events().len(), events + 1);
    let last = fakes.events.events().pop().unwrap();
    assert_eq!((last.op.as_str(), last.outcome), (op::CONTROL_REQUEST, EventOutcome::Error));
    // The question was the snapfs mount point, for that process.
    let asked = format!("seen_by {}", fakes.config.run_layout().snap_mount().display());
    assert_eq!(fakes.mounter.calls().iter().filter(|call| **call == asked).count(), 1);

    // An answer that cannot be had is a refusal too.
    fakes.mounter.fail_next("seen_by");
    let unknown = agent.handle(&create_at("refs/heads/main", Some("out")), ALICE).unwrap_err();
    assert_eq!((unknown.kind, unknown.code.as_str()), (ErrorKind::Unavailable, "worktree.mount"));
    assert!(agent.deps().lifecycle.list().unwrap().is_empty());

    // A caller that sees the mounts is served as ever.
    let inside = worktree(&agent, "in");
    assert_eq!(inside.tier, Tier::Rootless);
    assert_eq!(mounts(&fakes), 1);

    // Fork: the same question, before the source is touched.
    let fork = Request::Fork(ForkRequest {
        source: WorktreeRef::Id(inside.id),
        branch: None,
        name: Some("fork-out".into()),
        link: None,
    });
    let calls = fakes.mounter.calls().len();
    assert_eq!(code_of(agent.handle(&fork, outside)), caller_outside);
    assert_eq!(fakes.mounter.calls().len(), calls + 1, "{:?}", &fakes.mounter.calls()[calls..]);
    assert_eq!(agent.deps().lifecycle.list().unwrap().len(), 1);
    // From inside the fork gets past the question (and stops at git,
    // which this test does not script).
    let (_, code) = code_of(agent.handle(&fork, ALICE));
    assert_ne!(code, "agent.caller_outside");

    // The other requests answer a caller outside: it may list, ask for
    // health and remove what is its own.
    assert!(matches!(
        agent.handle(&Request::List, outside).unwrap(),
        Reply::List { worktrees } if worktrees.len() == 1
    ));
    let health = Request::Health(WorktreeQuery { worktree: WorktreeRef::Id(inside.id) });
    assert!(agent.handle(&health, outside).is_ok());
    assert!(agent.handle(&remove(inside.id, false), outside).is_ok());
    drop(agent);
    fakes.clean();
}

/// A caller inside the agent's namespace with a private copy of the
/// mount table has the snapfs mount, which is older than its copy, and
/// never gets a mount made after it: the path of a new worktree is the
/// bare slot directory for it. The early question lets it pass; the
/// one about the worktree's own slot, asked once the overlay is
/// mounted, refuses it, and the creation or the fork is taken back.
#[test]
fn a_caller_with_a_private_copy_of_the_mount_table_is_handed_no_rootless_worktree() {
    let (agent, fakes) = agent("sight-copy");
    fakes.probe.set(check::OVERLAY, Tier::Privileged, StepResult::Unsupported("refused".into()));
    agent.recover().unwrap();
    assert_eq!(agent.tier(), TierState::Ready(Tier::Rootless));
    let root_tree = fakes.commit_trees(4);
    fakes.trees.refresh().unwrap();
    agent.set_pinned("refs/heads/main", commit(0xa1), root_tree);
    // The same user, in a process that copied the mount table before
    // any worktree was made.
    let copied = Peer { pid: 4343, ..ALICE };
    fakes.mounter.take_private_copy(copied.pid);
    let unseen = (ErrorKind::Unsupported, "worktree.unseen".to_owned());
    let calls = |fakes: &Fakes, name: &str| {
        fakes.mounter.calls().iter().filter(|call| call.starts_with(name)).count()
    };
    let asked = |fakes: &Fakes| -> Vec<String> {
        let calls = fakes.mounter.calls();
        calls.iter().filter_map(|call| call.strip_prefix("seen_by ")).map(str::to_owned).collect()
    };
    let slot =
        |number: u16| hr_common::Slot::new(number).unwrap().path(&fakes.config.node.slot_root);
    let text = |path: &std::path::Path| path.display().to_string();

    // Create: the overlay is mounted, the caller is asked for at its
    // slot, and everything is taken back. One event, the creation's.
    let events = fakes.events.events().len();
    let refused = agent.handle(&create_at("refs/heads/main", Some("copy")), copied).unwrap_err();
    assert_eq!((refused.kind, refused.code.clone()), unseen, "{refused:?}");
    assert!(refused.message.contains("pid 4343"), "{refused:?}");
    assert_eq!(
        asked(&fakes),
        [text(&fakes.config.run_layout().snap_mount()), text(&slot(0))],
        "the snapfs mount point before anything is made, then the slot"
    );
    assert_eq!((calls(&fakes, "mount "), calls(&fakes, "unmount ")), (1, 1));
    assert!(agent.deps().lifecycle.list().unwrap().is_empty());
    assert!(std::fs::read_dir(volume(&fakes).worktrees()).unwrap().next().is_none());
    assert_eq!(fakes.events.events().len(), events + 1);
    let last = fakes.events.events().pop().unwrap();
    assert_eq!((last.op.as_str(), last.outcome), (op::WORKTREE_CREATE, EventOutcome::Error));
    assert_eq!(last.error.unwrap().code, "worktree.unseen");

    // A caller the node's mounts reach is served, at the slot the
    // refusal gave back.
    let inside = worktree(&agent, "in");
    assert_eq!((inside.tier, inside.slot), (Tier::Rootless, hr_common::Slot::new(0)));

    // Fork: a copy of the mount table taken now has the source and
    // will not have the fork.
    fakes.git.rule(|args| {
        args.contains(&"HEAD^{commit}").then(|| hr_worktree::git::GitOutput {
            code: Some(0),
            stdout: format!("{}\n", commit(0xa1)).into_bytes(),
            stderr: Vec::new(),
        })
    });
    fakes.mounter.take_private_copy(copied.pid);
    let fork = |name: &str| {
        Request::Fork(ForkRequest {
            source: WorktreeRef::Id(inside.id),
            branch: None,
            name: Some(name.to_owned()),
            link: None,
        })
    };
    assert_eq!(code_of(agent.handle(&fork("fork-copy"), copied)), unseen);
    assert_eq!(asked(&fakes).last().unwrap(), &text(&slot(1)));
    assert_eq!(agent.deps().lifecycle.list().unwrap().len(), 1);
    assert_eq!(std::fs::read_dir(volume(&fakes).worktrees()).unwrap().count(), 1);
    // The same fork for the caller the mounts reach.
    let forked = created(agent.handle(&fork("fork-in"), ALICE).unwrap()).worktree;
    assert_eq!(forked.slot, hr_common::Slot::new(1));
    assert_eq!(agent.deps().lifecycle.list().unwrap().len(), 2);
    drop(agent);
    fakes.clean();
}

/// The privileged tier makes its mounts where the node's users are: the
/// agent asks nothing about the caller there.
#[test]
fn the_privileged_tier_does_not_ask_where_the_caller_is() {
    let (agent, fakes, _, _) = ready("sight-privileged");
    let elsewhere = Peer { pid: 4242, ..ALICE };
    fakes.mounter.set_blind(elsewhere.pid, true);
    let info = created(agent.handle(&create_at("refs/heads/main", Some("wt")), elsewhere).unwrap())
        .worktree;
    assert_eq!(info.tier, Tier::Privileged);
    assert!(!fakes.mounter.calls().iter().any(|call| call.starts_with("seen_by ")));
    drop(agent);
    fakes.clean();
}

#[test]
fn peer_credentials_decide_who_may_ask_what() {
    let (agent, fakes, _, _) = ready("permissions");
    let info = worktree(&agent, "alices");
    let not_permitted = (ErrorKind::Refused, "agent.not_permitted".to_owned());

    // Root-only requests.
    for request in [
        Request::Attach(AttachRequest { worktree: None }),
        Request::Detach,
        Request::Prefetch(PrefetchRequest {
            base: "refs/heads/main".into(),
            blobs: false,
            prewarm: false,
            template: false,
        }),
        Request::Shutdown,
    ] {
        assert_eq!(code_of(agent.handle(&request, ALICE)), not_permitted, "{request:?}");
    }
    assert!(!agent.is_shutting_down());

    // A worktree answers to its owner and to root, to nobody else.
    let by_id = || WorktreeRef::Id(info.id);
    let health = Request::Health(WorktreeQuery { worktree: by_id() });
    let fork = Request::Fork(ForkRequest { source: by_id(), branch: None, name: None, link: None });
    assert_eq!(code_of(agent.handle(&health, BOB)), not_permitted);
    assert_eq!(code_of(agent.handle(&fork, BOB)), not_permitted);
    assert_eq!(code_of(agent.handle(&remove(info.id, true), BOB)), not_permitted);
    let creation = Token::creation(info.id).encode();
    let refused = hook(&agent, info.id, &creation, BOB).unwrap_err();
    assert_eq!((refused.kind, refused.code.as_str()), (ErrorKind::Refused, "agent.not_permitted"));
    assert!(agent.handle(&health, ALICE).is_ok());
    assert!(agent.handle(&health, ROOT).is_ok());
    assert!(hook(&agent, info.id, &creation, ALICE).is_ok());
    assert!(hook(&agent, info.id, &creation, ROOT).is_ok());

    // A list shows a user's own worktrees, and root all of them.
    let bobs = created(agent.handle(&create_at("refs/heads/main", Some("bobs")), BOB).unwrap());
    assert_eq!(bobs.worktree.view.uid, 2000);
    let listed = |peer| match agent.handle(&Request::List, peer).unwrap() {
        Reply::List { worktrees } => {
            worktrees.into_iter().map(|worktree| worktree.name).collect::<Vec<_>>()
        }
        other => panic!("not a list: {other:?}"),
    };
    assert_eq!(listed(ALICE), ["alices"]);
    assert_eq!(listed(BOB), ["bobs"]);
    assert_eq!(listed(ROOT), ["alices", "bobs"]);

    // Root may remove anyone's.
    assert!(agent.handle(&remove(info.id, false), ROOT).is_ok());
    drop(agent);
    fakes.clean();
}

#[test]
fn a_create_at_a_live_commit_asks_neither_snapfs_nor_the_server() {
    let (agent, fakes, main, _) = ready("live");
    // By the pinned ref, by its short name and by the commit itself.
    for (base, name) in [("refs/heads/main", "one"), ("main", "two"), (&*main.to_string(), "three")]
    {
        let reply = created(agent.handle(&create_at(base, Some(name)), ALICE).unwrap());
        assert_eq!(reply.worktree.base, main);
        assert_eq!(reply.net_requests, 0);
        // Step 1, then the lifecycle's five.
        let steps: Vec<&str> = reply.steps.iter().map(|step| step.name.as_str()).collect();
        assert_eq!(
            steps,
            [step::REQUEST, step::UPPER, step::GITDIR, step::MOUNT, step::INDEX, step::REPLY]
        );
    }
    assert!(fakes.snapfs.requests().is_empty(), "{:?}", fakes.snapfs.requests());
    assert_eq!(fakes.upstream.request_count(), 0);
    assert_eq!(fakes.counters.get(Counter::CreateNetRequests), 0);
    assert_eq!(fakes.counters.get(Counter::CreateCount), 3);
    assert!(agent.creates_in_flight().is_empty());

    // One event per creation, and it carries the agent's step too.
    let events: Vec<_> =
        fakes.events.events().into_iter().filter(|event| event.op == op::WORKTREE_CREATE).collect();
    assert_eq!(events.len(), 3);
    for event in &events {
        assert_eq!(event.outcome, EventOutcome::Ok);
        assert_eq!(event.steps.first().map(|step| step.name.as_str()), Some(step::REQUEST));
        let sum: u64 = event.steps.iter().map(|step| step.dur_ns).sum();
        assert!(event.dur_ns >= sum, "{event:?}");
    }

    // The base of a record is live without a pinned ref: a commit that
    // no ref names any more keeps its short way while a worktree is on it.
    agent.clear_pinned("refs/heads/main");
    let again = created(agent.handle(&create_at(&main.to_string(), Some("four")), ALICE).unwrap());
    assert_eq!(again.net_requests, 0);
    assert!(fakes.snapfs.requests().is_empty());
    drop(agent);
    fakes.clean();
}

#[test]
fn a_create_at_another_commit_pins_refreshes_and_unpins() {
    let (agent, fakes) = agent("cold");
    agent.recover().unwrap();
    let other = commit(0xb2);
    // The server knows the commit; snapfs fetches its trees and commits
    // them through its own handle of the store. The agent's handle was
    // opened before and has not seen them.
    let root_tree = fakes.commit_trees(9);
    assert!(!fakes.trees.snapshot().contains(&root_tree));
    fakes.upstream.set_commit(other, root_tree);
    let snapshot =
        |pin| SnapfsReply::Snapshot { root_tree, net_requests: 1, trees_fetched: 3, pin };
    fakes.snapfs.then(snapshot(7));
    fakes.snapfs.then(SnapfsReply::Done);

    let reply = created(agent.handle(&create_at(&other.to_string(), Some("cold")), ALICE).unwrap());
    assert_eq!(reply.worktree.base, other);
    // One resolve and snapfs's one closure delta.
    assert_eq!(reply.net_requests, 2);
    assert_eq!(fakes.counters.get(Counter::CreateNetRequests), 2);
    assert_eq!(fakes.upstream.request_count(), 1);
    let steps: Vec<&str> = reply.steps.iter().map(|step| step.name.as_str()).collect();
    assert_eq!(steps[..2], [step::SNAPSHOT, step::REQUEST]);
    // The pin was taken with the root tree the server named and released
    // once the record existed.
    let requests = fakes.snapfs.requests();
    assert_eq!(requests.len(), 2, "{requests:?}");
    assert!(matches!(
        &requests[0],
        SnapfsRequest::EnsureSnapshot(ensure)
            if ensure.commit == other && ensure.root_tree == Some(root_tree) && ensure.view.uid == 1000
    ));
    assert_eq!(requests[1], SnapfsRequest::Unpin { pin: 7 });
    // The handle was refreshed: the create read the new trees.
    assert!(fakes.trees.snapshot().contains(&root_tree));
    let event =
        fakes.events.events().into_iter().find(|event| event.op == op::WORKTREE_CREATE).unwrap();
    assert_eq!(event.counters[Counter::CreateNetRequests.name()], 2);
    assert_eq!(event.steps[0].name, step::SNAPSHOT);

    // The commit is live now: the next create takes the short way.
    let second = created(agent.handle(&create_at(&other.to_string(), None), ALICE).unwrap());
    assert_eq!(second.net_requests, 0);
    assert_eq!(fakes.snapfs.requests().len(), 2);
    assert_eq!(fakes.upstream.request_count(), 1);

    // A ref this node has not pinned is the server's to resolve; when
    // it names a live commit, that one request is all: no snapshot call
    // and no pin.
    fakes.upstream.set_ref("refs/heads/topic", other, root_tree);
    let by_ref = created(agent.handle(&create_at("topic", None), ALICE).unwrap());
    assert_eq!((by_ref.worktree.base, by_ref.net_requests), (other, 1));
    assert_eq!(by_ref.steps[0].name, step::SNAPSHOT);
    assert_eq!(fakes.snapfs.requests().len(), 2);
    assert_eq!(fakes.upstream.request_count(), 2);
    assert!(agent.creates_in_flight().is_empty());
    drop(agent);
    fakes.clean();
}

#[test]
fn a_create_that_fails_after_the_pin_releases_it() {
    let (agent, fakes) = agent("cold-fail");
    agent.recover().unwrap();
    let root_tree = fakes.commit_trees(3);
    let unpins = |fakes: &Fakes| {
        fakes
            .snapfs
            .requests()
            .into_iter()
            .filter_map(|request| match request {
                SnapfsRequest::Unpin { pin } => Some(pin),
                _ => None,
            })
            .collect::<Vec<_>>()
    };

    // The lifecycle refuses (a name that is not one): unpinned.
    let first = commit(0xc1);
    fakes.upstream.set_commit(first, root_tree);
    fakes.snapfs.then(SnapfsReply::Snapshot {
        root_tree,
        net_requests: 0,
        trees_fetched: 0,
        pin: 1,
    });
    fakes.snapfs.then(SnapfsReply::Done);
    assert_eq!(
        code_of(agent.handle(&create_at(&first.to_string(), Some("not a name")), ALICE)),
        (ErrorKind::Invalid, "worktree.bad_name".to_owned())
    );
    assert_eq!(unpins(&fakes), [1]);
    assert!(agent.creates_in_flight().is_empty());
    // A failed create leaves no live commit behind: the next one asks
    // again.
    fakes.snapfs.then(SnapfsReply::Snapshot {
        root_tree,
        net_requests: 0,
        trees_fetched: 0,
        pin: 2,
    });
    fakes.snapfs.then(SnapfsReply::Done);
    assert!(agent.handle(&create_at(&first.to_string(), Some("fine")), ALICE).is_ok());
    assert_eq!(unpins(&fakes), [1, 2]);

    // snapfs names another root tree than the server: nothing is made,
    // and the pin goes back.
    let second = commit(0xc2);
    fakes.upstream.set_commit(second, root_tree);
    fakes.snapfs.then(SnapfsReply::Snapshot {
        root_tree: commit(0xff),
        net_requests: 0,
        trees_fetched: 0,
        pin: 3,
    });
    fakes.snapfs.then(SnapfsReply::Done);
    assert_eq!(
        code_of(agent.handle(&create_at(&second.to_string(), None), ALICE)),
        (ErrorKind::Corrupt, "agent.root_mismatch".to_owned())
    );
    assert_eq!(unpins(&fakes), [1, 2, 3]);

    // Refusals that never reach snapfs: nothing to release.
    let asked = fakes.snapfs.requests().len();
    assert_eq!(
        code_of(agent.handle(&create_at("refs/heads/nope", None), ALICE)),
        (ErrorKind::Missing, "agent.unknown_base".to_owned())
    );
    let pending = commit(0xc3);
    fakes.upstream.set_commit_state(pending, IngestState::Pending, "");
    assert_eq!(
        code_of(agent.handle(&create_at(&pending.to_string(), None), ALICE)),
        (ErrorKind::Unavailable, "agent.commit_pending".to_owned())
    );
    let refused = commit(0xc4);
    fakes.upstream.set_commit_state(refused, IngestState::Refused, "a submodule");
    assert_eq!(
        code_of(agent.handle(&create_at(&refused.to_string(), None), ALICE)),
        (ErrorKind::Refused, "agent.commit_refused".to_owned())
    );
    // snapfs is down: the create fails as unavailable, with its event.
    let down = commit(0xc5);
    fakes.upstream.set_commit(down, root_tree);
    assert_eq!(
        code_of(agent.handle(&create_at(&down.to_string(), None), ALICE)),
        (ErrorKind::Unavailable, "agent.snapfs".to_owned())
    );
    assert_eq!(fakes.snapfs.requests().len(), asked + 1);
    let failed = fakes
        .events
        .events()
        .into_iter()
        .rev()
        .find(|event| event.op == op::CONTROL_REQUEST)
        .unwrap();
    assert_eq!(failed.outcome, EventOutcome::Error);
    assert_eq!(failed.fields["request"], "create");
    drop(agent);
    fakes.clean();
}

#[test]
fn the_hook_is_answered_from_the_upper() {
    let (agent, fakes, _, _) = ready("hook");
    let info = worktree(&agent, "wt");
    let upper = volume(&fakes).upper(info.id);
    let creation = Token::creation(info.id).encode();
    fakes.git.on_call(|args| panic!("a clean answer runs no git: {args:?}"));

    // Honoured, nothing changed: the token moves on and no path is named.
    let answer = hook(&agent, info.id, &creation, ALICE).unwrap();
    let (first, paths) = parts(&answer);
    assert_eq!(paths, Vec::<String>::new(), "{:?}", last_hook_event(&fakes));
    assert_eq!(first.worktree, info.id);
    assert!(!first.stamp.is_repair() && !first.is_creation());
    let event = last_hook_event(&fakes);
    assert_eq!(event.fields["answer"], "empty");
    assert_eq!(event.worktree.as_deref(), Some(info.id.to_string().as_str()));
    assert_eq!(fakes.counters.get(Counter::HookAnswersEmpty), 1);

    // An edit: the file is named, with the token of the first answer and
    // with the creation token alike.
    std::fs::write(upper.join("src").join("x.txt"), b"edited").unwrap();
    for token in [first.encode(), creation] {
        let (_, paths) = parts(&hook(&agent, info.id, &token, ALICE).unwrap());
        assert!(paths.iter().any(|path| path == "src/x.txt"), "{paths:?}");
    }
    let event = last_hook_event(&fakes);
    assert_eq!(event.fields["answer"], "paths");
    assert_eq!(
        event.counters[Counter::HookAnswerPaths.name()],
        fakes.counters.get(Counter::HookAnswerPaths) / 2
    );
    assert!(fakes.counters.get(Counter::HookSeenAppended) >= 1);
    assert!(fakes.counters.get(Counter::HookWalkEntries) >= 3);

    // The file is deleted again: the seen set still names it.
    std::fs::remove_file(upper.join("src").join("x.txt")).unwrap();
    let (latest, paths) = parts(&hook(&agent, info.id, &first.encode(), ALICE).unwrap());
    assert!(paths.iter().any(|path| path == "src/x.txt"), "{paths:?}");

    // Not honoured: git's empty token after a failed hook, another
    // worktree's token, a token that is not ours. Each is `/` with a
    // repair token, and the event says why.
    let other = worktree(&agent, "other");
    for (token, why) in [
        (Vec::new(), "empty"),
        (Token::creation(other.id).encode().to_vec(), "other_worktree"),
        (b"builtin:0:1".to_vec(), "unparsable"),
        (Token::never_current(info.id).encode().to_vec(), "epoch_changed"),
    ] {
        let (repair, paths) = parts(&hook(&agent, info.id, &token, ALICE).unwrap());
        assert_eq!(paths, ["/"], "{why}");
        assert!(repair.stamp.is_repair());
        let event = last_hook_event(&fakes);
        assert_eq!(
            (event.fields["answer"].as_str(), event.fields["not_honoured"].as_str()),
            (Some("slash"), Some(why))
        );
    }
    assert_eq!(fakes.counters.get(Counter::HookAnswersSlash), 4);

    // A backward step of the clock ends the epoch: tokens from before
    // it are not honoured, and the path that was seen is kept.
    fakes.clock.step_realtime(-1_000_000_000);
    let (after_step, paths) = parts(&hook(&agent, info.id, &latest.encode(), ALICE).unwrap());
    assert_eq!(paths, ["/"]);
    assert_ne!(after_step.epoch, latest.epoch);
    let event = last_hook_event(&fakes);
    assert_eq!(event.fields["epoch_ended"], "ClockSteppedBack");
    let (_, paths) = parts(&hook(&agent, info.id, &after_step.encode(), ALICE).unwrap());
    assert!(paths.iter().any(|path| path == "src/x.txt"), "{paths:?}");

    // A template bake: the creation token goes back as it came, whatever
    // the upper holds, so that the baked index keeps it; any other token
    // gets no answer.
    {
        let _baking = agent.begin_bake(other.id);
        let other_creation = Token::creation(other.id).encode();
        let answer = hook(&agent, other.id, &other_creation, ALICE).unwrap();
        assert_eq!(answer[..Token::LEN], other_creation);
        assert_eq!(answer[Token::LEN..], [0]);
        assert_eq!(last_hook_event(&fakes).fields["bake"], true);
        assert_eq!(hook(&agent, other.id, b"", ALICE).unwrap_err().code, "agent.invalid");
        // Other worktrees are answered as ever.
        assert!(hook(&agent, info.id, &after_step.encode(), ALICE).is_ok());
    }
    let (moved_on, _) =
        parts(&hook(&agent, other.id, &Token::creation(other.id).encode(), ALICE).unwrap());
    assert!(!moved_on.is_creation());

    // Queries that cannot be answered fail, and git scans.
    let before = fakes.counters.get(Counter::HookErrors);
    let unknown: WorktreeId = "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap();
    assert_eq!(hook(&agent, unknown, &creation, ALICE).unwrap_err().code, "worktree.unknown");
    assert_eq!(
        agent.fsmonitor(b"not-an-id", HOOK_PROTOCOL_VERSION, &creation, ALICE).unwrap_err().code,
        "agent.invalid"
    );
    assert_eq!(
        agent.fsmonitor(&info.id.to_text(), 1, &creation, ALICE).unwrap_err().kind,
        ErrorKind::Invalid
    );
    assert_eq!(fakes.counters.get(Counter::HookErrors), before + 3);
    assert_eq!(last_hook_event(&fakes).outcome, EventOutcome::Error);
    // A worktree under removal answers no hook.
    fakes.git.on_call(|_| {});
    agent.claim_reaps();
    agent.handle(&remove(info.id, true), ALICE).unwrap();
    assert_eq!(hook(&agent, info.id, &creation, ALICE).unwrap_err().code, "worktree.wrong_state");
    drop(agent);
    fakes.clean();
}

#[test]
fn an_agent_that_cannot_read_overlay_attributes_answers_no_hook() {
    /// A probe whose every step passes and whose process lacks the
    /// capability to read `trusted.overlay.*`.
    struct Blind;
    impl crate::probe::ProbeSteps for Blind {
        fn kernel(&self) -> String {
            "blind".to_owned()
        }
        fn step(&self, _check: &'static str, _tier: Tier) -> StepResult {
            StepResult::Pass
        }
        fn attributes_readable(&self, tier: Tier) -> Result<(), String> {
            match tier {
                Tier::Privileged => Err("trusted.overlay.* needs CAP_SYS_ADMIN".to_owned()),
                Tier::Rootless => Ok(()),
            }
        }
    }
    let (first, fakes, _, _) = ready("blind");
    let info = worktree(&first, "wt");
    drop(first);
    let mut deps = fakes.restart().deps;
    deps.probe = Arc::new(Blind);
    let agent = Agent::new(deps);
    agent.recover().unwrap();
    // Reading an upper without its attributes would under-report a
    // redirected directory: the query fails instead, and git scans.
    let creation = Token::creation(info.id).encode();
    let refused = hook(&agent, info.id, &creation, ALICE).unwrap_err();
    assert_eq!(
        (refused.kind, refused.code.as_str()),
        (ErrorKind::Unsupported, "track.unsupported")
    );
    assert_eq!(fakes.counters.get(Counter::HookErrors), 1);
    // And doctor says why.
    let Reply::Doctor(report) = agent.handle(&Request::Doctor, ROOT).unwrap() else {
        panic!("not a doctor report");
    };
    let finding =
        report.findings.iter().find(|finding| finding.check == super::check::ATTRIBUTES).unwrap();
    assert_eq!(finding.severity, Severity::Failure);
    drop(agent);
    fakes.clean();
}

#[test]
fn new_unvouched_roots_cost_one_git_call_with_no_lock_held() {
    let (agent, fakes, _, _) = ready("roots");
    let agent = Arc::new(agent);
    let info = worktree(&agent, "wt");
    let upper = volume(&fakes).upper(info.id);
    // Two candidate roots, below a directory of the snapshot: a new name
    // in the worktree's root would make the answer `/` by itself.
    let modules = upper.join("src").join("node_modules");
    std::fs::create_dir_all(modules.join("left-pad")).unwrap();
    std::fs::write(modules.join("left-pad").join("index.js"), b"x").unwrap();
    let target = upper.join("src").join("deep").join("target");
    std::fs::create_dir_all(&target).unwrap();
    std::fs::write(target.join("out.o"), b"x").unwrap();

    // While "git" runs, the worktree's mutex is free and a second query
    // for the same worktree could take it.
    let calls = Arc::new(AtomicUsize::new(0));
    let unlocked = Arc::new(AtomicBool::new(true));
    {
        let (calls, unlocked) = (Arc::clone(&calls), Arc::clone(&unlocked));
        let agent = Arc::downgrade(&agent);
        let id = info.id;
        fakes.git.on_call(move |args| {
            calls.fetch_add(1, Ordering::SeqCst);
            assert!(args.windows(2).any(|pair| pair == NO_HOOK), "{args:?}");
            assert!(args.contains(&"check-ignore"), "{args:?}");
            let agent = agent.upgrade().unwrap();
            if agent.cell(id).try_lock().is_err() {
                unlocked.store(false, Ordering::SeqCst);
            }
        });
    }
    let before = fakes.git.script.calls().len();
    // Git ignores one root and not the other.
    fakes.git.script.then(0, b"src/node_modules\n", b"");
    let creation = Token::creation(info.id).encode();
    let (token, paths) = parts(&hook(&agent, info.id, &creation, ALICE).unwrap());
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    assert!(unlocked.load(Ordering::SeqCst), "git ran under the worktree's mutex");
    let asked = &fakes.git.script.calls()[before];
    assert_eq!(
        asked[..6],
        ["-c", "core.fsmonitor=false", "-c", "core.quotePath=false", "check-ignore", "--"]
    );
    assert_eq!(asked[6..], ["src/deep/target", "src/node_modules"]);
    assert_eq!(fakes.counters.get(Counter::HookIgnoreChecks), 1);
    assert_eq!(last_hook_event(&fakes).counters[Counter::HookIgnoreChecks.name()], 1);
    // The ignored root is named as a whole and never walked; the other
    // is walked like any directory.
    assert!(paths.iter().any(|path| path == "src/node_modules/"), "{paths:?}");
    assert!(!paths.iter().any(|path| path.starts_with("src/node_modules/left-pad")), "{paths:?}");
    assert!(paths.iter().any(|path| path == "src/deep/target/out.o"), "{paths:?}");

    // The verdicts are kept: the next query runs no git.
    hook(&agent, info.id, &token.encode(), ALICE).unwrap();
    assert_eq!(calls.load(Ordering::SeqCst), 1);

    // Git fails: the query fails, nothing is concluded, and git scans.
    std::fs::create_dir_all(upper.join("src").join("target")).unwrap();
    std::fs::write(upper.join("src").join("target").join("lib.a"), b"x").unwrap();
    fakes.git.script.then(128, b"", b"fatal: not a git repository\n");
    let failed = hook(&agent, info.id, &token.encode(), ALICE).unwrap_err();
    assert_eq!((failed.kind, failed.code.as_str()), (ErrorKind::Unavailable, "track.ignore"));
    // Output on stderr with exit 0 is a failure too.
    fakes.git.script.then(0, b"src/target\n", b"warning: something\n");
    assert!(hook(&agent, info.id, &token.encode(), ALICE).is_err());
    // Asked again and answered "not ignored": the root is walked.
    fakes.git.script.then(1, b"", b"");
    let (_, paths) = parts(&hook(&agent, info.id, &token.encode(), ALICE).unwrap());
    assert!(paths.iter().any(|path| path == "src/target/lib.a"), "{paths:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    assert_eq!(fakes.counters.get(Counter::HookIgnoreChecks), 4);

    // A root git cannot be asked about by name is not asked about: it
    // counts as not ignored and is walked.
    let odd = upper.join("src").join("a\"b").join("node_modules");
    std::fs::create_dir_all(&odd).unwrap();
    std::fs::write(odd.join("index.js"), b"x").unwrap();
    let (_, paths) = parts(&hook(&agent, info.id, &token.encode(), ALICE).unwrap());
    assert!(paths.iter().any(|path| path == "src/a\"b/node_modules/index.js"), "{paths:?}");
    assert_eq!(calls.load(Ordering::SeqCst), 4);
    fakes.git.on_call(|_| {});
    drop(agent);
    fakes.clean();
}

#[test]
fn a_hook_query_and_a_live_create_pass_a_full_slow_lane() {
    let (agent, fakes, _, _) = ready("lanes");
    let info = worktree(&agent, "wt");
    let far = Instant::now() + Duration::from_secs(60);
    let permits: Vec<_> = (0..SLOW_RUNNING).map(|_| agent.lane().enter(far).unwrap()).collect();
    agent.set_slow_wait(Duration::from_millis(30));

    // Slow requests wait out their bound and are refused.
    let overloaded = (ErrorKind::Unavailable, "agent.overloaded".to_owned());
    assert_eq!(code_of(agent.handle(&remove(info.id, false), ALICE)), overloaded);
    assert_eq!(code_of(agent.handle(&Request::Doctor, ALICE)), overloaded);
    let cold = commit(0xd0);
    fakes.upstream.set_commit(cold, commit(0xd1));
    assert_eq!(code_of(agent.handle(&create_at(&cold.to_string(), None), ALICE)), overloaded);
    assert_eq!(fakes.counters.get(Counter::AgentOverloaded), 3);
    // The cold create was refused before it asked anyone.
    assert_eq!(fakes.upstream.request_count(), 0);

    // What needs no permit is answered at once.
    let started = Instant::now();
    let creation = Token::creation(info.id).encode();
    assert!(hook(&agent, info.id, &creation, ALICE).is_ok());
    assert!(agent.handle(&create_at("refs/heads/main", Some("fast")), ALICE).is_ok());
    assert!(agent.handle(&Request::List, ALICE).is_ok());
    assert!(agent.handle(&Request::Hello, ALICE).is_ok());
    assert!(started.elapsed() < Duration::from_secs(10));

    // A permit that comes back lets the next slow request in.
    drop(permits);
    assert!(agent.handle(&remove(info.id, false), ALICE).is_ok());
    drop(agent);
    fakes.clean();
}

/// The calls of the fake mounter since `from`, as `(name, last path
/// component)`.
fn mount_calls(fakes: &Fakes, from: usize) -> Vec<(String, String)> {
    fakes.mounter.calls()[from..]
        .iter()
        .map(|call| {
            let (name, path) = call.split_once(' ').unwrap();
            (name.to_owned(), path.rsplit('/').next().unwrap().to_owned())
        })
        .collect()
}

#[test]
fn start_is_recovery_from_the_records() {
    let (agent, fakes, main, root_tree) = ready("recover");
    let stays = worktree(&agent, "stays");
    let removing = worktree(&agent, "removing");
    let parked = worktree(&agent, "parked");
    let condemned = worktree(&agent, "condemned");
    let slot = |info: &WorktreeInfo| info.path.clone().unwrap();
    let dir = |id: WorktreeId| volume(&fakes).worktree(id);
    let stays_token = {
        let creation = Token::creation(stays.id).encode();
        parts(&hook(&agent, stays.id, &creation, ALICE).unwrap()).0
    };

    // No reap worker and no connection thread: what is queued stays.
    agent.claim_reaps();
    // A removal that was answered and not reaped.
    agent.handle(&remove(removing.id, false), ALICE).unwrap();
    // A removal whose reap found late work: parked.
    agent.handle(&remove(parked.id, false), ALICE).unwrap();
    std::fs::write(dir(parked.id).join("upper").join("late.txt"), b"late").unwrap();
    let job = agent.next_reap(Duration::ZERO).unwrap();
    assert_eq!(job.id, removing.id);
    agent.queue_reap(job);
    // A forced removal of a busy worktree: condemned.
    fakes.mounter.set_busy(&slot(&condemned), true);
    let Reply::Removed(forced) = agent.handle(&remove(condemned.id, true), ALICE).unwrap() else {
        panic!("not a removal");
    };
    assert!(forced.condemned);
    assert_eq!(agent.reaps_queued(), 2);
    drop(agent);

    // The agent is restarted in the same boot: the kernel's mount table
    // is as it was.
    let from = fakes.mounter.calls().len();
    let agent = fakes.restart();
    agent.recover().unwrap();
    let calls = mount_calls(&fakes, from);
    // Both removals were finished before anything was mounted, and
    // nothing needed mounting: the one live worktree still is.
    assert!(!calls.iter().any(|(name, _)| name == "mount"), "{calls:?}");
    assert!(!dir(removing.id).exists());
    // By name: ids made in one millisecond by two processes have no
    // order between them.
    let records = |agent: &Agent| match agent.handle(&Request::List, ROOT).unwrap() {
        Reply::List { worktrees } => {
            let mut listed: Vec<(String, WorktreeState)> =
                worktrees.into_iter().map(|worktree| (worktree.name, worktree.state)).collect();
            listed.sort_by(|a, b| a.0.cmp(&b.0));
            listed
        }
        other => panic!("not a list: {other:?}"),
    };
    assert_eq!(
        records(&agent),
        [
            ("condemned".to_owned(), WorktreeState::Condemned),
            ("parked".to_owned(), WorktreeState::Parked),
            ("stays".to_owned(), WorktreeState::Live),
        ]
    );
    // An agent restart keeps every epoch: the token from before is
    // honoured.
    let (_, paths) = parts(&hook(&agent, stays.id, &stays_token.encode(), ALICE).unwrap());
    assert_eq!(paths, Vec::<String>::new());
    // The base of a live record is a live commit again, with no pinned
    // ref set in this process.
    assert!(agent.pinned().is_empty());
    let more = created(agent.handle(&create_at(&main.to_string(), Some("more")), ALICE).unwrap());
    assert_eq!(more.net_requests, 0);
    assert!(fakes.snapfs.requests().is_empty());
    // Recovery is idempotent.
    let from = fakes.mounter.calls().len();
    agent.recover().unwrap();
    assert!(
        !mount_calls(&fakes, from).iter().any(|(name, _)| name == "mount" || name == "unmount")
    );
    drop(agent);

    // A reboot: every mount is gone, the boot id is new.
    fakes.mounter.reboot();
    fakes.clock.reboot();
    std::fs::remove_file(fakes.config.run_layout().attach_instance()).unwrap();
    let from = fakes.mounter.calls().len();
    let agent = fakes.restart();
    agent.recover().unwrap();
    let calls = mount_calls(&fakes, from);
    let mut mounted: Vec<&str> =
        calls.iter().filter(|(name, _)| name == "mount").map(|(_, path)| path.as_str()).collect();
    mounted.sort_unstable();
    // The live records are mounted again, each at its slot; the parked
    // and the condemned one are not, and the condemned one is deleted.
    assert_eq!(mounted, ["s000", "s001"], "{calls:?}");
    assert!(!dir(condemned.id).exists());
    assert_eq!(
        records(&agent),
        [
            ("more".to_owned(), WorktreeState::Live),
            ("parked".to_owned(), WorktreeState::Parked),
            ("stays".to_owned(), WorktreeState::Live),
        ]
    );
    // A new boot ends every epoch: the old token gets `/`.
    let (repair, paths) = parts(&hook(&agent, stays.id, &stays_token.encode(), ALICE).unwrap());
    assert_eq!(paths, ["/"]);
    assert_ne!(repair.epoch, stays_token.epoch);

    // The parked worktree comes back by its id, with its late work.
    let Reply::Attached(attached) = agent
        .handle(
            &Request::Attach(AttachRequest { worktree: Some(WorktreeRef::Id(parked.id)) }),
            ROOT,
        )
        .unwrap()
    else {
        panic!("not an attach reply");
    };
    assert_eq!(attached.attached.len(), 1, "{attached:?}");
    assert!(attached.refused.is_empty());
    assert!(dir(parked.id).join("upper").join("late.txt").exists());

    // Detach unmounts everything and ends every epoch once more.
    let Reply::Detached { unmounted, busy } = agent.handle(&Request::Detach, ROOT).unwrap() else {
        panic!("not a detach reply");
    };
    assert_eq!((unmounted, busy.len()), (3, 0));
    assert!(fakes.mounter.mounted(&slot(&stays)).unwrap().is_none());
    let _ = root_tree;
    drop(agent);
    fakes.clean();
}

#[test]
fn recovery_resumes_a_reap_before_it_attaches() {
    let (agent, fakes, _, _) = ready("reap-first");
    let gone = worktree(&agent, "gone");
    let kept = worktree(&agent, "kept");
    agent.claim_reaps();
    agent.handle(&remove(gone.id, false), ALICE).unwrap();
    drop(agent);
    // The mounts of the live worktree are lost with the session; the
    // hold of the removal is still there.
    let hold = fakes.config.run_layout().hold(gone.id);
    assert!(fakes.mounter.mounted(&hold).unwrap().is_some());
    fakes.mounter.unmount(&kept.path.clone().unwrap()).unwrap();

    let from = fakes.mounter.calls().len();
    let agent = fakes.restart();
    agent.recover().unwrap();
    let calls = mount_calls(&fakes, from);
    let position =
        |name: &str, path: &str| calls.iter().position(|(call, at)| call == name && at == path);
    let reaped = position("unmount", &gone.id.to_string()).expect("the hold was not released");
    let attached = position("mount", "s001").expect("the live record was not mounted");
    assert!(reaped < attached, "{calls:?}");
    assert!(fakes.mounter.mounted(&hold).unwrap().is_none());
    assert_eq!(agent.reaps_queued(), 0);
    drop(agent);
    fakes.clean();
}

/// The writer half of the two-process test below: a process of its own
/// that opens the store for writing, commits one tree and leaves. Does
/// nothing unless that test started it.
#[test]
fn writer_process_of_the_refresh_test() {
    let Some(store) = std::env::var_os("HR_P7_REFRESH_STORE") else { return };
    let byte: u8 = std::env::var("HR_P7_REFRESH_SALT").unwrap().parse().unwrap();
    let writer = TreeStore::open(std::path::Path::new(&store)).unwrap();
    let mut batch = writer.batch().unwrap();
    let entry =
        hr_core::TreeEntryRef::new(b"file", hr_core::Mode::Regular, commit(byte), 1, None).unwrap();
    let mut builder = hr_store::RecordBuilder::new();
    builder.push(&entry).unwrap();
    let bytes = builder.finish(&Oid::ZERO).unwrap().to_vec();
    let oid = hr_store::TreeView::parse(&bytes).unwrap().git_tree_oid().unwrap();
    batch.add_entries(&oid, std::iter::once(entry)).unwrap();
    batch.commit().unwrap();
    std::fs::write(std::env::var_os("HR_P7_REFRESH_OUT").unwrap(), oid.to_string()).unwrap();
}

#[test]
fn a_refreshed_handle_sees_a_run_another_process_committed() {
    let (agent, fakes) = agent("two-process");
    let store = fakes.config.node_layout().trees();
    let out = fakes.dir.join("committed");
    // The agent's handle is open; another process commits two runs.
    let commit_in_another_process = |salt: u8| {
        let output = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "agent::tests::writer_process_of_the_refresh_test"])
            .env("HR_P7_REFRESH_STORE", &store)
            .env("HR_P7_REFRESH_SALT", salt.to_string())
            .env("HR_P7_REFRESH_OUT", &out)
            .output()
            .unwrap();
        assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
        std::fs::read_to_string(&out).unwrap().parse::<Oid>().unwrap()
    };
    let handle = &agent.deps().lifecycle.deps().trees;
    let first = commit_in_another_process(1);
    assert!(!handle.snapshot().contains(&first), "a handle sees new runs only after a refresh");
    handle.refresh().unwrap();
    assert!(handle.snapshot().contains(&first));
    // And again: a refresh is not a one-time thing.
    let second = commit_in_another_process(2);
    assert!(!handle.snapshot().contains(&second));
    handle.refresh().unwrap();
    assert!(handle.snapshot().contains(&first) && handle.snapshot().contains(&second));
    drop(agent);
    fakes.clean();
}

#[test]
fn the_lifecycle_sink_prefixes_only_the_creation_of_its_thread() {
    let memory = Arc::new(hr_api::event::MemorySink::default());
    let sink = lifecycle_events(memory.clone());
    let plain = hr_api::Event::ok(PROCESS, op::WORKTREE_CREATE, 1, 100);
    sink.emit(&plain);
    {
        let _prefix = PrefixGuard::set(CreatePrefix {
            steps: vec![Step { name: step::REQUEST.to_owned(), dur_ns: 40 }],
            net_requests: 2,
        });
        sink.emit(&plain);
        // Another operation of the same thread is left alone.
        sink.emit(&hr_api::Event::ok(PROCESS, op::WORKTREE_REMOVE, 1, 100));
        // Another thread's creation is not this one's.
        let other = Arc::clone(&sink);
        let event = plain.clone();
        std::thread::spawn(move || other.emit(&event)).join().unwrap();
    }
    sink.emit(&plain);
    let events = memory.events();
    let durations: Vec<u64> = events.iter().map(|event| event.dur_ns).collect();
    assert_eq!(durations, [100, 140, 100, 100, 100]);
    assert_eq!(events[1].steps[0].name, step::REQUEST);
    assert_eq!(events[1].counters[Counter::CreateNetRequests.name()], 2);
    assert!(events[0].steps.is_empty() && events[4].steps.is_empty());
    let _ = hr_common::ManualClock::new(0, 0).realtime_ns();
}

#[test]
fn the_socket_serves_calls_and_hooks_for_the_peer_the_kernel_names() {
    use std::os::unix::fs::{MetadataExt, PermissionsExt};

    use hr_api::control::AgentClient;
    use hr_common::frame::{FsmonitorQuery, hook_query};

    // A short name: a socket path has little room.
    let (agent, fakes, _, _) = ready("sock");
    let agent = Arc::new(agent);
    let socket = fakes.config.run_layout().agent_socket();
    // A socket file a dead agent left is replaced.
    drop(crate::socket::bind(&agent).unwrap());
    assert!(socket.exists());
    let listener = crate::socket::bind(&agent).unwrap();
    assert_eq!(std::fs::metadata(&socket).unwrap().permissions().mode() & 0o777, 0o666);
    let serving = {
        let agent = Arc::clone(&agent);
        std::thread::spawn(move || crate::socket::serve(&agent, &listener))
    };
    let me = std::fs::metadata(&fakes.dir).unwrap();
    let bound = Some(Duration::from_secs(20));

    // A call: the worktree belongs to the uid the kernel reports for
    // this process, which no request field could have named.
    let mut client = AgentClient::connect(&socket, bound).unwrap();
    assert!(matches!(client.call(&Request::Hello).unwrap(), Reply::Hello(_)));
    let made = created(client.call(&create_at("refs/heads/main", Some("mine"))).unwrap());
    assert_eq!((made.worktree.view.uid, made.worktree.view.gid), (me.uid(), me.gid()));

    // A hook query on a connection of its own, as the hook makes it.
    let id = made.worktree.id.to_text();
    let creation = Token::creation(made.worktree.id).encode();
    let query =
        FsmonitorQuery { worktree: &id, hook_version: HOOK_PROTOCOL_VERSION, token: &creation };
    let mut answer = Vec::new();
    hook_query(&socket, &query, &mut answer).unwrap();
    let (token, paths) = parts(&answer);
    assert_eq!((token.worktree, paths.len()), (made.worktree.id, 0));
    // A query the agent cannot answer is an error frame: the hook exits
    // non-zero.
    let unknown = FsmonitorQuery { worktree: b"01ARZ3NDEKTSV4RRFFQ69G5FAV", ..query };
    let refused = hook_query(&socket, &unknown, &mut Vec::new()).unwrap_err();
    assert!(
        matches!(&refused, hr_common::frame::FrameError::Remote(info) if info.code == "worktree.unknown"),
        "{refused:?}"
    );

    // A body that is not a request is refused and the connection stays
    // usable.
    {
        use std::os::unix::net::UnixStream;

        use hr_common::frame::{FrameKind, decode_error, read_frame, write_frame};
        let mut raw = UnixStream::connect(&socket).unwrap();
        raw.set_read_timeout(bound).unwrap();
        let mut payload = Vec::new();
        for (kind, body) in [
            (FrameKind::Call, &b"{\"op\":\"frobnicate\"}"[..]),
            (FrameKind::Result, &b"{}"[..]),
            (FrameKind::FsmonitorQuery, &b"short"[..]),
        ] {
            write_frame(&mut raw, kind, body).unwrap();
            assert_eq!(read_frame(&mut raw, &mut payload).unwrap(), Some(FrameKind::Error));
            let error = decode_error(&payload).unwrap();
            assert_eq!((error.kind, error.code.as_str()), (ErrorKind::Invalid, "control.request"));
        }
        write_frame(&mut raw, FrameKind::Call, br#"{"op":"list"}"#).unwrap();
        assert_eq!(read_frame(&mut raw, &mut payload).unwrap(), Some(FrameKind::Result));
    }

    // A removal is answered at the unmount; the thread that answered it
    // finishes it afterwards, with no reap worker.
    let removed = client.call(&remove(made.worktree.id, false)).unwrap();
    assert!(matches!(removed, Reply::Removed(_)));
    let dir = volume(&fakes).worktree(made.worktree.id);
    let deadline = Instant::now() + Duration::from_secs(20);
    while dir.exists() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!dir.exists(), "the removal was not finished");

    // Shutdown: root's to ask. The accept loop ends and `serve` returns.
    match client.call(&Request::Shutdown) {
        Ok(Reply::Done) => assert_eq!(me.uid(), 0),
        Ok(other) => panic!("not a shutdown reply: {other:?}"),
        Err(_) => {
            assert_ne!(me.uid(), 0);
            agent.shut_down();
            crate::socket::wake(&socket);
        }
    }
    serving.join().unwrap().unwrap();
    drop(client);
    drop(agent);
    fakes.clean();
}
