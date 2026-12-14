//! hr-ingest: ingest commits of a git repository into a hyperrepo store.
//!
//! ```text
//! hr-ingest --repo <path> --store <dir> [--rev <commit>] [--range [<from>]..<to>]
//!           [--lfs pointer|resolve:<dir>] [--git <program>] [--threads <n>]
//!           [--json] [--mark-repaired]
//! ```
//!
//! No product code starts this program. It is for a person (a backfill,
//! a measurement, a look at what an ingest does) and for the drills of
//! this crate's tests, which need a process to kill and to limit.
//!
//! `--rev` makes one commit complete in the store. `--range` does the
//! same for every commit from `<to>` back along first parents, down to
//! and not including `<from>`, oldest first; with nothing before the
//! dots it goes back to the root commit. With both, the range is ingested
//! first. A commit is given by its full id (`git rev-parse` prints it).
//! When the commits are in, the stores are compacted
//! (`IngestStore::maintain`).
//!
//! `--lfs pointer` (the default) stores git-lfs pointer files as they
//! are, like a checkout with `GIT_LFS_SKIP_SMUDGE=1`. `--lfs
//! resolve:<dir>` stores the content they name for the files git-lfs
//! filters, read from git-lfs's storage directory `<dir>`
//! (`<git dir>/lfs`), and fails with the list of objects that are not
//! there. Which files those are is asked of stock git: `--git` names the
//! program (the `git` of the search path without it).
//!
//! A store that lost data to damage says so on standard error, and every
//! commit given is then walked in full. `--mark-repaired` declares the
//! store whole again after this run: pass it once every commit the store
//! must serve has been ingested since the damage.
//!
//! Prints what was read and written, one `name value` pair per line, or
//! one JSON object with `--json`. Exits 0 on success and 2 on any error,
//! with the error on standard error.

use std::ffi::OsString;
use std::fmt::Write as _;
use std::io::Write as _;
use std::path::PathBuf;
use std::process::ExitCode;

use hr_core::Oid;
use hr_ingest::{IngestOptions, IngestStats, IngestStore, Ingester, LfsPolicy, SourceRepo};

const USAGE: &str = "usage: hr-ingest --repo <path> --store <dir> [--rev <commit>] \
[--range [<from>]..<to>]\n                 [--lfs pointer|resolve:<dir>] [--git <program>] \
[--threads <n>] [--json] [--mark-repaired]";

/// The command line, parsed.
#[derive(Debug, PartialEq, Eq)]
struct Args {
    repo: PathBuf,
    store: PathBuf,
    rev: Option<Oid>,
    /// The exclusive start, if one was given, and the end.
    range: Option<(Option<Oid>, Oid)>,
    lfs: LfsPolicy,
    /// The git program to ask about attributes.
    git: PathBuf,
    threads: Option<usize>,
    json: bool,
    /// Declare the store whole after this run.
    mark_repaired: bool,
}

fn parse_args(args: impl IntoIterator<Item = OsString>) -> Result<Args, String> {
    let (mut repo, mut store, mut rev, mut range) = (None, None, None, None);
    let (mut lfs, mut threads, mut json) = (LfsPolicy::Pointer, None, false);
    let (mut git, mut mark_repaired) = (PathBuf::from("git"), false);
    let commit = |flag: &str, id: &str| {
        id.parse::<Oid>().map_err(|_| format!("{flag} takes full commit ids, not {id:?}"))
    };
    let mut args = args.into_iter();
    while let Some(flag) = args.next() {
        let flag = flag.to_str().map(str::to_owned).unwrap_or_default();
        let mut value = || args.next().ok_or_else(|| format!("{flag} needs a value"));
        let text = |value: OsString| {
            value.into_string().map_err(|_| format!("the value of {flag} is not valid UTF-8"))
        };
        match flag.as_str() {
            "--repo" => repo = Some(PathBuf::from(value()?)),
            "--store" => store = Some(PathBuf::from(value()?)),
            "--rev" => rev = Some(commit(&flag, &text(value()?)?)?),
            "--git" => git = PathBuf::from(value()?),
            "--range" => {
                let spec = text(value()?)?;
                let (from, to) = spec
                    .split_once("..")
                    .filter(|(_, to)| !to.is_empty())
                    .ok_or_else(|| format!("--range takes [<from>]..<to>, not {spec:?}"))?;
                let from = if from.is_empty() { None } else { Some(commit(&flag, from)?) };
                range = Some((from, commit(&flag, to)?));
            }
            "--lfs" => {
                let policy = value()?;
                let bytes = policy.as_encoded_bytes();
                lfs = if bytes == b"pointer" {
                    LfsPolicy::Pointer
                } else if let Some(dir) = bytes.strip_prefix(b"resolve:").filter(|d| !d.is_empty())
                {
                    // The prefix is ASCII, so what follows it is the rest
                    // of the argument exactly as the system passed it.
                    let dir = dir.to_vec();
                    LfsPolicy::Resolve { lfs_dir: PathBuf::from(os_string(dir)?) }
                } else {
                    return Err(format!(
                        "--lfs takes pointer or resolve:<dir>, not {}",
                        policy.display()
                    ));
                };
            }
            "--threads" => {
                let count = text(value()?)?;
                threads =
                    Some(count.parse::<usize>().ok().filter(|&threads| threads > 0).ok_or_else(
                        || format!("--threads takes a positive number, not {count:?}"),
                    )?);
            }
            "--json" => json = true,
            "--mark-repaired" => mark_repaired = true,
            other => return Err(format!("unknown argument {other:?}")),
        }
    }
    let repo = repo.ok_or("--repo is required")?;
    let store = store.ok_or("--store is required")?;
    if rev.is_none() && range.is_none() {
        return Err("one of --rev and --range is required".to_owned());
    }
    Ok(Args { repo, store, rev, range, lfs, git, threads, json, mark_repaired })
}

