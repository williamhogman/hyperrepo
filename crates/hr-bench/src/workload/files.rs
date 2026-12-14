//! Workloads that write: the write-side requests of an overlay, a
//! scripted agent session, forced removal of a dirty worktree, and the
//! page cache a second worktree costs.

use std::io::{Read, Write};
use std::path::{Path, PathBuf};

use super::{ROUNDTRIPS, Recorder, Rig, Scope, io, kv};
use crate::BenchError;
use crate::measure::millis;

/// File name endings of text sources: the files an agent edits.
const SOURCE_ENDINGS: [&str; 9] =
    [".ts", ".tsx", ".rs", ".go", ".py", ".md", ".txt", ".json", ".sh"];

impl Rig {
    /// Up to `count` tracked source files of a worktree, relative to its
    /// root, below the top level and spread over the tree.
    pub(crate) fn tracked_files(
        &self,
        worktree: &Path,
        count: u32,
    ) -> Result<Vec<PathBuf>, BenchError> {
        let listed = self.git_ok(worktree, &["ls-files"])?.stdout();
        let candidates: Vec<&str> = listed
            .lines()
            .filter(|path| path.contains('/') && !path.starts_with('"'))
            .filter(|path| SOURCE_ENDINGS.iter().any(|ending| path.ends_with(ending)))
            .collect();
        let wanted = count.max(1) as usize;
        let step = (candidates.len() / wanted).max(1);
        let mut files = Vec::new();
        for path in candidates.iter().step_by(step) {
            let regular = std::fs::symlink_metadata(worktree.join(path))
                .is_ok_and(|metadata| metadata.is_file() && metadata.len() > 0);
            if regular {
                files.push(PathBuf::from(path));
            }
            if files.len() == wanted {
                break;
            }
        }
        if files.is_empty() {
            return Err(BenchError::Invalid(format!(
                "no tracked source file below the top level of {}",
                worktree.display()
            )));
        }
        Ok(files)
    }
}

/// Append a line to a file in place: on an overlay, a copy-up.
pub(super) fn append(path: &Path) -> Result<(), BenchError> {
    let mut file = std::fs::OpenOptions::new().append(true).open(path).map_err(io("open", path))?;
    file.write_all(b"\n// hr-bench\n").map_err(io("append to", path))
}

/// Save a file as editors do: write a temporary file beside it and
/// rename that over it.
fn atomic_save(path: &Path) -> Result<(), BenchError> {
    let mut name = path.file_name().unwrap_or_default().to_os_string();
    name.push(".hr-bench-tmp");
    let temporary = path.with_file_name(name);
    let mut content = std::fs::read(path).map_err(io("read", path))?;
    content.extend_from_slice(b"\n// hr-bench save\n");
    std::fs::write(&temporary, content).map_err(io("write", &temporary))?;
    std::fs::rename(&temporary, path).map_err(io("rename over", path))
}

fn parent(path: &Path) -> &Path {
    path.parent().unwrap_or(path)
}

/// One class of write-side operations, applied to every file. Returns
/// how many daemon requests the class may send.
type WriteClass = fn(&Path, &[PathBuf]) -> Result<u64, BenchError>;

fn copy_up(root: &Path, files: &[PathBuf]) -> Result<u64, BenchError> {
    for file in files {
        append(&root.join(file))?;
    }
    Ok(files.len() as u64)
}

fn read_back(root: &Path, files: &[PathBuf]) -> Result<u64, BenchError> {
    for file in files {
        let path = root.join(file);
        std::fs::read(&path).map_err(io("read", &path))?;
        std::fs::symlink_metadata(&path).map_err(io("stat", &path))?;
    }
    Ok(0)
}

fn exclusive(root: &Path, files: &[PathBuf]) -> Result<u64, BenchError> {
    for file in files {
        let path = root.join(file);
        match std::fs::OpenOptions::new().write(true).create_new(true).open(&path) {
            Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
            Err(error) => return Err(io("exclusive create of", &path)(error)),
            Ok(_) => {
                return Err(BenchError::Invalid(format!(
                    "an exclusive create of the existing file {} succeeded",
                    path.display()
                )));
            }
        }
    }
    Ok(files.len() as u64)
}

