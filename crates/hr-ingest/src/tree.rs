//! The bytes of a git tree object, kept after every entry was read once.
//!
//! The entry rules are hr-core's ([`hr_core::tree_object`]): this module
//! only owns the bytes, so that the passes ingest makes over a tree need
//! no error handling and no second copy of the names.

use std::ops::Range;

use hr_core::tree_object::{self, RawTreeEntry, TreeParseError};

/// The bytes of a tree object whose every entry is known to parse.
#[derive(Debug)]
pub(crate) struct TreeBytes(Vec<u8>);

impl TreeBytes {
    /// Copies `data` if every entry of it parses; otherwise the offset of
    /// the first entry that does not, and what is wrong with it.
    pub(crate) fn parse(data: &[u8]) -> Result<TreeBytes, (usize, TreeParseError)> {
        tree_object::entries(data).try_for_each(|entry| entry.map(|_| ()))?;
        Ok(TreeBytes(data.to_vec()))
    }

    /// The entries, in the order they are stored.
    pub(crate) fn entries(&self) -> impl Iterator<Item = RawTreeEntry<'_>> {
        // `parse` has read every entry, so none fails here.
        tree_object::entries(&self.0).map_while(Result::ok)
    }

    /// The bytes at `range`: a name, for a range an entry gave.
    pub(crate) fn name(&self, range: Range<usize>) -> &[u8] {
        self.0.get(range).unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_what_parses_and_names_what_does_not() {
        let mut data = b"100644 a\0".to_vec();
        data.extend_from_slice(&[1; 20]);
        data.extend_from_slice(b"40000 dir\0");
        data.extend_from_slice(&[2; 20]);
        let tree = TreeBytes::parse(&data).unwrap();
        let entries: Vec<RawTreeEntry<'_>> = tree.entries().collect();
        assert_eq!(entries.len(), 2);
        assert_eq!(tree.name(entries[1].name_range()), b"dir");
        assert_eq!(tree.name(1000..2000), b"");
        assert_eq!(
            TreeBytes::parse(&data[..data.len() - 1]).unwrap_err(),
            (29, TreeParseError::ObjectId)
        );
    }
}
