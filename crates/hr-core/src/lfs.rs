//! Git-lfs pointer files.
//!
//! A file tracked by git-lfs is stored in git as a small text blob, the
//! pointer, that names the real content by SHA-256 and size. The git-lfs
//! specification says a pointer has exactly one valid encoding. For a
//! pointer without extensions that encoding is three lines, each ended by
//! a single `\n`:
//!
//! ```text
//! version https://git-lfs.github.com/spec/v1
//! oid sha256:<64 lowercase hex digits>
//! size <decimal byte count>
//! ```
//!
//! That is what `git lfs clean` WRITES, and [`LfsPointer::encode`] and
//! [`LfsPointer::parse`] deal in exactly it. What git-lfs READS is wider:
//! its smudge filter replaces any blob its decoder accepts, and passes
//! every other blob through unchanged. A mount that shows the content of
//! LFS files must draw the line where git-lfs draws it, or it shows
//! pointer text where a plain checkout has the content (or the reverse).
//! [`LfsPointer::recognize`] is that line: a transcription of git-lfs's
//! decoder (`lfs/pointer.go`, `DecodeFrom` and `decodeKV`), compared with
//! `git lfs smudge` of the installed git-lfs on fixed and generated inputs
//! in `tests/lfs.rs` (3.8.1 when the verdicts in this file were recorded).
//!
//! The decoder's rules, as observed:
//!
//! - Only the first [`LFS_POINTER_SIZE_CUTOFF`] bytes of a blob are looked
//!   at. A longer blob whose first 1,024 bytes decode is a pointer, and
//!   whatever follows is ignored.
//! - White space around those bytes is dropped first: the ASCII space,
//!   tab, line feed, vertical tab, form feed and carriage return, and the
//!   Unicode spaces in their UTF-8 encoding.
//! - Lines end in `\n`; one `\r` before it is dropped; empty lines are
//!   skipped. Every other line is a key, one space, and a value.
//! - The keys `version`, `oid` and `size` must appear once each, in that
//!   order, and nothing may follow `size`. Between them, lines whose key
//!   starts like `ext-<digit>-<word>` are extensions.
//! - `version` is one of three URLs ([`LFS_VERSION_URLS`]); `oid` is
//!   `sha256:` and 64 lowercase hex digits; `size` is what Go's
//!   `strconv.ParseInt` reads as a non-negative 64-bit number, so a sign
//!   and leading zeros are allowed.
//!
//! A blob the decoder refuses, for whatever reason, is an ordinary blob.
//!
//! What the smudge filter does with a blob the decoder accepts: for size 0
//! it writes an empty file and is done, whatever object and whatever
//! extensions the pointer names; otherwise it writes the object, through
//! the extension programs if the pointer has extension lines.

use crate::id::Sha256;

/// The line every canonical pointer starts with, including its newline.
pub const LFS_VERSION_LINE: &[u8] = b"version https://git-lfs.github.com/spec/v1\n";

/// The version values git-lfs's decoder accepts: the alpha and
/// pre-release spellings, and the one it writes.
pub const LFS_VERSION_URLS: [&[u8]; 3] = [
    b"http://git-media.io/v/2",
    b"https://hawser.github.com/spec/v1",
    b"https://git-lfs.github.com/spec/v1",
];

/// How many bytes of a blob git-lfs reads to decide whether it is a
/// pointer. [`LfsPointer::recognize`] needs no more than this prefix.
pub const LFS_POINTER_SIZE_CUTOFF: usize = 1024;

/// Length of the shortest blob git-lfs decodes as a pointer: the shortest
/// version URL, an oid line and `size 0`, without a final newline.
pub const LFS_POINTER_MIN_LEN: u64 = 114;

/// Length of the longest canonical pointer (a 19-digit size).
const CANONICAL_MAX_LEN: usize = 144;

/// The largest size a pointer may declare: `st_size` is a signed 64-bit
/// `off_t`, and git-lfs parses the size as a signed 64-bit number.
pub const LFS_MAX_SIZE: u64 = u64::MAX >> 1;

const OID_KEY: &[u8] = b"oid";
const OID_TYPE: &[u8] = b"sha256";
const SIZE_KEY: &[u8] = b"size";
const VERSION_KEY: &[u8] = b"version";
/// The keys of a pointer, in the only order the decoder accepts.
const KEYS: [&[u8]; 3] = [VERSION_KEY, OID_KEY, SIZE_KEY];

