#![deny(clippy::wildcard_enum_match_arm)]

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
    /// Interrupted (Ctrl-C, console close, SIGINT/SIGTERM).
    Interrupted,
}

#[derive(Clone, Copy)]
pub enum Outcome {
    Complete,
    Partial,
    Failed,
    Timeout,
}

impl Outcome {
    pub fn hook_result(self) -> &'static str {
        match self {
            Self::Complete => "ok",
            Self::Partial => "partial",
            Self::Failed => "failed",
            Self::Timeout => "timeout",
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
            Self::Interrupted => (130, Outcome::Failed),
        }
    }

    pub fn code(self) -> u8 {
        self.classification().0
    }

    pub fn outcome(self) -> Outcome {
        self.classification().1
    }
}

#[cfg(test)]
mod tests {
    use super::Exit;
    use anyhow::Context as _;

    #[test]
    fn design_exit_codes_match() -> anyhow::Result<()> {
        let design = include_str!("../../../docs/design.md");
        let (_, section) = design
            .split_once("### 6.3 Exit codes")
            .context("missing 6.3 heading")?;
        let (section, _) = section
            .split_once("### 6.4")
            .context("missing 6.4 heading")?;
        let documented: Vec<_> = section
            .lines()
            .filter_map(|line| line.strip_prefix("| ")?.split_once(" |"))
            .filter_map(|(cell, _)| cell.parse::<u8>().ok())
            .collect();
        assert_eq!(
            documented,
            [
                Exit::Ok,
                Exit::Fatal,
                Exit::Partial,
                Exit::RepoMissing,
                Exit::Locked,
                Exit::WrongPassword,
                Exit::Timeout,
                Exit::HookAbort,
                Exit::VssFailed,
                Exit::Interrupted,
            ]
            .map(Exit::code)
        );
        Ok(())
    }
}
