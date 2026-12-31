use std::{
    ffi::OsString,
    fs,
    io::{self, Read},
    path::{Path, PathBuf},
    str::FromStr,
    sync::{
        Arc,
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
    blob::packer::PACK_WRITER_QUEUE,
    crypto::aespoly1305::Key,
    index::{GlobalIndex, binarysorted::IndexCollector},
    observe::{Observer, SourceWork, Stage, Ticket},
    parallelism::Parallelism,
    repofile::{ConfigFile, RepoConfig},
    units::MIB_U32,
};

const INJECTED_FAILURE: &str = "benchmark pack write interruption";
const GATE_TIMEOUT: Duration = Duration::from_secs(10);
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
    sizes: Vec<usize>,
    cycles: usize,
    gate_ms: u64,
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
}

impl Scenario {
    /// Every scenario.
    pub const ALL: [Self; 4] = [Self::Steady, Self::SlowHead, Self::SlowSink, Self::Cancel];

    /// The name on the command line and in the report.
    #[must_use]
    pub const fn name(self) -> &'static str {
        match self {
            Self::Steady => "steady",
            Self::SlowHead => "slow-head",
            Self::SlowSink => "slow-sink",
            Self::Cancel => "cancel",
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
        let count = buffer.len().min(self.length - self.offset);
        let end = self.offset + count;
        buffer[..count].copy_from_slice(&self.backing[self.offset..end]);
        // Write the file number into the first eight bytes of each 4 KiB page.
        // Files share the prepared entropy template but their chunks remain distinct.
        let id = self.file.to_le_bytes();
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
        let nested = self.nested;
        let root = ReadSourceEntry::synthesised_directories(&ROOT[0]);
        let files = (0..self.files).flat_map(move |i| {
            let name = OsString::from(format!("f{i:06}"));
            let length = sizes[i % sizes.len()];
            let mut path = ROOT[0].clone();
            let mut entries = Vec::new();
            if nested {
                path.push(format!("g{:04}", i / LEAVES_PER_GROUP));
                if i % LEAVES_PER_GROUP == 0 {
                    entries.extend(ReadSourceEntry::synthesised_directory(&path));
                }
                path.push(format!("d{:02}", i % LEAVES_PER_GROUP));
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
    data_packs: Writes,
    tree_packs: Writes,
    indexes: Writes,
    snapshots: Writes,
}

impl Sink {
    fn new(edges: Edges, scenario: Scenario, delay: Duration) -> Self {
        Self {
            edges,
            scenario,
            delay,
            first_data_write: AtomicBool::new(true),
            cancel_gate_reached: AtomicBool::new(false),
            data_packs: Writes::default(),
            tree_packs: Writes::default(),
            indexes: Writes::default(),
            snapshots: Writes::default(),
        }
    }

    fn write(&self, file: BackendFile, bytes: usize) -> RusticResult<()> {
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

    fn list_with_size(&self, _file: FileType) -> RusticResult<Vec<(Id, u32)>> {
        Ok(Vec::new())
    }

    fn read_full_at_most(&self, _file: FileType, _id: &Id, _limit: u32) -> RusticResult<Bytes> {
        unexpected_read()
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

    fn write_bytes(&self, file: BackendFile, _id: &Id, content: BytesList) -> RusticResult<()> {
        self.write(file, content.size())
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

fn repository_config(nested: bool) -> Result<RepoConfig> {
    // Freeze the Rabin polynomial so the input has the same chunk boundaries in each run.
    let mut config = ConfigFile::new(
        crate::repofile::configfile::INIT_VERSION,
        Id::default().into(),
        0x003D_A335_8B4D_C173,
    );
    config.datapack_size = Some(MIB_U32);
    config.datapack_growfactor = Some(0);
    config.datapack_size_limit = config.datapack_size;
    // Small fixed tree packs keep writes active throughout the nested walk.
    if nested {
        config.treepack_size = Some(4 * 1024);
        config.treepack_growfactor = Some(0);
        config.treepack_size_limit = config.treepack_size;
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
                .all(|size| (4096..=8 * 1024 * 1024).contains(size)),
        "invalid pipeline file sizes"
    );
    ensure!(
        (1..=1000).contains(&fixture.gate_ms),
        "invalid gate duration"
    );
    Ok(())
}

/// Drive one synthetic workload through the production archiver and packers.
///
/// # Errors
///
/// Returns an error if setup fails, the requested cancellation gate is never reached,
/// or an ordinary workload cannot complete.
pub fn run_pipeline(path: &Path, scenario: Scenario, cycle_limit: usize) -> Result<Value> {
    let fixture: Fixture = serde_json::from_slice(&fs::read(path)?)?;
    let cycles = if cycle_limit == 0 {
        fixture.cycles
    } else {
        cycle_limit
    };
    validate_fixture(&fixture, cycles)?;

    let delay = Duration::from_millis(fixture.gate_ms);
    let source = Source {
        files: cycles * fixture.sizes.len(),
        nested: fixture.nested,
        backing: prepare_template(&fixture.sizes)?,
        sizes: fixture.sizes,
        head_delay: if scenario == Scenario::SlowHead {
            delay
        } else {
            Duration::ZERO
        },
    };
    let edges = Edges::default();
    let observer = Arc::new(Observed::new(edges.clone()));
    let sink = Arc::new(Sink::new(edges.clone(), scenario, delay));
    let config = repository_config(fixture.nested)?;
    let backend = DecryptBackend::new(sink.clone(), Key::new()?, &config, Arc::new(|_| {}));
    let index = GlobalIndex::new_from_index(IndexCollector::new().into_index());
    let mut parent = Parent::new(&backend, &index, None);
    let mut snapshot = SnapshotOptions::default().to_snapshot()?;
    snapshot.paths.set_paths(&ROOT[..])?;
    let workers = Parallelism::host();
    let start = Instant::now();
    let archive = Archiver::new(
        backend,
        &index,
        &config,
        &mut parent,
        snapshot,
        start,
        Some(observer.clone()),
        workers,
    )?;
    let (outcome, end) = archive_clean(archive, &source)?;
    if scenario == Scenario::Cancel {
        ensure!(
            sink.cancel_gate_reached.load(Relaxed),
            "archive did not reach the requested cancellation gate"
        );
        ensure!(
            outcome.is_err_and(|error| error.to_string().contains(INJECTED_FAILURE)),
            "archive did not return the injected cancellation failure"
        );
    } else {
        _ = outcome?;
    }
    let planned_bytes = cycles * source.sizes.iter().sum::<usize>();
    let source_work = observer.source.report();
    if scenario != Scenario::Cancel {
        ensure!(
            source_work["file_opens"].as_u64() == Some(source.files as u64),
            "pipeline source work file count did not match plan"
        );
        ensure!(
            source_work["chunk_bytes"].as_u64() == Some(planned_bytes as u64),
            "pipeline source work byte count did not match plan"
        );
    }
    Ok(json!({
        "recipe": fixture.recipe,
        "nested": fixture.nested,
        "scenario": scenario.name(),
        "cycles": cycles,
        "gate_ms": fixture.gate_ms,
        "planned_files": source.files,
        "planned_bytes": planned_bytes,
        "archive_seconds": (end - start).as_secs_f64(),
        "source": source_work,
        "workers_and_map_windows": {
            "available_cores": workers.cores,
            "file_readers": workers.file_readers.get(),
            "data_compressors": workers.data_compressors.get(),
            "tree_compressors": workers.tree_compressors.get(),
            "pack_queue_per_writer": PACK_WRITER_QUEUE,
        },
        "writes": {
            "data_packs": sink.data_packs.report(),
            "tree_packs": sink.tree_packs.report(),
            "indexes": sink.indexes.report(),
            "snapshot_writes": sink.snapshots.report(),
        },
        "edges": edges.report(start, end),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shipped_fixtures_are_valid_and_differ_in_nesting() -> Result<()> {
        let fixtures = Path::new(env!("CARGO_MANIFEST_DIR")).join("../../benches/fixtures");
        for (name, nested) in [("pipeline-v1", false), ("nested-v1", true)] {
            let bytes = fs::read(fixtures.join(name).with_extension("json"))?;
            let fixture: Fixture = serde_json::from_slice(&bytes)?;
            validate_fixture(&fixture, fixture.cycles)?;
            assert_eq!((fixture.recipe.as_str(), fixture.nested), (name, nested));
        }
        Ok(())
    }
}
