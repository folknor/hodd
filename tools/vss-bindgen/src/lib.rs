//! Generator for `crates/hodd-vss/src/win/sys/bindings.rs` and
//! `crates/hodd-vss/src/hresult_names.rs`. See `docs/design-vss.md` §2.2.

use std::path::{Path, PathBuf};
use std::process::Command;

pub const FILTERS: &[&str] = &[
    // VSS requester
    "CreateVssBackupComponentsInternal",
    "VssFreeSnapshotPropertiesInternal",
    "IVssBackupComponents",
    "IVssAsync",
    "IVssExamineWriterMetadata::GetIdentity",
    "VSS_SNAPSHOT_PROP",
    "VSS_OBJECT_TYPE",
    "VSS_BACKUP_TYPE",
    "VSS_SNAPSHOT_CONTEXT",
    "VSS_WRITER_STATE",
    "VSS_S_ASYNC_PENDING",
    "VSS_S_ASYNC_FINISHED",
    "VSS_S_ASYNC_CANCELLED",
    // VSS_E_* used by the name table and the retry/error classification.
    "VSS_E_BAD_STATE",
    "VSS_E_UNEXPECTED",
    "VSS_E_PROVIDER_VETO",
    "VSS_E_OBJECT_NOT_FOUND",
    "VSS_E_VOLUME_NOT_SUPPORTED",
    "VSS_E_VOLUME_NOT_SUPPORTED_BY_PROVIDER",
    "VSS_E_UNEXPECTED_PROVIDER_ERROR",
    "VSS_E_MAXIMUM_NUMBER_OF_VOLUMES_REACHED",
    "VSS_E_FLUSH_WRITES_TIMEOUT",
    "VSS_E_HOLD_WRITES_TIMEOUT",
    "VSS_E_UNEXPECTED_WRITER_ERROR",
    "VSS_E_SNAPSHOT_SET_IN_PROGRESS",
    "VSS_E_MAXIMUM_NUMBER_OF_SNAPSHOTS_REACHED",
    "VSS_E_WRITER_INFRASTRUCTURE",
    "VSS_E_WRITER_NOT_RESPONDING",
    "VSS_E_INSUFFICIENT_STORAGE",
    "VSS_E_VOLUME_NOT_LOCAL",
    "VSS_E_WRITERERROR_INCONSISTENTSNAPSHOT",
    "VSS_E_WRITERERROR_OUTOFRESOURCES",
    "VSS_E_WRITERERROR_TIMEOUT",
    "VSS_E_WRITERERROR_RETRYABLE",
    "VSS_E_WRITERERROR_NONRETRYABLE",
    "VSS_E_WRITERERROR_RECOVERY_FAILED",
    "VSS_E_WRITERERROR_PARTIAL_FAILURE",
    "VSS_E_WRITER_STATUS_NOT_AVAILABLE",
    "VSS_E_UNSELECTED_VOLUME",
    "VSS_E_NOT_SUPPORTED",
    // COM
    "CoInitializeEx",
    "CoUninitialize",
    "CoInitializeSecurity",
    "COINIT_MULTITHREADED",
    "RPC_C_AUTHN_LEVEL_PKT_PRIVACY",
    "RPC_C_IMP_LEVEL_IDENTIFY",
    "EOAC_NONE",
    "RPC_E_TOO_LATE",
    "RPC_E_CHANGED_MODE",
    "E_ACCESSDENIED",
    "E_FAIL",
    "E_POINTER",
    "S_OK",
    "S_FALSE",
    // files and volumes
    "CreateFileW",
    "CloseHandle",
    "INVALID_HANDLE_VALUE",
    "OPEN_EXISTING",
    "FILE_SHARE_READ",
    "FILE_SHARE_WRITE",
    "FILE_SHARE_DELETE",
    "GetFileInformationByHandleEx",
    "FileAttributeTagInfo",
    "FILE_ATTRIBUTE_TAG_INFO",
    "FILE_ATTRIBUTE_REPARSE_POINT",
    "IO_REPARSE_TAG_MOUNT_POINT",
    "DeviceIoControl",
    "FSCTL_GET_REPARSE_POINT",
    "MAXIMUM_REPARSE_DATA_BUFFER_SIZE",
    "GetFinalPathNameByHandleW",
    "VOLUME_NAME_GUID",
    "FILE_FLAG_BACKUP_SEMANTICS",
    "FILE_FLAG_OPEN_REPARSE_POINT",
    "GetDriveTypeW",
    "DRIVE_REMOTE",
    "FindFirstVolumeMountPointW",
    "FindNextVolumeMountPointW",
    "FindVolumeMountPointClose",
    "GetVolumeNameForVolumeMountPointW",
    "ERROR_NO_MORE_FILES",
    // process
    "IsWow64Process2",
    "GetCurrentProcess",
    "IMAGE_FILE_MACHINE_UNKNOWN",
];

