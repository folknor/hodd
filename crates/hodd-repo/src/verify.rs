//! Feature-gated backup pipeline verification. Each archive is watched by its own
//! [`Probe`] (see `crate::observe`).
//!
//! Two questions are checked separately. Pipeline behaviour (first cause, cancellation, no
//! snapshot after a failure, thread joins, ordering, the open set of an incremental) is
//! checked against hodd-repo's own reader, which shares the serializer, node model, index
//! reader and crypto with the writer, so it cannot see restic-format drift. Restorability
//! is checked by stock restic: every snapshot a case publishes goes through `restic check
//! --read-data` and a `restic restore` of its exact id, compared with the fixture's
//! plaintext and its metadata on disk rather than with anything hodd-repo decoded. How
//! hodd captures metadata is not checked here: the fixture is not read by its walker.

mod fixture;
mod storage;

use std::{
    collections::{BTreeSet, HashMap},
    io::{self, Cursor, Read},
    panic::{AssertUnwindSafe, catch_unwind},
    path::{Path, PathBuf},
    sync::{
        Arc, Condvar, Mutex, PoisonError,
        atomic::{AtomicU64, Ordering},
    },
    thread::{self, ThreadId},
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;

use crate::blob::BlobId;
use crate::{
    BackupOptions, BlobType, ConfigOptions, Credentials, ErrorKind, FileType, Id, KeyOptions,
    OpenStatus, ReadBackend, ReadSource, ReadSourceEntry, ReadSourceError, ReadSourceOpen,
    Repository, RepositoryOptions, RusticError, SnapshotOptions,
    archiver::{tree::TreeType, tree_archiver::TreeItem},
    backend::decrypt::DecryptBackend,
    blob::packer::{Cancel, PACK_WRITER_QUEUE, PackSizer, Packer},
    commands::backup::prepare_archive,
    crypto::{aespoly1305::Key, hasher::hash},
    diagnostics::{Recorded, SourceStage},
    index::indexer::Indexer,
    observe::{Observer, Stage, Ticket},
    parallelism::Parallelism,
    repofile::{RepoConfig, snapshotfile::SnapshotFile},
};

use self::{
    fixture::Fixture,
    storage::{PackWrite, Store},
};

/// One verification case: the fault to inject, what to back up, and how the repository packs it.
#[derive(Clone, Copy, Debug)]
pub struct Case {
    name: &'static str,
    fault: Fault,
    input: Input,
    pack_kib: u64,
    /// The compression level, or the repository's default.
    compression: Option<i32>,
    extra: Extra,
}

#[derive(Clone, Copy, Debug)]
enum Input {
    /// This many small files.
    Files(usize),
    /// Files that the chunker splits, beside an empty one.
    Chunked,
}

/// What a case checks beyond its backup.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Extra {
    Nothing,
    /// The same input gives the same tree in a repository with other packing.
    SecondRepository,
    /// A second backup reads only the edited files.
    Incremental,
    /// Packers dropped before they are finalized, one of them with a failed write.
    DroppedPacker,
}

/// The cases of the verifier, in the order it runs them.
pub static CASES: &[Case] = &[
    Case {
        compression: None,
        extra: Extra::SecondRepository,
        ..Case::with_fault("same-input", Fault::None)
    },
    Case {
        input: Input::Chunked,
        pack_kib: 4096,
        compression: None,
        ..Case::with_fault("chunked-content", Fault::None)
    },
    // `widths()` gives three file readers, so a slow head always has a neighbour.
    Case::with_fault("slow-head", Fault::SlowHead),
    Case::with_fault("slow-writer", Fault::SlowWriter),
    Case::with_fault("pack-write-failure", Fault::PackWrite),
    Case {
        input: Input::Files(1),
        ..Case::with_fault("final-pack-write-failure", Fault::FinalWrite)
    },
    Case::with_fault("skippable-source-error", Fault::SkipSource),
    Case::with_fault("skippable-scan-error", Fault::SkipScan),
    Case::with_fault("source-contract-error", Fault::SourceContract),
    Case::with_fault("worker-panic", Fault::FilePanic),
    Case {
        input: Input::Files(1),
        ..Case::with_fault("pack-writer-panic", Fault::WriterPanic)
    },
    Case {
        extra: Extra::DroppedPacker,
        ..Case::with_fault("dropped-packer", Fault::None)
    },
    Case {
        input: Input::Files(2048),
        pack_kib: 4096,
        compression: None,
        extra: Extra::Incremental,
        ..Case::with_fault("incremental", Fault::None)
    },
];

