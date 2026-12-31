use std::{
    collections::HashSet,
    ffi::OsString,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc, Mutex, PoisonError,
        atomic::{AtomicBool, AtomicU64, Ordering::Relaxed},
    },
    thread,
    time::{Duration, Instant},
};

use anyhow::{Context, Result, ensure};
use bytes::Bytes;
use serde::Deserialize;
use serde_json::{Value, json};

use super::edges::Edges;
use crate::{
    BackendFile, BlobType, BytesList, ErrorKind, FileType, Id, ReadBackend, ReadSource,
    ReadSourceEntry, ReadSourceError, RusticError, RusticResult, SnapshotOptions, WriteBackend,
    archiver::{Archiver, parent::Parent},
    backend::{
        decrypt::DecryptBackend,
        node::{Metadata, Node, NodeType},
    },
    blob::packer::{PACK_WRITER_QUEUE, PackSizer},
    crypto::aespoly1305::Key,
    index::{GlobalIndex, binarysorted::IndexCollector},
    observe::{Observer, SourceWork, Stage, Ticket},
    parallelism::{
        Parallelism,
        budget::{
            FILE_WINDOW_BYTES, FILE_WINDOW_ITEMS, MAX_PENDING_INDEX_BLOBS, MAX_SKIPPED_TREE_BYTES,
            PackerPayload,
        },
    },
    repofile::{ConfigFile, RepoConfig, configfile::Chunker},
    units::MIB_U32,
};

const INJECTED_FAILURE: &str = "benchmark pack write interruption";
pub(super) const GATE_TIMEOUT: Duration = Duration::from_secs(10);
/// Longer files repeat the template.
const MAX_TEMPLATE: usize = 8 * 1024 * 1024;
const DEFAULT_TREE_PACK: u32 = 4 * 1024;
const LEAVES_PER_GROUP: usize = 16;

/// The most cycles a run may ask for.
pub const MAX_CYCLES: usize = 64;

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Fixture {
    /// The name of the workload, only reported.
    recipe: String,
    /// Whether each file is in a directory of its own, for repeated tree pack writes.
    nested: bool,
    /// How many of the first files of a nested fixture are in the root instead.
    #[serde(default)]
    loose: usize,
    sizes: Vec<usize>,
    cycles: usize,
    gate_ms: u64,
    /// Cut files into chunks of this size instead of by content.
    fixed_chunk_bytes: Option<usize>,
    /// The data pack target, 1 MiB unless given.
    data_pack_bytes: Option<u32>,
    /// The tree pack target of a nested fixture, 4 KiB unless given.
    tree_pack_bytes: Option<u32>,
}

/// What the synthetic source and sink do to the pipeline.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Scenario {
    /// Nothing is delayed.
    Steady,
    /// The first file is late.
    SlowHead,
    /// Each data pack write is late.
    SlowSink,
    /// The first data pack write fails while the writer queue is full.
    Cancel,
    /// A data pack write and then a tree pack write each wait until all behind them is full.
    Stalled,
    /// The source is archived a second time over the index of the first, so that every tree
    /// is skipped. Only the second archive is measured.
    Unchanged,
}

impl Scenario {
    /// Every scenario.
    pub const ALL: [Self; 6] = [
        Self::Steady,
        Self::SlowHead,
        Self::SlowSink,
        Self::Cancel,
        Self::Stalled,
        Self::Unchanged,
    ];

    /// The name on the command line and in the report.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Steady => "steady",
            Self::SlowHead => "slow-head",
            Self::SlowSink => "slow-sink",
            Self::Cancel => "cancel",
            Self::Stalled => "stalled",
            Self::Unchanged => "unchanged",
        }
    }
}

impl FromStr for Scenario {
    type Err = anyhow::Error;

    fn from_str(value: &str) -> Result<Self> {
        let names = Self::ALL.map(Self::name).join(", ");
        Self::ALL
            .into_iter()
            .find(|scenario| scenario.name() == value)
            .with_context(|| format!("unknown scenario {value}, expected one of {names}"))
    }
}

struct Source {
    backing: Bytes,
    sizes: Vec<usize>,
    files: usize,
    nested: bool,
    loose: usize,
    head_delay: Duration,
}

struct Reader {
    backing: Bytes,
    file: u64,
    offset: usize,
    length: usize,
    delay: Duration,
}

