//! Exclude rules for presets, globs, `if-present`, and `larger-than`.
//!
//! Globs match the **original** path after converting backslashes to slashes and folding
//! ASCII case. Glob literals compare their UTF-8 bytes against the path's encoded bytes
//! after normalization. Windows paths use WTF-8, preserving lone surrogates as distinct
//! three-byte sequences. A literal U+FFFD only matches an actual replacement character.
//! On Unix, matching uses the original filename bytes. This is hodd's own portable
//! rule, not NTFS lookup: NTFS folds through a per-volume upcase table and can be made
//! case-sensitive per directory, so a pattern written `\u{e9}` does not match `\u{c9}`, and an
//! ASCII case variant in a case-sensitive directory is excluded too. ASCII is the boundary
//! because it is the only fold every upcase table agrees on and that never changes a
//! character's encoded width, which `?` and classes count. The same rule holds on Linux,
//! where it over-excludes on a case-sensitive filesystem; Linux runs are a test seam.
//! A pattern without a drive prefix or leading separator matches at any depth.
//! For example, `pagefile.sys` becomes `**/pagefile.sys`. The drive wildcard `?:/` is anchored.
//! A whole `**` component is recursive. `*`, `?`, and character classes stay within a
//! component. Wildcards operate on encoded bytes. Braces provide alternation.
//! The walker prunes excluded directories.
//! User globs that require a literal separator at the end are rejected. To exclude a
//! directory and prune its contents, write its path without the trailing separator.

use std::{borrow::Cow, path::Path};

use hodd_vss::path::{has_drive_prefix, is_drive_absolute};
use serde::{Deserialize, Serialize};

const MAX_ALTERNATION_DEPTH: usize = 100;

/// Quotes wildcard punctuation using singleton classes. Backslashes still separate paths.
pub(crate) fn escape_glob(path: &str, literal_wildcards: bool) -> String {
    let mut escaped = String::with_capacity(path.len());
    for ch in path.chars() {
        if matches!(ch, '[' | ']' | '{' | '}') || (literal_wildcards && matches!(ch, '?' | '*')) {
            escaped.extend(['[', ch, ']']);
        } else {
            escaped.push(ch);
        }
    }
    escaped
}

#[derive(Debug, thiserror::Error)]
#[error("{0}")]
pub struct GlobError(&'static str);

#[derive(Debug)]
enum Token {
    Literal(char),
    One,
    Star,
    RecursivePrefix,
    RecursiveMiddle,
    RecursiveSuffix,
    Class(ByteSet),
    Alternatives(Vec<Vec<Token>>),
}

#[derive(Clone, Copy, Debug, Default)]
struct ByteSet([u64; 4]);

impl ByteSet {
    const ALL: Self = Self([u64::MAX; 4]);

    fn add(&mut self, byte: u8) {
        self.0[usize::from(byte / 64)] |= 1 << (byte % 64);
    }

    fn contains(self, byte: u8) -> bool {
        self.0[usize::from(byte / 64)] & (1 << (byte % 64)) != 0
    }

    fn invert(&mut self) {
        self.0 = self.0.map(|bits| !bits);
    }

    fn component() -> Self {
        let mut set = Self::default();
        set.add(b'/');
        set.invert();
        set
    }

    fn singleton(byte: u8) -> Self {
        let mut set = Self::default();
        set.add(byte);
        set
    }
}

struct Parser<'a> {
    rest: &'a str,
    previous: Option<char>,
}

impl Parser<'_> {
    fn peek(&self) -> Option<char> {
        self.rest.chars().next()
    }

    fn next(&mut self) -> Option<char> {
        let ch = self.peek()?;
        self.rest = &self.rest[ch.len_utf8()..];
        self.previous = Some(ch);
        Some(ch)
    }

    fn branch(&mut self, depth: usize) -> Result<Vec<Token>, GlobError> {
        let mut tokens = Vec::new();
        while let Some(ch) = self.peek() {
            if depth > 0 && matches!(ch, ',' | '}') {
                break;
            }
            let previous = self.previous;
            self.next();
            match ch {
                '?' => tokens.push(Token::One),
                '*' => self.star(previous, depth, &mut tokens),
                '[' => tokens.push(Token::Class(self.class()?)),
                '}' => return Err(GlobError("unopened alternation")),
                '{' => {
                    if depth == MAX_ALTERNATION_DEPTH {
                        return Err(GlobError("too many nested alternations"));
                    }
                    let mut alternatives = Vec::new();
                    loop {
                        let branch = self.branch(depth + 1)?;
                        if branch.iter().any(|token| !matches!(token, Token::Alternatives(parts) if parts.is_empty())) {
                            alternatives.push(branch);
                        }
                        match self.next() {
                            Some(',') => {}
                            Some('}') => break,
                            _ => return Err(GlobError("unclosed alternation")),
                        }
                    }
                    tokens.push(Token::Alternatives(alternatives));
                }
                literal => tokens.push(Token::Literal(literal)),
            }
        }
        Ok(tokens)
    }

    fn star(&mut self, previous: Option<char>, depth: usize, tokens: &mut Vec<Token>) {
        if self.peek() != Some('*') {
            tokens.push(Token::Star);
            return;
        }
        self.next();
        let next = self.peek();
        if tokens.is_empty() {
            if matches!(next, None | Some('/')) {
                self.next();
                tokens.push(Token::RecursivePrefix);
            } else {
                tokens.push(Token::Star);
            }
            return;
        }
        let at_boundary =
            previous == Some('/') || (depth > 0 && matches!(previous, Some(',' | '{')));
        let at_end = next.is_none() || (depth > 0 && matches!(next, Some(',' | '}')));
        if !at_boundary || (!at_end && next != Some('/')) {
            tokens.push(Token::Star);
            return;
        }
        if !at_end {
            self.next();
        }
        match tokens.last() {
            Some(Token::RecursivePrefix | Token::RecursiveSuffix) => {}
            _ => {
                tokens.pop();
                tokens.push(if at_end {
                    Token::RecursiveSuffix
                } else {
                    Token::RecursiveMiddle
                });
            }
        }
    }

    fn class(&mut self) -> Result<ByteSet, GlobError> {
        let negated = matches!(self.peek(), Some('!' | '^'));
        if negated {
            self.next();
        }
        let mut ranges = Vec::new();
        let mut pending_range = false;
        loop {
            let ch = self.next().ok_or(GlobError("unclosed character class"))?;
            match ch {
                ']' if !ranges.is_empty() => break,
                '-' if !ranges.is_empty() && !pending_range => pending_range = true,
                '[' if !pending_range && self.peek() == Some(':') => {
                    ranges.extend(self.posix_class().unwrap_or(&[('[', '[')]));
                }
                _ if pending_range => {
                    let range: &mut (char, char) =
                        ranges.last_mut().ok_or(GlobError("range has no start"))?;
                    if ch < range.0 {
                        return Err(GlobError("descending character range"));
                    }
                    range.1 = ch;
                    pending_range = false;
                }
                _ => ranges.push((ch, ch)),
            }
        }
        if pending_range {
            ranges.push(('-', '-'));
        }
        class_bytes(&ranges, negated)
    }

    fn posix_class(&mut self) -> Option<&'static [(char, char)]> {
        let tail = self.rest.strip_prefix(':')?;
        let length = tail
            .bytes()
            .take(8)
            .take_while(u8::is_ascii_lowercase)
            .count();
        let rest = tail[length..].strip_prefix(":]")?;
        self.rest = rest;
        self.previous = Some(']');
        Some(match &tail[..length] {
            "alnum" => &[('0', '9'), ('A', 'Z'), ('a', 'z')],
            "alpha" => &[('A', 'Z'), ('a', 'z')],
            "blank" => &[('\t', '\t'), (' ', ' ')],
            "cntrl" => &[('\x00', '\x1f'), ('\x7f', '\x7f')],
            "digit" => &[('0', '9')],
            "graph" => &[('!', '~')],
            "lower" => &[('a', 'z')],
            "print" => &[(' ', '~')],
            "punct" => &[('!', '/'), (':', '@'), ('[', '`'), ('{', '~')],
            "space" => &[('\t', '\r'), (' ', ' ')],
            "upper" => &[('A', 'Z')],
            "xdigit" => &[('0', '9'), ('A', 'F'), ('a', 'f')],
            _ => return None,
        })
    }
}

