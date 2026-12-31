//! Root's rights over a test's own files, for commands an ordinary user starts.

use std::{io, os::unix::process::CommandExt, process::Command};

/// Makes `command` run as root over the files of this process's user: as it is if that user is
/// root, and otherwise as root of a new user namespace. There only the user's own ids are
/// mapped, so files of others belong to nobody, and what takes root of the whole system, such
/// as creating a device node, stays refused.
///
/// Where the kernel allows no such namespace, the command cannot be started.
pub fn as_root(command: &mut Command) -> &mut Command {
    // SAFETY: this call has no preconditions.
    if unsafe { libc::geteuid() } == 0 {
        command
    } else {
        in_new_namespace(command)
    }
}

/// Makes `command` run as root of a new user namespace.
pub(crate) fn in_new_namespace(command: &mut Command) -> &mut Command {
    // SAFETY: these calls have no preconditions.
    let (uid, gid) = unsafe { (libc::geteuid(), libc::getegid()) };
    let maps = [
        (c"/proc/self/setgroups", "deny".to_owned()),
        (c"/proc/self/uid_map", format!("0 {uid} 1")),
        (c"/proc/self/gid_map", format!("0 {gid} 1")),
    ];
    let enter = move || {
        // SAFETY: no preconditions; it changes only the forked child.
        if unsafe { libc::unshare(libc::CLONE_NEWUSER) } != 0 {
            return Err(io::Error::last_os_error());
        }
        for (file, text) in &maps {
            // SAFETY: the path is NUL-terminated and text is readable for its length. The
            // descriptor is this closure's own and closed once.
            let written = unsafe {
                let fd = libc::open(file.as_ptr(), libc::O_WRONLY | libc::O_CLOEXEC);
                if fd < 0 {
                    return Err(io::Error::last_os_error());
                }
                let written = libc::write(fd, text.as_ptr().cast(), text.len());
                let error = io::Error::last_os_error();
                _ = libc::close(fd);
                if written < 0 {
                    return Err(error);
                }
                written
            };
            if usize::try_from(written) != Ok(text.len()) {
                return Err(io::Error::from_raw_os_error(libc::EIO));
            }
        }
        Ok(())
    };
    // SAFETY: the closure makes system calls only and allocates nothing, so it is safe in the
    // child of a threaded process.
    unsafe { command.pre_exec(enter) }
}
