//! The breaking-change gate of the schema.
//!
//! `proto/hyperrepo/v1/wire.lock` lists every field, enum value and
//! method of the schema with its number and type. This test compiles the
//! schema and fails:
//!
//! - when a locked line is gone or changed: a field renumbered, retyped,
//!   renamed or removed breaks old peers;
//! - when a oneof that the lock knows has a part the lock does not: the
//!   schema's header says a stream message with a oneof may only gain
//!   parts in a new package, because an old peer finds no part it knows
//!   in such a message;
//! - when the schema holds any other line the lock does not: an
//!   addition must be recorded.
//!
//! `HR_PROTO_BLESS=1 cargo test -p hr-proto --test wire_lock` records
//! additions of the third kind. It only adds, and it never records a new
//! part of a locked oneof: a breaking change stays red until the lock is
//! edited by hand, which a reviewer sees.
//!
//! The tests below the gate feed it schemas that break each rule and
//! require it to refuse them (R-TEST-CHECK-THE-CHECKER).

// Helpers of an integration test are test code.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

use std::collections::BTreeSet;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU32, Ordering};

use prost_types::{DescriptorProto, FileDescriptorSet};

fn message_lines(prefix: &str, message: &DescriptorProto, out: &mut BTreeSet<String>) {
    let name = format!("{prefix}.{}", message.name());
    for field in &message.field {
        let oneof = field.oneof_index.map_or(String::new(), |index| {
            format!(" oneof={}", message.oneof_decl[usize::try_from(index).unwrap()].name())
        });
        let line = format!(
            "field {name}.{} = {} {:?} {:?} {}{oneof}",
            field.name(),
            field.number(),
            field.label(),
            field.r#type(),
            field.type_name(),
        );
        out.insert(line.split_whitespace().collect::<Vec<_>>().join(" "));
    }
    for nested in &message.nested_type {
        message_lines(&name, nested, out);
    }
    for nested in &message.enum_type {
        for value in &nested.value {
            out.insert(format!(
                "enum {name}.{}.{} = {}",
                nested.name(),
                value.name(),
                value.number()
            ));
        }
    }
}

fn schema_lines(set: &FileDescriptorSet) -> BTreeSet<String> {
    let mut out = BTreeSet::new();
    for file in &set.file {
        let package = file.package();
        for message in &file.message_type {
            message_lines(package, message, &mut out);
        }
        for item in &file.enum_type {
            for value in &item.value {
                out.insert(format!(
                    "enum {package}.{}.{} = {}",
                    item.name(),
                    value.name(),
                    value.number()
                ));
            }
        }
        for service in &file.service {
            for method in &service.method {
                out.insert(format!(
                    "rpc {package}.{}.{}({}{}) returns ({}{})",
                    service.name(),
                    method.name(),
                    if method.client_streaming() { "stream " } else { "" },
                    method.input_type(),
                    if method.server_streaming() { "stream " } else { "" },
                    method.output_type(),
                ));
            }
        }
    }
    out
}

/// The message and the oneof of a field line, for a field that is a
/// part of a oneof.
fn oneof_of(line: &str) -> Option<(&str, &str)> {
    let (field, oneof) = line.strip_prefix("field ")?.rsplit_once(" oneof=")?;
    let (name, _) = field.split_once(" = ")?;
    let (message, _) = name.rsplit_once('.')?;
    Some((message, oneof))
}

/// What the comparison of a schema with the lock found.
#[derive(Debug, Default, PartialEq, Eq)]
struct Findings {
    /// Locked lines the schema no longer has: something was removed or
    /// changed.
    lost: Vec<String>,
    /// Parts the schema added to a oneof that the lock already knows.
    new_parts: Vec<String>,
    /// Every other line the lock does not hold yet.
    unrecorded: Vec<String>,
}

