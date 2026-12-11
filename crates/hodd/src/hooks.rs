//! Hooks (docs/design.md §4, §5): argv commands with a timeout, four context variables,
//! never the password. Output goes to `<state>/runs/<run_id>/<name>.log`.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow, bail};
use serde::Deserialize;

use crate::config::{Hook, HookWhen};
use crate::platform::{self, ChildOutcome, ChildStop};
use crate::protocol::Artifact;
use crate::status::HookStatus;

const HOOK_REAP_TIMEOUT: Duration = Duration::from_secs(5);

const ENV_HODD_RUN_ID: &str = "HODD_RUN_ID";
const ENV_HODD_PHASE: &str = "HODD_PHASE";
const ENV_HODD_RESULT: &str = "HODD_RESULT";
const ENV_HODD_MANIFEST: &str = "HODD_MANIFEST";
#[cfg(all(test, unix))]
const HOOK_CONTEXT_ENV: [&str; 4] = [
    ENV_HODD_RUN_ID,
    ENV_HODD_PHASE,
    ENV_HODD_RESULT,
    ENV_HODD_MANIFEST,
];

// A Windows hook runs as SYSTEM. Keep the host values needed by Windows programs,
// executable discovery, temporary files, PowerShell modules, and the SYSTEM profile;
// clear everything else so supervisor credentials and unrelated settings do not flow
// into hook processes. Unix hooks retain PATH for executable discovery.
#[cfg(any(windows, all(test, unix)))]
const WINDOWS_HOOK_ENV: &[&str] = &[
    "ALLUSERSPROFILE",
    "APPDATA",
    "COMPUTERNAME",
    "COMSPEC",
    "CommonProgramFiles",
    "CommonProgramFiles(x86)",
    "HOMEDRIVE",
    "HOMEPATH",
    "LOCALAPPDATA",
    "LOGONSERVER",
    "NUMBER_OF_PROCESSORS",
    "OS",
    "PATH",
    "PATHEXT",
    "PROCESSOR_ARCHITECTURE",
    "PROCESSOR_IDENTIFIER",
    "PROCESSOR_LEVEL",
    "PROCESSOR_REVISION",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
    "PSModulePath",
    "PUBLIC",
    "SystemDrive",
    "SystemRoot",
    "TEMP",
    "TMP",
    "USERDOMAIN",
    "USERDOMAIN_ROAMINGPROFILE",
    "USERDNSDOMAIN",
    "USERNAME",
    "USERPROFILE",
    "windir",
];

fn inherited_hook_env_name(name: &OsStr) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    #[cfg(windows)]
    {
        WINDOWS_HOOK_ENV
            .iter()
            .any(|allowed| name.eq_ignore_ascii_case(allowed))
    }
    #[cfg(not(windows))]
    {
        name == "PATH"
    }
}

#[derive(Debug, Clone)]
pub struct Outcome {
    pub status: HookStatus,
    pub artifacts: Vec<Artifact>,
}

#[derive(Debug, Deserialize)]
struct Manifest {
    run_id: String,
    files: Vec<ManifestFile>,
}

#[derive(Debug, Deserialize)]
struct ManifestFile {
    path: String,
    size: u64,
}

pub fn phase(when: HookWhen) -> &'static str {
    match when {
        HookWhen::BeforeSnapshot => "before-snapshot",
        HookWhen::AfterSuccess => "after-success",
        HookWhen::AlwaysAfter => "always-after",
    }
}

/// Parses and checks a manifest; a missing file or a wrong `run_id` is a failure.
fn read_manifest(path: &Path, run_id: &str) -> Result<Vec<Artifact>> {
    let text = std::fs::read_to_string(path)
        .with_context(|| format!("manifest {} not written", path.display()))?;
    let m: Manifest = serde_json::from_str(&text).context("manifest is not valid JSON")?;
    if m.run_id != run_id {
        bail!(
            "manifest run_id `{}` is not this run (`{run_id}`)",
            m.run_id
        );
    }
    Ok(m.files
        .into_iter()
        .map(|f| Artifact {
            path: f.path,
            size: f.size,
        })
        .collect())
}

