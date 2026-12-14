//! The fsmonitor token (architecture, section 7.5, "Token").
//!
//! Text form, 64 bytes, every field of fixed width so that a patch keeps
//! the length:
//!
//! ```text
//! hr1:<worktree id, 26>:<epoch, 16 lower-case hex>:<stamp, 16 lower-case hex>
//! ```
//!
//! The architecture writes the creation token as `hr1:<id>:0:0`; with
//! fixed widths that is epoch and stamp of sixteen zeros each.

use std::fmt;

use crate::id::WorktreeId;

/// Names one boot, one seen-set incarnation and no backward step of the
/// realtime clock. A token is only honoured in the epoch that issued it.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Epoch(pub u64);

impl Epoch {
    /// The epoch of the creation token. It stands for the creation epoch
    /// in the worktree record and is never issued for anything else.
    pub const CREATION: Epoch = Epoch(0);

    /// An epoch that is never current: the token of a fork's copied index
    /// and of an index rebuilt by attach, so that the first answer is `/`.
    pub const NEVER: Epoch = Epoch(u64::MAX);

    /// Whether this value may be issued as a real epoch.
    #[must_use]
    pub const fn is_issuable(self) -> bool {
        self.0 != Self::CREATION.0 && self.0 != Self::NEVER.0
    }
}

/// The change time of the cookie file touched on the upper's file system
/// before a walk, in nanoseconds since the Unix epoch, with the lowest bit
/// used as the repair flag.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Stamp(u64);

impl Stamp {
    /// The stamp of the creation token: it stands for the creation stamp
    /// in the worktree record.
    pub const CREATION: Stamp = Stamp(0);

    /// A plain stamp from a change time. The lowest bit is cleared.
    #[must_use]
    pub const fn from_ctime_ns(ns: u64) -> Stamp {
        Stamp(ns & !1)
    }

    /// The same instant as a repair stamp: issued with every `/`, it makes
    /// the next answer probe every upper directory.
    #[must_use]
    pub const fn repair(self) -> Stamp {
        Stamp(self.0 | 1)
    }

    /// Whether this is a repair stamp.
    #[must_use]
    pub const fn is_repair(self) -> bool {
        self.0 & 1 == 1
    }

    /// The instant, in nanoseconds since the Unix epoch, repair flag
    /// removed. Compare change times with this.
    #[must_use]
    pub const fn ctime_ns(self) -> u64 {
        self.0 & !1
    }

    /// The raw 64 bits as they appear in the token.
    #[must_use]
    pub const fn raw(self) -> u64 {
        self.0
    }

    /// A stamp from the raw 64 bits of a token.
    #[must_use]
    pub const fn from_raw(raw: u64) -> Stamp {
        Stamp(raw)
    }
}

/// Why bytes are not a token this release issued.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum TokenError {
    /// The empty token. Git 2.53 stores and sends it after a failed hook
    /// call; the answer to it is `/`, never a failure
    /// (lazy-worktree-prototype summary, "Surprises").
    #[error("empty token")]
    Empty,
    /// Not an `hr1:` token: written by another fsmonitor or another
    /// release.
    #[error("not an hr1 token")]
    Foreign,
    /// An `hr1:` token of the wrong length or with a malformed field.
    #[error("malformed hr1 token")]
    Malformed,
}

/// A parsed token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct Token {
    /// The worktree the index was written for. The agent answers for the
    /// worktree in the hook's argument, never for this id; a token whose
    /// id differs from the argument is not honoured (section 7.5).
    pub worktree: WorktreeId,
    /// The epoch that issued it.
    pub epoch: Epoch,
    /// The stamp of the walk that issued it.
    pub stamp: Stamp,
}

impl Token {
    /// Length of the text form.
    pub const LEN: usize = 64;

    /// The version prefix.
    pub const PREFIX: &'static [u8; 4] = b"hr1:";

    /// Byte range of the worktree id in the text form.
    pub const WORKTREE_RANGE: std::ops::Range<usize> = 4..30;

    /// The creation token of a worktree: a new worktree's first status
    /// gets an empty answer for it.
    #[must_use]
    pub const fn creation(worktree: WorktreeId) -> Token {
        Token { worktree, epoch: Epoch::CREATION, stamp: Stamp::CREATION }
    }

    /// A token that is never current, for a fork and for a rebuilt index.
    #[must_use]
    pub const fn never_current(worktree: WorktreeId) -> Token {
        Token { worktree, epoch: Epoch::NEVER, stamp: Stamp::CREATION }
    }

    /// Whether this is a creation token.
    #[must_use]
    pub fn is_creation(&self) -> bool {
        self.epoch == Epoch::CREATION && self.stamp == Stamp::CREATION
    }

