//! Property tests: random sequences of tree changes, git commands, clock
//! steps, reboots, restarts and forks, from a fixed seed. After every
//! git command the model compares status and the index with the plain
//! twin (INV-NO-BLINDNESS, INV-UNTRACKED-CACHE).
//!
//! A sequence is drawn as numbers and resolved against the tree as it is
//! when the step runs ("the third file", "the second directory"), so
//! that most steps apply and a failing sequence shrinks. A failure
//! prints the steps it ran in their resolved form, ready to be pasted
//! into a directed test (R-TEST-SHRINK-AND-KEEP).
//!
//! `HR_TRACK_MODEL_CASES` sets the number of sequences of the main
//! property (default 2,000); `PROPTEST_RNG_SEED` another seed.

use std::cell::Cell;
use std::collections::BTreeSet;

use hr_track::rules::RuleOptions;
use proptest::prelude::*;
use proptest::test_runner::{Config as RunnerConfig, RngSeed, TestCaseError, TestRunner};

use super::agent::Mutation;
use super::git::{Cmd, Hook, Mode};
use super::sim::{Config, Sim, Step, describe, p, tree};
use super::world::{FsOp, Node, P, join};

/// The seed of the model's random runs: "hr-track".
const SEED: u64 = 0x6872_2d74_7261_636b;

fn runner(cases: u32) -> TestRunner {
    let base = RunnerConfig::default();
    let rng_seed =
        if base.rng_seed == RngSeed::Random { RngSeed::Fixed(SEED) } else { base.rng_seed };
    TestRunner::new(RunnerConfig {
        cases,
        rng_seed,
        failure_persistence: None,
        max_shrink_iters: 4_000,
        ..base
    })
}

/// A file system operation, before it is resolved.
#[derive(Debug, Clone)]
enum DrawFs {
    Create { dir: u16, name: u8, replace: bool },
    Rewrite { file: u16, replace: bool },
    Delete { file: u16 },
    Mkdir { dir: u16, name: u8 },
    RemoveTree { dir: u16 },
    RenameFile { file: u16, dir: u16, name: u8 },
    RenameDir { from: u16, dir: u16, name: u8 },
    CopyUp { file: u16 },
    SetIgnore { name: u8, on: bool },
}

#[derive(Debug, Clone)]
enum DrawCmd {
    Status { flag_all: bool },
    Refresh,
    AddUpdate,
    AddAll,
    Add { file: u16 },
    AddTracked { tracked: u16 },
    RmCached { tracked: u16 },
    Checkout { write: Vec<(bool, u16, u8)>, delete: Vec<u16>, force: bool },
}

#[derive(Debug, Clone)]
enum Draw {
    Fs(DrawFs),
    Wait(u8),
    Git { cmd: DrawCmd, hook: u8, cache_off: bool, persist: bool, during: Vec<DrawFs> },
    ClockStep(u8),
    Reboot(bool),
    Reattach(bool),
    AgentRestart,
    Fork(bool),
}

const NAMES: &[&str] = &["a", "b", "c", "nm", "-x", "f", "g", "t", ".gitignore"];
/// Waits: within the stamp slack, around a coarse tick, and well apart.
const WAITS: &[u64] =
    &[1, 40_000, 200_000, 1_000_000, 4_000_000, 4_000_000, 10_000_000, 10_000_000, 1_000_000_000];
const CLOCK_STEPS: &[i64] =
    &[-30_000, -60_000, -5_000_000, -2_000_000_000, 5_000_000, 3_600_000_000_000];

fn pick<T: Clone>(list: &[T], at: u16) -> Option<T> {
    (!list.is_empty()).then(|| list[usize::from(at) % list.len()].clone())
}

fn name_of(at: u8) -> P {
    p(NAMES[usize::from(at) % NAMES.len()])
}

/// The directories of the twin, the root first, down to three levels.
/// Every other directory is listed three times, so that a draw lands in
/// the root less often: a change there is answered `/`, and a run that
/// is mostly `/` tests little else.
fn directories(sim: &Sim) -> Vec<P> {
    let mut out = vec![Vec::new()];
    for _ in 0..3 {
        out.extend(nested_directories(sim));
    }
    out
}

fn nested_directories(sim: &Sim) -> Vec<P> {
    let mut out = Vec::new();
    out.extend(
        sim.world
            .plain
            .iter()
            .filter(|(path, node)| {
                matches!(node, Node::Dir(_)) && path.iter().filter(|b| **b == b'/').count() < 3
            })
            .map(|(path, _)| path.clone()),
    );
    out
}

fn files(sim: &Sim) -> Vec<P> {
    sim.world
        .plain
        .iter()
        .filter(|(_, node)| matches!(node, Node::File(_)))
        .map(|(path, _)| path.clone())
        .collect()
}