fn new_name(root: &Path, files: &[PathBuf]) -> Result<u64, BenchError> {
    for (index, file) in files.iter().enumerate() {
        let path = parent(&root.join(file)).join(format!("hr-bench-new-{index}.txt"));
        std::fs::write(&path, b"new\n").map_err(io("write", &path))?;
    }
    Ok(files.len() as u64)
}

fn save(root: &Path, files: &[PathBuf]) -> Result<u64, BenchError> {
    for file in files {
        atomic_save(&root.join(file))?;
    }
    // The temporary file is a new name; the rename is not.
    Ok(files.len() as u64)
}

fn mkdir_p(root: &Path, files: &[PathBuf]) -> Result<u64, BenchError> {
    for (index, file) in files.iter().enumerate() {
        let name = format!("hr-bench-dir-{index}");
        let path = parent(&root.join(file)).join(name).join("a").join("b");
        std::fs::create_dir_all(&path).map_err(io("create directory", &path))?;
    }
    // One new name in a base directory; the two below it are in a
    // directory the base does not have.
    Ok(files.len() as u64)
}

const WRITE_CLASSES: [(&str, WriteClass); 6] = [
    ("copy_up", copy_up),
    ("read_back", read_back),
    ("exclusive", exclusive),
    ("new_name", new_name),
    ("save", save),
    ("mkdir_p", mkdir_p),
];

/// Daemon requests per write-side operation on cached paths
/// (B-WRITE-PATH-ROUNDTRIPS): one per copy-up, one per exclusive call on
/// a base name, one per new name in a base directory, and none
/// otherwise. `write.excess_roundtrips` is what was sent beyond that.
/// A subject without a daemon sends nothing and is skipped.
pub(super) fn write_path(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        if subject.counters()?.is_none() {
            rec.skip(subject, "it has no daemon whose requests could be counted");
            continue;
        }
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&rig.commit)?.worktree;
        // Cached paths: the whole tree is crawled first.
        super::crawl::warm_tree(rig, subject, &worktree.path)?;
        let files = rig.tracked_files(&worktree.path, rig.params.edits)?;
        let mut excess = None;
        for (class, apply) in WRITE_CLASSES {
            let before = subject.counters()?;
            let allowed = apply(&worktree.path, &files)?;
            let after = subject.counters()?;
            let sent = match (&before, &after) {
                (Some(before), Some(after)) => after.since(before, ROUNDTRIPS),
                _ => None,
            };
            let Some(sent) = sent else { continue };
            let conditions = [kv("operations", files.len()), kv("allowed", allowed)];
            rec.counter(
                subject,
                &format!("write.{class}.roundtrips"),
                sent,
                "requests",
                &conditions,
            );
            excess = Some(excess.unwrap_or(0) + sent.saturating_sub(allowed));
        }
        if let Some(excess) = excess {
            let conditions = [kv("operations", files.len())];
            rec.counter(subject, "write.excess_roundtrips", excess, "requests", &conditions);
        }
        scope.clear()?;
    }
    Ok(())
}

