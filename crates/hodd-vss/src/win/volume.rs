//! Source-root discovery, live mount topology, and root verification in the shadow.

use std::ffi::OsString;
use std::io;
use std::os::windows::ffi::OsStringExt;
use std::path::PathBuf;

use windows_sys::Win32::Foundation::{
    CloseHandle, ERROR_NO_MORE_FILES, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO, FILE_FLAG_BACKUP_SEMANTICS,
    FILE_FLAG_OPEN_NO_RECALL, FILE_FLAG_OPEN_REPARSE_POINT, FILE_ID_INFO, FILE_NAME_OPENED,
    FILE_READ_ATTRIBUTES, FILE_SHARE_DELETE, FILE_SHARE_READ, FILE_SHARE_WRITE,
    FileAttributeTagInfo, FileIdInfo, FindFirstVolumeMountPointW, FindNextVolumeMountPointW,
    FindVolumeMountPointClose, GetDriveTypeW, GetFileInformationByHandleEx,
    GetFinalPathNameByHandleW, GetVolumeNameForVolumeMountPointW, MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
    OPEN_EXISTING, VOLUME_NAME_DOS, VOLUME_NAME_GUID,
};
use windows_sys::Win32::System::IO::DeviceIoControl;
use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;
use windows_sys::Win32::System::WindowsProgramming::DRIVE_REMOTE;

use super::com::Budget;
use super::session::Session;
use crate::error::{Error, ErrorKind};
use crate::path::{
    Ancestor, BACKSLASH, ParsedPath, classify_ancestor, is_cloud_tag, is_extended_unc_path,
    push_component, split_components, split_volume_path, stored_mount_target, wide_eq_ascii_ci,
};
use crate::plan::{
    MountFolder, MountFolders, SourceRoot, Topology, Unlocated, locate, proven_ancestors,
};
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

pub(crate) fn win32_error(op: &'static str, path: &[u16], source: io::Error) -> Error {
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

/// Opens `path` without following a final reparse point. Live discovery
/// needs the resolved name and volume even under a cloud-managed ancestor.
/// Looking up a child there can fetch directory entries. No-recall on the
/// final component would not constrain those intermediate lookups.
fn open_no_follow(path: &[u16], access: u32, budget: &Budget) -> Result<Handle, Error> {
    budget.win32("CreateFileW", path, || open_with(path, access, 0))
}

/// Classifies the directory `path` above a source root in a shadow copy
/// ([`classify_ancestor`]). Requests no recall and follows no final reparse point. The walker and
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
    let kind = budget.win32("GetDriveTypeW", &original, || {
        // SAFETY: NUL-terminated.
        Ok(unsafe { GetDriveTypeW(drive.as_ptr()) })
    })?;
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
        win32_error(
            FINAL_PATH_OP,
            &original,
            io::Error::new(io::ErrorKind::InvalidData, "not a volume GUID path"),
        )
    })?;
    Ok(SourceRoot {
        original: root.clone(),
        volume: canonical_volume(&volume, budget)?,
        rel,
        file_id: file_id(&h, &original, budget)?,
    })
}

/// The handle's reparse tag, unless it is a cloud one: any other tag may lead names
/// elsewhere, or is one hodd cannot read through. A cloud directory is an ordinary place for
/// a root to be or to lie under. The root's own recall attribute is left to the walker, which
/// judges the root from its own handle and can fail it alone.
fn redirecting_tag(h: &Handle, path: &[u16], budget: &Budget) -> Result<Option<u32>, Error> {
    let info = budget.win32("GetFileInformationByHandleEx", path, || tag_info(h))?;
    let tagged = info.FileAttributes & FILE_ATTRIBUTE_REPARSE_POINT != 0;
    Ok((tagged && !is_cloud_tag(info.ReparseTag)).then_some(info.ReparseTag))
}

