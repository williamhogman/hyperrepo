//! The ref event log and the watch hub.
//!
//! Every move of a watched ref becomes one event with a cursor that
//! increases by one, published after the new commit's ingest, so that an
//! event names a commit that was mountable when it was published
//! (B-INGEST is measured to this point and on to the node). What
//! happens when the commit table later loses that commit is in
//! `crate::upkeep`.
//!
//! ## File: `<state>/refs.log`
//!
//! The `hr_common::durable` header (magic `HRREFLG\0`, version 1), then
//! records, appended and synced, one per event:
//!
//! ```text
//! 0   len          u32le   bytes of the body
//! 4   body:
//!       cursor            u64le
//!       ingested_unix_ms  u64le
//!       old_commit        20 bytes, zero when the ref was created
//!       new_commit        20 bytes, zero when the ref was deleted
//!       root_tree         20 bytes, zero when the ref was deleted
//!       ref name          the rest, UTF-8
//! 4+len checksum   u64le   checksum64 of len and body
//! ```
//!
//! A torn tail is dropped at start: an event that was not durable was
//! never sent. The log keeps the last 100,000 events; a node whose
//! cursor is older gets `reset`. The file is rewritten, by rename, when
//! it holds twice that many events.
//!
//! A record with cursor 0 is not an event but a *tip*: the commit a ref
//! was last published at (`new_commit`; the other fields are zero).
//! Events have cursors from 1. A rewrite puts one tip for every
//! published ref before the events it keeps, and tips stand nowhere
//! else: a tip after an event is damage.
//!
//! ## What the hub knows
//!
//! Beside the events, the hub keeps the commit each ref was last
//! published at ([`RefHub::tips`]). The upkeep loop compares that with
//! the mirror and publishes the difference, so an event lost between a
//! fetch and its publish (a crash) is published at the next start. The
//! tips are rebuilt from the file: its tip records first, then its
//! events over them. A ref whose last event was cut from the file is
//! therefore still known after a restart: it is not published again as
//! created, and its deletion upstream is published as a deletion.
//!
//! ## Patterns
//!
//! A ref pattern is a full ref name or a name with one `*`, which
//! stands for any run of characters, `/` included: the form of a git
//! refspec ([`check_pattern`]). Matching is one comparison of a prefix
//! and one of a suffix. A watch names at most [`MAX_PATTERNS`].
//!
//! ## Locks
//!
//! The log lock (the file) is taken first and held over the append and
//! its sync; the memory lock is held only to read or to add one event,
//! never over a system call and never while a pattern is matched: a
//! replay copies a page of the events after the cursor out (one pointer
//! each, at most [`REPLAY_PAGE`]) and filters them after it let go. A
//! watcher therefore never waits for a disk, and a publish never waits
//! for a watcher's patterns.
//!
//! ## What a watcher holds
//!
//! A replay is cut into pages of [`REPLAY_PAGE`] events. A watcher that
//! is far behind is sent one page, and the next one when the first is
//! on its stream; a watcher that does not read holds one page and the
//! messages of its stream's queue, however long the log is. How many
//! watchers a server has is not bounded here (no call checks the
//! caller, Q-SEC-3).

use std::collections::{BTreeMap, VecDeque};
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, PoisonError, RwLock};

use hr_common::durable::{DurableError, FileKind};
use hr_core::Oid;
use tokio::sync::watch;

use crate::ServerError;
use crate::log::RecordLog;

/// The file kind of the ref log.
pub const REF_LOG_FILE: FileKind = FileKind { magic: *b"HRREFLG\0", name: "ref log", version: 1 };

/// Events kept for replay.
pub const REF_LOG_KEEP: u64 = 100_000;

/// The most events one [`RefHub::replay`] considers: what a watcher
/// holds of the log at one time.
pub const REPLAY_PAGE: usize = 1024;

/// The most patterns one `WatchRefs` call or `service.watched_refs`
/// may name.
pub const MAX_PATTERNS: usize = 256;

/// The longest pattern, in bytes: the longest path a system gives a
/// loose ref.
pub const MAX_PATTERN_BYTES: usize = 4096;

/// Bytes of an event body before the ref name.
const FIXED_BODY: usize = 8 + 8 + 3 * 20;

/// One event of the log.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LoggedEvent {
    /// The cursor.
    pub cursor: u64,
    /// The ref.
    pub name: String,
    /// The old commit.
    pub old: Option<Oid>,
    /// The new commit.
    pub new: Option<Oid>,
    /// The root tree of the new commit.
    pub root_tree: Option<Oid>,
    /// When the ingest ended.
    pub ingested_unix_ms: u64,
}

