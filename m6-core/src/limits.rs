//! Named limits: one rule for every bounded buffer and queue.
//!
//! A limit has a name, a `start` and a `max`. Both come from one config table,
//! with a built-in default per name:
//!
//! ```toml
//! [limits.render_page]
//! start = "512KiB"
//! max   = "4MiB"
//! ```
//!
//! The rule a limit carries:
//!
//! 1. The area is made at `start` when the service starts.
//! 2. It grows only when a write does not fit, by doubling, clamped at `max`.
//! 3. It keeps the grown size and never shrinks.
//! 4. Every growth logs one line naming the limit and the new size.
//! 5. A write that needs more than `max` is refused, with an error that names
//!    the limit, the size needed against the maximum, what was refused, and the
//!    config key and file to raise.
//!
//! Sizes are whole multiples of the OS page, `page * 2^k`, so doubling from a
//! start reaches `max` exactly. The page size comes from the platform layer.
//! A configured value of another size is rounded up with one warning, and a
//! value that cannot work refuses to start.
//!
//! This is a type, not an allocator: one [`Bounded`] owns one `VecDeque` and is
//! both a page area and a queue.

use std::collections::VecDeque;
use std::io;
use std::path::{Path, PathBuf};

use anyhow::bail;

use crate::log::warn;

/// What a limit counts, which decides how its values are rounded.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Unit {
    /// Bytes in a large area: a whole power-of-two multiple of the OS page.
    PageBytes,
    /// Bytes in a small area: a power of two.
    Bytes,
    /// Entries in a queue or table, or items held. Used as written.
    Count,
}

/// A limit's name and its built-in defaults.
///
/// A limit that holds no memory of its own, such as a cap on a log field,
/// has a `start` equal to its `max`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LimitSpec {
    /// The key under `[limits]`.
    pub name: &'static str,
    /// The size made at start, in the limit's unit.
    pub start: usize,
    /// The size growth stops at, in the limit's unit.
    pub max: usize,
    pub unit: Unit,
}

const KIB: usize = 1024;
const MIB: usize = 1024 * KIB;
const GIB: usize = 1024 * MIB;

/// The working area one rendered page is written into.
pub const RENDER_PAGE: LimitSpec = LimitSpec {
    name: "render_page",
    start: 512 * KIB,
    max: 4 * MIB,
    unit: Unit::PageBytes,
};

const fn bytes(name: &'static str, start: usize, max: usize) -> LimitSpec {
    LimitSpec {
        name,
        start,
        max,
        unit: Unit::Bytes,
    }
}

const fn count(name: &'static str, start: usize, max: usize) -> LimitSpec {
    LimitSpec {
        name,
        start,
        max,
        unit: Unit::Count,
    }
}

