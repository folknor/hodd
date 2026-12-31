#![deny(clippy::wildcard_enum_match_arm)]

//! The process exit codes: one table, declared once in [`exits!`], from which the enum,
//! [`Exit::ALL`], each code and each machine name come. Codes follow restic where restic
//! defines one (0, 1, 3, 10, 11, 12, 130); restic's 11 is a repository lock, hodd's is its
//! local run lock, and 24 is the repository's. Clap exits with code 2 for invalid command-line arguments before
//! dispatch reaches this enum.
//!
//! The README's exit-code table is the operator contract and a test holds its code and
//! name columns to this table. `check-config --json` exports the names and codes as
//! `exit_codes`, so scripts assert by name instead of restating numbers.

macro_rules! exits {
    ($($(#[doc = $doc:literal])* $variant:ident = $code:literal, $name:literal, $outcome:ident;)+) => {
        #[derive(Debug, Clone, Copy, PartialEq, Eq)]
        pub enum Exit {
            $($(#[doc = $doc])* $variant,)+
        }

        impl Exit {
            /// Every exit, in table order.
            pub const ALL: &[Exit] = &[$(Self::$variant,)+];

            /// The process exit code. `const` so the hard stop on a second interrupt,
            /// which cannot return through `main`, uses the table's 130.
            pub const fn code(self) -> u8 {
                match self {
                    $(Self::$variant => $code,)+
                }
            }

            /// Stable machine name, as `check-config --json` and the README table spell it.
            pub const fn name(self) -> &'static str {
                match self {
                    $(Self::$variant => $name,)+
                }
            }

            /// The backup outcome this exit settles to (event id, `HODD_RESULT`). Exits
            /// that no backup reaching status publication can end with map to `Failed`.
            pub const fn outcome(self) -> Outcome {
                match self {
                    $(Self::$variant => Outcome::$outcome,)+
                }
            }
        }
    };
}

exits! {
    /// Complete backup, or a successful command or dry run. For `status --max-age`, the
    /// last complete backup is no older than the limit.
    Ok = 0, "ok", Complete;
    /// Fatal; `commit` = `not` or `unknown`. Also every command error, including a
    /// configuration that does not load and a status file that cannot be read.
    Fatal = 1, "fatal", Failed;
    /// Partial backup: source errors, unrepaired tree references, or failed artifact
    /// checks. Also used for a committed backup with no usable worker result and for a
    /// dry run with source errors or unrepaired trees.
    Partial = 3, "partial", Partial;
    /// The repository config is missing: the config HEAD ended in HTTP 404, or a local
    /// repository's listing holds no `config` file. Says nothing about other data there.
    RepoMissing = 10, "repository_missing", Failed;
    /// hodd's local run lock is held.
    Locked = 11, "locked", Failed;
    /// No key matches the password.
    WrongPassword = 12, "wrong_password", Failed;
    /// Deadline hit. Consult status for the commit outcome.
    Timeout = 20, "timeout", Timeout;
    /// A hook with `on-failure = "abort"` failed.
    HookAbort = 21, "hook_abort", Failed;
    /// Required snapshot set creation failed during backup or imaging.
    VssFailed = 22, "vss_failed", Failed;
    /// The run could reach `no-start-after` within its runtime allowance (`max-runtime`
    /// rounded up to minutes plus the task margin), or the system time zone needed to
    /// judge the window could not be determined. Checked after the run lock, so a held
    /// lock still exits 11; publishes no status, event or hook result.
    MaintenanceWindow = 23, "maintenance_window", Failed;
    /// Another process holds an exclusive lock in the repository, or left one behind.
    RepositoryLocked = 24, "repository_locked", Failed;
    /// `status --max-age`: the status file is readable but records no complete backup, or
    /// its last one is older than the limit.
    Stale = 30, "stale", Failed;
    /// Interrupted (Ctrl-C, console close, SIGINT/SIGTERM).
    Interrupted = 130, "interrupted", Interrupted;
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
    /// Every outcome, for the README's `HODD_RESULT` contract test.
    #[cfg(test)]
    const ALL: [Outcome; 5] = [
        Self::Complete,
        Self::Partial,
        Self::Failed,
        Self::Timeout,
        Self::Interrupted,
    ];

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

#[cfg(test)]
mod tests {
    use super::{Exit, Outcome};

    const README: &str = include_str!("../../../README.md");

    /// Rows of the README table whose header starts with `header`: each row's cells.
    fn table(header: &str) -> Vec<Vec<String>> {
        let mut lines = README.lines().skip_while(|l| !l.starts_with(header));
        assert!(
            lines.next().is_some(),
            "README has no table headed {header:?}"
        );
        lines
            .skip(1)
            .take_while(|l| l.starts_with('|'))
            .map(|l| {
                l.trim_matches('|')
                    .split('|')
                    .map(|c| c.trim().trim_matches('`').to_owned())
                    .collect()
            })
            .collect()
    }

    #[test]
    fn codes_and_names_are_unique() {
        for (i, a) in Exit::ALL.iter().enumerate() {
            for b in &Exit::ALL[i + 1..] {
                assert_ne!(a.code(), b.code(), "{a:?} and {b:?}");
                assert_ne!(a.name(), b.name(), "{a:?} and {b:?}");
            }
        }
    }

    #[test]
    fn readme_exit_table_matches() {
        let rows = table("| Code | Name |");
        let got: Vec<(String, String)> =
            rows.iter().map(|r| (r[0].clone(), r[1].clone())).collect();
        let want: Vec<(String, String)> = Exit::ALL
            .iter()
            .map(|e| (e.code().to_string(), e.name().to_owned()))
            .collect();
        assert_eq!(got, want);
    }

    #[test]
    fn readme_hook_result_table_matches() {
        let rows = table("| `HODD_RESULT` | Event |");
        let got: Vec<(String, String)> =
            rows.iter().map(|r| (r[0].clone(), r[1].clone())).collect();
        let want: Vec<(String, String)> = Outcome::ALL
            .iter()
            .map(|o| {
                let exit = Exit::ALL
                    .iter()
                    .find(|e| e.outcome().hook_result() == o.hook_result())
                    .expect("every outcome has an exit");
                (
                    o.hook_result().to_owned(),
                    crate::eventlog::event_for(*exit).0.to_string(),
                )
            })
            .collect();
        assert_eq!(got, want);
    }
}
