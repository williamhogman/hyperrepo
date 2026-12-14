//! Every workload, end to end, on a small seeded repository: the plain
//! control arm made by stock git, and a scripted agent behind a real
//! socket as the hyperrepo arm. Runs on macOS and Linux with no root:
//! `rg` and `strace` are stand-ins (`tests/data/tools`), git is real.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod support;

use hr_bench::budget::{State, Tier};
use hr_bench::result::{Arm, Kind};
use hr_bench::workload::{self, Rig, ids};
use hr_bench::{BenchError, BenchResult, Budgets, Verdict};
use support::{FakeAgent, Fixture};

/// The results of one metric of one arm.
fn of<'a>(results: &'a [BenchResult], arm: Arm, metric: &str) -> Vec<&'a BenchResult> {
    results.iter().filter(|result| result.arm == arm && result.metric == metric).collect()
}

fn condition<'a>(result: &'a BenchResult, key: &str) -> &'a str {
    result.conditions.get(key).map_or("", String::as_str)
}

/// Run every workload on a rig with both arms. Returns the results.
fn run_everything(fixture: &Fixture, agent: &FakeAgent) -> Vec<BenchResult> {
    let mut config = fixture.config();
    config.agent_socket = Some(agent.socket.clone());
    config.agent_pid = Some(std::process::id());
    config.params.size_commits = vec![
        ("small".into(), format!("{}~4", fixture.head)),
        ("head".into(), fixture.head.clone()),
    ];
    let rig = Rig::open(config).unwrap();
    let mut results = Vec::new();
    for id in ids::ALL {
        let workload = workload::by_id(id).unwrap();
        assert_eq!(workload.id(), id);
        let report = workload.run(&rig).unwrap_or_else(|error| panic!("{id}: {error}"));
        assert!(report.refused.is_empty(), "{id}: {:?}", report.refused);
        assert!(!report.results.is_empty(), "{id} produced nothing");
        for result in &report.results {
            result.validate().unwrap();
            assert_eq!(result.workload, id);
            assert_eq!(result.commit, "test-build");
            if result.kind == Kind::WallClock && result.arm != Arm::PlainExt4 {
                assert!(result.control.is_some(), "{id}: {}", result.metric);
            }
            assert!(result.result_line().starts_with(&format!("RESULT {} ", result.metric)));
        }
        // A workload that only counts daemon requests says why it left
        // the control arm out.
        let on_plain = report.results.iter().any(|result| result.arm == Arm::PlainExt4);
        assert!(
            on_plain || report.notes.iter().any(|note| note.contains("on plain: skipped")),
            "{id}: no plain result and no note"
        );
        // The scripted holder is down: every workload says that its
        // counters are absent.
        assert!(
            report
                .notes
                .iter()
                .any(|note| note.ends_with("on hyperrepo: no counters from hr-holder")),
            "{id}: {:?}",
            report.notes
        );
        results.extend(report.results);
    }
    rig.close().unwrap();
    results
}

#[test]
fn every_workload_runs_and_the_gate_reads_the_run() {
    let fixture = Fixture::new("all");
    let agent = FakeAgent::start(fixture.tmp.path(), &fixture.source);
    let results = run_everything(&fixture, &agent);

    // Nothing is left: no worktree of either arm, no scratch file.
    assert_eq!(agent.live(), 0);
    let (creates, removes) = agent.served();
    assert!(creates > 20 && creates == removes, "{creates} created, {removes} removed");
    assert_eq!(support::leftovers(&fixture.control_dir()), Vec::<std::path::PathBuf>::new());

    // The JSON a run writes is what the gate reads. (A float may come
    // back one unit in the last place off: the facts are compared.)
    let json = serde_json::to_string(&results).unwrap();
    let read_back: Vec<BenchResult> = serde_json::from_str(&json).unwrap();
    let facts = |results: &[BenchResult]| -> Vec<(String, String, Arm, Kind, bool)> {
        results
            .iter()
            .map(|result| {
                let (metric, workload) = (result.metric.clone(), result.workload.clone());
                (metric, workload, result.arm, result.kind, result.percentiles.is_some())
            })
            .collect()
    };
    assert_eq!(facts(&read_back), facts(&results));

    // The proposed checks, appended to the real contract, parse; every
    // every-change budget has one; and this run has a result for each.
    let contract = concat!(env!("CARGO_MANIFEST_DIR"), "/../../bench/budgets.toml");
    let mut text = std::fs::read_to_string(contract).unwrap();
    text.push_str(include_str!("data/proposed-checks.toml"));
    let budgets = Budgets::parse(&text).unwrap();
    for tier in [Tier::EveryChange, Tier::OnDemand, Tier::Milestone] {
        let (verdicts, failed) = budgets.gate(tier, &read_back);
        // Nothing is enforced yet, so nothing fails a change.
        assert!(!failed);
        for (id, verdict) in &verdicts {
            let budget = &budgets.budget[id];
            assert_eq!(budget.state, State::Target, "{id}");
            if tier == Tier::EveryChange {
                assert!(!budget.check.is_empty(), "{id} has no proposed check");
            }
            if !budget.check.is_empty() {
                assert!(
                    matches!(verdict, Verdict::Met | Verdict::Exceeded { .. }),
                    "{id}: the run has no result for a proposed check: {verdict:?}"
                );
            }
        }
    }
}

