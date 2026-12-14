//! The round-trip property of the wire encoding, for every message.
//!
//! For each message of `hyperrepo.v1`, many generated values are
//! encoded and decoded: the decoded value equals the original, the
//! encoder's length forecast equals the bytes written, and encoding the
//! decoded value gives the same bytes again. The schema is compiled
//! here as well, and the test fails when it holds a message that has no
//! generator below: "every message" is checked, not claimed.
//!
//! Each generator names every field of its message, so a field added
//! to the schema does not compile here until it is generated.
//!
//! The values come from a small seeded generator of this file, not from
//! `proptest`: a new dev-dependency changes `Cargo.lock`, which is
//! outside this crate. A failure names the message, the seed and the
//! case, and runs again the same way.

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::path::Path;

use hr_proto::v1;
use prost::Message;
use prost::bytes::Bytes;

/// Cases per message.
const CASES: u64 = 2_000;

/// The seed of the run. Fixed: the test is the same on every run.
const SEED: u64 = 0x4852_5052_4f54_4f31;

/// A deterministic generator (splitmix64) with a taste for edge values.
struct Gen(u64);

impl Gen {
    fn next(&mut self) -> u64 {
        self.0 = self.0.wrapping_add(0x9e37_79b9_7f4a_7c15);
        let mut z = self.0;
        z = (z ^ (z >> 30)).wrapping_mul(0xbf58_476d_1ce4_e5b9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94d0_49bb_1331_11eb);
        z ^ (z >> 31)
    }

    fn below(&mut self, limit: u64) -> u64 {
        self.next() % limit
    }

    /// Zero (the proto3 default, which is not written), the ends of the
    /// range, every varint length, and anything.
    fn u64(&mut self) -> u64 {
        match self.below(6) {
            0 => 0,
            1 => u64::MAX,
            2 => self.below(130),
            3 => 1 << self.below(64),
            _ => self.next(),
        }
    }

    fn u32(&mut self) -> u32 {
        let [a, b, c, d, ..] = self.u64().to_le_bytes();
        u32::from_le_bytes([a, b, c, d])
    }

    /// An enum field: the default, a value some version may define, a
    /// negative one (ten bytes on the wire), anything.
    fn enumeration(&mut self) -> i32 {
        match self.below(4) {
            0 => 0,
            1 => i32::try_from(self.below(8)).unwrap(),
            2 => -1,
            _ => {
                let [a, b, c, d, ..] = self.next().to_le_bytes();
                i32::from_le_bytes([a, b, c, d])
            }
        }
    }

    fn bool(&mut self) -> bool {
        self.below(2) == 1
    }

    /// A length: empty, short, and around the points where the length
    /// prefix grows by a byte (127 and 16,383).
    fn len(&mut self) -> usize {
        let len = match self.below(10) {
            0 => 0,
            1 => 126 + self.below(4),
            2 => 16_382 + self.below(4),
            _ => self.below(70),
        };
        usize::try_from(len).unwrap()
    }

    fn bytes(&mut self) -> Bytes {
        let len = self.len();
        (0..len).map(|_| self.next().to_le_bytes()[0]).collect::<Vec<u8>>().into()
    }

    /// Valid UTF-8 of one to four bytes per character, with NUL and
    /// control characters: a proto3 `string` carries all of them.
    fn string(&mut self) -> String {
        const PALETTE: [char; 12] =
            ['a', 'Z', '0', '/', ' ', '\0', '\n', '\u{7f}', '\u{e9}', '\u{20ac}', '\u{1f600}', '"'];
        let len = self.len().min(300);
        (0..len).map(|_| PALETTE[usize::try_from(self.below(12)).unwrap()]).collect()
    }

    fn list<T>(&mut self, item: impl Fn(&mut Gen) -> T) -> Vec<T> {
        let len = if self.below(4) == 0 { 0 } else { self.below(5) };
        (0..len).map(|_| item(self)).collect()
    }
}

fn server_info(g: &mut Gen) -> v1::ServerInfo {
    v1::ServerInfo {
        protocol_version: g.u32(),
        store_format_version: g.u32(),
        mirror_url: g.string(),
        server_version: g.string(),
    }
}

fn resolve_ref_request(g: &mut Gen) -> v1::ResolveRefRequest {
    v1::ResolveRefRequest {
        repository: g.string(),
        refs: g.list(Gen::string),
        commits: g.bytes(),
        ingest: g.bool(),
    }
}

fn resolved(g: &mut Gen) -> v1::Resolved {
    v1::Resolved {
        r#ref: g.string(),
        commit: g.bytes(),
        root_tree: g.bytes(),
        state: g.enumeration(),
        refusal: g.string(),
    }
}

