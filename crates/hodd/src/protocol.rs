//! Supervisor <-> worker protocol.
//!
//! The job goes to the worker's stdin as one JSON document (the repository master key
//! travels here, never in argv or env). The supervisor alone unlocks the repository
//! with the password. The worker opens with the key, authenticates the config and checks
//! the expected repository ID. Before the supervisor sends the job, the worker
//! writes its source identity or package version followed by a newline on stdout.
//! After a matching greeting, stdout carries newline-delimited JSON [`Msg`]s.
//!
//! One rule for every type on the wire, nested ones from other crates included: every
//! field is written, every field is required on read (an `Option` as `null`, through
//! `deserialize_with`, since serde's derive would otherwise read a missing `Option` as
//! `None`), and unknown fields are refused. No default stands in for a missing key.
//! The rule governs the object form every writer produces; serde's derive also accepts
//! a struct as a positional array, which no hodd writer emits and the rule does not cover.
//! `strict_tests` holds a sample of every message and checks the rule at every level.

use std::fmt;
use std::io::{self, Read, Write};
use std::path::PathBuf;

use hodd_repo::{MASTER_KEY_LEN, MasterKeyBytes, Secret};
use hodd_source::ValidatedExcludes;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroizing;

use crate::repo::RepoTarget;
use crate::status::limits::ARTIFACT_PROBLEM_BYTES;

/// Maximum stdout frame, excluding its newline.
pub(crate) const FRAME_MAX: usize = 32 << 20;
/// Leave room for the result envelope, IDs, counters, and diagnostic samples.
const RESULT_RESERVE: usize = 2 << 20;
pub(crate) const ARTIFACT_BUDGET: usize = FRAME_MAX - RESULT_RESERVE;

const ARTIFACT_CHECK_OVERHEAD: usize = 64 + 6 * ARTIFACT_PROBLEM_BYTES;
pub(crate) const MAX_MANIFEST_ARTIFACTS: usize = ARTIFACT_BUDGET / ARTIFACT_CHECK_OVERHEAD;

/// JSON may escape one input byte as six. Include the object fields, quotes and
/// array separator in the fixed overhead. Budget for a failed check for every path.
pub(crate) fn artifact_charge(artifact: &Artifact) -> usize {
    artifact
        .path
        .len()
        .saturating_mul(6)
        .saturating_add(ARTIFACT_CHECK_OVERHEAD)
}

/// Count the JSON bytes without retaining any of them, then serialize into a
/// fixed slice so growth cannot leave repository secrets in a freed allocation.
pub(crate) fn encode_job(job: &Job) -> serde_json::Result<Zeroizing<Vec<u8>>> {
    struct Length(usize);

    impl std::io::Write for Length {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            self.0 = self
                .0
                .checked_add(bytes.len())
                .ok_or_else(|| std::io::Error::other("worker job size overflow"))?;
            Ok(bytes.len())
        }

        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }

    let mut length = Length(0);
    serde_json::to_writer(&mut length, job)?;
    let mut encoded = Zeroizing::new(vec![0; length.0]);
    let mut remaining = encoded.as_mut_slice();
    serde_json::to_writer(&mut remaining, job)?;
    if !remaining.is_empty() {
        return Err(serde_json::Error::io(std::io::Error::other(
            "worker job size changed during serialization",
        )));
    }
    Ok(encoded)
}

/// Wipe the encoded job secrets before closing stdin and letting the worker proceed.
pub(crate) fn write_job<T: AsRef<[u8]> + zeroize::Zeroize>(
    mut stdin: impl Write,
    encoded: Zeroizing<T>,
) -> io::Result<()> {
    let result = stdin.write_all(encoded.as_ref());
    drop(encoded);
    result
}

const MAX_GREETING_LEN: usize = 128;
const _: () = assert!(crate::worker::package_version().len() <= MAX_GREETING_LEN);

