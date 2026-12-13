//! Error types and Result module.
//!
//! ## Error handling rules
//!
//! ### Visibility
//!
//! All `pub fn` (associated) functions need to return a `Result<T, RusticError> (==RusticResult<T>)`, if they are fallible.
//! As they are user facing and will cross the API boundary we need to make sure they are high-quality errors containing all
//! needed information and actionable guidance.
//!
//! `pub(crate) fn` visibility should use a local error and thus a Result and error type limited in visibility, e.g.
//! `pub(crate) type ArchiverResult<T> = Result<T, ArchiverErrorKind>`.
//!
//! ### Downgrading and Forwarding
//!
//! `RusticError`s should **not** be downgraded, instead we **upgrade** the function signature to contain a `RusticResult`.
//! For instance, if a function returns `Result<T, ArchiverErrorKind>` and we discover an error path that contains a `RusticError`,
//! we don't need to convert that into an `ArchiverErrorKind`, we should change the function signature, so it returns either a
//! `Result<T, RusticError> (==RusticResult<T>)` or nested results like `RusticResult<Result<T, ArchiverErrorKind>>`.
//! So even if the visibility of that function is `fn` or `pub(crate) fn` it should return a `RusticResult` containing a `RusticError`.
//!
//! If we `map_err` or `and_then` a `RusticError`, we don't want to create a new `RusticError` from it, but just attach some context
//! to it, e.g. `map_err(|e| e.attach_context("key", "value"))`, so we don't lose the original error. We can also change the error
//! kind with `map_err(|e| e.overwrite_kind(ErrorKind::NewKind))`. If we want to pre- or append to the guidance, we can use
//! `map_err(|e| e.append_guidance_line("new line"))` or `map_err(|e| e.prepend_guidance_line("new line"))`.
//! Guidance is a template. Use literal templates and pass interpolated values through
//! `attach_context` so braces in those values are displayed verbatim. Attach a matching
//! context entry for each placeholder in the template.
//!
//! ### Conversion and Nested Results
//!
//! Converting between different error kinds or their variants e.g. `TreeErrorKind::Channel` -> `ArchiverErrorKind::Channel`
//! should seldom happen (probably never?), as the caller is most likely not setup to handle such errors from a different layer,
//! so at this point, we should return either a `RusticError` indicating this is a hard error. Or use a nested Result, e.g.
//! `Result<Result<T, TreeErrorKind>, RusticError>`.
//!
//! Local error types in `pub fn` (associated) functions need to be manually converted into a `RusticError` with a good error message
//! and other important information, e.g. actionable guidance for the user.
//!
//! ### Backend traits
//!
//! By using `RusticResult` in our `Backend` traits, we also make sure, we get back presentable errors for our users.
//! We had them before as type erased errors, that we just bubbled up. Now we can provide more context and guidance.
//!
//! ### Traits
//!
//! All traits and implementations of (foreign) traits should use `RusticResult` as return type or `Box<RusticError>` as `Self::Err`.
//!
//! ### Display and Debug
//!
//! All types that we want to attach to an error should implement `Display` and `Debug` to provide a good error message and a nice way
//! to display the error.

use std::{
    backtrace::{Backtrace, BacktraceStatus},
    convert::Into,
    fmt::{self, Display},
};

/// Result type that is being returned from methods that can fail and thus have [`RusticError`]s.
pub type RusticResult<T, E = Box<RusticError>> = Result<T, E>;

/// Stable operator-facing codes for repository errors.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ErrorCode {
    /// Encrypted data failed its authentication check.
    AuthenticationFailed,
    /// No key authenticated with the supplied password.
    IncorrectPassword,
    /// Verified data differs from the original.
    VerificationMismatch,
    /// Stored file bytes do not hash to the file id.
    FileIdMismatch,
    /// Blob plaintext does not hash to the blob id.
    BlobIdMismatch,
    /// No usable key was found and key files were missing or unusable.
    KeyFilesUnusable,
    /// The config authenticates under none of the opened keys.
    ConfigUnderNoKey,
    /// A different file already exists under the requested name.
    FileExists,
    /// A repository file cannot be decrypted, decompressed or parsed.
    FileUndecodable,
    /// A repository file exceeds its read ceiling.
    FileTooLarge,
    /// The backend's config listing holds no config file.
    RepositoryConfigMissing,
}

impl ErrorCode {
    /// Returns the stable operator-facing code string.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AuthenticationFailed => "C001",
            Self::IncorrectPassword => "C002",
            Self::VerificationMismatch => "C003",
            Self::FileIdMismatch => "C004",
            Self::BlobIdMismatch => "C005",
            Self::KeyFilesUnusable => "C006",
            Self::ConfigUnderNoKey => "C007",
            Self::FileExists => "C008",
            Self::FileUndecodable => "C009",
            Self::FileTooLarge => "C010",
            Self::RepositoryConfigMissing => "C011",
        }
    }
}

impl Display for ErrorCode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