/// Bytes cut out of an argument, as an argument again.
fn os_string(bytes: Vec<u8>) -> Result<OsString, String> {
    #[cfg(unix)]
    {
        use std::os::unix::ffi::OsStringExt;
        Ok(OsString::from_vec(bytes))
    }
    #[cfg(not(unix))]
    {
        String::from_utf8(bytes)
            .map(OsString::from)
            .map_err(|_| "the directory of --lfs is not valid UTF-8".to_owned())
    }
}

fn run(args: &Args) -> Result<IngestStats, hr_ingest::IngestError> {
    let repo = SourceRepo::open_with_git(&args.repo, &args.git)?;
    // The commits are read before the store is opened, so that a typing
    // mistake does not create a store directory.
    for commit in args.range.iter().flat_map(|(from, to)| from.iter().chain([to])).chain(&args.rev)
    {
        repo.commit(commit)?;
    }
    let store = IngestStore::open(&args.store, args.lfs.clone())?;
    let mut options = IngestOptions::default();
    if let Some(threads) = args.threads {
        options.threads = threads;
    }
    let mut ingester = Ingester::new(&repo, &store, options);
    let mut stats = IngestStats::default();
    if let Some((from, to)) = &args.range {
        stats.add(&ingester.ingest_range(from.as_ref(), to)?);
    }
    if let Some(rev) = &args.rev {
        stats.add(&ingester.ingest_commit(rev)?);
    }
    // This process is the whole life of the store's writer, so it owns
    // the maintenance too: merge what the batches left as separate runs
    // and segments, so that the next reader searches few tables.
    let maintenance = store.maintain()?;
    for (path, reason) in store.damage().tree_files.iter().chain(&store.damage().blob_files) {
        eprintln!("hr-ingest: damaged file set aside: {} ({reason})", path.display());
    }
    for tree in &store.damage().unreadable_trees {
        eprintln!("hr-ingest: tree {tree} was unreadable in the store");
    }
    if maintenance.lost_data() {
        eprintln!("hr-ingest: a compaction dropped damaged data that had no intact copy");
    }
    if store.needs_repair() {
        if args.mark_repaired && !maintenance.lost_data() {
            store.mark_repaired()?;
        } else {
            eprintln!(
                "hr-ingest: the store lost data to damage. The commits given were walked in \
                 full and are complete. Ingest every other commit the store must serve, and \
                 pass --mark-repaired with the last of them."
            );
        }
    }
    Ok(stats)
}

/// The statistics as `(name, value)` pairs, in the order they are
/// printed. Every value is a number.
fn fields(stats: &IngestStats) -> Vec<(&'static str, String)> {
    let seconds = stats.elapsed.as_secs_f64();
    // Lossy above 2^53 objects, which no repository has.
    #[allow(clippy::cast_precision_loss)]
    let per_second = if seconds > 0.0 { stats.objects_read() as f64 / seconds } else { 0.0 };
    vec![
        ("commits", stats.commits.to_string()),
        ("commits_present", stats.commits_present.to_string()),
        ("trees_read", stats.trees_read.to_string()),
        ("trees_inserted", stats.trees_inserted.to_string()),
        ("tree_record_bytes", stats.tree_record_bytes.to_string()),
        ("blob_headers_read", stats.blob_headers_read.to_string()),
        ("blobs_read", stats.blobs_read.to_string()),
        ("blobs_inserted", stats.blobs_inserted.to_string()),
        ("blob_bytes", stats.blob_bytes.to_string()),
        ("lfs_attribute_queries", stats.lfs_attribute_queries.to_string()),
        ("lfs_probes", stats.lfs_probes.to_string()),
        ("lfs_pointers", stats.lfs_pointers.to_string()),
        ("lfs_objects_read", stats.lfs_objects_read.to_string()),
        ("lfs_objects_inserted", stats.lfs_objects_inserted.to_string()),
        ("lfs_bytes", stats.lfs_bytes.to_string()),
        ("stored_bytes", stats.stored_bytes.to_string()),
        ("wall_seconds", format!("{seconds:.6}")),
        ("objects_per_second", format!("{per_second:.0}")),
    ]
}