/// Read one bounded greeting line, leaving subsequent output in the reader.
/// Source identities have a prefix outside the package-version alphabet.
pub(crate) fn read_greeting(mut stdout: impl Read) -> Option<String> {
    let mut line = Vec::new();
    let mut byte = [0];
    loop {
        stdout.read_exact(&mut byte).ok()?;
        if byte == *b"\n" {
            break;
        }
        if line.len() == MAX_GREETING_LEN {
            return None;
        }
        line.push(byte[0]);
    }
    let line = String::from_utf8(line).ok()?;
    let valid = if let Some(identity) = line.strip_prefix("source:") {
        identity.len() == 64
            && identity
                .bytes()
                .all(|byte| byte.is_ascii_digit() || matches!(byte, b'a'..=b'f'))
    } else {
        !line.is_empty()
            && line
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-' | b'+'))
    };
    valid.then_some(line)
}

/// Tags shared by run creation, reconciliation and parent selection.
pub(crate) mod tags {
    pub const HODD_TAG: &str = "hodd";
    pub const RUN_TAG_PREFIX: &str = "hodd-run=";
    /// Marks a snapshot whose run had a failed required manifest hook under warn, so
    /// journal reconciliation keeps the run partial.
    pub const MANIFEST_FAILURE_TAG: &str = "hodd-manifest-failed";
    /// Marks a snapshot whose job carried manifest artifacts. Its summary counts them and
    /// those that are not in the tree. A snapshot with this tag and no count is from an
    /// older hodd and does not show how the checks went. Those builds read every
    /// snapshot with the tag as partial, so it stays although the counts say more.
    pub const ARTIFACT_CHECKS_TAG: &str = "hodd-artifact-checks";

    pub fn run_tag(id: &str) -> String {
        format!("{RUN_TAG_PREFIX}{id}")
    }

    pub fn run_id_of(tag: &str) -> Option<&str> {
        tag.strip_prefix(RUN_TAG_PREFIX)
    }

    /// Tags that carry run metadata, which only hodd sets. Config refuses them, except
    /// [`hodd_repo::UNREPAIRED_TREES_TAG`], which it ignores (see `config`). The plain
    /// `hodd` marker is harmless in config and the supervisor drops the duplicate.
    pub fn is_reserved(tag: &str) -> bool {
        tag == MANIFEST_FAILURE_TAG
            || tag == ARTIFACT_CHECKS_TAG
            || tag == hodd_repo::UNREPAIRED_TREES_TAG
            || run_id_of(tag).is_some()
    }
}

/// The repository master key the supervisor's open recovered, wiped when dropped and
/// redacted in debug output. The worker opens with it, so every key derivation from the
/// password happens in the supervisor's one password open and the password never
/// reaches the worker. It is a
/// stronger secret than the password: it needs no key file and survives key rotation.
/// On the wire it is a JSON array of exactly `MASTER_KEY_LEN` byte values, decoded
/// straight into the wiped buffer.
pub struct MasterKey(Secret<Zeroizing<MasterKeyBytes>>);

impl MasterKey {
    pub fn new(bytes: Zeroizing<MasterKeyBytes>) -> Self {
        Self(Secret::from(bytes))
    }

    pub fn bytes(&self) -> &MasterKeyBytes {
        self.0.expose()
    }
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Debug::fmt(&self.0, f)
    }
}

impl Serialize for MasterKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.bytes().as_slice().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for MasterKey {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(MasterKeyVisitor)
    }
}

struct MasterKeyVisitor;

impl<'de> serde::de::Visitor<'de> for MasterKeyVisitor {
    type Value = MasterKey;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "a sequence of {MASTER_KEY_LEN} master key bytes")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<MasterKey, A::Error> {
        let mut bytes = Zeroizing::new([0u8; MASTER_KEY_LEN]);
        for (i, slot) in bytes.iter_mut().enumerate() {
            *slot = seq
                .next_element::<u8>()?
                .ok_or_else(|| serde::de::Error::invalid_length(i, &self))?;
        }
        if seq.next_element::<u8>()?.is_some() {
            return Err(serde::de::Error::invalid_length(MASTER_KEY_LEN + 1, &self));
        }
        Ok(MasterKey::new(bytes))
    }
}

