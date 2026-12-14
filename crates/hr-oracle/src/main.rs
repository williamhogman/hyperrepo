//! The `hr-oracle` command line.

mod cli;

use std::process::ExitCode;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    match cli::dispatch(&args) {
        Ok(code) => code,
        Err(err) => {
            // Usage and environment errors. A divergence is not an error and
            // is reported through the exit code of a successful command.
            eprintln!("hr-oracle: {err:#}");
            ExitCode::from(cli::EXIT_USAGE)
        }
    }
}
