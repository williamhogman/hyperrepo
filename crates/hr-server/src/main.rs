//! `hyperrepo-server`.
//!
//! Usage: `hyperrepo-server [--config <file>]`.
//!
//! Start: load the configuration; open the store for writing; replay the
//! ref log and the lease table; start the mirror poller and the gRPC
//! server on `service.listen`. Threads: a tokio runtime for the gRPC
//! server (many nodes, long streams), one plain thread for upkeep, one
//! for ingest (started at the first commit), blocking threads for git
//! subprocesses and store walks.
//!
//! Stop: on SIGINT or SIGTERM the gRPC server takes no new call and
//! ends when the calls in flight end or its grace period passes; upkeep
//! ends after the pass it is in and the ingest worker after the commit
//! it is in, and a git process either of them waits for is stopped, so
//! that neither waits for an upstream that does not answer. A git that
//! is writing refs ends that first (`hr_server::mirror`).

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use anyhow::Context;
use hr_api::Config;
use hr_api::event::{Event, EventSink, JsonLinesSink, op};
use hr_server::server::{Server, ServerOptions, bind, runtime};
use tokio::signal::unix::{SignalKind, signal};

fn main() -> anyhow::Result<()> {
    let mut args = std::env::args().skip(1);
    let mut config_path: Option<PathBuf> = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                config_path = Some(args.next().context("--config needs a file")?.into());
            }
            other => {
                anyhow::bail!(
                    "unknown argument {other:?}; usage: hyperrepo-server [--config <file>]"
                )
            }
        }
    }
    let config = Config::load(config_path.as_deref(), &|name| std::env::var(name).ok())
        .context("load the configuration")?;
    anyhow::ensure!(
        !config.service.upstream.is_empty(),
        "service.upstream is not set: the server has nothing to mirror"
    );
    let options = ServerOptions::from_config(&config);
    let limits = options.limits;
    let sink = Arc::new(JsonLinesSink::open(&options.events_path()).context("open the event log")?);
    let events: Arc<dyn EventSink> = sink.clone();
    let server = Arc::new(
        Server::open(options, Arc::clone(&events))
            .with_context(|| format!("open {}", config.service.state_dir.display()))?,
    );
    // A blocking thread for every place of the service: see
    // `hr_server::service`.
    let runtime = runtime(&limits).build().context("start the runtime")?;

    let upkeep = {
        let server = Arc::clone(&server);
        let interval = Duration::from_millis(config.service.poll_interval_ms.max(1));
        std::thread::Builder::new()
            .name("hr-upkeep".into())
            .spawn(move || server.run_upkeep(interval))
            .context("start the upkeep thread")?
    };
    let mut started = Event::ok(hr_server::PROCESS, op::PROCESS_START, unix_ns(), 0);
    started.fields.insert("version".into(), env!("CARGO_PKG_VERSION").into());
    started.fields.insert("listen".into(), config.service.listen.as_str().into());
    events.emit(&started);

    let served = runtime.block_on(async {
        let listener = bind(&config.service.listen).await?;
        let mut interrupt = signal(SignalKind::interrupt())?;
        let mut terminate = signal(SignalKind::terminate())?;
        let stop = async move {
            let (interrupted, terminated) = (interrupt.recv(), terminate.recv());
            tokio::pin!(interrupted, terminated);
            std::future::poll_fn(|context| {
                if interrupted.as_mut().poll(context).is_ready()
                    || terminated.as_mut().poll(context).is_ready()
                {
                    std::task::Poll::Ready(())
                } else {
                    std::task::Poll::Pending
                }
            })
            .await;
        };
        anyhow::Ok(server.serve(listener, stop).await?)
    });

    server.stop();
    // A panic in the upkeep thread has already printed itself.
    let _ = upkeep.join();
    drop(server);
    sink.close();
    served.context("serve")
}

fn unix_ns() -> u64 {
    let now =
        std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap_or_default();
    u64::try_from(now.as_nanos()).unwrap_or(u64::MAX)
}
