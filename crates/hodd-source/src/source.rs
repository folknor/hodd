//! [`ShadowSource`]: the `ReadSource` hodd hands to `Repository::archive_with_parent_outcome`.
//!
//! Iterator contract (hodd-repo `archiver/tree.rs`, `archiver/parent.rs`): depth-first,
//! each subtree contiguous, a directory before its descendants, logical paths unique,
//! siblings in `Path` order. Roots are sorted and non-overlapping ([`crate::roots`]).
//!
//! Original paths control excludes, tree placement and scan diagnostics. Read paths are
//! resolved for roots and verified mount crossings. Ordinary directories stay on the
//! volume reached through their parent, even if a planned mount mapping names that path.
//! A selected subdirectory root is emitted with its metadata; a drive root is synthesized
//! by the archiver. Explicit roots are exempt from the child exclusion rules.
//!
//! A custom source lets the walker switch volumes while retaining the original paths,
//! open Windows entries with backup intent and attach metadata from the handles it opened.
//! Alternate data streams are outside the walk. Nodes record link counts without encoding
//! hard-link relationships between paths.

use std::collections::{BTreeMap, VecDeque};
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::SystemTime;

use hodd_repo::jiff::Timestamp;
use hodd_repo::repofile::{Metadata, Node, NodeType};
use hodd_repo::{
    ErrorKind, ReadSource, ReadSourceEntry, ReadSourceError, ReadSourceOpen, RusticError,
    RusticResult,
};

use crate::excludes::ExcludeSet;
use crate::resolve::{Resolved, Resolver};
use crate::roots::Roots;
use crate::sys::{self, FileId, Kind, Stat};
#[cfg(any(windows, test))]
use crate::winattrs::WindowsMetadataNote;

use self::reader::BackupReader;

const MAX_NOTE_SAMPLES: usize = 5;

/// Warning categories collected during the walk. Entry errors go through hodd-repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WalkNoteKind {
    BlockedMount,
    MetadataOnly,
    SecurityDescriptor,
    ExtendedAttributes,
    SecurityDescriptorAndExtendedAttributes,
    SaclDropped,
    Timestamp,
}

/// A retained warning example. Run-level warnings have no associated path.
#[derive(Debug, Clone)]
pub struct WalkNoteSample {
    pub path: Option<PathBuf>,
    pub detail: String,
}

/// The full count and the first few examples of a warning kind.
#[derive(Debug, Clone, Default)]
pub struct WalkNoteGroup {
    pub count: u64,
    pub samples: Vec<WalkNoteSample>,
}

/// Warnings collected during the walk, with independent sample limits per kind.
#[derive(Debug, Clone, Default)]
pub struct Notes(Arc<Mutex<BTreeMap<WalkNoteKind, WalkNoteGroup>>>);

impl Notes {
    fn warn(&self, kind: WalkNoteKind, path: Option<&Path>, detail: &str) {
        let mut groups = self
            .0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let group = groups.entry(kind).or_default();
        group.count += 1;
        if group.samples.len() < MAX_NOTE_SAMPLES {
            group.samples.push(WalkNoteSample {
                path: path.map(Path::to_path_buf),
                detail: detail.to_owned(),
            });
        }
    }

    /// Take a snapshot of the warning counts and samples for the caller's diagnostic sink.
    #[must_use]
    pub fn groups(&self) -> BTreeMap<WalkNoteKind, WalkNoteGroup> {
        self.0
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    #[cfg(any(windows, test))]
    fn windows_metadata(&self, path: &Path, note: &WindowsMetadataNote) {
        match note {
            WindowsMetadataNote::SaclDropped => self.warn(
                WalkNoteKind::SaclDropped,
                None,
                "SACL access needs SeSecurityPrivilege, which is not held: SACLs are \
                 not backed up for the rest of this run",
            ),
            WindowsMetadataNote::AccessDenied => self.warn(
                WalkNoteKind::SecurityDescriptorAndExtendedAttributes,
                Some(path),
                "security descriptor and EAs not readable (access denied)",
            ),
            WindowsMetadataNote::SecurityDescriptor(error) => self.warn(
                WalkNoteKind::SecurityDescriptor,
                Some(path),
                &format!("security descriptor not read: {error}"),
            ),
            WindowsMetadataNote::ExtendedAttributes(error) => self.warn(
                WalkNoteKind::ExtendedAttributes,
                Some(path),
                &format!("extended attributes not read: {error}"),
            ),
        }
    }
}

/// Walks original roots through a [`Resolver`].
#[derive(Debug)]
pub struct ShadowSource<R: Resolver> {
    shared: Arc<Shared<R>>,
}

#[derive(Debug)]
struct Shared<R> {
    roots: Roots,
    resolver: R,
    excludes: ExcludeSet,
    notes: Notes,
}

impl<R: Resolver> ShadowSource<R> {
    /// The roots are walked in their order and declared as the snapshot's paths.
    #[must_use]
    pub fn new(roots: Roots, resolver: R, excludes: ExcludeSet) -> Self {
        Self {
            shared: Arc::new(Shared {
                roots,
                resolver,
                excludes,
                notes: Notes::default(),
            }),
        }
    }