/// Deliberately not `Clone`: the master key should exist once per process.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Job {
    pub verbosity: u8,
    pub run_id: String,
    pub repository: RepoTarget,
    /// The id the supervisor's open found and the journal is bound to. The worker opens
    /// the target and refuses a repository with another id.
    pub repository_id: String,
    pub master_key: MasterKey,
    pub cache_dir: PathBuf,
    /// Decoding refuses a list not exactly as `Roots` emits it (sorted, non-overlapping,
    /// canonical spelling). Only the lexical form travels: the supervisor's alias check
    /// cannot be re-established by the receiver.
    pub roots: hodd_source::Roots,
    pub resolver: ResolverSpec,
    /// Validated when the job is decoded; the worker keeps the compiled matcher.
    pub excludes: ValidatedExcludes,
    pub host: String,
    /// Includes `hodd` and `hodd-run=<id>`.
    pub tags: Vec<String>,
    /// Explicit parent snapshot id; `None` = no parent (`force`).
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub parent: Option<String>,
    /// Hook manifest files to look up in the committed tree.
    pub artifacts: Vec<Artifact>,
    pub dry_run: bool,
}

impl Job {
    /// The cross-field rule neither field's own decoding can check: a shadow map must
    /// register exactly the job's roots, same spelling, same order, none missing or extra.
    /// `ShadowMap::root` knows no other path, so a map built for another list fails the job
    /// here rather than root by root during the walk.
    pub fn check_resolver_roots(&self) -> Result<(), String> {
        let ResolverSpec::Shadow { map } = &self.resolver else {
            return Ok(());
        };
        let labels: Vec<Vec<u16>> = self
            .roots
            .as_paths()
            .iter()
            // `Roots` labels are valid Unicode.
            .map(|p| p.to_string_lossy().encode_utf16().collect())
            .collect();
        same_roots(&map.root_originals(), &labels)
    }
}

fn same_roots(registered: &[Vec<u16>], labels: &[Vec<u16>]) -> Result<(), String> {
    if registered == labels {
        return Ok(());
    }
    let show = |list: &[Vec<u16>]| {
        list.iter()
            .map(|p| String::from_utf16_lossy(p))
            .collect::<Vec<_>>()
            .join(", ")
    };
    Err(format!(
        "the shadow map registers roots [{}], not the job's roots [{}]",
        show(registered),
        show(labels)
    ))
}

/// One valid root in the host's grammar, for job fixtures.
#[cfg(test)]
pub(crate) fn sample_roots() -> Result<hodd_source::Roots, hodd_source::RootError> {
    hodd_source::Roots::parse(&[if cfg!(windows) { r"C:\root" } else { "/root" }])
}

/// Where the worker reads from.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(from = "ResolverWire", into = "ResolverWire")]
pub enum ResolverSpec {
    /// Live volume (`vss = "off"` / `"preferred"` fallback).
    Live,
    /// Through the VSS shadow devices: `SnapshotSet::map()` of the supervisor's set. The
    /// devices exist while the supervisor holds the set.
    Shadow { map: hodd_vss::path::ShadowMap },
}

/// [`ResolverSpec`] on the wire. serde's internally tagged unit variant ignores
/// `deny_unknown_fields` (`{"kind":"live","x":1}` decodes), so `live` is an empty struct
/// variant here, which does refuse an extra key.
#[derive(Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
enum ResolverWire {
    Live {},
    Shadow { map: hodd_vss::path::ShadowMap },
}

impl From<ResolverWire> for ResolverSpec {
    fn from(wire: ResolverWire) -> Self {
        match wire {
            ResolverWire::Live {} => Self::Live,
            ResolverWire::Shadow { map } => Self::Shadow { map },
        }
    }
}

impl From<ResolverSpec> for ResolverWire {
    fn from(spec: ResolverSpec) -> Self {
        match spec {
            ResolverSpec::Live => Self::Live {},
            ResolverSpec::Shadow { map } => Self::Shadow { map },
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub path: String,
    pub size: u64,
}

/// What the worker found for one manifest artifact. `status.json` records it as the
/// worker reported it, so this one type is both the wire and the status shape: both
/// documents follow the same rule (every field written, every field required, unknown
/// fields refused), and no second mirror type would carry a different rule.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ArtifactCheck {
    pub path: String,
    /// Whether the worker found the file in the snapshot as the manifest describes it. `false`
    /// does not prove that it is not there: `problem` says what was found, or that the
    /// look-up failed.
    pub in_snapshot: bool,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub problem: Option<String>,
}

/// The worker's snapshot counters, recorded unchanged in `status.json` (see
/// [`ArtifactCheck`] for why the wire and status share it).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Summary {
    pub files_new: u64,
    pub files_changed: u64,
    pub files_unmodified: u64,
    pub dirs_new: u64,
    pub data_added: u64,
    pub data_added_packed: u64,
    pub total_files_processed: u64,
    pub total_bytes_processed: u64,
    pub error_count: u64,
    /// Distinct tree references the backup could not repair (`hodd-unrepaired-trees`).
    pub unrepaired_trees: u64,
}

