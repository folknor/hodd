//! Local backend carried from `rustic_backend` 0.8.0.

mod leftovers;
/// Local backend.
pub mod local;

pub use leftovers::{Leftover, Leftovers};
pub use local::LocalBackend;
