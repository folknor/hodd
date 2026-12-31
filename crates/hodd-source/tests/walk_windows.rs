//! Live Windows walker tests. Use an NTFS scratch directory and a runner that can
//! create symlinks and WOF files. The short-name test also needs 8.3 names.
#![cfg(windows)]

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read};
use std::os::windows::ffi::{OsStrExt, OsStringExt};
use std::os::windows::fs::{OpenOptionsExt, symlink_dir, symlink_file};
use std::os::windows::io::AsRawHandle;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex};

use anyhow::{Context, ensure};
use hodd_repo::{ReadSource, ReadSourceEntry, ReadSourceOpen};
use hodd_source::{
    BackupFile, CREATION_TIME, EXTENDED_ATTRIBUTES, ExcludeRules, ExcludeSet, FILE_ATTRIBUTES,
    LiveResolver, NoteSink, Resolver, RootError, Roots, SECURITY_DESCRIPTOR, ShadowSource,
    WalkNoteKind, canonical_roots, check_aliases,
};
use hodd_test_fixture::TestDir;
use hodd_vss::{OtherWriters, SnapshotOptions, SnapshotSet, WriterPolicy};
use windows_sys::Wdk::Storage::FileSystem::NtSetEaFile;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ATTRIBUTE_READONLY, FILE_ATTRIBUTE_REPARSE_POINT, FILE_ATTRIBUTE_TAG_INFO,
    FILE_FLAG_BACKUP_SEMANTICS, FILE_FLAG_OPEN_REPARSE_POINT, FILE_READ_ATTRIBUTES, FILE_WRITE_EA,
    FileAttributeTagInfo, GetCompressedFileSizeW, GetFileInformationByHandleEx, GetShortPathNameW,
    INVALID_FILE_SIZE,
};
use windows_sys::Win32::System::IO::{DeviceIoControl, IO_STATUS_BLOCK};
use windows_sys::Win32::System::Ioctl::FSCTL_SET_REPARSE_POINT;
use windows_sys::Win32::System::SystemServices::IO_REPARSE_TAG_WOF;

type Entry = ReadSourceEntry<BackupFile>;
type Note = (WalkNoteKind, Option<PathBuf>, String);

#[derive(Default)]
struct Notes(Mutex<Vec<Note>>);

impl NoteSink for Notes {
    fn note(&self, kind: WalkNoteKind, path: Option<&Path>, detail: &str) {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .push((kind, path.map(Path::to_owned), detail.to_owned()));
    }
}

fn roots(paths: &[PathBuf]) -> anyhow::Result<Roots> {
    let labels = paths
        .iter()
        .map(|path| path.to_str().context("fixture path is not Unicode"))
        .collect::<Result<Vec<_>, _>>()?;
    Ok(Roots::parse(&labels)?)
}

/// The entries at and below the roots, and every note.
fn collect<R: Resolver>(
    roots: Roots,
    resolver: R,
    rules: &ExcludeRules,
) -> anyhow::Result<(Vec<Entry>, Arc<Notes>)> {
    let selected = roots.as_paths().to_vec();
    let (mut entries, notes) = collect_all(roots, resolver, rules)?;
    entries.retain(|entry| selected.iter().any(|r| entry.path.starts_with(r)));
    Ok((entries, notes))
}

/// [`collect`] with the directories above the roots.
fn collect_all<R: Resolver>(
    roots: Roots,
    resolver: R,
    rules: &ExcludeRules,
) -> anyhow::Result<(Vec<Entry>, Arc<Notes>)> {
    let notes = Arc::new(Notes::default());
    let source = ShadowSource::new(
        roots,
        resolver,
        ExcludeSet::compile(rules)?.0,
        Arc::clone(&notes) as Arc<dyn NoteSink>,
    );
    let entries = source
        .entries()
        .collect::<Result<Vec<_>, _>>()
        .map_err(|e| anyhow::anyhow!("{}: {}", e.path.display(), e.error.display_log()))?;
    Ok((entries, notes))
}

fn read(entry: &Entry) -> anyhow::Result<Vec<u8>> {
    let open = entry.open.as_ref().context("expected a file opener")?;
    let mut bytes = Vec::new();
    open.clone()
        .open()
        .map_err(|e| anyhow::anyhow!("{e:?}"))?
        .read_to_end(&mut bytes)?;
    Ok(bytes)
}

fn attributes(entry: &Entry) -> anyhow::Result<u32> {
    Ok(serde_json::from_str(
        entry
            .node
            .generic_attributes
            .get(FILE_ATTRIBUTES)
            .context("missing file attributes")?
            .get(),
    )?)
}

fn junction(parent: &Path) -> anyhow::Result<()> {
    let output = Command::new("cmd.exe")
        .args(["/d", "/c", "mklink", "/j", "Junction", "Target"])
        .current_dir(parent)
        .output()?;
    ensure!(output.status.success(), "mklink /j failed: {output:?}");
    Ok(())
}

/// The volume that [`volume_mount`] names. It is not a real one, so nothing but the test
/// resolver can answer for it.
const MOUNTED: &str = r"\\?\Volume{01234567-89ab-cdef-0123-456789abcdef}\";

