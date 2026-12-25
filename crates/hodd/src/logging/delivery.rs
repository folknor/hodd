//! Queued delivery of a backup's log, so that a stalled sink cannot stop supervision.
//!
//! Stderr and the run log each have a byte-bounded queue and a writer thread. Admission
//! only copies bytes under one lock; the writers do all I/O outside it. One lock for both
//! queues gives the lines both accept the same order, and lets [`Delivery::revoke`] end a
//! relay for both at once.
//!
//! - The supervisor's own lines never wait for a sink: without room they are dropped and
//!   counted. Relayed lines may not use the last quarter of a queue, so a noisy worker
//!   does not crowd them out.
//! - A relayed line waits for room in the primary sink (the run log if there is one, else
//!   stderr), so a sink that is only slower than the worker loses nothing. These waits
//!   add up to at most [`Limits::relay_wait`] per run, after which relayed lines are dropped
//!   too. That is all a sink can hold back the worker: its stderr pipe needs no queue of
//!   its own while the relay keeps reading, and a line it wrote survives its death.
//! - Dropped lines are counted, in the log itself once the sink accepts writes again and
//!   in status ([`Delivery::loss`]).
//! - Flushes wait at most [`Limits::flush`] per sink and run, cut by a console close.
//!
//! Not covered: a hard stop loses what is queued, a panic message is written straight to
//! stderr, and a writer in uninterruptible I/O can delay the process's exit.

use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};
use std::thread;
use std::time::{Duration, Instant};

use crate::deadline::Deadline;

/// How often a flush looks for a console close.
const CLOSE_POLL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy)]
pub(super) struct Limits {
    /// Bytes queued per sink. The batch being written can hold as much again.
    pub(super) queue: usize,
    /// All the time relayed lines may wait for room in one run.
    pub(super) relay_wait: Duration,
    /// All the time flushes may wait for one sink in one run.
    pub(super) flush: Duration,
}

impl Limits {
    pub(super) const BACKUP: Self = Self {
        queue: 4 << 20,
        relay_wait: Duration::from_secs(30),
        flush: Duration::from_secs(5),
    };

