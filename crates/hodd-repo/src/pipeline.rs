//! Bounded stages for the archive walk and the packers.

use std::{
    num::NonZeroUsize,
    panic::resume_unwind,
    sync::{
        Arc, Mutex,
        atomic::{AtomicBool, Ordering},
        mpsc::sync_channel,
    },
    thread::{self, Scope, ScopedJoinHandle},
};

use crate::blob::packer::Cancel;

/// Stop sibling stages immediately, even if the owner will only join this
/// thread later (for example a writer whose queue is currently empty).
pub(crate) struct StopOnPanic<'a>(pub(crate) &'a Cancel);

impl Drop for StopOnPanic<'_> {
    fn drop(&mut self) {
        if thread::panicking() {
            self.0.stop_for_panic();
        }
    }
}

#[derive(Clone, Copy)]
struct Stop<'a> {
    cancel: &'a Cancel,
    aborted: Option<&'a AtomicBool>,
}

impl Stop<'_> {
    fn requested(self) -> bool {
        self.cancel.is_set() || self.aborted.is_some_and(|flag| flag.load(Ordering::SeqCst))
    }
}

pub(crate) struct Pipeline<'s, 'env> {
    scope: &'s Scope<'s, 'env>,
    stop: Stop<'s>,
    threads: Vec<ScopedJoinHandle<'s, ()>>,
}

/// The consumer owns the last receiver. Returning or unwinding drops it
/// before joining, so blocked sends disconnect all the way back to input.
pub(crate) fn run<'env, R>(
    cancel: &'env Cancel,
    aborted: Option<&'env AtomicBool>,
    consume: impl for<'s> FnOnce(&mut Pipeline<'s, 'env>) -> R,
) -> R {
    thread::scope(|scope| {
        let _guard = StopOnPanic(cancel);
        let mut pipeline = Pipeline {
            scope,
            stop: Stop { cancel, aborted },
            threads: Vec::new(),
        };
        let result = consume(&mut pipeline);
        // Implicit scope joins replace a worker's payload with a generic panic.
        // On unwind the scope still joins all remaining handles.
        for handle in pipeline.threads {
            if let Err(payload) = handle.join() {
                resume_unwind(payload);
            }
        }
        result
    })
}

