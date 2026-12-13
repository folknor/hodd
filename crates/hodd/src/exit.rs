#![deny(clippy::wildcard_enum_match_arm)]

//! Backup exit codes follow restic where applicable. Restic's code 11 refers to a
//! repository lock. Hodd uses it for its local run lock. Clap exits with code 2 for
//! invalid command-line arguments before dispatch reaches this enum.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// Complete backup, or a successful command or dry run.
    Ok,
    /// Fatal; `commit` = `not` or `unknown`.
    Fatal,
    /// Partial backup: source errors, unrepaired tree references, or failed artifact
    /// checks. Also used for a committed backup with no usable worker result and for a
    /// dry run with source errors or unrepaired trees.
    Partial,
    /// Repository does not exist (definitive 404 / missing `config`).
    RepoMissing,
    /// hodd's local run lock is held.
    Locked,
    /// No key matches the password.
    WrongPassword,
    /// Deadline hit. Consult status for the commit outcome.
    Timeout,
    /// A hook with `on-failure = "abort"` failed.
    HookAbort,
    /// `vss = "required"` and the snapshot set failed.
    VssFailed,
    /// Interrupted (Ctrl-C, console close, SIGINT/SIGTERM).
    Interrupted,
}

#[derive(Clone, Copy)]
pub enum Outcome {
    Complete,
    Partial,
    Failed,
    Timeout,
    /// Stopped by an interrupt: `always-after` hooks run on it and must tell it from a
    /// failure.
    Interrupted,
}

impl Outcome {
    /// `HODD_RESULT` for after hooks.
    pub fn hook_result(self) -> &'static str {
        match self {
            Self::Complete => "ok",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Timeout => "timeout",
            Self::Interrupted => "interrupted",
        }
    }
}

impl Exit {
    fn classification(self) -> (u8, Outcome) {
        match self {
            Self::Ok => (0, Outcome::Complete),
            Self::Fatal => (1, Outcome::Failed),
            Self::Partial => (3, Outcome::Partial),
            Self::RepoMissing => (10, Outcome::Failed),
            Self::Locked => (11, Outcome::Failed),
            Self::WrongPassword => (12, Outcome::Failed),
            Self::Timeout => (20, Outcome::Timeout),
            Self::HookAbort => (21, Outcome::Failed),
            Self::VssFailed => (22, Outcome::Failed),
            Self::Interrupted => (130, Outcome::Interrupted),
        }
    }

    pub fn code(self) -> u8 {
        self.classification().0
    }

    pub fn outcome(self) -> Outcome {
        self.classification().1
    }
}