/// Workspace root (two levels above this crate's manifest).
///
/// Intentionally targets the checkout Cargo is compiling and uses that toolchain's `rustfmt`;
/// the design accepts version-dependent formatting output.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .nth(2)
        .expect("workspace root")
        .to_path_buf()
}

pub fn bindings_path() -> PathBuf {
    workspace_root().join("crates/hodd-vss/src/win/sys/bindings.rs")
}

pub fn names_path() -> PathBuf {
    workspace_root().join("crates/hodd-vss/src/hresult_names.rs")
}

/// Generates and formats the bindings and the derived portable HRESULT table.
pub fn generate(bindings: &Path, names: &Path) {
    let root = workspace_root();
    windows_bindgen::builder()
        .output(bindings)
        .filters(FILTERS)
        .write();
    format_generated(&root, bindings);
    let text = std::fs::read_to_string(bindings).expect("read generated bindings");
    std::fs::write(names, names_table(&text)).expect("write hresult names");
    format_generated(&root, names);
}

// Bindgen's own rustfmt pass is best effort. Apply the workspace settings explicitly
// and report failures even when generating into the drift test's temporary directory.
fn format_generated(root: &Path, path: &Path) {
    let mut cmd = Command::new("rustfmt");
    // Match the edition used by the pinned windows-bindgen's formatter.
    cmd.args(["--edition", "2024"]);
    let config = [".rustfmt.toml", "rustfmt.toml"]
        .into_iter()
        .map(|name| root.join(name))
        .find(|path| path.exists());
    if let Some(config) = config {
        cmd.arg("--config-path").arg(config);
    }
    let status = cmd.arg(path).status().expect("run rustfmt");
    assert!(
        status.success(),
        "rustfmt failed on {} using the configuration from {}",
        path.display(),
        root.display()
    );
}

const NAME_PREFIXES: &[&str] = &["VSS_E_", "VSS_S_", "E_", "RPC_E_"];

/// Extracts `pub const NAME: windows_core::HRESULT = windows_core::HRESULT(0x...u32 as _);`
/// declarations for the name table, plus the constants used by portable code.
pub fn names_table(bindings: &str) -> String {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut writer_states = Vec::new();
    // rustfmt may wrap a declaration over several lines; split on statements instead.
    for item in bindings.split(';') {
        let item = item.split_whitespace().collect::<Vec<_>>().join(" ");
        let Some(rest) = item.rsplit_once("pub const ").map(|(_, r)| r) else {
            continue;
        };
        let Some((name, rest)) = rest.split_once(':') else {
            continue;
        };
        if name.starts_with("VSS_WS_") && name != "VSS_WS_COUNT" {
            let (_, value) = rest.split_once('=').expect("writer state value");
            writer_states.push((name.to_owned(), value.trim().to_owned()));
            continue;
        }
        if !NAME_PREFIXES.iter().any(|p| name.starts_with(p)) && name != "S_OK" && name != "S_FALSE"
        {
            continue;
        }
        if !rest.contains("HRESULT(") {
            continue;
        }
        let Some(value) = rest
            .split("HRESULT(")
            .nth(1)
            .and_then(|v| v.split(')').next())
        else {
            continue;
        };
        let value = value.trim().trim_end_matches(" as _").trim();
        entries.push((name.to_owned(), value.to_owned()));
    }
    entries.sort();
    writer_states.sort();
    let mut out = String::from(
        "// Generated by tools/vss-bindgen from the selected bindings. Do not edit.\n\n",
    );
    for (name, value) in writer_states {
        out.push_str(&format!("pub(crate) const {name}: i32 = {value};\n"));
    }
    out.push('\n');
    let mut table = String::from("pub(crate) const NAMES: &[(i32, &str)] = &[\n");
    for (name, value) in entries {
        let value = if value.ends_with("u32") {
            format!("{value} as i32")
        } else {
            value
        };
        if matches!(
            name.as_str(),
            "S_OK" | "VSS_E_SNAPSHOT_SET_IN_PROGRESS" | "VSS_E_WRITERERROR_RETRYABLE"
        ) {
            out.push_str(&format!("pub(crate) const {name}: i32 = {value};\n"));
            table.push_str(&format!("    ({name}, \"{name}\"),\n"));
        } else {
            table.push_str(&format!("    ({value}, \"{name}\"),\n"));
        }
    }
    out.push('\n');
    out.push_str(&table);
    out.push_str("];\n");
    out
}