impl Case {
    /// Uncompressed data and small packs, which reliably separate an in-walk write from the
    /// final flush.
    const fn with_fault(name: &'static str, fault: Fault) -> Self {
        Self {
            name,
            fault,
            input: Input::Files(128),
            pack_kib: 32,
            compression: Some(0),
            extra: Extra::Nothing,
        }
    }

    /// The name to select the case by.
    #[must_use]
    pub const fn name(&self) -> &'static str {
        self.name
    }

    /// The case called `name`.
    #[must_use]
    pub fn find(name: &str) -> Option<&'static Self> {
        CASES.iter().find(|case| case.name == name)
    }
}

/// Prefix for files that identify gates active when the case watchdog fires.
pub const ACTIVE_GATE_PREFIX: &str = ".hodd-verify-active-gate-";

const THREAD_EXIT_TIMEOUT: Duration = Duration::from_secs(5);
const SCAN_FAILURE: &str = "verifier source scan failure";
const READ_FAILURE: &str = "verifier source read failure";
const PACK_FAILURE: &str = "verifier injected pack write failure";
const FILE_PANIC: &str = "verifier injected file worker panic";
const WRITER_PANIC: &str = "verifier injected pack writer panic";

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum Fault {
    #[default]
    None,
    SlowHead,
    SlowWriter,
    PackWrite,
    FinalWrite,
    SkipSource,
    SkipScan,
    SourceContract,
    FilePanic,
    WriterPanic,
}

#[derive(Debug, PartialEq, Eq)]
enum Handoff {
    Enter(PathBuf),
    File(PathBuf),
    Leave,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
enum Event {
    WalkFinished,
    Cancelled,
    FilePanicInjected,
    SecondRead,
    HeadReleased,
    SlowWriterReleased,
}

#[derive(Debug, Default)]
struct State {
    handoffs: Vec<Handoff>,
    events: BTreeSet<Event>,
    data_writes_after_walk: Vec<bool>,
    pack_writes: Vec<PackWrite>,
    data_writer_submissions: usize,
    source_pulls: Vec<(ThreadId, Instant)>,
    stop_seen: HashMap<ThreadId, Instant>,
}

#[derive(Debug)]
pub(super) struct GateStatus {
    work: PathBuf,
    next_id: AtomicU64,
}

impl GateStatus {
    pub(super) fn new(work: &Path) -> Self {
        Self {
            work: work.to_path_buf(),
            next_id: AtomicU64::new(0),
        }
    }

    fn enter(&self, gate: &'static str) -> ActiveGate {
        let id = self.next_id.fetch_add(1, Ordering::Relaxed);
        let path = self.work.join(format!("{ACTIVE_GATE_PREFIX}{id}"));
        // Gate reporting must not change the pipeline behavior being verified.
        let _ = std::fs::write(&path, gate);
        ActiveGate(path)
    }
}

struct ActiveGate(PathBuf);

impl Drop for ActiveGate {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

#[derive(Debug, Default)]
struct Probe {
    state: Mutex<State>,
    changed: Condvar,
    gate_status: Option<Arc<GateStatus>>,
}

impl Probe {
    fn with_gate_status(gate_status: Arc<GateStatus>) -> Self {
        Self {
            gate_status: Some(gate_status),
            ..Self::default()
        }
    }

