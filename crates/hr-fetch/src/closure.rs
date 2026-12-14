//! Walks over the tree closure of a root in a tree store.
//!
//! Used where the fetcher has to know what a root reaches: which blobs
//! of a commit the node lacks (the bulk transfer), and whether a root can
//! be named as a have root of a segment stream (every blob below it is
//! present). The fake server reads tree records the same way
//! ([`listing`]) to cut closure deltas.

use std::collections::{HashMap, HashSet};

use hr_core::{ContentId, EntryKind, Oid};
use hr_store::{BlobSnapshot, StoreError, TreeSnapshot, TreeView};

/// The names of the blobs a `GetTrees` stream carries beside the tree
/// records: git reads them before it reads any other file.
pub(crate) const AUX_NAMES: [&[u8]; 2] = [b".gitignore", b".gitattributes"];

/// What one tree record lists, as far as a walk needs it.
#[derive(Debug, Default)]
pub(crate) struct Listing {
    /// The subdirectories, in git tree order. Gitlinks are not trees of
    /// this repository and are left out.
    pub(crate) subtrees: Vec<Oid>,
    /// The content of every file and symlink, in git tree order, with
    /// the size the entry reports and whether its name is one of
    /// [`AUX_NAMES`].
    pub(crate) contents: Vec<(ContentId, u64, bool)>,
}

/// Reads the listing of a tree record.
pub(crate) fn listing(view: &TreeView<'_>) -> Result<Listing, StoreError> {
    let mut listing = Listing::default();
    for entry in view.iter() {
        // A view the store handed out was checked in full: an entry that
        // does not read means the bytes changed underneath.
        let entry = entry?;
        match (entry.mode().kind(), entry.content_id()) {
            (EntryKind::Tree, _) => listing.subtrees.push(*entry.oid()),
            (EntryKind::File | EntryKind::Symlink, Some(id)) => {
                let aux =
                    entry.mode().kind() == EntryKind::File && AUX_NAMES.contains(&entry.name());
                listing.contents.push((id, entry.size(), aux));
            }
            _ => {}
        }
    }
    Ok(listing)
}

/// What one tree lists directly: its subdirectories and the contents the
/// blob store lacks.
#[derive(Debug)]
struct Scan {
    subtrees: Vec<Oid>,
    absent: Vec<ContentId>,
}

/// Which blobs below a root the node lacks. One `Presence` serves
/// several roots: a tree is read, and its blobs looked up, once, so that
/// roots which share most of their trees cost one walk between them.
#[derive(Debug)]
pub(crate) struct Presence<'a> {
    trees: &'a TreeSnapshot,
    blobs: &'a BlobSnapshot,
    scanned: HashMap<Oid, Scan>,
}

impl<'a> Presence<'a> {
    pub(crate) fn new(trees: &'a TreeSnapshot, blobs: &'a BlobSnapshot) -> Presence<'a> {
        Presence { trees, blobs, scanned: HashMap::new() }
    }

    fn scan(&mut self, tree: &Oid) -> Result<&Scan, StoreError> {
        if !self.scanned.contains_key(tree) {
            let listing = listing(&self.trees.get(tree)?)?;
            let absent = listing
                .contents
                .iter()
                .filter(|(id, _, _)| !self.blobs.contains(id))
                .map(|(id, _, _)| *id)
                .collect();
            self.scanned.insert(*tree, Scan { subtrees: listing.subtrees, absent });
        }
        self.scanned.get(tree).ok_or(StoreError::Missing { id: hr_store::ObjectId::Tree(*tree) })
    }

    /// Every content below `root` that the blob store lacks, each once.
    /// Fails if a tree of the closure is not in the tree store.
    pub(crate) fn absent_below(&mut self, root: &Oid) -> Result<HashSet<ContentId>, StoreError> {
        let mut absent = HashSet::new();
        let mut seen = HashSet::new();
        let mut pending = vec![*root];
        while let Some(tree) = pending.pop() {
            if !seen.insert(tree) {
                continue;
            }
            let scan = self.scan(&tree)?;
            absent.extend(scan.absent.iter().copied());
            pending.extend(scan.subtrees.iter().copied());
        }
        Ok(absent)
    }

    /// True if the stores hold every tree and every blob below `root`.
    /// A root with a tree missing is not complete; it is not an error,
    /// because the caller only asks whether the root can be a have root.
    pub(crate) fn complete(&mut self, root: &Oid) -> bool {
        let mut seen = HashSet::new();
        let mut pending = vec![*root];
        while let Some(tree) = pending.pop() {
            if !seen.insert(tree) {
                continue;
            }
            match self.scan(&tree) {
                Ok(scan) if scan.absent.is_empty() => {
                    pending.extend(scan.subtrees.iter().copied());
                }
                _ => return false,
            }
        }
        true
    }
}
