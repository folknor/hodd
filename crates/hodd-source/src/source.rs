//! [`ShadowSource`]: the `ReadSource` hodd hands to `Repository::prepare_archive`.
//!
//! Iterator contract (hodd-repo `ReadSource::entries`): depth-first, each subtree
//! contiguous, a directory before its descendants, logical paths unique. The contract
//! leaves sibling order free; this source emits siblings in `Path` order. Roots are
//! sorted and non-overlapping ([`crate::roots`]).
//!
//! Original paths control excludes, tree placement and scan diagnostics. Read paths are
//! resolved for roots and for volume mounts, which are crossed into the captured volume
//! their target names. Everything else is read where its parent led.
//! Explicit roots are exempt from the child exclusion rules.
//!
//! The directories above a root are emitted too, once each and with their own metadata, ahead
//! of the first root below them that can be read. What is recorded of one depends on its own
//! path alone, never on the root that needs it or on how that root is reached. From the top
//! down, the first that is a link, is not in the snapshot or cannot be read, and all below
//! it, get made-up metadata ([`ReadSourceEntry::synthesised_directory`]). Excludes and
//! alternate data streams are not looked at there, since nobody selected these directories.
//!
//! A custom source lets the walker switch volumes while retaining the original paths,
//! open Windows entries with backup intent and attach metadata from the handles it opened.
//! Alternate data streams are not backed up: the walk reports each entry that has them.
//! Storing them as `name:stream` files would restore as the wrong thing off NTFS, and blobs
//! named only in a generic attribute would be deleted by restic's prune, which follows file
//! content. Nodes of the types stock restic records link counts for have them, without encoding
//! hard-link relationships between paths.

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
    RusticResult, stored_name,
};

use crate::attributes::{CONTENT_NOT_CAPTURED, EXTENDED_ATTRIBUTES, MetadataNote};
use crate::excludes::ExcludeSet;
use crate::resolve::Resolver;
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
    InheritanceUnknown,
    ExtendedAttributes,
    SecurityDescriptorAndExtendedAttributes,
    ExtendedAttributesNotRestorable,
    SaclDropped,
    AlternateDataStreams,
    AlternateDataStreamsUnchecked,
    ZoneIdentifier,
    RecallUnchecked,
    Timestamp,
    OwnerNames,
    ExcludedByGlob,
    ExcludedByMarker,
    ExcludedBySize,
    MarkerNameNotUnicode,
    ParentNotRead,
    ParentSynthesised,
}

impl WalkNoteKind {
    /// The status and log headline for this note.
    #[must_use]
    pub const fn headline(self) -> &'static str {
        match self {
            Self::BlockedMount => "mount points or junctions not followed",
            Self::MetadataOnly => "entries backed up as metadata only",
            Self::SecurityDescriptor => "security descriptors not read",
            Self::InheritanceUnknown => "permissions whose inheritance may not be recorded",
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
            Self::ZoneIdentifier => "download marks not backed up",
            Self::RecallUnchecked => "backup roots not checked for a recall attribute",
            Self::Timestamp => "timestamps omitted",
            Self::OwnerNames => "user or group names not recorded",
            Self::ExcludedByGlob => "entries excluded by glob",
            Self::ExcludedByMarker => "directories excluded by if-present",
            Self::ExcludedBySize => "files excluded by larger-than",
            Self::MarkerNameNotUnicode => "non-Unicode names skipped by if-present",
            Self::ParentNotRead => "directories above a backup root whose metadata was not read",
            Self::ParentSynthesised => "directories above a backup root recorded without metadata",
        }
    }

    /// Whether the note is only worth a line in the log. A mark that Windows puts on every
    /// download, or a root configured through a link, would otherwise raise a warning on each
    /// run, and teach operators to skip warnings.
    #[must_use]
    pub const fn log_only(self) -> bool {
        matches!(self, Self::ZoneIdentifier | Self::ParentSynthesised)
    }
}

