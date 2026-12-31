//! Atomic publication and platform-specific durable renames.
//!
//! On Unix a rename is made durable by syncing the directory that holds it afterwards. On
//! Windows a directory has no documented flush (`FlushFileBuffers` states no contract for a
//! directory handle), so the rename itself is issued on a handle opened with
//! `FILE_FLAG_WRITE_THROUGH`, which per the `CreateFileW` documentation ("Caching
//! Behavior") makes NTFS flush the metadata the request changes, a rename included, before
//! returning. Either way the guarantee assumes the containing directory's own entry is
//! already durable: nothing here makes a newly created directory durable on Windows.
//! Durability on filesystems other than NTFS rests on their own handling of write-through.
//! Native Windows CI exercises replacement with an open NTFS reader, no-replace
//! publication through the local backend, and password publication with the private
//! opener. This covers file visibility and collision behavior. Crash durability and
//! write-through behavior on other filesystems require separate verification.

#![allow(unsafe_code)]

use std::ffi::OsStr;
use std::fs::File;
use std::io;
use std::path::{Component, Path, PathBuf};

/// How [`TempFile::replace_durably`] failed: before the new file took the target's name,
/// or after.
#[derive(Debug)]
pub enum ReplaceError {
    /// The target still names the old file (or nothing). The temporary has been removed;
    /// a failure to remove it is part of the message.
    NotPublished(io::Error),
    /// The target names the new file, but syncing its directory failed, so whether the
    /// replacement survives a crash is uncertain. The temporary no longer exists.
    /// Never returned on Windows, which has no step after the write-through rename.
    NotDurable(io::Error),
}

impl std::fmt::Display for ReplaceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotPublished(err) => write!(f, "not published: {err}"),
            Self::NotDurable(err) => write!(f, "published, but not confirmed durable: {err}"),
        }
    }
}

impl std::error::Error for ReplaceError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::NotPublished(err) | Self::NotDurable(err) => Some(err),
        }
    }
}

/// Attempts to find a free temporary name before giving up.
const NAME_ATTEMPTS: usize = 128;
/// Lower-case hex digits of the random part of a temporary name (128 bits).
const SUFFIX_LEN: usize = 32;

/// A temporary file `<prefix><32 lower-case hex>` beside the file it will become.
///
/// It is created exclusively, written by the caller, then published by a rename.
/// Dropping it unpublished closes it and removes its name. No returned error carries a
/// failure of that, so it goes to the [`CleanupReport`] the file was given, or else to
/// the log.
///
/// This is the one implementation of "write a temporary, publish it by rename" in the
/// workspace: the local backend and the cache publish through `TempFile::commit`
/// (crate-private), and hodd's status file, journal and
/// password file through [`TempFile::replace_durably`]. Leftovers of killed writers are
/// removed by [`remove_leftovers`] where an owner's lock makes that safe. Those in a
/// repository wait for offline maintenance (see `write_atomically`).
pub struct TempFile {
    // Closed before the name is removed or renamed, including on Windows.
    file: Option<File>,
    dir: PathBuf,
    prefix: String,
    /// Empty once the name no longer belongs to this value.
    path: PathBuf,
    report: Option<CleanupReport>,
}

/// Receives the message of a temporary file that could not be removed. Must not panic: it
/// is called from a drop.
pub(crate) type CleanupReport = Box<dyn Fn(String) + Send + Sync>;

impl std::fmt::Debug for TempFile {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("TempFile")
            .field("path", &self.path)
            .finish_non_exhaustive()
    }
}

/// Opens a new file exclusively (`create_new`) at the given path; [`TempFile::create`]
/// uses read and write access with the platform's default sharing.
pub type Opener = dyn Fn(&Path) -> io::Result<File>;

/// Whether `name` is usable as one plain file name inside a directory: a single normal
/// component, spelled exactly as given (no trailing separator or `.` that path parsing
/// would drop), and on Windows no `:` (alternate data streams).
fn is_plain_name(name: &OsStr) -> bool {
    let path = Path::new(name);
    let mut components = path.components();
    let single = matches!(
        (components.next(), components.next()),
        (Some(Component::Normal(only)), None) if only == name
    );
    single && !(cfg!(windows) && name.to_string_lossy().contains(':'))
}

fn invalid_input(message: String) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidInput, message)
}

impl TempFile {
    /// Creates `<prefix><random>` in `dir` with read and write access (mode 0666 less the
    /// umask on Unix).
    ///
    /// # Errors
    ///
    /// * If `prefix` is not part of a plain file name, randomness failed, or no file could
    ///   be created.
    pub fn create(dir: &Path, prefix: &str) -> io::Result<Self> {
        Self::create_with(dir, prefix, &|path| {
            std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .create_new(true)
                .open(path)
        })
    }

