//! Source-root discovery, live mount topology, and root verification in the shadow.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows_core::{BOOL, GUID};
use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_NAME_OPENED,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileAttributeTagInfo, FileIdInfo, FindFirstVolumeMountPointW, FindNextVolumeMountPointW,
    FindVolumeMountPointClose, GetDriveTypeW, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, GetVolumeNameForVolumeMountPointW, OPEN_EXISTING, VOLUME_NAME_DOS,
    VOLUME_NAME_GUID,
};
use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

use super::com::Budget;
use super::sys::IVssBackupComponents;
use crate::error::{Error, ErrorKind};
use crate::path::{
    Ancestor, BACKSLASH, ParsedPath, classify_ancestor, is_cloud_tag, is_extended_unc_path,
    mount_folder_components, push_component, split_components, split_volume_path,
};
use crate::plan::{MountFolders, SourceRoot, Topology, Unlocated};
use crate::types::BelowPartlyPresent;

#[expect(
    clippy::cast_possible_truncation,
    reason = "a small fixed-size struct, far below u32::MAX"
)]
const TAG_INFO_SIZE: u32 = size_of::<FILE_ATTRIBUTE_TAG_INFO>() as u32;

pub(crate) fn nul_terminated(s: &[u16]) -> Vec<u16> {
    let mut v = s.to_vec();
    v.push(0);
    v
}

pub(crate) fn to_path(s: &[u16]) -> PathBuf {
    PathBuf::from(OsString::from_wide(s))
}

pub(crate) fn lossy(s: &[u16]) -> String {
    String::from_utf16_lossy(s)
}

/// Reads a NUL-terminated wide string.
///
/// # Safety
/// `p` must be null or point to a NUL-terminated UTF-16 string.
pub(crate) unsafe fn from_pwstr(p: *const u16) -> Vec<u16> {
    if p.is_null() {
        return Vec::new();
    }
    let mut len = 0;
    // SAFETY: caller guarantees NUL termination.
    unsafe {
        while *p.add(len) != 0 {
            len += 1;
        }
        std::slice::from_raw_parts(p, len).to_vec()
    }
}

fn win32_err(op: &'static str, path: &[u16]) -> Error {
    win32_error(op, path, io::Error::last_os_error())
}

fn win32_error(op: &'static str, path: &[u16], source: io::Error) -> Error {
    Error::new(ErrorKind::Win32 {
        op,
        path: Some(to_path(path)),
        source,
    })
}

struct Handle(HANDLE);

impl Drop for Handle {
    fn drop(&mut self) {
        // SAFETY: a valid handle we own.
        let _ = unsafe { CloseHandle(self.0) };
    }
}

/// Opens `path` without following a final reparse point.
fn open_no_follow(path: &[u16], access: u32, budget: &Budget) -> Result<Handle, Error> {
    const OP: &str = "CreateFileW";
    budget.check(OP)?;
    open_with(path, access, 0).map_err(|source| win32_error(OP, path, source))
}

/// Classifies the directory `path` above a source root in a shadow copy
/// ([`classify_ancestor`]). Follows no final reparse point and recalls nothing. The walker and
/// [`verify_root`] both ask here, so they make the same calls and apply the same rule.
pub fn probe_ancestor(path: &[u16]) -> io::Result<Ancestor> {
    let handle = open_with(path, FILE_READ_ATTRIBUTES, FILE_FLAG_OPEN_NO_RECALL)?;
    let info = tag_info(&handle)?;
    Ok(classify_ancestor(info.FileAttributes, info.ReparseTag))
}

fn open_with(path: &[u16], access: u32, flags: u32) -> io::Result<Handle> {
    let z = nul_terminated(path);
    // SAFETY: NUL-terminated path; null security attributes and template.
    let h = unsafe {
        CreateFileW(
            z.as_ptr(),
            access,
            FILE_SHARE_READ | FILE_SHARE_WRITE | FILE_SHARE_DELETE,
            std::ptr::null(),
            OPEN_EXISTING,
            FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT | flags,
            std::ptr::null_mut(),
        )
    };
    if h == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    Ok(Handle(h))
}

fn tag_info(h: &Handle) -> io::Result<FILE_ATTRIBUTE_TAG_INFO> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: buffer of the declared size for this information class.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            h.0,
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            TAG_INFO_SIZE,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error());
    }
    Ok(info)
}

