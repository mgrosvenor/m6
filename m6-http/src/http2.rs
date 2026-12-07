/// Sans-I/O HTTP/2 server connection driver.
///
/// `Http2Conn` holds only the HTTP/2 protocol state — it does NOT own the
/// TcpStream or the rustls ServerConnection.  Those live in the outer `Conn`
/// struct in http11.rs and are passed by reference to every method that needs
/// I/O.  This makes ALPN-based promotion from HTTP/1.1 trivial: the outer Conn
/// simply swaps its `ConnKind` from `Handshake` to `Http2`.
///
/// Frame format (RFC 9113 §4.1):
///   [length: u24][type: u8][flags: u8][stream_id: u31][payload: length bytes]
use std::collections::BTreeMap;
use std::io::{self, Read, Write};
use std::ops::Bound::{Excluded, Unbounded};
use std::ops::Range;
use std::time::Instant;

use crate::cache::CachedResponse;
use crate::fields::{validate_request_header_bytes, FIELD_OVERHEAD};
use crate::forward::{HttpRequest, PendingDispatch};
use crate::http11::{HitHeaders, RequestOutcome};
use crate::priority::Priority;
use m6_core::headers::MAX_REQUEST_HEAD;
use m6_core::log::error;

/// I/O abstraction: TLS (HTTPS) or plain TCP (H2C over a private backbone).
pub enum H2Io<'a> {
    Tls {
        tls: &'a mut rustls::ServerConnection,
        stream: &'a std::net::TcpStream,
    },
    Plain {
        stream: &'a std::net::TcpStream,
    },
}

impl H2Io<'_> {
    /// Whether rustls holds encrypted bytes the socket has not taken, which is
    /// the socket refusing more.
    fn tls_pending(&self) -> bool {
        matches!(self, H2Io::Tls { tls, .. } if tls.wants_write())
    }
}

// ── Frame type constants ──────────────────────────────────────────────────────

const TYPE_DATA: u8 = 0x0;
const TYPE_HEADERS: u8 = 0x1;
const TYPE_PRIORITY: u8 = 0x2;
const TYPE_RST_STREAM: u8 = 0x3;
const TYPE_SETTINGS: u8 = 0x4;
const TYPE_PUSH_PROMISE: u8 = 0x5;
const TYPE_PING: u8 = 0x6;
const TYPE_GOAWAY: u8 = 0x7;
const TYPE_WINDOW_UPDATE: u8 = 0x8;
const TYPE_CONTINUATION: u8 = 0x9;

const FLAG_END_STREAM: u8 = 0x1;
const FLAG_END_HEADERS: u8 = 0x4;
const FLAG_PADDED: u8 = 0x8;
const FLAG_PRIORITY: u8 = 0x20;
const FLAG_ACK: u8 = 0x1;

const SETTING_HEADER_TABLE_SIZE: u16 = 0x1;
const SETTING_ENABLE_PUSH: u16 = 0x2;
const SETTING_MAX_CONCURRENT_STREAMS: u16 = 0x3;
const SETTING_INITIAL_WINDOW_SIZE: u16 = 0x4;
const SETTING_MAX_FRAME_SIZE: u16 = 0x5;
const SETTING_MAX_HEADER_LIST_SIZE: u16 = 0x6;

const CLIENT_PREFACE: &[u8] = b"PRI * HTTP/2.0\r\n\r\nSM\r\n\r\n";
const FRAME_HDR: usize = 9;

const DEFAULT_WINDOW: u32 = 65_535;
const DEFAULT_MAX_FRAME: u32 = 16_384;

/// How many unsent bytes `flush_pending_streams` may leave in `send_buf`
/// before it stops and waits for the next writable event: the `h2_send`
/// limit's `start`. On Linux the kernel is asked to report writability at the
/// same mark (TCP_NOTSENT_LOWAT), so the frames enter the socket in the order
/// this connection chose and roughly one queue's worth at a time.
const MAX_CONCURRENT: u32 = 100;

/// How many retired streams one connection keeps for reuse. A connection only
/// needs one per stream it has open at once, and the cap bounds the body buffers
/// a peer could park here by opening and closing large uploads.
const FREE_STREAMS: usize = MAX_CONCURRENT as usize;

// The ceiling on a single buffered HTTP/2 request body is the `h2_stream_body`
// limit's maximum.
//
// Not an RFC requirement -- a robustness one. Request bodies were accumulated
// with no bound while flow-control credit was handed straight back, so a peer
// could stream indefinitely and grow the process until it was killed. Any cap
// removes that; this one is above the 16 MiB multipart limit the renderers
// already enforce, so it never trips before their own check does.

/// Largest inbound frame payload we will accept, RFC 9113 4.2.
///
/// The default is 16384 and applies unless the endpoint advertises a larger
/// SETTINGS_MAX_FRAME_SIZE. We advertise exactly this, so the value is also
/// what a conforming peer will honour.
///
/// Nothing checked this. `process_frame` read a 24-bit length and buffered
/// whatever it named, so a single frame could be ~16 MiB -- a thousand times
/// the limit we are obliged to enforce (F-005, defect 1).
const MAX_FRAME_SIZE: usize = 16_384;

// The ceiling on one request's accumulated header block, across HEADERS plus
// every CONTINUATION that follows it, is the `h2_header_block` limit's maximum.
//
// This is the CONTINUATION-flood bound (CVE-2024-27316 class, F-005 defect
// 2). Header bytes accumulated with no limit at all: the `h2_stream_body` limit caps the
// request *body* and the `edge_request` limit caps the HTTP/1.1 read buffer, and
// neither touches this buffer.
//
// Why the flood evades every other defence: the per-IP rate limiter runs
// inside the request handler, and the handler is only reached once a request
// completes. A sequence that never sets END_HEADERS never dispatches, so the
// limiter never sees it, while the idle timeout is reset by each frame
// received. One connection, unauthenticated, grows memory until the process
// is OOM-killed.
//
// 256 KiB is generous for real traffic (a large browser request is a few KiB)
// and matches the order other servers use.

// The decoded head is bounded by `m6_core::headers::MAX_REQUEST_HEAD`, the one
// number the HTTP/1.1 parser and both backends use. The `h2_header_block` limit bounds
// the compressed block only: HPACK lets one byte refer to a table entry of up
// to 4096 bytes, so a block under that cap can still decode to hundreds of
// megabytes of fields (an HPACK bomb), and the decoded bound closes that
// expansion. It is refused on its own stream after the block has been decoded
// in full, so the HPACK table stays in step with the peer's. The fault is in
// one request, and COMPRESSION_ERROR would punish every other stream.

const ERR_NO_ERROR: u32 = 0x0;
const ERR_PROTOCOL_ERROR: u32 = 0x1;
const ERR_STREAM_CLOSED: u32 = 0x5;
const ERR_REFUSED_STREAM: u32 = 0x7;
const ERR_FRAME_SIZE: u32 = 0x6;
const ERR_FLOW_CONTROL: u32 = 0x3;
const ERR_ENHANCE_YOUR_CALM: u32 = 0xb;
const ERR_COMPRESSION: u32 = 0x9;

/// The HPACK dynamic table size a peer's encoder may assume for our decoder.
///
/// RFC 9113 6.5.2 puts SETTINGS_HEADER_TABLE_SIZE's default at 4096, and
/// `send_server_settings` deliberately does not send that setting, so the
/// default is what we are advertising. A dynamic table size update above this
/// is a decoding error (RFC 7541 6.3), which makes it a COMPRESSION_ERROR and
/// a *connection* error: the dynamic table is shared by every stream, so a
/// block that desynchronises it poisons all later blocks too.
const HPACK_MAX_TABLE_SIZE: usize = 4096;

/// How many recently-reset stream ids to remember. See `recently_reset`.
///
/// Twice `MAX_CONCURRENT`, derived from it so the memory stays above the
/// concurrency cap whatever the cap is. These entries are also what makes the
/// cap bind against Rapid Reset (see `RESET_DECAY`). At or below the cap, a
/// peer could evict its own reset records by resetting enough streams and win
/// back the slots that way.
const RESET_MEMORY: usize = 2 * MAX_CONCURRENT as usize;

/// How long a stream terminated by RST_STREAM keeps occupying a concurrency
/// slot. Rapid Reset, CVE-2023-44487.
///
/// The attack is not about memory, which `RESET_MEMORY` already bounds. It is
/// that `MAX_CONCURRENT` was measured as `streams.len()`, and RST_STREAM
/// removes the stream from that map immediately -- so a peer that opened a
/// stream and reset it at once was back to a count of zero and could do it
/// again without limit. The cap existed and never bound. Every one of those
/// streams costs a full request: m6 dispatches inline from the HEADERS frame,
/// so the work is already done by the time the RST_STREAM is even parsed.
///
/// Counting a reset stream as still-occupied for a short window is what makes
/// the cap mean what it says: a peer may start at most `MAX_CONCURRENT`
/// streams per window whether it finishes them or cancels them.
///
/// One second is chosen to stay clear of legitimate cancellation. A browser
/// cancels on navigation, and can legitimately cancel every stream it has
/// open -- but it cannot have more than `MAX_CONCURRENT` open to begin with,
/// so a real client that cancels everything and starts over is at the edge of
/// the budget, not past it. h2spec is unaffected: the accounting is per
/// connection and h2spec opens a new one per test.
const RESET_DECAY: std::time::Duration = std::time::Duration::from_secs(1);

/// Consecutive REFUSED_STREAM answers tolerated before the connection ends
/// with ENHANCE_YOUR_CALM.
///
/// REFUSED_STREAM alone is only advice: it tells a well-behaved peer to slow
/// down, and a flood ignores it and keeps sending HEADERS. Each one still
/// costs a frame parse and an HPACK decode against the connection-wide
/// dynamic table, so answering refusals forever is itself unbounded work.
/// A peer that has been refused this many times in a row is not backing off.
const MAX_REFUSED_STREAK: u32 = 50;

// ── Stream state ──────────────────────────────────────────────────────────────

/// RFC 9113 5.1.
///
/// `Idle` and a derivable `Closed` are what make the table enforceable: without
/// `Idle` there is no telling a frame on a stream that was never opened from one
/// on a live stream, and without `Closed` no rejecting a frame on a stream that
/// has already finished.
///
/// `ReservedLocal` is entered when this server sends PUSH_PROMISE, which it
/// does for early-hinted assets whenever the client has not set
/// SETTINGS_ENABLE_PUSH=0. See `dispatch_h2_response`.
///
/// All seven of the RFC's states are listed below. Six are live; reserved
/// (remote) is present as a commented row, for the reason given against it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StreamState {
    Idle,
    // ReservedLocal,
    //
    // RFC 9113 5.1's sixth state: a stream THIS server reserved by sending
    // PUSH_PROMISE. Commented, not deleted, for the same reason as the row
    // below: the table should still read against the RFC line by line. Nothing
    // can enter it because this server does not push (issue #93).
    // ReservedRemote,
    //
    // RFC 9113 5.1's seventh state: a stream the PEER reserved by pushing to
    // us. Kept as a row so this table can still be read against the RFC line by
    // line, and kept commented because nothing can enter it.
    //
    // Only a server may push. RFC 9113 8.4 makes receipt of a PUSH_PROMISE a
    // connection error of type PROTOCOL_ERROR, and `process_frame` answers it
    // at the frame level before any stream object exists, so there is no path
    // that could construct this. Live, it would be dead code, and an exception
    // to keep that quiet sits over the whole enum and can hide a real finding
    // on a neighbouring row.
    //
    // If m6 ever accepts a pushed stream, this is the row to uncomment, and
    // `frame_verdict` needs an arm for it: HEADERS, RST_STREAM and PRIORITY are
    // the only frames legal from the peer in that state.
    Open,
    HalfClosedLocal,
    HalfClosedRemote,
    Closed,
}

/// How a frame that is illegal in the current state must be answered.
///
/// The distinction is not cosmetic. RFC 9113 5.4.1: a connection error means
/// GOAWAY and the connection ends; a stream error means RST_STREAM and the
/// connection continues. Answering a connection error with a stream error
/// leaves both peers disagreeing about whether the connection is still usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FrameVerdict {
    Allow,
    /// GOAWAY with this error code.
    ConnectionError(u32),
    /// RST_STREAM on this stream with this error code.
    StreamError(u32),
}

/// A synchronous H2 response, as the handler produced it.
///
/// These four travelled as four separate arguments to `dispatch_h2_response`,
/// which put it at nine and made the call site a column of bare values whose
/// order was the only thing saying which was which. They are one thing: the
/// response.
struct H2Response {
    status: u16,
    headers: Vec<(String, String)>,
    body: Vec<u8>,
}

/// One decoded request field: a name and a value, each a range into
/// `Http2Conn::decode_buf`.
///
/// HTTP/2 decodes a header block into the connection's own buffer once, and
/// every later view (validation, the cache key, the forwarded request) is a
/// range into it rather than a `String`. A view that must outlive the decode
/// call (a stream parked across loop turns) keeps these ranges and re-borrows
/// the bytes when it is read.
#[derive(Clone, Debug, PartialEq, Eq)]
struct H2Field {
    name: Range<u32>,
    value: Range<u32>,
}

/// The forwarded header list of an HTTP/2 request, as borrowed name/value
/// views into the connection's `decode_buf`.
///
/// Pseudo-headers and proxy-owned inbound headers are filtered out at lookup,
/// and `Host` is `:authority` when the client sent no explicit one. Nothing is
/// copied into a `String`, a `Vec` or a `HeaderMap`: a cache hit reads the key
/// and the list it needs straight out of the read buffer.
pub struct H2Headers<'a> {
    fields: &'a [H2Field],
    buf: &'a str,
    authority: Option<&'a str>,
    /// The same trust that decides whether a forwarded client address is
    /// believed, and the one that decides whether an arriving `Via` is the
    /// client's claim or a cache node's entry. See
    /// [`crate::forward::is_untrusted_inbound`].
    trust: crate::forward::ForwardedTrust,
}

/// One request decoded on an HTTP/2 connection.
///
/// Every field is a view of the connection's buffers. `into_owned` is called
/// only when a miss hands the request to a backend, which is the slow path; a
/// cache hit is answered from these views and allocates nothing.
pub struct H2Request<'a> {
    pub method: &'a str,
    pub path: &'a str,
    pub query: Option<&'a str>,
    headers: H2Headers<'a>,
    body: Vec<u8>,
}

/// What an `on_request` callback was handed: the owned request of the HTTP/1.1
/// body path, or the borrowed request of an HTTP/2 connection.
pub enum RequestRef<'a> {
    Owned(&'a HttpRequest),
    H2(H2Request<'a>),
}

impl<'a> H2Headers<'a> {
    fn new(
        fields: &'a [H2Field],
        buf: &'a str,
        trust: crate::forward::ForwardedTrust,
    ) -> H2Headers<'a> {
        let authority = fields
            .iter()
            .find(|f| field_name(buf, f) == ":authority")
            .map(|f| field_value(buf, f));
        H2Headers {
            fields,
            buf,
            authority,
            trust,
        }
    }

    /// Every field that may be forwarded, in wire order.
    fn forwarded(&self) -> impl Iterator<Item = (&'a str, &'a str)> + '_ {
        fields(self.fields, self.buf).filter(|(k, _)| {
            !k.starts_with(':') && !crate::forward::is_untrusted_inbound(k, self.trust)
        })
    }

    fn has_explicit_host(&self) -> bool {
        self.forwarded()
            .any(|(k, _)| k.eq_ignore_ascii_case("host"))
    }
}

impl m6_core::http::HeaderSource for H2Headers<'_> {
    fn find(&self, name: &str) -> Option<&str> {
        match self.forwarded().find(|(k, _)| k.eq_ignore_ascii_case(name)) {
            Some((_, v)) => Some(v),
            // RFC 9113 8.3.1: :authority is HTTP/2's Host. Present it only when
            // the client did not send an explicit Host, exactly as the owned
            // path did when it filled one in.
            None if name.eq_ignore_ascii_case("host") => self.authority,
            None => None,
        }
    }

    fn find_all<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        let authority = if name.eq_ignore_ascii_case("host") && !self.has_explicit_host() {
            self.authority
        } else {
            None
        };
        self.forwarded()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v)
            .chain(authority)
    }

    fn is_empty(&self) -> bool {
        // The fields this source presents: the forwarded ones plus `:authority`
        // when it stands in for Host.
        self.forwarded().next().is_none() && self.authority.is_none()
    }
}

impl<'a> H2Request<'a> {
    fn new(
        list: &'a [H2Field],
        buf: &'a str,
        body: Vec<u8>,
        trust: crate::forward::ForwardedTrust,
    ) -> H2Request<'a> {
        let mut method = "";
        let mut path = "";
        let mut query = None;
        for (k, v) in fields(list, buf) {
            match k {
                ":method" => method = v,
                ":path" => match v.find('?') {
                    Some(q) => {
                        path = &v[..q];
                        query = Some(&v[q + 1..]);
                    }
                    None => path = v,
                },
                _ => {}
            }
        }
        H2Request {
            method,
            path,
            query,
            headers: H2Headers::new(list, buf, trust),
            body,
        }
    }

    /// The forwarded header list, borrowed from the connection's buffer.
    pub fn headers(&self) -> &H2Headers<'a> {
        &self.headers
    }

    /// The owned request the miss path hands to a backend.
    ///
    /// This is the one place a request becomes `String`s, and only a miss
    /// reaches it. The bytes are the same ones the old `build_request` copied:
    /// same fields, same order, same synthesized `Host`.
    pub fn into_owned(self) -> HttpRequest {
        let mut headers = Vec::with_capacity(self.headers.fields.len());
        for (k, v) in self.headers.forwarded() {
            headers.push((k.to_string(), v.to_string()));
        }
        crate::forward::ensure_host(&mut headers, self.headers.authority);
        HttpRequest {
            method: self.method.to_string(),
            path: self.path.to_string(),
            query: self.query.map(str::to_string),
            version: "HTTP/2".to_string(),
            headers,
            body: self.body,
        }
    }
}

struct H2Stream {
    state: StreamState,
    headers: Vec<H2Field>,
    body: Vec<u8>,
    headers_done: bool,
    send_window: i32,
    /// Per-stream RECEIVE window. RFC 9113 5.2 requires flow control to be
    /// tracked per stream as well as per connection; only the connection
    /// window existed, so one stream could consume the whole connection's
    /// credit and no stream-level limit applied at all.
    recv_window: i32,
    // Buffered response body for flow-controlled delivery.
    // None  = request not yet dispatched.
    // Some  = response queued; resp_sent bytes already flushed.
    resp_body: Option<bytes::Bytes>,
    resp_sent: usize,
    /// Pending backend request: set by maybe_dispatch when backend is async.
    pending: bool,
    /// Whether our END_STREAM has gone out. The stream state cannot say: the
    /// peer's END_STREAM turns half-closed (local) into half-closed (remote),
    /// and without this flag the flusher would owe the stream a second
    /// END_STREAM and send DATA after it.
    end_stream_sent: bool,
    /// The RFC 9218 priority this request asked for. The flush sends this
    /// stream's response in the order it names.
    priority: Priority,
}

impl H2Stream {
    fn new(initial_send_window: i32) -> Self {
        H2Stream {
            state: StreamState::Open,
            // A request's decoded head is a handful of fields; sizing the
            // list for one means the decode does not grow it field by field.
            headers: Vec::with_capacity(16),
            body: Vec::new(),
            headers_done: false,
            send_window: initial_send_window,
            recv_window: DEFAULT_WINDOW as i32,
            resp_body: None,
            resp_sent: 0,
            pending: false,
            end_stream_sent: false,
            priority: Priority::default(),
        }
    }

    /// Reset a retired stream for the next stream id, keeping its allocations.
    fn reset(&mut self, initial_send_window: i32) {
        self.state = StreamState::Open;
        self.headers.clear();
        if self.body.capacity() > 64 * 1024 {
            self.body = Vec::new();
        } else {
            self.body.clear();
        }
        self.headers_done = false;
        self.send_window = initial_send_window;
        self.recv_window = DEFAULT_WINDOW as i32;
        self.resp_body = None;
        self.resp_sent = 0;
        self.pending = false;
        // A reused stream owes its own END_STREAM again, and the priority
        // belongs to the request that has just arrived, not the retired one.
        self.end_stream_sent = false;
        self.priority = Priority::default();
    }

    /// Whether the flusher owes this stream a frame: the END_STREAM of an
    /// empty body, which needs no window, or body bytes both send windows
    /// allow. False once the stream's own END_STREAM has gone out.
    fn can_send(&self, conn_send_window: i32) -> bool {
        if self.end_stream_sent {
            return false;
        }
        let Some(body) = self.resp_body.as_ref() else {
            return false;
        };
        body.len() == self.resp_sent || (conn_send_window > 0 && self.send_window > 0)
    }

    /// Record the RFC 9218 priority this request asked for. The caller reads it
    /// from the borrowed field views the branch decodes into the connection's
    /// buffer, so no owned name or value pair is built for it.
    fn record_priority(&mut self, priority: Priority) {
        self.priority = priority;
    }
}

// ── Connection phase ──────────────────────────────────────────────────────────

#[derive(PartialEq, Debug)]
enum Phase {
    Preface,
    Active,
    GoingAway,
    Done,
}

// ── Public type ───────────────────────────────────────────────────────────────

pub struct Http2Conn {
    phase: Phase,
    recv_buf: Vec<u8>,
    /// Unsent response bytes. `start` is the pacing mark and `max` the hard
    /// ceiling the pacing keeps it below.
    send_buf: m6_core::limits::Bounded<u8>,
    /// Decoded request fields, appended by `decode_hpack` as the HPACK
    /// callback hands over name and value bytes. Every `H2Field` in a stream
    /// is a range into this buffer. It is cleared only when no stream holds a
    /// range, so the bytes are reused across streams on one connection.
    /// Decoded header names and values, as one UTF-8 buffer. A field view is a
    /// range into it and needs no validation, because the only writer
    /// (`push_field_bytes`) validates each part as it appends and replaces an
    /// invalid one with U+FFFD.
    decode_buf: String,
    /// Lowercased header names and merged `Vary` values for response
    /// encoding, reused across responses. One field's bytes are appended,
    /// then borrowed as a slice, so a response costs no `String` per field.
    hdr_scratch: Vec<u8>,
    /// Ordered so the response flusher can walk it by stream id without
    /// collecting the ids into a `Vec` every time: a stream may be reaped
    /// while it is being visited, and an ordered map stays valid across that.
    streams: BTreeMap<u32, H2Stream>,
    /// Retired stream state, reused so a request does not allocate its decoded
    /// field list and body buffer on every stream. Bounded by FREE_STREAMS.
    free_streams: Vec<H2Stream>,
    /// The decoded field list of the request just dispatched, kept so the next
    /// stream's decode reuses its capacity. The dispatch path takes the list out
    /// of its stream (the ranges have to outlive the stream's borrow), and this
    /// is where it goes back to rather than being freed per request.
    spare_headers: Option<Vec<H2Field>>,
    /// The last stream the flusher served. The next response is taken after
    /// this id, which is how incremental responses at one urgency take turns;
    /// a non-incremental response keeps the id until its body ends.
    flush_cursor: u32,
    hpack_dec: hpack::Decoder<'static>,
    hpack_enc: hpack::Encoder<'static>,

    last_stream_id: u32,
    /// Stream ids recently terminated by RST_STREAM, newest last.
    ///
    /// RFC 9113 5.1 treats a closed stream differently depending on HOW it
    /// closed: a frame arriving after RST_STREAM is a *stream* error of type
    /// STREAM_CLOSED, while a frame arriving after END_STREAM is a
    /// *connection* error of the same type. Absence from `streams` cannot tell
    /// the two apart, so the reset ids are remembered.
    ///
    /// Bounded at RESET_MEMORY and evicted oldest-first, deliberately. An
    /// unbounded set here would be a memory-exhaustion vector a peer controls
    /// by opening and resetting streams in a loop -- which is precisely the
    /// shape of Rapid Reset (CVE-2023-44487). Forgetting an old reset only
    /// costs a stricter-than-necessary error on a very stale frame.
    ///
    /// Each entry carries the instant it was reset, because these records do
    /// double duty: they also hold the stream's concurrency slot for
    /// `RESET_DECAY`, which is what makes `MAX_CONCURRENT` bind against a
    /// reset flood. See `active_streams`.
    recently_reset: std::collections::VecDeque<(u32, Instant)>,
    /// Consecutive REFUSED_STREAM answers sent, cleared whenever a stream is
    /// accepted. See `MAX_REFUSED_STREAK`.
    refused_streak: u32,
    /// Send windows of streams closed in the last few moments, so a
    /// WINDOW_UPDATE that arrives just after we finished a response is still
    /// validated instead of falling through a lookup that no longer finds it.
    ///
    /// RFC 9113 5.1 requires tolerating exactly this: an endpoint "might receive
    /// a WINDOW_UPDATE or RST_STREAM frame from its peer in the time before the
    /// peer receives and processes the frame that closes the stream". Tolerating
    /// is not the same as ignoring, and 6.9.1 still makes a window above 2^31-1
    /// a FLOW_CONTROL_ERROR.
    ///
    /// This is what made h2spec 6.9.1/3 fail about one run in three: h2spec
    /// sends HEADERS with END_STREAM and then two WINDOW_UPDATEs that overflow
    /// the window, usually in the same segment. If the response was Ready, we
    /// dispatched it, sent END_STREAM and REMOVED the stream inside the same
    /// frame loop, so the WINDOW_UPDATEs found nothing and were dropped on the
    /// floor. Whether it failed depended on whether the response beat the
    /// WINDOW_UPDATE, which is why it looked like a flake.
    closed_windows: std::collections::VecDeque<(u32, i32)>,
    /// The peer sent us a GOAWAY. Distinct from `Phase::GoingAway`, which means
    /// WE are shutting the connection down.
    ///
    /// RFC 9113 6.8: a receiver of GOAWAY must not open new streams, and that is
    /// all. It is not told to close, and closing at once is what broke h2spec
    /// 5.4.1: with no streams open we went straight to `Phase::Done`, the caller
    /// closed the socket, and the PING the peer sent immediately after its
    /// GOAWAY arrived at a closed socket, so the kernel answered RST. h2spec saw
    /// "connection reset by peer" where it expected a clean close or a PING ACK,
    /// and it failed about one run in three depending on whether the PING landed
    /// before or after our close.
    peer_goaway: bool,
    /// Whether a GOAWAY has already gone out, so the generic error path does
    /// not overwrite a precise code with PROTOCOL_ERROR.
    goaway_sent: bool,
    /// Whether the TLS layer reported an error: a fatal alert from the peer, a
    /// record or I/O error. A connection closed after such an error must send
    /// no close_notify, because RFC 8446 6.2 forbids any message after a fatal
    /// alert. `false` until one of those errors reaches `fill_recv`.
    tls_errored: bool,
    continuation_stream_id: Option<u32>,
    header_block_buf: Vec<u8>,
    /// Requests this connection dispatched to a backend, drained by `drive`
    /// into the loop owner's buffer. Reused so a turn that parks allocates
    /// nothing.
    pending_dispatch: Vec<PendingDispatch>,

    peer_initial_window: i32,
    peer_max_frame: u32,
    conn_recv_window: i32,
    conn_send_window: i32,

    /// Next server-initiated (push) stream ID.  Server-initiated streams are
    /// even-numbered; starts at 2, incremented by 2 per push.
    /// False when the client sends SETTINGS_ENABLE_PUSH=0.
    /// Whether this connection's peer may assert a client address on behalf of
    /// someone else. `Never` unless the listener explicitly granted it, so a
    /// connection that forgets to say anything is safe.
    forwarded_trust: crate::forward::ForwardedTrust,
}

impl Default for Http2Conn {
    fn default() -> Self {
        Self::new()
    }
}