/// One round of the scripted session. Returns how many times it ran
/// status.
fn session_round(rig: &Rig, root: &Path, round: u32, files: &[PathBuf]) -> Result<u64, BenchError> {
    let pick = |offset: usize| &files[(round as usize * 3 + offset) % files.len()];
    let (edited, saved, deleted) = (pick(0), pick(1), pick(2));
    let mut statuses = 0;
    let mut status = || {
        statuses += 1;
        rig.status(root).map(|_| ())
    };
    status()?;
    // An edit in place, then a new file beside it.
    append(&root.join(edited))?;
    status()?;
    let added = parent(edited).join(format!("hr-bench-{round}.txt"));
    std::fs::write(root.join(&added), b"new\n").map_err(io("write", &root.join(&added)))?;
    status()?;
    let mut add = rig.git(root);
    add.args(["add", "--"]).arg(edited).arg(&added);
    crate::measure::run_ok(&mut add)?;
    status()?;
    rig.git_ok(root, &["commit", "-q", "--no-verify", "-m", "hr-bench session"])?;
    status()?;
    // An editor's save, and a new directory below an existing one.
    atomic_save(&root.join(saved))?;
    status()?;
    let nested = root.join(parent(saved)).join(format!("hr-bench-dir-{round}")).join("deep");
    std::fs::create_dir_all(&nested).map_err(io("create directory", &nested))?;
    std::fs::write(nested.join("file.txt"), b"new\n").map_err(io("write", &nested))?;
    status()?;
    // A deletion, and its undo by stock git.
    if deleted != edited && deleted != saved {
        std::fs::remove_file(root.join(deleted)).map_err(io("remove", &root.join(deleted)))?;
        status()?;
        let mut restore = rig.git(root);
        restore.args(["restore", "--"]).arg(deleted);
        crate::measure::run_ok(&mut restore)?;
        status()?;
    }
    // Churn at the root every fifth round: the case the answer rules
    // cannot narrow.
    if round % 5 == 4 {
        let at_root = root.join(format!("hr-bench-root-{round}.txt"));
        std::fs::write(&at_root, b"new\n").map_err(io("write", &at_root))?;
        status()?;
        std::fs::remove_file(&at_root).map_err(io("remove", &at_root))?;
        status()?;
    }
    Ok(statuses)
}

/// A scripted agent session of edits, saves, new files and directories,
/// commits, deletions and some root-level churn, with a status after
/// every step; the share of hook answers that are `/` (B-SLASH-SHARE).
/// A subject without a hook is skipped.
pub(super) fn slash_share(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        let Some(before) = subject.counters()? else {
            rec.skip(subject, "it has no hook whose answers could be counted");
            continue;
        };
        let mut scope = Scope::new(rig, subject);
        let worktree = scope.create(&rig.commit)?.worktree;
        let rounds = rig.params.session_rounds.max(1);
        let files = rig.tracked_files(&worktree.path, rounds.saturating_mul(3))?;
        let mut statuses = 0;
        for round in 0..rounds {
            statuses += session_round(rig, &worktree.path, round, &files)?;
        }
        let after = subject.counters()?;
        let conditions = [kv("rounds", rounds), kv("statuses", statuses)];
        let grown = |name: &str| after.as_ref().and_then(|after| after.since(&before, name));
        rec.growth(
            subject,
            Some(&before),
            after.as_ref(),
            &[
                "hook.queries",
                "hook.answers.slash",
                "hook.answers.empty",
                "hook.answers.paths",
                "hook.errors",
            ],
            &conditions,
        );
        let answers = (grown("hook.queries"), grown("hook.answers.slash"));
        if let (Some(queries), Some(slash)) = answers
            && queries > 0
        {
            // Both counts are far below 2^53.
            #[allow(clippy::cast_precision_loss)]
            let share = 100.0 * slash as f64 / queries as f64;
            rec.gauge(subject, "hook.slash_share_pct", share, "percent", &conditions);
        }
        scope.clear()?;
    }
    Ok(())
}

const MIB: usize = 1 << 20;

/// Write `mib` files of 1 MiB each below `dir`, with content that
/// neither compresses nor deduplicates, and do not sync: the data is
/// dirty when the removal starts.
fn write_dirty(dir: &Path, mib: u32) -> Result<(), BenchError> {
    std::fs::create_dir_all(dir).map_err(io("create directory", dir))?;
    let mut block = vec![0_u8; MIB];
    let mut state = 0x9E37_79B9_7F4A_7C15_u64;
    for chunk in block.as_chunks_mut::<8>().0 {
        // xorshift64: fixed seed, so the data is the same in every run.
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        *chunk = state.to_le_bytes();
    }
    for index in 0..mib {
        block[..4].copy_from_slice(&index.to_le_bytes());
        let path = dir.join(format!("dirty-{index:04}.bin"));
        std::fs::write(&path, &block).map_err(io("write", &path))?;
    }
    Ok(())
}

