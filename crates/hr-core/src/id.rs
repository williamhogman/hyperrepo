//! Object ids: the 20-byte git SHA-1 [`Oid`] and the 32-byte [`Sha256`] of
//! LFS content.
//!
//! Both are plain byte arrays with `repr(transparent)`. Their `Ord` is the
//! byte order of the raw id, which is also the order of the lowercase hex
//! form, so a table of raw ids sorted by bytes can be searched with
//! [`Oid::as_bytes`] and no conversion.

use std::fmt;
use std::str::FromStr;

/// Why bytes or text could not become an id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    /// The input has the wrong length for this id type.
    #[error("id needs {expected} bytes, got {actual}")]
    Length {
        /// Bytes (or hex digits, for hex input) the id type needs.
        expected: usize,
        /// Bytes (or hex digits) that were given.
        actual: usize,
    },
    /// The input holds a byte that is not a hex digit.
    #[error("invalid hex digit {byte:#04x} at offset {offset}")]
    HexDigit {
        /// Offset of the first offending byte.
        offset: usize,
        /// The offending byte.
        byte: u8,
    },
}

const HEX_DIGITS: &[u8; 16] = b"0123456789abcdef";

/// Marks a byte that is not a hex digit in [`HEX_VALUES`].
const NOT_HEX: u8 = 0xff;

/// Value of every byte as a hex digit. A table keeps parsing branch-light:
/// ids are parsed in bulk when refs and manifests are read.
const HEX_VALUES: [u8; 256] = {
    let mut table = [NOT_HEX; 256];
    let mut i = 0u8;
    while i < 10 {
        table[(b'0' + i) as usize] = i;
        i += 1;
    }
    let mut i = 0u8;
    while i < 6 {
        table[(b'a' + i) as usize] = 10 + i;
        table[(b'A' + i) as usize] = 10 + i;
        i += 1;
    }
    table
};

/// Decodes `hex` into `out`. `hex` must be exactly twice as long as `out`.
fn decode_hex(hex: &[u8], out: &mut [u8]) -> Result<(), IdError> {
    if hex.len() != out.len() * 2 {
        return Err(IdError::Length { expected: out.len() * 2, actual: hex.len() });
    }
    for (i, (pair, byte)) in hex.as_chunks::<2>().0.iter().zip(out.iter_mut()).enumerate() {
        let hi = HEX_VALUES[usize::from(pair[0])];
        let lo = HEX_VALUES[usize::from(pair[1])];
        if hi == NOT_HEX {
            return Err(IdError::HexDigit { offset: i * 2, byte: pair[0] });
        }
        if lo == NOT_HEX {
            return Err(IdError::HexDigit { offset: i * 2 + 1, byte: pair[1] });
        }
        *byte = (hi << 4) | lo;
    }
    Ok(())
}

/// Encodes `bytes` as lowercase hex into `out`, which is twice as long.
fn encode_hex(bytes: &[u8], out: &mut [u8]) {
    for (pair, byte) in out.as_chunks_mut::<2>().0.iter_mut().zip(bytes) {
        pair[0] = HEX_DIGITS[usize::from(byte >> 4)];
        pair[1] = HEX_DIGITS[usize::from(byte & 0x0f)];
    }
}