    #[must_use]
    pub fn notes(&self) -> Notes {
        self.shared.notes.clone()
    }
}

impl<R: Resolver> ReadSource for ShadowSource<R> {
    type Open = BackupFile;
    type Iter = ShadowWalk<R>;

    fn roots(&self) -> &[PathBuf] {
        self.shared.roots.as_paths()
    }

    fn entries(&self) -> Self::Iter {
        ShadowWalk {
            shared: Arc::clone(&self.shared),
            roots: self.shared.roots.as_paths().to_vec().into(),
            stack: Vec::new(),
            sd: sys::SdPolicy::default(),
        }
    }
}

/// Where a file's content is opened from.
#[derive(Debug, Clone)]
enum OpenFrom {
    /// Relative to the (validated) parent directory handle.
    At(sys::Dir, OsString),
    /// By path (a root that is a file).
    Path(PathBuf),
}

/// How to read one file's content.
#[derive(Debug, Clone)]
pub struct BackupFile {
    original: PathBuf,
    read: Option<Read>,
}

/// Where and what to open: the stat'ed identity and, for a file under a data-transparent
/// filter, the tag the open must still find.
#[derive(Debug, Clone)]
struct Read {
    from: OpenFrom,
    expect: FileId,
    filter: Option<u32>,
}

impl BackupFile {
    /// A file whose content is never opened (cloud placeholder, unknown reparse tag).
    fn empty(original: PathBuf) -> Self {
        Self {
            original,
            read: None,
        }
    }
}

mod reader {
    use std::fs::File;
    use std::io::{self, Read};

    /// The reader for a [`super::BackupFile`].
    #[derive(Debug)]
    pub enum BackupReader {
        File(File),
        Empty,
    }

    impl Read for BackupReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self {
                Self::File(f) => f.read(buf),
                Self::Empty => Ok(0),
            }
        }
    }
}

impl ReadSourceOpen for BackupFile {
    type Reader = BackupReader;

    fn open(self) -> RusticResult<Self::Reader> {
        match self.read {
            None => Ok(BackupReader::Empty),
            Some(Read {
                from,
                expect,
                filter,
            }) => match from {
                OpenFrom::At(dir, name) => sys::open_at(&dir, &name, expect, filter),
                OpenFrom::Path(path) => sys::open(&path, expect, filter),
            }
            .map(BackupReader::File)
            .map_err(|e| io_error(&self.original, "open", e)),
        }
    }
}

fn io_error(original: &Path, during: &str, e: io::Error) -> Box<RusticError> {
    RusticError::with_source(ErrorKind::InputOutput, "{during} `{path}` failed", e)
        .attach_context("path", original.display().to_string())
        .attach_context("during", during.to_string())
}

/// One open directory of the walk. Every active ancestor keeps its handle and its whole
/// sorted listing, so handles grow with depth and listing memory with the active frames'
/// sizes; one wide directory, or several wide ancestors at once, can dominate. Sorted
/// traversal needs ordered entries, and an in-memory listing per level is this walker's
/// choice for that. Handles pinned by files queued to the archiver (each `BackupFile`
/// holds its parent's `Dir`) are bounded by hodd-repo's fixed read-ahead window.
struct Frame {
    original: PathBuf,
    read: PathBuf,
    dir: sys::Dir,
    names: std::vec::IntoIter<sys::Entry>,
}

/// A child being visited: its parent directory and listing entry (handle-relative access),
/// or nothing for a root or a crossed mount's target (path access).
type At<'a> = Option<(&'a sys::Dir, &'a sys::Entry)>;

/// The iterator behind [`ShadowSource::entries`].
pub struct ShadowWalk<R> {
    shared: Arc<Shared<R>>,
    roots: VecDeque<PathBuf>,
    stack: Vec<Frame>,
    /// This walk's security-descriptor privilege fallback.
    sd: sys::SdPolicy,
}

type Item = Result<ReadSourceEntry<BackupFile>, ReadSourceError>;

/// A failed entry at its logical path.
fn failed(path: &Path, error: Box<RusticError>) -> Item {
    Err(ReadSourceError {
        path: path.to_path_buf(),
        error,
    })
}

