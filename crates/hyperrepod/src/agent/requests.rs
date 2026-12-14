//! The request dispatcher: one function per control request.
//!
//! Every request ends with exactly one event. The lifecycle emits the
//! event of a creation, a removal, a fork and an attach; the dispatcher
//! emits `control.request` for everything else, and for a request that
//! was refused before its operation began.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use hr_api::control::{
    AttachRefusal, AttachReply, AttachRequest, CreateReply, CreateRequest, DoctorReport, Finding,
    ForkRequest, HealthReply, HelloReply, PrefetchReply, PrefetchRequest, ProcessCounters,
    RemoveReply, RemoveRequest, Reply, Request, Severity, StatsReply, Step, WorktreeRef,
};
use hr_api::event::step;
use hr_api::snapfs::{EnsureSnapshot, SnapfsReply, SnapfsRequest};
use hr_common::{Counter, ErrorInfo, SnapshotId, View, WorktreeId, WorktreeState};
use hr_core::{Oid, Owner};
use hr_fetch::upstream::{IngestState, RefQuery};
use hr_worktree::lifecycle::{Attached, CreateSpec};
use hr_worktree::{Record, WorktreeError};

use super::{Agent, CreatePrefix, Peer, PrefixGuard, SNAPFS_QUICK, TierState, elapsed_ns, lock};
use crate::AgentError;
use crate::socket::{Lane, lane};

/// What `EnsureSnapshot` is given beyond its own bound, so that the
/// agent hears snapfs's answer and not its own timeout.
const ENSURE_GRACE: Duration = Duration::from_secs(2);

/// Check ids of the agent's own doctor findings.
pub mod check {
    /// Whether snapfs answers.
    pub const SNAPFS: &str = "doctor.agent.snapfs";
    /// Whether the server answered the agent's last call.
    pub const SERVER: &str = "doctor.agent.server";
    /// Whether the overlay attributes of an upper can be read.
    pub const ATTRIBUTES: &str = "doctor.agent.attributes";
    /// Removals that were answered and are not finished.
    pub const REAPS: &str = "doctor.agent.reaps";
}

/// The name of a request in events.
const fn name_of(request: &Request) -> &'static str {
    match request {
        Request::Hello => "hello",
        Request::Create(_) => "create",
        Request::Remove(_) => "remove",
        Request::Fork(_) => "fork",
        Request::Attach(_) => "attach",
        Request::Detach => "detach",
        Request::List => "list",
        Request::Health(_) => "health",
        Request::Prefetch(_) => "prefetch",
        Request::Doctor => "doctor",
        Request::Stats => "stats",
        Request::Shutdown => "shutdown",
    }
}

/// What one request leaves for its event.
#[derive(Debug, Default)]
struct Outcome {
    /// The worktree the request was about, once known.
    worktree: Option<WorktreeId>,
}

/// A base as the caller named it.
#[derive(Debug, Clone, PartialEq, Eq)]
enum Base {
    /// A full commit id.
    Commit(Oid),
    /// A full ref name.
    Ref(String),
}

impl Base {
    /// A base is a full commit id (40 hex digits) or a ref. A ref that
    /// does not start with `refs/` is a branch name.
    fn parse(text: &str) -> Result<Base, AgentError> {
        if text.is_empty() {
            return Err(AgentError::Invalid("the base is empty".to_owned()));
        }
        if let Ok(commit) = text.parse::<Oid>() {
            return Ok(Base::Commit(commit));
        }
        if text.starts_with("refs/") {
            Ok(Base::Ref(text.to_owned()))
        } else {
            Ok(Base::Ref(format!("refs/heads/{text}")))
        }
    }
}

/// A commit that was made mountable for one request or one ref event,
/// and its pin.
pub(crate) struct Ensured<'a> {
    agent: &'a Agent,
    pub(crate) commit: Oid,
    pub(crate) root_tree: Oid,
    pub(crate) net_requests: u64,
    pub(crate) trees_fetched: u64,
    pin: u64,
}

