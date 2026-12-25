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
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, RecvTimeoutError, SendError, Sender};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

use crate::error::{Error, ErrorKind};
use crate::path;
use crate::types::{Completion, Guid, Snapshot, SnapshotOptions, WriterIdentity, WriterStatus};
use crate::writer::WriterFinding;
use com::Budget;
use requester::Created;
pub use volume::probe_ancestor;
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

/// Poll interval for the synchronous wrapper, capped by the create deadline.
const LONGEST_WAIT: Duration = Duration::from_millis(4_294_967_294);
const CREATE_TIMEOUT: Duration = Duration::from_secs(600);
const PHASE_TIMEOUT: Duration = Duration::from_secs(180);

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
    notify: Option<Notify>,
}

type Notify = Arc<dyn Fn() + Send + Sync>;

/// A single reply. Publish its value or disconnect before waking the receiver.
pub(super) struct Reply<T> {
    sender: Sender<T>,
    // Fields drop in declaration order. Disconnect before notifying on worker loss.
    _notify: NotifyOnDrop,
}

impl<T> Reply<T> {
    fn channel(notify: Option<Notify>) -> (Self, Receiver<T>) {
        let (sender, receiver) = mpsc::channel();
        let reply = Self {
            sender,
            _notify: NotifyOnDrop(notify),
        };
        (reply, receiver)
    }

    fn send(self, value: T) -> Result<(), SendError<T>> {
        self.sender.send(value)
    }
}

struct NotifyOnDrop(Option<Notify>);

impl Drop for NotifyOnDrop {
    fn drop(&mut self) {
        if let Some(notify) = &self.0 {
            notify();
        }
    }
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
    notify: Option<Notify>,
}

