//! An in-process server for tests.
//!
//! [`FakeUpstream`] serves from a tree store and a blob store, which a
//! test fills with `hr-ingest` from a fixture repository, exactly as
//! hyperrepo-server would. It records every call, so a test asserts
//! request budgets on the log, and it injects the faults of
//! R-TEST-FAILURE-IS-A-FEATURE.
//!
//! What it serves, call by call:
//!
//! - `ResolveRef`: the refs of [`FakeUpstream::set_ref`] and the commits
//!   of [`FakeUpstream::set_commit`] and
//!   [`FakeUpstream::set_commit_state`]; anything else is unknown.
//! - `WatchRefs`: the events after the cursor, then a heartbeat every
//!   [`FakeUpstream::set_heartbeat`] interval and each new event as it
//!   is published, until the consumer stops or a `Down` fault appears.
//! - `GetTrees`: the records reachable from the root and from no have
//!   root, parents first, then the `.gitignore` and `.gitattributes`
//!   blobs of those trees that the have roots do not list.
//! - `GetBlobs`: the frames of the ids it holds, in request order, and
//!   the ids it lacks.
//! - `GetSegments`: the frames reachable from the root (and, in delta
//!   mode, from no have root) in path order, as one byte stream that a
//!   cursor resumes.
//! - `Lease`: a grant for every commit it knows.
//!
//! Frame streams are cut into pieces of a fixed size
//! ([`FakeUpstream::set_piece_bytes`]) with no regard for frame
//! boundaries, which is harder on a receiver than the real server is.

use std::collections::HashSet;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::time::{Duration, Instant};

use hr_core::{ContentId, Oid};
use hr_store::{BlobStore, StoreError, TreeSnapshot, TreeStore, TreeView};

use crate::closure::{Listing, listing};
use crate::upstream::{
    BlobsDone, DeltaRequest, Flow, FrameSink, IngestState, LeaseGrant, RefEvent, RefQuery,
    Rejected, Resolution, Resolved, SegmentCursor, SegmentMode, SegmentsDone, ServerInfo, TreeSink,
    TreesDone, Upstream, UpstreamError,
};

/// One call the fake received, in order.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Call {
    /// `ResolveRef`.
    Resolve(RefQuery),
    /// `WatchRefs` from a cursor.
    WatchRefs(u64),
    /// `GetTrees`.
    GetTrees(DeltaRequest),
    /// One `GetBlobs` batch, with its ids.
    GetBlobs(Vec<ContentId>),
    /// `GetSegments`, with the cursor it started from.
    GetSegments(DeltaRequest, SegmentMode, SegmentCursor),
    /// `Lease`.
    Lease(Vec<Oid>),
}

/// A fault to inject. Each applies to the calls that follow it until
/// [`FakeUpstream::clear_faults`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Fault {
    /// Every call fails with `Unavailable`.
    Down,
    /// Every call sleeps this long first: a slow server.
    Delay(Duration),
    /// The streams of `GetTrees`, `GetBlobs` and `GetSegments` end after
    /// this many bytes, without their final message: a partial fetch.
    /// Tree records are whole or absent; a frame stream is cut at the
    /// byte. A watch is not cut: `Down` ends it.
    CutAfter(u64),
    /// One byte of the frame of this blob is flipped in transit.
    CorruptBlob(ContentId),
    /// One byte of the record of this tree is flipped in transit.
    CorruptTree(Oid),
    /// The server claims not to hold this blob.
    MissingBlob(ContentId),
    /// The server stores this format version, which the node does not
    /// read: every call fails with `Version`, whichever call comes
    /// first.
    StoreFormat(u32),
    /// The server's segments were rewritten: a `GetSegments` resume with
    /// a stream id fails with `StreamChanged`.
    SegmentsRewritten,
}

/// The time between two heartbeats of a watch, unless a test sets it.
const HEARTBEAT: Duration = Duration::from_millis(10);

/// The instant the fake's leases count from: a fixed date, so that a
/// grant is the same in every run.
const LEASE_EPOCH_SECS: u64 = 1_700_000_000;

