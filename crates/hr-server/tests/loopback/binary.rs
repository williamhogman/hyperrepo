//! The binary: a configuration file in, a served repository out, and a
//! clean stop on a signal.

use std::path::{Path, PathBuf};
use std::process::{Child, Command, Output, Stdio};
use std::time::{Duration, Instant};

use hr_api::event::{op, read_events};
use hr_proto::v1::hyperrepo_client::HyperrepoClient;
use hr_proto::v1::{IngestState, ResolveRefRequest, WatchRefsRequest};
use hr_server::mirror::Mirror;
use hr_server::server::STOP_GRACE;
use tonic::transport::Channel;

use crate::bounds::Silent;
use crate::support::{Rig, oid_of, versioned};

/// How long a stop may take: the grace period of the calls in flight
/// (`STOP_GRACE`), and what a shared machine adds to ending two threads
/// and a process. A server that waited for a fetch or for a node would
/// take minutes.
const STOP_WITHIN: Duration = Duration::from_secs(STOP_GRACE.as_secs() + 15);

/// Send `signal` to the server and wait for its exit. `None` when it
/// has not ended within [`STOP_WITHIN`]; the process is killed then.
fn stop_with(mut server: Child, signal: &str) -> Option<(Output, Duration)> {
    let asked = Instant::now();
    let sent = Command::new("kill").args([signal, &server.id().to_string()]).status().unwrap();
    assert!(sent.success());
    while server.try_wait().unwrap().is_none() {
        if asked.elapsed() > STOP_WITHIN {
            server.kill().unwrap();
            server.wait().unwrap();
            return None;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    let took = asked.elapsed();
    Some((server.wait_with_output().unwrap(), took))
}

const BINARY: &str = env!("CARGO_BIN_EXE_hyperrepo-server");

/// The binary with nothing inherited but the path git is found on.
fn binary() -> Command {
    let mut command = Command::new(BINARY);
    command
        .env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

/// A binary that is serving, a client that talks to it, and its state
/// directory.
struct Served {
    server: Child,
    client: HyperrepoClient<Channel>,
    state: PathBuf,
}

/// Start the binary over `upstream` on a port that is free now, serving
/// a repository named `repository`, and wait until it answers.
/// `prepare` is given the state directory before the binary starts.
///
/// A port that is free now can be taken before the binary binds it:
/// every test server of this process binds a free port too. So a
/// binary that could not listen is started again, on another port and
/// with a state directory of its own, and a server that answers on the
/// port is taken for this binary only when it knows `repository`, a
/// name no other test serves.
fn serve(
    rig: &Rig,
    runtime: &tokio::runtime::Runtime,
    repository: &str,
    upstream: &str,
    prepare: &dyn Fn(&Path),
) -> Served {
    for attempt in 0..20 {
        let state = rig.scratch().join(format!("served-{attempt}"));
        let config = rig.scratch().join(format!("config-{attempt}.toml"));
        prepare(&state);
        // The port is chosen last, right before the binary starts.
        let port = std::net::TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap().port();
        std::fs::write(
            &config,
            format!(
                "[repo]\nname = \"{repository}\"\n[service]\nlisten = \"127.0.0.1:{port}\"\n\
                 state_dir = \"{}\"\nupstream = \"{upstream}\"\n\
                 watched_refs = [\"refs/heads/main\"]\npoll_interval_ms = 50\n\
                 resolve_lfs = false\n",
                state.display(),
            ),
        )
        .unwrap();
        let mut server = binary().arg("--config").arg(&config).spawn().unwrap();
        let deadline = Instant::now() + Duration::from_secs(120);
        let client = runtime.block_on(async {
            loop {
                if server.try_wait().unwrap().is_some() {
                    return None;
                }
                assert!(Instant::now() < deadline, "the server did not come up");
                let address = format!("http://127.0.0.1:{port}");
                if let Ok(mut client) = HyperrepoClient::connect(address).await {
                    let probe =
                        ResolveRefRequest { repository: repository.into(), ..Default::default() };
                    if client.resolve_ref(versioned(probe)).await.is_ok() {
                        return Some(client);
                    }
                }
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        });
        match client {
            Some(client) => return Served { server, client, state },
            None => {
                // The binary ended by itself: only for want of its port.
                let output = server.wait_with_output().unwrap();
                let said = String::from_utf8_lossy(&output.stderr);
                assert!(said.contains("cannot listen"), "the server did not start: {said}");
            }
        }
    }
    panic!("in 20 attempts no free port stayed free until the binary bound it");
}

#[test]
fn the_binary_serves_a_configuration_and_stops_on_a_signal() {
    const REPOSITORY: &str = "served-by-the-binary";
    let rig = Rig::new(71, 12, 2);
    let up = &rig.upstream;
    let upstream = up.dir.to_str().unwrap();
    let first = up.rev("main");
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    // A mirror from an earlier run with a lease ref that no lease holds:
    // the loop's first pass sweeps it.
    let Served { server, mut client, state } =
        serve(&rig, &runtime, REPOSITORY, upstream, &|state| {
            let mirror = Mirror::new(&state.join("mirror.git"), upstream);
            mirror.fetch().unwrap();
            mirror.set_lease_refs(&[(first, true)]).unwrap();
            assert_eq!(mirror.lease_refs().unwrap(), [first]);
        });
    let mirror = Mirror::new(&state.join("mirror.git"), upstream);

    let (second, events) = runtime.block_on(async {
        let request = WatchRefsRequest { repository: REPOSITORY.into(), ..Default::default() };
        let mut watch = client.watch_refs(versioned(request)).await.unwrap().into_inner();
        let mut events = Vec::new();
        // The poll loop finds main by itself, and then a new commit.
        let mut second = None;
        while events.len() < 2 {
            let message = tokio::time::timeout(Duration::from_secs(120), watch.message())
                .await
                .expect("no ref event within two minutes")
                .unwrap()
                .expect("the watch ended");
            if message.r#ref.is_empty() {
                continue;
            }
            events.push(message);
            if second.is_none() {
                second = Some(up.commit_file("docs/pushed.md", b"pushed\n", "a push"));
            }
        }
        (second.unwrap(), events)
    });
    assert_eq!(oid_of(&events[0].new_commit), first);
    assert_eq!(oid_of(&events[1].old_commit), first);
    assert_eq!(oid_of(&events[1].new_commit), second);
    assert_eq!(oid_of(&events[1].root_tree), up.tree_of(&second));

    // SIGTERM: the server ends its watches and exits with success. The
    // connection of this test is still open and nobody reads it any
    // more (its runtime is idle): a node that went quiet. The server
    // waits for it no longer than its grace period.
    let (output, took) = stop_with(server, "-TERM")
        .unwrap_or_else(|| panic!("the server did not stop within {STOP_WITHIN:?} of SIGTERM"));
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    println!("the server stopped {took:?} after SIGTERM");
    drop(runtime);
    assert!(mirror.lease_refs().unwrap().is_empty(), "the first pass swept the stale lease ref");

    // The event log was written out before the exit.
    let log = std::fs::read_to_string(state.join("events/hyperrepo-server.jsonl")).unwrap();
    let logged = read_events(&log).unwrap();
    let count = |name: &str| logged.iter().filter(|event| event.op == name).count();
    assert_eq!(count(op::PROCESS_START), 1);
    assert_eq!(logged.iter().filter(|event| event.commit.is_some()).count(), 2);
    assert!(count(op::MIRROR_UPKEEP) >= 2);
    assert!(logged.iter().all(|event| event.process == "hyperrepo-server"));
}

/// SIGINT while upstream does not answer: the first fetch of the loop
/// hangs, the server serves meanwhile, and it stops all the same. The
/// git process it waits for is stopped with it.
#[test]
fn the_binary_stops_on_sigint_while_its_upstream_does_not_answer() {
    const REPOSITORY: &str = "served-beside-a-silent-upstream";
    let rig = Rig::new(73, 8, 2);
    let silent = Silent::listen();
    let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
    let Served { server, mut client, state } =
        serve(&rig, &runtime, REPOSITORY, &silent.upstream(), &|_| {});
    runtime.block_on(async {
        // It answers while its loop hangs in the fetch: the mirror has
        // nothing yet.
        let request = ResolveRefRequest {
            repository: REPOSITORY.into(),
            refs: vec!["refs/heads/main".into()],
            ..Default::default()
        };
        let answer = client.resolve_ref(versioned(request)).await.unwrap().into_inner();
        assert_eq!(answer.items[0].state, IngestState::Unknown as i32);
    });
    // Time for the loop to be inside its fetch.
    std::thread::sleep(Duration::from_millis(500));
    let (output, took) = stop_with(server, "-INT")
        .unwrap_or_else(|| panic!("the server did not stop within {STOP_WITHIN:?} of SIGINT"));
    assert!(output.status.success(), "{}", String::from_utf8_lossy(&output.stderr));
    println!("the server stopped {took:?} after SIGINT, with a fetch that hung");
    drop(runtime);
    let log = std::fs::read_to_string(state.join("events/hyperrepo-server.jsonl")).unwrap();
    let logged = read_events(&log).unwrap();
    let fetch = logged.iter().find(|event| event.op == op::MIRROR_UPKEEP).unwrap();
    let code = fetch.error.as_ref().map(|error| error.code.as_str());
    assert_eq!(code, Some("server.stopping"), "the fetch that hung ended with the server");
}

#[test]
fn the_binary_refuses_what_it_cannot_run() {
    let rig = Rig::new(72, 8, 2);
    let unknown = binary().arg("--listen").output().unwrap();
    assert!(!unknown.status.success());
    assert!(String::from_utf8_lossy(&unknown.stderr).contains("usage: hyperrepo-server"));

    // No upstream: nothing to mirror.
    let config = rig.scratch().join("config.toml");
    let state = rig.scratch().join("served");
    std::fs::write(&config, format!("[service]\nstate_dir = \"{}\"\n", state.display())).unwrap();
    let no_upstream = binary().arg("--config").arg(&config).output().unwrap();
    assert!(!no_upstream.status.success());
    assert!(String::from_utf8_lossy(&no_upstream.stderr).contains("service.upstream"));
    assert!(!state.exists(), "a server that does not start leaves nothing behind");

    // An unknown key is an error of the configuration, not a default.
    std::fs::write(&config, "[service]\nupstreem = \"x\"\n").unwrap();
    let unknown_key = binary().arg("--config").arg(&config).output().unwrap();
    assert!(!unknown_key.status.success());
}
