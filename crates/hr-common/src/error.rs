//! The error taxonomy.
//!
//! Every library crate has its own typed error enum. Each of those maps to
//! one [`ErrorKind`], which decides what a caller may do next and what a
//! binary reports: the exit code of `hr`, the errno of a snapfs reply, the
//! gRPC status of the server. A kind is never guessed from a message.

use std::fmt;

/// What went wrong, in the terms a caller acts on.
///
/// The four kinds the architecture separates (sections 5.7 and 8.3):
/// missing, corrupt, unavailable, refused. The rest are programming and
/// environment errors.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[repr(u8)]
pub enum ErrorKind {
    /// The thing is not here and can be fetched or created: an absent blob,
    /// a commit whose trees are not on the node, an unknown worktree.
    Missing = 1,
    /// Bytes are present and damaged, or content failed verification
    /// against its address. Never retried against the same source without
    /// a report.
    Corrupt = 2,
    /// Something this operation depends on did not answer within its bound:
    /// the server, snapfs, the agent. The same request may succeed later.
    Unavailable = 3,
    /// The operation is understood and will not be done in the current
    /// state: uncommitted work at removal, a branch in use, a busy mount,
    /// a full store, attributes that forbid lazy mounting.
    Refused = 4,
    /// The request itself is wrong: a bad name, an unknown option, a
    /// malformed frame.
    Invalid = 5,
    /// The node cannot do this at all: a missing kernel feature, the wrong
    /// tier, a protocol or format version from another release.
    Unsupported = 6,
    /// A defect in hyperrepo. Reported with everything known.
    Internal = 7,
    /// A skeleton function whose body is not written yet.
    NotImplemented = 8,
}

impl ErrorKind {
    /// Every kind, in wire order.
    pub const ALL: [ErrorKind; 8] = [
        ErrorKind::Missing,
        ErrorKind::Corrupt,
        ErrorKind::Unavailable,
        ErrorKind::Refused,
        ErrorKind::Invalid,
        ErrorKind::Unsupported,
        ErrorKind::Internal,
        ErrorKind::NotImplemented,
    ];

    /// The wire byte of this kind.
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// The kind for a wire byte. An unknown byte is `Internal`: a newer
    /// peer's kind must not be mistaken for a milder one.
    #[must_use]
    pub const fn from_u8(raw: u8) -> ErrorKind {
        match raw {
            1 => ErrorKind::Missing,
            2 => ErrorKind::Corrupt,
            3 => ErrorKind::Unavailable,
            4 => ErrorKind::Refused,
            5 => ErrorKind::Invalid,
            6 => ErrorKind::Unsupported,
            8 => ErrorKind::NotImplemented,
            _ => ErrorKind::Internal,
        }
    }

    /// The stable lower-case name used in events and JSON.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            ErrorKind::Missing => "missing",
            ErrorKind::Corrupt => "corrupt",
            ErrorKind::Unavailable => "unavailable",
            ErrorKind::Refused => "refused",
            ErrorKind::Invalid => "invalid",
            ErrorKind::Unsupported => "unsupported",
            ErrorKind::Internal => "internal",
            ErrorKind::NotImplemented => "not_implemented",
        }
    }

    /// The exit code of `hr` for this kind. 0 is success and 1 is left to
    /// "the command ran and the answer is no" (`hr status` on a dirty
    /// tree).
    #[must_use]
    pub const fn exit_code(self) -> u8 {
        match self {
            ErrorKind::Invalid => 2,
            ErrorKind::Refused => 3,
            ErrorKind::Missing => 4,
            ErrorKind::Corrupt => 5,
            ErrorKind::Unavailable => 6,
            ErrorKind::Unsupported => 7,
            ErrorKind::Internal => 70,
            ErrorKind::NotImplemented => 71,
        }
    }

    /// Whether repeating the same request later can succeed without any
    /// other change.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(self, ErrorKind::Unavailable)
    }
}

impl fmt::Display for ErrorKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.name())
    }
}

/// Implemented by every error enum in the workspace.
pub trait Classify {
    /// The taxonomy kind of this error.
    fn kind(&self) -> ErrorKind;

    /// A stable machine id for this error, `<crate area>.<case>` in lower
    /// case: `worktree.busy`, `fetch.timeout`. Tests and harnesses match on
    /// it; messages are for people.
    fn code(&self) -> &'static str;
}

/// An error as it crosses a process boundary: the payload of an error
/// frame and the `error` object of an event.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErrorInfo {
    /// The taxonomy kind.
    pub kind: ErrorKind,
    /// The stable machine id ([`Classify::code`]).
    pub code: String,
    /// What failed, on which path or object, and what the user can do.
    pub message: String,
}

impl ErrorInfo {
    /// The wire form of an error from any workspace crate.
    pub fn of<E: Classify + fmt::Display>(error: &E) -> ErrorInfo {
        ErrorInfo { kind: error.kind(), code: error.code().to_owned(), message: error.to_string() }
    }
}

impl fmt::Display for ErrorInfo {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "{} ({}): {}", self.code, self.kind, self.message)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn kinds_round_trip_and_unknown_bytes_are_internal() {
        for kind in ErrorKind::ALL {
            assert_eq!(ErrorKind::from_u8(kind.as_u8()), kind);
        }
        assert_eq!(ErrorKind::from_u8(0), ErrorKind::Internal);
        assert_eq!(ErrorKind::from_u8(200), ErrorKind::Internal);
    }

    #[test]
    fn exit_codes_are_distinct_and_never_zero_or_one() {
        let mut codes: Vec<u8> = ErrorKind::ALL.iter().map(|kind| kind.exit_code()).collect();
        codes.sort_unstable();
        codes.dedup();
        assert_eq!(codes.len(), ErrorKind::ALL.len());
        assert!(codes.iter().all(|code| *code > 1));
    }
}