/// The fake server.
#[derive(Debug)]
pub struct FakeUpstream {
    trees: Arc<TreeStore>,
    blobs: Arc<BlobStore>,
    state: Mutex<FakeState>,
    /// Signalled when a call arrives, an event is published, a fault is
    /// injected or the pause ends.
    changed: Condvar,
}

/// What the fake knows about one commit.
#[derive(Debug, Clone)]
struct Known {
    commit: Oid,
    root_tree: Option<Oid>,
    state: IngestState,
    refusal: String,
}

#[derive(Debug)]
struct FakeState {
    refs: Vec<(String, Oid, Oid)>,
    commits: Vec<Known>,
    events: Vec<RefEvent>,
    /// Events up to this cursor are no longer in the log.
    log_start: u64,
    calls: Vec<Call>,
    faults: Vec<Fault>,
    paused: bool,
    mirror_url: String,
    piece_bytes: usize,
    heartbeat: Duration,
}

impl Default for FakeState {
    fn default() -> FakeState {
        FakeState {
            refs: Vec::new(),
            commits: Vec::new(),
            events: Vec::new(),
            log_start: 0,
            calls: Vec::new(),
            faults: Vec::new(),
            paused: false,
            mirror_url: "file:///nonexistent/fake-mirror.git".to_owned(),
            piece_bytes: hr_proto::CHUNK_BYTES,
            heartbeat: HEARTBEAT,
        }
    }
}

impl FakeState {
    fn known(&mut self, commit: Oid) -> &mut Known {
        let at = match self.commits.iter().position(|known| known.commit == commit) {
            Some(at) => at,
            None => {
                self.commits.push(Known {
                    commit,
                    root_tree: None,
                    state: IngestState::Unknown,
                    refusal: String::new(),
                });
                self.commits.len() - 1
            }
        };
        &mut self.commits[at]
    }

    fn last_cursor(&self) -> u64 {
        self.events.last().map_or(self.log_start, |event| event.cursor)
    }
}

/// Whether a ref name matches a pattern in git's glob form: `*` stands
/// for any run of characters, slashes included.
fn glob_matches(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((before, after)) => {
            let Some(rest) = name.strip_prefix(before) else { return false };
            (0..=rest.len())
                .filter(|&at| rest.is_char_boundary(at))
                .any(|at| glob_matches(after, &rest[at..]))
        }
    }
}

fn store_status(error: &StoreError) -> UpstreamError {
    UpstreamError::Status(format!("the server store failed: {error}"))
}

fn cut_error() -> UpstreamError {
    UpstreamError::Unavailable("the stream ended without its final message".to_owned())
}

/// Hands `stream` to `deliver` from byte `from` on, in pieces of
/// `piece_bytes` bytes, until the stream or the byte budget `cut` ends. Returns the
/// bytes delivered.
fn send_pieces(
    stream: &[u8],
    from: u64,
    piece_bytes: usize,
    cut: &mut Option<u64>,
    mut deliver: impl FnMut(&[u8]) -> Result<(), Rejected>,
) -> Result<(), UpstreamError> {
    let start = usize::try_from(from)
        .ok()
        .filter(|start| *start <= stream.len())
        .ok_or_else(|| UpstreamError::Status(format!("offset {from} is beyond the stream")))?;
    for piece in stream[start..].chunks(piece_bytes.max(1)) {
        let allowed = match cut {
            Some(left) => usize::try_from(*left).map_or(piece.len(), |left| left.min(piece.len())),
            None => piece.len(),
        };
        if allowed > 0 {
            deliver(&piece[..allowed])?;
        }
        if let Some(left) = cut {
            *left -= allowed as u64;
        }
        if allowed < piece.len() {
            return Err(cut_error());
        }
    }
    Ok(())
}

impl FakeUpstream {
    /// A server that holds what the two stores hold.
    #[must_use]
    pub fn new(trees: Arc<TreeStore>, blobs: Arc<BlobStore>) -> FakeUpstream {
        FakeUpstream { trees, blobs, state: Mutex::default(), changed: Condvar::new() }
    }

