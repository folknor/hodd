//! Blocking REST backend for restic's rest-server protocol.
//!
//! Adapted from rustic_backend 0.8.0 `src/rest.rs` and `src/reqwest.rs` (Copyright the
//! rustic-rs team, Apache-2.0 OR MIT). Changes: blocking reqwest instead of a tokio runtime,
//! a hand-written retry loop instead of `backon`, and TLS through rustls with graviola.
//! The platform verifier checks TLS trust in the context of the account running hodd.
//! Also [`probe_config`], which keeps the HTTP status that rustic_backend's config probe
//! throws away. For per-host isolation, configure separate authenticated users and
//! private repositories on rest-server. A repository URL only chooses a path.
//!
//! There is deliberately no request limit here (no semaphore around requests). In one
//! process the callers already bound what is in flight by construction: an enumeration
//! reads with hodd-repo's fixed metadata reader count, enumerations run one after another,
//! and the backup walk has one parent-tree reader and one writer thread per packer. A cap
//! here at or above that changes nothing, one below it would only add a wait that no
//! budget or interrupt bounds, and no client-side cap can reach other processes, other
//! hosts, or server work that outlives a timed-out request. A load limit for the NAS as a
//! whole belongs to the server's admission, not to this client.

use std::io::Read;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use base64::{Engine, prelude::BASE64_STANDARD};
use bytes::Bytes;
use hodd_repo::{
    BackendFile, BytesList, ErrorKind, FILE_TOO_LARGE, FileSink, FileType, Id, ReadBackend,
    ReadWarningSink, RepositoryWarning, RusticError, RusticResult, WriteBackend, check_at_most,
    existing_file_conflict,
};
use log::{trace, warn};
use percent_encoding::percent_decode;
use reqwest::blocking::{Body, Client, RequestBuilder, Response};
use reqwest::header::{
    AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, HeaderMap, HeaderValue, RANGE,
    TRANSFER_ENCODING,
};
use reqwest::{Method, StatusCode, Url};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use zeroize::Zeroizing;

const DEFAULT_RETRY: usize = 5;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
// A zero timeout would not enforce the remaining request budget.
const MIN_REQUEST_TIMEOUT: Duration = Duration::from_millis(1);

/// Installs graviola as the process-wide rustls provider (reqwest's `rustls-no-provider`).
/// An earlier installation has unknown provenance, so only accept our own installation.
fn install_tls_provider() -> RusticResult<()> {
    static INSTALLED: OnceLock<bool> = OnceLock::new();
    if *INSTALLED.get_or_init(|| {
        rustls_graviola::default_provider()
            .install_default()
            .is_ok()
    }) {
        Ok(())
    } else {
        Err(RusticError::new(
            ErrorKind::Backend,
            "Cannot install graviola for REST TLS: a process-wide rustls provider is already installed.",
        ))
    }
}

/// Resolved REST settings shared by the probe, clients, and body readers.
#[derive(Debug, Clone, Copy, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct RestOptions {
    pub timeout: Duration,
    /// Required on the worker job even when `None` (the protocol's strictness rule).
    #[serde(deserialize_with = "Deserialize::deserialize")]
    pub http_connect_timeout: Option<Duration>,
    pub retry: usize,
}

impl Default for RestOptions {
    fn default() -> Self {
        Self {
            timeout: DEFAULT_TIMEOUT,
            http_connect_timeout: None,
            retry: DEFAULT_RETRY,
        }
    }
}

fn client(options: &RestOptions) -> RusticResult<Client> {
    client_with(options, reqwest::redirect::Policy::default())
}

fn client_with(
    options: &RestOptions,
    redirects: reqwest::redirect::Policy,
) -> RusticResult<Client> {
    install_tls_provider()?;
    let mut b = Client::builder()
        .user_agent(format!("hodd/{}", crate::worker::package_version()))
        .timeout(options.timeout)
        .redirect(redirects);
    if let Some(timeout) = options.http_connect_timeout {
        b = b.connect_timeout(timeout);
    }
    b.build().map_err(|e| {
        RusticError::with_source(ErrorKind::Backend, "building the HTTP client failed", e)
    })
}

/// A validated REST base URL, with routing and authentication kept separate.
#[derive(Clone, Debug, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case", deny_unknown_fields)]
pub struct RestTarget {
    #[serde(
        serialize_with = "serialize_base",
        deserialize_with = "deserialize_base"
    )]
    base: Url,
    #[serde(deserialize_with = "Deserialize::deserialize")]
    authorization: Option<Authorization>,
    options: RestOptions,
}

impl RestTarget {
    pub fn new(input: &str, options: RestOptions) -> RusticResult<Self> {
        let mut base = parse_http_url(input)?;
        let authorization = Authorization::from_userinfo(&base)?;
        redact_url(&mut base);
        if !base.path().ends_with('/') {
            let path = format!("{}/", base.path());
            base.set_path(&path);
        }
        Ok(Self {
            base,
            authorization,
            options,
        })
    }

    pub fn base(&self) -> &Url {
        &self.base
    }

    pub fn options(&self) -> &RestOptions {
        &self.options
    }
}

impl std::fmt::Display for RestTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}{}", REST_PREFIX, self.base)
    }
}

pub(crate) const REST_PREFIX: &str = "rest:";

fn parse_http_url(input: &str) -> RusticResult<Url> {
    let url = Url::parse(input).map_err(|e| {
        RusticError::with_source(
            ErrorKind::InvalidInput,
            "parsing the REST repository URL failed",
            e,
        )
    })?;
    if !matches!(url.scheme(), "http" | "https") || !url.has_host() {
        return Err(RusticError::new(
            ErrorKind::InvalidInput,
            "The REST repository URL must use HTTP or HTTPS and have a host.",
        ));
    }
    Ok(url)
}

fn serialize_base<S: Serializer>(base: &Url, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_str(base.as_str())
}

fn deserialize_base<'de, D: Deserializer<'de>>(deserializer: D) -> Result<Url, D::Error> {
    let input = Zeroizing::new(String::deserialize(deserializer)?);
    let url = parse_http_url(&input).map_err(serde::de::Error::custom)?;
    if url.as_str() != input.as_str()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.query().is_some()
        || url.fragment().is_some()
        || !url.path().ends_with('/')
    {
        return Err(serde::de::Error::custom(
            "expected a normalized REST base URL",
        ));
    }
    Ok(url)
}

/// The sensitive header shares a zeroized backing allocation with requests that use it.
#[derive(Clone, Debug)]
struct Authorization(HeaderValue);

impl Authorization {
    const PREFIX: &'static str = "Basic ";

    fn from_userinfo(url: &Url) -> RusticResult<Option<Self>> {
        if url.username().is_empty() && url.password().is_none() {
            return Ok(None);
        }
        let user = url.username();
        let password = url.password().unwrap_or_default();
        let mut credentials = Zeroizing::new(Vec::with_capacity(user.len() + 1 + password.len()));
        credentials.extend(percent_decode(user.as_bytes()));
        credentials.push(b':');
        credentials.extend(percent_decode(password.as_bytes()));
        if std::str::from_utf8(&credentials).is_err() {
            return Err(Self::invalid());
        }
        let size = base64::encoded_len(credentials.len(), true).ok_or_else(Self::invalid)?;
        let mut header = Zeroizing::new(String::with_capacity(Self::PREFIX.len() + size));
        header.push_str(Self::PREFIX);
        BASE64_STANDARD.encode_string(&credentials, &mut header);
        Self::from_header(header).map(Some)
    }

    fn from_header(value: Zeroizing<String>) -> RusticResult<Self> {
        let mut header = HeaderValue::from_maybe_shared(Bytes::from_owner(value))
            .map_err(|_| Self::invalid())?;
        header.set_sensitive(true);
        Ok(Self(header))
    }

    fn invalid() -> Box<RusticError> {
        RusticError::new(
            ErrorKind::InvalidInput,
            "Invalid REST repository URL userinfo.",
        )
    }
}

impl Serialize for Authorization {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(self.0.to_str().map_err(serde::ser::Error::custom)?)
    }
}

impl<'de> Deserialize<'de> for Authorization {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let value = Zeroizing::new(String::deserialize(deserializer)?);
        let payload = value
            .strip_prefix(Self::PREFIX)
            .ok_or_else(|| serde::de::Error::custom("expected Basic authorization"))?;
        let mut decoded = Zeroizing::new(vec![0; payload.len()]);
        let len = BASE64_STANDARD
            .decode_slice(payload, &mut decoded)
            .map_err(|_| serde::de::Error::custom("invalid Basic authorization"))?;
        let credentials = &decoded[..len];
        if !credentials.contains(&b':') || std::str::from_utf8(credentials).is_err() {
            return Err(serde::de::Error::custom("invalid Basic authorization"));
        }
        Self::from_header(value).map_err(serde::de::Error::custom)
    }
}

/// Removes URL components that must stay out of REST diagnostics.
fn redact_url(url: &mut Url) {
    _ = url.set_password(None);
    _ = url.set_username("");
    url.set_query(None);
    url.set_fragment(None);
}

/// Renders an already parsed URL for diagnostics.
pub(crate) fn redacted_url(url: &Url) -> String {
    let mut url = url.clone();
    redact_url(&mut url);
    url.to_string()
}

/// The supervisor's deadline for REST work before the worker starts. Request timeouts and
/// hodd's whole-body checks are cut to the time left, but a blocking reqwest body read uses
/// its timeout per read and cannot be interrupted when the deadline passes; the current
/// read can return after it. The caller checks the deadline after the REST step. This is
/// caller-owned, never configured or sent to the worker (which the supervisor kills
/// instead); clones share [`Budget::exhausted`].
#[derive(Clone, Debug)]
pub struct Budget {
    deadline: Instant,
    exhausted: Arc<AtomicBool>,
}

impl Budget {
    pub fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            exhausted: Arc::default(),
        }
    }

    /// Whether some request gave up because the deadline left no room for it.
    pub fn exhausted(&self) -> bool {
        self.exhausted.load(Ordering::SeqCst)
    }

    /// The request timeout: `timeout`, cut to what is left. Never zero, so an exhausted
    /// budget fails a request as a timeout rather than as a configuration error.
    fn clamp(&self, timeout: Duration) -> Duration {
        timeout.min(
            self.deadline
                .saturating_duration_since(Instant::now())
                .max(MIN_REQUEST_TIMEOUT),
        )
    }
}

