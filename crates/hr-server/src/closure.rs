//! Closure deltas over the tree store.
//!
//! A node asks for a root tree and names up to 16 roots whose whole
//! closure it holds. The answer is what it lacks. Both `GetTrees` (tree
//! records, ignore and attribute blobs) and `GetSegments` (blob frames)
//! are cut from one walk, [`walk`].
//!
//! ## The walk
//!
//! The wanted tree and the have trees are walked together, by path. At
//! every directory the walk opens, each have root's tree at the same
//! path is opened beside it (where that have root has a tree there), and
//! what those have trees name directly is *held*: the node has it. A
//! wanted entry that is held is skipped with all below it. Any other
//! tree is visited and the walk descends, paired with the have trees of
//! the same name.
//!
//! What a have tree names, by the kind of its entry:
//!
//! - a tree: that tree, by its git id, with everything below it;
//! - a file or a symlink: its content, by content id
//!   (`TreeEntryRef::content_id`). Under the `Resolve` policy one
//!   pointer blob is two contents, the LFS object at a path with
//!   `filter=lfs` and the pointer text at any other; the node holds the
//!   one its have root shows and not the other;
//! - a submodule entry: nothing. Its id names a commit of another
//!   repository, and an object of this repository with the same id is
//!   not reached through it.
//!
//! The walk is one pass. What a have tree holds is noted when the
//! wanted tree beside it is opened, and every wanted tree is opened
//! once however many paths lead to it, so the walk costs by tree and
//! not by path: git stores one subtree under many names as one object.
//! A wanted entry is held only by what was noted before the walk came
//! to it. A directory that moved to a place the walk reaches earlier
//! than the place it moved from is therefore sent again (the second
//! long case below).
//!
//! The walk keeps its own stack on the heap: git takes trees thousands
//! of levels deep (`core.maxTreeDepth`, 2,048 by default), and a walk
//! that recursed once per level would end the process on one of them.
//!
//! ## What it costs and what it promises
//!
//! Cost follows the difference: only directories that differ from every
//! have root at their path are opened, on either side, and each wanted
//! tree once (R-PERF-O-DIFF-NOT-O-TREE). Nothing is walked for a have
//! root the store does not hold.
//!
//! The answer is never short: every tree and file of the wanted closure
//! that no have root reaches is visited. It can be long in two cases: a
//! tree or file that a have root reaches only inside a directory the
//! walk had no reason to open (a copy of something out of an unchanged
//! directory), and one that a have root holds at a place the walk comes
//! to later (a directory moved towards the front of its parent's path
//! order). Telling the first apart needs the whole closure of every
//! have root, which costs in proportion to the tree and not to the
//! difference; telling the second apart needs a pass over the wanted
//! tree before the one that sends, which doubled the tree reads of
//! every delta and had no measured gain. The receiver verifies and
//! stores every record it gets, and one it already holds is a duplicate
//! it drops.

use std::collections::HashSet;

use hr_core::{ContentId, EntryKind, Oid, TreeEntryRef};
use hr_store::{StoreError, TreeSnapshot, TreeView};

use crate::ServerError;

/// One thing the node lacks.
#[derive(Debug)]
pub enum Item<'a> {
    /// A tree record, each tree once, a parent before what is below it.
    Tree(TreeView<'a>),
    /// An entry of a visited tree that is not a tree and whose content
    /// no have tree at the walk's paths names: a file, a symlink or a
    /// gitlink. The same content can be visited more than once, under
    /// several names.
    File(TreeEntryRef<'a>),
}

/// A tree the walk is inside: where it is in it, and the have trees at
/// the same path.
struct Open<'s> {
    view: TreeView<'s>,
    next: usize,
    haves: Vec<TreeView<'s>>,
}

struct Walk<'s, 'v> {
    trees: &'s TreeSnapshot,
    /// Trees the have trees name at the paths the walk opened.
    held_trees: HashSet<Oid>,
    /// Contents of the files and symlinks those have trees name.
    held_files: HashSet<ContentId>,
    /// Wanted trees the walk opened: each is visited once.
    sent: HashSet<Oid>,
    visit: &'v mut dyn FnMut(Item<'s>) -> Result<(), ServerError>,
}

