//! Measuring: percentiles, machine facts, the date, the tools and the
//! hermetic environment commands run in.
//!
//! Nothing here knows a workload. A timed command is timed from before
//! the process is spawned until it has been reaped, so a control arm that
//! is a shell snippet pays for its processes: that is what a caller of
//! stock git pays too.

use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::BenchError;
use crate::result::{LOAD_CEILING, Machine, Percentiles};

/// The distribution of a set of samples, by the nearest-rank method:
/// the p-th percentile is the smallest sample with at least p percent of
/// the samples at or below it. `None` for no samples.
#[must_use]
pub fn percentiles(samples: &[f64]) -> Option<Percentiles> {
    let mut sorted: Vec<f64> = samples.iter().copied().filter(|value| value.is_finite()).collect();
    if sorted.is_empty() {
        return None;
    }
    sorted.sort_by(f64::total_cmp);
    let rank = |percent: usize| {
        // ceil(percent * n / 100), at least 1, as an index.
        let rank = (percent * sorted.len()).div_ceil(100).max(1);
        sorted[rank - 1]
    };
    Some(Percentiles {
        samples: sorted.len() as u64,
        p50: rank(50),
        p99: rank(99),
        min: sorted[0],
        max: sorted[sorted.len() - 1],
    })
}

/// A duration in milliseconds, for results.
#[must_use]
pub fn millis(duration: Duration) -> f64 {
    duration.as_secs_f64() * 1000.0
}

/// The one-minute load average: `/proc/loadavg` on Linux, `sysctl -n
/// vm.loadavg` elsewhere. `None` when neither answers.
#[must_use]
pub fn load1() -> Option<f64> {
    if let Ok(text) = std::fs::read_to_string("/proc/loadavg") {
        return text.split_whitespace().next()?.parse().ok();
    }
    let output = Command::new("sysctl").args(["-n", "vm.loadavg"]).output().ok()?;
    // "{ 1.23 1.45 1.50 }"
    String::from_utf8_lossy(&output.stdout)
        .split_whitespace()
        .find_map(|word| word.parse::<f64>().ok())
}

/// The machine, read now. A load that cannot be read is recorded as not
/// a number, which no wall-clock result survives.
#[must_use]
pub fn machine() -> Machine {
    let uname = |flag: &str| {
        Command::new("uname")
            .arg(flag)
            .output()
            .ok()
            .map(|output| String::from_utf8_lossy(&output.stdout).trim().to_owned())
            .filter(|text| !text.is_empty())
            .unwrap_or_else(|| "unknown".to_owned())
    };
    let cpus = std::thread::available_parallelism().map_or(1, std::num::NonZero::get);
    Machine {
        host: uname("-n"),
        kernel: uname("-r"),
        cpus: u32::try_from(cpus).unwrap_or(u32::MAX),
        load1: load1().unwrap_or(f64::NAN),
    }
}

/// Wait until the one-minute load average is at or below the ceiling,
/// for at most `patience`. Returns whether the machine got quiet.
#[must_use]
pub fn wait_for_quiet(patience: Duration) -> bool {
    let deadline = Instant::now() + patience;
    loop {
        if load1().is_some_and(|load| load <= LOAD_CEILING) {
            return true;
        }
        if Instant::now() >= deadline {
            return false;
        }
        std::thread::sleep(Duration::from_secs(5).min(patience));
    }
}

/// Now, as an RFC 3339 date and time in UTC, to the second.
#[must_use]
pub fn rfc3339_now() -> String {
    let seconds = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |since| since.as_secs());
    rfc3339(seconds)
}