impl Findings {
    fn of(now: &BTreeSet<String>, locked: &BTreeSet<String>) -> Findings {
        let known: BTreeSet<(&str, &str)> =
            locked.iter().filter_map(|line| oneof_of(line)).collect();
        let (new_parts, unrecorded): (Vec<String>, Vec<String>) = now
            .difference(locked)
            .cloned()
            .partition(|line| oneof_of(line).is_some_and(|oneof| known.contains(&oneof)));
        Findings { lost: locked.difference(now).cloned().collect(), new_parts, unrecorded }
    }

    /// Why the gate is red, if it is. `bless` is whether this run
    /// records additions.
    fn refusal(&self, bless: bool) -> Option<String> {
        if !self.lost.is_empty() {
            return Some(format!(
                "the schema no longer has these locked lines (a breaking change needs a new \
                 package): {:#?}",
                self.lost
            ));
        }
        if !self.new_parts.is_empty() {
            return Some(format!(
                "a oneof that is locked gained a part. An old peer finds no part it knows in \
                 such a message and must end the transfer, so this needs a new package (see the \
                 schema's header); HR_PROTO_BLESS does not record it: {:#?}",
                self.new_parts
            ));
        }
        if !bless && !self.unrecorded.is_empty() {
            return Some(format!(
                "the schema has lines that wire.lock does not; record them with \
                 HR_PROTO_BLESS=1: {:#?}",
                self.unrecorded
            ));
        }
        None
    }

    /// The lock after a bless: what it held, and the additions that may
    /// be recorded.
    fn blessed(&self, locked: &BTreeSet<String>) -> BTreeSet<String> {
        locked.iter().chain(&self.unrecorded).cloned().collect()
    }
}

fn proto_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("proto")
}

fn lock_path() -> PathBuf {
    proto_dir().join("hyperrepo/v1/wire.lock")
}

/// The lines of the lock file. A missing file is an empty lock: every
/// line of the schema is then unrecorded and the gate is red.
fn locked_lines() -> BTreeSet<String> {
    std::fs::read_to_string(lock_path())
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(str::to_owned)
        .collect()
}

#[test]
fn the_schema_only_grows() {
    let set = protox::compile(["hyperrepo/v1/hyperrepo.proto"], [proto_dir()]).unwrap();
    let now = schema_lines(&set);
    let locked = locked_lines();
    let findings = Findings::of(&now, &locked);
    let bless = std::env::var_os("HR_PROTO_BLESS").is_some();

    if bless {
        let mut text = String::from(
            "# Every field, enum value and method of hyperrepo.v1. Written by\n\
             # HR_PROTO_BLESS=1 cargo test -p hr-proto --test wire_lock, which only adds.\n",
        );
        for line in findings.blessed(&locked) {
            text.push_str(&line);
            text.push('\n');
        }
        std::fs::write(lock_path(), text).unwrap();
    }

    if let Some(refusal) = findings.refusal(bless) {
        panic!("{refusal}");
    }
    assert!(now.len() > 60, "the walk found only {} lines", now.len());
}

/// The lines of the real schema after `edit`, compiled in a directory of
/// its own. `edit` must change the text.
fn edited(edit: impl Fn(&str) -> String) -> BTreeSet<String> {
    static NEXT: AtomicU32 = AtomicU32::new(0);
    let source = proto_dir().join("hyperrepo/v1/hyperrepo.proto");
    let text = std::fs::read_to_string(source).unwrap();
    let changed = edit(&text);
    assert_ne!(changed, text, "the edit changed nothing");
    let root = std::env::temp_dir().join(format!(
        "hr-proto-lock-{}-{}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed)
    ));
    let dir = root.join("hyperrepo/v1");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::write(dir.join("hyperrepo.proto"), changed).unwrap();
    let set = protox::compile(["hyperrepo/v1/hyperrepo.proto"], [&root]);
    std::fs::remove_dir_all(&root).unwrap();
    schema_lines(&set.unwrap())
}

/// Replace the one occurrence of `from`.
fn swap(from: &'static str, to: &'static str) -> impl Fn(&str) -> String {
    move |text| {
        assert_eq!(text.matches(from).count(), 1, "{from:?} is not unique in the schema");
        text.replace(from, to)
    }
}