impl Read for Reader {
    fn read(&mut self, buffer: &mut [u8]) -> io::Result<usize> {
        if !self.delay.is_zero() {
            thread::sleep(std::mem::take(&mut self.delay));
        }
        let at = self.offset % self.backing.len();
        let count = buffer
            .len()
            .min(self.length - self.offset)
            .min(self.backing.len() - at);
        let end = self.offset + count;
        buffer[..count].copy_from_slice(&self.backing[at..at + count]);
        // Write the file number into the first eight bytes of each 4 KiB page, with the
        // repetition of the template in the upper half. Files share the prepared entropy
        // template but their chunks remain distinct.
        let id = (self.file | ((self.offset / self.backing.len()) as u64) << 32).to_le_bytes();
        let mut page = self.offset / 4096 * 4096;
        while page < end {
            let start = self.offset.max(page);
            let stop = end.min(page + id.len());
            if start < stop {
                buffer[start - self.offset..stop - self.offset]
                    .copy_from_slice(&id[start - page..stop - page]);
            }
            page += 4096;
        }
        self.offset = end;
        Ok(count)
    }
}

/// The bench source's one root, for its entries and the snapshot's paths.
static ROOT: std::sync::LazyLock<[PathBuf; 1]> = std::sync::LazyLock::new(|| {
    [PathBuf::from(if cfg!(windows) {
        r"C:\bench"
    } else {
        "/bench"
    })]
});

impl ReadSource for Source {
    type Open = Reader;
    type Iter = Box<dyn Iterator<Item = Result<ReadSourceEntry<Reader>, ReadSourceError>> + Send>;

    fn roots(&self) -> &[PathBuf] {
        &ROOT[..]
    }

    fn entries(&self) -> Self::Iter {
        let backing = self.backing.clone();
        let sizes = self.sizes.clone();
        let head_delay = self.head_delay;
        let (nested, loose) = (self.nested, self.loose);
        let root = ReadSourceEntry::synthesised_directories(&ROOT[0]);
        let files = (0..self.files).flat_map(move |i| {
            let name = OsString::from(format!("f{i:06}"));
            let length = sizes[i % sizes.len()];
            let mut path = ROOT[0].clone();
            let mut entries = Vec::new();
            if let Some(leaf) = i.checked_sub(loose).filter(|_| nested) {
                path.push(format!("g{:04}", leaf / LEAVES_PER_GROUP));
                if leaf % LEAVES_PER_GROUP == 0 {
                    entries.extend(ReadSourceEntry::synthesised_directory(&path));
                }
                path.push(format!("d{:02}", leaf % LEAVES_PER_GROUP));
                entries.extend(ReadSourceEntry::synthesised_directory(&path));
            }
            path.push(&name);
            entries.push(ReadSourceEntry {
                path,
                node: Node::new_node(
                    &name,
                    NodeType::File,
                    Metadata {
                        size: length as u64,
                        ..Metadata::default()
                    },
                ),
                open: Some(Reader {
                    backing: backing.clone(),
                    file: i as u64,
                    offset: 0,
                    length,
                    delay: if i == 0 { head_delay } else { Duration::ZERO },
                }),
            });
            entries
        });
        Box::new(root.into_iter().chain(files).map(Ok))
    }
}

#[derive(Debug, Default)]
struct Writes {
    calls: AtomicU64,
    bytes: AtomicU64,
}

impl Writes {
    fn add(&self, bytes: usize) {
        _ = self.calls.fetch_add(1, Relaxed);
        _ = self.bytes.fetch_add(bytes as u64, Relaxed);
    }

    fn report(&self) -> Value {
        json!({"calls": self.calls.load(Relaxed), "bytes": self.bytes.load(Relaxed)})
    }
}

#[derive(Debug)]
struct Sink {
    edges: Edges,
    scenario: Scenario,
    delay: Duration,
    first_data_write: AtomicBool,
    cancel_gate_reached: AtomicBool,
    workers: Parallelism,
    /// What each packer held when its writer was stalled, data before trees.
    stalls: Mutex<Vec<Value>>,
    /// The index files, for a second archive to load.
    saved_indexes: Mutex<Vec<(Id, Bytes)>>,
    data_packs: Writes,
    tree_packs: Writes,
    indexes: Writes,
    snapshots: Writes,
}

