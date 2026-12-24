//! [`ShadowSource`]: the `ReadSource` hodd hands to `Repository::archive_with_parent_outcome`.
//!
//! Iterator contract (hodd-repo `ReadSource::entries`): depth-first, each subtree
//! contiguous, a directory before its descendants, logical paths unique. The contract
//! leaves sibling order free; this source emits siblings in `Path` order. Roots are
//! sorted and non-overlapping ([`crate::roots`]).
//!
//! Original paths control excludes, tree placement and scan diagnostics. Read paths are
//! resolved for roots and verified mount crossings. Ordinary directories stay on the
//! volume reached through their parent, even if a planned mount mapping names that path.
//! A selected subdirectory root is emitted with its metadata; a drive root is synthesized
//! by the archiver. Explicit roots are exempt from the child exclusion rules.
//!
//! A custom source lets the walker switch volumes while retaining the original paths,
//! open Windows entries with backup intent and attach metadata from the handles it opened.
//! Alternate data streams are not backed up: the walk reports each entry that has them.
//! Storing them as `name:stream` files would restore as the wrong thing off NTFS, and blobs
//! named only in a generic attribute would be deleted by restic's prune, which follows file
//! content. Nodes record link counts without encoding hard-link relationships between paths.

use std::collections::VecDeque;
use std::ffi::OsString;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::Arc;
use std::time::SystemTime;

use hodd_repo::jiff::Timestamp;
use hodd_repo::repofile::{Metadata, Node, NodeType};
use hodd_repo::{
    ErrorKind, ReadSource, ReadSourceEntry, ReadSourceError, ReadSourceOpen, RusticError,
    RusticResult,
};

use crate::attributes::{CONTENT_NOT_CAPTURED, EXTENDED_ATTRIBUTES, MetadataNote, Unread};
use crate::excludes::ExcludeSet;
use crate::resolve::{Resolved, Resolver};
use crate::roots::Roots;
use crate::sys::{self, FileId, Kind, Stat};
use crate::winattrs;

use self::reader::BackupReader;

/// Warning categories raised during the walk. Entry errors go through hodd-repo.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum WalkNoteKind {
    BlockedMount,
    MetadataOnly,
    SecurityDescriptor,
    ExtendedAttributes,
    SecurityDescriptorAndExtendedAttributes,
    ExtendedAttributesNotRestorable,
    SaclDropped,
    AlternateDataStreams,
    AlternateDataStreamsUnchecked,
    Timestamp,
    ExcludedByGlob,
    ExcludedByMarker,
    ExcludedBySize,
    MarkerNameNotUnicode,
}

impl WalkNoteKind {
    /// The status and log headline for this note.
    #[must_use]
    pub const fn headline(self) -> &'static str {
        match self {
            Self::BlockedMount => "mount points or junctions not followed",
            Self::MetadataOnly => "entries backed up as metadata only",
            Self::SecurityDescriptor => "security descriptors not read",
            Self::ExtendedAttributes => "extended attributes not read",
            Self::SecurityDescriptorAndExtendedAttributes => {
                "security descriptors and extended attributes not read"
            }
            Self::ExtendedAttributesNotRestorable => {
                "extended attributes stock restic cannot fully restore"
            }
            Self::SaclDropped => "SACLs not backed up",
            Self::AlternateDataStreams => "alternate data streams not backed up",
            Self::AlternateDataStreamsUnchecked => "alternate data streams not checked",
            Self::Timestamp => "timestamps omitted",
            Self::ExcludedByGlob => "entries excluded by glob",
            Self::ExcludedByMarker => "directories excluded by if-present",
            Self::ExcludedBySize => "files excluded by larger-than",
            Self::MarkerNameNotUnicode => "non-Unicode names skipped by if-present",
        }
    }
}

/// Where the walk reports every note, one call per item, as it is raised. Required, like
/// hodd-repo's `BackupDiagnostics`: notes are product output. What is kept (a full log,
/// counts, samples for status) is the sink's decision, not the walk's. Run-level notes
/// have no path. Called from the archive's reader threads.
pub trait NoteSink: Send + Sync {
    fn note(&self, kind: WalkNoteKind, path: Option<&Path>, detail: &str);
}

