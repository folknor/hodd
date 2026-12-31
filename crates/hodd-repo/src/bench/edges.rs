use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    blob::packer::PACK_WRITER_QUEUE,
    observe::{Observer, Stage, State, Ticket},
    parallelism::budget::{PackerPayload, RENDEZVOUS_CAPACITY},
};

/// The number of [`Stage`]s.
const STAGES: usize = 5;

/// The stage a blob of `stage` is packed for, or `None` if `stage` handles no blobs.
const fn writer_of(stage: Stage) -> Option<Stage> {
    match stage {
        Stage::Data => Some(Stage::DataWriter),
        Stage::Trees => Some(Stage::TreeWriter),
        Stage::Files | Stage::DataWriter | Stage::TreeWriter => None,
    }
}

const STAGE_NAMES: [&str; STAGES] = [
    "files",
    "data_compression",
    "tree_compression",
    "data_writer",
    "tree_writer",
];

#[derive(Clone, Copy, Default, Serialize)]
struct Occupancy {
    current: usize,
    peak: usize,
    bytes: usize,
    peak_bytes: usize,
}

impl Occupancy {
    fn add(&mut self, bytes: usize) {
        self.current += 1;
        self.peak = self.peak.max(self.current);
        self.bytes += bytes;
        self.peak_bytes = self.peak_bytes.max(self.bytes);
    }

    fn remove(&mut self, bytes: usize) {
        self.current = self
            .current
            .checked_sub(1)
            .expect("ticket occupancy underflow");
        self.bytes = self
            .bytes
            .checked_sub(bytes)
            .expect("ticket byte occupancy underflow");
    }
}

/// An amount that is reported as it changes.
#[derive(Clone, Copy, Default, Serialize)]
struct Level {
    current: usize,
    peak: usize,
}

impl Level {
    /// Returns the level before.
    fn set(&mut self, to: usize) -> usize {
        self.peak = self.peak.max(to);
        std::mem::replace(&mut self.current, to)
    }
}

#[derive(Clone, Copy, Default, Serialize)]
struct Totals {
    submitted: u64,
    started: u64,
    completed: u64,
    yielded: u64,
    dropped: u64,
}

#[derive(Clone, Copy, Default, Serialize)]
struct Stats {
    total: Totals,
    after_request: Totals,
    submitted_before_start: Occupancy,
    running: Occupancy,
    completed_before_yield: Occupancy,
    handoff_after_yield: Occupancy,
    /// The largest item as it entered the stage, and as its worker left it.
    largest_submitted_bytes: usize,
    largest_completed_bytes: usize,
    /// For a pack writer, the bytes of the pack being assembled for it.
    assembling_bytes: Level,
}

impl Stats {
    /// The occupancy of `state`; `None` is submitted, not yet started.
    fn occupancy(&mut self, state: Option<State>) -> &mut Occupancy {
        match state {
            None => &mut self.submitted_before_start,
            Some(State::Running) => &mut self.running,
            Some(State::Completed) => &mut self.completed_before_yield,
            Some(State::Handoff) => &mut self.handoff_after_yield,
        }
    }
}

#[derive(Default)]
struct Measurements {
    stages: [Stats; STAGES],
    /// Payload held at all the points measured: tickets, packs being assembled and trees.
    retained: Level,
    /// Of that, what the packers hold: neither file results nor retained trees.
    packed: Level,
    trees_retained: Level,
    index_pending: Level,
    requested: Option<Instant>,
    backlog_at_request: Option<[Stats; STAGES]>,
    recorded: Option<Instant>,
    observed: Option<Instant>,
    joins: [Option<Instant>; STAGES],
}

impl Measurements {
    /// Sets what is held in all, after the change to the stage or the trees it comes from.
    fn retain(&mut self, bytes: usize) {
        _ = self.retained.set(bytes);
        let files = &self.stages[Stage::Files as usize];
        let results = files.completed_before_yield.bytes + files.handoff_after_yield.bytes;
        _ = self
            .packed
            .set(bytes.saturating_sub(results + self.trees_retained.current));
    }

    /// Whether a packer whose writer is stuck holds all it can: a blob in every slot
    /// before the compressors, a result in each of them, one result handed on, and behind
    /// the pack being written a full queue and one more pack.
    fn is_full(&self, stage: Stage, writer: Stage, packer: &PackerPayload) -> bool {
        let blobs = &self.stages[stage as usize];
        let packs = &self.stages[writer as usize];
        blobs.submitted_before_start.current == packer.waiting()
            && blobs.running.current == 0
            && blobs.completed_before_yield.current == packer.compressors
            && blobs.handoff_after_yield.current == 1 + RENDEZVOUS_CAPACITY
            && packs.submitted_before_start.current == PACK_WRITER_QUEUE + 1
            && packs.running.current == 1
    }
}