    /// As [`create`](Self::create), with `open` creating the file (e.g. with a private
    /// ACL). `open` must create exclusively and fail with
    /// [`io::ErrorKind::AlreadyExists`] on a taken name, which is retried under a new one.
    /// On Windows the handle must allow `FILE_SHARE_DELETE`, since publication reopens it
    /// for the rename.
    ///
    /// # Errors
    ///
    /// * As for [`create`](Self::create).
    pub fn create_with(dir: &Path, prefix: &str, open: &Opener) -> io::Result<Self> {
        if prefix.is_empty() || !is_plain_name(OsStr::new(prefix)) {
            return Err(invalid_input(format!(
                "temporary prefix {prefix:?} is not part of a plain file name"
            )));
        }
        for _ in 0..NAME_ATTEMPTS {
            let mut random = [0; 16];
            crate::randomness::fill(&mut random)
                .map_err(|err| io::Error::other(err.to_string()))?;
            let suffix = u128::from_be_bytes(random);
            let path = dir.join(format!("{prefix}{suffix:0SUFFIX_LEN$x}"));
            match open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        file: Some(file),
                        dir: dir.to_path_buf(),
                        prefix: prefix.to_string(),
                        path,
                        report: None,
                    });
                }
                Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {}
                Err(err) => {
                    return Err(io::Error::new(
                        err.kind(),
                        format!("creating {}: {err}", path.display()),
                    ));
                }
            }
        }
        Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!("no free temporary file name in {}", dir.display()),
        ))
    }

    /// Sends a failed cleanup to `report` instead of the log.
    pub(crate) fn report_cleanup_to(mut self, report: Option<CleanupReport>) -> Self {
        self.report = report;
        self
    }

    /// The temporary file's current path.
    #[must_use]
    pub fn path(&self) -> &Path {
        &self.path
    }

    /// The open file, for writing.
    ///
    /// # Panics
    ///
    /// Never: the file is only taken by the consuming methods.
    #[allow(
        clippy::missing_panics_doc,
        reason = "the file is present until consumed"
    )]
    pub(crate) fn file_mut(&mut self) -> &mut File {
        #[allow(clippy::expect_used, reason = "only consuming methods take the file")]
        self.file.as_mut().expect("temporary file is open")
    }

    /// Closes and removes the temporary file, returning a failure to remove it. A name
    /// already gone counts as removed.
    ///
    /// # Errors
    ///
    /// * If the name could not be removed.
    pub fn discard(mut self) -> io::Result<()> {
        drop(self.file.take());
        let path = std::mem::take(&mut self.path);
        match std::fs::remove_file(&path) {
            Err(err) if err.kind() != io::ErrorKind::NotFound => Err(io::Error::new(
                err.kind(),
                format!("removing temporary file {}: {err}", path.display()),
            )),
            _ => Ok(()),
        }
    }

    /// `primary`, with a failure to discard `self` added to its message.
    fn fail(self, primary: io::Error) -> io::Error {
        match self.discard() {
            Ok(()) => primary,
            Err(cleanup) => io::Error::new(primary.kind(), format!("{primary}; also {cleanup}")),
        }
    }

    /// Syncs the file and renames it over `name` in its directory, durably: on Unix the
    /// directory is synced after the rename, on Windows the rename is write-through by
    /// the handle written (see the module documentation), so the file published is the
    /// one written. A reader holding the old file open with delete sharing (as
    /// `hodd status` may) does not block the replacement on Windows, where the
    /// filesystem supports POSIX rename semantics; elsewhere the legacy rename can fail
    /// while a reader holds the target open.
    ///
    /// `name` is a plain file name outside this temporary's own name space, so the next
    /// sweep of the prefix can never take the published file. The guarantee assumes the
    /// directory's own entry is durable: directories created above it are not synced here.
    ///
    /// # Errors
    ///
    /// * [`ReplaceError::NotPublished`] if the name is not plain, the sync or the rename
    ///   failed; the temporary has been removed.
    /// * [`ReplaceError::NotDurable`] if the directory sync after it failed (Unix only).
    ///
    /// # Panics
    ///
    /// Never: the file is only taken by the consuming methods.
    pub fn replace_durably(mut self, name: &OsStr) -> Result<(), ReplaceError> {
        if !is_plain_name(name)
            || name
                .to_str()
                .is_some_and(|n| n.get(..self.prefix.len()) == Some(self.prefix.as_str()))
        {
            let err = invalid_input(format!(
                "{} is not a plain file name outside the temporary names `{}*`",
                Path::new(name).display(),
                self.prefix
            ));
            return Err(ReplaceError::NotPublished(self.fail(err)));
        }
        let target = self.dir.join(name);
        #[allow(clippy::expect_used, reason = "only consuming methods take the file")]
        let file = self.file.take().expect("temporary file is open");
        if let Err(err) = file.sync_all() {
            drop(file);
            let err = io::Error::new(
                err.kind(),
                format!("syncing {}: {err}", self.path.display()),
            );
            return Err(ReplaceError::NotPublished(self.fail(err)));
        }
        #[cfg(windows)]
        let renamed = win::publish(file, &target, true);
        #[cfg(not(windows))]
        let renamed = {
            drop(file);
            std::fs::rename(&self.path, &target)
        };
        if let Err(err) = renamed {
            let err = io::Error::new(
                err.kind(),
                format!(
                    "renaming {} to {}: {err}",
                    self.path.display(),
                    target.display()
                ),
            );
            return Err(ReplaceError::NotPublished(self.fail(err)));
        }
        self.path.clear();
        sync_dir(&self.dir).map_err(|err| {
            ReplaceError::NotDurable(io::Error::new(
                err.kind(),
                format!("syncing directory {}: {err}", self.dir.display()),
            ))
        })?;
        Ok(())
    }

    /// Syncs the file and renames it to `target`, which is in the directory it was
    /// created in. With `replace` an existing `target` is replaced; without it an
    /// existing `target` is left alone and the result is `Ok(false)`. Returns `Ok(true)`
    /// once the file is published. Does not sync the directory on Unix (the caller does,
    /// for the local backend); on Windows the rename is write-through by handle.
    ///
    /// When no-replace has to fall back to a hard link, the temporary name is removed
    /// here, before returning, so a directory sync by the caller covers both changes.
    ///
    /// # Errors
    ///
    /// * If the sync or the rename failed; the temporary has been removed.
    pub(crate) fn commit(mut self, target: &Path, replace: bool) -> io::Result<bool> {
        #[allow(clippy::expect_used, reason = "only consuming methods take the file")]
        let file = self.file.take().expect("temporary file is open");
        if let Err(err) = file.sync_all() {
            drop(file);
            return Err(self.fail(err));
        }
        #[cfg(windows)]
        let renamed = win::publish(file, target, replace).map(|()| true);
        #[cfg(not(windows))]
        let renamed = {
            drop(file);
            if replace {
                std::fs::rename(&self.path, target).map(|()| true)
            } else {
                publish_noclobber(&self.path, target)
            }
        };
        match renamed {
            Ok(true) => {
                self.path.clear();
                Ok(true)
            }
            // Linked: the target is published and the drop removes the temporary name.
            Ok(false) => Ok(true),
            Err(err) if !replace && err.kind() == io::ErrorKind::AlreadyExists => Ok(false),
            Err(err) => Err(self.fail(err)),
        }
    }
}