/// The walk's handle on its [`NoteSink`].
#[derive(Clone)]
struct Notes(Arc<dyn NoteSink>);

impl std::fmt::Debug for Notes {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Notes")
    }
}

impl Notes {
    fn warn(&self, kind: WalkNoteKind, path: Option<&Path>, detail: &str) {
        self.0.note(kind, path, detail);
    }

    fn omitted_timestamp(&self, path: &Path, field: &str) {
        self.warn(
            WalkNoteKind::Timestamp,
            Some(path),
            &format!("{field} timestamp is outside the supported range and was omitted"),
        );
    }

    fn metadata(&self, path: &Path, note: &MetadataNote) {
        match note {
            MetadataNote::Timestamp(field) => self.omitted_timestamp(path, field),
            MetadataNote::SaclDropped => self.warn(
                WalkNoteKind::SaclDropped,
                None,
                "SACL access needs SeSecurityPrivilege, which is not held: SACLs are \
                 not backed up for the rest of this run",
            ),
            MetadataNote::SaclDenied => self.warn(
                WalkNoteKind::SaclDropped,
                Some(path),
                "access denied when requesting the SACL: the security descriptor was backed \
                 up without it",
            ),
            MetadataNote::AccessDenied => self.warn(
                WalkNoteKind::SecurityDescriptorAndExtendedAttributes,
                Some(path),
                "security descriptor and EAs not readable (access denied)",
            ),
            MetadataNote::SecurityDescriptor(error) => self.warn(
                WalkNoteKind::SecurityDescriptor,
                Some(path),
                &format!("security descriptor not read: {error}"),
            ),
            MetadataNote::ExtendedAttributes(error) => self.warn(
                WalkNoteKind::ExtendedAttributes,
                Some(path),
                &format!("extended attributes not read: {error}"),
            ),
            MetadataNote::Streams(streams) => {
                self.warn(WalkNoteKind::AlternateDataStreams, Some(path), streams);
            }
            MetadataNote::StreamsUnchecked(error) => self.warn(
                WalkNoteKind::AlternateDataStreamsUnchecked,
                Some(path),
                error,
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
    /// The roots are walked in their order and declared as the snapshot's paths. Every
    /// walk note goes to `notes`.
    #[must_use]
    pub fn new(roots: Roots, resolver: R, excludes: ExcludeSet, notes: Arc<dyn NoteSink>) -> Self {
        Self {
            shared: Arc::new(Shared {
                roots,
                resolver,
                excludes,
                notes: Notes(notes),
            }),
        }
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
    Path,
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
    path: PathBuf,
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
                path,
                expect,
                filter,
            }) => match from {
                OpenFrom::At(dir, name) => sys::open_at(&dir, &name, expect, filter),
                OpenFrom::Path => sys::open(&path, expect, filter),
            }
            .map(BackupReader::File)
            .map_err(|e| io_error(&self.original, &path, "open", e)),
        }
    }
}

fn io_error(original: &Path, read: &Path, during: &str, e: io::Error) -> Box<RusticError> {
    RusticError::with_source(
        ErrorKind::InputOutput,
        "{during} `{path}` failed (read path `{read}`)",
        e,
    )
    .attach_context("path", original.display().to_string())
    .attach_context("read", read.display().to_string())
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

fn unread_root(path: &Path, reason: &str) -> Item {
    let error = RusticError::new(
        ErrorKind::InputOutput,
        "root `{path}` is not read: {reason}",
    )
    .attach_context("path", path.display().to_string())
    .attach_context("reason", reason.to_owned());
    failed(path, error)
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
            notes.omitted_timestamp(original, field);
            None
        }
    })
}