/// A service's read buffer for one HTTP/1.1 request on its socket, and so the
/// largest request body it accepts. The head's own 32 KiB is a protocol limit
/// and comes on top.
pub const REQUEST_BODY: LimitSpec = bytes("request_body", 16 * KIB, 16 * MIB);
/// A service's write buffer for one response held in memory.
pub const RESPONSE_BUFFER: LimitSpec = bytes("response_buffer", 64 * KIB, 64 * MIB);
/// The buffer an upstream client reads one backend response into.
pub const UPSTREAM_READ: LimitSpec = bytes("upstream_read", 64 * KIB, 128 * MIB);
/// The buffer an upstream client builds one request in.
pub const UPSTREAM_REQUEST: LimitSpec = bytes("upstream_request", 16 * KIB, 32 * MIB);
/// The connection table of a service: slots made at start, and the most it
/// grows to. The open-file limit can lower the maximum.
pub const CONNECTIONS: LimitSpec = count("connections", 1024, 1_048_576);
/// The compressed form of one response.
pub const COMPRESS_OUTPUT: LimitSpec = bytes("compress_output", 64 * KIB, 128 * MIB);
/// The minified form of one response.
pub const MINIFY_OUTPUT: LimitSpec = bytes("minify_output", 64 * KIB, 128 * MIB);
/// The largest JavaScript body the minifier parses. This is a PARSE budget, not
/// a response-buffer allowance: the parser runs on the single event loop, so a
/// body above this is served as written rather than allowed to spend the loop
/// on one file. `minify_output` (128 MiB) is a buffer ceiling and is far too
/// large to bound that work. The default is 1 MiB: a parse of that size is
/// about ten milliseconds on the loop's own thread, and a larger body gains
/// little from minification after compression. Raise `[limits.minify_parse]`
/// if a site's own bundle is larger and it wants the bytes.
pub const MINIFY_PARSE: LimitSpec = bytes("minify_parse", MIB, MIB);
/// How deep a JavaScript body may nest brackets before the minifier refuses to
/// parse it. A recursive-descent parser's stack use follows nesting depth, and
/// this process aborts on a stack overflow, so a deeply nested file on disk
/// would take every site down and do it again on every restart. Measured on a
/// development build: 2,000 levels parse and 4,000 overflow an 8 MiB stack, so
/// the default of 1,024 leaves room while no ordinary script comes near it. The
/// scan that measures this runs before the parser and is linear in the file's
/// size.
pub const MINIFY_NESTING: LimitSpec = count("minify_nesting", 1_024, 1_024);
/// The reply of a mail relay to one command.
pub const SMTP_REPLY: LimitSpec = bytes("smtp_reply", 512, 128 * KIB);
/// A page of an ndjson stream: `start` is the default page size and `max` the
/// largest page a client can ask for. A row larger than `max` is refused.
pub const NDJSON_PAGE: LimitSpec = bytes("ndjson_page", 4 * MIB, 64 * MIB);
/// The most a tail request reads from a file in one response. A longer tail
/// is returned in pages, each ending at the offset the next one starts from.
pub const TAIL_READ: LimitSpec = bytes("tail_read", 64 * KIB, 512 * KIB);
/// One operational log destination's buffer.
pub const LOG_BUFFER: LimitSpec = bytes("log_buffer", 16 * KIB, MIB);
/// The longest string field of one log line. A line with a longer value is
/// refused whole.
pub const LOG_FIELD: LimitSpec = bytes("log_field", 8 * KIB, 8 * KIB);
/// The edge's read buffer for one HTTP/1.1 connection, and so the largest
/// request it accepts.
pub const EDGE_REQUEST: LimitSpec = bytes("edge_request", 4 * KIB, 32 * MIB);
/// The edge's write buffer for one HTTP/1.1 connection, and so the largest
/// response it holds in memory.
pub const EDGE_RESPONSE: LimitSpec = bytes("edge_response", 512, 128 * MIB);
/// The edge's read buffer for one HTTP/2 connection.
pub const H2_RECV: LimitSpec = bytes("h2_recv", 16 * KIB, 4 * MIB);
/// One HTTP/2 header block, before it is decoded.
pub const H2_HEADER_BLOCK: LimitSpec = bytes("h2_header_block", 16 * KIB, 256 * KIB);
/// The body of one HTTP/2 request stream.
pub const H2_STREAM_BODY: LimitSpec = bytes("h2_stream_body", 4 * KIB, 32 * MIB);
/// One HTTP/2 connection's unsent response bytes. The flusher stops framing at
/// `start` and `max` is the hard ceiling that pacing keeps it below, so a
/// response is never cut.
pub const H2_SEND: LimitSpec = bytes("h2_send", 64 * KIB, MIB);
/// Entries in one request's dictionary overlay: the query, form fields,
/// path parameters, cookies and built-ins. A request that needs more is
/// refused with a 400.
pub const REQUEST_DICT: LimitSpec = count("request_dict", 32, 4096);
/// Stale cache entries waiting to be fetched again.
pub const REFRESH_QUEUE: LimitSpec = count("refresh_queue", 16, 4096);
/// Client addresses the per-address request counter tracks.
pub const RATE_LIMIT_ADDRESSES: LimitSpec = count("rate_limit_addresses", 1024, 50_000);
/// Outstanding WebAuthn ceremonies a login process holds in memory between the
/// begin and finish halves. Each is one challenge, bounded so an abandoned
/// begin cannot grow the process without end. The expiry comes from the
/// `[passkey] challenge_ttl` config, not this limit.
pub const CHALLENGES: LimitSpec = count("challenges", 128, 4096);
/// The response cache's memory. A cache holds what fits and evicts expired
/// entries first, then the least recently read, so `start` is the bound a
/// default config gets and `max` is the ceiling an operator may raise it to.
pub const CACHE_BYTES: LimitSpec = bytes("cache_bytes", 128 * MIB, 4 * GIB);
/// Polls the monitor holds in memory while its history file catches up.
pub const HISTORY_QUEUE: LimitSpec = count("history_queue", 8, 1024);
/// One line read from the journal: a whole metrics or traffic document with
/// the journal's JSON wrapper around it, and room for the line to be cut in
/// two by a read. Past `max` the line is dropped and counted, never cut.
pub const JOURNAL_LINE: LimitSpec = bytes("journal_line", 64 * KIB, 4 * MIB);
/// The heap a service reserves from the OS once at start, committed, so a warm
/// service makes no kernel memory call. `start` is the reservation; past it the
/// heap still grows, logged once, and is never an error. `max` is a ceiling on
/// what a config may ask to reserve. m6-http, whose cache is the hot data, takes
/// its default from `cache_bytes` instead (see `m6-http`'s `heap_reserve`).
pub const HEAP_RESERVE: LimitSpec = bytes("heap_reserve", 32 * MIB, 4 * GIB);

/// Every limit m6 knows. A name outside this list under `[limits]` is refused.
pub const KNOWN: &[LimitSpec] = &[
    RENDER_PAGE,
    REQUEST_BODY,
    RESPONSE_BUFFER,
    UPSTREAM_READ,
    UPSTREAM_REQUEST,
    CONNECTIONS,
    COMPRESS_OUTPUT,
    MINIFY_OUTPUT,
    MINIFY_PARSE,
    MINIFY_NESTING,
    SMTP_REPLY,
    NDJSON_PAGE,
    TAIL_READ,
    LOG_BUFFER,
    LOG_FIELD,
    EDGE_REQUEST,
    EDGE_RESPONSE,
    H2_RECV,
    H2_HEADER_BLOCK,
    H2_STREAM_BODY,
    H2_SEND,
    REFRESH_QUEUE,
    REQUEST_DICT,
    RATE_LIMIT_ADDRESSES,
    CHALLENGES,
    CACHE_BYTES,
    HISTORY_QUEUE,
    JOURNAL_LINE,
    HEAP_RESERVE,
];

/// One limit, with its values rounded and checked.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Limit {
    name: &'static str,
    start: usize,
    max: usize,
    unit: Unit,
    file: std::sync::Arc<Path>,
    start_set: bool,
}

impl Limit {
    /// A limit built in code, with no config file behind it: a test's, or a
    /// service that has none. The over-max error then names no file.
    pub fn custom(spec: &LimitSpec, start: usize, max: usize) -> Self {
        assert!(start <= max, "a limit's max is not below its start");
        Self {
            name: spec.name,
            start,
            max,
            unit: spec.unit,
            file: Path::new("").into(),
            start_set: false,
        }
    }

    /// The limit with its built-in defaults and no config file.
    pub fn builtin(spec: &LimitSpec) -> Self {
        Self::custom(spec, spec.start, spec.max)
    }

