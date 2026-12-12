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

use crate::error::{io_error, shown_archive_display, shown_archive_text, shown_archive_text_within, Result, StackError, MAX_SHOWN_ARCHIVE_TEXT};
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
/// make the error otherwise, which shows the value escaped and bounded (see [`shown_archive_text`]).
pub fn digest(value: &str, code: &'static str, what: &str) -> Result<()> {
    if is_digest(value) {
        return Ok(());
    }
    Err(StackError::new(code, format!("{what} is not a sha256 digest: \"{}\"", shown_archive_text(value)))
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
        // Stack installs no `log` logger, so ureq's own logging goes nowhere. At trace level
        // ureq can log full request paths and queries and `Location` values, and ureq-proto
        // the raw HTTP bytes it handles, request headers such as `Authorization` included: a
        // program embedding Stack with a logger installed must keep `ureq` and `ureq_proto`
        // below trace.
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

        // Preserve ureq's geometric series shares from the original budget and address count so
        // address-specific failures keep the current weight, while accounting for ureq 3.5.2's
        // single-address `TcpConnector::try_connect_with` policy: every positive timeout is
        // truncated to whole milliseconds and clamped up to `MIN_PER_ADDRESS_TIMEOUT` (10 ms).
        //
        // Within `remaining` time, at most `floor(remaining / 10 ms)` stalled attempts can fit:
        // - Only `fundable_after = min(remaining_after, max_slots - 1)` later addresses can be
        //   guaranteed a 10 ms slot after the current attempt. `floor_reserve` reserves 10 ms
        //   per fundable later address instead of pretending a tight budget can be split into
        //   sub-10 ms slices. When `fundable_after == 0` (`remaining < 20 ms`, or this is the
        //   last address), the current attempt gets the full `remaining` budget so we do not
        //   carve out an unfunded sub-10 ms tail. Fast failures (e.g. immediate ECONNREFUSED)
        //   leave `remaining` intact and can still reach later addresses; stalled attempts stop
        //   once `remaining` hits zero, leaving any unfunded addresses untried.
        // - Whenever `remaining >= 10 ms`, we clamp `per_addr` up to `MIN_PER_ADDRESS_TIMEOUT`
        //   so the passed cap matches ureq's effective minimum rather than passing sub-10 ms
        //   values that ureq silently raises to 10 ms.
        // - Tradeoff on a positive remainder under 10 ms: we still pass that remainder to ureq
        //   rather than failing early so a fast peer can connect within the deadline; if it
        //   stalls, ureq's 10 ms minimum can extend that final socket wait by up to 10 ms past
        //   the deadline before the post-attempt `remaining_timeout` check returns `Timeout`.
        //
        // The later addresses' reserve is a share of the *original* budget, so an earlier address
        // that overruns its cap (a refusal or timeout that comes back late) takes the shortfall
        // out of the next address while that address's cap has room above the 10 ms floor; the
        // addresses after it keep their shares only that far. A larger overrun shrinks later caps
        // too: a1 back at 900 ms leaves a2 the 10 ms floor and, once a2 stalls, a3 23.3 ms of its
        // 133.3 ms share. Rebalancing that shortfall was evaluated for #76 and not adopted: it
        // is zero-sum, so any redistribution times out a later fallback that connects today. With
        // 4 addresses and 1 s, a1 back at 750 ms leaves a2 50 ms and a3 133 ms; an a3 that needs
        // 120 ms connects at 920 ms, which spreading the shortfall over a2 and a3 (92 ms each)
        // would time out. `bounded_tcp_connector_overrun_shortfall_falls_on_the_next_address`
        // records this behavior.
        const MIN_PER_ADDRESS_TIMEOUT: Duration = Duration::from_millis(10);
        let num_addrs = details.addrs.len();
        let total_weight = 2.0 * (1.0 - 0.5_f64.powi(num_addrs as i32));
        let mut weight = 1.0_f64;

        let mut last_err: Option<ureq::Error> = None;
        for (index, addr) in details.addrs.iter().enumerate() {
            let (now, mut timeout) = remaining_timeout(details)?;
            if let (UreqDuration::Exact(original), UreqDuration::Exact(remaining)) =
                (initial_timeout.after, timeout.after)
            {
                let remaining_after = num_addrs - index - 1;
                let max_slots = usize::try_from(
                    remaining.as_millis() / MIN_PER_ADDRESS_TIMEOUT.as_millis(),
                )
                .unwrap_or(usize::MAX);
                let fundable_after = remaining_after.min(max_slots.saturating_sub(1));
                let per_addr = if fundable_after == 0 {
                    remaining
                } else {
                    let effective_floor = MIN_PER_ADDRESS_TIMEOUT.min(remaining);
                    let nominal =
                        Duration::try_from_secs_f64(original.as_secs_f64() * weight / total_weight)
                            .unwrap_or(remaining);
                    let tail_weight = (2.0
                        * (0.5_f64.powi((index + 1) as i32) - 0.5_f64.powi(num_addrs as i32)))
                    .max(0.0);
                    let tail_reserve = Duration::try_from_secs_f64(
                        original.as_secs_f64() * tail_weight / total_weight,
                    )
                    .unwrap_or(Duration::ZERO);
                    let floor_reserve = MIN_PER_ADDRESS_TIMEOUT
                        .saturating_mul(u32::try_from(fundable_after).unwrap_or(u32::MAX));
                    let max_reserve = remaining.saturating_sub(effective_floor);
                    let reserve = tail_reserve.max(floor_reserve).min(max_reserve);
                    let cap = remaining.saturating_sub(reserve);
                    nominal.min(cap).max(effective_floor)
                };
                timeout.after = per_addr.into();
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
/// [`oci_status_codes_err`]), escaped and bounded like any other untrusted text.
fn oci_status_err(context: &str, registry: &str, resp: Response<ureq::Body>) -> StackError {
    let (code, body) = read_error_body(resp);
    let preview = shown_archive_text(&String::from_utf8_lossy(&body));
    let detail = if preview.is_empty() { preview } else { format!(" {preview}") };
    status_err(context, registry, code, &detail)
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
/// `GET` of a manifest or blob succeeds with exactly 200: Stack never sends `Range`, so a 206 is
/// only part of the content, a 204 has none, and a 202 says the request was accepted but not
/// completed, whatever status text it carries; any of them would otherwise be taken for the
/// content (a tag resolving to the digest of empty bytes, a partial layer reported as a digest
/// mismatch). `HEAD` of a blob, which asks only whether it exists, also succeeds with exactly
/// 200: publishing skips a blob's upload only then, and any other final status means the upload
/// is attempted. Writes (`POST` and `PUT` of uploads and manifests) accept any 2xx, for
/// compatibility with registries that answer with another success than the spec's 202 or 201;
/// nothing is read from their bodies.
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
            StackError::new("bundle_invalid", format!("cannot extract layer: {}", shown_archive_display(&e)))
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
mod tests;

/// Signed URLs, credentials, archive names and compressed error bodies in diagnostics.
#[cfg(test)]
mod diagnostic_tests;
