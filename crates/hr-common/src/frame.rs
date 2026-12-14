//! The control frame, and the whole of the hook's side of the protocol.
//!
//! The agent socket and the snapfs socket are Unix stream sockets that
//! carry frames in both directions. A connection carries one request and
//! its reply, or several in sequence; requests are never pipelined.
//!
//! ```text
//! frame   = header payload
//! header  = length:u32le  version:u8  kind:u8  reserved:u16le (zero)
//! length  = number of payload bytes, at most MAX_PAYLOAD
//! ```
//!
//! Kinds:
//!
//! | Kind | Direction | Payload |
//! | --- | --- | --- |
//! | `FsmonitorQuery` | hook to agent | worktree id (26 bytes), hook protocol version (1 byte), token (the rest, may be empty) |
//! | `FsmonitorAnswer` | agent to hook | the bytes git expects on the hook's stdout: `<token> NUL (<path> NUL)*` |
//! | `Call` | client to agent or snapfs | one JSON request (`hr-api`) |
//! | `Result` | agent or snapfs to client | one JSON reply (`hr-api`) |
//! | `Error` | either reply direction | kind (1 byte), code length (1 byte), code, message (the rest, UTF-8) |
//!
//! Why not gRPC on this socket: the hook runs on every `git status`, its
//! whole process costs 0.24 ms (git-index-contract summary), and it must
//! link no runtime. Its side of the protocol is one write and one read.

use std::io::{self, Read, Write};
use std::os::unix::net::UnixStream;
use std::path::Path;
use std::time::Duration;

use crate::error::{ErrorInfo, ErrorKind};
use crate::id::WorktreeId;

/// Version of the frame and of the payloads defined in this module. A
/// peer that receives another version answers with an `Error` frame of
/// kind `Unsupported` and closes.
pub const PROTOCOL_VERSION: u8 = 1;

/// Size of the frame header.
pub const HEADER_LEN: usize = 8;

/// Largest payload a peer accepts: 64 MiB. A hook answer for 50,000 paths
/// is about 3 MiB.
pub const MAX_PAYLOAD: u32 = 64 << 20;

/// The version of git's fsmonitor hook protocol this release speaks.
pub const HOOK_PROTOCOL_VERSION: u8 = 2;

/// How long the hook waits for the agent before it exits non-zero and git
/// scans without it.
pub const HOOK_TIMEOUT: Duration = Duration::from_secs(5);

/// What a frame carries.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum FrameKind {
    /// A hook query.
    FsmonitorQuery = 0x01,
    /// A JSON request.
    Call = 0x02,
    /// The answer to a hook query.
    FsmonitorAnswer = 0x81,
    /// A JSON reply.
    Result = 0x82,
    /// A failed request.
    Error = 0xff,
}

impl FrameKind {
    /// The kind for a header byte.
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<FrameKind> {
        match raw {
            0x01 => Some(FrameKind::FsmonitorQuery),
            0x02 => Some(FrameKind::Call),
            0x81 => Some(FrameKind::FsmonitorAnswer),
            0x82 => Some(FrameKind::Result),
            0xff => Some(FrameKind::Error),
            _ => None,
        }
    }
}