/// The no-follow open tests the final component, and Windows resolves any ancestor
/// junctions or drive aliases. The opened handle gives the actual volume and relative
/// path. A drive or mount prefix query cannot recover the relative path through an
/// alias such as `W:\Alias` pointing to `C:\Data`.
pub(crate) fn discover(root: &ParsedPath, budget: &Budget) -> Result<SourceRoot, Error> {
    let original = root.original();
    let drive = nul_terminated(&root.drive_root());
    budget.check("GetDriveTypeW")?;
    // SAFETY: NUL-terminated.
    let kind = unsafe { GetDriveTypeW(drive.as_ptr()) };
    if kind == DRIVE_REMOTE {
        return Err(Error::new(ErrorKind::NotLocal {
            root: to_path(&original),
        }));
    }
    let h = open_no_follow(&root.verbatim(), FILE_READ_ATTRIBUTES, budget)?;
    if let Some(tag) = redirecting_tag(&h, &original, budget)? {
        return Err(Error::new(ErrorKind::RootIsReparsePoint {
            root: to_path(&original),
            tag,
        }));
    }
    let final_path = match query_final_path(&h, &original, VOLUME_NAME_GUID, budget) {
        Ok(path) => path,
        Err(error) if matches!(&error.kind, ErrorKind::Win32 { .. }) => {
            // A share has no volume GUID. Check the resolved handle's DOS path for
            // UNC, using the opened name to avoid SMB normalization queries.
            let resolved =
                query_final_path(&h, &original, VOLUME_NAME_DOS | FILE_NAME_OPENED, budget);
            if resolved.is_ok_and(|path| is_extended_unc_path(&path)) {
                return Err(Error::new(ErrorKind::NotLocal {
                    root: to_path(&original),
                }));
            }
            return Err(error);
        }
        Err(error) => return Err(error),
    };
    let (volume, rel) = split_volume_path(&final_path).ok_or_else(|| {
        Error::new(ErrorKind::Win32 {
            op: "GetFinalPathNameByHandleW",
            path: Some(to_path(&original)),
            source: io::Error::new(io::ErrorKind::InvalidData, "not a volume GUID path"),
        })
    })?;
    Ok(SourceRoot {
        original: root.clone(),
        volume,
        rel,
        file_id: file_id(&h, &original, budget)?,
    })
}

/// The handle's reparse tag, unless it is a cloud one: any other tag may lead names
/// elsewhere, or is one hodd cannot read through. A cloud directory is an ordinary place for
/// a root to be or to lie under. The root's own recall attribute is left to the walker, which
/// judges the root from its own handle and can fail it alone.
fn redirecting_tag(h: &Handle, path: &[u16], budget: &Budget) -> Result<Option<u32>, Error> {
    const OP: &str = "GetFileInformationByHandleEx";
    budget.check(OP)?;
    let info = tag_info(h).map_err(|source| win32_error(OP, path, source))?;
    let tagged = info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    Ok((tagged && !is_cloud_tag(info.ReparseTag)).then_some(info.ReparseTag))
}

fn file_id(h: &Handle, path: &[u16], budget: &Budget) -> Result<[u8; 16], Error> {
    const OP: &str = "GetFileInformationByHandleEx(FileIdInfo)";
    #[expect(clippy::cast_possible_truncation, reason = "a small fixed-size struct")]
    const SIZE: u32 = size_of::<FILE_ID_INFO>() as u32;
    budget.check(OP)?;
    let mut info = FILE_ID_INFO::default();
    // SAFETY: buffer of the declared size for this information class.
    let ok = unsafe { GetFileInformationByHandleEx(h.0, FileIdInfo, (&raw mut info).cast(), SIZE) };
    if ok == 0 {
        return Err(win32_err(OP, path));
    }
    if info.FileId.Identifier == [0; 16] {
        return Err(Error::new(ErrorKind::Win32 {
            op: OP,
            path: Some(to_path(path)),
            source: io::Error::new(io::ErrorKind::Unsupported, "filesystem returned no file ID"),
        }));
    }
    Ok(info.FileId.Identifier)
}

