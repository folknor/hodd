//! The run's lock in the repository, kept on a thread of its own.
//!
//! The supervisor owns it, not the worker: it can kill the worker, and it judges the result.
//! It takes the lock before it reads anything that a prune could make obsolete, and releases
//! it once the worker is proven gone. In between, the thread replaces the lock file every few
//! minutes, so that `restic unlock` does not take it for abandoned.
//!
//! What the lock is good for: stock restic refuses to check, forget or prune beside it,
//! whatever its age. It does not stop anyone from removing it, and rest-server takes writes
//! without one. So a run whose lock was removed while it slept could go on with an index that
//! names deleted packs. That is why the run asks for a confirmation after the last write
//! ([`Keeper::confirm`]) and calls no backup complete without it.
//!
//! What the lock cannot cover is a request the server had already received when its sender
//! died. Maintenance ends those by stopping the server, which its guide demands.
//!
//! One thread does everything to the lock, in order, so nothing refreshes a lock that is being
//! released.

use std::io;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender, TryRecvError};
use std::sync::{Arc, Mutex, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use hodd_repo::jiff::Timestamp;
use hodd_repo::{LockError, RepositoryLock};

use crate::deadline::Deadline;
use crate::interrupt;
use crate::platform::{self, Wake};
use crate::step::NotifyOnDrop;

/// The age at which `restic unlock` removes a lock.
pub const STALE: Duration = Duration::from_secs(30 * 60);

/// The longest wait for the thread once the run was interrupted, when someone waits for the
/// process to end.
const INTERRUPTED: Duration = Duration::from_secs(10);

/// When the lock is replaced.
#[derive(Debug, Clone, Copy)]
pub struct Pace {
    /// How often the clocks are looked at. After the machine slept this is how long the loss
    /// of the lock can go unnoticed.
    poll: Duration,
    /// The age at which the lock is replaced, by either clock: not every system's monotonic
    /// clock counts time asleep.
    refresh: Duration,
}

impl Default for Pace {
    fn default() -> Self {
        Self {
            poll: Duration::from_secs(60),
            // As restic does.
            refresh: Duration::from_secs(5 * 60),
        }
    }
}

/// What the thread does with a lock. [`RepositoryLock`], except in tests.
pub trait Held: Send + 'static {
    fn refresh(&mut self) -> Result<(), LockError>;
    fn confirm(&mut self) -> Result<(), LockError>;
    fn release(self) -> Vec<String>;
}

impl Held for RepositoryLock {
    fn refresh(&mut self) -> Result<(), LockError> {
        Self::refresh(self)
    }
    fn confirm(&mut self) -> Result<(), LockError> {
        Self::confirm(self)
    }
    fn release(self) -> Vec<String> {
        Self::release(self)
    }
}

enum Command<L> {
    Keep(Box<L>),
    Confirm,
    Release,
}

enum Reply {
    Confirmed(Result<(), String>),
    Released(Vec<String>),
}

/// The loss of the lock, as soon as it is noticed.
#[derive(Default)]
struct Loss {
    noticed: AtomicBool,
    /// Whoever waits for something else and wants to be woken.
    wake: Mutex<Option<Arc<Wake>>>,
}

/// Dropping it ends the thread and leaves the lock in the repository.
pub struct Keeper<L = RepositoryLock> {
    commands: Sender<Command<L>>,
    replies: Receiver<Reply>,
    wake: Arc<Wake>,
    loss: Arc<Loss>,
}

impl<L: Held> Keeper<L> {
    /// Starts the thread, before there is a lock that could be left without one.
    pub fn start(pace: Pace) -> io::Result<Self> {
        let wake = Arc::new(Wake::new()?);
        let loss = Arc::new(Loss::default());
        let (commands, received) = mpsc::channel();
        let (reply, replies) = mpsc::channel();
        let notify = NotifyOnDrop(Arc::clone(&wake));
        let noticed = Arc::clone(&loss);
        thread::Builder::new()
            .name("hodd-repository-lock".into())
            .spawn(move || {
                // Locals drop in reverse order: the sender first, then the wake.
                let notify = notify;
                let reply = reply;
                keep(pace, &received, &noticed, |answer| {
                    _ = reply.send(answer);
                    notify.0.notify();
                });
            })?;
        Ok(Self {
            commands,
            replies,
            wake,
            loss,
        })
    }

