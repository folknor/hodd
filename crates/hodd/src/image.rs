//! One-shot Windows OS image. A successful export publishes the VHDX before we
//! notify writers. Errors up to publication abort the set, with no live fallback.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use hodd_vss::path::{self, Resolution};

use crate::config::{ValidatedRoots, VssWriters, WriterPreset};
use crate::deadline::Deadline;
use crate::exit::Exit;
use crate::protocol::ResolverSpec;
use crate::vss::{self, Finish, Release};

const ROOT: &str = r"C:\";
const SCRIPT: &[u8] = include_bytes!("image.ps1");

fn validate_output(output: &str) -> Result<()> {
    ensure!(
        path::is_drive_absolute(output.as_bytes())
            && output.to_ascii_lowercase().ends_with(".vhdx")
            && !output.contains(['[', ']']),
        "expected an absolute local .vhdx path"
    );
    path::parse(&output.encode_utf16().collect::<Vec<_>>()).context("invalid image output path")?;
    Ok(())
}

pub fn run(
    output: &str,
    excludes: &[String],
    seams: &crate::worker::seams::VssSeams,
) -> Result<Exit> {
    validate_output(output)?;
    let target = Path::new(output);
    ensure!(
        !target.try_exists()?,
        "image output already exists: {output}"
    );
    ensure!(
        target
            .parent()
            .is_some_and(|p| p.as_os_str().is_ascii() && p.is_dir()),
        "image output directory must exist and have an ASCII path for DiskPart"
    );
    let program_files = crate::platform::machine_folders(None)
        .program_files
        .context("locating Program Files")?;
    let pwsh = Path::new(&program_files).join(r"PowerShell\7\pwsh.exe");
    ensure!(pwsh.is_file(), "missing PowerShell 7 at {}", pwsh.display());
    let roots = ValidatedRoots::new(&hodd_source::Roots::parse(&[ROOT])?, |w| log::warn!("{w}"))?;
    let opts = vss::Options {
        writers: vss::writer_policy(&VssWriters::Named(WriterPreset::Strict)),
        deadline: Deadline::never(),
    };
    crate::interrupt::install();
    let result = match vss::system(seams).create(&roots, &opts) {
        Ok(set) => export(set, |shadow| {
            invoke(&pwsh, shadow, output, excludes)?;
            ensure!(target.is_file(), "image backend did not publish {output}");
            log::info!("published {output}");
            Ok(())
        }),
        Err(failure) => {
            log::error!("VSS: {}", failure.message);
            for finding in failure.findings {
                log::error!("{finding}");
            }
            Ok(Exit::VssFailed)
        }
    };
    if crate::interrupt::take() {
        if let Err(e) = result {
            log::error!("{e:#}");
        }
        return Ok(Exit::Interrupted);
    }
    result
}

fn device(resolver: &ResolverSpec) -> Result<String> {
    let ResolverSpec::Shadow { map } = resolver else {
        bail!("image capture requires VSS");
    };
    let Resolution::Shadow(root) = map.resolve(&ROOT.encode_utf16().collect::<Vec<_>>())? else {
        bail!("no shadow for {ROOT}");
    };
    ensure!(
        path::is_shadow_device(&root),
        "expected a volume root for {ROOT}"
    );
    Ok(String::from_utf16(&root)?)
}

pub(crate) fn export(
    set: Box<dyn vss::ShadowSet>,
    capture: impl FnOnce(&str) -> Result<()>,
) -> Result<Exit> {
    for warning in &set.created().warnings {
        log::warn!("{warning}");
    }
    let result = device(&set.created().resolver).and_then(|shadow| {
        ensure!(!crate::interrupt::requested(), "interrupted before capture");
        capture(&shadow)
    });
    let by = Instant::now() + crate::config::d_vss_cleanup();
    let finish = if result.is_ok() {
        Finish::Complete { by }
    } else {
        Finish::Abort
    };
    let clean = match vss::release(set, finish, Deadline::at(by, crate::deadline::Cutoff::Own)) {
        Release::Aborted(f) | Release::Completed(f) => {
            for message in f.messages {
                log::warn!("{message}");
            }
            f.ok
        }
        Release::Unfinished { .. } => {
            log::error!("VSS release timed out");
            false
        }
    };
    result?;
    ensure!(clean, "image published but VSS completion failed");
    Ok(Exit::Ok)
}

fn invoke(pwsh: &Path, shadow: &str, output: &str, excludes: &[String]) -> Result<()> {
    // Parse the entire embedded script as a unit. No operator data is PowerShell source.
    let mut child = Command::new(pwsh)
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "& ([scriptblock]::Create([Console]::In.ReadToEnd()))",
        ])
        .env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| crate::hooks::inherited_hook_env_name(name)))
        .env("HODD_IMAGE_OUTPUT", output)
        .env("HODD_IMAGE_SHADOW", shadow)
        .env("HODD_IMAGE_EXCLUDES", serde_json::to_string(excludes)?)
        .stdin(Stdio::piped())
        .spawn()
        .context("starting PowerShell for image capture")?;
    let sent = child
        .stdin
        .take()
        .context("image script pipe")?
        .write_all(SCRIPT);
    let status = child.wait().context("waiting for image capture")?;
    sent.context("sending image script")?;
    ensure!(
        status.success(),
        "PowerShell image capture failed with {status}"
    );
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn image_paths_and_exclusions() -> Result<()> {
        let dest = r"E:\Images\Server copy.VHDX";
        validate_output(dest)?;
        for bad in [
            r"relative.vhdx",
            r"C:disk.vhdx",
            r"\\nas\disk.vhdx",
            r"C:\..\disk.vhdx",
            r"C:\x[y].vhdx",
            "C:\\x\nclean.vhdx",
            r"D:\disk.vhd",
        ] {
            assert!(validate_output(bad).is_err(), "{bad}");
        }
        let cli = crate::cli::Cli::try_parse_from([
            "hodd",
            "image",
            "--output",
            dest,
            "--exclude",
            "*.bak",
            "--exclude",
            r"\Data Files",
        ])?;
        assert!(
            matches!(cli.command, crate::cli::Command::Image { output, excludes }
            if output == dest && excludes == ["*.bak", r"\Data Files"])
        );
        Ok(())
    }
}
