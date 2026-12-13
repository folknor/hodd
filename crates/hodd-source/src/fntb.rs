//! `HKLM\SYSTEM\CurrentControlSet\Control\BackupRestore\FilesNotToBackup` for the `windows-system` preset. Pure: the registry is read by the caller on
//! Windows; this module turns the raw `REG_MULTI_SZ` data into hodd exclude globs and is
//! tested on Linux.
//!
//! Entry syntax (Microsoft, "Registry Keys and Values for Backup and Restore"): a path, optionally ending in a
//! wildcard file name (`*`, `*.*`, `*.tmp`), optionally followed by ` /s` for "and in all
//! subdirectories". Only supported machine variables are expanded. A path without a
//! drive (`\Pagefile.sys`) applies to every volume.
//! Microsoft's registry reference allows the final component to name a file or directory
//! and to contain wildcards. A matched directory is pruned with its contents. `/s`
//! broadens where that final component is matched.
//!
//! Mapping to globs (glob syntax as compiled by [`crate::ExcludeSet`], ASCII case folded,
//! `\` separators):
//!
//! - `dir\* /s`, `dir\*.* /s` → `dir\**` (the directory itself is kept, as an empty dir);
//! - `dir\*.tmp /s` → `dir\**\*.tmp`;
//! - `dir\*.tmp` → `dir\*.tmp` (`*` does not cross a separator); `*.*` → `*`;
//! - `\x` → `?:\x` (any drive);
//! - hodd's `$UserProfile$\x` mapping uses `<ProfilesDirectory>\*\x` and a literal anchor
//!   for each additional local profile directory;
//! - glob metacharacters that are literal in Windows names (`[ ] { }`) are escaped as
//!   character classes; `?` and `*` keep their wildcard meaning.

use std::collections::HashSet;

use hodd_vss::path::{is_drive, split_drive_absolute};

use crate::excludes::{
    ExcludeHostPaths, FILES_NOT_TO_BACKUP, RejectedAnchor, escape_glob, local_directory,
};

/// The machine folders behind the `%VAR%` names an entry may use, resolved by the caller
/// from the host's own records (the Windows directory and the shell's known folders), never
/// from the process environment: under Task Scheduler that environment is whatever the task
/// inherited, and a per-user variable there names SYSTEM's profile, not the user an entry was
/// written for. Per-user variables (`%UserProfile%`, `%AppData%`, `%Temp%`, ...) are not
/// expanded at all; `$UserProfile$` is hodd's per-profile form.
///
/// The names have native 64-bit meaning: `%ProgramFiles%` and `%ProgramW6432%` both name
/// `program_files`, `%ProgramFiles(x86)%` names `program_files_x86`. `SystemRoot` and
/// `windir` come from [`ExcludeHostPaths::system_root`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MachineFolders {
    /// The drive holding Windows, as `D:`.
    pub system_drive: Option<String>,
    pub program_data: Option<String>,
    pub program_files: Option<String>,
    pub program_files_x86: Option<String>,
}

impl MachineFolders {
    /// `SystemDrive` derived from a raw Windows directory (`D:\Windows`, or a drive root).
    /// `None` unless the path is drive-absolute.
    #[must_use]
    pub fn system_drive_of(windows_directory: &str) -> Option<String> {
        split_drive_absolute(windows_directory).map(|(drive, _)| drive.to_owned())
    }
}

/// Why a `%NAME%` reference did not expand.
enum Unexpanded {
    Unsupported(String),
    Unavailable(String),
}

fn machine_variable(
    name: &str,
    host_paths: &ExcludeHostPaths,
    machine: &MachineFolders,
) -> Result<String, Unexpanded> {
    let is = |n: &str| name.eq_ignore_ascii_case(n);
    let value = if is("SystemRoot") || is("windir") {
        host_paths.system_root().map(str::to_owned)
    } else if is("SystemDrive") {
        machine
            .system_drive
            .clone()
            .filter(|v| is_drive(v.as_bytes()))
    } else {
        let folder = if is("ProgramData") {
            &machine.program_data
        } else if is("ProgramFiles") || is("ProgramW6432") {
            &machine.program_files
        } else if is("ProgramFiles(x86)") {
            &machine.program_files_x86
        } else {
            return Err(Unexpanded::Unsupported(name.to_owned()));
        };
        folder
            .as_deref()
            .and_then(local_directory)
            .map(str::to_owned)
    };
    value.ok_or_else(|| Unexpanded::Unavailable(name.to_owned()))
}

