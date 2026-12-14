//! Inode numbers of the snapshot mount.
//!
//! The FUSE node id and `st_ino` are one value. It is computed, not
//! allocated, so that every machine, every restart and the index writer
//! arrive at the same number without talking to each other.
//!
//! # Keys
//!
//! - A FILE or SYMLINK is keyed by its view, its path, its content and
//!   its type ([`InoKey::File`]). The commit is not in the key: a file
//!   that did not change between two commits is one kernel inode and one
//!   page-cache copy, however many commits and worktrees hold it.
//! - A DIRECTORY is keyed by its view, its commit and its path
//!   ([`InoKey::Dir`]). A directory inode cannot have two parents, so
//!   every snapshot gets its own directory inodes.
//!
//! The VIEW is the stat contract version and the owner every path
//! reports (architecture document, sections 4.1 and 5.2). One mount
//! serves every view, and an inode has one owner, so the same file in two
//! views is two inodes. The version is [`STAT_CONTRACT_VERSION`]; the
//! owner is passed in.
//!
//! The path is in the file key for correctness, not taste. Keyed by
//! content alone, two files with equal content in one commit would be one
//! inode, and under an overlay a write through one name then shows through
//! the other (architecture document, section 5.2, experiment E1). The type
//! is in the key because the same blob as a plain file, as an executable
//! and as a symlink target are three different files to the kernel.
//!
//! # Construction
//!
//! `+` joins byte strings; integers are little-endian.
//!
//! ```text
//! ph(root)  = 16 zero bytes                        (the root of a commit)
//! ph(child) = BLAKE3(ph(parent) + name)[0..16]
//!
//! view      = contract version (u32) + uid (u32) + gid (u32)
//! file key  = "f" + view + ph(path) + content id + type
//!     content id = 20-byte blob oid, or 32-byte LFS SHA-256
//!     type       = "r" regular, "x" executable, "l" symlink
//! dir key   = "d" + view + 20-byte commit oid + ph(path)
//!
//! h         = XXH3-64(key), seed 0
//! file ino  = 2^60 + (h mod 2^60)
//! dir ino   = 2^61 + (h mod 2^61)
//! ```
//!
//! The two hashes have different jobs. The path hash IS the path in every
//! key and every node table, so two paths must never share one: it is 128
//! bits of a cryptographic hash. The number is 60 bits whatever produces
//! it, a collision between two keys is expected and handled (see below),
//! and its inputs are hash outputs already; it only has to spread them
//! evenly, which XXH3 does at a fraction of the cost of a second BLAKE3
//! call (the crate README, section "Tests and benchmarks", has the
//! measured figures and how to take them again).
//!
//! The path hash does not depend on the commit or the view. A walk keeps
//! the hash of the directory it is in and pays one BLAKE3 call per name.
//!
//! # Layout
//!
//! Every number is below 2^62 ([`INO_END`]): an overlay with `xino` keeps
//! the two top bits of the 64-bit inode number for itself (architecture
//! document, orchestrator test OT; `spikes/git-index-contract`,
//! experiment 1d).
//!
//! | range          | class ([`InoClass`]) | holds                         |
//! |----------------|----------------------|-------------------------------|
//! | `0 .. 2^59`    | static               | owned by the mount; root is 1 |
//! | `2^59 .. 2^60` | replacement          | collision replacements        |
//! | `2^60 .. 2^61` | file                 | 60 hash bits                  |
//! | `2^61 .. 2^62` | directory            | 61 hash bits                  |
//!
//! A computed number is therefore never 0 and never 1, the FUSE root.
//!
//! # Collisions
//!
//! Two different keys can hash to one number. For `n` distinct keys the
//! chance that any two collide is about `n^2 / 2^61` for files and
//! `n^2 / 2^62` for directories:
//!
//! | distinct keys | files  | directories |
//! |---------------|--------|-------------|
//! | 10^6          | 4.3e-7 | 2.2e-7      |
//! | 10^8          | 4.3e-3 | 2.2e-3      |
//!
//! Directory keys are per commit, so their count grows with the number of
//! commits a node has served, not only with the size of the tree. Whoever
//! can add files to the repository can also search for two keys with one
//! number (2^30 tries find a pair, with any hash of 60 bits).
//!
//! Rare is not never, and two files behind one inode number would make the
//! kernel serve one file's cached pages for the other. A mount MUST detect
//! collisions: its node table maps every number it has issued to the
//! [`InoKey`] that holds it, and gives a key that arrives second a number
//! from the replacement range ([`replacement_ino`]).
//!
//! A replacement keeps the low 32 bits of the natural number. Git stores
//! and compares only the low 32 bits of `st_ino` (`fill_stat_data` and
//! `match_stat_data` in git's `statinfo.c`), and the overlay keeps them.
//! So an index entry written from the natural number alone matches the
//! mount whether or not the mount had to replace the number: the index
//! writer needs no collision table.

use std::fmt;

