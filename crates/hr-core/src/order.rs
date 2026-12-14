//! The two orders git uses for paths. They differ, and both are needed.
//!
//! TREE ORDER sorts the entries of one tree object. Names are compared as
//! bytes, except that a directory compares as if its name ended in `/`
//! (`base_name_compare` in git's `tree.c`). With a file `a.b` and a
//! directory `a` in one tree, `a.b` comes first, because `.` (0x2e) sorts
//! before `/` (0x2f). A plain byte sort of the names would put `a` first.
//!
//! INDEX ORDER sorts the full paths of all files in the index: plain byte
//! order, a shorter path before any longer path it is a prefix of
//! (`name_compare` in git's `tree.c`, used by `cache_name_stage_compare`).
//!
//! The two fit together: walking a tree depth first, visiting the entries
//! of every tree in tree order, yields the files in index order. That is
//! why directories sort with a trailing `/`, and it lets an index writer
//! emit entries during the walk without sorting. `depth_first_tree_order_is_index_order`
//! in this module's tests and the stock git comparison in `tests/git.rs`
//! both check it.
//!
//! Tree order needs a function, [`tree_order_cmp`], which does not
//! allocate. Index order needs none: it is `<[u8]>::cmp` on the paths.

use std::cmp::Ordering;

use crate::mode::Mode;

/// Compares two entries of the same tree in git's tree order.
///
/// Only [`Mode::Tree`] counts as a directory. A gitlink sorts like a file,
/// as in git, where the test is `S_ISDIR(mode)`.
///
/// Two entries compare equal only if they have the same name and are both
/// trees or both not trees. A valid tree never holds two entries with the
/// same name, so within one tree the order is total.
#[must_use]
pub fn tree_order_cmp(a_name: &[u8], a_mode: Mode, b_name: &[u8], b_mode: Mode) -> Ordering {
    let common = a_name.len().min(b_name.len());
    match a_name[..common].cmp(&b_name[..common]) {
        Ordering::Equal => {}
        unequal => return unequal,
    }
    // One name is a prefix of the other, or they are equal. Git compares
    // the next byte of each, where the name that ended supplies '/' if it
    // is a directory and NUL otherwise.
    terminator(a_name, common, a_mode).cmp(&terminator(b_name, common, b_mode))
}

