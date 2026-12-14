//! Content addresses: what bytes must hash to before the store takes them.
//!
//! A git blob's oid is the SHA-1 of `blob <decimal length>\0` followed by
//! the content. LFS content is addressed by the SHA-256 of the content
//! alone. Both hashes are fed incrementally, so content can be checked
//! while it is decoded without holding all of it in memory.

use hr_core::tree_object::{OBJECT_HEADER_MAX, object_header};
use hr_core::{ContentId, Oid, Sha256};
use sha1::{Digest as _, Sha1};
// sha2 is the workspace's version and sits on an older `digest` than
// sha1, so each hasher brings its own trait.
use sha2::Digest as _;

use crate::error::ObjectId;

/// A SHA-1 hasher primed with the header of a git object.
pub(crate) fn git_object_hasher(kind: &[u8], len: u64) -> Sha1 {
    let mut hasher = Sha1::new();
    hasher.update(object_header(kind, len, &mut [0; OBJECT_HEADER_MAX]));
    hasher
}

/// Finishes a SHA-1 hasher into an oid.
pub(crate) fn finish_oid(hasher: Sha1) -> Oid {
    Oid::from_bytes(hasher.finalize().into())
}

/// Hashes content the way its id kind demands, incrementally.
pub(crate) enum ContentHasher {
    Blob(Sha1),
    Lfs(sha2::Sha256),
}

impl ContentHasher {
    /// A hasher for content of `len` bytes addressed like `id`. The length
    /// is part of a git blob's hash input, so it must be known up front.
    pub(crate) fn new(id: &ContentId, len: u64) -> ContentHasher {
        match id {
            ContentId::Blob(_) => ContentHasher::Blob(git_object_hasher(b"blob", len)),
            ContentId::Lfs(_) => ContentHasher::Lfs(sha2::Sha256::new()),
        }
    }

    pub(crate) fn update(&mut self, bytes: &[u8]) {
        match self {
            ContentHasher::Blob(hasher) => hasher.update(bytes),
            ContentHasher::Lfs(hasher) => hasher.update(bytes),
        }
    }

    /// The id the content hashes to.
    pub(crate) fn finish(self) -> ContentId {
        match self {
            ContentHasher::Blob(hasher) => ContentId::Blob(finish_oid(hasher)),
            ContentHasher::Lfs(hasher) => {
                ContentId::Lfs(Sha256::from_bytes(hasher.finalize().into()))
            }
        }
    }
}

/// The id `content` has when addressed like `like`: a git blob oid for a
/// blob id, a SHA-256 for an LFS id.
#[must_use]
pub fn content_id_of(like: &ContentId, content: &[u8]) -> ContentId {
    // A slice length always fits u64.
    let mut hasher = ContentHasher::new(like, content.len() as u64);
    hasher.update(content);
    hasher.finish()
}

/// Checks that `content` hashes to `id`.
pub(crate) fn check_content(id: &ContentId, content: &[u8]) -> Result<(), ObjectId> {
    let actual = content_id_of(id, content);
    if actual == *id { Ok(()) } else { Err(actual.into()) }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn known_git_and_sha256_values() {
        // `git hash-object` of an empty file and of "hello\n".
        let empty: Oid = "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391".parse().unwrap();
        let hello: Oid = "ce013625030ba8dba906f756967f9e9ca394464a".parse().unwrap();
        let blob = ContentId::Blob(Oid::ZERO);
        assert_eq!(content_id_of(&blob, b""), ContentId::Blob(empty));
        assert_eq!(content_id_of(&blob, b"hello\n"), ContentId::Blob(hello));
        // The empty git tree.
        let tree: Oid = "4b825dc642cb6eb9a060e54bf8d69288fbee4904".parse().unwrap();
        assert_eq!(finish_oid(git_object_hasher(b"tree", 0)), tree);
        // SHA-256 of "abc" (FIPS 180-2 test vector).
        let abc: Sha256 =
            "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad".parse().unwrap();
        let lfs = ContentId::Lfs(Sha256::ZERO);
        assert_eq!(content_id_of(&lfs, b"abc"), ContentId::Lfs(abc));

        assert_eq!(check_content(&ContentId::Blob(hello), b"hello\n"), Ok(()));
        assert_eq!(
            check_content(&ContentId::Blob(hello), b"hello"),
            Err(ObjectId::Blob("b6fc4c620b67d95f953a5c1c1230aaab5db5a1b0".parse().unwrap()))
        );
    }

    #[test]
    fn incremental_equals_one_shot() {
        let content: Vec<u8> = (0..10_000u32).map(|i| (i % 251) as u8).collect();
        for like in [ContentId::Blob(Oid::ZERO), ContentId::Lfs(Sha256::ZERO)] {
            let mut hasher = ContentHasher::new(&like, content.len() as u64);
            for chunk in content.chunks(777) {
                hasher.update(chunk);
            }
            assert_eq!(hasher.finish(), content_id_of(&like, &content));
        }
    }
}