/// A failure of the frame layer.
#[derive(Debug, thiserror::Error)]
pub enum FrameError {
    /// The socket failed or closed inside a frame.
    #[error("control socket: {0}")]
    Io(#[from] io::Error),
    /// The peer speaks another protocol version.
    #[error("peer speaks control protocol version {found}, this build speaks {PROTOCOL_VERSION}")]
    Version {
        /// The version in the received header.
        found: u8,
    },
    /// A header with an unknown kind, a non-zero reserved field or a
    /// payload over [`MAX_PAYLOAD`], or a payload that does not parse.
    #[error("malformed control frame: {0}")]
    Malformed(&'static str),
    /// The peer answered with an `Error` frame.
    #[error("{0}")]
    Remote(ErrorInfo),
    /// The peer answered with a frame of a kind this request cannot get.
    #[error("unexpected control frame {0:?}")]
    Unexpected(FrameKind),
}

impl crate::error::Classify for FrameError {
    fn kind(&self) -> ErrorKind {
        match self {
            FrameError::Io(_) => ErrorKind::Unavailable,
            FrameError::Version { .. } => ErrorKind::Unsupported,
            FrameError::Malformed(_) | FrameError::Unexpected(_) => ErrorKind::Invalid,
            FrameError::Remote(info) => info.kind,
        }
    }

    fn code(&self) -> &'static str {
        match self {
            FrameError::Io(_) => "control.io",
            FrameError::Version { .. } => "control.version",
            FrameError::Malformed(_) => "control.malformed",
            FrameError::Remote(_) => "control.remote",
            FrameError::Unexpected(_) => "control.unexpected",
        }
    }
}

/// Write one frame. One `write_all` for header and payload of a small
/// frame, so that a hook query is one system call.
pub fn write_frame(
    out: &mut impl Write,
    kind: FrameKind,
    payload: &[u8],
) -> Result<(), FrameError> {
    let length = u32::try_from(payload.len())
        .ok()
        .filter(|length| *length <= MAX_PAYLOAD)
        .ok_or(FrameError::Malformed("payload over the frame limit"))?;
    let mut header = [0u8; HEADER_LEN];
    header[..4].copy_from_slice(&length.to_le_bytes());
    header[4] = PROTOCOL_VERSION;
    header[5] = kind as u8;
    if payload.len() <= 4096 - HEADER_LEN {
        let mut small = [0u8; 4096];
        small[..HEADER_LEN].copy_from_slice(&header);
        small[HEADER_LEN..HEADER_LEN + payload.len()].copy_from_slice(payload);
        out.write_all(&small[..HEADER_LEN + payload.len()])?;
    } else {
        out.write_all(&header)?;
        out.write_all(payload)?;
    }
    Ok(())
}

/// Read one frame into `payload`, which is cleared first. Returns `None`
/// when the peer closed the connection before a header.
pub fn read_frame(
    input: &mut impl Read,
    payload: &mut Vec<u8>,
) -> Result<Option<FrameKind>, FrameError> {
    payload.clear();
    let mut header = [0u8; HEADER_LEN];
    let mut filled = 0;
    while filled < HEADER_LEN {
        match input.read(&mut header[filled..]) {
            Ok(0) if filled == 0 => return Ok(None),
            Ok(0) => return Err(FrameError::Io(io::ErrorKind::UnexpectedEof.into())),
            Ok(n) => filled += n,
            Err(error) if error.kind() == io::ErrorKind::Interrupted => {}
            Err(error) => return Err(FrameError::Io(error)),
        }
    }
    let length = u32::from_le_bytes([header[0], header[1], header[2], header[3]]);
    if header[4] != PROTOCOL_VERSION {
        return Err(FrameError::Version { found: header[4] });
    }
    let kind = FrameKind::from_u8(header[5]).ok_or(FrameError::Malformed("unknown frame kind"))?;
    if header[6] != 0 || header[7] != 0 {
        return Err(FrameError::Malformed("reserved header bytes are not zero"));
    }
    if length > MAX_PAYLOAD {
        return Err(FrameError::Malformed("payload over the frame limit"));
    }
    payload.resize(length as usize, 0);
    input.read_exact(payload)?;
    Ok(Some(kind))
}

/// The payload of an `Error` frame.
#[must_use]
pub fn encode_error(info: &ErrorInfo) -> Vec<u8> {
    let code = &info.code.as_bytes()[..info.code.len().min(255)];
    let mut out = Vec::with_capacity(2 + code.len() + info.message.len());
    out.push(info.kind.as_u8());
    // At most 255 by the slice above.
    out.push(u8::try_from(code.len()).unwrap_or(u8::MAX));
    out.extend_from_slice(code);
    out.extend_from_slice(info.message.as_bytes());
    out
}

/// Parse the payload of an `Error` frame.
pub fn decode_error(payload: &[u8]) -> Result<ErrorInfo, FrameError> {
    let bad = FrameError::Malformed("error frame");
    let [kind, code_len, rest @ ..] = payload else { return Err(bad) };
    let code_len = usize::from(*code_len);
    if rest.len() < code_len {
        return Err(bad);
    }
    let (code, message) = rest.split_at(code_len);
    Ok(ErrorInfo {
        kind: ErrorKind::from_u8(*kind),
        code: String::from_utf8_lossy(code).into_owned(),
        message: String::from_utf8_lossy(message).into_owned(),
    })
}

/// A hook query: who is asking, and with which token.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct FsmonitorQuery<'a> {
    /// The worktree from the hook's `--wt` argument, as the 26 bytes git
    /// passed. The agent parses and checks it; the hook does not.
    pub worktree: &'a [u8],
    /// The hook protocol version git passed as the first argument.
    pub hook_version: u8,
    /// The token git passed, verbatim. May be empty.
    pub token: &'a [u8],
}

