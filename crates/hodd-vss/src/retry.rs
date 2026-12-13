//! The create retry loop, portable so its decisions are tested on Linux. The Windows
//! requester supplies the attempt (which tears its requester down before failing), the
//! shared budget's remaining time, the jitter source and the real sleep.

use std::time::Duration;

use crate::error::Error;

/// The shortest backoff between attempts.
const BACKOFF_MIN: Duration = Duration::from_secs(5);
/// The jitter spread above [`BACKOFF_MIN`], inclusive: backoffs run from [`BACKOFF_MIN`] to
/// [`BACKOFF_MIN`] plus this many milliseconds.
const BACKOFF_SPREAD_MS: u64 = 10_000;

/// A backoff from [`BACKOFF_MIN`] up to [`BACKOFF_SPREAD_MS`] above it, chosen by `random`.
pub(crate) fn jittered_backoff(random: u64) -> Duration {
    BACKOFF_MIN + Duration::from_millis(random % (BACKOFF_SPREAD_MS + 1))
}

/// A successful attempt with the retry history before it.
#[derive(Debug)]
pub(crate) struct Retried<T> {
    pub value: T,
    /// Attempts made, this one included.
    pub attempts: u32,
    /// The failures of the earlier attempts, oldest first. Keep the full errors:
    /// callers use their Display output to report teardown issues after success.
    pub prior: Vec<Error>,
}

