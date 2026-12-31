//! Generator for `crates/hodd-vss/src/win/sys/bindings.rs` and
//! `crates/hodd-vss/src/hresult_names.rs`. Regenerate with `brokkr run vss-bindgen`.
//! The checked-in output lets hodd-vss build without bindgen and puts API changes
//! in review. The portable names and constants come from the same metadata as
//! the Windows bindings, so portable code can share their values without COM.
//! Keep `windows-bindgen` and `windows-core` on the same release in the workspace.

use std::path::{Path, PathBuf};
use std::process::Command;

/// Named HRESULTs used by portable code. Other HRESULTs only need display names.
const PORTABLE: &[&str] = &[
    "S_OK",
    "VSS_E_SNAPSHOT_SET_IN_PROGRESS",
    "VSS_E_WRITERERROR_RETRYABLE",
];

/// Generate the requester interfaces from Win32 metadata with `windows-core` as
/// their runtime. Plain file, volume and process APIs share `windows-sys` declarations
/// and handle types with the rest of the workspace. The `generated-imports` text
/// rule holds the generated imports to `vssapi.dll` and `ole32.dll`. The generator
/// also selects the named portable HRESULTs.
pub const FILTERS: &[&str] = &[
    // VSS requester
    "CreateVssBackupComponentsInternal",
    "VssFreeSnapshotPropertiesInternal",
    "IVssBackupComponents",
    "IVssAsync",
    // An interface reached only through another method's signature gets a name-only
    // declaration. Select GetIdentity explicitly for the writer inventory.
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
    "VSS_E_MAXIMUM_NUMBER_OF_SNAPSHOTS_REACHED",
    "VSS_E_WRITER_INFRASTRUCTURE",
    "VSS_E_WRITER_NOT_RESPONDING",
    "VSS_E_INSUFFICIENT_STORAGE",
    "VSS_E_VOLUME_NOT_LOCAL",
    "VSS_E_WRITERERROR_INCONSISTENTSNAPSHOT",
    "VSS_E_WRITERERROR_OUTOFRESOURCES",
    "VSS_E_WRITERERROR_TIMEOUT",
    "VSS_E_WRITERERROR_NONRETRYABLE",
    "VSS_E_WRITERERROR_RECOVERY_FAILED",
    "VSS_E_WRITERERROR_PARTIAL_FAILURE",
    "VSS_E_WRITER_STATUS_NOT_AVAILABLE",
    "VSS_E_UNSELECTED_VOLUME",
    "VSS_E_NOT_SUPPORTED",
    "VSS_E_NESTED_VOLUME_LIMIT",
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
    "S_FALSE",
];

/// Finds the workspace manifest above this tool regardless of the current directory.
pub fn workspace_root() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .ancestors()
        .find(|dir| {
            std::fs::read_to_string(dir.join("Cargo.toml"))
                .is_ok_and(|manifest| manifest.lines().any(|line| line.trim() == "[workspace]"))
        })
        .expect("find workspace Cargo.toml above vss-bindgen")
        .to_path_buf()
}

// Read the quoted edition key from the workspace's [workspace.package] table.
// Keep the accepted manifest shape explicit so a layout change fails at generation.
fn workspace_edition(root: &Path) -> String {
    let manifest =
        std::fs::read_to_string(root.join("Cargo.toml")).expect("read workspace Cargo.toml");
    manifest
        .lines()
        .map(str::trim)
        .skip_while(|line| *line != "[workspace.package]")
        .skip(1)
        .take_while(|line| !line.starts_with('['))
        .filter_map(|line| line.split_once('='))
        .find(|(key, _)| key.trim() == "edition")
        .and_then(|(_, value)| value.trim().strip_prefix('"'))
        .and_then(|value| value.split_once('"'))
        .map(|(edition, _)| edition.to_owned())
        .expect("find quoted edition in [workspace.package]")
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
    let edition = workspace_edition(&root);
    windows_bindgen::builder()
        .output(bindings)
        .filters(FILTERS.iter().chain(PORTABLE))
        .write();
    format_generated(&root, &edition, bindings);
    let text = std::fs::read_to_string(bindings).expect("read generated bindings");
    std::fs::write(names, names_table(&text)).expect("write hresult names");
    format_generated(&root, &edition, names);
}