/// Splits `REG_MULTI_SZ` data (UTF-16, NUL-separated, double-NUL-terminated) into strings.
/// Tolerates a missing terminator and reports invalid UTF-16 per nonempty entry.
fn parse_multi_sz(
    data: &[u16],
) -> impl Iterator<Item = Result<String, std::string::FromUtf16Error>> + '_ {
    data.split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16)
}

/// Expands `%NAME%` references with `lookup`. The first reference that fails ends the
/// expansion with its error (a `FilesNotToBackup` entry is then skipped by the caller);
/// `%%` becomes one literal `%` and an unpaired `%` stays literal. hodd also expands
/// `REG_EXPAND_SZ` profile paths with it, so both registry sources share one syntax.
///
/// # Errors
///
/// * The first error `lookup` returns.
pub fn expand_env<E>(s: &str, lookup: impl Fn(&str) -> Result<String, E>) -> Result<String, E> {
    let mut out = String::new();
    let mut rest = s;
    while let Some(start) = rest.find('%') {
        out.push_str(&rest[..start]);
        let after = &rest[start + 1..];
        match after.find('%') {
            Some(0) => {
                out.push('%');
                rest = &after[1..];
            }
            Some(end) => {
                out.push_str(&lookup(&after[..end])?);
                rest = &after[end + 1..];
            }
            None => {
                out.push('%');
                rest = after;
            }
        }
    }
    out.push_str(rest);
    Ok(out)
}

/// Converts one entry into one or more globs. `Err` names why it was skipped.
fn entry_to_globs(
    entry: &str,
    host_paths: &ExcludeHostPaths,
    machine: &MachineFolders,
    rejected: &mut Vec<RejectedAnchor>,
) -> Result<Vec<String>, String> {
    let mut e = entry.trim();
    let mut recursive = false;
    // Compared as bytes: a multibyte character may end the entry. Two ASCII bytes
    // matched, so cutting them leaves a character boundary.
    if e.as_bytes().ends_with(b"/s") || e.as_bytes().ends_with(b"/S") {
        recursive = true;
        e = e[..e.len() - 2].trim_end();
    }
    if e.is_empty() {
        return Err("empty entry".into());
    }
    let e =
        expand_env(e, |name| machine_variable(name, host_paths, machine)).map_err(
            |why| match why {
                Unexpanded::Unsupported(name) => {
                    format!("unsupported variable %{name}% in `{entry}`")
                }
                Unexpanded::Unavailable(name) => {
                    format!("machine variable %{name}% unavailable on this host in `{entry}`")
                }
            },
        )?;
    let (prefixes, path) = if let Some(rest) = strip_prefix_ci(&e, r"$UserProfile$\") {
        let roots = host_paths.profile_glob_roots(rejected);
        if roots.is_empty() {
            return Err(format!("profiles directory unavailable for `{entry}`"));
        }
        (roots, rest)
    } else if e.starts_with('\\') && !e.starts_with("\\\\") {
        (vec!["?:".to_string()], e.as_str())
    } else if let Some((drive, rest)) = split_drive_absolute(&e) {
        // `rest` keeps its trailing separator: it marks a directory entry.
        (vec![drive.to_string()], rest)
    } else {
        return Err(format!("not an absolute path: `{entry}`"));
    };
    if path.contains('/') {
        return Err(format!("forward slash in `{entry}`"));
    }
    let mut comps: Vec<String> = path
        .split('\\')
        .filter(|c| !c.is_empty())
        .map(|component| escape_glob(component, false))
        .collect();
    if comps.iter().any(|c| c == "." || c == "..") {
        return Err(format!("`.`/`..` in `{entry}`"));
    }
    let last = comps
        .pop()
        .ok_or_else(|| format!("no file part in `{entry}`"))?;
    if comps.iter().any(|c| c.contains(['*', '?']))
        || (path.ends_with('\\') && last.contains(['*', '?']))
    {
        return Err(format!("wildcard in directory component of `{entry}`"));
    }
    // A run of stars alone is one filename wildcard. Only /s introduces globset recursion.
    let last = if last == "*.*" || last.bytes().all(|b| b == b'*') {
        "*".to_string()
    } else {
        last
    };
    if recursive {
        comps.push("**".into());
        if last != "*" {
            comps.push(last);
        }
    } else {
        comps.push(last);
    }
    let suffix = comps.join("\\");
    Ok(prefixes
        .into_iter()
        .map(|prefix| format!(r"{prefix}\{suffix}"))
        .collect())
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    (s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix))
    .then(|| &s[prefix.len()..])
}