#[test]
fn results_say_what_was_measured() {
    let fixture = Fixture::new("facts");
    let agent = FakeAgent::start(fixture.tmp.path(), &fixture.source);
    let results = run_everything(&fixture, &agent);
    let workload = |id: &str| -> Vec<BenchResult> {
        results.iter().filter(|result| result.workload == id).cloned().collect()
    };

    // Creation: the plain arm alone, the constant-time arm at every
    // level, each with the plain median as its control.
    let create = workload(ids::CREATE_WARM);
    let plain = of(&create, Arm::PlainExt4, "create.wall_ms");
    assert_eq!(plain.len(), 1);
    assert_eq!(condition(plain[0], "concurrency"), "1");
    assert_eq!(plain[0].percentiles.unwrap().samples, 2);
    let hyper = of(&create, Arm::Hyperrepo, "create.wall_ms");
    assert_eq!(hyper.len(), 2);
    assert_eq!(condition(hyper[1], "concurrency"), "3");
    // Four samples asked, three at once: two rounds of three.
    assert_eq!(hyper[1].percentiles.unwrap().samples, 6);
    assert_eq!(condition(hyper[1], "template_hits"), "6/6");
    assert!(hyper.iter().all(|result| result.control == Some(plain[0].value)));
    assert!(hyper[0].ratio().is_some());
    assert_eq!(condition(hyper[0], "entries"), fixture.tracked.to_string());
    assert_eq!(of(&create, Arm::Hyperrepo, "create.net_requests")[0].value, 0.0);
    // A subject without a daemon has no counter, not a zero.
    assert!(of(&create, Arm::PlainExt4, "create.net_requests").is_empty());

    // The first warm crawl of the run stops at the fixed point of the
    // scripted counter: 5 requests, then 0, then 0 again. Later crawls
    // see no growth and stop after two passes.
    let first = workload(ids::SNAP_RG_WARM);
    let roundtrips = of(&first, Arm::Hyperrepo, "snapfs.roundtrips")[0];
    assert_eq!(roundtrips.value, 0.0);
    assert_eq!(condition(roundtrips, "passes"), "3");
    let warm = workload(ids::RG_WARM);
    assert_eq!(condition(of(&warm, Arm::Hyperrepo, "snapfs.roundtrips")[0], "passes"), "2");
    assert_eq!(of(&warm, Arm::Hyperrepo, "crawl.warm.ratio")[0].unit, "ratio");
    assert!(of(&warm, Arm::PlainExt4, "crawl.warm.ratio").is_empty());
    // The snapshot directory is crawled where the subject has one.
    let snap = workload(ids::SNAP_FIND_WARM);
    assert_eq!(condition(of(&snap, Arm::Hyperrepo, "crawl.wall_ms")[0], "on"), "snapshot");
    assert_eq!(condition(of(&snap, Arm::PlainExt4, "crawl.wall_ms")[0], "on"), "worktree");

    // Stock git on a plain checkout stats every tracked file and reads
    // none once the worktree has settled: trace2, not a stand-in.
    let status = workload(ids::STATUS_CLEAN);
    let settled = |metric: &str| {
        of(&status, Arm::PlainExt4, metric)
            .into_iter()
            .find(|result| condition(result, "phase") == "settled")
            .unwrap()
            .value
    };
    #[allow(clippy::cast_precision_loss)]
    let tracked = fixture.tracked as f64;
    assert_eq!(settled("git.status.lstat"), tracked);
    assert_eq!(settled("git.status.content_reads"), 0.0);
    assert_eq!(settled("git.status.index_writes"), 0.0);
    assert!(settled("git.status.opendir") > 1.0);
    // `status -uno` and `diff --quiet` are forms of their own.
    let forms = workload(ids::STATUS_FORMS);
    let named: Vec<&str> = of(&forms, Arm::PlainExt4, "status.form.wall_ms")
        .iter()
        .map(|result| condition(result, "form"))
        .collect();
    assert_eq!(named, ["porcelain", "uno", "v2-branch", "untracked-cache", "diff-quiet"]);

    // System calls: the plain arm writes every file, so its count grows
    // with the tree; the agent's does not.
    let syscalls = workload(ids::CREATE_SYSCALLS);
    assert_eq!(of(&syscalls, Arm::PlainExt4, "create.syscalls").len(), 2);
    assert!(of(&syscalls, Arm::PlainExt4, "create.syscalls.spread")[0].value > 0.0);
    assert_eq!(of(&syscalls, Arm::Hyperrepo, "create.syscalls.spread")[0].value, 0.0);
    assert_eq!(of(&syscalls, Arm::Hyperrepo, "create.syscalls")[0].value, 40.0);
    assert_eq!(of(&syscalls, Arm::Hyperrepo, "create.syscalls.fs")[0].value, 40.0);

    // A checkout across commits is timed per distance and leaves a
    // clean tree, or the workload fails.
    let checkout = workload(ids::CHECKOUT_DISTANCE);
    let distances: Vec<&str> = of(&checkout, Arm::PlainExt4, "checkout.wall_ms")
        .iter()
        .map(|result| condition(result, "distance"))
        .collect();
    assert_eq!(distances, ["1", "3"]);
    assert!(
        of(&checkout, Arm::Hyperrepo, "checkout.wall_ms")
            .iter()
            .all(|result| condition(result, "new_worktree_per_sample") == "true")
    );

    // The first status after an attach reads at most the edited files.
    let attach = workload(ids::ATTACH_STATUS);
    assert_eq!(of(&attach, Arm::Hyperrepo, "attach.content_reads.excess")[0].value, 0.0);
    assert_eq!(condition(of(&attach, Arm::Hyperrepo, "git.status.lstat")[0], "remounted"), "true");
    assert_eq!(condition(of(&attach, Arm::PlainExt4, "git.status.lstat")[0], "remounted"), "false");

    // Counters of the scripted agent arrive as differences: one reading
    // apart is 10 queries and 1 slash answer.
    let slash = workload(ids::SLASH_SHARE);
    assert_eq!(of(&slash, Arm::Hyperrepo, "hook.slash_share_pct")[0].value, 10.0);
    assert!(slash.iter().all(|result| result.arm == Arm::Hyperrepo));
    let fetch = workload(ids::COLD_FETCH);
    assert_eq!(of(&fetch, Arm::Hyperrepo, "fetch.requests")[0].value, 3.0);
    assert_eq!(
        condition(of(&fetch, Arm::Hyperrepo, "fetch.requests")[0], "store_blobs_before"),
        "0"
    );
    // The holder is down: its counters are absent from every result.
    assert!(results.iter().all(|result| !result.metric.starts_with("holder.")));

    // The write path: six classes, and the excess over what is allowed.
    let write = workload(ids::WRITE_PATH);
    assert_eq!(write.iter().filter(|result| result.metric.ends_with(".roundtrips")).count(), 6);
    assert_eq!(of(&write, Arm::Hyperrepo, "write.excess_roundtrips").len(), 1);

    // Density: the plain arm cannot hold the live worktrees and says so.
    let density = workload(ids::DENSITY);
    assert_eq!(condition(of(&density, Arm::PlainExt4, "create.wall_ms")[0], "live"), "0");
    assert_eq!(condition(of(&density, Arm::Hyperrepo, "create.wall_ms")[0], "live"), "3");

    // The page cache figure is read from the file the rig names.
    let cache = workload(ids::PAGECACHE_SHARE);
    assert_eq!(of(&cache, Arm::PlainExt4, "pagecache.growth_pct")[0].value, 0.0);
}