impl LoggedEvent {
    fn encode(&self) -> Vec<u8> {
        let mut body = Vec::with_capacity(FIXED_BODY + self.name.len());
        body.extend_from_slice(&self.cursor.to_le_bytes());
        body.extend_from_slice(&self.ingested_unix_ms.to_le_bytes());
        for id in [self.old, self.new, self.root_tree] {
            body.extend_from_slice(id.unwrap_or(Oid::ZERO).as_bytes());
        }
        body.extend_from_slice(self.name.as_bytes());
        body
    }

    fn decode(body: &[u8]) -> Option<LoggedEvent> {
        let (fixed, name) = body.split_at_checked(FIXED_BODY)?;
        let word = |at: usize| fixed.get(at..at + 8)?.try_into().ok().map(u64::from_le_bytes);
        let id = |at: usize| {
            let oid = Oid::from_slice(fixed.get(at..at + 20)?).ok()?;
            Some((!oid.is_zero()).then_some(oid))
        };
        Some(LoggedEvent {
            cursor: word(0)?,
            ingested_unix_ms: word(8)?,
            old: id(16)?,
            new: id(36)?,
            root_tree: id(56)?,
            name: std::str::from_utf8(name).ok().filter(|name| !name.is_empty())?.to_owned(),
        })
    }
}

/// What a watcher is sent after its cursor.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Replay {
    /// The cursor is older than the log, or newer than its head: the
    /// watcher is sent a `reset` and continues from `head`.
    Reset {
        /// The newest cursor.
        head: u64,
    },
    /// The matching events of one page after the cursor, oldest first.
    /// Every event up to `head` was considered, so the watcher continues
    /// from `head` also when none matched. `head` is the newest cursor
    /// when the page reached it ([`RefHub::head`]); a watcher that is
    /// further behind asks again from `head`.
    Events {
        /// The matching events.
        events: Vec<LoggedEvent>,
        /// The cursor of the last event considered.
        head: u64,
    },
}

/// Check that `pattern` is a ref pattern: not empty, at most
/// [`MAX_PATTERN_BYTES`] long, with at most one `*` and no `?`. `field`
/// names where it came from, for the error.
pub fn check_pattern(field: &'static str, pattern: &str) -> Result<(), ServerError> {
    let invalid = |reason: String| Err(ServerError::Invalid { field, reason });
    if pattern.is_empty() {
        return invalid("an empty ref pattern matches no ref".into());
    }
    if pattern.len() > MAX_PATTERN_BYTES {
        return invalid(format!(
            "a ref pattern of {} bytes; the longest is {MAX_PATTERN_BYTES}",
            pattern.len()
        ));
    }
    let stars = pattern.bytes().filter(|byte| *byte == b'*').count();
    if stars > 1 || pattern.contains('?') {
        // Shown cut: the pattern is the caller's and can be long.
        let shown: String = pattern.chars().take(64).collect();
        return invalid(format!(
            "{shown:?} is not a ref pattern: a pattern is a full ref name or has one `*`"
        ));
    }
    Ok(())
}

/// Check a list of ref patterns: at most [`MAX_PATTERNS`], each a
/// pattern by [`check_pattern`].
pub fn check_patterns(field: &'static str, patterns: &[String]) -> Result<(), ServerError> {
    if patterns.len() > MAX_PATTERNS {
        return Err(ServerError::Invalid {
            field,
            reason: format!("{} ref patterns; the most is {MAX_PATTERNS}", patterns.len()),
        });
    }
    patterns.iter().try_for_each(|pattern| check_pattern(field, pattern))
}

/// Whether `name` matches a ref pattern: the first `*` of the pattern
/// stands for any run of characters, `/` included (as in a refspec),
/// and every other character for itself. Time follows the length of
/// the pattern. A text that [`check_pattern`] refuses is matched the
/// same way: whatever follows its first `*` is taken literally, so it
/// matches no ref git would take.
#[must_use]
pub fn pattern_matches(pattern: &str, name: &str) -> bool {
    match pattern.split_once('*') {
        None => pattern == name,
        Some((prefix, suffix)) => {
            name.len() >= prefix.len() + suffix.len()
                && name.starts_with(prefix)
                && name.ends_with(suffix)
        }
    }
}