fn terminator(name: &[u8], at: usize, mode: Mode) -> u8 {
    match name.get(at) {
        Some(&byte) => byte,
        None if mode.is_tree() => b'/',
        None => 0,
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use proptest::prelude::*;

    use super::*;
    use crate::path;
    use crate::testing::{config, valid_name};

    const F: Mode = Mode::Regular;
    const D: Mode = Mode::Tree;

    #[test]
    fn the_two_orders_differ() {
        // In a tree, file "a.b" sorts before directory "a" ...
        assert_eq!(tree_order_cmp(b"a.b", F, b"a", D), Ordering::Less);
        // ... but as index paths, "a" sorts before "a.b".
        assert_eq!(b"a.b"[..].cmp(b"a"), Ordering::Greater);
        // Which is consistent, because the index never holds "a" itself,
        // only paths below it, and "a.b" < "a/x".
        assert_eq!(b"a.b"[..].cmp(b"a/x"), Ordering::Less);
    }

    #[test]
    fn tree_order_examples() {
        // Bytes below '/' sort before a directory of the prefix name.
        for name in [&b"a-"[..], b"a.", b"a.b", b"a ", b"a\x01", b"a+"] {
            assert_eq!(tree_order_cmp(name, F, b"a", D), Ordering::Less, "{name:?}");
            assert_eq!(tree_order_cmp(b"a", D, name, F), Ordering::Greater, "{name:?}");
        }
        // Bytes above '/' sort after it.
        for name in [&b"a0"[..], b"aa", b"a\xff", b"a_"] {
            assert_eq!(tree_order_cmp(name, F, b"a", D), Ordering::Greater, "{name:?}");
        }
        // A file is always before anything it is a prefix of.
        assert_eq!(tree_order_cmp(b"a", F, b"a.b", F), Ordering::Less);
        assert_eq!(tree_order_cmp(b"a", F, b"a.b", D), Ordering::Less);
        // Two directories: "a/" against "a.b/".
        assert_eq!(tree_order_cmp(b"a", D, b"a.b", D), Ordering::Greater);
        // Same name: a file before a directory, and equal kinds are equal.
        assert_eq!(tree_order_cmp(b"a", F, b"a", D), Ordering::Less);
        assert_eq!(tree_order_cmp(b"a", D, b"a", D), Ordering::Equal);
        assert_eq!(tree_order_cmp(b"a", F, b"a", Mode::Executable), Ordering::Equal);
        // No common prefix: plain bytes, whatever the kinds.
        assert_eq!(tree_order_cmp(b"b", D, b"a", F), Ordering::Greater);
        assert_eq!(tree_order_cmp(b"B", F, b"a", D), Ordering::Less);
        assert_eq!(tree_order_cmp(b"\xff", F, b"a", F), Ordering::Greater);
    }

    #[test]
    fn a_gitlink_sorts_like_a_file() {
        assert_eq!(tree_order_cmp(b"sub", Mode::Gitlink, b"sub.x", F), Ordering::Less);
        assert_eq!(tree_order_cmp(b"sub", Mode::Tree, b"sub.x", F), Ordering::Greater);
        assert_eq!(tree_order_cmp(b"sub", Mode::Symlink, b"sub.x", F), Ordering::Less);
    }

    #[test]
    fn index_order_examples() {
        let mut paths: Vec<&[u8]> = vec![b"a/x", b"a.b", b"a", b"a0", b"B", b"a/x/y", b"\xff"];
        paths.sort_unstable();
        assert_eq!(paths, [&b"B"[..], b"a", b"a.b", b"a/x", b"a/x/y", b"a0", b"\xff"]);
    }

    /// The textbook statement of tree order: append '/' to directory names
    /// and compare bytes.
    fn model_key(name: &[u8], mode: Mode) -> Vec<u8> {
        let mut key = name.to_vec();
        if mode == Mode::Tree {
            key.push(b'/');
        }
        key
    }

    fn any_mode() -> impl Strategy<Value = Mode> {
        proptest::sample::select(Mode::ALL.to_vec())
    }

    /// A tree as nested maps. A leaf is a file; a non-empty map is a directory.
    #[derive(Debug, Clone)]
    enum Node {
        File,
        Dir(BTreeMap<Vec<u8>, Node>),
    }

    fn any_tree() -> impl Strategy<Value = BTreeMap<Vec<u8>, Node>> {
        let leaf = Just(Node::File);
        let node = leaf.prop_recursive(4, 48, 6, |inner| {
            proptest::collection::btree_map(valid_name(), inner, 1..6).prop_map(Node::Dir)
        });
        proptest::collection::btree_map(valid_name(), node, 0..8)
    }

    /// Depth-first walk that visits the entries of each tree in tree order.
    fn walk(tree: &BTreeMap<Vec<u8>, Node>, prefix: &mut Vec<u8>, files: &mut Vec<Vec<u8>>) {
        let mode_of = |node: &Node| if matches!(node, Node::Dir(_)) { D } else { F };
        let mut entries: Vec<(&Vec<u8>, &Node)> = tree.iter().collect();
        entries.sort_by(|a, b| tree_order_cmp(a.0, mode_of(a.1), b.0, mode_of(b.1)));
        for (name, node) in entries {
            let base = prefix.len();
            path::push(prefix, name);
            match node {
                Node::File => files.push(prefix.clone()),
                Node::Dir(children) => walk(children, prefix, files),
            }
            prefix.truncate(base);
        }
    }

    proptest! {
        #![proptest_config(config())]

        #[test]
        fn tree_order_matches_the_model(
            a in valid_name(), am in any_mode(), b in valid_name(), bm in any_mode(),
        ) {
            let model = model_key(&a, am).cmp(&model_key(&b, bm));
            prop_assert_eq!(tree_order_cmp(&a, am, &b, bm), model);
            prop_assert_eq!(tree_order_cmp(&b, bm, &a, am), model.reverse());
        }

        /// One name being a prefix of the other is where the rule bites, so
        /// it gets its own generator.
        #[test]
        fn tree_order_matches_the_model_on_prefixes(
            a in valid_name(), suffix in valid_name(), am in any_mode(), bm in any_mode(),
        ) {
            let mut b = a.clone();
            b.extend_from_slice(&suffix);
            let model = model_key(&a, am).cmp(&model_key(&b, bm));
            prop_assert_eq!(tree_order_cmp(&a, am, &b, bm), model);
            prop_assert_eq!(tree_order_cmp(&b, bm, &a, am), model.reverse());
        }

        /// Sorting with the comparison gives the same sequence as sorting
        /// by the model key, so the comparison is a consistent total order.
        #[test]
        fn sorting_by_tree_order_matches_the_model(
            entries in proptest::collection::btree_map(valid_name(), any_mode(), 0..12),
        ) {
            let mut by_cmp: Vec<(Vec<u8>, Mode)> = entries.clone().into_iter().collect();
            by_cmp.sort_by(|a, b| tree_order_cmp(&a.0, a.1, &b.0, b.1));
            let mut by_key: Vec<(Vec<u8>, Mode)> = entries.into_iter().collect();
            by_key.sort_by_key(|(name, mode)| model_key(name, *mode));
            prop_assert_eq!(by_cmp, by_key);
        }

        /// The property an index writer relies on.
        #[test]
        fn depth_first_tree_order_is_index_order(tree in any_tree()) {
            let mut files = Vec::new();
            walk(&tree, &mut Vec::new(), &mut files);
            for pair in files.windows(2) {
                prop_assert_eq!(
                    pair[0].cmp(&pair[1]),
                    Ordering::Less,
                    "{:?} must sort before {:?}", pair[0], pair[1]
                );
            }
        }
    }
}
