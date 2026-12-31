//! The backup pipeline's observation seam.
//!
//! One observer is attached to one archive, carried in the archive's [`Cancel`] state
//! (`Cancel::with_cancellation`), so every stage that can stop the backup can also report to it.
//! The shipped backup attaches none: each hook is one `Option` check. The benchmark
//! (`bench`) and the parity verifier (`verify`) attach their own implementations per
//! archive, so neither needs process-global or thread-local state, and the production
//! code path is the same whichever cargo features are enabled.
//!
//! An observer only watches. Its methods may take their own short locks, but must not
//! block on pipeline progress, unwind, or reach back into the backup (its `Cancel`, its
//! packers). Events are delivered from whichever thread produced them, so two events
//! can arrive in a different order than they happened; anything time-ordered carries the
//! instant captured at the transition itself.
//!
//! [`Cancel`]: crate::blob::packer::Cancel

use std::{
    sync::atomic::{AtomicU64, Ordering::Relaxed},
    time::Instant,
};

use crate::archiver::tree_archiver::TreeItem;

/// The pipeline stages whose items an observer can follow.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum Stage {
    /// The file readers' ordered map.
    Files,
    /// The data packer's compression map.
    Data,
    /// The tree packer's compression map.
    Trees,
    /// The data pack writer's queue.
    DataWriter,
    /// The tree pack writer's queue.
    TreeWriter,
}

/// Where an item followed by a [`Ticket`] moved to. An item starts out submitted to its
/// stage ([`Observer::track`]).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum State {
    /// Being transformed by a worker.
    Running,
    /// Transformed, not yet handed to the consumer.
    Completed,
    /// Handed to the consumer, not yet consumed.
    Handoff,
}

/// Follows one item through a stage.
pub(crate) trait Ticket: Send {
    /// The item moved to `state`, holding `bytes` if given, else what it held before.
    fn transition(&mut self, state: State, bytes: Option<usize>);
    /// The item, a stored blob, became part of the pack being assembled for its type. The
    /// pack leaves assembly when it is offered to its writer's stage.
    fn pack(self: Box<Self>);
    /// The item left the stage: consumed, or `dropped` unconsumed.
    fn release(self: Box<Self>, dropped: bool);
}

/// Receives the backup pipeline's events. Every method defaults to doing nothing.
pub(crate) trait Observer: Send + Sync {
    /// An item holding `bytes` entered `stage`; `None` when the observer does not follow it.
    fn track(&self, _stage: Stage, _bytes: usize) -> Option<Box<dyn Ticket>> {
        None
    }
    /// The backup's first cause was recorded at `_at`.
    fn cancel_recorded(&self, _at: Instant) {}
    /// A stage saw the stop flag at `_at`.
    fn cancel_observed(&self, _at: Instant) {}
    /// Every thread of `stage` is joined.
    fn joined(&self, _stage: Stage) {}
    /// A source file was opened for reading.
    fn file_opened(&self) {}
    /// A chunk of `_bytes` was read from a source file.
    fn chunk_read(&self, _bytes: u64) {}
    /// The tree assembler received `_item`, before it is applied.
    fn tree_item(&self, _item: &TreeItem) {}
    /// The skipped trees retained for repair now take `_bytes`.
    fn trees_retained(&self, _bytes: usize) {}
    /// `_blobs` of written packs are not in a saved index yet, those being uploaded included.
    fn index_pending(&self, _blobs: usize) {}
    /// The source walk ended, completely or not.
    fn walk_finished(&self) {}
    /// The archive is returning with every stage joined; `_stopped` if the backup was stopped.
    fn archive_returning(&self, _stopped: bool) {}
}

/// Releases a ticket exactly once: when taken by [`Work::consume`] or [`Ticketed::pack`], or
/// as dropped.
pub(crate) struct Ticketed(Option<Box<dyn Ticket>>);

impl Ticketed {
    /// Reports the item's move into the pack being assembled.
    pub(crate) fn pack(mut self) {
        if let Some(ticket) = self.0.take() {
            ticket.pack();
        }
    }
}

impl Drop for Ticketed {
    fn drop(&mut self) {
        if let Some(ticket) = self.0.take() {
            ticket.release(true);
        }
    }
}

/// An item and the ticket following it across the stage's hidden queues. Discarding a
/// `Work` releases the ticket as dropped.
pub(crate) struct Work<T> {
    item: T,
    ticket: Ticketed,
}

impl<T> Work<T> {
    /// Submits `item` holding `bytes` to `stage` of `observer`'s pipeline.
    pub(crate) fn track(
        observer: Option<&dyn Observer>,
        stage: Stage,
        item: T,
        bytes: usize,
    ) -> Self {
        Self {
            item,
            ticket: Ticketed(observer.and_then(|observer| observer.track(stage, bytes))),
        }
    }

    pub(crate) const fn item(&self) -> &T {
        &self.item
    }

    /// Takes the item apart from its ticket, for a consumer that decides what becomes of it.
    pub(crate) fn split(self) -> (T, Ticketed) {
        (self.item, self.ticket)
    }

    /// Transforms the item, reporting the run and the output's `bytes`.
    pub(crate) fn run<U>(
        self,
        transform: impl FnOnce(T) -> U,
        bytes: impl FnOnce(&U) -> usize,
    ) -> Work<U> {
        let Self { item, mut ticket } = self;
        if let Some(ticket) = &mut ticket.0 {
            ticket.transition(State::Running, None);
        }
        let item = transform(item);
        if let Some(ticket) = &mut ticket.0 {
            ticket.transition(State::Completed, Some(bytes(&item)));
        }
        Work { item, ticket }
    }

    /// Reports the handoff to the consumer.
    pub(crate) fn yielded(mut self) -> Self {
        if let Some(ticket) = &mut self.ticket.0 {
            ticket.transition(State::Handoff, None);
        }
        self
    }

    /// Releases the ticket as consumed and returns the item.
    pub(crate) fn consume(self) -> T {
        let Self { item, mut ticket } = self;
        if let Some(ticket) = ticket.0.take() {
            ticket.release(false);
        }
        item
    }
}

/// Counts the source work of the archives it is attached to (with
/// `BackupOptions::source_work`): files opened, chunks read and their bytes. Counts
/// accumulate across every archive sharing the handle.
#[derive(Debug, Default)]
pub struct SourceWork {
    file_opens: AtomicU64,
    chunks: AtomicU64,
    chunk_bytes: AtomicU64,
}

impl SourceWork {
    /// The counts so far, as `file_opens`, `chunks` and `chunk_bytes`.
    #[must_use]
    pub fn report(&self) -> serde_json::Value {
        serde_json::json!({
            "file_opens": self.file_opens.load(Relaxed),
            "chunks": self.chunks.load(Relaxed),
            "chunk_bytes": self.chunk_bytes.load(Relaxed),
        })
    }
}

impl Observer for SourceWork {
    fn file_opened(&self) {
        _ = self.file_opens.fetch_add(1, Relaxed);
    }

    fn chunk_read(&self, bytes: u64) {
        _ = self.chunks.fetch_add(1, Relaxed);
        _ = self.chunk_bytes.fetch_add(bytes, Relaxed);
    }
}