fn file_id(h: &Handle, path: &[u16], budget: &Budget) -> Result<[u8; 16], Error> {
    const OP: &str = "GetFileInformationByHandleEx(FileIdInfo)";
    #[expect(clippy::cast_possible_truncation, reason = "a small fixed-size struct")]
    const SIZE: u32 = size_of::<FILE_ID_INFO>() as u32;
    let info = budget.win32(OP, path, || {
        let mut info = FILE_ID_INFO::default();
        // SAFETY: buffer of the declared size for this information class.
        let ok =
            unsafe { GetFileInformationByHandleEx(h.0, FileIdInfo, (&raw mut info).cast(), SIZE) };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(info)
    })?;
    if info.FileId.Identifier == [0; 16] {
        return Err(win32_error(
            OP,
            path,
            io::Error::new(io::ErrorKind::Unsupported, "filesystem returned no file ID"),
        ));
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
    let mut path = device.to_vec();
    if let Some(leaf) = components.next_back() {
        for component in components {
            push_component(&mut path, component);
            let ancestor =
                budget.win32("probing a shadow ancestor", &path, || probe_ancestor(&path))?;
            admit(&path, ancestor)?;
        }
        push_component(&mut path, leaf);
    }
    Ok((open_no_follow(&path, access, budget)?, path))
}

const FINAL_PATH_OP: &str = "GetFinalPathNameByHandleW";

fn query_final_path(
    h: &Handle,
    original: &[u16],
    flags: u32,
    budget: &Budget,
) -> Result<Vec<u16>, Error> {
    let mut capacity: u32 = 512;
    let mut buf = vec![0u16; capacity as usize];
    loop {
        let n = budget.win32(FINAL_PATH_OP, original, || {
            // SAFETY: buffer length passed in characters.
            let n = unsafe { GetFinalPathNameByHandleW(h.0, buf.as_mut_ptr(), capacity, flags) };
            if n == 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(n)
        })?;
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
    pub session: &'a Session<'a>,
    pub budget: &'a Budget,
}

/// The first of the volume's names in the mount manager's cache. Windows documents that as the
/// answer for a volume with several, and nothing documents which one a final path uses, so every
/// name goes through here before it stands for a volume.
fn canonical_volume(name: &[u16], budget: &Budget) -> Result<Vec<u16>, Error> {
    let z = nul_terminated(name);
    let mut buf = vec![0u16; VOLUME_NAME_BUF as usize];
    budget.win32("GetVolumeNameForVolumeMountPointW", name, || {
        // SAFETY: NUL-terminated input; buffer length in characters.
        let ok = unsafe {
            GetVolumeNameForVolumeMountPointW(z.as_ptr(), buf.as_mut_ptr(), VOLUME_NAME_BUF)
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    })?;
    // SAFETY: NUL-terminated on success.
    Ok(unsafe { from_pwstr(buf.as_ptr()) })
}

/// The handle's normalized components on `volume` (a canonical name), or `None` if it is on
/// another volume.
fn name_on(
    volume: &[u16],
    h: &Handle,
    path: &[u16],
    budget: &Budget,
) -> Result<Option<Vec<Vec<u16>>>, Error> {
    let final_path = query_final_path(h, path, VOLUME_NAME_GUID, budget)?;
    let Some((on, rel)) = split_volume_path(&final_path) else {
        return Ok(None);
    };
    let same =
        wide_eq_ascii_ci(&on, volume) || wide_eq_ascii_ci(&canonical_volume(&on, budget)?, volume);
    Ok(same.then_some(rel))
}

fn is_timeout(e: &Error) -> bool {
    matches!(&e.kind, ErrorKind::Timeout { .. })
}

/// The mount folder's own name and stored target, from one handle. The final component is
/// opened without following it into the mounted volume. The components above it are followed,
/// so the name is where the open led and not proof of where the folder is ([`locate`]).
fn open_mount_folder(
    volume: &[u16],
    path: &[u16],
    budget: &Budget,
) -> Result<MountFolder<Error>, Error> {
    let handle = open_no_follow(path, 0, budget)?;
    let name = name_on(volume, &handle, path, budget)?.ok_or_else(|| {
        win32_error(
            FINAL_PATH_OP,
            path,
            io::Error::new(
                io::ErrorKind::InvalidData,
                "mount folder is not on its parent volume",
            ),
        )
    })?;
    let target = match read_mount_target(&handle, path, budget) {
        Err(e) if is_timeout(&e) => return Err(e),
        target => target,
    };
    Ok(MountFolder { path: name, target })
}

fn read_mount_target(h: &Handle, path: &[u16], budget: &Budget) -> Result<Vec<u16>, Error> {
    const OP: &str = "DeviceIoControl(FSCTL_GET_REPARSE_POINT)";
    let mut buf = vec![0u8; MAXIMUM_REPARSE_DATA_BUFFER_SIZE as usize];
    let returned = budget.win32(OP, path, || {
        let mut returned = 0u32;
        // SAFETY: output buffer of the stated size; synchronous handle, no OVERLAPPED.
        let ok = unsafe {
            DeviceIoControl(
                h.0,
                FSCTL_GET_REPARSE_POINT,
                std::ptr::null(),
                0,
                buf.as_mut_ptr().cast(),
                MAXIMUM_REPARSE_DATA_BUFFER_SIZE,
                &raw mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(returned)
    })?;
    buf.truncate(returned as usize);
    stored_mount_target(&buf).ok_or_else(|| {
        win32_error(
            OP,
            path,
            io::Error::new(io::ErrorKind::InvalidData, "not a volume mount folder"),
        )
    })
}

/// [`proven_ancestors`] on the live volume. Stops at the first directory that fails or has a
/// [`redirecting_tag`]: a name below one could lead elsewhere and prove nothing about the
/// folder.
fn located_ancestor(
    volume: &[u16],
    components: &[Vec<u16>],
    budget: &Budget,
) -> Result<Vec<Vec<u16>>, Error> {
    proven_ancestors(components, |prefix| {
        let mut path = volume.to_vec();
        for component in prefix {
            push_component(&mut path, component);
        }
        let step = open_no_follow(&path, FILE_READ_ATTRIBUTES, budget).and_then(|handle| {
            if redirecting_tag(&handle, &path, budget)?.is_some() {
                return Ok(None);
            }
            // On another volume it lies in no directory of this one: the empty name.
            name_on(volume, &handle, &path, budget).map(|name| Some(name.unwrap_or_default()))
        });
        match step {
            Err(e) if !is_timeout(&e) => Ok(None),
            step => step,
        }
    })
}

/// Finds the enumerated `folder` of `volume`. The outer error is a timeout.
fn find_mount_folder(
    volume: &[u16],
    folder: &[u16],
    budget: &Budget,
) -> Result<Result<MountFolder<Error>, Unlocated<Error>>, Error> {
    let mut path = volume.to_vec();
    path.extend_from_slice(folder.strip_suffix(&[BACKSLASH]).unwrap_or(folder));
    let components = split_components(folder);
    let opened = match open_mount_folder(volume, &path, budget) {
        Err(e) if is_timeout(&e) => return Err(e),
        opened => opened,
    };
    locate(
        &components,
        opened,
        || located_ancestor(volume, &components, budget),
        || {
            win32_error(
                FINAL_PATH_OP,
                &path,
                io::Error::new(
                    io::ErrorKind::InvalidData,
                    "the mount folder's own name is not the enumerated one, and no unchanged parent explains it",
                ),
            )
        },
    )
}

// Size for a maximum-length extended path including the terminator. The mount
// enumeration API does not return a required size as GetFinalPathNameByHandleW does.
const MOUNT_BUF: u32 = 32_768;
/// The result is a volume GUID path (49 characters with the NUL), independent of
/// the input mount path length.
const VOLUME_NAME_BUF: u32 = 64;

/// Enumerates the mount folders of `volume` (a canonical name).
fn mount_folders(volume: &[u16], budget: &Budget) -> Result<MountFolders<Error>, Error> {
    struct Find(HANDLE);
    impl Drop for Find {
        fn drop(&mut self) {
            // SAFETY: a valid find handle we own.
            let _ = unsafe { FindVolumeMountPointClose(self.0) };
        }
    }
    let mut out = MountFolders {
        located: Vec::new(),
        unlocated: Vec::new(),
    };
    let z = nul_terminated(volume);
    let mut buf = vec![0u16; MOUNT_BUF as usize];
    let first = budget.win32("FindFirstVolumeMountPointW", volume, || {
        // SAFETY: NUL-terminated root, buffer length in characters.
        let h = unsafe { FindFirstVolumeMountPointW(z.as_ptr(), buf.as_mut_ptr(), MOUNT_BUF) };
        if h == INVALID_HANDLE_VALUE {
            return end_of_mounts(io::Error::last_os_error()).map(|()| None);
        }
        Ok(Some(Find(h)))
    })?;
    let Some(find) = first else {
        return Ok(out);
    };
    loop {
        // SAFETY: the API wrote a NUL-terminated string into `buf`.
        let folder = unsafe { from_pwstr(buf.as_ptr()) };
        match find_mount_folder(volume, &folder, budget)? {
            Ok(folder) => out.located.push(folder),
            Err(folder) => {
                // Debug only: the planner returns the error if the folder matters.
                log::debug!("mount folder not located: {}", folder.error);
                out.unlocated.push(folder);
            }
        }
        let more = budget.win32("FindNextVolumeMountPointW", volume, || {
            // SAFETY: a live find handle, buffer length in characters.
            let ok = unsafe { FindNextVolumeMountPointW(find.0, buf.as_mut_ptr(), MOUNT_BUF) };
            if ok == 0 {
                return end_of_mounts(io::Error::last_os_error()).map(|()| false);
            }
            Ok(true)
        })?;
        if !more {
            return Ok(out);
        }
    }
}

impl Topology for LiveTopology<'_> {
    type Error = Error;

    fn mount_folders(&mut self, volume: &[u16]) -> Result<MountFolders<Error>, Error> {
        mount_folders(volume, self.budget)
    }

    fn canonical_volume(&mut self, name: &[u16]) -> Result<Vec<u16>, Error> {
        canonical_volume(name, self.budget)
    }

    fn is_supported(&mut self, volume: &[u16]) -> Result<bool, Error> {
        self.session.is_volume_supported(volume, self.budget)
    }
}

/// Running out of mount folders is how the enumeration ends, not a failure.
fn end_of_mounts(e: io::Error) -> io::Result<()> {
    if e.raw_os_error() == Some(ERROR_NO_MORE_FILES.cast_signed()) {
        Ok(())
    } else {
        Err(e)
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
        // The volume name is the canonical one, and the directories above are found by it.
        assert_eq!(canonical_volume(&source.volume, &budget)?, source.volume);
        let above = &source.rel[..source.rel.len() - 1];
        let found = located_ancestor(&source.volume, &source.rel, &budget)?;
        assert_eq!(found, above);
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

    /// Mounts the volume of the test executable in two folders of its own, so that the
    /// enumeration has a first and a next.
    #[test]
    #[ignore = "needs an elevated Windows VM"]
    fn a_mount_folder_gives_its_own_name_and_target() -> anyhow::Result<()> {
        use windows_sys::Win32::Storage::FileSystem::{
            DeleteVolumeMountPointW, SetVolumeMountPointW,
        };
        struct Fixture {
            dir: PathBuf,
            /// The folders still mounted.
            mounts: Vec<Vec<u16>>,
        }
        impl Fixture {
            /// Tries every folder and returns the last failure.
            fn unmount(&mut self) -> anyhow::Result<()> {
                let mut result = Ok(());
                self.mounts.retain(|mount| {
                    // SAFETY: NUL-terminated.
                    if unsafe { DeleteVolumeMountPointW(mount.as_ptr()) } != 0 {
                        return false;
                    }
                    let e = io::Error::last_os_error();
                    result = Err(anyhow::anyhow!("could not unmount {}: {e}", lossy(mount)));
                    true
                });
                result
            }
        }
        impl Drop for Fixture {
            fn drop(&mut self) {
                // Only the link and empty directories are removed, one by one. A folder that
                // stays mounted is left alone.
                let _ = std::fs::remove_dir(self.dir.join("link"));
                if let Err(e) = self.unmount() {
                    eprintln!("{e}");
                    return;
                }
                for name in [r"Parent\Mount", r"Parent\Second", "Parent", ""] {
                    let _ = std::fs::remove_dir(self.dir.join(name));
                }
            }
        }
        let wide = |p: &std::path::Path| p.as_os_str().encode_wide().collect::<Vec<u16>>();

        let exe = std::env::current_exe()?;
        let parent = exe.parent().expect("test executable has a parent");
        let dir = parent.join(format!("vss-mount-folder-{}", std::process::id()));
        // Fails on a directory left by another run, which may hold a mount.
        std::fs::create_dir(&dir)?;
        let mut fixture = Fixture {
            dir,
            mounts: Vec::new(),
        };
        let budget = Budget::until(Instant::now() + Duration::from_secs(30));
        let source = discover(&parse(&wide(&fixture.dir))?, &budget)?;
        let volume = nul_terminated(&source.volume);
        for name in ["Mount", "Second"] {
            let folder = fixture.dir.join("Parent").join(name);
            std::fs::create_dir_all(&folder)?;
            let mut mount = wide(&folder);
            mount.extend([BACKSLASH, 0]);
            // SAFETY: NUL-terminated paths, each with its trailing separator.
            let ok = unsafe { SetVolumeMountPointW(mount.as_ptr(), volume.as_ptr()) };
            anyhow::ensure!(ok != 0, "{}", io::Error::last_os_error());
            fixture.mounts.push(mount);
        }
        std::os::windows::fs::symlink_dir(fixture.dir.join("Parent"), fixture.dir.join("link"))?;

        let below = |tail: &str| {
            let mut path = Vec::new();
            for c in &source.rel {
                push_component(&mut path, c);
            }
            push_component(&mut path, &tail.encode_utf16().collect::<Vec<_>>());
            path
        };
        let own = split_components(&below(r"Parent\Mount"));
        // As enumerated, and in another case.
        for spelling in [r"Parent\Mount\", r"PARENT\mount\"] {
            let found = find_mount_folder(&source.volume, &below(spelling), &budget)?;
            let Ok(found) = found else {
                panic!("{spelling} was not located");
            };
            assert_eq!(found.path, own);
            let target = found.target?;
            assert_eq!(canonical_volume(&target, &budget)?, source.volume);
        }
        // The volume may hold other mounts, but each of these is enumerated once.
        let mut all = mount_folders(&source.volume, &budget)?.located;
        for name in [r"Parent\Mount", r"Parent\Second"] {
            let own = split_components(&below(name));
            let found: Vec<_> = all.extract_if(.., |f| f.path == own).collect();
            let [found] = <[_; 1]>::try_from(found)
                .map_err(|found| anyhow::anyhow!("{name} enumerated {} times", found.len()))?;
            assert_eq!(canonical_volume(&found.target?, &budget)?, source.volume);
        }
        // Through a link the same folder opens, but its name proves nothing.
        let Err(found) = find_mount_folder(&source.volume, &below(r"link\Mount\"), &budget)? else {
            panic!("located through a link");
        };
        assert_eq!(found.ancestor, source.rel);
        // A link is not a volume mount.
        let link = wide(&fixture.dir.join("link"));
        let handle = open_no_follow(&link, 0, &budget)?;
        let error = read_mount_target(&handle, &link, &budget).expect_err("a link");
        assert!(matches!(
            error.kind,
            ErrorKind::Win32 { source, .. } if source.kind() == io::ErrorKind::InvalidData
        ));
        // Here and not only on drop, so that a mount left behind fails the test.
        fixture.unmount()
    }
}