    /// The size an area of `current` bytes grows to so it holds `needed`:
    /// doubling, the last step clamped to `max`, and `None` when `needed` is
    /// past it. An area that already holds `needed` stays as it is.
    pub fn grown(&self, current: usize, needed: usize) -> Option<usize> {
        self.grown_to(current, needed, self.max)
    }

    /// As [`Limit::grown`] with the ceiling `ceiling` in place of `max`, for an
    /// area that holds a protocol's fixed head beside a body of up to `max`.
    pub fn grown_to(&self, current: usize, needed: usize, ceiling: usize) -> Option<usize> {
        if needed <= current {
            return Some(current);
        }
        if needed > ceiling {
            return None;
        }
        let mut size = current.max(self.start).max(1);
        while size < needed {
            size = size.saturating_mul(2);
        }
        Some(size.min(ceiling))
    }

    /// Log the one line a growth from `from` to `to` owes, for `what`.
    ///
    /// The line names the page, request or job, the old and new sizes, the
    /// maximum and the exact key and file to raise, so an operator can see a
    /// growth and raise `start` until it stops.
    pub fn log_growth(&self, from: usize, to: usize, what: &str) {
        if to <= from {
            return;
        }
        let max = SizeText(self, self.max);
        let file = FileText(&self.file);
        warn!(
            limit = self.name,
            from = %SizeText(self, from),
            to = %SizeText(self, to),
            what = %what,
            max = %max,
            key = %KeyText(self.name),
            file = %file,
            "limit {} grew from {} to {} for {} (max {}, {} in {})",
            self.name,
            SizeText(self, from),
            SizeText(self, to),
            what,
            max,
            KeyText(self.name),
            file
        );
    }

    /// A size in this limit's unit, for a message.
    pub fn text(&self, n: usize) -> String {
        match self.unit {
            Unit::Count => n.to_string(),
            _ => size_text(n),
        }
    }

    pub fn name(&self) -> &'static str {
        self.name
    }

    pub fn start(&self) -> usize {
        self.start
    }

    /// Whether the config named this limit's `start`, as against the built-in
    /// default. A service whose default depends on another limit asks.
    pub fn start_set(&self) -> bool {
        self.start_set
    }

    pub fn max(&self) -> usize {
        self.max
    }

    /// The refusal for `what` needing `needed` bytes, over this limit's `max`.
    pub fn exceeded(&self, needed: usize, what: &str) -> LimitExceeded {
        LimitExceeded {
            what: what.to_string(),
            needed: self.text(needed),
            name: self.name,
            max: self.text(self.max),
            file: self.file.clone(),
        }
    }
}

/// A write needed more than a limit's `max`.
#[derive(Debug)]
pub struct LimitExceeded {
    what: String,
    needed: String,
    name: &'static str,
    max: String,
    file: std::sync::Arc<Path>,
}

impl std::fmt::Display for LimitExceeded {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let file = if self.file.as_os_str().is_empty() {
            "the config file".to_string()
        } else {
            self.file.display().to_string()
        };
        write!(
            f,
            "{} needs at least {}, over [limits.{}] max = {} in {file}; raise max to fix this",
            self.what, self.needed, self.name, self.max,
        )
    }
}

impl std::error::Error for LimitExceeded {}

/// A size in a limit's unit, formatted straight into a log line.
struct SizeText<'a>(&'a Limit, usize);

impl std::fmt::Display for SizeText<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self.0.unit {
            Unit::Count => write!(f, "{}", self.1),
            _ => {
                let (n, unit) = split_unit(self.1);
                write!(f, "{n} {unit}")
            }
        }
    }
}

/// `[limits.<name>]`, the config key a message names.
struct KeyText<'a>(&'a str);

impl std::fmt::Display for KeyText<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "[limits.{}]", self.0)
    }
}

/// A limit's config file, or the phrase a limit built in code gets.
struct FileText<'a>(&'a Path);

impl std::fmt::Display for FileText<'_> {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.0.as_os_str().is_empty() {
            f.write_str("the config file")
        } else {
            write!(f, "{}", self.0.display())
        }
    }
}

/// The `[limits]` table of a config file, after rounding and checks.
#[derive(Debug, Clone)]
pub struct Limits {
    file: PathBuf,
    limits: Vec<Limit>,
    warnings: Vec<String>,
}

impl Default for Limits {
    /// Every limit at its built-in default, for a config with no `[limits]`.
    fn default() -> Self {
        Self::from_toml(None, Path::new(""), crate::platform::process::page_size())
            .expect("the built-in defaults are valid")
    }
}