/// Where the walk reports every note, one call per item, as it is raised. Required, like
/// hodd-repo's `BackupDiagnostics`: notes are product output. What is kept (a full log,
/// counts, samples for status) is the sink's decision, not the walk's. Run-level notes
/// have no path. Called from the archive's walk thread.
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
            MetadataNote::OwnerName(error) => self.warn(
                WalkNoteKind::OwnerNames,
                None,
                &format!("{error}. Its entries are recorded with the numeric id only"),
            ),
            MetadataNote::OwnerNamesStopped(why) => {
                self.warn(WalkNoteKind::OwnerNames, None, why);
            }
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
            MetadataNote::Inheritance(error) => self.warn(
                WalkNoteKind::InheritanceUnknown,
                Some(path),
                &format!("{error}: a restore may add permissions of the folder it restores into"),
            ),
            MetadataNote::ExtendedAttributes(error) => self.warn(
                WalkNoteKind::ExtendedAttributes,
                Some(path),
                &format!("extended attributes not read: {error}"),
            ),
            MetadataNote::Streams(streams) => {
                self.warn(WalkNoteKind::AlternateDataStreams, Some(path), streams);
            }
            MetadataNote::ZoneIdentifier(stream) => {
                self.warn(WalkNoteKind::ZoneIdentifier, Some(path), stream);
            }
            MetadataNote::StreamsUnchecked(error) => self.warn(
                WalkNoteKind::AlternateDataStreamsUnchecked,
                Some(path),
                error,
            ),
            MetadataNote::RecallUnchecked(error) => self.warn(
                WalkNoteKind::RecallUnchecked,
                Some(path),
                &format!(
                    "the recall attribute could not be looked up in the parent directory: {error}"
                ),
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
            above: Vec::new(),
            ready: VecDeque::new(),
            stack: Vec::new(),
            state: sys::WalkState::default(),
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
    filter: Option<(u32, u64)>,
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
        // The size limit and parent comparison use logical EOF. A filter delivering
        // another length could be serving its backing data. Even on a live volume
        // we cannot distinguish that from a concurrent write, so fail this file.
        Filter { file: File, remaining: u64 },
        Empty,
    }

    impl Read for BackupReader {
        fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
            match self {
                Self::File(f) => f.read(buf),
                Self::Filter { file, remaining } => {
                    let n = file.read(buf)?;
                    if n == 0 && !buf.is_empty() && *remaining != 0 {
                        return Err(io::Error::new(
                            io::ErrorKind::UnexpectedEof,
                            format!(
                                "filter-backed file ended {remaining} bytes before logical EOF"
                            ),
                        ));
                    }
                    *remaining = remaining.checked_sub(n as u64).ok_or_else(|| {
                        io::Error::new(
                            io::ErrorKind::InvalidData,
                            "filter-backed file exceeded logical EOF",
                        )
                    })?;
                    Ok(n)
                }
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
            }) => {
                let tag = filter.map(|(tag, _)| tag);
                let file = match from {
                    OpenFrom::At(dir, name) => sys::open_at(&dir, &name, expect, tag),
                    OpenFrom::Path => sys::open(&path, expect, tag),
                }
                .map_err(|e| io_error(&self.original, &path, "open", e))?;
                Ok(match filter {
                    Some((_, remaining)) => BackupReader::Filter { file, remaining },
                    None => BackupReader::File(file),
                })
            }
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
/// choice for that. A file waiting to be opened (each `BackupFile` holds its parent's
/// `Dir`) keeps that handle after the walk has left the directory: at most
/// [`hodd_repo::MAX_UNOPENED_ENTRIES`] of them.
struct Frame {
    original: PathBuf,
    read: PathBuf,
    dir: sys::Dir,
    names: std::vec::IntoIter<sys::Entry>,
}

/// A child being visited: its parent directory and listing entry (handle-relative access),
/// or nothing for a root or a crossed mount's target (path access).
type At<'a> = Option<(&'a sys::Dir, &'a sys::Entry)>;

/// An emitted directory above a root.
struct Above {
    original: PathBuf,
    /// `None` where the metadata was made up. Nothing below is looked up then, also not for a
    /// later root: it might lie behind a link.
    dir: Option<sys::Pinned>,
}