/// Whether `name` matches any of `patterns`. No pattern at all matches
/// every ref.
#[must_use]
pub fn matches_any(patterns: &[String], name: &str) -> bool {
    patterns.is_empty() || patterns.iter().any(|pattern| pattern_matches(pattern, name))
}

#[derive(Debug, Default)]
struct Memory {
    /// The events kept for replay, oldest first. Shared, so that a
    /// replay takes them out of the lock without copying them.
    events: VecDeque<Arc<LoggedEvent>>,
    /// The newest cursor.
    head: u64,
    /// The commit each ref was last published at.
    tips: BTreeMap<String, Oid>,
}

impl Memory {
    fn add(&mut self, event: LoggedEvent, keep: u64) {
        self.head = event.cursor;
        match event.new {
            Some(commit) => self.tips.insert(event.name.clone(), commit),
            None => self.tips.remove(&event.name),
        };
        self.events.push_back(Arc::new(event));
        while self.events.len() as u64 > keep {
            self.events.pop_front();
        }
    }
}

/// The record of a tip: see the module documentation.
fn tip_record(name: &str, commit: Oid) -> Vec<u8> {
    let tip = LoggedEvent {
        cursor: 0,
        name: name.to_owned(),
        old: None,
        new: Some(commit),
        root_tree: None,
        ingested_unix_ms: 0,
    };
    tip.encode()
}

/// The file and how many of its records are tips, not events.
#[derive(Debug)]
struct Log {
    file: RecordLog,
    tips: u64,
}

impl Log {
    /// The events in the file.
    fn events(&self) -> u64 {
        self.file.records().saturating_sub(self.tips)
    }
}

/// The log and its subscribers. One per server.
#[derive(Debug)]
pub struct RefHub {
    keep: u64,
    log: Mutex<Log>,
    memory: RwLock<Memory>,
    wake: watch::Sender<u64>,
    closed: AtomicBool,
}

impl RefHub {
    /// Open or create the log at `path`. A torn tail is dropped.
    pub fn open(path: &Path) -> Result<RefHub, ServerError> {
        RefHub::open_keeping(path, REF_LOG_KEEP)
    }

    /// As [`RefHub::open`], keeping `keep` events for replay instead of
    /// [`REF_LOG_KEEP`]: a server with a smaller replay window.
    pub fn open_keeping(path: &Path, keep: u64) -> Result<RefHub, ServerError> {
        let keep = keep.max(1);
        let (file, bodies) = RecordLog::open(path, REF_LOG_FILE)?;
        let damaged = |what| DurableError::Damaged { kind: REF_LOG_FILE.name, what };
        let mut memory = Memory::default();
        let (mut tips, mut events) = (0u64, 0u64);
        for body in &bodies {
            let event = LoggedEvent::decode(body).ok_or(damaged("event body"))?;
            if event.cursor == 0 {
                // A tip: where a ref stood when the file was rewritten.
                // Tips come before every event.
                let (true, Some(commit)) = (events == 0, event.new) else {
                    return Err(damaged("tip record").into());
                };
                memory.tips.insert(event.name, commit);
                tips += 1;
                continue;
            }
            // Cursors increase by one. A gap would hide an event from
            // every watcher.
            if events != 0 && event.cursor != memory.head + 1 {
                return Err(damaged("cursor order").into());
            }
            memory.add(event, keep);
            events += 1;
        }
        let (wake, _) = watch::channel(memory.head);
        Ok(RefHub {
            keep,
            log: Mutex::new(Log { file, tips }),
            memory: RwLock::new(memory),
            wake,
            closed: AtomicBool::new(false),
        })
    }

    /// Append an event, sync it and wake every watcher. The log assigns
    /// the cursor: `event.cursor` is ignored. Returns the cursor.
    ///
    /// An event that is in the file is published, whatever happens
    /// after: it is added to memory before the file is trimmed, so that
    /// its cursor is never given to another event. An error from the
    /// trim is returned after that; the event stands, and the next
    /// publish trims again.
    pub fn publish(&self, event: &LoggedEvent) -> Result<u64, ServerError> {
        if event.name.is_empty() {
            return Err(ServerError::Invalid {
                field: "ref",
                reason: "an event names a ref".into(),
            });
        }
        // The log lock orders publishers; the cursor is read under it.
        let mut log = self.log.lock().unwrap_or_else(PoisonError::into_inner);
        let cursor = self.head() + 1;
        let event = LoggedEvent { cursor, ..event.clone() };
        log.file.append(&event.encode(), true)?;
        self.memory.write().unwrap_or_else(PoisonError::into_inner).add(event, self.keep);
        self.wake.send_replace(cursor);
        if log.events() >= self.keep.saturating_mul(2) {
            // The file without the events that left the replay window.
            // Every ref's tip goes first: the events dropped here are
            // the only other record of where a quiet ref stands.
            let (records, tips) = {
                let memory = self.memory.read().unwrap_or_else(PoisonError::into_inner);
                let mut records: Vec<Vec<u8>> =
                    memory.tips.iter().map(|(name, commit)| tip_record(name, *commit)).collect();
                let tips = records.len() as u64;
                records.extend(memory.events.iter().map(|event| event.encode()));
                (records, tips)
            };
            log.file.rewrite(&records)?;
            log.tips = tips;
        }
        Ok(cursor)
    }