    fn lock(&self) -> MutexGuard<'_, FakeState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Point a ref at a commit and publish the ref event. The commit is
    /// ingested from then on.
    pub fn set_ref(&self, name: &str, commit: Oid, root_tree: Oid) {
        let mut state = self.lock();
        let old_commit = state
            .refs
            .iter()
            .find(|(existing, _, _)| existing == name)
            .map(|(_, commit, _)| *commit);
        state.refs.retain(|(existing, _, _)| existing != name);
        state.refs.push((name.to_owned(), commit, root_tree));
        let known = state.known(commit);
        known.root_tree = Some(root_tree);
        known.state = IngestState::Ingested;
        let cursor = state.last_cursor() + 1;
        state.events.push(RefEvent {
            cursor,
            name: Some(name.to_owned()),
            old_commit,
            new_commit: Some(commit),
            root_tree: Some(root_tree),
            ingested_unix_ms: 0,
            reset: false,
        });
        drop(state);
        self.changed.notify_all();
    }

    /// Make a commit that no ref names resolvable: ingested, with its
    /// root tree.
    pub fn set_commit(&self, commit: Oid, root_tree: Oid) {
        let mut state = self.lock();
        let known = state.known(commit);
        known.root_tree = Some(root_tree);
        known.state = IngestState::Ingested;
    }

    /// Set what `ResolveRef` says about a commit: pending, refused (with
    /// the reason) or unknown. A pending commit whose root tree is known
    /// becomes ingested when a resolve asks for the ingest.
    pub fn set_commit_state(&self, commit: Oid, state: IngestState, refusal: &str) {
        let mut guard = self.lock();
        let known = guard.known(commit);
        known.state = state;
        refusal.clone_into(&mut known.refusal);
    }

    /// The mirror URL `ResolveRef` reports.
    pub fn set_mirror_url(&self, url: &str) {
        url.clone_into(&mut self.lock().mirror_url);
    }

    /// The size of the pieces a frame stream is handed over in. The
    /// default is `hr_proto::CHUNK_BYTES`.
    pub fn set_piece_bytes(&self, bytes: usize) {
        self.lock().piece_bytes = bytes.max(1);
    }

    /// The time between two heartbeats of a watch.
    pub fn set_heartbeat(&self, interval: Duration) {
        self.lock().heartbeat = interval;
    }

    /// Drop the ref events up to `cursor` from the log: a watch that
    /// starts before it gets `reset` on its first event.
    pub fn forget_events_through(&self, cursor: u64) {
        let mut state = self.lock();
        state.events.retain(|event| event.cursor > cursor);
        state.log_start = state.log_start.max(cursor);
    }

    /// Hold every call from now on: it is logged and then waits for
    /// [`FakeUpstream::resume`]. A test uses it to keep requests in
    /// flight without a clock.
    pub fn pause(&self) {
        self.lock().paused = true;
    }

    /// Let the held calls, and every later one, run.
    pub fn resume(&self) {
        self.lock().paused = false;
        self.changed.notify_all();
    }

    /// Wait until the fake has received `count` calls. False when
    /// `timeout` passed first.
    #[must_use]
    pub fn wait_for_requests(&self, count: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        while state.calls.len() < count {
            let Some(left) = deadline.checked_duration_since(Instant::now()) else { return false };
            state = self
                .changed
                .wait_timeout(state, left)
                .map_or_else(|poisoned| poisoned.into_inner().0, |(state, _)| state);
        }
        true
    }

    /// Inject a fault.
    pub fn inject(&self, fault: Fault) {
        self.lock().faults.push(fault);
        self.changed.notify_all();
    }

    /// Remove every injected fault.
    pub fn clear_faults(&self) {
        self.lock().faults.clear();
        self.changed.notify_all();
    }

    /// Every call so far, in order.
    #[must_use]
    pub fn calls(&self) -> Vec<Call> {
        self.lock().calls.clone()
    }

