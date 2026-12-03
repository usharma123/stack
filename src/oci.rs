//! OCI registries as a bundle transport: `oci:<registry>/<repository>:<tag>` or `@sha256:<digest>`.
//!
//! A bundle is one deterministic tar.gz layer in an OCI artifact manifest. Projects pin the
//! manifest digest in stack.lock, the same way git sources pin a commit.
//!
//! Credentials, when a registry needs them: `STACK_OCI_USERNAME` and `STACK_OCI_PASSWORD`, bound
//! to the one registry origin named by `STACK_OCI_REGISTRY` (scheme, host and effective port,
//! e.g. `https://ghcr.io`). They are offered only when that exact origin challenges, and only to
//! it or to a token service it names that is its own origin or approved in
//! `STACK_OCI_AUTH_REALMS`. A reference, redirect or challenge can never widen that scope: every
//! other registry is reached anonymously. Credentials set without a valid binding fail closed.
//! Plain HTTP is used for loopback registries (`localhost`, `127.0.0.0/8`, `::1`). Elsewhere it
//! requires exactly `STACK_OCI_PLAIN_HTTP=1`; any other value, including `0`, `false` or empty,
//! keeps HTTPS. An HTTPS registry can never be downgraded to HTTP.
//!
//! Every digest is checked to be one (`sha256:` and 64 lowercase hex digits, see [`digest`])
//! before it names a cache path or a registry request: a reference's, one stack.lock records,
//! and a manifest's layer. A cached bundle is reused only with evidence tying it to the manifest
//! asked for (see [`Client::pull`] and `source::fetch_oci`).

use crate::error::{io_error, shown_archive_text, shown_archive_text_within, Result, StackError, MAX_SHOWN_ARCHIVE_TEXT};
use crate::hash::{is_executable, list_files, sha256_hex};
use crate::state::FileLock;
use flate2::{Compression, GzBuilder};
use serde_json::{json, Value};
use std::cell::{Cell, RefCell};
use std::fs;
use std::io::{self, Read};
use std::net::{SocketAddr, ToSocketAddrs};
use std::path::Path;
use std::rc::Rc;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{mpsc, Arc};
use std::time::Duration;
use ureq::http::{Request, Response, StatusCode, Uri};
use ureq::unversioned::resolver::{DefaultResolver, ResolvedSocketAddrs};
use ureq::unversioned::transport::time::{Duration as UreqDuration, Instant as UreqInstant};
use ureq::unversioned::transport::{
    Buffers, ConnectProxyConnector, ConnectionDetails, Connector, Either, LazyBuffers,
    NextTimeout, RustlsConnector, TcpConnector, Transport,
};
use url::Url;

pub const ARTIFACT_TYPE: &str = "application/vnd.stack.bundle.v1";
pub const LAYER_TYPE: &str = "application/vnd.stack.bundle.layer.v1.tar+gzip";
const MANIFEST_TYPE: &str = "application/vnd.oci.image.manifest.v1+json";
const EMPTY_TYPE: &str = "application/vnd.oci.empty.v1+json";
const MAX_BLOB: u64 = 256 * 1024 * 1024;
/// Only this much of an untrusted registry error body is read for a diagnostic.
/// This 1 KiB limit applies to the decoded bytes (after any gzip decoding by ureq).
const MAX_ERROR_BODY: u64 = 1024;
/// Most bytes of a connection's plaintext (after TLS, before any content decoding) handed to ureq
/// while one registry error body is read, beyond those already handed over with its headers: a
/// gzip stream can take input without producing output, so [`MAX_ERROR_BODY`] alone bounds what
/// is kept, not what is decoded. The transport below may read ahead of this into its own buffer
/// (one refill, at most ureq's input buffer), but none of that reaches the decoder.
const MAX_ERROR_WIRE: u64 = 16 * 1024;
/// Longest one registry request may take, host lookup and body included.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Most registry host lookups running at once in this process, abandoned ones included.
const MAX_LOOKUPS: usize = 4;
static LOOKUPS: AtomicUsize = AtomicUsize::new(0);

/// How far one bundle layer may expand. Digests bound what is downloaded, not what a
/// compressed archive expands to.
#[derive(Debug, Clone, Copy)]
pub struct ExtractLimits {
    /// Total size of all files.
    pub bytes: u64,
    /// Files and directories.
    pub entries: u64,
}

/// Policy: 256 MiB of files and 10,000 entries per bundle.
pub const EXTRACT_LIMITS: ExtractLimits = ExtractLimits {
    bytes: 256 * 1024 * 1024,
    entries: 10_000,
};

/// Tar headers, long names and padding allowed per entry beyond file contents.
const ENTRY_OVERHEAD: u64 = 8 * 1024;

#[derive(Debug, Clone, PartialEq)]
pub struct Reference {
    pub registry: String,
    pub repository: String,
    /// A tag, or a `sha256:` digest.
    pub reference: String,
}

impl Reference {
    pub fn parse(s: &str) -> Result<Self> {
        let invalid = || {
            StackError::new("source_invalid", format!("invalid OCI reference '{s}'"))
                .hint("use oci:<registry>/<repository>:<tag> or oci:<registry>/<repository>@sha256:<digest>")
        };
        let (registry, rest) = s.split_once('/').ok_or_else(invalid)?;
        if !(registry.contains('.') || registry.contains(':') || registry == "localhost") {
            return Err(invalid());
        }
        let (repository, reference) = if let Some((repo, digest)) = rest.split_once('@') {
            (repo, digest)
        } else {
            match rest.rsplit_once(':') {
                Some((repo, tag)) if !tag.contains('/') => (repo, tag),
                _ => {
                    return Err(StackError::new(
                        "ref_required",
                        format!("'{s}' has no tag or digest"),
                    )
                    .hint("pin a tag or digest, e.g. oci:ghcr.io/acme/pybase:1.0.0"))
                }
            }
        };
        if repository.is_empty() || reference.is_empty() {
            return Err(invalid());
        }
        // The registry is a host and an optional port: nothing that could add userinfo, a path,
        // a query or a fragment to the URLs built from it.
        if !registry.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b':' | b'[' | b']')) {
            return Err(invalid());
        }
        if !repository.split('/').all(path_component) {
            return Err(StackError::new("source_invalid", format!("invalid OCI reference '{s}': the repository is not a registry repository name"))
                .hint("repository names are lowercase letters and digits, separated by '.', '_', '__' or '-', in '/'-separated parts"));
        }
        if rest.contains('@') {
            digest(reference, "source_invalid", &format!("the digest of OCI reference '{s}'"))?;
        } else if !tag(reference) {
            return Err(StackError::new("source_invalid", format!("invalid OCI reference '{s}': the tag is not a registry tag"))
                .hint("tags are letters, digits, '_', '.' and '-', at most 128, not starting with '.' or '-'"));
        }
        Ok(Self {
            registry: registry.into(),
            repository: repository.into(),
            reference: reference.into(),
        })
    }

    fn base(&self) -> String {
        self.base_with(plain_http_opt_in())
    }

    fn base_with(&self, plain_http: bool) -> String {
        let plain = plain_http
            || Url::parse(&format!("http://{}", self.registry)).is_ok_and(|url| loopback(&url));
        format!(
            "{}://{}/v2/{}",
            if plain { "http" } else { "https" },
            self.registry,
            self.repository
        )
    }
}

/// Whether `value` is a SHA-256 digest as registries and stack.lock write it: `sha256:` and 64
/// lowercase hex digits. Nothing else may name a cache directory or a registry path: `..`, `/`,
/// `?` or `#` in one would reach another path or another request.
pub fn is_digest(value: &str) -> bool {
    value.strip_prefix("sha256:").is_some_and(|hex| hex.len() == 64 && hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
}

/// `value`, checked to be a digest (see [`is_digest`]); `code` and `what` (where it came from)
/// make the error otherwise, which shows at most a bounded, escaped part of the value.
pub fn digest(value: &str, code: &'static str, what: &str) -> Result<()> {
    if is_digest(value) {
        return Ok(());
    }
    let shown: String = value.chars().take(80).collect();
    Err(StackError::new(code, format!("{what} is not a sha256 digest: \"{}\"", shown.escape_debug()))
        .hint("a digest is sha256: followed by 64 lowercase hex digits"))
}

/// One `/`-separated part of a repository name, as the OCI distribution spec has it.
fn path_component(part: &str) -> bool {
    let bytes = part.as_bytes();
    let alnum = |b: &u8| b.is_ascii_lowercase() || b.is_ascii_digit();
    if bytes.is_empty() || !alnum(&bytes[0]) || !alnum(&bytes[bytes.len() - 1]) {
        return false;
    }
    // Separators: '.', '_', '__' or any run of '-', always between letters or digits.
    let mut i = 0;
    while i < bytes.len() {
        if alnum(&bytes[i]) {
            i += 1;
            continue;
        }
        let run = bytes[i..].iter().take_while(|b| !alnum(b)).count();
        let sep = &part[i..i + run];
        if !(sep == "." || sep == "_" || sep == "__" || sep.bytes().all(|b| b == b'-')) {
            return false;
        }
        i += run;
    }
    true
}

/// Whether `value` is a tag as the OCI distribution spec has it.
fn tag(value: &str) -> bool {
    let bytes = value.as_bytes();
    !bytes.is_empty()
        && bytes.len() <= 128
        && (bytes[0].is_ascii_alphanumeric() || bytes[0] == b'_')
        && bytes.iter().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'.' | b'-'))
}

pub struct Client {
    agent: ureq::Agent,
    token: RefCell<Option<(String, String)>>,
    credential_origin: RefCell<Option<String>>,
    #[cfg(test)]
    credentials: Option<CredentialEnv>,
}

impl Default for Client {
    fn default() -> Self {
        Self::with_resolver(Resolver {
            lookup: Arc::new(|netloc| netloc.to_socket_addrs().map(Iterator::collect)),
            running: &LOOKUPS,
            max: MAX_LOOKUPS,
        })
    }
}

impl Client {
    fn with_resolver(resolver: impl ureq::unversioned::resolver::Resolver) -> Self {
        // Handle redirects explicitly so they cannot carry auth to another origin.
        let config = ureq::Agent::config_builder()
            .max_redirects(0)
            .http_status_as_error(false)
            .proxy(None)
            .build();
        Self {
            agent: ureq::Agent::with_parts(config, bounded_connector(), resolver),
            token: RefCell::new(None),
            credential_origin: RefCell::new(None),
            #[cfg(test)]
            credentials: None,
        }
    }

    #[cfg(test)]
    fn with_credentials(mut self, credentials: CredentialEnv) -> Self {
        self.credentials = Some(credentials);
        self
    }
}

/// Connector chain with `DefaultConnector`'s proxy, TCP and TLS behavior, guarded so an
/// exhausted budget never starts a connection, each address attempt is capped by remaining
/// time, and HTTP(S) CONNECT negotiation cannot overrun the connect deadline.
pub(crate) fn bounded_connector() -> impl Connector<()> {
    BoundedConnector(
        ()
            .chain(BoundedConnectProxyConnector::new(
                ConnectProxyConnector::default(),
            ))
            .chain(BoundedTcpConnector::new(TcpConnector::default()))
            .chain(RustlsConnector::default())
            .chain(WireCapConnector),
    )
}

thread_local! {
    /// While a registry error body is being read on this thread (see [`WireCap`]), how many more
    /// bytes its connection may deliver.
    static ERROR_WIRE_LEFT: Cell<Option<u64>> = const { Cell::new(None) };
}

/// Caps the bytes this thread's connections deliver at `limit` while it is held. ureq reads a
/// response body on the calling thread, through the connection's transport, so this bounds the
/// encoded input behind ureq's decoder.
struct WireCap;

impl WireCap {
    fn arm(limit: u64) -> Self {
        ERROR_WIRE_LEFT.set(Some(limit));
        WireCap
    }
}

impl Drop for WireCap {
    fn drop(&mut self) {
        ERROR_WIRE_LEFT.set(None);
    }
}

/// Last in the chain, so it meters the plaintext HTTP bytes a connection hands to ureq (after
/// TLS, before content decoding) against an armed [`WireCap`].
#[derive(Debug)]
struct WireCapConnector;

impl<In: Transport> Connector<In> for WireCapConnector {
    type Out = WireCapTransport<In>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
        Ok(chained.map(|inner| WireCapTransport::new(inner, details.config.input_buffer_size())))
    }
}

/// Hands ureq input through its own buffer, moving bytes over from `inner`'s only as an armed
/// [`WireCap`] allows: each refill moves at most the remaining budget, so no single read can
/// pass it. Output goes straight to `inner`'s buffer.
#[derive(Debug)]
struct WireCapTransport<T> {
    inner: T,
    input: LazyBuffers,
}

impl<T: Transport> WireCapTransport<T> {
    fn new(inner: T, input_size: usize) -> Self {
        Self { inner, input: LazyBuffers::new(input_size.max(1), 1) }
    }
}

impl<T: Transport> Buffers for WireCapTransport<T> {
    fn output(&mut self) -> &mut [u8] {
        self.inner.buffers().output()
    }

    fn input(&self) -> &[u8] {
        self.input.input()
    }

    fn input_append_buf(&mut self) -> &mut [u8] {
        self.input.input_append_buf()
    }

    fn input_appended(&mut self, amount: usize) {
        self.input.input_appended(amount);
    }

    fn input_consume(&mut self, amount: usize) {
        self.input.input_consume(amount);
    }

    fn tmp_and_output(&mut self) -> (&mut [u8], &mut [u8]) {
        let (_, output) = self.inner.buffers().tmp_and_output();
        (self.input.input_append_buf(), output)
    }

    fn can_use_input(&self) -> bool {
        self.input.can_use_input()
    }
}

impl<T: Transport> Transport for WireCapTransport<T> {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self
    }

    fn transmit_output(
        &mut self,
        amount: usize,
        timeout: NextTimeout,
    ) -> std::result::Result<(), ureq::Error> {
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> std::result::Result<bool, ureq::Error> {
        let left = ERROR_WIRE_LEFT.get();
        if left == Some(0) {
            return Err(ureq::Error::Io(io::Error::other("error body read limit reached")));
        }
        if self.inner.buffers().input().is_empty() && !self.inner.await_input(timeout)? {
            return Ok(false);
        }
        let staged = self.inner.buffers().input();
        let free = self.input.input_append_buf();
        let mut amount = staged.len().min(free.len());
        if let Some(left) = left {
            amount = amount.min(usize::try_from(left).unwrap_or(usize::MAX));
            ERROR_WIRE_LEFT.set(Some(left - amount as u64));
        }
        free[..amount].copy_from_slice(&staged[..amount]);
        self.input.input_appended(amount);
        self.inner.buffers().input_consume(amount);
        Ok(amount > 0)
    }

    /// Never open for reuse while `inner` holds bytes not yet handed over: ureq checks only the
    /// buffer it sees before pooling a connection, and the next response must not begin with
    /// what this one left behind.
    fn is_open(&mut self) -> bool {
        self.inner.buffers().input().is_empty() && self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

fn remaining_duration(start: UreqInstant, limit: Duration, now: UreqInstant) -> Duration {
    match (now, start) {
        (UreqInstant::Exact(current), UreqInstant::Exact(start)) => {
            limit.saturating_sub(current.saturating_duration_since(start))
        }
        (UreqInstant::NotHappening, _) | (UreqInstant::Exact(_), UreqInstant::AlreadyHappened) => {
            Duration::ZERO
        }
        _ => limit,
    }
}

/// Remaining connection budget at `details.current_time()`, failing immediately once spent.
///
/// ureq 3.5.2's `TcpConnector` calls `NextTimeout::not_zero()`, which turns a zero budget into
/// one second and continues past address-specific errors without re-checking elapsed time.
/// Checking the clock before connecting and before each address prevents expired-budget and
/// multi-address overruns. (ureq's `TcpConnector` still enforces an internal 10 ms minimum on a
/// single positive-budget socket connect.)
fn remaining_timeout(
    details: &ConnectionDetails,
) -> std::result::Result<(UreqInstant, NextTimeout), ureq::Error> {
    let now = (details.current_time)();
    let mut timeout = details.timeout;
    let UreqDuration::Exact(after) = timeout.after else {
        return Ok((now, timeout));
    };
    let remaining = remaining_duration(details.now, after, now);
    if remaining.is_zero() {
        return Err(ureq::Error::Timeout(timeout.reason));
    }
    timeout.after = remaining.into();
    Ok((now, timeout))
}

/// Wraps `ConnectProxyConnector` so the proxy tunnel's `CONNECT` writes and fragmented response
/// reads share the original connect deadline, then releases that cap once the tunnel opens.
///
/// ureq 3.5.2's `ConnectProxyConnector` re-arms a fresh relative timeout after proxy DNS/TCP
/// setup and passes the same relative timeout to each response read, allowing slow or fragmented
/// proxy replies to overrun both the connect and global budgets.
#[derive(Debug, Default)]
struct BoundedConnectProxyConnector<C = ConnectProxyConnector> {
    inner: C,
}

impl<C> BoundedConnectProxyConnector<C> {
    fn new(inner: C) -> Self {
        Self { inner }
    }
}

struct ClearConnectDeadline(Arc<AtomicBool>);

impl Drop for ClearConnectDeadline {
    fn drop(&mut self) {
        self.0.store(false, Ordering::Release);
    }
}

struct ConnectDeadlineTransport {
    inner: Box<dyn Transport>,
    active: Arc<AtomicBool>,
    started: UreqInstant,
    budget: NextTimeout,
    current_time: Arc<dyn Fn() -> UreqInstant + Send + Sync + 'static>,
}

impl std::fmt::Debug for ConnectDeadlineTransport {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ConnectDeadlineTransport")
            .field("inner", &self.inner)
            .field("active", &self.active.load(Ordering::Relaxed))
            .finish_non_exhaustive()
    }
}

impl ConnectDeadlineTransport {
    fn bound_timeout(
        &self,
        mut timeout: NextTimeout,
    ) -> std::result::Result<NextTimeout, ureq::Error> {
        if !self.active.load(Ordering::Acquire) {
            return Ok(timeout);
        }
        let UreqDuration::Exact(limit) = self.budget.after else {
            return Ok(timeout);
        };
        let remaining = remaining_duration(self.started, limit, (self.current_time)());
        if remaining.is_zero() {
            return Err(ureq::Error::Timeout(self.budget.reason));
        }
        let remaining = UreqDuration::Exact(remaining);
        if remaining < timeout.after {
            timeout.after = remaining;
            timeout.reason = self.budget.reason;
        }
        Ok(timeout)
    }
}

impl Transport for ConnectDeadlineTransport {
    fn buffers(&mut self) -> &mut dyn Buffers {
        self.inner.buffers()
    }

    fn transmit_output(
        &mut self,
        amount: usize,
        timeout: NextTimeout,
    ) -> std::result::Result<(), ureq::Error> {
        let timeout = self.bound_timeout(timeout)?;
        self.inner.transmit_output(amount, timeout)
    }

    fn await_input(&mut self, timeout: NextTimeout) -> std::result::Result<bool, ureq::Error> {
        let timeout = self.bound_timeout(timeout)?;
        self.inner.await_input(timeout)
    }

    fn is_open(&mut self) -> bool {
        self.inner.is_open()
    }

    fn is_tls(&self) -> bool {
        self.inner.is_tls()
    }
}

impl<In: Transport, C: Connector<In>> Connector<In> for BoundedConnectProxyConnector<C> {
    type Out = C::Out;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
        if chained.is_some() || details.config.proxy().is_none() {
            return self.inner.connect(details, chained);
        }
        let (started, budget) = remaining_timeout(details)?;
        let active = Arc::new(AtomicBool::new(true));
        let _clear = ClearConnectDeadline(active.clone());
        let orig_run = details.run_connector.clone();
        let current_time = details.current_time.clone();
        let active_for_transport = active.clone();
        let run_connector = Arc::new(move |proxy_details: &ConnectionDetails| {
            let transport = (orig_run)(proxy_details)?;
            Ok(Box::new(ConnectDeadlineTransport {
                inner: transport,
                active: active_for_transport.clone(),
                started,
                budget,
                current_time: current_time.clone(),
            }) as Box<dyn Transport>)
        });
        let mut addrs = details.resolver.empty();
        for addr in &details.addrs {
            if addrs.try_push(*addr).is_err() {
                break;
            }
        }
        let wrapped = ConnectionDetails {
            uri: details.uri,
            addrs,
            config: details.config,
            request_level: details.request_level,
            resolver: details.resolver,
            now: started,
            timeout: budget,
            current_time: details.current_time.clone(),
            run_connector,
            register_shutdown: details.register_shutdown.clone(),
        };
        self.inner.connect(&wrapped, None)
    }
}

#[derive(Debug)]
struct BoundedConnector<C>(C);

impl<C: Connector<()>> Connector<()> for BoundedConnector<C> {
    type Out = C::Out;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<()>,
    ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
        let (now, timeout) = remaining_timeout(details)?;
        let mut addrs = details.resolver.empty();
        for addr in &details.addrs {
            if addrs.try_push(*addr).is_err() {
                break;
            }
        }
        let bounded = ConnectionDetails {
            uri: details.uri,
            addrs,
            config: details.config,
            request_level: details.request_level,
            resolver: details.resolver,
            now,
            timeout,
            current_time: details.current_time.clone(),
            run_connector: details.run_connector.clone(),
            register_shutdown: details.register_shutdown.clone(),
        };
        self.0.connect(&bounded, chained)
    }
}

#[derive(Debug, Default)]
struct BoundedTcpConnector<C = TcpConnector> {
    inner: C,
}

impl<C> BoundedTcpConnector<C> {
    fn new(inner: C) -> Self {
        Self { inner }
    }
}

impl<In: Transport, C: Connector<()>> Connector<In> for BoundedTcpConnector<C> {
    type Out = Either<In, C::Out>;

    fn connect(
        &self,
        details: &ConnectionDetails,
        chained: Option<In>,
    ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
        if let Some(transport) = chained {
            return Ok(Some(Either::A(transport)));
        }
        let (_, initial_timeout) = remaining_timeout(details)?;
        if details.addrs.is_empty() {
            return self.inner.connect(details, None).map(|t| t.map(Either::B));
        }

        // ureq's geometric series of shares (1, 1/2, 1/4, ... of `total_weight`) decides each
        // address's connect timeout; see [`address_timeout`]. A timed-out address halves the
        // weight the next one gets; an address-specific failure keeps the current weight, since
        // it says nothing about how slow the network is.
        let num_addrs = details.addrs.len();
        let mut weight = 1.0_f64;

        let mut last_err: Option<ureq::Error> = None;
        for (index, addr) in details.addrs.iter().enumerate() {
            let (now, mut timeout) = remaining_timeout(details)?;
            if let (UreqDuration::Exact(original), UreqDuration::Exact(remaining)) =
                (initial_timeout.after, timeout.after)
            {
                timeout.after = address_timeout(original, remaining, index, num_addrs, weight).into();
            }

            let mut single = details.resolver.empty();
            single.push(*addr);
            let attempt = ConnectionDetails {
                uri: details.uri,
                addrs: single,
                config: details.config,
                request_level: details.request_level,
                resolver: details.resolver,
                now,
                timeout,
                current_time: details.current_time.clone(),
                run_connector: details.run_connector.clone(),
                register_shutdown: details.register_shutdown.clone(),
            };

            match self.inner.connect(&attempt, None) {
                Ok(Some(transport)) => return Ok(Some(Either::B(transport))),
                Ok(None) => continue,
                Err(ureq::Error::Io(e)) if is_addr_specific_error(&e) => {
                    last_err = Some(ureq::Error::Io(e));
                    continue;
                }
                Err(ureq::Error::Timeout(_)) => {
                    remaining_timeout(details)?;
                    last_err = Some(ureq::Error::Timeout(ureq::Timeout::Connect));
                    weight /= 2.0;
                }
                Err(e) => return Err(e),
            }
        }

        Err(last_err.unwrap_or_else(|| {
            ureq::Error::Io(io::Error::new(
                io::ErrorKind::ConnectionRefused,
                "Connection refused",
            ))
        }))
    }
}

/// ureq 3.5.2's single-address `TcpConnector::try_connect_with` minimum: every positive timeout
/// is converted to whole milliseconds (`(secs * 1000.0) as u64`) and clamped up to this.
const MIN_PER_ADDRESS_TIMEOUT: Duration = Duration::from_millis(10);

/// The connect timeout for the address at `index` of `num_addrs`, with `remaining` of the
/// `original` connect budget left and `weight` its share in ureq's geometric series.
///
/// It is [`original_split`]'s cap, which reserves each later address `j` its share of
/// `original`, `s_j = original * 2^-j / total_weight`, unless that cap is less than the next
/// address's share `s_(index + 1)`. That takes an earlier address having overrun the cap it was
/// given (a refusal or timeout that came back late): while every earlier attempt ended within its
/// cap, what is left covers this address's original cap on top of the later shares, and the
/// original split is used unchanged (checked across address counts and budgets by
/// `bounded_tcp_connector_keeps_budget_floor_and_order_whatever_the_first_address_takes`). After
/// such an overrun the shortfall comes off the largest shares first, this address's included: the
/// cap is the level `L` with `L + sum of min(s_j, L) = remaining` over the later addresses the
/// budget can fund (see [`fundable_after`]), so this address and every later one whose share
/// exceeds `L` get `L`, and the smaller later shares stay whole. The cap is then kept within
/// what leaves each later address the budget can fund its 10 ms floor, and never below the
/// original cap. `L` equals the next share exactly where the original cap falls below it, so the
/// cap moves continuously as an overrun grows; it is never below the floor, never above
/// `remaining`, and never above this address's nominal share (`L <= s_(index + 1)`).
///
/// So in a run of stalled addresses each gets no less than the next (up to ureq's
/// whole-millisecond conversion) while the budget funds a 10 ms slot for every address left,
/// with one exception: an address already at its nominal share can get less than a last address
/// that takes whatever is left, when fast refusals left time unused. Once the budget funds fewer
/// slots than there are addresses left, the floors decide and the order can invert: 4 addresses,
/// 40 ms: a1 gets 10 ms (30 ms kept for three floors) and comes back at 11 ms; a2 gets its
/// nominal 10.7 ms (ureq waits 10 ms); with 19 ms left no slot after a3 is funded, so a3 takes
/// all of it and a4 is not tried.
fn address_timeout(
    original: Duration,
    remaining: Duration,
    index: usize,
    num_addrs: usize,
    weight: f64,
) -> Duration {
    let split = original_split(original, remaining, index, num_addrs, weight);
    if index + 1 >= num_addrs {
        return split;
    }
    let funded = fundable_after(remaining, num_addrs - index - 1);
    let total_weight = 2.0 * (1.0 - 0.5_f64.powi(num_addrs as i32));
    // The shares of the later addresses the budget can fund, largest first: the series halves
    // with each address.
    let shares: Vec<f64> = (index + 1..=index + funded)
        .map(|j| original.as_secs_f64() * 0.5_f64.powi(j as i32) / total_weight)
        .collect();
    if shares.is_empty() || split.as_secs_f64() >= shares[0] {
        return split;
    }
    // With the `capped` largest later shares cut to the level, the level is what is left of
    // `remaining` after the uncut ones, split evenly between them and this address; it is the
    // one that lies between the last cut share and the first uncut one.
    let left = remaining.as_secs_f64();
    let level = (1..=shares.len())
        .find_map(|capped| {
            let uncut: f64 = shares[capped..].iter().sum();
            let level = (left - uncut) / (capped + 1) as f64;
            let next_uncut = shares.get(capped).copied().unwrap_or(0.0);
            (level >= next_uncut).then_some(level)
        })
        .unwrap_or(0.0);
    let floor_reserve =
        MIN_PER_ADDRESS_TIMEOUT.saturating_mul(u32::try_from(funded).unwrap_or(u32::MAX));
    Duration::try_from_secs_f64(level.max(0.0))
        .unwrap_or(Duration::ZERO)
        .min(remaining.saturating_sub(floor_reserve))
        .max(split)
}