/// What the archive did, known as soon as it is over.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Counts {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub parent_id: Option<String>,
    pub summary: Summary,
    /// The worker's bounded sample of scan/read errors, in encounter order.
    pub errors: Vec<String>,
    /// Number of additional scan/read messages omitted from the sample.
    pub omitted_errors: u64,
}

/// The final report. It alone decides the quality.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerResult {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub snapshot_id: Option<String>,
    /// As in [`Msg::Counts`], so that the verdict needs no other line.
    pub counts: Counts,
    pub artifacts: Vec<ArtifactCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case", deny_unknown_fields)]
#[allow(
    clippy::large_enum_variant,
    reason = "one Result message per run; boxing would only add noise at every use"
)]
pub enum Msg {
    /// Repository opened, walk starting.
    Started {},
    /// A warning that should survive a run that ends without a final report.
    Warning { message: String },
    /// The worker's counted warnings so far: what it could not use of the parent, then one
    /// line per kind of note (count, samples). Each list replaces the one before. It is
    /// sent now and then while the archive runs, so that a killed worker does not take the
    /// counts with it, and with `last` once they are final.
    Notes { warnings: Vec<String>, last: bool },
    /// A repository event, sent immediately so it can survive worker termination.
    RepositoryWarning {
        warning: hodd_repo::RepositoryWarning,
    },
    /// The snapshot file has been saved. Sent before anything else that could fail, and kept
    /// small for that.
    Committed { snapshot_id: String },
    /// Sent before the artifact checks, which can hang on the repository: a worker stopped
    /// during them has still reported what its snapshot holds.
    Counts(Counts),
    /// Final report.
    Result(WorkerResult),
    /// The worker failed. A preceding commit report still stands.
    Fatal { message: String },
}

#[cfg(test)]
mod tests {
    use anyhow::Result;

    use super::*;

    #[test]
    fn artifact_charge_covers_json_escaping_and_result_overhead() -> Result<()> {
        use crate::status::limits::{MAX_FILE_ERRORS, MESSAGE_BYTES};

        let artifact = Artifact {
            path: "\u{0000}".repeat(4096),
            size: u64::MAX,
        };
        let charge = artifact_charge(&artifact);
        let check = ArtifactCheck {
            path: artifact.path,
            in_snapshot: false,
            problem: Some("\u{0000}".repeat(ARTIFACT_PROBLEM_BYTES)),
        };
        assert!(serde_json::to_vec(&check)?.len() < charge);

        let message = "\u{0000}".repeat(MESSAGE_BYTES);
        let mut report = WorkerResult {
            snapshot_id: Some("a".repeat(64)),
            counts: Counts {
                parent_id: Some("b".repeat(64)),
                errors: vec![message; MAX_FILE_ERRORS],
                ..Counts::default()
            },
            ..WorkerResult::default()
        };
        assert!(serde_json::to_vec(&Msg::Result(report.clone()))?.len() <= RESULT_RESERVE);
        report.artifacts = vec![check; ARTIFACT_BUDGET / charge];
        assert!(serde_json::to_vec(&Msg::Result(report))?.len() <= FRAME_MAX);
        Ok(())
    }

    #[test]
    fn handoff_wipes_job_before_closing_stdin() -> Result<()> {
        use std::cell::Cell;
        use zeroize::Zeroize;

        struct JobBytes<'a> {
            bytes: [u8; 4],
            wiped: &'a Cell<bool>,
        }

