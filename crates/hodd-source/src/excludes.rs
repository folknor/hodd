//! Exclude rules: presets, globs, `if-present`, `larger-than` (docs/design.md §4, §4.1).
//!
//! Globs are Windows paths, matched case-insensitively against the **original** path after
//! `\` → `/`. A pattern that is not absolute (no `X:\` and no leading separator) matches at
//! any depth: `pagefile.sys` is `**/pagefile.sys`. `*` does not cross a separator; `**`
//! does. Excluding a directory excludes everything below it (the walker does not descend).
//! The matching is plain string code, so it is tested on Linux.

use std::path::Path;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use serde::{Deserialize, Serialize};

/// The serialisable form, as sent to the worker in the job (compiled there).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ExcludeRules {
    #[serde(default)]
    pub presets: Vec<String>,
    #[serde(default)]
    pub globs: Vec<String>,
    /// A directory containing an entry with one of these names is skipped entirely.
    #[serde(default)]
    pub if_present: Vec<String>,
    /// Files larger than this many bytes are skipped.
    #[serde(default)]
    pub larger_than: Option<u64>,
    /// Extra raw globs from the host (Windows `FilesNotToBackup`), already in glob form.
    #[serde(default)]
    pub system_globs: Vec<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum ExcludeError {
    #[error("unknown exclude preset `{0}` (known: {known})", known = PRESET_NAMES.join(", "))]
    UnknownPreset(String),
    #[error("invalid exclude glob `{pattern}`: {source}")]
    Glob {
        pattern: String,
        source: globset::Error,
    },
}

const WINDOWS_SYSTEM: &[&str] = &[
    "pagefile.sys",
    "hiberfil.sys",
    "swapfile.sys",
    r"C:\Windows\Installer",
    r"C:\Windows\WinSxS",
    r"C:\Windows\SoftwareDistribution\Download",
    r"C:\Windows\Temp",
    r"*\$Recycle.Bin",
    r"*\System Volume Information",
];

const USER_CACHES: &[&str] = &[
    r"Users\*\AppData\Local\Temp",
    r"Users\*\AppData\Local\Microsoft\Windows\INetCache",
    r"Users\*\AppData\Local\Google\Chrome\User Data\*\Cache",
    r"Users\*\AppData\Local\Google\Chrome\User Data\*\Code Cache",
    r"Users\*\AppData\Local\Microsoft\Edge\User Data\*\Cache",
    r"Users\*\AppData\Local\Microsoft\Edge\User Data\*\Code Cache",
    r"Users\*\AppData\Local\Mozilla\Firefox\Profiles\*\cache2",
    r"Users\*\AppData\Local\Microsoft\Office\*\OfficeFileCache",
];

const ONEDRIVE: &[&str] = &[r"Users\*\OneDrive*"];

const PST: &[&str] = &[r"**\*.pst", r"**\*.ost"];

const SQL_DATA: &[&str] = &[r"**\*.mdf", r"**\*.ndf", r"**\*.ldf"];

const PRESET_NAMES: &[&str] = &[
    "windows-system",
    "user-caches",
    "onedrive",
    "pst",
    "sql-data",
];

/// The globs of a compiled-in preset.
#[must_use]
pub fn preset(name: &str) -> Option<&'static [&'static str]> {
    Some(match name {
        "windows-system" => WINDOWS_SYSTEM,
        "user-caches" => USER_CACHES,
        "onedrive" => ONEDRIVE,
        "pst" => PST,
        "sql-data" => SQL_DATA,
        _ => return None,
    })
}

/// Normalises a Windows-style glob: `\` → `/`, and a relative pattern is anchored at any
/// depth.
#[must_use]
pub fn normalise(pattern: &str) -> String {
    let p = pattern.replace('\\', "/");
    let b = p.as_bytes();
    let absolute =
        p.starts_with('/') || (b.len() >= 2 && b[0].is_ascii_alphabetic() && b[1] == b':');
    if absolute || p.starts_with("**/") {
        p
    } else {
        format!("**/{p}")
    }
}