/// How many of the `remaining_after` later addresses `remaining` can still fund a 10 ms slot
/// for after this one's: at most `floor(remaining / 10 ms) - 1` (see [`MIN_PER_ADDRESS_TIMEOUT`]).
fn fundable_after(remaining: Duration, remaining_after: usize) -> usize {
    let max_slots = usize::try_from(remaining.as_millis() / MIN_PER_ADDRESS_TIMEOUT.as_millis())
        .unwrap_or(usize::MAX);
    remaining_after.min(max_slots.saturating_sub(1))
}

/// An address's share of `original` in ureq's geometric series.
fn nominal_share(original: Duration, remaining: Duration, num_addrs: usize, weight: f64) -> Duration {
    let total_weight = 2.0 * (1.0 - 0.5_f64.powi(num_addrs as i32));
    Duration::try_from_secs_f64(original.as_secs_f64() * weight / total_weight).unwrap_or(remaining)
}

/// The connect timeout that reserves the later addresses' shares of `original`.
///
/// - Its nominal share (see [`nominal_share`]) caps it: time freed by a fast refusal goes on to
///   the addresses after it rather than all to the next one.
/// - The later addresses' shares of `original` are reserved, and at least 10 ms for each of the
///   `fundable_after` (see [`fundable_after`]) later addresses the budget can fund, rather than
///   pretending a tight budget splits into sub-10 ms slices. When none can be funded
///   (`remaining < 20 ms`, or this is the last address) this address gets all of `remaining`, so
///   no unfunded sub-10 ms tail is carved out. Fast failures (e.g. an immediate ECONNREFUSED)
///   leave `remaining` intact for later addresses; stalled attempts stop once it hits zero,
///   leaving any unfunded addresses untried.
/// - Whenever `remaining >= 10 ms` the result is at least 10 ms, ureq's effective minimum,
///   rather than a sub-10 ms value ureq would silently raise.
/// - On a positive remainder under 10 ms, that remainder is still passed to ureq rather than
///   failing early, so a fast peer can connect within the deadline; if it stalls, ureq's 10 ms
///   minimum can extend that final socket wait by up to 10 ms past the deadline before the
///   post-attempt `remaining_timeout` check returns `Timeout`.
fn original_split(
    original: Duration,
    remaining: Duration,
    index: usize,
    num_addrs: usize,
    weight: f64,
) -> Duration {
    let fundable_after = fundable_after(remaining, num_addrs - index - 1);
    if fundable_after == 0 {
        return remaining;
    }
    let total_weight = 2.0 * (1.0 - 0.5_f64.powi(num_addrs as i32));
    let effective_floor = MIN_PER_ADDRESS_TIMEOUT.min(remaining);
    let nominal = nominal_share(original, remaining, num_addrs, weight);
    // The series weights of addresses `index + 1 .. num_addrs`.
    let tail_weight =
        (2.0 * (0.5_f64.powi((index + 1) as i32) - 0.5_f64.powi(num_addrs as i32))).max(0.0);
    let tail_reserve =
        Duration::try_from_secs_f64(original.as_secs_f64() * tail_weight / total_weight)
            .unwrap_or(Duration::ZERO);
    let floor_reserve =
        MIN_PER_ADDRESS_TIMEOUT.saturating_mul(u32::try_from(fundable_after).unwrap_or(u32::MAX));
    let max_reserve = remaining.saturating_sub(effective_floor);
    let reserve = tail_reserve.max(floor_reserve).min(max_reserve);
    let cap = remaining.saturating_sub(reserve);
    nominal.min(cap).max(effective_floor)
}

fn is_addr_specific_error(e: &io::Error) -> bool {
    #[cfg(windows)]
    const WSAEACCES: i32 = 10013;
    #[cfg(windows)]
    if e.raw_os_error() == Some(WSAEACCES) {
        return true;
    }

    matches!(
        e.kind(),
        io::ErrorKind::ConnectionRefused
            | io::ErrorKind::HostUnreachable
            | io::ErrorKind::NetworkUnreachable
            | io::ErrorKind::NetworkDown
            | io::ErrorKind::AddrNotAvailable
    )
}

type Lookup = dyn Fn(&str) -> io::Result<Vec<SocketAddr>> + Send + Sync;

/// Host lookups that end with the request making them.
///
/// ureq resolves a host before its request timeout applies, and the system resolver cannot be
/// interrupted. So each lookup runs on a thread of its own while the request waits only as long
/// as it may: REQUEST_TIMEOUT, cut short by the caller's deadline. A lookup that outlives its
/// request finishes unread; no request is ever made with what it finds. At most `max` lookups
/// run at once, abandoned ones included; beyond that a lookup fails rather than add a thread.
struct Resolver {
    lookup: Arc<Lookup>,
    running: &'static AtomicUsize,
    max: usize,
}

impl std::fmt::Debug for Resolver {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Resolver").field("max", &self.max).finish_non_exhaustive()
    }
}

impl ureq::unversioned::resolver::Resolver for Resolver {
    fn resolve(
        &self,
        uri: &Uri,
        _config: &ureq::config::Config,
        timeout: NextTimeout,
    ) -> std::result::Result<ResolvedSocketAddrs, ureq::Error> {
        let netloc = uri.scheme().zip(uri.authority())
            .and_then(|(scheme, authority)| DefaultResolver::host_and_port(scheme, authority))
            .ok_or(ureq::Error::HostNotFound)?;
        let addresses = self.resolve_within(&netloc, *timeout.after)?;
        let mut resolved = self.empty();
        for address in addresses {
            if resolved.try_push(address).is_err() {
                break;
            }
        }
        if resolved.is_empty() {
            return Err(ureq::Error::HostNotFound);
        }
        Ok(resolved)
    }
}

impl Resolver {
    fn resolve_within(&self, netloc: &str, within: Duration) -> io::Result<Vec<SocketAddr>> {
        if let Ok(addr) = netloc.parse::<SocketAddr>() {
            return Ok(vec![addr]);
        }
        let timed_out = || {
            io::Error::new(
                io::ErrorKind::TimedOut,
                format!("looking up {netloc} did not finish in time"),
            )
        };
        if within.is_zero() {
            return Err(timed_out());
        }
        if self.running.fetch_add(1, Ordering::SeqCst) >= self.max {
            self.running.fetch_sub(1, Ordering::SeqCst);
            return Err(io::Error::other(format!(
                "{} earlier registry host lookups have not finished",
                self.max
            )));
        }
        let slot = LookupSlot(self.running);
        let (lookup, host) = (self.lookup.clone(), netloc.to_owned());
        let (found, result) = mpsc::sync_channel(1);
        // Should the thread not start, the closure is dropped with the slot in it.
        std::thread::Builder::new()
            .name("registry-lookup".into())
            .spawn(move || {
                let addrs = lookup(&host);
                // Freed before the answer is sent, so a caller that receives it can look up again.
                drop(slot);
                let _ = found.send(addrs);
            })?;
        match result.recv_timeout(within) {
            Ok(addrs) => addrs,
            Err(mpsc::RecvTimeoutError::Timeout) => Err(timed_out()),
            Err(mpsc::RecvTimeoutError::Disconnected) => {
                Err(io::Error::other(format!("looking up {netloc} failed")))
            }
        }
    }
}

/// One running lookup, counted until dropped.
struct LookupSlot(&'static AtomicUsize);

impl Drop for LookupSlot {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

/// The operator's registry credentials and the origin they are bound to, as configured in the
/// environment. Read when a registry challenges, never from a manifest or a server response.
#[derive(Debug, Default, Clone)]
struct CredentialEnv {
    username: Option<String>,
    password: Option<String>,
    /// `STACK_OCI_REGISTRY`, as written.
    registry: Option<String>,
}

/// What a challenged registry origin may be given.
#[derive(Debug, PartialEq)]
enum Grant {
    /// No credentials are configured: requests stay anonymous.
    Anonymous,
    /// The origin is the configured one.
    Credentials(String, String),
    /// Credentials are configured for another origin (named here); requests stay anonymous.
    Elsewhere(String),
}

impl CredentialEnv {
    fn from_env() -> Self {
        let var = |k: &str| std::env::var(k).ok();
        Self {
            username: var("STACK_OCI_USERNAME"),
            password: var("STACK_OCI_PASSWORD"),
            registry: var("STACK_OCI_REGISTRY"),
        }
    }

    /// Whether `origin` (already serialized by [`Url::origin`]) may receive the credentials.
    /// Credentials that are incomplete, unbound or bound to something that is not an origin
    /// are an error rather than sent anywhere.
    fn grant(&self, origin: &str) -> Result<Grant> {
        let unbound = |message: String| {
            StackError::new("oci_credentials_unbound", message).hint(format!(
                "set STACK_OCI_REGISTRY to the registry origin the credentials belong to (this request was for {origin}), or unset STACK_OCI_USERNAME and STACK_OCI_PASSWORD"
            ))
        };
        let (username, password) = match (&self.username, &self.password) {
            (None, None) => return Ok(Grant::Anonymous),
            (Some(u), Some(p)) => (u, p),
            (Some(_), None) => return Err(unbound("STACK_OCI_USERNAME is set without STACK_OCI_PASSWORD; Stack sent no credentials".into())),
            (None, Some(_)) => return Err(unbound("STACK_OCI_PASSWORD is set without STACK_OCI_USERNAME; Stack sent no credentials".into())),
        };
        let configured = match self.registry.as_deref().map(str::trim) {
            None | Some("") => {
                return Err(unbound(format!(
                    "registry {origin} asked for authentication, but STACK_OCI_USERNAME and STACK_OCI_PASSWORD are not bound to a registry origin; Stack sent no credentials"
                )))
            }
            // Not echoed: a malformed value may hold userinfo.
            Some(value) => registry_origin(value).ok_or_else(|| {
                unbound(
                    "STACK_OCI_REGISTRY is not a registry origin (scheme://host[:port], no path, query or userinfo); Stack sent no credentials".into(),
                )
            })?,
        };
        Ok(if configured == origin {
            Grant::Credentials(username.clone(), password.clone())
        } else {
            Grant::Elsewhere(configured)
        })
    }
}

/// `value` as an origin, if it is exactly one: HTTP(S), a host, an optional port and nothing
/// else (a lone trailing `/` is allowed). Default ports are dropped and the host lower-cased, so
/// `https://GHCR.io:443` and `https://ghcr.io` are the same origin.
fn registry_origin(value: &str) -> Option<String> {
    let url = Url::parse(value).ok()?;
    let bare = matches!(url.scheme(), "http" | "https")
        && url.host_str().is_some()
        && url.username().is_empty()
        && url.password().is_none()
        && url.path() == "/"
        && url.query().is_none()
        && url.fragment().is_none()
        // `Url` accepts `https:host`; an origin is written with `//`.
        && value.split_once("://").is_some();
    bare.then(|| url.origin().ascii_serialization())
}

fn basic(user: &str, pass: &str) -> String {
    use std::fmt::Write;
    // Minimal base64 so we don't pull in a crate for one header.
    const T: &[u8] = b"ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/";
    let input = format!("{user}:{pass}").into_bytes();
    let mut out = String::from("Basic ");
    for chunk in input.chunks(3) {
        let b = [
            chunk[0],
            *chunk.get(1).unwrap_or(&0),
            *chunk.get(2).unwrap_or(&0),
        ];
        let n = (u32::from(b[0]) << 16) | (u32::from(b[1]) << 8) | u32::from(b[2]);
        for i in 0..4 {
            if i <= chunk.len() {
                out.push(T[((n >> (18 - 6 * i)) & 63) as usize] as char);
            } else {
                let _ = out.write_char('=');
            }
        }
    }
    out
}

/// Bound DNS, connection and response body reads by the caller's remaining time.
fn request_timeout(method: &str) -> Result<Duration> {
    if crate::process::expired() {
        return Err(StackError::new("timed_out", format!("the deadline passed before a registry {method} request")));
    }
    Ok(crate::process::bounded(REQUEST_TIMEOUT))
}

/// A failed request to a token service at `realm`, said by its origin alone: the realm (its
/// path and query) comes from the registry's challenge and is never echoed, nor the service's
/// reply.
fn auth_err(realm: &Url, registry: &str, e: ureq::Error) -> StackError {
    let at = realm.origin().ascii_serialization();
    match e {
        ureq::Error::StatusCode(code) => {
            let mut err = StackError::new(
                if code == 401 || code == 403 { "oci_unauthorized" } else { "oci_failed" },
                format!("authenticate at the token service {at}: HTTP {code}"),
            );
            if code == 401 || code == 403 {
                err = err.hint(format!(
                    "if you trust {registry}, set STACK_OCI_USERNAME and STACK_OCI_PASSWORD for it with STACK_OCI_REGISTRY={registry}; credentials are sent only to that origin"
                ));
            }
            err
        }
        // Report transport failures without displaying the URL or the underlying error.
        other => {
            let reason = match other {
                ureq::Error::Io(e) if e.kind() == io::ErrorKind::TimedOut => "request did not finish in time".into(),
                ureq::Error::Io(e) => e.kind().to_string(),
                ureq::Error::Timeout(_) => "request timed out".into(),
                ureq::Error::HostNotFound => "host not found".into(),
                _ => "HTTP transport error".into(),
            };
            StackError::new("oci_unreachable", format!("authenticate at the token service {at}: {reason}"))
        }
    }
}

/// `registry` is the origin whose credentials would apply, named in the hint for 401 and 403.
/// The body is previewed: only for requests that carried no secret it could echo (see
/// [`oci_status_codes_err`]).
fn oci_status_err(context: &str, registry: &str, resp: Response<ureq::Body>) -> StackError {
    let (code, body) = read_error_body(resp);
    let preview: String = String::from_utf8_lossy(&body).chars().take(200).collect();
    status_err(context, registry, code, &format!(" {}", preview.escape_debug()))
}

/// [`oci_status_err`] for a request that carried credentials or went to a location the registry
/// chose, which a reply could echo back: no free-form text from the body, only the OCI error
/// codes it lists (see [`registry_error_codes`]).
fn oci_status_codes_err(context: &str, registry: &str, resp: Response<ureq::Body>) -> StackError {
    let (code, body) = read_error_body(resp);
    let codes = registry_error_codes(&body);
    let detail = if codes.is_empty() { String::new() } else { format!(" ({})", codes.join(", ")) };
    status_err(context, registry, code, &detail)
}

/// The status of an error response and at most [`MAX_ERROR_BODY`] decoded bytes of its body,
/// read under [`MAX_ERROR_WIRE`].
fn read_error_body(resp: Response<ureq::Body>) -> (u16, Vec<u8>) {
    let code = resp.status().as_u16();
    let mut body = Vec::new();
    let _cap = WireCap::arm(MAX_ERROR_WIRE);
    let _ = resp
        .into_body()
        .into_reader()
        .take(MAX_ERROR_BODY)
        .read_to_end(&mut body);
    (code, body)
}

fn status_err(context: &str, registry: &str, code: u16, detail: &str) -> StackError {
    let code_name = if code == 404 {
        "oci_not_found"
    } else if code == 401 || code == 403 {
        "oci_unauthorized"
    } else {
        "oci_failed"
    };
    let mut err = StackError::new(code_name, format!("{context}: HTTP {code}{detail}"));
    if code == 401 || code == 403 {
        err = err.hint(format!(
            "if you trust {registry}, set STACK_OCI_USERNAME and STACK_OCI_PASSWORD for it with STACK_OCI_REGISTRY={registry}; credentials are sent only to that origin"
        ));
    }
    err
}

/// The error codes the OCI Distribution Specification defines (its "Error Codes" table,
/// code-1 to code-14).
const OCI_ERROR_CODES: [&str; 14] = [
    "BLOB_UNKNOWN",
    "BLOB_UPLOAD_INVALID",
    "BLOB_UPLOAD_UNKNOWN",
    "DIGEST_INVALID",
    "MANIFEST_BLOB_UNKNOWN",
    "MANIFEST_INVALID",
    "MANIFEST_UNKNOWN",
    "NAME_INVALID",
    "NAME_UNKNOWN",
    "SIZE_INVALID",
    "UNAUTHORIZED",
    "DENIED",
    "UNSUPPORTED",
    "TOOMANYREQUESTS",
];

/// The `code`s of a distribution-spec error body (`{"errors": [{"code": "DENIED", ...}]}`) that
/// are among [`OCI_ERROR_CODES`], as Stack's own copies, at most four and each once. Nothing of
/// the body itself is kept: a server could put anything in `code`, a token included.
fn registry_error_codes(body: &[u8]) -> Vec<&'static str> {
    let Ok(body) = serde_json::from_slice::<Value>(body) else { return Vec::new() };
    let Some(errors) = body.get("errors").and_then(Value::as_array) else { return Vec::new() };
    let mut codes = Vec::new();
    for code in errors.iter().filter_map(|e| e.get("code")?.as_str()) {
        if let Some(known) = OCI_ERROR_CODES.iter().find(|known| **known == code) {
            if !codes.contains(known) && codes.len() < 4 {
                codes.push(*known);
            }
        }
    }
    codes
}

/// Where a request is sent: a URL Stack built from a reference, or a location the registry
/// chose (an upload session), which may carry a capability in its path as well as its query.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Destination {
    Stack,
    UploadLocation,
}

/// A request as an error names it. Stack's own URLs are shown without query or fragment; a
/// location the registry chose, and wherever a redirect led, by origin alone.
fn describe_request(method: &str, start: &Url, destination: Destination, redirected_to: Option<&Url>) -> String {
    let mut shown = match destination {
        Destination::Stack => format!("{method} {}", shown_url(start)),
        Destination::UploadLocation => format!("{method} the upload location at {}", start.origin().ascii_serialization()),
    };
    if let Some(to) = redirected_to {
        shown.push_str(&format!(" (redirected to {})", to.origin().ascii_serialization()));
    }
    shown
}

/// `url` as an error shows it: without its query or fragment, where redirect and upload
/// locations carry pre-signed tokens and upload state.
fn shown_url(url: &Url) -> String {
    let mut shown = url.clone();
    shown.set_query(None);
    shown.set_fragment(None);
    shown.into()
}

/// A request failure as an error shows it: ureq's `BadUri` repeats the whole URI, query included.
fn transport_reason(e: ureq::Error) -> String {
    match e {
        ureq::Error::BadUri(_) => "invalid request URL".into(),
        other => other.to_string(),
    }
}

/// Whether `status` is a success for a registry request with `method`.
///
/// Reads (`GET` and `HEAD` of a manifest or blob) succeed with exactly 200: Stack never sends
/// `Range`, so a 206 is only part of the content, a 204 has none, and a 202 says the request was
/// accepted but not completed, whatever status text it carries; any of them would otherwise be
/// taken for the content (a tag resolving to the digest of empty bytes, a blob counted as already
/// uploaded, a partial layer reported as a digest mismatch). Writes (`POST`
/// and `PUT` of uploads and manifests) accept any 2xx, for compatibility with registries that
/// answer with another success than the spec's 202 or 201; nothing is read from their bodies.
fn accepts(method: &str, status: StatusCode) -> bool {
    match method {
        "GET" | "HEAD" => status == StatusCode::OK,
        _ => status.is_success(),
    }
}

fn response_header<'a>(resp: &'a Response<ureq::Body>, name: &str) -> Option<&'a str> {
    resp.headers().get(name)?.to_str().ok()
}

impl Client {
    /// Authorization belongs to the challenged registry origin, never to upload locations.
    fn send(
        &self,
        method: &str,
        url: &str,
        accept: Option<&str>,
        body: Option<(&[u8], &str)>,
    ) -> Result<Response<ureq::Body>> {
        self.send_to(method, url, Destination::Stack, accept, body)
    }

    fn send_to(
        &self,
        method: &str,
        url: &str,
        destination: Destination,
        accept: Option<&str>,
        body: Option<(&[u8], &str)>,
    ) -> Result<Response<ureq::Body>> {
        let mut target = parse_url(url)?;
        let start = target.clone();
        let origin = target.origin().ascii_serialization();
        let registry = self
            .credential_origin
            .borrow_mut()
            .get_or_insert(origin)
            .clone();
        let mut redirects = 0;
        let mut challenged = false;
        loop {
            validate_transport(&target, &registry)?;
            let target_origin = target.origin().ascii_serialization();
            let timeout = request_timeout(method)?;
            let mut req = Request::builder().method(method).uri(target.as_str());
            if let Some(a) = accept {
                req = req.header("Accept", a);
            }
            let mut authorized = false;
            if let Some((origin, token)) = self.token.borrow().as_ref() {
                if origin == &target_origin {
                    req = req.header("Authorization", token.as_str());
                    authorized = true;
                }
            }
            if let Some((_, ct)) = body {
                req = req.header("Content-Type", ct);
            }
            let context = || describe_request(method, &start, destination, (redirects > 0).then_some(&target));
            let req = req.body(()).map_err(|e| StackError::new("oci_failed", format!("{}: {e}", context())))?;
            let req = self.agent.configure_request(req).timeout_global(Some(timeout)).build();
            let resp = match body {
                Some((bytes, _)) => self.agent.run(req.map(|()| bytes)),
                None => self.agent.run(req),
            }.map_err(|e| StackError::new("oci_unreachable", format!("{}: {}", context(), transport_reason(e))))?;
            let status = resp.status();
            if status == StatusCode::UNAUTHORIZED && !challenged {
                let challenge = response_header(&resp, "WWW-Authenticate").unwrap_or_default();
                self.authenticate(challenge, &target, &registry)?;
                challenged = true;
                continue;
            }
            if [301, 302, 303, 307, 308].contains(&status.as_u16()) {
                if redirects == 5 {
                    return Err(StackError::new("oci_failed", "too many registry redirects"));
                }
                let location = response_header(&resp, "Location")
                    .ok_or_else(|| StackError::new("oci_failed", "redirect has no location"))?;
                target = target
                    .join(location)
                    .map_err(|_| StackError::new("oci_failed", "invalid redirect location"))?;
                redirects += 1;
                challenged = false;
                continue;
            }
            if !accepts(method, status) {
                // The reply may echo what this request carried: credentials, or a location the
                // registry chose (an upload session or any redirect target, whose path alone
                // can be a capability).
                let secret = authorized || destination == Destination::UploadLocation || redirects > 0;
                return Err(if secret {
                    oci_status_codes_err(&context(), &registry, resp)
                } else {
                    oci_status_err(&context(), &registry, resp)
                });
            }
            return Ok(resp);
        }
    }

    /// Answer `challenge` from `challenged`, which must be the request's own registry origin.
    /// Credentials go only to the origin the operator bound them to (see [`CredentialEnv`]),
    /// and through it only to its own or an approved token service.
    fn authenticate(&self, challenge: &str, challenged: &Url, registry: &str) -> Result<()> {
        #[cfg(test)]
        if let Some(credentials) = &self.credentials {
            return self.authenticate_with(challenge, challenged, registry, credentials);
        }
        self.authenticate_with(challenge, challenged, registry, &CredentialEnv::from_env())
    }

    fn authenticate_with(&self, challenge: &str, challenged: &Url, registry: &str, credentials: &CredentialEnv) -> Result<()> {
        let target_origin = challenged.origin().ascii_serialization();
        if target_origin != registry {
            return Err(StackError::new(
                "oci_auth_untrusted",
                "refusing authentication at a redirected origin",
            ));
        }
        if let Some(params) = challenge.strip_prefix("Bearer ") {
            let field = |k: &str| {
                params.split(',').find_map(|p| {
                    let (key, v) = p.trim().split_once('=')?;
                    (key == k).then(|| v.trim_matches('"').to_string())
                })
            };
            let realm = field("realm")
                .ok_or_else(|| StackError::new("oci_failed", "Bearer challenge has no realm"))?;
            let realm = parse_url(&realm)?;
            validate_transport(&realm, registry)?;
            let trusted = trusted_realm(
                &realm,
                registry,
                &std::env::var("STACK_OCI_AUTH_REALMS").unwrap_or_default(),
            )?;
            if !trusted {
                return Err(StackError::new("oci_auth_untrusted", format!("token origin {} is not approved", realm.origin().ascii_serialization()))
                    .hint("approve the registry's token service origin in STACK_OCI_AUTH_REALMS (comma-separated origins)"));
            }
            let grant = credentials.grant(registry)?;
            let timeout = request_timeout("GET")?;
            let mut token_url = realm.clone();
            for k in ["service", "scope"] {
                if let Some(v) = field(k) {
                    token_url.query_pairs_mut().append_pair(k, &v);
                }
            }
            let mut req = self.agent.get(token_url.as_str()).config()
                .timeout_global(Some(timeout))
                .http_status_as_error(true)
                .build();
            if let Grant::Credentials(u, p) = &grant {
                req = req.header("Authorization", basic(u, p));
            }
            // Auth requests never follow redirects, even to another approved origin.
            let resp = req.call().map_err(|e| auth_err(&realm, registry, e))?;
            if resp.status().is_redirection() {
                return Err(StackError::new(
                    "oci_auth_untrusted",
                    "token service redirected authentication",
                ));
            }
            if resp.status() != StatusCode::OK {
                return Err(auth_err(
                    &realm,
                    registry,
                    ureq::Error::StatusCode(resp.status().as_u16()),
                ));
            }
            let bytes = Self::read_limited(resp)?;
            let body: Value = serde_json::from_slice(&bytes)
                .map_err(|_| StackError::new("oci_failed", "invalid token response"))?;
            let token = body
                .get("token")
                .or_else(|| body.get("access_token"))
                .and_then(Value::as_str)
                .ok_or_else(|| StackError::new("oci_failed", "token response contains no token"))?;
            *self.token.borrow_mut() = Some((target_origin, format!("Bearer {token}")));
            Ok(())
        } else if challenge.starts_with("Basic") {
            match credentials.grant(registry)? {
                Grant::Credentials(u, p) => {
                    *self.token.borrow_mut() = Some((target_origin, basic(&u, &p)));
                    Ok(())
                }
                Grant::Anonymous => Err(StackError::new("oci_unauthorized", format!("registry {registry} requires credentials"))
                    .hint(format!("if you trust {registry}, set STACK_OCI_USERNAME and STACK_OCI_PASSWORD for it with STACK_OCI_REGISTRY={registry}"))),
                Grant::Elsewhere(configured) => Err(StackError::new(
                    "oci_unauthorized",
                    format!("registry {registry} requires credentials; STACK_OCI_USERNAME and STACK_OCI_PASSWORD are bound to {configured}, so Stack sent none"),
                )
                .hint(format!("credentials are sent only to STACK_OCI_REGISTRY; if you trust {registry}, use credentials for it with STACK_OCI_REGISTRY={registry}"))),
            }
        } else {
            Err(StackError::new(
                "oci_unauthorized",
                "unsupported registry authentication challenge",
            ))
        }
    }