macro_rules! define_id {
    ($(#[$doc:meta])* $name:ident, $len:literal, $hex_len:literal) => {
        $(#[$doc])*
        #[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
        #[repr(transparent)]
        pub struct $name([u8; $len]);

        impl $name {
            /// Length of the raw id in bytes.
            pub const LEN: usize = $len;
            /// Length of the hex form in bytes.
            pub const HEX_LEN: usize = $hex_len;
            /// The all-zero id. Git uses it to mean "no object".
            pub const ZERO: $name = $name([0; $len]);

            /// Wraps raw id bytes.
            #[must_use]
            pub const fn from_bytes(bytes: [u8; $len]) -> $name {
                $name(bytes)
            }

            /// Copies an id out of a slice, which must have exactly
            /// [`Self::LEN`] bytes.
            pub fn from_slice(bytes: &[u8]) -> Result<$name, IdError> {
                match <[u8; $len]>::try_from(bytes) {
                    Ok(array) => Ok($name(array)),
                    Err(_) => Err(IdError::Length { expected: $len, actual: bytes.len() }),
                }
            }

            /// Parses the hex form: exactly [`Self::HEX_LEN`] hex digits.
            /// Upper and lower case digits are both accepted, as git does;
            /// the formatted form is always lower case.
            pub fn from_hex(hex: &[u8]) -> Result<$name, IdError> {
                let mut bytes = [0u8; $len];
                decode_hex(hex, &mut bytes)?;
                Ok($name(bytes))
            }

            /// The raw id bytes.
            #[must_use]
            pub const fn as_bytes(&self) -> &[u8; $len] {
                &self.0
            }

            /// The lowercase hex form as ASCII bytes, without allocating.
            #[must_use]
            pub fn to_hex(&self) -> [u8; $hex_len] {
                let mut out = [0u8; $hex_len];
                encode_hex(&self.0, &mut out);
                out
            }

            /// True for the all-zero id.
            #[must_use]
            pub fn is_zero(&self) -> bool {
                self.0 == [0; $len]
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                let hex = self.to_hex();
                // Hex digits are ASCII, so this conversion cannot fail.
                f.write_str(std::str::from_utf8(&hex).map_err(|_| fmt::Error)?)
            }
        }

        impl fmt::Debug for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                write!(f, concat!(stringify!($name), "({})"), self)
            }
        }

        impl FromStr for $name {
            type Err = IdError;

            fn from_str(s: &str) -> Result<$name, IdError> {
                $name::from_hex(s.as_bytes())
            }
        }

        impl From<[u8; $len]> for $name {
            fn from(bytes: [u8; $len]) -> $name {
                $name(bytes)
            }
        }

        impl From<$name> for [u8; $len] {
            fn from(id: $name) -> [u8; $len] {
                id.0
            }
        }

        impl AsRef<[u8]> for $name {
            fn as_ref(&self) -> &[u8] {
                &self.0
            }
        }
    };
}

define_id!(
    /// A git object id: the 20-byte SHA-1 of a blob, tree or commit.
    Oid,
    20,
    40
);