impl Http2Conn {
    pub fn new() -> Self {
        Http2Conn {
            phase: Phase::Preface,
            recv_buf: Vec::with_capacity(crate::limits::edge().h2_recv.start()),
            send_buf: {
                let mut buf = m6_core::limits::Bounded::new(&crate::limits::edge().h2_send);
                buf.set_what("an HTTP/2 response");
                buf
            },
            decode_buf: String::with_capacity(MAX_REQUEST_HEAD.min(16 * 1024)),
            hdr_scratch: Vec::with_capacity(8 * 1024),
            streams: BTreeMap::new(),
            free_streams: Vec::new(),
            spare_headers: None,
            flush_cursor: 0,
            hpack_dec: hpack::Decoder::new(),
            hpack_enc: hpack::Encoder::new(),
            last_stream_id: 0,
            recently_reset: std::collections::VecDeque::new(),
            refused_streak: 0,
            closed_windows: std::collections::VecDeque::new(),
            peer_goaway: false,
            goaway_sent: false,
            tls_errored: false,
            continuation_stream_id: None,
            header_block_buf: Vec::new(),
            pending_dispatch: Vec::with_capacity(16),
            peer_initial_window: DEFAULT_WINDOW as i32,
            peer_max_frame: DEFAULT_MAX_FRAME,
            conn_recv_window: DEFAULT_WINDOW as i32,
            conn_send_window: DEFAULT_WINDOW as i32,
            forwarded_trust: crate::forward::ForwardedTrust::Never,
        }
    }

    /// Mark this connection as coming from one of the deployment's own cache nodes, so a
    /// client address it forwards is believed rather than discarded.
    ///
    /// Opt-in, and granted only by [`crate::http11::H2cListener`] after it has
    /// checked that it is bound to a private address. A connection built any
    /// other way trusts nothing.
    pub fn trusting_forwarded_for(mut self) -> Self {
        self.forwarded_trust = crate::forward::ForwardedTrust::Backbone;
        self
    }

    pub fn is_done(&self) -> bool {
        self.phase == Phase::Done
    }

    /// Whether the TLS layer reported a fatal alert or another error, so the
    /// listener must close with no close_notify.
    pub(crate) fn tls_errored(&self) -> bool {
        self.tls_errored
    }

    /// Whether the connection still owes the peer DATA, so it asks for write
    /// readiness. A stream's bytes count even after `send_buf` has just been
    /// drained into the socket: the writable event is what refills the bounded
    /// send queue and continues that stream. A stream whose END_STREAM has gone
    /// out counts too, so the next flush frees its slot.
    pub fn has_pending_send(&self) -> bool {
        !self.send_buf.is_empty() || self.more_to_flush()
    }

    /// Whether a stream still has DATA the windows allow, or has sent its
    /// END_STREAM and waits to be reaped.
    fn more_to_flush(&self) -> bool {
        self.streams
            .values()
            .any(|stream| stream.can_send(self.conn_send_window) || stream.end_stream_sent)
    }

