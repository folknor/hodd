//! The Windows requester: [`SnapshotSet`] is a handle onto a dedicated COM worker thread.

mod com;
mod requester;
mod status;
mod sys;
mod volume;
mod worker;

use std::any::Any;
use std::os::windows::ffi::OsStrExt;
use std::path::Path;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use crate::error::{Error, ErrorKind};
use crate::path::{self, BlockReason};
use crate::types::{Completion, Guid, Snapshot, SnapshotOptions, WriterIdentity, WriterStatus};
use crate::writer::WriterFinding;
use com::Budget;
use requester::Created;
use worker::Command;

fn worker_panic(payload: &(dyn Any + Send)) -> ErrorKind {
    let message = if let Some(message) = payload.downcast_ref::<String>() {
        message.clone()
    } else if let Some(message) = payload.downcast_ref::<&str>() {
        (*message).to_owned()
    } else {
        "non-string panic payload".to_owned()
    };
    ErrorKind::WorkerPanicked { message }
}

/// Longest create budget an `Instant` is asked to hold when neither the caller's deadline
/// nor `now + timeout` is representable: the longest single COM wait.
const LONGEST_WAIT: Duration = Duration::from_millis(4_294_967_294);

/// A live, writer-coordinated shadow copy set.
///
/// All COM work runs on one worker thread owned by the set; this handle holds only plain data
/// and the command channel, so it is `Send` and usable from STA or non-COM threads. No call
/// joins the worker: a join can hang in COM, also while unwinding. The worker owns cleanup
/// whether or not anyone is still listening for its reply, and logs what nobody received.
///
/// Finish with [`complete`](Self::complete) after the backup is committed to its destination,
/// or [`abort`](Self::abort); both hand back a [`Finishing`] the caller waits on for as long
/// as it chooses. [`leave`](Self::leave) keeps the set until process exit. Dropping the
/// handle signals abort without waiting: the worker cleans up on its own and logs any issue
/// with `log::warn!`; process exit is the last backstop (releasing the requester deletes the
/// auto-release set).
pub struct SnapshotSet {
    data: Created,
    commands: Sender<Command>,
}

// A buffered send can succeed just before the receiver is dropped. Keep the
// fallback with the payload so it also runs when an unread result is discarded.
struct Ready(Option<Result<Created, Error>>);

impl Drop for Ready {
    fn drop(&mut self) {
        match &self.0 {
            Some(Ok(created)) => {
                for prior in &created.prior_failures {
                    log::warn!("abandoned VSS create, earlier attempt: {prior}");
                }
            }
            Some(Err(e)) => log::warn!("abandoned VSS create failed: {e}"),
            None => {}
        }
    }
}

/// A create in progress ([`SnapshotSet::start`]). Dropping it abandons the create: the
/// worker sees both channels gone and tears down whatever it built.
pub struct Creating {
    ready: Receiver<Ready>,
    commands: Sender<Command>,
    deadline: Instant,
}

impl Creating {
    /// Waits up to `timeout` for the create. `Err(self)` only when this slice ran out and the
    /// create may still finish; every other outcome is terminal: the set, the create's
    /// failure, its own deadline passing (`Timeout`) or the worker's loss.
    pub fn wait(self, timeout: Duration) -> Result<Result<SnapshotSet, Error>, Self> {
        let now = Instant::now();
        if now >= self.deadline {
            return Ok(Err(Error::new(ErrorKind::Timeout {
                op: "create",
                cancel: None,
            })));
        }
        match self.ready.recv_timeout(timeout.min(self.deadline - now)) {
            Ok(mut ready) => Ok(ready
                .0
                .take()
                .unwrap_or_else(|| Err(ErrorKind::WorkerLost.into()))
                .map(|data| SnapshotSet {
                    data,
                    commands: self.commands,
                })),
            Err(RecvTimeoutError::Timeout) => Err(self),
            Err(RecvTimeoutError::Disconnected) => Ok(Err(Error::new(ErrorKind::WorkerLost))),
        }
    }
}

/// A `complete` or `abort` in progress. Dropping it stops listening; the worker still
/// finishes and logs what it would have reported.
pub struct Finishing<T> {
    reply: Receiver<T>,
}

impl<T> Finishing<T> {
    /// Waits up to `timeout`. `Err(self)` only when this slice ran out; a lost worker is
    /// `WorkerLost`.
    pub fn wait(self, timeout: Duration) -> Result<Result<T, Error>, Self> {
        match self.reply.recv_timeout(timeout) {
            Ok(value) => Ok(Ok(value)),
            Err(RecvTimeoutError::Timeout) => Err(self),
            Err(RecvTimeoutError::Disconnected) => Ok(Err(Error::new(ErrorKind::WorkerLost))),
        }
    }
}

