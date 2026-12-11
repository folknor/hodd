//! Exit codes (docs/design.md §6.3), restic-compatible where restic defines one.

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    /// Snapshot committed, complete.
    Ok,
    /// Fatal; `commit` = `not` or `unknown`.
    Fatal,
    /// Committed but partial.
    Partial,
    /// Repository does not exist (definitive 404 / missing `config`).
    RepoMissing,
    /// hodd's local run lock is held.
    Locked,
    /// No key matches the password.
    WrongPassword,
    /// Deadline hit.
    Timeout,
    /// A hook with `on-failure = "abort"` failed.
    HookAbort,
    /// `vss = "required"` and the snapshot set failed.
    VssFailed,
    /// Interrupted (Ctrl-C / task stopped). Not produced in M1.
    #[allow(dead_code)]
    Interrupted,
}

impl Exit {
    pub fn code(self) -> u8 {
        match self {
            Self::Ok => 0,
            Self::Fatal => 1,
            Self::Partial => 3,
            Self::RepoMissing => 10,
            Self::Locked => 11,
            Self::WrongPassword => 12,
            Self::Timeout => 20,
            Self::HookAbort => 21,
            Self::VssFailed => 22,
            Self::Interrupted => 130,
        }
    }
}