    fn update<T>(&self, update: impl FnOnce(&mut State) -> T) -> T {
        let result = update(&mut self.state.lock().unwrap_or_else(PoisonError::into_inner));
        self.changed.notify_all();
        result
    }

    fn mark(&self, event: Event) {
        _ = self.update(|state| state.events.insert(event));
    }

    fn saw(&self, event: Event) -> bool {
        self.update(|state| state.events.contains(&event))
    }

    // The case subprocess watchdog bounds gate waits. A separate short deadline here
    // would turn scheduler delays into source or backend errors.
    fn wait(&self, gate: &'static str, ready: impl Fn(&State) -> bool) {
        let _active_gate = self.gate_status.as_ref().map(|status| status.enter(gate));
        drop(
            self.changed
                .wait_while(
                    self.state.lock().unwrap_or_else(PoisonError::into_inner),
                    |state| !ready(state),
                )
                .unwrap_or_else(PoisonError::into_inner),
        );
    }
}

impl Observer for Probe {
    fn track(&self, stage: Stage, _: usize) -> Option<Box<dyn Ticket>> {
        if stage == Stage::DataWriter {
            self.update(|state| state.data_writer_submissions += 1);
        }
        None
    }

    fn cancel_observed(&self, at: Instant) {
        self.update(|state| {
            _ = state.stop_seen.entry(thread::current().id()).or_insert(at);
        });
    }

    fn tree_item(&self, item: &TreeItem) {
        let event = match item {
            TreeType::NewTree((path, ..)) => Handoff::Enter(path.clone()),
            TreeType::Other((dir, node, _)) => Handoff::File(dir.join(node.name())),
            TreeType::EndTree => Handoff::Leave,
        };
        self.update(|state| state.handoffs.push(event));
    }

    fn walk_finished(&self) {
        self.mark(Event::WalkFinished);
    }

    fn archive_returning(&self, stopped: bool) {
        if stopped {
            self.mark(Event::Cancelled);
        }
    }
}

/// A successful archive reported every entry it counted, under the file's own path.
/// Each skippable fault fails the first file with content. Fixture files never change
/// length while read.
fn check_diagnostics(
    source: &Source,
    snapshot: &SnapshotFile,
    diagnostics: &Recorded,
) -> Result<()> {
    let errors = diagnostics.source_errors();
    let counted = snapshot
        .summary
        .as_ref()
        .context("snapshot summary missing")?
        .error_count;
    ensure!(
        errors.len() as u64 == counted,
        "{} source errors reported, {counted} counted",
        errors.len()
    );
    let injected = match source.fault {
        Fault::SkipSource => Some((SourceStage::Archival, READ_FAILURE)),
        Fault::SkipScan => Some((SourceStage::Scan, SCAN_FAILURE)),
        _ => None,
    };
    if let Some((stage, text)) = injected {
        let first = source
            .entries
            .iter()
            .find(|entry| entry.content.is_some())
            .context("fixture has no file with content")?;
        ensure!(
            matches!(
                errors.as_slice(),
                [(path, actual, message)]
                    if *path == first.path && *actual == stage && message.contains(text)
            ),
            "skipped file reported as {errors:?}, expected {} at {stage}",
            first.path.display()
        );
    }
    ensure!(
        diagnostics.size_changes().is_empty(),
        "fixture files reported as changed while read: {:?}",
        diagnostics.size_changes()
    );
    Ok(())
}

fn record_secondary_failure(cancel: &Cancel) {
    cancel.fail(RusticError::new(
        ErrorKind::Internal,
        "verifier secondary failure",
    ));
}

struct Source {
    entries: Vec<fixture::Entry>,
    fault: Fault,
    opens: Arc<Mutex<BTreeSet<PathBuf>>>,
    probe: Arc<Probe>,
}

struct OpenReader {
    reader: Reader,
    path: PathBuf,
    opens: Arc<Mutex<BTreeSet<PathBuf>>>,
}

impl ReadSourceOpen for OpenReader {
    type Reader = Reader;

