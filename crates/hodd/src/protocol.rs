//! Supervisor <-> worker protocol.
//!
//! The job goes to the worker's stdin as one JSON document (the repository master key
//! travels here, never in argv or env). The supervisor alone unlocks the repository
//! with the password. The worker opens with the key, authenticates the config and checks
//! the expected repository ID. Both the protocol version and release must match.
//! The worker answers with newline-delimited JSON [`Msg`]s on stdout.

use std::fmt;
use std::io::{self, Write};
use std::path::PathBuf;

use hodd_source::ValidatedExcludes;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroizing;

use crate::repo::BackendOptions;

/// Count the JSON bytes without retaining any of them, then serialize into a
/// fixed slice so growth cannot leave repository key bytes in a freed allocation.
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

/// Wipe the encoded master key before closing stdin and letting the worker proceed.
pub(crate) fn write_job<T: AsRef<[u8]> + zeroize::Zeroize>(
    mut stdin: impl Write,
    encoded: Zeroizing<T>,
) -> io::Result<()> {
    let result = stdin.write_all(encoded.as_ref());
    drop(encoded);
    result
}

/// Bump when the supervisor and worker can no longer safely interpret each other's messages.
pub const VERSION: u32 = 6;
// The package version catches release skew. Distinguishing rebuilds of the same
// release needs an identifier embedded by the build; the executable path can already
// point at its replacement.
pub const RELEASE: &str = env!("CARGO_PKG_VERSION");

/// Tags shared by run creation, reconciliation and parent selection.
pub(crate) mod tags {
    pub const HODD_TAG: &str = "hodd";
    pub const RUN_TAG_PREFIX: &str = "hodd-run=";

    pub fn run_tag(id: &str) -> String {
        format!("{RUN_TAG_PREFIX}{id}")
    }

    pub fn run_id_of(tag: &str) -> Option<&str> {
        tag.strip_prefix(RUN_TAG_PREFIX)
    }
}

/// The repository master key the supervisor's open recovered, wiped when dropped and
/// redacted in debug output. The worker opens with it, so every key derivation from the
/// password happens in the supervisor's one password open and the password never
/// reaches the worker. It is a
/// stronger secret than the password: it needs no key file and survives key rotation.
/// On the wire it is a JSON array of exactly 64 byte values, decoded straight into the
/// wiped buffer.
pub struct MasterKey(Zeroizing<[u8; 64]>);

impl MasterKey {
    pub fn new(bytes: Zeroizing<[u8; 64]>) -> Self {
        Self(bytes)
    }

    pub fn bytes(&self) -> &[u8; 64] {
        &self.0
    }
}

