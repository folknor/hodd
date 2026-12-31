//! One-shot Linux recovery media. ReaR owns disk layout discovery, the rescue
//! system and restore. Hodd checks the resulting medium before publication.
//!
//! Exit 0 confirms publication and directory sync. Exit 130 after a single interrupt
//! confirms that nothing was published. A single interrupt that arrives once publication
//! has started is ignored, since the work is done. A second interrupt ends hodd at once,
//! possibly after publication. In every case the output name only ever refers to a fully
//! checked ISO.

use std::fs::{self, DirBuilder, File, Permissions};
use std::io;
use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};

use crate::deadline::Deadline;
use crate::platform::{
    self, ChildOutcome, ChildStop, ContainedChild, Launch, OnInterrupt, Reap, Stdio,
};
use crate::{exit::Exit, interrupt, run_id::RunId};

/// The rescue system receives a copy of this file, so capture-only settings are guarded.
const CONFIG: &str = r#"OUTPUT=ISO
OUTPUT_URL=null
ISO_DEFAULT=manual
ISO_VOLID=REAR-ISO
BACKUP=NETFS
BACKUP_URL=iso:///backup
BACKUP_INTEGRITY_CHECK=1
# Not a compression option. ReaR copies BACKUP_PROG_OPTIONS unquoted into the rescue
# system's rescue.conf, where nullglob drops this pattern and restore would skip most
# extended attributes. This array reaches tar intact in both capture and restore.
BACKUP_PROG_COMPRESS_OPTIONS+=( '--xattrs-include=*' )
if [[ $WORKFLOW = mkbackup ]]; then
    ISO_DIR="${CONFIG_DIR%/*}"
    ISO_PREFIX=hodd
    ISO_MKISOFS_BIN="$(type -P xorrisofs)" || Error "xorrisofs required"
    # ISO level 3 and a full readback allow archives larger than 2 GiB.
    ISO_FILE_SIZE_LIMIT=0
    BACKUP_PROG_EXCLUDE+=( "$ISO_DIR" )
fi
"#;

#[derive(clap::Args)]
pub struct Args {
    /// New .iso in an existing private directory on the backup disk.
    #[arg(long)]
    pub output: PathBuf,
}

/// The firmware the capture host booted with, as xorriso names its El Torito platform.
#[derive(Clone, Copy)]
enum Firmware {
    Bios,
    Uefi,
}

impl Firmware {
    fn of_host() -> Self {
        if Path::new("/sys/firmware/efi").exists() {
            Self::Uefi
        } else {
            Self::Bios
        }
    }

    const fn platform(self) -> &'static str {
        match self {
            Self::Bios => "BIOS",
            Self::Uefi => "UEFI",
        }
    }

    /// Whether xorriso's plain El Torito report lists a bootable image for this firmware.
    fn boots(self, report: &str) -> bool {
        report.lines().any(|line| {
            line.strip_prefix("El Torito boot img :")
                .is_some_and(|fields| {
                    let mut fields = fields.split_whitespace().skip(1);
                    fields.next() == Some(self.platform()) && fields.next() == Some("y")
                })
        })
    }
}

pub fn run(output: &Path) -> Result<Exit> {
    // ReaR runs outside the terminal's process group, so only the handler can stop it.
    ensure!(interrupt::install(), "ISO capture needs interrupt handling");
    let result = capture(
        output,
        &mut Command::new("rear"),
        platform::run_graceful,
        Firmware::of_host(),
    );
    match (result, interrupt::take()) {
        (Err(error), true) => {
            log::error!("{error:#}");
            log::warn!("interrupted, nothing published");
            Ok(Exit::Interrupted)
        }
        (result, _) => result,
    }
}

/// Runs ReaR to completion. Tests share their process, so they cannot use
/// [`platform::run_graceful`].
type Runner = fn(&mut Command) -> io::Result<ExitStatus>;