    fn read_limited(resp: Response<ureq::Body>) -> Result<Vec<u8>> {
        let mut buf = Vec::new();
        resp.into_body().into_reader()
            .take(MAX_BLOB + 1)
            .read_to_end(&mut buf)
            .map_err(|e| io_error("registry response", e))?;
        if buf.len() as u64 > MAX_BLOB {
            return Err(StackError::new("oci_failed", "blob exceeds 256 MiB"));
        }
        Ok(buf)
    }

    /// Resolve a tag (or pass through a digest) to the manifest digest.
    pub fn resolve(&self, r: &Reference) -> Result<String> {
        if r.reference.starts_with("sha256:") {
            digest(&r.reference, "source_invalid", "the reference's digest")?;
            return Ok(r.reference.clone());
        }
        let url = format!("{}/manifests/{}", r.base(), r.reference);
        let resp = self.send("GET", &url, Some(MANIFEST_TYPE), None)?;
        let bytes = Self::read_limited(resp)?;
        Ok(format!("sha256:{}", sha256_hex(&bytes)))
    }

    /// Download the bundle at `digest` and install it at `dest`, which may be shared by other
    /// projects and processes, with the evidence that ties it to `digest` (see [`install`] and
    /// [`Evidence`]). A `dest` already there is left as it is: whether it may be reused is the
    /// caller's to decide (see [`Evidence::matches`] and [`Client::verify_cached`]).
    pub fn pull(&self, r: &Reference, manifest: &str, dest: &Path) -> Result<()> {
        digest(manifest, "oci_failed", "the manifest digest to pull")?;
        if dest.exists() {
            return Ok(());
        }
        let (layer, blob) = self.layer(r, manifest)?;
        install_with(&blob, dest, EXTRACT_LIMITS, |staged| {
            let content_hash = crate::hash::hash_dir(staged)?;
            Evidence { manifest: manifest.to_string(), layer: layer.clone(), content_hash }.write(dest)
        })
    }

    /// Check a bundle cached at `dest` with no evidence tying it to `manifest`, by fetching that
    /// manifest and its layer (each verified against its digest) and expanding the layer beside
    /// it: the cached tree is reused only when its content hash (`cached`) is the layer's, and its
    /// evidence is then recorded, so that later uses need no registry. Anything else is
    /// `content_hash_mismatch`, and the cached tree, which other projects may be using, is left
    /// for a person to remove.
    pub fn verify_cached(&self, r: &Reference, manifest: &str, dest: &Path, cached: &str) -> Result<()> {
        digest(manifest, "oci_failed", "the manifest digest to verify")?;
        let (layer, blob) = self.layer(r, manifest)?;
        let (parent, name) = cache_slot(dest)?;
        let _lock = FileLock::acquire(&parent.join(format!(".{name}.lock")))?;
        let prefix = format!(".{name}.verify-");
        // Only one verifier holds the lock: any other such directory was left by a crash.
        for entry in fs::read_dir(parent).map_err(|e| io_error(parent.display(), e))?.flatten() {
            if entry.file_name().to_string_lossy().starts_with(&prefix) {
                remove_tree(&entry.path());
            }
        }
        let staging = Staging(tempfile::Builder::new().prefix(&prefix).tempdir_in(parent).map_err(|e| io_error(parent.display(), e))?.keep());
        extract(&blob, &staging.0, EXTRACT_LIMITS)?;
        let content_hash = crate::hash::hash_dir(&staging.0)?;
        if content_hash != cached {
            return Err(StackError::new(
                "content_hash_mismatch",
                format!("the bundle cached at {} is not what {manifest} holds (its content hash is {cached}, the layer's {content_hash})", dest.display()),
            )
            .hint(format!("delete {} and retry", dest.display())));
        }
        Evidence { manifest: manifest.to_string(), layer, content_hash }.write(dest)
    }

    /// The manifest at `manifest` and its bundle layer, each verified against its digest, the
    /// layer's checked to be one before it is asked for.
    fn layer(&self, r: &Reference, manifest: &str) -> Result<(String, Vec<u8>)> {
        let url = format!("{}/manifests/{manifest}", r.base());
        let resp = self.send("GET", &url, Some(MANIFEST_TYPE), None)?;
        let bytes = Self::read_limited(resp)?;
        verify_digest(&bytes, manifest, "manifest")?;
        let parsed: Value = serde_json::from_slice(&bytes)
            .map_err(|e| StackError::new("oci_failed", format!("manifest is not JSON: {e}")))?;
        let layer = parsed["layers"]
            .as_array()
            .and_then(|ls| ls.iter().find(|l| l["mediaType"] == LAYER_TYPE))
            .ok_or_else(|| {
                StackError::new(
                    "bundle_invalid",
                    format!("{manifest} is not a stack bundle (no {LAYER_TYPE} layer)"),
                )
            })?;
        let layer_digest = layer["digest"].as_str().unwrap_or_default();
        digest(layer_digest, "bundle_invalid", &format!("the bundle layer manifest {manifest} names"))?;

        let url = format!("{}/blobs/{layer_digest}", r.base());
        let resp = self.send("GET", &url, None, None)?;
        let blob = Self::read_limited(resp)?;
        verify_digest(&blob, layer_digest, "layer")?;
        Ok((layer_digest.to_string(), blob))
    }

    /// Publish `dir` as a bundle artifact tagged `r.reference`. Returns the manifest digest.
    pub fn push(
        &self,
        dir: &Path,
        r: &Reference,
        title: &str,
        version: Option<&str>,
        force: bool,
    ) -> Result<String> {
        if r.reference.starts_with("sha256:") {
            return Err(StackError::new(
                "source_invalid",
                "publish needs a tag, not a digest",
            ));
        }
        let layer = archive(dir)?;
        let config = b"{}".to_vec();
        let manifest = Self::manifest(&layer, &config, title, version);
        let digest = format!("sha256:{}", sha256_hex(&manifest));
        // Consumers that resolved this tag earlier pinned its old digest; silently moving it
        // makes `compile --update` change their bundle. Republishing identical content is fine.
        if !force {
            match self.resolve(r) {
                Ok(existing) if existing != digest => {
                    return Err(StackError::new(
                        "tag_exists",
                        format!("{}:{} already points to {existing}", r.repository, r.reference),
                    )
                    .hint("publish a new tag, or pass --force to move this one"));
                }
                Ok(_) => {}
                Err(e) if e.code == "oci_not_found" => {}
                Err(e) => return Err(e),
            }
        }
        self.upload(r, &layer)?;
        self.upload(r, &config)?;
        let url = format!("{}/manifests/{}", r.base(), r.reference);
        self.send("PUT", &url, None, Some((&manifest, MANIFEST_TYPE)))?;
        Ok(digest)
    }

    fn manifest(layer: &[u8], config: &[u8], title: &str, version: Option<&str>) -> Vec<u8> {
        let mut annotations = json!({ "org.opencontainers.image.title": title });
        if let Some(v) = version {
            annotations["org.opencontainers.image.version"] = json!(v);
        }
        let manifest = json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "artifactType": ARTIFACT_TYPE,
            "config": { "mediaType": EMPTY_TYPE, "digest": format!("sha256:{}", sha256_hex(config)), "size": config.len() },
            "layers": [{ "mediaType": LAYER_TYPE, "digest": format!("sha256:{}", sha256_hex(layer)), "size": layer.len() }],
            "annotations": annotations,
        });
        serde_json::to_vec(&manifest).expect("manifest serializes")
    }

    fn upload(&self, r: &Reference, blob: &[u8]) -> Result<String> {
        let digest = format!("sha256:{}", sha256_hex(blob));
        let head = format!("{}/blobs/{digest}", r.base());
        if self.send("HEAD", &head, None, None).is_ok() {
            return Ok(digest);
        }
        let start = format!("{}/blobs/uploads/", r.base());
        let resp = self.send(
            "POST",
            &start,
            None,
            Some((&[], "application/octet-stream")),
        )?;
        let location = response_header(&resp, "Location")
            .ok_or_else(|| StackError::new("oci_failed", "registry gave no upload location"))?;
        let start_url = parse_url(&start)?;
        let mut put = start_url
            .join(location)
            .map_err(|_| StackError::new("oci_failed", "invalid upload location"))?;
        validate_transport(&put, &start_url.origin().ascii_serialization())?;
        put.query_pairs_mut().append_pair("digest", &digest);
        self.send_to(
            "PUT",
            put.as_str(),
            Destination::UploadLocation,
            None,
            Some((blob, "application/octet-stream")),
        )?;
        Ok(digest)
    }
}

/// Extract a verified layer into the shared cache at `dest`, exactly once.
///
/// Installers of one destination serialize on a sibling lock file, recheck `dest` under it, and
/// extract into their own uniquely named staging directory. Only a complete extraction is renamed
/// into place; every failure removes the staging directory. A competing installer that already
/// published `dest` counts as success. Staging directories left by a crashed installer are
/// removed by the next one, which is safe because staging only exists while the lock is held.
pub fn install(blob: &[u8], dest: &Path, limits: ExtractLimits) -> Result<()> {
    install_with(blob, dest, limits, |_| Ok(()))
}

/// The directory holding the cache entry `dest`, created if need be, and its name.
fn cache_slot(dest: &Path) -> Result<(&Path, String)> {
    match (dest.parent(), dest.file_name()) {
        (Some(parent), Some(name)) => {
            fs::create_dir_all(parent).map_err(|e| io_error(parent.display(), e))?;
            Ok((parent, name.to_string_lossy().into_owned()))
        }
        _ => Err(StackError::new("io", format!("invalid cache path {}", dest.display()))),
    }
}

/// [`install`], running `before` on the complete staged tree just before it is published (and
/// publishing nothing if that fails).
fn install_with(blob: &[u8], dest: &Path, limits: ExtractLimits, before: impl FnOnce(&Path) -> Result<()>) -> Result<()> {
    let (parent, name) = cache_slot(dest)?;
    let _lock = FileLock::acquire(&parent.join(format!(".{name}.lock")))?;
    if dest.exists() {
        return Ok(());
    }
    let prefix = format!(".{name}.staging-");
    for entry in fs::read_dir(parent)
        .map_err(|e| io_error(parent.display(), e))?
        .flatten()
    {
        if entry.file_name().to_string_lossy().starts_with(&prefix) {
            remove_tree(&entry.path());
        }
    }
    let staging = Staging(
        tempfile::Builder::new()
            .prefix(&prefix)
            .tempdir_in(parent)
            .map_err(|e| io_error(parent.display(), e))?
            .keep(),
    );
    extract(blob, &staging.0, limits)?;
    before(&staging.0)?;
    // Once renamed, nothing is left at the staging path for the guard to remove.
    fs::rename(&staging.0, dest).map_err(|e| io_error(dest.display(), e))
}

/// What ties a bundle cached at `dest` to the manifest it was installed from, kept beside it
/// (`.<name>.evidence.json`, never inside the tree its content hash covers): the manifest and
/// layer digests, each verified when the layer was downloaded, and the content hash of the tree
/// expanded from that layer. Written before the tree is published, so every tree this Stack
/// installed has it.
///
/// It is evidence against a cache Stack did not fill this way (one an earlier Stack filled, one
/// restored from elsewhere, one changed since), not a signature: like the cache itself it is
/// written by, and trusted to, the user Stack runs as.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct Evidence {
    pub manifest: String,
    pub layer: String,
    pub content_hash: String,
}

impl Evidence {
    fn path(dest: &Path) -> Option<std::path::PathBuf> {
        Some(dest.parent()?.join(format!(".{}.evidence.json", dest.file_name()?.to_string_lossy())))
    }

    fn write(&self, dest: &Path) -> Result<()> {
        let path = Self::path(dest).ok_or_else(|| StackError::new("io", format!("invalid cache path {}", dest.display())))?;
        let parent = path.parent().expect("a parent");
        let mut tmp = tempfile::NamedTempFile::new_in(parent).map_err(|e| io_error(parent.display(), e))?;
        io::Write::write_all(&mut tmp, &serde_json::to_vec(self).expect("evidence serializes")).map_err(|e| io_error(path.display(), e))?;
        tmp.persist(&path).map_err(|e| io_error(path.display(), e.error))?;
        Ok(())
    }

    /// Whether the evidence kept for the bundle cached at `dest` ties it to `manifest`, and the
    /// tree there still has the content hash it was installed with (`content_hash`, just
    /// computed).
    pub fn matches(dest: &Path, manifest: &str, content_hash: &str) -> bool {
        let Some(path) = Self::path(dest) else { return false };
        let Ok(bytes) = fs::read(&path) else { return false };
        serde_json::from_slice::<Self>(&bytes).is_ok_and(|e| e.manifest == manifest && is_digest(&e.layer) && e.content_hash == content_hash)
    }
}

/// A staging directory, removed with everything in it when dropped (under the install lock).
struct Staging(std::path::PathBuf);

impl Drop for Staging {
    fn drop(&mut self) {
        remove_tree(&self.0);
    }
}

/// Best-effort recursive removal, first granting the owner access to every directory so that
/// one without write or search permission cannot keep its contents in place.
fn remove_tree(path: &Path) {
    fn grant(path: &Path) {
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let Ok(meta) = fs::symlink_metadata(path) else {
                return;
            };
            if !meta.is_dir() {
                return;
            }
            let mode = meta.permissions().mode() | 0o700;
            let _ = fs::set_permissions(path, fs::Permissions::from_mode(mode));
            for entry in fs::read_dir(path).into_iter().flatten().flatten() {
                grant(&entry.path());
            }
        }
    }
    grant(path);
    let _ = fs::remove_dir_all(path);
}

/// Unpack only regular files and directories, within `limits`, refusing any entry that would
/// land outside `into`, inside a directory the content hash excludes, or under a non-UTF-8 name. The whole gzip stream is then read through the same budget: its length
/// and CRC must check out, anything after the tar end marker must be zero padding, and nothing
/// may follow the single gzip member.
fn extract(blob: &[u8], into: &Path, limits: ExtractLimits) -> Result<()> {
    let into = into
        .canonicalize()
        .map_err(|e| io_error(into.display(), e))?;
    let exceeded = Rc::new(Cell::new(false));
    let stream = Budget {
        inner: flate2::bufread::GzDecoder::new(blob),
        left: limits.bytes.saturating_add(
            limits
                .entries
                .saturating_add(1)
                .saturating_mul(ENTRY_OVERHEAD),
        ),
        exceeded: exceeded.clone(),
    };
    let too_large = |what: String| {
        StackError::new("bundle_too_large", format!("bundle layer exceeds {what}"))
            .hint("bundles are limited to 256 MiB of files and 10,000 entries")
    };
    let invalid = |e: std::io::Error| {
        if exceeded.get() {
            too_large(format!("{} bytes when expanded", limits.bytes))
        } else {
            StackError::new("bundle_invalid", format!("cannot extract layer: {}", shown_archive_text(&e.to_string())))
        }
    };
    let malformed = |what: &str| StackError::new("bundle_invalid", format!("layer {what}"));
    let mut archive = tar::Archive::new(stream);
    let (mut bytes, mut entries) = (0u64, 0u64);
    for entry in archive.entries().map_err(invalid)? {
        let entry = entry.map_err(invalid)?;
        entries += 1;
        if entries > limits.entries {
            return Err(too_large(format!("{} entries", limits.entries)));
        }
        let kind = entry.header().entry_type();
        if kind.is_pax_global_extensions() {
            continue;
        }
        if !kind.is_file() && !kind.is_dir() {
            return Err(StackError::new(
                "bundle_invalid",
                format!("unsupported layer entry type {kind:?}; bundles contain only files"),
            ));
        }
        bytes = bytes
            .checked_add(entry.size())
            .filter(|b| *b <= limits.bytes)
            .ok_or_else(|| too_large(format!("{} bytes when expanded", limits.bytes)))?;
        let path = entry.path().map_err(invalid)?;
        let mut relative = std::path::PathBuf::new();
        for part in path.components() {
            match part {
                // Never hashed, so never let into the shared cache (`archive` never writes them).
                std::path::Component::Normal(part) if crate::hash::excluded(part) => {
                    // Both pieces share the one limit; the directory is short unless padded
                    // with the code points `excluded` ignores.
                    let part = shown_archive_text_within(&part.to_string_lossy(), MAX_SHOWN_ARCHIVE_TEXT / 4);
                    let path = shown_archive_text_within(&path.to_string_lossy(), MAX_SHOWN_ARCHIVE_TEXT - part.chars().count());
                    return Err(malformed(&format!("entry {path} is inside {part}, which bundles cannot contain")))
                }
                std::path::Component::Normal(part) if part.to_str().is_none() => {
                    return Err(malformed(&format!("entry {} is not valid UTF-8", shown_archive_text(&path.to_string_lossy()))))
                }
                std::path::Component::Normal(part) => relative.push(part),
                std::path::Component::ParentDir => {
                    return Err(malformed(&format!(
                        "entry {} escapes the bundle",
                        shown_archive_text(&path.to_string_lossy())
                    )))
                }
                _ => {}
            }
        }
        if kind.is_dir() {
            // Created with default permissions, not the archived mode: a directory without
            // owner access could not be filled, hashed or cleaned up.
            fs::create_dir_all(into.join(&relative)).map_err(invalid)?;
            continue;
        }
        unpack_in(entry, &into, &invalid)?;
    }
    // Tar stops at its end marker; the gzip trailer behind it has not been checked yet.
    let mut stream = archive.into_inner();
    let mut chunk = [0u8; 8192];
    loop {
        let n = stream.read(&mut chunk).map_err(invalid)?;
        if n == 0 {
            break;
        }
        if chunk[..n].iter().any(|b| *b != 0) {
            return Err(malformed("has data after the end of the archive"));
        }
    }
    if !stream.inner.into_inner().is_empty() {
        return Err(malformed("has data after the gzip stream"));
    }
    Ok(())
}

fn unpack_in<R: Read>(
    mut entry: tar::Entry<'_, R>,
    into: &Path,
    invalid: &impl Fn(std::io::Error) -> StackError,
) -> Result<()> {
    // `unpack_in` strips leading `/` and refuses symlinked parents outside `into`; it skips
    // entries containing `..`, which `extract` has already rejected rather than dropped.
    if entry.unpack_in(into).map_err(invalid)? {
        Ok(())
    } else {
        Err(StackError::new(
            "bundle_invalid",
            format!(
                "layer entry {} escapes the bundle",
                shown_archive_text(&String::from_utf8_lossy(&entry.path_bytes()))
            ),
        ))
    }
}

/// Fails, rather than ending early, once more than `left` decompressed bytes are read.
struct Budget<R> {
    inner: R,
    left: u64,
    exceeded: Rc<Cell<bool>>,
}

impl<R: Read> Read for Budget<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        let n = self.inner.read(buf)?;
        match self.left.checked_sub(n as u64) {
            Some(left) => {
                self.left = left;
                Ok(n)
            }
            None => {
                self.exceeded.set(true);
                Err(std::io::Error::other("layer exceeds its expansion budget"))
            }
        }
    }
}

fn parse_url(value: &str) -> Result<Url> {
    let url =
        Url::parse(value).map_err(|_| StackError::new("source_invalid", "invalid registry URL"))?;
    if !matches!(url.scheme(), "http" | "https")
        || url.host_str().is_none()
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(StackError::new(
            "source_invalid",
            "registry URL must be HTTP(S) without userinfo or a fragment",
        ));
    }
    Ok(url)
}

fn loopback(url: &Url) -> bool {
    match url.host() {
        Some(url::Host::Domain("localhost")) => true,
        Some(url::Host::Ipv4(ip)) => ip.is_loopback(),
        Some(url::Host::Ipv6(ip)) => ip.is_loopback(),
        _ => false,
    }
}

/// The development opt-in for plain HTTP to non-loopback hosts: exactly `1`.
fn plain_http_opt_in() -> bool {
    parse_plain_http(std::env::var_os("STACK_OCI_PLAIN_HTTP").as_deref())
}

fn parse_plain_http(value: Option<&std::ffi::OsStr>) -> bool {
    value.is_some_and(|v| v == "1")
}

fn validate_transport(target: &Url, registry: &str) -> Result<()> {
    validate_transport_with(target, registry, plain_http_opt_in())
}

fn validate_transport_with(target: &Url, registry: &str, plain_http: bool) -> Result<()> {
    parse_url(target.as_str())?;
    if target.scheme() == "http"
        && (registry.starts_with("https:") || (!loopback(target) && !plain_http))
    {
        return Err(StackError::new(
            "oci_auth_untrusted",
            "refusing an insecure registry, token, or upload URL",
        ));
    }
    Ok(())
}

/// Whether a token service at `realm` may be asked: the registry's own origin, or one listed in
/// `approved` (comma-separated origins, normalized like `STACK_OCI_REGISTRY`). A listed value that
/// is not an origin is an error rather than silently ignored or loosely matched.
fn trusted_realm(realm: &Url, registry: &str, approved: &str) -> Result<bool> {
    let origin = realm.origin().ascii_serialization();
    if origin == registry {
        return Ok(true);
    }
    let mut trusted = false;
    for (index, value) in approved.split(',').map(str::trim).enumerate() {
        if value.is_empty() {
            continue;
        }
        let listed = registry_origin(value).ok_or_else(|| {
            StackError::new("oci_auth_untrusted", format!("STACK_OCI_AUTH_REALMS entry {} is not an origin", index + 1))
                .hint("list token service origins as scheme://host[:port], comma-separated, e.g. https://auth.docker.io")
        })?;
        trusted |= listed == origin;
    }
    Ok(trusted)
}

fn verify_digest(bytes: &[u8], expected: &str, what: &str) -> Result<()> {
    let actual = format!("sha256:{}", sha256_hex(bytes));
    if actual != expected {
        return Err(StackError::new(
            "content_hash_mismatch",
            format!("{what} digest {actual} != {expected}"),
        ));
    }
    Ok(())
}