#[test]
fn a_crawl_that_never_settles_has_no_budget_result() {
    let fixture = Fixture::new("restless");
    let agent = FakeAgent::start(fixture.tmp.path(), &fixture.source);
    agent.make_restless();
    let mut config = fixture.config();
    config.agent_socket = Some(agent.socket.clone());
    let rig = Rig::open(config).unwrap();
    let report = workload::by_id(ids::RG_WARM).unwrap().run(&rig).unwrap();
    rig.close().unwrap();
    // Every pass sent a different count: the last one is kept for
    // diagnosis under a name no budget reads.
    let restless = of(&report.results, Arm::Hyperrepo, "snapfs.roundtrips.not_at_fixed_point");
    assert_eq!(restless.len(), 1);
    assert_eq!(condition(restless[0], "passes"), "4");
    assert!(of(&report.results, Arm::Hyperrepo, "snapfs.roundtrips").is_empty());
    // The time is still a result, with its control.
    assert!(of(&report.results, Arm::Hyperrepo, "crawl.wall_ms")[0].control.is_some());
    // So the proposed check for this workload has nothing to judge.
    let contract = concat!(env!("CARGO_MANIFEST_DIR"), "/../../bench/budgets.toml");
    let mut text = std::fs::read_to_string(contract).unwrap();
    text.push_str(include_str!("data/proposed-checks.toml"));
    let budgets = Budgets::parse(&text).unwrap();
    assert_eq!(
        budgets.budget["B-WARM-WORKTREE-ROUNDTRIPS"].judge(&report.results),
        Verdict::Missing { metric: "snapfs.roundtrips".into() }
    );
}