        impl AsRef<[u8]> for JobBytes<'_> {
            fn as_ref(&self) -> &[u8] {
                &self.bytes
            }
        }

        impl Zeroize for JobBytes<'_> {
            fn zeroize(&mut self) {
                self.bytes.zeroize();
                self.wiped.set(true);
            }
        }

        struct Stdin<'a> {
            fail: bool,
            wiped: &'a Cell<bool>,
        }

        impl Write for Stdin<'_> {
            fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
                assert_eq!(bytes, &[1, 2, 3, 4]);
                assert!(!self.wiped.get());
                if self.fail {
                    return Err(io::ErrorKind::BrokenPipe.into());
                }
                Ok(bytes.len())
            }

            fn flush(&mut self) -> io::Result<()> {
                Ok(())
            }
        }

        impl Drop for Stdin<'_> {
            fn drop(&mut self) {
                assert!(self.wiped.get());
            }
        }

        for fail in [false, true] {
            let wiped = Cell::new(false);
            let stdin = Stdin {
                fail,
                wiped: &wiped,
            };
            let bytes = Zeroizing::new(JobBytes {
                bytes: [1, 2, 3, 4],
                wiped: &wiped,
            });
            assert_eq!(write_job(stdin, bytes).is_err(), fail);
        }
        Ok(())
    }

    #[test]
    fn resolver_specs_roundtrip() -> Result<()> {
        for r in [
            ResolverSpec::Live,
            ResolverSpec::Shadow {
                map: hodd_vss::path::ShadowMap::default(),
            },
        ] {
            let text = serde_json::to_string(&r)?;
            let back: ResolverSpec = serde_json::from_str(&text)?;
            assert_eq!(format!("{back:?}"), format!("{r:?}"));
        }
        Ok(())
    }

    /// No job can ask a worker to read its roots from somewhere else: the remapping kind
    /// the Linux fake VSS provider once sent is not part of the protocol.
    #[test]
    fn a_path_remap_is_not_a_resolver() {
        let text = r#"{"kind":"prefix","maps":[["/a","/b"]]}"#;
        assert!(serde_json::from_str::<ResolverSpec>(text).is_err());
    }

    pub(super) fn rest_target(options: crate::rest::RestOptions) -> Result<RepoTarget> {
        Ok(RepoTarget::Rest(crate::rest::RestTarget::new(
            "https://user:private-marker@nas/repo?query-marker#fragment-marker",
            options,
        )?))
    }

    #[test]
    fn job_roundtrip_and_required_fields() -> Result<()> {
        #[expect(
            clippy::cast_possible_truncation,
            reason = "i < MASTER_KEY_LEN, which fits a byte"
        )]
        const KEY: MasterKeyBytes = {
            let mut key = [0u8; MASTER_KEY_LEN];
            let mut i = 0;
            while i < MASTER_KEY_LEN {
                key[i] = i as u8 + 1;
                i += 1;
            }
            key
        };
        let job = Job {
            verbosity: 2,
            run_id: "run".into(),
            repository: rest_target(crate::rest::RestOptions::default())?,
            repository_id: "id".into(),
            master_key: MasterKey::new(Zeroizing::new(KEY)),
            cache_dir: "cache".into(),
            roots: sample_roots()?,
            resolver: ResolverSpec::Live,
            excludes: ValidatedExcludes::try_from(hodd_source::ExcludeRules::default())?,
            host: "host".into(),
            tags: vec![tags::HODD_TAG.into()],
            parent: None,
            artifacts: Vec::new(),
            dry_run: false,
        };
        let debug = format!("{job:?}");
        assert!(debug.contains("master_key: [redacted]"), "{debug}");
        for secret in [
            "private-marker",
            "query-marker",
            "fragment-marker",
            "dXNlcj",
        ] {
            assert!(!debug.contains(secret), "{debug}");
        }
        let value = serde_json::to_value(&job)?;
        let encoded = encode_job(&job)?;
        let decoded: Job = serde_json::from_slice(&encoded)?;
        assert_eq!(decoded.master_key.bytes(), &KEY);
        assert_eq!(serde_json::to_value(decoded)?, value);

        let mut local = value.clone();
        local["repository"] =
            serde_json::to_value(RepoTarget::Local(std::path::absolute("local-repo")?))?;
        let decoded: Job = serde_json::from_value(local.clone())?;
        assert_eq!(serde_json::to_value(decoded)?, local);
        local["repository"]["local"] = serde_json::to_value(std::ffi::OsStr::new("relative"))?;
        assert!(serde_json::from_value::<Job>(local).is_err());

        let mut untyped = value.clone();
        untyped["repository"] = serde_json::json!({ "timeout": "10s" });
        assert!(serde_json::from_value::<Job>(untyped).is_err());
        for base in [
            "https://user:secret@nas/repo/",
            "https://nas/repo/?query",
            "https://nas/repo/#fragment",
            "https://nas/repo",
            "file:///repo/",
        ] {
            let mut invalid = value.clone();
            invalid["repository"]["rest"]["base"] = base.into();
            assert!(serde_json::from_value::<Job>(invalid).is_err());
        }
        let mut invalid = value.clone();
        invalid["repository"]["rest"]["authorization"] = "Basic invalid!".into();
        assert!(serde_json::from_value::<Job>(invalid).is_err());

        // Only exactly MASTER_KEY_LEN bytes decode: not a string, not one byte short or over.
        for bad in [
            serde_json::json!("example"),
            serde_json::json!(&KEY[..MASTER_KEY_LEN - 1]),
            serde_json::json!([KEY.as_slice(), &[1]].concat()),
        ] {
            let mut bad_key = value.clone();
            bad_key["master-key"] = bad;
            assert!(serde_json::from_value::<Job>(bad_key).is_err());
        }
        Ok(())
    }

    #[test]
    fn msg_lines_roundtrip() -> Result<()> {
        for m in [
            Msg::Started {},
            Msg::Warning {
                message: "could not enable SeBackupPrivilege".into(),
            },
            Msg::RepositoryWarning {
                warning: hodd_repo::RepositoryWarning::RecoveredRead {
                    message: "read from another pack".into(),
                },
            },
            Msg::RepositoryWarning {
                warning: hodd_repo::RepositoryWarning::CacheInitFailed {
                    message: "could not initialize cache: permission denied".into(),
                },
            },
            Msg::RepositoryWarning {
                warning: hodd_repo::RepositoryWarning::CacheWriteFailed {
                    message: "cache: cannot write pack:abc: disk full".into(),
                },
            },
            Msg::RepositoryWarning {
                warning: hodd_repo::RepositoryWarning::CacheMaintenanceFailed {
                    message: "cache: cannot remove pack:abc: access denied".into(),
                },
            },
            Msg::RepositoryWarning {
                warning: hodd_repo::RepositoryWarning::RestRetry {
                    message: "REST error HTTP 503, retrying in 1s".into(),
                },
            },
            Msg::Committed {
                snapshot_id: "abc".into(),
            },
            Msg::Notes {
                warnings: vec!["w".into()],
                last: true,
            },
            Msg::Counts(Counts::default()),
            Msg::Result(WorkerResult::default()),
            Msg::Fatal {
                message: "x".into(),
            },
        ] {
            let line = serde_json::to_string(&m)?;
            assert!(!line.contains('\n'));
            assert_eq!(serde_json::from_str::<Msg>(&line)?, m);
        }
        Ok(())
    }
}

