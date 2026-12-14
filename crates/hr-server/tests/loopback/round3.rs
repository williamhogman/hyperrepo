//! From the review of 2026-11-22, round 3: what a stopped git leaves in
//! the mirror and on the machine, a call behind a fetch that failed, the
//! name of a segment stream, the git ingest asks, zeros behind the lease
//! table, and two statements that had no test.

use std::path::Path;
use std::time::{Duration, Instant};

use hr_api::event::op;
use hr_core::{ContentId, Oid};
use hr_proto::v1::{IngestState, ResolveRefRequest, SegmentMode};
use hr_server::lease::Leases;
use hr_server::mirror::Mirror;
use hr_server::server::ServerOptions;
use tonic::Code;

use crate::bounds::Silent;
use crate::calls::noise;
use crate::closure::sha256_hex;
use crate::support::{GIT_ATTR_SLOW, Objects, REPOSITORY, Rig, decode_frames, oid_of, versioned};

/// The files below `dir` whose names end in `.lock`: what git holds
/// while it writes a ref, and what a git that was killed leaves.
fn lock_files(dir: &Path) -> Vec<std::path::PathBuf> {
    let mut found = Vec::new();
    let mut open = vec![dir.to_path_buf()];
    while let Some(dir) = open.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else { continue };
        for entry in entries.flatten() {
            let path = entry.path();
            if entry.file_type().is_ok_and(|kind| kind.is_dir()) {
                open.push(path);
            } else if path.extension().is_some_and(|extension| extension == "lock") {
                found.push(path);
            }
        }
    }
    found
}

/// A server that stops while its fetch updates refs is waiting for a
/// git that holds a lock file for every ref it is about to write. A git
/// that is killed there leaves them, and every later fetch fails on
/// each; one that is told to end there leaves the one it was creating.
/// So the git is let go on until it holds none: the mirror a later
/// start finds has no lock file, and its first fetch ends well.
#[test]
fn a_git_stopped_while_it_updates_refs_leaves_no_lock_file() {
    const BRANCHES: usize = 20_000;
    let rig = Rig::new(311, 6, 2);
    let up = &rig.upstream;
    let main = up.rev("main");
    // Enough branches for a ref update that takes about a second.
    let mut stream = String::new();
    for branch in 0..BRANCHES {
        stream.push_str(&format!("reset refs/heads/many/b{branch:05}\nfrom {main}\n\n"));
    }
    up.fast_import(stream.as_bytes());
    let upstream_refs = up.git(&["for-each-ref", "refs/heads", "refs/tags"]).lines().count();
    assert!(upstream_refs > BRANCHES);

    // Several times: a git that is told to end inside its ref update
    // leaves a lock file in about every second run, not in every one.
    let mut judged = 0;
    for attempt in 0..6 {
        let path = rig.scratch().join(format!("stopped-{attempt}.git"));
        let mirror = Mirror::new(&path, up.dir.to_str().unwrap());
        let fetching = mirror.clone();
        let fetch = std::thread::spawn(move || fetching.fetch());
        // The directory of the new branches appears with git's first
        // lock file: the ref update has begun.
        let many = path.join("refs/heads/many");
        let asked = Instant::now();
        while !many.exists() && !fetch.is_finished() {
            assert!(asked.elapsed() < Duration::from_secs(300), "the fetch did not begin");
            std::thread::sleep(Duration::from_millis(1));
        }
        let began = many.exists();
        let told = Instant::now();
        mirror.interrupt();
        let ended = fetch.join().unwrap();
        let stop_took = told.elapsed();
        // What a later start of the server has: the same directory.
        let later = Mirror::new(&path, up.dir.to_str().unwrap());
        let Err(error) = ended else {
            // The fetch ended before it could be stopped: nothing to judge.
            continue;
        };
        assert!(matches!(error, hr_server::ServerError::Stopping), "{error}");
        if !began {
            continue;
        }
        let stopped_at = later.refs().unwrap().len();
        let left = lock_files(&path);
        println!(
            "attempt {attempt}: the stop came {:?} after the start of the fetch, and the fetch \
             ended {stop_took:?} later with {stopped_at} of {upstream_refs} refs written; lock \
             files left: {}",
            told.duration_since(asked),
            left.len()
        );
        assert!(
            left.is_empty(),
            "attempt {attempt}: {} lock files are left in the mirror, the first {}",
            left.len(),
            left[0].display()
        );
        // The next fetch ends well and brings every ref.
        later.fetch().unwrap();
        assert_eq!(later.refs().unwrap().len(), upstream_refs);
        assert!(lock_files(&path).is_empty());
        judged += 1;
    }
    assert!(judged >= 3, "only {judged} of six fetches were stopped inside their ref update");
}