fn timestamp(
    t: Option<SystemTime>,
    original: &Path,
    field: &str,
    notes: &Notes,
) -> Option<Timestamp> {
    t.and_then(|t| match Timestamp::try_from(t) {
        Ok(t) => Some(t),
        Err(_) => {
            notes.warn(
                WalkNoteKind::Timestamp,
                Some(original),
                &format!("{field} timestamp is outside the supported range and was omitted"),
            );
            None
        }
    })
}

fn node(original: &Path, st: &Stat, node_type: NodeType, notes: &Notes) -> Node {
    #[cfg(any(windows, test))]
    for note in &st.win.notes {
        notes.windows_metadata(original, note);
    }
    let name = original.file_name().unwrap_or(original.as_os_str());
    let mtime = timestamp(st.mtime, original, "mtime", notes);
    let meta = Metadata {
        extended_attributes: st.win.extended_attributes(),
        mode: Some(st.mode),
        mtime,
        // Match restic's default: reading files and listing directories can change atime.
        atime: mtime,
        ctime: timestamp(st.ctime, original, "ctime", notes),
        uid: st.uid,
        gid: st.gid,
        inode: st.id.inode(),
        device_id: st.id.volume,
        size: st.size,
        links: st.links,
        ..Metadata::default()
    };
    let mut node = Node::new_node(name, node_type, meta);
    // Encode Windows metadata in restic's node format (crate::winattrs).
    node.generic_attributes = st.win.attrs.to_generic();
    node
}

impl<R: Resolver> ShadowWalk<R> {
    /// Opens and lists a directory to be descended into. `Ok(None)` = excluded by
    /// `if-present`. A child is opened relative to its parent (`at`), a root or a crossed
    /// mount's target by path. Either open must find the directory that was stat'ed
    /// (`expect`); only a synthesised volume root has no stat.
    fn list(
        &self,
        read: &Path,
        original: &Path,
        at: Option<(&sys::Dir, &std::ffi::OsStr)>,
        expect: Option<FileId>,
        is_root: bool,
    ) -> Result<Option<(sys::Dir, Vec<sys::Entry>)>, Box<RusticError>> {
        let dir = match (at, expect) {
            (Some((parent, name)), Some(expect)) => sys::open_dir_at(parent, name, expect),
            _ => sys::open_dir(read, expect),
        }
        .map_err(|e| io_error(original, "open directory", e))?;
        let mut names = sys::read_dir(&dir).map_err(|e| io_error(original, "list", e))?;
        let excluded_by_marker = self
            .shared
            .excludes
            .excluded_by_marker(names.iter().map(|e| e.name.as_os_str()));
        if !is_root && excluded_by_marker {
            return Ok(None);
        }
        names.sort();
        Ok(Some((dir, names)))
    }

    /// Lists and pushes a resolved directory and returns its entry when it has its own node.
    /// Hodd-repo synthesises volume roots. `at` is the parent directory and the name, for
    /// a child read where its parent led.
    fn dir(
        &mut self,
        original: PathBuf,
        st: Option<&Stat>,
        resolved: Resolved,
        is_root: bool,
        at: Option<(&sys::Dir, &std::ffi::OsStr)>,
    ) -> Option<Item> {
        let notes = self.shared.notes.clone();
        let emit = |n: Option<&Stat>| {
            n.map(|st| {
                Ok(ReadSourceEntry {
                    path: original.clone(),
                    node: node(&original, st, NodeType::Dir, &notes),
                    open: None,
                })
            })
        };
        match resolved {
            Resolved::Read(read) => {
                match self.list(&read, &original, at, st.map(|st| st.id), is_root) {
                    Err(e) => Some(failed(&original, e)),
                    Ok(None) => None,
                    Ok(Some((dir, names))) => {
                        let item = emit(st);
                        self.stack.push(Frame {
                            original,
                            read,
                            dir,
                            names: names.into_iter(),
                        });
                        item
                    }
                }
            }
            Resolved::Blocked { reason, .. } => {
                if is_root {
                    let e = RusticError::new(
                        ErrorKind::InputOutput,
                        "root `{path}` is blocked: {reason}",
                    )
                    .attach_context("path", original.display().to_string())
                    .attach_context("reason", reason);
                    return Some(failed(&original, e));
                }
                self.shared.notes.warn(
                    WalkNoteKind::BlockedMount,
                    Some(&original),
                    &format!("not read ({reason})"),
                );
                emit(st)
            }
            Resolved::Outside => Some(failed(
                &original,
                RusticError::new(
                    ErrorKind::Internal,
                    "path `{path}` resolved outside every root",
                )
                .attach_context("path", original.display().to_string())
                .ask_report(),
            )),
        }
    }

