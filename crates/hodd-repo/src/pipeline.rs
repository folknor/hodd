//! Bounded stages for the archive walk and the packers.

use std::{
    num::NonZeroUsize,
    panic::resume_unwind,
    sync::{
        Arc, Condvar, Mutex, MutexGuard, PoisonError,
        atomic::{AtomicBool, Ordering},
        mpsc::{Receiver, channel, sync_channel},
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

    /// Runs `transform` on `workers` threads and yields the results in input order. No more
    /// items than workers are between their pull and their ordered yield, also behind a
    /// stalled head, so no more results than workers hold payload. The workers share those
    /// places. `yielded` sees each result as the consumer takes it, before its place is free.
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
        let window = Window {
            items: workers.get(),
            bytes: usize::MAX,
            weigh: |_| 0,
        };
        self.ordered_window(input, workers, window, transform, yielded)
    }

    /// Like [`Self::ordered_map`], but a worker leaves its result in the item's place in the
    /// order and goes on with the next item, as long as `window` has room. For results that
    /// are small beside the work on some of the items: an item without work, or a short one,
    /// then keeps no worker waiting behind a long one.
    ///
    /// A place is reserved and the item pulled and announced under the input lock, so the
    /// order is that of the input and nothing is pulled without a place. The transform runs
    /// outside the lock. A result is published without waiting, whatever it weighs: the
    /// oldest item always has a place, so the consumer always gets to free one. The results
    /// may thus exceed the window's bytes by one for each worker.
    ///
    /// Dropping the output, or its end, admits nothing more. One pull that was admitted
    /// before may still begin. A slow input keeps every idle worker waiting and the pulling
    /// one from its transform, so it belongs behind a [`Self::readahead`].
    pub(crate) fn ordered_window<I, F, T>(
        &mut self,
        input: I,
        workers: NonZeroUsize,
        window: Window<T>,
        transform: F,
        yielded: fn(T) -> T,
    ) -> impl Iterator<Item = T> + Send + 's + use<'s, I, F, T>
    where
        I: Iterator + Send + 's,
        F: Fn(I::Item) -> T + Send + Sync + 's,
        T: Send + 's,
    {
        assert!(
            window.items > 0 && window.bytes > 0,
            "a window without room"
        );
        let gate = Arc::new(Gate {
            admitted: Mutex::default(),
            changed: Condvar::new(),
            window,
        });
        let input = Arc::new(Mutex::new(input.fuse()));
        let transform = Arc::new(transform);
        // The gate bounds what is announced.
        let (announce, order) = channel();
        for _ in 0..workers.get() {
            let input = Arc::clone(&input);
            let transform = Arc::clone(&transform);
            let gate = Arc::clone(&gate);
            let announce = announce.clone();
            self.spawn(move |stop| {
                let admit = || {
                    // A poisoned input is already unwinding on another worker.
                    let mut input = input.lock().ok()?;
                    if !gate.reserve() || stop.requested() {
                        return None;
                    }
                    let item = input.next()?;
                    if stop.requested() {
                        return None;
                    }
                    let (publish, result) = sync_channel(1);
                    announce.send(result).ok()?;
                    drop(input);
                    Some((item, publish))
                };
                while let Some((item, publish)) = admit() {
                    let result = transform(item);
                    let weight = gate.charge(&result);
                    if publish.send((result, weight)).is_err() {
                        break;
                    }
                }
                // Whatever ended this worker ends the input for all of them.
                gate.close();
            });
        }
        Ordered {
            order,
            gate,
            yielded,
        }
        .fuse()
    }
}

/// How far the workers of an ordered map may run ahead of its consumer.
pub(crate) struct Window<T> {
    /// The most items between their pull and their ordered yield.
    pub(crate) items: usize,
    /// No further item gets a place while finished results weigh this much.
    pub(crate) bytes: usize,
    /// What a result weighs.
    pub(crate) weigh: fn(&T) -> usize,
}

#[derive(Default)]
struct Admitted {
    items: usize,
    bytes: usize,
    closed: bool,
}

/// Admits items to an ordered map while its [`Window`] has room.
struct Gate<T> {
    admitted: Mutex<Admitted>,
    changed: Condvar,
    window: Window<T>,
}

impl<T> Gate<T> {
    fn admitted(&self) -> MutexGuard<'_, Admitted> {
        self.admitted.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Waits for a place and takes it. `false` once the map is closed.
    fn reserve(&self) -> bool {
        let mut admitted = self
            .changed
            .wait_while(self.admitted(), |admitted| {
                !admitted.closed
                    && (admitted.items >= self.window.items || admitted.bytes >= self.window.bytes)
            })
            .unwrap_or_else(PoisonError::into_inner);
        if admitted.closed {
            return false;
        }
        admitted.items += 1;
        true
    }

    /// Adds a finished result, which keeps its place, and returns what it weighs.
    fn charge(&self, result: &T) -> usize {
        let bytes = (self.window.weigh)(result);
        self.admitted().bytes += bytes;
        bytes
    }

