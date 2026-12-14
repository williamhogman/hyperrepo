//! A fixed set of worker contexts and an ordered parallel map over them.
//!
//! Reading git objects, hashing and compressing are independent per
//! object, so ingest spreads them over a few threads. The stores keep one
//! writer: workers only compute, and the caller gets the results back in
//! input order and does every store write itself.
//!
//! Threads are scoped and live for one call. That costs a few tens of
//! microseconds per thread, so a caller asks for more than one thread
//! only when the work is worth it; with one thread nothing is spawned and
//! the work runs on the caller's thread.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

/// Worker contexts: what each thread needs for itself (an object database
/// handle with its caches, buffers, a compressor). There is always at
/// least one, used by the calling thread when no thread is spawned.
#[derive(Debug)]
pub(crate) struct Pool<C> {
    first: C,
    rest: Vec<C>,
}

/// How many items a thread claims at a time, as a fraction of its even
/// share: small enough that one slow run of items (a few large blobs) is
/// not stuck behind one thread, large enough that claiming is not felt.
const CLAIMS_PER_THREAD: usize = 8;

impl<C: Send> Pool<C> {
    /// A pool of `threads` contexts (at least one), each made by `make`.
    pub(crate) fn new(threads: usize, mut make: impl FnMut() -> C) -> Pool<C> {
        let first = make();
        let rest = (1..threads).map(|_| make()).collect();
        Pool { first, rest }
    }

    /// Number of contexts, which is the most threads a map can use.
    pub(crate) fn threads(&self) -> usize {
        1 + self.rest.len()
    }

    /// The context of the calling thread.
    pub(crate) fn first(&mut self) -> &mut C {
        &mut self.first
    }

    /// Applies `work` to every item on up to `threads` threads and
    /// returns the results in the order of `items`.
    ///
    /// On failure, returns the index of a failed item with its error: the
    /// lowest index among the items that were tried. Threads stop
    /// claiming items once one has failed, so later items may not have
    /// been tried at all.
    pub(crate) fn map<T, R, E>(
        &mut self,
        threads: usize,
        items: &[T],
        work: impl Fn(&mut C, &T) -> Result<R, E> + Sync,
    ) -> Result<Vec<R>, (usize, E)>
    where
        T: Sync,
        R: Send,
        E: Send,
    {
        let threads = threads.clamp(1, self.threads()).min(items.len().max(1));
        if threads == 1 {
            let context = &mut self.first;
            return items
                .iter()
                .enumerate()
                .map(|(index, item)| work(context, item).map_err(|error| (index, error)))
                .collect();
        }

        let claim = (items.len() / (threads * CLAIMS_PER_THREAD)).max(1);
        let next = AtomicUsize::new(0);
        let failed = AtomicBool::new(false);
        // What one thread brings back: the runs of results it produced,
        // each with the index of its first item, or its first failure.
        type Runs<R> = Vec<(usize, Vec<R>)>;
        let run = |context: &mut C| -> Result<Runs<R>, (usize, E)> {
            let mut runs = Vec::new();
            while !failed.load(Ordering::Relaxed) {
                let start = next.fetch_add(claim, Ordering::Relaxed);
                let Some(part) = items.get(start..(start + claim).min(items.len())) else {
                    break;
                };
                if part.is_empty() {
                    break;
                }
                let mut results = Vec::with_capacity(part.len());
                for (offset, item) in part.iter().enumerate() {
                    match work(context, item) {
                        Ok(result) => results.push(result),
                        Err(error) => {
                            failed.store(true, Ordering::Relaxed);
                            return Err((start + offset, error));
                        }
                    }
                }
                runs.push((start, results));
            }
            Ok(runs)
        };

        let outcomes: Vec<Result<Runs<R>, (usize, E)>> = std::thread::scope(|scope| {
            let run = &run;
            let spawned: Vec<_> = self
                .rest
                .iter_mut()
                .take(threads - 1)
                .map(|context| scope.spawn(move || run(context)))
                .collect();
            let mut outcomes = vec![run(&mut self.first)];
            for thread in spawned {
                // A worker that panicked hit a bug; the panic is passed on
                // as it is instead of being turned into an error value.
                outcomes
                    .push(thread.join().unwrap_or_else(|panic| std::panic::resume_unwind(panic)));
            }
            outcomes
        });

        let mut runs = Vec::new();
        let mut failure: Option<(usize, E)> = None;
        for outcome in outcomes {
            match outcome {
                Ok(produced) => runs.extend(produced),
                Err((index, error)) => {
                    if failure.as_ref().is_none_or(|(lowest, _)| index < *lowest) {
                        failure = Some((index, error));
                    }
                }
            }
        }
        if let Some(failure) = failure {
            return Err(failure);
        }
        runs.sort_unstable_by_key(|(start, _)| *start);
        Ok(runs.into_iter().flat_map(|(_, results)| results).collect())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn results_keep_the_order_of_the_items() {
        let items: Vec<u64> = (0..10_000).collect();
        for threads in [1, 2, 5, 16] {
            let mut pool = Pool::new(5, || 0u64);
            let doubled = pool.map(threads, &items, |seen, item| {
                *seen += 1;
                Ok::<_, ()>(item * 2)
            });
            assert_eq!(doubled.unwrap(), items.iter().map(|i| i * 2).collect::<Vec<_>>());
            // Every item was handed to exactly one context.
            let handled = pool.first + pool.rest.iter().sum::<u64>();
            assert_eq!(handled, items.len() as u64);
            if threads == 1 {
                assert_eq!(pool.first, items.len() as u64, "one thread spawns nothing");
            }
        }
    }

    #[test]
    fn empty_and_tiny_inputs() {
        let mut pool = Pool::new(4, || ());
        assert_eq!(pool.threads(), 4);
        assert_eq!(pool.map(4, &[] as &[u8], |(), item| Ok::<_, ()>(*item)).unwrap(), []);
        assert_eq!(pool.map(4, &[7u8], |(), item| Ok::<_, ()>(*item)).unwrap(), [7]);
        assert_eq!(pool.map(0, &[7u8, 8], |(), item| Ok::<_, ()>(*item)).unwrap(), [7, 8]);
        // A pool asked for no threads still has the caller's context.
        assert_eq!(Pool::new(0, || ()).threads(), 1);
    }

    #[test]
    fn a_failure_names_the_failed_item() {
        let items: Vec<usize> = (0..50_000).collect();
        for threads in [1, 4] {
            let mut pool = Pool::new(4, || 0usize);
            let outcome = pool.map(threads, &items, |tried, item| {
                *tried += 1;
                if *item == 137 { Err("bad item") } else { Ok(*item) }
            });
            // Only one item fails, so it is the one reported.
            assert_eq!(outcome.unwrap_err(), (137, "bad item"));
            if threads == 1 {
                assert_eq!(pool.first, 138, "nothing after the failed item is tried");
            }
        }
    }

    #[test]
    fn the_lowest_failed_index_is_reported() {
        let items: Vec<usize> = (0..64).collect();
        let mut pool = Pool::new(1, || ());
        let outcome = pool.map(1, &items, |(), item| if *item >= 9 { Err(*item) } else { Ok(()) });
        assert_eq!(outcome.unwrap_err(), (9, 9));
    }
}