impl Sink {
    fn new(edges: Edges, scenario: Scenario, delay: Duration, workers: Parallelism) -> Self {
        Self {
            edges,
            scenario,
            delay,
            first_data_write: AtomicBool::new(true),
            cancel_gate_reached: AtomicBool::new(false),
            workers,
            stalls: Mutex::default(),
            saved_indexes: Mutex::default(),
            data_packs: Writes::default(),
            tree_packs: Writes::default(),
            indexes: Writes::default(),
            snapshots: Writes::default(),
        }
    }

    /// Holds the first data pack write, and then the next tree pack write, until the packer
    /// is full. The tree writer waits its turn: stuck trees keep the readers from filling
    /// the data packer.
    fn stall(&self, tpe: BlobType) -> RusticResult<()> {
        if self.scenario != Scenario::Stalled {
            return Ok(());
        }
        let turn = match tpe {
            BlobType::Data => 0,
            BlobType::Tree => 1,
        };
        let stalls = || self.stalls.lock().unwrap_or_else(PoisonError::into_inner);
        if stalls().len() != turn {
            return Ok(());
        }
        let writer = match tpe {
            BlobType::Data => Stage::DataWriter,
            BlobType::Tree => Stage::TreeWriter,
        };
        let packer = packer_payload(tpe, self.workers);
        let (full, held) = self.edges.fill(packer_stage(tpe), writer, &packer);
        if !full {
            return Err(RusticError::new(
                ErrorKind::Backend,
                "The stalled {packer} packer does not hold what the budget counts: {held}",
            )
            .attach_context("packer", format!("{tpe:?}"))
            .attach_context("held", held.to_string()));
        }
        stalls().push(held);
        Ok(())
    }

    fn write(&self, file: BackendFile, bytes: usize) -> RusticResult<()> {
        if let BackendFile::Pack(tpe) = file {
            self.stall(tpe)?;
        }
        match file {
            BackendFile::Pack(BlobType::Data) => {
                if self.scenario == Scenario::SlowSink {
                    thread::sleep(self.delay);
                }
                if self.scenario == Scenario::Cancel && self.first_data_write.swap(false, Relaxed) {
                    // Wait until the queue is full and the sender is blocked or about to block.
                    if !self.edges.writer_backlogged(GATE_TIMEOUT) {
                        return Err(RusticError::new(
                            ErrorKind::Backend,
                            "benchmark gate timed out",
                        ));
                    }
                    self.cancel_gate_reached.store(true, Relaxed);
                    self.edges.request_stop();
                    return Err(RusticError::new(ErrorKind::Backend, INJECTED_FAILURE));
                }
                self.data_packs.add(bytes);
            }
            BackendFile::Pack(BlobType::Tree) => self.tree_packs.add(bytes),
            BackendFile::Index => self.indexes.add(bytes),
            BackendFile::Snapshot => self.snapshots.add(bytes),
            _ => {}
        }
        Ok(())
    }
}

const fn packer_stage(tpe: BlobType) -> Stage {
    match tpe {
        BlobType::Data => Stage::Data,
        BlobType::Tree => Stage::Trees,
    }
}

/// The threads of a packer, without the sizes of its blobs.
fn packer_payload(tpe: BlobType, workers: Parallelism) -> PackerPayload {
    PackerPayload {
        producers: match tpe {
            BlobType::Data => workers.file_readers.get(),
            BlobType::Tree => 1,
        },
        compressors: workers.compressors(tpe).get(),
        raw: 0,
        stored: 0,
        pack_target: 0,
    }
}

/// The benchmark's observer: the stage measurements and the source counters of one run.
struct Observed {
    edges: Edges,
    source: SourceWork,
}

impl Observed {
    fn new(edges: Edges) -> Self {
        Self {
            edges,
            source: SourceWork::default(),
        }
    }
}

impl Observer for Observed {
    fn track(&self, stage: Stage, bytes: usize) -> Option<Box<dyn Ticket>> {
        self.edges.track(stage, bytes)
    }

    fn cancel_recorded(&self, at: Instant) {
        self.edges.cancel_recorded(at);
    }

    fn cancel_observed(&self, at: Instant) {
        self.edges.cancel_observed(at);
    }

    fn joined(&self, stage: Stage) {
        self.edges.joined(stage);
    }

