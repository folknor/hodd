//! Exclude rules: presets, globs, `if-present`, `larger-than` (docs/design.md §4, §4.1).
//!
//! Globs are Windows paths, matched case-insensitively against the **original** path after
//! `\` → `/`. A pattern that is not absolute (no `X:\` and no leading separator) matches at
//! any depth: `pagefile.sys` is `**/pagefile.sys`. `*` does not cross a separator; `**`
//! does. Excluding a directory excludes everything below it (the walker does not descend).
//! The matching is plain string code, so it is tested on Linux.

use std::path::Path;

use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use hodd_vss::path::{has_drive_prefix, is_drive_absolute};
use serde::{Deserialize, Serialize};

/// Raw exclusion inputs. Use [`ValidatedExcludes`] at the job boundary.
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
    /// Host paths resolved by the supervisor before sending the rules to the worker.
    #[serde(default)]
    pub host_paths: ExcludeHostPaths,
}

/// Local Windows directories used by host-dependent exclusions.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ExcludeHostPaths {
    #[serde(default)]
    pub system_root: Option<String>,
    #[serde(default)]
    pub profiles_directory: Option<String>,
    /// Expanded local profile directories from registered SID entries' ProfileImagePath.
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub profile_image_paths: Vec<String>,
}

impl ExcludeHostPaths {
    /// The usable Windows directory, with any trailing separator removed.
    #[must_use]
    pub fn system_root(&self) -> Option<&str> {
        local_directory(self.system_root.as_deref()?)
    }

    /// The usable default profiles directory, with any trailing separator removed.
    #[must_use]
    pub fn profiles_directory(&self) -> Option<&str> {
        local_directory(self.profiles_directory.as_deref()?)
    }

    /// Glob prefixes for individual profiles and the one-level default directory pattern.
    pub(crate) fn profile_glob_roots(&self) -> Vec<String> {
        let default = self.profiles_directory();
        let mut roots = Vec::new();
        if let Some(dir) = default {
            roots.push(format!(r"{}\*", globset::escape(dir)));
        }
        for dir in self
            .profile_image_paths
            .iter()
            .filter_map(|path| local_directory(path))
        {
            if dir.rsplit_once('\\').is_some_and(|(parent, _)| {
                default.is_some_and(|default| parent.eq_ignore_ascii_case(default))
            }) {
                continue;
            }
            if hodd_vss::path::parse(&dir.encode_utf16().collect::<Vec<_>>()).is_err() {
                continue;
            }
            let escaped = globset::escape(dir);
            if !roots.contains(&escaped) {
                roots.push(escaped);
            }
        }
        roots
    }
}

pub(crate) fn local_directory(path: &str) -> Option<&str> {
    if !is_drive_absolute(path.as_bytes()) {
        return None;
    }
    let path = path.trim_end_matches('\\');
    let tail = &path[2..];
    if tail.is_empty()
        || tail.contains(['/', ':', '*', '?', '<', '>', '|', '"'])
        || tail.chars().any(char::is_control)
        || tail[1..]
            .split('\\')
            .any(|part| part.is_empty() || part.ends_with(['.', ' ']))
    {
        return None;
    }
    Some(path)
}

#[derive(Debug, thiserror::Error)]
pub enum ExcludeError {
    #[error("unknown exclude preset `{0}` (known: {known})", known = PRESETS.iter().map(|preset| preset.name).collect::<Vec<_>>().join(", "))]
    UnknownPreset(String),
    #[error("invalid exclude glob `{pattern}`: {source}")]
    Glob {
        pattern: String,
        source: globset::Error,
    },
}

const WINDOWS_SYSTEM: &[&str] = &[
    r"?:\pagefile.sys",
    r"?:\hiberfil.sys",
    r"?:\swapfile.sys",
    r"?:\$Recycle.Bin",
    r"?:\System Volume Information",
];

const USER_CACHES: &[&str] = &[
    r"AppData\Local\Temp",
    r"AppData\Local\Microsoft\Windows\INetCache",
    r"AppData\Local\Google\Chrome\User Data\*\Cache",
    r"AppData\Local\Google\Chrome\User Data\*\Code Cache",
    r"AppData\Local\Microsoft\Edge\User Data\*\Cache",
    r"AppData\Local\Microsoft\Edge\User Data\*\Code Cache",
    r"AppData\Local\Mozilla\Firefox\Profiles\*\cache2",
    r"AppData\Local\Microsoft\Office\*\OfficeFileCache",
];

