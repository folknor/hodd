//! Live Windows walker tests. Use an NTFS scratch directory and a runner that can
//! create symlinks and WOF files. The short-name test also needs 8.3 names.
#![cfg(windows)]

use std::ffi::{OsStr, OsString};
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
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
    LiveResolver, NoteSink, Resolved, Resolver, RootError, Roots, SECURITY_DESCRIPTOR,
    ShadowSource, WalkNoteKind, canonical_roots, check_aliases,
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
use windows_sys::Win32::System::IO::IO_STATUS_BLOCK;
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

fn collect<R: Resolver>(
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
    // FILE_FULL_EA_INFORMATION. The first record occupies 13 bytes plus
    // three padding bytes. Allocate u32s to align the buffer for NtSetEaFile.
    let mut storage = [0u32; 391];
    // SAFETY: storage is initialized and the slice spans its entire allocation.
    let bytes = unsafe {
        std::slice::from_raw_parts_mut(storage.as_mut_ptr().cast::<u8>(), size_of_val(&storage))
    };
    bytes[..16].copy_from_slice(b"\x10\0\0\0\0\x03\x01\0ONE\0\x42\0\0\0");
    bytes[16..28].copy_from_slice(b"\0\0\0\0\0\x03\0\x06BIG\0");
    bytes[28..].copy_from_slice(large);
    let file = OpenOptions::new().access_mode(FILE_WRITE_EA).open(path)?;
    let mut iosb = IO_STATUS_BLOCK::default();
    // SAFETY: file is live, iosb is writable and bytes is aligned and readable.
    let status = unsafe {
        NtSetEaFile(
            file.as_raw_handle(),
            &raw mut iosb,
            bytes.as_ptr().cast(),
            u32::try_from(bytes.len())?,
        )
    };
    ensure!(status == 0, "NtSetEaFile returned {status:#010x}");
    Ok(())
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
        LiveResolver.resolve(label),
        Resolved::Read(PathBuf::from(format!(r"\\?\{}", label.display())))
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
    junction(root)?;
    for (path, name, bytes) in [
        (&target, "of-target", &b"333"[..]),
        (&root.join("Junction"), "of-junction", b"4444"),
    ] {
        let mut stream = path.clone().into_os_string();
        stream.push(format!(":{name}"));
        let mut stream = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .custom_flags(FILE_FLAG_BACKUP_SEMANTICS | FILE_FLAG_OPEN_REPARSE_POINT)
            .open(stream)?;
        stream.write_all(bytes)?;
    }

    let roots = roots(&[root.to_owned()])?;
    let label = roots.as_paths()[0].clone();
    let (target, edge) = (label.join("Target"), label.join("Junction"));
    let rules = ExcludeRules::default();
    let of_target = "`of-target` (3 bytes)";
    let of_junction = "`of-junction` (4 bytes)";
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
            (&edge, of_junction.into()),
            (&target, of_target.into()),
            (&target.join("Probe"), of_probe.into()),
        ])
    );

    let mapping = MountMapping {
        edge: edge.clone(),
        resolution: LiveResolver.resolve(&target),
    };
    let (_, notes) = collect(roots.clone(), mapping, &rules)?;
    let notes = notes
        .0
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    assert_eq!(
        stream_notes(&notes),
        expected(&[
            (&edge, format!("mounted directory: {of_target}")),
            (&edge, of_junction.into()),
            (&edge.join("Probe"), of_probe.into()),
            (&target, of_target.into()),
            (&target.join("Probe"), of_probe.into()),
        ])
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
    let Resolved::Read(root_shadow) = Resolver::resolve(set.map(), root) else {
        anyhow::bail!("fixture root did not resolve into a shadow");
    };
    let Resolved::Read(first_shadow) = Resolver::resolve(set.map(), &first) else {
        anyhow::bail!("first mount did not resolve into a shadow");
    };
    let Resolved::Read(second_shadow) = Resolver::resolve(set.map(), &second) else {
        anyhow::bail!("second mount did not resolve into a shadow");
    };
    assert_ne!(first_shadow, second_shadow);
    for device in [&first_shadow, &second_shadow] {
        assert!(
            set.snapshots()
                .iter()
                .any(|snapshot| &snapshot.device == device)
        );
        assert!(!root_shadow.starts_with(device));
    }

    let (entries, _) = collect(roots.clone(), set.map().clone(), &ExcludeRules::default())?;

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
                result??;
                return Ok(());
            }
            Err(still) => pending = still,
        }
    }
}

