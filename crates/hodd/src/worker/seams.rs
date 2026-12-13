//! Test seams: the only reader of the `HODD_FAKE_*` and `HODD_BENCH_*` variables.
//!
//! They are honoured only by the `hodd-test` driver binary (built with the `test-seams`
//! feature from the same `main.rs`). The switch is the binary's name, not a `cfg`: Cargo
//! features are package-wide, so a feature would also reach `hodd` whenever a workspace
//! build enables it, and a `cfg` would make the shipped code path depend on features. In
//! `hodd`, [`DRIVER`] is false and every reader below returns "no seams" without looking
//! at the environment, so a stray variable on a production host does nothing.
//!
//! [`read`] parses every variable once, at process start, and the result is handed to
//! whatever needs it. Unset means off; an empty or unknown value is refused with an
//! error naming the variable, and the process exits 1 before its command runs.

use std::ffi::OsString;
use std::path::PathBuf;

/// Whether this binary is the `hodd-test` driver.
pub const DRIVER: bool = is_driver(env!("CARGO_BIN_NAME").as_bytes());

const fn is_driver(name: &[u8]) -> bool {
    const DRIVER_NAME: &[u8] = b"hodd-test";
    if name.len() != DRIVER_NAME.len() {
        return false;
    }
    let mut i = 0;
    while i < name.len() {
        if name[i] != DRIVER_NAME[i] {
            return false;
        }
        i += 1;
    }
    true
}

/// Fake VSS outcome (`ok`, `fail`, `hang`).
pub const FAKE_VSS: &str = "HODD_FAKE_VSS";
/// File the fake VSS provider appends `create`, `create-failed`, `complete`, `abort` to.
pub const FAKE_VSS_LOG: &str = "HODD_FAKE_VSS_LOG";
/// Worker point to hang at (`before-read`, `before-started`, `after-started`).
pub const FAKE_WORKER_HANG: &str = "HODD_FAKE_WORKER_HANG";
/// File the hanging worker writes its PID to before it hangs.
pub const FAKE_WORKER_MARKER: &str = "HODD_FAKE_WORKER_MARKER";
/// File the worker writes the backup benchmark's report to.
pub const BENCH_WORKER_REPORT: &str = "HODD_BENCH_WORKER_REPORT";

/// What the fake VSS provider does on `create`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FakeVssMode {
    Ok,
    Fail,
    /// `complete` and `abort` never return.
    Hang,
}

/// The supervisor's seams. `mode: None` is the real provider for the platform.
#[derive(Debug, Clone, Default)]
pub struct VssSeams {
    pub mode: Option<FakeVssMode>,
    // Only the fake provider, which Windows lacks, appends to the log.
    #[cfg_attr(windows, allow(dead_code))]
    pub log: Option<PathBuf>,
}

/// Where the worker hangs until killed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HangPoint {
    BeforeRead,
    BeforeStarted,
    AfterStarted,
}

/// The worker's seams.
#[derive(Debug, Clone, Default)]
pub struct WorkerSeams {
    hang: Option<(HangPoint, Option<PathBuf>)>,
    pub bench_report: Option<PathBuf>,
}

impl WorkerSeams {
    /// Writes the PID marker and sleeps until killed, if `point` is the configured one.
    /// A marker that cannot be written is returned as an error instead of hanging, so the
    /// harness waiting on it sees a failed worker rather than a silent stall.
    pub fn hang(&self, point: HangPoint) -> Result<(), String> {
        let Some((at, marker)) = &self.hang else {
            return Ok(());
        };
        if *at != point {
            return Ok(());
        }
        if let Some(marker) = marker {
            std::fs::write(marker, std::process::id().to_string())
                .map_err(|e| format!("{FAKE_WORKER_MARKER}: writing {}: {e}", marker.display()))?;
        }
        loop {
            std::thread::sleep(std::time::Duration::from_secs(60));
        }
    }
}

/// Every seam of the process: the supervisor's and the worker's.
#[derive(Debug, Clone, Default)]
pub struct Seams {
    pub vss: VssSeams,
    pub worker: WorkerSeams,
}

/// Reads every seam once, at process start, before any command does work. A bad value
/// in any of them refuses the whole invocation, whichever command it would have reached,
/// so a seam a run never consults (fake VSS under `vss = "off"`, say) is still reported.
/// The worker child is the same driver binary but inherits only the worker seams
/// (`hooks::worker_environment`), so it reads those again for itself and sees no VSS seams.
pub fn read() -> Result<Seams, String> {
    if !DRIVER {
        return Ok(Seams::default());
    }
    let get = |name: &str| std::env::var_os(name);
    let vss = vss_from(&get)?;
    // A fake mode Windows has no provider for is a driver configuration error, never a
    // provider that fails (which `preferred` would fall back from).
    if cfg!(windows) && vss.mode.is_some() {
        return Err(format!(
            "{FAKE_VSS} is set, but the fake VSS provider does not exist on Windows"
        ));
    }
    Ok(Seams {
        vss,
        worker: worker_from(&get)?,
    })
}

type Lookup<'a> = &'a dyn Fn(&str) -> Option<OsString>;