/// Runs `attempt` until it succeeds, fails with a non-retryable error, has used its
/// `retries`, or the budget cannot hold the next backoff.
///
/// `attempts` counts calls of `attempt`, at most `retries + 1`. A retry is skipped, and
/// the error marked `retry_skipped_for_budget`, when the backoff is not shorter than the
/// time `remaining` reports, or when the budget is gone after the backoff (the sleep
/// overran it): the last real failure is then returned rather than a timeout from an
/// attempt that could not start. `sleep` waits out the backoff after the failure it is
/// handed.
pub(crate) fn run<T>(
    retries: u32,
    mut remaining: impl FnMut() -> Duration,
    mut backoff: impl FnMut() -> Duration,
    mut sleep: impl FnMut(&Error, Duration),
    mut attempt: impl FnMut() -> Result<T, Error>,
) -> Result<Retried<T>, Error> {
    let mut prior = Vec::new();
    let mut attempts = 0u32;
    loop {
        attempts += 1;
        match attempt() {
            Ok(value) => {
                return Ok(Retried {
                    value,
                    attempts,
                    prior,
                });
            }
            Err(mut e) => {
                if e.kind.is_retryable() && attempts <= retries {
                    let wait = backoff();
                    if wait < remaining() {
                        sleep(&e, wait);
                        if !remaining().is_zero() {
                            prior.push(e);
                            continue;
                        }
                    }
                    e.retry_skipped_for_budget = true;
                }
                e.attempts = attempts;
                e.prior_failures = prior;
                return Err(e);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use super::*;
    use crate::error::{CleanupIssue, ErrorKind, HResult};
    use crate::hresult_names::VSS_E_SNAPSHOT_SET_IN_PROGRESS;

    fn retryable() -> Error {
        Error::new(ErrorKind::Com {
            op: "StartSnapshotSet",
            hr: HResult(VSS_E_SNAPSHOT_SET_IN_PROGRESS),
        })
    }

    fn fatal() -> Error {
        Error::new(ErrorKind::NoRoots)
    }

    /// Runs the loop over scripted attempt results with a fake clock: `budget` is the
    /// time left at the start, each sleep consumes its backoff plus `overrun`.
    fn script(
        retries: u32,
        budget: Duration,
        overrun: Duration,
        results: Vec<Result<u8, Error>>,
    ) -> (Result<Retried<u8>, Error>, Vec<Duration>) {
        let left = Cell::new(budget);
        let mut slept = Vec::new();
        let mut results = results.into_iter();
        let out = run(
            retries,
            || left.get(),
            || Duration::from_secs(5),
            |_, d| {
                slept.push(d);
                left.set(left.get().saturating_sub(d + overrun));
            },
            || results.next().expect("no more scripted attempts"),
        );
        (out, slept)
    }

    #[test]
    fn backoff_stays_in_its_range() {
        assert_eq!(jittered_backoff(0), Duration::from_secs(5));
        assert_eq!(jittered_backoff(10_000), Duration::from_secs(15));
        assert_eq!(jittered_backoff(10_001), Duration::from_secs(5));
        assert!(jittered_backoff(u64::MAX) <= Duration::from_secs(15));
    }

    #[test]
    fn first_success_makes_one_attempt() {
        let (out, slept) = script(3, Duration::from_mins(1), Duration::ZERO, vec![Ok(7)]);
        let r = out.expect("the first attempt succeeds");
        assert_eq!((r.value, r.attempts, r.prior.len()), (7, 1, 0));
        assert!(slept.is_empty());
    }

    #[test]
    fn success_after_retries_keeps_the_earlier_failures() {
        let mut first = retryable();
        let cleanup = CleanupIssue {
            op: "DeleteSnapshots",
            hr: HResult(0x8000_4005_u32.cast_signed()),
            detail: Some("deleted 1; first undeleted unknown".into()),
        };
        first.cleanup.push(cleanup.clone());
        let (out, slept) = script(
            3,
            Duration::from_mins(1),
            Duration::ZERO,
            vec![Err(first), Err(retryable()), Ok(1)],
        );
        let r = out.expect("the third attempt succeeds");
        assert_eq!((r.attempts, r.prior.len()), (3, 2));
        assert_eq!(slept.len(), 2);
        assert_eq!(r.prior[0].cleanup, vec![cleanup]);
        assert!(r.prior[0].to_string().contains(
            "cleanup: DeleteSnapshots failed: E_FAIL (0x80004005) (deleted 1; first undeleted unknown)"
        ));
    }

    #[test]
    fn a_non_retryable_failure_ends_at_once() {
        let (out, slept) = script(
            3,
            Duration::from_mins(1),
            Duration::ZERO,
            vec![Err(fatal())],
        );
        let e = out.expect_err("a non-retryable failure is final");
        assert_eq!(e.attempts, 1);
        assert!(!e.retry_skipped_for_budget);
        assert!(slept.is_empty());
    }

    #[test]
    fn a_terminal_failure_after_a_retry_stays_out_of_the_prior_list() {
        let (out, _) = script(
            3,
            Duration::from_mins(1),
            Duration::ZERO,
            vec![Err(retryable()), Err(fatal())],
        );
        let e = out.expect_err("the terminal failure is returned");
        assert!(matches!(e.kind, ErrorKind::NoRoots));
        assert_eq!(e.attempts, 2);
        assert_eq!(e.prior_failures.len(), 1);
        assert!(e.prior_failures[0].kind.is_retryable());
    }

    #[test]
    fn retries_are_bounded() {
        let (out, slept) = script(
            2,
            Duration::from_mins(1),
            Duration::ZERO,
            vec![Err(retryable()), Err(retryable()), Err(retryable())],
        );
        let e = out.expect_err("the retries run out");
        assert_eq!((e.attempts, e.prior_failures.len()), (3, 2));
        assert!(!e.retry_skipped_for_budget);
        assert_eq!(slept.len(), 2);
        let (out, _) = script(
            0,
            Duration::from_mins(1),
            Duration::ZERO,
            vec![Err(retryable())],
        );
        assert_eq!(out.expect_err("no retries allowed").attempts, 1);
    }

    #[test]
    fn a_backoff_the_budget_cannot_hold_is_skipped() {
        // Equal is not shorter: the retry is skipped.
        let (out, slept) = script(
            3,
            Duration::from_secs(5),
            Duration::ZERO,
            vec![Err(retryable())],
        );
        let e = out.expect_err("the retry is skipped");
        assert!(e.retry_skipped_for_budget);
        assert_eq!(e.attempts, 1);
        assert!(slept.is_empty());
    }

    #[test]
    fn a_sleep_that_overruns_the_budget_returns_the_last_failure() {
        let (out, slept) = script(
            3,
            Duration::from_secs(6),
            Duration::from_secs(2),
            vec![Err(retryable())],
        );
        let e = out.expect_err("the last failure is returned");
        assert!(e.kind.is_retryable());
        assert!(e.retry_skipped_for_budget);
        assert_eq!((e.attempts, e.prior_failures.len()), (1, 0));
        assert_eq!(slept.len(), 1);
    }
}