/// One archive's measurements, shared by its stages and the synthetic sink.
#[derive(Clone, Default)]
pub(super) struct Edges(Arc<Mutex<Measurements>>);

impl std::fmt::Debug for Edges {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Edges")
    }
}

impl Edges {
    fn sink(&self) -> MutexGuard<'_, Measurements> {
        self.0.lock().unwrap_or_else(PoisonError::into_inner)
    }

    pub(super) fn request_stop(&self) {
        let mut sink = self.sink();
        sink.requested = Some(Instant::now());
        sink.backlog_at_request = Some(sink.stages);
    }

    pub(super) fn report(&self, start: Instant, end: Instant) -> Value {
        let sink = self.sink();
        let from_start = |instant: Instant| instant.saturating_duration_since(start).as_secs_f64();
        let since_request = |instant: Instant| {
            sink.requested
                .map(|request| instant.saturating_duration_since(request).as_secs_f64())
        };
        let describe = |stats: &[Stats; STAGES]| -> serde_json::Map<String, Value> {
            STAGE_NAMES
                .into_iter()
                .zip(stats)
                .map(|(name, stats)| (name.to_owned(), json!(stats)))
                .collect()
        };
        let joins: serde_json::Map<String, Value> = STAGE_NAMES
            .into_iter()
            .zip(sink.joins)
            .map(|(name, at)| (name.to_owned(), json!(at.map(from_start))))
            .collect();
        json!({
            "stages": describe(&sink.stages),
            "peak_retained_payload_bytes": sink.retained.peak,
            "final_retained_payload_bytes": sink.retained.current,
            "trees_retained_bytes": sink.trees_retained,
            "index_pending_blobs": sink.index_pending,
            "joined_seconds_from_start": joins,
            "cancel": sink.requested.map(|request| json!({
                "request_seconds_from_start": from_start(request),
                "request_to_recorded_seconds": sink.recorded.and_then(since_request),
                "request_to_observed_seconds": sink.observed.and_then(since_request),
                "request_to_last_join_seconds": sink.joins.into_iter().flatten().max().and_then(since_request),
                "request_to_return_seconds": since_request(end),
                "backlog_at_request": sink.backlog_at_request.as_ref().map(describe),
            })),
        })
    }

    pub(super) fn writer_backlogged(&self, timeout: Duration) -> bool {
        self.wait(timeout, |sink| {
            sink.stages[Stage::DataWriter as usize]
                .submitted_before_start
                .current
                > PACK_WRITER_QUEUE
        })
    }

    fn wait(&self, timeout: Duration, reached: impl Fn(&Measurements) -> bool) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if reached(&self.sink()) {
                return true;
            }
            std::thread::sleep(Duration::from_micros(250));
        }
        false
    }

    /// Waits until the packer of `stage`, whose writer calls this, is full, and checks that
    /// it stays so. Returns whether it did and what it holds. A slot that `packer` does not
    /// know fills in the pause, unless its thread is held up for so long.
    pub(super) fn fill(
        &self,
        stage: Stage,
        writer: Stage,
        packer: &PackerPayload,
    ) -> (bool, Value) {
        const SETTLE: Duration = Duration::from_millis(100);

        if self.wait(super::pipeline::GATE_TIMEOUT, |sink| {
            sink.is_full(stage, writer, packer)
        }) {
            std::thread::sleep(SETTLE);
        }
        let sink = self.sink();
        let blobs = sink.stages[stage as usize];
        let packs = sink.stages[writer as usize];
        let held = json!({
            "blobs_waiting": blobs.submitted_before_start.current,
            "blobs_running": blobs.running.current,
            "blobs_completed": blobs.completed_before_yield.current,
            "blobs_handed_on": blobs.handoff_after_yield.current,
            "packs_waiting": packs.submitted_before_start.current,
            "packs_being_written": packs.running.current,
            "payload_bytes": blobs.submitted_before_start.bytes
                + blobs.running.bytes
                + blobs.completed_before_yield.bytes
                + blobs.handoff_after_yield.bytes
                + packs.submitted_before_start.bytes
                + packs.running.bytes,
        });
        (sink.is_full(stage, writer, packer), held)
    }

    /// The largest blob of `stage`, before compression and as stored.
    pub(super) fn largest_blob(&self, stage: Stage) -> (u64, u64) {
        let stats = self.sink().stages[stage as usize];
        (
            stats.largest_submitted_bytes as u64,
            stats.largest_completed_bytes as u64,
        )
    }

    /// The most finished items of `stage` that waited for their ordered yield at once, and
    /// the most bytes such items held.
    pub(super) fn waiting_results(&self, stage: Stage) -> (usize, usize) {
        let waiting = self.sink().stages[stage as usize].completed_before_yield;
        (waiting.peak, waiting.peak_bytes)
    }

    /// The most payload bytes in the packers, retained tree bytes and pending index entries held.
    pub(super) fn peaks(&self) -> (usize, usize, usize) {
        let sink = self.sink();
        (
            sink.packed.peak,
            sink.trees_retained.peak,
            sink.index_pending.peak,
        )
    }
}