/// Seconds since the Unix epoch as an RFC 3339 date and time in UTC.
#[must_use]
pub fn rfc3339(unix_seconds: u64) -> String {
    let days = unix_seconds / 86_400;
    let rest = unix_seconds % 86_400;
    // Civil date from a day count (Howard Hinnant's algorithm), for
    // dates from 1970 on.
    let shifted = days + 719_468;
    let era = shifted / 146_097;
    let day_of_era = shifted % 146_097;
    let year_of_era =
        (day_of_era - day_of_era / 1_460 + day_of_era / 36_524 - day_of_era / 146_096) / 365;
    let day_of_year = day_of_era - (365 * year_of_era + year_of_era / 4 - year_of_era / 100);
    let month_index = (5 * day_of_year + 2) / 153;
    let day = day_of_year - (153 * month_index + 2) / 5 + 1;
    let month = if month_index < 10 { month_index + 3 } else { month_index - 9 };
    let year = year_of_era + era * 400 + u64::from(month <= 2);
    format!(
        "{year:04}-{month:02}-{day:02}T{:02}:{:02}:{:02}Z",
        rest / 3_600,
        rest % 3_600 / 60,
        rest % 60
    )
}

/// The programs the harness runs. Each is a name looked up in `PATH` or
/// a path; tests point them at stand-ins.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Tools {
    /// Stock git.
    pub git: PathBuf,
    /// ripgrep.
    pub rg: PathBuf,
    /// find.
    pub find: PathBuf,
    /// strace, for system call counts. Linux only.
    pub strace: PathBuf,
    /// The kernel's memory accounting, for page-cache growth.
    pub meminfo: PathBuf,
}

impl Default for Tools {
    fn default() -> Tools {
        Tools {
            git: "git".into(),
            rg: "rg".into(),
            find: "find".into(),
            strace: "strace".into(),
            meminfo: "/proc/meminfo".into(),
        }
    }
}

/// The environment of every git command the harness or a subject's
/// snippet runs: no system or user configuration, a fixed identity, no
/// prompt, LFS content left as pointers, and every repository trusted
/// (the rig runs as root on repositories another user owns). A
/// repository's own configuration still applies: a hyperrepo worktree
/// keeps its hook.
#[must_use]
pub fn git_env() -> Vec<(&'static str, &'static str)> {
    vec![
        ("GIT_CONFIG_NOSYSTEM", "1"),
        ("GIT_CONFIG_GLOBAL", "/dev/null"),
        ("GIT_CONFIG_COUNT", "3"),
        ("GIT_CONFIG_KEY_0", "safe.directory"),
        ("GIT_CONFIG_VALUE_0", "*"),
        ("GIT_CONFIG_KEY_1", "user.name"),
        ("GIT_CONFIG_VALUE_1", "hr-bench"),
        ("GIT_CONFIG_KEY_2", "user.email"),
        ("GIT_CONFIG_VALUE_2", "hr-bench@hyperrepo.invalid"),
        ("GIT_TERMINAL_PROMPT", "0"),
        ("GIT_LFS_SKIP_SMUDGE", "1"),
        ("LC_ALL", "C"),
    ]
}

/// Variables of the caller that must not leak into a git command.
const GIT_LEAKS: [&str; 7] = [
    "GIT_DIR",
    "GIT_WORK_TREE",
    "GIT_INDEX_FILE",
    "GIT_COMMON_DIR",
    "GIT_TRACE2_EVENT",
    "GIT_TRACE2_PERF",
    "GIT_OPTIONAL_LOCKS",
];

/// Put a command in the hermetic git environment.
pub fn hermetic(command: &mut Command) -> &mut Command {
    for name in GIT_LEAKS {
        command.env_remove(name);
    }
    command.envs(git_env())
}

/// What a finished command left.
#[derive(Debug)]
pub struct Ran {
    /// Its exit status, stdout and stderr.
    pub output: Output,
    /// Spawn until reaped.
    pub wall: Duration,
}

impl Ran {
    /// Stdout as text, trimmed.
    #[must_use]
    pub fn stdout(&self) -> String {
        String::from_utf8_lossy(&self.output.stdout).trim().to_owned()
    }

    /// The exit status and the last lines of stderr, for an error.
    #[must_use]
    pub fn failure(&self) -> String {
        let stderr = String::from_utf8_lossy(&self.output.stderr);
        let tail: Vec<&str> = stderr.lines().rev().take(6).collect();
        let tail: Vec<&str> = tail.into_iter().rev().collect();
        format!("{}: {}", self.output.status, tail.join(" | "))
    }
}