impl io::Write for TempFile {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        self.file_mut().write(buf)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file_mut().flush()
    }
}

impl Drop for TempFile {
    fn drop(&mut self) {
        drop(self.file.take());
        if !self.path.as_os_str().is_empty()
            && let Err(err) = std::fs::remove_file(&self.path)
            && err.kind() != io::ErrorKind::NotFound
        {
            let message = format!(
                "could not remove temporary file {}: {err}",
                self.path.display()
            );
            match &self.report {
                Some(report) => report(message),
                None => log_cleanup_failure(&message),
            }
        }
    }
}

/// For temporaries without a [`CleanupReport`] and for [`remove_leftovers`].
fn log_cleanup_failure(message: &str) {
    log::warn!("{message}");
}

/// Whether `name` is exactly `prefix` followed by the random part [`TempFile`] gives it.
#[must_use]
pub(crate) fn is_temp_name(name: &str, prefix: &str) -> bool {
    name.strip_prefix(prefix).is_some_and(|suffix| {
        suffix.len() == SUFFIX_LEN
            && suffix
                .bytes()
                .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    })
}

/// Removes the [`TempFile`]s named `<prefix><random>` that killed writers left in `dir`.
///
/// Exact names only, regular files only. Safe only while the caller holds a lock that
/// every writer of this prefix in `dir` holds from creating its temporary until it is
/// published or removed, so no temporary seen has a live writer. Never used in a
/// repository, whose temporaries share restic's prefix.
///
/// Failures are logged, never returned: housekeeping does not fail the write it precedes.
pub fn remove_leftovers(dir: &Path, prefix: &str) {
    let unlisted = |e: &io::Error| {
        log_cleanup_failure(&format!(
            "listing {} for leftover temporaries: {e}",
            dir.display()
        ));
    };
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            unlisted(&e);
            return;
        }
    };
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(e) => {
                unlisted(&e);
                continue;
            }
        };
        if !entry
            .file_name()
            .to_str()
            .is_some_and(|n| is_temp_name(n, prefix))
        {
            continue;
        }
        match entry.file_type() {
            Ok(t) if t.is_file() => {
                if let Err(e) = std::fs::remove_file(entry.path()) {
                    log_cleanup_failure(&format!(
                        "removing leftover temporary {}: {e}",
                        entry.path().display()
                    ));
                }
            }
            Ok(_) => {}
            Err(e) => log_cleanup_failure(&format!("inspecting {}: {e}", entry.path().display())),
        }
    }
}

