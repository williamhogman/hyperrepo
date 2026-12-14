//! The structured event schema.
//!
//! Every daemon and server operation emits one [`Event`] when it ends
//! (R-ENG-OBSERVABLE-BY-DEFAULT): one JSON object per line in
//! `<state>/events/<process>.jsonl`. The benchmark harness and the oracle
//! read these files and `hr stats --json`; nothing else is an interface.
//!
//! Field names and the meaning of an existing field never change. New
//! fields may appear; readers ignore the fields they do not know. A new
//! value of `outcome` is not such an addition: a reader refuses the line.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions, TryLockError};
use std::io::Write;
use std::os::unix::fs::FileExt;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::SyncSender;
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;

use hr_common::{Classify, ErrorInfo};
use serde::{Deserialize, Serialize};

use crate::control::Step;

/// Operation names: the `op` field of an event.
pub mod op {
    /// A worktree was created. Steps: [`super::step`]. Counters:
    /// `create.net_requests`, `create.index.bytes`.
    pub const WORKTREE_CREATE: &str = "worktree.create";
    /// A removal was answered.
    pub const WORKTREE_REMOVE: &str = "worktree.remove";
    /// The late-work check and the final unmount of a removal ended.
    pub const WORKTREE_REAP: &str = "worktree.reap";
    /// A worktree was forked.
    pub const WORKTREE_FORK: &str = "worktree.fork";
    /// One record was attached or refused.
    pub const WORKTREE_ATTACH: &str = "worktree.attach";
    /// A hook query was answered. Fields: `answer` (`empty`, `paths`,
    /// `slash`), `repair`, and `not_honoured` with the reason when the
    /// token was not honoured. Counters: `hook.answer.bytes`,
    /// `hook.answer.path_count`, `hook.walk.entries`,
    /// `hook.seen.appended`.
    pub const HOOK_ANSWER: &str = "hook.answer";
    /// An index template was baked.
    pub const TEMPLATE_BAKE: &str = "template.bake";
    /// A commit was pre-warmed.
    pub const PREWARM: &str = "prewarm";
    /// A ref event arrived and was handled.
    pub const REF_EVENT: &str = "ref.event";
    /// The node mirror was fetched or repacked.
    pub const MIRROR_UPKEEP: &str = "mirror.upkeep";
    /// A tree closure delta was fetched. Counters: `fetch.requests`,
    /// `fetch.tree.count`, `fetch.tree.wire_bytes`.
    pub const FETCH_TREES: &str = "fetch.trees";
    /// One blob batch was fetched. Fields: `reason` (`miss`, `prefetch`).
    /// Counters: `fetch.requests`, `fetch.blob.count`,
    /// `fetch.blob.wire_bytes`, `fetch.blob.content_bytes`.
    pub const FETCH_BLOBS: &str = "fetch.blobs";
    /// A segment stream ended.
    pub const FETCH_SEGMENTS: &str = "fetch.segments";
    /// snapfs took over a session. Fields: `session`, `parked`.
    pub const SNAPFS_START: &str = "snapfs.start";
    /// The store was collected.
    pub const STORE_COLLECT: &str = "store.collect";
    /// A control request ended that has no operation of its own (list,
    /// health, stats), or was refused before it began. Fields: `request`.
    pub const CONTROL_REQUEST: &str = "control.request";
    /// A process started. Fields: `version`, `tier`.
    pub const PROCESS_START: &str = "process.start";
    /// The server ingested a commit.
    pub const SERVER_INGEST: &str = "server.ingest";
    /// The server finished one call.
    pub const SERVER_RPC: &str = "server.rpc";
}

/// Step names of `worktree.create`, in the order of the creation budget
/// (architecture, section 11.1).
pub mod step {
    /// Step 1: socket request, ref and tree checks from memory.
    pub const REQUEST: &str = "request";
    /// Step 2: upper, work directory, top-level directories, record, seen
    /// set, cookie.
    pub const UPPER: &str = "upper";
    /// Step 3: gitdir and `.git` file.
    pub const GITDIR: &str = "gitdir";
    /// Step 5: copy and patch the template, or write a native index.
    pub const INDEX: &str = "index";
    /// Step 4: mount the overlay and look its top-level directories up.
    pub const MOUNT: &str = "mount";
    /// Step 6: symlink and reply.
    pub const REPLY: &str = "reply";
    /// Before step 1, only at a commit the node does not hold: the
    /// snapshot was fetched.
    pub const SNAPSHOT: &str = "snapshot";
    /// Only with `--branch`: the two stock git processes.
    pub const BRANCH: &str = "branch";
}

/// How an operation ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    /// It did what was asked.
    Ok,
    /// It failed; `error` says how.
    Error,
}

/// The `error` object of an event.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EventError {
    /// `hr_common::ErrorKind::name`.
    pub kind: String,
    /// The stable machine id.
    pub code: String,
    /// The message.
    pub message: String,
}