/// The strictness rule in the module doc, checked over samples that populate every
/// object the wire can carry.
#[cfg(test)]
pub(crate) mod strict_tests {
    use anyhow::{Context, Result};
    use serde::de::DeserializeOwned;
    use serde_json::Value;

    use super::tests::rest_target;
    use super::*;

    /// JSON pointers of every object in `value`, the root included.
    fn objects(value: &Value, at: &str, out: &mut Vec<String>) {
        match value {
            Value::Object(map) => {
                out.push(at.to_owned());
                for (key, child) in map {
                    let key = key.replace('~', "~0").replace('/', "~1");
                    objects(child, &format!("{at}/{key}"), out);
                }
            }
            Value::Array(items) => {
                for (i, child) in items.iter().enumerate() {
                    objects(child, &format!("{at}/{i}"), out);
                }
            }
            _ => {}
        }
    }

    /// Checks that `sample` decodes as `T` through the JSON text decoder, and that adding
    /// an unknown key to any object in it, or removing any key from any object, makes it
    /// fail. Every `Option` in the sample must appear (as a value or `null`).
    pub(crate) fn assert_strict<T: DeserializeOwned>(sample: &Value) -> Result<()> {
        let decode = |v: &Value| serde_json::from_str::<T>(&v.to_string());
        decode(sample).with_context(|| format!("sample does not decode: {sample}"))?;
        let mut pointers = Vec::new();
        objects(sample, "", &mut pointers);
        for at in pointers {
            let mut extra = sample.clone();
            extra
                .pointer_mut(&at)
                .and_then(Value::as_object_mut)
                .context("pointer names an object")?
                .insert("hodd-unknown-field".into(), Value::Bool(true));
            assert!(decode(&extra).is_err(), "unknown field accepted at `{at}`");
            let keys: Vec<String> = sample
                .pointer(&at)
                .and_then(Value::as_object)
                .context("pointer names an object")?
                .keys()
                .cloned()
                .collect();
            for key in keys {
                let mut missing = sample.clone();
                missing
                    .pointer_mut(&at)
                    .and_then(Value::as_object_mut)
                    .context("pointer names an object")?
                    .remove(&key);
                assert!(
                    decode(&missing).is_err(),
                    "missing `{key}` accepted at `{at}`"
                );
            }
        }
        Ok(())
    }

