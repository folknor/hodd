//! The local backend and its URL dispatch.
//!
//! Carried from `rustic_backend` 0.8.0 (`src/{choose,local,util}.rs`; copyright the
//! rustic-rs team, Apache-2.0 OR MIT). The
//! rclone, REST and `OpenDAL` backends and the `clap`/`merge` features were not carried; hodd
//! has its own REST backend.

pub mod choose;
/// Local backend.
pub mod local;
/// Utility functions for the backend.
pub mod util;

pub use self::{
    choose::{BackendOptions, SupportedBackend},
    local::LocalBackend,
};