impl From<&ErrorInfo> for EventError {
    fn from(info: &ErrorInfo) -> EventError {
        EventError {
            kind: info.kind.name().to_owned(),
            code: info.code.clone(),
            message: info.message.clone(),
        }
    }
}

/// One finished operation.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Event {
    /// When it ended, nanoseconds since the Unix epoch.
    pub ts_unix_ns: u64,
    /// The process: `hyperrepod`, `snapfs`, `hr-holder`,
    /// `hyperrepo-server`.
    pub process: String,
    /// The operation: one of [`op`].
    pub op: String,
    /// How it ended.
    pub outcome: Outcome,
    /// How long it took, in nanoseconds on the monotonic clock.
    pub dur_ns: u64,
    /// The worktree, as text, when the operation has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub worktree: Option<String>,
    /// The commit, as 40 hex digits, when the operation has one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    /// Timed steps, in order.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub steps: Vec<Step>,
    /// What this one operation added to the process's counters, by
    /// `hr_common::Counter` name. Only non-zero entries.
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub counters: BTreeMap<String, u64>,
    /// Small operation-specific values, as listed with each [`op`].
    #[serde(default, skip_serializing_if = "BTreeMap::is_empty")]
    pub fields: BTreeMap<String, serde_json::Value>,
    /// The failure, when `outcome` is `error`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub error: Option<EventError>,
}

impl Event {
    /// A successful event with no ids, steps, counters or fields.
    #[must_use]
    pub fn ok(process: &str, op: &str, ts_unix_ns: u64, dur_ns: u64) -> Event {
        Event {
            ts_unix_ns,
            process: process.to_owned(),
            op: op.to_owned(),
            outcome: Outcome::Ok,
            dur_ns,
            worktree: None,
            commit: None,
            steps: Vec::new(),
            counters: BTreeMap::new(),
            fields: BTreeMap::new(),
            error: None,
        }
    }

    /// The same event as a failure.
    #[must_use]
    pub fn failed<E: Classify + std::fmt::Display>(mut self, error: &E) -> Event {
        self.outcome = Outcome::Error;
        self.error = Some(EventError::from(&ErrorInfo::of(error)));
        self
    }
}

/// Where events go.
pub trait EventSink: Send + Sync {
    /// Record one event. Never fails the operation that emitted it: a
    /// sink that cannot write counts the loss and carries on.
    fn emit(&self, event: &Event);
}

/// Events waiting for the writer thread of a [`JsonLinesSink`]. When the
/// queue is full an event is dropped and counted, never waited for.
const EVENT_QUEUE: usize = 4096;

/// Where a log's last whole line ends, when that is not the end of the
/// file: `Some(end)` says the bytes from `end` on are an incomplete
/// line. `None` for a file that ends at a line, for an empty one and
/// for anything that is not a regular file. Reads only.
fn torn_from(file: &File) -> std::io::Result<Option<u64>> {
    let metadata = file.metadata()?;
    if !metadata.is_file() {
        return Ok(None);
    }
    let len = metadata.len();
    let mut end = len;
    let mut buffer = [0u8; 4096];
    while end > 0 {
        let size = end.min(4096);
        let block = &mut buffer[..usize::try_from(size).unwrap_or(0)];
        file.read_exact_at(block, end - size)?;
        if let Some(at) = block.iter().rposition(|byte| *byte == b'\n') {
            // Keep the line feed: the line ends just after it.
            end = end - size + u64::try_from(at).unwrap_or(0) + 1;
            break;
        }
        end -= size;
    }
    Ok((end < len).then_some(end))
}

/// Cut a log back to the end of its last whole line. A process that
/// died inside a write, or a write that failed part of the way (a full
/// disk), leaves the start of a line at the end of the file; the next
/// line appended would join it and make one malformed line in the middle
/// of the log, which no reader skips. The cut loses only that incomplete
/// line. Only a regular file is cut.
///
/// The caller holds the log's lock ([`lock`]). Without it the last line
/// of another sink that is inside its write looks torn, and the cut
/// deletes an event that was written.
fn end_at_a_line(file: &File) -> std::io::Result<()> {
    match torn_from(file)? {
        Some(end) => file.set_len(end),
        None => Ok(()),
    }
}

/// Take the log's lock and wait for it: an exclusive advisory lock on
/// the file (`flock`), which every sink holds while it cuts or appends.
/// The kernel releases it when its holder dies.
fn lock(file: &File) -> std::io::Result<()> {
    loop {
        match file.lock() {
            Err(error) if error.kind() == std::io::ErrorKind::Interrupted => {}
            taken => return taken,
        }
    }
}

/// Append one line: under the log's lock, cut a torn tail off and write
/// the line with one `write`.
fn append(mut file: &File, line: &[u8]) -> std::io::Result<()> {
    lock(file)?;
    let written = end_at_a_line(file).and_then(|()| file.write_all(line));
    // A lock that is not released is still this sink's at its next line.
    let _ = file.unlock();
    written
}