    /// The part of a queue relayed lines may fill.
    fn relayed(&self) -> usize {
        self.queue - self.queue / 4
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Sink {
    Stderr,
    File,
}

struct Queue {
    /// Whole lines, each ending in a newline.
    bytes: Vec<u8>,
    lines: u64,
    /// Lines the writer took and has not finished, its drop notice included.
    writing: u64,
    dropped: u64,
    /// The part of `dropped` a notice in the log covers.
    noticed: u64,
    /// The first failed write.
    error: Option<String>,
    flush_left: Duration,
}

impl Queue {
    fn new(limits: &Limits) -> Self {
        Self {
            bytes: Vec::new(),
            lines: 0,
            writing: 0,
            dropped: 0,
            noticed: 0,
            error: None,
            flush_left: limits.flush,
        }
    }

    fn fits(&self, line: &[u8], limit: usize) -> bool {
        self.bytes.len() + line.len() <= limit
    }

    fn push(&mut self, line: &[u8], limit: usize) {
        if self.fits(line, limit) {
            self.bytes.extend_from_slice(line);
            self.lines += 1;
        } else {
            self.dropped += 1;
        }
    }

    fn has_work(&self) -> bool {
        self.lines > 0 || self.dropped > self.noticed
    }
}

struct State {
    stderr: Queue,
    file: Option<Queue>,
    relay_left: Duration,
}

impl State {
    fn queue(&mut self, sink: Sink) -> Option<&mut Queue> {
        match sink {
            Sink::Stderr => Some(&mut self.stderr),
            Sink::File => self.file.as_mut(),
        }
    }

    fn primary(&mut self) -> &mut Queue {
        self.file.as_mut().unwrap_or(&mut self.stderr)
    }

    fn push(&mut self, line: &[u8], limit: usize) {
        self.stderr.push(line, limit);
        if let Some(file) = &mut self.file {
            file.push(line, limit);
        }
    }
}

pub(super) struct Delivery {
    limits: Limits,
    state: Mutex<State>,
    /// Lines or a drop notice to write. Both writers wait on it.
    work: Condvar,
    /// Room in a queue, a finished batch or a revoked relay.
    progress: Condvar,
    /// Formats the notice for a count of dropped lines, newline included.
    notice: fn(u64) -> String,
}

impl Delivery {
    pub(super) fn start(
        limits: Limits,
        notice: fn(u64) -> String,
        stderr: impl Write + Send + 'static,
    ) -> io::Result<Arc<Self>> {
        let delivery = Arc::new(Self {
            limits,
            state: Mutex::new(State {
                stderr: Queue::new(&limits),
                file: None,
                relay_left: limits.relay_wait,
            }),
            work: Condvar::new(),
            progress: Condvar::new(),
            notice,
        });
        delivery.spawn_writer(Sink::Stderr, stderr)?;
        Ok(delivery)
    }

    /// Sends every later line to `file` too.
    pub(super) fn attach(self: &Arc<Self>, file: impl Write + Send + 'static) -> io::Result<()> {
        self.lock().file = Some(Queue::new(&self.limits));
        self.spawn_writer(Sink::File, file)
            .inspect_err(|_| self.lock().file = None)
    }

    fn spawn_writer(
        self: &Arc<Self>,
        sink: Sink,
        out: impl Write + Send + 'static,
    ) -> io::Result<()> {
        let delivery = Arc::clone(self);
        // Never joined: it may be stuck in a write, and process exit ends it.
        thread::Builder::new()
            .spawn(move || delivery.write(sink, out))
            .map(drop)
    }

    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    /// Queues a line of this process without waiting for either sink.
    pub(super) fn push(&self, line: &[u8]) {
        self.lock().push(line, self.limits.queue);
        self.work.notify_all();
    }

    /// Queues a worker's line, waiting for room in the primary sink within the run's
    /// budget. Does nothing once `live` was cleared by [`revoke`](Self::revoke).
    pub(super) fn relay(&self, line: &[u8], live: &AtomicBool) {
        let limit = self.limits.relayed();
        let mut state = self.lock();
        if line.len() <= limit && !state.primary().fits(line, limit) {
            let start = Instant::now();
            let budget = state.relay_left;
            while live.load(Ordering::Acquire) && !state.primary().fits(line, limit) {
                let left = budget.saturating_sub(start.elapsed());
                if left.is_zero() {
                    break;
                }
                state = self
                    .progress
                    .wait_timeout(state, left)
                    .unwrap_or_else(PoisonError::into_inner)
                    .0;
            }
            state.relay_left = budget.saturating_sub(start.elapsed());
        }
        if live.load(Ordering::Acquire) {
            state.push(line, limit);
        }
        drop(state);
        self.work.notify_all();
    }

    /// Clears `live`. Once this returns, its relay adds no line to either sink.
    pub(super) fn revoke(&self, live: &AtomicBool) {
        let state = self.lock();
        live.store(false, Ordering::Release);
        drop(state);
        self.progress.notify_all();
    }

    fn write(&self, sink: Sink, mut out: impl Write) {
        let mut torn = false;
        let mut write_line = |line: &[u8]| {
            let result = (|| {
                if torn {
                    out.write_all(b"\n")?;
                }
                out.write_all(line)
            })();
            torn = result.is_err();
            self.wrote(sink, result);
        };
        let mut batch = Vec::new();
        loop {
            batch.clear();
            let Some(dropped) = self.take(sink, &mut batch) else {
                return;
            };
            self.progress.notify_all();
            for line in batch.split_inclusive(|&b| b == b'\n') {
                write_line(line);
            }
            if dropped > 0 {
                let notice = (self.notice)(dropped);
                write_line(notice.as_bytes());
            }
        }
    }

    /// Waits for work and swaps the queue into the empty `batch`. Returns the drops the
    /// writer must report after it, or `None` if the sink was never attached.
    fn take(&self, sink: Sink, batch: &mut Vec<u8>) -> Option<u64> {
        let mut state = self.lock();
        loop {
            let queue = state.queue(sink)?;
            if queue.has_work() {
                std::mem::swap(&mut queue.bytes, batch);
                let dropped = queue.dropped - queue.noticed;
                queue.noticed = queue.dropped;
                queue.writing = queue.lines + u64::from(dropped > 0);
                queue.lines = 0;
                return Some(dropped);
            }
            state = self
                .work
                .wait(state)
                .unwrap_or_else(PoisonError::into_inner);
        }
    }

    fn wrote(&self, sink: Sink, result: io::Result<()>) {
        let mut state = self.lock();
        let Some(queue) = state.queue(sink) else {
            return;
        };
        queue.writing -= 1;
        if let Err(e) = result {
            queue.error.get_or_insert_with(|| e.to_string());
        }
        if queue.writing == 0 {
            drop(state);
            self.progress.notify_all();
        }
    }

    /// Waits for `sink` to write everything admitted, within what is left of its budget.
    fn settle(&self, sink: Sink) -> MutexGuard<'_, State> {
        let mut state = self.lock();
        loop {
            let Some(queue) = state.queue(sink) else {
                return state;
            };
            if !queue.has_work() && queue.writing == 0 {
                return state;
            }
            let start = Instant::now();
            let bound = Deadline::after(start, queue.flush_left).live();
            let Ok(left) = bound.remaining(start) else {
                return state;
            };
            state = self
                .progress
                .wait_timeout(state, left.min(CLOSE_POLL))
                .unwrap_or_else(PoisonError::into_inner)
                .0;
            if let Some(queue) = state.queue(sink) {
                queue.flush_left = queue.flush_left.saturating_sub(start.elapsed());
            }
        }
    }

    pub(super) fn flush(&self) {
        for sink in [Sink::File, Sink::Stderr] {
            drop(self.settle(sink));
        }
    }

    /// What the primary sink is known to miss after a flush, for status.
    pub(super) fn loss(&self) -> Option<String> {
        let (sink, name) = if self.lock().file.is_some() {
            (Sink::File, "the run log")
        } else {
            (Sink::Stderr, "the log on stderr")
        };
        let mut state = self.settle(sink);
        let queue = state.queue(sink)?;
        let mut parts = Vec::new();
        if let Some(e) = &queue.error {
            parts.push(format!("a write to it failed: {e}"));
        }
        if queue.dropped > 0 {
            parts.push(format!(
                "{} lines were dropped because it did not keep up",
                queue.dropped
            ));
        }
        let pending = queue.lines + queue.writing;
        if pending > 0 {
            parts.push(format!("{pending} lines were still not written"));
        }
        (!parts.is_empty()).then(|| format!("{name} is incomplete: {}", parts.join("; ")))
    }
}

#[cfg(test)]
mod tests {
    use std::sync::mpsc;