    fn trees_retained(&self, bytes: usize) {
        self.edges.trees_retained(bytes);
    }

    fn index_pending(&self, blobs: usize) {
        self.edges.index_pending(blobs);
    }

    fn file_opened(&self) {
        self.source.file_opened();
    }

    fn chunk_read(&self, bytes: u64) {
        self.source.chunk_read(bytes);
    }
}

fn unexpected_read<T>() -> RusticResult<T> {
    Err(RusticError::new(
        ErrorKind::Backend,
        "benchmark sink stores no payloads",
    ))
}

impl ReadBackend for Sink {
    fn location(&self) -> String {
        "benchmark counting sink".to_owned()
    }

    fn list_with_size(&self, file: FileType) -> RusticResult<Vec<(Id, u32)>> {
        if file != FileType::Index {
            return Ok(Vec::new());
        }
        let saved = self
            .saved_indexes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        Ok(saved
            .iter()
            .map(|(id, bytes)| (*id, u32::try_from(bytes.len()).unwrap_or(u32::MAX)))
            .collect())
    }

    fn read_full_at_most(&self, file: FileType, id: &Id, _limit: u32) -> RusticResult<Bytes> {
        let saved = self
            .saved_indexes
            .lock()
            .unwrap_or_else(PoisonError::into_inner);
        match saved.iter().find(|(saved, _)| saved == id) {
            Some((_, bytes)) if file == FileType::Index => Ok(bytes.clone()),
            _ => unexpected_read(),
        }
    }

    fn read_partial(
        &self,
        _file: FileType,
        _id: &Id,
        _offset: u32,
        _length: u32,
    ) -> RusticResult<Bytes> {
        unexpected_read()
    }
}

impl WriteBackend for Sink {
    fn create(&self) -> RusticResult<()> {
        Ok(())
    }

    fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()> {
        self.write(file, content.size())?;
        if self.scenario == Scenario::Unchanged && file == BackendFile::Index {
            self.saved_indexes
                .lock()
                .unwrap_or_else(PoisonError::into_inner)
                .push((*id, content.slice().concat().into()));
        }
        Ok(())
    }

    fn write_new(&self, file: FileType, _id: &Id, content: Bytes) -> RusticResult<()> {
        self.write(file.into(), content.len())
    }

    fn remove(&self, _file: FileType, _id: &Id) -> RusticResult<()> {
        unexpected_read()
    }
}

fn prepare_template(sizes: &[usize]) -> Result<Bytes> {
    let largest = sizes.iter().copied().max().context("missing file sizes")?;
    let largest = largest.min(MAX_TEMPLATE);
    let mut state = 0x4321_e07b_9d13_21a5_u64;
    let mut template = Vec::with_capacity(largest);
    while template.len() < largest {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        template.extend_from_slice(&state.to_le_bytes());
    }
    template.truncate(largest);

    Ok(template.into())
}

/// Runs the archive and takes its end instant; the bench sources neither fail an entry
/// nor change a file's length, so any per-entry diagnostic is an error.
fn archive_clean<BE: crate::backend::decrypt::DecryptFullBackend>(
    archive: Archiver<'_, BE, GlobalIndex>,
    source: &Source,
) -> Result<(RusticResult<crate::repofile::SnapshotFile>, Instant)> {
    let diagnostics = crate::diagnostics::Recorded::default();
    let outcome = archive.archive(source, &diagnostics);
    let end = Instant::now();
    ensure!(
        diagnostics.source_errors().is_empty() && diagnostics.size_changes().is_empty(),
        "benchmark archive reported per-entry diagnostics"
    );
    Ok((outcome, end))
}

fn repository_config(fixture: &Fixture) -> Result<RepoConfig> {
    // Freeze the Rabin polynomial so the input has the same chunk boundaries in each run.
    let mut config = ConfigFile::new(
        crate::repofile::configfile::INIT_VERSION,
        Id::default().into(),
        0x003D_A335_8B4D_C173,
    );
    config.datapack_size = Some(fixture.data_pack_bytes.unwrap_or(MIB_U32));
    config.datapack_growfactor = Some(0);
    config.datapack_size_limit = config.datapack_size;
    // Small fixed tree packs keep writes active throughout the nested walk.
    if fixture.nested {
        config.treepack_size = Some(fixture.tree_pack_bytes.unwrap_or(DEFAULT_TREE_PACK));
        config.treepack_growfactor = Some(0);
        config.treepack_size_limit = config.treepack_size;
    }
    if fixture.fixed_chunk_bytes.is_some() {
        config.chunker = Some(Chunker::FixedSize);
        config.chunk_size = fixture.fixed_chunk_bytes;
    }
    Ok(RepoConfig::parse(&config)?)
}