    fn stat(&self, original: &Path, read: &Path, at: At<'_>) -> RusticResult<Stat> {
        let st = match at {
            Some((d, e)) => sys::stat_at(d, &e.name, e.recall_on_open, &self.sd),
            None => sys::stat(read, &self.sd),
        };
        // Report the SACL switch before the result can be dropped (stat error, exclusion).
        #[cfg(windows)]
        if self.sd.take_sacl_dropped() {
            self.shared
                .notes
                .windows_metadata(original, &WindowsMetadataNote::SaclDropped);
        }
        st.map_err(|e| io_error(original, "stat", e))
    }

    fn visit(&mut self, original: PathBuf, read: &Path, at: At<'_>, is_root: bool) -> Option<Item> {
        // Selected roots are explicit backup targets; exclusions apply to entries below them.
        if !is_root && self.shared.excludes.is_excluded(&original) {
            return None;
        }
        let st = match self.stat(&original, read, at) {
            Ok(st) => st,
            Err(e) => return Some(failed(&original, e)),
        };
        self.visit_stat(original, read, at, is_root, &st)
    }

    fn visit_stat(
        &mut self,
        original: PathBuf,
        read: &Path,
        at: At<'_>,
        is_root: bool,
        st: &Stat,
    ) -> Option<Item> {
        let (node_type, open) = match &st.kind {
            // An ordinary directory is read where its parent led, never through the mapping.
            // The no-follow stat sees the snapshot, and a crossable mount is a mount point
            // there, so a directory at a planned mount folder (replaced before the snapshot)
            // belongs to the parent volume whatever the map says about that folder.
            Kind::Dir => {
                return self.dir(
                    original,
                    Some(st),
                    Resolved::Read(read.to_path_buf()),
                    is_root,
                    at.map(|(d, e)| (d, e.name.as_os_str())),
                );
            }
            Kind::File => self.file(&original, read, at, is_root, st, None)?,
            #[cfg(any(windows, test))]
            Kind::FilterFile(tag) => self.file(&original, read, at, is_root, st, Some(*tag))?,
            #[cfg(any(windows, test))]
            Kind::OpaqueDir(why) => {
                if is_root {
                    // An explicit root that cannot be listed is not a backup of it.
                    let e = RusticError::new(
                        ErrorKind::InputOutput,
                        "root `{path}` is not read: {reason}",
                    )
                    .attach_context("path", original.display().to_string())
                    .attach_context("reason", why.clone());
                    return Some(failed(&original, e));
                }
                self.shared.notes.warn(
                    WalkNoteKind::MetadataOnly,
                    Some(&original),
                    &format!("directory recorded empty, children not read ({why})"),
                );
                (NodeType::Dir, None)
            }
            Kind::Symlink(target) => (NodeType::from_link(target), None),
            #[cfg(any(windows, test))]
            Kind::MountPoint {
                target,
                is_volume_mount,
                recall,
            } => {
                // A recall attribute vetoes crossing: the mount is recorded as a link.
                if *recall {
                    self.shared.notes.warn(
                        WalkNoteKind::BlockedMount,
                        Some(&original),
                        "recall attribute; recorded as a link, target contents not read",
                    );
                    return Some(Ok(ReadSourceEntry {
                        node: node(
                            &original,
                            st,
                            NodeType::from_link(target),
                            &self.shared.notes,
                        ),
                        path: original,
                        open: None,
                    }));
                }
                // A verified mount can be blocked if its shadow entry became a junction.
                if !is_root
                    && let Some(resolved) =
                        crate::resolve::resolve_mount(self.shared.resolver.resolve(&original), read)
                {
                    return self.mount(original, st.clone(), resolved);
                }
                if *is_volume_mount {
                    self.shared.notes.warn(
                        WalkNoteKind::BlockedMount,
                        Some(&original),
                        "recorded as a link; target contents not read",
                    );
                }
                (NodeType::from_link(target), None)
            }
            Kind::MetadataOnly(why) => {
                if is_root {
                    // An explicit root whose content is not read is not a backup of it.
                    let e = RusticError::new(
                        ErrorKind::InputOutput,
                        "root `{path}` is not read: {reason}",
                    )
                    .attach_context("path", original.display().to_string())
                    .attach_context("reason", why.clone());
                    return Some(failed(&original, e));
                }
                self.shared.notes.warn(
                    WalkNoteKind::MetadataOnly,
                    Some(&original),
                    &format!("metadata only ({why})"),
                );
                (NodeType::File, Some(BackupFile::empty(original.clone())))
            }
            #[cfg(not(windows))]
            Kind::Special(t) => (t.clone(), None),
        };
        let mut node = node(&original, st, node_type, &self.shared.notes);
        if matches!(st.kind, Kind::MetadataOnly(_)) {
            // The empty content is what the snapshot holds and restic restores, so the
            // node says size 0: stat, read and the parent's node then agree, the archiver
            // reports no size change, and an unchanged entry matches its parent next run.
            node.meta.size = 0;
        }
        Some(Ok(ReadSourceEntry {
            node,
            path: original,
            open,
        }))
    }

