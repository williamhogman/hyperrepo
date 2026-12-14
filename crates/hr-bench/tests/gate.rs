//! The budgets reader and the gate, on a sample file, on the real
//! contract and on known-bad input (R-TEST-CHECK-THE-CHECKER).

use hr_bench::budget::{State, Tier};
use hr_bench::result::{Arm, Kind, Machine, Percentiles};
use hr_bench::{BenchResult, Budgets, Verdict};

const SAMPLE: &str = include_str!("data/budgets.toml");

fn counter(metric: &str, workload: &str, value: f64) -> BenchResult {
    BenchResult {
        metric: metric.into(),
        value,
        unit: "count".into(),
        kind: Kind::Counter,
        arm: Arm::Hyperrepo,
        workload: workload.into(),
        percentiles: None,
        control: None,
        indication: false,
        cold: Vec::new(),
        conditions: Default::default(),
        commit: "abc".into(),
        machine: Machine { host: "rig".into(), kernel: "7.0".into(), cpus: 12, load1: 30.0 },
        command: "hr-bench run".into(),
        date: "2026-11-19T00:00:00Z".into(),
    }
}

fn clean_run() -> Vec<BenchResult> {
    vec![
        counter("snapfs.roundtrips", "rg-warm", 0.0),
        counter("snapfs.roundtrips", "find-warm", 1.0),
        counter("create.net_requests", "create-warm", 0.0),
    ]
}

#[test]
fn the_sample_parses_with_tiers_states_and_checks() {
    let budgets = Budgets::parse(SAMPLE).unwrap();
    assert_eq!(budgets.budget.len(), 4);
    let warm = &budgets.budget["B-SAMPLE-ROUNDTRIPS"];
    assert_eq!((warm.tier, warm.state, warm.check.len()), (Tier::EveryChange, State::Enforced, 2));
    assert_eq!(budgets.budget["B-SAMPLE-LATENCY"].check[0].p99, Some(11.0));
    assert!(budgets.budget["B-SAMPLE-PROSE"].check.is_empty());
}

#[test]
fn the_real_contract_parses() {
    let path = concat!(env!("CARGO_MANIFEST_DIR"), "/../../bench/budgets.toml");
    let text = std::fs::read_to_string(path).unwrap();
    let budgets = Budgets::parse(&text).unwrap();
    assert!(!budgets.budget.is_empty());
    // Nothing in the contract can gate before it has a machine-readable
    // check and a gate.
    for (id, budget) in &budgets.budget {
        if budget.check.is_empty() {
            assert_ne!(budget.state, State::Enforced, "{id}");
            assert_eq!(budget.judge(&clean_run()), Verdict::Unchecked, "{id}");
        }
    }
}

#[test]
fn an_enforced_budget_gates_and_a_target_only_reports() {
    let budgets = Budgets::parse(SAMPLE).unwrap();
    let (verdicts, failed) = budgets.gate(Tier::EveryChange, &clean_run());
    assert!(!failed);
    assert_eq!(verdicts["B-SAMPLE-ROUNDTRIPS"], Verdict::Met);
    assert_eq!(verdicts["B-SAMPLE-PROSE"], Verdict::Unchecked);

    // One round trip on the warm path fails the change.
    let mut bad = clean_run();
    bad[0].value = 1.0;
    bad[2].value = 3.0;
    let (verdicts, failed) = budgets.gate(Tier::EveryChange, &bad);
    assert!(failed);
    assert_eq!(
        verdicts["B-SAMPLE-ROUNDTRIPS"],
        Verdict::Exceeded {
            metric: "snapfs.roundtrips".into(),
            limit: "max",
            allowed: 0.0,
            measured: 1.0
        }
    );
    // The target budget is exceeded and reported, and does not gate.
    assert!(matches!(verdicts["B-SAMPLE-NET"], Verdict::Exceeded { .. }));
    let mut only_target = clean_run();
    only_target[2].value = 3.0;
    assert!(!budgets.gate(Tier::EveryChange, &only_target).1);

    // A counter the product does not export fails its enforced budget:
    // the find pass is absent here.
    let (verdicts, failed) = budgets.gate(Tier::EveryChange, &clean_run()[..1]);
    assert!(failed);
    assert_eq!(
        verdicts["B-SAMPLE-ROUNDTRIPS"],
        Verdict::Missing { metric: "snapfs.roundtrips".into() }
    );

    // A second, worse result for the same check decides.
    let mut twice = clean_run();
    twice.push(counter("snapfs.roundtrips", "rg-warm", 5.0));
    assert!(budgets.gate(Tier::EveryChange, &twice).1);
}

#[test]
fn percentile_limits_read_the_distribution() {
    let budgets = Budgets::parse(SAMPLE).unwrap();
    let mut result = counter("create.wall_ms", "create-warm", 2.0);
    result.kind = Kind::WallClock;
    result.unit = "ms".into();
    result.percentiles =
        Some(Percentiles { samples: 100, p50: 2.0, p99: 12.0, min: 1.0, max: 20.0 });
    let verdict = budgets.budget["B-SAMPLE-LATENCY"].judge(&[result]);
    assert_eq!(
        verdict,
        Verdict::Exceeded {
            metric: "create.wall_ms".into(),
            limit: "p99",
            allowed: 11.0,
            measured: 12.0
        }
    );
}

#[test]
fn files_that_break_a_rule_are_refused() {
    let base = "metric = \"m\"\nthreshold = \"t\"\nworkload = \"w\"\nbasis = \"b\"\n";
    let cases = [
        // A check of an every-change budget must be a counter.
        format!(
            "[budget.B-X]\n{base}tier = \"every-change\"\nstate = \"target\"\n[[budget.B-X.check]]\nmetric = \"m\"\nworkload = \"w\"\np50 = 1.0\n"
        ),
        // An enforced budget names its gate.
        format!(
            "[budget.B-X]\n{base}tier = \"on-demand\"\nstate = \"enforced\"\n[[budget.B-X.check]]\nmetric = \"m\"\nworkload = \"w\"\nmax = 1\n"
        ),
        // An enforced budget needs a check.
        format!(
            "[budget.B-X]\n{base}tier = \"on-demand\"\nstate = \"enforced\"\ngate = \"hr-bench gate\"\n"
        ),
        // A check has a limit.
        format!(
            "[budget.B-X]\n{base}tier = \"on-demand\"\nstate = \"target\"\n[[budget.B-X.check]]\nmetric = \"m\"\nworkload = \"w\"\n"
        ),
        // Ids start with B-.
        format!("[budget.CREATE]\n{base}tier = \"on-demand\"\nstate = \"target\"\n"),
        // Unknown keys are typos.
        format!(
            "[budget.B-X]\n{base}tier = \"on-demand\"\nstate = \"target\"\nthreshhold = \"t\"\n"
        ),
        // A required field is required.
        "[budget.B-X]\nmetric = \"m\"\ntier = \"on-demand\"\nstate = \"target\"\n".to_owned(),
    ];
    for case in cases {
        assert!(Budgets::parse(&case).is_err(), "{case}");
    }
}