impl Limits {
    /// Parse the `[limits]` table of `file`, for a platform whose page is `page`
    /// bytes.
    ///
    /// An absent table is every default. Refused: a `[limits]` that is not a
    /// table, a name not in [`KNOWN`], a key other than `start` and `max`, a
    /// value that is not a size, a zero, and a `max` below its `start`. A value
    /// that is not `page * 2^k` is rounded up and recorded in
    /// [`Limits::warnings`].
    pub fn from_toml(
        value: Option<&toml::Value>,
        file: &Path,
        page: usize,
    ) -> anyhow::Result<Self> {
        let table = match value {
            None => None,
            Some(v) => Some(
                v.as_table()
                    .ok_or_else(|| anyhow::anyhow!("[limits] must be a table"))?,
            ),
        };
        if let Some(table) = table {
            if let Some(name) = table.keys().find(|k| !KNOWN.iter().any(|s| s.name == **k)) {
                bail!(
                    "unknown limit [limits.{name}] in {}: known limits are {}",
                    file.display(),
                    KNOWN.iter().map(|s| s.name).collect::<Vec<_>>().join(", ")
                );
            }
        }
        let mut warnings = Vec::new();
        let mut limits = Vec::new();
        for spec in KNOWN {
            let set = table.and_then(|t| t.get(spec.name));
            let body = match set {
                None => None,
                Some(v) => Some(v.as_table().ok_or_else(|| {
                    anyhow::anyhow!(
                        "[limits.{}] must be a table in {}",
                        spec.name,
                        file.display()
                    )
                })?),
            };
            if let Some(key) = body.and_then(|b| b.keys().find(|k| *k != "start" && *k != "max")) {
                bail!(
                    "unknown key [limits.{}] {key} in {}: known keys are start, max",
                    spec.name,
                    file.display()
                );
            }
            let mut sized = |key: &str, default: usize| -> anyhow::Result<usize> {
                let Some(v) = body.and_then(|b| b.get(key)) else {
                    return Ok(round_unit(spec.unit, default, page));
                };
                let (n, text) = parse_value(spec.unit, v).map_err(|e| {
                    anyhow::anyhow!("[limits.{}] {key} in {}: {e}", spec.name, file.display())
                })?;
                let used = round_unit(spec.unit, n, page);
                if used != n {
                    let rule = match spec.unit {
                        Unit::PageBytes => {
                            format!("a power-of-two multiple of the {} page", size_text(page))
                        }
                        _ => "a power of two".to_string(),
                    };
                    warnings.push(format!(
                        "[limits.{}] {key} = {text} in {} is not {rule}; using {}. Set it to {} to silence this.",
                        spec.name,
                        file.display(),
                        size_text(used),
                        size_config(used),
                    ));
                }
                Ok(used)
            };
            let start = sized("start", spec.start)?;
            let max = sized("max", spec.max)?;
            if max < start {
                bail!(
                    "[limits.{}] max = {} is below start = {} in {}: raise max or lower start",
                    spec.name,
                    shown(spec.unit, max),
                    shown(spec.unit, start),
                    file.display()
                );
            }
            limits.push(Limit {
                name: spec.name,
                start,
                max,
                unit: spec.unit,
                file: file.into(),
                start_set: body.is_some_and(|b| b.contains_key("start")),
            });
        }
        Ok(Self {
            file: file.to_path_buf(),
            limits,
            warnings,
        })
    }

    /// The limit for `spec`.
    pub fn get(&self, spec: &LimitSpec) -> &Limit {
        self.limits
            .iter()
            .find(|l| l.name == spec.name)
            .expect("every known limit is built")
    }

    /// The config file these limits came from.
    pub fn file(&self) -> &Path {
        &self.file
    }

    /// One line for each value rounded up. A service prints each to stderr at
    /// start, after its own name.
    pub fn warnings(&self) -> &[String] {
        &self.warnings
    }
}

/// Room beyond the cache for connections, buffers and the rest of the heap.
const HEAP_HEADROOM: usize = 64 * 1024 * 1024;
/// The huge page size the reservation is rounded to.
const HUGE_PAGE: usize = 2 * 1024 * 1024;

/// The heap reservation a service makes, and a warning when an explicit
/// `[limits.heap_reserve] start` cannot hold `[limits.cache_bytes] start`.
///
/// The cache is the hot data, so its memory is carved from the huge-page
/// reservation. Unless the config sets `start`, the reservation is the cache's
/// start plus headroom, rounded up to the huge page size, so a default start
/// reserves for the whole cache and the record's cache start is the bound the
/// cache really has. A `start` the config does set is used as written, and a
/// cache above it is named: the caller then bounds the cache to the
/// reservation, so the reported start overstates what the cache can hold and
/// the operator hears why.
///
/// A default start warns about nothing. A warning on every default start is a
/// warning nobody reads.
pub fn heap_reserve(limits: &Limits) -> (usize, Option<String>) {
    let reserve = limits.get(&HEAP_RESERVE);
    let cache = limits.get(&CACHE_BYTES).start();
    if !reserve.start_set() {
        return ((cache + HEAP_HEADROOM).next_multiple_of(HUGE_PAGE), None);
    }
    let warning = (reserve.start() < cache).then(|| {
        format!(
            "[limits.cache_bytes] start = {} is above [limits.heap_reserve] start = {}, so the cache is bounded by the reservation. Raise [limits.heap_reserve] start to at least {} in {}",
            limits.get(&CACHE_BYTES).text(cache),
            reserve.text(reserve.start()),
            reserve.text((cache + HEAP_HEADROOM).next_multiple_of(HUGE_PAGE)),
            limits.file().display()
        )
    });
    (reserve.start(), warning)
}

/// The value a limit of `unit` takes for `n`: `page * 2^k` for a large area, a
/// power of two for a small one, and `n` for a count.
fn round_unit(unit: Unit, n: usize, page: usize) -> usize {
    match unit {
        Unit::PageBytes => page * n.div_ceil(page).next_power_of_two(),
        Unit::Bytes => n.next_power_of_two(),
        Unit::Count => n,
    }
}

fn shown(unit: Unit, n: usize) -> String {
    match unit {
        Unit::Count => n.to_string(),
        _ => size_text(n),
    }
}

/// One config value of a limit: a size for bytes, a whole number for a count.
/// Returns the number and the text as written.
fn parse_value(unit: Unit, v: &toml::Value) -> anyhow::Result<(usize, String)> {
    if unit != Unit::Count {
        return parse_size(v);
    }
    match v {
        toml::Value::Integer(n) => match usize::try_from(*n) {
            Ok(0) => bail!("0 must be above zero"),
            Ok(n) => Ok((n, n.to_string())),
            Err(_) => bail!("{n} is not a count"),
        },
        other => bail!("must be a whole number of entries, got {other}"),
    }
}