impl Creating {
    /// The absolute create bound, including the library's own cap.
    pub fn deadline(&self) -> Instant {
        self.deadline
    }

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
                    notify: self.notify,
                })),
            Err(RecvTimeoutError::Timeout) => Err(self),
            Err(RecvTimeoutError::Disconnected) => Ok(Err(Error::new(ErrorKind::WorkerLost))),
        }
    }

    fn wait_to_end(mut self) -> Result<SnapshotSet, Error> {
        loop {
            match self.wait(LONGEST_WAIT) {
                Ok(result) => return result,
                Err(pending) => self = pending,
            }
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
    /// Starts creating a snapshot set covering the volumes behind `roots` and volumes mounted
    /// below them. The create budget ends at the earlier of `deadline` and 600 seconds
    /// from now, fixed before the worker starts so thread and COM setup count against it.
    /// The budget gates entry
    /// into synchronous COM calls; [`Creating::wait`] is the hard bound on the caller.
    pub fn start(
        roots: &[impl AsRef<Path>],
        opts: &SnapshotOptions,
        deadline: Option<Instant>,
    ) -> Result<Creating, Error> {
        let (creating, _worker) = Self::start_inner(roots, opts, deadline, None)?;
        Ok(creating)
    }

    /// Like [`start`](Self::start), with a readiness callback for each create and
    /// finish reply, including worker loss. The callback runs after publication or
    /// disconnection, possibly before the initiating method returns. It must return
    /// promptly and must not panic. Use a persistent wake such as an event, and call
    /// [`Creating::wait`] or [`Finishing::wait`] with zero timeout to read the outcome.
    pub fn start_with_notify(
        roots: &[impl AsRef<Path>],
        opts: &SnapshotOptions,
        deadline: Option<Instant>,
        notify: impl Fn() + Send + Sync + 'static,
    ) -> Result<Creating, Error> {
        let (creating, _worker) = Self::start_inner(roots, opts, deadline, Some(Arc::new(notify)))?;
        Ok(creating)
    }

    /// Also returns the worker thread. Only a test may join it: the join can hang in COM.
    fn start_inner(
        roots: &[impl AsRef<Path>],
        opts: &SnapshotOptions,
        deadline: Option<Instant>,
        notify: Option<Notify>,
    ) -> Result<(Creating, JoinHandle<()>), Error> {
        let parsed = roots
            .iter()
            .map(|r| {
                let wide: Vec<u16> = r.as_ref().as_os_str().encode_wide().collect();
                path::parse(&wide).map_err(|e| Error::new(ErrorKind::InvalidPath(e)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        if parsed.is_empty() {
            return Err(ErrorKind::NoRoots.into());
        }
        let cap = Instant::now() + CREATE_TIMEOUT;
        let deadline = deadline.map_or(cap, |deadline| deadline.min(cap));
        let budget = Budget::by(deadline, PHASE_TIMEOUT);
        let (ready_tx, ready) = Reply::channel(notify.clone());
        let (commands, command_rx) = mpsc::channel();
        let opts = opts.clone();
        let worker = std::thread::Builder::new()
            .name("hodd-vss".into())
            .spawn(move || {
                let run = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    worker::run(&parsed, &opts, budget, ready_tx, &command_rx);
                }));
                if let Err(payload) = run {
                    log::warn!("{}", worker_panic(payload.as_ref()));
                }
            })
            .map_err(|e| Error::new(ErrorKind::WorkerSpawn(e)))?;
        let creating = Creating {
            ready,
            commands,
            deadline,
            notify,
        };
        Ok((creating, worker))
    }

    /// [`start`](Self::start), waiting for the outcome.
    pub fn for_paths(
        roots: &[impl AsRef<Path>],
        opts: &SnapshotOptions,
        deadline: Option<Instant>,
    ) -> Result<Self, Error> {
        Self::start(roots, opts, deadline)?.wait_to_end()
    }

    pub fn set_id(&self) -> Guid {
        self.data.set_id
    }

    pub fn snapshots(&self) -> &[Snapshot] {
        &self.data.snapshots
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

    fn send<T>(self, command: impl FnOnce(Reply<T>) -> Command) -> Finishing<T> {
        let (reply, rx) = Reply::channel(self.notify);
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

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Mutex;
    use std::sync::mpsc::TryRecvError;

    use windows_core::GUID;

    use super::com::{ComGuard, check, hres, security};
    use super::sys::{VSS_CTX_ALL, VSS_E_OBJECT_NOT_FOUND};
    use crate::writer::{OtherWriters, WriterPolicy};

    /// Dropping the handle leaves no snapshot behind once the worker is done. A second
    /// requester asks VSS for each id, and must have found it while the set was alive.
    #[test]
    #[ignore = "needs an elevated Windows VM"]
    fn dropping_the_set_deletes_its_snapshots() -> anyhow::Result<()> {
        let exe = std::env::current_exe()?;
        let root = exe.parent().expect("the executable has a parent directory");
        let opts = SnapshotOptions::new(WriterPolicy {
            required: Vec::new(),
            others: OtherWriters::Warn,
        });
        let _com = ComGuard::init()?;
        security()?;
        let observer =
            requester::new_components(&Budget::until(Instant::now() + Duration::from_secs(60)))?;
        // SAFETY: a live requester on this thread.
        check("SetContext", unsafe { observer.SetContext(VSS_CTX_ALL) })?;

        let (creating, worker) = SnapshotSet::start_inner(&[root], &opts, None, None)?;
        let set = creating.wait_to_end()?;
        let ids: Vec<GUID> = set
            .snapshots()
            .iter()
            .map(|s| {
                let id = s.snapshot_id;
                GUID::from_values(id.data1, id.data2, id.data3, id.data4)
            })
            .collect();
        let visible = ids
            .iter()
            .try_for_each(|&id| requester::snapshot_properties(&observer, id, None).map(drop));

        // Join before judging `visible`, so no teardown runs into the next test.
        drop(set);
        assert!(worker.join().is_ok(), "the worker catches its own panics");
        assert!(!ids.is_empty());
        visible?;
        for id in ids {
            let error = requester::snapshot_properties(&observer, id, None)
                .expect_err("the snapshot must be gone");
            assert!(
                matches!(
                    error.kind,
                    ErrorKind::Com { hr, .. } if hr == hres(VSS_E_OBJECT_NOT_FOUND)
                ),
                "{error}"
            );
        }
        Ok(())
    }

    #[test]
    fn reply_notifies_after_publication_or_disconnect() {
        for value in [Some(42), None] {
            let (sender, receiver) = mpsc::channel();
            let receiver = Mutex::new(receiver);
            let (observed, result) = mpsc::channel();
            let reply = Reply {
                sender,
                _notify: NotifyOnDrop(Some(Arc::new(move || {
                    let receiver = receiver
                        .lock()
                        .unwrap_or_else(std::sync::PoisonError::into_inner);
                    assert!(observed.send(receiver.try_recv()).is_ok());
                }))),
            };
            if let Some(value) = value {
                assert!(reply.send(value).is_ok());
            } else {
                drop(reply);
            }
            assert_eq!(
                result.try_recv(),
                Ok(value.ok_or(TryRecvError::Disconnected))
            );
        }
    }
}
