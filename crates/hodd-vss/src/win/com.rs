//! COM apartment guard, process-wide security, and waiting on `IVssAsync`.

use std::io;
use std::marker::PhantomData;
use std::sync::OnceLock;
use std::time::{Duration, Instant};

use windows_core::HRESULT;

use super::sys::*;
use super::volume::win32_error;
use crate::error::{COM_SECURITY_FIXED, Error, ErrorKind, HResult};
use crate::types::CancelResult;

pub(crate) fn hres(hr: HRESULT) -> HResult {
    HResult(hr.0)
}

pub(crate) fn com_err(op: &'static str, hr: HRESULT) -> Error {
    Error::new(ErrorKind::Com { op, hr: hres(hr) })
}

/// Preserves the operation name when classifying a failed HRESULT.
pub(crate) fn check(op: &'static str, hr: HRESULT) -> Result<(), Error> {
    if hr == E_ACCESSDENIED {
        Err(ErrorKind::AccessDenied { op }.into())
    } else if hr.is_err() {
        Err(com_err(op, hr))
    } else {
        Ok(())
    }
}

/// COM initialized on this thread, with the process security set. Balances a successful
/// `CoInitializeEx` (`S_OK` or `S_FALSE`), so it must stay on its thread, and every interface
/// must be released before it drops: whatever owns an interface borrows the guard.
pub(crate) struct ComGuard {
    /// The process had already fixed a security policy.
    pub security_fixed: bool,
    _thread: PhantomData<*const ()>,
}

impl ComGuard {
    pub fn init() -> Result<Self, Error> {
        // SAFETY: plain FFI call on this thread; reserved pointer must be null.
        let hr =
            unsafe { CoInitializeEx(std::ptr::null_mut(), COINIT_MULTITHREADED.cast_unsigned()) };
        if hr == S_OK || hr == S_FALSE {
            let mut guard = ComGuard {
                security_fixed: false,
                _thread: PhantomData,
            };
            guard.security_fixed = security()?;
            Ok(guard)
        } else {
            // RPC_E_CHANGED_MODE cannot happen on our fresh thread; any failure is an error.
            Err(com_err("CoInitializeEx", hr))
        }
    }
}

impl Drop for ComGuard {
    fn drop(&mut self) {
        // SAFETY: balances the successful CoInitializeEx on this same thread.
        unsafe { CoUninitialize() };
    }
}

// COM accepts one security policy per process, and a call after a successful one returns
// RPC_E_TOO_LATE, so the first result has to be kept. That covers a failure too, which is then
// final for every later worker: hodd starts one VSS worker per process, whose create attempts
// share this result, and what COM answers after a failed first call has not been checked on
// Windows. The call is made here and not at process start because it needs an initialized
// apartment, which commands without VSS have no use for.
static SECURITY: OnceLock<i32> = OnceLock::new();

/// Initializes process-wide COM security for the local requester once. True if the process
/// had fixed it already. That is logged here as well as returned: a later call can hang until
/// the process exits, and then nothing is returned.
fn security() -> Result<bool, Error> {
    let hr = HRESULT(*SECURITY.get_or_init(|| {
        // SAFETY: all pointer arguments are null/None as documented; -1 lets COM
        // choose authentication services.
        unsafe {
            CoInitializeSecurity(
                std::ptr::null_mut(),
                -1,
                std::ptr::null(),
                std::ptr::null(),
                RPC_C_AUTHN_LEVEL_PKT_PRIVACY.cast_unsigned(),
                RPC_C_IMP_LEVEL_IDENTIFY.cast_unsigned(),
                std::ptr::null(),
                EOAC_NONE.cast_unsigned(),
                std::ptr::null(),
            )
        }
        .0
    }));
    if hr == S_OK {
        Ok(false)
    } else if hr == RPC_E_TOO_LATE {
        log::warn!("{COM_SECURITY_FIXED}");
        Ok(true)
    } else {
        Err(com_err("CoInitializeSecurity", hr))
    }
}

