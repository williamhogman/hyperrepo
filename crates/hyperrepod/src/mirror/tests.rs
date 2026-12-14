//! The node mirror: the single flight over scripted git, and upkeep
//! with stock git against two bare repositories.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU32, Ordering};
use std::sync::{Arc, Barrier};

use hr_api::event::{Outcome, op};
use hr_common::error::{Classify, ErrorKind};
use hr_fetch::fake::Fault;
use hr_worktree::git::{GitOutput, GitRunner};

use super::*;
use crate::agent::testing::{Fakes, agent_with, commit};

fn knob(name: &str, default: u32) -> u32 {
    std::env::var(name).ok().and_then(|value| value.parse().ok()).unwrap_or(default)
}

/// A commit's identity: the same in every run.
fn identity() -> Vec<(&'static str, OsString)> {
    [
        ("GIT_AUTHOR_NAME", "Hyperrepo Test"),
        ("GIT_AUTHOR_EMAIL", "test@hyperrepo.invalid"),
        ("GIT_AUTHOR_DATE", "1700000000 +0000"),
        ("GIT_COMMITTER_NAME", "Hyperrepo Test"),
        ("GIT_COMMITTER_EMAIL", "test@hyperrepo.invalid"),
        ("GIT_COMMITTER_DATE", "1700000000 +0000"),
    ]
    .into_iter()
    .map(|(name, value)| (name, OsString::from(value)))
    .collect()
}

/// Two repositories beside a node with stock git: the server's bare
/// mirror, and a clone that commits and pushes to it as an upstream
/// does.
struct Upstream<'a> {
    fakes: &'a Fakes,
    server: PathBuf,
    work: PathBuf,
}