/// Compiled exclude rules.
#[derive(Debug, Clone)]
pub struct ExcludeSet {
    set: GlobSet,
    /// `(origin, normalised glob)`, index-aligned with `set`.
    patterns: Vec<(String, String)>,
    if_present: Vec<String>,
    larger_than: Option<u64>,
}

impl ExcludeSet {
    pub fn compile(rules: &ExcludeRules) -> Result<Self, ExcludeError> {
        let mut patterns = Vec::new();
        for name in &rules.presets {
            let globs = preset(name).ok_or_else(|| ExcludeError::UnknownPreset(name.clone()))?;
            patterns.extend(
                globs
                    .iter()
                    .map(|g| (format!("preset {name}"), normalise(g))),
            );
        }
        patterns.extend(
            rules
                .globs
                .iter()
                .map(|g| ("glob".to_string(), normalise(g))),
        );
        patterns.extend(
            rules
                .system_globs
                .iter()
                .map(|g| ("FilesNotToBackup".to_string(), normalise(g))),
        );
        let mut b = GlobSetBuilder::new();
        for (_, p) in &patterns {
            let glob = GlobBuilder::new(p)
                .case_insensitive(true)
                .literal_separator(true)
                .backslash_escape(false)
                .build()
                .map_err(|source| ExcludeError::Glob {
                    pattern: p.clone(),
                    source,
                })?;
            b.add(glob);
        }
        let set = b.build().map_err(|source| ExcludeError::Glob {
            pattern: "<set>".into(),
            source,
        })?;
        Ok(Self {
            set,
            patterns,
            if_present: rules.if_present.clone(),
            larger_than: rules.larger_than,
        })
    }

    fn key(original: &Path) -> String {
        original.to_string_lossy().replace('\\', "/")
    }

    /// True if the original path matches any glob.
    #[must_use]
    pub fn is_excluded(&self, original: &Path) -> bool {
        self.set.is_match(Self::key(original))
    }

    /// The `(origin, glob)` pairs that match an original path (for `hodd check-config`).
    #[must_use]
    pub fn matching(&self, original: impl AsRef<Path>) -> Vec<(String, String)> {
        self.set
            .matches(Self::key(original.as_ref()))
            .into_iter()
            .map(|i| self.patterns[i].clone())
            .collect()
    }

    /// All compiled `(origin, glob)` pairs.
    #[must_use]
    pub fn patterns(&self) -> &[(String, String)] {
        &self.patterns
    }

    #[must_use]
    pub fn if_present(&self) -> &[String] {
        &self.if_present
    }

    #[must_use]
    pub fn larger_than(&self) -> Option<u64> {
        self.larger_than
    }