impl<'s> Walk<'s, '_> {
    /// The walk over the wanted tree `root`, paired with `haves`.
    fn pass(&mut self, root: &Oid, haves: &[TreeView<'s>]) -> Result<(), ServerError> {
        let mut stack: Vec<Open<'s>> = Vec::new();
        stack.extend(self.open(root, haves.to_vec())?);
        while let Some(top) = stack.last_mut() {
            if top.next == top.view.len() {
                stack.pop();
                continue;
            }
            let entry = top.view.entry(top.next).map_err(record_error)?;
            top.next += 1;
            if entry.kind() != EntryKind::Tree {
                let held = entry.content_id().is_some_and(|id| self.held_files.contains(&id));
                if !held {
                    (self.visit)(Item::File(entry))?;
                }
                continue;
            }
            if self.held_trees.contains(entry.oid()) {
                continue;
            }
            let mut below = Vec::with_capacity(top.haves.len());
            for have in &top.haves {
                let same_name = have.lookup(entry.name()).map_err(record_error)?;
                if let Some(same_name) = same_name.filter(|found| found.kind() == EntryKind::Tree)
                    && let Some(tree) = self.get_have(same_name.oid())?
                {
                    below.push(tree);
                }
            }
            let opened = self.open(entry.oid(), below)?;
            stack.extend(opened);
        }
        Ok(())
    }

    /// Enter the wanted tree `tree`: note what the have trees beside it
    /// hold and visit its record. `None` for a tree the walk opened
    /// before, at another path: its record was sent and everything
    /// below it was walked.
    fn open(
        &mut self,
        tree: &Oid,
        haves: Vec<TreeView<'s>>,
    ) -> Result<Option<Open<'s>>, ServerError> {
        if !self.sent.insert(*tree) {
            return Ok(None);
        }
        let view = self.trees.get(tree)?;
        for have in &haves {
            for entry in have.iter() {
                let entry = entry.map_err(record_error)?;
                match (entry.kind(), entry.content_id()) {
                    (EntryKind::Tree, _) => {
                        self.held_trees.insert(*entry.oid());
                    }
                    (_, Some(content)) => {
                        self.held_files.insert(content);
                    }
                    // A submodule entry: a commit of another
                    // repository. The node holds nothing by it.
                    (_, None) => {}
                }
            }
        }
        (self.visit)(Item::Tree(view))?;
        Ok(Some(Open { view, next: 0, haves }))
    }

    /// A have tree, or `None` when the store does not hold it: nothing
    /// is known about what such a have root reaches.
    fn get_have(&self, tree: &Oid) -> Result<Option<TreeView<'s>>, ServerError> {
        match self.trees.get(tree) {
            Ok(view) => Ok(Some(view)),
            Err(error) if error.is_missing() => Ok(None),
            Err(error) => Err(error.into()),
        }
    }
}

/// A record that passed its checksum and does not decode: the store's
/// error for it.
fn record_error(error: hr_store::RecordError) -> ServerError {
    ServerError::Store(StoreError::from(error))
}

/// Visit what a node that holds the closures of `haves` lacks of the
/// closure of `root`: see the module documentation. Fails with
/// [`ServerError::Unknown`] when the store does not hold `root`, and
/// with the store's error when a tree below it is missing or damaged;
/// what was visited before an error is not a whole answer.
pub fn walk<'s>(
    trees: &'s TreeSnapshot,
    root: &Oid,
    haves: &[Oid],
    visit: &mut dyn FnMut(Item<'s>) -> Result<(), ServerError>,
) -> Result<(), ServerError> {
    if !trees.contains(root) {
        return Err(ServerError::Unknown { what: "tree", name: root.to_string() });
    }
    let mut walk = Walk {
        trees,
        held_trees: HashSet::new(),
        held_files: HashSet::new(),
        sent: HashSet::new(),
        visit,
    };
    let mut have_roots = Vec::with_capacity(haves.len());
    for have in haves {
        if have == root {
            // The node holds everything.
            return Ok(());
        }
        if let Some(view) = walk.get_have(have)? {
            have_roots.push(view);
        }
    }
    walk.pass(root, &have_roots)
}