/// Deterministic tar.gz: sorted paths, zeroed times and owners, only the executable bit kept.
pub fn archive(dir: &Path) -> Result<Vec<u8>> {
    let gz = GzBuilder::new()
        .mtime(0)
        .write(Vec::new(), Compression::default());
    let mut tar = tar::Builder::new(gz);
    tar.mode(tar::HeaderMode::Deterministic);
    for rel in list_files(dir)? {
        let path = dir.join(&rel);
        let data = fs::read(&path).map_err(|e| io_error(path.display(), e))?;
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(if is_executable(&path) { 0o755 } else { 0o644 });
        header.set_mtime(0);
        header.set_uid(0);
        header.set_gid(0);
        header.set_entry_type(tar::EntryType::Regular);
        tar.append_data(&mut header, &rel, data.as_slice())
            .map_err(|e| io_error(rel.display(), e))?;
    }
    let gz = tar.into_inner().map_err(|e| io_error("archive", e))?;
    gz.finish().map_err(|e| io_error("archive", e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use flate2::read::GzDecoder;

    #[test]
    fn parses_references() {
        let r = Reference::parse("ghcr.io/acme/pybase:1.0.0").unwrap();
        assert_eq!(
            (
                r.registry.as_str(),
                r.repository.as_str(),
                r.reference.as_str()
            ),
            ("ghcr.io", "acme/pybase", "1.0.0")
        );
        let pinned = format!("sha256:{}", "ab".repeat(32));
        let r = Reference::parse(&format!("localhost:5000/pybase@{pinned}")).unwrap();
        assert_eq!(
            (r.registry.as_str(), r.reference.as_str()),
            ("localhost:5000", pinned.as_str())
        );
        assert_eq!(
            Reference::parse("ghcr.io/acme/pybase").unwrap_err().code,
            "ref_required"
        );
        assert_eq!(
            Reference::parse("pybase:1").unwrap_err().code,
            "source_invalid"
        );
    }

    /// Only a digest may name a cache directory or a registry path; a tag, repository and
    /// registry only what their grammars allow, so nothing in a reference adds a path, query,
    /// fragment or userinfo to a request.
    #[test]
    fn references_carry_only_digests_tags_and_names_their_grammars_allow() {
        let hex = "0123456789abcdef".repeat(4);
        assert!(is_digest(&format!("sha256:{hex}")));
        for bad in [
            "sha256:abc".to_string(),
            format!("sha256:{}", hex.to_uppercase()),
            format!("sha512:{hex}"),
            format!("sha256:{hex}0"),
            format!("sha256:{}/..", &hex[..61]),
            format!("sha256:../../{}", &hex[..58]),
            format!(" sha256:{hex}"),
            String::new(),
        ] {
            assert!(!is_digest(&bad), "{bad}");
            let err = digest(&bad, "lock_invalid", "the digest").unwrap_err();
            assert_eq!(err.code, "lock_invalid");
        }
        // A value is shown bounded and escaped.
        let err = digest(&format!("x\u{1b}[31m{}", "y".repeat(500)), "oci_failed", "it").unwrap_err();
        assert!(!err.message.contains('\u{1b}') && err.message.len() < 200, "{}", err.message);
        for good in ["ghcr.io/acme/pybase:1.0.0", "localhost:5000/a/b-c/d__e:v_1.2-rc", "127.0.0.1:5000/x:Latest", "[::1]:5000/x:1"] {
            assert!(Reference::parse(good).is_ok(), "{good}");
        }
        for bad in [
            "ghcr.io/acme/pybase@sha256:abc",
            "ghcr.io/acme/pybase@sha256:../../../../etc/x",
            "ghcr.io/acme/pybase@latest",
            "ghcr.io/acme/../pybase:1",
            "ghcr.io/Acme/pybase:1",
            "ghcr.io/acme//pybase:1",
            "ghcr.io/acme/pybase-:1",
            "ghcr.io/acme/pybase:.hidden",
            "ghcr.io/acme/pybase:1?x=y",
            "ghcr.io/acme/pybase:1#f",
            "user@ghcr.io/acme/pybase:1",
            "ghcr.io?x/acme/pybase:1",
        ] {
            assert_eq!(Reference::parse(bad).unwrap_err().code, "source_invalid", "{bad}");
        }
        assert_eq!(Reference::parse(&format!("ghcr.io/a:{}", "t".repeat(129))).unwrap_err().code, "source_invalid");
    }

    /// A token service's failure is told by its origin alone: its realm's path and query come
    /// from the registry's challenge, and its reply from the service, and neither is echoed.
    #[test]
    fn token_service_failures_never_echo_the_realm_or_the_reply() {
        let realm = Url::parse("https://auth.example/realm-path/x?service=s&scope=dummy-scope").unwrap();
        let status = ureq::Error::StatusCode(403);
        let err = auth_err(&realm, "https://registry.example", status);
        assert_eq!(err.code, "oci_unauthorized");
        assert!(err.message.contains("https://auth.example") && err.message.contains("HTTP 403"), "{}", err.message);
        for hidden in ["realm-path", "dummy-scope", "dummy-reply-body"] {
            assert!(!err.message.contains(hidden), "{hidden}: {}", err.message);
        }
        // A connection refused names its kind, never the URL tried. The error is constructed
        // rather than provoked: a released ephemeral port can be rebound before it is dialed.
        let realm = Url::parse("http://127.0.0.1:9/realm-path?scope=dummy-scope").unwrap();
        let refused = ureq::Error::Io(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            "http://127.0.0.1:9/realm-path?scope=dummy-scope refused",
        ));
        let err = auth_err(&realm, "http://127.0.0.1", refused);
        assert_eq!(err.code, "oci_unreachable");
        assert!(
            err.message.contains("http://127.0.0.1:9")
                && err.message.contains(&io::ErrorKind::ConnectionRefused.to_string()),
            "{}",
            err.message
        );
        assert!(!err.message.contains("realm-path") && !err.message.contains("dummy-scope"), "{}", err.message);
    }

    #[test]
    fn registry_errors_show_only_a_bounded_terminal_safe_preview() {
        use std::io::{BufRead, BufReader, Cursor, Write};

        let payload = format!(
            "bad\n\x1b]52;c;clipboard\x07{}hidden-after-limit",
            "x".repeat(2048)
        );

        // 1. Direct proof that `oci_status_err` reads at most MAX_ERROR_BODY (1 KiB) from the
        // response body reader and escapes terminal control characters in the 200-char preview.
        struct CountingReader {
            inner: Cursor<Vec<u8>>,
            read: Arc<AtomicUsize>,
        }

        impl Read for CountingReader {
            fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
                let n = self.inner.read(buf)?;
                self.read.fetch_add(n, Ordering::SeqCst);
                Ok(n)
            }
        }

        let bytes_read = Arc::new(AtomicUsize::new(0));
        let resp = Response::builder()
            .status(500)
            .body(
                ureq::Body::builder().reader(CountingReader {
                    inner: Cursor::new(payload.as_bytes().to_vec()),
                    read: bytes_read.clone(),
                }),
            )
            .unwrap();
        let err = oci_status_err(
            "GET https://registry.example/v2/x",
            "https://registry.example",
            resp,
        );
        assert_eq!(err.code, "oci_failed");
        assert_eq!(bytes_read.load(Ordering::SeqCst), MAX_ERROR_BODY as usize);
        assert!(
            err.message
                .contains("HTTP 500 bad\\n\\u{1b}]52;c;clipboard\\u{7}"),
            "{}",
            err.message
        );
        assert!(!err.message.contains(['\n', '\x1b', '\x07']));
        assert!(!err.message.contains("hidden-after-limit"));
        assert!(!err.message.contains(&"x".repeat(180)));

        // 2. End-to-end loopback HTTP fixtures (proxy disabled by Client, credentials isolated via
        // `with_credentials`) declaring a 10 MiB error body and stalling after the first ~2 KiB:
        // an unbounded reader would block until the stall ends and lose the preview. No caller
        // deadline is set, so a slow scheduler cannot turn a routing case into a timeout.
        // The stall ends when the server is dropped, which also joins every thread it started.
        fn stalled_server(
            handler: impl Fn(SocketAddr, &str) -> (u16, Vec<(String, String)>, Option<usize>, Vec<u8>)
                + Send
                + Sync
                + 'static,
        ) -> Loopback {
            Loopback::serve(move |mut stream, stopped| {
                let Ok(addr) = stream.local_addr() else { return };
                let Ok(clone) = stream.try_clone() else { return };
                let mut reader = BufReader::new(clone);
                let mut line = String::new();
                if reader.read_line(&mut line).unwrap_or(0) == 0 {
                    return;
                }
                let path = line.split_whitespace().nth(1).unwrap_or_default().to_string();
                let mut header = String::new();
                while reader.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
                    header.clear();
                }
                let (status, headers, declared_len, body) = handler(addr, &path);
                let content_len = declared_len.unwrap_or(body.len());
                let mut head = format!(
                    "HTTP/1.1 {status} Fixture\r\nConnection: close\r\nContent-Length: {content_len}\r\n"
                );
                for (k, v) in headers {
                    head.push_str(&format!("{k}: {v}\r\n"));
                }
                head.push_str("\r\n");
                if stream.write_all(head.as_bytes()).is_ok() && stream.write_all(&body).is_ok() {
                    let _ = stream.flush();
                    let until = std::time::Instant::now() + Duration::from_secs(30);
                    while declared_len.is_some() && !stopped.load(Ordering::SeqCst) && std::time::Instant::now() < until {
                        std::thread::sleep(Duration::from_millis(10));
                    }
                }
            })
        }

        let declared = Some(10 * 1024 * 1024);
        let body_bytes = payload.as_bytes().to_vec();

        // 2a. Manifest GET returning 500 and 403, plus PR #48's status > 599 (600) on a redirect
        // target, all route through `oci_status_err` with bounded reads and escaped previews.
        for (tag, expected_code, expected_status, expect_hint) in [
            ("err500", "oci_failed", 500u16, false),
            ("err403", "oci_unauthorized", 403, true),
            ("redir600", "oci_failed", 600, false),
        ] {
            let body_bytes = body_bytes.clone();
            let server = stalled_server(move |_, path| {
                if path.ends_with("/err500") {
                    (500, Vec::new(), declared, body_bytes.clone())
                } else if path.ends_with("/err403") {
                    (403, Vec::new(), declared, body_bytes.clone())
                } else if path.ends_with("/redir600") {
                    (
                        307,
                        vec![("Location".into(), "/v2/x/manifests/target600".into())],
                        None,
                        Vec::new(),
                    )
                } else {
                    (600, Vec::new(), declared, body_bytes.clone())
                }
            });
            let r = Reference::parse(&format!("{}/x:{tag}", server.addr)).unwrap();
            let err = Client::default()
                .with_credentials(env(None, None, None))
                .resolve(&r)
                .unwrap_err();
            drop(server);
            assert_eq!(err.code, expected_code, "{tag}: {err:?}");
            assert_eq!(err.hint.is_some(), expect_hint, "{tag}: {err:?}");
            // A followed redirect's reply is never previewed, nor its target path shown.
            let expected = if tag == "redir600" {
                format!("(redirected to http://{}): HTTP 600", r.registry)
            } else {
                format!("HTTP {expected_status} bad\\n\\u{{1b}}]52;c;clipboard\\u{{7}}")
            };
            assert!(err.message.contains(&expected) && !err.message.contains("target600"), "{tag}: {}", err.message);
            assert!(!err.message.contains(['\n', '\x1b', '\x07']), "{tag}: {}", err.message);
            assert!(!err.message.contains("hidden-after-limit"), "{tag}: {}", err.message);
        }

        // 2b. PR #48's token error path (status > 599 with stalled 10 MiB OSC-52 body) maps
        // through `auth_err` without reading or echoing the response body.
        let token_body = body_bytes.clone();
        let server = stalled_server(move |addr, path| {
            if path.starts_with("/secret-token-path") {
                (600, Vec::new(), declared, token_body.clone())
            } else {
                (
                    401,
                    vec![(
                        "WWW-Authenticate".into(),
                        format!(
                            "Bearer realm=\"http://{addr}/secret-token-path?scope=secret-scope\""
                        ),
                    )],
                    None,
                    Vec::new(),
                )
            }
        });
        let r = Reference::parse(&format!("{}/x:1", server.addr)).unwrap();
        let err = Client::default()
            .with_credentials(env(None, None, None))
            .resolve(&r)
            .unwrap_err();
        drop(server);
        assert_eq!(err.code, "oci_failed", "{err:?}");
        assert!(err.message.contains("HTTP 600"), "{}", err.message);
        assert!(!err.message.contains(['\n', '\x1b', '\x07']), "{}", err.message);
        for hidden in ["secret-token-path", "secret-scope", "bad", "clipboard", "hidden-after-limit"] {
            assert!(!err.message.contains(hidden), "{hidden}: {}", err.message);
        }

        // 2c. Blob GET returning HTTP 600 with the same stalled 10 MiB OSC-52 body also routes
        // through `oci_status_err` with bounded reads and escaped previews.
        let layer_bytes = files(&[4]);
        let layer_digest = format!("sha256:{}", sha256_hex(&layer_bytes));
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "layers": [{ "mediaType": LAYER_TYPE, "digest": layer_digest, "size": layer_bytes.len() }],
        }))
        .unwrap();
        let manifest_digest = format!("sha256:{}", sha256_hex(&manifest));
        let blob_body = body_bytes;
        let server = stalled_server(move |_, path| {
            if path.contains("/manifests/") {
                (200, Vec::new(), None, manifest.clone())
            } else {
                (600, Vec::new(), declared, blob_body.clone())
            }
        });
        let r = Reference::parse(&format!("{}/x@{manifest_digest}", server.addr)).unwrap();
        let dest = tempfile::tempdir().unwrap();
        let err = Client::default()
            .with_credentials(env(None, None, None))
            .pull(&r, &manifest_digest, &dest.path().join("oci-x"))
            .unwrap_err();
        drop(server);
        assert_eq!(err.code, "oci_failed", "{err:?}");
        assert!(
            err.message
                .contains("HTTP 600 bad\\n\\u{1b}]52;c;clipboard\\u{7}"),
            "{}",
            err.message
        );
        assert!(!err.message.contains(['\n', '\x1b', '\x07']), "{}", err.message);
        assert!(!err.message.contains("hidden-after-limit"), "{}", err.message);
    }

    #[test]
    fn transport_checks_reject_downgrades_and_prefix_lookalikes() {
        assert!(!loopback(
            &Url::parse("http://localhost.attacker.example").unwrap()
        ));
        assert!(!loopback(
            &Url::parse("http://127.0.0.1.attacker.example").unwrap()
        ));
        assert!(loopback(&Url::parse("http://127.0.0.1:5000").unwrap()));
        assert!(validate_transport(
            &Url::parse("http://127.0.0.1/token").unwrap(),
            "https://registry.example"
        )
        .is_err());
        assert!(parse_url("https://user:secret@registry.example").is_err());
        assert!(parse_url("file:///tmp/token").is_err());
    }

    #[test]
    fn plain_http_requires_exactly_one() {
        use std::ffi::OsStr;
        assert!(parse_plain_http(Some(OsStr::new("1"))));
        for value in ["", "0", "false", "no", "true", "yes", " 1", "01"] {
            assert!(!parse_plain_http(Some(OsStr::new(value))), "{value:?}");
        }
        assert!(!parse_plain_http(None));
    }

    #[test]
    fn plain_http_opt_in_governs_references_and_every_transport_check() {
        let remote = Reference::parse("registry.example/acme/b:1").unwrap();
        assert_eq!(
            remote.base_with(false),
            "https://registry.example/v2/acme/b"
        );
        assert_eq!(remote.base_with(true), "http://registry.example/v2/acme/b");
        for registry in ["localhost:5000", "127.0.0.1:5000", "[::1]:5000"] {
            let local = Reference::parse(&format!("{registry}/b:1")).unwrap();
            assert_eq!(local.base_with(false), format!("http://{registry}/v2/b"));
        }
        for lookalike in ["localhost.attacker.example", "127.0.0.1.attacker.example"] {
            let r = Reference::parse(&format!("{lookalike}/b:1")).unwrap();
            assert!(r.base_with(false).starts_with("https://"), "{lookalike}");
        }

        let plain_registry = "http://127.0.0.1:5000";
        let remote_http = Url::parse("http://registry.example/token").unwrap();
        assert_eq!(
            validate_transport_with(&remote_http, plain_registry, false)
                .unwrap_err()
                .code,
            "oci_auth_untrusted"
        );
        assert!(validate_transport_with(&remote_http, plain_registry, true).is_ok());
        let local_http = Url::parse("http://localhost:5000/upload").unwrap();
        assert!(validate_transport_with(&local_http, plain_registry, false).is_ok());
        let lookalike = Url::parse("http://localhost.attacker.example/token").unwrap();
        assert!(validate_transport_with(&lookalike, plain_registry, false).is_err());
        // The opt-in never permits downgrading an HTTPS registry.
        for target in [&remote_http, &local_http] {
            assert!(validate_transport_with(target, "https://registry.example", true).is_err());
        }
    }

    fn env(user: Option<&str>, pass: Option<&str>, registry: Option<&str>) -> CredentialEnv {
        CredentialEnv {
            username: user.map(String::from),
            password: pass.map(String::from),
            registry: registry.map(String::from),
        }
    }

    #[test]
    fn registry_origins_include_scheme_and_effective_port_and_nothing_else() {
        for (value, origin) in [
            ("https://ghcr.io", "https://ghcr.io"),
            ("https://ghcr.io/", "https://ghcr.io"),
            ("https://GHCR.io:443", "https://ghcr.io"),
            ("http://localhost:5000", "http://localhost:5000"),
            ("http://127.0.0.1:80/", "http://127.0.0.1"),
            ("https://registry.example:8443", "https://registry.example:8443"),
            (" https://ghcr.io".trim(), "https://ghcr.io"),
        ] {
            assert_eq!(registry_origin(value).as_deref(), Some(origin), "{value}");
        }
        for value in [
            "ghcr.io",
            "ghcr.io:443",
            "https:ghcr.io",
            "https://ghcr.io/v2",
            "https://ghcr.io/acme/",
            "https://ghcr.io?x=1",
            "https://ghcr.io#x",
            "https://user@ghcr.io",
            "https://user:pw@ghcr.io",
            "ftp://ghcr.io",
            "file:///tmp",
            "",
        ] {
            assert_eq!(registry_origin(value), None, "{value}");
        }
    }

    #[test]
    fn credentials_are_granted_only_to_the_configured_origin() {
        let bound = env(Some("u"), Some("p"), Some("https://registry.example"));
        assert_eq!(bound.grant("https://registry.example").unwrap(), Grant::Credentials("u".into(), "p".into()));
        // A default port written out is the same origin; anything else is not.
        let explicit_port = env(Some("u"), Some("p"), Some("https://registry.example:443/"));
        assert_eq!(explicit_port.grant("https://registry.example").unwrap(), Grant::Credentials("u".into(), "p".into()));
        for other in [
            "http://registry.example",
            "https://registry.example:8443",
            "https://registry.example.attacker.test",
            "https://attacker.test",
            "https://sub.registry.example",
        ] {
            assert_eq!(bound.grant(other).unwrap(), Grant::Elsewhere("https://registry.example".into()), "{other}");
        }
    }

    #[test]
    fn missing_credentials_stay_anonymous_and_broken_ones_fail_closed() {
        for registry in [None, Some(""), Some("https://registry.example"), Some("not an origin")] {
            assert_eq!(env(None, None, registry).grant("https://registry.example").unwrap(), Grant::Anonymous, "{registry:?}");
        }
        for (case, credentials) in [
            ("unbound", env(Some("u"), Some("p"), None)),
            ("empty binding", env(Some("u"), Some("p"), Some("  "))),
            ("host only", env(Some("u"), Some("p"), Some("registry.example"))),
            ("path", env(Some("u"), Some("p"), Some("https://registry.example/v2/acme"))),
            ("userinfo", env(Some("u"), Some("p"), Some("https://u:dummy-secret@registry.example"))),
            ("no password", env(Some("u"), None, Some("https://registry.example"))),
            ("no username", env(None, Some("p"), Some("https://registry.example"))),
        ] {
            let err = credentials.grant("https://registry.example").unwrap_err();
            assert_eq!(err.code, "oci_credentials_unbound", "{case}");
            assert!(err.message.contains("sent no credentials"), "{case}: {}", err.message);
            assert!(!err.message.contains("dummy-secret"), "{case}: {}", err.message);
        }
    }

    #[test]
    fn token_realms_are_the_registry_origin_or_explicitly_approved_origins() {
        let realm = |s: &str| Url::parse(s).unwrap();
        let registry = "https://registry.example";
        assert!(trusted_realm(&realm("https://registry.example/token"), registry, "").unwrap());
        assert!(!trusted_realm(&realm("https://auth.example/token"), registry, "").unwrap());
        for approved in ["https://auth.example", " https://auth.example/ ", "https://AUTH.example:443", "https://x.example, https://auth.example"] {
            assert!(trusted_realm(&realm("https://auth.example/token"), registry, approved).unwrap(), "{approved}");
        }
        for approved in ["http://auth.example", "https://auth.example:8443", "https://auth.example.attacker.test", "https://example"] {
            assert!(!trusted_realm(&realm("https://auth.example/token"), registry, approved).unwrap(), "{approved}");
        }
        // A listed value that is not an origin is reported, never loosely matched.
        for approved in ["auth.example", "https://auth.example/token"] {
            assert_eq!(trusted_realm(&realm("https://auth.example/token"), registry, approved).unwrap_err().code, "oci_auth_untrusted", "{approved}");
        }
    }

    #[test]
    fn basic_challenges_receive_credentials_only_at_the_configured_origin() {
        let challenged = Url::parse("https://registry.example/v2/b/manifests/1").unwrap();
        let registry = "https://registry.example";
        let client = Client::default();
        client
            .authenticate_with("Basic realm=\"r\"", &challenged, registry, &env(Some("u"), Some("p"), Some(registry)))
            .unwrap();
        assert_eq!(client.token.borrow().as_ref().unwrap(), &(registry.to_string(), basic("u", "p")));

        for (credentials, code) in [
            (env(Some("u"), Some("p"), Some("https://other.example")), "oci_unauthorized"),
            (env(None, None, None), "oci_unauthorized"),
            (env(Some("u"), Some("p"), None), "oci_credentials_unbound"),
        ] {
            let client = Client::default();
            let err = client.authenticate_with("Basic realm=\"r\"", &challenged, registry, &credentials).unwrap_err();
            assert_eq!(err.code, code, "{credentials:?}");
            assert!(client.token.borrow().is_none());
        }
        // A challenge from anywhere but the request's own registry is never answered.
        let redirected = Url::parse("https://other.example/v2/b/manifests/1").unwrap();
        let client = Client::default();
        let err = client
            .authenticate_with("Basic realm=\"r\"", &redirected, registry, &env(Some("u"), Some("p"), Some("https://other.example")))
            .unwrap_err();
        assert_eq!(err.code, "oci_auth_untrusted");
        assert!(client.token.borrow().is_none());
    }

    #[test]
    fn basic_auth_encodes() {
        assert_eq!(basic("user", "pass"), "Basic dXNlcjpwYXNz");
        assert_eq!(basic("a", "b"), "Basic YTpi");
    }

    fn tar_gz(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        build(&mut tar);
        let raw = tar.into_inner().unwrap();
        let mut gz = GzBuilder::new().write(Vec::new(), Compression::best());
        std::io::Write::write_all(&mut gz, &raw).unwrap();
        gz.finish().unwrap()
    }

    fn files(sizes: &[usize]) -> Vec<u8> {
        tar_gz(|tar| {
            for (i, size) in sizes.iter().enumerate() {
                let mut header = tar::Header::new_gnu();
                header.set_size(*size as u64);
                header.set_mode(0o644);
                header.set_entry_type(tar::EntryType::Regular);
                tar.append_data(&mut header, format!("f{i}"), vec![0u8; *size].as_slice())
                    .unwrap();
            }
        })
    }

    /// Install into a fresh cache directory; return the result and what the directory holds.
    fn install_into(blob: &[u8], limits: ExtractLimits) -> (Result<()>, Vec<String>) {
        let cache = tempfile::tempdir().unwrap();
        let result = install(blob, &cache.path().join("oci-x"), limits);
        let mut names: Vec<String> = fs::read_dir(cache.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        names.sort();
        (result, names)
    }

    fn bundle_dir() -> tempfile::TempDir {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("bin")).unwrap();
        fs::write(dir.path().join("bundle.toml"), "[bundle]\nname='x'\n").unwrap();
        fs::write(dir.path().join("bin/tool"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                dir.path().join("bin/tool"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        dir
    }

    #[test]
    fn install_publishes_only_complete_trees_and_cleans_up_on_failure() {
        let source = bundle_dir();
        let blob = archive(source.path()).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let dest = cache.path().join("oci-x");
        // Residue of a crashed installer, including a directory without owner access; staging
        // only exists while the lock is held.
        let crashed = cache.path().join(".oci-x.staging-crashed");
        fs::create_dir_all(crashed.join("z")).unwrap();
        fs::write(crashed.join("z/partial"), "x").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(crashed.join("z"), fs::Permissions::from_mode(0o000)).unwrap();
        }
        let leftovers = || {
            let mut names: Vec<String> = fs::read_dir(cache.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };

        let truncated = &blob[..blob.len() / 2];
        assert_eq!(
            install(truncated, &dest, EXTRACT_LIMITS).unwrap_err().code,
            "bundle_invalid"
        );
        assert_eq!(leftovers(), [".oci-x.lock"], "failure left residue");

        install(&blob, &dest, EXTRACT_LIMITS).unwrap();
        assert_eq!(leftovers(), [".oci-x.lock", "oci-x"]);
        let hash = crate::hash::hash_dir(&dest).unwrap();
        assert_eq!(hash, crate::hash::hash_dir(source.path()).unwrap());
        assert!(is_executable(&dest.join("bin/tool")));

        // A published tree is never replaced or written into by a later installer.
        install(&files(&[10]), &dest, EXTRACT_LIMITS).unwrap();
        assert_eq!(crate::hash::hash_dir(&dest).unwrap(), hash);
        assert_eq!(leftovers(), [".oci-x.lock", "oci-x"]);
    }

    #[test]
    fn expansion_is_bounded_in_bytes_at_the_exact_limit() {
        let limits = ExtractLimits {
            bytes: 64 * 1024,
            entries: 100,
        };
        // Highly compressible: kilobytes download, the limit is on what they expand to.
        let at_limit = files(&[64 * 1024]);
        let over = files(&[64 * 1024 + 1]);
        assert!(over.len() < 1024);
        assert_eq!(install_into(&at_limit, limits).1, [".oci-x.lock", "oci-x"]);
        let (result, left) = install_into(&over, limits);
        assert_eq!(result.unwrap_err().code, "bundle_too_large");
        assert_eq!(left, [".oci-x.lock"]);

        // Aggregate across files.
        let limits = ExtractLimits {
            bytes: 1200,
            entries: 100,
        };
        assert!(install_into(&files(&[400, 400, 400]), limits).0.is_ok());
        let (result, left) = install_into(&files(&[400, 400, 401]), limits);
        assert_eq!(result.unwrap_err().code, "bundle_too_large");
        assert_eq!(left, [".oci-x.lock"]);
    }

    #[test]
    fn expansion_is_bounded_in_entries_at_the_exact_limit() {
        let limits = ExtractLimits {
            bytes: 1024,
            entries: 3,
        };
        assert!(install_into(&files(&[1, 1, 1]), limits).0.is_ok());
        let (result, left) = install_into(&files(&[1, 1, 1, 1]), limits);
        assert_eq!(result.unwrap_err().code, "bundle_too_large");
        assert_eq!(left, [".oci-x.lock"]);
        let empty_files = files(&[0; 4]);
        assert_eq!(
            install_into(&empty_files, limits).0.unwrap_err().code,
            "bundle_too_large"
        );
    }

    #[test]
    fn oversized_tar_metadata_is_bounded_before_it_is_buffered() {
        // A GNU long name is read into memory before any entry is returned.
        let blob = tar_gz(|tar| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::GNULongName);
            header.set_size(200_000);
            header.set_cksum();
            tar.append(&header, vec![b'a'; 200_000].as_slice()).unwrap();
            let mut file = tar::Header::new_gnu();
            file.set_size(0);
            file.set_entry_type(tar::EntryType::Regular);
            tar.append_data(&mut file, "f", &[][..]).unwrap();
        });
        let (result, left) = install_into(
            &blob,
            ExtractLimits {
                bytes: 1024,
                entries: 4,
            },
        );
        assert_eq!(result.unwrap_err().code, "bundle_too_large");
        assert_eq!(left, [".oci-x.lock"]);
    }

    #[test]
    fn links_devices_and_escaping_paths_are_rejected_without_residue() {
        let symlink = tar_gz(|tar| {
            let mut header = tar::Header::new_gnu();
            header.set_entry_type(tar::EntryType::Symlink);
            header.set_size(0);
            tar.append_link(&mut header, "link", "/etc/passwd").unwrap();
        });
        let escaping = tar_gz(|tar| {
            let mut header = tar::Header::new_old();
            header.as_old_mut().name[..9].copy_from_slice(b"../escape");
            header.set_size(1);
            header.set_entry_type(tar::EntryType::Regular);
            header.set_cksum();
            tar.append(&header, &b"x"[..]).unwrap();
        });
        for (blob, reason) in [
            (symlink, "unsupported layer entry type"),
            (escaping, "escapes the bundle"),
            (b"not a gzip stream".to_vec(), "cannot extract layer"),
        ] {
            let (result, left) = install_into(&blob, EXTRACT_LIMITS);
            let err = result.unwrap_err();
            assert_eq!(err.code, "bundle_invalid");
            assert!(err.message.contains(reason), "{}", err.message);
            assert_eq!(left, [".oci-x.lock"]);
        }
    }

    #[test]
    fn layers_cannot_carry_content_the_hash_would_skip() {
        let raw_name = |name: &[u8]| {
            gzip(&tar(|t| {
                let mut header = tar::Header::new_old();
                header.as_old_mut().name[..name.len()].copy_from_slice(name);
                header.set_size(1);
                header.set_entry_type(tar::EntryType::Regular);
                header.set_cksum();
                t.append(&header, &b"x"[..]).unwrap();
            }))
        };
        for (blob, reason) in [
            (gzip(&tar(|t| file_entry(t, ".git/config", b"x"))), "inside .git"),
            (gzip(&tar(|t| file_entry(t, "bin/.stack/tool", b"x"))), "inside .stack"),
            (gzip(&tar(|t| dir_entry(t, ".stack", 0o755))), "inside .stack"),
            // However a case-insensitive filesystem would spell them.
            (gzip(&tar(|t| file_entry(t, ".GIT/config", b"x"))), "inside .GIT"),
            (gzip(&tar(|t| file_entry(t, "bin/.Stack/tool", b"x"))), "inside .Stack"),
            (gzip(&tar(|t| dir_entry(t, ".sTaCk", 0o755))), "inside .sTaCk"),
            (raw_name(b"bin/\xff"), "not valid UTF-8"),
        ] {
            let (result, left) = install_into(&blob, EXTRACT_LIMITS);
            let err = result.unwrap_err();
            assert_eq!(err.code, "bundle_invalid", "{}", err.message);
            assert!(err.message.contains(reason), "{}", err.message);
            assert_eq!(left, [".oci-x.lock"]);
        }
        // Names that merely resemble them are ordinary content.
        let lookalikes = gzip(&tar(|t| {
            file_entry(t, ".gitignore", b"x");
            file_entry(t, ".GitHub/workflow", b"x");
            file_entry(t, "bin/.stackrc", b"x");
        }));
        assert!(install_into(&lookalikes, EXTRACT_LIMITS).0.is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn publishing_refuses_links_instead_of_dropping_them() {
        let source = bundle_dir();
        std::os::unix::fs::symlink("/etc/hosts", source.path().join("bin/hosts")).unwrap();
        let err = archive(source.path()).unwrap_err();
        assert_eq!(err.code, "bundle_invalid");
        assert!(err.message.contains("symbolic link"), "{}", err.message);
    }

    fn gzip(raw: &[u8]) -> Vec<u8> {
        let mut gz = GzBuilder::new().write(Vec::new(), Compression::best());
        std::io::Write::write_all(&mut gz, raw).unwrap();
        gz.finish().unwrap()
    }

    fn tar(build: impl FnOnce(&mut tar::Builder<Vec<u8>>)) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        build(&mut tar);
        tar.into_inner().unwrap()
    }

    fn file_entry(tar: &mut tar::Builder<Vec<u8>>, path: &str, data: &[u8]) {
        let mut header = tar::Header::new_gnu();
        header.set_size(data.len() as u64);
        header.set_mode(0o644);
        header.set_entry_type(tar::EntryType::Regular);
        tar.append_data(&mut header, path, data).unwrap();
    }

    /// A directory entry with `mode`, written raw so any path, including `..`, is kept.
    fn dir_entry(tar: &mut tar::Builder<Vec<u8>>, path: &str, mode: u32) {
        let mut header = tar::Header::new_old();
        header.as_old_mut().name[..path.len()].copy_from_slice(path.as_bytes());
        header.set_size(0);
        header.set_mode(mode);
        header.set_entry_type(tar::EntryType::Directory);
        header.set_cksum();
        tar.append(&header, &[][..]).unwrap();
    }

    #[test]
    fn the_gzip_trailer_is_verified_before_publication() {
        let blob = files(&[10]);
        let mut bad_crc = blob.clone();
        let at = bad_crc.len() - 8;
        bad_crc[at] ^= 0xff;
        let mut bad_length = blob.clone();
        let at = bad_length.len() - 1;
        bad_length[at] ^= 0xff;
        let mut two_members = blob.clone();
        two_members.extend(files(&[10]));
        let mut trailing = blob.clone();
        trailing.extend(b"junk");
        for (blob, reason) in [
            (blob[..blob.len() - 8].to_vec(), "cannot extract layer"),
            (blob[..blob.len() - 1].to_vec(), "cannot extract layer"),
            (bad_crc, "cannot extract layer"),
            (bad_length, "cannot extract layer"),
            (two_members, "after the gzip stream"),
            (trailing, "after the gzip stream"),
        ] {
            let (result, left) = install_into(&blob, EXTRACT_LIMITS);
            let err = result.unwrap_err();
            assert_eq!(err.code, "bundle_invalid", "{}", err.message);
            assert!(err.message.contains(reason), "{}", err.message);
            assert_eq!(left, [".oci-x.lock"]);
        }
    }

    #[test]
    fn data_after_the_tar_end_marker_is_bounded_and_must_be_padding() {
        let limits = ExtractLimits {
            bytes: 1024,
            entries: 2,
        };
        let archive = tar(|t| file_entry(t, "f", b"x"));
        let mut padded = archive.clone();
        padded.extend(vec![0u8; 8192]);
        assert!(install_into(&gzip(&padded), limits).0.is_ok());

        // Expands far beyond the stream budget after the end marker.
        let mut expanding = archive.clone();
        expanding.extend(vec![0u8; 100_000]);
        let (result, left) = install_into(&gzip(&expanding), limits);
        assert_eq!(result.unwrap_err().code, "bundle_too_large");
        assert_eq!(left, [".oci-x.lock"]);

        let mut junk = archive;
        junk.extend(b"not padding");
        let (result, left) = install_into(&gzip(&junk), limits);
        let err = result.unwrap_err();
        assert!(
            err.message.contains("after the end of the archive"),
            "{}",
            err.message
        );
        assert_eq!(left, [".oci-x.lock"]);
    }

    #[test]
    fn restrictive_directory_modes_cannot_block_cleanup_or_reuse() {
        let cache = tempfile::tempdir().unwrap();
        let dest = cache.path().join("oci-x");
        let leftovers = || {
            let mut names: Vec<String> = fs::read_dir(cache.path())
                .unwrap()
                .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
                .collect();
            names.sort();
            names
        };
        // An unreadable directory, then a path that is rejected after it was seen.
        let escaping = gzip(&tar(|t| {
            file_entry(t, "z/f", b"x");
            dir_entry(t, "z", 0o000);
            dir_entry(t, "../escape", 0o755);
        }));
        let err = install(&escaping, &dest, EXTRACT_LIMITS).unwrap_err();
        assert!(
            err.message.contains("escapes the bundle"),
            "{}",
            err.message
        );
        assert_eq!(leftovers(), [".oci-x.lock"]);

        // The same directory, then a failure while reading the gzip trailer.
        let mut late = gzip(&tar(|t| {
            file_entry(t, "z/f", b"x");
            dir_entry(t, "z", 0o000);
        }));
        let at = late.len() - 8;
        late[at] ^= 0xff;
        assert_eq!(
            install(&late, &dest, EXTRACT_LIMITS).unwrap_err().code,
            "bundle_invalid"
        );
        assert_eq!(leftovers(), [".oci-x.lock"]);

        // A published tree stays readable whatever modes its directories were archived with.
        let valid = gzip(&tar(|t| {
            file_entry(t, "z/f", b"x");
            dir_entry(t, "z", 0o000);
        }));
        install(&valid, &dest, EXTRACT_LIMITS).unwrap();
        assert_eq!(leftovers(), [".oci-x.lock", "oci-x"]);
        assert_eq!(fs::read(dest.join("z/f")).unwrap(), b"x");
        crate::hash::hash_dir(&dest).unwrap();
    }

    #[test]
    fn archive_is_deterministic_and_round_trips() {
        let dir = tempfile::tempdir().unwrap();
        fs::create_dir_all(dir.path().join("bin")).unwrap();
        fs::write(dir.path().join("bundle.toml"), "[bundle]\nname='x'\n").unwrap();
        fs::write(dir.path().join("bin/tool"), "#!/bin/sh\n").unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            fs::set_permissions(
                dir.path().join("bin/tool"),
                fs::Permissions::from_mode(0o755),
            )
            .unwrap();
        }
        let a = archive(dir.path()).unwrap();
        assert_eq!(a, archive(dir.path()).unwrap());

        let out = tempfile::tempdir().unwrap();
        tar::Archive::new(GzDecoder::new(a.as_slice()))
            .unpack(out.path())
            .unwrap();
        assert_eq!(
            crate::hash::hash_dir(out.path()).unwrap(),
            crate::hash::hash_dir(dir.path()).unwrap()
        );
    }

    /// How long a stalled lookup or fixture body waits before giving up on its own. It is only
    /// a failsafe for a broken fixture: timing assertions use the deadline under test.
    const STALL: Duration = Duration::from_secs(60);

    /// How far past its deadline a wait cut short may return on a loaded machine.
    const SCHEDULING_SLACK: Duration = Duration::from_millis(1500);

    /// Lookups that stall like an unresponsive resolver until `open` is called, or until they
    /// are dropped, so a failed assertion leaves no lookup thread parked.
    struct StalledLookups {
        open: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
        calls: Arc<AtomicUsize>,
        running: &'static AtomicUsize,
    }

    impl Drop for StalledLookups {
        fn drop(&mut self) {
            self.open();
        }
    }

    impl StalledLookups {
        fn new() -> Self {
            Self {
                open: Arc::default(),
                calls: Arc::default(),
                running: Box::leak(Box::new(AtomicUsize::new(0))),
            }
        }

        /// A resolver answering `answered` lookups with `addr` at once, then stalling.
        fn resolver(&self, answered: usize, addr: SocketAddr, max: usize) -> Resolver {
            let (open, calls) = (self.open.clone(), self.calls.clone());
            Resolver {
                lookup: Arc::new(move |_| {
                    if calls.fetch_add(1, Ordering::SeqCst) >= answered {
                        let (lock, cvar) = &*open;
                        let guard = lock.lock().unwrap_or_else(std::sync::PoisonError::into_inner);
                        drop(cvar.wait_timeout_while(guard, STALL, |open| !*open));
                    }
                    Ok(vec![addr])
                }),
                running: self.running,
                max,
            }
        }

        fn open(&self) {
            *self.open.0.lock().unwrap_or_else(std::sync::PoisonError::into_inner) = true;
            self.open.1.notify_all();
        }

        fn wait_until_finished(&self) {
            let until = std::time::Instant::now() + Duration::from_secs(30);
            while self.running.load(Ordering::SeqCst) > 0 {
                assert!(std::time::Instant::now() < until, "abandoned lookups never finished");
                std::thread::sleep(Duration::from_millis(10));
            }
        }

        /// Waits until `n` lookups have begun: an abandoned lookup's thread may start after
        /// its caller has already given up on it.
        fn wait_for_calls(&self, n: usize) {
            let until = std::time::Instant::now() + Duration::from_secs(30);
            while self.calls.load(Ordering::SeqCst) < n {
                assert!(std::time::Instant::now() < until, "{n} lookups never began");
                std::thread::sleep(Duration::from_millis(1));
            }
        }
    }

    #[test]
    fn lookups_end_in_time_and_never_outnumber_their_limit() {
        let lookups = StalledLookups::new();
        let addr: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let resolver = lookups.resolver(0, addr, 2);
        // A stalled lookup holds its caller only as long as the caller allows.
        let limit = Duration::from_millis(200);
        for _ in 0..2 {
            let start = std::time::Instant::now();
            let err = resolver.resolve_within("stalled.test:443", limit).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::TimedOut, "{err}");
            assert!(start.elapsed() < limit + SCHEDULING_SLACK, "{:?}", start.elapsed());
        }
        lookups.wait_for_calls(2);
        // Both abandoned lookups still run; a third is refused rather than add a thread. Being
        // refused waits for nothing, so it must not take anywhere near its own limit, which
        // is only long enough to tell a refusal from a lookup that began and timed out.
        let start = std::time::Instant::now();
        let err = resolver.resolve_within("stalled.test:443", Duration::from_secs(5)).unwrap_err();
        assert!(err.to_string().contains("have not finished"), "{err}");
        assert!(start.elapsed() < Duration::from_secs(1), "{:?}", start.elapsed());
        assert_eq!(lookups.calls.load(Ordering::SeqCst), 2);
        assert_eq!(lookups.running.load(Ordering::SeqCst), 2);
        // Addresses need no lookup, and an exhausted deadline starts none.
        assert_eq!(resolver.resolve_within("127.0.0.1:5000", Duration::ZERO).unwrap(), ["127.0.0.1:5000".parse().unwrap()]);
        assert_eq!(resolver.resolve_within("[::1]:5000", Duration::ZERO).unwrap(), ["[::1]:5000".parse().unwrap()]);
        assert_eq!(resolver.resolve_within("later.test:443", Duration::ZERO).unwrap_err().kind(), io::ErrorKind::TimedOut);

        // Once the resolver answers, the abandoned lookups end and free their places.
        lookups.open();
        lookups.wait_until_finished();
        assert_eq!(resolver.resolve_within("stalled.test:443", STALL).unwrap(), [addr]);
        assert_eq!(lookups.running.load(Ordering::SeqCst), 0);
    }

    /// A loopback listener for fixtures, shown as its address. Its accept loop polls a stop
    /// flag rather than waiting for a wake-up connection, and dropping it joins that loop and
    /// every connection it served (each given the flag), so no fixture outlives its test.
    ///
    /// Whatever a fixture records about its connections is complete only once its listener
    /// has been dropped: a connection is recorded by its own thread, some time after the
    /// client was answered or gave up. Stopping therefore first serves every connection
    /// already queued, so one the client had made is never lost unrecorded.
    struct Loopback {
        addr: SocketAddr,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Loopback {
        fn serve(serve: impl Fn(std::net::TcpStream, &AtomicBool) + Send + Sync + 'static) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            listener.set_nonblocking(true).unwrap();
            let addr = listener.local_addr().unwrap();
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let serve = Arc::new(serve);
            let handle = std::thread::spawn(move || {
                let mut workers = Vec::new();
                loop {
                    // Read before accepting: an empty queue ends the loop only if it was
                    // empty after the stop was asked for.
                    let stopping = stopped.load(Ordering::SeqCst);
                    match listener.accept() {
                        Ok((stream, _)) => {
                            // Bounds the join should a client connect and never finish its request.
                            let _ = stream.set_nonblocking(false);
                            let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                            let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                            let (serve, stopped) = (serve.clone(), stopped.clone());
                            workers.push(std::thread::spawn(move || serve(stream, &stopped)));
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock && !stopping => {
                            std::thread::sleep(Duration::from_millis(5));
                        }
                        Err(_) => break,
                    }
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });
            Self { addr, stop, handle: Some(handle) }
        }
    }

    impl std::fmt::Display for Loopback {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            self.addr.fmt(f)
        }
    }

    impl Drop for Loopback {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    /// A registry at `127.0.0.1:<port>`, reached as `localhost:<port>`. `<repo>/manifests/auth`
    /// is challenged by a token service at `<repo>/token` on the same origin, `/redirect` moves
    /// to `moved`, and every 200 (the `/body` case) never sends its body until the registry is
    /// dropped. Returns the registry and every request path received, which is every request
    /// made only once the registry has been dropped.
    fn registry() -> (Loopback, Arc<std::sync::Mutex<Vec<String>>>) {
        use std::io::{BufRead, BufReader, Write};
        let seen: Arc<std::sync::Mutex<Vec<String>>> = Arc::default();
        let log = seen.clone();
        let server = Loopback::serve(move |mut stream, stopped| {
            let port = stream.local_addr().unwrap().port();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let path = line.split_whitespace().nth(1).unwrap_or_default().to_string();
            let mut header = String::new();
            while reader.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
                header.clear();
            }
            log.lock().unwrap().push(path.clone());
            let (head, stall) = if let Some(repo) = path.strip_suffix("/manifests/auth") {
                (format!("401 Unauthorized\r\nWWW-Authenticate: Bearer realm=\"http://localhost:{port}{repo}/token\"\r\nContent-Length: 0"), false)
            } else if path.ends_with("/redirect") {
                ("307 Moved\r\nLocation: moved\r\nContent-Length: 0".into(), false)
            } else {
                ("200 OK\r\nContent-Length: 100".into(), true)
            };
            let _ = write!(stream, "HTTP/1.1 {head}\r\nConnection: close\r\n\r\n");
            // The body is never sent; the connection stays open well past any deadline.
            let until = std::time::Instant::now() + STALL;
            while stall && !stopped.load(Ordering::SeqCst) && std::time::Instant::now() < until {
                std::thread::sleep(Duration::from_millis(10));
            }
        });
        (server, seen)
    }

    #[test]
    fn registry_requests_end_at_the_deadline_whatever_they_wait_for() {
        let (registry, seen) = registry();
        let (addr, port) = (registry.addr, registry.addr.port());
        // Each attempt: its name, its repository, whether its phase began, and the requests it
        // makes before that phase. They are compared with the registry's log after the loop,
        // once the registry is closed: only then has every request made been logged.
        let mut attempts = Vec::new();
        // (path, lookups answered before the resolver stalls, what was cut short). The stalled
        // lookup's answer would lead to a request for `manifests/latest`, `token` and
        // `manifests/moved` in turn.
        for (path, answered, cut_short) in [
            ("latest", 0, "did not finish in time"),
            ("auth", 1, "did not finish in time"),
            ("redirect", 1, "did not finish in time"),
            ("body", 1, "timeout: global"),
        ] {
            // The deadline must pass inside the phase under test. Whether a slow scheduler
            // spent it before that phase began is told by the phase's entry (its stalled lookup
            // began, or the response head arrived), never by the clock, and only that case is
            // retried, with a longer deadline. Every attempt, retried or not, must still end
            // within its own deadline plus scheduling slack.
            let mut deadline = Duration::from_millis(300);
            for attempt in 0.. {
                let lookups = StalledLookups::new();
                let client = Client::with_resolver(lookups.resolver(answered, addr, MAX_LOOKUPS))
                    .with_credentials(env(None, None, None));
                // Each attempt names its own repository, and its token service lives under
                // it, so every request is told apart by attempt.
                let repo = format!("/v2/{path}-{attempt}/");
                let url = format!("http://localhost:{port}{repo}manifests/{path}");
                let start = std::time::Instant::now();
                let (headed, result) = {
                    let _deadline = crate::process::deadline_scope(Some(start + deadline));
                    match client.send("GET", &url, None, None) {
                        Ok(resp) => (true, Client::read_limited(resp)),
                        Err(err) => (false, Err(err)),
                    }
                };
                let took = start.elapsed();
                assert!(took < deadline + SCHEDULING_SLACK, "{path}: took {took:?} for a {deadline:?} deadline: {result:?}");

                // The stalled lookup now answers, late. Phase entry is counted once every
                // lookup thread has run, however late it started: a thread only starts for a
                // caller with time left.
                lookups.open();
                lookups.wait_until_finished();
                let entered = headed || lookups.calls.load(Ordering::SeqCst) > answered;
                let before: Vec<String> = (answered > 0).then(|| format!("{repo}manifests/{path}")).into_iter().collect();
                attempts.push((format!("{path}-{attempt}"), repo, entered, before));

                if !entered {
                    assert!(deadline < Duration::from_secs(10), "{path}: phase never began: {result:?}");
                    deadline *= 2;
                    continue;
                }
                let err = result.unwrap_err();
                assert!(err.message.contains(cut_short), "{path}: {err:?}");
                assert_eq!(lookups.calls.load(Ordering::SeqCst), answered + usize::from(path != "body"), "{path}");
                break;
            }
        }
        // A lookup answering late makes no request with what it found, then or later: every
        // attempt, retried ones included, made the requests before its phase and no other.
        // Closing the registry first serves every connection made and joins every thread
        // that logs one, so no request already made is still to be logged.
        drop(registry);
        let all = seen.lock().unwrap().clone();
        for (name, repo, entered, before) in &attempts {
            let made: Vec<String> = all.iter().filter(|p| p.starts_with(repo.as_str())).cloned().collect();
            assert!(before.starts_with(&made), "{name}: a late lookup made a request: {made:?}");
            assert!(!entered || made == *before, "{name}: its phase began without {before:?}: {made:?}");
        }
        assert!(all.iter().all(|p| attempts.iter().any(|a| p.starts_with(a.1.as_str()))), "a request for no attempt: {all:?}");
    }

    type RequestLog = Arc<std::sync::Mutex<Vec<(String, String)>>>;

    /// Minimal loopback HTTP server for status-handling tests: returns `(server, requests)`.
    fn status_server(
        handler: impl Fn(SocketAddr, &str, &str) -> (u16, Vec<(String, String)>, Vec<u8>)
            + Send
            + Sync
            + 'static,
    ) -> (Loopback, RequestLog) {
        use std::io::{BufRead, BufReader, Write};
        let seen: RequestLog = Arc::default();
        let log = seen.clone();
        let server = Loopback::serve(move |mut stream, _| {
            let addr = stream.local_addr().unwrap();
            let mut reader = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                return;
            }
            let mut parts = line.split_whitespace();
            let method = parts.next().unwrap_or_default().to_string();
            let path = parts.next().unwrap_or_default().to_string();
            let mut content_length = 0usize;
            let mut header = String::new();
            while reader.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
                if let Some((k, v)) = header.split_once(':') {
                    if k.eq_ignore_ascii_case("content-length") {
                        content_length = v.trim().parse().unwrap_or(0);
                    }
                }
                header.clear();
            }
            if content_length > 0 {
                let mut discard = vec![0u8; content_length];
                let _ = reader.read_exact(&mut discard);
            }
            log.lock().unwrap().push((method.clone(), path.clone()));
            let (status, headers, body) = handler(addr, &method, &path);
            let mut head = format!(
                "HTTP/1.1 {status} Fixture\r\nConnection: close\r\nContent-Length: {}\r\n",
                body.len()
            );
            for (k, v) in headers {
                head.push_str(&format!("{k}: {v}\r\n"));
            }
            head.push_str("\r\n");
            let _ = stream.write_all(head.as_bytes());
            if method != "HEAD" {
                let _ = stream.write_all(&body);
            }
        });
        (server, seen)
    }

    #[test]
    fn non_success_status_codes_including_above_599_fail_all_registry_paths() {
        // 1. Manifest GET returning 600 (and 304) must fail with oci_failed, not produce a digest.
        for status in [600u16, 304] {
            let (addr, _) = status_server(move |_, _, _| (status, Vec::new(), b"bad status".to_vec()));
            let r = Reference::parse(&format!("{addr}/bundle:1")).unwrap();
            let err = Client::default().resolve(&r).unwrap_err();
            assert_eq!(err.code, "oci_failed", "status {status}: {err:?}");
            assert!(err.message.contains(&format!("HTTP {status}")), "status {status}: {}", err.message);
        }

        // Normal 403, 404 and 500 mappings stay intact.
        for (status, expected_code) in [(403u16, "oci_unauthorized"), (404, "oci_not_found"), (500, "oci_failed")] {
            let (addr, _) = status_server(move |_, _, _| (status, Vec::new(), b"reply".to_vec()));
            let r = Reference::parse(&format!("{addr}/bundle:1")).unwrap();
            let err = Client::default().resolve(&r).unwrap_err();
            assert_eq!(err.code, expected_code, "status {status}: {err:?}");
            assert!(err.message.contains(&format!("HTTP {status}")), "status {status}: {}", err.message);
            if status == 403 {
                assert!(err.hint.is_some(), "403 should keep its credential hint");
            }
        }

        // 2. Blob GET returning 600 must fail with oci_failed before digest verification.
        let blob_bytes = files(&[4]);
        let layer_digest = format!("sha256:{}", sha256_hex(&blob_bytes));
        let manifest = serde_json::to_vec(&json!({
            "schemaVersion": 2,
            "mediaType": MANIFEST_TYPE,
            "layers": [{ "mediaType": LAYER_TYPE, "digest": layer_digest, "size": blob_bytes.len() }],
        }))
        .unwrap();
        let manifest_digest = format!("sha256:{}", sha256_hex(&manifest));
        let manifest_body = manifest.clone();
        let (addr, _) = status_server(move |_, _, path| {
            if path.contains("/manifests/") {
                (200, Vec::new(), manifest_body.clone())
            } else {
                (600, Vec::new(), b"blob error".to_vec())
            }
        });
        let r = Reference::parse(&format!("{addr}/bundle@{manifest_digest}")).unwrap();
        let dest = tempfile::tempdir().unwrap();
        let err = Client::default()
            .pull(&r, &manifest_digest, &dest.path().join("oci-x"))
            .unwrap_err();
        assert_eq!(err.code, "oci_failed", "{err:?}");
        assert!(err.message.contains("HTTP 600"), "{}", err.message);

        // 3. Blob HEAD returning 600 must not mark the blob present; manifest PUT returning 600
        // must fail publish instead of reporting success.
        let (server, seen) = status_server(move |_, method, path| match (method, path) {
            ("HEAD", p) if p.contains("/blobs/") => (600, Vec::new(), Vec::new()),
            ("POST", p) if p.contains("/blobs/uploads/") => (
                202,
                vec![("Location".into(), "/v2/bundle/blobs/uploads/1".into())],
                Vec::new(),
            ),
            ("PUT", p) if p.contains("/blobs/uploads/") => (201, Vec::new(), Vec::new()),
            ("PUT", p) if p.contains("/manifests/") => (600, Vec::new(), b"manifest rejected".to_vec()),
            _ => (404, Vec::new(), Vec::new()),
        });
        let dir = bundle_dir();
        let r = Reference::parse(&format!("{server}/bundle:1")).unwrap();
        let err = Client::default().push(dir.path(), &r, "x", None, true).unwrap_err();
        assert_eq!(err.code, "oci_failed", "{err:?}");
        assert!(err.message.contains("HTTP 600"), "{}", err.message);
        // The log is read once the server is closed, when every request made is in it.
        drop(server);
        let requests = seen.lock().unwrap().clone();
        assert!(
            requests.iter().any(|(m, p)| m == "POST" && p.contains("/blobs/uploads/")),
            "HEAD 600 wrongly treated blob as already present: {requests:?}"
        );
        assert!(
            requests.iter().any(|(m, p)| m == "PUT" && p.contains("/manifests/")),
            "expected manifest PUT to be attempted: {requests:?}"
        );

        // 4. Token reply returning 600 must map through auth_err (oci_failed, HTTP 600,
        // without echoing realm path, query or reply), while 302 still reports redirect.
        let (addr, _) = status_server(move |addr, _, path| {
            if path.starts_with("/secret-token-path") {
                (600, Vec::new(), b"secret-token-body".to_vec())
            } else {
                (
                    401,
                    vec![(
                        "WWW-Authenticate".into(),
                        format!("Bearer realm=\"http://{addr}/secret-token-path?scope=secret-scope\""),
                    )],
                    Vec::new(),
                )
            }
        });
        let r = Reference::parse(&format!("{addr}/bundle:1")).unwrap();
        let err = Client::default()
            .with_credentials(env(None, None, None))
            .resolve(&r)
            .unwrap_err();
        assert_eq!(err.code, "oci_failed", "{err:?}");
        assert!(err.message.contains("HTTP 600"), "{}", err.message);
        for hidden in ["secret-token-path", "secret-scope", "secret-token-body"] {
            assert!(!err.message.contains(hidden), "{hidden}: {}", err.message);
        }

        let (addr, _) = status_server(move |addr, _, path| {
            if path.starts_with("/token") {
                (302, vec![("Location".into(), "/elsewhere".into())], Vec::new())
            } else {
                (
                    401,
                    vec![(
                        "WWW-Authenticate".into(),
                        format!("Bearer realm=\"http://{addr}/token\""),
                    )],
                    Vec::new(),
                )
            }
        });
        let r = Reference::parse(&format!("{addr}/bundle:1")).unwrap();
        let err = Client::default()
            .with_credentials(env(None, None, None))
            .resolve(&r)
            .unwrap_err();
        assert_eq!(err.code, "oci_auth_untrusted", "{err:?}");
    }

    #[test]
    fn expired_budget_after_dns_starts_no_tcp_connect() {
        use ureq::unversioned::resolver::Resolver as UreqResolver;

        let listeners = [
            std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
            std::net::TcpListener::bind("127.0.0.1:0").unwrap(),
        ];
        for listener in &listeners {
            listener.set_nonblocking(true).unwrap();
        }
        let addrs: Vec<SocketAddr> = listeners
            .iter()
            .map(|listener| listener.local_addr().unwrap())
            .collect();
        let uri: Uri = format!("http://localhost:{}/v2/x/manifests/1", addrs[0].port())
            .parse()
            .unwrap();
        let config = ureq::Agent::config_builder().proxy(None).build();
        let resolver = DefaultResolver::default();
        let connector = bounded_connector();

        // Exercise the production `bounded_connector()` (wrapping real `TcpConnector`) with an
        // injected clock and resolved loopback listeners so the test has zero wall-clock or
        // scheduler dependence: both zero initial budgets and budgets spent between resolution
        // and connector entry must return the original timeout reason and open zero sockets.
        for (label, budget, elapsed, reason) in [
            ("zero global budget", Duration::ZERO, Duration::ZERO, ureq::Timeout::Global),
            ("zero connect budget", Duration::ZERO, Duration::ZERO, ureq::Timeout::Connect),
            (
                "global budget elapsed at connector entry",
                Duration::from_millis(500),
                Duration::from_millis(500),
                ureq::Timeout::Global,
            ),
            (
                "connect budget overrun after resolution",
                Duration::from_millis(500),
                Duration::from_millis(520),
                ureq::Timeout::Connect,
            ),
        ] {
            let start = UreqInstant::now();
            let current = start + UreqDuration::from(elapsed);
            let mut resolved = resolver.empty();
            for addr in &addrs {
                resolved.push(*addr);
            }
            let details = ConnectionDetails {
                uri: &uri,
                addrs: resolved,
                config: &config,
                request_level: false,
                resolver: &resolver,
                now: start,
                timeout: NextTimeout {
                    after: budget.into(),
                    reason,
                    ..NextTimeout::default()
                },
                current_time: Arc::new(move || current),
                run_connector: Arc::new(|_| Err(ureq::Error::ConnectionFailed)),
                register_shutdown: Arc::new(|_| Ok(())),
            };
            let res = connector.connect(&details, None);
            assert!(
                matches!(res, Err(ureq::Error::Timeout(actual)) if actual == reason),
                "{label}: expected Timeout({reason:?}), got {res:?}"
            );
            for (idx, listener) in listeners.iter().enumerate() {
                let accepted = match listener.accept() {
                    Ok(_) => true,
                    Err(e) if e.kind() == io::ErrorKind::WouldBlock => false,
                    Err(e) => panic!("{label}: accept on listener {idx}: {e}"),
                };
                assert!(
                    !accepted,
                    "{label}: TCP connector started a connection on listener {idx} after budget expired"
                );
            }
        }
    }

    #[derive(Debug)]
    struct RecordingConnector {
        clock: Arc<std::sync::Mutex<UreqInstant>>,
        attempts: Arc<std::sync::Mutex<Vec<(SocketAddr, UreqDuration)>>>,
        outcomes: std::sync::Mutex<
            std::collections::VecDeque<(Duration, std::result::Result<(), ureq::Error>)>,
        >,
    }

    impl Connector<()> for RecordingConnector {
        type Out = ();

        fn connect(
            &self,
            details: &ConnectionDetails,
            _chained: Option<()>,
        ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
            assert_eq!(details.addrs.len(), 1, "each attempt tries one address");
            self.attempts
                .lock()
                .unwrap()
                .push((details.addrs[0], details.timeout.after));
            let (advance, outcome) = self.outcomes.lock().unwrap().pop_front().unwrap();
            let mut now = self.clock.lock().unwrap();
            *now = *now + UreqDuration::from(advance);
            drop(now);
            outcome.map(|()| Some(()))
        }
    }

    #[test]
    fn bounded_tcp_connector_rejects_exhausted_budgets_and_caps_each_address_by_remaining_time() {
        use std::collections::VecDeque;
        use ureq::unversioned::resolver::Resolver as UreqResolver;

        let run_script = |addrs: &[SocketAddr],
                          budget: Duration,
                          pre_elapsed: Duration,
                          outcomes: Vec<(Duration, std::result::Result<(), ureq::Error>)>| {
            let start = UreqInstant::now();
            let clock = Arc::new(std::sync::Mutex::new(start + UreqDuration::from(pre_elapsed)));
            let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
            let connector = BoundedTcpConnector::new(RecordingConnector {
                clock: clock.clone(),
                attempts: attempts.clone(),
                outcomes: std::sync::Mutex::new(VecDeque::from(outcomes)),
            });
            let resolver = DefaultResolver::default();
            let mut resolved = resolver.empty();
            for addr in addrs {
                resolved.push(*addr);
            }
            let uri: Uri = "http://registry.example/v2/x/manifests/1".parse().unwrap();
            let config = ureq::Agent::config_builder().build();
            let current_time = {
                let clock = clock.clone();
                Arc::new(move || *clock.lock().unwrap())
            };
            let details = ConnectionDetails {
                uri: &uri,
                addrs: resolved,
                config: &config,
                request_level: false,
                resolver: &resolver,
                now: start,
                timeout: NextTimeout {
                    after: budget.into(),
                    reason: ureq::Timeout::Global,
                    ..NextTimeout::default()
                },
                current_time,
                run_connector: Arc::new(|_| Err(ureq::Error::ConnectionFailed)),
                register_shutdown: Arc::new(|_| Ok(())),
            };
            let result = connector.connect(&details, None::<()>);
            let seen = attempts.lock().unwrap().clone();
            (result, seen)
        };

        let a1: SocketAddr = "127.0.0.1:10001".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:10002".parse().unwrap();
        let a3: SocketAddr = "127.0.0.1:10003".parse().unwrap();

        // 1. Zero budget is rejected before any connect attempt starts.
        let (res, seen) = run_script(&[a1, a2], Duration::ZERO, Duration::ZERO, vec![]);
        assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
        assert!(seen.is_empty(), "zero budget started attempts: {seen:?}");

        // 2. Budget already elapsed between details.now and connect() starts no attempt.
        let (res, seen) = run_script(
            &[a1, a2],
            Duration::from_millis(100),
            Duration::from_millis(100),
            vec![],
        );
        assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
        assert!(seen.is_empty(), "elapsed budget started attempts: {seen:?}");

        // 3. Multi-address timeouts cap the next attempt by remaining time and stop once spent.
        let (res, seen) = run_script(
            &[a1, a2, a3],
            Duration::from_millis(500),
            Duration::ZERO,
            vec![
                (Duration::from_millis(450), Err(ureq::Error::Timeout(ureq::Timeout::Connect))),
                (Duration::from_millis(50), Err(ureq::Error::Timeout(ureq::Timeout::Connect))),
            ],
        );
        assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
        assert_eq!(seen.len(), 2, "third address must not be tried after budget spent: {seen:?}");
        assert_eq!(seen[0].0, a1);
        assert_eq!(seen[1].0, a2);
        assert!(*seen[0].1 <= Duration::from_millis(500), "{:?}", seen[0].1);
        assert!(*seen[1].1 <= Duration::from_millis(50), "attempt 2 exceeded remaining 50ms: {:?}", seen[1].1);

        // 4. An address-specific error after budget exhaustion stops instead of trying next addr.
        let (res, seen) = run_script(
            &[a1, a2],
            Duration::from_millis(100),
            Duration::ZERO,
            vec![(
                Duration::from_millis(100),
                Err(ureq::Error::Io(io::Error::from(io::ErrorKind::ConnectionRefused))),
            )],
        );
        assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
        assert_eq!(seen.len(), 1, "second address must not run after budget spent: {seen:?}");

        // 5. With budget left after ConnectionRefused, the next address gets the remaining time.
        let (res, seen) = run_script(
            &[a1, a2],
            Duration::from_millis(100),
            Duration::ZERO,
            vec![
                (
                    Duration::from_millis(20),
                    Err(ureq::Error::Io(io::Error::from(io::ErrorKind::ConnectionRefused))),
                ),
                (Duration::from_millis(5), Ok(())),
            ],
        );
        assert!(res.is_ok(), "{res:?}");
        assert_eq!(seen.len(), 2);
        assert_eq!(seen[1], (a2, UreqDuration::from_millis(80)));
    }

    /// Inner connector modeling locked ureq 3.5.2's single-address `TcpConnector::try_connect_with`
    /// socket timeout policy: zero becomes 1 s (`not_zero`), and any positive cap is truncated to
    /// whole milliseconds and clamped up to `MIN_PER_ADDRESS_TIMEOUT` (10 ms).
    #[derive(Debug)]
    struct CappedConnector {
        clock: Arc<std::sync::Mutex<UreqInstant>>,
        attempts: Arc<std::sync::Mutex<Vec<(SocketAddr, UreqDuration)>>>,
        outcomes: std::sync::Mutex<
            std::collections::VecDeque<(Duration, std::result::Result<(), ureq::Error>)>,
        >,
    }

    impl Connector<()> for CappedConnector {
        type Out = ();

        fn connect(
            &self,
            details: &ConnectionDetails,
            _chained: Option<()>,
        ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
            assert_eq!(details.addrs.len(), 1, "each attempt tries one address");
            self.attempts
                .lock()
                .unwrap()
                .push((details.addrs[0], details.timeout.after));
            let (needed, outcome) = self.outcomes.lock().unwrap().pop_front().unwrap();
            let mut now = self.clock.lock().unwrap();
            if let UreqDuration::Exact(cap) = details.timeout.after {
                let effective = if cap.is_zero() {
                    Duration::from_secs(1)
                } else {
                    Duration::from_millis((cap.as_secs_f64() * 1000.0) as u64)
                        .max(Duration::from_millis(10))
                };
                if needed > effective {
                    *now = *now + UreqDuration::from(effective);
                    return Err(ureq::Error::Timeout(ureq::Timeout::Connect));
                }
            }
            *now = *now + UreqDuration::from(needed);
            drop(now);
            outcome.map(|()| Some(()))
        }
    }

    #[test]
    fn bounded_tcp_connector_preserves_address_fallback_shares_within_budget() {
        use std::collections::VecDeque;
        use ureq::unversioned::resolver::Resolver as UreqResolver;

        let run = |addrs: &[SocketAddr],
                   budget: Duration,
                   outcomes: Vec<(Duration, std::result::Result<(), ureq::Error>)>| {
            let start = UreqInstant::now();
            let clock = Arc::new(std::sync::Mutex::new(start));
            let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
            let connector = BoundedTcpConnector::new(CappedConnector {
                clock: clock.clone(),
                attempts: attempts.clone(),
                outcomes: std::sync::Mutex::new(VecDeque::from(outcomes)),
            });
            let resolver = DefaultResolver::default();
            let mut resolved = resolver.empty();
            for addr in addrs {
                resolved.push(*addr);
            }
            let uri: Uri = "http://registry.example/v2/x/manifests/1".parse().unwrap();
            let config = ureq::Agent::config_builder().build();
            let current_time = {
                let clock = clock.clone();
                Arc::new(move || *clock.lock().unwrap())
            };
            let details = ConnectionDetails {
                uri: &uri,
                addrs: resolved,
                config: &config,
                request_level: false,
                resolver: &resolver,
                now: start,
                timeout: NextTimeout {
                    after: budget.into(),
                    reason: ureq::Timeout::Global,
                    ..NextTimeout::default()
                },
                current_time,
                run_connector: Arc::new(|_| Err(ureq::Error::ConnectionFailed)),
                register_shutdown: Arc::new(|_| Ok(())),
            };
            let result = connector.connect(&details, None::<()>);
            let seen = attempts.lock().unwrap().clone();
            let elapsed = match (*clock.lock().unwrap(), start) {
                (UreqInstant::Exact(end), UreqInstant::Exact(begin)) => {
                    end.saturating_duration_since(begin)
                }
                _ => Duration::ZERO,
            };
            (result, seen, elapsed)
        };

        let a1: SocketAddr = "127.0.0.1:10101".parse().unwrap();
        let a2: SocketAddr = "127.0.0.1:10102".parse().unwrap();
        let a3: SocketAddr = "127.0.0.1:10103".parse().unwrap();
        let a4: SocketAddr = "127.0.0.1:10104".parse().unwrap();
        let a5: SocketAddr = "127.0.0.1:10105".parse().unwrap();
        let refused = || Err(ureq::Error::Io(io::Error::from(io::ErrorKind::ConnectionRefused)));

        // 0. A single address still receives the full remaining budget.
        let (res, seen, elapsed) = run(
            &[a1],
            Duration::from_millis(100),
            vec![(Duration::from_millis(95), Ok(()))],
        );
        assert!(res.is_ok(), "single address should get full budget: {res:?}, seen={seen:?}");
        assert_eq!(seen, vec![(a1, UreqDuration::from_millis(100))]);
        assert_eq!(elapsed, Duration::from_millis(95));

        // 1. After an address-specific refusal at 30 ms of a 100 ms budget across 3 addresses,
        // the second address retains enough of its nominal share (>= 50 ms) to connect at 80 ms
        // while still reserving a usable slice for the third address.
        let (res, seen, elapsed) = run(
            &[a1, a2, a3],
            Duration::from_millis(100),
            vec![
                (Duration::from_millis(30), refused()),
                (Duration::from_millis(50), Ok(())),
                (Duration::ZERO, refused()),
            ],
        );
        assert!(res.is_ok(), "second viable address should connect: {res:?}, seen={seen:?}");
        assert_eq!(seen.len(), 2, "third address should not be tried after second connects: {seen:?}");
        assert_eq!(seen[1].0, a2);
        assert!(*seen[1].1 >= Duration::from_millis(50), "a2 cap too small: {:?}", seen[1].1);
        assert!(*seen[1].1 <= Duration::from_millis(60), "a2 must leave a reserve for a3: {:?}", seen[1].1);
        assert_eq!(elapsed, Duration::from_millis(80));

        // 2. When the first address times out at its share (~57 ms), the second still gets its
        // halved nominal share (~28.5 ms) and connects if viable within remaining budget.
        let (res, seen, elapsed) = run(
            &[a1, a2, a3],
            Duration::from_millis(100),
            vec![
                (Duration::from_millis(200), Ok(())),
                (Duration::from_millis(25), Ok(())),
                (Duration::ZERO, refused()),
            ],
        );
        assert!(res.is_ok(), "fallback after timeout should connect: {res:?}, seen={seen:?}");
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(seen[1].0, a2);
        assert!(elapsed <= Duration::from_millis(100), "overran budget: {elapsed:?}");

        // 3. A non-final address cannot consume the entire remaining budget and starve a viable
        // third address: after a 50 ms refusal, a2 (needing 55 ms) is capped to leave >= 10 ms
        // (ureq's socket floor) for a3, which connects within the 100 ms budget.
        let (res, seen, elapsed) = run(
            &[a1, a2, a3],
            Duration::from_millis(100),
            vec![
                (Duration::from_millis(50), refused()),
                (Duration::from_millis(55), Ok(())),
                (Duration::from_millis(5), Ok(())),
            ],
        );
        assert!(res.is_ok(), "third viable address should connect: {res:?}, seen={seen:?}");
        assert_eq!(seen.len(), 3, "all three addresses should be tried: {seen:?}");
        assert_eq!(seen[2].0, a3);
        assert!(*seen[1].1 <= Duration::from_millis(40), "a2 starved a3: {:?}", seen[1].1);
        assert!(*seen[2].1 >= Duration::from_millis(10), "a3 reserve below ureq 10 ms floor: {:?}", seen[2].1);
        assert!(elapsed <= Duration::from_millis(100), "overran budget: {elapsed:?}");

        // 4. If all three addresses fail/stall, the third is still attempted and the overall
        // 100 ms deadline is not exceeded.
        let (res, seen, elapsed) = run(
            &[a1, a2, a3],
            Duration::from_millis(100),
            vec![
                (Duration::from_millis(50), refused()),
                (Duration::from_millis(55), Ok(())),
                (Duration::from_millis(20), Ok(())),
            ],
        );
        assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
        assert_eq!(seen.len(), 3, "third address should have been tried before timing out: {seen:?}");
        assert_eq!(elapsed, Duration::from_millis(100));

        // 5. Production-scale multi-address fallback (4 addresses, 30 s budget): after a slow
        // refusal and two stalled addresses, the fourth still gets a meaningful share and connects.
        let (res, seen, elapsed) = run(
            &[a1, a2, a3, a4],
            Duration::from_secs(30),
            vec![
                (Duration::from_secs(15), refused()),
                (Duration::from_secs(30), Ok(())),
                (Duration::from_secs(30), Ok(())),
                (Duration::from_millis(500), Ok(())),
            ],
        );
        assert!(res.is_ok(), "fourth viable address should connect: {res:?}, seen={seen:?}");
        assert_eq!(seen.len(), 4, "{seen:?}");
        assert_eq!(seen[3].0, a4);
        assert!(*seen[3].1 >= Duration::from_millis(500), "a4 reserve too small: {:?}", seen[3].1);
        assert!(elapsed <= Duration::from_secs(30), "overran 30 s budget: {elapsed:?}");

        // 5b. The same four addresses where a1 refuses at 15 s, within its 16 s cap: nothing
        // overran, so the original split stands (16 / 9 / 4 / 2 s) and a4, needing 1.5 s,
        // connects at 29.5 s. Compressing the reserve in proportion to what was left gave a4
        // 819 ms and timed it out.
        let (res, seen, elapsed) = run(
            &[a1, a2, a3, a4],
            Duration::from_secs(30),
            vec![
                (Duration::from_secs(15), refused()),
                (Duration::from_secs(30), Ok(())),
                (Duration::from_secs(30), Ok(())),
                (Duration::from_millis(1500), Ok(())),
            ],
        );
        assert!(res.is_ok(), "fourth viable address should connect: {res:?}, seen={seen:?}");
        assert_eq!(seen.len(), 4, "{seen:?}");
        assert_eq!(seen[3], (a4, UreqDuration::from_secs(2)), "{seen:?}");
        assert_eq!(elapsed, Duration::from_millis(29_500));

        // 6. Five addresses with 100 ms budget: even when a1 refuses at 30 ms and a2..a4 stall,
        // reserving at least ureq's 10 ms floor per remaining address lets a5 connect in 5 ms.
        let (res, seen, elapsed) = run(
            &[a1, a2, a3, a4, a5],
            Duration::from_millis(100),
            vec![
                (Duration::from_millis(30), refused()),
                (Duration::from_millis(100), Ok(())),
                (Duration::from_millis(100), Ok(())),
                (Duration::from_millis(100), Ok(())),
                (Duration::from_millis(5), Ok(())),
            ],
        );
        assert!(res.is_ok(), "fifth viable address should connect: {res:?}, seen={seen:?}");
        assert_eq!(seen.len(), 5, "{seen:?}");
        for (addr, cap) in &seen[1..] {
            assert!(**cap >= Duration::from_millis(10), "{addr} cap below 10 ms floor: {cap:?}");
        }
        assert!(elapsed <= Duration::from_millis(100), "overran budget: {elapsed:?}");

        // 7. Full ureq resolver capacity (16 addresses) with a 100 ms budget where every attempt
        // stalls: ureq's 10 ms socket floor funds at most 10 stalled attempts, so the allocator
        // gives each of the first 10 addresses 10 ms, exhausts the 100 ms budget, and stops
        // without trying the remaining 6 unfunded addresses.
        let sixteen: Vec<SocketAddr> = (0..16u16)
            .map(|i| SocketAddr::from(([127, 0, 0, 1], 10200 + i)))
            .collect();
        let stalled_16 = || {
            let mut outcomes: Vec<_> = (0..15)
                .map(|_| (Duration::from_millis(100), Ok(())))
                .collect();
            outcomes.push((Duration::from_millis(1), Ok(())));
            outcomes
        };
        let (res, seen, elapsed) = run(&sixteen, Duration::from_millis(100), stalled_16());
        assert!(
            matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))),
            "100 ms funds at most 10 stalled 10 ms attempts: {res:?}, seen={seen:?}"
        );
        assert_eq!(seen.len(), 10, "expected exactly 10 funded stalled attempts: {seen:?}");
        for (addr, cap) in &seen {
            assert_eq!(*cap, UreqDuration::from_millis(10), "{addr} cap should match 10 ms floor");
        }
        assert_eq!(elapsed, Duration::from_millis(100));

        // 8. When earlier addresses fail fast (0 ms refusal) within 100 ms, they do not consume
        // funded 10 ms slots, so all 16 addresses are tried and the 16th connects within 100 ms.
        let mut fast_then_stalled: Vec<_> = (0..6).map(|_| (Duration::ZERO, refused())).collect();
        fast_then_stalled.extend((0..9).map(|_| (Duration::from_millis(100), Ok(()))));
        fast_then_stalled.push((Duration::from_millis(1), Ok(())));
        let (res, seen, elapsed) = run(&sixteen, Duration::from_millis(100), fast_then_stalled);
        assert!(res.is_ok(), "fast refusals should leave slots to reach 16th address: {res:?}, seen={seen:?}");
        assert_eq!(seen.len(), 16, "all 16 addresses should be tried: {seen:?}");
        assert_eq!(seen[15].0, sixteen[15]);
        assert_eq!(elapsed, Duration::from_millis(91));

        // 9. With a 200 ms budget that funds 16 effective 10 ms socket attempts, all 16 addresses
        // are tried, every passed cap is >= 10 ms (never fictional sub-10 ms caps), and the 16th
        // connects at 191 ms within the 200 ms budget.
        let (res, seen, elapsed) = run(&sixteen, Duration::from_millis(200), stalled_16());
        assert!(res.is_ok(), "16th viable address should connect within 200 ms: {res:?}, seen={seen:?}");
        assert_eq!(seen.len(), 16, "all 16 addresses should be tried: {seen:?}");
        assert_eq!(seen[15].0, sixteen[15]);
        for (addr, cap) in &seen {
            assert!(**cap >= Duration::from_millis(10), "{addr} cap below 10 ms floor: {cap:?}");
        }
        assert_eq!(elapsed, Duration::from_millis(191));

        // 10. With two stalled addresses and 15 ms overall, only one stalled 10 ms attempt fits
        // (`fundable_after == 0`), so a1 gets the full 15 ms and exhausts the deadline cleanly at
        // 15 ms without starting an unfunded second stalled attempt.
        let (res, seen, elapsed) = run(
            &[a1, a2],
            Duration::from_millis(15),
            vec![
                (Duration::from_millis(50), Ok(())),
                (Duration::from_millis(50), Ok(())),
            ],
        );
        assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
        assert_eq!(seen, vec![(a1, UreqDuration::from_millis(15))]);
        assert_eq!(elapsed, Duration::from_millis(15));

        // 11. Documented sub-10 ms positive-remainder tradeoff: after a1 refuses at 10 ms of a
        // 15 ms budget leaving 5 ms, a2 is still attempted with that 5 ms remainder so a fast peer
        // connects within the 15 ms budget; if a2 stalls, ureq's 10 ms floor extends that final
        // socket wait to 20 ms before remaining_timeout returns Timeout(Global).
        let (res, seen, elapsed) = run(
            &[a1, a2],
            Duration::from_millis(15),
            vec![
                (Duration::from_millis(10), refused()),
                (Duration::from_millis(3), Ok(())),
            ],
        );
        assert!(res.is_ok(), "fast peer within sub-10 ms remainder should connect: {res:?}");
        assert_eq!(seen[1], (a2, UreqDuration::from_millis(5)));
        assert_eq!(elapsed, Duration::from_millis(13));

        let (res, seen, elapsed) = run(
            &[a1, a2],
            Duration::from_millis(15),
            vec![
                (Duration::from_millis(10), refused()),
                (Duration::from_millis(20), Ok(())),
            ],
        );
        assert!(matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))), "{res:?}");
        assert_eq!(seen[1], (a2, UreqDuration::from_millis(5)));
        assert_eq!(elapsed, Duration::from_millis(20));
    }

    /// Inner connector for [`overrun_then_stall`]: the first attempt takes `first` whatever cap it
    /// was given (a refusal or timeout that comes back late), and every later attempt behaves as
    /// ureq 3.5.2's socket connect does (cap converted to whole milliseconds as
    /// `(secs * 1000.0) as u64`, at least 10 ms), connecting if it needs no more than that and
    /// timing out at it otherwise.
    #[derive(Debug)]
    struct OverrunConnector {
        clock: Arc<std::sync::Mutex<UreqInstant>>,
        start: UreqInstant,
        /// (cap passed, time elapsed when the attempt started)
        attempts: Arc<std::sync::Mutex<Vec<(Duration, Duration)>>>,
        first: std::sync::Mutex<Option<(Duration, std::result::Result<(), ureq::Error>)>>,
        needs: std::sync::Mutex<std::collections::VecDeque<Duration>>,
    }

    fn since(start: UreqInstant, now: UreqInstant) -> Duration {
        match (now, start) {
            (UreqInstant::Exact(end), UreqInstant::Exact(begin)) => end.saturating_duration_since(begin),
            _ => Duration::ZERO,
        }
    }

    impl Connector<()> for OverrunConnector {
        type Out = ();

        fn connect(
            &self,
            details: &ConnectionDetails,
            _chained: Option<()>,
        ) -> std::result::Result<Option<Self::Out>, ureq::Error> {
            assert_eq!(details.addrs.len(), 1, "each attempt tries one address");
            let UreqDuration::Exact(cap) = details.timeout.after else {
                panic!("connect budget is not exact: {:?}", details.timeout.after);
            };
            let mut now = self.clock.lock().unwrap();
            self.attempts.lock().unwrap().push((cap, since(self.start, *now)));
            if let Some((advance, outcome)) = self.first.lock().unwrap().take() {
                *now = *now + UreqDuration::from(advance);
                return outcome.map(|()| Some(()));
            }
            let effective = if cap.is_zero() {
                Duration::from_secs(1)
            } else {
                Duration::from_millis((cap.as_secs_f64() * 1000.0) as u64).max(MIN_PER_ADDRESS_TIMEOUT)
            };
            let needed = self.needs.lock().unwrap().pop_front().unwrap_or(Duration::MAX);
            if needed > effective {
                *now = *now + UreqDuration::from(effective);
                return Err(ureq::Error::Timeout(ureq::Timeout::Connect));
            }
            *now = *now + UreqDuration::from(needed);
            Ok(Some(()))
        }
    }

    /// Connect to `addrs` loopback addresses within `budget` through [`BoundedTcpConnector`],
    /// the first attempt ending after `first`, the later ones needing `needs` (stalling when
    /// absent). Returns the result, each attempt's (cap, start) and the total time taken.
    #[allow(clippy::type_complexity)]
    fn overrun_then_stall(
        addrs: usize,
        budget: Duration,
        first: (Duration, std::result::Result<(), ureq::Error>),
        needs: Vec<Duration>,
    ) -> (std::result::Result<Option<Either<(), ()>>, ureq::Error>, Vec<(Duration, Duration)>, Duration) {
        use std::collections::VecDeque;
        use ureq::unversioned::resolver::Resolver as UreqResolver;

        let start = UreqInstant::now();
        let clock = Arc::new(std::sync::Mutex::new(start));
        let attempts = Arc::new(std::sync::Mutex::new(Vec::new()));
        let connector = BoundedTcpConnector::new(OverrunConnector {
            clock: clock.clone(),
            start,
            attempts: attempts.clone(),
            first: std::sync::Mutex::new(Some(first)),
            needs: std::sync::Mutex::new(VecDeque::from(needs)),
        });
        let resolver = DefaultResolver::default();
        let mut resolved = resolver.empty();
        for i in 0..addrs {
            resolved.push(SocketAddr::from(([127, 0, 0, 1], 10300 + i as u16)));
        }
        let uri: Uri = "http://registry.example/v2/x/manifests/1".parse().unwrap();
        let config = ureq::Agent::config_builder().build();
        let current_time = {
            let clock = clock.clone();
            Arc::new(move || *clock.lock().unwrap())
        };
        let details = ConnectionDetails {
            uri: &uri,
            addrs: resolved,
            config: &config,
            request_level: false,
            resolver: &resolver,
            now: start,
            timeout: NextTimeout { after: budget.into(), reason: ureq::Timeout::Global, ..NextTimeout::default() },
            current_time,
            run_connector: Arc::new(|_| Err(ureq::Error::ConnectionFailed)),
            register_shutdown: Arc::new(|_| Ok(())),
        };
        let result = connector.connect(&details, None::<()>);
        let seen = attempts.lock().unwrap().clone();
        let elapsed = since(start, *clock.lock().unwrap());
        (result, seen, elapsed)
    }

    fn ms(n: u64) -> Duration {
        Duration::from_millis(n)
    }

    fn near(actual: Duration, expected_ms: f64) -> bool {
        (actual.as_secs_f64() * 1000.0 - expected_ms).abs() < 0.01
    }

    #[test]
    fn bounded_tcp_connector_scales_tail_reserve_to_remaining_budget() {
        let refused = || Err(ureq::Error::Io(io::Error::from(io::ErrorKind::ConnectionRefused)));
        let late_timeout = || Err(ureq::Error::Timeout(ureq::Timeout::Connect));
        let caps = |seen: &[(Duration, Duration)]| seen.iter().map(|(cap, _)| *cap).collect::<Vec<_>>();

        // Four addresses, 1000 ms: shares 533.3 / 266.7 / 133.3 / 66.7 ms. a1's timeout comes
        // back late, at 750 ms, leaving 250 ms. Reserving a3's and a4's shares of the original
        // budget (200 ms) left a2 50 ms while a3 then got 133.3 ms. Now the shortfall comes off
        // the largest shares first: a2 and a3 get the level L with L + L + 66.7 = 250 (91.7 ms)
        // and a4 keeps its whole 66.7 ms share.
        let (res, seen, elapsed) = overrun_then_stall(4, ms(1000), (ms(750), late_timeout()), vec![]);
        assert!(matches!(res, Err(ureq::Error::Timeout(_))), "{res:?}");
        let got = caps(&seen);
        assert_eq!(got.len(), 4, "{seen:?}");
        assert!(near(got[1], (250.0 - 1000.0 / 15.0) / 2.0), "a2 got {:?}: {seen:?}", got[1]);
        // a2 stalls for a whole 91 ms, so a3 has 0.7 ms more than a2's level.
        assert!(near(got[2], (250.0 - 91.0) - 1000.0 / 15.0), "a3 got {:?}: {seen:?}", got[2]);
        assert!(got[1] + ms(1) >= got[2] && got[2] >= got[3], "an earlier address got less than a later one: {seen:?}");
        assert!(elapsed <= ms(1000), "overran the budget: {elapsed:?}");

        // So a viable a2 that needs 90 ms connects instead of timing out at 50 ms.
        let (res, seen, elapsed) = overrun_then_stall(4, ms(1000), (ms(750), late_timeout()), vec![ms(90)]);
        assert!(res.is_ok(), "a2 needing 90 ms of the 250 ms left should connect: {res:?}, {seen:?}");
        assert_eq!(seen.len(), 2, "{seen:?}");
        assert_eq!(elapsed, ms(840));

        // A slow refusal at 750 ms is the same shortfall.
        let (_, seen, _) = overrun_then_stall(4, ms(1000), (ms(750), refused()), vec![]);
        assert!(near(seen[1].0, (250.0 - 1000.0 / 15.0) / 2.0), "a2 got {:?}: {seen:?}", seen[1].0);

        // With 205 ms left, a2 keeps (205 - 66.7) / 2 = 69.2 ms; the original reservation
        // collapsed it to ureq's 10 ms floor.
        let (_, seen, _) = overrun_then_stall(4, ms(1000), (ms(795), late_timeout()), vec![]);
        assert!(near(seen[1].0, (205.0 - 1000.0 / 15.0) / 2.0), "a2 got {:?}: {seen:?}", seen[1].0);

        // With 186.7 ms left, even a4's share is cut: all three get 62.2 ms.
        let (_, seen, _) = overrun_then_stall(4, ms(1000), (Duration::from_secs_f64(0.8133333), late_timeout()), vec![]);
        assert!(near(seen[1].0, (1000.0 - 813.3333) / 3.0), "a2 got {:?}: {seen:?}", seen[1].0);

        // Where the original cap falls to the next share the two rules agree, so the cap does not
        // jump: a1 back at 666.7 ms leaves 333.3 ms, a2's original cap 133.3 ms = a3's share.
        let (_, seen, _) = overrun_then_stall(4, ms(1000), (Duration::from_secs_f64(2.0 / 3.0), late_timeout()), vec![]);
        assert!(near(seen[1].0, 1000.0 / 7.5), "a2 got {:?}: {seen:?}", seen[1].0);

        // Qualified order at the floors: four addresses, 40 ms. a1 gets 10 ms (30 ms kept for
        // three 10 ms floors) and comes back at 11 ms; a2 gets its nominal 10.7 ms (ureq waits
        // 10 ms); with 19 ms left the budget funds no slot after a3, which takes all of it.
        let (_, seen, elapsed) = overrun_then_stall(4, ms(40), (ms(11), late_timeout()), vec![]);
        assert_eq!(seen[0].0, ms(10), "{seen:?}");
        assert!(near(seen[1].0, 40.0 * 0.5 / 1.875), "a2 got {:?}: {seen:?}", seen[1].0);
        assert_eq!(seen[2].0, ms(19), "{seen:?}");
        assert_eq!(seen.len(), 3, "a4 is not funded: {seen:?}");
        assert_eq!(elapsed, ms(40));
    }

    #[test]
    fn bounded_tcp_connector_keeps_budget_floor_and_order_whatever_the_first_address_takes() {
        let (mut runs, mut overran_runs, mut unchanged_caps, mut ordered_pairs, mut ordered_after_overrun) = (0, 0, 0, 0, 0);
        for addrs in 2..=16usize {
            for budget in [15, 20, 25, 30, 35, 40, 50, 60, 75, 100, 150, 1000, 30_000].map(ms) {
                let first_cap = address_timeout(budget, budget, 0, addrs, 1.0);
                for step in 0..40u32 {
                    let refused = Err(ureq::Error::Io(io::Error::from(io::ErrorKind::ConnectionRefused)));
                    let timed_out = Err(ureq::Error::Timeout(ureq::Timeout::Connect));
                    // A refusal can come at any time; a timeout no sooner than a1's cap (a late
                    // one when it overruns it).
                    let late = first_cap + (budget.saturating_sub(first_cap)) * step / 40;
                    for (label, first) in [("refused", (budget * step / 40, refused)), ("timed out", (late, timed_out))] {
                        let first_took = first.0;
                        let first_refused = label == "refused";
                        let (res, seen, elapsed) = overrun_then_stall(addrs, budget, first, vec![]);
                        runs += 1;
                        let case = format!("{addrs} addresses, {budget:?}, a1 {label} after {first_took:?}: {seen:?}");
                        assert!(res.is_err(), "{case}: {res:?}");
                        assert_eq!(seen[0].0, first_cap, "{case}");
                        // Total connect time never exceeds the budget (ureq's 10 ms minimum may
                        // extend a final sub-10 ms remainder, as documented).
                        let last_cap = seen.last().unwrap().0;
                        let slack = if last_cap < MIN_PER_ADDRESS_TIMEOUT { MIN_PER_ADDRESS_TIMEOUT } else { Duration::ZERO };
                        assert!(elapsed <= budget + slack, "{case}: took {elapsed:?}");
                        // a1 overran when it took more than its cap (its effective one, as ureq
                        // waits at least 10 ms).
                        let overran = first_took > first_cap.max(MIN_PER_ADDRESS_TIMEOUT);
                        overran_runs += usize::from(overran);
                        let mut weight = if first_refused { 1.0 } else { 0.5 };
                        for (i, &(cap, started)) in seen.iter().enumerate().skip(1) {
                            let remaining = budget.saturating_sub(started);
                            let after = addrs - i - 1;
                            assert!(cap <= remaining, "{case}: address {i} cap {cap:?} > remaining {remaining:?}");
                            assert!(cap >= MIN_PER_ADDRESS_TIMEOUT.min(remaining), "{case}: address {i} below the floor");
                            // Every later address that can be funded keeps its 10 ms floor.
                            let fundable = fundable_after(remaining, after);
                            assert!(
                                remaining - cap >= MIN_PER_ADDRESS_TIMEOUT * fundable as u32,
                                "{case}: address {i} left less than 10 ms for each of {fundable} later addresses"
                            );
                            // When no earlier attempt overran its cap, the caps are the original
                            // split's, exactly.
                            if !overran {
                                assert_eq!(cap, original_split(budget, remaining, i, addrs, weight), "{case}: address {i}");
                                unchanged_caps += 1;
                            }
                            // While the budget funds every address left, no address gets less
                            // than the one after it (within ureq's whole-millisecond conversion),
                            // except that one at its nominal share can get less than a last
                            // address taking whatever is left. (`address_timeout` documents both.)
                            if let Some(&(next, next_started)) = seen.get(i + 1) {
                                let next_remaining = budget.saturating_sub(next_started);
                                let all_funded = fundable == after
                                    && fundable_after(next_remaining, after - 1) == after - 1;
                                let next_is_last_taking_all = i + 2 == addrs && next == next_remaining;
                                let at_nominal = cap >= nominal_share(budget, remaining, addrs, weight);
                                if all_funded && !(next_is_last_taking_all && at_nominal) {
                                    assert!(cap + ms(1) >= next, "{case}: address {i} got {cap:?}, the next {next:?}");
                                    ordered_pairs += 1;
                                    ordered_after_overrun += usize::from(overran);
                                }
                            }
                            weight /= 2.0;
                        }
                    }
                }
            }
        }
        assert_eq!(runs, 15 * 13 * 40 * 2);
        // The checks above ran on enough of the cases to mean something.
        eprintln!(
            "{runs} runs, {overran_runs} with a1 overrunning; {unchanged_caps} caps equal to the original split; \
             {ordered_pairs} ordered pairs checked, {ordered_after_overrun} after an overrun"
        );
        assert!(overran_runs > runs / 4 && unchanged_caps > 5000 && ordered_after_overrun > 5000);
    }

    #[derive(Debug)]
    struct ScriptedProxyState {
        writes: Vec<NextTimeout>,
        reads: Vec<NextTimeout>,
        chunks: std::collections::VecDeque<(Duration, Vec<u8>)>,
    }

    struct ScriptedProxyTransport {
        buffers: ureq::unversioned::transport::LazyBuffers,
        clock: Arc<std::sync::Mutex<UreqInstant>>,
        state: Arc<std::sync::Mutex<ScriptedProxyState>>,
    }

    impl std::fmt::Debug for ScriptedProxyTransport {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.debug_struct("ScriptedProxyTransport").finish_non_exhaustive()
        }
    }

    impl Transport for ScriptedProxyTransport {
        fn buffers(&mut self) -> &mut dyn ureq::unversioned::transport::Buffers {
            &mut self.buffers
        }

        fn transmit_output(
            &mut self,
            _amount: usize,
            timeout: NextTimeout,
        ) -> std::result::Result<(), ureq::Error> {
            self.state.lock().unwrap().writes.push(timeout);
            if timeout.after.is_zero() {
                return Err(ureq::Error::Timeout(timeout.reason));
            }
            Ok(())
        }

        fn await_input(&mut self, timeout: NextTimeout) -> std::result::Result<bool, ureq::Error> {
            use ureq::unversioned::transport::Buffers as _;
            self.state.lock().unwrap().reads.push(timeout);
            if timeout.after.is_zero() {
                return Err(ureq::Error::Timeout(timeout.reason));
            }
            let Some((delay, bytes)) = self.state.lock().unwrap().chunks.pop_front() else {
                return Ok(false);
            };
            let mut now = self.clock.lock().unwrap();
            if let UreqDuration::Exact(cap) = timeout.after {
                if delay > cap {
                    *now = *now + UreqDuration::from(cap);
                    return Err(ureq::Error::Timeout(timeout.reason));
                }
            }
            *now = *now + UreqDuration::from(delay);
            drop(now);
            let dst = self.buffers.input_append_buf();
            dst[..bytes.len()].copy_from_slice(&bytes);
            self.buffers.input_appended(bytes.len());
            Ok(!bytes.is_empty())
        }

        fn is_open(&mut self) -> bool {
            true
        }
    }

    #[test]
    fn bounded_connector_bounds_connect_proxy_writes_and_fragmented_replies_then_releases_limit() {
        use std::collections::VecDeque;
        use ureq::unversioned::resolver::Resolver as UreqResolver;

        #[derive(Debug)]
        struct FixedResolver(SocketAddr);

        impl UreqResolver for FixedResolver {
            fn resolve(
                &self,
                _uri: &Uri,
                _config: &ureq::config::Config,
                _timeout: NextTimeout,
            ) -> std::result::Result<ResolvedSocketAddrs, ureq::Error> {
                let mut resolved = self.empty();
                resolved.push(self.0);
                Ok(resolved)
            }
        }

        let proxy_addr: SocketAddr = "127.0.0.1:8080".parse().unwrap();

        let run_connect = |budget: Duration,
                           reason: ureq::Timeout,
                           proxy_connect_delay: Duration,
                           chunks: Vec<(Duration, Vec<u8>)>| {
            let start = UreqInstant::now();
            let clock = Arc::new(std::sync::Mutex::new(start));
            let state = Arc::new(std::sync::Mutex::new(ScriptedProxyState {
                writes: Vec::new(),
                reads: Vec::new(),
                chunks: VecDeque::from(chunks),
            }));
            let config = ureq::Agent::config_builder()
                .proxy(Some(ureq::Proxy::new(&format!("http://{proxy_addr}")).unwrap()))
                .build();
            // Resolve the proxy address synchronously so this controlled-clock test does not
            // depend on ureq's `DefaultResolver` thread scheduling or real `recv_timeout`.
            let resolver = FixedResolver(proxy_addr);
            let uri: Uri = "http://target.example/mise.tar.gz".parse().unwrap();
            let current_time = {
                let clock = clock.clone();
                Arc::new(move || *clock.lock().unwrap())
            };
            let run_connector = {
                let clock = clock.clone();
                let state = state.clone();
                Arc::new(move |proxy_details: &ConnectionDetails| {
                    assert_eq!(proxy_details.addrs.len(), 1);
                    assert_eq!(proxy_details.addrs[0], proxy_addr);
                    let mut now = clock.lock().unwrap();
                    *now = *now + UreqDuration::from(proxy_connect_delay);
                    drop(now);
                    Ok(Box::new(ScriptedProxyTransport {
                        buffers: ureq::unversioned::transport::LazyBuffers::new(1024, 1024),
                        clock: clock.clone(),
                        state: state.clone(),
                    }) as Box<dyn Transport>)
                })
            };
            let details = ConnectionDetails {
                uri: &uri,
                addrs: resolver.empty(),
                config: &config,
                request_level: false,
                resolver: &resolver,
                now: start,
                timeout: NextTimeout {
                    after: budget.into(),
                    reason,
                    ..NextTimeout::default()
                },
                current_time,
                run_connector,
                register_shutdown: Arc::new(|_| Ok(())),
            };
            let result = bounded_connector().connect(&details, None);
            let elapsed = match (*clock.lock().unwrap(), start) {
                (UreqInstant::Exact(end), UreqInstant::Exact(begin)) => {
                    end.saturating_duration_since(begin)
                }
                _ => Duration::ZERO,
            };
            (result, state, clock, start, elapsed)
        };

        // 1. A fragmented CONNECT reply spaced at 120 ms intervals cannot exceed a 300 ms
        // connect budget even though each individual fragment is shorter than 300 ms.
        let fragments = vec![
            (Duration::from_millis(120), b"HTTP/1.1 200 OK\r\n".to_vec()),
            (Duration::from_millis(120), b"X-1: a\r\n".to_vec()),
            (Duration::from_millis(120), b"X-2: b\r\n".to_vec()),
            (Duration::from_millis(120), b"X-3: c\r\n".to_vec()),
            (Duration::from_millis(120), b"X-4: d\r\n".to_vec()),
            (Duration::from_millis(120), b"X-5: e\r\n\r\n".to_vec()),
        ];
        let (res, state, _, _, elapsed) = run_connect(
            Duration::from_millis(300),
            ureq::Timeout::Connect,
            Duration::ZERO,
            fragments.clone(),
        );
        assert!(
            matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Connect))),
            "fragmented CONNECT should time out at connect budget: {res:?}"
        );
        assert_eq!(elapsed, Duration::from_millis(300));
        let state = state.lock().unwrap();
        assert_eq!(state.reads.len(), 3, "only 3 reads fit in 300 ms: {:?}", state.reads);
        assert_eq!(*state.reads[0].after, Duration::from_millis(300));
        assert_eq!(*state.reads[1].after, Duration::from_millis(180));
        assert_eq!(*state.reads[2].after, Duration::from_millis(60));
        drop(state);

        // 1b. When the global deadline is the limiting budget, the same fragmented CONNECT reply
        // stops at the global deadline and reports Timeout::Global.
        let (res, state, _, _, elapsed) = run_connect(
            Duration::from_millis(300),
            ureq::Timeout::Global,
            Duration::ZERO,
            fragments,
        );
        assert!(
            matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Global))),
            "fragmented CONNECT should report global timeout when global is shorter: {res:?}"
        );
        assert_eq!(elapsed, Duration::from_millis(300));
        assert_eq!(state.lock().unwrap().reads.len(), 3);

        // 2. Time spent connecting to the proxy is deducted before writing CONNECT; once spent,
        // no CONNECT write is attempted.
        let (res, state, _, _, elapsed) = run_connect(
            Duration::from_millis(300),
            ureq::Timeout::Connect,
            Duration::from_millis(300),
            vec![(Duration::ZERO, b"HTTP/1.1 200 OK\r\n\r\n".to_vec())],
        );
        assert!(
            matches!(res, Err(ureq::Error::Timeout(ureq::Timeout::Connect))),
            "exhausted budget after proxy connect should stop before CONNECT write: {res:?}"
        );
        assert_eq!(elapsed, Duration::from_millis(300));
        assert!(
            state.lock().unwrap().writes.is_empty(),
            "CONNECT write ran after connect budget expired"
        );

        // 3. After CONNECT succeeds within budget, the connect deadline is released so later
        // HTTP request/body I/O uses ureq's request/global timeout instead of the connect limit.
        let (res, state, clock, start, elapsed) = run_connect(
            Duration::from_millis(300),
            ureq::Timeout::Connect,
            Duration::from_millis(100),
            vec![
                (Duration::from_millis(50), b"HTTP/1.1 200 OK\r\n\r\n".to_vec()),
                (Duration::from_millis(10), b"HTTP/1.1 200 OK\r\n\r\n".to_vec()),
            ],
        );
        let mut transport = res.expect("CONNECT should succeed").expect("tunnel transport");
        assert_eq!(elapsed, Duration::from_millis(150));
        {
            let st = state.lock().unwrap();
            assert!(!st.writes.is_empty());
            for write_timeout in &st.writes {
                assert!(
                    *write_timeout.after <= Duration::from_millis(200),
                    "CONNECT write did not deduct proxy connect delay: {write_timeout:?}"
                );
            }
            assert_eq!(*st.reads[0].after, Duration::from_millis(200));
        }
        // Advance well past the original 300 ms connect deadline; subsequent request I/O must
        // pass ureq's global timeout through untouched.
        *clock.lock().unwrap() = start + UreqDuration::from(Duration::from_secs(1));
        let global_timeout = NextTimeout {
            after: Duration::from_secs(10).into(),
            reason: ureq::Timeout::Global,
            ..NextTimeout::default()
        };
        transport.transmit_output(0, global_timeout).unwrap();
        assert!(transport.await_input(global_timeout).unwrap());
        let st = state.lock().unwrap();
        assert_eq!(*st.writes.last().unwrap(), global_timeout);
        assert_eq!(*st.reads.last().unwrap(), global_timeout);
    }
}

