//! Minimal stderr logger. Worker stderr is inherited by the supervisor, so both end up in
//! the same place (the task's output, or the console for manual runs).

use log::{Level, LevelFilter, Log, Metadata, Record};

struct Stderr {
    level: LevelFilter,
}

impl Log for Stderr {
    fn enabled(&self, m: &Metadata<'_>) -> bool {
        // hodd-repo is chatty at info; keep it at warn unless asked for debug.
        let floor = if m.target().starts_with("hodd_repo") && self.level < LevelFilter::Debug {
            LevelFilter::Warn
        } else {
            self.level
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
            eprintln!("hodd[{}] {tag}: {}", std::process::id(), r.args());
        }
    }

    fn flush(&self) {}
}

pub fn init(verbose: u8) {
    let level = match verbose {
        0 => LevelFilter::Info,
        1 => LevelFilter::Debug,
        _ => LevelFilter::Trace,
    };
    if log::set_boxed_logger(Box::new(Stderr { level })).is_ok() {
        log::set_max_level(level);
    }
}