    /// A file whose content is read: `None` when the size exclusion drops it. `filter` is
    /// the data-transparent tag the stat saw, which the open must still find.
    fn file(
        &self,
        original: &Path,
        read: &Path,
        at: At<'_>,
        is_root: bool,
        st: &Stat,
        filter: Option<u32>,
    ) -> Option<(NodeType, Option<BackupFile>)> {
        let exceeds_size_limit = self
            .shared
            .excludes
            .larger_than()
            .is_some_and(|max| st.size > max);
        if !is_root && exceeds_size_limit {
            return None;
        }
        let from = match at {
            Some((d, e)) => OpenFrom::At(d.clone(), e.name.clone()),
            None => OpenFrom::Path(read.to_path_buf()),
        };
        Some((
            NodeType::File,
            Some(BackupFile {
                original: original.to_path_buf(),
                read: Some(Read {
                    from,
                    expect: st.id,
                    filter,
                }),
            }),
        ))
    }

    #[cfg(any(windows, test))]
    fn mount(&mut self, original: PathBuf, st: Stat, resolved: Resolved) -> Option<Item> {
        let st = match &resolved {
            Resolved::Read(read) => match self.stat(&original, read, None) {
                Ok(st) if st.kind == Kind::Dir => st,
                Ok(_) => {
                    return Some(failed(
                        &original,
                        io_error(
                            &original,
                            "stat mount target",
                            io::Error::other("expected a directory on the mapped shadow"),
                        ),
                    ));
                }
                Err(e) => return Some(failed(&original, e)),
            },
            Resolved::Blocked { .. } => st.blocked_mount(),
            Resolved::Outside => st,
        };
        self.dir(original, Some(&st), resolved, false, None)
    }

    fn root(&mut self, original: PathBuf) -> Option<Item> {
        // `Roots` admits only unprefixed drive-absolute paths on Windows.
        #[cfg(windows)]
        debug_assert!(
            original.is_absolute()
                && matches!(
                    original.components().next(),
                    Some(Component::Prefix(prefix))
                        if matches!(prefix.kind(), std::path::Prefix::Disk(_))
                ),
            "root outside the Roots grammar: {}",
            original.display()
        );
        // A root that is itself a mount folder never needs its own stat before resolving:
        // VSS discovery refuses a root that is a reparse point, and the live resolver leaves
        // the path as is, so the stat below sees the mount point and `visit_stat`'s recall
        // veto applies to it as to a child. Under VSS, `resolve` reports `Blocked(MountChanged)`
        // at the root if another scope planned a mount edge on the root's volume at or above
        // its handle-derived location.
        let resolved = self.shared.resolver.resolve(&original);
        if original.parent().is_none() {
            // Volume root (`C:\`, or `/` on Unix): hodd-repo synthesises its node; like restic,
            // volume roots get no metadata of their own.
            return self.dir(original, None, resolved, true, None);
        }
        match resolved {
            Resolved::Read(read) => self.visit(original, &read, None, true),
            resolved => self.dir(original, None, resolved, true, None),
        }
    }
}

impl<R: Resolver> Iterator for ShadowWalk<R> {
    type Item = Item;