/// Signed URLs, credentials, archive names and compressed error bodies in diagnostics.
#[cfg(test)]
mod diagnostic_tests {
    use super::*;
    use crate::error::shown_archive_chars_within;
    use std::io::{BufRead, BufReader, Cursor, Write};

    fn no_credentials() -> CredentialEnv {
        CredentialEnv { username: None, password: None, registry: None }
    }

    type Reply = (u16, Vec<(String, String)>, Vec<u8>);

    /// Answers requests with `handler(addr, method, path, headers)`, keeping each connection open
    /// for more until the client closes it, and counts the connections it accepts.
    struct Registry {
        addr: SocketAddr,
        connections: Arc<AtomicUsize>,
        stop: Arc<AtomicBool>,
        handle: Option<std::thread::JoinHandle<()>>,
    }

    impl Registry {
        fn spawn(handler: impl Fn(SocketAddr, &str, &str, &str) -> Reply + Send + Sync + 'static) -> Self {
            Self::spawn_raw(move |addr, method, path, headers| {
                let (status, extra, body) = handler(addr, method, path, headers);
                let mut reply = format!("HTTP/1.1 {status} Fixture\r\nContent-Length: {}\r\n", body.len());
                for (k, v) in extra {
                    reply.push_str(&format!("{k}: {v}\r\n"));
                }
                reply.push_str("\r\n");
                let mut reply = reply.into_bytes();
                reply.extend_from_slice(&body);
                reply
            })
        }

