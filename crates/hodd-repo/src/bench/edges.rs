use std::{
    sync::{Arc, Mutex, MutexGuard, PoisonError},
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::{Value, json};

use crate::{
    blob::packer::PACK_WRITER_QUEUE,
    observe::{Observer, Stage, State, Ticket},
};

/// The number of [`Stage`]s.
const STAGES: usize = 5;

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
    retained: usize,
    peak_retained: usize,
    requested: Option<Instant>,
    backlog_at_request: Option<[Stats; STAGES]>,
    recorded: Option<Instant>,
    observed: Option<Instant>,
    joins: [Option<Instant>; STAGES],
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
            "peak_retained_payload_bytes": sink.peak_retained,
            "final_retained_payload_bytes": sink.retained,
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
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.sink().stages[Stage::DataWriter as usize]
                .submitted_before_start
                .current
                > PACK_WRITER_QUEUE
            {
                return true;
            }
            std::thread::sleep(Duration::from_micros(250));
        }
        false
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
        sink.retained += bytes;
        sink.peak_retained = sink.peak_retained.max(sink.retained);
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
        let increment = |totals: &mut Totals| match state {
            State::Running => totals.started += 1,
            State::Completed => totals.completed += 1,
            State::Handoff => totals.yielded += 1,
        };
        increment(&mut counters.total);
        if after_request {
            increment(&mut counters.after_request);
        }
        sink.retained = sink
            .retained
            .checked_sub(self.bytes)
            .expect("retained ticket bytes underflow")
            + bytes;
        sink.peak_retained = sink.peak_retained.max(sink.retained);
        drop(sink);
        self.state = Some(state);
        self.bytes = bytes;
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
        sink.retained = sink
            .retained
            .checked_sub(self.bytes)
            .expect("retained ticket bytes underflow");
    }
}
