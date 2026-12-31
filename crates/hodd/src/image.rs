//! Windows OS image capture and offline disk assembly. Capture publishes the WIM
//! or VHDX before notifying writers. Earlier errors abort the set without live fallback.

use std::io::Write;
use std::path::Path;
use std::process::{Command, Stdio};
use std::time::Instant;

use anyhow::{Context, Result, bail, ensure};
use hodd_vss::path;

use crate::config::{ValidatedRoots, VssWriters, WriterPreset};
use crate::deadline::Deadline;
use crate::exit::Exit;
use crate::protocol::ResolverSpec;
use crate::vss::{self, Finish, Release};

const ROOT: &str = r"C:\";
const SCRIPT: &[u8] = include_bytes!("image.ps1");

#[derive(clap::Args)]
#[command(args_conflicts_with_subcommands = true, subcommand_negates_reqs = true)]
pub struct Args {
    #[command(subcommand)]
    action: Option<Action>,
    /// One-shot imaging to a new local VHDX. The parent directory must exist.
    #[arg(long, required = true)]
    output: Option<String>,
    /// Extra DISM exclusion pattern. Repeat for multiple exclusions.
    #[arg(long = "exclude")]
    excludes: Vec<String>,
}

#[derive(clap::Subcommand)]
enum Action {
    /// Capture C: through VSS directly to a new WIM on a network share.
    Capture {
        /// New WIM file named by a UNC path.
        #[arg(long)]
        output: String,
        /// Extra DISM exclusion pattern. Repeat for multiple exclusions.
        #[arg(long = "exclude")]
        excludes: Vec<String>,
    },
    /// Assemble a local UEFI VHDX on a Windows helper without taking a snapshot.
    Build {
        /// Existing WIM, local or on a UNC share.
        #[arg(long)]
        input: String,
        /// New local VHDX.
        #[arg(long)]
        output: String,
        /// Virtual disk capacity including boot partitions, in GiB.
        #[arg(long, value_parser = clap::value_parser!(u32).range(1..=65536))]
        size_gib: u32,
    },
}

impl Args {
    fn output(&self) -> Result<&str> {
        match &self.action {
            Some(Action::Capture { output, .. } | Action::Build { output, .. }) => Ok(output),
            None => self.output.as_deref().context("missing --output"),
        }
    }
}

fn validate_wim(name: &str, require_share: bool) -> Result<()> {
    ensure!(
        name.to_ascii_lowercase().ends_with(".wim"),
        "expected a .wim path"
    );
    if let Some(tail) = name.strip_prefix(r"\\") {
        ensure!(
            tail.split('\\').count() >= 3,
            "expected a server, share and filename"
        );
        // Validate each component with the Windows path grammar. This also excludes
        // device namespaces, parent traversals and alternate data streams.
        path::parse(&format!(r"C:\{tail}").encode_utf16().collect::<Vec<_>>())
            .context("invalid UNC path")?;
    } else {
        ensure!(
            !require_share && path::is_drive_absolute(name.as_bytes()),
            "expected an absolute UNC path for the WIM"
        );
        path::parse(&name.encode_utf16().collect::<Vec<_>>()).context("invalid WIM path")?;
    }
    Ok(())
}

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