/// A size as the config states it: a whole number of bytes, or a number with
/// `B`, `KiB`, `MiB` or `GiB`. Returns the bytes and the text as written.
fn parse_size(v: &toml::Value) -> anyhow::Result<(usize, String)> {
    let (bytes, text) = match v {
        toml::Value::Integer(n) => (u64::try_from(*n).ok(), n.to_string()),
        toml::Value::String(s) => {
            let digits_end = s.find(|c: char| !c.is_ascii_digit()).unwrap_or(s.len());
            let (digits, unit) = s.split_at(digits_end);
            let factor = match unit {
                "" | "B" => Some(1),
                "KiB" => Some(KIB as u64),
                "MiB" => Some(MIB as u64),
                "GiB" => Some(GIB as u64),
                _ => bail!("{s:?} is not a size: write a number of bytes, or a number then B, KiB, MiB or GiB"),
            };
            let n: Option<u64> = digits.parse().ok();
            (n.zip(factor).and_then(|(n, f)| n.checked_mul(f)), s.clone())
        }
        other => bail!("must be a size such as \"512KiB\", got {other}"),
    };
    match bytes.and_then(|b| usize::try_from(b).ok()) {
        Some(0) => bail!("{text} must be above zero"),
        Some(b) => Ok((b, text)),
        None => bail!("{text} is not a size this machine can hold"),
    }
}

/// A size for a message: the largest whole unit, `512 KiB`.
fn size_text(bytes: usize) -> String {
    let (n, unit) = split_unit(bytes);
    format!("{n} {unit}")
}

/// A size for a config line: `512KiB`.
fn size_config(bytes: usize) -> String {
    let (n, unit) = split_unit(bytes);
    format!("{n}{unit}")
}

fn split_unit(bytes: usize) -> (usize, &'static str) {
    if bytes != 0 && bytes.is_multiple_of(GIB) {
        (bytes / GIB, "GiB")
    } else if bytes != 0 && bytes.is_multiple_of(MIB) {
        (bytes / MIB, "MiB")
    } else if bytes != 0 && bytes.is_multiple_of(KIB) {
        (bytes / KIB, "KiB")
    } else {
        (bytes, "B")
    }
}

/// One owned container that follows a [`Limit`]: a page area
/// (`Bounded<u8>`) or a queue (`Bounded<Refresh>`, `Bounded<Batch>`).
///
/// Made at the limit's `start`. A write or a push that does not fit grows it
/// by doubling, clamped at `max`, and keeps the new size. A write that needs
/// more than `max` fails and leaves the size needed in [`Bounded::overflow`],
/// so the caller can build the refusal with [`Limit::exceeded`] and the name of
/// what it was writing. A queue push past `max` hands the item back with that
/// error.
///
/// The storage is a ring, so a queue's pop is O(1). A byte area is kept in one
/// piece after every write, because a caller reads it as one slice.
#[derive(Debug)]
pub struct Bounded<T> {
    limit: Limit,
    items: VecDeque<T>,
    /// The logical capacity, never shrunk.
    cap: usize,
    /// The size the last refused write or push needed.
    overflow: Option<usize>,
    /// The page, request or job the growth line names.
    what: String,
}

impl<T> Bounded<T> {
    /// Allocate the container at the limit's `start`. Start only.
    pub fn new(limit: &Limit) -> Self {
        Self {
            limit: limit.clone(),
            items: VecDeque::with_capacity(limit.start()),
            cap: limit.start(),
            overflow: None,
            what: String::new(),
        }
    }

    pub fn limit(&self) -> &Limit {
        &self.limit
    }

    /// Name the page or request the next growth line is about.
    pub fn set_what(&mut self, what: &str) {
        self.what.clear();
        self.what.push_str(what);
    }

    /// As [`Bounded::set_what`], with a prefix built separately so a caller
    /// that runs per request does not make a `String` to throw away.
    pub fn set_what_parts(&mut self, prefix: &str, what: &str) {
        self.what.clear();
        self.what.push_str(prefix);
        self.what.push_str(what);
    }

    /// The bytes or entries held.
    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// The size the container has grown to, in bytes or entries.
    pub fn capacity(&self) -> usize {
        self.cap
    }

    /// The size the last refused write or push needed, if one was refused
    /// since [`Bounded::clear`].
    pub fn overflow(&self) -> Option<usize> {
        self.overflow
    }

    /// Empty the container for the next use. The capacity stays.
    pub fn clear(&mut self) {
        self.items.clear();
        self.overflow = None;
    }

    /// Drop the first `n` items or bytes and keep the capacity. The byte path's
    /// send buffer uses this after a partial write. What is left stays in one
    /// piece.
    pub fn drain_front(&mut self, n: usize) {
        let n = n.min(self.items.len());
        self.items.drain(..n);
    }

    /// Make room for `needed` bytes or entries in all, or record the refusal.
    /// The one place that doubles, clamps at `max`, records `overflow` and
    /// logs.
    fn reserve_total(&mut self, needed: usize) -> bool {
        if needed <= self.cap {
            return true;
        }
        if needed > self.limit.max {
            self.overflow = Some(needed);
            return false;
        }
        let Some(cap) = self.limit.grown(self.cap, needed) else {
            self.overflow = Some(needed);
            return false;
        };
        let from = self.cap;
        let extra = cap.saturating_sub(self.items.len());
        self.items.reserve_exact(extra);
        self.cap = cap;
        self.limit.log_growth(from, cap, &self.what);
        true
    }

    /// The oldest item without removing it.
    pub fn front(&self) -> Option<&T> {
        self.items.front()
    }