const ONEDRIVE: &[&str] = &["OneDrive*"];

const PST: &[&str] = &[r"**\*.pst", r"**\*.ost"];

const SQL_DATA: &[&str] = &[r"**\*.mdf", r"**\*.ndf", r"**\*.ldf"];

/// Preset that also enables Windows FilesNotToBackup in the supervisor.
pub const WINDOWS_SYSTEM_PRESET: &str = "windows-system";

struct Preset {
    name: &'static str,
    globs: &'static [&'static str],
    under_host: &'static [&'static str],
    host_roots: fn(&ExcludeHostPaths) -> Vec<String>,
}

const PRESETS: &[Preset] = &[
    Preset {
        name: WINDOWS_SYSTEM_PRESET,
        globs: WINDOWS_SYSTEM,
        under_host: &[
            "Installer",
            "WinSxS",
            r"SoftwareDistribution\Download",
            "Temp",
        ],
        host_roots: |host| {
            host.system_root()
                .map(globset::escape)
                .into_iter()
                .collect()
        },
    },
    Preset {
        name: "user-caches",
        globs: &[],
        under_host: USER_CACHES,
        host_roots: ExcludeHostPaths::profile_glob_roots,
    },
    Preset {
        name: "onedrive",
        globs: &[],
        under_host: ONEDRIVE,
        host_roots: ExcludeHostPaths::profile_glob_roots,
    },
    Preset {
        name: "pst",
        globs: PST,
        under_host: &[],
        host_roots: |_| Vec::new(),
    },
    Preset {
        name: "sql-data",
        globs: SQL_DATA,
        under_host: &[],
        host_roots: |_| Vec::new(),
    },
];

/// Expands a compiled-in preset. An unavailable host directory omits its dependent globs.
#[must_use]
pub fn preset(name: &str, host_paths: &ExcludeHostPaths) -> Option<Vec<String>> {
    let preset = PRESETS.iter().find(|preset| preset.name == name)?;
    let mut globs: Vec<_> = preset.globs.iter().map(|&glob| glob.to_owned()).collect();
    for dir in (preset.host_roots)(host_paths) {
        globs.extend(
            preset
                .under_host
                .iter()
                .map(|glob| format!(r"{dir}\{glob}")),
        );
    }
    Some(globs)
}

/// Normalises a Windows-style glob: `\` → `/`, and a relative pattern is anchored at any
/// depth.
#[must_use]
fn normalise(pattern: &str) -> String {
    let p = pattern.replace('\\', "/");
    let absolute = p.starts_with('/') || has_drive_prefix(p.as_bytes()) || p.starts_with("?:/");
    if absolute || p.starts_with("**/") {
        p
    } else {
        format!("**/{p}")
    }
}

/// Validated raw rules and their compiled matcher. The wire form carries the raw rules;
/// decoding validates them and constructs the matcher for the receiving process.
#[derive(Debug, Clone, Serialize)]
#[serde(transparent)]
pub struct ValidatedExcludes {
    rules: ExcludeRules,
    #[serde(skip)]
    set: ExcludeSet,
}

impl TryFrom<ExcludeRules> for ValidatedExcludes {
    type Error = ExcludeError;

    fn try_from(rules: ExcludeRules) -> Result<Self, Self::Error> {
        let set = ExcludeSet::compile(&rules)?;
        Ok(Self { rules, set })
    }
}

impl<'de> Deserialize<'de> for ValidatedExcludes {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let rules = ExcludeRules::deserialize(deserializer)?;
        Self::try_from(rules).map_err(serde::de::Error::custom)
    }
}

impl ValidatedExcludes {
    #[must_use]
    pub fn rules(&self) -> &ExcludeRules {
        &self.rules
    }

