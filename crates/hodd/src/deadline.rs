//! One currency for every wait: an absolute instant and the bound it stands for.
//!
//! Every supervisor wait (process reap, hook and worker supervision, the reader join, the
//! repository steps before the worker, the VSS create and release waits, the status lock)
//! is given a [`Deadline`] and re-derives nothing: it combines the bounds it is subject to
//! with [`Deadline::min`], folds the console close in with [`Deadline::live`] on every
//! iteration (a close can arrive mid-wait), and on expiry reports which bound ([`Cutoff`]) ended it. Converting to a
//! `Duration` happens only at the wait primitive, through [`Deadline::remaining`].

use std::fmt;
use std::time::{Duration, Instant};

/// Which bound ended a wait.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Cutoff {
    /// The wait's own fixed bound: a reap bound, `vss-cleanup-timeout`, a hook's
    /// `timeout`, the status lock wait.
    Own,
    /// The run's soft deadline: `max-runtime` less `cleanup-budget`.
    Soft,
    /// The run's `max-runtime`.
    Run,
    /// The console-close deadline.
    Close,
}

impl fmt::Display for Cutoff {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self {
            Self::Own => "its own limit",
            Self::Soft => "the run's soft deadline",
            Self::Run => "the run's max-runtime",
            Self::Close => "the console close grace",
        })
    }
}

/// When a wait must end, and why. `None` is a wait with no bound of its own (it can still
/// be cut by a close), stated as such rather than as a far-away sentinel instant.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Deadline {
    at: Option<Instant>,
    cutoff: Cutoff,
}

impl Deadline {
    /// No bound.
    pub const fn never() -> Self {
        Self {
            at: None,
            cutoff: Cutoff::Own,
        }
    }

    pub const fn at(at: Instant, cutoff: Cutoff) -> Self {
        Self {
            at: Some(at),
            cutoff,
        }
    }

    /// `bound` from `now`, as the wait's own limit. A bound past what an `Instant` can
    /// hold is no bound.
    pub fn after(now: Instant, bound: Duration) -> Self {
        Self {
            at: now.checked_add(bound),
            cutoff: Cutoff::Own,
        }
    }

    pub fn instant(self) -> Option<Instant> {
        self.at
    }

    /// The earlier of the two. A tie keeps `self`, so the receiver's reason names a wait
    /// that two bounds end at once: callers put the configured bound first.
    #[must_use]
    pub fn min(self, other: Self) -> Self {
        match (self.at, other.at) {
            (_, None) => self,
            (None, Some(_)) => other,
            (Some(a), Some(b)) => {
                if b < a {
                    other
                } else {
                    self
                }
            }
        }
    }

    /// This deadline cut by a console close at `close`, if one is recorded. A close tying
    /// another bound does not relabel it.
    #[must_use]
    pub fn with_close(self, close: Option<Instant>) -> Self {
        close.map_or(self, |c| self.min(Self::at(c, Cutoff::Close)))
    }

    /// [`with_close`](Self::with_close) with the process's close deadline as of now.
    #[must_use]
    pub fn live(self) -> Self {
        self.with_close(crate::interrupt::close_deadline())
    }

    /// Time left at `now`, or the bound that ended the wait (expired at equality). An
    /// unbounded deadline has `Duration::MAX` left, for the wait primitive to clamp.
    pub fn remaining(self, now: Instant) -> Result<Duration, Cutoff> {
        match self.at {
            None => Ok(Duration::MAX),
            Some(at) if at <= now => Err(self.cutoff),
            Some(at) => Ok(at - now),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn earlier_bound_wins_and_a_tie_keeps_the_receiver() {
        let now = Instant::now();
        let s = Duration::from_secs(1);
        let own = Deadline::after(now, s);
        let run = Deadline::at(now + s, Cutoff::Run);
        assert_eq!(own.min(run), own, "a tie keeps the configured bound");
        assert_eq!(run.min(own), run);
        let soon = Deadline::at(now + s / 2, Cutoff::Soft);
        assert_eq!(own.min(soon), soon);
        assert_eq!(Deadline::never().min(run), run);
        assert_eq!(run.min(Deadline::never()), run);
    }

    #[test]
    fn expiry_at_equality_names_the_bound() {
        let now = Instant::now();
        let run = Deadline::at(now, Cutoff::Run);
        assert_eq!(run.remaining(now), Err(Cutoff::Run));
        assert_eq!(
            run.remaining(now - Duration::from_secs(1)),
            Ok(Duration::from_secs(1))
        );
        assert_eq!(Deadline::never().remaining(now), Ok(Duration::MAX));
    }

    #[test]
    fn a_close_cuts_only_an_earlier_wait() {
        let now = Instant::now();
        let own = Deadline::after(now, Duration::from_secs(10));
        let close = now + Duration::from_secs(3);
        let cut = own.with_close(Some(close));
        assert_eq!(cut.remaining(close), Err(Cutoff::Close));
        assert_eq!(own.with_close(None), own);
        // A close tying the configured bound does not relabel it.
        let tie = own.with_close(own.instant());
        assert_eq!(tie, own);
        assert_eq!(
            Deadline::never().with_close(Some(close)).remaining(close),
            Err(Cutoff::Close)
        );
    }

    #[test]
    fn an_unrepresentable_bound_is_no_bound() {
        assert_eq!(
            Deadline::after(Instant::now(), Duration::MAX).instant(),
            None
        );
    }
}
