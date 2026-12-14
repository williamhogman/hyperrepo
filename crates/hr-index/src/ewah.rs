//! Git's EWAH compressed bitmaps (`ewah/ewah_io.c`): read access, and
//! the one bitmap the writer makes.
//!
//! The fsmonitor extension stores the set of index entries git must still
//! check as one such bitmap. On disk it is: the bit count (`u32`), the
//! word count (`u32`), that many 64-bit words, and the position of the
//! last run-length word (`u32`), all big-endian.
//!
//! The words form groups. A group starts with a run-length word: bit 0 is
//! the value of a run, bits 1 to 32 the length of the run in words, bits
//! 33 to 63 the number of literal words that follow the run-length word.
//! Bit `i` of the bitmap is bit `i % 64` of word `i / 64` of the
//! uncompressed form, counted from the least significant bit.

/// Why bytes are not an EWAH bitmap.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EwahError {
    /// The byte count does not match the word count in the header.
    #[error("bitmap is {actual} bytes, its header implies {expected}")]
    Length {
        /// Bytes the header implies.
        expected: u64,
        /// Bytes present.
        actual: usize,
    },
    /// No words at all. Git always writes at least one run-length word.
    #[error("bitmap has no words")]
    NoWords,
    /// A run-length word announces more literal words than remain.
    #[error("run-length word {word} announces literal words past the end")]
    LiteralsPastEnd {
        /// Index of the run-length word.
        word: usize,
    },
    /// The recorded position of the last run-length word is wrong.
    #[error("last run-length word is at {actual}, the bitmap records {recorded}")]
    RunLengthWordPosition {
        /// Position stored in the bitmap.
        recorded: u32,
        /// Position found by walking the groups.
        actual: usize,
    },
    /// The bitmap claims more bits than its words hold.
    #[error("bitmap claims {bit_size} bits, its words hold {capacity}")]
    BitSize {
        /// Bit count stored in the bitmap.
        bit_size: u32,
        /// Bits the words can hold.
        capacity: u64,
    },
    /// The runs and literal words up to this run-length word stand for
    /// more than 2^64 bits, so the position of a bit after them has no
    /// value. Git never writes such a bitmap: an index has fewer than
    /// 2^32 entries.
    #[error("the words up to run-length word {word} stand for more than 2^64 bits")]
    TooManyBits {
        /// Index of the run-length word at which the count overflows.
        word: usize,
    },
}

/// A validated, borrowed EWAH bitmap. Nothing is decompressed: iteration
/// walks the words in place.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Ewah<'a> {
    bit_size: u32,
    words: &'a [u8],
}

const HEADER_LEN: usize = 8;
const TRAILER_LEN: usize = 4;
const WORD_LEN: usize = 8;
const RUN_LENGTH_MASK: u64 = 0xffff_ffff;
const LITERAL_COUNT_SHIFT: u32 = 33;

fn be32(data: &[u8], at: usize) -> Option<u32> {
    let bytes = data.get(at..at.checked_add(4)?)?;
    Some(u32::from_be_bytes(bytes.try_into().ok()?))
}

fn word(words: &[u8], index: usize) -> Option<u64> {
    let at = index.checked_mul(WORD_LEN)?;
    let bytes = words.get(at..at.checked_add(WORD_LEN)?)?;
    Some(u64::from_be_bytes(bytes.try_into().ok()?))
}