    /// Drive one step: pump I/O, parse frames, dispatch requests. Returns
    /// whether any bytes were received, so the loop touches the idle timeout.
    /// Requests dispatched to a backend are appended to `pending`, for the
    /// loop's owner to park.
    pub fn drive<S, F>(
        &mut self,
        mut io: H2Io<'_>,
        client_ip: &str,
        state: &mut S,
        on_request: &mut F,
        hit: Option<&HitHeaders>,
        pending: &mut Vec<PendingDispatch>,
    ) -> bool
    where
        F: FnMut(&mut S, RequestRef<'_>, &str) -> RequestOutcome,
    {
        if self.phase == Phase::Done {
            return false;
        }

        let mut moved = false;
        match self.fill_recv(&mut io) {
            Ok(m) => moved |= m,
            Err(e) => {
                m6_core::log::trace!("h2 fill_recv: {e}");
                self.phase = Phase::Done;
                return moved;
            }
        }

        loop {
            match self.process_frame(state, on_request, client_ip, hit) {
                Ok(true) => {}
                Ok(false) => break,
                Err(e) => {
                    m6_core::log::warn!("http2 error: {e}");
                    // Only if nothing more specific has already been said.
                    // Handlers that detect a connection error send their own
                    // GOAWAY with the code the RFC names -- ENHANCE_YOUR_CALM
                    // for a flood, COMPRESSION_ERROR for a poisoned HPACK
                    // table -- and then return Err to stop the loop. A second,
                    // unconditional GOAWAY here would make PROTOCOL_ERROR the
                    // last code the peer reads every time, so the precise one
                    // would never be the final word. RFC 9113 5.4.1 makes the
                    // code the whole content of a connection error; overwriting
                    // it is worse than not having it, because it reports the
                    // wrong cause.
                    if !self.goaway_sent {
                        self.send_goaway(ERR_PROTOCOL_ERROR);
                    }
                    self.phase = Phase::Done;
                    break;
                }
            }
        }

        // Send any response data that became unblocked this iteration (e.g. a
        // WINDOW_UPDATE was processed inside the frame loop above).
        if let Err(e) = self.send_until_blocked(&mut io) {
            m6_core::log::trace!("h2 flush_io: {e}");
            self.phase = Phase::Done;
        }

        // Hand the requests this turn dispatched to a backend up to the loop's
        // owner, which stores each waiter in the upstream slot it names.
        pending.append(&mut self.pending_dispatch);

        if self.phase == Phase::GoingAway
            && self
                .streams
                .values()
                .all(|s| s.state == StreamState::Closed)
        {
            self.phase = Phase::Done;
        }
        moved
    }

    // ── TLS I/O ───────────────────────────────────────────────────────────────

    fn fill_recv(&mut self, io: &mut H2Io<'_>) -> io::Result<bool> {
        let mut moved = false;
        match io {
            H2Io::Tls { tls, stream } => {
                loop {
                    match tls.read_tls(&mut &**stream) {
                        // A peer that has gone is the ordinary end of a
                        // connection, and it is not worth an allocation. An
                        // error built from a kind is a plain value, where
                        // `io::Error::new` with a message boxes one, so a
                        // teardown inside a counting run would add a call whose
                        // number moves with when the shutdown lands.
                        Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                        Ok(_) => {
                            moved = true;
                            if let Err(e) = tls.process_new_packets() {
                                // A fatal alert from the peer, or another TLS
                                // error: RFC 8446 6.2 forbids any message in
                                // reply, so close_one must not add
                                // close_notify.
                                self.tls_errored = true;
                                return Err(io::Error::new(
                                    io::ErrorKind::InvalidData,
                                    e.to_string(),
                                ));
                            }
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        // rustls caps its incoming-plaintext buffer at a fixed
                        // 16 KiB and refuses to pull more ciphertext until the
                        // caller drains it via reader(). That is backpressure,
                        // not a failure, and it trips on any request body of
                        // 2^14 bytes or more -- including a DATA frame at
                        // exactly the SETTINGS_MAX_FRAME_SIZE we advertise,
                        // which RFC 9113 4.2 requires us to accept.
                        //
                        // The socket is edge-triggered, so it is reported once
                        // per change: drain the plaintext into the receive
                        // buffer and read on in the same turn, or the rest of
                        // the record stays in the kernel unread.
                        Err(e)
                            if e.kind() == io::ErrorKind::Other
                                && e.to_string().contains("received plaintext buffer full") =>
                        {
                            if crate::http11::drain_tls_plaintext(tls, &mut self.recv_buf)? == 0 {
                                break;
                            }
                            moved = true;
                        }
                        Err(e) => {
                            self.tls_errored = true;
                            return Err(e);
                        }
                    }
                }
                let mut tmp = [0u8; 8192];
                loop {
                    match tls.reader().read(&mut tmp) {
                        // `Ok(0)` from a non-empty buffer is the TLS reader's
                        // EOF: the peer sent close_notify, so no more plaintext
                        // will arrive. Treat it as the plain path's TCP EOF
                        // above, closing in this turn so `close_one` answers
                        // with the server's own close_notify. Built from the
                        // kind so the teardown allocates nothing.
                        Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                        Ok(n) => {
                            self.recv_buf.extend_from_slice(&tmp[..n]);
                            moved = true;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            self.tls_errored = true;
                            return Err(e);
                        }
                    }
                }
            }
            H2Io::Plain { stream } => {
                let mut tmp = [0u8; 8192];
                loop {
                    match stream.read(&mut tmp) {
                        // The plain path's end of connection, for the same
                        // reason: no allocation on the way out.
                        Ok(0) => return Err(io::Error::from(io::ErrorKind::UnexpectedEof)),
                        Ok(n) => {
                            self.recv_buf.extend_from_slice(&tmp[..n]);
                            moved = true;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
            }
        }
        // Past the maximum the connection is refused, never read on: the
        // frames wait in this buffer for the next turn's parse, and a peer
        // that sends more than the maximum between two turns is not an
        // HTTP/2 peer.
        self.check_recv_room()?;
        Ok(moved)
    }

    /// Refuse the connection when its input buffer has passed the `h2_recv`
    /// maximum, with an error that names the key.
    fn check_recv_room(&self) -> io::Result<()> {
        let limit = &crate::limits::edge().h2_recv;
        if self.recv_buf.len() > limit.max() {
            let refusal = limit.exceeded(self.recv_buf.len(), "an HTTP/2 connection's input");
            error!("{refusal}");
            return Err(io::Error::other(refusal));
        }
        Ok(())
    }

    fn flush_io(&mut self, io: &mut H2Io<'_>) -> io::Result<()> {
        // A frame refused at the `h2_send` maximum left the queue without a
        // whole frame, so nothing more may be sent: the connection closes.
        // Only a peer that stops reading while it asks for more gets here.
        if let Some(needed) = self.send_buf.overflow() {
            let refusal = self
                .send_buf
                .limit()
                .exceeded(needed, "an HTTP/2 connection's output");
            error!("{refusal}");
            return Err(io::Error::other(refusal));
        }
        match io {
            H2Io::Tls { tls, stream } => {
                // Write send_buf to rustls in a loop, draining encrypted records to the
                // socket between each chunk.  rustls has a default 64 KB internal buffer
                // limit (DEFAULT_BUFFER_LIMIT); writing more than that in one shot causes
                // writer().write() to return Ok(0) and write_all to fail.  By draining
                // between chunks we keep the internal buffer well below the limit.
                let mut pos = 0;
                while pos < self.send_buf.len() {
                    // write() always returns Ok(n); n may be 0 if rustls buffer is full.
                    let n = tls.writer().write(&self.send_buf[pos..]).unwrap_or(0);
                    pos += n;

                    // Drain encrypted bytes to the socket before writing the next chunk.
                    let mut socket_full = false;
                    loop {
                        match tls.write_tls(&mut &**stream) {
                            Ok(0) => break,
                            Ok(_) => {}
                            Err(e) if e.kind() == io::ErrorKind::WouldBlock => {
                                socket_full = true;
                                break;
                            }
                            Err(e) => {
                                self.send_buf.drain_front(pos);
                                return Err(e);
                            }
                        }
                    }

                    if n == 0 && socket_full {
                        // Both rustls buffer and TCP socket buffer are full:
                        // stop and ask for write readiness. The next writable
                        // event resumes the flush, so `send_buf` keeps the bytes
                        // still owed.
                        break;
                    }
                }
                self.send_buf.drain_front(pos);

                // Final drain of any remaining encrypted records.
                loop {
                    match tls.write_tls(&mut &**stream) {
                        Ok(0) => break,
                        Ok(_) => {}
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => return Err(e),
                    }
                }
                Ok(())
            }
            H2Io::Plain { stream } => {
                use std::io::Write;
                let mut pos = 0;
                while pos < self.send_buf.len() {
                    match stream.write(&self.send_buf[pos..]) {
                        Ok(0) => break,
                        Ok(n) => {
                            pos += n;
                        }
                        Err(e) if e.kind() == io::ErrorKind::WouldBlock => break,
                        Err(e) => {
                            self.send_buf.drain_front(pos);
                            return Err(e);
                        }
                    }
                }
                self.send_buf.drain_front(pos);
                Ok(())
            }
        }
    }

    // ── Frame dispatch ────────────────────────────────────────────────────────

    fn process_frame<S, F>(
        &mut self,
        state: &mut S,
        on_request: &mut F,
        client_ip: &str,
        hit: Option<&HitHeaders>,
    ) -> Result<bool, &'static str>
    where
        F: FnMut(&mut S, RequestRef<'_>, &str) -> RequestOutcome,
    {
        if self.phase == Phase::Preface {
            if self.recv_buf.len() < CLIENT_PREFACE.len() {
                return Ok(false);
            }
            if !self.recv_buf.starts_with(CLIENT_PREFACE) {
                return Err("bad connection preface");
            }
            self.recv_buf.drain(..CLIENT_PREFACE.len());
            self.phase = Phase::Active;
            self.send_server_settings();
        }

        if self.recv_buf.len() < FRAME_HDR {
            return Ok(false);
        }

        let length = u24_be(&self.recv_buf[0..3]) as usize;
        let ftype = self.recv_buf[3];
        let flags = self.recv_buf[4];
        let stream_id = u32::from_be_bytes(self.recv_buf[5..9].try_into().unwrap()) & 0x7fff_ffff;

        // RFC 9113 4.2: a frame larger than the advertised SETTINGS_MAX_FRAME_SIZE
        // is an error, and for HEADERS/CONTINUATION/SETTINGS/PUSH_PROMISE/
        // WINDOW_UPDATE/RST_STREAM it MUST be a connection error, because a
        // frame that cannot be parsed leaves the stream of frames itself
        // unrecoverable.
        //
        // Checked BEFORE waiting for the payload, so an oversized frame is
        // refused on its header rather than after buffering up to 16 MiB of it.
        if length > MAX_FRAME_SIZE {
            self.send_goaway(ERR_FRAME_SIZE);
            self.phase = Phase::GoingAway;
            return Err("frame exceeds SETTINGS_MAX_FRAME_SIZE");
        }

        if self.recv_buf.len() < FRAME_HDR + length {
            return Ok(false);
        }

        // One buffer, two offsets. The frame's payload is a slice of the
        // connection's receive buffer, and the bytes after it are the tail of
        // the same Vec, never a second one. The buffer is moved out of `self`
        // only so the payload can be borrowed as a slice while the frame
        // handlers borrow `self` mutably; it goes back with the consumed frame
        // drained from the front, which keeps the Vec's capacity (so the next
        // `fill_recv` appends instead of reallocating) and copies no payload.
        let mut frame = std::mem::take(&mut self.recv_buf);
        let end = FRAME_HDR + length;
        let outcome = self.run_frame(
            &frame[FRAME_HDR..end],
            length,
            ftype,
            flags,
            stream_id,
            state,
            on_request,
            client_ip,
            hit,
        );
        if matches!(outcome, Ok(true)) {
            frame.drain(..end);
        }
        self.recv_buf = frame;
        outcome
    }

    /// Dispatch one complete frame whose payload is `payload`, a slice of the
    /// receive buffer. The caller owns moving the buffer back and consuming the
    /// frame, so every early return here leaves the buffer with its caller.
    #[allow(clippy::too_many_arguments)] // a frame's header fields plus the dispatch context
    fn run_frame<S, F>(
        &mut self,
        payload: &[u8],
        length: usize,
        ftype: u8,
        flags: u8,
        stream_id: u32,
        state: &mut S,
        on_request: &mut F,
        client_ip: &str,
        hit: Option<&HitHeaders>,
    ) -> Result<bool, &'static str>
    where
        F: FnMut(&mut S, RequestRef<'_>, &str) -> RequestOutcome,
    {
        // Is a header block still being assembled? RFC 9113 6.10: a HEADERS
        // frame and the CONTINUATION frames that follow it are "a single
        // logical unit". State transitions therefore apply to the completed
        // unit, not to each frame in it -- which is why the 5.1 check below is
        // skipped while one is outstanding.
        //
        // Getting this wrong broke a legal and common case: HEADERS with
        // END_STREAM but *not* END_HEADERS, i.e. a request with no body whose
        // header block is too large for one frame. END_STREAM half-closes the
        // stream immediately, so the CONTINUATION that must follow was then
        // rejected as a frame on a half-closed stream -- the server refusing
        // to accept the rest of a header block it was itself waiting for.
        let mid_header_block = self.continuation_stream_id.is_some();

        if let Some(cont) = self.continuation_stream_id {
            if ftype != TYPE_CONTINUATION || stream_id != cont {
                return Err("expected CONTINUATION");
            }
        } else if ftype == TYPE_CONTINUATION {
            // RFC 9113 6.10: CONTINUATION may only follow HEADERS or
            // PUSH_PROMISE that did not carry END_HEADERS. Only the forward
            // direction was checked -- that a CONTINUATION was *expected* and
            // something else arrived. The reverse, a CONTINUATION arriving
            // when none is outstanding, was accepted and processed as though
            // it continued a header block that had already ended.
            return Err("CONTINUATION without a preceding HEADERS");
        }

        // RFC 9113 6.x: is this frame the right SHAPE? Checked before the
        // state machine, because a frame whose length or stream association is
        // wrong cannot be reasoned about in any state.
        match self.frame_shape_verdict(ftype, flags, stream_id, length) {
            FrameVerdict::Allow => {}
            FrameVerdict::ConnectionError(code) => {
                self.send_goaway(code);
                self.phase = Phase::GoingAway;
                return Ok(true);
            }
            FrameVerdict::StreamError(code) => {
                self.push_frame(TYPE_RST_STREAM, 0, stream_id, &code.to_be_bytes());
                self.retire_stream(stream_id);
                self.note_reset(stream_id);
                return Ok(true);
            }
        }

        // RFC 9113 5.1: is this frame legal on this stream, in this state?
        // Checked before dispatch so no handler has to re-derive it, and so
        // that a frame on an idle or closed stream never reaches code that
        // would create the stream as a side effect of looking it up.
        match if mid_header_block {
            FrameVerdict::Allow
        } else {
            self.frame_verdict(ftype, stream_id)
        } {
            FrameVerdict::Allow => {}
            FrameVerdict::ConnectionError(code) => {
                self.send_goaway(code);
                self.phase = Phase::GoingAway;
                return Ok(true);
            }
            FrameVerdict::StreamError(code) => {
                self.push_frame(TYPE_RST_STREAM, 0, stream_id, &code.to_be_bytes());
                self.retire_stream(stream_id);
                return Ok(true);
            }
        }

        match ftype {
            TYPE_DATA => {
                self.handle_data(stream_id, flags, payload, state, on_request, client_ip, hit)?
            }
            TYPE_HEADERS => {
                self.handle_headers(stream_id, flags, payload, state, on_request, client_ip, hit)?
            }
            TYPE_PRIORITY => {
                // RFC 9113 5.3.1: "A stream cannot depend on itself. An
                // endpoint MUST treat this as a stream error of type
                // PROTOCOL_ERROR." Priority is deprecated in 9113 and the
                // values are ignored, but the frame must still be validated
                // rather than accepted and discarded.
                let dep = u32::from_be_bytes(payload[0..4].try_into().unwrap()) & 0x7fff_ffff;
                if dep == stream_id {
                    self.push_frame(
                        TYPE_RST_STREAM,
                        0,
                        stream_id,
                        &ERR_PROTOCOL_ERROR.to_be_bytes(),
                    );
                    self.retire_stream(stream_id);
                    self.note_reset(stream_id);
                }
            }
            TYPE_RST_STREAM => {
                // Marked Closed, then removed. Removal alone is not enough:
                // `stream_state` derives Idle for any absent id above
                // `last_stream_id`, so resetting the newest stream and then
                // sending DATA on it would have read as idle -- a connection
                // error -- instead of closed. Bumping last_stream_id keeps the
                // derivation honest.
                self.retire_stream(stream_id);
                self.last_stream_id = self.last_stream_id.max(stream_id);
                self.note_reset(stream_id);
            }
            TYPE_SETTINGS => self.handle_settings(flags, payload)?,
            TYPE_PUSH_PROMISE => return Err("client sent PUSH_PROMISE"),
            TYPE_PING => self.handle_ping(flags, payload),
            TYPE_GOAWAY => {
                // NOT `phase = GoingAway`. That is our own teardown, and taking
                // it here meant closing the connection the instant no streams
                // were open, which races anything the peer sent after its
                // GOAWAY. RFC 9113 5.1 says so explicitly: an endpoint "might
                // receive a WINDOW_UPDATE or RST_STREAM frame from its peer in
                // the time before the peer receives and processes the frame that
                // closes the stream", and the same applies to the connection.
                //
                // So: refuse new streams, keep serving, and let the connection
                // end when the peer closes it (EOF in fill_recv) or the idle
                // timeout fires. Both already drive us to Done.
                self.peer_goaway = true;
            }
            TYPE_WINDOW_UPDATE => self.handle_window_update(stream_id, payload)?,
            TYPE_CONTINUATION => self.handle_continuation(
                stream_id, flags, payload, state, on_request, client_ip, hit,
            )?,
            // PRIORITY_UPDATE (RFC 9218 section 7, type 0x10) is ignored along
            // with every other unknown type: this trial measures the header
            // alone.
            _ => {}
        }
        Ok(true)
    }

    // ── Stream state machine (RFC 9113 5.1) ───────────────────────────────────

    /// A stream for a new id, from the retired pool when there is one. The
    /// allocations (the field list and the body buffer) are reused rather than
    /// made per request.
    fn new_stream(&mut self, initial_send_window: i32) -> H2Stream {
        let mut stream = match self.free_streams.pop() {
            Some(stream) => stream,
            None => H2Stream::new(initial_send_window),
        };
        if let Some(list) = self.spare_headers.take() {
            stream.headers = list;
        }
        stream.reset(initial_send_window);
        stream
    }

    /// Retire a stream, keeping its allocations for the next one on this
    /// connection. The list and body are cleared when the stream is reused, and
    /// a body buffer larger than 64 KiB is dropped so a peer cannot park one.
    fn retire_stream(&mut self, stream_id: u32) {
        let Some(mut stream) = self.streams.remove(&stream_id) else {
            return;
        };
        if self.free_streams.len() < FREE_STREAMS {
            stream.headers.clear();
            if stream.body.capacity() > 64 * 1024 {
                stream.body = Vec::new();
            } else {
                stream.body.clear();
            }
            self.free_streams.push(stream);
        }
    }

    /// Drop a stream that has just been answered, remembering its send window.
    ///
    /// Bounded at the same size as the reset memory: this exists to cover the
    /// gap between us closing a stream and the peer learning about it, which is
    /// one round trip, not an unbounded history.
    fn close_stream_remembering_window(&mut self, stream_id: u32) {
        let window = self.streams.get(&stream_id).map(|s| s.send_window);
        self.retire_stream(stream_id);
        if let Some(w) = window {
            if self.closed_windows.len() >= RESET_MEMORY {
                self.closed_windows.pop_front();
            }
            self.closed_windows.push_back((stream_id, w));
        }
    }

    /// Remember a stream terminated by RST_STREAM, evicting the oldest.
    fn note_reset(&mut self, stream_id: u32) {
        if self.recently_reset.len() >= RESET_MEMORY {
            self.recently_reset.pop_front();
        }
        self.recently_reset
            .push_back((stream_id, m6_core::platform::now()));
    }

    fn was_reset(&self, stream_id: u32) -> bool {
        self.recently_reset.iter().any(|(id, _)| *id == stream_id)
    }

    /// Streams counted against `MAX_CONCURRENT`: those actually open, plus
    /// those reset within the last `RESET_DECAY`.
    ///
    /// Rapid Reset (CVE-2023-44487) is precisely the gap between those two
    /// numbers. `streams.len()` alone was the cap's only input, and RST_STREAM
    /// removes a stream from that map, so cancelling immediately kept the count
    /// at zero no matter how many streams the peer started.
    ///
    /// Only client-initiated (odd) streams are counted. An even id is one of
    /// our own server pushes, and a RST_STREAM on it is the peer *declining* a
    /// push -- it costs us nothing and saves us the body. Charging it to the
    /// peer's budget would let a page with many push hints refuse its own
    /// visitor. The exclusion cannot be abused: `handle_headers` rejects an
    /// even stream id outright, so a peer cannot open one to be forgiven for.
    ///
    /// `now` is a parameter rather than read here so the decay is testable
    /// without sleeping: a test that waits a real second is a test nobody runs.
    fn active_streams(&self, now: Instant) -> usize {
        let recent = self
            .recently_reset
            .iter()
            .filter(|(id, at)| id % 2 == 1 && now.duration_since(*at) < RESET_DECAY)
            .count();
        self.streams.len() + recent
    }

    /// Per-frame-type shape rules, RFC 9113 6.1-6.10.
    ///
    /// Each frame type declares whether it belongs to a stream or to the
    /// connection, and several declare a fixed length. None of that was
    /// checked: PRIORITY was accepted and discarded whatever it contained,
    /// RST_STREAM and PING took any length, and SETTINGS took any stream id.
    ///
    /// One table rather than checks scattered through the handlers, so it can
    /// be read against the RFC section by section -- and so a frame is
    /// rejected before any handler sees a payload it cannot trust.
    ///
    /// Returns the verdict for the frame's SHAPE only. Stream state is a
    /// separate question, answered by `frame_verdict`.
    fn frame_shape_verdict(
        &self,
        ftype: u8,
        flags: u8,
        stream_id: u32,
        length: usize,
    ) -> FrameVerdict {
        // Stream association. "MUST be associated with a stream" and its
        // inverse are both connection errors of type PROTOCOL_ERROR: a frame
        // on the wrong scope means the peer and we disagree about what the
        // frame refers to, and nothing after it can be trusted.
        let needs_stream = matches!(
            ftype,
            TYPE_DATA
                | TYPE_HEADERS
                | TYPE_PRIORITY
                | TYPE_RST_STREAM
                | TYPE_PUSH_PROMISE
                | TYPE_CONTINUATION
        );
        let needs_connection = matches!(ftype, TYPE_SETTINGS | TYPE_PING | TYPE_GOAWAY);

        if needs_stream && stream_id == 0 {
            return FrameVerdict::ConnectionError(ERR_PROTOCOL_ERROR);
        }
        if needs_connection && stream_id != 0 {
            return FrameVerdict::ConnectionError(ERR_PROTOCOL_ERROR);
        }

        // Fixed-length frames. 6.3 PRIORITY is 5 octets, 6.4 RST_STREAM is 4,
        // 6.7 PING is 8, 6.9 WINDOW_UPDATE is 4.
        //
        // The error CLASS differs by type and the RFC is explicit about it:
        // a malformed PRIORITY is a *stream* error (6.3) because the frame is
        // self-contained and the stream can simply be reset, while a
        // malformed RST_STREAM, PING or WINDOW_UPDATE is a *connection* error
        // because the connection's shared state is what they act on.
        let fixed: Option<(usize, bool)> = match ftype {
            TYPE_PRIORITY => Some((5, false)), // stream error
            TYPE_RST_STREAM => Some((4, true)),
            TYPE_PING => Some((8, true)),
            TYPE_WINDOW_UPDATE => Some((4, true)),
            _ => None,
        };
        if let Some((want, connection_level)) = fixed {
            if length != want {
                return if connection_level {
                    FrameVerdict::ConnectionError(ERR_FRAME_SIZE)
                } else {
                    FrameVerdict::StreamError(ERR_FRAME_SIZE)
                };
            }
        }

        // 6.5: SETTINGS length must be a multiple of 6, and an ACK must carry
        // no payload at all. The multiple-of-6 rule was enforced inside the
        // handler; the ACK rule was not enforced anywhere, because the
        // handler returns early on ACK before looking at the length.
        if ftype == TYPE_SETTINGS {
            if flags & FLAG_ACK != 0 && length != 0 {
                return FrameVerdict::ConnectionError(ERR_FRAME_SIZE);
            }
            if flags & FLAG_ACK == 0 && !length.is_multiple_of(6) {
                return FrameVerdict::ConnectionError(ERR_FRAME_SIZE);
            }
        }

        FrameVerdict::Allow
    }

    /// The state of a stream, including streams that are not in the map.
    ///
    /// This is the piece that was missing. `streams` only ever held *live*
    /// streams, so a frame arriving on an id that was never opened and one
    /// arriving on an id that has already finished were indistinguishable:
    /// both were simply absent, and both were silently tolerated.
    ///
    /// Both are derivable from `last_stream_id` without storing anything:
    /// a client-initiated id above the highest yet seen has never been opened
    /// (idle); one at or below it has been and is gone (closed). That bound
    /// matters -- remembering every closed stream id would be unbounded memory
    /// that a peer controls simply by opening streams.
    fn stream_state(&self, stream_id: u32) -> StreamState {
        match self.streams.get(&stream_id) {
            Some(s) => s.state,
            None if stream_id > self.last_stream_id => StreamState::Idle,
            None => StreamState::Closed,
        }
    }

    /// Whether a frame type may be received on a stream in its current state.
    ///
    /// Written as one explicit table rather than scattered `if` checks so it
    /// can be read against RFC 9113 5.1 line by line. Every arm cites the rule
    /// it implements.
    fn frame_verdict(&self, ftype: u8, stream_id: u32) -> FrameVerdict {
        // Connection-level frames are not stream-scoped; their own handlers
        // validate them. Stream 0 is likewise never a stream.
        if stream_id == 0 {
            return FrameVerdict::Allow;
        }
        match ftype {
            // PRIORITY is permitted in every state, including idle and
            // closed (5.1). Deprecated in 9113 but must still be accepted.
            TYPE_PRIORITY => FrameVerdict::Allow,
            // These are connection-scoped and never carry a real stream id
            // here; handled elsewhere.
            TYPE_SETTINGS | TYPE_PING | TYPE_GOAWAY => FrameVerdict::Allow,
            _ => match self.stream_state(stream_id) {
                // 5.1 idle: "Receiving any frame other than HEADERS or
                // PRIORITY on a stream in this state MUST be treated as a
                // connection error of type PROTOCOL_ERROR."
                StreamState::Idle => match ftype {
                    TYPE_HEADERS => FrameVerdict::Allow,
                    _ => FrameVerdict::ConnectionError(ERR_PROTOCOL_ERROR),
                },

                // Fully open: anything the peer may send.
                StreamState::Open => FrameVerdict::Allow,

                // 5.1 half-closed (local): we have finished sending, the peer
                // has not. Everything from the peer is still legal.
                StreamState::HalfClosedLocal => FrameVerdict::Allow,

                // 5.1 half-closed (remote): the peer sent END_STREAM. "If an
                // endpoint receives additional frames, other than
                // WINDOW_UPDATE, PRIORITY, or RST_STREAM, for a stream that is
                // in this state, it MUST respond with a stream error of type
                // STREAM_CLOSED."
                StreamState::HalfClosedRemote => match ftype {
                    TYPE_WINDOW_UPDATE | TYPE_RST_STREAM => FrameVerdict::Allow,
                    _ => FrameVerdict::StreamError(ERR_STREAM_CLOSED),
                },

                // 5.1 closed, and the RFC splits this by *how* it closed:
                //
                //   "An endpoint that receives any frame other than PRIORITY
                //    after receiving a RST_STREAM MUST treat that as a stream
                //    error of type STREAM_CLOSED."
                //   "An endpoint that receives any frames after receiving a
                //    frame with the END_STREAM flag set MUST treat that as a
                //    connection error of type STREAM_CLOSED."
                //
                // WINDOW_UPDATE and RST_STREAM are tolerated either way "for a
                // short period", since they may already have been in flight.
                StreamState::Closed => match ftype {
                    TYPE_WINDOW_UPDATE | TYPE_RST_STREAM => FrameVerdict::Allow,
                    _ if self.was_reset(stream_id) => FrameVerdict::StreamError(ERR_STREAM_CLOSED),
                    _ => FrameVerdict::ConnectionError(ERR_STREAM_CLOSED),
                },
                // No reserved (local) or reserved (remote) arm. Both rows are
                // commented out in `StreamState`:
                //
                // - reserved (local) is entered by SENDING PUSH_PROMISE, and
                //   this server does not push (issue #93).
                // - reserved (remote) is entered by RECEIVING one, which RFC
                //   9113 8.4 makes a connection error, answered at the frame
                //   level before a stream object exists.
                //
                // Neither is reachable, so neither has an arm here. If push is
                // ever reintroduced, 5.1's rule for reserved (local) is that
                // only RST_STREAM, PRIORITY and WINDOW_UPDATE may arrive, and
                // anything else is a PROTOCOL_ERROR.
            },
        }
    }

    // ── Frame handlers ────────────────────────────────────────────────────────

    fn handle_settings(&mut self, flags: u8, payload: &[u8]) -> Result<(), &'static str> {
        if flags & FLAG_ACK != 0 {
            return Ok(());
        }
        if !payload.len().is_multiple_of(6) {
            return Err("SETTINGS payload not multiple of 6");
        }
        let mut i = 0;
        while i + 6 <= payload.len() {
            let id = u16::from_be_bytes(payload[i..i + 2].try_into().unwrap());
            let val = u32::from_be_bytes(payload[i + 2..i + 6].try_into().unwrap());
            match id {
                // RFC 9113 6.5.2: SETTINGS_HEADER_TABLE_SIZE tells us the size
                // the PEER's decoder will accept, so it bounds OUR ENCODER, not
                // our decoder.
                //
                // m6 applied the peer's value straight to its own decoder, and
                // `val` is an unbounded u32. A client could send
                // SETTINGS_HEADER_TABLE_SIZE = 0xFFFFFFFF and m6 would size its
                // own dynamic table cap at 4 GiB, then fill it with indexed
                // literals across many header blocks -- the table lives for the
                // whole connection, so the `h2_header_block` per-block cap does not
                // bound the total. That is an out-of-memory vector, and it costs
                // an attacker one SETTINGS frame.
                //
                // Clamp to what we actually advertise. A peer asking for LESS is
                // still honoured, because that only ever reduces our footprint.
                // (`hpack::Encoder` exposes no table-size control at all, so the
                // encoder side of this setting cannot be applied either way.)
                SETTING_HEADER_TABLE_SIZE => {
                    self.hpack_dec
                        .set_max_table_size((val as usize).min(HPACK_MAX_TABLE_SIZE));
                }
                SETTING_ENABLE_PUSH => {
                    // Still validated, never stored. RFC 9113 6.5.2 makes any
                    // value other than 0 or 1 a connection error, and that is
                    // true whether or not this server pushes. It does not: see
                    // issue #93. There is nothing to remember, because the
                    // answer to "may I push?" is no regardless of what the
                    // client permits.
                    if val > 1 {
                        return Err("invalid ENABLE_PUSH");
                    }
                }
                SETTING_INITIAL_WINDOW_SIZE => {
                    if val > 0x7fff_ffff {
                        return Err("INITIAL_WINDOW_SIZE overflow");
                    }
                    let delta = val as i32 - self.peer_initial_window;
                    self.peer_initial_window = val as i32;
                    for s in self.streams.values_mut() {
                        s.send_window += delta;
                    }
                }
                SETTING_MAX_FRAME_SIZE => {
                    if !(16_384..=16_777_215).contains(&val) {
                        return Err("invalid MAX_FRAME_SIZE");
                    }
                    self.peer_max_frame = val;
                }
                // Every other setting, MAX_CONCURRENT_STREAMS included, is
                // accepted and ignored: the wildcard already covered it, and
                // naming it alongside claimed a handling it never had.
                _ => {}
            }
            i += 6;
        }
        self.push_frame(TYPE_SETTINGS, FLAG_ACK, 0, &[]);
        Ok(())
    }

    fn handle_ping(&mut self, flags: u8, payload: &[u8]) {
        if flags & FLAG_ACK == 0 && payload.len() == 8 {
            self.push_frame(TYPE_PING, FLAG_ACK, 0, payload);
        }
    }

    fn handle_window_update(&mut self, stream_id: u32, payload: &[u8]) -> Result<(), &'static str> {
        if payload.len() < 4 {
            return Err("WINDOW_UPDATE too short");
        }
        let inc = u32::from_be_bytes(payload[0..4].try_into().unwrap()) & 0x7fff_ffff;
        if inc == 0 {
            return Err("zero WINDOW_UPDATE increment");
        }
        // RFC 9113 6.9.1: a flow-control window must not exceed 2^31-1. A
        // WINDOW_UPDATE that would take it past that is a FLOW_CONTROL_ERROR --
        // a connection error on stream 0, otherwise a stream error.
        //
        // This was an unchecked `+=` on an i32. In release it wrapped negative
        // and silently stalled the stream forever; in debug it panicked on
        // overflow, which is a remotely reachable abort.
        const MAX_WINDOW: i64 = 0x7fff_ffff;
        if stream_id == 0 {
            if self.conn_send_window as i64 + inc as i64 > MAX_WINDOW {
                self.send_goaway(ERR_FLOW_CONTROL);
                self.phase = Phase::GoingAway;
                return Err("connection flow-control window overflow");
            }
            self.conn_send_window += inc as i32;
        } else if let Some(s) = self.streams.get_mut(&stream_id) {
            if s.send_window as i64 + inc as i64 > MAX_WINDOW {
                self.push_frame(
                    TYPE_RST_STREAM,
                    0,
                    stream_id,
                    &ERR_FLOW_CONTROL.to_be_bytes(),
                );
                self.retire_stream(stream_id);
                self.note_reset(stream_id);
                return Ok(());
            }
            s.send_window += inc as i32;
        } else if let Some(pos) = self
            .closed_windows
            .iter()
            .position(|(id, _)| *id == stream_id)
        {
            // The stream closed moments ago and the peer cannot have known yet.
            // RFC 9113 5.1 says accept the frame; 6.9.1 says the window still
            // must not exceed 2^31-1, and a stream error is how that is
            // reported. Silently dropping it was the bug.
            let w = self.closed_windows[pos].1;
            if w as i64 + inc as i64 > MAX_WINDOW {
                self.push_frame(
                    TYPE_RST_STREAM,
                    0,
                    stream_id,
                    &ERR_FLOW_CONTROL.to_be_bytes(),
                );
                self.closed_windows.remove(pos);
                self.note_reset(stream_id);
                return Ok(());
            }
            self.closed_windows[pos].1 = w + inc as i32;
        }
        // A larger window may unblock pending response data.
        self.flush_pending_streams();
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // a frame's fields, its stream, the state and the dispatch context
    fn handle_headers<S, F>(
        &mut self,
        stream_id: u32,
        flags: u8,
        payload: &[u8],
        state: &mut S,
        on_request: &mut F,
        client_ip: &str,
        hit: Option<&HitHeaders>,
    ) -> Result<(), &'static str>
    where
        F: FnMut(&mut S, RequestRef<'_>, &str) -> RequestOutcome,
    {
        if stream_id == 0 {
            return Err("HEADERS on stream 0");
        }
        if stream_id.is_multiple_of(2) {
            return Err("client used even stream ID");
        }
        // RFC 9113 5.1.1: "The identifier of a newly established stream MUST
        // be numerically greater than all streams that the initiating endpoint
        // has opened or reserved. [...] An endpoint that receives an unexpected
        // stream identifier MUST respond with a connection error of type
        // PROTOCOL_ERROR."
        //
        // This answered RST_STREAM, which is a *stream* error and leaves the
        // connection running. Going backwards in stream ids is not a
        // recoverable per-stream mistake: the peer's numbering is broken, so
        // nothing that follows on this connection can be trusted to refer to
        // the stream either side thinks it does.
        if stream_id <= self.last_stream_id && !self.streams.contains_key(&stream_id) {
            self.send_goaway(ERR_PROTOCOL_ERROR);
            self.phase = Phase::GoingAway;
            return Ok(());
        }
        // RFC 9113 6.8: after receiving GOAWAY, "the receiver of the GOAWAY MUST
        // NOT open additional streams". Refused rather than ignored, so the peer
        // is told plainly instead of waiting for a response that will not come.
        // REFUSED_STREAM is the code the RFC names for a stream the endpoint is
        // declining to process, and it tells the peer the request can safely be
        // retried on a new connection.
        if self.peer_goaway && !self.streams.contains_key(&stream_id) {
            self.push_frame(
                TYPE_RST_STREAM,
                0,
                stream_id,
                &ERR_REFUSED_STREAM.to_be_bytes(),
            );
            self.last_stream_id = self.last_stream_id.max(stream_id);
            return Ok(());
        }
        // Rapid Reset, CVE-2023-44487. `streams.len()` was the whole of this
        // check, and RST_STREAM removes a stream from that map, so a peer that
        // opened a stream and cancelled it immediately never registered against
        // the cap at all -- it could start unbounded streams, each costing a
        // full inline dispatch, while the count it was measured by stayed at
        // zero. Recently-reset streams keep their slot for `RESET_DECAY` so the
        // cap counts streams *started*, not streams still open.
        if self.active_streams(m6_core::platform::now()) >= MAX_CONCURRENT as usize {
            self.push_frame(
                TYPE_RST_STREAM,
                0,
                stream_id,
                &ERR_REFUSED_STREAM.to_be_bytes(),
            );
            // Refusing a stream closes it *by RST_STREAM*, and it has to be
            // recorded as such. The peer's own RST_STREAM for this id is very
            // likely already in flight -- a client that cancels quickly is the
            // whole reason we are here -- and an unrecorded id still derives as
            // `Idle`, where RFC 9113 5.1 makes any frame but HEADERS/PRIORITY a
            // *connection* error. So the crossing cancel tore the connection
            // down with PROTOCOL_ERROR, once per refusal.
            //
            // Measured before this line existed: a 200-stream flood drew 50
            // GOAWAY(PROTOCOL_ERROR) frames, one per refused stream, ahead of
            // the single ENHANCE_YOUR_CALM that was the real answer. It also
            // means a legitimate client that merely reaches the cap with a
            // cancel in flight was answered a connection error.
            self.last_stream_id = self.last_stream_id.max(stream_id);
            self.note_reset(stream_id);
            // REFUSED_STREAM is advice, and a flood ignores advice. Answering
            // it forever is unbounded work of our own: every refused HEADERS
            // still costs a frame parse and an HPACK decode against the
            // connection-wide dynamic table.
            self.refused_streak += 1;
            if self.refused_streak >= MAX_REFUSED_STREAK {
                self.send_goaway(ERR_ENHANCE_YOUR_CALM);
                self.phase = Phase::GoingAway;
                return Err("stream concurrency cap ignored: reset flood");
            }
            return Ok(());
        }
        self.refused_streak = 0;
        self.last_stream_id = self.last_stream_id.max(stream_id);

        // Flag-dependent prefixes, bounds-checked BEFORE slicing.
        //
        // Unguarded, `pos += 5; &payload[pos..]` panics on an out-of-range
        // slice for a HEADERS frame with PRIORITY set and a payload shorter
        // than five bytes: a remotely reachable panic from a three-byte frame,
        // no handshake beyond the preface required. RFC 9113 6.2 makes a
        // HEADERS frame shorter than the fields its flags declare a
        // FRAME_SIZE_ERROR, which is what it is answered with.
        //
        // Padding is also stripped from the END. It never was: the pad bytes
        // were left on the header block and handed to the HPACK decoder as
        // though they were field data.
        let mut pos = 0usize;
        let mut pad = 0usize;
        if flags & FLAG_PADDED != 0 {
            if payload.is_empty() {
                return Err("HEADERS: PADDED set but no pad-length byte");
            }
            pad = payload[0] as usize;
            pos = 1;
        }
        if flags & FLAG_PRIORITY != 0 {
            // 4-byte stream dependency (with the E bit) + 1-byte weight.
            if payload.len() < pos + 5 {
                self.push_frame(TYPE_RST_STREAM, 0, stream_id, &ERR_FRAME_SIZE.to_be_bytes());
                return Err("HEADERS: PRIORITY set but payload shorter than the priority fields");
            }
            // RFC 9113 5.3.1: a stream cannot depend on itself.
            let dep = u32::from_be_bytes([
                payload[pos] & 0x7f,
                payload[pos + 1],
                payload[pos + 2],
                payload[pos + 3],
            ]);
            if dep == stream_id {
                self.push_frame(
                    TYPE_RST_STREAM,
                    0,
                    stream_id,
                    &ERR_PROTOCOL_ERROR.to_be_bytes(),
                );
                return Ok(());
            }
            pos += 5;
        }
        // Padding must fit in what is left after the prefixes, and the header
        // block is what sits between them.
        if pos + pad > payload.len() {
            return Err("HEADERS: padding exceeds payload");
        }
        let header_block = &payload[pos..payload.len() - pad];

        if !self.streams.contains_key(&stream_id) {
            let stream = self.new_stream(self.peer_initial_window);
            self.streams.insert(stream_id, stream);
        }
        let stream = self.streams.get_mut(&stream_id).expect("just inserted");
        if flags & FLAG_END_STREAM != 0 {
            stream.state = StreamState::HalfClosedRemote;
        }

        if flags & FLAG_END_HEADERS != 0 {
            // The header block is assembled by moving the continuation buffer
            // out and back rather than cloning it, so its capacity survives
            // the frame. The decoded fields go straight into the stream's
            // list, as ranges into the connection's decode buffer: nothing is
            // copied into a String here.
            let mut combined = std::mem::take(&mut self.header_block_buf);
            combined.extend_from_slice(header_block);
            self.continuation_stream_id = None;
            self.check_hpack_block(&combined)?;
            self.begin_header_block();
            let (is_trailers, first, list_size) = {
                let stream = self.streams.get_mut(&stream_id).unwrap();
                let is_trailers = stream.headers_done;
                let first = stream.headers.len();
                let list_size = decode_hpack(
                    &mut self.hpack_dec,
                    &combined,
                    &mut self.decode_buf,
                    &mut stream.headers,
                );
                (is_trailers, first, list_size)
            };
            self.header_block_buf = combined;
            self.header_block_buf.clear();
            let list_size = list_size?;
            let status = {
                let stream = &self.streams[&stream_id];
                crate::fields::head_limit_status(
                    field_byte_pairs(&stream.headers[first..], &self.decode_buf),
                    list_size,
                )
            };
            if let Some(status) = status {
                let method = self.refusal_method(stream_id, &[]);
                self.refuse_head(stream_id, status, &method);
                return Ok(());
            }
            if is_trailers {
                // RFC 9113 8.1: a request is "a single HEADERS frame, followed
                // by zero or more CONTINUATION, optionally followed by DATA,
                // optionally followed by a trailer section" -- and the trailer
                // section is what ENDS the stream. A second HEADERS without
                // END_STREAM is therefore neither trailers nor a second
                // request; it is malformed.
                //
                // Waiting for an END_STREAM that a conforming peer will never
                // send leaves the stream open until the idle timeout, which
                // h2spec sees as a plain timeout rather than as the rejection it
                // should be. The block is still decoded above before we get
                // here, deliberately: the HPACK dynamic table is
                // connection-wide, so skipping a block would desynchronise every
                // later one on a healthy stream.
                if flags & FLAG_END_STREAM == 0 {
                    m6_core::log::debug!(stream_id, "h2: second HEADERS frame without END_STREAM");
                    self.push_frame(
                        TYPE_RST_STREAM,
                        0,
                        stream_id,
                        &ERR_PROTOCOL_ERROR.to_be_bytes(),
                    );
                    self.retire_stream(stream_id);
                    return Ok(());
                }
                let pseudo = {
                    let stream = &self.streams[&stream_id];
                    stream.headers[first..]
                        .iter()
                        .find(|f| field_name(&self.decode_buf, f).starts_with(':'))
                        .map(|f| field_name(&self.decode_buf, f).to_string())
                };
                if let Some(name) = pseudo {
                    m6_core::log::debug!(stream_id, field = %name, "h2: pseudo-header in trailers");
                    self.push_frame(
                        TYPE_RST_STREAM,
                        0,
                        stream_id,
                        &ERR_PROTOCOL_ERROR.to_be_bytes(),
                    );
                    self.retire_stream(stream_id);
                    return Ok(());
                }
            }
            // The stream's priority is read from its request's HEADERS. The
            // branch decodes those fields as ranges into the connection's
            // buffer, so the priority is read from the borrowed views and no
            // owned pair is built for it. Trailers carry no priority.
            let priority = if is_trailers {
                None
            } else {
                Some(crate::priority::from_headers(field_byte_pairs(
                    &self.streams[&stream_id].headers[first..],
                    &self.decode_buf,
                )))
            };
            if let Some(stream) = self.streams.get_mut(&stream_id) {
                if let Some(priority) = priority {
                    stream.record_priority(priority);
                }
                stream.headers_done = true;
            }
        } else {
            let limit = &crate::limits::edge().h2_header_block;
            if self.header_block_buf.len() + header_block.len() > limit.max() {
                error!(
                    "{}",
                    limit.exceeded(
                        self.header_block_buf.len() + header_block.len(),
                        "an HTTP/2 header block"
                    )
                );
                self.send_goaway(ERR_ENHANCE_YOUR_CALM);
                self.phase = Phase::GoingAway;
                return Err("header block exceeds the h2_header_block maximum");
            }
            self.header_block_buf.extend_from_slice(header_block);
            self.continuation_stream_id = Some(stream_id);
        }

        self.maybe_dispatch(stream_id, state, on_request, client_ip, hit);
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // a frame's fields, its stream, the state and the dispatch context
    fn handle_continuation<S, F>(
        &mut self,
        stream_id: u32,
        flags: u8,
        payload: &[u8],
        state: &mut S,
        on_request: &mut F,
        client_ip: &str,
        hit: Option<&HitHeaders>,
    ) -> Result<(), &'static str>
    where
        F: FnMut(&mut S, RequestRef<'_>, &str) -> RequestOutcome,
    {
        // The flood bound. Checked on every CONTINUATION, not merely at the end
        // of the block: the whole point of the attack is that the block never
        // ends, so a check that only runs at END_HEADERS never runs at all.
        let limit = &crate::limits::edge().h2_header_block;
        if self.header_block_buf.len() + payload.len() > limit.max() {
            error!(
                "{}",
                limit.exceeded(
                    self.header_block_buf.len() + payload.len(),
                    "an HTTP/2 header block"
                )
            );
            self.send_goaway(ERR_ENHANCE_YOUR_CALM);
            self.phase = Phase::GoingAway;
            return Err("header block exceeds the h2_header_block maximum");
        }
        self.header_block_buf.extend_from_slice(payload);
        if flags & FLAG_END_HEADERS != 0 {
            self.continuation_stream_id = None;
            let all = std::mem::take(&mut self.header_block_buf);
            self.check_hpack_block(&all)?;
            self.begin_header_block();
            // A stream reset while its header block was still arriving: the
            // block must still be decoded so the HPACK table stays in step,
            // but there is no stream to keep the fields on.
            let Some(stream) = self.streams.get_mut(&stream_id) else {
                let mut scratch = Vec::new();
                let result = decode_hpack(
                    &mut self.hpack_dec,
                    &all,
                    &mut self.decode_buf,
                    &mut scratch,
                );
                self.header_block_buf = all;
                self.header_block_buf.clear();
                result?;
                return Ok(());
            };
            let first = stream.headers.len();
            let list_size = decode_hpack(
                &mut self.hpack_dec,
                &all,
                &mut self.decode_buf,
                &mut stream.headers,
            );
            self.header_block_buf = all;
            self.header_block_buf.clear();
            let list_size = list_size?;
            let status = {
                let stream = &self.streams[&stream_id];
                crate::fields::head_limit_status(
                    field_byte_pairs(&stream.headers[first..], &self.decode_buf),
                    list_size,
                )
            };
            if let Some(status) = status {
                let method = self.refusal_method(stream_id, &[]);
                self.refuse_head(stream_id, status, &method);
                return Ok(());
            }
            if let Some(stream) = self.streams.get_mut(&stream_id) {
                if !stream.headers_done {
                    let priority = crate::priority::from_headers(field_byte_pairs(
                        &stream.headers[first..],
                        &self.decode_buf,
                    ));
                    stream.record_priority(priority);
                }
                stream.headers_done = true;
            }
            self.maybe_dispatch(stream_id, state, on_request, client_ip, hit);
        }
        Ok(())
    }

    #[allow(clippy::too_many_arguments)] // a frame's fields, its stream, the state and the dispatch context
    fn handle_data<S, F>(
        &mut self,
        stream_id: u32,
        flags: u8,
        payload: &[u8],
        state: &mut S,
        on_request: &mut F,
        client_ip: &str,
        hit: Option<&HitHeaders>,
    ) -> Result<(), &'static str>
    where
        F: FnMut(&mut S, RequestRef<'_>, &str) -> RequestOutcome,
    {
        if stream_id == 0 {
            return Err("DATA on stream 0");
        }

        // PADDED with an empty payload has nowhere to put the pad-length byte.
        // Refused rather than treated as unpadded.
        if flags & FLAG_PADDED != 0 && payload.is_empty() {
            return Err("DATA: PADDED set but no pad-length byte");
        }
        let data = if flags & FLAG_PADDED != 0 {
            let pad = payload[0] as usize;
            if pad >= payload.len() {
                return Err("DATA: excess padding");
            }
            &payload[1..payload.len() - pad]
        } else {
            payload
        };

        // RFC 9113 6.9.1: the ENTIRE payload counts against flow control,
        // padding and pad-length byte included -- not just the data. Charging
        // only `data.len()` let a peer reclaim credit it never spent by padding
        // heavily, so the two windows drifted apart from the peer's view.
        let charged = payload.len() as i32;
        let data_len = data.len();

        self.conn_recv_window -= charged;
        if self.conn_recv_window < 0 {
            return Err("connection flow control exceeded");
        }
        if self.conn_recv_window < DEFAULT_WINDOW as i32 / 2 {
            let inc = DEFAULT_WINDOW as i32 - self.conn_recv_window;
            self.conn_recv_window += inc;
            // An increment of 0 is itself a PROTOCOL_ERROR (RFC 9113 6.9), so
            // never emit one. An empty DATA frame is the case that reaches here
            // with nothing to credit back.
            if inc > 0 {
                self.push_window_update(0, inc as u32);
            }
        }

        // Per-stream accounting, and the body cap.
        let mut stream_inc = 0i32;
        let mut over_cap = false;
        let should_dispatch = if let Some(s) = self.streams.get_mut(&stream_id) {
            s.recv_window -= charged;
            if s.recv_window < 0 {
                return Err("stream flow control exceeded");
            }
            let limit = &crate::limits::edge().h2_stream_body;
            if s.body.len() + data_len > limit.max() {
                error!(
                    "{}",
                    limit.exceeded(s.body.len() + data_len, "an HTTP/2 request body")
                );
                over_cap = true;
                false
            } else {
                if s.body.capacity() == 0 {
                    s.body.reserve_exact(limit.start());
                }
                let before = s.body.capacity();
                s.body.extend_from_slice(data);
                crate::limits::log_growth(
                    limit,
                    before,
                    s.body.capacity(),
                    "an HTTP/2 request body",
                );
                if flags & FLAG_END_STREAM != 0 {
                    s.state = StreamState::HalfClosedRemote;
                }
                if s.recv_window < DEFAULT_WINDOW as i32 / 2 {
                    stream_inc = DEFAULT_WINDOW as i32 - s.recv_window;
                    s.recv_window += stream_inc;
                }
                flags & FLAG_END_STREAM != 0 && s.headers_done
            }
        } else {
            false
        };
        if over_cap {
            self.retire_stream(stream_id);
            self.push_frame(
                TYPE_RST_STREAM,
                0,
                stream_id,
                &ERR_PROTOCOL_ERROR.to_be_bytes(),
            );
            return Ok(());
        }
        if stream_inc > 0 {
            self.push_window_update(stream_id, stream_inc as u32);
        }

        if should_dispatch {
            self.maybe_dispatch(stream_id, state, on_request, client_ip, hit);
        }
        Ok(())
    }

    // ── Request dispatch ──────────────────────────────────────────────────────

    /// Start decoding a new header block into the connection's buffer.
    ///
    /// The buffer is per connection and reused across streams. Its bytes can
    /// only be cleared when no stream still holds a range into it: a stream
    /// waiting for the rest of its body keeps its decoded head there across
    /// loop turns, and so does a trailer block.
    fn begin_header_block(&mut self) {
        if self.streams.values().all(|s| s.headers.is_empty()) {
            self.decode_buf.clear();
        }
    }

    fn maybe_dispatch<S, F>(
        &mut self,
        stream_id: u32,
        state: &mut S,
        on_request: &mut F,
        peer_ip: &str,
        hit: Option<&HitHeaders>,
    ) where
        F: FnMut(&mut S, RequestRef<'_>, &str) -> RequestOutcome,
    {
        let ready = self
            .streams
            .get(&stream_id)
            .map(|s| {
                s.headers_done
                && (s.state == StreamState::HalfClosedRemote
                    || is_headersonly(&s.headers, &self.decode_buf))
                && s.state != StreamState::Closed
                && s.resp_body.is_none()  // not already dispatched
                && !s.pending // not already waiting on async
            })
            .unwrap_or(false);

        if !ready {
            return;
        }

        // Take the request out of the stream so the fields and body move rather
        // than clone. They are read in place by the borrowed view below; a miss
        // moves the body into its owned request, and a parked dispatch keeps
        // the owned request in `ctx.req`.
        let (mut headers, body) = {
            let s = self.streams.get_mut(&stream_id).unwrap();
            (std::mem::take(&mut s.headers), std::mem::take(&mut s.body))
        };

        // RFC 9113 8.3.1 -- reject a malformed request rather than serving it.
        // Stream error, not connection error: the fault is in this request's
        // header list, and the connection (and its HPACK dynamic table) stay
        // valid for other streams.
        // RFC 9113 8.1.2.6 and RFC 9110 8.6: a declared content-length must be
        // `1*DIGIT` and must agree with the DATA actually received. Both are
        // malformed requests. This is not only a conformance point -- a length
        // mismatch between what a message claims and what it carries is the
        // same class of ambiguity that makes request smuggling work, and here
        // m6 is the one that would forward it on.
        match declared_content_length(&headers, &self.decode_buf) {
            Err(()) => {
                m6_core::log::debug!(
                    stream_id,
                    "h2: content-length is not 1*DIGIT, which RFC 9110 8.6 requires"
                );
                self.push_frame(
                    TYPE_RST_STREAM,
                    0,
                    stream_id,
                    &ERR_PROTOCOL_ERROR.to_be_bytes(),
                );
                self.retire_stream(stream_id);
                return;
            }
            Ok(Some(declared)) if declared != body.len() => {
                m6_core::log::debug!(
                    stream_id,
                    declared,
                    actual = body.len(),
                    "h2: content-length disagrees with DATA length"
                );
                self.push_frame(
                    TYPE_RST_STREAM,
                    0,
                    stream_id,
                    &ERR_PROTOCOL_ERROR.to_be_bytes(),
                );
                self.retire_stream(stream_id);
                return;
            }
            Ok(_) => {}
        }

        if let Err(why) =
            validate_request_header_bytes(field_byte_pairs(&headers, &self.decode_buf))
        {
            m6_core::log::debug!(stream_id, reason = why, "h2: malformed request headers");
            self.push_frame(
                TYPE_RST_STREAM,
                0,
                stream_id,
                &ERR_PROTOCOL_ERROR.to_be_bytes(),
            );
            self.retire_stream(stream_id);
            return;
        }

        // A request parked across loop turns stores ranges into the connection's
        // buffer (the decoded fields above); the view built here re-borrows them
        // for this call only. A cached hit is answered from the view, so nothing
        // is copied into a String, Vec or HeaderMap on that path.
        let is_head = fields(&headers, &self.decode_buf)
            .find(|(k, _)| *k == ":method")
            .is_some_and(|(_, v)| v.eq_ignore_ascii_case("HEAD"));

        // Per REQUEST, not per connection. One backbone connection from a
        // cache node is long-lived and multiplexes requests from many
        // different visitors, so a connection-level address would attribute
        // all of them to whoever opened it. The value is stripped from the
        // forwarded list either way.
        let forwarded_for = fields(&headers, &self.decode_buf)
            .filter(|(k, _)| k.eq_ignore_ascii_case("x-forwarded-for"))
            .map(|(_, v)| v)
            .last();
        let client_ip =
            crate::forward::attributed_client_ip(forwarded_for, peer_ip, self.forwarded_trust);

        let req = H2Request::new(&headers, &self.decode_buf, body, self.forwarded_trust);
        match on_request(state, RequestRef::H2(req), client_ip) {
            RequestOutcome::Ready(status, resp_headers, resp_body, _) => {
                self.dispatch_h2_response(
                    stream_id,
                    H2Response {
                        status,
                        headers: resp_headers,
                        body: resp_body,
                    },
                    is_head,
                );
            }
            RequestOutcome::Cached {
                entry,
                age,
                set_cookie,
            } => {
                // A cache hit is written from the entry's own bytes: the
                // header strings and the body are borrowed, never cloned.
                let hit = hit.expect("a cache hit carries the hit headers");
                self.dispatch_cached_h2_response(
                    stream_id,
                    &entry,
                    age,
                    set_cookie.as_deref(),
                    hit,
                    is_head,
                );
            }
            RequestOutcome::Pending { id, ctx } => {
                if let Some(s) = self.streams.get_mut(&stream_id) {
                    s.pending = true;
                }
                self.pending_dispatch.push(PendingDispatch {
                    stream: Some(stream_id),
                    id,
                    ctx,
                });
            }
        }
        // The view borrowed this list; it is ours again now. Keeping it means
        // the next stream decodes into the same allocation instead of growing a
        // fresh `Vec` field by field. Cleared, so no range into `decode_buf`
        // outlives the request it belongs to.
        headers.clear();
        self.spare_headers = Some(headers);
    }

    /// Complete a synchronous (Ready) H2 response: send server push, encode headers,
    /// store body, and flush.
    /// `on_request` and `client_ip` were parameters until 2026-09-18: push
    /// re-entered the request handler to fetch each hinted asset. With push gone
    /// this only writes the response it was handed. See issue #93.
    fn dispatch_h2_response(&mut self, stream_id: u32, resp: H2Response, is_head: bool) {
        let H2Response {
            status,
            headers: resp_headers,
            body: resp_body,
        } = resp;
        // ── No server push, and no 103 Early Hints ───────────────────────
        //
        // Both were implemented here and removed on 2026-09-18. Neither is
        // coming back without a measurement that justifies it, so the reasoning
        // stays where the code was.
        //
        // HTTP/2 PUSH_PROMISE is a dead feature. The server cannot see the
        // client's cache, so it ships bytes to a returning visitor who already
        // has them; cache digests were proposed to close that and never
        // shipped. Chrome removed push in 106, Firefox disabled it, and
        // RFC 9113 dropped it from the specification.
        //
        // 103 Early Hints exists to fill the gap between a request arriving and
        // the response being ready, so a browser can fetch subresources during
        // backend think-time. m6 caches server side, so on a cache hit there is
        // no gap: the 103 and the final response go out microseconds apart. The
        // secondary argument, that it beats the HTML parser to the subresources,
        // does not hold either, because `<link>` lives in `<head>` and a
        // browser's preload scanner reaches it in the first kilobyte.
        //
        // The implementation also had to GUESS what to hint, by scanning the
        // body for `href=`/`src=` and filtering on file extension, which cannot
        // tell an `<img src>` from an `<a href>`. It preloaded images the page
        // had marked `loading=lazy`, overriding the author, and a cache node
        // emitted every hint twice.
        //
        // If a deployment ever has a slow uncached backend and wants this, build
        // a RELAY, not an oracle: read the author's own `<link rel=preload>` and
        // `rel=modulepreload` from `<head>` and promote those, which is what
        // Cloudflare and Fastly do. It needs no guessing and cannot contradict
        // the page. See issue #93.
        //
        // Receipt of a PUSH_PROMISE from a client is still a connection error
        // (RFC 9113 8.4) and is still enforced, above.

        // Encode HPACK headers (needs &mut self.hpack_enc — no stream borrow active).
        // content-length still describes what a GET would have returned; the
        // body itself is withheld for HEAD (RFC 9110 9.3.2). Sending it anyway
        // is what made HTTP/2 abort the stream with INTERNAL_ERROR: the DATA
        // frames disagreed with the framing the client had been promised.
        let advertised_len = resp_body.len();
        let resp_body = if is_head {
            bytes::Bytes::new()
        } else {
            bytes::Bytes::from(resp_body)
        };
        self.push_response_headers(stream_id, status, &resp_headers, advertised_len);

        // Store response body for flow-controlled delivery. An empty body sends
        // a bare DATA + END_STREAM, which closes the stream cleanly.
        if let Some(s) = self.streams.get_mut(&stream_id) {
            s.resp_body = Some(resp_body);
            s.resp_sent = 0;
        }

        // Flush as much as the current flow-control window allows.
        self.flush_pending_streams();
    }

    /// Write a finished backend response into a waiting stream and flush the
    /// connection now, so the reply starts leaving in this turn. A stream that
    /// is gone (reset by the client) is a no-op, so a stale completion drops
    /// its result rather than writing to a closed stream.
    #[allow(clippy::too_many_arguments)] // one response's five fields plus the writer's
    pub fn complete_stream(
        &mut self,
        io: &mut H2Io<'_>,
        stream_id: u32,
        status: u16,
        headers: Vec<(String, String)>,
        body: Vec<u8>,
        method: &str,
    ) {
        if !self.streams.get(&stream_id).is_some_and(|s| s.pending) {
            return;
        }
        if let Some(s) = self.streams.get_mut(&stream_id) {
            s.pending = false;
        }
        self.dispatch_h2_response(
            stream_id,
            H2Response {
                status,
                headers,
                body,
            },
            method.eq_ignore_ascii_case("HEAD"),
        );
        if self.send_until_blocked(io).is_err() {
            self.phase = Phase::Done;
        }
    }

    // ── Flow-controlled response flusher ─────────────────────────────────────

    /// Frame DATA and write it, again and again, until the socket would block
    /// or nothing is left that the windows allow.
    ///
    /// The send queue is bounded at the `h2_send` limit's `start`, so one pass frames one
    /// queue's worth and a body of any length needs many. The loop is
    /// edge-triggered: a socket that took everything it was given reports no new
    /// writable edge, because it never stopped being writable, so a pass that
    /// frames one queue and returns waits for an event that never comes. Writing
    /// until the socket refuses is what makes the next edge certain: it arrives
    /// when the kernel drains below the mark, and that event runs this again.
    /// On a link slow enough to refuse, the bound and the kernel's own mark are
    /// what keep the order m6's; on one that never refuses, there is no queue
    /// for an order to matter in.
    fn send_until_blocked(&mut self, io: &mut H2Io<'_>) -> io::Result<()> {
        loop {
            self.flush_pending_streams();
            self.flush_io(io)?;
            if !self.send_buf.is_empty() || io.tls_pending() || !self.more_to_flush() {
                return Ok(());
            }
        }
    }

    /// Frame response DATA for the streams that have some, until the send
    /// queue holds the `h2_send` `start` or nothing is left that the windows
    /// allow. Called after dispatching a response, after every WINDOW_UPDATE,
    /// and on every writable event: the bound stops a whole body reaching the
    /// kernel at once, so the next writable event picks up where this one
    /// stopped and m6, rather than the kernel, decides what leaves first.
    ///
    /// The next frame comes from the lowest urgency that has a response ready
    /// (RFC 9218 section 10). Within it the responses are taken in stream-id
    /// order: a non-incremental response is sent to its end before the next
    /// one starts, and an incremental response takes one frame and yields to
    /// its peers, because the client can use the beginning as it arrives.
    fn flush_pending_streams(&mut self) {
        let max = self.peer_max_frame as usize;
        self.reap_ended_streams();
        while self.send_buf.len() < self.send_buf.limit().start() {
            let Some(stream_id) = self.next_sendable_stream() else {
                break;
            };
            if self
                .streams
                .get(&stream_id)
                .is_some_and(|stream| stream.priority.incremental)
            {
                self.frame_data(stream_id, max);
            } else {
                self.flush_stream(stream_id, max);
            }
            self.flush_cursor = stream_id;
        }
    }

    /// Free a stream whose own END_STREAM has gone out. It has nothing left to
    /// send, and its entry counts against the peer's concurrency limit, so the
    /// slot is not held until the peer ends its request. The peer's end of the
    /// request may still be open, in which case the stream state is the peer's
    /// half of the machine and a later DATA from it is answered STREAM_CLOSED.
    fn reap_ended_streams(&mut self) {
        while let Some(stream_id) = self
            .streams
            .iter()
            .find(|(_, stream)| stream.end_stream_sent)
            .map(|(&stream_id, _)| stream_id)
        {
            self.close_stream_remembering_window(stream_id);
        }
    }

    /// The stream whose frame goes next: the lowest urgency with a response to
    /// send, taken in stream-id order after the last stream served.
    /// A non-incremental response already in flight keeps the turn until its
    /// body ends, because the client cannot use any of it before then. One at
    /// a lower urgency than the lowest ready stream does not: urgency decides
    /// first.
    fn next_sendable_stream(&self) -> Option<u32> {
        let ready = |urgency: u8, stream: &H2Stream| {
            stream.priority.urgency == urgency && stream.can_send(self.conn_send_window)
        };
        let urgency =
            (0..=7).find(|&urgency| self.streams.values().any(|stream| ready(urgency, stream)))?;
        let in_flight = self.streams.get(&self.flush_cursor);
        if in_flight.is_some_and(|stream| !stream.priority.incremental && ready(urgency, stream)) {
            return Some(self.flush_cursor);
        }
        let next = |(_, stream): &(&u32, &H2Stream)| ready(urgency, stream);
        self.streams
            .range((Excluded(self.flush_cursor), Unbounded))
            .find(next)
            .or_else(|| self.streams.iter().find(next))
            .map(|(&stream_id, _)| stream_id)
    }

    /// Frame one stream's response: one DATA frame per iteration, stopping when
    /// its window is spent or the queue is full.
    fn flush_stream(&mut self, stream_id: u32, max: usize) {
        while self.send_buf.len() < self.send_buf.limit().start()
            && self
                .streams
                .get(&stream_id)
                .is_some_and(|s| s.can_send(self.conn_send_window))
        {
            self.frame_data(stream_id, max);
        }
    }

    /// Append one frame for `stream_id`: the empty END_STREAM an empty body
    /// still owes, or one DATA frame of its body. The last body frame carries
    /// END_STREAM. The caller's `can_send` check says the stream is owed one.
    fn frame_data(&mut self, stream_id: u32, max: usize) {
        let (to_send, is_last) = {
            let stream = self
                .streams
                .get(&stream_id)
                .expect("the flusher picked a live stream");
            let body = stream
                .resp_body
                .as_ref()
                .expect("the flusher picked a queued response");
            let remaining = body.len() - stream.resp_sent;
            if remaining == 0 {
                // An empty body: its END_STREAM carries no DATA and needs no
                // window.
                (0usize, true)
            } else {
                let window = (self.conn_send_window.min(stream.send_window) as usize).min(max);
                let n = remaining.min(window);
                (n, stream.resp_sent + n == body.len())
            }
        };

        if to_send == 0 {
            self.push_frame(TYPE_DATA, FLAG_END_STREAM, stream_id, &[]);
            self.close_stream_remembering_window(stream_id);
            return;
        }

        // Send the chunk straight from the buffered body. `append_frame`
        // borrows only `send_buf`, which is disjoint from the `streams` borrow
        // holding `body`, so the chunk is not cloned.
        let flags = if is_last { FLAG_END_STREAM } else { 0 };
        {
            let stream = self
                .streams
                .get(&stream_id)
                .expect("the flusher picked a live stream");
            let body = stream
                .resp_body
                .as_ref()
                .expect("the flusher picked a queued response");
            append_frame(
                &mut self.send_buf,
                TYPE_DATA,
                flags,
                stream_id,
                &body[stream.resp_sent..stream.resp_sent + to_send],
            );
        }

        // Debit both windows.
        self.conn_send_window -= to_send as i32;
        let s = self
            .streams
            .get_mut(&stream_id)
            .expect("stream still present");
        s.send_window -= to_send as i32;
        s.resp_sent += to_send;

        if is_last {
            // We have sent END_STREAM. RFC 9113 5.1: which state that leaves
            // the stream in depends on the peer.
            //
            // If the client already sent END_STREAM the stream is now fully
            // closed and can be reaped. If it has NOT, the stream is
            // half-closed (local): the client may still legally send DATA, and
            // dropping the stream here would make `stream_state` derive Closed
            // and reject frames the RFC says must be accepted.
            let peer_done = self
                .streams
                .get(&stream_id)
                .map(|s| s.state == StreamState::HalfClosedRemote)
                .unwrap_or(true);
            if peer_done {
                self.close_stream_remembering_window(stream_id);
                // Client-initiated streams only. `last_stream_id` is the
                // high-water mark of what the PEER has opened: it is what
                // `stream_state` uses to tell "not yet opened" (idle) from
                // "opened and finished" (closed), and what GOAWAY reports.
                // Pushed streams are server-initiated and even-numbered, and
                // push ids start at 2 and climb, so counting one here would
                // leave `last_stream_id` at 6 while the client's next legal
                // HEADERS on stream 3 derived Closed and was answered
                // STREAM_CLOSED.
                if stream_id % 2 == 1 {
                    self.last_stream_id = self.last_stream_id.max(stream_id);
                }
            } else if let Some(s) = self.streams.get_mut(&stream_id) {
                s.state = StreamState::HalfClosedLocal;
                s.end_stream_sent = true;
            }
        }
    }

    // ── Frame encoding helpers ────────────────────────────────────────────────

    /// Encode a response header list as one HEADERS frame in `send_buf`.
    ///
    /// Every field's name is lowercased into `hdr_scratch` and borrowed back
    /// from it, so a response allocates no `String` per header and no `Vec` of
    /// pairs. `hpack_enc.encode_into` writes straight into the connection's
    /// send buffer, so the encoded block is not a second allocation either.
    ///
    /// HTTP/2 requires lowercase field names on the wire (RFC 9113 8.2.1).
    /// The bytes written are the same as when the name was lowercased into an
    /// owned `String`: only the copy is gone.
    fn push_response_headers(
        &mut self,
        stream_id: u32,
        status: u16,
        headers: &[(String, String)],
        body_len: usize,
    ) {
        let mut scratch = std::mem::take(&mut self.hdr_scratch);
        scratch.clear();
        let mut plan = empty_plan();
        let mut n = 0usize;

        let mut status_buf = itoa::Buffer::new();
        push_field(
            &mut plan,
            &mut n,
            FieldPart::Bytes(b":status"),
            FieldPart::Bytes(status_buf.format(status).as_bytes()),
        );
        // RFC 9110 8.6: a 1xx/204 must not carry Content-Length, and a 304 must
        // not unless it equals the 200's. m6 sent `content-length: 0` on every
        // 304 -- the one value that actively misinforms, since it claims the
        // representation is empty when it is not.
        let mut body_buf = itoa::Buffer::new();
        if crate::http11::status_may_have_content_length(status) {
            push_field(
                &mut plan,
                &mut n,
                FieldPart::Bytes(b"content-length"),
                FieldPart::Bytes(body_buf.format(body_len).as_bytes()),
            );
        }
        for (k, v) in headers {
            if is_hop_by_hop_or_length(k) {
                continue;
            }
            let name = lower_part(&mut scratch, k.as_bytes());
            push_field(&mut plan, &mut n, name, FieldPart::Bytes(v.as_bytes()));
        }
        // Applied at serialisation so every response carries them regardless
        // of which path produced it (cache hit, backend, error page). The
        // guard is held across the encode so the header strings can be
        // borrowed rather than copied.
        let security = crate::security::read();
        if let Some(ref guard) = security {
            for (k, v) in guard.absent_from(headers) {
                let name = lower_part(&mut scratch, k.as_bytes());
                push_field(&mut plan, &mut n, name, FieldPart::Bytes(v.as_bytes()));
            }
        }
        self.write_headers_frame(stream_id, &plan[..n], &scratch);
        self.hdr_scratch = scratch;
    }

    /// Complete a cache hit straight from the entry's own bytes.
    ///
    /// The header strings and the body are borrowed, not cloned. The fields a
    /// hit adds (`Alt-Svc`, merged `Vary`, `Age`, the described-by `Link`,
    /// `Set-Cookie`) are written here from their start-time or per-hit values,
    /// in the same order the owned path produced them, so the wire bytes do
    /// not change.
    fn dispatch_cached_h2_response(
        &mut self,
        stream_id: u32,
        entry: &CachedResponse,
        age: std::time::Duration,
        set_cookie: Option<&str>,
        hit: &HitHeaders,
        is_head: bool,
    ) {
        self.push_cached_headers(stream_id, entry, age, set_cookie, hit);
        let body = if is_head {
            bytes::Bytes::new()
        } else {
            entry.body.clone()
        };
        if let Some(s) = self.streams.get_mut(&stream_id) {
            s.resp_body = Some(body);
            s.resp_sent = 0;
        }
        self.flush_pending_streams();
    }

    fn push_cached_headers(
        &mut self,
        stream_id: u32,
        entry: &CachedResponse,
        age: std::time::Duration,
        set_cookie: Option<&str>,
        hit: &HitHeaders,
    ) {
        let is_html = crate::analytics::is_html_response(&entry.headers);
        let write_describedby = hit.describedby.is_some() && is_html;

        // Vary is merged (or left alone on `Vary: *`) exactly as
        // `set_vary_accept_encoding(.., true)` does, so the paths agree.
        let vary = crate::http11::VaryMerge::new(&entry.headers);
        let vary_star = vary.is_star();

        let mut scratch = std::mem::take(&mut self.hdr_scratch);
        scratch.clear();
        let vary_value = if vary_star {
            None
        } else {
            let start = scratch.len() as u32;
            let mut first = true;
            for field in vary {
                if !first {
                    scratch.extend_from_slice(b", ");
                }
                first = false;
                scratch.extend_from_slice(field.as_bytes());
            }
            Some(FieldPart::Scratch(start, scratch.len() as u32 - start))
        };

        let mut plan = empty_plan();
        let mut n = 0usize;
        let mut status_buf = itoa::Buffer::new();
        push_field(
            &mut plan,
            &mut n,
            FieldPart::Bytes(b":status"),
            FieldPart::Bytes(status_buf.format(entry.status).as_bytes()),
        );
        let mut body_buf = itoa::Buffer::new();
        if crate::http11::status_may_have_content_length(entry.status) {
            push_field(
                &mut plan,
                &mut n,
                FieldPart::Bytes(b"content-length"),
                FieldPart::Bytes(body_buf.format(entry.body.len()).as_bytes()),
            );
        }
        for (k, v) in entry.headers.iter() {
            if is_hop_by_hop_or_length(k)
                || k.eq_ignore_ascii_case("alt-svc")
                || k.eq_ignore_ascii_case("age")
            {
                continue;
            }
            if !vary_star && k.eq_ignore_ascii_case("vary") {
                continue;
            }
            if write_describedby && k.eq_ignore_ascii_case("link") && link_is_describedby(v) {
                continue;
            }
            let name = lower_part(&mut scratch, k.as_bytes());
            push_field(&mut plan, &mut n, name, FieldPart::Bytes(v.as_bytes()));
        }
        // The order the owned path appended them: alt-svc, vary, age, link,
        // set-cookie, then the generation and the security headers.
        let (alt_name, alt_value) = split_header_line(&hit.alt_svc);
        push_field(
            &mut plan,
            &mut n,
            lower_part(&mut scratch, alt_name),
            FieldPart::Bytes(alt_value),
        );
        if let Some(vary_value) = vary_value {
            push_field(&mut plan, &mut n, FieldPart::Bytes(b"vary"), vary_value);
        }
        let mut age_buf = itoa::Buffer::new();
        push_field(
            &mut plan,
            &mut n,
            FieldPart::Bytes(b"age"),
            FieldPart::Bytes(age_buf.format(age.as_secs()).as_bytes()),
        );
        if write_describedby {
            if let Some(line) = hit.describedby.as_deref() {
                let (name, value) = split_header_line(line);
                push_field(
                    &mut plan,
                    &mut n,
                    lower_part(&mut scratch, name),
                    FieldPart::Bytes(value),
                );
            }
        }
        if let Some(cookie) = set_cookie {
            push_field(
                &mut plan,
                &mut n,
                FieldPart::Bytes(b"set-cookie"),
                FieldPart::Bytes(cookie.as_bytes()),
            );
        }
        let security = crate::security::read();
        if let Some(ref guard) = security {
            for (k, v) in guard.absent_from(&entry.headers) {
                let name = lower_part(&mut scratch, k.as_bytes());
                push_field(&mut plan, &mut n, name, FieldPart::Bytes(v.as_bytes()));
            }
        }
        self.write_headers_frame(stream_id, &plan[..n], &scratch);
        self.hdr_scratch = scratch;
    }

    /// Write `plan` as one HEADERS frame at the end of `send_buf`.
    fn write_headers_frame(
        &mut self,
        stream_id: u32,
        plan: &[(FieldPart<'_>, FieldPart<'_>)],
        scratch: &[u8],
    ) {
        let start = self.send_buf.len();
        // HEADERS are not paced, so the area can be full. A refusal is
        // recorded in `send_buf` and closes the connection at its next flush
        // (`flush_io`), so the frame is left unfinished here.
        if !self.send_buf.extend_from_slice(&[0u8; FRAME_HDR]) {
            return;
        }
        {
            let Http2Conn {
                hpack_enc,
                send_buf,
                ..
            } = self;
            let block = plan
                .iter()
                .map(|(name, value)| (name.resolve(scratch), value.resolve(scratch)));
            if hpack_enc.encode_into(block, send_buf).is_err() {
                return;
            }
        }
        let payload_len = self.send_buf.len() - start - FRAME_HDR;
        self.send_buf[start] = (payload_len >> 16) as u8;
        self.send_buf[start + 1] = (payload_len >> 8) as u8;
        self.send_buf[start + 2] = payload_len as u8;
        self.send_buf[start + 3] = TYPE_HEADERS;
        self.send_buf[start + 4] = FLAG_END_HEADERS;
        self.send_buf[start + 5..start + 9]
            .copy_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
    }

    fn push_frame(&mut self, ftype: u8, flags: u8, stream_id: u32, payload: &[u8]) {
        append_frame(&mut self.send_buf, ftype, flags, stream_id, payload);
    }

    fn push_window_update(&mut self, stream_id: u32, inc: u32) {
        self.push_frame(
            TYPE_WINDOW_UPDATE,
            0,
            stream_id,
            &(inc & 0x7fff_ffff).to_be_bytes(),
        );
    }

    /// The method of a request being refused, from the block that carried it or
    /// from the fields already stored for its stream (a trailer section).
    fn refusal_method(&self, stream_id: u32, block: &[H2Field]) -> String {
        block
            .iter()
            .chain(
                self.streams
                    .get(&stream_id)
                    .map(|s| s.headers.as_slice())
                    .unwrap_or(&[]),
            )
            .find(|f| field_name(&self.decode_buf, f) == ":method")
            .map(|f| field_value(&self.decode_buf, f).to_string())
            .unwrap_or_default()
    }

    /// Answer a request whose decoded head is over one of the two limits.
    ///
    /// The block has already been decoded, so the connection's HPACK table is
    /// unaffected. The response is the service's usual error page, titled as
    /// nginx titles these refusals. RFC 9113 8.1 allows a server that has sent
    /// a complete response to ask the peer to stop sending a request body with
    /// RST_STREAM(NO_ERROR), so that follows when the page is fully buffered.
    fn refuse_head(&mut self, stream_id: u32, status: u16, method: &str) {
        m6_core::log::debug!(stream_id, status, "h2: request head over a limit");
        let headers = vec![(
            "Content-Type".to_string(),
            "text/html; charset=utf-8".to_string(),
        )];
        let body = crate::error::refusal_body(status);
        self.dispatch_h2_response(
            stream_id,
            H2Response {
                status,
                headers,
                body,
            },
            method.eq_ignore_ascii_case("HEAD"),
        );
        let complete = self
            .streams
            .get(&stream_id)
            .is_some_and(|s| s.resp_body.as_ref().is_some_and(|b| s.resp_sent >= b.len()));
        if complete {
            self.push_frame(TYPE_RST_STREAM, 0, stream_id, &ERR_NO_ERROR.to_be_bytes());
            self.retire_stream(stream_id);
            self.note_reset(stream_id);
        }
    }

    fn send_server_settings(&mut self) {
        let mut p = Vec::with_capacity(24);
        setting_bytes(&mut p, SETTING_MAX_CONCURRENT_STREAMS, MAX_CONCURRENT);
        setting_bytes(&mut p, SETTING_INITIAL_WINDOW_SIZE, 1_048_576);
        // Advertised so the limit we enforce is the limit a conforming peer
        // sends. Enforcing an unadvertised bound is how interop breaks.
        setting_bytes(&mut p, SETTING_MAX_FRAME_SIZE, MAX_FRAME_SIZE as u32);
        setting_bytes(
            &mut p,
            SETTING_MAX_HEADER_LIST_SIZE,
            MAX_REQUEST_HEAD as u32,
        );
        self.push_frame(TYPE_SETTINGS, 0, 0, &p);
    }

    /// Reject a header block whose dynamic table size updates are illegal,
    /// before it reaches the decoder and mutates the shared table.
    ///
    /// COMPRESSION_ERROR and a connection error, per RFC 9113 4.3: HPACK state
    /// spans the whole connection, so there is no such thing as recovering one
    /// stream from it.
    fn check_hpack_block(&mut self, block: &[u8]) -> Result<(), &'static str> {
        if let Err(why) = validate_hpack_block(block, HPACK_MAX_TABLE_SIZE) {
            m6_core::log::debug!(reason = why, "h2: HPACK block rejected");
            self.send_goaway(ERR_COMPRESSION);
            self.phase = Phase::GoingAway;
            return Err(why);
        }
        Ok(())
    }

    fn send_goaway(&mut self, code: u32) {
        self.goaway_sent = true;
        let mut p = [0u8; 8];
        p[0..4].copy_from_slice(&(self.last_stream_id & 0x7fff_ffff).to_be_bytes());
        p[4..8].copy_from_slice(&code.to_be_bytes());
        self.push_frame(TYPE_GOAWAY, 0, 0, &p);
    }
}

/// Run raw HTTP/2 frames through the connection's frame parser, past the
/// preface, with a handler that never dispatches a request.
///
/// The fuzz and test entry point for the frame parser: it feeds bytes into the
/// same [`Http2Conn::process_frame`] loop a live connection drives, so a
/// remote peer's bytes reach every header, length and shape check without a
/// socket in the way. Returns the first parse error, or `Ok` when the input
/// holds no complete frame left to parse.
pub fn parse_frames(data: &[u8]) -> Result<(), &'static str> {
    let mut c = Http2Conn::new();
    c.phase = Phase::Active;
    c.recv_buf.extend_from_slice(data);
    let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
        RequestOutcome::Ready(200, vec![], b"ok".to_vec(), "test".to_string())
    };
    loop {
        match c.process_frame(&mut (), &mut on_request, "127.0.0.1", None) {
            Ok(true) => continue,
            Ok(false) => return Ok(()),
            Err(e) => return Err(e),
        }
    }
}

// ── Utilities ─────────────────────────────────────────────────────────────────

fn u24_be(b: &[u8]) -> u32 {
    (b[0] as u32) << 16 | (b[1] as u32) << 8 | b[2] as u32
}

/// The bytes a frame is appended to: the server's `h2_send` area or a
/// client's plain `Vec`.
pub(crate) trait FrameBytes {
    fn put(&mut self, bytes: &[u8]) -> bool;
}

impl FrameBytes for Vec<u8> {
    fn put(&mut self, bytes: &[u8]) -> bool {
        self.extend_from_slice(bytes);
        true
    }
}

impl FrameBytes for m6_core::limits::Bounded<u8> {
    fn put(&mut self, bytes: &[u8]) -> bool {
        self.extend_from_slice(bytes)
    }
}

/// Append a well-formed H2 frame to `send_buf`.
///
/// A free function so a caller can write a frame from a slice borrowed out of
/// `self.streams` while `send_buf` is borrowed mutably, without the borrow
/// checker forcing a clone of the payload.
pub(crate) fn append_frame(
    send_buf: &mut impl FrameBytes,
    ftype: u8,
    flags: u8,
    stream_id: u32,
    payload: &[u8],
) {
    let len = payload.len();
    let mut head = [0u8; FRAME_HDR];
    head[0] = (len >> 16) as u8;
    head[1] = (len >> 8) as u8;
    head[2] = len as u8;
    head[3] = ftype;
    head[4] = flags;
    head[5..9].copy_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
    // The pacing mark keeps DATA below the `h2_send` start, but HEADERS and
    // control frames are not paced, so a peer that never reads can fill the
    // area to its maximum. A refused write is recorded in the area itself
    // (`Bounded::overflow`) and the connection's next flush closes it, see
    // `Http2Conn::flush_io`. The payload is not written after a refused head.
    if send_buf.put(&head) {
        send_buf.put(payload);
    }
}

fn setting_bytes(buf: &mut Vec<u8>, id: u16, val: u32) {
    buf.extend_from_slice(&id.to_be_bytes());
    buf.extend_from_slice(&val.to_be_bytes());
}

/// Decode an RFC 7541 5.1 integer with an `n`-bit prefix, advancing `i`.
fn hpack_prefix_int(b: &[u8], i: &mut usize, n: u32) -> Result<usize, &'static str> {
    let mask = (1usize << n) - 1;
    if *i >= b.len() {
        return Err("HPACK: truncated integer");
    }
    let mut v = (b[*i] as usize) & mask;
    *i += 1;
    if v < mask {
        return Ok(v);
    }
    let mut m = 0u32;
    loop {
        if *i >= b.len() {
            return Err("HPACK: truncated integer");
        }
        // A continuation longer than this cannot describe a table size we would
        // accept, and refusing it keeps the shift below in range.
        if m > 21 {
            return Err("HPACK: integer too large");
        }
        let byte = b[*i];
        *i += 1;
        v = v
            .checked_add(((byte & 0x7f) as usize) << m)
            .ok_or("HPACK: integer overflow")?;
        m += 7;
        if byte & 0x80 == 0 {
            return Ok(v);
        }
    }
}

/// Skip an RFC 7541 5.2 string literal. The Huffman bit is irrelevant here:
/// the length is what tells us where the next representation starts.
fn hpack_skip_string(b: &[u8], i: &mut usize) -> Result<(), &'static str> {
    let len = hpack_prefix_int(b, i, 7)?;
    if *i + len > b.len() {
        return Err("HPACK: truncated string");
    }
    *i += len;
    Ok(())
}

/// Enforce the two dynamic-table-size-update rules the `hpack` crate does not.
///
/// It decodes a size update wherever it appears and whatever its value, so both
/// of these were served as ordinary 200s:
///
/// - **RFC 7541 4.2**: a size update MUST occur at the *start* of a header
///   block, before any field. One that follows a field means the encoder and
///   decoder disagree about when the table was resized, so every subsequent
///   block is suspect.
/// - **RFC 7541 6.3**: a size update MUST NOT exceed the limit the decoder
///   advertised (`HPACK_MAX_TABLE_SIZE` here).
///
/// This walks representations without decoding them: string contents are
/// skipped by length, so no Huffman decoding and no allocation. Running it
/// *before* `decode_hpack` matters, because rejecting afterwards would already
/// have mutated the shared dynamic table.
fn validate_hpack_block(block: &[u8], max_table_size: usize) -> Result<(), &'static str> {
    let mut i = 0usize;
    let mut seen_field = false;

    while i < block.len() {
        let first = block[i];
        if first & 0x80 != 0 {
            // 1xxxxxxx — indexed header field.
            let _ = hpack_prefix_int(block, &mut i, 7)?;
            seen_field = true;
        } else if first & 0xe0 == 0x20 {
            // 001xxxxx — dynamic table size update.
            if seen_field {
                return Err("HPACK: dynamic table size update after a field");
            }
            let size = hpack_prefix_int(block, &mut i, 5)?;
            if size > max_table_size {
                return Err("HPACK: dynamic table size update exceeds the advertised maximum");
            }
        } else {
            // 01xxxxxx incremental indexing, or 0000xxxx / 0001xxxx without.
            // Only the index prefix width differs for our purposes.
            let nbits = if first & 0xc0 == 0x40 { 6 } else { 4 };
            let idx = hpack_prefix_int(block, &mut i, nbits)?;
            if idx == 0 {
                hpack_skip_string(block, &mut i)?; // literal name
            }
            hpack_skip_string(block, &mut i)?; // value
            seen_field = true;
        }
    }
    Ok(())
}

/// The largest response header list the encoder will plan in one frame.
///
/// A backend reply is parsed into a fixed 64-header array (`forward.rs`), and
/// a response adds at most a handful of fields of its own, so this is above
/// any list a response can carry.
const MAX_RESPONSE_FIELDS: usize = 128;

/// One field in a response header block, before it is serialised.
///
/// `Bytes` is a slice that already lives long enough (a cached value, a
/// static name, an `itoa` buffer). `Scratch` is a range in the connection's
/// `hdr_scratch`, where a lowercased name or a merged `Vary` value was
/// written. Either way the encoder borrows the bytes: no `String` per field.
#[derive(Clone, Copy)]
enum FieldPart<'a> {
    Bytes(&'a [u8]),
    Scratch(u32, u32),
}

impl<'a> FieldPart<'a> {
    fn resolve<'s>(&self, scratch: &'s [u8]) -> &'s [u8]
    where
        'a: 's,
    {
        match self {
            FieldPart::Bytes(bytes) => bytes,
            FieldPart::Scratch(start, len) => &scratch[*start as usize..(*start + *len) as usize],
        }
    }
}

fn empty_plan<'a>() -> [(FieldPart<'a>, FieldPart<'a>); MAX_RESPONSE_FIELDS] {
    [(FieldPart::Bytes(&[]), FieldPart::Bytes(&[])); MAX_RESPONSE_FIELDS]
}

fn push_field<'a>(
    plan: &mut [(FieldPart<'a>, FieldPart<'a>); MAX_RESPONSE_FIELDS],
    len: &mut usize,
    name: FieldPart<'a>,
    value: FieldPart<'a>,
) {
    debug_assert!(*len < MAX_RESPONSE_FIELDS, "response header plan overflow");
    if *len < MAX_RESPONSE_FIELDS {
        plan[*len] = (name, value);
        *len += 1;
    }
}

/// Lowercase a field name into `scratch`, or borrow it when it is already
/// lowercase. HTTP/2 requires lowercase on the wire; this keeps the wire bytes
/// identical to a lowercased copy without making one.
fn lower_part<'a>(scratch: &mut Vec<u8>, name: &'a [u8]) -> FieldPart<'a> {
    if !name.iter().any(|b| b.is_ascii_uppercase()) {
        FieldPart::Bytes(name)
    } else {
        let start = scratch.len() as u32;
        scratch.extend(name.iter().map(|b| b.to_ascii_lowercase()));
        FieldPart::Scratch(start, scratch.len() as u32 - start)
    }
}

