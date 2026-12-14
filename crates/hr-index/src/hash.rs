//! SHA-1 as the index file uses it: for the trailer and for the
//! end-of-index-entries extension.

use sha1::{Digest, Sha1};

use crate::format::HASH_LEN;

/// SHA-1 of `data`.
pub(crate) fn sha1(data: &[u8]) -> [u8; HASH_LEN] {
    Sha1::digest(data).into()
}

/// The hash the end-of-index-entries extension stores: SHA-1 over the
/// signature and size of every extension before it, in file order. The
/// payloads are not hashed (`write_index_ext_header` in `read-cache.c`).
#[derive(Debug, Clone, Default)]
pub(crate) struct ExtensionHeaderHash(Sha1);

impl ExtensionHeaderHash {
    pub(crate) fn add(&mut self, signature: [u8; 4], size: u32) {
        self.0.update(signature);
        self.0.update(size.to_be_bytes());
    }

    pub(crate) fn finish(self) -> [u8; HASH_LEN] {
        self.0.finalize().into()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(bytes: &[u8]) -> String {
        bytes.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// FIPS 180 test vectors.
    #[test]
    fn known_digests() {
        assert_eq!(hex(&sha1(b"")), "da39a3ee5e6b4b0d3255bfef95601890afd80709");
        assert_eq!(hex(&sha1(b"abc")), "a9993e364706816aba3e25717850c26c9cd0d89d");
    }

    #[test]
    fn extension_headers_hash_as_their_concatenation() {
        let mut hash = ExtensionHeaderHash::default();
        hash.add(*b"TREE", 0x19);
        hash.add(*b"FSMN", 0x24);
        assert_eq!(hash.finish(), sha1(b"TREE\x00\x00\x00\x19FSMN\x00\x00\x00\x24"));
    }
}