/// The processes of this machine, other than this one, whose command
/// line holds `needle`.
#[cfg(target_os = "linux")]
fn processes_naming(needle: &str) -> Vec<String> {
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let name = entry.file_name();
        let Some(pid) = name.to_str().and_then(|text| text.parse::<u32>().ok()) else { continue };
        if pid == std::process::id() {
            continue;
        }
        if let Ok(raw) = std::fs::read(entry.path().join("cmdline")) {
            let text = String::from_utf8_lossy(&raw).replace('\0', " ");
            if text.contains(needle) {
                found.push(format!("pid {pid}: {}", text.trim()));
            }
        }
    }
    found
}

/// A fetch over http runs through git's remote helper: two more
/// processes, connected to upstream. A fetch that is stopped, at its
/// limit or with the server, takes them with it: none goes on waiting
/// for an upstream that says nothing. Linux only: the processes are
/// read from `/proc`.
#[cfg(target_os = "linux")]
#[test]
fn a_stopped_fetch_over_a_remote_helper_leaves_no_process() {
    let rig = Rig::new(312, 6, 2);
    let silent = Silent::listen();
    let needle = silent.address();
    let left_after = |what: &str| {
        // The helpers are told to end with their git; they are given a
        // moment to do so.
        let asked = Instant::now();
        loop {
            let left = processes_naming(&needle);
            if left.is_empty() {
                return;
            }
            assert!(
                asked.elapsed() < Duration::from_secs(5),
                "{what}: {} process(es) of the fetch go on waiting for upstream: {left:?}",
                left.len()
            );
            std::thread::sleep(Duration::from_millis(50));
        }
    };
    let mirror = Mirror::new(&rig.scratch().join("helper.git"), &silent.upstream_over("http"))
        .with_limits(Duration::from_secs(2), Duration::from_secs(600));
    // At its limit.
    let error = mirror.fetch().unwrap_err();
    assert!(matches!(error, hr_server::ServerError::GitLate { .. }), "{error}");
    left_after("a fetch stopped at its limit");

    // With the server. The helper is running when the stop comes.
    let waiting = mirror.clone().with_limits(Duration::from_secs(600), Duration::from_secs(600));
    let stopper = waiting.clone();
    let waiter = std::thread::spawn(move || waiting.fetch());
    let asked = Instant::now();
    while processes_naming(&needle).len() < 2 {
        assert!(asked.elapsed() < Duration::from_secs(60), "git started no remote helper");
        std::thread::sleep(Duration::from_millis(20));
    }
    stopper.interrupt();
    let error = waiter.join().unwrap().unwrap_err();
    assert!(matches!(error, hr_server::ServerError::Stopping), "{error}");
    left_after("a fetch stopped with the server");
}

