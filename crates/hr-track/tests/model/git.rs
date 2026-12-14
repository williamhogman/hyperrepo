//! What stock git does with a hook answer: a model of git 2.53's
//! `fsmonitor.c` and of the untracked cache in `dir.c`, as far as the
//! answer rules depend on them.
//!
//! The model keeps one index "on disk". A command loads it, asks the
//! hook, applies the answer, does its work and writes the index back or
//! not. What it trusts without looking is exactly what git trusts:
//!
//! - a tracked entry whose valid bit is set is taken to be unchanged
//!   (`refresh_cache_ent`, `ie_match_stat`, `check_removed`);
//! - with a non-trivial answer, a valid untracked-cache node is used
//!   without an `lstat` of its directory (`valid_cached_dir`): its
//!   cached list is reported and only its cached subdirectories are
//!   visited (`read_cached_dir`);
//! - a path in an answer clears the valid bit of that entry, or of the
//!   entries below it when no entry has that name, and invalidates the
//!   node of the directory that holds its last component and, in the
//!   default mode, of every ancestor (`fsmonitor_refresh_callback`,
//!   `invalidate_one_component`); a trailing slash clears the entries
//!   below and is otherwise the same;
//! - `/` clears every valid bit, invalidates no node and turns the
//!   monitor's word off for that process: a node is then valid only
//!   while the stat data of its directory is unchanged;
//! - a failed hook call is `/` with an empty token;
//! - a change of the index invalidates the node of the path's directory
//!   (`untracked_cache_add_to_index`, `..._remove_from_index`);
//! - a changed `.gitignore` is found by git itself and invalidates the
//!   nodes below it.
//!
//! The truth beside it is a plain twin: an index without a monitor and
//! without a cache, and a scan of the plain tree.
//!
//! ## A defect of stock git that the model keeps
//!
//! Without the monitor's word (after `/`, after a failed hook call, or
//! with the monitor off) git 2.53 validates a node by the stat data of
//! its directory. In the default mode the node of a directory lists an
//! untracked subdirectory as `sub/`. When the last untracked file below
//! `sub` goes, the stat data of `sub` change and those of its parent do
//! not, so the parent's list is used as it is and status prints `sub/`
//! for a directory that holds nothing [measured: git 2.53.0 on the VM,
//! `tests/vm_git.rs`, `stock_git_lists_an_emptied_directory_after_everything`].
//! The plain twin runs without the cache and does not print it.
//!
//! No hook answer can prevent that: `/` is the answer that turns the
//! monitor's word off. The model therefore tells the two apart. A status
//! that git made without the monitor's word, with the right tracked
//! lines and every untracked line of the twin, and whose extra lines are
//! all directories with nothing untracked below them, is counted in
//! [`Git::stock_phantoms`] and is not a counterexample of the rules.
//! Every other difference is.

use std::collections::BTreeMap;

use super::world::{FsOp, P, World, children, join, name, parent, within};

/// Which untracked files status lists: the configured mode decides the
/// shape of the untracked cache.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Mode {
    /// The default: an untracked directory is one line.
    Normal,
    /// `status.showUntrackedFiles=all`: every file is a line.
    All,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Entry {
    /// The content version in the index.
    pub(crate) staged: u64,
    /// The monitor's valid bit: git does not look at the file.
    pub(crate) valid: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Node {
    valid: bool,
    check_only: bool,
    recurse: bool,
    /// The stat identity of the directory when the node was filled.
    stat: Option<u64>,
    /// Cached untracked names; a directory ends in `/`.
    untracked: Vec<P>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Cache {
    nodes: BTreeMap<P, Node>,
    /// The ignore rules the cache was filled under.
    ignored: Vec<P>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Index {
    pub(crate) entries: BTreeMap<P, Entry>,
    /// The monitor token; `None` without the extension.
    pub(crate) token: Option<Vec<u8>>,
    pub(crate) cache: Option<Cache>,
}

/// How a command meets the hook.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Hook {
    /// The hook is asked.
    Asked,
    /// The hook exits non-zero.
    Fails,
    /// `-c core.fsmonitor=false`.
    Off,
}

/// What a command does.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Cmd {
    /// `git status`; `flag_all` is `--untracked-files=all` on the
    /// command line, which bypasses a cache of the other mode.
    Status { flag_all: bool },
    /// `git status --untracked-files=no`, `git diff --quiet`, `git
    /// commit --allow-empty`: tracked entries are refreshed, untracked
    /// files are not looked at.
    Refresh,
    /// `git add -u`.
    AddUpdate,
    /// `git add -A`.
    AddAll,
    /// `git add <file>`.
    Add(P),
    /// `git rm --cached -f <file>`.
    RmCached(P),
    /// A checkout, reset or stash: git itself writes tracked files with
    /// new content and deletes others, and updates the index to match.
    /// Without `force` it refuses when a file it would touch has local
    /// changes or is untracked; with it (`reset --hard`, `stash -u`,
    /// `clean`) it overwrites and deletes whatever is there.
    Checkout { write: Vec<P>, delete: Vec<P>, force: bool },
}

/// What a status printed.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub(crate) struct Report {
    /// Tracked paths that differ from the index: `M` or `D`.
    pub(crate) tracked: Vec<(P, char)>,
    /// Untracked lines; a directory ends in `/`.
    pub(crate) untracked: Vec<P>,
}

