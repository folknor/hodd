//! Work the supervisor waits for but cannot cancel, on a thread it can leave behind.
//!
//! What a run does before its worker can block where nothing interrupts it: name resolution,
//! a connect to a server that is off, the system's certificate check, a share that does not
//! answer, key derivation. So the wait is given up instead. The thread is never joined, and
//! the run ends the process without it (`supervisor::backup`).
//!
//! A step may therefore only do what is harmless after the run moved on, which can be until
//! the always-after hooks are done:
//!
//! - It goes on with what it had begun, such as reading a second password file or listing a
//!   local repository. Nobody takes its result.
//! - What it logs from then on may still reach the run log, but not the status. The run warns
//!   that it did not wait for the step, and the rest concerns a result that nobody uses.
//! - It may keep what it holds, passwords included, until the process ends.
//! - It can still be using the cache when the next run starts, since the run lock is released
//!   first. That is safe: the cache is also shared with `hodd snapshots`, which takes no lock.
//!   Its files are written under another name and renamed, and one removed too many is only
//!   read from the repository again.
//!
//! The journal and the other files of the state directory are written on the supervisor's own
//! thread for that reason. An abandoned write could undo what the run still has to record.
//! Starting a hook or the worker is not a step either: it is part of the child's supervision
//! ([`platform::spawn`]), which ends a child whose start was given up.

use std::io;
use std::sync::Arc;
use std::sync::mpsc::{self, TryRecvError};
use std::thread;
use std::time::Instant;

use crate::deadline::{Cutoff, Deadline};
use crate::interrupt;
use crate::platform::{self, Wake};

/// A step that gave no result.
#[derive(Debug)]
pub struct Lost {
    pub why: Why,
    /// Its thread may still be running, so the process must be ended without it.
    pub running: bool,
}

#[derive(Debug)]
pub enum Why {
    Interrupt,
    Cutoff(Cutoff),
    Failed(io::Error),
}

impl Lost {
    fn failed(error: io::Error, running: bool) -> Self {
        Self {
            why: Why::Failed(error),
            running,
        }
    }
}

/// Wakes the supervisor when dropped, so also when the thread that holds it panics. What
/// the thread sends through must be dropped before it.
pub struct NotifyOnDrop(pub Arc<Wake>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        self.0.notify();
    }
}

/// Runs `step` on a thread of its own and waits for its result until an interrupt or `by`.
/// If either is already there, the step is not started.
pub fn wait_for<T: Send + 'static>(
    by: Deadline,
    step: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Lost> {
    wait_until(by, interrupt::requested, step)
}

/// [`wait_for`] with the interrupt read through `interrupted`, so tests can raise one.
fn wait_until<T: Send + 'static>(
    by: Deadline,
    interrupted: impl Fn() -> bool,
    step: impl FnOnce() -> T + Send + 'static,
) -> Result<T, Lost> {
    let left = || {
        if interrupted() {
            return Err(Why::Interrupt);
        }
        by.remaining(Instant::now()).map_err(Why::Cutoff)
    };
    left().map_err(|why| Lost {
        why,
        running: false,
    })?;
    let wake = Arc::new(Wake::new().map_err(|e| Lost::failed(e, false))?);
    let (tx, rx) = mpsc::sync_channel(1);
    let notify = NotifyOnDrop(Arc::clone(&wake));
    thread::Builder::new()
        .spawn(move || {
            // Locals drop in reverse order: the sender first, then the wake.
            let _notify = notify;
            let tx = tx;
            _ = tx.send(step());
        })
        .map_err(|e| Lost::failed(e, false))?;
    loop {
        // First, so a result that has arrived by now is not given up.
        match rx.try_recv() {
            Ok(result) => return Ok(result),
            Err(TryRecvError::Empty) => {}
            Err(TryRecvError::Disconnected) => {
                let error = io::Error::other("its thread ended without a result");
                return Err(Lost::failed(error, false));
            }
        }
        let left = left().map_err(|why| Lost { why, running: true })?;
        platform::wait_for_output(&wake, left).map_err(|e| Lost::failed(e, true))?;
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    use super::*;

    fn soon(ms: u64) -> Deadline {
        Deadline::after(Instant::now(), Duration::from_millis(ms))
    }

    #[test]
    fn a_step_is_waited_for_until_the_deadline_and_no_longer() {
        assert!(matches!(wait_for(soon(20_000), || 7), Ok(7)));

        let (release, held) = mpsc::channel::<()>();
        let started = Instant::now();
        let given_up = wait_for(soon(50), move || held.recv().is_ok());
        assert!(matches!(
            given_up,
            Err(Lost {
                why: Why::Cutoff(Cutoff::Own),
                running: true
            })
        ));
        assert!(started.elapsed() < Duration::from_secs(10));
        drop(release);
    }

    #[test]
    fn a_step_is_not_started_once_the_run_is_stopped() {
        let ran = Arc::new(AtomicBool::new(false));
        let step = || {
            let ran = Arc::clone(&ran);
            move || ran.store(true, Ordering::SeqCst)
        };
        assert!(matches!(
            wait_until(soon(20_000), || true, step()),
            Err(Lost {
                why: Why::Interrupt,
                running: false
            })
        ));
        assert!(matches!(
            wait_until(soon(0), || false, step()),
            Err(Lost {
                why: Why::Cutoff(_),
                running: false
            })
        ));
        // Only the two closures dropped above held the others.
        assert_eq!(Arc::strong_count(&ran), 1);
        assert!(!ran.load(Ordering::SeqCst));
    }

    /// A panic must wake the wait, not leave it to the deadline.
    #[test]
    fn a_step_that_panics_is_a_failure() {
        let started = Instant::now();
        let lost = wait_for(soon(60_000), || -> u8 { panic!("test panic in a step") });
        assert!(matches!(
            lost,
            Err(Lost {
                why: Why::Failed(_),
                running: false
            })
        ));
        assert!(started.elapsed() < Duration::from_secs(30));
    }
}