    /// What a watcher at `cursor` is sent now: one page of at most
    /// [`REPLAY_PAGE`] events.
    #[must_use]
    pub fn replay(&self, cursor: u64, patterns: &[String]) -> Replay {
        self.replay_page(cursor, patterns, REPLAY_PAGE)
    }

    /// [`RefHub::replay`] with the page size stated.
    fn replay_page(&self, cursor: u64, patterns: &[String], page: usize) -> Replay {
        // Under the lock: one pointer for each event of the page. The
        // patterns are the caller's and are matched outside it.
        let (after, head): (Vec<Arc<LoggedEvent>>, u64) = {
            let memory = self.memory.read().unwrap_or_else(PoisonError::into_inner);
            let newest = memory.head;
            let oldest = memory.events.front().map_or(newest + 1, |event| event.cursor);
            if cursor > newest || cursor + 1 < oldest {
                return Replay::Reset { head: newest };
            }
            // Cursors increase by one: the events after `cursor` are a
            // tail of the queue.
            let start = usize::try_from(cursor + 1 - oldest).unwrap_or(usize::MAX);
            let start = start.min(memory.events.len());
            let end = start.saturating_add(page.max(1)).min(memory.events.len());
            let after: Vec<Arc<LoggedEvent>> = memory.events.range(start..end).cloned().collect();
            let head = after.last().map_or(newest, |event| event.cursor);
            (after, head)
        };
        let events = after
            .iter()
            .filter(|event| matches_any(patterns, &event.name))
            .map(|event| LoggedEvent::clone(event))
            .collect();
        Replay::Events { events, head }
    }

    /// The newest cursor.
    #[must_use]
    pub fn head(&self) -> u64 {
        self.memory.read().unwrap_or_else(PoisonError::into_inner).head
    }

    /// The commit each ref was last published at, by ref name.
    #[must_use]
    pub fn tips(&self) -> BTreeMap<String, Oid> {
        self.memory.read().unwrap_or_else(PoisonError::into_inner).tips.clone()
    }

    /// A receiver that changes whenever an event is published, and when
    /// the hub is closed. Its value is the newest cursor.
    #[must_use]
    pub fn subscribe(&self) -> watch::Receiver<u64> {
        self.wake.subscribe()
    }

    /// End every watch: the server is stopping. A watcher's stream ends
    /// without an error, and the node opens it again at its cursor. The
    /// log itself stays usable.
    pub fn close(&self) {
        self.closed.store(true, Ordering::Release);
        self.wake.send_modify(|_| {});
    }

    /// Whether [`RefHub::close`] was called.
    #[must_use]
    pub fn is_closed(&self) -> bool {
        self.closed.load(Ordering::Acquire)
    }
}

#[cfg(test)]
mod tests {
    use hr_common::error::{Classify, ErrorKind};
    use hr_testkit::TempDir;

    use super::*;

    fn oid(byte: u8) -> Oid {
        Oid::from_bytes([byte; 20])
    }

    fn moved(name: &str, old: Option<u8>, new: Option<u8>) -> LoggedEvent {
        LoggedEvent {
            cursor: 0,
            name: name.to_owned(),
            old: old.map(oid),
            new: new.map(oid),
            root_tree: new.map(|byte| oid(byte + 100)),
            ingested_unix_ms: 1_700_000_000_000,
        }
    }

    /// What a watcher at `cursor` is sent, or `None` for a reset.
    fn after(hub: &RefHub, cursor: u64, patterns: &[String]) -> Option<Vec<LoggedEvent>> {
        match hub.replay(cursor, patterns) {
            Replay::Reset { .. } => None,
            Replay::Events { events, .. } => Some(events),
        }
    }