/// Appends events to a file, one JSON object per line.
///
/// `emit` encodes the line and hands it to a writer thread through a
/// bounded queue; it never touches the file. A hook answer or a create
/// therefore never waits for a disk that is busy (the prototype saw a
/// 0.9 ms copy take 13 ms at the median while the disk was busy). An
/// event that is not written is dropped and counted in
/// [`JsonLinesSink::dropped`], which each process reports as
/// `events.dropped`: one that finds the queue full or the sink closed,
/// and one whose write fails.
///
/// The log holds whole lines only, but for the last one: an incomplete
/// line at the end of the file, left by a process that died or by a
/// write that failed, is cut off before the next line is written.
///
/// More than one sink may have a log open, in one process or in several
/// (a second daemon that starts on the state of a running one opens the
/// log before it is refused). Every cut and every append is made under
/// an exclusive lock on the file, so no sink cuts into a line another
/// sink is writing and no written line is lost. The rule covers sinks
/// of this type only: a writer that does not take the lock is not
/// protected. On a file that cannot be locked (a file system without
/// `flock`) every event is dropped and counted.
#[derive(Debug)]
pub struct JsonLinesSink {
    queue: Mutex<Option<SyncSender<Vec<u8>>>>,
    writer: Mutex<Option<JoinHandle<()>>>,
    dropped: Arc<AtomicU64>,
}

impl JsonLinesSink {
    /// Open or create the event log at `path`, for appending and for
    /// reading (the cut reads the end of the file), and start the writer
    /// thread.
    ///
    /// An incomplete last line, left by a process that died, is cut off
    /// here when no other sink holds the log's lock at this moment;
    /// otherwise the first append makes the cut. The open never waits
    /// for the lock, and it does not touch the lock of a log that ends
    /// at a line: opening a log that another sink is writing costs that
    /// sink nothing.
    pub fn open(path: &Path) -> std::io::Result<JsonLinesSink> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let file = OpenOptions::new().create(true).read(true).append(true).open(path)?;
        // Read without the lock, this is a hint and no more: the end may
        // be a line that another sink is writing. Only the look under the
        // lock decides.
        if torn_from(&file)?.is_some() {
            match file.try_lock() {
                Ok(()) => {
                    let cut = end_at_a_line(&file);
                    let _ = file.unlock();
                    cut?;
                }
                Err(TryLockError::WouldBlock) => {}
                Err(TryLockError::Error(error)) => return Err(error),
            }
        }
        let (queue, lines) = std::sync::mpsc::sync_channel::<Vec<u8>>(EVENT_QUEUE);
        let dropped = Arc::new(AtomicU64::new(0));
        let lost = Arc::clone(&dropped);
        let writer = std::thread::Builder::new().name("hr-events".into()).spawn(move || {
            // One `write` per line, so that a crash tears at most the
            // last line. A full disk must not fail anything: an event
            // that cannot be appended is counted as dropped. What a
            // failed write left of its line is cut off by the next
            // append, here or in another sink.
            for line in lines {
                if append(&file, &line).is_err() {
                    lost.fetch_add(1, Ordering::Relaxed);
                }
            }
        })?;
        Ok(JsonLinesSink {
            queue: Mutex::new(Some(queue)),
            writer: Mutex::new(Some(writer)),
            dropped,
        })
    }

    /// Events dropped so far: the queue was full, the sink was closed, or
    /// the write failed. Writes happen on the writer thread, so the count
    /// of failed writes is final after [`JsonLinesSink::close`].
    #[must_use]
    pub fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Write out every queued event and stop the writer. Events emitted
    /// afterwards are dropped and counted. A process calls this before it
    /// exits; dropping the sink does the same.
    pub fn close(&self) {
        if let Ok(mut queue) = self.queue.lock() {
            *queue = None;
        }
        if let Some(writer) = self.writer.lock().ok().and_then(|mut writer| writer.take()) {
            let _ = writer.join();
        }
    }
}

impl Drop for JsonLinesSink {
    fn drop(&mut self) {
        self.close();
    }
}

impl EventSink for JsonLinesSink {
    fn emit(&self, event: &Event) {
        let Ok(mut line) = serde_json::to_vec(event) else { return };
        line.push(b'\n');
        let sent = match self.queue.lock() {
            Ok(queue) => queue.as_ref().is_some_and(|queue| queue.try_send(line).is_ok()),
            Err(_) => false,
        };
        if !sent {
            self.dropped.fetch_add(1, Ordering::Relaxed);
        }
    }
}

/// Keeps events in memory, for tests.
#[derive(Debug, Default)]
pub struct MemorySink {
    events: Mutex<Vec<Event>>,
}

impl MemorySink {
    /// Every event emitted so far.
    #[must_use]
    pub fn events(&self) -> Vec<Event> {
        self.events.lock().map(|events| events.clone()).unwrap_or_default()
    }
}