pub fn run(args: &Args, seams: &crate::worker::seams::VssSeams) -> Result<Exit> {
    let output = args.output()?;
    let target = Path::new(output);
    if matches!(args.action, Some(Action::Capture { .. })) {
        validate_wim(output, true)?;
    } else {
        validate_output(output)?;
        ensure!(
            target.parent().is_some_and(|p| p.as_os_str().is_ascii()),
            "image output directory must have an ASCII path for DiskPart"
        );
    }
    ensure!(
        !target.try_exists()?,
        "image output already exists: {output}"
    );
    ensure!(
        target.parent().is_some_and(Path::is_dir),
        "image output directory must exist"
    );
    let program_files = crate::platform::machine_folders(None)
        .program_files
        .context("locating Program Files")?;
    let pwsh = Path::new(&program_files).join(r"PowerShell\7\pwsh.exe");
    ensure!(pwsh.is_file(), "missing PowerShell 7 at {}", pwsh.display());
    if let Some(Action::Build { input, .. }) = &args.action {
        validate_wim(input, false)?;
        ensure!(Path::new(input).is_file(), "WIM input must exist: {input}");
        invoke(&pwsh, args, None)?;
        return Ok(Exit::Ok);
    }
    let roots = ValidatedRoots::new(&hodd_source::Roots::parse(&[ROOT])?, |w| log::warn!("{w}"))?;
    let opts = vss::Options {
        writers: vss::writer_policy(&VssWriters::Named(WriterPreset::Strict)),
        deadline: Deadline::never(),
    };
    crate::interrupt::install();
    let result = match vss::system(seams).create(&roots, &opts) {
        Ok(set) => export(set, |shadow| invoke(&pwsh, args, Some(shadow))),
        Err(failure) => {
            log::error!("VSS: {failure}");
            for finding in failure.findings() {
                log::error!("{finding}");
            }
            for detail in failure.details() {
                log::error!("{detail}");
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
    let root = map
        .root(&ROOT.encode_utf16().collect::<Vec<_>>())
        .with_context(|| format!("no shadow for {ROOT}"))?;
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
    for finding in &set.created().findings {
        log::warn!("{finding}");
    }
    let label = set.created().label();
    for warning in set.created().details() {
        log::warn!("{label}: {warning}");
    }
    let result = device(&set.resolver()).and_then(|shadow| {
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
        Release::Finished(f) => {
            for finding in f.findings() {
                log::warn!("{label}: {finding}");
            }
            for message in f.messages() {
                log::warn!("{label}: {message}");
            }
            f.ok()
        }
        Release::Unfinished { .. } => {
            log::error!("{label}: release timed out");
            false
        }
    };
    result?;
    ensure!(clean, "image published but VSS completion failed");
    Ok(Exit::Ok)
}

fn invoke(pwsh: &Path, args: &Args, shadow: Option<&str>) -> Result<()> {
    let output = args.output()?;
    let mut cmd = Command::new(pwsh);
    cmd.env_clear()
        .envs(std::env::vars_os().filter(|(name, _)| crate::hooks::inherited_hook_env_name(name)))
        .env("HODD_IMAGE_OUTPUT", output);
    match &args.action {
        Some(Action::Build {
            input, size_gib, ..
        }) => {
            cmd.env("HODD_IMAGE_MODE", "build")
                .env("HODD_IMAGE_INPUT", input)
                .env("HODD_IMAGE_SIZE_GIB", size_gib.to_string());
        }
        action => {
            let (mode, excludes) = match action {
                Some(Action::Capture { excludes, .. }) => ("capture", excludes),
                _ => ("image", &args.excludes),
            };
            cmd.env("HODD_IMAGE_MODE", mode)
                .env("HODD_IMAGE_SHADOW", shadow.context("missing VSS shadow")?)
                .env("HODD_IMAGE_EXCLUDES", serde_json::to_string(excludes)?);
        }
    }
    // Parse the entire embedded script as a unit. No operator data is PowerShell source.
    let mut child = cmd
        .args([
            "-NoLogo",
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "& ([scriptblock]::Create([Console]::In.ReadToEnd()))",
        ])
        .stdin(Stdio::piped())
        .spawn()
        .context("starting PowerShell for imaging")?;
    let sent = child
        .stdin
        .take()
        .context("image script pipe")?
        .write_all(SCRIPT);
    let status = child.wait().context("waiting for imaging")?;
    sent.context("sending image script")?;
    ensure!(status.success(), "PowerShell imaging failed with {status}");
    ensure!(
        Path::new(output).is_file(),
        "image backend did not publish {output}"
    );
    log::info!("published {output}");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use clap::Parser;

    #[test]
    fn split_capture_and_build() -> Result<()> {
        let share = r"\\nas\images\Server copy.wim";
        validate_wim(share, true)?;
        validate_wim(r"E:\Images\Server.wim", false)?;
        for bad in [
            r"\\nas\file.wim",
            r"C:\local.wim",
            r"\\.\share\x.wim",
            r"\\nas\share\..\x.wim",
            r"\\nas\share\wrong.vhdx",
            r"\\nas\share\x:stream.wim",
        ] {
            assert!(validate_wim(bad, true).is_err(), "{bad}");
        }
        let parse = |args: &[&str]| {
            crate::cli::Cli::try_parse_from(
                ["test", "image"].into_iter().chain(args.iter().copied()),
            )
        };
        let capture = parse(&["capture", "--output", share, "--exclude", "*.bak"])?;
        assert!(matches!(capture.command, crate::cli::Command::Image(Args {
            action: Some(Action::Capture { output, excludes }), ..
        }) if output == share && excludes == ["*.bak"]));
        let dest = r"E:\Images\Server.vhdx";
        let build = parse(&[
            "build",
            "--input",
            share,
            "--output",
            dest,
            "--size-gib",
            "256",
        ])?;
        assert!(matches!(build.command, crate::cli::Command::Image(Args {
            action: Some(Action::Build { input, output, size_gib: 256 }), ..
        }) if input == share && output == dest));
        assert!(parse(&[]).is_err());
        assert!(parse(&["build", "--input", share, "--output", dest]).is_err());
        assert!(parse(&["--output", dest, "capture", "--output", share]).is_err());
        for bad in ["0", "65537"] {
            assert!(
                parse(&[
                    "build",
                    "--input",
                    share,
                    "--output",
                    dest,
                    "--size-gib",
                    bad
                ])
                .is_err()
            );
        }
        Ok(())
    }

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
            matches!(cli.command, crate::cli::Command::Image(Args { output: Some(output), excludes, action: None })
            if output == dest && excludes == ["*.bak", r"\Data Files"])
        );
        Ok(())
    }
}