    /// Remove and return the oldest item.
    pub fn pop_front(&mut self) -> Option<T> {
        self.items.pop_front()
    }

    pub fn contains(&self, item: &T) -> bool
    where
        T: PartialEq,
    {
        self.items.contains(item)
    }

    /// Add `item` at the back. Past the maximum the queue is unchanged and the
    /// item is returned beside the error, naming `what` was refused.
    pub fn push_back(&mut self, item: T, what: &str) -> Result<(), (T, LimitExceeded)> {
        let needed = self.len() + 1;
        if needed > self.cap {
            // Only a growth line needs the name, so a push that fits copies
            // nothing.
            self.set_what(what);
        }
        if !self.reserve_total(needed) {
            return Err((item, self.limit.exceeded(needed, what)));
        }
        self.items.push_back(item);
        Ok(())
    }
}

impl std::ops::Deref for Bounded<u8> {
    type Target = [u8];

    fn deref(&self) -> &[u8] {
        self.as_bytes()
    }
}

impl std::ops::DerefMut for Bounded<u8> {
    fn deref_mut(&mut self) -> &mut [u8] {
        self.items.as_mut_slices().0
    }
}

impl Bounded<u8> {
    /// The bytes written since the last [`Bounded::clear`].
    pub fn as_bytes(&self) -> &[u8] {
        let (bytes, rest) = self.items.as_slices();
        debug_assert!(rest.is_empty(), "a byte area is kept in one piece");
        bytes
    }

    /// Append `bytes`. Returns false, having recorded the size needed, when
    /// they do not fit below the limit's `max`.
    pub fn extend_from_slice(&mut self, bytes: &[u8]) -> bool {
        if !self.reserve_total(self.len() + bytes.len()) {
            return false;
        }
        self.items.extend(bytes);
        // A write after `drain_front` can wrap the ring. Readers take the
        // area as one slice, so it is put back in one piece here.
        self.items.make_contiguous();
        true
    }
}