fn resolve_fs(draw: &DrawFs, sim: &Sim) -> Option<FsOp> {
    let dirs = directories(sim);
    let files = files(sim);
    Some(match draw {
        DrawFs::Create { dir, name, replace } => {
            let path = join(&pick(&dirs, *dir)?, &name_of(*name));
            if *replace { FsOp::Replace(path) } else { FsOp::Write(path) }
        }
        DrawFs::Rewrite { file, replace } => {
            let path = pick(&files, *file)?;
            if *replace { FsOp::Replace(path) } else { FsOp::Write(path) }
        }
        DrawFs::Delete { file } => FsOp::Delete(pick(&files, *file)?),
        DrawFs::Mkdir { dir, name } => FsOp::Mkdir(join(&pick(&dirs, *dir)?, &name_of(*name))),
        DrawFs::RemoveTree { dir } => FsOp::RemoveTree(pick(&nested_directories(sim), *dir)?),
        DrawFs::RenameFile { file, dir, name } => {
            FsOp::RenameFile(pick(&files, *file)?, join(&pick(&dirs, *dir)?, &name_of(*name)))
        }
        DrawFs::RenameDir { from, dir, name } => {
            let from = pick(&nested_directories(sim), *from)?;
            FsOp::RenameDir(from, join(&pick(&dirs, *dir)?, &name_of(*name)))
        }
        DrawFs::CopyUp { file } => FsOp::CopyUp(pick(&files, *file)?),
        DrawFs::SetIgnore { name, on } => {
            FsOp::SetIgnore(p(if *name % 2 == 0 { "nm" } else { "c" }), *on)
        }
    })
}

fn resolve(draw: &Draw, sim: &Sim) -> Option<Step> {
    Some(match draw {
        Draw::Fs(op) => Step::Fs(resolve_fs(op, sim)?),
        Draw::Wait(at) => Step::Wait(WAITS[usize::from(*at) % WAITS.len()]),
        Draw::ClockStep(at) => Step::ClockJump(CLOCK_STEPS[usize::from(*at) % CLOCK_STEPS.len()]),
        Draw::Reboot(lose) => Step::Reboot { lose: *lose },
        Draw::Reattach(lose) => Step::Reattach { lose: *lose },
        Draw::AgentRestart => Step::AgentRestart,
        Draw::Fork(reset_token) => Step::Fork { reset_token: *reset_token },
        Draw::Git { cmd, hook, cache_off, persist, during } => {
            let tracked: Vec<P> = sim.git.twin.keys().cloned().collect();
            let files = files(sim);
            let cmd = match cmd {
                DrawCmd::Status { flag_all } => Cmd::Status { flag_all: *flag_all },
                DrawCmd::Refresh => Cmd::Refresh,
                DrawCmd::AddUpdate => Cmd::AddUpdate,
                DrawCmd::AddAll => Cmd::AddAll,
                DrawCmd::Add { file } => Cmd::Add(pick(&files, *file)?),
                DrawCmd::AddTracked { tracked: at } => Cmd::Add(pick(&tracked, *at)?),
                DrawCmd::RmCached { tracked: at } => Cmd::RmCached(pick(&tracked, *at)?),
                DrawCmd::Checkout { write, delete, force } => {
                    let dirs = directories(sim);
                    let mut written = BTreeSet::new();
                    for (new, at, name) in write {
                        let path = if *new {
                            join(&pick(&dirs, *at)?, &name_of(*name))
                        } else {
                            pick(&tracked, *at)?
                        };
                        written.insert(path);
                    }
                    let deleted: BTreeSet<P> = delete
                        .iter()
                        .filter_map(|at| pick(&tracked, *at))
                        .filter(|path| !written.contains(path))
                        .collect();
                    Cmd::Checkout {
                        write: written.into_iter().collect(),
                        delete: deleted.into_iter().collect(),
                        force: *force,
                    }
                }
            };
            let hook = match hook % 32 {
                0 => Hook::Fails,
                1 => Hook::Off,
                _ => Hook::Asked,
            };
            let during = during.iter().filter_map(|op| resolve_fs(op, sim)).collect();
            Step::Git { cmd, hook, cache_off: *cache_off, persist: *persist, during }
        }
    })
}