/// Syncs `dir` itself (`fsync` of the directory), so the entries created or renamed in it
/// survive a crash. An empty path means the current directory.
///
/// A rename [`TempFile::replace_durably`] reported as [`ReplaceError::NotDurable`] stays
/// visible, so a later reader that is about to rely on it calls this first to confirm it.
///
/// On Windows this is a no-op because directory handles have no documented flush.
/// A volume flush needs administrator access and stalls unrelated I/O on a live
/// server. Publishing new directories by rename could not cover an existing tree
/// or another publisher. Require durable ancestors for the file guarantee instead.
///
/// # Errors
///
/// * If the directory could not be opened or synced.
#[cfg_attr(windows, allow(clippy::unnecessary_wraps))]
pub fn sync_dir(dir: &Path) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        let dir = if dir.as_os_str().is_empty() {
            Path::new(".")
        } else {
            dir
        };
        #[cfg(test)]
        tests::SYNC_TRACE.with_borrow_mut(|trace| {
            if let Some(trace) = trace {
                trace
                    .calls
                    .push((dir.to_path_buf(), std::fs::read(&trace.target)));
            }
        });
        File::open(dir).and_then(|directory| directory.sync_all())
    }
    #[cfg(windows)]
    {
        let _ = dir;
        Ok(())
    }
}

/// Syncs directories from the bottom up.
///
/// With a lexical `root`, syncs both `dir` and `root` and all directories between them.
/// Without a bound, resolves `dir` and syncs its proper ancestors through the filesystem
/// root. Entries traversed only before resolution, such as symlinks, must already be
/// durable.
///
/// On Windows this is a no-op. Write-through file publication does not make newly
/// created directories durable.
///
/// # Errors
///
/// * If the bound is not a lexical prefix, the unbounded path cannot be resolved,
///   or a directory could not be opened or synced.
#[cfg_attr(windows, allow(clippy::unnecessary_wraps))]
pub fn sync_up_to(dir: &Path, root: Option<&Path>) -> io::Result<()> {
    #[cfg(not(windows))]
    {
        let resolved;
        let (dir, skip, count) = if let Some(root) = root {
            let suffix = dir.strip_prefix(root).map_err(|_| {
                io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("{} is outside sync root {}", dir.display(), root.display()),
                )
            })?;
            (dir, 0, suffix.components().count() + 1)
        } else {
            let path = if dir.as_os_str().is_empty() {
                Path::new(".")
            } else {
                dir
            };
            resolved = path.canonicalize().map_err(|err| {
                io::Error::new(err.kind(), format!("resolving {}: {err}", path.display()))
            })?;
            (resolved.as_path(), 1, usize::MAX)
        };
        for ancestor in dir.ancestors().skip(skip).take(count) {
            sync_dir(ancestor).map_err(|err| {
                io::Error::new(
                    err.kind(),
                    format!("syncing directory {}: {err}", ancestor.display()),
                )
            })?;
        }
        Ok(())
    }
    #[cfg(windows)]
    {
        let _ = (dir, root);
        Ok(())
    }
}

/// Publishes `tmp` under a new name without replacing an existing target.
///
/// Returns whether the source name was moved. When linking is the only option, the
/// caller still owns the original name and must remove it before syncing the directory.
#[cfg(not(windows))]
fn publish_noclobber(tmp: &Path, target: &Path) -> io::Result<bool> {
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    match rename_exclusive(tmp, target) {
        Ok(()) => return Ok(true),
        Err(err)
            if matches!(
                err.raw_os_error(),
                Some(libc::ENOSYS | libc::EINVAL | libc::EOPNOTSUPP)
            ) => {}
        Err(err) => return Err(err),
    }

    // Hard links may be unsupported, e.g. on FAT. An ordinary rename would clobber.
    std::fs::hard_link(tmp, target)?;
    Ok(false)
}

#[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
fn rename_exclusive(tmp: &Path, target: &Path) -> io::Result<()> {
    use std::{ffi::CString, os::unix::ffi::OsStrExt};

    #[cfg(test)]
    if tests::EXCLUSIVE_RENAME_UNSUPPORTED.replace(false) {
        return Err(io::Error::from_raw_os_error(libc::EOPNOTSUPP));
    }

    let c_path = |path: &Path| {
        CString::new(path.as_os_str().as_bytes())
            .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err))
    };
    let tmp = c_path(tmp)?;
    let target = c_path(target)?;

    // Use the syscall directly to support libc versions without a renameat2 wrapper.
    // SAFETY: both pointers name live, NUL-terminated strings for the duration of the call.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    let result = unsafe {
        libc::syscall(
            libc::SYS_renameat2,
            libc::AT_FDCWD,
            tmp.as_ptr(),
            libc::AT_FDCWD,
            target.as_ptr(),
            libc::RENAME_NOREPLACE,
        )
    };
    // SAFETY: both pointers name live, NUL-terminated strings for the duration of the call.
    #[cfg(target_vendor = "apple")]
    let result = unsafe { libc::renamex_np(tmp.as_ptr(), target.as_ptr(), libc::RENAME_EXCL) };

    if result == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

