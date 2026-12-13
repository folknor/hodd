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
//! Stderr and the file are written under separate locks, so a stalled file never holds
//! back stderr. Write failures are ignored on stderr (a broken diagnostic stream must not
//! interrupt backup or cleanup); the first failure on the file is kept for status.

use std::fs::File;
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};

use hodd_repo::jiff::Timestamp;
use log::{Level, LevelFilter, Log, Metadata, Record};

/// Who stamps this process's lines.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    /// Writes stamped lines itself.
    Owner,
    /// The worker: its stderr is relayed and stamped by the supervisor.
    Relayed,
}

/// Crates whose log output follows `-v`. Every other target (reqwest, jiff, the
/// platform verifier) stays at warn at every verbosity: their debug and trace output is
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

/// The run log of the backup in progress.
struct RunLog {
    file: Mutex<File>,
    /// The first failed write, reported in status by [`take_file_error`].
    error: Mutex<Option<String>>,
}

struct Logger {
    role: OnceLock<Role>,
    verbosity: AtomicU8,
    /// `run <id>`, set once the backup has its run id, before its log file exists, so
    /// refusals between the two carry the run too.
    tag: OnceLock<String>,
    run: OnceLock<RunLog>,
}

static LOGGER: Logger = Logger {
    role: OnceLock::new(),
    verbosity: AtomicU8::new(0),
    tag: OnceLock::new(),
    run: OnceLock::new(),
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
    /// Writes one already-formatted body (`hodd[pid] level: message` or a relayed worker
    /// line) with this process's stamp, to stderr and the run log.
    fn emit(&self, body: &str) {
        if self.role.get() == Some(&Role::Relayed) {
            _ = writeln!(io::stderr().lock(), "{body}");
            return;
        }
        let line = match self.tag.get() {
            Some(tag) => format!("{} {tag} {body}\n", now()),
            None => format!("{} {body}\n", now()),
        };
        _ = io::stderr().lock().write_all(line.as_bytes());
        if let Some(run) = self.run.get() {
            let written = run
                .file
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .write_all(line.as_bytes());
            if let Err(e) = written {
                run.error
                    .lock()
                    .unwrap_or_else(PoisonError::into_inner)
                    .get_or_insert_with(|| e.to_string());
            }
        }
    }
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
                self.emit(&format!(
                    "hodd[{}] {}: {line}",
                    std::process::id(),
                    tag(r.level())
                ));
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

/// Copies every later line into `file`, the run's log. Once per process.
pub fn attach_file(file: File) {
    _ = LOGGER.run.set(RunLog {
        file: Mutex::new(file),
        error: Mutex::new(None),
    });
}

/// The first write to the run log that failed, if any.
pub fn take_file_error() -> Option<String> {
    LOGGER.run.get().and_then(|run| {
        run.error
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .take()
    })
}

/// Longest relayed line kept; the rest of a longer line is discarded up to its newline.
const RELAY_LINE_MAX: usize = 16 << 10;

/// Copies the worker's stderr into the log line by line until end of file or until
/// `live` is cleared. Each line is stamped when read. A line over [`RELAY_LINE_MAX`]
/// keeps its head, marked truncated. `live` is checked before each line is written; a
/// line already being written when it is cleared still completes, so clearing it bounds
/// what the relay starts, not a write in progress.
pub fn relay(input: impl io::Read, live: &AtomicBool) {
    relay_into(input, live, |line| LOGGER.emit(line));
}

fn relay_into(input: impl io::Read, live: &AtomicBool, mut emit: impl FnMut(&str)) {
    let mut r = io::BufReader::new(input);
    let mut line = Vec::new();
    loop {
        line.clear();
        let mut truncated = false;
        let mut eof = false;
        loop {
            let avail = match r.fill_buf() {
                Ok(avail) => avail,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => {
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
        if eof || !live.load(Ordering::Acquire) {
            return;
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
        assert_eq!(floor("reqwest::connect", 2), LevelFilter::Warn);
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

    fn relayed(input: &[u8]) -> Vec<String> {
        let live = AtomicBool::new(true);
        let mut out = Vec::new();
        relay_into(input, &live, |l| out.push(l.to_owned()));
        out
    }

    #[test]
    fn relay_splits_lines_and_keeps_a_last_fragment() {
        assert_eq!(
            relayed(b"hodd[1] warn: a\r\nthread panicked\n\ntail"),
            ["hodd[1] warn: a", "thread panicked", "", "tail"]
        );
        assert!(relayed(b"").is_empty());
    }

    #[test]
    fn relay_truncates_a_long_line_and_reads_the_next() {
        let mut input = vec![b'x'; RELAY_LINE_MAX + 10];
        input.extend_from_slice(b"\nnext\n");
        let out = relayed(&input);
        assert_eq!(out.len(), 2);
        assert!(out[0].ends_with(" [line truncated]"));
        assert_eq!(out[0].len(), RELAY_LINE_MAX + " [line truncated]".len());
        assert_eq!(out[1], "next");
    }

    #[test]
    fn relay_stops_when_switched_off() {
        let live = AtomicBool::new(false);
        let mut out = Vec::new();
        relay_into(&b"a\nb\n"[..], &live, |l| out.push(l.to_owned()));
        assert!(out.is_empty());
    }
}