impl SnapshotSet {
    /// Starts creating a snapshot set covering the volumes behind `roots` (and, per
    /// `opts.mounts()`, volumes mounted below them). The create's budget ends at the
    /// earlier of `deadline` and `opts.timeout()` from now, fixed here before the worker
    /// thread starts, so thread and COM setup count against it. The budget gates entry
    /// into synchronous COM calls; [`Creating::wait`] is the hard bound on the caller.
    pub fn start(
        roots: &[impl AsRef<Path>],
        opts: &SnapshotOptions,
        deadline: Option<Instant>,
    ) -> Result<Creating, Error> {
        let parsed = roots
            .iter()
            .map(|r| {
                let wide: Vec<u16> = r.as_ref().as_os_str().encode_wide().collect();
                path::parse(&wide).map_err(|e| Error::new(ErrorKind::InvalidPath(e)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let now = Instant::now();
        let deadline = match (deadline, now.checked_add(opts.timeout())) {
            (Some(d), Some(cap)) => d.min(cap),
            (Some(d), None) => d,
            (None, Some(cap)) => cap,
            (None, None) => now + LONGEST_WAIT,
        };
        let budget = Budget::by(deadline, opts.phase_timeout());
        let (ready_tx, ready) = mpsc::sync_channel(1);
        let (commands, command_rx) = mpsc::channel();
        let opts = opts.clone();
        std::thread::Builder::new()
            .name("hodd-vss".into())
            .spawn(move || {
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    worker::run(&parsed, &opts, budget, &ready_tx, &command_rx);
                }));
                if let Err(payload) = run {
                    log::warn!("{}", worker_panic(payload.as_ref()));
                }
            })
            .map_err(|e| Error::new(ErrorKind::WorkerSpawn(e)))?;
        Ok(Creating {
            ready,
            commands,
            deadline,
        })
    }

    /// [`start`](Self::start), waiting for the outcome.
    pub fn for_paths(
        roots: &[impl AsRef<Path>],
        opts: &SnapshotOptions,
        deadline: Option<Instant>,
    ) -> Result<Self, Error> {
        let mut creating = Self::start(roots, opts, deadline)?;
        loop {
            match creating.wait(LONGEST_WAIT) {
                Ok(result) => return result,
                Err(pending) => creating = pending,
            }
        }
    }

    pub fn set_id(&self) -> Guid {
        self.data.set_id
    }

    pub fn snapshots(&self) -> &[Snapshot] {
        &self.data.snapshots
    }

    /// Volumes that were skipped (`UnsupportedVolume::Skip`).
    pub fn skipped(&self) -> &[(String, BlockReason)] {
        &self.data.skipped
    }

    pub fn map(&self) -> &path::ShadowMap {
        &self.data.map
    }

    pub fn inventory(&self) -> &[WriterIdentity] {
        &self.data.inventory
    }

    /// Prepare and Snapshot statuses.
    pub fn writers(&self) -> &[WriterStatus] {
        &self.data.writers
    }

    pub fn writer_warnings(&self) -> &[WriterFinding] {
        &self.data.writer_warnings
    }

    pub fn warnings(&self) -> &[String] {
        &self.data.warnings
    }

    pub fn attempts(&self) -> u32 {
        self.data.attempts
    }

    /// Failed attempts that were retried.
    pub fn prior_failures(&self) -> &[Error] {
        &self.data.prior_failures
    }

    fn send<T>(self, command: impl FnOnce(Sender<T>) -> Command) -> Finishing<T> {
        let (reply, rx) = mpsc::channel();
        // A send to a lost worker drops the reply sender with it: the wait sees WorkerLost.
        _ = self.commands.send(command(reply));
        Finishing { reply: rx }
    }

    /// Signals `BackupComplete`, deletes the set and releases the requester. The
    /// [`Completion`] reports each outcome. `deadline` alone bounds the asynchronous
    /// waits for notification and writer status. Both share the remaining time, independently
    /// of the creation options. Synchronous COM calls, cancellation and teardown may overrun
    /// the deadline; the caller bounds its own wait through [`Finishing::wait`].
    /// `BackupComplete` that was never initiated (an expired deadline, a failed initiating
    /// call) or that failed definitely takes the abort path, since VSS requires
    /// `AbortBackup` for a backup that ends before `BackupComplete` returns; an ambiguous
    /// outcome does not.
    pub fn complete(self, deadline: Instant) -> Finishing<Completion> {
        self.send(|reply| Command::Complete { deadline, reply })
    }

    /// Aborts the backup (`AbortBackup`), deletes the set and releases the requester.
    pub fn abort(self) -> Finishing<Result<(), Error>> {
        self.send(|reply| Command::Abort { reply })
    }

    /// Keeps the set alive until process exit: neither `BackupComplete` nor `AbortBackup`
    /// is sent, and the worker stays parked on its command channel, whose sender is leaked
    /// on purpose (disconnecting it is the abort signal). For a set a reader may still be
    /// using, or when the process is about to end anyway. Process exit releases the
    /// requester, which deletes the auto-release set.
    pub fn leave(self) {
        std::mem::forget(self.commands);
    }
}

impl std::fmt::Debug for SnapshotSet {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("SnapshotSet")
            .field("set_id", &self.data.set_id)
            .field("snapshots", &self.data.snapshots)
            .finish_non_exhaustive()
    }
}