/// Forced removal of a worktree that holds dirty data: request until
/// the caller is answered (B-REMOVE).
pub(super) fn remove_forced(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    let dirty = rig.params.dirty_mib;
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let wanted = if subject.per_file_create() {
            rig.params.costly_samples
        } else {
            rig.params.samples.min(5)
        };
        let before = subject.counters()?;
        let mut walls = Vec::new();
        for _ in 0..wanted.max(1) {
            let worktree = scope.create(&rig.commit)?.worktree;
            write_dirty(&worktree.path.join("hr-bench-dirty"), dirty)?;
            walls.push(millis(scope.remove(&worktree.name)?));
        }
        let after = subject.counters()?;
        let conditions = [kv("dirty_mib", dirty)];
        rec.latency(subject, "remove.wall_ms", &walls, "remove", &[], &conditions);
        rec.growth(
            subject,
            before.as_ref(),
            after.as_ref(),
            &["remove.count", "remove.condemned", "remove.parked", "remove.refused"],
            &conditions,
        );
    }
    Ok(())
}

/// Read every regular file below `dir` except the gitdir. Returns the
/// bytes read.
fn read_tree(dir: &Path) -> Result<u64, BenchError> {
    let mut bytes = 0;
    let mut buffer = vec![0_u8; MIB];
    let mut pending = vec![dir.to_path_buf()];
    while let Some(next) = pending.pop() {
        for entry in std::fs::read_dir(&next).map_err(io("list", &next))? {
            let entry = entry.map_err(io("list", &next))?;
            let path = entry.path();
            let kind = entry.file_type().map_err(io("stat", &path))?;
            if kind.is_dir() {
                if entry.file_name() != ".git" {
                    pending.push(path);
                }
            } else if kind.is_file() {
                let mut file = std::fs::File::open(&path).map_err(io("open", &path))?;
                loop {
                    let read = file.read(&mut buffer).map_err(io("read", &path))?;
                    if read == 0 {
                        break;
                    }
                    bytes += read as u64;
                }
            }
        }
    }
    Ok(bytes)
}

/// The page cache of the machine, in bytes: `Cached` of the kernel's
/// memory accounting.
fn page_cache(rig: &Rig) -> Result<u64, BenchError> {
    let path = &rig.tools.meminfo;
    let text = std::fs::read_to_string(path).map_err(|error| {
        BenchError::Unsupported(format!("page-cache growth needs {}: {error}", path.display()))
    })?;
    text.lines()
        .find_map(|line| line.strip_prefix("Cached:"))
        .and_then(|rest| rest.split_whitespace().next())
        .and_then(|kib| kib.parse::<u64>().ok())
        .map(|kib| kib * 1024)
        .ok_or_else(|| BenchError::Unsupported(format!("{} has no Cached line", path.display())))
}

/// How much the page cache grows when a second worktree at the same
/// commit is made and read in full, as a share of the bytes read
/// (B-PAGECACHE-SHARE). The number is the machine's whole page cache:
/// on a machine that others use it is an indication only.
pub(super) fn pagecache_share(rig: &Rig, rec: &mut Recorder<'_>) -> Result<(), BenchError> {
    for subject in rig.subjects() {
        let mut scope = Scope::new(rig, subject);
        let first = scope.create(&rig.commit)?.worktree;
        read_tree(&first.path)?;
        let before = page_cache(rig)?;
        let second = scope.create(&rig.commit)?.worktree;
        let tree_bytes = read_tree(&second.path)?;
        let growth = page_cache(rig)?.saturating_sub(before);
        let conditions = [
            kv("tree_bytes", tree_bytes),
            kv("growth_bytes", growth),
            kv("source", "meminfo-cached"),
        ];
        if tree_bytes > 0 {
            // Byte counts of a tree are far below 2^53.
            #[allow(clippy::cast_precision_loss)]
            let share = 100.0 * growth as f64 / tree_bytes as f64;
            rec.gauge(subject, "pagecache.growth_pct", share, "percent", &conditions);
        }
        scope.clear()?;
    }
    Ok(())
}