/// Validate the discovered location before handing out any map. A no-follow open
/// only protects its final component, so check each ancestor before opening the next.
/// The device came from this root's planned volume and the shadow is read-only.
///
/// The check is made in the shadow, where the walker will look: the live directory can have
/// changed since, and may show other attributes with its provider attached.
pub(crate) fn verify_root(
    source: &SourceRoot,
    device: &[u16],
    below: BelowPartlyPresent,
    budget: &Budget,
) -> Result<(), Error> {
    let changed = |shadow: &[u16]| {
        Error::new(ErrorKind::ShadowRootChanged {
            root: to_path(&source.original.original()),
            shadow: to_path(shadow),
        })
    };
    // Compare the full ID on the planned volume's shadow. Opening the bare device
    // with its trailing separator opens the root directory for drive-root sources.
    let (handle, path) = open_shadow_leaf(
        device,
        source.rel.iter().map(Vec::as_slice),
        FILE_READ_ATTRIBUTES,
        budget,
        |path, ancestor| match (ancestor, below) {
            (Ancestor::Passable, _) | (Ancestor::PartlyPresent, BelowPartlyPresent::Accept) => {
                Ok(())
            }
            (Ancestor::PartlyPresent, BelowPartlyPresent::Refuse) => {
                Err(Error::new(ErrorKind::RootBelowPartlyPresent {
                    paths: Box::new((to_path(&source.original.original()), to_path(path))),
                }))
            }
            (Ancestor::Refused, _) => Err(changed(path)),
        },
    )?;
    if redirecting_tag(&handle, &path, budget)?.is_some()
        || file_id(&handle, &path, budget)? != source.file_id
    {
        return Err(changed(&path));
    }
    Ok(())
}

/// Walk the immutable shadow top-down. `admit` decides on each ancestor before anything below
/// it is opened. The leaf is not judged, so the caller can inspect its metadata.
fn open_shadow_leaf<'a>(
    device: &[u16],
    mut components: impl DoubleEndedIterator<Item = &'a [u16]>,
    access: u32,
    budget: &Budget,
    admit: impl Fn(&[u16], Ancestor) -> Result<(), Error>,
) -> Result<(Handle, Vec<u16>), Error> {
    const OP: &str = "probing a shadow ancestor";
    let mut path = device.to_vec();
    if let Some(leaf) = components.next_back() {
        for component in components {
            push_component(&mut path, component);
            budget.check(OP)?;
            let ancestor =
                probe_ancestor(&path).map_err(|source| win32_error(OP, &path, source))?;
            admit(&path, ancestor)?;
        }
        push_component(&mut path, leaf);
    }
    Ok((open_no_follow(&path, access, budget)?, path))
}

fn query_final_path(
    h: &Handle,
    original: &[u16],
    flags: u32,
    budget: &Budget,
) -> Result<Vec<u16>, Error> {
    let mut capacity: u32 = 512;
    let mut buf = vec![0u16; capacity as usize];
    loop {
        budget.check("GetFinalPathNameByHandleW")?;
        // SAFETY: buffer length passed in characters.
        let n = unsafe { GetFinalPathNameByHandleW(h.0, buf.as_mut_ptr(), capacity, flags) };
        if n == 0 {
            return Err(win32_err("GetFinalPathNameByHandleW", original));
        }
        if n < capacity {
            buf.truncate(n as usize);
            return Ok(buf);
        }
        capacity = n.saturating_add(1);
        buf.resize(capacity as usize, 0);
    }
}

/// The live topology plus the requester's `IsVolumeSupported`.
pub(crate) struct LiveTopology<'a> {
    pub components: &'a IVssBackupComponents,
    pub budget: &'a Budget,
}

/// Gets the mount directory's own normalized name. In particular, the final component
/// must be opened without following the reparse point into the mounted volume. Trim
/// the trailing separator and require the normalized folder to be on the parent volume.
fn normalized_mount_folder(
    volume: &[u16],
    folder: &[u16],
    budget: &Budget,
) -> Result<Vec<Vec<u16>>, Error> {
    let mut path = volume.to_vec();
    path.extend_from_slice(folder.strip_suffix(&[BACKSLASH]).unwrap_or(folder));
    let handle = open_no_follow(&path, 0, budget)?;
    let final_path = query_final_path(&handle, &path, VOLUME_NAME_GUID, budget)?;
    mount_folder_components(volume, &final_path).ok_or_else(|| {
        Error::new(ErrorKind::Win32 {
            op: "GetFinalPathNameByHandleW",
            path: Some(to_path(&path)),
            source: io::Error::new(
                io::ErrorKind::InvalidData,
                "mount folder did not resolve to a directory path on its parent volume",
            ),
        })
    })
}