/// Run a command to its end and time it. Stdin is closed. Failing to
/// start it is an error; its exit status is the caller's to judge.
pub fn run(command: &mut Command) -> Result<Ran, BenchError> {
    command.stdin(Stdio::null());
    let started = Instant::now();
    let output = command.output().map_err(|source| BenchError::Io {
        op: "run",
        path: command.get_program().to_string_lossy().into_owned(),
        source,
    })?;
    Ok(Ran { output, wall: started.elapsed() })
}

/// Run a command and require exit status 0.
pub fn run_ok(command: &mut Command) -> Result<Ran, BenchError> {
    let ran = run(command)?;
    if ran.output.status.success() {
        Ok(ran)
    } else {
        Err(BenchError::Tool { tool: display(command), detail: ran.failure() })
    }
}

/// A command as text, for errors.
#[must_use]
pub fn display(command: &Command) -> String {
    let mut text = command.get_program().to_string_lossy().into_owned();
    for arg in command.get_args().take(8) {
        text.push(' ');
        text.push_str(&arg.to_string_lossy());
    }
    text
}

/// Create a directory and its parents.
pub fn make_dir(path: &Path) -> Result<(), BenchError> {
    std::fs::create_dir_all(path).map_err(|source| BenchError::Io {
        op: "create directory",
        path: path.display().to_string(),
        source,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn percentiles_are_nearest_rank() {
        assert_eq!(percentiles(&[]), None);
        let one = percentiles(&[7.0]).unwrap();
        assert_eq!((one.samples, one.p50, one.p99, one.min, one.max), (1, 7.0, 7.0, 7.0, 7.0));
        let samples: Vec<f64> = (1..=200).rev().map(f64::from).collect();
        let many = percentiles(&samples).unwrap();
        assert_eq!((many.samples, many.p50, many.p99), (200, 100.0, 198.0));
        assert_eq!((many.min, many.max), (1.0, 200.0));
        // Four samples: the median is the second, the p99 the largest.
        let four = percentiles(&[4.0, 1.0, 3.0, 2.0]).unwrap();
        assert_eq!((four.p50, four.p99), (2.0, 4.0));
        // A sample that is not a number is not a sample.
        assert_eq!(percentiles(&[f64::NAN, 2.0]).unwrap().samples, 1);
    }

    #[test]
    fn dates_are_rfc_3339() {
        assert_eq!(rfc3339(0), "1970-01-01T00:00:00Z");
        assert_eq!(rfc3339(951_782_400), "2000-02-29T00:00:00Z");
        assert_eq!(rfc3339(1_795_132_799), "2026-11-19T23:59:59Z");
        assert_eq!(rfc3339(4_107_542_400), "2100-03-01T00:00:00Z");
        assert_eq!(rfc3339_now().len(), 20);
    }

    #[test]
    fn the_machine_is_described() {
        let machine = machine();
        assert!(machine.cpus >= 1);
        assert!(!machine.host.is_empty() && !machine.kernel.is_empty());
        // Patience of zero asks once and returns.
        let _ = wait_for_quiet(Duration::ZERO);
    }

    #[test]
    fn commands_are_timed_and_judged() {
        let ran = run_ok(Command::new("sh").args(["-c", "printf ' hello \n'"])).unwrap();
        assert_eq!(ran.stdout(), "hello");
        let error = run_ok(Command::new("sh").args(["-c", "echo boom >&2; exit 3"])).unwrap_err();
        assert!(error.to_string().contains("boom"), "{error}");
        assert!(run(&mut Command::new("/no/such/hr-bench-program")).is_err());
        // The hermetic environment hides the caller's git settings.
        let mut command = Command::new("sh");
        command.args(["-c", "echo ${GIT_DIR:-unset} $GIT_CONFIG_GLOBAL"]).env("GIT_DIR", "/x");
        assert_eq!(run_ok(hermetic(&mut command)).unwrap().stdout(), "unset /dev/null");
    }
}