use xxhash_rust::xxh3::xxh3_64;

use crate::id::{Oid, Sha256};
use crate::mode::Mode;
use crate::stat::{Owner, STAT_CONTRACT_VERSION};

/// Number of usable inode bits.
pub const INO_BITS: u32 = 62;

/// Every inode number is below this value (2^62).
pub const INO_END: u64 = 1 << INO_BITS;

/// The inode number FUSE fixes for the root of a mount.
pub const FUSE_ROOT_INO: u64 = 1;

/// First inode number of the replacement range (2^59). Numbers below it
/// are static: the mount assigns them by hand, and this crate never
/// produces one.
pub const REPLACEMENT_INO_FIRST: u64 = 1 << 59;

/// Number of replacement serials: valid serials for [`replacement_ino`]
/// are `0..REPLACEMENT_SERIAL_COUNT` (2^27).
pub const REPLACEMENT_SERIAL_COUNT: u32 = 1 << 27;

/// First inode number of files and symlinks (2^60).
pub const FILE_INO_FIRST: u64 = 1 << 60;

/// First inode number of directories (2^61).
pub const DIR_INO_FIRST: u64 = 1 << 61;

const LOW_32: u64 = 0xffff_ffff;

/// Why a replacement inode number could not be built.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum InoError {
    /// A replacement serial outside `0..REPLACEMENT_SERIAL_COUNT`: the
    /// caller has used every serial.
    #[error("replacement serial {serial} is outside the replacement range")]
    SerialOutOfRange {
        /// The rejected serial.
        serial: u32,
    },
    /// A replacement was requested for a number that is not the natural
    /// number of any key.
    #[error("inode number {ino:#x} is not a natural file or directory number")]
    NotNatural {
        /// The rejected number.
        ino: u64,
    },
}

/// The range an inode number lies in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InoClass {
    /// Below 2^59: assigned by the mount by hand (the FUSE root, control
    /// nodes).
    Static,
    /// A replacement for a natural number that was taken.
    Replacement,
    /// The natural number of a file or symlink.
    File,
    /// The natural number of a directory.
    Dir,
}

impl InoClass {
    /// The class of `ino`, or `None` if `ino` is not below [`INO_END`].
    #[must_use]
    pub const fn of(ino: u64) -> Option<InoClass> {
        if ino < REPLACEMENT_INO_FIRST {
            Some(InoClass::Static)
        } else if ino < FILE_INO_FIRST {
            Some(InoClass::Replacement)
        } else if ino < DIR_INO_FIRST {
            Some(InoClass::File)
        } else if ino < INO_END {
            Some(InoClass::Dir)
        } else {
            None
        }
    }
}

/// The 128-bit hash of a path inside a snapshot. See the module
/// documentation for the construction.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct PathHash([u8; 16]);

impl PathHash {
    /// Length in bytes.
    pub const LEN: usize = 16;

    /// The hash of the root of a commit: sixteen zero bytes.
    pub const ROOT: PathHash = PathHash([0; 16]);

    /// Wraps stored hash bytes.
    #[must_use]
    pub const fn from_bytes(bytes: [u8; 16]) -> PathHash {
        PathHash(bytes)
    }

    /// The hash bytes.
    #[must_use]
    pub const fn as_bytes(&self) -> &[u8; 16] {
        &self.0
    }

    /// The hash of the entry `name` inside the directory with this hash.
    /// One BLAKE3 call; no allocation.
    #[must_use]
    pub fn child(&self, name: &[u8]) -> PathHash {
        let mut hasher = blake3::Hasher::new();
        hasher.update(&self.0);
        hasher.update(name);
        let mut out = [0u8; 16];
        out.copy_from_slice(&hasher.finalize().as_bytes()[..16]);
        PathHash(out)
    }

    /// The hash of a whole path, relative to the root of the commit. The
    /// empty path is the root. One BLAKE3 call per component.
    #[must_use]
    pub fn of_path(path: &[u8]) -> PathHash {
        crate::path::components(path).fold(PathHash::ROOT, |dir, name| dir.child(name))
    }
}

impl fmt::Debug for PathHash {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("PathHash(")?;
        for byte in self.0 {
            write!(f, "{byte:02x}")?;
        }
        f.write_str(")")
    }
}

/// What the mount serves as the bytes of a file or symlink.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContentId {
    /// The git blob with this oid: file bytes, or a symlink's target.
    Blob(Oid),
    /// The LFS object with this SHA-256, shown in place of its pointer.
    Lfs(Sha256),
}

/// The type of a file inode. One blob shown as two types is two files.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FileType {
    /// A regular file, mode `100644`.
    Regular,
    /// An executable regular file, mode `100755`.
    Executable,
    /// A symbolic link.
    Symlink,
}