    fn open(self) -> crate::RusticResult<Reader> {
        _ = self
            .opens
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .insert(self.path);
        Ok(self.reader)
    }
}

struct Reader {
    cursor: Cursor<Bytes>,
    file: usize,
    fault: Fault,
    probe: Arc<Probe>,
    started: bool,
}

impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if !self.started {
            self.started = true;
            match (self.fault, self.file) {
                (Fault::SkipSource, 0) => {
                    return Err(io::Error::other(READ_FAILURE));
                }
                (Fault::FilePanic, 0) => {
                    self.probe.mark(Event::FilePanicInjected);
                    std::panic::panic_any(FILE_PANIC);
                }
                (Fault::SlowHead, 0) => {
                    self.probe
                        .wait("slow-head: waiting for the second reader", |state| {
                            state.events.contains(&Event::SecondRead)
                        });
                    self.probe.mark(Event::HeadReleased);
                }
                // Keep the walk incomplete until the first full pack has reached the writer.
                (Fault::PackWrite, 16) => {
                    self.probe.wait(
                        "pack-write-failure: waiting for the first in-walk pack write",
                        |state| !state.data_writes_after_walk.is_empty(),
                    );
                }
                _ => {}
            }
        }
        self.cursor.read(buffer)
    }
}

impl Drop for Reader {
    fn drop(&mut self) {
        if self.fault == Fault::SlowHead
            && self.file == 1
            && self.cursor.position() == self.cursor.get_ref().len() as u64
        {
            self.probe.mark(Event::SecondRead);
        }
    }
}

impl ReadSource for Source {
    type Open = OpenReader;
    type Iter =
        Box<dyn Iterator<Item = Result<ReadSourceEntry<OpenReader>, ReadSourceError>> + Send>;

    /// The fixture's one synthetic relative root.
    fn roots(&self) -> &[PathBuf] {
        static ROOTS: std::sync::LazyLock<[PathBuf; 1]> =
            std::sync::LazyLock::new(|| [PathBuf::from("source")]);
        &ROOTS[..]
    }

    fn entries(&self) -> Self::Iter {
        let (fault, opens, probe) = (self.fault, Arc::clone(&self.opens), Arc::clone(&self.probe));
        let mut file = 0;
        Box::new(self.entries.clone().into_iter().map(move |entry| {
            if fault == Fault::PackWrite {
                let pull = (thread::current().id(), Instant::now());
                probe.update(|state| state.source_pulls.push(pull));
            }
            if fault == Fault::SkipScan && file == 0 && entry.content.is_some() {
                file += 1;
                return Err(ReadSourceError {
                    path: entry.path,
                    error: RusticError::new(ErrorKind::InputOutput, SCAN_FAILURE),
                });
            }
            let path = entry.path;
            let open = entry.content.and_then(|bytes| {
                let number = file;
                file += 1;
                // A regular-file entry without an opener violates the walk contract.
                // Source I/O errors travel separately as skippable diagnostics.
                if fault == Fault::SourceContract && number == 0 {
                    return None;
                }
                Some(OpenReader {
                    path: path.clone(),
                    opens: Arc::clone(&opens),
                    reader: Reader {
                        cursor: Cursor::new(bytes),
                        file: number,
                        fault,
                        probe: Arc::clone(&probe),
                        started: false,
                    },
                })
            });
            Ok(ReadSourceEntry {
                path,
                node: entry.node,
                open,
            })
        }))
    }
}

#[derive(Debug, thiserror::Error)]
enum ArchiveFailure {
    #[error(transparent)]
    Returned(Box<RusticError>),
    #[error("backup panicked")]
    Panicked,
}

type ArchiveOutcome = std::result::Result<SnapshotFile, ArchiveFailure>;

/// Facts observed while the case ran, for the caller to report.
#[derive(Debug, Default)]
pub struct CaseResult {
    /// Additional facts collected during the case.
    pub observations: Vec<String>,
}

const PASSWORD: &str = "disposable pipeline verifier password";

