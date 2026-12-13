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
    #[cfg(test)]
    waiting: Option<std::sync::mpsc::Sender<()>>,
}

impl<K> Default for KeyedLock<K> {
    fn default() -> Self {
        Self {
            slots: Mutex::new(HashMap::new()),
            #[cfg(test)]
            waiting: None,
        }
    }
}

/// Holds one key of a [`KeyedLock`] until dropped.
pub(crate) struct KeyedGuard<'a, K: Eq + Hash> {
    lock: &'a KeyedLock<K>,
    key: K,
    slot: Option<Arc<Slot>>,
    #[cfg(test)]
    after_cleanup: Option<Box<dyn FnOnce() + Send + Sync>>,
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
        #[cfg(test)]
        let mut waiting = self.waiting.as_ref();
        while *held {
            #[cfg(test)]
            if let Some(waiting) = waiting.take() {
                let _ = waiting.send(());
            }
            held = relock(slot.released.wait(held));
        }
        *held = true;
        drop(held);
        KeyedGuard {
            lock: self,
            key,
            slot: Some(slot),
            #[cfg(test)]
            after_cleanup: None,
        }
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        relock(self.slots.lock()).len()
    }
}

impl<K: Eq + Hash> Drop for KeyedGuard<'_, K> {
    fn drop(&mut self) {
        let slot = self.slot.take().expect("guard owns a slot until drop");
        *relock(slot.held.lock()) = false;
        slot.released.notify_one();
        let mut slots = relock(self.lock.slots.lock());
        // Count is the map's reference plus ours when nobody else holds or waits.
        if Arc::strong_count(&slot) == 2 {
            _ = slots.remove(&self.key);
        }
        // A successor's cleanup must see this reference gone before it counts.
        drop(slot);
        drop(slots);
        #[cfg(test)]
        if let Some(after_cleanup) = self.after_cleanup.take() {
            after_cleanup();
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
        sync::{Arc, Barrier, mpsc::channel},
        thread,
        time::Duration,
    };

    use super::KeyedLock;

    #[test]
    fn same_key_serialises() -> anyhow::Result<()> {
        let (waiting, contended) = channel();
        let lock = KeyedLock {
            waiting: Some(waiting),
            ..KeyedLock::default()
        };
        thread::scope(|scope| -> anyhow::Result<()> {
            let holder = lock.lock(7);
            let slot = Arc::downgrade(holder.slot.as_ref().unwrap());
            let (acquired, entered) = channel();
            let (leave, done) = channel::<()>();
            let lock = &lock;
            let waiter = scope.spawn(move || {
                let guard = lock.lock(7);
                if acquired.send(()).is_ok() {
                    let _ = done.recv();
                }
                drop(guard);
            });
            contended.recv_timeout(Duration::from_secs(5))?;
            // Taking the slot mutex proves the waiter has reached the condition
            // wait (which releases it) or incorrectly taken the held slot.
            let held = *super::relock(holder.slot.as_ref().unwrap().held.lock());
            assert!(held);
            assert!(matches!(
                entered.try_recv(),
                Err(std::sync::mpsc::TryRecvError::Empty)
            ));
            drop(holder);
            let acquired = entered.recv_timeout(Duration::from_secs(5));
            if acquired.is_err()
                && let Some(slot) = slot.upgrade()
            {
                // Let the scoped thread exit even if releasing the guard failed.
                *super::relock(slot.held.lock()) = false;
                slot.released.notify_all();
            }
            acquired?;
            drop(leave);
            assert!(waiter.join().is_ok());
            Ok(())
        })?;
        assert_eq!(lock.len(), 0);
        Ok(())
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

    #[test]
    fn overlapping_guard_drops_remove_the_idle_slot() -> anyhow::Result<()> {
        let (waiting, contended) = channel();
        let lock = KeyedLock {
            waiting: Some(waiting),
            ..KeyedLock::default()
        };
        thread::scope(|scope| -> anyhow::Result<()> {
            let mut first = lock.lock(7);
            let (cleaned, cleanup) = channel();
            let (finish, wait) = channel::<()>();
            let (release, ready) = channel::<()>();
            let lock = &lock;
            let successor = scope.spawn(move || {
                let second = lock.lock(7);
                let _ = ready.recv();
                drop(second);
            });
            contended.recv_timeout(Duration::from_secs(5))?;
            // The hook must be Sync, which a bare Receiver is not.
            let wait = std::sync::Mutex::new(wait);
            first.after_cleanup = Some(Box::new(move || {
                if cleaned.send(()).is_ok() {
                    let _ = wait.lock().map(|wait| wait.recv());
                }
            }));
            let dropping = scope.spawn(move || drop(first));

            cleanup.recv_timeout(Duration::from_secs(5))?;
            drop(release);
            assert!(successor.join().is_ok());
            assert_eq!(lock.len(), 0);
            drop(finish);
            assert!(dropping.join().is_ok());
            Ok(())
        })
    }
}