/// A defect the model found.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Violation(pub String);

pub(crate) fn show(path: &[u8]) -> String {
    String::from_utf8_lossy(path).into_owned()
}

pub(crate) struct Git {
    /// The index of the hyperrepo worktree, on disk.
    pub(crate) disk: Index,
    /// The index of the plain twin: staged versions only.
    pub(crate) twin: BTreeMap<P, u64>,
    pub(crate) mode: Mode,
    /// Statuses that printed a directory git's cache kept after it was
    /// emptied, while git was not using the monitor's word: the defect
    /// of stock git described in the module documentation.
    pub(crate) stock_phantoms: u64,
}

/// One running git process.
struct Process<'a> {
    index: Index,
    world: &'a World,
    mode: Mode,
    /// The monitor's word counts for untracked-cache nodes.
    trust_nodes: bool,
    /// Entries found clean are marked valid.
    monitor_on: bool,
}

impl Git {
    /// The index creation delivers: every snapshot file tracked and
    /// valid, a complete untracked cache, the creation token.
    pub(crate) fn new(world: &World, mode: Mode, creation_token: Vec<u8>) -> Git {
        let twin: BTreeMap<P, u64> = world
            .lower
            .iter()
            .filter_map(|(path, node)| match node {
                super::world::Node::File(version) => Some((path.clone(), *version)),
                super::world::Node::Dir(_) => None,
            })
            .collect();
        let entries =
            twin.iter().map(|(p, v)| (p.clone(), Entry { staged: *v, valid: true })).collect();
        let mut process = Process {
            index: Index { entries, token: None, cache: Some(Cache::default()) },
            world,
            mode,
            trust_nodes: false,
            monitor_on: true,
        };
        // The bake: one stock status fills the cache.
        process.untracked(false);
        let mut disk = process.index;
        disk.token = Some(creation_token);
        Git { disk, twin, mode, stock_phantoms: 0 }
    }

    /// Run the first half of a command: load the index, ask the hook,
    /// apply the answer. `ask` is the hook; `Err` from it is a failed
    /// hook.
    pub(crate) fn start(&self, hook: Hook, cache_off: bool, ask: &mut Ask<'_>) -> Started {
        let mut index = self.disk.clone();
        let mut trust_nodes = false;
        let clear = |index: &mut Index| index.entries.values_mut().for_each(|e| e.valid = false);
        if hook == Hook::Off {
            index.token = None;
            clear(&mut index);
        } else {
            let token = match index.token.take() {
                Some(token) => token,
                None => {
                    // `add_fsmonitor`: the extension starts with a token
                    // git makes up and nothing valid.
                    clear(&mut index);
                    b"1700000000000000000".to_vec()
                }
            };
            let answer = if hook == Hook::Fails { Err(()) } else { ask(&token) };
            match answer.ok().and_then(|bytes| split_answer(&bytes)) {
                Some((new_token, paths)) if paths.first().map(Vec::as_slice) != Some(b"/") => {
                    for path in &paths {
                        apply_path(&mut index, path, self.mode);
                    }
                    index.token = Some(new_token);
                    trust_nodes = true;
                }
                Some((new_token, _)) => {
                    clear(&mut index);
                    index.token = Some(new_token);
                }
                None => {
                    clear(&mut index);
                    index.token = Some(Vec::new());
                }
            }
        }
        if cache_off {
            index.cache = None;
        } else if index.cache.is_none() {
            index.cache = Some(Cache::default());
        }
        Started { index, trust_nodes, monitor_on: hook != Hook::Off }
    }