fn validate_fixture(fixture: &Fixture, cycles: usize) -> Result<()> {
    ensure!(
        (1..=MAX_CYCLES).contains(&cycles),
        "cycles must be between 1 and {MAX_CYCLES}"
    );
    ensure!(
        !fixture.sizes.is_empty()
            && fixture.sizes.len() <= 64
            && fixture
                .sizes
                .iter()
                .all(|size| (4096..=512 * 1024 * 1024).contains(size)),
        "invalid pipeline file sizes"
    );
    ensure!(
        (1..=1000).contains(&fixture.gate_ms),
        "invalid gate duration"
    );
    Ok(())
}

/// The resident set of this process, now and at its peak since `reset_peak_rss`.
#[cfg(target_os = "linux")]
fn rss_bytes() -> Result<Value> {
    let status = fs::read_to_string("/proc/self/status")?;
    let field = |name: &str| -> Result<u64> {
        let kib: u64 = status
            .lines()
            .find_map(|line| line.strip_prefix(name))
            .and_then(|value| value.split_ascii_whitespace().next())
            .with_context(|| format!("{name} missing from /proc/self/status"))?
            .parse()?;
        Ok(kib * 1024)
    };
    Ok(json!({"current": field("VmRSS:")?, "peak": field("VmHWM:")?}))
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::unnecessary_wraps)]
fn rss_bytes() -> Result<Value> {
    Ok(Value::Null)
}

/// Without this the peak could be that of the setup, or of the first of two archives.
#[cfg(target_os = "linux")]
fn reset_peak_rss() -> Result<()> {
    fs::write("/proc/self/clear_refs", "5").context("resetting the peak resident set")
}

#[cfg(not(target_os = "linux"))]
#[allow(clippy::unnecessary_wraps)]
fn reset_peak_rss() -> Result<()> {
    Ok(())
}

/// The payload budget for the blobs an archive handled, and whether it kept to it.
fn check_budget(sink: &Sink, edges: &Edges, config: &RepoConfig) -> Result<Value> {
    let ceiling = |tpe, packs: &Writes| {
        let (raw, stored) = edges.largest_blob(packer_stage(tpe));
        PackerPayload {
            raw,
            stored,
            // The target grows with what is stored, so the last one is the largest.
            pack_target: PackSizer::new(config.packs(tpe), packs.bytes.load(Relaxed))
                .pack_size()
                .into(),
            ..packer_payload(tpe, sink.workers)
        }
        .ceiling()
    };
    let data = ceiling(BlobType::Data, &sink.data_packs);
    let trees = ceiling(BlobType::Tree, &sink.tree_packs);
    let total = data + trees + (MAX_SKIPPED_TREE_BYTES + FILE_WINDOW_BYTES) as u64;
    let (waiting, waiting_bytes) = edges.waiting_results(Stage::Files);
    let (_, largest_result) = edges.largest_blob(Stage::Files);
    // Each reader may finish one more result after the window is full.
    let window = FILE_WINDOW_BYTES as u64 + sink.workers.file_readers.get() as u64 * largest_result;
    ensure!(
        waiting <= FILE_WINDOW_ITEMS && waiting_bytes as u64 <= window,
        "{waiting} file results of {waiting_bytes} bytes waited, over the budget of {FILE_WINDOW_ITEMS} and {window}"
    );
    let (packed, trees_retained, index_pending) = edges.peaks();
    ensure!(
        packed as u64 <= data + trees && trees_retained <= MAX_SKIPPED_TREE_BYTES,
        "the packers held {packed} bytes, over the budget of {data} and {trees}, or the skipped trees {trees_retained}"
    );
    ensure!(
        index_pending <= MAX_PENDING_INDEX_BLOBS,
        "{index_pending} blobs waited for an index, over the budget of {MAX_PENDING_INDEX_BLOBS}"
    );
    Ok(json!({
        "data_packer_bytes": data,
        "tree_packer_bytes": trees,
        "skipped_tree_bytes": MAX_SKIPPED_TREE_BYTES,
        "file_result_bytes": FILE_WINDOW_BYTES,
        "payload_bytes": total,
        "index_pending_blobs": MAX_PENDING_INDEX_BLOBS,
    }))
}

