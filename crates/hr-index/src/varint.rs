//! Git's offset varint: the encoding of the "bytes to remove" count in
//! front of every path of an index in format version 4 (`varint.c`).
//!
//! Seven bits per byte, most significant group first, the high bit set on
//! every byte but the last. Each continuation adds one, so every value has
//! exactly one encoding and a decoder need not reject overlong forms.

/// Bytes in the longest encoding of a `usize`.
pub(crate) const MAX_LEN: usize = 10;

/// Encodes `value` into the tail of `buf` and returns the encoded bytes.
pub(crate) fn encode(mut value: usize, buf: &mut [u8; MAX_LEN]) -> &[u8] {
    let mut pos = MAX_LEN - 1;
    buf[pos] = low7(value);
    loop {
        value >>= 7;
        if value == 0 {
            break;
        }
        value -= 1;
        pos -= 1;
        buf[pos] = 0x80 | low7(value);
    }
    &buf[pos..]
}

fn low7(value: usize) -> u8 {
    // The mask leaves seven bits, so the conversion cannot fail.
    u8::try_from(value & 0x7f).unwrap_or(0x7f)
}

/// Decodes one value from the start of `data`. Returns the value and the
/// number of bytes it took, or `None` when `data` ends inside the value or
/// the value does not fit a `usize`.
pub(crate) fn decode(data: &[u8]) -> Option<(usize, usize)> {
    let mut byte = *data.first()?;
    let mut used = 1;
    let mut value = usize::from(byte & 0x7f);
    while byte & 0x80 != 0 {
        value = value.checked_add(1)?;
        if value > usize::MAX >> 7 {
            return None;
        }
        byte = *data.get(used)?;
        used += 1;
        value = (value << 7) + usize::from(byte & 0x7f);
    }
    Some((value, used))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::config;

    fn encoded(value: usize) -> Vec<u8> {
        let mut buf = [0u8; MAX_LEN];
        encode(value, &mut buf).to_vec()
    }

    /// Values and bytes taken from git's `encode_varint`.
    #[test]
    fn golden_encodings() {
        assert_eq!(encoded(0), [0x00]);
        assert_eq!(encoded(1), [0x01]);
        assert_eq!(encoded(127), [0x7f]);
        assert_eq!(encoded(128), [0x80, 0x00]);
        assert_eq!(encoded(129), [0x80, 0x01]);
        assert_eq!(encoded(16_511), [0xff, 0x7f]);
        assert_eq!(encoded(16_512), [0x80, 0x80, 0x00]);
        assert_eq!(encoded(usize::MAX).len(), MAX_LEN);
    }

    #[test]
    fn decode_rejects_truncated_and_oversized_input() {
        assert_eq!(decode(&[]), None);
        assert_eq!(decode(&[0x80]), None);
        assert_eq!(decode(&[0xff; 11]), None);
        assert_eq!(decode(&[0x05, 0xaa]), Some((5, 1)));
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn decode_inverts_encode(value in prop_oneof![any::<usize>(), 0usize..70_000]) {
            let bytes = encoded(value);
            prop_assert_eq!(decode(&bytes), Some((value, bytes.len())));
        }

        /// One encoding per value: decoding any bytes and encoding the
        /// result gives back the bytes that were consumed.
        #[test]
        fn encoding_is_unique(bytes in proptest::collection::vec(any::<u8>(), 1..12)) {
            if let Some((value, used)) = decode(&bytes) {
                prop_assert_eq!(encoded(value), &bytes[..used]);
            }
        }
    }
}