/// Runs one hook within its timeout and the remaining run budget, plus a bounded wait
/// for its exit after a kill.
pub fn run(hook: &Hook, run_id: &str, run_dir: &Path, result: &str, budget: Duration) -> Outcome {
    let start = Instant::now();
    let limit = hook.timeout.min(budget);
    let r = (|| -> Result<Vec<Artifact>> {
        if limit.is_zero() {
            bail!("no time left to start hook");
        }
        let run_dir = std::path::absolute(run_dir)?;
        let manifest_path: Option<PathBuf> = hook
            .manifest
            .then(|| run_dir.join(format!("{}.manifest.json", hook.name)));
        std::fs::create_dir_all(&run_dir)?;
        if let Some(m) = &manifest_path {
            // A stale manifest must not count.
            _ = std::fs::remove_file(m);
        }
        let log = std::fs::File::create(run_dir.join(format!("{}.log", hook.name)))?;
        let mut cmd = Command::new(&hook.command[0]);
        cmd.env_clear();
        for (name, value) in std::env::vars_os() {
            if inherited_hook_env_name(&name) {
                cmd.env(name, value);
            }
        }
        cmd.args(&hook.command[1..])
            .current_dir(&run_dir)
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .env(ENV_HODD_RUN_ID, run_id)
            .env(ENV_HODD_PHASE, phase(hook.when))
            .env(ENV_HODD_RESULT, result);
        if let Some(m) = &manifest_path {
            cmd.env(ENV_HODD_MANIFEST, m);
        }
        if start.elapsed() >= limit {
            bail!("no time left to start hook");
        }
        if crate::interrupt::requested() {
            bail!("interrupted");
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting `{}`", hook.command[0]))?;
        // The job covers local processes assigned to it. It cannot cancel work
        // already submitted to a service such as SQL Server.
        let containment = match platform::contain(&child) {
            Ok(containment) => containment,
            Err(e) => {
                let error = anyhow!(e).context("containing hook process");
                return Err(stop_error(
                    error,
                    platform::terminate_and_reap(&mut child, HOOK_REAP_TIMEOUT),
                ));
            }
        };
        let status = match platform::supervise_child(
            &mut child,
            containment,
            start,
            limit,
            HOOK_REAP_TIMEOUT,
            || {},
        ) {
            ChildOutcome::Exited(status) => status,
            ChildOutcome::Stopped { reason, reaped } => {
                let error = match reason {
                    ChildStop::Deadline => anyhow!("timed out after {limit:?}"),
                    ChildStop::Interrupt => anyhow!("interrupted"),
                    ChildStop::WaitFailed(e) => anyhow!(e).context("waiting for hook process"),
                };
                return Err(stop_error(error, reaped));
            }
        };
        if !status.success() {
            bail!("exited with {status}");
        }
        match &manifest_path {
            Some(m) => read_manifest(m, run_id),
            None => Ok(Vec::new()),
        }
    })();
    let secs = start.elapsed().as_secs();
    match r {
        Ok(artifacts) => Outcome {
            status: HookStatus {
                name: hook.name.clone(),
                ok: true,
                secs,
                error: None,
            },
            artifacts,
        },
        // Not logged here: the caller logs it at the severity the phase and policy give.
        Err(e) => Outcome {
            status: HookStatus {
                name: hook.name.clone(),
                ok: false,
                secs,
                error: Some(format!("{e:#}")),
            },
            artifacts: Vec::new(),
        },
    }
}

fn stop_error(error: anyhow::Error, reaped: std::io::Result<bool>) -> anyhow::Error {
    match reaped {
        Ok(true) => error,
        Ok(false) => error.context(format!("hook exit unconfirmed after {HOOK_REAP_TIMEOUT:?}")),
        Err(e) => error.context(format!("could not confirm hook exit ({e})")),
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::OnFailure;
    use std::collections::BTreeSet;

    fn hook(name: &str, script: &str, manifest: bool, timeout: u64) -> Hook {
        Hook {
            name: name.into(),
            when: HookWhen::BeforeSnapshot,
            command: vec!["/bin/sh".into(), "-c".into(), script.into()],
            timeout: Duration::from_secs(timeout),
            on_failure: OnFailure::Abort,
            manifest,
        }
    }

    #[test]
    fn manifest_checked() {
        let d = tempfile::tempdir().unwrap();
        let script = r#"
test "$HODD_RUN_ID" = r1 &&
test "$HODD_PHASE" = before-snapshot &&
test "$HODD_RESULT" = committed &&
test -n "$HODD_MANIFEST" &&
printf '{"run_id":"%s","files":[{"path":"/s/x.bak","size":3,"kind":"sql","db":"x"}]}' "$HODD_RUN_ID" > "$HODD_MANIFEST"
"#;
        let ok = hook("m", script, true, 10);
        let o = run(&ok, "r1", d.path(), "committed", Duration::from_secs(10));
        assert!(o.status.ok, "{:?}", o.status);
        assert_eq!(
            o.artifacts,
            vec![Artifact {
                path: "/s/x.bak".into(),
                size: 3
            }]
        );
        let wrong = hook(
            "w",
            r#"printf '{"run_id":"other","files":[]}' > "$HODD_MANIFEST""#,
            true,
            10,
        );
        assert!(
            !run(&wrong, "r1", d.path(), "", Duration::from_secs(10))
                .status
                .ok
        );
        let missing = hook("n", "true", true, 10);
        assert!(
            !run(&missing, "r1", d.path(), "", Duration::from_secs(10))
                .status
                .ok
        );
    }

    #[test]
    fn failure_and_timeout() {
        let d = tempfile::tempdir().unwrap();
        assert!(
            !run(
                &hook("f", "exit 2", false, 10),
                "r",
                d.path(),
                "",
                Duration::from_secs(10)
            )
            .status
            .ok
        );
        let t = run(
            &hook("t", "sleep 5", false, 10),
            "r",
            d.path(),
            "",
            Duration::from_millis(300),
        );
        assert!(!t.status.ok);
        assert!(t.status.error.unwrap().contains("timed out"));
        let env = run(
            &hook(
                "e",
                r#"test "$HODD_PHASE" = before-snapshot && test -z "$HODD_PASSWORD""#,
                false,
                10,
            ),
            "r",
            d.path(),
            "",
            Duration::from_secs(10),
        );
        assert!(env.status.ok);
    }

    #[test]
    fn hook_environment_is_allowlisted() {
        let d = tempfile::tempdir().unwrap();
        let mut env_hook = hook("env", "", false, 10);
        env_hook.command = vec!["/usr/bin/env".into()];
        let outcome = run(
            &env_hook,
            "r1",
            d.path(),
            "success",
            Duration::from_secs(10),
        );
        assert!(outcome.status.ok, "{:?}", outcome.status);

        let output = std::fs::read_to_string(d.path().join("env.log")).unwrap();
        let actual: BTreeSet<String> = output
            .lines()
            .filter_map(|line| line.split_once('=').map(|(name, _)| name.to_owned()))
            .collect();
        let expected: BTreeSet<String> = std::env::vars_os()
            .filter(|(name, _)| inherited_hook_env_name(name))
            .filter_map(|(name, _)| name.into_string().ok())
            .chain(
                [ENV_HODD_RUN_ID, ENV_HODD_PHASE, ENV_HODD_RESULT]
                    .into_iter()
                    .map(str::to_owned),
            )
            .collect();
        assert_eq!(actual, expected);
        assert!(!actual.contains("RESTIC_PASSWORD"));
        assert!(!actual.contains(ENV_HODD_MANIFEST));
    }

    #[test]
    fn hook_context_names_match_power_shell_hooks() {
        let hooks_dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../hooks");
        let mut referenced = BTreeSet::new();
        for entry in std::fs::read_dir(hooks_dir).unwrap() {
            let path = entry.unwrap().path();
            if path.extension().and_then(OsStr::to_str) != Some("ps1") {
                continue;
            }
            let script = std::fs::read_to_string(&path).unwrap();
            let mut remaining = script.as_str();
            while let Some(start) = remaining.find("$env:HODD_") {
                let suffix = &remaining[start + "$env:".len()..];
                let name_len = suffix
                    .chars()
                    .take_while(|character| character.is_ascii_alphanumeric() || *character == '_')
                    .count();
                let name = &suffix[..name_len];
                assert!(
                    HOOK_CONTEXT_ENV.contains(&name),
                    "{} references undeclared hook variable {name}",
                    path.display()
                );
                referenced.insert(name.to_owned());
                remaining = &suffix[name_len..];
            }
        }
        assert!(referenced.contains(ENV_HODD_RUN_ID));
        assert!(referenced.contains(ENV_HODD_MANIFEST));
    }

    #[test]
    fn windows_hook_environment_keeps_runtime_requirements_only() {
        for required in [
            "SystemRoot",
            "windir",
            "PATH",
            "PATHEXT",
            "TEMP",
            "TMP",
            "ComputerName",
            "ProgramData",
            "ProgramFiles",
        ] {
            assert!(
                WINDOWS_HOOK_ENV
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case(required))
            );
        }
        assert!(
            !WINDOWS_HOOK_ENV
                .iter()
                .any(|name| name.eq_ignore_ascii_case("RESTIC_PASSWORD"))
        );
    }
}