/// Whether the first files keep every reader busy until the data packer is full, so that the
/// blobs in it do not depend on which files the readers get next. Small files after them must
/// then supply the trees.
fn can_stall(fixture: &Fixture, workers: Parallelism) -> bool {
    /// Less than any stored tree with a file in it, whose content ID does not compress.
    const SMALLEST_TREE: usize = 64;

    let (Some(chunk), Some(pack)) = (fixture.fixed_chunk_bytes, fixture.data_pack_bytes) else {
        return false;
    };
    let tree_pack = fixture.tree_pack_bytes.unwrap_or(DEFAULT_TREE_PACK);
    // Enough blobs for every slot, and for the packs written, queued and offered.
    let blobs = |tpe, pack: u32, blob: usize| {
        let packer = packer_payload(tpe, workers);
        let packs = (pack as usize).div_ceil(blob) * (PACK_WRITER_QUEUE + 2);
        packer.waiting() + packer.compressors + 1 + packs
    };
    let readers = workers.file_readers.get();
    fixture.nested
        && fixture.loose >= readers
        && fixture.sizes.len() >= fixture.loose + blobs(BlobType::Tree, tree_pack, SMALLEST_TREE)
        && fixture.sizes[..readers]
            .iter()
            .all(|size| *size > blobs(BlobType::Data, pack, chunk) * chunk)
}

/// Drive one synthetic workload through the production archiver and packers.
///
/// # Errors
///
/// Returns an error if setup fails, a requested gate is never reached, an ordinary workload
/// cannot complete, or the pipeline held more than its budget allows.
pub fn run_pipeline(path: &Path, scenario: Scenario, cycle_limit: usize) -> Result<Value> {
    let fixture: Fixture = serde_json::from_slice(&fs::read(path)?)?;
    let cycles = if cycle_limit == 0 {
        fixture.cycles
    } else {
        cycle_limit
    };
    run_fixture(fixture, scenario, cycles, Parallelism::host())
}

fn run_fixture(
    fixture: Fixture,
    scenario: Scenario,
    cycles: usize,
    workers: Parallelism,
) -> Result<Value> {
    validate_fixture(&fixture, cycles)?;
    ensure!(
        scenario != Scenario::Stalled || can_stall(&fixture, workers),
        "the stalled scenario needs a nested fixture that starts with a long loose file for each reader and has enough short ones"
    );
    let delay = Duration::from_millis(fixture.gate_ms);
    let config = repository_config(&fixture)?;
    let plan = Plan {
        files: cycles * fixture.sizes.len(),
        bytes: cycles as u64 * fixture.sizes.iter().map(|&size| size as u64).sum::<u64>(),
    };
    let source = Source {
        files: cycles * fixture.sizes.len(),
        nested: fixture.nested,
        loose: fixture.loose,
        backing: prepare_template(&fixture.sizes)?,
        sizes: fixture.sizes,
        head_delay: if scenario == Scenario::SlowHead {
            delay
        } else {
            Duration::ZERO
        },
    };
    let bench = Bench {
        plan,
        source,
        scenario,
        delay,
        config,
        key: Key::new()?,
        workers,
    };
    let empty = GlobalIndex::new_from_index(IndexCollector::new().into_index());
    let mut report = if scenario == Scenario::Unchanged {
        let first = bench.sink(&Edges::default());
        _ = bench.archive(&first, &Edges::default(), &empty)?;
        let index = GlobalIndex::load(&bench.backend(&first), &mut HashSet::new())?;
        drop(first);
        let (edges, second) = bench.edges_and_sink();
        let report = bench.archive(&second, &edges, &index)?;
        ensure!(
            second.data_packs.calls.load(Relaxed) + second.tree_packs.calls.load(Relaxed) == 0,
            "the unchanged source was stored again"
        );
        report
    } else {
        let (edges, sink) = bench.edges_and_sink();
        bench.archive(&sink, &edges, &empty)?
    };
    report["recipe"] = json!(fixture.recipe);
    report["nested"] = json!(fixture.nested);
    report["cycles"] = json!(cycles);
    report["gate_ms"] = json!(fixture.gate_ms);
    Ok(report)
}

