//! Blocking REST backend for restic's rest-server protocol.
//!
//! Adapted from rustic_backend 0.8.0 `src/rest.rs` and `src/reqwest.rs` (Copyright the
//! rustic-rs team, Apache-2.0 OR MIT). Changes: blocking ureq instead of reqwest on a tokio
//! runtime, a hand-written retry loop instead of `backon`, redirects followed here, and TLS
//! through straumr-tls. Trust is the system's, in the context of the account running hodd:
//! CryptoAPI on Windows, the installed root bundle on Linux. Requests never use a proxy.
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
    existing_file_conflict, jiff, range_past_end,
};
use log::{trace, warn};
use percent_encoding::percent_decode;
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use straumr_tls::tls::{ClientConfig, ClientPolicy, Trust};
use straumr_tls::{SystemTrust, TlsConnector};
use ureq::http::header::{
    ACCEPT, AUTHORIZATION, CONTENT_ENCODING, CONTENT_LENGTH, CONTENT_RANGE, DATE, HeaderMap,
    HeaderName, HeaderValue, LOCATION, RANGE, RETRY_AFTER, TRANSFER_ENCODING,
};
use ureq::http::{Method, Request, Response, StatusCode, Uri};
use ureq::{Agent, AsSendBody, Body, BodyReader, SendBody};
use url::Url;
use zeroize::Zeroizing;

const DEFAULT_RETRY: usize = 5;
const DEFAULT_TIMEOUT: Duration = Duration::from_secs(600);
// A zero timeout would not enforce the remaining request budget.
const MIN_REQUEST_TIMEOUT: Duration = Duration::from_millis(1);
/// The most redirects followed for one request.
const MAX_REDIRECTS: usize = 10;
/// Idle connections kept for reuse. All requests go to one server, so the limit per host is
/// the same; it is above the number of threads that read or write at once.
const MAX_IDLE_CONNECTIONS: usize = 32;
/// How long an idle connection is kept, so a pause between packs costs no new handshake.
const MAX_IDLE_AGE: Duration = Duration::from_secs(90);