/// Clamps a request timeout or hodd's whole-body check to the budget, if any. In reqwest's
/// blocking API, `Response::read` uses the request timeout for each read; it does not
/// enforce a cumulative timeout for the body. Hodd's body readers check that separately.
fn bounded(budget: Option<&Budget>, timeout: Duration) -> Duration {
    budget.map_or(timeout, |b| b.clamp(timeout))
}

/// Request context shared by the probe and the backend.
#[derive(Clone, Debug)]
struct Endpoint {
    target: RestTarget,
    budget: Option<Budget>,
}

impl Endpoint {
    fn new(target: &RestTarget, budget: Option<Budget>) -> Self {
        Self {
            target: target.clone(),
            budget,
        }
    }

    /// The request timeout, cut to the budget. Reqwest uses it for the send and each
    /// blocking body read; hodd's body readers separately use a current clamp as their
    /// cumulative body timeout.
    fn timeout(&self) -> Duration {
        bounded(self.budget.as_ref(), self.target.options.timeout)
    }

    fn request(&self, client: &Client, method: Method, url: Url) -> RequestBuilder {
        let mut request = client.request(method, url);
        if self.budget.is_some() {
            request = request.timeout(self.timeout());
        }
        match &self.target.authorization {
            Some(value) => request.header(AUTHORIZATION, value.0.clone()),
            None => request,
        }
    }
}

/// Result of `HEAD <url>/config`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Probe {
    Exists,
    Missing,
    Denied(u16),
    Other(String),
}

/// hodd's own repository probe: only a definitive 404 means "missing" (exit 10).
pub fn probe_config(
    target: &RestTarget,
    read_warnings: Option<&ReadWarningSink>,
    budget: Option<&Budget>,
) -> Probe {
    probe_config_backing_off(target, read_warnings, budget, FIRST_BACKOFF)
}

/// [`probe_config`] with its first retry backoff `first`.
fn probe_config_backing_off(
    target: &RestTarget,
    read_warnings: Option<&ReadWarningSink>,
    budget: Option<&Budget>,
    first: Duration,
) -> Probe {
    let probe = || -> RusticResult<Probe> {
        let options = target.options();
        let client = client(options)?;
        let endpoint = Endpoint::new(target, budget.cloned());
        let url = endpoint
            .target
            .base
            .join(FileType::CONFIG_NAME)
            .map_err(|e| {
                RusticError::with_source(ErrorKind::InvalidInput, "joining URL failed", e)
            })?;
        let result = retry(options.retry, first, read_warnings, budget, || {
            endpoint
                .request(&client, Method::HEAD, url.clone())
                .send()?
                .error_for_status()
        });
        Ok(match result {
            // Only 200 is evidence the config exists: a terminal 3xx (a 304, or a 302 with no
            // usable Location) or an unsolicited 204 or 206 survives `error_for_status`.
            Ok(r) if r.status() == StatusCode::OK => Probe::Exists,
            Ok(r) => Probe::Other(format!("HTTP {}", r.status())),
            Err(e) => match e.status() {
                Some(StatusCode::NOT_FOUND) => Probe::Missing,
                Some(status @ (StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)) => {
                    Probe::Denied(status.as_u16())
                }
                Some(status) => Probe::Other(format!("HTTP {status}")),
                None => Probe::Other(e.without_url().to_string()),
            },
        })
    };
    probe().unwrap_or_else(|e| Probe::Other(e.display_log()))
}

#[derive(Clone)]
pub struct RestBackend {
    endpoint: Endpoint,
    client: Client,
    /// Follows no redirects: `write_new` takes only a direct 2xx as an acknowledgement.
    publish_client: Client,
    /// [`FIRST_BACKOFF`] outside tests.
    first_backoff: Duration,
    read_warnings: Option<ReadWarningSink>,
}

fn backoff_error(mut err: reqwest::Error) -> Box<RusticError> {
    err.redact_diagnostic();
    // Nested transport errors may carry their own URLs.
    RusticError::new(
        ErrorKind::Backend,
        "REST request failed after retries: {request}.",
    )
    .attach_context("request", err.diagnostic())
}

/// What reading back a published file found.
enum ReadBack {
    /// The bytes written.
    Same,
    /// No such file (404).
    Missing,
    /// Other bytes.
    Other(Box<RusticError>),
    /// Reading failed; nothing is known.
    Unknown(Box<RusticError>),
}

/// A failed request attempt, as [`retry`] classifies it.
trait Transient: std::fmt::Display {
    /// Whether retrying cannot help.
    fn permanent(&self) -> bool;

    /// Removes sensitive URL components before the error can reach diagnostics.
    fn redact_diagnostic(&mut self) {}

    fn diagnostic(&self) -> String {
        self.to_string()
    }
}

impl Transient for reqwest::Error {
    fn permanent(&self) -> bool {
        self.status().is_some_and(permanent_status)
    }

    fn redact_diagnostic(&mut self) {
        if let Some(url) = self.url_mut() {
            redact_url(url);
        }
    }

    fn diagnostic(&self) -> String {
        // A server can supply its own reason phrase. Use the status code instead.
        match (self.status(), self.url()) {
            (Some(status), Some(url)) => format!("HTTP {status} for url ({})", redacted_url(url)),
            (Some(status), None) => format!("HTTP {status}"),
            (None, _) => self.to_string(),
        }
    }
}

fn permanent_status(status: StatusCode) -> bool {
    match status {
        StatusCode::REQUEST_TIMEOUT | StatusCode::TOO_MANY_REQUESTS => false,
        StatusCode::INSUFFICIENT_STORAGE => true,
        _ => status.is_client_error(),
    }
}

/// A failed attempt of a read whose body hodd reads itself.
enum Attempt {
    /// Sending, or an error status; retried as any request.
    Http(reqwest::Error),
    /// The body broke off or stalled; retried.
    Body(std::io::Error),
    /// A complete reply that is not what was requested; not retried.
    Refused(Box<RusticError>),
}

impl From<reqwest::Error> for Attempt {
    fn from(err: reqwest::Error) -> Self {
        Self::Http(err)
    }
}

impl Transient for Attempt {
    fn permanent(&self) -> bool {
        match self {
            Self::Http(err) => err.permanent(),
            Self::Body(_) => false,
            Self::Refused(_) => true,
        }
    }

    fn redact_diagnostic(&mut self) {
        if let Self::Http(err) = self {
            err.redact_diagnostic();
        }
    }
}

impl std::fmt::Display for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(err) => f.write_str(&err.diagnostic()),
            Self::Body(err) => write!(f, "reading the body failed: {err}"),
            Self::Refused(err) => f.write_str(&err.display_log()),
        }
    }
}

impl Attempt {
    fn into_error(self) -> Box<RusticError> {
        match self {
            Self::Http(err) => backoff_error(err),
            Self::Body(err) => RusticError::with_source(
                ErrorKind::Backend,
                "Reading a REST reply body failed after retries, see the log for details.",
                err,
            ),
            Self::Refused(err) => err,
        }
    }
}

fn refused(reason: &str) -> Box<RusticError> {
    RusticError::new(
        ErrorKind::Backend,
        "The server did not answer the range request with that range: {reason}.",
    )
    .attach_context("reason", reason.to_string())
}

/// Parses `bytes <first>-<last>/<total or *>` (RFC 9110 §14.4: the unit is
/// case-insensitive, the numbers plain decimal digits).
fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    fn number(s: &str) -> Option<u64> {
        if s.is_empty() || !s.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        s.parse().ok()
    }
    let (unit, rest) = value.split_once(' ')?;
    if !unit.eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (span, total) = rest.split_once('/')?;
    let (first, last) = span.split_once('-')?;
    let total = match total {
        "*" => None,
        t => Some(number(t)?),
    };
    Some((number(first)?, number(last)?, total))
}

/// Checks that the body is the stored bytes themselves: every content coding must be
/// `identity`, and every transfer coding a single `chunked` (which the HTTP stack removes);
/// any other would hand back coded bytes.
fn check_codings(headers: &HeaderMap) -> Result<(), String> {
    for (name, allowed) in [
        (CONTENT_ENCODING, "identity"),
        (TRANSFER_ENCODING, "chunked"),
    ] {
        for coding in headers.get_all(&name) {
            let plain = coding
                .to_str()
                .is_ok_and(|v| v.split(',').all(|c| c.trim().eq_ignore_ascii_case(allowed)));
            if !plain {
                return Err(format!(
                    "{name} {coding:?}, but reads address the stored bytes"
                ));
            }
        }
    }
    // The stack removes one chunked framing; a second would stay in the body.
    let chunked: usize = headers
        .get_all(TRANSFER_ENCODING)
        .iter()
        .map(|v| v.to_str().map_or(0, |v| v.split(',').count()))
        .sum();
    if chunked > 1 {
        return Err("chunked framing applied more than once".into());
    }
    Ok(())
}

/// A whole-file reply that is not the file; not retried.
fn refused_file(reason: &str) -> Box<RusticError> {
    RusticError::new(
        ErrorKind::Backend,
        "The server did not answer the file request with the file: {reason}.",
    )
    .attach_context("reason", reason.to_string())
}

/// The largest repository file: listings and pack offsets are `u32`, so no file the
/// repository can address is longer.
const MAX_FILE: u64 = u32::MAX as u64;

/// Checks a whole-file reply and returns its declared length, if any: it must be a `200`
/// (a `206` would satisfy its own Content-Length with part of the file), in no coding,
/// with one consistent Content-Length of at most [`MAX_FILE`].
fn check_file_reply(reply: &Response) -> Result<Option<u64>, Box<RusticError>> {
    check_whole_reply(reply, refused_file)
}

/// [`check_file_reply`] with its refusal worded by `refused_file`, for any reply that must
/// be one whole resource (a file or a listing).
fn check_whole_reply(
    reply: &Response,
    refused_file: fn(&str) -> Box<RusticError>,
) -> Result<Option<u64>, Box<RusticError>> {
    if reply.status() != StatusCode::OK {
        return Err(refused_file(&format!(
            "HTTP {} instead of 200 OK",
            reply.status()
        )));
    }
    let headers = reply.headers();
    check_codings(headers).map_err(|reason| refused_file(&reason))?;
    let mut declared = None;
    for len in headers.get_all(CONTENT_LENGTH) {
        let len = len.to_str().ok().and_then(|l| l.parse::<u64>().ok());
        match (len, declared) {
            (Some(len), None) if len <= MAX_FILE => declared = Some(len),
            (Some(len), Some(d)) if len == d => {}
            _ => {
                return Err(refused_file(&format!(
                    "Content-Length {:?} (at most {MAX_FILE} and one value allowed)",
                    headers.get_all(CONTENT_LENGTH).iter().collect::<Vec<_>>()
                )));
            }
        }
    }
    Ok(declared)
}

