//! Counters from git's trace2 event stream.
//!
//! This is the extension point for the invariants that are about cost rather
//! than results (no content reads on a clean tree, metadata-only refresh).
//! The oracle captures the subject's `GIT_TRACE2_EVENT` output per step and
//! reduces it to counts per git command. The budgets that consume the counts
//! come later.
//!
//! The counts are not a function of the operation list. Stock git verifies
//! an index entry by content, and rewrites the index, for as long as the
//! entry's mtime is not older than the index file, so how many content
//! reads and index writes a run makes depends on where second boundaries
//! fall between its commands. Only the number of git processes is the same
//! in every run. A budget on any other counter has to be an upper bound
//! with room for that effect, never an exact value.

use std::collections::BTreeMap;

use serde::Serialize;

/// Integer data events that count something, keyed `category/key`. Git also
/// emits integers that are identifiers (the index version, for one); adding
/// those up would be noise. Everything in the `read_directory` category is a
/// counter as well.
const COUNTERS: &[&str] = &[
    "index/refresh/sum_lstat",
    "index/refresh/sum_scan",
    "index/preload/sum_lstat",
    "index/read/cache_nr",
    "index/write/cache_nr",
    "fsmonitor/apply_count",
    "fsm_hook/query/response-length",
    "fsm_client/query/response-length",
    "status/count/changed",
    "status/count/untracked",
    "status/count/ignored",
];
const COUNTER_CATEGORY: &str = "read_directory";

/// What one git command did, its git child processes included.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct CommandTrace {
    /// The command line, as git saw it. Empty when the capture began after
    /// the command had started.
    pub argv: Vec<String>,
    /// Git processes: the command itself and the git commands it ran.
    pub processes: u64,
    /// Child processes it spawned (`child_start` events): hooks, filters,
    /// external helpers, other git commands.
    pub child_processes: u64,
    /// How often each region was entered, keyed `category/label`.
    pub regions: BTreeMap<String, u64>,
    /// Sum of each counter, keyed `category/key`.
    pub counters: BTreeMap<String, i64>,
}

impl CommandTrace {
    #[must_use]
    pub fn region(&self, key: &str) -> u64 {
        self.regions.get(key).copied().unwrap_or(0)
    }

    #[must_use]
    pub fn counter(&self, key: &str) -> i64 {
        self.counters.get(key).copied().unwrap_or(0)
    }

    /// Whether this is `git <subcommand> ...`, options before the
    /// subcommand skipped.
    #[must_use]
    pub fn is(&self, subcommand: &str) -> bool {
        let mut args = self.argv.iter().skip(1);
        while let Some(arg) = args.next() {
            if arg == "-c" || arg == "-C" {
                args.next();
            } else if !arg.starts_with('-') {
                return arg == subcommand;
            }
        }
        false
    }
}

/// Counts taken from one batch of trace2 events, by command. Times are left
/// out on purpose.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Trace2Summary {
    /// One entry per top-level git command, in the order they started.
    pub commands: Vec<CommandTrace>,
    /// Lines that were not valid trace2 JSON. Non-zero means the capture is
    /// not trustworthy, for example because a process was killed mid-write.
    pub malformed_lines: u64,
}

/// The sums over a batch, for reports.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct Trace2Totals {
    pub processes: u64,
    pub child_processes: u64,
    pub regions: BTreeMap<String, u64>,
    pub counters: BTreeMap<String, i64>,
    pub malformed_lines: u64,
}