fn class_bytes(ranges: &[(char, char)], negated: bool) -> Result<ByteSet, GlobError> {
    let mut set = ByteSet::default();
    for &(start, end) in ranges {
        // Positive classes historically remove the separator before expanding to bytes.
        if !negated && start <= '/' && end >= '/' {
            if start < '/' {
                add_class_range(&mut set, start, '.')?;
            }
            if end > '/' {
                add_class_range(&mut set, '0', end)?;
            }
        } else {
            add_class_range(&mut set, start, end)?;
        }
    }
    if negated {
        set.add(b'/');
        set.invert();
    }
    Ok(set)
}

fn add_class_range(set: &mut ByteSet, start: char, end: char) -> Result<(), GlobError> {
    let mut left = [0; 4];
    let mut right = [0; 4];
    let left = start.encode_utf8(&mut left).as_bytes();
    let right = end.encode_utf8(&mut right).as_bytes();
    // Classes historically ran in a byte regex. A non-ASCII singleton adds each
    // UTF-8 byte separately. A range joins the last start byte to the first end byte.
    let add = |set: &mut ByteSet, byte: u8| set.add(byte.to_ascii_lowercase());
    if start == end {
        for &byte in left {
            add(set, byte);
        }
        return Ok(());
    }
    let (&first, prefix) = left.split_last().ok_or(GlobError("empty range start"))?;
    let (&last, suffix) = right.split_first().ok_or(GlobError("empty range end"))?;
    if first > last {
        return Err(GlobError("descending byte range"));
    }
    for byte in (first..=last).chain(prefix.iter().chain(suffix).copied()) {
        add(set, byte);
    }
    Ok(())
}

/// Bytewise Thompson program. A visited state is expanded at most once per path byte.
#[derive(Debug, Clone, Copy)]
enum Instruction {
    Accept,
    Byte(ByteSet, usize),
    Split(usize, usize),
}

#[derive(Debug, Clone)]
struct Program {
    code: Vec<Instruction>,
    start: usize,
}

impl Program {
    fn push(&mut self, instruction: Instruction) -> usize {
        let index = self.code.len();
        self.code.push(instruction);
        index
    }

    fn repeat(&mut self, bytes: ByteSet, next: usize) -> usize {
        let branch = self.code.len();
        self.push(Instruction::Split(next, branch + 1));
        self.push(Instruction::Byte(bytes, branch));
        branch
    }

    fn branch(&mut self, tokens: &[Token], mut next: usize) -> usize {
        let slash = ByteSet::singleton(b'/');
        for token in tokens.iter().rev() {
            next = match token {
                Token::Literal(ch) => {
                    for &byte in ch.encode_utf8(&mut [0; 4]).as_bytes().iter().rev() {
                        next = self.push(Instruction::Byte(
                            ByteSet::singleton(byte.to_ascii_lowercase()),
                            next,
                        ));
                    }
                    next
                }
                Token::One => self.push(Instruction::Byte(ByteSet::component(), next)),
                Token::Class(bytes) => self.push(Instruction::Byte(*bytes, next)),
                Token::Star => self.repeat(ByteSet::component(), next),
                Token::RecursiveSuffix => {
                    let tail = self.repeat(ByteSet::ALL, next);
                    self.push(Instruction::Byte(slash, tail))
                }
                Token::RecursivePrefix | Token::RecursiveMiddle => {
                    // Consume zero or more bytes ending in a separator, or skip that
                    // span entirely. A middle globstar needs the leading separator.
                    let end = self.push(Instruction::Byte(slash, next));
                    let scan = self.repeat(ByteSet::ALL, end);
                    let optional = self.push(Instruction::Split(next, scan));
                    if matches!(token, Token::RecursiveMiddle) {
                        self.push(Instruction::Byte(slash, optional))
                    } else {
                        optional
                    }
                }
                Token::Alternatives(branches) => {
                    let mut starts = branches.iter().map(Vec::as_slice);
                    let Some(first) = starts.next() else { continue };
                    let mut entry = self.branch(first, next);
                    for rest in starts {
                        let other = self.branch(rest, next);
                        entry = self.push(Instruction::Split(entry, other));
                    }
                    entry
                }
            };
        }
        next
    }

    fn matches(&self, path: &[u8], scratch: &mut MatchScratch) -> bool {
        let MatchScratch {
            current,
            pending,
            seen,
        } = scratch;
        current.clear();
        pending.clear();
        seen.resize(self.code.len(), false);
        pending.push(self.start);
        for byte in path.iter().copied().map(Some).chain([None]) {
            seen.fill(false);
            current.clear();
            while let Some(index) = pending.pop() {
                if std::mem::replace(&mut seen[index], true) {
                    continue;
                }
                match self.code[index] {
                    Instruction::Accept if byte.is_none() => return true,
                    Instruction::Split(a, b) => pending.extend([a, b]),
                    Instruction::Byte(bytes, next) if byte.is_some_and(|b| bytes.contains(b)) => {
                        current.push(next);
                    }
                    _ => {}
                }
            }
            if current.is_empty() {
                return false;
            }
            std::mem::swap(current, pending);
        }
        false
    }
}

#[derive(Default)]
struct MatchScratch {
    current: Vec<usize>,
    pending: Vec<usize>,
    seen: Vec<bool>,
}

