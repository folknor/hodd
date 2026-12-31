//! Starting a child on Linux without waiting for its program.
//!
//! `std::process::Command::spawn` returns once the child has executed its program. The lookup
//! in `PATH`, the change of directory and the `execve` can all block on a file system that does
//! not answer, and the caller is held with no pid to kill. Here [`spawn`] returns after the
//! fork. The child then blocks alone, under the supervision that also bounds its run, and a
//! kill ends it before its program runs.
//!
//! The child reports a failed start through a pipe that a successful `execve` closes.

use std::ffi::{CString, OsStr};
use std::fs::OpenOptions;
use std::io::{self, PipeReader, PipeWriter, Read};
use std::os::fd::{AsRawFd, OwnedFd, RawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::ExitStatusExt;
use std::process::ExitStatus;
use std::ptr;

use super::{ContainedChild, Group, Launch, Stdio};

/// The exit code of a child whose start failed. The report in the pipe is what tells: a
/// program may end with this code too.
const START_FAILED: libc::c_int = 127;

pub struct Child {
    pid: libc::pid_t,
    status: Option<ExitStatus>,
    /// Nonblocking: another child forked in the meantime can hold the other end open.
    report: PipeReader,
    pub(super) stdin: Option<PipeWriter>,
    pub(super) stdout: Option<PipeReader>,
    pub(super) stderr: Option<PipeReader>,
}

/// What the child's report says so far.
pub(super) enum Start {
    Pending,
    /// The program was executed, or the child was killed before.
    Over,
    Failed(io::Error),
}

impl Child {
    pub(super) fn id(&self) -> u32 {
        self.pid.cast_unsigned()
    }

    /// Reads the report. A failure is only returned once.
    pub(super) fn start(&self) -> Start {
        let mut errno = [0; size_of::<libc::c_int>()];
        loop {
            return match (&self.report).read(&mut errno) {
                // So short a write to a pipe arrives whole.
                Ok(n) if n == errno.len() => Start::Failed(io::Error::from_raw_os_error(
                    libc::c_int::from_ne_bytes(errno),
                )),
                Ok(_) => Start::Over,
                Err(e) if e.kind() == io::ErrorKind::Interrupted => continue,
                Err(_) => Start::Pending,
            };
        }
    }

    pub(super) fn kill(&mut self) -> io::Result<()> {
        if self.status.is_some() {
            return Ok(());
        }
        // SAFETY: plain syscall. The pid is this child's until it is reaped.
        if unsafe { libc::kill(self.pid, libc::SIGKILL) } != 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }

    pub(super) fn wait(&mut self) -> io::Result<ExitStatus> {
        self.reap(0)?
            .ok_or_else(|| io::Error::other("wait returned without an exit status"))
    }

    pub(super) fn try_wait(&mut self) -> io::Result<Option<ExitStatus>> {
        self.reap(libc::WNOHANG)
    }

    fn reap(&mut self, options: libc::c_int) -> io::Result<Option<ExitStatus>> {
        while self.status.is_none() {
            let mut status = 0;
            // SAFETY: valid out-pointer. The pid is this child's until it is reaped.
            match unsafe { libc::waitpid(self.pid, &raw mut status, options) } {
                0 => return Ok(None),
                pid if pid > 0 => self.status = Some(ExitStatus::from_raw(status)),
                _ => {
                    let error = io::Error::last_os_error();
                    if error.kind() != io::ErrorKind::Interrupted {
                        return Err(error);
                    }
                }
            }
        }
        Ok(self.status)
    }
}

/// NUL-terminated strings and the null-terminated array of pointers to them.
struct Strings {
    _owned: Vec<CString>,
    pointers: Vec<*const libc::c_char>,
}

impl Strings {
    fn new(owned: Vec<CString>) -> Self {
        // The strings are on the heap, so moving their owners leaves the pointers valid.
        let pointers = owned
            .iter()
            .map(|s| s.as_ptr())
            .chain([ptr::null()])
            .collect();
        Self {
            _owned: owned,
            pointers,
        }
    }

    fn as_ptr(&self) -> *const *const libc::c_char {
        self.pointers.as_ptr()
    }
}

/// Everything the child needs, made before the fork: a child of a process with several threads
/// must not allocate.
struct Plan {
    /// The paths the program may be at.
    candidates: Vec<CString>,
    args: Strings,
    /// The arguments of the shell that runs a file without a `#!` line, as with `execvp`. The
    /// child puts the file's path in second place.
    script: Vec<*const libc::c_char>,
    env: Strings,
    cwd: Option<CString>,
    parent: libc::pid_t,
    /// For the child's fds 0, 1 and 2. `None` leaves the inherited one.
    stdio: [Option<RawFd>; 3],
    report: RawFd,
    mask: libc::sigset_t,
}

const SHELL: &std::ffi::CStr = c"/bin/sh";

fn c_string(value: &OsStr) -> io::Result<CString> {
    Ok(CString::new(value.as_bytes())?)
}

/// The paths of `launch`'s program in the order `execvp` tries them, with the `PATH` that the
/// child gets.
fn candidates(launch: &Launch) -> io::Result<Vec<CString>> {
    let program = launch.program.as_bytes();
    if program.is_empty() {
        return Err(io::ErrorKind::NotFound.into());
    }
    let path = launch
        .env
        .iter()
        .find(|(name, _)| name == "PATH")
        .map_or(OsStr::new("/bin:/usr/bin"), |(_, value)| value);
    let paths: Vec<Vec<u8>> = if program.contains(&b'/') {
        vec![program.to_vec()]
    } else {
        path.as_bytes()
            .split(|&b| b == b':')
            // An empty entry is the current directory.
            .map(|dir| match dir {
                [] => program.to_vec(),
                dir => [dir, b"/", program].concat(),
            })
            .collect()
    };
    paths
        .into_iter()
        .map(|path| Ok(CString::new(path)?))
        .collect()
}

/// Blocks SIGINT and SIGTERM on this thread, and restores its mask when dropped.
struct Blocked(libc::sigset_t);

impl Blocked {
    fn new() -> io::Result<Self> {
        // SAFETY: the set is initialized before use, and `old` is a valid out-pointer.
        let (error, old) = unsafe {
            let mut set: libc::sigset_t = std::mem::zeroed();
            let mut old: libc::sigset_t = std::mem::zeroed();
            libc::sigemptyset(&raw mut set);
            libc::sigaddset(&raw mut set, libc::SIGINT);
            libc::sigaddset(&raw mut set, libc::SIGTERM);
            let error = libc::pthread_sigmask(libc::SIG_BLOCK, &raw const set, &raw mut old);
            (error, old)
        };
        if error != 0 {
            return Err(io::Error::from_raw_os_error(error));
        }
        Ok(Self(old))
    }
}

impl Drop for Blocked {
    fn drop(&mut self) {
        // SAFETY: the mask was filled by pthread_sigmask.
        unsafe { libc::pthread_sigmask(libc::SIG_SETMASK, &raw const self.0, ptr::null_mut()) };
    }
}

/// The child's end of an input and, if it is a pipe, hodd's.
fn input(stdio: Stdio) -> io::Result<(Option<OwnedFd>, Option<PipeWriter>)> {
    Ok(match stdio {
        Stdio::Inherit => (None, None),
        Stdio::Null => (Some(std::fs::File::open("/dev/null")?.into()), None),
        Stdio::Piped => {
            let (read, write) = io::pipe()?;
            (Some(read.into()), Some(write))
        }
        Stdio::Handle(fd) => (Some(fd), None),
    })
}

/// The child's end of an output and, if it is a pipe, hodd's.
fn output(stdio: Stdio) -> io::Result<(Option<OwnedFd>, Option<PipeReader>)> {
    Ok(match stdio {
        Stdio::Inherit => (None, None),
        Stdio::Null => {
            let null = OpenOptions::new().write(true).open("/dev/null")?;
            (Some(null.into()), None)
        }
        Stdio::Piped => {
            let (read, write) = io::pipe()?;
            (Some(write.into()), Some(read))
        }
        Stdio::Handle(fd) => (Some(fd), None),
    })
}

fn set_nonblocking(pipe: &PipeReader) -> io::Result<()> {
    let fd = pipe.as_raw_fd();
    // SAFETY: plain syscalls on a live descriptor.
    let ok = unsafe {
        let flags = libc::fcntl(fd, libc::F_GETFL);
        flags >= 0 && libc::fcntl(fd, libc::F_SETFL, flags | libc::O_NONBLOCK) >= 0
    };
    if ok {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Forks a child that starts `launch`'s program. An error means that there is no child.
pub(super) fn spawn(launch: Launch) -> io::Result<ContainedChild> {
    let args = std::iter::once(&launch.program)
        .chain(&launch.args)
        .map(|arg| c_string(arg))
        .collect::<io::Result<_>>()?;
    let env = launch
        .env
        .iter()
        .map(|(name, value)| {
            Ok(CString::new(
                [name.as_bytes(), b"=", value.as_bytes()].concat(),
            )?)
        })
        .collect::<io::Result<_>>()?;
    let candidates = candidates(&launch)?;
    let args = Strings::new(args);
    let script = [SHELL.as_ptr()]
        .into_iter()
        .chain(args.pointers.iter().copied())
        .collect();
    let cwd = launch
        .cwd
        .as_ref()
        .map(|dir| c_string(dir.as_os_str()))
        .transpose()?;
    let (child_stdin, stdin) = input(launch.stdin)?;
    let (child_stdout, stdout) = output(launch.stdout)?;
    let (child_stderr, stderr) = output(launch.stderr)?;
    let (report, child_report) = io::pipe()?;
    set_nonblocking(&report)?;
    let stdio =
        [&child_stdin, &child_stdout, &child_stderr].map(|fd| fd.as_ref().map(AsRawFd::as_raw_fd));
    // std opens whichever of 0, 1 and 2 are closed when the program starts, and nothing closes
    // them, so no descriptor made later is one of them. The child's `dup2` calls rely on it.
    if stdio
        .iter()
        .flatten()
        .chain([&child_report.as_raw_fd()])
        .any(|&fd| fd <= libc::STDERR_FILENO)
    {
        return Err(io::Error::other("a standard stream is closed"));
    }
    // Until the child has its own group and has dropped hodd's handler, a Ctrl-C at the
    // terminal would run that handler in it.
    let blocked = Blocked::new()?;
    let mut plan = Plan {
        candidates,
        args,
        script,
        env: Strings::new(env),
        cwd,
        // SAFETY: plain syscall.
        parent: unsafe { libc::getpid() },
        stdio,
        report: child_report.as_raw_fd(),
        mask: blocked.0,
    };
    // SAFETY: the child only makes async-signal-safe calls, and never returns.
    let pid = unsafe { libc::fork() };
    if pid < 0 {
        return Err(io::Error::last_os_error());
    }
    if pid == 0 {
        // SAFETY: this is the forked child, and the plan's pointers and descriptors are live.
        unsafe { run(&mut plan) }
    }
    // The child does this too, and does not go on without it. Here it makes the group exist
    // before anyone signals it. It may fail because the child was faster, and in no case that
    // matters: a stop kills the child before its group.
    // SAFETY: plain syscall.
    unsafe { libc::setpgid(pid, pid) };
    drop(blocked);
    // This closes hodd's copies of the child's ends, so that a pipe ends with the child. The
    // log of a hook is among them, in the state directory, whose disk hodd waits for anyway.
    Ok(ContainedChild {
        child: Child {
            pid,
            status: None,
            report,
            stdin,
            stdout,
            stderr,
        },
        group: Group { pgid: Some(pid) },
    })
}

/// The forked child: starts the program, or reports why not.
///
/// # Safety
///
/// Only for the child of a fork, with `plan`'s pointers and descriptors live.
unsafe fn run(plan: &mut Plan) -> ! {
    // SAFETY: only async-signal-safe calls, on what the caller vouches for.
    unsafe {
        let errno = start(plan);
        libc::write(
            plan.report,
            (&raw const errno).cast(),
            size_of::<libc::c_int>(),
        );
        libc::_exit(START_FAILED)
    }
}

/// Returns only on a failure, with its errno.
///
/// # Safety
///
/// As for [`run`].
unsafe fn start(plan: &mut Plan) -> libc::c_int {
    // SAFETY: only async-signal-safe calls. The pointer arrays are null-terminated and live.
    unsafe {
        let errno = || *libc::__errno_location();
        if libc::setpgid(0, 0) != 0 {
            return errno();
        }
        // The child gets SIGKILL when the spawning thread dies, so a supervisor hard stop (a
        // second SIGINT/SIGTERM, `_exit(130)`) does not orphan a worker that could publish
        // after the next run reconciled it. The spawning thread is the supervisor's main
        // thread, which lives for the whole supervision. Only the direct child: hook
        // descendants and setuid executables (which clear the setting) can survive.
        if libc::prctl(libc::PR_SET_PDEATHSIG, libc::SIGKILL) != 0 {
            return errno();
        }
        // The parent may have died before prctl took effect.
        if libc::getppid() != plan.parent {
            return libc::ESRCH;
        }
        // `execve` resets hodd's handlers, but a signal can come before. An ignored signal
        // stays ignored in the program.
        for signal in [libc::SIGINT, libc::SIGTERM] {
            if libc::signal(signal, libc::SIG_DFL) == libc::SIG_IGN {
                libc::signal(signal, libc::SIG_IGN);
            }
        }
        // Rust ignores it for itself.
        libc::signal(libc::SIGPIPE, libc::SIG_DFL);
        if libc::sigprocmask(libc::SIG_SETMASK, &raw const plan.mask, ptr::null_mut()) != 0 {
            return errno();
        }
        for (fd, target) in plan.stdio.iter().zip(0..) {
            if let Some(fd) = fd
                && libc::dup2(*fd, target) < 0
            {
                return errno();
            }
        }
        if let Some(cwd) = &plan.cwd
            && libc::chdir(cwd.as_ptr()) != 0
        {
            return errno();
        }
        let mut denied = false;
        let mut last = libc::ENOENT;
        for candidate in &plan.candidates {
            libc::execve(candidate.as_ptr(), plan.args.as_ptr(), plan.env.as_ptr());
            if errno() == libc::ENOEXEC
                && let Some(path) = plan.script.get_mut(1)
            {
                *path = candidate.as_ptr();
                libc::execve(SHELL.as_ptr(), plan.script.as_ptr(), plan.env.as_ptr());
            }
            last = errno();
            match last {
                libc::EACCES => denied = true,
                libc::ENOENT | libc::ENOTDIR | libc::ENODEV | libc::ESTALE | libc::ETIMEDOUT => {}
                _ => return last,
            }
        }
        if denied { libc::EACCES } else { last }
    }
}

#[cfg(test)]
#[expect(clippy::unwrap_used, reason = "the test panics on any setup failure")]
mod tests {
    use std::fs::{File, Permissions};
    use std::os::unix::fs::PermissionsExt;
    use std::path::Path;
    use std::time::{Duration, Instant};

    use hodd_test_fixture::TestDir;

    use super::super::{ChildOutcome, ChildStop, OnInterrupt, Reap};
    use super::*;
    use crate::deadline::{Cutoff, Deadline};

    const LONG: Duration = Duration::from_secs(20);

    fn reap() -> Reap {
        Reap {
            bound: LONG,
            ceiling: Deadline::never(),
        }
    }

    fn script(path: &Path, text: &str) {
        std::fs::write(path, text).unwrap();
        std::fs::set_permissions(path, Permissions::from_mode(0o700)).unwrap();
    }

    fn launch(program: &Path, path: &str) -> Launch {
        Launch::new(program.into(), vec![("PATH".into(), path.into())])
    }

    fn supervise(launch: Launch, limit: Duration) -> ChildOutcome {
        let child = super::super::spawn(launch).unwrap();
        let stop = Deadline::after(Instant::now(), limit);
        child.supervise(stop, &reap(), None, OnInterrupt::Stop, || Ok(()))
    }

    /// Runs `launch` to its end and returns the exit code and stdout.
    fn output_of(mut launch: Launch) -> (Option<i32>, String) {
        launch.stdout = Stdio::Piped;
        let mut child = super::super::spawn(launch).unwrap();
        let mut stdout = child.take_stdout().unwrap();
        let stop = Deadline::after(Instant::now(), LONG);
        let outcome = child.supervise(stop, &reap(), None, OnInterrupt::Stop, || Ok(()));
        let ChildOutcome::Exited(status, _) = outcome else {
            panic!("the child did not exit by itself");
        };
        let mut text = String::new();
        stdout.read_to_string(&mut text).unwrap();
        (status.code(), text)
    }

    /// Whoever opens the file, `execve` included, is held until the lease is given back or the
    /// system breaks it, 45 seconds later by default.
    fn lease(path: &Path) -> File {
        let file = File::open(path).unwrap();
        // The notice of the waiting open, a SIGIO, would end this process by default.
        // SAFETY: plain syscalls on a live descriptor.
        let ok = unsafe {
            libc::signal(libc::SIGIO, libc::SIG_IGN) != libc::SIG_ERR
                && libc::fcntl(file.as_raw_fd(), libc::F_SETLEASE, libc::F_WRLCK) == 0
        };
        assert!(ok, "taking a lease: {}", io::Error::last_os_error());
        file
    }

    #[test]
    fn a_program_that_cannot_be_opened_holds_only_the_child() {
        let dir = TestDir::new().unwrap();
        let program = dir.path().join("held");
        let ran = dir.path().join("ran");
        script(&program, &format!("#!/bin/sh\ntouch '{}'\n", ran.display()));
        let lease = lease(&program);
        let started = Instant::now();
        let outcome = supervise(
            launch(&program, "/usr/bin:/bin"),
            Duration::from_millis(300),
        );
        assert!(matches!(
            outcome,
            ChildOutcome::Stopped {
                reason: ChildStop::Deadline(Cutoff::Own),
                gone: Ok(_),
                starting: true,
            }
        ));
        assert!(started.elapsed() < LONG);
        drop(lease);
        assert!(!ran.exists());
        // The same program starts once it can be opened.
        let outcome = supervise(launch(&program, "/usr/bin:/bin"), LONG);
        assert!(matches!(outcome, ChildOutcome::Exited(status, _) if status.success()));
        assert!(ran.exists());
    }

    #[test]
    fn a_running_program_is_not_starting() {
        let mut launch = launch(Path::new("sh"), "/usr/bin:/bin");
        launch.args = vec!["-c".into(), "printf x; exec sleep 60".into()];
        launch.stdout = Stdio::Piped;
        let mut child = super::super::spawn(launch).unwrap();
        child.take_stdout().unwrap().read_exact(&mut [0]).unwrap();
        let stop = Deadline::after(Instant::now(), Duration::ZERO);
        let outcome = child.supervise(stop, &reap(), None, OnInterrupt::Stop, || Ok(()));
        assert!(matches!(
            outcome,
            ChildOutcome::Stopped {
                gone: Ok(_),
                starting: false,
                ..
            }
        ));
    }

    #[test]
    fn a_failed_start_names_its_error() {
        let dir = TestDir::new().unwrap();
        let plain = dir.path().join("plain");
        std::fs::write(&plain, "").unwrap();
        let path = dir.path().to_str().unwrap();
        let mut nowhere = launch(Path::new("/bin/sh"), path);
        nowhere.cwd = Some(dir.path().join("missing"));
        for (launch, errno) in [
            (launch(Path::new("missing"), path), libc::ENOENT),
            (launch(Path::new("plain"), path), libc::EACCES),
            (nowhere, libc::ENOENT),
        ] {
            let outcome = supervise(launch, LONG);
            assert!(matches!(
                outcome,
                ChildOutcome::NotStarted(error, Ok(_)) if error.raw_os_error() == Some(errno)
            ));
        }
        // The exit code alone is no failed start.
        let mut own = launch(Path::new("/bin/sh"), path);
        own.args = vec!["-c".into(), "exit 127".into()];
        assert_eq!(output_of(own).0, Some(START_FAILED));
    }

    #[test]
    fn the_program_is_looked_up_like_execvp() {
        let dir = TestDir::new().unwrap();
        let [first, second] = ["first", "second"].map(|name| dir.path().join(name));
        for dir in [&first, &second] {
            std::fs::create_dir(dir).unwrap();
        }
        // Not executable, so the search goes on.
        std::fs::write(first.join("tool"), "").unwrap();
        // Without a `#!` line, so a shell runs it.
        script(&second.join("tool"), "printf '%s|' \"$@\"\n");
        let path = format!("/nowhere:{}:{}", first.display(), second.display());
        let mut found = launch(Path::new("tool"), &path);
        found.args = vec!["a b".into(), String::new().into()];
        assert_eq!(output_of(found), (Some(0), "a b||".into()));
        // An empty entry is the working directory.
        let mut here = launch(Path::new("tool"), ":/nowhere");
        here.cwd = Some(second);
        here.args = vec!["c".into()];
        assert_eq!(output_of(here), (Some(0), "c|".into()));
    }

    /// The child has exactly the environment it is given, its own group, the default signal
    /// dispositions and the mask of the spawning thread.
    #[test]
    fn the_child_gets_only_what_it_is_given() {
        let mut env = launch(Path::new("env"), "/usr/bin:/bin");
        env.env.push(("HODD_X".into(), "1 2".into()));
        let (code, text) = output_of(env);
        assert_eq!(code, Some(0));
        assert_eq!(text, "PATH=/usr/bin:/bin\nHODD_X=1 2\n");

        let mut state = launch(Path::new("cat"), "/usr/bin:/bin");
        state.args = vec!["/proc/self/status".into(), "/proc/self/stat".into()];
        let (_, text) = output_of(state);
        let field = |name: &str| {
            let line = text.lines().find_map(|line| line.strip_prefix(name));
            u64::from_str_radix(line.unwrap().trim(), 16).unwrap()
        };
        let bit = |signal: libc::c_int| 1_u64 << (signal - 1);
        let watched = bit(libc::SIGINT) | bit(libc::SIGTERM) | bit(libc::SIGPIPE);
        assert_eq!(field("SigBlk:") & watched, 0);
        assert_eq!(field("SigIgn:") & bit(libc::SIGPIPE), 0);
        let stat: Vec<&str> = text.lines().last().unwrap().split(' ').collect();
        assert_eq!(stat[0], stat[4], "the child leads no group: {text}");
    }
}
