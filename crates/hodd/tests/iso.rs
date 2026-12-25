//! Publication and interrupts of `hodd iso`, against fake ReaR and xorriso programs on PATH.
#![cfg(target_os = "linux")]

use std::fs;
use std::os::unix::fs::PermissionsExt;
use std::os::unix::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, ExitStatus};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, ensure};
use hodd_test_fixture::TestDir;

/// Cleans up from an EXIT trap like ReaR, so "cleaning" needs one SIGTERM and "cleaned"
/// needs the absence of a second, which would end the trap early. It starts no lasting
/// child, and ends by itself once released or once its test directory is gone.
const SLOW_REAR: &str = r#"#!/bin/bash
released() { [[ -e $STATE/release || ! -d $STATE ]]; }
trap 'echo cleaning >>"$STATE/log"; until released; do sleep 0.05; done; echo cleaned >>"$STATE/log"' EXIT
while read -r name value; do
    [[ $name = SigBlk: ]] && echo "blocked $value" >>"$STATE/log"
done </proc/$$/status
echo "pid $$" >>"$STATE/log"
echo ready >>"$STATE/log"
until released; do sleep 0.05; done
"#;

const OUTPUT: &str = "host copy.iso";

struct Capture {
    child: Child,
    dir: TestDir,
}

impl Drop for Capture {
    fn drop(&mut self) {
        _ = fs::write(self.state("release"), "");
        _ = self.child.kill();
        _ = self.child.wait();
        eprint!("{}", self.stderr());
    }
}

impl Capture {
    fn start(programs: &[(&str, &str)], blocked: bool) -> Result<Self> {
        let dir = TestDir::new()?;
        for name in ["bin", "state", "out"] {
            fs::create_dir(dir.path().join(name))?;
        }
        for (name, script) in programs {
            let path = dir.path().join("bin").join(name);
            fs::write(&path, script)?;
            fs::set_permissions(&path, fs::Permissions::from_mode(0o755))?;
        }
        let mut path = dir.path().join("bin").into_os_string();
        path.push(":");
        path.push(std::env::var_os("PATH").context("PATH")?);
        let mut hodd = Command::new(env!("CARGO_BIN_EXE_hodd"));
        hodd.args(["iso", "--output"])
            .arg(dir.path().join("out").join(OUTPUT))
            .stderr(fs::File::create(dir.path().join("state/stderr"))?)
            .env("PATH", path)
            .env("STATE", dir.path().join("state"))
            .process_group(0);
        if blocked {
            // SAFETY: the closure only makes async-signal-safe calls on its own set.
            unsafe {
                hodd.pre_exec(|| {
                    let mut set: libc::sigset_t = std::mem::zeroed();
                    libc::sigemptyset(&raw mut set);
                    libc::sigaddset(&raw mut set, libc::SIGINT);
                    libc::sigaddset(&raw mut set, libc::SIGTERM);
                    match libc::pthread_sigmask(
                        libc::SIG_BLOCK,
                        &raw const set,
                        std::ptr::null_mut(),
                    ) {
                        0 => Ok(()),
                        error => Err(std::io::Error::from_raw_os_error(error)),
                    }
                });
            }
        }
        let child = hodd.spawn()?;
        Ok(Self { child, dir })
    }

    fn state(&self, name: &str) -> PathBuf {
        self.dir.path().join("state").join(name)
    }

    fn log(&self) -> String {
        fs::read_to_string(self.state("log")).unwrap_or_default()
    }

    fn stderr(&self) -> String {
        fs::read_to_string(self.state("stderr")).unwrap_or_default()
    }

    /// The value the fake ReaR logged after `name`.
    fn logged(&self, name: &str) -> Result<String> {
        self.log()
            .lines()
            .find_map(|line| line.strip_prefix(name)?.strip_prefix(' '))
            .map(str::to_owned)
            .with_context(|| format!("no {name} in the log"))
    }

    fn wait_for_log(&self, line: &str) -> Result<()> {
        poll(line, || {
            Ok(self.log().lines().any(|l| l == line).then_some(()))
        })
    }

    fn wait(&mut self) -> Result<ExitStatus> {
        poll("hodd exit", || Ok(self.child.try_wait()?))
    }