/// All entries of all values, converted, with skip messages and rejected profile anchors.
/// `%VAR%` references expand only from `host_paths` and `machine` (see [`MachineFolders`]).
pub fn to_globs(
    values: &[Vec<u16>],
    host_paths: &ExcludeHostPaths,
    machine: &MachineFolders,
) -> (Vec<String>, Vec<String>) {
    let mut globs = Vec::new();
    let mut seen = HashSet::new();
    let mut skipped = Vec::new();
    let mut rejected = Vec::new();
    for v in values {
        for entry in parse_multi_sz(v) {
            let Ok(entry) = entry else {
                skipped.push(format!(
                    "{FILES_NOT_TO_BACKUP}: skipped entry containing invalid UTF-16"
                ));
                continue;
            };
            match entry_to_globs(&entry, host_paths, machine, &mut rejected) {
                Ok(entries) => {
                    for glob in entries {
                        if seen.insert(glob.clone()) {
                            globs.push(glob);
                        }
                    }
                }
                Err(e) => skipped.push(format!("{FILES_NOT_TO_BACKUP}: {e}")),
            }
        }
    }
    skipped.extend(rejected.iter().map(ToString::to_string));
    (globs, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExcludeRules, ExcludeSet};

    fn machine() -> MachineFolders {
        MachineFolders {
            system_drive: Some("C:".into()),
            program_data: Some(r"C:\ProgramData".into()),
            program_files: Some(r"C:\Program Files\".into()),
            program_files_x86: Some(r"C:\Program Files (x86)".into()),
        }
    }

    fn env(name: &str) -> Result<String, Unexpanded> {
        machine_variable(name, &host_paths(), &machine())
    }

    fn host_paths() -> ExcludeHostPaths {
        ExcludeHostPaths {
            system_root: Some(r"C:\Windows".into()),
            profiles_directory: Some(r"E:\Profiles[Local]".into()),
            ..ExcludeHostPaths::default()
        }
    }

    fn g(e: &str) -> Result<String, String> {
        entry_to_globs(e, &host_paths(), &machine(), &mut Vec::new()).map(|mut globs| {
            assert_eq!(globs.len(), 1);
            globs.remove(0)
        })
    }

    fn multi(entries: &[&str]) -> Vec<u16> {
        let mut v = Vec::new();
        for e in entries {
            v.extend(e.encode_utf16());
            v.push(0);
        }
        v.push(0);
        v
    }

    #[test]
    fn multi_sz() {
        let decode = |data: &[u16]| {
            parse_multi_sz(data)
                .collect::<Result<Vec<_>, _>>()
                .expect("valid UTF-16")
        };
        assert_eq!(decode(&multi(&["a", "b c"])), vec!["a", "b c"]);
        assert_eq!(decode(&"x".encode_utf16().collect::<Vec<_>>()), vec!["x"]);
        assert!(decode(&[0, 0]).is_empty());
    }

    #[test]
    fn skips_invalid_utf16_without_excluding_the_replacement_character() {
        let mut value: Vec<u16> = r"C:\bad".encode_utf16().collect();
        value.extend([0xd800, 0]);
        value.extend(multi(&["C:\\good\u{1F600}"]));

        let (globs, skipped) = to_globs(&[value], &host_paths(), &machine());
        assert_eq!(globs, ["C:\\good\u{1F600}"]);
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].contains("invalid UTF-16"));
    }

    #[test]
    fn env_expansion() {
        let ok = |s: &str| expand_env(s, env).ok();
        assert_eq!(ok(r"%SystemRoot%\x").as_deref(), Some(r"C:\Windows\x"));
        assert_eq!(ok("100%% sure").as_deref(), Some("100% sure"));
        assert_eq!(ok("50% off").as_deref(), Some("50% off"));
        assert!(matches!(
            expand_env("%nope%", env),
            Err(Unexpanded::Unsupported(name)) if name == "nope"
        ));
    }

    #[test]
    fn every_machine_variable_expands_from_machine_folders() -> Result<(), String> {
        assert_eq!(g(r"%SystemDrive%\x")?, r"C:\x");
        assert_eq!(g(r"%programdata%\x")?, r"C:\ProgramData\x");
        assert_eq!(g(r"%ProgramFiles%\x")?, r"C:\Program Files\x");
        assert_eq!(g(r"%ProgramW6432%\x")?, r"C:\Program Files\x");
        assert_eq!(g(r"%ProgramFiles(x86)%\x")?, r"C:\Program Files (x86)\x");
        assert_eq!(g(r"%SystemRoot%\x")?, r"C:\Windows\x");
        assert_eq!(g(r"%WINDIR%\x")?, r"C:\Windows\x");
        Ok(())
    }

    #[test]
    fn skip_messages_tell_unsupported_from_unavailable() {
        let absent = MachineFolders {
            system_drive: Some("C".into()),
            program_data: Some(r"relative\ProgramData".into()),
            ..MachineFolders::default()
        };
        let (globs, skipped) = to_globs(
            &[multi(&[
                r"%AppData%\x",
                r"%SystemDrive%\x",
                r"%ProgramData%\x",
                r"%ProgramFiles%\x",
                r"%ProgramFiles(x86)%\x",
            ])],
            &host_paths(),
            &absent,
        );
        assert!(globs.is_empty());
        assert_eq!(skipped.len(), 5);
        assert!(
            skipped[0].contains("unsupported variable %AppData%"),
            "{skipped:?}"
        );
        for note in &skipped[1..] {
            assert!(note.contains("unavailable on this host"), "{note}");
        }
    }

    #[test]
    fn system_drive_comes_from_a_drive_absolute_windows_directory() {
        assert_eq!(
            MachineFolders::system_drive_of(r"D:\Windows").as_deref(),
            Some("D:")
        );
        assert_eq!(
            MachineFolders::system_drive_of(r"D:\").as_deref(),
            Some("D:")
        );
        assert_eq!(MachineFolders::system_drive_of("D:Windows"), None);
        assert_eq!(MachineFolders::system_drive_of(r"\\host\share"), None);
    }

    #[test]
    fn multibyte_ending_is_preserved_in_the_glob() -> Result<(), String> {
        assert_eq!(g("C:\\\u{e9}")?, "C:\\\u{e9}");
        assert!(g("\u{e9}").is_err());
        Ok(())
    }

    #[test]
    fn entries() -> Result<(), String> {
        assert_eq!(g(r"%SystemRoot%\Temp\* /s")?, r"C:\Windows\Temp\**");
        assert_eq!(
            g(r"%windir%\softwaredistribution\*.* /S")?,
            r"C:\Windows\softwaredistribution\**"
        );
        assert_eq!(g(r"\Pagefile.sys")?, r"?:\Pagefile.sys");
        assert_eq!(g(r"C:\x\*.tmp /s")?, r"C:\x\**\*.tmp");
        assert_eq!(g(r"C:\x\*.tmp")?, r"C:\x\*.tmp");
        assert_eq!(g(r"C:\x\**")?, r"C:\x\*");
        assert_eq!(g(r"C:\x\** /s")?, r"C:\x\**");
        assert_eq!(g(r"%windir%\memory.dmp")?, r"C:\Windows\memory.dmp");
        assert_eq!(
            g(r"$UserProfile$\AppData\Local\Microsoft\Windows\INetCache\* /s")?,
            r"E:\Profiles[[]Local[]]\*\AppData\Local\Microsoft\Windows\INetCache\**"
        );
        assert_eq!(
            g(r"%ProgramData%\{4E1B8C1F-0000}\x")?,
            r"C:\ProgramData\[{]4E1B8C1F-0000[}]\x"
        );
        assert!(g(r"%TEMP%\* /s").is_err(), "unsupported variable");
        assert!(g("relative.txt").is_err());
        assert!(g(r"\\server\share\x").is_err());
        assert!(g(" /s").is_err());
        Ok(())
    }

    #[test]
    fn skips_directory_wildcards() {
        let (globs, skipped) = to_globs(
            &[multi(&[
                r"C:\Logs*\archive\*.log /s",
                r"\Log?\*.log",
                r"%ProgramData%\*\file",
                r"$UserProfile$\AppData\?\cache",
                r"C:\Logs\file?.log",
                r"C:\Logs*\",
            ])],
            &host_paths(),
            &machine(),
        );
        assert_eq!(globs, [r"C:\Logs\file?.log"]);
        assert_eq!(skipped.len(), 5);
        assert!(
            skipped
                .iter()
                .all(|note| note.contains("wildcard in directory component"))
        );
    }

    #[test]
    fn unavailable_host_paths_and_user_variables_skip_entries() {
        let (globs, skipped) = to_globs(
            &[multi(&[
                r"%UserProfile%\x",
                r"%tEmP%\x",
                r"%LocalAppData%\x",
                r"%SystemRoot%\x",
                r"$UserProfile$\x",
                r"\Pagefile.sys",
            ])],
            &ExcludeHostPaths::default(),
            &machine(),
        );
        assert_eq!(globs, [r"?:\Pagefile.sys"]);
        assert_eq!(skipped.len(), 6);
        assert_eq!(
            skipped[5],
            "exclude anchor ProfilesDirectory is unavailable"
        );
        assert!(
            skipped[..3]
                .iter()
                .all(|n| n.contains("unsupported variable"))
        );
    }

    #[test]
    fn globs_match_as_intended() -> anyhow::Result<()> {
        let (globs, skipped) = to_globs(
            &[
                multi(&[
                    r"%SystemRoot%\Temp\* /s",
                    r"\Pagefile.sys",
                    r"%TEMP%\x",
                    r"C:\Scratch\**",
                ]),
                multi(&[
                    r"C:\Logs\*.log /s",
                    r"%ProgramData%\{guid}\cache.bin",
                    r"$UserProfile$\AppData\Local\Temp\* /s",
                ]),
            ],
            &host_paths(),
            &machine(),
        );
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        let (set, _) = ExcludeSet::compile(&ExcludeRules {
            system_globs: globs,
            ..ExcludeRules::default()
        })?;
        assert!(
            set.patterns()
                .iter()
                .any(|(_, glob)| glob == "?:/Pagefile.sys")
        );
        let hit = |p: &str| !set.matching(p).is_empty();
        assert!(hit(r"C:\Windows\Temp\a\b"));
        assert!(!hit(r"C:\Windows\Temp"), "the directory itself is kept");
        assert!(hit(r"D:\pagefile.sys"));
        assert!(!hit(r"D:\x\pagefile.sys"));
        assert!(hit(r"C:\Logs\a.log"));
        assert!(hit(r"C:\Logs\deep\b.LOG"));
        assert!(!hit(r"C:\Logs\a.txt"));
        assert!(hit(r"C:\Scratch\a.txt"));
        assert!(!hit(r"C:\Scratch\deep\a.txt"));
        assert!(hit(r"C:\ProgramData\{guid}\cache.bin"));
        assert!(!hit(r"C:\ProgramData\guid\cache.bin"));
        assert!(hit(r"E:\Profiles[Local]\anna\AppData\Local\Temp\x"));
        assert!(!hit(r"E:\Shares\Users\anna\AppData\Local\Temp\x"));
        assert!(!hit(r"E:\Profiles[Local]\anna\x\AppData\Local\Temp\x"));
        Ok(())
    }

    #[test]
    fn relocated_profile_without_default_directory() {
        let host_paths = ExcludeHostPaths {
            profile_image_paths: vec![
                r"D:\Staff\Europe\Anna[1]\".into(),
                r"D:\Staff\Europe\Anna[1]".into(),
                r"D:\".into(),
                r"D:\Staff\..".into(),
                r"\\host\share\Anna".into(),
            ],
            ..ExcludeHostPaths::default()
        };
        let (globs, skipped) = to_globs(
            &[multi(&[
                r"$UserProfile$\AppData\Local\Temp\**",
                r"$UserProfile$\AppData\Local\Temp\*",
            ])],
            &host_paths,
            &machine(),
        );
        assert_eq!(skipped.len(), 4);
        assert_eq!(
            skipped[0],
            "exclude anchor ProfilesDirectory is unavailable"
        );
        assert!(
            skipped[1..]
                .iter()
                .all(|note| note.contains("ProfileImagePath"))
        );
        assert_eq!(globs, [r"D:\Staff\Europe\Anna[[]1[]]\AppData\Local\Temp\*"]);
    }
}