impl io::Write for Bounded<u8> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        if self.extend_from_slice(buf) {
            Ok(buf.len())
        } else {
            Err(io::Error::other(format!(
                "limit {} is full at {}",
                self.limit.name,
                size_text(self.limit.max)
            )))
        }
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::io::Write;

    const FILE: &str = "/etc/m6/site.toml";

    fn parse(body: &str, page: usize) -> anyhow::Result<Limits> {
        let v: toml::Value = toml::from_str(body).unwrap();
        Limits::from_toml(v.get("limits"), Path::new(FILE), page)
    }

    fn render_page(l: &Limits) -> Limit {
        l.get(&RENDER_PAGE).clone()
    }

    #[test]
    fn no_table_is_the_defaults_and_silent() {
        for page in [4096, 16384] {
            let l = parse("", page).unwrap();
            assert_eq!(render_page(&l).start(), 512 * KIB);
            assert_eq!(render_page(&l).max(), 4 * MIB);
            assert!(l.warnings().is_empty());
        }
    }

    /// The default reservation covers the default cache, and says nothing. The
    /// wrong outcome is the one this replaces: every default start reserved
    /// 32 MiB for a cache the record reported at 128 MiB, so the cache was
    /// silently a quarter of the bound the operator read and each start told
    /// them to raise a limit they never set.
    #[test]
    fn the_default_reservation_holds_the_default_cache_with_no_warning() {
        let l = parse("", 4096).unwrap();
        let (bytes, warning) = heap_reserve(&l);
        assert!(warning.is_none(), "{warning:?}");
        assert_eq!(bytes, 192 * MIB);
        // The cache really can hold its reported start inside it.
        assert!(l.get(&CACHE_BYTES).start() <= bytes);
    }

    /// A reservation below the cache warns, naming both keys and the value to
    /// set, and the reservation is the one the config set.
    #[test]
    fn an_explicit_reservation_below_the_cache_warns_and_is_used_as_written() {
        let l = parse("[limits.heap_reserve]\nstart = \"64MiB\"\n", 4096).unwrap();
        let (bytes, warning) = heap_reserve(&l);
        assert_eq!(bytes, 64 * MIB);
        let warning = warning.expect("128 MiB of cache cannot fit in 64 MiB");
        assert!(warning.contains("[limits.cache_bytes] start"), "{warning}");
        assert!(
            warning.contains("is above [limits.heap_reserve] start"),
            "{warning}"
        );
        assert!(warning.contains(FILE), "{warning}");
        let l = parse("[limits.heap_reserve]\nstart = \"256MiB\"\n", 4096).unwrap();
        assert!(heap_reserve(&l).1.is_none());
    }

    #[test]
    fn set_values_are_read_in_every_unit() {
        let l = parse(
            "[limits.render_page]\nstart = \"1MiB\"\nmax = 8388608\n",
            4096,
        )
        .unwrap();
        assert_eq!(render_page(&l).start(), MIB);
        assert_eq!(render_page(&l).max(), 8 * MIB);
        assert!(l.warnings().is_empty());
        let l = parse("[limits.render_page]\nmax = \"1GiB\"\n", 4096).unwrap();
        assert_eq!(render_page(&l).max(), GIB);
    }

    /// 500 KiB is no power-of-two multiple of a 16 KiB page: it is rounded up
    /// to 512 KiB, and the one warning names the key, the file, the value set
    /// and the value used.
    #[test]
    fn a_value_off_the_page_rule_is_rounded_up_and_warned() {
        let l = parse("[limits.render_page]\nstart = \"500KiB\"\n", 16384).unwrap();
        assert_eq!(render_page(&l).start(), 512 * KIB);
        assert_eq!(
            l.warnings(),
            [format!(
                "[limits.render_page] start = 500KiB in {FILE} is not a power-of-two multiple of the 16 KiB page; using 512 KiB. Set it to 512KiB to silence this."
            )]
        );
    }

    /// 48 KiB is a multiple of the page but not a power-of-two multiple.
    #[test]
    fn a_multiple_that_is_not_a_power_of_two_is_rounded() {
        let l = parse("[limits.render_page]\nstart = \"48KiB\"\n", 16384).unwrap();
        assert_eq!(render_page(&l).start(), 64 * KIB);
        assert_eq!(l.warnings().len(), 1);
    }

    #[test]
    fn an_aligned_value_is_silent() {
        let l = parse(
            "[limits.render_page]\nstart = \"64KiB\"\nmax = \"2MiB\"\n",
            16384,
        )
        .unwrap();
        assert!(l.warnings().is_empty());
    }

    #[test]
    fn values_that_cannot_work_refuse_to_start() {
        let cases = [
            (
                "[limits.render_page]\nstart = \"8MiB\"\n",
                "[limits.render_page] max = 4 MiB is below start = 8 MiB",
            ),
            (
                "[limits.render_page]\nmax = \"256KiB\"\n",
                "[limits.render_page] max = 256 KiB is below start = 512 KiB",
            ),
            ("[limits.render_page]\nstart = 0\n", "0 must be above zero"),
            (
                "[limits.render_page]\nstart = \"12 parsecs\"\n",
                "is not a size",
            ),
            (
                "[limits.render_page]\nstart = true\n",
                "must be a size such as",
            ),
            (
                "[limits.render_page]\nbig = 1\n",
                "unknown key [limits.render_page] big",
            ),
            (
                "[limits.render_pages]\nmax = 1\n",
                "unknown limit [limits.render_pages]",
            ),
            ("limits = 3\n", "[limits] must be a table"),
        ];
        for (body, want) in cases {
            let err = parse(body, 4096).unwrap_err().to_string();
            assert!(err.contains(want), "{body:?} gave {err}");
            if !want.starts_with('[') || want.contains("below") {
                assert!(
                    err.contains(FILE) || err.contains("must be a table"),
                    "{err}"
                );
            }
        }
    }

    fn buf(start: usize, max: usize) -> Bounded<u8> {
        let body = format!("[limits.render_page]\nstart = {start}\nmax = {max}\n");
        Bounded::new(&render_page(&parse(&body, 4096).unwrap()))
    }

    #[test]
    fn growth_doubles_clamps_at_max_and_never_shrinks() {
        let mut b = buf(4096, 4 * 4096);
        assert_eq!(b.capacity(), 4096);
        b.write_all(&[1; 4096]).unwrap();
        assert_eq!(b.capacity(), 4096, "a page that fits does not grow");
        b.write_all(&[1; 1]).unwrap();
        assert_eq!(b.capacity(), 2 * 4096, "one byte past start doubles");
        b.write_all(&vec![1; 3 * 4096 - 1]).unwrap();
        assert_eq!(b.capacity(), 4 * 4096, "the last step is clamped to max");
        b.clear();
        assert_eq!(b.capacity(), 4 * 4096, "clear keeps the size");
        assert!(b.as_bytes().is_empty());
    }

    #[test]
    fn one_big_write_doubles_until_it_fits() {
        let mut b = buf(4096, 64 * 4096);
        b.write_all(&vec![0; 5 * 4096]).unwrap();
        assert_eq!(b.capacity(), 8 * 4096);
    }

    /// Past max the write is refused, the area keeps its size and its bytes,
    /// and the error names the limit, the size needed, what was refused and
    /// the key and file to raise.
    #[test]
    fn past_max_the_error_names_the_key_and_the_file() {
        let mut b = buf(4096, 2 * 4096);
        b.write_all(&vec![0; 2 * 4096]).unwrap();
        assert!(b.write_all(&[0; 10]).is_err());
        assert_eq!(b.overflow(), Some(2 * 4096 + 10));
        assert_eq!(b.capacity(), 2 * 4096);
        let msg = b
            .limit()
            .exceeded(b.overflow().unwrap(), "page /blog/x")
            .to_string();
        assert_eq!(
            msg,
            format!(
                "page /blog/x needs at least 8202 B, over [limits.render_page] max = 8 KiB in {FILE}; raise max to fix this"
            )
        );
        b.clear();
        assert_eq!(b.overflow(), None);
    }

    #[test]
    fn every_known_limit_has_valid_defaults() {
        for page in [4096, 16384, 65536] {
            let l = parse("", page).unwrap();
            assert!(l.warnings().is_empty(), "{:?}", l.warnings());
            for spec in KNOWN {
                let limit = l.get(spec);
                assert!(limit.start() <= limit.max(), "{}", spec.name);
                if spec.unit != Unit::Count {
                    assert!(limit.start().is_power_of_two(), "{}", spec.name);
                    assert!(limit.max().is_power_of_two(), "{}", spec.name);
                }
            }
        }
    }

    #[test]
    fn a_count_is_used_as_written_and_a_zero_is_refused() {
        let l = parse("[limits.refresh_queue]\nstart = 10\nmax = 300\n", 4096).unwrap();
        let q = l.get(&REFRESH_QUEUE);
        assert_eq!((q.start(), q.max()), (10, 300));
        assert!(l.warnings().is_empty());
        let err = parse("[limits.refresh_queue]\nmax = 0\n", 4096)
            .unwrap_err()
            .to_string();
        assert!(err.contains("0 must be above zero"), "{err}");
        let err = parse("[limits.refresh_queue]\nmax = \"4KiB\"\n", 4096)
            .unwrap_err()
            .to_string();
        assert!(err.contains("whole number of entries"), "{err}");
    }

    /// A small area is rounded to a power of two, not to a page.
    #[test]
    fn a_small_area_rounds_to_a_power_of_two() {
        let l = parse("[limits.smtp_reply]\nstart = 600\n", 16384).unwrap();
        assert_eq!(l.get(&SMTP_REPLY).start(), 1024);
        assert!(l.warnings()[0].contains("is not a power of two; using 1 KiB"));
    }

    /// `start_set` tells a configured `start` from the built-in default, so a
    /// service can derive its own default only when the operator named none.
    #[test]
    fn start_set_tells_a_configured_start_from_the_default() {
        let none = parse("", 4096).unwrap();
        assert!(!none.get(&HEAP_RESERVE).start_set());
        assert_eq!(none.get(&HEAP_RESERVE).start(), 32 * MIB);
        let set = parse("[limits.heap_reserve]\nstart = \"100MiB\"\n", 4096).unwrap();
        assert!(set.get(&HEAP_RESERVE).start_set());
        assert_eq!(set.get(&HEAP_RESERVE).start(), 128 * MIB);
        assert!(set.warnings()[0].contains("heap_reserve"));
    }

    #[test]
    fn grown_doubles_clamps_and_refuses_past_max() {
        let limit = Limit::custom(&REQUEST_BODY, 1024, 8192);
        assert_eq!(limit.grown(1024, 1000), Some(1024));
        assert_eq!(limit.grown(1024, 1025), Some(2048));
        assert_eq!(limit.grown(2048, 5000), Some(8192));
        assert_eq!(limit.grown(8192, 8193), None);
        assert_eq!(limit.grown_to(8192, 8193, 8192 + 100), Some(8292));
        let msg = limit.exceeded(8193, "request").to_string();
        assert_eq!(
            msg,
            "request needs at least 8193 B, over [limits.request_body] max = 8 KiB in the config file; raise max to fix this"
        );
    }

    #[test]
    fn a_queue_grows_keeps_its_size_and_refuses_past_max() {
        let limit = Limit::custom(&REFRESH_QUEUE, 2, 4);
        let mut q = Bounded::new(&limit);
        assert_eq!(q.capacity(), 2);
        q.push_back(1, "an item").unwrap();
        q.push_back(2, "an item").unwrap();
        assert_eq!(q.capacity(), 2, "within the start nothing grows");
        q.push_back(3, "an item").unwrap();
        assert_eq!(q.capacity(), 4, "one past the start doubles");
        q.push_back(4, "an item").unwrap();
        let (item, err) = q.push_back(5, "a background refresh").unwrap_err();
        assert_eq!(item, 5, "the refused item comes back");
        assert_eq!(
            err.to_string(),
            "a background refresh needs at least 5, over [limits.refresh_queue] max = 4 in the config file; raise max to fix this"
        );
        assert_eq!(q.len(), 4);
        assert_eq!(q.overflow(), Some(5), "the refused size is kept");
        q.clear();
        assert_eq!(q.capacity(), 4, "the queue never shrinks");
        assert_eq!(q.overflow(), None);
    }

    /// A queue pops from a ring: FIFO order holds across many wraps, the
    /// capacity stays at its limit, and a byte area drained from the front
    /// and written again still reads as one slice.
    #[test]
    fn a_queue_pops_in_order_across_wraps_and_a_byte_area_stays_whole() {
        let mut q = Bounded::<u32>::new(&Limit::custom(&REFRESH_QUEUE, 4, 4));
        let mut next = 0;
        for i in 0..1000 {
            q.push_back(i, "an item").unwrap();
            if q.len() == 4 {
                assert_eq!(q.pop_front(), Some(next));
                next += 1;
            }
        }
        assert_eq!(q.capacity(), 4);
        assert_eq!(q.items.capacity(), 4, "pops free room in place");

        let mut bytes = Bounded::<u8>::new(&Limit::custom(&REQUEST_BODY, 8, 8));
        for round in 0u8..50 {
            assert!(bytes.extend_from_slice(&[round, round, round]));
            bytes.drain_front(2);
            assert!(bytes.len() <= 8);
            assert_eq!(bytes.as_bytes().last(), Some(&round));
            assert_eq!(bytes.as_bytes().len(), bytes.len(), "one slice");
            if bytes.len() > 4 {
                bytes.drain_front(bytes.len());
            }
        }
    }

    /// The collapse: one `Bounded<T>` is a byte area and a queue. If a second
    /// container type comes back, the two `Bounded::<..>::new` calls stop
    /// compiling against one generic function.
    #[test]
    fn one_type_is_both_a_byte_area_and_a_queue() {
        fn capacity_of<T>(b: &Bounded<T>) -> usize {
            b.capacity()
        }

        let mut bytes = Bounded::<u8>::new(&Limit::custom(&REQUEST_BODY, 4, 16));
        bytes.set_what("a request body");
        assert_eq!(capacity_of(&bytes), 4);
        assert!(bytes.extend_from_slice(&[1, 2, 3, 4, 5]));
        assert_eq!(bytes.as_bytes(), &[1, 2, 3, 4, 5]);
        assert_eq!(capacity_of(&bytes), 8, "one byte past start doubles");

        let mut queue = Bounded::<u32>::new(&Limit::custom(&REFRESH_QUEUE, 2, 4));
        assert_eq!(capacity_of(&queue), 2);
        queue.push_back(10, "an item").unwrap();
        queue.push_back(11, "an item").unwrap();
        queue.push_back(12, "an item").unwrap();
        assert_eq!(capacity_of(&queue), 4, "one entry past start doubles");
        assert_eq!(queue.pop_front(), Some(10));
        assert_eq!(queue.len(), 2, "the pop is shared with the byte path");
    }
}