/// A path seam: unset is `None`, empty is refused.
fn path(get: Lookup, name: &str) -> Result<Option<PathBuf>, String> {
    match get(name) {
        None => Ok(None),
        Some(v) if v.is_empty() => Err(format!("{name} is set but empty")),
        Some(v) => Ok(Some(PathBuf::from(v))),
    }
}

/// A keyword seam: unset is `None`, anything outside `values` is refused.
fn keyword<T: Copy>(get: Lookup, name: &str, values: &[(&str, T)]) -> Result<Option<T>, String> {
    let Some(v) = get(name) else {
        return Ok(None);
    };
    values
        .iter()
        .find(|(k, _)| v == *k)
        .map(|(_, t)| Some(*t))
        .ok_or_else(|| {
            let expected: Vec<&str> = values.iter().map(|(k, _)| *k).collect();
            format!(
                "invalid {name} value {v:?}; expected {}",
                expected.join(", ")
            )
        })
}

fn vss_from(get: Lookup) -> Result<VssSeams, String> {
    let mode = keyword(
        get,
        FAKE_VSS,
        &[
            ("ok", FakeVssMode::Ok),
            ("fail", FakeVssMode::Fail),
            ("hang", FakeVssMode::Hang),
        ],
    )?;
    let log = path(get, FAKE_VSS_LOG)?;
    if mode.is_none() && log.is_some() {
        return Err(format!("{FAKE_VSS_LOG} is set without {FAKE_VSS}"));
    }
    Ok(VssSeams { mode, log })
}

fn worker_from(get: Lookup) -> Result<WorkerSeams, String> {
    let point = keyword(
        get,
        FAKE_WORKER_HANG,
        &[
            ("before-read", HangPoint::BeforeRead),
            ("before-started", HangPoint::BeforeStarted),
            ("after-started", HangPoint::AfterStarted),
        ],
    )?;
    let marker = path(get, FAKE_WORKER_MARKER)?;
    if point.is_none() && marker.is_some() {
        return Err(format!(
            "{FAKE_WORKER_MARKER} is set without {FAKE_WORKER_HANG}"
        ));
    }
    Ok(WorkerSeams {
        hang: point.map(|p| (p, marker)),
        bench_report: path(get, BENCH_WORKER_REPORT)?,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env<'a>(vars: &'a [(&str, &str)]) -> impl Fn(&str) -> Option<OsString> + 'a {
        move |name| {
            vars.iter()
                .find(|(k, _)| *k == name)
                .map(|(_, v)| OsString::from(v))
        }
    }

    #[test]
    fn only_the_driver_binary_reads_seams() {
        assert!(is_driver(b"hodd-test"));
        assert!(!is_driver(env!("CARGO_PKG_NAME").as_bytes()));
        assert!(!is_driver(b"hodd-test2"));
    }

    #[test]
    fn unset_is_off() -> Result<(), String> {
        let v = vss_from(&env(&[]))?;
        assert_eq!(v.mode, None);
        let w = worker_from(&env(&[]))?;
        assert!(w.hang.is_none() && w.bench_report.is_none());
        Ok(())
    }

    #[test]
    fn empty_and_unknown_values_are_refused() {
        for (name, value) in [
            (FAKE_VSS, ""),
            (FAKE_VSS, "typo"),
            (FAKE_WORKER_HANG, ""),
            (FAKE_WORKER_HANG, "before-reed"),
            (BENCH_WORKER_REPORT, ""),
        ] {
            let vars = [(name, value)];
            let err = if name == FAKE_VSS {
                vss_from(&env(&vars)).err()
            } else {
                worker_from(&env(&vars)).err()
            };
            assert!(
                err.as_deref().is_some_and(|e| e.contains(name)),
                "{name}={value:?}: {err:?}"
            );
        }
        let marker = [
            (FAKE_WORKER_HANG, "after-started"),
            (FAKE_WORKER_MARKER, ""),
        ];
        assert!(worker_from(&env(&marker)).is_err());
    }

    #[test]
    fn companions_without_their_switch_are_refused() {
        assert!(vss_from(&env(&[(FAKE_VSS_LOG, "/l")])).is_err());
        assert!(worker_from(&env(&[(FAKE_WORKER_MARKER, "/m")])).is_err());
    }

    #[test]
    fn values_parse() -> Result<(), String> {
        let v = vss_from(&env(&[(FAKE_VSS, "hang"), (FAKE_VSS_LOG, "/l")]))?;
        assert_eq!(v.mode, Some(FakeVssMode::Hang));
        assert_eq!(v.log, Some(PathBuf::from("/l")));
        let w = worker_from(&env(&[
            (FAKE_WORKER_HANG, "before-started"),
            (FAKE_WORKER_MARKER, "/m"),
            (BENCH_WORKER_REPORT, "/r"),
        ]))?;
        assert_eq!(
            w.hang,
            Some((HangPoint::BeforeStarted, Some(PathBuf::from("/m"))))
        );
        assert_eq!(w.bench_report, Some(PathBuf::from("/r")));
        Ok(())
    }
}