/// Why a blob is not a pointer this crate can stand behind.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum LfsPointerError {
    /// Git-lfs's decoder refuses the blob, so its smudge filter passes it
    /// through: an ordinary blob. Only [`LfsPointer::parse`] returns it;
    /// [`LfsPointer::recognize`] says `Ok(None)`.
    #[error("not an LFS pointer")]
    NotAPointer,
    /// Git-lfs decodes the blob and smudges it to the object `pointer`
    /// names, but the blob is not the canonical encoding of that pointer:
    /// an old version URL, CRLF line ends, surrounding white space, a
    /// signed or zero-padded size, or bytes past the first 1,024. Only
    /// [`LfsPointer::parse`] returns it.
    #[error("an LFS pointer that is not in the canonical encoding")]
    NotCanonical {
        /// What the blob decodes to.
        pointer: LfsPointer,
    },
    /// Git-lfs decodes the blob as a pointer with extension lines
    /// (`ext-<n>-<name> ...`) and a size other than 0. Smudging it means
    /// running the extension programs of the local configuration, which
    /// hyperrepo does not do; a plain checkout without them fails on the
    /// file. A pointer of size 0 is never this: git-lfs writes an empty
    /// file for it before it looks at the extensions.
    #[error("LFS pointer uses extensions, which are not supported")]
    Extension,
}

/// What a git-lfs pointer says: which content, and how long it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct LfsPointer {
    /// SHA-256 of the content.
    pub sha256: Sha256,
    /// Size of the content in bytes.
    pub size: u64,
}

impl LfsPointer {
    /// True if a blob of `blob_len` bytes can be a pointer for git-lfs.
    /// A caller that looks for pointers need not read a shorter blob.
    /// There is no upper bound: git-lfs decodes the first
    /// [`LFS_POINTER_SIZE_CUTOFF`] bytes of a blob of any length.
    #[must_use]
    pub const fn possible_at_len(blob_len: u64) -> bool {
        blob_len >= LFS_POINTER_MIN_LEN
    }

    /// What git-lfs's smudge filter does with a blob, given the blob or
    /// at least its first [`LFS_POINTER_SIZE_CUTOFF`] bytes:
    ///
    /// - `Ok(Some(pointer))`: it writes the object `pointer` names (an
    ///   empty file, without looking for any object or at any extension
    ///   line, when the size is 0);
    /// - `Ok(None)`: it passes the blob through, an ordinary blob;
    /// - `Err(LfsPointerError::Extension)`: it would run extensions (the
    ///   size is not 0 and the pointer has extension lines).
    ///
    /// This is the test to apply to a blob at a path whose attributes say
    /// `filter=lfs`. Does not allocate.
    pub fn recognize(blob: &[u8]) -> Result<Option<LfsPointer>, LfsPointerError> {
        let prefix = blob.get(..LFS_POINTER_SIZE_CUTOFF).unwrap_or(blob);
        match decode(trim_space(prefix)) {
            None => Ok(None),
            // Size 0 is an empty file before git-lfs looks at extensions.
            Some(Decoded { extensions: true, pointer }) if pointer.size != 0 => {
                Err(LfsPointerError::Extension)
            }
            Some(Decoded { pointer, .. }) => Ok(Some(pointer)),
        }
    }

    /// Parses the canonical encoding and nothing else: `parse(data)`
    /// succeeds if and only if `data` equals [`LfsPointer::encode`] of the
    /// result. This is what `git lfs clean` writes.
    ///
    /// The error says what git-lfs does with the blob instead; see
    /// [`LfsPointerError`]. Does not allocate.
    pub fn parse(data: &[u8]) -> Result<LfsPointer, LfsPointerError> {
        let pointer = LfsPointer::recognize(data)?.ok_or(LfsPointerError::NotAPointer)?;
        if pointer.is_encoded_as(data) {
            Ok(pointer)
        } else {
            Err(LfsPointerError::NotCanonical { pointer })
        }
    }

    /// True if `data` is exactly [`LfsPointer::encode`] of this pointer,
    /// compared piece by piece so that nothing is allocated.
    fn is_encoded_as(&self, data: &[u8]) -> bool {
        let mut digits = [0u8; 20];
        let hex = self.sha256.to_hex();
        let pieces: [&[u8]; 6] = [
            LFS_VERSION_LINE,
            b"oid sha256:",
            &hex,
            b"\nsize ",
            decimal(self.size, &mut digits),
            b"\n",
        ];
        let mut rest = data;
        for piece in pieces {
            match rest.strip_prefix(piece) {
                Some(after) => rest = after,
                None => return false,
            }
        }
        rest.is_empty()
    }

    /// The one valid encoding of this pointer: the exact bytes of the blob
    /// `git lfs clean` stores.
    ///
    /// `size` should not exceed [`LFS_MAX_SIZE`]; the encoding of a larger
    /// size is not accepted by [`LfsPointer::parse`].
    #[must_use]
    pub fn encode(&self) -> Vec<u8> {
        let mut digits = [0u8; 20];
        let mut out = Vec::with_capacity(CANONICAL_MAX_LEN);
        out.extend_from_slice(LFS_VERSION_LINE);
        out.extend_from_slice(b"oid sha256:");
        out.extend_from_slice(&self.sha256.to_hex());
        out.extend_from_slice(b"\nsize ");
        out.extend_from_slice(decimal(self.size, &mut digits));
        out.push(b'\n');
        out
    }
}

