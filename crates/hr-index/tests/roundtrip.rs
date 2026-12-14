//! Round trip: what the writer writes, the reader reads back unchanged,
//! for random trees, with and without a token and with either trailer.
//!
//! The reference model is a nested map. Its flattening by plain byte
//! order of full paths is what the index must hold, and its recursive
//! file counts are what the cache-tree must hold. Neither uses the
//! writer's own bookkeeping.

// Test helpers outside `#[test]` functions may unwrap too: any failure here
// is a test failure.
#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)]

mod common;

use std::collections::BTreeMap;

use hr_core::{IndexStat, Mode, Oid, tree_order_cmp};
use hr_index::{
    Checksum, EntryFlags, Index, IndexWriter, ReadError, Session, Tail, Trailer, Version,
    WriteVersion,
};
use proptest::prelude::*;

use common::{cache_tree_of, entries_of, proptest_config, rewrite};

#[derive(Debug, Clone)]
enum Node {
    File(Mode, Oid, IndexStat),
    Dir(Oid, Tree),
}

type Tree = BTreeMap<Vec<u8>, Node>;

fn mode_of(node: &Node) -> Mode {
    match node {
        Node::File(mode, ..) => *mode,
        Node::Dir(..) => Mode::Tree,
    }
}

/// Reports the model to the writer as a walk over stored trees would:
/// depth first, each directory in git's tree order.
fn report(session: &mut Session<'_>, tree: &Tree) {
    let mut children: Vec<(&Vec<u8>, &Node)> = tree.iter().collect();
    children.sort_by(|a, b| tree_order_cmp(a.0, mode_of(a.1), b.0, mode_of(b.1)));
    for (name, node) in children {
        match node {
            Node::File(mode, oid, stat) => session.entry(name, *mode, oid, stat).unwrap(),
            Node::Dir(oid, below) => {
                session.enter_tree(name, oid).unwrap();
                report(session, below);
                session.leave_tree().unwrap();
            }
        }
    }
}

/// The model's files with full paths, and its directories with the number
/// of files below each.
fn flatten(
    tree: &Tree,
    prefix: &[u8],
    files: &mut Vec<(Vec<u8>, Mode, Oid, IndexStat)>,
    dirs: &mut BTreeMap<Vec<u8>, (u32, Oid)>,
) -> u32 {
    let mut count = 0;
    for (name, node) in tree {
        let path = if prefix.is_empty() { name.clone() } else { hr_core::path::join(prefix, name) };
        match node {
            Node::File(mode, oid, stat) => {
                files.push((path, *mode, *oid, *stat));
                count += 1;
            }
            Node::Dir(oid, below) => {
                let below_count = flatten(below, &path, files, dirs);
                dirs.insert(path, (below_count, *oid));
                count += below_count;
            }
        }
    }
    count
}

fn has_empty_dir(tree: &Tree) -> bool {
    tree.values().any(|node| match node {
        Node::File(..) => false,
        Node::Dir(_, below) => below.is_empty() || has_empty_dir(below),
    })
}

fn any_oid() -> impl Strategy<Value = Oid> {
    any::<[u8; 20]>().prop_map(Oid::from_bytes)
}

fn any_stat() -> impl Strategy<Value = IndexStat> {
    let word = || prop_oneof![Just(0u32), Just(u32::MAX), any::<u32>()];
    (word(), word(), word(), word(), word(), word(), word(), word(), word()).prop_map(
        |(ctime_sec, ctime_nsec, mtime_sec, mtime_nsec, dev, ino, uid, gid, size)| IndexStat {
            ctime_sec,
            ctime_nsec,
            mtime_sec,
            mtime_nsec,
            dev,
            ino,
            uid,
            gid,
            size,
        },
    )
}

/// Short names from few bytes, so that shared prefixes, names next to `/`
/// in byte order and names of different lengths are common; now and then
/// a name long enough to push a path past 4095 bytes.
fn any_name() -> impl Strategy<Value = Vec<u8>> {
    let byte = prop_oneof![
        6 => proptest::sample::select(b"ab.-0 A\xff\x80\x01".to_vec()),
        1 => (1u8..=255).prop_map(|b| if b == b'/' { b'_' } else { b }),
    ];
    let short = proptest::collection::vec(byte, 1..4);
    let long = (1500usize..2500).prop_map(|len| vec![b'L'; len]);
    prop_oneof![40 => short, 1 => long].prop_map(|mut name| {
        if name == b"." || name == b".." {
            name.push(b'd');
        }
        name
    })
}

fn any_file() -> impl Strategy<Value = Node> {
    let mode = proptest::sample::select(vec![
        Mode::Regular,
        Mode::Regular,
        Mode::Executable,
        Mode::Symlink,
        Mode::Gitlink,
    ]);
    (mode, any_oid(), any_stat()).prop_map(|(mode, oid, stat)| Node::File(mode, oid, stat))
}