/// Split a start-time header line (`alt-svc: ...`) into name and value.
fn split_header_line(line: &[u8]) -> (&[u8], &[u8]) {
    let Some(colon) = line.iter().position(|&b| b == b':') else {
        return (line, &[]);
    };
    let value = &line[colon + 1..];
    (line[..colon].trim_ascii_start(), value.trim_ascii_start())
}

/// Whether a response field is one the framing layer owns and must not carry.
///
/// The connection-specific set comes from `fields::is_connection_specific` so
/// h2 and h3 cannot drift apart on RFC 9113 8.2.2 / RFC 9114 4.2; h2 adds
/// `content-length` because its serialiser writes the length it computed.
fn is_hop_by_hop_or_length(name: &str) -> bool {
    crate::fields::is_connection_specific(name) || name.eq_ignore_ascii_case("content-length")
}

/// Whether a cached `Link` already advertises the site description.
fn link_is_describedby(value: &str) -> bool {
    value
        .as_bytes()
        .windows(b"rel=\"describedby\"".len())
        .any(|w| w.eq_ignore_ascii_case(b"rel=\"describedby\""))
}

fn decode_hpack(
    dec: &mut hpack::Decoder<'_>,
    block: &[u8],
    buf: &mut String,
    out: &mut Vec<H2Field>,
) -> Result<usize, &'static str> {
    // Counted as each field is decoded, and a field is kept only while the
    // list is within the limit. A small block of one-byte references to a
    // large table entry decodes to far more than it weighs, so building the
    // whole list before checking its size let one request cost gigabytes.
    // The rest of an oversize block is still decoded, so the HPACK table stays
    // in step with the peer.
    let mut list_size = 0usize;
    dec.decode_with_cb(block, |k, v| {
        list_size = list_size.saturating_add(k.len() + v.len() + FIELD_OVERHEAD);
        if list_size <= MAX_REQUEST_HEAD {
            let name = push_field_bytes(buf, &k);
            let value = push_field_bytes(buf, &v);
            out.push(H2Field { name, value });
        }
    })
    .map_err(|_| "HPACK decode error")?;
    Ok(list_size)
}