fn draw_fs() -> impl Strategy<Value = DrawFs> {
    prop_oneof![
        5 => (any::<u16>(), any::<u8>(), any::<bool>())
            .prop_map(|(dir, name, replace)| DrawFs::Create { dir, name, replace }),
        4 => (any::<u16>(), any::<bool>())
            .prop_map(|(file, replace)| DrawFs::Rewrite { file, replace }),
        4 => any::<u16>().prop_map(|file| DrawFs::Delete { file }),
        3 => (any::<u16>(), any::<u8>()).prop_map(|(dir, name)| DrawFs::Mkdir { dir, name }),
        2 => any::<u16>().prop_map(|dir| DrawFs::RemoveTree { dir }),
        2 => (any::<u16>(), any::<u16>(), any::<u8>())
            .prop_map(|(file, dir, name)| DrawFs::RenameFile { file, dir, name }),
        2 => (any::<u16>(), any::<u16>(), any::<u8>())
            .prop_map(|(from, dir, name)| DrawFs::RenameDir { from, dir, name }),
        1 => any::<u16>().prop_map(|file| DrawFs::CopyUp { file }),
        1 => (any::<u8>(), any::<bool>()).prop_map(|(name, on)| DrawFs::SetIgnore { name, on }),
    ]
}

fn draw_cmd() -> impl Strategy<Value = DrawCmd> {
    let checkout = (
        prop::collection::vec((any::<bool>(), any::<u16>(), any::<u8>()), 0..3),
        prop::collection::vec(any::<u16>(), 0..2),
        prop::bool::weighted(0.3),
    )
        .prop_map(|(write, delete, force)| DrawCmd::Checkout { write, delete, force });
    prop_oneof![
        10 => prop::bool::weighted(0.15).prop_map(|flag_all| DrawCmd::Status { flag_all }),
        2 => Just(DrawCmd::Refresh),
        2 => Just(DrawCmd::AddUpdate),
        2 => Just(DrawCmd::AddAll),
        2 => any::<u16>().prop_map(|file| DrawCmd::Add { file }),
        1 => any::<u16>().prop_map(|tracked| DrawCmd::AddTracked { tracked }),
        1 => any::<u16>().prop_map(|tracked| DrawCmd::RmCached { tracked }),
        2 => checkout,
    ]
}

fn draw() -> impl Strategy<Value = Draw> {
    let git = (
        draw_cmd(),
        any::<u8>(),
        prop::bool::weighted(0.04),
        prop::bool::weighted(0.85),
        prop_oneof![
            4 => Just(Vec::new()),
            1 => prop::collection::vec(draw_fs(), 1..3),
        ],
    )
        .prop_map(|(cmd, hook, cache_off, persist, during)| Draw::Git {
            cmd,
            hook,
            cache_off,
            persist,
            during,
        });
    prop_oneof![
        40 => draw_fs().prop_map(Draw::Fs),
        28 => any::<u8>().prop_map(Draw::Wait),
        30 => git,
        1 => any::<u8>().prop_map(Draw::ClockStep),
        1 => prop_oneof![
            any::<bool>().prop_map(Draw::Reboot),
            any::<bool>().prop_map(Draw::Reattach),
            Just(Draw::AgentRestart),
            any::<bool>().prop_map(Draw::Fork),
        ],
    ]
}

fn lowers() -> Vec<Vec<&'static str>> {
    vec![
        vec![
            ".gitignore",
            "top",
            "a/",
            "a/b/",
            "a/b/t",
            "a/b/sub/",
            "a/b/sub/s",
            "a/c/",
            "a/c/x",
            "d/",
            "d/x",
            "e/",
            "e/f/",
            "e/f/g/",
            "e/f/g/t1",
        ],
        vec![
            ".gitignore",
            "f",
            "a/",
            "a/f",
            "a/g",
            "a/b/",
            "a/b/f",
            "a/b/c/",
            "a/b/c/g",
            "b/",
            "b/f",
            "c/",
            "c/a/",
            "c/a/f",
            "nm/",
            "nm/f",
            "-x/",
            "-x/g",
        ],
        vec![".gitignore", "a/", "a/f"],
    ]
}

fn config(mutation: Option<Mutation>) -> impl Strategy<Value = Config> {
    (
        0usize..3,
        0u8..4,
        any::<bool>(),
        prop_oneof![Just(1u64), Just(1_000_000), Just(4_000_000)],
        any::<bool>(),
    )
        .prop_map(move |(lower, ignored, all, tick, probe_every_query)| Config {
            lower: tree(&lowers()[lower]),
            ignored: [(ignored & 1 != 0, "nm"), (ignored & 2 != 0, "c")]
                .into_iter()
                .filter(|(on, _)| *on)
                .map(|(_, name)| p(name))
                .collect(),
            mode: if all { Mode::All } else { Mode::Normal },
            tick,
            options: RuleOptions { probe_every_query },
            mutation,
        })
}