#[derive(Debug)]
struct MountMapping {
    edge: PathBuf,
    resolution: Resolved,
}

impl Resolver for MountMapping {
    fn resolve(&self, original: &Path) -> Resolved {
        if original == self.edge {
            self.resolution.clone()
        } else {
            LiveResolver.resolve(original)
        }
    }
}

#[test]
fn mapped_and_blocked_junction_use_the_entry_metadata() -> anyhow::Result<()> {
    let fixture = TestDir::new()?;
    let root = fixture.path();
    fs::create_dir(root.join("Target"))?;
    fs::write(root.join("Target/Probe"), b"mount content")?;
    junction(root)?;

    let roots = roots(&[root.to_owned()])?;
    let label = &roots.as_paths()[0];
    let edge = label.join("Junction");
    let target = label.join("Target");
    let probe = edge.join("Probe");
    let rules = ExcludeRules::default();
    let (live, _) = collect(roots.clone(), LiveResolver, &rules)?;
    let link = live
        .iter()
        .find(|entry| entry.path == edge)
        .context("missing junction")?;
    let target_entry = live
        .iter()
        .find(|entry| entry.path == target)
        .context("missing target")?;
    assert!(link.node.is_symlink());
    assert_ne!(link.node.meta.inode, target_entry.node.meta.inode);

    // A real NTFS junction exercises the mount-point tag. This test resolver
    // supplies the same redirect or at-entry block that a shadow map can return.
    for (resolution, crosses) in [
        (LiveResolver.resolve(&target), true),
        (
            Resolved::Blocked {
                reason: "fixture block".into(),
                at_entry: true,
            },
            false,
        ),
    ] {
        let mapping = MountMapping {
            edge: edge.clone(),
            resolution,
        };
        let (entries, notes) = collect(roots.clone(), mapping, &rules)?;
        let entry = entries
            .iter()
            .find(|entry| entry.path == edge)
            .context("missing mount entry")?;
        assert!(entry.node.is_dir());
        assert_eq!(entry.node.meta.inode, link.node.meta.inode);
        assert_eq!(entry.node.meta.device_id, link.node.meta.device_id);
        assert_eq!(entry.node.meta.mtime, link.node.meta.mtime);
        assert_eq!(
            entry
                .node
                .generic_attributes
                .get(CREATION_TIME)
                .map(|v| v.get()),
            link.node
                .generic_attributes
                .get(CREATION_TIME)
                .map(|v| v.get())
        );
        assert_eq!(attributes(entry)? & FILE_ATTRIBUTE_REPARSE_POINT, 0);
        let child = entries.iter().find(|entry| entry.path == probe);
        if crosses {
            assert_eq!(
                read(child.context("missing mapped child")?)?,
                b"mount content"
            );
        } else {
            assert!(child.is_none());
        }

        let notes = notes
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let blocks = notes
            .iter()
            .filter(|(kind, _, _)| *kind == WalkNoteKind::BlockedMount)
            .map(|(_, path, detail)| (path.as_deref(), detail.as_str()))
            .collect::<Vec<_>>();
        if crosses {
            assert!(blocks.is_empty(), "{blocks:?}");
        } else {
            assert_eq!(blocks, [(Some(edge.as_path()), "not read (fixture block)")]);
        }
    }
    Ok(())
}