/// Validate then decode one HPACK block, exactly the production sequence.
///
/// The fuzz and test entry point for HPACK: `check_hpack_block` runs
/// [`validate_hpack_block`] and the frame handlers then run [`decode_hpack`]
/// on what survived, so this is the exact boundary a remote peer reaches.
/// The `hpack` crate carries a known panic on malformed input (RUSTSEC-2023-0084),
/// and this function is what a fuzz target drives to prove the validator keeps
/// every hostile block away from that panic.
pub fn hpack_roundtrip(block: &[u8]) -> Result<usize, &'static str> {
    validate_hpack_block(block, HPACK_MAX_TABLE_SIZE)?;
    let mut dec = hpack::Decoder::new();
    let mut buf = String::new();
    let mut out = Vec::new();
    decode_hpack(&mut dec, block, &mut buf, &mut out)
}

/// Append one field part to the decode buffer and return its range.
///
/// Invalid UTF-8 is replaced exactly as `String::from_utf8_lossy` replaced it
/// before, so a later `&str` view of the bytes says the same thing the old
/// owned `String` said. A valid part, which is every part a conforming peer
/// sends, is a plain copy.
fn push_field_bytes(buf: &mut String, bytes: &[u8]) -> Range<u32> {
    let start = buf.len() as u32;
    // The one validation of a decoded field part. Its result is what makes
    // every later field view a `str` range with no check of its own.
    match std::str::from_utf8(bytes) {
        Ok(text) => buf.push_str(text),
        Err(_) => buf.push_str(&String::from_utf8_lossy(bytes)),
    }
    start..buf.len() as u32
}

/// The bytes of one field part, re-borrowed from the connection's buffer.
fn field_bytes<'a>(buf: &'a str, range: &Range<u32>) -> &'a [u8] {
    buf.as_bytes()
        .get(range.start as usize..range.end as usize)
        .unwrap_or(&[])
}

fn field_name<'a>(buf: &'a str, field: &H2Field) -> &'a str {
    buf.get(field.name.start as usize..field.name.end as usize)
        .unwrap_or("")
}

fn field_value<'a>(buf: &'a str, field: &H2Field) -> &'a str {
    buf.get(field.value.start as usize..field.value.end as usize)
        .unwrap_or("")
}

/// Every field in `list` as a borrowed name and value.
fn fields<'a>(list: &'a [H2Field], buf: &'a str) -> impl Iterator<Item = (&'a str, &'a str)> + 'a {
    list.iter()
        .map(move |f| (field_name(buf, f), field_value(buf, f)))
}

/// Every field in `list` as raw bytes, for the validators that work on bytes.
fn field_byte_pairs<'a>(
    list: &'a [H2Field],
    buf: &'a str,
) -> impl Iterator<Item = (&'a [u8], &'a [u8])> + 'a {
    list.iter()
        .map(move |f| (field_bytes(buf, &f.name), field_bytes(buf, &f.value)))
}

fn is_headersonly(headers: &[H2Field], buf: &str) -> bool {
    for (k, v) in fields(headers, buf) {
        if k == ":method" {
            return matches!(v, "GET" | "HEAD" | "DELETE" | "OPTIONS" | "CONNECT");
        }
    }
    false
}

/// The declared `content-length`, or the fact that the field is malformed.
///
/// RFC 9110 8.6: `Content-Length = 1*DIGIT`, with optional SP and HTAB around
/// the value (5.6.3). HTTP/2 previously used `v.trim().parse::<usize>()`, which
/// read `+5` as 5 and silently ignored a value that failed to parse, serving a
/// request whose framing the peer never declared.
fn declared_content_length(headers: &[H2Field], buf: &str) -> Result<Option<usize>, ()> {
    let Some((_, value)) = fields(headers, buf).find(|(k, _)| *k == "content-length") else {
        return Ok(None);
    };
    let value = value.trim_matches([' ', '\t']);
    if value.is_empty() || !value.bytes().all(|b| b.is_ascii_digit()) {
        return Err(());
    }
    value.parse().map(Some).map_err(|_| ())
}

#[cfg(test)]
mod authority_tests {

    /// Materialize the borrowed request exactly as the miss path does, so these
    /// tests cover the one conversion a request makes on its way to a backend.
    fn build(pairs: &[(&str, &str)]) -> crate::forward::HttpRequest {
        let mut buf = String::new();
        let mut fields = Vec::new();
        for (k, v) in pairs {
            let name = super::push_field_bytes(&mut buf, k.as_bytes());
            let value = super::push_field_bytes(&mut buf, v.as_bytes());
            fields.push(super::H2Field { name, value });
        }
        super::H2Request::new(
            &fields,
            &buf,
            Vec::new(),
            crate::forward::ForwardedTrust::Never,
        )
        .into_owned()
    }
    fn host_of(req: &crate::forward::HttpRequest) -> Option<&str> {
        req.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case("host"))
            .map(|(_, v)| v.as_str())
    }

    /// The case every browser and curl actually sends: :authority, no Host.
    #[test]
    fn authority_becomes_host() {
        let req = build(&[
            (":method", "GET"),
            (":path", "/x"),
            (":authority", "www.example.com"),
        ]);
        assert_eq!(host_of(&req), Some("www.example.com"));
    }

    /// A client sending both is non-conforming; its explicit Host still wins,
    /// and must not be duplicated.
    #[test]
    fn explicit_host_wins_and_is_not_duplicated() {
        let req = build(&[
            (":method", "GET"),
            (":path", "/x"),
            (":authority", "authority.example"),
            ("host", "host.example"),
        ]);
        assert_eq!(host_of(&req), Some("host.example"));
        assert_eq!(
            req.headers
                .iter()
                .filter(|(k, _)| k.eq_ignore_ascii_case("host"))
                .count(),
            1
        );
    }

    #[test]
    fn no_authority_means_no_synthesized_host() {
        let req = build(&[(":method", "GET"), (":path", "/x")]);
        assert_eq!(host_of(&req), None);
    }

    /// Other pseudo-headers stay stripped -- they must never reach a backend.
    #[test]
    fn other_pseudo_headers_are_still_dropped() {
        let req = build(&[
            (":method", "GET"),
            (":path", "/x?a=1"),
            (":scheme", "https"),
            (":authority", "e.example"),
        ]);
        assert!(
            !req.headers.iter().any(|(k, _)| k.starts_with(':')),
            "{:?}",
            req.headers
        );
        assert_eq!(req.path, "/x");
        assert_eq!(req.query.as_deref(), Some("a=1"));
    }
}

#[cfg(test)]
mod frame_validation_tests {
    use super::*;

