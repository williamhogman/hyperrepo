//! `hr`: see the crate documentation of `hr_cli` for the command line.

use std::process::ExitCode;

use hr_api::Config;
use hr_cli::{Output, execute, fail_with, parse};
use hr_worktree::git::SystemGit;

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().skip(1).collect();
    let (stdout, stderr) = (std::io::stdout(), std::io::stderr());
    let (mut out, mut err) = (stdout.lock(), stderr.lock());
    let mut io = Output { out: &mut out, err: &mut err };
    // An error of the command line itself is printed in the form the
    // caller asked for, as far as that can be told.
    let json_wanted = args.iter().any(|arg| arg == "--json");
    let invocation = match parse(&args) {
        Ok(invocation) => invocation,
        Err(error) => return ExitCode::from(fail_with(json_wanted, &mut io, &error)),
    };
    // Help and init need no existing configuration and no agent.
    if matches!(invocation.command, hr_cli::Command::Help | hr_cli::Command::Init(_)) {
        let cwd = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("/"));
        return ExitCode::from(execute(
            &invocation,
            &Config::default(),
            &SystemGit::new(std::path::Path::new("git")),
            &cwd,
            &mut io,
        ));
    }
    let config = match Config::load(invocation.config.as_deref(), &|name| std::env::var(name).ok())
    {
        Ok(config) => config,
        Err(error) => return ExitCode::from(fail_with(invocation.json, &mut io, &error)),
    };
    let cwd = match std::env::current_dir() {
        Ok(cwd) => cwd,
        Err(error) => {
            let error = hr_cli::CliError::Usage(format!("the working directory: {error}"));
            return ExitCode::from(fail_with(invocation.json, &mut io, &error));
        }
    };
    let git = SystemGit::new(&config.repo.git);
    ExitCode::from(execute(&invocation, &config, &git, &cwd, &mut io))
}