    /// Run the second half of a command against the world as it is now.
    /// Returns what a status printed and whether the index must be
    /// written. The world is changed by `Cmd::Checkout` only.
    pub(crate) fn finish(
        &mut self,
        started: Started,
        cmd: &Cmd,
        world: &mut World,
        persist: bool,
        compare: bool,
    ) -> Result<Option<Report>, Violation> {
        let Started { index, trust_nodes, monitor_on } = started;
        let mut report = None;
        let mut must_write = false;
        let mut index = index;
        match cmd {
            Cmd::Status { flag_all } => {
                let mut process =
                    Process { index, world, mode: self.mode, trust_nodes, monitor_on };
                let tracked = process.refresh();
                let flag_mode = if *flag_all { Mode::All } else { self.mode };
                let cached = flag_mode == self.mode && process.index.cache.is_some();
                let untracked = if cached {
                    process.untracked(false)
                } else {
                    truth_untracked(&process.index_versions(), world, flag_mode)
                };
                index = process.index;
                let printed = Report { tracked, untracked };
                if compare {
                    let truth = Report {
                        tracked: truth_tracked(&self.twin, world),
                        untracked: truth_untracked(&self.twin, world, flag_mode),
                    };
                    if printed != truth {
                        // Stock git's stale list, or the rules?
                        let listed = |path: &P| truth.untracked.contains(path);
                        let emptied = |path: &P| {
                            path.strip_suffix(b"/").is_some_and(|dir| {
                                !truth.untracked.iter().any(|other| within(other, dir))
                            })
                        };
                        let stock = cached
                            && !trust_nodes
                            && printed.tracked == truth.tracked
                            && truth.untracked.iter().all(|path| printed.untracked.contains(path))
                            && printed.untracked.iter().all(|path| listed(path) || emptied(path));
                        if !stock {
                            return Err(Violation(format!(
                                "status differs from the plain twin\n  hyperrepo: {}\n  twin:      {}",
                                show_report(&printed),
                                show_report(&truth)
                            )));
                        }
                        self.stock_phantoms += 1;
                    }
                }
                report = Some(printed);
            }
            Cmd::Refresh => {
                let mut process =
                    Process { index, world, mode: self.mode, trust_nodes, monitor_on };
                let tracked = process.refresh();
                index = process.index;
                if compare && tracked != truth_tracked(&self.twin, world) {
                    return Err(Violation(format!(
                        "tracked changes differ from the plain twin: {:?}",
                        tracked.iter().map(|(p, c)| format!("{c} {}", show(p))).collect::<Vec<_>>()
                    )));
                }
            }
            Cmd::AddUpdate | Cmd::AddAll => {
                must_write = true;
                let paths: Vec<P> = index.entries.keys().cloned().collect();
                for path in paths {
                    stage(&mut index, &path, world, self.mode);
                }
                let tracked: Vec<P> = self.twin.keys().cloned().collect();
                for path in tracked {
                    match world.file_version(&path) {
                        Some(version) => self.twin.insert(path, version),
                        None => self.twin.remove(&path),
                    };
                }
                if *cmd == Cmd::AddAll {
                    // `git add` scans by itself: the cache is for status.
                    for (path, version) in all_files(world) {
                        if !index.entries.contains_key(&path) {
                            index
                                .entries
                                .insert(path.clone(), Entry { staged: version, valid: false });
                            invalidate(&mut index, &path, self.mode);
                        }
                        self.twin.insert(path, version);
                    }
                }
            }
            Cmd::Add(path) => {
                must_write = true;
                if world.ignored_dir(parent(path)) {
                    return Ok(None);
                }
                match world.file_version(path) {
                    Some(version) => {
                        if index.entries.contains_key(path) {
                            stage(&mut index, path, world, self.mode);
                        } else if !world.is_dir(path) {
                            index
                                .entries
                                .insert(path.clone(), Entry { staged: version, valid: false });
                            invalidate(&mut index, path, self.mode);
                        }
                        self.twin.insert(path.clone(), version);
                    }
                    None => {
                        if !world.is_dir(path) {
                            stage(&mut index, path, world, self.mode);
                            self.twin.remove(path);
                        }
                    }
                }
            }
            Cmd::RmCached(path) => {
                must_write = true;
                if index.entries.remove(path).is_some() {
                    invalidate(&mut index, path, self.mode);
                }
                self.twin.remove(path);
            }
            Cmd::Checkout { write, delete, force } => {
                must_write = true;
                let touched = || write.iter().chain(delete);
                let applies =
                    |path: &P| world.is_dir(parent(path)) && !world.is_dir(path) && path != b".git";
                if !touched().all(applies) {
                    return Ok(None);
                }
                // What stock git refuses on the twin: a local change, or
                // an untracked file in the way. A deleted file is not in
                // the way.
                let differs = |path: &P, staged: u64| {
                    world.file_version(path).is_some_and(|version| version != staged)
                };
                let twin_refuses = touched().any(|path| match self.twin.get(path) {
                    Some(staged) => differs(path, *staged),
                    None => world.file_version(path).is_some(),
                });
                // What git sees here: a valid entry is not looked at.
                let sees_change = touched().any(|path| match index.entries.get(path) {
                    Some(entry) => !entry.valid && differs(path, entry.staged),
                    None => world.file_version(path).is_some(),
                });
                if !force && twin_refuses != sees_change {
                    return Err(Violation(format!(
                        "a checkout would overwrite a local change: the twin refuses \
                         ({twin_refuses}), git in the worktree sees a change ({sees_change}) \
                         among {:?}",
                        touched().map(|path| show(path)).collect::<Vec<_>>()
                    )));
                }
                if *force || !twin_refuses {
                    for path in write {
                        world.apply(&FsOp::Replace(path.clone()));
                        let version = world.file_version(path).unwrap_or(0);
                        index.entries.insert(path.clone(), Entry { staged: version, valid: false });
                        invalidate(&mut index, path, self.mode);
                        self.twin.insert(path.clone(), version);
                    }
                    for path in delete {
                        world.apply(&FsOp::Delete(path.clone()));
                        if index.entries.remove(path).is_some() {
                            invalidate(&mut index, path, self.mode);
                        }
                        self.twin.remove(path);
                    }
                }
            }
        }
        if compare {
            let staged: BTreeMap<P, u64> =
                index.entries.iter().map(|(p, e)| (p.clone(), e.staged)).collect();
            if staged != self.twin {
                let differ: Vec<String> = staged
                    .keys()
                    .chain(self.twin.keys())
                    .filter(|path| staged.get(*path) != self.twin.get(*path))
                    .map(|path| show(path))
                    .collect();
                return Err(Violation(format!(
                    "the index differs from the plain twin's after {cmd:?} at {differ:?}"
                )));
            }
        }
        if persist || must_write {
            self.disk = index;
        }
        Ok(report)
    }
}