#[derive(Debug, Clone)]
enum Body {
    Empty,
    AnyPath,
    ComponentStar(Option<ByteSet>),
    Program(Program),
}

#[derive(Debug, Clone)]
struct Matcher {
    basename: bool,
    prefix: Vec<u8>,
    suffix: Vec<u8>,
    body: Body,
}

impl Matcher {
    fn compile(pattern: &str) -> Result<Self, GlobError> {
        let mut parser = Parser {
            rest: pattern,
            previous: None,
        };
        let tokens = parser.branch(0)?;
        let (basename, tokens) = match tokens.as_slice() {
            [Token::RecursivePrefix, tail @ ..]
                if !tail.is_empty()
                    && tail.iter().all(|token| {
                        matches!(token,
                            Token::Literal(ch) if *ch != '/'
                        ) || matches!(token, Token::One | Token::Star | Token::Class(_))
                    }) =>
            {
                (true, tail)
            }
            tokens => (false, tokens),
        };
        // Reject mismatched literal ends before running any wildcard instructions.
        let prefix_len = tokens
            .iter()
            .take_while(|token| literal(token).is_some())
            .count();
        let suffix_start = tokens[prefix_len..]
            .iter()
            .rposition(|token| literal(token).is_none())
            .map_or(prefix_len, |last| prefix_len + last + 1);
        let prefix: String = tokens[..prefix_len].iter().filter_map(literal).collect();
        let suffix: String = tokens[suffix_start..].iter().filter_map(literal).collect();
        let middle = &tokens[prefix_len..suffix_start];
        let body = match middle {
            [] => Body::Empty,
            [Token::RecursivePrefix] if tokens.len() == 1 => Body::AnyPath,
            [Token::Star] => Body::ComponentStar(None),
            [Token::Star, Token::One] => Body::ComponentStar(Some(ByteSet::component())),
            [Token::Star, Token::Class(bytes)] => Body::ComponentStar(Some(*bytes)),
            _ => {
                let mut program = Program {
                    code: vec![Instruction::Accept],
                    start: 0,
                };
                program.start = program.branch(middle, 0);
                Body::Program(program)
            }
        };
        Ok(Self {
            basename,
            prefix: prefix.into_bytes().to_ascii_lowercase(),
            suffix: suffix.into_bytes().to_ascii_lowercase(),
            body,
        })
    }

    fn final_literal(&self) -> Option<u8> {
        self.suffix.last().copied().or_else(|| {
            if matches!(self.body, Body::Empty) {
                self.prefix.last().copied()
            } else {
                None
            }
        })
    }

    fn matches(&self, path: &MatchPath<'_>, scratch: &mut MatchScratch) -> bool {
        let bytes = if self.basename {
            path.basename
        } else {
            path.full
        };
        let Some(middle) = bytes
            .strip_prefix(self.prefix.as_slice())
            .and_then(|bytes| bytes.strip_suffix(self.suffix.as_slice()))
        else {
            return false;
        };
        match &self.body {
            Body::Empty => middle.is_empty(),
            Body::AnyPath => true,
            Body::ComponentStar(last) => {
                (self.basename || !middle.contains(&b'/'))
                    && last.is_none_or(|class| middle.last().is_some_and(|&b| class.contains(b)))
            }
            Body::Program(program) => program.matches(middle, scratch),
        }
    }
}

fn literal(token: &Token) -> Option<char> {
    match token {
        Token::Literal(ch) => Some(*ch),
        _ => None,
    }
}

struct MatchPath<'a> {
    full: &'a [u8],
    basename: &'a [u8],
}

impl<'a> MatchPath<'a> {
    fn new(full: &'a [u8]) -> Self {
        let basename = full.rsplit(|&byte| byte == b'/').next().unwrap_or_default();
        Self { full, basename }
    }
}

fn match_key(path: &Path) -> Cow<'_, [u8]> {
    let mut path = Cow::Borrowed(path.as_os_str().as_encoded_bytes());
    if path
        .iter()
        .any(|byte| *byte == b'\\' || byte.is_ascii_uppercase())
    {
        for byte in path.to_mut() {
            *byte = if *byte == b'\\' {
                b'/'
            } else {
                byte.to_ascii_lowercase()
            };
        }
    }
    path
}

/// Raw exclusion inputs. Use [`ValidatedExcludes`] at the job boundary.
///
/// Serde serves only the worker job, whose rule this follows: every field written and
/// required (an `Option` as `null`), unknown fields refused. Configuration builds the
/// rules in code.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ExcludeRules {
    pub presets: Vec<String>,
    pub globs: Vec<String>,
    /// A directory containing an entry with one of these names is skipped entirely.
    pub if_present: Vec<String>,
    /// Files larger than this many bytes are skipped. Zero keeps only empty files below roots.
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub larger_than: Option<u64>,
    /// Extra raw globs from the host (Windows `FilesNotToBackup`), already in glob form.
    pub system_globs: Vec<String>,
    /// Host paths resolved by the supervisor before sending the rules to the worker.
    pub host_paths: ExcludeHostPaths,
}

/// Local Windows directories used by host-dependent exclusions. On the wire like
/// [`ExcludeRules`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct ExcludeHostPaths {
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub system_root: Option<String>,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub profiles_directory: Option<String>,
    /// Expanded local profile directories from registered SID entries' ProfileImagePath.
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
    pub(crate) fn profile_glob_roots(&self, rejected: &mut Vec<RejectedAnchor>) -> Vec<String> {
        let default = checked_anchor(
            "ProfilesDirectory",
            self.profiles_directory.as_deref(),
            rejected,
        );
        let mut roots = Vec::new();
        if let Some(dir) = default {
            roots.push(format!(r"{}\*", escape_glob(dir, true)));
        }
        for path in &self.profile_image_paths {
            let Some(dir) = checked_anchor("ProfileImagePath", Some(path), rejected) else {
                continue;
            };
            if dir.rsplit_once('\\').is_some_and(|(parent, _)| {
                default.is_some_and(|default| parent.eq_ignore_ascii_case(default))
            }) {
                continue;
            }
            let escaped = escape_glob(dir, true);
            if !roots.contains(&escaped) {
                roots.push(escaped);
            }
        }
        roots
    }
}

/// A host directory (Windows directory, profiles directory, a profile image path) usable as
/// an exclude anchor: unprefixed drive-absolute, below the drive root, and accepted by the
/// root grammar (`hodd_vss::path::parse`), with trailing separators removed. Host-input
/// policy: a directory the grammar refuses, a DOS device stem such as `CON` included (which
/// can exist under verbatim semantics), gives no anchor, and the presets depending on it
/// are left out.
pub(crate) fn local_directory(path: &str) -> Option<&str> {
    if !is_drive_absolute(path.as_bytes()) {
        return None;
    }
    let path = path.trim_end_matches('\\');
    let parsed = hodd_vss::path::parse(&path.encode_utf16().collect::<Vec<_>>()).ok()?;
    (!parsed.components().is_empty()).then_some(path)
}