    #[test]
    fn a_pattern_is_a_name_or_has_one_star() {
        assert!(pattern_matches("refs/heads/main", "refs/heads/main"));
        assert!(!pattern_matches("refs/heads/main", "refs/heads/main2"));
        assert!(pattern_matches("refs/heads/*", "refs/heads/feature/clean"));
        assert!(pattern_matches("refs/heads/*", "refs/heads/"));
        assert!(pattern_matches("refs/*/main", "refs/heads/main"));
        assert!(!pattern_matches("refs/*/main", "refs/main"), "the two ends do not overlap");
        assert!(pattern_matches("*", "refs/heads/main"));
        assert!(!pattern_matches("refs/heads/*", "refs/tags/v1"));
        assert!(matches_any(&[], "refs/anything"));
        assert!(!matches_any(&["refs/heads/main".into()], "refs/heads/other"));
        // The grammar is a refspec's. `?` was a wildcard of this
        // matcher once and no caller used it; it is refused, not
        // matched, so that nobody gets a silent watch for it.
        for pattern in ["refs/heads/main", "refs/heads/*", "refs/*/main", "*"] {
            check_pattern("patterns", pattern).unwrap();
        }
        let too_long = "n".repeat(MAX_PATTERN_BYTES + 1);
        for pattern in ["", "refs/tags/v?.1", "refs/*/*", "**", too_long.as_str()] {
            let error = check_pattern("patterns", pattern).unwrap_err();
            assert_eq!(error.kind(), ErrorKind::Invalid, "{pattern:?}");
            assert!(error.to_string().len() < 300, "the error quotes the pattern cut");
        }
        check_patterns("patterns", &vec!["refs/heads/main".to_owned(); MAX_PATTERNS]).unwrap();
        assert!(check_patterns("patterns", &vec!["a".to_owned(); MAX_PATTERNS + 1]).is_err());
        assert!(check_patterns("patterns", &["a".into(), "b?".into()]).is_err());
    }

    /// A matcher that recursed once per pattern byte, or tried every
    /// split at every star, ended the process or never came back on
    /// these. Matching is linear whatever the text is, also for a text
    /// `check_pattern` refuses.
    #[test]
    fn matching_costs_the_length_of_the_pattern_whatever_it_holds() {
        let name = "refs/heads/main";
        let started = std::time::Instant::now();
        assert!(!pattern_matches(&"*".repeat(50_000), name));
        assert!(!pattern_matches(&format!("{}!", "*".repeat(40)), name));
        assert!(!pattern_matches(&format!("{}!", "*".repeat(4000)), &"a".repeat(4000)));
        assert!(!pattern_matches("refs/tags/v?.1", "refs/tags/v0.1"), "`?` is itself");
        assert!(pattern_matches("refs/tags/v?.1", "refs/tags/v?.1"));
        assert!(started.elapsed() < std::time::Duration::from_secs(5));
    }

    #[test]
    fn events_get_cursors_and_replay_by_pattern() {
        let dir = TempDir::new("hr-server-refs").unwrap();
        let hub = RefHub::open(&dir.path().join("refs.log")).unwrap();
        assert_eq!(hub.head(), 0);
        assert_eq!(after(&hub, 0, &[]), Some(Vec::new()));
        assert_eq!(hub.publish(&moved("refs/heads/main", None, Some(1))).unwrap(), 1);
        assert_eq!(hub.publish(&moved("refs/heads/side", None, Some(2))).unwrap(), 2);
        assert_eq!(hub.publish(&moved("refs/heads/main", Some(1), Some(3))).unwrap(), 3);
        assert_eq!(hub.publish(&moved("refs/heads/side", Some(2), None)).unwrap(), 4);
        assert_eq!(hub.head(), 4);
        let main = ["refs/heads/main".to_owned()];
        let cursors = |events: Vec<LoggedEvent>| -> Vec<u64> {
            events.iter().map(|event| event.cursor).collect()
        };
        assert_eq!(cursors(after(&hub, 0, &main).unwrap()), [1, 3]);
        assert_eq!(cursors(after(&hub, 1, &[]).unwrap()), [2, 3, 4]);
        assert_eq!(cursors(after(&hub, 4, &[]).unwrap()), [0u64; 0]);
        // The head travels with a replay, also when nothing matched.
        assert_eq!(hub.replay(3, &main), Replay::Events { events: Vec::new(), head: 4 });
        // A cursor from another log is not a position in this one.
        assert_eq!(after(&hub, 5, &[]), None);
        assert_eq!(hub.tips(), BTreeMap::from([("refs/heads/main".to_owned(), oid(3))]));
        assert!(hub.publish(&moved("", None, Some(1))).is_err());
    }