#[cfg(windows)]
mod win {
    use std::io;
    use std::os::windows::ffi::OsStrExt;
    use std::os::windows::io::{AsRawHandle, FromRawHandle, RawHandle};
    use std::path::Path;

    use windows_sys::Win32::Foundation::{
        ERROR_INVALID_FUNCTION, ERROR_INVALID_PARAMETER, ERROR_NOT_SUPPORTED, INVALID_HANDLE_VALUE,
    };
    use windows_sys::Win32::Storage::FileSystem::{
        DELETE, FILE_FLAG_WRITE_THROUGH, FILE_RENAME_INFO, FILE_SHARE_DELETE, FILE_SHARE_READ,
        FILE_SHARE_WRITE, FileRenameInfo, FileRenameInfoEx, ReOpenFile, SYNCHRONIZE,
        SetFileInformationByHandle,
    };

    // winbase.h; windows-sys keeps these under a feature we do not otherwise need.
    const FILE_RENAME_FLAG_REPLACE_IF_EXISTS: u32 = 0x1;
    const FILE_RENAME_FLAG_POSIX_SEMANTICS: u32 = 0x2;

    const SHARE_ALL: u32 = FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE;

    /// Renames the open, already synced `file` to `target` with a write-through rename,
    /// working on the file object rather than its path, so the file published is the one
    /// written even if its temporary name was removed or reused meanwhile. `file` is
    /// closed before the rename. Without `replace` the rename fails with
    /// [`io::ErrorKind::AlreadyExists`] if `target` exists, leaving it alone.
    pub(super) fn publish(file: std::fs::File, target: &Path, replace: bool) -> io::Result<()> {
        // SAFETY: `file` owns a valid handle for the duration of the call.
        let handle = unsafe {
            ReOpenFile(
                file.as_raw_handle(),
                DELETE | SYNCHRONIZE,
                SHARE_ALL,
                FILE_FLAG_WRITE_THROUGH,
            )
        };
        if handle == INVALID_HANDLE_VALUE {
            return Err(io::Error::last_os_error());
        }
        // SAFETY: `handle` is a fresh, valid handle that nothing else owns.
        let renamer = unsafe { std::fs::File::from_raw_handle(handle as RawHandle) };
        // The reopened handle holds the same file object; the writer is not needed for the
        // rename.
        drop(file);
        rename(&renamer, target, replace)
    }

    /// Renames the file behind `file` (opened write-through with `DELETE`) to `target`.
    /// Replacing tries `FileRenameInfoEx` with POSIX semantics and falls back to the legacy
    /// class on the codes a filesystem without it returns (Git for Windows retries on the
    /// same set). Not replacing uses the legacy class, whose collision status
    /// (`STATUS_OBJECT_NAME_COLLISION`) is documented for `ReplaceIfExists` false.
    fn rename(file: &std::fs::File, target: &Path, replace: bool) -> io::Result<()> {
        let name = wide_absolute(target)?;
        if !replace {
            return set_rename_info(file, &name, Class::Legacy { replace: false });
        }
        match set_rename_info(file, &name, Class::PosixReplace) {
            Err(err)
                if [
                    ERROR_INVALID_PARAMETER,
                    ERROR_NOT_SUPPORTED,
                    ERROR_INVALID_FUNCTION,
                ]
                .iter()
                .any(|&code| err.raw_os_error() == Some(code.cast_signed())) =>
            {
                set_rename_info(file, &name, Class::Legacy { replace: true }).map_err(|legacy| {
                    io::Error::new(
                        legacy.kind(),
                        format!("{legacy} (after FileRenameInfoEx failed: {err})"),
                    )
                })
            }
            other => other,
        }
    }