impl Trace2Summary {
    /// Reduce a JSON-lines event stream.
    #[must_use]
    pub fn parse(stream: &[u8]) -> Self {
        let mut summary = Self::default();
        // Session id of a top-level command to its place in `commands`. A
        // child git process has the id of its parent as a prefix.
        let mut place: BTreeMap<String, usize> = BTreeMap::new();
        for line in stream.split(|b| *b == b'\n').filter(|l| !l.is_empty()) {
            let Ok(event) = serde_json::from_slice::<serde_json::Value>(line) else {
                summary.malformed_lines += 1;
                continue;
            };
            let field = |name: &str| event.get(name).and_then(serde_json::Value::as_str);
            let sid = field("sid").unwrap_or("");
            let (root, is_child) = match sid.split_once('/') {
                Some((root, _)) => (root, true),
                None => (sid, false),
            };
            let index = *place.entry(root.to_owned()).or_insert_with(|| {
                summary.commands.push(CommandTrace::default());
                summary.commands.len() - 1
            });
            let command = &mut summary.commands[index];
            match field("event") {
                Some("start") => {
                    command.processes += 1;
                    if !is_child {
                        command.argv = event
                            .get("argv")
                            .and_then(serde_json::Value::as_array)
                            .map(|argv| {
                                argv.iter().filter_map(|a| a.as_str().map(str::to_owned)).collect()
                            })
                            .unwrap_or_default();
                    }
                }
                Some("child_start") => command.child_processes += 1,
                Some("region_enter") => {
                    let key = format!(
                        "{}/{}",
                        field("category").unwrap_or("?"),
                        field("label").unwrap_or("?")
                    );
                    *command.regions.entry(key).or_default() += 1;
                }
                Some("data") => {
                    let category = field("category").unwrap_or("?");
                    let key = format!("{category}/{}", field("key").unwrap_or("?"));
                    if category != COUNTER_CATEGORY && !COUNTERS.contains(&key.as_str()) {
                        continue;
                    }
                    // Values arrive as strings.
                    let value = event.get("value").and_then(|v| match v {
                        serde_json::Value::String(s) => s.parse::<i64>().ok(),
                        other => other.as_i64(),
                    });
                    if let Some(value) = value {
                        *command.counters.entry(key).or_default() += value;
                    }
                }
                _ => {}
            }
        }
        summary
    }

    /// Git processes started, children included. The one count that is the
    /// same in every run of the same operations.
    #[must_use]
    pub fn processes(&self) -> u64 {
        self.commands.iter().map(|c| c.processes).sum()
    }

    #[must_use]
    pub fn child_processes(&self) -> u64 {
        self.commands.iter().map(|c| c.child_processes).sum()
    }

    #[must_use]
    pub fn region(&self, key: &str) -> u64 {
        self.commands.iter().map(|c| c.region(key)).sum()
    }

    #[must_use]
    pub fn counter(&self, key: &str) -> i64 {
        self.commands.iter().map(|c| c.counter(key)).sum()
    }

    /// The commands that are `git <subcommand>`.
    pub fn of<'a>(&'a self, subcommand: &'a str) -> impl Iterator<Item = &'a CommandTrace> {
        self.commands.iter().filter(move |c| c.is(subcommand))
    }

    /// Index refresh passes: git comparing index entries with the worktree.
    #[must_use]
    pub fn refresh_passes(&self) -> u64 {
        self.region("index/refresh")
    }

    /// `lstat` calls made by refresh and by the preload threads.
    #[must_use]
    pub fn refresh_lstats(&self) -> i64 {
        self.counter("index/refresh/sum_lstat") + self.counter("index/preload/sum_lstat")
    }

    /// Entries whose content git had to read to decide whether they changed.
    /// This is the counter behind "no content reads on a clean tree".
    #[must_use]
    pub fn refresh_content_scans(&self) -> i64 {
        self.counter("index/refresh/sum_scan")
    }

    /// Queries git sent to an fsmonitor hook (`fsm_hook`) or to the builtin
    /// daemon (`fsm_client`).
    #[must_use]
    pub fn fsmonitor_queries(&self) -> u64 {
        self.region("fsm_hook/query") + self.region("fsm_client/query")
    }

    /// Paths an fsmonitor answer named that git then acted on.
    #[must_use]
    pub fn fsmonitor_applied(&self) -> i64 {
        self.counter("fsmonitor/apply_count")
    }

    /// Untracked-file directory walks.
    #[must_use]
    pub fn directory_walks(&self) -> u64 {
        self.region("dir/read_directory")
    }

    /// Times git wrote the index file.
    #[must_use]
    pub fn index_writes(&self) -> u64 {
        self.region("index/do_write_index")
    }

    /// Add another batch after this one.
    pub fn absorb(&mut self, other: &Self) {
        self.commands.extend(other.commands.iter().cloned());
        self.malformed_lines += other.malformed_lines;
    }

