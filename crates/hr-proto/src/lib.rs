//! hr-proto: the node-to-server wire schema.
//!
//! `proto/hyperrepo/v1/hyperrepo.proto` is the schema; this crate compiles
//! it at build time and re-exports the generated messages, the client
//! ([`v1::hyperrepo_client::HyperrepoClient`]) and the server trait
//! ([`v1::hyperrepo_server::Hyperrepo`]). Beside them it holds what both
//! ends must agree on and protobuf cannot say: limits, and the packing of
//! ids into bytes fields.
//!
//! The design is `docs/design/02-crates-and-interfaces.md`, section 6.

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use hr_core::{ContentId, Oid, Sha256};

/// The generated code of package `hyperrepo.v1`.
#[allow(
    missing_docs,
    clippy::all,
    clippy::pedantic,
    unreachable_pub,
    missing_debug_implementations
)]
pub mod v1 {
    tonic::include_proto!("hyperrepo.v1");
}

/// The version of this protocol's semantics that this build speaks. A
/// client sends it with every call as [`META_PROTOCOL_VERSION`], and a
/// server refuses a call that carries another one: that is the check.
/// A server also reports its own in `ServerInfo.protocol_version`, for
/// people and for doctor; no peer compares that field. The number
/// changes with a change of meaning that the schema's own rules (a new
/// field with a safe default, or a new package) cannot express.
pub const PROTOCOL_VERSION: u32 = 1;

/// Largest message either end accepts: 64 MiB (store-formats spike,
/// `MAX_MESSAGE`). A frame larger than this is cut across chunks.
pub const MAX_MESSAGE_BYTES: usize = 64 << 20;

/// Target size of a `TreeChunk` and a `BlobChunk`: about 256 KiB. The
/// store-formats spike measured gRPC with messages of this size at 62k
/// to 110k objects per second on one stream, with 32 oids per request,
/// on a loaded VM (`spikes/store-formats/SUMMARY.md`).
pub const CHUNK_BYTES: usize = 256 << 10;

/// Target size of a `SegmentChunk`: 1 MiB.
pub const SEGMENT_CHUNK_BYTES: usize = 1 << 20;

/// HTTP/2 stream window of both ends (store-formats spike).
pub const H2_STREAM_WINDOW: u32 = 4 << 20;

/// HTTP/2 connection window of both ends (store-formats spike).
pub const H2_CONNECTION_WINDOW: u32 = 16 << 20;

/// Request metadata key: the client's [`PROTOCOL_VERSION`], in decimal.
/// Sent with every call.
pub const META_PROTOCOL_VERSION: &str = "hr-protocol-version";

/// Request metadata key: the hr-store format version the client reads,
/// in decimal. Sent with every call; the server refuses a call when it
/// stores another format.
pub const META_ACCEPT_STORE_FORMAT: &str = "hr-accept-store-format";

/// Trailer key of a `FAILED_PRECONDITION` refusal, with the value
/// [`REFUSED_VERSION`] or [`REFUSED_STREAM`].
pub const META_REFUSED: &str = "hr-refused";

/// [`META_REFUSED`] value: the peers disagree on the protocol version or
/// the store format.
pub const REFUSED_VERSION: &str = "version";

/// [`META_REFUSED`] value: a `GetSegments` resume named a stream the
/// server no longer produces.
pub const REFUSED_STREAM: &str = "stream";

/// Longest `SegmentsBegin.stream_id`, in bytes.
pub const MAX_STREAM_ID_BYTES: usize = 64;

/// Most have roots in a `GetTrees` or `GetSegments` request.
pub const MAX_HAVE_ROOTS: usize = 16;

/// Most `GetBlobs` streams a node keeps open.
pub const MAX_BLOB_STREAMS: usize = 4;

