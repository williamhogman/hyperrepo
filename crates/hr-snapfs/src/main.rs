//! `snapfs`: the snapshot file system daemon.
//!
//! Usage: `snapfs [--config <file>]`. Started after `hr-holder`, as
//! root. It never mounts: it takes the session the holder keeps.
//!
//! It is ready when standard error shows
//! `snapfs: session <16 hex> serves on <n> threads, control at <path>`.
//! SIGTERM, SIGINT and the `drain` request of its control socket end it
//! with exit code 0 and give no reader an error. Any other end is a
//! failure, with the exit code of its error kind
//! (`docs/design/02-crates-and-interfaces.md`, section 4.1): 2 for a bad
//! command line or configuration, 3 when another snapfs holds the store,
//! 5 for a store that does not state its format, 6 when there is no
//! holder or the session ended, 7 for a store or a handover of another
//! version.

use std::path::PathBuf;
use std::process::ExitCode;

use hr_api::Config;
use hr_common::error::{Classify, ErrorKind};

const USAGE: &str = "usage: snapfs [--config <file>]";

fn config_path(args: impl IntoIterator<Item = String>) -> Result<Option<PathBuf>, String> {
    let mut args = args.into_iter();
    let mut path = None;
    while let Some(arg) = args.next() {
        match arg.as_str() {
            "--config" => {
                path = Some(PathBuf::from(
                    args.next().ok_or_else(|| format!("--config needs a file; {USAGE}"))?,
                ));
            }
            other => return Err(format!("unknown argument {other:?}; {USAGE}")),
        }
    }
    Ok(path)
}

fn failed<E: Classify + std::fmt::Display>(what: &str, error: &E) -> ExitCode {
    eprintln!("snapfs: {what}{error} [{}]", error.code());
    ExitCode::from(error.kind().exit_code())
}

fn main() -> ExitCode {
    let path = match config_path(std::env::args().skip(1)) {
        Ok(path) => path,
        Err(message) => {
            eprintln!("snapfs: {message}");
            return ExitCode::from(ErrorKind::Invalid.exit_code());
        }
    };
    let config = match Config::load(path.as_deref(), &|name| std::env::var(name).ok()) {
        Ok(config) => config,
        Err(error) => return failed("load the configuration: ", &error),
    };
    match hr_snapfs::daemon::run(&config) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => failed("", &error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parse(args: &[&str]) -> Result<Option<PathBuf>, String> {
        config_path(args.iter().map(|arg| (*arg).to_owned()))
    }

    #[test]
    fn the_command_line_names_at_most_a_configuration_file() {
        assert_eq!(parse(&[]), Ok(None));
        assert_eq!(parse(&["--config", "/etc/x.toml"]), Ok(Some("/etc/x.toml".into())));
        assert!(parse(&["--config"]).unwrap_err().contains("needs a file"));
        assert!(parse(&["--threads", "4"]).unwrap_err().contains("unknown argument"));
    }
}
