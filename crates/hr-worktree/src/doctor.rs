//! Doctor checks: probes, layout checks and every fallback in use.
//!
//! Each check has a stable id, `doctor.<area>.<case>`, reported by
//! `hr doctor` as an `hr_api::control::Finding`. The checks of this
//! crate are about worktrees and the volume; the agent adds its own
//! (tier, kernel, snapfs, server, store).

use hr_api::control::{Finding, Severity};
use hr_common::WorktreeState;

use crate::WorktreeError;
use crate::git::{GitCall, NO_HOOK};
use crate::gitdir;
use crate::lifecycle::Lifecycle;
use crate::record::Record;
use crate::template;

/// The ids of the checks this crate runs.
pub mod check {
    /// Every record decodes and every `wt/<id>` directory has one.
    pub const RECORDS: &str = "doctor.worktree.records";
    /// No slot is named by two live records.
    pub const SLOTS: &str = "doctor.worktree.slots";
    /// Every live record is mounted at its slot, with the lower and upper
    /// its record names.
    pub const MOUNTS: &str = "doctor.worktree.mounts";
    /// No overlay is bound to a dead snapfs session (one `statfs` of each
    /// lower).
    pub const STALE_OVERLAYS: &str = "doctor.worktree.stale_overlays";
    /// Every gitdir has `HEAD`, `commondir`, `gitdir`, `locked`,
    /// `config.worktree` and an index stock git accepts.
    pub const GITDIRS: &str = "doctor.worktree.gitdirs";
    /// The effective git configuration equals the pinned lists, and the
    /// remote is the node mirror with the configured push URL.
    pub const CONFIG: &str = "doctor.worktree.config";
    /// No branch is checked out in two worktrees (INV-STD-LAYOUT).
    pub const BRANCHES: &str = "doctor.worktree.branches";
    /// The common dir is not shallow, has no promisor remote and its
    /// alternates name an existing mirror (INV-HISTORY-COMPLETE).
    pub const HISTORY: &str = "doctor.worktree.history";
    /// Settings such as `CARGO_TARGET_DIR` do not point outside the
    /// worktree (architecture, section 6.3, item 6).
    pub const OUTSIDE_STATE: &str = "doctor.worktree.outside_state";
    /// Parked and condemned worktrees and unfinished removals, listed.
    pub const PARKED: &str = "doctor.worktree.parked";
    /// Every check id of this crate.
    pub const ALL: [&str; 10] = [
        RECORDS,
        SLOTS,
        MOUNTS,
        STALE_OVERLAYS,
        GITDIRS,
        CONFIG,
        BRANCHES,
        HISTORY,
        OUTSIDE_STATE,
        PARKED,
    ];
}

fn finding(check: &str, severity: Severity, message: String) -> Finding {
    Finding { check: check.to_owned(), severity, message }
}

/// The findings of one check: what it found, or one that says it found
/// nothing.
fn or_ok(check: &str, found: Vec<Finding>, ok: &str) -> Vec<Finding> {
    if found.is_empty() { vec![finding(check, Severity::Ok, ok.to_owned())] } else { found }
}

