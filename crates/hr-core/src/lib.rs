//! hr-core: the types and rules every hyperrepo crate must agree on.
//!
//! This crate does no I/O and depends on nothing in the workspace. It is
//! the single definition of:
//!
//! - object ids: [`Oid`] (git SHA-1) and [`Sha256`] (LFS content);
//! - tree entry modes: [`Mode`] and [`EntryKind`];
//! - tree entries: [`TreeEntryRef`] (borrowed) and [`TreeEntry`] (owned);
//! - repository paths as bytes: [`path`];
//! - git's tree order, and how index order follows from it: [`order`];
//! - git-lfs pointers, as git-lfs writes and as it reads them:
//!   [`LfsPointer`];
//! - the bytes of a git tree object: [`tree_object`];
//! - the stat contract: inode numbers in [`ino`], everything else `lstat`
//!   reports and the index records in [`stat`].
//!
//! The stat contract is the reason the crate exists. The mount answers
//! `lstat` and the index writer fills index entries; stock git compares the
//! two, and one differing field makes it read file content. Both sides
//! compute every field with the functions here, from the same
//! [`TreeEntryRef`], so they cannot disagree.
//!
//! `README.md` in this crate states each rule and why it holds.
//!
//! # The two sides
//!
//! ```
//! use hr_core::{IndexStat, Mode, Oid, Owner, PathHash, StatFields, TreeEntryRef};
//!
//! let owner = Owner { uid: 1000, gid: 1000 };
//! let commit = Oid::from_bytes([0x11; 20]);
//! let blob: Oid = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391".parse()?;
//! let entry = TreeEntryRef::new(b"main.rs", Mode::Regular, blob, 0, None)?;
//! // A walk keeps the hash of the directory it is in.
//! let dir = PathHash::ROOT.child(b"src");
//!
//! // The mount, on the first lookup of the entry: the key goes into its
//! // node table, which issues the natural number unless another key
//! // holds it (then a `replacement_ino`, with the same low 32 bits).
//! let key = entry.ino_key(owner, &commit, &dir);
//! let lstat = StatFields::for_entry(&entry, key.natural_ino(), owner)?;
//!
//! // The index writer, for the same entry, with no table:
//! let index = IndexStat::for_entry(&entry, &dir, owner).ok_or("not a file")?;
//!
//! // Git compares the two and finds nothing to read.
//! assert_eq!(index, lstat.index_stat());
//! # Ok::<(), Box<dyn std::error::Error>>(())
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

pub mod entry;
pub mod id;
pub mod ino;
pub mod lfs;
pub mod mode;
pub mod order;
pub mod path;
pub mod stat;
pub mod tree_object;

pub use entry::{EntryError, MAX_ENTRY_SIZE, TreeEntry, TreeEntryRef};
pub use id::{IdError, Oid, Sha256};
pub use ino::{
    ContentId, FileType, InoClass, InoError, InoKey, PathHash, dir_ino, file_ino, replacement_ino,
};
pub use lfs::{LfsPointer, LfsPointerError};
pub use mode::{EntryKind, Mode, ModeError};
pub use order::tree_order_cmp;
pub use path::PathError;
pub use stat::{
    IndexStat, Owner, STAT_CONTRACT_VERSION, StatError, StatFields, clean_mtime, index_ino,
    index_size, index_time,
};
pub use tree_object::{RawTreeEntry, TreeParseError};

/// Shared generators and settings for this crate's property tests.
#[cfg(test)]
pub(crate) mod testing {
    use std::ops::Range;

    use proptest::prelude::*;
    use proptest::test_runner::{Config, RngSeed};

    use crate::id::{Oid, Sha256};

    /// The seed every property test starts from, so that a run is
    /// repeatable (R-TEST-DETERMINISTIC). Set `PROPTEST_RNG_SEED` to
    /// explore other cases and `PROPTEST_CASES` to run more of them.
    const SEED: u64 = 0x0068_722d_636f_7265;

    /// Fixed seed, and no regression files written next to the sources: a
    /// failing case is shrunk, printed, and then added as an example test
    /// by hand (R-TEST-SHRINK-AND-KEEP).
    pub(crate) fn config() -> Config {
        let base = Config::default();
        let rng_seed =
            if base.rng_seed == RngSeed::Random { RngSeed::Fixed(SEED) } else { base.rng_seed };
        Config { rng_seed, failure_persistence: None, ..base }
    }

    /// Bytes that matter to path rules and orders, mixed with any byte:
    /// the separator, NUL, dots, bytes just below and above `/`, case
    /// pairs and high bytes.
    fn tricky_byte() -> impl Strategy<Value = u8> {
        prop_oneof![
            6 => proptest::sample::select(b"ab./\0-0 A\xff\x80\x01".to_vec()),
            1 => any::<u8>(),
        ]
    }

    /// Any byte string, valid as a path or not.
    pub(crate) fn byte_string(len: Range<usize>) -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(tricky_byte(), len)
    }

    /// A byte that may appear in a name: anything but `/` and NUL.
    fn name_byte() -> impl Strategy<Value = u8> {
        prop_oneof![
            6 => proptest::sample::select(b"ab.-0 A\xff\x80\x01".to_vec()),
            1 => (1u8..=255).prop_map(|b| if b == b'/' { b'_' } else { b }),
        ]
    }

    /// A valid name: short, so that equal names and shared prefixes are
    /// common. Built without filters, so no case count exhausts it.
    pub(crate) fn valid_name() -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(name_byte(), 1..4).prop_map(|mut name| {
            if name == b"." || name == b".." {
                name.push(b'd');
            }
            name
        })
    }

    /// A valid path of one to four names.
    pub(crate) fn valid_path() -> impl Strategy<Value = Vec<u8>> {
        proptest::collection::vec(valid_name(), 1..5).prop_map(|names| names.join(&b'/'))
    }

    pub(crate) fn any_oid() -> impl Strategy<Value = Oid> {
        any::<[u8; 20]>().prop_map(Oid::from_bytes)
    }

    pub(crate) fn any_sha256() -> impl Strategy<Value = Sha256> {
        any::<[u8; 32]>().prop_map(Sha256::from_bytes)
    }
}