// NOTE:
//
// we use `an error related to {kind}` in the Display impl, so the variant display comments
// should be able to be used in a sentence.
//
/// [`ErrorKind`] describes the errors that can happen while executing a high-level command.
///
/// This is a non-exhaustive enum, so additional variants may be added in future. It is
/// recommended to match against the wildcard `_` instead of listing all possible variants,
/// to avoid problems when new variants are added.
#[non_exhaustive]
#[derive(thiserror::Error, Debug, displaydoc::Display, Default, Clone, Copy, PartialEq, Eq)]
pub enum ErrorKind {
    /// the backend
    Backend,
    /// the configuration
    Configuration,
    /// cryptographic operations
    Cryptography,
    /// running an external command
    ExternalCommand,
    /// internal operations
    // Blob, Pack, Index, Tree Errors
    // Compression, Parsing, Multithreading etc.
    // These are deep errors that are not expected to be handled by the user.
    Internal,
    /// invalid user input
    InvalidInput,
    /// input/output operations
    InputOutput,
    /// a key
    Key,
    /// general operations
    #[default]
    Other,
    /// credentials handling
    Credentials,
    /// the repository
    Repository,
    /// damaged repository data
    RepositoryDamage,
    /// a stopped operation
    Stopped,
    /// unsupported operations
    Unsupported,
    /// verification
    Verification,
}

#[derive(thiserror::Error, Debug)]
#[non_exhaustive]
/// Errors from hodd repository operations.
pub struct RusticError {
    /// The kind of the error.
    kind: ErrorKind,

    /// The error message with guidance.
    guidance: String,

    /// Error code.
    error_code: Option<ErrorCode>,

    /// Whether to ask the user to report the error.
    ask_report: bool,

    /// The context of the error.
    context: Vec<(String, String)>,

    /// Chain to the cause of the error.
    source: Option<Box<dyn std::error::Error + Send + Sync>>,

    /// Backtrace of the error.
    ///
    // Need to use option, otherwise thiserror will not be able to derive the Error trait.
    backtrace: Option<Backtrace>,
}

impl Display for RusticError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        writeln!(f, "hodd encountered an error related to `{}`.", self.kind)?;

        writeln!(f)?;
        writeln!(f, "Message:")?;
        let (guidance, used_context) = self.render_guidance();
        writeln!(f, "{guidance}")?;

        if self.ask_report {
            writeln!(f)?;

            writeln!(f, "This may be a bug in hodd.")?;
        }

        writeln!(f)?;
        writeln!(f)?;

        writeln!(f, "Some additional details ...")?;

        if used_context.contains(&false) {
            writeln!(f)?;
            writeln!(f, "Context:")?;
            self.context
                .iter()
                .zip(used_context)
                .filter(|(_, used)| !used)
                .try_for_each(|((key, value), _)| writeln!(f, "- {key}: {value}"))?;
        }

        if let Some(cause) = &self.source {
            writeln!(f)?;
            writeln!(f, "Caused by:")?;
            writeln!(f, "{cause}")?;
            if let Some(source) = cause.source() {
                write!(f, " : (source: {source})")?;
            }
            writeln!(f)?;
        }

        // Only a captured backtrace is shown: no developer hint about enabling one goes
        // into operator text.
        if let Some(backtrace) = &self.backtrace
            && backtrace.status() == BacktraceStatus::Captured
        {
            writeln!(f)?;
            writeln!(f, "Backtrace:")?;
            write!(f, "{backtrace}")?;
        }

        Ok(())
    }
}

// Accessors for anything we do want to expose publicly.
impl RusticError {
    /// Creates a new error with the given kind and guidance.
    pub fn new(kind: ErrorKind, guidance: impl Into<String>) -> Box<Self> {
        Box::new(Self {
            kind,
            guidance: guidance.into(),
            context: Vec::default(),
            source: None,
            error_code: None,
            ask_report: false,
            // Captured by `ask_report` only: an expected outcome (a wrong password, a file
            // that exists) has no use for one, and capturing for every error would make
            // the cost of each depend on the process's RUST_BACKTRACE.
            backtrace: None,
        })
    }

