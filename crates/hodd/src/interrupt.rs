//! Ctrl-C / console close / SIGINT / SIGTERM for the supervisor. The handler sets a flag and wakes child supervision. The supervisor checks the flag
//! between other steps and during REST retries, stops the worker like on
//! the deadline, releases VSS and writes status. An interrupt that stops the backup
//! yields exit 130. During release or after hooks it preserves the recorded exit. It
//! starts no further before-snapshot or after-success hook and stops a running one;
//! `always-after` hooks still run, bounded by `max-runtime` and any console close
//! (`hooks::runs_on_interrupt`). A second request is a hard stop:
//! `_exit(130)` on Unix, the system's default Ctrl-C handling on Windows.
//!
//! Windows: `SetConsoleCtrlHandler`. For close/logoff/shutdown events Windows ends the
//! process when the handler returns (or after a few seconds), so the handler waits a bounded
//! time for the supervisor to report completion, and [`close_deadline`] tells cleanup waits
//! (worker reap, VSS release) when to give up so status still gets written. Task
//! Scheduler's "End" and the task's `ExecutionTimeLimit` terminate the process without any
//! notification: that is a hard kill (journal entry left `started`, reconciled by the next
//! run; the job object takes the worker; process exit releases the VSS set).
//!
//! The worker installs nothing: it dies with the default handling and the supervisor treats
//! that like any other worker loss.

pub use crate::platform::{
    install_interrupt as install, interrupt_close_deadline as close_deadline,
    interrupt_done as done, interrupt_requested as requested,
};
