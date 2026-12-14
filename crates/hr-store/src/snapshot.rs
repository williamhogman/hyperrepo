//! The handle a reader holds on the files of a store at one moment.

use std::ops::Deref;
use std::sync::Arc;

use arc_swap::Guard;

/// A consistent view of a store: [`crate::TreeSnapshot`] or
/// [`crate::BlobSnapshot`], reached through `Deref`.
///
/// Taking one costs no lock and no write to memory shared with other
/// threads, so a mount takes one per request. Whatever is read through it
/// stays valid until it is dropped, also when a compaction has replaced
/// and removed the files in the meantime. Hold one for the length of a
/// request, not for the life of a thread: a snapshot never sees files
/// published after it was taken. For a long hold, [`Snapshot::into_arc`]
/// is the cheaper form.
#[derive(Debug)]
pub struct Snapshot<T>(Guard<Arc<T>>);

impl<T> Snapshot<T> {
    pub(crate) fn new(guard: Guard<Arc<T>>) -> Snapshot<T> {
        Snapshot(guard)
    }

    /// Converts into a plain `Arc`, for a snapshot that is kept beyond one
    /// request or sent to another thread.
    #[must_use]
    pub fn into_arc(self) -> Arc<T> {
        Guard::into_inner(self.0)
    }
}

impl<T> Deref for Snapshot<T> {
    type Target = T;

    fn deref(&self) -> &T {
        &self.0
    }
}