#[test]
fn a_loaded_machine_gives_counters_and_labelled_indications_only() {
    let fixture = Fixture::new("load");
    let mut loaded = support::quiet_machine();
    loaded.load1 = 7.5;

    // Not asked to keep them: wall-clock results are refused, counters
    // stay.
    let mut config = fixture.config();
    config.machine = Some(loaded.clone());
    let rig = Rig::open(config).unwrap();
    let report = workload::by_id(ids::STATUS_CLEAN).unwrap().run(&rig).unwrap();
    assert!(!report.results.is_empty());
    assert!(report.results.iter().all(|result| result.kind == Kind::Counter));
    assert_eq!(report.refused.len(), 1);
    assert!(
        matches!(&report.refused[0], BenchError::Refused { metric, .. } if metric == "status.wall_ms")
    );
    rig.close().unwrap();

    // Asked to keep them: they are labelled, and the gate does not read
    // them.
    let mut config = fixture.config();
    config.machine = Some(loaded);
    config.indicative = true;
    let rig = Rig::open(config).unwrap();
    let report = workload::by_id(ids::R0).unwrap().run(&rig).unwrap();
    rig.close().unwrap();
    assert!(report.refused.is_empty());
    let wall: Vec<&BenchResult> =
        report.results.iter().filter(|result| result.kind == Kind::WallClock).collect();
    assert_eq!(wall.len(), 1);
    assert!(wall[0].indication && wall[0].result_line().contains("indication=loaded"));
    let mut as_hyperrepo = wall[0].clone();
    as_hyperrepo.arm = Arm::Hyperrepo;
    as_hyperrepo.control = Some(1.0);
    let budgets = Budgets::parse(
        "[budget.B-X]\nmetric = \"m\"\nthreshold = \"t\"\nworkload = \"w\"\nbasis = \"b\"\n\
         tier = \"on-demand\"\nstate = \"target\"\n[[budget.B-X.check]]\nmetric = \"r0.wall_ms\"\n\
         workload = \"r0\"\np50 = 100000\n",
    )
    .unwrap();
    assert_eq!(
        budgets.budget["B-X"].judge(&[as_hyperrepo.clone()]),
        Verdict::Missing { metric: "r0.wall_ms".into() }
    );
    as_hyperrepo.indication = false;
    as_hyperrepo.machine.load1 = 0.1;
    assert_eq!(budgets.budget["B-X"].judge(&[as_hyperrepo]), Verdict::Met);
}