        /// Like [`Registry::spawn`], with `respond` writing the whole response itself.
        fn spawn_raw(respond: impl Fn(SocketAddr, &str, &str, &str) -> Vec<u8> + Send + Sync + 'static) -> Self {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let connections = Arc::new(AtomicUsize::new(0));
            let accepted = connections.clone();
            let stop = Arc::new(AtomicBool::new(false));
            let stopped = stop.clone();
            let respond = Arc::new(respond);
            let handle = std::thread::spawn(move || {
                let mut workers = Vec::new();
                for stream in listener.incoming() {
                    if stopped.load(Ordering::SeqCst) {
                        break;
                    }
                    let Ok(mut stream) = stream else { break };
                    accepted.fetch_add(1, Ordering::SeqCst);
                    let respond = respond.clone();
                    workers.push(std::thread::spawn(move || {
                        let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
                        let _ = stream.set_write_timeout(Some(Duration::from_secs(10)));
                        let Ok(clone) = stream.try_clone() else { return };
                        let mut reader = BufReader::new(clone);
                        loop {
                            let mut line = String::new();
                            if reader.read_line(&mut line).unwrap_or(0) == 0 {
                                return;
                            }
                            let mut parts = line.split_whitespace();
                            let method = parts.next().unwrap_or_default().to_string();
                            let path = parts.next().unwrap_or_default().to_string();
                            let (mut length, mut headers, mut header) = (0usize, String::new(), String::new());
                            while reader.read_line(&mut header).unwrap_or(0) > 0 && header != "\r\n" {
                                if let Some((k, v)) = header.split_once(':') {
                                    if k.eq_ignore_ascii_case("content-length") {
                                        length = v.trim().parse().unwrap_or(0);
                                    }
                                }
                                headers.push_str(&header);
                                header.clear();
                            }
                            let _ = reader.read_exact(&mut vec![0u8; length]);
                            if stream.write_all(&respond(addr, &method, &path, &headers)).is_err() {
                                return;
                            }
                            let _ = stream.flush();
                        }
                    }));
                }
                for worker in workers {
                    let _ = worker.join();
                }
            });
            Self { addr, connections, stop, handle: Some(handle) }
        }

