//! The client of the snapfs socket.
//!
//! One connection per call: the calls are rare (a create at a commit
//! that is not live, a ref event, a collection) and a fresh connection
//! survives a snapfs restart without any reconnect logic.
//!
//! The agent reaches snapfs through [`SnapfsApi`], so that its tests run
//! with [`FakeSnapfs`] and no socket. A test that wants the socket too
//! serves one with `hr_api::control::serve_connection`.

use std::collections::VecDeque;
use std::os::unix::net::UnixStream;
use std::path::{Path, PathBuf};
use std::sync::Mutex;
use std::time::Duration;

use hr_api::ClientError;
use hr_api::snapfs::{SnapfsReply, SnapfsRequest};
use hr_common::ErrorInfo;
use hr_common::frame::FrameError;

/// What the agent asks of snapfs.
pub trait SnapfsApi: Send + Sync {
    /// One request and its reply. `timeout` bounds the whole call; an
    /// `EnsureSnapshot` carries its own bound inside and is given a
    /// little more here. No agent mutex is held across this call.
    fn call(&self, request: &SnapfsRequest, timeout: Duration) -> Result<SnapfsReply, ClientError>;
}

/// Calls snapfs over its socket.
#[derive(Debug, Clone)]
pub struct SnapfsClient {
    socket: PathBuf,
}

impl SnapfsClient {
    /// A client for the socket at `socket`. Connects on each call.
    #[must_use]
    pub fn new(socket: &Path) -> SnapfsClient {
        SnapfsClient { socket: socket.to_path_buf() }
    }
}

impl SnapfsApi for SnapfsClient {
    fn call(&self, request: &SnapfsRequest, timeout: Duration) -> Result<SnapfsReply, ClientError> {
        let mut stream = UnixStream::connect(&self.socket).map_err(FrameError::Io)?;
        stream.set_read_timeout(Some(timeout)).map_err(FrameError::Io)?;
        stream.set_write_timeout(Some(timeout)).map_err(FrameError::Io)?;
        hr_api::control::call(&mut stream, request)
    }
}

/// A snapfs that is a script: it records every request and answers each
/// from a queue. An empty queue answers as a snapfs that is down.
#[derive(Debug, Default)]
pub struct FakeSnapfs {
    state: Mutex<FakeState>,
}

#[derive(Debug, Default)]
struct FakeState {
    requests: Vec<SnapfsRequest>,
    replies: VecDeque<Result<SnapfsReply, ErrorInfo>>,
    hello: Option<SnapfsReply>,
    stats: Option<SnapfsReply>,
}

impl FakeSnapfs {
    /// A snapfs that is down until it is given replies.
    #[must_use]
    pub fn new() -> FakeSnapfs {
        FakeSnapfs::default()
    }

    fn with<T>(&self, action: impl FnOnce(&mut FakeState) -> T) -> T {
        action(&mut self.state.lock().unwrap_or_else(std::sync::PoisonError::into_inner))
    }

    /// Answer the next unanswered request with this reply.
    pub fn then(&self, reply: SnapfsReply) {
        self.with(|state| state.replies.push_back(Ok(reply)));
    }

    /// Answer the next unanswered request with an error frame.
    pub fn then_error(&self, error: ErrorInfo) {
        self.with(|state| state.replies.push_back(Err(error)));
    }

    /// Answer every `Hello` from now on with this reply, without using
    /// up the script: a snapfs that is up for as long as the test runs.
    pub fn serving(&self, hello: SnapfsReply) {
        self.with(|state| state.hello = Some(hello));
    }

    /// Answer every `Stats` from now on with this reply, without using
    /// up the script.
    pub fn reporting(&self, stats: SnapfsReply) {
        self.with(|state| state.stats = Some(stats));
    }

    /// Every request so far, in order: a test asserts on it that a create
    /// at a live commit made no snapfs call, and that every pin was
    /// released.
    #[must_use]
    pub fn requests(&self) -> Vec<SnapfsRequest> {
        self.with(|state| state.requests.clone())
    }
}

impl SnapfsApi for FakeSnapfs {
    fn call(
        &self,
        request: &SnapfsRequest,
        _timeout: Duration,
    ) -> Result<SnapfsReply, ClientError> {
        let next = self.with(|state| {
            state.requests.push(request.clone());
            let standing = match request {
                SnapfsRequest::Hello => state.hello.clone(),
                SnapfsRequest::Stats => state.stats.clone(),
                _ => None,
            };
            standing.map(Ok).or_else(|| state.replies.pop_front())
        });
        match next {
            Some(Ok(reply)) => Ok(reply),
            Some(Err(info)) => Err(FrameError::Remote(info).into()),
            None => Err(FrameError::Io(std::io::ErrorKind::ConnectionRefused.into()).into()),
        }
    }
}

#[cfg(test)]
mod tests {
    use hr_common::error::{Classify, ErrorKind};

    use super::*;

    #[test]
    fn a_snapfs_that_is_down_is_unavailable() {
        let client = SnapfsClient::new(Path::new("/no/such/hyperrepo/snapfs.sock"));
        let error = client.call(&SnapfsRequest::Hello, Duration::from_secs(1)).unwrap_err();
        assert_eq!(error.kind(), ErrorKind::Unavailable);
    }

    #[test]
    fn the_fake_plays_its_script_and_keeps_a_log() {
        let fake = FakeSnapfs::new();
        let bound = Duration::from_secs(1);
        assert_eq!(
            fake.call(&SnapfsRequest::Hello, bound).unwrap_err().kind(),
            ErrorKind::Unavailable
        );
        fake.then(SnapfsReply::Done);
        fake.then_error(ErrorInfo {
            kind: ErrorKind::Refused,
            code: "fetch.store_full".into(),
            message: "full".into(),
        });
        assert_eq!(fake.call(&SnapfsRequest::Unpin { pin: 3 }, bound).unwrap(), SnapfsReply::Done);
        assert_eq!(fake.call(&SnapfsRequest::Stats, bound).unwrap_err().kind(), ErrorKind::Refused);
        assert_eq!(
            fake.requests(),
            [SnapfsRequest::Hello, SnapfsRequest::Unpin { pin: 3 }, SnapfsRequest::Stats]
        );
    }
}