define_id!(
    /// The SHA-256 of an LFS object's content, as named by an LFS pointer.
    Sha256,
    32,
    64
);

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::config;

    /// The obvious, slow hex encoder the fast one is checked against.
    fn reference_hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    #[test]
    fn known_ids_round_trip() {
        // The id of the empty blob and of the empty tree in every git repository.
        for hex in
            ["e69de29bb2d1d6434b8b29ae775ad8c2e48c5391", "4b825dc642cb6eb9a060e54bf8d69288fbee4904"]
        {
            let oid: Oid = hex.parse().unwrap();
            assert_eq!(oid.to_string(), hex);
            assert_eq!(&oid.to_hex()[..], hex.as_bytes());
            assert_eq!(format!("{oid:?}"), format!("Oid({hex})"));
        }
        // SHA-256 of the empty input.
        let hex = "e3b0c44298fc1c149afbf4c8996fb92427ae41e4649b934ca495991b7852b855";
        let sha: Sha256 = hex.parse().unwrap();
        assert_eq!(sha.to_string(), hex);
        assert_eq!(sha.as_bytes()[0], 0xe3);
        assert_eq!(format!("{sha:?}"), format!("Sha256({hex})"));
    }

    #[test]
    fn upper_case_is_accepted_and_normalised() {
        let lower = "00aabbccddeeff00112233445566778899abcdef";
        let upper = lower.to_uppercase();
        assert_eq!(Oid::from_hex(upper.as_bytes()).unwrap().to_string(), lower);
    }

    #[test]
    fn wrong_lengths_are_rejected() {
        assert_eq!(Oid::from_hex(b""), Err(IdError::Length { expected: 40, actual: 0 }));
        assert_eq!(Oid::from_hex(&[b'a'; 39]), Err(IdError::Length { expected: 40, actual: 39 }));
        assert_eq!(Oid::from_hex(&[b'a'; 41]), Err(IdError::Length { expected: 40, actual: 41 }));
        assert_eq!(Oid::from_hex(&[b'a'; 64]), Err(IdError::Length { expected: 40, actual: 64 }));
        assert_eq!(
            Sha256::from_hex(&[b'a'; 40]),
            Err(IdError::Length { expected: 64, actual: 40 })
        );
        assert_eq!(Oid::from_slice(&[0; 19]), Err(IdError::Length { expected: 20, actual: 19 }));
        assert_eq!(Sha256::from_slice(&[0; 20]), Err(IdError::Length { expected: 32, actual: 20 }));
    }

    #[test]
    fn bad_digits_report_their_offset() {
        let mut hex = [b'0'; 40];
        hex[7] = b'g';
        assert_eq!(Oid::from_hex(&hex), Err(IdError::HexDigit { offset: 7, byte: b'g' }));
        hex[7] = b'0';
        hex[38] = b' ';
        assert_eq!(Oid::from_hex(&hex), Err(IdError::HexDigit { offset: 38, byte: b' ' }));
    }

    #[test]
    fn zero_id() {
        assert!(Oid::ZERO.is_zero());
        assert_eq!(Oid::ZERO.to_string(), "0".repeat(40));
        assert!(!Oid::from_bytes([1; 20]).is_zero());
        assert_eq!(Oid::LEN * 2, Oid::HEX_LEN);
        assert_eq!(Sha256::LEN * 2, Sha256::HEX_LEN);
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn hex_round_trips(bytes in any::<[u8; 20]>()) {
            let oid = Oid::from_bytes(bytes);
            let hex = oid.to_hex();
            prop_assert_eq!(std::str::from_utf8(&hex).unwrap(), reference_hex(&bytes));
            prop_assert_eq!(Oid::from_hex(&hex).unwrap(), oid);
            prop_assert_eq!(oid.to_string().parse::<Oid>().unwrap(), oid);
            prop_assert_eq!(Oid::from_slice(&bytes).unwrap(), oid);
            prop_assert_eq!(<[u8; 20]>::from(oid), bytes);
            prop_assert_eq!(oid.as_ref(), &bytes[..]);
        }

        #[test]
        fn sha256_hex_round_trips(bytes in any::<[u8; 32]>()) {
            let sha = Sha256::from_bytes(bytes);
            prop_assert_eq!(sha.to_string(), reference_hex(&bytes));
            prop_assert_eq!(Sha256::from_hex(&sha.to_hex()).unwrap(), sha);
        }

        /// Sorted tables of raw ids rely on this: id order, byte order and
        /// hex order are one and the same.
        #[test]
        fn order_is_byte_order_and_hex_order(a in any::<[u8; 20]>(), b in any::<[u8; 20]>()) {
            let (x, y) = (Oid::from_bytes(a), Oid::from_bytes(b));
            prop_assert_eq!(x.cmp(&y), a.cmp(&b));
            prop_assert_eq!(x.cmp(&y), x.to_hex().cmp(&y.to_hex()));
        }

        /// Parsing arbitrary text agrees with a model that checks length
        /// and digits the slow way.
        #[test]
        fn parsing_matches_the_model(text in proptest::collection::vec(any::<u8>(), 0..50)) {
            let model_ok = text.len() == 40 && text.iter().all(u8::is_ascii_hexdigit);
            prop_assert_eq!(Oid::from_hex(&text).is_ok(), model_ok);
        }

        #[test]
        fn one_bad_digit_is_found(bytes in any::<[u8; 20]>(), at in 0usize..40, byte in any::<u8>()) {
            let bad = if byte.is_ascii_hexdigit() { b'g' } else { byte };
            let mut hex = Oid::from_bytes(bytes).to_hex();
            hex[at] = bad;
            prop_assert_eq!(Oid::from_hex(&hex), Err(IdError::HexDigit { offset: at, byte: bad }));
        }
    }
}
