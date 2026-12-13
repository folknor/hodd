//! OS interfaces and child supervision.
//!
//! Worker and hook startup puts the child and its descendants in a group that hodd
//! kills when supervision ends:
//!
//! - Windows: a job with `JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE`, whose non-inheritable
//!   handle the supervisor owns. Workers and hooks join their jobs at process creation.
//! - Unix: a new process group led by the child, killed with `SIGKILL`. Descendants that
//!   leave the group (`setsid`, `setpgid`) escape. A supervisor crash sends the group no
//!   signal; on Linux the direct child alone gets a parent-death `SIGKILL`.
//!
//! Neither covers work the child handed to a service, such as a SQL Server `BACKUP`.

#![allow(unsafe_code)]

use std::io;
use std::path::Path;
#[cfg(not(windows))]
use std::process::Command;
use std::process::ExitStatus;
#[cfg(not(windows))]
use std::process::{Child, ChildStderr, ChildStdin, ChildStdout};
use std::time::{Duration, Instant};

use crate::deadline::{Cutoff, Deadline};

#[cfg(windows)]
use self::win::{Child, Group};
#[cfg(windows)]
use std::io::{PipeReader as ChildStdout, PipeReader as ChildStderr, PipeWriter as ChildStdin};

pub enum ChildStop {
    /// The supervision deadline passed; the bound that set it.
    Deadline(Cutoff),
    Interrupt,
    WaitFailed(io::Error),
}

/// What an interrupt (Ctrl-C, SIGINT/SIGTERM, console close) does to a supervised child.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OnInterrupt {
    /// The child is stopped at once.
    Stop,
    /// The child runs on: cleanup work an interrupted run still owes. Only its own stop
    /// deadline, cut by a console close as soon as one is recorded, ends the wait; a
    /// repeated interrupt remains the process's hard stop.
    RunOn,
}

/// Proof that the direct child of a spawn is not running: it never started, or its exit
/// was observed. Only this module constructs it, so holding one is evidence, not a flag.
/// It says nothing about descendants (on Unix they can leave the group), so a consumer
/// that needs "no process of ours still reads" must also know the child starts none: the
/// worker reads every shadow path itself and spawns nothing.
#[derive(Debug)]
pub struct ChildGone(());

/// Why a stopped child's exit could not be confirmed. Its `Display` is the one rendering
/// for every caller, worker and hook alike: "<who> <this>".
pub enum Unconfirmed {
    /// The reap deadline passed after `waited`; `cutoff` names the bound that set it.
    TimedOut {
        waited: Duration,
        cutoff: Cutoff,
    },
    Failed(io::Error),
}

impl std::fmt::Display for Unconfirmed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::TimedOut { waited, cutoff } => write!(
                f,
                "exit unconfirmed after {:.1}s, cut by {cutoff}",
                waited.as_secs_f64()
            ),
            Self::Failed(e) => write!(f, "exit could not be confirmed: {e}"),
        }
    }
}

/// How long a killed child may take to exit: its own fixed `bound` from the kill, never
/// past `ceiling`, and never past a console close. The worker's ceiling is the run's
/// `max-runtime`, since VSS release and the after hooks wait on its exit; so is a
/// before-snapshot hook's. An after hook has none: it is stopped at `max-runtime` itself,
/// and its short reap is the fixed tail the task's backstop margin absorbs.
#[derive(Debug, Clone, Copy)]
pub struct Reap {
    pub bound: Duration,
    pub ceiling: Deadline,
}

impl Reap {
    fn deadline(&self, killed: Instant) -> Deadline {
        Deadline::after(killed, self.bound).min(self.ceiling)
    }
}

pub enum ChildOutcome {
    Exited(ExitStatus, ChildGone),
    Stopped {
        reason: ChildStop,
        gone: Result<ChildGone, Unconfirmed>,
    },
}

/// A failed worker or hook spawn.
pub struct SpawnError {
    pub error: io::Error,
    /// Whether a process from this spawn can still be running: none ever started, or
    /// its exit was observed after the kill, or neither could be confirmed.
    pub gone: Result<ChildGone, Unconfirmed>,
}

/// A child and the group that holds it and its descendants. Owning both keeps the
/// ordering rule in one place: the group is killed before the direct child is reaped, so
/// on Unix the group id cannot have been reused when it is signalled.
pub struct ContainedChild {
    child: Child,
    group: Group,
}

/// Spawns `cmd` with the child and its descendants contained (module docs).
#[cfg(not(windows))]
pub fn spawn_contained(cmd: &mut Command, reap: &Reap) -> Result<ContainedChild, SpawnError> {
    prepare(cmd);
    let spawn = cmd.spawn();
    let child = spawn.map_err(|error| SpawnError {
        error,
        gone: Ok(ChildGone(())),
    })?;
    let group = Group::adopt(&child);
    let mut child = child;
    match group {
        Ok(group) => Ok(ContainedChild { child, group }),
        Err(error) => {
            let gone = terminate_and_reap(&mut child, reap, None);
            Err(SpawnError { error, gone })
        }
    }
}

// Only the Command-based path can fail adoption after a child has started.
/// Starts `exe worker` with exactly `env` as its environment (the caller's allowlist).
pub fn spawn_worker(
    exe: &Path,
    env: &[(std::ffi::OsString, std::ffi::OsString)],
    #[cfg(not(windows))] reap: &Reap,
) -> Result<ContainedChild, SpawnError> {
    #[cfg(windows)]
    {
        win::spawn_worker(exe, env).map_err(|error| SpawnError {
            error,
            gone: Ok(ChildGone(())),
        })
    }
    #[cfg(not(windows))]
    {
        use std::process::Stdio;
        let mut cmd = Command::new(exe);
        cmd.arg("worker")
            .env_clear()
            .envs(env.iter().map(|(key, value)| (key, value)))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        spawn_contained(&mut cmd, reap)
    }
}

#[cfg(windows)]
pub fn spawn_hook(
    cmd: &std::process::Command,
    stdout: &std::fs::File,
    stderr: &std::fs::File,
) -> Result<ContainedChild, SpawnError> {
    win::spawn_hook(cmd, stdout, stderr).map_err(|error| SpawnError {
        error,
        gone: Ok(ChildGone(())),
    })
}

impl ContainedChild {
    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.child.stdin.take()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.stdout.take()
    }

    /// The worker's stderr, which the supervisor relays into the log.
    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.stderr.take()
    }

    /// Kills the group, then the direct child, and waits for its exit within `reap`.
    pub fn stop(self, reap: &Reap) -> Result<ChildGone, Unconfirmed> {
        self.stop_with_wait(reap, None)
    }

    fn stop_with_wait(
        mut self,
        reap: &Reap,
        watch: Option<&ProcessWait>,
    ) -> Result<ChildGone, Unconfirmed> {
        self.group.kill();
        terminate_and_reap(&mut self.child, reap, watch)
    }

    /// Waits for process exit, interrupt (per `on_interrupt`) or deadline, then stops the
    /// child as [`supervise_with_output`](Self::supervise_with_output) does.
    pub fn supervise(self, stop: Deadline, reap: &Reap, on_interrupt: OnInterrupt) -> ChildOutcome {
        self.supervise_inner(stop, reap, None, on_interrupt, || Ok(()))
    }

    /// Waits for process exit, interrupt, output, or deadline. The group is killed
    /// before the exit status is collected, so its Unix group id is still pinned.
    pub fn supervise_with_output(
        self,
        stop: Deadline,
        reap: &Reap,
        output: Option<&Wake>,
        drain: impl FnMut() -> io::Result<()>,
    ) -> ChildOutcome {
        self.supervise_inner(stop, reap, output, OnInterrupt::Stop, drain)
    }

    fn supervise_inner(
        mut self,
        stop: Deadline,
        reap: &Reap,
        output: Option<&Wake>,
        on_interrupt: OnInterrupt,
        mut drain: impl FnMut() -> io::Result<()>,
    ) -> ChildOutcome {
        let watch = match ProcessWait::new(&self.child) {
            Ok(watch) => watch,
            Err(error) => {
                return ChildOutcome::Stopped {
                    reason: ChildStop::WaitFailed(error),
                    gone: self.stop(reap),
                };
            }
        };
        let reason = loop {
            let drained = drain();
            match exited_unreaped(&mut self.child) {
                Ok(true) => {
                    self.group.kill();
                    // The exit was observed, so this returns at once. A failed wait loses
                    // the status, not the observation: the child is still known dead.
                    return match self.child.wait() {
                        Ok(status) => ChildOutcome::Exited(status, ChildGone(())),
                        Err(e) => ChildOutcome::Stopped {
                            reason: ChildStop::WaitFailed(e),
                            gone: Ok(ChildGone(())),
                        },
                    };
                }
                Ok(false) => {}
                Err(e) => {
                    // The wait premise failed (on Unix, ECHILD: someone else reaped it),
                    // so the group id may already name another group.
                    self.group.disarm();
                    break ChildStop::WaitFailed(e);
                }
            }
            // A child stopped by an interrupt keeps its plain bound: a close is itself an
            // interrupt and stops it below, labelled as one. A child that runs on re-reads
            // the close every pass; the close's wake brings the wait back here.
            let stop_now = match on_interrupt {
                OnInterrupt::Stop => stop,
                OnInterrupt::RunOn => stop.live(),
            };
            let remaining = match stop_now.remaining(Instant::now()) {
                Ok(remaining) => remaining,
                Err(cutoff) => break ChildStop::Deadline(cutoff),
            };
            if on_interrupt == OnInterrupt::Stop && interrupt_requested() {
                break ChildStop::Interrupt;
            }
            if let Err(error) = drained.and_then(|()| wait_ready(Some(&watch), output, remaining)) {
                break ChildStop::WaitFailed(error);
            }
        };
        ChildOutcome::Stopped {
            reason,
            gone: self.stop_with_wait(reap, Some(&watch)),
        }
    }
}

#[cfg(unix)]
impl Drop for ContainedChild {
    fn drop(&mut self) {
        // Stop and supervision disarm the group before reaping. On an early drop,
        // check that the leader is still waitable before signalling its group.
        if self.group.pgid.is_some() && exited_unreaped(&mut self.child).is_ok() {
            self.group.kill();
            _ = self.child.try_wait();
        }
    }
}

/// Kills the direct child and waits for its exit within `reap`, cut by a console close
/// recorded before or during the wait; every stop path reaps here. The exit is checked at
/// least once, even when the deadline has already passed.
fn terminate_and_reap(
    child: &mut Child,
    reap: &Reap,
    watch: Option<&ProcessWait>,
) -> Result<ChildGone, Unconfirmed> {
    let start = Instant::now();
    let deadline = reap.deadline(start);
    // A concurrent exit can make kill fail. Confirm exit through try_wait.
    _ = child.kill();
    let owned_watch;
    let watch = match watch {
        Some(watch) => Ok(watch),
        None => {
            owned_watch = ProcessWait::new(child);
            owned_watch.as_ref()
        }
    };
    loop {
        if child.try_wait().map_err(Unconfirmed::Failed)?.is_some() {
            return Ok(ChildGone(()));
        }
        let now = Instant::now();
        let remaining = deadline
            .live()
            .remaining(now)
            .map_err(|cutoff| Unconfirmed::TimedOut {
                waited: now - start,
                cutoff,
            })?;
        let watch = watch.as_ref().map_err(|error| {
            Unconfirmed::Failed(io::Error::new(error.kind(), error.to_string()))
        })?;
        wait_ready(Some(*watch), None, remaining).map_err(Unconfirmed::Failed)?;
    }
}