/// TLS that trusts what this machine trusts. Built once per process, since on Linux it reads
/// and parses the installed root bundle.
fn tls_connector() -> RusticResult<TlsConnector> {
    static CONNECTOR: OnceLock<Result<TlsConnector, String>> = OnceLock::new();
    CONNECTOR
        .get_or_init(|| {
            let trust = SystemTrust::new().map_err(|e| e.to_string())?;
            let config = ClientConfig::builder(ClientPolicy::public(), Trust::system(&trust))
                .build()
                .map_err(|e| e.to_string())?;
            TlsConnector::new(&config).map_err(|e| e.to_string())
        })
        .clone()
        .map_err(|reason| {
            RusticError::new(
                ErrorKind::Backend,
                "Cannot set up TLS with the system's trusted roots: {reason}.",
            )
            .attach_context("reason", reason)
        })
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

/// The HTTP client. It hands every reply over as it came, whatever its status:
/// [`Endpoint::send`] follows redirects and sets each request's timeout.
fn agent(options: &RestOptions) -> RusticResult<Agent> {
    let config = Agent::config_builder()
        .user_agent(format!("hodd/{}", crate::worker::package_version()))
        .accept_encoding("identity")
        .proxy(None)
        .http_status_as_error(false)
        .max_redirects(0)
        .max_redirects_will_error(false)
        .timeout_resolve(options.http_connect_timeout)
        .timeout_connect(options.http_connect_timeout)
        .max_idle_connections(MAX_IDLE_CONNECTIONS)
        .max_idle_connections_per_host(MAX_IDLE_CONNECTIONS)
        .max_idle_age(MAX_IDLE_AGE)
        .build();
    Ok(tls_connector()?.agent(config))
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

    /// The target with Basic authentication, for credentials configured apart from the
    /// URL. Both are taken literally, without the percent-decoding of URL userinfo.
    pub fn authorize(mut self, user: &str, password: &[u8]) -> RusticResult<Self> {
        if std::str::from_utf8(password).is_err() {
            return Err(RusticError::new(
                ErrorKind::InvalidInput,
                "The HTTP password is not UTF-8.",
            ));
        }
        let mut credentials = Zeroizing::new(Vec::with_capacity(user.len() + 1 + password.len()));
        credentials.extend_from_slice(user.as_bytes());
        credentials.push(b':');
        credentials.extend_from_slice(password);
        self.authorization = Some(Authorization::basic(&credentials)?);
        Ok(self)
    }

    /// The target for a repository lock's requests: each is sent once, and none may take
    /// longer than a lock's holder can wait.
    pub fn for_lock(mut self) -> Self {
        const TIMEOUT: Duration = Duration::from_secs(20);
        self.options.retry = 0;
        self.options.timeout = self.options.timeout.min(TIMEOUT);
        self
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

/// What a repository URL's userinfo holds.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UrlCredentials {
    None,
    UserOnly,
    Password,
}

impl UrlCredentials {
    pub fn of(input: &str) -> RusticResult<Self> {
        let url = parse_http_url(input)?;
        Ok(if url.password().is_some() {
            Self::Password
        } else if url.username().is_empty() {
            Self::None
        } else {
            Self::UserOnly
        })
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
        Self::basic(&credentials).map(Some)
    }

    /// The header for `credentials`, a `user:password` pair.
    fn basic(credentials: &[u8]) -> RusticResult<Self> {
        let size = base64::encoded_len(credentials.len(), true).ok_or_else(Self::invalid)?;
        let mut header = Zeroizing::new(String::with_capacity(Self::PREFIX.len() + size));
        header.push_str(Self::PREFIX);
        BASE64_STANDARD.encode_string(credentials, &mut header);
        Self::from_header(header)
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

/// The supervisor's deadline for REST work before the worker starts. Each request's timeout,
/// which covers its body too, is cut to the time left. Only the system's certificate check
/// on Windows can overrun it: no timeout interrupts that call, so the supervisor does not
/// wait for it. This is caller-owned, never configured or sent to the worker (which the
/// supervisor kills instead); clones share [`Budget::exhausted`] and [`Budget::abandon`].
#[derive(Clone, Debug)]
pub struct Budget {
    deadline: Instant,
    exhausted: Arc<AtomicBool>,
    abandoned: Arc<AtomicBool>,
}

impl Budget {
    pub fn new(deadline: Instant) -> Self {
        Self {
            deadline,
            exhausted: Arc::default(),
            abandoned: Arc::default(),
        }
    }

    /// Nobody waits for this work any more. Every request and redirect checks this before it
    /// is sent, and no retry follows; one already past the check runs on.
    pub fn abandon(&self) {
        self.abandoned.store(true, Ordering::SeqCst);
    }

    fn is_abandoned(&self) -> bool {
        self.abandoned.load(Ordering::SeqCst)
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

/// Clamps a request timeout or hodd's whole-body check to the budget, if any.
fn bounded(budget: Option<&Budget>, timeout: Duration) -> Duration {
    budget.map_or(timeout, |b| b.clamp(timeout))
}

/// Whether [`Endpoint::send`] follows redirects.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Redirects {
    Follow,
    /// The redirect itself is the reply.
    Refuse,
}

/// The server's reply to a request, after any redirects.
struct Reply {
    response: Response<Body>,
    /// The URL that answered.
    url: Url,
}

impl Reply {
    fn status(&self) -> StatusCode {
        self.response.status()
    }

    fn headers(&self) -> &HeaderMap {
        self.response.headers()
    }

    fn body(&mut self) -> BodyReader<'_> {
        self.response.body_mut().as_reader()
    }

    fn status_error(&self) -> RequestError {
        RequestError {
            retry_after: retry_after(self.headers()),
            ..RequestError::new(&self.url, Failure::Status(self.status()))
        }
    }

    /// A 4xx or 5xx reply as an error; a terminal 3xx passes.
    fn error_for_status(self) -> Result<Self, RequestError> {
        if self.status().is_client_error() || self.status().is_server_error() {
            return Err(self.status_error());
        }
        Ok(self)
    }

    /// Whether the server did what a write asked. Only a 200 says so: rest-server answers
    /// every completed write with it, and stock restic accepts nothing else. A 202 says that
    /// the write is still to be done, and may never be. A 201 or 204 cannot come from
    /// rest-server, and a redirect that was not followed stored nothing.
    fn acknowledged(&self) -> Result<(), RequestError> {
        let status = self.status();
        if status == StatusCode::OK {
            Ok(())
        } else if status.is_client_error() || status.is_server_error() {
            Err(self.status_error())
        } else {
            Err(RequestError::new(
                &self.url,
                Failure::Unacknowledged(status),
            ))
        }
    }
}

/// The wait a `Retry-After` header asks for (RFC 9110 section 10.2.3): seconds, or an HTTP
/// date. A date counts from the reply's own `Date`, so the clocks of the two machines need
/// not agree; without one it is ignored, as is a malformed value. Seconds too large to
/// count stay the longest wait there is.
fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let date = |value: &str| {
        jiff::fmt::rfc2822::DateTimeParser::new()
            .parse_timestamp(value)
            .ok()
    };
    let value = headers.get(RETRY_AFTER)?.to_str().ok()?.trim();
    if !value.is_empty() && value.bytes().all(|b| b.is_ascii_digit()) {
        return Some(Duration::from_secs(value.parse().unwrap_or(u64::MAX)));
    }
    let until = date(value)?;
    let sent = date(headers.get(DATE)?.to_str().ok()?.trim())?;
    // A date already past asks for no wait.
    Some(Duration::try_from(until.duration_since(sent)).unwrap_or_default())
}

/// Where a redirect leads, or `None` if `response` is not one hodd follows: another status,
/// no usable `Location`, or a write that would have to become a GET. Clients turn a POST
/// into a GET on 301, 302 and 303, whose 200 would then acknowledge an upload nobody
/// stored; only 307 and 308 repeat the write itself.
fn redirect_target(method: &Method, url: &Url, response: &Response<Body>) -> Option<Url> {
    let follow = match response.status() {
        StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND | StatusCode::SEE_OTHER => {
            method == Method::GET || method == Method::HEAD
        }
        StatusCode::TEMPORARY_REDIRECT | StatusCode::PERMANENT_REDIRECT => true,
        _ => false,
    };
    if !follow {
        return None;
    }
    let location = response.headers().get(LOCATION)?.to_str().ok()?;
    let mut next = url.join(location).ok()?;
    if !matches!(next.scheme(), "http" | "https") || !next.has_host() {
        return None;
    }
    // The server does not choose the credentials.
    _ = next.set_password(None);
    _ = next.set_username("");
    next.set_fragment(None);
    Some(next)
}

/// Request context shared by the probe and the backend.
#[derive(Clone, Debug)]
struct Endpoint {
    target: RestTarget,
    budget: Option<Budget>,
    agent: Agent,
}

impl Endpoint {
    fn new(target: &RestTarget, budget: Option<Budget>) -> RusticResult<Self> {
        Ok(Self {
            target: target.clone(),
            budget,
            agent: agent(target.options())?,
        })
    }

    /// The request timeout, cut to the budget. It covers the whole exchange: redirects,
    /// connecting, sending, and reading the reply's body. Hodd's body readers also check a
    /// current clamp, for a body that arrives in time but is consumed too slowly.
    fn timeout(&self) -> Duration {
        bounded(self.budget.as_ref(), self.target.options.timeout)
    }

    /// Sends a request, with the credentials as long as redirects stay on the server they
    /// are for (same scheme, host and port). `body` is `Some` for a POST, even if empty, and
    /// is read again from its start for every redirect.
    fn send(
        &self,
        method: &Method,
        url: &Url,
        header: Option<&(HeaderName, HeaderValue)>,
        body: Option<&BytesList>,
        redirects: Redirects,
    ) -> Result<Reply, RequestError> {
        let start = Instant::now();
        let timeout = self.timeout();
        let mut url = url.clone();
        let mut authorized = true;
        let mut followed = 0;
        loop {
            if self.budget.as_ref().is_some_and(Budget::is_abandoned) {
                return Err(RequestError::new(&url, Failure::Abandoned));
            }
            // Parsed here: an error of ureq's would quote the URL.
            let uri: Uri = url
                .as_str()
                .parse()
                .map_err(|_| RequestError::new(&url, Failure::InvalidUrl))?;
            let left = timeout
                .saturating_sub(start.elapsed())
                .max(MIN_REQUEST_TIMEOUT);
            let response = match body {
                Some(body) => {
                    let mut reader = body.reader();
                    // ureq would send a reader without a stated length in chunked framing.
                    let length = HeaderValue::from(reader.left());
                    let body = SendBody::from_reader(&mut reader);
                    let mut request = request(method, uri, header, body);
                    _ = request.headers_mut().insert(CONTENT_LENGTH, length);
                    self.run(request, authorized, left)
                }
                None => self.run(request(method, uri, header, ()), authorized, left),
            }
            .map_err(|e| RequestError::new(&url, Failure::Transport(e)))?;
            let next = match redirects {
                Redirects::Follow => redirect_target(method, &url, &response),
                Redirects::Refuse => None,
            };
            let Some(next) = next else {
                return Ok(Reply { response, url });
            };
            if followed == MAX_REDIRECTS {
                return Err(RequestError::new(&url, Failure::TooManyRedirects));
            }
            followed += 1;
            authorized &= next.origin() == url.origin();
            url = next;
        }
    }

    fn run<B: AsSendBody>(
        &self,
        mut request: Request<B>,
        authorized: bool,
        timeout: Duration,
    ) -> Result<Response<Body>, ureq::Error> {
        if authorized && let Some(value) = &self.target.authorization {
            _ = request.headers_mut().insert(AUTHORIZATION, value.0.clone());
        }
        let request = self
            .agent
            .configure_request(request)
            .timeout_global(Some(timeout))
            .build();
        self.agent.run(request)
    }
}

fn request<B>(
    method: &Method,
    uri: Uri,
    header: Option<&(HeaderName, HeaderValue)>,
    body: B,
) -> Request<B> {
    let mut request = Request::new(body);
    *request.method_mut() = method.clone();
    *request.uri_mut() = uri;
    if let Some((name, value)) = header {
        _ = request.headers_mut().insert(name, value.clone());
    }
    request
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
        let endpoint = Endpoint::new(target, budget.cloned())?;
        let url = endpoint
            .target
            .base
            .join(FileType::CONFIG_NAME)
            .map_err(|e| {
                RusticError::with_source(ErrorKind::InvalidInput, "joining URL failed", e)
            })?;
        let result = retry(options.retry, first, read_warnings, budget, || {
            endpoint
                .send(&Method::HEAD, &url, None, None, Redirects::Follow)?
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
                None => Probe::Other(e.reason()),
            },
        })
    };
    probe().unwrap_or_else(|e| Probe::Other(e.display_log()))
}

#[derive(Clone)]
pub struct RestBackend {
    endpoint: Endpoint,
    /// [`FIRST_BACKOFF`] outside tests.
    first_backoff: Duration,
    read_warnings: Option<ReadWarningSink>,
}

#[allow(clippy::needless_pass_by_value)] // used as `map_err(backoff_error)`
fn backoff_error(err: RequestError) -> Box<RusticError> {
    RusticError::new(
        ErrorKind::Backend,
        "REST request failed after retries: {request}.",
    )
    .attach_context("request", err.to_string())
}

/// A request that got no reply, or one whose status is an error.
#[derive(Debug)]
struct RequestError {
    /// The URL that failed, already redacted: errors reach logs and status files.
    url: String,
    failure: Failure,
    /// The wait the server asked for with its error status.
    retry_after: Option<Duration>,
}

#[derive(Debug)]
enum Failure {
    /// A 4xx or 5xx.
    Status(StatusCode),
    /// A reply to a write that neither refuses nor confirms it: see [`Reply::acknowledged`].
    Unacknowledged(StatusCode),
    Transport(ureq::Error),
    TooManyRedirects,
    InvalidUrl,
    /// Not sent: see [`Budget::abandon`].
    Abandoned,
}

impl RequestError {
    fn new(url: &Url, failure: Failure) -> Self {
        Self {
            url: redacted_url(url),
            failure,
            retry_after: None,
        }
    }

    fn status(&self) -> Option<StatusCode> {
        match self.failure {
            Failure::Status(status) | Failure::Unacknowledged(status) => Some(status),
            _ => None,
        }
    }

    /// What went wrong, without the URL.
    fn reason(&self) -> String {
        match &self.failure {
            // A server can supply its own reason phrase; this is the status code's.
            Failure::Status(status) => format!("HTTP {status}"),
            Failure::Unacknowledged(status) => format!(
                "HTTP {status}, which unlike 200 OK does not confirm the write (it may still \
                 have taken effect)"
            ),
            Failure::Transport(err) => {
                let mut text = err.to_string();
                let mut source = std::error::Error::source(err);
                while let Some(err) = source {
                    let cause = err.to_string();
                    // Wrappers often repeat what they wrap.
                    if !text.contains(&cause) {
                        text = format!("{text}: {cause}");
                    }
                    source = err.source();
                }
                text
            }
            Failure::TooManyRedirects => format!("more than {MAX_REDIRECTS} redirects"),
            Failure::InvalidUrl => "the URL cannot be requested".into(),
            Failure::Abandoned => "not sent, the run no longer waits for it".into(),
        }
    }
}

impl std::fmt::Display for RequestError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{} for url ({})", self.reason(), self.url)?;
        if let Some(wait) = self.retry_after {
            write!(f, "; the server asked for a wait of {wait:?}")?;
        }
        Ok(())
    }
}