    /// `target` as a long-path destination, UTF-16 without a NUL terminator: the whole
    /// path made absolute (`GetFullPathNameW`, the normalization Win32 applies to the same
    /// spelling) and then given the verbatim prefix, `\\?\` for a disk path and `\\?\UNC\`
    /// for a share, so a target past `MAX_PATH` does not depend on system long-path
    /// support. The caller's namespace is kept (the mapped drive or the share it named), so
    /// the rename and the `std::fs` collision check that follows, which normalizes the same
    /// input the same way, name the same place. Already verbatim disk and UNC paths pass
    /// unchanged. Device-namespace, NT-prefixed and other verbatim forms are refused: a
    /// repository does not live there, and passing them through would leave them without
    /// the long-path form. Not `canonicalize`: that resolves junctions and mapped drives
    /// to a second spelling and needs a normalized-name query that can fail on SMB. The
    /// prefix is spelled here rather than through `hodd_vss::path`, which this crate does
    /// not depend on; classification is std's prefix parser, with no grammar of its own.
    fn wide_absolute(target: &Path) -> io::Result<Vec<u16>> {
        use std::path::{Component, Prefix};

        let refuse = |what: &str| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("{what}: `{}`", target.display()),
            )
        };
        let raw: Vec<u16> = target.as_os_str().encode_wide().collect();
        if raw.starts_with(&r"\??\".encode_utf16().collect::<Vec<_>>()) {
            return Err(refuse("NT namespace paths are not accepted"));
        }
        let absolute = std::path::absolute(target)?;
        let mut components = absolute.components();
        let prefix = match components.next() {
            Some(Component::Prefix(prefix)) => prefix.kind(),
            _ => return Err(refuse("not a disk or UNC path")),
        };
        let rooted = matches!(components.next(), Some(Component::RootDir));
        let wide: Vec<u16> = absolute.as_os_str().encode_wide().collect();
        let named_share = |server: &std::ffi::OsStr, share: &std::ffi::OsStr| {
            !server.is_empty() && !share.is_empty()
        };
        let out = match prefix {
            Prefix::Disk(_) if rooted => [r"\\?\".encode_utf16().collect(), wide].concat(),
            Prefix::UNC(server, share) if named_share(server, share) => {
                // `\\server\share...` becomes `\\?\UNC\server\share...`.
                [r"\\?\UNC".encode_utf16().collect(), wide[1..].to_vec()].concat()
            }
            Prefix::VerbatimDisk(_) if rooted => wide,
            Prefix::VerbatimUNC(server, share) if named_share(server, share) => wide,
            _ => return Err(refuse("not a disk or UNC path")),
        };
        if out.contains(&0) {
            return Err(refuse("path contains a NUL character"));
        }
        Ok(out)
    }

    #[derive(Clone, Copy)]
    enum Class {
        PosixReplace,
        Legacy { replace: bool },
    }

    /// One `SetFileInformationByHandle` rename of `file` to `name` (no NUL terminator).
    fn set_rename_info(file: &std::fs::File, name: &[u16], class: Class) -> io::Result<()> {
        #[cfg(test)]
        if matches!(class, Class::PosixReplace)
            && super::tests::POSIX_RENAME_UNSUPPORTED.replace(false)
        {
            return Err(io::Error::from_raw_os_error(
                ERROR_NOT_SUPPORTED.cast_signed(),
            ));
        }
        let too_long = || io::Error::new(io::ErrorKind::InvalidInput, "path too long");
        let name_offset = std::mem::offset_of!(FILE_RENAME_INFO, FileName);
        let size = (name_offset + (name.len() + 1) * 2).max(size_of::<FILE_RENAME_INFO>());
        let size_u32 = u32::try_from(size).map_err(|_| too_long())?;
        let name_bytes = u32::try_from(name.len() * 2).map_err(|_| too_long())?;
        // u64 storage keeps the HANDLE field aligned; zeroed, so the terminator is in place.
        let mut buf = vec![0u64; size.div_ceil(8)];
        let info = buf.as_mut_ptr().cast::<FILE_RENAME_INFO>();
        // SAFETY: `buf` is zeroed, aligned for FILE_RENAME_INFO and at least `size` bytes,
        // which covers the header and the name plus its terminator at `FileName`.
        unsafe {
            match class {
                Class::PosixReplace => {
                    (*info).Anonymous.Flags =
                        FILE_RENAME_FLAG_REPLACE_IF_EXISTS | FILE_RENAME_FLAG_POSIX_SEMANTICS;
                }
                Class::Legacy { replace } => {
                    (*info).Anonymous.ReplaceIfExists = u8::from(replace);
                }
            }
            (*info).RootDirectory = std::ptr::null_mut();
            (*info).FileNameLength = name_bytes;
            std::ptr::copy_nonoverlapping(
                name.as_ptr(),
                (&raw mut (*info).FileName).cast::<u16>(),
                name.len(),
            );
        }
        let class = match class {
            Class::PosixReplace => FileRenameInfoEx,
            Class::Legacy { .. } => FileRenameInfo,
        };
        // SAFETY: the handle is open for the call's duration and `buf` holds `size_u32`
        // initialised bytes laid out as FILE_RENAME_INFO.
        let ok = unsafe {
            SetFileInformationByHandle(file.as_raw_handle(), class, buf.as_ptr().cast(), size_u32)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    #[cfg(not(windows))]
    pub(super) struct SyncTrace {
        pub(super) target: PathBuf,
        pub(super) calls: Vec<(PathBuf, io::Result<Vec<u8>>)>,
    }

    thread_local! {
        #[cfg(not(windows))]
        pub(super) static SYNC_TRACE: std::cell::RefCell<Option<SyncTrace>> = const {
            std::cell::RefCell::new(None)
        };
        #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
        pub(super) static EXCLUSIVE_RENAME_UNSUPPORTED: std::cell::Cell<bool> = const {
            std::cell::Cell::new(false)
        };
        #[cfg(windows)]
        pub(super) static POSIX_RENAME_UNSUPPORTED: std::cell::Cell<bool> = const {
            std::cell::Cell::new(false)
        };
    }

    fn names(dir: &Path) -> anyhow::Result<Vec<String>> {
        let mut names = std::fs::read_dir(dir)?
            .map(|e| Ok(e?.file_name().to_string_lossy().into_owned()))
            .collect::<anyhow::Result<Vec<_>>>()?;
        names.sort();
        Ok(names)
    }

    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    #[test]
    fn hard_link_fallback_preserves_occupied_targets_and_removes_temps() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let target = dir.path().join("out");
        for (content, published) in [(b"first".as_slice(), true), (b"second".as_slice(), false)] {
            let mut tmp = TempFile::create(dir.path(), ".t.tmp-")?;
            tmp.write_all(content)?;
            EXCLUSIVE_RENAME_UNSUPPORTED.set(true);
            assert_eq!(tmp.commit(&target, false)?, published);
            assert!(!EXCLUSIVE_RENAME_UNSUPPORTED.get());
            assert_eq!(std::fs::read(&target)?, b"first");
            assert_eq!(names(dir.path())?, ["out"]);
        }
        Ok(())
    }

    /// A directory in the temporary's place cannot be removed as a file.
    #[test]
    fn a_failed_cleanup_goes_to_the_report() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let (tx, messages) = std::sync::mpsc::channel();
        let mut tmp = TempFile::create(dir.path(), ".t.tmp-")?
            .report_cleanup_to(Some(Box::new(move |message| _ = tx.send(message))));
        let path = tmp.path().to_path_buf();
        drop(tmp.file.take());
        std::fs::remove_file(&path)?;
        std::fs::create_dir(&path)?;
        drop(tmp);
        let message = messages.try_recv()?;
        assert!(message.contains(&path.display().to_string()), "{message}");
        assert!(messages.try_recv().is_err());
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn publish_beyond_max_path() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let parent = dir.path().join("x".repeat(150)).join("y".repeat(150));
        std::fs::create_dir_all(&parent)?;
        let target = parent.join("out");
        let mut tmp = TempFile::create(&parent, ".t.tmp-")?;
        tmp.write_all(b"first")?;
        assert!(tmp.commit(&target, false)?);
        let verbatim = parent.canonicalize()?;
        let mut tmp = TempFile::create(&verbatim, ".t.tmp-")?;
        tmp.write_all(b"second")?;
        tmp.replace_durably(OsStr::new("out"))?;
        assert_eq!(std::fs::read(&target)?, b"second");
        assert_eq!(names(&parent)?, ["out"]);
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn durable_replace_falls_back_to_legacy_rename() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let target = dir.path().join("out");
        std::fs::write(&target, b"old")?;
        let mut tmp = TempFile::create(dir.path(), ".t.tmp-")?;
        tmp.write_all(b"new")?;
        POSIX_RENAME_UNSUPPORTED.set(true);
        tmp.replace_durably(OsStr::new("out"))?;
        assert!(!POSIX_RENAME_UNSUPPORTED.get());
        assert_eq!(std::fs::read(target)?, b"new");
        assert_eq!(names(dir.path())?, ["out"]);
        Ok(())
    }

    #[cfg(not(windows))]
    fn trace_syncs(
        target: &Path,
        publish: impl FnOnce() -> anyhow::Result<()>,
    ) -> anyhow::Result<Vec<(PathBuf, Option<Vec<u8>>)>> {
        SYNC_TRACE.set(Some(SyncTrace {
            target: target.to_path_buf(),
            calls: Vec::new(),
        }));
        let result = publish();
        let trace = SYNC_TRACE
            .take()
            .ok_or_else(|| anyhow::anyhow!("missing sync trace"))?;
        result?;
        Ok(trace
            .calls
            .into_iter()
            .map(|(dir, content)| (dir, content.ok()))
            .collect())
    }

    #[cfg(not(windows))]
    #[test]
    fn durable_replace_syncs_directory_after_publishing() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let target = dir.path().join("out");
        std::fs::write(&target, b"old")?;
        let mut tmp = TempFile::create(dir.path(), ".t.tmp-")?;
        tmp.write_all(b"new")?;
        let syncs = trace_syncs(&target, || Ok(tmp.replace_durably(OsStr::new("out"))?))?;
        assert_eq!(syncs, [(dir.path().to_path_buf(), Some(b"new".to_vec()))]);
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn local_writes_sync_the_chain_above_a_directory_once_and_the_directory_always()
    -> anyhow::Result<()> {
        use crate::{BackendFile, FileType, Id, WriteBackend, backends::LocalBackend};

        let dir = hodd_test_fixture::TestDir::new()?;
        let root = dir.path().to_path_buf();
        LocalBackend::new(&root).create()?;
        let data = root.join(FileType::Pack.dirname());
        let shard = data.join("aa");
        let new = Some(b"new".to_vec());
        let write = |backend: &LocalBackend, last: char| {
            let id: Id = format!("{}{last}", "a".repeat(63)).parse()?;
            trace_syncs(&shard.join(id.to_hex()), || {
                let content = bytes::Bytes::from_static(b"new");
                Ok(backend.write_bytes(BackendFile::UnclassifiedPack, &id, content.into())?)
            })
        };
        // The shard's own entry is durable before a file goes into it.
        let first = [
            (data, None),
            (root.clone(), None),
            (shard.clone(), new.clone()),
        ];
        let later = [(shard.clone(), new.clone())];

        let backend = LocalBackend::new(&root);
        let clone = backend.clone();
        assert_eq!(write(&backend, '0')?, first);
        assert_eq!(write(&clone, '1')?, later);
        // An identical file under the name gets the sync too.
        assert_eq!(write(&backend, '1')?, later);
        // Another process knows nothing of what this one has synced.
        assert_eq!(write(&LocalBackend::new(&root), '2')?, first);

        std::fs::remove_dir_all(&shard)?;
        assert_eq!(write(&backend, '3')?, first);

        let id = Id::default();
        let config = root.join(FileType::CONFIG_NAME);
        let syncs = trace_syncs(&config, || {
            let content = bytes::Bytes::from_static(b"new");
            Ok(backend.write_bytes(BackendFile::Config, &id, content.into())?)
        })?;
        assert_eq!(syncs, [(root, new)]);
        Ok(())
    }

    #[cfg(not(windows))]
    #[test]
    fn bounded_sync_accepts_a_shared_dot_dot_prefix() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let sibling = fixture.path().join("sibling");
        std::fs::create_dir(&sibling)?;
        let root = sibling.join("..").join("repo");
        let dir = root.join("data").join("shard");
        std::fs::create_dir_all(&dir)?;

        sync_up_to(&dir, Some(&root))?;
        let err = sync_up_to(&dir, Some(&sibling.join("other"))).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        Ok(())
    }

    #[test]
    fn replace_durably_publishes_and_refuses_names_it_would_sweep() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let mut tmp = TempFile::create(dir.path(), ".t.tmp-")?;
        let name = tmp.path().file_name().map(OsStr::to_os_string);
        assert!(
            name.as_ref()
                .and_then(|n| n.to_str())
                .is_some_and(|n| is_temp_name(n, ".t.tmp-"))
        );
        tmp.write_all(b"new")?;
        tmp.replace_durably(OsStr::new("out"))?;
        assert_eq!(std::fs::read(dir.path().join("out"))?, b"new");
        for bad in [".t.tmp-x", "a/b", "", "..", "out/"] {
            let tmp = TempFile::create(dir.path(), ".t.tmp-")?;
            assert!(
                matches!(
                    tmp.replace_durably(OsStr::new(bad)),
                    Err(ReplaceError::NotPublished(_))
                ),
                "{bad:?}"
            );
        }
        assert_eq!(names(dir.path())?, ["out"]);
        assert!(TempFile::create(dir.path(), "a/b").is_err());
        Ok(())
    }

    #[test]
    fn remove_leftovers_takes_exact_names_only() -> anyhow::Result<()> {
        let dir = hodd_test_fixture::TestDir::new()?;
        let hex = "0123456789abcdef0123456789abcdef";
        // Other digits than `hex`, so both names coexist on a case-insensitive volume.
        let upper = "FEDCBA9876543210FEDCBA9876543210";
        for name in [
            format!(".t.tmp-{hex}"),
            format!(".t.tmp-{upper}"),
            format!(".t.tmp-{hex}0"),
            format!(".u.tmp-{hex}"),
        ] {
            std::fs::write(dir.path().join(name), "")?;
        }
        std::fs::create_dir(dir.path().join(format!(".t.tmp-{}", "f".repeat(32))))?;
        remove_leftovers(dir.path(), ".t.tmp-");
        assert_eq!(
            names(dir.path())?,
            [
                format!(".t.tmp-{hex}0"),
                format!(".t.tmp-{upper}"),
                format!(".t.tmp-{}", "f".repeat(32)),
                format!(".u.tmp-{hex}"),
            ]
        );
        Ok(())
    }
}