/// Reads at most one byte past the ceiling, leaving the caller to interpret a
/// short or overlong reply. Callers check the deadline where they accept bytes
/// or EOF so they can preserve their own error precedence.
struct BoundedBody<R> {
    reader: std::io::Take<R>,
    chunk: Vec<u8>,
    total: u64,
    max: u64,
    start: Instant,
    timeout: Duration,
}

impl<R: Read> BoundedBody<R> {
    fn new(reader: R, max: u64, timeout: Duration) -> Self {
        Self {
            reader: reader.take(max.saturating_add(1)),
            chunk: vec![0; 64 * 1024],
            total: 0,
            max,
            start: Instant::now(),
            timeout,
        }
    }

    fn read_chunk(&mut self) -> std::io::Result<usize> {
        loop {
            match self.reader.read(&mut self.chunk) {
                Ok(n) => {
                    self.total += n as u64;
                    return Ok(n);
                }
                Err(err) if err.kind() == std::io::ErrorKind::Interrupted => {}
                Err(err) => return Err(err),
            }
        }
    }

    fn over_limit(&self) -> bool {
        self.total > self.max
    }

    fn check_deadline(&self) -> std::io::Result<()> {
        if self.start.elapsed() > self.timeout {
            return Err(std::io::Error::new(
                std::io::ErrorKind::TimedOut,
                format!("body not complete after {:?}", self.timeout),
            ));
        }
        Ok(())
    }
}

/// Checks a whole-file reply against the caller's ceiling `limit` (see
/// [`ReadBackend::read_full_at_most`]) and returns the most body bytes to accept: its
/// Content-Length, or `limit` without one. A Content-Length above `limit` is refused
/// before any of the body is read.
fn check_file_limit(
    reply: &Response,
    tpe: FileType,
    id: &Id,
    limit: u32,
) -> Result<(u64, bool), Attempt> {
    let declared = check_file_reply(reply).map_err(Attempt::Refused)?;
    if let Some(declared) = declared {
        check_at_most(tpe, id, declared, limit).map_err(Attempt::Refused)?;
    }
    Ok((declared.unwrap_or(u64::from(limit)), declared.is_some()))
}

/// Reads a body of at most `max` bytes into `sink`, seeing one byte past it to refuse a
/// longer body. The limit is checked before a chunk is handed on, so an overrun passes
/// nothing on. With `exact` (`max` is the Content-Length) a body that ends short of it
/// broke off and is retried. The whole body must arrive within `timeout`, a cumulative
/// check starting at the first body read: reqwest's blocking `Response::read` applies
/// the request timeout to each read, so one read can return after this deadline. A body proven too long is refused (worded by `refuse`) even when
/// that proof came late. A failing `sink` ends the read without a retry. Ranged reads use
/// it in exact mode with the range length.
fn read_file_body(
    reply: &mut Response,
    max: u64,
    exact: bool,
    timeout: Duration,
    refuse: fn(&str) -> Box<RusticError>,
    sink: &mut dyn FnMut(&[u8]) -> RusticResult<()>,
) -> Result<(), Attempt> {
    let mut body = BoundedBody::new(reply, max, timeout);
    loop {
        let n = body.read_chunk().map_err(Attempt::Body)?;
        if n == 0 {
            body.check_deadline().map_err(Attempt::Body)?;
            break;
        }
        if body.over_limit() {
            let err = refuse(&format!("a body of more than {max} bytes"));
            return Err(Attempt::Refused(if exact {
                err
            } else {
                err.attach_error_code(FILE_TOO_LARGE)
            }));
        }
        sink(&body.chunk[..n]).map_err(Attempt::Refused)?;
        body.check_deadline().map_err(Attempt::Body)?;
    }
    if exact && body.total != max {
        return Err(Attempt::Body(std::io::Error::new(
            std::io::ErrorKind::UnexpectedEof,
            format!("body of {} bytes ended short of {max}", body.total),
        )));
    }
    Ok(())
}

/// A listing reply that is not a listing hodd accepts; not retried.
fn refused_listing(reason: &str) -> Box<RusticError> {
    RusticError::new(
        ErrorKind::Backend,
        "The server did not answer the listing request with a listing: {reason}.",
    )
    .attach_context("reason", reason.to_string())
}

/// The largest listing body read, the same sanity ceiling as [`MAX_FILE`]. It is a
/// compatibility cutoff (about 46 million entries in the v2 format), not a memory bound:
/// the parsed result, about 36 bytes per entry, is what a valid listing costs.
const MAX_LISTING: u64 = MAX_FILE;
/// The longest JSON string in a listing, in raw (escaped) bytes. A file name is at most
/// 255 bytes on the filesystems rest-server stores on, six times that fully escaped.
const MAX_LISTING_TOKEN: u64 = 4096;
/// The deepest array or object nesting in a listing; the v2 format needs two levels, the
/// rest leaves room for fields a server adds and hodd ignores.
const MAX_LISTING_DEPTH: u32 = 128;

/// Marks an I/O error from [`ListingBody`] that refuses the reply, so it is told apart
/// from a transport error once `serde_json` hands it back.
#[derive(Debug)]
struct ListingRefused(String);

impl std::fmt::Display for ListingRefused {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.0)
    }
}

impl std::error::Error for ListingRefused {}

/// The body of a listing reply as `serde_json` reads it, bounding what the parser can be
/// made to hold. `serde_json` keeps each string token, and one entry per level of nesting
/// in a value it skips, in a scratch buffer that grows with the input; this scans the bytes
/// ahead of it and refuses a string longer than [`MAX_LISTING_TOKEN`] or nesting deeper
/// than [`MAX_LISTING_DEPTH`]. The body is at most its Content-Length (or [`MAX_LISTING`]
/// without one, a body seen one byte past that is refused, and one ending short of it
/// broke off. The whole body must arrive within `timeout`, as in [`read_file_body`]. Reqwest's
/// blocking read timeout is per read, however, so an in-progress read can return after the
/// cumulative body deadline before this reader detects it.
struct ListingBody<'a> {
    body: BoundedBody<&'a mut Response>,
    pos: usize,
    len: usize,
    declared: Option<u64>,
    in_string: bool,
    escaped: bool,
    token: u64,
    depth: u32,
}

impl<'a> ListingBody<'a> {
    fn new(reply: &'a mut Response, declared: Option<u64>, timeout: Duration) -> Self {
        Self {
            body: BoundedBody::new(reply, declared.unwrap_or(MAX_LISTING), timeout),
            pos: 0,
            len: 0,
            declared,
            in_string: false,
            escaped: false,
            token: 0,
            depth: 0,
        }
    }

    fn refuse(reason: String) -> std::io::Error {
        std::io::Error::other(ListingRefused(reason))
    }

    /// Refills the buffer; `false` at the end of the body.
    fn refill(&mut self) -> std::io::Result<bool> {
        self.body.check_deadline()?;
        let n = self.body.read_chunk()?;
        self.body.check_deadline()?;
        if n == 0 {
            if let Some(declared) = self.declared
                && self.body.total != declared
            {
                return Err(std::io::Error::new(
                    std::io::ErrorKind::UnexpectedEof,
                    format!(
                        "body of {} bytes ended short of {declared}",
                        self.body.total
                    ),
                ));
            }
            return Ok(false);
        }
        if self.body.over_limit() {
            return Err(Self::refuse(format!(
                "a body of more than {} bytes",
                self.body.max
            )));
        }
        for i in 0..n {
            self.scan(self.body.chunk[i])?;
        }
        self.pos = 0;
        self.len = n;
        Ok(true)
    }

    fn scan(&mut self, b: u8) -> std::io::Result<()> {
        if self.in_string {
            self.token += 1;
            if self.token > MAX_LISTING_TOKEN {
                return Err(Self::refuse(format!(
                    "a string of more than {MAX_LISTING_TOKEN} bytes"
                )));
            }
            if self.escaped {
                self.escaped = false;
            } else if b == b'\\' {
                self.escaped = true;
            } else if b == b'"' {
                self.in_string = false;
            }
            return Ok(());
        }
        match b {
            b'"' => {
                self.in_string = true;
                self.token = 0;
            }
            b'[' | b'{' => {
                self.depth += 1;
                if self.depth > MAX_LISTING_DEPTH {
                    return Err(Self::refuse(format!(
                        "nesting deeper than {MAX_LISTING_DEPTH}"
                    )));
                }
            }
            b']' | b'}' => self.depth = self.depth.saturating_sub(1),
            _ => {}
        }
        Ok(())
    }
}

impl Read for ListingBody<'_> {
    fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
        if out.is_empty() || (self.pos == self.len && !self.refill()?) {
            return Ok(0);
        }
        let n = out.len().min(self.len - self.pos);
        out[..n].copy_from_slice(&self.body.chunk[self.pos..self.pos + n]);
        self.pos += n;
        Ok(n)
    }
}

/// Parses a v2 listing (`null` or an array of `{name, size}`) into the entries whose name
/// is an ID of `tpe`; other names are dropped, since a server may hold foreign files.
struct Listing(FileType);

impl<'de> serde::de::Visitor<'de> for Listing {
    type Value = Vec<(Id, u32)>;

    fn expecting(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("null or an array of {name, size}")
    }

    fn visit_none<E>(self) -> Result<Self::Value, E> {
        Ok(Vec::new())
    }

    fn visit_unit<E>(self) -> Result<Self::Value, E> {
        Ok(Vec::new())
    }

    fn visit_some<D: serde::Deserializer<'de>>(self, d: D) -> Result<Self::Value, D::Error> {
        d.deserialize_seq(self)
    }

    fn visit_seq<A: serde::de::SeqAccess<'de>>(self, mut seq: A) -> Result<Self::Value, A::Error> {
        #[derive(Deserialize)]
        struct ListEntry {
            name: String,
            size: u32,
        }
        let mut out = Vec::new();
        while let Some(e) = seq.next_element::<ListEntry>()? {
            if let Some(id) = Id::parse_some(&e.name, self.0) {
                out.push((id, e.size));
            }
        }
        Ok(out)
    }
}