    /// The number of calls so far: the request count a budget test
    /// compares.
    #[must_use]
    pub fn request_count(&self) -> usize {
        self.lock().calls.len()
    }

    /// The stores the fake serves from.
    #[must_use]
    pub fn stores(&self) -> (&Arc<TreeStore>, &Arc<BlobStore>) {
        (&self.trees, &self.blobs)
    }

    /// Logs a call, waits out a pause and applies the faults that fail
    /// or delay a whole call. Returns the faults for the call's body.
    fn enter(&self, call: Call) -> Result<Entered, UpstreamError> {
        let mut state = self.lock();
        state.calls.push(call);
        self.changed.notify_all();
        while state.paused {
            state = self.changed.wait(state).unwrap_or_else(PoisonError::into_inner);
        }
        let entered = Entered { faults: state.faults.clone(), piece_bytes: state.piece_bytes };
        drop(state);
        for fault in &entered.faults {
            match fault {
                Fault::Down => {
                    return Err(UpstreamError::Unavailable("the fake server is down".to_owned()));
                }
                Fault::StoreFormat(version) if *version != hr_store::FORMAT_VERSION => {
                    return Err(UpstreamError::Version(format!(
                        "the server stores format {version}, the node reads {}",
                        hr_store::FORMAT_VERSION
                    )));
                }
                Fault::Delay(delay) => std::thread::sleep(*delay),
                _ => {}
            }
        }
        Ok(entered)
    }

    /// The bytes of the frames of `ids`, concatenated, with the faults
    /// applied, and the ids the server does not hold.
    fn frame_stream(
        &self,
        ids: &[ContentId],
        entered: &Entered,
    ) -> Result<(Vec<u8>, u64, Vec<ContentId>), UpstreamError> {
        let blobs = self.blobs.snapshot();
        let mut stream = Vec::new();
        let mut frames = 0;
        let mut missing = Vec::new();
        for id in ids {
            if entered.has(&Fault::MissingBlob(*id)) {
                missing.push(*id);
                continue;
            }
            match blobs.frame(id) {
                Ok(frame) => {
                    stream.extend_from_slice(frame.as_bytes());
                    frames += 1;
                    if entered.has(&Fault::CorruptBlob(*id))
                        && let Some(last) = stream.last_mut()
                    {
                        *last ^= 0x01;
                    }
                }
                Err(error) if error.is_missing() => missing.push(*id),
                Err(error) => return Err(store_status(&error)),
            }
        }
        Ok((stream, frames, missing))
    }
}

/// The faults in force when a call began.
#[derive(Debug)]
struct Entered {
    faults: Vec<Fault>,
    piece_bytes: usize,
}

impl Entered {
    fn has(&self, fault: &Fault) -> bool {
        self.faults.contains(fault)
    }

    /// The byte budget of a `CutAfter` fault, if one is in force.
    fn cut(&self) -> Option<u64> {
        self.faults.iter().find_map(|fault| match fault {
            Fault::CutAfter(bytes) => Some(*bytes),
            _ => None,
        })
    }
}