/// A bytes field that does not hold what the schema says. It carries no
/// kind of the error taxonomy: what it means depends on who received
/// the field. A server that finds one in a request answers `invalid`; a
/// node that finds one in a server's message reports `corrupt`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProtoError {
    /// A single id of the wrong length.
    #[error("{field} holds {len} bytes, not an id of {expected}")]
    IdLength {
        /// The field.
        field: &'static str,
        /// Bytes found.
        len: usize,
        /// Bytes of one id.
        expected: usize,
    },
    /// A packed id list whose length is not a multiple of the id length.
    #[error("{field} holds {len} bytes, not a multiple of {expected}")]
    ListLength {
        /// The field.
        field: &'static str,
        /// Bytes found.
        len: usize,
        /// Bytes of one id.
        expected: usize,
    },
    /// More have roots than [`MAX_HAVE_ROOTS`].
    #[error("{count} have roots, the protocol carries at most {MAX_HAVE_ROOTS}")]
    TooManyHaveRoots {
        /// Roots found.
        count: usize,
    },
}

/// One git oid from a bytes field.
pub fn oid(field: &'static str, bytes: &[u8]) -> Result<Oid, ProtoError> {
    <[u8; 20]>::try_from(bytes).map(Oid::from_bytes).map_err(|_| ProtoError::IdLength {
        field,
        len: bytes.len(),
        expected: 20,
    })
}

/// An optional git oid: an empty field is `None`.
pub fn optional_oid(field: &'static str, bytes: &[u8]) -> Result<Option<Oid>, ProtoError> {
    if bytes.is_empty() { Ok(None) } else { oid(field, bytes).map(Some) }
}

/// The oids packed in a bytes field, in order.
pub fn oids(field: &'static str, bytes: &[u8]) -> Result<Vec<Oid>, ProtoError> {
    let (chunks, rest) = bytes.as_chunks::<20>();
    if !rest.is_empty() {
        return Err(ProtoError::ListLength { field, len: bytes.len(), expected: 20 });
    }
    Ok(chunks.iter().map(|raw| Oid::from_bytes(*raw)).collect())
}

/// Pack oids into a bytes field.
#[must_use]
pub fn pack_oids(oids: &[Oid]) -> Vec<u8> {
    let mut out = Vec::with_capacity(oids.len() * 20);
    for oid in oids {
        out.extend_from_slice(oid.as_bytes());
    }
    out
}

/// The have roots of a request, with the count checked.
pub fn have_roots(bytes: &[u8]) -> Result<Vec<Oid>, ProtoError> {
    let roots = oids("have_roots", bytes)?;
    if roots.len() > MAX_HAVE_ROOTS {
        return Err(ProtoError::TooManyHaveRoots { count: roots.len() });
    }
    Ok(roots)
}

/// The content ids of a `BlobBatch` or of the missing lists of a
/// `BlobChunk`: blob oids first, then LFS ids. An error names the fields
/// of a `BlobBatch` (`blob_oids`, `lfs_ids`) for either message.
pub fn content_ids(blob_oids: &[u8], lfs_ids: &[u8]) -> Result<Vec<ContentId>, ProtoError> {
    let (chunks, rest) = lfs_ids.as_chunks::<32>();
    if !rest.is_empty() {
        return Err(ProtoError::ListLength { field: "lfs_ids", len: lfs_ids.len(), expected: 32 });
    }
    let mut out: Vec<ContentId> =
        oids("blob_oids", blob_oids)?.into_iter().map(ContentId::Blob).collect();
    out.extend(chunks.iter().map(|raw| ContentId::Lfs(Sha256::from_bytes(*raw))));
    Ok(out)
}

/// Pack content ids into the two bytes fields of a `BlobBatch`: blob
/// oids, LFS ids. Order within each kind is kept.
#[must_use]
pub fn pack_content_ids(ids: &[ContentId]) -> (Vec<u8>, Vec<u8>) {
    let (mut blobs, mut lfs) = (Vec::new(), Vec::new());
    for id in ids {
        match id {
            ContentId::Blob(oid) => blobs.extend_from_slice(oid.as_bytes()),
            ContentId::Lfs(sha256) => lfs.extend_from_slice(sha256.as_bytes()),
        }
    }
    (blobs, lfs)
}

