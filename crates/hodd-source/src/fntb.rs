//! `HKLM\SYSTEM\CurrentControlSet\Control\BackupRestore\FilesNotToBackup` (design §4.1,
//! part of the `windows-system` preset). Pure: the registry is read by the caller on
//! Windows; this module turns the raw `REG_MULTI_SZ` data into hodd exclude globs and is
//! tested on Linux.
//!
//! Entry syntax (Microsoft, "Registry Keys and Values for Backup and Restore"): a path, optionally ending in a
//! wildcard file name (`*`, `*.*`, `*.tmp`), optionally followed by ` /s` for "and in all
//! subdirectories". Only supported machine variables are expanded. A path without a
//! drive (`\Pagefile.sys`) applies to every volume.
//!
//! Mapping to globs (globset syntax as compiled by [`crate::ExcludeSet`], case-insensitive,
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

use hodd_vss::path::{has_drive_prefix, is_drive_absolute};

use crate::excludes::{ExcludeHostPaths, local_directory};

const MACHINE_VARIABLES: &[&str] = &[
    "SystemDrive",
    "ProgramData",
    "ProgramFiles",
    "ProgramFiles(x86)",
    "ProgramW6432",
];

fn machine_variable(
    name: &str,
    host_paths: &ExcludeHostPaths,
    lookup: &impl Fn(&str) -> Option<String>,
) -> Option<String> {
    if name.eq_ignore_ascii_case("SystemRoot") || name.eq_ignore_ascii_case("windir") {
        return host_paths.system_root().map(str::to_owned);
    }
    let &name = MACHINE_VARIABLES
        .iter()
        .find(|entry| entry.eq_ignore_ascii_case(name))?;
    let value = lookup(name)?;
    if name == "SystemDrive" {
        return (value.len() == 2 && has_drive_prefix(value.as_bytes())).then_some(value);
    }
    local_directory(&value).map(str::to_owned)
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

/// Expands `%NAME%` references with `lookup`. `None` if a referenced variable is unknown
/// (the entry is then skipped by the caller); `%%` and an unpaired `%` stay literal.
fn expand_env(s: &str, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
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
    Some(out)
}

fn escape(component: &str) -> String {
    let mut out = String::with_capacity(component.len());
    for c in component.chars() {
        match c {
            '[' | ']' | '{' | '}' => {
                out.push('[');
                out.push(c);
                out.push(']');
            }
            _ => out.push(c),
        }
    }
    out
}

/// Converts one entry into one or more globs. `Err` names why it was skipped.
fn entry_to_globs(
    entry: &str,
    host_paths: &ExcludeHostPaths,
    lookup: impl Fn(&str) -> Option<String>,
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
    let e = expand_env(e, |name| machine_variable(name, host_paths, &lookup))
        .ok_or_else(|| format!("unsupported or unavailable machine variable in `{entry}`"))?;
    let (prefixes, path) = if let Some(rest) = strip_prefix_ci(&e, r"$UserProfile$\") {
        let roots = host_paths.profile_glob_roots();
        if roots.is_empty() {
            return Err(format!("profiles directory unavailable for `{entry}`"));
        }
        (roots, rest)
    } else if e.starts_with('\\') && !e.starts_with("\\\\") {
        (vec!["?:".to_string()], e.as_str())
    } else if is_drive_absolute(e.as_bytes()) {
        (vec![e[..2].to_string()], &e[2..])
    } else {
        return Err(format!("not an absolute path: `{entry}`"));
    };
    if path.contains('/') {
        return Err(format!("forward slash in `{entry}`"));
    }
    let mut comps: Vec<String> = path
        .split('\\')
        .filter(|c| !c.is_empty())
        .map(escape)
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

/// All entries of all values, converted; the second list holds skip messages.
/// The lookup receives only canonical names from the machine-variable allowlist.
/// SystemRoot and windir both use the supplied host path.
pub fn to_globs(
    values: &[Vec<u16>],
    host_paths: &ExcludeHostPaths,
    lookup: impl Fn(&str) -> Option<String>,
) -> (Vec<String>, Vec<String>) {
    let mut globs = Vec::new();
    let mut skipped = Vec::new();
    for v in values {
        for entry in parse_multi_sz(v) {
            let Ok(entry) = entry else {
                skipped.push("FilesNotToBackup: skipped entry containing invalid UTF-16".into());
                continue;
            };
            match entry_to_globs(&entry, host_paths, &lookup) {
                Ok(entries) => {
                    for glob in entries {
                        if !globs.contains(&glob) {
                            globs.push(glob);
                        }
                    }
                }
                Err(e) => skipped.push(format!("FilesNotToBackup: {e}")),
            }
        }
    }
    (globs, skipped)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::{ExcludeRules, ExcludeSet};

    fn env(name: &str) -> Option<String> {
        match name.to_ascii_lowercase().as_str() {
            "systemroot" | "windir" => Some(r"C:\Windows".into()),
            "programdata" => Some(r"C:\ProgramData".into()),
            _ => None,
        }
    }

    fn host_paths() -> ExcludeHostPaths {
        ExcludeHostPaths {
            system_root: Some(r"C:\Windows".into()),
            profiles_directory: Some(r"E:\Profiles[Local]".into()),
            ..ExcludeHostPaths::default()
        }
    }

    fn g(e: &str) -> Result<String, String> {
        entry_to_globs(e, &host_paths(), env).map(|mut globs| {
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

        let (globs, skipped) = to_globs(&[value], &host_paths(), env);
        assert_eq!(globs, ["C:\\good\u{1F600}"]);
        assert_eq!(skipped.len(), 1);
        assert!(skipped[0].contains("invalid UTF-16"));
    }

    #[test]
    fn env_expansion() {
        assert_eq!(
            expand_env(r"%SystemRoot%\x", env).expect("expands"),
            r"C:\Windows\x"
        );
        assert_eq!(expand_env("100%% sure", env).expect("expands"), "100% sure");
        assert_eq!(expand_env("50% off", env).expect("expands"), "50% off");
        assert_eq!(expand_env("%nope%", env), None);
    }

    #[test]
    fn multibyte_ending_does_not_panic() {
        _ = g("C:\\é");
        assert!(g("é").is_err());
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
            env,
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
            |name| panic!("unexpected lookup of {name}"),
        );
        assert_eq!(globs, [r"?:\Pagefile.sys"]);
        assert_eq!(skipped.len(), 5);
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
            env,
        );
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        let set = ExcludeSet::compile(&ExcludeRules {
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
            &[multi(&[r"$UserProfile$\AppData\Local\Temp\**"])],
            &host_paths,
            env,
        );
        assert!(skipped.is_empty());
        assert_eq!(globs, [r"D:\Staff\Europe\Anna[[]1[]]\AppData\Local\Temp\*"]);
    }
}