/// A shared soft time budget with a per-operation limit. It gates entry into synchronous
/// calls and sizes async waits. The checkpoint is private, so a call outside this module takes
/// it through [`call`](Self::call) or [`win32`](Self::win32), under the name its error
/// carries. Synchronous COM calls, cancellation and teardown can overrun the budget. A hard
/// cutoff requires a process boundary.
#[derive(Debug, Clone, Copy)]
pub(crate) struct Budget {
    started: Instant,
    total: Duration,
    phase: Duration,
}

const MAX_WAIT_MS: u32 = u32::MAX - 1;

impl Budget {
    /// A budget ending at `deadline`, each operation limited to `phase`.
    pub fn by(deadline: Instant, phase: Duration) -> Self {
        let started = Instant::now();
        Self {
            started,
            total: deadline.saturating_duration_since(started),
            phase,
        }
    }

    /// A budget owned by the caller's deadline alone: each wait may use all that is left.
    pub fn until(deadline: Instant) -> Self {
        Self::by(deadline, Duration::MAX)
    }

    pub fn remaining(&self) -> Duration {
        self.total.saturating_sub(self.started.elapsed())
    }

    /// Fix the deadline before issuing the initiating call.
    fn phase_deadline(&self, op: &'static str) -> Result<Instant, Error> {
        let now = Instant::now();
        let remaining = self.total.saturating_sub(now.duration_since(self.started));
        let limit = remaining.min(self.phase);
        if limit.is_zero() {
            return Err(Error::new(ErrorKind::Timeout { op, cancel: None }));
        }
        Ok(now + limit.min(Duration::from_millis(u64::from(MAX_WAIT_MS))))
    }

    pub fn call(&self, op: &'static str, invoke: impl FnOnce() -> HRESULT) -> Result<(), Error> {
        self.check(op)?;
        check(op, invoke())
    }

    /// The same for calls that report through the thread's last error. `invoke` reads it.
    pub fn win32<T>(
        &self,
        op: &'static str,
        path: &[u16],
        invoke: impl FnOnce() -> io::Result<T>,
    ) -> Result<T, Error> {
        self.check(op)?;
        invoke().map_err(|source| win32_error(op, path, source))
    }

    /// The last budgeted checkpoint of a create. It guards no call.
    pub fn finish_create(&self) -> Result<(), Error> {
        self.check("FinishCreate")
    }