    fn pid(&self) -> libc::pid_t {
        self.child.id().cast_signed()
    }

    fn outputs(&self) -> Result<usize> {
        Ok(fs::read_dir(self.dir.path().join("out"))?.count())
    }
}

fn poll<T>(what: &str, mut check: impl FnMut() -> Result<Option<T>>) -> Result<T> {
    let started = Instant::now();
    loop {
        if let Some(value) = check()? {
            return Ok(value);
        }
        ensure!(
            started.elapsed() < Duration::from_secs(10),
            "waiting for {what}"
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

fn send(target: libc::pid_t, signal: libc::c_int) -> Result<()> {
    // SAFETY: target is an unreaped child of this test or its own process group.
    let result = unsafe { libc::kill(target, signal) };
    ensure!(
        result == 0,
        "signal {signal}: {}",
        std::io::Error::last_os_error()
    );
    Ok(())
}

fn interrupt_waits_for_cleanup(group: bool, signal: libc::c_int, blocked: bool) -> Result<()> {
    let mut capture = Capture::start(&[("rear", SLOW_REAR)], blocked)?;
    capture.wait_for_log("ready")?;
    let mask = u64::from_str_radix(&capture.logged("blocked")?, 16)?;
    for signal in [libc::SIGINT, libc::SIGTERM] {
        assert_eq!(mask & (1 << (signal - 1)), 0, "ReaR blocks signal {signal}");
    }
    let rear: libc::pid_t = capture.logged("pid")?.parse()?;
    // SAFETY: getpgid only queries the named process.
    let rear_group = unsafe { libc::getpgid(rear) };
    assert_eq!(rear_group, rear, "ReaR shares the terminal's process group");

    let pid = capture.pid();
    send(if group { -pid } else { pid }, signal)?;
    capture.wait_for_log("cleaning")?;
    ensure!(
        capture.child.try_wait()?.is_none(),
        "hodd left before ReaR finished cleaning"
    );
    fs::write(capture.state("release"), "")?;
    assert_eq!(capture.wait()?.code(), Some(130));
    let log = capture.log();
    assert_eq!(log.lines().last(), Some("cleaned"), "{log}");
    assert_eq!(capture.outputs()?, 0);
    Ok(())
}

#[test]
fn sigterm_waits_for_rear_cleanup() -> Result<()> {
    interrupt_waits_for_cleanup(false, libc::SIGTERM, false)
}

/// A terminal sends Ctrl-C to the whole foreground group.
#[test]
fn group_sigint_waits_for_rear_cleanup() -> Result<()> {
    interrupt_waits_for_cleanup(true, libc::SIGINT, false)
}

#[test]
fn interrupts_work_when_started_with_them_blocked() -> Result<()> {
    interrupt_waits_for_cleanup(false, libc::SIGTERM, true)
}

/// Two signals delivered back to back stop hodd at once, and ReaR is still told to stop
/// and completes its cleanup.
#[test]
fn hard_stop_still_lets_rear_clean_up() -> Result<()> {
    let mut capture = Capture::start(&[("rear", SLOW_REAR)], false)?;
    capture.wait_for_log("ready")?;
    let pid = capture.pid();
    send(pid, libc::SIGSTOP)?;
    poll("hodd stop", || {
        let mut status = 0;
        // SAFETY: status is writable and the child belongs to this test.
        let waited = unsafe { libc::waitpid(pid, &mut status, libc::WUNTRACED | libc::WNOHANG) };
        ensure!(waited >= 0, "{}", std::io::Error::last_os_error());
        Ok((waited == pid && libc::WIFSTOPPED(status)).then_some(()))
    })?;
    send(pid, libc::SIGINT)?;
    send(pid, libc::SIGTERM)?;
    send(pid, libc::SIGCONT)?;
    assert_eq!(capture.wait()?.code(), Some(130));
    capture.wait_for_log("cleaning")?;
    fs::write(capture.state("release"), "")?;
    capture.wait_for_log("cleaned")
}

/// A reader that stops producing without exiting is killed, not waited for.
#[test]
fn interrupt_stops_a_stalled_readback() -> Result<()> {
    let rear = "#!/bin/bash\necho image >\"$TMPDIR/hodd.iso\"\n";
    let xorriso = r#"#!/bin/bash
if [[ " $* " = *" -report_el_torito "* ]]; then
    echo "El Torito boot img :   1  BIOS  y   none  0x0000  0x00      4         225"
    echo "El Torito boot img :   2  UEFI  y   none  0x0000  0x00      4         229"
    exit 0
fi
echo ready >>"$STATE/log"
sleep 30
"#;
    let mut capture = Capture::start(&[("rear", rear), ("xorriso", xorriso)], false)?;
    capture.wait_for_log("ready")?;
    send(capture.pid(), libc::SIGTERM)?;
    assert_eq!(capture.wait()?.code(), Some(130));
    assert_eq!(capture.outputs()?, 0);
    Ok(())
}

/// The fake ISO is the embedded archive itself, and the fake xorriso reads it back.
#[test]
fn iso_is_read_back_before_publication() -> Result<()> {
    let rear = r#"#!/bin/bash
set -e
[[ $1 = -v && $2 = -c && $4 = mkbackup ]]
CONFIG_DIR=$3 WORKFLOW=mkbackup
source "$CONFIG_DIR/local.conf"
[[ $OUTPUT = ISO && $OUTPUT_URL = null && $ISO_DEFAULT = manual && $ISO_VOLID = REAR-ISO ]]
[[ $BACKUP = NETFS && $BACKUP_URL = iso:///backup ]]
[[ $ISO_DIR = "$TMPDIR" && $ISO_DIR = "${BACKUP_PROG_EXCLUDE[0]}" ]]
[[ $ISO_MKISOFS_BIN = */bin/xorrisofs ]]
iso=$ISO_DIR/$ISO_PREFIX.iso
tar czf "$iso" -C "$CONFIG_DIR" local.conf
chmod 644 "$iso"
case @CASE@ in
    corrupt) echo bad >"$iso" ;;
    race) echo keep >"$ISO_DIR/../host copy.iso" ;;
esac
"#;
    let xorriso = r#"#!/bin/bash
[[ " $* " = *" -assert_volid REAR-ISO FAILURE -indev "*"/hodd.iso "* ]] || exit 9
while [[ $1 != -indev ]]; do shift; done
iso=$2
case " $* " in
    *" -report_el_torito plain "*)
        echo "El Torito boot img :   1  BIOS  y   none  0x0000  0x00      4         225"
        echo "El Torito boot img :   2  UEFI  y   none  0x0000  0x00      4         229"
        [[ @CASE@ != catalog ]]
        ;;
    *" -osirrox on -concat overwrite - /backup/backup.tar.gz -- "*)
        cat "$iso"
        [[ @CASE@ != truncated ]]
        ;;
    *) exit 9 ;;
esac
"#;
    for (case, refusal) in [
        ("corrupt", Some("failed readback")),
        // The archive is whole, but xorriso reports a failure after writing it.
        ("truncated", Some("failed readback")),
        ("catalog", Some("reading ISO boot catalog")),
        ("race", Some("without overwrite")),
        ("good", None),
    ] {
        let rear = rear.replace("@CASE@", case);
        let xorriso = xorriso.replace("@CASE@", case);
        let mut capture = Capture::start(
            &[
                ("rear", &rear),
                ("xorriso", &xorriso),
                ("xorrisofs", "#!/bin/bash\nexit 9\n"),
            ],
            false,
        )?;
        let status = capture.wait()?;
        let stderr = capture.stderr();
        assert_eq!(status.success(), refusal.is_none(), "{case}: {stderr}");
        if let Some(refusal) = refusal {
            assert!(stderr.contains(refusal), "{case}: {stderr}");
        }
        let target = capture.dir.path().join("out").join(OUTPUT);
        match case {
            "race" => assert_eq!(fs::read(&target)?, b"keep\n"),
            "good" => assert_eq!(fs::metadata(&target)?.permissions().mode() & 0o777, 0o600),
            _ => {}
        }
        let expected = usize::from(matches!(case, "race" | "good"));
        assert_eq!(capture.outputs()?, expected, "{case}");
    }
    Ok(())
}