fn resolve_ref_response(g: &mut Gen) -> v1::ResolveRefResponse {
    v1::ResolveRefResponse {
        server: if g.bool() { Some(server_info(g)) } else { None },
        items: g.list(resolved),
    }
}

fn watch_refs_request(g: &mut Gen) -> v1::WatchRefsRequest {
    v1::WatchRefsRequest { repository: g.string(), patterns: g.list(Gen::string), cursor: g.u64() }
}

fn ref_event(g: &mut Gen) -> v1::RefEvent {
    v1::RefEvent {
        cursor: g.u64(),
        r#ref: g.string(),
        old_commit: g.bytes(),
        new_commit: g.bytes(),
        root_tree: g.bytes(),
        ingested_unix_ms: g.u64(),
        reset: g.bool(),
    }
}

fn get_trees_request(g: &mut Gen) -> v1::GetTreesRequest {
    v1::GetTreesRequest {
        repository: g.string(),
        root_tree: g.bytes(),
        have_roots: g.bytes(),
        commit: g.bytes(),
    }
}

fn tree_records(g: &mut Gen) -> v1::TreeRecords {
    v1::TreeRecords { records: g.list(Gen::bytes) }
}

fn trees_done(g: &mut Gen) -> v1::TreesDone {
    v1::TreesDone { records: g.u64(), aux_blobs: g.u64() }
}

fn tree_chunk(g: &mut Gen) -> v1::TreeChunk {
    use v1::tree_chunk::Part;
    let part = match g.below(4) {
        0 => None,
        1 => Some(Part::Trees(tree_records(g))),
        2 => Some(Part::AuxFrames(g.bytes())),
        _ => Some(Part::Done(trees_done(g))),
    };
    v1::TreeChunk { part }
}

fn blob_batch(g: &mut Gen) -> v1::BlobBatch {
    v1::BlobBatch {
        repository: g.string(),
        batch_id: g.u64(),
        blob_oids: g.bytes(),
        lfs_ids: g.bytes(),
    }
}

fn blob_chunk(g: &mut Gen) -> v1::BlobChunk {
    v1::BlobChunk {
        batch_id: g.u64(),
        frames: g.bytes(),
        missing_blob_oids: g.bytes(),
        missing_lfs_ids: g.bytes(),
        last: g.bool(),
    }
}

fn get_segments_request(g: &mut Gen) -> v1::GetSegmentsRequest {
    v1::GetSegmentsRequest {
        repository: g.string(),
        root_tree: g.bytes(),
        have_roots: g.bytes(),
        mode: g.enumeration(),
        offset: g.u64(),
        stream_id: g.bytes(),
    }
}

fn segments_begin(g: &mut Gen) -> v1::SegmentsBegin {
    v1::SegmentsBegin { stream_id: g.bytes() }
}

fn segments_done(g: &mut Gen) -> v1::SegmentsDone {
    v1::SegmentsDone { frames: g.u64(), bytes: g.u64() }
}

fn segment_chunk(g: &mut Gen) -> v1::SegmentChunk {
    use v1::segment_chunk::Part;
    let part = match g.below(4) {
        0 => None,
        1 => Some(Part::Frames(g.bytes())),
        2 => Some(Part::Done(segments_done(g))),
        _ => Some(Part::Begin(segments_begin(g))),
    };
    v1::SegmentChunk { part }
}

fn lease_request(g: &mut Gen) -> v1::LeaseRequest {
    v1::LeaseRequest {
        repository: g.string(),
        node: g.string(),
        commits: g.bytes(),
        duration_secs: g.u64(),
    }
}

fn lease_grant(g: &mut Gen) -> v1::LeaseGrant {
    v1::LeaseGrant { commit: g.bytes(), state: g.enumeration(), kept_until_unix_secs: g.u64() }
}

fn lease_response(g: &mut Gen) -> v1::LeaseResponse {
    v1::LeaseResponse { grants: g.list(lease_grant) }
}

/// The property for one value and the bytes said to encode it.
fn check<M>(message: &M, wire: &[u8]) -> Result<(), String>
where
    M: Message + Default + PartialEq + std::fmt::Debug,
{
    if wire.len() != message.encoded_len() {
        return Err(format!("{} bytes, forecast {}", wire.len(), message.encoded_len()));
    }
    let back = M::decode(wire).map_err(|error| error.to_string())?;
    if &back != message {
        return Err(format!("decoded {back:?}, encoded {message:?}"));
    }
    if back.encode_to_vec() != wire {
        return Err("the decoded value encodes to other bytes".to_owned());
    }
    Ok(())
}