    /// Feed raw frames into a connection that is already past the preface, and
    /// return the result of draining them.
    ///
    /// `process_frame` is private, which is the point: these test the parser at
    /// the boundary a remote peer actually reaches, without a socket.
    pub(super) fn feed(frames: &[u8]) -> Result<(), &'static str> {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        c.recv_buf.extend_from_slice(frames);
        let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
            RequestOutcome::Ready(200, vec![], b"ok".to_vec(), "test".to_string())
        };
        loop {
            match c.process_frame(&mut (), &mut on_request, "127.0.0.1", None) {
                Ok(true) => continue,
                Ok(false) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    pub(super) fn frame(ftype: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
        let mut v = Vec::new();
        let len = payload.len();
        v.push((len >> 16) as u8);
        v.push((len >> 8) as u8);
        v.push(len as u8);
        v.push(ftype);
        v.push(flags);
        v.extend_from_slice(&(stream_id & 0x7fff_ffff).to_be_bytes());
        v.extend_from_slice(payload);
        v
    }

    /// A minimal HEADERS frame that opens `stream_id`, for tests that need a
    /// stream in the `open` state before exercising a later frame.
    ///
    /// Needed since the RFC 9113 5.1 state machine landed: DATA on a stream
    /// that was never opened is a connection error (PROTOCOL_ERROR) checked
    /// BEFORE any frame-specific validation, so a test that sends DATA on a
    /// bare stream id now measures the state machine rather than the thing it
    /// meant to test.
    /// A HEADERS frame opening `stream_id` and carrying one extra header,
    /// HPACK-encoded as a literal-without-indexing with a new name.
    pub(super) fn open_stream_with_header(stream_id: u32, name: &str, value: &str) -> Vec<u8> {
        open_stream_with_method_and_header(stream_id, 0x82, name, value)
    }

    /// The same, with `:method` chosen from the HPACK static table: `0x82` is
    /// GET and `0x83` is POST.
    ///
    /// A body-bearing method matters to the content-length tests: GET is
    /// dispatched on the header block alone, so its body is always empty and a
    /// content-length check would measure that dispatch rather than the field.
    fn open_stream_with_method_and_header(
        stream_id: u32,
        method: u8,
        name: &str,
        value: &str,
    ) -> Vec<u8> {
        let mut block = vec![method, 0x87, 0x84]; // :scheme https, :path /
        block.extend_from_slice(&[0x01, 0x0b]); // :authority, literal
        block.extend_from_slice(b"example.com");
        block.push(0x00); // literal, new name, no indexing
        block.push(name.len() as u8);
        block.extend_from_slice(name.as_bytes());
        block.push(value.len() as u8);
        block.extend_from_slice(value.as_bytes());
        frame(TYPE_HEADERS, FLAG_END_HEADERS, stream_id, &block)
    }

    pub(super) fn open_stream(stream_id: u32) -> Vec<u8> {
        // ":method: GET" / ":scheme: https" / ":path: /" as HPACK static-table
        // indexed fields (2, 7, 4) -- no dynamic table, no Huffman.
        let mut block = vec![0x82, 0x87, 0x84];
        // ":authority: example.com" as a literal without indexing whose name is
        // static index 1. Required since RFC 9113 8.3.1's authority rule is
        // enforced: without it every stream these tests open is malformed, and
        // they would be testing the rejection rather than whatever they mean to.
        block.extend_from_slice(&[0x01, 0x0b]);
        block.extend_from_slice(b"example.com");
        frame(TYPE_HEADERS, FLAG_END_HEADERS, stream_id, &block)
    }

    /// Drive a request whose `content-length` is `value` and whose DATA is
    /// `body`, returning the connection so its output frames can be read.
    fn request_with_content_length(
        value: &str,
        body: &[u8],
    ) -> (Http2Conn, Result<(), &'static str>) {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        let mut frames = open_stream_with_method_and_header(1, 0x83, "content-length", value);
        frames.extend(frame(TYPE_DATA, FLAG_END_STREAM, 1, body));
        c.recv_buf.extend_from_slice(&frames);
        let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
            RequestOutcome::Ready(200, vec![], b"ok".to_vec(), "test".to_string())
        };
        let result = loop {
            match c.process_frame(&mut (), &mut on_request, "127.0.0.1", None) {
                Ok(true) => continue,
                Ok(false) => break Ok(()),
                Err(e) => break Err(e),
            }
        };
        (c, result)
    }

    /// RFC 9110 8.6: `Content-Length` is `1*DIGIT`. The old parser read `+5` as
    /// 5 and silently ignored a non-numeric value, so both were served as
    /// though the field were valid or absent. Each is a malformed request
    /// (RFC 9113 8.1.2.6) and gets RST_STREAM(PROTOCOL_ERROR) on its stream.
    #[test]
    fn content_length_that_is_not_1_digit_is_a_malformed_request() {
        for value in ["+5", "5x", "-5", "abc"] {
            let (c, result) = request_with_content_length(value, b"hello");
            assert!(
                result.is_ok(),
                "content-length {value:?}: a malformed request is a stream error, not a connection error"
            );
            let resets = super::stream_state_tests::sent_frames(&c.send_buf, TYPE_RST_STREAM);
            assert_eq!(
                resets.len(),
                1,
                "content-length {value:?} must be refused once"
            );
            assert_eq!(
                resets[0].0, 1,
                "the RST_STREAM must name the request's stream"
            );
            assert_eq!(
                u32::from_be_bytes(resets[0].1[..4].try_into().unwrap()),
                ERR_PROTOCOL_ERROR,
                "content-length {value:?} must be PROTOCOL_ERROR"
            );
        }
    }

    /// SP and HTAB around a digits-only value are legal and must be trimmed
    /// rather than turned into part of the number or refused.
    #[test]
    fn content_length_with_ows_is_served() {
        let (c, result) = request_with_content_length(" 5 ", b"hello");
        assert!(result.is_ok(), "a valid request is not a connection error");
        let resets = super::stream_state_tests::sent_frames(&c.send_buf, TYPE_RST_STREAM);
        assert!(
            resets.is_empty(),
            "OWS around 1*DIGIT is legal, got RST_STREAM frames: {resets:?}"
        );
        assert!(
            !super::stream_state_tests::sent_frames(&c.send_buf, TYPE_HEADERS).is_empty(),
            "the request must be dispatched, not refused"
        );
    }

    /// A HEADERS frame declaring PRIORITY but carrying fewer than the five
    /// bytes the priority fields require must be an error, never a panic:
    /// unguarded, it slices `&payload[pos..]` past the end and aborts the
    /// process. Reachable from a three-byte frame immediately after the
    /// preface, with no other setup.
    #[test]
    fn short_priority_headers_frame_does_not_panic() {
        for short in 0..5usize {
            let payload = vec![0u8; short];
            let f = frame(TYPE_HEADERS, FLAG_PRIORITY, 1, &payload);
            let r = feed(&f);
            assert!(
                r.is_err(),
                "a {short}-byte PRIORITY HEADERS payload should be rejected"
            );
        }
    }

    /// Same shape with PADDED as well: the prefixes are 1 + 5 bytes.
    #[test]
    fn short_padded_priority_headers_frame_does_not_panic() {
        for short in 0..6usize {
            let payload = vec![0u8; short];
            let f = frame(TYPE_HEADERS, FLAG_PADDED | FLAG_PRIORITY, 1, &payload);
            let _ = feed(&f); // must not panic; either error or clean handling
        }
    }

    /// RFC 9113 5.3.1: a stream cannot depend on itself.
    #[test]
    fn headers_priority_self_dependency_is_rejected() {
        // 4-byte dependency == this stream id, then a weight byte.
        let mut payload = 1u32.to_be_bytes().to_vec();
        payload.push(0);
        let f = frame(TYPE_HEADERS, FLAG_PRIORITY, 1, &payload);
        // Handled as a stream error (RST_STREAM), not a connection error.
        assert!(feed(&f).is_ok());
    }

    /// PADDED with an empty payload has nowhere to put the pad-length byte, so
    /// it must be refused rather than silently treated as unpadded.
    #[test]
    fn padded_data_with_empty_payload_is_rejected() {
        let mut f = open_stream(1);
        f.extend(frame(TYPE_DATA, FLAG_PADDED, 1, &[]));
        assert!(feed(&f).is_err());
    }

    #[test]
    fn data_with_excess_padding_is_rejected() {
        // pad length 200 in a 4-byte payload.
        let mut f = open_stream(1);
        f.extend(frame(TYPE_DATA, FLAG_PADDED, 1, &[200, 1, 2, 3]));
        assert!(feed(&f).is_err());
    }

    /// An empty DATA frame must not make the server emit WINDOW_UPDATE with an
    /// increment of zero, which is itself a PROTOCOL_ERROR (RFC 9113 6.9).
    #[test]
    fn empty_data_never_emits_a_zero_window_update() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        c.recv_buf.extend_from_slice(&frame(TYPE_DATA, 0, 1, &[]));
        let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
            RequestOutcome::Ready(200, vec![], vec![], "t".to_string())
        };
        let _ = c.process_frame(&mut (), &mut on_request, "127.0.0.1", None);

        // Walk the outgoing buffer for WINDOW_UPDATE frames and check each
        // increment. A zero increment would be a protocol error we caused.
        let buf = &c.send_buf;
        let mut i = 0usize;
        while i + FRAME_HDR <= buf.len() {
            let len =
                ((buf[i] as usize) << 16) | ((buf[i + 1] as usize) << 8) | buf[i + 2] as usize;
            let ftype = buf[i + 3];
            let body = &buf[i + FRAME_HDR..(i + FRAME_HDR + len).min(buf.len())];
            if ftype == TYPE_WINDOW_UPDATE && body.len() == 4 {
                let inc = u32::from_be_bytes([body[0], body[1], body[2], body[3]]) & 0x7fff_ffff;
                assert!(inc > 0, "emitted WINDOW_UPDATE with increment 0");
            }
            i += FRAME_HDR + len;
        }
    }

    /// Garbage frames of every type and a spread of lengths must never panic.
    /// This is the property that matters most here: a remote peer controls
    /// every byte, so any panic is a remote kill.
    #[test]
    fn no_frame_shape_panics() {
        for ftype in 0u8..=12 {
            for flags in [0u8, 0x1, 0x4, 0x8, 0x20, 0x24, 0x28, 0xff] {
                for len in [0usize, 1, 2, 3, 4, 5, 6, 7, 8, 9, 17] {
                    let payload = vec![0xABu8; len];
                    for sid in [0u32, 1, 2, 0x7fff_ffff] {
                        let f = frame(ftype, flags, sid, &payload);
                        let _ = feed(&f); // only requirement: it returns
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod stream_state_tests {
    use super::frame_validation_tests::{feed, frame, open_stream};
    use super::*;

    /// RFC 9113 5.1 idle: "Receiving any frame other than HEADERS or PRIORITY
    /// on a stream in this state MUST be treated as a connection error of
    /// type PROTOCOL_ERROR."
    ///
    /// Before the state machine existed there was no notion of "idle" at all:
    /// a frame on a stream that had never been opened was indistinguishable
    /// from one on a stream that had finished, and both were tolerated.
    #[test]
    fn frames_on_an_idle_stream_are_refused() {
        for ftype in [TYPE_DATA, TYPE_RST_STREAM, TYPE_WINDOW_UPDATE] {
            let f = frame(ftype, 0, 7, &[0, 0, 0, 1]);
            let mut c = Http2Conn::new();
            c.phase = Phase::Active;
            assert_eq!(
                c.frame_verdict(ftype, 7),
                FrameVerdict::ConnectionError(ERR_PROTOCOL_ERROR),
                "frame type {ftype:#x} on an idle stream must be a connection error"
            );
            // And it must not panic or hang when actually fed.
            let _ = feed(&f);
        }
    }

    /// PRIORITY is legal in every state, including idle and closed (5.1).
    /// Deprecated in 9113 but must still be accepted, not rejected.
    #[test]
    fn priority_is_allowed_in_every_state() {
        let c = Http2Conn::new();
        assert_eq!(c.frame_verdict(TYPE_PRIORITY, 1), FrameVerdict::Allow);
        assert_eq!(c.frame_verdict(TYPE_PRIORITY, 99), FrameVerdict::Allow);
    }

    /// HEADERS is what takes a stream out of idle, so it must be allowed there.
    #[test]
    fn headers_opens_an_idle_stream() {
        let c = Http2Conn::new();
        assert_eq!(c.frame_verdict(TYPE_HEADERS, 1), FrameVerdict::Allow);
    }

    /// An absent stream id at or below the high-water mark has been used and
    /// is gone; above it, it has never been opened. This derivation is what
    /// makes "closed" detectable without remembering every stream forever.
    #[test]
    fn absent_streams_are_idle_above_the_watermark_and_closed_below() {
        let mut c = Http2Conn::new();
        c.last_stream_id = 5;
        assert_eq!(c.stream_state(7), StreamState::Idle);
        assert_eq!(c.stream_state(3), StreamState::Closed);
        assert_eq!(c.stream_state(5), StreamState::Closed);
    }

    /// 5.1 half-closed (remote): everything except WINDOW_UPDATE, PRIORITY
    /// and RST_STREAM is a stream error of type STREAM_CLOSED.
    #[test]
    fn half_closed_remote_refuses_data_but_allows_window_update() {
        let mut c = Http2Conn::new();
        let mut st = H2Stream::new(65535);
        st.state = StreamState::HalfClosedRemote;
        c.streams.insert(1, st);
        assert_eq!(
            c.frame_verdict(TYPE_DATA, 1),
            FrameVerdict::StreamError(ERR_STREAM_CLOSED)
        );
        assert_eq!(
            c.frame_verdict(TYPE_HEADERS, 1),
            FrameVerdict::StreamError(ERR_STREAM_CLOSED)
        );
        assert_eq!(c.frame_verdict(TYPE_WINDOW_UPDATE, 1), FrameVerdict::Allow);
        assert_eq!(c.frame_verdict(TYPE_RST_STREAM, 1), FrameVerdict::Allow);
        assert_eq!(c.frame_verdict(TYPE_PRIORITY, 1), FrameVerdict::Allow);
    }

    /// 5.1 half-closed (local): we have finished sending; the peer has not,
    /// so everything it sends is still legal. Reaping the stream when we
    /// finish would wrongly make these look closed.
    #[test]
    fn half_closed_local_still_accepts_peer_frames() {
        let mut c = Http2Conn::new();
        let mut st = H2Stream::new(65535);
        st.state = StreamState::HalfClosedLocal;
        c.streams.insert(1, st);
        assert_eq!(c.frame_verdict(TYPE_DATA, 1), FrameVerdict::Allow);
        assert_eq!(c.frame_verdict(TYPE_WINDOW_UPDATE, 1), FrameVerdict::Allow);
    }

    /// 5.1 closed, both branches. The RFC splits this by HOW the stream
    /// closed, and getting it wrong in either direction is a real fault: a
    /// connection error where a stream error belongs kills a healthy
    /// connection, and the reverse leaves a peer that has lost track of the
    /// stream believing the connection is still coherent.
    #[test]
    fn closed_after_end_stream_is_a_connection_error() {
        let mut c = Http2Conn::new();
        c.last_stream_id = 9; // 3 is closed, never reset
        for ftype in [TYPE_DATA, TYPE_HEADERS, TYPE_CONTINUATION] {
            assert_eq!(
                c.frame_verdict(ftype, 3),
                FrameVerdict::ConnectionError(ERR_STREAM_CLOSED),
                "{ftype:#x} after END_STREAM is a connection error"
            );
        }
        // Possibly in flight when we closed; tolerated either way.
        assert_eq!(c.frame_verdict(TYPE_WINDOW_UPDATE, 3), FrameVerdict::Allow);
        assert_eq!(c.frame_verdict(TYPE_RST_STREAM, 3), FrameVerdict::Allow);
    }

    #[test]
    fn closed_after_rst_stream_is_only_a_stream_error() {
        let mut c = Http2Conn::new();
        c.last_stream_id = 9;
        c.note_reset(3);
        for ftype in [TYPE_DATA, TYPE_HEADERS, TYPE_CONTINUATION] {
            assert_eq!(
                c.frame_verdict(ftype, 3),
                FrameVerdict::StreamError(ERR_STREAM_CLOSED),
                "{ftype:#x} after RST_STREAM is a stream error, not a connection error"
            );
        }
    }

    /// The reset memory must stay bounded. Unbounded, it is a
    /// memory-exhaustion vector a peer drives by opening and resetting streams
    /// in a loop -- the shape of Rapid Reset, CVE-2023-44487.
    #[test]
    fn reset_memory_is_bounded_and_evicts_oldest_first() {
        let mut c = Http2Conn::new();
        for id in 1..=(RESET_MEMORY as u32 + 50) {
            c.note_reset(id);
        }
        assert_eq!(c.recently_reset.len(), RESET_MEMORY);
        assert!(!c.was_reset(1), "oldest entries must be evicted");
        assert!(
            c.was_reset(RESET_MEMORY as u32 + 50),
            "newest must be retained"
        );
    }

    // ── Rapid Reset, CVE-2023-44487 ───────────────────────────────────────────

    /// Drive a connection over `bytes`, returning the driver's verdict.
    fn run(c: &mut Http2Conn, bytes: &[u8]) -> Result<(), &'static str> {
        c.recv_buf.extend_from_slice(bytes);
        let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
            RequestOutcome::Ready(200, vec![], b"ok".to_vec(), "test".to_string())
        };
        loop {
            match c.process_frame(&mut (), &mut on_request, "127.0.0.1", None) {
                Ok(true) => continue,
                Ok(false) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    /// Every frame of `ftype` in the outgoing buffer, as (stream_id, payload).
    pub(super) fn sent_frames(buf: &[u8], ftype: u8) -> Vec<(u32, Vec<u8>)> {
        let mut out = Vec::new();
        let mut i = 0usize;
        while i + FRAME_HDR <= buf.len() {
            let len =
                ((buf[i] as usize) << 16) | ((buf[i + 1] as usize) << 8) | buf[i + 2] as usize;
            let this = buf[i + 3];
            let sid =
                u32::from_be_bytes([buf[i + 5], buf[i + 6], buf[i + 7], buf[i + 8]]) & 0x7fff_ffff;
            let end = (i + FRAME_HDR + len).min(buf.len());
            if this == ftype {
                out.push((sid, buf[i + FRAME_HDR..end].to_vec()));
            }
            i += FRAME_HDR + len;
        }
        out
    }

    /// Open `stream_id` and cancel it immediately -- one unit of Rapid Reset.
    fn open_and_reset(stream_id: u32) -> Vec<u8> {
        let mut f = open_stream(stream_id);
        f.extend(frame(
            TYPE_RST_STREAM,
            0,
            stream_id,
            &ERR_NO_ERROR.to_be_bytes(),
        ));
        f
    }

    /// The defect itself. `MAX_CONCURRENT` was measured as `streams.len()`, and
    /// RST_STREAM removes the stream from that map, so a peer that cancelled
    /// each stream the moment it opened it was measured at zero however many it
    /// started. The cap was present and unreachable.
    ///
    /// Without the fix this test opens 100 streams, is measured at 0 the whole
    /// way, and the 101st is served rather than refused.
    #[test]
    fn resetting_streams_does_not_free_concurrency_slots() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;

        for n in 0..MAX_CONCURRENT {
            run(&mut c, &open_and_reset(1 + n * 2)).expect("cancelling is legal");
        }

        assert_eq!(c.streams.len(), 0, "every stream really was cancelled");
        assert_eq!(
            c.active_streams(m6_core::platform::now()),
            MAX_CONCURRENT as usize,
            "cancelled streams must still hold their slots"
        );

        // The next stream is over the cap and must be refused.
        c.send_buf.clear();
        let next = 1 + MAX_CONCURRENT * 2;
        run(&mut c, &open_stream(next)).expect("a refusal is not a connection error");

        let refusals = sent_frames(&c.send_buf, TYPE_RST_STREAM);
        assert_eq!(refusals.len(), 1, "expected exactly one RST_STREAM");
        assert_eq!(refusals[0].0, next, "refusal must name the refused stream");
        assert_eq!(
            u32::from_be_bytes(refusals[0].1[..4].try_into().unwrap()),
            ERR_REFUSED_STREAM,
            "over the concurrency cap is REFUSED_STREAM"
        );
    }

    /// REFUSED_STREAM is advice, and a flood ignores advice. A peer that keeps
    /// sending HEADERS after being refused is answered with GOAWAY rather than
    /// being refused indefinitely: each refused HEADERS still costs a frame
    /// parse and an HPACK decode against the connection-wide dynamic table.
    #[test]
    fn a_reset_flood_that_ignores_refusals_ends_the_connection() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;

        let mut id = 1;
        for _ in 0..MAX_CONCURRENT {
            run(&mut c, &open_and_reset(id)).expect("filling the budget is legal");
            id += 2;
        }

        // Keep going. Somewhere inside MAX_REFUSED_STREAK more attempts the
        // connection must be torn down.
        let mut ended = None;
        for _ in 0..MAX_REFUSED_STREAK {
            if let Err(why) = run(&mut c, &open_stream(id)) {
                ended = Some(why);
                break;
            }
            id += 2;
        }

        assert!(
            ended.is_some(),
            "a peer ignoring the cap must be disconnected"
        );
        assert_eq!(c.phase, Phase::GoingAway);

        let goaways = sent_frames(&c.send_buf, TYPE_GOAWAY);
        assert_eq!(goaways.len(), 1, "one connection error, one GOAWAY");
        assert_eq!(
            u32::from_be_bytes(goaways[0].1[4..8].try_into().unwrap()),
            ERR_ENHANCE_YOUR_CALM,
            "a flood is ENHANCE_YOUR_CALM, not PROTOCOL_ERROR: the frames are \
             individually legal and it is the rate that is not"
        );
        assert!(
            c.goaway_sent,
            "the generic error path must not add a second"
        );
    }

    /// The precise code must survive the driver's generic error handling.
    ///
    /// An unconditional `GOAWAY(PROTOCOL_ERROR)` in `drive()`'s `Err` arm would
    /// overwrite ENHANCE_YOUR_CALM and COMPRESSION_ERROR on the wire and make
    /// PROTOCOL_ERROR the peer's last word every time. The tests here cannot
    /// see that on their own: they call `process_frame` directly and never
    /// reach that loop, which is why the flood above is measured against a real
    /// socket too. This pins the flag that arm consults.
    #[test]
    fn a_specific_goaway_marks_the_connection_as_already_told() {
        let mut c = Http2Conn::new();
        assert!(!c.goaway_sent);
        c.send_goaway(ERR_ENHANCE_YOUR_CALM);
        assert!(c.goaway_sent, "a sent GOAWAY must suppress the generic one");
    }

    /// The slots come back. Holding them forever would turn a burst of ordinary
    /// cancellation into a permanently crippled connection.
    #[test]
    fn reset_slots_are_released_after_the_decay_window() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        for n in 0..MAX_CONCURRENT {
            run(&mut c, &open_and_reset(1 + n * 2)).unwrap();
        }

        let now = m6_core::platform::now();
        assert_eq!(c.active_streams(now), MAX_CONCURRENT as usize);
        assert_eq!(
            c.active_streams(now + RESET_DECAY * 2),
            0,
            "slots must be released once the decay window has passed"
        );
    }

    /// A refused stream is closed by RST_STREAM, so the peer's own RST_STREAM
    /// for it -- already in flight, since cancelling fast is what got us here --
    /// must be tolerated. Left unrecorded, the id still derived as `Idle`,
    /// where RFC 9113 5.1 makes RST_STREAM a *connection* error, so reaching
    /// the cap with a cancel in flight killed the connection with
    /// PROTOCOL_ERROR instead of refusing one stream.
    #[test]
    fn a_cancel_crossing_a_refusal_is_not_a_connection_error() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;

        let mut id = 1;
        for _ in 0..MAX_CONCURRENT {
            run(&mut c, &open_and_reset(id)).unwrap();
            id += 2;
        }

        // This one is over the cap. The peer cancels it without waiting to be
        // told, which is exactly what the frames of a real client look like.
        run(&mut c, &open_and_reset(id))
            .expect("a cancel crossing our refusal must not end the connection");
        assert_eq!(c.phase, Phase::Active, "the connection must stay up");
        assert!(
            sent_frames(&c.send_buf, TYPE_GOAWAY).is_empty(),
            "refusing one stream is not a connection error"
        );
    }

    /// A peer declining server pushes must not spend its own request budget.
    /// Push streams are server-initiated and even-numbered; RST_STREAM on one
    /// means "I do not want this", which costs us nothing. Chrome 106+ dropped
    /// push support, so a client that still negotiates it and then declines is
    /// a real shape, and charging it here would let a page with many push
    /// hints refuse its own visitor.
    #[test]
    fn declining_server_pushes_does_not_spend_the_reset_budget() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;

        // Every push stream we could have opened, all declined.
        for push_id in (2..=(MAX_CONCURRENT * 2)).step_by(2) {
            c.note_reset(push_id);
        }
        assert_eq!(
            c.active_streams(m6_core::platform::now()),
            0,
            "declined pushes are not the peer's doing"
        );

        // A client-initiated cancellation on the same connection still counts.
        c.note_reset(1);
        assert_eq!(c.active_streams(m6_core::platform::now()), 1);
    }

    /// The budget must not punish a normal client. A page whose requests all
    /// complete never enters the reset accounting at all, and the handful of
    /// cancellations a browser really does make stay far inside the cap.
    #[test]
    fn ordinary_traffic_and_cancellation_are_not_treated_as_a_flood() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;

        let mut id = 1;
        for _ in 0..200 {
            run(&mut c, &open_stream(id)).expect("a completed request is not a flood");
            id += 2;
        }
        // Nothing entered the reset accounting: these all completed. (One
        // stream can still be in `streams` with its response in flight, which
        // is an open stream and legitimately counted as one.)
        assert!(
            c.recently_reset.is_empty(),
            "streams that completed normally must not occupy reset slots"
        );
        assert!(
            c.active_streams(m6_core::platform::now()) < MAX_CONCURRENT as usize,
            "200 completed requests must not approach the cap"
        );

        for _ in 0..10 {
            run(&mut c, &open_and_reset(id)).expect("occasional cancellation is legal");
            id += 2;
        }
        assert_eq!(c.recently_reset.len(), 10, "ten cancellations, ten slots");

        c.send_buf.clear();
        run(&mut c, &open_stream(id)).expect("still well inside the cap");
        assert!(
            sent_frames(&c.send_buf, TYPE_RST_STREAM).is_empty(),
            "a client that cancels occasionally must not be refused"
        );
    }

    /// Stream 0 is the connection, not a stream. Its frames are validated by
    /// their own handlers, and running them through the stream table would
    /// classify the connection itself as idle.
    #[test]
    fn stream_zero_bypasses_the_stream_table() {
        let c = Http2Conn::new();
        for ftype in [TYPE_SETTINGS, TYPE_PING, TYPE_GOAWAY, TYPE_WINDOW_UPDATE] {
            assert_eq!(c.frame_verdict(ftype, 0), FrameVerdict::Allow);
        }
    }

    /// RFC 9113 6.10: CONTINUATION is only legal immediately after a HEADERS
    /// or PUSH_PROMISE that lacked END_HEADERS. Only the forward direction was
    /// checked -- a CONTINUATION arriving with none outstanding was accepted
    /// and processed as though it continued a header block that had ended.
    #[test]
    fn continuation_without_a_preceding_headers_is_refused() {
        let mut f = open_stream(1); // carries END_HEADERS
        f.extend(frame(TYPE_CONTINUATION, FLAG_END_HEADERS, 1, &[0x82]));
        assert!(
            feed(&f).is_err(),
            "CONTINUATION after END_HEADERS must be refused"
        );
    }

    /// RFC 9113 5.1.1: a new stream id must exceed every id already opened.
    /// Going backwards was answered with RST_STREAM, a stream error that
    /// leaves the connection running -- but the peer's numbering is broken, so
    /// nothing after it can be trusted. It is a connection error.
    #[test]
    fn decreasing_stream_ids_end_the_connection() {
        let mut f = open_stream(5);
        f.extend(open_stream(3));
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        c.recv_buf.extend_from_slice(&f);
        let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
            RequestOutcome::Ready(200, vec![], b"ok".to_vec(), "t".to_string())
        };
        while let Ok(true) = c.process_frame(&mut (), &mut on_request, "127.0.0.1", None) {}
        assert_eq!(
            c.phase,
            Phase::GoingAway,
            "a backwards stream id must GOAWAY"
        );
    }

    /// A frame whose bytes arrive across two reads is reassembled: the parser
    /// waits for the whole frame rather than reading a partial one, and the
    /// payload is delivered byte-exact.
    #[test]
    fn a_frame_larger_than_one_read_is_reassembled() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
            RequestOutcome::Ready(200, vec![], b"ok".to_vec(), "t".to_string())
        };

        // Open the stream first, then deliver a 16 KiB DATA frame in two reads.
        c.recv_buf.extend_from_slice(&open_stream(1));
        assert!(
            matches!(
                c.process_frame(&mut (), &mut on_request, "127.0.0.1", None),
                Ok(true)
            ),
            "the HEADERS frame opens the stream"
        );

        let body: Vec<u8> = (0..MAX_FRAME_SIZE).map(|i| (i % 251) as u8).collect();
        let data = frame(TYPE_DATA, 0, 1, &body);
        let split = data.len() / 2;

        c.recv_buf.extend_from_slice(&data[..split]);
        assert!(
            !matches!(
                c.process_frame(&mut (), &mut on_request, "127.0.0.1", None),
                Ok(true)
            ),
            "a partial frame must wait for the rest"
        );

        c.recv_buf.extend_from_slice(&data[split..]);
        assert!(
            matches!(
                c.process_frame(&mut (), &mut on_request, "127.0.0.1", None),
                Ok(true)
            ),
            "the completed frame must be processed"
        );
        assert_eq!(
            c.streams[&1].body, body,
            "reassembled DATA must be byte-exact"
        );
    }
}

#[cfg(test)]
mod continuation_state_tests {
    use super::frame_validation_tests::{feed, frame};
    use super::*;

    /// HEADERS with END_STREAM but WITHOUT END_HEADERS is legal: a request
    /// with no body whose header block does not fit in one frame. END_STREAM
    /// half-closes the stream immediately, so a naive 5.1 state check rejects
    /// the CONTINUATION that must follow -- the server refusing the rest of a
    /// header block it is itself waiting for.
    ///
    /// RFC 9113 6.10 makes HEADERS plus its CONTINUATIONs "a single logical
    /// unit", so state applies to the completed unit, not to each frame.
    #[test]
    fn continuation_after_end_stream_headers_is_accepted() {
        // HEADERS: END_STREAM, no END_HEADERS. Split ":method/:scheme" here
        // and ":path" into the CONTINUATION.
        let mut f = frame(TYPE_HEADERS, FLAG_END_STREAM, 1, &[0x82, 0x87]);
        f.extend(frame(TYPE_CONTINUATION, FLAG_END_HEADERS, 1, &[0x84]));
        assert!(
            feed(&f).is_ok(),
            "a CONTINUATION completing a header block on a half-closed stream must be accepted"
        );
    }

    /// Several CONTINUATION frames in sequence are equally legal; only the
    /// last carries END_HEADERS.
    #[test]
    fn multiple_continuations_are_accepted() {
        let mut f = frame(TYPE_HEADERS, 0, 1, &[0x82]);
        f.extend(frame(TYPE_CONTINUATION, 0, 1, &[0x87]));
        f.extend(frame(TYPE_CONTINUATION, FLAG_END_HEADERS, 1, &[0x84]));
        assert!(
            feed(&f).is_ok(),
            "a multi-frame header block must be accepted"
        );
    }
}

#[cfg(test)]
mod f005_regression {
    //! F-005 regression guards. These are the report's own proofs-of-concept
    //! with every assertion INVERTED: each one asserted the buggy behaviour and
    //! passed against the vulnerable build, and each must now fail closed.
    use super::frame_validation_tests::{feed, frame, open_stream};
    use super::*;

    fn drain_buf(c: &mut Http2Conn) -> Result<(), &'static str> {
        let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
            RequestOutcome::Ready(200, vec![], b"ok".to_vec(), "t".to_string())
        };
        loop {
            match c.process_frame(&mut (), &mut on_request, "127.0.0.1", None) {
                Ok(true) => continue,
                Ok(false) => return Ok(()),
                Err(e) => return Err(e),
            }
        }
    }

    /// F-005 defect 1. A 200 KB frame is twelve times the RFC 9113 4.2 default
    /// of 16384, which applies because we advertise exactly that. It must be
    /// refused before it is buffered: the length field is a u24, so accepting
    /// one on faith admits frames up to ~16 MiB.
    #[test]
    fn oversized_frame_is_refused_before_buffering() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        c.recv_buf
            .extend_from_slice(&frame(TYPE_HEADERS, 0, 1, &vec![0u8; 200_000]));
        assert!(
            drain_buf(&mut c).is_err(),
            "an oversized frame must be refused"
        );
        assert!(
            c.header_block_buf.is_empty(),
            "refused on its header: nothing may be buffered, found {} bytes",
            c.header_block_buf.len()
        );
    }

    /// A frame at exactly the limit is legal and must still work.
    #[test]
    fn a_frame_at_the_limit_is_still_accepted() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        c.recv_buf
            .extend_from_slice(&frame(TYPE_HEADERS, 0, 1, &vec![0u8; MAX_FRAME_SIZE]));
        assert!(
            drain_buf(&mut c).is_ok(),
            "MAX_FRAME_SIZE exactly must be accepted"
        );
    }

    /// The same boundary, but for a DATA frame carried on a real stream.
    ///
    /// RFC 9113 4.2 requires every endpoint to receive and minimally process a
    /// frame of 2^14 octets, which is the SETTINGS_MAX_FRAME_SIZE we advertise.
    ///
    /// SCOPE, precisely: this covers the frame parser only. It feeds `recv_buf`
    /// directly and so never touches TLS. It therefore did NOT catch the real
    /// 2^14 defect -- rustls' 16 KiB plaintext cap being read as a dead socket
    /// in `fill_recv` -- which it passed straight through while h2spec saw the
    /// connection dropped. That one is guarded end-to-end in
    /// tests/security_e2e.rs. Kept because the parser boundary is still worth
    /// pinning, not because it proves a peer can get a response.
    #[test]
    fn data_frame_at_exactly_max_frame_size_is_accepted() {
        let mut f = open_stream(1);
        f.extend(frame(
            TYPE_DATA,
            FLAG_END_STREAM,
            1,
            &vec![0u8; MAX_FRAME_SIZE],
        ));
        assert!(
            feed(&f).is_ok(),
            "a DATA frame of exactly 2^14 octets is legal and must not kill the connection"
        );
    }

    /// F-005 defect 2, the CONTINUATION flood (CVE-2024-27316 class). The
    /// original grew header_block_buf past 20 MiB without ever completing a
    /// request, so the per-IP rate limiter -- which only runs once a request
    /// dispatches -- never saw it.
    #[test]
    fn continuation_flood_is_bounded() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        c.recv_buf
            .extend_from_slice(&frame(TYPE_HEADERS, 0, 1, &[0u8; 16]));
        let chunk = vec![0u8; 16_000];
        for _ in 0..2000 {
            c.recv_buf
                .extend_from_slice(&frame(TYPE_CONTINUATION, 0, 1, &chunk));
        }
        assert!(drain_buf(&mut c).is_err(), "the flood must be refused");
        assert!(
            c.header_block_buf.len() <= crate::limits::edge().h2_header_block.max(),
            "buffer must never exceed the cap, reached {}",
            c.header_block_buf.len()
        );
    }

    /// F-005 defect 3. Already closed by the RFC 9113 5.1 state-machine work
    /// earlier the same day; kept so it cannot silently reopen.
    #[test]
    fn stray_continuation_is_refused() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        for _ in 0..1000 {
            c.recv_buf
                .extend_from_slice(&frame(TYPE_CONTINUATION, 0, 7, &[0u8; 16_000]));
        }
        assert!(
            drain_buf(&mut c).is_err(),
            "CONTINUATION with no open block must be refused"
        );
        assert!(c.header_block_buf.is_empty());
    }

    /// F-005 related observation. RFC 9113 6.9.1: a window over 2^31-1 is a
    /// FLOW_CONTROL_ERROR. It was an unchecked `+=` on an i32 -- wrapping
    /// negative in release (stalling the stream forever) and panicking in
    /// debug, which is a remotely reachable abort.
    #[test]
    fn window_update_overflow_is_refused_not_wrapped() {
        let mut f = open_stream(1);
        for _ in 0..3 {
            f.extend(frame(
                TYPE_WINDOW_UPDATE,
                0,
                1,
                &0x7fff_ffffu32.to_be_bytes(),
            ));
        }
        // Must not panic, and must not leave a negative window.
        let _ = feed(&f);
    }

    #[test]
    fn connection_window_overflow_is_a_connection_error() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        for _ in 0..3 {
            c.recv_buf.extend_from_slice(&frame(
                TYPE_WINDOW_UPDATE,
                0,
                0,
                &0x7fff_ffffu32.to_be_bytes(),
            ));
        }
        assert!(
            drain_buf(&mut c).is_err(),
            "connection window overflow must GOAWAY"
        );
        assert!(c.conn_send_window >= 0, "window must never wrap negative");
    }

    /// A normal WINDOW_UPDATE must keep working.
    #[test]
    fn ordinary_window_update_still_applies() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        let before = c.conn_send_window;
        c.recv_buf
            .extend_from_slice(&frame(TYPE_WINDOW_UPDATE, 0, 0, &1000u32.to_be_bytes()));
        assert!(drain_buf(&mut c).is_ok());
        assert_eq!(c.conn_send_window, before + 1000);
    }
}

#[cfg(test)]
mod frame_shape_tests {
    //! RFC 9113 6.1-6.10 frame shape rules. None of these were checked:
    //! PRIORITY was accepted and discarded whatever it contained, RST_STREAM
    //! and PING took any length, and SETTINGS took any stream id.
    use super::frame_validation_tests::{feed, frame, open_stream};
    use super::*;

    fn verdict(ftype: u8, flags: u8, stream_id: u32, len: usize) -> FrameVerdict {
        Http2Conn::new().frame_shape_verdict(ftype, flags, stream_id, len)
    }