    /// True if a directory with these entry names is excluded by `if-present`. Names compare
    /// ASCII-case-insensitively, as NTFS does for the usual marker names.
    #[must_use]
    pub fn excluded_by_marker<'a>(
        &self,
        mut names: impl Iterator<Item = &'a std::ffi::OsStr>,
    ) -> bool {
        !self.if_present.is_empty()
            && names.any(|n| {
                self.if_present
                    .iter()
                    .any(|m| n.to_str().is_some_and(|n| n.eq_ignore_ascii_case(m)))
            })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn set(presets: &[&str], globs: &[&str]) -> ExcludeSet {
        ExcludeSet::compile(&ExcludeRules {
            presets: presets.iter().map(|s| s.to_string()).collect(),
            globs: globs.iter().map(|s| s.to_string()).collect(),
            ..ExcludeRules::default()
        })
        .unwrap()
    }

    fn hit(s: &ExcludeSet, p: &str) -> bool {
        !s.matching(p).is_empty()
    }

    #[test]
    fn windows_system_preset() {
        let s = set(&["windows-system"], &[]);
        assert!(hit(&s, r"C:\pagefile.sys"));
        assert!(hit(&s, r"D:\PAGEFILE.SYS"));
        assert!(hit(&s, r"C:\Windows\WinSxS"));
        assert!(hit(&s, r"c:\windows\temp"));
        assert!(hit(&s, r"C:\$Recycle.Bin"));
        assert!(hit(&s, r"D:\System Volume Information"));
        assert!(!hit(&s, r"C:\Windows\System32"));
        assert!(!hit(&s, r"C:\Windows\TempX"));
        assert!(
            !hit(&s, r"D:\Windows\Temp"),
            "C:-anchored entries stay on C:"
        );
    }

    #[test]
    fn user_caches_and_onedrive() {
        let s = set(&["user-caches", "onedrive"], &[]);
        assert!(hit(&s, r"C:\Users\anna\AppData\Local\Temp"));
        assert!(hit(
            &s,
            r"C:\Users\anna\AppData\Local\Google\Chrome\User Data\Default\Cache"
        ));
        assert!(hit(&s, r"C:\Users\anna\OneDrive - Firma"));
        assert!(!hit(&s, r"C:\Users\anna\Documents"));
        assert!(
            !hit(&s, r"C:\Users\anna\x\AppData\Local\Temp"),
            "* is one level"
        );
    }

    #[test]
    fn pst_and_sql_any_depth() {
        let s = set(&["pst", "sql-data"], &[]);
        assert!(hit(&s, r"C:\a.pst"));
        assert!(hit(&s, r"C:\Users\x\Documents\Outlook\Mail.PST"));
        assert!(hit(&s, r"D:\SQL\Data\Timpex.mdf"));
        assert!(hit(&s, r"D:\SQL\Log\Timpex_log.LDF"));
        assert!(!hit(&s, r"D:\HoddStage\sql\Timpex.bak"));
    }

    #[test]
    fn matching_and_is_excluded_share_the_key_for_presets() {
        for &name in PRESET_NAMES {
            let s = set(&[name], &[]);
            for pattern in preset(name).unwrap() {
                let sample = normalise(pattern)
                    .replace("**", "sample")
                    .replace('*', "candidate");
                let path = Path::new(&sample);
                assert_eq!(
                    s.matching(path).is_empty(),
                    !s.is_excluded(path),
                    "preset {name}, pattern {pattern}"
                );
            }
        }
    }

    #[test]
    fn user_globs_absolute_and_relative() {
        let s = set(&[], &[r"D:\Timpex\Temp\**", r"D:\Timpex\Temp", "*.tmp"]);
        assert!(hit(&s, r"D:\Timpex\Temp"));
        assert!(hit(&s, r"d:\timpex\temp\a\b"));
        assert!(hit(&s, r"C:\x\y.TMP"));
        assert!(!hit(&s, r"C:\Timpex\Temp"));
    }

    #[test]
    fn unix_shaped_paths_for_linux_tests() {
        let s = set(&["windows-system"], &["/orig/skip"]);
        assert!(s.is_excluded(Path::new("/orig/a/pagefile.sys")));
        assert!(s.is_excluded(Path::new("/orig/skip")));
        assert!(!s.is_excluded(Path::new("/orig/keep")));
    }

    #[test]
    fn unknown_preset_is_an_error() {
        let r = ExcludeSet::compile(&ExcludeRules {
            presets: vec!["nope".into()],
            ..ExcludeRules::default()
        });
        assert!(matches!(r, Err(ExcludeError::UnknownPreset(_))));
    }

    #[test]
    fn marker() {
        let s = ExcludeSet::compile(&ExcludeRules {
            if_present: vec![".nobackup".into()],
            ..ExcludeRules::default()
        })
        .unwrap();
        let names = [std::ffi::OsStr::new("a"), std::ffi::OsStr::new(".NoBackup")];
        assert!(s.excluded_by_marker(names.into_iter()));
        assert!(!s.excluded_by_marker([std::ffi::OsStr::new("a")].into_iter()));
    }
}