    use super::*;

    const LONG: Duration = Duration::from_secs(20);
    const SHORT: Duration = Duration::from_millis(50);

    fn limits(queue: usize) -> Limits {
        Limits {
            queue,
            relay_wait: LONG,
            flush: LONG,
        }
    }

    fn notice(n: u64) -> String {
        format!("dropped {n}\n")
    }

    /// A sink whose writes block until its gate opens (the sender is dropped).
    struct Gated {
        gate: mpsc::Receiver<()>,
        entered: mpsc::Sender<()>,
        out: Arc<Mutex<Vec<u8>>>,
    }

    impl Write for Gated {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            _ = self.entered.send(());
            _ = self.gate.recv();
            self.out
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    struct Gate {
        open: mpsc::Sender<()>,
        entered: mpsc::Receiver<()>,
        out: Arc<Mutex<Vec<u8>>>,
    }

    impl Gate {
        fn new() -> (Self, Gated) {
            let (open, gate) = mpsc::channel();
            let (entered_tx, entered) = mpsc::channel();
            let out = Arc::new(Mutex::new(Vec::new()));
            (
                Self {
                    open,
                    entered,
                    out: Arc::clone(&out),
                },
                Gated {
                    gate,
                    entered: entered_tx,
                    out,
                },
            )
        }