/// Makes the empty directory `folder` a mount point whose target is the volume [`MOUNTED`].
/// `mklink /j` refuses a volume that does not exist. The reparse point is therefore set
/// directly, for which Microsoft documents no check of the target.
fn volume_mount(folder: &Path) -> anyhow::Result<()> {
    let point = include_bytes!("fixtures/reparse_volume_mount.bin");
    let handle = OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
        .open(folder)
        .context("opening the mount folder")?;
    let mut returned = 0u32;
    // SAFETY: handle is live, point is readable for the length given, nothing is written but
    // returned, and the I/O is synchronous.
    let ok = unsafe {
        DeviceIoControl(
            handle.as_raw_handle(),
            FSCTL_SET_REPARSE_POINT,
            point.as_ptr().cast(),
            u32::try_from(point.len())?,
            std::ptr::null_mut(),
            0,
            &raw mut returned,
            std::ptr::null_mut(),
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error()).context("FSCTL_SET_REPARSE_POINT");
    }
    drop(handle);
    let stored = fs::read_link(folder).context("reading the mount point back")?;
    ensure!(stored == Path::new(MOUNTED), "stored {stored:?}");
    Ok(())
}

/// Read kernel output directly, independently of the walker's link classification.
/// The mount target is synthetic, but even that buffer goes through NTFS.
#[test]
fn kernel_reparse_buffers_decode_to_the_original_targets() -> anyhow::Result<()> {
    use hodd_vss::path::parse_reparse_link;
    use windows_sys::Win32::System::Ioctl::FSCTL_GET_REPARSE_POINT;

    let scratch = TestDir::new()?;
    let root = scratch.path();
    let target = root.join("Target");
    fs::create_dir(&target)?;
    junction(root)?;
    symlink_dir(&target, root.join("Absolute"))?;
    symlink_dir("Target", root.join("Relative"))?;
    fs::create_dir(root.join("Mount"))?;
    volume_mount(&root.join("Mount"))?;
    let absolute = target.to_str().context("non-Unicode test path")?;
    for (name, expected, flags) in [
        ("Absolute", absolute, Some(0)),
        ("Relative", "Target", Some(1)),
        ("Junction", absolute, None),
        ("Mount", MOUNTED, None),
    ] {
        let handle = OpenOptions::new()
            .access_mode(FILE_READ_ATTRIBUTES)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(root.join(name))?;
        let mut bytes = vec![0u8; 16 * 1024];
        let mut returned = 0;
        // SAFETY: live handle, no input, writable output of the supplied size, synchronous I/O.
        let ok = unsafe {
            DeviceIoControl(
                handle.as_raw_handle(),
                FSCTL_GET_REPARSE_POINT,
                std::ptr::null(),
                0,
                bytes.as_mut_ptr().cast(),
                u32::try_from(bytes.len())?,
                &raw mut returned,
                std::ptr::null_mut(),
            )
        };
        if ok == 0 {
            return Err(io::Error::last_os_error()).context("FSCTL_GET_REPARSE_POINT");
        }
        let link = parse_reparse_link(&bytes[..usize::try_from(returned)?]).context(name)?;
        assert_eq!(link.symlink_flags, flags, "{name}");
        let path = hodd_vss::path::win32_link_target(&link.substitute_name);
        assert_eq!(String::from_utf16(&path)?, expected, "{name}");
    }
    Ok(())
}

struct ReadOnly(PathBuf);

impl Drop for ReadOnly {
    fn drop(&mut self) {
        if let Ok(metadata) = fs::metadata(&self.0) {
            let mut permissions = metadata.permissions();
            #[expect(
                clippy::permissions_set_readonly_false,
                reason = "Windows only: this clears the read-only attribute, nothing more"
            )]
            permissions.set_readonly(false);
            _ = fs::set_permissions(&self.0, permissions);
        }
    }
}

fn set_eas(path: &Path, large: &[u8; 1536]) -> anyhow::Result<()> {
    Ok(hodd_test_fixture::ea::set(
        path,
        &[("ONE", b"\x42"), ("BIG", large)],
    )?)
}

fn reparse_tag(file: &File) -> anyhow::Result<u32> {
    let mut info = FILE_ATTRIBUTE_TAG_INFO::default();
    // SAFETY: file is live and info has the layout and size required by the query.
    let ok = unsafe {
        GetFileInformationByHandleEx(
            file.as_raw_handle(),
            FileAttributeTagInfo,
            (&raw mut info).cast(),
            u32::try_from(size_of_val(&info))?,
        )
    };
    if ok == 0 {
        return Err(io::Error::last_os_error().into());
    }
    Ok(info.ReparseTag)
}

/// The bytes the file system stores for `path`: less than its length once compressed.
fn stored_size(path: &Path) -> anyhow::Result<u64> {
    let wide = path
        .as_os_str()
        .encode_wide()
        .chain(Some(0))
        .collect::<Vec<_>>();
    let mut high = 0u32;
    // SAFETY: wide is NUL-terminated and high is writable for the call.
    let low = unsafe { GetCompressedFileSizeW(wide.as_ptr(), &raw mut high) };
    if low == INVALID_FILE_SIZE {
        let err = io::Error::last_os_error();
        if err.raw_os_error() != Some(0) {
            return Err(err.into());
        }
    }
    Ok((u64::from(high) << 32) | u64::from(low))
}