/// The gate's verdict on an edited schema, against the real lock: the
/// findings, whether a plain run is red, and whether a run after a bless
/// (with the lock that bless wrote) is still red.
fn verdict(edit: impl Fn(&str) -> String) -> (Findings, bool, bool) {
    let locked = locked_lines();
    let now = edited(edit);
    let findings = Findings::of(&now, &locked);
    let plain = findings.refusal(false).is_some();
    let blessed = findings.blessed(&locked);
    let after_bless =
        findings.refusal(true).is_some() || Findings::of(&now, &blessed).refusal(false).is_some();
    (findings, plain, after_bless)
}

#[test]
fn the_gate_is_green_for_the_schema_as_it_is_and_for_a_change_of_comments() {
    let locked = locked_lines();
    let set = protox::compile(["hyperrepo/v1/hyperrepo.proto"], [proto_dir()]).unwrap();
    assert_eq!(Findings::of(&schema_lines(&set), &locked), Findings::default());
    let (findings, plain, after_bless) =
        verdict(swap("// The node's name.", "// The name of the node."));
    assert_eq!((findings, plain, after_bless), (Findings::default(), false, false));
    // An empty lock is red until blessed: a lost lock file is seen.
    let empty = Findings::of(&schema_lines(&set), &BTreeSet::new());
    assert_eq!(empty.unrecorded.len(), locked.len());
    assert!(empty.refusal(false).is_some() && empty.refusal(true).is_none());
}

#[test]
fn the_gate_refuses_every_removal_and_change_with_or_without_a_bless() {
    let breaking: [(&str, &'static str, &'static str); 13] = [
        ("a field removed", "  bool ingest = 4;\n", ""),
        ("a field renumbered", "bool ingest = 4;", "bool ingest = 5;"),
        ("a field renamed", "uint64 cursor = 3;", "uint64 position = 3;"),
        (
            "a field retyped",
            "UNKNOWN for a ref.\n  bytes commit = 2;",
            "UNKNOWN for a ref.\n  string commit = 2;",
        ),
        ("a repeated field made single", "repeated string refs = 2;", "string refs = 2;"),
        ("a single field made repeated", "uint64 batch_id = 2;", "repeated uint64 batch_id = 2;"),
        ("an enum value removed", "  INGEST_STATE_REFUSED = 4;\n", ""),
        ("an enum value renumbered", "INGEST_STATE_REFUSED = 4;", "INGEST_STATE_REFUSED = 5;"),
        ("an enum value renamed", "LEASE_STATE_GRANTED = 1;", "LEASE_STATE_KEPT = 1;"),
        ("a method removed", "  rpc Lease(LeaseRequest) returns (LeaseResponse);\n", ""),
        (
            "a stream made a single reply",
            "rpc GetTrees(GetTreesRequest) returns (stream TreeChunk);",
            "rpc GetTrees(GetTreesRequest) returns (TreeChunk);",
        ),
        (
            "a single request made a stream",
            "rpc Lease(LeaseRequest)",
            "rpc Lease(stream LeaseRequest)",
        ),
        ("a method's request type changed", "rpc Lease(LeaseRequest)", "rpc Lease(LeaseGrant)"),
    ];
    for (what, from, to) in breaking {
        let (findings, plain, after_bless) = verdict(swap(from, to));
        assert!(!findings.lost.is_empty(), "{what}: no locked line was lost: {findings:?}");
        assert!(plain && after_bless, "{what}: plain red {plain}, red after a bless {after_bless}");
    }
    // A part moved out of its oneof, a message renamed, the package
    // renamed: each loses locked lines.
    type Edit = Box<dyn Fn(&str) -> String>;
    let edits: Vec<(&str, Edit)> = vec![
        (
            "a part moved out of its oneof",
            Box::new(|text: &str| {
                let part =
                    "    // The first message, before any frames.\n    SegmentsBegin begin = 3;\n";
                let field = "message SegmentChunk {\n  SegmentsBegin begin = 3;\n";
                swap("message SegmentChunk {\n", field)(&swap(part, "")(text))
            }),
        ),
        ("a message renamed", Box::new(|text: &str| text.replace("TreesDone", "TreesEnd"))),
        ("the package renamed", Box::new(swap("package hyperrepo.v1;", "package hyperrepo.v2;"))),
    ];
    for (what, edit) in edits {
        let (findings, plain, after_bless) = verdict(edit);
        assert!(!findings.lost.is_empty(), "{what}: no locked line was lost: {findings:?}");
        assert!(plain && after_bless, "{what}: plain red {plain}, red after a bless {after_bless}");
    }
}