/// An error means that nothing was published.
fn capture(
    output: &Path,
    rear: &mut Command,
    run_rear: Runner,
    firmware: Firmware,
) -> Result<Exit> {
    ensure!(
        output.is_absolute()
            && output
                .extension()
                .is_some_and(|s| s.eq_ignore_ascii_case("iso")),
        "expected an absolute .iso path"
    );
    let parent = output.parent().context("missing output directory")?;
    let parent = parent
        .canonicalize()
        .with_context(|| format!("resolving output directory {}", parent.display()))?;
    ensure!(
        parent.is_dir(),
        "output directory {} is not a directory",
        parent.display()
    );
    // ReaR sources configuration as shell code and uses unquoted paths in
    // several build scripts. Keep the requested filename out of ReaR.
    ensure!(
        parent
            .as_os_str()
            .as_encoded_bytes()
            .iter()
            .all(|b| b.is_ascii_alphanumeric() || b"/._-".contains(b)),
        "use only ASCII letters, digits, slash, dot, underscore and hyphen in the ISO directory"
    );
    let target = parent.join(output.file_name().context("missing ISO filename")?);
    ensure!(
        !target.is_symlink()
            && !target
                .try_exists()
                .with_context(|| format!("checking {}", target.display()))?,
        "output already exists: {}",
        target.display()
    );
    let stage = parent.join(format!(".hodd-{}", RunId::random()?));
    DirBuilder::new()
        .mode(0o700)
        .create(&stage)
        .with_context(|| format!("creating {}", stage.display()))?;
    let result = build(rear, run_rear, &stage, firmware).and_then(|iso| {
        ensure!(!interrupt::requested(), "stopped before publication");
        publish(&iso, &parent, &target)
    });
    // ReaR owns its scratch tree and any mounts inside it. Never recurse
    // into leftovers from an interrupted build.
    let _ = fs::remove_file(stage.join("hodd.iso"));
    let _ = fs::remove_file(stage.join("catalog"));
    let _ = fs::remove_file(stage.join("conf/local.conf"));
    let _ = fs::remove_dir(stage.join("conf"));
    if let Err(error) = fs::remove_dir(&stage) {
        log::warn!(
            "could not clean {}, which may hold sensitive data: {error}",
            stage.display()
        );
    }
    result
}

/// Builds and checks the ISO in `stage`.
fn build(
    rear: &mut Command,
    run_rear: Runner,
    stage: &Path,
    firmware: Firmware,
) -> Result<PathBuf> {
    // Keep the build products outside the directory copied to the rescue system.
    let config = stage.join("conf");
    fs::create_dir(&config).with_context(|| format!("creating {}", config.display()))?;
    let local = config.join("local.conf");
    fs::write(&local, CONFIG).with_context(|| format!("writing {}", local.display()))?;
    let status = run_rear(
        rear.env("TMPDIR", stage)
            .args(["-v", "-c"])
            .arg(&config)
            .arg("mkbackup"),
    )
    .context("running rear mkbackup")?;
    ensure!(status.success(), "rear mkbackup failed ({status})");
    let iso = stage.join("hodd.iso");
    ensure!(
        iso.symlink_metadata()
            .with_context(|| format!("rear left no ISO at {}", iso.display()))?
            .is_file(),
        "expected a regular ISO file"
    );
    fs::set_permissions(&iso, Permissions::from_mode(0o600))
        .with_context(|| format!("restricting {}", iso.display()))?;
    verify(&iso, stage, firmware)?;
    File::open(&iso)
        .and_then(|file| file.sync_all())
        .with_context(|| format!("syncing {}", iso.display()))?;
    Ok(iso)
}

/// Links the checked ISO into place, never replacing a file created during capture.
fn publish(iso: &Path, parent: &Path, target: &Path) -> Result<Exit> {
    fs::hard_link(iso, target)
        .with_context(|| format!("publishing {} without overwrite", target.display()))?;
    if let Err(error) = File::open(parent).and_then(|directory| directory.sync_all()) {
        // Not an `Err`: the checked ISO is already visible under its name.
        log::error!(
            "{} is published, but syncing its directory failed and it may not survive a crash: {error}",
            target.display()
        );
        return Ok(Exit::Fatal);
    }
    log::info!("published {}", target.display());
    Ok(Exit::Ok)
}

/// `name` with hodd's environment and stderr.
fn launch(name: &str) -> Launch {
    let mut launch = Launch::new(name.into(), std::env::vars_os().collect());
    launch.stderr = Stdio::Inherit;
    launch
}