        /// Opens the gate, flushes, and returns what the sink received.
        fn finish(self, delivery: &Delivery) -> String {
            drop(self.open);
            delivery.flush();
            text(&self.out)
        }
    }

    #[derive(Clone, Default)]
    struct Shared(Arc<Mutex<Vec<u8>>>);

    impl Write for Shared {
        fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
            self.0
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .extend_from_slice(buf);
            Ok(buf.len())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn text(out: &Mutex<Vec<u8>>) -> String {
        String::from_utf8_lossy(&out.lock().unwrap_or_else(PoisonError::into_inner)).into_owned()
    }

    /// A delivery whose file writer is stuck in the write of `first`.
    fn stalled_file(limits: Limits) -> anyhow::Result<(Arc<Delivery>, Shared, Gate)> {
        let stderr = Shared::default();
        let (gate, file) = Gate::new();
        let delivery = Delivery::start(limits, notice, stderr.clone())?;
        delivery.attach(file)?;
        delivery.push(b"first\n");
        gate.entered.recv_timeout(LONG)?;
        Ok((delivery, stderr, gate))
    }

    #[test]
    fn a_stalled_file_drops_and_counts_without_holding_back_stderr() -> anyhow::Result<()> {
        let (delivery, stderr, gate) = stalled_file(limits(16))?;
        if let Some(file) = &mut delivery.lock().file {
            file.flush_left = SHORT;
        }
        // Two lines fit the queue; the rest and the oversized one are dropped.
        for line in ["aaaaaaa\n", "bbbbbbb\n", "ccccccc\n"] {
            delivery.push(line.as_bytes());
            drop(delivery.settle(Sink::Stderr));
        }
        delivery.push(b"longer than the whole queue\n");
        drop(delivery.settle(Sink::Stderr));
        assert_eq!(
            delivery.loss().as_deref(),
            Some(
                "the run log is incomplete: 2 lines were dropped because it did not keep up; 3 lines were still not written"
            )
        );
        // The budget is spent once, not per flush.
        assert!(
            delivery
                .lock()
                .file
                .as_ref()
                .is_some_and(|q| q.flush_left.is_zero())
        );
        assert_eq!(
            text(&stderr.0),
            "first\naaaaaaa\nbbbbbbb\nccccccc\ndropped 1\n"
        );
        if let Some(file) = &mut delivery.lock().file {
            file.flush_left = LONG;
        }
        assert_eq!(
            gate.finish(&delivery),
            "first\naaaaaaa\nbbbbbbb\ndropped 2\n"
        );
        Ok(())
    }

    #[test]
    fn relayed_lines_leave_room_for_the_supervisor() -> anyhow::Result<()> {
        let mut limits = limits(16);
        limits.relay_wait = Duration::ZERO;
        let (delivery, _, gate) = stalled_file(limits)?;
        let live = AtomicBool::new(true);
        delivery.relay(b"relay 1\n", &live);
        delivery.relay(b"relay 2\n", &live);
        delivery.push(b"superv.\n");
        assert_eq!(
            gate.finish(&delivery),
            "first\nrelay 1\nsuperv.\ndropped 1\n"
        );
        Ok(())
    }