#[test]
fn live_walk_uses_ntfs_entries_and_reads_logical_bytes() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let root = fixture.path().join("WalkRoot");
    fs::create_dir_all(root.join("Target"))?;
    fs::create_dir(root.join("Omit"))?;
    fs::write(root.join("Omit/.nobackup"), b"")?;
    fs::write(root.join("Omit/ignored"), b"excluded")?;
    let file = root.join("Target/Payload");
    fs::write(&file, b"hard-linked bytes")?;
    let ea_value = [0xa5; 1536];
    set_eas(&file, &ea_value)?;
    let alias = root.join("HardLink");
    fs::hard_link(&file, &alias)?;
    let readonly = ReadOnly(file.clone());
    let mut permissions = fs::metadata(&file)?.permissions();
    permissions.set_readonly(true);
    fs::set_permissions(&readonly.0, permissions)?;
    junction(&root)?;
    symlink_file(&file, root.join("AbsoluteSymlink"))?;
    symlink_file(r"Target\Payload", root.join("Symlink"))?;

    let wof = root.join("WofFile");
    let logical = b"Windows Overlay Filter test data\n".repeat(8192);
    fs::write(&wof, &logical)?;
    fs::write(root.join("WofFile:user"), b"mine")?;
    let output = Command::new("compact.exe")
        .args(["/c", "/exe:xpress4k", "WofFile"])
        .current_dir(&root)
        .output()?;
    ensure!(output.status.success(), "compact failed: {output:?}");
    // The WOF filter may hide its own reparse point from user mode, so the tag is not proof
    // either way. The allocation is: a WOF-backed file stores fewer bytes than it serves.
    let wof_handle = OpenOptions::new()
        .access_mode(FILE_READ_ATTRIBUTES)
        .custom_flags(FILE_FLAG_OPEN_REPARSE_POINT)
        .open(&wof)?;
    let tag = reparse_tag(&wof_handle)?;
    drop(wof_handle);
    let stored = stored_size(&wof)?;
    ensure!(
        tag == IO_REPARSE_TAG_WOF || stored < u64::try_from(logical.len())?,
        "compact left no WOF backing: tag {tag:#x}, {stored} bytes stored: {output:?}"
    );

    let configured = roots(&[fixture.path().join("walkroot")])?;
    let roots = canonical_roots(&configured)?;
    let [label] = roots.as_paths() else {
        anyhow::bail!("expected one canonical root");
    };
    assert_eq!(label.file_name(), Some(OsStr::new("WalkRoot")));
    assert_eq!(
        LiveResolver.root(label),
        Some(PathBuf::from(format!(r"\\?\{}", label.display())))
    );
    let rules = ExcludeRules {
        if_present: vec![".nobackup".into()],
        ..ExcludeRules::default()
    };
    let (entries, notes) = collect(roots.clone(), LiveResolver, &rules)?;
    let expected = [
        "",
        "AbsoluteSymlink",
        "HardLink",
        "Junction",
        "Symlink",
        "Target",
        r"Target\Payload",
        "WofFile",
    ];
    let paths = entries
        .iter()
        .map(|entry| entry.path.strip_prefix(label))
        .collect::<Result<Vec<_>, _>>()?;
    assert_eq!(paths, expected.map(Path::new));
    let [
        dir,
        absolute,
        hard,
        junction_entry,
        symlink,
        target,
        payload,
        compressed,
    ] = entries.as_slice()
    else {
        anyhow::bail!("expected the complete walk");
    };
    assert!(dir.node.is_dir());
    assert!(target.node.is_dir());
    assert_eq!(target.node.meta.links, 0, "restic counts no links here");
    assert!(junction_entry.node.is_symlink());
    let junction_target = junction_entry
        .node
        .node_type
        .to_link()
        .context("missing junction target")?;
    assert!(junction_target.is_absolute());
    assert_eq!(
        fs::canonicalize(junction_target)?,
        fs::canonicalize(root.join("Target"))?
    );
    let absolute_target = absolute
        .node
        .node_type
        .to_link()
        .context("missing absolute symlink target")?;
    assert!(absolute_target.is_absolute());
    assert_eq!(fs::canonicalize(absolute_target)?, fs::canonicalize(&file)?);
    assert!(absolute.open.is_none());
    assert!(junction_entry.open.is_none());
    assert!(symlink.node.is_symlink());
    assert_eq!(
        symlink.node.node_type.to_link().as_deref(),
        Some(Path::new(r"Target\Payload"))
    );
    assert!(symlink.open.is_none());

    assert_ne!(payload.node.meta.inode, 0);
    assert_eq!(hard.node.meta.inode, payload.node.meta.inode);
    assert_eq!(hard.node.meta.device_id, payload.node.meta.device_id);
    for entry in [hard, payload] {
        assert!(entry.node.is_file());
        assert_eq!(entry.node.meta.links, 2);
        assert_eq!(read(entry)?, b"hard-linked bytes");
        assert_ne!(attributes(entry)? & FILE_ATTRIBUTE_READONLY, 0);
        assert!(entry.node.generic_attributes.contains_key(CREATION_TIME));
        assert!(
            entry
                .node
                .generic_attributes
                .contains_key(SECURITY_DESCRIPTOR)
        );
        let mut eas = entry
            .node
            .meta
            .extended_attributes
            .iter()
            .collect::<Vec<_>>();
        eas.sort_by(|a, b| a.name.cmp(&b.name));
        let actual = eas
            .iter()
            .map(|ea| (ea.name.as_str(), ea.value.as_deref()))
            .collect::<Vec<_>>();
        assert_eq!(
            actual,
            [
                ("BIG", Some(ea_value.as_slice())),
                ("ONE", Some(&[0x42][..]))
            ]
        );
    }
    assert!(compressed.node.is_file());
    assert_eq!(attributes(compressed)? & FILE_ATTRIBUTE_REPARSE_POINT, 0);
    assert_eq!(read(compressed)?, logical);
    assert_eq!(compressed.node.meta.size, u64::try_from(logical.len())?);
    let notes = notes
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // The `.nobackup` marker drops Omit with one note. The user's stream on the WOF file is
    // reported. The filter's own backing stream is not, unless the filter hides the tag that
    // identifies it and still shows the stream.
    let markers = notes
        .iter()
        .filter(|(kind, _, _)| *kind == WalkNoteKind::ExcludedByMarker)
        .collect::<Vec<_>>();
    assert!(
        matches!(markers.as_slice(), [(_, Some(path), _)] if *path == label.join("Omit")),
        "{notes:?}"
    );
    assert!(
        notes.iter().all(|(kind, _, _)| matches!(
            kind,
            WalkNoteKind::SaclDropped
                | WalkNoteKind::ExcludedByMarker
                | WalkNoteKind::AlternateDataStreams
        )),
        "{notes:?}"
    );
    let streams = stream_notes(&notes);
    let [(path, detail)] = streams.as_slice() else {
        anyhow::bail!("expected one stream note, got {streams:?}");
    };
    assert_eq!(*path, label.join("WofFile"));
    let user = "`user` (4 bytes)";
    let with_backing = tag != IO_REPARSE_TAG_WOF
        && detail.starts_with("`WofCompressedData` (")
        && detail.ends_with(&format!(", {user}"));
    assert!(detail == user || with_backing, "tag {tag:#x}: {detail}");
    Ok(())
}