// Keep the requested totals independent of how many entries Source builds.
struct Plan {
    files: usize,
    bytes: u64,
}

impl Plan {
    fn check(&self, work: &Value) -> Result<()> {
        ensure!(
            work["file_opens"].as_u64() == Some(self.files as u64),
            "pipeline source work file count did not match plan"
        );
        ensure!(
            work["chunk_bytes"].as_u64() == Some(self.bytes),
            "pipeline source work byte count did not match plan"
        );
        Ok(())
    }
}

fn check_cancel<T>(reached: bool, outcome: RusticResult<T>) -> Result<()> {
    ensure!(
        reached,
        "archive did not reach the requested cancellation gate"
    );
    ensure!(
        outcome.is_err_and(|error| error.to_string().contains(INJECTED_FAILURE)),
        "archive did not return the injected cancellation failure"
    );
    Ok(())
}

/// What every archive of one run shares.
struct Bench {
    plan: Plan,
    source: Source,
    scenario: Scenario,
    delay: Duration,
    config: RepoConfig,
    key: Key,
    workers: Parallelism,
}

impl Bench {
    fn sink(&self, edges: &Edges) -> Arc<Sink> {
        Arc::new(Sink::new(
            edges.clone(),
            self.scenario,
            self.delay,
            self.workers,
        ))
    }

    fn edges_and_sink(&self) -> (Edges, Arc<Sink>) {
        let edges = Edges::default();
        let sink = self.sink(&edges);
        (edges, sink)
    }

    fn backend(&self, sink: &Arc<Sink>) -> DecryptBackend<Key> {
        DecryptBackend::new(
            sink.clone(),
            self.key.clone(),
            &self.config,
            Arc::new(|_| {}),
        )
    }

