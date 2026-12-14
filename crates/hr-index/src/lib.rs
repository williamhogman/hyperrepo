//! hr-index: a native reader and writer for the git index file.
//!
//! A new hyperrepo worktree gets its index without running git: stock git
//! needs 100 to 150 ms to build an index for a commit of 90,000 files, and
//! this crate writes the same bytes in a few milliseconds. The file is
//! git's, so the crate is only as good as its agreement with stock git
//! (R-ENG-GIT-OWNS-GIT-STATE): the tests in `tests/` compare its output
//! with what the `git` binary writes, byte for byte, and `README.md` lists
//! exactly what is produced, what is parsed and what is refused.
//!
//! # Writing
//!
//! The caller walks a commit depth first, every tree in git's tree order,
//! and reports each directory and each file. The writer never sorts and
//! builds no path map.
//!
//! ```
//! use hr_core::{Mode, Oid};
//! use hr_index::{IndexWriter, Tail, Trailer, WriteVersion, ZERO_STAT};
//!
//! let blob: Oid = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391".parse()?;
//! let root = Oid::from_bytes([0x11; 20]);
//! let src = Oid::from_bytes([0x22; 20]);
//!
//! let mut writer = IndexWriter::new();
//! let mut session = writer.begin(WriteVersion::V4, &root);
//! session.entry(b"README.md", Mode::Regular, &blob, &ZERO_STAT)?;
//! session.enter_tree(b"src", &src)?;
//! session.entry(b"main.rs", Mode::Regular, &blob, &ZERO_STAT)?;
//! session.leave_tree()?;
//! let tail = Tail { fsmonitor_token: Some(b"hr1:wt:0:0"), ..Tail::plain(Trailer::Zero) };
//! let bytes = session.finish(&tail)?;
//!
//! // Reading it back.
//! let index = hr_index::Index::parse(bytes)?;
//! assert_eq!(index.entry_count(), 2);
//! let mut entries = index.entries();
//! let mut paths = Vec::new();
//! while let Some(entry) = entries.next() {
//!     paths.push(entry.path.to_vec());
//! }
//! assert_eq!(paths, [b"README.md".to_vec(), b"src/main.rs".to_vec()]);
//! assert!(index.fsmonitor().is_some_and(|fsmonitor| fsmonitor.all_valid()));
//! index.check_cache_tree()?;
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```
#![forbid(unsafe_code)]
#![warn(missing_docs)]

mod cache_tree;
mod ewah;
mod format;
mod fsmonitor;
mod hash;
mod name;
mod read;
mod varint;
mod write;

pub use cache_tree::{CacheTree, CacheTreeError, CacheTreeNode, CacheTreeNodes, ValidTree};
pub use ewah::{Ewah, EwahError, SetBits};
pub use format::{
    EXT_CACHE_TREE, EXT_END_OF_INDEX_ENTRIES, EXT_FSMONITOR, EntryFlags, Escaped, Version,
};
pub use fsmonitor::{Fsmonitor, FsmonitorError};
pub use name::NameRule;
pub use read::{
    CacheTreeMismatch, Checksum, Entries, Entry, EntryError, EoieError, Extension, ExtensionError,
    Extensions, Index, OffsetTableError, ReadError,
};
pub use write::{IndexWriter, Session, Tail, Trailer, WriteError, WriteVersion, ZERO_STAT};

/// Settings shared by this crate's property tests.
#[cfg(test)]
pub(crate) mod testing {
    use proptest::test_runner::{Config, RngSeed};

    /// The seed every property test starts from, so that a run is
    /// repeatable (R-TEST-DETERMINISTIC). Set `PROPTEST_RNG_SEED` to
    /// explore other cases and `PROPTEST_CASES` to run more of them.
    const SEED: u64 = 0x0068_722d_696e_6478;

    /// Fixed seed, and no regression files written next to the sources: a
    /// failing case is shrunk, printed, and then added as an example test
    /// by hand (R-TEST-SHRINK-AND-KEEP).
    pub(crate) fn config() -> Config {
        let base = Config::default();
        let rng_seed =
            if base.rng_seed == RngSeed::Random { RngSeed::Fixed(SEED) } else { base.rng_seed };
        Config { rng_seed, failure_persistence: None, ..base }
    }
}