    #[must_use]
    pub fn into_set(self) -> ExcludeSet {
        self.set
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
            let globs = preset(name, &rules.host_paths)
                .ok_or_else(|| ExcludeError::UnknownPreset(name.clone()))?;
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

    fn host_paths() -> ExcludeHostPaths {
        ExcludeHostPaths {
            system_root: Some(r"E:\Win[Server]".into()),
            profiles_directory: Some(r"D:\Local Profiles".into()),
            profile_image_paths: vec![r"X:\Staff\Europe\A[n]na\".into()],
        }
    }

    fn set(presets: &[&str], globs: &[&str]) -> Result<ExcludeSet, ExcludeError> {
        ExcludeSet::compile(&ExcludeRules {
            presets: presets.iter().map(|&s| s.to_owned()).collect(),
            globs: globs.iter().map(|&s| s.to_owned()).collect(),
            host_paths: host_paths(),
            ..ExcludeRules::default()
        })
    }

    fn hit(s: &ExcludeSet, p: &str) -> bool {
        !s.matching(p).is_empty()
    }

    #[test]
    fn windows_system_preset() -> anyhow::Result<()> {
        let s = set(&["windows-system"], &[])?;
        assert!(hit(&s, r"C:\pagefile.sys"));
        assert!(hit(&s, r"D:\PAGEFILE.SYS"));
        assert!(hit(&s, r"E:\Win[Server]\WinSxS"));
        assert!(hit(&s, r"e:\win[server]\temp"));
        assert!(hit(&s, r"C:\$Recycle.Bin"));
        assert!(hit(&s, r"D:\System Volume Information"));
        for name in [
            "pagefile.sys",
            "hiberfil.sys",
            "swapfile.sys",
            "$Recycle.Bin",
            "System Volume Information",
        ] {
            assert!(hit(&s, &format!(r"D:\{name}")));
            assert!(!hit(&s, &format!(r"D:\Shares\{name}")));
            assert!(!hit(&s, &format!(r"D:\Shares\Nested\{name}")));
        }
        assert!(!hit(&s, r"E:\Win[Server]\System32"));
        assert!(!hit(&s, r"E:\Win[Server]\TempX"));
        assert!(!hit(&s, r"C:\Windows\Temp"));
        assert!(!hit(&s, r"E:\WinS\Temp"));
        Ok(())
    }

    #[test]
    fn user_caches_and_onedrive() -> anyhow::Result<()> {
        let s = set(&["user-caches", "onedrive"], &[])?;
        assert!(hit(&s, r"D:\Local Profiles\anna\AppData\Local\Temp"));
        assert!(hit(
            &s,
            r"D:\Local Profiles\anna\AppData\Local\Google\Chrome\User Data\Default\Cache"
        ));
        assert!(hit(&s, r"D:\Local Profiles\anna\OneDrive - Firma"));
        assert!(hit(&s, r"X:\Staff\Europe\A[n]na\AppData\Local\Temp"));
        assert!(hit(&s, r"X:\Staff\Europe\A[n]na\OneDrive - Firma"));
        assert!(!hit(&s, r"X:\Staff\Europe\Anna\OneDrive - Firma"));
        assert!(!hit(&s, r"X:\Staff\Europe\A[n]na\x\OneDrive - Firma"));
        assert!(!hit(&s, r"D:\Local Profiles\anna\Documents"));
        assert!(!hit(&s, r"D:\Shares\Users\anna\AppData\Local\Temp"));
        assert!(!hit(&s, r"D:\Shares\Local Profiles\anna\OneDrive - Firma"));
        assert!(
            !hit(&s, r"D:\Local Profiles\anna\x\AppData\Local\Temp"),
            "* is one level"
        );
        Ok(())
    }

    #[test]
    fn unusable_host_paths_keep_only_host_independent_patterns() -> anyhow::Result<()> {
        for path in [None, Some(r"Users"), Some(r"C:\"), Some(r"C:\Users\..")] {
            let s = ExcludeSet::compile(&ExcludeRules {
                presets: [WINDOWS_SYSTEM_PRESET, "user-caches", "onedrive"]
                    .map(str::to_owned)
                    .into(),
                host_paths: ExcludeHostPaths {
                    system_root: path.map(str::to_owned),
                    profiles_directory: path.map(str::to_owned),
                    profile_image_paths: path.into_iter().map(str::to_owned).collect(),
                },
                ..ExcludeRules::default()
            })?;
            assert_eq!(s.patterns().len(), WINDOWS_SYSTEM.len());
            assert!(hit(&s, r"C:\pagefile.sys"));
            assert!(!hit(&s, r"C:\Windows\Temp"));
            assert!(!hit(&s, r"C:\Users\anna\OneDrive - Firma"));
        }
        Ok(())
    }

    #[test]
    fn pst_and_sql_any_depth() -> anyhow::Result<()> {
        let s = set(&["pst", "sql-data"], &[])?;
        assert!(hit(&s, r"C:\a.pst"));
        assert!(hit(&s, r"C:\Users\x\Documents\Outlook\Mail.PST"));
        assert!(hit(&s, r"D:\SQL\Data\Timpex.mdf"));
        assert!(hit(&s, r"D:\SQL\Log\Timpex_log.LDF"));
        assert!(!hit(&s, r"D:\HoddStage\sql\Timpex.bak"));
        Ok(())
    }

    #[test]
    fn matching_and_is_excluded_share_the_key_for_presets() -> anyhow::Result<()> {
        for preset in PRESETS {
            let name = preset.name;
            let s = ExcludeSet::compile(&ExcludeRules {
                presets: vec![name.into()],
                host_paths: ExcludeHostPaths {
                    system_root: Some(r"E:\Windows".into()),
                    profiles_directory: Some(r"D:\Local Profiles".into()),
                    ..ExcludeHostPaths::default()
                },
                ..ExcludeRules::default()
            })?;
            assert!(!s.patterns().is_empty(), "preset {name}");
            for entry in s.patterns() {
                let pattern = &entry.1;
                let sample = pattern
                    .replacen("?:/", "C:/", 1)
                    .replace("**", "sample")
                    .replace('*', "candidate")
                    .replace('/', "\\");
                let path = Path::new(&sample);
                assert!(
                    s.matching(path).contains(entry),
                    "{name}: {pattern} missed {sample}"
                );
                assert!(s.is_excluded(path), "{name}: {pattern} missed {sample}");
            }
        }
        Ok(())
    }

    #[test]
    fn user_globs_absolute_and_relative() -> anyhow::Result<()> {
        let s = set(&[], &[r"D:\Timpex\Temp\**", r"D:\Timpex\Temp", "*.tmp"])?;
        assert!(hit(&s, r"D:\Timpex\Temp"));
        assert!(hit(&s, r"d:\timpex\temp\a\b"));
        assert!(hit(&s, r"C:\x\y.TMP"));
        assert!(!hit(&s, r"C:\Timpex\Temp"));
        Ok(())
    }

    #[test]
    fn unix_shaped_paths_for_linux_tests() -> anyhow::Result<()> {
        let s = set(&["windows-system"], &["/orig/skip"])?;
        assert!(!s.is_excluded(Path::new("/orig/a/pagefile.sys")));
        assert!(s.is_excluded(Path::new("/orig/skip")));
        assert!(!s.is_excluded(Path::new("/orig/keep")));
        Ok(())
    }

    #[test]
    fn unknown_preset_is_an_error() -> anyhow::Result<()> {
        let r = ExcludeSet::compile(&ExcludeRules {
            presets: vec!["nope".into()],
            ..ExcludeRules::default()
        });
        assert!(matches!(r, Err(ExcludeError::UnknownPreset(_))));
        Ok(())
    }

    #[test]
    fn wire_excludes_validate_and_keep_the_matcher() -> anyhow::Result<()> {
        let rules = ExcludeRules {
            globs: vec!["*.tmp".into()],
            ..ExcludeRules::default()
        };
        let validated = ValidatedExcludes::try_from(rules.clone())?;
        let wire = serde_json::to_value(&validated)?;
        assert_eq!(wire, serde_json::to_value(&rules)?);
        let received: ValidatedExcludes = serde_json::from_value(wire)?;
        assert_eq!(received.rules(), &rules);
        assert!(hit(&received.into_set(), r"D:\Shares\cache.tmp"));
        assert!(serde_json::from_str::<ValidatedExcludes>(r#"{"globs":["["]}"#).is_err());
        assert!(serde_json::from_str::<ValidatedExcludes>(r#"{"presets":["nope"]}"#).is_err());
        Ok(())
    }

    #[test]
    fn marker() -> anyhow::Result<()> {
        let s = ExcludeSet::compile(&ExcludeRules {
            if_present: vec![".nobackup".into()],
            ..ExcludeRules::default()
        })?;
        let names = [std::ffi::OsStr::new("a"), std::ffi::OsStr::new(".NoBackup")];
        assert!(s.excluded_by_marker(names.into_iter()));
        assert!(!s.excluded_by_marker([std::ffi::OsStr::new("a")].into_iter()));
        Ok(())
    }
}
