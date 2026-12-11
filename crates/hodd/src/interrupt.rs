//! Ctrl-C / console close / SIGINT / SIGTERM for the supervisor (docs/design.md §6.3, exit
//! 130). The handler only sets a flag; the supervisor polls it where it already waits (hooks,
//! the worker) and between steps, stops the worker like on the deadline, releases VSS,
//! writes status and exits 130.
//!
//! Windows: `SetConsoleCtrlHandler`. For close/logoff/shutdown events Windows ends the
//! process when the handler returns (or after a few seconds), so the handler waits a bounded
//! time for the supervisor to report completion. Task Scheduler's "End" and the task's
//! `ExecutionTimeLimit` terminate the process without any notification: that is a hard kill
//! (journal entry left `started`, reconciled by the next run; the job object takes the
//! worker; process exit releases the VSS set).
//!
//! The worker installs nothing: it dies with the default handling and the supervisor treats
//! that like any other worker loss.

pub use crate::platform::{
    install_interrupt as install, interrupt_done as done, interrupt_requested as requested,
};