fn stream_notes(notes: &[Note]) -> Vec<(PathBuf, String)> {
    notes
        .iter()
        .filter(|(kind, _, _)| *kind == WalkNoteKind::AlternateDataStreams)
        .filter_map(|(_, path, detail)| Some((path.clone()?, detail.clone())))
        .collect()
}

/// Each object is asked for its own streams: a link for the link's, and a crossed mount for
/// those of the mount folder and of the directory mounted there.
#[test]
fn alternate_data_streams_are_reported_at_the_object_that_has_them() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let root = fixture.path();
    let target = root.join("Target");
    fs::create_dir(&target)?;
    fs::write(target.join("Probe"), b"content")?;
    fs::write(target.join("Probe:first"), b"1")?;
    fs::write(target.join("Probe:second"), b"22")?;
    fs::write(target.join("Marked"), b"content")?;
    fs::write(target.join("Marked:Zone.Identifier"), b"[ZoneTransfer]")?;
    let mount = root.join("Mount");
    fs::create_dir(&mount)?;
    fs::write(root.join("Target:of-target"), b"333")?;
    // Once the folder is a mount point, this name leads to the mounted volume.
    fs::write(root.join("Mount:of-mount"), b"4444")?;
    volume_mount(&mount)?;

    let roots = roots(&[root.to_owned()])?;
    let label = roots.as_paths()[0].clone();
    let (target, mount) = (label.join("Target"), label.join("Mount"));
    let rules = ExcludeRules::default();
    let of_target = "`of-target` (3 bytes)";
    let of_mount = "`of-mount` (4 bytes)";
    let of_probe = "`first` (1 bytes), `second` (2 bytes)";
    let expected = |notes: &[(&PathBuf, String)]| {
        notes
            .iter()
            .map(|(path, detail)| ((*path).clone(), detail.clone()))
            .collect::<Vec<_>>()
    };

    let (_, notes) = collect(roots.clone(), LiveResolver, &rules)?;
    let notes = notes
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(
        stream_notes(&notes),
        expected(&[
            (&mount, of_mount.into()),
            (&target, of_target.into()),
            (&target.join("Probe"), of_probe.into()),
        ]),
        "{notes:?}"
    );
    let marked = notes
        .iter()
        .filter(|(kind, _, _)| *kind == WalkNoteKind::ZoneIdentifier)
        .collect::<Vec<_>>();
    assert!(
        matches!(marked.as_slice(), [(_, Some(path), detail)]
            if *path == target.join("Marked") && detail == "`Zone.Identifier` (14 bytes)"),
        "{notes:?}"
    );

    let (_, notes) = collect(roots.clone(), Mounted(live(&target)?), &rules)?;
    let notes = notes
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(
        stream_notes(&notes),
        expected(&[
            (&mount, format!("mounted directory: {of_target}")),
            (&mount, of_mount.into()),
            (&mount.join("Probe"), of_probe.into()),
            (&target, of_target.into()),
            (&target.join("Probe"), of_probe.into()),
        ]),
        "{notes:?}"
    );
    Ok(())
}