    #[must_use]
    pub fn totals(&self) -> Trace2Totals {
        let mut totals = Trace2Totals {
            processes: self.processes(),
            child_processes: self.child_processes(),
            malformed_lines: self.malformed_lines,
            ..Trace2Totals::default()
        };
        for command in &self.commands {
            for (key, count) in &command.regions {
                *totals.regions.entry(key.clone()).or_default() += count;
            }
            for (key, count) in &command.counters {
                *totals.counters.entry(key.clone()).or_default() += count;
            }
        }
        totals
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// What git 2.53.0 wrote for three commands: a status that asks an
    /// fsmonitor hook, a status that reads two changed files, and a commit
    /// that starts `git maintenance` as a child. Paths were shortened and
    /// times removed; nothing else was edited. Every typed accessor is
    /// checked against it, so that an accessor cannot silently read a name
    /// git does not emit.
    const RECORDED: &str = include_str!("../tests/data/trace2-git-2.53.jsonl");

    #[test]
    fn a_recorded_stream_is_reduced_per_command() {
        let s = Trace2Summary::parse(RECORDED.as_bytes());
        assert_eq!(s.malformed_lines, 0);
        assert_eq!(s.commands.len(), 3);
        let [hooked, scanning, commit] = s.commands.as_slice() else {
            panic!("three commands");
        };

        assert_eq!(hooked.argv, ["git", "status", "--porcelain=v2", "-z"]);
        assert!(hooked.is("status") && !hooked.is("commit"));
        assert_eq!((hooked.processes, hooked.child_processes), (1, 1));
        assert_eq!(hooked.region("fsm_hook/query"), 1);
        assert_eq!(hooked.counter("fsm_hook/query/response-length"), 6);
        assert_eq!(hooked.counter("status/count/untracked"), 2);

        assert_eq!(scanning.argv, ["git", "-c", "core.untrackedCache=true", "status"]);
        assert!(scanning.is("status"));
        assert_eq!(scanning.counter("index/refresh/sum_lstat"), 3);
        assert_eq!(scanning.counter("index/refresh/sum_scan"), 2);
        assert_eq!(scanning.region("fsm_hook/query"), 0);

        // The maintenance child is a git process of the commit.
        assert!(commit.is("commit"));
        assert_eq!((commit.processes, commit.child_processes), (2, 1));
        assert_eq!(commit.region("maintenance/detach"), 1);

        // Identifiers are not counters.
        assert!(s.commands.iter().all(|c| !c.counters.contains_key("index/read/version")));
        assert_eq!(s.counter("index/read/cache_nr"), 9);
    }

    #[test]
    fn typed_accessors_read_what_git_emits() {
        let s = Trace2Summary::parse(RECORDED.as_bytes());
        assert_eq!(s.processes(), 4);
        assert_eq!(s.child_processes(), 2);
        assert_eq!(s.refresh_passes(), 3);
        assert_eq!(s.refresh_lstats(), 3);
        assert_eq!(s.refresh_content_scans(), 2);
        assert_eq!(s.fsmonitor_queries(), 1);
        assert_eq!(s.fsmonitor_applied(), 0);
        assert_eq!(s.directory_walks(), 2);
        assert_eq!(s.index_writes(), 3);
        assert_eq!(s.of("status").count(), 2);
        assert_eq!(s.of("status").map(|c| c.counter("index/refresh/sum_scan")).sum::<i64>(), 2);

        let totals = s.totals();
        assert_eq!(totals.processes, 4);
        assert_eq!(totals.regions["index/refresh"], 3);
        assert_eq!(totals.counters["index/refresh/sum_scan"], 2);
    }

    #[test]
    fn garbage_children_and_other_events() {
        let stream = r#"{"event":"start","sid":"a","argv":["git","-C","x","add","f"]}
{"event":"data","sid":"a","category":"read_directory","key":"opendir","value":"4"}
{"event":"data","sid":"a","category":"x","key":"name","value":"not a number"}
{"event":"data","sid":"a/b","category":"index","key":"preload/sum_lstat","value":7}
{"event":"start","sid":"a/b","argv":["git","hook"]}
{"event":"region_enter","sid":"c","category":"fsm_client","label":"query"}
this line is garbage
{"event":"atexit","sid":"a","code":0}
"#;
        let s = Trace2Summary::parse(stream.as_bytes());
        assert_eq!(s.malformed_lines, 1);
        assert_eq!(s.commands.len(), 2);
        assert!(s.commands[0].is("add"));
        assert_eq!(s.commands[0].processes, 2);
        assert_eq!(s.commands[0].counter("read_directory/opendir"), 4);
        assert_eq!(s.refresh_lstats(), 7);
        // A command whose start was not captured still counts what it did.
        assert!(s.commands[1].argv.is_empty());
        assert_eq!(s.fsmonitor_queries(), 1);
    }

    #[test]
    fn absorb_appends() {
        let mut a = Trace2Summary::parse(RECORDED.as_bytes());
        let b = a.clone();
        a.absorb(&b);
        assert_eq!(a.processes(), 8);
        assert_eq!(a.commands.len(), 6);
        assert_eq!(a.refresh_lstats(), 6);
    }

    #[test]
    fn empty_stream_is_empty_summary() {
        assert_eq!(Trace2Summary::parse(b""), Trace2Summary::default());
    }
}