fn render(stats: &IngestStats, json: bool) -> String {
    let fields = fields(stats);
    let mut text = String::new();
    if json {
        // Names are fixed identifiers and values are numbers, so nothing
        // needs escaping.
        let pairs: Vec<String> =
            fields.iter().map(|(name, value)| format!("\"{name}\":{value}")).collect();
        let _ = writeln!(text, "{{{}}}", pairs.join(","));
    } else {
        for (name, value) in fields {
            let _ = writeln!(text, "{name} {value}");
        }
    }
    text
}

fn main() -> ExitCode {
    let args = match parse_args(std::env::args_os().skip(1)) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("hr-ingest: {message}\n{USAGE}");
            return ExitCode::from(2);
        }
    };
    match run(&args) {
        Ok(stats) => {
            // A closed pipe is not worth a message.
            if std::io::stdout().lock().write_all(render(&stats, args.json).as_bytes()).is_err() {
                return ExitCode::from(2);
            }
            ExitCode::SUCCESS
        }
        Err(error) => {
            eprintln!("hr-ingest: {error}");
            ExitCode::from(2)
        }
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;

    const A: &str = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    const B: &str = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";

    fn parse(args: &[&str]) -> Result<Args, String> {
        parse_args(args.iter().map(OsString::from))
    }

    fn id(hex: &str) -> Oid {
        hex.parse().unwrap()
    }

    #[test]
    fn parses_every_flag() {
        let args = parse(&[
            "--repo",
            "/r",
            "--store",
            "/s",
            "--rev",
            A,
            "--range",
            &format!("{A}..{B}"),
            "--lfs",
            "resolve:/r/lfs",
            "--git",
            "/opt/git",
            "--threads",
            "3",
            "--json",
        ])
        .unwrap();
        assert_eq!(
            args,
            Args {
                repo: "/r".into(),
                store: "/s".into(),
                rev: Some(id(A)),
                range: Some((Some(id(A)), id(B))),
                lfs: LfsPolicy::Resolve { lfs_dir: "/r/lfs".into() },
                git: "/opt/git".into(),
                threads: Some(3),
                json: true,
                mark_repaired: false,
            }
        );
        let args = parse(&["--store", "s", "--repo", "r", "--range", &format!("..{B}")]).unwrap();
        assert_eq!(args.range, Some((None, id(B))));
        assert_eq!(
            (args.rev, args.lfs, args.threads, args.json, args.git),
            (None, LfsPolicy::Pointer, None, false, PathBuf::from("git"))
        );
        assert_eq!(
            parse(&["--repo", "r", "--store", "s", "--rev", A, "--lfs", "pointer"]).unwrap().lfs,
            LfsPolicy::Pointer
        );
    }

    #[test]
    fn refuses_what_it_cannot_act_on() {
        for (args, message) in [
            (&["--store", "s", "--rev", A][..], "--repo is required"),
            (&["--repo", "r", "--rev", A], "--store is required"),
            (&["--repo", "r", "--store", "s"], "one of --rev and --range is required"),
            (&["--repo", "r", "--store", "s", "--rev"], "--rev needs a value"),
            (&["--repo", "r", "--store", "s", "--rev", "main"], "--rev takes full commit ids"),
            (&["--repo", "r", "--store", "s", "--rev", &A[..12]], "--rev takes full commit ids"),
            (&["--repo", "r", "--store", "s", "--range", A], "--range takes"),
            (&["--repo", "r", "--store", "s", "--range", "a.."], "--range takes"),
            (&["--repo", "r", "--store", "s", "--range", "..main"], "--range takes full commit"),
            (&["--repo", "r", "--store", "s", "--rev", A, "--lfs", "smudge"], "--lfs takes"),
            (&["--repo", "r", "--store", "s", "--rev", A, "--lfs", "resolve:"], "--lfs takes"),
            (&["--repo", "r", "--store", "s", "--rev", A, "--threads", "0"], "--threads takes"),
            (&["--repo", "r", "--store", "s", "--rev", A, "--git"], "--git needs a value"),
            (&["--repo", "r", "--store", "s", "--rev", A, "--fast"], "unknown argument"),
        ] {
            let error = parse(args).unwrap_err();
            assert!(error.contains(message), "{args:?}: {error}");
        }
    }

    #[test]
    fn renders_text_and_json() {
        let stats = IngestStats {
            commits: 2,
            trees_read: 30,
            blobs_read: 50,
            lfs_objects_read: 20,
            elapsed: Duration::from_millis(500),
            ..IngestStats::default()
        };
        let text = render(&stats, false);
        assert!(text.starts_with("commits 2\ncommits_present 0\ntrees_read 30\n"), "{text}");
        assert!(text.ends_with("wall_seconds 0.500000\nobjects_per_second 200\n"), "{text}");
        let json = render(&stats, true);
        assert!(json.starts_with("{\"commits\":2,\"commits_present\":0,"), "{json}");
        assert!(
            json.ends_with("\"wall_seconds\":0.500000,\"objects_per_second\":200}\n"),
            "{json}"
        );
        assert_eq!(json.matches(':').count(), text.lines().count());
        // No time, no rate: not a division by zero.
        assert!(render(&IngestStats::default(), false).ends_with("objects_per_second 0\n"));
    }
}