impl<'a> FsmonitorQuery<'a> {
    /// Append the payload of the query to `out`.
    pub fn encode(&self, out: &mut Vec<u8>) -> Result<(), FrameError> {
        if self.worktree.len() != WorktreeId::TEXT_LEN {
            return Err(FrameError::Malformed("worktree id is not 26 bytes"));
        }
        out.extend_from_slice(self.worktree);
        out.push(self.hook_version);
        out.extend_from_slice(self.token);
        Ok(())
    }

    /// Parse the payload of a query.
    pub fn decode(payload: &'a [u8]) -> Result<FsmonitorQuery<'a>, FrameError> {
        if payload.len() <= WorktreeId::TEXT_LEN {
            return Err(FrameError::Malformed("fsmonitor query is too short"));
        }
        let (worktree, rest) = payload.split_at(WorktreeId::TEXT_LEN);
        Ok(FsmonitorQuery { worktree, hook_version: rest[0], token: &rest[1..] })
    }
}

/// Everything the hook does: connect, send one query, copy the answer to
/// `out` (git's pipe). Any error means the hook exits non-zero and git
/// scans the worktree itself, which is always safe.
pub fn hook_query(
    socket: &Path,
    query: &FsmonitorQuery<'_>,
    out: &mut impl Write,
) -> Result<(), FrameError> {
    let mut stream = UnixStream::connect(socket)?;
    stream.set_read_timeout(Some(HOOK_TIMEOUT))?;
    stream.set_write_timeout(Some(HOOK_TIMEOUT))?;
    let mut payload = Vec::with_capacity(128);
    query.encode(&mut payload)?;
    write_frame(&mut stream, FrameKind::FsmonitorQuery, &payload)?;
    match read_frame(&mut stream, &mut payload)? {
        Some(FrameKind::FsmonitorAnswer) => {
            out.write_all(&payload)?;
            out.flush()?;
            Ok(())
        }
        Some(FrameKind::Error) => Err(FrameError::Remote(decode_error(&payload)?)),
        Some(other) => Err(FrameError::Unexpected(other)),
        None => Err(FrameError::Io(io::ErrorKind::UnexpectedEof.into())),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frames_round_trip_small_and_large() {
        for len in [0usize, 1, 4088, 4089, 100_000] {
            let payload: Vec<u8> = (0..len).map(|i| [7u8, 11, 13][i % 3]).collect();
            let mut wire = Vec::new();
            write_frame(&mut wire, FrameKind::Call, &payload).unwrap();
            assert_eq!(wire.len(), HEADER_LEN + len);
            let mut back = vec![1, 2, 3];
            let kind = read_frame(&mut wire.as_slice(), &mut back).unwrap();
            assert_eq!(kind, Some(FrameKind::Call));
            assert_eq!(back, payload);
        }
    }

    #[test]
    fn a_closed_connection_is_not_an_error_but_a_torn_frame_is() {
        let mut payload = Vec::new();
        assert!(matches!(read_frame(&mut [].as_slice(), &mut payload), Ok(None)));
        assert!(matches!(
            read_frame(&mut [1u8, 0, 0].as_slice(), &mut payload),
            Err(FrameError::Io(_))
        ));
        let mut wire = Vec::new();
        write_frame(&mut wire, FrameKind::Result, b"abcdef").unwrap();
        wire.truncate(wire.len() - 1);
        assert!(matches!(read_frame(&mut wire.as_slice(), &mut payload), Err(FrameError::Io(_))));
    }

    #[test]
    fn bad_headers_are_refused() {
        let mut payload = Vec::new();
        let header = |version: u8, kind: u8, reserved: u8, length: u32| {
            let mut bytes = length.to_le_bytes().to_vec();
            bytes.extend_from_slice(&[version, kind, reserved, 0]);
            bytes
        };
        let read =
            |bytes: Vec<u8>, payload: &mut Vec<u8>| read_frame(&mut bytes.as_slice(), payload);
        assert!(matches!(
            read(header(2, 2, 0, 0), &mut payload),
            Err(FrameError::Version { found: 2 })
        ));
        assert!(matches!(read(header(1, 9, 0, 0), &mut payload), Err(FrameError::Malformed(_))));
        assert!(matches!(read(header(1, 2, 1, 0), &mut payload), Err(FrameError::Malformed(_))));
        assert!(matches!(
            read(header(1, 2, 0, MAX_PAYLOAD + 1), &mut payload),
            Err(FrameError::Malformed(_))
        ));
    }

    #[test]
    fn errors_and_queries_round_trip() {
        let info = ErrorInfo {
            kind: ErrorKind::Refused,
            code: "worktree.busy".into(),
            message: "s007 is in use by pid 12".into(),
        };
        assert_eq!(decode_error(&encode_error(&info)).unwrap(), info);
        assert!(decode_error(&[4]).is_err());

        let query = FsmonitorQuery {
            worktree: b"01ARZ3NDEKTSV4RRFFQ69G5FAV",
            hook_version: HOOK_PROTOCOL_VERSION,
            token: b"",
        };
        let mut payload = Vec::new();
        query.encode(&mut payload).unwrap();
        assert_eq!(FsmonitorQuery::decode(&payload).unwrap(), query);
        assert!(FsmonitorQuery { worktree: b"short", ..query }.encode(&mut payload).is_err());
    }

    #[test]
    fn the_hook_copies_the_answer_and_reports_a_remote_error() {
        let dir = std::env::temp_dir().join(format!("hr-common-hook-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let socket = dir.join("agent.sock");
        let _ = std::fs::remove_file(&socket);
        let listener = std::os::unix::net::UnixListener::bind(&socket).unwrap();
        let server = std::thread::spawn(move || {
            for reply_kind in [FrameKind::FsmonitorAnswer, FrameKind::Error] {
                let (mut stream, _) = listener.accept().unwrap();
                let mut payload = Vec::new();
                assert_eq!(
                    read_frame(&mut stream, &mut payload).unwrap(),
                    Some(FrameKind::FsmonitorQuery)
                );
                let query = FsmonitorQuery::decode(&payload).unwrap();
                assert_eq!(query.token, b"tok");
                let body = match reply_kind {
                    FrameKind::Error => encode_error(&ErrorInfo {
                        kind: ErrorKind::Missing,
                        code: "worktree.unknown".into(),
                        message: "no such worktree".into(),
                    }),
                    _ => b"new-token\0a/b\0".to_vec(),
                };
                write_frame(&mut stream, reply_kind, &body).unwrap();
            }
        });
        let query = FsmonitorQuery {
            worktree: b"01ARZ3NDEKTSV4RRFFQ69G5FAV",
            hook_version: HOOK_PROTOCOL_VERSION,
            token: b"tok",
        };
        let mut out = Vec::new();
        hook_query(&socket, &query, &mut out).unwrap();
        assert_eq!(out, b"new-token\0a/b\0");
        let error = hook_query(&socket, &query, &mut out).unwrap_err();
        assert!(matches!(&error, FrameError::Remote(info) if info.kind == ErrorKind::Missing));
        server.join().unwrap();
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