#[test]
fn a_subject_described_by_commands_runs_and_its_failures_are_loud() {
    let fixture = Fixture::new("spec");
    let specs = fixture.tmp.path().join("specs");
    std::fs::create_dir_all(&specs).unwrap();

    // A subject of its own: a plain clone per worktree, with counters
    // from a file as `hr --json stats` would print them.
    let copy = specs.join("copy.toml");
    std::fs::write(
        &copy,
        r#"
arm = "btrfs_snapshot"
setup = 'printf "%s" "$STATS" > "$HR_BENCH_DIR/stats.json"; mkdir -p "$HR_BENCH_DIR/wt"'
create = 'git clone -q "$HR_BENCH_SOURCE" "$HR_BENCH_WORKTREE" && git -C "$HR_BENCH_WORKTREE" checkout -q --detach "$HR_BENCH_COMMIT"'
remove = 'rm -rf "$HR_BENCH_WORKTREE"'
teardown = 'rm -rf "$HR_BENCH_DIR"'
counters = 'cat "$HR_BENCH_DIR/stats.json"'

[env]
STATS = '{"reply":"stats","processes":[{"process":"hyperrepod","up":true,"counters":{"create.net_requests":4}}],"gauges":{}}'
"#,
    )
    .unwrap();
    let mut config = fixture.config();
    config.subject_specs = vec![copy];
    let rig = Rig::open(config).unwrap();
    let labels: Vec<&str> = rig.subjects().map(hr_bench::subject::Subject::label).collect();
    assert_eq!(labels, ["plain", "copy"]);
    let report = workload::by_id(ids::CREATE_WARM).unwrap().run(&rig).unwrap();
    let copies = of(&report.results, Arm::BtrfsSnapshot, "create.wall_ms");
    // Constant-time by its own word, so every level runs, with the plain
    // control.
    assert_eq!(copies.len(), 2);
    assert!(copies.iter().all(|result| result.control.is_some()));
    assert_eq!(condition(copies[0], "subject"), "copy");
    // The counter did not move between the two readings.
    assert_eq!(of(&report.results, Arm::BtrfsSnapshot, "create.net_requests")[0].value, 0.0);
    rig.close().unwrap();
    assert_eq!(support::leftovers(&fixture.control_dir()), Vec::<std::path::PathBuf>::new());

    // A creation that fails is an error with the command's own words,
    // and nothing is left behind.
    let broken = specs.join("broken.toml");
    std::fs::write(
        &broken,
        "arm = \"btrfs_snapshot\"\ncreate = 'echo the disk is on fire >&2; exit 3'\nremove = 'true'\n",
    )
    .unwrap();
    let mut config = fixture.config();
    config.subject_specs = vec![broken];
    let rig = Rig::open(config).unwrap();
    let error = workload::by_id(ids::R0).unwrap().run(&rig).unwrap_err();
    assert!(
        matches!(&error, BenchError::Subject { subject, step: "create", detail }
            if subject == "broken" && detail.contains("the disk is on fire")),
        "{error}"
    );
    rig.close().unwrap();
    assert_eq!(support::leftovers(&fixture.control_dir()), Vec::<std::path::PathBuf>::new());

    // A setup that fails ends the run before any workload, and tears
    // down what the subjects before it made.
    let unready = specs.join("unready.toml");
    std::fs::write(
        &unready,
        "arm = \"btrfs_snapshot\"\nsetup = 'exit 9'\ncreate = 'true'\nremove = 'true'\n",
    )
    .unwrap();
    let mut config = fixture.config();
    config.subject_specs = vec![unready];
    let error = Rig::open(config).unwrap_err();
    assert!(matches!(error, BenchError::Subject { step: "setup", .. }), "{error}");
    assert_eq!(support::leftovers(&fixture.control_dir()), Vec::<std::path::PathBuf>::new());

    // An agent that does not answer, a source that is no repository and
    // an unknown workload are errors, not empty reports.
    let mut config = fixture.config();
    config.agent_socket = Some(fixture.tmp.path().join("no-agent.sock"));
    assert!(matches!(Rig::open(config), Err(BenchError::Subject { step: "hello", .. })));
    let mut config = fixture.config();
    config.source = fixture.tmp.path().join("no-such.git");
    assert!(Rig::open(config).is_err());
    assert!(matches!(workload::by_id("no-such-workload"), Err(BenchError::Invalid(_))));
}

#[test]
fn the_ids_and_the_table_agree() {
    let mut sorted = ids::ALL.to_vec();
    sorted.sort_unstable();
    sorted.dedup();
    assert_eq!(sorted.len(), ids::ALL.len(), "an id is listed twice");
    for id in ids::ALL {
        assert_eq!(workload::by_id(id).unwrap().id(), id);
    }
}