/// The hook: a token in, the answer's bytes out, or a failure.
pub(crate) type Ask<'a> = dyn FnMut(&[u8]) -> Result<Vec<u8>, ()> + 'a;

/// A command between its hook call and its work.
pub(crate) struct Started {
    index: Index,
    trust_nodes: bool,
    monitor_on: bool,
}

fn show_report(report: &Report) -> String {
    let mut lines: Vec<String> =
        report.tracked.iter().map(|(path, code)| format!("{code} {}", show(path))).collect();
    lines.extend(report.untracked.iter().map(|path| format!("?? {}", show(path))));
    format!("[{}]", lines.join(", "))
}

/// `<token> NUL (<path> NUL)*`.
fn split_answer(bytes: &[u8]) -> Option<(Vec<u8>, Vec<P>)> {
    let mut parts = bytes.split(|byte| *byte == 0);
    let token = parts.next()?.to_vec();
    if token.is_empty() {
        return None;
    }
    Some((token, parts.filter(|path| !path.is_empty()).map(<[u8]>::to_vec).collect()))
}

/// `fsmonitor_refresh_callback`.
fn apply_path(index: &mut Index, path: &[u8], mode: Mode) {
    let (bare, cone_only) = match path.strip_suffix(b"/") {
        Some(bare) => (bare, true),
        None => (path, false),
    };
    invalidate(index, bare, mode);
    if !cone_only && let Some(entry) = index.entries.get_mut(bare) {
        entry.valid = false;
        return;
    }
    for (other, entry) in &mut index.entries {
        if other.len() > bare.len() && within(other, bare) {
            entry.valid = false;
        }
    }
}