impl EventSink for MemorySink {
    fn emit(&self, event: &Event) {
        if let Ok(mut events) = self.events.lock() {
            events.push(event.clone());
        }
    }
}

/// Parse an event log. A torn last line (one with no line feed after
/// it), left by a crash, is skipped; any other malformed line is an
/// error with its line number, counted from 1. An event with an
/// `outcome` or a field type this build does not know is such an error;
/// a field it does not know is ignored.
pub fn read_events(text: &str) -> Result<Vec<Event>, (usize, serde_json::Error)> {
    let mut events = Vec::new();
    let complete = text.ends_with('\n');
    let lines: Vec<&str> = text.lines().collect();
    for (index, line) in lines.iter().enumerate() {
        match serde_json::from_str(line) {
            Ok(event) => events.push(event),
            Err(_) if index + 1 == lines.len() && !complete => {}
            Err(error) => return Err((index + 1, error)),
        }
    }
    Ok(events)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn an_event_is_one_line_and_reads_back() {
        let mut event =
            Event::ok("hyperrepod", op::WORKTREE_CREATE, 1_700_000_000_000_000_000, 1_960_000);
        event.worktree = Some("01ARZ3NDEKTSV4RRFFQ69G5FAV".into());
        event.steps.push(Step { name: step::INDEX.into(), dur_ns: 900_000 });
        event.counters.insert(hr_common::Counter::CreateNetRequests.name().into(), 0);
        let dir = std::env::temp_dir().join(format!("hr-api-events-{}", std::process::id()));
        let path = dir.join("events/hyperrepod.jsonl");
        let sink = JsonLinesSink::open(&path).unwrap();
        sink.emit(&event);
        sink.emit(&event);
        sink.close();
        assert_eq!(sink.dropped(), 0);
        // After the close there is no writer: the loss is counted.
        sink.emit(&event);
        assert_eq!(sink.dropped(), 1);
        let mut text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(text.lines().count(), 2);
        assert_eq!(read_events(&text).unwrap(), vec![event.clone(), event.clone()]);
        // A crash mid-line loses that line only.
        text.push_str("{\"ts_unix_ns\":1,\"proc");
        assert_eq!(read_events(&text).unwrap().len(), 2);
        assert_eq!(read_events("nonsense\n{}\n").unwrap_err().0, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn a_failure_carries_kind_and_code() {
        let error = crate::ConfigError::Value { key: "snapfs.threads", message: "too many".into() };
        let event = Event::ok("snapfs", op::PROCESS_START, 0, 0).failed(&error);
        let memory = MemorySink::default();
        memory.emit(&event);
        let stored = &memory.events()[0];
        assert_eq!(stored.outcome, Outcome::Error);
        let error = stored.error.as_ref().unwrap();
        assert_eq!((error.kind.as_str(), error.code.as_str()), ("invalid", "config.value"));
    }

    fn scratch(name: &str) -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("hr-api-events-{}-{name}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    fn numbered(ts_unix_ns: u64) -> Event {
        Event::ok("hyperrepod", op::WORKTREE_REMOVE, ts_unix_ns, 7)
    }

    #[test]
    fn the_json_text_of_an_event_is_pinned() {
        let mut full = Event::ok("hyperrepod", op::WORKTREE_CREATE, 1_700_000_000_000_000_000, 9);
        full.worktree = Some("01ARZ3NDEKTSV4RRFFQ69G5FAV".into());
        full.commit = Some("deadbeef00000000000000000000000000000000".into());
        full.steps.push(Step { name: step::INDEX.into(), dur_ns: 900_000 });
        full.counters.insert("create.net_requests".into(), 2);
        full.fields.insert("answer".into(), "paths".into());
        full.fields.insert("repair".into(), true.into());
        full.outcome = Outcome::Error;
        full.error = Some(EventError {
            kind: "refused".into(),
            code: "worktree.busy".into(),
            message: "s007 is in use".into(),
        });
        let full_text = concat!(
            r#"{"ts_unix_ns":1700000000000000000,"process":"hyperrepod","op":"worktree.create","#,
            r#""outcome":"error","dur_ns":9,"worktree":"01ARZ3NDEKTSV4RRFFQ69G5FAV","#,
            r#""commit":"deadbeef00000000000000000000000000000000","#,
            r#""steps":[{"name":"index","dur_ns":900000}],"counters":{"create.net_requests":2},"#,
            r#""fields":{"answer":"paths","repair":true},"#,
            r#""error":{"kind":"refused","code":"worktree.busy","message":"s007 is in use"}}"#
        );
        let bare = Event::ok("snapfs", op::PROCESS_START, 1, 0);
        let bare_text =
            r#"{"ts_unix_ns":1,"process":"snapfs","op":"process.start","outcome":"ok","dur_ns":0}"#;
        for (event, text) in [(&full, full_text), (&bare, bare_text)] {
            assert_eq!(serde_json::to_string(event).unwrap(), text);
            assert_eq!(&serde_json::from_str::<Event>(text).unwrap(), event);
            // A reader ignores a field it does not know, here and in the
            // objects inside.
            let newer = format!("{},\"zz_unknown\":[1]}}", text.strip_suffix('}').unwrap())
                .replace(r#"{"name":"index","#, r#"{"zz_unknown":null,"name":"index","#)
                .replace(r#"{"kind":"refused","#, r#"{"zz_unknown":{},"kind":"refused","#);
            assert_eq!(&serde_json::from_str::<Event>(&newer).unwrap(), event, "{newer}");
            assert_eq!(read_events(&format!("{newer}\n")).unwrap(), std::slice::from_ref(event));
        }
        // The five fields of every event are required, and an outcome
        // this build does not know is refused.
        for key in ["ts_unix_ns", "process", "op", "outcome", "dur_ns"] {
            let mut value: serde_json::Value = serde_json::from_str(bare_text).unwrap();
            value.as_object_mut().unwrap().remove(key).unwrap();
            assert!(serde_json::from_value::<Event>(value).is_err(), "{key}");
        }
        let unknown = bare_text.replace(r#""outcome":"ok""#, r#""outcome":"skipped""#);
        assert!(serde_json::from_str::<Event>(&unknown).is_err());
    }

    #[test]
    fn every_operation_and_step_name_is_pinned() {
        // The names other processes, the harness and the oracle match on:
        // the text of each is part of the schema.
        assert_eq!(
            [
                op::WORKTREE_CREATE,
                op::WORKTREE_REMOVE,
                op::WORKTREE_REAP,
                op::WORKTREE_FORK,
                op::WORKTREE_ATTACH,
                op::HOOK_ANSWER,
                op::TEMPLATE_BAKE,
                op::PREWARM,
                op::REF_EVENT,
                op::MIRROR_UPKEEP,
                op::FETCH_TREES,
                op::FETCH_BLOBS,
                op::FETCH_SEGMENTS,
                op::SNAPFS_START,
                op::STORE_COLLECT,
                op::CONTROL_REQUEST,
                op::PROCESS_START,
                op::SERVER_INGEST,
                op::SERVER_RPC,
            ],
            [
                "worktree.create",
                "worktree.remove",
                "worktree.reap",
                "worktree.fork",
                "worktree.attach",
                "hook.answer",
                "template.bake",
                "prewarm",
                "ref.event",
                "mirror.upkeep",
                "fetch.trees",
                "fetch.blobs",
                "fetch.segments",
                "snapfs.start",
                "store.collect",
                "control.request",
                "process.start",
                "server.ingest",
                "server.rpc",
            ]
        );
        assert_eq!(
            [
                step::REQUEST,
                step::UPPER,
                step::GITDIR,
                step::INDEX,
                step::MOUNT,
                step::REPLY,
                step::SNAPSHOT,
                step::BRANCH,
            ],
            ["request", "upper", "gitdir", "index", "mount", "reply", "snapshot", "branch"]
        );
    }

    #[test]
    fn a_log_reads_by_two_rules_a_torn_last_line_and_everything_else() {
        let line = |ts: u64| serde_json::to_string(&numbered(ts)).unwrap();
        let nine = line(9);
        let torn = &nine[..20];
        // Whole lines read back, with or without a torn last line.
        let whole = format!("{}\n{}\n{}\n", line(1), line(2), line(3));
        assert_eq!(read_events(&whole).unwrap(), [numbered(1), numbered(2), numbered(3)]);
        assert_eq!(read_events(&format!("{whole}{torn}")).unwrap().len(), 3);
        assert!(read_events("").unwrap().is_empty());
        assert!(read_events(torn).unwrap().is_empty());
        // A malformed line that is not the last is an error, with the
        // number of that line.
        for bad in 1..=4 {
            let lines: Vec<String> =
                (1..=4u64).map(|at| if at == bad { torn.to_owned() } else { line(at) }).collect();
            let complete = format!("{}\n", lines.join("\n"));
            let at = usize::try_from(bad).unwrap();
            assert_eq!(read_events(&complete).unwrap_err().0, at, "line {bad} of a whole log");
            if bad < 4 {
                // The same with a last line that has no line feed.
                let open = lines.join("\n");
                assert_eq!(read_events(&open).unwrap_err().0, at, "line {bad}, open end");
            }
        }
        // A malformed last line that is complete is no torn line.
        assert_eq!(read_events(&format!("{}\n{torn}\n", line(1))).unwrap_err().0, 2);
        assert_eq!(read_events("nonsense\n").unwrap_err().0, 1);
        // An empty line is malformed, wherever it is complete.
        assert_eq!(read_events(&format!("{}\n\n{}\n", line(1), line(2))).unwrap_err().0, 2);
        // A line whose outcome this build does not know fails the read.
        let newer = line(2).replace(r#""outcome":"ok""#, r#""outcome":"skipped""#);
        assert_eq!(read_events(&format!("{}\n{newer}\n", line(1))).unwrap_err().0, 2);
    }

    #[test]
    fn a_torn_tail_is_cut_when_the_log_is_opened_again() {
        let dir = scratch("torn");
        let path = dir.join("events/hyperrepod.jsonl");
        let append = |bytes: &[u8]| {
            let mut file = OpenOptions::new().append(true).open(&path).unwrap();
            file.write_all(bytes).unwrap();
        };
        let emit = |events: &[u64]| {
            let sink = JsonLinesSink::open(&path).unwrap();
            for ts in events {
                sink.emit(&numbered(*ts));
            }
            sink.close();
            assert_eq!(sink.dropped(), 0);
        };
        let read = || read_events(&std::fs::read_to_string(&path).unwrap()).map(|all| all.len());
        emit(&[1, 2]);
        // The process dies inside its third line; the next one starts.
        append(b"{\"ts_unix_ns\":3,\"proc");
        assert_eq!(read().unwrap(), 2);
        emit(&[4, 5, 6]);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            read_events(&text).unwrap(),
            [numbered(1), numbered(2), numbered(4), numbered(5), numbered(6)]
        );
        assert_eq!(text.lines().count(), 5);
        // A torn tail longer than one block, and one that ends inside a
        // character of two bytes: both are cut at the last line feed.
        let mut long = b"{\"ts_unix_ns\":7,\"process\":\"".to_vec();
        long.extend(std::iter::repeat_n(b'x', 10_000));
        long.extend_from_slice("\u{e9}".as_bytes().split_last().unwrap().1);
        append(&long);
        assert!(std::fs::read_to_string(&path).is_err(), "the tail is not UTF-8");
        emit(&[8]);
        assert_eq!(read().unwrap(), 6);
        // Whole lines are never cut: opening and closing changes nothing.
        let before = std::fs::read(&path).unwrap();
        emit(&[]);
        assert_eq!(std::fs::read(&path).unwrap(), before);
        // A log that is one torn line becomes an empty log.
        std::fs::write(&path, b"{\"ts_unix_ns\":1,").unwrap();
        emit(&[]);
        assert_eq!(std::fs::read(&path).unwrap(), b"");
        // Lines that end with a line feed are kept as they are, also the
        // malformed ones: only an incomplete tail is cut.
        std::fs::write(&path, b"nonsense\n\n").unwrap();
        emit(&[1]);
        assert!(std::fs::read(&path).unwrap().starts_with(b"nonsense\n\n{"));
        assert_eq!(read().unwrap_err().0, 1);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// `/dev/full` takes an open and fails every write with ENOSPC. It
    /// exists on Linux only.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_event_whose_write_fails_is_counted_as_dropped() {
        let full = Path::new("/dev/full");
        let mut probe = OpenOptions::new().append(true).open(full).unwrap();
        assert_eq!(
            probe.write_all(b"x").unwrap_err().kind(),
            std::io::ErrorKind::StorageFull,
            "/dev/full does not refuse writes here"
        );
        let sink = JsonLinesSink::open(full).unwrap();
        for ts in 1..=25 {
            sink.emit(&numbered(ts));
        }
        sink.close();
        assert_eq!(sink.dropped(), 25);
        // After the close the count goes on: no writer is left.
        sink.emit(&numbered(26));
        assert_eq!(sink.dropped(), 26);
    }

    #[test]
    fn a_torn_tail_is_cut_by_the_next_append_of_an_open_sink() {
        // Another process dies inside a line while this sink has the log
        // open: the cut at open is long past, the next append makes it.
        let dir = scratch("append");
        let path = dir.join("events/hyperrepod.jsonl");
        let sink = JsonLinesSink::open(&path).unwrap();
        sink.emit(&numbered(1));
        // Wait for the line, so that the torn piece lands after it.
        while std::fs::read(&path).unwrap().last() != Some(&b'\n') {
            std::thread::sleep(std::time::Duration::from_millis(1));
        }
        let mut other = OpenOptions::new().append(true).open(&path).unwrap();
        other.write_all(b"{\"ts_unix_ns\":2,\"proc").unwrap();
        sink.emit(&numbered(3));
        sink.close();
        assert_eq!(sink.dropped(), 0);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(read_events(&text).unwrap(), [numbered(1), numbered(3)]);
        assert_eq!(text.lines().count(), 2);
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn an_open_cuts_nothing_and_an_append_waits_while_another_sink_writes() {
        let dir = scratch("held");
        let path = dir.join("events/hyperrepod.jsonl");
        let first = JsonLinesSink::open(&path).unwrap();
        first.emit(&numbered(1));
        first.emit(&numbered(2));
        first.close();
        // Another sink is inside its append: it holds the log's lock and
        // has written the first half of its line. The test stands in for
        // it, so that the moment lasts as long as the test needs.
        let mut line = serde_json::to_vec(&numbered(3)).unwrap();
        line.push(b'\n');
        let (head, rest) = line.split_at(20);
        let mut other = OpenOptions::new().append(true).open(&path).unwrap();
        other.lock().unwrap();
        other.write_all(head).unwrap();
        let during = std::fs::read(&path).unwrap();
        assert!(!during.ends_with(b"\n"));
        // An open at this moment does not wait and does not take the
        // half line for a torn tail. It runs on a thread of its own, so
        // that an open that does wait fails the test and does not hang it.
        let (opened, open) = std::sync::mpsc::channel();
        let opener = {
            let path = path.clone();
            std::thread::spawn(move || opened.send(JsonLinesSink::open(&path)).unwrap())
        };
        let Ok(sink) = open.recv_timeout(std::time::Duration::from_secs(10)) else {
            other.unlock().unwrap();
            opener.join().unwrap();
            panic!("the open waited for the lock");
        };
        opener.join().unwrap();
        let sink = sink.unwrap();
        assert_eq!(std::fs::read(&path).unwrap(), during, "the open cut a line being written");
        // Its own line waits for the lock; `emit` does not.
        sink.emit(&numbered(4));
        std::thread::sleep(std::time::Duration::from_millis(200));
        assert_eq!(std::fs::read(&path).unwrap(), during, "a line went into another sink's line");
        other.write_all(rest).unwrap();
        other.unlock().unwrap();
        sink.close();
        assert_eq!(sink.dropped(), 0);
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(
            read_events(&text).unwrap(),
            [numbered(1), numbered(2), numbered(3), numbered(4)]
        );
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn two_open_sinks_take_turns_on_one_log() {
        // The lock is held for one append, not for the life of a sink:
        // a sink that is open and idle keeps no other sink from writing.
        let dir = scratch("turns");
        let path = dir.join("events/hyperrepod.jsonl");
        let (one, two) = (JsonLinesSink::open(&path).unwrap(), JsonLinesSink::open(&path).unwrap());
        let lines = || std::fs::read(&path).unwrap().iter().filter(|byte| **byte == b'\n').count();
        let mut in_time = true;
        for ts in 1..=6 {
            let sink = if ts % 2 == 1 { &one } else { &two };
            sink.emit(&numbered(ts));
            // Wait for this line before the other sink writes the next.
            let began = std::time::Instant::now();
            while lines() < usize::try_from(ts).unwrap() && in_time {
                in_time = began.elapsed() < std::time::Duration::from_secs(10);
                std::thread::sleep(std::time::Duration::from_millis(1));
            }
        }
        // Closed in this order, a sink that waits for the other's lock is
        // let go and the test ends either way.
        one.close();
        two.close();
        assert!(in_time, "a line waited for a sink that was idle");
        assert_eq!((one.dropped(), two.dropped()), (0, 0));
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(read_events(&text).unwrap(), (1..=6).map(numbered).collect::<Vec<_>>());
        std::fs::remove_dir_all(&dir).unwrap();
    }

    #[test]
    fn events_of_a_live_sink_survive_other_sinks_that_open_its_log() {
        // A second daemon that starts on the state of a running one opens
        // the same log. Lines of more than one page, so that a write is
        // in flight for a while; the other sinks open and close as fast
        // as they can and emit nothing.
        const EVENTS: u64 = 3_000;
        let dir = scratch("shared");
        let path = dir.join("events/hyperrepod.jsonl");
        let writer = JsonLinesSink::open(&path).unwrap();
        let done = std::sync::atomic::AtomicBool::new(false);
        let opens = AtomicU64::new(0);
        let mut event = numbered(0);
        event.fields.insert("pad".into(), "x".repeat(6_000).into());
        std::thread::scope(|scope| {
            for _ in 0..4 {
                scope.spawn(|| {
                    while !done.load(Ordering::Relaxed) {
                        JsonLinesSink::open(&path).unwrap().close();
                        opens.fetch_add(1, Ordering::Relaxed);
                    }
                });
            }
            for ts in 1..=EVENTS {
                event.ts_unix_ns = ts;
                writer.emit(&event);
                // Paced, so that the queue seldom fills. An event that
                // does find it full is counted, and the sum below holds.
                if ts % 64 == 0 {
                    std::thread::sleep(std::time::Duration::from_millis(1));
                }
            }
            writer.close();
            done.store(true, Ordering::Relaxed);
        });
        assert!(opens.load(Ordering::Relaxed) > 0);
        let text = std::fs::read_to_string(&path).unwrap();
        let read = read_events(&text).unwrap();
        let written = u64::try_from(read.len()).unwrap();
        assert_eq!(written + writer.dropped(), EVENTS, "an event is neither written nor counted");
        assert!(written > 0);
        assert!(read.windows(2).all(|pair| pair[0].ts_unix_ns < pair[1].ts_unix_ns));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A FIFO that nobody reads takes about 64 KiB and then blocks the
    /// writer thread inside its `write`: the queue fills. Run on Linux
    /// only: a FIFO opened for reading and writing, and locked, is not
    /// known to behave the same elsewhere.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_full_queue_drops_and_counts_and_never_makes_emit_wait() {
        use std::io::Read;
        const EVENTS: u64 = 20_000;
        let dir = scratch("queue");
        let fifo = dir.join("events.fifo");
        assert!(std::process::Command::new("mkfifo").arg(&fifo).status().unwrap().success());
        let sink = Arc::new(JsonLinesSink::open(&fifo).unwrap());
        let (finished, emitted) = std::sync::mpsc::channel();
        let emitter = {
            let sink = Arc::clone(&sink);
            std::thread::spawn(move || {
                for ts in 1..=EVENTS {
                    sink.emit(&numbered(ts));
                }
                let _ = finished.send(sink.dropped());
            })
        };
        // 20,000 emits are a few milliseconds of work. An `emit` that
        // waits for the writer never ends here, because nothing reads.
        let dropped_while_blocked = emitted.recv_timeout(std::time::Duration::from_secs(30));
        // Now a reader lets the writer (and an `emit` that waited) go on.
        let reader = {
            let fifo = fifo.clone();
            std::thread::spawn(move || {
                let mut bytes = Vec::new();
                File::open(&fifo).unwrap().read_to_end(&mut bytes).unwrap();
                bytes
            })
        };
        emitter.join().unwrap();
        sink.close();
        let text = String::from_utf8(reader.join().unwrap()).unwrap();
        let dropped_while_blocked =
            dropped_while_blocked.expect("emit waited for a writer that was blocked");
        // What the queue and the pipe could not take was dropped at once,
        // and counted; what they took was written when the reader came.
        let line = serde_json::to_vec(&numbered(1)).unwrap().len() + 1;
        let fits = u64::try_from(EVENT_QUEUE + 1 + (1 << 20) / line).unwrap();
        assert!(dropped_while_blocked >= EVENTS - fits, "{dropped_while_blocked} dropped");
        assert_eq!(sink.dropped(), dropped_while_blocked);
        let read = read_events(&text).unwrap();
        let written = u64::try_from(read.len()).unwrap();
        assert_eq!(written + sink.dropped(), EVENTS);
        // The queue takes a burst of 4,096 events: the number is written
        // out, so that a smaller queue fails here.
        assert!(written >= 4_096, "{written} written");
        // Dropped events are missing, the others are whole and in order.
        assert!(read.windows(2).all(|pair| pair[0].ts_unix_ns < pair[1].ts_unix_ns));
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// Set in the child process of the test below: the path of the log.
    #[cfg(target_os = "linux")]
    const FULL_DISK_CHILD: &str = "HR_API_TEST_FULL_DISK_CHILD";
    #[cfg(target_os = "linux")]
    const FULL_DISK_TEST: &str =
        "event::tests::a_write_that_fails_inside_a_line_loses_that_event_only";

    /// A write that fails part of the way through a line, on a regular
    /// file: the child runs under a file size limit with its signal
    /// ignored, so a write over the limit is a short write and then an
    /// error, as on a full disk. Linux only: the limit and the signal
    /// are set through `sh`, and nobody ran this elsewhere.
    #[cfg(target_os = "linux")]
    #[test]
    fn a_write_that_fails_inside_a_line_loses_that_event_only() {
        if let Some(path) = std::env::var_os(FULL_DISK_CHILD) {
            // The child. The limit is 512 or 1,024 bytes, as `sh` counts.
            let sink = JsonLinesSink::open(Path::new(&path)).unwrap();
            let mut long = numbered(2);
            long.fields.insert("pad".into(), "x".repeat(3_000).into());
            sink.emit(&numbered(1));
            sink.emit(&long);
            sink.emit(&numbered(3));
            sink.emit(&numbered(4));
            sink.close();
            println!("CHILD dropped={}", sink.dropped());
            return;
        }
        let dir = scratch("limit");
        let path = dir.join("events/hyperrepod.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        let script = format!(
            "trap '' XFSZ && ulimit -f 1 && exec \"$0\" --exact {FULL_DISK_TEST} --nocapture"
        );
        let output = std::process::Command::new("sh")
            .arg("-c")
            .arg(&script)
            .arg(std::env::current_exe().unwrap())
            .env(FULL_DISK_CHILD, &path)
            .output()
            .unwrap();
        let said = String::from_utf8_lossy(&output.stdout);
        assert!(output.status.success(), "{said} {}", String::from_utf8_lossy(&output.stderr));
        // The long event did not fit: it was counted, and what was
        // written of it is gone, so the two events after it read back.
        assert!(said.contains("CHILD dropped=1"), "{said}");
        let text = std::fs::read_to_string(&path).unwrap();
        assert_eq!(read_events(&text).unwrap(), [numbered(1), numbered(3), numbered(4)]);
        assert_eq!(text.lines().count(), 3);
        assert!(text.ends_with('\n'));
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