#[cfg(test)]
mod tests {
    use prost::Message;

    use super::*;

    #[test]
    fn ids_pack_and_unpack() {
        let a = Oid::from_bytes([1; 20]);
        let b = Oid::from_bytes([2; 20]);
        let lfs = Sha256::from_bytes([3; 32]);
        assert_eq!(oids("x", &pack_oids(&[a, b])).unwrap(), [a, b]);
        assert_eq!(oid("x", a.as_bytes()).unwrap(), a);
        assert_eq!(optional_oid("x", &[]).unwrap(), None);
        assert!(matches!(oid("x", &[0; 19]), Err(ProtoError::IdLength { len: 19, .. })));
        assert!(matches!(oids("x", &[0; 21]), Err(ProtoError::ListLength { .. })));
        let ids = [ContentId::Lfs(lfs), ContentId::Blob(a), ContentId::Blob(b)];
        let (blobs, lfs_ids) = pack_content_ids(&ids);
        assert_eq!(
            content_ids(&blobs, &lfs_ids).unwrap(),
            [ContentId::Blob(a), ContentId::Blob(b), ContentId::Lfs(lfs)]
        );
        assert!(content_ids(&[], &[0; 31]).is_err());
        assert!(matches!(
            have_roots(&[0; 20 * 17]),
            Err(ProtoError::TooManyHaveRoots { count: 17 })
        ));
    }

    /// "A bytes field of the wrong length is a `ProtoError`, never a
    /// truncated id": every helper, at every length from 0 to past its
    /// limits. A helper that cut, skipped or defaulted would answer `Ok`
    /// at a length where this demands the error, with the field and the
    /// length in it.
    #[test]
    fn a_bytes_field_of_any_wrong_length_is_an_error() {
        for len in 0..=(20 * (MAX_HAVE_ROOTS + 2)) {
            let bytes: Vec<u8> = (0..len).map(|at| u8::try_from(at % 251).unwrap()).collect();
            let one = ProtoError::IdLength { field: "x", len, expected: 20 };
            let list = |field, expected| ProtoError::ListLength { field, len, expected };

            let got = oid("x", &bytes).map(|id| id.as_bytes().to_vec());
            assert_eq!(got, if len == 20 { Ok(bytes.clone()) } else { Err(one) });

            let got = optional_oid("x", &bytes).map(|id| id.map(|id| id.as_bytes().to_vec()));
            let want = match len {
                0 => Ok(None),
                20 => Ok(Some(bytes.clone())),
                _ => Err(one),
            };
            assert_eq!(got, want);

            let got = oids("x", &bytes).map(|ids| (ids.len(), pack_oids(&ids)));
            let want =
                if len % 20 == 0 { Ok((len / 20, bytes.clone())) } else { Err(list("x", 20)) };
            assert_eq!(got, want);

            let got = have_roots(&bytes).map(|roots| pack_oids(&roots));
            let want = if len % 20 != 0 {
                Err(list("have_roots", 20))
            } else if len / 20 > MAX_HAVE_ROOTS {
                Err(ProtoError::TooManyHaveRoots { count: len / 20 })
            } else {
                Ok(bytes.clone())
            };
            assert_eq!(got, want);

            let got = content_ids(&bytes, &[]).map(|ids| (ids.len(), pack_content_ids(&ids)));
            let want = if len % 20 == 0 {
                Ok((len / 20, (bytes.clone(), Vec::new())))
            } else {
                Err(list("blob_oids", 20))
            };
            assert_eq!(got, want);

            let got = content_ids(&[], &bytes).map(|ids| (ids.len(), pack_content_ids(&ids)));
            let want = if len % 32 == 0 {
                Ok((len / 32, (Vec::new(), bytes.clone())))
            } else {
                Err(list("lfs_ids", 32))
            };
            assert_eq!(got, want);
        }
        // A good list beside a bad one is still an error.
        assert!(content_ids(&[0; 40], &[0; 33]).is_err());
        assert!(content_ids(&[0; 41], &[0; 64]).is_err());
    }