    /// Frees the place of a result that was charged `bytes`.
    fn release(&self, bytes: usize) {
        let mut admitted = self.admitted();
        admitted.items -= 1;
        admitted.bytes -= bytes;
        drop(admitted);
        self.changed.notify_one();
    }

    fn close(&self) {
        self.admitted().closed = true;
        self.changed.notify_all();
    }
}

/// The results of an ordered map in input order. Waiting for the next input never holds up a
/// result that was announced.
struct Ordered<T> {
    order: Receiver<Receiver<(T, usize)>>,
    gate: Arc<Gate<T>>,
    yielded: fn(T) -> T,
}

impl<T> Iterator for Ordered<T> {
    type Item = T;

    fn next(&mut self) -> Option<T> {
        // The result of a worker that panicked never comes. It ends the output, also if the
        // caller keeps this iterator.
        let Some((result, weight)) = self.order.recv().ok().and_then(|item| item.recv().ok())
        else {
            self.gate.close();
            return None;
        };
        let result = (self.yielded)(result);
        self.gate.release(weight);
        Some(result)
    }
}

impl<T> Drop for Ordered<T> {
    fn drop(&mut self) {
        self.gate.close();
    }
}

#[cfg(test)]
mod tests {
    use std::{
        convert::identity,
        panic::{AssertUnwindSafe, catch_unwind, panic_any},
        sync::atomic::AtomicUsize,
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

    /// Workers pass a stalled head until the window is full, and no further.
    #[test]
    fn a_wide_window_passes_a_stalled_head() -> Result<()> {
        for (bytes, admitted) in [(usize::MAX, 8), (3, 4)] {
            let pulls = AtomicUsize::new(0);
            let input = (0..100).inspect(|_| {
                _ = pulls.fetch_add(1, Ordering::SeqCst);
            });
            let (release, wait) = sync_channel(1);
            let wait = Mutex::new(wait);
            let (finished, tail) = sync_channel(100);
            run(&Cancel::default(), None, |pipeline| -> Result<()> {
                let window = Window {
                    items: 8,
                    bytes,
                    weigh: |_: &i32| 1,
                };
                let mut output = pipeline.ordered_window(
                    input,
                    NonZeroUsize::new(2).unwrap(),
                    window,
                    |i| {
                        if i == 0 {
                            // The consumer's timeouts end this wait too.
                            _ = wait.lock().unwrap().recv();
                        }
                        assert!(finished.send(()).is_ok());
                        i
                    },
                    identity,
                );
                for _ in 1..admitted {
                    tail.recv_timeout(TIMEOUT)?;
                }
                // Time for one item too many.
                assert!(tail.recv_timeout(Duration::from_millis(50)).is_err());
                assert_eq!(pulls.load(Ordering::SeqCst), admitted);
                release.send(())?;
                assert!(output.by_ref().eq(0..100));
                Ok(())
            })?;
        }
        Ok(())
    }

    /// An output that is dropped, or that ended at a panic and is kept, admits nothing more,
    /// though the window has room.
    #[test]
    fn a_closed_window_admits_nothing() {
        for panics in [false, true] {
            let pulls = AtomicUsize::new(0);
            let input = (0..10_000).inspect(|_| {
                _ = pulls.fetch_add(1, Ordering::SeqCst);
                thread::sleep(Duration::from_millis(1));
            });
            let caught = catch_unwind(AssertUnwindSafe(|| {
                run(&Cancel::default(), None, |pipeline| {
                    let window = Window {
                        items: 10_000,
                        bytes: usize::MAX,
                        weigh: |_: &i32| 1,
                    };
                    let mut output = pipeline.ordered_window(
                        input,
                        NonZeroUsize::new(2).unwrap(),
                        window,
                        |i| {
                            if panics && i == 1 {
                                panic_any(123_u32);
                            }
                            i
                        },
                        identity,
                    );
                    assert_eq!(output.next(), Some(0));
                    if panics {
                        assert_eq!((output.next(), output.next()), (None, None));
                    }
                    let kept = panics.then_some(output);
                    // One pull admitted before may still run.
                    let closed_at = pulls.load(Ordering::SeqCst);
                    thread::sleep(Duration::from_millis(50));
                    assert!(pulls.load(Ordering::SeqCst) <= closed_at + 1);
                    drop(kept);
                });
            }));
            assert_eq!(caught.is_err(), panics);
            if let Err(payload) = caught {
                assert_eq!(payload.downcast_ref::<u32>(), Some(&123));
            }
        }
    }

    #[test]
    fn an_empty_input_ends_a_window_smaller_than_its_workers() {
        run(&Cancel::default(), None, |pipeline| {
            let window = Window {
                items: 1,
                bytes: usize::MAX,
                weigh: |_: &i32| 1,
            };
            let workers = NonZeroUsize::new(4).unwrap();
            let mut output =
                pipeline.ordered_window(std::iter::empty(), workers, window, identity, identity);
            assert_eq!(output.next(), None);
        });
    }
}
