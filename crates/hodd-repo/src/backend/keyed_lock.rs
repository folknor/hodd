//! A small keyed lock: at most one holder per key, with entries removed after use.

use std::{
    collections::HashMap,
    hash::Hash,
    sync::{Arc, Condvar, LockResult, Mutex, MutexGuard, PoisonError},
};

/// Per-key state: a "held" flag plus a condition variable for waiters.
#[derive(Default)]
struct Slot {
    held: Mutex<bool>,
    released: Condvar,
}

/// Serialises work per key. Different keys never block each other.
pub(crate) struct KeyedLock<K> {
    slots: Mutex<HashMap<K, Arc<Slot>>>,
}

impl<K> Default for KeyedLock<K> {
    fn default() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
        }
    }
}

/// Holds one key of a [`KeyedLock`] until dropped.
pub(crate) struct KeyedGuard<'a, K: Eq + Hash> {
    lock: &'a KeyedLock<K>,
    key: K,
    slot: Arc<Slot>,
}

/// Takes the guard whether or not a holder panicked: the state is a flag or a map.
fn relock<T>(result: LockResult<MutexGuard<'_, T>>) -> MutexGuard<'_, T> {
    result.unwrap_or_else(PoisonError::into_inner)
}

impl<K: Eq + Hash + Clone> KeyedLock<K> {
    /// Blocks until `key` is free, then holds it until the guard is dropped.
    pub(crate) fn lock(&self, key: K) -> KeyedGuard<'_, K> {
        let slot = {
            let mut slots = relock(self.slots.lock());
            Arc::clone(slots.entry(key.clone()).or_default())
        };
        // The map lock is released: waiting here blocks only this key.
        let mut held = relock(slot.held.lock());
        while *held {
            held = relock(slot.released.wait(held));
        }
        *held = true;
        drop(held);
        KeyedGuard {
            lock: self,
            key,
            slot,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        relock(self.slots.lock()).len()
    }
}

impl<K: Eq + Hash> Drop for KeyedGuard<'_, K> {
    fn drop(&mut self) {
        *relock(self.slot.held.lock()) = false;
        self.slot.released.notify_one();
        let mut slots = relock(self.lock.slots.lock());
        // Count is the map's reference plus ours when nobody else holds or waits.
        if Arc::strong_count(&self.slot) == 2 {
            _ = slots.remove(&self.key);
        }
    }
}

#[cfg(test)]
#[expect(
    clippy::disallowed_methods,
    reason = "test threads: a thread that cannot start fails the test, which is what a panic does"
)]
mod tests {
    use std::{
        sync::{
            Arc, Barrier,
            atomic::{AtomicUsize, Ordering},
        },
        thread,
        time::Duration,
    };

    use super::KeyedLock;

    #[test]
    fn same_key_serialises() {
        let lock = Arc::new(KeyedLock::<u32>::default());
        let inside = Arc::new(AtomicUsize::new(0));
        let max_inside = Arc::new(AtomicUsize::new(0));
        let handles: Vec<_> = (0..4)
            .map(|_| {
                let (lock, inside, max_inside) = (lock.clone(), inside.clone(), max_inside.clone());
                thread::spawn(move || {
                    for _ in 0..20 {
                        let _guard = lock.lock(7);
                        let now = inside.fetch_add(1, Ordering::SeqCst) + 1;
                        _ = max_inside.fetch_max(now, Ordering::SeqCst);
                        thread::sleep(Duration::from_millis(1));
                        _ = inside.fetch_sub(1, Ordering::SeqCst);
                    }
                })
            })
            .collect();
        for handle in handles {
            assert!(handle.join().is_ok());
        }
        assert_eq!(max_inside.load(Ordering::SeqCst), 1);
        assert_eq!(lock.len(), 0);
    }

    #[test]
    fn different_keys_run_in_parallel() {
        let lock = Arc::new(KeyedLock::<u32>::default());
        let held = Arc::new(Barrier::new(2));
        let done = Arc::new(Barrier::new(2));
        let holder = {
            let (lock, held, done) = (lock.clone(), held.clone(), done.clone());
            thread::spawn(move || {
                let _guard = lock.lock(1);
                _ = held.wait();
                _ = done.wait();
            })
        };
        _ = held.wait();
        // Key 1 is held by the other thread; key 2 must not block.
        let guard = lock.lock(2);
        drop(guard);
        _ = done.wait();
        assert!(holder.join().is_ok());
        assert_eq!(lock.len(), 0);
    }

    #[test]
    fn entries_are_removed_after_use() {
        let lock = KeyedLock::<u32>::default();
        let a = lock.lock(1);
        let b = lock.lock(2);
        assert_eq!(lock.len(), 2);
        drop(a);
        assert_eq!(lock.len(), 1);
        drop(b);
        assert_eq!(lock.len(), 0);
    }
}