/// Normalized components of the deepest directory above the mount folder `components` that
/// can be located. Goes top-down and stops at the first component that fails or has a
/// [`redirecting_tag`]: a name below one could lead elsewhere and prove nothing about the folder.
fn located_ancestor(
    volume: &[u16],
    components: &[Vec<u16>],
    budget: &Budget,
) -> Result<Vec<Vec<u16>>, Error> {
    let mut path = volume.to_vec();
    let mut located = Vec::new();
    for component in components.iter().take(components.len().saturating_sub(1)) {
        push_component(&mut path, component);
        let step = open_no_follow(&path, FILE_READ_ATTRIBUTES, budget).and_then(|handle| {
            if redirecting_tag(&handle, &path, budget)?.is_some() {
                return Ok(None);
            }
            let final_path = query_final_path(&handle, &path, VOLUME_NAME_GUID, budget)?;
            Ok(mount_folder_components(volume, &final_path))
        });
        match step {
            Ok(Some(name)) => located = name,
            Err(e) if matches!(&e.kind, ErrorKind::Timeout { .. }) => return Err(e),
            Ok(None) | Err(_) => break,
        }
    }
    Ok(located)
}

// Size for a maximum-length extended path including the terminator. The mount
// enumeration API does not return a required size as GetFinalPathNameByHandleW does.
const MOUNT_BUF: u32 = 32_768;
/// The result is a volume GUID path (49 characters with the NUL), independent of
/// the input mount path length.
const VOLUME_NAME_BUF: u32 = 64;

impl Topology for LiveTopology<'_> {
    type Error = Error;

    fn mount_folders(&mut self, volume: &[u16]) -> Result<MountFolders<Error>, Error> {
        let mut out = MountFolders {
            located: Vec::new(),
            unlocated: Vec::new(),
        };
        self.budget.check("FindFirstVolumeMountPointW")?;
        let z = nul_terminated(volume);
        let mut buf = vec![0u16; MOUNT_BUF as usize];
        // SAFETY: NUL-terminated root, buffer length in characters.
        let h = unsafe { FindFirstVolumeMountPointW(z.as_ptr(), buf.as_mut_ptr(), MOUNT_BUF) };
        if h == INVALID_HANDLE_VALUE {
            let e = io::Error::last_os_error();
            if e.raw_os_error() == Some(ERROR_NO_MORE_FILES.cast_signed()) {
                return Ok(out);
            }
            return Err(Error::new(ErrorKind::Win32 {
                op: "FindFirstVolumeMountPointW",
                path: Some(to_path(volume)),
                source: e,
            }));
        }
        struct Find(HANDLE);
        impl Drop for Find {
            fn drop(&mut self) {
                // SAFETY: a valid find handle we own.
                let _ = unsafe { FindVolumeMountPointClose(self.0) };
            }
        }
        let find = Find(h);
        loop {
            // SAFETY: the API wrote a NUL-terminated string into `buf`.
            let folder = unsafe { from_pwstr(buf.as_ptr()) };
            match normalized_mount_folder(volume, &folder, self.budget) {
                Ok(name) => out.located.push(name),
                Err(error) if matches!(&error.kind, ErrorKind::Timeout { .. }) => {
                    return Err(error);
                }
                Err(error) => {
                    // Debug only: the planner returns the error if the folder matters.
                    log::debug!("mount folder not located: {error}");
                    let components = split_components(&folder);
                    out.unlocated.push(Unlocated {
                        depth: components.len(),
                        ancestor: located_ancestor(volume, &components, self.budget)?,
                        error,
                    });
                }
            }
            self.budget.check("FindNextVolumeMountPointW")?;
            // SAFETY: as above.
            let ok = unsafe { FindNextVolumeMountPointW(find.0, buf.as_mut_ptr(), MOUNT_BUF) };
            if ok == 0 {
                let e = io::Error::last_os_error();
                if e.raw_os_error() == Some(ERROR_NO_MORE_FILES.cast_signed()) {
                    return Ok(out);
                }
                return Err(Error::new(ErrorKind::Win32 {
                    op: "FindNextVolumeMountPointW",
                    path: Some(to_path(volume)),
                    source: e,
                }));
            }
        }
    }

    fn mount_target(&mut self, volume: &[u16], folder: &[u16]) -> Result<Vec<u16>, Error> {
        self.budget.check("GetVolumeNameForVolumeMountPointW")?;
        let mut full = volume.to_vec();
        full.extend_from_slice(folder);
        if full.last() != Some(&BACKSLASH) {
            full.push(BACKSLASH);
        }
        let z = nul_terminated(&full);
        let mut buf = vec![0u16; VOLUME_NAME_BUF as usize];
        // SAFETY: NUL-terminated input; buffer length in characters.
        let ok = unsafe {
            GetVolumeNameForVolumeMountPointW(z.as_ptr(), buf.as_mut_ptr(), VOLUME_NAME_BUF)
        };
        if ok == 0 {
            return Err(win32_err("GetVolumeNameForVolumeMountPointW", &full));
        }
        // SAFETY: NUL-terminated on success.
        Ok(unsafe { from_pwstr(buf.as_ptr()) })
    }

    fn is_supported(&mut self, volume: &[u16]) -> Result<bool, Error> {
        let mut z = nul_terminated(volume);
        let mut supported = BOOL(0);
        // SAFETY: NUL-terminated volume name and writable out pointer.
        self.budget.call("IsVolumeSupported", || unsafe {
            self.components
                .IsVolumeSupported(GUID::zeroed(), z.as_mut_ptr(), &raw mut supported)
        })?;
        Ok(supported.as_bool())
    }
}