struct Harness {
    /// The repository directory and its password file, for stock restic.
    path: PathBuf,
    password_file: PathBuf,
    store: Arc<Store>,
    config: RepoConfig,
    backend: DecryptBackend<Key>,
    credentials: Credentials,
}

impl Harness {
    fn new(path: &Path, pack_kib: u64, compression: Option<i32>) -> Result<Self> {
        let store = Arc::new(Store::new(path)?);
        let password_file = path.with_extension("password");
        std::fs::write(&password_file, PASSWORD)?;
        let repo = Repository::new(&RepositoryOptions::default(), store.clone()).init(
            PASSWORD,
            &KeyOptions::default(),
            &ConfigOptions {
                set_compression: compression,
                set_datapack_size: Some(crate::ByteSize::kib(pack_kib)),
                set_datapack_growfactor: Some(0),
                ..ConfigOptions::default()
            },
        )?;
        Ok(Self {
            path: path.to_path_buf(),
            password_file,
            store,
            config: *repo.config(),
            backend: repo.dbe().clone(),
            credentials: Credentials::Masterkey(repo.master_key()),
        })
    }

    fn reopen(&self) -> Result<Repository<OpenStatus>> {
        Ok(
            Repository::new(&RepositoryOptions::default(), self.store.clone())
                .open(&self.credentials)?,
        )
    }

    fn archive(
        &self,
        source: &Source,
        parent: Option<&SnapshotFile>,
    ) -> Result<(ArchiveOutcome, Vec<String>)> {
        let repo = self.reopen()?.to_indexed_ids()?;
        let snapshot = SnapshotOptions::default().to_snapshot()?;
        self.store.arm(source.fault, Arc::clone(&source.probe));
        let observer: Arc<dyn Observer> = source.probe.clone();
        let diagnostics = Recorded::default();
        let outcome = catch_unwind(AssertUnwindSafe(|| {
            prepare_archive(
                &repo,
                &BackupOptions::default(),
                parent,
                Some(observer),
                widths(),
            )?
            .run(source, snapshot, &diagnostics)
            .0
        }));
        // Disarm before inspecting the outcome, so no path leaves the store armed.
        self.store.disarm();
        match outcome {
            Ok(Ok(snapshot)) => {
                check_diagnostics(source, &snapshot, &diagnostics)?;
                Ok((Ok(snapshot), Vec::new()))
            }
            Ok(Err(err)) => Ok((Err(ArchiveFailure::Returned(err)), Vec::new())),
            Err(payload) if source.fault == Fault::WriterPanic => {
                ensure!(
                    payload.downcast_ref::<&str>() == Some(&WRITER_PANIC),
                    "unexpected worker panic payload"
                );
                Ok((
                    Err(ArchiveFailure::Panicked),
                    vec!["  pack writer panic propagated to the backup caller".into()],
                ))
            }
            Err(payload) if source.fault == Fault::FilePanic => {
                ensure!(
                    source.probe.saw(Event::FilePanicInjected),
                    "file worker panic was not injected"
                );
                ensure!(
                    payload.downcast_ref::<&str>() == Some(&FILE_PANIC),
                    "unexpected file worker panic payload"
                );
                Ok((
                    Err(ArchiveFailure::Panicked),
                    vec![format!(
                        "  file worker panic propagated to the backup caller: {FILE_PANIC}"
                    )],
                ))
            }
            Err(payload) => std::panic::resume_unwind(payload),
        }
    }

    fn no_snapshot(&self) -> Result<()> {
        ensure!(
            self.store.list_with_size(FileType::Snapshot)?.is_empty(),
            "failed backup published a snapshot"
        );
        Ok(())
    }

