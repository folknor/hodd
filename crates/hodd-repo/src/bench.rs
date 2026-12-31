//! Opt-in measurements at the backup pipeline boundaries: a synthetic workload driven
//! through the production archiver, observed per archive (see `crate::observe`).

mod edges;
mod pipeline;

pub use pipeline::{MAX_CYCLES, Scenario, run_pipeline};