#[test]
fn the_gate_refuses_a_new_part_of_a_locked_oneof_with_or_without_a_bless() {
    for (what, from, to, line) in [
        (
            "TreeChunk gains a part",
            "    TreesDone done = 3;\n",
            "    TreesDone done = 3;\n    bytes delta_frames = 4;\n",
            "field hyperrepo.v1.TreeChunk.delta_frames = 4 Optional Bytes oneof=part",
        ),
        (
            "TreeChunk gains a message part",
            "    TreesDone done = 3;\n",
            "    TreesDone done = 3;\n    TreeRecords more_trees = 4;\n",
            "field hyperrepo.v1.TreeChunk.more_trees = 4 Optional Message .hyperrepo.v1.TreeRecords \
             oneof=part",
        ),
        (
            "SegmentChunk gains a part",
            "    SegmentsBegin begin = 3;\n",
            "    SegmentsBegin begin = 3;\n    bytes index = 4;\n",
            "field hyperrepo.v1.SegmentChunk.index = 4 Optional Bytes oneof=part",
        ),
    ] {
        let (findings, plain, after_bless) = verdict(swap(from, to));
        let expected =
            Findings { lost: Vec::new(), new_parts: vec![line.to_owned()], unrecorded: Vec::new() };
        assert_eq!(findings, expected, "{what}");
        assert!(plain && after_bless, "{what}: plain red {plain}, red after a bless {after_bless}");
        // A bless writes the lock it found: the part is not recorded.
        assert_eq!(findings.blessed(&locked_lines()), locked_lines(), "{what}");
    }
}

#[test]
fn the_gate_wants_an_allowed_addition_recorded_and_is_green_after_the_bless() {
    for (what, from, to, lines) in [
        (
            "a new field",
            "bool reset = 7;",
            "bool reset = 7;\n  uint64 lag_ms = 8;",
            vec!["field hyperrepo.v1.RefEvent.lag_ms = 8 Optional Uint64"],
        ),
        (
            "a new enum value",
            "INGEST_STATE_REFUSED = 4;",
            "INGEST_STATE_REFUSED = 4;\n  INGEST_STATE_QUEUED = 5;",
            vec!["enum hyperrepo.v1.IngestState.INGEST_STATE_QUEUED = 5"],
        ),
        (
            "a new method with new messages, one with a oneof of its own",
            "message LeaseResponse {",
            "message PingRequest {\n  oneof kind {\n    uint64 number = 1;\n    bytes text = 2;\n  }\n}\n\
             message PingResponse {}\n\
             service Probe {\n  rpc Ping(PingRequest) returns (PingResponse);\n}\n\
             message LeaseResponse {",
            vec![
                "field hyperrepo.v1.PingRequest.number = 1 Optional Uint64 oneof=kind",
                "field hyperrepo.v1.PingRequest.text = 2 Optional Bytes oneof=kind",
                "rpc hyperrepo.v1.Probe.Ping(.hyperrepo.v1.PingRequest) returns \
                 (.hyperrepo.v1.PingResponse)",
            ],
        ),
    ] {
        let (findings, plain, after_bless) = verdict(swap(from, to));
        let expected = Findings {
            lost: Vec::new(),
            new_parts: Vec::new(),
            unrecorded: lines.into_iter().map(str::to_owned).collect(),
        };
        assert_eq!(findings, expected, "{what}");
        assert!(
            plain && !after_bless,
            "{what}: plain red {plain}, red after a bless {after_bless}"
        );
    }
}
