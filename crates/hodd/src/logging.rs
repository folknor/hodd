//! Minimal stderr logger. Worker stderr is inherited by the supervisor, so both end up in
//! the same place (the task's output, or the console for manual runs).

use std::io::{self, Write};

use log::{Level, LevelFilter, Log, Metadata, Record};

struct Stderr;

impl Log for Stderr {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        // hodd-repo is chatty at info; keep it at warn unless asked for debug.
        let level = log::max_level();
        let floor = if m.target().starts_with("hodd_repo") && level < LevelFilter::Debug {
            LevelFilter::Warn
        } else {
            level
        };
        m.level() <= floor
    }

    fn log(&self, r: &Record<'_>) {
        if self.enabled(r.metadata()) {
            let tag = match r.level() {
                Level::Error => "error",
                Level::Warn => "warn",
                Level::Info => "info",
                Level::Debug => "debug",
                Level::Trace => "trace",
            };
            // A broken diagnostic stream must not interrupt backup or cleanup.
            _ = writeln!(
                io::stderr().lock(),
                "hodd[{}] {tag}: {}",
                std::process::id(),
                r.args()
            );
        }
    }

    fn flush(&self) {}
}

pub fn init(verbose: u8) {
    if log::set_logger(&Stderr).is_ok() {
        set_verbosity(verbose);
    }
}

pub fn set_verbosity(verbose: u8) {
    let level = match verbose {
        0 => LevelFilter::Info,
        1 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    };
    log::set_max_level(level);
}

pub fn verbosity() -> u8 {
    match log::max_level() {
        LevelFilter::Trace => 2,
        LevelFilter::Debug => 1,
        _ => 0,
    }
}
