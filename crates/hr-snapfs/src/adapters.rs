//! The seams of the snapfs core, implemented over hr-fetch.

use std::sync::Arc;

use hr_core::Oid;
use hr_fetch::{BlobOutcome, BlobWant, FetchError, Fetcher, Roots};

use crate::core::{Miss, MissHandler, MissOutcome, ParkedRead, SnapshotCatalog};

/// The catalog of mountable commits: the roots file.
#[derive(Debug)]
pub struct RootsCatalog {
    roots: Arc<Roots>,
}

impl RootsCatalog {
    /// A catalog over the roots file.
    #[must_use]
    pub fn new(roots: Arc<Roots>) -> RootsCatalog {
        RootsCatalog { roots }
    }
}

impl SnapshotCatalog for RootsCatalog {
    fn root_tree(&self, commit: &Oid) -> Option<Oid> {
        self.roots.root_of(commit)
    }
}

/// Missing blobs go to the fetcher; the parked READ is ended from the
/// fetcher's completion, on a fetcher thread.
#[derive(Debug)]
pub struct FetchMisses {
    fetcher: Arc<Fetcher>,
}

impl FetchMisses {
    /// A miss handler over a fetcher.
    #[must_use]
    pub fn new(fetcher: Arc<Fetcher>) -> FetchMisses {
        FetchMisses { fetcher }
    }
}

/// How the end of a want ends its READ. This table is the whole policy
/// of the adapter:
///
/// | The want ended with | The READ |
/// | --- | --- |
/// | the blob in the store | is answered from the store |
/// | the verified frame, not stored yet | is answered from the frame |
/// | `Abandoned` (the fetcher shut down for a drain) | is left unanswered, for the kernel to send again |
/// | `Cancelled` (an INTERRUPT) | `EINTR` |
/// | any other error, the deadline included | `EIO`, uncached (INV-FAIL-CLOSED); the fetcher counted and reported it |
fn end(read: ParkedRead, result: Result<BlobOutcome, FetchError>) {
    match result {
        Ok(BlobOutcome::Stored) => read.complete(MissOutcome::Stored),
        Ok(BlobOutcome::Unstored(frame)) => read.complete(MissOutcome::Frame(frame)),
        Err(FetchError::Abandoned) => read.abandon(),
        Err(FetchError::Cancelled) => read.complete(MissOutcome::Interrupted),
        Err(_) => read.complete(MissOutcome::Failed),
    }
}

impl MissHandler for FetchMisses {
    fn blob_missing(&self, miss: Miss, read: ParkedRead) {
        let want = BlobWant {
            id: miss.id,
            commit: miss.commit,
            dir_tree: miss.dir_tree,
            parent_tree: miss.parent_tree,
        };
        self.fetcher.request_blob(
            &want,
            miss.deadline,
            miss.key,
            Box::new(move |result| end(read, result)),
        );
    }

    fn cancel(&self, key: u64) {
        self.fetcher.cancel(key);
    }
}

#[cfg(test)]
mod tests {
    use std::time::Instant;

    use hr_fuse::Errno;
    use hr_fuse::fake::FakeKernel;

    use super::*;
    use crate::core::testing::{parked, snapfs};

    #[test]
    fn an_empty_roots_file_shows_no_commit() {
        let path = std::env::temp_dir().join(format!("hr-snapfs-roots-{}", std::process::id()));
        let catalog = RootsCatalog::new(Arc::new(Roots::open(&path).unwrap()));
        // An unknown commit is ENOENT, uncached.
        assert_eq!(catalog.root_tree(&Oid::from_bytes([7; 20])), None);
        // Opening the roots file creates it: the test leaves nothing.
        drop(catalog);
        std::fs::remove_file(&path).unwrap();
    }

    #[test]
    fn each_end_of_a_want_ends_its_read_as_the_table_says() {
        let (fs, dir) = snapfs("adapters");
        let kernel = FakeKernel::new(2);
        let now = Instant::now();

        let (failed, _, read) = parked(&fs, &kernel, 1, now);
        end(read, Err(FetchError::Timeout { what: "blob".into() }));
        let reply = kernel.reply(failed).unwrap();
        assert_eq!((reply.header.error, reply.descriptor), (-Errno::EIO.0, 1));

        let (cancelled, _, read) = parked(&fs, &kernel, 0, now);
        end(read, Err(FetchError::Cancelled));
        assert_eq!(kernel.reply(cancelled).unwrap().header.error, -Errno::EINTR.0);

        // A drain writes no reply: the READ stays in flight for the
        // holder's resend.
        let (abandoned, _, read) = parked(&fs, &kernel, 0, now);
        end(read, Err(FetchError::Abandoned));
        assert!(kernel.reply(abandoned).is_none());
        assert_eq!((kernel.reply_count(), kernel.in_flight()), (2, 1));
        drop(fs);
        std::fs::remove_dir_all(&dir).unwrap();
    }
}