/// Which rules [`RestBackend::publish`] applies.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Publication {
    /// [`WriteBackend::write_new`]: no redirect is followed, and an acknowledged file other
    /// than the config is read back.
    New,
    /// [`WriteBackend::write_bytes`]: an acknowledgement suffices, since rest-server refuses
    /// a taken name and reading every pack back would double the traffic. Redirects that
    /// repeat the upload are followed, and the read-back of a failed one follows redirects
    /// as every later read of the file does.
    Bytes,
}

impl Publication {
    fn redirects(self) -> Redirects {
        match self {
            Self::New => Redirects::Refuse,
            Self::Bytes => Redirects::Follow,
        }
    }
}

/// Whether a status says that the server failed at an upload, which matching bytes cannot
/// excuse: rest-server answers 500 when it stored a file but could not sync it. 502, 503 and
/// 504 come from something in front of it and, like a lost reply, say nothing about what it
/// did.
fn upload_failed(status: StatusCode) -> bool {
    status.is_server_error()
        && !matches!(
            status,
            StatusCode::BAD_GATEWAY | StatusCode::SERVICE_UNAVAILABLE | StatusCode::GATEWAY_TIMEOUT
        )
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

/// A failed request attempt, as [`retry`] classifies it. Its text goes into diagnostics.
trait Transient: std::fmt::Display {
    /// Whether retrying cannot help.
    fn permanent(&self) -> bool;

    /// The wait the server asked for before the next attempt.
    fn retry_after(&self) -> Option<Duration> {
        None
    }
}

impl Transient for RequestError {
    fn permanent(&self) -> bool {
        match self.failure {
            Failure::Status(status) => permanent_status(status),
            // ureq reports unsupported transfer codings as BadHeader before check_codings
            // sees the reply. A bad header is a permanent refusal either way.
            Failure::Transport(ureq::Error::Protocol(ureq_proto::Error::BadHeader(_))) => true,
            Failure::Transport(_) => false,
            Failure::Unacknowledged(_)
            | Failure::TooManyRedirects
            | Failure::InvalidUrl
            | Failure::Abandoned => true,
        }
    }

    fn retry_after(&self) -> Option<Duration> {
        self.retry_after
    }
}

/// Rest-server can report a content mismatch as 400 and a quota exhausted mid-upload
/// as 500. Neither status distinguishes that case from other errors. Only an explicit
/// integrity error would justify retrying a 400, and only 507 identifies storage exhaustion.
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
    Http(RequestError),
    /// A 404 for a directory listing; retried. rest-server reads the directory and then
    /// asks for each file's size, and answers 404 for the whole listing if a file is gone
    /// by then, as an upload's temporary file is once it is renamed. So it does not mean
    /// that the directory is missing or empty.
    Listing(RequestError),
    /// The body broke off or stalled; retried.
    Body(std::io::Error),
    /// A complete reply that is not what was requested; not retried.
    Refused(Box<RusticError>),
}

impl From<RequestError> for Attempt {
    fn from(err: RequestError) -> Self {
        Self::Http(err)
    }
}

impl Transient for Attempt {
    fn permanent(&self) -> bool {
        match self {
            Self::Http(err) => err.permanent(),
            Self::Listing(_) | Self::Body(_) => false,
            Self::Refused(_) => true,
        }
    }

    fn retry_after(&self) -> Option<Duration> {
        match self {
            Self::Http(err) | Self::Listing(err) => err.retry_after,
            Self::Body(_) | Self::Refused(_) => None,
        }
    }
}

impl std::fmt::Display for Attempt {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Http(err) | Self::Listing(err) => err.fmt(f),
            Self::Body(err) => write!(f, "reading the body failed: {err}"),
            Self::Refused(err) => f.write_str(&err.display_log()),
        }
    }
}