#[test]
fn extended_attribute_flags_are_kept_beside_the_ordinary_list() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let file = fixture.path().join("Payload");
    fs::write(&file, b"data")?;
    // FILE_FULL_EA_INFORMATION with FILE_NEED_EA, u32-aligned: name "ONE", value 0x42.
    let record = [0, 0x0001_0380, u32::from_le_bytes(*b"ONE\0"), 0x42];
    let handle = OpenOptions::new().access_mode(FILE_WRITE_EA).open(&file)?;
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: handle is live, iosb is writable and record is aligned and readable.
    let status = unsafe {
        NtSetEaFile(
            handle.as_raw_handle(),
            &raw mut iosb,
            record.as_ptr().cast(),
            u32::try_from(size_of_val(&record))?,
        )
    };
    ensure!(status == 0, "NtSetEaFile returned {status:#010x}");
    drop(handle);

    let (entries, notes) = collect(
        roots(&[fixture.path().to_owned()])?,
        LiveResolver,
        &ExcludeRules::default(),
    )?;
    let [_, entry] = entries.as_slice() else {
        anyhow::bail!("expected the root and one file");
    };
    let [ea] = entry.node.meta.extended_attributes.as_slice() else {
        anyhow::bail!("expected one extended attribute");
    };
    assert_eq!(
        (ea.name.as_str(), ea.value.as_deref()),
        ("ONE", Some(&[0x42][..]))
    );
    assert_eq!(
        entry
            .node
            .generic_attributes
            .get(EXTENDED_ATTRIBUTES)
            .map(|value| value.get()),
        Some(r#"{"attributes":[{"name":"T05F","flags":128}]}"#)
    );
    let notes = notes
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert!(
        notes.iter().any(|(kind, path, _)| {
            *kind == WalkNoteKind::ExtendedAttributesNotRestorable
                && path.as_ref() == Some(&entry.path)
        }),
        "{notes:?}"
    );
    Ok(())
}

/// `odd` and `odd.` are different directories, but Win32 parsing reads the second name as the
/// first. The recorded target must name the directory the link names, both as recorded and
/// after a restore recreates the link from it.
#[test]
fn link_target_keeps_a_name_win32_parsing_would_change() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let root = fixture.path().join("LinkRoot");
    fs::create_dir_all(root.join("odd"))?;
    let wide = root
        .join("odd.")
        .as_os_str()
        .encode_wide()
        .collect::<Vec<_>>();
    let dotted = hodd_vss::path::verbatim_disk_path(&wide).context("fixture is not on a drive")?;
    let dotted = PathBuf::from(OsString::from_wide(&dotted));
    fs::create_dir(&dotted)?;
    fs::write(dotted.join("marker"), b"dotted")?;
    symlink_dir(&dotted, root.join("Link"))?;

    let (entries, _) = collect(
        canonical_roots(&roots(std::slice::from_ref(&root))?)?,
        LiveResolver,
        &ExcludeRules::default(),
    )?;
    let link = entries
        .iter()
        .find(|entry| entry.path.file_name() == Some(OsStr::new("Link")))
        .context("missing link")?;
    let target = link.node.node_type.to_link().context("missing target")?;
    assert_eq!(fs::read(target.join("marker"))?, b"dotted");
    let restored = fixture.path().join("Restored");
    symlink_dir(&target, &restored)?;
    assert_eq!(fs::read(restored.join("marker"))?, b"dotted");
    Ok(())
}

#[test]
fn live_link_roots_are_error_entries_and_junction_aliases_are_rejected() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let root = fixture.path();
    fs::create_dir(root.join("Target"))?;
    fs::write(root.join("Target/Payload"), b"data")?;
    junction(root)?;
    symlink_file(r"Target\Payload", root.join("Symlink"))?;

    for (name, message) in [
        ("Junction", "configured root is a junction or volume mount"),
        ("Symlink", "configured root is a symlink"),
    ] {
        let path = root.join(name);
        let roots = roots(std::slice::from_ref(&path))?;
        let expected = roots.as_paths()[0].clone();
        let source = ShadowSource::new(
            roots,
            LiveResolver,
            ExcludeSet::compile(&ExcludeRules::default())?.0,
            Arc::new(Notes::default()),
        );
        let mut walk = source.entries();
        let Some(Err(error)) = walk.next() else {
            anyhow::bail!("expected an error for {name}");
        };
        assert_eq!(error.path, expected);
        assert!(error.error.display_log().contains(message), "{error:?}");
        assert!(walk.next().is_none());
    }

    // A hook can reach the same root through a junction at the same depth.
    // Its manifest must still name the artifact the way the snapshot does.
    let selected = canonical_roots(&roots(&[root.join("Target")])?)?;
    let alias = root.join(r"Junction\payload");
    let key = hodd_source::artifact_key(alias.to_str().context("junction path")?, &selected)?;
    assert_eq!(Path::new(&key), selected.as_paths()[0].join("Payload"));

    let roots = roots(&[root.join("Target"), root.join(r"Junction\Payload")])?;
    assert!(matches!(check_aliases(&roots), Err(RootError::Alias(..))));
    Ok(())
}

