//! hodd's logger: every line goes to stderr and, once a backup has opened it, to that run's
//! log file (`<state-dir>/runs/<run-id>/hodd.log`, a [`crate::state::RunDir`] name).
//!
//! A line reads `<UTC time> [run <id> ]hodd[<pid>] <level>: <message>`. The stamp and the
//! run tag are added by the process that owns the log, once: the supervisor stamps its own
//! lines, and the worker (started with [`Role::Relayed`]) writes only
//! `hodd[<pid>] <level>: <message>` to a pipe the supervisor relays ([`relay`]), stamping
//! each line when it is read. Worker lines therefore carry the time they reached the
//! supervisor; stdout and stderr are separate pipes, so a worker line and a protocol
//! message sent around the same moment may appear in either order.
//!
//! While a backup runs, its supervisor queues lines for stderr and the file ([`delivery`]),
//! so neither can stall supervision or the other. Every other process writes each line to
//! stderr itself. A failed write never interrupts backup or cleanup; what the run log is
//! known to miss goes to status ([`loss`]).

mod delivery;

use std::fs::File;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, OnceLock};

use hodd_repo::jiff::Timestamp;
use log::{Level, LevelFilter, Log, Metadata, Record};

use delivery::{Delivery, Limits};

/// Who stamps this process's lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Writes stamped lines itself.
    Owner,
    /// The worker: its stderr is relayed and stamped by the supervisor.
    Relayed,
}

/// Crates whose log output follows `-v`. Every other target (ureq, jiff and the
/// rest) stays at warn at every verbosity: their debug and trace output is
/// not audited for what it would persist into the run log.
const OWN: [&str; 4] = [
    env!("CARGO_CRATE_NAME"),
    "hodd_repo",
    "hodd_source",
    "hodd_vss",
];

/// The most verbose level `target` logs at for a `-v` count: 0 info, 1 debug, 2 or more
/// trace for hodd's own crates; warn for everything else.
pub fn floor(target: &str, verbosity: u8) -> LevelFilter {
    let root = target.split("::").next().unwrap_or(target);
    if !OWN.contains(&root) {
        return LevelFilter::Warn;
    }
    match verbosity {
        0 => LevelFilter::Info,
        1 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    }
}

struct Logger {
    role: OnceLock<Role>,
    verbosity: AtomicU8,
    /// `run <id>`, set once the backup has its run id, before its log file exists, so
    /// refusals between the two carry the run too.
    tag: OnceLock<String>,
    /// Set for a backup, by [`deliver`].
    delivery: OnceLock<Arc<Delivery>>,
}

static LOGGER: Logger = Logger {
    role: OnceLock::new(),
    verbosity: AtomicU8::new(0),
    tag: OnceLock::new(),
    delivery: OnceLock::new(),
};

fn tag(level: Level) -> &'static str {
    match level {
        Level::Error => "error",
        Level::Warn => "warn",
        Level::Info => "info",
        Level::Debug => "debug",
        Level::Trace => "trace",
    }
}

impl Logger {
    /// Adds this process's stamp to an already-formatted body (`hodd[pid] level: message`
    /// or a relayed worker line).
    fn stamped(&self, body: &str) -> String {
        if self.role.get() == Some(&Role::Relayed) {
            return format!("{body}\n");
        }
        match self.tag.get() {
            Some(tag) => format!("{} {tag} {body}\n", now()),
            None => format!("{} {body}\n", now()),
        }
    }

    fn emit(&self, body: &str) {
        let line = self.stamped(body);
        match self.delivery.get() {
            Some(delivery) => delivery.push(line.as_bytes()),
            None => _ = io::stderr().lock().write_all(line.as_bytes()),
        }
    }
}

/// A record's body, before the stamp.
fn body(level: Level, line: &str) -> String {
    format!("hodd[{}] {}: {line}", std::process::id(), tag(level))
}

fn now() -> String {
    #[expect(
        clippy::disallowed_methods,
        reason = "log lines carry the wall-clock time they were written"
    )]
    let now = Timestamp::now();
    format!("{now:.3}")
}

