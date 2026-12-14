//! Error type of the oracle library.

use std::path::PathBuf;

/// Everything that can stop a run for a reason other than a divergence.
///
/// A divergence is a result, not an error: it is reported through
/// [`crate::runner::RunResult`].
#[derive(Debug, thiserror::Error)]
pub enum Error {
    #[error("{context}: {source}")]
    Io {
        context: String,
        #[source]
        source: std::io::Error,
    },
    #[error("git {args} failed in {cwd} (exit {code}): {stderr}")]
    Git { args: String, cwd: PathBuf, code: i32, stderr: String },
    #[error("provider {provider}: {message}")]
    Provider { provider: String, message: String },
    #[error("invalid argument: {0}")]
    Usage(String),
    #[error("invalid replay file {path}: {message}")]
    Replay { path: PathBuf, message: String },
    #[error("invalid provider spec {path}: {message}")]
    Spec { path: PathBuf, message: String },
    #[error("environment: {0}")]
    Environment(String),
}

pub type Result<T> = std::result::Result<T, Error>;

impl Error {
    pub(crate) fn io(context: impl Into<String>, source: std::io::Error) -> Self {
        Self::Io { context: context.into(), source }
    }
}

/// Attach a short description of what was being done to an I/O error.
pub(crate) trait IoContext<T> {
    fn ctx(self, context: impl FnOnce() -> String) -> Result<T>;
}

impl<T> IoContext<T> for std::io::Result<T> {
    fn ctx(self, context: impl FnOnce() -> String) -> Result<T> {
        self.map_err(|source| Error::Io { context: context(), source })
    }
}