    fn job(repository: RepoTarget, parent: Option<String>) -> Result<Job> {
        let rules = hodd_source::ExcludeRules {
            presets: vec![hodd_source::WINDOWS_SYSTEM_PRESET.into()],
            globs: vec!["*.tmp".into()],
            if_present: vec![".nobackup".into()],
            larger_than: Some(1),
            system_globs: vec!["/x/*".into()],
            host_paths: hodd_source::ExcludeHostPaths {
                system_root: Some("C:\\Windows".into()),
                profiles_directory: Some("C:\\Users".into()),
                profile_image_paths: vec!["C:\\Users\\a".into()],
            },
        };
        Ok(Job {
            verbosity: 1,
            run_id: "run".into(),
            repository,
            repository_id: "id".into(),
            master_key: MasterKey::new(Zeroizing::new([7; MASTER_KEY_LEN])),
            cache_dir: "cache".into(),
            roots: sample_roots()?,
            resolver: ResolverSpec::Live,
            excludes: ValidatedExcludes::try_from(rules)?,
            host: "host".into(),
            tags: vec![tags::HODD_TAG.into()],
            parent,
            artifacts: vec![Artifact {
                path: "root/x.bak".into(),
                size: 3,
            }],
            dry_run: false,
        })
    }

    #[test]
    fn every_job_shape_is_strict() -> Result<()> {
        let rest = crate::rest::RestOptions {
            http_connect_timeout: Some(std::time::Duration::from_secs(1)),
            ..crate::rest::RestOptions::default()
        };
        for (options, parent) in [
            (rest_target(rest)?, Some("parent".to_owned())),
            (rest_target(crate::rest::RestOptions::default())?, None),
            (RepoTarget::Local(std::path::absolute("local-repo")?), None),
        ] {
            assert_strict::<Job>(&serde_json::to_value(job(options, parent)?)?)?;
        }
        let mut shadow = serde_json::to_value(job(
            RepoTarget::Local(std::path::absolute("local-repo")?),
            None,
        )?)?;
        // Populated, so every nested object of the map is in the sample. Its roots are not
        // the job's: decoding accepts that, the worker's correspondence check refuses it.
        shadow["resolver"] = serde_json::json!({
            "kind": "shadow",
            "map": {
                "roots": [{ "drive": 67, "original": [[68]], "volume": 0, "rel": [] }],
                "drives": [{ "drive": 67, "volume": 0, "rel": [] }],
                "volumes": [{
                    "name": volume_name(),
                    "aliases": [],
                    "device": shadow_device(),
                }],
            },
        });
        assert_strict::<Job>(&shadow)
    }

    fn shadow_device() -> Vec<u16> {
        let device = format!(
            "{}HarddiskVolumeShadowCopy1\\",
            hodd_vss::path::SHADOW_DEVICE_NAMESPACE
        );
        device.encode_utf16().collect()
    }