    /// Creates a new error with the given kind and guidance.
    pub fn with_source(
        kind: ErrorKind,
        guidance: impl Into<String>,
        source: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Box<Self> {
        Self::new(kind, guidance).attach_source(source)
    }

    /// Returns the error classification.
    #[must_use]
    pub fn kind(&self) -> ErrorKind {
        self.kind
    }

    /// Checks if the error has a specific error code.
    pub fn is_code(&self, code: ErrorCode) -> bool {
        self.error_code == Some(code)
    }

    /// Checks if the error is due to an incorrect password
    pub fn is_incorrect_password(&self) -> bool {
        self.is_code(ErrorCode::IncorrectPassword)
    }

    /// Checks if the open found no repository config in the backend's listing
    pub fn is_repository_config_missing(&self) -> bool {
        self.is_code(ErrorCode::RepositoryConfigMissing)
    }

    /// Get a context value by key, if present.
    #[must_use]
    pub fn context_value(&self, key: &str) -> Option<&str> {
        self.context
            .iter()
            .find_map(|(k, v)| (k == key).then_some(v.as_str()))
    }

    // Track which entries were used so the full display can print the remaining context.
    fn render_guidance(&self) -> (String, Vec<bool>) {
        if self.context.is_empty() {
            return (self.guidance.clone(), Vec::new());
        }

        let template = self.guidance.as_str();
        let mut rendered = String::with_capacity(template.len());
        let mut used = vec![false; self.context.len()];
        let mut copied = 0;
        for (start, _) in template.match_indices('{') {
            if start < copied {
                continue;
            }
            let tail = &template[start + 1..];
            for (index, (key, value)) in self.context.iter().enumerate() {
                if tail
                    .strip_prefix(key.as_str())
                    .is_some_and(|rest| rest.starts_with('}'))
                {
                    rendered.push_str(&template[copied..start]);
                    rendered.push_str(value);
                    used[index] = true;
                    copied = start + key.len() + 2;
                    break;
                }
            }
        }
        rendered.push_str(&template[copied..]);
        (rendered, used)
    }

    /// Returns a String representation for logging purposes.
    ///
    /// This is a more concise version of the error message.
    pub fn display_log(&self) -> String {
        use std::fmt::Write;

        let mut fmt = String::new();

        let (guidance, _) = self.render_guidance();
        _ = write!(fmt, "Error: {guidance}");

        _ = write!(fmt, " (kind: related to {}", self.kind);

        if let Some(code) = &self.error_code {
            _ = write!(fmt, ", code: {code}");
        }

        _ = write!(fmt, ")");

        if let Some(cause) = &self.source {
            _ = write!(fmt, ": caused by: {cause}");

            if let Some(source) = cause.source() {
                _ = write!(fmt, " : (source: {source})");
            }
        }

        fmt
    }
}

// Setters for anything we do want to expose publicly.
//
// These were initially generated by `derive_setters`,
// and then manually adjusted to return `Box<Self>` instead of `Self` which
// unfortunately is not possible with the current version of the `derive_setters`.
//
// BEWARE! `attach_context` is manually implemented to allow for multiple contexts
// to be added and is not generated by `derive_setters`.
impl RusticError {
    // FileArchiver adds I/O classification while preserving chunk-read error details.
    /// Attach what kind the error is.
    pub fn overwrite_kind(self, value: impl Into<ErrorKind>) -> Box<Self> {
        Box::new(Self {
            kind: value.into(),
            ..self
        })
    }

    /// Ask the user to report the error, capturing a backtrace here (where the error is
    /// marked) unless it already has one. Only these errors carry a backtrace; it is
    /// captured only when the process enabled backtraces.
    pub fn ask_report(self) -> Box<Self> {
        let backtrace = self.backtrace.or_else(|| Some(Backtrace::capture()));
        Box::new(Self {
            ask_report: true,
            backtrace,
            ..self
        })
    }

    /// Attach a chain to the cause of the error.
    pub fn attach_source(
        self,
        value: impl Into<Box<dyn std::error::Error + Send + Sync>>,
    ) -> Box<Self> {
        Box::new(Self {
            source: Some(value.into()),
            ..self
        })
    }

    /// Append a newline to the guidance message.
    /// This is useful for adding additional information to the guidance.
    pub fn append_guidance_line(self, value: impl Into<String>) -> Box<Self> {
        Box::new(Self {
            guidance: format!("{}\n{}", self.guidance, value.into()),
            ..self
        })
    }

    /// Prepend a newline to the guidance message.
    /// This is useful for adding additional information to the guidance.
    pub fn prepend_guidance_line(self, value: impl Into<String>) -> Box<Self> {
        Box::new(Self {
            guidance: format!("{}\n{}", value.into(), self.guidance),
            ..self
        })
    }

    // IMPORTANT: This is manually implemented to allow for multiple contexts to be added.
    /// Attach context to the error.
    pub fn attach_context(mut self, key: impl Into<String>, value: impl Into<String>) -> Box<Self> {
        self.context.push((key.into(), value.into()));
        Box::new(self)
    }

    /// Attach an error code.
    pub fn attach_error_code(self, value: ErrorCode) -> Box<Self> {
        Box::new(Self {
            error_code: Some(value),
            ..self
        })
    }
}

#[cfg(test)]
mod tests {
    use super::{ErrorKind, RusticError};

    #[test]
    fn guidance_expands_only_placeholders_in_the_template() {
        let err = RusticError::new(ErrorKind::Other, "{path} {path} {reason} {unknown}")
            .attach_context("path", "{reason}")
            .attach_context("reason", "unreadable")
            .attach_context("path", "duplicate")
            .attach_context("detail", "extra");

        let display = err.to_string();
        assert!(display.contains("Message:\n{reason} {reason} unreadable {unknown}\n"));
        assert!(display.contains("Context:\n- path: duplicate\n- detail: extra\n"));
        assert!(!display.contains("- reason:"));
        assert!(
            err.display_log()
                .starts_with("Error: {reason} {reason} unreadable {unknown} (")
        );
    }
}