/// A required host anchor that could not be used to generate exclusion globs.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RejectedAnchor {
    field: &'static str,
    value: Option<String>,
}

impl std::fmt::Display for RejectedAnchor {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match &self.value {
            Some(value) => write!(
                f,
                "exclude anchor {} `{value}` is not a usable local directory",
                self.field
            ),
            None => write!(f, "exclude anchor {} is unavailable", self.field),
        }
    }
}

fn checked_anchor<'a>(
    field: &'static str,
    value: Option<&'a str>,
    rejected: &mut Vec<RejectedAnchor>,
) -> Option<&'a str> {
    let usable = value.and_then(local_directory);
    if usable.is_none()
        && !rejected
            .iter()
            .any(|item| item.field == field && item.value.as_deref() == value)
    {
        rejected.push(RejectedAnchor {
            field,
            value: value.map(str::to_owned),
        });
    }
    usable
}

/// Windows registry value group that supplies host glob rules.
pub const FILES_NOT_TO_BACKUP: &str = "FilesNotToBackup";

#[derive(Clone, Copy)]
enum Origin<'a> {
    Preset(&'a str),
    UserGlob,
    HostGlob,
}

impl std::fmt::Display for Origin<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Preset(name) => write!(f, "preset {name}"),
            Self::UserGlob => f.write_str("glob"),
            Self::HostGlob => f.write_str(FILES_NOT_TO_BACKUP),
        }
    }
}

#[derive(Debug, thiserror::Error)]
pub enum ExcludeError {
    #[error("unknown exclude preset `{0}` (known: {known})", known = PRESETS.iter().map(|preset| preset.name).collect::<Vec<_>>().join(", "))]
    UnknownPreset(String),
    #[error("{0}")]
    Globs(String),
    #[error("invalid if-present name #{position} `{name}`: expected a single filename component")]
    Marker { position: usize, name: String },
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
    host_roots: fn(&ExcludeHostPaths, &mut Vec<RejectedAnchor>) -> Vec<String>,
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
        host_roots: |host, rejected| {
            checked_anchor("SystemRoot", host.system_root.as_deref(), rejected)
                .map(|dir| escape_glob(dir, true))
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
        host_roots: |_, _| Vec::new(),
    },
    Preset {
        name: "sql-data",
        globs: SQL_DATA,
        under_host: &[],
        host_roots: |_, _| Vec::new(),
    },
];

/// Expands a compiled-in preset. An unavailable host directory omits its dependent globs.
#[must_use]
pub fn preset(name: &str, host_paths: &ExcludeHostPaths) -> Option<Vec<String>> {
    expand_preset(name, host_paths, &mut Vec::new())
}

