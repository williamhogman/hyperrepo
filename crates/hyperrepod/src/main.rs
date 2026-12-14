//! `hyperrepod`: the node agent.
//!
//! Usage: `hyperrepod [--config <file>]`. Started after `hr-holder` and
//! `snapfs`; see `hyperrepod::agent` for the start sequence.

use std::path::PathBuf;

use anyhow::Context;
use hr_api::Config;

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                config_path = Some(args.next().context("--config needs a file")?.into());
            }
            other => {
                anyhow::bail!("unknown argument {other:?}; usage: hyperrepod [--config <file>]")
            }
        }
    }
    let config = Config::load(config_path.as_deref(), &|name| std::env::var(name).ok())
        .context("load the configuration")?;
    run(&config)
}

/// The agent mounts overlays: it runs on Linux only.
#[cfg(not(target_os = "linux"))]
fn run(config: &Config) -> anyhow::Result<()> {
    anyhow::bail!(
        "hyperrepod runs on Linux only: it would lock {} and listen on {}",
        config.node_layout().agent_lock().display(),
        config.run_layout().agent_socket().display()
    )
}

/// Steps 1 to 9 of start (`hyperrepod::agent`), then serve until a
/// shutdown request.
#[cfg(target_os = "linux")]
fn run(config: &Config) -> anyhow::Result<()> {
    use std::sync::Arc;

    use hr_api::Event;
    use hr_api::event::{EventSink, JsonLinesSink, op};
    use hr_common::Counters;
    use hr_common::clock::Clock;
    use hr_fetch::GrpcUpstream;
    use hr_store::TreeStore;
    use hr_worktree::Lifecycle;
    use hr_worktree::git::SystemGit;
    use hr_worktree::lifecycle::Deps;
    use hr_worktree::mount::linux::KernelMounter;
    use hyperrepod::agent::{Agent, AgentDeps, TierState, lifecycle_events};
    use hyperrepod::clock::SystemClock;
    use hyperrepod::probe::SystemProbe;
    use hyperrepod::snapfs::SnapfsClient;

    let node = config.node_layout();
    let run = config.run_layout();

    // 1. One agent per node state directory.
    let lock_path = node.agent_lock();
    if let Some(parent) = lock_path.parent() {
        std::fs::create_dir_all(parent).with_context(|| format!("create {}", parent.display()))?;
    }
    let lock = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        .with_context(|| format!("open {}", lock_path.display()))?;
    if lock.try_lock().is_err() {
        return Err(hyperrepod::AgentError::AlreadyRunning(lock_path.display().to_string()).into());
    }

    let clock = Arc::new(SystemClock::new().context("read the system clock")?);
    // Every set of the realtime clock ends the epochs bound before it,
    // also one that is undone before anyone reads the clock again.
    std::fs::create_dir_all(&config.node.run_dir)
        .with_context(|| format!("create {}", config.node.run_dir.display()))?;
    clock.watch_steps(&run.clock_steps()).context("start the clock step watch")?;
    let counters = Arc::new(Counters::new());
    let log =
        Arc::new(JsonLinesSink::open(&node.events("hyperrepod")).context("open the event log")?);
    let events: Arc<dyn EventSink> = log.clone();

    // 2. The tree store, read-only: snapfs is its writer and has made it.
    let trees = Arc::new(TreeStore::open_read_only(&node.trees()).with_context(|| {
        format!("open the tree store at {} (snapfs creates it)", node.trees().display())
    })?);
    let mounter = Arc::new(KernelMounter);
    let snapfs = Arc::new(SnapfsClient::new(&run.snapfs_socket()));
    let upstream = Arc::new(
        GrpcUpstream::new(&config.server, &config.repo.name)
            .context("set up the server client")?
            .with_node(&config.node.node_id),
    );
    let lifecycle = Lifecycle::new(Deps {
        config: config.clone(),
        mounter: mounter.clone(),
        git: Arc::new(SystemGit::new(&config.repo.git)),
        trees,
        clock: clock.clone(),
        counters: Arc::clone(&counters),
        events: lifecycle_events(Arc::clone(&events)),
    });
    let probe = Arc::new(SystemProbe::new(config, mounter, snapfs.clone()));
    let agent = Arc::new(Agent::new(AgentDeps {
        config: config.clone(),
        lifecycle,
        upstream,
        snapfs,
        probe,
        clock: clock.clone(),
        counters,
        events: Arc::clone(&events),
    }));
    agent.set_event_log(Arc::clone(&log));

    // 3 to 7. Recovery.
    agent.recover().context("recover the volume")?;

    // 8. Only now can a hook get an answer.
    let listener = hyperrepod::socket::bind(&agent).context("bind the agent socket")?;
    let mut started = Event::ok("hyperrepod", op::PROCESS_START, clock.realtime_ns(), 0);
    started.fields.insert("version".to_owned(), env!("CARGO_PKG_VERSION").into());
    let tier = match agent.tier() {
        TierState::Ready(tier) => tier.name(),
        TierState::Unavailable => "unavailable",
        TierState::Unsupported => "unsupported",
    };
    started.fields.insert("tier".to_owned(), tier.into());
    events.emit(&started);

    // A template worktree of a bake that an earlier agent did not end.
    let _ = hyperrepod::bake::discard_leftovers(&agent);

    // 9. The probe retry, while it is needed, and the background work:
    // the ref watch and its second stage, the mirror upkeep, the reap
    // worker and the background worker. From here on removals are
    // finished by the reap worker, not by the connection threads.
    type Body = fn(&Agent);
    let background: [(&str, Body); 6] = [
        ("hr-probe", Agent::probe_until_settled),
        ("hr-refs", |agent| {
            let _ = hyperrepod::refs::watch(agent);
        }),
        ("hr-warm", |agent| {
            let _ = hyperrepod::refs::warm(agent);
        }),
        ("hr-mirror", hyperrepod::mirror::run),
        ("hr-reap", hyperrepod::reaper::reap_worker),
        ("hr-background", hyperrepod::reaper::work),
    ];
    let mut reap_worker = None;
    for (name, body) in background {
        let agent = Arc::clone(&agent);
        let handle = std::thread::Builder::new()
            .name(name.to_owned())
            .spawn(move || body(&agent))
            .with_context(|| format!("start the {name} thread"))?;
        if name == "hr-reap" {
            reap_worker = Some(handle);
        }
    }

    let served = hyperrepod::socket::serve(&agent, &listener);
    // Removals that were answered are finished before the process goes:
    // the reap worker empties its queue, and what it left for a retry
    // is tried once more here. The other background threads are not
    // waited for: a watch may sit in a stream until its next heartbeat,
    // and a bake that is cut short is undone at the next start.
    if let Some(worker) = reap_worker {
        let _ = worker.join();
    }
    agent.drain_reaps();
    let _ = std::fs::remove_file(run.agent_socket());
    log.close();
    drop(lock);
    served.context("serve the agent socket")
}