    #[test]
    fn a_slow_sink_loses_no_relayed_line() -> anyhow::Result<()> {
        let (delivery, _, gate) = stalled_file(limits(64))?;
        let live = AtomicBool::new(true);
        let sent: String = (0..100).map(|n| format!("line {n}\n")).collect();
        thread::scope(|scope| {
            scope.spawn(|| {
                for line in sent.split_inclusive('\n') {
                    delivery.relay(line.as_bytes(), &live);
                }
            });
            // Six lines fill the relayed part of the queue; the seventh has to wait.
            while delivery.lock().file.as_ref().is_some_and(|q| q.lines < 6) {
                thread::yield_now();
            }
            // One write at a time, then the rest.
            for _ in 0..10 {
                _ = gate.open.send(());
            }
            drop(gate.open);
        });
        delivery.flush();
        assert_eq!(text(&gate.out), format!("first\n{sent}"));
        assert_eq!(delivery.loss(), None);
        Ok(())
    }

    /// The worker's side of a stalled run log: its writes go on once the budget is spent.
    #[test]
    fn a_worker_flood_outlives_a_stalled_file() -> anyhow::Result<()> {
        let mut limits = limits(4096);
        limits.relay_wait = SHORT;
        let (delivery, stderr, gate) = stalled_file(limits)?;
        let live = AtomicBool::new(true);
        let (input, mut worker) = io::pipe()?;
        let flood = "x".repeat(99) + "\n";
        // Well past the pipe's and the queue's capacity.
        const LINES: usize = 10_000;
        thread::scope(|scope| -> anyhow::Result<()> {
            let writer = scope.spawn(move || -> io::Result<()> {
                for _ in 0..LINES {
                    worker.write_all(flood.as_bytes())?;
                }
                Ok(())
            });
            super::super::relay_into(input, &live, |line| {
                delivery.relay(format!("{line}\n").as_bytes(), &live);
            })?;
            writer
                .join()
                .map_err(|_| anyhow::anyhow!("writer panicked"))??;
            Ok(())
        })?;
        assert!(text(&stderr.0).contains("xxx"));
        let received = gate.finish(&delivery);
        let kept = received.lines().filter(|l| l.starts_with('x')).count();
        assert!(
            received.ends_with(&notice(u64::try_from(LINES - kept)?)),
            "{kept} kept"
        );
        Ok(())
    }

    #[test]
    fn a_revoked_relay_wakes_and_adds_nothing() -> anyhow::Result<()> {
        let (delivery, stderr, gate) = stalled_file(limits(16))?;
        let live = AtomicBool::new(true);
        delivery.relay(b"relay 1\n", &live);
        let input = b"late 2\nlate 3\n";
        thread::scope(|scope| {
            let parked = scope.spawn(|| {
                super::super::relay_into(&input[..], &live, |line| {
                    delivery.relay(format!("{line}\n").as_bytes(), &live);
                })
            });
            thread::sleep(SHORT);
            delivery.revoke(&live);
            parked.join()
        })
        .map_err(|_| anyhow::anyhow!("relay panicked"))??;
        assert_eq!(gate.finish(&delivery), "first\nrelay 1\n");
        assert_eq!(text(&stderr.0), "first\nrelay 1\n");
        Ok(())
    }

    #[test]
    fn a_failed_write_is_reported_and_later_lines_are_tried() -> anyhow::Result<()> {
        struct FailsOnce(bool, Shared);
        impl Write for FailsOnce {
            fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
                if self.0 {
                    self.1.write(buf)
                } else if buf == b"lost\n" {
                    self.1.write(b"lo")
                } else {
                    self.0 = true;
                    Err(io::Error::other("disk full"))
                }
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }
        let file = Shared::default();
        let delivery = Delivery::start(limits(64), notice, io::sink())?;
        delivery.attach(FailsOnce(false, file.clone()))?;
        delivery.push(b"lost\n");
        delivery.push(b"kept\n");
        assert_eq!(
            delivery.loss().as_deref(),
            Some("the run log is incomplete: a write to it failed: disk full")
        );
        assert_eq!(text(&file.0), "lo\nkept\n");
        Ok(())
    }
}
