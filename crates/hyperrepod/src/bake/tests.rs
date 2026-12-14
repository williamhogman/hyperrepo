//! Template bakes over fakes: scripted git stands in for the status,
//! and the test adds the untracked cache where stock git would.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::time::Duration;

use hr_api::control::{CreateRequest, Reply, Request};
use hr_api::event::Outcome;
use hr_common::error::Classify;
use hr_common::frame::HOOK_PROTOCOL_VERSION;
use hr_common::{Tier, Token};
use hr_worktree::git::{GitOutput, NO_HOOK};

use super::*;
use crate::agent::Peer;
use crate::agent::testing::{Fakes, add_untracked_caches, commit, recovered};
use crate::refs::owner_view;

const ALICE: Peer = Peer { uid: 1000, gid: 1000, pid: 11 };

fn snapshot_of(agent: &Agent, commit: Oid) -> SnapshotId {
    SnapshotId { view: owner_view(agent), commit }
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

fn bake_events(fakes: &Fakes) -> Vec<hr_api::Event> {
    fakes.events.events().into_iter().filter(|event| event.op == op::TEMPLATE_BAKE).collect()
}

#[test]
fn a_bake_stores_the_index_git_wrote_and_removes_its_worktree() {
    let (agent, fakes, root_tree) = recovered("bake-ok", |_| {});
    let agent = Arc::new(agent);
    let main = commit(0xa1);
    agent.set_pinned("refs/heads/main", main, root_tree);
    // While git runs its status, the hook of the template worktree is
    // answered with the creation token and no path.
    let answered = Arc::new(AtomicBool::new(false));
    {
        let (weak, answered) = (Arc::downgrade(&agent), Arc::clone(&answered));
        let volume = fakes.config.volume.path.clone();
        fakes.git.on_call(move |args| {
            if !args.contains(&"status") {
                return;
            }
            let agent = weak.upgrade().unwrap();
            let records = agent.deps().lifecycle.list().unwrap();
            assert_eq!(records.len(), 1);
            let id = records[0].id;
            let creation = Token::creation(id).encode();
            let answer =
                agent.fsmonitor(&id.to_text(), HOOK_PROTOCOL_VERSION, &creation, ALICE).unwrap();
            let mut expected = creation.to_vec();
            expected.push(0);
            answered.store(answer == expected, Ordering::SeqCst);
            add_untracked_caches(&volume);
        });
    }

    assert!(bake(&agent, &snapshot_of(&agent, main), &root_tree).unwrap());
    assert!(answered.load(Ordering::SeqCst));
    // One status, as the worktree's user would run it: the hook on,
    // optional locks on.
    let statuses = fakes.git.calls_of("status");
    assert_eq!(statuses, [["status".to_owned(), "--porcelain=v2".to_owned()]]);
    assert!(!statuses[0].windows(2).any(|pair| pair == NO_HOOK));
    let template = template_of(&agent, main).unwrap();
    assert!(template.has_untracked_cache());
    // The template worktree is gone: record, directory and mount.
    assert!(agent.deps().lifecycle.list().unwrap().is_empty());
    let volume = hr_common::VolumeLayout::of_volume(&fakes.config.volume.path);
    assert_eq!(std::fs::read_dir(volume.worktrees()).unwrap().count(), 0);
    assert_eq!(agent.reaps_queued(), 0);
    assert_eq!(fakes.counters.get(Counter::TemplateBakes), 1);
    let events = bake_events(&fakes);
    assert_eq!(events.len(), 1);
    let steps: Vec<&str> = events[0].steps.iter().map(|step| step.name.as_str()).collect();
    assert_eq!(steps, [step::CREATE, step::STATUS, step::STORE, step::REMOVE]);
    assert_eq!(events[0].commit, Some(main.to_string()));

    // It exists: nothing is baked twice.
    assert!(!bake(&agent, &snapshot_of(&agent, main), &root_tree).unwrap());
    assert_eq!(fakes.git.calls_of("status").len(), 1);
    assert_eq!(bake_events(&fakes).len(), 1);

    // A worktree at the commit gets it, patched for its own slot and id.
    let create = Request::Create(CreateRequest {
        base: "main".to_owned(),
        branch: None,
        name: None,
        link: None,
    });
    let Reply::Created(created) = agent.handle(&create, ALICE).unwrap() else {
        panic!("not a creation");
    };
    assert!(created.template_hit);
    let index = std::fs::read(gitdir::index_path(&volume.gitdir(created.worktree.id))).unwrap();
    let token = Token::creation(created.worktree.id).encode();
    assert!(index.windows(token.len()).any(|window| window == token));
    fakes.clean();
}

#[test]
fn a_template_worktree_is_the_agents_own_and_no_user_sees_or_removes_it() {
    const ROOT: Peer = Peer { uid: 0, gid: 0, pid: 1 };
    let (agent, fakes, root_tree) = recovered("bake-own", |_| {});
    let agent = Arc::new(agent);
    let main = commit(0xa3);
    agent.set_pinned("refs/heads/main", main, root_tree);
    // What a user and root are told while the bake's status runs.
    let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
    {
        let (weak, seen) = (Arc::downgrade(&agent), Arc::clone(&seen));
        let volume = fakes.config.volume.path.clone();
        fakes.git.on_call(move |args| {
            if !args.contains(&"status") {
                return;
            }
            let agent = weak.upgrade().unwrap();
            let record = agent.deps().lifecycle.list().unwrap().remove(0);
            let listed = |peer: Peer| match agent.handle(&Request::List, peer) {
                Ok(Reply::List { worktrees }) => {
                    worktrees.into_iter().map(|worktree| worktree.name).collect::<Vec<_>>()
                }
                other => panic!("not a list: {other:?}"),
            };
            let by_user = listed(ALICE);
            let by_root = listed(ROOT);
            let remove = Request::Remove(hr_api::control::RemoveRequest {
                worktree: hr_api::control::WorktreeRef::Id(record.id),
                force: true,
            });
            let refused = agent.handle(&remove, ALICE).unwrap_err();
            let fork = Request::Fork(hr_api::control::ForkRequest {
                source: hr_api::control::WorktreeRef::Id(record.id),
                branch: None,
                name: None,
                link: None,
            });
            let fork_refused = agent.handle(&fork, ALICE).unwrap_err();
            seen.lock().unwrap().push((
                is_template(&record),
                by_user,
                by_root,
                refused.code,
                fork_refused.code,
            ));
            add_untracked_caches(&volume);
        });
    }
    assert!(bake(&agent, &snapshot_of(&agent, main), &root_tree).unwrap());
    let seen = seen.lock().unwrap().clone();
    assert_eq!(seen.len(), 1);
    let (template, by_user, by_root, refused, fork_refused) = &seen[0];
    assert!(*template);
    assert!(by_user.is_empty(), "a user was shown {by_user:?}");
    assert_eq!(by_root.len(), 1);
    assert!(by_root[0].starts_with(TEMPLATE_NAME_PREFIX), "{by_root:?}");
    assert_eq!(refused, "agent.not_permitted");
    assert_eq!(fork_refused, "agent.not_permitted");
    // The refused removal did not fail the bake.
    assert_eq!(fakes.counters.get(Counter::TemplateBakeFailures), 0);
    assert!(template_of(&agent, main).is_some());

    // The name is the agent's own: no request may take it.
    let reserved = format!("{TEMPLATE_NAME_PREFIX}mine");
    let create = |name: Option<String>| {
        Request::Create(CreateRequest { base: "main".to_owned(), branch: None, name, link: None })
    };
    let Reply::Created(mine) = agent.handle(&create(None), ALICE).unwrap() else {
        panic!("not a creation");
    };
    let fork = Request::Fork(hr_api::control::ForkRequest {
        source: hr_api::control::WorktreeRef::Id(mine.worktree.id),
        branch: None,
        name: Some(reserved.clone()),
        link: None,
    });
    for request in [create(Some(reserved)), fork] {
        let error = agent.handle(&request, ALICE).unwrap_err();
        assert_eq!(error.kind, hr_common::error::ErrorKind::Invalid, "{error:?}");
    }
    assert_eq!(agent.deps().lifecycle.list().unwrap().len(), 1);
    fakes.clean();
}

#[test]
fn a_status_that_says_anything_fails_the_bake_and_leaves_no_template() {
    let (agent, fakes, root_tree) = recovered("bake-fails", |_| {});
    let main = commit(0xa2);
    agent.set_pinned("refs/heads/main", main, root_tree);
    let snapshot = snapshot_of(&agent, main);
    let outputs: [(i32, &[u8], &[u8]); 3] = [
        // A path git calls changed.
        (0, b"1 .M N... 100644 100644 100644 a b README.md\n", b""),
        // Git reports a failed lstat on stderr and exits 0.
        (0, b"", b"error: cannot stat 'src/x.txt': Input/output error\n"),
        // Git failed.
        (128, b"", b"fatal: not a git repository\n"),
    ];
    for (round, (code, stdout, stderr)) in (1..).zip(outputs) {
        fakes.git.clear_rules();
        fakes.git.rule(move |args| {
            args.contains(&"status").then(|| GitOutput {
                code: Some(code),
                stdout: stdout.to_vec(),
                stderr: stderr.to_vec(),
            })
        });
        let error = bake(&agent, &snapshot, &root_tree).unwrap_err();
        assert_eq!(error.code(), "agent.bake_failed", "{error}");
        assert!(template_of(&agent, main).is_none());
        // The template worktree is removed also when the bake failed.
        assert!(agent.deps().lifecycle.list().unwrap().is_empty());
        assert_eq!(fakes.counters.get(Counter::TemplateBakeFailures), round);
        let last = bake_events(&fakes).pop().unwrap();
        assert_eq!(last.outcome, Outcome::Error);
    }
    // An index git did not add an untracked cache to is no template.
    fakes.git.clear_rules();
    let error = bake(&agent, &snapshot, &root_tree).unwrap_err();
    assert_eq!(error.code(), "worktree.index", "{error}");
    assert!(template_of(&agent, main).is_none());
    assert!(agent.deps().lifecycle.list().unwrap().is_empty());
    assert_eq!(fakes.counters.get(Counter::TemplateBakes), 0);

    // Without a tier nothing is created, and so nothing is baked.
    let (cold, cold_fakes) = crate::agent::testing::agent("bake-no-tier");
    cold_fakes.probe.set(
        crate::probe::check::SESSION,
        Tier::Privileged,
        crate::probe::StepResult::Unavailable("snapfs does not answer".to_owned()),
    );
    cold.recover().unwrap();
    let error = bake(&cold, &snapshot_of(&cold, main), &root_tree).unwrap_err();
    assert_eq!(error.code(), "agent.tier_unavailable");
    drop(agent);
    drop(cold);
    fakes.clean();
    cold_fakes.clean();
}

#[test]
fn one_bake_runs_at_a_time_and_a_snapshot_is_baked_once() {
    let (agent, fakes, root_tree) = recovered("bake-gate", |_| {});
    let commits = [commit(0xb1), commit(0xb2), commit(0xb3)];
    for (at, commit) in commits.iter().enumerate() {
        agent.set_pinned(&format!("refs/heads/pinned-{at}"), *commit, root_tree);
    }
    let running = Arc::new(AtomicU32::new(0));
    let overlapped = Arc::new(AtomicBool::new(false));
    {
        let (running, overlapped) = (Arc::clone(&running), Arc::clone(&overlapped));
        let volume = fakes.config.volume.path.clone();
        fakes.git.on_call(move |args| {
            if args.contains(&"status") {
                if running.fetch_add(1, Ordering::SeqCst) != 0 {
                    overlapped.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(20));
                add_untracked_caches(&volume);
                running.fetch_sub(1, Ordering::SeqCst);
            }
        });
    }
    // Two bakers per commit.
    let baked = AtomicU32::new(0);
    std::thread::scope(|scope| {
        for commit in commits.iter().chain(commits.iter()) {
            let (agent, baked) = (&agent, &baked);
            scope.spawn(move || {
                if bake(agent, &snapshot_of(agent, *commit), &root_tree).unwrap() {
                    baked.fetch_add(1, Ordering::SeqCst);
                }
            });
        }
    });
    assert!(!overlapped.load(Ordering::SeqCst), "two bakes ran at once");
    assert_eq!(baked.load(Ordering::SeqCst), 3);
    assert_eq!(fakes.git.calls_of("status").len(), 3);
    for commit in commits {
        assert!(template_of(&agent, commit).is_some());
    }
    assert!(agent.deps().lifecycle.list().unwrap().is_empty());
    drop(agent);
    fakes.clean();
}

#[test]
fn nothing_is_baked_on_a_volume_that_was_detached() {
    const ROOT: Peer = Peer { uid: 0, gid: 0, pid: 1 };
    let (agent, fakes, root_tree) = recovered("bake-detached", |_| {});
    fakes.bake_with_scripted_git();
    let (main, next) = (commit(0xd1), commit(0xd2));
    agent.set_pinned("refs/heads/main", main, root_tree);
    let mounts = |fakes: &Fakes| fakes.mounter.calls().len();

    // `hr detach` with nothing busy: the volume is its owner's to
    // unmount. A bake would mount a worktree there: it is refused
    // before it makes anything, and it is not counted as a failed bake.
    assert!(!agent.is_detached());
    assert!(matches!(agent.handle(&Request::Detach, ROOT), Ok(Reply::Detached { .. })));
    assert!(agent.is_detached());
    let before = mounts(&fakes);
    let refused = bake(&agent, &snapshot_of(&agent, main), &root_tree).unwrap_err();
    assert_eq!(refused.code(), "agent.detached");
    assert_eq!(mounts(&fakes), before);
    assert!(template_of(&agent, main).is_none());
    assert!(bake_events(&fakes).is_empty());
    assert_eq!(fakes.counters.get(Counter::TemplateBakeFailures), 0);

    // An attach uses the volume again, and so does a create.
    let attach = Request::Attach(hr_api::control::AttachRequest { worktree: None });
    assert!(agent.handle(&attach, ROOT).is_ok());
    assert!(!agent.is_detached());
    assert!(bake(&agent, &snapshot_of(&agent, main), &root_tree).unwrap());
    assert!(agent.handle(&Request::Detach, ROOT).is_ok());
    assert!(agent.is_detached());
    agent.set_pinned("refs/heads/main", next, root_tree);
    let create = Request::Create(CreateRequest {
        base: "main".to_owned(),
        branch: None,
        name: None,
        link: None,
    });
    assert!(agent.handle(&create, ALICE).is_ok());
    assert!(!agent.is_detached());
    assert!(bake(&agent, &snapshot_of(&agent, next), &root_tree).unwrap());
    drop(agent);
    fakes.clean();
}

#[test]
fn a_bake_that_was_cut_short_is_undone_at_the_next_start() {
    let (agent, fakes, root_tree) = recovered("bake-leftover", |_| {});
    let main = commit(0xc1);
    agent.set_pinned("refs/heads/main", main, root_tree);
    let lifecycle = &agent.deps().lifecycle;
    let spec = CreateSpec {
        tier: Tier::Privileged,
        snapshot: snapshot_of(&agent, main),
        root_tree,
        branch: None,
        name: None,
        link: None,
    };
    // A worktree of a user, and a template worktree whose bake the
    // agent did not live to end.
    let kept = lifecycle.create(&spec).unwrap().record.id;
    let leftover = lifecycle.create(&spec).unwrap().record.id;
    std::fs::write(mark_path(&agent, leftover), b"").unwrap();
    drop(agent);

    let agent = fakes.restart();
    agent.recover().unwrap();
    assert_eq!(agent.deps().lifecycle.list().unwrap().len(), 2);
    assert_eq!(discard_leftovers(&agent).unwrap(), 1);
    let left: Vec<_> =
        agent.deps().lifecycle.list().unwrap().iter().map(|record| record.id).collect();
    assert_eq!(left, [kept]);
    let volume = hr_common::VolumeLayout::of_volume(&fakes.config.volume.path);
    assert!(!volume.worktree(leftover).exists());
    assert_eq!(discard_leftovers(&agent).unwrap(), 0);

    // One that lost its mark is known by its name.
    let named = CreateSpec { name: Some(template_name(&spec.snapshot)), ..spec };
    let unmarked = agent.deps().lifecycle.create(&named).unwrap().record.id;
    assert_eq!(discard_leftovers(&agent).unwrap(), 1);
    assert!(!volume.worktree(unmarked).exists());
    drop(agent);
    fakes.clean();
}