impl<'s> Pipeline<'s, '_> {
    fn spawn(&mut self, work: impl FnOnce(Stop<'s>) + Send + 's) {
        let stop = self.stop;
        self.threads.push(self.scope.spawn(move || {
            let _guard = StopOnPanic(stop.cancel);
            work(stop);
        }));
    }

    /// Runs `input` on its own thread, ahead of the consumer by `queue` items and the one
    /// the producer holds while it waits to hand it over. A failed handoff ends the
    /// producer even for an infinite input.
    pub(crate) fn readahead<I>(
        &mut self,
        mut input: I,
        queue: usize,
    ) -> impl Iterator<Item = I::Item> + Send + 's + use<'s, I>
    where
        I: Iterator + Send + 's,
        I::Item: Send + 's,
    {
        let (tx, rx) = sync_channel(queue);
        self.spawn(move |stop| {
            while !stop.requested() {
                let Some(item) = input.next() else { break };
                if tx.send(item).is_err() {
                    break;
                }
            }
        });
        rx.into_iter()
    }

    /// Each worker owns one slot from before pulling input through ordered
    /// yield. Announce the slot under the input lock, then transform outside
    /// it. Only the consumer can release the slot. Thus the order queue can
    /// never fill beyond the worker count, even with a stalled head. A slow input keeps
    /// every idle worker waiting and the pulling one from its transform, so it belongs
    /// behind a [`Self::readahead`]. `yielded` sees each
    /// result as the consumer takes it, before its slot is released.
    pub(crate) fn ordered_map<I, F, T>(
        &mut self,
        input: I,
        workers: NonZeroUsize,
        transform: F,
        yielded: fn(T) -> T,
    ) -> impl Iterator<Item = T> + Send + 's + use<'s, I, F, T>
    where
        I: Iterator + Send + 's,
        F: Fn(I::Item) -> T + Send + Sync + 's,
        T: Send + 's,
    {
        let workers = workers.get();
        let input = Arc::new(Mutex::new(input.fuse()));
        let transform = Arc::new(transform);
        let (announce, order) = sync_channel(workers);
        let mut slots = Vec::with_capacity(workers);
        for id in 0..workers {
            let (send, result) = sync_channel(1);
            let (release, ready) = sync_channel(1);
            slots.push((result, release));
            let input = Arc::clone(&input);
            let transform = Arc::clone(&transform);
            let announce = announce.clone();
            self.spawn(move |stop| {
                loop {
                    let item = {
                        // A poisoned input is already unwinding on another worker.
                        let Ok(mut input) = input.lock() else { break };
                        if stop.requested() {
                            break;
                        }
                        let Some(item) = input.next() else { break };
                        if stop.requested() || announce.send(id).is_err() {
                            break;
                        }
                        item
                    };
                    if send.send(transform(item)).is_err() || ready.recv().is_err() {
                        break;
                    }
                }
            });
        }
        // Waiting for the next input never holds up an announced result.
        // Dropping this iterator also disconnects every worker waiting for
        // its release, including completed slots behind a panicking head.
        std::iter::from_fn(move || {
            let id = order.recv().ok()?;
            let (result, release) = &slots[id];
            let item = result.recv().ok()?;
            let item = yielded(item);
            _ = release.send(());
            Some(item)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::{
        convert::identity,
        panic::{AssertUnwindSafe, catch_unwind, panic_any},
        sync::{PoisonError, atomic::AtomicUsize},
        time::Duration,
    };

    use anyhow::Result;

    use super::*;
    use crate::parallelism::budget::RENDEZVOUS_CAPACITY;

    const TIMEOUT: Duration = Duration::from_secs(5);

    #[test]
    fn external_cancellation_stops_pipeline_admission() {
        let cancellation = crate::ArchiveCancellation::default();
        let cancel = Cancel::with_cancellation(None, cancellation.clone());
        let pulls = AtomicUsize::new(0);
        let input = (0..10).inspect(|_| {
            _ = pulls.fetch_add(1, Ordering::SeqCst);
            cancellation.cancel();
        });
        run(&cancel, None, |pipeline| {
            let workers = NonZeroUsize::MIN;
            let mut output = pipeline.ordered_map(input, workers, identity, identity);
            assert_eq!(output.next(), None);
        });
        assert_eq!(pulls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn stalled_head_holds_the_entire_window() -> Result<()> {
        let pulls = AtomicUsize::new(0);
        let input = (0..100).inspect(|_| {
            _ = pulls.fetch_add(1, Ordering::SeqCst);
        });
        let (release, wait) = sync_channel(1);
        let wait = Mutex::new(wait);
        let (finished, tail) = sync_channel(3);
        run(&Cancel::default(), None, |pipeline| -> Result<()> {
            let map = pipeline.ordered_map(
                input,
                NonZeroUsize::new(4).unwrap(),
                |i| {
                    if i == 0 {
                        assert!(
                            wait.lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .recv_timeout(TIMEOUT)
                                .is_ok()
                        );
                    } else if i < 4 {
                        assert!(finished.send(()).is_ok());
                    }
                    i
                },
                identity,
            );
            let output = pipeline.readahead(map, RENDEZVOUS_CAPACITY);
            for _ in 1..4 {
                tail.recv_timeout(TIMEOUT)?;
            }
            assert_eq!(pulls.load(Ordering::SeqCst), 4);
            release.send(())?;
            assert!(output.eq(0..100));
            Ok(())
        })
    }

    #[test]
    fn yield_does_not_wait_for_the_next_input() -> Result<()> {
        let (ack, wait) = sync_channel(1);
        let input = std::iter::once(1).chain(std::iter::once_with(move || {
            assert!(wait.recv_timeout(TIMEOUT).is_ok());
            2
        }));
        run(&Cancel::default(), None, |pipeline| -> Result<()> {
            let mut map =
                pipeline.ordered_map(input, NonZeroUsize::new(2).unwrap(), identity, identity);
            assert_eq!(map.next(), Some(1));
            ack.send(())?;
            assert!(map.eq([2]));
            Ok(())
        })
    }

    #[test]
    fn dropping_output_does_not_drain_readahead() -> Result<()> {
        let pulls = AtomicUsize::new(0);
        let (prefetched, wait) = sync_channel(1);
        let input = (0..10_000).inspect(|_| {
            if pulls.fetch_add(1, Ordering::SeqCst) == 1 {
                assert!(prefetched.send(()).is_ok());
            }
        });
        run(&Cancel::default(), None, |pipeline| -> Result<()> {
            let mut output = pipeline.readahead(input, RENDEZVOUS_CAPACITY);
            assert_eq!(output.next(), Some(0));
            wait.recv_timeout(TIMEOUT)?;
            drop(output);
            Ok(())
        })?;
        // The second item was pulled without a second receive. Disconnecting
        // that handoff must end the producer without another input pull.
        assert_eq!(pulls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    /// The producer fills its queue and then holds one more item, without a consumer.
    #[test]
    fn a_readahead_stops_at_its_queue() -> Result<()> {
        let pulls = AtomicUsize::new(0);
        let (pulled, wait) = sync_channel(100);
        let input = (0..100).inspect(|_| {
            _ = pulls.fetch_add(1, Ordering::SeqCst);
            assert!(pulled.send(()).is_ok());
        });
        run(&Cancel::default(), None, |pipeline| -> Result<()> {
            let output = pipeline.readahead(input, 3);
            for _ in 0..4 {
                wait.recv_timeout(TIMEOUT)?;
            }
            // Time for a fifth pull, which a longer queue would let through.
            assert!(wait.recv_timeout(Duration::from_millis(50)).is_err());
            drop(output);
            Ok(())
        })?;
        assert_eq!(pulls.load(Ordering::SeqCst), 4);
        Ok(())
    }

    #[test]
    fn dropping_output_disconnects_composed_stages() {
        let pulls = AtomicUsize::new(0);
        let input = (0..10_000).inspect(|_| {
            _ = pulls.fetch_add(1, Ordering::SeqCst);
        });
        run(&Cancel::default(), None, |pipeline| {
            let input = pipeline.readahead(input, RENDEZVOUS_CAPACITY);
            let map =
                pipeline.ordered_map(input, NonZeroUsize::new(2).unwrap(), identity, identity);
            assert_eq!(pipeline.readahead(map, RENDEZVOUS_CAPACITY).next(), Some(0));
        });
        // One consumed, one at each readahead and two in the map. A
        // worker racing disconnect may have started another input pull.
        assert!((1..=6).contains(&pulls.load(Ordering::SeqCst)));
    }

    #[test]
    fn a_cancelled_map_never_refills_its_window() -> Result<()> {
        let cancel = Cancel::default();
        let pulls = AtomicUsize::new(0);
        let input = (0..100).inspect(|_| {
            _ = pulls.fetch_add(1, Ordering::SeqCst);
        });
        let (tail_started, wait) = sync_channel(1);
        let wait = Mutex::new(wait);
        run(&cancel, None, |pipeline| {
            let map = pipeline.ordered_map(
                input,
                NonZeroUsize::new(2).unwrap(),
                |i| {
                    if i == 0 {
                        // Keep the head from yielding until both slots are occupied.
                        assert!(
                            wait.lock()
                                .unwrap_or_else(PoisonError::into_inner)
                                .recv_timeout(TIMEOUT)
                                .is_ok()
                        );
                        cancel.fail(crate::RusticError::new(crate::ErrorKind::Backend, "stop"));
                    } else if i == 1 {
                        assert!(tail_started.send(()).is_ok());
                    }
                    i
                },
                identity,
            );
            // Even a consumer that keeps asking must not admit more work.
            assert!(map.eq([0, 1]));
        });
        anyhow::ensure!(cancel.take_cause().is_some());
        assert_eq!(pulls.load(Ordering::SeqCst), 2);
        Ok(())
    }

    #[test]
    fn panic_survives_discard_of_an_unconsumed_result() -> Result<()> {
        let cancel = Cancel::default();
        let (started, wait) = sync_channel(1);
        let caught = catch_unwind(AssertUnwindSafe(|| {
            run(&cancel, None, |pipeline| -> Result<()> {
                let map = pipeline.ordered_map(
                    0..32,
                    NonZeroUsize::new(2).unwrap(),
                    |i| {
                        if i == 1 {
                            assert!(started.send(()).is_ok());
                            panic_any(123_u32);
                        }
                        i
                    },
                    identity,
                );
                wait.recv_timeout(TIMEOUT)?;
                drop(map);
                Ok(())
            })
        }));
        let Err(payload) = caught else {
            anyhow::bail!("lost worker panic");
        };
        assert_eq!(payload.downcast_ref::<u32>(), Some(&123));
        assert!(cancel.is_set() && cancel.take_cause().is_none());
        Ok(())
    }
}