    /// Runs one archive over `index` and reports on it.
    fn archive(&self, sink: &Arc<Sink>, edges: &Edges, index: &GlobalIndex) -> Result<Value> {
        let source = &self.source;
        let observer = Arc::new(Observed::new(edges.clone()));
        let backend = self.backend(sink);
        let mut parent = Parent::new(&backend, index, None);
        let mut snapshot = SnapshotOptions::default().to_snapshot()?;
        snapshot.paths.set_paths(&ROOT[..])?;
        reset_peak_rss()?;
        let rss_before = rss_bytes()?;
        let start = Instant::now();
        let archive = Archiver::new(
            backend,
            index,
            &self.config,
            &mut parent,
            snapshot,
            start,
            Some(observer.clone()),
            self.workers,
        )?;
        let (outcome, end) = archive_clean(archive, source)?;
        let rss_after = rss_bytes()?;
        let source_work = observer.source.report();
        if self.scenario == Scenario::Cancel {
            check_cancel(sink.cancel_gate_reached.load(Relaxed), outcome)?;
        } else {
            _ = outcome?;
            self.plan.check(&source_work)?;
        }
        let stalls = sink
            .stalls
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .clone();
        ensure!(
            self.scenario != Scenario::Stalled || stalls.len() == 2,
            "the fixture ended before both packers were stalled"
        );
        Ok(json!({
            "scenario": self.scenario.name(),
            "planned_files": self.plan.files,
            "planned_bytes": self.plan.bytes,
            "archive_seconds": (end - start).as_secs_f64(),
            "source": source_work,
            "workers_and_map_windows": {
                "available_cores": self.workers.cores,
                "file_readers": self.workers.file_readers.get(),
                "data_compressors": self.workers.data_compressors.get(),
                "tree_compressors": self.workers.tree_compressors.get(),
                "pack_queue_per_writer": PACK_WRITER_QUEUE,
            },
            "writes": {
                "data_packs": sink.data_packs.report(),
                "tree_packs": sink.tree_packs.report(),
                "indexes": sink.indexes.report(),
                "snapshot_writes": sink.snapshots.report(),
            },
            "budget": check_budget(sink, edges, &self.config)?,
            "rss_bytes": {"before": rss_before, "after": rss_after},
            "stalled": {"data_packer": stalls.first(), "tree_packer": stalls.get(1)},
            "edges": edges.report(start, end),
        }))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_fixtures_are_valid_and_differ_in_nesting() -> Result<()> {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benches/fixtures");
        for (name, nested) in [
            ("pipeline-v1", false),
            ("nested-v1", true),
            ("budget-v1", true),
            ("long-nested-v1", true),
        ] {
            let bytes = fs::read(fixtures.join(name).with_extension("json"))?;
            let fixture: Fixture = serde_json::from_slice(&bytes)?;
            validate_fixture(&fixture, fixture.cycles)?;
            assert_eq!((fixture.recipe.as_str(), fixture.nested), (name, nested));
        }
        Ok(())
    }

    /// Three files that outlast a stalled data packer, then short ones for the trees.
    fn small(scenario: Scenario) -> Result<Value> {
        let fixture = Fixture {
            recipe: "test".to_owned(),
            nested: true,
            loose: 3,
            sizes: [vec![64 * 1024; 3], vec![4096; 61]].concat(),
            cycles: 4,
            gate_ms: 1,
            // The source makes each page of 4 KiB distinct, not each part of one.
            fixed_chunk_bytes: Some(4096),
            data_pack_bytes: Some(4096),
            tree_pack_bytes: Some(1024),
        };
        let cycles = fixture.cycles;
        run_fixture(fixture, scenario, cycles, Parallelism::for_cores(4))
    }

    #[test]
    fn steady_checks_every_cycle() -> Result<()> {
        let report = small(Scenario::Steady)?;
        assert_eq!(report["planned_files"], 256);
        assert_eq!(report["planned_bytes"], 1_785_856);
        let plan = Plan {
            files: 256,
            bytes: 1_785_856,
        };
        let mut work = report["source"].clone();
        plan.check(&work)?;
        for (field, reason) in [("file_opens", "file count"), ("chunk_bytes", "byte count")] {
            let actual = work[field].take();
            work[field] = json!(actual.as_u64().unwrap() - 1);
            assert!(plan.check(&work).unwrap_err().to_string().contains(reason));
            work[field] = actual;
        }
        Ok(())
    }

    #[test]
    fn cancellation_requires_both_backlog_and_injected_error() -> Result<()> {
        _ = small(Scenario::Cancel)?;
        let injected = RusticError::new(ErrorKind::Backend, INJECTED_FAILURE);
        assert!(
            check_cancel::<()>(false, Err(injected))
                .unwrap_err()
                .to_string()
                .contains("gate")
        );
        let other = RusticError::new(ErrorKind::Backend, "another failure");
        for outcome in [Ok(()), Err(other)] {
            assert!(
                check_cancel(true, outcome)
                    .unwrap_err()
                    .to_string()
                    .contains("injected")
            );
        }
        Ok(())
    }

    /// The slots the payload budget counts are the ones the pipeline has. The numbers are
    /// written out, so that a longer queue cannot change both sides. The run itself fails if
    /// a packer holds more or less, or if the whole goes over the budget.
    #[test]
    fn stalled_packers_hold_what_the_budget_counts() -> Result<()> {
        let report = small(Scenario::Stalled)?;
        for (packer, waiting, completed) in [("data_packer", 5, 3), ("tree_packer", 3, 1)] {
            let held = &report["stalled"][packer];
            assert_eq!(held["blobs_waiting"], waiting, "{packer}");
            assert_eq!(held["blobs_completed"], completed, "{packer}");
            assert_eq!(held["blobs_handed_on"], 1, "{packer}");
            assert_eq!(held["packs_waiting"], 2, "{packer}");
            assert_eq!(held["packs_being_written"], 1, "{packer}");
        }
        assert!(report["edges"]["index_pending_blobs"]["peak"].as_u64() > Some(0));
        assert_eq!(report["edges"]["final_retained_payload_bytes"], 0);
        Ok(())
    }

    #[test]
    fn an_unchanged_source_only_retains_its_trees() -> Result<()> {
        let report = small(Scenario::Unchanged)?;
        let edges = &report["edges"];
        assert!(edges["trees_retained_bytes"]["peak"].as_u64() > Some(0));
        assert_eq!(
            edges["trees_retained_bytes"]["peak"],
            edges["peak_retained_payload_bytes"]
        );
        assert_eq!(edges["stages"]["data_compression"]["total"]["submitted"], 0);
        Ok(())
    }
}