    /// The text form.
    #[must_use]
    pub fn encode(&self) -> [u8; Self::LEN] {
        const HEX: &[u8; 16] = b"0123456789abcdef";
        let mut out = [b':'; Self::LEN];
        out[..4].copy_from_slice(Self::PREFIX);
        out[Self::WORKTREE_RANGE].copy_from_slice(&self.worktree.to_text());
        for (start, value) in [(31, self.epoch.0), (48, self.stamp.raw())] {
            for i in 0..16 {
                out[start + i] = HEX[((value >> (4 * (15 - i))) & 15) as usize];
            }
        }
        out
    }

    /// Parse the text form. Strict: exact length, lower-case hex.
    pub fn parse(bytes: &[u8]) -> Result<Token, TokenError> {
        if bytes.is_empty() {
            return Err(TokenError::Empty);
        }
        if !bytes.starts_with(Self::PREFIX) {
            return Err(TokenError::Foreign);
        }
        if bytes.len() != Self::LEN || bytes[30] != b':' || bytes[47] != b':' {
            return Err(TokenError::Malformed);
        }
        let worktree = WorktreeId::from_text(&bytes[Self::WORKTREE_RANGE])
            .map_err(|_| TokenError::Malformed)?;
        let hex = |field: &[u8]| -> Result<u64, TokenError> {
            field.iter().try_fold(0u64, |value, byte| {
                let digit = match byte {
                    b'0'..=b'9' => byte - b'0',
                    b'a'..=b'f' => byte - b'a' + 10,
                    _ => return Err(TokenError::Malformed),
                };
                Ok((value << 4) | u64::from(digit))
            })
        };
        Ok(Token {
            worktree,
            epoch: Epoch(hex(&bytes[31..47])?),
            stamp: Stamp::from_raw(hex(&bytes[48..64])?),
        })
    }

    /// Overwrite the worktree id of an encoded token in place: the second
    /// of the two same-length patches of template delivery (section 7.3).
    /// `encoded` must be the [`Token::LEN`] bytes of a token.
    pub fn patch_worktree(encoded: &mut [u8], worktree: WorktreeId) -> Result<(), TokenError> {
        if encoded.len() != Self::LEN || !encoded.starts_with(Self::PREFIX) {
            return Err(TokenError::Malformed);
        }
        encoded[Self::WORKTREE_RANGE].copy_from_slice(&worktree.to_text());
        Ok(())
    }
}

impl fmt::Display for Token {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let text = self.encode();
        f.write_str(std::str::from_utf8(&text).map_err(|_| fmt::Error)?)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn id() -> WorktreeId {
        "01ARZ3NDEKTSV4RRFFQ69G5FAV".parse().unwrap()
    }

    #[test]
    fn golden_text_forms() {
        assert_eq!(
            Token::creation(id()).to_string(),
            "hr1:01ARZ3NDEKTSV4RRFFQ69G5FAV:0000000000000000:0000000000000000"
        );
        let token =
            Token { worktree: id(), epoch: Epoch(0xab), stamp: Stamp::from_ctime_ns(0x1235) };
        assert_eq!(
            token.to_string(),
            "hr1:01ARZ3NDEKTSV4RRFFQ69G5FAV:00000000000000ab:0000000000001234"
        );
        assert_eq!(token.encode().len(), Token::LEN);
    }

    #[test]
    fn parse_is_the_inverse_of_encode() {
        for token in [
            Token::creation(id()),
            Token::never_current(id()),
            Token { worktree: id(), epoch: Epoch(7), stamp: Stamp::from_ctime_ns(99).repair() },
        ] {
            assert_eq!(Token::parse(&token.encode()), Ok(token));
        }
    }

    #[test]
    fn refused_tokens_say_why() {
        assert_eq!(Token::parse(b""), Err(TokenError::Empty));
        assert_eq!(Token::parse(b"builtin:0:1"), Err(TokenError::Foreign));
        assert_eq!(Token::parse(b"hr1:x:0:0"), Err(TokenError::Malformed));
        let mut upper = Token::creation(id()).encode();
        upper[40] = b'A';
        assert_eq!(Token::parse(&upper), Err(TokenError::Malformed));
    }

    #[test]
    fn patching_keeps_the_length_and_the_other_fields() {
        let template = Token::creation(WorktreeId::PLACEHOLDER);
        let mut bytes = template.encode();
        Token::patch_worktree(&mut bytes, id()).unwrap();
        assert_eq!(Token::parse(&bytes), Ok(Token::creation(id())));
        assert!(Token::patch_worktree(&mut bytes[..10], id()).is_err());
    }

    #[test]
    fn repair_flag_does_not_move_the_instant() {
        let stamp = Stamp::from_ctime_ns(1_001);
        assert_eq!(stamp.ctime_ns(), 1_000);
        assert!(!stamp.is_repair());
        assert!(stamp.repair().is_repair());
        assert_eq!(stamp.repair().ctime_ns(), 1_000);
        assert!(
            !Epoch::CREATION.is_issuable() && !Epoch::NEVER.is_issuable() && Epoch(1).is_issuable()
        );
    }
}