impl<'a> Ewah<'a> {
    /// Checks the framing of `data`, which must be exactly one bitmap.
    pub(crate) fn parse(data: &'a [u8]) -> Result<Ewah<'a>, EwahError> {
        let short =
            EwahError::Length { expected: (HEADER_LEN + TRAILER_LEN) as u64, actual: data.len() };
        let bit_size = be32(data, 0).ok_or(short)?;
        let word_count = be32(data, 4).ok_or(short)?;
        let expected = (HEADER_LEN + TRAILER_LEN) as u64 + u64::from(word_count) * WORD_LEN as u64;
        if data.len() as u64 != expected {
            return Err(EwahError::Length { expected, actual: data.len() });
        }
        let words = &data[HEADER_LEN..data.len() - TRAILER_LEN];
        let recorded = be32(data, data.len() - TRAILER_LEN).ok_or(short)?;
        let word_count = words.len() / WORD_LEN;
        if word_count == 0 {
            return Err(EwahError::NoWords);
        }

        // Walk the groups: each run-length word must be followed by the
        // literal words it announces.
        let mut at = 0;
        let mut last = 0;
        let mut capacity = 0u64;
        while at < word_count {
            let rlw = word(words, at).ok_or(EwahError::LiteralsPastEnd { word: at })?;
            let run = (rlw >> 1) & RUN_LENGTH_MASK;
            let literals = rlw >> LITERAL_COUNT_SHIFT;
            let next = u64::try_from(at)
                .ok()
                .and_then(|at| at.checked_add(1 + literals))
                .and_then(|next| usize::try_from(next).ok())
                .filter(|&next| next <= word_count)
                .ok_or(EwahError::LiteralsPastEnd { word: at })?;
            // `run` is below 2^32 and `literals` below 2^31, so the product
            // fits. The sum is what bounds every position the iterator
            // computes: it must fit too.
            capacity = capacity
                .checked_add((run + literals) * 64)
                .ok_or(EwahError::TooManyBits { word: at })?;
            last = at;
            at = next;
        }
        if usize::try_from(recorded) != Ok(last) {
            return Err(EwahError::RunLengthWordPosition { recorded, actual: last });
        }
        if u64::from(bit_size) > capacity {
            return Err(EwahError::BitSize { bit_size, capacity });
        }
        Ok(Ewah { bit_size, words })
    }

    /// The number of bits the bitmap covers, as its writer recorded it:
    /// one more than the highest position ever set.
    #[must_use]
    pub fn bit_size(&self) -> u32 {
        self.bit_size
    }

    /// The positions of the set bits, in increasing order.
    #[must_use]
    pub fn iter(&self) -> SetBits<'a> {
        SetBits {
            words: self.words,
            next_word: 0,
            ones: 0,
            literals: 0,
            current: 0,
            base: 0,
            offset: 0,
        }
    }

    /// True when no bit is set.
    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.iter().next().is_none()
    }
}

/// Iterator over the set bits of an [`Ewah`].
///
/// Every position it computes is below the number of bits the words stand
/// for, which [`Ewah::parse`] has checked to fit a `u64`.
#[derive(Debug, Clone)]
pub struct SetBits<'a> {
    words: &'a [u8],
    /// Index of the next word to read.
    next_word: usize,
    /// All-ones words left in the current run.
    ones: u64,
    /// Literal words left in the current group.
    literals: u64,
    /// Bits of the word being drained that are not yet returned.
    current: u64,
    /// Bit position of bit 0 of `current`.
    base: u64,
    /// Bit position of the next uncompressed word.
    offset: u64,
}

impl Iterator for SetBits<'_> {
    type Item = u64;

    fn next(&mut self) -> Option<u64> {
        loop {
            if self.current != 0 {
                let bit = u64::from(self.current.trailing_zeros());
                self.current &= self.current - 1;
                return Some(self.base + bit);
            }
            if self.ones > 0 {
                self.ones -= 1;
                self.current = u64::MAX;
            } else if self.literals > 0 {
                self.literals -= 1;
                self.current = word(self.words, self.next_word)?;
                self.next_word += 1;
            } else {
                let rlw = word(self.words, self.next_word)?;
                self.next_word += 1;
                let run = (rlw >> 1) & RUN_LENGTH_MASK;
                if rlw & 1 == 1 {
                    self.ones = run;
                } else {
                    self.offset += run * 64;
                }
                self.literals = rlw >> LITERAL_COUNT_SHIFT;
                continue;
            }
            self.base = self.offset;
            self.offset += 64;
        }
    }
}

/// Builds the bitmap git builds when it sets positions in increasing
/// order (`ewah_set` in `ewah/ewah_bitmap.c`), word for word: git's own
/// compression decides where a run-length word starts, and the fsmonitor
/// extension must hold the same bytes git would write.
///
/// Only what increasing positions below 2^32 can reach is here. Git's
/// code also splits a run longer than 2^32 - 1 words and a group of more
/// than 2^31 - 1 literal words; 2^32 positions are 2^26 words, so neither
/// can happen.
#[derive(Debug, Default)]
pub(crate) struct EwahBuilder {
    /// The words, run-length words included. Never empty after `clear`.
    words: Vec<u64>,
    /// Index of the last run-length word.
    rlw: usize,
    /// One more than the highest position set.
    bit_size: u64,
}

