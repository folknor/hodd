//! Hooks (docs/design.md §4, §5): argv commands with a timeout, env `HODD_RUN_ID`,
//! `HODD_PHASE`, `HODD_RESULT`, `HODD_MANIFEST`, never the password. Output goes to
//! `<state>/runs/<run_id>/<name>.log`.

use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::thread::sleep;
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail};
use serde::Deserialize;

use crate::config::{Hook, HookWhen};
use crate::protocol::Artifact;
use crate::status::HookStatus;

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

/// Runs one hook, bounded by its own timeout and by `budget` (what is left of the run).
pub fn run(hook: &Hook, run_id: &str, run_dir: &Path, result: &str, budget: Duration) -> Outcome {
    let start = Instant::now();
    let manifest_path: Option<PathBuf> = hook
        .manifest
        .then(|| run_dir.join(format!("{}.manifest.json", hook.name)));
    let r = (|| -> Result<Vec<Artifact>> {
        std::fs::create_dir_all(run_dir)?;
        if let Some(m) = &manifest_path {
            // A stale manifest must not count.
            _ = std::fs::remove_file(m);
        }
        let log = std::fs::File::create(run_dir.join(format!("{}.log", hook.name)))?;
        let mut cmd = Command::new(&hook.command[0]);
        cmd.args(&hook.command[1..])
            .stdin(Stdio::null())
            .stdout(log.try_clone()?)
            .stderr(log)
            .env("HODD_RUN_ID", run_id)
            .env("HODD_PHASE", phase(hook.when))
            .env("HODD_RESULT", result);
        if let Some(m) = &manifest_path {
            cmd.env("HODD_MANIFEST", m);
        }
        let mut child = cmd
            .spawn()
            .with_context(|| format!("starting `{}`", hook.command[0]))?;
        let limit = hook.timeout.min(budget);
        let status = loop {
            if let Some(s) = child.try_wait()? {
                break s;
            }
            if start.elapsed() >= limit {
                _ = child.kill();
                _ = child.wait();
                bail!("timed out after {}s", limit.as_secs());
            }
            if crate::interrupt::requested() {
                _ = child.kill();
                _ = child.wait();
                bail!("interrupted");
            }
            sleep(Duration::from_millis(100));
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
        Err(e) => {
            log::error!("hook {}: {e:#}", hook.name);
            Outcome {
                status: HookStatus {
                    name: hook.name.clone(),
                    ok: false,
                    secs,
                    error: Some(format!("{e:#}")),
                },
                artifacts: Vec::new(),
            }
        }
    }
}

#[cfg(all(test, unix))]
mod tests {
    use super::*;
    use crate::config::OnFailure;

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
        let ok = hook(
            "m",
            r#"printf '{"run_id":"%s","files":[{"path":"/s/x.bak","size":3,"kind":"sql","db":"x"}]}' "$HODD_RUN_ID" > "$HODD_MANIFEST""#,
            true,
            10,
        );
        let o = run(&ok, "r1", d.path(), "", Duration::from_secs(10));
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
}