    fn check(&self, op: &'static str) -> Result<(), Error> {
        if self.remaining().is_zero() {
            return Err(Error::new(ErrorKind::Timeout { op, cancel: None }));
        }
        Ok(())
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WaitOutcome {
    Finished,
    /// Definite operation failure.
    Failed(HResult),
    Cancelled,
    TimedOut {
        cancel: CancelResult,
    },
    Ambiguous {
        call: &'static str,
        hr: HResult,
    },
}

impl WaitOutcome {
    pub fn into_result(self, op: &'static str) -> Result<(), Error> {
        let kind = match self {
            WaitOutcome::Finished => return Ok(()),
            WaitOutcome::Failed(hr) if hr == hres(E_ACCESSDENIED) => ErrorKind::AccessDenied { op },
            WaitOutcome::Failed(hr) => ErrorKind::Async {
                op,
                call: "operation",
                hr,
            },
            WaitOutcome::Cancelled => ErrorKind::Cancelled { op },
            WaitOutcome::TimedOut { cancel } => ErrorKind::Timeout {
                op,
                cancel: Some(cancel),
            },
            WaitOutcome::Ambiguous { call, hr } => ErrorKind::Async { op, call, hr },
        };
        Err(Error::new(kind))
    }
}

fn millis_until(deadline: Instant) -> u32 {
    let ms = deadline
        .saturating_duration_since(Instant::now())
        .as_millis();
    // INFINITE is u32::MAX: stay strictly below it.
    u32::try_from(ms).unwrap_or(MAX_WAIT_MS).min(MAX_WAIT_MS)
}

/// Starts an async operation with `start` and waits for it within `budget`.
/// The outer error covers an expired budget or a failed initiating HRESULT.
/// A successful HRESULT without the required interface leaves the operation unresolved.
pub(crate) fn run_async(
    budget: &Budget,
    op: &'static str,
    start: impl FnOnce(*mut Option<IVssAsync>) -> HRESULT,
) -> Result<WaitOutcome, Error> {
    let phase_deadline = budget.phase_deadline(op)?;
    let mut async_op: Option<IVssAsync> = None;
    let hr = start(&mut async_op);
    log::debug!("{op}: initiating call returned {}", hres(hr));
    check(op, hr)?;
    let Some(async_op) = async_op else {
        return Ok(WaitOutcome::Ambiguous {
            call: "initiating call (missing IVssAsync)",
            hr: hres(E_POINTER),
        });
    };
    Ok(wait(&async_op, op, phase_deadline))
    // `async_op` is released here, on every path.
}

/// Distinguishes the operation status from failures of the methods that report it.
/// A pending operation gets one cancellation attempt. If Cancel reports FINISHED, the
/// operation completed before cancellation. Otherwise the follow-up status is diagnostic:
/// even FINISHED after S_OK would contradict the reported cancellation. The caller releases
/// the async interface without a second wait.
fn wait(a: &IVssAsync, op: &'static str, phase_deadline: Instant) -> WaitOutcome {
    // SAFETY: `a` is a live IVssAsync on this thread.
    let hr = unsafe { a.Wait(millis_until(phase_deadline)) };
    log::debug!("{op}: Wait returned {}", hres(hr));
    if hr.is_err() {
        return WaitOutcome::Ambiguous {
            call: "Wait",
            hr: hres(hr),
        };
    }
    let mut status = HRESULT(0);
    // SAFETY: valid out pointer; reserved argument may be null.
    let hr = unsafe { a.QueryStatus(&mut status, None) };
    log::debug!(
        "{op}: QueryStatus returned {}, status {}",
        hres(hr),
        hres(status)
    );
    if hr.is_err() {
        return WaitOutcome::Ambiguous {
            call: "QueryStatus",
            hr: hres(hr),
        };
    }
    if status == VSS_S_ASYNC_FINISHED {
        WaitOutcome::Finished
    } else if status == VSS_S_ASYNC_CANCELLED {
        WaitOutcome::Cancelled
    } else if status.is_err() {
        WaitOutcome::Failed(hres(status))
    } else if status == VSS_S_ASYNC_PENDING {
        // SAFETY: live interface.
        let c = unsafe { a.Cancel() };
        // Debug only: the timeout and the Cancel result are returned and reported by
        // the caller.
        log::debug!("{op}: timed out; Cancel returned {}", hres(c));
        if c == VSS_S_ASYNC_FINISHED {
            return WaitOutcome::Finished;
        }
        let cancel = if c == S_OK {
            CancelResult::Cancelled
        } else if c == VSS_S_ASYNC_CANCELLED {
            CancelResult::AlreadyCancelled
        } else if c.is_err() && hres(c).is_vss_error() {
            CancelResult::OperationFailed(hres(c))
        } else {
            CancelResult::Unknown(hres(c))
        };
        let mut after = HRESULT(0);
        // SAFETY: as above. Logged only; never changes the outcome.
        let q = unsafe { a.QueryStatus(&mut after, None) };
        log::debug!(
            "{op}: after Cancel, QueryStatus returned {}, status {}",
            hres(q),
            hres(after)
        );
        WaitOutcome::TimedOut { cancel }
    } else {
        // An unexpected success code: not a definite result.
        WaitOutcome::Ambiguous {
            call: "QueryStatus",
            hr: hres(status),
        }
    }
}