#[test]
#[ignore = "requires 8.3 name creation on the NTFS scratch volume"]
fn short_name_root_alias_is_rejected() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let long = fixture.path().join("Long Directory Name");
    fs::create_dir(&long)?;
    let input = long
        .as_os_str()
        .encode_wide()
        .chain([0])
        .collect::<Vec<_>>();
    // SAFETY: input is NUL-terminated. A zero buffer length queries the required size.
    let capacity = unsafe { GetShortPathNameW(input.as_ptr(), std::ptr::null_mut(), 0) };
    if capacity == 0 {
        return Err(io::Error::last_os_error().into());
    }
    let mut output = vec![0; usize::try_from(capacity)?];
    // SAFETY: output has capacity writable UTF-16 units and input is still live.
    let written = unsafe { GetShortPathNameW(input.as_ptr(), output.as_mut_ptr(), capacity) };
    if written == 0 {
        return Err(io::Error::last_os_error().into());
    }
    ensure!(written < capacity, "short-name output did not fit");
    let short = PathBuf::from(OsString::from_wide(&output[..usize::try_from(written)?]));
    ensure!(
        short.file_name() != long.file_name(),
        "scratch directory has no short alias for {}",
        long.display()
    );
    // The same stage directory may be spelled with an 8.3 component in a
    // hook manifest, both as a root and as a child of the configured root.
    fs::write(long.join("Probe.bak"), b"artifact")?;
    let alias = short.join("Probe.bak");
    for root in [long.as_path(), fixture.path()] {
        let selected = canonical_roots(&roots(&[root.to_path_buf()])?)?;
        let key = hodd_source::artifact_key(alias.to_str().context("short path")?, &selected)?;
        assert_eq!(Path::new(&key), long.join("Probe.bak"));
    }
    let roots = roots(&[long, short])?;
    assert!(matches!(check_aliases(&roots), Err(RootError::Alias(..))));
    Ok(())
}

#[test]
fn relative_file_open_rejects_a_replaced_entry() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let file = fixture.path().join("Payload");
    fs::write(&file, b"original")?;
    let roots = roots(&[fixture.path().to_owned()])?;
    let (entries, _) = collect(roots, LiveResolver, &ExcludeRules::default())?;
    let [_, entry] = entries.as_slice() else {
        anyhow::bail!("expected the root and one file");
    };
    // Keep the original allocated while replacing its name with a different object.
    fs::rename(&file, fixture.path().join("Original"))?;
    fs::write(&file, b"replaced")?;
    let open = entry.open.as_ref().context("expected a file opener")?;
    let Err(error) = open.clone().open() else {
        anyhow::bail!("reader accepted the replacement file");
    };
    assert!(
        error
            .display_log()
            .contains("file changed identity between enumeration and open"),
        "{error:?}"
    );
    Ok(())
}

#[test]
#[ignore = "needs an elevated Windows VM and an explicit two-hop volume-mount fixture"]
fn shadow_walk_crosses_two_volume_mounts() -> anyhow::Result<()> {
    // The hosted VSS provider rejected nested VHDX snapshots. Supplying the
    // fixture opts into a real three-volume set. Never substitute a live
    // child here, which would make a missing shadow invisible to this test.
    let fixture = std::env::var_os("HODD_VSS_MOUNT_FIXTURE")
        .filter(|path| !path.is_empty())
        .context("set HODD_VSS_MOUNT_FIXTURE to a supported two-hop mount fixture")?;
    let roots = canonical_roots(&roots(&[PathBuf::from(fixture)])?)?;
    let [root] = roots.as_paths() else {
        anyhow::bail!("expected one mount fixture root");
    };
    let first = root.join("v1");
    let second = first.join("v2");
    let probe = second.join("probe.txt");
    let expected = fs::read(&probe)?;
    let options = SnapshotOptions::new(WriterPolicy {
        required: Vec::new(),
        others: OtherWriters::Warn,
    });
    let set = SnapshotSet::for_paths(&[root], &options, None)?;
    let root_shadow =
        Resolver::root(&set.created().map, root).context("no shadow for the fixture root")?;
    // Mount points are read in the shadow, as the walk meets them.
    let mounted = |folder: &Path| -> anyhow::Result<PathBuf> {
        let target = fs::read_link(folder)?;
        Resolver::mounted_volume(&set.created().map, &target)
            .with_context(|| format!("{} is not captured", target.display()))
    };
    let first_shadow = mounted(&root_shadow.join("v1"))?;
    let second_shadow = mounted(&first_shadow.join("v2"))?;
    assert_ne!(first_shadow, second_shadow);
    for device in [&first_shadow, &second_shadow] {
        assert!(
            set.created()
                .snapshots
                .iter()
                .any(|snapshot| &snapshot.device == device)
        );
        assert!(!root_shadow.starts_with(device));
    }

    let (entries, _) = collect(
        roots.clone(),
        set.created().map.clone(),
        &ExcludeRules::default(),
    )?;

    assert!(entries.iter().all(|entry| entry.path.starts_with(root)));
    for path in [&first, &second] {
        let mount = entries
            .iter()
            .find(|entry| entry.path == *path)
            .with_context(|| format!("missing mount entry {}", path.display()))?;
        assert!(mount.node.is_dir());
    }
    let entry = entries
        .iter()
        .find(|entry| entry.path == probe)
        .context("missing original path for v1\\v2\\probe.txt")?;
    assert!(entry.node.is_file());
    assert_eq!(read(entry)?, expected);

    // File openers retain directory handles into the shadow until dropped.
    drop(entries);
    let mut pending = set.abort();
    loop {
        match pending.wait(std::time::Duration::from_secs(600)) {
            Ok(result) => {
                let issues = result?;
                ensure!(issues.is_empty(), "{issues:?}");
                return Ok(());
            }
            Err(still) => pending = still,
        }
    }
}