#[cfg(test)]
mod tests {
    use std::os::windows::ffi::OsStrExt;
    use std::time::{Duration, Instant};

    use super::*;
    use crate::path::{IO_REPARSE_TAG_SYMLINK, parse};

    #[test]
    fn root_verification_rejects_a_different_file_id() -> anyhow::Result<()> {
        // Use the test executable on its live volume to exercise the same handle
        // queries deterministically, without a VSS provider or a race with capture.
        let exe = std::env::current_exe()?;
        let wide: Vec<_> = exe.as_os_str().encode_wide().collect();
        let parsed = parse(&wide)?;
        let budget = Budget::until(Instant::now() + Duration::from_secs(30));
        let mut source = discover(&parsed, &budget)?;
        // Ordinary directories lie above the executable, so refusing changes nothing here.
        let below = BelowPartlyPresent::Refuse;
        verify_root(&source, &source.volume, below, &budget)?;
        source.file_id[0] ^= 1;
        let error = verify_root(&source, &source.volume, below, &budget).expect_err("ID mismatch");
        assert!(matches!(error.kind, ErrorKind::ShadowRootChanged { .. }));
        Ok(())
    }

    #[test]
    #[ignore = "needs Windows directory symlink privileges"]
    fn mount_walk_rejects_reparse_ancestors_but_opens_reparse_leaves() -> anyhow::Result<()> {
        let exe = std::env::current_exe()?;
        let parent = exe.parent().expect("test executable has a parent");
        let device: Vec<_> = parent.canonicalize()?.as_os_str().encode_wide().collect();
        let name = format!("vss-ancestor-probe-{}", std::process::id());
        let link = parent.join(&name);
        std::os::windows::fs::symlink_dir(parent, &link)?;
        struct RemoveLink(PathBuf);
        impl Drop for RemoveLink {
            fn drop(&mut self) {
                let _ = std::fs::remove_dir(&self.0);
            }
        }
        let _remove = RemoveLink(link);
        let alias: Vec<_> = name.encode_utf16().collect();
        let file: Vec<_> = exe
            .file_name()
            .expect("test executable name")
            .encode_wide()
            .collect();
        let budget = Budget::until(Instant::now() + Duration::from_secs(30));
        let reject = |path: &[u16], ancestor: Ancestor| {
            assert_eq!(ancestor, Ancestor::Refused);
            Err(Error::new(ErrorKind::RootIsReparsePoint {
                root: to_path(path),
                tag: 0,
            }))
        };
        let (handle, alias_path) = open_shadow_leaf(
            &device,
            [alias.as_slice()].into_iter(),
            FILE_READ_ATTRIBUTES,
            &budget,
            reject,
        )?;
        assert_eq!(
            redirecting_tag(&handle, &alias_path, &budget)?,
            Some(IO_REPARSE_TAG_SYMLINK)
        );
        let mut redirected = alias_path.clone();
        push_component(&mut redirected, &file);
        open_no_follow(&redirected, 0, &budget)?;

        let Err(error) = open_shadow_leaf(
            &device,
            [alias.as_slice(), file.as_slice()].into_iter(),
            0,
            &budget,
            reject,
        ) else {
            panic!("the ancestor must block the open");
        };
        assert!(
            matches!(error.kind, ErrorKind::RootIsReparsePoint { root, .. } if root == to_path(&alias_path))
        );
        Ok(())
    }
}