/// Reads and parses a listing body through [`ListingBody`]. A body that broke off, stalled
/// or ended mid-value is retried; one refused by its bounds, or that is not a listing, is not.
fn read_listing(
    reply: &mut Response,
    declared: Option<u64>,
    timeout: Duration,
    tpe: FileType,
) -> Result<Vec<(Id, u32)>, Attempt> {
    let classify = |err: serde_json::Error| {
        if err.is_io() {
            let err = std::io::Error::from(err);
            match err
                .get_ref()
                .and_then(|e| e.downcast_ref::<ListingRefused>())
            {
                Some(refusal) => Attempt::Refused(refused_listing(&refusal.0)),
                None => Attempt::Body(err),
            }
        } else if err.is_eof() {
            Attempt::Body(std::io::Error::new(
                std::io::ErrorKind::UnexpectedEof,
                err.to_string(),
            ))
        } else {
            Attempt::Refused(refused_listing(&err.to_string()))
        }
    };
    let mut de = serde_json::Deserializer::from_reader(ListingBody::new(reply, declared, timeout));
    let list = serde::Deserializer::deserialize_option(&mut de, Listing(tpe)).map_err(classify)?;
    de.end().map_err(classify)?;
    Ok(list)
}

/// Compares a read-back body with `content` as it arrives, keeping at most one chunk:
/// `true` if it differs (a differing chunk, one running past `content`'s end, or a clean
/// end short of it). A body that breaks off or stalls is an error, since it proves nothing.
fn body_differs(reply: &mut Response, content: &[u8], timeout: Duration) -> Result<bool, Attempt> {
    let mut body = BoundedBody::new(reply, content.len() as u64, timeout);
    let mut pos = 0;
    loop {
        let n = body.read_chunk().map_err(Attempt::Body)?;
        if n == 0 {
            body.check_deadline().map_err(Attempt::Body)?;
            return Ok(pos != content.len());
        }
        if content.get(pos..pos + n) != Some(&body.chunk[..n]) {
            return Ok(true);
        }
        pos += n;
        body.check_deadline().map_err(Attempt::Body)?;
    }
}

/// Checks that `reply` claims to carry exactly the stored bytes `first..=last`.
fn check_range_reply(
    reply: &Response,
    first: u64,
    last: u64,
    length: u32,
) -> Result<(), Box<RusticError>> {
    if reply.status() != StatusCode::PARTIAL_CONTENT {
        return Err(refused(&format!(
            "HTTP {} instead of 206 Partial Content",
            reply.status()
        )));
    }
    let headers = reply.headers();
    check_codings(headers).map_err(|reason| refused(&reason))?;
    let ranges: Vec<&HeaderValue> = headers.get_all(CONTENT_RANGE).iter().collect();
    let range = match ranges.as_slice() {
        [one] => one.to_str().ok().and_then(parse_content_range),
        _ => None,
    };
    match range {
        Some((f, l, total)) if f == first && l == last && total.is_none_or(|t| t > last) => {}
        _ => return Err(refused(&format!("Content-Range {ranges:?}"))),
    }
    let lengths: Vec<&HeaderValue> = headers.get_all(CONTENT_LENGTH).iter().collect();
    if !lengths.is_empty()
        && !lengths.iter().all(|len| {
            len.to_str().ok().and_then(|l| l.parse::<u64>().ok()) == Some(u64::from(length))
        })
    {
        return Err(refused(&format!("Content-Length {lengths:?}")));
    }
    Ok(())
}

/// The buffer to reserve up front for a body whose read bound is `bound`: the bound
/// comes from the server or the caller, so at most 1 MiB is reserved before bytes arrive
/// and the rest grows as they do. The read bound itself is enforced by the reader.
#[allow(clippy::cast_possible_truncation)] // at most MAX_INITIAL_CAPACITY
fn initial_capacity(bound: u64) -> usize {
    const MAX_INITIAL_CAPACITY: u64 = 1 << 20;
    bound.min(MAX_INITIAL_CAPACITY) as usize
}

/// The first REST retry backoff; each later one doubles, up to 60 s.
const FIRST_BACKOFF: Duration = Duration::from_secs(1);

/// Retries transient failures with exponential backoff from `first`.
/// A retried POST that the server already stored answers 403 under
/// `--append-only` and is not retried. Through `write_bytes` (packs, indexes,
/// snapshots) it surfaces as an error; `write_new` (config, keys) instead reads the
/// file back and accepts matching bytes.
///
/// It gives up at once (returning the last error) on an interrupt, and with a [`Budget`]
/// when the next attempt could not start before the deadline, which marks the budget
/// exhausted. The backoff sleep watches for an interrupt with or without a budget; a
/// process that installed no handler (the worker, which the supervisor kills instead)
/// never sees one. The send/headers wait for an in-flight request uses its clamped timeout.
/// For a blocking response body, reqwest applies that request timeout per read, while hodd
/// checks cumulative body time after each read against a fresh clamp captured when body
/// reading begins; a read already in progress can therefore return after the budget deadline.
///
/// `first` is the first backoff: [`FIRST_BACKOFF`] from every production caller, zero in
/// tests that only count attempts.
fn retry<T, E: Transient>(
    retries: usize,
    first: Duration,
    read_warnings: Option<&ReadWarningSink>,
    budget: Option<&Budget>,
    mut op: impl FnMut() -> Result<T, E>,
) -> Result<T, E> {
    let mut delay = first;
    let mut attempt = 0;
    loop {
        match op() {
            Ok(v) => return Ok(v),
            Err(mut e) => {
                e.redact_diagnostic();
                if e.permanent() || attempt >= retries {
                    return Err(e);
                }
                if crate::interrupt::requested() {
                    return Err(e);
                }
                if let Some(budget) = budget
                    && Instant::now() + delay >= budget.deadline
                {
                    budget.exhausted.store(true, Ordering::SeqCst);
                    warn!(
                        "REST error {}; no time left before the deadline to retry",
                        e.diagnostic()
                    );
                    return Err(e);
                }
                let message = format!("REST error {}, retrying in {delay:?}", e.diagnostic());
                match read_warnings {
                    Some(read_warnings) => read_warnings(RepositoryWarning::RestRetry { message }),
                    None => warn!("{message}"),
                }
                if !backoff(delay) {
                    return Err(e);
                }
                delay = (delay * 2).min(Duration::from_secs(60));
                attempt += 1;
            }
        }
    }
}

/// Waits up to `delay`, returning false on an interrupt or a failed wait.
fn backoff(delay: Duration) -> bool {
    let end = Instant::now() + delay;
    loop {
        if crate::interrupt::requested() {
            return false;
        }
        let left = end.saturating_duration_since(Instant::now());
        if left.is_zero() {
            return true;
        }
        if let Err(err) = crate::platform::wait_for_interrupt(left) {
            warn!("could not wait before retrying REST request: {err}");
            return false;
        }
    }
}

impl RestBackend {
    pub fn new(target: &RestTarget, budget: Option<Budget>) -> RusticResult<Self> {
        let options = target.options();
        let client = client(options)?;
        Ok(Self {
            endpoint: Endpoint::new(target, budget),
            client,
            publish_client: client_with(options, reqwest::redirect::Policy::none())?,
            first_backoff: FIRST_BACKOFF,
            read_warnings: None,
        })
    }

    /// Retries at once instead of after [`FIRST_BACKOFF`], for tests that count attempts.
    #[cfg(test)]
    fn without_backoff(mut self) -> Self {
        self.first_backoff = Duration::ZERO;
        self
    }

    /// The current timeout, cut to the budget, for hodd's whole-body checks. Reqwest's
    /// timeout on the response remains the value chosen when its request was sent.
    fn timeout(&self) -> Duration {
        self.endpoint.timeout()
    }

    pub fn with_read_warnings(mut self, read_warnings: Option<ReadWarningSink>) -> Self {
        self.read_warnings = read_warnings;
        self
    }

    fn retry<T, E: Transient>(&self, op: impl FnMut() -> Result<T, E>) -> Result<T, E> {
        retry(
            self.endpoint.target.options.retry,
            self.first_backoff,
            self.read_warnings.as_ref(),
            self.endpoint.budget.as_ref(),
            op,
        )
    }

    /// Reads back a file `write_new` published and compares it with `content`.
    ///
    /// The body is compared as it arrives and never held, so the server cannot make it
    /// buffer more than `content`. Only a complete `200` reply in no coding is evidence: a
    /// reply that is not the file (a `206`, a coded body) leaves the outcome unknown.
    fn read_back(&self, tpe: FileType, id: &Id, url: &Url, content: &Bytes) -> ReadBack {
        let stored = self.retry(|| {
            let mut reply = self
                .endpoint
                .request(&self.publish_client, Method::GET, url.clone())
                .send()?;
            let status = reply.status();
            if status == StatusCode::NOT_FOUND {
                return Ok(Err(status));
            }
            reply = reply.error_for_status()?;
            if !reply.status().is_success() {
                return Ok(Err(reply.status()));
            }
            check_file_reply(&reply).map_err(Attempt::Refused)?;
            body_differs(&mut reply, content, self.timeout()).map(Ok)
        });
        match stored {
            Ok(Err(StatusCode::NOT_FOUND)) => ReadBack::Missing,
            Ok(Err(status)) => ReadBack::Unknown(
                RusticError::new(ErrorKind::Backend, "Reading back answered HTTP {status}.")
                    .attach_context("status", status.to_string()),
            ),
            Ok(Ok(false)) => ReadBack::Same,
            Ok(Ok(true)) => ReadBack::Other(existing_file_conflict(tpe, id)),
            Err(err) => ReadBack::Unknown(err.into_error()),
        }
    }

    fn url(&self, tpe: FileType, id: &Id) -> RusticResult<Url> {
        let path = if tpe == FileType::Config {
            FileType::CONFIG_NAME.to_string()
        } else {
            format!("{}/{}", tpe.dirname(), id.to_hex().as_str())
        };
        self.endpoint.target.base.join(&path).map_err(|e| {
            RusticError::with_source(ErrorKind::Internal, "joining URL for `{path}` failed", e)
                .attach_context("path", path)
        })
    }
}

impl ReadBackend for RestBackend {
    fn location(&self) -> String {
        self.endpoint.target.to_string()
    }