/// The iterator behind [`ShadowSource::entries`].
pub struct ShadowWalk<R> {
    shared: Arc<Shared<R>>,
    roots: VecDeque<PathBuf>,
    /// The directories above the last root emitted, topmost first. Roots are sorted, so a
    /// later root shares a leading part of it or nothing.
    above: Vec<Above>,
    /// A root's entry and the directories above it, to be emitted before the walk goes on.
    ready: VecDeque<ReadSourceEntry<BackupFile>>,
    stack: Vec<Frame>,
    /// What this walk's stats share.
    state: sys::WalkState,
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
                    | MetadataNote::ZoneIdentifier(_)
                    | MetadataNote::StreamsUnchecked(_)
            )
        {
            notes.metadata(original, note);
        }
    }
    let name = stored_name(original).unwrap_or(original.as_os_str().into());
    let mtime = timestamp(st.mtime, original, "mtime", notes);
    // On Unix, match restic's choice of node types so link counts agree in both trees.
    // On Windows, hodd records file link counts even though restic 0.20.0 omits them.
    // A directory's count follows from its subdirectories.
    let links = match node_type {
        NodeType::File
        | NodeType::Symlink { .. }
        | NodeType::Dev { .. }
        | NodeType::Chardev { .. } => st.links,
        NodeType::Dir | NodeType::Fifo | NodeType::Socket => 0,
    };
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
        user: st.user.clone(),
        group: st.group.clone(),
        inode: st.id.inode(),
        device_id: st.id.volume,
        size: st.size,
        links,
    };
    let mut node = Node::new_node(&name, node_type, meta);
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
    /// (`expect`); only a volume root as a backup root has no stat.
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

    /// Lists and pushes a directory and returns its entry. A volume root (no `st`) gets its
    /// entry from [`Self::place`], and nothing is returned. `at` is the parent directory and the name, for
    /// a child read where its parent led. `expect` identifies the directory being listed,
    /// which for a mount is a different object from the node described by `st`.
    fn dir(
        &mut self,
        original: PathBuf,
        st: Option<&Stat>,
        expect: Option<FileId>,
        read: PathBuf,
        is_root: bool,
        at: Option<(&sys::Dir, &std::ffi::OsStr)>,
    ) -> Option<Item> {
        let (dir, names) = match self.list(&read, &original, at, expect, is_root) {
            Err(e) => return Some(failed(&original, e)),
            Ok(None) => return None,
            Ok(Some(listed)) => listed,
        };
        // The entry's own streams were noted from its stat. A volume root has no stat, and a
        // crossed mount's stat describes the mount folder.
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
        let item = st.map(|st| {
            Ok(ReadSourceEntry {
                path: original.clone(),
                node: node(&original, st, NodeType::Dir, &self.shared.notes),
                open: None,
            })
        });
        self.stack.push(Frame {
            original,
            read,
            dir,
            names: names.into_iter(),
        });
        item
    }

    fn stat(&self, original: &Path, read: &Path, at: At<'_>) -> RusticResult<Stat> {
        let st = match at {
            Some((d, e)) => sys::stat_at(d, &e.name, e.recall_on_open, &self.state),
            None => sys::stat(read, &self.state),
        };
        // Report what belongs to the walk before the result can be dropped (stat error,
        // exclusion).
        for note in self.state.take_notes() {
            self.shared.notes.metadata(original, &note);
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
            Kind::Dir => {
                // Even a planned mount comes here if the shadow contains
                // an ordinary folder. Planning supplies volumes, never a
                // second path lookup that could redirect this directory.
                return self.dir(
                    original,
                    Some(st),
                    Some(st.id),
                    read.to_path_buf(),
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
                    &format!("directory recorded empty, all children skipped including local files ({why})"),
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
                // A junction names a path, which would have to be looked up on the live
                // system, so it stays a link. A volume mount names a volume.
                if *is_volume_mount {
                    let device = self.shared.resolver.mounted_volume(target);
                    // The first frame on the volume is where this branch entered it.
                    let entered = device.as_ref().and_then(|device| {
                        self.stack
                            .iter()
                            .find(|frame| frame.read.starts_with(device))
                    });
                    let why = match (device, entered) {
                        (Some(device), None) => return self.mount(original, st, device),
                        (_, Some(entered)) => format!(
                            "recorded as a link; its volume is already being read from {}, and \
                             anything on it outside that folder is not read here",
                            entered.original.display()
                        ),
                        (None, None) => "recorded as a link; target contents not read".to_owned(),
                    };
                    self.shared
                        .notes
                        .warn(WalkNoteKind::BlockedMount, Some(&original), &why);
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
                    filter: filter.map(|tag| (tag, st.size)),
                }),
            }),
        ))
    }

    /// Crosses a volume mount: the mounted volume's root directory, at `read`, is listed under
    /// the mount folder's path. The node keeps the mount folder's own metadata and restores as
    /// an ordinary directory. The target's stat supplies only the identity check for the
    /// listing.
    #[cfg(any(windows, test))]
    fn mount(&mut self, original: PathBuf, st: &Stat, read: PathBuf) -> Option<Item> {
        let target = match self.stat(&original, &read, None) {
            Ok(target) => target,
            Err(e) => return Some(failed(&original, e)),
        };
        if target.kind != Kind::Dir {
            let e = io::Error::other("expected a directory at the root of the mounted volume");
            return Some(failed(
                &original,
                io_error(&original, &read, "stat mount target", e),
            ));
        }
        let st = st.clone().crossed_mount();
        self.dir(original, Some(&st), Some(target.id), read, false, None)
    }

    fn root(&mut self, original: &Path) -> Option<Item> {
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
        let Some(read) = self.shared.resolver.root(original) else {
            let e = RusticError::new(ErrorKind::Internal, "root `{path}` has no read path")
                .attach_context("path", original.display().to_string())
                .ask_report();
            return Some(failed(original, e));
        };
        // The root comes first: one that fails leaves no directories behind.
        if original.parent().is_none() {
            // Volume root (`C:\`, or `/` on Unix).
            if let Some(failed) = self.dir(original.into(), None, None, read, true, None) {
                return Some(failed);
            }
            self.place(original, None);
            return None;
        }
        match self.visit(original.into(), &read, None, true)? {
            Ok(entry) => {
                self.place(original, Some(entry));
                None
            }
            Err(e) => Some(Err(e)),
        }
    }

    /// Queues the root's `entry` behind the directories above it that no earlier root has
    /// brought. A volume root is itself the topmost directory and has no `entry`.
    fn place(&mut self, root: &Path, entry: Option<ReadSourceEntry<BackupFile>>) {
        let skip = usize::from(entry.is_some());
        let mut above: Vec<&Path> = root.ancestors().skip(skip).collect();
        above.reverse();
        let shared = self
            .above
            .iter()
            .zip(&above)
            .take_while(|(known, path)| known.original == **path)
            .count();
        self.above.truncate(shared);
        for path in &above[shared..] {
            let (dir, entry) = self.directory_above(path);
            self.above.push(Above {
                original: path.to_path_buf(),
                dir,
            });
            // The Unix root directory has no node.
            self.ready.extend(entry);
        }
        self.ready.extend(entry);
    }

    /// The entry of a directory above a root, and its handle if its metadata was read. It is
    /// looked up in the directory that `self.above` ends with.
    fn directory_above(
        &self,
        path: &Path,
    ) -> (Option<sys::Pinned>, Option<ReadSourceEntry<BackupFile>>) {
        let notes = &self.shared.notes;
        let found = match self.above.last() {
            None => match self.shared.resolver.top(path) {
                Some(read) => sys::pin_top(&read),
                None => {
                    notes.warn(
                        WalkNoteKind::ParentSynthesised,
                        Some(path),
                        "the backup does not read this drive; the directories from here down to \
                         the root have made-up metadata",
                    );
                    return (None, ReadSourceEntry::synthesised_directory(path));
                }
            },
            Some(Above { dir: None, .. }) => {
                return (None, ReadSourceEntry::synthesised_directory(path));
            }
            Some(Above { dir: Some(dir), .. }) => match path.file_name() {
                Some(name) => sys::pin_at(dir, name, &self.state),
                None => Err(io::Error::other("a directory without a name")),
            },
        };
        for note in self.state.take_notes() {
            notes.metadata(path, &note);
        }
        match found {
            Ok(Some((dir, st))) => {
                let entry = stored_name(path).is_some().then(|| ReadSourceEntry {
                    path: path.to_path_buf(),
                    node: node(path, &st, NodeType::Dir, notes),
                    open: None,
                });
                return (Some(dir), entry);
            }
            Ok(None) => notes.warn(
                WalkNoteKind::ParentSynthesised,
                Some(path),
                "a link or not a plain directory; the directories from here down to the root \
                 have made-up metadata",
            ),
            Err(e) => notes.warn(
                WalkNoteKind::ParentNotRead,
                Some(path),
                &format!("{e}; the directories from here down to the root have made-up metadata"),
            ),
        }
        (None, ReadSourceEntry::synthesised_directory(path))
    }
}