/// A coalescing, nonblocking wakeup. Producers publish their state before notifying.
#[cfg(unix)]
pub struct Wake {
    read: std::os::unix::net::UnixStream,
    write: std::os::unix::net::UnixStream,
}

#[cfg(unix)]
impl Wake {
    pub fn new() -> io::Result<Self> {
        let (read, write) = std::os::unix::net::UnixStream::pair()?;
        read.set_nonblocking(true)?;
        write.set_nonblocking(true)?;
        Ok(Self { read, write })
    }

    pub fn notify(&self) {
        use std::os::fd::AsRawFd;
        let byte = 1u8;
        loop {
            // SAFETY: live socket and a readable byte. write is async-signal-safe.
            if unsafe { libc::write(self.write.as_raw_fd(), (&raw const byte).cast(), 1) } >= 0
                || io::Error::last_os_error().kind() != io::ErrorKind::Interrupted
            {
                // A full socket already has a pending wakeup.
                return;
            }
        }
    }

    fn clear(&self) {
        use std::io::Read;
        // One bounded read. Any additional bytes keep the socket readable.
        _ = (&self.read).read(&mut [0; 4096]);
    }
}

#[cfg(windows)]
pub struct Wake(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl Wake {
    pub fn new() -> io::Result<Self> {
        use std::os::windows::io::{FromRawHandle, OwnedHandle};
        use windows_sys::Win32::System::Threading::CreateEventW;
        // SAFETY: creates an unnamed, non-inheritable, auto-reset event.
        let handle = unsafe { CreateEventW(std::ptr::null(), 0, 0, std::ptr::null()) };
        if handle.is_null() {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: the fresh handle is owned.
        Ok(Self(unsafe { OwnedHandle::from_raw_handle(handle) }))
    }

    pub fn notify(&self) {
        use std::os::windows::io::AsRawHandle;
        // SAFETY: the owned event is live.
        unsafe { windows_sys::Win32::System::Threading::SetEvent(self.0.as_raw_handle()) };
    }
}

#[cfg(not(any(unix, windows)))]
pub struct Wake;

#[cfg(not(any(unix, windows)))]
impl Wake {
    pub fn new() -> io::Result<Self> {
        Ok(Self)
    }

    pub fn notify(&self) {}
}

/// A missing pidfd selects bounded polling through supervision and reap.
#[cfg(target_os = "linux")]
struct ProcessWait(Option<std::os::fd::OwnedFd>);

#[cfg(target_os = "linux")]
impl ProcessWait {
    fn new(child: &Child) -> io::Result<Self> {
        Ok(Self(match Self::open_pidfd(child) {
            Ok(fd) => Some(fd),
            Err(err) => {
                log::warn!(
                    "pidfd_open for child {} failed, polling for exit: {err}",
                    child.id()
                );
                None
            }
        }))
    }

    fn open_pidfd(child: &Child) -> io::Result<std::os::fd::OwnedFd> {
        use std::os::fd::FromRawFd;
        // SAFETY: the unreaped child still owns this pid. Flags must be zero.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, libc::c_long::from(child.id()), 0) };
        if fd < 0 {
            return Err(io::Error::last_os_error());
        }
        let fd = libc::c_int::try_from(fd).map_err(io::Error::other)?;
        // SAFETY: pidfd_open returned a fresh owned descriptor.
        Ok(unsafe { std::os::fd::OwnedFd::from_raw_fd(fd) })
    }
}

#[cfg(windows)]
struct ProcessWait(std::os::windows::io::OwnedHandle);

#[cfg(windows)]
impl ProcessWait {
    fn new(child: &Child) -> io::Result<Self> {
        use std::os::windows::io::AsHandle;
        child.as_handle().try_clone_to_owned().map(Self)
    }
}

#[cfg(not(any(target_os = "linux", windows)))]
struct ProcessWait;

#[cfg(not(any(target_os = "linux", windows)))]
impl ProcessWait {
    fn new(_: &Child) -> io::Result<Self> {
        Ok(Self)
    }
}

/// Waits for a wakeup until the next deadline. The caller checks the conditions again
/// after every wake, including an interrupted syscall or a rounded-up timer.
pub fn wait_for_output(output: &Wake, remaining: Duration) -> io::Result<()> {
    wait_ready(None, Some(output), remaining)
}

#[cfg(unix)]
fn wait_ready(
    child: Option<&ProcessWait>,
    output: Option<&Wake>,
    remaining: Duration,
) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let interrupt = interrupt_handler::wake();
    let fd = |wake: Option<&Wake>| wake.map_or(-1, |wake| wake.read.as_raw_fd());
    #[cfg(target_os = "linux")]
    let process_fd = child
        .and_then(|watch| watch.0.as_ref())
        .map_or(-1, AsRawFd::as_raw_fd);
    #[cfg(not(target_os = "linux"))]
    let process_fd = -1;
    let remaining = if child.is_some() && process_fd == -1 {
        remaining.min(Duration::from_millis(100))
    } else {
        remaining
    };
    let mut fds = [process_fd, fd(interrupt), fd(output)].map(|fd| libc::pollfd {
        fd,
        events: libc::POLLIN,
        revents: 0,
    });
    let millis = remaining.as_nanos().div_ceil(1_000_000);
    let timeout = libc::c_int::try_from(millis).unwrap_or(libc::c_int::MAX);
    // SAFETY: fds is a live array of three poll descriptors.
    if unsafe { libc::poll(fds.as_mut_ptr(), 3, timeout) } < 0 {
        let error = io::Error::last_os_error();
        if error.kind() != io::ErrorKind::Interrupted {
            return Err(error);
        }
    }
    for (entry, wake) in fds[1..].iter().zip([interrupt, output]) {
        if entry.revents != 0
            && let Some(wake) = wake
        {
            wake.clear();
        }
    }
    Ok(())
}

#[cfg(windows)]
fn wait_ready(
    child: Option<&ProcessWait>,
    output: Option<&Wake>,
    remaining: Duration,
) -> io::Result<()> {
    use std::os::windows::io::AsRawHandle;
    use windows_sys::Win32::Foundation::WAIT_FAILED;
    use windows_sys::Win32::System::Threading::WaitForMultipleObjects;
    let handles = [
        child.map(|child| child.0.as_raw_handle()),
        interrupt_handler::wake().map(|wake| wake.0.as_raw_handle()),
        output.map(|wake| wake.0.as_raw_handle()),
    ];
    let mut active = [std::ptr::null_mut(); 3];
    let mut count = 0;
    for handle in handles.into_iter().flatten() {
        active[count] = handle;
        count += 1;
    }
    let millis = remaining.as_nanos().div_ceil(1_000_000);
    let timeout = u32::try_from(millis).unwrap_or(u32::MAX).min(u32::MAX - 1);
    let count = u32::try_from(count).map_err(io::Error::other)?;
    // SAFETY: the first count handles are live and the array outlives the wait.
    if unsafe { WaitForMultipleObjects(count, active.as_ptr(), 0, timeout) } == WAIT_FAILED {
        return Err(io::Error::last_os_error());
    }
    Ok(())
}

#[cfg(not(any(unix, windows)))]
fn wait_ready(_: Option<&ProcessWait>, _: Option<&Wake>, remaining: Duration) -> io::Result<()> {
    std::thread::sleep(remaining.min(Duration::from_millis(100)));
    Ok(())
}

#[cfg(unix)]
fn prepare(cmd: &mut Command) {
    use std::os::unix::process::CommandExt;
    cmd.process_group(0);
    // Linux: the child gets SIGKILL when the spawning thread dies, so a supervisor hard
    // stop (a second SIGINT/SIGTERM, `_exit(130)`) does not orphan a worker that could
    // publish after the next run reconciled it. The spawning thread is the supervisor's
    // main thread, which lives for the whole supervision. Only the direct child: hook
    // descendants and setuid executables (which clear the setting) can survive.
    #[cfg(target_os = "linux")]
    {
        // SAFETY: getpid is a plain syscall, taken before the fork.
        let parent = unsafe { libc::getpid() };
        // SAFETY: the closure only makes async-signal-safe syscalls.
        unsafe {
            cmd.pre_exec(move || {
                if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
                    return Err(io::Error::last_os_error());
                }
                // The parent may have died before prctl took effect.
                if libc::getppid() != parent {
                    // No allocation after fork: a raw errno, ESRCH for "parent gone".
                    return Err(io::Error::from_raw_os_error(libc::ESRCH));
                }
                Ok(())
            });
        }
    }
}

/// Whether the child has exited, without reaping it: until it is reaped its pid pins the
/// process group id, so the group can still be signalled safely.
#[cfg(unix)]
fn exited_unreaped(child: &mut Child) -> io::Result<bool> {
    let pid = libc::id_t::from(child.id());
    loop {
        // SAFETY: zeroed siginfo is a valid out-buffer; si_pid stays 0 when no child has
        // changed state.
        let mut info: libc::siginfo_t = unsafe { std::mem::zeroed() };
        // SAFETY: valid pointer; WNOWAIT leaves the child waitable for std.
        let r = unsafe {
            libc::waitid(
                libc::P_PID,
                pid,
                &raw mut info,
                libc::WEXITED | libc::WNOHANG | libc::WNOWAIT,
            )
        };
        if r == 0 {
            // SAFETY: waitid filled the structure for a child event or left it zeroed.
            return Ok(unsafe { info.si_pid() } != 0);
        }
        let e = io::Error::last_os_error();
        if e.kind() != io::ErrorKind::Interrupted {
            return Err(e);
        }
    }
}

/// The child's process group (Unix). `pgid` is cleared once the group was signalled, or
/// when it must not be: see [`ContainedChild`].
#[cfg(unix)]
struct Group {
    pgid: Option<libc::pid_t>,
}

#[cfg(unix)]
impl Group {
    fn adopt(child: &Child) -> io::Result<Self> {
        let pgid = libc::pid_t::try_from(child.id()).map_err(io::Error::other)?;
        Ok(Self { pgid: Some(pgid) })
    }

    /// Only called while the leader is unreaped, so the id is still this group's.
    fn kill(&mut self) {
        let Some(pgid) = self.pgid.take() else {
            return;
        };
        // SAFETY: plain syscall. ESRCH means the group is already empty.
        if unsafe { libc::killpg(pgid, libc::SIGKILL) } != 0 {
            let e = io::Error::last_os_error();
            if e.raw_os_error() != Some(libc::ESRCH) {
                log::warn!("could not kill process group {pgid}: {e}");
            }
        }
    }

    fn disarm(&mut self) {
        self.pgid = None;
    }
}