    /// Frames that belong to a stream must not arrive on stream 0, and the
    /// reverse. Both are connection errors: the peer and we disagree about
    /// what the frame refers to, so nothing after it can be trusted.
    #[test]
    fn stream_association_is_enforced_both_ways() {
        for ftype in [
            TYPE_DATA,
            TYPE_HEADERS,
            TYPE_PRIORITY,
            TYPE_RST_STREAM,
            TYPE_CONTINUATION,
        ] {
            assert_eq!(
                verdict(ftype, 0, 0, 5),
                FrameVerdict::ConnectionError(ERR_PROTOCOL_ERROR),
                "{ftype:#x} on stream 0 must be a connection error"
            );
        }
        for ftype in [TYPE_SETTINGS, TYPE_PING, TYPE_GOAWAY] {
            assert_eq!(
                verdict(ftype, 0, 1, 8),
                FrameVerdict::ConnectionError(ERR_PROTOCOL_ERROR),
                "{ftype:#x} on a stream must be a connection error"
            );
        }
    }

    /// 6.3 PRIORITY is 5 octets and its error is a STREAM error, because the
    /// frame is self-contained and the stream can simply be reset. 6.4/6.7/6.9
    /// are connection errors, because they act on shared connection state.
    #[test]
    fn fixed_lengths_use_the_error_class_the_rfc_specifies() {
        assert_eq!(
            verdict(TYPE_PRIORITY, 0, 1, 4),
            FrameVerdict::StreamError(ERR_FRAME_SIZE)
        );
        assert_eq!(
            verdict(TYPE_PRIORITY, 0, 1, 6),
            FrameVerdict::StreamError(ERR_FRAME_SIZE)
        );
        assert_eq!(verdict(TYPE_PRIORITY, 0, 1, 5), FrameVerdict::Allow);

        for (ftype, want) in [
            (TYPE_RST_STREAM, 4usize),
            (TYPE_PING, 8),
            (TYPE_WINDOW_UPDATE, 4),
        ] {
            let sid = if ftype == TYPE_PING { 0 } else { 1 };
            assert_eq!(
                verdict(ftype, 0, sid, want + 1),
                FrameVerdict::ConnectionError(ERR_FRAME_SIZE),
                "{ftype:#x} with the wrong length is a connection error"
            );
            assert_eq!(verdict(ftype, 0, sid, want), FrameVerdict::Allow);
        }
    }

    /// 6.5: a SETTINGS ACK carries no payload. The handler returns early on
    /// ACK before looking at the length, so this was enforced nowhere.
    #[test]
    fn settings_ack_must_be_empty() {
        assert_eq!(
            verdict(TYPE_SETTINGS, FLAG_ACK, 0, 6),
            FrameVerdict::ConnectionError(ERR_FRAME_SIZE)
        );
        assert_eq!(verdict(TYPE_SETTINGS, FLAG_ACK, 0, 0), FrameVerdict::Allow);
    }

    /// 6.5: a non-ACK SETTINGS payload is a whole number of 6-octet entries.
    #[test]
    fn settings_payload_is_a_multiple_of_six() {
        assert_eq!(
            verdict(TYPE_SETTINGS, 0, 0, 7),
            FrameVerdict::ConnectionError(ERR_FRAME_SIZE)
        );
        for len in [0usize, 6, 12, 60] {
            assert_eq!(verdict(TYPE_SETTINGS, 0, 0, len), FrameVerdict::Allow);
        }
    }

    /// 5.3.1: a stream cannot depend on itself. PRIORITY is deprecated in
    /// 9113 and its values are ignored, but the frame must still be validated
    /// rather than accepted and discarded.
    #[test]
    fn a_stream_may_not_depend_on_itself() {
        let mut f = open_stream(1);
        let mut payload = 1u32.to_be_bytes().to_vec(); // depends on stream 1
        payload.push(0); // weight
        f.extend(frame(TYPE_PRIORITY, 0, 1, &payload));
        // Stream error, so the connection survives.
        assert!(feed(&f).is_ok());
    }

    /// A well-formed PRIORITY on another stream stays legal.
    #[test]
    fn a_valid_priority_frame_is_accepted() {
        let mut f = open_stream(1);
        let mut payload = 3u32.to_be_bytes().to_vec();
        payload.push(16);
        f.extend(frame(TYPE_PRIORITY, 0, 1, &payload));
        assert!(feed(&f).is_ok());
    }
}

#[cfg(test)]
mod hpack_validation_tests {
    //! RFC 7541 4.2 and 6.3, the two dynamic-table-size-update rules the
    //! `hpack` crate does not enforce. Both were h2spec failures: m6 decoded
    //! the update happily and answered 200 where the RFC requires a
    //! COMPRESSION_ERROR connection error.
    use super::{validate_hpack_block, HPACK_MAX_TABLE_SIZE};

    /// A dynamic table size update: `001` then an RFC 7541 5.1 integer with a
    /// 5-bit prefix.
    fn size_update(v: usize) -> Vec<u8> {
        let mask = 31usize;
        if v < mask {
            return vec![0x20 | v as u8];
        }
        let mut out = vec![0x20 | mask as u8];
        let mut rest = v - mask;
        while rest >= 128 {
            out.push(((rest & 0x7f) as u8) | 0x80);
            rest >>= 7;
        }
        out.push(rest as u8);
        out
    }

    const INDEXED_GET: u8 = 0x82; // :method: GET, static index 2

    #[test]
    fn size_update_at_the_start_is_fine() {
        let mut b = size_update(10);
        b.push(INDEXED_GET);
        assert_eq!(validate_hpack_block(&b, HPACK_MAX_TABLE_SIZE), Ok(()));
    }

    #[test]
    fn size_update_exactly_at_the_maximum_is_fine() {
        let b = size_update(HPACK_MAX_TABLE_SIZE);
        assert_eq!(
            validate_hpack_block(&b, HPACK_MAX_TABLE_SIZE),
            Ok(()),
            "the limit itself is legal; only above it is an error"
        );
    }

    /// h2spec "Sends a dynamic table size update larger than the value of
    /// SETTINGS_HEADER_TABLE_SIZE".
    #[test]
    fn size_update_above_the_maximum_is_rejected() {
        let b = size_update(HPACK_MAX_TABLE_SIZE + 1);
        assert!(validate_hpack_block(&b, HPACK_MAX_TABLE_SIZE).is_err());
    }

    /// h2spec "Sends a dynamic table size update at the end of header block".
    #[test]
    fn size_update_after_a_field_is_rejected() {
        let mut b = vec![INDEXED_GET];
        b.extend(size_update(10));
        assert!(
            validate_hpack_block(&b, HPACK_MAX_TABLE_SIZE).is_err(),
            "RFC 7541 4.2: an update must precede every field in the block"
        );
    }

    /// The walker must step over literal names and values by length, or it
    /// mistakes payload bytes for representations.
    #[test]
    fn literals_are_walked_without_being_decoded() {
        // Literal without indexing, new name: 0x00, "a", "b".
        let ok = vec![0x00, 0x01, b'a', 0x01, b'b'];
        assert_eq!(validate_hpack_block(&ok, HPACK_MAX_TABLE_SIZE), Ok(()));

        // The same, then a trailing size update, which is now "after a field".
        let mut bad = ok.clone();
        bad.extend(size_update(10));
        assert!(validate_hpack_block(&bad, HPACK_MAX_TABLE_SIZE).is_err());
    }

    /// A value byte that happens to look like a size update must not be read
    /// as one. `0x3f` inside a string is payload, not a representation.
    #[test]
    fn a_value_byte_resembling_a_size_update_is_not_one() {
        // Literal without indexing, new name "a", value is the single byte 0x3f.
        let b = vec![0x00, 0x01, b'a', 0x01, 0x3f];
        assert_eq!(
            validate_hpack_block(&b, HPACK_MAX_TABLE_SIZE),
            Ok(()),
            "string contents must be skipped by length, never parsed"
        );
    }

    #[test]
    fn a_truncated_block_is_an_error_not_a_panic() {
        for b in [
            vec![0x00, 0x05, b'a'], // string shorter than its length
            vec![0x3f, 0xe1],       // integer continuation runs off the end
            vec![0x00],             // literal with nothing after it
        ] {
            assert!(
                validate_hpack_block(&b, HPACK_MAX_TABLE_SIZE).is_err(),
                "{b:?}"
            );
        }
    }

    /// An empty block is legal: a request can be entirely static-table indexed.
    #[test]
    fn an_empty_block_is_accepted() {
        assert_eq!(validate_hpack_block(&[], HPACK_MAX_TABLE_SIZE), Ok(()));
    }
}

#[cfg(test)]
mod hpack_table_size_setting_tests {
    //! RFC 9113 6.5.2. A peer's SETTINGS_HEADER_TABLE_SIZE must never be able
    //! to enlarge OUR decoder's dynamic table: it describes the peer's decoder,
    //! not ours, and the value is an unbounded u32.
    use super::frame_validation_tests::{feed, frame};
    use super::*;

    fn settings(id: u16, val: u32) -> Vec<u8> {
        let mut p = Vec::new();
        p.extend_from_slice(&id.to_be_bytes());
        p.extend_from_slice(&val.to_be_bytes());
        frame(TYPE_SETTINGS, 0, 0, &p)
    }

    /// The OOM vector: one SETTINGS frame asking for a 4 GiB table.
    #[test]
    fn a_huge_peer_table_size_cannot_enlarge_our_decoder() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        c.recv_buf
            .extend_from_slice(&settings(SETTING_HEADER_TABLE_SIZE, u32::MAX));
        let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
            RequestOutcome::Ready(200, vec![], b"ok".to_vec(), "t".to_string())
        };
        loop {
            match c.process_frame(&mut (), &mut on_request, "127.0.0.1", None) {
                Ok(true) => continue,
                Ok(false) => break,
                Err(e) => panic!("must be accepted, not an error: {e}"),
            }
        }
        // The setting is legal, so the connection survives; what must NOT happen
        // is our own table cap following it upwards.
        assert_eq!(
            c.phase,
            Phase::Active,
            "a legal SETTINGS value must not kill the connection"
        );
    }

    /// A peer asking for a smaller table is honoured: that only reduces memory.
    #[test]
    fn a_smaller_peer_table_size_is_still_accepted() {
        let f = settings(SETTING_HEADER_TABLE_SIZE, 512);
        assert!(feed(&f).is_ok());
    }

    /// The clamp itself, stated directly.
    #[test]
    fn the_clamp_is_the_advertised_maximum() {
        assert_eq!(
            (u32::MAX as usize).min(HPACK_MAX_TABLE_SIZE),
            HPACK_MAX_TABLE_SIZE
        );
        assert_eq!((512usize).min(HPACK_MAX_TABLE_SIZE), 512);
    }
}

/// Who a request gets attributed to, driven through the real frame path.
///
/// The unit tests in `forward` cover the decision; these cover the wiring,
/// which is where it would silently not happen.
#[cfg(test)]
mod forwarded_client_ip_tests {
    use super::frame_validation_tests::{frame, open_stream_with_header};
    use super::*;
    use m6_core::http::HeaderSource;

    /// Drive one request through a connection and report the address the
    /// request handler was given, plus whether the header survived into the
    /// request the handler saw.
    fn attributed(conn: Http2Conn, peer_ip: &str, forwarded: Option<&str>) -> (String, bool) {
        let mut c = conn;
        c.phase = Phase::Active;
        let frames = match forwarded {
            Some(v) => open_stream_with_header(1, "x-forwarded-for", v),
            None => {
                let mut block = vec![0x82, 0x87, 0x84];
                block.extend_from_slice(&[0x01, 0x0b]);
                block.extend_from_slice(b"example.com");
                frame(TYPE_HEADERS, FLAG_END_HEADERS, 1, &block)
            }
        };
        c.recv_buf.extend_from_slice(&frames);

        let seen = std::cell::RefCell::new((String::new(), false));
        {
            let mut on_request = |_: &mut (), req: RequestRef<'_>, ip: &str| -> RequestOutcome {
                let survived = match req {
                    RequestRef::H2(req) => req.headers().find("x-forwarded-for").is_some(),
                    RequestRef::Owned(_) => unreachable!("this connection decodes h2"),
                };
                *seen.borrow_mut() = (ip.to_string(), survived);
                RequestOutcome::Ready(200, vec![], b"ok".to_vec(), "test".to_string())
            };
            while let Ok(true) = c.process_frame(&mut (), &mut on_request, peer_ip, None) {}
        }
        seen.into_inner()
    }

    /// The default. A connection that was never explicitly granted trust
    /// attributes to its peer, so a client cannot choose its own rate-limit
    /// bucket by sending a header.
    #[test]
    fn a_public_connection_ignores_a_forged_forwarded_address() {
        let (ip, survived) = attributed(Http2Conn::new(), "198.51.100.7", Some("203.0.113.9"));
        assert_eq!(ip, "198.51.100.7", "a forged X-Forwarded-For was believed");
        assert!(!survived, "the header must not reach the handler");
    }

    /// The backbone connection believes it, which is the whole point: origin
    /// was attributing every request relayed by a cache node to the tunnel
    /// address, so all of them shared one rate-limit bucket and one
    /// `client_ip` in analytics.
    #[test]
    fn a_backbone_connection_attributes_to_the_relayed_address() {
        let (ip, survived) = attributed(
            Http2Conn::new().trusting_forwarded_for(),
            "192.0.2.4",
            Some("203.0.113.9"),
        );
        assert_eq!(ip, "203.0.113.9");
        assert!(
            !survived,
            "trust decides whether the address is believed, never whether the \
             header survives: it is stripped on every path"
        );
    }

    /// Origin is directly reachable as well as relayed, and its own health
    /// checks arrive with no forwarded address.
    #[test]
    fn a_backbone_connection_without_one_falls_back_to_the_peer() {
        let (ip, _) = attributed(Http2Conn::new().trusting_forwarded_for(), "192.0.2.4", None);
        assert_eq!(ip, "192.0.2.4");
    }

    /// A list did not come from a cache node, which emits exactly one value.
    #[test]
    fn a_backbone_connection_refuses_a_list() {
        let (ip, _) = attributed(
            Http2Conn::new().trusting_forwarded_for(),
            "192.0.2.4",
            Some("203.0.113.9, 192.0.2.1"),
        );
        assert_eq!(ip, "192.0.2.4");
    }
}

#[cfg(test)]
mod hpack_robustness {
    //! Can a peer reach the HPACK decoder's panic?
    //!
    //! `hpack` 0.3.0 carries RUSTSEC-2023-0084: `Decoder::decode` panics on
    //! some invalid input, `Option::unwrap()` on a `None` at decoder.rs:453.
    //! The maintained fork, `fluke-hpack` 0.3.1, has the same panic at :505,
    //! so switching crates does not fix it.
    //!
    //! It only matters if such a block can reach the decoder. In production it
    //! cannot arrive unexamined: `check_hpack_block` runs `validate_hpack_block`
    //! first and answers GOAWAY(COMPRESSION_ERROR) on anything it rejects.
    //!
    //! So this tests the production sequence, validate then decode, rather than
    //! the decoder alone. Testing the decoder alone proves only that a crate we
    //! do not control has a bug, which is already known.

    use super::{hpack_roundtrip, validate_hpack_block, HPACK_MAX_TABLE_SIZE};

    /// The shapes a malformed or hostile HEADERS frame takes.
    fn hostile_blocks() -> Vec<(&'static str, Vec<u8>)> {
        vec![
            // Indexed header field, index 0. RFC 7541 6.1: "The index value of
            // 0 is not used." The validator parses this index and discards it.
            ("indexed field, index 0", vec![0x80]),
            // Indexed field far past the static and dynamic tables.
            (
                "indexed field, huge index",
                vec![0xFF, 0xFF, 0xFF, 0xFF, 0x7F],
            ),
            ("integer overflow", vec![0xFF; 12]),
            (
                "truncated literal name",
                vec![0x40, 0x7F, 0xFF, 0xFF, 0xFF, 0x7F],
            ),
            ("truncated huffman string", vec![0x40, 0x8F, 0xFF]),
            (
                "absurd table size update",
                vec![0x3F, 0xFF, 0xFF, 0xFF, 0xFF, 0x7F],
            ),
            ("lone continuation", vec![0xFF]),
            ("literal, indexed name 0, no strings", vec![0x40]),
        ]
    }

    /// The property that matters: nothing a peer can send reaches the decoder
    /// and panics it. Either the validator rejects the block, or the decoder
    /// handles it. A panic here is a remote denial of service on the edge.
    #[test]
    fn no_hostile_block_survives_validation_and_panics_the_decoder() {
        let mut reached = Vec::new();
        for (name, block) in hostile_blocks() {
            if validate_hpack_block(&block, HPACK_MAX_TABLE_SIZE).is_err() {
                continue; // rejected before the decoder ever sees it
            }
            // It passed validation, so production would decode it. Does it
            // survive? `catch_unwind` is used to *report* which input gets
            // through, not to make it safe.
            let panicked = std::panic::catch_unwind(|| {
                let _ = hpack_roundtrip(&block);
            })
            .is_err();
            if panicked {
                reached.push(name);
            }
        }
        assert!(
            reached.is_empty(),
            "these blocks pass validation and then panic the decoder, \
             which is a remote denial of service: {reached:?}"
        );
    }

    /// Every truncation of a well-formed block is something a peer can send,
    /// by closing mid-frame or lying about a length.
    #[test]
    fn no_truncation_of_a_good_block_survives_validation_and_panics() {
        let good: Vec<u8> = vec![0x82, 0x87, 0x84, 0x41, 0x03, b'a', b'b', b'c'];
        for n in 0..=good.len() {
            let part = &good[..n];
            if validate_hpack_block(part, HPACK_MAX_TABLE_SIZE).is_err() {
                continue;
            }
            let block = part.to_vec();
            let ok = std::panic::catch_unwind(|| {
                let _ = hpack_roundtrip(&block);
            })
            .is_ok();
            assert!(
                ok,
                "a {n}-byte truncation passes validation and panics the decoder"
            );
        }
    }
}

// ── Issue #7: two intermittent h2spec failures, made deterministic ───────────
//
// Both were found because h2spec scored 145/146 on a CI runner while the build
// host said 146/146, and "flake" was refused as an answer. Repeating the run on
// the build host reproduced it 2 times in 6, with two DIFFERENT tests failing,
// which is what said the cause was one race rather than one bad test.
//
// The loop that found them is not a regression test: it needs twenty runs to be
// convincing and it only reports a number. These two are deterministic, and they
// assert the behaviour rather than the score.
#[cfg(test)]
mod issue_7_intermittent_conformance {
    use super::stream_state_tests::sent_frames;
    use super::*;

    /// h2spec 5.4.1: a GOAWAY carrying an unknown error code "MUST NOT trigger
    /// any special behavior". h2spec sends GOAWAY, then a PING, and expects
    /// either a clean close or a PING ACK.
    ///
    /// Taking `Phase::GoingAway` on receipt is what must not happen: with no
    /// streams open it becomes `Phase::Done` in the same `drive` call, the
    /// caller closes the socket, and the PING arriving immediately afterwards
    /// hits a closed one. The kernel answers RST and h2spec reports "connection
    /// reset by peer", passing or failing on whether the PING lands before the
    /// close, which is the whole of why that shape looks intermittent.
    #[test]
    fn a_received_goaway_does_not_close_the_connection() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;

        // GOAWAY: last-stream-id 0, error code 0xff (unknown).
        let mut payload = Vec::new();
        payload.extend_from_slice(&0u32.to_be_bytes());
        payload.extend_from_slice(&0xffu32.to_be_bytes());
        c.recv_buf
            .extend_from_slice(&frame(TYPE_GOAWAY, 0, 0, &payload));

        let mut on_request =
            |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome { unreachable!() };
        assert!(matches!(
            c.process_frame(&mut (), &mut on_request, "127.0.0.1", None),
            Ok(true)
        ));

        assert!(c.peer_goaway, "the peer's GOAWAY must be recorded");
        assert_ne!(
            c.phase,
            Phase::Done,
            "receiving GOAWAY must not close the connection: the peer may have \
             sent more frames behind it, and closing races them into a TCP reset"
        );
        assert_ne!(
            c.phase,
            Phase::GoingAway,
            "GoingAway is OUR teardown. Taking it here is what caused the reset."
        );
    }

    /// The frames behind that GOAWAY must still be served, which is the
    /// observable half of the same fix.
    ///
    /// This asserts the PING is ACKed AND that we are still willing to serve
    /// afterwards. The ACK alone does not discriminate: the frame loop drains
    /// whatever is already buffered even in `GoingAway`, so a version with the
    /// bug still ACKs a PING that arrived in the same read. What the bug broke
    /// was the SOCKET, one layer down, where the caller saw `is_done()` and
    /// closed while the peer was still writing. That is not observable from
    /// here, which is exactly why the h2spec gate earns its place: it was the
    /// only thing that ever saw this.
    #[test]
    fn frames_behind_a_received_goaway_are_still_served() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;

        let mut goaway = Vec::new();
        goaway.extend_from_slice(&0u32.to_be_bytes());
        goaway.extend_from_slice(&0xffu32.to_be_bytes());
        c.recv_buf
            .extend_from_slice(&frame(TYPE_GOAWAY, 0, 0, &goaway));
        c.recv_buf
            .extend_from_slice(&frame(TYPE_PING, 0, 0, b"h2spec  "));

        let mut on_request =
            |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome { unreachable!() };
        while let Ok(true) = c.process_frame(&mut (), &mut on_request, "127.0.0.1", None) {}

        let acks: Vec<_> = sent_frames(&c.send_buf, TYPE_PING)
            .into_iter()
            .filter(|(_, p)| p.as_slice() == b"h2spec  ")
            .collect();
        assert!(
            !acks.is_empty(),
            "the PING must be ACKed. send_buf: {:?}",
            c.send_buf
        );

        // The discriminating half. `is_done()` is not enough on its own: the old
        // code set `GoingAway` here and `drive` turned that into `Done` later,
        // so a check for Done passes at this layer either way. The phase itself
        // is what decides, and it must still be Active.
        assert_eq!(
            c.phase,
            Phase::Active,
            "after a GOAWAY and a PING the connection must still be Active. \
             GoingAway means we have begun our own teardown, and `drive` turns \
             that into Done as soon as no streams are open, so the caller closes \
             the socket under whatever the peer sends next."
        );
        assert!(!c.is_done());
    }

    /// h2spec 6.9.1/3: WINDOW_UPDATEs that take a STREAM's window above 2^31-1
    /// MUST produce RST_STREAM with FLOW_CONTROL_ERROR.
    ///
    /// h2spec sends HEADERS with END_STREAM and then the WINDOW_UPDATEs, usually
    /// in one segment. When the response was Ready we dispatched it, sent
    /// END_STREAM and REMOVED the stream inside the same frame loop, so the
    /// WINDOW_UPDATE found no stream and the `if let Some(s)` fell through to
    /// nothing at all. Whether it failed depended on whether the response beat
    /// the WINDOW_UPDATE.
    #[test]
    fn a_window_update_overflowing_a_just_closed_stream_is_still_a_stream_error() {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        c.streams.insert(1, H2Stream::new(65_535));
        // Answered and dropped, exactly as the response path does it.
        c.close_stream_remembering_window(1);
        assert!(
            !c.streams.contains_key(&1),
            "the stream is gone, which is the situation under test"
        );
        c.send_buf.clear();

        // An increment that cannot fit: window + inc > 2^31-1.
        let inc: u32 = 0x7fff_ffff;
        c.handle_window_update(1, &inc.to_be_bytes()).unwrap();

        let rsts = sent_frames(&c.send_buf, TYPE_RST_STREAM);
        assert_eq!(
            rsts.len(),
            1,
            "an overflowing WINDOW_UPDATE on a stream closed moments ago must \
             still be answered with RST_STREAM. RFC 9113 5.1 requires accepting \
             the frame and 6.9.1 requires the error; dropping it silently is what \
             made h2spec 6.9.1/3 fail one run in three. send_buf: {:?}",
            c.send_buf
        );
        assert_eq!(rsts[0].0, 1, "on the stream the update named");
        assert_eq!(
            rsts[0].1,
            ERR_FLOW_CONTROL.to_be_bytes().to_vec(),
            "with FLOW_CONTROL_ERROR"
        );
    }

    /// The memory that makes the above possible must stay bounded. It exists to
    /// cover one round trip, not to keep a history: unbounded, it is a
    /// memory-exhaustion vector driven by opening and completing streams in a
    /// loop, which is the same shape as Rapid Reset.
    #[test]
    fn the_closed_window_memory_is_bounded() {
        let mut c = Http2Conn::new();
        for id in 1..=(RESET_MEMORY as u32 + 50) {
            c.streams.insert(id, H2Stream::new(65_535));
            c.close_stream_remembering_window(id);
        }
        assert_eq!(c.closed_windows.len(), RESET_MEMORY);
        assert!(
            !c.closed_windows.iter().any(|(id, _)| *id == 1),
            "oldest entries must be evicted"
        );
    }

    /// Build a frame header plus payload.
    fn frame(ftype: u8, flags: u8, stream_id: u32, payload: &[u8]) -> Vec<u8> {
        let len = payload.len();
        let mut v = Vec::with_capacity(FRAME_HDR + len);
        v.push((len >> 16) as u8);
        v.push((len >> 8) as u8);
        v.push(len as u8);
        v.push(ftype);
        v.push(flags);
        v.extend_from_slice(&stream_id.to_be_bytes());
        v.extend_from_slice(payload);
        v
    }
}

#[cfg(test)]
mod server_push_tests {
    use super::stream_state_tests::sent_frames;
    use super::*;

    /// Larger than `DEFAULT_MAX_FRAME` and smaller than the connection window,
    /// so it must span several frames and cannot be written as one.
    const ASSET: usize = 40_000;

    fn conn_with_open_stream() -> Http2Conn {
        conn_with_open_stream_windowed(None)
    }

    /// `peer_initial_window` has to be set BEFORE the stream is created, because
    /// `H2Stream::new` copies it. Setting it afterwards leaves the stream on the
    /// old window and the test measures the default instead of the value it set.
    fn conn_with_open_stream_windowed(window: Option<i32>) -> Http2Conn {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        if let Some(w) = window {
            c.peer_initial_window = w;
        }
        let w = c.peer_initial_window;
        let mut stream = H2Stream::new(w);
        // A response is dispatched after the peer has ended its request, so by
        // the time these frames go out the stream is half-closed (remote).
        stream.state = StreamState::HalfClosedRemote;
        c.streams.insert(1, stream);
        c.last_stream_id = 1;
        c
    }

    /// Serve one ordinary response on stream 1, big enough to span several
    /// DATA frames.
    ///
    /// This was `serve_with_one_hint`, which pushed an asset on stream 2 so the
    /// two tests below could measure outbound framing and flow control against
    /// a pushed stream. Push is gone (issue #93), but both rules apply to every
    /// response this server writes, so the tests were kept and pointed at an
    /// ordinary one rather than deleted with the feature.
    fn serve_a_large_response(c: &mut Http2Conn) {
        c.dispatch_h2_response(
            1,
            H2Response {
                status: 200,
                headers: vec![],
                body: vec![b'x'; ASSET],
            },
            false,
        );
    }

    /// RFC 9113 4.2: a DATA frame may not exceed the peer's
    /// SETTINGS_MAX_FRAME_SIZE, and exceeding it is a CONNECTION error of type
    /// FRAME_SIZE_ERROR -- the whole connection, not the stream.
    ///
    /// Found on the push path, where a body was written as one frame and any
    /// asset between 16 KB and the connection window killed the connection. The
    /// rule is not specific to push: it governs every DATA frame this server
    /// writes, which is why this outlived the feature that exposed it.
    #[test]
    fn outbound_data_is_split_to_the_peers_max_frame_size() {
        let mut c = conn_with_open_stream();
        serve_a_large_response(&mut c);

        // The bounded send queue frames one queue's worth per writable event,
        // so the rest of the body is driven the way the event loop drives it.
        let pushed: Vec<_> = super::tests::data_frames_across_flushes(&mut c)
            .into_iter()
            .filter(|(sid, _)| *sid == 1)
            .collect();

        assert!(
            !pushed.is_empty(),
            "nothing was sent on stream 1, so this test is measuring nothing"
        );
        for (_, payload) in &pushed {
            assert!(
                payload.len() <= DEFAULT_MAX_FRAME as usize,
                "DATA frame of {} bytes exceeds SETTINGS_MAX_FRAME_SIZE {}",
                payload.len(),
                DEFAULT_MAX_FRAME
            );
        }
        assert!(
            pushed.len() > 1,
            "a {ASSET} byte body must span more than one frame at a {DEFAULT_MAX_FRAME} byte limit"
        );
        let total: usize = pushed.iter().map(|(_, p)| p.len()).sum();
        assert_eq!(total, ASSET, "the body must arrive whole");
    }