fn node(original: &Path, st: &Stat, node_type: NodeType, notes: &Notes) -> Node {
    // A flattened mount has already been converted to Kind::Dir. Keep the
    // existing link metadata policy for junctions and mounts left as links.
    #[cfg(any(windows, test))]
    let mount_link = matches!(st.kind, Kind::MountPoint { .. });
    #[cfg(not(any(windows, test)))]
    let mount_link = false;
    for note in &st.notes {
        if !mount_link
            || matches!(
                note,
                MetadataNote::AccessDenied
                    | MetadataNote::Timestamp(_)
                    | MetadataNote::Streams(_)
                    | MetadataNote::StreamsUnchecked(_)
            )
        {
            notes.metadata(original, note);
        }
    }
    let name = original.file_name().unwrap_or(original.as_os_str());
    let mtime = timestamp(st.mtime, original, "mtime", notes);
    let meta = Metadata {
        extended_attributes: if mount_link {
            Vec::new()
        } else {
            st.xattrs.ordinary()
        },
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
    node.generic_attributes = st.win.to_generic();
    if mount_link {
        _ = node
            .generic_attributes
            .remove(winattrs::SECURITY_DESCRIPTOR);
    } else {
        for detail in st.xattrs.restore_limits() {
            notes.warn(
                WalkNoteKind::ExtendedAttributesNotRestorable,
                Some(original),
                &detail,
            );
        }
        if let Some(remainder) = st.xattrs.remainder() {
            attach(&mut node, EXTENDED_ATTRIBUTES, &remainder);
        }
    }
    node
}

/// Adds one of hodd's own generic attributes ([`crate::attributes`]).
fn attach(node: &mut Node, key: &str, value: &impl serde::Serialize) {
    if let Some(value) = winattrs::raw(value) {
        _ = node.generic_attributes.insert(key.to_owned(), value);
    }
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
        .map_err(|e| io_error(original, read, "open directory", e))?;
        let mut names = sys::read_dir(&dir).map_err(|e| io_error(original, read, "list", e))?;
        names.sort();
        if !is_root && !self.shared.excludes.if_present().is_empty() {
            for entry in &names {
                let Some(name) = entry.name.to_str() else {
                    self.shared.notes.warn(
                        WalkNoteKind::MarkerNameNotUnicode,
                        Some(original),
                        &format!("entry name bytes {:02x?}", entry.name.as_encoded_bytes()),
                    );
                    continue;
                };
                if let Some(marker) = self.shared.excludes.matching_marker(name) {
                    self.shared.notes.warn(
                        WalkNoteKind::ExcludedByMarker,
                        Some(original),
                        &format!("contains marker `{marker}`"),
                    );
                    return Ok(None);
                }
            }
        }
        if let Some(pair) = names.windows(2).find(|pair| pair[0].name == pair[1].name) {
            return Err(io_error(
                original,
                read,
                "validate directory listing",
                io::Error::other(format!("duplicate entry name {:?}", pair[0].name)),
            ));
        }
        Ok(Some((dir, names)))
    }

    /// Lists and pushes a resolved directory and returns its entry when it has its own node.
    /// Hodd-repo synthesises volume roots. `at` is the parent directory and the name, for
    /// a child read where its parent led. `expect` identifies the directory being listed,
    /// which for a mount is a different object from the node described by `st`.
    fn dir(
        &mut self,
        original: PathBuf,
        st: Option<&Stat>,
        expect: Option<FileId>,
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
            Resolved::Read(read) => match self.list(&read, &original, at, expect, is_root) {
                Err(e) => Some(failed(&original, e)),
                Ok(None) => None,
                Ok(Some((dir, names))) => {
                    // The entry's own streams were noted from its stat. A volume root has no
                    // stat, and a crossed mount's stat describes the mount folder.
                    let object = match st {
                        None => Some("volume root: "),
                        Some(st) if Some(st.id) != expect => Some("mounted directory: "),
                        Some(_) => None,
                    };
                    if let Some(object) = object {
                        for note in sys::stream_notes(&dir, object) {
                            self.shared.notes.metadata(&original, &note);
                        }
                    }
                    let item = emit(st);
                    self.stack.push(Frame {
                        original,
                        read,
                        dir,
                        names: names.into_iter(),
                    });
                    item
                }
            },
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
                emit(st).map(|item| {
                    item.map(|mut entry| {
                        attach(&mut entry.node, CONTENT_NOT_CAPTURED, &Unread::BlockedMount);
                        entry
                    })
                })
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
                .metadata(original, &MetadataNote::SaclDropped);
        }
        st.map_err(|e| io_error(original, read, "stat", e))
    }

    fn visit(&mut self, original: PathBuf, read: &Path, at: At<'_>, is_root: bool) -> Option<Item> {
        // Selected roots are explicit backup targets; exclusions apply to entries below them.
        // This includes FilesNotToBackup directory matches, which prune at the matched path.
        if !is_root && let Some((origin, glob)) = self.shared.excludes.first_match(&original) {
            self.shared.notes.warn(
                WalkNoteKind::ExcludedByGlob,
                Some(&original),
                &format!("{origin} matched `{glob}`"),
            );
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
                    Some(st.id),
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
                    return Some(unread_root(&original, &why.to_string()));
                }
                self.shared.notes.warn(
                    WalkNoteKind::MetadataOnly,
                    Some(&original),
                    &format!("directory recorded empty, children not read ({why})"),
                );
                (NodeType::Dir, None)
            }
            Kind::Symlink(_) if is_root => {
                return Some(unread_root(
                    &original,
                    "configured root is a symlink. Configure its target path instead",
                ));
            }
            Kind::Symlink(target) => (NodeType::from_link(target), None),
            #[cfg(any(windows, test))]
            Kind::MountPoint {
                target,
                is_volume_mount,
                recall,
            } => {
                if is_root {
                    return Some(unread_root(
                        &original,
                        "configured root is a junction or volume mount. Select a direct path to the data",
                    ));
                }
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
                // Under a mapped root an unplanned mount keeps the same read path,
                // so resolve_mount returns None and the entry stays a link.
                if let Some(resolved) =
                    crate::resolve::resolve_mount(self.shared.resolver.resolve(&original), read)
                {
                    return self.mount(original, st, resolved);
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
                    return Some(unread_root(&original, &why.to_string()));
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
        match &st.kind {
            Kind::MetadataOnly(why) => attach(&mut node, CONTENT_NOT_CAPTURED, why),
            #[cfg(any(windows, test))]
            Kind::OpaqueDir(why) => attach(&mut node, CONTENT_NOT_CAPTURED, why),
            _ => {}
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
        if !is_root
            && let Some(max) = self.shared.excludes.larger_than()
            && st.size > max
        {
            self.shared.notes.warn(
                WalkNoteKind::ExcludedBySize,
                Some(original),
                &format!("{} bytes exceeds the {max}-byte limit", st.size),
            );
            return None;
        }
        let from = match at {
            Some((d, e)) => OpenFrom::At(d.clone(), e.name.clone()),
            None => OpenFrom::Path,
        };
        Some((
            NodeType::File,
            Some(BackupFile {
                original: original.to_path_buf(),
                read: Some(Read {
                    from,
                    path: read.to_path_buf(),
                    expect: st.id,
                    filter,
                }),
            }),
        ))
    }

    #[cfg(any(windows, test))]
    fn mount(&mut self, original: PathBuf, st: &Stat, resolved: Resolved) -> Option<Item> {
        let expect = match &resolved {
            Resolved::Read(read) => match self.stat(&original, read, None) {
                Ok(target) if target.kind == Kind::Dir => Some(target.id),
                Ok(_) => {
                    return Some(failed(
                        &original,
                        io_error(
                            &original,
                            read,
                            "stat mount target",
                            io::Error::other("expected a directory on the mapped shadow"),
                        ),
                    ));
                }
                Err(e) => return Some(failed(&original, e)),
            },
            Resolved::Blocked { .. } => None,
            // Being outside every root violates the resolver contract for a child.
            // Use the same error path as for an ordinary directory.
            Resolved::Outside => return self.dir(original, None, None, resolved, false, None),
        };
        // Both crossed and blocked mounts restore as ordinary directories. The target
        // stat supplies only the identity check for listing the mapped directory.
        let st = st.clone().blocked_mount();
        self.dir(original, Some(&st), expect, resolved, false, None)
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
        // VSS discovery refuses reparse-point roots. With live reads, the resolver leaves
        // the path as is and the no-follow stat lets `visit_stat` reject a link root.
        // Under VSS, `resolve` reports `Blocked(MountChanged)`
        // at the root if another scope planned a mount edge on the root's volume at or above
        // its handle-derived location.
        let resolved = self.shared.resolver.resolve(&original);
        if original.parent().is_none() {
            // Volume root (`C:\`, or `/` on Unix): hodd-repo synthesises its node; like restic,
            // volume roots get no metadata of their own.
            return self.dir(original, None, None, resolved, true, None);
        }
        match resolved {
            Resolved::Read(read) => self.visit(original, &read, None, true),
            resolved => self.dir(original, None, None, resolved, true, None),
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
                            // Report a diagnostic child under this parent. Joining the raw
                            // name could replace the parent or name an unrelated entry.
                            let invalid = frame
                                .original
                                .join(format!("<invalid entry {:02x?}>", name.as_encoded_bytes()));
                            return Some(failed(
                                &invalid,
                                io_error(
                                    &invalid,
                                    &frame.read,
                                    "validate directory entry",
                                    io::Error::other(format!(
                                        "expected a single filename component, got {name:?}"
                                    )),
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

    /// Every note the walk raised, in order.
    #[derive(Default)]
    struct Recorded(std::sync::Mutex<Vec<(WalkNoteKind, Option<PathBuf>, String)>>);

    impl NoteSink for Recorded {
        fn note(&self, kind: WalkNoteKind, path: Option<&Path>, detail: &str) {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push((kind, path.map(Path::to_path_buf), detail.to_owned()));
        }
    }

    impl Recorded {
        /// The path and detail of every note of `kind`.
        fn of(&self, kind: WalkNoteKind) -> Vec<(Option<PathBuf>, String)> {
            self.0
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .iter()
                .filter(|(k, ..)| *k == kind)
                .map(|(_, path, detail)| (path.clone(), detail.clone()))
                .collect()
        }
    }

    /// A source over no roots whose notes are recorded.
    #[cfg(unix)]
    fn recorded_source<R: Resolver>(
        resolver: R,
    ) -> anyhow::Result<(ShadowSource<R>, Arc<Recorded>)> {
        let notes = Arc::new(Recorded::default());
        let source = ShadowSource::new(
            Roots::none(),
            resolver,
            ExcludeSet::compile(&crate::excludes::ExcludeRules::default())?.0,
            Arc::clone(&notes) as Arc<dyn NoteSink>,
        );
        Ok((source, notes))
    }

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
    fn walk_reports_each_exclusion_once_at_the_path_it_drops() -> anyhow::Result<()> {
        use std::os::unix::ffi::OsStrExt;

        let fixture = hodd_test_fixture::TestDir::new()?;
        let root = fixture.path().join("root");
        std::fs::create_dir_all(root.join("glob/nested"))?;
        std::fs::create_dir(root.join("marker"))?;
        std::fs::create_dir(root.join("bad-name"))?;
        std::fs::write(root.join(".nobackup"), b"")?;
        std::fs::write(root.join("marker/.NoBackup"), b"")?;
        std::fs::write(root.join("marker/big"), b"123")?;
        std::fs::write(root.join("big"), b"123")?;
        std::fs::write(root.join("equal"), b"12")?;
        std::fs::write(
            root.join("bad-name")
                .join(std::ffi::OsStr::from_bytes(b"bad-\xff")),
            b"",
        )?;
        let roots = crate::parse_roots(&[root.to_str().expect("UTF-8 test root")])?;
        let (excludes, _) = ExcludeSet::compile(&crate::ExcludeRules {
            globs: vec!["glob".into(), "glob".into(), "root".into()],
            if_present: vec![".nobackup".into()],
            larger_than: Some(2),
            ..crate::ExcludeRules::default()
        })?;
        let notes = Arc::new(Recorded::default());
        let source = ShadowSource::new(
            roots,
            crate::LiveResolver,
            excludes,
            Arc::clone(&notes) as Arc<dyn NoteSink>,
        );
        let entries = ok(source.entries().collect::<Result<Vec<_>, _>>())?;
        assert!(entries.iter().any(|entry| entry.path == root.join("equal")));

        for (kind, relative, detail) in [
            (
                WalkNoteKind::ExcludedByGlob,
                "glob",
                "glob matched `**/glob`",
            ),
            (
                WalkNoteKind::ExcludedByMarker,
                "marker",
                "contains marker `.nobackup`",
            ),
            (
                WalkNoteKind::ExcludedBySize,
                "big",
                "3 bytes exceeds the 2-byte limit",
            ),
            (
                WalkNoteKind::MarkerNameNotUnicode,
                "bad-name",
                "entry name bytes",
            ),
        ] {
            let samples = notes.of(kind);
            assert_eq!(samples.len(), 1, "{kind:?}");
            assert_eq!(samples[0].0.as_deref(), Some(root.join(relative).as_path()));
            assert!(samples[0].1.starts_with(detail), "{samples:?}");
        }
        Ok(())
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
        let empty = fixture.path().join("empty");
        std::fs::create_dir(&empty)?;
        let link = PathBuf::from("must-not-open-this-target");
        std::os::unix::fs::symlink(&link, &mount)?;
        let st = sys::stat(&mount, &sys::SdPolicy::default())?;
        let original = PathBuf::from("/original/mount");

        for (is_volume_mount, resolution, expected, crosses, note) in [
            (
                true,
                Resolved::Read(mount.clone()),
                Some(NodeType::from_link(&link)),
                false,
                Some("recorded as a link; target contents not read"),
            ),
            (
                false,
                Resolved::Read(mount.clone()),
                Some(NodeType::from_link(&link)),
                false,
                None,
            ),
            (
                false,
                Resolved::Blocked {
                    reason: "policy".into(),
                    at_entry: true,
                },
                Some(NodeType::Dir),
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
                Some(NodeType::from_link(&link)),
                false,
                None,
            ),
            (
                true,
                Resolved::Read(shadow.clone()),
                Some(NodeType::Dir),
                true,
                None,
            ),
            (
                true,
                Resolved::Read(empty.clone()),
                Some(NodeType::Dir),
                false,
                None,
            ),
            (true, Resolved::Outside, None, false, None),
        ] {
            let mut st = st.clone();
            st.kind = Kind::MountPoint {
                target: link.clone(),
                is_volume_mount,
                recall: false,
            };
            st.win.file_attributes = Some(0x10 | crate::reparse::PROVIDER_STATE);
            st.win.creation_time = Some(123);
            st.win.security_descriptor = Some(vec![1, 2, 3]);
            st.xattrs.list = vec![crate::attributes::RawAttribute {
                name: b"mount-ea".to_vec(),
                flags: 0x80,
                value: vec![4, 5, 6],
            }];
            st.notes.push(MetadataNote::SaclDenied);

            let (source, notes) = recorded_source(MountResolver(resolution))?;
            let mut walk = source.entries();
            let Some(Err(error)) = walk.visit_stat(original.clone(), &mount, None, true, &st)
            else {
                anyhow::bail!("a mount-point root must be an error entry");
            };
            assert_eq!(error.path, original);
            assert!(
                error
                    .error
                    .display_log()
                    .contains("junction or volume mount")
            );
            let item = walk.visit_stat(original.clone(), &mount, None, false, &st);
            let Some(expected) = expected else {
                let Some(Err(error)) = item else {
                    anyhow::bail!("an outside mount must be an error entry");
                };
                assert_eq!(error.path, original);
                assert!(
                    error
                        .error
                        .display_log()
                        .contains("resolved outside every root")
                );
                assert!(walk.next().is_none());
                assert!(notes.of(WalkNoteKind::BlockedMount).is_empty());
                continue;
            };
            let entry = next_entry(item)?;
            assert_eq!(entry.path, original);
            assert_eq!(entry.node.node_type, expected);
            // A link node has no descriptor, so it has no SACL to miss.
            assert_eq!(
                notes.of(WalkNoteKind::SaclDropped).len(),
                usize::from(expected == NodeType::Dir)
            );
            if expected == NodeType::Dir {
                let mut directory_attrs = st.win.clone();
                directory_attrs.file_attributes = Some(0x10);
                let mut expected_attrs = directory_attrs.to_generic();
                let mut add = |key: &str, json: &str| -> anyhow::Result<()> {
                    let value = serde_json::value::RawValue::from_string(json.to_owned())?;
                    _ = expected_attrs.insert(key.to_owned(), value);
                    Ok(())
                };
                add(
                    EXTENDED_ATTRIBUTES,
                    r#"{"attributes":[{"name":"bW91bnQtZWE=","flags":128}]}"#,
                )?;
                // A crossed mount that is empty looks the same but was read.
                if note.is_some() {
                    add(CONTENT_NOT_CAPTURED, r#"{"reason":"blocked-mount"}"#)?;
                }
                for (key, value) in &expected_attrs {
                    assert_eq!(
                        entry.node.generic_attributes.get(key).map(|raw| raw.get()),
                        Some(value.get()),
                        "{key}"
                    );
                }
                assert_eq!(entry.node.generic_attributes.len(), expected_attrs.len());
                assert_eq!(entry.node.meta.extended_attributes.len(), 1);
                let ea = &entry.node.meta.extended_attributes[0];
                assert_eq!(ea.name, "mount-ea");
                assert_eq!(ea.value.as_deref(), Some([4, 5, 6].as_slice()));
                assert_eq!(entry.node.meta.inode, st.id.inode());
                assert_eq!(entry.node.meta.device_id, st.id.volume);
                assert_eq!(
                    entry.node.meta.mtime,
                    timestamp(st.mtime, &original, "mtime", &source.shared.notes)
                );
                assert_eq!(
                    entry.node.meta.ctime,
                    timestamp(st.ctime, &original, "ctime", &source.shared.notes)
                );
            } else {
                assert!(entry.node.meta.extended_attributes.is_empty());
                for key in [EXTENDED_ATTRIBUTES, CONTENT_NOT_CAPTURED] {
                    assert!(!entry.node.generic_attributes.contains_key(key), "{key}");
                }
                assert!(
                    !entry
                        .node
                        .generic_attributes
                        .contains_key(crate::winattrs::SECURITY_DESCRIPTOR)
                );
            }
            if crosses {
                let child = next_entry(walk.next())?;
                assert_eq!(child.path, original.join("file"));
                let mut reader = open_file(child.open)?;
                let mut content = String::new();
                io::Read::read_to_string(&mut reader, &mut content)?;
                assert_eq!(content, "shadow data");
            }
            assert!(walk.next().is_none());
            let blocked = notes.of(WalkNoteKind::BlockedMount);
            match note {
                Some(detail) => {
                    assert_eq!(blocked, [(Some(original.clone()), detail.to_owned())]);
                }
                None => assert!(blocked.is_empty()),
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
        let (source, notes) = recorded_source(Crossing(shadow.clone()))?;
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
        assert_eq!(notes.of(WalkNoteKind::BlockedMount).len(), 1);
        Ok(())
    }

    #[cfg(unix)]
    #[test]
    fn invalid_directory_entry_is_reported_below_its_parent() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let read = fixture.path().to_path_buf();
        std::fs::write(read.join("valid"), b"content")?;
        let original = PathBuf::from("/original/dir");
        let (source, _) = recorded_source(crate::LiveResolver)?;
        let mut walk = source.entries();
        let dir = sys::open_dir(&read, None)?;
        walk.stack.push(Frame {
            original: original.clone(),
            read,
            dir,
            names: vec![
                sys::Entry {
                    name: "/elsewhere".into(),
                    recall_on_open: false,
                },
                sys::Entry {
                    name: "valid".into(),
                    recall_on_open: false,
                },
            ]
            .into_iter(),
        });

        let Some(Err(error)) = walk.next() else {
            anyhow::bail!("the malformed child must be an error entry");
        };
        assert_eq!(error.path.parent(), Some(original.as_path()));
        assert!(error.error.display_log().contains("/elsewhere"));
        assert_eq!(next_entry(walk.next())?.path, original.join("valid"));
        assert!(walk.next().is_none());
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
        let (source, _) = recorded_source(crate::LiveResolver)?;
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
        let (source, notes) = recorded_source(crate::LiveResolver)?;
        let mut walk = source.entries();

        let mut st = sys::stat(&dir, &sys::SdPolicy::default())?;
        st.kind = Kind::OpaqueDir(Unread::CloudPlaceholder);
        let original = PathBuf::from("/original/dir");
        let entry = next_entry(walk.visit_stat(original.clone(), &dir, None, false, &st))?;
        assert_eq!(entry.node.node_type, NodeType::Dir);
        assert_eq!(
            entry.node.generic_attributes[CONTENT_NOT_CAPTURED].get(),
            r#"{"reason":"cloud-placeholder"}"#
        );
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
        assert!(entry.node.generic_attributes.is_empty());
        let mut content = String::new();
        io::Read::read_to_string(&mut open_file(entry.open)?, &mut content)?;
        assert_eq!(content, "file content");

        let mut st = sys::stat(&file, &sys::SdPolicy::default())?;
        st.kind = Kind::MetadataOnly(Unread::UnsupportedReparseTag {
            tag: Some(0xc000_0004),
        });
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
        assert_eq!(
            entry.node.generic_attributes[CONTENT_NOT_CAPTURED].get(),
            r#"{"reason":"unsupported-reparse-tag","tag":3221225476}"#
        );
        let mut content = String::new();
        io::Read::read_to_string(&mut open_file(entry.open)?, &mut content)?;
        assert_eq!(content, "");

        let metadata_only = notes.of(WalkNoteKind::MetadataOnly);
        assert_eq!(metadata_only.len(), 2);
        assert_eq!(
            metadata_only[0].1,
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
    fn windows_metadata_notes_carry_their_kind_and_path() {
        let recorded = Arc::new(Recorded::default());
        let notes = Notes(Arc::clone(&recorded) as Arc<dyn NoteSink>);
        let path = Path::new("/original/file");
        notes.metadata(path, &MetadataNote::AccessDenied);
        notes.metadata(path, &MetadataNote::SecurityDescriptor("SD error".into()));
        notes.metadata(path, &MetadataNote::ExtendedAttributes("EA error".into()));
        notes.metadata(path, &MetadataNote::SaclDropped);

        for kind in [
            WalkNoteKind::SecurityDescriptorAndExtendedAttributes,
            WalkNoteKind::SecurityDescriptor,
            WalkNoteKind::ExtendedAttributes,
        ] {
            let of = recorded.of(kind);
            assert_eq!(of.len(), 1, "{kind:?}");
            assert_eq!(of[0].0.as_deref(), Some(path));
        }
        let sacl = recorded.of(WalkNoteKind::SaclDropped);
        assert_eq!(sacl.len(), 1);
        assert_eq!(sacl[0].0, None);

        // One entry's denied SACL is the same kind, but names the entry and not the run.
        notes.metadata(path, &MetadataNote::SaclDenied);
        let sacl = recorded.of(WalkNoteKind::SaclDropped);
        assert_eq!(sacl.len(), 2);
        assert_eq!(sacl[1].0.as_deref(), Some(path));
        assert!(!sacl[1].1.contains("rest of this run"));
    }

    #[test]
    fn windows_timestamp_omission_uses_the_walk_timestamp_note() {
        let recorded = Arc::new(Recorded::default());
        let notes = Notes(Arc::clone(&recorded) as Arc<dyn NoteSink>);
        let path = Path::new("original");
        notes.metadata(path, &MetadataNote::Timestamp("creation"));
        assert_eq!(
            recorded.of(WalkNoteKind::Timestamp),
            vec![(
                Some(path.to_path_buf()),
                "creation timestamp is outside the supported range and was omitted".into(),
            )],
        );
    }

    #[test]
    fn unrepresentable_timestamp_is_omitted_with_a_warning() {
        let recorded = Arc::new(Recorded::default());
        let notes = Notes(Arc::clone(&recorded) as Arc<dyn NoteSink>);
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
        let timestamps = recorded.of(WalkNoteKind::Timestamp);
        assert_eq!(timestamps.len(), 1);
        assert_eq!(
            timestamps[0].0.as_deref(),
            Some(Path::new("/original/file"))
        );
        assert!(timestamps[0].1.starts_with("mtime timestamp"));
    }
}