impl Drop for Ensured<'_> {
    /// Release the pin: the commit is live by a record now, or the
    /// request failed. A pin that cannot be released runs out by itself
    /// (`snapfs.pin_ttl_ms`).
    fn drop(&mut self) {
        let _ = self.agent.snapfs(&SnapfsRequest::Unpin { pin: self.pin }, SNAPFS_QUICK);
    }
}

impl Agent {
    /// Answer one control request for a peer. Emits one event per
    /// request. An `Err` goes out as an `Error` frame.
    pub fn handle(&self, request: &Request, peer: Peer) -> Result<Reply, ErrorInfo> {
        let started = Instant::now();
        let mut outcome = Outcome::default();
        let emitted = super::lifecycle_events_emitted();
        let result = self.dispatch(request, peer, started, &mut outcome);
        if let Err(AgentError::Overloaded { .. }) = &result {
            self.deps.counters.inc(Counter::AgentOverloaded);
        }
        // The lifecycle reports a creation, a removal, a fork and an
        // attach itself, when it gets that far.
        if super::lifecycle_events_emitted() == emitted {
            self.emit_request(
                name_of(request),
                peer,
                started,
                outcome.worktree,
                result.as_ref().err(),
            );
        }
        result.map_err(|error| ErrorInfo::of(&error))
    }

    fn dispatch(
        &self,
        request: &Request,
        peer: Peer,
        started: Instant,
        outcome: &mut Outcome,
    ) -> Result<Reply, AgentError> {
        if self.is_shutting_down() {
            return Err(AgentError::ShuttingDown);
        }
        if matches!(
            request,
            Request::Attach(_) | Request::Detach | Request::Prefetch(_) | Request::Shutdown
        ) && peer.uid != 0
        {
            return Err(AgentError::NotPermitted {
                uid: peer.uid,
                what: "use a root-only request",
            });
        }
        // A request that runs git, calls snapfs or the server, or
        // unmounts holds a permit for its whole body. A create takes one
        // only for the part that leaves the agent.
        let _permit = match lane(request) {
            Lane::Slow => Some(self.slow_permit()?),
            Lane::Fast | Lane::SlowWhenCold => None,
        };
        match request {
            Request::Hello => Ok(Reply::Hello(self.hello())),
            Request::Create(create) => self.create(create, peer, started, outcome),
            Request::Remove(remove) => self.remove(remove, peer, outcome),
            Request::Fork(fork) => self.fork(fork, peer, outcome),
            Request::Attach(attach) => self.attach(attach, outcome),
            Request::Detach => self.detach(),
            Request::List => self.list(peer),
            Request::Health(query) => self.health(&query.worktree, peer, outcome),
            Request::Prefetch(prefetch) => self.prefetch(prefetch),
            Request::Doctor => self.doctor(),
            Request::Stats => Ok(Reply::Stats(self.stats())),
            Request::Shutdown => {
                self.shut_down();
                Ok(Reply::Done)
            }
        }
    }