    fn check_packs(&self, probe: &Probe, before: BTreeSet<Id>, fault: Fault) -> Result<()> {
        let expected = probe.update(|state| -> Result<_> {
            let writes = &state.pack_writes;
            let valid = match fault {
                Fault::PackWrite | Fault::FinalWrite | Fault::WriterPanic => {
                    matches!(writes.as_slice(), [write] if write.kind == BlobType::Data && !write.published)
                }
                Fault::FilePanic => {
                    // The panicking head holds its slot. At most the other two readers
                    // can contribute one 16 KiB file each, enough for one full data
                    // pack. Ordered handoff prevents them from completing a tree.
                    writes.is_empty()
                        || matches!(writes.as_slice(), [write] if write.kind == BlobType::Data && write.published)
                }
                Fault::SlowWriter => {
                    !writes.is_empty() && writes.iter().all(|write| write.published)
                }
                _ => writes.is_empty(),
            };
            ensure!(
                valid,
                "unexpected pack write attempts after {fault:?}: {writes:?}"
            );
            let mut expected = before;
            expected.extend(
                writes
                    .iter()
                    .filter(|write| write.published)
                    .map(|write| write.id),
            );
            Ok(expected)
        })?;
        let actual = self.pack_inventory()?;
        ensure!(
            actual == expected,
            "unexpected pack inventory after {fault:?}: expected {expected:?}, found {actual:?}"
        );
        Ok(())
    }

    fn pack_inventory(&self) -> Result<BTreeSet<Id>> {
        Ok(self
            .store
            .list_with_size(FileType::Pack)?
            .into_iter()
            .map(|(id, _)| id)
            .collect())
    }

    fn drop_packer(&self, files: &[Bytes], fail: bool, gate_status: Arc<GateStatus>) -> Result<()> {
        let before = self.pack_inventory()?;
        let cancel = Cancel::default();
        let indexer = Indexer::new(self.backend.clone()).into_shared();
        // A startup refusal ends the case here instead of leaving the wait below with no
        // writer to observe.
        let packer = Packer::try_new(
            self.backend.clone(),
            BlobType::Data,
            indexer,
            PackSizer::new(self.config.packs(BlobType::Data), 0),
            cancel.clone(),
            widths().compressors(BlobType::Data),
        )?;
        let probe = Arc::new(Probe::with_gate_status(gate_status));
        let fault = if fail { Fault::PackWrite } else { Fault::None };
        self.store.arm(fault, Arc::clone(&probe));
        for bytes in files {
            let id = BlobId::from(hash(bytes));
            if packer.add(bytes.clone(), id).is_err() {
                ensure!(fail, "packer rejected fixture blob");
                break;
            }
        }
        if fail {
            probe.wait(
                "dropped-packer: waiting for the injected pack write",
                |state| !state.data_writes_after_walk.is_empty(),
            );
        }
        drop(packer);
        self.store.disarm();
        self.check_packs(&probe, before, fault)?;
        if fail {
            ensure!(cancel.is_set(), "dropped packer lost the write failure");
            record_secondary_failure(&cancel);
            let cause = cancel
                .take_cause()
                .context("dropped packer lost the first cause")?;
            ensure!(
                cause.kind() == ErrorKind::Backend && cause.to_string().contains(PACK_FAILURE),
                "unexpected drop cause: {cause}"
            );
        } else {
            ensure!(
                !cancel.is_set() && cancel.take_cause().is_none(),
                "clean drop recorded a fatal error"
            );
        }
        self.no_snapshot()
    }
}

/// The stage widths every case runs at: a four-core host's, whatever this machine has,
/// so a case behaves the same on every host and `slow-head` has more than one reader.
fn widths() -> Parallelism {
    Parallelism::for_cores(4)
}

