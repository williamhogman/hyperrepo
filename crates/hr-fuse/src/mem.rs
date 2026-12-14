//! The memory the node table lives in.
//!
//! The table must outlive a snapfs, so its memory belongs to the holder:
//! on Linux a memfd the holder creates and keeps, mapped shared by each
//! snapfs in turn; in tests a heap allocation. The holder never reads
//! it. This module is only the seam; the layout is `hr_snapfs::node`.
//!
//! The memory is exposed as 64-bit atomic words, because a later process
//! maps what an earlier one wrote and several request threads write it at
//! once: every access is an atomic load or store, and nothing ever holds
//! a plain reference to bytes another thread may change. Words are
//! little-endian on every supported host.

use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};

use crate::FuseError;

/// Shared memory in 64-bit words.
pub trait NodeMem: Send + Sync {
    /// The usable words. The mapping never moves: a slice returned
    /// earlier stays valid and is a prefix of every later one.
    fn words(&self) -> &[AtomicU64];

    /// Make at least `words` words usable. Fails with [`FuseError::Mem`]
    /// when the reservation is used up; the table then reuses dead slots
    /// or refuses new nodes, it never moves.
    fn grow(&self, words: usize) -> Result<(), FuseError>;

    /// The reservation: the most words `grow` can ever make usable.
    fn reserved_words(&self) -> usize;
}

/// A [`NodeMem`] on the heap, for tests and for the fake kernel. The
/// whole reservation is allocated at once and handed out by `grow`.
#[derive(Debug)]
pub struct HeapMem {
    words: Box<[AtomicU64]>,
    usable: AtomicUsize,
}

impl HeapMem {
    /// Zeroed memory with a reservation of `reserved_words` words, none
    /// of them usable yet.
    #[must_use]
    pub fn new(reserved_words: usize) -> HeapMem {
        HeapMem {
            words: (0..reserved_words).map(|_| AtomicU64::new(0)).collect(),
            usable: AtomicUsize::new(0),
        }
    }
}

impl NodeMem for HeapMem {
    fn words(&self) -> &[AtomicU64] {
        &self.words[..self.usable.load(Ordering::Acquire)]
    }

    fn grow(&self, words: usize) -> Result<(), FuseError> {
        if words > self.words.len() {
            return Err(FuseError::Mem(format!(
                "{words} words wanted, {} reserved",
                self.words.len()
            )));
        }
        self.usable.fetch_max(words, Ordering::AcqRel);
        Ok(())
    }

    fn reserved_words(&self) -> usize {
        self.words.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn memory_grows_in_place_up_to_its_reservation() {
        let mem = HeapMem::new(16);
        assert!(mem.words().is_empty());
        mem.grow(4).unwrap();
        mem.words()[3].store(7, Ordering::Relaxed);
        let first = mem.words().as_ptr();
        mem.grow(16).unwrap();
        // Growth never shrinks, never moves and keeps what was written.
        mem.grow(2).unwrap();
        assert_eq!(mem.words().len(), 16);
        assert_eq!(mem.words().as_ptr(), first);
        assert_eq!(mem.words()[3].load(Ordering::Relaxed), 7);
        assert!(matches!(mem.grow(17), Err(FuseError::Mem(_))));
        assert_eq!(mem.reserved_words(), 16);
    }
}
