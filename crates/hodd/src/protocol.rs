//! Supervisor <-> worker protocol (docs/design.md §6.1).
//!
//! The job goes to the worker's stdin as one JSON document (the password travels here,
//! never in argv or env). The worker answers with newline-delimited JSON [`Msg`]s on stdout.

use std::collections::BTreeMap;
use std::path::PathBuf;

use hodd_source::ExcludeRules;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub struct Job {
    pub run_id: String,
    pub repository: String,
    #[serde(default)]
    pub repository_options: BTreeMap<String, String>,
    pub password: String,
    pub cache_dir: Option<PathBuf>,
    /// Original roots, sorted, validated.
    pub roots: Vec<PathBuf>,
    pub resolver: ResolverSpec,
    pub excludes: ExcludeRules,
    pub host: String,
    /// Includes `hodd` and `hodd-run=<id>`.
    pub tags: Vec<String>,
    /// Explicit parent snapshot id; `None` = no parent (`force`).
    pub parent: Option<String>,
    /// Hook manifest files to look up in the committed tree.
    #[serde(default)]
    pub artifacts: Vec<Artifact>,
    /// Privileges the worker enables before walking (Windows).
    #[serde(default)]
    pub privileges: Vec<String>,
    #[serde(default)]
    pub dry_run: bool,
}

/// Where the worker reads from.
#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "kebab-case")]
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
pub struct Artifact {
    pub path: String,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ArtifactCheck {
    pub path: String,
    pub in_snapshot: bool,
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

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct WorkerResult {
    pub snapshot_id: Option<String>,
    pub parent_id: Option<String>,
    pub summary: Summary,
    /// First error messages (scan/read), at most 20.
    pub errors: Vec<String>,
    /// Number of additional scan/read messages omitted from the sample.
    #[serde(default)]
    pub omitted_errors: u64,
    pub warnings: Vec<String>,
    pub warning_count: u64,
    /// Roots that could not be read at all (Blocked): partial.
    pub blocked_roots: Vec<String>,
    pub artifacts: Vec<ArtifactCheck>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "type", rename_all = "kebab-case")]
#[allow(
    clippy::large_enum_variant,
    reason = "one Result message per run; boxing would only add noise at every use"
)]
pub enum Msg {
    /// Repository opened, walk starting.
    Started,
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
    fn msg_lines_roundtrip() {
        for m in [
            Msg::Started,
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
}