    fn next(&mut self) -> Option<Item> {
        loop {
            if let Some(frame) = self.stack.last_mut() {
                match frame.names.next() {
                    Some(entry) => {
                        let name = &entry.name;
                        if !matches!(
                            Path::new(name).components().next(),
                            Some(Component::Normal(component)) if component == name.as_os_str()
                        ) {
                            return Some(failed(
                                &frame.original,
                                io_error(
                                    &frame.original,
                                    "validate directory entry",
                                    io::Error::other("expected a single filename component"),
                                ),
                            ));
                        }
                        let original = frame.original.join(name);
                        let read = frame.read.join(name);
                        let parent = frame.dir.clone();
                        if let Some(item) =
                            self.visit(original, &read, Some((&parent, &entry)), false)
                        {
                            return Some(item);
                        }
                    }
                    None => {
                        _ = self.stack.pop();
                    }
                }
            } else {
                let root = self.roots.pop_front()?;
                if let Some(item) = self.root(root) {
                    return Some(item);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(unix)]
    fn ok<T, E: std::fmt::Debug>(result: Result<T, E>) -> anyhow::Result<T> {
        result.map_err(|e| anyhow::anyhow!("{e:?}"))
    }

    #[cfg(unix)]
    fn next_entry<T, E: std::fmt::Debug>(item: Option<Result<T, E>>) -> anyhow::Result<T> {
        ok(item.ok_or_else(|| anyhow::anyhow!("the walk ended early"))?)
    }

    #[cfg(unix)]
    fn open_file(file: Option<BackupFile>) -> anyhow::Result<BackupReader> {
        ok(file
            .ok_or_else(|| anyhow::anyhow!("the entry has no open handle"))?
            .open())
    }

    #[cfg(unix)]
    #[test]
    fn mount_points_use_the_mapping_and_keep_their_original_paths() -> anyhow::Result<()> {
        #[derive(Debug)]
        struct MountResolver(Resolved);

        impl Resolver for MountResolver {
            fn resolve(&self, _: &Path) -> Resolved {
                self.0.clone()
            }
        }

        let fixture = hodd_test_fixture::TestDir::new()?;
        let mount = fixture.path().join("mount");
        let shadow = fixture.path().join("shadow");
        std::fs::create_dir(&shadow)?;
        std::fs::write(shadow.join("file"), b"shadow data")?;
        let link = PathBuf::from("must-not-open-this-target");
        std::os::unix::fs::symlink(&link, &mount)?;
        let st = sys::stat(&mount, &sys::SdPolicy::default())?;
        let original = PathBuf::from("/original/mount");

        for (is_volume_mount, resolution, expected, crosses, note) in [
            (
                true,
                Resolved::Read(mount.clone()),
                NodeType::from_link(&link),
                false,
                Some("recorded as a link; target contents not read"),
            ),
            (
                false,
                Resolved::Read(mount.clone()),
                NodeType::from_link(&link),
                false,
                None,
            ),
            (
                false,
                Resolved::Blocked {
                    reason: "policy".into(),
                    at_entry: true,
                },
                NodeType::Dir,
                false,
                Some("not read (policy)"),
            ),
            // A junction below a mount folder that became an ordinary directory: the
            // ancestor's block does not reach it, so it stays a link.
            (
                false,
                Resolved::Blocked {
                    reason: "policy".into(),
                    at_entry: false,
                },
                NodeType::from_link(&link),
                false,
                None,
            ),
            (
                true,
                Resolved::Read(shadow.clone()),
                NodeType::Dir,
                true,
                None,
            ),
        ] {
            let mut st = st.clone();
            st.kind = Kind::MountPoint {
                target: link.clone(),
                is_volume_mount,
                recall: false,
            };
            let source = ShadowSource::new(
                Roots::none(),
                MountResolver(resolution),
                ExcludeSet::compile(&crate::excludes::ExcludeRules::default())?,
            );
            let mut walk = source.entries();
            let entry = next_entry(walk.visit_stat(original.clone(), &mount, None, false, &st))?;
            assert_eq!(entry.path, original);
            assert_eq!(entry.node.node_type, expected);
            if crosses {
                let child = next_entry(walk.next())?;
                assert_eq!(child.path, original.join("file"));
                let mut reader = open_file(child.open)?;
                let mut content = String::new();
                io::Read::read_to_string(&mut reader, &mut content)?;
                assert_eq!(content, "shadow data");
            }
            assert!(walk.next().is_none());
            let groups = source.notes().groups();
            let group = groups.get(&WalkNoteKind::BlockedMount);
            if let Some(detail) = note {
                let group = group.ok_or_else(|| anyhow::anyhow!("note group present"))?;
                assert_eq!(group.count, 1);
                assert_eq!(group.samples.len(), 1);
                assert_eq!(group.samples[0].path.as_deref(), Some(original.as_path()));
                assert_eq!(group.samples[0].detail, detail);
            } else {
                assert!(group.is_none());
            }
        }
        Ok(())
    }

    /// A mount point with a recall attribute is never crossed, even where the resolver
    /// would read it.
    #[cfg(unix)]
    #[test]
    fn recall_vetoes_crossing_a_mount() -> anyhow::Result<()> {
        #[derive(Debug)]
        struct Crossing(PathBuf);

        impl Resolver for Crossing {
            fn resolve(&self, _: &Path) -> Resolved {
                Resolved::Read(self.0.clone())
            }
        }

        let fixture = hodd_test_fixture::TestDir::new()?;
        let shadow = fixture.path().join("shadow");
        std::fs::create_dir(&shadow)?;
        std::fs::write(shadow.join("file"), b"must not be read")?;
        // The entry's own read path differs from the mapped target, so the resolver would
        // cross it.
        let mount = fixture.path().join("mount");
        std::fs::create_dir(&mount)?;
        let link = PathBuf::from("target");
        let mut st = sys::stat(&mount, &sys::SdPolicy::default())?;
        st.kind = Kind::MountPoint {
            target: link.clone(),
            is_volume_mount: true,
            recall: true,
        };
        let source = ShadowSource::new(
            Roots::none(),
            Crossing(shadow.clone()),
            ExcludeSet::compile(&crate::excludes::ExcludeRules::default())?,
        );
        let mut walk = source.entries();
        let original = PathBuf::from("/original/mount");
        let entry = next_entry(walk.visit_stat(original.clone(), &mount, None, false, &st))?;
        assert_eq!(entry.node.node_type, NodeType::from_link(&link));
        assert!(walk.next().is_none());
        // Without the recall attribute the same entry is crossed.
        if let Kind::MountPoint { recall, .. } = &mut st.kind {
            *recall = false;
        }
        let entry = next_entry(walk.visit_stat(original.clone(), &mount, None, false, &st))?;
        assert_eq!(entry.node.node_type, NodeType::Dir);
        assert_eq!(next_entry(walk.next())?.path, original.join("file"));
        assert!(walk.next().is_none());
        let groups = source.notes().groups();
        assert_eq!(groups[&WalkNoteKind::BlockedMount].count, 1);
        Ok(())
    }

    /// A directory opened by path (a root, a crossed mount's target) must still be the one
    /// its stat saw.
    #[cfg(unix)]
    #[test]
    fn path_opened_directories_keep_their_identity() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let dir = fixture.path().join("dir");
        std::fs::create_dir(&dir)?;
        let st = sys::stat(&dir, &sys::SdPolicy::default())?;
        let source = ShadowSource::new(
            Roots::none(),
            crate::LiveResolver,
            ExcludeSet::compile(&crate::excludes::ExcludeRules::default())?,
        );
        let walk = source.entries();
        assert!(walk.list(&dir, &dir, None, Some(st.id), true).is_ok());
        // The original stays alive under another name, so its inode cannot be reused.
        std::fs::rename(&dir, fixture.path().join("aside"))?;
        std::fs::create_dir(&dir)?;
        let swapped = sys::stat(&dir, &sys::SdPolicy::default())?;
        assert_ne!(
            swapped.id, st.id,
            "the fixture must give the new directory a new id"
        );
        assert!(walk.list(&dir, &dir, None, Some(st.id), true).is_err());
        assert!(walk.list(&dir, &dir, None, None, true).is_ok());
        Ok(())
    }

    /// Unread entries keep their kind: a directory is a directory node with no children
    /// (never listed, even when it has entries), a file is a file node with empty content,
    /// and an unread directory as a root is an error, not an empty backup.
    #[cfg(unix)]
    #[test]
    fn unread_entries_keep_their_kind() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let dir = fixture.path().join("dir");
        std::fs::create_dir(&dir)?;
        std::fs::write(dir.join("child"), b"must not be listed")?;
        let file = fixture.path().join("file");
        std::fs::write(&file, b"file content")?;
        let source = ShadowSource::new(
            Roots::none(),
            crate::LiveResolver,
            ExcludeSet::compile(&crate::excludes::ExcludeRules::default())?,
        );
        let mut walk = source.entries();

        let mut st = sys::stat(&dir, &sys::SdPolicy::default())?;
        st.kind = Kind::OpaqueDir("cloud placeholder (not hydrated)".into());
        let original = PathBuf::from("/original/dir");
        let entry = next_entry(walk.visit_stat(original.clone(), &dir, None, false, &st))?;
        assert_eq!(entry.node.node_type, NodeType::Dir);
        assert!(entry.open.is_none());
        assert!(walk.next().is_none());
        assert!(matches!(
            walk.visit_stat(original, &dir, None, true, &st),
            Some(Err(_))
        ));

        // A filter-backed file is a file whose content is read (through the filter on
        // Windows; the Unix layer has no filters).
        let mut st = sys::stat(&file, &sys::SdPolicy::default())?;
        st.kind = Kind::FilterFile(crate::reparse::IO_REPARSE_TAG_DEDUP);
        let entry =
            next_entry(walk.visit_stat(PathBuf::from("/original/file"), &file, None, false, &st))?;
        assert_eq!(entry.node.node_type, NodeType::File);
        assert_eq!(entry.node.meta.size, 12);
        let mut content = String::new();
        io::Read::read_to_string(&mut open_file(entry.open)?, &mut content)?;
        assert_eq!(content, "file content");

        let mut st = sys::stat(&file, &sys::SdPolicy::default())?;
        st.kind = Kind::MetadataOnly("unsupported reparse tag 0xc0000004".into());
        assert!(
            matches!(
                walk.visit_stat(PathBuf::from("/original/file"), &file, None, true, &st),
                Some(Err(_))
            ),
            "a root whose content is not read is an error"
        );
        let entry =
            next_entry(walk.visit_stat(PathBuf::from("/original/file"), &file, None, false, &st))?;
        assert_eq!(entry.node.node_type, NodeType::File);
        assert_eq!(
            entry.node.meta.size, 0,
            "the size of the empty content stored"
        );
        let mut content = String::new();
        io::Read::read_to_string(&mut open_file(entry.open)?, &mut content)?;
        assert_eq!(content, "");

        let groups = source.notes().groups();
        let group = &groups[&WalkNoteKind::MetadataOnly];
        assert_eq!(group.count, 2);
        assert_eq!(
            group.samples[0].detail,
            "directory recorded empty, children not read (cloud placeholder (not hydrated))"
        );
        Ok(())
    }

    /// A walk can only start from `Roots`, which never holds a shadow, verbatim or UNC path,
    /// whether configured or received as a label.
    #[cfg(windows)]
    #[test]
    fn nonlogical_windows_roots_never_reach_the_walk() {
        let shadow = format!(
            r"{}HarddiskVolumeShadowCopy1\dir",
            hodd_vss::path::SHADOW_DEVICE_NAMESPACE
        );
        let unc = r"\\server\share\dir".to_owned();
        for root in [&shadow, &unc] {
            assert!(Roots::parse(&[root]).is_err(), "{root}");
            assert!(
                Roots::from_labels(&[PathBuf::from(root)]).is_err(),
                "{root}"
            );
        }
        // A verbatim spelling parses (to `C:\dir`) but is never accepted as a label.
        let verbatim =
            hodd_vss::path::verbatim_disk_path(&r"C:\dir".encode_utf16().collect::<Vec<_>>())
                .map(|w| String::from_utf16_lossy(&w))
                .unwrap_or_default();
        assert!(Roots::from_labels(&[PathBuf::from(verbatim)]).is_err());
    }

    #[test]
    fn noisy_metadata_warnings_preserve_other_groups_and_the_run_warning() {
        let notes = Notes::default();
        let path = Path::new("/original/file");
        for _ in 0..101 {
            notes.windows_metadata(path, &WindowsMetadataNote::AccessDenied);
        }
        notes.windows_metadata(
            path,
            &WindowsMetadataNote::SecurityDescriptor("SD error".into()),
        );
        notes.windows_metadata(
            path,
            &WindowsMetadataNote::ExtendedAttributes("EA error".into()),
        );
        notes.windows_metadata(path, &WindowsMetadataNote::SaclDropped);

        let groups = notes.groups();
        let denied = &groups[&WalkNoteKind::SecurityDescriptorAndExtendedAttributes];
        assert_eq!(denied.count, 101);
        assert_eq!(denied.samples.len(), MAX_NOTE_SAMPLES);
        for kind in [
            WalkNoteKind::SecurityDescriptor,
            WalkNoteKind::ExtendedAttributes,
        ] {
            let group = &groups[&kind];
            assert_eq!(group.count, 1);
            assert_eq!(group.samples[0].path.as_deref(), Some(path));
        }
        let sacl = &groups[&WalkNoteKind::SaclDropped];
        assert_eq!(sacl.count, 1);
        assert_eq!(sacl.samples[0].path, None);
    }

    #[test]
    fn unrepresentable_timestamp_is_omitted_with_a_warning() {
        let notes = Notes::default();
        let far_future = SystemTime::UNIX_EPOCH
            .checked_add(std::time::Duration::from_secs(300_000_000_000))
            .expect("the test timestamp is representable by SystemTime");

        assert!(
            timestamp(
                Some(far_future),
                Path::new("/original/file"),
                "mtime",
                &notes
            )
            .is_none()
        );
        let groups = notes.groups();
        let group = &groups[&WalkNoteKind::Timestamp];
        assert_eq!(group.count, 1);
        assert_eq!(
            group.samples[0].path.as_deref(),
            Some(Path::new("/original/file"))
        );
        assert!(group.samples[0].detail.starts_with("mtime timestamp"));
    }
}