fn reader(iso: &Path, args: &[&str]) -> Launch {
    let mut launch = launch("xorriso");
    // ReaR locates the recovery medium by filesystem label.
    launch.args = [
        "-no_rc",
        "-report_about",
        "WARNING",
        "-assert_volid",
        "REAR-ISO",
        "FAILURE",
        "-indev",
    ]
    .map(Into::into)
    .into();
    launch.args.push(iso.into());
    launch.args.extend(args.iter().map(Into::into));
    launch
}

fn reap() -> Reap {
    Reap {
        bound: Duration::from_secs(10),
        ceiling: Deadline::never(),
    }
}

fn spawn(launch: Launch, name: &str) -> Result<ContainedChild> {
    platform::spawn(launch).with_context(|| format!("starting {name}"))
}

/// Waits for a readback process. It holds nothing worth a graceful stop.
fn finish(child: ContainedChild, name: &str, limit: Deadline) -> Result<()> {
    match child.supervise(limit, &reap(), None, OnInterrupt::Stop, || Ok(())) {
        ChildOutcome::Exited(status, _) => {
            ensure!(status.success(), "{name} failed ({status})");
            Ok(())
        }
        ChildOutcome::NotStarted(e, gone) => {
            if let Err(unconfirmed) = gone {
                log::warn!("{name} {unconfirmed}");
            }
            Err(e).with_context(|| format!("starting {name}"))
        }
        ChildOutcome::Stopped { reason, gone, .. } => {
            if let Err(unconfirmed) = gone {
                log::warn!("{name} {unconfirmed}");
            }
            match reason {
                ChildStop::Interrupt => bail!("{name} stopped by interrupt"),
                ChildStop::Deadline(cutoff) => bail!("{name} stopped by {cutoff}"),
                ChildStop::WaitFailed(e) => Err(e).with_context(|| format!("waiting for {name}")),
            }
        }
    }
}

fn verify(iso: &Path, stage: &Path, firmware: Firmware) -> Result<()> {
    // Supervision does not drain output. A file avoids stalling xorriso on a full pipe.
    let catalog = stage.join("catalog");
    let output =
        File::create(&catalog).with_context(|| format!("creating {}", catalog.display()))?;
    let mut catalog_reader = reader(iso, &["-report_el_torito", "plain"]);
    catalog_reader.stdout = output.into();
    let report = spawn(catalog_reader, "xorriso")?;
    finish(report, "xorriso", Deadline::never()).context("reading ISO boot catalog")?;
    let report = fs::read(&catalog).with_context(|| format!("reading {}", catalog.display()))?;
    ensure!(
        firmware.boots(&String::from_utf8_lossy(&report)),
        "the ISO has no bootable {} entry, which this host's firmware needs",
        firmware.platform()
    );

    // Stream directly from the ISO. Waiting for tar first relies on xorriso starting no
    // helper that holds the pipe open, so that its exit ends tar's input.
    let mut backup_reader = reader(
        iso,
        &[
            "-osirrox",
            "on",
            "-concat",
            "overwrite",
            "-",
            "/backup/backup.tar.gz",
            "--",
        ],
    );
    backup_reader.stdout = Stdio::Piped;
    let mut read = spawn(backup_reader, "xorriso")?;
    let pipe = read.take_stdout().context("backup pipe")?;
    let mut tar = launch("tar");
    tar.args = ["--ignore-zeros", "-tzf", "-"].map(Into::into).into();
    tar.stdin = pipe.into();
    let check = spawn(tar, "tar").and_then(|tar| finish(tar, "tar", Deadline::never()));
    // After a tar failure, allow xorriso time to report its own status.
    let limit = if check.is_ok() {
        Deadline::never()
    } else {
        Deadline::after(Instant::now(), Duration::from_secs(5))
    };
    // Check both processes: tar can accept a stream that xorriso failed to finish.
    match (check, finish(read, "xorriso", limit)) {
        (Ok(()), Ok(())) => Ok(()),
        (Err(e), Ok(())) | (Ok(()), Err(e)) => Err(e.context("embedded backup failed readback")),
        (Err(tar), Err(xorriso)) => {
            bail!("embedded backup failed readback: {tar:#}; {xorriso:#}")
        }
    }
}

#[cfg(test)]
mod tests {
    use hodd_test_fixture::TestDir;

    use super::*;

    fn backend(script: &str) -> Command {
        let mut cmd = Command::new("bash");
        cmd.args(["-ec", script, "rear"]);
        cmd
    }