/// `value` in decimal, written into the end of `buf`.
fn decimal(mut value: u64, buf: &mut [u8; 20]) -> &[u8] {
    let mut at = buf.len();
    loop {
        at -= 1;
        // A remainder of a division by ten fits a byte.
        buf[at] = b'0' + u8::try_from(value % 10).unwrap_or(0);
        value /= 10;
        if value == 0 {
            break;
        }
    }
    &buf[at..]
}

/// The UTF-8 encodings of the white space Go's `unicode.IsSpace` knows
/// beyond ASCII: U+0085, U+00A0, U+1680, U+2000 to U+200A, U+2028,
/// U+2029, U+202F, U+205F and U+3000.
fn wide_space_len(bytes: &[u8], at_end: bool) -> Option<usize> {
    let two = |pair: &[u8]| matches!(pair, [0xc2, 0x85 | 0xa0]);
    let three = |triple: &[u8]| {
        matches!(
            triple,
            [0xe1, 0x9a, 0x80]
                | [0xe2, 0x80, 0x80..=0x8a | 0xa8 | 0xa9 | 0xaf]
                | [0xe2, 0x81, 0x9f]
                | [0xe3, 0x80, 0x80]
        )
    };
    let take = |len: usize| {
        if at_end {
            bytes.len().checked_sub(len).and_then(|from| bytes.get(from..))
        } else {
            bytes.get(..len)
        }
    };
    if take(2).is_some_and(two) {
        Some(2)
    } else if take(3).is_some_and(three) {
        Some(3)
    } else {
        None
    }
}

/// Go's `bytes.TrimSpace`: drops white space, as Unicode defines it, from
/// both ends. A byte that is not part of a well-formed space stops it.
fn trim_space(mut bytes: &[u8]) -> &[u8] {
    const ASCII_SPACE: &[u8] = b"\t\n\x0b\x0c\r ";
    loop {
        match bytes {
            [first, rest @ ..] if ASCII_SPACE.contains(first) => bytes = rest,
            _ => match wide_space_len(bytes, false) {
                Some(len) => bytes = &bytes[len..],
                None => break,
            },
        }
    }
    loop {
        match bytes {
            [rest @ .., last] if ASCII_SPACE.contains(last) => bytes = rest,
            _ => match wide_space_len(bytes, true) {
                Some(len) => bytes = &bytes[..bytes.len() - len],
                None => break,
            },
        }
    }
    bytes
}

/// What git-lfs's decoder makes of a blob it accepts.
struct Decoded {
    pointer: LfsPointer,
    /// True if the pointer has at least one extension line.
    extensions: bool,
}

/// `sha256:` and 64 lowercase hex digits, the value of an `oid` line and
/// of every extension line.
fn parse_oid_value(value: &[u8]) -> Option<Sha256> {
    let colon = value.iter().position(|&b| b == b':')?;
    let (kind, hex) = (&value[..colon], &value[colon + 1..]);
    if kind != OID_TYPE || hex.len() != Sha256::HEX_LEN {
        return None;
    }
    // `from_hex` also takes upper case, which git-lfs does not.
    if hex.iter().any(u8::is_ascii_uppercase) {
        return None;
    }
    Sha256::from_hex(hex).ok()
}

/// Go's `strconv.ParseInt(value, 10, 64)`, accepted when not negative:
/// an optional sign, then decimal digits only, within a signed 64-bit
/// number. `-0` is zero.
fn parse_size_value(value: &[u8]) -> Option<u64> {
    let (negative, digits) = match value {
        [b'-', rest @ ..] => (true, rest),
        [b'+', rest @ ..] => (false, rest),
        _ => (false, value),
    };
    if digits.is_empty() {
        return None;
    }
    let mut size = 0u64;
    for &digit in digits {
        if !digit.is_ascii_digit() {
            return None;
        }
        size = size.checked_mul(10)?.checked_add(u64::from(digit - b'0'))?;
        if size > LFS_MAX_SIZE {
            // A negative number of this size is out of range too, or
            // negative: refused either way.
            return None;
        }
    }
    (!negative || size == 0).then_some(size)
}

/// True if `key` starts like an extension key: `ext-`, one digit, `-`,
/// and at least one letter, digit or underscore (the unanchored regular
/// expression `\Aext-\d{1}-\w+` of git-lfs).
fn extension_priority(key: &[u8]) -> Option<usize> {
    match key {
        [b'e', b'x', b't', b'-', digit @ b'0'..=b'9', b'-', word, ..]
            if word.is_ascii_alphanumeric() || *word == b'_' =>
        {
            Some(usize::from(digit - b'0'))
        }
        _ => None,
    }
}

