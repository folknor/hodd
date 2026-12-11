//! `HKLM\SYSTEM\CurrentControlSet\Control\BackupRestore\FilesNotToBackup` (design §4.1,
//! part of the `windows-system` preset). Pure: the registry is read by the caller on
//! Windows; this module turns the raw `REG_MULTI_SZ` data into hodd exclude globs and is
//! tested on Linux.
//!
//! Entry syntax (Microsoft, "Excluding files from backup"): a path, optionally ending in a
//! wildcard file name (`*`, `*.*`, `*.tmp`), optionally followed by ` /s` for "and in all
//! subdirectories". Environment variables (`%SystemRoot%`) are expanded. A path without a
//! drive (`\Pagefile.sys`) applies to every volume. `$UserProfile$` stands for every user
//! profile.
//!
//! Mapping to globs (globset syntax as compiled by [`crate::ExcludeSet`], case-insensitive,
//! `\` separators):
//!
//! - `dir\* /s`, `dir\*.* /s` → `dir\**` (the directory itself is kept, as an empty dir);
//! - `dir\*.tmp /s` → `dir\**\*.tmp`;
//! - `dir\*.tmp` → `dir\*.tmp` (`*` does not cross a separator); `*.*` → `*`;
//! - `\x` → `?:\x` (any drive);
//! - `$UserProfile$\x` → `Users\*\x` (at any depth, like the `user-caches` preset);
//! - glob metacharacters that are literal in Windows names (`[ ] { }`) are escaped as
//!   character classes; `?` and `*` keep their wildcard meaning.

use hodd_vss::path::is_drive_absolute;

/// Splits `REG_MULTI_SZ` data (UTF-16, NUL-separated, double-NUL-terminated) into strings.
/// Tolerates a missing terminator; empty strings are dropped.
#[must_use]
pub fn parse_multi_sz(data: &[u16]) -> Vec<String> {
    data.split(|&c| c == 0)
        .filter(|s| !s.is_empty())
        .map(String::from_utf16_lossy)
        .collect()
}

/// Expands `%NAME%` references with `lookup`. `None` if a referenced variable is unknown
/// (the entry is then skipped by the caller); `%%` and an unpaired `%` stay literal.
pub fn expand_env(s: &str, lookup: impl Fn(&str) -> Option<String>) -> Option<String> {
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

/// Converts one entry into a glob. `Err` names why it was skipped.
pub fn entry_to_glob(
    entry: &str,
    lookup: impl Fn(&str) -> Option<String>,
) -> Result<String, String> {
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
    let e = expand_env(e, lookup).ok_or_else(|| format!("unknown variable in `{entry}`"))?;
    let (prefix, path) = if let Some(rest) = strip_prefix_ci(&e, "$UserProfile$") {
        ("Users\\*".to_string(), rest.to_string())
    } else if e.starts_with('\\') && !e.starts_with("\\\\") {
        ("?:".to_string(), e.clone())
    } else if is_drive_absolute(e.as_bytes()) {
        (e[..2].to_string(), e[2..].to_string())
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
    let last = if last == "*.*" { "*".to_string() } else { last };
    if recursive {
        if last == "*" {
            comps.push("**".into());
        } else {
            comps.push("**".into());
            comps.push(last);
        }
    } else {
        comps.push(last);
    }
    let mut out = prefix;
    for c in comps {
        out.push('\\');
        out.push_str(&c);
    }
    Ok(out)
}

fn strip_prefix_ci<'a>(s: &'a str, prefix: &str) -> Option<&'a str> {
    (s.len() >= prefix.len()
        && s.is_char_boundary(prefix.len())
        && s[..prefix.len()].eq_ignore_ascii_case(prefix))
    .then(|| &s[prefix.len()..])
}

/// All entries of all values, converted; the second list holds skip messages.
pub fn to_globs(
    values: &[Vec<u16>],
    lookup: impl Fn(&str) -> Option<String>,
) -> (Vec<String>, Vec<String>) {
    let mut globs = Vec::new();
    let mut skipped = Vec::new();
    for v in values {
        for entry in parse_multi_sz(v) {
            match entry_to_glob(&entry, &lookup) {
                Ok(g) => {
                    if !globs.contains(&g) {
                        globs.push(g);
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

    fn g(e: &str) -> Result<String, String> {
        entry_to_glob(e, env)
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
        assert_eq!(parse_multi_sz(&multi(&["a", "b c"])), vec!["a", "b c"]);
        assert_eq!(
            parse_multi_sz(&"x".encode_utf16().collect::<Vec<_>>()),
            vec!["x"]
        );
        assert!(parse_multi_sz(&[0, 0]).is_empty());
    }

    #[test]
    fn env_expansion() {
        assert_eq!(expand_env(r"%SystemRoot%\x", env).unwrap(), r"C:\Windows\x");
        assert_eq!(expand_env("100%% sure", env).unwrap(), "100% sure");
        assert_eq!(expand_env("50% off", env).unwrap(), "50% off");
        assert_eq!(expand_env("%nope%", env), None);
    }

    #[test]
    fn multibyte_ending_does_not_panic() {
        _ = g("C:\\é");
        assert!(g("é").is_err());
    }

    #[test]
    fn entries() {
        assert_eq!(g(r"%SystemRoot%\Temp\* /s").unwrap(), r"C:\Windows\Temp\**");
        assert_eq!(
            g(r"%windir%\softwaredistribution\*.* /S").unwrap(),
            r"C:\Windows\softwaredistribution\**"
        );
        assert_eq!(g(r"\Pagefile.sys").unwrap(), r"?:\Pagefile.sys");
        assert_eq!(g(r"C:\x\*.tmp /s").unwrap(), r"C:\x\**\*.tmp");
        assert_eq!(g(r"C:\x\*.tmp").unwrap(), r"C:\x\*.tmp");
        assert_eq!(g(r"%windir%\memory.dmp").unwrap(), r"C:\Windows\memory.dmp");
        assert_eq!(
            g(r"$UserProfile$\AppData\Local\Microsoft\Windows\INetCache\* /s").unwrap(),
            r"Users\*\AppData\Local\Microsoft\Windows\INetCache\**"
        );
        assert_eq!(
            g(r"%ProgramData%\{4E1B8C1F-0000}\x").unwrap(),
            r"C:\ProgramData\[{]4E1B8C1F-0000[}]\x"
        );
        assert!(g(r"%TEMP%\* /s").is_err(), "unknown variable");
        assert!(g("relative.txt").is_err());
        assert!(g(r"\\server\share\x").is_err());
        assert!(g(" /s").is_err());
    }

    #[test]
    fn globs_match_as_intended() {
        let (globs, skipped) = to_globs(
            &[
                multi(&[r"%SystemRoot%\Temp\* /s", r"\Pagefile.sys", r"%TEMP%\x"]),
                multi(&[r"C:\Logs\*.log /s", r"%ProgramData%\{guid}\cache.bin"]),
            ],
            env,
        );
        assert_eq!(skipped.len(), 1, "{skipped:?}");
        let set = ExcludeSet::compile(&ExcludeRules {
            system_globs: globs,
            ..ExcludeRules::default()
        })
        .unwrap();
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
        assert!(hit(r"C:\ProgramData\{guid}\cache.bin"));
        assert!(!hit(r"C:\ProgramData\guid\cache.bin"));
    }
}