impl fmt::Debug for MasterKey {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl Serialize for MasterKey {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.as_slice().serialize(serializer)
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
        f.write_str("a sequence of 64 master key bytes")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<MasterKey, A::Error> {
        let mut bytes = Zeroizing::new([0u8; 64]);
        for (i, slot) in bytes.iter_mut().enumerate() {
            *slot = seq
                .next_element::<u8>()?
                .ok_or_else(|| serde::de::Error::invalid_length(i, &self))?;
        }
        if seq.next_element::<u8>()?.is_some() {
            return Err(serde::de::Error::invalid_length(65, &self));
        }
        Ok(MasterKey(bytes))
    }
}

/// Deliberately not `Clone`: the master key should exist once per process.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct Job {
    pub protocol_version: u32,
    pub release: String,
    pub verbosity: u8,
    pub run_id: String,
    // Require a different key so legacy workers reject the job before opening the repo.
    #[serde(rename = "repository-url")]
    pub repository: String,
    /// The id the supervisor's open found and the journal is bound to. The worker opens
    /// the URL again and refuses a repository with another id.
    pub repository_id: String,
    /// Typed and validated at config load.
    pub repository_options: BackendOptions,
    pub master_key: MasterKey,
    pub cache_dir: PathBuf,
    /// Original roots, sorted, validated.
    pub roots: Vec<PathBuf>,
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

/// Where the worker reads from.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case", deny_unknown_fields)]
pub enum ResolverSpec {
    /// Live volume (`vss = "off"` / `"preferred"` fallback).
    Live,
    /// Through the VSS shadow devices: `SnapshotSet::map()` of the supervisor's set. The
    /// devices exist while the supervisor holds the set.
    Shadow { map: hodd_vss::path::ShadowMap },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Artifact {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactCheck {
    pub path: String,
    pub in_snapshot: bool,
    // Also stored in status.json, where older reports can omit the field.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub problem: Option<String>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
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
    // Also stored in status.json, including reports written before this counter existed.
    #[serde(default, skip_serializing_if = "is_zero")]
    pub unrepaired_trees: u64,
}

#[allow(clippy::trivially_copy_pass_by_ref)] // serde passes a reference
const fn is_zero(n: &u64) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct WorkerResult {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub snapshot_id: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub parent_id: Option<String>,
    pub summary: Summary,
    /// The worker's bounded sample of scan/read errors, in encounter order.
    pub errors: Vec<String>,
    /// Number of additional scan/read messages omitted from the sample.
    pub omitted_errors: u64,
    /// The parent warning, if any, then one line per kind of walk note (count, samples).
    pub warnings: Vec<String>,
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
    /// A repository event, sent immediately so it can survive worker termination.
    RepositoryWarning {
        warning: hodd_repo::RepositoryWarning,
    },
    /// The snapshot file has been saved. Sent before anything else that could fail.
    Committed { snapshot_id: String },
    /// Final report.
    Result(WorkerResult),
    /// The worker failed before committing.
    Fatal { message: String },
}

#[cfg(test)]
mod tests {
    use anyhow::{Context, Result};

    use super::*;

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

    #[test]
    fn job_roundtrip_and_required_fields() -> Result<()> {
        #[expect(clippy::cast_possible_truncation, reason = "i < 64 in the loop")]
        const KEY: [u8; 64] = {
            let mut key = [0u8; 64];
            let mut i = 0;
            while i < 64 {
                key[i] = i as u8 + 1;
                i += 1;
            }
            key
        };
        let job = Job {
            protocol_version: VERSION,
            release: RELEASE.into(),
            verbosity: 2,
            run_id: "run".into(),
            repository: "local-repo".into(),
            repository_id: "id".into(),
            repository_options: BackendOptions::Rest(crate::rest::RestOptions::default()),
            master_key: MasterKey::new(Zeroizing::new(KEY)),
            cache_dir: "cache".into(),
            roots: vec!["root".into()],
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
        let value = serde_json::to_value(&job)?;
        let encoded = encode_job(&job)?;
        let decoded: Job = serde_json::from_slice(&encoded)?;
        assert_eq!(decoded.master_key.bytes(), &KEY);
        assert_eq!(serde_json::to_value(decoded)?, value);

        let mut local = value.clone();
        local["repository-options"] =
            serde_json::to_value(BackendOptions::Local(crate::repo::LocalOptions::default()))?;
        let decoded: Job = serde_json::from_value(local.clone())?;
        assert_eq!(serde_json::to_value(decoded)?, local);

        let mut untyped = value.clone();
        untyped["repository-options"] = serde_json::json!({ "timeout": "10s" });
        assert!(serde_json::from_value::<Job>(untyped).is_err());
        // Only exactly 64 bytes decode: not a string, not one byte short or over.
        for bad in [
            serde_json::json!("example"),
            serde_json::json!(&KEY[..63]),
            serde_json::json!([KEY.as_slice(), &[1]].concat()),
        ] {
            let mut bad_key = value.clone();
            bad_key["master-key"] = bad;
            assert!(serde_json::from_value::<Job>(bad_key).is_err());
        }

        for field in value.as_object().context("job is an object")?.keys() {
            let mut incomplete = value.clone();
            incomplete
                .as_object_mut()
                .context("job is an object")?
                .remove(field);
            assert!(
                serde_json::from_value::<Job>(incomplete).is_err(),
                "{field}"
            );
        }
        let mut with_unknown = value;
        with_unknown["privileges"] = serde_json::json!([]);
        assert!(serde_json::from_value::<Job>(with_unknown).is_err());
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
                warning: hodd_repo::RepositoryWarning::CacheWriteFailed,
            },
            Msg::RepositoryWarning {
                warning: hodd_repo::RepositoryWarning::RestRetry,
            },
            Msg::Committed {
                snapshot_id: "abc".into(),
            },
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

    #[test]
    fn msg_rejects_unknown_fields_and_missing_omitted_errors() -> Result<()> {
        let mut value = serde_json::to_value(Msg::Result(WorkerResult::default()))?;
        value["extra"] = serde_json::json!(true);
        assert!(serde_json::from_value::<Msg>(value.clone()).is_err());
        let fields = value.as_object_mut().context("message is an object")?;
        fields.remove("extra");
        fields.remove("omitted_errors");
        assert!(serde_json::from_value::<Msg>(value).is_err());
        assert!(serde_json::from_str::<Msg>(r#"{"type":"started","extra":true}"#).is_err());
        Ok(())
    }
}