impl<'a> Upstream<'a> {
    fn new(fakes: &'a Fakes) -> Upstream<'a> {
        fakes.git.use_stock_git();
        // The node mirror does not exist yet: the first fetch makes it.
        std::fs::remove_dir_all(fakes.config.node_layout().mirror()).unwrap();
        let (server, work) = (fakes.dir.join("server.git"), fakes.dir.join("work"));
        std::fs::create_dir_all(&server).unwrap();
        std::fs::create_dir_all(&work).unwrap();
        let upstream = Upstream { fakes, server, work };
        upstream.git(&upstream.server, &["init", "--quiet", "--bare", "."]);
        upstream.git(&upstream.work, &["init", "--quiet", "--initial-branch=main", "."]);
        fakes.upstream.set_mirror_url(upstream.server.to_str().unwrap());
        upstream
    }

    fn git(&self, cwd: &Path, args: &[&str]) -> String {
        let env = identity();
        let call = GitCall { cwd, args, env: &env, run_as: None };
        let output = self.fakes.git.run(&call).unwrap();
        assert!(output.success(), "git {args:?}: {}", String::from_utf8_lossy(&output.stderr));
        String::from_utf8(output.stdout).unwrap().trim().to_owned()
    }

    /// One more commit on `main`, pushed to the server under `to`.
    fn push(&self, round: u32, to: &str) -> Oid {
        std::fs::write(self.work.join(format!("file-{round}")), format!("round {round}\n"))
            .unwrap();
        self.git(&self.work, &["add", "--all"]);
        self.git(&self.work, &["commit", "--quiet", "--message", &format!("round {round}")]);
        let refspec = format!("HEAD:{to}");
        self.git(&self.work, &["push", "--quiet", self.server.to_str().unwrap(), &refspec]);
        // The work repository has one branch, and it is checked out.
        self.git(&self.work, &["rev-parse", "--verify", "main"]).parse().unwrap()
    }
}

fn upkeep_events(fakes: &Fakes, action: &str) -> Vec<hr_api::Event> {
    fakes
        .events
        .events()
        .into_iter()
        .filter(|event| event.op == op::MIRROR_UPKEEP && event.fields["action"] == action)
        .collect()
}

#[test]
fn upkeep_leaves_one_pack_per_fetch_and_repacks_above_the_threshold() {
    let (agent, fakes) = agent_with("mirror-upkeep", |config| {
        config.mirror.fetch_min_interval_ms = 0;
        config.mirror.repack_above_packs = 4;
    });
    let upstream = Upstream::new(&fakes);
    let mirror = fakes.config.node_layout().mirror();
    let mut most = 0;
    let mut repacks = 0;
    for round in 1..=12 {
        let pushed = upstream.push(round, "refs/heads/main");
        let before = packs(&agent);
        let pass = upkeep(&agent).unwrap();
        assert!(pass.fetched);
        // The fetch left one pack; a repack ran exactly when that made
        // more than the threshold.
        assert_eq!(pass.repacked, before + 1 > 4, "round {round}: {pass:?}");
        assert!(pass.packs <= 4, "round {round}: {pass:?}");
        assert_eq!(pass.packs, packs(&agent));
        assert!(holds(&agent, &pushed).unwrap());
        most = most.max(before + 1);
        repacks += u32::from(pass.repacked);
    }
    assert_eq!(most, 5);
    assert!(repacks >= 2, "{repacks} repacks");
    // A repack merged packs and dropped no object: every commit is
    // there, and stock git finds nothing wrong.
    assert_eq!(upstream.git(&mirror, &["rev-list", "--count", "refs/heads/main"]), "12");
    upstream.git(&mirror, &["fsck", "--connectivity-only"]);
    // Nothing was written to the mirror's configuration, and no bitmap,
    // FETCH_HEAD or maintenance was left behind.
    let config = upstream.git(&mirror, &["config", "--local", "--list"]);
    assert!(!config.contains("unpacklimit") && !config.contains("gc.auto"), "{config}");
    assert!(!mirror.join("FETCH_HEAD").exists());
    assert_eq!(upkeep_events(&fakes, "fetch").len(), 12);
    assert_eq!(upkeep_events(&fakes, "repack").len(), repacks as usize);
    assert!(upkeep_events(&fakes, "fetch").iter().all(|event| event.outcome == Outcome::Ok));
    // The URL was asked of the server once.
    assert_eq!(fakes.upstream.request_count(), 1);

    // Nothing new upstream: a fetch runs and leaves no pack.
    let before = packs(&agent);
    assert_eq!(upkeep(&agent).unwrap(), Upkeep { fetched: true, repacked: false, packs: before });
    drop(agent);
    fakes.clean();
}

/// B-MIRROR-PACKS on the fixture: many pushes, one fetch each, with the
/// default threshold. `HR_P9_MIRROR_ROUNDS` sets the number of pushes.
#[test]
fn the_pack_count_stays_under_its_budget() {
    let (agent, fakes) = agent_with("mirror-budget", |config| {
        config.mirror.fetch_min_interval_ms = 0;
    });
    let upstream = Upstream::new(&fakes);
    let rounds = knob("HR_P9_MIRROR_ROUNDS", 60);
    let (mut most, mut repacks) = (0, 0);
    for round in 1..=rounds {
        upstream.push(round, "refs/heads/main");
        let pass = upkeep(&agent).unwrap();
        most = most.max(pass.packs);
        repacks += u32::from(pass.repacked);
    }
    let last = packs(&agent);
    println!(
        "RESULT mirror.packs rounds={rounds} threshold={} max_after_a_pass={most} final={last} \
         repacks={repacks}",
        fakes.config.mirror.repack_above_packs
    );
    // The budget's threshold.
    assert!(most <= 32, "{most} packs");
    let mirror = fakes.config.node_layout().mirror();
    assert_eq!(
        upstream.git(&mirror, &["rev-list", "--count", "refs/heads/main"]),
        rounds.to_string()
    );
    drop(agent);
    fakes.clean();
}

#[test]
fn a_commit_the_mirror_lacks_is_fetched_by_ref_then_by_id_and_never_waited_for_past_the_bound() {
    let (agent, fakes) = agent_with("mirror-ensure", |config| {
        config.mirror.fetch_min_interval_ms = 0;
    });
    let upstream = Upstream::new(&fakes);
    let bound = Duration::from_secs(30);
    let mirror = fakes.config.node_layout().mirror();

    // No mirror yet: it holds nothing, and no git process is needed to
    // know that.
    let first = upstream.push(1, "refs/heads/main");
    assert!(!holds(&agent, &first).unwrap());
    assert!(fakes.git.calls_of("cat-file").is_empty());
    ensure_commit(&agent, &first, bound).unwrap();
    assert!(exists(&mirror));
    assert!(holds(&agent, &first).unwrap());
    // A commit the mirror holds costs no fetch.
    let fetches = fakes.git.calls_of("fetch").len();
    ensure_commit(&agent, &first, bound).unwrap();
    assert_eq!(fakes.git.calls_of("fetch").len(), fetches);

    // Tags and the server's lease refs arrive with the branches, each
    // in its own namespace.
    upstream.git(&upstream.work, &["tag", "v1"]);
    upstream.git(&upstream.work, &["push", "--quiet", upstream.server.to_str().unwrap(), "v1"]);
    let leased = upstream.push(2, &format!("refs/hyperrepo/leases/{}", commit(7)));
    ensure_commit(&agent, &leased, bound).unwrap();
    let refs = upstream.git(&mirror, &["for-each-ref", "--format=%(refname)"]);
    for name in ["refs/heads/main", "refs/tags/v1", "refs/hyperrepo/leases/"] {
        assert!(refs.contains(name), "{refs}");
    }
    // A branch deleted upstream stays in the mirror: nothing is pruned.
    upstream.git(&upstream.server, &["update-ref", "-d", "refs/heads/main"]);
    upkeep(&agent).unwrap();
    assert!(upstream.git(&mirror, &["for-each-ref"]).contains("refs/heads/main"));

    // A commit no fetched ref reaches: the ref fetch does not bring it,
    // the fetch by id does.
    let fetches = fakes.git.calls_of("fetch").len();
    let hidden = upstream.push(3, "refs/elsewhere/tip");
    ensure_commit(&agent, &hidden, bound).unwrap();
    assert!(holds(&agent, &hidden).unwrap());
    let by_id = fakes.git.calls_of("fetch").split_off(fetches);
    assert_eq!(by_id.len(), 2, "{by_id:?}");
    assert_eq!(by_id[1].last(), Some(&hidden.to_string()));

    // A commit the server does not have: the wait ends at the bound
    // with the reason, and the caller hears `unavailable`.
    let started = Instant::now();
    let error = ensure_commit(&agent, &commit(0x77), Duration::from_millis(200)).unwrap_err();
    assert_eq!((error.code(), error.kind()), ("agent.history_absent", ErrorKind::Unavailable));
    assert!(error.to_string().contains("not our ref"), "{error}");
    assert!(started.elapsed() < bound);
    assert!(upkeep_events(&fakes, "fetch_by_id").iter().any(|e| e.outcome == Outcome::Error));

    // A fetch that fails ends the wait at once.
    std::fs::rename(&upstream.server, fakes.dir.join("moved.git")).unwrap();
    let error = ensure_commit(&agent, &commit(0x78), bound).unwrap_err();
    assert_eq!((error.code(), error.kind()), ("agent.mirror", ErrorKind::Unavailable));
    assert!(started.elapsed() < bound);
    drop(agent);
    fakes.clean();
}

#[test]
fn the_url_is_the_configured_one_or_the_servers() {
    // Configured: the server is not asked.
    let (agent, fakes) = agent_with("mirror-url-config", |config| {
        config.mirror.url = "https://configured.invalid/mirror.git".to_owned();
        config.mirror.fetch_min_interval_ms = 0;
    });
    fakes.git.fail("cat-file", "");
    let _ = ensure_commit(&agent, &commit(1), Duration::ZERO);
    assert_eq!(fakes.upstream.request_count(), 0);
    let fetch = &fakes.git.calls_of("fetch")[0];
    assert!(fetch.contains(&"https://configured.invalid/mirror.git".to_owned()), "{fetch:?}");
    drop(agent);
    fakes.clean();

    // Not configured and the server reports none: nothing to fetch from.
    let (agent, fakes) = agent_with("mirror-url-none", |config| {
        config.mirror.fetch_min_interval_ms = 0;
    });
    fakes.upstream.set_mirror_url("");
    fakes.git.fail("cat-file", "");
    let error = ensure_commit(&agent, &commit(1), Duration::from_secs(5)).unwrap_err();
    assert_eq!(error.code(), "agent.mirror");
    assert!(error.to_string().contains("mirror.url"), "{error}");
    assert!(fakes.git.calls_of("fetch").is_empty());
    // A server that is down is not a URL either, and is remembered.
    fakes.upstream.inject(Fault::Down);
    let error = ensure_commit(&agent, &commit(1), Duration::from_secs(5)).unwrap_err();
    assert_eq!(error.code(), "upstream.unavailable");
    fakes.upstream.clear_faults();
    // What the ref watch heard is used without another call.
    let calls = fakes.upstream.request_count();
    note_url(&agent, "https://heard.invalid/mirror.git");
    let _ = ensure_commit(&agent, &commit(1), Duration::ZERO);
    assert_eq!(fakes.upstream.request_count(), calls);
    assert!(
        fakes.git.calls_of("fetch")[0].contains(&"https://heard.invalid/mirror.git".to_owned())
    );
    drop(agent);
    fakes.clean();
}

#[test]
fn a_burst_of_waiters_shares_fetches_and_one_git_runs_at_a_time() {
    let (agent, fakes) = agent_with("mirror-burst", |config| {
        config.mirror.url = "https://configured.invalid/mirror.git".to_owned();
        config.mirror.fetch_min_interval_ms = 0;
    });
    const WAITERS: usize = 8;
    // The mirror lacks the commit until a fetch that started after
    // every waiter looked has ended.
    let all_looked = Arc::new(Barrier::new(WAITERS));
    let arrived = Arc::new(AtomicBool::new(false));
    let running = Arc::new(AtomicU32::new(0));
    let overlapped = Arc::new(AtomicBool::new(false));
    {
        let (arrived, running, overlapped) =
            (Arc::clone(&arrived), Arc::clone(&running), Arc::clone(&overlapped));
        fakes.git.rule(move |args| {
            if args.contains(&"fetch") || args.contains(&"repack") {
                if running.fetch_add(1, Ordering::SeqCst) != 0 {
                    overlapped.store(true, Ordering::SeqCst);
                }
                std::thread::sleep(Duration::from_millis(20));
                running.fetch_sub(1, Ordering::SeqCst);
                arrived.store(true, Ordering::SeqCst);
                return None;
            }
            (args.contains(&"cat-file") && !arrived.load(Ordering::SeqCst)).then(|| GitOutput {
                code: Some(1),
                stdout: Vec::new(),
                stderr: Vec::new(),
            })
        });
    }
    std::thread::scope(|scope| {
        for _ in 0..WAITERS {
            let (agent, all_looked) = (&agent, Arc::clone(&all_looked));
            scope.spawn(move || {
                assert!(!holds(agent, &commit(5)).unwrap());
                all_looked.wait();
                ensure_commit(agent, &commit(5), Duration::from_secs(30)).unwrap();
            });
        }
    });
    // One fetch for whoever came first and one for everyone who came
    // while it ran: never one each.
    let fetches = fakes.git.calls_of("fetch").len();
    assert!((1..=2).contains(&fetches), "{fetches} fetches for {WAITERS} waiters");
    assert!(!overlapped.load(Ordering::SeqCst), "two git processes ran in the mirror at once");
    drop(agent);
    fakes.clean();
}

#[test]
fn fetches_start_no_more_often_than_the_interval() {
    let (agent, fakes) = agent_with("mirror-interval", |config| {
        config.mirror.url = "https://configured.invalid/mirror.git".to_owned();
        config.mirror.fetch_min_interval_ms = 150;
    });
    // The mirror never gets the commit: every round fetches.
    fakes.git.fail("cat-file", "");
    let started = Instant::now();
    let error = ensure_commit(&agent, &commit(9), Duration::from_millis(500)).unwrap_err();
    assert_eq!(error.code(), "agent.history_absent");
    let elapsed = started.elapsed();
    let ref_fetches = fakes
        .git
        .calls_of("fetch")
        .iter()
        .filter(|args| args.iter().any(|arg| arg.starts_with("+refs/heads/")))
        .count();
    // One at once, then at most one per interval.
    let allowed = 1 + elapsed.as_millis() / 150;
    assert!(ref_fetches >= 2, "{ref_fetches} fetches in {elapsed:?}");
    assert!(ref_fetches as u128 <= allowed, "{ref_fetches} fetches in {elapsed:?}");

    // An upkeep pass right after a fetch has none due.
    let (agent2, fakes2) = agent_with("mirror-interval-upkeep", |config| {
        config.mirror.url = "https://configured.invalid/mirror.git".to_owned();
        config.mirror.fetch_min_interval_ms = 60_000;
    });
    assert!(upkeep(&agent2).unwrap().fetched);
    assert!(!upkeep(&agent2).unwrap().fetched);
    assert_eq!(fakes2.git.calls_of("fetch").len(), 1);
    // A fetch that fails is the pass's error, and its event's.
    fakes.git.clear_rules();
    fakes.git.fail("fetch", "fatal: unable to access the server");
    std::thread::sleep(Duration::from_millis(150));
    assert_eq!(upkeep(&agent).unwrap_err().code(), "agent.mirror");
    let last = upkeep_events(&fakes, "fetch").pop().unwrap();
    assert_eq!(last.outcome, Outcome::Error);
    drop(agent);
    drop(agent2);
    fakes.clean();
    fakes2.clean();
}