/// Live reads, with the volume [`MOUNTED`] read from a directory.
#[derive(Debug)]
struct Mounted(PathBuf);

impl Resolver for Mounted {
    fn root(&self, original: &Path) -> Option<PathBuf> {
        LiveResolver.root(original)
    }

    fn top(&self, original: &Path) -> Option<PathBuf> {
        LiveResolver.top(original)
    }

    fn mounted_volume(&self, target: &Path) -> Option<PathBuf> {
        (target == Path::new(MOUNTED)).then(|| self.0.clone())
    }
}

/// A drive letter that stands for a directory, until dropped.
struct Subst(String);

impl Subst {
    fn new(dir: &Path) -> anyhow::Result<Self> {
        for letter in ('G'..='Z').rev() {
            let drive = format!("{letter}:");
            if Path::new(&format!(r"{drive}\")).exists() {
                continue;
            }
            let output = Command::new("subst.exe").arg(&drive).arg(dir).output()?;
            if output.status.success() {
                return Ok(Self(drive));
            }
        }
        anyhow::bail!("no drive letter for subst")
    }
}

impl Drop for Subst {
    fn drop(&mut self) {
        _ = Command::new("subst.exe").args([&self.0, "/d"]).status();
    }
}

/// The directories above a root carry their own metadata, the drive only its times. Behind a
/// junction they are made up.
#[test]
fn directories_above_a_root_are_read() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let above = fixture.path().join("Target");
    fs::create_dir_all(above.join("Root"))?;
    set_eas(&above, &[0x5a; 1536])?;
    junction(fixture.path())?;
    let rules = ExcludeRules::default();

    let (entries, notes) = collect_all(roots(&[above.join("Root")])?, LiveResolver, &rules)?;
    let drive = &entries[0];
    assert_eq!(drive.path.parent(), None);
    assert_eq!(drive.node.name.len(), 1, "{:?}", drive.node.name);
    assert!(drive.node.is_dir() && drive.node.meta.mtime.is_some());
    assert_ne!(drive.node.meta.inode, 0);
    assert!(drive.node.generic_attributes.is_empty());
    let (listed, _) = collect(roots(&[fixture.path().to_owned()])?, LiveResolver, &rules)?;
    let walked = listed
        .iter()
        .find(|entry| entry.path == above)
        .context("the walk lists the directory")?;
    let read = &entries[entries.len() - 2];
    assert_eq!(read.path, above);
    assert_eq!(read.node, walked.node);
    assert_eq!(read.node.meta.extended_attributes.len(), 2);
    assert!(
        read.node
            .generic_attributes
            .contains_key(SECURITY_DESCRIPTOR)
    );
    let made_up = |notes: &Notes| {
        let notes = notes
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        notes
            .iter()
            .filter(|(kind, ..)| {
                matches!(
                    kind,
                    WalkNoteKind::ParentSynthesised | WalkNoteKind::ParentNotRead
                )
            })
            .cloned()
            .collect::<Vec<_>>()
    };
    assert_eq!(made_up(&notes), []);

    let link = fixture.path().join("Junction");
    let (entries, notes) = collect_all(roots(&[link.join("Root")])?, LiveResolver, &rules)?;
    let [.., parent, behind, root] = entries.as_slice() else {
        anyhow::bail!("expected the root and what is above it");
    };
    assert_ne!(parent.node.meta.inode, 0);
    assert_eq!((&behind.path, behind.node.meta.inode), (&link, 0));
    assert!(behind.node.is_dir() && behind.node.generic_attributes.is_empty());
    assert_ne!(root.node.meta.inode, 0);
    let notes = made_up(&notes);
    assert!(
        matches!(notes.as_slice(), [(WalkNoteKind::ParentSynthesised, Some(path), _)] if *path == link),
        "{notes:?}"
    );
    Ok(())
}