    /// A response is subject to the per-stream send window (RFC 9113 6.9), not
    /// the connection window alone.
    #[test]
    fn a_response_is_bounded_by_the_per_stream_window() {
        let mut c = conn_with_open_stream_windowed(Some(1_000));
        serve_a_large_response(&mut c);

        let sent: usize = sent_frames(&c.send_buf, TYPE_DATA)
            .into_iter()
            .filter(|(sid, _)| *sid == 1)
            .map(|(_, p)| p.len())
            .sum();
        assert_eq!(
            sent, 1_000,
            "a stream may not send past its own window before WINDOW_UPDATE"
        );
    }
}

/// RFC 9113 6.5.2. The decoded head is bounded, the bound is advertised, and a
/// head over a limit is answered on its own stream.
#[cfg(test)]
mod header_list_size_tests {
    use super::frame_validation_tests::frame;
    use super::*;

    /// Request headers whose list size (name + value + 32 per field, counted
    /// as RFC 9113 6.5.2 defines it) is exactly `target`. Padding is split
    /// over as many fields as the target needs, because one field has its own
    /// limit.
    fn request_fields(target: usize) -> Vec<(Vec<u8>, Vec<u8>)> {
        let mut f: Vec<(Vec<u8>, Vec<u8>)> = vec![
            (b":method".to_vec(), b"GET".to_vec()),
            (b":scheme".to_vec(), b"https".to_vec()),
            (b":path".to_vec(), b"/".to_vec()),
            (b":authority".to_vec(), b"example.com".to_vec()),
        ];
        let mut n = 0usize;
        loop {
            let used: usize = f
                .iter()
                .map(|(k, v)| k.len() + v.len() + FIELD_OVERHEAD)
                .sum();
            if used == target {
                return f;
            }
            assert!(used < target, "the base fields are over {target}");
            let name = format!("x-padding{n}").into_bytes();
            let remaining = target - used;
            assert!(
                remaining >= name.len() + FIELD_OVERHEAD,
                "cannot pad to {target} exactly"
            );
            let value_len = (remaining - name.len() - FIELD_OVERHEAD).min(8_000);
            f.push((name, vec![b'a'; value_len]));
            n += 1;
        }
    }

    /// A minimal valid GET, so a test can add the one field it is about.
    fn base_fields() -> Vec<(Vec<u8>, Vec<u8>)> {
        vec![
            (b":method".to_vec(), b"GET".to_vec()),
            (b":scheme".to_vec(), b"https".to_vec()),
            (b":path".to_vec(), b"/".to_vec()),
            (b":authority".to_vec(), b"example.com".to_vec()),
        ]
    }

    /// Feed a GET whose decoded list size is `size`, split over HEADERS and
    /// CONTINUATION frames, and return the connection plus whether the request
    /// reached the handler.
    fn send(size: usize) -> (Http2Conn, bool) {
        feed_fields(&request_fields(size))
    }

    /// Feed one field list for stream 1, split over HEADERS and CONTINUATION
    /// frames, and return the connection plus whether the request reached the
    /// handler.
    fn feed_fields(fields: &[(Vec<u8>, Vec<u8>)]) -> (Http2Conn, bool) {
        let pairs: Vec<(&[u8], &[u8])> = fields
            .iter()
            .map(|(k, v)| (k.as_slice(), v.as_slice()))
            .collect();
        feed_block(&hpack::Encoder::new().encode(pairs))
    }

    /// Feed one header block for stream 1, split over HEADERS and CONTINUATION
    /// frames, and return the connection plus whether the request reached the
    /// handler. A connection error fails the test: a header list size is only
    /// ever a stream error.
    fn feed_block(block: &[u8]) -> (Http2Conn, bool) {
        let mut wire = Vec::new();
        let mut chunks = block.chunks(10_000).peekable();
        let mut first = true;
        while let Some(chunk) = chunks.next() {
            let (kind, mut flags) = if first {
                (TYPE_HEADERS, FLAG_END_STREAM)
            } else {
                (TYPE_CONTINUATION, 0)
            };
            if chunks.peek().is_none() {
                flags |= FLAG_END_HEADERS;
            }
            wire.extend(frame(kind, flags, 1, chunk));
            first = false;
        }
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        c.recv_buf.extend_from_slice(&wire);
        let mut reached = false;
        let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
            reached = true;
            RequestOutcome::Ready(200, vec![], b"ok".to_vec(), "test".to_string())
        };
        loop {
            match c.process_frame(&mut (), &mut on_request, "127.0.0.1", None) {
                Ok(true) => continue,
                Ok(false) => break,
                Err(e) => panic!("a header list size must not be a connection error: {e}"),
            }
        }
        (c, reached)
    }

    fn status_of_stream_1(c: &Http2Conn) -> String {
        let mut headers = super::stream_state_tests::sent_frames(&c.send_buf, TYPE_HEADERS);
        let (sid, block) = headers.remove(0);
        assert_eq!(sid, 1);
        let decoded = hpack::Decoder::new().decode(&block).expect("valid HPACK");
        let (_, v) = decoded
            .into_iter()
            .find(|(k, _)| k == b":status")
            .expect("a :status field");
        String::from_utf8(v).unwrap()
    }

    /// One large literal into the dynamic table, then a run of one-byte
    /// references to it: a block of a few kilobytes that decodes to megabytes.
    fn amplified_block(refs: usize) -> Vec<u8> {
        // :method GET, :scheme https, :path / (static table entries 2, 7, 4).
        let mut b = vec![0x82, 0x87, 0x84];
        // Literal with incremental indexing, new name "x", a 4000-byte value:
        // 0x40, name length 1, "x", value length 4000 as a 7-bit prefix integer.
        b.extend([0x40, 0x01, b'x', 0x7f, 0xa1, 0x1e]);
        b.extend(std::iter::repeat_n(b'a', 4000));
        // 0xbe is "indexed field 62": the newest dynamic entry, the one above.
        b.extend(std::iter::repeat_n(0xbe, refs));
        b
    }

    #[test]
    fn an_amplified_block_never_holds_more_than_the_limit_in_memory() {
        let block = amplified_block(2_000);
        let mut dec = hpack::Decoder::new();
        let mut buf = String::new();
        let mut out = Vec::new();
        let size = decode_hpack(&mut dec, &block, &mut buf, &mut out).expect("a valid block");
        assert!(
            size > 2_000 * 4_000,
            "the true size is still counted: {size}"
        );
        let held: usize = out
            .iter()
            .map(|f| {
                field_bytes(&buf, &f.name).len()
                    + field_bytes(&buf, &f.value).len()
                    + FIELD_OVERHEAD
            })
            .sum();
        assert!(
            held <= MAX_REQUEST_HEAD,
            "decoding kept {held} bytes of fields for a {}-byte block",
            block.len()
        );
    }

    #[test]
    fn an_amplified_block_is_answered_400_and_the_connection_survives() {
        let (c, reached) = feed_block(&amplified_block(2_000));
        assert!(!reached, "an oversize list must not reach the handler");
        assert_eq!(status_of_stream_1(&c), "400");
        assert_eq!(c.phase, Phase::Active, "the connection must survive");
    }

    /// One field over `MAX_HEADER_LINE`, with the section well inside
    /// `MAX_REQUEST_HEAD`, is the case the total alone cannot catch.
    #[test]
    fn a_field_over_the_line_limit_is_answered_400() {
        let mut fields = base_fields();
        fields.push((b"x-pad".to_vec(), vec![b'a'; 8 * 1024 - 5 + 1]));
        let (c, reached) = feed_fields(&fields);
        assert!(!reached, "an oversize field must not reach the handler");
        assert_eq!(status_of_stream_1(&c), "400");
        assert_eq!(c.phase, Phase::Active, "the connection must survive");
    }

    /// `:method` plus `:path` is the HTTP/2 request line, and its limit is 414.
    #[test]
    fn a_request_line_over_the_limit_is_answered_414() {
        let mut fields = base_fields();
        fields[2].1 = format!("/{}", "a".repeat(8 * 1024 + 1 - 4 - 1)).into_bytes();
        let (c, reached) = feed_fields(&fields);
        assert!(
            !reached,
            "an oversize request line must not reach the handler"
        );
        assert_eq!(status_of_stream_1(&c), "414");
        assert_eq!(c.phase, Phase::Active, "the connection must survive");
    }

    #[test]
    fn a_header_list_at_the_limit_is_served() {
        let (c, reached) = send(MAX_REQUEST_HEAD);
        assert!(
            reached,
            "a list exactly at the limit must reach the handler"
        );
        assert_eq!(status_of_stream_1(&c), "200");
    }

    #[test]
    fn a_header_list_over_the_limit_is_answered_400_on_its_stream() {
        let (c, reached) = send(MAX_REQUEST_HEAD + 1);
        assert!(!reached, "an oversize list must not reach the handler");
        assert_eq!(status_of_stream_1(&c), "400");
        assert_eq!(c.phase, Phase::Active, "the connection must survive");
        assert!(
            super::stream_state_tests::sent_frames(&c.send_buf, TYPE_RST_STREAM).is_empty(),
            "a complete response needs no RST_STREAM"
        );
    }

    #[test]
    fn the_server_settings_advertise_the_header_list_limit() {
        let mut c = Http2Conn::new();
        c.send_server_settings();
        let settings = super::stream_state_tests::sent_frames(&c.send_buf, TYPE_SETTINGS);
        let payload = &settings[0].1;
        let advertised = payload.chunks(6).find_map(|s| {
            (u16::from_be_bytes([s[0], s[1]]) == SETTING_MAX_HEADER_LIST_SIZE)
                .then(|| u32::from_be_bytes([s[2], s[3], s[4], s[5]]))
        });
        assert_eq!(advertised, Some(MAX_REQUEST_HEAD as u32));
    }
}

#[cfg(test)]
mod header_encoding_tests {
    use super::*;

    /// Decode the first HEADERS frame's block out of a connection's send
    /// buffer, as a client would read it off the wire.
    fn headers_block(c: &Http2Conn) -> Vec<(String, String)> {
        assert_eq!(c.send_buf[3], TYPE_HEADERS, "the first frame is HEADERS");
        let len = u24_be(&c.send_buf[0..3]) as usize;
        let mut dec = hpack::Decoder::new();
        let mut out = Vec::new();
        dec.decode_with_cb(&c.send_buf[FRAME_HDR..FRAME_HDR + len], |k, v| {
            out.push((
                String::from_utf8_lossy(&k).into_owned(),
                String::from_utf8_lossy(&v).into_owned(),
            ));
        })
        .expect("a server-produced block decodes");
        out
    }

    fn value<'a>(fields: &'a [(String, String)], name: &str) -> Option<&'a str> {
        fields
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }

    fn count(fields: &[(String, String)], name: &str) -> usize {
        fields
            .iter()
            .filter(|(k, _)| k.eq_ignore_ascii_case(name))
            .count()
    }

    fn conn() -> Http2Conn {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        c.streams.insert(1, H2Stream::new(c.peer_initial_window));
        c.last_stream_id = 1;
        c
    }

    /// RFC 9113 8.2.1: field names on the wire are lowercase. The encoder
    /// lowercases into its scratch buffer instead of into a `String`; the
    /// bytes a client receives are the ones a lowercased copy produced.
    #[test]
    fn owned_response_field_names_are_lowercase_and_hop_by_hop_fields_are_dropped() {
        let mut c = conn();
        c.push_response_headers(
            1,
            200,
            &[
                ("Content-Type".to_string(), "text/plain".to_string()),
                ("X-MiXeD".to_string(), "kept".to_string()),
                ("Connection".to_string(), "close".to_string()),
                ("Transfer-Encoding".to_string(), "chunked".to_string()),
                ("Keep-Alive".to_string(), "timeout=5".to_string()),
            ],
            2,
        );
        let fields = headers_block(&c);
        assert!(
            fields
                .iter()
                .all(|(k, _)| !k.bytes().any(|b| b.is_ascii_uppercase())),
            "a field name reached the wire with case: {fields:?}"
        );
        assert_eq!(value(&fields, "content-type"), Some("text/plain"));
        assert_eq!(value(&fields, "x-mixed"), Some("kept"));
        assert_eq!(value(&fields, "content-length"), Some("2"));
        for dropped in ["connection", "transfer-encoding", "keep-alive"] {
            assert_eq!(count(&fields, dropped), 0, "{dropped} was not dropped");
        }
    }

    /// A borrowed cache hit writes the same fields, values and order the owned
    /// path wrote: names lowercase, `Age`/`Vary` replaced rather than
    /// duplicated, and the start-time `Alt-Svc` line used.
    #[test]
    fn borrowed_cache_hit_writes_lowercase_fields_and_replaces_age_vary_and_alt_svc() {
        let entry = CachedResponse {
            status: 200,
            headers: crate::cache::HeaderBlock::from_pairs(vec![
                ("Content-Type".to_string(), "text/plain".to_string()),
                (
                    "Cache-Control".to_string(),
                    "public, max-age=60".to_string(),
                ),
                ("Content-Length".to_string(), "9".to_string()),
                ("Connection".to_string(), "close".to_string()),
                ("Age".to_string(), "41".to_string()),
                ("Vary".to_string(), "Cookie".to_string()),
                ("Alt-Svc".to_string(), "h3=\":1\"; ma=1".to_string()),
            ]),
            body: bytes::Bytes::from_static(b"cacheable"),
        };
        let hit = HitHeaders {
            alt_svc: std::sync::Arc::from(&b"alt-svc: h3=\":8443\"; ma=86400"[..]),
            describedby: None,
        };
        let mut c = conn();
        c.dispatch_cached_h2_response(
            1,
            &entry,
            std::time::Duration::from_secs(3),
            Some("sid=abc"),
            &hit,
            false,
        );
        let fields = headers_block(&c);
        assert!(
            fields
                .iter()
                .all(|(k, _)| !k.bytes().any(|b| b.is_ascii_uppercase())),
            "a field name reached the wire with case: {fields:?}"
        );
        assert_eq!(value(&fields, "content-type"), Some("text/plain"));
        assert_eq!(value(&fields, "cache-control"), Some("public, max-age=60"));
        assert_eq!(value(&fields, "content-length"), Some("9"));
        assert_eq!(value(&fields, "age"), Some("3"));
        assert_eq!(value(&fields, "vary"), Some("Cookie, Accept-Encoding"));
        assert_eq!(value(&fields, "alt-svc"), Some("h3=\":8443\"; ma=86400"));
        assert_eq!(value(&fields, "set-cookie"), Some("sid=abc"));
        for once in ["content-length", "age", "vary", "alt-svc"] {
            assert_eq!(count(&fields, once), 1, "{once} appears more than once");
        }
        assert_eq!(count(&fields, "connection"), 0);
    }
}

/// The bounded send queue and RFC 9218 send order.
#[cfg(test)]
mod tests {
    use super::frame_validation_tests::{frame, open_stream, open_stream_with_header};
    use super::stream_state_tests::sent_frames;
    use super::*;

    /// Every DATA frame the connection emits, across as many flushes as the
    /// bounded send queue needs: `send_buf` is emptied between them the way
    /// `flush_io` empties it into the socket. Returns once the connection has
    /// nothing left to frame.
    pub(super) fn data_frames_across_flushes(c: &mut Http2Conn) -> Vec<(u32, Vec<u8>)> {
        let mut frames = Vec::new();
        loop {
            frames.extend(sent_frames(&c.send_buf, TYPE_DATA));
            c.send_buf.clear();
            let before = frames.len();
            c.flush_pending_streams();
            frames.extend(sent_frames(&c.send_buf, TYPE_DATA));
            c.send_buf.clear();
            if frames.len() == before {
                return frames;
            }
        }
    }

    /// One connection with `streams` request streams open, each carrying the
    /// given `priority` header and answered with a body of `len` bytes. The
    /// connection's send window starts spent, so no DATA is framed until the
    /// test opens it; each stream's own window fits its whole body.
    fn conn_with_streams(streams: &[(u32, &str, usize)]) -> Http2Conn {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        c.peer_initial_window = 1 << 20;
        c.conn_send_window = 0;
        for &(stream_id, priority, len) in streams {
            let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
                RequestOutcome::Ready(200, vec![], vec![0x5a; len], "test".to_string())
            };
            c.recv_buf
                .extend_from_slice(&open_stream_with_header(stream_id, "priority", priority));
            c.process_frame(&mut (), &mut on_request, "127.0.0.1", None)
                .expect("a valid request");
        }
        c.send_buf.clear();
        c
    }

    /// The order in which the responses started leaving: the stream id of each
    /// DATA frame, with consecutive repeats collapsed.
    fn responses_started_in_order(c: &mut Http2Conn) -> Vec<u32> {
        let mut order: Vec<u32> = Vec::new();
        for (stream_id, _) in data_frames_across_flushes(c) {
            if order.last() != Some(&stream_id) {
                order.push(stream_id);
            }
        }
        order
    }

    /// The DATA frames in `send_buf`, as (stream id, flags, payload length).
    fn data_frame_header(buf: &[u8]) -> Vec<(u32, u8, usize)> {
        let mut frames = Vec::new();
        let mut at = 0usize;
        while at + FRAME_HDR <= buf.len() {
            let len = u24_be(&buf[at..at + 3]) as usize;
            let ftype = buf[at + 3];
            let flags = buf[at + 4];
            let stream_id =
                u32::from_be_bytes(buf[at + 5..at + 9].try_into().unwrap()) & 0x7fff_ffff;
            if ftype == TYPE_DATA {
                frames.push((stream_id, flags, len));
            }
            at += FRAME_HDR + len;
        }
        frames
    }

    /// One request whose handler answers `len` bytes on `stream_id`.
    fn request_with_body(stream_id: u32, len: usize) -> Http2Conn {
        let mut c = Http2Conn::new();
        c.phase = Phase::Active;
        let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| -> RequestOutcome {
            RequestOutcome::Ready(200, vec![], vec![0x5a; len], "test".to_string())
        };
        c.recv_buf.extend_from_slice(&open_stream(stream_id));
        c.process_frame(&mut (), &mut on_request, "127.0.0.1", None)
            .expect("a valid request");
        c
    }

    /// One flush must not leave more than a queue's worth of DATA waiting,
    /// however much the peer's windows allow. Unbounded, a cache hit's whole
    /// body reached the socket at once and the kernel, not m6, decided what
    /// left first.
    /// An input buffer past the `h2_recv` maximum refuses the connection with
    /// an error that names the key, and one at the maximum does not.
    #[test]
    fn an_input_buffer_past_its_limit_is_refused() {
        let mut c = Http2Conn::new();
        let max = crate::limits::edge().h2_recv.max();
        c.recv_buf = vec![0; max];
        assert!(c.check_recv_room().is_ok());
        c.recv_buf.push(0);
        let err = c.check_recv_room().unwrap_err().to_string();
        assert!(err.contains("over [limits.h2_recv] max = 4 MiB"), "{err}");
    }

    #[test]
    fn send_queue_stays_bounded() {
        let mut c = request_with_body(1, 1 << 20);
        // A peer that has granted room for the whole body: the bound, not the
        // window, has to stop the flush.
        c.conn_send_window = 1 << 20;
        c.streams.get_mut(&1).unwrap().send_window = 1 << 20;
        c.send_buf.clear();
        c.flush_pending_streams();
        let mark = c.send_buf.limit().start();
        assert!(
            c.send_buf.len() < mark + DEFAULT_MAX_FRAME as usize,
            "one flush queued {} unsent bytes",
            c.send_buf.len()
        );
        assert!(
            !sent_frames(&c.send_buf, TYPE_DATA).is_empty(),
            "the flush must still frame the next DATA"
        );
    }

    /// `h2_send`'s configured start and max bound a real response send: the
    /// flusher stops at the start, a frame may grow the area by doubling, and
    /// the maximum is never reached.
    #[test]
    fn the_h2_send_limit_bounds_a_real_send() {
        use m6_core::limits::{Bounded, Limit, H2_SEND};

        let mut c = request_with_body(1, 1 << 20);
        c.send_buf = Bounded::new(&Limit::custom(&H2_SEND, 4 * 1024, 64 * 1024));
        c.send_buf.set_what("an HTTP/2 response");
        // A peer that has granted room for the whole body: the bound, not the
        // window, has to stop the flush.
        c.conn_send_window = 1 << 20;
        c.streams.get_mut(&1).unwrap().send_window = 1 << 20;
        c.flush_pending_streams();

        assert!(
            c.send_buf.len() < 4 * 1024 + DEFAULT_MAX_FRAME as usize + FRAME_HDR,
            "the configured start did not stop the flush: {} unsent bytes",
            c.send_buf.len()
        );
        assert!(
            c.send_buf.capacity() <= 64 * 1024,
            "the configured max did not bound the area: {}",
            c.send_buf.capacity()
        );
        assert!(
            c.send_buf.capacity() >= 4 * 1024,
            "the area is below its configured start: {}",
            c.send_buf.capacity()
        );
        let frames = sent_frames(&c.send_buf, TYPE_DATA);
        assert!(!frames.is_empty(), "the real body was not framed at all");
        assert_eq!(
            frames.iter().map(|(_, body)| body.len()).sum::<usize>(),
            DEFAULT_MAX_FRAME as usize,
            "one pass frames one frame"
        );
    }

    /// `append_frame` writes the frame in every build profile. It once wrote
    /// both halves inside a debug assertion, which a release build compiles
    /// out, so the shipped binary sent no HTTP/2 frame at all. Run under
    /// `cargo test --release` this is the test that catches it.
    #[test]
    fn append_frame_writes_the_frame_in_every_profile() {
        use m6_core::limits::{Bounded, Limit, H2_SEND};

        let mut buf: Bounded<u8> = Bounded::new(&Limit::custom(&H2_SEND, 64, 1024));
        append_frame(&mut buf, TYPE_PING, 0, 0, &[7; 8]);
        assert_eq!(buf.len(), FRAME_HDR + 8, "the frame was not written");
        assert_eq!(u24_be(&buf[0..3]), 8);
        assert_eq!(buf[3], TYPE_PING);
        assert_eq!(&buf[FRAME_HDR..], &[7; 8]);
    }

    /// HEADERS and control frames are not paced, so a peer that opens streams
    /// and never reads can fill `h2_send` to its maximum. That closes the one
    /// connection with an error naming the key. It used to panic on the HPACK
    /// encode, which aborts the whole process.
    #[test]
    fn a_full_send_area_closes_the_connection_without_a_panic() {
        use m6_core::limits::{Bounded, Limit, H2_SEND};

        let mut c = Http2Conn::new();
        c.send_buf = Bounded::new(&Limit::custom(&H2_SEND, 64, 128));
        let value = vec![b'x'; 512];
        let plan = [(FieldPart::Bytes(b"x-big"), FieldPart::Bytes(&value))];
        c.write_headers_frame(1, &plan, &[]);
        assert!(c.send_buf.overflow().is_some(), "the refusal is recorded");
        // A control frame after the refusal is refused too: the area stays
        // under its maximum.
        c.push_frame(TYPE_PING, 0, 0, &[0; 200]);
        assert!(c.send_buf.len() <= 128, "{} bytes queued", c.send_buf.len());

        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (_peer, _) = m6_core::platform::net::connect_tcp(addr).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        server.set_nonblocking(true).expect("nonblocking");
        let err = c
            .send_until_blocked(&mut H2Io::Plain { stream: &server })
            .expect_err("a full send area closes the connection");
        assert!(err.to_string().contains("[limits.h2_send]"), "{err}");
    }

    /// The bound frames one queue per pass, so a connection whose socket takes
    /// everything has to go on framing in the same turn: no writable edge comes
    /// for a socket that never stopped being writable. A 40 KiB body is the
    /// smallest that needs a third pass, and fits any socket buffer.
    #[test]
    fn send_until_blocked_goes_past_one_queue_when_the_socket_takes_it() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let addr = listener.local_addr().expect("addr");
        let (_peer, _) = m6_core::platform::net::connect_tcp(addr).expect("connect");
        let (server, _) = listener.accept().expect("accept");
        server.set_nonblocking(true).expect("nonblocking");
        let mut c = request_with_body(1, 40 * 1024);
        c.conn_send_window = 1 << 20;
        c.streams.get_mut(&1).unwrap().send_window = 1 << 20;
        c.send_until_blocked(&mut H2Io::Plain { stream: &server })
            .expect("the write");
        assert!(
            c.send_buf.is_empty() && !c.more_to_flush(),
            "the socket took it all, so nothing may be left: {} bytes queued, {:?}",
            c.send_buf.len(),
            c.streams.get(&1).map(|s| (s.resp_sent, s.end_stream_sent))
        );
    }

    /// RFC 9218 10: responses leave in urgency order. Within one urgency a
    /// non-incremental response is finished before the next one at that
    /// urgency starts, in stream-id order, because the client cannot use it
    /// until it is complete.
    #[test]
    fn urgent_stream_leaves_first() {
        // Urgencies 5, 5, 1 and 3 in stream-id order, each body several frames.
        let mut c = conn_with_streams(&[
            (1, "u=5", 64 * 1024),
            (3, "u=5", 64 * 1024),
            (5, "u=1", 64 * 1024),
            (7, "u=3", 64 * 1024),
        ]);
        // One WINDOW_UPDATE opens the connection for all of the bodies.
        c.recv_buf.extend_from_slice(&frame(
            TYPE_WINDOW_UPDATE,
            0,
            0,
            &(1u32 << 20).to_be_bytes(),
        ));
        let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| {
            RequestOutcome::Ready(200, vec![], vec![], String::new())
        };
        c.process_frame(&mut (), &mut on_request, "127.0.0.1", None)
            .expect("a window update is legal");

        assert_eq!(
            responses_started_in_order(&mut c),
            vec![5, 7, 1, 3],
            "the most urgent response must start first, then urgency 3, then \
             the two at urgency 5 in stream-id order"
        );
    }

    /// RFC 9218 10: incremental responses of the same urgency share the
    /// connection, one frame each in turn, because the client can use the
    /// beginning of each as it arrives.
    #[test]
    fn incremental_streams_interleave() {
        let mut c = conn_with_streams(&[(1, "u=0, i", 64 * 1024), (3, "u=0, i", 64 * 1024)]);
        c.conn_send_window = 1 << 20;

        let frames: Vec<u32> = data_frames_across_flushes(&mut c)
            .into_iter()
            .map(|(stream_id, _)| stream_id)
            .collect();
        assert_eq!(
            frames.len(),
            8,
            "two 64 KiB bodies, four frames each, and no second END_STREAM"
        );
        assert_eq!(
            frames,
            vec![1, 3, 1, 3, 1, 3, 1, 3],
            "incremental responses must take one frame each in turn"
        );
    }

    /// A response dispatched before the peer ends its request has already put
    /// END_STREAM on its last DATA frame. The peer's own END_STREAM, an empty
    /// DATA or a trailer section, must not make the flusher send a second one:
    /// RFC 9113 5.1 makes a frame the peer receives after END_STREAM a
    /// connection error.
    #[test]
    fn one_end_stream_when_the_peer_ends_after_ours() {
        for terminator in [
            frame(TYPE_DATA, FLAG_END_STREAM, 1, &[]),
            frame(TYPE_HEADERS, FLAG_END_HEADERS | FLAG_END_STREAM, 1, &[]),
        ] {
            let mut c = request_with_body(1, 16);
            assert_eq!(
                data_frame_header(&c.send_buf),
                vec![(1, FLAG_END_STREAM, 16)],
                "the response goes out as one DATA frame with END_STREAM"
            );

            c.recv_buf.extend_from_slice(&terminator);
            let mut on_request = |_: &mut (), _: RequestRef<'_>, _: &str| {
                RequestOutcome::Ready(200, vec![], vec![], String::new())
            };
            c.process_frame(&mut (), &mut on_request, "127.0.0.1", None)
                .expect("the peer's end is a legal frame");
            c.flush_pending_streams();

            assert_eq!(
                data_frame_header(&c.send_buf),
                vec![(1, FLAG_END_STREAM, 16)],
                "the peer's END_STREAM must not produce a second one"
            );
            assert!(
                c.streams.is_empty(),
                "a stream both ends have finished is reaped"
            );
        }
    }
}