impl FileType {
    /// The file type of a git mode, or `None` for a tree or gitlink.
    #[must_use]
    pub const fn of_mode(mode: Mode) -> Option<FileType> {
        match mode {
            Mode::Regular => Some(FileType::Regular),
            Mode::Executable => Some(FileType::Executable),
            Mode::Symlink => Some(FileType::Symlink),
            Mode::Tree | Mode::Gitlink => None,
        }
    }

    /// The byte that stands for the type in the hashed key.
    const fn tag(self) -> u8 {
        match self {
            FileType::Regular => b'r',
            FileType::Executable => b'x',
            FileType::Symlink => b'l',
        }
    }
}

/// The identity behind an inode number: what a node table stores per
/// number it has issued, and compares to detect a collision.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InoKey {
    /// A file or symlink: whose view, where it is, what it holds, what
    /// type it has.
    File {
        /// The owner of the view (its contract version is this crate's).
        owner: Owner,
        /// Hash of the file's path inside its snapshot.
        path: PathHash,
        /// The content the mount serves.
        content: ContentId,
        /// Regular, executable or symlink.
        file_type: FileType,
    },
    /// A directory (a tree, or a gitlink shown as an empty directory).
    Dir {
        /// The owner of the view (its contract version is this crate's).
        owner: Owner,
        /// The commit whose snapshot the directory belongs to.
        commit: Oid,
        /// Hash of the directory's path; [`PathHash::ROOT`] for the root.
        path: PathHash,
    },
}

impl InoKey {
    /// The number this key hashes to: [`file_ino`] or [`dir_ino`]. A mount
    /// issues it only after its node table has found it free, or held by
    /// this same key.
    #[must_use]
    pub fn natural_ino(&self) -> u64 {
        match self {
            InoKey::File { owner, path, content, file_type } => {
                file_ino(*owner, path, content, *file_type)
            }
            InoKey::Dir { owner, commit, path } => dir_ino(*owner, commit, path),
        }
    }
}

/// Length of the view at the start of every hashed key, after the tag.
const VIEW_LEN: usize = 12;

/// Writes the tag and the view into the first 13 bytes of `key`.
fn key_prefix(key: &mut [u8], tag: u8, owner: Owner) {
    key[0] = tag;
    key[1..5].copy_from_slice(&STAT_CONTRACT_VERSION.to_le_bytes());
    key[5..9].copy_from_slice(&owner.uid.to_le_bytes());
    key[9..13].copy_from_slice(&owner.gid.to_le_bytes());
}

/// The natural inode number of a file or symlink in the view of `owner`.
/// One XXH3 call over at most 62 bytes; no allocation. Always in
/// `2^60 .. 2^61`.
#[must_use]
pub fn file_ino(owner: Owner, path: &PathHash, content: &ContentId, file_type: FileType) -> u64 {
    // "f" + view + path hash + content id (20 or 32 bytes) + type.
    const AT_PATH: usize = 1 + VIEW_LEN;
    const AT_ID: usize = AT_PATH + PathHash::LEN;
    let mut key = [0u8; AT_ID + Sha256::LEN + 1];
    key_prefix(&mut key, b'f', owner);
    key[AT_PATH..AT_ID].copy_from_slice(&path.0);
    let id: &[u8] = match content {
        ContentId::Blob(oid) => oid.as_bytes(),
        ContentId::Lfs(sha256) => sha256.as_bytes(),
    };
    let end = AT_ID + id.len();
    key[AT_ID..end].copy_from_slice(id);
    key[end] = file_type.tag();
    FILE_INO_FIRST | (xxh3_64(&key[..=end]) & (FILE_INO_FIRST - 1))
}

/// The natural inode number of a directory of a commit's snapshot in the
/// view of `owner`. One XXH3 call over 49 bytes; no allocation. Always in
/// `2^61 .. 2^62`.
#[must_use]
pub fn dir_ino(owner: Owner, commit: &Oid, path: &PathHash) -> u64 {
    // "d" + view + commit oid + path hash.
    const AT_COMMIT: usize = 1 + VIEW_LEN;
    const AT_PATH: usize = AT_COMMIT + Oid::LEN;
    let mut key = [0u8; AT_PATH + PathHash::LEN];
    key_prefix(&mut key, b'd', owner);
    key[AT_COMMIT..AT_PATH].copy_from_slice(commit.as_bytes());
    key[AT_PATH..].copy_from_slice(&path.0);
    DIR_INO_FIRST | (xxh3_64(&key) & (DIR_INO_FIRST - 1))
}