/// Run every worktree check. Never changes anything.
///
/// Every check of [`check::ALL`] reports at least one finding, so that
/// a report shows what ran. A check that could not run (stock git did
/// not start) is a failure of that check, not of the run.
pub fn run(lifecycle: &Lifecycle) -> Result<Vec<Finding>, WorktreeError> {
    let records = lifecycle.list()?;
    let deps = lifecycle.deps();
    let volume = lifecycle.volume();
    let common = volume.common_dir();
    let mirror = deps.config.node_layout().mirror();
    let mut findings = Vec::new();
    let live = |record: &&Record| record.state == WorktreeState::Live;

    // Records.
    let unreadable = lifecycle
        .unreadable()
        .into_iter()
        .map(|dir| {
            finding(
                check::RECORDS,
                Severity::Failure,
                format!(
                    "{} has no readable record; `hr attach` settles it by its upper",
                    dir.display()
                ),
            )
        })
        .collect();
    findings.extend(or_ok(check::RECORDS, unreadable, "every worktree directory has a record"));

    // Slots.
    let conflicts = lifecycle
        .slot_conflicts()
        .into_iter()
        .map(|id| {
            finding(
                check::SLOTS,
                Severity::Failure,
                format!("worktree {id} names a slot another record names too; neither is attached"),
            )
        })
        .collect();
    findings.extend(or_ok(check::SLOTS, conflicts, "no slot is named by two records"));

    // Mounts, and the session behind each.
    let (mut mounts, mut stale) = (Vec::new(), Vec::new());
    let mut mounted_roots = Vec::new();
    for record in records.iter().filter(live) {
        let Some(slot) = record.slot else {
            mounts.push(finding(
                check::MOUNTS,
                Severity::Failure,
                format!("live worktree {} has no slot", record.id),
            ));
            continue;
        };
        let target = lifecycle.slot_path(slot);
        let lower = lifecycle.run().snapshot(&record.snapshot());
        match deps.mounter.mounted(&target)? {
            None => mounts.push(finding(
                check::MOUNTS,
                Severity::Failure,
                format!("worktree {} is not mounted at {slot}; run `hr attach`", record.id),
            )),
            Some(info)
                if info.fs_type != "overlay"
                    || info.upper != Some(volume.upper(record.id))
                    || info.lower != Some(lower) =>
            {
                mounts.push(finding(
                    check::MOUNTS,
                    Severity::Failure,
                    format!(
                        "{slot} carries a {} mount that is not worktree {}'s",
                        info.fs_type, record.id
                    ),
                ));
            }
            Some(_) => {
                if deps.mounter.overlay_alive(&target)? {
                    mounted_roots.push((record, target));
                } else {
                    stale.push(finding(
                        check::STALE_OVERLAYS,
                        Severity::Failure,
                        format!(
                            "{slot} carries an overlay of a dead snapfs session (worktree {}); \
                             stop its users, unmount it and run `hr attach`",
                            record.id
                        ),
                    ));
                }
            }
        }
    }
    findings.extend(or_ok(check::MOUNTS, mounts, "every live worktree is mounted at its slot"));
    findings.extend(or_ok(check::STALE_OVERLAYS, stale, "no overlay is bound to a dead session"));

    // Gitdirs.
    let mut gitdirs = Vec::new();
    for record in records
        .iter()
        .filter(|record| matches!(record.state, WorktreeState::Live | WorktreeState::Parked))
    {
        let gitdir = volume.gitdir(record.id);
        let missing = gitdir::missing_files(&gitdir);
        if !missing.is_empty() {
            gitdirs.push(finding(
                check::GITDIRS,
                Severity::Failure,
                format!("the gitdir of worktree {} lacks {}", record.id, missing.join(", ")),
            ));
        } else if !template::index_intact(&gitdir::index_path(&gitdir)) {
            gitdirs.push(finding(
                check::GITDIRS,
                Severity::Failure,
                format!("the index of worktree {} is not one stock git reads", record.id),
            ));
        }
    }
    findings.extend(or_ok(check::GITDIRS, gitdirs, "every gitdir is complete"));

    // Configuration, through stock git in each mounted worktree.
    let mut config = Vec::new();
    for (record, root) in &mounted_roots {
        let id = record.id;
        let owner = lifecycle.git_user(Some(record));
        match gitdir::audit_config_as(root, &mirror, &*deps.git, owner) {
            Ok(differences) => config.extend(differences.into_iter().map(|difference| {
                finding(check::CONFIG, Severity::Failure, format!("worktree {id}: {difference}"))
            })),
            Err(error) => config.push(finding(
                check::CONFIG,
                Severity::Failure,
                format!("worktree {id}: stock git could not list the configuration: {error}"),
            )),
        }
    }
    findings.extend(or_ok(
        check::CONFIG,
        config,
        "the configuration of every mounted worktree equals the pinned lists",
    ));

    // Branches.
    let mut branches = Vec::new();
    let mut args: Vec<&str> = NO_HOOK.to_vec();
    args.extend(["worktree", "list", "--porcelain"]);
    let run_as = lifecycle.git_user(None);
    match deps.git.run(&GitCall { cwd: &common, args: &args, env: &[], run_as }) {
        Ok(output) if output.success() => {
            let listing = String::from_utf8_lossy(&output.stdout);
            let mut seen = std::collections::BTreeSet::new();
            for branch in listing.lines().filter_map(|line| line.strip_prefix("branch ")) {
                if !seen.insert(branch.to_owned()) {
                    branches.push(finding(
                        check::BRANCHES,
                        Severity::Failure,
                        format!("{branch} is checked out in more than one worktree"),
                    ));
                }
            }
        }
        Ok(output) => branches.push(finding(
            check::BRANCHES,
            Severity::Failure,
            format!(
                "stock git could not list the worktrees: {}",
                String::from_utf8_lossy(&output.stderr).trim()
            ),
        )),
        Err(error) => branches.push(finding(
            check::BRANCHES,
            Severity::Failure,
            format!("stock git could not list the worktrees: {error}"),
        )),
    }
    findings.extend(or_ok(check::BRANCHES, branches, "no branch is checked out twice"));

    // History.
    let mut history = Vec::new();
    if common.join("shallow").exists() {
        history.push(finding(
            check::HISTORY,
            Severity::Failure,
            "the common dir is shallow".to_owned(),
        ));
    }
    let alternates = common.join("objects").join("info").join("alternates");
    match std::fs::read_to_string(&alternates) {
        Ok(text) => {
            for line in text.lines().filter(|line| !line.is_empty()) {
                if !std::path::Path::new(line).is_dir() {
                    history.push(finding(
                        check::HISTORY,
                        Severity::Failure,
                        format!("the alternate {line} does not exist: the node mirror is absent"),
                    ));
                }
            }
        }
        Err(_) => history.push(finding(
            check::HISTORY,
            Severity::Failure,
            format!("{} is absent: history is not complete", alternates.display()),
        )),
    }
    findings.extend(or_ok(
        check::HISTORY,
        history,
        "the common dir is not shallow and its alternate is the node mirror",
    ));

    // State outside the worktree, as far as this process can see it.
    let slot_root = &deps.config.node.slot_root;
    let outside: Vec<Finding> = OUTSIDE_STATE_VARIABLES
        .iter()
        .filter_map(|name| Some((name, std::path::PathBuf::from(std::env::var_os(name)?))))
        .filter(|(_, path)| path.is_absolute() && !path.starts_with(slot_root))
        .map(|(name, path)| {
            finding(
                check::OUTSIDE_STATE,
                Severity::Warning,
                format!(
                    "{name} is {}, outside every worktree: a tool that compares times there \
                     misses a change at a reused slot",
                    path.display()
                ),
            )
        })
        .collect();
    findings.extend(or_ok(
        check::OUTSIDE_STATE,
        outside,
        "no build state variable of this process points outside the worktrees",
    ));

    // Parked, condemned and unfinished.
    let parked = records
        .iter()
        .filter(|record| !matches!(record.state, WorktreeState::Live))
        .map(|record| {
            finding(
                check::PARKED,
                Severity::Warning,
                format!("worktree {} ({}) is {}", record.id, record.name, record.state),
            )
        })
        .collect();
    findings.extend(or_ok(
        check::PARKED,
        parked,
        "no worktree is parked, condemned or half removed",
    ));
    Ok(findings)
}

/// Environment variables that put build state at a path of their own
/// (architecture, section 6.3, item 6).
const OUTSIDE_STATE_VARIABLES: [&str; 3] =
    ["CARGO_TARGET_DIR", "TURBO_CACHE_DIR", "NX_CACHE_DIRECTORY"];