fn any_tree() -> impl Strategy<Value = Tree> {
    let leaf = proptest::collection::btree_map(any_name(), any_file(), 0..12);
    leaf.prop_recursive(6, 256, 10, |inner| {
        let child = prop_oneof![
            1 => any_file(),
            1 => (any_oid(), inner).prop_map(|(oid, below)| Node::Dir(oid, below)),
        ];
        proptest::collection::btree_map(any_name(), child, 0..12)
    })
}

#[derive(Debug, Clone)]
struct Options {
    token: Option<Vec<u8>>,
    trailer: Trailer,
}

fn any_options() -> impl Strategy<Value = Options> {
    let token = proptest::option::of(proptest::collection::vec(1u8..=255, 1..40));
    (token, proptest::sample::select(vec![Trailer::Sha1, Trailer::Zero]))
        .prop_map(|(token, trailer)| Options { token, trailer })
}

fn write(writer: &mut IndexWriter, root: &Oid, tree: &Tree, options: &Options) -> Vec<u8> {
    let tail = Tail { fsmonitor_token: options.token.as_deref(), ..Tail::plain(options.trailer) };
    let mut session = writer.begin(WriteVersion::V4, root);
    report(&mut session, tree);
    session.finish(&tail).unwrap().to_vec()
}

/// The version 2 index of the model's files, written here from the
/// format's description: every path whole, each entry padded with NUL
/// bytes to a multiple of eight, no extension and no checksum. The writer
/// writes version 4 only; this is version 2 for the reader, from a second
/// hand.
fn version_2(files: &[(Vec<u8>, Mode, Oid, IndexStat)]) -> Vec<u8> {
    let mut out = b"DIRC\0\0\0\x02".to_vec();
    out.extend_from_slice(&u32::try_from(files.len()).unwrap().to_be_bytes());
    for (path, mode, oid, stat) in files {
        let start = out.len();
        let words = [
            stat.ctime_sec,
            stat.ctime_nsec,
            stat.mtime_sec,
            stat.mtime_nsec,
            stat.dev,
            stat.ino,
            mode.as_u32(),
            stat.uid,
            stat.gid,
            stat.size,
        ];
        for word in words {
            out.extend_from_slice(&word.to_be_bytes());
        }
        out.extend_from_slice(oid.as_bytes());
        // The length bits of the flags word stop at 0xfff.
        let length = u16::try_from(path.len().min(0xfff)).unwrap();
        out.extend_from_slice(&length.to_be_bytes());
        out.extend_from_slice(path);
        let padding = 8 - (out.len() - start) % 8;
        out.extend(std::iter::repeat_n(0, padding));
    }
    out.extend_from_slice(&[0; 20]);
    out
}