    /// Other types are listed with a GET that succeeds only with a complete `200` reply in
    /// no coding, read through [`read_listing`]'s bounds.
    fn list_with_size(&self, tpe: FileType) -> RusticResult<Vec<(Id, u32)>> {
        trace!("listing {tpe:?}");
        if tpe == FileType::Config {
            let url = self.url(tpe, &Id::default())?;
            let exists = self
                .retry(|| {
                    let r = self
                        .endpoint
                        .request(&self.client, Method::HEAD, url.clone())
                        .send()?;
                    if r.status() == StatusCode::NOT_FOUND {
                        return Ok(None);
                    }
                    Ok(Some(r.error_for_status()?.status()))
                })
                .map_err(backoff_error)?;
            // An empty listing means "repository config missing" (exit 10), so only a 404
            // says so and only a 200 says the config exists. Anything else that got past
            // `error_for_status` (a terminal 3xx, a 204) is an error, as in the probe.
            return match exists {
                None => Ok(Vec::new()),
                Some(StatusCode::OK) => Ok(vec![(Id::default(), 0)]),
                Some(status) => Err(RusticError::new(
                    ErrorKind::Backend,
                    "HEAD on the repository config answered HTTP {status}.",
                )
                .attach_context("status", status.to_string())),
            };
        }
        let url = self
            .endpoint
            .target
            .base
            .join(&format!("{}/", tpe.dirname()))
            .map_err(|e| RusticError::with_source(ErrorKind::Internal, "joining URL failed", e))?;
        self.retry(|| {
            let mut reply = self
                .endpoint
                .request(&self.client, Method::GET, url.clone())
                .header("Accept", "application/vnd.x.restic.rest.v2")
                .send()?
                .error_for_status()?;
            let declared = check_whole_reply(&reply, refused_listing).map_err(Attempt::Refused)?;
            read_listing(&mut reply, declared, self.timeout(), tpe)
        })
        .map_err(|failure| failure.into_error().attach_context("tpe", tpe.to_string()))
    }

    /// Succeeds only with a complete `200` reply in no coding whose body matches its
    /// Content-Length, and reads no more than that length, or `limit` without one, plus
    /// one byte; a Content-Length above `limit` is refused unread. Where the caller knows
    /// no size, `limit` is the largest file a repository can hold. Transport and body
    /// errors are retried; a reply that breaks these rules is not.
    fn read_full_at_most(&self, tpe: FileType, id: &Id, limit: u32) -> RusticResult<Bytes> {
        trace!("reading {tpe:?} {id}");
        let url = self.url(tpe, id)?;
        self.retry(|| -> Result<Bytes, Attempt> {
            let mut reply = self
                .endpoint
                .request(&self.client, Method::GET, url.clone())
                .send()?
                .error_for_status()?;
            let (max, exact) = check_file_limit(&reply, tpe, id, limit)?;
            let mut body = Vec::with_capacity(initial_capacity(max));
            read_file_body(
                &mut reply,
                max,
                exact,
                self.timeout(),
                refused_file,
                &mut |data| {
                    body.extend_from_slice(data);
                    Ok(())
                },
            )?;
            Ok(Bytes::from(body))
        })
        .map_err(|failure| {
            failure
                .into_error()
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_hex().to_string())
        })
    }

    /// [`Self::read_full`] handing the body to `sink` as it arrives instead of buffering
    /// it. Each attempt whose reply passes the whole-file checks calls
    /// [`FileSink::restart`] before handing over its first byte.
    fn read_full_into(&self, tpe: FileType, id: &Id, sink: &mut dyn FileSink) -> RusticResult<()> {
        trace!("reading {tpe:?} {id} into a sink");
        let url = self.url(tpe, id)?;
        self.retry(|| {
            let mut reply = self
                .endpoint
                .request(&self.client, Method::GET, url.clone())
                .send()?
                .error_for_status()?;
            let (max, exact) = check_file_limit(&reply, tpe, id, u32::MAX)?;
            sink.restart().map_err(Attempt::Refused)?;
            read_file_body(
                &mut reply,
                max,
                exact,
                self.timeout(),
                refused_file,
                &mut |data| sink.write(data),
            )
        })
        .map_err(|failure| {
            failure
                .into_error()
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_hex().to_string())
        })
    }

    /// Succeeds only with exactly the `length` stored bytes at `offset`: the reply must be a
    /// `206` whose `Content-Range` is the requested range, in no content coding, and its
    /// body is read only up to one byte past `length`. A server that ignores `Range` (a
    /// `200` with the whole file) is refused rather than buffered. Transport and body
    /// errors are retried; a complete reply that breaks these rules is not.
    fn read_partial(
        &self,
        tpe: FileType,
        id: &Id,
        offset: u32,
        length: u32,
    ) -> RusticResult<Bytes> {
        trace!("reading {tpe:?} {id} at {offset}+{length}");
        if length == 0 {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "Reading an empty range of {tpe}:{id} is not a request.",
            )
            .attach_context("tpe", tpe.to_string())
            .attach_context("id", id.to_hex().to_string()));
        }
        let url = self.url(tpe, id)?;
        let end = u64::from(offset) + u64::from(length) - 1;
        let range = format!("bytes={offset}-{end}");
        self.retry(|| -> Result<Bytes, Attempt> {
            let mut reply = self
                .endpoint
                .request(&self.client, Method::GET, url.clone())
                .header(RANGE, range.clone())
                .send()?
                .error_for_status()?;
            check_range_reply(&reply, u64::from(offset), end, length).map_err(Attempt::Refused)?;
            let mut body = Vec::with_capacity(initial_capacity(u64::from(length)));
            read_file_body(
                &mut reply,
                u64::from(length),
                true,
                self.timeout(),
                refused,
                &mut |data| {
                    body.extend_from_slice(data);
                    Ok(())
                },
            )?;
            Ok(Bytes::from(body))
        })
        .map_err(|failure| {
            failure
                .into_error()
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_hex().to_string())
                .attach_context("range", range.clone())
        })
    }
}

impl WriteBackend for RestBackend {
    fn create(&self) -> RusticResult<()> {
        let url = self
            .endpoint
            .target
            .base
            .join("?create=true")
            .map_err(|e| RusticError::with_source(ErrorKind::Internal, "joining URL failed", e))?;
        self.retry(|| {
            _ = self
                .endpoint
                .request(&self.client, Method::POST, url.clone())
                .send()?
                .error_for_status()?;
            Ok(())
        })
        .map_err(backoff_error)
    }

    fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()> {
        let tpe = file.file_type();
        trace!("writing {tpe:?} {id}");
        let url = self.url(tpe, id)?;
        let length = content.size();
        // Reqwest needs a replayable body to follow 307 and 308 redirects.
        let mut body = Vec::with_capacity(length);
        for b in content.slice() {
            body.extend_from_slice(b);
        }
        let body = Bytes::from(body);
        self.retry(|| {
            _ = self
                .endpoint
                .request(&self.client, Method::POST, url.clone())
                .header(CONTENT_LENGTH, length)
                .body(Body::from(body.clone()))
                .send()?
                .error_for_status()?;
            Ok(())
        })
        .map_err(backoff_error)
    }

    /// POSTs the file (retried like every write) and decides from what the attempts said:
    ///
    /// * A direct answer outside 2xx that is not an error (e.g. a redirect, which is not
    ///   followed): not acknowledged, an error.
    /// * Acknowledged: done for the config, which rest-server creates exclusively. Other
    ///   files are read back, since rest-server may acknowledge an upload whose name is
    ///   already taken; only different bytes fail (a failed readback is logged, the
    ///   acknowledgement stands).
    ///   This holds after an earlier 5xx too: rest-server syncs a file before its 2xx,
    ///   and in append-only mode answers 403 for a name already taken, so a later 2xx
    ///   means that attempt wrote and synced the file, and the readback checks its bytes.
    /// * The sequence ends in error after any attempt answered 5xx: the error stands even
    ///   if the bytes are now readable, since rest-server answers 500 when it stored the
    ///   file but could not sync it.
    /// * Otherwise (lost replies, then 403 or no answer): the stored bytes decide. Over
    ///   REST this proves the file is visible; whether the server synced it after a lost
    ///   reply cannot be asked.
    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        trace!("publishing {tpe:?} {id}");
        let url = self.url(tpe, id)?;
        let length = content.len();
        let mut server_error: Option<String> = None;
        // Redirects are not followed (a 303 would turn the POST into a GET whose 200
        // acknowledges something else); only a direct 2xx acknowledges the upload.
        let posted = self.retry(|| {
            let reply = self
                .endpoint
                .request(&self.publish_client, Method::POST, url.clone())
                .header(CONTENT_LENGTH, length)
                .body(Body::from(content.clone()))
                .send()?;
            if reply.status().is_server_error() {
                server_error = Some(reply.status().to_string());
            }
            Ok(reply.error_for_status()?.status())
        });
        let posted = match posted {
            Ok(status) if !status.is_success() => {
                return Err(RusticError::new(
                    ErrorKind::Backend,
                    "Publishing {tpe}:{id} answered HTTP {status}; the upload is not acknowledged.",
                )
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_hex().to_string())
                .attach_context("status", status.to_string()));
            }
            posted => posted.map(|_| ()).map_err(backoff_error),
        };
        match posted {
            Ok(()) if tpe == FileType::Config => Ok(()),
            Ok(()) => match self.read_back(tpe, id, &url, &content) {
                ReadBack::Same => Ok(()),
                ReadBack::Missing => Err(RusticError::new(
                    ErrorKind::Backend,
                    "{tpe}:{id} was acknowledged but is not there.",
                )
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_hex().to_string())),
                ReadBack::Other(err) => Err(err),
                ReadBack::Unknown(err) => {
                    warn!(
                        "repository {}: {tpe} {} was acknowledged but could not be read back: {}",
                        self.endpoint.target.base(),
                        id.to_hex().as_str(),
                        err.display_log()
                    );
                    Ok(())
                }
            },
            Err(err) => {
                if let Some(status) = server_error {
                    return Err(err
                        .prepend_guidance_line(
                            "An attempt to publish {published_tpe} {published_id} answered \
                             HTTP {published_status}: the server may have stored it without \
                             making it durable.",
                        )
                        .attach_context("published_tpe", tpe.to_string())
                        .attach_context("published_id", id.to_hex().to_string())
                        .attach_context("published_status", status));
                }
                match self.read_back(tpe, id, &url, &content) {
                    ReadBack::Same => Ok(()),
                    ReadBack::Missing => Err(err),
                    ReadBack::Other(readback) | ReadBack::Unknown(readback) => Err(err
                        .prepend_guidance_line(
                            "Reading {published_tpe} {published_id} back: {readback}",
                        )
                        .attach_context("published_tpe", tpe.to_string())
                        .attach_context("published_id", id.to_hex().to_string())
                        .attach_context("readback", readback.display_log())),
                }
            }
        }
    }

    fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        trace!("removing {tpe:?} {id}");
        let url = self.url(tpe, id)?;
        self.retry(|| {
            _ = self
                .endpoint
                .request(&self.client, Method::DELETE, url.clone())
                .send()?
                .error_for_status()?;
            Ok(())
        })
        .map_err(backoff_error)
    }
}