impl<R: Resolver> Iterator for ShadowWalk<R> {
    type Item = Item;

    fn next(&mut self) -> Option<Item> {
        loop {
            if let Some(entry) = self.ready.pop_front() {
                return Some(Ok(entry));
            }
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
                if let Some(item) = self.root(&root) {
                    return Some(item);
                }
            }
        }
    }
}

#[cfg(all(test, unix))]
#[path = "../tests/support/result.rs"]
mod test_result;

#[cfg(test)]
mod tests {
    use super::*;
    #[cfg(unix)]
    use crate::attributes::Unread;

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
    use super::test_result::ok;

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

    /// Reads the volumes named by the listed targets from the given directories.
    #[cfg(unix)]
    #[derive(Debug, Clone)]
    struct Volumes(Vec<(&'static str, PathBuf)>);

    #[cfg(unix)]
    impl Resolver for Volumes {
        fn root(&self, _: &Path) -> Option<PathBuf> {
            None
        }

        fn top(&self, _: &Path) -> Option<PathBuf> {
            None
        }

        fn mounted_volume(&self, target: &Path) -> Option<PathBuf> {
            self.0
                .iter()
                .find(|(name, _)| Path::new(name) == target)
                .map(|(_, read)| read.clone())
        }
    }

    /// `st` as the stat of a mount point.
    #[cfg(unix)]
    fn mount_point(st: &Stat, target: &str, is_volume_mount: bool, recall: bool) -> Stat {
        Stat {
            kind: Kind::MountPoint {
                target: target.into(),
                is_volume_mount,
                recall,
            },
            ..st.clone()
        }
    }

    /// A volume mount is crossed into the captured volume its target names and keeps its own
    /// path and metadata. A junction, a mount of another volume and one with a recall
    /// attribute stay links.
    #[cfg(unix)]
    #[test]
    fn volume_mounts_are_crossed_by_target_and_keep_their_original_paths() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let shadow = fixture.path().join("shadow");
        std::fs::create_dir(&shadow)?;
        std::fs::write(shadow.join("file"), b"shadow data")?;
        let not_dir = shadow.join("file");
        let folder = fixture.path().join("mount");
        std::fs::create_dir(&folder)?;
        let mut st = sys::stat(&folder, &sys::WalkState::default())?;
        st.win.file_attributes = Some(0x10 | crate::reparse::PROVIDER_STATE);
        st.win.creation_time = Some(123);
        st.win.security_descriptor = Some(vec![1, 2, 3]);
        st.xattrs.list = vec![crate::attributes::RawAttribute {
            name: b"mount-ea".to_vec(),
            flags: 0x80,
            value: vec![4, 5, 6],
        }];
        st.notes.push(MetadataNote::SaclDenied);
        let original = PathBuf::from("/original/mount");
        let resolver = Volumes(vec![("captured", shadow), ("not a directory", not_dir)]);

        // (target, volume mount, recall, crossed, warning)
        for (target, is_volume_mount, recall, crosses, note) in [
            ("captured", true, false, true, None),
            (
                "captured",
                true,
                true,
                false,
                Some("recall attribute; recorded as a link, target contents not read"),
            ),
            (
                "elsewhere",
                true,
                false,
                false,
                Some("recorded as a link; target contents not read"),
            ),
            ("captured", false, false, false, None),
        ] {
            let st = mount_point(&st, target, is_volume_mount, recall);
            let (source, notes) = recorded_source(resolver.clone())?;
            let mut walk = source.entries();
            let Some(Err(error)) = walk.visit_stat(original.clone(), &folder, None, true, &st)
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
            let entry = next_entry(walk.visit_stat(original.clone(), &folder, None, false, &st))?;
            assert_eq!(entry.path, original);
            // A link node has no descriptor, so it has no SACL to miss.
            assert_eq!(
                notes.of(WalkNoteKind::SaclDropped).len(),
                usize::from(crosses)
            );
            if crosses {
                assert_eq!(entry.node.node_type, NodeType::Dir);
                let mut directory_attrs = st.win.clone();
                directory_attrs.file_attributes = Some(0x10);
                let mut expected_attrs = directory_attrs.to_generic();
                _ = expected_attrs.insert(
                    EXTENDED_ATTRIBUTES.to_owned(),
                    serde_json::value::RawValue::from_string(
                        r#"{"attributes":[{"name":"bW91bnQtZWE=","flags":128}]}"#.to_owned(),
                    )?,
                );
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
                let child = next_entry(walk.next())?;
                assert_eq!(child.path, original.join("file"));
                let mut content = String::new();
                io::Read::read_to_string(&mut open_file(child.open)?, &mut content)?;
                assert_eq!(content, "shadow data");
            } else {
                assert_eq!(entry.node.node_type, NodeType::from_link(Path::new(target)));
                assert!(entry.node.meta.extended_attributes.is_empty());
                for key in [
                    EXTENDED_ATTRIBUTES,
                    CONTENT_NOT_CAPTURED,
                    crate::winattrs::SECURITY_DESCRIPTOR,
                ] {
                    assert!(!entry.node.generic_attributes.contains_key(key), "{key}");
                }
            }
            assert!(walk.next().is_none());
            let expected: Vec<_> = note
                .iter()
                .map(|detail| (Some(original.clone()), (*detail).to_owned()))
                .collect();
            assert_eq!(notes.of(WalkNoteKind::BlockedMount), expected);
        }

        let (source, _) = recorded_source(resolver)?;
        let st = mount_point(&st, "not a directory", true, false);
        assert!(matches!(
            source
                .entries()
                .visit_stat(original.clone(), &folder, None, false, &st),
            Some(Err(error)) if error.path == original
        ));
        Ok(())
    }

    /// A volume is entered once per branch, so a cycle ends with a warning that names where
    /// the branch entered it. Sibling mounts of one volume are all crossed.
    #[cfg(unix)]
    #[test]
    fn a_volume_is_entered_once_per_branch() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        // `c` is only a string prefix of `c1`, not the same volume.
        let [c, c1] = ["c", "c1"].map(|name| fixture.path().join(name));
        std::fs::create_dir_all(c.join("Data/Deep"))?;
        std::fs::create_dir(&c1)?;
        std::fs::write(c1.join("file"), b"")?;
        let st = sys::stat(&c1, &sys::WalkState::default())?;
        let (source, notes) = recorded_source(Volumes(vec![("C", c.clone()), ("V", c1.clone())]))?;
        let mut walk = source.entries();
        let to = |target| mount_point(&st, target, true, false);

        // The root is a folder of volume C, listed with one directory below it.
        let data = PathBuf::from("/orig/Data");
        let root = next_entry(walk.visit(data.clone(), &c.join("Data"), None, true))?;
        assert_eq!(root.path, data);
        let deep = next_entry(walk.next())?.path;
        assert_eq!(deep, data.join("Deep"));

        for name in ["m1", "m2"] {
            let mount = deep.join(name);
            let entry = next_entry(walk.visit_stat(mount.clone(), &c1, None, false, &to("V")))?;
            assert_eq!(entry.node.node_type, NodeType::Dir, "{name}");
            for target in ["C", "V"] {
                let back = mount.join(target);
                let entry =
                    next_entry(walk.visit_stat(back.clone(), &c1, None, false, &to(target)))?;
                assert_eq!(entry.node.node_type, NodeType::from_link(Path::new(target)));
            }
            assert_eq!(next_entry(walk.next())?.path, mount.join("file"));
            // Leave the mounted volume, as the walk does before the next sibling.
            _ = walk.stack.pop();
        }
        let skipped = |path: PathBuf, from: &Path| {
            let detail = format!(
                "recorded as a link; its volume is already being read from {}, and anything on it \
                 outside that folder is not read here",
                from.display()
            );
            (Some(path), detail)
        };
        let (m1, m2) = (deep.join("m1"), deep.join("m2"));
        assert_eq!(
            notes.of(WalkNoteKind::BlockedMount),
            [
                skipped(m1.join("C"), &data),
                skipped(m1.join("V"), &m1),
                skipped(m2.join("C"), &data),
                skipped(m2.join("V"), &m2),
            ]
        );
        assert!(walk.next().is_none());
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
        let st = sys::stat(&dir, &sys::WalkState::default())?;
        let (source, _) = recorded_source(crate::LiveResolver)?;
        let walk = source.entries();
        assert!(walk.list(&dir, &dir, None, Some(st.id), true).is_ok());
        // The original stays alive under another name, so its inode cannot be reused.
        std::fs::rename(&dir, fixture.path().join("aside"))?;
        std::fs::create_dir(&dir)?;
        let swapped = sys::stat(&dir, &sys::WalkState::default())?;
        assert_ne!(
            swapped.id, st.id,
            "the fixture must give the new directory a new id"
        );
        assert!(walk.list(&dir, &dir, None, Some(st.id), true).is_err());
        assert!(walk.list(&dir, &dir, None, None, true).is_ok());
        Ok(())
    }

