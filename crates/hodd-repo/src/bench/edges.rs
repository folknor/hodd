use std::{
    sync::{Mutex, MutexGuard, OnceLock, PoisonError},
    time::{Duration, Instant},
};

use serde::Serialize;
use serde_json::{Value, json};

#[derive(Clone, Copy)]
pub(crate) enum Stage {
    Files,
    Data,
    Trees,
    DataWriter,
    TreeWriter,
}

impl Stage {
    const NAMES: [&str; 5] = [
        "files",
        "data_compression",
        "tree_compression",
        "data_writer",
        "tree_writer",
    ];
}

#[derive(Clone, Copy)]
enum State {
    Submitted,
    Running,
    Completed,
    Handoff,
}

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
        self.current -= 1;
        self.bytes -= bytes;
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
    fn occupancy(&mut self, state: State) -> &mut Occupancy {
        match state {
            State::Submitted => &mut self.submitted_before_start,
            State::Running => &mut self.running,
            State::Completed => &mut self.completed_before_yield,
            State::Handoff => &mut self.handoff_after_yield,
        }
    }
}

#[derive(Default)]
struct Measurements {
    stages: [Stats; 5],
    retained: usize,
    peak_retained: usize,
    requested: Option<Instant>,
    backlog_at_request: Option<[Stats; 5]>,
    recorded: Option<Instant>,
    observed: Option<Instant>,
    joins: [Option<Instant>; 5],
}

static SINK: OnceLock<Mutex<Measurements>> = OnceLock::new();

pub(super) fn enable() -> anyhow::Result<()> {
    SINK.set(Mutex::default())
        .map_err(|_| anyhow::anyhow!("pipeline measurements are already active"))
}

fn sink() -> Option<MutexGuard<'static, Measurements>> {
    SINK.get()
        .map(|sink| sink.lock().unwrap_or_else(PoisonError::into_inner))
}

pub(super) fn request_stop() {
    if let Some(mut sink) = sink() {
        sink.requested = Some(Instant::now());
        sink.backlog_at_request = Some(sink.stages);
    }
}

pub(crate) fn cancel_recorded() {
    if let Some(mut sink) = sink() {
        _ = sink.recorded.get_or_insert_with(Instant::now);
    }
}

pub(crate) fn cancel_observed() {
    if let Some(mut sink) = sink() {
        _ = sink.observed.get_or_insert_with(Instant::now);
    }
}

pub(crate) fn joined(stage: Stage) {
    if let Some(mut sink) = sink() {
        sink.joins[stage as usize] = Some(Instant::now());
    }
}

pub(super) fn report(start: Instant, end: Instant) -> Option<Value> {
    let sink = sink()?;
    let from_start = |instant: Instant| instant.saturating_duration_since(start).as_secs_f64();
    let since_request = |instant: Instant| {
        sink.requested
            .map(|request| instant.saturating_duration_since(request).as_secs_f64())
    };
    let describe = |stats: &[Stats; 5]| -> serde_json::Map<String, Value> {
        Stage::NAMES
            .into_iter()
            .zip(stats)
            .map(|(name, stats)| (name.to_owned(), json!(stats)))
            .collect()
    };
    let joins: serde_json::Map<String, Value> = Stage::NAMES
        .into_iter()
        .zip(sink.joins)
        .map(|(name, at)| (name.to_owned(), json!(at.map(from_start))))
        .collect();
    Some(json!({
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
    }))
}

pub(super) fn writer_backlogged(timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if sink().is_some_and(|sink| {
            sink.stages[Stage::DataWriter as usize]
                .submitted_before_start
                .current
                >= 2
        }) {
            return true;
        }
        std::thread::sleep(Duration::from_micros(250));
    }
    false
}

struct Ticket {
    stage: Stage,
    state: State,
    bytes: usize,
}

impl Ticket {
    fn transition(&mut self, state: State, bytes: usize) {
        let Some(mut sink) = sink() else { return };
        let after_request = sink.requested.is_some();
        let counters = &mut sink.stages[self.stage as usize];
        counters.occupancy(self.state).remove(self.bytes);
        counters.occupancy(state).add(bytes);
        let increment = |totals: &mut Totals| match state {
            State::Submitted => totals.submitted += 1,
            State::Running => totals.started += 1,
            State::Completed => totals.completed += 1,
            State::Handoff => totals.yielded += 1,
        };
        increment(&mut counters.total);
        if after_request {
            increment(&mut counters.after_request);
        }
        sink.retained = sink.retained - self.bytes + bytes;
        sink.peak_retained = sink.peak_retained.max(sink.retained);
        self.state = state;
        self.bytes = bytes;
    }

    fn release(&self, dropped: bool) {
        let Some(mut sink) = sink() else { return };
        let after_request = sink.requested.is_some();
        let counters = &mut sink.stages[self.stage as usize];
        counters.occupancy(self.state).remove(self.bytes);
        if dropped {
            counters.total.dropped += 1;
            counters.after_request.dropped += u64::from(after_request);
        }
        sink.retained -= self.bytes;
    }
}

/// The ticket follows an item across hidden engine queues and releases on discard.
pub(crate) struct Work<T> {
    item: T,
    ticket: Option<Ticket>,
}

impl<T> Work<T> {
    pub(crate) fn run<U>(
        mut self,
        transform: impl FnOnce(T) -> U,
        bytes: impl FnOnce(&U) -> usize,
    ) -> Work<U> {
        if let Some(ticket) = &mut self.ticket {
            ticket.transition(State::Running, ticket.bytes);
        }
        let item = transform(self.item);
        if let Some(ticket) = &mut self.ticket {
            ticket.transition(State::Completed, bytes(&item));
        }
        Work {
            item,
            ticket: self.ticket,
        }
    }

    pub(crate) fn yielded(mut self) -> Self {
        if let Some(ticket) = &mut self.ticket {
            ticket.transition(State::Handoff, ticket.bytes);
        }
        self
    }

    pub(crate) fn consume(mut self) -> T {
        if let Some(ticket) = self.ticket.take() {
            ticket.release(false);
            std::mem::forget(ticket);
        }
        self.item
    }
}

impl Drop for Ticket {
    fn drop(&mut self) {
        self.release(true);
    }
}

pub(crate) fn track<T>(stage: Stage, item: T, bytes: usize) -> Work<T> {
    let ticket = sink().map(|mut sink| {
        let after_request = sink.requested.is_some();
        let stats = &mut sink.stages[stage as usize];
        stats.total.submitted += 1;
        stats.after_request.submitted += u64::from(after_request);
        stats.occupancy(State::Submitted).add(bytes);
        sink.retained += bytes;
        sink.peak_retained = sink.peak_retained.max(sink.retained);
        Ticket {
            stage,
            state: State::Submitted,
            bytes,
        }
    });
    Work { item, ticket }
}