/// The decoder, on bytes already cut to the prefix and trimmed. `None`
/// for anything it refuses.
fn decode(data: &[u8]) -> Option<Decoded> {
    let mut values: [Option<&[u8]>; 3] = [None; 3];
    let mut line_no = 0;
    // Extensions by priority digit: the key that claimed the digit and
    // whether its value (the last one given for that key) is valid. Two
    // keys with one digit, or an invalid value, make git-lfs refuse.
    let mut extensions: [Option<(&[u8], bool)>; 10] = [None; 10];
    let mut any_extension = false;
    for line in data.split(|&b| b == b'\n') {
        let line = line.strip_suffix(b"\r").unwrap_or(line);
        if line.is_empty() {
            continue;
        }
        let space = line.iter().position(|&b| b == b' ')?;
        let (key, value) = (&line[..space], &line[space + 1..]);
        // A line after `size`, extension or not, is one too many.
        let expected = KEYS.get(line_no)?;
        if key == *expected {
            values[line_no] = Some(value);
            line_no += 1;
            continue;
        }
        let priority = extension_priority(key)?;
        let valid = parse_oid_value(value).is_some();
        let slot = &mut extensions[priority];
        match slot {
            Some((holder, holder_valid)) if *holder == key => *holder_valid = valid,
            Some(_) => return None,
            None => *slot = Some((key, valid)),
        }
        any_extension = true;
    }
    let [Some(version), Some(oid), Some(size)] = values else { return None };
    if !LFS_VERSION_URLS.contains(&version) {
        return None;
    }
    let sha256 = parse_oid_value(oid)?;
    let size = parse_size_value(size)?;
    if extensions.iter().flatten().any(|(_, valid)| !valid) {
        return None;
    }
    Some(Decoded { pointer: LfsPointer { sha256, size }, extensions: any_extension })
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::{any_sha256, config};

    /// The output of `git lfs pointer --file=f.bin` from git-lfs 3.7.1,
    /// where `f.bin` holds the 13 bytes `some content\n`.
    const REAL_POINTER: &[u8] = b"version https://git-lfs.github.com/spec/v1\n\
        oid sha256:1c87b6727f523662df714f06a94ea27fa4d9050c38f4f7712bd4663ffbfdfa01\n\
        size 13\n";

    /// The example pointer from the git-lfs specification (`docs/spec.md`).
    const SPEC_POINTER: &[u8] = b"version https://git-lfs.github.com/spec/v1\n\
        oid sha256:4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393\n\
        size 12345\n";

    fn sha(hex: &str) -> Sha256 {
        hex.parse().unwrap()
    }

    fn real() -> LfsPointer {
        LfsPointer {
            sha256: sha("1c87b6727f523662df714f06a94ea27fa4d9050c38f4f7712bd4663ffbfdfa01"),
            size: 13,
        }
    }

    #[test]
    fn real_pointers_parse() {
        assert_eq!(LfsPointer::parse(REAL_POINTER), Ok(real()));
        assert_eq!(LfsPointer::recognize(REAL_POINTER), Ok(Some(real())));
        assert_eq!(real().encode(), REAL_POINTER);
        assert_eq!(REAL_POINTER.len(), 127);

        let spec = LfsPointer::parse(SPEC_POINTER).unwrap();
        assert_eq!(
            spec,
            LfsPointer {
                sha256: sha("4d7a214614ab2935c943f9e0ff69d22eadbb8f32b1258daaa5e2ca24d17e2393"),
                size: 12345,
            }
        );
        assert_eq!(spec.encode(), SPEC_POINTER);
    }

    #[test]
    fn length_bounds() {
        let sha256 = Sha256::from_bytes([0xab; 32]);
        let shortest = LfsPointer { sha256, size: 0 }.encode();
        let longest = LfsPointer { sha256, size: LFS_MAX_SIZE }.encode();
        assert_eq!(shortest.len(), 126);
        assert_eq!(longest.len(), CANONICAL_MAX_LEN);
        assert_eq!(LfsPointer::parse(&shortest).unwrap().size, 0);
        assert_eq!(LfsPointer::parse(&longest).unwrap().size, LFS_MAX_SIZE);
        assert_eq!(LFS_MAX_SIZE, 9_223_372_036_854_775_807);

        // The shortest blob git-lfs decodes: the alpha version URL and no
        // final newline. One byte less cannot be a pointer.
        let minimal = format!("version http://git-media.io/v/2\noid sha256:{sha256}\nsize 0");
        assert_eq!(minimal.len() as u64, LFS_POINTER_MIN_LEN);
        assert_eq!(
            LfsPointer::recognize(minimal.as_bytes()),
            Ok(Some(LfsPointer { sha256, size: 0 }))
        );
        assert!(LfsPointer::possible_at_len(LFS_POINTER_MIN_LEN));
        assert!(!LfsPointer::possible_at_len(LFS_POINTER_MIN_LEN - 1));
        assert!(LfsPointer::possible_at_len(u64::MAX));
    }

    /// Replaces the first occurrence of `from` in the real pointer.
    fn edited(from: &str, to: &str) -> Vec<u8> {
        let text = std::str::from_utf8(REAL_POINTER).unwrap();
        assert!(text.contains(from), "{from:?} not in the fixture");
        text.replacen(from, to, 1).into_bytes()
    }

    /// What `git lfs smudge` of git-lfs 3.8.1 did with each encoding, as
    /// recorded on 2026-11-19 (`tests/lfs.rs` repeats the comparison with
    /// the installed git-lfs): `true` if it wrote the object, `false` if
    /// it passed the blob through. The first thirteen rows are the review
    /// that found the old classification wrong.
    #[test]
    fn encodings_are_classified_as_git_lfs_smudges_them() {
        let cases: Vec<(&str, Vec<u8>, bool)> = vec![
            ("canonical", REAL_POINTER.to_vec(), true),
            ("hawser version url", edited("git-lfs.github.com", "hawser.github.com"), true),
            (
                "git-media version url",
                edited("https://git-lfs.github.com/spec/v1", "http://git-media.io/v/2"),
                true,
            ),
            (
                "CRLF line ends",
                REAL_POINTER
                    .to_vec()
                    .iter()
                    .flat_map(|&b| if b == b'\n' { vec![b'\r', b'\n'] } else { vec![b] })
                    .collect(),
                true,
            ),
            ("no final newline", edited("size 13\n", "size 13"), true),
            ("trailing blank line", edited("size 13\n", "size 13\n\n"), true),
            ("leading space", edited("version ", " version "), true),
            ("leading newline", edited("version ", "\nversion "), true),
            ("size with leading zero", edited("size 13", "size 013"), true),
            ("size with plus sign", edited("size 13", "size +13"), true),
            ("keys reordered", edited("oid sha256:", "size 13\noid sha256:"), false),
            ("upper-case hex", edited("oid sha256:1c87", "oid sha256:1C87"), false),
            ("not a pointer", b"just some text\n".to_vec(), false),
            // Probes made for the repair.
            ("blank lines inside", edited("oid sha256:", "\n\r\noid sha256:"), true),
            ("size then space", edited("size 13\n", "size 13 \n"), true),
            ("size then tab", edited("size 13\n", "size 13\t\n"), true),
            ("two CRs at the end", edited("size 13\n", "size 13\r\r\n"), true),
            ("CR alone at the end", edited("size 13\n", "size 13\r"), true),
            ("vertical tab and form feed first", edited("version ", "\x0b\x0cversion "), true),
            (
                "no-break space first, em space last",
                [b"\xc2\xa0", REAL_POINTER, b"\xe2\x80\x83"].concat(),
                true,
            ),
            ("next line (U+0085) last", [REAL_POINTER, b"\xc2\x85"].concat(), true),
            (
                "ogham, line separator, ideographic, math and narrow spaces last",
                [REAL_POINTER, b"\xe1\x9a\x80\xe2\x80\xa8\xe3\x80\x80\xe2\x81\x9f\xe2\x80\xaf"]
                    .concat(),
                true,
            ),
            ("many leading zeros", edited("size 13", "size 000000000000000000000000000013"), true),
            ("byte 0x85 alone last", [REAL_POINTER, b"\x85"].concat(), false),
            ("NUL last", [REAL_POINTER, b"\0"].concat(), false),
            ("zero width space last", [REAL_POINTER, b"\xe2\x80\x8b"].concat(), false),
            (
                "CR as the only line end",
                REAL_POINTER.iter().map(|&b| if b == b'\n' { b'\r' } else { b }).collect(),
                false,
            ),
            ("oid with one digit too many", edited("fa01\n", "fa011\n"), false),
            ("oid then space", edited("fa01\n", "fa01 \n"), false),
            ("oid then two CRs", edited("fa01\n", "fa01\r\r\n"), false),
            ("two spaces after oid", edited("oid sha256:", "oid  sha256:"), false),
            ("two spaces after version", edited("version ", "version  "), false),
            ("version then space", edited("v1\n", "v1 \n"), false),
            ("spec v2", edited("spec/v1", "spec/v2"), false),
            ("no size line", edited("size 13\n", ""), false),
            ("size twice", edited("size 13\n", "size 13\nsize 13\n"), false),
            ("two spaces after size", edited("size 13", "size  13"), false),
            ("size with underscore", edited("size 13", "size 1_3"), false),
            ("size in hex", edited("size 13", "size 0xd"), false),
            ("size 2^63", edited("size 13", "size 9223372036854775808"), false),
            ("a line without a space after size", edited("size 13\n", "size 13\nfoo\n"), false),
            (
                "extension after size",
                edited(
                    "size 13\n",
                    "size 13\next-0-foo sha256:1c87b6727f523662df714f06a94ea27fa4d9050c38f4f7712bd4663ffbfdfa01\n",
                ),
                false,
            ),
            (
                "two extensions with one priority",
                edited(
                    "oid sha256:",
                    "ext-0-foo sha256:1c87b6727f523662df714f06a94ea27fa4d9050c38f4f7712bd4663ffbfdfa01\next-0-bar sha256:1c87b6727f523662df714f06a94ea27fa4d9050c38f4f7712bd4663ffbfdfa01\noid sha256:",
                ),
                false,
            ),
            (
                "extension with a sha1 oid",
                edited(
                    "oid sha256:",
                    "ext-0-foo sha1:1c87b6727f523662df714f06a94ea27fa4d9050c38f4f7712bd4663ffbfdfa01\noid sha256:",
                ),
                false,
            ),
            (
                "extension with a two-digit priority",
                edited(
                    "oid sha256:",
                    "ext-10-foo sha256:1c87b6727f523662df714f06a94ea27fa4d9050c38f4f7712bd4663ffbfdfa01\noid sha256:",
                ),
                false,
            ),
        ];
        for (label, text, smudged) in &cases {
            let recognized = LfsPointer::recognize(text);
            let parsed = LfsPointer::parse(text);
            if *smudged {
                assert_eq!(recognized, Ok(Some(real())), "{label}");
                if text == REAL_POINTER {
                    assert_eq!(parsed, Ok(real()), "{label}");
                } else {
                    assert_eq!(
                        parsed,
                        Err(LfsPointerError::NotCanonical { pointer: real() }),
                        "{label}"
                    );
                }
            } else {
                assert_eq!(recognized, Ok(None), "{label}");
                assert_eq!(parsed, Err(LfsPointerError::NotAPointer), "{label}");
            }
        }
    }

    /// Git-lfs reads 1,024 bytes of a blob and decodes those, whatever the
    /// blob's length (recorded with git-lfs 3.8.1: the first, third and
    /// fourth blob are smudged, the others passed through).
    #[test]
    fn only_the_first_1024_bytes_count() {
        let padded = |pad: u8, len: usize, tail: &[u8]| {
            let mut blob = REAL_POINTER.to_vec();
            blob.resize(len, pad);
            blob.extend_from_slice(tail);
            blob
        };
        let smudged = [
            padded(b' ', LFS_POINTER_SIZE_CUTOFF, b"JUNK after the cutoff\n"),
            padded(b'\n', 3127, b""),
            {
                // The pointer ends exactly at the cutoff.
                let mut blob = vec![b'\n'; LFS_POINTER_SIZE_CUTOFF - REAL_POINTER.len()];
                blob.extend_from_slice(REAL_POINTER);
                blob.extend_from_slice(b"junk beyond the cutoff");
                blob
            },
        ];
        for blob in &smudged {
            assert_eq!(LfsPointer::recognize(blob), Ok(Some(real())));
            assert_eq!(LfsPointer::recognize(&blob[..LFS_POINTER_SIZE_CUTOFF]), Ok(Some(real())));
            assert_eq!(
                LfsPointer::parse(blob),
                Err(LfsPointerError::NotCanonical { pointer: real() })
            );
        }
        let passed_through = [
            // One junk byte inside the first 1,024.
            padded(b' ', LFS_POINTER_SIZE_CUTOFF - 1, b"XJUNK\n"),
            {
                // The cutoff falls inside the size line.
                let mut blob = vec![b'\n'; LFS_POINTER_SIZE_CUTOFF - REAL_POINTER.len() + 3];
                blob.extend_from_slice(REAL_POINTER);
                blob
            },
        ];
        for blob in &passed_through {
            assert_eq!(LfsPointer::recognize(blob), Ok(None));
            assert_eq!(LfsPointer::parse(blob), Err(LfsPointerError::NotAPointer));
        }
    }

    /// Sizes git-lfs reads with `strconv.ParseInt`: `-0` is an empty file
    /// (recorded with git-lfs 3.8.1: zero bytes written, no object looked
    /// for), any other negative number is refused.
    #[test]
    fn sizes() {
        let with_size = |text: &str| edited("size 13", &format!("size {text}"));
        for (text, size) in [
            ("0", 0),
            ("-0", 0),
            ("+0", 0),
            ("-000", 0),
            ("+13", 13),
            ("0013", 13),
            ("9223372036854775807", LFS_MAX_SIZE),
            ("+09223372036854775807", LFS_MAX_SIZE),
        ] {
            let pointer = LfsPointer { size, ..real() };
            assert_eq!(LfsPointer::recognize(&with_size(text)), Ok(Some(pointer)), "{text:?}");
        }
        for text in [
            "",
            "-",
            "+",
            "-1",
            "-13",
            "--0",
            "+-0",
            "1e3",
            "13.0",
            " 13",
            "0x10",
            "1_0",
            "9223372036854775808",
            "-9223372036854775808",
            "18446744073709551616",
            "99999999999999999999999999",
        ] {
            assert_eq!(LfsPointer::recognize(&with_size(text)), Ok(None), "{text:?}");
        }
        assert_eq!(parse_size_value(b"7"), Some(7));
        assert_eq!(parse_size_value(b""), None);
    }

    #[test]
    fn ordinary_blobs_are_not_pointers() {
        for blob in [
            &b""[..],
            b"hello\n",
            b"version https://git-lfs.github.com/spec/v1",
            LFS_VERSION_LINE,
            b"   \n\t ",
            &edited("version ", "Version "),
            &edited("version ", "\u{feff}version "),
            &edited("oid sha256:", "oid sha1:"),
            &edited("oid sha256:", "OID sha256:"),
            &edited("oid sha256:", "oid sha256: "),
            &edited("oid sha256:1c87", "oid sha256:1g87"),
            &edited("fa01\n", "fa0\n"),
            &edited("fa01\n", "fa01"),
            &edited("size 13\n", "Size 13\n"),
            &edited("size 13\n", "sizes 13\n"),
            &edited("size 13\n", "size 13\nx"),
            &edited("size 13\n", "size 13\nzzz 1\n"),
        ] {
            assert_eq!(
                LfsPointer::recognize(blob),
                Ok(None),
                "{:?}",
                String::from_utf8_lossy(blob)
            );
            assert_eq!(LfsPointer::parse(blob), Err(LfsPointerError::NotAPointer));
        }
    }

    /// Recorded with git-lfs 3.8.1: each of these (all of size 13) makes
    /// the smudge filter fail with "extension ... is not configured".
    #[test]
    fn extensions_are_refused() {
        let ext = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n";
        for text in [
            // The extension example from the git-lfs specification.
            edited("oid sha256:", &format!("ext-0-foo {ext}oid sha256:")),
            // Before the version line, and with a name the key pattern
            // matches only as a prefix.
            edited("version ", &format!("ext-0-foo {ext}version ")),
            edited("oid sha256:", &format!("ext-0-a.b {ext}oid sha256:")),
            // One key twice is one extension; the last value counts.
            edited("oid sha256:", &format!("ext-0-foo sha256:bad\next-0-foo {ext}oid sha256:")),
            edited("oid sha256:", &format!("ext-0-foo {ext}ext-1-bar {ext}oid sha256:")),
        ] {
            assert_eq!(LfsPointer::recognize(&text), Err(LfsPointerError::Extension));
            assert_eq!(LfsPointer::parse(&text), Err(LfsPointerError::Extension));
        }
        // An extension whose last value is bad makes the decoder refuse.
        let bad_last =
            edited("oid sha256:", &format!("ext-0-foo {ext}ext-0-foo sha256:bad\noid sha256:"));
        assert_eq!(LfsPointer::recognize(&bad_last), Ok(None));
    }

    /// Recorded with git-lfs 3.8.1 (`tests/lfs.rs` repeats it with the
    /// installed git-lfs): a pointer of size 0 is smudged to an empty
    /// file, exit status 0, also when it has extension lines. Git-lfs
    /// returns for size 0 before it looks at the extensions.
    #[test]
    fn an_extension_pointer_of_size_zero_is_an_empty_file() {
        let ext = "sha256:bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb\n";
        let empty = LfsPointer { size: 0, ..real() };
        for size in ["0", "-0", "+0", "000"] {
            for extensions in
                [format!("ext-0-foo {ext}"), format!("ext-0-foo {ext}ext-1-bar {ext}")]
            {
                let text =
                    String::from_utf8(edited("oid sha256:", &format!("{extensions}oid sha256:")))
                        .unwrap()
                        .replacen("size 13", &format!("size {size}"), 1);
                assert_eq!(LfsPointer::recognize(text.as_bytes()), Ok(Some(empty)), "{text:?}");
            }
        }
    }

    #[test]
    fn white_space_is_trimmed_as_go_does() {
        assert_eq!(trim_space(b" \t\r\n\x0b\x0cx y\n \r"), b"x y");
        assert_eq!(trim_space(b"\xc2\xa0\xe2\x80\x8ax\xe3\x80\x80\xc2\x85"), b"x");
        assert_eq!(trim_space(b""), b"");
        assert_eq!(trim_space(b" \n "), b"");
        // Not spaces: a lone continuation byte, U+200B, U+FEFF, U+001F,
        // and a space code point in an overlong encoding.
        for kept in [&b"\x85"[..], b"\xa0", b"\xe2\x80\x8b", b"\xef\xbb\xbf", b"\x1f", b"\xc0\xa0"]
        {
            assert_eq!(trim_space(kept), kept);
            assert_eq!(trim_space(&[b" ", kept, b" "].concat()), kept);
        }
    }

    fn any_pointer() -> impl Strategy<Value = LfsPointer> {
        let size = prop_oneof![0u64..100_000, 0..=LFS_MAX_SIZE];
        (any_sha256(), size).prop_map(|(sha256, size)| LfsPointer { sha256, size })
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn encode_then_parse_is_identity(pointer in any_pointer()) {
            let text = pointer.encode();
            prop_assert!((126..=CANONICAL_MAX_LEN).contains(&text.len()));
            prop_assert_eq!(LfsPointer::parse(&text), Ok(pointer));
            prop_assert_eq!(LfsPointer::recognize(&text), Ok(Some(pointer)));
            // The slow, obvious rendering of the same pointer.
            let reference = format!(
                "version https://git-lfs.github.com/spec/v1\noid sha256:{}\nsize {}\n",
                pointer.sha256, pointer.size
            );
            prop_assert_eq!(text, reference.into_bytes());
        }

        /// "Exactly one valid encoding": whatever one edit does to a
        /// canonical pointer, the result parses only if it is itself the
        /// canonical encoding of what it parses to, and `parse` agrees
        /// with `recognize` on what the blob is.
        #[test]
        fn only_the_canonical_encoding_parses(
            pointer in any_pointer(),
            at in any::<proptest::sample::Index>(),
            byte in prop_oneof![
                any::<u8>(),
                proptest::sample::select(b"0123456789abcdefABCDEF \n\r:+-".to_vec()),
            ],
            edit in 0u8..3,
        ) {
            let mut text = pointer.encode();
            let at = at.index(text.len());
            match edit {
                0 => text[at] = byte,
                1 => text.insert(at, byte),
                _ => {
                    text.remove(at);
                }
            }
            match (LfsPointer::parse(&text), LfsPointer::recognize(&text)) {
                (Ok(parsed), recognized) => {
                    prop_assert_eq!(parsed.encode(), text);
                    prop_assert_eq!(recognized, Ok(Some(parsed)));
                }
                (Err(LfsPointerError::NotCanonical { pointer }), recognized) => {
                    prop_assert_ne!(pointer.encode(), text);
                    prop_assert_eq!(recognized, Ok(Some(pointer)));
                }
                (Err(LfsPointerError::NotAPointer), recognized) => {
                    prop_assert_eq!(recognized, Ok(None));
                }
                (Err(LfsPointerError::Extension), recognized) => {
                    prop_assert_eq!(recognized, Err(LfsPointerError::Extension));
                }
            }
        }

        /// Arbitrary bytes never parse unless they are a canonical encoding.
        #[test]
        fn arbitrary_bytes(data in proptest::collection::vec(any::<u8>(), 0..200)) {
            if let Ok(parsed) = LfsPointer::parse(&data) {
                prop_assert_eq!(parsed.encode(), data);
            }
        }

        /// A pointer cut short is no pointer, except where the cut only
        /// removes the final newline or shortens the size to another
        /// number; and a byte added at the end never gives a canonical one.
        #[test]
        fn prefixes_and_extensions_are_not_canonical(pointer in any_pointer(), cut in 0usize..144, extra in any::<u8>()) {
            let text = pointer.encode();
            let cut = cut % text.len();
            prop_assert!(LfsPointer::parse(&text[..cut]).is_err());
            let size_at = text.len() - 1 - pointer.size.to_string().len();
            if cut <= size_at {
                prop_assert_eq!(LfsPointer::recognize(&text[..cut]), Ok(None));
            }
            let mut longer = text;
            longer.push(extra);
            prop_assert!(LfsPointer::parse(&longer).is_err());
        }

        /// The trim is Go's: compared with a model that decodes UTF-8 and
        /// asks for the code points `unicode.IsSpace` lists.
        #[test]
        fn trim_matches_a_code_point_model(
            lead in proptest::collection::vec(any_space_or_not(), 0..4),
            body in proptest::collection::vec(any::<u8>(), 0..6),
            tail in proptest::collection::vec(any_space_or_not(), 0..4),
        ) {
            let data: Vec<u8> = lead.concat().into_iter().chain(body).chain(tail.concat()).collect();
            prop_assert_eq!(trim_space(&data), model_trim(&data));
        }
    }

    fn any_space_or_not() -> impl Strategy<Value = Vec<u8>> {
        let chars = "\t\n\u{b}\u{c}\r \u{85}\u{a0}\u{1680}\u{2000}\u{2005}\u{200a}\u{200b}\u{2028}\u{2029}\u{202f}\u{205f}\u{3000}\u{feff}x";
        proptest::sample::select(
            chars.chars().map(|c| c.to_string().into_bytes()).collect::<Vec<_>>(),
        )
    }

    /// `unicode.IsSpace` of Go, by code point.
    fn go_is_space(c: char) -> bool {
        matches!(
            c,
            '\t' | '\n'
                | '\u{b}'
                | '\u{c}'
                | '\r'
                | ' '
                | '\u{85}'
                | '\u{a0}'
                | '\u{1680}'
                | '\u{2000}'
                ..='\u{200a}' | '\u{2028}' | '\u{2029}' | '\u{202f}' | '\u{205f}' | '\u{3000}'
        )
    }

    /// Trims by decoding one well-formed character at a time from each
    /// end, as Go's `TrimFunc` does; a malformed byte is not a space.
    fn model_trim(mut data: &[u8]) -> &[u8] {
        'front: loop {
            for len in 1..=4.min(data.len()) {
                if let Ok(text) = std::str::from_utf8(&data[..len]) {
                    if text.chars().all(go_is_space) {
                        data = &data[len..];
                        continue 'front;
                    }
                    break 'front;
                }
            }
            break;
        }
        'back: loop {
            for len in 1..=4.min(data.len()) {
                if let Ok(text) = std::str::from_utf8(&data[data.len() - len..]) {
                    if text.chars().count() == 1 && text.chars().all(go_is_space) {
                        data = &data[..data.len() - len];
                        continue 'back;
                    }
                    if text.chars().count() == 1 {
                        break 'back;
                    }
                }
            }
            break;
        }
        data
    }
}