fn expand_preset(
    name: &str,
    host_paths: &ExcludeHostPaths,
    rejected: &mut Vec<RejectedAnchor>,
) -> Option<Vec<String>> {
    let preset = PRESETS.iter().find(|preset| preset.name == name)?;
    let mut globs: Vec<_> = preset.globs.iter().map(|&glob| glob.to_owned()).collect();
    for dir in (preset.host_roots)(host_paths, rejected) {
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
        let (set, _) = ExcludeSet::compile(&rules)?;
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
    /// Compiles a job on the host and drops unusable registry globs from its wire rules.
    /// Returns all skipped glob and anchor diagnostics for the caller to report.
    pub fn for_host(mut rules: ExcludeRules) -> Result<(Self, Vec<String>), ExcludeError> {
        let mut bad_system = Vec::new();
        let (set, rejected) = ExcludeSet::compile_rules(&rules, Some(&mut bad_system))?;
        let mut warnings: Vec<_> = rejected.iter().map(ToString::to_string).collect();
        let mut bad_indices = bad_system.iter().map(|(index, _)| *index).peekable();
        let mut positions = 0..rules.system_globs.len();
        rules.system_globs.retain(|_| {
            if bad_indices.peek() == positions.next().as_ref() {
                _ = bad_indices.next();
                false
            } else {
                true
            }
        });
        warnings.extend(bad_system.into_iter().map(|(_, message)| message));
        Ok((Self { rules, set }, warnings))
    }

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
    set: Vec<Matcher>,
    // A required last byte filters candidates without consulting the wildcard program.
    by_last_byte: Box<[Vec<usize>]>,
    without_last_byte: Vec<usize>,
    /// `(origin, normalised glob)`, index-aligned with `set`.
    patterns: Vec<(String, String)>,
    if_present: Vec<String>,
    larger_than: Option<u64>,
}

impl ExcludeSet {
    /// Compiles the matcher and returns any rejected host anchors beside it.
    pub fn compile(rules: &ExcludeRules) -> Result<(Self, Vec<RejectedAnchor>), ExcludeError> {
        Self::compile_rules(rules, None)
    }

    fn compile_rules(
        rules: &ExcludeRules,
        mut bad_system: Option<&mut Vec<(usize, String)>>,
    ) -> Result<(Self, Vec<RejectedAnchor>), ExcludeError> {
        for (index, name) in rules.if_present.iter().enumerate() {
            if name.is_empty()
                || matches!(name.as_str(), "." | "..")
                || name.contains(['/', '\\', '\0'])
            {
                return Err(ExcludeError::Marker {
                    position: index + 1,
                    name: name.clone(),
                });
            }
        }

        let mut rejected = Vec::new();
        let mut inputs = Vec::new();
        for name in &rules.presets {
            let globs = expand_preset(name, &rules.host_paths, &mut rejected)
                .ok_or_else(|| ExcludeError::UnknownPreset(name.clone()))?;
            inputs.extend(
                globs
                    .into_iter()
                    .enumerate()
                    .map(|(index, raw)| (Origin::Preset(name), index, Cow::Owned(raw))),
            );
        }
        for (origin, globs) in [
            (Origin::UserGlob, &rules.globs),
            (Origin::HostGlob, &rules.system_globs),
        ] {
            inputs.extend(
                globs
                    .iter()
                    .enumerate()
                    .map(|(index, raw)| (origin, index, Cow::Borrowed(raw.as_str()))),
            );
        }

        let mut patterns = Vec::new();
        let mut set = Vec::new();
        let mut errors = Vec::new();
        for (origin, index, raw) in inputs {
            let pattern = normalise(&raw);
            let result = Matcher::compile(&pattern).and_then(|matcher| {
                // A walked entry has no trailing separator. A separator consumed
                // by a recursive wildcard (such as **/) is part of the wildcard syntax.
                if matches!(origin, Origin::UserGlob) && matcher.final_literal() == Some(b'/') {
                    Err(GlobError("remove the trailing path separator"))
                } else {
                    Ok(matcher)
                }
            });
            match result {
                Ok(matcher) => {
                    patterns.push((origin.to_string(), pattern));
                    set.push(matcher);
                }
                Err(error) => {
                    let message = format!("invalid {origin} #{} `{raw}`: {error}", index + 1);
                    if matches!(origin, Origin::HostGlob)
                        && let Some(bad_system) = &mut bad_system
                    {
                        bad_system.push((index, message));
                    } else {
                        errors.push(message);
                    }
                }
            }
        }
        if !errors.is_empty() {
            return Err(ExcludeError::Globs(errors.join("; ")));
        }
        let mut by_last_byte: Box<[_]> = std::iter::repeat_with(Vec::new).take(256).collect();
        let mut without_last_byte = Vec::new();
        for (index, glob) in set.iter().enumerate() {
            if let Some(last) = glob.final_literal() {
                by_last_byte[usize::from(last)].push(index);
            } else {
                without_last_byte.push(index);
            }
        }
        Ok((
            Self {
                set,
                by_last_byte,
                without_last_byte,
                patterns,
                if_present: rules.if_present.clone(),
                larger_than: rules.larger_than,
            },
            rejected,
        ))
    }

    /// True if the original path matches any glob.
    #[must_use]
    pub fn is_excluded(&self, original: &Path) -> bool {
        self.first_match(original).is_some()
    }

    pub(crate) fn first_match(&self, original: &Path) -> Option<&(String, String)> {
        if self.set.is_empty() {
            return None;
        }
        let key = match_key(original);
        let path = MatchPath::new(&key);
        let mut scratch = MatchScratch::default();
        let indexed = key.last().map_or(&[][..], |&last| {
            self.by_last_byte[usize::from(last)].as_slice()
        });
        indexed
            .iter()
            .chain(&self.without_last_byte)
            .find(|&&index| self.set[index].matches(&path, &mut scratch))
            .map(|&index| &self.patterns[index])
    }

    /// The `(origin, glob)` pairs that match an original path (for `hodd check-config`).
    #[must_use]
    pub fn matching(&self, original: impl AsRef<Path>) -> Vec<(String, String)> {
        if self.set.is_empty() {
            return Vec::new();
        }
        let key = match_key(original.as_ref());
        let path = MatchPath::new(&key);
        let mut scratch = MatchScratch::default();
        self.set
            .iter()
            .zip(&self.patterns)
            .filter(|(glob, _)| glob.matches(&path, &mut scratch))
            .map(|(_, pattern)| pattern.clone())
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

    /// True if a directory with these entry names is excluded by `if-present`. Names fold
    /// ASCII letters and otherwise compare exactly, the glob literal rule in the module
    /// docs; a name that is not valid Unicode never matches.
    #[must_use]
    pub fn excluded_by_marker<'a>(
        &self,
        mut names: impl Iterator<Item = &'a std::ffi::OsStr>,
    ) -> bool {
        !self.if_present.is_empty()
            && names.any(|name| {
                name.to_str()
                    .and_then(|name| self.matching_marker(name))
                    .is_some()
            })
    }

    pub(crate) fn matching_marker(&self, name: &str) -> Option<&str> {
        self.if_present
            .iter()
            .find(|marker| name.eq_ignore_ascii_case(marker))
            .map(String::as_str)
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
        .map(|(set, _)| set)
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
            let (s, _) = ExcludeSet::compile(&ExcludeRules {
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
    fn reports_distinct_rejected_anchors_once_and_keeps_usable_profiles() -> anyhow::Result<()> {
        let (set, rejected) = ExcludeSet::compile(&ExcludeRules {
            presets: ["windows-system", "user-caches", "onedrive"]
                .map(str::to_owned)
                .into(),
            host_paths: ExcludeHostPaths {
                system_root: Some(r"C:\Windows\..".into()),
                profiles_directory: None,
                profile_image_paths: [
                    r"\\server\profiles\Pat",
                    r"\\server\profiles\Pat",
                    r"D:\Local\Pat",
                ]
                .map(str::to_owned)
                .into(),
            },
            ..ExcludeRules::default()
        })?;
        let labels: Vec<_> = rejected.iter().map(|item| item.field).collect();
        assert_eq!(
            labels,
            ["SystemRoot", "ProfilesDirectory", "ProfileImagePath"]
        );
        assert!(hit(&set, r"D:\Local\Pat\OneDrive - Org"));
        assert!(hit(&set, r"D:\Local\Pat\AppData\Local\Temp"));
        Ok(())
    }

    #[test]
    fn reports_all_bad_globs_and_keeps_good_host_rules() -> anyhow::Result<()> {
        let mut rules = ExcludeRules {
            globs: vec!["[".into(), "dir/".into()],
            system_globs: vec!["{".into(), "*.tmp".into(), "[".into()],
            ..ExcludeRules::default()
        };
        let error = ExcludeSet::compile(&rules)
            .expect_err("the rule lists contain four invalid globs")
            .to_string();
        for item in [
            "glob #1 `[`",
            "glob #2 `dir/`",
            "FilesNotToBackup #1 `{`",
            "FilesNotToBackup #3 `[`",
        ] {
            assert!(error.contains(item), "{error}");
        }

        rules.globs.clear();
        let (valid, warnings) = ValidatedExcludes::for_host(rules)?;
        assert_eq!(warnings.len(), 2);
        assert_eq!(valid.rules().system_globs, ["*.tmp"]);
        assert!(hit(&valid.into_set(), r"C:\foo.tmp"));
        Ok(())
    }

    #[test]
    fn invalid_markers_identify_their_position() {
        for name in ["", ".", "..", "dir/file", r"dir\file", "\0"] {
            let error = ExcludeSet::compile(&ExcludeRules {
                if_present: vec![".keep".into(), name.into()],
                ..ExcludeRules::default()
            })
            .expect_err("expected an invalid marker");
            assert!(matches!(error, ExcludeError::Marker { position: 2, .. }));
        }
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
            let (s, _) = ExcludeSet::compile(&ExcludeRules {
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
                let matches = s.matching(path);
                assert!(
                    matches.contains(entry),
                    "{name}: generated probe {sample:?} did not exercise {pattern:?}"
                );
                assert_eq!(
                    s.is_excluded(path),
                    !matches.is_empty(),
                    "{name}: indexed and unindexed matching disagree for {sample:?}"
                );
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
        // Complete documents, so the refusal is the matcher's and not a missing field's.
        for (field, bad) in [("globs", "["), ("globs", "dir/"), ("presets", "nope")] {
            let mut wire = serde_json::to_value(&rules)?;
            wire[field] = serde_json::json!([bad]);
            let err = serde_json::from_value::<ValidatedExcludes>(wire)
                .err()
                .ok_or_else(|| anyhow::anyhow!("{field} `{bad}` accepted"))?
                .to_string();
            assert!(!err.contains("missing field"), "{err}");
        }
        Ok(())
    }

    #[test]
    fn user_globs_reject_a_literal_trailing_separator() -> anyhow::Result<()> {
        for pattern in [r"D:\Timpex\Temp\", "D:/Timpex/Temp/", "Temp/"] {
            let Err(error) = set(&[], &[pattern]) else {
                anyhow::bail!("accepted trailing separator in {pattern:?}");
            };
            assert!(
                error
                    .to_string()
                    .contains("remove the trailing path separator")
            );
        }
        assert!(hit(&set(&[], &[r"D:\Timpex\Temp"])?, r"D:\Timpex\Temp"));
        assert!(hit(&set(&[], &["**/"])?, r"D:\Timpex\Temp"));
        Ok(())
    }

    #[test]
    fn marker() -> anyhow::Result<()> {
        let (s, _) = ExcludeSet::compile(&ExcludeRules {
            if_present: vec![".nobackup".into()],
            ..ExcludeRules::default()
        })?;
        let names = [std::ffi::OsStr::new("a"), std::ffi::OsStr::new(".NoBackup")];
        assert!(s.excluded_by_marker(names.into_iter()));
        assert!(!s.excluded_by_marker([std::ffi::OsStr::new("a")].into_iter()));
        Ok(())
    }
}

#[cfg(test)]
mod glob_regression {
    use super::*;

    const PATHS: &[&str] = &[
        "",
        "/",
        "//",
        "///",
        "a",
        "A",
        "b",
        "ab",
        "aB",
        "a/",
        "a//",
        "/a",
        "//a",
        "/a/",
        "a/b",
        "a//b",
        "a/b/",
        "a/b/c",
        "A/b/C",
        "a//c",
        "a/c",
        "a/c/",
        "x/a",
        "x/a/b",
        "x/a/c",
        "/a/b",
        "/a//b",
        "/a/b/c",
        "/b",
        "/c",
        "a.c",
        ".tmp",
        "x.TMP",
        "x.tmp/",
        "x/.tmp",
        "/x.TxT",
        "x/a/x.tmp",
        "x/a/x.txt",
        ".",
        "..",
        "/..",
        "a/..",
        "a/../",
        "a/.",
        "a\nb",
        "a\n/b",
        "\n/b",
        r"C:\A\b",
        r"c:/a\B",
        "C:a",
        r"D:\a",
        "c:/a//b",
        "C:/",
        "C:",
        r"\\Server\Share\A",
        "//server/share/a",
        r"\A\b",
        "\u{e9}",
        "\u{c9}",
        "\u{ea}",
        "\u{df}",
        "\u{212a}",
        "k",
        "K",
        "\u{1f642}",
        "x/\u{e9}",
        "e\u{301}",
        "\u{100}",
        "\u{17f}",
        "s",
        "9",
        "0",
        "-",
        "]",
        "[",
        "{",
        "}",
        "*",
        "?",
        "a,b",
        "a}b",
        "a{b",
        ":",
        "a\0b",
        "foo",
        "FOO",
        "abc",
        "FOO/bar",
        "x/foo/bar",
    ];

    // Captured from globset 0.4.22 after hodd's pattern and path normalization, and kept
    // as hodd's own rule (module docs), not as a promise of globset parity. The
    // e-acute rows pin the ASCII-only literal fold; the non-ASCII class rows pin byte
    // classes, not a Unicode class meaning.
    // Each byte in an answer row corresponds to the same index in PATHS.
    // None means the pattern failed to compile.
    #[rustfmt::skip]
    const CASES: &[(&str, Option<&str>)] = &[
        ("", Some("11111111111111111111111111111111111111111111111111111111111111111111111111111111111111111")),
        ("*", Some("11111111111111111111111111111111111111111111111111111111111111111111111111111111111111111")),
        ("**", Some("11111111111111111111111111111111111111111111111111111111111111111111111111111111111111111")),
        ("***", Some("11111111111111111111111111111111111111111111111111111111111111111111111111111111111111111")),
        ("****", Some("11111111111111111111111111111111111111111111111111111111111111111111111111111111111111111")),
        ("?", Some("00001110000110110111101111111100000000100001011110110011100000110000011111111110001000000")),
        ("??", Some("00000001100000000000000000000000000000011100000000000100011110000101100000000000000000000")),
        ("???", Some("00000000000000000000000000000010000000000000100001000000000001000010000000000001110111111")),
        ("????", Some("00000000000000000000000000000001001000000000000000000000000000001000000000000000000000000")),
        ("a", Some("00001100000110000000001000000000000000000000000000100011000000000000000000000000000000000")),
        ("a*", Some("00001101100110000000001000000010000000000000100000100011000000000000000000000001110100100")),
        ("*a", Some("00001100000110000000001000000000000000000000000001100011000000000000000000000000000000000")),
        ("a?", Some("00000001100000000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("a**b", Some("00000001100000000000000000000000000000000000100000000000000000000000000000000001110100000")),
        ("a***b", Some("00000001100000000000000000000000000000000000100000000000000000000000000000000001110100000")),
        ("a/b", Some("00000000000000100000000101000000000000000000000110000000100000000000000000000000000000000")),
        ("a//b", Some("00000000000000010000000000100000000000000000000000010000000000000000000000000000000000000")),
        ("a/", Some("00000000010001000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("a//", Some("00000000001000000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("/a", Some("00000000000100000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("/", Some("01000000000000000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("//", Some("00100000000000000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("/**", Some("01110000000111000000000001111100000100001000000000000011100000000000000000000000000000000")),
        ("/**/", Some("01110000000001000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("/**/a", Some("00000000000110000000000000000000000000000000000000000011000000000000000000000000000000000")),
        ("/**/**", Some("01110000000111000000000001111100000100001000000000000011100000000000000000000000000000000")),
        ("a/**", Some("00000000011001111111110111110000000011000111000110010000100000000000000000000000000000000")),
        ("a/**/", Some("00000000011001001000010000000000000000000010000000000000000000000000000000000000000000000")),
        ("a/**/b", Some("00000000000000110000000101100000000000000000000110010000100000000000000000000000000000000")),
        ("a/**/**/b", Some("00000000000000110000000101100000000000000000000110010000100000000000000000000000000000000")),
        ("a/**//b", Some("00000000000000010000000000100000000000000000000000010000000000000000000000000000000000000")),
        ("a//**/b", Some("00000000000000010000000000100000000000000000000000010000000000000000000000000000000000000")),
        ("a/**/*", Some("00000000011001111111110111110000000011000111000110010000100000000000000000000000000000000")),
        ("a/*/b", Some("00000000000000010000000000100000000000000000000000010000000000000000000000000000000000000")),
        ("a/***/b", Some("00000000000000010000000000100000000000000000000000010000000000000000000000000000000000000")),
        ("a/**/***", Some("00000000011001111111110111110000000011000111000110010000100000000000000000000000000000000")),
        ("**/a", Some("00001100000110000000001000000000000000000000000000100011000000000000000000000000000000000")),
        ("**//a", Some("00000000000110000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("**/**/a", Some("00001100000110000000001000000000000000000000000000100011000000000000000000000000000000000")),
        ("**/**", Some("11111111111111111111111111111111111111111111111111111111111111111111111111111111111111111")),
        ("**/**/", Some("11111111111111111111111111111111111111111111111111111111111111111111111111111111111111111")),
        ("*.tmp", Some("00000000000000000000000000000001101010000000000000000000000000000000000000000000000000000")),
        ("*.{tmp,txt}", Some("00000000000000000000000000000001101111000000000000000000000000000000000000000000000000000")),
        ("a/??", Some("00000000000000000000000000000000000000000100000000000000000000000000000000000000000000000")),
        (".*", Some("00000000000000000000000000000001001000111101000000000000000000000000000000000000000000000")),
        ("..", Some("00000000000000000000000000000000000000011100000000000000000000000000000000000000000000000")),
        ("**/.", Some("00000000000000000000000000000000000000100001000000000000000000000000000000000000000000000")),
        (r"C:\a\b", Some("00000000000000000000000000000000000000000000000110000000000000000000000000000000000000000")),
        ("C:a", Some("00000000000000000000000000000000000000000000000001000000000000000000000000000000000000000")),
        (r"?:\a\*", Some("00000000000000000000000000000000000000000000000110000000000000000000000000000000000000000")),
        (r"C:\**", Some("00000000000000000000000000000000000000000000000110011000000000000000000000000000000000000")),
        (r"C:\a\**\b", Some("00000000000000000000000000000000000000000000000110010000000000000000000000000000000000000")),
        (r"\\Server\Share\*", Some("00000000000000000000000000000000000000000000000000000011000000000000000000000000000000000")),
        (r"\a\b", Some("00000000000000000000000001000000000000000000000000000000100000000000000000000000000000000")),
        (r"a\*", Some("00000000010001100000100111000000000011000101000110000000100000000000000000000000000000000")),
        ("a,b", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000001000000000")),
        ("{a,b}", Some("00001110000110110000001101101000000000000000011110110011100000000000000000000000000000000")),
        ("{a,{b,c}}", Some("00001110000110110111101111111100000000000000011110110011100000000000000000000000000000000")),
        ("{a,}", Some("00001100000110000000001000000000000000000000000000100011000000000000000000000000000000000")),
        ("{,a}", Some("00001100000110000000001000000000000000000000000000100011000000000000000000000000000000000")),
        ("{,}", Some("11110000011001001000010000000000010000000010000000001000000000000000000000000000000000000")),
        ("{}", Some("11110000011001001000010000000000010000000010000000001000000000000000000000000000000000000")),
        ("{a,{}}", Some("00001100000110000000001000000000000000000000000000100011000000000000000000000000000000000")),
        ("{{},a}", Some("00001100000110000000001000000000000000000000000000100011000000000000000000000000000000000")),
        ("{a/b,/b}", Some("00000000000000110000000101101000000000000000000110010000100000000000000000000000000000000")),
        ("{a/**,b}/c", Some("00000000000000000111000000010000000000000000000000000000000000000000000000000000000000000")),
        ("{**/a,b}", Some("00001110000110110000001101101000000000000000011110110011100000000000000000000000000000000")),
        ("{**,a}", Some("11111111111111111111111111111111111111111111111111111111111111111111111111111111111111111")),
        ("{a,**}", Some("11111111111111111111111111111111111111111111111111111111111111111111111111111111111111111")),
        ("{/**,a}", Some("01111100001111010001001001111100000100001000000000110011100000000000000000000000000000000")),
        ("{/*,a}", Some("01111100001110010001001000101100000100001000000000110011000000000000000000000000000000000")),
        ("{a/,b/}*", Some("00000000010001101110100111010000000011000101000110000000100000000000000000000000000000000")),
        ("{a\nb,b}", Some("00000010000000110000000101101000000000000000111110010000100000000000000000000000000000000")),
        ("a{b,**/b}", Some("00000001100000110000000101100000000000000000010110010000100000000000000000000000000000000")),
        ("a/{**,b}/c", Some("00000000000000000111000000010000000000000000000000000000000000000000000000000000000000000")),
        ("[ab]", Some("00001110000110110000001101101000000000000000011110110011100000000000000000000000000000000")),
        ("[a-z]", Some("00001110000110110111101111111100000000000000011110110011100000110000010000000000000000000")),
        ("[A-Z]", Some("00001110000110110111101111111100000000000000011110110011100000110000010000000000000000000")),
        ("[!a]", Some("00000010000000110111100111111100000000100001011110010000100000110000011111111110001000000")),
        ("[^a]", Some("00000010000000110111100111111100000000100001011110010000100000110000011111111110001000000")),
        ("[/]", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("[!/]", Some("00001110000110110111101111111100000000100001011110110011100000110000011111111110001000000")),
        ("[a/]", Some("00001100000110000000001000000000000000000000000000100011000000000000000000000000000000000")),
        ("[^a/]", Some("00000010000000110111100111111100000000100001011110010000100000110000011111111110001000000")),
        ("[.-0]", Some("00000000000000000000000000000000000000100001000000000000000000000000000100000000000000000")),
        ("[!.-0]", Some("00001110000110110111101111111100000000000000011110110011100000110000011011111110001000000")),
        ("[[]", Some("00000000000000000000000000000000000000000000000000000000000000000000000000100000000000000")),
        ("[]]", Some("00000000000000000000000000000000000000000000000000000000000000000000000001000000000000000")),
        ("[-a]", Some("00001100000110000000001000000000000000000000000000100011000000000000000010000000000000000")),
        ("[a-]", Some("00001100000110000000001000000000000000000000000000100011000000000000000010000000000000000")),
        ("[--a]", Some("00001110000110110111101111111100000000100001011110110011100000110000011111100010001000000")),
        ("[a-c-e]", Some("00001110000110110111101111111100000000000000011110110011100000000000000000000000000000000")),
        ("[:digit:]", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000001000000")),
        ("[[:digit:]]", Some("00000000000000000000000000000000000000000000000000000000000000000000001100000000000000000")),
        ("[[:upper:]]", Some("00001110000110110111101111111100000000000000011110110011100000110000010000000000000000000")),
        ("[[:punct:]]", Some("00000000000000000000000000000000000000100001000000000000000000000000000011111110001000000")),
        ("[![:space:]]", Some("00001110000110110111101111111100000000100001011110110011100000110000011111111110001000000")),
        ("[[:unknown:]]", Some("00000000000000000000000000000000000000000000000000000000000000000000000000100000000000000")),
        ("[a[:digit:]z]", Some("00001100000110000000001000000000000000000000000000100011000000000000001100000000000000000")),
        ("[a-[:digit:]]", None),
        ("\u{e9}", Some("00000000000000000000000000000000000000000000000000000000010000000100000000000000000000000")),
        ("\u{c9}", Some("00000000000000000000000000000000000000000000000000000000001000000000000000000000000000000")),
        ("[\u{e9}]", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("[!\u{e9}]", Some("00001110000110110111101111111100000000100001011110110011100000110000011111111110001000000")),
        ("[\u{e9}-\u{ea}]", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("[a-\u{e9}]", Some("00001110000110110111101111111100000000000000011110110011100000110000010000011000000000000")),
        ("[\u{e9}-\u{100}]", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("[\u{100}-\u{17f}]", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("[\u{212a}]", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("[\u{1f642}]", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000")),
        ("k", Some("00000000000000000000000000000000000000000000000000000000000000110000000000000000000000000")),
        ("s", Some("00000000000000000000000000000000000000000000000000000000000000000000010000000000000000000")),
        ("foo", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000011000")),
        ("foo/bar", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000000011")),
        ("FOO/**/bar", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000000011")),
        ("a\0b", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000100000")),
        ("[", None),
        ("[]", None),
        ("[!]", None),
        ("[z-a]", None),
        ("{a", None),
        ("a}", None),
        ("a{b{c,d},e", None),
        ("{a,b}}", None),
        ("[a--]", None),
        ("[\u{ff}-\u{100}]", Some("00000000000000000000000000000000000000000000000000000000000000000000000000000000000000000")),
    ];

    #[test]
    fn captured_glob_regression_snapshot() -> anyhow::Result<()> {
        for &(pattern, expected) in CASES {
            // Exercise matching independently of the user glob validation.
            let compiled = ExcludeSet::compile(&ExcludeRules {
                system_globs: vec![pattern.into()],
                ..ExcludeRules::default()
            })
            .map(|(set, _)| set);
            let Some(row) = expected else {
                assert!(compiled.is_err(), "{pattern:?}");
                continue;
            };
            let set = compiled?;
            assert_eq!(row.len(), PATHS.len(), "{pattern:?}");
            for (&path, expected) in PATHS.iter().zip(row.bytes()) {
                assert_eq!(
                    set.is_excluded(Path::new(path)),
                    expected == b'1',
                    "{pattern:?} against {path:?}",
                );
                assert_eq!(
                    !set.matching(path).is_empty(),
                    expected == b'1',
                    "{pattern:?} against {path:?}",
                );
            }
        }
        Ok(())
    }

    #[test]
    fn globs_fold_ascii_and_count_utf8_bytes() -> anyhow::Result<()> {
        for (pattern, path, expected) in [
            (r"C:\Data\Report.TXT", "c:/dAtA/report.txt", true),
            ("caf\u{e9}.txt", "nested/CAF\u{e9}.TXT", true),
            ("caf\u{e9}.txt", "nested/CAF\u{c9}.TXT", false),
            ("?.txt", "\u{e9}.txt", false),
            ("??.txt", "\u{e9}.txt", true),
            ("[\u{e9}].txt", "\u{e9}.txt", false),
            ("[\u{e9}][\u{e9}].txt", "\u{e9}.txt", true),
            ("[\u{e9}][\u{e9}].txt", "\u{c9}.txt", false),
        ] {
            let (set, _) = ExcludeSet::compile(&ExcludeRules {
                globs: vec![pattern.into()],
                ..ExcludeRules::default()
            })?;
            assert_eq!(
                set.is_excluded(Path::new(path)),
                expected,
                "{pattern:?} against {path:?}"
            );
            assert_eq!(
                !set.matching(path).is_empty(),
                expected,
                "{pattern:?} against {path:?}"
            );
        }
        Ok(())
    }

    #[cfg(windows)]
    #[test]
    fn globs_preserve_lone_surrogates() -> anyhow::Result<()> {
        use std::ffi::OsString;
        use std::os::windows::ffi::OsStringExt;

        let path = OsString::from_wide(&[0xd800, u16::from(b'A')]);
        let other = OsString::from_wide(&[0xd801, u16::from(b'A')]);
        let replacement = Path::new("\u{fffd}A");
        assert_ne!(match_key(Path::new(&path)), match_key(Path::new(&other)));

        for (glob, matches_surrogate, matches_replacement) in [
            ("\u{fffd}a", false, true),
            ("??a", false, false),
            ("???a", true, true),
            ("[\u{fffd}][\u{fffd}][\u{fffd}]a", false, true),
        ] {
            let (rules, _) = ExcludeSet::compile(&ExcludeRules {
                globs: vec![glob.into()],
                ..ExcludeRules::default()
            })?;
            for (path, expected) in [
                (Path::new(&path), matches_surrogate),
                (Path::new(&other), matches_surrogate),
                (replacement, matches_replacement),
            ] {
                assert_eq!(
                    rules.is_excluded(path),
                    expected,
                    "{glob:?} against {path:?}"
                );
                assert_eq!(
                    !rules.matching(path).is_empty(),
                    expected,
                    "{glob:?} against {path:?}"
                );
            }
        }
        Ok(())
    }

    #[test]
    fn star_before_fixed_wildcard_tail() -> anyhow::Result<()> {
        let (set, _) = ExcludeSet::compile(&ExcludeRules {
            globs: vec!["f*[1-9]0".into(), "x*?".into(), "/a/*[1-9]suffix".into()],
            ..ExcludeRules::default()
        })?;
        for path in ["C:/F10", "f9910", "xY", "/a/7suffix", "/a/long8suffix"] {
            assert!(set.is_excluded(Path::new(path)), "{path:?}");
        }
        for path in ["f00", "f/10", "x", "x/y", "/a/b/7suffix", "/a/0suffix"] {
            assert!(!set.is_excluded(Path::new(path)), "{path:?}");
        }
        Ok(())
    }

    #[test]
    fn matching_preserves_rule_order_and_duplicates() -> anyhow::Result<()> {
        let (set, _) = ExcludeSet::compile(&ExcludeRules {
            presets: vec!["pst".into()],
            globs: vec!["*.PST".into(), "junk".into(), "*.PST".into()],
            system_globs: vec!["*.pst".into()],
            ..ExcludeRules::default()
        })?;
        let expected = [
            ("preset pst", "**/*.pst"),
            ("glob", "**/*.PST"),
            ("glob", "**/*.PST"),
            ("FilesNotToBackup", "**/*.pst"),
        ]
        .map(|(origin, pattern)| (origin.into(), pattern.into()));
        assert_eq!(set.matching(r"C:\Users\mail.Pst"), expected);
        Ok(())
    }
}