/// Run one verification case with scratch files under `work`.
///
/// Call in a subprocess under a watchdog. Gates wait for pipeline progress and
/// can stay blocked if the behaviour they exercise regresses.
///
/// # Errors
///
/// Returns an error if setup fails or the observed result violates the case.
///
/// # Returns
///
/// Observations collected while the case ran.
pub fn run_case(case: &Case, work: &Path) -> Result<CaseResult> {
    let gate_status = Arc::new(GateStatus::new(work));
    let baseline = threads()?;
    let fault = case.fault;
    let fixture = match case.input {
        Input::Files(count) => Fixture::prepare(work, count)?,
        Input::Chunked => Fixture::prepare_chunked(work)?,
    };
    let harness = Harness::new(&work.join("repo"), case.pack_kib, case.compression)?;
    if case.extra == Extra::DroppedPacker {
        let files = fixture.first_payloads(16)?;
        harness.drop_packer(&files[..1], false, Arc::clone(&gate_status))?;
        check_threads(&baseline)?;
        harness.drop_packer(&files, true, Arc::clone(&gate_status))?;
        check_threads(&baseline)?;
    }
    let source = fixture.source(fault, Some(Arc::clone(&gate_status)));
    let before = harness.pack_inventory()?;
    let (outcome, observations) = harness.archive(&source, None)?;
    check_threads(&baseline)?;
    check_gates(&source.probe, fault)?;
    match outcome {
        Err(failure) => {
            check_failure(fault, &source, &failure)?;
            harness.no_snapshot()?;
            harness.check_packs(&source.probe, before, fault)?;
            _ = back_up_clean(&fixture, &harness, &BTreeSet::new())?;
        }
        Ok(snapshot) => {
            if fault == Fault::SlowWriter {
                harness.check_packs(&source.probe, before, fault)?;
            }
            check_success(case, &source, &fixture, &harness, &snapshot, work)?;
        }
    }
    check_threads(&baseline)?;
    Ok(CaseResult { observations })
}

fn check_gates(probe: &Probe, fault: Fault) -> Result<()> {
    probe.update(|state| -> Result<()> {
        match fault {
            Fault::PackWrite => ensure!(
                state.data_writes_after_walk == [false],
                "failure did not occur on the first in-walk pack write: {:?}",
                state.data_writes_after_walk
            ),
            Fault::FinalWrite | Fault::WriterPanic => ensure!(
                state.data_writes_after_walk == [true],
                "fault did not occur on the final pack write: {:?}",
                state.data_writes_after_walk
            ),
            Fault::SlowHead => ensure!(
                state.events.contains(&Event::HeadReleased),
                "slow-head gate was not reached"
            ),
            Fault::SlowWriter => ensure!(
                state.events.contains(&Event::SlowWriterReleased)
                    && state.data_writes_after_walk.first() == Some(&false)
                    && state.data_writer_submissions == state.data_writes_after_walk.len(),
                "slow writer did not reach its queue gate or drain every submitted pack"
            ),
            _ => {}
        }
        Ok(())
    })
}

fn check_failure(fault: Fault, source: &Source, failure: &ArchiveFailure) -> Result<()> {
    let expected_error = match fault {
        Fault::PackWrite | Fault::FinalWrite => Some((ErrorKind::Backend, PACK_FAILURE)),
        Fault::SourceContract => Some((ErrorKind::Internal, "did not provide a reader")),
        _ => None,
    };
    if let Some((kind, text)) = expected_error {
        let ArchiveFailure::Returned(err) = failure else {
            anyhow::bail!("archive panicked instead of returning {text}");
        };
        ensure!(
            source.probe.saw(Event::Cancelled),
            "fatal backup did not set Cancel"
        );
        ensure!(
            err.kind() == kind && err.to_string().contains(text),
            "unexpected backup error: {err}"
        );
        if fault == Fault::PackWrite {
            source.probe.update(|state| -> Result<()> {
                let first_stop = state
                    .stop_seen
                    .values()
                    .min()
                    .context("stop was never observed")?;
                let mut raced = 0;
                for (thread, pull) in &state.source_pulls {
                    ensure!(
                        state.stop_seen.get(thread).is_none_or(|stop| pull <= stop),
                        "a source reader pulled another entry after observing the stop"
                    );
                    raced += usize::from(pull > first_stop);
                }
                // One thread pulls the source. It can be between its stop check and
                // next() when another thread sees the stop.
                ensure!(
                    raced <= 1,
                    "source pulled {raced} entries after the stop was observed"
                );
                Ok(())
            })?;
        }
    } else {
        ensure!(
            matches!(fault, Fault::FilePanic | Fault::WriterPanic)
                && matches!(failure, ArchiveFailure::Panicked),
            "unexpected archive failure: {failure}"
        );
    }
    Ok(())
}