/// The number that replaces `natural` when another key already holds it.
///
/// Layout: `2^59`, plus `serial` in bits 32 to 58, plus the low 32 bits of
/// `natural`. Distinct serials give distinct numbers, no replacement is
/// ever the natural number of any key, and the low 32 bits, the only ones
/// git compares, are those of the natural number.
///
/// Fails if `natural` is not in the file or directory range, or `serial`
/// is outside `0..REPLACEMENT_SERIAL_COUNT`.
pub const fn replacement_ino(serial: u32, natural: u64) -> Result<u64, InoError> {
    if !matches!(InoClass::of(natural), Some(InoClass::File | InoClass::Dir)) {
        return Err(InoError::NotNatural { ino: natural });
    }
    if serial >= REPLACEMENT_SERIAL_COUNT {
        return Err(InoError::SerialOutOfRange { serial });
    }
    // Lossless widening; `u64::from` is not callable in a const fn.
    Ok(REPLACEMENT_INO_FIRST | ((serial as u64) << 32) | (natural & LOW_32))
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;
    use crate::testing::{any_oid, any_sha256, config, valid_name, valid_path};

    const OWNER: Owner = Owner { uid: 1000, gid: 1001 };

    const FILE_TYPES: [FileType; 3] = [FileType::Regular, FileType::Executable, FileType::Symlink];

    fn oid(hex: &str) -> Oid {
        hex.parse().unwrap()
    }

    fn any_owner() -> impl Strategy<Value = Owner> {
        (any::<u32>(), any::<u32>()).prop_map(|(uid, gid)| Owner { uid, gid })
    }

    fn any_content() -> impl Strategy<Value = ContentId> {
        prop_oneof![any_oid().prop_map(ContentId::Blob), any_sha256().prop_map(ContentId::Lfs)]
    }

    fn any_path_hash() -> impl Strategy<Value = PathHash> {
        any::<[u8; 16]>().prop_map(PathHash::from_bytes)
    }

    fn any_key() -> impl Strategy<Value = InoKey> {
        let file_type = proptest::sample::select(FILE_TYPES.to_vec());
        prop_oneof![
            (any_owner(), any_path_hash(), any_content(), file_type).prop_map(
                |(owner, path, content, file_type)| InoKey::File {
                    owner,
                    path,
                    content,
                    file_type
                }
            ),
            (any_owner(), any_oid(), any_path_hash())
                .prop_map(|(owner, commit, path)| InoKey::Dir { owner, commit, path }),
        ]
    }

    /// The first 128 bytes of the default secret of XXH3 (`kSecret` in
    /// `xxhash.h`), which is all an input of 17 to 128 bytes uses.
    const XXH3_SECRET: [u8; 128] = [
        0xb8, 0xfe, 0x6c, 0x39, 0x23, 0xa4, 0x4b, 0xbe, 0x7c, 0x01, 0x81, 0x2c, 0xf7, 0x21, 0xad,
        0x1c, 0xde, 0xd4, 0x6d, 0xe9, 0x83, 0x90, 0x97, 0xdb, 0x72, 0x40, 0xa4, 0xa4, 0xb7, 0xb3,
        0x67, 0x1f, 0xcb, 0x79, 0xe6, 0x4e, 0xcc, 0xc0, 0xe5, 0x78, 0x82, 0x5a, 0xd0, 0x7d, 0xcc,
        0xff, 0x72, 0x21, 0xb8, 0x08, 0x46, 0x74, 0xf7, 0x43, 0x24, 0x8e, 0xe0, 0x35, 0x90, 0xe6,
        0x81, 0x3a, 0x26, 0x4c, 0x3c, 0x28, 0x52, 0xbb, 0x91, 0xc3, 0x00, 0xcb, 0x88, 0xd0, 0x65,
        0x8b, 0x1b, 0x53, 0x2e, 0xa3, 0x71, 0x64, 0x48, 0x97, 0xa2, 0x0d, 0xf9, 0x4e, 0x38, 0x19,
        0xef, 0x46, 0xa9, 0xde, 0xac, 0xd8, 0xa8, 0xfa, 0x76, 0x3f, 0xe3, 0x9c, 0x34, 0x3f, 0xf9,
        0xdc, 0xbb, 0xc7, 0xc7, 0x0b, 0x4f, 0x1d, 0x8a, 0x51, 0xe0, 0x4b, 0xcd, 0xb4, 0x59, 0x31,
        0xc8, 0x9f, 0x7e, 0xc9, 0xd9, 0x78, 0x73, 0x64,
    ];

    /// XXH3-64 with seed 0 for an input of 17 to 128 bytes, written from
    /// the algorithm description (`XXH3_len_17to128_64b` in the xxHash
    /// specification), independently of the dependency under test. Every
    /// hashed key is 49 to 62 bytes long.
    fn xxh3_64_reference(input: &[u8]) -> u64 {
        assert!((17..=128).contains(&input.len()));
        let word =
            |bytes: &[u8], at: usize| u64::from_le_bytes(bytes[at..at + 8].try_into().unwrap());
        let mix = |at: usize, secret_at: usize| {
            let product = u128::from(word(input, at) ^ word(&XXH3_SECRET, secret_at))
                * u128::from(word(input, at + 8) ^ word(&XXH3_SECRET, secret_at + 8));
            // Both halves of the 128-bit product, folded together.
            let low = u64::try_from(product & u128::from(u64::MAX)).unwrap();
            let high = u64::try_from(product >> 64).unwrap();
            low ^ high
        };
        let len = input.len();
        let mut acc = (len as u64).wrapping_mul(0x9e37_79b1_85eb_ca87);
        if len > 32 {
            if len > 64 {
                if len > 96 {
                    acc = acc.wrapping_add(mix(48, 96));
                    acc = acc.wrapping_add(mix(len - 64, 112));
                }
                acc = acc.wrapping_add(mix(32, 64));
                acc = acc.wrapping_add(mix(len - 48, 80));
            }
            acc = acc.wrapping_add(mix(16, 32));
            acc = acc.wrapping_add(mix(len - 32, 48));
        }
        acc = acc.wrapping_add(mix(0, 0));
        acc = acc.wrapping_add(mix(len - 16, 16));
        acc ^= acc >> 37;
        acc = acc.wrapping_mul(0x1656_6791_9e37_79f9);
        acc ^ (acc >> 32)
    }

    /// BLAKE3 for an input of at most 64 bytes, written from the BLAKE3
    /// specification (section 2: one chunk of one block, compressed with
    /// the flags `CHUNK_START`, `CHUNK_END` and `ROOT`), independently of
    /// the dependency under test. A path hash input is the 16 bytes of the
    /// parent's hash and a name, so every name of up to 48 bytes is
    /// covered.
    fn blake3_reference(input: &[u8]) -> [u8; 32] {
        const IV: [u32; 8] = [
            0x6a09_e667,
            0xbb67_ae85,
            0x3c6e_f372,
            0xa54f_f53a,
            0x510e_527f,
            0x9b05_688c,
            0x1f83_d9ab,
            0x5be0_cd19,
        ];
        const PERMUTATION: [usize; 16] = [2, 6, 3, 10, 7, 0, 4, 13, 1, 11, 12, 5, 9, 14, 15, 8];
        const CHUNK_START: u32 = 1;
        const CHUNK_END: u32 = 2;
        const ROOT: u32 = 8;
        // The quarter rounds of one round: four columns, four diagonals.
        const QUARTERS: [[usize; 4]; 8] = [
            [0, 4, 8, 12],
            [1, 5, 9, 13],
            [2, 6, 10, 14],
            [3, 7, 11, 15],
            [0, 5, 10, 15],
            [1, 6, 11, 12],
            [2, 7, 8, 13],
            [3, 4, 9, 14],
        ];
        assert!(input.len() <= 64);
        let mut block = [0u8; 64];
        block[..input.len()].copy_from_slice(input);
        let mut words = [0u32; 16];
        for (word, bytes) in words.iter_mut().zip(block.as_chunks::<4>().0) {
            *word = u32::from_le_bytes(*bytes);
        }
        // The chaining value, four IV words, the chunk counter (0, in two
        // halves), the block length and the flags.
        let mut state = [0u32; 16];
        state[..8].copy_from_slice(&IV);
        state[8..12].copy_from_slice(&IV[..4]);
        state[14] = u32::try_from(input.len()).unwrap();
        state[15] = CHUNK_START | CHUNK_END | ROOT;
        let g = |state: &mut [u32; 16], [a, b, c, d]: [usize; 4], x: u32, y: u32| {
            state[a] = state[a].wrapping_add(state[b]).wrapping_add(x);
            state[d] = (state[d] ^ state[a]).rotate_right(16);
            state[c] = state[c].wrapping_add(state[d]);
            state[b] = (state[b] ^ state[c]).rotate_right(12);
            state[a] = state[a].wrapping_add(state[b]).wrapping_add(y);
            state[d] = (state[d] ^ state[a]).rotate_right(8);
            state[c] = state[c].wrapping_add(state[d]);
            state[b] = (state[b] ^ state[c]).rotate_right(7);
        };
        // Seven rounds; the message words are permuted between them.
        for round in 0..7 {
            if round > 0 {
                words = PERMUTATION.map(|from| words[from]);
            }
            for (index, quarter) in QUARTERS.iter().enumerate() {
                g(&mut state, *quarter, words[2 * index], words[2 * index + 1]);
            }
        }
        let mut out = [0u8; 32];
        for (index, bytes) in out.as_chunks_mut::<4>().0.iter_mut().enumerate() {
            *bytes = (state[index] ^ state[index + 8]).to_le_bytes();
        }
        out
    }

    /// The path hash written out from the module documentation with the
    /// reference BLAKE3, independently of the code under test.
    fn model_path_hash(path: &[u8]) -> [u8; 16] {
        let mut hash = [0u8; 16];
        for name in path.split(|&b| b == b'/') {
            let mut input = hash.to_vec();
            input.extend_from_slice(name);
            hash.copy_from_slice(&blake3_reference(&input)[..16]);
        }
        hash
    }

    /// The key bytes written out from the module documentation, piece by
    /// piece, independently of the code under test.
    fn model_key(key: &InoKey) -> (Vec<u8>, u32) {
        let view = |owner: &Owner| {
            [STAT_CONTRACT_VERSION, owner.uid, owner.gid]
                .iter()
                .flat_map(|v| v.to_le_bytes())
                .collect::<Vec<u8>>()
        };
        match key {
            InoKey::File { owner, path, content, file_type } => {
                let mut bytes = b"f".to_vec();
                bytes.extend(view(owner));
                bytes.extend(path.as_bytes());
                match content {
                    ContentId::Blob(oid) => bytes.extend(oid.as_bytes()),
                    ContentId::Lfs(sha256) => bytes.extend(sha256.as_bytes()),
                }
                bytes.push(match file_type {
                    FileType::Regular => b'r',
                    FileType::Executable => b'x',
                    FileType::Symlink => b'l',
                });
                (bytes, 60)
            }
            InoKey::Dir { owner, commit, path } => {
                let mut bytes = b"d".to_vec();
                bytes.extend(view(owner));
                bytes.extend(commit.as_bytes());
                bytes.extend(path.as_bytes());
                (bytes, 61)
            }
        }
    }

    fn model_ino(key: &InoKey) -> u64 {
        let (bytes, bits) = model_key(key);
        (1u64 << bits) + xxh3_64_reference(&bytes) % (1u64 << bits)
    }

    /// Fixed inputs with fixed outputs: the construction must never change
    /// silently, because indexes and mounts on different machines and of
    /// different versions have to agree. A change here is a new stat
    /// contract version.
    ///
    /// Everything is checked twice in this module: against the literals
    /// below, and against `blake3_reference` (the path hashes) and
    /// `xxh3_64_reference` (the numbers), which share no code with the
    /// two dependencies.
    #[test]
    fn golden_values() {
        assert_eq!(STAT_CONTRACT_VERSION, 1, "new golden values are a new contract version");
        assert_eq!(PathHash::ROOT.as_bytes(), &[0; 16]);
        let src = PathHash::ROOT.child(b"src");
        assert_eq!(format!("{src:?}"), "PathHash(2d8db9cd5cd9d9bc85fa199789213af9)");
        let main = PathHash::of_path(b"src/main.rs");
        assert_eq!(main, src.child(b"main.rs"));
        assert_eq!(format!("{main:?}"), "PathHash(abb1c020cfe40b7d7c3852401f992891)");
        assert_eq!(src.as_bytes(), &model_path_hash(b"src"));
        assert_eq!(main.as_bytes(), &model_path_hash(b"src/main.rs"));

        let empty_blob = ContentId::Blob(oid("e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"));
        let lfs = ContentId::Lfs(Sha256::from_bytes([0xab; 32]));
        let commit = oid("1111111111111111111111111111111111111111");
        let got = [
            file_ino(OWNER, &main, &empty_blob, FileType::Regular),
            file_ino(OWNER, &main, &empty_blob, FileType::Executable),
            file_ino(OWNER, &main, &empty_blob, FileType::Symlink),
            file_ino(OWNER, &main, &lfs, FileType::Regular),
            dir_ino(OWNER, &commit, &PathHash::ROOT),
            dir_ino(OWNER, &commit, &src),
        ];
        let expected: [u64; 6] = GOLDEN;
        assert_eq!(got.map(|ino| format!("{ino:#x}")), expected.map(|ino| format!("{ino:#x}")));

        assert_eq!(replacement_ino(0, 0x1e9d_e29b_b2d1_d643), Ok(0x0800_0000_b2d1_d643));
        assert_eq!(replacement_ino(3, 0x2e9d_e29b_b2d1_d643), Ok(0x0800_0003_b2d1_d643));
    }

    const GOLDEN: [u64; 6] = [
        0x13f8_b273_78ce_4457,
        0x12b7_2caa_af61_178e,
        0x1270_597c_c62d_39e9,
        0x18e0_95dd_2416_d493,
        0x2a4a_7ac9_4ab0_f7bf,
        0x3065_3241_224a_ce81,
    ];

    /// The reference BLAKE3 gives the published values (the test vectors
    /// of the BLAKE3 repository for the empty input, and the well-known
    /// hash of `abc`), and agrees with the dependency on every input
    /// length of one block.
    #[test]
    fn the_reference_blake3_agrees_with_the_dependency() {
        let hex = |bytes: [u8; 32]| bytes.iter().map(|b| format!("{b:02x}")).collect::<String>();
        assert_eq!(
            hex(blake3_reference(b"")),
            "af1349b9f5f9a1a6a0404dea36dcc9499bcb25c9adc112b7cc9a93cae41f3262"
        );
        assert_eq!(
            hex(blake3_reference(b"abc")),
            "6437b3ac38465133ffb63b75273a8db548c558465d79db03fd359c6cd5bd9d85"
        );
        let data: Vec<u8> =
            (0u32..64).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        for len in 0..=64 {
            assert_eq!(
                &blake3_reference(&data[..len]),
                blake3::hash(&data[..len]).as_bytes(),
                "length {len}"
            );
        }
    }

    /// The reference implementation and the dependency agree on every
    /// input length the 17-to-128-byte rule covers, which includes every
    /// length a key can have.
    #[test]
    fn the_reference_xxh3_agrees_with_the_dependency() {
        let data: Vec<u8> =
            (0u32..128).map(|i| (i.wrapping_mul(2_654_435_761) >> 24) as u8).collect();
        for len in 17..=128 {
            assert_eq!(xxh3_64_reference(&data[..len]), xxh3_64(&data[..len]), "length {len}");
        }
    }

    #[test]
    fn ranges_tile_the_space() {
        let firsts = [
            (0, InoClass::Static),
            (REPLACEMENT_INO_FIRST, InoClass::Replacement),
            (FILE_INO_FIRST, InoClass::File),
            (DIR_INO_FIRST, InoClass::Dir),
        ];
        for (index, (first, class)) in firsts.iter().enumerate() {
            assert_eq!(InoClass::of(*first), Some(*class));
            let last = firsts.get(index + 1).map_or(INO_END, |next| next.0) - 1;
            assert_eq!(InoClass::of(last), Some(*class));
        }
        assert_eq!(InoClass::of(INO_END), None);
        assert_eq!(InoClass::of(u64::MAX), None);
        assert_eq!(InoClass::of(FUSE_ROOT_INO), Some(InoClass::Static));
        assert_eq!(REPLACEMENT_INO_FIRST, 1 << 59);
        assert_eq!(FILE_INO_FIRST, 1 << 60);
        assert_eq!(DIR_INO_FIRST, 1 << 61);
        assert_eq!(INO_END, 1 << 62);
        // The serial field ends exactly where the replacement range ends.
        let last = REPLACEMENT_INO_FIRST | (u64::from(REPLACEMENT_SERIAL_COUNT - 1) << 32) | LOW_32;
        assert_eq!(last, FILE_INO_FIRST - 1);
    }

    #[test]
    fn file_types_of_modes() {
        assert_eq!(FileType::of_mode(Mode::Regular), Some(FileType::Regular));
        assert_eq!(FileType::of_mode(Mode::Executable), Some(FileType::Executable));
        assert_eq!(FileType::of_mode(Mode::Symlink), Some(FileType::Symlink));
        assert_eq!(FileType::of_mode(Mode::Tree), None);
        assert_eq!(FileType::of_mode(Mode::Gitlink), None);
    }

    #[test]
    fn replacement_ino_bounds() {
        let file = FILE_INO_FIRST + 0x1234_5678_9abc;
        let dir = DIR_INO_FIRST + 0x1234_5678_9abc;
        for natural in [file, dir, FILE_INO_FIRST, INO_END - 1] {
            let last = replacement_ino(REPLACEMENT_SERIAL_COUNT - 1, natural).unwrap();
            assert_eq!(InoClass::of(last), Some(InoClass::Replacement));
            assert_eq!(
                replacement_ino(REPLACEMENT_SERIAL_COUNT, natural),
                Err(InoError::SerialOutOfRange { serial: REPLACEMENT_SERIAL_COUNT })
            );
        }
        let replacement = replacement_ino(0, file).unwrap();
        for not_natural in [0, 1, REPLACEMENT_INO_FIRST, replacement, INO_END, u64::MAX] {
            assert_eq!(
                replacement_ino(0, not_natural),
                Err(InoError::NotNatural { ino: not_natural })
            );
        }
    }

    /// The birthday bounds quoted in the module documentation.
    #[test]
    fn documented_collision_probabilities() {
        let p = |n: f64, bits: i32| n * (n - 1.0) / 2.0 / 2f64.powi(bits);
        assert!((4.2e-7..4.4e-7).contains(&p(1e6, 60)));
        assert!((4.2e-3..4.4e-3).contains(&p(1e8, 60)));
        assert!((2.1e-7..2.3e-7).contains(&p(1e6, 61)));
        assert!((2.1e-3..2.3e-3).contains(&p(1e8, 61)));
    }

    /// The numbers spread: 200,000 file keys that differ only in a
    /// counter inside the path hash give 200,000 numbers. (With 60 bits
    /// the chance of any collision among them is 2e-8.)
    #[test]
    fn similar_keys_do_not_collide() {
        let content = ContentId::Blob(Oid::from_bytes([7; 20]));
        let mut seen = std::collections::HashSet::new();
        for n in 0u32..200_000 {
            let mut path = [0u8; 16];
            path[..4].copy_from_slice(&n.to_le_bytes());
            let path = PathHash::from_bytes(path);
            assert!(seen.insert(file_ino(OWNER, &path, &content, FileType::Regular)));
        }
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn inos_match_the_written_construction(key in any_key()) {
            let ino = key.natural_ino();
            prop_assert_eq!(ino, model_ino(&key));
            prop_assert!(ino < INO_END);
            prop_assert!(ino > FUSE_ROOT_INO);
            let class = match key {
                InoKey::File { .. } => InoClass::File,
                InoKey::Dir { .. } => InoClass::Dir,
            };
            prop_assert_eq!(InoClass::of(ino), Some(class));
        }

        /// Every part of a file key changes the number: view, path,
        /// content, content kind and type. (A chance collision has
        /// probability 2^-60 per comparison.)
        #[test]
        fn every_part_of_a_file_key_counts(
            owner in any_owner(),
            path in any_path_hash(),
            blob in any_oid(),
            flip in (0usize..16, 1u8..=255),
            i in 0usize..3,
            step in 1usize..3,
        ) {
            let (file_type, other_type) = (FILE_TYPES[i], FILE_TYPES[(i + step) % 3]);
            let mut other_path = *path.as_bytes();
            other_path[flip.0] ^= flip.1;
            let other_path = PathHash::from_bytes(other_path);
            let mut other_blob = *blob.as_bytes();
            other_blob[flip.0] ^= flip.1;
            let other_blob = ContentId::Blob(Oid::from_bytes(other_blob));
            // An LFS id that starts with the blob's 20 bytes is another content.
            let mut wide = [0u8; 32];
            wide[..20].copy_from_slice(blob.as_bytes());
            let lfs = ContentId::Lfs(Sha256::from_bytes(wide));
            let other_uid = Owner { uid: owner.uid ^ u32::from(flip.1), ..owner };
            let other_gid = Owner { gid: owner.gid ^ u32::from(flip.1), ..owner };
            // The owner's two halves are not interchangeable.
            let swapped = Owner { uid: owner.gid, gid: owner.uid };

            let content = ContentId::Blob(blob);
            let ino = file_ino(owner, &path, &content, file_type);
            prop_assert_ne!(ino, file_ino(owner, &other_path, &content, file_type));
            prop_assert_ne!(ino, file_ino(owner, &path, &other_blob, file_type));
            prop_assert_ne!(ino, file_ino(owner, &path, &content, other_type));
            prop_assert_ne!(ino, file_ino(owner, &path, &lfs, file_type));
            prop_assert_ne!(ino, file_ino(other_uid, &path, &content, file_type));
            prop_assert_ne!(ino, file_ino(other_gid, &path, &content, file_type));
            if owner.uid != owner.gid {
                prop_assert_ne!(ino, file_ino(swapped, &path, &content, file_type));
            }
        }

        #[test]
        fn every_part_of_a_dir_key_counts(
            owner in any_owner(),
            commit in any_oid(),
            path in any_path_hash(),
            flip in (0usize..16, 1u8..=255),
        ) {
            let mut other_commit = *commit.as_bytes();
            other_commit[flip.0] ^= flip.1;
            let mut other_path = *path.as_bytes();
            other_path[flip.0] ^= flip.1;
            let other_owner = Owner { uid: owner.uid ^ u32::from(flip.1), ..owner };
            let ino = dir_ino(owner, &commit, &path);
            prop_assert_ne!(ino, dir_ino(owner, &Oid::from_bytes(other_commit), &path));
            prop_assert_ne!(ino, dir_ino(owner, &commit, &PathHash::from_bytes(other_path)));
            prop_assert_ne!(ino, dir_ino(other_owner, &commit, &path));
        }

        /// The path hash is a chain: hashing a whole path equals hashing
        /// name by name, and equals the written construction.
        #[test]
        fn path_hashes_chain(path in valid_path(), name in valid_name()) {
            let whole = PathHash::of_path(&path);
            prop_assert_eq!(whole.as_bytes(), &model_path_hash(&path));
            prop_assert_eq!(whole.child(&name), PathHash::of_path(&crate::path::join(&path, &name)));
            prop_assert_ne!(whole, PathHash::ROOT);
            prop_assert_eq!(PathHash::from_bytes(*whole.as_bytes()), whole);
        }

        /// Different paths have different hashes, including the pairs a
        /// careless construction would merge, such as `a/b` and `ab`.
        #[test]
        fn path_hashes_separate_paths(a in valid_path(), b in valid_path()) {
            prop_assert_eq!(PathHash::of_path(&a) == PathHash::of_path(&b), a == b);
            let glued: Vec<u8> = a.iter().copied().filter(|&byte| byte != b'/').collect();
            prop_assert_eq!(PathHash::of_path(&a) == PathHash::of_path(&glued), a == glued);
        }

        #[test]
        fn replacements_keep_the_low_bits(key in any_key(), serial in 0..REPLACEMENT_SERIAL_COUNT) {
            let natural = key.natural_ino();
            let ino = replacement_ino(serial, natural).unwrap();
            prop_assert_eq!(InoClass::of(ino), Some(InoClass::Replacement));
            prop_assert_eq!(ino & LOW_32, natural & LOW_32);
            prop_assert_eq!((ino - REPLACEMENT_INO_FIRST) >> 32, u64::from(serial));
        }
    }
}