    /// A problem of the whole walk is reported once, also when the entry that met it fails its
    /// stat or is left out.
    #[cfg(unix)]
    #[test]
    fn walk_problems_outlive_the_entry_that_met_them() -> anyhow::Result<()> {
        let fixture = hodd_test_fixture::TestDir::new()?;
        let big = fixture.path().join("big");
        std::fs::write(&big, b"123")?;
        let notes = Arc::new(Recorded::default());
        let rules = crate::ExcludeRules {
            larger_than: Some(2),
            ..crate::ExcludeRules::default()
        };
        let source = ShadowSource::new(
            Roots::none(),
            crate::LiveResolver,
            ExcludeSet::compile(&rules)?.0,
            Arc::clone(&notes) as Arc<dyn NoteSink>,
        );
        let mut walk = source.entries();
        walk.state.names.fail(u32::MAX);
        let missing = fixture.path().join("missing");
        assert!(matches!(
            walk.visit(missing.clone(), &missing, None, false),
            Some(Err(_))
        ));
        assert_eq!(notes.of(WalkNoteKind::OwnerNames).len(), 1);
        walk.state.names.fail(u32::MAX - 1);
        for _ in 0..2 {
            assert!(walk.visit(big.clone(), &big, None, false).is_none());
        }
        assert_eq!(notes.of(WalkNoteKind::OwnerNames).len(), 2);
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

        let mut st = sys::stat(&dir, &sys::WalkState::default())?;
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
        let mut st = sys::stat(&file, &sys::WalkState::default())?;
        st.kind = Kind::FilterFile(crate::reparse::IO_REPARSE_TAG_DEDUP);
        let entry =
            next_entry(walk.visit_stat(PathBuf::from("/original/file"), &file, None, false, &st))?;
        assert_eq!(entry.node.node_type, NodeType::File);
        assert_eq!(entry.node.meta.size, 12);
        assert!(entry.node.generic_attributes.is_empty());
        let mut content = String::new();
        io::Read::read_to_string(&mut open_file(entry.open)?, &mut content)?;
        assert_eq!(content, "file content");
        for (size, kind) in [
            (11, io::ErrorKind::InvalidData),
            (13, io::ErrorKind::UnexpectedEof),
        ] {
            st.size = size;
            let entry = next_entry(walk.visit_stat(
                PathBuf::from("/original/file"),
                &file,
                None,
                false,
                &st,
            ))?;
            let mut reader = open_file(entry.open)?;
            assert_eq!(io::Read::read(&mut reader, &mut [])?, 0);
            let Err(error) = io::Read::read_to_end(&mut reader, &mut Vec::new()) else {
                anyhow::bail!("accepted incorrect logical size {size}");
            };
            assert_eq!(error.kind(), kind);
        }

        let mut st = sys::stat(&file, &sys::WalkState::default())?;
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
            "directory recorded empty, all children skipped including local files (cloud placeholder, recall attribute set)"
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
        notes.metadata(path, &MetadataNote::Inheritance("DACL error".into()));
        notes.metadata(path, &MetadataNote::ExtendedAttributes("EA error".into()));
        notes.metadata(path, &MetadataNote::RecallUnchecked("query error".into()));
        notes.metadata(path, &MetadataNote::SaclDropped);

        for kind in [
            WalkNoteKind::SecurityDescriptorAndExtendedAttributes,
            WalkNoteKind::SecurityDescriptor,
            WalkNoteKind::InheritanceUnknown,
            WalkNoteKind::ExtendedAttributes,
            WalkNoteKind::RecallUnchecked,
        ] {
            assert!(!kind.log_only(), "{kind:?}");
            let of = recorded.of(kind);
            assert_eq!(of.len(), 1, "{kind:?}");
            assert_eq!(of[0].0.as_deref(), Some(path));
        }
        let sacl = recorded.of(WalkNoteKind::SaclDropped);
        assert_eq!(sacl.len(), 1);
        assert_eq!(sacl[0].0, None);

        // A missing owner name concerns every entry of that owner.
        notes.metadata(path, &MetadataNote::OwnerName("user id 7: EIO".into()));
        let names = recorded.of(WalkNoteKind::OwnerNames);
        assert_eq!(names.len(), 1);
        assert_eq!(names[0].0, None);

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