    /// A permit of the slow lane, or the refusal when it is full.
    fn slow_permit(&self) -> Result<crate::socket::SlowPermit<'_>, AgentError> {
        let wait = *lock(&self.slow_wait);
        self.lane.enter(Instant::now() + wait)
    }

    /// The record a request names. A path must be absolute: the agent
    /// has no working directory of the caller's.
    fn record_of(&self, reference: &WorktreeRef) -> Result<Record, AgentError> {
        if let WorktreeRef::Path(path) = reference
            && !path.is_absolute()
        {
            return Err(AgentError::Invalid(format!("{} is not an absolute path", path.display())));
        }
        Ok(self.deps.lifecycle.find(reference)?)
    }

    /// Whether `peer` may act on a worktree: its owner and root may.
    fn permit(record: &Record, peer: Peer, what: &'static str) -> Result<(), AgentError> {
        if peer.uid == 0 || peer.uid == record.view.uid {
            Ok(())
        } else {
            Err(AgentError::NotPermitted { uid: peer.uid, what })
        }
    }

    /// As [`Agent::permit`], and a template worktree is the agent's own:
    /// only root acts on it (`crate::bake`).
    fn permit_use(record: &Record, peer: Peer, what: &'static str) -> Result<(), AgentError> {
        Self::permit(record, peer, what)?;
        if peer.uid != 0 && crate::bake::is_template(record) {
            return Err(AgentError::NotPermitted {
                uid: peer.uid,
                what: "act on a template worktree of the agent",
            });
        }
        Ok(())
    }

    /// Refuse to hand a worktree of the rootless tier to a caller that
    /// does not see the node's mounts. `Create` and `Fork` answer with
    /// a path for the caller to work in (`cd "$(hr create ...)"`). In
    /// the rootless tier every mount of the node is made in the mount
    /// namespace of the agent's user namespace and reaches no process
    /// outside it, while the socket does: the same user outside is the
    /// agent's one identity. For such a caller the path is an empty
    /// directory that takes files no worktree holds and no removal
    /// looks at. So the caller must see, at the snapfs mount point, what
    /// the agent sees there: asked before anything is made, and refused
    /// with kind `unsupported` when not, or when it cannot be told
    /// (R-ENG-FAIL-CLOSED).
    ///
    /// This question is the early one: it refuses a caller outside
    /// before the server or snapfs is asked and before a slot is taken.
    /// It does not decide alone. A caller inside the namespace with a
    /// private copy of the mount table has the snapfs mount and passes
    /// here, and never gets a mount made after its copy: the lifecycle
    /// asks again about the worktree's own slot once its overlay is
    /// mounted, and takes the creation back on a no ([`Agent::sighted`],
    /// `Lifecycle::create_for`).
    ///
    /// In the privileged tier nothing is asked: its mounts are made in
    /// the mount namespace the node's users are in, and what a caller
    /// in a private copy of it sees is not decided by this check.
    fn check_sight(&self, tier: hr_common::Tier, peer: Peer) -> Result<(), AgentError> {
        if tier != hr_common::Tier::Rootless {
            return Ok(());
        }
        let mount = self.deps.config.run_layout().snap_mount();
        if self
            .deps
            .lifecycle
            .deps()
            .mounter
            .seen_by(&mount, peer.pid)
            .map_err(WorktreeError::from)?
        {
            Ok(())
        } else {
            Err(AgentError::CallerOutside { pid: peer.pid })
        }
    }

    /// The process a creation in `tier` must be seen by, if any: the
    /// caller in the rootless tier, nobody in the privileged one (see
    /// [`Agent::check_sight`]).
    fn sighted(tier: hr_common::Tier, peer: Peer) -> Option<u32> {
        (tier == hr_common::Tier::Rootless).then_some(peer.pid)
    }

    /// A name a request gives must not be one of the agent's own.
    fn check_name(name: Option<&str>) -> Result<(), AgentError> {
        match name {
            Some(name) if name.starts_with(crate::bake::TEMPLATE_NAME_PREFIX) => {
                Err(AgentError::Invalid(format!(
                    "a name that starts with {} is the agent's own",
                    crate::bake::TEMPLATE_NAME_PREFIX
                )))
            }
            _ => Ok(()),
        }
    }

    fn hello(&self) -> HelloReply {
        let neighbours = *lock(&self.neighbours);
        HelloReply {
            api_version: hr_api::control::CONTROL_API_VERSION,
            agent_version: env!("CARGO_PKG_VERSION").to_owned(),
            tier: match self.tier() {
                TierState::Ready(tier) => Some(tier),
                TierState::Unavailable | TierState::Unsupported => None,
            },
            session: neighbours.session,
            snapfs_up: neighbours.snapfs_up,
            server_up: neighbours.server_up,
        }
    }

    /// The commit and root tree of a base that is live, counted as a
    /// create in flight from here on.
    fn enter_live(&self, base: &Base) -> Option<(Oid, Oid)> {
        let mut index = lock(&self.index);
        let found = match base {
            Base::Commit(commit) => index.root_of(commit).map(|root| (*commit, root)),
            Base::Ref(name) => index.pinned.get(name).copied(),
        };
        if let Some((commit, root_tree)) = found {
            index.enter(commit, root_tree);
        }
        found
    }

    /// Whether the node mirror holds a commit: one stock git process.
    fn mirror_holds(&self, commit: &Oid) -> Result<bool, AgentError> {
        crate::mirror::holds(self, commit)
    }

    /// Resolve a base the agent does not know on the server, with
    /// ingest: one network request. Returns the commit and its root
    /// tree.
    fn resolve(&self, base: &Base) -> Result<(Oid, Oid), AgentError> {
        let query = match base {
            Base::Commit(commit) => RefQuery { commits: vec![*commit], ..RefQuery::default() },
            Base::Ref(name) => RefQuery { refs: vec![name.clone()], ..RefQuery::default() },
        };
        let resolution = self.deps.upstream.resolve(&RefQuery { ingest: true, ..query });
        self.note_server(!matches!(
            &resolution,
            Err(hr_fetch::UpstreamError::Unavailable(_) | hr_fetch::UpstreamError::Timeout(_))
        ));
        let text = || match base {
            Base::Commit(commit) => commit.to_string(),
            Base::Ref(name) => name.clone(),
        };
        let item = resolution?.items.into_iter().next().ok_or_else(|| {
            AgentError::Server(hr_fetch::UpstreamError::Malformed(
                "a resolve answer without an item".to_owned(),
            ))
        })?;
        let commit = item.commit.ok_or_else(|| AgentError::UnknownBase(text()))?;
        match item.state {
            IngestState::Ingested => {
                let root_tree = item.root_tree.ok_or_else(|| {
                    AgentError::Server(hr_fetch::UpstreamError::Malformed(
                        "an ingested commit without a root tree".to_owned(),
                    ))
                })?;
                Ok((commit, root_tree))
            }
            IngestState::Pending => Err(AgentError::CommitPending(commit.to_string())),
            IngestState::Unknown => Err(AgentError::UnknownBase(text())),
            IngestState::Refused => {
                Err(AgentError::CommitRefused { commit: commit.to_string(), reason: item.refusal })
            }
        }
    }

    /// Make a commit that is not live mountable: make the mirror hold
    /// it, ask snapfs for the snapshot, which pins it, and refresh the
    /// tree store handle. The pin is released when the result is
    /// dropped.
    pub(crate) fn ensure(
        &self,
        commit: Oid,
        root_tree: Oid,
        view: View,
    ) -> Result<Ensured<'_>, AgentError> {
        let bound = Duration::from_millis(self.deps.config.server.call_timeout_ms);
        if !self.mirror_holds(&commit)? {
            crate::mirror::ensure_commit(self, &commit, bound)?;
        }
        let request = SnapfsRequest::EnsureSnapshot(EnsureSnapshot {
            view,
            commit,
            root_tree: Some(root_tree),
            timeout_ms: self.deps.config.server.call_timeout_ms,
        });
        let SnapfsReply::Snapshot { root_tree: served, net_requests, trees_fetched, pin } =
            self.snapfs(&request, bound + ENSURE_GRACE)?
        else {
            return Err(AgentError::Invalid(
                "snapfs answered EnsureSnapshot with another reply".to_owned(),
            ));
        };
        // From here the pin is released on every path.
        let ensured = Ensured { agent: self, commit, root_tree, net_requests, trees_fetched, pin };
        if served != root_tree {
            return Err(AgentError::RootMismatch {
                commit: commit.to_string(),
                server: root_tree.to_string(),
                snapfs: served.to_string(),
            });
        }
        // A read-only handle sees the runs that existed when it was last
        // refreshed: the trees snapfs just committed are not among them.
        self.deps.lifecycle.deps().trees.refresh()?;
        Ok(ensured)
    }

    fn create(
        &self,
        request: &CreateRequest,
        peer: Peer,
        started: Instant,
        outcome: &mut Outcome,
    ) -> Result<Reply, AgentError> {
        Self::check_name(request.name.as_deref())?;
        let tier = self.create_tier()?;
        let base = Base::parse(&request.base)?;
        let view = View::current(Owner { uid: peer.uid, gid: peer.gid });
        // A caller whose identity does not exist in the agent's user
        // namespace (the rootless tier has one owner, the agent's own)
        // is refused here, before snapfs or the server is asked for a
        // view nobody could own.
        self.deps.lifecycle.check_owner(view.uid, view.gid)?;
        self.check_sight(tier, peer)?;
        let mut prefix = CreatePrefix::default();
        // A create uses the volume: it is no longer detached.
        self.set_detached(false);

        // Step 1 at a live commit: memory only. Anything else leaves the
        // agent, under a permit of the slow lane: the server says which
        // commit the base is, and when that commit is not live either,
        // snapfs makes it mountable and pins it.
        let live = self.enter_live(&base);
        let (commit, root_tree, ensured) = match live {
            Some((commit, root_tree)) => (commit, root_tree, None),
            None => {
                let _permit = self.slow_permit()?;
                let (commit, root_tree) = self.resolve(&base)?;
                prefix.net_requests = 1;
                let known = {
                    let mut index = lock(&self.index);
                    let known = index.root_of(&commit);
                    if let Some(root) = known {
                        index.enter(commit, root);
                    }
                    known
                };
                let ensured = match known {
                    // A ref that is not pinned, at a commit a worktree is
                    // on: live already, so no snapshot call and no pin.
                    Some(_) => None,
                    None => {
                        let ensured = self.ensure(commit, root_tree, view)?;
                        prefix.net_requests += ensured.net_requests;
                        lock(&self.index).enter(commit, root_tree);
                        Some(ensured)
                    }
                };
                self.deps.counters.add(Counter::CreateNetRequests, prefix.net_requests);
                if let Some(live_root) = known.filter(|live_root| *live_root != root_tree) {
                    lock(&self.index).leave(commit, live_root, false);
                    return Err(AgentError::RootMismatch {
                        commit: commit.to_string(),
                        server: root_tree.to_string(),
                        snapfs: live_root.to_string(),
                    });
                }
                prefix
                    .steps
                    .push(Step { name: step::SNAPSHOT.to_owned(), dur_ns: elapsed_ns(started) });
                (commit, root_tree, ensured)
            }
        };
        let spec = CreateSpec {
            tier,
            snapshot: SnapshotId { view, commit },
            root_tree,
            branch: request.branch.clone(),
            name: request.name.clone(),
            link: request.link.clone(),
        };
        let before: u64 = prefix.steps.iter().map(|step| step.dur_ns).sum();
        prefix.steps.push(Step {
            name: step::REQUEST.to_owned(),
            dur_ns: elapsed_ns(started).saturating_sub(before),
        });
        let net_requests = prefix.net_requests;
        let mut steps = prefix.steps.clone();

        // From here the lifecycle emits the event, with the prefix.
        let created = {
            let _prefix = PrefixGuard::set(prefix);
            match Self::sighted(tier, peer) {
                Some(caller) => self.deps.lifecycle.create_for(&spec, caller),
                None => self.deps.lifecycle.create(&spec),
            }
        };
        lock(&self.index).leave(commit, root_tree, created.is_ok());
        // The record names the commit now, or the create failed: the pin
        // has done its work.
        drop(ensured);
        let created = created?;
        outcome.worktree = Some(created.record.id);
        steps.extend(created.steps);
        if !created.template_hit {
            // After the reply the background worker bakes the template
            // this create did not find. The queue holds a snapshot once.
            crate::reaper::queue(self, crate::reaper::Job::Bake(spec.snapshot, root_tree));
        }
        Ok(Reply::Created(CreateReply {
            worktree: self.info(&created.record),
            template_hit: created.template_hit,
            net_requests,
            steps,
        }))
    }

    fn remove(
        &self,
        request: &RemoveRequest,
        peer: Peer,
        outcome: &mut Outcome,
    ) -> Result<Reply, AgentError> {
        let record = self.record_of(&request.worktree)?;
        outcome.worktree = Some(record.id);
        Self::permit_use(&record, peer, "remove a worktree of another user")?;
        let removal = self.deps.lifecycle.remove(record.id, request.force)?;
        // The record is `removing` or `condemned` now: it answers no
        // hook, and its base leaves the short path before the reap that
        // may delete it is queued.
        self.forget(record.id);
        self.rebuild_bases()?;
        if let Some(job) = removal.reap {
            self.queue_reap(job);
        }
        Ok(Reply::Removed(RemoveReply {
            id: record.id,
            condemned: removal.condemned,
            steps: removal.steps,
        }))
    }

    fn fork(
        &self,
        request: &ForkRequest,
        peer: Peer,
        outcome: &mut Outcome,
    ) -> Result<Reply, AgentError> {
        let source = self.record_of(&request.source)?;
        outcome.worktree = Some(source.id);
        Self::permit_use(&source, peer, "fork a worktree of another user")?;
        Self::check_name(request.name.as_deref())?;
        // A fork has the tier of its source.
        self.check_sight(source.tier, peer)?;
        let lifecycle = &self.deps.lifecycle;
        let (branch, name, link) =
            (request.branch.as_deref(), request.name.as_deref(), request.link.as_deref());
        let created = match Self::sighted(source.tier, peer) {
            Some(caller) => lifecycle.fork_for(source.id, branch, name, link, caller),
            None => lifecycle.fork(source.id, branch, name, link),
        }?;
        outcome.worktree = Some(created.record.id);
        lock(&self.index).bases.insert(created.record.base, created.record.root_tree);
        Ok(Reply::Created(CreateReply {
            worktree: self.info(&created.record),
            template_hit: created.template_hit,
            net_requests: 0,
            steps: created.steps,
        }))
    }

    fn attach(&self, request: &AttachRequest, outcome: &mut Outcome) -> Result<Reply, AgentError> {
        let id = match &request.worktree {
            Some(reference) => Some(self.record_of(reference)?.id),
            None => None,
        };
        outcome.worktree = id;
        self.set_detached(false);
        let outcomes = self.deps.lifecycle.attach(id)?;
        let mut reply = AttachReply { attached: Vec::new(), refused: Vec::new() };
        for attached in outcomes {
            match attached {
                Attached::Mounted(record) => {
                    // A new mount, perhaps at another slot: the cell is
                    // read again by the next hook query.
                    self.forget(record.id);
                    reply.attached.push(self.info(&record));
                }
                Attached::AlreadyMounted(_) => {}
                Attached::Refused(id, text) => {
                    let (code, message) =
                        text.split_once(": ").unwrap_or(("worktree.refused", &text));
                    reply.refused.push(AttachRefusal {
                        id,
                        code: code.to_owned(),
                        message: message.to_owned(),
                    });
                }
            }
        }
        self.rebuild_bases()?;
        Ok(Reply::Attached(reply))
    }

    fn detach(&self) -> Result<Reply, AgentError> {
        // An unfinished removal keeps an overlay alive through its hold,
        // and only its reap ends that.
        self.drain_reaps();
        let detached = self.deps.lifecycle.detach()?;
        if detached.busy.is_empty() {
            // The volume is detached: the next load draws a new attach
            // instance, and every seen set is opened again under it.
            // The background work leaves the volume alone until then.
            self.forget_all();
            self.set_detached(true);
        }
        Ok(Reply::Detached { unmounted: detached.unmounted, busy: detached.busy })
    }

    fn list(&self, peer: Peer) -> Result<Reply, AgentError> {
        let worktrees = self
            .deps
            .lifecycle
            .list()?
            .iter()
            .filter(|record| peer.uid == 0 || record.view.uid == peer.uid)
            // A template worktree is the agent's own: root sees it.
            .filter(|record| peer.uid == 0 || !crate::bake::is_template(record))
            .map(|record| self.info(record))
            .collect();
        Ok(Reply::List { worktrees })
    }

    fn health(
        &self,
        reference: &WorktreeRef,
        peer: Peer,
        outcome: &mut Outcome,
    ) -> Result<Reply, AgentError> {
        let record = self.record_of(reference)?;
        outcome.worktree = Some(record.id);
        Self::permit(&record, peer, "ask about a worktree of another user")?;
        let lifecycle = &self.deps.lifecycle;
        let mounter = &lifecycle.deps().mounter;
        let slot_path = record
            .slot
            .filter(|_| record.state == WorktreeState::Live)
            .map(|slot| lifecycle.slot_path(slot));
        let upper = lifecycle.volume().upper(record.id);
        let mounted = match &slot_path {
            Some(path) => mounter
                .mounted(path)
                .map_err(hr_worktree::WorktreeError::from)?
                .is_some_and(|info| info.upper.as_deref() == Some(upper.as_path())),
            None => false,
        };
        // One lookup through the overlay: an overlay stays bound to the
        // session it was mounted over.
        let session_current = match &slot_path {
            Some(path) if mounted => mounter.overlay_alive(path).unwrap_or(false),
            _ => false,
        };
        let snapfs_up = self.snapfs(&SnapfsRequest::Hello, SNAPFS_QUICK).is_ok();
        Ok(Reply::Health(HealthReply {
            worktree: self.info(&record),
            mounted,
            session_current,
            snapfs_up,
        }))
    }

    fn prefetch(&self, request: &PrefetchRequest) -> Result<Reply, AgentError> {
        let base = Base::parse(&request.base)?;
        // The view of the repository's owner: the one a template of this
        // node is baked for.
        let repo = &self.deps.config.repo;
        let view = View::current(Owner { uid: repo.owner_uid, gid: repo.owner_gid });
        // The server says which commit the base is now, also for a ref
        // this node has pinned: a prefetch is how a commit gets ahead of
        // the ref watch.
        let (commit, root_tree) = self.resolve(&base)?;
        let ensured = self.ensure(commit, root_tree, view)?;
        let mut reply = PrefetchReply {
            commit: ensured.commit,
            net_requests: 1 + ensured.net_requests,
            trees: ensured.trees_fetched,
            blobs: 0,
            prewarmed: false,
            template: false,
        };
        if request.blobs {
            let prefetch = SnapfsRequest::PrefetchBlobs { commit: ensured.commit };
            let bound = Duration::from_millis(self.deps.config.server.call_timeout_ms);
            if let SnapfsReply::Prefetched { net_requests, blobs_fetched, .. } =
                self.snapfs(&prefetch, bound + ENSURE_GRACE)?
            {
                reply.net_requests += net_requests;
                reply.blobs = blobs_fetched;
            }
        }
        let snapshot = SnapshotId { view, commit: ensured.commit };
        if request.prewarm {
            let dir = self.deps.config.run_layout().snapshot(&snapshot);
            let snapfs = &self.deps.config.snapfs;
            crate::prewarm::prewarm(&dir, &snapfs.prewarm_probe_names, snapfs.threads)?;
            reply.prewarmed = true;
        }
        if request.template {
            crate::bake::bake(self, &snapshot, &ensured.root_tree)?;
            reply.template = true;
        }
        Ok(Reply::Prefetched(reply))
    }

    fn doctor(&self) -> Result<Reply, AgentError> {
        let finding = |check: &str, severity, message: String| Finding {
            check: check.to_owned(),
            severity,
            message,
        };
        // A fresh probe, unless one is running: then the last report.
        let report = self.probe_now().or_else(|| lock(&self.last_probe).clone());
        let (kernel, mut findings) = match report {
            Some(report) => (report.kernel, report.findings),
            None => (self.deps.probe.kernel(), Vec::new()),
        };
        findings.push(match self.snapfs(&SnapfsRequest::Hello, SNAPFS_QUICK) {
            Ok(_) => finding(check::SNAPFS, Severity::Ok, "snapfs answers".to_owned()),
            Err(error) => finding(
                check::SNAPFS,
                Severity::Failure,
                format!("snapfs does not answer ({error}); creates at new commits fail"),
            ),
        });
        let neighbours = *lock(&self.neighbours);
        findings.push(if neighbours.server_up {
            finding(check::SERVER, Severity::Ok, "the server answered the last call".to_owned())
        } else {
            finding(
                check::SERVER,
                Severity::Warning,
                "the server has not answered a call of this agent yet, or failed the last one"
                    .to_owned(),
            )
        });
        findings.push(match lock(&self.blind).clone() {
            None => finding(
                check::ATTRIBUTES,
                Severity::Ok,
                "overlay attributes of an upper can be read".to_owned(),
            ),
            Some(why) => finding(
                check::ATTRIBUTES,
                Severity::Failure,
                format!("{why}; hook answers are refused and git scans every worktree"),
            ),
        });
        let queued = self.reaps_queued();
        findings.push(if queued == 0 {
            finding(check::REAPS, Severity::Ok, "no removal waits for its reap".to_owned())
        } else {
            finding(
                check::REAPS,
                Severity::Warning,
                format!("{queued} removals were answered and are not finished"),
            )
        });
        findings.extend(hr_worktree::doctor::run(&self.deps.lifecycle)?);
        let tier = match self.tier() {
            TierState::Ready(tier) => Some(tier),
            TierState::Unavailable | TierState::Unsupported => None,
        };
        Ok(Reply::Doctor(DoctorReport { tier, kernel, findings }))
    }

    /// Every counter of the agent, snapfs and the holder, and the
    /// gauges. A process that does not answer is reported as down, with
    /// no counters.
    fn stats(&self) -> StatsReply {
        let mut counters: BTreeMap<String, u64> = self
            .deps
            .counters
            .snapshot()
            .into_iter()
            .map(|(counter, value)| (counter.name().to_owned(), value))
            .collect();
        if let Some(log) = self.event_log.get() {
            let dropped = counters.entry(Counter::EventsDropped.name().to_owned()).or_insert(0);
            *dropped = dropped.saturating_add(log.dropped());
        }
        let mut processes =
            vec![ProcessCounters { process: super::PROCESS.to_owned(), up: true, counters }];
        let mut gauges = BTreeMap::new();
        match self.snapfs(&SnapfsRequest::Stats, SNAPFS_QUICK) {
            Ok(SnapfsReply::Stats { processes: theirs, gauges: their_gauges }) => {
                processes.extend(theirs);
                gauges.extend(their_gauges);
            }
            _ => {
                for process in ["snapfs", "hr-holder"] {
                    processes.push(ProcessCounters {
                        process: process.to_owned(),
                        up: false,
                        counters: BTreeMap::new(),
                    });
                }
            }
        }
        let records = self.deps.lifecycle.list().unwrap_or_default();
        let count = |state: WorktreeState| {
            let matching = records.iter().filter(|record| record.state == state).count();
            u64::try_from(matching).unwrap_or(u64::MAX)
        };
        gauges.insert("worktrees.live".to_owned(), count(WorktreeState::Live));
        gauges.insert("worktrees.parked".to_owned(), count(WorktreeState::Parked));
        let node = self.deps.config.node_layout();
        let templates = std::fs::read_dir(node.templates_root()).map_or(0, |views| {
            views.flatten().map(|view| super::count_files(&view.path(), "tpl")).sum()
        });
        gauges.insert("templates.count".to_owned(), templates);
        let packs = super::count_files(&node.mirror().join("objects").join("pack"), "pack");
        gauges.insert("mirror.packs".to_owned(), packs);
        gauges.insert("reaps.queued".to_owned(), u64::try_from(self.reaps_queued()).unwrap_or(0));
        StatsReply { processes, gauges }
    }
}