impl EwahBuilder {
    /// Starts an empty bitmap: no bits, one empty run-length word.
    pub(crate) fn clear(&mut self) {
        self.words.clear();
        self.words.push(0);
        self.rlw = 0;
        self.bit_size = 0;
    }

    fn push_run_length_word(&mut self, word: u64) {
        self.rlw = self.words.len();
        self.words.push(word);
    }

    /// Sets `position`, which must be higher than every position set
    /// since [`EwahBuilder::clear`].
    pub(crate) fn set(&mut self, position: u32) {
        let bit = 1u64 << (position % 64);
        let end = u64::from(position) + 1;
        // Whole words between the last word in use and the one of `position`.
        let distance = end.div_ceil(64) - self.bit_size.div_ceil(64);
        self.bit_size = end;
        let rlw = self.words[self.rlw];
        if distance > 0 {
            // `add_empty_words` for the words skipped, then `add_literal`.
            if distance > 1 {
                if rlw >> LITERAL_COUNT_SHIFT != 0 || rlw & 1 == 1 {
                    self.push_run_length_word(0);
                }
                self.words[self.rlw] += (distance - 1) << 1;
            }
            self.words[self.rlw] += 1 << LITERAL_COUNT_SHIFT;
            self.words.push(bit);
            return;
        }
        // The position lies in the last word, which is a literal: a word
        // of ones is never left as the last word, and positions rise.
        let last = self.words.len() - 1;
        self.words[last] |= bit;
        if self.words[last] == u64::MAX {
            // Git does not keep a word of ones as a literal. It becomes a
            // run, or lengthens the run of ones it follows
            // (`add_empty_word`).
            self.words.pop();
            let rlw = rlw - (1 << LITERAL_COUNT_SHIFT);
            let run = (rlw >> 1) & RUN_LENGTH_MASK;
            if rlw >> LITERAL_COUNT_SHIFT == 0 && (run == 0 || rlw & 1 == 1) {
                self.words[self.rlw] = (rlw | 1) + (1 << 1);
            } else {
                self.words[self.rlw] = rlw;
                self.push_run_length_word(1 | (1 << 1));
            }
        }
    }

    /// Appends the bitmap as git serializes it (`ewah_serialize_to`).
    pub(crate) fn write(&self, out: &mut Vec<u8>) {
        // The three counts fit: positions are below 2^32, so there are at
        // most 2^27 words.
        let field = |value: u64| u32::try_from(value).unwrap_or(u32::MAX).to_be_bytes();
        out.extend_from_slice(&field(self.bit_size));
        out.extend_from_slice(&field(self.words.len() as u64));
        for word in &self.words {
            out.extend_from_slice(&word.to_be_bytes());
        }
        out.extend_from_slice(&field(self.rlw as u64));
    }
}