#[cfg(all(test, unix))]
#[expect(clippy::unwrap_used, reason = "the test panics on any setup failure")]
mod tests {
    use std::io::Read;
    use std::os::fd::OwnedFd;
    use std::os::unix::net::UnixStream;
    use std::process::Stdio;

    use super::*;

    #[test]
    fn dropping_child_kills_its_process_group() {
        let (mut reader, writer) = UnixStream::pair().unwrap();
        let timeout = Duration::from_secs(5);
        reader.set_read_timeout(Some(timeout)).unwrap();
        let mut cmd = Command::new("sh");
        cmd.args(["-c", "sh -c 'printf x; exec sleep 30' & wait"])
            .stdout(Stdio::from(OwnedFd::from(writer)));
        let reap = Reap {
            bound: timeout,
            ceiling: Deadline::after(Instant::now(), timeout),
        };
        let child = spawn_contained(&mut cmd, &reap).unwrap_or_else(|e| panic!("{}", e.error));
        drop(cmd);

        // The descendant writes the marker and keeps stdout open during sleep.
        let mut marker = [0];
        reader.read_exact(&mut marker).unwrap();
        assert_eq!(marker, [b'x']);
        drop(child);
        assert_eq!(reader.read(&mut marker).unwrap(), 0);
    }
}

/// Windows keeps the exit status in the process handle, so observing the exit
/// here pins nothing that matters; the job handle names the group.
#[cfg(windows)]
fn exited_unreaped(child: &mut Child) -> io::Result<bool> {
    child.try_wait().map(|s| s.is_some())
}

#[cfg(not(any(unix, windows)))]
fn prepare(_cmd: &mut Command) {}

#[cfg(not(any(unix, windows)))]
fn exited_unreaped(child: &mut Child) -> io::Result<bool> {
    child.try_wait().map(|s| s.is_some())
}

/// No grouping exists here: only the direct child is killed.
#[cfg(not(any(unix, windows)))]
struct Group;

#[cfg(not(any(unix, windows)))]
impl Group {
    fn adopt(_child: &Child) -> io::Result<Self> {
        Ok(Self)
    }

    fn kill(&mut self) {}

    fn disarm(&mut self) {}
}

/// Privileges are a Windows concept. Off Windows there are no failures to report.
#[cfg(not(windows))]
pub fn enable_privileges(names: &[String]) -> Vec<String> {
    let _ = names;
    Vec::new()
}

/// The raw `REG_MULTI_SZ` values of `FilesNotToBackup`. None off Windows.
#[cfg(not(windows))]
pub fn files_not_to_backup(_warn: impl FnMut(String)) -> std::io::Result<Vec<Vec<u16>>> {
    Ok(Vec::new())
}

/// The host directories host-rooted exclusions hang off. None off Windows.
#[cfg(not(windows))]
pub fn exclude_host_paths(_warn: impl FnMut(String)) -> hodd_source::ExcludeHostPaths {
    hodd_source::ExcludeHostPaths::default()
}

/// The machine folders FilesNotToBackup `%VAR%` references expand to. None off Windows.
#[cfg(not(windows))]
pub fn machine_folders(windows_directory: Option<&str>) -> hodd_source::fntb::MachineFolders {
    let _ = windows_directory;
    hodd_source::fntb::MachineFolders::default()
}

/// Expands only Windows directory variables in a ProfileImagePath template.
#[cfg(any(windows, test))]
fn expand_profile_path(template: &str, windows_directory: Option<&str>) -> anyhow::Result<String> {
    use hodd_source::fntb::{MachineFolders, expand_env};

    expand_env(template, |name| {
        let value = if name.eq_ignore_ascii_case("SystemDrive") {
            windows_directory.and_then(MachineFolders::system_drive_of)
        } else if name.eq_ignore_ascii_case("SystemRoot") || name.eq_ignore_ascii_case("windir") {
            windows_directory.map(str::to_owned)
        } else {
            anyhow::bail!("unsupported profile path variable %{name}%");
        };
        value.ok_or_else(|| anyhow::anyhow!("profile path variable %{name}% is unavailable"))
    })
}

#[cfg(test)]
mod profile_path_tests {
    use super::expand_profile_path;

    #[test]
    fn expands_windows_variables_from_the_supplied_directory() -> anyhow::Result<()> {
        let windows = Some(r"D:\Windows");
        assert_eq!(
            expand_profile_path(r"%sYsTeMdRiVe%\Users\Alice", windows)?,
            r"D:\Users\Alice"
        );
        for name in ["SystemRoot", "windir"] {
            assert_eq!(
                expand_profile_path(&format!(r"%{name}%\Profiles\Alice"), windows)?,
                r"D:\Windows\Profiles\Alice"
            );
        }
        Ok(())
    }

    #[test]
    fn rejects_unsupported_or_unavailable_variables() {
        assert!(expand_profile_path(r"%USERPROFILE%\Alice", Some(r"D:\Windows")).is_err());
        assert!(expand_profile_path(r"%SystemDrive%\Users\Alice", None).is_err());
        assert!(expand_profile_path(r"%SystemDrive%\Users\Alice", Some("Windows")).is_err());
    }

    #[test]
    fn preserves_literal_percent_signs_without_a_windows_directory() -> anyhow::Result<()> {
        assert_eq!(
            expand_profile_path(r"E:\Profiles\Alice%%100%", None)?,
            r"E:\Profiles\Alice%100%"
        );
        Ok(())
    }
}

#[cfg(windows)]
pub use self::win::{enable_privileges, exclude_host_paths, files_not_to_backup, machine_folders};