    /// What hands the lock over. If the release was asked for before, the lock is released at
    /// once.
    pub fn keep(&self) -> impl FnOnce(L) + Send + 'static + use<L> {
        let commands = self.commands.clone();
        // If the thread is gone, so is every confirmation.
        move |lock| _ = commands.send(Command::Keep(Box::new(lock)))
    }

    /// Has `wake` notified when the loss of the lock is noticed.
    pub fn watch(&self, wake: &Arc<Wake>) -> impl Fn() -> bool + use<L> {
        *self
            .loss
            .wake
            .lock()
            .unwrap_or_else(PoisonError::into_inner) = Some(Arc::clone(wake));
        let loss = Arc::clone(&self.loss);
        move || loss.noticed.load(Ordering::SeqCst)
    }

    /// Asks whether the repository was locked without a gap until now. An error says why that
    /// is not known to be so.
    pub fn confirm(&self, by: Deadline) -> Result<(), String> {
        _ = self.commands.send(Command::Confirm);
        match self.wait(by) {
            Some(Reply::Confirmed(result)) => result,
            _ => Err("the repository did not answer in time".into()),
        }
    }

    /// Has the lock released, without waiting for it.
    pub fn release(&self) {
        _ = self.commands.send(Command::Release);
    }

    /// Waits for [`Self::release`] and returns its problems, or `None` if it is not over.
    pub fn released(&self, by: Deadline) -> Option<Vec<String>> {
        loop {
            // A confirmation nobody waited for may come first.
            if let Reply::Released(problems) = self.wait(by)? {
                return Some(problems);
            }
        }
    }

    /// An interrupt shortens the wait to [`INTERRUPTED`]. Only `by` or a closing console can
    /// end it sooner.
    fn wait(&self, mut by: Deadline) -> Option<Reply> {
        let mut interrupted = false;
        loop {
            if !interrupted && interrupt::requested() {
                interrupted = true;
                by = by.min(Deadline::after(Instant::now(), INTERRUPTED));
            }
            match self.replies.try_recv() {
                Ok(reply) => return Some(reply),
                Err(TryRecvError::Disconnected) => return None,
                Err(TryRecvError::Empty) => {}
            }
            let left = by.live().remaining(Instant::now()).ok()?;
            platform::wait_for_output(&self.wake, left).ok()?;
        }
    }
}

/// When the lock was last known to be fresh, by both clocks.
struct Refreshed(Instant, Timestamp);

impl Refreshed {
    #[expect(
        clippy::disallowed_methods,
        reason = "restic judges a lock by the wall clock, which also runs while the machine sleeps"
    )]
    fn now() -> Self {
        Self(Instant::now(), Timestamp::now())
    }

    fn older_than(&self, age: Duration) -> bool {
        let now = Self::now();
        now.0.duration_since(self.0) >= age || now.1.duration_since(self.1).unsigned_abs() >= age
    }
}

fn keep<L: Held>(pace: Pace, commands: &Receiver<Command<L>>, loss: &Loss, reply: impl Fn(Reply)) {
    let mut held: Option<L> = None;
    let mut refreshed = Refreshed::now();
    let mut released = false;
    loop {
        match commands.recv_timeout(pace.poll) {
            Ok(Command::Keep(lock)) if released => {
                for problem in lock.release() {
                    log::warn!("the repository lock may be left behind: {problem}");
                }
            }
            Ok(Command::Keep(lock)) => {
                held = Some(*lock);
                refreshed = Refreshed::now();
            }
            Ok(Command::Confirm) => reply(Reply::Confirmed(match &mut held {
                None => Err("there is no lock".into()),
                Some(lock) => lock.confirm().map_err(|err| describe(&err)),
            })),
            Ok(Command::Release) => {
                released = true;
                reply(Reply::Released(
                    held.take().map_or_else(Vec::new, L::release),
                ));
            }
            Err(RecvTimeoutError::Timeout) => {}
            Err(RecvTimeoutError::Disconnected) => return,
        }
        let Some(lock) = &mut held else {
            continue;
        };
        if loss.noticed.load(Ordering::SeqCst) || !refreshed.older_than(pace.refresh) {
            continue;
        }
        match lock.refresh() {
            Ok(()) => {
                log::debug!("repository lock refreshed");
                refreshed = Refreshed::now();
            }
            Err(LockError::Lost) => {
                log::error!("the repository lock is gone");
                loss.noticed.store(true, Ordering::SeqCst);
                let wake = loss.wake.lock().unwrap_or_else(PoisonError::into_inner);
                if let Some(wake) = &*wake {
                    wake.notify();
                }
            }
            Err(err) => log::warn!(
                "refreshing the repository lock failed, trying again: {}",
                describe(&err)
            ),
        }
    }
}