/// A plain EWAH encoder for tests: one group per run of equal words.
#[cfg(test)]
pub(crate) mod testing {
    /// Encodes the bitmap with the given set bits (ascending, distinct).
    pub(crate) fn encode(bits: &[u64]) -> Vec<u8> {
        let word_count = bits.last().map_or(0, |last| last / 64 + 1);
        let mut plain = vec![0u64; usize::try_from(word_count).unwrap()];
        for bit in bits {
            plain[usize::try_from(bit / 64).unwrap()] |= 1 << (bit % 64);
        }
        // Groups of (run value, run length, literals).
        let mut groups: Vec<(bool, u64, Vec<u64>)> = vec![(false, 0, Vec::new())];
        for word in plain {
            let group = groups.last_mut().unwrap();
            let run_value = word == u64::MAX;
            if word == 0 || word == u64::MAX {
                if group.2.is_empty() && (group.1 == 0 || group.0 == run_value) {
                    group.0 = run_value;
                    group.1 += 1;
                } else {
                    groups.push((run_value, 1, Vec::new()));
                }
            } else {
                group.2.push(word);
            }
        }
        let mut words = Vec::new();
        let mut last = 0;
        for (value, run, literals) in groups {
            last = words.len();
            words.push(u64::from(value) | (run << 1) | ((literals.len() as u64) << 33));
            words.extend(literals);
        }
        let bit_size = bits.last().map_or(0, |last| last + 1);
        let mut out = Vec::new();
        out.extend_from_slice(&u32::try_from(bit_size).unwrap().to_be_bytes());
        out.extend_from_slice(&u32::try_from(words.len()).unwrap().to_be_bytes());
        for word in words {
            out.extend_from_slice(&word.to_be_bytes());
        }
        out.extend_from_slice(&u32::try_from(last).unwrap().to_be_bytes());
        out
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::config;

    /// The bitmap git writes when every entry is valid: no bits, one empty
    /// run-length word (bytes taken from an index written by git 2.53).
    #[test]
    fn the_empty_bitmap_of_git() {
        let bytes = [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0];
        let bitmap = Ewah::parse(&bytes).unwrap();
        assert_eq!(bitmap.bit_size(), 0);
        assert!(bitmap.is_empty());
        assert_eq!(testing::encode(&[]), bytes);
    }

    /// Bits 1 and 3 of four entries, as git 2.53 wrote them after
    /// `git update-index --no-fsmonitor-valid` on two of four paths.
    #[test]
    fn a_literal_word_of_git() {
        let bytes =
            [0, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0a, 0, 0, 0, 0];
        let bitmap = Ewah::parse(&bytes).unwrap();
        assert_eq!(bitmap.bit_size(), 4);
        assert_eq!(bitmap.iter().collect::<Vec<_>>(), [1, 3]);
        assert_eq!(testing::encode(&[1, 3]), bytes);
    }

    #[test]
    fn a_run_of_ones_yields_every_bit() {
        // One group: a run of two all-ones words, then one literal word.
        let rlw: u64 = 1 | (2 << 1) | (1 << 33);
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&130u32.to_be_bytes());
        bytes.extend_from_slice(&2u32.to_be_bytes());
        bytes.extend_from_slice(&rlw.to_be_bytes());
        bytes.extend_from_slice(&0b11u64.to_be_bytes());
        bytes.extend_from_slice(&0u32.to_be_bytes());
        let bitmap = Ewah::parse(&bytes).unwrap();
        let bits: Vec<u64> = bitmap.iter().collect();
        assert_eq!(bits, (0..130).collect::<Vec<u64>>());
    }

    #[test]
    fn framing_errors() {
        let good = testing::encode(&[1, 3]);
        assert!(matches!(Ewah::parse(&good[..5]), Err(EwahError::Length { .. })));
        assert!(matches!(Ewah::parse(&good[..good.len() - 1]), Err(EwahError::Length { .. })));

        let mut no_words = Vec::new();
        no_words.extend_from_slice(&[0; 12]);
        assert_eq!(Ewah::parse(&no_words), Err(EwahError::NoWords));

        let mut literals_missing = good.clone();
        literals_missing[8..16].copy_from_slice(&(5u64 << 33).to_be_bytes());
        assert_eq!(Ewah::parse(&literals_missing), Err(EwahError::LiteralsPastEnd { word: 0 }));

        let mut wrong_position = good.clone();
        let end = wrong_position.len();
        wrong_position[end - 1] = 1;
        assert_eq!(
            Ewah::parse(&wrong_position),
            Err(EwahError::RunLengthWordPosition { recorded: 1, actual: 0 })
        );

        let mut too_many_bits = good;
        too_many_bits[..4].copy_from_slice(&65u32.to_be_bytes());
        assert_eq!(
            Ewah::parse(&too_many_bits),
            Err(EwahError::BitSize { bit_size: 65, capacity: 64 })
        );
    }

