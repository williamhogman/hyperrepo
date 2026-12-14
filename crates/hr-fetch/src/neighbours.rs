//! The neighbour planner: what a miss batch asks for beside the blobs
//! that were missed (rule 2 of `fetcher`).
//!
//! The rule, in full. It is what the model in `tests/neighbours.rs`
//! restates:
//!
//! - A batch starts with the wanted blobs, in the order they were
//!   queued. Wanted blobs are never left out for their size.
//! - The batch may hold `max_blobs` blobs. The neighbours may add up to
//!   `max_bytes` bytes of content, less the content of the wanted blobs,
//!   by the sizes the tree records state.
//! - First pass, the same directory: for each want in order, the entries
//!   of its directory in git tree order.
//! - Second pass, sibling directories: for each want in order that
//!   names a parent, the subdirectories of the parent in git tree order,
//!   except the want's own directory, and of each its entries in git
//!   tree order. Only direct entries: a walk reads a directory at a
//!   time.
//! - An entry is taken when it is a file or symlink whose content the
//!   node lacks, is not in the batch yet and fits the bytes left. An
//!   entry that does not fit is passed over and the scan goes on. A
//!   directory is scanned once per batch.
//! - The planner stops when the batch is full or no byte is left.
//!
//! A directory or parent that does not read contributes nothing: the
//! wanted blob is fetched all the same.

use std::collections::HashSet;

use hr_core::{ContentId, Oid};
use hr_store::TreeSnapshot;

use crate::closure::{Listing, listing};

/// The size limits of one batch.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Limits {
    /// Most blobs in the batch, the wanted ones included.
    pub(crate) max_blobs: usize,
    /// Most content bytes, the wanted ones included.
    pub(crate) max_bytes: u64,
}

/// One missed blob, as the planner sees it.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Wanted {
    pub(crate) id: ContentId,
    pub(crate) dir_tree: Oid,
    pub(crate) parent_tree: Option<Oid>,
}

struct Planner<'a, A> {
    trees: &'a TreeSnapshot,
    absent: A,
    blobs_left: usize,
    bytes_left: u64,
    in_batch: HashSet<ContentId>,
    scanned: HashSet<Oid>,
    chosen: Vec<ContentId>,
}

impl<A: FnMut(&ContentId) -> bool> Planner<'_, A> {
    fn listing(&self, tree: &Oid) -> Option<Listing> {
        self.trees.get(tree).ok().and_then(|view| listing(&view).ok())
    }

    fn full(&self) -> bool {
        self.blobs_left == 0 || self.bytes_left == 0
    }

    fn take_from(&mut self, tree: &Oid) {
        if self.full() || !self.scanned.insert(*tree) {
            return;
        }
        let Some(listing) = self.listing(tree) else { return };
        for (id, size, _) in listing.contents {
            if self.full() {
                return;
            }
            if size > self.bytes_left || self.in_batch.contains(&id) || !(self.absent)(&id) {
                continue;
            }
            self.in_batch.insert(id);
            self.chosen.push(id);
            self.blobs_left -= 1;
            self.bytes_left -= size;
        }
    }
}

/// The neighbours of a batch that starts with `wants`, in the order they
/// are asked for. `absent` says whether the node lacks a content.
pub(crate) fn choose(
    trees: &TreeSnapshot,
    wants: &[Wanted],
    limits: Limits,
    absent: impl FnMut(&ContentId) -> bool,
) -> Vec<ContentId> {
    let mut planner = Planner {
        trees,
        absent,
        blobs_left: limits.max_blobs.saturating_sub(wants.len()),
        bytes_left: limits.max_bytes,
        in_batch: wants.iter().map(|want| want.id).collect(),
        scanned: HashSet::new(),
        chosen: Vec::new(),
    };
    for want in wants {
        let size = planner.listing(&want.dir_tree).and_then(|listing| {
            listing.contents.iter().find(|(id, _, _)| *id == want.id).map(|(_, size, _)| *size)
        });
        planner.bytes_left = planner.bytes_left.saturating_sub(size.unwrap_or(0));
    }
    for want in wants {
        planner.take_from(&want.dir_tree);
    }
    for want in wants {
        let Some(parent) = want.parent_tree else { continue };
        let Some(listing) = planner.listing(&parent) else { continue };
        for sibling in listing.subtrees.iter().filter(|sibling| **sibling != want.dir_tree) {
            planner.take_from(sibling);
        }
    }
    planner.chosen
}
