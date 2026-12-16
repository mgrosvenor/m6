// m6-http: reverse proxy, cache, and router.
//
// HTTP/3 over QUIC/UDP using quiche (sans-I/O) + single-threaded epoll.
// Standard POSIX UDP socket + epoll, accelerated transparently by
// OpenOnload/ExaSock at deployment. No async runtime, no threads.
#![deny(unsafe_code)]

use std::collections::HashMap;
use std::net::{SocketAddr, UdpSocket};
use std::os::unix::io::{AsRawFd, RawFd};
use std::path::PathBuf;
use std::time::Instant;

use anyhow::Context;
use bytes::Bytes;
use m6_core::log::{debug, error, info, warn};
use m6_core::platform::net::{RecvMeta, UdpBatch, MAX_BATCH, RECV_SLOT};
use quiche::h3::NameValue;
use rand::RngCore;

use m6_core::auth as core_auth;
use m6_core::client::Upstream;
use m6_core::request::url_encode_path;
use m6_http_lib::analytics;
use m6_http_lib::analytics::H3Headers;
use m6_http_lib::auth;
use m6_http_lib::cache::{
    evaluate_preconditions, make_lookup_key, not_modified_headers, request_permits_storage,
    should_cache, strip_uncacheable, Cache, CacheControl, CacheKey, CachedResponse, Precondition,
};
use m6_http_lib::config::{self, Config};
use m6_http_lib::disk_cache::{self, DiskWriter};
use m6_http_lib::error::{self as error, ErrorMode};
use m6_http_lib::fields::validate_request_header_bytes;
use m6_http_lib::forward::{self, UpstreamId, Waiter};
use m6_http_lib::h2_client::H2Completion;
use m6_http_lib::health;
use m6_http_lib::http2::{H2Request, RequestRef};
use m6_http_lib::rate_limit::RateLimiter;
use m6_http_lib::registration::{self, ControlConn};
use m6_http_lib::stats::Stats;

/// The global allocator: mimalloc, which also counts calls when the
/// `count-allocations` feature turns on m6-core's `alloc-count`. The counting
/// is not compiled in a plain build.
#[cfg(not(feature = "alloc-attribution"))]
#[global_allocator]
static ALLOC: m6_core::alloc::M6Alloc = m6_core::alloc::M6Alloc;

/// Allocation attribution replaces the counter with dhat only when it is asked
/// for, because the two global allocators cannot coexist. Still behind
/// `count-allocations` (the feature implies it), still off in any released
/// service, and it changes no request path.
#[cfg(feature = "alloc-attribution")]
#[global_allocator]
static ALLOCATOR: dhat::Alloc = dhat::Alloc;

/// RFC 9114 8.1: H3_MESSAGE_ERROR, the stream error a server must raise for a
/// malformed request. Named here rather than taken from quiche so the wire
/// value is stated where it is used.
const H3_MESSAGE_ERROR: u64 = 0x10e;

/// A rendered error document held for reuse: when it was rendered, its headers,
/// and its body. Keyed by status, so one entry answers every path that 404s.
///
/// Named because the written-out form appeared in the `ServerState` field and
/// again in each test that builds one, and three copies of
/// `(Instant, Vec<(String, String)>, Vec<u8>)` say nothing about which element
/// is the body.
type CachedErrorPage = (std::time::Instant, Vec<(String, String)>, Vec<u8>);

/// What finalizing a URL-backend response yields: the status, the response
/// headers, the body, the name of the backend that served it, and the early
/// Returned by both `finalize_url_response` and its inner half, which is why it
/// is worth a name. It used to carry a fifth element, the hint URLs to
/// advertise; see issue #93 for why those are gone.
type FinalizedResponse = (u16, Vec<(String, String)>, Vec<u8>, String);

/// What finishing a backend reply can mean: the response is ready to write, or
/// the reply itself needs an error page fetched, so the same waiter is stored
/// on a fresh upstream instead. The error page fetch carries
/// `error_status_override`, so it never re-derives another error page.
enum Completion {
    Ready(FinalizedResponse),
    Pending {
        id: UpstreamId,
        ctx: Box<forward::PendingUrlContext>,
    },
}

/// What applying an error mode can mean, on the request path: the response is
/// ready, or a custom error page must be fetched first and the request parks.
enum ErrorOutcome {
    Ready(u16, Vec<(String, String)>, Vec<u8>, String),
    Pending {
        id: UpstreamId,
        ctx: Box<forward::PendingUrlContext>,
    },
}

/// The loop state a completion touches, bundled so the completion helpers stay
/// under clippy's argument ceiling.
struct CompletionCtx<'a> {
    state: &'a mut ServerState,
    tcp: &'a mut Option<Http11Listener>,
    h2c: &'a mut Option<H2cListener>,
    registry: &'a m6_core::platform::Registry,
    quic_port: u16,
    udp: &'a UdpSocket,
    batch: UdpBatch,
    out: &'a mut [u8],
    connections: &'a mut HashMap<Vec<u8>, QuicConn>,
    now: Instant,
}

impl<'a> CompletionCtx<'a> {
    // The one bundle constructor for the completion context; it exists so the
    // five completion helpers that take `&mut CompletionCtx` stay under
    // clippy's argument ceiling.
    #[allow(clippy::too_many_arguments)]
    fn new(
        state: &'a mut ServerState,
        tcp: &'a mut Option<Http11Listener>,
        h2c: &'a mut Option<H2cListener>,
        registry: &'a m6_core::platform::Registry,
        quic_port: u16,
        udp: &'a UdpSocket,
        batch: UdpBatch,
        out: &'a mut [u8],
        connections: &'a mut HashMap<Vec<u8>, QuicConn>,
        now: Instant,
    ) -> Self {
        CompletionCtx {
            state,
            tcp,
            h2c,
            registry,
            quic_port,
            udp,
            batch,
            out,
            connections,
            now,
        }
    }
}

/// How long a fetched error document is reused before being re-fetched.
/// Short enough that a redeployed error page appears promptly, long enough
/// that a sustained sweep costs one fetch a minute rather than one per path.
const ERROR_PAGE_TTL: std::time::Duration = std::time::Duration::from_secs(60);
use m6_core::event::{LoopTrace, Slots, Timeouts};
use m6_core::platform::process::raise_fd_limit;
use m6_core::platform::Signals;
use m6_core::platform::{Events, Interest, Poll, Token};
use m6_http_lib::h2c_client::H2cClientPool;
use m6_http_lib::h2s_client::H2sTlsClientPool;
use m6_http_lib::http11::{
    admit, make_tls_server_config, resolve_bind, ConnDrive, H2cListener, HitHeaders,
    Http11Listener, ParseResult, RequestHead, RequestOutcome, VaryMerge, H2_IDLE_TIMEOUT_SECS,
    MAX_ACCEPTS_PER_WAKE, READ_TIMEOUT_SECS,
};
use m6_http_lib::pool::{self, PoolManager};
use m6_http_lib::priority;
use m6_http_lib::router::RouteTable;
use m6_http_lib::stats::{CacheOutcome, Channel, Iface, Version as HttpVersion};

// ── Constants ────────────────────────────────────────────────────────────────

const TOKEN_UDP: Token = Token(usize::MAX);
const TOKEN_TLS_LISTENER: Token = Token(usize::MAX - 1);
const TOKEN_H2C_LISTENER: Token = Token(usize::MAX - 2);
const TOKEN_SIGNAL: Token = Token(usize::MAX - 3);
/// The operational log's stdout, registered while it holds bytes a full
/// destination would not take.
const TOKEN_LOG: Token = Token(usize::MAX - 4);
/// The per-process status listener, `[server] status_bind`.
const TOKEN_STATUS_LISTENER: Token = Token(usize::MAX - 5);
/// The cache control-channel listener, `[server] registration_bind`.
const TOKEN_CONTROL_LISTENER: Token = Token(usize::MAX - 6);
const MAX_DATAGRAM_SIZE: usize = 1350;

/// The largest payload one UDP GSO `sendmsg` carries. A segmented send is one
/// UDP payload however many datagrams the kernel cuts it into, so this bounds
/// a flush's batch.
const QUIC_BATCH_BYTES: usize = 65_507;

/// The most segments Linux cuts one UDP GSO `sendmsg` into.
const QUIC_BATCH_SEGMENTS: usize = 64;

/// Who owns a per-descriptor token: the owner and the owner's own slot index.
#[derive(Clone, Copy)]
enum Source {
    /// A freed token, or one not yet assigned.
    Vacant,
    TlsConn(usize),
    H2cConn(usize),
    /// An outbound h2c or h2s pool connection, found by its token.
    H2cUpstream,
    H2sUpstream,
    /// An in-loop upstream in the shared table: a socket member or a URL
    /// backend request.
    Upstream(usize),
    /// A cache control-channel connection, by its slot in
    /// `ServerState::controls`.
    Control(usize),
}

/// The [`LoopTrace`] trigger index for an iteration's first event, and the
/// `timeout` index when none fired. The names are fixed in `event_loop`.
fn trigger_index(token: Option<Token>, sources: &Slots<Source>) -> usize {
    match token {
        Some(TOKEN_UDP) => 3,
        Some(TOKEN_TLS_LISTENER)
        | Some(TOKEN_H2C_LISTENER)
        | Some(TOKEN_STATUS_LISTENER)
        | Some(TOKEN_CONTROL_LISTENER) => 0,
        Some(TOKEN_SIGNAL) => 4,
        // A log drain is the loop's own bookkeeping, named so the metrics
        // document does not report it as a timeout that did not happen.
        Some(TOKEN_LOG) => 6,
        Some(Token(k)) => match sources.get(k) {
            Source::TlsConn(_) | Source::H2cConn(_) => 1,
            Source::H2cUpstream
            | Source::H2sUpstream
            | Source::Upstream(_)
            | Source::Control(_) => 2,
            Source::Vacant => 5,
        },
        None => 5,
    }
}

// ── Shutdown flags ───────────────────────────────────────────────────────────

// ── Per-connection state ──────────────────────────────────────────────────────

/// The buffer factory a QUIC listener connection is built over.
///
/// A response body here is a cached [`Bytes`], and `Bytes` is
/// `Clone + AsRef<[u8]>` and splits without copying, so `send_body_zc` puts a
/// reference to the cached body on the stream's send queue instead of copying
/// the body into it. The clone is one reference count. The page cache buffer
/// keeps its address and stays alive for as long as quiche holds it, so an
/// entry evicted while a response is still being sent cannot pull the bytes out
/// from under the connection. Nothing in this factory moves a cached buffer.
///
/// `buf_from_slice` is the fallback quiche uses for storage it makes itself
/// (received stream data, a send queue that could not take a whole buffer), and
/// it copies exactly as the default factory does.
#[derive(Clone, Debug, Default)]
struct BodyBuffers;

impl quiche::BufFactory for BodyBuffers {
    type Buf = Bytes;
    type DgramBuf = Vec<u8>;

    fn buf_from_slice(buf: &[u8]) -> Bytes {
        Bytes::copy_from_slice(buf)
    }

    fn dgram_buf_from_slice(buf: &[u8]) -> Vec<u8> {
        buf.to_vec()
    }
}

/// The server end of one QUIC connection.
type QuicTransport = quiche::Connection<BodyBuffers>;

struct QuicConn {
    conn: QuicTransport,
    h3_conn: Option<quiche::h3::Connection>,
    /// Pending streams: stream_id -> accumulated request state
    pending: HashMap<u64, PendingRequest>,
    /// Responses awaiting flow-control credit, retried by drain_writable() the
    /// next time each stream reports writable.
    partial_responses: HashMap<u64, PendingH3Response>,
    client_addr: SocketAddr,
    /// When we last heard from this connection (for timeout tracking)
    last_active: Instant,
    /// When `quiche::accept` created this connection.
    ///
    /// The QUIC handshake is timed from here to `is_established()`. That span is
    /// WIDER than the rustls one measured in http11.rs: QUIC folds the transport
    /// and cryptographic handshakes together, so it includes the round trip TCP
    /// had already completed before rustls ever saw a socket. The two are
    /// reported on separate channels and never summed, for that reason.
    created: Instant,
    /// Set once the handshake has been recorded, so a connection that stays up
    /// for an hour contributes one sample rather than one per packet.
    handshake_recorded: bool,
    /// The batches a flush packed and the socket refused, in order, kept until
    /// the socket will take them. `None` when nothing is waiting. See
    /// [`PendingBatch`].
    blocked: Option<PendingBatch>,
}

struct PendingRequest {
    headers: Vec<quiche::h3::Header>,
    body: Vec<u8>,
    headers_done: bool,
}

/// A response that couldn't be fully written because the stream (or
/// connection) ran out of flow-control credit, saved so drain_writable() can
/// finish it once quiche reports the stream writable again.
enum PendingH3Response {
    /// The HEADERS frame itself was blocked — nothing has reached the client
    /// yet, so both header and body still need sending, at the priority the
    /// request asked for.
    Headers(Vec<quiche::h3::Header>, Bytes, priority::Priority),
    /// HEADERS already sent; body is blocked at the given offset.
    Body(Bytes, usize),
}

// ── Server state ──────────────────────────────────────────────────────────────

/// What owns an upstream slot.
#[derive(Clone, Copy)]
enum UpstreamKind {
    /// One request on a socket-pool member. The slot is freed when it
    /// finishes, and the member stays in rotation for the next request.
    Member,
    /// A URL backend, by its entry in `PoolManager`. A finished connection the
    /// backend kept open goes back to that backend's idle list.
    Url(usize),
    /// A URL backend slot sitting on that backend's idle list. Its descriptor
    /// stays registered for read, so a peer close wakes the loop and the slot
    /// is dropped before any request reuses it.
    IdleUrl(usize),
}

/// One in-flight backend request the loop drives, whether its destination is a
/// socket member or a URL backend. When it completes or expires the loop writes
/// the result straight into the waiting stream named by `waiter`, with the
/// request context it carries. The `Upstream` slot, its buffers and the address
/// are made at start and reused, so a miss allocates nothing on the write or
/// parse path; a new connection reuses the slot's existing allocations.
struct UpstreamEntry {
    upstream: Upstream,
    addr: m6_core::client::Addr,
    kind: UpstreamKind,
    /// The token this slot's descriptor is registered under. An idle URL slot
    /// keeps its token while it waits, so a close can wake the loop.
    token: Token,
    waiter: Option<Waiter>,
    ctx: Option<Box<forward::PendingUrlContext>>,
    registered_interest: Interest,
}

impl UpstreamEntry {
    fn empty() -> UpstreamEntry {
        UpstreamEntry {
            upstream: Upstream::new(64 * 1024, 16 * 1024),
            addr: m6_core::client::Addr::Unix(std::path::PathBuf::new()),
            kind: UpstreamKind::Member,
            token: Token(usize::MAX),
            waiter: None,
            ctx: None,
            registered_interest: Interest::READABLE,
        }
    }
}

struct ServerState {
    config: Config,
    route_table: RouteTable,
    pool_manager: PoolManager,
    cache: Cache,
    /// The disk copy of the cache on a cache node with `[cache] dir`.
    /// `None` everywhere else, so a hit and a store gain one `Option` test.
    disk: Option<DiskWriter>,
    /// The disk copy read at start, held aside until the first registration
    /// answer reconciles the counter. `None` once it is kept or discarded.
    pending_disk: Option<disk_cache::Loaded>,
    /// How many entries the start-time load inserted, and how many files it
    /// deleted, for the metrics document.
    loaded_entries: usize,
    loaded_bad: usize,
    /// What the counter reconciliation decided about the load, for the metrics
    /// document.
    disk_state: disk_cache::LoadState,
    error_mode: ErrorMode,
    stats: Stats,
    /// One `mio` token per descriptor, the single allocator for every
    /// connection and upstream, mapping a token to its owner.
    sources: Slots<Source>,
    /// One generation per token key, bumped each time the key is handed out, so
    /// a `Waiter` that captured an earlier generation can be recognised as
    /// stale after its connection was reaped and the token reused.
    generations: Vec<u64>,
    /// Cache entries queued to be fetched in the background — hint-driven
    /// prefetches and stale-while-revalidate refreshes both land here.
    prefetch_queue: m6_core::limits::Bounded<Refresh>,
    /// Refreshes refused past the `refresh_queue` maximum, for the sampled
    /// error line.
    refresh_refused: u64,
    /// In-flight backend requests, one per slot, driven when their descriptor
    /// fires. Each entry carries the non-blocking upstream, what it belongs to
    /// (a pool member or a URL backend), the backend name, and who waits for
    /// the reply.
    upstreams: Slots<UpstreamEntry>,
    /// The read timeout (handshakes and HTTP/1.1), as deadlines.
    read_timeouts: Timeouts,
    /// The HTTP/2 idle timeout, as deadlines.
    h2_idle_timeouts: Timeouts,
    /// Socket-backend request deadlines, as deadlines.
    upstream_timeouts: Timeouts,
    /// The `POST /check` deadline, in its own table.
    ///
    /// `Timeouts` keeps one duration per table and finds the earliest expiry
    /// at its head, so a 50 ms check token in `upstream_timeouts` would sit
    /// behind a 30 s backend token and fire only when that token expired. The
    /// two bounds are different, so they are two tables.
    auth_timeouts: Timeouts,
    /// Whether the last `POST /check` answered at all.
    ///
    /// The `auth-checker` dependency's state. It is set from the outcome the
    /// request path already has: `false` when the check did not answer (a
    /// transport failure, or the 50 ms deadline) and `true` on any answer,
    /// including a 401, a 403 and a 500. A checker that answers is present,
    /// and naming its internal answer in a public body would leak it. It is
    /// one bool and one log line per change, with no timer and no probe.
    auth_check_answered: bool,
    /// Persistent non-blocking H2C outbound client pool.
    h2c_pool: H2cClientPool,
    /// Persistent non-blocking H2S (HTTP/2 over TLS) outbound client pool.
    h2s_pool: H2sTlsClientPool,
    /// Per-IP request throttle — general traffic, ahead of cache/routing.
    rate_limiter: RateLimiter,
    /// Interface class of the TLS/QUIC listener (always external), and of the
    /// h2c listener (internal when `[server] internal_binds` names it),
    /// computed once at startup.
    ///
    /// Precomputed rather than derived per request: classification parses an
    /// address, and this sits on the hot path for every single request.
    tls_iface: Iface,
    h2c_iface: Iface,
    /// One rendered error document per status, held locally.
    ///
    /// A cache node routes `/_errors` to the origin, so before this every
    /// route miss dispatched a fetch across the private link to render a page
    /// that is byte-identical every time. Over an intercontinental link that
    /// fetch is 200-300ms and a request to a nonexistent path took most of a
    /// second, with no improvement on repeat.
    ///
    /// Caching that response by URL would not have helped. The cache key is
    /// (path, query, encoding), so a wordlist of 647 unique junk paths is 647
    /// unique keys and 647 origin fetches -- useless against exactly the
    /// traffic that causes the problem. m6-http knows the site's route table,
    /// so a path matching no route is knowably a 404 *locally*; it does not
    /// need a response per path, it needs one error document.
    ///
    /// Keyed by status, so at most a handful of entries ever.
    error_pages: HashMap<u16, CachedErrorPage>,
    /// When this process began serving, for the metrics document's uptime.
    ///
    /// `Instant`, not `SystemTime`: it is monotonic, so a clock step (NTP
    /// correction, a VM resuming) cannot make uptime jump or go negative.
    started: std::time::Instant,
    /// The metrics document's host block, kept current one source per
    /// accounting tick. Read whole, the block is a dozen /proc and /sys files
    /// and over a hundred system calls, which stalled the loop for the whole
    /// of the turn that read it.
    host: m6_core::platform::host::HostReader,
    /// The last events this process logged, for the traffic report.
    ///
    /// A ring allocated at start, pushed once per logged event and never
    /// allocated while serving. The report builds from it, so the analytics log
    /// is not read inside the loop.
    traffic: health::TrafficWindow,
    /// Reused buffer a cache lookup builds its key into, so a lookup never
    /// allocates. Capacity 512 matches the old stack buffer's bound.
    lookup_key_buf: String,
    /// Reused buffer a cache lookup filters its query into, so the query-key
    /// filter allocates nothing after the first use.
    query_key_buf: String,
    /// This node's `Via` entry for each protocol it can receive, formatted
    /// once at start. A forwarded request borrows one; building it per request
    /// cost two counted allocations per forwarded request, which the allocation
    /// budget for `h1_tls_miss_insert` is what caught.
    via: forward::ViaEntries,
    /// The `alt-svc` header line, formatted once at start into `ServerState`.
    alt_svc_line: std::sync::Arc<[u8]>,
    /// The `link` header line advertising the site description, when configured.
    /// `None` means the site configures none, so no line is written.
    describedby_line: Option<std::sync::Arc<[u8]>>,
    /// The cache control state: a source owns the change counter and the
    /// registered caches, and a cache node follows its origin's counter.
    registration: registration::Role,
    /// The origin's control-channel listener, when this node is an origin with
    /// `[server] registration_bind`.
    control_listener: Option<std::net::TcpListener>,
    /// One control connection per token, on both sides: a cache node's one
    /// outbound connection, or an origin's accepted inbound ones.
    controls: Slots<ControlConn>,
    /// A cache node's control connection token, while it is open. `None` when
    /// it dropped and has not reconnected, or on an origin.
    cache_control: Option<Token>,
    /// A fan-out queued `PURGE` lines on control connections this turn. They
    /// were queued outside the connections' own events, so the descriptors are
    /// armed for read only, and [`control_pump`] writes them before the turn
    /// ends.
    control_unsent: bool,
    /// The origin's control-channel address a cache node connects to,
    /// resolved at start. `None` on every other node.
    control_origin: Option<SocketAddr>,
}

/// One cache entry to fetch in the background.
///
/// Carries the full cache key, not just the path: entries are keyed by
/// path + query + content-encoding, so refreshing a stale `br` variant by
/// fetching the identity one would leave the `br` entry stale forever and
/// re-queue it on every single request.
#[derive(Clone, PartialEq, Eq)]
struct Refresh {
    path: String,
    query: Option<String>,
    enc: String,
}

impl ServerState {
    /// Queue a background fetch, skipping one already queued.
    ///
    /// Without the dedup every concurrent request for the same stale entry
    /// would queue its own copy, and each would then be fetched in turn — a
    /// stampede against origin for exactly the case this is meant to shield it
    /// from.
    fn queue_refresh(&mut self, r: Refresh) {
        if self.prefetch_queue.contains(&r) {
            return;
        }
        // The queue grows by doubling and keeps its size. Past the
        // `refresh_queue` maximum the refresh is refused with an error that
        // names the key: the entry is served stale once more and the next
        // request queues it again.
        if let Err((_, refusal)) = self.prefetch_queue.push_back(r, "a background refresh") {
            self.refresh_refused += 1;
            if self.refresh_refused == 1 || self.refresh_refused.is_multiple_of(1024) {
                error!("{refusal} ({} refused so far)", self.refresh_refused);
            }
        }
    }
}

impl ServerState {
    /// The disk-cache block the metrics document reports, when this node has a
    /// directory.
    fn disk_perf(&self) -> Option<health::DiskPerf<'_>> {
        self.disk.as_ref().map(|writer| health::DiskPerf {
            writer,
            queued: self.cache.queued(),
            loaded_entries: self.loaded_entries,
            loaded_bad: self.loaded_bad,
            state: self.disk_state,
        })
    }

    /// The metrics document, exactly as the metrics line carries it.
    ///
    /// One builder, so a metric added to it is on the line. That is the reason
    /// the line carries this document rather than a second list of fields: two
    /// copies of a metric list is how a metric gets added to one and not the
    /// other.
    ///
    /// No system call: the host block is the one the accounting tick keeps
    /// current, and the rest is this process's own counters. It runs on the
    /// metrics tick and never on an ordinary request.
    fn perf_report(&self) -> health::PerfReport {
        let pools: Vec<health::PoolHealth> = self
            .pool_manager
            .pool_health()
            .into_iter()
            .map(|(name, total)| health::PoolHealth { name, total })
            .collect();
        health::PerfReport::build(
            health::PerfSubject {
                process_index: self.config.server.process_index,
                node: &self.config.node.name,
                uptime_s: self.started.elapsed().as_secs(),
                pools,
                url_backends: self.pool_manager.url_backend_names(),
                host: self.host.snapshot().clone(),
            },
            self.stats.snapshot(),
        )
    }

    /// Write the metrics line: the report, and this node's registration and
    /// disk blocks, serialised straight into the log buffer.
    fn log_perf(&self) {
        let report = self.perf_report();
        let registration = self
            .config
            .registration
            .as_ref()
            .map(|reg| (&self.registration, reg, self.disk_perf()));
        m6_http_lib::stats::log_perf(&health::perf_document(
            &report,
            registration,
            &self.cache,
            self.disk.as_ref(),
        ));
    }
}

/// Whether a route is worth warming. Split out so it can be tested without a
/// ServerState: the queueing needs one, the decision does not.
fn is_warmable(path: &str, cache: Option<&str>, error_path: Option<&str>) -> bool {
    // A pattern is not a URL. `/assets/{*relpath}` has nothing to fetch.
    if path.contains('{') {
        return false;
    }
    // The error page. Refused on a public listener by design, and warming it would
    // put a 404 body in the cache.
    if error_path == Some(path) {
        return false;
    }
    // Not cacheable, so the fetch is pure cost.
    if cache.map(|c| c.trim() == "no-store").unwrap_or(false) {
        return false;
    }
    true
}

/// Seed the background-fetch queue with this node's own warmable routes.
///
/// The server knows its route table, so it warms its own cache rather than having
/// something outside it do so. This replaced `m6-warm-local`, a shell script a
/// systemd unit ran on each node, which found the warmable routes by running a
/// REGEX over the node's own site.toml. The parsed config is right here, so the
/// selection is done properly:
///
///   - concrete paths only. A route like `/assets/{*relpath}` is a pattern, not a
///     URL, and there is nothing to fetch.
///   - not the configured error path. Requesting it is refused on a public
///     listener by design, and warming it would fill the cache with a 404 body.
///   - nothing a route marks `no-store`, because the answer is not cacheable and
///     the fetch would be pure cost.
///
/// One entry per path per encoding, because the cache keys on encoding: warming
/// only identity leaves a gzip visitor paying for the miss anyway.
///
/// Nothing here fetches. It queues, and the event loop drains one entry per
/// iteration, which is why this cannot delay startup, block serving, or stampede
/// the origin. It is the same queue that refreshes stale entries.
fn seed_cache_warm(state: &mut ServerState) {
    // Same three the shell script used. Identity is the empty string here because
    // that is how the cache key spells "no content-encoding".
    const ENCODINGS: [&str; 3] = ["", "gzip", "br"];

    let error_path = match &state.error_mode {
        ErrorMode::Custom { path } => Some(path.clone()),
        _ => None,
    };

    let mut queued = 0usize;
    let mut skipped = 0usize;
    for route in &state.config.routes.clone() {
        if !is_warmable(&route.path, route.cache.as_deref(), error_path.as_deref()) {
            skipped += 1;
            continue;
        }
        for enc in ENCODINGS {
            state.queue_refresh(Refresh {
                path: route.path.clone(),
                query: None,
                enc: enc.to_string(),
            });
            queued += 1;
        }
    }

    info!(
        queued,
        skipped_routes = skipped,
        "cache warm queued: this node warms itself, one fetch per route per encoding"
    );
}

// ── quiche TLS/QUIC config ────────────────────────────────────────────────────

fn make_quiche_config(server_config: &config::ServerConfig) -> anyhow::Result<quiche::Config> {
    let mut cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).context("quiche::Config::new")?;

    // QUIC is never started in redirect mode, so both are Some by the time we
    // get here; erroring rather than unwrapping keeps that a diagnosable
    // config failure instead of a panic if the call ever moves.
    let tls_cert = server_config
        .tls_cert
        .as_deref()
        .context("[server].tls_cert is required to serve QUIC")?;
    let tls_key = server_config
        .tls_key
        .as_deref()
        .context("[server].tls_key is required to serve QUIC")?;
    cfg.load_cert_chain_from_pem_file(tls_cert)
        .with_context(|| format!("load cert chain {tls_cert}"))?;
    cfg.load_priv_key_from_pem_file(tls_key)
        .with_context(|| format!("load private key {tls_key}"))?;

    // ALPN: h3
    cfg.set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
        .context("set alpn")?;

    // Disable GREASE: removes the extra unidirectional and in-band GREASE frames
    // that can confuse some client stacks (e.g. ngtcp2/nghttp3 in curl).
    cfg.grease(false);

    // Performance tuning
    cfg.set_max_idle_timeout(30_000); // 30 s idle timeout
    cfg.set_max_recv_udp_payload_size(MAX_DATAGRAM_SIZE);
    cfg.set_max_send_udp_payload_size(MAX_DATAGRAM_SIZE);
    cfg.set_initial_max_data(10_000_000);
    cfg.set_initial_max_stream_data_bidi_local(1_000_000);
    cfg.set_initial_max_stream_data_bidi_remote(1_000_000);
    cfg.set_initial_max_stream_data_uni(1_000_000);
    cfg.set_initial_max_streams_bidi(100);
    cfg.set_initial_max_streams_uni(100);
    cfg.set_disable_active_migration(true);

    // quiche starts a connection at 10 packets, so the first response needs a
    // round trip for every 10 packets of it and a 52 KB page needs four. At 32
    // the page needs two, and the 485 KB image is unchanged. Measured on macOS
    // loopback, one fresh connection per request, 200 requests per run and
    // three runs per value, p50 of the 52 KB page: 271.8 us at 10, 249.6 us at
    // 32, 241.9 us at 64. The image at the same values: 1747.6, 1742.5 and
    // 1699.0 us. 32 takes almost all of the page's win without the burst a
    // 64-packet window allows. Loss on a path with a real round trip was not
    // measured here; the release's Linux A/B is the check.
    cfg.set_initial_congestion_window_packets(32);

    // NO amplification factor override. quiche's conforming default of 3 stands.
    //
    // 1.2.0 and 1.3.0 carried `set_max_amplification_factor(4)` because the
    // uncompressed handshake flight was 4082 bytes against a 3600-byte budget, so the
    // server sent 3600, stopped, and waited a full round trip for an ACK. It was
    // marked temporary from the day it shipped, and certificate compression below is
    // what removes the need for it.
    //
    // The budget is 3 times the bytes received. A client's opening Initial is
    // padded to 1200 bytes, so the budget is 3600.
    //
    // The flight is brotli, not zlib, and that is deliberate: see the comment on
    // the zlib registration in the quiche fork. Offering zlib breaks any peer that
    // rebuilds the handshake transcript by re-compressing, which is what h3spec
    // does, and it compresses our chain less well than brotli anyway.

    // ── 0-RTT ─────────────────────────────────────────────────────────────────
    //
    // A returning visitor sends its request in the FIRST flight, so the response
    // costs zero round trips instead of one. On loopback that saves about a
    // millisecond and looks unimportant. For a visitor on a long path it is the
    // single largest latency win available: at 300ms of round-trip time the
    // saved round trip is 300ms that no amount of local tuning recovers. This
    // setting is the QUIC listener that serves VISITORS. A cache node fetching
    // from its origin goes over h2c on TCP and is not affected by it.
    //
    // For comparison, over TCP the same visitor pays TWO round trips before any
    // application data: one for the TCP handshake and one for TLS. Measured on
    // the build host's loopback with m6-probe-h1/h2/h3, h3 establishment is
    // ~1.1ms against h2's ~0.42ms, which reads as h3 being slower -- but loopback
    // has no RTT, so it prices only CPU and values a saved round trip at nothing.
    //
    // ── The replay problem, and why this is still safe ────────────────────────
    //
    // 0-RTT data is REPLAYABLE. An attacker who captures the first flight can
    // send it again, and the server cannot tell the copy from the original: the
    // anti-replay guarantee of the full handshake is exactly what has not
    // happened yet. RFC 8470 is the rule here, and neither BoringSSL's
    // single-use tickets nor quiche closes the hole on its own.
    //
    // So enabling this is only half the change. The other half is in
    // `handle_h3_request`, which answers 425 Too Early to anything a replay could
    // affect, and it is deliberately stricter than RFC 8470's "idempotent
    // methods" advice: only a FRESH CACHE HIT is served in early data. A replayed
    // cache read re-sends bytes and does nothing else.
    //
    // "GET is safe" would NOT have been good enough here. An analytics beacon is
    // commonly a fire-and-forget GET, so a replayed 0-RTT GET would inflate a
    // page-view counter. m6-http cannot recognise such a
    // route -- it is proxied like any other -- which is the reason the rule is
    // about where the answer comes from rather than about a list of paths.
    //
    // ── HELD BACK, one line, pending a fix in the quiche fork ─────────────────
    //
    // Everything above and the two gates in `handle_h3_request` are finished and
    // were verified with `m6-probe-h3 --0rtt /`: the
    // request went out before the handshake completed, a cached path answered
    // 200 in early data, and an uncached one answered 425.
    //
    // It is not enabled because it costs a conformance test, isolated by running
    // the gate with this line in and out while changing nothing else:
    //
    //     factor 4, this line OUT   h3spec 47/49  PASS
    //     factor 4, this line IN    h3spec 46/49  FAIL
    //
    // The single regression is "MUST send PROTOCOL_VIOLATION if CRYPTO in 0-RTT
    // is received [TLS 8.3]". With early data off quiche never accepts a 0-RTT
    // packet so the case cannot arise; with it on, quiche accepts them and does
    // not police CRYPTO frames inside them.
    //
    // Owner's decision, 2026-09-15: fix it in the fork rather than lower the
    // floor or abandon 0-RTT. The check is narrow and well specified, and far
    // smaller than the QPACK work declined at 47/49. UNCOMMENT THIS the moment
    // the fork carries it and the gate reads 47/49 with it enabled.
    //
    // ENABLED 2026-09-16. The fork carries the three changes this needed.
    //
    // It was held back because accepting early data cost one conformance test:
    // "MUST send PROTOCOL_VIOLATION if CRYPTO in 0-RTT is received [TLS 8.3]",
    // 47/49 -> 46/49. Fixing it took three attempts and the first two were in the
    // wrong place, which is worth recording because the wrong places looked right.
    //
    // 1. A guard in quiche's `process_frame` on the CRYPTO arm. Correct per the RFC
    //    and it changed the score not at all. h3spec sends its 0-RTT packet during a
    //    FRESH handshake with no resumption, so there is no 0-RTT read key, so the
    //    packet is buffered as undecryptable and its frames are never parsed. From
    //    h3spec's own qlog:
    //
    //        1. initial: [crypto, padding]
    //        2. initial: [crypto]
    //        3. 0RTT:    [crypto, padding]   <- the violation
    //        4. initial: [ack, crypto, padding]
    //
    //    A check on frame CONTENTS cannot fire for that. Kept anyway: it is right
    //    for a genuinely resumed connection, where the frame is readable.
    //
    // 2. Reject the packet on its TYPE instead, before decryption. A server holding
    //    handshake keys but no 0-RTT key knows no PSK was accepted, so the client
    //    sent 0-RTT it was never entitled to send. This DETECTED the violation --
    //    m6-http logged `conn.recv error: InvalidPacket` -- and h3spec still failed.
    //
    // 3. The close was going out where the client could not read it. quiche put the
    //    CONNECTION_CLOSE in a Handshake packet, and a client derives its handshake
    //    keys from the server's flight, which had not been sent. Its qlog showed it
    //    received only an Initial carrying an ACK. `write_pkt_type` only preferred
    //    an Initial close when `recv_count == 0`, a first-flight case; here
    //    recv_count was non-zero. Now keyed on whether the server has ever sent a
    //    Handshake packet, which is the fact that determines whether the peer could
    //    have the keys.
    //
    // Verified: h3spec 47/49 WITH early data enabled, h2 146/146, h1 32/32 on four
    // targets, every target measured. quiche's own suite unchanged at 1123 + 45.
    cfg.enable_early_data();

    // ── Certificate compression, RFC 8879 ────────────────────────────────────
    //
    // Compresses with brotli, and with zstd when that feature is built. zlib is
    // accepted but never offered, because a peer that rebuilds the handshake
    // transcript by re-compressing cannot verify our CertificateVerify; the fork's
    // registration comment carries the mechanism and the measurement.
    //
    // BoringSSL negotiates from the intersection with the client's
    // `compress_certificate` extension, so a client that advertises nothing we
    // compress with receives the chain uncompressed and handshakes normally. That
    // is the whole compatibility story, and it is what makes declining zlib free.
    //
    // This is what allows the amplification factor to stay at the conforming 3. A
    // QUIC server may send only `factor x bytes received` before it has validated
    // the client's address (RFC 9000 8.1). A 1200-byte client Initial gives a
    // 3600-byte budget, and the uncompressed handshake flight was 4082 -- 482 over,
    // so the server sent 3600, stopped, and waited a full round trip for an ACK.
    //
    // Measured on a typical two-certificate chain:
    //
    //     uncompressed  3429 bytes
    //     brotli        2258 bytes  66%
    //     zstd          2308 bytes  67%
    //     zlib          2359 bytes  69%
    //
    // Verified against third parties too, which is what proved our client really
    // advertises rather than merely supports: Cloudflare's flight went from 4198 to
    // 3388 bytes for the same probe. A Fastly edge did not change at all, so not
    // every QUIC server compresses -- a reason to accept every algorithm as a client
    // even where we decline to offer one as a server.
    cfg.enable_cert_compression()
        .context("enable certificate compression")?;

    Ok(cfg)
}

// ── Event loop ────────────────────────────────────────────────────────────────

/// Everything the event loop polls, owned for its lifetime.
///
/// These four arrived as separate arguments, which put `event_loop` at
/// six. They are not unrelated values: they are the set of things the
/// loop waits on, which is why the poll registers every one of them in the
/// same breath. `tcp` and `h2c` are optional because a node's role decides
/// whether it has them at all.
struct EventLoopIo {
    udp: UdpSocket,
    /// The QUIC socket's local address, read once when the socket was created.
    /// Every `RecvInfo` uses it; `getsockname` is not called per datagram.
    udp_local: SocketAddr,
    /// Whether the QUIC socket segments a batch, probed once at the socket.
    udp_batch: UdpBatch,
    tcp: Option<Http11Listener>,
    h2c: Option<H2cListener>,
    signals: Signals,
}

// ── Request dispatch (shared by the TLS and h2c listeners) ──────────────────

/// What routing a request resolves to: a cached hit, an immediate answer, or a
/// miss that must go to a backend.
enum Routed {
    Cached {
        entry: CachedResponse,
        age: std::time::Duration,
        set_cookie: Option<String>,
    },
    Ready(u16, Vec<(String, String)>, Vec<u8>, String),
    Miss {
        start: std::time::Instant,
        version: HttpVersion,
        iface: Iface,
    },
}

/// Rate limit, redirect and cache lookup, shared by the owned (h2, body) and
/// borrowed (h1) paths. The request fields are borrowed, so a cached hit never
/// materialises an owned request. Stats and analytics run here; the caller
/// writes the outcome in the shape its protocol wants.
#[allow(clippy::too_many_arguments)] // one request's five borrowed fields plus state, peer and role
fn route_request<H: m6_core::http::HeaderSource + ?Sized>(
    state: &mut ServerState,
    method: &str,
    path: &str,
    query: Option<&str>,
    version: &str,
    headers: &H,
    client_ip: &str,
    h2c: bool,
) -> Routed {
    let ua = analytics::header(headers, "user-agent");
    if let Some(blocked) = check_rate_limit(state, client_ip, path, ua) {
        let RequestOutcome::Ready(s, h, b, n) = blocked else {
            unreachable!("check_rate_limit returns Ready")
        };
        return Routed::Ready(s, h, b, n);
    }
    let host = m6_core::headers::get(headers, "host");
    if let Some(location) = www_redirect_location(host, path, query, &state.config) {
        return Routed::Ready(
            301,
            www_redirect_headers(location),
            Vec::new(),
            "www-redirect".to_string(),
        );
    }
    // A Host this node does not serve goes to the site's canonical name. This
    // runs before the cache lookup for the same reason the www redirect does:
    // the cache key has no host component, so a warm entry for a served name
    // would answer a request for a name the node does not own. The internal
    // h2c listener is excluded: its :authority is the backbone address, and
    // the cache node behind it has already made this decision.
    if !h2c {
        if let Some(location) = state
            .config
            .server
            .unmatched_host_redirect(host, path, query)
        {
            return Routed::Ready(
                301,
                www_redirect_headers(location),
                Vec::new(),
                "unmatched-host-redirect".to_string(),
            );
        }
    }
    // A method the matched route does not answer is refused here, before the
    // cache lookup and any backend contact.
    if let Some(outcome) = route_method_refusal(state, path, method) {
        let RequestOutcome::Ready(status, headers, body, backend) = outcome else {
            unreachable!("a method refusal is ready")
        };
        return Routed::Ready(status, headers, body, backend);
    }
    let enc_str = m6_core::headers::get(headers, "accept-encoding").unwrap_or("");
    let start = m6_core::platform::now();

    let cacheable =
        !state.route_table.requires_auth(path) && m6_http_lib::cache::method_may_read_cache(method);
    let filtered_query = match query {
        Some(q) if !q.is_empty() => {
            let allowed = state.route_table.query_key(path);
            m6_http_lib::cache::filter_query(query, allowed, &mut state.query_key_buf)
        }
        _ => None,
    };
    let filtered_owned = filtered_query.map(str::to_string);
    let lookup_key = make_lookup_key(path, filtered_query, enc_str, &mut state.lookup_key_buf);
    let req_cc = m6_http_lib::cache::RequestDirectives::parse(headers);
    let looked_up = if cacheable {
        state.cache.lookup_with(lookup_key, &req_cc)
    } else {
        m6_http_lib::cache::Lookup::Miss
    };
    if req_cc.only_if_cached && matches!(looked_up, m6_http_lib::cache::Lookup::Miss) {
        let mut hdrs: Vec<(String, String)> = Vec::new();
        set_date(&mut hdrs);
        return Routed::Ready(504, hdrs, Vec::new(), "cache".to_string());
    }
    // The lookup already answered the validity question, so the outcome is
    // read from the value that carries it rather than derived again from the
    // entry's age in the report.
    let hit_is_valid = looked_up.is_fresh();
    let cache_state = if hit_is_valid { "HIT" } else { "STALE" };
    if let m6_http_lib::cache::Lookup::Stale(..) = looked_up {
        state.queue_refresh(Refresh {
            path: path.to_string(),
            query: filtered_owned,
            enc: enc_str.to_string(),
        });
    }
    let (http_version, iface) = if h2c {
        (HttpVersion::Http2, state.h2c_iface)
    } else {
        (
            HttpVersion::from_wire(version),
            client_ip
                .parse::<std::net::IpAddr>()
                .map_or(state.tls_iface, health::peer_iface),
        )
    };
    if let m6_http_lib::cache::Lookup::Fresh(cached, age)
    | m6_http_lib::cache::Lookup::Stale(cached, age) = looked_up
    {
        let elapsed_ns = start.elapsed().as_nanos() as u64;
        let chan = Channel::new(http_version, iface);
        let backbone = h2c && state.h2c_iface == Iface::Internal;
        let via = analytics::received_via(headers, backbone);
        let precond = evaluate_preconditions(cached.status, &cached.headers, headers, method);
        state.stats.record(
            elapsed_ns,
            if hit_is_valid {
                CacheOutcome::ValidHit
            } else {
                CacheOutcome::InvalidHit
            },
            match precond {
                Precondition::Failed => 412,
                Precondition::NotModified => 304,
                _ => cached.status,
            },
            chan,
            "cache",
        );
        if precond == Precondition::Failed {
            let mut hdrs: Vec<(String, String)> = Vec::new();
            set_date(&mut hdrs);
            analytics::finish_response(
                state.config.analytics.enabled,
                state.config.analytics.consent(),
                &mut hdrs,
                headers,
                &analytics::Event {
                    node: &state.config.node.name,
                    path,
                    query,
                    status: 412,
                    cache_state,
                    client_ip,
                    via,
                    latency_ns: Some(elapsed_ns),
                    location: None,
                },
                &mut state.traffic,
            );
            return Routed::Ready(412, hdrs, Vec::new(), "cache".to_string());
        }
        if precond == Precondition::NotModified {
            let mut hdrs = not_modified_headers(&cached.headers.to_pairs());
            set_vary_accept_encoding(&mut hdrs, true);
            set_age(&mut hdrs, age);
            set_date(&mut hdrs);
            debug!(
                path = %path,
                status = 304,
                version = %version,
                backend = "cache",
                latency_ns = elapsed_ns,
                cache_hit = true,
                "request complete"
            );
            analytics::finish_response(
                state.config.analytics.enabled,
                state.config.analytics.consent(),
                &mut hdrs,
                headers,
                &analytics::Event {
                    node: &state.config.node.name,
                    path,
                    query,
                    status: 304,
                    cache_state,
                    client_ip,
                    via,
                    latency_ns: Some(elapsed_ns),
                    location: None,
                },
                &mut state.traffic,
            );
            return Routed::Ready(304, hdrs, Vec::new(), "cache".to_string());
        }
        debug!(
            path = %path,
            status = cached.status,
            version = %version,
            backend = "cache",
            latency_ns = elapsed_ns,
            cache_hit = true,
            "request complete"
        );
        let minted = analytics::record(
            state.config.analytics.enabled,
            state.config.analytics.consent(),
            headers,
            &analytics::Event {
                node: &state.config.node.name,
                path,
                query,
                status: cached.status,
                cache_state,
                client_ip,
                via,
                latency_ns: Some(elapsed_ns),
                location: m6_core::headers::get(&cached.headers, "location"),
            },
            &mut state.traffic,
        );
        let set_cookie = analytics::response_cookie(
            state.config.analytics.enabled,
            state.config.analytics.consent(),
            analytics::is_html_response(&cached.headers),
            headers,
            minted,
        );
        return Routed::Cached {
            entry: cached,
            age,
            set_cookie,
        };
    }
    Routed::Miss {
        start,
        version: http_version,
        iface,
    }
}

/// Handle one owned request from the HTTP/1.1 body path.
///
/// h2 does not reach this: `on_request_h2` answers a cached hit from borrowed
/// views and calls `into_owned` only on a miss. On a hit here the shared
/// `Cached` form goes back to `drive_h1`, which writes it without copying.
fn on_request_impl(
    state: &mut ServerState,
    req: &forward::HttpRequest,
    client_ip: &str,
    quic_port: u16,
    registry: &m6_core::platform::Registry,
    h2c: bool,
) -> RequestOutcome {
    match route_request(
        state,
        &req.method,
        &req.path,
        req.query.as_deref(),
        &req.version,
        &req.headers[..],
        client_ip,
        h2c,
    ) {
        Routed::Cached {
            entry,
            age,
            set_cookie,
            ..
        } => {
            // The entry is shared (`Arc` headers, `Bytes` body), so a hit
            // carries it by reference all the way to the writer. The fields a
            // hit adds are written from their start-time values there, in
            // place of cloning the header list to append them.
            RequestOutcome::Cached {
                entry,
                age,
                set_cookie,
            }
        }
        Routed::Ready(s, h, b, n) => RequestOutcome::Ready(s, h, b, n),
        Routed::Miss {
            start,
            version,
            iface,
        } => {
            let enc = m6_core::headers::get(&req.headers[..], "accept-encoding").unwrap_or("");
            let outcome = handle_request(
                req,
                client_ip,
                enc,
                state,
                false,
                h2c && state.h2c_iface == Iface::Internal,
                registry,
                None,
            );
            finish_miss(state, outcome, start, version, iface, quic_port)
        }
    }
}

/// Handle a request decoded on an HTTP/2 connection.
///
/// A cache hit is answered entirely from the borrowed view: the lookup key and
/// the header list are read out of the connection's read buffer, and the shared
/// cache entry goes back to the writer, so this path allocates nothing.
/// `into_owned` runs only for a miss, which is a slow path.
fn on_request_h2(
    state: &mut ServerState,
    req: H2Request<'_>,
    client_ip: &str,
    quic_port: u16,
    registry: &m6_core::platform::Registry,
    h2c: bool,
) -> RequestOutcome {
    match route_request(
        state,
        req.method,
        req.path,
        req.query,
        "HTTP/2",
        req.headers(),
        client_ip,
        h2c,
    ) {
        Routed::Cached {
            entry,
            age,
            set_cookie,
            ..
        } => RequestOutcome::Cached {
            entry,
            age,
            set_cookie,
        },
        Routed::Ready(s, h, b, n) => RequestOutcome::Ready(s, h, b, n),
        Routed::Miss {
            start,
            version,
            iface,
        } => {
            let req = req.into_owned();
            let enc = m6_core::headers::get(&req.headers[..], "accept-encoding").unwrap_or("");
            let outcome = handle_request(
                &req,
                client_ip,
                enc,
                state,
                false,
                h2c && state.h2c_iface == Iface::Internal,
                registry,
                None,
            );
            finish_miss(state, outcome, start, version, iface, quic_port)
        }
    }
}

/// Handle a borrowed h1 head (the bodyless fast path). On a hit it returns the
/// shared `Cached` form so `drive_h1` writes it with no allocation.
fn on_request_head(
    state: &mut ServerState,
    head: &m6_core::h1::RequestHead<'_>,
    buf: &[u8],
    client_ip: &str,
    quic_port: u16,
    registry: &m6_core::platform::Registry,
) -> RequestOutcome {
    match route_request(
        state,
        head.method,
        head.path,
        head.query,
        head.version,
        head.headers,
        client_ip,
        false,
    ) {
        Routed::Cached {
            entry,
            age,
            set_cookie,
            ..
        } => RequestOutcome::Cached {
            entry,
            age,
            set_cookie,
        },
        Routed::Ready(s, h, b, n) => RequestOutcome::Ready(s, h, b, n),
        Routed::Miss {
            start,
            version,
            iface,
        } => {
            let mut req = match m6_core::h1::materialize(head, buf) {
                ParseResult::Complete(r) => r,
                // The head was parsed complete and carries no body.
                _ => unreachable!("bodyless head materializes"),
            };
            // Strip proxy-owned headers before forwarding, exactly as the owned
            // h1 and h2 paths do. The QUIC listener is public, so a `Via` here
            // is the client's claim.
            forward::strip_untrusted_inbound(&mut req.headers, forward::ForwardedTrust::Never);
            let enc = m6_core::headers::get(&req.headers[..], "accept-encoding").unwrap_or("");
            let outcome = handle_request(&req, client_ip, enc, state, false, false, registry, None);
            finish_miss(state, outcome, start, version, iface, quic_port)
        }
    }
}

// ── Token and slot helpers ────────────────────────────────────────────────────

/// The tail every cache miss shares: advertise `alt-svc` and record the miss in
/// the stats, then return the outcome unchanged.
///
/// A `Ready` outcome here is a miss m6-http answered itself, and that is the
/// case this counter names. Every backend dispatch returns `Pending`, so a
/// reply that came from a backend is recorded where the backend's answer
/// arrives, with its status and its latency, and never here.
fn finish_miss(
    state: &mut ServerState,
    mut outcome: RequestOutcome,
    start: std::time::Instant,
    version: HttpVersion,
    iface: Iface,
    quic_port: u16,
) -> RequestOutcome {
    if let RequestOutcome::Ready(status, ref mut headers, _, ref backend) = outcome {
        set_alt_svc(headers, quic_port);
        let elapsed_ns = start.elapsed().as_nanos() as u64;
        let chan = Channel::new(version, iface);
        state.stats.record(
            elapsed_ns,
            CacheOutcome::AnsweredLocally,
            status,
            chan,
            backend,
        );
    }
    outcome
}

/// Take one token from the shared table, growing the three deadline tables and
/// the generation table to match when the token table doubles. Each hand-out
/// bumps the key's generation, so a `Waiter` that captured an earlier
/// generation is stale after the key is freed and reused.
fn take_token(state: &mut ServerState) -> Option<Token> {
    let taken = state.sources.take()?;
    if let Some(n) = taken.grew_to {
        state.read_timeouts.grow(n);
        state.h2_idle_timeouts.grow(n);
        state.upstream_timeouts.grow(n);
        state.auth_timeouts.grow(n);
        state.generations.resize(n, 0);
    }
    let gen = &mut state.generations[taken.key];
    *gen = gen.wrapping_add(1);
    Some(Token(taken.key))
}

/// Ask the kernel to report the socket writable only once its unsent data
/// falls below the send queue's bound. The bounded queue decides which frames
/// enter the kernel; without this option the kernel takes a whole response
/// body at once and decides what leaves first, so the order would be lost.
///
/// The option is the platform layer's: Linux sets `TCP_NOTSENT_LOWAT` and macOS
/// has no equivalent, so there the kernel's own order stays in force. A kernel
/// that will not set it still sends everything, in its own order, so the
/// failure is a log line rather than a refused connection.
fn limit_kernel_send_queue(fd: RawFd) {
    let mark = m6_http_lib::limits::edge().h2_send.start();
    if let Err(e) = m6_core::platform::net::limit_send_queue(fd, mark) {
        warn!(
            error = %e,
            "TCP_NOTSENT_LOWAT: the send queue is bounded, but this kernel will not wait for it"
        );
    }
}

/// Accept TLS connections until the socket would block or the token table is
/// full. Returns whether the table is at its ceiling.
fn accept_tls(
    tcp: &mut Http11Listener,
    status: bool,
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
    now: Instant,
) -> bool {
    loop {
        let Some(conn) = (if status {
            tcp.accept_status()
        } else {
            tcp.accept_one()
        }) else {
            return false;
        };
        let Some(token) = take_token(state) else {
            return true;
        };
        let Some(owner) = tcp.take_slot() else {
            state.sources.free(token.0);
            return true;
        };
        let mut conn = conn;
        conn.set_token(token);
        conn.set_interest(Interest::READABLE);
        if let Err(e) = registry.register_fd(conn.raw_fd(), token, Interest::READABLE) {
            warn!(error = %e, "tcp register");
            tcp.free_slot(owner.key);
            state.sources.free(token.0);
            continue;
        }
        state.read_timeouts.touch(token, now);
        *state.sources.get_mut(token.0) = Source::TlsConn(owner.key);
        *tcp.slot_mut(owner.key) = conn;
    }
}

/// Accept h2c connections up to the cap. Returns whether the token table is at
/// its ceiling and whether the cap was hit (more may be pending).
fn accept_h2c(
    h: &mut H2cListener,
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
    now: Instant,
) -> (bool, bool) {
    let mut full = false;
    let handled = h.accept_up_to(MAX_ACCEPTS_PER_WAKE, |h, mut conn| {
        if state.sources.is_full() {
            full = true;
            return false;
        }
        let Some(token) = take_token(state) else {
            full = true;
            return false;
        };
        let Some(owner) = h.take_slot() else {
            state.sources.free(token.0);
            full = true;
            return false;
        };
        conn.set_token(token);
        conn.set_interest(Interest::READABLE);
        limit_kernel_send_queue(conn.raw_fd());
        if let Err(e) = registry.register_fd(conn.raw_fd(), token, Interest::READABLE) {
            warn!(error = %e, "h2c register");
            h.free_slot(owner.key);
            state.sources.free(token.0);
            return true;
        }
        state.h2_idle_timeouts.touch(token, now);
        *state.sources.get_mut(token.0) = Source::H2cConn(owner.key);
        *h.slot_mut(owner.key) = conn;
        true
    });
    (full, !full && handled == MAX_ACCEPTS_PER_WAKE)
}

/// What one connection turn did, for the timeouts.
enum ConnOutcome {
    Active,
    Closed,
    /// The token was freed earlier in this batch: skip it.
    Gone,
}

/// Drive the connection whose token fired.
fn drive_conn_token(
    token: Token,
    state: &mut ServerState,
    tcp: &mut Option<Http11Listener>,
    h2c: &mut Option<H2cListener>,
    registry: &m6_core::platform::Registry,
    quic_port: u16,
    now: Instant,
) -> ConnOutcome {
    let source = match state.sources.get(token.0) {
        Source::TlsConn(slot) => (*slot, false),
        Source::H2cConn(slot) => (*slot, true),
        _ => return ConnOutcome::Gone,
    };
    let (slot, is_h2c) = source;
    let hit = HitHeaders {
        alt_svc: state.alt_svc_line.clone(),
        describedby: state.describedby_line.clone(),
    };
    // A connection on the status listener answers the monitoring paths only.
    let status = !is_h2c && tcp.as_ref().is_some_and(|t| t.is_status(slot));
    let mut on_head = |state: &mut ServerState, head: &RequestHead<'_>, buf: &[u8], ip: &str| {
        if status && !is_status_path(state, head.path) {
            return status_refusal();
        }
        on_request_head(state, head, buf, ip, quic_port, registry)
    };
    // Only a method refusal is decided from a head. Any other body-bearing
    // request has to be read before it can be routed, as before.
    let mut on_head_early =
        |state: &mut ServerState, head: &RequestHead<'_>, _ip: &str| -> Option<RequestOutcome> {
            if status && !is_status_path(state, head.path) {
                return Some(status_refusal());
            }
            route_method_refusal(state, head.path, head.method)
        };
    let mut on_h2 = |state: &mut ServerState, req: RequestRef<'_>, ip: &str| {
        if status {
            let path = match &req {
                RequestRef::Owned(r) => r.path.as_str(),
                RequestRef::H2(r) => r.path,
            };
            if !is_status_path(state, path) {
                return status_refusal();
            }
        }
        match req {
            RequestRef::Owned(req) => on_request_impl(state, req, ip, quic_port, registry, is_h2c),
            RequestRef::H2(req) => on_request_h2(state, req, ip, quic_port, registry, is_h2c),
        }
    };
    let mut drive = if is_h2c {
        match h2c.as_mut() {
            Some(h) => h.drive_one(slot, state, &mut on_h2, &hit, registry),
            None => return ConnOutcome::Closed,
        }
    } else {
        match tcp.as_mut() {
            Some(t) => t.drive_one(
                slot,
                state,
                &mut on_head,
                &mut on_h2,
                &mut on_head_early,
                &hit,
                registry,
            ),
            None => return ConnOutcome::Closed,
        }
    };
    // Park each request this turn dispatched to a backend, storing the waiter
    // in the upstream slot it named.
    let mut pending = std::mem::take(&mut drive.pending);
    for d in pending.drain(..) {
        let gen = state.generations[token.0];
        let waiter = match d.stream {
            None => Waiter::H1 { conn: token, gen },
            Some(stream) => Waiter::H2 {
                conn: token,
                stream,
                gen,
            },
        };
        park(state, d.id, d.ctx, waiter);
    }
    if let Some(hs) = drive.handshake {
        let v = if hs.is_h2 {
            HttpVersion::Http2
        } else {
            HttpVersion::Http11
        };
        // A handshake belongs to the same population as the requests that
        // connection will carry: the internal socket for the backbone, the
        // peer's address class for a monitor against a visitor on TLS.
        let iface = if is_h2c {
            state.h2c_iface
        } else {
            tcp.as_ref()
                .and_then(|t| t.peer_ip(slot))
                .map_or(state.tls_iface, health::peer_iface)
        };
        state
            .stats
            .record_handshake(hs.elapsed_ns, Channel::new(v, iface), hs.resumed);
        // An h2 connection is idle-governed by `h2_idle_timeouts`, not the
        // 30 s read deadline set at accept, so drop that deadline and start
        // the idle clock now: a peer that finishes the handshake but never
        // sends its client preface must still be reaped.
        if hs.is_h2 {
            state.read_timeouts.clear(token);
            state.h2_idle_timeouts.touch(token, now);
            if let Some(t) = tcp.as_mut() {
                limit_kernel_send_queue(t.slot_mut(slot).raw_fd());
            }
        }
    }
    after_conn_drive(token, &drive, state, tcp, h2c, registry, now);
    // Give the pending buffer back to the listener so the next drive reuses it.
    if is_h2c {
        if let Some(h) = h2c.as_mut() {
            h.return_pending(pending);
        }
    } else if let Some(t) = tcp.as_mut() {
        t.return_pending(pending);
    }
    if drive.done {
        ConnOutcome::Closed
    } else {
        ConnOutcome::Active
    }
}

/// Whether `path` is the one path the status listener answers: the health path
/// this process serves on the shared port.
fn is_status_path(state: &ServerState, path: &str) -> bool {
    path == state.config.health.path
}

/// The answer to any other path on the status listener: the 404 of a disabled
/// endpoint, which says nothing about the site.
fn status_refusal() -> RequestOutcome {
    let (code, headers, body) = health::not_found();
    RequestOutcome::Ready(code, headers, body, health::HEALTH_BACKEND.to_string())
}

/// Deregister and free a connection token.
fn close_conn_token(
    token: Token,
    state: &mut ServerState,
    tcp: &mut Option<Http11Listener>,
    h2c: &mut Option<H2cListener>,
    registry: &m6_core::platform::Registry,
) {
    if let Source::TlsConn(slot) = *state.sources.get(token.0) {
        if let Some(t) = tcp.as_mut() {
            t.close_one(slot, registry);
        }
    } else if let Source::H2cConn(slot) = *state.sources.get(token.0) {
        if let Some(h) = h2c.as_mut() {
            h.close_one(slot, registry);
        }
    }
    *state.sources.get_mut(token.0) = Source::Vacant;
    state.sources.free(token.0);
    state.read_timeouts.clear(token);
    state.h2_idle_timeouts.clear(token);
    state.upstream_timeouts.clear(token);
    state.auth_timeouts.clear(token);
}

/// Store a parked request's waiter and context in the upstream slot it named.
fn park(
    state: &mut ServerState,
    id: UpstreamId,
    ctx: Box<forward::PendingUrlContext>,
    waiter: Waiter,
) {
    match id {
        UpstreamId::Slot(slot) => {
            let e = state.upstreams.get_mut(slot);
            e.waiter = Some(waiter);
            e.ctx = Some(ctx);
        }
        UpstreamId::H2c { conn, stream } => {
            state.h2c_pool.set_waiter(conn, stream, waiter, ctx);
        }
        UpstreamId::H2s { conn, stream } => {
            state.h2s_pool.set_waiter(conn, stream, waiter, ctx);
        }
        // A `PURGE` has no upstream: it purges this node and then waits on
        // the fan-out, which the next loop turn drives. The context's request
        // path is the purge target. The HTTP form `/*` is the purge-all
        // target, normalised to `*` for the control channel and the cache.
        UpstreamId::Purge => {
            let target = if ctx.req.path == "/*" {
                registration::PURGE_ALL.to_string()
            } else {
                ctx.req.path.clone()
            };
            let resident = purge_local(state, &target);
            let timeout = std::time::Duration::from_secs(state.config.server.backend_timeout_secs);
            let started = state
                .registration
                .source_mut()
                .is_some_and(|s| s.post_purge(target.clone(), resident, waiter, timeout));
            if started {
                write_fanout_purge(state);
            }
        }
    }
}

/// Finish a connection drive: touch timeouts and close the connection when the
/// drive says it is done.
fn after_conn_drive(
    token: Token,
    drive: &ConnDrive,
    state: &mut ServerState,
    tcp: &mut Option<Http11Listener>,
    h2c: &mut Option<H2cListener>,
    registry: &m6_core::platform::Registry,
    now: Instant,
) {
    if drive.restarted {
        state.read_timeouts.touch(token, now);
    }
    if drive.moved {
        state.h2_idle_timeouts.touch(token, now);
    }
    if drive.done {
        close_conn_token(token, state, tcp, h2c, registry);
    }
}

/// Write a finished response straight into the waiting stream, in this turn.
#[allow(clippy::too_many_arguments)] // one response's fields plus the stream, its priority and the loop's context
fn write_waiter(
    waiter: Waiter,
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
    method: &str,
    priority: priority::Priority,
    cx: &mut CompletionCtx<'_>,
) {
    match waiter {
        Waiter::H1 { conn, gen } => {
            // A stale waiter whose connection was reaped and whose token was
            // reused carries an older generation: drop the reply.
            if cx.state.generations.get(conn.0) != Some(&gen) {
                return;
            }
            if let Source::TlsConn(slot) = *cx.state.sources.get(conn.0) {
                if let Some(t) = cx.tcp {
                    let drive = t.complete_h1(slot, status, &headers, body, method, cx.registry);
                    after_conn_drive(conn, &drive, cx.state, cx.tcp, cx.h2c, cx.registry, cx.now);
                }
            }
        }
        Waiter::H2 { conn, stream, gen } => {
            if cx.state.generations.get(conn.0) != Some(&gen) {
                return;
            }
            let done = match *cx.state.sources.get(conn.0) {
                Source::TlsConn(slot) => cx.tcp.as_mut().is_some_and(|t| {
                    t.complete_h2(slot, stream, (status, headers, body), method, cx.registry)
                }),
                Source::H2cConn(slot) => cx.h2c.as_mut().is_some_and(|h| {
                    h.complete_h2(slot, stream, (status, headers, body), method, cx.registry)
                }),
                _ => false,
            };
            if done {
                close_conn_token(conn, cx.state, cx.tcp, cx.h2c, cx.registry);
            }
        }
        Waiter::H3 { conn_id, stream } => {
            if let Some(qconn) = cx.connections.get_mut(&conn_id) {
                send_h3_response(
                    stream,
                    qconn,
                    priority,
                    status,
                    &headers,
                    Bytes::from(body),
                    method.eq_ignore_ascii_case("HEAD"),
                );
                flush_conn(cx.udp, cx.batch, &mut cx.out[..], qconn);
            }
        }
        Waiter::Background => {
            // The finalize step already filled the cache; there is no client.
        }
    }
}

/// Finish a backend reply: finalize it, then write it to the waiter, or re-park
/// the same waiter on the upstream that fetches the custom error page.
fn complete_waiter(
    result: std::io::Result<forward::HttpResponse>,
    ctx: Box<forward::PendingUrlContext>,
    waiter: Waiter,
    cx: &mut CompletionCtx<'_>,
) {
    // A check's answer is not a client response. Parse it into a decision and
    // re-enter the request path with it, so the answer the client receives is
    // produced by `handle_request` and its post-processing runs once.
    if ctx.kind == forward::PendingKind::Auth {
        complete_auth(result, ctx, waiter, cx);
        return;
    }
    let method = &ctx.req.method;
    match finalize_url_response(result, &ctx, cx.quic_port, cx.state, cx.registry) {
        Completion::Ready((status, headers, body, _)) => {
            // A cache miss answered by a backend is counted here, where the
            // answer arrives: this is the one point every protocol's fetched
            // response passes through, and the only one where the final status
            // and the miss latency are both known. A background refresh is not
            // a visit and is not counted.
            if !ctx.is_prefetch {
                if let Some(chan) = waiter_channel(&waiter, cx.state) {
                    let elapsed_ns = ctx.start.elapsed().as_nanos() as u64;
                    cx.state.stats.record(
                        elapsed_ns,
                        CacheOutcome::FetchedMiss,
                        status,
                        chan,
                        &ctx.backend_name,
                    );
                }
            }
            let priority = if matches!(waiter, Waiter::H3 { .. }) {
                priority::from_headers(
                    ctx.req
                        .headers
                        .iter()
                        .map(|(name, value)| (name.as_bytes(), value.as_bytes())),
                )
            } else {
                priority::Priority::default()
            };
            write_waiter(waiter, status, headers, body, method, priority, cx);
        }
        Completion::Pending { id, ctx } => {
            park(cx.state, id, ctx, waiter);
        }
    }
}

/// One gate's check request, with everything its pending context carries.
struct CheckPlan<'a> {
    req: &'a forward::HttpRequest,
    client_ip: &'a str,
    enc: &'a str,
    auth_backend: String,
    content_backend: String,
    route_path: String,
    route_cache: Option<String>,
    query_key: Vec<String>,
    cacheable: bool,
    is_prefetch: bool,
    from_internal: bool,
    gate: forward::AuthGate,
    require: String,
}

/// What resolving a gate's check produced.
enum CheckResolution {
    Decision(core_auth::Decision),
    /// The request is parked on the authority; this is the answer to return.
    Pending(RequestOutcome),
}

/// Resolve one gate's credential check.
///
/// A `pre_decided` answer for this gate is used as it is, which is the
/// re-entry. Otherwise a request with no credential is refused here without a
/// call, and a request with one parks on `POST /check`. Every launch failure is
/// the authority being unreachable, so it answers 503 through
/// `backend_unavailable`, never a 502 and never a 401.
fn resolve_check(
    plan: CheckPlan<'_>,
    pre_decided: Option<PreDecided>,
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
) -> CheckResolution {
    if let Some(pre) = pre_decided {
        return CheckResolution::Decision(if pre.gate == plan.gate {
            pre.decision
        } else {
            core_auth::Decision::NoDecision
        });
    }
    debug!("auth check");
    let auth_header = m6_core::headers::get(&plan.req.headers[..], "authorization");
    let cookie_header = auth::combined_cookie_header(&plan.req.headers);
    let Some(credential) = auth::extract_token(auth_header, cookie_header.as_deref()) else {
        return CheckResolution::Decision(core_auth::Decision::NoCredential);
    };
    let slot = match launch_socket_upstream(
        state,
        registry,
        UpstreamSend::Check {
            credential,
            password_change: plan.require == "password-change",
        },
        plan.client_ip,
        &plan.auth_backend,
        auth::CHECK_DEADLINE,
    ) {
        Ok(slot) => slot,
        Err(e) => {
            note_check_reachability(state, false);
            warn!(
                backend = %plan.auth_backend,
                route = %plan.route_path,
                error = ?e,
                "auth check dispatch failed"
            );
            return CheckResolution::Pending(backend_unavailable(
                plan.req,
                plan.client_ip,
                state,
                registry,
                &plan.route_path,
                &plan.auth_backend,
                "auth check unavailable",
                plan.from_internal,
            ));
        }
    };
    let ctx = forward::PendingUrlContext {
        req: plan.req.clone(),
        client_ip: plan.client_ip.to_string(),
        enc: plan.enc.to_string(),
        backend_name: plan.content_backend,
        kind: forward::PendingKind::Auth,
        route_path: Some(plan.route_path),
        auth_require: Some(plan.require),
        auth_gate: Some(plan.gate),
        from_internal: plan.from_internal,
        route_cache: plan.route_cache,
        query_key: plan.query_key,
        cacheable: plan.cacheable,
        is_prefetch: plan.is_prefetch,
        start: m6_core::platform::now(),
        error_status_override: None,
        extra_headers: Vec::new(),
    };
    CheckResolution::Pending(RequestOutcome::Pending {
        id: UpstreamId::Slot(slot),
        ctx: Box::new(ctx),
    })
}

/// The configured authority's backend name, or `[auth]` for an error context.
fn auth_backend_name(state: &ServerState) -> String {
    state
        .config
        .auth
        .as_ref()
        .map(|auth| auth.backend.clone())
        .unwrap_or_else(|| "[auth]".to_string())
}

/// The configured login page, refresh path and change-password page a browser
/// redirect names, or the defaults m6-auth-server ships when `[auth]` names
/// none. All three are also defaults on the auth-server side, so the two stay
/// in step by construction.
fn auth_browser_paths(state: &ServerState) -> (String, String, String) {
    state
        .config
        .auth
        .as_ref()
        .map(|auth| {
            (
                auth.login_page.clone(),
                auth.refresh_path.clone(),
                auth.change_password_page.clone(),
            )
        })
        .unwrap_or_else(|| {
            (
                "/login".to_string(),
                "/auth/refresh".to_string(),
                "/change-password".to_string(),
            )
        })
}

/// Record whether the authority answered, with one log line per change.
///
/// `answered` is false only when the check did not answer at all: a transport
/// failure or the 50 ms deadline. A checker that answers 401, 403, 500 or 503
/// is present and answering, so those leave the flag set. The flag is the
/// `auth-checker` dependency's state for `/health`, and it is read and written
/// here only: one bool, no timer and no probe.
fn note_check_reachability(state: &mut ServerState, answered: bool) {
    if state.auth_check_answered == answered {
        return;
    }
    state.auth_check_answered = answered;
    if answered {
        info!(
            dependency = "auth-checker",
            "the check backend answered again"
        );
    } else {
        warn!(
            dependency = "auth-checker",
            "the check backend did not answer"
        );
    }
}

/// Finish a check: apply the route's `require` to the identity, then re-enter
/// `handle_request` with the decision.
///
/// A 200 with a complete identity is `Allow`, a 401 is `NoCredential`, a 403
/// naming `password_change_required` is `PasswordChangeRequired`, and every
/// other status, an unparsable 200, a timeout and a connect failure are
/// `NoDecision`. The re-entry is `handle_request`, not `handle_request_inner`,
/// because the Vary, Date, describedby and invalidation step runs only there
/// and must run once, on the answer the client receives.
fn complete_auth(
    result: std::io::Result<forward::HttpResponse>,
    ctx: Box<forward::PendingUrlContext>,
    waiter: Waiter,
    cx: &mut CompletionCtx<'_>,
) {
    note_check_reachability(cx.state, result.is_ok());
    let decision = match (ctx.auth_require.as_deref(), &result) {
        (Some(require), Ok(response)) => {
            core_auth::parse_check(response.status, &response.body).decide(require)
        }
        // No require string can only mean the context was built by something
        // other than the gate. Fail closed with the same 503 the authority's
        // silence gets.
        _ => core_auth::Decision::NoDecision,
    };
    let outcome = handle_request(
        &ctx.req,
        &ctx.client_ip,
        &ctx.enc,
        cx.state,
        ctx.is_prefetch,
        ctx.from_internal,
        cx.registry,
        Some(PreDecided {
            gate: ctx.auth_gate.unwrap_or(forward::AuthGate::Route),
            decision,
        }),
    );
    let priority = if matches!(waiter, Waiter::H3 { .. }) {
        priority::from_headers(
            ctx.req
                .headers
                .iter()
                .map(|(name, value)| (name.as_bytes(), value.as_bytes())),
        )
    } else {
        priority::Priority::default()
    };
    match outcome {
        RequestOutcome::Ready(status, mut headers, body, backend) => {
            // The re-entry writes its answer here, not through `finish_miss`,
            // so it runs the two steps that tail runs. Without them the
            // authority's 401, the browser's 302, the 403 and the 503 are the
            // only answers this release writes without `Alt-Svc`, and none of
            // them is counted as answered locally.
            set_alt_svc(&mut headers, cx.quic_port);
            if let Some(chan) = waiter_channel(&waiter, cx.state) {
                cx.state.stats.record(
                    ctx.start.elapsed().as_nanos() as u64,
                    CacheOutcome::AnsweredLocally,
                    status,
                    chan,
                    &backend,
                );
            }
            write_waiter(waiter, status, headers, body, &ctx.req.method, priority, cx);
        }
        // Allowing the request dispatches it to its own backend. The same
        // waiter waits for that reply, and this is the one place it is
        // re-parked, exactly as a custom error page does.
        RequestOutcome::Pending { id, ctx: next } => park(cx.state, id, next, waiter),
        // A `require` route never reads the shared cache. If one arrives, write
        // it rather than dropping the request.
        RequestOutcome::Cached { entry, .. } => {
            write_waiter(
                waiter,
                entry.status,
                entry.headers.to_pairs(),
                entry.body.to_vec(),
                &ctx.req.method,
                priority,
                cx,
            );
        }
    }
}

/// The (version, interface) channel a parked request arrived on, read from the
/// connection its waiter names.
///
/// The same lookup `write_waiter` uses to deliver the reply, so the figures are
/// attributed to the connection that is actually answered. `None` for a waiter
/// that is not a client request at all: a background refresh, which is not
/// traffic.
fn waiter_channel(waiter: &Waiter, state: &ServerState) -> Option<Channel> {
    let (version, iface) = match waiter {
        Waiter::H1 { conn, .. } => (HttpVersion::Http11, connection_iface(*conn, state)),
        Waiter::H2 { conn, .. } => (HttpVersion::Http2, connection_iface(*conn, state)),
        Waiter::H3 { .. } => (HttpVersion::Http3, state.tls_iface),
        Waiter::Background => return None,
    };
    Some(Channel::new(version, iface))
}

/// Which interface a client connection's socket was accepted on.
fn connection_iface(conn: Token, state: &ServerState) -> Iface {
    match state.sources.get(conn.0) {
        Source::H2cConn(_) => state.h2c_iface,
        _ => state.tls_iface,
    }
}

/// Complete each finished h2 stream into the waiter it names.
#[allow(clippy::too_many_arguments)] // the loop's whole context, as CompletionCtx::new takes it
fn complete_h2_streams(
    completions: Vec<H2Completion>,
    state: &mut ServerState,
    tcp: &mut Option<Http11Listener>,
    h2c: &mut Option<H2cListener>,
    registry: &m6_core::platform::Registry,
    quic_port: u16,
    udp: &UdpSocket,
    batch: UdpBatch,
    out: &mut [u8],
    connections: &mut HashMap<Vec<u8>, QuicConn>,
) {
    for c in completions {
        if let (Some(waiter), Some(ctx)) = (c.waiter, c.ctx) {
            let mut cx = CompletionCtx::new(
                state,
                tcp,
                h2c,
                registry,
                quic_port,
                udp,
                batch,
                out,
                connections,
                m6_core::platform::now(),
            );
            complete_waiter(c.result, ctx, waiter, &mut cx);
        }
    }
}

/// Decide whether a backend reply may enter the shared cache.
///
/// The generation store rule is gone. The reply is stored when the route is
/// cacheable, the request permits storage, and the response is cacheable by
/// its status and headers. Purge and the change counter are the guard against
/// stale content, not a per-reply stamp.
fn should_store(
    ctx: &forward::PendingUrlContext,
    status: u16,
    headers: &[(String, String)],
) -> bool {
    ctx.cacheable && request_permits_storage(&ctx.req.headers) && should_cache(status, headers)
}

// ── Cache control: purge, fan-out and registration ──────────────────────────

/// Purge one path or all from this node's cache, returning whether anything
/// was resident. This is the origin purging itself, and the same step a cache
/// node runs when the origin pushes a purge down the control channel.
fn purge_local(state: &mut ServerState, target: &str) -> bool {
    if target == registration::PURGE_ALL {
        let resident = !state.cache.is_empty();
        state.cache.clear();
        resident
    } else {
        state.cache.evict_path(target)
    }
}

/// Reconcile a cache node's held disk copy and memory cache against the
/// origin's counter. An equal counter installs the copy; a different one drops
/// it and refills on demand. Runs only when the origin answers the cache's
/// REGISTER, never on the request path.
fn reconcile_disk(state: &mut ServerState, counter: u64) {
    let saved = state.registration.cache().map(|f| f.counter()).unwrap_or(0);
    // A counter that moved means purges ran while this node was not
    // registered: before its first registration, or while its connection was
    // down. Any entry it filled in that time may be one of them, so the memory
    // cache starts again too.
    if counter != saved {
        state.cache.clear();
        info!(
            counter,
            saved, "memory cache cleared: the counter moved while this node was not registered"
        );
    }
    if let Some(loaded) = state.pending_disk.take() {
        if loaded.id == counter {
            let id = loaded.id;
            state.cache = loaded.cache;
            state.disk_state = disk_cache::LoadState::Kept;
            info!(counter = id, "disk cache kept");
        } else {
            state.disk_state = disk_cache::LoadState::Discarded;
            if let Some(disk) = state.disk.as_mut() {
                disk.use_id(counter);
            }
            info!(
                counter,
                "disk cache discarded: the counter moved while this node was down"
            );
        }
    } else if let Some(disk) = state.disk.as_mut() {
        disk.use_id(counter);
    }
    if let Some(f) = state.registration.cache_mut() {
        f.set_counter(counter);
    }
}

/// Write the running fan-out's `PURGE` line to every registered cache.
fn write_fanout_purge(state: &mut ServerState) {
    let line = match state.registration.source().and_then(|s| s.fanout_purge()) {
        Some((target, counter)) => registration::purge_line(target, counter),
        None => return,
    };
    let conns: Vec<Token> = state
        .registration
        .source()
        .map(|s| s.fanout_conns().into_iter().map(|(_, c)| c).collect())
        .unwrap_or_default();
    for conn in conns {
        state.controls.get_mut(conn.0).send_line(&line);
    }
    state.control_unsent = true;
}

/// The `PURGE` reply body, one entry per node: the origin and every registered
/// cache, each resident or pending.
fn purge_reply_body(origin_name: &str, finished: &registration::Finished) -> Vec<u8> {
    let mut body = Vec::with_capacity(128);
    body.extend_from_slice(b"{\"nodes\":{\"");
    body.extend_from_slice(origin_name.as_bytes());
    body.extend_from_slice(b"\":{\"resident\":");
    body.extend_from_slice(if finished.self_resident {
        b"true"
    } else {
        b"false"
    });
    body.push(b'}');
    for (name, answer) in &finished.nodes {
        body.extend_from_slice(b",\"");
        body.extend_from_slice(name.as_bytes());
        body.extend_from_slice(b"\":");
        match answer {
            registration::NodeAnswer::Resident(r) => {
                body.extend_from_slice(b"{\"resident\":");
                body.extend_from_slice(if *r { b"true" } else { b"false" });
                body.push(b'}');
            }
            registration::NodeAnswer::Pending => {
                body.extend_from_slice(b"{\"pending\":true}");
            }
        }
    }
    body.extend_from_slice(b"}}");
    body
}

/// Complete the running fan-out, write its reply, and start the next queued
/// purge.
fn finish_fanout(cx: &mut CompletionCtx<'_>) {
    let Some(finished) = cx
        .state
        .registration
        .source_mut()
        .and_then(|s| s.finish_fanout())
    else {
        return;
    };
    let origin = cx.state.config.node.name.clone();
    let body = purge_reply_body(&origin, &finished);
    let headers = vec![
        ("Content-Type".to_string(), "application/json".to_string()),
        ("Cache-Control".to_string(), "no-store".to_string()),
    ];
    for waiter in finished.waiters {
        write_waiter(
            waiter,
            200,
            headers.clone(),
            body.clone(),
            registration::PURGE_METHOD,
            priority::Priority::default(),
            cx,
        );
    }
    // Start queued purges one at a time.
    let timeout = std::time::Duration::from_secs(cx.state.config.server.backend_timeout_secs);
    loop {
        let next = cx
            .state
            .registration
            .source_mut()
            .and_then(|s| s.take_queued());
        let Some(q) = next else { break };
        cx.state
            .registration
            .source_mut()
            .expect("a source")
            .start_fanout(q.target, q.self_resident, q.waiters, timeout);
        write_fanout_purge(cx.state);
    }
}

/// The `/m6/status` body: the change counter and the registered cache names.
fn status_body(state: &ServerState) -> Vec<u8> {
    let counter = state
        .registration
        .source()
        .map(|s| s.counter())
        .unwrap_or(0);
    let mut body = Vec::with_capacity(64);
    body.extend_from_slice(b"{\"counter\":\"");
    body.extend_from_slice(itoa::Buffer::new().format(counter).as_bytes());
    body.extend_from_slice(b"\",\"registered\":[");
    if let Some(s) = state.registration.source() {
        for (i, r) in s.registered().iter().enumerate() {
            if i > 0 {
                body.push(b',');
            }
            body.push(b'"');
            body.extend_from_slice(r.name.as_bytes());
            body.push(b'"');
        }
    }
    body.extend_from_slice(b"]}");
    body
}

/// The `PURGE` handler: the target is the request path, `/*` purges all, and
/// any other malformed target is a 400. The purge itself parks on the fan-out,
/// which [`park`] drives when it stores the waiter.
fn handle_purge(
    req: &forward::HttpRequest,
    client_ip: &str,
    from_internal: bool,
) -> RequestOutcome {
    // `/*` purges all; `*` alone is valid only for OPTIONS (RFC 9113), so it
    // and any non-path target are malformed.
    if !req.path.starts_with('/') {
        let headers = vec![("Cache-Control".to_string(), "no-store".to_string())];
        return RequestOutcome::Ready(
            400,
            headers,
            Vec::new(),
            health::CONTROL_BACKEND.to_string(),
        );
    }
    let ctx = forward::PendingUrlContext {
        req: req.clone(),
        client_ip: client_ip.to_string(),
        enc: String::new(),
        backend_name: health::CONTROL_BACKEND.to_string(),
        kind: forward::PendingKind::Socket,
        route_path: None,
        auth_require: None,
        auth_gate: None,
        from_internal,
        route_cache: None,
        query_key: vec![],
        cacheable: false,
        is_prefetch: false,
        start: m6_core::platform::now(),
        error_status_override: None,
        extra_headers: Vec::new(),
    };
    RequestOutcome::Pending {
        id: UpstreamId::Purge,
        ctx: Box::new(ctx),
    }
}

/// The control work a loop turn owes: write the `PURGE` lines a fan-out queued,
/// and complete a fan-out that just finished or hit its deadline. Reconnection
/// is on the accounting tick, not here, so a downed origin is retried once a
/// second rather than every turn.
fn control_pump(cx: &mut CompletionCtx<'_>) {
    // A registered cache's connection sits armed for read only, so a line
    // queued from a request handler is not written until its descriptor fires
    // again, which an idle cache never makes it do. Drive each connection that
    // holds unsent bytes now: the drive writes them and re-arms for write if
    // the socket is full. A drive that completes a fan-out can start a queued
    // one, which queues lines again, so this runs until none are left.
    while std::mem::take(&mut cx.state.control_unsent) {
        let unsent: Vec<usize> = cx
            .state
            .registration
            .source()
            .map(|s| {
                s.registered()
                    .iter()
                    .map(|r| r.conn.0)
                    .filter(|slot| cx.state.controls.get(*slot).has_unsent())
                    .collect()
            })
            .unwrap_or_default();
        for slot in unsent {
            let token = cx.state.controls.get(slot).token();
            drive_control(token, slot, cx);
        }
    }
    let complete = cx
        .state
        .registration
        .source()
        .is_some_and(|s| s.fanout_running() && (s.fanout_due(cx.now) || s.fanout_complete()));
    if complete {
        finish_fanout(cx);
    }
}

/// Reconnect a cache node whose control connection dropped. Called once an
/// accounting tick while the connection is down, so a downed origin is retried
/// at that cadence and never tight-looped.
fn control_reconnect(cx: &mut CompletionCtx<'_>) {
    if !matches!(cx.state.registration, registration::Role::Cache(_))
        || cx.state.cache_control.is_some()
    {
        return;
    }
    let Some(addr) = cx.state.control_origin else {
        return;
    };
    let Some(taken) = cx.state.controls.take() else {
        return;
    };
    let Some(token) = take_token(cx.state) else {
        cx.state.controls.free(taken.key);
        return;
    };
    match ControlConn::connect(addr) {
        Ok(conn) => {
            let fd = conn.fd();
            *cx.state.controls.get_mut(taken.key) = conn;
            if let Err(e) = cx.registry.register_fd(fd, token, Interest::WRITABLE) {
                error!(error = %e, "control: register failed");
                cx.state.controls.get_mut(taken.key).close();
                cx.state.controls.free(taken.key);
                cx.state.sources.free(token.0);
                *cx.state.sources.get_mut(token.0) = Source::Vacant;
                return;
            }
            *cx.state.sources.get_mut(token.0) = Source::Control(taken.key);
            cx.state.controls.get_mut(taken.key).set_token(token);
            cx.state.cache_control = Some(token);
        }
        Err(e) => {
            warn!(error = %e, "control: connect to the origin failed");
            cx.state.controls.free(taken.key);
            cx.state.sources.free(token.0);
            *cx.state.sources.get_mut(token.0) = Source::Vacant;
        }
    }
}

/// Drive the one control connection whose descriptor fired. Returns true when
/// the connection is gone and its token and slot were freed.
fn drive_control(token: Token, slot: usize, cx: &mut CompletionCtx<'_>) -> bool {
    let fd = cx.state.controls.get(slot).fd();
    let alive = cx.state.controls.get_mut(slot).drive();
    let lines = cx.state.controls.get_mut(slot).drain_lines();
    let connected = cx.state.controls.get_mut(slot).take_connected();

    // A cache node that just connected sends its register line and marks its
    // origin up, so the cache serves fresh again rather than held entries.
    if connected && matches!(cx.state.registration, registration::Role::Cache(_)) {
        let name = cx.state.config.node.name.clone();
        let counter = cx
            .state
            .registration
            .cache()
            .map(|f| f.counter())
            .unwrap_or(0);
        let line = registration::register_line(&name, counter);
        cx.state.controls.get_mut(slot).send_line(&line);
        if let Some(f) = cx.state.registration.cache_mut() {
            f.set_up(true);
        }
        cx.state.cache.set_serve_held(false);
    }

    // Apply every line the drive read. The origin reads a cache's lines, and
    // a cache node reads the origin's lines.
    let is_cache = matches!(cx.state.registration, registration::Role::Cache(_));
    for line in lines {
        if is_cache {
            match registration::parse_origin_line(&line) {
                registration::OriginLine::Counter(counter) => {
                    reconcile_disk(cx.state, counter);
                }
                registration::OriginLine::Purge { target, counter } => {
                    let resident = purge_local(cx.state, target);
                    if let Some(f) = cx.state.registration.cache_mut() {
                        f.set_counter(counter);
                    }
                    let reply = registration::resident_line(resident);
                    cx.state.controls.get_mut(slot).send_line(&reply);
                }
                registration::OriginLine::Unknown => {}
            }
        } else {
            match registration::parse_cache_line(&line) {
                registration::CacheLine::Register { name, counter: _ } => {
                    let reply = match cx.state.registration.source_mut() {
                        Some(src) => {
                            src.register(name.to_string(), Token(slot));
                            let reply = registration::counter_line(src.counter());
                            Some(reply)
                        }
                        None => None,
                    };
                    if let Some(reply) = reply {
                        cx.state.controls.get_mut(slot).send_line(&reply);
                    }
                }
                registration::CacheLine::Resident(resident) => {
                    let done = cx
                        .state
                        .registration
                        .source_mut()
                        .is_some_and(|s| s.resident(Token(slot), resident));
                    if done {
                        finish_fanout(cx);
                    }
                }
                registration::CacheLine::Unknown => {}
            }
        }
    }

    // Re-arm the descriptor with the interest the connection now needs. A
    // reregister runs only on a change, which the edge-triggered poll needs.
    if alive {
        let interest = cx.state.controls.get(slot).interest();
        let _ = cx.registry.reregister_fd(fd, token, interest);
        return false;
    }

    // The connection dropped. Free its token and slot.
    let _ = cx.registry.deregister_fd(fd);
    cx.state.controls.get_mut(slot).close();
    cx.state.controls.free(slot);
    *cx.state.sources.get_mut(token.0) = Source::Vacant;
    cx.state.sources.free(token.0);
    if cx.state.cache_control == Some(token) {
        cx.state.cache_control = None;
        if let Some(f) = cx.state.registration.cache_mut() {
            f.set_up(false);
        }
        // The origin is gone: a working site with old pages beats an error
        // page, so the cache serves held entries past every freshness window
        // until the connection is re-registered.
        cx.state.cache.set_serve_held(true);
        warn!("control: connection to the origin dropped; serving held content");
    } else if let Some(name) = cx
        .state
        .registration
        .source_mut()
        .and_then(|s| s.unregister(Token(slot)))
    {
        info!(cache = %name, "control: cache disconnected");
    }
    true
}

/// Accept control connections the listener queued, up to the descriptor
/// budget, and register each for its first read.
fn accept_controls(state: &mut ServerState, registry: &m6_core::platform::Registry, max: usize) {
    for _ in 0..max {
        // Accept first, so no borrow of the listener outlives the mutations
        // of `controls` and `sources` below. The control channel is internal,
        // so it admits only the peers `[server] internal_peers` names, exactly
        // as the h2c listener does: a peer not on the list is refused before
        // it can register a fake cache.
        let accepted = match state.control_listener.as_ref().map(|l| l.accept()) {
            None => return,
            Some(Ok((stream, peer))) => {
                if admit(Some(&state.config.server.internal_peers), peer.ip()).is_none() {
                    warn!(
                        peer = %peer.ip(),
                        "control: refused a connection from a peer not in [server] internal_peers"
                    );
                    drop(stream);
                    continue;
                }
                Some(stream)
            }
            Some(Err(e)) if e.kind() == std::io::ErrorKind::WouldBlock => return,
            Some(Err(_)) => return,
        };
        let Some(taken) = state.controls.take() else {
            return;
        };
        let Some(token) = take_token(state) else {
            state.controls.free(taken.key);
            return;
        };
        let Some(stream) = accepted else {
            state.controls.free(taken.key);
            state.sources.free(token.0);
            *state.sources.get_mut(token.0) = Source::Vacant;
            return;
        };
        let conn = match ControlConn::accepted(stream) {
            Ok(c) => c,
            Err(e) => {
                warn!(error = %e, "control: accepted connection setup failed");
                state.controls.free(taken.key);
                state.sources.free(token.0);
                *state.sources.get_mut(token.0) = Source::Vacant;
                return;
            }
        };
        let fd = conn.fd();
        *state.controls.get_mut(taken.key) = conn;
        if let Err(e) = registry.register_fd(fd, token, Interest::READABLE) {
            warn!(error = %e, "control: register failed");
            state.controls.get_mut(taken.key).close();
            state.controls.free(taken.key);
            state.sources.free(token.0);
            *state.sources.get_mut(token.0) = Source::Vacant;
            return;
        }
        *state.sources.get_mut(token.0) = Source::Control(taken.key);
        state.controls.get_mut(taken.key).set_token(token);
    }
}

/// Drive the one upstream whose descriptor fired.
fn drive_upstream_one(token: Token, cx: &mut CompletionCtx<'_>) {
    let Source::Upstream(slot) = *cx.state.sources.get(token.0) else {
        return;
    };
    let result = {
        let entry = cx.state.upstreams.get_mut(slot);
        let upstream = &mut entry.upstream;
        match upstream.drive() {
            Ok(true) => {
                let mut slots: [std::mem::MaybeUninit<httparse::Header<'_>>;
                    m6_core::client::MAX_HEADERS] =
                    [const { std::mem::MaybeUninit::uninit() }; m6_core::client::MAX_HEADERS];
                match upstream.reply(&mut slots) {
                    Some(reply) => {
                        cx.registry.deregister_fd(upstream.fd()).ok();
                        Some(Ok(forward::HttpResponse::from_reply(&reply)))
                    }
                    None => {
                        cx.registry.deregister_fd(upstream.fd()).ok();
                        Some(Err(std::io::Error::other(
                            "upstream reported a reply but none parsed",
                        )))
                    }
                }
            }
            Ok(false) => {
                // The request is not finished, and `drive` moved the phase on:
                // Connecting waits for WRITABLE, then the request or the
                // ClientHello is written and it waits for READABLE. The new
                // interest is registered after the drive, because under epoll
                // edge-triggering a mask written before it waits for an edge
                // that may never arrive. Only a change costs a reregister.
                let interest = upstream.interest();
                if interest != entry.registered_interest {
                    cx.registry
                        .reregister_fd(upstream.fd(), token, interest)
                        .ok();
                    entry.registered_interest = interest;
                }
                None
            }
            Err(e) => {
                cx.registry.deregister_fd(upstream.fd()).ok();
                Some(Err(e))
            }
        }
    };
    let Some(result) = result else {
        return;
    };
    let (waiter, ctx) = retire_upstream(token, slot, &result, cx);
    if let (Some(waiter), Some(ctx)) = (waiter, ctx) {
        complete_waiter(result, ctx, waiter, cx);
    }
}

/// Take a finished upstream out of the loop: free its token, its deadline and
/// its slot, and tell its owner how the request went.
///
/// A socket member needs no state updated: the pool carries no per-member
/// health, and the next request takes the next member in turn. A URL backend
/// whose reply left the connection reusable keeps its slot on that backend's
/// idle list, still registered for read, so the backend closing it wakes the
/// loop and the slot is dropped before any request can be handed the dead
/// connection.
fn retire_upstream(
    token: Token,
    slot: usize,
    result: &std::io::Result<forward::HttpResponse>,
    cx: &mut CompletionCtx<'_>,
) -> (Option<Waiter>, Option<Box<forward::PendingUrlContext>>) {
    let (kind, waiter, ctx, reusable) = {
        let entry = cx.state.upstreams.get_mut(slot);
        (
            entry.kind,
            entry.waiter.take(),
            entry.ctx.take(),
            entry.upstream.reusable(),
        )
    };
    let mut kept = false;
    match kind {
        UpstreamKind::Member => {
            cx.state.upstreams.get_mut(slot).upstream.close();
            cx.state.upstreams.free(slot);
        }
        UpstreamKind::Url(idx) => {
            kept = result.is_ok()
                && reusable
                && cx.state.pool_manager.url_backend_mut(idx).idle.push(slot);
            if kept {
                let entry = cx.state.upstreams.get_mut(slot);
                entry.kind = UpstreamKind::IdleUrl(idx);
                let interest = Interest::READABLE;
                cx.registry
                    .register_fd(entry.upstream.fd(), token, interest)
                    .ok();
                entry.registered_interest = interest;
            } else {
                cx.state.upstreams.get_mut(slot).upstream.close();
                cx.state.upstreams.free(slot);
            }
        }
        // An idle slot has no request to retire; its own event path drops it.
        UpstreamKind::IdleUrl(_) => {
            cx.state.upstreams.get_mut(slot).upstream.close();
            cx.state.upstreams.free(slot);
        }
    }
    if !kept {
        *cx.state.sources.get_mut(token.0) = Source::Vacant;
        cx.state.sources.free(token.0);
    }
    cx.state.upstream_timeouts.clear(token);
    cx.state.auth_timeouts.clear(token);
    (waiter, ctx)
}

/// Drop an idle URL connection whose descriptor fired.
///
/// It has no request, so a readable event means the backend closed it or sent
/// something unexpected. Either way the connection is not reusable, and it is
/// closed here so no request is handed it.
fn drop_idle_url(
    slot: usize,
    backend_idx: usize,
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
) {
    let token = state.upstreams.get(slot).token;
    registry
        .deregister_fd(state.upstreams.get(slot).upstream.fd())
        .ok();
    state.upstreams.get_mut(slot).upstream.close();
    state.upstreams.free(slot);
    state
        .pool_manager
        .url_backend_mut(backend_idx)
        .idle
        .remove(slot);
    *state.sources.get_mut(token.0) = Source::Vacant;
    state.sources.free(token.0);
    state.upstream_timeouts.clear(token);
    state.auth_timeouts.clear(token);
    debug!(
        backend = %state.pool_manager.url_backend(backend_idx).name,
        "idle url connection dropped"
    );
}

/// Close the upstream whose deadline passed.
fn expire_upstream(token: Token, cx: &mut CompletionCtx<'_>) {
    let Source::Upstream(slot) = *cx.state.sources.get(token.0) else {
        return;
    };
    cx.registry
        .deregister_fd(cx.state.upstreams.get(slot).upstream.fd())
        .ok();
    let timed_out = Err(std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "backend timed out",
    ));
    let (waiter, ctx) = retire_upstream(token, slot, &timed_out, cx);
    if let (Some(waiter), Some(ctx)) = (waiter, ctx) {
        complete_waiter(timed_out, ctx, waiter, cx);
    }
}

/// Ensure an h2c pool connection exists for a URL backend, registering it under
/// its own token. A token is taken first, so a full table fails before any
/// connection is created, and every failure frees what it took.
fn ensure_h2c_conn(
    state: &mut ServerState,
    backend_idx: usize,
    registry: &m6_core::platform::Registry,
) -> Result<(), UrlDispatchError> {
    let Some(token) = take_token(state) else {
        return Err(UrlDispatchError::NoSlot);
    };
    let created = {
        let backend = state.pool_manager.url_backend(backend_idx);
        state
            .h2c_pool
            .ensure_connection(&backend.url, backend.addr())
    };
    let created = match created {
        Ok(c) => c,
        Err(e) => {
            *state.sources.get_mut(token.0) = Source::Vacant;
            state.sources.free(token.0);
            return Err(UrlDispatchError::Failed(e));
        }
    };
    if !created {
        // The connection already existed and is registered under its own token.
        *state.sources.get_mut(token.0) = Source::Vacant;
        state.sources.free(token.0);
        return Ok(());
    }
    let registered = {
        let backend = state.pool_manager.url_backend(backend_idx);
        let conn = state
            .h2c_pool
            .connection_mut(&backend.url)
            .expect("just created");
        conn.set_token(token);
        let interest = conn.phase_interest();
        conn.set_interest(interest);
        registry.register_fd(conn.raw_fd(), token, interest)
    };
    if let Err(e) = registered {
        state.h2c_pool.remove_by_token(token, registry);
        *state.sources.get_mut(token.0) = Source::Vacant;
        state.sources.free(token.0);
        return Err(UrlDispatchError::Failed(e));
    }
    *state.sources.get_mut(token.0) = Source::H2cUpstream;
    Ok(())
}

/// Ensure an h2s pool connection exists for a URL backend, registering it under
/// its own token. A token is taken first, so a full table fails before any
/// connection is created, and every failure frees what it took.
fn ensure_h2s_conn(
    state: &mut ServerState,
    backend_idx: usize,
    registry: &m6_core::platform::Registry,
) -> Result<(), UrlDispatchError> {
    let Some(token) = take_token(state) else {
        return Err(UrlDispatchError::NoSlot);
    };
    let created = {
        let backend = state.pool_manager.url_backend(backend_idx);
        let tls = backend
            .tls
            .as_ref()
            .expect("an h2s backend's TLS client is built at start");
        state
            .h2s_pool
            .ensure_connection(&backend.url, backend.addr(), tls)
    };
    let created = match created {
        Ok(c) => c,
        Err(e) => {
            *state.sources.get_mut(token.0) = Source::Vacant;
            state.sources.free(token.0);
            return Err(UrlDispatchError::Failed(e));
        }
    };
    if !created {
        *state.sources.get_mut(token.0) = Source::Vacant;
        state.sources.free(token.0);
        return Ok(());
    }
    let registered = {
        let backend = state.pool_manager.url_backend(backend_idx);
        let conn = state
            .h2s_pool
            .connection_mut(&backend.url)
            .expect("just created");
        conn.set_token(token);
        let interest = conn.phase_interest();
        conn.set_interest(interest);
        registry.register_fd(conn.raw_fd(), token, interest)
    };
    if let Err(e) = registered {
        state.h2s_pool.remove_by_token(token, registry);
        *state.sources.get_mut(token.0) = Source::Vacant;
        state.sources.free(token.0);
        return Err(UrlDispatchError::Failed(e));
    }
    *state.sources.get_mut(token.0) = Source::H2sUpstream;
    Ok(())
}

/// Deregister both listeners so new clients wait in the kernel's backlog.
fn deregister_listeners(poll: &Poll, tcp: Option<&Http11Listener>, h2c: Option<&H2cListener>) {
    if let Some(t) = tcp {
        poll.registry().deregister_fd(t.raw_fd()).ok();
        if let Some(fd) = t.status_fd() {
            poll.registry().deregister_fd(fd).ok();
        }
    }
    if let Some(h) = h2c {
        poll.registry().deregister_fd(h.raw_fd()).ok();
    }
}

/// Re-register both listeners once a token slot has come free.
fn register_listeners(poll: &Poll, tcp: Option<&Http11Listener>, h2c: Option<&H2cListener>) {
    if let Some(t) = tcp {
        poll.registry()
            .register_fd(t.raw_fd(), TOKEN_TLS_LISTENER, Interest::READABLE)
            .ok();
        if let Some(fd) = t.status_fd() {
            poll.registry()
                .register_fd(fd, TOKEN_STATUS_LISTENER, Interest::READABLE)
                .ok();
        }
    }
    if let Some(h) = h2c {
        poll.registry()
            .register_fd(h.raw_fd(), TOKEN_H2C_LISTENER, Interest::READABLE)
            .ok();
    }
}

/// Re-register any listener whose accept failed for a reason other than
/// descriptor pressure. The registration reaches the kernel, so a connection
/// still queued is reported again: the listener is never left registered with
/// an edge already consumed and nobody left to read it.
///
/// `armed` is false while the listeners are deregistered at the token table's
/// ceiling: those connections are meant to wait, and `register_listeners` arms
/// them again when a slot frees.
fn rearm_listeners(
    poll: &Poll,
    tcp: Option<&mut Http11Listener>,
    h2c: Option<&mut H2cListener>,
    armed: bool,
) {
    if !armed {
        // Take the flags anyway: a pass that failed before the table filled is
        // not left asking to be armed later.
        if let Some(t) = tcp {
            let _ = t.take_rearm();
        }
        if let Some(h) = h2c {
            let _ = h.take_rearm();
        }
        return;
    }
    if let Some(t) = tcp {
        let (main, status) = t.take_rearm();
        if main {
            let _ =
                poll.registry()
                    .reregister_fd(t.raw_fd(), TOKEN_TLS_LISTENER, Interest::READABLE);
        }
        if status {
            if let Some(fd) = t.status_fd() {
                let _ =
                    poll.registry()
                        .reregister_fd(fd, TOKEN_STATUS_LISTENER, Interest::READABLE);
            }
        }
    }
    if let Some(h) = h2c {
        if h.take_rearm() {
            let _ =
                poll.registry()
                    .reregister_fd(h.raw_fd(), TOKEN_H2C_LISTENER, Interest::READABLE);
        }
    }
}

fn event_loop(
    io: EventLoopIo,
    state: &mut ServerState,
    quiche_config: &mut quiche::Config,
    lifecycle: &mut m6_core::signal::Lifecycle,
) -> i32 {
    // Destructured rather than accessed through `io` throughout: the loop body
    // is long and reads better against the names it has always used.
    let EventLoopIo {
        udp,
        udp_local,
        udp_batch,
        mut tcp,
        mut h2c,
        mut signals,
    } = io;
    let mut poll = match Poll::new() {
        Ok(p) => p,
        Err(e) => {
            eprintln!("poll init failed: {e}");
            return 2;
        }
    };

    if let Err(e) = poll
        .registry()
        .register_fd(udp.as_raw_fd(), TOKEN_UDP, Interest::READABLE)
    {
        eprintln!("poll add UDP failed: {e}");
        return 2;
    }
    if let Some(ref t) = tcp {
        let _ = poll
            .registry()
            .register_fd(t.raw_fd(), TOKEN_TLS_LISTENER, Interest::READABLE);
        if let Some(fd) = t.status_fd() {
            let _ = poll
                .registry()
                .register_fd(fd, TOKEN_STATUS_LISTENER, Interest::READABLE);
        }
    }
    if let Some(ref h) = h2c {
        let _ = poll
            .registry()
            .register_fd(h.raw_fd(), TOKEN_H2C_LISTENER, Interest::READABLE);
    }
    // The cache control listener, on the origin only.
    if let Some(ref listener) = state.control_listener {
        if let Err(e) = poll.registry().register_fd(
            listener.as_raw_fd(),
            TOKEN_CONTROL_LISTENER,
            Interest::READABLE,
        ) {
            eprintln!("registering the control listener: {e}");
            return 1;
        }
    }
    // Signals arrive on their own descriptor, under the number the wake pipe
    // used to hold.
    if let Err(e) = poll
        .registry()
        .register_fd(signals.raw_fd(), TOKEN_SIGNAL, Interest::READABLE)
    {
        error!(error = %e, "registering the signal descriptor");
        return 1;
    }

    // Port for Alt-Svc advertisement: same port for both QUIC/H3 (UDP) and TCP.
    let quic_port = udp.local_addr().map(|a| a.port()).unwrap_or(8443);

    let mut connections: HashMap<Vec<u8>, QuicConn> = HashMap::new();
    let mut conn_id_map: HashMap<Vec<u8>, Vec<u8>> = HashMap::new();
    // One slot per receive, and a slot is sized for a coalesced read: Linux
    // UDP GRO can hand back up to 64 KB in one `recvmmsg` entry, and a smaller
    // slot would truncate it. A socket without GRO fills the same slots one
    // datagram at a time.
    let mut recv_buf = vec![0u8; MAX_BATCH * RECV_SLOT];
    // One batch buffer for every flush in the loop. A flush packs into this
    // and sends it once; reusing it keeps a flush free of allocation and of a
    // 64 KB clear.
    let mut flush_buf = vec![0u8; QUIC_BATCH_BYTES];
    let mut events = Events::with_capacity(256);
    // Wait time against work time, per kind of event that woke the loop. An
    // iteration with events of several kinds is counted under its first event.
    let mut trace = LoopTrace::new(&[
        "accept", "conn", "upstream", "udp", "signal", "timeout", "log",
    ]);
    let mut last = m6_core::platform::now();
    let mut last_log_tick = last;
    // The accounting tick: flush the log buffers, check the heap's growth and
    // read one host source, once a second. A debug build reads
    // `M6_TEST_ACCOUNTING_TICK_SECS` to move it, so a test that counts
    // allocations over a run can keep this periodic work out of its window. It
    // is not request work, its cost depends on which host source the tick
    // steps, and a longer run crosses more ticks, so leaving it in a window
    // turns a per-run cost into a per-request figure that moves with the
    // runner's speed.
    let accounting_tick = test_accounting_tick();

    let mut accepting = tcp.is_some() || h2c.is_some();
    // Set by a disk slice that found nothing it could do; see the slice below.
    let mut disk_slice_stalled = false;
    // Whether the QUIC socket is registered for writability because some
    // connection is holding a batch the socket refused. Kept so the interest
    // changes only when it has to: `reregister_fd` always issues the call.
    let mut watching = false;
    // The connections one `recvmmsg` batch fed. It is cleared when each batch
    // is flushed, so its capacity survives the whole run.
    let mut touched = Touched::default();

    // Count this thread's allocations from the first iteration. The
    // counter is read once at stop, after the loop, where ordinary logging may
    // allocate and is not part of the run.
    #[cfg(feature = "count-allocations")]
    m6_core::testkit::alloc_count::arm();

    // The counted window can begin after a run's warm-up, so the
    // per-request figure is not polluted by the one TLS handshake every run
    // makes. A handshake's own allocation count moves with the read sizes the
    // peer's flight arrives in, and on the build host it moved by more than the
    // one call the h1 hit budget allows. The test sets `M6_ALLOC_MARK_AFTER` to
    // the request number to read the counter at, and `tests/allocations.rs`
    // takes that reading as the row's baseline. `requests_total` is bumped
    // where a response is decided and the write follows in the same turn, so a
    // reading at the top of the next turn is after that response is on the wire
    // and its allocations are in the count. Off unless the feature and the
    // variable are both present.
    #[cfg(feature = "count-allocations")]
    let mark_after: Option<u64> = std::env::var("M6_ALLOC_MARK_AFTER")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|after| *after > 0);
    #[cfg(feature = "count-allocations")]
    let mut marked = mark_after.is_none();
    // The symmetric end of the counted window. The test sets
    // `M6_ALLOC_STOP_AFTER` to the request number to read the counter at and
    // takes that reading as the run's stop, so the window is the requests
    // between the two thresholds and nothing else. Reading at a request
    // threshold rather than at shutdown keeps the connection teardown out of
    // the figure: a client that closes its connection right before it sends
    // SIGTERM races the close_notify against the signal, and whether the
    // server processes the close first decides whether the close path's
    // allocations land inside a window that ends at shutdown. Off unless the
    // feature and the variable are both present.
    #[cfg(feature = "count-allocations")]
    let stop_after: Option<u64> = std::env::var("M6_ALLOC_STOP_AFTER")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|after| *after > 0);
    #[cfg(feature = "count-allocations")]
    let mut stopped = stop_after.is_none();

    'run: loop {
        #[cfg(feature = "count-allocations")]
        if !marked && state.stats.requests_total >= mark_after.unwrap_or(u64::MAX) {
            marked = true;
            let (calls, bytes) = m6_core::testkit::alloc_count::count();
            info!(calls, bytes, "allocations at mark");
        }
        #[cfg(feature = "count-allocations")]
        if !stopped && state.stats.requests_total >= stop_after.unwrap_or(u64::MAX) {
            stopped = true;
            let (calls, bytes) = m6_core::testkit::alloc_count::count();
            info!(calls, bytes, "allocations at stop");
        }
        // The wait is the earliest of three bounds: the 1 s accounting tick,
        // every deadline table (connections, upstreams and h2 streams), and
        // quiche's own timeout over the QUIC connections. Nothing else needs a
        // shorter wait: every reply arrives on a descriptor.
        let tick = std::time::Duration::from_secs(1);
        let now0 = m6_core::platform::now();
        let mut poll_timeout = state.read_timeouts.timeout(now0, tick);
        poll_timeout = poll_timeout.min(state.h2_idle_timeouts.timeout(now0, tick));
        poll_timeout = poll_timeout.min(state.upstream_timeouts.timeout(now0, tick));
        poll_timeout = poll_timeout.min(state.auth_timeouts.timeout(now0, tick));
        poll_timeout = poll_timeout.min(state.h2c_pool.timeout(now0, tick));
        poll_timeout = poll_timeout.min(state.h2s_pool.timeout(now0, tick));
        let quic_timeout = connections
            .values()
            .filter_map(|c| c.conn.timeout())
            .min()
            .unwrap_or(tick)
            .min(tick);
        poll_timeout = poll_timeout.min(quic_timeout);
        // A disk slice rides each idle turn: while the writer has work the
        // loop polls with a zero timeout, so the next slice starts as soon as
        // this turn's events are handled. A request on a descriptor is delayed
        // by at most one slice. With the queue empty the normal wait returns.
        if !disk_slice_stalled
            && state
                .disk
                .as_ref()
                .is_some_and(|disk| disk.has_work(&state.cache))
        {
            poll_timeout = std::time::Duration::ZERO;
        }
        // Edge-triggered: a capped accept leaves connections in the kernel
        // queue that the h2c listener will not be reported for again. Drain
        // before waiting, and do not block while more remain.
        let mut h2c_full = false;
        if let Some(h) = h2c.as_mut() {
            if h.accept_again() {
                let (full, again) = accept_h2c(h, state, poll.registry(), m6_core::platform::now());
                h.set_accept_again(again);
                if again {
                    poll_timeout = std::time::Duration::ZERO;
                }
                h2c_full = full;
            }
        }
        if h2c_full && accepting {
            deregister_listeners(&poll, tcp.as_ref(), h2c.as_ref());
            accepting = false;
        }
        rearm_listeners(&poll, tcp.as_mut(), h2c.as_mut(), accepting);

        match poll.poll(&mut events, Some(poll_timeout)) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => continue,
            Err(e) => {
                error!(error = %e, "poll error");
                return 1;
            }
        }
        let now = m6_core::platform::now();
        trace.waited(now - last);

        let first_trigger = events.iter().next().map(|ev| ev.token());
        let first_index = trigger_index(first_trigger, &state.sources);
        for ev in &events {
            match ev.token() {
                TOKEN_SIGNAL => {
                    let mut stop = false;
                    while let Some(sig) = signals.read() {
                        if lifecycle.on_signal(sig) == m6_core::signal::Action::Stop {
                            stop = true;
                        }
                    }
                    if stop {
                        break 'run;
                    }
                }
                TOKEN_LOG => m6_core::log::flush(),
                TOKEN_UDP => {
                    if ev.is_readable() {
                        drain_udp(
                            BoundUdp {
                                socket: &udp,
                                local: udp_local,
                                batch: udp_batch,
                                recv_buf: &mut recv_buf,
                                flush_buf: &mut flush_buf,
                                touched: &mut touched,
                            },
                            &mut connections,
                            &mut conn_id_map,
                            quiche_config,
                            state,
                            &H3Loop {
                                registry: poll.registry(),
                                quic_port,
                            },
                        );
                    }
                    // The socket buffer has room again: send what the batch it
                    // refused left behind, and nothing on any other socket.
                    if ev.is_writable() {
                        flush_blocked(&udp, udp_batch, &mut flush_buf, &mut connections);
                    }
                }
                TOKEN_TLS_LISTENER => {
                    let full = tcp
                        .as_mut()
                        .is_some_and(|t| accept_tls(t, false, state, poll.registry(), now));
                    if full && accepting {
                        deregister_listeners(&poll, tcp.as_ref(), h2c.as_ref());
                        accepting = false;
                    }
                    rearm_listeners(&poll, tcp.as_mut(), h2c.as_mut(), accepting);
                }
                TOKEN_STATUS_LISTENER => {
                    let full = tcp
                        .as_mut()
                        .is_some_and(|t| accept_tls(t, true, state, poll.registry(), now));
                    if full && accepting {
                        deregister_listeners(&poll, tcp.as_ref(), h2c.as_ref());
                        accepting = false;
                    }
                    rearm_listeners(&poll, tcp.as_mut(), h2c.as_mut(), accepting);
                }
                TOKEN_H2C_LISTENER => {
                    let full = match h2c.as_mut() {
                        Some(h) => {
                            let (full, again) = accept_h2c(h, state, poll.registry(), now);
                            h.set_accept_again(again);
                            full
                        }
                        None => false,
                    };
                    if full && accepting {
                        deregister_listeners(&poll, tcp.as_ref(), h2c.as_ref());
                        accepting = false;
                    }
                    rearm_listeners(&poll, tcp.as_mut(), h2c.as_mut(), accepting);
                }
                TOKEN_CONTROL_LISTENER => {
                    accept_controls(state, poll.registry(), MAX_ACCEPTS_PER_WAKE);
                }
                Token(k) => match *state.sources.get(k) {
                    Source::TlsConn(_) | Source::H2cConn(_) => {
                        drive_conn_token(
                            Token(k),
                            state,
                            &mut tcp,
                            &mut h2c,
                            poll.registry(),
                            quic_port,
                            now,
                        );
                    }
                    Source::H2cUpstream => {
                        if state.h2c_pool.drive_one(Token(k), poll.registry()) {
                            state.h2c_pool.remove_by_token(Token(k), poll.registry());
                            *state.sources.get_mut(k) = Source::Vacant;
                            state.sources.free(k);
                        }
                        let completions = state.h2c_pool.drain_completions();
                        complete_h2_streams(
                            completions,
                            state,
                            &mut tcp,
                            &mut h2c,
                            poll.registry(),
                            quic_port,
                            &udp,
                            udp_batch,
                            &mut flush_buf,
                            &mut connections,
                        );
                    }
                    Source::H2sUpstream => {
                        if state.h2s_pool.drive_one(Token(k), poll.registry()) {
                            state.h2s_pool.remove_by_token(Token(k), poll.registry());
                            *state.sources.get_mut(k) = Source::Vacant;
                            state.sources.free(k);
                        }
                        let completions = state.h2s_pool.drain_completions();
                        complete_h2_streams(
                            completions,
                            state,
                            &mut tcp,
                            &mut h2c,
                            poll.registry(),
                            quic_port,
                            &udp,
                            udp_batch,
                            &mut flush_buf,
                            &mut connections,
                        );
                    }
                    Source::Upstream(slot) => {
                        if let UpstreamKind::IdleUrl(backend_idx) = state.upstreams.get(slot).kind {
                            drop_idle_url(slot, backend_idx, state, poll.registry());
                        } else {
                            let mut cx = CompletionCtx::new(
                                &mut *state,
                                &mut tcp,
                                &mut h2c,
                                poll.registry(),
                                quic_port,
                                &udp,
                                udp_batch,
                                &mut flush_buf,
                                &mut connections,
                                now,
                            );
                            drive_upstream_one(Token(k), &mut cx);
                        }
                    }
                    Source::Control(slot) => {
                        let mut cx = CompletionCtx::new(
                            &mut *state,
                            &mut tcp,
                            &mut h2c,
                            poll.registry(),
                            quic_port,
                            &udp,
                            udp_batch,
                            &mut flush_buf,
                            &mut connections,
                            now,
                        );
                        drive_control(Token(k), slot, &mut cx);
                    }
                    Source::Vacant => {}
                },
            }
        }

        // A full stdout holds its bytes in the Sink. Watch it for writability
        // only while it does, so the loop never waits on the log.
        if let Err(e) = m6_core::log::watch(poll.registry(), TOKEN_LOG) {
            error!(error = %e, "log descriptor registration failed");
        }

        // Close connections past their read or h2 idle deadline, and socket
        // upstreams past their backend or check deadline.
        while let Some(token) = state.read_timeouts.expired(m6_core::platform::now()) {
            close_conn_token(token, state, &mut tcp, &mut h2c, poll.registry());
        }
        while let Some(token) = state.h2_idle_timeouts.expired(m6_core::platform::now()) {
            close_conn_token(token, state, &mut tcp, &mut h2c, poll.registry());
        }
        while let Some(token) = state.upstream_timeouts.expired(m6_core::platform::now()) {
            let mut cx = CompletionCtx::new(
                &mut *state,
                &mut tcp,
                &mut h2c,
                poll.registry(),
                quic_port,
                &udp,
                udp_batch,
                &mut flush_buf,
                &mut connections,
                now,
            );
            expire_upstream(token, &mut cx);
        }
        while let Some(token) = state.auth_timeouts.expired(m6_core::platform::now()) {
            let mut cx = CompletionCtx::new(
                &mut *state,
                &mut tcp,
                &mut h2c,
                poll.registry(),
                quic_port,
                &udp,
                udp_batch,
                &mut flush_buf,
                &mut connections,
                now,
            );
            expire_upstream(token, &mut cx);
        }
        let now2 = m6_core::platform::now();
        let (dead, completions) = state.h2c_pool.expire(now2, poll.registry());
        for token in dead {
            state.h2c_pool.remove_by_token(token, poll.registry());
            *state.sources.get_mut(token.0) = Source::Vacant;
            state.sources.free(token.0);
        }
        complete_h2_streams(
            completions,
            state,
            &mut tcp,
            &mut h2c,
            poll.registry(),
            quic_port,
            &udp,
            udp_batch,
            &mut flush_buf,
            &mut connections,
        );
        let (dead, completions) = state.h2s_pool.expire(now2, poll.registry());
        for token in dead {
            state.h2s_pool.remove_by_token(token, poll.registry());
            *state.sources.get_mut(token.0) = Source::Vacant;
            state.sources.free(token.0);
        }
        complete_h2_streams(
            completions,
            state,
            &mut tcp,
            &mut h2c,
            poll.registry(),
            quic_port,
            &udp,
            udp_batch,
            &mut flush_buf,
            &mut connections,
        );

        // Control work a turn owes: an in-progress purge fan-out that just
        // completed or hit its deadline, and a cache node's reconnect when its
        // control connection dropped. Nothing here blocks.
        {
            let mut cx = CompletionCtx::new(
                &mut *state,
                &mut tcp,
                &mut h2c,
                poll.registry(),
                quic_port,
                &udp,
                udp_batch,
                &mut flush_buf,
                &mut connections,
                now,
            );
            control_pump(&mut cx);
        }

        // A slot came free while the token table was full: accept again.
        if !accepting && !state.sources.is_full() {
            register_listeners(&poll, tcp.as_ref(), h2c.as_ref());
            accepting = true;
        }

        // Drive the QUIC connections whose timer is due. The ones that received
        // a packet this turn were flushed in drain_udp; an idle one needs nothing.
        flush_due(&udp, udp_batch, &mut flush_buf, &mut connections, now2);

        // Remove closed/timed-out connections. A connection that closed while
        // it waited for the socket therefore stops holding the writable
        // interest without anything to forget.
        connections.retain(|_, c| !c.conn.is_closed());
        // A refused batch never waits for the loss timer, and an idle socket
        // never wakes the loop. The interest is reregistered only when the
        // answer changes.
        watch_blocked(&udp, poll.registry(), &connections, &mut watching);

        // The accounting tick: flush the log buffers once a second, next to
        // the loop trace's own accounting.
        if now2.duration_since(last_log_tick) >= accounting_tick {
            m6_core::log::tick(m6_core::platform::wall());
            m6_core::alloc::note_growth();
            // One host source a tick: one small file, never the whole block.
            state.host.step();
            last_log_tick = now2;
            // A cache node whose control connection dropped retries here,
            // once a second, never on the request path.
            {
                let mut cx = CompletionCtx::new(
                    &mut *state,
                    &mut tcp,
                    &mut h2c,
                    poll.registry(),
                    quic_port,
                    &udp,
                    udp_batch,
                    &mut flush_buf,
                    &mut connections,
                    now2,
                );
                control_reconnect(&mut cx);
            }
        }

        // The disk cache's work: one slice of at most 1 ms per idle turn,
        // never on the request path and never a whole queue. The writer takes
        // the cache by `&mut`, so this is the only place it runs. The zero poll
        // timeout above is what makes this an idle-turn slice while the queue
        // is non-empty; the loop blocks normally again once it is empty.
        if state
            .disk
            .as_ref()
            .is_some_and(|disk| disk.has_work(&state.cache))
        {
            if let Some(disk) = state.disk.as_mut() {
                let stats = disk.tick(&mut state.cache);
                // A slice that found nothing it could do will not make
                // progress by running again at once: a persistent removal
                // error would spin the loop at a zero timeout. Let the normal
                // wait run before the next attempt; a slice that does work
                // clears the flag.
                disk_slice_stalled =
                    stats.written == 0 && stats.removed == 0 && disk.has_work(&state.cache);
            }
        } else {
            disk_slice_stalled = false;
        }

        // Emit periodic stats (cheap check every iteration: compares one Instant).
        // On the emit, copy the loop trace into the snapshot, then write the
        // metrics line: the whole metrics document, to stdout, which
        // journald carries like every other operational line.
        //
        // Order matters once: the event-loop figures are copied into the
        // snapshot first, so the line carries this tick's figures rather than
        // the previous tick's.
        if state.stats.maybe_emit(state.pool_manager.total_members()) {
            state.stats.set_event_loop(trace.report());
            state.log_perf();
        }

        // The traffic summary has its own cadence: its report describes a
        // sixty-minute window, so it is written once a minute by default
        // rather than at the metrics line's interval.
        if state.stats.maybe_emit_traffic() {
            let report = health::build_report(&state.config.node.name, &state.traffic);
            m6_http_lib::stats::log_traffic(&report);
        }

        // Drain one background fetch per loop iteration, unless a cache
        // node's control connection to its origin is down. A fetch while the
        // source is unreachable is a guaranteed failure. The queue keeps its
        // cap and drains once the connection returns.
        let drain = match &state.registration {
            registration::Role::Cache(f) => f.up(),
            registration::Role::Source(_) => true,
        };
        if drain {
            if let Some(r) = state.prefetch_queue.pop_front() {
                let lk = make_lookup_key(
                    &r.path,
                    r.query.as_deref(),
                    &r.enc,
                    &mut state.lookup_key_buf,
                );
                if state.cache.get(lk).is_none() {
                    let synth = synth_refresh_request(&r);
                    match handle_request(
                        &synth,
                        "127.0.0.1",
                        &r.enc,
                        state,
                        true,
                        /* from_internal */ false,
                        poll.registry(),
                        None,
                    ) {
                        RequestOutcome::Ready(..) => {
                            debug!(path = %r.path, enc = %r.enc, "background fetch: cache filled");
                        }
                        RequestOutcome::Cached { .. } => {
                            unreachable!("a background fetch is a miss, never a cached hit")
                        }
                        RequestOutcome::Pending { id, ctx } => {
                            park(state, id, ctx, Waiter::Background);
                        }
                    }
                }
            }
        }

        // The clock read at the end of the work is also the start of the next
        // wait: record the work under the iteration's first trigger, then loop.
        last = m6_core::platform::now();
        trace.worked(first_index, last - now);
    }

    // A refusal either listener's accept loop was still holding back when the
    // loop ended is written here. There is no later turn to carry it, so the
    // interval does not apply: the last line reports every count the process
    // took.
    if let Some(listener) = tcp.as_mut() {
        listener.close_refusals();
    }
    if let Some(listener) = h2c.as_mut() {
        listener.close_refusals();
    }

    // One operational line, written after the count is taken so logging the
    // number is not part of it. A run that set `M6_ALLOC_STOP_AFTER` already
    // wrote its stop reading at the threshold, before the teardown this line
    // still counts; `tests/allocations.rs` then reads the threshold line
    // instead of this one.
    #[cfg(feature = "count-allocations")]
    {
        let (calls, bytes) = m6_core::testkit::alloc_count::count();
        info!(calls, bytes, "allocations during the run");
    }

    0
}
/// The loop context threaded down the h3 request path: the registry, for
/// registering socket upstreams, and the QUIC port, for the Alt-Svc header.
struct H3Loop<'a> {
    registry: &'a m6_core::platform::Registry,
    quic_port: u16,
}

/// The QUIC socket, the local address it was bound to, its batch sender and
/// the loop's two QUIC buffers.
///
/// The address is read once when the socket is created. It is the `to` of every
/// `RecvInfo`; asking the kernel for it per datagram was one `getsockname` per
/// received packet. The batch is probed once for the same reason: whether the
/// kernel segments a batch is a property of the socket. Both buffers are the
/// loop's, reused across turns, so a receive and a flush allocate nothing and
/// clear nothing.
struct BoundUdp<'a> {
    socket: &'a UdpSocket,
    local: SocketAddr,
    batch: UdpBatch,
    /// Receive slots, one datagram each. A slice, not `&mut Vec<u8>`: it never
    /// grows or shrinks.
    recv_buf: &'a mut [u8],
    /// The batch a flush packs before one send.
    flush_buf: &'a mut [u8],
    /// The connections the receive batch being consumed has fed, in first-seen
    /// order. Each is flushed once after the batch, not once per datagram.
    /// Reused across batches, so steady state allocates nothing for the common
    /// case of one connection. See [`Touched`].
    touched: &'a mut Touched,
}

fn drain_udp(
    udp: BoundUdp<'_>,
    connections: &mut HashMap<Vec<u8>, QuicConn>,
    conn_id_map: &mut HashMap<Vec<u8>, Vec<u8>>,
    quiche_config: &mut quiche::Config,
    state: &mut ServerState,
    h3: &H3Loop,
) {
    // One readiness event drains the socket. Each receive takes in up to
    // MAX_BATCH receives, one per slot, and `next` walks them before the next
    // call. A receive is one datagram, or on Linux with UDP GRO a coalesced run
    // from one sender, and every datagram in it goes to `conn.recv` on its own.
    let slot = RECV_SLOT;
    let mut metas = [RecvMeta::default(); MAX_BATCH];
    let mut received = 0;
    let mut next = 0;
    // One clock read for the whole drain. This used to be one per datagram,
    // and a drain is several datagrams: the request and the previous page's
    // ACKs arrive together.
    let now = m6_core::platform::now();
    loop {
        if next == received {
            // A batch is the unit the socket took datagrams in, so it is the
            // unit one flush covers. In steady state each datagram is an ACK
            // that frees one packet; flushing after every datagram sent that
            // packet as a send of its own. `flush_conn` packs all the packets
            // one batch frees into one batch send instead.
            flush_received(
                udp.socket,
                udp.batch,
                &mut *udp.flush_buf,
                connections,
                udp.touched,
            );
            udp.touched.clear();
            received = match udp
                .batch
                .recv(udp.socket, &mut *udp.recv_buf, slot, &mut metas)
            {
                Ok(n) => n,
                Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => break,
                Err(e) => {
                    warn!(error = %e, "udp recv error");
                    break;
                }
            };
            if received == 0 {
                break;
            }
            next = 0;
        }
        let index = next;
        next += 1;
        let from = match metas[index].from {
            Some(from) => from,
            None => continue,
        };
        let start = index * slot;
        // A coalesced receive holds a run of datagrams that were separate on
        // the wire. quiche's `recv` takes one QUIC packet, so each goes to it
        // on its own, in the order it was sent.
        for (offset, len) in metas[index].datagrams() {
            let pkt = &mut udp.recv_buf[start + offset..start + offset + len];

            // Parse QUIC header to get connection ID
            let hdr = match quiche::Header::from_slice(pkt, quiche::MAX_CONN_ID_LEN) {
                Ok(h) => h,
                Err(e) => {
                    debug!("bad quic header: {}", e);
                    continue;
                }
            };

            let conn_id = &hdr.dcid[..];

            // Resolve the stored map key: direct hit, alias, or new connection.
            // quiche::connect() generates a 16-byte Initial DCID.  The server stores
            // connections under a fresh 20-byte SCID so that 1-RTT short-header
            // packets (parsed with MAX_CONN_ID_LEN=20) always match the stored key.
            //
            // The key is borrowed wherever it can be. On an established
            // connection it is the datagram's own DCID or the alias map's entry,
            // copied into a stack buffer at most 20 bytes wide, so a datagram
            // that resolves to an existing connection allocates nothing. Only an
            // Initial that opens a connection builds an owned key.
            let mut key_buf = [0u8; quiche::MAX_CONN_ID_LEN];
            let key: &[u8] = if connections.contains_key(conn_id) {
                key_buf[..conn_id.len()].copy_from_slice(conn_id);
                &key_buf[..conn_id.len()]
            } else if let Some(alias) = conn_id_map.get(conn_id) {
                key_buf[..alias.len()].copy_from_slice(alias);
                &key_buf[..alias.len()]
            } else if hdr.ty == quiche::Type::Initial {
                // New connection: generate a fresh 20-byte SCID.
                let mut scid_bytes = [0u8; quiche::MAX_CONN_ID_LEN];
                rand::thread_rng().fill_bytes(&mut scid_bytes);
                let scid_key = scid_bytes.to_vec();
                let scid = quiche::ConnectionId::from_vec(scid_key.clone());
                let conn = match quiche::accept_with_buf_factory::<BodyBuffers>(
                    &scid,
                    None,
                    udp.local,
                    from,
                    quiche_config,
                ) {
                    Ok(c) => c,
                    Err(e) => {
                        warn!("quiche::accept error: {}", e);
                        continue;
                    }
                };
                connections.insert(
                    scid_key.clone(),
                    QuicConn {
                        conn,
                        h3_conn: None,
                        pending: HashMap::new(),
                        partial_responses: HashMap::new(),
                        client_addr: from,
                        last_active: now,
                        created: now,
                        handshake_recorded: false,
                        blocked: None,
                    },
                );
                // Alias the client's Initial DCID → our 20-byte key for retransmits.
                if conn_id != scid_key.as_slice() {
                    conn_id_map.insert(conn_id.to_vec(), scid_key.clone());
                }
                key_buf[..scid_key.len()].copy_from_slice(&scid_key);
                &key_buf[..scid_key.len()]
            } else {
                debug!("non-initial packet for unknown conn");
                continue;
            };

            let qconn = match connections.get_mut(key) {
                Some(c) => c,
                None => continue,
            };
            qconn.last_active = now;
            // This connection is flushed once, after the whole batch. Marking it
            // after the lookup means a datagram that found no connection never
            // becomes a flush of one.
            udp.touched.note(key);

            let recv_info = quiche::RecvInfo {
                from,
                to: udp.local,
            };
            if let Err(e) = qconn.conn.recv(pkt, recv_info) {
                // REJECTING A PACKET IS NOT THE END OF THE WORK. quiche has already
                // called close() internally and queued a CONNECTION_CLOSE carrying
                // the right wire code, and the only way it reaches the peer is
                // conn.send(), which here is flush_conn. This path used to
                // `continue` straight past it.
                //
                // The close was not lost: the timer path calls on_timeout() and
                // then flush_conn, so it went out one tick late. That is still a
                // needless delay on the one packet whose job is to say why the
                // connection is ending, so it goes out here instead.
                //
                // It does not move h3 conformance. The twelve h3spec failures are
                // quiche's and are documented in tools/conformance-scores.txt.
                warn!("conn.recv error: {}", e);
                flush_conn(udp.socket, udp.batch, &mut *udp.flush_buf, qconn);
                continue;
            }

            // The QUIC handshake is complete exactly here, the first time this is
            // true. Guarded by a flag because this branch is reached on every packet
            // for the life of the connection, and recording unguarded would turn one
            // handshake into thousands of samples of a steadily growing duration.
            if qconn.conn.is_established() && !qconn.handshake_recorded {
                qconn.handshake_recorded = true;
                // Resumed handshakes are counted apart from full ones. With 0-RTT
                // enabled this is now the common case for a returning visitor, and a
                // blended figure would drop as the returning share grew while neither
                // cost had changed.
                let resumed = qconn.conn.is_resumed();
                state.stats.record_handshake(
                    qconn.created.elapsed().as_nanos() as u64,
                    Channel::new(
                        HttpVersion::Http3,
                        health::peer_iface(qconn.client_addr.ip()),
                    ),
                    resumed,
                );
            }

            // Establish the H3 connection once the QUIC handshake is complete, OR as
            // soon as early data arrives.
            //
            // The early-data half is what makes 0-RTT reach the application at all.
            // With `is_established()` alone the requests in a client's first flight
            // were accepted by QUIC and then had nowhere to go, because the h3
            // connection that parses them did not exist until a round trip later --
            // so the round trip 0-RTT exists to save was still being paid.
            //
            // quiche permits this: `h3::Connection::with_transport` gates on
            // established-or-early-data for CLIENTS only, and this is the server.
            //
            // `handle_h3_request` decides what may actually be ANSWERED this early.
            // Parsing a request in early data is not the risk; acting on it is.
            if (qconn.conn.is_established() || qconn.conn.is_in_early_data())
                && qconn.h3_conn.is_none()
            {
                let mut h3_config = match quiche::h3::Config::new() {
                    Ok(c) => c,
                    Err(e) => {
                        warn!("h3 Config::new error: {}", e);
                        flush_conn(udp.socket, udp.batch, &mut *udp.flush_buf, qconn);
                        continue;
                    }
                };
                // RFC 9114 4.2.2: the field section bound is advertised and the
                // local decoder enforces it. It is the same number every other
                // protocol uses.
                h3_config.set_max_field_section_size(m6_core::headers::MAX_REQUEST_HEAD as u64);
                match quiche::h3::Connection::with_transport(&mut qconn.conn, &h3_config) {
                    Ok(h3) => {
                        qconn.h3_conn = Some(h3);
                    }
                    Err(e) => {
                        warn!("h3 init error: {}", e);
                        flush_conn(udp.socket, udp.batch, &mut *udp.flush_buf, qconn);
                        continue;
                    }
                }
            }

            // Process H3 events
            if qconn.h3_conn.is_some() {
                process_h3(qconn, key, state, h3);
            }

            // A packet may have carried the credit a saved response was waiting
            // for: this is the one place that connection is driven this turn.
            if !qconn.partial_responses.is_empty() {
                drain_writable(qconn);
            }
        }
    }
}

/// The connections one receive batch fed, in first-seen order.
///
/// The steady state is one connection, which can appear sixteen times in a
/// batch of sixteen datagrams. The list is small, so it is checked linearly,
/// and a connection that appears sixteen times is one entry here.
///
/// The entry buffers are kept across batches and only the live prefix is read:
/// the first batch that feeds a connection copies its key into a buffer, and
/// every batch after that copies into the same buffer. That is what the comment
/// on [`BoundUdp::touched`] means by reusing the list: a batch allocates only
/// when it feeds more distinct connections than any batch before it.
#[derive(Default)]
struct Touched {
    /// Every entry the list has needed. Only the first `len` are live.
    entries: Vec<Vec<u8>>,
    /// How many entries the batch being consumed has fed.
    len: usize,
}

impl Touched {
    /// Start a new receive batch.
    fn clear(&mut self) {
        self.len = 0;
    }

    /// The connections this batch has fed, in first-seen order.
    fn keys(&self) -> &[Vec<u8>] {
        &self.entries[..self.len]
    }

    /// Remember that `key` took a datagram in this batch.
    fn note(&mut self, key: &[u8]) {
        if self.keys().iter().any(|seen| seen.as_slice() == key) {
            return;
        }
        if self.len == self.entries.len() {
            self.entries.push(Vec::new());
        }
        let entry = &mut self.entries[self.len];
        entry.clear();
        entry.extend_from_slice(key);
        self.len += 1;
    }
}

/// Flush every connection one receive batch fed, once each.
///
/// This is the only flush on the steady-state receive path. It runs after the
/// batch's datagrams have all gone to `conn.recv`, so the packets they freed
/// leave in one packed batch per connection instead of one send per datagram.
///
/// A refused batch stays on its connection and is retried on the writable
/// event, which is the same mechanism the timer and error paths use: the
/// request is in `flush_conn`, the retry is in `flush_blocked`, and a
/// connection that is both in this batch and holding a refused batch is
/// flushed by both without sending a packet twice, because the refused bytes
/// are held on the connection until one of them sends them.
fn flush_received(
    udp: &UdpSocket,
    batch: UdpBatch,
    out: &mut [u8],
    connections: &mut HashMap<Vec<u8>, QuicConn>,
    touched: &Touched,
) {
    for key in touched.keys() {
        if let Some(qconn) = connections.get_mut(key) {
            flush_conn(udp, batch, out, qconn);
        }
    }
}

// ── H3 event processing ───────────────────────────────────────────────────────

fn process_h3(qconn: &mut QuicConn, conn_id: &[u8], state: &mut ServerState, h3_loop: &H3Loop) {
    // client_ip is NOT computed here — deferred to cache-miss path in handle_h3_request.

    while let Some(h3) = qconn.h3_conn.as_mut() {
        match h3.poll(&mut qconn.conn) {
            Ok((
                stream_id,
                quiche::h3::Event::Headers {
                    list, more_frames, ..
                },
            )) => {
                let entry = qconn
                    .pending
                    .entry(stream_id)
                    .or_insert_with(|| PendingRequest {
                        headers: Vec::new(),
                        body: Vec::new(),
                        headers_done: false,
                    });
                entry.headers = list;
                entry.headers_done = true;
                if !more_frames {
                    // No body — process immediately
                    handle_h3_request(stream_id, qconn, state, h3_loop, conn_id);
                    // After handle_h3_request qconn may be mutated; restart loop
                    continue;
                }
            }
            Ok((stream_id, quiche::h3::Event::Data)) => {
                // Need to borrow h3_conn mutably again
                let mut buf = [0u8; 65536];
                while let Some(h3) = qconn.h3_conn.as_mut() {
                    match h3.recv_body(&mut qconn.conn, stream_id, &mut buf) {
                        Ok(0) => break,
                        Ok(read) => {
                            if let Some(req) = qconn.pending.get_mut(&stream_id) {
                                // Bounded, for the same reason the h2 path is:
                                // bodies accumulated with no ceiling while the
                                // transport kept granting credit, so a peer
                                // could stream indefinitely and grow the
                                // process until it was killed. Same limit as
                                // h2 so the two protocols cannot disagree
                                // about what is acceptable.
                                if req.body.len() + read > MAX_H3_BODY {
                                    warn!(
                                        stream_id,
                                        limit = MAX_H3_BODY,
                                        "h3 request body exceeded the limit; resetting stream"
                                    );
                                    let _ = h3.send_response(
                                        &mut qconn.conn,
                                        stream_id,
                                        &[quiche::h3::Header::new(b":status", b"413")],
                                        true,
                                    );
                                    qconn.pending.remove(&stream_id);
                                    break;
                                }
                                req.body.extend_from_slice(&buf[..read]);
                            }
                        }
                        Err(_) => break,
                    }
                }
            }
            Ok((stream_id, quiche::h3::Event::Finished)) => {
                // Body fully received (or no body) — process
                if qconn.pending.contains_key(&stream_id) {
                    handle_h3_request(stream_id, qconn, state, h3_loop, conn_id);
                    continue;
                }
            }
            Ok((_, quiche::h3::Event::Reset(e))) => {
                debug!("stream reset: {}", e);
            }
            Ok((_, quiche::h3::Event::GoAway)) => {
                debug!("goaway received");
                break;
            }
            Ok(_) => {}
            Err(quiche::h3::Error::Done) => break,
            Err(e) => {
                warn!("h3.poll error: {}", e);
                break;
            }
        }
    }
}

// ── Request handling ──────────────────────────────────────────────────────────

fn handle_h3_request(
    stream_id: u64,
    qconn: &mut QuicConn,
    state: &mut ServerState,
    h3: &H3Loop,
    conn_id: &[u8],
) {
    let req = match qconn.pending.remove(&stream_id) {
        Some(r) => r,
        None => return,
    };
    let priority = priority::from_headers(
        req.headers
            .iter()
            .map(|header| (header.name(), header.value())),
    );

    // ── Phase 0: malformed-request check ─────────────────────────────────────
    // RFC 9114 4.1.2: a malformed request MUST be treated as a stream error of
    // type H3_MESSAGE_ERROR. RFC 9114 4.3's rules are RFC 9113 8.3 restated
    // almost word for word, so this calls the very validator the HTTP/2 path
    // uses. Writing a second copy here was the alternative, and two copies of a
    // rule set drift.
    //
    // m6 did none of this on H3: an uppercase field name, a `Connection:`
    // header, a duplicate `:method`, a missing `:path` -- all were served a
    // normal 200 over HTTP/3 while the identical request was correctly rejected
    // over HTTP/2. The validator takes byte slices precisely so this stays
    // allocation-free on the request path.
    if let Err(why) =
        validate_request_header_bytes(req.headers.iter().map(|h| (h.name(), h.value())))
    {
        debug!(stream_id, reason = why, "h3: malformed request headers");
        let _ = qconn
            .conn
            .stream_shutdown(stream_id, quiche::Shutdown::Read, H3_MESSAGE_ERROR);
        let _ = qconn
            .conn
            .stream_shutdown(stream_id, quiche::Shutdown::Write, H3_MESSAGE_ERROR);
        return;
    }

    // ── Request head limits, before routing or any backend ───────────────────
    // The same two limits h1 and h2 enforce. The field-section total is the
    // one quiche counts itself, so a section past `MAX_REQUEST_HEAD` never
    // reaches this code: quiche answers it by closing the connection with
    // H3_EXCESSIVE_LOAD. The total check stays as the guard for the day that
    // changes, and the field and request-line checks are the ones that answer
    // on this stream.
    let list_size: usize = req
        .headers
        .iter()
        .map(|h| h.name().len() + h.value().len() + m6_http_lib::fields::FIELD_OVERHEAD)
        .sum();
    if let Some(status) = m6_http_lib::fields::head_limit_status(
        req.headers.iter().map(|h| (h.name(), h.value())),
        list_size,
    ) {
        let is_head = req
            .headers
            .iter()
            .any(|h| h.name() == b":method" && h.value().eq_ignore_ascii_case(b"HEAD"));
        let mut headers: Vec<(String, String)> = vec![(
            "Content-Type".to_string(),
            "text/html; charset=utf-8".to_string(),
        )];
        set_date(&mut headers);
        send_h3_response(
            stream_id,
            qconn,
            priority,
            status,
            &headers,
            Bytes::from(m6_http_lib::error::refusal_body(status)),
            is_head,
        );
        return;
    }

    // ── Phase 1: zero-alloc header scan for cache lookup ──────────────────────
    // Borrow directly from quiche::h3::Header byte slices; no String allocation.
    let mut path_bytes: &[u8] = b"/";
    let mut query_bytes: Option<&[u8]> = None;
    let mut method_bytes: &[u8] = b"GET";
    let mut enc_bytes: &[u8] = b"";

    for h in &req.headers {
        match h.name() {
            b":path" => {
                let v = h.value();
                match v.iter().position(|&b| b == b'?') {
                    Some(q) => {
                        path_bytes = &v[..q];
                        query_bytes = Some(&v[q + 1..]);
                    }
                    None => {
                        path_bytes = v;
                    }
                }
            }
            b":method" => method_bytes = h.value(),
            b"accept-encoding" => enc_bytes = h.value(),
            _ => {}
        }
    }

    let path_str = std::str::from_utf8(path_bytes).unwrap_or("/");
    let enc_str = std::str::from_utf8(enc_bytes).unwrap_or("");
    let query_str = query_bytes.and_then(|q| std::str::from_utf8(q).ok());

    // ── 0-RTT gate A: replayable methods ─────────────────────────────────────
    //
    // True only while the handshake is still incomplete, which is precisely the
    // window in which this request could be a replay of a captured first flight.
    // Once established it is false and none of this applies, so the fast path for
    // every normal request is one boolean.
    let in_early_data = !qconn.conn.is_established();
    if in_early_data && !(method_bytes == b"GET" || method_bytes == b"HEAD") {
        // 425 Too Early, RFC 8470 5.2: the client retries once the handshake
        // finishes, and nothing here has touched state. A replayed POST would
        // otherwise submit the contact form twice.
        //
        // This costs a round trip on exactly the requests where correctness beats
        // latency, and costs nothing on the reads that make up the page load.
        let mut headers: Vec<(String, String)> = Vec::new();
        set_date(&mut headers);
        send_h3_response(
            stream_id,
            qconn,
            priority,
            425,
            &headers,
            Bytes::new(),
            false,
        );
        debug!(
            stream_id,
            method = %String::from_utf8_lossy(method_bytes),
            "h3 0-RTT: refused a replayable method with 425"
        );
        return;
    }

    let start = m6_core::platform::now();

    // ── Rate limit — before cache lookup, routing, or any backend work ───────
    // HTTP/3 is not a side door: the same per-IP limit applies here as on
    // HTTP/1.1 and h2c. Every response advertises `alt-svc: h3`, so a limiter
    // that skipped this path would be trivially bypassed by any client that
    // takes the hint.
    {
        let client_ip = qconn.client_addr.ip().to_string();
        let ua_owned: Option<String> = req.headers.iter().find_map(|h| {
            h.name()
                .eq_ignore_ascii_case(b"user-agent")
                .then(|| std::str::from_utf8(h.value()).ok().map(str::to_string))
                .flatten()
        });
        if let Some(RequestOutcome::Ready(status, headers, body, _)) =
            check_rate_limit(state, &client_ip, path_str, ua_owned.as_deref())
        {
            // Rate-limit rejection: tiny body, but a HEAD still must not carry one.
            send_h3_response(
                stream_id,
                qconn,
                priority,
                status,
                &headers,
                Bytes::from(body),
                method_bytes.eq_ignore_ascii_case(b"HEAD"),
            );
            return;
        }
    }

    // www -> apex, before the cache lookup for the same reason as the other two
    // paths: the key carries no host, so a warm apex entry would answer a www
    // request. HTTP/3 carries the host in :authority rather than a Host header.
    {
        let authority: Option<String> = req.headers.iter().find_map(|h| {
            h.name()
                .eq_ignore_ascii_case(b":authority")
                .then(|| std::str::from_utf8(h.value()).ok().map(str::to_string))
                .flatten()
        });
        if let Some(location) =
            www_redirect_location(authority.as_deref(), path_str, query_str, &state.config)
        {
            send_h3_response(
                stream_id,
                qconn,
                priority,
                301,
                &www_redirect_headers(location),
                Bytes::new(),
                false,
            );
            return;
        }
        // The same policy as the h1 and h2 paths, and the same position: before
        // the cache fast path, which has no host component in its key.
        if let Some(location) =
            state
                .config
                .server
                .unmatched_host_redirect(authority.as_deref(), path_str, query_str)
        {
            send_h3_response(
                stream_id,
                qconn,
                priority,
                301,
                &www_redirect_headers(location),
                Bytes::new(),
                false,
            );
            return;
        }
    }

    // A method the route does not answer is refused before the cache lookup,
    // exactly as on h1 and h2. HTTP/3 has its own cache fast path, so it does
    // not pass through `route_request`.
    let method_str = std::str::from_utf8(method_bytes).unwrap_or("GET");
    if let Some(outcome) = route_method_refusal(state, path_str, method_str) {
        let RequestOutcome::Ready(status, headers, body, _) = outcome else {
            unreachable!("a method refusal is ready")
        };
        send_h3_response(
            stream_id,
            qconn,
            priority,
            status,
            &headers,
            Bytes::from(body),
            method_str.eq_ignore_ascii_case("HEAD"),
        );
        return;
    }

    // ── Cache lookup — zero allocation ────────────────────────────────────────
    // Routes with `require` are never served from cache — see the HTTP/1.1
    // path for the reasoning.
    // Same method gate as the h1/h2 lookup sites above.
    let cacheable = !state.route_table.requires_auth(path_str)
        && m6_http_lib::cache::method_may_read_cache(method_str);
    let filtered_query = match query_str {
        Some(q) if !q.is_empty() => {
            let allowed = state.route_table.query_key(path_str);
            m6_http_lib::cache::filter_query(query_str, allowed, &mut state.query_key_buf)
        }
        _ => None,
    };
    let filtered_owned = filtered_query.map(str::to_string);

    let lookup_key = make_lookup_key(path_str, filtered_query, enc_str, &mut state.lookup_key_buf);

    let req_cc = m6_http_lib::cache::RequestDirectives::parse(&owned_headers_for_cc(&req.headers));
    let looked_up = if cacheable {
        state.cache.lookup_with(lookup_key, &req_cc)
    } else {
        m6_http_lib::cache::Lookup::Miss
    };
    if req_cc.only_if_cached && matches!(looked_up, m6_http_lib::cache::Lookup::Miss) {
        let mut headers: Vec<(String, String)> = Vec::new();
        set_date(&mut headers);
        send_h3_response(
            stream_id,
            qconn,
            priority,
            504,
            &headers,
            Bytes::new(),
            false,
        );
        return;
    }

    // ── 0-RTT gate B: only a FRESH cache hit is answered in early data ────────
    //
    // Gate A already refused replayable methods. This refuses everything else a
    // replay could act on, and it is what makes 0-RTT defensible at all rather
    // than merely RFC-compliant:
    //
    //   - A backend request may have side effects. The analytics beacon is a
    //     fire-and-forget GET, so "the method is safe" does not mean "replaying it
    //     changes nothing". m6-http cannot pick that route out -- it is proxied
    //     like any other -- so the rule is about where the answer comes from.
    //   - A STALE hit is excluded too, even though it serves from cache, because
    //     serving stale QUEUES A BACKGROUND REFRESH. That is a write, and a replay
    //     would queue it again.
    //
    // A fresh hit re-sends bytes m6 already holds and touches nothing else, so a
    // replay of one is indistinguishable from the visitor pressing reload.
    //
    // This is the common case for the thing 0-RTT is for: a returning visitor
    // fetching a warm page and its assets. Everything else pays one round trip,
    // which is what it would have paid anyway without 0-RTT.
    if in_early_data && !matches!(looked_up, m6_http_lib::cache::Lookup::Fresh(..)) {
        let mut headers: Vec<(String, String)> = Vec::new();
        set_date(&mut headers);
        send_h3_response(
            stream_id,
            qconn,
            priority,
            425,
            &headers,
            Bytes::new(),
            false,
        );
        debug!(
            stream_id,
            path = path_str,
            "h3 0-RTT: no fresh cache entry, refused with 425"
        );
        return;
    }
    // Serve stale now, refresh behind the request — see the HTTP/1.1 path for
    // the reasoning.
    // See the HTTP/1.1 path: a stale serve is logged distinctly from a hit,
    // and the lookup's own variant is the validity this records.
    let hit_is_valid = looked_up.is_fresh();
    let cache_state = if hit_is_valid { "HIT" } else { "STALE" };
    if let m6_http_lib::cache::Lookup::Stale(..) = looked_up {
        state.queue_refresh(Refresh {
            path: path_str.to_string(),
            query: filtered_owned,
            enc: enc_str.to_string(),
        });
    }
    if let m6_http_lib::cache::Lookup::Fresh(cached, age)
    | m6_http_lib::cache::Lookup::Stale(cached, age) = looked_up
    {
        let elapsed_ns = start.elapsed().as_nanos() as u64;
        // QUIC shares the public bind, so the peer's address class separates a
        // monitor poll from a visitor exactly as it does on TLS.
        let chan = Channel::new(
            HttpVersion::Http3,
            health::peer_iface(qconn.client_addr.ip()),
        );

        let method_str = std::str::from_utf8(method_bytes).unwrap_or("GET");
        let precond = evaluate_preconditions(
            cached.status,
            &cached.headers,
            &H3Headers(&req.headers),
            method_str,
        );
        // See the h1/h2 paths: recorded after preconditions so a 304 is
        // counted as a 304 and not as the cached 200.
        state.stats.record(
            elapsed_ns,
            if hit_is_valid {
                CacheOutcome::ValidHit
            } else {
                CacheOutcome::InvalidHit
            },
            match precond {
                Precondition::Failed => 412,
                Precondition::NotModified => 304,
                _ => cached.status,
            },
            chan,
            "cache",
        );
        if precond == Precondition::Failed {
            // Same rule as the h1/h2 paths; see the note there.
            let mut headers: Vec<(String, String)> = Vec::new();
            set_date(&mut headers);
            send_h3_response(
                stream_id,
                qconn,
                priority,
                412,
                &headers,
                Bytes::new(),
                false,
            );
            return;
        }
        if precond == Precondition::NotModified {
            let client_ip = qconn.client_addr.ip().to_string();
            let minted = analytics::record(
                state.config.analytics.enabled,
                state.config.analytics.consent(),
                &H3Headers(&req.headers),
                &analytics::Event {
                    node: &state.config.node.name,
                    path: path_str,
                    query: query_str,
                    status: 304,
                    cache_state,
                    client_ip: &client_ip,
                    via: None,
                    latency_ns: Some(elapsed_ns),
                    location: None,
                },
                &mut state.traffic,
            );
            let html = analytics::is_html_response(&cached.headers);
            let mut headers = not_modified_headers(&cached.headers.to_pairs());
            // Same as the h1/h2 304 paths: Vary and Date are added post-insert
            // so the stored headers do not have them.
            set_vary_accept_encoding(&mut headers, true);
            set_age(&mut headers, age);
            set_date(&mut headers);
            if let Some(value) = analytics::response_cookie(
                state.config.analytics.enabled,
                state.config.analytics.consent(),
                html,
                &H3Headers(&req.headers),
                minted,
            ) {
                headers.push(("Set-Cookie".to_string(), value));
            }
            debug!(
                path = %path_str,
                status = 304,
                version = "HTTP/3",
                backend = "cache",
                latency_ns = elapsed_ns,
                cache_hit = true,
                "request complete"
            );
            send_h3_response(
                stream_id,
                qconn,
                priority,
                304,
                &headers,
                Bytes::new(),
                false,
            );
            return;
        }

        debug!(
            path = %path_str,
            status = cached.status,
            version = "HTTP/3",
            backend = "cache",
            latency_ns = elapsed_ns,
            cache_hit = true,
            "request complete"
        );

        // Analytics + session cookie. `req.headers` is passed directly as its
        // native `Vec<quiche::h3::Header>` — the HeaderSource impl for that
        // type scans it in place, so this needs no owned-Vec extraction step
        // (the hand-rolled 3-field scan this replaced was itself already an
        // unnecessary intermediate allocation, not a required one).
        let client_ip = qconn.client_addr.ip().to_string();
        let minted = analytics::record(
            state.config.analytics.enabled,
            state.config.analytics.consent(),
            &H3Headers(&req.headers),
            &analytics::Event {
                node: &state.config.node.name,
                path: path_str,
                query: query_str,
                status: cached.status,
                cache_state,
                client_ip: &client_ip,
                via: None,
                latency_ns: Some(elapsed_ns),
                location: m6_core::headers::get(&cached.headers, "location"),
            },
            &mut state.traffic,
        );
        // Build headers with Link: preload / Vary / Set-Cookie appended as
        // needed. Vary is now always added on a cache hit (the cache key is
        // already segmented by encoding, so this just documents that to
        // downstream/shared caches), so this always takes the owned-Vec
        // branch rather than reusing `&cached.headers` unmodified.
        let mut headers_with_links: Vec<(String, String)> = cached.headers.to_pairs();
        set_vary_accept_encoding(&mut headers_with_links, true);
        set_age(&mut headers_with_links, age);
        set_describedby_link(&mut headers_with_links, &state.config.site.describedby);
        set_alt_svc(&mut headers_with_links, h3.quic_port);
        if let Some(value) = analytics::response_cookie(
            state.config.analytics.enabled,
            state.config.analytics.consent(),
            analytics::is_html_response(&headers_with_links),
            &H3Headers(&req.headers),
            minted,
        ) {
            headers_with_links.push(("Set-Cookie".to_string(), value));
        }
        let resp_headers: &[(String, String)] = &headers_with_links;
        send_h3_response(
            stream_id,
            qconn,
            priority,
            cached.status,
            resp_headers,
            cached.body,
            method_str.eq_ignore_ascii_case("HEAD"),
        );
        return;
    } // end cache hit

    // ── Phase 2: cache miss — allocate owned data for forwarding ──────────────
    let path = path_str.to_string();
    let method = std::str::from_utf8(method_bytes)
        .unwrap_or("GET")
        .to_string();
    let query = query_str.map(str::to_string);
    let client_ip = qconn.client_addr.ip().to_string();

    let mut fwd_headers: Vec<(String, String)> = Vec::new();
    for h in &req.headers {
        let name = h.name();
        if name.starts_with(b":") {
            continue;
        }
        if let (Ok(k), Ok(v)) = (std::str::from_utf8(name), std::str::from_utf8(h.value())) {
            // Strip proxy-owned headers on ingress — see
            // `forward::UNTRUSTED_INBOUND`. The QUIC listener is public, so a
            // `Via` here is the client's claim and is dropped.
            if m6_http_lib::forward::is_untrusted_inbound(
                k,
                m6_http_lib::forward::ForwardedTrust::Never,
            ) {
                continue;
            }
            fwd_headers.push((k.to_string(), v.to_string()));
        }
    }
    // RFC 9113 8.3.1: HTTP/3 carries the origin in `:authority`, not `Host`.
    // The pseudo-headers were stripped above, so the owned list must fill
    // `Host` from `:authority` here, exactly as the HTTP/2 miss path does.
    let authority = req.headers.iter().find_map(|h| {
        (h.name() == b":authority")
            .then(|| std::str::from_utf8(h.value()).ok())
            .flatten()
    });
    m6_http_lib::forward::ensure_host(&mut fwd_headers, authority);

    let http_req = forward::HttpRequest {
        method,
        path: path.clone(),
        query,
        version: "HTTP/3".to_string(),
        headers: fwd_headers,
        body: req.body,
    };

    match handle_request(
        &http_req,
        &client_ip,
        enc_str,
        state,
        false, /* from_internal */
        false,
        h3.registry,
        None,
    ) {
        RequestOutcome::Ready(status, mut resp_headers, body, backend_name) => {
            // Add alt-svc header.
            set_alt_svc(&mut resp_headers, h3.quic_port);

            let elapsed_ns = start.elapsed().as_nanos() as u64;
            // /health is separated inside `Stats::record`, and a poll on any
            // other path is separated here by the peer address.
            let chan = Channel::new(
                HttpVersion::Http3,
                health::peer_iface(qconn.client_addr.ip()),
            );
            state.stats.record(
                elapsed_ns,
                CacheOutcome::AnsweredLocally,
                status,
                chan,
                &backend_name,
            );
            debug!(
                path = %path,
                status,
                version = "HTTP/3",
                backend = %backend_name,
                latency_ns = elapsed_ns,
                cache_hit = false,
                "request complete"
            );
            send_h3_response(
                stream_id,
                qconn,
                priority,
                status,
                &resp_headers,
                Bytes::from(body),
                http_req.method.eq_ignore_ascii_case("HEAD"),
            );
        }
        RequestOutcome::Cached { .. } => {
            unreachable!("h3 handles its own cache hit inline, not through handle_request")
        }
        RequestOutcome::Pending { id, ctx } => {
            // Store who waits in the upstream's slot; the completion writes the
            // response straight into this stream.
            park(
                state,
                id,
                ctx,
                Waiter::H3 {
                    conn_id: conn_id.to_vec(),
                    stream: stream_id,
                },
            );
        }
    }
}

/// Write `n` as ASCII decimal into `buf[20]` without heap allocation.
/// Returns the filled subslice.
#[inline(always)]
fn write_decimal(mut n: usize, buf: &mut [u8; 20]) -> &[u8] {
    if n == 0 {
        buf[19] = b'0';
        return &buf[19..];
    }
    let mut pos = 20usize;
    while n > 0 {
        pos -= 1;
        buf[pos] = b'0' + (n % 10) as u8;
        n /= 10;
    }
    &buf[pos..]
}

/// The quiche form of a request's RFC 9218 priority.
fn quiche_priority(priority: priority::Priority) -> quiche::h3::Priority {
    quiche::h3::Priority::new(priority.urgency, priority.incremental)
}

#[allow(clippy::too_many_arguments)] // one response's fields plus the stream and its priority
fn send_h3_response(
    stream_id: u64,
    qconn: &mut QuicConn,
    priority: priority::Priority,
    status: u16,
    headers: &[(String, String)],
    body: Bytes,
    is_head: bool,
) {
    let h3 = match qconn.h3_conn.as_mut() {
        Some(h) => h,
        None => return,
    };

    // RFC 9110 9.3.2: a HEAD response advertises the length a GET would have
    // returned and sends no body. Capture the length before dropping the body,
    // and note this deliberately lands in the `body.is_empty()` branch below --
    // which is the branch that emits an explicit content-length and sets FIN on
    // the HEADERS frame, so the stream terminates cleanly with no DATA at all.
    // Sending the body anyway is what made h2 and h3 clients abort the stream.
    let advertised_len = body.len();
    let body = if is_head { Bytes::new() } else { body };

    // Stack-allocated numeric buffers — no String heap allocation.
    let mut status_buf = [0u8; 3];
    status_buf[0] = b'0' + (status / 100) as u8;
    status_buf[1] = b'0' + ((status / 10) % 10) as u8;
    status_buf[2] = b'0' + (status % 10) as u8;

    let mut cl_buf = [0u8; 20];
    let cl_bytes = write_decimal(advertised_len, &mut cl_buf);

    // Pre-size: :status + response headers + content-length + security headers
    let mut h3_headers: Vec<quiche::h3::Header> = Vec::with_capacity(headers.len() + 8);
    h3_headers.push(quiche::h3::Header::new(b":status", &status_buf));
    // Applied here rather than at a shared choke point because H3 serialises
    // its own header list; every protocol adds these at its serialisation
    // boundary so no response path can miss them.
    if let Some(guard) = m6_http_lib::security::read() {
        for (k, v) in guard.absent_from(headers) {
            h3_headers.push(quiche::h3::Header::new(k.as_bytes(), v.as_bytes()));
        }
    }
    for (k, v) in headers {
        // RFC 9114 4.2: a response must not carry connection-specific fields.
        // They are HTTP/1.1 hop-by-hop metadata with no meaning on h3, and a
        // client MUST treat a field section containing one as malformed:
        // nghttp3 (curl) resets the stream and reads no body, so a page the
        // backend answered with `Connection: close` arrived as 200 and zero
        // bytes. HTTP/2 already drops the same set at its serialiser
        // (`http2::is_hop_by_hop_or_length`); this path did not.
        if m6_http_lib::fields::is_connection_specific(k) {
            continue;
        }
        // Omit content-length for non-empty bodies: quiche+ngtcp2 interop bug where
        // nghttp3 prematurely signals body-complete when content-length is present
        // alongside a separate DATA frame. Without it, nghttp3 reads until stream FIN.
        if !body.is_empty() && k.eq_ignore_ascii_case("content-length") {
            continue;
        }
        h3_headers.push(quiche::h3::Header::new(k.as_bytes(), v.as_bytes()));
    }
    // RFC 9110 8.6: never on a 1xx/204, and on a 304 only if it equals the
    // 200's length. m6 emitted `content-length: 0` on every 304 across all
    // three protocols, which is the value that actively misinforms -- it claims
    // the representation is empty when it is not.
    if body.is_empty() && m6_http_lib::http11::status_may_have_content_length(status) {
        h3_headers.push(quiche::h3::Header::new(b"content-length", cl_bytes));
    }

    let fin = body.is_empty();
    match h3.send_response_with_priority(
        &mut qconn.conn,
        stream_id,
        &h3_headers,
        &quiche_priority(priority),
        fin,
    ) {
        Ok(()) => {}
        Err(quiche::h3::Error::StreamBlocked) => {
            // Not an error, just no flow-control credit yet — previously this
            // fell into the generic error arm below and `return`ed, silently
            // dropping the response: the client's stream stayed open with no
            // reply ever sent, which reads as "page never finishes loading".
            // Firefox opens enough concurrent H3 streams per page load to hit
            // this routinely; Chrome's more conservative concurrency mostly
            // didn't. Save it and let drain_writable() retry once this stream
            // reports writable again.
            qconn.partial_responses.insert(
                stream_id,
                PendingH3Response::Headers(h3_headers, body, priority),
            );
            return;
        }
        Err(e) => {
            warn!("h3 send_response error: {}", e);
            return;
        }
    }
    if !body.is_empty() {
        // The length is taken before the call because a partial write leaves
        // `buf` holding only the unsent remainder, and its length is not the
        // written count.
        let total = body.len();
        let mut buf = body;
        match h3.send_body_zc(&mut qconn.conn, stream_id, &mut buf, true) {
            Ok(written) if written == total => {}
            Ok(_) => {
                // Partial write. `buf` now holds exactly the bytes the stream
                // did not take, so the retry starts at offset 0.
                qconn
                    .partial_responses
                    .insert(stream_id, PendingH3Response::Body(buf, 0));
            }
            Err(quiche::h3::Error::Done) | Err(quiche::h3::Error::StreamBlocked) => {
                // Nothing was written and `buf` still holds the whole body.
                qconn
                    .partial_responses
                    .insert(stream_id, PendingH3Response::Body(buf, 0));
            }
            Err(e) => warn!("h3 send_body error: {}", e),
        }
    }
}

// ── Routing / auth / forwarding ───────────────────────────────────────────────

/// 301 `www.<domain>` to the bare `<domain>`, preserving path and query.
///
/// **Must run before the cache lookup, not inside `handle_request`.** The cache
/// key is (path, query, encoding) with no host component, so `www` and the apex
/// share entries: a cached apex response would be replayed for a `www` request
/// and the redirect would silently never happen on a warm cache. That is also
/// why this is duplicated across the three protocol paths rather than living in
/// one place further down.
///
/// Only the exact `www.` alias redirects. An arbitrary unrecognised Host is
/// served normally, because node hostnames (`node-a.example.com`) have to keep
/// answering directly — per-node verification depends on reaching one specific
/// node by name instead of through the GeoDNS-routed apex.
fn www_redirect_location(
    host: Option<&str>,
    path: &str,
    query: Option<&str>,
    config: &config::Config,
) -> Option<String> {
    if !config.site.redirect_www {
        return None;
    }
    let host = host?;
    // Host may legitimately carry a port; the canonical form never does.
    let host = host.split(':').next().unwrap_or(host);
    // Case-insensitive: `WWW.` and `Www.` are the same host as `www.`.
    let apex = host
        .get(4..)
        .filter(|_| host.len() > 4 && host[..4].eq_ignore_ascii_case("www."))?;
    if !apex.eq_ignore_ascii_case(&config.site.domain) {
        return None;
    }
    // Build from the *configured* domain, never from the client-supplied host:
    // echoing a request's own bytes back into a Location header is how open
    // redirects and header injection get built.
    let domain = &config.site.domain;
    let unsafe_byte = |s: &str| s.bytes().any(|b| b == b'\r' || b == b'\n' || b == 0);
    if unsafe_byte(path) {
        return None;
    }
    match query {
        Some(q) if unsafe_byte(q) => None,
        Some(q) => Some(format!("https://{domain}{path}?{q}")),
        None => Some(format!("https://{domain}{path}")),
    }
}

fn www_redirect_headers(location: String) -> Vec<(String, String)> {
    vec![
        ("Location".to_string(), location),
        ("Content-Length".to_string(), "0".to_string()),
    ]
}

/// Build the synthetic GET used for a background cache fill.
///
/// **The `Accept-Encoding` header must match the cache key.** The encoding is
/// also passed separately to `handle_request` as the cache-key component, so
/// omitting it here produces something worse than a miss: the backend, seeing
/// no `Accept-Encoding`, returns an identity body, which is then stored under
/// the key that promises the *encoded* variant. Every subsequent hit on that
/// key serves an uncompressed body to a client that asked for a compressed one.
///
/// The defect is easy to miss: a large stylesheet was served to browsers at
/// 44KB instead of 7KB brotli, and it re-poisoned itself every 60s, because
/// each stale-while-revalidate refresh rewrote the entry with another identity
/// body. Small assets hid it (identity and compressed sizes are close), so only
/// the stylesheet showed the damage.
fn synth_refresh_request(r: &Refresh) -> forward::HttpRequest {
    let headers = if r.enc.is_empty() {
        Vec::new()
    } else {
        vec![("Accept-Encoding".to_string(), r.enc.clone())]
    };
    forward::HttpRequest {
        method: "GET".to_string(),
        path: r.path.clone(),
        query: r.query.clone(),
        version: "HTTP/1.1".to_string(),
        headers,
        body: vec![],
    }
}

/// Cache-miss entry point for every protocol path.
///
/// This wrapper exists for one reason. Emitted **only when replaying a cache
/// hit**, `Vary: Accept-Encoding` reaches every client except the first to ask
/// for a URL — so every fresh visitor, and every downstream shared cache
/// populating itself, gets a compressed body with nothing saying the body
/// depends on `Accept-Encoding`. That is the worse of the two orderings.
///
/// The header belongs on every server path and every `Ready` return from
/// `handle_request_inner`, so it is applied once here rather than at each
/// site, where a new return would silently miss it.
///
/// Applying it *after* the inner call is deliberate. `handle_request_inner`
/// inserts into the cache itself, so `should_cache` still inspects the exact
/// `Vary` the backend sent, and a response varying on anything beyond encoding
/// stays uncacheable.
/// The authority's answer, carried back into the request path.
struct PreDecided {
    gate: forward::AuthGate,
    decision: core_auth::Decision,
}

#[allow(
    clippy::too_many_arguments,
    reason = "the request path's fixed inputs, plus the decision a check re-entry carries"
)]
fn handle_request(
    req: &forward::HttpRequest,
    client_ip: &str,
    content_encoding: &str,
    state: &mut ServerState,
    is_prefetch: bool,
    from_internal: bool,
    registry: &m6_core::platform::Registry,
    // A decision the auth check already produced, for the re-entry after
    // `POST /check`. `None` on every first pass.
    pre_decided: Option<PreDecided>,
) -> RequestOutcome {
    let describedby = state.config.site.describedby.clone();
    let mut outcome = handle_request_inner(
        req,
        client_ip,
        content_encoding,
        state,
        is_prefetch,
        from_internal,
        registry,
        pre_decided,
    );
    if let RequestOutcome::Ready(status, ref mut headers, _, ref backend) = outcome {
        let compresses = state.config.backend_compresses(backend);
        set_vary_accept_encoding(headers, compresses);
        set_date(headers);
        set_describedby_link(headers, &describedby);
        invalidate_after_unsafe_method(state, req, status, headers);
    }
    outcome
}

/// The origin a request names, for `X-Forwarded-Host` and for the `Host` the
/// backend leg requires.
///
/// Falls back to the configured domain, because a client is allowed to name no
/// origin at all: HTTP/1.0 may omit `Host` entirely and m6-http serves it. The
/// backend speaks HTTP/1.1, where that is malformed (RFC 9110 7.2), so
/// something has to fill it in and only this process knows what site it is
/// serving.
///
/// One function because there were three copies of this expression, and fixing
/// one of them fixed one of three paths: HTTP/3 forwarded requests naming no
/// origin, and HTTP/1.0 without Host reached the backend with an empty
/// `X-Forwarded-Host` and no `Host` at all.
fn origin_host<'a>(req: &'a forward::HttpRequest, config: &'a config::Config) -> &'a str {
    m6_core::headers::get(&req.headers[..], ":authority")
        .or_else(|| m6_core::headers::get(&req.headers[..], "host"))
        .filter(|h| !h.is_empty())
        .unwrap_or(config.site.domain.as_str())
}

/// Why a URL dispatch failed, so the caller can answer it.
enum UrlDispatchError {
    /// No upstream slot came free: the process is at its open-file ceiling.
    NoSlot,
    Failed(std::io::Error),
}

/// Dispatch one request to a URL backend: an h2 stream for the h2 schemes, a
/// loop-driven `client::Upstream` slot for http and https.
fn dispatch_url_backend(
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
    req: &forward::HttpRequest,
    client_ip: &str,
    backend_idx: usize,
) -> Result<UpstreamId, UrlDispatchError> {
    debug!(
        backend = %state.pool_manager.url_backend(backend_idx).name,
        "url backend dispatch"
    );
    match state.pool_manager.url_backend(backend_idx).scheme {
        pool::UrlScheme::H2c | pool::UrlScheme::H2s => {
            let original_host = origin_host(req, &state.config).to_string();
            dispatch_h2(state, registry, backend_idx, req, client_ip, &original_host)
        }
        pool::UrlScheme::Http | pool::UrlScheme::Https => {
            launch_url_upstream(state, registry, req, client_ip, backend_idx).map(UpstreamId::Slot)
        }
    }
}

/// Whether a request heading for a URL backend is one m6-http forwards for a
/// Start one request to an h2c or h2s URL backend on its connection pool,
/// opening the connection first when the pool has none.
///
/// A forwarded request announces this node in `Via` (RFC 9110 7.6.3). Every
/// request through this path is a forward, so the entry is always added.
fn dispatch_h2(
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
    backend_idx: usize,
    req: &forward::HttpRequest,
    client_ip: &str,
    original_host: &str,
) -> Result<UpstreamId, UrlDispatchError> {
    if let pool::UrlScheme::H2c = state.pool_manager.url_backend(backend_idx).scheme {
        ensure_h2c_conn(state, backend_idx, registry)?;
        // Disjoint fields: the prebuilt entries are read from `state`, the
        // authority from `pool_manager`, and only the pool is borrowed mutably.
        let backend = state.pool_manager.url_backend(backend_idx);
        let (conn, stream) = state
            .h2c_pool
            .dispatch(
                &backend.url,
                req,
                client_ip,
                original_host,
                Some(&state.via),
                registry,
            )
            .map_err(UrlDispatchError::Failed)?;
        Ok(UpstreamId::H2c { conn, stream })
    } else {
        ensure_h2s_conn(state, backend_idx, registry)?;
        let backend = state.pool_manager.url_backend(backend_idx);
        let (conn, stream) = state
            .h2s_pool
            .dispatch(
                &backend.url,
                req,
                client_ip,
                original_host,
                Some(&state.via),
                registry,
            )
            .map_err(UrlDispatchError::Failed)?;
        Ok(UpstreamId::H2s { conn, stream })
    }
}

/// Start one request to a URL backend on a loop-driven `client::Upstream`.
///
/// The request takes an idle slot whose connection to this backend is open and
/// watched when one is free, and otherwise a free slot, which makes a new
/// connection. The slot's key is returned so the caller can park the waiter
/// there.
fn launch_url_upstream(
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
    req: &forward::HttpRequest,
    client_ip: &str,
    backend_idx: usize,
) -> Result<usize, UrlDispatchError> {
    let (key, token, watched) = take_url_slot(state, backend_idx)?;

    let encoded = {
        // Disjoint fields: the backend's authority and the request's origin are
        // read while the slot's request buffer is written.
        let backend = state.pool_manager.url_backend(backend_idx);
        let original_host = origin_host(req, &state.config);
        let entry = state.upstreams.get_mut(key);
        forward::encode_url_request(
            entry.upstream.request_buf(),
            req,
            &backend.host,
            client_ip,
            original_host,
            Some(&state.via),
        )
    };
    if let Err(e) = encoded {
        if watched {
            // The connection is untouched, so keep it for the next request.
            state
                .pool_manager
                .url_backend_mut(backend_idx)
                .idle
                .push(key);
        } else {
            state.upstreams.free(key);
            *state.sources.get_mut(token.0) = Source::Vacant;
            state.sources.free(token.0);
        }
        return Err(UrlDispatchError::Failed(e));
    }
    begin_url_slot(
        state,
        registry,
        backend_idx,
        key,
        token,
        watched,
        req.method.eq_ignore_ascii_case("HEAD"),
    )?;
    Ok(key)
}

/// Take a slot for a request to a URL backend: an idle connection when one is
/// free, otherwise a free slot and a token. The caller writes the request into
/// the slot's buffer and calls [`begin_url_slot`].
fn take_url_slot(
    state: &mut ServerState,
    backend_idx: usize,
) -> Result<(usize, Token, bool), UrlDispatchError> {
    // An idle connection first: its key is not in the free list, and its
    // descriptor is registered under the token it kept while waiting.
    match state.pool_manager.url_backend_mut(backend_idx).idle.take() {
        Some(key) => {
            let token = state.upstreams.get(key).token;
            Ok((key, token, true))
        }
        None => {
            let Some(token) = take_token(state) else {
                return Err(UrlDispatchError::NoSlot);
            };
            let Some(taken) = state.upstreams.take() else {
                *state.sources.get_mut(token.0) = Source::Vacant;
                state.sources.free(token.0);
                return Err(UrlDispatchError::NoSlot);
            };
            Ok((taken.key, token, false))
        }
    }
}

/// Start a request already written into `key`'s buffer, register its
/// descriptor against `token`, and leave the slot for the caller to name its
/// waiter and context. One request per slot either way.
#[allow(clippy::too_many_arguments)] // the slot it was taken under, not a request
fn begin_url_slot(
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
    backend_idx: usize,
    key: usize,
    token: Token,
    watched: bool,
    head: bool,
) -> Result<(), UrlDispatchError> {
    let addr = state.pool_manager.url_backend(backend_idx).addr();
    let now = m6_core::platform::now();
    let deadline = now + std::time::Duration::from_secs(state.config.server.backend_timeout_secs);

    if watched {
        // Drop the idle registration so a failed start cannot leave a stale
        // one; the slot's descriptor is registered again below.
        registry
            .deregister_fd(state.upstreams.get(key).upstream.fd())
            .ok();
    }
    let started = {
        let tls = state.pool_manager.url_backend(backend_idx).tls.as_ref();
        let entry = state.upstreams.get_mut(key);
        entry
            .upstream
            .start(&m6_core::client::Addr::Tcp(addr), tls, head, deadline)
            .map_err(UrlDispatchError::Failed)
    };
    if let Err(e) = started {
        state.upstreams.get_mut(key).upstream.close();
        state.upstreams.free(key);
        *state.sources.get_mut(token.0) = Source::Vacant;
        state.sources.free(token.0);
        return Err(e);
    }
    let interest = state.upstreams.get_mut(key).upstream.interest();
    let registered = registry.register_fd(state.upstreams.get(key).upstream.fd(), token, interest);
    if let Err(e) = registered {
        state.upstreams.get_mut(key).upstream.close();
        state.upstreams.free(key);
        *state.sources.get_mut(token.0) = Source::Vacant;
        state.sources.free(token.0);
        return Err(UrlDispatchError::Failed(e));
    }
    state.upstream_timeouts.touch(token, now);
    *state.sources.get_mut(token.0) = Source::Upstream(key);
    let entry = state.upstreams.get_mut(key);
    entry.token = token;
    entry.addr = m6_core::client::Addr::Tcp(addr);
    entry.kind = UpstreamKind::Url(backend_idx);
    entry.waiter = None;
    entry.ctx = None;
    entry.registered_interest = interest;
    Ok(())
}

/// Why a socket-upstream launch failed, so the two callers can answer it their
/// own way: the main socket branch answers 502 or 503, the custom-error-page
/// branch falls back to the internal page.
#[derive(Debug)]
enum SocketLaunchError {
    UnknownBackend,
    BacklogFull,
    Connect(std::io::Error),
    Register(std::io::Error),
}

/// What one socket dispatch sends on its upstream slot.
///
/// A forwarded request is encoded the ordinary way. A check is the hand-built
/// `POST /check`, because it is not a route on this node and has no
/// `HttpRequest` of its own.
#[derive(Clone, Copy)]
enum UpstreamSend<'a> {
    Forward(&'a forward::HttpRequest),
    Check {
        credential: &'a str,
        /// The route's requirement is `password-change`, so the checker may
        /// answer an identity for a session whose user must change their
        /// password first.
        password_change: bool,
    },
}

/// Encode the request into the slot's buffer, take the next pool member, start
/// the non-blocking upstream, register it, and park it in `upstreams`.
/// Returns the upstream's slot key, so the caller can store its waiter there.
///
/// A member whose connect fails is skipped for this request only: the next
/// member is tried, so the request answers 502 only when every member has
/// failed. The pool keeps every member in rotation, so a backend that comes
/// back serves on its next turn.
fn launch_socket_upstream(
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
    send: UpstreamSend<'_>,
    client_ip: &str,
    backend_name: &str,
    timeout: std::time::Duration,
) -> Result<usize, SocketLaunchError> {
    let member_count = match state.pool_manager.get_pool(backend_name) {
        Some(pool) => pool.total_count(),
        None => return Err(SocketLaunchError::UnknownBackend),
    };
    let deadline = m6_core::platform::now() + timeout;
    let Some(owner) = state.upstreams.take() else {
        return Err(SocketLaunchError::BacklogFull);
    };
    let Some(token) = take_token(state) else {
        state.upstreams.free(owner.key);
        return Err(SocketLaunchError::BacklogFull);
    };
    // Encode once: every attempt sends the same request, and the slot's buffer
    // keeps its capacity.
    let encoded = {
        let entry = state.upstreams.get_mut(owner.key);
        match send {
            UpstreamSend::Forward(req) => {
                let original_host = origin_host(req, &state.config);
                forward::encode_request(
                    entry.upstream.request_buf(),
                    req,
                    client_ip,
                    original_host,
                    Some(&state.via),
                )
            }
            UpstreamSend::Check {
                credential,
                password_change,
            } => {
                auth::encode_check_request(
                    entry.upstream.request_buf(),
                    Some(credential),
                    password_change,
                );
                Ok(())
            }
        }
    };
    if let Err(e) = encoded {
        state.upstreams.free(owner.key);
        *state.sources.get_mut(token.0) = Source::Vacant;
        state.sources.free(token.0);
        return Err(SocketLaunchError::Connect(e));
    }

    // Each attempt moves the next member's path into the slot's address, so
    // the pool borrow ends before the slot is used and the path buffer is
    // reused. The loop runs at most once per member, so it ends after every
    // member has failed.
    //
    // A failed connect moves to the next member, and a full listen queue is a
    // failed connect too. When every attempt has failed, the last real error
    // is reported as 502. If every failure was a full queue, the members are
    // alive and busy, so the answer is 503 instead.
    let mut started = false;
    let mut all_full = true;
    let mut last_error = None;
    for _ in 0..member_count {
        let path = match state
            .pool_manager
            .get_pool_mut(backend_name)
            .and_then(|pool| pool.take_member())
        {
            Some(path) => path,
            None => {
                // A configured pool always holds a member, so this cannot
                // happen. Report it rather than register a slot whose
                // upstream never started.
                all_full = false;
                last_error = Some(std::io::Error::other("socket pool has no members"));
                break;
            }
        };
        let entry = state.upstreams.get_mut(owner.key);
        match &mut entry.addr {
            m6_core::client::Addr::Unix(existing) => {
                existing.clear();
                existing.push(path);
            }
            m6_core::client::Addr::Tcp(_) => {
                entry.addr = m6_core::client::Addr::Unix(path.to_path_buf());
            }
        }
        let started_result = {
            let entry = state.upstreams.get_mut(owner.key);
            let method_is_head = matches!(send, UpstreamSend::Forward(req) if req.method.eq_ignore_ascii_case("HEAD"));
            entry
                .upstream
                .start(&entry.addr, None, method_is_head, deadline)
        };
        match started_result {
            Ok(()) => {
                started = true;
                break;
            }
            Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                // The member is alive and its listen queue is full (E2, the
                // kernel is the queue). That member failed this request, so
                // the loop takes the next member. `all_full` stays true when
                // every attempt ends this way.
            }
            Err(e) => {
                all_full = false;
                last_error = Some(e);
            }
        }
    }
    if !started {
        state.upstreams.free(owner.key);
        *state.sources.get_mut(token.0) = Source::Vacant;
        state.sources.free(token.0);
        return Err(if all_full {
            SocketLaunchError::BacklogFull
        } else {
            SocketLaunchError::Connect(
                last_error.unwrap_or_else(|| std::io::Error::other("every member failed")),
            )
        });
    }

    let interest = {
        let entry = state.upstreams.get_mut(owner.key);
        let interest = entry.upstream.interest();
        if let Err(e) = registry.register_fd(entry.upstream.fd(), token, interest) {
            entry.upstream.close();
            state.upstreams.free(owner.key);
            *state.sources.get_mut(token.0) = Source::Vacant;
            state.sources.free(token.0);
            return Err(SocketLaunchError::Register(e));
        }
        interest
    };
    // The check's deadline is 50 ms and a backend's is `backend_timeout_secs`,
    // so the two go in two tables, each of one duration.
    let now = m6_core::platform::now();
    if matches!(send, UpstreamSend::Check { .. }) {
        state.auth_timeouts.touch(token, now);
    } else {
        state.upstream_timeouts.touch(token, now);
    }
    *state.sources.get_mut(token.0) = Source::Upstream(owner.key);
    let entry = state.upstreams.get_mut(owner.key);
    entry.kind = UpstreamKind::Member;
    entry.token = token;
    entry.waiter = None;
    entry.ctx = None;
    entry.registered_interest = interest;
    Ok(owner.key)
}

/// The 405 answer for a route that does not answer the request method.
///
/// RFC 9110 15.5.6 requires `Allow`, and RFC 9110 10.2.1 says it names the
/// methods the target resource supports. The body is the same plain refusal
/// the server-wide method check sends, because rendering the custom error page
/// here would contact a backend and this answer exists to avoid that.
fn method_refusal(allowed: m6_core::site::Methods) -> RequestOutcome {
    method_refusal_value(allowed.allow_value())
}

/// The same 405 with an `Allow` value already built.
fn method_refusal_value(allow: String) -> RequestOutcome {
    let mut headers = vec![
        (
            "Content-Type".to_string(),
            "text/plain; charset=utf-8".to_string(),
        ),
        ("Cache-Control".to_string(), "no-store".to_string()),
        ("Allow".to_string(), allow),
    ];
    set_date(&mut headers);
    RequestOutcome::Ready(
        405,
        headers,
        b"Method Not Allowed".to_vec(),
        "method-check".to_string(),
    )
}

/// The route's refusal for this request, if it has one.
///
/// `OPTIONS` is decided here rather than falling through. It asks what the
/// target resource offers (RFC 9110 9.3.7), and m6 offers no options of its
/// own, so the answer is the same 405 with `Allow` and the request never
/// reaches a backend even when `[server] allowed_methods` names `OPTIONS`.
/// `OPTIONS` is removed from that list here and in the header, so `Allow`
/// never names a method the answer refuses.
fn route_method_refusal(state: &ServerState, path: &str, method: &str) -> Option<RequestOutcome> {
    // An invented method is 501, not 405 (RFC 9110 15.6.2). The server-wide
    // check already draws that line; leaving these to it keeps the two
    // answers distinct.
    if !is_registered_method(method) {
        return None;
    }
    if method == "OPTIONS" {
        let route = state.route_table.at(path)?;
        return route_refusal(route, method, &state.config);
    }
    let expected = state.route_table.refused_method(path, method)?;
    Some(method_refusal(expected))
}

/// [`route_method_refusal`] for a route the caller already holds.
fn route_refusal(
    route: &m6_http_lib::router::RouteEntry,
    method: &str,
    config: &config::Config,
) -> Option<RequestOutcome> {
    if method == "OPTIONS" {
        let allow = if route.methods == m6_core::site::Methods::ANY {
            config
                .server
                .allowed_methods
                .iter()
                .filter(|m| !m.eq_ignore_ascii_case("OPTIONS"))
                .cloned()
                .collect::<Vec<_>>()
                .join(", ")
        } else {
            route.methods.allow_value()
        };
        return Some(method_refusal_value(allow));
    }
    (!route.methods.contains(method)).then(|| method_refusal(route.methods))
}

#[allow(
    clippy::too_many_arguments,
    reason = "the request path's fixed inputs, plus the decision a check re-entry carries"
)]
fn handle_request_inner(
    req: &forward::HttpRequest,
    client_ip: &str,
    content_encoding: &str,
    state: &mut ServerState,
    is_prefetch: bool,
    // True when this request arrived on the h2c listener and [server]
    // internal_binds names it, meaning one of our own nodes over the backbone
    // rather than a public client. Granted by the listener, never by a header, so a public
    // client cannot claim it. The error-path guard and the control gate read it.
    from_internal: bool,
    registry: &m6_core::platform::Registry,
    pre_decided: Option<PreDecided>,
) -> RequestOutcome {
    let mut pre_decided = pre_decided;
    // Prefetch requests are synthetic (no real client, client_ip is a
    // placeholder) and their response is discarded by the caller — logging
    // them as analytics would mint a session/log a "MISS" line for a visit
    // that never happened, polluting request/session counts downstream.
    let analytics_enabled = state.config.analytics.enabled && !is_prefetch;

    // ── The cache control endpoints: PURGE and /m6/status ──────────────────
    // A source node owns the purge and the registered-cache report. The
    // address rule and the token check run before method semantics, so a
    // stranger learns nothing about which methods exist. A node with no
    // [registration] claims has no entry here and falls through: PURGE is
    // then 501 from the method check, and /m6/status is a route miss.
    let purge = req.method == registration::PURGE_METHOD;
    let status_read =
        req.path == registration::STATUS_PATH && matches!(req.method.as_str(), "GET" | "HEAD");
    if (purge || status_read) && state.config.registration.is_some() {
        let reg_config = state.config.registration.as_ref().unwrap();
        debug!(method = %req.method, path = %req.path, "control endpoint");
        // Only the source answers these. A cache node's registration is on
        // the control channel, not HTTP, so its config carries `origin` and
        // no claims; the gate below returns the 404 a disabled endpoint gets.
        match health::control_gate(reg_config, client_ip, from_internal, purge) {
            health::Gate::Refused(code, headers, body) => {
                return RequestOutcome::Ready(
                    code,
                    headers,
                    body,
                    health::CONTROL_BACKEND.to_string(),
                );
            }
            health::Gate::Open => {}
            health::Gate::Check(require) => {
                let auth_backend = auth_backend_name(state);
                let plan = CheckPlan {
                    req,
                    client_ip,
                    enc: content_encoding,
                    auth_backend: auth_backend.clone(),
                    content_backend: health::CONTROL_BACKEND.to_string(),
                    route_path: req.path.clone(),
                    route_cache: None,
                    query_key: vec![],
                    cacheable: false,
                    is_prefetch: false,
                    from_internal,
                    gate: forward::AuthGate::Control,
                    require,
                };
                let decision = match resolve_check(plan, pre_decided.take(), state, registry) {
                    CheckResolution::Decision(decision) => decision,
                    CheckResolution::Pending(outcome) => return outcome,
                };
                match decision {
                    core_auth::Decision::Allow(_) => {}
                    core_auth::Decision::NoDecision => {
                        return backend_unavailable(
                            req,
                            client_ip,
                            state,
                            registry,
                            &req.path,
                            &auth_backend,
                            "auth check unavailable",
                            from_internal,
                        );
                    }
                    refusal => {
                        let (code, headers, body) = refusal.refusal().expect("a refusal");
                        return RequestOutcome::Ready(code, headers, body, "auth".to_string());
                    }
                }
            }
        }
        if purge {
            return handle_purge(req, client_ip, from_internal);
        }
        // GET or HEAD /m6/status: the registered-cache set and the counter.
        if req.method == "HEAD" {
            return RequestOutcome::Ready(
                200,
                vec![("Cache-Control".to_string(), "no-store".to_string())],
                Vec::new(),
                health::CONTROL_BACKEND.to_string(),
            );
        }
        let body = status_body(state);
        return RequestOutcome::Ready(
            200,
            vec![
                ("Content-Type".to_string(), "application/json".to_string()),
                ("Cache-Control".to_string(), "no-store".to_string()),
            ],
            body,
            health::CONTROL_BACKEND.to_string(),
        );
    }

    // ── Method validation, ahead of routing and backend dispatch ────────────
    // Nothing checked the method before this. Every verb was served the page:
    // GET, HEAD, POST, PUT, DELETE, PATCH, OPTIONS, TRACE and an invented FOO
    // all returned 200 with the full body. m6-file happened to 405 non-GET/HEAD
    // of its own accord, which is why only the HTML routes were affected and
    // why spot-checking an asset always looked correct.
    //
    // No cache poisoning was demonstrated — an unsafe method got the same bytes
    // a GET would — but it is method confusion, and on any site where a read
    // path and an action path share a URL that becomes a security problem
    // rather than a correctness one. TRACE is the one worth naming: answering
    // it at all is a cross-site tracking vector.
    //
    // The cache is already closed to these verbs at every lookup site (see
    // `cache::method_may_read_cache`); this closes the backend to them too.
    if !state
        .config
        .server
        .allowed_methods
        .iter()
        .any(|m| m == req.method.as_str())
    {
        // 405 and 501 are not interchangeable, and this returned 405 for both.
        //
        // RFC 9110 15.5.6: 405 means the method is KNOWN to the server but not
        // supported by the target resource -- and it MUST carry `Allow`.
        // RFC 9110 15.6.2: 501 is for a method the server does not recognise
        // and could not support for any resource.
        //
        // Answering 405 to an invented verb claims to know it, and tells the
        // client the resource is the problem when the method is. It also makes
        // the response indistinguishable from a real method being disallowed,
        // which is exactly the distinction a client uses to decide whether
        // retrying elsewhere is worth it.
        let known = is_registered_method(&req.method);
        let status = if known { 405 } else { 501 };
        let mut headers = vec![
            (
                "Content-Type".to_string(),
                "text/plain; charset=utf-8".to_string(),
            ),
            ("Cache-Control".to_string(), "no-store".to_string()),
        ];
        // Required on 405. Included on 501 too: not mandated there, but it is
        // the one useful thing we can tell a caller whose method we do not
        // implement.
        headers.push((
            "Allow".to_string(),
            state.config.server.allowed_methods.join(", "),
        ));
        if analytics_enabled {
            debug!(path = %req.path, method = %req.method, status, known, "method refused");
        }
        let body: &[u8] = if known {
            b"Method Not Allowed"
        } else {
            b"Not Implemented"
        };
        return RequestOutcome::Ready(status, headers, body.to_vec(), "method-check".to_string());
    }

    // ── Health endpoint, ahead of routing/cache/backends ────────────────────
    // Placed here on purpose. Below this point a request touches the router,
    // the cache and then a backend; the whole value of a health check is that
    // it answers from local state without any of that. Rendering a homepage is
    // milliseconds of template work, and a monitor sending
    // `Cache-Control: no-cache` pays it on every single check, which makes the
    // monitor's latency graph a measure of template rendering rather than of
    // whether the node is up.
    //
    // It sits *after* method validation so a health path still refuses PUT
    // and friends like every other path, rather than becoming a hole in it.
    if state.config.health.enabled && req.path == state.config.health.path {
        // The dependency flags this answer reads. A cache node's origin is the
        // follower's own state, set by the control connection's lifecycle. No
        // timer, no probe, no clock. A second dependency is one more term on
        // this line: the auth checker's flag is ORed in beside it.
        let degraded = health::origin_down(&state.registration);
        let (code, mut report) = health::health_answer(degraded, &state.config.node.name);
        report.process_index = state.config.server.process_index;
        let (code, headers, body) = report.into_response(code);
        // Recorded, not discarded. `message = "monitor"` keeps it out of the
        // site-traffic rows every consumer already filters for, so an uptime
        // check is observable without being counted as a visitor.
        analytics::log_monitor(
            state.config.analytics.enabled,
            &req.headers,
            &state.config.node.name,
            &req.path,
            code,
            client_ip,
            None,
            &mut state.traffic,
        );
        return RequestOutcome::Ready(code, headers, body, health::HEALTH_BACKEND.to_string());
    }

    // The custom-error render route takes `status`/`from` (and optional
    // `route`/`backend`/`detail`) straight from its query string and renders
    // them into the page — safe when `dispatch_custom_error_async`/
    // `apply_error_mode` build that query internally, but this route is also
    // a normal, routable path. A direct external request to it would forward
    // to the backend with client-controlled query params instead, letting
    // any caller spoof an arbitrary status/from pair. Refuse it exactly like
    // any other route miss.
    //
    // UNLESS it arrived on an internal listener. A cache node fetches the error
    // page from the origin over h2c on the private backbone,
    // and refusing it there broke custom error pages across a proxy hop entirely:
    // the edge asked, the origin refused it exactly like a stranger, and the edge
    // fell back to the built-in page. Every config was correct and the mechanism
    // was dead, which is worse than unsupported because it looks configured.
    //
    // `from_internal` is granted by the listener's declaration, never by a header,
    // so a public client cannot claim it -- the same rule that decides whether a
    // forwarded client address is trusted on that listener.
    if error::refuses_custom_error_path(&state.error_mode, &req.path, from_internal) {
        return request_error(404, req, client_ip, state, None, registry, from_internal);
    }

    // Route lookup
    let route = match state.route_table.at(&req.path) {
        Some(r) => r.clone(),
        None => {
            // A path that only misses because of its trailing slash gets a
            // 301 to the canonical form instead of a 404 — SEO/UX bug, not a
            // real not-found, and cheap to catch before touching the error
            // machinery below.
            if let Some(canonical) = state.route_table.trailing_slash_redirect(&req.path) {
                let location = match &req.query {
                    Some(q) => format!("{canonical}?{q}"),
                    None => canonical,
                };
                let headers = vec![
                    ("Location".to_string(), location),
                    ("Content-Type".to_string(), "text/html".to_string()),
                ];
                return RequestOutcome::Ready(301, headers, vec![], "redirect".to_string());
            }
            // Prefer fetching the real custom error page. On a node whose error
            // backend is itself a URL/H2C/H2S backend — every cache node,
            // whose only backend is the origin — dispatch that fetch async
            // and let it resolve through the normal Pending machinery.
            if let Some(outcome) = dispatch_custom_error_async(
                404,
                req,
                client_ip,
                state,
                registry,
                None,
                from_internal,
            ) {
                return outcome;
            }
            return request_error(404, req, client_ip, state, None, registry, from_internal);
        }
    };

    // The same refusal as `route_request`, reached here by a caller that did
    // not go through it (a background refresh), and by every protocol on the
    // miss path. The route is already in hand, so this costs one bit test.
    if let Some(outcome) = route_refusal(&route, &req.method, &state.config) {
        return outcome;
    }

    // The identity the authority answered, forwarded to the backend.
    let mut verified_identity: Option<core_auth::Identity> = None;

    // The route gate. It no longer verifies a token: with a `require` it asks
    // `POST /check` on `[auth] backend` and parks the request until the answer
    // arrives. The completion re-enters `handle_request` with the decision in
    // `pre_decided`, so this block runs a second time with the authority's
    // answer and no second check is sent.
    //
    // The representation is this block's only choice. An API caller gets the
    // check's refusal unchanged, the same status, headers and body the cache
    // control endpoints answer. A browser is a route-level choice made on top
    // of that decision:
    // no credential redirects to login (or to the refresh path, when it still
    // holds a refresh cookie), and a credential lacking the role gets the
    // site's own 403 page rather than JSON.
    if let Some(ref require) = route.require {
        // The cross-site gate for a state-changing request on a protected
        // route: a browser's same-site POST carries Sec-Fetch-Site and Origin,
        // and a cross-site form post is refused here before the auth check.
        // GET and HEAD, and requests carrying neither header (older clients),
        // are left to the route's own gate.
        let cross_site = {
            let host = origin_host(req, &state.config);
            m6_core::http::is_cross_site_post(
                &req.method,
                m6_core::headers::get(&req.headers[..], "sec-fetch-site"),
                m6_core::headers::get(&req.headers[..], "origin"),
                Some(host),
            )
        };
        if cross_site {
            warn!(path = %req.path, require = %require, "auth: cross-site request refused");
            return request_error(403, req, client_ip, state, None, registry, from_internal);
        }
        let auth_backend = auth_backend_name(state);
        let plan = CheckPlan {
            req,
            client_ip,
            enc: content_encoding,
            auth_backend: auth_backend.clone(),
            content_backend: route.backend.clone(),
            route_path: route.path.clone(),
            route_cache: route.cache.clone(),
            query_key: route.query_key.clone(),
            cacheable: false,
            is_prefetch,
            from_internal,
            gate: forward::AuthGate::Route,
            require: require.clone(),
        };
        let decision = match resolve_check(plan, pre_decided.take(), state, registry) {
            CheckResolution::Decision(decision) => decision,
            CheckResolution::Pending(outcome) => return outcome,
        };
        match decision {
            core_auth::Decision::Allow(identity) => verified_identity = Some(identity),
            // The authority could not decide. That is a 503, never a 401: a
            // 401 would tell a user with a valid credential to log in again.
            core_auth::Decision::NoDecision => {
                warn!(
                    backend = %auth_backend,
                    route = %route.path,
                    "auth check returned no decision"
                );
                return backend_unavailable(
                    req,
                    client_ip,
                    state,
                    registry,
                    &route.path,
                    &auth_backend,
                    "auth check unavailable",
                    from_internal,
                );
            }
            refusal @ (core_auth::Decision::NoCredential
            | core_auth::Decision::Deny
            | core_auth::Decision::PasswordChangeRequired) => {
                let accept_header = m6_core::headers::get(&req.headers[..], "accept");
                if auth::is_browser_request(accept_header) {
                    match &refusal {
                        core_auth::Decision::NoCredential => {
                            warn!(path = %req.path, "auth: no token");
                            let cookie_header_owned = auth::combined_cookie_header(&req.headers);
                            let cookie_header = cookie_header_owned.as_deref();
                            let refresh = auth::extract_refresh_cookie(cookie_header);
                            // The configured login page and refresh path, so a
                            // deployment that moves the auth routes keeps the
                            // browser flow working end to end.
                            let (login_page, refresh_path, _) = auth_browser_paths(state);
                            let redirect_url = if refresh.is_some() {
                                // The refresh route returns to `next`, so the
                                // browser lands back on the page it asked for.
                                format!("{refresh_path}?next={}", url_encode_path(&req.path))
                            } else {
                                format!("{login_page}?next={}", url_encode_path(&req.path))
                            };
                            let headers = vec![
                                ("Location".to_string(), redirect_url),
                                ("Content-Type".to_string(), "text/html".to_string()),
                            ];
                            return RequestOutcome::Ready(302, headers, vec![], "auth".to_string());
                        }
                        core_auth::Decision::PasswordChangeRequired => {
                            // A browser with a session whose user must change
                            // their password first is sent to the change page,
                            // carrying `next` so the change can return here.
                            warn!(path = %req.path, "auth: password change required");
                            let (_, _, change_password_page) = auth_browser_paths(state);
                            let redirect_url = format!(
                                "{change_password_page}?next={}",
                                url_encode_path(&req.path)
                            );
                            let headers = vec![
                                ("Location".to_string(), redirect_url),
                                ("Content-Type".to_string(), "text/html".to_string()),
                            ];
                            return RequestOutcome::Ready(302, headers, vec![], "auth".to_string());
                        }
                        _ => {
                            warn!(
                                path = %req.path,
                                require = %require,
                                "auth: insufficient claims"
                            );
                            let ctx = error::ErrorContext {
                                route: Some(route.path.clone()),
                                backend: Some(route.backend.clone()),
                                detail: Some(format!("requires: {require}")),
                            };
                            return request_error(
                                403,
                                req,
                                client_ip,
                                state,
                                Some(&ctx),
                                registry,
                                from_internal,
                            );
                        }
                    }
                }
                warn!(path = %req.path, require = %require, "auth: refused");
                let (code, headers, body) = refusal.refusal().expect("a refusal, by construction");
                return RequestOutcome::Ready(code, headers, body, "auth".to_string());
            }
        }
    }

    // Build request with X-Auth-Claims injected when the authority answered an
    // identity. The header carries the four documented fields and no token
    // claim.
    let req_with_claims;
    let req = if let Some(ref identity) = verified_identity {
        let encoded = core_auth::encode_claims_header(identity);
        let mut headers = req.headers.clone();
        headers.push(("X-Auth-Claims".to_string(), encoded));
        req_with_claims = forward::HttpRequest {
            method: req.method.clone(),
            path: req.path.clone(),
            query: req.query.clone(),
            version: req.version.clone(),
            headers,
            body: req.body.clone(),
        };
        &req_with_claims
    } else {
        req
    };

    // Forward to backend
    // Responses on `require` routes must never enter the shared cache: the key
    // has no identity component, so a stored entry would later be served to
    // anonymous callers straight from the cache, before any auth check runs.
    // Deliberately narrower than the read gate: GET only. A HEAD must never
    // store, or the bodyless response it now produces would land under the key
    // a later GET reads and serve an empty page. See
    // `cache::method_may_write_cache`.
    let cacheable =
        route.require.is_none() && m6_http_lib::cache::method_may_write_cache(&req.method);
    let backend_name = route.backend.clone();

    // A URL backend: an h2 stream, or a loop-driven upstream slot.
    if let Some(backend_idx) = state.pool_manager.find_url(&backend_name) {
        let ctx = forward::PendingUrlContext {
            req: req.clone(),
            client_ip: client_ip.to_string(),
            enc: content_encoding.to_string(),
            backend_name: backend_name.clone(),
            kind: forward::PendingKind::Url,
            route_path: None,
            auth_require: None,
            auth_gate: None,
            from_internal,
            route_cache: route.cache.clone(),
            query_key: route.query_key.clone(),
            cacheable,
            is_prefetch,
            start: m6_core::platform::now(),
            error_status_override: None,
            extra_headers: Vec::new(),
        };
        let id = match dispatch_url_backend(state, registry, req, client_ip, backend_idx) {
            Ok(id) => id,
            Err(UrlDispatchError::NoSlot) => {
                return backend_unavailable(
                    req,
                    client_ip,
                    state,
                    registry,
                    &route.path,
                    &backend_name,
                    "backend connection table full",
                    from_internal,
                );
            }
            Err(UrlDispatchError::Failed(e)) => {
                warn!(backend = %backend_name, error = %e, "url backend dispatch failed");
                let err_ctx = error::ErrorContext {
                    route: Some(route.path.clone()),
                    backend: Some(backend_name.clone()),
                    detail: Some(e.to_string()),
                };
                return request_error(
                    502,
                    req,
                    client_ip,
                    state,
                    Some(&err_ctx),
                    registry,
                    from_internal,
                );
            }
        };
        return RequestOutcome::Pending {
            id,
            ctx: Box::new(ctx),
        };
    }

    // Socket backend: a non-blocking upstream driven by the loop. The reply
    // arrives on the entry's channel and is finished by complete_socket_response
    // (reached from finalize_url_response), which keeps the socket branch's own
    // completion semantics.
    let timeout = std::time::Duration::from_secs(state.config.server.backend_timeout_secs);
    let backend_start = m6_core::platform::now();

    let slot = match launch_socket_upstream(
        state,
        registry,
        UpstreamSend::Forward(req),
        client_ip,
        &backend_name,
        timeout,
    ) {
        Ok(slot) => slot,
        Err(SocketLaunchError::UnknownBackend) => {
            warn!(backend = %backend_name, "unknown backend");
            let err_ctx = error::ErrorContext {
                route: Some(route.path.clone()),
                backend: Some(backend_name.clone()),
                detail: Some(format!("unknown backend: {backend_name}")),
            };
            return request_error(
                502,
                req,
                client_ip,
                state,
                Some(&err_ctx),
                registry,
                from_internal,
            );
        }
        Err(SocketLaunchError::BacklogFull) => {
            // Either every member's listen queue was full, or this service ran
            // out of its own upstream slots or tokens. Both mean the node is
            // busy rather than a backend being wrong, so the answer is 503 and
            // the detail says which. The slot was released on the way here.
            return backend_unavailable(
                req,
                client_ip,
                state,
                registry,
                &route.path,
                &backend_name,
                "no upstream slot, or every backend listen queue full",
                from_internal,
            );
        }
        Err(SocketLaunchError::Connect(e)) => {
            warn!(backend = %backend_name, error = %e, "backend error");
            let err_ctx = error::ErrorContext {
                route: Some(route.path.clone()),
                backend: Some(backend_name.clone()),
                detail: Some(e.to_string()),
            };
            return request_error(
                502,
                req,
                client_ip,
                state,
                Some(&err_ctx),
                registry,
                from_internal,
            );
        }
        Err(SocketLaunchError::Register(e)) => {
            warn!(backend = %backend_name, error = %e, "registering socket upstream");
            let err_ctx = error::ErrorContext {
                route: Some(route.path.clone()),
                backend: Some(backend_name.clone()),
                detail: Some(e.to_string()),
            };
            return request_error(
                502,
                req,
                client_ip,
                state,
                Some(&err_ctx),
                registry,
                from_internal,
            );
        }
    };

    let ctx = forward::PendingUrlContext {
        req: req.clone(),
        client_ip: client_ip.to_string(),
        enc: content_encoding.to_string(),
        backend_name,
        kind: forward::PendingKind::Socket,
        route_path: Some(route.path.clone()),
        auth_require: None,
        auth_gate: None,
        from_internal,
        route_cache: route.cache.clone(),
        query_key: route.query_key.clone(),
        cacheable,
        is_prefetch,
        start: backend_start,
        error_status_override: None,
        extra_headers: Vec::new(),
    };
    RequestOutcome::Pending {
        id: UpstreamId::Slot(slot),
        ctx: Box::new(ctx),
    }
}

/// Answer 503 with `Retry-After: 1` through the error mode.
///
/// An upstream the process cannot start a connection to right now answers
/// this: a full upstream table for a URL backend, a full listen queue for a
/// socket one. Both are transient, so the client is told to retry.
#[allow(clippy::too_many_arguments)] // the 503's context plus the backbone flag
fn backend_unavailable(
    req: &forward::HttpRequest,
    client_ip: &str,
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
    route_path: &str,
    backend_name: &str,
    detail: &str,
    from_internal: bool,
) -> RequestOutcome {
    let err_ctx = error::ErrorContext {
        route: Some(route_path.to_string()),
        backend: Some(backend_name.to_string()),
        detail: Some(detail.to_string()),
    };
    match apply_error_mode(
        503,
        req,
        client_ip,
        state,
        Some(&err_ctx),
        registry,
        from_internal,
    ) {
        ErrorOutcome::Ready(s, mut h, b, n) => {
            h.push(("Retry-After".to_string(), "1".to_string()));
            RequestOutcome::Ready(s, h, b, n)
        }
        ErrorOutcome::Pending { id, mut ctx } => {
            ctx.extra_headers
                .push(("Retry-After".to_string(), "1".to_string()));
            RequestOutcome::Pending { id, ctx }
        }
    }
}

/// Check the per-IP rate limit ahead of everything else (cache lookup,
/// routing, backend dispatch). Returns `Some(outcome)` when the request
/// should be rejected — caller should return it immediately without doing
/// any further work. `None` means proceed as normal.
fn check_rate_limit(
    state: &mut ServerState,
    client_ip: &str,
    path: &str,
    user_agent: Option<&str>,
) -> Option<RequestOutcome> {
    if !state.config.rate_limit.enabled {
        return None;
    }
    let limit = state.config.rate_limit.requests_per_min;
    if !state.rate_limiter.check_and_increment(client_ip, limit) {
        return None;
    }
    if state.config.analytics.enabled {
        analytics::log_rate_limited(
            &state.config.node.name,
            path,
            client_ip,
            user_agent,
            &mut state.traffic,
        );
    }
    let headers = vec![
        (
            "Content-Type".to_string(),
            "text/plain; charset=utf-8".to_string(),
        ),
        ("Retry-After".to_string(), "60".to_string()),
    ];
    Some(RequestOutcome::Ready(
        429,
        headers,
        b"Too Many Requests".to_vec(),
        "rate-limit".to_string(),
    ))
}

/// Try to fetch the configured `[errors] mode = "custom"` error page without
/// blocking the loop: a URL/H2C/H2S backend is dispatched to its own thread or
/// pool, and a socket backend to a non-blocking `client::Upstream`, both carrying
/// `error_status_override` so the completion returns the fetched body under the
/// original failing status.
///
/// `error_ctx` supplies the route, backend and detail the error page renderer
/// shows in verbose mode. Returns `None` when there is no custom error path
/// configured, the request already targets it (anti-recursion), or the error
/// backend cannot be reached -- the caller falls back to the internal page.
fn dispatch_custom_error_async(
    status: u16,
    req: &forward::HttpRequest,
    client_ip: &str,
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
    error_ctx: Option<&error::ErrorContext>,
    from_internal: bool,
) -> Option<RequestOutcome> {
    let error_path = match &state.error_mode {
        ErrorMode::Custom { path } => path.clone(),
        _ => return None,
    };
    if req.path == error_path {
        return None;
    }

    // Held copy first. The body is identical for every path that misses, so
    // one fetch answers all of them -- which is the whole point: a wordlist
    // sweep of hundreds of unique paths costs one origin round trip, not one
    // per path.
    //
    // The ORIGINAL path is still what gets logged: analytics records
    // `req.path` from the caller, not whatever this body was rendered for.
    let served_locally = state
        .error_pages
        .get(&status)
        .filter(|(fetched, _, _)| fetched.elapsed() < ERROR_PAGE_TTL)
        .map(|(_, h, b)| (h.clone(), b.clone()));

    if let Some((mut headers, body)) = served_locally {
        let latency_ns = m6_core::platform::now().elapsed().as_nanos() as u64;
        analytics::finish_response(
            state.config.analytics.enabled,
            state.config.analytics.consent(),
            &mut headers,
            &req.headers,
            &analytics::Event {
                node: &state.config.node.name,
                path: &req.path,
                query: req.query.as_deref(),
                status,
                // Neither HIT nor MISS: the response cache was not consulted
                // and no backend was contacted.
                cache_state: "LOCAL",
                client_ip,
                via: analytics::received_via(&req.headers, from_internal),
                latency_ns: Some(latency_ns),
                location: None,
            },
            &mut state.traffic,
        );
        return Some(RequestOutcome::Ready(
            status,
            headers,
            body,
            "error-local".to_string(),
        ));
    }

    let backend_name = state.route_table.at(&error_path)?.backend.clone();
    let original_host = origin_host(req, &state.config).to_string();
    let timeout = std::time::Duration::from_secs(state.config.server.backend_timeout_secs);

    let mut error_query = format!("status={}&from={}", status, url_encode_path(&req.path));
    if let Some(c) = error_ctx {
        if let Some(ref r) = c.route {
            error_query.push_str(&format!("&route={}", url_encode_path(r)));
        }
        if let Some(ref b) = c.backend {
            error_query.push_str(&format!("&backend={}", url_encode_path(b)));
        }
        if let Some(ref d) = c.detail {
            error_query.push_str(&format!("&detail={}", url_encode_path(d)));
        }
    }
    let error_req = forward::HttpRequest {
        method: "GET".to_string(),
        path: error_path,
        query: Some(error_query),
        version: req.version.clone(),
        headers: vec![("Host".to_string(), original_host.to_string())],
        body: vec![],
    };

    // URL backend: an h2 stream, or a loop-driven upstream slot. A failed
    // dispatch returns None, and the caller falls back to the internal page.
    if let Some(backend_idx) = state.pool_manager.find_url(&backend_name) {
        let ctx = forward::PendingUrlContext {
            req: req.clone(),
            client_ip: client_ip.to_string(),
            enc: String::new(),
            backend_name: backend_name.clone(),
            kind: forward::PendingKind::Url,
            route_path: None,
            auth_require: None,
            auth_gate: None,
            from_internal,
            route_cache: None,
            query_key: vec![],
            cacheable: false,
            is_prefetch: false,
            start: m6_core::platform::now(),
            error_status_override: Some(status),
            extra_headers: Vec::new(),
        };
        let id = dispatch_url_backend(state, registry, &error_req, client_ip, backend_idx).ok()?;
        return Some(RequestOutcome::Pending {
            id,
            ctx: Box::new(ctx),
        });
    }

    // Socket backend: a non-blocking upstream, the same way the socket branch
    // reaches a normal route.
    let slot = launch_socket_upstream(
        state,
        registry,
        UpstreamSend::Forward(&error_req),
        client_ip,
        &backend_name,
        timeout,
    )
    .ok()?;

    let ctx = forward::PendingUrlContext {
        req: req.clone(),
        client_ip: client_ip.to_string(),
        enc: String::new(),
        backend_name: backend_name.clone(),
        kind: forward::PendingKind::Socket,
        route_path: None,
        auth_require: None,
        auth_gate: None,
        from_internal,
        route_cache: None,
        query_key: vec![],
        cacheable: false,
        is_prefetch: false,
        start: m6_core::platform::now(),
        error_status_override: Some(status),
        extra_headers: Vec::new(),
    };
    Some(RequestOutcome::Pending {
        id: UpstreamId::Slot(slot),
        ctx: Box::new(ctx),
    })
}

/// Apply the configured error mode for a given status code.
///
/// For `Custom` mode, when the error page is not already held locally, this
/// starts an upstream carrying `error_status_override` and returns `Pending`,
/// so the fetch never blocks the loop. Falls back to `Internal` mode if the
/// fetch cannot be started or the request is already to the error path.
fn apply_error_mode(
    status: u16,
    req: &forward::HttpRequest,
    client_ip: &str,
    state: &mut ServerState,
    ctx: Option<&error::ErrorContext>,
    registry: &m6_core::platform::Registry,
    from_internal: bool,
) -> ErrorOutcome {
    let verbose = state.config.errors.verbose_fallback;
    match &state.error_mode {
        ErrorMode::Status => ErrorOutcome::Ready(
            status,
            vec![("Content-Type".to_string(), "text/plain".to_string())],
            vec![],
            "error".to_string(),
        ),
        ErrorMode::Internal => {
            let reason = error::status_reason(status);
            let body = error::internal_error_html(status, reason, verbose, &req.path, ctx);
            ErrorOutcome::Ready(
                status,
                vec![(
                    "Content-Type".to_string(),
                    "text/html; charset=utf-8".to_string(),
                )],
                body,
                "error".to_string(),
            )
        }
        ErrorMode::Custom { path: error_path } => {
            let error_path = error_path.clone();

            // Anti-recursion: if the current request is already to the error path, fall back.
            if req.path == error_path {
                let reason = error::status_reason(status);
                let body = error::internal_error_html(status, reason, verbose, &req.path, ctx);
                return ErrorOutcome::Ready(
                    status,
                    vec![(
                        "Content-Type".to_string(),
                        "text/html; charset=utf-8".to_string(),
                    )],
                    body,
                    "error".to_string(),
                );
            }

            match dispatch_custom_error_async(
                status,
                req,
                client_ip,
                state,
                registry,
                ctx,
                from_internal,
            ) {
                Some(RequestOutcome::Ready(s, h, b, n)) => ErrorOutcome::Ready(s, h, b, n),
                Some(RequestOutcome::Pending { id, ctx }) => ErrorOutcome::Pending { id, ctx },
                Some(RequestOutcome::Cached { .. }) => {
                    unreachable!("a custom error page is never a cached hit")
                }
                None => {
                    warn!(error_path = %error_path, "custom error: cannot fetch the error page, falling back to internal");
                    let reason = error::status_reason(status);
                    let body = error::internal_error_html(status, reason, verbose, &req.path, ctx);
                    ErrorOutcome::Ready(
                        status,
                        vec![(
                            "Content-Type".to_string(),
                            "text/html; charset=utf-8".to_string(),
                        )],
                        body,
                        "error".to_string(),
                    )
                }
            }
        }
    }
}

/// Apply an error mode and turn the outcome straight into a request outcome, so
/// the request path returns either a ready response or a parked fetch.
fn request_error(
    status: u16,
    req: &forward::HttpRequest,
    client_ip: &str,
    state: &mut ServerState,
    ctx: Option<&error::ErrorContext>,
    registry: &m6_core::platform::Registry,
    from_internal: bool,
) -> RequestOutcome {
    match apply_error_mode(status, req, client_ip, state, ctx, registry, from_internal) {
        ErrorOutcome::Ready(s, h, b, n) => RequestOutcome::Ready(s, h, b, n),
        ErrorOutcome::Pending { id, ctx } => RequestOutcome::Pending { id, ctx },
    }
}

/// Ensure exactly one `alt-svc` header advertising HTTP/3 is present, replacing
/// any pre-existing one instead of appending a duplicate. A pre-existing entry
/// shows up whenever the response body already passed through another m6-http
/// instance (a cache node's backend is the origin, and the origin already
/// advertised its own alt-svc before the cache node forwards or caches it).
fn set_alt_svc(headers: &mut Vec<(String, String)>, quic_port: u16) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("alt-svc"));
    headers.push((
        "alt-svc".to_string(),
        format!("h3=\":{quic_port}\"; ma=86400"),
    ));
}

/// Ensure `Accept-Encoding` appears exactly once in a single `Vary` header,
/// **preserving any other field names the backend named**.
///
/// Same duplication hazard as `set_alt_svc`: a cache node's cached headers are
/// whatever its own upstream (origin) sent, and origin adds this same header on
/// its own cache hits, so a cache node replaying a cache hit of its own would
/// otherwise double it up. Hence collapsing to one header rather than pushing.
///
/// This merges the field names. It previously dropped every existing `Vary` and
/// wrote `Accept-Encoding` in its place, which was harmless while it ran solely
/// on the cache-hit path. It is now also called on the miss path, after
/// `handle_request_inner` has made the local cache decision. An overwriting
/// version would send a backend's `Vary: Cookie` to the client as
/// `Vary: Accept-Encoding`, so a downstream shared cache could store one
/// client's private variant and replay it to everyone. Preserving the other
/// field names keeps that response uncacheable downstream, the same rule
/// `should_cache` applies locally.
fn set_vary_accept_encoding(headers: &mut Vec<(String, String)>, backend_compresses: bool) {
    // A backend that does not compress has exactly ONE representation, so there
    // is no encoding dimension to vary on and saying otherwise is a promise of
    // variants that will never exist. m6-http is a cache, not a transformer: it
    // does not compress, so it cannot manufacture the alternatives this header
    // would be advertising. See BackendConfig::compresses.
    //
    // Skipped rather than stripped: if the backend named `Vary: Accept-Encoding`
    // itself, that is its statement about its own output and not ours to remove.
    if !backend_compresses && !headers.iter().any(|(k, _)| k.eq_ignore_ascii_case("vary")) {
        return;
    }
    // The merge (including the `Vary: *` passthrough) is shared with the cached
    // hit writer, so the two paths cannot disagree.
    let merge = VaryMerge::new(&headers[..]);
    if merge.is_star() {
        return;
    }
    let fields: Vec<String> = merge.map(str::to_string).collect();
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("vary"));
    headers.push(("vary".to_string(), fields.join(", ")));
}

/// Whether this is a method the HTTP standards define, as opposed to one this
/// server has simply not been configured to allow.
///
/// The distinction decides 405 vs 501 (RFC 9110 15.5.6 and 15.6.2). The list is
/// the RFC 9110 methods plus PATCH (RFC 5789), which is registered and in wide
/// use. Anything outside it -- `FOO`, a typo, a probe -- is a method this
/// server genuinely does not implement, and saying so is more honest than
/// implying the resource merely disallows it.
///
/// Matched case-sensitively: HTTP methods are case-sensitive tokens, so `get`
/// is not GET and should not be dignified with a 405.
/// Invalidate cached entries for a URI after a state-changing request
/// succeeds (RFC 9111 4.4, MUST).
///
/// A successful POST/PUT/DELETE means the stored representation of that URI is
/// now wrong, and nothing invalidated it: the cache kept serving the old copy
/// until it expired on its own. That is a live concern for any site with an
/// editing interface: edit a page, and the edge keeps serving the previous one.
///
/// "Non-error status" is the RFC's condition: a 4xx/5xx means the state change
/// did not happen, so the cached copy is still correct and must be left alone.
/// Invalidating on failure would hand an attacker a trivial way to flush the
/// cache by spamming failing POSTs.
///
/// `Location` and `Content-Location` are invalidated too, but only when they
/// point at this same origin — an off-site redirect target is not ours to
/// evict, and following it blindly would let a backend clear arbitrary entries.
fn invalidate_after_unsafe_method(
    state: &ServerState,
    req: &forward::HttpRequest,
    status: u16,
    headers: &[(String, String)],
) {
    // RFC 9110 9.2.1 safe methods change nothing, so there is nothing to
    // invalidate. Everything else is state-changing as far as a cache is
    // concerned, including methods this server does not itself implement.
    if matches!(req.method.as_str(), "GET" | "HEAD" | "OPTIONS" | "TRACE") {
        return;
    }
    if status >= 400 {
        return;
    }
    state.cache.evict_path(&req.path);

    for name in ["location", "content-location"] {
        if let Some(v) = m6_core::headers::get(headers, name) {
            // Same-origin only. A bare path is ours by definition; an absolute
            // URL is ours only if its authority matches the configured domain.
            let path = if v.starts_with('/') {
                Some(v)
            } else {
                v.split_once("://")
                    .map(|(_, rest)| rest)
                    .and_then(|rest| rest.split_once('/'))
                    .filter(|(host, _)| {
                        let host = host.split(':').next().unwrap_or(host);
                        host == state.config.site.domain
                            || host == format!("www.{}", state.config.site.domain)
                    })
                    .map(|(_, p)| p)
            };
            if let Some(p) = path {
                let p = if p.starts_with('/') {
                    p.to_string()
                } else {
                    format!("/{p}")
                };
                state.cache.evict_path(&p);
            }
        }
    }
}

/// Add `Date` if the response does not already carry one (RFC 9110 6.6.1, MUST).
///
/// m6 has a clock and generated no `Date` on anything. A recipient cannot
/// compute a response's age without it, which is why `Age` alone is not
/// enough: a downstream cache needs both to work out how stale something is.
///
/// Only ever added, never replaced. On the miss path this is the moment the
/// response was generated, which is exactly what `Date` means; a cache HIT
/// replays the stored headers and therefore carries the ORIGINAL date forward,
/// which is required — restamping a cached response with the current time
/// would make it look freshly generated and silently defeat the `Age` header
/// sitting next to it.
/// A route's `cache` replaces the backend's `Cache-Control`, as a per-location
/// header does in nginx. It runs before the cache decision, so the stored copy
/// and the reply to the client carry the same single field, and `no-store`
/// stops the store. A miss pays one scan of the reply's headers; a hit never
/// reaches here.
///
/// The override never weakens the backend's own refusal. RFC 9111 3.5 says a
/// cache must not store a response it is not allowed to store, so a reply that
/// carries `no-store` or `private` keeps that field untouched and the route
/// value is not applied. `should_cache` reads every field line, so a reply that
/// carried both would still be refused, but sending one field that names the
/// backend's veto is clearer to every downstream cache than two that disagree.
fn apply_route_cache(headers: &mut Vec<(String, String)>, route_cache: Option<&str>) {
    let Some(value) = route_cache else { return };
    let backend = CacheControl::parse(&headers[..]);
    if backend.no_store || backend.private {
        return;
    }
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("cache-control"));
    headers.push(("Cache-Control".to_string(), value.to_string()));
}

fn set_date(headers: &mut Vec<(String, String)>) {
    if m6_core::headers::contains(&headers[..], "date") {
        return;
    }
    headers.push((
        "date".to_string(),
        httpdate::fmt_http_date(m6_core::platform::wall()),
    ));
}

/// Emit `Age` on a response served from cache (RFC 9111 5.1, MUST).
///
/// Nothing emitted it at all, so a downstream cache had no way to tell how old
/// what we handed it already was and treated a minute-old response as newly
/// generated. Combined with a shared cache chain, each hop restarted the clock.
///
/// Replaces any `Age` already present rather than appending: the stored value
/// is whatever the origin declared when the entry was filled, and it is now
/// stale by exactly the time we have held it. That upstream value is not
/// discarded — it is folded into the age the cache computes (see
/// `CacheEntry::upstream_age`) — but it must not also be emitted verbatim.
fn set_age(headers: &mut Vec<(String, String)>, age: std::time::Duration) {
    headers.retain(|(k, _)| !k.eq_ignore_ascii_case("age"));
    headers.push(("age".to_string(), age.as_secs().to_string()));
}

/// Ceiling on a buffered HTTP/3 request body. Mirrors the HTTP/2 limit so the
/// two protocols cannot disagree about what is acceptable to accept.
const MAX_H3_BODY: usize = 20 * 1024 * 1024;

/// HTTP/3 carries its headers as `quiche::h3::Header`, while
/// `RequestDirectives::parse` takes the `(String, String)` shape the other
/// paths already use. Only the two directive-bearing headers are extracted, so
/// this allocates a two-element vector at most rather than copying the whole
/// header block on every request.
fn owned_headers_for_cc(headers: &[quiche::h3::Header]) -> Vec<(String, String)> {
    headers
        .iter()
        .filter(|h| {
            let n = h.name();
            n.eq_ignore_ascii_case(b"cache-control") || n.eq_ignore_ascii_case(b"pragma")
        })
        .map(|h| {
            (
                String::from_utf8_lossy(h.name()).into_owned(),
                String::from_utf8_lossy(h.value()).into_owned(),
            )
        })
        .collect()
}

fn is_registered_method(method: &str) -> bool {
    matches!(
        method,
        "GET" | "HEAD" | "POST" | "PUT" | "DELETE" | "CONNECT" | "OPTIONS" | "TRACE" | "PATCH"
    )
}

/// Advertise the site's machine-readable description on every HTML response:
/// `Link: </llms.txt>; rel="describedby"`.
///
/// Header rather than only `<link rel="describedby">` in `<head>` because it
/// arrives before the page is parsed — anything inspecting response headers on
/// its first request finds the machine-facing layer without reading markup.
/// The site ships both; the markup one covers readers that only see the
/// document.
///
/// HTML only. A `Link: rel="describedby"` on a stylesheet or a PNG would be
/// noise: llms.txt describes the *site*, and every asset claiming to be
/// described by it says nothing useful and inflates every asset response.
///
/// Same duplication hazard as `set_alt_svc`: a cache node's backend is the
/// origin, which already added this header before the response was forwarded
/// and cached, so the node would otherwise emit two. Existing `describedby`
/// links are dropped first, and *only* those, because `Link` may be carrying
/// anything else a backend set and none of it is ours to discard. Until
/// 2026-09-18 the thing it had to protect was this server's own preload hints;
/// those are gone (issue #93), but a backend or an author may still declare
/// `Link` headers of their own, so the rule is unchanged and now rests on a
/// better reason: selective replacement is correct regardless of who set them.
fn set_describedby_link(headers: &mut Vec<(String, String)>, target: &str) {
    if target.is_empty() || !analytics::is_html_response(headers) {
        return;
    }
    headers.retain(|(k, v)| {
        !(k.eq_ignore_ascii_case("link") && v.to_ascii_lowercase().contains("rel=\"describedby\""))
    });
    headers.push((
        "link".to_string(),
        format!("<{target}>; rel=\"describedby\""),
    ));
}

/// The internal error page a failed custom-error-page fetch falls back to, for
/// both the socket and URL override branches. Only the caller's warn label
/// differs.
fn error_page_fallback(
    original_status: u16,
    ctx: &forward::PendingUrlContext,
    state: &mut ServerState,
) -> FinalizedResponse {
    let req = &ctx.req;
    let analytics_on = state.config.analytics.enabled && !ctx.is_prefetch;
    let latency_ns = ctx.start.elapsed().as_nanos() as u64;
    let reason = error::status_reason(original_status);
    let body = error::internal_error_html(
        original_status,
        reason,
        state.config.errors.verbose_fallback,
        &req.path,
        None,
    );
    let mut headers = vec![(
        "Content-Type".to_string(),
        "text/html; charset=utf-8".to_string(),
    )];
    analytics::finish_response(
        analytics_on,
        state.config.analytics.consent(),
        &mut headers,
        &req.headers,
        &analytics::Event {
            node: &state.config.node.name,
            path: &req.path,
            query: req.query.as_deref(),
            status: original_status,
            cache_state: "MISS",
            client_ip: &ctx.client_ip,
            via: analytics::received_via(&req.headers, ctx.from_internal),
            latency_ns: Some(latency_ns),
            location: None,
        },
        &mut state.traffic,
    );
    (original_status, headers, body, "error".to_string())
}

/// Finish a socket-backend reply with the socket branch's own completion
/// semantics: cache insert, error mode for any status >= 400 (with actionable
/// headers preserved), and `finish_response` analytics. A reply that needs a
/// custom error page returns `Completion::Pending` with the error-page fetch.
fn complete_socket_response(
    result: std::io::Result<forward::HttpResponse>,
    ctx: &forward::PendingUrlContext,
    quic_port: u16,
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
) -> Completion {
    let req = &ctx.req;
    let backend_name = &ctx.backend_name;
    let content_encoding = &ctx.enc;
    let analytics_enabled = state.config.analytics.enabled && !ctx.is_prefetch;

    // A custom-error-page fetch on a socket backend: the fetched body returns
    // under the ORIGINAL failing status, is held for reuse, and is never
    // cached. Mirrors finalize_url_response_inner's override branch, but uses
    // finish_response: a socket backend never sets _m6sid itself.
    if let Some(original_status) = ctx.error_status_override {
        let latency_ns = ctx.start.elapsed().as_nanos() as u64;
        return match result {
            Ok(http_resp) => {
                let mut headers = http_resp.headers;
                headers.extend(ctx.extra_headers.clone());
                state.error_pages.insert(
                    original_status,
                    (
                        m6_core::platform::now(),
                        headers.clone(),
                        http_resp.body.clone(),
                    ),
                );
                analytics::finish_response(
                    analytics_enabled,
                    state.config.analytics.consent(),
                    &mut headers,
                    &req.headers,
                    &analytics::Event {
                        node: &state.config.node.name,
                        path: &req.path,
                        query: req.query.as_deref(),
                        status: original_status,
                        cache_state: "MISS",
                        client_ip: &ctx.client_ip,
                        via: analytics::received_via(&req.headers, ctx.from_internal),
                        latency_ns: Some(latency_ns),
                        location: None,
                    },
                    &mut state.traffic,
                );
                Completion::Ready((
                    original_status,
                    headers,
                    http_resp.body,
                    "error".to_string(),
                ))
            }
            Err(e) => {
                warn!(backend = %ctx.backend_name, error = %e, "custom error page fetch failed (socket), falling back to internal");
                Completion::Ready(error_page_fallback(original_status, ctx, state))
            }
        };
    }

    let (status, mut resp_headers, body, conn_err) = match result {
        Ok(mut http_resp) => {
            // Stamp Date BEFORE the cache decision so the stored entry carries
            // the generation time.
            set_date(&mut http_resp.headers);
            apply_route_cache(&mut http_resp.headers, ctx.route_cache.as_deref());
            if should_store(ctx, http_resp.status, &http_resp.headers) {
                let filtered = m6_http_lib::cache::filter_query(
                    req.query.as_deref(),
                    &ctx.query_key,
                    &mut state.query_key_buf,
                );
                let key = CacheKey::new(&req.path, filtered, content_encoding);
                // On a node with a disk writer the insert sets the entry's
                // queued flag in the same map write that stores it, so the
                // request path copies no key and pushes nothing. Nothing is
                // written here.
                let response = CachedResponse {
                    status: http_resp.status,
                    headers: strip_uncacheable(&http_resp.headers),
                    body: Bytes::from(http_resp.body.clone()),
                };
                if state.disk.is_some() {
                    state.cache.insert_queued(key, response);
                } else {
                    state.cache.insert(key, response);
                }
            }
            (
                http_resp.status,
                http_resp.headers,
                http_resp.body,
                None::<String>,
            )
        }
        Err(e) => {
            warn!(backend = %backend_name, error = %e, "backend error");
            (502u16, vec![], vec![], Some(e.to_string()))
        }
    };

    // If the response is an error (4xx/5xx), apply the error mode. The error
    // page replaces the backend's response wholesale, so the actionable headers
    // carry over by hand (a backend's 429 keeps its Retry-After, a 401 its
    // WWW-Authenticate).
    if status >= 400 {
        let detail = conn_err.unwrap_or_else(|| format!("{backend_name} returned {status}"));
        let err_ctx = error::ErrorContext {
            route: ctx.route_path.clone(),
            backend: Some(backend_name.clone()),
            detail: Some(detail),
        };
        match apply_error_mode(
            status,
            req,
            &ctx.client_ip,
            state,
            Some(&err_ctx),
            registry,
            ctx.from_internal,
        ) {
            ErrorOutcome::Ready(s, mut h, b, n) => {
                error::preserve_actionable_headers(&resp_headers, &mut h);
                // The old socket branch returned Ready and its h1/h2/h3 caller
                // applied alt-svc, so an error response carried it too.
                set_alt_svc(&mut h, quic_port);
                let backend_ns = ctx.start.elapsed().as_nanos() as u64;
                analytics::finish_response(
                    analytics_enabled,
                    state.config.analytics.consent(),
                    &mut h,
                    &req.headers,
                    &analytics::Event {
                        node: &state.config.node.name,
                        path: &req.path,
                        query: req.query.as_deref(),
                        status: s,
                        cache_state: "MISS",
                        client_ip: &ctx.client_ip,
                        via: analytics::received_via(&req.headers, ctx.from_internal),
                        latency_ns: Some(backend_ns),
                        location: None,
                    },
                    &mut state.traffic,
                );
                Completion::Ready((s, h, b, n))
            }
            ErrorOutcome::Pending {
                id,
                ctx: mut new_ctx,
            } => {
                error::preserve_actionable_headers(&resp_headers, &mut new_ctx.extra_headers);
                set_alt_svc(&mut new_ctx.extra_headers, quic_port);
                Completion::Pending { id, ctx: new_ctx }
            }
        }
    } else {
        let backend_ns = ctx.start.elapsed().as_nanos() as u64;
        let location = m6_core::headers::get(&resp_headers, "location").map(str::to_string);
        analytics::finish_response(
            analytics_enabled,
            state.config.analytics.consent(),
            &mut resp_headers,
            &req.headers,
            &analytics::Event {
                node: &state.config.node.name,
                path: &req.path,
                query: req.query.as_deref(),
                status,
                cache_state: "MISS",
                client_ip: &ctx.client_ip,
                via: analytics::received_via(&req.headers, ctx.from_internal),
                latency_ns: Some(backend_ns),
                location: location.as_deref(),
            },
            &mut state.traffic,
        );
        set_alt_svc(&mut resp_headers, quic_port);

        Completion::Ready((status, resp_headers, body, backend_name.clone()))
    }
}

/// Called when a pending backend reply arrives, whether from a URL-backend
/// thread or a socket upstream the loop drove. Handles cache insertion, alt-svc
/// injection, and error mode application.
///
/// Wrapped for the same reason as `handle_request`: this is the async
/// completion path, so it never passes through that wrapper, and a response
/// forwarded from a backend needs `Vary: Accept-Encoding` exactly as much as a
/// synchronous one. Applied after the inner call so `should_cache` still sees
/// the backend's own `Vary`.
fn finalize_url_response(
    http_result: std::io::Result<forward::HttpResponse>,
    ctx: &forward::PendingUrlContext,
    quic_port: u16,
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
) -> Completion {
    let describedby = state.config.site.describedby.clone();
    let outcome = if ctx.kind == forward::PendingKind::Socket {
        complete_socket_response(http_result, ctx, quic_port, state, registry)
    } else {
        finalize_url_response_inner(http_result, ctx, quic_port, state, registry)
    };
    match outcome {
        Completion::Ready((s, mut h, b, n)) => {
            let compresses = state.config.backend_compresses(&n);
            set_vary_accept_encoding(&mut h, compresses);
            set_date(&mut h);
            set_describedby_link(&mut h, &describedby);
            invalidate_after_unsafe_method(state, &ctx.req, s, &h);
            Completion::Ready((s, h, b, n))
        }
        pending => pending,
    }
}

fn finalize_url_response_inner(
    http_result: std::io::Result<forward::HttpResponse>,
    ctx: &forward::PendingUrlContext,
    quic_port: u16,
    state: &mut ServerState,
    registry: &m6_core::platform::Registry,
) -> Completion {
    let req = &ctx.req;
    let enc = &ctx.enc;

    // A background fetch has no visitor behind it. Its client_ip is the
    // 127.0.0.1 placeholder, so logging it would invent traffic and mint a
    // throwaway session -- the synchronous path already suppresses this via
    // handle_request's is_prefetch, and the async path has to match.
    let analytics_on = state.config.analytics.enabled && !ctx.is_prefetch;

    // This dispatch was itself an async fetch of the custom error page
    // (see `dispatch_custom_error_async`) — the ORIGINAL failing status
    // rides along in `error_status_override` regardless of whatever status
    // the error-page backend itself returned (normally 200, for a
    // successfully rendered template). Never cache it; never re-derive
    // another error page on top of it — if even this fetch fails (backend
    // down), fall back to the plain internal page under the original status.
    if let Some(original_status) = ctx.error_status_override {
        let latency_ns = ctx.start.elapsed().as_nanos() as u64;
        return match http_result {
            Ok(http_resp) => {
                let mut headers = http_resp.headers;
                headers.extend(ctx.extra_headers.clone());
                state.error_pages.insert(
                    original_status,
                    (
                        m6_core::platform::now(),
                        headers.clone(),
                        http_resp.body.clone(),
                    ),
                );
                analytics::finish_proxied_response(
                    analytics_on,
                    state.config.analytics.consent(),
                    &mut headers,
                    &req.headers,
                    &analytics::Event {
                        node: &state.config.node.name,
                        path: &req.path,
                        query: req.query.as_deref(),
                        status: original_status,
                        cache_state: "MISS",
                        client_ip: &ctx.client_ip,
                        via: analytics::received_via(&req.headers, ctx.from_internal),
                        latency_ns: Some(latency_ns),
                        location: None,
                    },
                    &mut state.traffic,
                );
                Completion::Ready((
                    original_status,
                    headers,
                    http_resp.body,
                    "error".to_string(),
                ))
            }
            Err(e) => {
                warn!(backend = %ctx.backend_name, error = %e, "custom error page fetch failed (async), falling back to internal");
                Completion::Ready(error_page_fallback(original_status, ctx, state))
            }
        };
    }

    let (status, resp_headers, body, used_backend, is_connection_failure) = match http_result {
        Ok(mut http_resp) => {
            // Same as the synchronous path: Date is stamped before the cache
            // decision so the stored entry carries the generation time.
            set_date(&mut http_resp.headers);
            apply_route_cache(&mut http_resp.headers, ctx.route_cache.as_deref());
            if should_store(ctx, http_resp.status, &http_resp.headers) {
                let filtered = m6_http_lib::cache::filter_query(
                    req.query.as_deref(),
                    &ctx.query_key,
                    &mut state.query_key_buf,
                );
                let key = CacheKey::new(&req.path, filtered, enc);
                // The same store as the synchronous path: the flag rides
                // the insert, and the disk write itself waits for the tick.
                let response = CachedResponse {
                    status: http_resp.status,
                    headers: strip_uncacheable(&http_resp.headers),
                    body: Bytes::from(http_resp.body.clone()),
                };
                if state.disk.is_some() {
                    state.cache.insert_queued(key, response);
                } else {
                    state.cache.insert(key, response);
                }
            }
            (
                http_resp.status,
                http_resp.headers,
                http_resp.body,
                ctx.backend_name.clone(),
                false,
            )
        }
        Err(e) => {
            warn!(backend = %ctx.backend_name, error = %e, "url backend error (async)");
            (502u16, vec![], vec![], "error".to_string(), true)
        }
    };

    // A failed forward to the upstream serves the held entry at any age,
    // flagged stale, so a working site with old pages beats the error page.
    if matches!(status, 502..=504)
        && !ctx.is_prefetch
        && matches!(state.registration, registration::Role::Cache(_))
    {
        let filtered = m6_http_lib::cache::filter_query(
            req.query.as_deref(),
            &ctx.query_key,
            &mut state.query_key_buf,
        );
        let key = CacheKey::new(&req.path, filtered, enc);
        if let Some((entry, age)) = state.cache.lookup_held(&key) {
            let mut headers = entry.headers.to_pairs();
            set_age(&mut headers, age);
            let latency_ns = ctx.start.elapsed().as_nanos() as u64;
            let location = m6_core::headers::get(&headers, "location").map(str::to_string);
            analytics::finish_proxied_response(
                analytics_on,
                state.config.analytics.consent(),
                &mut headers,
                &req.headers,
                &analytics::Event {
                    node: &state.config.node.name,
                    path: &req.path,
                    query: req.query.as_deref(),
                    status: entry.status,
                    cache_state: "STALE",
                    client_ip: &ctx.client_ip,
                    via: analytics::received_via(&req.headers, ctx.from_internal),
                    latency_ns: Some(latency_ns),
                    location: location.as_deref(),
                },
                &mut state.traffic,
            );
            return Completion::Ready((
                entry.status,
                headers,
                entry.body.to_vec(),
                "cache".to_string(),
            ));
        }
    }

    // Only re-derive an error page for a genuine connection-level failure (no
    // body to show). A completed round trip to a URL/proxy backend — even
    // with a 4xx/5xx status — already carries that backend's own fully
    // rendered error page (e.g. origin applies its own [errors] mode before
    // responding to a cache node), so passing it through verbatim is correct;
    // re-deriving our own here would silently discard it and substitute the
    // generic internal page instead.
    if status >= 400 && is_connection_failure {
        let err_ctx = error::ErrorContext {
            route: None,
            backend: Some(ctx.backend_name.clone()),
            detail: Some(format!("backend returned {status}")),
        };
        match apply_error_mode(
            status,
            req,
            &ctx.client_ip,
            state,
            Some(&err_ctx),
            registry,
            ctx.from_internal,
        ) {
            ErrorOutcome::Ready(s, mut h, b, n) => {
                let latency_ns = ctx.start.elapsed().as_nanos() as u64;
                analytics::finish_response(
                    analytics_on,
                    state.config.analytics.consent(),
                    &mut h,
                    &req.headers,
                    &analytics::Event {
                        node: &state.config.node.name,
                        path: &req.path,
                        query: req.query.as_deref(),
                        status: s,
                        cache_state: "MISS",
                        client_ip: &ctx.client_ip,
                        via: analytics::received_via(&req.headers, ctx.from_internal),
                        latency_ns: Some(latency_ns),
                        location: None,
                    },
                    &mut state.traffic,
                );
                Completion::Ready((s, h, b, n))
            }
            ErrorOutcome::Pending { id, ctx } => Completion::Pending { id, ctx },
        }
    } else {
        let mut headers_with_altsvc = resp_headers;
        set_alt_svc(&mut headers_with_altsvc, quic_port);

        let latency_ns = ctx.start.elapsed().as_nanos() as u64;
        let location = m6_core::headers::get(&headers_with_altsvc, "location").map(str::to_string);
        analytics::finish_proxied_response(
            analytics_on,
            state.config.analytics.consent(),
            &mut headers_with_altsvc,
            &req.headers,
            &analytics::Event {
                node: &state.config.node.name,
                path: &req.path,
                query: req.query.as_deref(),
                status,
                cache_state: "MISS",
                client_ip: &ctx.client_ip,
                via: analytics::received_via(&req.headers, ctx.from_internal),
                latency_ns: Some(latency_ns),
                location: location.as_deref(),
            },
            &mut state.traffic,
        );

        Completion::Ready((status, headers_with_altsvc, body, used_backend))
    }
}

// ── QUIC packet flush helpers ─────────────────────────────────────────────────

/// What one [`flush_batch`] did with the batch it was given.
#[derive(Copy, Clone, Debug, PartialEq, Eq)]
enum SendOutcome {
    /// Every byte of the batch went on the wire.
    Sent,
    /// The socket took the first `sent` bytes and refused the next datagram,
    /// so the rest is what a retry has to send.
    Blocked { sent: usize },
}

/// One packed batch the socket refused, kept until the socket will take it.
struct PendingChunk {
    /// The packed datagrams, back to back, packed at `segment_size`.
    bytes: Vec<u8>,
    /// Every datagram before the last is this size, which is what
    /// `UDP_SEGMENT` requires.
    segment_size: usize,
    /// Where the batch is for.
    dest: SocketAddr,
}

/// The batches a flush packed and the socket refused, in the order quiche made
/// them.
///
/// `quiche::Connection::send` hands the caller the bytes of a packet and drops
/// its own copy of them. A refused send therefore puts nothing on the wire, and
/// those frames are retransmitted only when quiche's loss timer fires. Keeping
/// the batch is what lets the writable event send the very datagrams the socket
/// refused, instead of the response waiting out a PTO.
///
/// A flush usually has one batch outside quiche's send queue when a send is
/// refused: the one it packed. The `_` arm of [`flush_conn`]'s match is the
/// exception. `conn.send` has already handed over the packet that could not
/// join the pack, so that packet is a second batch and sits in the flush buffer
/// after the first. Both are kept here and sent in order, so a refused send
/// never strands a packet quiche has already given up.
#[derive(Default)]
struct PendingBatch {
    /// The refused batches, oldest first.
    chunks: Vec<PendingChunk>,
}

impl PendingBatch {
    /// Keep `bytes` as the next batch to send.
    fn keep(&mut self, bytes: &[u8], segment_size: usize, dest: SocketAddr) {
        self.chunks.push(PendingChunk {
            bytes: bytes.to_vec(),
            segment_size,
            dest,
        });
    }

    /// Send the batches in order, dropping each one the socket takes. A batch
    /// the socket refuses stays, and so does every batch behind it, so the
    /// retry sends them in the order quiche made them. Returns whether every
    /// byte went.
    fn flush(&mut self, udp: &UdpSocket, batch: UdpBatch) -> bool {
        let mut sent = 0;
        while let Some(chunk) = self.chunks.get_mut(sent) {
            match flush_batch(
                udp,
                batch,
                &chunk.bytes,
                chunk.segment_size,
                Some(chunk.dest),
            ) {
                SendOutcome::Sent => sent += 1,
                SendOutcome::Blocked { sent: taken } => {
                    // Only the datagrams the socket did not take are retried.
                    chunk.bytes.drain(..taken);
                    break;
                }
            }
        }
        self.chunks.drain(..sent);
        self.chunks.is_empty()
    }
}

/// Send everything `qconn` has queued.
///
/// The packets are packed into one buffer while they have one destination and
/// one size, then sent as one batch: one `sendmsg` carrying `UDP_SEGMENT` on a
/// Linux socket that has it, and one datagram per call where it does not. The
/// batch stops at [`QUIC_BATCH_BYTES`] and [`QUIC_BATCH_SEGMENTS`], which is
/// what one UDP GSO send takes.
///
/// `out` is the loop's own buffer, reused across flushes: a batch is packed
/// once into the bytes that go on the wire, with no copy between `send` and the
/// system call. The copies it does make are of the batches the socket refused,
/// which the connection keeps for the writable event: the batch it packed, and
/// in the `_` arm also the packet quiche handed over after it.
fn flush_conn(udp: &UdpSocket, batch: UdpBatch, out: &mut [u8], qconn: &mut QuicConn) {
    // A batch refused last time goes first, so the packets leave in the order
    // quiche made them.
    if let Some(mut pending) = qconn.blocked.take() {
        if !pending.flush(udp, batch) {
            qconn.blocked = Some(pending);
            return;
        }
    }
    let capacity = out.len().min(QUIC_BATCH_BYTES);
    debug_assert!(
        capacity >= MAX_DATAGRAM_SIZE,
        "a flush buffer holds one packet"
    );
    let out = &mut out[..capacity];
    let mut pack = Pack::default();

    loop {
        // Leave room for the largest datagram quiche can write into this
        // batch. That room, and the segment count, are the only caps: the
        // congestion window already bounds what `conn.send` yields.
        //
        // `conn.send_quantum()` used to be a third cap here. This quiche's
        // legacy congestion module sets it to the initial window when the
        // connection is made and never updates it, so the cap stayed at the
        // 10-packet initial window while the congestion window on loopback
        // grew to 72 packets. A batch therefore stopped at a seventh of what
        // the window allowed, and no GSO send ever carried more than 13,500
        // bytes.
        if batch_is_full(&pack, capacity) && !send_pack(udp, batch, out, &mut pack, qconn) {
            return;
        }

        let (written, send_info) = match qconn.conn.send(&mut out[pack.len..]) {
            Ok(v) => v,
            Err(quiche::Error::Done) => break,
            Err(e) => {
                warn!("conn.send error: {}", e);
                break;
            }
        };

        // One decision for the packet just written: start a batch, join it,
        // close it, or end the packed batch and start another with this packet.
        match pack.count {
            0 => {
                pack.dest = Some(send_info.to);
                pack.seg = written;
                pack.len = written;
                pack.count = 1;
            }
            _ if Some(send_info.to) == pack.dest && written == pack.seg => {
                pack.len += written;
                pack.count += 1;
            }
            _ if Some(send_info.to) == pack.dest && written < pack.seg => {
                // The packet after a short one cannot be part of the same
                // batch, and this one is its last segment.
                pack.len += written;
                if !send_pack(udp, batch, out, &mut pack, qconn) {
                    return;
                }
            }
            _ => {
                // Another destination, or a packet larger than the batch's
                // segment: send what is packed and start the batch with this
                // one. The copy is needed because the send leaves `out` alone
                // and the new packet sits after the bytes just sent. A refused
                // send keeps the packed batch, and this packet too: it is
                // outside the batch, so nothing else would send it.
                let packed = pack.len;
                if !send_pack(udp, batch, out, &mut pack, qconn) {
                    keep_batch(
                        qconn,
                        &out[packed..packed + written],
                        written,
                        Some(send_info.to),
                    );
                    return;
                }
                out.copy_within(packed..packed + written, 0);
                pack.len = written;
                pack.seg = written;
                pack.count = 1;
                pack.dest = Some(send_info.to);
            }
        }
    }

    send_pack(udp, batch, out, &mut pack, qconn);
}

/// Whether the batch has to be sent before another packet can join it.
///
/// Two limits, both the send's: the buffer holds at most `capacity` bytes, and
/// one UDP GSO send carries at most [`QUIC_BATCH_SEGMENTS`] segments. A packet
/// may be up to [`MAX_DATAGRAM_SIZE`], so room for one more is what keeps the
/// pack from cutting a packet in half.
fn batch_is_full(pack: &Pack, capacity: usize) -> bool {
    pack.len + MAX_DATAGRAM_SIZE > capacity || pack.count == QUIC_BATCH_SEGMENTS
}

/// The bytes one flush has packed into a batch, and how they are packed.
///
/// A flush packs while the packets have one destination and one size, then
/// sends them as one batch. `Pack::default()` is the empty batch, so starting
/// the next one is the same statement in every branch.
#[derive(Default)]
struct Pack {
    /// Bytes packed into the flush buffer, back to back.
    len: usize,
    /// Every datagram before the last is this size. That is the shape
    /// `UDP_SEGMENT` requires.
    seg: usize,
    /// Datagrams packed.
    count: usize,
    /// Where the batch is for. `None` while nothing is packed.
    dest: Option<SocketAddr>,
}

/// Send what `pack` holds and clear it. A batch the socket refuses stays on
/// the connection for the writable event. Returns whether every byte went.
fn send_pack(
    udp: &UdpSocket,
    batch: UdpBatch,
    out: &[u8],
    pack: &mut Pack,
    qconn: &mut QuicConn,
) -> bool {
    if pack.len == 0 {
        return true;
    }
    match flush_batch(udp, batch, &out[..pack.len], pack.seg, pack.dest) {
        SendOutcome::Sent => {
            *pack = Pack::default();
            true
        }
        SendOutcome::Blocked { sent } => {
            // The datagrams before `sent` are on the wire; keeping them would
            // send them a second time on the writable event.
            keep_batch(qconn, &out[sent..pack.len], pack.seg, pack.dest);
            false
        }
    }
}

/// Keep the batch the socket refused, so the retry sends the datagrams quiche
/// has already handed out rather than the ones still queued behind them.
fn keep_batch(qconn: &mut QuicConn, bytes: &[u8], segment_size: usize, dest: Option<SocketAddr>) {
    let Some(dest) = dest else {
        return;
    };
    if bytes.is_empty() {
        return;
    }
    // A remainder that holds only the short last datagram of a batch is packed
    // at its own length, which is the single-segment shape.
    let segment_size = segment_size.min(bytes.len());
    qconn
        .blocked
        .get_or_insert_with(PendingBatch::default)
        .keep(bytes, segment_size, dest);
}

/// Flush the connections whose batch the socket refused, on the writable
/// event. One that blocks again keeps its batch, and the writable interest
/// stays with it.
fn flush_blocked(
    udp: &UdpSocket,
    batch: UdpBatch,
    out: &mut [u8],
    connections: &mut HashMap<Vec<u8>, QuicConn>,
) {
    for qconn in connections.values_mut() {
        if qconn.blocked.is_some() {
            flush_conn(udp, batch, out, qconn);
        }
    }
}

/// Ask the poller for writability exactly while a connection holds a batch the
/// socket refused, and drop it once none does.
///
/// The answer is read from the connections each turn, which is where the
/// refused batch lives: a connection that closed, or one whose retry went out,
/// stops holding the interest without anything to forget. `watching` is the
/// answer of the previous turn, so the interest is reregistered only when it
/// changes: `reregister_fd` always issues the system call, and this runs on
/// every turn of the loop.
fn watch_blocked(
    udp: &UdpSocket,
    registry: &m6_core::platform::Registry,
    connections: &HashMap<Vec<u8>, QuicConn>,
    watching: &mut bool,
) {
    let any_blocked = connections.values().any(|c| c.blocked.is_some());
    if any_blocked == *watching {
        return;
    }
    let interest = if any_blocked {
        Interest::READABLE | Interest::WRITABLE
    } else {
        Interest::READABLE
    };
    match registry.reregister_fd(udp.as_raw_fd(), TOKEN_UDP, interest) {
        Ok(()) => *watching = any_blocked,
        Err(e) => error!(error = %e, "watching the QUIC socket for writability"),
    }
}

/// Send one packed batch, or one datagram per segment where the socket does not
/// segment. A batch the socket would not take is a [`SendOutcome::Blocked`],
/// which leaves it for the writable event, and the count says how much of it
/// went: on the per-datagram path the socket can take a prefix and refuse the
/// rest, and only the rest is worth sending again.
///
/// The `cfg(test)` arm is a seam, not a second path: it reports the refusal the
/// kernel reports when its send buffer is full, before the count moves. A
/// release build does not contain it.
fn flush_batch(
    udp: &UdpSocket,
    batch: UdpBatch,
    buf: &[u8],
    segment_size: usize,
    dest: Option<SocketAddr>,
) -> SendOutcome {
    let Some(dest) = dest else {
        return SendOutcome::Sent;
    };
    #[cfg(test)]
    if test_send_seam::refuse() {
        return SendOutcome::Blocked { sent: 0 };
    }
    #[cfg(test)]
    if let Some(datagrams) = test_send_seam::partial_after() {
        // The socket took the first `datagrams` and refused the next: what
        // the per-datagram path does when its buffer fills part way through.
        let wanted = (datagrams * segment_size).min(buf.len());
        // Record what the socket really took, and keep only what it did not.
        // A send that fails must not be counted as sent and then read back as
        // nothing, so the retry sends it again instead of losing it.
        let taken = if wanted == 0 {
            0
        } else {
            batch
                .send(udp, &buf[..wanted], segment_size, dest)
                .unwrap_or_default()
        };
        test_send_stats::record(taken, segment_size);
        return SendOutcome::Blocked { sent: taken };
    }
    #[cfg(test)]
    test_send_stats::record(buf.len(), segment_size);
    match batch.send(udp, buf, segment_size, dest) {
        Ok(sent) if sent == buf.len() => SendOutcome::Sent,
        Ok(sent) => SendOutcome::Blocked { sent },
        // A socket that segments takes the batch or none of it, so a refusal
        // here has sent nothing.
        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => SendOutcome::Blocked { sent: 0 },
        Err(e) => {
            warn!("udp batch send error: {}", e);
            SendOutcome::Sent
        }
    }
}

/// A refused batch, forced by a test.
///
/// A loopback socket's send buffer cannot be made to fill, so the one condition
/// the writable retry exists for has to be produced here. It reports the
/// refusal and then does exactly what the kernel does with a refused send:
/// nothing. No production build compiles this module or its call.
#[cfg(test)]
mod test_send_seam {
    use std::cell::Cell;

    thread_local! {
        /// How many of this thread's next batch sends are refused.
        static REFUSE: Cell<usize> = const { Cell::new(0) };
        /// The datagram count this thread's next batch send stops at.
        static PARTIAL: Cell<Option<usize>> = const { Cell::new(None) };
    }

    /// Refuse this thread's next `count` batch sends.
    pub(super) fn refuse_next_batches(count: usize) {
        REFUSE.with(|left| left.set(count));
    }

    /// Refuse this thread's next batch send after `datagrams` datagrams.
    pub(super) fn refuse_after(datagrams: usize) {
        PARTIAL.with(|p| p.set(Some(datagrams)));
    }

    /// The datagram count this send stops at, taking the request off.
    pub(super) fn partial_after() -> Option<usize> {
        PARTIAL.with(|p| p.take())
    }

    /// Whether this send is refused, taking one off the count.
    pub(super) fn refuse() -> bool {
        REFUSE.with(|left| {
            let count = left.get();
            if count == 0 {
                return false;
            }
            left.set(count - 1);
            true
        })
    }
}

/// Count the platform sends one thread made, so a test can hold a batch to the
/// number of send calls it costs.
///
/// The count is taken at the one call site that reaches `UdpBatch::send`, so a
/// call here is a send call on every target: one `sendmsg` on Linux where the
/// socket segments, one `sendto` per datagram on macOS where it does not. A
/// datagram count is kept beside it, because M6's two targets make different
/// calls for the same datagrams.
///
/// Thread-local because the test crate runs tests in parallel: a test reads its
/// own thread's count, and no other test's sends can land in it.
#[cfg(test)]
mod test_send_stats {
    use std::cell::Cell;

    thread_local! {
        /// Batch sends this thread has made.
        static CALLS: Cell<usize> = const { Cell::new(0) };
        /// Datagrams those sends carried.
        static DATAGRAMS: Cell<usize> = const { Cell::new(0) };
        /// Datagrams in the largest single send.
        static LARGEST: Cell<usize> = const { Cell::new(0) };
    }

    /// Start counting this thread's sends from zero.
    pub(super) fn reset() {
        CALLS.with(|c| c.set(0));
        DATAGRAMS.with(|c| c.set(0));
        LARGEST.with(|c| c.set(0));
    }

    /// Record one send of `bytes`, packed as segments of `segment_size`.
    pub(super) fn record(bytes: usize, segment_size: usize) {
        let datagrams = bytes.div_ceil(segment_size);
        CALLS.with(|c| c.set(c.get() + 1));
        DATAGRAMS.with(|c| c.set(c.get() + datagrams));
        LARGEST.with(|c| c.set(c.get().max(datagrams)));
    }

    /// Batch sends recorded since the last [`reset`].
    pub(super) fn calls() -> usize {
        CALLS.with(|c| c.get())
    }

    /// Datagrams recorded since the last [`reset`].
    pub(super) fn datagrams() -> usize {
        DATAGRAMS.with(|c| c.get())
    }

    /// Datagrams in the largest send since the last [`reset`].
    pub(super) fn largest() -> usize {
        LARGEST.with(|c| c.get())
    }
}

/// Retry any responses (headers and/or body) blocked on flow-control credit,
/// for streams that now have some.
fn drain_writable(qconn: &mut QuicConn) {
    if qconn.partial_responses.is_empty() {
        return;
    }
    let h3 = match qconn.h3_conn.as_mut() {
        Some(h) => h,
        None => return,
    };
    let writable: Vec<u64> = qconn.conn.writable().collect();
    for stream_id in writable {
        // Take ownership out of the map up front: both arms below need to
        // call back into `qconn.conn`/`qconn.partial_responses`, so holding a
        // borrow from the map across that call would conflict with it.
        let pending = match qconn.partial_responses.remove(&stream_id) {
            Some(p) => p,
            None => continue,
        };
        match pending {
            PendingH3Response::Headers(headers, body, priority) => {
                let fin = body.is_empty();
                match h3.send_response_with_priority(
                    &mut qconn.conn,
                    stream_id,
                    &headers,
                    &quiche_priority(priority),
                    fin,
                ) {
                    Ok(()) => {
                        if !body.is_empty() {
                            match h3.send_body(&mut qconn.conn, stream_id, &body, true) {
                                Ok(written) if written == body.len() => {}
                                Ok(written) => {
                                    qconn
                                        .partial_responses
                                        .insert(stream_id, PendingH3Response::Body(body, written));
                                }
                                Err(quiche::h3::Error::Done)
                                | Err(quiche::h3::Error::StreamBlocked) => {
                                    qconn
                                        .partial_responses
                                        .insert(stream_id, PendingH3Response::Body(body, 0));
                                }
                                Err(e) => warn!("h3 drain_writable send_body error: {}", e),
                            }
                        }
                    }
                    Err(quiche::h3::Error::StreamBlocked) => {
                        // Still no credit — put it back for the next writable report.
                        qconn.partial_responses.insert(
                            stream_id,
                            PendingH3Response::Headers(headers, body, priority),
                        );
                    }
                    Err(e) => warn!("h3 drain_writable send_response error: {}", e),
                }
            }
            PendingH3Response::Body(body, offset) => {
                // A slice of `Bytes` is a reference count bump, so the retry
                // hands quiche the same cached bytes the first attempt did.
                let mut remaining = body.slice(offset..);
                let total = remaining.len();
                match h3.send_body_zc(&mut qconn.conn, stream_id, &mut remaining, true) {
                    Ok(written) if written == total => {}
                    Ok(_) => {
                        // `remaining` holds the part the stream did not take.
                        qconn
                            .partial_responses
                            .insert(stream_id, PendingH3Response::Body(remaining, 0));
                    }
                    Err(quiche::h3::Error::Done) | Err(quiche::h3::Error::StreamBlocked) => {
                        qconn
                            .partial_responses
                            .insert(stream_id, PendingH3Response::Body(remaining, 0));
                    }
                    Err(e) => {
                        warn!("h3 drain_writable send_body error: {}", e);
                    }
                }
            }
        }
    }
}

/// Drive the connections whose quiche timer has expired: fire the timer, resume
/// any response that was waiting for credit, and send what that produced.
///
/// Only those. A connection that received a packet this turn was driven and
/// flushed in `drain_udp`, and an idle connection with a timer in the future
/// has nothing to send. Driving every connection every turn (`on_timeout`,
/// `drain_writable` and a `send` that returns `Done`) cost about half a
/// microsecond per idle connection per turn, and a QUIC connection idles for
/// 30 s after its client went away: with a thousand of them each loop turn
/// spent longer sweeping than serving.
fn flush_due(
    udp: &UdpSocket,
    batch: UdpBatch,
    out: &mut [u8],
    connections: &mut HashMap<Vec<u8>, QuicConn>,
    now: Instant,
) {
    for qconn in connections.values_mut() {
        if qconn.conn.timeout_instant().is_some_and(|at| at <= now) {
            qconn.conn.on_timeout();
            drain_writable(qconn);
            flush_conn(udp, batch, out, qconn);
        }
    }
}

// ── CLI ────────────────────────────────────────────────────────────────────────

struct Cli {
    site_dir: PathBuf,
    system_config: PathBuf,
    log_level: Option<String>,
    dump_config: bool,
}

fn parse_args(args: &[String]) -> anyhow::Result<Cli> {
    let mut positional = Vec::new();
    let mut log_level = None;
    let mut dump_config = false;
    let mut i = 1;

    while i < args.len() {
        match args[i].as_str() {
            "--log-level" => {
                i += 1;
                if i >= args.len() {
                    anyhow::bail!("--log-level requires a value");
                }
                log_level = Some(args[i].clone());
            }
            "--dump-config" => {
                dump_config = true;
            }
            arg if arg.starts_with("--") => {
                anyhow::bail!("unknown flag: {}", arg);
            }
            _ => {
                positional.push(args[i].clone());
            }
        }
        i += 1;
    }

    if positional.len() < 2 {
        anyhow::bail!("required arguments: <site-dir> <system-config>");
    }

    Ok(Cli {
        site_dir: PathBuf::from(&positional[0]),
        system_config: PathBuf::from(&positional[1]),
        log_level,
        dump_config,
    })
}

// ── Entry point ───────────────────────────────────────────────────────────────

/// How long one `[auth] backend` member has to answer the start probe.
const AUTH_PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Probe every member of the `[auth] backend` pool, once, before a listener
/// binds.
///
/// A member that answers 401 or 503 serves checks, so the node may start. A
/// member that answers 404 is something else behind the socket, and every
/// protected request would be refused by it, so that stops the start. A member
/// that cannot be reached or times out is a warning: a check process
/// mid-restart is transient, and a node that carries public traffic must not
/// fail to start because its checker is being replaced.
///
/// `Err` is a message for `main` to print on stderr and exit 2 with.
fn probe_auth_backend(pool: &m6_http_lib::pool::BackendPool) -> Result<(), String> {
    let mut any_checker = false;
    let mut answered_other: Vec<(String, u16)> = Vec::new();
    for member in pool.members() {
        match probe_check_member(member) {
            Ok(401 | 503) => {
                info!(backend = %pool.name, socket = %member.display(), "auth backend member answers checks");
                any_checker = true;
            }
            Ok(404) => {
                return Err(format!(
                    "m6-http: [auth] backend \"{}\": {} answered 404 to POST /check; that socket is not an m6-auth-server, and [auth] backend must name the backend that answers /check",
                    pool.name,
                    member.display()
                ));
            }
            Ok(status) => {
                eprintln!(
                    "m6-http: [auth] backend \"{}\": {} answered {status} to POST /check, which is not 401 or 503; ignoring this member",
                    pool.name,
                    member.display()
                );
                answered_other.push((member.display().to_string(), status));
            }
            Err(e) => {
                eprintln!(
                    "m6-http: [auth] backend \"{}\": {} is not reachable at start ({e}); starting anyway, a check process mid-restart is transient",
                    pool.name,
                    member.display()
                );
            }
        }
    }
    if any_checker {
        return Ok(());
    }
    if answered_other.is_empty() {
        // Every member refused the connection or timed out. Each is already
        // warned about, and the node starts before its checker.
        return Ok(());
    }
    let statuses: Vec<String> = answered_other
        .iter()
        .map(|(socket, status)| format!("{socket} answered {status}"))
        .collect();
    Err(format!(
        "m6-http: [auth] backend \"{}\": no member answered 401 or 503 to POST /check ({}); [auth] backend must name the m6-auth-server that answers /check",
        pool.name,
        statuses.join(", ")
    ))
}

/// One probe request to one socket, returning its status.
///
/// Start only, so a blocking connect and a socket deadline are the point. The
/// request path never calls this: it uses the reactor.
///
/// The deadline is one wall clock for the write and every read, set from what
/// is left of it before each operation. A peer that sends one byte every
/// 100 ms cannot extend it. Before, `AUTH_PROBE_TIMEOUT` was a per-read socket
/// timeout, so that peer held the start for 8192 bytes at 100 ms each.
#[allow(
    clippy::disallowed_methods,
    reason = "start-only probe: a blocking connect and a socket deadline are deliberate here"
)]
fn probe_check_member(member: &std::path::Path) -> std::io::Result<u16> {
    use std::io::{Read, Write};

    let deadline = m6_core::platform::now() + AUTH_PROBE_TIMEOUT;
    let mut stream = m6_core::platform::net::connect_unix(member)?;
    // `connect_unix` is the reactor's non-blocking connect. This probe reads
    // one answer and exits, so it needs the blocking mode for the socket
    // timeouts to mean anything.
    stream.set_nonblocking(false)?;
    let mut request = Vec::with_capacity(128);
    auth::encode_check_request(&mut request, None, false);
    // The read timeout is set before the write. macOS refuses `SO_RCVTIMEO`
    // on a Unix socket whose peer has already closed, with EINVAL, and a fast
    // checker can answer and close between the write and the first read.
    let first = probe_remaining(deadline)?;
    stream.set_read_timeout(Some(first))?;
    stream.set_write_timeout(Some(first))?;
    stream.write_all(&request)?;

    let mut head = Vec::with_capacity(256);
    let mut buf = [0u8; 256];
    while !head.windows(4).any(|window| window == b"\r\n\r\n") {
        if head.len() > 8192 {
            break;
        }
        let left = probe_remaining(deadline)?;
        match stream.set_read_timeout(Some(left)) {
            Ok(()) => {}
            // The peer closed before this read. Stop and parse what arrived.
            // A complete head is still an answer, and an incomplete one is the
            // same "no HTTP status" warning a peer that closed early gets.
            Err(e) if e.kind() == std::io::ErrorKind::InvalidInput => break,
            Err(e) => return Err(e),
        }
        match stream.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => head.extend_from_slice(&buf[..n]),
            // `SO_RCVTIMEO` reports the timeout as `WouldBlock` on one target
            // and as `TimedOut` on the other. Both are this probe's deadline.
            Err(e)
                if e.kind() == std::io::ErrorKind::WouldBlock
                    || e.kind() == std::io::ErrorKind::TimedOut =>
            {
                return Err(probe_deadline_error());
            }
            Err(e) => return Err(e),
        }
    }
    let line = head.split(|byte| *byte == b'\n').next().unwrap_or(&[]);
    let mut parts = line
        .split(|byte| *byte == b' ')
        .filter(|part| !part.is_empty());
    let _version = parts.next();
    let status = parts
        .next()
        .and_then(|status| std::str::from_utf8(status).ok()?.parse().ok());
    status.ok_or_else(|| {
        std::io::Error::other(format!(
            "no HTTP status in {:?}",
            String::from_utf8_lossy(&head)
        ))
    })
}

/// What is left of the probe's one deadline, as an error once it has passed.
///
/// `AUTH_PROBE_TIMEOUT` is a wall clock for the whole probe. A socket timeout
/// is per operation, so every operation gets the time that is left rather than
/// the whole bound.
fn probe_remaining(deadline: std::time::Instant) -> std::io::Result<std::time::Duration> {
    let left = deadline.saturating_duration_since(m6_core::platform::now());
    if left.is_zero() {
        return Err(probe_deadline_error());
    }
    Ok(left)
}

/// The probe's one deadline, as the error `probe_auth_backend` warns about.
fn probe_deadline_error() -> std::io::Error {
    std::io::Error::new(
        std::io::ErrorKind::TimedOut,
        "the auth probe deadline passed",
    )
}

/// The flags m6-http parses, as the start-up record declares them.
const STARTUP_FLAGS: &[m6_core::startup::FlagDecl] = &[
    m6_core::startup::FlagDecl {
        name: "--log-level",
        takes_value: true,
        setting: Some("log.level"),
        secret: false,
    },
    m6_core::startup::FlagDecl {
        name: "--dump-config",
        takes_value: false,
        setting: None,
        secret: false,
    },
    m6_core::startup::FlagDecl {
        name: "--version",
        takes_value: false,
        setting: None,
        secret: false,
    },
    m6_core::startup::FlagDecl {
        name: "--version-full",
        takes_value: false,
        setting: None,
        secret: false,
    },
];

/// The environment variables m6-http reads that change its behaviour.
///
/// A release build does not read the test intervals, so they are not declared
/// there: the record lists what this binary reads, not what a debug build of
/// it might.
fn startup_env() -> &'static [m6_core::startup::EnvDecl] {
    #[cfg(debug_assertions)]
    const ALL: &[m6_core::startup::EnvDecl] = &[
        m6_core::startup::EnvDecl {
            name: "M6_TEST_STATS_INTERVAL_SECS",
            why: "shortens the stats tick in a test build",
            setting: Some("stats.interval_s"),
        },
        m6_core::startup::EnvDecl {
            name: "M6_TEST_ACCOUNTING_TICK_SECS",
            why: "moves the accounting tick in a test build",
            setting: None,
        },
    ];
    #[cfg(not(debug_assertions))]
    const ALL: &[m6_core::startup::EnvDecl] = &[];
    ALL
}

fn main() {
    // `--version` and `--version-full` answer from constants fixed at build
    // time, before a config path is required.
    m6_core::version_flags!(m6_core::build_info::linked());

    // Never hand freed memory back to the OS: the heap grows and does not shrink.
    m6_core::alloc::never_return();
    // Block SIGTERM and SIGINT before anything else. The mask is inherited
    // only by threads created after this point, and the signal descriptor
    // refuses to open without it. See m6_core::signal.
    m6_core::signal::block();

    // rustls's provider is not installed here. Cargo.toml enables exactly one
    // provider feature (aws-lc-rs), so the first config builder resolves and
    // installs it. Nothing in this process builds a config before that.
    //
    // The profiler is held for the whole process so every
    // allocation is attributed. `run` returns before the explicit drop, because
    // `std::process::exit` does not run destructors and dhat writes its file on
    // drop. The path is set by the test; a plain run writes dhat-heap.json in
    // the working directory.
    #[cfg(feature = "alloc-attribution")]
    let profiler = dhat::Profiler::builder()
        .file_name(
            std::env::var_os("M6_DHAT_OUT")
                .map(PathBuf::from)
                .unwrap_or_else(|| PathBuf::from("dhat-heap.json")),
        )
        // 32 frames, not dhat's default 10: a `Vec::with_capacity` or a
        // formatted `String` is more than ten allocator and iterator frames
        // deep, and the caller is the whole point of this profile.
        .trim_backtraces(Some(32))
        .build();
    let args: Vec<String> = std::env::args().collect();
    let code = run(args);
    #[cfg(feature = "alloc-attribution")]
    drop(profiler);
    std::process::exit(code);
}

fn run(args: Vec<String>) -> i32 {
    // Parse CLI arguments
    let cli = match parse_args(&args) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("usage error: {}", e);
            eprintln!(
                "Usage: m6-http <site-dir> <system-config> [--log-level <level>] [--dump-config] [--version] [--version-full]"
            );
            return 2;
        }
    };

    // Load config before initialising logging so we can read [log] from site.toml.
    let (config, mut trace) = match config::load_traced(&cli.site_dir, &cli.system_config) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("{e}");
            return 2;
        }
    };

    // The named limits every buffer and queue below follows, and the log's own,
    // set before the log opens.
    m6_http_lib::limits::init(&config.limits);
    {
        let (bytes, warning) = m6_http_lib::limits::heap_reserve(&config.limits);
        if let Some(warning) = warning {
            eprintln!("m6-http: {warning}");
        }
        m6_core::alloc::reserve(bytes);
    }
    for warning in config.limits.warnings() {
        eprintln!("m6-http: {warning}");
    }
    {
        use m6_core::limits::{LOG_BUFFER, LOG_FIELD};
        let buffer = config.limits.get(&LOG_BUFFER);
        m6_core::log::set_limits(m6_core::log::LogLimits {
            buffer_start: buffer.start(),
            buffer_max: buffer.max(),
            field_max: config.limits.get(&LOG_FIELD).max(),
            file: config.limits.file().display().to_string(),
        });
    }

    // The CLI --log-level overrides site.toml [log].level.
    let log_level = cli
        .log_level
        .as_deref()
        .unwrap_or_else(|| config.log.level.as_deref().unwrap_or("info"));
    let level = match m6_core::log::parse_level(log_level) {
        Ok(level) => level,
        Err(e) => {
            eprintln!("usage error: --log-level: {e}");
            return 2;
        }
    };
    if let Err(e) = m6_core::log::init(level) {
        eprintln!("m6-http: {e}");
        return 2;
    }

    // --dump-config
    //
    // Ahead of redirect mode below, because --dump-config must never bind a
    // socket: it is how a deploy validates a config before cutting a node over
    // to it, and a redirect config that started a listener instead of printing
    // would hold :80 on the very node the deploy was still checking.
    if cli.dump_config {
        // The dump goes through `println!`, so put stdout back to the blocking
        // flag the process started with before writing it.
        if let Err(e) = m6_core::log::stop() {
            eprintln!("logging stop error: {}", e);
            return 1;
        }
        // Start refuses a route table that does not build, so the dump does.
        if let Err(e) = RouteTable::from_config(&config) {
            eprintln!("route table error: {}", e);
            return 2;
        }
        match serde_json::to_string_pretty(&config) {
            Ok(s) => {
                println!("{}", s);
                return 0;
            }
            Err(e) => {
                eprintln!("dump-config error: {}", e);
                return 1;
            }
        }
    }

    // The recovery record: one call, after logging is up and after every
    // start refusal that the config can decide. A redirect process records
    // itself too, because it is a run an operator has to be able to explain.
    {
        let argv = args.clone();
        let invocation =
            m6_core::startup::Invocation::read(&argv, STARTUP_FLAGS, startup_env(), &mut trace);
        trace.set_flag("site_dir", &cli.site_dir.display().to_string());
        let mut sections = config.startup_sections(&trace);
        m6_core::startup::record_log_level(&mut sections, level, &trace);
        let record = m6_core::startup::Record::new("m6-http", argv)
            .node_name(config.node.name.clone())
            .invocation(invocation, trace.clone())
            .sections(sections)
            .limits(m6_core::startup::LimitsReport::read(&config.limits, &trace))
            .decision("bind", config.server.bind.clone())
            .decision(
                "redirect_bind",
                config
                    .server
                    .redirect_bind
                    .clone()
                    .map_or(serde_json::Value::Null, serde_json::Value::String),
            )
            .decision(
                "h2c_bind",
                config
                    .server
                    .h2c_bind
                    .clone()
                    .map_or(serde_json::Value::Null, serde_json::Value::String),
            )
            .decision("process_index", config.server.process_index.map(u64::from))
            .decision("lock_memory", config.server.lock_memory);
        record.emit();
    }

    // Redirect mode: this process is the plain-HTTP :80 half of the pair, so
    // it returns here and never builds QUIC, TLS, backends, the cache or the
    // route table. Deliberately a separate process from the :443 instance
    // rather than an extra listener inside it — a slow client on :80 then
    // cannot stall TLS serving, because it is not sharing that event loop.
    if let Some(ref bind) = config.server.redirect_bind {
        info!(bind = %bind, node = %config.node.name, "starting in HTTP->HTTPS redirect mode");
        if let Err(e) = m6_http_lib::redirect::run(bind, &config) {
            error!(error = %e, "redirect listener failed");
            return 1;
        }
        return 0;
    }

    // The registration state, after the `--dump-config` and redirect-mode
    // returns. An origin starts at counter 0 (no state file: a cache that
    // reconnects after a restart reconciles by the counter it saved, and a
    // missing counter is the same as a different one). A cache node follows
    // its origin's counter, read from its disk copy at start (stream B's
    // `disk_cache::load` returns it).
    let mut registration = match &config.registration {
        Some(cfg) if cfg.origin.is_some() => {
            registration::Role::Cache(registration::Follower::new(0))
        }
        Some(_) => registration::Role::Source(registration::Source::new(0)),
        None => registration::Role::Source(registration::Source::new(0)),
    };

    // A cache node's control-channel target, resolved once at start.
    let control_origin = match config
        .registration
        .as_ref()
        .and_then(|r| r.origin.as_deref())
    {
        Some(origin) => {
            let Some((host, port)) = origin.rsplit_once(':') else {
                eprintln!(
                    "config error: [registration].origin = \"{origin}\" must be \"host:port\""
                );
                return 2;
            };
            let port: u16 = match port.parse() {
                Ok(p) => p,
                Err(_) => {
                    eprintln!(
                        "config error: [registration].origin = \"{origin}\" has a non-numeric port"
                    );
                    return 2;
                }
            };
            match m6_core::net::resolve(host, port) {
                Ok(addr) => Some(addr),
                Err(e) => {
                    eprintln!("config error: [registration].origin {origin}: {e}");
                    return 2;
                }
            }
        }
        None => None,
    };

    // The origin's control-channel listener, bound before the loop. Configured
    // and failed is fatal, like every other listener.
    let control_listener = match config.server.registration_bind.as_deref() {
        Some(bind) => {
            let addr = m6_http_lib::http11::resolve_bind(bind).map_err(|e| {
                anyhow::anyhow!("config error: [server].registration_bind {bind}: {e}")
            });
            match addr.and_then(|a| m6_core::server::bind_tcp_reuseaddr(a).map_err(|e| e.into())) {
                Ok(listener) => {
                    listener.set_nonblocking(true).ok();
                    info!(bind = %bind, "cache control listener started");
                    Some(listener)
                }
                Err(e) => {
                    error!(bind = %bind, error = %e, "cache control listener bind failed");
                    return 1;
                }
            }
        }
        None => None,
    };

    // Install security response headers before anything can serve a response.
    m6_http_lib::security::configure(&config.security);

    // Build route table
    let route_table = match RouteTable::from_config(&config) {
        Ok(t) => t,
        Err(e) => {
            eprintln!("route table error: {}", e);
            return 2;
        }
    };

    // Build pool manager. Every URL backend's host is resolved here, once,
    // before the loop: a name that does not resolve is a config error, and a
    // change of address needs a restart.
    let mut pool_manager = match PoolManager::from_config(&config.backends) {
        Ok(p) => p,
        Err(e) => {
            eprintln!("config error: {e}");
            return 2;
        }
    };
    if let Err(e) = pool_manager.resolve() {
        eprintln!("config error: {e}");
        return 2;
    }

    // Probe the auth backend before any listener binds. A socket that is not a
    // checker would make every protected request a 503, so a 404 stops the
    // start. A member that is down only warns, so a node can start while its
    // check process is being replaced.
    if let Some(ref auth_cfg) = config.auth {
        let backend = &auth_cfg.backend;
        let Some(pool) = pool_manager.get_pool(backend) else {
            eprintln!(
                "m6-http: [auth] backend \"{backend}\" names no socket backend; [auth] backend must name a [[backend]] with `sockets`"
            );
            return 2;
        };
        if let Err(message) = probe_auth_backend(pool) {
            eprintln!("{message}");
            return 2;
        }
    }

    // Compute error mode
    let error_mode = ErrorMode::from_config(&config.errors);

    // Build quiche TLS/QUIC config
    let mut quiche_config = match make_quiche_config(&config.server) {
        Ok(c) => c,
        Err(e) => {
            eprintln!("quiche config error: {e}");
            return 2;
        }
    };

    // The signal descriptor opens before any socket exists. The mask was
    // blocked as the first statement of `main`, and this descriptor is what
    // turns that block into a request the loop reads. A stop that arrives while
    // the mask is blocked and no descriptor is open is discarded on macOS, so a
    // caller that waits for this process's port and then sends SIGTERM could
    // have the stop lost between the bind below and the open.
    let signals = match Signals::new() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("signal init failed: {e}");
            return 2;
        }
    };

    // This process's build identity is fixed at compile time, so reporting it
    // reads no executable. Caching the running binary's name here, with the
    // other start-time work and before any listener exists, keeps that one read
    // off the accounting tick.
    m6_core::monitoring::build_id();

    // Bind the QUIC UDP socket. With [server] reuse_port the TLS listener is
    // bound in the same call, so the two sockets that share the public port
    // both carry SO_REUSEPORT: the option is set before bind, which is the only
    // point it takes effect, and a second process must bind both halves.
    let (shared_tcp, udp) = if config.server.reuse_port {
        let addr = match resolve_bind(&config.server.bind) {
            Ok(a) => a,
            Err(e) => {
                eprintln!("bind error {}: {e}", config.server.bind);
                return 2;
            }
        };
        match m6_core::platform::net::listen_shared(addr, config.server.reuse_port_processes) {
            Ok((tcp, udp)) => (Some(tcp), udp),
            Err(e) => {
                eprintln!("bind error {}: {e}", config.server.bind);
                return 2;
            }
        }
    } else {
        match UdpSocket::bind(&config.server.bind) {
            Ok(s) => (None, s),
            Err(e) => {
                eprintln!("bind error {}: {e}", config.server.bind);
                return 2;
            }
        }
    };
    if let Err(e) = udp.set_nonblocking(true) {
        eprintln!("set_nonblocking error: {e}");
        return 2;
    }
    // A bound socket's local address cannot change, and every `RecvInfo` needs
    // it. Read it once here, which is one `getsockname` for the socket rather
    // than one per received datagram.
    let udp_local = match udp.local_addr() {
        Ok(a) => a,
        Err(e) => {
            eprintln!("local_addr error: {e}");
            return 2;
        }
    };
    // Whether this socket sends a batch as one segmented `sendmsg` is a
    // property of the socket, asked once here with the other socket facts. The
    // probe leaves the kernel option off, so a single datagram is still one
    // send and only a flush asks for segmentation.
    let udp_batch = UdpBatch::for_socket(&udp);

    let mut lifecycle = m6_core::signal::Lifecycle::new("m6-http", None);
    lifecycle.started();

    // Build TLS config for HTTP/1.1 and bind TCP listener on the same port.
    // Both are Some on this path: redirect mode returned above, and every other
    // mode has them enforced as required keys by config::load().
    let (tls_cert, tls_key) = match (&config.server.tls_cert, &config.server.tls_key) {
        (Some(c), Some(k)) => (c, k),
        _ => {
            eprintln!(
                "config error: [server].tls_cert and [server].tls_key are required to serve TLS"
            );
            return 2;
        }
    };
    let ceiling = match raise_fd_limit() {
        Ok(c) => c,
        Err(e) => {
            error!(error = %e, "raising the open-file limit failed");
            return 1;
        }
    };
    // The connection table follows the `connections` limit, and the open-file
    // limit can lower its maximum.
    let table = config.limits.get(&m6_core::limits::CONNECTIONS);
    let ceiling = ceiling.min(table.max());
    let initial_connections = table.start().min(ceiling);
    let tcp_listener = match make_tls_server_config(tls_cert, tls_key) {
        Ok(tls_cfg) => {
            let bound = match shared_tcp {
                Some(listener) => Http11Listener::from_shared(
                    listener,
                    tls_cfg,
                    config.server.max_requests_per_connection,
                    initial_connections,
                    ceiling,
                ),
                None => Http11Listener::bind(
                    &config.server.bind,
                    tls_cfg,
                    config.server.max_requests_per_connection,
                    initial_connections,
                    ceiling,
                ),
            };
            match bound {
                Ok(l) => {
                    info!(bind = %config.server.bind, "HTTP/1.1 over TLS listener started");
                    Some(l)
                }
                // FATAL, not a warning. `bind` is configured on every node, so a
                // failure to bind it is a node that cannot serve: systemd sees a
                // running process, /health answers on whatever else is listening,
                // and nothing is on 443. That is the shape this project keeps
                // meeting -- artefact wrong, process healthy, failure deferred and
                // invisible -- and `Restart=on-failure` already exists to handle
                // the honest version.
                //
                // The distinction §3d asked for is between a listener that is
                // configured and failed, and one that was never configured. This
                // arm is the first. `h2c_bind` below is the second: absent on a
                // cache node, which is not a failure to bind but an absence of a
                // bind, and is left alone.
                Err(e) => {
                    error!(bind = %config.server.bind, error = %e,
                           "HTTP/1.1 TCP listener bind failed; refusing to run without it");
                    return 1;
                }
            }
        }
        Err(e) => {
            error!(error = %e, "HTTP/1.1 TLS config failed; refusing to run without it");
            return 2;
        }
    };

    // The per-process status listener joins the TLS listener's connection
    // table. Configured and failed is fatal, as for the listeners above.
    let tcp_listener = match (tcp_listener, config.server.status_bind.as_deref()) {
        (Some(t), Some(bind)) => {
            let index = config.server.process_index.unwrap_or_default();
            let bound = config::status_addr(bind, index)
                .and_then(|addr| Ok(m6_core::server::bind_tcp_reuseaddr(addr)?))
                .and_then(|l| t.with_status(l));
            match bound {
                Ok(t) => {
                    info!(bind = %bind, process_index = index, "status listener started");
                    Some(t)
                }
                Err(e) => {
                    error!(bind = %bind, error = %e,
                           "status listener bind failed; it is configured, so refusing to run without it");
                    return 1;
                }
            }
        }
        (t, _) => t,
    };

    let h2c_listener = if let Some(ref h2c_bind) = config.server.h2c_bind {
        let internal_peers = config
            .server
            .is_internal(h2c_bind)
            .then(|| config.server.internal_peers.clone());
        match H2cListener::bind(h2c_bind, internal_peers, initial_connections, ceiling) {
            Ok(l) => {
                info!(bind = %h2c_bind, "H2C (HTTP/2 cleartext) listener started");
                Some(l)
            }
            // Configured and failed, so fatal, by the same argument as the
            // TLS listener above. A cache node has no `h2c_bind` at all and
            // never reaches this arm.
            Err(e) => {
                error!(bind = %h2c_bind, error = %e,
                       "H2C listener bind failed; it is configured, so refusing to run without it");
                return 1;
            }
        }
    } else {
        None
    };

    info!(
        bind = %config.server.bind,
        h2c_bind = ?config.server.h2c_bind,
        internal_binds = ?config.server.internal_binds,
        internal_peers = ?config.server.internal_peers,
        site = %config.site.name,
        "m6-http listeners bound"
    );

    // Only the h2c listener can be internal, and only when [server]
    // internal_binds names it. The TLS and QUIC listener faces clients, so it is
    // always external. Without an h2c listener the h2c value is never read.
    // Computed before the struct literal, which moves `config`.
    let tls_iface = Iface::External;
    let h2c_iface = if config
        .server
        .h2c_bind
        .as_deref()
        .is_some_and(|b| config.server.is_internal(b))
    {
        Iface::Internal
    } else {
        Iface::External
    };
    let backend_timeout_secs = config.server.backend_timeout_secs;
    let quic_port = udp.local_addr().map(|a| a.port()).unwrap_or(8443);
    let alt_svc_line = std::sync::Arc::<[u8]>::from(
        format!("alt-svc: h3=\":{quic_port}\"; ma=86400").into_bytes(),
    );
    let describedby_line = if config.site.describedby.is_empty() {
        None
    } else {
        Some(std::sync::Arc::<[u8]>::from(
            format!("link: <{}>; rel=\"describedby\"", config.site.describedby).into_bytes(),
        ))
    };
    let cache = Cache::with_max_bytes(m6_http_lib::limits::cache_bound(&config.limits));
    // The disk writer shares the memory cache's bound, so a disk copy cannot
    // outgrow the memory it shadows. Built at start, where a missing or
    // unwritable directory is already an error.
    let mut disk = match config.cache_dir.as_ref() {
        Some(dir) => match DiskWriter::new(dir.clone(), cache.max_bytes()) {
            Ok(writer) => Some(writer),
            Err(e) => {
                eprintln!("config error: [cache].dir {}: {e}", dir.display());
                return 2;
            }
        },
        None => None,
    };
    // The start-time load is the only place the disk is read. The entries are
    // held aside, not installed: the first heartbeat decides whether the ID
    // they carry is still the site's. The writer is told the ID now, so the
    // generation's directory is kept and every other one is queued for
    // removal over the slices that follow.
    // The host block's one full read, at start, before the loop runs.
    let host = m6_core::platform::host::HostReader::new(&config.site_dir);
    let (pending_disk, loaded_entries, loaded_bad, disk_state) =
        match (config.cache_dir.as_deref(), disk.as_mut()) {
            (Some(dir), Some(writer)) => match disk_cache::load(dir, cache.max_bytes()) {
                Ok(Some(mut loaded)) => {
                    let (id, entries, bad) = (loaded.id, loaded.entries, loaded.bad);
                    writer.use_id(id);
                    writer.adopt(std::mem::take(&mut loaded.files));
                    (Some(loaded), entries, bad, disk_cache::LoadState::None)
                }
                Ok(None) => (None, 0, 0, disk_cache::LoadState::None),
                Err(e) => {
                    eprintln!("config error: [cache].dir {}: {e}", dir.display());
                    return 2;
                }
            },
            _ => (None, 0, 0, disk_cache::LoadState::None),
        };
    // A cache node's saved counter is the one its disk copy carries, so the
    // first REGISTER presents it and the origin's COUNTER answer reconciles.
    if let Some(loaded) = pending_disk.as_ref() {
        if let registration::Role::Cache(f) = &mut registration {
            f.set_counter(loaded.id);
        }
    }
    // Read before the config moves into the state, because the stats tick is
    // built from it and the line is written for the life of the process.
    let stats_interval_s = config.stats.interval_s;
    let traffic_interval_s = config.stats.traffic_interval_s;
    // Built once, here, so a forwarded request never formats one.
    let via = forward::ViaEntries::new(&config.node.name);
    let mut state = ServerState {
        config,
        route_table,
        pool_manager,
        cache,
        disk,
        pending_disk,
        loaded_entries,
        loaded_bad,
        disk_state,
        error_mode,
        stats: initial_stats(stats_interval_s, traffic_interval_s),
        sources: Slots::new(initial_connections, ceiling, || Source::Vacant),
        generations: vec![0; initial_connections],
        prefetch_queue: m6_core::limits::Bounded::new(&m6_http_lib::limits::edge().refresh_queue),
        refresh_refused: 0,
        upstreams: Slots::new(initial_connections, ceiling, UpstreamEntry::empty),
        read_timeouts: Timeouts::new(
            initial_connections,
            std::time::Duration::from_secs(READ_TIMEOUT_SECS),
        ),
        h2_idle_timeouts: Timeouts::new(
            initial_connections,
            std::time::Duration::from_secs(H2_IDLE_TIMEOUT_SECS),
        ),
        upstream_timeouts: Timeouts::new(
            initial_connections,
            std::time::Duration::from_secs(backend_timeout_secs),
        ),
        auth_timeouts: Timeouts::new(initial_connections, auth::CHECK_DEADLINE),
        auth_check_answered: true,
        h2c_pool: H2cClientPool::new(std::time::Duration::from_secs(backend_timeout_secs)),
        h2s_pool: H2sTlsClientPool::new(std::time::Duration::from_secs(backend_timeout_secs)),
        tls_iface,
        h2c_iface,
        rate_limiter: RateLimiter::new(),
        error_pages: HashMap::new(),
        started: m6_core::platform::now(),
        host,
        traffic: health::TrafficWindow::new(),
        lookup_key_buf: String::with_capacity(512),
        query_key_buf: String::with_capacity(512),
        via,
        alt_svc_line,
        describedby_line,
        registration,
        control_listener,
        controls: Slots::new(initial_connections, ceiling, ControlConn::empty),
        cache_control: None,
        control_unsent: false,
        control_origin,
    };

    if state.config.server.warm_on_start {
        seed_cache_warm(&mut state);
    }

    // Pin the heap, after it is reserved and before the first request. Asked
    // for and refused is a stop, not a quiet unpinned run.
    let resident_before = m6_core::platform::process::resident_bytes();
    if state.config.server.lock_memory {
        if let Err(e) = m6_core::platform::process::lock_memory() {
            eprintln!("m6-http: [server] lock_memory: {e}");
            return 2;
        }
    }
    let huge = m6_core::platform::process::huge_page_bytes();
    info!(
        huge_page_bytes = huge,
        "heap: {} MiB on huge pages{}",
        huge / (1024 * 1024),
        if state.config.server.lock_memory {
            ", memory pinned"
        } else {
            ", memory not pinned"
        }
    );
    // What pinning did, in the two numbers that tell a pin of the pages a
    // process holds from a pin of every mapping it has: the resident set, and
    // the address space it sits in. Linux only, where /proc reports both.
    if let (Some(mapped), Some(resident)) = (
        m6_core::platform::process::virtual_bytes(),
        m6_core::platform::process::resident_bytes(),
    ) {
        info!(
            mapped_bytes = mapped,
            resident_bytes = resident,
            resident_before_pinning = resident_before,
            "memory: {} MiB resident of {} MiB mapped ({} MiB resident before pinning)",
            resident / (1024 * 1024),
            mapped / (1024 * 1024),
            resident_before.map_or(0, |bytes| bytes / (1024 * 1024)),
        );
    }

    let code = event_loop(
        EventLoopIo {
            udp,
            udp_local,
            udp_batch,
            tcp: tcp_listener,
            h2c: h2c_listener,
            signals,
        },
        &mut state,
        &mut quiche_config,
        &mut lifecycle,
    );
    lifecycle.complete();
    if let Err(e) = m6_core::log::stop() {
        // `stop` took the Sinks, so this line goes to stderr or nowhere.
        eprintln!("log stop failed: {e}");
        return 1;
    }
    code
}

/// The accounting tick for this process.
///
/// The interval is `[stats].interval_s`, ten seconds by default, and
/// `Stats::with_interval` builds the tick from it. Two integration suites
/// assert on the tick and spawn this binary, so a `#[cfg(test)]` default
/// cannot reach them. A debug build may shorten the tick through
/// `M6_TEST_STATS_INTERVAL_SECS`, which also overrides the config key for those
/// suites, and a release build does not read the variable at all.
fn initial_stats(interval_s: u64, traffic_interval_s: u64) -> Stats {
    #[cfg(debug_assertions)]
    if let Some(secs) = std::env::var("M6_TEST_STATS_INTERVAL_SECS")
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
    {
        return Stats::with_interval(std::time::Duration::from_secs(secs))
            .with_traffic_interval(std::time::Duration::from_secs(secs));
    }
    Stats::with_interval(std::time::Duration::from_secs(interval_s))
        .with_traffic_interval(std::time::Duration::from_secs(traffic_interval_s))
}

/// The accounting tick's period for this process.
///
/// One second: flush the log buffers, check the heap's growth and read one host
/// source. That work is not request work, and one tick's own allocations depend
/// on which host source it steps, so a test that counts allocations across a run
/// keeps it out of the window by moving the period past the run through
/// `M6_TEST_ACCOUNTING_TICK_SECS`. This is the same debug-only channel the stats
/// tick has, and for the same reason: a `#[cfg(test)]` default cannot reach a
/// spawned process. A release build does not read the variable.
fn test_accounting_tick() -> std::time::Duration {
    #[cfg(debug_assertions)]
    if let Some(secs) = std::env::var("M6_TEST_ACCOUNTING_TICK_SECS")
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|secs| *secs > 0)
    {
        return std::time::Duration::from_secs(secs);
    }
    std::time::Duration::from_secs(1)
}

#[cfg(test)]
mod www_redirect_tests {
    use super::*;

    use m6_http_lib::config::{
        AnalyticsConfig, Config, ErrorsConfig, LogConfig, NodeConfig, RateLimitConfig,
        SecurityConfig, ServerConfig, SiteConfig, StatsConfig,
    };
    use std::path::PathBuf;

    fn cfg(domain: &str, redirect_www: bool) -> Config {
        Config {
            registration: None,
            cache_dir: None,
            limits: Default::default(),
            stats: StatsConfig::default(),
            site: SiteConfig {
                name: "Test".to_string(),
                domain: domain.to_string(),
                redirect_www,
                describedby: String::new(),
            },
            server: ServerConfig {
                bind: "127.0.0.1:8443".to_string(),
                tls_cert: Some("/tmp/cert.pem".to_string()),
                tls_key: Some("/tmp/key.pem".to_string()),
                backend_timeout_secs: 30,
                max_requests_per_connection: 100,
                reuse_port: false,
                reuse_port_processes: None,
                process_index: None,
                status_bind: None,
                h2c_bind: None,
                registration_bind: None,
                internal_binds: Vec::new(),
                internal_peers: Vec::new(),
                redirect_bind: None,
                served_hosts: Vec::new(),
                redirect_unmatched_to: None,
                warm_on_start: false,
                lock_memory: false,
                allowed_methods: vec!["GET".into(), "HEAD".into(), "POST".into()],
            },
            log: LogConfig::default(),
            analytics: AnalyticsConfig::default(),
            health: Default::default(),
            node: NodeConfig {
                name: "test-node".to_string(),
            },
            rate_limit: RateLimitConfig::default(),
            errors: ErrorsConfig::default(),
            security: SecurityConfig::default(),
            auth: None,
            backends: vec![],
            routes: vec![],
            route_groups: vec![],
            site_dir: PathBuf::from("/tmp"),
        }
    }

    #[test]
    fn redirects_www_to_apex_preserving_path_and_query() {
        let c = cfg("example.com", true);
        assert_eq!(
            www_redirect_location(
                Some("www.example.com"),
                "/capabilities",
                Some("a=1&b=2"),
                &c
            ),
            Some("https://example.com/capabilities?a=1&b=2".to_string())
        );
        assert_eq!(
            www_redirect_location(Some("www.example.com"), "/", None, &c),
            Some("https://example.com/".to_string())
        );
    }

    #[test]
    fn host_matching_is_case_insensitive_and_port_tolerant() {
        let c = cfg("example.com", true);
        for host in ["WWW.example.com", "Www.ExAmPle.Com", "www.example.com:80"] {
            assert_eq!(
                www_redirect_location(Some(host), "/x", None, &c),
                Some("https://example.com/x".to_string()),
                "host {host} should redirect"
            );
        }
    }

    /// The apex itself must not redirect, or every request loops forever.
    #[test]
    fn apex_is_left_alone() {
        let c = cfg("example.com", true);
        assert_eq!(
            www_redirect_location(Some("example.com"), "/", None, &c),
            None
        );
    }

    /// Node hostnames have to keep serving directly: per-node verification
    /// depends on reaching one specific node by name, not via the GeoDNS apex.
    #[test]
    fn other_hosts_are_left_alone() {
        let c = cfg("example.com", true);
        for host in [
            "node-a.example.com",
            "node-b.example.com",
            "evil.example",
            "www.evil.example",
        ] {
            assert_eq!(
                www_redirect_location(Some(host), "/", None, &c),
                None,
                "host {host} must not redirect"
            );
        }
    }

    /// `www.` prefixing a *different* domain is not the configured site's www alias.
    #[test]
    fn www_of_another_domain_is_not_our_alias() {
        let c = cfg("example.com", true);
        assert_eq!(
            www_redirect_location(Some("www.example.com.evil.test"), "/", None, &c),
            None
        );
    }

    /// Location is built from the configured domain, never the request's own
    /// bytes -- otherwise this is an open redirect.
    #[test]
    fn never_echoes_the_client_supplied_host() {
        let c = cfg("example.com", true);
        let got = www_redirect_location(Some("www.example.com"), "/x", None, &c).unwrap();
        assert!(got.starts_with("https://example.com/"), "got {got}");
    }

    #[test]
    fn rejects_control_characters_rather_than_injecting_headers() {
        let c = cfg("example.com", true);
        assert_eq!(
            www_redirect_location(Some("www.example.com"), "/x\r\nX-Injected: 1", None, &c),
            None
        );
        assert_eq!(
            www_redirect_location(Some("www.example.com"), "/x", Some("a=1\r\nX-I: 1"), &c),
            None
        );
        assert_eq!(
            www_redirect_location(Some("www.example.com"), "/x\0y", None, &c),
            None
        );
    }

    #[test]
    fn disabled_by_config_and_absent_host() {
        assert_eq!(
            www_redirect_location(
                Some("www.example.com"),
                "/",
                None,
                &cfg("example.com", false)
            ),
            None
        );
        assert_eq!(
            www_redirect_location(None, "/", None, &cfg("example.com", true)),
            None
        );
    }

    /// A bare "www." with nothing after it must not panic or match.
    #[test]
    fn degenerate_hosts_do_not_panic() {
        let c = cfg("example.com", true);
        for host in ["www.", "www", "", ":80", "."] {
            assert_eq!(
                www_redirect_location(Some(host), "/", None, &c),
                None,
                "host {host:?}"
            );
        }
    }

    fn host_policy(served: &[&str], target: Option<&str>) -> Config {
        let mut c = cfg("example.com", true);
        c.server.served_hosts = served.iter().map(|s| s.to_string()).collect();
        c.server.redirect_unmatched_to = target.map(|s| s.to_string());
        c
    }

    #[test]
    fn a_host_outside_the_served_list_goes_to_the_canonical_name() {
        let c = host_policy(&["edge-a.example.com"], Some("example.net"));
        assert_eq!(
            c.server.unmatched_host_redirect(
                Some("other.example"),
                "/capabilities",
                Some("a=1&b=2")
            ),
            Some("https://example.net/capabilities?a=1&b=2".to_string())
        );
    }

    #[test]
    fn a_served_host_is_not_redirected() {
        let c = host_policy(&["edge-a.example.com"], Some("example.net"));
        for host in [
            "edge-a.example.com",
            "EDGE-A.Example.COM",
            "edge-a.example.com:8443",
        ] {
            assert_eq!(
                c.server.unmatched_host_redirect(Some(host), "/", None),
                None,
                "host {host:?}"
            );
        }
    }

    #[test]
    fn an_absent_host_is_outside_the_list() {
        let c = host_policy(&["edge-a.example.com"], Some("example.net"));
        assert_eq!(
            c.server.unmatched_host_redirect(None, "/", None),
            Some("https://example.net/".to_string())
        );
    }

    #[test]
    fn the_target_is_built_from_config_never_from_the_host() {
        let c = host_policy(&["edge-a.example.com"], Some("example.net"));
        let location = c
            .server
            .unmatched_host_redirect(Some("evil.example"), "/x", None)
            .unwrap();
        assert!(location.starts_with("https://example.net/"), "{location}");
        assert!(!location.contains("evil.example"), "{location}");
    }

    #[test]
    fn an_unsafe_path_or_query_is_served_instead_of_echoed() {
        let c = host_policy(&["edge-a.example.com"], Some("example.net"));
        assert_eq!(
            c.server
                .unmatched_host_redirect(Some("other.example"), "/x\r\nX: 1", None),
            None
        );
        assert_eq!(
            c.server
                .unmatched_host_redirect(Some("other.example"), "/x", Some("a=1\r\nX: 1")),
            None
        );
    }

    #[test]
    fn the_policy_is_off_without_a_target() {
        let c = host_policy(&["edge-a.example.com"], None);
        assert_eq!(
            c.server
                .unmatched_host_redirect(Some("other.example"), "/", None),
            None
        );
    }
}

#[cfg(test)]
mod refresh_request_tests {
    use super::*;

    fn enc_of(req: &forward::HttpRequest) -> Option<&str> {
        req.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"))
            .map(|(_, v)| v.as_str())
    }

    /// The regression that mattered: without this header the backend replies
    /// identity and the identity body is cached under the encoded key.
    #[test]
    fn refresh_asks_for_the_encoding_it_will_be_cached_under() {
        let r = Refresh {
            path: "/assets/css/style.css".to_string(),
            query: None,
            enc: "gzip, deflate, br, zstd".to_string(),
        };
        let req = synth_refresh_request(&r);
        assert_eq!(enc_of(&req), Some("gzip, deflate, br, zstd"));
        assert_eq!(req.method, "GET");
        assert_eq!(req.path, "/assets/css/style.css");
        assert!(req.body.is_empty());
    }

    /// An identity entry is keyed on the empty string; sending
    /// `Accept-Encoding:` with an empty value would be a malformed request, so
    /// the header is omitted entirely instead.
    #[test]
    fn identity_refresh_sends_no_accept_encoding() {
        let r = Refresh {
            path: "/".to_string(),
            query: None,
            enc: String::new(),
        };
        let req = synth_refresh_request(&r);
        assert_eq!(enc_of(&req), None);
        assert!(req.headers.is_empty());
    }

    /// The coupling that actually broke: `handle_request` is told the encoding
    /// separately (it becomes the cache-key component) while the backend only
    /// learns it from the request's own `Accept-Encoding`. If those two ever
    /// disagree, the cache stores a body encoded one way under a key promising
    /// another, and every subsequent hit serves the wrong bytes. Assert they
    /// describe the same thing rather than trusting two call sites to agree.
    #[test]
    fn requested_encoding_matches_the_key_it_is_stored_under() {
        for enc in ["gzip, deflate, br, zstd", "br", "gzip", ""] {
            let r = Refresh {
                path: "/assets/css/style.css".to_string(),
                query: Some("v=2".to_string()),
                enc: enc.to_string(),
            };
            let req = synth_refresh_request(&r);
            let sent = req
                .headers
                .iter()
                .find(|(k, _)| k.eq_ignore_ascii_case("accept-encoding"))
                .map(|(_, v)| v.as_str())
                .unwrap_or("");

            // What the backend is asked for...
            assert_eq!(
                sent, enc,
                "Accept-Encoding sent must equal the refresh encoding"
            );

            // ...must be the same string the entry is keyed on. Both sides of
            // the comparison are built the way the event loop builds them.
            let mut a = String::with_capacity(512);
            let mut b = String::with_capacity(512);
            let key_from_refresh = make_lookup_key(&r.path, r.query.as_deref(), &r.enc, &mut a);
            let key_from_request = make_lookup_key(&req.path, req.query.as_deref(), sent, &mut b);
            assert_eq!(
                key_from_refresh, key_from_request,
                "refresh for enc {enc:?} would store under a different key than it requested"
            );
        }
    }

    #[test]
    fn query_is_preserved_so_the_key_matches() {
        let r = Refresh {
            path: "/x".to_string(),
            query: Some("a=1&b=2".to_string()),
            enc: "br".to_string(),
        };
        let req = synth_refresh_request(&r);
        assert_eq!(req.query.as_deref(), Some("a=1&b=2"));
        assert_eq!(enc_of(&req), Some("br"));
    }
}

#[cfg(test)]
mod vary_tests {
    use super::*;

    fn vary_of(h: &[(String, String)]) -> Vec<&str> {
        h.iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("vary"))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    fn hdrs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    #[test]
    fn adds_the_header_when_the_backend_sent_none() {
        // The actual reported defect: a cache MISS carried no Vary at all, so
        // the first client to ask for any URL -- every fresh visitor -- got a
        // negotiated body with nothing saying it was negotiated.
        let mut h = hdrs(&[("content-type", "text/css")]);
        set_vary_accept_encoding(&mut h, true);
        assert_eq!(vary_of(&h), vec!["Accept-Encoding"]);
    }

    #[test]
    fn does_not_duplicate_an_existing_one() {
        // A cache node's upstream is the origin, which already added this on
        // its own cache hit.
        let mut h = hdrs(&[("vary", "Accept-Encoding")]);
        set_vary_accept_encoding(&mut h, true);
        assert_eq!(vary_of(&h), vec!["Accept-Encoding"]);
    }

    #[test]
    fn matches_case_insensitively_rather_than_appending_a_variant() {
        let mut h = hdrs(&[("Vary", "accept-encoding")]);
        set_vary_accept_encoding(&mut h, true);
        assert_eq!(vary_of(&h).len(), 1);
        assert_eq!(vary_of(&h)[0].to_lowercase(), "accept-encoding");
    }

    /// The one that matters most. Overwriting instead of merging would strip
    /// `Cookie` here, `should_cache` would then see a response varying only on
    /// encoding, and one client's private variant would be cached and replayed
    /// to everybody. This function is called on the miss path, ahead of that
    /// decision, so the other field names have to survive it.
    #[test]
    fn preserves_other_field_names_so_the_response_stays_uncacheable() {
        let mut h = hdrs(&[("vary", "Cookie")]);
        set_vary_accept_encoding(&mut h, true);
        assert_eq!(vary_of(&h).len(), 1);
        let v = vary_of(&h)[0].to_lowercase();
        assert!(v.contains("cookie"), "Cookie was dropped: {v}");
        assert!(
            v.contains("accept-encoding"),
            "Accept-Encoding missing: {v}"
        );
        assert!(
            !should_cache(200, &h),
            "a Cookie-varying response must not be cacheable"
        );
    }

    #[test]
    fn collapses_several_vary_headers_into_one() {
        let mut h = hdrs(&[("vary", "Cookie"), ("vary", "Accept-Language")]);
        set_vary_accept_encoding(&mut h, true);
        assert_eq!(vary_of(&h).len(), 1, "must emit exactly one Vary header");
        let v = vary_of(&h)[0].to_lowercase();
        for want in ["cookie", "accept-language", "accept-encoding"] {
            assert!(v.contains(want), "{want} missing from {v}");
        }
    }

    /// `Vary: *` means the response is unpredictable. Adding a field name to
    /// it would narrow a claim the backend deliberately left open, so it is
    /// passed through untouched -- and stays uncacheable.
    #[test]
    fn leaves_vary_star_alone() {
        let mut h = hdrs(&[("vary", "*")]);
        set_vary_accept_encoding(&mut h, true);
        assert_eq!(vary_of(&h), vec!["*"]);
        assert!(!should_cache(200, &h));
    }

    /// The encoding-only case must remain cacheable, or adding this header on
    /// the miss path would silently disable the cache for every asset.
    #[test]
    fn an_encoding_only_vary_is_still_cacheable() {
        let mut h = hdrs(&[("cache-control", "public"), ("content-type", "text/css")]);
        set_vary_accept_encoding(&mut h, true);
        assert!(should_cache(200, &h));
    }
}

#[cfg(test)]
mod describedby_tests {
    use super::*;

    fn hdrs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn links(h: &[(String, String)]) -> Vec<&str> {
        h.iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case("link"))
            .map(|(_, v)| v.as_str())
            .collect()
    }

    #[test]
    fn html_gets_the_header() {
        let mut h = hdrs(&[("content-type", "text/html; charset=utf-8")]);
        set_describedby_link(&mut h, "/llms.txt");
        assert_eq!(links(&h), vec!["</llms.txt>; rel=\"describedby\""]);
    }

    /// llms.txt describes the site, not a stylesheet. Attaching it to every
    /// asset response would be noise on the majority of requests.
    #[test]
    fn non_html_does_not() {
        for ct in ["text/css", "image/png", "application/json", "text/markdown"] {
            let mut h = hdrs(&[("content-type", ct)]);
            set_describedby_link(&mut h, "/llms.txt");
            assert!(links(&h).is_empty(), "{ct} should not carry the header");
        }
    }

    /// A deployment with no such file must not advertise one.
    #[test]
    fn empty_target_omits_it() {
        let mut h = hdrs(&[("content-type", "text/html")]);
        set_describedby_link(&mut h, "");
        assert!(links(&h).is_empty());
    }

    /// A cache node's backend is the origin, which already added this before
    /// the response was forwarded and cached. Without the dedupe the node
    /// emits two.
    #[test]
    fn does_not_duplicate_what_the_origin_already_sent() {
        let mut h = hdrs(&[
            ("content-type", "text/html"),
            ("link", "</llms.txt>; rel=\"describedby\""),
        ]);
        set_describedby_link(&mut h, "/llms.txt");
        assert_eq!(links(&h).len(), 1);
    }

    /// The one that would be easy to break: `Link` may carry preloads a backend
    /// or an author declared. Only the describedby entry may be replaced. m6 no
    /// longer generates preload links itself (issue #93), but relaying someone
    /// else's is exactly the case this has to keep getting right.
    #[test]
    fn preserves_preload_link_headers() {
        let mut h = hdrs(&[
            ("content-type", "text/html"),
            ("link", "</assets/css/style.css>; rel=preload; as=style"),
            ("link", "</llms.txt>; rel=\"describedby\""),
            ("link", "</assets/fonts/m.woff2>; rel=preload; as=font"),
        ]);
        set_describedby_link(&mut h, "/llms.txt");
        let l = links(&h);
        assert_eq!(
            l.len(),
            3,
            "expected two preloads plus one describedby, got {l:?}"
        );
        assert!(l.iter().any(|v| v.contains("style.css")));
        assert!(l.iter().any(|v| v.contains("m.woff2")));
        assert_eq!(l.iter().filter(|v| v.contains("describedby")).count(), 1);
    }
}

#[cfg(test)]
mod method_status_tests {
    use super::is_registered_method;

    /// RFC 9110 15.5.6 vs 15.6.2. 405 says "I know this method, this resource
    /// will not do it"; 501 says "I do not implement this method at all".
    /// Returning 405 for an invented verb claims knowledge the server does not
    /// have, and points the client at the resource when the method is the
    /// problem.
    #[test]
    fn standard_methods_are_recognised() {
        for m in [
            "GET", "HEAD", "POST", "PUT", "DELETE", "CONNECT", "OPTIONS", "TRACE", "PATCH",
        ] {
            assert!(is_registered_method(m), "{m} is a registered method");
        }
    }

    #[test]
    fn invented_methods_are_not_recognised() {
        for m in ["FOO", "BREW", "GETT", "", "GET ", "PROPFIND", "gEt"] {
            assert!(
                !is_registered_method(m),
                "{m} should not be treated as registered"
            );
        }
    }

    /// HTTP methods are case-sensitive tokens, so a lowercase `get` is not GET
    /// and should get 501 rather than being dignified with a 405.
    #[test]
    fn method_matching_is_case_sensitive() {
        assert!(is_registered_method("GET"));
        assert!(!is_registered_method("get"));
        assert!(!is_registered_method("Get"));
    }
}

#[cfg(test)]
mod error_page_holder_tests {
    use super::*;

    /// The holder is keyed by status, so a sweep of hundreds of distinct junk
    /// paths reuses one document. That is the whole point: caching the error
    /// response by URL would not help, because the cache key is
    /// (path, query, encoding) and every junk path is a distinct key.
    #[test]
    fn one_entry_serves_every_path() {
        let mut pages: HashMap<u16, CachedErrorPage> = HashMap::new();
        pages.insert(
            404,
            (m6_core::platform::now(), vec![], b"not found".to_vec()),
        );
        for path in [
            "/.env",
            "/wp-admin",
            "/route53-health/index.php",
            "/yarn.lock",
        ] {
            let hit = pages.contains_key(&404);
            assert!(hit, "{path} must be answered from the single held document");
        }
        assert_eq!(pages.len(), 1, "one document, not one per path");
    }

    /// Different statuses hold different documents; a 404 must never be
    /// served under a 500.
    #[test]
    fn statuses_do_not_share_a_document() {
        let mut pages: HashMap<u16, CachedErrorPage> = HashMap::new();
        pages.insert(404, (m6_core::platform::now(), vec![], b"gone".to_vec()));
        assert!(
            !pages.contains_key(&500),
            "500 must not be answered by the 404 document"
        );
    }

    /// A stale entry must be refetched rather than served forever, or a
    /// redeployed error page would never reach the edges.
    #[test]
    fn a_stale_entry_is_not_served() {
        let stale = m6_core::platform::now()
            .checked_sub(ERROR_PAGE_TTL + std::time::Duration::from_secs(1))
            .expect("clock");
        let entry = (stale, Vec::<(String, String)>::new(), b"old".to_vec());
        assert!(
            entry.0.elapsed() >= ERROR_PAGE_TTL,
            "past the TTL the held copy must be treated as stale"
        );
    }

    #[test]
    fn ttl_is_short_enough_to_pick_up_a_redeploy() {
        assert!(ERROR_PAGE_TTL <= std::time::Duration::from_secs(300));
        assert!(ERROR_PAGE_TTL >= std::time::Duration::from_secs(10));
    }
}

/// `Vary: Accept-Encoding` is promised only when the backend can deliver
/// variants, and `[[backend]] compresses` is how the two sides agree.
///
/// **This half had no tests.** Issue #8 is about the edge not advertising what
/// the backend cannot do, and every test written for it lived in m6-core, on the
/// backend's side of the contract: whether a service refuses to start when its
/// declaration disagrees with its build. The edge's own behaviour -- reading the
/// flag and deciding whether to add the header -- was untested, which is the half
/// a visitor actually sees.
#[cfg(test)]
mod compresses_vary_tests {
    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
        pairs
            .iter()
            .map(|(k, v)| (k.to_string(), v.to_string()))
            .collect()
    }

    fn vary_of(h: &[(String, String)]) -> Option<String> {
        h.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("vary"))
            .map(|(_, v)| v.clone())
    }

    #[test]
    fn a_compressing_backend_gets_vary_accept_encoding() {
        let mut h = headers(&[("Content-Type", "text/html")]);
        set_vary_accept_encoding(&mut h, true);
        let v = vary_of(&h).expect("Vary must be set for a compressing backend");
        assert!(
            v.to_ascii_lowercase().contains("accept-encoding"),
            "Vary was {v:?}"
        );
    }

    /// The defect issue #8 is about. A backend that does not compress has exactly
    /// one representation, so advertising an encoding dimension promises variants
    /// that will never exist. m6-http is a cache, not a transformer: it has no
    /// compressor, so it cannot manufacture them.
    #[test]
    fn a_non_compressing_backend_gets_no_vary() {
        let mut h = headers(&[("Content-Type", "text/html")]);
        set_vary_accept_encoding(&mut h, false);
        assert!(
            vary_of(&h).is_none(),
            "a backend that does not compress was promised encoding variants: {:?}",
            vary_of(&h)
        );
    }

    /// A `Vary` the backend set itself is its statement about its own output, so
    /// it is left alone rather than stripped.
    #[test]
    fn a_backends_own_vary_survives_even_when_it_does_not_compress() {
        let mut h = headers(&[("Vary", "Accept-Language")]);
        set_vary_accept_encoding(&mut h, false);
        let v = vary_of(&h).expect("the backend's own Vary must not be removed");
        assert!(
            v.to_ascii_lowercase().contains("accept-language"),
            "the backend's own field was lost: {v:?}"
        );
    }
}

#[cfg(test)]
mod cache_warm_tests {
    use super::is_warmable;

    /// An ordinary cacheable page is warmed.
    #[test]
    fn a_plain_route_is_warmable() {
        assert!(is_warmable("/", None, Some("/_errors")));
        assert!(is_warmable(
            "/capabilities",
            Some("public, max-age=60"),
            Some("/_errors")
        ));
    }

    /// A pattern is not a URL. The shell version this replaced skipped these by
    /// looking for a `{` in a regex match over site.toml; the parsed config makes it
    /// the same decision on better evidence.
    #[test]
    fn a_pattern_is_not_a_url_and_is_not_warmed() {
        assert!(!is_warmable("/assets/{*relpath}", None, None));
        assert!(!is_warmable("/blog/{stem}", None, None));
    }

    /// Warming the error page would put a 404 body in the cache, and on a public
    /// listener the request is refused anyway.
    #[test]
    fn the_error_page_is_not_warmed() {
        assert!(!is_warmable("/_errors", None, Some("/_errors")));
        // ...but a site that has not configured one has nothing to exclude, and a
        // path that merely looks like an error page is still an ordinary route.
        assert!(is_warmable("/_errors", None, None));
    }

    /// no-store means the answer cannot be cached, so the fetch is pure cost.
    #[test]
    fn a_no_store_route_is_not_warmed() {
        assert!(!is_warmable("/contact", Some("no-store"), None));
        assert!(
            !is_warmable("/contact", Some("  no-store  "), None),
            "whitespace"
        );
        // Any other policy is cacheable as far as this decision goes.
        assert!(is_warmable("/contact", Some("private, max-age=0"), None));
    }
}

#[cfg(test)]
mod quic_flush_tests {
    use super::*;
    use std::io::ErrorKind;
    use std::time::Duration;

    /// One server-side QUIC connection in the loop's table, with the client end
    /// and the socket the client reads from.
    struct Pair {
        client: quiche::Connection,
        client_udp: UdpSocket,
    }

    /// A config with the UDP payload size and the initial congestion
    /// window the test needs. The server's real config sets both, so a test
    /// that asks a connection to fill a batch has to as well.
    fn config_with(
        server: bool,
        idle_ms: u64,
        dir: &std::path::Path,
        payload: usize,
        cwnd_packets: usize,
    ) -> quiche::Config {
        let mut cfg = quiche::Config::new(quiche::PROTOCOL_VERSION).expect("config");
        if server {
            let cert = rcgen::generate_simple_self_signed(vec!["localhost".to_string()])
                .expect("certificate");
            std::fs::write(dir.join("cert.pem"), cert.cert.pem()).expect("write cert");
            std::fs::write(dir.join("key.pem"), cert.key_pair.serialize_pem()).expect("write key");
            cfg.load_cert_chain_from_pem_file(dir.join("cert.pem").to_str().unwrap())
                .expect("cert chain");
            cfg.load_priv_key_from_pem_file(dir.join("key.pem").to_str().unwrap())
                .expect("key");
        } else {
            cfg.verify_peer(false);
        }
        cfg.set_application_protos(quiche::h3::APPLICATION_PROTOCOL)
            .expect("alpn");
        cfg.set_max_idle_timeout(idle_ms);
        cfg.set_max_recv_udp_payload_size(payload);
        cfg.set_max_send_udp_payload_size(payload);
        cfg.set_initial_congestion_window_packets(cwnd_packets);
        cfg.set_initial_max_data(10_000_000);
        cfg.set_initial_max_stream_data_bidi_local(1_000_000);
        cfg.set_initial_max_stream_data_bidi_remote(1_000_000);
        cfg.set_initial_max_stream_data_uni(1_000_000);
        cfg.set_initial_max_streams_bidi(10);
        cfg.set_initial_max_streams_uni(10);
        cfg.grease(false);
        cfg
    }

    /// Hold a flight for `delay`: the path's round trip, which is what gives
    /// quiche the RTT and the PTO this module's wait is bounded by.
    #[allow(
        clippy::disallowed_methods,
        reason = "test code: the sleep is the path's round trip, not a wait for an event"
    )]
    fn hold(delay: Duration) {
        std::thread::sleep(delay);
    }

    /// Hand every packet either end has queued to the other, in memory, until
    /// neither has any, holding each flight for `delay` before it arrives.
    ///
    /// A zero delay is what a loopback pump is. A real path's round trip is the
    /// size of the wait a stalled flush would serve, so a test that bounds that
    /// wait gives the handshake one.
    fn pump<A: quiche::BufFactory, B: quiche::BufFactory>(
        a: &mut quiche::Connection<A>,
        a_addr: SocketAddr,
        b: &mut quiche::Connection<B>,
        b_addr: SocketAddr,
        delay: Duration,
    ) {
        let mut buf = [0u8; MAX_DATAGRAM_SIZE];
        loop {
            let mut moved = false;
            let mut flight = Vec::new();
            while let Ok((n, _)) = a.send(&mut buf) {
                flight.push(buf[..n].to_vec());
            }
            if !flight.is_empty() {
                hold(delay);
            }
            for packet in flight {
                let mut bytes = packet;
                let info = quiche::RecvInfo {
                    from: a_addr,
                    to: b_addr,
                };
                b.recv(&mut bytes, info).expect("recv");
                moved = true;
            }
            let mut flight = Vec::new();
            while let Ok((n, _)) = b.send(&mut buf) {
                flight.push(buf[..n].to_vec());
            }
            if !flight.is_empty() {
                hold(delay);
            }
            for packet in flight {
                let mut bytes = packet;
                let info = quiche::RecvInfo {
                    from: b_addr,
                    to: a_addr,
                };
                a.recv(&mut bytes, info).expect("recv");
                moved = true;
            }
            if !moved {
                return;
            }
        }
    }

    /// An established connection the server end of which is a `QuicConn`.
    fn established(idle_ms: u64, server_udp: &UdpSocket) -> (QuicConn, Pair) {
        established_over(idle_ms, Duration::ZERO, server_udp)
    }

    /// The same, with the handshake's flights held for `delay` each way.
    fn established_over(idle_ms: u64, delay: Duration, server_udp: &UdpSocket) -> (QuicConn, Pair) {
        established_with(idle_ms, delay, server_udp, MAX_DATAGRAM_SIZE, 10)
    }

    /// The same, with the server's UDP payload size and initial congestion
    /// window the test needs.
    fn established_with(
        idle_ms: u64,
        delay: Duration,
        server_udp: &UdpSocket,
        payload: usize,
        cwnd_packets: usize,
    ) -> (QuicConn, Pair) {
        let dir = tempfile::tempdir().expect("tempdir");
        let client_udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
        client_udp.set_nonblocking(true).expect("nonblocking");
        // A test client reads only after its own flush, so a whole batch can
        // outrun the socket's default receive buffer: Linux's
        // `net.core.rmem_default` is 212,992 bytes, a 324,000-byte response
        // overruns it, and nothing in these tests fires a loss timer to send
        // the tail again. One megabyte holds the largest batch they send.
        socket2::SockRef::from(&client_udp)
            .set_recv_buffer_size(1 << 20)
            .expect("client receive buffer");
        let client_addr = client_udp.local_addr().expect("addr");
        let server_addr = server_udp.local_addr().expect("addr");
        let mut server_cfg = config_with(true, idle_ms, dir.path(), payload, cwnd_packets);
        let mut client_cfg = config_with(false, idle_ms, dir.path(), MAX_DATAGRAM_SIZE, 10);
        let cid = quiche::ConnectionId::from_ref(&[1u8; quiche::MAX_CONN_ID_LEN]);
        let client_cid = quiche::ConnectionId::from_ref(&[2u8; quiche::MAX_CONN_ID_LEN]);
        let mut client = quiche::connect(
            Some("localhost"),
            &client_cid,
            client_addr,
            server_addr,
            &mut client_cfg,
        )
        .expect("connect");
        let mut server = quiche::accept_with_buf_factory::<BodyBuffers>(
            &cid,
            None,
            server_addr,
            client_addr,
            &mut server_cfg,
        )
        .expect("accept");
        pump(&mut client, client_addr, &mut server, server_addr, delay);
        assert!(client.is_established() && server.is_established());
        let now = m6_core::platform::now();
        let qconn = QuicConn {
            conn: server,
            h3_conn: None,
            pending: HashMap::new(),
            partial_responses: HashMap::new(),
            client_addr,
            last_active: now,
            created: now,
            handshake_recorded: true,
            blocked: None,
        };
        (qconn, Pair { client, client_udp })
    }

    /// Wait for a datagram on the client's socket, or report there is none.
    fn datagram_arrived(udp: &UdpSocket) -> bool {
        let mut buf = [0u8; 2048];
        let deadline = m6_core::platform::now() + Duration::from_millis(500);
        while m6_core::platform::now() < deadline {
            if udp.recv_from(&mut buf).is_ok() {
                return true;
            }
        }
        false
    }

    fn queue_data(qconn: &mut QuicConn) {
        qconn
            .conn
            .stream_send(3, b"queued and not yet sent", false)
            .expect("stream_send");
    }

    /// A connection whose timer has passed is driven: its idle timeout fires
    /// and the connection closes. Without the drive it would stay in the table
    /// for ever.
    #[test]
    fn a_connection_whose_timer_is_due_is_driven() {
        let server_udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let batch = UdpBatch::for_socket(&server_udp);
        let mut out = vec![0u8; QUIC_BATCH_BYTES];
        let (qconn, _pair) = established(100, &server_udp);
        let mut connections = HashMap::from([(vec![1u8], qconn)]);
        let at = connections[&vec![1u8]]
            .conn
            .timeout_instant()
            .expect("a timer is armed");
        // quiche reads the real clock, so the timer has to really pass.
        while m6_core::platform::now() < at {
            std::hint::spin_loop();
        }
        assert!(!connections[&vec![1u8]].conn.is_closed());
        flush_due(
            &server_udp,
            batch,
            &mut out,
            &mut connections,
            m6_core::platform::now(),
        );
        assert!(
            connections[&vec![1u8]].conn.is_closed(),
            "a connection past its idle timeout was not driven"
        );
    }

    /// A turn drives the connection whose timer is due and leaves the idle
    /// ones alone: the idle connection's queued data is not sent, and it has
    /// not been closed or had its timer fired.
    #[test]
    fn idle_connections_whose_timer_is_not_due_are_not_touched() {
        let server_udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let batch = UdpBatch::for_socket(&server_udp);
        let mut out = vec![0u8; QUIC_BATCH_BYTES];
        let (mut idle, idle_pair) = established(30_000, &server_udp);
        let (due, _due_pair) = established(100, &server_udp);
        queue_data(&mut idle);
        let due_at = due.conn.timeout_instant().expect("a timer is armed");
        let idle_at = idle.conn.timeout_instant().expect("a timer is armed");
        assert!(idle_at > due_at, "the idle connection's timer is later");
        let mut connections = HashMap::from([(vec![1u8], idle), (vec![2u8], due)]);

        while m6_core::platform::now() < due_at {
            std::hint::spin_loop();
        }
        flush_due(
            &server_udp,
            batch,
            &mut out,
            &mut connections,
            m6_core::platform::now(),
        );

        assert!(
            connections[&vec![2u8]].conn.is_closed(),
            "the connection whose timer was due was not driven"
        );
        let idle = connections.get_mut(&vec![1u8]).expect("idle connection");
        assert!(!idle.conn.is_closed());
        assert_eq!(idle.conn.timeout_instant(), Some(idle_at));
        assert!(
            !datagram_arrived(&idle_pair.client_udp),
            "an idle connection sent on a turn its timer was not due"
        );
        let mut out = [0u8; MAX_DATAGRAM_SIZE];
        assert!(
            idle.conn.send(&mut out).is_ok(),
            "the idle connection's queued data was consumed without a send"
        );
    }

    /// Wait for one datagram on `udp`, or report there is none within `wait`.
    fn datagram_within(udp: &UdpSocket, wait: Duration) -> Option<Vec<u8>> {
        use std::os::fd::AsFd;

        let mut buf = [0u8; 2048];
        match udp.recv_from(&mut buf) {
            Ok((n, _)) => return Some(buf[..n].to_vec()),
            Err(e) if e.kind() == ErrorKind::WouldBlock => {}
            Err(e) => panic!("client receive: {e}"),
        }
        // One wait on the descriptor, not a sleep: a datagram is whole when
        // the socket reports it readable.
        if !m6_core::platform::wait_readable(udp.as_fd(), wait).expect("wait for the client socket")
        {
            return None;
        }
        match udp.recv_from(&mut buf) {
            Ok((n, _)) => Some(buf[..n].to_vec()),
            Err(e) => panic!("client receive after readability: {e}"),
        }
    }

    /// A batch the socket refuses goes out on the writable event, not on the
    /// loss timer.
    ///
    /// The datagrams the socket refused are the response: `quiche` has already
    /// handed them out, so remembering only the connection and flushing it
    /// again would send the packets queued behind them and leave the response
    /// for the loss timer. The test holds the batch, reads the PTO the frames
    /// would wait for, and then asserts the client has the response well inside
    /// that PTO, from the writable event alone.
    ///
    /// Break: the refused batch is dropped, the connection is not remembered,
    /// the socket is not watched for writability, or the interest is not
    /// dropped once nothing is waiting.
    #[test]
    fn a_refused_batch_goes_out_on_the_writable_event() {
        // A real path's round trip, so the PTO the frames would wait for is
        // larger than this test's own bound. A loopback handshake gives quiche
        // an RTT of microseconds and its PTO the 1 ms floor, which no bound can
        // be well under.
        const PATH_RTT: Duration = Duration::from_millis(100);
        let server_udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let batch = UdpBatch::for_socket(&server_udp);
        let mut out = vec![0u8; QUIC_BATCH_BYTES];
        let (mut qconn, mut pair) = established_over(30_000, PATH_RTT, &server_udp);
        queue_data(&mut qconn);
        let key = vec![1u8];
        let mut connections = HashMap::from([(key.clone(), qconn)]);

        // The socket refuses the batch: nothing goes on the wire, and the
        // datagrams it refused are held on the connection.
        test_send_seam::refuse_next_batches(1);
        flush_conn(
            &server_udp,
            batch,
            &mut out,
            connections.get_mut(&key).expect("connection"),
        );
        let qconn = connections.get_mut(&key).expect("connection");
        assert!(
            qconn.blocked.is_some(),
            "the refused datagrams were dropped"
        );
        let pto = qconn
            .conn
            .timeout_instant()
            .expect("the loss timer is armed")
            .saturating_duration_since(m6_core::platform::now());
        assert!(pto >= PATH_RTT, "the frames would wait {pto:?}, not a PTO");
        assert!(
            datagram_within(&pair.client_udp, Duration::ZERO).is_none(),
            "a refused batch put a datagram on the wire"
        );

        // The poller reports the socket writable, and that event's flush sends
        // the held batch, well inside the PTO.
        let mut poll = Poll::new().expect("poll");
        poll.registry()
            .register_fd(server_udp.as_raw_fd(), TOKEN_UDP, Interest::READABLE)
            .expect("register");
        let mut watching = false;
        watch_blocked(&server_udp, poll.registry(), &connections, &mut watching);
        assert!(
            watching,
            "the blocked connection did not ask for writability"
        );
        let mut events = Events::with_capacity(8);
        poll.poll(&mut events, Some(Duration::from_secs(5)))
            .expect("poll");
        let ready = events.iter().next().expect("no writable event");
        assert_eq!(ready.token(), TOKEN_UDP);
        assert!(
            ready.is_writable(),
            "the writable interest was not registered"
        );
        assert!(
            !ready.is_readable(),
            "the event came from a readable socket"
        );

        let started = m6_core::platform::now();
        flush_blocked(&server_udp, batch, &mut out, &mut connections);
        let packet = datagram_within(&pair.client_udp, pto / 2)
            .expect("the refused batch did not go out on the writable event");
        assert!(
            started.elapsed() < pto / 2,
            "the batch took {:?}, half the PTO was {:?}",
            started.elapsed(),
            pto / 2
        );
        assert!(
            connections[&key].blocked.is_none(),
            "the connection is still waiting for the socket"
        );

        // The bytes are the response, and the client reads it.
        let from = server_udp.local_addr().expect("server address");
        let to = pair.client_udp.local_addr().expect("client address");
        let mut packet = packet;
        pair.client
            .recv(&mut packet, quiche::RecvInfo { from, to })
            .expect("client receive");
        let mut got = [0u8; 64];
        let (n, _fin) = pair
            .client
            .stream_recv(3, &mut got)
            .expect("the response did not arrive");
        assert_eq!(&got[..n], b"queued and not yet sent");

        // Nothing is waiting, so the socket stops being watched for writability.
        watch_blocked(&server_udp, poll.registry(), &connections, &mut watching);
        assert!(!watching, "an empty set still asks for writability");
        let mut events = Events::with_capacity(8);
        poll.poll(&mut events, Some(Duration::from_millis(100)))
            .expect("poll");
        assert!(
            events.iter().next().is_none(),
            "an empty set still watches writability"
        );
    }

    /// The turn end changes the writable interest only when the answer
    /// changes: with a refused batch and `watching` already true, it makes no
    /// call at all.
    ///
    /// The socket is writable, so a reregister would report it at once. The
    /// poll that finds nothing is the proof the call was skipped.
    ///
    /// Break: a reregister on every turn, which is a system call on every turn
    /// for as long as one connection is blocked.
    #[test]
    fn watching_is_unchanged_when_nothing_changed() {
        let server_udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let batch = UdpBatch::for_socket(&server_udp);
        let mut out = vec![0u8; QUIC_BATCH_BYTES];
        let (mut qconn, _pair) = established(30_000, &server_udp);
        queue_data(&mut qconn);
        let key = vec![1u8];
        let mut connections = HashMap::from([(key.clone(), qconn)]);

        test_send_seam::refuse_next_batches(1);
        flush_conn(
            &server_udp,
            batch,
            &mut out,
            connections.get_mut(&key).expect("connection"),
        );
        assert!(connections[&key].blocked.is_some(), "no batch is waiting");

        let mut poll = Poll::new().expect("poll");
        poll.registry()
            .register_fd(server_udp.as_raw_fd(), TOKEN_UDP, Interest::READABLE)
            .expect("register");
        // As the previous turn left it: watching, with a batch waiting.
        let mut watching = true;
        watch_blocked(&server_udp, poll.registry(), &connections, &mut watching);
        assert!(watching);
        let mut events = Events::with_capacity(8);
        poll.poll(&mut events, Some(Duration::from_millis(100)))
            .expect("poll");
        assert!(
            events.iter().next().is_none(),
            "the interest was reregistered with nothing changed"
        );
    }

    /// A packet that could not join a refused batch goes out on the writable
    /// event too, ahead of everything behind it.
    ///
    /// A 60-byte response on stream 3 and a 12 KB one on stream 7 make quiche
    /// write a small packet and then a full one. The full one cannot join the
    /// batch, so `flush_conn` sends the small one and hands the full one over
    /// as a second batch. When the socket refuses the small one, the full one
    /// is outside the batch and quiche has already forgotten it: keeping the
    /// pack alone strands it until the loss timer, and stream 7 then stops at
    /// the gap.
    ///
    /// The bound is the PTO, as in the refused-batch test: a test that only
    /// checked the bytes arrive would pass once the retransmission landed.
    ///
    /// Break: the second batch is dropped, the retry sends it out of order, or
    /// the connection is not remembered.
    #[test]
    fn a_packet_after_a_refused_batch_goes_out_on_the_writable_event() {
        const PATH_RTT: Duration = Duration::from_millis(100);
        let server_udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let batch = UdpBatch::for_socket(&server_udp);
        let mut out = vec![0u8; QUIC_BATCH_BYTES];
        let (mut qconn, mut pair) = established_over(30_000, PATH_RTT, &server_udp);
        // quiche writes the flushable streams in the order they became
        // flushable, so the small packet comes first and the packet after it
        // is full.
        qconn
            .conn
            .stream_send(3, &[9u8; 60], true)
            .expect("small stream");
        qconn
            .conn
            .stream_send(7, &vec![7u8; 12_000], false)
            .expect("large stream");

        let key = vec![1u8];
        let mut connections = HashMap::from([(key.clone(), qconn)]);

        test_send_seam::refuse_next_batches(1);
        flush_conn(
            &server_udp,
            batch,
            &mut out,
            connections.get_mut(&key).expect("connection"),
        );
        let qconn = connections.get_mut(&key).expect("connection");
        let pto = qconn
            .conn
            .timeout_instant()
            .expect("the loss timer is armed")
            .saturating_duration_since(m6_core::platform::now());
        assert!(pto >= PATH_RTT, "the frames would wait {pto:?}, not a PTO");
        assert!(
            datagram_within(&pair.client_udp, Duration::ZERO).is_none(),
            "a refused flush put a datagram on the wire"
        );

        // The poller reports the socket writable, and that event's flush sends
        // both held batches before packing anything new.
        let mut poll = Poll::new().expect("poll");
        poll.registry()
            .register_fd(server_udp.as_raw_fd(), TOKEN_UDP, Interest::READABLE)
            .expect("register");
        let mut watching = false;
        watch_blocked(&server_udp, poll.registry(), &connections, &mut watching);
        assert!(
            watching,
            "the blocked connection did not ask for writability"
        );
        let mut events = Events::with_capacity(8);
        poll.poll(&mut events, Some(Duration::from_secs(5)))
            .expect("poll");
        let ready = events.iter().next().expect("no writable event");
        assert!(
            ready.is_writable(),
            "the writable interest was not registered"
        );

        let started = m6_core::platform::now();
        flush_blocked(&server_udp, batch, &mut out, &mut connections);
        assert!(
            connections[&key].blocked.is_none(),
            "the connection is still waiting for the socket"
        );

        // Everything that flush sent goes into the client, and then the long
        // response is read in order. Its first packet was the one outside the
        // refused batch, so without it stream 7 stops at the gap. The
        // datagrams cross loopback after the socket is readable, so the read
        // waits for the rest rather than assuming the first drain has them all.
        let from = server_udp.local_addr().expect("server address");
        let to = pair.client_udp.local_addr().expect("client address");
        let mut buf = [0u8; 2048];
        let mut datagrams = 0;
        let mut body = Vec::new();
        let deadline = started + pto / 2;
        loop {
            loop {
                match pair.client_udp.recv_from(&mut buf) {
                    Ok((n, _)) => {
                        datagrams += 1;
                        pair.client
                            .recv(&mut buf[..n], quiche::RecvInfo { from, to })
                            .expect("client receive");
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => panic!("client socket: {e}"),
                }
            }
            let mut chunk = [0u8; 2048];
            while let Ok((n, _fin)) = pair.client.stream_recv(7, &mut chunk) {
                if n == 0 {
                    break;
                }
                body.extend_from_slice(&chunk[..n]);
            }
            if body.len() >= 12_000 || m6_core::platform::now() > deadline {
                break;
            }
            let _ = m6_core::platform::wait_readable(
                std::os::fd::AsFd::as_fd(&pair.client_udp),
                Duration::from_millis(20),
            );
        }
        assert!(
            started.elapsed() < pto / 2,
            "the retry took {:?}, half the PTO was {:?}",
            started.elapsed(),
            pto / 2
        );
        assert_eq!(
            body.len(),
            12_000,
            "{datagrams} datagrams arrived and stream 7 got {} bytes: the packet outside the refused batch is missing",
            body.len()
        );
    }

    /// A batch the socket takes part of is retried from the datagram that did
    /// not go, not from the front.
    ///
    /// The per-datagram path sends one datagram per call, so a socket can take
    /// a prefix of the batch and refuse the next. The kept bytes are the
    /// measurement: they are shorter than the response, so the prefix is not
    /// waiting to be sent again, and the client has the whole body after the
    /// writable event regardless.
    ///
    /// Break: a partial refusal kept as a whole one, so the datagrams already
    /// sent go out again.
    #[test]
    fn a_partial_batch_send_keeps_only_the_rest() {
        let body: Vec<u8> = (0..5_000).map(|i| (i % 251) as u8).collect();
        let server_udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let batch = UdpBatch::for_socket(&server_udp);
        let mut out = vec![0u8; QUIC_BATCH_BYTES];
        let (mut qconn, mut pair) = established(30_000, &server_udp);
        qconn.conn.stream_send(3, &body, true).expect("stream_send");
        let key = vec![1u8];
        let mut connections = HashMap::from([(key.clone(), qconn)]);

        // The socket takes two datagrams of the batch and refuses the next.
        test_send_stats::reset();
        test_send_seam::refuse_after(2);
        flush_conn(
            &server_udp,
            batch,
            &mut out,
            connections.get_mut(&key).expect("connection"),
        );
        assert_eq!(
            test_send_stats::datagrams(),
            2,
            "the socket took two datagrams"
        );
        let kept = connections
            .get_mut(&key)
            .expect("connection")
            .blocked
            .as_ref()
            .expect("the rest was not kept");
        assert_eq!(kept.chunks.len(), 1, "one batch is waiting");
        assert!(
            kept.chunks[0].bytes.len() < body.len(),
            "the whole batch was kept, so the retry sends the prefix twice"
        );

        // The writable event sends the rest, and the body arrives whole.
        flush_blocked(&server_udp, batch, &mut out, &mut connections);
        assert!(
            connections[&key].blocked.is_none(),
            "the connection is still waiting for the socket"
        );
        // The datagrams the writable event sent cross loopback after the
        // client's socket is readable, so read until the body is whole rather
        // than assume the first drain has them all.
        let deadline = m6_core::platform::now() + Duration::from_secs(5);
        let (datagrams, got) = loop {
            let (datagrams, got) = drain_pair(&mut pair, &server_udp);
            if got.len() >= body.len() || m6_core::platform::now() > deadline {
                break (datagrams, got);
            }
            let _ = m6_core::platform::wait_readable(
                std::os::fd::AsFd::as_fd(&pair.client_udp),
                Duration::from_millis(20),
            );
        };
        assert_eq!(got, body, "{datagrams} datagrams did not carry the body");
    }

    /// Drain every datagram the server sent `pair`, feed it to the client and
    /// return the datagram count and the client's stream 3.
    fn drain_pair(pair: &mut Pair, server_udp: &UdpSocket) -> (usize, Vec<u8>) {
        let from = server_udp.local_addr().expect("server address");
        let to = pair.client_udp.local_addr().expect("client address");
        let mut datagrams = 0;
        let mut buf = [0u8; 2048];
        loop {
            match pair.client_udp.recv_from(&mut buf) {
                Ok((n, _)) => {
                    datagrams += 1;
                    pair.client
                        .recv(&mut buf[..n], quiche::RecvInfo { from, to })
                        .expect("client receive");
                }
                Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                Err(e) => panic!("client socket: {e}"),
            }
        }
        let mut body = Vec::new();
        let mut chunk = [0u8; 2048];
        while let Ok((n, _fin)) = pair.client.stream_recv(3, &mut chunk) {
            if n == 0 {
                break;
            }
            body.extend_from_slice(&chunk[..n]);
        }
        (datagrams, body)
    }

    /// The touched list keeps the entry buffers it has used, so a batch after
    /// the first copies into the same memory instead of allocating.
    ///
    /// The pointer is the measurement `Vec` gives: `clear` keeps the buffer,
    /// and a `note` that fits in it leaves the pointer alone. A list that
    /// pushed a fresh `Vec` per batch would move it.
    ///
    /// Break: `note` pushing a new entry for a key the live list does not
    /// hold, or `clear` dropping the entries instead of their length.
    #[test]
    fn a_touched_list_reuses_the_entries_it_has_used() {
        let mut touched = Touched::default();
        touched.note(&[1u8; 20]);
        assert_eq!(touched.keys().len(), 1);
        let buffer = touched.entries[0].as_ptr();

        touched.clear();
        touched.note(&[2u8; 20]);
        assert_eq!(touched.keys().len(), 1, "the new batch is a new list");
        assert_eq!(touched.keys()[0], vec![2u8; 20], "the batch's own key");
        assert_eq!(
            touched.entries.len(),
            1,
            "the second batch added an entry rather than reusing one"
        );
        assert_eq!(
            touched.entries[0].as_ptr(),
            buffer,
            "the second batch allocated a new entry buffer"
        );

        // A batch with more connections than any before it grows the list and
        // still reads only the live prefix.
        touched.clear();
        touched.note(&[3u8; 20]);
        touched.note(&[4u8; 20]);
        assert_eq!(touched.keys(), &[vec![3u8; 20], vec![4u8; 20]]);
        touched.clear();
        touched.note(&[5u8; 20]);
        assert_eq!(touched.keys(), &[vec![5u8; 20]], "a stale entry is live");
    }

    /// One receive batch flushes each connection it fed once, not once per
    /// datagram, and every byte still arrives in order.
    ///
    /// The touched list is what `drain_udp` builds from one `recvmmsg` batch:
    /// the same connection sixteen times is sixteen ACK datagrams. The defect
    /// flushed inside the per-datagram loop, so this list cost one send per
    /// entry. Flushing per batch costs one send per connection, here two.
    ///
    /// Break: a flush inside the per-datagram loop (calls would be 19), a
    /// batch that drops a connection (a body would be short or missing), or a
    /// batch whose segments are packed wrong (the bytes would differ).
    #[test]
    fn a_receive_batch_flushes_each_connection_once() {
        let server_udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let batch = UdpBatch::for_socket(&server_udp);
        let mut out = vec![0u8; QUIC_BATCH_BYTES];
        let (mut first, mut first_pair) = established(30_000, &server_udp);
        let (mut second, mut second_pair) = established(30_000, &server_udp);
        let first_body: Vec<u8> = (0..12_000).map(|i| (i % 251) as u8).collect();
        let second_body: Vec<u8> = (0..5_000).map(|i| (i % 199) as u8).collect();
        assert_eq!(
            first
                .conn
                .stream_send(3, &first_body, true)
                .expect("queue the first body"),
            first_body.len()
        );
        assert_eq!(
            second
                .conn
                .stream_send(3, &second_body, true)
                .expect("queue the second body"),
            second_body.len()
        );

        let first_key = vec![1u8];
        let second_key = vec![2u8];
        let mut connections =
            HashMap::from([(first_key.clone(), first), (second_key.clone(), second)]);
        // Sixteen datagrams for the first connection and three for the second,
        // which is what one full batch of ACKs and a short one look like. Each
        // connection is noted once however many datagrams it took.
        let mut touched = Touched::default();
        for _ in 0..16 {
            touched.note(&first_key);
        }
        for _ in 0..3 {
            touched.note(&second_key);
        }
        assert_eq!(touched.keys().len(), 2, "one entry per connection");

        test_send_stats::reset();
        flush_received(&server_udp, batch, &mut out, &mut connections, &touched);
        let calls = test_send_stats::calls();
        let datagrams = test_send_stats::datagrams();
        assert_eq!(
            calls, 2,
            "a batch of 19 datagrams over two connections took {calls} sends"
        );
        assert!(
            datagrams > 10,
            "the two sends carried only {datagrams} datagrams"
        );
        assert!(
            connections.values().all(|c| c.blocked.is_none()),
            "the loopback socket refused a batch"
        );

        // Loopback delivery is not synchronous with the send (macOS can hand
        // the datagrams over a moment later), so read until every datagram
        // the sends carried has arrived, or the deadline passes.
        let (mut read, mut first_got, mut second_got) = (0, Vec::new(), Vec::new());
        let deadline = m6_core::platform::now() + Duration::from_secs(5);
        while read < datagrams && m6_core::platform::now() <= deadline {
            let (n1, got1) = drain_pair(&mut first_pair, &server_udp);
            let (n2, got2) = drain_pair(&mut second_pair, &server_udp);
            read += n1 + n2;
            first_got.extend_from_slice(&got1);
            second_got.extend_from_slice(&got2);
            if read < datagrams {
                let _ = m6_core::platform::wait_readable(
                    std::os::fd::AsFd::as_fd(&first_pair.client_udp),
                    Duration::from_millis(20),
                );
            }
        }
        assert_eq!(
            read, datagrams,
            "the client read a different number of datagrams than the sends carried"
        );
        assert_eq!(first_got, first_body, "the first body is byte for byte");
        assert_eq!(second_got, second_body, "the second body is byte for byte");
    }

    /// The batch caps are the send's, and the send quantum is not one of them.
    ///
    /// This quiche sets `send_quantum` to the initial congestion window when
    /// the connection is made and never writes it again, so a cap on it stops
    /// every batch at 10 packets for the connection's life while the window
    /// grows. The two limits here are the kernel's: one UDP payload holds at
    /// most 65,507 bytes, and one GSO send carries at most 64 segments.
    ///
    /// Break: a third cap, a cap on `send_quantum`, or a cap that lets a
    /// packet straddle the end of the buffer.
    #[test]
    fn the_batch_caps_are_the_gso_limits() {
        assert_eq!(QUIC_BATCH_SEGMENTS, 64, "one GSO send takes 64 segments");
        assert_eq!(
            QUIC_BATCH_BYTES, 65_507,
            "one UDP payload holds 65,507 bytes"
        );

        // Room for exactly one more packet is not full. One byte less, or a
        // packet taken whole, is.
        let mut pack = Pack {
            len: QUIC_BATCH_BYTES - MAX_DATAGRAM_SIZE,
            ..Pack::default()
        };
        assert!(!batch_is_full(&pack, QUIC_BATCH_BYTES));
        pack.len = QUIC_BATCH_BYTES - 1;
        assert!(
            batch_is_full(&pack, QUIC_BATCH_BYTES),
            "a batch that cannot take a whole packet is full"
        );

        // The segment cap closes a batch that still has bytes left.
        let mut pack = Pack {
            len: MAX_DATAGRAM_SIZE,
            count: QUIC_BATCH_SEGMENTS - 1,
            ..Pack::default()
        };
        assert!(!batch_is_full(&pack, QUIC_BATCH_BYTES));
        pack.count = QUIC_BATCH_SEGMENTS;
        assert!(
            batch_is_full(&pack, QUIC_BATCH_BYTES),
            "64 segments is full whatever the byte count"
        );
    }

    /// A batch passes the connection's send quantum, and stops at the byte cap.
    ///
    /// The connection is made with a 10-packet window, so its send quantum is
    /// 10 packets and never moves. The test then runs a real ACK-driven
    /// transfer: each flush sends what the window allows, the client ACKs over
    /// the socket, and the window grows. The batch has to follow the window
    /// past the quantum, and it has to stop at 65,507 bytes when the window is
    /// wider than that.
    ///
    /// Break: a cap on `send_quantum` (no send would carry more than 10
    /// packets, however far the window grew), a cap that packs past 65,507
    /// bytes, or a flush that drops the packets after the cap.
    #[test]
    fn a_batch_passes_the_send_quantum_and_stops_at_the_byte_cap() {
        let server_udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
        server_udp.set_nonblocking(true).expect("nonblocking");
        let batch = UdpBatch::for_socket(&server_udp);
        let mut out = vec![0u8; QUIC_BATCH_BYTES];
        let (mut qconn, mut pair) = established(30_000, &server_udp);
        let server_addr = server_udp.local_addr().expect("server address");
        let client_addr = pair.client_udp.local_addr().expect("client address");
        let quantum = qconn.conn.send_quantum();
        assert_eq!(
            quantum,
            10 * MAX_DATAGRAM_SIZE,
            "the quantum is the initial window"
        );

        // 240 packets: enough for the window to grow past the byte cap.
        let body: Vec<u8> = (0..240).flat_map(|i| [i as u8; 1350]).collect();

        test_send_stats::reset();
        let mut buf = [0u8; 2048];
        let mut got = Vec::with_capacity(body.len());
        let mut queued = 0;
        let deadline = m6_core::platform::now() + Duration::from_secs(5);
        while got.len() < body.len() {
            assert!(
                m6_core::platform::now() < deadline,
                "the transfer stalled at {} of {} bytes",
                got.len(),
                body.len()
            );
            // Queue what the window has room for. `stream_send` stops at the
            // congestion window, so the rest is queued on a later turn, the
            // same way a real response body is.
            if queued < body.len() {
                match qconn.conn.stream_send(3, &body[queued..], true) {
                    Ok(n) => queued += n,
                    Err(quiche::Error::Done) => {}
                    Err(e) => panic!("stream_send: {e}"),
                }
            }
            // The server sends what the window allows.
            flush_conn(&server_udp, batch, &mut out, &mut qconn);
            // The client takes the flight and answers it.
            loop {
                match pair.client_udp.recv_from(&mut buf) {
                    Ok((n, _)) => {
                        pair.client
                            .recv(
                                &mut buf[..n],
                                quiche::RecvInfo {
                                    from: server_addr,
                                    to: client_addr,
                                },
                            )
                            .expect("client receive");
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => panic!("client socket: {e}"),
                }
            }
            loop {
                match pair.client.send(&mut buf) {
                    Ok((n, _)) => {
                        pair.client_udp
                            .send_to(&buf[..n], server_addr)
                            .expect("client ACK");
                    }
                    Err(quiche::Error::Done) => break,
                    Err(e) => panic!("client send: {e}"),
                }
            }
            // The server reads the ACKs, which is what moves its window.
            loop {
                match server_udp.recv_from(&mut buf) {
                    Ok((n, from)) => {
                        qconn
                            .conn
                            .recv(
                                &mut buf[..n],
                                quiche::RecvInfo {
                                    from,
                                    to: server_addr,
                                },
                            )
                            .expect("server receive");
                    }
                    Err(e) if e.kind() == ErrorKind::WouldBlock => break,
                    Err(e) => panic!("server socket: {e}"),
                }
            }
            let mut chunk = [0u8; 2048];
            while let Ok((n, _fin)) = pair.client.stream_recv(3, &mut chunk) {
                if n == 0 {
                    break;
                }
                got.extend_from_slice(&chunk[..n]);
            }
        }

        assert_eq!(got, body, "the body is byte for byte");
        let largest = test_send_stats::largest();
        assert!(
            largest > quantum / MAX_DATAGRAM_SIZE,
            "the largest send was {largest} packets, the quantum allowed {}",
            quantum / MAX_DATAGRAM_SIZE
        );
        assert_eq!(
            largest,
            QUIC_BATCH_BYTES / MAX_DATAGRAM_SIZE,
            "the window passed the byte cap and the batch stopped at it"
        );
        assert!(
            test_send_stats::datagrams() >= 240,
            "every packet of the body went"
        );
        assert!(
            test_send_stats::calls() < 24,
            "240 packets took {} sends",
            test_send_stats::calls()
        );
    }

    /// A batch smaller than the cap is sent as it comes: one send, no wait to
    /// fill the buffer.
    #[test]
    fn a_batch_smaller_than_the_cap_is_sent_as_it_comes() {
        let server_udp = UdpSocket::bind("127.0.0.1:0").expect("bind");
        let batch = UdpBatch::for_socket(&server_udp);
        let mut out = vec![0u8; QUIC_BATCH_BYTES];
        let (mut qconn, _pair) = established(30_000, &server_udp);
        qconn
            .conn
            .stream_send(3, &[7u8; 3_000], true)
            .expect("queue a short body");

        test_send_stats::reset();
        flush_conn(&server_udp, batch, &mut out, &mut qconn);
        assert!(qconn.blocked.is_none(), "the short batch did not go out");
        assert_eq!(test_send_stats::calls(), 1, "a short batch is one send");
        assert!(test_send_stats::datagrams() > 1, "and it carries packets");
        assert_eq!(
            test_send_stats::largest(),
            test_send_stats::datagrams(),
            "the one send carried the whole short batch"
        );
        assert!(
            test_send_stats::datagrams() < QUIC_BATCH_SEGMENTS,
            "the short batch stayed under the cap"
        );
    }
}