// Bindgen's own rustfmt pass is best effort. Apply the workspace settings explicitly
// and report failures even when generating into the drift test's temporary directory.
fn format_generated(root: &Path, edition: &str, path: &Path) {
    let mut cmd = Command::new("rustfmt");
    cmd.args(["--edition", edition]);
    let config = [".rustfmt.toml", "rustfmt.toml"]
        .into_iter()
        .map(|name| root.join(name))
        .find(|path| path.exists());
    if let Some(config) = config {
        cmd.arg("--config-path").arg(config);
    }
    let status = cmd.arg(path).status().unwrap_or_else(|e| {
        panic!(
            "could not run rustfmt on {}: {e}; install rustfmt for the active toolchain",
            path.display()
        )
    });
    assert!(
        status.success(),
        "rustfmt failed on {} using the configuration from {}",
        path.display(),
        root.display()
    );
}

const NAME_PREFIXES: &[&str] = &["VSS_E_", "VSS_S_", "E_", "RPC_E_"];

// The table is read from the emitted bindings, not from the Win32 metadata, so it holds the
// values hodd compiles. Metadata access would need windows-default and windows-metadata as
// direct dependencies, in step with bindgen, for the same output. A bindgen output change
// fails here: a declaration of another form panics, and so does a selected name that is
// missing or appears twice.
/// Extracts `pub const NAME: windows_core::HRESULT = windows_core::HRESULT(0x..._u32 as _);`
/// declarations for the name table, plus the constants used by portable code.
pub fn names_table(bindings: &str) -> String {
    let mut entries: Vec<(String, String)> = Vec::new();
    let mut writer_states = Vec::new();
    let mut writer_state_count = None;
    // rustfmt may wrap a declaration over several lines; split on statements instead.
    for item in bindings.split(';') {
        let item = item.split_whitespace().collect::<Vec<_>>().join(" ");
        let Some(rest) = item.rsplit_once("pub const ").map(|(_, r)| r) else {
            continue;
        };
        let Some((name, rest)) = rest.split_once(':') else {
            continue;
        };
        if name.starts_with("VSS_WS_") {
            let (_, value) = rest.split_once('=').expect("writer state value");
            let value = value.trim();
            if name == "VSS_WS_COUNT" {
                writer_state_count = Some(value.parse::<usize>().expect("numeric VSS_WS_COUNT"));
            } else {
                writer_states.push((name.to_owned(), value.to_owned()));
            }
            continue;
        }
        if !is_named_hresult(name) {
            continue;
        }
        let Some(initializer) = rest.trim().strip_prefix("windows_core::HRESULT = ") else {
            continue;
        };
        let value = hresult_literal(initializer)
            .unwrap_or_else(|| panic!("unexpected form of HRESULT {name}: {initializer}"));
        assert!(
            entries.iter().all(|(found, _)| found != name),
            "HRESULT {name} is declared twice in bindgen output"
        );
        entries.push((name.to_owned(), value.to_owned()));
    }
    let selected_names = FILTERS
        .iter()
        .chain(PORTABLE)
        .filter(|name| is_named_hresult(name));
    for &name in selected_names {
        assert!(
            entries.iter().any(|(found, _)| found == name),
            "missing HRESULT {name} in bindgen output"
        );
    }
    assert_eq!(
        Some(writer_states.len()),
        writer_state_count,
        "incomplete writer states in bindgen output"
    );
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
        let value = format!("{value}.cast_signed()");
        if PORTABLE.contains(&name.as_str()) {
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

/// The `0x..._u32` literal of an initializer that consists of nothing else.
fn hresult_literal(initializer: &str) -> Option<&str> {
    let literal = initializer
        .strip_prefix("windows_core::HRESULT(")?
        .strip_suffix(" as _)")?;
    let digits = literal.strip_prefix("0x")?.strip_suffix("_u32")?;
    u32::from_str_radix(digits, 16).ok()?;
    Some(literal)
}

fn is_named_hresult(name: &str) -> bool {
    NAME_PREFIXES.iter().any(|prefix| name.starts_with(prefix))
        || matches!(name, "S_OK" | "S_FALSE")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_a_plain_hresult_literal_is_accepted() {
        assert_eq!(
            hresult_literal("windows_core::HRESULT(0x80042301_u32 as _)"),
            Some("0x80042301_u32")
        );
        for other in [
            "windows_core::HRESULT(-2147212543)",
            "windows_core::HRESULT(0x80042301_u32 as u16 as _)",
            "windows_core::HRESULT(0x180042301_u32 as _)",
            "windows_core::HRESULT(0x1_u32 as _).other()",
            "OTHER",
        ] {
            assert_eq!(hresult_literal(other), None, "{other}");
        }
    }
}