        fn connections(&self) -> usize {
            self.connections.load(Ordering::SeqCst)
        }
    }

    impl Drop for Registry {
        fn drop(&mut self) {
            self.stop.store(true, Ordering::SeqCst);
            let _ = std::net::TcpStream::connect_timeout(&self.addr, Duration::from_secs(1));
            if let Some(handle) = self.handle.take() {
                let _ = handle.join();
            }
        }
    }

    fn client() -> Client {
        Client::default().with_credentials(no_credentials())
    }

    /// Neither `err`'s message, its hint, nor what CLI JSON and MCP serialize contains a secret.
    fn assert_hidden(err: &StackError, label: &str, hidden: &[&str]) {
        let shown = format!("{err}\n{}", serde_json::to_string(err).unwrap());
        for secret in hidden {
            assert!(!shown.contains(secret), "{label}: leaked {secret:?} in {shown}");
        }
    }

    #[test]
    fn registry_errors_name_server_chosen_locations_by_origin_alone() {
        let garbage = Registry::spawn_raw(|_, _, _, _| b"NOT HTTP AT ALL\r\n\r\n".to_vec());
        let elsewhere = garbage.addr;
        let server = Registry::spawn(move |_, method, path, _| match (method, path) {
            ("GET", "/v2/x/manifests/signed") => (
                307,
                vec![("Location".into(), "/storage/secret-object-path?X-Amz-Signature=secret-signature".into())],
                Vec::new(),
            ),
            ("GET", "/v2/x/manifests/broken") => (
                302,
                vec![("Location".into(), format!("http://{elsewhere}/secret-broken-path?token=secret-broken"))],
                Vec::new(),
            ),
            ("POST", "/v2/x/blobs/uploads/") => (
                202,
                vec![("Location".into(), "/v2/x/blobs/uploads/secret-session?_state=secret-upload-state".into())],
                Vec::new(),
            ),
            ("HEAD", _) => (404, Vec::new(), Vec::new()),
            _ => (500, Vec::new(), b"storage failed".to_vec()),
        });

        // A redirect target that fails is named by its origin, after Stack's own request.
        let r = Reference::parse(&format!("{}/x:signed", server.addr)).unwrap();
        let err = client().resolve(&r).unwrap_err();
        assert_eq!(err.code, "oci_failed", "{err:?}");
        let origin = format!("http://{}", server.addr);
        assert_eq!(err.message, format!("GET {origin}/v2/x/manifests/signed (redirected to {origin}): HTTP 500"));
        assert_hidden(&err, "redirect status", &["secret-object-path", "secret-signature", "storage"]);

        // So is one on another origin that does not speak HTTP.
        let r = Reference::parse(&format!("{}/x:broken", server.addr)).unwrap();
        let err = client().resolve(&r).unwrap_err();
        assert_eq!(err.code, "oci_unreachable", "{err:?}");
        let prefix = format!("GET {origin}/v2/x/manifests/broken (redirected to http://{elsewhere}): ");
        assert!(err.message.starts_with(&prefix), "{}", err.message);
        assert_hidden(&err, "redirect transport", &["secret-broken", "token"]);

        // An upload location's path and state, and the digest Stack appends, stay out of a
        // failed PUT.
        let r = Reference::parse(&format!("{}/x:1", server.addr)).unwrap();
        let err = client().upload(&r, b"blob").unwrap_err();
        assert_eq!(err.code, "oci_failed", "{err:?}");
        assert_eq!(err.message, format!("PUT the upload location at {origin}: HTTP 500"));
        assert_hidden(&err, "upload", &["secret-session", "secret-upload-state", "_state", "digest=", "sha256"]);
        drop(server);
        drop(garbage);

        let url = Url::parse("https://registry.example/v2/x?sig=secret#secret-fragment").unwrap();
        assert_eq!(shown_url(&url), "https://registry.example/v2/x");
        let reason = transport_reason(ureq::Error::BadUri("https://registry.example/?sig=secret is missing host".into()));
        assert!(!reason.contains("secret"), "{reason}");
    }

