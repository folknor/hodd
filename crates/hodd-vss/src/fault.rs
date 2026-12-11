//! Fault-injection hooks for the Windows integration tests (`--features fault-injection`).
//! Not for production use.

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::Duration;

static FAIL_AFTER_PREPARE: AtomicBool = AtomicBool::new(false);
static HOLD_AFTER_START_MS: AtomicU64 = AtomicU64::new(0);

/// Makes the next create attempts fail right after `PrepareForBackup` succeeded.
pub fn set_fail_after_prepare(on: bool) {
    FAIL_AFTER_PREPARE.store(on, Ordering::SeqCst);
}

/// Holds every attempt between `StartSnapshotSet` and `DoSnapshotSet` for `d`.
pub fn set_hold_after_start(d: Duration) {
    HOLD_AFTER_START_MS.store(
        u64::try_from(d.as_millis()).unwrap_or(u64::MAX),
        Ordering::SeqCst,
    );
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn fail_after_prepare() -> bool {
    FAIL_AFTER_PREPARE.load(Ordering::SeqCst)
}

#[cfg_attr(not(windows), allow(dead_code))]
pub(crate) fn hold_after_start() -> Duration {
    Duration::from_millis(HOLD_AFTER_START_MS.load(Ordering::SeqCst))
}