impl Log for Logger {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        m.level() <= floor(m.target(), self.verbosity.load(Ordering::Relaxed))
    }

    fn log(&self, r: &Record<'_>) {
        if self.enabled(r.metadata()) {
            let message = r.args().to_string();
            for line in lines(&message) {
                self.emit(&body(r.level(), line));
            }
        }
    }

    fn flush(&self) {}
}

pub fn init(verbose: u8, role: Role) {
    _ = LOGGER.role.set(role);
    if log::set_logger(&LOGGER).is_ok() {
        set_verbosity(verbose);
    }
}

/// Sets the `-v` count: the supervisor's from its command line, the worker's from its job.
pub fn set_verbosity(verbose: u8) {
    LOGGER.verbosity.store(verbose, Ordering::Relaxed);
    log::set_max_level(floor(env!("CARGO_CRATE_NAME"), verbose));
}

/// The lines of a message, each logged as its own stamped record so no line in the log
/// or the relay lacks its stamp. An empty message is one empty record.
fn lines(message: &str) -> impl Iterator<Item = &str> {
    let empty = message.is_empty().then_some("");
    message.lines().chain(empty)
}

/// Tags every later line with `run_id`. Once per process: a backup is one run. Messages
/// never spell the run themselves; the tag is the logger's.
pub fn tag_run(run_id: &str) {
    _ = LOGGER.tag.set(format!("run {run_id}"));
}

/// Queued delivery of this process's log. Dropping it flushes, on an unwind too.
pub struct Delivering(Arc<Delivery>);

impl Delivering {
    /// Waits for both sinks to take what is queued, within the run's flush budget.
    pub fn flush(&self) {
        self.0.flush();
    }
}

impl Drop for Delivering {
    fn drop(&mut self) {
        self.flush();
    }
}

/// Queues every later line instead of writing it where it is logged. Once per process.
pub fn deliver() -> io::Result<Delivering> {
    let delivery = Delivery::start(
        Limits::BACKUP,
        |dropped| {
            LOGGER.stamped(&body(
                Level::Warn,
                &format!(
                    "{dropped} log lines before this one were dropped: this log did not keep up"
                ),
            ))
        },
        io::stderr(),
    )?;
    _ = LOGGER.delivery.set(Arc::clone(&delivery));
    Ok(Delivering(delivery))
}

/// Copies every later line into `file`, the run's log. Once per process, after [`deliver`].
pub fn attach_file(file: File) -> io::Result<()> {
    LOGGER
        .delivery
        .get()
        .ok_or_else(|| io::Error::other("log delivery is not running"))?
        .attach(file)
}

/// Flushes the run log (stderr if there is none) and says what it is known to miss so far.
pub fn loss() -> Option<String> {
    LOGGER.delivery.get().and_then(|delivery| delivery.loss())
}

/// Longest relayed line kept; the rest of a longer line is discarded up to its newline.
const RELAY_LINE_MAX: usize = 16 << 10;

/// Copies the worker's stderr into the log line by line until end of file or until
/// `live` is cleared by [`revoke`]. Each line is stamped when read. A line over
/// [`RELAY_LINE_MAX`] keeps its head, marked truncated. An error means the rest was not
/// read.
pub fn relay(input: impl io::Read, live: &AtomicBool) -> io::Result<()> {
    relay_into(input, live, |line| match LOGGER.delivery.get() {
        Some(delivery) => delivery.relay(LOGGER.stamped(line).as_bytes(), live),
        None => LOGGER.emit(line),
    })
}

/// Clears `live`. Once this returns, its relay adds nothing more to the log.
pub fn revoke(live: &AtomicBool) {
    match LOGGER.delivery.get() {
        Some(delivery) => delivery.revoke(live),
        None => live.store(false, Ordering::Release),
    }
}

