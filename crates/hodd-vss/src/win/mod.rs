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
use std::sync::mpsc::{self, Sender};
use std::thread::JoinHandle;
use std::time::Instant;

use crate::error::{Error, ErrorKind};
use crate::path::{self, BlockReason};
use crate::types::{
    Completion, DeletionOutcome, Guid, Snapshot, SnapshotOptions, StatusReport, WriterIdentity,
    WriterStatus,
};
use crate::writer::WriterFinding;
use requester::Created;
use worker::{Command, Exit};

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

/// A live, writer-coordinated shadow copy set.
///
/// All COM work runs on one worker thread owned by the set; this handle holds only plain data,
/// so it is `Send + Sync` and usable from STA or non-COM threads.
///
/// Finish with [`complete`](Self::complete) after the backup is committed to its destination,
/// or [`abort`](Self::abort). Dropping the handle signals abort without waiting: the worker
/// cleans up on its own and logs any issue with `log::warn!`; process exit is the last
/// backstop (releasing the requester deletes the auto-release set).
pub struct SnapshotSet {
    data: Created,
    commands: Option<Sender<Command>>,
    worker: Option<JoinHandle<Exit>>,
}

impl SnapshotSet {
    /// Creates a snapshot set covering the volumes behind `roots` (and, per
    /// `opts.mounts()`, volumes mounted below them).
    pub fn for_paths(roots: &[impl AsRef<Path>], opts: &SnapshotOptions) -> Result<Self, Error> {
        let parsed = roots
            .iter()
            .map(|r| {
                let wide: Vec<u16> = r.as_ref().as_os_str().encode_wide().collect();
                path::parse(&wide).map_err(|e| Error::new(ErrorKind::InvalidPath(e)))
            })
            .collect::<Result<Vec<_>, _>>()?;
        let (ready_tx, ready_rx) = mpsc::sync_channel(1);
        let (commands, command_rx) = mpsc::channel();
        let opts = opts.clone();
        let worker = std::thread::Builder::new()
            .name("hodd-vss".into())
            .spawn(move || worker::run(&parsed, &opts, &ready_tx, &command_rx))
            .map_err(|e| Error::new(ErrorKind::WorkerSpawn(e)))?;
        match ready_rx.recv() {
            Ok(Ok(data)) => Ok(SnapshotSet {
                data,
                commands: Some(commands),
                worker: Some(worker),
            }),
            Ok(Err(e)) => {
                // The worker exits right after reporting a failed create.
                if let Err(payload) = worker.join() {
                    log::warn!("{}", worker_panic(payload.as_ref()));
                }
                Err(e)
            }
            Err(_) => Err(Error::new(match worker.join() {
                Err(payload) => worker_panic(payload.as_ref()),
                Ok(_) => ErrorKind::WorkerLost,
            })),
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

    fn finish(&mut self, cmd: Command) -> Result<Exit, ErrorKind> {
        // `complete` and `abort` consume the handle, so both are present.
        let (Some(commands), Some(worker)) = (self.commands.take(), self.worker.take()) else {
            return Err(ErrorKind::WorkerLost);
        };
        let _ = commands.send(cmd);
        worker
            .join()
            .map_err(|payload| worker_panic(payload.as_ref()))
    }

    /// Signals `BackupComplete`, deletes the set and releases the requester. The
    /// [`Completion`] reports each outcome. `deadline` alone bounds the asynchronous
    /// waits for notification and writer status. Both share the remaining time, independently
    /// of the creation options. Synchronous COM calls, cancellation and teardown may overrun
    /// the deadline.
    pub fn complete(mut self, deadline: Instant) -> Completion {
        let lost = |kind| Completion {
            notify: Err(Error::new(kind)),
            writers: StatusReport::NotCollected,
            deletion: DeletionOutcome::NotAttempted,
            cleanup: Vec::new(),
        };
        match self.finish(Command::Complete { deadline }) {
            Ok(Exit::Completed(c)) => c,
            Ok(_) => lost(ErrorKind::WorkerLost),
            Err(kind) => lost(kind),
        }
    }

    /// Aborts the backup (`AbortBackup`), deletes the set and releases the requester.
    pub fn abort(mut self) -> Result<(), Error> {
        match self.finish(Command::Abort) {
            Ok(Exit::Aborted(r)) => r,
            Ok(_) => Err(Error::new(ErrorKind::WorkerLost)),
            Err(kind) => Err(Error::new(kind)),
        }
    }
}

impl Drop for SnapshotSet {
    fn drop(&mut self) {
        // Disconnecting the channel is the abort signal. Do not join: a join can hang in COM,
        // also while unwinding.
        self.commands.take();
        self.worker.take();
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