/// A caller that finds a fetch has started since it began to wait takes
/// that fetch as its own, with its result: when that fetch failed, the
/// caller fails with the same failure. It never goes on as if upstream
/// had been asked.
#[test]
fn a_fetch_taken_as_ones_own_is_taken_with_its_failure() {
    let rig = Rig::new(313, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    let upkeep = running.server().upkeep();
    // Upstream goes away.
    let away = rig.scratch().join("upstream-away");
    std::fs::rename(&rig.upstream.dir, &away).unwrap();
    let seen = upkeep.fetches();
    let failed = upkeep.fetch().unwrap_err();
    assert_eq!(upkeep.fetches(), seen + 1);
    // A caller that began to wait before that fetch started.
    let taken = upkeep.fetch_after(seen).unwrap_err();
    assert_eq!(upkeep.fetches(), seen + 1, "no fetch of its own");
    assert!(taken.to_string().contains(&failed.to_string()), "{taken} is not {failed}");
    {
        use hr_common::error::Classify;
        assert_eq!((taken.kind(), taken.code()), (failed.kind(), failed.code()));
    }
    // Upstream is back. The caller of before still has the failed fetch
    // as its own; one that asks now fetches, and then both are well.
    std::fs::rename(&away, &rig.upstream.dir).unwrap();
    assert!(upkeep.fetch_after(seen).is_err());
    upkeep.fetch().unwrap();
    assert_eq!(upkeep.fetches(), seen + 2);
    upkeep.fetch_after(seen).unwrap();
    upkeep.fetch_after(seen + 1).unwrap();
    assert_eq!(upkeep.fetches(), seen + 2);
}

/// Sixteen `ResolveRef` calls at one time for a ref the mirror lacks,
/// while upstream says nothing: every one of them fails with
/// `UNAVAILABLE`. None is told `UNKNOWN`: no fetch from upstream
/// succeeded, so whether upstream has the name is not known.
#[test]
fn no_call_behind_a_failed_fetch_is_told_unknown() {
    let rig = Rig::new(314, 12, 2);
    let running = rig.start(&["refs/heads/main"]);
    running.poll();
    running.stop();

    let silent = Silent::listen();
    let mut options = rig.options(&["refs/heads/main"]);
    options.upstream = silent.upstream();
    options.limits.fetch = Duration::from_secs(2);
    let running = rig.start_with(options);
    let clients: Vec<_> = (0..16).map(|_| running.client()).collect();
    let calls: Vec<_> = clients
        .into_iter()
        .map(|mut client| {
            let request = versioned(ResolveRefRequest {
                repository: REPOSITORY.into(),
                refs: vec!["refs/heads/absent".into()],
                ingest: true,
                ..Default::default()
            });
            running.runtime().spawn(async move {
                client.resolve_ref(request).await.map(|answer| answer.into_inner().items[0].state)
            })
        })
        .collect();
    let mut answers = Vec::new();
    for call in calls {
        answers.push(match running.runtime().block_on(call).unwrap() {
            Ok(state) => format!("answered {state}"),
            Err(status) => format!("{:?}", status.code()),
        });
    }
    let fetches = rig.events_of(op::MIRROR_UPKEEP);
    let failed = fetches.iter().filter(|event| event.error.is_some()).count();
    println!("16 calls: {answers:?}; fetches of both servers: {} ({failed} failed)", fetches.len());
    assert!(
        answers.iter().all(|answer| answer == &format!("{:?}", Code::Unavailable)),
        "a call was answered although no fetch from upstream succeeded: {answers:?}"
    );
}

/// The id of a segment stream names its bytes. A have root the store
/// lacks prunes nothing; when an ingest that adds no blob brings it,
/// the same request is a shorter stream, under another id, and a resume
/// under the old id is refused: it never continues another stream.
#[test]
fn a_stream_id_names_one_byte_stream_when_the_store_takes_a_have_root() {
    let rig = Rig::new(315, 30, 3);
    let up = &rig.upstream;
    let running = rig.start(&["refs/heads/main"]);
    assert_eq!(running.poll(), 1);
    // Three commits that only add files: the blobs of the first are
    // blobs of the third.
    up.git(&["checkout", "-q", "-b", "grow", "main"]);
    let g1 = up.commit_file("grow/a.bin", &noise(3000, 1), "a");
    up.commit_file("grow/b.bin", &noise(3000, 2), "b");
    let g3 = up.commit_file("grow/c.bin", &noise(3000, 3), "c");
    up.git(&["checkout", "-q", "main"]);
    running.server().upkeep().fetch().unwrap();
    let item = running.resolve(&[], &[g3], true).items.remove(0);
    assert_eq!(item.state, IngestState::Ingested as i32, "{}", item.refusal);
    rig.settle();
    let (r1, r3) = (up.tree_of(&g1), up.tree_of(&g3));
    // The store does not hold the first commit's root yet.
    let lacks = running.try_trees(&r1, &[], None).map(|_| ()).unwrap_err();
    assert_eq!(lacks.code(), Code::NotFound);

    let first = running.segments(&r3, &[r1], SegmentMode::Delta);
    let checkpoint = running.segments(&r3, &[], SegmentMode::Checkpoint);
    assert_eq!(first.bytes, checkpoint.bytes, "a have root the store lacks prunes nothing");
    let (frame, _) = hr_store::Frame::split_first(&first.bytes).unwrap();
    let boundary = frame.as_bytes().len() as u64;
    let at = usize::try_from(boundary).unwrap();
    // A resume before anything changed continues the same bytes.
    let control =
        running.try_segments(&r3, &[r1], SegmentMode::Delta, boundary, &first.stream_id).unwrap();
    assert_eq!(control.bytes, first.bytes[at..]);

    // Another node asks for the first commit by id. Its trees are new
    // to the store, its blobs are not: no blob segment changes.
    let item = running.resolve(&[], &[g1], true).items.remove(0);
    assert_eq!(item.state, IngestState::Ingested as i32, "{}", item.refusal);
    let event = rig.ingests().pop().unwrap();
    assert_eq!(event.fields["blobs_read"], 0);
    rig.settle();
    let second = running.segments(&r3, &[r1], SegmentMode::Delta);
    assert!(second.bytes.len() < first.bytes.len(), "the have root prunes now");
    assert_ne!(
        second.stream_id,
        first.stream_id,
        "one stream id names two byte streams: {} and {} bytes",
        first.bytes.len(),
        second.bytes.len()
    );
    // The first stream is no longer produced: its resume is refused.
    let resumed = running
        .try_segments(&r3, &[r1], SegmentMode::Delta, boundary, &first.stream_id)
        .map(|answer| answer.bytes.len())
        .unwrap_err();
    assert_eq!(resumed.code(), Code::FailedPrecondition, "{resumed:?}");
    assert_eq!(
        resumed.metadata().get(hr_proto::META_REFUSED).and_then(|value| value.to_str().ok()),
        Some(hr_proto::REFUSED_STREAM)
    );
    // The stream of now resumes as itself.
    let (frame, _) = hr_store::Frame::split_first(&second.bytes).unwrap();
    let boundary = frame.as_bytes().len();
    let again = running
        .try_segments(&r3, &[r1], SegmentMode::Delta, boundary as u64, &second.stream_id)
        .unwrap();
    assert_eq!(again.bytes, second.bytes[boundary..]);
}

/// Under the `Resolve` policy ingest asks git which paths have
/// `filter=lfs`. It asks the git the configuration names (`repo.git`),
/// the one that fetches and judges conversions: one server runs one
/// git.
#[cfg(unix)]
#[test]
fn ingest_asks_the_git_the_configuration_names() {
    use std::os::unix::fs::PermissionsExt;
    let rig = Rig::new(316, 12, 2);
    let objects = Objects::new(&rig);
    // The configured git: stock git, and a line in a log for every call.
    let log = rig.scratch().join("git-calls.log");
    let script = rig.scratch().join("git-logged");
    std::fs::write(
        &script,
        format!("#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nexec git \"$@\"\n", log.display()),
    )
    .unwrap();
    std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
    let options =
        ServerOptions { resolve_lfs: true, git: script, ..rig.options(&["refs/heads/lfs"]) };
    let running = rig.start_with(options);
    running.poll();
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
    let root = objects.tree(&[
        ("100644", b".gitattributes".to_vec(), tracked),
        ("100644", b"p.bin".to_vec(), pointer),
    ]);
    let commit = objects.commit(&root, &[], "tracked");
    objects.set_ref("refs/heads/lfs", &commit);
    assert_eq!(running.poll(), 1);
    // The pointer was resolved: some git said that p.bin has filter=lfs.
    let frames = decode_frames(&running.segments(&root, &[], SegmentMode::Checkpoint).bytes);
    assert!(frames.iter().any(|(id, _)| matches!(id, ContentId::Lfs(_))));
    let logged = std::fs::read_to_string(&log).unwrap();
    let asked: Vec<&str> = logged.lines().filter(|call| call.contains("check-attr")).collect();
    // The server's conversion check asks about four attributes, ingest
    // about `filter` alone.
    let of_ingest = asked.iter().filter(|call| !call.contains(" eol ")).count();
    assert_eq!(asked.len() - of_ingest, 1, "{asked:?}");
    assert!(
        of_ingest >= 1,
        "ingest's filter question went to another git than the configured one: {asked:?}"
    );
}

/// What a crash can leave behind the last whole record of the lease
/// table is what it can leave behind any record log: a part of a
/// record, or zeros where records would have been, of any length. A
/// grant of several commits is one write of several records, so the
/// zeros can be as long as several records. All of it is a torn tail.
#[test]
fn zeros_behind_the_last_lease_are_a_torn_tail_whatever_their_length() {
    let rig = Rig::new(317, 12, 3);
    let up = &rig.upstream;
    let mirror = Mirror::new(&rig.scratch().join("mirror.git"), up.dir.to_str().unwrap());
    mirror.fetch().unwrap();
    let chain = up.first_parents("main");
    let path = rig.scratch().join("leases");
    let hour = Duration::from_secs(3600);
    let leases = Leases::open(&path, &mirror).unwrap();
    assert_eq!(leases.grant("node-a", &chain[..2], hour, 1_000).unwrap(), [Some(4_600); 2]);
    drop(leases);
    let whole = std::fs::read(&path).unwrap();
    for zeros in [1usize, 50, 96, 100, 192, 288, 4096] {
        let mut torn = whole.clone();
        torn.resize(whole.len() + zeros, 0);
        std::fs::write(&path, &torn).unwrap();
        let leases = Leases::open(&path, &mirror)
            .unwrap_or_else(|error| panic!("{zeros} zero bytes behind the last record: {error}"));
        assert_eq!(std::fs::read(&path).unwrap(), whole, "{zeros} zero bytes");
        // Both grants are there: one second before they run out a
        // sweep drops no lease ref, at that second both.
        assert_eq!(leases.sweep(4_599).unwrap(), 0, "{zeros} zero bytes");
        assert_eq!(mirror.lease_refs().unwrap().len(), 2, "{zeros} zero bytes");
    }
    let leases = Leases::open(&path, &mirror).unwrap();
    assert_eq!(leases.sweep(4_600).unwrap(), 2);
}

/// `ResolveRef` with `ingest` waits for the ingest for nine tenths of
/// the deadline the node stated and then answers `PENDING`, inside the
/// deadline; the ingest goes on and is not started twice.
#[test]
fn a_call_that_waits_for_an_ingest_answers_pending_inside_its_deadline() {
    let rig = Rig::new(318, 12, 2);
    let up = &rig.upstream;
    let mut options = rig.options(&["refs/heads/main"]);
    let running = rig.start_with(options.clone());
    running.poll();
    running.stop();
    // A git whose attribute check takes five seconds.
    options.git = GIT_ATTR_SLOW.into();
    let running = rig.start_with(options);
    up.git(&["checkout", "-q", "-b", "slow", "main"]);
    let slow = up.commit_file("slow/new.txt", b"new\n", "a new path");
    up.git(&["checkout", "-q", "main"]);
    running.server().upkeep().fetch().unwrap();
    let asked = Instant::now();
    // The client ends the call itself at three seconds: an answer is
    // one that came inside the deadline.
    let answer = running.resolve_within(&[], &[slow], true, Duration::from_secs(3)).unwrap();
    let took = asked.elapsed();
    assert_eq!(answer.items[0].state, IngestState::Pending as i32);
    // It waited for the ingest; it did not answer at once.
    assert!(took >= Duration::from_millis(2_500), "answered after {took:?}");
    let later = running.resolve(&[], &[slow], true).items.remove(0);
    assert_eq!(later.state, IngestState::Ingested as i32, "{}", later.refusal);
    assert!(asked.elapsed() >= Duration::from_secs(5), "{:?}", asked.elapsed());
    let ingests =
        rig.ingests().iter().filter(|event| event.commit == Some(slow.to_string())).count();
    assert_eq!(ingests, 1);
}

/// After the commit table is lost, upkeep ingests again the commit
/// each watched ref is at. A commit that an earlier event of the ref
/// log names stays pending until a node asks for it: a watcher that
/// replays the log is sent that event, a `GetTrees` that names the
/// commit is refused, and a `ResolveRef` with `ingest` makes it good.
#[test]
fn an_earlier_commit_of_the_ref_log_is_ingested_again_when_a_node_asks() {
    let rig = Rig::new(319, 12, 2);
    let up = &rig.upstream;
    let running = rig.start(&["refs/heads/main"]);
    assert_eq!(running.poll(), 1);
    let first = up.rev("main");
    let second = up.commit_file("docs/second.md", b"second\n", "second");
    assert_eq!(running.poll(), 1);
    running.stop();
    // The table loses every record.
    let table = rig.state_dir().join("commits");
    std::fs::OpenOptions::new().write(true).open(&table).unwrap().set_len(32).unwrap();

    let running = rig.start(&["refs/heads/main"]);
    let state = |commit: &Oid| running.resolve(&[], &[*commit], false).items.remove(0).state;
    assert_eq!(state(&first), IngestState::Pending as i32);
    assert_eq!(state(&second), IngestState::Pending as i32);
    // What the loop does before its first fetch, and a pass.
    assert_eq!(running.server().upkeep().sync().unwrap(), 0);
    assert_eq!(state(&second), IngestState::Ingested as i32);
    assert_eq!(running.poll(), 0);
    assert_eq!(state(&first), IngestState::Pending as i32, "only the tip is ingested again");
    // The replay names the earlier commit, and the server fails closed.
    let mut watch = running.watch(&[], 0);
    let event = running.next_event(&mut watch);
    assert_eq!(oid_of(&event.new_commit), first);
    let root = oid_of(&event.root_tree);
    let named = running.try_trees(&root, &[], Some(&first)).map(|_| ()).unwrap_err();
    assert_eq!(named.code(), Code::NotFound);
    // A node that wants it asks, as for any commit that is not ingested.
    let asked = running.resolve(&[], &[first], true).items.remove(0);
    assert_eq!(asked.state, IngestState::Ingested as i32, "{}", asked.refusal);
    assert_eq!(oid_of(&asked.root_tree), root);
    running.trees(&root, &[], Some(&first));
}

/// A ref the ref table lacks is announced as deleted only after a
/// fetch of this process ended well. A server whose mirror was removed
/// (to be made again from upstream) and whose upstream does not answer
/// has an empty table that says nothing about upstream: it announces
/// nothing, and when upstream is back it announces what is gone there.
#[test]
fn no_ref_is_announced_as_deleted_before_a_fetch_ended_well() {
    let rig = Rig::new(320, 12, 2);
    let up = &rig.upstream;
    let running = rig.start(&["refs/heads/*"]);
    assert!(running.poll() >= 2, "main and feature/ff are published");
    let head = running.server().refs().head();
    let tips = running.server().refs().tips();
    assert!(tips.contains_key("refs/heads/feature/ff"));
    running.stop();
    std::fs::remove_dir_all(rig.state_dir().join("mirror.git")).unwrap();
    let away = rig.scratch().join("upstream-away");
    std::fs::rename(&up.dir, &away).unwrap();

    let running = rig.start(&["refs/heads/*"]);
    let upkeep = running.server().upkeep();
    // The loop: a sync, then a pass whose fetch fails, and its sync.
    assert_eq!(upkeep.sync().unwrap(), 0);
    upkeep.fetch().unwrap_err();
    assert_eq!(upkeep.sync().unwrap(), 0);
    assert_eq!(running.server().refs().head(), head, "an event was published");
    assert_eq!(running.server().refs().tips(), tips);
    // Upstream is back, without one branch.
    std::fs::rename(&away, &up.dir).unwrap();
    up.git(&["branch", "-D", "feature/ff"]);
    assert_eq!(running.poll(), 1);
    let mut gone = tips;
    gone.remove("refs/heads/feature/ff");
    assert_eq!(running.server().refs().tips(), gone);
}