fn relay_into(
    input: impl io::Read,
    live: &AtomicBool,
    mut emit: impl FnMut(&str),
) -> io::Result<()> {
    let mut r = io::BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut truncated = false;
        let mut eof = false;
        let mut failed = None;
        loop {
            let avail = match r.fill_buf() {
                Ok(avail) => avail,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(e) => {
                    failed = Some(e);
                    eof = true;
                    break;
                }
            };
            if avail.is_empty() {
                eof = true;
                break;
            }
            let newline = avail.iter().position(|&b| b == b'\n');
            let end = newline.unwrap_or(avail.len());
            let room = RELAY_LINE_MAX - line.len();
            if end > room {
                truncated = true;
            }
            line.extend_from_slice(&avail[..end.min(room)]);
            r.consume(end + usize::from(newline.is_some()));
            if newline.is_some() {
                break;
            }
        }
        if !(eof && line.is_empty()) && live.load(Ordering::Acquire) {
            let text = String::from_utf8_lossy(line.strip_suffix(b"\r").unwrap_or(&line));
            if truncated {
                emit(&format!("{text} [line truncated]"));
            } else {
                emit(&text);
            }
        }
        if let Some(e) = failed {
            return Err(e);
        }
        if eof || !live.load(Ordering::Acquire) {
            return Ok(());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn dependencies_stay_at_warn() {
        assert_eq!(floor(env!("CARGO_CRATE_NAME"), 0), LevelFilter::Info);
        assert_eq!(floor("hodd::supervisor", 1), LevelFilter::Debug);
        assert_eq!(floor("hodd_repo::backend", 2), LevelFilter::Trace);
        assert_eq!(floor("hodd_vss", 5), LevelFilter::Trace);
        assert_eq!(floor("ureq::run", 2), LevelFilter::Warn);
        assert_eq!(floor("hoddish", 2), LevelFilter::Warn);
        assert_eq!(floor("jiff", 0), LevelFilter::Warn);
    }

    #[test]
    fn every_line_of_a_message_is_its_own_record() {
        assert_eq!(lines("a\r\nb\nc").collect::<Vec<_>>(), ["a", "b", "c"]);
        assert_eq!(lines("").collect::<Vec<_>>(), [""]);
        assert_eq!(lines("one").collect::<Vec<_>>(), ["one"]);
    }

    #[test]
    fn timestamps_are_utc_milliseconds() {
        let t = now();
        assert_eq!(t.len(), "2026-12-13T10:00:00.123Z".len(), "{t}");
        assert!(t.ends_with('Z'), "{t}");
    }

    fn relayed(input: &[u8]) -> io::Result<Vec<String>> {
        let live = AtomicBool::new(true);
        let mut out = Vec::new();
        relay_into(input, &live, |l| out.push(l.to_owned()))?;
        Ok(out)
    }

    #[test]
    fn relay_splits_lines_and_keeps_a_last_fragment() -> io::Result<()> {
        assert_eq!(
            relayed(b"hodd[1] warn: a\r\nthread panicked\n\ntail")?,
            ["hodd[1] warn: a", "thread panicked", "", "tail"]
        );
        assert!(relayed(b"")?.is_empty());
        Ok(())
    }

    #[test]
    fn relay_truncates_a_long_line_and_reads_the_next() -> io::Result<()> {
        let mut input = vec![b'x'; RELAY_LINE_MAX + 10];
        input.extend_from_slice(b"\nnext\n");
        let out = relayed(&input)?;
        assert_eq!(out.len(), 2);
        assert!(out[0].ends_with(" [line truncated]"));
        assert_eq!(out[0].len(), RELAY_LINE_MAX + " [line truncated]".len());
        assert_eq!(out[1], "next");
        Ok(())
    }

    #[test]
    fn relay_stops_when_switched_off() -> io::Result<()> {
        let live = AtomicBool::new(false);
        let mut out = Vec::new();
        relay_into(&b"a\nb\n"[..], &live, |l| out.push(l.to_owned()))?;
        assert!(out.is_empty());
        Ok(())
    }
}