fn check_success(
    case: &Case,
    source: &Source,
    fixture: &Fixture,
    harness: &Harness,
    snapshot: &SnapshotFile,
    work: &Path,
) -> Result<()> {
    let fault = case.fault;
    ensure!(
        matches!(
            fault,
            Fault::None | Fault::SlowHead | Fault::SlowWriter | Fault::SkipSource | Fault::SkipScan
        ),
        "archive unexpectedly succeeded after {fault:?}"
    );
    ensure!(
        !source.probe.saw(Event::Cancelled),
        "successful backup set Cancel"
    );
    let skipped = matches!(fault, Fault::SkipSource | Fault::SkipScan);
    let summary = snapshot
        .summary
        .as_ref()
        .context("snapshot summary missing")?;
    ensure!(
        summary.error_count == u64::from(skipped),
        "unexpected source error count"
    );
    fixture.verify(harness, snapshot, skipped, &BTreeSet::new())?;
    if matches!(fault, Fault::SlowHead | Fault::SlowWriter) {
        source
            .probe
            .update(|state| fixture.check_order(&state.handoffs))?;
    }
    match case.extra {
        Extra::SecondRepository => {
            let second = Harness::new(&work.join("second-repo"), 128, Some(0))?;
            let repeat = back_up_clean(fixture, &second, &BTreeSet::new())?;
            let repeat_summary = repeat.summary.as_ref().context("repeat summary missing")?;
            ensure!(
                summary.data_added_files_packed < repeat_summary.data_added_files_packed,
                "compressed run did not store fewer packed file bytes"
            );
            ensure!(
                repeat.tree == snapshot.tree,
                "same fixture produced a different root"
            );
        }
        Extra::Incremental => fixture.check_incremental(harness, snapshot, work)?,
        // The dropped packers are checked before the backup.
        Extra::Nothing | Extra::DroppedPacker => {}
    }
    if skipped {
        let (_, locations) = storage::read_index(&harness.backend)?;
        _ = back_up_clean(fixture, harness, &locations.into_keys().collect())?;
    }
    Ok(())
}

fn back_up_clean(
    fixture: &Fixture,
    harness: &Harness,
    previous: &storage::Blobs,
) -> Result<SnapshotFile> {
    let (outcome, _) = harness.archive(&fixture.source(Fault::None, None), None)?;
    let snapshot = outcome?;
    fixture.verify(harness, &snapshot, false, previous)?;
    Ok(snapshot)
}

fn threads() -> Result<BTreeSet<std::ffi::OsString>> {
    #[cfg(target_os = "linux")]
    {
        Ok(std::fs::read_dir("/proc/self/task")?
            .map(|entry| entry.map(|entry| entry.file_name()))
            .collect::<io::Result<_>>()?)
    }
    #[cfg(not(target_os = "linux"))]
    anyhow::bail!("the pipeline verifier needs Linux procfs to check live threads")
}

fn check_threads(baseline: &BTreeSet<std::ffi::OsString>) -> Result<()> {
    let deadline = Instant::now() + THREAD_EXIT_TIMEOUT;
    loop {
        let current = threads()?;
        if current.is_subset(baseline) {
            return Ok(());
        }
        ensure!(
            Instant::now() < deadline,
            "pipeline left live threads: {:?}",
            current.difference(baseline)
        );
        thread::sleep(Duration::from_millis(10));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn each_case_is_found_by_its_name() {
        for case in CASES {
            let found = Case::find(case.name()).map(std::ptr::from_ref);
            assert_eq!(found, Some(std::ptr::from_ref(case)), "{}", case.name());
        }
        assert!(Case::find("no-such-case").is_none());
    }
}