/// Run the property for one message and record its name, which is the
/// last segment of the Rust type's path: prost keeps the schema's name.
fn round_trips<M>(generate: impl Fn(&mut Gen) -> M, covered: &mut BTreeSet<String>)
where
    M: Message + Default + PartialEq + std::fmt::Debug,
{
    let name = std::any::type_name::<M>().rsplit("::").next().unwrap().to_owned();
    // A seed per message, so that a new message does not move the cases
    // of the others.
    let seed = name.bytes().fold(SEED, |seed, byte| seed.rotate_left(7) ^ u64::from(byte));
    let mut g = Gen(seed);
    // The default value is the empty message, both ways.
    assert_eq!(check(&M::default(), &[]), Ok(()), "{name}: the default value");
    let mut distinct = BTreeSet::new();
    for case in 0..CASES {
        let message = generate(&mut g);
        let wire = message.encode_to_vec();
        assert_eq!(check(&message, &wire), Ok(()), "{name}, seed {seed:#x}, case {case}");
        distinct.insert(wire);
    }
    // The generator is not stuck on one value.
    assert!(distinct.len() > 20, "{name}: only {} distinct encodings", distinct.len());
    assert!(covered.insert(name.clone()), "{name} is generated twice");
}

/// Every message name of the compiled schema, nested ones with their
/// outer name.
fn schema_messages() -> BTreeSet<String> {
    fn walk(prefix: &str, message: &prost_types::DescriptorProto, out: &mut BTreeSet<String>) {
        let name = format!("{prefix}{}", message.name());
        for nested in &message.nested_type {
            walk(&format!("{name}."), nested, out);
        }
        out.insert(name);
    }
    let proto = Path::new(env!("CARGO_MANIFEST_DIR")).join("proto");
    let set = protox::compile(["hyperrepo/v1/hyperrepo.proto"], [&proto]).unwrap();
    let mut out = BTreeSet::new();
    for file in &set.file {
        assert_eq!(file.package(), "hyperrepo.v1");
        for message in &file.message_type {
            walk("", message, &mut out);
        }
    }
    out
}

#[test]
fn every_message_round_trips() {
    let mut covered = BTreeSet::new();
    round_trips(server_info, &mut covered);
    round_trips(resolve_ref_request, &mut covered);
    round_trips(resolved, &mut covered);
    round_trips(resolve_ref_response, &mut covered);
    round_trips(watch_refs_request, &mut covered);
    round_trips(ref_event, &mut covered);
    round_trips(get_trees_request, &mut covered);
    round_trips(tree_records, &mut covered);
    round_trips(trees_done, &mut covered);
    round_trips(tree_chunk, &mut covered);
    round_trips(blob_batch, &mut covered);
    round_trips(blob_chunk, &mut covered);
    round_trips(get_segments_request, &mut covered);
    round_trips(segments_begin, &mut covered);
    round_trips(segments_done, &mut covered);
    round_trips(segment_chunk, &mut covered);
    round_trips(lease_request, &mut covered);
    round_trips(lease_grant, &mut covered);
    round_trips(lease_response, &mut covered);
    let schema = schema_messages();
    assert_eq!(covered, schema, "the messages generated here are not the schema's messages");
    assert_eq!(schema.len(), 19);
}

/// The check of the checker: the property refuses bytes that are not
/// the encoding of the value.
#[test]
fn the_property_refuses_bytes_that_do_not_encode_the_value() {
    let value = v1::TreesDone { records: 1, aux_blobs: 2 };
    let wire = value.encode_to_vec();
    assert_eq!(wire, [0x08, 1, 0x10, 2]);
    assert_eq!(check(&value, &wire), Ok(()));
    // Another value of the same length.
    assert!(check(&value, &[0x08, 2, 0x10, 1]).is_err());
    // The same value with its fields in another order: it decodes to an
    // equal value and is not what the encoder writes.
    assert_eq!(v1::TreesDone::decode(&[0x10, 2, 0x08, 1][..]).unwrap(), value);
    assert!(check(&value, &[0x10, 2, 0x08, 1]).is_err());
    // Cut short, and with a field the message does not have.
    assert!(check(&value, &wire[..3]).is_err());
    assert!(check(&value, &[0x08, 1, 0x10, 2, 0x18, 0]).is_err());
    // Bytes that are no message.
    assert!(check(&value, &[0x08, 1, 0x10, 0x80]).is_err());
    // Every generated value, with its last byte cut off.
    let mut g = Gen(SEED);
    for _ in 0..500 {
        let event = ref_event(&mut g);
        let wire = event.encode_to_vec();
        if let Some((_, cut)) = wire.split_last() {
            assert!(check(&event, cut).is_err(), "{event:?}");
        }
    }
}