/// Keeps the earliest of the instants delivered: callbacks can arrive out of order.
fn earliest(slot: &mut Option<Instant>, at: Instant) {
    *slot = Some(slot.map_or(at, |seen| seen.min(at)));
}

impl Observer for Edges {
    fn track(&self, stage: Stage, bytes: usize) -> Option<Box<dyn Ticket>> {
        let mut sink = self.sink();
        let after_request = sink.requested.is_some();
        let stats = &mut sink.stages[stage as usize];
        stats.total.submitted += 1;
        stats.after_request.submitted += u64::from(after_request);
        stats.occupancy(None).add(bytes);
        stats.largest_submitted_bytes = stats.largest_submitted_bytes.max(bytes);
        // An offered pack is the one that was being assembled.
        let assembled = stats.assembling_bytes.set(0);
        let retained = sink
            .retained
            .current
            .checked_sub(assembled)
            .expect("assembled pack bytes underflow")
            + bytes;
        sink.retain(retained);
        drop(sink);
        Some(Box::new(EdgeTicket {
            edges: self.clone(),
            stage,
            state: None,
            bytes,
        }))
    }

    fn cancel_recorded(&self, at: Instant) {
        earliest(&mut self.sink().recorded, at);
    }

    fn cancel_observed(&self, at: Instant) {
        earliest(&mut self.sink().observed, at);
    }

    fn trees_retained(&self, bytes: usize) {
        let mut sink = self.sink();
        let before = sink.trees_retained.set(bytes);
        let retained = sink
            .retained
            .current
            .checked_sub(before)
            .expect("retained tree bytes underflow")
            + bytes;
        sink.retain(retained);
    }

    fn index_pending(&self, blobs: usize) {
        _ = self.sink().index_pending.set(blobs);
    }

    fn joined(&self, stage: Stage) {
        self.sink().joins[stage as usize] = Some(Instant::now());
    }
}

struct EdgeTicket {
    edges: Edges,
    stage: Stage,
    state: Option<State>,
    bytes: usize,
}

impl Ticket for EdgeTicket {
    fn transition(&mut self, state: State, bytes: Option<usize>) {
        let bytes = bytes.unwrap_or(self.bytes);
        let mut sink = self.edges.sink();
        let after_request = sink.requested.is_some();
        let counters = &mut sink.stages[self.stage as usize];
        counters.occupancy(self.state).remove(self.bytes);
        counters.occupancy(Some(state)).add(bytes);
        if state == State::Completed {
            counters.largest_completed_bytes = counters.largest_completed_bytes.max(bytes);
        }
        let increment = |totals: &mut Totals| match state {
            State::Running => totals.started += 1,
            State::Completed => totals.completed += 1,
            State::Handoff => totals.yielded += 1,
        };
        increment(&mut counters.total);
        if after_request {
            increment(&mut counters.after_request);
        }
        let retained = sink
            .retained
            .current
            .checked_sub(self.bytes)
            .expect("retained ticket bytes underflow")
            + bytes;
        sink.retain(retained);
        drop(sink);
        self.state = Some(state);
        self.bytes = bytes;
    }

    fn pack(self: Box<Self>) {
        let Some(writer) = writer_of(self.stage) else {
            return self.release(false);
        };
        let mut sink = self.edges.sink();
        sink.stages[self.stage as usize]
            .occupancy(self.state)
            .remove(self.bytes);
        // The bytes stay retained, now in the pack.
        let assembling = &mut sink.stages[writer as usize].assembling_bytes;
        _ = assembling.set(assembling.current + self.bytes);
        drop(sink);
    }

    fn release(self: Box<Self>, dropped: bool) {
        let mut sink = self.edges.sink();
        let after_request = sink.requested.is_some();
        let counters = &mut sink.stages[self.stage as usize];
        counters.occupancy(self.state).remove(self.bytes);
        if dropped {
            counters.total.dropped += 1;
            counters.after_request.dropped += u64::from(after_request);
        }
        let retained = sink
            .retained
            .current
            .checked_sub(self.bytes)
            .expect("retained ticket bytes underflow");
        sink.retain(retained);
    }
}
