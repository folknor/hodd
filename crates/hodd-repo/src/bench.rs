//! Opt-in measurements at the backup pipeline boundaries.

mod edges;
mod pipeline;

pub use pipeline::run_pipeline;

use std::sync::{
    OnceLock,
    atomic::{AtomicU64, Ordering::Relaxed},
};

pub(crate) use edges::{Stage, Work, cancel_observed, cancel_recorded, joined, track};

#[derive(Default)]
struct SourceCounters {
    file_opens: AtomicU64,
    chunks: AtomicU64,
    chunk_bytes: AtomicU64,
}

static SOURCE: OnceLock<SourceCounters> = OnceLock::new();

/// Enable source counters for this single-run process.
pub fn count_source_work() {
    _ = SOURCE.set(SourceCounters::default());
}

pub(crate) fn file_opened() {
    if let Some(source) = SOURCE.get() {
        _ = source.file_opens.fetch_add(1, Relaxed);
    }
}

pub(crate) fn chunk_read(bytes: u64) {
    if let Some(source) = SOURCE.get() {
        _ = source.chunks.fetch_add(1, Relaxed);
        _ = source.chunk_bytes.fetch_add(bytes, Relaxed);
    }
}

/// Return the measured source work so far.
#[must_use]
pub fn source_work() -> serde_json::Value {
    SOURCE.get().map_or(serde_json::Value::Null, |source| {
        serde_json::json!({
            "file_opens": source.file_opens.load(Relaxed),
            "chunks": source.chunks.load(Relaxed),
            "chunk_bytes": source.chunk_bytes.load(Relaxed),
        })
    })
}
