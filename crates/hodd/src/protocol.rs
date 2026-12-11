//! Supervisor <-> worker protocol (docs/design.md §6.1).
//!
//! The job goes to the worker's stdin as one JSON document (the password travels here,
//! never in argv or env). The worker answers with newline-delimited JSON [`Msg`]s on stdout.

use std::fmt;
use std::path::PathBuf;

use hodd_source::ValidatedExcludes;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroizing;

use crate::exit::Exit;
use crate::repo::BackendOptions;

/// Bump when the supervisor and worker can no longer safely interpret each other's messages.
pub const VERSION: u32 = 4;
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

/// The repository password as bytes, wiped when dropped and redacted in debug output.
/// On the wire it is a JSON array of byte values, so non-UTF-8 passwords survive.
pub struct Password(Zeroizing<Vec<u8>>);

impl Password {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(Zeroizing::new(bytes))
    }
}

impl AsRef<[u8]> for Password {
    fn as_ref(&self) -> &[u8] {
        &self.0
    }
}

impl fmt::Debug for Password {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[redacted]")
    }
}

impl Serialize for Password {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        self.0.as_slice().serialize(serializer)
    }
}

impl<'de> Deserialize<'de> for Password {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_seq(PasswordVisitor)
    }
}

/// Collects the bytes so that every buffer outgrown on the way is wiped: growth copies
/// into a new zeroizing buffer and drops the old one, instead of letting `Vec` reallocate.
struct PasswordVisitor;

impl<'de> serde::de::Visitor<'de> for PasswordVisitor {
    type Value = Password;

    fn expecting(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("a sequence of password bytes")
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Password, A::Error> {
        let mut bytes = Zeroizing::new(Vec::with_capacity(seq.size_hint().unwrap_or(0).max(64)));
        while let Some(byte) = seq.next_element::<u8>()? {
            if bytes.len() == bytes.capacity() {
                let mut grown = Zeroizing::new(Vec::with_capacity(bytes.capacity() * 2));
                grown.extend_from_slice(&bytes);
                bytes = grown;
            }
            bytes.push(byte);
        }
        Ok(Password(bytes))
    }
}

/// Deliberately not `Clone`: the password should exist once per process.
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
    /// Typed and validated at config load (docs/design.md §4).
    pub repository_options: BackendOptions,
    pub password: Password,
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
    /// Each original root read from another directory (the Linux fake provider of the
    /// end-to-end tests; never produced on Windows).
    Prefix { maps: Vec<(PathBuf, PathBuf)> },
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

/// Why the worker gave up.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FatalKind {
    WrongPassword,
    RepoMissing,
    Other,
}

impl From<FatalKind> for Exit {
    fn from(kind: FatalKind) -> Self {
        match kind {
            FatalKind::WrongPassword => Self::WrongPassword,
            FatalKind::RepoMissing => Self::RepoMissing,
            FatalKind::Other => Self::Fatal,
        }
    }
}

impl FatalKind {
    /// Project an open error onto the fatal reasons the worker can report.
    pub fn from_exit(exit: Exit) -> Self {
        match exit {
            Exit::WrongPassword => Self::WrongPassword,
            Exit::RepoMissing => Self::RepoMissing,
            Exit::Fatal
            | Exit::Ok
            | Exit::Partial
            | Exit::Locked
            | Exit::Timeout
            | Exit::HookAbort
            | Exit::VssFailed
            | Exit::Interrupted => Self::Other,
        }
    }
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
    Fatal { kind: FatalKind, message: String },
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn fatal_kind_roundtrip() {
        for kind in [
            FatalKind::WrongPassword,
            FatalKind::RepoMissing,
            FatalKind::Other,
        ] {
            assert_eq!(FatalKind::from_exit(Exit::from(kind)), kind);
        }
    }

    #[test]
    fn resolver_specs_roundtrip() {
        for r in [
            ResolverSpec::Live,
            ResolverSpec::Shadow {
                map: hodd_vss::path::ShadowMap::default(),
            },
            ResolverSpec::Prefix {
                maps: vec![("/a".into(), "/b".into())],
            },
        ] {
            let text = serde_json::to_string(&r).unwrap();
            let back: ResolverSpec = serde_json::from_str(&text).unwrap();
            assert_eq!(format!("{back:?}"), format!("{r:?}"));
        }
    }

    #[test]
    fn job_roundtrip_and_required_fields() {
        let job = Job {
            protocol_version: VERSION,
            release: RELEASE.into(),
            verbosity: 2,
            run_id: "run".into(),
            repository: "local-repo".into(),
            repository_options: BackendOptions::Rest(crate::rest::RestOptions::default()),
            password: Password::new(b"exa\xffmple".to_vec()),
            cache_dir: "cache".into(),
            roots: vec!["root".into()],
            resolver: ResolverSpec::Live,
            excludes: ValidatedExcludes::try_from(hodd_source::ExcludeRules::default()).unwrap(),
            host: "host".into(),
            tags: vec![tags::HODD_TAG.into()],
            parent: None,
            artifacts: Vec::new(),
            dry_run: false,
        };
        let debug = format!("{job:?}");
        assert!(debug.contains("password: [redacted]"), "{debug}");
        let value = serde_json::to_value(&job).unwrap();
        let decoded: Job = serde_json::from_value(value.clone()).unwrap();
        assert_eq!(decoded.password.as_ref(), b"exa\xffmple");
        assert_eq!(serde_json::to_value(decoded).unwrap(), value);

        let mut local = value.clone();
        local["repository-options"] =
            serde_json::to_value(BackendOptions::Local(crate::repo::LocalOptions {
                post_create_command: Some("notify".into()),
                post_delete_command: None,
            }))
            .unwrap();
        let decoded: Job = serde_json::from_value(local.clone()).unwrap();
        assert_eq!(serde_json::to_value(decoded).unwrap(), local);

        let mut untyped = value.clone();
        untyped["repository-options"] = serde_json::json!({ "timeout": "10s" });
        assert!(serde_json::from_value::<Job>(untyped).is_err());
        let mut string_password = value.clone();
        string_password["password"] = serde_json::json!("example");
        assert!(serde_json::from_value::<Job>(string_password).is_err());

        for field in value.as_object().unwrap().keys() {
            let mut incomplete = value.clone();
            incomplete.as_object_mut().unwrap().remove(field);
            assert!(
                serde_json::from_value::<Job>(incomplete).is_err(),
                "{field}"
            );
        }
        let mut with_unknown = value;
        with_unknown["privileges"] = serde_json::json!([]);
        assert!(serde_json::from_value::<Job>(with_unknown).is_err());
    }

    #[test]
    fn msg_lines_roundtrip() {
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
                kind: FatalKind::WrongPassword,
                message: "x".into(),
            },
        ] {
            let line = serde_json::to_string(&m).unwrap();
            assert!(!line.contains('\n'));
            assert_eq!(serde_json::from_str::<Msg>(&line).unwrap(), m);
        }
    }

    #[test]
    fn msg_rejects_unknown_fields_and_missing_omitted_errors() {
        let mut value = serde_json::to_value(Msg::Result(WorkerResult::default())).unwrap();
        value["extra"] = serde_json::json!(true);
        assert!(serde_json::from_value::<Msg>(value.clone()).is_err());
        let fields = value.as_object_mut().unwrap();
        fields.remove("extra");
        fields.remove("omitted_errors");
        assert!(serde_json::from_value::<Msg>(value).is_err());
        assert!(serde_json::from_str::<Msg>(r#"{"type":"started","extra":true}"#).is_err());
    }
}