impl Attempt {
    fn into_error(self) -> Box<RusticError> {
        match self {
            Self::Http(err) | Self::Listing(err) => backoff_error(err),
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
fn check_file_reply(reply: &Reply) -> Result<Option<u64>, Box<RusticError>> {
    check_whole_reply(reply, refused_file)
}

/// [`check_file_reply`] with its refusal worded by `refused_file`, for any reply that must
/// be one whole resource (a file or a listing).
fn check_whole_reply(
    reply: &Reply,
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
    reply: &Reply,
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
/// check starting at the first body read, on top of the request's own timeout, which ends a
/// read that waits too long. A body proven too long is refused (worded by `refuse`) even
/// when that proof came late. A failing `sink` ends the read without a retry. Ranged reads
/// use it in exact mode with the range length.
fn read_file_body(
    reply: &mut Reply,
    max: u64,
    exact: bool,
    timeout: Duration,
    refuse: fn(&str) -> Box<RusticError>,
    sink: &mut dyn FnMut(&[u8]) -> RusticResult<()>,
) -> Result<(), Attempt> {
    let mut body = BoundedBody::new(reply.body(), max, timeout);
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
/// broke off. The whole body must arrive within `timeout`, as in [`read_file_body`].
struct ListingBody<'a> {
    body: BoundedBody<BodyReader<'a>>,
    pos: usize,
    len: usize,
    declared: Option<u64>,
    in_string: bool,
    escaped: bool,
    token: u64,
    depth: u32,
}

impl<'a> ListingBody<'a> {
    fn new(reply: &'a mut Reply, declared: Option<u64>, timeout: Duration) -> Self {
        Self {
            body: BoundedBody::new(reply.body(), declared.unwrap_or(MAX_LISTING), timeout),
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
    reply: &mut Reply,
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
fn body_differs(
    reply: &mut Reply,
    content: &BytesList,
    timeout: Duration,
) -> Result<bool, Attempt> {
    let mut expected = content.reader();
    let mut body = BoundedBody::new(reply.body(), expected.left(), timeout);
    loop {
        let n = body.read_chunk().map_err(Attempt::Body)?;
        if n == 0 {
            body.check_deadline().map_err(Attempt::Body)?;
            return Ok(expected.left() != 0);
        }
        if !expected.next_is(&body.chunk[..n]) {
            return Ok(true);
        }
        body.check_deadline().map_err(Attempt::Body)?;
    }
}

/// The one Content-Range of a reply.
fn content_range(headers: &HeaderMap) -> Option<&str> {
    let mut ranges = headers.get_all(CONTENT_RANGE).iter();
    let range = ranges.next()?.to_str().ok()?;
    ranges.next().is_none().then_some(range)
}

/// Whether every Content-Length, if there is one, says `length`.
fn declares_length(headers: &HeaderMap, length: u64) -> bool {
    headers
        .get_all(CONTENT_LENGTH)
        .iter()
        .all(|len| len.to_str().ok().and_then(|l| l.parse::<u64>().ok()) == Some(length))
}

/// The length of the file if `reply` says that it ends before byte `last`. A server
/// answers a range that starts within the file with a `206` for the bytes there are, and
/// one that starts past its end with a `416` that states the length (RFC 9110 sections
/// 14.4 and 15.5.17). A reply that contradicts itself or the request proves nothing about
/// the file and gives `None`.
fn short_file(reply: &Reply, first: u64, last: u64) -> Option<u64> {
    let headers = reply.headers();
    let range = content_range(headers)?;
    match reply.status() {
        StatusCode::RANGE_NOT_SATISFIABLE => {
            let (unit, total) = range.split_once(" */")?;
            let digits = !total.is_empty() && total.bytes().all(|b| b.is_ascii_digit());
            let total = total.parse().ok().filter(|_| digits)?;
            (unit.eq_ignore_ascii_case("bytes") && total <= first).then_some(total)
        }
        StatusCode::PARTIAL_CONTENT => {
            let (f, l, total) = parse_content_range(range)?;
            let short = f == first && f <= l && l < last;
            let total = total.filter(|total| short && *total == l + 1)?;
            (check_codings(headers).is_ok() && declares_length(headers, total - f)).then_some(total)
        }
        _ => None,
    }
}

/// Checks that `reply` claims to carry exactly the stored bytes `first..=last`.
fn check_range_reply(
    reply: &Reply,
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
    match content_range(headers).and_then(parse_content_range) {
        Some((f, l, total)) if f == first && l == last && total.is_none_or(|t| t > last) => {}
        _ => {
            let ranges: Vec<&HeaderValue> = headers.get_all(CONTENT_RANGE).iter().collect();
            return Err(refused(&format!("Content-Range {ranges:?}")));
        }
    }
    if !declares_length(headers, u64::from(length)) {
        let lengths: Vec<&HeaderValue> = headers.get_all(CONTENT_LENGTH).iter().collect();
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

/// The longest `Retry-After` hodd follows. The worker and operator commands have no
/// [`Budget`], so without a limit a broken header could hold them for days.
const MAX_RETRY_AFTER: Duration = Duration::from_secs(60 * 60);

/// Retries transient failures with exponential backoff from `first`, waiting longer where
/// the server asks for it with `Retry-After`. Such a wait uses up one attempt like any
/// other and does not change the later backoffs.
///
/// It gives up at once (returning the last error) on an interrupt, when the server asks for
/// more than [`MAX_RETRY_AFTER`], and with a [`Budget`] when the next attempt could not
/// start before the deadline, which marks the budget exhausted. The backoff sleep watches for an interrupt with or without a budget; a
/// process that installed no handler (the worker, which the supervisor kills instead)
/// never sees one. A request in flight, its body included, runs until its clamped timeout,
/// but the supervisor stops waiting for it at an interrupt.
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
            Err(e) => {
                if e.permanent() || attempt >= retries {
                    return Err(e);
                }
                if crate::interrupt::requested() {
                    return Err(e);
                }
                let asked = e.retry_after().unwrap_or_default();
                if asked > MAX_RETRY_AFTER {
                    warn!("REST error {e}; not waiting longer than {MAX_RETRY_AFTER:?}");
                    return Err(e);
                }
                let wait = delay.max(asked);
                if let Some(budget) = budget
                    && wait >= budget.deadline.saturating_duration_since(Instant::now())
                {
                    budget.exhausted.store(true, Ordering::SeqCst);
                    warn!("REST error {e}; no time left before the deadline to retry");
                    return Err(e);
                }
                let message = format!("REST error {e}, retrying in {wait:?}");
                match read_warnings {
                    Some(read_warnings) => read_warnings(RepositoryWarning::RestRetry { message }),
                    None => warn!("{message}"),
                }
                if !backoff(wait) {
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
        Ok(Self {
            endpoint: Endpoint::new(target, budget)?,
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

    /// The current timeout, cut to the budget, for hodd's whole-body checks.
    fn timeout(&self) -> Duration {
        self.endpoint.timeout()
    }

    /// GETs `url`, following redirects, and refuses an error status.
    fn get(
        &self,
        url: &Url,
        header: Option<&(HeaderName, HeaderValue)>,
    ) -> Result<Reply, RequestError> {
        self.endpoint
            .send(&Method::GET, url, header, None, Redirects::Follow)?
            .error_for_status()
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

    /// Reads back a file [`Self::publish`] uploaded and compares it with `content`.
    ///
    /// The body is compared as it arrives and never held, so the server cannot make it
    /// buffer more than `content`. Only a complete `200` reply in no coding is evidence: a
    /// reply that is not the file (a `206`, a coded body) leaves the outcome unknown.
    fn read_back(
        &self,
        tpe: FileType,
        id: &Id,
        url: &Url,
        content: &BytesList,
        redirects: Redirects,
    ) -> ReadBack {
        let stored = self.retry(|| {
            let mut reply = self
                .endpoint
                .send(&Method::GET, url, None, None, redirects)?;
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

    /// POSTs the file (retried like every write) and decides from what the attempts said:
    ///
    /// * A reply that is neither a 200 nor an error, such as a 202 or a redirect that is not
    ///   followed: not acknowledged, an error. It is not retried or read back: whatever
    ///   queued the upload could serve matching bytes and still lose them.
    /// * Acknowledged: done for [`Publication::Bytes`], and for the config, which
    ///   rest-server creates exclusively. Other files of [`Publication::New`] are read back,
    ///   since a server may acknowledge an upload whose name is already taken; only
    ///   different bytes or a missing file fail (a failed readback is logged, the
    ///   acknowledgement stands).
    ///   rest-server 0.15.0 attempts to sync blobs before acknowledging them. For config
    ///   it closes without syncing. A failed body copy can leave a partial config that
    ///   blocks another creation with 403, even after a 5xx.
    /// * The sequence ends in error after any attempt the server said it failed at
    ///   ([`upload_failed`]): the error stands even if the bytes are now readable.
    /// * It ends because of an interrupt, the budget, or a wait the server asked for: the
    ///   error stands, since a readback would ignore the same limit.
    /// * Otherwise (lost replies, then 403 or no answer): the stored bytes decide. Over
    ///   REST this proves the file is visible; whether the server synced it after a lost
    ///   reply, or a proxy that queues uploads has passed it on, cannot be asked.
    fn publish(
        &self,
        tpe: FileType,
        id: &Id,
        content: &BytesList,
        publication: Publication,
    ) -> RusticResult<()> {
        let url = self.url(tpe, id)?;
        let redirects = publication.redirects();
        let mut server_error: Option<StatusCode> = None;
        let posted = self.retry(|| {
            let reply = self
                .endpoint
                .send(&Method::POST, &url, None, Some(content), redirects)?;
            if upload_failed(reply.status()) {
                server_error = Some(reply.status());
            }
            reply.acknowledged()
        });
        let Err(failure) = posted else {
            if publication == Publication::Bytes || tpe == FileType::Config {
                return Ok(());
            }
            return match self.read_back(tpe, id, &url, content, redirects) {
                ReadBack::Same => Ok(()),
                ReadBack::Missing => Err(RusticError::new(
                    ErrorKind::Backend,
                    "{tpe}:{id} was acknowledged but is not there.",
                )
                .attach_context("tpe", tpe.to_string())
                .attach_context("id", id.to_hex().to_string())),
                ReadBack::Other(err) => Err(err),
                ReadBack::Unknown(err) => {
                    // This publication adds a file. Its acknowledgement alone must never
                    // justify removing an older key, pack or index (see WriteBackend).
                    warn!(
                        "repository {}: {tpe} {} was acknowledged but could not be read back: {}",
                        self.endpoint.target.base(),
                        id.to_hex().as_str(),
                        err.display_log()
                    );
                    Ok(())
                }
            };
        };
        let unacknowledged = matches!(failure.failure, Failure::Unacknowledged(_));
        let stopped = failure.retry_after.is_some_and(|wait| !wait.is_zero())
            || crate::interrupt::requested()
            || self.endpoint.budget.as_ref().is_some_and(Budget::exhausted);
        let err = backoff_error(failure);
        if let Some(status) = server_error {
            return Err(err
                .prepend_guidance_line(
                    "An attempt to publish {published_tpe} {published_id} answered \
                     HTTP {published_status}: the server may have stored it without \
                     making it durable.",
                )
                .attach_context("published_tpe", tpe.to_string())
                .attach_context("published_id", id.to_hex().to_string())
                .attach_context("published_status", status.to_string()));
        }
        if unacknowledged || stopped {
            return Err(err);
        }
        match self.read_back(tpe, id, &url, content, redirects) {
            ReadBack::Same => Ok(()),
            ReadBack::Missing => Err(err),
            ReadBack::Other(readback) | ReadBack::Unknown(readback) => Err(err
                .prepend_guidance_line("Reading {published_tpe} {published_id} back: {readback}")
                .attach_context("published_tpe", tpe.to_string())
                .attach_context("published_id", id.to_hex().to_string())
                .attach_context("readback", readback.display_log())),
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
                    let r =
                        self.endpoint
                            .send(&Method::HEAD, &url, None, None, Redirects::Follow)?;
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
        let accept = (
            ACCEPT,
            HeaderValue::from_static("application/vnd.x.restic.rest.v2"),
        );
        self.retry(|| {
            let mut reply = self.get(&url, Some(&accept)).map_err(|err| {
                if err.status() == Some(StatusCode::NOT_FOUND) {
                    Attempt::Listing(err)
                } else {
                    Attempt::Http(err)
                }
            })?;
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
            let mut reply = self.get(&url, None)?;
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
            let mut reply = self.get(&url, None)?;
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
    /// errors are retried; a complete reply that breaks these rules is not. A reply that
    /// says the file ends before the range does is damage (code `RANGE_PAST_END`), not a
    /// failed request.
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
        let value = HeaderValue::from_str(&range).map_err(|e| {
            RusticError::with_source(ErrorKind::Internal, "building the Range header failed", e)
        })?;
        let header = (RANGE, value);
        self.retry(|| -> Result<Bytes, Attempt> {
            let reply =
                self.endpoint
                    .send(&Method::GET, &url, Some(&header), None, Redirects::Follow)?;
            if let Some(len) = short_file(&reply, u64::from(offset), end) {
                let err = range_past_end(tpe, id, offset, length, len);
                return Err(Attempt::Refused(err));
            }
            let mut reply = reply.error_for_status()?;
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
            self.endpoint
                .send(
                    &Method::POST,
                    &url,
                    None,
                    Some(&BytesList::default()),
                    Redirects::Follow,
                )?
                .acknowledged()
        })
        .map_err(backoff_error)
    }

    /// See [`RestBackend::publish`].
    fn write_bytes(&self, file: BackendFile, id: &Id, content: BytesList) -> RusticResult<()> {
        let tpe = file.file_type();
        trace!("writing {tpe:?} {id}");
        self.publish(tpe, id, &content, Publication::Bytes)
    }

    /// See [`RestBackend::publish`].
    fn write_new(&self, tpe: FileType, id: &Id, content: Bytes) -> RusticResult<()> {
        trace!("publishing {tpe:?} {id}");
        self.publish(tpe, id, &content.into(), Publication::New)
    }

    fn remove(&self, tpe: FileType, id: &Id) -> RusticResult<()> {
        trace!("removing {tpe:?} {id}");
        let url = self.url(tpe, id)?;
        self.retry(|| {
            self.endpoint
                .send(&Method::DELETE, &url, None, None, Redirects::Follow)?
                .acknowledged()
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

    /// An attempt whose reply carries this `Retry-After`.
    struct Busy(Option<Duration>);

    impl std::fmt::Display for Busy {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("busy")
        }
    }

    impl Transient for Busy {
        fn permanent(&self) -> bool {
            false
        }
        fn retry_after(&self) -> Option<Duration> {
            self.0
        }
    }

    #[test]
    fn retry_waits_as_long_as_the_server_asks() {
        const ASKED: Duration = Duration::from_millis(300);
        let first = Duration::from_millis(1);
        let (sent, messages) = mpsc::channel();
        let sink: ReadWarningSink = std::sync::Arc::new(move |warning| {
            let RepositoryWarning::RestRetry { message } = warning else {
                panic!("not a retry warning");
            };
            sent.send(message).expect("the receiver outlives the sink");
        });
        let started = Instant::now();
        let mut asked = [Some(ASKED), None].into_iter();
        let result: Result<(), Busy> = retry(5, first, Some(&sink), None, || {
            asked.next().map_or(Ok(()), |asked| Err(Busy(asked)))
        });
        assert!(result.is_ok());
        assert!(started.elapsed() >= ASKED);
        // The wait asked for does not grow the backoff after it.
        let messages: Vec<_> = messages.try_iter().collect();
        assert_eq!(
            messages,
            [
                "REST error busy, retrying in 300ms",
                "REST error busy, retrying in 2ms"
            ]
        );
    }

    #[test]
    fn retry_gives_up_on_a_wait_that_is_too_long() {
        let attempts = |asked, budget: Option<&Budget>| {
            let mut attempts = 0;
            let result: Result<(), Busy> = retry(5, Duration::ZERO, None, budget, || {
                attempts += 1;
                Err(Busy(Some(asked)))
            });
            assert!(result.is_err());
            attempts
        };
        assert_eq!(attempts(Duration::MAX, None), 1);
        assert_eq!(attempts(MAX_RETRY_AFTER + Duration::from_secs(1), None), 1);
        let budget = Budget::new(Instant::now() + Duration::from_secs(60));
        assert_eq!(attempts(Duration::from_secs(61), Some(&budget)), 1);
        assert!(budget.exhausted());
    }

    #[test]
    fn retry_after_takes_seconds_or_a_date() {
        let parse = |asked: &'static str, date: Option<&'static str>| {
            let mut headers = HeaderMap::new();
            _ = headers.insert(RETRY_AFTER, HeaderValue::from_static(asked));
            if let Some(date) = date {
                _ = headers.insert(DATE, HeaderValue::from_static(date));
            }
            retry_after(&headers)
        };
        let sent = Some("Sun, 06 Nov 1994 08:49:37 GMT");
        assert_eq!(parse("120", None), Some(Duration::from_secs(120)));
        assert_eq!(
            parse("99999999999999999999999", None),
            Some(Duration::from_secs(u64::MAX))
        );
        assert_eq!(
            parse("Sun, 06 Nov 1994 08:50:07 GMT", sent),
            Some(Duration::from_secs(30))
        );
        assert_eq!(
            parse("Sun, 06 Nov 1994 08:00:00 GMT", sent),
            Some(Duration::ZERO)
        );
        assert_eq!(parse("Sun, 06 Nov 1994 08:50:07 GMT", None), None);
        for bad in ["", "-1", "1.5", "soon"] {
            assert_eq!(parse(bad, sent), None, "{bad}");
        }
        assert_eq!(retry_after(&HeaderMap::new()), None);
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
    fn an_abandoned_budget_starts_no_request() -> anyhow::Result<()> {
        let budget = Budget::new(Instant::now() + Duration::from_secs(60));
        let abandoned = budget.clone();
        // Abandoned while the first request is in flight: its redirect is not followed.
        let (url, requests) = serve_with(move |_| {
            abandoned.abandon();
            Some(redirect("302 Found", "/moved"))
        });
        let target = RestTarget::new(&url, RestOptions::default())?;
        let be = RestBackend::new(&target, Some(budget))?;
        for _ in 0..2 {
            assert!(be.list_with_size(FileType::Config).is_err());
        }
        assert_eq!(requests.try_iter().count(), 1);
        assert!(RequestError::new(target.base(), Failure::Abandoned).permanent());
        Ok(())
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
    fn serve_with(
        mut reply_to: impl FnMut(&str) -> Option<String> + Send + 'static,
    ) -> (String, mpsc::Receiver<Vec<String>>) {
        serve_requests(move |line, _| reply_to(line))
    }

    /// Chooses a reply from the request line and the body, as [`serve_with`].
    #[expect(
        clippy::disallowed_methods,
        reason = "test server thread: a thread that cannot start fails the test"
    )]
    fn serve_requests(
        mut reply_to: impl FnMut(&str, Vec<u8>) -> Option<String> + Send + 'static,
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
                let mut body = Vec::new();
                _ = reader.by_ref().take(len).read_to_end(&mut body);
                let Some(request) = lines.first() else {
                    continue;
                };
                let reply = reply_to(request, body);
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
    fn refused_upload_is_not_retried() -> anyhow::Result<()> {
        // Not a name already taken: nothing is stored under it.
        let (url, rx) = serve_with(|line| {
            Some(if line.starts_with("post ") {
                response("403 Forbidden", "")
            } else {
                response("404 Not Found", "")
            })
        });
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
        assert_eq!(reqs.len(), 2);
        assert!(reqs[0][0].starts_with("post /repo/snapshots/"));
        assert!(reqs[1][0].starts_with("get /repo/snapshots/"));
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

        // The file ends within the range, or before it. The server says so: no retry.
        for (reply, short) in [
            ("206 Partial Content\r\ncontent-range: bytes 2-4/5", true),
            (
                "206 Partial Content\r\ncontent-range: bytes 2-4/5\r\ncontent-length: 3",
                true,
            ),
            (
                "416 Range Not Satisfiable\r\ncontent-range: bytes */2",
                true,
            ),
            // contradictions: more file than it sends, a length for other bytes, another
            // or a reversed range, a coded body, a range it could have served, no length
            ("206 Partial Content\r\ncontent-range: bytes 2-4/10", false),
            (
                "206 Partial Content\r\ncontent-range: bytes 2-4/5\r\ncontent-length: 4",
                false,
            ),
            ("206 Partial Content\r\ncontent-range: bytes 0-4/5", false),
            ("206 Partial Content\r\ncontent-range: bytes 2-1/2", false),
            (
                "206 Partial Content\r\ncontent-range: bytes 2-4/5\r\ncontent-encoding: gzip",
                false,
            ),
            (
                "416 Range Not Satisfiable\r\ncontent-range: bytes */3",
                false,
            ),
            (
                "416 Range Not Satisfiable\r\ncontent-range: bytes */+2",
                false,
            ),
            ("416 Range Not Satisfiable", false),
        ] {
            let (read, reqs) = read_range(&response(reply, "cde"));
            let err = unwrap_error(read);
            assert_eq!(err.is_code(hodd_repo::RANGE_PAST_END), short, "{reply}");
            let kind = if short {
                ErrorKind::RepositoryDamage
            } else {
                ErrorKind::Backend
            };
            assert_eq!(err.kind(), kind, "{reply}");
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
        read_served(serve(reply.to_string()), read)
    }

    /// [`read_file_with`] against a server that is already there.
    fn read_served<T>(
        (url, rx): (String, mpsc::Receiver<Vec<String>>),
        read: impl FnOnce(&RestBackend) -> T,
    ) -> (T, usize) {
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

        // A listing of many files forwards the error as it is, so it names the file.
        let (read, _) = read_file(&response("404 Not Found", ""));
        let message = unwrap_error(read).display_log();
        assert!(
            message.contains(Id::default().to_hex().as_str()),
            "{message}"
        );

        // A body that breaks off short of its Content-Length is retried, and nothing of it is
        // left in the result. The streaming test has the retries running out.
        let mut bodies = ["uvwxyz", "rst", "abcdefgh"].into_iter();
        let served = serve_with(move |_| {
            let body = bodies.next()?;
            Some(format!(
                "HTTP/1.1 200 OK\r\ncontent-length: 8\r\nconnection: close\r\n\r\n{body}"
            ))
        });
        let (read, reqs) = read_served(served, |be| {
            be.read_full_at_most(FileType::Pack, &Id::default(), u32::MAX)
        });
        assert_eq!(read?, Bytes::from_static(b"abcdefgh"));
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
    fn listing_404_is_retried_and_never_empty() -> anyhow::Result<()> {
        let missing = "HTTP/1.1 404 Not Found\r\nconnection: close\r\n\r\n";
        let (listed, reqs) = list(missing);
        assert!(unwrap_error(listed).display_log().contains("HTTP 404"));
        assert_eq!(reqs, 2);

        let mut replies = [missing.to_string(), response("200 OK", "[]")].into_iter();
        let (url, _) = serve_with(move |_| replies.next());
        let target = RestTarget::new(&url, RestOptions::default())?;
        let be = RestBackend::new(&target, None)?.without_backoff();
        assert_eq!(be.list_with_size(FileType::Index)?, vec![]);

        // A 404 for a file, the config included, is final.
        let (read, reqs) = read_file(missing);
        assert!(read.is_err());
        assert_eq!(reqs, 1);
        let (config, reqs) = read_file_with(missing, |be| be.list_with_size(FileType::Config));
        assert_eq!(config?, vec![]);
        assert_eq!(reqs, 1);
        Ok(())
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

    /// Publishes `abcd` through `write_new`; see [`upload`].
    fn publish(
        script: Vec<(&str, Option<String>)>,
        retries: usize,
    ) -> anyhow::Result<RusticResult<()>> {
        upload(Publication::New, script, retries)
    }

    /// Uploads `abcd` and checks the method and path of every request in order.
    fn upload(
        publication: Publication,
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
        let result = match publication {
            Publication::New => be.write_new(FileType::Index, &id, Bytes::from_static(b"abcd")),
            Publication::Bytes => {
                be.write_bytes(BackendFile::Index, &id, BytesList::from(b"abcd".to_vec()))
            }
        };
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
    fn bad_request_stops_upload_retries_but_checks_for_a_prior_write() -> anyhow::Result<()> {
        for publication in [Publication::Bytes, Publication::New] {
            let script = vec![
                ("post", Some(response("400 Bad Request", ""))),
                ("get", Some(response("404 Not Found", ""))),
            ];
            let err = unwrap_error(upload(publication, script, 2)?);
            assert!(err.display_log().contains("400 Bad Request"), "{err}");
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
    fn write_bytes_reads_back_only_a_failed_upload() -> anyhow::Result<()> {
        let bytes = |script, retries| upload(Publication::Bytes, script, retries);
        let reply = |status| Some(response(status, ""));
        let stored = || Some(response("200 OK", "abcd"));
        bytes(vec![("post", reply("200 OK"))], 2)??;
        // The reply is lost, or something in front of the server gave up on it; the server
        // then refuses the name it has.
        for lost in [
            None,
            reply("502 Bad Gateway"),
            reply("503 Service Unavailable"),
            reply("504 Gateway Timeout"),
        ] {
            bytes(
                vec![
                    ("post", lost),
                    ("post", reply("403 Forbidden")),
                    ("get", stored()),
                ],
                2,
            )??;
        }
        // The server comes back only during the read-back.
        bytes(
            vec![
                ("post", None),
                ("post", None),
                ("get", None),
                ("get", stored()),
            ],
            1,
        )??;
        // Other bytes, or none, under the name.
        for found in [
            Some(response("200 OK", "abxd")),
            reply("404 Not Found"),
            reply("403 Forbidden"),
        ] {
            let err = bytes(
                vec![
                    ("post", None),
                    ("post", reply("403 Forbidden")),
                    ("get", found),
                ],
                2,
            )?;
            assert!(unwrap_error(err).display_log().contains("HTTP 403"));
        }
        // The server said it failed: matching bytes prove nothing about durability.
        let err = bytes(
            vec![
                ("post", reply("500 Internal Server Error")),
                ("post", reply("403 Forbidden")),
            ],
            2,
        )?;
        assert!(
            unwrap_error(err)
                .context_value("published_status")
                .is_some()
        );
        // A wait of nothing is no reason to leave the outcome open.
        let taken = "HTTP/1.1 403 Forbidden\r\nretry-after: 0\r\nconnection: close\r\n\r\n";
        bytes(vec![("post", Some(taken.into())), ("get", stored())], 0)??;
        // The server asked for a wait, which the read-back would not keep either.
        let busy = "HTTP/1.1 429 Too Many Requests\r\nretry-after: 120\r\n\
                    connection: close\r\n\r\n";
        let err = bytes(vec![("post", Some(busy.into()))], 0)?;
        assert!(unwrap_error(err).display_log().contains("120s"));
        Ok(())
    }

    #[test]
    fn only_200_acknowledges_a_write() -> anyhow::Result<()> {
        for status in [
            "201 Created",
            "202 Accepted",
            "204 No Content",
            "206 Partial Content",
            "302 Found",
        ] {
            // One request each: neither retried nor read back.
            for publication in [Publication::Bytes, Publication::New] {
                let script = vec![("post", Some(response(status, "")))];
                let err = unwrap_error(upload(publication, script, 2)?);
                assert!(err.display_log().contains(status), "{err}");
            }
            let (url, rx) = server(status);
            let be = RestBackend::new(&RestTarget::new(&url, RestOptions::default())?, None)?
                .without_backoff();
            let config = Bytes::from_static(b"abcd");
            for (written, method) in [
                (
                    be.write_new(FileType::Config, &Id::default(), config),
                    "post ",
                ),
                (be.create(), "post "),
                (be.remove(FileType::Snapshot, &Id::default()), "delete "),
            ] {
                let err = unwrap_error(written);
                assert!(err.display_log().contains(status), "{err}");
                assert!(rx.try_recv()?[0].starts_with(method), "{status}");
            }
            assert_eq!(rx.try_iter().count(), 0, "{status}");
        }

        for publication in [Publication::Bytes, Publication::New] {
            // Earlier attempts do not make the last reply an acknowledgement.
            let accepted = || ("post", Some(response("202 Accepted", "")));
            let err = unwrap_error(upload(publication, vec![("post", None), accepted()], 2)?);
            assert!(err.display_log().contains("202 Accepted"), "{err}");
            let failed = ("post", Some(response("500 Internal Server Error", "")));
            let err = unwrap_error(upload(publication, vec![failed, accepted()], 2)?);
            assert_eq!(
                err.context_value("published_status"),
                Some("500 Internal Server Error")
            );
        }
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
        let (url, requests) = server("200 OK");
        let url = url.replace("http://", "http://u%73er:p%61ss@");
        let target = RestTarget::new(
            &format!("{url}?token=secret#anchor"),
            RestOptions::default(),
        )?;
        let encoded = Zeroizing::new(serde_json::to_vec(&target)?);
        let decoded: RestTarget = serde_json::from_slice(&encoded)?;
        let authorization = decoded.authorization.as_ref().expect("credentials");
        assert!(authorization.0.is_sensitive());
        assert_eq!(probe_config(&decoded, None, None), Probe::Exists);
        let request = requests.try_recv()?;
        assert_eq!(request[0], "head /repo/config http/1.1");
        // The test server lowercases what it records.
        assert!(
            request
                .iter()
                .any(|h| h == "authorization: basic dxnlcjpwyxnz"),
            "{request:?}"
        );
        Ok(())
    }

    #[test]
    fn separate_credentials_are_literal_and_reach_the_decoded_job_target() -> anyhow::Result<()> {
        let (url, requests) = server("200 OK");
        let target = RestTarget::new(&url, RestOptions::default())?;
        assert!(target.clone().authorize("db", b"\xff").is_err());
        let target = target.authorize("db", b"%41:x")?;
        let encoded = Zeroizing::new(serde_json::to_vec(&target)?);
        let decoded: RestTarget = serde_json::from_slice(&encoded)?;
        assert_eq!(probe_config(&decoded, None, None), Probe::Exists);
        let request = requests.try_recv()?;
        // `db:%41:x`, lowercased by the test server.
        let expected = format!(
            "authorization: basic {}",
            BASE64_STANDARD.encode("db:%41:x").to_ascii_lowercase()
        );
        assert!(request.contains(&expected), "{request:?}");
        Ok(())
    }

    fn redirect(status: &str, location: &str) -> String {
        format!(
            "HTTP/1.1 {status}\r\nlocation: {location}\r\ncontent-length: 0\r\n\
             connection: close\r\n\r\n"
        )
    }

    fn authorized(request: &[String]) -> bool {
        request.iter().any(|h| h.starts_with("authorization: "))
    }

    #[test]
    fn credentials_stay_on_the_server_they_are_for() -> anyhow::Result<()> {
        let (other, other_requests) = server("200 OK");
        let (url, requests) = serve_with(move |line| {
            Some(if line.contains("/moved") {
                redirect("302 Found", &format!("{other}config"))
            } else {
                redirect("302 Found", "/moved")
            })
        });
        let url = url.replace("http://", "http://user:pass@");
        let target = RestTarget::new(&url, RestOptions::default())?;
        assert_eq!(probe_config(&target, None, None), Probe::Exists);
        let own: Vec<_> = requests.try_iter().collect();
        assert_eq!(own.len(), 2);
        assert!(own.iter().all(|request| authorized(request)));
        let other = other_requests.try_recv()?;
        assert!(other[0].starts_with("head "), "{other:?}");
        assert!(!authorized(&other), "{other:?}");
        Ok(())
    }

    #[test]
    fn redirects_end() -> anyhow::Result<()> {
        let (url, requests) = serve(redirect("302 Found", "/again"));
        let target = RestTarget::new(&url, RestOptions::default())?;
        assert_eq!(
            probe_config(&target, None, None),
            Probe::Other(format!("more than {MAX_REDIRECTS} redirects"))
        );
        assert_eq!(requests.try_iter().count(), MAX_REDIRECTS + 1);
        Ok(())
    }

    #[test]
    fn an_upload_follows_only_redirects_that_repeat_it() -> anyhow::Result<()> {
        for (status, follows) in [
            ("301 Moved Permanently", false),
            ("302 Found", false),
            ("303 See Other", false),
            ("307 Temporary Redirect", true),
            ("308 Permanent Redirect", true),
        ] {
            let (url, requests) = serve_with(move |line| {
                Some(if line.contains("/moved") {
                    response("200 OK", "")
                } else {
                    redirect(status, "/moved")
                })
            });
            let be = RestBackend::new(&RestTarget::new(&url, RestOptions::default())?, None)?
                .without_backoff();
            let content = BytesList::from(vec![1u8; 1000]);
            let written = be.write_bytes(BackendFile::Snapshot, &Id::default(), content);
            assert_eq!(written.is_ok(), follows, "{status}");
            let requests: Vec<_> = requests.try_iter().collect();
            assert_eq!(requests.len(), if follows { 2 } else { 1 }, "{status}");
            for request in &requests {
                assert!(request[0].starts_with("post "), "{request:?}");
                assert!(request.iter().any(|h| h == "content-length: 1000"));
            }
        }
        Ok(())
    }

    /// Every attempt, redirect and read-back starts at the first byte of a pack in many
    /// pieces, and each request states its length.
    #[test]
    fn a_pack_in_pieces_is_sent_and_compared_from_its_start_each_time() -> anyhow::Result<()> {
        // Small and empty blobs, and one larger than ureq's and hodd's buffers.
        let mut content = BytesList::default();
        let mut flat = String::new();
        for size in (0..300).chain([200_000, 0, 7, 0]) {
            let blob: String = ('a'..='z').cycle().skip(size % 26).take(size).collect();
            flat.push_str(&blob);
            content.add(blob.into());
        }
        let whole = format!("HTTP/1.1 200 OK\r\ncontent-length: {}\r\n", flat.len());
        let whole = format!("{whole}connection: close\r\n\r\n{flat}");
        let broken_off = whole[..whole.len() - 1000].to_string();
        let mut replies = [
            None,
            Some(redirect("307 Temporary Redirect", "/first")),
            Some(redirect("308 Permanent Redirect", "/second")),
            Some(response("403 Forbidden", "")),
            Some(broken_off),
            Some(whole),
        ]
        .into_iter();
        let (sent, bodies) = mpsc::channel();
        let (url, requests) = serve_requests(move |_, body| {
            _ = sent.send(body);
            replies.next().flatten()
        });
        let options = RestOptions {
            retry: 1,
            ..RestOptions::default()
        };
        let be = RestBackend::new(&RestTarget::new(&url, options)?, None)?.without_backoff();
        be.write_bytes(BackendFile::Snapshot, &Id::default(), content)?;

        let requests: Vec<_> = requests.try_iter().collect();
        let stored = format!("/repo/snapshots/{}", Id::default().to_hex().as_str());
        let lines: Vec<_> = requests.iter().map(|lines| lines[0].clone()).collect();
        let expected = [
            ("post", stored.as_str()),
            ("post", &stored),
            ("post", "/first"),
            ("post", "/second"),
            ("get", &stored),
            ("get", &stored),
        ];
        assert_eq!(
            lines,
            expected.map(|(method, path)| format!("{method} {path} http/1.1"))
        );
        let bodies: Vec<_> = bodies.try_iter().collect();
        for (request, body) in requests.iter().zip(&bodies).take(4) {
            assert_eq!(
                framing(request),
                [format!("content-length: {}", flat.len())]
            );
            assert!(body == flat.as_bytes(), "{}", request[0]);
        }

        let (url, requests) = server("200 OK");
        RestBackend::new(&RestTarget::new(&url, options)?, None)?.create()?;
        assert_eq!(framing(&requests.try_recv()?), ["content-length: 0"]);
        Ok(())
    }

    /// The headers that say where a request's body ends.
    fn framing(request: &[String]) -> Vec<String> {
        let names = ["content-length:", "transfer-encoding:"];
        let framing = |line: &&String| names.iter().any(|name| line.starts_with(name));
        request.iter().filter(framing).cloned().collect()
    }

    #[test]
    #[expect(
        clippy::disallowed_methods,
        reason = "test server thread: a thread that cannot start fails the test"
    )]
    fn a_stalled_body_ends_with_the_request_timeout() -> anyhow::Result<()> {
        let listener = TcpListener::bind("127.0.0.1:0")?;
        let url = format!("http://{}/repo/", listener.local_addr()?);
        let (done, stalled) = mpsc::channel::<()>();
        let server = thread::spawn(move || -> std::io::Result<()> {
            let (mut stream, _) = listener.accept()?;
            stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 4\r\n\r\nab")?;
            // Holds the connection open until the client has given up.
            _ = stalled.recv();
            Ok(())
        });
        let options = RestOptions {
            retry: 0,
            timeout: Duration::from_millis(300),
            ..RestOptions::default()
        };
        let be = RestBackend::new(&RestTarget::new(&url, options)?, None)?;
        let started = Instant::now();
        let read = be.read_full_at_most(FileType::Pack, &Id::default(), u32::MAX);
        let elapsed = started.elapsed();
        drop(done);
        assert!(read.is_err());
        assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
        assert!(matches!(server.join(), Ok(Ok(()))));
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

        // A redirect can put anything into the URL that then fails.
        let (failing, requests) = server("500 reason-marker");
        let sensitive = format!(
            "{}?token=secret#private",
            failing.replace("http://", "http://user:pw@")
        );
        let (url, _) = serve(redirect("302 Found", &sensitive));
        let options = RestOptions {
            retry: 1,
            ..RestOptions::default()
        };
        let be = RestBackend::new(&RestTarget::new(&url, options)?, None)?.without_backoff();
        let result = be.read_full_at_most(FileType::Pack, &Id::default(), u32::MAX);
        assert_eq!(requests.try_iter().count(), 2);
        let warnings = WARNINGS.with(|lines| std::mem::take(&mut *lines.borrow_mut()));
        let [warning] = warnings.as_slice() else {
            anyhow::bail!("expected one REST warning, got {warnings:?}");
        };
        let error = unwrap_error(result).display_log();
        for message in [warning.as_str(), &error] {
            assert!(message.contains(&failing), "{message}");
            for private in ["user", "pw", "token", "secret", "private", "reason-marker"] {
                assert!(!message.contains(private), "{message}");
            }
        }
        Ok(())
    }

    /// Uploads packs to the pinned rest-server and reads them back, over HTTP and over TLS,
    /// and prints the rates and the peak memory of the uploads. Run it with a release build;
    /// it asserts only that it works.
    #[cfg(all(target_os = "linux", target_arch = "x86_64"))]
    #[test]
    #[ignore = "a measurement, run by hand"]
    fn rest_transfer_speed() -> anyhow::Result<()> {
        use std::process::{Child, Command, Stdio};

        const URL: &str = "HODD_TEST_REST_SPEED_URL";
        const PACK: usize = 16 << 20;
        const PACKS: u8 = 48;
        const SMALL_READS: u32 = 2000;

        struct Server(Child);
        impl Drop for Server {
            fn drop(&mut self) {
                _ = self.0.kill();
                _ = self.0.wait();
            }
        }

        if let Ok(url) = std::env::var(URL) {
            let be = RestBackend::new(&RestTarget::new(&url, RestOptions::default())?, None)?;
            be.create()?;
            let id = |n: u8| format!("{n:02x}").repeat(32).parse::<Id>();
            let pack = Bytes::from(vec![0x5a; PACK]);
            #[allow(clippy::cast_precision_loss)]
            let total = (PACK * usize::from(PACKS)) as f64 / f64::from(1 << 20);

            // Packs of large blobs, then of small ones.
            let mut up = Vec::new();
            for (first, blob) in [(0, 1 << 20), (PACKS, 4 << 10)] {
                let start = Instant::now();
                for n in first..first + PACKS {
                    let mut content = BytesList::default();
                    for at in (0..PACK).step_by(blob) {
                        content.add(pack.slice(at..at + blob));
                    }
                    be.write_bytes(BackendFile::Snapshot, &id(n)?, content)?;
                }
                up.push(format!("{:.0}", total / start.elapsed().as_secs_f64()));
            }
            let status = std::fs::read_to_string("/proc/self/status")?;
            let peak = status.lines().find(|line| line.starts_with("VmHWM:"));
            eprintln!("after the uploads: {}", peak.unwrap_or_default());

            let start = Instant::now();
            for n in 0..PACKS {
                let read = be.read_full_at_most(FileType::Snapshot, &id(n)?, u32::MAX)?;
                assert!(read == pack);
            }
            let down = start.elapsed().as_secs_f64();

            let start = Instant::now();
            for n in 0..SMALL_READS {
                let read = be.read_partial(FileType::Snapshot, &id(0)?, n, 512)?;
                assert_eq!(read.len(), 512);
            }
            let small = start.elapsed().as_secs_f64();
            eprintln!(
                "SPEED {}: up {} MiB/s, down {:.0} MiB/s, {:.0} us per 512-byte range",
                url.split(':').next().unwrap_or_default(),
                up.join(" and "),
                total / down,
                small * 1e6 / f64::from(SMALL_READS)
            );
            return Ok(());
        }

        let fixtures =
            std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/rest-tls");
        for tls in [false, true] {
            let dir = hodd_test_fixture::TestDir::new()?;
            let log = dir.path().join("server.log");
            let mut command = Command::new(hodd_test_fixture::interop::rest_server()?);
            command
                .env_clear()
                .args(["--no-auth", "--no-verify-upload", "--listen", "127.0.0.1:0"])
                .arg("--path")
                .arg(dir.path())
                .stderr(Stdio::from(std::fs::File::create_new(&log)?));
            if tls {
                command
                    .arg("--tls")
                    .arg("--tls-cert")
                    .arg(fixtures.join("server.pem"))
                    .arg("--tls-key")
                    .arg(fixtures.join("server-key.pem"));
            }
            let _server = Server(command.spawn()?);
            let started = Instant::now();
            let addr = loop {
                let output = std::fs::read_to_string(&log)?;
                if let Some(addr) = output
                    .lines()
                    .find_map(|line| line.strip_prefix("start server on "))
                {
                    break addr.trim().to_string();
                }
                anyhow::ensure!(started.elapsed() < Duration::from_secs(10), "{output}");
                thread::sleep(Duration::from_millis(50));
            };
            let scheme = if tls { "https" } else { "http" };
            let test = format!(
                "{}::rest_transfer_speed",
                module_path!().trim_start_matches("hodd::")
            );
            // Fresh process: the trusted roots come from the environment.
            let status = Command::new(std::env::current_exe()?)
                .args(["--exact", &test, "--include-ignored", "--nocapture"])
                .env(URL, format!("{scheme}://{addr}/repo/"))
                .env("SSL_CERT_FILE", fixtures.join("ca.pem"))
                .status()?;
            anyhow::ensure!(status.success(), "the {scheme} run failed");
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
