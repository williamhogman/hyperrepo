//! Cutting a received byte stream into whole hr-store frames.
//!
//! A blob batch, the aux part of a tree stream and a segment stream are
//! each a byte stream of concatenated frames, delivered in pieces that
//! need not end at a frame boundary. [`FrameSplitter`] keeps what is left
//! of the last piece and hands out every frame as soon as it is whole.
//! It checks what `hr_store::Frame::split_first` checks: the header, the
//! lengths and the frame checksum. Whether the content hashes to the
//! frame's id is the consumer's check, made before anything can read the
//! frame.
//!
//! A frame that is not whole yet is held in memory until it is, so the
//! splitter also looks at what a header promises: a header that states
//! more stored bytes than a frame of its content length can have is
//! refused when it arrives ([`SplitError::Overstated`]), not waited
//! for. And once every stored byte a header states is here, what is
//! here is a frame or it is damage: nothing that comes later can make
//! it one. What is left is the size of an honest frame: a blob of a
//! gigabyte is held as a gigabyte, here as in the store's batch.

use hr_store::{Frame, FrameError};

/// Bytes of a frame header, and where it states its lengths (hr-store
/// FORMAT.md, "Frame"). `Frame` gives the lengths of a whole frame
/// only; of one that is still arriving there is nothing but these 64
/// bytes.
const HEADER_LEN: usize = 64;
const AT_STORED_LEN: usize = 40;
const AT_CONTENT_LEN: usize = 48;

/// The most stored bytes a writer of the format gives a frame of
/// `content_len` bytes of content (FORMAT.md, "Frame" and "Chunked
/// frame"): content is stored raw, or as zstd where that is smaller,
/// whole or chunk by chunk; a chunked frame adds a table of 8 bytes and
/// 16 for each chunk, and a chunk holds at least 4,096 bytes of content
/// except the last.
fn stored_bound(content_len: u64) -> u64 {
    content_len.saturating_add(content_len / 256).saturating_add(24)
}

/// The stored and the content length a header states, if `bytes` starts
/// with a whole header.
fn stated(bytes: &[u8]) -> Option<(u64, u64)> {
    let header = bytes.first_chunk::<HEADER_LEN>()?;
    let length_at = |at: usize| header[at..].first_chunk::<8>().map(|raw| u64::from_le_bytes(*raw));
    Some((length_at(AT_STORED_LEN)?, length_at(AT_CONTENT_LEN)?))
}

/// The lengths a header states that no frame can have, if `bytes`
/// starts with a whole header that does so.
fn overstated(bytes: &[u8]) -> Option<(u64, u64)> {
    stated(bytes).filter(|(stored_len, content_len)| *stored_len > stored_bound(*content_len))
}

/// True if `bytes` starts with a whole header and holds every stored
/// byte the header states.
fn all_here(bytes: &[u8]) -> bool {
    stated(bytes).is_some_and(|(stored_len, _)| (bytes.len() - HEADER_LEN) as u64 >= stored_len)
}

/// Why a stream stopped being a stream of frames.
#[derive(Debug)]
pub(crate) enum SplitError<E> {
    /// The bytes at a frame boundary are not a frame, and no byte that
    /// follows can make them one: transit damage. Where the next frame
    /// starts is unknown, so the stream ends here.
    Damaged(FrameError),
    /// A header states more stored bytes than its content length
    /// allows. No writer makes such a frame, and waiting for the rest
    /// of it would hold every byte the peer sends in memory.
    Overstated {
        /// The stored length the header states.
        stored_len: u64,
        /// The content length it states.
        content_len: u64,
    },
    /// The consumer refused a frame.
    Consumer(E),
}

