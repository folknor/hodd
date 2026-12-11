//! Fault-injection hooks for the Windows integration tests (`--features fault-injection`).
//! Not for production use.

use std::time::Duration;

/// Hooks scoped to one snapshot request, including its retries. Disabled by default.
#[derive(Debug, Clone, Default)]
pub struct FaultInjection {
    /// Fail immediately after `PrepareForBackup` succeeds.
    pub fail_after_prepare: bool,
    /// Hold the attempt after adding volumes to the set, before `PrepareForBackup`.
    pub hold_after_start: Duration,
}