/// Calls `visit` once for every tree reachable from `root` that `skip`
/// does not hold, parents before children and siblings in git tree
/// order, and adds each visited tree to `skip`. A subtree in `skip` is
/// not descended into: for a set that is closed under reachability (the
/// closures of have roots) that leaves out exactly what the set reaches.
fn walk(
    trees: &TreeSnapshot,
    root: &Oid,
    skip: &mut HashSet<Oid>,
    mut visit: impl FnMut(&Oid, &TreeView<'_>, &Listing) -> Result<(), StoreError>,
) -> Result<(), StoreError> {
    let mut pending = vec![*root];
    while let Some(tree) = pending.pop() {
        if !skip.insert(tree) {
            continue;
        }
        let view = trees.get(&tree)?;
        let listing = listing(&view)?;
        visit(&tree, &view, &listing)?;
        // Reversed, so that the first subdirectory is popped first.
        pending.extend(listing.subtrees.iter().rev());
    }
    Ok(())
}

impl Upstream for FakeUpstream {
    fn resolve(&self, query: &RefQuery) -> Result<Resolution, UpstreamError> {
        self.enter(Call::Resolve(query.clone()))?;
        let mut state = self.lock();
        let mut items = Vec::new();
        let mut asked: Vec<(Option<String>, Option<Oid>)> = Vec::new();
        for name in &query.refs {
            let commit = state
                .refs
                .iter()
                .find(|(existing, _, _)| existing == name)
                .map(|(_, commit, _)| *commit);
            asked.push((Some(name.clone()), commit));
        }
        asked.extend(query.commits.iter().map(|commit| (None, Some(*commit))));
        for (name, commit) in asked {
            let Some(commit) = commit else {
                items.push(Resolved {
                    name,
                    commit: None,
                    root_tree: None,
                    state: IngestState::Unknown,
                    refusal: String::new(),
                });
                continue;
            };
            let known = state.known(commit);
            if query.ingest && known.state == IngestState::Pending && known.root_tree.is_some() {
                known.state = IngestState::Ingested;
            }
            let ingested = known.state == IngestState::Ingested;
            items.push(Resolved {
                name,
                commit: Some(commit),
                root_tree: known.root_tree.filter(|_| ingested),
                state: known.state,
                refusal: known.refusal.clone(),
            });
        }
        Ok(Resolution {
            server: ServerInfo {
                protocol_version: hr_proto::PROTOCOL_VERSION,
                store_format_version: hr_store::FORMAT_VERSION,
                mirror_url: state.mirror_url.clone(),
                server_version: "fake".to_owned(),
            },
            items,
        })
    }

    fn watch_refs(
        &self,
        patterns: &[String],
        cursor: u64,
        on_event: &mut dyn FnMut(RefEvent) -> Flow,
    ) -> Result<(), UpstreamError> {
        self.enter(Call::WatchRefs(cursor))?;
        let mut cursor = cursor;
        let mut state = self.lock();
        // A cursor older than the log: the node missed events it can no
        // longer get, and is told so on the first thing it receives.
        let mut reset = cursor < state.log_start;
        cursor = cursor.max(state.log_start);
        let mut next_beat = Instant::now() + state.heartbeat;
        loop {
            if state.faults.contains(&Fault::Down) {
                return Err(UpstreamError::Unavailable("the fake server went down".to_owned()));
            }
            let mut due: Vec<RefEvent> = state
                .events
                .iter()
                .filter(|event| event.cursor > cursor)
                .filter(|event| {
                    event
                        .name
                        .as_ref()
                        .is_some_and(|name| patterns.iter().any(|p| glob_matches(p, name)))
                })
                .cloned()
                .collect();
            let last = state.last_cursor().max(cursor);
            if due.is_empty() {
                if let Some(left) = next_beat.checked_duration_since(Instant::now()) {
                    state = self
                        .changed
                        .wait_timeout(state, left)
                        .map_or_else(|poisoned| poisoned.into_inner().0, |(state, _)| state);
                    continue;
                }
                due.push(RefEvent {
                    cursor: last,
                    name: None,
                    old_commit: None,
                    new_commit: None,
                    root_tree: None,
                    ingested_unix_ms: 0,
                    reset: false,
                });
            }
            cursor = last;
            next_beat = Instant::now() + state.heartbeat;
            drop(state);
            for mut event in due {
                event.reset = std::mem::take(&mut reset);
                if on_event(event) == Flow::Stop {
                    return Ok(());
                }
            }
            state = self.lock();
        }
    }

    fn get_trees(
        &self,
        request: &DeltaRequest,
        sink: &mut dyn TreeSink,
    ) -> Result<TreesDone, UpstreamError> {
        let entered = self.enter(Call::GetTrees(request.clone()))?;
        if request.have_roots.len() > hr_proto::MAX_HAVE_ROOTS {
            return Err(UpstreamError::Status(format!(
                "{} have roots, the protocol carries at most {}",
                request.have_roots.len(),
                hr_proto::MAX_HAVE_ROOTS
            )));
        }
        let trees = self.trees.snapshot();
        // What the have roots reach: trees, and the aux blobs they list.
        // A have root the server does not hold reaches nothing.
        let mut have = HashSet::new();
        let mut have_aux = HashSet::new();
        for root in &request.have_roots {
            let walked = walk(&trees, root, &mut have, |_, _, listing| {
                have_aux.extend(
                    listing.contents.iter().filter(|(_, _, aux)| *aux).map(|(id, _, _)| *id),
                );
                Ok(())
            });
            match walked {
                Ok(()) => {}
                Err(error) if error.is_missing() => {}
                Err(error) => return Err(store_status(&error)),
            }
        }
        let mut cut = entered.cut();
        let mut records = 0u64;
        let mut aux_ids = Vec::new();
        let mut failure = None;
        let walked = walk(&trees, &request.root_tree, &mut have, |tree, view, listing| {
            if failure.is_some() {
                return Ok(());
            }
            let mut record = view.as_bytes().to_vec();
            if entered.has(&Fault::CorruptTree(*tree))
                && let Some(last) = record.last_mut()
            {
                *last ^= 0x01;
            }
            if let Some(left) = &mut cut {
                if *left < record.len() as u64 {
                    failure = Some(cut_error());
                    return Ok(());
                }
                *left -= record.len() as u64;
            }
            if let Err(rejected) = sink.record(&record) {
                failure = Some(UpstreamError::Rejected(rejected));
                return Ok(());
            }
            records += 1;
            for (id, _, aux) in &listing.contents {
                if *aux && have_aux.insert(*id) {
                    aux_ids.push(*id);
                }
            }
            Ok(())
        });
        match walked {
            Ok(()) => {}
            Err(error) if error.is_missing() => {
                return Err(UpstreamError::Status(format!(
                    "the server does not hold the closure of {}: {error}",
                    request.root_tree
                )));
            }
            Err(error) => return Err(store_status(&error)),
        }
        if let Some(failure) = failure {
            return Err(failure);
        }
        let mut aux_blobs = 0;
        if request.commit.is_some() {
            // An aux blob the server lacks is left out: the node fetches
            // it on first read like any other.
            let (stream, frames, _) = self.frame_stream(&aux_ids, &entered)?;
            send_pieces(&stream, 0, entered.piece_bytes, &mut cut, |piece| sink.aux_frames(piece))?;
            aux_blobs = frames;
        }
        Ok(TreesDone { records, aux_blobs })
    }

    fn get_blobs(
        &self,
        ids: &[ContentId],
        sink: &mut dyn FrameSink,
    ) -> Result<BlobsDone, UpstreamError> {
        let entered = self.enter(Call::GetBlobs(ids.to_vec()))?;
        let (stream, _, missing) = self.frame_stream(ids, &entered)?;
        send_pieces(&stream, 0, entered.piece_bytes, &mut entered.cut(), |piece| {
            sink.frames(piece)
        })?;
        Ok(BlobsDone { missing })
    }

    fn get_segments(
        &self,
        request: &DeltaRequest,
        mode: SegmentMode,
        cursor: &mut SegmentCursor,
        sink: &mut dyn FrameSink,
    ) -> Result<SegmentsDone, UpstreamError> {
        let entered = self.enter(Call::GetSegments(request.clone(), mode, cursor.clone()))?;
        if request.have_roots.len() > hr_proto::MAX_HAVE_ROOTS {
            return Err(UpstreamError::Status(format!(
                "{} have roots, the protocol carries at most {}",
                request.have_roots.len(),
                hr_proto::MAX_HAVE_ROOTS
            )));
        }
        // The id names the byte stream: the request, and nothing else,
        // decides the bytes while the server's segments stay as they are.
        let mut stream_id = b"fake".to_vec();
        stream_id.push(match mode {
            SegmentMode::Delta => 1,
            SegmentMode::Checkpoint => 2,
        });
        stream_id.extend_from_slice(request.root_tree.as_bytes());
        let mut folded = [0u8; 20];
        if mode == SegmentMode::Delta {
            for root in &request.have_roots {
                for (into, byte) in folded.iter_mut().zip(root.as_bytes()) {
                    *into = into.rotate_left(1) ^ byte;
                }
            }
        }
        stream_id.extend_from_slice(&folded);
        if !cursor.stream_id.is_empty()
            && (cursor.stream_id != stream_id || entered.has(&Fault::SegmentsRewritten))
        {
            return Err(UpstreamError::StreamChanged);
        }
        let trees = self.trees.snapshot();
        let mut have_trees = HashSet::new();
        let mut have_blobs = HashSet::new();
        if mode == SegmentMode::Delta {
            for root in &request.have_roots {
                let walked = walk(&trees, root, &mut have_trees, |_, _, listing| {
                    have_blobs.extend(listing.contents.iter().map(|(id, _, _)| *id));
                    Ok(())
                });
                match walked {
                    Ok(()) => {}
                    Err(error) if error.is_missing() => {}
                    Err(error) => return Err(store_status(&error)),
                }
            }
        }
        let mut ids = Vec::new();
        walk(&trees, &request.root_tree, &mut have_trees, |_, _, listing| {
            for (id, _, _) in &listing.contents {
                if have_blobs.insert(*id) {
                    ids.push(*id);
                }
            }
            Ok(())
        })
        .map_err(|error| store_status(&error))?;
        // A blob the server lacks is left out of the stream; the node
        // finds it absent afterwards.
        let (stream, frames, _) = self.frame_stream(&ids, &entered)?;
        cursor.stream_id = stream_id;
        let from = cursor.offset;
        send_pieces(&stream, from, entered.piece_bytes, &mut entered.cut(), |piece| {
            sink.frames(piece)?;
            cursor.offset += piece.len() as u64;
            Ok(())
        })?;
        Ok(SegmentsDone { frames, bytes: stream.len() as u64 })
    }

    fn lease(&self, commits: &[Oid], duration: Duration) -> Result<Vec<LeaseGrant>, UpstreamError> {
        self.enter(Call::Lease(commits.to_vec()))?;
        let state = self.lock();
        Ok(commits
            .iter()
            .map(|commit| {
                let held = state
                    .commits
                    .iter()
                    .any(|known| known.commit == *commit && known.state == IngestState::Ingested);
                LeaseGrant {
                    commit: *commit,
                    kept_until_unix_secs: held.then(|| LEASE_EPOCH_SECS + duration.as_secs()),
                }
            })
            .collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ref_patterns_are_git_globs() {
        assert!(glob_matches("refs/heads/main", "refs/heads/main"));
        assert!(!glob_matches("refs/heads/main", "refs/heads/main2"));
        assert!(glob_matches("refs/heads/*", "refs/heads/a/b"));
        assert!(glob_matches("refs/*/main", "refs/heads/main"));
        assert!(!glob_matches("refs/tags/*", "refs/heads/main"));
        assert!(glob_matches("*", "anything"));
    }

    #[test]
    fn pieces_stop_at_the_cut() {
        let stream: Vec<u8> = (0..10).collect();
        let mut got = Vec::new();
        let mut take = |piece: &[u8]| {
            got.push(piece.to_vec());
            Ok(())
        };
        send_pieces(&stream, 2, 3, &mut None, &mut take).unwrap();
        assert_eq!(got, [vec![2, 3, 4], vec![5, 6, 7], vec![8, 9]]);
        got.clear();
        let mut take = |piece: &[u8]| {
            got.push(piece.to_vec());
            Ok(())
        };
        let cut = send_pieces(&stream, 0, 4, &mut Some(6), &mut take).unwrap_err();
        assert!(matches!(cut, UpstreamError::Unavailable(_)));
        assert_eq!(got, [vec![0, 1, 2, 3], vec![4, 5]]);
        assert!(matches!(
            send_pieces(&stream, 11, 4, &mut None, |_| Ok(())),
            Err(UpstreamError::Status(_))
        ));
    }
}