/// Calls `each` with every whole frame at the start of `bytes` and
/// returns how many bytes those frames took.
fn split<E>(
    bytes: &[u8],
    each: &mut impl FnMut(&Frame<'_>, &[u8]) -> Result<(), E>,
) -> Result<usize, SplitError<E>> {
    let mut rest = bytes;
    loop {
        match Frame::split_first(rest) {
            Ok((frame, after)) => {
                each(&frame, frame.as_bytes()).map_err(SplitError::Consumer)?;
                rest = after;
            }
            // Not all of the frame is here yet. What is here may
            // already say that it never will be: a header that states
            // more than a frame can have, or one whose stored bytes are
            // all here and are no frame (a chunked frame with fewer
            // stored bytes than its chunk table takes).
            Err(FrameError::Length) => {
                return match overstated(rest) {
                    Some((stored_len, content_len)) => {
                        Err(SplitError::Overstated { stored_len, content_len })
                    }
                    None if all_here(rest) => Err(SplitError::Damaged(FrameError::Length)),
                    None => Ok(bytes.len() - rest.len()),
                };
            }
            Err(error) => return Err(SplitError::Damaged(error)),
        }
    }
}

/// The unconsumed tail of a frame stream.
#[derive(Debug, Default)]
pub(crate) struct FrameSplitter {
    held: Vec<u8>,
}

impl FrameSplitter {
    /// Takes the next piece of the stream and calls `each` with every
    /// frame that is now whole, in order: the parsed view and its bytes.
    pub(crate) fn push<E>(
        &mut self,
        piece: &[u8],
        mut each: impl FnMut(&Frame<'_>, &[u8]) -> Result<(), E>,
    ) -> Result<(), SplitError<E>> {
        if self.held.is_empty() {
            // The common case holds nothing: frames are cut from the
            // piece itself and only a trailing part is copied.
            let consumed = split(piece, &mut each)?;
            self.held.extend_from_slice(&piece[consumed..]);
        } else {
            // A frame longer than a piece grows in place: a piece is
            // copied once, however many pieces the frame spans.
            self.held.extend_from_slice(piece);
            let consumed = split(&self.held, &mut each)?;
            self.held.drain(..consumed);
        }
        Ok(())
    }

    /// Bytes of a frame that is not whole yet. A stream that ends with
    /// any is incomplete.
    pub(crate) fn held(&self) -> usize {
        self.held.len()
    }

    /// Forgets the held bytes: the stream starts again from its first
    /// byte.
    pub(crate) fn reset(&mut self) {
        self.held.clear();
    }
}

#[cfg(test)]
mod tests {
    use hr_core::ContentId;
    use hr_store::{BlobEncoder, content_id_of};

    use super::*;

    fn stream_of(contents: &[&[u8]]) -> (Vec<u8>, Vec<ContentId>) {
        let mut encoder = BlobEncoder::new();
        let mut stream = Vec::new();
        let mut ids = Vec::new();
        for content in contents {
            let id = content_id_of(&ContentId::Blob(hr_core::Oid::ZERO), content);
            stream.extend_from_slice(encoder.encode(&id, content).unwrap().frame().as_bytes());
            ids.push(id);
        }
        (stream, ids)
    }

    #[test]
    fn frames_come_out_whole_at_every_piece_size() {
        let big = vec![7u8; 5000];
        let (stream, ids) = stream_of(&[b"", b"one", &big, b"four"]);
        for piece_len in 1..=stream.len() {
            let mut splitter = FrameSplitter::default();
            let mut seen = Vec::new();
            for piece in stream.chunks(piece_len) {
                splitter
                    .push(piece, |frame, bytes| {
                        assert_eq!(frame.as_bytes(), bytes);
                        frame.verify_content().unwrap();
                        seen.push(frame.id());
                        Ok::<(), ()>(())
                    })
                    .unwrap();
            }
            assert_eq!((seen, splitter.held()), (ids.clone(), 0), "pieces of {piece_len}");
        }
    }

    #[test]
    fn a_cut_stream_holds_its_tail_and_damage_ends_it() {
        let (stream, ids) = stream_of(&[b"first", b"second blob"]);
        let mut splitter = FrameSplitter::default();
        let mut seen = Vec::new();
        let mut take = |frame: &Frame<'_>, _: &[u8]| {
            seen.push(frame.id());
            Ok::<(), ()>(())
        };
        splitter.push(&stream[..stream.len() - 1], &mut take).unwrap();
        assert!(splitter.held() > 0);
        splitter.reset();
        assert_eq!(splitter.held(), 0);
        assert_eq!(seen, ids[..1]);

        // A flipped byte fails the frame checksum.
        let mut damaged = stream.clone();
        let last = damaged.len() - 1;
        damaged[last] ^= 1;
        let mut splitter = FrameSplitter::default();
        let mut count = 0;
        let result = splitter.push(&damaged, |_, _| {
            count += 1;
            Ok::<(), ()>(())
        });
        assert!(matches!(result, Err(SplitError::Damaged(FrameError::Checksum))));
        assert_eq!(count, 1);

        // A consumer's refusal ends the stream with its reason.
        let mut splitter = FrameSplitter::default();
        let result = splitter.push(&stream, |_, _| Err("no"));
        assert!(matches!(result, Err(SplitError::Consumer("no"))));
    }

    /// Bytes that do not compress.
    fn noise(len: usize) -> Vec<u8> {
        let mut state = 0x9e37_79b9_7f4a_7c15u64;
        (0..len)
            .map(|_| {
                state ^= state << 13;
                state ^= state >> 7;
                state ^= state << 17;
                state.to_le_bytes()[3]
            })
            .collect()
    }

    #[test]
    fn a_header_that_overstates_its_stored_bytes_is_refused_when_it_arrives() {
        // A header alone: ten bytes of content, a terabyte stored.
        let mut header = [0u8; HEADER_LEN];
        header[..4].copy_from_slice(b"HRFR");
        header[5] = 1;
        header[AT_STORED_LEN..AT_STORED_LEN + 8].copy_from_slice(&(1u64 << 40).to_le_bytes());
        header[AT_CONTENT_LEN..AT_CONTENT_LEN + 8].copy_from_slice(&10u64.to_le_bytes());
        let none = |_: &Frame<'_>, _: &[u8]| Ok::<(), ()>(());
        let mut splitter = FrameSplitter::default();
        // Before the header is whole nothing can be said.
        splitter.push(&header[..HEADER_LEN - 1], none).unwrap();
        let result = splitter.push(&header[HEADER_LEN - 1..], none);
        assert!(
            matches!(
                result,
                Err(SplitError::Overstated { stored_len: 0x100_0000_0000, content_len: 10 })
            ),
            "{result:?}"
        );
        // One byte over the bound is over; the bound itself is waited
        // for like any frame that is still arriving.
        for (stored_len, over) in [(stored_bound(10), false), (stored_bound(10) + 1, true)] {
            header[AT_STORED_LEN..AT_STORED_LEN + 8].copy_from_slice(&stored_len.to_le_bytes());
            let result = FrameSplitter::default().push(&header, none);
            assert_eq!(matches!(result, Err(SplitError::Overstated { .. })), over, "{stored_len}");
        }
    }

    /// A header whose stored bytes are all here and are no frame never
    /// becomes one: a chunked frame that states fewer stored bytes than
    /// its chunk table takes. It is refused, not waited for with every
    /// byte that follows held in memory.
    #[test]
    fn a_frame_whose_stored_bytes_are_all_here_and_no_frame_is_refused() {
        let none = |_: &Frame<'_>, _: &[u8]| Ok::<(), ()>(());
        // 300,000 bytes of content in chunks of 4,096 need a table of
        // 1,192 bytes; 3 stored bytes do not even hold a chunk length.
        for stored_len in [8usize, 3] {
            let mut bytes = vec![0u8; HEADER_LEN + stored_len];
            bytes[..4].copy_from_slice(b"HRFR");
            bytes[5] = 2;
            bytes[AT_STORED_LEN..AT_STORED_LEN + 8]
                .copy_from_slice(&(stored_len as u64).to_le_bytes());
            bytes[AT_CONTENT_LEN..AT_CONTENT_LEN + 8].copy_from_slice(&300_000u64.to_le_bytes());
            let chunk_len = 4096u32.to_le_bytes();
            bytes[HEADER_LEN..].copy_from_slice(&[&chunk_len[..], &[0; 4]].concat()[..stored_len]);
            assert!(overstated(&bytes).is_none());
            // While a stored byte is missing the frame is waited for.
            let mut splitter = FrameSplitter::default();
            let (most, last) = bytes.split_at(bytes.len() - 1);
            splitter.push(most, none).unwrap();
            assert_eq!(splitter.held(), most.len());
            let result = splitter.push(last, none);
            assert!(
                matches!(result, Err(SplitError::Damaged(FrameError::Length))),
                "{stored_len}: {result:?}"
            );
            // Also when it arrives whole, with the stream going on.
            bytes.extend_from_slice(&[0x5a; 4096]);
            let result = FrameSplitter::default().push(&bytes, none);
            assert!(
                matches!(result, Err(SplitError::Damaged(FrameError::Length))),
                "{stored_len}: {result:?}"
            );
        }
    }

    #[test]
    fn frames_a_writer_makes_are_within_the_bound_at_every_size() {
        // Content that does not compress is the largest a frame gets:
        // raw up to a chunk, and chunked with its table above that.
        let content = noise((1 << 20) + 5);
        for len in [0, 1, 64, 65, 4096, (256 << 10) - 1, 256 << 10, (256 << 10) + 1, content.len()]
        {
            let (stream, ids) = stream_of(&[&content[..len]]);
            let stored = (stream.len() - HEADER_LEN) as u64;
            assert!(stored >= len as u64, "{len} bytes of noise were stored as {stored}");
            assert!(stored <= stored_bound(len as u64), "{len}: {stored}");
            assert!(overstated(&stream).is_none(), "{len}");
            // Piece by piece, as a stream brings it: never refused.
            let mut splitter = FrameSplitter::default();
            let mut seen = Vec::new();
            for piece in stream.chunks(64 << 10) {
                splitter
                    .push(piece, |frame, _| {
                        seen.push(frame.id());
                        Ok::<(), ()>(())
                    })
                    .unwrap();
            }
            assert_eq!((seen, splitter.held()), (ids, 0), "{len}");
        }
    }
}