    fn volume_name() -> Vec<u16> {
        r"\\?\Volume{11111111-0000-0000-0000-000000000000}\"
            .encode_utf16()
            .collect()
    }

    fn wide(paths: &[&str]) -> Vec<Vec<u16>> {
        paths.iter().map(|p| p.encode_utf16().collect()).collect()
    }

    #[test]
    fn a_shadow_map_must_register_exactly_the_job_roots() {
        let labels = wide(&[r"C:\", r"D:\Data"]);
        assert!(same_roots(&labels, &labels).is_ok());
        for (registered, why) in [
            (wide(&[r"C:\", r"D:\data"]), "spelling"),
            (wide(&[r"D:\Data", r"C:\"]), "order"),
            (wide(&[r"C:\"]), "a missing root"),
            (wide(&[r"C:\", r"D:\Data", r"E:\"]), "an extra root"),
            (wide(&[r"C:\", r"D:\"]), "a broader root"),
        ] {
            assert!(same_roots(&registered, &labels).is_err(), "{why}");
        }
    }

    /// The decoded sample above carries a map for another root list.
    #[test]
    fn the_worker_check_refuses_a_map_for_other_roots() -> Result<()> {
        let mut value = serde_json::to_value(job(
            RepoTarget::Local(std::path::absolute("local-repo")?),
            None,
        )?)?;
        let live: Job = serde_json::from_value(value.clone())?;
        assert!(live.check_resolver_roots().is_ok());
        value["resolver"] = serde_json::json!({
            "kind": "shadow",
            "map": { "roots": [{ "drive": 67, "original": [], "volume": 0, "rel": [] }],
                     "drives": [],
                     "volumes": [{ "name": volume_name(), "aliases": [], "device": shadow_device() }] },
        });
        let shadow: Job = serde_json::from_value(value)?;
        assert!(shadow.check_resolver_roots().is_err());
        Ok(())
    }

    /// A fully populated report: `status.json` embeds the same summary and artifact checks.
    pub(crate) fn worker_result() -> WorkerResult {
        WorkerResult {
            snapshot_id: Some("snap".into()),
            counts: Counts {
                parent_id: None,
                summary: Summary {
                    files_new: 1,
                    files_changed: 2,
                    files_unmodified: 3,
                    dirs_new: 4,
                    data_added: 5,
                    data_added_packed: 6,
                    total_files_processed: 7,
                    total_bytes_processed: 8,
                    error_count: 9,
                    unrepaired_trees: 0,
                },
                errors: vec!["e".into()],
                omitted_errors: 1,
            },
            artifacts: vec![
                ArtifactCheck {
                    path: "a".into(),
                    in_snapshot: true,
                    problem: None,
                },
                ArtifactCheck {
                    path: "b".into(),
                    in_snapshot: false,
                    problem: Some("missing".into()),
                },
            ],
        }
    }

    #[test]
    fn every_message_is_strict() -> Result<()> {
        for m in [
            Msg::Started {},
            Msg::Warning {
                message: "w".into(),
            },
            Msg::RepositoryWarning {
                warning: hodd_repo::RepositoryWarning::RecoveredRead {
                    message: "m".into(),
                },
            },
            Msg::RepositoryWarning {
                warning: hodd_repo::RepositoryWarning::CacheInitFailed {
                    message: "m".into(),
                },
            },
            Msg::RepositoryWarning {
                warning: hodd_repo::RepositoryWarning::CacheWriteFailed {
                    message: "m".into(),
                },
            },
            Msg::RepositoryWarning {
                warning: hodd_repo::RepositoryWarning::CacheMaintenanceFailed {
                    message: "m".into(),
                },
            },
            Msg::RepositoryWarning {
                warning: hodd_repo::RepositoryWarning::RestRetry {
                    message: "m".into(),
                },
            },
            Msg::Committed {
                snapshot_id: "abc".into(),
            },
            Msg::Notes {
                warnings: vec!["w".into()],
                last: true,
            },
            Msg::Counts(worker_result().counts),
            Msg::Result(worker_result()),
            Msg::Fatal {
                message: "x".into(),
            },
        ] {
            let value = serde_json::to_value(&m)?;
            assert_strict::<Msg>(&value).with_context(|| format!("{value}"))?;
        }
        Ok(())
    }
}