/// The physical DNS host name, the one stock restic (Go's `os.Hostname`) records, so
/// hodd and restic agree on the host apart from case. Not `COMPUTERNAME`, the NetBIOS
/// name truncated to 15 characters, and not `ComputerNameDnsHostname`, which on a
/// cluster node can return the cluster's name and so merge the nodes' parent chains.
#[cfg(windows)]
pub fn machine_host_name() -> std::io::Result<String> {
    use windows_sys::Win32::System::SystemInformation::{
        ComputerNamePhysicalDnsHostname, GetComputerNameExW,
    };
    let mut len = 0u32;
    // SAFETY: a null buffer with length 0 only asks for the required length, which the
    // call writes to `len` (including the terminating NUL) while failing.
    unsafe {
        GetComputerNameExW(
            ComputerNamePhysicalDnsHostname,
            std::ptr::null_mut(),
            &mut len,
        )
    };
    let mut buf = vec![0u16; len as usize];
    // SAFETY: `buf` holds `len` u16s, the length the first call asked for; on success
    // the call sets `len` to the characters written, excluding the NUL.
    let ok =
        unsafe { GetComputerNameExW(ComputerNamePhysicalDnsHostname, buf.as_mut_ptr(), &mut len) };
    if ok == 0 {
        return Err(std::io::Error::last_os_error());
    }
    buf.truncate(len as usize);
    String::from_utf16(&buf).map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// The kernel's host name, which is what Go's `os.Hostname` reads on Linux.
#[cfg(not(windows))]
pub fn machine_host_name() -> std::io::Result<String> {
    std::fs::read_to_string("/proc/sys/kernel/hostname")
}

#[cfg(windows)]
mod win {
    //! Unproven until run on Windows.

    use std::ffi::{OsStr, OsString, c_void};
    use std::fs::File;
    use std::io::{self, PipeReader, PipeWriter};
    use std::os::windows::ffi::{OsStrExt, OsStringExt};
    use std::os::windows::io::{AsHandle, AsRawHandle, BorrowedHandle, FromRawHandle, OwnedHandle};
    use std::os::windows::process::ExitStatusExt;
    use std::path::{Path, PathBuf};
    use std::process::{Command, ExitStatus};
    use std::ptr::{null, null_mut};

    use windows_sys::Win32::Foundation::{
        CloseHandle, DUPLICATE_SAME_ACCESS, DuplicateHandle, ERROR_NOT_ALL_ASSIGNED, GetLastError,
        HANDLE, LUID, WAIT_OBJECT_0, WAIT_TIMEOUT,
    };
    use windows_sys::Win32::Security::{
        AdjustTokenPrivileges, LUID_AND_ATTRIBUTES, LookupPrivilegeValueW, SE_PRIVILEGE_ENABLED,
        TOKEN_ADJUST_PRIVILEGES, TOKEN_PRIVILEGES, TOKEN_QUERY,
    };
    use windows_sys::Win32::System::JobObjects::{
        CreateJobObjectW, JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE, JOBOBJECT_EXTENDED_LIMIT_INFORMATION,
        JobObjectExtendedLimitInformation, SetInformationJobObject,
    };
    use windows_sys::Win32::System::SystemInformation::{
        GetSystemDirectoryW, GetWindowsDirectoryW,
    };
    use windows_sys::Win32::System::Threading::{
        CREATE_NO_WINDOW, CREATE_UNICODE_ENVIRONMENT, CreateProcessW,
        DeleteProcThreadAttributeList, EXTENDED_STARTUPINFO_PRESENT, GetCurrentProcess,
        GetExitCodeProcess, INFINITE, InitializeProcThreadAttributeList, OpenProcessToken,
        PROC_THREAD_ATTRIBUTE_HANDLE_LIST, PROC_THREAD_ATTRIBUTE_JOB_LIST, PROCESS_CREATION_FLAGS,
        PROCESS_INFORMATION, STARTF_USESTDHANDLES, STARTUPINFOEXW, TerminateProcess,
        UpdateProcThreadAttribute, WaitForSingleObject,
    };

    pub(super) struct Child {
        process: OwnedHandle,
        pub(super) stdin: Option<PipeWriter>,
        pub(super) stdout: Option<PipeReader>,
        pub(super) stderr: Option<PipeReader>,
    }

    impl AsHandle for Child {
        fn as_handle(&self) -> BorrowedHandle<'_> {
            self.process.as_handle()
        }
    }

    impl Child {
        pub(super) fn kill(&mut self) -> io::Result<()> {
            // SAFETY: live process handle. The caller confirms exit independently.
            if unsafe { TerminateProcess(self.process.as_raw_handle(), 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        }

        pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
            self.wait_for_exit(0)
        }

        pub(super) fn wait(&mut self) -> io::Result<ExitStatus> {
            self.wait_for_exit(INFINITE)?
                .ok_or_else(|| io::Error::other("infinite process wait timed out"))
        }

        fn wait_for_exit(&self, timeout: u32) -> io::Result<Option<ExitStatus>> {
            let process = self.process.as_raw_handle();
            // SAFETY: live process handle with synchronize access.
            match unsafe { WaitForSingleObject(process, timeout) } {
                WAIT_OBJECT_0 => {
                    let mut code = 0;
                    // SAFETY: live process handle and writable exit code.
                    if unsafe { GetExitCodeProcess(process, &raw mut code) } == 0 {
                        return Err(io::Error::last_os_error());
                    }
                    Ok(Some(ExitStatus::from_raw(code)))
                }
                WAIT_TIMEOUT => Ok(None),
                _ => Err(io::Error::last_os_error()),
            }
        }
    }

    // Keep the pointer-aligned storage alive until the attribute list is deleted.
    struct AttributeList(Vec<usize>);

    impl AttributeList {
        fn as_mut_ptr(
            &mut self,
        ) -> windows_sys::Win32::System::Threading::LPPROC_THREAD_ATTRIBUTE_LIST {
            self.0.as_mut_ptr().cast()
        }
    }

    impl Drop for AttributeList {
        fn drop(&mut self) {
            // SAFETY: the list was successfully initialized and is deleted once.
            unsafe { DeleteProcThreadAttributeList(self.as_mut_ptr()) };
        }
    }

    fn inheritable(handle: HANDLE) -> io::Result<OwnedHandle> {
        let mut copy = null_mut();
        // SAFETY: the source handle is live in this process and copy is writable.
        let ok = unsafe {
            let process = GetCurrentProcess();
            DuplicateHandle(
                process,
                handle,
                process,
                &raw mut copy,
                0,
                1,
                DUPLICATE_SAME_ACCESS,
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: DuplicateHandle returned a fresh owned handle.
        Ok(unsafe { OwnedHandle::from_raw_handle(copy) })
    }

    pub(super) fn spawn_worker(
        exe: &Path,
        env: &[(OsString, OsString)],
    ) -> io::Result<super::ContainedChild> {
        let application = wide_string(exe.as_os_str())?;
        let command = command_line(exe.as_os_str(), [OsStr::new("worker")])?;
        let environment = environment_block(
            env.iter()
                .map(|(key, value)| (key.as_os_str(), value.as_os_str())),
        )?;
        // The supervisor uses separate threads for the job and output, so neither
        // stream needs overlapped I/O.
        let (stdin_read, stdin) = io::pipe()?;
        let (stdout, stdout_write) = io::pipe()?;
        let (stderr, stderr_write) = io::pipe()?;
        let mut child = spawn_in_job(
            &application,
            command,
            Some(&environment),
            None,
            [
                stdin_read.as_raw_handle(),
                stdout_write.as_raw_handle(),
                stderr_write.as_raw_handle(),
            ],
            // The worker shares the console and dies with its default handling.
            0,
        )
        .map_err(|error| {
            io::Error::new(error.kind(), format!("creating worker in its job: {error}"))
        })?;
        child.child.stdin = Some(stdin);
        child.child.stdout = Some(stdout);
        child.child.stderr = Some(stderr);
        Ok(child)
    }

    pub(super) fn spawn_hook(
        cmd: &Command,
        stdout: &File,
        stderr: &File,
    ) -> io::Result<super::ContainedChild> {
        let (application, command) = hook_command_line(cmd)?;
        let environment = environment_block(
            cmd.get_envs()
                .filter_map(|(key, value)| value.map(|value| (key, value))),
        )?;
        let cwd = cmd.get_current_dir().map(user_path).transpose()?;
        let stdin = File::open(r"\\.\NUL")?;
        // A console hook starts without hodd's console, so a Ctrl-C or close event on it
        // does not reach the hook by itself: hodd's supervision is the one stop path, and
        // an always-after hook can run on after an interrupt. GUI programs ignore the
        // flag, and a hook can still attach to a console itself.
        spawn_in_job(
            &application,
            command,
            Some(&environment),
            cwd.as_deref(),
            [
                stdin.as_raw_handle(),
                stdout.as_raw_handle(),
                stderr.as_raw_handle(),
            ],
            CREATE_NO_WINDOW,
        )
    }

    /// A `CREATE_UNICODE_ENVIRONMENT` block: entries sorted case-insensitively as
    /// Windows expects, each NUL-terminated, the block ended by one more NUL. An empty
    /// block is two NULs. The hook and worker allowlists and the hook context variable
    /// names are all ASCII, so ASCII case folding sorts them correctly.
    fn environment_block<'a>(
        vars: impl IntoIterator<Item = (&'a OsStr, &'a OsStr)>,
    ) -> io::Result<Vec<u16>> {
        let mut vars: Vec<_> = vars.into_iter().collect();
        vars.sort_unstable_by_key(|(key, _)| key.to_ascii_uppercase());
        let mut environment = Vec::new();
        for (key, value) in vars {
            let mut entry = wide_string(key)?;
            entry.pop();
            environment.extend(entry);
            environment.push(u16::from(b'='));
            environment.extend(wide_string(value)?);
        }
        if environment.is_empty() {
            environment.push(0);
        }
        environment.push(0);
        Ok(environment)
    }

    fn wide_string(value: &OsStr) -> io::Result<Vec<u16>> {
        let mut wide: Vec<_> = value.encode_wide().collect();
        if wide.contains(&0) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"));
        }
        wide.push(0);
        Ok(wide)
    }

    fn user_path(path: &Path) -> io::Result<Vec<u16>> {
        // CreateProcess and cmd.exe want DOS paths. Strip a verbatim prefix only if
        // normalizing the result preserves its spelling. That is a lexical guard: it does
        // not prove every consumer accepts the result (a long path still may not).
        let original = wide_string(path.as_os_str())?;
        let candidate = hodd_vss::path::dos_spelling(&original[..original.len() - 1])
            .map(|wide| OsString::from_wide(&wide));
        if let Some(candidate) = candidate
            && std::path::absolute(&candidate)
                .is_ok_and(|absolute| absolute.as_os_str() == candidate)
        {
            return wide_string(&candidate);
        }
        Ok(original)
    }

    fn system_directory(
        get: unsafe extern "system" fn(*mut u16, u32) -> u32,
    ) -> io::Result<PathBuf> {
        let mut wide = vec![0; 260];
        loop {
            let size = u32::try_from(wide.len()).map_err(io::Error::other)?;
            // SAFETY: the buffer has room for size UTF-16 code units.
            let len = unsafe { get(wide.as_mut_ptr(), size) };
            if len == 0 {
                return Err(io::Error::last_os_error());
            }
            if len < size {
                return Ok(PathBuf::from(OsString::from_wide(&wide[..len as usize])));
            }
            wide.resize(len as usize, 0);
        }
    }

    fn resolve_hook_program(cmd: &Command) -> io::Result<PathBuf> {
        let program = Path::new(cmd.get_program());
        let name = cmd.get_program().as_encoded_bytes();
        if name.is_empty() || name.ends_with(b"/") || name.ends_with(b"\\") {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                "program path has no file name",
            ));
        }
        if name.contains(&0) {
            return Err(io::Error::new(io::ErrorKind::InvalidInput, "embedded NUL"));
        }
        if name.iter().any(|unit| matches!(unit, b'/' | b'\\')) {
            if !name
                .last_chunk::<4>()
                .is_some_and(|suffix| suffix.eq_ignore_ascii_case(b".exe"))
            {
                let mut exe = program.as_os_str().to_owned();
                exe.push(".exe");
                let exe = PathBuf::from(exe);
                if exe.symlink_metadata().is_ok() {
                    return std::path::absolute(exe);
                }
            }
            return std::path::absolute(program);
        }

        // Match Command's lookup order. The hook's allowlisted PATH is normally
        // the parent PATH, but it is searched before the application directory.
        let child_path = cmd
            .get_envs()
            .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
            .and_then(|(_, value)| value);
        let parent_path = std::env::var_os("PATH");
        let app_dir = std::env::current_exe()
            .ok()
            .and_then(|exe| exe.parent().map(Path::to_owned));
        let dirs = child_path
            .into_iter()
            .flat_map(std::env::split_paths)
            .chain(app_dir)
            .chain(system_directory(GetSystemDirectoryW).ok())
            .chain(system_directory(GetWindowsDirectoryW).ok())
            .chain(
                parent_path
                    .as_deref()
                    .into_iter()
                    .flat_map(std::env::split_paths),
            );
        let mut name_with_extension = program.to_owned();
        if !name.contains(&b'.') {
            name_with_extension.set_extension("exe");
        }
        dirs.filter(|dir| !dir.as_os_str().is_empty())
            .map(|dir| dir.join(&name_with_extension))
            .find(|path| path.symlink_metadata().is_ok())
            .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "program not found"))
            .and_then(std::path::absolute)
    }

    fn hook_command_line(cmd: &Command) -> io::Result<(Vec<u16>, Vec<u16>)> {
        let program = resolve_hook_program(cmd)?;
        let application = user_path(&program)?;
        if program
            .extension()
            .is_some_and(|ext| ext.eq_ignore_ascii_case("bat") || ext.eq_ignore_ascii_case("cmd"))
        {
            let shell = system_directory(GetSystemDirectoryW)?.join("cmd.exe");
            return Ok((user_path(&shell)?, batch_command_line(&application, cmd)?));
        }
        Ok((
            application,
            command_line(cmd.get_program(), cmd.get_args())?,
        ))
    }

    // Match Command's native argv quoting. Backslashes are special only before
    // a double quote, including the closing quote added around an argument.
    fn command_line<'a>(
        program: &OsStr,
        args: impl IntoIterator<Item = &'a OsStr>,
    ) -> io::Result<Vec<u16>> {
        const QUOTE: u16 = b'"' as u16;
        const SLASH: u16 = b'\\' as u16;
        let mut command = vec![QUOTE];
        command.extend(program.encode_wide());
        command.push(QUOTE);
        for arg in args {
            command.push(u16::from(b' '));
            let wide = wide_string(arg)?;
            let quoted = arg.is_empty()
                || arg
                    .as_encoded_bytes()
                    .iter()
                    .any(|b| matches!(b, b' ' | b'\t'));
            if quoted {
                command.push(QUOTE);
            }
            let mut slashes = 0;
            for &unit in &wide[..wide.len() - 1] {
                match unit {
                    SLASH => slashes += 1,
                    QUOTE => {
                        command.extend(std::iter::repeat_n(SLASH, slashes + 1));
                        slashes = 0;
                    }
                    _ => slashes = 0,
                }
                command.push(unit);
            }
            if quoted {
                command.extend(std::iter::repeat_n(SLASH, slashes));
                command.push(QUOTE);
            }
        }
        command.push(0);
        Ok(command)
    }

    // Command also accepts batch files as the program. Keep its cmd.exe
    // switches and escaping for those hooks, separate from native argv quoting.
    fn batch_command_line(script: &[u16], cmd: &Command) -> io::Result<Vec<u16>> {
        const QUOTE: u16 = b'"' as u16;
        const SLASH: u16 = b'\\' as u16;
        let script = script.strip_suffix(&[0]).unwrap_or(script);
        let invalid = |message| io::Error::new(io::ErrorKind::InvalidInput, message);
        if script
            .iter()
            .any(|&c| c == QUOTE || c == u16::from(b'^') || c == u16::from(b'%'))
            || script.last() == Some(&SLASH)
        {
            return Err(invalid("invalid batch script path"));
        }
        let mut line: Vec<u16> = "cmd.exe /e:ON /v:OFF /d /c \"\"".encode_utf16().collect();
        line.extend_from_slice(script);
        line.push(QUOTE);
        for arg in cmd.get_args() {
            let bytes = arg.as_encoded_bytes();
            if bytes.iter().any(|b| matches!(b, 0 | b'\r' | b'\n')) {
                return Err(invalid("invalid batch script argument"));
            }
            let quoted = arg.is_empty()
                || bytes.ends_with(b"\\")
                || arg.to_string_lossy().chars().any(|c| {
                    c.is_control()
                        || (c.is_ascii()
                            && !c.is_ascii_alphanumeric()
                            && !r"#$*+-./:?@\_".contains(c))
                });
            line.push(u16::from(b' '));
            if quoted {
                line.push(QUOTE);
            }
            let mut slashes = 0;
            for unit in arg.encode_wide() {
                match unit {
                    SLASH => slashes += 1,
                    QUOTE => {
                        line.extend(std::iter::repeat_n(SLASH, slashes));
                        line.push(QUOTE);
                        slashes = 0;
                    }
                    _ => {
                        if unit == u16::from(b'%') {
                            // An empty cmd.exe substring expansion protects the literal percent.
                            line.extend("%%cd:~,".encode_utf16());
                        }
                        slashes = 0;
                    }
                }
                line.push(unit);
            }
            if quoted {
                line.extend(std::iter::repeat_n(SLASH, slashes));
                line.push(QUOTE);
            }
        }
        line.extend([QUOTE, 0]);
        Ok(line)
    }

    fn spawn_in_job(
        application: &[u16],
        mut command: Vec<u16>,
        environment: Option<&[u16]>,
        cwd: Option<&[u16]>,
        stdio: [HANDLE; 3],
        extra_flags: PROCESS_CREATION_FLAGS,
    ) -> io::Result<super::ContainedChild> {
        let group = create_job()?;
        let jobs = [group.job];
        // No spawn lock: the handle list below keeps every spawn through here from
        // inheriting another's duplicates. A spawn elsewhere in the process that asks
        // for unrestricted inheritance (std's Command) while these duplicates exist
        // could still pick them up; a lock here would not stop that either, since
        // std takes its own. Spawns that must not leak go through this function.
        let [stdin, stdout, stderr] = stdio;
        let child_stdin = inheritable(stdin)?;
        let child_stdout = inheritable(stdout)?;
        let child_stderr = inheritable(stderr)?;
        let handles = [
            child_stdin.as_raw_handle(),
            child_stdout.as_raw_handle(),
            child_stderr.as_raw_handle(),
        ];
        let mut size = 0;
        // SAFETY: the documented sizing call fails and writes the required size.
        unsafe { InitializeProcThreadAttributeList(null_mut(), 2, 0, &raw mut size) };
        if size == 0 {
            return Err(io::Error::last_os_error());
        }
        let mut storage = vec![0usize; size.div_ceil(size_of::<usize>())];
        // SAFETY: aligned, writable storage of the size reported above.
        if unsafe {
            InitializeProcThreadAttributeList(storage.as_mut_ptr().cast(), 2, 0, &raw mut size)
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        let mut attributes = AttributeList(storage);
        // SAFETY: the initialized list and job array live until the list is deleted.
        if unsafe {
            UpdateProcThreadAttribute(
                attributes.as_mut_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_JOB_LIST as usize,
                jobs.as_ptr().cast(),
                size_of_val(&jobs),
                null_mut(),
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        // The handle list requires real, inheritable handles and bInheritHandles = TRUE.
        // It shares the job's attribute list. Windows runtime verification of job
        // assignment and stdio-only inheritance with both attributes is still pending.
        // SAFETY: the list, array and owned handle duplicates live until list deletion.
        if unsafe {
            UpdateProcThreadAttribute(
                attributes.as_mut_ptr(),
                0,
                PROC_THREAD_ATTRIBUTE_HANDLE_LIST as usize,
                handles.as_ptr().cast(),
                size_of_val(&handles),
                null_mut(),
                null_mut(),
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }

        let mut startup = STARTUPINFOEXW::default();
        startup.StartupInfo.cb =
            u32::try_from(size_of::<STARTUPINFOEXW>()).map_err(io::Error::other)?;
        startup.StartupInfo.dwFlags = STARTF_USESTDHANDLES;
        startup.StartupInfo.hStdInput = handles[0];
        startup.StartupInfo.hStdOutput = handles[1];
        startup.StartupInfo.hStdError = handles[2];
        startup.lpAttributeList = attributes.as_mut_ptr();
        let mut process = PROCESS_INFORMATION::default();
        // SAFETY: the strings are NUL-terminated, command is writable, and all
        // attribute and stdio handles are live. Null environment and cwd inherit
        // those of the supervisor. The handle list limits inheritance to stdio.
        if unsafe {
            CreateProcessW(
                application.as_ptr(),
                command.as_mut_ptr(),
                null(),
                null(),
                1,
                CREATE_UNICODE_ENVIRONMENT | EXTENDED_STARTUPINFO_PRESENT | extra_flags,
                environment.map_or(null(), |block| block.as_ptr().cast()),
                cwd.map_or(null(), <[u16]>::as_ptr),
                (&raw const startup).cast(),
                &raw mut process,
            )
        } == 0
        {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: successful process creation returns two fresh owned handles.
        let (process, _thread) = unsafe {
            (
                OwnedHandle::from_raw_handle(process.hProcess),
                OwnedHandle::from_raw_handle(process.hThread),
            )
        };
        Ok(super::ContainedChild {
            child: Child {
                process,
                stdin: None,
                stdout: None,
                stderr: None,
            },
            group,
        })
    }

    /// The child's kill-on-close job. Closing the handle kills every process in it.
    pub(super) struct Group {
        job: HANDLE,
    }

    impl Drop for Group {
        fn drop(&mut self) {
            self.kill();
        }
    }

    impl Group {
        pub(super) fn kill(&mut self) {
            if !self.job.is_null() {
                // SAFETY: the job handle is owned and closed once. Closing terminates the job.
                unsafe { CloseHandle(self.job) };
                self.job = std::ptr::null_mut();
            }
        }

        /// The job handle names the group, so there is nothing to go stale.
        pub(super) fn disarm(&mut self) {}
    }

    fn create_job() -> std::io::Result<Group> {
        // SAFETY: default security (not inheritable), unnamed.
        let job = unsafe { CreateJobObjectW(std::ptr::null(), std::ptr::null()) };
        if job.is_null() {
            return Err(std::io::Error::last_os_error());
        }
        let guard = Group { job };
        // SAFETY: zeroed POD, then the one flag we need.
        let mut info: JOBOBJECT_EXTENDED_LIMIT_INFORMATION = unsafe { std::mem::zeroed() };
        info.BasicLimitInformation.LimitFlags = JOB_OBJECT_LIMIT_KILL_ON_JOB_CLOSE;
        let size = u32::try_from(size_of::<JOBOBJECT_EXTENDED_LIMIT_INFORMATION>())
            .map_err(std::io::Error::other)?;
        // SAFETY: `info` is the structure for this information class.
        let ok = unsafe {
            SetInformationJobObject(
                job,
                JobObjectExtendedLimitInformation,
                (&raw const info).cast::<c_void>(),
                size,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        Ok(guard)
    }

    /// Enables the named privileges (`SeBackupPrivilege`, ...) in the process token.
    /// Returns descriptions of failures for the worker's warning.
    // Windows runtime behavior, including successful calls with unassigned privileges,
    // is unproven here.
    pub fn enable_privileges(names: &[String]) -> Vec<String> {
        if names.is_empty() {
            return Vec::new();
        }
        let mut token: HANDLE = std::ptr::null_mut();
        // SAFETY: pseudo handle of the current process; `token` receives a handle.
        if unsafe {
            OpenProcessToken(
                GetCurrentProcess(),
                TOKEN_ADJUST_PRIVILEGES | TOKEN_QUERY,
                &raw mut token,
            )
        } == 0
        {
            let error = io::Error::last_os_error();
            return vec![format!("{} (OpenProcessToken: {error})", names.join(", "))];
        }
        let mut failed = Vec::new();
        for name in names {
            let wide: Vec<u16> = name.encode_utf16().chain(std::iter::once(0)).collect();
            let mut luid = LUID {
                LowPart: 0,
                HighPart: 0,
            };
            // SAFETY: NUL-terminated name, valid out-pointer.
            if unsafe { LookupPrivilegeValueW(std::ptr::null(), wide.as_ptr(), &raw mut luid) } == 0
            {
                let error = io::Error::last_os_error();
                failed.push(format!("{name} (LookupPrivilegeValueW: {error})"));
                continue;
            }
            let tp = TOKEN_PRIVILEGES {
                PrivilegeCount: 1,
                Privileges: [LUID_AND_ATTRIBUTES {
                    Luid: luid,
                    Attributes: SE_PRIVILEGE_ENABLED,
                }],
            };
            // SAFETY: valid token and privileges structure; no previous state requested.
            let ok = unsafe {
                AdjustTokenPrivileges(
                    token,
                    0,
                    &raw const tp,
                    0,
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            // SAFETY: reads the thread's last error right after the call.
            let status = unsafe { GetLastError() };
            if ok == 0 {
                let error = io::Error::from_raw_os_error(status.cast_signed());
                failed.push(format!("{name} (AdjustTokenPrivileges: {error})"));
            } else if status == ERROR_NOT_ALL_ASSIGNED {
                let error = io::Error::from_raw_os_error(status.cast_signed());
                failed.push(format!(
                    "{name} (privilege absent from process token: {error})"
                ));
            }
        }
        // SAFETY: owned token handle.
        unsafe { CloseHandle(token) };
        failed
    }

    /// Every value under
    /// `HKLM\SYSTEM\CurrentControlSet\Control\BackupRestore\FilesNotToBackup` whose type is
    /// `REG_MULTI_SZ` (or `REG_SZ` / `REG_EXPAND_SZ`, read the same way), as raw UTF-16.
    /// A missing key is no entries. Values above the read limit are skipped with a warning.
    pub fn files_not_to_backup(mut warn: impl FnMut(String)) -> std::io::Result<Vec<Vec<u16>>> {
        use windows_sys::Win32::Foundation::{
            ERROR_FILE_NOT_FOUND, ERROR_MORE_DATA, ERROR_NO_MORE_ITEMS, ERROR_SUCCESS,
        };
        use windows_sys::Win32::System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_READ, REG_EXPAND_SZ, REG_MULTI_SZ, REG_SZ, RegCloseKey,
            RegEnumValueW, RegOpenKeyExW,
        };

        let path: Vec<u16> =
            "SYSTEM\\CurrentControlSet\\Control\\BackupRestore\\FilesNotToBackup\0"
                .encode_utf16()
                .collect();
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: NUL-terminated subkey, valid out-pointer.
        let r =
            unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &raw mut key) };
        if r == ERROR_FILE_NOT_FOUND {
            return Ok(Vec::new());
        }
        if r != ERROR_SUCCESS {
            return Err(std::io::Error::from_raw_os_error(r.cast_signed()));
        }
        const MAX_VALUE_BYTES: usize = 16 * 1024 * 1024;
        let mut out = Vec::new();
        let mut result = Ok(());
        for index in 0u32.. {
            // Value names are at most 16,383 characters; data is read in a generous buffer
            // and retried larger on ERROR_MORE_DATA.
            let mut name = vec![0u16; 16_384];
            let mut data = vec![0u8; 64 * 1024];
            let r = loop {
                let mut name_len = u32::try_from(name.len()).unwrap_or(u32::MAX);
                let mut data_len = u32::try_from(data.len()).unwrap_or(u32::MAX);
                let mut kind = 0u32;
                // SAFETY: buffers sized as passed; open key.
                let r = unsafe {
                    RegEnumValueW(
                        key,
                        index,
                        name.as_mut_ptr(),
                        &raw mut name_len,
                        std::ptr::null(),
                        &raw mut kind,
                        data.as_mut_ptr(),
                        &raw mut data_len,
                    )
                };
                if r == ERROR_MORE_DATA && data.len() < MAX_VALUE_BYTES {
                    data.resize((data.len() * 4).min(MAX_VALUE_BYTES), 0);
                    continue;
                }
                if r == ERROR_SUCCESS && matches!(kind, REG_MULTI_SZ | REG_SZ | REG_EXPAND_SZ) {
                    let bytes = data.get(..data_len as usize).unwrap_or(&data);
                    let (pairs, _) = bytes.as_chunks::<2>();
                    out.push(pairs.iter().map(|&c| u16::from_le_bytes(c)).collect());
                }
                break r;
            };
            if r == ERROR_NO_MORE_ITEMS {
                break;
            }
            // The name buffer is sized for the registry limit. At the data cap,
            // skip this index. Windows enumeration after an oversized value is
            // unproven here.
            if r == ERROR_MORE_DATA {
                warn(format!(
                    "skipping FilesNotToBackup value at index {index}: exceeds 16 MiB"
                ));
                continue;
            }
            if r != ERROR_SUCCESS {
                result = Err(std::io::Error::from_raw_os_error(r.cast_signed()));
                break;
            }
        }
        // SAFETY: key opened above, closed once.
        unsafe { RegCloseKey(key) };
        result.map(|()| out)
    }

    /// Discovers each host directory independently so a failed read leaves the other
    /// exclusion anchors available.
    pub fn exclude_host_paths(mut warn: impl FnMut(String)) -> hodd_source::ExcludeHostPaths {
        use windows_sys::Win32::UI::Shell::FOLDERID_UserProfiles;

        let system_root = system_windows_directory()
            .map_err(|error| warn(format!("reading the system Windows directory: {error}")))
            .ok();
        // UserProfiles is the fixed, machine-wide profiles folder. The shell's result
        // for a relocated folder and an overridden SystemDrive is unproven on Windows here.
        let profiles_directory = known_folder(&FOLDERID_UserProfiles)
            .map_err(|error| warn(format!("reading FOLDERID_UserProfiles: {error}")))
            .ok();
        let profile_image_paths = profile_image_paths(system_root.as_deref(), warn);
        hodd_source::ExcludeHostPaths {
            system_root,
            profiles_directory,
            profile_image_paths,
        }
    }

    /// The machine folders FilesNotToBackup `%VAR%` references expand to, from the host's
    /// own records rather than this process's environment (which a scheduled task inherits
    /// and anyone can override): `SystemDrive` is the drive of `windows_directory` (the raw
    /// `GetSystemWindowsDirectoryW` result), the rest are the shell's known folders. hodd
    /// ships x64 only, so `FOLDERID_ProgramFiles` is the native folder.
    pub fn machine_folders(windows_directory: Option<&str>) -> hodd_source::fntb::MachineFolders {
        use windows_sys::Win32::UI::Shell::{
            FOLDERID_ProgramData, FOLDERID_ProgramFiles, FOLDERID_ProgramFilesX86,
        };
        let read_folder = |id: &windows_sys::core::GUID, name: &str| {
            known_folder(id)
                .map_err(|error| log::warn!("reading {name}: {error}"))
                .ok()
        };
        hodd_source::fntb::MachineFolders {
            system_drive: windows_directory
                .and_then(hodd_source::fntb::MachineFolders::system_drive_of),
            program_data: read_folder(&FOLDERID_ProgramData, "FOLDERID_ProgramData"),
            program_files: read_folder(&FOLDERID_ProgramFiles, "FOLDERID_ProgramFiles"),
            program_files_x86: read_folder(&FOLDERID_ProgramFilesX86, "FOLDERID_ProgramFilesX86"),
        }
    }

    /// The configured path of a known folder, without checking that it exists: an
    /// exclusion must still apply to a snapshot holding a folder the live volume lost.
    fn known_folder(id: &windows_sys::core::GUID) -> anyhow::Result<String> {
        use windows_sys::Win32::System::Com::CoTaskMemFree;
        use windows_sys::Win32::UI::Shell::{KF_FLAG_DONT_VERIFY, SHGetKnownFolderPath};

        let mut path: windows_sys::core::PWSTR = std::ptr::null_mut();
        // SAFETY: valid GUID pointer, null token (the machine's view), valid out-pointer.
        let hr = unsafe {
            SHGetKnownFolderPath(
                id,
                KF_FLAG_DONT_VERIFY.cast_unsigned(),
                std::ptr::null_mut(),
                &raw mut path,
            )
        };
        let out = if hr < 0 {
            Err(anyhow::anyhow!(
                "SHGetKnownFolderPath returned HRESULT 0x{:08x}",
                hr.cast_unsigned()
            ))
        } else if path.is_null() {
            Err(anyhow::anyhow!("SHGetKnownFolderPath returned a null path"))
        } else {
            // SAFETY: on success `path` is a NUL-terminated string the call allocated.
            let len = (0..).take_while(|&i| unsafe { *path.add(i) } != 0).count();
            // SAFETY: `len` characters precede the NUL.
            String::from_utf16(unsafe { std::slice::from_raw_parts(path, len) })
                .map_err(anyhow::Error::from)
        };
        // SAFETY: the call's allocation (or null) is freed once, on every outcome.
        unsafe { CoTaskMemFree(path.cast()) };
        out
    }

    const PROFILE_LIST: &str = "SOFTWARE\\Microsoft\\Windows NT\\CurrentVersion\\ProfileList";

    /// Reads each discovered ProfileImagePath, preserving successful reads when a
    /// subkey disappears or a value is malformed. Registry behavior is unproven here.
    fn profile_image_paths(
        windows_directory: Option<&str>,
        mut warn: impl FnMut(String),
    ) -> Vec<String> {
        use windows_sys::Win32::Foundation::{ERROR_NO_MORE_ITEMS, ERROR_SUCCESS};
        use windows_sys::Win32::System::Registry::{
            HKEY, HKEY_LOCAL_MACHINE, KEY_READ, RegCloseKey, RegEnumKeyExW, RegOpenKeyExW,
        };

        let path: Vec<u16> = PROFILE_LIST.encode_utf16().chain([0]).collect();
        let mut key: HKEY = std::ptr::null_mut();
        // SAFETY: NUL-terminated subkey, valid out-pointer.
        let r =
            unsafe { RegOpenKeyExW(HKEY_LOCAL_MACHINE, path.as_ptr(), 0, KEY_READ, &raw mut key) };
        if r != ERROR_SUCCESS {
            let error = io::Error::from_raw_os_error(r.cast_signed());
            warn(format!("opening HKLM\\{PROFILE_LIST}: {error}"));
            return Vec::new();
        }
        let mut sids = Vec::new();
        for index in 0u32.. {
            // Key names are at most 255 characters.
            let mut name = [0u16; 256];
            let mut len: u32 = 256;
            // SAFETY: buffer of `len` characters; open key; optional outputs null.
            let r = unsafe {
                RegEnumKeyExW(
                    key,
                    index,
                    name.as_mut_ptr(),
                    &raw mut len,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                    std::ptr::null_mut(),
                )
            };
            if r == ERROR_NO_MORE_ITEMS {
                break;
            }
            if r != ERROR_SUCCESS {
                // An enumeration failure can apply to the whole key. Keep the subkeys
                // already found and report where enumeration stopped.
                let error = io::Error::from_raw_os_error(r.cast_signed());
                warn(format!(
                    "enumerating HKLM\\{PROFILE_LIST} at index {index}: {error}"
                ));
                break;
            }
            match String::from_utf16(&name[..len as usize]) {
                Ok(sid) => sids.push(sid),
                Err(error) => warn(format!(
                    "decoding subkey of HKLM\\{PROFILE_LIST} at index {index}: {error}"
                )),
            }
        }
        // SAFETY: key opened above, closed once.
        unsafe { RegCloseKey(key) };
        let mut out = Vec::new();
        for sid in sids {
            let subkey = format!("{PROFILE_LIST}\\{sid}");
            match profile_list_value(&subkey, windows_directory) {
                Ok(path) if !out.contains(&path) => out.push(path),
                Ok(_) => {}
                Err(error) => warn(format!("reading HKLM\\{subkey}\\ProfileImagePath: {error}")),
            }
        }
        out
    }

    fn system_windows_directory() -> anyhow::Result<String> {
        use windows_sys::Win32::System::SystemInformation::GetSystemWindowsDirectoryW;

        let mut buf = vec![0u16; 260];
        loop {
            let size = u32::try_from(buf.len())?;
            // SAFETY: the buffer holds `size` characters.
            let n = unsafe { GetSystemWindowsDirectoryW(buf.as_mut_ptr(), size) } as usize;
            if n == 0 {
                return Err(io::Error::last_os_error().into());
            }
            if n < buf.len() {
                return Ok(String::from_utf16(&buf[..n])?);
            }
            // Too small: `n` is the required size including the NUL.
            buf.resize(n, 0);
        }
    }

    /// Reads the stored type and text so only REG_EXPAND_SZ is treated as a template.
    fn profile_list_value(subkey: &str, windows_directory: Option<&str>) -> anyhow::Result<String> {
        use windows_sys::Win32::Foundation::{ERROR_MORE_DATA, ERROR_SUCCESS};
        use windows_sys::Win32::System::Registry::{
            HKEY_LOCAL_MACHINE, REG_EXPAND_SZ, RRF_NOEXPAND, RRF_RT_REG_EXPAND_SZ, RRF_RT_REG_SZ,
            RegGetValueW,
        };

        let key: Vec<u16> = subkey.encode_utf16().chain([0]).collect();
        let value: Vec<u16> = "ProfileImagePath".encode_utf16().chain([0]).collect();
        let mut buf = vec![0u16; 512];
        loop {
            let mut bytes = u32::try_from(buf.len() * 2)?;
            let mut kind = 0;
            // SAFETY: NUL-terminated names and valid output pointers. RRF_NOEXPAND
            // suppresses Win32's automatic expansion of REG_EXPAND_SZ, which is
            // explicitly accepted alongside REG_SZ. This registry call is unproven here.
            let r = unsafe {
                RegGetValueW(
                    HKEY_LOCAL_MACHINE,
                    key.as_ptr(),
                    value.as_ptr(),
                    RRF_NOEXPAND | RRF_RT_REG_EXPAND_SZ | RRF_RT_REG_SZ,
                    &raw mut kind,
                    buf.as_mut_ptr().cast(),
                    &raw mut bytes,
                )
            };
            if r == ERROR_MORE_DATA && buf.len() < 32_768 {
                let required = (bytes as usize).div_ceil(2).max(buf.len() * 2);
                buf.resize(required.min(32_768), 0);
                continue;
            }
            if r != ERROR_SUCCESS {
                return Err(io::Error::from_raw_os_error(r.cast_signed()).into());
            }
            let chars = &buf[..bytes as usize / 2];
            let end = chars.iter().position(|&c| c == 0).unwrap_or(chars.len());
            let path = String::from_utf16(&chars[..end])?;
            return if kind == REG_EXPAND_SZ {
                super::expand_profile_path(&path, windows_directory)
            } else {
                Ok(path)
            };
        }
    }
}

pub use self::password_os::{
    create_private, create_private_dir_all, echo_off, lock_private, protect, unprotect,
};

/// Locks `file` (the lock file at `path`) without waiting.
fn try_lock_now(file: std::fs::File, path: &std::path::Path) -> anyhow::Result<std::fs::File> {
    match file.try_lock() {
        Ok(()) => Ok(file),
        Err(std::fs::TryLockError::WouldBlock) => {
            anyhow::bail!("{} is held by another writer", path.display())
        }
        Err(std::fs::TryLockError::Error(e)) => {
            Err(anyhow::Error::new(e).context(format!("locking {}", path.display())))
        }
    }
}

#[cfg(not(windows))]
mod password_os {
    use std::os::unix::fs::OpenOptionsExt;
    use std::path::Path;

    use anyhow::{Result, bail};

    pub fn unprotect(_blob: &[u8]) -> Result<zeroize::Zeroizing<Vec<u8>>> {
        bail!("password-format = \"dpapi\" needs Windows; use \"plain\" for tests")
    }

    pub fn protect(_data: &[u8]) -> Result<Vec<u8>> {
        bail!("password-format = \"dpapi\" needs Windows; use \"plain\" for tests")
    }

    /// Creates `path` (must not exist) with mode 0600.
    pub fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
        std::fs::OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(path)
    }

    /// Takes the persistent lock file `path` (mode 0600, never a symlink), failing at
    /// once when another holder has it.
    pub fn lock_private(path: &Path) -> Result<std::fs::File> {
        use anyhow::Context;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .custom_flags(libc::O_NOFOLLOW)
            .open(path)
            .with_context(|| format!("opening lock {}", path.display()))?;
        super::try_lock_now(file, path)
    }

    pub fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
        std::fs::create_dir_all(path)
    }

    pub struct EchoGuard {
        fd: libc::c_int,
        mode: libc::termios,
    }

    impl Drop for EchoGuard {
        fn drop(&mut self) {
            // SAFETY: `fd` is stdin and `mode` was read from it before echo was disabled.
            unsafe { libc::tcsetattr(self.fd, libc::TCSANOW, &self.mode) };
        }
    }

    pub fn echo_off() -> Result<EchoGuard> {
        let fd = libc::STDIN_FILENO;
        // SAFETY: `tcgetattr` initializes the termios value on success.
        let mut mode = unsafe { std::mem::zeroed::<libc::termios>() };
        // SAFETY: `fd` is stdin and `mode` is a valid writable termios pointer.
        if unsafe { libc::tcgetattr(fd, &mut mode) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        let mut disabled = mode;
        disabled.c_lflag &= !(libc::ECHO | libc::ECHONL);
        // SAFETY: `fd` is stdin and both termios values were initialized by `tcgetattr`.
        if unsafe { libc::tcsetattr(fd, libc::TCSANOW, &disabled) } != 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(EchoGuard { fd, mode })
    }
}

#[cfg(windows)]
mod password_os {
    //! DPAPI and an ACL'd create. Unproven until run on Windows.

    use std::ffi::c_void;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::FromRawHandle;
    use std::path::Path;

    use anyhow::Result;
    use windows_sys::Win32::Foundation::{GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE, LocalFree};
    use windows_sys::Win32::Security::Authorization::{
        ConvertStringSecurityDescriptorToSecurityDescriptorW, SDDL_REVISION_1,
    };
    use windows_sys::Win32::Security::Cryptography::{
        CRYPT_INTEGER_BLOB, CRYPTPROTECT_LOCAL_MACHINE, CRYPTPROTECT_UI_FORBIDDEN,
        CryptProtectData, CryptUnprotectData,
    };
    use windows_sys::Win32::Security::{PSECURITY_DESCRIPTOR, SECURITY_ATTRIBUTES};
    use windows_sys::Win32::Storage::FileSystem::{
        CREATE_NEW, CreateDirectoryW, CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_SHARE_DELETE,
        FILE_SHARE_READ, FILE_SHARE_WRITE,
    };
    use windows_sys::Win32::System::Console::{
        CONSOLE_MODE, ENABLE_ECHO_INPUT, GetConsoleMode, GetStdHandle, STD_INPUT_HANDLE,
        SetConsoleMode,
    };
    use zeroize::{Zeroize, Zeroizing};

    /// SYSTEM and Administrators full control, protected (no inheritance).
    const SDDL: &str = "D:P(A;;FA;;;SY)(A;;FA;;;BA)";

    fn create_private_dir(path: &Path) -> std::io::Result<()> {
        let sddl: Vec<u16> = SDDL.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: NUL-terminated SDDL; `sd` receives a LocalAlloc'd descriptor.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: valid path and security attributes.
        let ok = unsafe { CreateDirectoryW(wide.as_ptr(), &raw const sa) };
        let err = std::io::Error::last_os_error();
        // SAFETY: `sd` was allocated by the SDDL conversion.
        unsafe { LocalFree(sd) };
        if ok == 0 { Err(err) } else { Ok(()) }
    }

    pub fn create_private_dir_all(path: &Path) -> std::io::Result<()> {
        if path.as_os_str().is_empty() || path.is_dir() {
            return Ok(());
        }
        if let Some(parent) = path.parent().filter(|parent| *parent != path) {
            create_private_dir_all(parent)?;
        }
        match create_private_dir(path) {
            Ok(()) => Ok(()),
            Err(err) if err.kind() == std::io::ErrorKind::AlreadyExists && path.is_dir() => Ok(()),
            Err(err) => Err(err),
        }
    }

    fn blob(data: &[u8]) -> Result<CRYPT_INTEGER_BLOB> {
        Ok(CRYPT_INTEGER_BLOB {
            cbData: u32::try_from(data.len())?,
            pbData: data.as_ptr().cast_mut(),
        })
    }

    fn take(out: &CRYPT_INTEGER_BLOB, wipe: bool) -> Vec<u8> {
        let v = if out.cbData == 0 {
            Vec::new()
        } else {
            // SAFETY: DPAPI returned a nonempty buffer of `cbData` bytes.
            let bytes = unsafe { std::slice::from_raw_parts_mut(out.pbData, out.cbData as usize) };
            let copy = bytes.to_vec();
            if wipe {
                bytes.zeroize();
            }
            copy
        };
        // SAFETY: allocated by DPAPI with LocalAlloc.
        unsafe { LocalFree(out.pbData.cast::<c_void>()) };
        v
    }

    pub fn protect(data: &[u8]) -> Result<Vec<u8>> {
        let input = blob(data)?;
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: valid in/out blobs; no entropy, no prompt struct.
        let ok = unsafe {
            CryptProtectData(
                &raw const input,
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_LOCAL_MACHINE | CRYPTPROTECT_UI_FORBIDDEN,
                &raw mut out,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(take(&out, false))
    }

    pub fn unprotect(data: &[u8]) -> Result<Zeroizing<Vec<u8>>> {
        let input = blob(data)?;
        let mut out = CRYPT_INTEGER_BLOB {
            cbData: 0,
            pbData: std::ptr::null_mut(),
        };
        // SAFETY: valid in/out blobs.
        let ok = unsafe {
            CryptUnprotectData(
                &raw const input,
                std::ptr::null_mut(),
                std::ptr::null(),
                std::ptr::null(),
                std::ptr::null(),
                CRYPTPROTECT_UI_FORBIDDEN,
                &raw mut out,
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error().into());
        }
        Ok(Zeroizing::new(take(&out, true)))
    }

    /// Takes the persistent lock file `path` in the private password directory, failing
    /// at once when another holder has it. Opened without delete sharing, so nothing can
    /// rename or replace it while it is held.
    pub fn lock_private(path: &Path) -> Result<std::fs::File> {
        use anyhow::Context;
        use std::os::windows::fs::OpenOptionsExt;
        let file = std::fs::OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .share_mode(FILE_SHARE_READ | FILE_SHARE_WRITE)
            .open(path)
            .with_context(|| format!("opening lock {}", path.display()))?;
        super::try_lock_now(file, path)
    }

    /// Creates `path` (must not exist) for writing with the SYSTEM/Administrators-only
    /// DACL already in place. Shares delete only, which publication needs to reopen the
    /// handle for its rename.
    pub fn create_private(path: &Path) -> std::io::Result<std::fs::File> {
        let sddl: Vec<u16> = SDDL.encode_utf16().chain(std::iter::once(0)).collect();
        let mut sd: PSECURITY_DESCRIPTOR = std::ptr::null_mut();
        // SAFETY: NUL-terminated SDDL; `sd` receives a LocalAlloc'd descriptor.
        let ok = unsafe {
            ConvertStringSecurityDescriptorToSecurityDescriptorW(
                sddl.as_ptr(),
                SDDL_REVISION_1,
                &raw mut sd,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(std::io::Error::last_os_error());
        }
        let sa = SECURITY_ATTRIBUTES {
            nLength: u32::try_from(size_of::<SECURITY_ATTRIBUTES>()).unwrap_or(0),
            lpSecurityDescriptor: sd,
            bInheritHandle: 0,
        };
        let wide: Vec<u16> = path
            .as_os_str()
            .encode_wide()
            .chain(std::iter::once(0))
            .collect();
        // SAFETY: valid path and security attributes.
        let h: HANDLE = unsafe {
            CreateFileW(
                wide.as_ptr(),
                GENERIC_WRITE,
                FILE_SHARE_DELETE,
                &raw const sa,
                CREATE_NEW,
                FILE_ATTRIBUTE_NORMAL,
                std::ptr::null_mut(),
            )
        };
        let err = std::io::Error::last_os_error();
        // SAFETY: `sd` was allocated by the SDDL conversion.
        unsafe { LocalFree(sd) };
        if h == INVALID_HANDLE_VALUE {
            return Err(err);
        }
        // SAFETY: `h` is a fresh, owned file handle.
        Ok(unsafe { std::fs::File::from_raw_handle(h) })
    }

    pub struct EchoGuard {
        handle: HANDLE,
        mode: CONSOLE_MODE,
    }

    impl Drop for EchoGuard {
        fn drop(&mut self) {
            // SAFETY: restoring the mode read earlier on the same console handle.
            unsafe { SetConsoleMode(self.handle, self.mode) };
        }
    }

    pub fn echo_off() -> Result<EchoGuard> {
        // SAFETY: plain console API calls on the process's stdin handle.
        unsafe {
            let handle = GetStdHandle(STD_INPUT_HANDLE);
            let mut mode: CONSOLE_MODE = 0;
            if GetConsoleMode(handle, &raw mut mode) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            if SetConsoleMode(handle, mode & !ENABLE_ECHO_INPUT) == 0 {
                return Err(std::io::Error::last_os_error().into());
            }
            Ok(EchoGuard { handle, mode })
        }
    }
}

#[cfg(windows)]
pub fn write_event(
    source: &str,
    id: u32,
    level: crate::eventlog::Level,
    message: &str,
) -> io::Result<()> {
    use crate::eventlog::Level;
    use windows_sys::Win32::System::EventLog::{
        DeregisterEventSource, EVENTLOG_ERROR_TYPE, EVENTLOG_INFORMATION_TYPE,
        EVENTLOG_WARNING_TYPE, RegisterEventSourceW, ReportEventW,
    };

    let kind = match level {
        Level::Information => EVENTLOG_INFORMATION_TYPE,
        Level::Warning => EVENTLOG_WARNING_TYPE,
        Level::Error => EVENTLOG_ERROR_TYPE,
    };
    let text: Vec<u16> = message.encode_utf16().chain(std::iter::once(0)).collect();
    let source: Vec<u16> = source.encode_utf16().chain(std::iter::once(0)).collect();
    // SAFETY: NUL-terminated source name; local computer.
    let h = unsafe { RegisterEventSourceW(std::ptr::null(), source.as_ptr()) };
    if h.is_null() {
        return Err(std::io::Error::last_os_error());
    }
    let strings = [text.as_ptr()];
    // SAFETY: one NUL-terminated insertion string, no raw data, no user SID.
    let ok = unsafe {
        ReportEventW(
            h,
            kind,
            0,
            id,
            std::ptr::null_mut(),
            1,
            0,
            strings.as_ptr(),
            std::ptr::null(),
        )
    };
    let err = (ok == 0).then(std::io::Error::last_os_error);
    // SAFETY: handle from RegisterEventSourceW, released once.
    unsafe { DeregisterEventSource(h) };
    err.map_or(Ok(()), Err)
}

pub use self::interrupt_handler::{
    close_deadline as interrupt_close_deadline, done as interrupt_done,
    install as install_interrupt, requested as interrupt_requested,
};

mod interrupt_handler {
    use std::io;
    use std::sync::Mutex;
    #[cfg(any(unix, windows))]
    use std::sync::OnceLock;
    use std::sync::atomic::{AtomicU8, Ordering};
    use std::time::{Duration, Instant};

    const IDLE: u8 = 0;
    const ACTIVE: u8 = 1;
    const REQUESTED: u8 = 2;
    /// Requested by a console close, logoff or shutdown: Windows ends the process soon.
    const CLOSING: u8 = 3;

    /// How long a close-class console handler holds the process open. Windows allows a
    /// close event about 5 s before it ends the process anyway.
    const CLOSE_GRACE: Duration = Duration::from_secs(4);
    /// The part of [`CLOSE_GRACE`] kept for the journal and status writes: cleanup waits
    /// end this long before the handler returns.
    const CLOSE_RESERVE: Duration = Duration::from_secs(1);

    static STATE: AtomicU8 = AtomicU8::new(IDLE);
    static REGISTRATION: Mutex<Option<Registration>> = Mutex::new(None);
    /// When the first close-class event arrived; set before the state turns `CLOSING`.
    static CLOSE_AT: Mutex<Option<Instant>> = Mutex::new(None);
    #[cfg(windows)]
    static DONE: std::sync::Condvar = std::sync::Condvar::new();

    // Keep the wakeup alive for the process lifetime: a handler may still be in
    // flight when its registration is removed.
    #[cfg(any(unix, windows))]
    static WAKE: OnceLock<super::Wake> = OnceLock::new();

    #[cfg(any(unix, windows))]
    pub(super) fn wake() -> Option<&'static super::Wake> {
        WAKE.get()
    }

    #[cfg(any(unix, windows))]
    fn notify() {
        if let Some(event) = wake() {
            event.notify();
        }
    }

    pub fn requested() -> bool {
        matches!(STATE.load(Ordering::SeqCst), REQUESTED | CLOSING)
    }

    /// After a console close, logoff or shutdown: the instant by which cleanup waits must
    /// end so status can still be written before Windows ends the process.
    pub fn close_deadline() -> Option<Instant> {
        CLOSE_AT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .map(|at| at + CLOSE_GRACE - CLOSE_RESERVE)
    }

    // Command dispatch owns one interruptible operation at a time.
    pub fn install() {
        let mut registration = REGISTRATION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        if registration.is_some() {
            return;
        }
        STATE.store(ACTIVE, Ordering::SeqCst);
        match register() {
            Ok(handler) => *registration = Some(handler),
            Err(err) => {
                STATE.store(IDLE, Ordering::SeqCst);
                log::warn!("could not install the interrupt handler: {err}");
            }
        }
    }

    fn register() -> io::Result<Registration> {
        #[cfg(any(unix, windows))]
        if WAKE.get().is_none() {
            _ = WAKE.set(super::Wake::new()?);
        }
        Registration::install()
    }

    pub fn done() {
        let mut registration = REGISTRATION
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        STATE.store(IDLE, Ordering::SeqCst);
        *CLOSE_AT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) = None;
        #[cfg(windows)]
        DONE.notify_all();
        drop(registration.take());
    }

    #[cfg(any(unix, windows))]
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum Request {
        First,
        Repeat,
        Inactive,
    }

    /// Raises the state to at least `to`. Lock-free, so safe in a signal handler.
    #[cfg(any(unix, windows))]
    fn request(to: u8) -> Request {
        match STATE.try_update(Ordering::SeqCst, Ordering::SeqCst, |s| {
            (s != IDLE).then_some(s.max(to))
        }) {
            Ok(ACTIVE) => Request::First,
            Ok(_) => Request::Repeat,
            Err(_) => Request::Inactive,
        }
    }

    #[cfg(unix)]
    struct Registration(Vec<(libc::c_int, libc::sigaction)>);

    #[cfg(unix)]
    impl Registration {
        fn install() -> io::Result<Self> {
            /// A second SIGINT/SIGTERM exits with the table's interrupted code.
            const HARD_STOP: libc::c_int = crate::exit::Exit::Interrupted.code() as libc::c_int;

            extern "C" fn on_signal(_sig: libc::c_int) {
                // A second SIGINT/SIGTERM (any mix) is a hard stop: the journal entry stays
                // `started` for the next run to reconcile. On Linux the worker and hook
                // leaders carry a parent-death SIGKILL (`prepare`), so they go too.
                // Preserve the interrupted thread's errno around the wakeup write.
                #[cfg(target_os = "linux")]
                // SAFETY: errno points to this thread's errno storage.
                let errno = unsafe { libc::__errno_location() };
                #[cfg(target_os = "linux")]
                // SAFETY: as above.
                let saved = unsafe { *errno };
                match request(REQUESTED) {
                    Request::First => notify(),
                    // SAFETY: _exit is async-signal-safe. The code is a constant from the
                    // exit table, evaluated at compile time.
                    Request::Repeat => unsafe { libc::_exit(HARD_STOP) },
                    Request::Inactive => {}
                }
                #[cfg(target_os = "linux")]
                // SAFETY: restore this thread's errno.
                unsafe {
                    *errno = saved;
                };
            }

            let handler: extern "C" fn(libc::c_int) = on_signal;
            let mut registration = Self(Vec::with_capacity(2));
            // SAFETY: zero-initialize the C structures. Set the handler and mask before
            // registration and supply writable storage for the previous disposition.
            unsafe {
                let mut action: libc::sigaction = std::mem::zeroed();
                action.sa_sigaction = handler as libc::sighandler_t;
                action.sa_flags = libc::SA_RESTART;
                if libc::sigemptyset(&raw mut action.sa_mask) != 0 {
                    return Err(io::Error::last_os_error());
                }
                for sig in [libc::SIGINT, libc::SIGTERM] {
                    let mut previous = std::mem::zeroed::<libc::sigaction>();
                    if libc::sigaction(sig, &raw const action, &raw mut previous) != 0 {
                        return Err(io::Error::last_os_error());
                    }
                    registration.0.push((sig, previous));
                }
            }
            Ok(registration)
        }
    }

    #[cfg(unix)]
    impl Drop for Registration {
        fn drop(&mut self) {
            for (sig, previous) in self.0.drain(..).rev() {
                // SAFETY: restore the action returned by sigaction for this signal.
                if unsafe { libc::sigaction(sig, &raw const previous, std::ptr::null_mut()) } != 0 {
                    log::warn!(
                        "could not restore signal {sig}: {}",
                        io::Error::last_os_error()
                    );
                }
            }
        }
    }

    #[cfg(windows)]
    unsafe extern "system" fn on_console(kind: u32) -> windows_sys::core::BOOL {
        use windows_sys::Win32::System::Console::{
            CTRL_CLOSE_EVENT, CTRL_LOGOFF_EVENT, CTRL_SHUTDOWN_EVENT,
        };

        if !matches!(
            kind,
            CTRL_CLOSE_EVENT | CTRL_LOGOFF_EVENT | CTRL_SHUTDOWN_EVENT
        ) {
            // Ctrl-C/Break: the first is handled; a repeat falls through to the system's
            // default handler, which ends the process (best effort: the exit code is the
            // system's, not 130). Closing the job at exit takes the worker.
            return match request(REQUESTED) {
                Request::First => {
                    notify();
                    1
                }
                Request::Repeat | Request::Inactive => 0,
            };
        }
        // The first close-class event fixes the grace; repeats share it. The time is
        // published before the state turns CLOSING, so consumers see both together.
        let at = *CLOSE_AT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .get_or_insert_with(Instant::now);
        if request(CLOSING) == Request::Inactive {
            return 0;
        }
        notify();
        // Windows ends the process when the handler returns or its own deadline expires.
        let close = CLOSE_AT
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let remaining = (at + CLOSE_GRACE).saturating_duration_since(Instant::now());
        drop(DONE.wait_timeout_while(close, remaining, |_| requested()));
        1
    }

    #[cfg(windows)]
    struct Registration;

    #[cfg(windows)]
    impl Registration {
        fn install() -> io::Result<Self> {
            use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

            // SAFETY: on_console has the required signature and a static address.
            if unsafe { SetConsoleCtrlHandler(Some(on_console), 1) } == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(Self)
        }
    }

    #[cfg(windows)]
    impl Drop for Registration {
        fn drop(&mut self) {
            use windows_sys::Win32::System::Console::SetConsoleCtrlHandler;

            // SAFETY: remove the same function registered by install.
            if unsafe { SetConsoleCtrlHandler(Some(on_console), 0) } == 0 {
                log::warn!(
                    "could not remove the console control handler: {}",
                    io::Error::last_os_error()
                );
            }
        }
    }

    #[cfg(not(any(unix, windows)))]
    struct Registration;

    #[cfg(not(any(unix, windows)))]
    impl Registration {
        fn install() -> io::Result<Self> {
            Ok(Self)
        }
    }
}