    #[test]
    fn the_log_survives_a_restart_and_a_torn_tail() {
        let dir = TempDir::new("hr-server-refs").unwrap();
        let path = dir.path().join("refs.log");
        let hub = RefHub::open(&path).unwrap();
        hub.publish(&moved("refs/heads/main", None, Some(1))).unwrap();
        hub.publish(&moved("refs/heads/main", Some(1), Some(2))).unwrap();
        let two = std::fs::metadata(&path).unwrap().len();
        hub.publish(&moved("refs/tags/v1", None, Some(9))).unwrap();
        let before = after(&hub, 0, &[]).unwrap();
        drop(hub);

        let hub = RefHub::open(&path).unwrap();
        assert_eq!(hub.head(), 3);
        assert_eq!(after(&hub, 0, &[]).unwrap(), before);
        assert_eq!(hub.tips().len(), 2);
        drop(hub);

        // A crash in the middle of the third append: the event was never
        // synced, so it was never sent, and its cursor is used again.
        let whole = std::fs::read(&path).unwrap();
        let two = usize::try_from(two).unwrap();
        std::fs::write(&path, &whole[..two + 9]).unwrap();
        let hub = RefHub::open(&path).unwrap();
        assert_eq!(hub.head(), 2);
        assert_eq!(after(&hub, 0, &[]).unwrap(), before[..2]);
        assert_eq!(hub.publish(&moved("refs/heads/main", Some(2), Some(3))).unwrap(), 3);
        drop(hub);
        assert_eq!(RefHub::open(&path).unwrap().head(), 3);

        // Damage before the tail is refused, not skipped.
        let mut damaged = std::fs::read(&path).unwrap();
        damaged[40] ^= 1;
        std::fs::write(&path, &damaged).unwrap();
        let error = RefHub::open(&path).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Corrupt);
    }

    #[test]
    fn an_old_cursor_gets_a_reset_and_the_file_is_trimmed() {
        let dir = TempDir::new("hr-server-refs").unwrap();
        let path = dir.path().join("refs.log");
        let hub = RefHub::open_keeping(&path, 4).unwrap();
        for step in 1..=7u8 {
            hub.publish(&moved("refs/heads/main", Some(step), Some(step + 1))).unwrap();
        }
        // Events 4 to 7 are kept: a watcher at 3 misses nothing, one at 2
        // would miss event 3.
        assert_eq!(after(&hub, 3, &[]).unwrap().len(), 4);
        assert_eq!(after(&hub, 2, &[]), None);
        assert_eq!(hub.replay(0, &[]), Replay::Reset { head: 7 });
        let untrimmed = std::fs::metadata(&path).unwrap().len();
        // The eighth record makes the file twice the window: it is
        // rewritten with the last four.
        hub.publish(&moved("refs/heads/main", Some(8), Some(9))).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() < untrimmed);
        hub.publish(&moved("refs/heads/main", Some(9), Some(10))).unwrap();
        drop(hub);
        let hub = RefHub::open_keeping(&path, 4).unwrap();
        assert_eq!(hub.head(), 9);
        let kept: Vec<u64> =
            after(&hub, 5, &[]).unwrap().iter().map(|event| event.cursor).collect();
        assert_eq!(kept, [6, 7, 8, 9]);
        assert_eq!(after(&hub, 4, &[]), None);
        assert_eq!(hub.tips()["refs/heads/main"], oid(10));
    }

    #[test]
    fn a_rewrite_keeps_the_tip_of_every_ref() {
        let dir = TempDir::new("hr-server-refs").unwrap();
        let path = dir.path().join("refs.log");
        let hub = RefHub::open_keeping(&path, 2).unwrap();
        hub.publish(&moved("refs/heads/quiet", None, Some(1))).unwrap();
        hub.publish(&moved("refs/heads/gone", None, Some(2))).unwrap();
        hub.publish(&moved("refs/heads/gone", Some(2), None)).unwrap();
        // Rewrites at events 4, 6 and 8; `quiet` has no event in any of
        // the rewritten files.
        for step in 3..=7u8 {
            hub.publish(&moved("refs/heads/main", Some(step), Some(step + 1))).unwrap();
        }
        let tips = hub.tips();
        assert_eq!(
            tips,
            BTreeMap::from([
                ("refs/heads/main".to_owned(), oid(8)),
                ("refs/heads/quiet".to_owned(), oid(1)),
            ])
        );
        let last_two = after(&hub, 6, &[]).unwrap();
        drop(hub);
        // The file: two tips, then the two events of the window.
        let (_, bodies) = RecordLog::open(&path, REF_LOG_FILE).unwrap();
        let cursors: Vec<u64> =
            bodies.iter().map(|body| LoggedEvent::decode(body).unwrap().cursor).collect();
        assert_eq!(cursors, [0, 0, 7, 8]);

        let hub = RefHub::open_keeping(&path, 2).unwrap();
        assert_eq!(hub.head(), 8);
        assert_eq!(hub.tips(), tips, "a ref whose events left the file keeps its tip");
        assert_eq!(after(&hub, 6, &[]).unwrap(), last_two, "tips are not events");
        assert_eq!(after(&hub, 5, &[]), None);
        // The window counts events, not records: the next rewrite comes
        // two events later, and a deleted ref's tip goes with it.
        assert_eq!(hub.publish(&moved("refs/heads/quiet", Some(1), None)).unwrap(), 9);
        let size = std::fs::metadata(&path).unwrap().len();
        hub.publish(&moved("refs/heads/main", Some(8), Some(9))).unwrap();
        assert!(std::fs::metadata(&path).unwrap().len() < size, "rewritten at four events");
        drop(hub);
        let hub = RefHub::open_keeping(&path, 2).unwrap();
        assert_eq!(hub.tips(), BTreeMap::from([("refs/heads/main".to_owned(), oid(9))]));
        assert_eq!(hub.head(), 10);
    }

    #[test]
    fn a_tip_after_an_event_or_without_a_commit_is_damage() {
        let dir = TempDir::new("hr-server-refs").unwrap();
        let event = |cursor: u64| LoggedEvent { cursor, ..moved("refs/heads/main", None, Some(1)) };
        let tip = tip_record("refs/heads/quiet", oid(4));
        let no_commit = LoggedEvent { cursor: 0, ..moved("refs/heads/quiet", Some(1), None) };
        let cases: [(&str, Vec<Vec<u8>>, bool); 4] = [
            ("tips-first", vec![tip.clone(), event(5).encode(), event(6).encode()], true),
            ("tips-only", vec![tip.clone()], true),
            ("tip-after-event", vec![event(5).encode(), tip.clone()], false),
            ("tip-without-commit", vec![no_commit.encode(), event(5).encode()], false),
        ];
        for (name, records, whole) in cases {
            let path = dir.path().join(name);
            let (mut log, _) = RecordLog::open(&path, REF_LOG_FILE).unwrap();
            log.rewrite(&records).unwrap();
            drop(log);
            match RefHub::open(&path) {
                Ok(hub) => {
                    assert!(whole, "{name} was read");
                    assert_eq!(hub.tips()["refs/heads/quiet"], oid(4), "{name}");
                }
                Err(error) => {
                    assert!(!whole, "{name}: {error}");
                    assert_eq!(error.kind(), ErrorKind::Corrupt, "{name}");
                }
            }
        }
    }

    /// A replay holds the hub's lock for one pointer per event and
    /// matches after it let go: it gives what a filter over the whole
    /// log gives, from any cursor.
    #[test]
    fn a_replay_is_the_tail_after_the_cursor_filtered() {
        let dir = TempDir::new("hr-server-refs").unwrap();
        let hub = RefHub::open_keeping(&dir.path().join("refs.log"), 6).unwrap();
        let names = ["refs/heads/main", "refs/heads/side", "refs/tags/v1"];
        for step in 0..9u8 {
            hub.publish(&moved(names[usize::from(step % 3)], None, Some(step + 1))).unwrap();
        }
        // Events 4 to 9 are in the window.
        for patterns in [vec![], vec!["refs/heads/*".to_owned()], vec!["refs/tags/v1".to_owned()]] {
            let all = after(&hub, 3, &patterns).unwrap();
            for cursor in 3..=9u64 {
                let tail: Vec<LoggedEvent> =
                    all.iter().filter(|event| event.cursor > cursor).cloned().collect();
                assert_eq!(after(&hub, cursor, &patterns).unwrap(), tail, "from {cursor}");
            }
            assert_eq!(after(&hub, 2, &patterns), None);
            assert_eq!(after(&hub, 10, &patterns), None);
        }
        assert_eq!(after(&hub, 3, &[]).unwrap().len(), 6);
    }

    /// A replay is cut into pages: a watcher never holds more of the
    /// log than one page, and page after page it gets every event.
    #[test]
    fn a_replay_comes_in_pages_and_the_pages_are_the_whole_log() {
        let dir = TempDir::new("hr-server-refs").unwrap();
        let hub = RefHub::open_keeping(&dir.path().join("refs.log"), 100).unwrap();
        let names = ["refs/heads/main", "refs/heads/side", "refs/tags/v1"];
        for step in 0..11u8 {
            hub.publish(&moved(names[usize::from(step % 3)], None, Some(step + 1))).unwrap();
        }
        for patterns in [vec![], vec!["refs/heads/main".to_owned()]] {
            let whole = match hub.replay(0, &patterns) {
                Replay::Events { events, head } => {
                    assert_eq!(head, 11, "eleven events are less than a page");
                    events
                }
                Replay::Reset { .. } => panic!("cursor 0 is a position in this log"),
            };
            let (mut cursor, mut paged, mut pages) = (0u64, Vec::new(), 0);
            while cursor < hub.head() {
                let Replay::Events { events, head } = hub.replay_page(cursor, &patterns, 4) else {
                    panic!("a reset at {cursor}")
                };
                assert!(events.len() <= 4, "a page of {} events", events.len());
                // A page considers four events, matching or not.
                assert_eq!(head, (cursor + 4).min(11), "from {cursor}");
                paged.extend(events);
                cursor = head;
                pages += 1;
            }
            assert_eq!(pages, 3);
            assert_eq!(paged, whole);
        }
        // At the head a page is empty and stays there.
        assert_eq!(hub.replay_page(11, &[], 4), Replay::Events { events: Vec::new(), head: 11 });
        assert_eq!(REPLAY_PAGE, 1024);
    }

    /// An event that reached the file is published also when the trim
    /// of the file fails after it: its cursor is not given out again.
    #[cfg(unix)]
    #[test]
    fn an_event_whose_trim_fails_is_published_all_the_same() {
        use std::os::unix::fs::PermissionsExt;
        let dir = TempDir::new("hr-server-refs").unwrap();
        let state = dir.path().join("state");
        std::fs::create_dir(&state).unwrap();
        let path = state.join("refs.log");
        let hub = RefHub::open_keeping(&path, 2).unwrap();
        for step in 1..=3u8 {
            hub.publish(&moved("refs/heads/main", Some(step), Some(step + 1))).unwrap();
        }
        // The fourth event makes the file twice the window. The trim
        // writes a new file beside the old one, which this directory
        // does not allow now.
        let allow = |mode: u32| {
            std::fs::set_permissions(&state, std::fs::Permissions::from_mode(mode)).unwrap();
        };
        allow(0o555);
        let fourth = hub.publish(&moved("refs/heads/main", Some(4), Some(5)));
        allow(0o755);
        if fourth.is_ok() {
            println!("SKIPPED: this user may write into a directory without write permission");
            return;
        }
        assert_eq!(hub.head(), 4, "the event is in the file and must be in memory");
        assert_eq!(hub.tips()["refs/heads/main"], oid(5));
        assert_eq!(after(&hub, 3, &[]).unwrap().len(), 1);
        // The next publish gets the next cursor and trims.
        assert_eq!(hub.publish(&moved("refs/heads/main", Some(5), Some(6))).unwrap(), 5);
        drop(hub);
        let hub = RefHub::open_keeping(&path, 2).unwrap();
        assert_eq!(hub.head(), 5);
        let kept: Vec<u64> =
            after(&hub, 3, &[]).unwrap().iter().map(|event| event.cursor).collect();
        assert_eq!(kept, [4, 5]);
    }

    #[test]
    fn a_publish_wakes_a_subscriber() {
        let dir = TempDir::new("hr-server-refs").unwrap();
        let hub = RefHub::open(&dir.path().join("refs.log")).unwrap();
        let mut wake = hub.subscribe();
        assert!(!wake.has_changed().unwrap());
        hub.publish(&moved("refs/heads/main", None, Some(1))).unwrap();
        assert!(wake.has_changed().unwrap());
        assert_eq!(*wake.borrow_and_update(), 1);
        // Closing wakes too, and leaves the cursor where it was.
        assert!(!hub.is_closed());
        hub.close();
        assert!(hub.is_closed() && wake.has_changed().unwrap());
        assert_eq!(*wake.borrow_and_update(), 1);
    }
}