/// An empty drive as a root still has its node. A `subst` drive is the directory it stands
/// for, with the metadata of a drive.
#[test]
fn an_empty_drive_root_is_recorded() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let drive = Subst::new(fixture.path())?;
    let root = PathBuf::from(format!(r"{}\", drive.0));
    let rules = ExcludeRules::default();
    let (entries, _) = collect_all(roots(std::slice::from_ref(&root))?, LiveResolver, &rules)?;
    let [entry] = entries.as_slice() else {
        anyhow::bail!("expected the drive alone");
    };
    assert_eq!(entry.path, root);
    assert_eq!(entry.node.name, drive.0[..1]);
    assert!(entry.node.is_dir());
    assert!(entry.node.generic_attributes.is_empty());
    let (listed, _) = collect(roots(&[fixture.path().to_owned()])?, LiveResolver, &rules)?;
    assert_eq!(entry.node.meta.inode, listed[0].node.meta.inode);
    Ok(())
}

fn live(path: &Path) -> anyhow::Result<PathBuf> {
    LiveResolver.root(path).context("not a drive path")
}

/// A mount point NTFS stored, crossed by its target and otherwise left a link. The mount
/// folder supplies the metadata either way.
#[test]
fn volume_mounts_are_crossed_by_target_and_junctions_are_not() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let root = fixture.path();
    // Outside the root, as another volume would be.
    let volume = root.join("Volume");
    fs::create_dir(&volume)?;
    fs::write(volume.join("Probe"), b"mount content")?;
    let source = root.join("Source");
    fs::create_dir_all(source.join("Target"))?;
    fs::write(source.join("Target/Probe"), b"junction content")?;
    junction(&source)?;
    fs::create_dir(source.join("Mount"))?;
    volume_mount(&source.join("Mount"))?;

    let roots = roots(&[source])?;
    let label = &roots.as_paths()[0];
    let (mount, link) = (label.join("Mount"), label.join("Junction"));
    let rules = ExcludeRules::default();
    let (uncrossed, _) = collect(roots.clone(), LiveResolver, &rules)?;
    let find = |entries: &[Entry], path: &Path| entries.iter().position(|entry| entry.path == path);
    let as_link = &uncrossed[find(&uncrossed, &mount).context("missing mount")?];
    assert_eq!(
        as_link.node.node_type.to_link().as_deref(),
        Some(Path::new(MOUNTED))
    );

    for crosses in [true, false] {
        let (entries, notes) = if crosses {
            collect(roots.clone(), Mounted(live(&volume)?), &rules)?
        } else {
            collect(roots.clone(), LiveResolver, &rules)?
        };
        let entry = &entries[find(&entries, &mount).context("missing mount")?];
        assert_eq!(entry.node.is_dir(), crosses);
        assert_eq!(entry.node.meta.inode, as_link.node.meta.inode);
        assert_eq!(entry.node.meta.device_id, as_link.node.meta.device_id);
        assert_eq!(entry.node.meta.mtime, as_link.node.meta.mtime);
        let probe = find(&entries, &mount.join("Probe"));
        if crosses {
            assert_eq!(attributes(entry)? & FILE_ATTRIBUTE_REPARSE_POINT, 0);
            let probe = probe.context("missing mounted child")?;
            assert_eq!(read(&entries[probe])?, b"mount content");
        } else {
            assert!(probe.is_none());
        }
        let junction = &entries[find(&entries, &link).context("missing junction")?];
        assert!(junction.node.is_symlink());
        assert!(find(&entries, &link.join("Probe")).is_none());

        let notes = notes
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let warned = notes
            .iter()
            .filter(|(kind, _, _)| *kind == WalkNoteKind::BlockedMount)
            .map(|(_, path, _)| path.as_deref())
            .collect::<Vec<_>>();
        let expected: &[_] = if crosses {
            &[]
        } else {
            &[Some(mount.as_path())]
        };
        assert_eq!(warned, expected, "{notes:?}");
    }
    Ok(())
}

#[test]
fn native_multi_root_walk_orders_components_before_children() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let first = fixture.path().join(r"a\leaf");
    let last = fixture.path().join("a-z");
    for root in [&first, &last] {
        fs::create_dir_all(root)?;
        fs::write(root.join("child"), b"data")?;
    }
    let selected = canonical_roots(&roots(&[last.clone(), first.clone()])?)?;
    let (entries, _) = collect(selected, LiveResolver, &ExcludeRules::default())?;
    let paths: Vec<_> = entries.into_iter().map(|entry| entry.path).collect();
    assert_eq!(
        paths,
        [
            first.clone(),
            first.join("child"),
            last.clone(),
            last.join("child")
        ]
    );
    Ok(())
}

/// Real NTFS mount records with the captured volume supplied by the resolver.
/// The root-volume case must stop at the link even with a folder above the mounts.
#[test]
fn renamed_mount_parent_siblings_and_return_to_root() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let source = fixture.path().join("Source");
    let volume = fixture.path().join("Volume");
    fs::create_dir(&volume)?;
    fs::write(volume.join("probe"), b"mounted")?;
    for name in ["one", "two"] {
        let path = source.join("before").join(name);
        fs::create_dir_all(&path)?;
        volume_mount(&path)?;
    }
    let selected = canonical_roots(&roots(std::slice::from_ref(&source))?)?;
    let captured = Mounted(live(&volume)?);
    fs::rename(source.join("before"), source.join("after"))?;
    let rules = ExcludeRules::default();
    let (entries, _) = collect(selected.clone(), captured, &rules)?;
    let (back, notes) = collect(selected, Mounted(live(&source)?), &rules)?;
    let notes = notes
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    for name in ["one", "two"] {
        let path = source.join("after").join(name);
        let child = path.join("probe");
        let entry = entries
            .iter()
            .find(|e| e.path == child)
            .context("missing child of renamed mount")?;
        assert_eq!(read(entry)?, b"mounted");
        assert!(back.iter().any(|e| e.path == path && e.node.is_symlink()));
        assert!(
            notes.iter().any(|(kind, at, detail)| {
                *kind == WalkNoteKind::BlockedMount
                    && at.as_ref() == Some(&path)
                    && detail.contains(&format!("from {},", source.display()))
            }),
            "{notes:?}"
        );
    }
    Ok(())
}