/// Why there is no lock, for a message.
pub fn describe(err: &LockError) -> String {
    match err {
        LockError::Exclusive(id, lock) => format!(
            "the repository is locked exclusively by {lock}, lock {}. Restic is checking or \
             changing it, or ended without removing its lock. If nothing of that kind runs any \
             more, remove the lock as the maintenance guide describes",
            id.to_hex().as_str()
        ),
        LockError::Lost => "the lock was removed from the repository".into(),
        LockError::Failed(err) => err.display_log(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Suspend can leave the monotonic clock unchanged while the wall clock
    /// advances. Reproduce that skew without suspending the test host. The
    /// refresh test below checks the response to a lock lost in this interval.
    #[test]
    fn sleep_counts_toward_refresh_even_if_the_monotonic_clock_stopped() {
        let mut refreshed = Refreshed::now();
        let age = Pace::default().refresh;
        assert!(!refreshed.older_than(age));
        refreshed.1 = refreshed.1.checked_sub(age).expect("recent timestamp");
        assert!(refreshed.older_than(age));
    }

    /// A lock that is there while the flag is set.
    struct Fake {
        there: Arc<AtomicBool>,
        refreshes: Sender<()>,
    }

    impl Held for Fake {
        fn refresh(&mut self) -> Result<(), LockError> {
            self.confirm()?;
            _ = self.refreshes.send(());
            Ok(())
        }
        fn confirm(&mut self) -> Result<(), LockError> {
            if self.there.load(Ordering::SeqCst) {
                Ok(())
            } else {
                Err(LockError::Lost)
            }
        }
        fn release(self) -> Vec<String> {
            vec!["released".into()]
        }
    }

    fn soon() -> Deadline {
        Deadline::after(Instant::now(), Duration::from_secs(30))
    }

    #[test]
    fn the_lock_is_refreshed_until_it_is_lost_and_a_loss_wakes_the_watcher() -> io::Result<()> {
        let there = Arc::new(AtomicBool::new(true));
        let (refreshes, refreshed) = mpsc::channel();
        let keeper = Keeper::start(Pace {
            poll: Duration::from_millis(1),
            refresh: Duration::ZERO,
        })?;
        keeper.keep()(Fake {
            there: Arc::clone(&there),
            refreshes,
        });
        let wake = Arc::new(Wake::new()?);
        let lost = keeper.watch(&wake);
        for _ in 0..3 {
            assert!(refreshed.recv_timeout(Duration::from_secs(30)).is_ok());
        }
        assert!(!lost());
        assert_eq!(keeper.confirm(soon()), Ok(()));

        there.store(false, Ordering::SeqCst);
        platform::wait_for_output(&wake, Duration::from_secs(30))?;
        assert!(lost());
        assert!(keeper.confirm(soon()).is_err());
        keeper.release();
        assert_eq!(keeper.released(soon()), Some(vec!["released".into()]));
        Ok(())
    }

    /// The run gave up taking the lock, and its thread gets it after all.
    #[test]
    fn a_lock_that_comes_after_the_release_is_released() -> io::Result<()> {
        struct Late(Sender<()>);

        impl Held for Late {
            fn refresh(&mut self) -> Result<(), LockError> {
                Ok(())
            }
            fn confirm(&mut self) -> Result<(), LockError> {
                Ok(())
            }
            fn release(self) -> Vec<String> {
                _ = self.0.send(());
                Vec::new()
            }
        }

        let (release, released) = mpsc::channel();
        let keeper = Keeper::start(Pace::default())?;
        let keep = keeper.keep();
        keeper.release();
        assert_eq!(keeper.released(soon()), Some(Vec::new()));
        drop(keeper);
        keep(Late(release));
        assert!(released.recv_timeout(Duration::from_secs(30)).is_ok());
        Ok(())
    }

    #[test]
    fn a_wait_for_a_lock_that_does_not_answer_ends() -> io::Result<()> {
        struct Stuck(Receiver<()>);

        impl Held for Stuck {
            fn refresh(&mut self) -> Result<(), LockError> {
                Ok(())
            }
            fn confirm(&mut self) -> Result<(), LockError> {
                _ = self.0.recv();
                Ok(())
            }
            fn release(self) -> Vec<String> {
                Vec::new()
            }
        }

        let (unblock, blocked) = mpsc::channel();
        let keeper = Keeper::start(Pace::default())?;
        keeper.keep()(Stuck(blocked));
        let short = || Deadline::after(Instant::now(), Duration::from_millis(20));
        assert!(keeper.confirm(short()).is_err());
        keeper.release();
        assert_eq!(keeper.released(short()), None);
        // The late confirmation is passed over.
        drop(unblock);
        assert_eq!(keeper.released(soon()), Some(Vec::new()));
        Ok(())
    }
}