/// `untracked_cache_invalidate_path`: the node of the directory that
/// holds the last component, created on the way if absent, and in the
/// default mode every node above it. A path with a `.git` component is
/// not a path to git (`verify_path`).
fn invalidate(index: &mut Index, path: &[u8], mode: Mode) {
    let Some(cache) = &mut index.cache else { return };
    if path.split(|byte| *byte == b'/').any(|part| part == b".git" || part.is_empty()) {
        return;
    }
    let mut dir = parent(path);
    loop {
        let node = cache.nodes.entry(dir.to_vec()).or_default();
        node.valid = false;
        node.untracked.clear();
        if mode == Mode::All || dir.is_empty() {
            break;
        }
        dir = parent(dir);
    }
    // `lookup_untracked` makes the nodes on the way down.
    let mut above = parent(path);
    while !above.is_empty() {
        above = parent(above);
        cache.nodes.entry(above.to_vec()).or_default();
    }
}

/// `git add` of one tracked path: an entry the monitor vouches for is
/// not looked at.
fn stage(index: &mut Index, path: &[u8], world: &World, mode: Mode) {
    let Some(entry) = index.entries.get_mut(path) else { return };
    if entry.valid {
        return;
    }
    match world.file_version(path) {
        Some(version) => entry.staged = version,
        None => {
            index.entries.remove(path);
            invalidate(index, path, mode);
        }
    }
}

/// Every file git would add: not below an ignored directory.
fn all_files(world: &World) -> Vec<(P, u64)> {
    world
        .plain
        .iter()
        .filter_map(|(path, node)| match node {
            super::world::Node::File(version) if !world.ignored_dir(parent(path)) => {
                Some((path.clone(), *version))
            }
            _ => None,
        })
        .collect()
}