#[cfg(test)]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpListener;
    use std::sync::mpsc;
    use std::thread;

    use super::*;

    #[test]
    fn rest_client_rejects_an_existing_tls_provider() -> anyhow::Result<()> {
        // Use a fresh process because the provider is global and cannot be reset.
        const CHILD: &str = "HODD_TEST_EXISTING_TLS_PROVIDER";
        if std::env::var_os(CHILD).is_none() {
            let test = format!(
                "{}::rest_client_rejects_an_existing_tls_provider",
                module_path!().trim_start_matches("hodd::")
            );
            let output = std::process::Command::new(std::env::current_exe()?)
                .args(["--exact", &test])
                .env(CHILD, "1")
                .output()?;
            // A filter that matched nothing would also exit 0, having proved nothing.
            assert!(
                output.status.success()
                    && String::from_utf8_lossy(&output.stdout).contains("running 1 test\n"),
                "{}\n{}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr)
            );
            return Ok(());
        }

        let mut provider = rustls_graviola::default_provider();
        provider.cipher_suites.reverse();
        assert!(provider.install_default().is_ok());
        let Err(error) = client(&RestOptions::default()) else {
            panic!("REST client accepted an existing TLS provider");
        };
        assert!(
            error
                .display_log()
                .contains("a process-wide rustls provider is already installed")
        );
        Ok(())
    }

    struct Flaky;

    impl std::fmt::Display for Flaky {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("flaky")
        }
    }

    impl Transient for Flaky {
        fn permanent(&self) -> bool {
            false
        }
    }

    #[test]
    fn retry_gives_up_when_no_attempt_fits_the_budget() {
        let budget = Budget::new(Instant::now() + Duration::from_millis(500));
        let mut attempts = 0;
        let started = Instant::now();
        let result: Result<(), Flaky> = retry(5, FIRST_BACKOFF, None, Some(&budget), || {
            attempts += 1;
            Err(Flaky)
        });
        assert!(result.is_err());
        // The first backoff (1 s) already passes the deadline: no sleep, no retry.
        assert_eq!(attempts, 1);
        assert!(budget.exhausted());
        assert!(started.elapsed() < Duration::from_millis(500));
    }

    #[test]
    fn budget_clamps_the_request_timeout_but_never_to_zero() {
        let budget = Budget::new(Instant::now());
        assert_eq!(budget.clamp(DEFAULT_TIMEOUT), Duration::from_millis(1));
        let later = Budget::new(Instant::now() + Duration::from_secs(3600));
        assert_eq!(
            later.clamp(Duration::from_secs(10)),
            Duration::from_secs(10)
        );
    }

    #[test]
    fn bounded_body_reads_only_one_byte_past_the_limit() -> anyhow::Result<()> {
        let mut input = &b"abcdef"[..];
        let mut body = BoundedBody::new(&mut input, 3, Duration::from_secs(1));
        assert_eq!(body.read_chunk()?, 4);
        assert_eq!(&body.chunk[..4], b"abcd");
        assert!(body.over_limit());
        assert_eq!(body.read_chunk()?, 0);
        assert_eq!(input, b"ef");
        Ok(())
    }

    /// The error of a result that must be one, without `unwrap_err`.
    fn unwrap_error<T: std::fmt::Debug, E>(result: Result<T, E>) -> E {
        match result {
            Err(err) => err,
            Ok(value) => panic!("expected an error, got {value:?}"),
        }
    }

    #[test]
    fn bounded_body_retries_interrupted_reads_and_counts_only_bytes_read() -> anyhow::Result<()> {
        struct InterruptOnce(Option<&'static [u8]>);

        impl Read for InterruptOnce {
            fn read(&mut self, out: &mut [u8]) -> std::io::Result<usize> {
                match &mut self.0 {
                    Some(input) => input.read(out),
                    None => {
                        self.0 = Some(b"abc");
                        Err(std::io::ErrorKind::Interrupted.into())
                    }
                }
            }
        }

        let mut body = BoundedBody::new(InterruptOnce(None), 3, Duration::from_secs(1));
        assert_eq!(body.read_chunk()?, 3);
        assert_eq!(body.read_chunk()?, 0);
        assert_eq!(body.total, 3);
        assert!(!body.over_limit());
        Ok(())
    }

    #[test]
    fn bounded_body_reports_elapsed_deadline_as_timeout() {
        let timeout = Duration::from_secs(1);
        let mut body = BoundedBody::new(std::io::empty(), 0, timeout);
        body.start -= timeout * 2;
        assert_eq!(
            unwrap_error(body.check_deadline()).kind(),
            std::io::ErrorKind::TimedOut
        );
    }

    #[test]
    fn request_timeout_is_retryable() {
        assert!(!permanent_status(StatusCode::REQUEST_TIMEOUT));
    }

    #[test]
    fn too_many_requests_is_retryable() {
        assert!(!permanent_status(StatusCode::TOO_MANY_REQUESTS));
    }

    #[test]
    fn insufficient_storage_is_permanent() {
        assert!(permanent_status(StatusCode::INSUFFICIENT_STORAGE));
    }

    #[test]
    fn forbidden_is_permanent() {
        assert!(permanent_status(StatusCode::FORBIDDEN));
    }

    #[test]
    fn internal_server_error_is_retryable() {
        assert!(!permanent_status(StatusCode::INTERNAL_SERVER_ERROR));
    }

    /// Answers every request with `status` and reports request lines and headers.
    fn server(status: &'static str) -> (String, mpsc::Receiver<Vec<String>>) {
        serve(response(status, ""))
    }

    fn response(status: &str, body: &str) -> String {
        format!("HTTP/1.1 {status}\r\nconnection: close\r\n\r\n{body}")
    }

    /// Answers every request with the raw `reply`.
    fn serve(reply: String) -> (String, mpsc::Receiver<Vec<String>>) {
        serve_with(move |_| Some(reply.clone()))
    }

    /// Chooses a reply from the request line. A missing reply closes the connection.
    #[expect(
        clippy::disallowed_methods,
        reason = "test server thread: a thread that cannot start fails the test"
    )]
    fn serve_with(
        mut reply_to: impl FnMut(&str) -> Option<String> + Send + 'static,
    ) -> (String, mpsc::Receiver<Vec<String>>) {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind a loopback port");
        let addr = listener.local_addr().expect("the bound address");
        let (tx, rx) = mpsc::channel();
        thread::spawn(move || {
            for stream in listener.incoming() {
                let mut stream = stream.expect("accept a connection");
                let mut reader = BufReader::new(stream.try_clone().expect("clone the stream"));
                let mut lines = Vec::new();
                loop {
                    let mut line = String::new();
                    if reader.read_line(&mut line).expect("read a request line") == 0 {
                        break;
                    }
                    let line = line.trim_end().to_ascii_lowercase();
                    if line.is_empty() {
                        break;
                    }
                    lines.push(line);
                }
                let len = lines
                    .iter()
                    .find_map(|h| h.strip_prefix("content-length: "))
                    .map_or(0, |l| l.parse().expect("a numeric content-length"));
                _ = std::io::copy(&mut reader.by_ref().take(len), &mut std::io::sink());
                let Some(request) = lines.first() else {
                    continue;
                };
                let reply = reply_to(request);
                // Record the request before writing the reply or closing the connection,
                // so callers can count requests as soon as the backend call returns.
                _ = tx.send(lines);
                if let Some(reply) = reply {
                    _ = stream.write_all(reply.as_bytes());
                }
            }
        });
        (format!("http://{addr}/repo/"), rx)
    }

    #[test]
    fn probe_classifies_status() -> anyhow::Result<()> {
        let options = RestOptions {
            retry: 1,
            ..RestOptions::default()
        };
        for (status, expected, requests) in [
            ("404 Not Found", Probe::Missing, 1),
            ("401 Unauthorized", Probe::Denied(401), 1),
            ("403 Forbidden", Probe::Denied(403), 1),
            ("200 OK", Probe::Exists, 1),
            ("302 Found", Probe::Other("HTTP 302 Found".into()), 1),
            (
                "204 No Content",
                Probe::Other("HTTP 204 No Content".into()),
                1,
            ),
            (
                "500 Internal Server Error",
                Probe::Other("HTTP 500 Internal Server Error".into()),
                2,
            ),
        ] {
            let (url, rx) = server(status);
            let (warnings_tx, warnings_rx) = mpsc::channel();
            let read_warnings: ReadWarningSink = std::sync::Arc::new(move |warning| {
                warnings_tx
                    .send(warning)
                    .expect("the receiver outlives the sink");
            });
            assert_eq!(
                probe_config_backing_off(
                    &RestTarget::new(&url, options)?,
                    Some(&read_warnings),
                    None,
                    Duration::ZERO
                ),
                expected
            );
            assert_eq!(rx.try_iter().count(), requests);
            let warnings: Vec<_> = warnings_rx.try_iter().collect();
            assert_eq!(warnings.len(), requests - 1);
            assert!(warnings.iter().all(|warning| matches!(
                warning,
                RepositoryWarning::RestRetry { message } if message.contains("retrying in")
            )));
        }
        Ok(())
    }

    #[test]
    fn config_listing_rejects_redirect_without_location() -> anyhow::Result<()> {
        let (url, rx) = server("302 Found");
        let options = RestOptions {
            retry: 1,
            ..RestOptions::default()
        };
        let backend = RestBackend::new(&RestTarget::new(&url, options)?, None)?.without_backoff();

        let error = unwrap_error(backend.list_with_size(FileType::Config));
        assert!(error.display_log().contains("HTTP 302"), "{error}");
        let requests: Vec<_> = rx.try_iter().collect();
        assert_eq!(requests.len(), 1);
        assert!(requests[0][0].starts_with("head /repo/config "));
        Ok(())
    }

    #[test]
    fn append_only_403_on_write_is_not_retried() -> anyhow::Result<()> {
        let (url, rx) = server("403 Forbidden");
        let opts = RestOptions {
            retry: 3,
            ..RestOptions::default()
        };
        let be = RestBackend::new(&RestTarget::new(&url, opts)?, None)?;
        let mut content = BytesList::from(vec![1u8; 1000]);
        content.add(Bytes::from(vec![2u8; 24]));
        assert!(
            be.write_bytes(BackendFile::Snapshot, &Id::default(), content)
                .is_err()
        );
        let reqs: Vec<_> = rx.try_iter().collect();
        assert_eq!(reqs.len(), 1);
        assert!(reqs[0][0].starts_with("post /repo/snapshots/"));
        assert!(reqs[0].iter().any(|h| h == "content-length: 1024"));
        Ok(())
    }

    /// Reads 4 bytes at offset 2 from a server sending `reply`; returns the result and the
    /// number of requests made.
    fn read_range(reply: &str) -> (RusticResult<Bytes>, usize) {
        let (url, rx) = serve(reply.to_string());
        let opts = RestOptions {
            retry: 2,
            ..RestOptions::default()
        };
        let be = RestBackend::new(&RestTarget::new(&url, opts).expect("valid test URL"), None)
            .expect("a backend for the test server")
            .without_backoff();
        let read = be.read_partial(FileType::Pack, &Id::default(), 2, 4);
        let reqs: Vec<_> = rx.try_iter().collect();
        (read, reqs.len())
    }

    #[test]
    fn read_partial_takes_only_the_requested_range() -> anyhow::Result<()> {
        let (read, reqs) = read_range(
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 2-5/10\r\n\
             content-length: 4\r\nconnection: close\r\n\r\ncdef",
        );
        assert_eq!(read?, Bytes::from_static(b"cdef"));
        assert_eq!(reqs, 1);

        // A total of `*`, the unit in any case and no Content-Length (body ends at close)
        // are allowed.
        let (read, _) = read_range(
            "HTTP/1.1 206 Partial Content\r\ncontent-range: Bytes 2-5/*\r\n\
             connection: close\r\n\r\ncdef",
        );
        assert_eq!(read?, Bytes::from_static(b"cdef"));

        // Each of these is a complete reply that is not the range, refused without retry.
        for reply in [
            // the server ignored Range, even though the body happens to be 4 bytes
            "HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\nabcd",
            // another range
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-3/10\r\n\
             content-length: 4\r\nconnection: close\r\n\r\nabcd",
            // a range past the end of the file
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 2-5/5\r\n\
             content-length: 4\r\nconnection: close\r\n\r\ncdef",
            // a second, conflicting Content-Range
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 2-5/10\r\n\
             content-range: bytes 0-3/10\r\ncontent-length: 4\r\nconnection: close\r\n\r\ncdef",
            // a signed number
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes +2-5/10\r\n\
             content-length: 4\r\nconnection: close\r\n\r\ncdef",
            // a coding behind an identity line
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 2-5/10\r\n\
             content-encoding: identity\r\ncontent-encoding: gzip\r\n\
             content-length: 4\r\nconnection: close\r\n\r\ncdef",
            // a transfer coding besides chunked
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 2-5/10\r\n\
             transfer-encoding: gzip, chunked\r\nconnection: close\r\n\r\n4\r\ncdef\r\n0\r\n\r\n",
            // chunked framing applied twice
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 2-5/10\r\n\
             transfer-encoding: chunked, chunked\r\nconnection: close\r\n\r\n\
             9\r\n1\r\nc\r\n0\r\n\r\n0\r\n\r\n",
            // no Content-Range
            "HTTP/1.1 206 Partial Content\r\ncontent-length: 4\r\nconnection: close\r\n\r\ncdef",
            // a coded body
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 2-5/10\r\n\
             content-encoding: gzip\r\ncontent-length: 4\r\nconnection: close\r\n\r\ncdef",
            // a Content-Length other than the range
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 2-5/10\r\n\
             content-length: 8\r\nconnection: close\r\n\r\ncdefghij",
            // a body longer than the range, ended by close
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 2-5/10\r\n\
             connection: close\r\n\r\ncdefghij",
        ] {
            let (read, reqs) = read_range(reply);
            assert!(read.is_err(), "{reply}");
            assert_eq!(reqs, 1, "{reply}");
        }

        // A clean EOF before the requested range ends is a broken-off body and is retried.
        let (short, reqs) = read_range(
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 2-5/10\r\n\
             connection: close\r\n\r\ncd",
        );
        assert!(short.is_err());
        assert_eq!(reqs, 3);
        Ok(())
    }

    /// Reads a whole file from a server sending `reply`; returns the result and the number
    /// of requests made.
    fn read_file(reply: &str) -> (RusticResult<Bytes>, usize) {
        read_file_with(reply, |be| {
            be.read_full_at_most(FileType::Pack, &Id::default(), u32::MAX)
        })
    }

    /// Runs `read` against a server sending `reply`; returns the result and the number of
    /// requests made.
    fn read_file_with<T>(reply: &str, read: impl FnOnce(&RestBackend) -> T) -> (T, usize) {
        let (url, rx) = serve(reply.to_string());
        let opts = RestOptions {
            retry: 2,
            timeout: Duration::from_secs(5),
            ..RestOptions::default()
        };
        let be = RestBackend::new(&RestTarget::new(&url, opts).expect("valid test URL"), None)
            .expect("a backend for the test server")
            .without_backoff();
        let read = read(&be);
        let reqs: Vec<_> = rx.try_iter().collect();
        (read, reqs.len())
    }

    #[test]
    fn read_full_at_most_refuses_a_longer_file_unread() -> anyhow::Result<()> {
        let at_most = |reply: &str, limit| {
            read_file_with(reply, |be| {
                be.read_full_at_most(FileType::Pack, &Id::default(), limit)
            })
        };
        let ok = "HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\nabcd";
        // a ceiling, not an expected size: a shorter file is fine
        assert_eq!(at_most(ok, 4).0?, Bytes::from_static(b"abcd"));
        assert_eq!(at_most(ok, 10).0?, Bytes::from_static(b"abcd"));
        // a longer Content-Length is refused, not retried
        let (read, reqs) = at_most(ok, 3);
        assert!(unwrap_error(read).is_code(FILE_TOO_LARGE));
        assert_eq!(reqs, 1);
        // without a Content-Length the ceiling bounds the body
        let (read, reqs) = at_most("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\nabcd", 3);
        assert!(unwrap_error(read).is_code(FILE_TOO_LARGE));
        assert_eq!(reqs, 1);
        Ok(())
    }

    /// Records what [`ReadBackend::read_full_into`] hands it.
    #[derive(Default)]
    struct Recorder {
        restarts: usize,
        data: Vec<u8>,
    }

    impl FileSink for Recorder {
        fn restart(&mut self) -> RusticResult<()> {
            self.restarts += 1;
            self.data.clear();
            Ok(())
        }
        fn write(&mut self, data: &[u8]) -> RusticResult<()> {
            self.data.extend_from_slice(data);
            Ok(())
        }
    }

    #[test]
    fn read_full_into_streams_with_a_restart_per_attempt() -> anyhow::Result<()> {
        let into = |reply: &str| {
            let mut sink = Recorder::default();
            let (read, reqs) = read_file_with(reply, |be| {
                be.read_full_into(FileType::Pack, &Id::default(), &mut sink)
            });
            (read, reqs, sink)
        };
        let (read, reqs, sink) =
            into("HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\nabcd");
        read?;
        assert_eq!((reqs, sink.restarts, &sink.data[..]), (1, 1, &b"abcd"[..]));
        // a broken-off body is retried, each attempt starting the sink over
        let (read, reqs, sink) =
            into("HTTP/1.1 200 OK\r\ncontent-length: 8\r\nconnection: close\r\n\r\nabcd");
        assert!(read.is_err());
        assert_eq!((reqs, sink.restarts), (3, 3));
        // a reply that is not the file never reaches the sink
        let (read, _, sink) = into(
            "HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: 4\r\n\
             connection: close\r\n\r\nabcd",
        );
        assert!(read.is_err());
        assert_eq!(sink.restarts, 0);
        Ok(())
    }

    #[test]
    fn read_full_takes_only_the_file() -> anyhow::Result<()> {
        let (read, reqs) =
            read_file("HTTP/1.1 200 OK\r\ncontent-length: 4\r\nconnection: close\r\n\r\nabcd");
        assert_eq!(read?, Bytes::from_static(b"abcd"));
        assert_eq!(reqs, 1);

        // No Content-Length: the body ends at close.
        let (read, _) = read_file("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\nabcd");
        assert_eq!(read?, Bytes::from_static(b"abcd"));

        // Complete replies that are not the file, refused without retry.
        for reply in [
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-3/10\r\n\
             content-length: 4\r\nconnection: close\r\n\r\nabcd",
            "HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: 4\r\n\
             connection: close\r\n\r\nabcd",
            "HTTP/1.1 200 OK\r\ncontent-length: 4294967296\r\nconnection: close\r\n\r\nabcd",
        ] {
            let (read, reqs) = read_file(reply);
            assert!(read.is_err(), "{reply}");
            assert_eq!(reqs, 1, "{reply}");
        }

        // A body that breaks off short of its Content-Length is retried.
        let (read, reqs) =
            read_file("HTTP/1.1 200 OK\r\ncontent-length: 8\r\nconnection: close\r\n\r\nabcd");
        assert!(read.is_err());
        assert_eq!(reqs, 3);
        Ok(())
    }

    /// Lists snapshots from a server answering every request with `reply` (a 200 with
    /// `body` when `reply` has no status line); returns the result and the request count.
    fn list(body: &str) -> (RusticResult<Vec<(Id, u32)>>, usize) {
        let reply = if body.starts_with("HTTP/") {
            body.to_string()
        } else {
            format!(
                "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            )
        };
        let (url, rx) = serve(reply);
        let opts = RestOptions {
            retry: 1,
            timeout: Duration::from_secs(5),
            ..RestOptions::default()
        };
        let be = RestBackend::new(&RestTarget::new(&url, opts).expect("valid test URL"), None)
            .expect("a backend for the test server")
            .without_backoff();
        let listed = be.list_with_size(FileType::Snapshot);
        let reqs: Vec<_> = rx.try_iter().collect();
        (listed, reqs.len())
    }

    #[test]
    fn listing_is_bounded() -> anyhow::Result<()> {
        let id = "ab".repeat(32);
        let (listed, reqs) = list(&format!(
            r#" [{{"name":"{id}","size":7,"extra":[{{"a":"b"}}]}},{{"name":"x","size":1}}] "#
        ));
        assert_eq!(listed?, vec![(id.parse::<Id>()?, 7)]);
        assert_eq!(reqs, 1);
        assert_eq!(list("null").0?, vec![]);
        // No Content-Length: the body ends at close.
        let (listed, _) = list("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n[]");
        assert_eq!(listed?, vec![]);

        // Refused without retry: a long string, deep nesting, not a listing, a coded or
        // partial reply.
        let long = format!(r#"[{{"name":"{}","size":1}}]"#, "a".repeat(5000));
        let deep = format!(r#"[{{"name":"x","size":1,"e":{}}}]"#, "[".repeat(200));
        for reply in [
            long.as_str(),
            deep.as_str(),
            r#"[{"name":"x","size":-1}]"#,
            "[] x",
            "HTTP/1.1 200 OK\r\ncontent-encoding: gzip\r\ncontent-length: 2\r\n\
             connection: close\r\n\r\n[]",
            "HTTP/1.1 206 Partial Content\r\ncontent-range: bytes 0-1/4\r\n\
             content-length: 2\r\nconnection: close\r\n\r\n[]",
        ] {
            let (listed, reqs) = list(reply);
            assert!(listed.is_err(), "{reply}");
            assert_eq!(reqs, 1, "{reply}");
        }

        // A body that breaks off, even as valid JSON, or ends mid-value is retried.
        for reply in [
            "HTTP/1.1 200 OK\r\ncontent-length: 9\r\nconnection: close\r\n\r\n[]",
            "HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n[{\"name\"",
        ] {
            let (listed, reqs) = list(reply);
            assert!(listed.is_err(), "{reply}");
            assert_eq!(reqs, 2, "{reply}");
        }
        Ok(())
    }

    /// Publishes `abcd` and checks the method and path of every request in order.
    fn publish(
        script: Vec<(&str, Option<String>)>,
        retries: usize,
    ) -> anyhow::Result<RusticResult<()>> {
        let id = Id::default();
        let expected: Vec<_> = script
            .iter()
            .map(|(method, _)| format!("{method} /repo/index/{} http/1.1", id.to_hex().as_str()))
            .collect();
        // Collect first: the server closure must be 'static, and `script` borrows.
        let replies: Vec<_> = script.into_iter().map(|(_, reply)| reply).collect();
        let mut replies = expected.clone().into_iter().zip(replies);
        let (url, rx) = serve_with(move |request| match replies.next() {
            Some((line, reply)) if line == request => reply,
            _ => Some(response("400 Bad Request", "")),
        });
        let opts = RestOptions {
            retry: retries,
            ..RestOptions::default()
        };
        let be = RestBackend::new(&RestTarget::new(&url, opts)?, None)?.without_backoff();
        let result = be.write_new(FileType::Index, &id, Bytes::from_static(b"abcd"));
        let actual: Vec<_> = rx.try_iter().map(|lines| lines[0].clone()).collect();
        assert_eq!(actual, expected);
        Ok(result)
    }

    #[test]
    fn read_back_compares_without_buffering_more() -> anyhow::Result<()> {
        let acknowledged = |body| {
            publish(
                vec![
                    ("post", Some(response("200 OK", ""))),
                    ("get", Some(response("200 OK", body))),
                ],
                0,
            )
        };
        acknowledged("abcd")??;
        // Longer, shorter or other bytes are another file.
        for body in ["abcde", "abc", "abxd", ""] {
            let err = unwrap_error(acknowledged(body)?);
            assert!(err.is_code(hodd_repo::FILE_EXISTS), "{body}");
        }
        Ok(())
    }

    #[test]
    fn write_new_reads_back_after_lost_reply_and_append_only_refusal() -> anyhow::Result<()> {
        publish(
            vec![
                ("post", None),
                ("post", Some(response("403 Forbidden", ""))),
                ("get", Some(response("200 OK", "abcd"))),
            ],
            2,
        )??;
        Ok(())
    }

    #[test]
    fn write_new_preserves_server_error_after_append_only_refusal() -> anyhow::Result<()> {
        // A 500 followed by a 403 can mean the first POST stored the file but failed
        // to sync it. Reading back matching bytes cannot establish durability.
        let err = unwrap_error(publish(
            vec![
                ("post", Some(response("500 Internal Server Error", ""))),
                ("post", Some(response("403 Forbidden", ""))),
            ],
            2,
        )?);
        assert_eq!(
            err.context_value("published_status"),
            Some("500 Internal Server Error")
        );
        Ok(())
    }

    #[test]
    fn read_partial_refuses_an_empty_range() -> anyhow::Result<()> {
        let (url, rx) = server("400 Bad Request");
        let target = RestTarget::new(&url, RestOptions::default())?;
        let be = RestBackend::new(&target, None)?.without_backoff();
        // A nonzero offset also makes a missing guard send a malformed range
        // instead of panicking while subtracting one from zero.
        let err = unwrap_error(be.read_partial(FileType::Pack, &Id::default(), 1, 0));
        assert_eq!(err.kind(), ErrorKind::InvalidInput);
        assert_eq!(rx.try_iter().count(), 0);
        Ok(())
    }

    #[test]
    fn file_urls_follow_the_rest_layout() -> anyhow::Result<()> {
        let target = RestTarget::new("http://127.0.0.1:9/repo/", RestOptions::default())?;
        let be = RestBackend::new(&target, None)?;
        assert_eq!(
            be.url(FileType::Config, &Id::default())?.as_str(),
            "http://127.0.0.1:9/repo/config"
        );
        let id = Id::default();
        assert_eq!(
            be.url(FileType::Pack, &id)?.as_str(),
            format!("http://127.0.0.1:9/repo/data/{}", id.to_hex().as_str())
        );
        Ok(())
    }

    #[test]
    fn normalizes_base_and_strips_query_and_fragment() -> anyhow::Result<()> {
        let target = RestTarget::new(
            "https://example.test/team%2Fdb?token=secret#anchor",
            RestOptions::default(),
        )?;
        let url = target.base();
        assert_eq!(url.as_str(), "https://example.test/team%2Fdb/");
        assert_eq!(
            url.join(FileType::CONFIG_NAME)?.as_str(),
            "https://example.test/team%2Fdb/config"
        );
        let target = RestTarget::new("https://example.test/db/", RestOptions::default())?;
        assert_eq!(target.base().path(), "/db/");
        Ok(())
    }

    #[test]
    fn endpoint_moves_decoded_userinfo_into_a_sensitive_header() -> anyhow::Result<()> {
        let options = RestOptions::default();
        let client = client(&options)?;
        let target = RestTarget::new(
            "https://u%73er:p%61ss@example.test/db?token=secret#anchor",
            options,
        )?;
        let encoded = Zeroizing::new(serde_json::to_vec(&target)?);
        let decoded = serde_json::from_slice(&encoded)?;
        let endpoint = Endpoint::new(&decoded, None);
        let request = endpoint
            .request(
                &client,
                Method::HEAD,
                endpoint.target.base.join(FileType::CONFIG_NAME)?,
            )
            .build()?;
        assert_eq!(request.url().as_str(), "https://example.test/db/config");
        let authorization = &request.headers()[AUTHORIZATION];
        assert_eq!(authorization.to_str()?, "Basic dXNlcjpwYXNz");
        assert!(authorization.is_sensitive());
        Ok(())
    }

    #[test]
    fn target_rejects_undecodable_userinfo_without_exposing_it() {
        for url in [
            "https://%FF:password-marker@example.test/db",
            "https://user:%FFpassword-marker@example.test/db",
        ] {
            let Err(error) = RestTarget::new(url, RestOptions::default()) else {
                panic!("the target accepted invalid userinfo");
            };
            let message = error.display_log();
            assert!(message.contains("Invalid REST repository URL userinfo"));
            assert!(!message.contains("password-marker"));
        }
    }

    #[test]
    fn rest_retry_warning_and_final_error_redact_url() -> anyhow::Result<()> {
        use std::cell::RefCell;

        thread_local! {
            static WARNINGS: RefCell<Vec<String>> = const { RefCell::new(Vec::new()) };
        }

        struct Capture;
        impl log::Log for Capture {
            fn enabled(&self, metadata: &log::Metadata<'_>) -> bool {
                let target = module_path!().strip_suffix("::tests");
                metadata.level() == log::Level::Warn && Some(metadata.target()) == target
            }

            fn log(&self, record: &log::Record<'_>) {
                if self.enabled(record.metadata()) {
                    WARNINGS.with(|lines| lines.borrow_mut().push(record.args().to_string()));
                }
            }

            fn flush(&self) {}
        }

        log::set_logger(&Capture).map_err(|err| anyhow::anyhow!("{err}"))?;
        log::set_max_level(log::LevelFilter::Warn);

        let (local_url, requests) = server("500 reason-marker");
        let client = client(&RestOptions::default())?;
        let sensitive = Url::parse("https://user:pw@host/?token=secret#private")?;
        let result = retry(1, Duration::ZERO, None, None, || {
            let response = client.head(local_url.as_str()).send()?;
            let mut error = unwrap_error(response.error_for_status());
            // Inject the kind of URL a redirect can put on a response error.
            *error.url_mut().expect("a status error has a URL") = sensitive.clone();
            Err::<(), Attempt>(error.into())
        });
        assert_eq!(requests.try_iter().count(), 2);
        let warnings = WARNINGS.with(|lines| std::mem::take(&mut *lines.borrow_mut()));
        let [warning] = warnings.as_slice() else {
            anyhow::bail!("expected one REST warning, got {warnings:?}");
        };
        let error = unwrap_error(result).into_error().display_log();
        for message in [warning.as_str(), &error] {
            assert!(message.contains("https://host/"), "{message}");
            for private in ["user", "pw", "token", "secret", "private", "reason-marker"] {
                assert!(!message.contains(private), "{message}");
            }
        }
        Ok(())
    }

    #[test]
    fn redacts_url_credentials_and_parameters() -> anyhow::Result<()> {
        assert_eq!(
            redacted_url(&Url::parse(
                "https://u:secret@h:8000/db/?token=secret#anchor"
            )?),
            "https://h:8000/db/"
        );
        Ok(())
    }
}