    #[test]
    fn oci_endpoints_reject_unexpected_2xx_status_codes() {
        let layer = b"layer-bytes".to_vec();
        let layer_digest = format!("sha256:{}", sha256_hex(&layer));
        let manifest = Client::manifest(&layer, b"{}", "t", None);
        let manifest_digest = format!("sha256:{}", sha256_hex(&manifest));
        let partial_manifest = manifest[..manifest.len() / 2].to_vec();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
        let log = seen.clone();
        let (blob_path, manifest_path) =
            (format!("/v2/x/blobs/{layer_digest}"), format!("/v2/x/manifests/{manifest_digest}"));
        let (y_blob_path, y_manifest_path) =
            (format!("/v2/y/blobs/{layer_digest}"), format!("/v2/y/manifests/{manifest_digest}"));
        let (served_layer, head_path) = (layer.clone(), blob_path.clone());
        let server = Registry::spawn(move |_, method, path, _| {
            let (layer, blob_path) = (&served_layer, &head_path);
            log.lock().unwrap().push(format!("{method} {path}"));
            let upload = vec![("Location".to_string(), "/v2/x/blobs/uploads/session".to_string())];
            match (method, path) {
                ("GET", "/v2/x/manifests/t204") => (204, Vec::new(), Vec::new()),
                ("GET", "/v2/x/manifests/t202") => (202, Vec::new(), b"accepted".to_vec()),
                ("GET", "/v2/x/manifests/redirected") => {
                    (302, vec![("Location".into(), "/storage/secret-path".into())], Vec::new())
                }
                ("GET", "/storage/secret-path") => (206, Vec::new(), b"secret-body".to_vec()),
                ("GET", p) if p == manifest_path => (206, Vec::new(), partial_manifest.clone()),
                // Repository y serves its manifest whole and its layer in part.
                ("GET", p) if p == y_manifest_path => (200, Vec::new(), manifest.clone()),
                ("GET", p) if p == y_blob_path => (206, Vec::new(), layer[..4].to_vec()),
                ("HEAD", p) if p == *blob_path => (204, Vec::new(), Vec::new()),
                ("POST", "/v2/x/blobs/uploads/") => (202, upload, Vec::new()),
                ("PUT", p) if p.starts_with("/v2/x/blobs/uploads/session?") => (201, Vec::new(), Vec::new()),
                // Repository w answers every write with 200 and has no tag or blob yet.
                ("GET" | "HEAD", p) if p.starts_with("/v2/w/") => (404, Vec::new(), Vec::new()),
                ("POST", "/v2/w/blobs/uploads/") => {
                    (200, vec![("Location".into(), "/v2/w/blobs/uploads/session".into())], Vec::new())
                }
                ("PUT", p) if p.starts_with("/v2/w/") => (200, Vec::new(), Vec::new()),
                // Repository z follows the spec: 404s until published, then 202 and 201s.
                ("GET" | "HEAD", p) if p.starts_with("/v2/z/") => (404, Vec::new(), Vec::new()),
                ("POST", "/v2/z/blobs/uploads/") => {
                    (202, vec![("Location".into(), "/v2/z/blobs/uploads/session".into())], Vec::new())
                }
                ("PUT", p) if p.starts_with("/v2/z/") => (201, Vec::new(), Vec::new()),
                _ => (500, Vec::new(), b"unexpected".to_vec()),
            }
        });
        let origin = format!("http://{}", server.addr);
        let reference = |name: &str| Reference::parse(&format!("{}/{name}", server.addr)).unwrap();

        // A tag read that succeeds without the manifest names the status, not a digest of what
        // it did not send.
        for (tag, status, body) in [("t204", 204, ""), ("t202", 202, "accepted")] {
            let err = client().resolve(&reference(&format!("x:{tag}"))).unwrap_err();
            assert_eq!(err.code, "oci_failed", "{tag}: {err:?}");
            assert_eq!(err.message.trim_end(), format!("GET {origin}/v2/x/manifests/{tag}: HTTP {status} {body}").trim_end());
            assert!(!err.message.contains("sha256"), "{}", err.message);
        }

        // After a redirect the reply's body stays out, as for any other unexpected status.
        let err = client().resolve(&reference("x:redirected")).unwrap_err();
        assert_eq!(err.code, "oci_failed", "{err:?}");
        assert_eq!(err.message, format!("GET {origin}/v2/x/manifests/redirected (redirected to {origin}): HTTP 206"));
        assert_hidden(&err, "redirected 206", &["secret-path", "secret-body"]);

        // Part of a manifest or of a layer is a status error, not a digest mismatch.
        let err = client().layer(&reference("x:1"), &manifest_digest).unwrap_err();
        assert_eq!(err.code, "oci_failed", "{err:?}");
        assert!(err.message.starts_with(&format!("GET {origin}/v2/x/manifests/{manifest_digest}")), "{}", err.message);
        assert!(err.message.contains(": HTTP 206"), "{}", err.message);
        let err = client().layer(&reference("y:1"), &manifest_digest).unwrap_err();
        assert_eq!(err.code, "oci_failed", "{err:?}");
        assert!(err.message.starts_with(&format!("GET {origin}/v2/y/blobs/{layer_digest}")), "{}", err.message);
        assert!(err.message.contains(": HTTP 206"), "{}", err.message);

        // A 204 to a blob HEAD does not say the blob is there: it is uploaded.
        seen.lock().unwrap().clear();
        assert_eq!(client().upload(&reference("x:1"), &layer).unwrap(), layer_digest);
        let requests = seen.lock().unwrap().clone();
        assert_eq!(requests.len(), 3, "{requests:?}");
        assert_eq!(requests[0], format!("HEAD {blob_path}"));
        assert_eq!(requests[1], "POST /v2/x/blobs/uploads/");
        assert!(requests[2].starts_with("PUT /v2/x/blobs/uploads/session?digest=sha256"), "{requests:?}");

        // Writes accept the spec's 202 and 201, and any other success too.
        let dir = tempfile::tempdir().unwrap();
        fs::write(dir.path().join("bundle.toml"), "[bundle]\nname='t'\n").unwrap();
        for repository in ["z", "w"] {
            seen.lock().unwrap().clear();
            let pushed = client().push(dir.path(), &reference(&format!("{repository}:1")), "t", None, false);
            assert!(pushed.is_ok(), "{repository}: {pushed:?}, {:?}", seen.lock().unwrap());
            let requests = seen.lock().unwrap().clone();
            assert_eq!(
                requests.iter().filter(|r| r.starts_with("PUT ")).count(),
                3,
                "{repository}: two blob uploads and the manifest: {requests:?}"
            );
            assert!(requests.last().unwrap().starts_with(&format!("PUT /v2/{repository}/manifests/1")), "{requests:?}");
        }
        drop(server);
    }

    #[test]
    fn error_bodies_that_echo_a_signed_url_or_a_token_never_reach_the_error() {
        const TOKEN: &str = "secret-bearer-token";
        let server = Registry::spawn(|addr, method, path, headers| match (method, path) {
            ("GET", "/v2/x/manifests/signed") => (
                302,
                vec![("Location".into(), "/v2/x/storage?sig=secret-signature".into())],
                Vec::new(),
            ),
            ("GET", "/v2/x/storage?sig=secret-signature") => (
                403,
                Vec::new(),
                br#"{"errors":[{"code":"DENIED","message":"request GET /v2/x/storage?sig=secret-signature refused"}]}"#.to_vec(),
            ),
            ("GET", "/v2/x/manifests/opaque") => (302, vec![("Location".into(), "/v2/x/blobs/secret-capability-path".into())], Vec::new()),
            ("GET", "/v2/x/blobs/secret-capability-path") => (
                500,
                Vec::new(),
                br#"{"errors":[{"code":"BLOB_UNKNOWN","message":"no /v2/x/blobs/secret-capability-path"},{"code":"A1B2C3D4E5F6SECRET"}]}"#.to_vec(),
            ),
            ("GET", "/token?service=registry") => (200, Vec::new(), format!(r#"{{"token":"{TOKEN}"}}"#).into_bytes()),
            ("GET", "/v2/x/manifests/private") if headers.contains(&format!("Bearer {TOKEN}")) => (
                403,
                Vec::new(),
                format!(
                    r#"{{"errors":[{{"code":"DENIED","message":"Authorization: Bearer {TOKEN} lacks pull"}},{{"code":"NAME_UNKNOWN"}},{{"code":"{TOKEN}"}},{{"code":"BAD\u001b[31m"}},{{"code":"{}"}}]}}"#,
                    "A".repeat(33)
                )
                .into_bytes(),
            ),
            ("GET", "/v2/x/manifests/private") => (
                401,
                vec![("WWW-Authenticate".into(), format!(r#"Bearer realm="http://{addr}/token",service="registry""#))],
                Vec::new(),
            ),
            _ => (500, Vec::new(), b"unexpected".to_vec()),
        });

        // A signed redirect target echoed back by the storage service.
        let r = Reference::parse(&format!("{}/x:signed", server.addr)).unwrap();
        let err = client().resolve(&r).unwrap_err();
        assert_eq!(err.code, "oci_unauthorized", "{err:?}");
        assert!(err.message.ends_with("HTTP 403 (DENIED)"), "{}", err.message);
        assert_hidden(&err, "signed redirect", &["secret-signature", "sig=", "storage", "refused"]);

        // An anonymous redirect on the registry's own origin, without a query, whose path the
        // reply echoes; a code shaped like the spec's but not among them is dropped too.
        let r = Reference::parse(&format!("{}/x:opaque", server.addr)).unwrap();
        let err = client().resolve(&r).unwrap_err();
        assert!(err.message.ends_with("HTTP 500 (BLOB_UNKNOWN)"), "{}", err.message);
        assert_hidden(&err, "same-origin redirect", &["secret-capability-path", "A1B2C3D4E5F6SECRET", "blobs"]);

        // A bearer token echoed back by the registry: only the spec's codes survive.
        let r = Reference::parse(&format!("{}/x:private", server.addr)).unwrap();
        let err = client().resolve(&r).unwrap_err();
        drop(server);
        assert_eq!(err.code, "oci_unauthorized", "{err:?}");
        let origin = format!("http://{}", r.registry);
        assert_eq!(err.message, format!("GET {origin}/v2/x/manifests/private: HTTP 403 (DENIED, NAME_UNKNOWN)"));
        assert_hidden(&err, "bearer token", &[TOKEN, "Bearer", "Authorization", "lacks", "AAAA", "\u{1b}"]);

        assert_eq!(registry_error_codes(b"not json"), Vec::<&str>::new());
        assert_eq!(registry_error_codes(br#"{"errors":[{"code":"ABCDEF0123456789"},{"code":"denied"}]}"#), Vec::<&str>::new());
        assert_eq!(
            registry_error_codes(
                br#"{"errors":[{"code":"DENIED"},{"code":"DENIED"},{"code":"NAME_UNKNOWN"},{"code":"SECRET"},{"code":"UNAUTHORIZED"},{"code":"TOOMANYREQUESTS"},{"code":"UNSUPPORTED"}]}"#
            ),
            ["DENIED", "NAME_UNKNOWN", "UNAUTHORIZED", "TOOMANYREQUESTS"]
        );
    }

    /// Always has `fill` more bytes to deliver, like a socket with a sender that never stops.
    #[derive(Debug)]
    struct Firehose {
        buffers: LazyBuffers,
        delivered: usize,
    }

    impl Transport for Firehose {
        fn buffers(&mut self) -> &mut dyn Buffers {
            &mut self.buffers
        }

        fn transmit_output(&mut self, _: usize, _: NextTimeout) -> std::result::Result<(), ureq::Error> {
            Ok(())
        }

        fn await_input(&mut self, _: NextTimeout) -> std::result::Result<bool, ureq::Error> {
            let free = self.buffers.input_append_buf();
            free.fill(b'x');
            let n = free.len();
            self.buffers.input_appended(n);
            self.delivered += n;
            Ok(n > 0)
        }

        fn is_open(&mut self) -> bool {
            true
        }

        fn is_tls(&self) -> bool {
            false
        }
    }

    #[test]
    fn the_wire_cap_hands_over_exactly_its_budget_however_large_the_refills() {
        const FILL: usize = 128 * 1024;
        let mut transport = WireCapTransport::new(Firehose { buffers: LazyBuffers::new(FILL, 64), delivered: 0 }, FILL);
        let drain = |t: &mut WireCapTransport<Firehose>| {
            let n = Buffers::input(t).len();
            t.input_consume(n);
            n
        };

        // Unarmed, a refill passes through whole.
        assert!(transport.await_input(NextTimeout::default()).unwrap());
        assert_eq!(drain(&mut transport), FILL);

        // Armed, refills stop at the budget to the byte, then fail.
        let mut handed = 0;
        {
            let _cap = WireCap::arm(MAX_ERROR_WIRE);
            loop {
                match transport.await_input(NextTimeout::default()) {
                    Ok(_) => handed += drain(&mut transport),
                    Err(e) => {
                        assert!(e.to_string().contains("error body read limit reached"), "{e}");
                        break;
                    }
                }
            }
        }
        assert_eq!(handed as u64, MAX_ERROR_WIRE);
        assert!(transport.inner.delivered - FILL <= FILL, "read ahead at most one refill");
        // What was read ahead but not handed over keeps the connection out of the pool, even
        // though ureq's own buffer is empty.
        assert!(Buffers::input(&transport).is_empty());
        assert!(!transport.is_open());

        // Disarmed again, what was read ahead flows as before, and the connection is reusable
        // once nothing is left behind.
        assert_eq!(ERROR_WIRE_LEFT.get(), None);
        assert!(transport.await_input(NextTimeout::default()).unwrap());
        assert!(drain(&mut transport) > MAX_ERROR_WIRE as usize);
        assert!(transport.inner.buffers.input().is_empty());
        assert!(transport.is_open());
    }

    /// A gzip stream of one stored block holding `text` behind `empty` empty stored blocks, each
    /// five bytes of input that decode to nothing.
    fn gzip_with_empty_blocks(empty: usize, text: &[u8]) -> Vec<u8> {
        let mut gz = vec![0x1f, 0x8b, 8, 0, 0, 0, 0, 0, 0, 0xff];
        for _ in 0..empty {
            gz.extend_from_slice(&[0x00, 0x00, 0x00, 0xff, 0xff]);
        }
        let len = text.len() as u16;
        gz.push(0x01);
        gz.extend_from_slice(&len.to_le_bytes());
        gz.extend_from_slice(&(!len).to_le_bytes());
        gz.extend_from_slice(text);
        let mut crc = flate2::Crc::new();
        crc.update(text);
        gz.extend_from_slice(&crc.sum().to_le_bytes());
        gz.extend_from_slice(&(text.len() as u32).to_le_bytes());
        gz
    }

    #[test]
    fn compressed_registry_error_bodies_stop_at_the_wire_cap() {
        // 1 MiB of input that decodes to nothing comes before the text, far past what arrives
        // with the headers (at most ureq's 128 KiB input buffer) plus the wire cap.
        let oversized = gzip_with_empty_blocks(200_000, b"after-the-wire-cap");
        let small = gzip_with_empty_blocks(4, b"compressed \x1b[31mpreview");
        let server = Registry::spawn(move |_, _, path, _| {
            let body = if path.ends_with("/oversized") { oversized.clone() } else { small.clone() };
            (500, vec![("Content-Encoding".into(), "gzip".into())], body)
        });

        // A small compressed body is decoded and previewed, escaped.
        let r = Reference::parse(&format!("{}/x:small", server.addr)).unwrap();
        let err = client().resolve(&r).unwrap_err();
        assert!(err.message.ends_with("HTTP 500 compressed \\u{1b}[31mpreview"), "{}", err.message);

        // An oversized one stops at the cap, before its text is reached.
        let r = Reference::parse(&format!("{}/x:oversized", server.addr)).unwrap();
        let err = client().resolve(&r).unwrap_err();
        drop(server);
        assert_eq!(err.code, "oci_failed", "{err:?}");
        assert!(err.message.contains("HTTP 500"), "{}", err.message);
        assert!(!err.message.contains("after-the-wire-cap"), "{}", err.message);
        // The cap holds only while an error body is read.
        assert_eq!(ERROR_WIRE_LEFT.get(), None);
    }

    #[test]
    fn the_wire_cap_never_reaches_a_later_response_on_the_same_client() {
        // Larger than ureq's 128 KiB input buffer, so it needs refills after its headers.
        let manifest: Vec<u8> = (0..512 * 1024).map(|i| b"0123456789abcdef"[i % 16]).collect();
        let expected = format!("sha256:{}", sha256_hex(&manifest));
        let oversized = gzip_with_empty_blocks(200_000, b"after-the-wire-cap");
        let server = Registry::spawn(move |_, _, path, _| {
            if path.ends_with("/small-error") {
                (500, Vec::new(), b"small".to_vec())
            } else if path.ends_with("/capped-error") {
                (500, vec![("Content-Encoding".into(), "gzip".into())], oversized.clone())
            } else {
                (200, Vec::new(), manifest.clone())
            }
        });
        let reference = |tag: &str| Reference::parse(&format!("{}/x:{tag}", server.addr)).unwrap();

        // An error read to its end returns its connection to the pool, and the next response,
        // 32 times the cap, comes whole over that same connection.
        let client = client();
        let err = client.resolve(&reference("small-error")).unwrap_err();
        assert!(err.message.ends_with("HTTP 500 small"), "{}", err.message);
        assert_eq!(client.resolve(&reference("ok")).unwrap(), expected);
        assert_eq!(server.connections(), 1, "the connection was reused");

        // A capped error, on that same connection, loses it; the next response comes whole over
        // a new one.
        let err = client.resolve(&reference("capped-error")).unwrap_err();
        assert!(!err.message.contains("after-the-wire-cap"), "{}", err.message);
        assert_eq!(server.connections(), 1, "the capped error reused the pooled connection");
        assert_eq!(client.resolve(&reference("ok")).unwrap(), expected);
        assert_eq!(server.connections(), 2, "the capped connection was not reused");
        drop(client);
        drop(server);
    }

    fn preview_of(body: &[u8]) -> String {
        let resp = Response::builder()
            .status(500)
            .body(ureq::Body::builder().reader(Cursor::new(body.to_vec())))
            .unwrap();
        let err = oci_status_err("GET https://registry.example/v2/x", "https://registry.example", resp);
        err.message
            .strip_prefix("GET https://registry.example/v2/x: HTTP 500 ")
            .unwrap_or_else(|| panic!("{}", err.message))
            .to_string()
    }

    #[test]
    fn registry_error_previews_replace_invalid_utf8_and_keep_whole_characters() {
        // Invalid bytes become U+FFFD; C1 controls, which take two bytes, are escaped.
        assert_eq!(preview_of(b"bad \xff \x80 \xe2\x82 end"), "bad \u{fffd} \u{fffd} \u{fffd} end");
        assert_eq!(preview_of("csi \u{9b}31m".as_bytes()), "csi \\u{9b}31m");
        // The 200-character preview never splits a multibyte character, and a character cut
        // by the 1 KiB read limit lies beyond it.
        let mut body = b"a".to_vec();
        body.extend("é".repeat(600).as_bytes());
        assert_eq!(body[MAX_ERROR_BODY as usize - 1], 0xc3, "the read limit cuts an é in half");
        assert_eq!(preview_of(&body), format!("a{}", "é".repeat(199)));
        let wide = "😀".repeat(300);
        assert_eq!(preview_of(wide.as_bytes()), "😀".repeat(200));
    }

    #[test]
    fn an_unreadable_file_from_a_pulled_layer_is_named_bounded_and_escaped() {
        // SAFETY: reads the effective user id; cannot fail.
        if unsafe { libc::geteuid() } == 0 {
            eprintln!("skipped: root reads a mode 000 file");
            return;
        }
        // Each name fits a file system's 255 bytes; the path is longer than an error shows.
        let name = format!("bad\n\x1b[31m{}/after-the-limit", "a".repeat(220));
        let mut tar = tar::Builder::new(Vec::new());
        let mut header = tar::Header::new_gnu();
        header.set_entry_type(tar::EntryType::Regular);
        header.set_mode(0o000);
        header.set_size(1);
        tar.append_data(&mut header, &name, b"x".as_slice()).unwrap();
        let layer = gzip(tar.into_inner().unwrap());
        let config = b"{}".to_vec();
        let manifest = Client::manifest(&layer, &config, "hostile", None);
        let manifest_digest = format!("sha256:{}", sha256_hex(&manifest));
        let layer_digest = format!("sha256:{}", sha256_hex(&layer));
        let (served_manifest, served_layer) = (manifest.clone(), layer.clone());
        let server = Registry::spawn(move |_, _, path, _| {
            if path.ends_with(&format!("/blobs/{layer_digest}")) {
                (200, Vec::new(), served_layer.clone())
            } else {
                (200, Vec::new(), served_manifest.clone())
            }
        });
        let r = Reference::parse(&format!("{}/x:1", server.addr)).unwrap();
        let cache = tempfile::tempdir().unwrap();
        let err = client().pull(&r, &manifest_digest, &cache.path().join("oci-x")).unwrap_err();
        drop(server);
        assert_eq!(err.code, "io", "{err:?}");
        // What CLI JSON and MCP carry decodes to the same escaped text.
        let json: Value = serde_json::from_str(&serde_json::to_string(&err).unwrap()).unwrap();
        assert_eq!(json["message"].as_str(), Some(err.message.as_str()));
        assert!(!err.message.chars().any(char::is_control), "{:?}", err.message);
        assert!(err.message.contains("/bad\\n\\u{1b}[31maaa"), "{}", err.message);
        assert!(err.message.contains("...: ") && !err.message.contains("after-the-limit"), "{}", err.message);
        assert!(!cache.path().join("oci-x").exists(), "nothing is published");
    }

    /// A gzip-compressed tar holding one file whose name is the raw `name`.
    fn layer_named(name: &[u8]) -> Vec<u8> {
        let mut tar = tar::Builder::new(Vec::new());
        let mut long = tar::Header::new_gnu();
        long.as_gnu_mut().unwrap().name[..13].copy_from_slice(b"././@LongLink");
        long.set_entry_type(tar::EntryType::GNULongName);
        long.set_mode(0o644);
        long.set_size(name.len() as u64 + 1);
        long.set_cksum();
        let mut data = name.to_vec();
        data.push(0);
        tar.append(&long, data.as_slice()).unwrap();
        let mut file = tar::Header::new_gnu();
        file.as_gnu_mut().unwrap().name[0] = b'x';
        file.set_entry_type(tar::EntryType::Regular);
        file.set_mode(0o644);
        file.set_size(1);
        file.set_cksum();
        tar.append(&file, b"x".as_slice()).unwrap();
        gzip(tar.into_inner().unwrap())
    }

    fn gzip(bytes: Vec<u8>) -> Vec<u8> {
        let mut gz = GzBuilder::new().write(Vec::new(), Compression::default());
        gz.write_all(&bytes).unwrap();
        gz.finish().unwrap()
    }

    /// Escaped, and at most [`MAX_SHOWN_ARCHIVE_TEXT`] characters beyond `fixed`, the message's
    /// own words.
    fn assert_terminal_safe(err: &StackError, label: &str, fixed: usize) {
        assert_eq!(err.code, "bundle_invalid", "{label}: {err:?}");
        assert!(!err.message.chars().any(char::is_control), "{label}: {:?}", err.message);
        assert!(err.message.chars().count() <= fixed + MAX_SHOWN_ARCHIVE_TEXT, "{label}: {} characters", err.message.chars().count());
    }

    #[test]
    fn archive_names_and_tar_errors_in_bundle_errors_are_bounded_and_escaped() {
        let hostile = format!("\x1b]52;c;clipboard\x07\u{9b}31m\n{}after-the-limit", "a".repeat(1000));
        let dir = tempfile::tempdir().unwrap();
        let extract_err = |blob: Vec<u8>| extract(&blob, dir.path(), EXTRACT_LIMITS).unwrap_err();

        // An entry that escapes the bundle.
        let err = extract_err(layer_named(format!("../{hostile}").as_bytes()));
        assert_terminal_safe(&err, "escape", "layer entry  escapes the bundle".len());
        assert!(err.message.starts_with("layer entry ../\\u{1b}]52;c;clipboard\\u{7}\\u{9b}31m\\n"), "{}", err.message);
        assert!(err.message.contains("aaa... escapes") && !err.message.contains("after-the-limit"), "{}", err.message);

        // An entry under a name that is not UTF-8.
        let mut name = b"\xff".to_vec();
        name.extend_from_slice(hostile.as_bytes());
        let err = extract_err(layer_named(&name));
        assert_terminal_safe(&err, "non-UTF-8", "layer entry  is not valid UTF-8".len());
        assert!(err.message.contains("\u{fffd}\\u{1b}]52;c;clipboard"), "{}", err.message);

        // An entry inside an excluded directory, whose path and directory share the limit.
        let padded = format!("{}.GIT", "\u{200c}".repeat(100));
        let err = extract_err(layer_named(format!("{padded}/{hostile}").as_bytes()));
        assert_terminal_safe(&err, "excluded", "layer entry  is inside , which bundles cannot contain".len());
        assert!(err.message.starts_with("layer entry \\u{200c}"), "{}", err.message);
        assert!(err.message.contains("... is inside \\u{200c}"), "{}", err.message);

        // A tar error, which names the archive's own header path.
        let mut header = tar::Header::new_old();
        header.as_old_mut().name[..8].copy_from_slice(b"\x1b[2J\x9bbad");
        header.as_old_mut().size = *b"not-a-size\0\0";
        header.set_cksum();
        let mut raw = header.as_bytes().to_vec();
        raw.extend_from_slice(&[0; 1024]);
        let err = extract_err(gzip(raw));
        assert_terminal_safe(&err, "tar error", "cannot extract layer: ".len());
        assert!(err.message.contains("\\u{1b}[2J"), "{}", err.message);

        // The work is bounded by the limit, not the text: of an endless run of characters that
        // each escape to six, at most one past the limit is looked at.
        let pulled = std::cell::Cell::new(0usize);
        let endless = std::iter::repeat_with(|| {
            pulled.set(pulled.get() + 1);
            '\u{1b}'
        });
        let shown = shown_archive_chars_within(endless, MAX_SHOWN_ARCHIVE_TEXT);
        assert_eq!(shown.chars().count(), 3 + (MAX_SHOWN_ARCHIVE_TEXT - 3) / 6 * 6);
        assert_eq!(pulled.get(), MAX_SHOWN_ARCHIVE_TEXT / 6 + 1);

        // The limit counts escaped characters, and a cut never splits an escape.
        let shown = shown_archive_text(&"\u{1b}".repeat(500));
        assert_eq!(shown, format!("{}...", "\\u{1b}".repeat((MAX_SHOWN_ARCHIVE_TEXT - 3) / 6)));
        assert!(shown.chars().count() <= MAX_SHOWN_ARCHIVE_TEXT);
        assert_eq!(shown_archive_text(&"a".repeat(200)), "a".repeat(200));
        assert_eq!(shown_archive_text(&"a".repeat(201)), format!("{}...", "a".repeat(197)));
    }
}