    /// Both ends must hold the same value of each of these, and the
    /// chunk sizes are what B-MISS-REQUESTS and B-COLD-FETCH-REQUESTS
    /// assume. The wire lock does not cover them, so each is stated
    /// here: a changed value fails until this line changes with it, which
    /// a reviewer sees.
    #[test]
    fn the_shared_limits_and_metadata_names_are_pinned() {
        let numbers: [(&str, u64, u64); 9] = [
            ("PROTOCOL_VERSION", u64::from(PROTOCOL_VERSION), 1),
            ("MAX_MESSAGE_BYTES", MAX_MESSAGE_BYTES as u64, 67_108_864),
            ("CHUNK_BYTES", CHUNK_BYTES as u64, 262_144),
            ("SEGMENT_CHUNK_BYTES", SEGMENT_CHUNK_BYTES as u64, 1_048_576),
            ("H2_STREAM_WINDOW", u64::from(H2_STREAM_WINDOW), 4_194_304),
            ("H2_CONNECTION_WINDOW", u64::from(H2_CONNECTION_WINDOW), 16_777_216),
            ("MAX_STREAM_ID_BYTES", MAX_STREAM_ID_BYTES as u64, 64),
            ("MAX_HAVE_ROOTS", MAX_HAVE_ROOTS as u64, 16),
            ("MAX_BLOB_STREAMS", MAX_BLOB_STREAMS as u64, 4),
        ];
        for (name, value, pinned) in numbers {
            assert_eq!(value, pinned, "{name}");
        }
        let names: [(&str, &str, &str); 5] = [
            ("META_PROTOCOL_VERSION", META_PROTOCOL_VERSION, "hr-protocol-version"),
            ("META_ACCEPT_STORE_FORMAT", META_ACCEPT_STORE_FORMAT, "hr-accept-store-format"),
            ("META_REFUSED", META_REFUSED, "hr-refused"),
            ("REFUSED_VERSION", REFUSED_VERSION, "version"),
            ("REFUSED_STREAM", REFUSED_STREAM, "stream"),
        ];
        for (name, value, pinned) in names {
            assert_eq!(value, pinned, "{name}");
        }
        // The schema's header and comments state the same names and limits.
        let schema = include_str!("../proto/hyperrepo/v1/hyperrepo.proto");
        for stated in [
            "hr-protocol-version",
            "hr-accept-store-format",
            "hr-refused: version",
            "hr-refused: stream",
            "at most 16",
            "at most 64",
            "at most four streams",
        ] {
            assert!(schema.contains(stated), "the schema no longer says {stated:?}");
        }
    }

    /// The schema's header: "a message in which the receiver finds no
    /// part it knows is an error that ends the transfer". This is how
    /// such a message looks to this build: the part is absent, and the
    /// receiver (hr-fetch) must refuse it. Field 4 is no part of either
    /// chunk today.
    #[test]
    fn a_chunk_with_a_part_this_build_does_not_know_decodes_with_no_part() {
        // Field 4, length-delimited, three bytes.
        let unknown_part = [0x22, 0x03, 1, 2, 3];
        assert_eq!(v1::TreeChunk::decode(&unknown_part[..]).unwrap(), v1::TreeChunk { part: None });
        assert_eq!(
            v1::SegmentChunk::decode(&unknown_part[..]).unwrap(),
            v1::SegmentChunk { part: None }
        );
        // An enum value this build does not know is kept as its number
        // and names no state: the receiver reads it as unspecified.
        let grant =
            v1::LeaseGrant { commit: Vec::new().into(), state: 99, kept_until_unix_secs: 0 };
        let back = v1::LeaseGrant::decode(grant.encode_to_vec().as_slice()).unwrap();
        assert_eq!(back.state, 99);
        assert!(v1::LeaseState::try_from(back.state).is_err());
        assert_eq!(v1::LeaseState::try_from(0).ok(), Some(v1::LeaseState::Unspecified));
    }
}