proptest! {
    #![proptest_config(proptest_config(256))]

    #[test]
    fn the_reader_returns_what_the_writer_was_given(
        tree in any_tree(),
        root in any_oid(),
        options in any_options(),
    ) {
        let mut writer = IndexWriter::new();
        let bytes = write(&mut writer, &root, &tree, &options);
        let index = Index::parse(&bytes).map_err(|e| TestCaseError::fail(e.to_string()))?;

        // The offsets the reader reports are where the payloads lie, one
        // after the other up to the trailer.
        let mut at = None;
        for extension in index.extensions() {
            let end = extension.offset + extension.data.len();
            prop_assert_eq!(extension.data, &bytes[extension.offset..end]);
            prop_assert_eq!(&extension.signature[..], &bytes[extension.offset - 8..extension.offset - 4]);
            prop_assert!(at.is_none_or(|previous| previous + 8 == extension.offset));
            at = Some(end);
        }
        prop_assert!(at.is_none_or(|end| end + 20 == bytes.len()));
        if let Some(token) = &options.token {
            // The token lies where a template looks for it.
            let fsmn = index.extensions().find(|ext| ext.signature == *b"FSMN").unwrap();
            let start = fsmn.offset + hr_index::Fsmonitor::TOKEN_OFFSET;
            let range = start..start + token.len();
            prop_assert_eq!(&bytes[range.clone()], token.as_slice());
            // A template delivery: the token overwritten in a copy by
            // one of the same length. Only a file without a checksum
            // can be patched without rehashing it.
            if options.trailer == Trailer::Zero {
                let mut patched = bytes.clone();
                let other: Vec<u8> =
                    token.iter().map(|byte| byte ^ 0x01).map(|b| b.max(1)).collect();
                patched[range].copy_from_slice(&other);
                let reread =
                    Index::parse(&patched).map_err(|e| TestCaseError::fail(e.to_string()))?;
                prop_assert_eq!(reread.fsmonitor().map(|f| f.token.to_vec()), Some(other));
                prop_assert_eq!(entries_of(&reread), entries_of(&index));
            } else {
                // With a checksum the patched copy is refused.
                let mut patched = bytes.clone();
                patched[range.start] ^= 0x01;
                prop_assert_eq!(Index::parse(&patched).err(), Some(ReadError::Checksum));
            }
        }

        let mut files = Vec::new();
        let mut dirs = BTreeMap::new();
        let total = flatten(&tree, b"", &mut files, &mut dirs);
        dirs.insert(Vec::new(), (total, root));
        // The index order: plain byte order of full paths.
        files.sort_by(|a, b| a.0.cmp(&b.0));

        // Header.
        prop_assert_eq!(index.version(), Version::V4);
        prop_assert_eq!(index.entry_count(), total);
        let checksum = match options.trailer {
            Trailer::Sha1 => Checksum::Sha1,
            Trailer::Zero => Checksum::Skipped,
        };
        prop_assert_eq!(index.checksum(), checksum);

        // Entries, field for field.
        let entries = entries_of(&index);
        prop_assert_eq!(entries.len(), files.len());
        for (entry, (path, mode, oid, stat)) in entries.iter().zip(&files) {
            prop_assert_eq!(&entry.path, path);
            prop_assert_eq!((entry.mode, entry.oid, entry.stat), (*mode, *oid, *stat));
            prop_assert_eq!(entry.flags, EntryFlags::default());
        }

        // Cache-tree: every directory, its file count and its tree id.
        let recorded: BTreeMap<Vec<u8>, (u32, Oid)> = cache_tree_of(&index)
            .into_iter()
            .map(|(path, tree)| (path, tree.unwrap()))
            .collect();
        prop_assert_eq!(&recorded, &dirs);
        prop_assert_eq!(index.check_cache_tree(), Ok(()));

        // Extensions, in git's order.
        let mut expected: Vec<[u8; 4]> = vec![*b"TREE"];
        match (&options.token, index.fsmonitor()) {
            (Some(token), Some(fsmonitor)) => {
                expected.push(*b"FSMN");
                prop_assert_eq!(fsmonitor.token, token.as_slice());
                // Every entry is valid except the gitlinks, which git
                // never trusts the hook for.
                let gitlinks: Vec<u64> = (0u64..)
                    .zip(&files)
                    .filter(|(_, file)| file.1 == Mode::Gitlink)
                    .map(|(at, _)| at)
                    .collect();
                prop_assert_eq!(fsmonitor.dirty.iter().collect::<Vec<_>>(), gitlinks.clone());
                prop_assert_eq!(fsmonitor.all_valid(), gitlinks.is_empty());
                let bit_size = gitlinks.last().map_or(0, |last| last + 1);
                prop_assert_eq!(u64::from(fsmonitor.dirty.bit_size()), bit_size);
            }
            (None, None) => {}
            (token, found) => prop_assert!(false, "token {token:?}, found {found:?}"),
        }
        prop_assert!(!index.has_end_of_index_entries());
        let found: Vec<[u8; 4]> = index.extensions().map(|ext| ext.signature).collect();
        prop_assert_eq!(found, expected);

        // Writing what was read gives the same file. An empty directory
        // leaves no entry to rebuild it from, so those cases are skipped.
        if !has_empty_dir(&tree) {
            prop_assert_eq!(rewrite(&index), bytes.clone());
        }
        // And a writer that has written before writes the same again.
        prop_assert_eq!(write(&mut writer, &root, &tree, &options), bytes);
    }

    /// With a checksum, no damaged file is accepted: any one changed byte
    /// and any cut makes `parse` fail.
    #[test]
    fn damage_is_detected(
        tree in any_tree(),
        root in any_oid(),
        options in any_options(),
        position in any::<proptest::sample::Index>(),
        flip in 1u8..=255,
    ) {
        let options = Options { trailer: Trailer::Sha1, ..options };
        let bytes = write(&mut IndexWriter::new(), &root, &tree, &options);
        let at = position.index(bytes.len());

        let mut changed = bytes.clone();
        changed[at] ^= flip;
        prop_assert!(Index::parse(&changed).is_err(), "byte {at} changed");
        prop_assert!(Index::parse(&bytes[..at]).is_err(), "cut at {at}");
    }

    /// The version 2 and version 4 forms of one tree hold the same
    /// entries: prefix compression loses nothing. Version 4 comes from
    /// the writer, version 2 from the model.
    #[test]
    fn both_versions_hold_the_same_entries(tree in any_tree(), root in any_oid()) {
        let options = Options { token: None, trailer: Trailer::Zero };
        let compressed = write(&mut IndexWriter::new(), &root, &tree, &options);
        let mut files = Vec::new();
        flatten(&tree, b"", &mut files, &mut BTreeMap::new());
        files.sort_by(|a, b| a.0.cmp(&b.0));
        let whole = version_2(&files);
        let whole = Index::parse(&whole).map_err(|e| TestCaseError::fail(e.to_string()))?;
        prop_assert_eq!(whole.version(), Version::V2);
        prop_assert_eq!(whole.entry_count() as usize, files.len());
        prop_assert_eq!(entries_of(&whole), entries_of(&Index::parse(&compressed).unwrap()));
    }
}

/// A cut at the very start is "too short", not a crash.
#[test]
fn short_inputs() {
    for len in 0..32 {
        assert_eq!(Index::parse(&vec![0; len]), Err(ReadError::TooShort { len }));
    }
}
