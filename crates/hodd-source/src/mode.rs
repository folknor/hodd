//! Go `os.FileMode` encoding, as restic stores `mode`.

/// Go `os.ModeDir`.
pub const MODE_DIR: u32 = 1 << 31;
/// Go `os.ModeSymlink`.
pub const MODE_SYMLINK: u32 = 1 << 27;
/// Go `os.ModeNamedPipe`.
#[cfg(not(windows))]
pub const MODE_NAMED_PIPE: u32 = 1 << 25;
/// Go `os.ModeSocket`.
#[cfg(not(windows))]
pub const MODE_SOCKET: u32 = 1 << 24;
/// Go `os.ModeDevice`.
#[cfg(not(windows))]
pub const MODE_DEVICE: u32 = 1 << 26;
/// Go `os.ModeCharDevice`.
#[cfg(not(windows))]
pub const MODE_CHAR_DEVICE: u32 = 1 << 21;

/// Converts Unix permission and special bits to Go `os.FileMode`.
#[cfg(not(windows))]
pub(crate) fn unix_permissions(mode: u32) -> u32 {
    const MODE_SETUID: u32 = 1 << 23;
    const MODE_SETGID: u32 = 1 << 22;
    const MODE_STICKY: u32 = 1 << 20;

    let mut permissions = mode & 0o777;
    if mode & 0o4000 != 0 {
        permissions |= MODE_SETUID;
    }
    if mode & 0o2000 != 0 {
        permissions |= MODE_SETGID;
    }
    if mode & 0o1000 != 0 {
        permissions |= MODE_STICKY;
    }
    permissions
}

/// `FILE_ATTRIBUTE_READONLY`.
#[cfg(any(windows, test))]
pub const FILE_ATTRIBUTE_READONLY: u32 = 0x1;

#[cfg(windows)]
const _: () = assert!(
    FILE_ATTRIBUTE_READONLY == windows_sys::Win32::Storage::FileSystem::FILE_ATTRIBUTE_READONLY
);

/// What restic on Windows records: files `0o666` (`0o444` if read-only), directories
/// `ModeDir | 0o777`, symlinks `ModeSymlink | 0o777` (Go's `syscall` Windows stat).
#[must_use]
#[cfg(any(windows, test))]
pub fn windows_mode(kind: ModeKind, attributes: u32) -> u32 {
    match kind {
        ModeKind::Dir => MODE_DIR | 0o777,
        ModeKind::Symlink => MODE_SYMLINK | 0o777,
        ModeKind::File if attributes & FILE_ATTRIBUTE_READONLY != 0 => 0o444,
        ModeKind::File => 0o666,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg(any(windows, test))]
pub enum ModeKind {
    File,
    Dir,
    Symlink,
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn modes() {
        assert_eq!(windows_mode(ModeKind::File, 0x20), 0o666);
        assert_eq!(windows_mode(ModeKind::File, 0x21), 0o444);
        assert_eq!(windows_mode(ModeKind::Dir, 0x10), 0x8000_01ff);
        assert_eq!(windows_mode(ModeKind::Symlink, 0x400), 0x0800_01ff);
    }
}