    #[test]
    fn iso_rejects_invalid_paths_before_capture() -> Result<()> {
        let dir = TestDir::new()?;
        let existing = dir.path().join("existing.iso");
        fs::write(&existing, b"keep")?;
        let unsafe_dir = dir.path().join("bad path");
        fs::create_dir(&unsafe_dir)?;
        let marker = dir.path().join("started");
        for path in [
            PathBuf::from("relative.iso"),
            dir.path().join("wrong.img"),
            unsafe_dir.join("host.iso"),
            existing.clone(),
        ] {
            let mut rear = backend("touch \"$MARKER\"");
            rear.env("MARKER", &marker);
            assert!(capture(&path, &mut rear, Command::status, Firmware::Bios).is_err());
        }
        assert!(!marker.exists());
        assert_eq!(fs::read(existing)?, b"keep");
        Ok(())
    }

    #[test]
    fn iso_failure_leaves_no_output() -> Result<()> {
        let dir = TestDir::new()?;
        let target = dir.path().join("host.iso");
        for script in [
            "touch \"$TMPDIR/hodd.iso\"; exit 7",
            "exit 0",
            "touch \"$TMPDIR/hodd.iso\"",
        ] {
            let mut rear = backend(script);
            assert!(capture(&target, &mut rear, Command::status, Firmware::Bios).is_err());
            assert_eq!(fs::read_dir(dir.path())?.count(), 0);
        }
        Ok(())
    }

    /// Replays how ReaR 2.9 carries tar options from capture to the rescue system.
    #[test]
    fn iso_xattr_pattern_survives_the_rescue_config() -> Result<()> {
        let dir = TestDir::new()?;
        fs::write(dir.path().join("local.conf"), CONFIG)?;
        let script = r#"
            shopt -s nullglob extglob
            Error() { :; }
            CONFIG_DIR=$1 WORKFLOW=$2
            BACKUP_PROG_OPTIONS=( --anchored )
            BACKUP_PROG_COMPRESS_OPTIONS=( --gzip )
            source "$CONFIG_DIR/local.conf"
            if [[ $WORKFLOW = mkbackup ]]; then
                BACKUP_PROG_OPTIONS+=( --xattrs --xattrs-include=security.capability )
                echo "BACKUP_PROG_OPTIONS=( ${BACKUP_PROG_OPTIONS[@]} )" >"$CONFIG_DIR/rescue.conf"
            else
                source "$CONFIG_DIR/rescue.conf"
            fi
            printf '%s\n' "${BACKUP_PROG_OPTIONS[@]}" "${BACKUP_PROG_COMPRESS_OPTIONS[@]}"
        "#;
        for workflow in ["mkbackup", "recover"] {
            let output = backend(script).arg(dir.path()).arg(workflow).output()?;
            assert!(output.status.success(), "{workflow}: {output:?}");
            assert_eq!(
                String::from_utf8(output.stdout)?
                    .lines()
                    .collect::<Vec<_>>(),
                [
                    "--anchored",
                    "--xattrs",
                    "--xattrs-include=security.capability",
                    "--gzip",
                    "--xattrs-include=*",
                ],
                "{workflow}"
            );
        }
        Ok(())
    }

    #[test]
    fn iso_needs_a_bootable_entry_for_the_host_firmware() {
        const HEADER: &str = "El Torito catalog  : 33  1\n\
            El Torito images   :   N  Pltf  B   Emul  Ld_seg  Hdpt  Ldsiz         LBA\n";
        const BIOS: &str =
            "El Torito boot img :   1  BIOS  y   none  0x0000  0x00      4         225\n";
        const UEFI: &str =
            "El Torito boot img :   2  UEFI  y   none  0x0000  0x00      4         229\n";
        const UEFI_OFF: &str =
            "El Torito boot img :   2  UEFI  n   none  0x0000  0x00      4         229\n";
        for (images, bios, uefi) in [
            (String::new(), false, false),
            (BIOS.to_owned(), true, false),
            (UEFI.to_owned(), false, true),
            (format!("{BIOS}{UEFI}"), true, true),
            (format!("{BIOS}{UEFI_OFF}"), true, false),
        ] {
            let report = format!("{HEADER}{images}");
            assert_eq!(Firmware::Bios.boots(&report), bios, "{report}");
            assert_eq!(Firmware::Uefi.boots(&report), uefi, "{report}");
        }
    }
}