/// What a set of random runs did.
#[derive(Debug, Default)]
struct Totals {
    cases: Cell<u64>,
    steps: Cell<u64>,
    compared: Cell<u64>,
    queries: Cell<u64>,
    everything: Cell<u64>,
    empty: Cell<u64>,
    verdict_rounds: Cell<u64>,
    epochs: Cell<u64>,
    stock_phantoms: Cell<u64>,
    not_honoured: [Cell<u64>; 5],
}

/// Run one drawn sequence. `Err` carries the resolved steps.
fn run_case(config: &Config, draws: &[Draw], totals: &Totals) -> Result<(), String> {
    let mut sim = Sim::new(config);
    let mut ran = Vec::new();
    let add = |cell: &Cell<u64>, n: u64| cell.set(cell.get() + n);
    for draw in draws {
        let Some(step) = resolve(draw, &sim) else { continue };
        let outcome = sim.step(&step);
        ran.push(step);
        if let Err(violation) = outcome {
            let text = |name: &P| String::from_utf8_lossy(name).into_owned();
            return Err(format!(
                "{}\nconfig: mode {:?}, tick {} ns, {:?}, ignored {:?}\nlower: {:?}\nsteps:\n  {}",
                violation.0,
                config.mode,
                config.tick,
                config.options,
                config.ignored.iter().map(text).collect::<Vec<_>>(),
                config.lower.keys().map(text).collect::<Vec<_>>(),
                ran.iter().map(describe).collect::<Vec<_>>().join("\n  "),
            ));
        }
    }
    add(&totals.cases, 1);
    add(&totals.steps, ran.len() as u64);
    add(&totals.compared, sim.compared);
    add(&totals.queries, sim.agent.stats.queries);
    add(&totals.everything, sim.agent.stats.everything);
    add(&totals.empty, sim.agent.stats.empty);
    add(&totals.verdict_rounds, sim.agent.stats.verdict_rounds);
    add(&totals.epochs, sim.agent.stats.epochs);
    add(&totals.stock_phantoms, sim.git.stock_phantoms);
    for (cell, count) in totals.not_honoured.iter().zip(sim.agent.stats.not_honoured) {
        add(cell, count);
    }
    Ok(())
}

fn explore(cases: u32, mutation: Option<Mutation>) -> (Result<(), String>, Totals) {
    let totals = Totals::default();
    let strategy = (config(mutation), prop::collection::vec(draw(), 1..120));
    let outcome = runner(cases).run(&strategy, |(config, draws)| {
        run_case(&config, &draws, &totals).map_err(TestCaseError::fail)
    });
    (outcome.map_err(|error| error.to_string()), totals)
}

fn cases_from_env(default: u32) -> u32 {
    std::env::var("HR_TRACK_MODEL_CASES").ok().and_then(|text| text.parse().ok()).unwrap_or(default)
}

#[test]
fn random_sequences_never_differ_from_the_plain_twin() {
    let cases = cases_from_env(2_000);
    let (outcome, totals) = explore(cases, None);
    if let Err(error) = outcome {
        panic!("{error}");
    }
    println!(
        "MODEL seed {SEED:#x}: {} sequences, {} steps, {} git commands compared with the twin, \
         {} hook queries ({} answered /, {} empty), tokens not honoured {:?} \
         (empty, unparsable, other worktree, epoch, future), {} verdict rounds, {} new epochs, \
         {} statuses with stock git's stale directory after / or a failed hook",
        totals.cases.get(),
        totals.steps.get(),
        totals.compared.get(),
        totals.queries.get(),
        totals.everything.get(),
        totals.empty.get(),
        totals.not_honoured.iter().map(Cell::get).collect::<Vec<_>>(),
        totals.verdict_rounds.get(),
        totals.epochs.get(),
        totals.stock_phantoms.get(),
    );
    // The run exercised what it is there for.
    assert_eq!(totals.cases.get(), u64::from(cases));
    assert!(totals.compared.get() > u64::from(cases));
    assert!(totals.everything.get() > 0 && totals.empty.get() > 0);
    assert!(totals.verdict_rounds.get() > 0 && totals.epochs.get() > 0);
}

/// The random runs find broken rules by themselves, not only through
/// the hand-made sequences of `mutants`. (A repair token read as plain,
/// a kept epoch, a kept verdict and a worktree found by the token need
/// sequences of a shape these draws seldom make; `mutants` has one for
/// each.)
#[test]
fn random_sequences_catch_a_broken_rule() {
    for mutation in [Mutation::NoUpperPaths, Mutation::NoProbes, Mutation::NoPrefixes] {
        let (outcome, totals) = explore(3_000, Some(mutation));
        assert!(outcome.is_err(), "{mutation:?} survived {} random sequences", totals.cases.get());
    }
}