    /// Runs of empty words that add up to more than 2^64 bit positions:
    /// 2^26 + 2 run-length words of 2^32 - 1 words each, 512 MiB of
    /// bitmap. The position of a bit after them would not fit a `u64`, so
    /// the bitmap is refused with an error, not by a panic and not with a
    /// position that wrapped.
    #[test]
    fn runs_past_the_last_bit_position_are_refused() {
        let words: usize = (1 << 26) + 2;
        let end_of_words = HEADER_LEN + words * WORD_LEN;
        let rlw = (RUN_LENGTH_MASK << 1).to_be_bytes();
        let block: Vec<u8> = rlw.iter().copied().cycle().take(1 << 20).collect();
        let mut bytes = Vec::with_capacity(end_of_words + TRAILER_LEN);
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&u32::try_from(words).unwrap().to_be_bytes());
        while bytes.len() < end_of_words {
            let left = end_of_words - bytes.len();
            bytes.extend_from_slice(&block[..left.min(block.len())]);
        }
        bytes.extend_from_slice(&u32::try_from(words - 1).unwrap().to_be_bytes());
        // The first 2^26 words stand for 2^64 - 2^32 bits; the next does
        // not fit.
        assert_eq!(Ewah::parse(&bytes), Err(EwahError::TooManyBits { word: 1 << 26 }));
    }

    /// One word less than that is the largest run of empty words there
    /// can be: accepted, and walked to its end without a set bit.
    #[test]
    fn the_longest_run_of_empty_words_has_no_bits() {
        let rlw = RUN_LENGTH_MASK << 1;
        let mut bytes = Vec::new();
        bytes.extend_from_slice(&0u32.to_be_bytes());
        bytes.extend_from_slice(&3u32.to_be_bytes());
        for _ in 0..3 {
            bytes.extend_from_slice(&rlw.to_be_bytes());
        }
        bytes.extend_from_slice(&2u32.to_be_bytes());
        let bitmap = Ewah::parse(&bytes).unwrap();
        assert!(bitmap.is_empty());
    }

    fn built(bits: &[u64]) -> Vec<u8> {
        let mut builder = EwahBuilder::default();
        builder.clear();
        for &bit in bits {
            builder.set(u32::try_from(bit).unwrap());
        }
        let mut out = Vec::new();
        builder.write(&mut out);
        out
    }

    /// The builder against bytes git 2.53 wrote, and against the shapes
    /// `tests/git_fsmonitor.rs` compares with stock git.
    #[test]
    fn the_builder_writes_git_s_words() {
        assert_eq!(built(&[]), [0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0]);
        assert_eq!(
            built(&[1, 3]),
            [0, 0, 0, 4, 0, 0, 0, 2, 0, 0, 0, 2, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0x0a, 0, 0, 0, 0]
        );
        // A reused builder starts again from nothing.
        let mut builder = EwahBuilder::default();
        let mut out = Vec::new();
        for bits in [&[5u32, 64, 700][..], &[1, 3]] {
            builder.clear();
            for &bit in bits {
                builder.set(bit);
            }
            out.clear();
            builder.write(&mut out);
        }
        assert_eq!(out, built(&[1, 3]));
        // The highest position an index can have.
        let top = u64::from(u32::MAX) - 1;
        let bitmap = built(&[0, top]);
        let parsed = Ewah::parse(&bitmap).unwrap();
        assert_eq!(parsed.iter().collect::<Vec<_>>(), [0, top]);
        assert_eq!(parsed.bit_size(), u32::MAX);
    }

    /// Set bits clustered so that empty words, full words and literal
    /// words all occur.
    fn bit_set() -> impl Strategy<Value = Vec<u64>> {
        let run = (0u64..600, 1u64..200).prop_map(|(start, len)| (start..start + len).collect());
        let scattered = proptest::collection::vec(0u64..2000, 0..20);
        proptest::collection::vec(prop_oneof![run, scattered], 0..4).prop_map(
            |parts: Vec<Vec<u64>>| {
                let mut bits: Vec<u64> = parts.into_iter().flatten().collect();
                bits.sort_unstable();
                bits.dedup();
                bits
            },
        )
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn iteration_matches_the_model(bits in bit_set()) {
            let bytes = testing::encode(&bits);
            let bitmap = Ewah::parse(&bytes).unwrap();
            prop_assert_eq!(u64::from(bitmap.bit_size()), bits.last().map_or(0, |last| last + 1));
            prop_assert_eq!(bitmap.iter().collect::<Vec<_>>(), bits);
        }

        /// The builder follows git's `ewah_set`; the model above was
        /// written from the format alone. For positions set in increasing
        /// order both give the same words, and the reader gets the
        /// positions back.
        #[test]
        fn the_builder_matches_the_model(bits in bit_set()) {
            let bytes = built(&bits);
            prop_assert_eq!(&bytes, &testing::encode(&bits));
            let bitmap = Ewah::parse(&bytes).unwrap();
            prop_assert_eq!(bitmap.iter().collect::<Vec<_>>(), bits);
        }

        /// Any bytes: parse either fails or yields a bitmap whose iteration
        /// ends and stays inside the words.
        #[test]
        fn arbitrary_bytes_never_misbehave(bytes in proptest::collection::vec(any::<u8>(), 0..64)) {
            if let Ok(bitmap) = Ewah::parse(&bytes) {
                // Runs can be long; only check that iteration makes progress.
                let mut previous = None;
                for bit in bitmap.iter().take(10_000) {
                    prop_assert!(previous < Some(bit));
                    previous = Some(bit);
                }
            }
        }
    }
}