impl Process<'_> {
    fn index_versions(&self) -> BTreeMap<P, u64> {
        self.index.entries.iter().map(|(p, e)| (p.clone(), e.staged)).collect()
    }

    /// `refresh_index` and the diff of index and working tree.
    fn refresh(&mut self) -> Vec<(P, char)> {
        let mut changed = Vec::new();
        for (path, entry) in &mut self.index.entries {
            if entry.valid {
                continue;
            }
            match self.world.file_version(path) {
                None => changed.push((path.clone(), 'D')),
                Some(version) if version == entry.staged => entry.valid = self.monitor_on,
                Some(_) => changed.push((path.clone(), 'M')),
            }
        }
        changed
    }

    fn tracked_below(&self, dir: &[u8]) -> bool {
        self.index.entries.keys().any(|path| path.len() > dir.len() && within(path, dir))
    }

    /// `read_directory` with the untracked cache.
    fn untracked(&mut self, check_only: bool) -> Vec<P> {
        let ignored: Vec<P> = self.world.ignored.iter().cloned().collect();
        if let Some(cache) = &mut self.index.cache
            && cache.ignored != ignored
        {
            // `.gitignore` changed: git notices by itself.
            for node in cache.nodes.values_mut() {
                node.valid = false;
                node.untracked.clear();
            }
            cache.ignored = ignored;
        }
        let mut out = Vec::new();
        self.read_dir(b"", check_only, &mut out);
        out.sort();
        out.dedup();
        out
    }

    fn node(&mut self, dir: &[u8]) -> &mut Node {
        // Only called with a cache.
        self.index.cache.get_or_insert_with(Cache::default).nodes.entry(dir.to_vec()).or_default()
    }

    fn child_nodes(&self, dir: &[u8]) -> Vec<(P, bool, bool)> {
        let Some(cache) = &self.index.cache else { return Vec::new() };
        children(&cache.nodes, dir)
            .filter(|(path, _)| !path.is_empty())
            .map(|(path, node)| (path.clone(), node.recurse, node.check_only))
            .collect()
    }

    /// `read_directory_recursive`. Returns whether anything untracked is
    /// in or below `dir`; lists it in `out` unless `check_only`.
    fn read_dir(&mut self, dir: &[u8], check_only: bool, out: &mut Vec<P>) -> bool {
        let stat = self.world.dir_stat(dir);
        let trust_nodes = self.trust_nodes;
        let node = self.node(dir);
        // `valid_cached_dir`.
        let stat_holds = stat.is_some() && node.stat == stat;
        let cached = node.valid && (trust_nodes || stat_holds) && node.check_only == check_only;
        if cached {
            let listed = node.untracked.clone();
            let mut found = false;
            for (child, recurse, child_check_only) in self.child_nodes(dir) {
                if !recurse {
                    continue;
                }
                if child_check_only {
                    if self.read_dir(&child, true, &mut Vec::new()) {
                        found = true;
                        if !check_only {
                            out.push([child.as_slice(), b"/"].concat());
                        }
                    }
                } else {
                    found |= self.read_dir(&child, check_only, out);
                }
            }
            for entry in listed {
                found = true;
                if !check_only {
                    out.push(join(dir, &entry));
                }
            }
            // `close_cached_dir` runs for a cached directory too.
            self.node(dir).recurse = true;
            return found;
        }

        // `open_cached_dir`: the node is emptied, the directory read.
        let node = self.node(dir);
        node.valid = false;
        node.untracked.clear();
        if let Some(cache) = &mut self.index.cache {
            for (path, child) in &mut cache.nodes {
                if !path.is_empty() && parent(path) == dir {
                    child.recurse = false;
                }
            }
        }
        if stat.is_none() {
            return false;
        }
        let node = self.node(dir);
        node.check_only = check_only;
        node.stat = stat;

        let entries: Vec<(P, bool)> = children(&self.world.plain, dir)
            .map(|(path, node)| (path.clone(), matches!(node, super::world::Node::Dir(_))))
            .collect();
        let mut found = false;
        let mut listed = Vec::new();
        for (path, is_dir) in entries {
            let entry = name(&path).to_vec();
            if !is_dir {
                if self.index.entries.contains_key(&path) {
                    continue;
                }
                found = true;
                listed.push(entry);
                if check_only {
                    break;
                }
                out.push(path);
                continue;
            }
            if self.world.ignored.contains(&entry) {
                continue;
            }
            let slashed = [entry.as_slice(), b"/"].concat();
            if self.tracked_below(&path) || self.mode == Mode::All {
                if self.read_dir(&path, check_only, out) {
                    found = true;
                    if check_only {
                        listed.push(slashed);
                        break;
                    }
                }
            } else if self.read_dir(&path, true, &mut Vec::new()) {
                found = true;
                listed.push(slashed.clone());
                if check_only {
                    break;
                }
                out.push(join(dir, &slashed));
            }
        }
        // `close_cached_dir`.
        let node = self.node(dir);
        node.untracked = listed;
        node.valid = true;
        node.recurse = true;
        found
    }
}

// ----- the plain twin ------------------------------------------------

/// What stock git prints for tracked files on the twin.
pub(crate) fn truth_tracked(twin: &BTreeMap<P, u64>, world: &World) -> Vec<(P, char)> {
    twin.iter()
        .filter_map(|(path, staged)| match world.file_version(path) {
            None => Some((path.clone(), 'D')),
            Some(version) if version == *staged => None,
            Some(_) => Some((path.clone(), 'M')),
        })
        .collect()
}

/// What stock git prints for untracked files on the twin, with no cache.
pub(crate) fn truth_untracked(twin: &BTreeMap<P, u64>, world: &World, mode: Mode) -> Vec<P> {
    let mut out = Vec::new();
    truth_dir(twin, world, mode, b"", &mut out);
    out.sort();
    out
}

fn truth_dir(
    twin: &BTreeMap<P, u64>,
    world: &World,
    mode: Mode,
    dir: &[u8],
    out: &mut Vec<P>,
) -> bool {
    let mut found = false;
    for (path, node) in children(&world.plain, dir) {
        match node {
            super::world::Node::File(_) => {
                if !twin.contains_key(path) {
                    out.push(path.clone());
                    found = true;
                }
            }
            super::world::Node::Dir(_) => {
                if world.ignored.contains(name(path)) {
                    continue;
                }
                let tracked =
                    twin.keys().any(|other| other.len() > path.len() && within(other, path));
                if tracked || mode == Mode::All {
                    found |= truth_dir(twin, world, mode, path, out);
                } else if truth_dir(twin, world, mode, path, &mut Vec::new()) {
                    out.push([path.as_slice(), b"/"].concat());
                    found = true;
                }
            }
        }
    }
    found
}
