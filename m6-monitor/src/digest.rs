//! Turning a fleet of readings into one answer.
//!
//! This is the module that is allowed to have opinions. `m6_core::host` and
//! `m6_core::telemetry` report numbers and never judge them; the thresholds
//! live here, because what counts as too full or too hot is a property of a
//! deployment rather than of m6.

use m6_core::tls::Fingerprint;
use serde::Serialize;

use crate::poll::{HeaderCheckResult, NodeReading};

/// Thresholds. Deliberately a value rather than constants, so a deployment can
/// set its own without patching the binary.
#[derive(Debug, Clone, Serialize)]
pub struct Thresholds {
    pub disk_used: f64,
    pub memory_used: f64,
    /// Cache fill fraction above which the check warns. Fill is `bytes /
    /// limit` from the metrics document's `cache` object; a limit of zero has
    /// no fraction and is reported as absent rather than as full.
    pub cache_fill_warn: f64,
    /// Cache fill fraction above which the check faults. Fill is the same
    /// figure the warning reads.
    pub cache_fill_fault: f64,
    /// Load average per CPU. Load is a queue length, so the only meaningful
    /// comparison is against the number of CPUs.
    pub load_per_cpu: f64,
    pub thermal_celsius: f32,
    /// Days left on the served certificate below which this warns.
    ///
    /// m6-http reports the number and this decides what is too few, which is
    /// the split the rest of this file keeps: core reports, the monitor judges.
    ///
    /// The default is 21 days, and the reasoning is about renewal attempts
    /// rather than about the certificate. An *ACME* (Automatic Certificate
    /// Management Environment) client on the common 90-day certificate starts
    /// renewing at 30 days left and retries daily. A threshold at 21 therefore
    /// means renewal has been failing for about nine days and nine attempts
    /// before anyone is told, which is the point: a threshold inside the
    /// renewal window fires on the first transient failure and gets ignored,
    /// and an ignored warning is the same as no warning. A deployment renewing
    /// on a different schedule sets its own.
    pub cert_expiry_days: i64,
    /// Whether the deployment declares that the fleet serves one certificate.
    /// Read from `[monitor] one_certificate`, default false.
    ///
    /// Off by default because m6 is a generic web engine and a fleet may
    /// legitimately run one certificate per node: the user guide documents
    /// per-node renewal, and an origin and a cache node need not share a
    /// certificate. With it off, the monitor warns only for the shape a missed
    /// renewal leaves behind, which is some nodes agreeing and one that does
    /// not. That inference is silent for a two-node fleet, which is a real
    /// fleet shape, and for a node that reissued into the same expiry as the
    /// others, which the fingerprint now catches when the deployment says the
    /// certificate is shared.
    ///
    /// Setting it says the fleet is meant to carry one certificate, so a node
    /// whose leaf fingerprint differs is a fault and not a question.
    ///
    /// Three inferred rules were considered and rejected. A majority calls the
    /// stale half correct when two nodes agree and the renewed one does not,
    /// which is the case the check exists for. The first-seen value lets one
    /// poll's timing decide forever which node is right, so a node that
    /// answered first after a restart becomes the reference. A quorum has no
    /// answer for a two-node fleet, which is the fleet where the inference is
    /// already silent. The deployment knows which it is, so it says.
    pub one_certificate: bool,
    /// Seconds since a peer's latest WireGuard handshake above which the
    /// tunnel is a fault. Read from `[monitor] tunnel_handshake_max_age_s`.
    ///
    /// WireGuard rekeys about every 120 seconds while traffic flows, and the
    /// monitor's own probe each poll is that traffic. Config loading therefore
    /// refuses a limit below the top-level `poll_interval_s` plus `timeout_ms`
    /// rounded up to whole seconds plus 180. The 180 covers one rekey and a
    /// minute of slack, and also the period of the timer that writes the
    /// handshakes file: that period is not known to the monitor, so it must fit
    /// inside the 180 seconds. The time is the last SUCCESSFUL handshake, so it
    /// is the slow signal and the probe is the fast one.
    pub tunnel_handshake_age_s: u64,
    /// Seconds since a node last answered `/health` with 200 above which the
    /// check flags it. Read from `[monitor] health_last_ok_max_age_s`, which
    /// defaults to three poll intervals.
    ///
    /// The age itself comes from the history, so a service with no history
    /// file cannot judge it and shows the absence instead. The digest already
    /// faults a node that is degraded or unreachable, and the check adds the
    /// age as its own fault when it passes the limit, so the verdict says how
    /// long the node has been in that state.
    pub health_last_ok_age_s: u64,
}

/// The default for `Thresholds::tunnel_handshake_age_s`, in seconds.
pub const DEFAULT_TUNNEL_HANDSHAKE_AGE_S: u64 = 600;

/// How many poll intervals a node's last 200 may be old by default.
///
/// One number describes the cadence: a deployment that changes
/// `poll_interval_s` gets a limit that follows it, without a second setting to
/// keep in step.
pub const HEALTH_LAST_OK_POLLS: u64 = 3;

impl Default for Thresholds {
    fn default() -> Self {
        Self {
            disk_used: 0.80,
            memory_used: 0.90,
            cache_fill_warn: 0.80,
            cache_fill_fault: 0.90,
            load_per_cpu: 2.0,
            thermal_celsius: 80.0,
            cert_expiry_days: 21,
            one_certificate: false,
            tunnel_handshake_age_s: DEFAULT_TUNNEL_HANDSHAKE_AGE_S,
            health_last_ok_age_s: crate::DEFAULT_POLL_SECS.saturating_mul(HEALTH_LAST_OK_POLLS),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize)]
pub enum Level {
    Ok,
    Warn,
    Fault,
}

#[derive(Debug, Clone, Serialize)]
pub struct Finding {
    pub level: Level,
    pub node: String,
    pub text: String,
}

/// Why a node reports itself degraded.
///
/// `/health` answers 503 `degraded` for one cause: a dependency this node needs
/// is failing, which today is an edge's origin. The body names the node and no
/// dependency, because `/health` is public and unsecured. The node's own log
/// names the dependency in the warn line it writes on the change, so this
/// reason names the cause the monitor can know and points at the log for which
/// one. It names no mechanism of its own: a second reason string here would
/// claim knowledge the monitor does not have.
pub(crate) const DEGRADED_REASON: &str =
    "a dependency is not answering, see the node's log for which one";

/// The whole fleet, summarised.
#[derive(Debug, Clone, Serialize)]
pub struct Digest {
    pub generated_at: String,
    pub nodes: Vec<NodeDigest>,
    pub findings: Vec<Finding>,
    /// Worst level across the fleet.
    pub level: Level,
    pub thresholds: Thresholds,
    /// Seconds since the WireGuard handshakes file was last written. One fact
    /// about the monitor host, `None` when there is no readable file.
    pub handshake_file_age_s: Option<u64>,
    /// The state of the poll history. `None` under `--check`, which keeps none.
    pub history: Option<crate::history::HistoryDigest>,
    /// One entry per node polled as several processes (`processes` in the
    /// fleet config), empty otherwise and then absent from the JSON.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub process_groups: Vec<ProcessGroup>,
    /// The start-up record of each node and app, with the deploy's expected
    /// values beside it. Filled by `startup::judge` after this build, so the
    /// two readers of the journal cannot disagree about what a record says.
    pub startup: crate::startup::StartupDigest,
    /// One entry per configured event series, filled after this build by
    /// `events::findings`. Absent from the JSON when the deployment declares
    /// none, so a monitor that was never asked about a series says nothing
    /// rather than reporting a zero.
    #[serde(skip_serializing_if = "Vec::is_empty")]
    pub events: Vec<crate::events::EventSeries>,
}

/// One node's processes added together: the node's real traffic, where one
/// process's reading is only its share.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct ProcessGroup {
    pub node: String,
    /// How many processes the config lists.
    pub processes: usize,
    /// Those that answered `/health` as their own index.
    pub up: usize,
    /// The names of the ones that did not, as `<node>/<index>`.
    pub down: Vec<String>,
    /// How many of the processes had a metrics document in the journal, which
    /// the sums cover.
    pub reporting: usize,
    pub requests_total: u64,
    pub cache_hits_total: u64,
    pub cache_misses_total: u64,
}

/// A reading's node name and process index, when its name is `<node>/<index>`.
fn process_of(name: &str) -> Option<(&str, u32)> {
    let (node, index) = name.rsplit_once('/')?;
    Some((node, index.parse().ok()?))
}

/// Add each multi-process node's readings together. Nodes keep the order they
/// first appear in, and a node polled as one address makes no group.
pub fn process_groups(readings: &[NodeReading]) -> Vec<ProcessGroup> {
    let mut groups: Vec<ProcessGroup> = Vec::new();
    for r in readings {
        let Some((node, _)) = process_of(&r.name) else {
            continue;
        };
        let at = match groups.iter().position(|g| g.node == node) {
            Some(i) => i,
            None => {
                groups.push(ProcessGroup {
                    node: node.to_string(),
                    processes: 0,
                    up: 0,
                    down: Vec::new(),
                    reporting: 0,
                    requests_total: 0,
                    cache_hits_total: 0,
                    cache_misses_total: 0,
                });
                groups.len() - 1
            }
        };
        let g = &mut groups[at];
        g.processes += 1;
        if r.is_up() {
            g.up += 1;
        } else {
            g.down.push(r.name.clone());
        }
        if let Some(p) = &r.perf {
            g.reporting += 1;
            g.requests_total += p.metrics.requests_total;
            g.cache_hits_total += p.metrics.cache_hits_total;
            g.cache_misses_total += p.metrics.cache_misses_total;
        }
    }
    groups
}

impl Digest {
    /// Add a finding after the build, keeping faults first and the level true.
    pub fn add_finding(&mut self, f: Finding) {
        self.findings.push(f);
        self.findings.sort_by_key(|f| std::cmp::Reverse(f.level));
        self.level = self
            .findings
            .iter()
            .map(|f| f.level)
            .max()
            .unwrap_or(Level::Ok);
    }
}

#[derive(Debug, Clone, Serialize)]
pub struct NodeDigest {
    pub name: String,
    pub role: String,
    /// Where this reading came from, so a report can be checked against the
    /// fleet config without opening it.
    pub url: String,
    pub status: String,
    /// What the node calls itself. Reported separately from `name` so that a
    /// config pointing at the wrong box is visible rather than silently
    /// relabelled.
    pub reported_node: Option<String>,
    pub rtt_ms: Option<f64>,
    /// The m6 release the node is running, as the full version string from the
    /// metrics document, for example `1.16.0-rc.1-abc123def456`. The commit
    /// after the dash is what the release tag cannot say: Rust is not
    /// byte-reproducible, so one tag built twice gives two binaries reporting
    /// one release, and the commit tells them apart. [`commit`] reads it.
    /// `None` when the node predates the field, which reads as "cannot say"
    /// and never as agreement: a fleet where one node is silent about its
    /// version is exactly the case the drift check must not call uniform.
    pub version: Option<String>,
    /// Which binary reported the version, from the metrics document. A node
    /// runs several and "the node is on 1.10.0" has never been one fact.
    pub binary: Option<String>,
    pub uptime_s: Option<u64>,
    pub host_uptime_s: Option<u64>,
    pub requests_total: Option<u64>,
    pub hit_rate: Option<f64>,
    pub hit_p50_ns: Option<u64>,
    pub hit_p99_ns: Option<u64>,
    /// How many samples the percentiles above were taken over.
    ///
    /// Carried because `hit_p50_ns` cannot be read without it. The number is
    /// **load-dependent** -- `docs/PERFORMANCE.md` §4, "Cache-hit latency, and
    /// why it is load dependent": the same binary on the
    /// same node reads 3,900ns over a window of 50-70 hits and 1,064ns over
    /// ~1,200, because the cache-hit path goes cold between requests on a
    /// near-idle VM. A percentile with no count beside it looks like a
    /// regression whenever traffic is quiet, and a p50 over one sample reads
    /// exactly like a p50 over a thousand.
    pub hit_samples: Option<usize>,
    pub backend_errors: Option<u64>,
    /// Each socket pool and how many members it holds.
    pub pools: Vec<(String, usize)>,
    pub load_one: Option<f64>,
    pub cpus: Option<usize>,
    pub memory_used: Option<f64>,
    pub memory_total_bytes: Option<u64>,
    pub disk_used: Option<f64>,
    pub disk_total_bytes: Option<u64>,
    pub thermal_max_c: Option<f32>,
    /// Seconds left on the soonest-expiring certificate the node is serving,
    /// from the metrics document.
    ///
    /// The soonest rather than the leaf's, because a chain is only good until
    /// its first expiry and an operator wants one number per node. Negative on
    /// a certificate that has already expired. `None` when the node reported no
    /// certificate at all, which reads as "cannot say" and never as "plenty of
    /// time": a node silent about its expiry is the exact case this check must
    /// not call healthy, for the reason `version` gives above.
    pub cert_expires_in_seconds: Option<i64>,
    /// `notAfter` of the soonest-expiring certificate the node is serving, as
    /// an absolute time.
    ///
    /// Carried beside the countdown above because the two answer different
    /// questions. A countdown is what one node has left, and it is measured
    /// against the moment that node was polled, so two nodes serving one
    /// certificate report figures that differ by the seconds between their
    /// polls. An absolute `notAfter` is a property of the certificate, so
    /// comparing it ACROSS nodes is exact, and that comparison is the only way
    /// to see a fleet whose nodes have stopped agreeing about what they serve.
    pub cert_not_after_unix: Option<i64>,
    /// SHA-256 of the leaf certificate this node is serving, from the metrics
    /// document.
    ///
    /// This is the identity the expiry cannot give. Two certificates can
    /// expire on the same day, and then `cert_not_after_unix` above cannot
    /// tell them apart while a client sees two different certificates. The
    /// fleet comparison groups on this value and not on the expiry.
    ///
    /// The leaf only: `depth` 0 is the certificate a client validates and the
    /// one an *ACME* client renews, and a shared certificate is one leaf.
    /// `None` when the node reported no fingerprint, which covers a node older
    /// than the field and a chain with an unreadable member. `None` reads as
    /// "cannot say" and is never counted as agreeing with the others.
    pub cert_fingerprint: Option<Fingerprint>,
    pub perf_error: Option<String>,
    /// The WireGuard tunnel from the monitor host to this node, if configured.
    pub tunnel: Option<TunnelDigest>,
    /// This node's traffic and security summary, from the traffic document.
    ///
    /// The check prints these facts in sections D and E. The digest carried
    /// none of them until #220, so a consumer of `/digest` was told less about
    /// a node's traffic than a reader of `/check`. `None` when the journal held
    /// no traffic line for the node, which is why `traffic_error` sits beside
    /// it.
    pub traffic: Option<TrafficDigest>,
    /// Why `traffic` is absent, when it is. Two silences read differently: a
    /// node with no traffic summary and a node whose summary is empty must not
    /// look the same, the rule `perf_error` already follows.
    pub traffic_error: Option<String>,
    /// The node's cache figures, from the metrics document's `cache` object.
    /// `None` on a node older than the field, and on a process whose binary
    /// has no cache. The fill fraction is derived here from `bytes` and
    /// `limit`, so the digest carries one fact and every reader agrees.
    pub cache: Option<CacheDigest>,
}

/// One node's cache, as the check and the history report it.
#[derive(Debug, Clone, Serialize)]
pub struct CacheDigest {
    pub bytes: u64,
    pub limit: u64,
    pub entries: u64,
    pub disk_bytes: u64,
    pub evictions: u64,
    pub disk_full: u64,
    pub expired: u64,
    /// `bytes / limit`, `None` when `limit` is zero so a zero limit is not
    /// divided by.
    pub fill: Option<f64>,
}

/// One node's tunnel, as figures and states.
#[derive(Debug, Clone, Serialize)]
pub struct TunnelDigest {
    pub address: String,
    /// The minimum of the samples, in milliseconds.
    pub rtt_ms: Option<f64>,
    pub rtt_samples_ms: Vec<f64>,
    pub probe: ProbeState,
    pub probe_error: Option<String>,
    pub handshake: HandshakeState,
    pub handshake_age_s: Option<u64>,
    pub handshake_detail: Option<String>,
}

/// How the tunnel probe ended, serialised as `connected`, `refused`,
/// `no_answer` or `failed`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum ProbeState {
    Connected,
    Refused,
    NoAnswer,
    Failed,
}

impl ProbeState {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Connected => "connected",
            Self::Refused => "refused",
            Self::NoAnswer => "no_answer",
            Self::Failed => "failed",
        }
    }
}

/// The handshake state. `Ok` means a timestamp exists, and its staleness is a
/// finding of its own.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HandshakeState {
    Ok,
    Never,
    PeerAbsent,
    /// The node has a tunnel but no `public_key`.
    NoPublicKey,
    /// Tunnels are configured but `wg_handshakes_file` is not set.
    NoHandshakesFile,
    FileMissing,
    FileError,
    /// The handshakes file is older than the limit, so no age is judged.
    FileStale,
}

impl HandshakeState {
    /// The serialised name, for the history.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Ok => "ok",
            Self::Never => "never",
            Self::PeerAbsent => "peer_absent",
            Self::NoPublicKey => "no_public_key",
            Self::NoHandshakesFile => "no_handshakes_file",
            Self::FileMissing => "file_missing",
            Self::FileError => "file_error",
            Self::FileStale => "file_stale",
        }
    }
}

impl TunnelDigest {
    /// `rtt 0.40ms (n 3, connected)`, the wording of /check section H and the page.
    pub fn rtt_text(&self) -> String {
        match self.rtt_ms {
            Some(min) => format!(
                "rtt {min:.2}ms (n {}, {})",
                self.rtt_samples_ms.len(),
                self.probe.as_str()
            ),
            None => format!(
                "rtt -  ({}: {})",
                self.probe.as_str(),
                self.probe_error.as_deref().unwrap_or("no samples")
            ),
        }
    }

    /// `42s ago`, `never` and the other states, in one wording for both views.
    pub fn handshake_text(&self) -> String {
        match self.handshake {
            HandshakeState::Ok => match self.handshake_age_s {
                Some(a) => format!("{a}s ago"),
                None => "ok".to_string(),
            },
            HandshakeState::Never => "never".to_string(),
            HandshakeState::PeerAbsent => "peer not on this host's interface".to_string(),
            HandshakeState::NoPublicKey => "unknown (no public_key)".to_string(),
            HandshakeState::NoHandshakesFile => "unknown (no wg_handshakes_file)".to_string(),
            HandshakeState::FileMissing => "file missing".to_string(),
            HandshakeState::FileError => "file unreadable".to_string(),
            HandshakeState::FileStale => "unknown (handshakes file is stale)".to_string(),
        }
    }
}

fn tunnel_digest(t: &crate::tunnel::TunnelReading) -> TunnelDigest {
    use crate::tunnel::{Handshake, Probe};
    let (probe, probe_error) = match &t.probe.outcome {
        Probe::Connected => (ProbeState::Connected, None),
        Probe::Refused => (ProbeState::Refused, None),
        Probe::NoAnswer(e) => (ProbeState::NoAnswer, Some(e.clone())),
        Probe::Failed(e) => (ProbeState::Failed, Some(e.clone())),
    };
    let ms: Vec<f64> = t
        .probe
        .samples
        .iter()
        .map(|d| d.as_secs_f64() * 1000.0)
        .collect();
    let (handshake, handshake_age_s, handshake_detail) = match &t.handshake {
        Handshake::NoPublicKey => (HandshakeState::NoPublicKey, None, None),
        Handshake::NoHandshakesFile => (HandshakeState::NoHandshakesFile, None, None),
        Handshake::FileMissing(p) => (HandshakeState::FileMissing, None, Some(p.clone())),
        Handshake::FileError(e) => (HandshakeState::FileError, None, Some(e.clone())),
        Handshake::FileStale { path, .. } => (HandshakeState::FileStale, None, Some(path.clone())),
        Handshake::PeerAbsent => (HandshakeState::PeerAbsent, None, None),
        Handshake::Never => (HandshakeState::Never, None, None),
        Handshake::At { age_s } => (HandshakeState::Ok, Some(*age_s), None),
    };
    TunnelDigest {
        address: t.address.clone(),
        rtt_ms: ms.iter().copied().reduce(f64::min),
        rtt_samples_ms: ms,
        probe,
        probe_error,
        handshake,
        handshake_age_s,
        handshake_detail,
    }
}

fn pct(v: f64) -> String {
    format!("{:.0}%", v * 100.0)
}

/// How many notable clients one node's digest carries.
///
/// The check prints every notable client. A digest is one JSON body per
/// request, so it carries this many and the true count in `notable_total`:
/// bounded, and a consumer can still see that the list was cut.
pub const NOTABLE_KEPT: usize = 32;

/// How many crawler sightings one node's digest carries, and the same rule as
/// [`NOTABLE_KEPT`]: `crawlers_total` carries the true count.
pub const CRAWLERS_KEPT: usize = 32;

/// How many forged-bot addresses, and how many single probes, one node's
/// digest carries. Both are lists of addresses from a node's own JSON, and
/// neither has a producer-side cap.
pub const FORGERS_KEPT: usize = 32;
pub const PROBE_NOISE_KEPT: usize = 32;

/// How many firing firewall blocks one node's digest carries. The check prints
/// five, so the digest carries the same five and `hit_total` for the rest.
pub const FIREWALL_HITS_KEPT: usize = 5;

/// How many probe and injection paths one notable client's digest carries. The
/// check prints eight and four, and the digest keeps those sizes.
pub const NOTABLE_PROBE_PATHS_KEPT: usize = 8;
pub const NOTABLE_INJECTION_PATHS_KEPT: usize = 4;

/// One node's traffic and security summary, from the traffic document.
///
/// This is the digest's copy of what the check prints in section D, "SECURITY
/// AND TRAFFIC", and section E, "CRAWLERS". The field names are the wire's
/// (`m6_core::monitoring::TrafficReport`), and every list that can grow with
/// traffic is cut to a named constant with its true count beside it, so one
/// request cannot make the digest unbounded.
///
/// It carries client addresses, user agents and the firewall's blocked
/// addresses. It carries no token, no key and no fingerprint. See the module
/// documentation of `/digest`'s access control in `main.rs`: the endpoint
/// answers on the monitor's unix socket, and these are the facts the node
/// already sent over the backbone to get here.
#[derive(Debug, Clone, Serialize)]
pub struct TrafficDigest {
    /// The window summarised, in minutes.
    pub window_minutes: u64,
    /// Events the window overwrote while still inside it. Non-zero means the
    /// totals below are short by that many requests.
    pub events_dropped: u64,
    pub total_requests: u64,
    /// Responses by status code, as the node counted them.
    pub status: std::collections::BTreeMap<u16, u64>,
    pub logging: LoggingDigest,
    /// The loudest clients, whatever they are. The node reports at most eight.
    pub heavy_hitters: Vec<HeavyHitterDigest>,
    /// Clients the node graded worth attention. At most [`NOTABLE_KEPT`].
    pub notable: Vec<NotableDigest>,
    /// How many notable clients the node reported, before the cut.
    pub notable_total: usize,
    /// Genuine crawler traffic. At most [`CRAWLERS_KEPT`].
    pub crawlers: Vec<CrawlerDigest>,
    /// How many crawler sightings the node reported, before the cut.
    pub crawlers_total: usize,
    /// Bot-shaped requests the node discarded as forged.
    pub forged_bot_requests: u64,
    /// The addresses that sent them, at most [`FORGERS_KEPT`].
    pub forgers: Vec<String>,
    /// How many forging addresses the node reported, before the cut.
    pub forgers_total: usize,
    /// Single refused probes, at most [`PROBE_NOISE_KEPT`].
    pub probe_noise: Vec<String>,
    /// How many single probes the node reported, before the cut.
    pub probe_noise_total: usize,
    /// The node's deliberate firewall blocks. `None` means no collector is
    /// installed there, which the check prints as "no data" rather than as
    /// "no blocks".
    pub firewall: Option<FirewallDigest>,
}

/// Whether a node's main log is still emitting, as figures and the state the
/// check prints.
///
/// `state` is `ok` while it emits, `quiet` when the last event is older than
/// [`m6_core::monitoring::LoggingHealth::QUIET_SECONDS`], and `never` when
/// nothing has been logged at all.
#[derive(Debug, Clone, Serialize)]
pub struct LoggingDigest {
    pub state: &'static str,
    pub events_total: u64,
    /// `None` means nothing has ever been emitted.
    pub seconds_since_last: Option<u64>,
}

/// One loud client, as section D's `top:` line prints it.
#[derive(Debug, Clone, Serialize)]
pub struct HeavyHitterDigest {
    pub ip: String,
    pub requests: u64,
    pub top_path: String,
    /// The wire calls this `user_agents`; the digest names the fact, because
    /// it is a count and not a sample of agents.
    pub distinct_user_agents: usize,
    /// Share of responses that were 4xx or 5xx, which is the figure the check
    /// prints as a percentage.
    pub error_ratio: f64,
}

/// One client the node graded as notable, with the evidence section D prints.
#[derive(Debug, Clone, Serialize)]
pub struct NotableDigest {
    pub ip: String,
    pub requests: u64,
    pub distinct_user_agents: usize,
    pub rotating_user_agents: bool,
    /// A sample, at most `m6_core::telemetry::USER_AGENTS_KEPT`.
    pub user_agents: Vec<String>,
    /// At most [`NOTABLE_PROBE_PATHS_KEPT`].
    pub probe_paths: Vec<String>,
    /// At most [`NOTABLE_INJECTION_PATHS_KEPT`].
    pub injection_paths: Vec<String>,
    pub first_seen: String,
    pub last_seen: String,
}

/// One genuine crawler sighting, as section E prints it.
#[derive(Debug, Clone, Serialize)]
pub struct CrawlerDigest {
    pub user_agent: String,
    pub requests: u64,
    /// At most the three the check prints, with the true count beside them.
    pub client_ips: Vec<String>,
    pub client_ips_total: usize,
    /// The paths it asked for, at most the eight the node reports.
    pub paths: Vec<String>,
    pub first_seen: String,
    pub last_seen: String,
}

/// One node's firewall state, as section D prints it.
#[derive(Debug, Clone, Serialize)]
pub struct FirewallDigest {
    /// Deliberate per-address blocks installed on the node.
    pub blocks: usize,
    /// Rules carrying a counter, of any kind.
    pub total_rules: usize,
    /// Blocks that have dropped at least one packet, at most
    /// [`FIREWALL_HITS_KEPT`].
    pub hit: Vec<FirewallHitDigest>,
    /// How many blocks have dropped something, before the cut.
    pub hit_total: usize,
}

/// One block that is still being hit.
#[derive(Debug, Clone, Serialize)]
pub struct FirewallHitDigest {
    pub address: String,
    pub packets: u64,
    pub bytes: u64,
}

fn traffic_digest(t: &m6_core::monitoring::TrafficReport) -> TrafficDigest {
    let logging_state = match t.logging.seconds_since_last {
        None => "never",
        Some(_) if t.logging.is_blind() => "quiet",
        Some(_) => "ok",
    };
    TrafficDigest {
        window_minutes: t.window_minutes,
        events_dropped: t.events_dropped,
        total_requests: t.total_requests,
        status: t.status.clone(),
        logging: LoggingDigest {
            state: logging_state,
            events_total: t.logging.events_total,
            seconds_since_last: t.logging.seconds_since_last,
        },
        heavy_hitters: t
            .heavy_hitters
            .iter()
            .map(|h| HeavyHitterDigest {
                ip: h.ip.clone(),
                requests: h.requests,
                top_path: h.top_path.clone(),
                distinct_user_agents: h.distinct_user_agents,
                error_ratio: h.error_ratio,
            })
            .collect(),
        notable: t
            .notable
            .iter()
            .take(NOTABLE_KEPT)
            .map(|c| NotableDigest {
                ip: c.ip.clone(),
                requests: c.requests,
                distinct_user_agents: c.distinct_user_agents,
                rotating_user_agents: c.rotating_user_agents,
                user_agents: c
                    .user_agents
                    .iter()
                    .take(m6_core::telemetry::USER_AGENTS_KEPT)
                    .cloned()
                    .collect(),
                probe_paths: c
                    .probe_paths
                    .iter()
                    .take(NOTABLE_PROBE_PATHS_KEPT)
                    .cloned()
                    .collect(),
                injection_paths: c
                    .injection_paths
                    .iter()
                    .take(NOTABLE_INJECTION_PATHS_KEPT)
                    .cloned()
                    .collect(),
                first_seen: c.first_seen.clone(),
                last_seen: c.last_seen.clone(),
            })
            .collect(),
        notable_total: t.notable.len(),
        crawlers: t
            .crawlers
            .iter()
            .take(CRAWLERS_KEPT)
            .map(|c| CrawlerDigest {
                user_agent: c.user_agent.clone(),
                requests: c.requests,
                client_ips: c.client_ips.iter().take(3).cloned().collect(),
                client_ips_total: c.client_ips.len(),
                paths: c.paths.clone(),
                first_seen: c.first_seen.clone(),
                last_seen: c.last_seen.clone(),
            })
            .collect(),
        crawlers_total: t.crawlers.len(),
        forged_bot_requests: t.forged_bot_requests,
        forgers: t.forgers.iter().take(FORGERS_KEPT).cloned().collect(),
        forgers_total: t.forgers.len(),
        probe_noise: t
            .probe_noise
            .iter()
            .take(PROBE_NOISE_KEPT)
            .cloned()
            .collect(),
        probe_noise_total: t.probe_noise.len(),
        firewall: t.firewall.as_ref().map(|fw| {
            let hit: Vec<&m6_core::firewall::Block> = fw.active().collect();
            FirewallDigest {
                blocks: fw.blocks.len(),
                total_rules: fw.total_rules,
                hit: hit
                    .iter()
                    .take(FIREWALL_HITS_KEPT)
                    .map(|b| FirewallHitDigest {
                        address: b.address.clone(),
                        packets: b.packets,
                        bytes: b.bytes,
                    })
                    .collect(),
                hit_total: hit.len(),
            }
        }),
    }
}

/// The fault text for a main log that has gone quiet, from the traffic
/// document, or `None` while it is emitting.
///
/// Section A of the check prints this text and the verdict counts it as a
/// finding, so both say the same thing.
pub(crate) fn quiet_log_text(l: &m6_core::monitoring::LoggingHealth) -> Option<String> {
    match l.seconds_since_last {
        None => Some("nothing has ever been logged".to_string()),
        Some(s) if l.is_blind() => Some(format!(
            "main log silent for {s}s ({} events since start)",
            l.events_total
        )),
        Some(_) => None,
    }
}

fn quiet_log_findings(node: &str, l: &m6_core::monitoring::LoggingHealth) -> Option<Finding> {
    quiet_log_text(l).map(|text| Finding {
        level: Level::Fault,
        node: node.to_string(),
        text,
    })
}

/// The fault sentence for one failing header check, in the wording both the
/// digest finding and the check's F section print.
///
/// Absent and wrong read differently: a missing header is usually a route that
/// lost its policy, a wrong one a policy that changed.
pub(crate) fn header_check_text(hc: &HeaderCheckResult) -> String {
    if let Some(e) = &hc.error {
        format!("{} could not be fetched: {e}", hc.path)
    } else {
        let got = hc
            .actual
            .clone()
            .unwrap_or_else(|| "<header absent>".to_string());
        format!(
            "{} {} is {:?}, expected {:?}",
            hc.path, hc.header, got, hc.expected
        )
    }
}

/// The fault finding for one failing header check, shared by the digest and the
/// check render so a wrong cache policy reaches the verdict in both.
///
/// The `text` names the path and the two values but not the node: `Finding.node`
/// carries that, and every verdict prints it as `- {node}: {text}`.
pub(crate) fn header_check_finding(node: &str, hc: &HeaderCheckResult) -> Finding {
    Finding {
        level: Level::Fault,
        node: node.to_string(),
        text: header_check_text(hc),
    }
}

/// Seconds of uptime as "Nd Nh Nm", the one wording the page and the check
/// share. Minutes only when there are whole minutes, so a node up 42 minutes
/// reads "42m" and never "0h".
pub(crate) fn fmt_uptime(secs: u64) -> String {
    let d = secs / 86_400;
    let h = (secs % 86_400) / 3_600;
    let m = (secs % 3_600) / 60;
    if d > 0 {
        format!("{d}d {h}h")
    } else if h > 0 {
        format!("{h}h {m}m")
    } else {
        format!("{m}m")
    }
}

/// Whether a token is a commit the owner's version scheme names: twelve
/// hexadecimal characters, or `unknown` when the build had no git.
fn is_commit(token: &str) -> bool {
    token == "unknown" || (token.len() == 12 && token.chars().all(|c| c.is_ascii_hexdigit()))
}

/// The release part of a full version string under the owner's scheme
/// `X.Y.Z[-hash][+]`: the version and its pre-release, with the commit and the
/// dirty `+` dropped.
///
/// The commit is the last `-`-separated token when it is twelve hexadecimal
/// characters or `unknown`, and the trailing `+` is the dirty marker. A string
/// with neither is returned whole, because there is no suffix to drop.
///
/// Version drift compares this. `1.16.0-rc.1-aaaaaaaaaaaa` and
/// `1.16.0-rc.1-bbbbbbbbbbbb` are one release built twice, which is build
/// drift and not version drift.
pub fn release(version: &str) -> String {
    let bare = version.strip_suffix('+').unwrap_or(version);
    match bare.rsplit_once('-') {
        Some((release, commit)) if is_commit(commit) => release.to_string(),
        _ => bare.to_string(),
    }
}

/// The commit and the dirty flag a full version string names, under the
/// owner's scheme `X.Y.Z[-hash][+]`.
///
/// [`m6_core::build_info`] writes the twelve-character commit after a dash and
/// appends a `+` when the tree had uncommitted changes, so
/// `1.16.0-abc123def456+` is a different build from `1.16.0-abc123def456`:
/// same source, different bytes. A dirty tree on main names no commit and
/// reads `X.Y.Z+`, which returns `("unknown", true)` so the dirty flag
/// survives. `None` when the string names neither a commit nor a dirty marker,
/// which reads as "cannot say" and counts as drift rather than agreement.
pub fn commit_and_dirty(version: &str) -> Option<(String, bool)> {
    let dirty = version.ends_with('+');
    let bare = version.strip_suffix('+').unwrap_or(version);
    match bare.rsplit_once('-') {
        Some((_, commit)) if is_commit(commit) => Some((commit.to_string(), dirty)),
        _ => dirty.then(|| ("unknown".to_string(), true)),
    }
}

/// The commit a node's binary was built from: the hash after the dash in its
/// version. `None` on a node whose version carries none, which counts as drift
/// rather than agreement for the same reason a missing version does.
pub fn commit(n: &NodeDigest) -> Option<String> {
    n.version
        .as_deref()
        .and_then(commit_and_dirty)
        .map(|(c, _)| c)
}

/// The `(commit, dirty)` pair a node's version names. `None` when it names no
/// commit, which counts as drift rather than agreement.
pub fn build_id(n: &NodeDigest) -> Option<(String, bool)> {
    n.version.as_deref().and_then(commit_and_dirty)
}

pub fn build(readings: &[NodeReading], t: &Thresholds, now: String) -> Digest {
    let mut findings = Vec::new();
    let mut nodes = Vec::new();
    // The handshake file is one fact about the monitor host, so a missing file
    // is one finding, not one per node.
    let mut handshake_file_problem: Option<String> = None;

    for r in readings {
        let mut d = NodeDigest {
            name: r.name.clone(),
            role: r.role.clone(),
            url: r.url.clone(),
            status: r.status().to_string(),
            reported_node: r.health.as_ref().map(|h| h.node.clone()),
            rtt_ms: r.rtt.map(|d| d.as_secs_f64() * 1000.0),
            version: None,
            binary: None,
            uptime_s: None,
            host_uptime_s: None,
            requests_total: None,
            hit_rate: None,
            hit_p50_ns: None,
            hit_p99_ns: None,
            hit_samples: None,
            backend_errors: None,
            pools: Vec::new(),
            load_one: None,
            cpus: None,
            memory_used: None,
            memory_total_bytes: None,
            disk_used: None,
            disk_total_bytes: None,
            thermal_max_c: None,
            cert_expires_in_seconds: None,
            cert_not_after_unix: None,
            cert_fingerprint: None,
            perf_error: r.perf_error.clone(),
            tunnel: r.tunnel.as_ref().map(tunnel_digest),
            traffic: r.traffic.as_ref().map(traffic_digest),
            traffic_error: r.traffic_error.clone(),
            cache: None,
        };

        // Before the unreachable `continue` below: a node whose HTTPS poll
        // fails still reports its tunnel, and that is when it matters most.
        if let Some(td) = &d.tunnel {
            let mut fault = |text: String| {
                findings.push(Finding {
                    level: Level::Fault,
                    node: r.name.clone(),
                    text,
                });
            };
            if matches!(td.probe, ProbeState::NoAnswer | ProbeState::Failed) {
                fault(format!(
                    "tunnel {} did not answer: {}",
                    td.address,
                    td.probe_error.as_deref().unwrap_or("no reason given")
                ));
            }
            match td.handshake {
                HandshakeState::Never => fault(
                    "tunnel peer has never completed a WireGuard handshake with this host"
                        .to_string(),
                ),
                HandshakeState::PeerAbsent => {
                    let key = r
                        .tunnel
                        .as_ref()
                        .and_then(|t| t.key_prefix.as_deref())
                        .unwrap_or("?");
                    fault(format!(
                        "public key {key}... is not a peer on this host's WireGuard interface"
                    ));
                }
                HandshakeState::Ok => {
                    if let Some(age) = td.handshake_age_s {
                        if age > t.tunnel_handshake_age_s {
                            fault(format!(
                                "last WireGuard handshake {age}s ago, over the {}s threshold",
                                t.tunnel_handshake_age_s
                            ));
                        }
                    }
                }
                HandshakeState::FileMissing if handshake_file_problem.is_none() => {
                    handshake_file_problem = Some(format!(
                        "WireGuard handshake file {} is missing, so no handshake age can be read: is its collector installed?",
                        td.handshake_detail.as_deref().unwrap_or("-")
                    ));
                }
                HandshakeState::FileError if handshake_file_problem.is_none() => {
                    handshake_file_problem = Some(format!(
                        "WireGuard handshake file unreadable: {}",
                        td.handshake_detail.as_deref().unwrap_or("-")
                    ));
                }
                HandshakeState::FileStale if handshake_file_problem.is_none() => {
                    let age = r.tunnel.as_ref().and_then(|t| t.file_age_s).unwrap_or(0);
                    handshake_file_problem = Some(format!(
                        "WireGuard handshakes file {} is {age}s old, over the {}s limit, so its collector has probably stopped and no handshake age is judged",
                        td.handshake_detail.as_deref().unwrap_or("-"),
                        t.tunnel_handshake_age_s
                    ));
                }
                HandshakeState::NoPublicKey => fault(
                    "tunnel has no public_key, so its WireGuard handshake cannot be checked: set public_key in this node's tunnel"
                        .to_string(),
                ),
                HandshakeState::NoHandshakesFile if handshake_file_problem.is_none() => {
                    handshake_file_problem = Some(
                        "tunnels are configured but wg_handshakes_file is not set, so no WireGuard handshake can be checked"
                            .to_string(),
                    );
                }
                HandshakeState::NoHandshakesFile
                | HandshakeState::FileStale
                | HandshakeState::FileMissing
                | HandshakeState::FileError => {}
            }
        }

        if !r.is_up() {
            let why = r.unreachable.as_deref().unwrap_or("no reason given");
            // Naming the address matters: "edge-b is unreachable" and "edge-b is
            // unreachable at 192.0.2.5" are different problems, and the second
            // one is the one where the fleet config is what is wrong.
            findings.push(Finding {
                level: Level::Fault,
                node: r.name.clone(),
                text: format!("unreachable at {}: {why}", r.url),
            });
            nodes.push(d);
            continue;
        }

        match r.status() {
            "ok" => {}
            "degraded" => findings.push(Finding {
                level: Level::Fault,
                node: r.name.clone(),
                text: format!("reports degraded: {DEGRADED_REASON}"),
            }),
            other => findings.push(Finding {
                level: Level::Fault,
                node: r.name.clone(),
                text: format!("reports health status {other}"),
            }),
        }

        if let Some(p) = &r.perf {
            // Empty rather than absent on a node older than the field, so each
            // part is reported as unknown instead of as an empty string. The
            // three are taken separately on purpose: a node can legitimately
            // know its release and not its commit, because the commit is
            // absent on a build made without git.
            let empty_to_none = |s: &String| {
                if s.is_empty() {
                    None
                } else {
                    Some(s.clone())
                }
            };
            d.version = empty_to_none(&p.build.version);
            d.binary = empty_to_none(&p.build.name);
            d.uptime_s = Some(p.uptime_s);
            // The soonest expiry in the chain. `min` over an empty list is
            // `None`, which is the answer for a node too old to report the
            // field and is left to say "cannot say" rather than collapsing to
            // a number.
            // The soonest expiry, but ONLY when the whole chain was readable.
            // `min` over what parsed would report an intermediate's multi-year
            // expiry as the node's figure while the leaf is unaccounted for,
            // and every threshold below would then pass. An incomplete chain
            // is "cannot say", which is the branch that warns.
            d.cert_expires_in_seconds = if p.tls_unreadable == 0 {
                p.tls.iter().map(|c| c.expires_in_seconds).min()
            } else {
                None
            };
            // The same certificate as the countdown above, by the same rule: the
            // soonest in the chain, and only when the whole chain was readable.
            // Both derived here from one reading so the fleet comparison and the
            // per-node threshold can never be talking about different
            // certificates.
            d.cert_not_after_unix = if p.tls_unreadable == 0 {
                p.tls.iter().map(|c| c.not_after_unix).min()
            } else {
                None
            };
            // The LEAF's identity, under the same guard as the two figures
            // above. The guard is not about the min this time: it keeps one
            // rule for the tuple the fleet comparison reads, where a node
            // either reports its certificate completely or says nothing. An
            // incomplete chain already warns per node, and a fingerprint
            // taken from it would let the comparison treat a node whose leaf
            // is unaccounted for as one that carries a certificate.
            d.cert_fingerprint = if p.tls_unreadable == 0 {
                p.tls
                    .iter()
                    .find(|c| c.depth == 0)
                    .and_then(|c| c.fingerprint)
            } else {
                None
            };
            d.requests_total = Some(p.metrics.requests_total);
            d.backend_errors = Some(p.metrics.backend_errors_total);
            let hits = p.metrics.cache_hits_total;
            let misses = p.metrics.cache_misses_total;
            if hits + misses > 0 {
                d.hit_rate = Some(hits as f64 / (hits + misses) as f64);
            }
            // Keyed off the SAMPLE COUNT, not off the percentile being non-zero.
            //
            // Both express "not measured" rather than "zero nanoseconds", and
            // this reading was correct even when it was reporting nothing: until
            // 2026-09-15 m6-http's `/perf` cleared the reservoir these come from
            // every ten seconds, so a node taking a couple of requests a minute
            // served `hit_samples: 0` almost every scrape and the whole fleet
            // digest carried `null` latency. The monitor was honest and the
            // endpoint was not. Fixed in m6-http's `stats.rs`.
            //
            // The count is the authoritative signal, so use it directly: a
            // percentile is absent exactly when nothing was sampled.
            let sampled = p.metrics.hit_samples > 0;
            d.hit_samples = Some(p.metrics.hit_samples);
            d.hit_p50_ns = sampled.then_some(p.metrics.hit_p50_ns);
            d.hit_p99_ns = sampled.then_some(p.metrics.hit_p99_ns);
            d.pools = p.pools.iter().map(|x| (x.name.clone(), x.total)).collect();

            if p.metrics.backend_errors_total > 0 {
                // NAME the backend. "3 backend errors since start" left the
                // operator to guess which service, and the guess that matters is
                // render-contact: a submission whose SMTP send fails returns 500
                // and is counted nowhere else, so an anonymous total is the
                // difference between seeing silent mail loss and not.
                //
                // Falls back to the bare total against a node older than 1.3.0,
                // whose metrics document carries no attribution, rather than
                // reporting nothing.
                let text = if p.metrics.backend_errors_by_name.is_empty() {
                    format!(
                        "{} backend errors since start (node too old to attribute them)",
                        p.metrics.backend_errors_total
                    )
                } else {
                    let mut by: Vec<(&String, &u64)> =
                        p.metrics.backend_errors_by_name.iter().collect();
                    // Worst first: the operator reads the first line.
                    by.sort_by(|a, b| b.1.cmp(a.1).then(a.0.cmp(b.0)));
                    let named = by
                        .iter()
                        .map(|(n, c)| format!("{n} {c}"))
                        .collect::<Vec<_>>()
                        .join(", ");
                    format!(
                        "{} backend errors since start: {named}",
                        p.metrics.backend_errors_total
                    )
                };
                findings.push(Finding {
                    level: Level::Warn,
                    node: r.name.clone(),
                    text,
                });
            }

            // ── the cache's own figures ────────────────────────────────────────
            //
            // Every value is unsigned, so `bytes` or `limit` being absent on an
            // old node cannot be told from zero on this arm, and the fields are
            // reported only when the node carries the object. Any eviction is a
            // fault and a full disk copy is a fault, because both mean the
            // cached path a visitor relies on has already missed. Fill is the
            // same `bytes / limit` fraction every view reads, derived once here.
            if let Some(c) = &p.cache {
                let fill = (c.limit > 0).then_some(c.bytes as f64 / c.limit as f64);
                d.cache = Some(CacheDigest {
                    bytes: c.bytes,
                    limit: c.limit,
                    entries: c.entries,
                    disk_bytes: c.disk_bytes,
                    evictions: c.evictions,
                    disk_full: c.disk_full,
                    expired: c.expired,
                    fill,
                });
                // The eviction fault comes before the fill fault, so a cache
                // that filled to the limit and evicted says both and the
                // reader sees the cause and the consequence in order.
                if c.evictions > 0 {
                    findings.push(Finding {
                        level: Level::Fault,
                        node: r.name.clone(),
                        text: format!(
                            "cache evicted {} entr{} since start",
                            c.evictions,
                            if c.evictions == 1 { "y" } else { "ies" }
                        ),
                    });
                }
                if c.disk_full > 0 {
                    findings.push(Finding {
                        level: Level::Fault,
                        node: r.name.clone(),
                        text: format!(
                            "cache disk copy skipped {} write{} for being full",
                            c.disk_full,
                            if c.disk_full == 1 { "" } else { "s" }
                        ),
                    });
                }
                if let Some(fill) = fill {
                    if fill >= t.cache_fill_fault {
                        findings.push(Finding {
                            level: Level::Fault,
                            node: r.name.clone(),
                            text: format!(
                                "cache {:.0}% full, at or over the {:.0}% fault threshold",
                                fill * 100.0,
                                t.cache_fill_fault * 100.0
                            ),
                        });
                    } else if fill >= t.cache_fill_warn {
                        findings.push(Finding {
                            level: Level::Warn,
                            node: r.name.clone(),
                            text: format!(
                                "cache {:.0}% full, at or over the {:.0}% warning threshold",
                                fill * 100.0,
                                t.cache_fill_warn * 100.0
                            ),
                        });
                    }
                }
            }

            let h = &p.host;
            d.cpus = Some(h.cpus);
            d.host_uptime_s = h.uptime_s;
            if let Some(l) = &h.load {
                d.load_one = Some(l.one);
                let per_cpu = l.one / h.cpus.max(1) as f64;
                if per_cpu >= t.load_per_cpu {
                    findings.push(Finding {
                        level: Level::Warn,
                        node: r.name.clone(),
                        text: format!(
                            "load {:.2} across {} cpu ({:.2} per cpu)",
                            l.one, h.cpus, per_cpu
                        ),
                    });
                }
            }
            if let Some(m) = &h.memory {
                d.memory_used = Some(m.used_fraction());
                d.memory_total_bytes = Some(m.total_bytes);
                if m.used_fraction() >= t.memory_used {
                    findings.push(Finding {
                        level: Level::Warn,
                        node: r.name.clone(),
                        text: format!("memory {} used", pct(m.used_fraction())),
                    });
                }
            }
            if let Some(disk) = &h.disk {
                d.disk_used = Some(disk.used_fraction());
                d.disk_total_bytes = Some(disk.total_bytes);
                if disk.used_fraction() >= t.disk_used {
                    findings.push(Finding {
                        level: Level::Warn,
                        node: r.name.clone(),
                        text: format!("disk {} used", pct(disk.used_fraction())),
                    });
                }
            }
            let hottest = h
                .thermal
                .iter()
                .max_by(|a, b| a.celsius.total_cmp(&b.celsius));
            if let Some(z) = hottest {
                d.thermal_max_c = Some(z.celsius);
                if z.celsius >= t.thermal_celsius {
                    findings.push(Finding {
                        level: Level::Warn,
                        node: r.name.clone(),
                        text: format!("{} at {:.1}C", z.name, z.celsius),
                    });
                }
            }

            // ── The served certificate ───────────────────────────────────────
            //
            // The failure this exists to catch is a silent one: renewal is done
            // by a client outside m6 on a timer, and a timer that fails keeps
            // firing and keeps failing. Nothing looks, so the first signal is
            // the node refusing connections on the day the certificate expires.
            //
            // Gated on the polled URL being TLS rather than on the node
            // reporting a certificate, so the two silences stay apart: a
            // plaintext node has nothing to report and must not warn, and a TLS
            // node that reports nothing is a node this check cannot see and
            // must warn. Reading an absence as healthy is the shape of mistake
            // the build-drift check above was written to stop making.
            // Either signal means a certificate is expected. Keying on the
            // polled URL alone silences the check on a node polled over a
            // plain-HTTP URL, such as a loopback or test address. A node
            // polled over its TLS listener reports its chain, and a reported
            // chain counts as expecting one. A monitor polls a node over its
            // TLS listener, because the internal h2c listener is for relaying
            // cache nodes and admits only the peers in `internal_peers`.
            let expects_tls = r
                .url
                .split_once("://")
                .is_some_and(|(scheme, _)| scheme.eq_ignore_ascii_case("https"))
                || !p.tls.is_empty()
                || p.tls_unreadable > 0;
            match (expects_tls, d.cert_expires_in_seconds) {
                (true, Some(secs)) if secs < 0 => {
                    findings.push(Finding {
                        level: Level::Fault,
                        node: r.name.clone(),
                        text: format!(
                            "certificate EXPIRED {} days ago and is still being served",
                            -secs / 86_400
                        ),
                    });
                }
                (true, Some(secs)) if secs / 86_400 < t.cert_expiry_days => {
                    findings.push(Finding {
                        level: Level::Warn,
                        node: r.name.clone(),
                        text: format!(
                            "certificate expires in {} days, under the {} day threshold",
                            secs / 86_400,
                            t.cert_expiry_days
                        ),
                    });
                }
                (true, None) => {
                    findings.push(Finding {
                        level: Level::Warn,
                        node: r.name.clone(),
                        // Two causes and the same consequence, so the text
                        // names the consequence: the node predates the field,
                        // or it loaded a certificate whose notAfter m6-http
                        // could not read and said so in its own log.
                        text: "node reports no certificate expiry, so a failed renewal \
                               cannot be seen from here"
                            .to_string(),
                    });
                }
                _ => {}
            }

            // A node whose own name disagrees with the fleet config is either
            // mislabelled here or is not the box we think we are polling.
            if let (Some(h), false) = (&d.reported_node, r.name.is_empty()) {
                if !h.is_empty() && !h.eq_ignore_ascii_case(&r.name) && h != &p.node {
                    findings.push(Finding {
                        level: Level::Warn,
                        node: r.name.clone(),
                        text: format!("node calls itself {h:?}"),
                    });
                }
            }
        } else if r.perf_error.is_some() {
            findings.push(Finding {
                level: Level::Warn,
                node: r.name.clone(),
                text: format!(
                    "metrics unavailable: {}. Health is known, everything else is not.",
                    r.perf_error.as_deref().unwrap_or("")
                ),
            });
        }

        if let Some(t) = &r.traffic {
            findings.extend(quiet_log_findings(&r.name, &t.logging));
        }

        for hc in &r.header_checks {
            if !hc.passed() {
                findings.push(header_check_finding(&r.name, hc));
            }
        }

        nodes.push(d);
    }

    // ── the fleet runs one release, or it does not ───────────────────────────
    //
    // A per-node version is only half the answer. The question an operator has is
    // "is this fleet uniform", and answering it per node means comparing one
    // line per node by eye and being right every time.
    //
    // Drift here is not cosmetic. It means requests are being served by different
    // code depending on which region answered, so a defect reproduces in one
    // region and not another, and a measurement means different things per node.
    // A fleet can run a distinct m6-http binary per node unnoticed for as long
    // as nobody looks, because until this nothing compared them.
    //
    // A node that cannot say counts as drift rather than as agreement: two nodes
    // agreeing while the third is silent is not a uniform fleet, it is an unknown
    // one, and reporting it as uniform is the failure mode this whole change
    // exists to remove.
    //
    // The commit is excluded from this comparison. Two nodes on one tag with
    // different commits are one release, and the check below reports the
    // difference.
    // uptime_s is set exactly when the metrics document was built, so it is
    // the marker for "this node answered" without needing a second flag that
    // could disagree with it.
    let reporting: Vec<&NodeDigest> = nodes.iter().filter(|n| n.uptime_s.is_some()).collect();
    if reporting.len() > 1 {
        let mut seen: Vec<String> = reporting
            .iter()
            .map(|n| release(n.version.as_deref().unwrap_or("unknown")))
            .collect();
        seen.sort_unstable();
        seen.dedup();
        if seen.len() > 1 {
            let detail = reporting
                .iter()
                .map(|n| format!("{} {}", n.name, n.version.as_deref().unwrap_or("unknown")))
                .collect::<Vec<_>>()
                .join(", ");
            findings.push(Finding {
                level: Level::Warn,
                node: "fleet".to_string(),
                text: format!(
                    "m6 version drift across the fleet: {detail}.                      Requests are served by different code depending on the region."
                ),
            });
        }

        // ── one version is not one binary ────────────────────────────────────
        //
        // Checked SEPARATELY from the version above, and reported separately,
        // because the two are different faults with different causes and the
        // combined message would name neither.
        //
        // Version drift means somebody deployed different releases. Build drift
        // means one release was BUILT TWICE and the fleet holds both: same
        // source, same tag, different commit, because Rust is not
        // byte-reproducible. That is not a hypothetical and it is not rare. It
        // happened on 2026-09-20 with two byte builds of one tag, it was
        // invisible to every reading an operator had, and it took `md5sum` on
        // four machines to find. The commit in the version string is what
        // makes this check possible without that file read.
        //
        // The dirty flag is part of the compared pair. A tree built with
        // uncommitted changes is a different binary from a clean build of the
        // same commit, so comparing the commit alone would call the two one
        // build and miss exactly the case an operator needs named.
        //
        // Reported only when the releases agree. When they do not, the version
        // finding above already says the fleet is not uniform and the commits
        // differing is a consequence of it, not a second fault.
        let versions_agree = seen.len() == 1;
        let mut builds: Vec<(String, bool)> = reporting
            .iter()
            .map(|n| build_id(n).unwrap_or_else(|| ("unknown".to_string(), false)))
            .collect();
        builds.sort_unstable();
        builds.dedup();
        if versions_agree && builds.len() > 1 {
            let detail = reporting
                .iter()
                .map(|n| {
                    // Twelve characters, which is the commit an operator
                    // reading their own notes is looking at. The full version
                    // string is in the JSON digest for anything that wants to
                    // compare exactly.
                    let (c, dirty) = build_id(n).unwrap_or_else(|| ("unknown".to_string(), false));
                    let short: String = c.chars().take(12).collect();
                    if dirty {
                        format!("{} {} (dirty)", n.name, short)
                    } else {
                        format!("{} {}", n.name, short)
                    }
                })
                .collect::<Vec<_>>()
                .join(", ");
            findings.push(Finding {
                level: Level::Warn,
                node: "fleet".to_string(),
                text: format!(
                    "build drift across the fleet, all reporting the same version: {detail}. \
                     One release built more than once, so the fleet is running different \
                     binaries from identical source. The commit in the version \
                     string is what shows this."
                ),
            });
        }

        // ── the fleet serves one certificate, or it does not ─────────────────
        //
        // A fleet where every node serves the same names from one certificate
        // has one renewal and one expiry. When a node is left behind by a
        // renewal it keeps serving the superseded certificate, which is well
        // formed, valid, trusted by every client, and expires sooner than the
        // one the operator installed. Nothing in a per-node reading can see
        // that: each node reports a certificate with time left on it, every
        // threshold passes, and the fleet is reported healthy right up to the
        // day the stale node starts refusing connections.
        //
        // So it is checked the same way version drift is: by comparing the
        // nodes to each other rather than each node to a limit. A renewal moves
        // `notAfter` forward, so a node that missed one disagrees here on the
        // day the renewal happened, which is the day there is time to fix it.
        //
        // Only nodes that reported a certificate are compared. A node silent
        // about its chain is already a finding of its own above, and counting
        // it again here would report one silence as two faults and name the
        // cause in neither.
        // All three or none, so there is no half-answer to describe. An
        // earlier version admitted a node on `cert_not_after_unix.is_some()`
        // and then matched on `cert_expires_in_seconds`, with an `unknown` arm
        // that could not be reached: the two are set together under one
        // `tls_unreadable == 0` guard. A reader had to prove that invariant to
        // know the arm was dead, so the tuple requires the certificate's
        // identity and both expiry figures, and the impossible case cannot be
        // written.
        //
        // ── IDENTITY IS THE FINGERPRINT, NOT THE EXPIRY ──────────────────────
        //
        // Grouping on `notAfter` was the first version, and issue #275 names
        // what it misses: two certificates can expire on the same day. A
        // renewal reissued twelve hours later, or two ACME clients that ran on
        // one schedule, differ in the DER and agree in the expiry, so the
        // expiry comparison called them one certificate while a client
        // validating against them receives two. The fingerprint separates
        // them, and it is the same value the metrics document carries, so the
        // fleet comparison reads one fact rather than deriving a second.
        struct Certified<'a> {
            name: &'a str,
            fingerprint: Fingerprint,
            not_after_unix: i64,
            expires_in_seconds: i64,
        }
        let certified: Vec<Certified<'_>> = reporting
            .iter()
            .filter_map(|n| {
                Some(Certified {
                    name: n.name.as_str(),
                    fingerprint: n.cert_fingerprint?,
                    not_after_unix: n.cert_not_after_unix?,
                    expires_in_seconds: n.cert_expires_in_seconds?,
                })
            })
            .collect();
        // ── PARTIAL agreement is the signal when nothing was declared ────────
        //
        // The first version of this warned whenever the certified nodes did not
        // all agree, which is wrong for any fleet that does not share one
        // certificate. m6 is a generic web engine: `fleet.rs` records that "an
        // origin and a cache node do not always agree", and the user guide
        // documents per-node `certbot certonly`. A fleet whose nodes each run
        // their own ACME client renews them hours or days apart by
        // construction, so that version warned on every poll, forever, and a
        // permanent warning in an hourly check is the same as no warning.
        //
        // The distinguishing shape is "some of them AGREE and one does not".
        // Nodes with one fingerprint are serving one certificate, which is a
        // fact about the fleet, and a node outside that group has been left
        // behind by the renewal the others got.
        //
        //   every node distinct          per-node certificates. Silent
        //   all nodes equal              one certificate, in step. Silent
        //   two or more equal, one not   one certificate, one node behind. WARN
        //
        // What this cannot see is a TWO-node fleet sharing one certificate
        // where one node lags: two distinct fingerprints, no group of two, so
        // it stays silent. It also cannot see a node that reissued into the
        // same expiry as the others, because the expiry is no longer the
        // group. `[monitor] one_certificate` answers both: the deployment
        // states that the fleet is meant to carry one certificate, and any
        // difference is then a fault rather than a question.
        let mut by_fingerprint: std::collections::BTreeMap<Fingerprint, Vec<&Certified<'_>>> =
            std::collections::BTreeMap::new();
        for c in &certified {
            by_fingerprint.entry(c.fingerprint).or_default().push(c);
        }
        let largest = by_fingerprint.values().map(Vec::len).max().unwrap_or(0);

        // ── Which of them is the certificate that was installed ──────────────
        //
        // The NEWEST is the right one, not the commonest. When an origin renews
        // and two cache nodes are not told, the majority is the STALE pair and
        // the single renewed node is the one that is right. Naming the renewed
        // node as the problem would send an operator to fix the only node that
        // did not need fixing.
        //
        // A renewal moves `notAfter` forward and nothing moves it back, so the
        // group with the latest expiry holds the certificate that was
        // installed. Group size breaks an expiry tie and the fingerprint
        // breaks that tie, so the answer cannot depend on map order.
        let newest_of = |group: &Vec<&Certified<'_>>| {
            group
                .iter()
                .map(|c| c.not_after_unix)
                .max()
                .unwrap_or(i64::MIN)
        };
        let installed = by_fingerprint
            .iter()
            .max_by_key(|(fp, group)| (newest_of(group), group.len(), **fp));
        let installed_fingerprint = installed.map(|(fp, _)| *fp);
        let installed_not_after = installed.map(|(_, group)| newest_of(group));

        // Days, because that is the unit an operator decides in, AND
        // `notAfter` and the fingerprint, because days alone cannot show the
        // disagreement this finding reports. Two certificates issued twelve
        // hours apart have the same number of whole days left, and two issued
        // together have the same expiry and a different DER, which is the
        // case issue #275 was filed for.
        let describe = |c: &Certified<'_>| {
            format!(
                "{} {}d (notAfter {}, fingerprint {})",
                c.name,
                c.expires_in_seconds / 86_400,
                c.not_after_unix,
                c.fingerprint.short()
            )
        };

        if let (Some(fingerprint), Some(expires_at)) = (installed_fingerprint, installed_not_after)
        {
            if by_fingerprint.len() > 1 {
                let differing: Vec<String> = certified
                    .iter()
                    .filter(|c| c.fingerprint != fingerprint)
                    .map(describe)
                    .collect();
                if t.one_certificate {
                    findings.push(Finding {
                        level: Level::Fault,
                        node: "fleet".to_string(),
                        text: format!(
                            "{} node(s) do not carry the certificate the fleet is declared to \
                             share ([monitor] one_certificate): {}. The certificate the \
                             declaration expects is {fingerprint} and expires at {expires_at}. \
                             Two certificates can expire on the same day and differ, so this \
                             compares identities and not expiries. Remove the key from \
                             [monitor] if this fleet runs one certificate per node.",
                            differing.len(),
                            differing.join(", ")
                        ),
                    });
                } else if largest > 1 {
                    findings.push(Finding {
                        level: Level::Warn,
                        node: "fleet".to_string(),
                        text: format!(
                            "{} node(s) are behind the newest certificate on the fleet, which \
                             expires at {expires_at}: {}. A node left behind by a renewal \
                             serves a valid certificate that a client still trusts, and no \
                             per-node threshold can see that it is not the one the fleet \
                             installed. The fingerprint and not the expiry is what separates \
                             them, so two certificates that expire on one day are still two \
                             certificates.",
                            differing.len(),
                            differing.join(", ")
                        ),
                    });
                }
            }
        }

        // A node that reports an expiry but no fingerprint cannot be checked
        // against the declaration, and silence would read as agreement. It is
        // the state of a node older than the fingerprint field, or of a chain
        // that did not fully parse, and both are "cannot say" rather than
        // "the same as the others".
        if t.one_certificate {
            let unverifiable: Vec<&str> = reporting
                .iter()
                .filter(|n| n.cert_not_after_unix.is_some() && n.cert_fingerprint.is_none())
                .map(|n| n.name.as_str())
                .collect();
            if !unverifiable.is_empty() {
                findings.push(Finding {
                    level: Level::Warn,
                    node: "fleet".to_string(),
                    text: format!(
                        "{} node(s) report a certificate expiry but no fingerprint, so \
                         [monitor] one_certificate cannot check them: {}. A node older than \
                         the fingerprint field, or one whose chain did not fully parse, is not \
                         evidence that the fleet serves one certificate.",
                        unverifiable.len(),
                        unverifiable.join(", ")
                    ),
                });
            }
        }
    }

    if let Some(text) = handshake_file_problem {
        findings.push(Finding {
            level: Level::Fault,
            node: "monitor".into(),
            text,
        });
    }

    findings.sort_by_key(|f| std::cmp::Reverse(f.level));
    let level = findings.iter().map(|f| f.level).max().unwrap_or(Level::Ok);
    Digest {
        generated_at: now,
        nodes,
        findings,
        level,
        thresholds: t.clone(),
        handshake_file_age_s: readings
            .iter()
            .filter_map(|r| r.tunnel.as_ref()?.file_age_s)
            .next(),
        history: None,
        process_groups: process_groups(readings),
        startup: crate::startup::StartupDigest::default(),
        events: Vec::new(),
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use m6_core::monitoring::{CacheMetrics, HealthReport, PerfReport, PoolHealth};
    use m6_core::platform::host::{Disk, HostSnapshot, LoadAverage, Memory, MemorySource};
    use m6_core::telemetry::StatsSnapshot;

    pub(crate) fn perf(host: HostSnapshot, pools: Vec<PoolHealth>) -> PerfReport {
        PerfReport {
            process_index: None,
            logging: None,
            node: "origin".into(),
            build: m6_core::monitoring::BuildId {
                name: "m6-http".into(),
                version: "1.4.0-0123456789ab".into(),
            },
            uptime_s: 100,
            pools,
            url_backends: vec![],
            tls: vec![],
            tls_unreadable: 0,
            metrics: StatsSnapshot::default(),
            host,
            cache: None,
        }
    }

    /// A reading from a node polled over TLS, reporting a chain whose soonest
    /// certificate has `days` left. `days` may be negative, for a certificate
    /// that has already expired and is still being served.
    ///
    /// The URL is what decides whether a certificate is expected, so this is
    /// the only helper here that uses an `https://` one. Every other test in
    /// this module polls `http://x` and therefore never reaches the check.
    /// The instant the generated chains are measured against.
    ///
    /// A fixed base so `not_after_unix` and `expires_in_seconds` in a generated
    /// chain describe the same certificate. They used to be independent, with
    /// `not_after_unix` left at 0 on every entry, and a fleet comparison over
    /// absolute expiries then sees one value whatever the nodes are serving.
    const CHAIN_BASE_UNIX: i64 = 1_789_000_000;

    fn tls_reading(name: &str, days: Option<i64>) -> NodeReading {
        // The default identity is derived from the expiry, so two nodes that
        // report the same days are reporting the same DER, which is what a
        // fleet serving one certificate does. A test that needs two
        // certificates with one expiry overrides it.
        let identity = days.map(|d| Fingerprint::of(format!("certificate/{d}").as_bytes()));
        tls_reading_with(name, days, identity)
    }

    /// A reading whose leaf fingerprint is given rather than derived.
    ///
    /// `Some(days)` with `None` is a node that reports an expiry and no
    /// fingerprint, which is what a node older than the field sends.
    fn tls_reading_with(
        name: &str,
        days: Option<i64>,
        identity: Option<Fingerprint>,
    ) -> NodeReading {
        let mut p = perf(plain_host(), vec![]);
        p.tls = days
            .map(|d| {
                let expires_in_seconds = d * 86_400;
                vec![
                    // Leaf, and an intermediate with far longer left: the
                    // reported number must be the soonest, not the first.
                    m6_core::tls::TlsCertificate {
                        depth: 0,
                        not_after_unix: CHAIN_BASE_UNIX + expires_in_seconds,
                        expires_in_seconds,
                        fingerprint: identity,
                    },
                    m6_core::tls::TlsCertificate {
                        depth: 1,
                        not_after_unix: CHAIN_BASE_UNIX + expires_in_seconds + 10_000 * 86_400,
                        expires_in_seconds: expires_in_seconds + 10_000 * 86_400,
                        fingerprint: None,
                    },
                ]
            })
            .unwrap_or_default();
        let mut r = reading(name, "ok", Some(p));
        r.url = "https://x".into();
        r
    }

    fn reading(name: &str, status: &str, perf: Option<PerfReport>) -> NodeReading {
        NodeReading {
            name: name.into(),
            role: "origin".into(),
            url: "http://origin.example.com".into(),
            health: Some(HealthReport {
                process_index: None,
                status: status.into(),
                node: "origin".into(),
            }),
            health_status: Some(if status == "degraded" { 503 } else { 200 }),
            perf,
            perf_error: None,
            traffic: None,
            traffic_error: None,
            header_checks: Vec::new(),
            rtt: Some(std::time::Duration::from_millis(3)),
            unreachable: None,
            tunnel: None,
        }
    }

    /// A node polled as processes is added up, and the one that is down is
    /// named. Break: the sum counts one process, or the group hides the
    /// missing index.
    #[test]
    fn process_readings_add_up_to_their_node_and_name_the_one_that_is_down() {
        let mut a = perf(m6_core::platform::host::HostSnapshot::default(), vec![]);
        a.metrics.requests_total = 10;
        a.metrics.cache_hits_total = 6;
        a.metrics.cache_misses_total = 4;
        let mut b = a.clone();
        b.metrics.requests_total = 5;
        b.metrics.cache_hits_total = 5;
        b.metrics.cache_misses_total = 0;
        let mut down = reading("edge/2", "unreachable", None);
        down.unreachable = Some("refused".into());
        let readings = vec![
            reading("edge/0", "ok", Some(a)),
            reading("edge/1", "ok", Some(b)),
            down,
            reading("origin", "ok", None),
        ];
        let groups = process_groups(&readings);
        assert_eq!(
            groups,
            [ProcessGroup {
                node: "edge".into(),
                processes: 3,
                up: 2,
                down: vec!["edge/2".into()],
                reporting: 2,
                requests_total: 15,
                cache_hits_total: 11,
                cache_misses_total: 4,
            }]
        );
    }

    /// A fleet with no processes has no groups, and the JSON has no such key,
    /// so a node polled as one address reads as it always did.
    #[test]
    fn a_fleet_without_processes_has_no_group_in_the_digest() {
        let d = build(
            &[reading("origin", "ok", None), reading("edge-a", "ok", None)],
            &Thresholds::default(),
            now(),
        );
        assert!(d.process_groups.is_empty());
        let json = serde_json::to_string(&d).unwrap();
        assert!(!json.contains("process_groups"), "{json}");
    }

    /// A reading whose metrics document carries the cache object.
    fn cache_reading(name: &str, c: CacheMetrics) -> NodeReading {
        let mut p = perf(plain_host(), vec![]);
        p.cache = Some(c);
        reading(name, "ok", Some(p))
    }

    fn cache(bytes: u64, limit: u64) -> CacheMetrics {
        CacheMetrics {
            bytes,
            limit,
            entries: 0,
            disk_bytes: 0,
            evictions: 0,
            disk_full: 0,
            expired: 0,
        }
    }

    /// Any eviction is a fault: the cache exists so a visitor hits, and an
    /// evicted entry is a visitor that already missed.
    #[test]
    fn any_cache_eviction_is_a_fault() {
        let d = build(
            &[cache_reading(
                "edge-a",
                CacheMetrics {
                    evictions: 3,
                    ..cache(0, 0)
                },
            )],
            &Thresholds::default(),
            now(),
        );
        let faults: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.level == Level::Fault && f.text.contains("evicted"))
            .collect();
        assert_eq!(faults.len(), 1, "{:?}", d.findings);
        assert!(
            faults[0].text.contains("3 entries since start"),
            "{:?}",
            faults[0].text
        );
    }

    /// A full disk copy is a fault: a restarted cache with an incomplete disk
    /// copy misses.
    #[test]
    fn a_full_disk_copy_is_a_fault() {
        let d = build(
            &[cache_reading(
                "edge-a",
                CacheMetrics {
                    disk_full: 2,
                    ..cache(0, 0)
                },
            )],
            &Thresholds::default(),
            now(),
        );
        let faults: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.level == Level::Fault && f.text.contains("disk copy skipped"))
            .collect();
        assert_eq!(faults.len(), 1, "{:?}", d.findings);
    }

    /// Fill at or over the fault threshold is a fault, and fill at or over the
    /// warning threshold but under the fault one is a warning. Both read the
    /// same derived fraction, so they can never disagree about the number.
    #[test]
    fn cache_fill_warns_at_the_warning_threshold_and_faults_at_the_fault_one() {
        let warn = build(
            &[cache_reading("edge-a", cache(800, 1000))],
            &Thresholds::default(),
            now(),
        );
        let warns: Vec<_> = warn
            .findings
            .iter()
            .filter(|f| f.level == Level::Warn && f.text.contains("cache"))
            .collect();
        assert_eq!(warns.len(), 1, "{:?}", warn.findings);
        assert!(warns[0].text.contains("80% full"), "{:?}", warns[0].text);

        let fault = build(
            &[cache_reading("edge-a", cache(900, 1000))],
            &Thresholds::default(),
            now(),
        );
        let faults: Vec<_> = fault
            .findings
            .iter()
            .filter(|f| f.level == Level::Fault && f.text.contains("cache"))
            .collect();
        assert_eq!(faults.len(), 1, "{:?}", fault.findings);
        assert!(faults[0].text.contains("90% full"), "{:?}", faults[0].text);

        let quiet = build(
            &[cache_reading("edge-a", cache(500, 1000))],
            &Thresholds::default(),
            now(),
        );
        assert!(
            !quiet.findings.iter().any(|f| f.text.contains("cache")),
            "{:?}",
            quiet.findings
        );
    }

    /// The digest carries the cache object and the one derived fill fraction,
    /// and a node without the object reports none rather than a zero.
    #[test]
    fn the_digest_carries_the_cache_figures_and_derives_fill_once() {
        let d = build(
            &[
                cache_reading(
                    "edge-a",
                    CacheMetrics {
                        bytes: 50,
                        limit: 100,
                        entries: 7,
                        disk_bytes: 20,
                        evictions: 0,
                        disk_full: 0,
                        expired: 1,
                    },
                ),
                reading("origin", "ok", None),
            ],
            &Thresholds::default(),
            now(),
        );
        let c = d.nodes[0].cache.as_ref().expect("edge-a reports its cache");
        assert_eq!(c.bytes, 50);
        assert_eq!(c.limit, 100);
        assert_eq!(c.entries, 7);
        assert_eq!(c.disk_bytes, 20);
        assert_eq!(c.expired, 1);
        assert_eq!(c.fill, Some(0.5));
        assert!(d.nodes[1].cache.is_none());
    }

    fn now() -> String {
        "2026-09-11T07:00:00Z".to_string()
    }

    /// A host snapshot with nothing interesting in it, for tests about other things.
    fn plain_host() -> HostSnapshot {
        HostSnapshot {
            cpus: 1,
            uptime_s: Some(1000),
            ..Default::default()
        }
    }

    fn perf_at(version: &str) -> PerfReport {
        let mut p = perf(plain_host(), vec![]);
        p.build.version = version.into();
        p
    }

    /// One release tag, with a commit of the caller's choosing. This is the
    /// shape the 2026-09-20 drift had: `1.10.0-aaaaaaaaaaaa` and
    /// `1.10.0-bbbbbbbbbbbb` are one release tag built twice.
    fn perf_built(full: &str) -> PerfReport {
        let mut p = perf(plain_host(), vec![]);
        p.build.version = full.into();
        p
    }

    /// The release and the `(commit, dirty)` pair split the owner's version
    /// scheme `X.Y.Z[-hash][+]`: the commit is the last dash-separated
    /// twelve-hex token, and a trailing `+` is the dirty marker.
    #[test]
    fn the_release_and_commit_split_the_owners_version_scheme() {
        assert_eq!(release("1.16.0"), "1.16.0");
        assert_eq!(release("1.16.0-rc.1"), "1.16.0-rc.1");
        assert_eq!(release("1.16.0-abc123def456"), "1.16.0");
        assert_eq!(release("1.16.0-rc.1-abc123def456"), "1.16.0-rc.1");
        assert_eq!(release("1.16.0-abc123def456+"), "1.16.0");
        assert_eq!(release("1.16.0+"), "1.16.0");
        assert_eq!(release("1.16.0-unknown"), "1.16.0");
        assert_eq!(commit_and_dirty("1.16.0"), None);
        assert_eq!(
            commit_and_dirty("1.16.0-abc123def456"),
            Some(("abc123def456".to_string(), false))
        );
        assert_eq!(
            commit_and_dirty("1.16.0-abc123def456+"),
            Some(("abc123def456".to_string(), true))
        );
        assert_eq!(
            commit_and_dirty("1.16.0+"),
            Some(("unknown".to_string(), true))
        );
    }

    /// Two nodes on different releases is a warning, and it names both.
    ///
    /// A fleet can run a distinct m6-http binary per node for as long as
    /// nobody looks, because until this nothing compared them.
    #[test]
    fn version_drift_across_the_fleet_is_reported() {
        let d = build(
            &[
                reading("origin", "ok", Some(perf_at("1.4.0"))),
                reading("edge-a", "ok", Some(perf_at("1.3.0"))),
            ],
            &Thresholds::default(),
            now(),
        );
        let drift: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.text.contains("version drift"))
            .collect();
        assert_eq!(drift.len(), 1, "{:?}", d.findings);
        assert_eq!(drift[0].level, Level::Warn);
        assert!(drift[0].text.contains("origin 1.4.0"), "{}", drift[0].text);
        assert!(drift[0].text.contains("edge-a 1.3.0"), "{}", drift[0].text);
    }

    /// **The case this whole change exists for.** Same release tag on every
    /// node, different commit, which is what a fleet looks like when one
    /// release has been built twice. Rust is not byte-reproducible, so this is
    /// the ordinary consequence of rebuilding rather than promoting.
    ///
    /// Two hosts can run `1.10.0-aaaaaaaaaaaa` and `1.10.0-bbbbbbbbbbbb` while
    /// every reading an operator has says the fleet agrees on `1.10.0`. The
    /// commit in the version string is what tells them apart.
    ///
    /// Verified red before being trusted, per the standing rule: on the code
    /// that compared whole version strings and had no commit split, the two
    /// strings differed and this reported version drift instead of build drift.
    #[test]
    fn one_version_across_two_builds_is_reported_as_build_drift() {
        let d = build(
            &[
                reading("origin", "ok", Some(perf_built("1.10.0-aaaaaaaaaaaa"))),
                reading("edge-a", "ok", Some(perf_built("1.10.0-bbbbbbbbbbbb"))),
            ],
            &Thresholds::default(),
            now(),
        );

        assert!(
            !d.findings.iter().any(|f| f.text.contains("version drift")),
            "the release tags agree, so the VERSION finding must stay quiet: {:?}",
            d.findings
        );

        let drift: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.text.contains("build drift"))
            .collect();
        assert_eq!(drift.len(), 1, "{:?}", d.findings);
        assert_eq!(drift[0].level, Level::Warn);
        assert!(
            drift[0].text.contains("origin aaaaaaaaaaaa"),
            "{}",
            drift[0].text
        );
        assert!(
            drift[0].text.contains("edge-a bbbbbbbbbbbb"),
            "{}",
            drift[0].text
        );
    }

    /// A dirty build is a build of its own: one release, one commit, and a
    /// tree that had uncommitted changes, so the two binaries can differ. The
    /// comparison uses the `(commit, dirty)` pair, so this is build drift and
    /// the release tags agree.
    #[test]
    fn a_dirty_build_beside_a_clean_one_is_build_drift_not_version_drift() {
        let d = build(
            &[
                reading("origin", "ok", Some(perf_built("1.10.0-aaaaaaaaaaaa"))),
                reading("edge-a", "ok", Some(perf_built("1.10.0-aaaaaaaaaaaa+"))),
            ],
            &Thresholds::default(),
            now(),
        );

        assert!(
            !d.findings.iter().any(|f| f.text.contains("version drift")),
            "the release tags agree, so the VERSION finding must stay quiet: {:?}",
            d.findings
        );

        let drift: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.text.contains("build drift"))
            .collect();
        assert_eq!(drift.len(), 1, "{:?}", d.findings);
        assert_eq!(drift[0].level, Level::Warn);
        assert!(
            drift[0].text.contains("origin aaaaaaaaaaaa"),
            "{}",
            drift[0].text
        );
        assert!(
            drift[0].text.contains("edge-a aaaaaaaaaaaa (dirty)"),
            "{}",
            drift[0].text
        );
    }

    /// A node that reports no commit counts as drift, not as agreement.
    /// Two nodes agreeing while a third is silent is an unknown fleet, not a
    /// uniform one, and the version check already takes this position.
    #[test]
    fn a_node_that_cannot_say_its_build_is_drift_not_agreement() {
        let d = build(
            &[
                reading("origin", "ok", Some(perf_built("1.10.0-aaaaaaaaaaaa"))),
                // No commit: a node older than the field, or a release build.
                reading("edge-a", "ok", Some(perf_built("1.10.0"))),
            ],
            &Thresholds::default(),
            now(),
        );
        assert!(
            d.findings.iter().any(|f| f.text.contains("build drift")),
            "a silent node must not be read as agreement: {:?}",
            d.findings
        );
    }

    /// Version drift is reported ONCE, not twice. Different releases have
    /// different commits by construction, so reporting build drift beside it
    /// would name a consequence as a second fault and tell an operator to look
    /// in two places for one problem.
    #[test]
    fn version_drift_does_not_also_report_build_drift() {
        let d = build(
            &[
                reading("origin", "ok", Some(perf_built("1.10.0-aaaaaaaaaaaa"))),
                reading("edge-a", "ok", Some(perf_built("1.9.0-bbbbbbbbbbbb"))),
            ],
            &Thresholds::default(),
            now(),
        );
        assert_eq!(
            d.findings
                .iter()
                .filter(|f| f.text.contains("version drift"))
                .count(),
            1,
            "{:?}",
            d.findings
        );
        assert!(
            !d.findings.iter().any(|f| f.text.contains("build drift")),
            "the commits differ because the releases do; that is one fault: {:?}",
            d.findings
        );
    }

    /// A uniform fleet says nothing, which is the whole point of the check being
    /// quiet when there is nothing to say.
    #[test]
    fn a_uniform_fleet_reports_no_drift() {
        let d = build(
            &[
                reading("origin", "ok", Some(perf_at("1.4.0"))),
                reading("edge-a", "ok", Some(perf_at("1.4.0"))),
            ],
            &Thresholds::default(),
            now(),
        );
        assert!(
            !d.findings.iter().any(|f| f.text.contains("version drift")),
            "{:?}",
            d.findings
        );
    }

    /// A node that cannot say its version counts as drift, not as agreement.
    ///
    /// This is the case the change exists for: reporting "uniform" because the
    /// silent node was skipped is worse than reporting nothing, because it is a
    /// claim rather than a gap.
    #[test]
    fn a_node_that_cannot_report_its_version_is_not_agreement() {
        let d = build(
            &[
                reading("origin", "ok", Some(perf_at("1.4.0"))),
                // Empty version: a node older than the field.
                reading("edge-a", "ok", Some(perf_at(""))),
            ],
            &Thresholds::default(),
            now(),
        );
        let drift: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.text.contains("version drift"))
            .collect();
        assert_eq!(drift.len(), 1, "{:?}", d.findings);
        assert!(
            drift[0].text.contains("edge-a unknown"),
            "{}",
            drift[0].text
        );
    }

    /// One node cannot drift from itself. A single-node fleet on an unknown
    /// version is not a drift finding, it is simply a fleet of one.
    #[test]
    fn a_single_node_never_drifts() {
        let d = build(
            &[reading("origin", "ok", Some(perf_at("")))],
            &Thresholds::default(),
            now(),
        );
        assert!(
            !d.findings.iter().any(|f| f.text.contains("version drift")),
            "{:?}",
            d.findings
        );
    }

    #[test]
    fn a_healthy_fleet_has_no_findings() {
        let host = HostSnapshot {
            cpus: 2,
            load: Some(LoadAverage {
                one: 0.13,
                five: 0.1,
                fifteen: 0.09,
                running: 1,
                total: 231,
            }),
            memory: Some(Memory {
                total_bytes: 1_000_000,
                available_bytes: 700_000,
                source: MemorySource::Host,
            }),
            disk: Some(Disk {
                total_bytes: 1000,
                available_bytes: 600,
            }),
            thermal: vec![],
            uptime_s: Some(694_521),
            ..Default::default()
        };
        let d = build(
            &[reading("origin", "ok", Some(perf(host, vec![])))],
            &Thresholds::default(),
            now(),
        );
        assert_eq!(d.level, Level::Ok);
        assert!(d.findings.is_empty(), "{:?}", d.findings);
        assert_eq!(d.nodes[0].cpus, Some(2));
        assert!((d.nodes[0].disk_used.unwrap() - 0.4).abs() < 1e-9);
    }

    /// Load is a queue length. 3.0 on a 4 core box is fine and on a 1 core box
    /// is not, so the threshold has to be per CPU or it is meaningless.
    #[test]
    fn load_is_judged_per_cpu() {
        let mk = |cpus: usize| HostSnapshot {
            cpus,
            load: Some(LoadAverage {
                one: 3.0,
                five: 3.0,
                fifteen: 3.0,
                running: 3,
                total: 100,
            }),
            ..Default::default()
        };
        let t = Thresholds::default();
        let quiet = build(&[reading("a", "ok", Some(perf(mk(4), vec![])))], &t, now());
        assert!(
            quiet.findings.is_empty(),
            "3.0 across 4 cpu is not a warning"
        );
        let busy = build(&[reading("b", "ok", Some(perf(mk(1), vec![])))], &t, now());
        assert_eq!(busy.level, Level::Warn);
        assert!(busy.findings[0].text.contains("per cpu"));
    }

    /// Backend errors name the backend, worst first.
    ///
    /// The message content IS the feature. "3 backend errors since start" was
    /// already reported; what it could not say is WHICH service, and the service
    /// that matters is the one that sends mail. A contact submission whose SMTP
    /// send fails returns 500 and is counted nowhere else, so an anonymous total is
    /// the difference between seeing silent mail loss and not.
    #[test]
    fn backend_errors_name_the_backend_worst_first() {
        let mut p = perf(HostSnapshot::default(), vec![]);
        p.metrics.backend_errors_total = 7;
        p.metrics.backend_errors_by_name = [
            ("m6-html".to_string(), 2u64),
            ("render-contact".to_string(), 5u64),
        ]
        .into_iter()
        .collect();
        let d = build(
            &[reading("origin", "ok", Some(p))],
            &Thresholds::default(),
            now(),
        );
        let f = d
            .findings
            .iter()
            .find(|f| f.text.contains("backend errors"))
            .expect("a backend-error finding");
        assert!(f.text.contains("render-contact 5"), "{}", f.text);
        assert!(f.text.contains("m6-html 2"), "{}", f.text);
        // Worst first, because the operator reads the first name.
        let (a, b) = (
            f.text.find("render-contact").unwrap(),
            f.text.find("m6-html").unwrap(),
        );
        assert!(a < b, "worst backend must come first: {}", f.text);
    }

    /// An older node sends no attribution. Say so rather than reporting nothing,
    /// and rather than implying the errors did not happen.
    #[test]
    fn an_unattributed_total_still_reports_and_says_why() {
        let mut p = perf(HostSnapshot::default(), vec![]);
        p.metrics.backend_errors_total = 3;
        p.metrics.backend_errors_by_name.clear();
        let d = build(
            &[reading("origin", "ok", Some(p))],
            &Thresholds::default(),
            now(),
        );
        let f = d
            .findings
            .iter()
            .find(|f| f.text.contains("backend errors"))
            .expect("a backend-error finding");
        assert!(f.text.contains('3'), "{}", f.text);
        assert!(f.text.contains("too old"), "{}", f.text);
    }

    /// A failing header check is a digest fault, so the page, the JSON digest
    /// and the history all carry the same verdict as the text check.
    #[test]
    fn a_failing_header_check_is_a_digest_fault() {
        let mut r = reading("origin", "ok", Some(perf(plain_host(), vec![])));
        r.header_checks.push(HeaderCheckResult {
            path: "/capabilities".into(),
            header: "cache-control".into(),
            expected: "public, max-age=60".into(),
            actual: Some("no-store".into()),
            status: Some(200),
            error: None,
        });
        let d = build(&[r], &Thresholds::default(), now());
        assert_eq!(d.level, Level::Fault, "{:?}", d.findings);
        let f = d
            .findings
            .iter()
            .find(|f| f.node == "origin")
            .expect("a header-check finding");
        assert!(f.text.contains("expected"), "{}", f.text);
    }

    /// A passing header check adds no finding, so a declared and satisfied
    /// assertion stays silent.
    #[test]
    fn a_passing_header_check_adds_no_finding() {
        let mut r = reading("origin", "ok", Some(perf(plain_host(), vec![])));
        r.header_checks.push(HeaderCheckResult {
            path: "/capabilities".into(),
            header: "cache-control".into(),
            expected: "public, max-age=60".into(),
            actual: Some("public, max-age=60".into()),
            status: Some(200),
            error: None,
        });
        let d = build(&[r], &Thresholds::default(), now());
        assert_eq!(d.level, Level::Ok, "{:?}", d.findings);
        assert!(d.findings.is_empty(), "{:?}", d.findings);
    }

    /// One wording for both views: whole days and hours, then minutes only when
    /// they are the largest remaining unit.
    #[test]
    fn uptime_formatting_uses_days_hours_and_minutes() {
        assert_eq!(fmt_uptime(0), "0m");
        assert_eq!(fmt_uptime(42 * 60), "42m");
        assert_eq!(fmt_uptime(2 * 3_600 + 60), "2h 1m");
        assert_eq!(fmt_uptime(86_400 + 3_600), "1d 1h");
    }

    /// A node that did not answer must not be reported as healthy, and must
    /// not be quietly missing from the report either.
    #[test]
    fn an_unreachable_node_is_a_fault_and_still_appears() {
        let mut r = reading("edge-b", "ok", None);
        r.unreachable = Some("connection refused".into());
        let d = build(&[r], &Thresholds::default(), now());
        assert_eq!(d.level, Level::Fault);
        assert_eq!(d.nodes.len(), 1);
        assert_eq!(d.nodes[0].status, "unreachable");
    }

    /// A node we can reach but cannot read a metrics document for is a
    /// warning, not a silent blank: "no numbers" and "good numbers" must not
    /// look alike.
    #[test]
    fn a_node_without_a_metrics_document_says_so() {
        let mut r = reading("edge-a", "ok", None);
        r.perf_error = Some("no metrics line in the journal for this node".into());
        let d = build(&[r], &Thresholds::default(), now());
        assert_eq!(d.level, Level::Warn);
        assert!(d.findings[0].text.contains("no metrics line"));
        assert!(d.nodes[0].hit_rate.is_none());
    }

    /// Zero nanoseconds is not a latency, it is an empty window.
    #[test]
    fn an_empty_latency_window_is_absent_not_zero() {
        let d = build(
            &[reading(
                "origin",
                "ok",
                Some(perf(HostSnapshot::default(), vec![])),
            )],
            &Thresholds::default(),
            now(),
        );
        assert_eq!(d.nodes[0].hit_p50_ns, None);
        assert_eq!(d.nodes[0].hit_rate, None);
    }

    // ── The served certificate, issue #176 ───────────────────────────────────

    /// A certificate with plenty of time left is reported and judged healthy.
    /// The number is the soonest in the chain, which is the leaf here and is
    /// deliberately not the first thing a naive read would return.
    #[test]
    fn a_healthy_certificate_is_reported_and_raises_nothing() {
        let d = build(
            &[tls_reading("origin", Some(60))],
            &Thresholds::default(),
            now(),
        );
        assert_eq!(d.nodes[0].cert_expires_in_seconds, Some(60 * 86_400));
        assert_eq!(d.level, Level::Ok);
        assert!(d.findings.is_empty(), "{:?}", d.findings);
    }

    /// Under the threshold is a warning, and the text says how long is left
    /// rather than only that something is wrong.
    #[test]
    fn a_certificate_under_the_threshold_warns() {
        let d = build(
            &[tls_reading("origin", Some(9))],
            &Thresholds::default(),
            now(),
        );
        assert_eq!(d.level, Level::Warn);
        assert!(
            d.findings[0].text.contains("expires in 9 days"),
            "{:?}",
            d.findings[0].text
        );
    }

    /// The boundary, stated so a later edit cannot move it by accident. The
    /// default threshold is 21 days, so 21 is fine and 20 warns.
    #[test]
    fn the_threshold_is_a_floor_not_a_ceiling() {
        let t = Thresholds::default();
        assert!(build(&[tls_reading("origin", Some(21))], &t, now())
            .findings
            .is_empty());
        assert!(!build(&[tls_reading("origin", Some(20))], &t, now())
            .findings
            .is_empty());
    }

    /// An expired certificate is a fault rather than a warning: the node is
    /// refusing connections, so this is not a thing to look at next week.
    #[test]
    fn an_expired_certificate_is_a_fault() {
        let d = build(
            &[tls_reading("origin", Some(-3))],
            &Thresholds::default(),
            now(),
        );
        assert_eq!(d.level, Level::Fault);
        assert!(
            d.findings[0].text.contains("EXPIRED 3 days ago"),
            "{:?}",
            d.findings[0].text
        );
        assert_eq!(d.nodes[0].cert_expires_in_seconds, Some(-3 * 86_400));
    }

    /// The case this check exists for, and the one easiest to get wrong. A TLS
    /// node that reports no certificate is a node whose renewal cannot be
    /// watched from here, and reading that absence as healthy is the whole
    /// failure mode. It warns, and the per-node line shows "-" rather than a
    /// number nobody measured.
    #[test]
    fn a_tls_node_reporting_no_certificate_warns() {
        let d = build(
            &[tls_reading("origin", None)],
            &Thresholds::default(),
            now(),
        );
        assert_eq!(d.level, Level::Warn);
        assert!(
            d.findings[0].text.contains("no certificate expiry"),
            "{:?}",
            d.findings[0].text
        );
        assert_eq!(d.nodes[0].cert_expires_in_seconds, None);
    }

    /// AN INCOMPLETE CHAIN IS "CANNOT SAY", NOT THE MINIMUM OF WHAT PARSED.
    ///
    /// The case the review found: m6-http cannot read the leaf's notAfter, so
    /// it reports only the intermediate, which is years out. Taking `min` of
    /// what arrived returns that long number, both threshold arms fall
    /// through, and the digest says ALL CLEAR while nothing in the fleet knows
    /// when the served leaf expires. That is absence read as health, which is
    /// the exact failure this check exists to prevent.
    #[test]
    fn a_chain_with_an_unreadable_member_cannot_say_rather_than_passing() {
        let mut p = perf(plain_host(), vec![]);
        p.tls = vec![m6_core::tls::TlsCertificate {
            depth: 1,
            not_after_unix: 0,
            expires_in_seconds: 900 * 86_400,
            fingerprint: None,
        }];
        p.tls_unreadable = 1;
        let mut r = reading("origin", "ok", Some(p));
        r.url = "https://origin.example.com".into();

        let d = build(&[r], &Thresholds::default(), now());
        assert_eq!(
            d.nodes[0].cert_expires_in_seconds, None,
            "a 900-day intermediate must not stand in for an unreadable leaf"
        );
        assert_eq!(d.level, Level::Warn);
        assert!(
            d.findings[0].text.contains("no certificate expiry"),
            "{:?}",
            d.findings[0].text
        );
    }

    /// A node polled over the backbone in plaintext still serves TLS publicly,
    /// and `fleet.rs` actively recommends pointing the poll URL at the
    /// backbone. Gating on the URL scheme alone silenced the check on exactly
    /// that node, so a reported chain counts as expecting one.
    #[test]
    fn a_plaintext_polled_node_that_reports_a_chain_is_still_checked() {
        let mut p = perf(plain_host(), vec![]);
        p.tls = vec![m6_core::tls::TlsCertificate {
            depth: 0,
            not_after_unix: 0,
            expires_in_seconds: 3 * 86_400,
            fingerprint: None,
        }];
        let r = reading("origin", "ok", Some(p)); // url is http://origin.example.com
        let d = build(&[r], &Thresholds::default(), now());
        assert_eq!(
            d.level,
            Level::Warn,
            "3 days left must warn even over a plaintext poll"
        );
        assert!(
            d.findings[0].text.contains("expires in 3 days"),
            "{:?}",
            d.findings[0].text
        );
    }

    /// And the other silence, which must stay silent. A node polled over
    /// plaintext has no certificate to report, so the absence is an answer and
    /// not a gap.
    #[test]
    fn a_plaintext_node_is_not_warned_about() {
        let d = build(
            &[reading("origin", "ok", Some(perf(plain_host(), vec![])))],
            &Thresholds::default(),
            now(),
        );
        assert_eq!(d.nodes[0].cert_expires_in_seconds, None);
        assert!(d.findings.is_empty(), "{:?}", d.findings);
    }

    // ── the fleet serves one certificate, or it does not ─────────────────────

    /// **The case this check exists for.** One node renews, the others keep the
    /// certificate they had. Every node reports time left, every per-node
    /// threshold passes, and before this nothing compared them.
    ///
    /// Verified red before being trusted: with the comparison removed the
    /// digest reports no finding at all and `level` is `Ok`, because 60 and 30
    /// days are both over the 21-day threshold.
    #[test]
    fn a_node_left_behind_by_a_renewal_is_reported_as_fleet_certificate_drift() {
        let d = build(
            &[
                tls_reading("origin", Some(89)),
                tls_reading("edge-a", Some(30)),
                tls_reading("edge-b", Some(30)),
            ],
            &Thresholds::default(),
            now(),
        );
        let drift: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.text.contains("are behind the newest"))
            .collect();
        assert_eq!(drift.len(), 1, "{:?}", d.findings);
        assert_eq!(drift[0].level, Level::Warn);
        assert_eq!(drift[0].node, "fleet");
        assert!(
            drift[0].text.contains("2 node(s) are behind"),
            "two of the three are behind the newest certificate: {}",
            drift[0].text
        );
        for expect in ["edge-a 30d", "edge-b 30d"] {
            assert!(
                drift[0].text.contains(expect),
                "the finding must name each node that is behind, missing {expect}: {}",
                drift[0].text
            );
        }
        assert!(
            !drift[0].text.contains("origin"),
            "origin holds the NEWEST certificate and is the one node that needs \
             nothing done to it. Naming it would send an operator to fix the only \
             node that was right: {}",
            drift[0].text
        );
    }

    /// A FLEET THAT DOES NOT SHARE A CERTIFICATE IS NEVER WARNED ABOUT.
    ///
    /// The reason this check keys on partial agreement rather than on
    /// disagreement. m6 is a generic web engine: `fleet.rs` records that an
    /// origin and a cache node do not always agree, and the user guide
    /// documents per-node `certbot certonly`. A fleet whose nodes each run
    /// their own ACME client renews them days apart by construction, and an
    /// earlier version of this check warned about that on every poll, forever.
    /// A permanent warning in an hourly check is the same as no warning.
    ///
    /// Every node distinct means per-node certificates, so there is no
    /// majority to be behind and nothing to report.
    #[test]
    fn a_fleet_running_per_node_certificates_is_not_warned_about() {
        let d = build(
            &[
                tls_reading("origin", Some(83)),
                tls_reading("edge-a", Some(61)),
                tls_reading("edge-b", Some(47)),
            ],
            &Thresholds::default(),
            now(),
        );
        assert!(
            !d.findings
                .iter()
                .any(|f| f.text.contains("are behind the newest")),
            "three nodes on three certificates is three ACME clients, not drift: {:?}",
            d.findings
        );
        assert_eq!(d.level, Level::Ok, "{:?}", d.findings);
    }

    /// Two nodes cannot be told apart, and that is stated rather than hidden.
    ///
    /// With two certified nodes on different certificates there is no group of
    /// two to form a majority, so this cannot distinguish one node lagging from
    /// a two-node fleet running its own certificates. It stays silent. That is
    /// the cost of deriving the expectation from the data instead of being told
    /// it, and it fails quiet rather than crying wolf on every poll.
    #[test]
    fn a_two_node_fleet_cannot_tell_a_lag_from_per_node_certificates() {
        let d = build(
            &[
                tls_reading("origin", Some(89)),
                tls_reading("edge-a", Some(30)),
            ],
            &Thresholds::default(),
            now(),
        );
        assert!(
            !d.findings
                .iter()
                .any(|f| f.text.contains("are behind the newest")),
            "a two-node fleet has no majority, so this must stay silent: {:?}",
            d.findings
        );
    }

    /// **Issue #275, first half.** Two nodes can serve two certificates that
    /// expire on the same day, and the expiry alone cannot tell them apart.
    /// Grouping on the leaf's fingerprint can, in the same partial-agreement
    /// shape a renewal leaves behind.
    #[test]
    fn two_certificates_with_one_expiry_are_told_apart() {
        let d = build(
            &[
                tls_reading("origin", Some(60)),
                tls_reading("edge-a", Some(60)),
                tls_reading_with(
                    "edge-b",
                    Some(60),
                    Some(Fingerprint::of(b"a different certificate, one expiry")),
                ),
            ],
            &Thresholds::default(),
            now(),
        );
        let drift: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.text.contains("are behind the newest"))
            .collect();
        assert_eq!(
            drift.len(),
            1,
            "one expiry is not one certificate: {:?}",
            d.findings
        );
        assert_eq!(drift[0].level, Level::Warn);
        assert!(drift[0].text.contains("edge-b"), "{}", drift[0].text);
        assert!(
            drift[0].text.contains("fingerprint"),
            "the finding has to show the identity that differs, not only the day: {}",
            drift[0].text
        );
        assert!(
            !drift[0].text.contains("origin"),
            "the two nodes that agree need nothing done to them: {}",
            drift[0].text
        );
    }

    /// **Issue #275, second half.** The inference above cannot read a two-node
    /// fleet. A deployment that declares the certificate is shared can, and
    /// then a difference is a fault.
    #[test]
    fn a_declared_shared_certificate_makes_a_two_node_difference_a_fault() {
        let readings = [
            tls_reading("origin", Some(89)),
            tls_reading_with(
                "edge-a",
                Some(30),
                Some(Fingerprint::of(b"a different certificate")),
            ),
        ];
        let quiet = build(&readings, &Thresholds::default(), now());
        assert!(
            !quiet
                .findings
                .iter()
                .any(|f| f.text.contains("certificate")),
            "without the declaration the inference stays silent: {:?}",
            quiet.findings
        );
        let declared = Thresholds {
            one_certificate: true,
            ..Thresholds::default()
        };
        let d = build(&readings, &declared, now());
        assert_eq!(d.level, Level::Fault, "{:?}", d.findings);
        let fault: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.text.contains("declared to share"))
            .collect();
        assert_eq!(fault.len(), 1, "{:?}", d.findings);
        assert_eq!(fault[0].node, "fleet");
        assert!(fault[0].text.contains("edge-a"), "{}", fault[0].text);
        assert!(
            !fault[0].text.contains("origin"),
            "the newer certificate is the one the declaration expects: {}",
            fault[0].text
        );
    }

    /// The same declaration with two certificates that meet issue #275's
    /// shape: one expiry, two identities. The group of two is the certificate
    /// the declaration expects and the odd node is named at a fault.
    #[test]
    fn a_declared_shared_certificate_tells_two_identities_with_one_expiry_apart() {
        let declared = Thresholds {
            one_certificate: true,
            ..Thresholds::default()
        };
        let d = build(
            &[
                tls_reading("origin", Some(60)),
                tls_reading("edge-a", Some(60)),
                tls_reading_with(
                    "edge-b",
                    Some(60),
                    Some(Fingerprint::of(b"a different certificate, one expiry")),
                ),
            ],
            &declared,
            now(),
        );
        assert_eq!(d.level, Level::Fault, "{:?}", d.findings);
        let fault: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.text.contains("declared to share"))
            .collect();
        assert_eq!(fault.len(), 1, "{:?}", d.findings);
        assert!(fault[0].text.contains("edge-b"), "{}", fault[0].text);
    }

    /// A declaration that every node honours says nothing, which is the quiet
    /// half of the signal: an operator who sets the key does not get a finding
    /// for a correct fleet.
    #[test]
    fn a_declared_shared_certificate_is_quiet_when_all_agree() {
        let declared = Thresholds {
            one_certificate: true,
            ..Thresholds::default()
        };
        let d = build(
            &[
                tls_reading("origin", Some(60)),
                tls_reading("edge-a", Some(60)),
                tls_reading("edge-b", Some(60)),
            ],
            &declared,
            now(),
        );
        assert!(d.findings.is_empty(), "{:?}", d.findings);
        assert_eq!(d.level, Level::Ok, "{:?}", d.findings);
    }

    /// A node that reports an expiry and no fingerprint cannot be checked
    /// against the declaration. Reading that silence as agreement would make
    /// the key say the fleet is uniform when one node never answered the
    /// question.
    #[test]
    fn a_declared_shared_certificate_warns_when_a_node_cannot_say_its_fingerprint() {
        let declared = Thresholds {
            one_certificate: true,
            ..Thresholds::default()
        };
        let d = build(
            &[
                tls_reading("origin", Some(60)),
                tls_reading("edge-a", Some(60)),
                tls_reading_with("edge-b", Some(60), None),
            ],
            &declared,
            now(),
        );
        assert_eq!(d.level, Level::Warn, "{:?}", d.findings);
        let gap: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.text.contains("no fingerprint"))
            .collect();
        assert_eq!(gap.len(), 1, "{:?}", d.findings);
        assert!(gap[0].text.contains("edge-b"), "{}", gap[0].text);
    }

    /// A fleet that renewed everywhere says nothing. The countdowns are
    /// measured per poll and can differ by seconds for one certificate, which
    /// is why the comparison is over `notAfter` and not over the countdown.
    #[test]
    fn a_fleet_serving_one_certificate_reports_no_drift() {
        let d = build(
            &[
                tls_reading("origin", Some(60)),
                tls_reading("edge-a", Some(60)),
                tls_reading("edge-b", Some(60)),
            ],
            &Thresholds::default(),
            now(),
        );
        assert!(
            !d.findings
                .iter()
                .any(|f| f.text.contains("are behind the newest")),
            "{:?}",
            d.findings
        );
        assert_eq!(d.level, Level::Ok, "{:?}", d.findings);
    }

    /// One node is not a fleet, and a fleet of one cannot disagree with itself.
    #[test]
    fn a_single_node_never_drifts_on_its_certificate() {
        let d = build(
            &[tls_reading("origin", Some(60))],
            &Thresholds::default(),
            now(),
        );
        assert!(
            !d.findings
                .iter()
                .any(|f| f.text.contains("are behind the newest")),
            "{:?}",
            d.findings
        );
    }

    /// A node silent about its chain is one finding, not two.
    ///
    /// It already warns per node that its renewal cannot be watched. Counting
    /// the silence as drift as well would report one cause as two faults and
    /// name it in neither, so only nodes that reported a certificate are
    /// compared.
    #[test]
    fn a_node_reporting_no_certificate_is_not_also_counted_as_drift() {
        let d = build(
            &[
                tls_reading("origin", Some(60)),
                tls_reading("edge-a", Some(60)),
                tls_reading("edge-b", None),
            ],
            &Thresholds::default(),
            now(),
        );
        assert!(
            !d.findings
                .iter()
                .any(|f| f.text.contains("are behind the newest")),
            "the two nodes that can say agree, so the only finding is the silent one: {:?}",
            d.findings
        );
        let silent: Vec<_> = d
            .findings
            .iter()
            .filter(|f| f.text.contains("no certificate expiry"))
            .collect();
        assert_eq!(silent.len(), 1, "{:?}", d.findings);
        assert_eq!(silent[0].node, "edge-b");
    }

    /// An expired certificate on one node is both faults at once: the node is
    /// serving something expired, and the fleet has stopped agreeing. Both are
    /// reported, because fixing the first does not tell an operator the second
    /// was ever true.
    #[test]
    fn an_expired_certificate_on_one_node_is_a_fault_and_also_drift() {
        // Three nodes, not two: with two the fleet comparison cannot tell one
        // node lagging from a fleet running per-node certificates, and stays
        // silent by design. `a_two_node_fleet_cannot_tell_a_lag_from_per_node_certificates`
        // covers that.
        let d = build(
            &[
                tls_reading("origin", Some(89)),
                tls_reading("edge-a", Some(89)),
                tls_reading("edge-b", Some(-2)),
            ],
            &Thresholds::default(),
            now(),
        );
        assert_eq!(d.level, Level::Fault, "{:?}", d.findings);
        assert!(
            d.findings
                .iter()
                .any(|f| f.text.contains("EXPIRED") && f.node == "edge-b"),
            "{:?}",
            d.findings
        );
        assert!(
            d.findings
                .iter()
                .any(|f| f.text.contains("are behind the newest")),
            "{:?}",
            d.findings
        );
    }

    // ── tunnels ──────────────────────────────────────────────────────────────

    use crate::tunnel::{Handshake, Probe, ProbeResult, TunnelReading};

    fn tunnel(outcome: Probe, handshake: Handshake) -> TunnelReading {
        let ms = |n| std::time::Duration::from_micros(n);
        TunnelReading {
            address: "192.0.2.2:443".into(),
            key_prefix: Some("AAAAAAAA".into()),
            probe: ProbeResult {
                samples: match outcome {
                    Probe::Connected | Probe::Refused => vec![ms(600), ms(400), ms(500)],
                    _ => vec![],
                },
                outcome,
            },
            handshake,
            file_age_s: Some(7),
        }
    }

    fn with_tunnel(name: &str, t: TunnelReading) -> NodeReading {
        let mut r = reading(name, "ok", None);
        r.tunnel = Some(t);
        r
    }

    fn tunnel_findings(d: &Digest) -> Vec<&Finding> {
        d.findings
            .iter()
            .filter(|f| {
                f.text.contains("tunnel") || f.text.contains("WireGuard") || f.text.contains("peer")
            })
            .collect()
    }

    #[test]
    fn a_healthy_tunnel_raises_nothing_and_reports_rtt_and_age() {
        let r = with_tunnel(
            "edge-a",
            tunnel(Probe::Connected, Handshake::At { age_s: 42 }),
        );
        let d = build(&[r], &Thresholds::default(), now());
        assert!(tunnel_findings(&d).is_empty(), "{:?}", d.findings);
        let t = d.nodes[0].tunnel.as_ref().unwrap();
        assert!((t.rtt_ms.unwrap() - 0.4).abs() < 1e-9);
        assert_eq!(t.rtt_samples_ms.len(), 3);
        assert_eq!(t.handshake_age_s, Some(42));
    }

    #[test]
    fn a_tunnel_that_never_handshook_is_a_fault() {
        let r = with_tunnel("edge-a", tunnel(Probe::Connected, Handshake::Never));
        let d = build(&[r], &Thresholds::default(), now());
        let f = tunnel_findings(&d);
        assert_eq!(f.len(), 1, "{:?}", d.findings);
        assert_eq!(f[0].level, Level::Fault);
        assert!(f[0].text.contains("never completed"));
    }

    #[test]
    fn a_stale_handshake_faults_above_the_threshold() {
        let at = |age_s| {
            let r = with_tunnel("edge-a", tunnel(Probe::Connected, Handshake::At { age_s }));
            build(&[r], &Thresholds::default(), now())
        };
        let over = at(601);
        let f = tunnel_findings(&over);
        assert_eq!(f.len(), 1, "{:?}", over.findings);
        assert_eq!(f[0].level, Level::Fault);
        assert!(f[0].text.contains("601s ago, over the 600s threshold"));
        assert!(tunnel_findings(&at(600)).is_empty());
    }

    #[test]
    fn the_staleness_threshold_comes_from_the_thresholds_value() {
        let r = with_tunnel(
            "edge-a",
            tunnel(Probe::Connected, Handshake::At { age_s: 100 }),
        );
        let t = Thresholds {
            tunnel_handshake_age_s: 90,
            ..Default::default()
        };
        let d = build(&[r], &t, now());
        assert_eq!(tunnel_findings(&d).len(), 1, "{:?}", d.findings);
    }

    #[test]
    fn a_peer_missing_from_the_interface_is_a_fault() {
        let r = with_tunnel("edge-a", tunnel(Probe::Connected, Handshake::PeerAbsent));
        let d = build(&[r], &Thresholds::default(), now());
        let f = tunnel_findings(&d);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].level, Level::Fault);
        assert!(f[0].text.contains("AAAAAAAA... is not a peer"));
    }

    #[test]
    fn an_unanswered_tunnel_probe_is_a_fault() {
        let r = with_tunnel(
            "edge-a",
            tunnel(
                Probe::NoAnswer("no answer in 500ms".into()),
                Handshake::At { age_s: 5 },
            ),
        );
        let d = build(&[r], &Thresholds::default(), now());
        let f = tunnel_findings(&d);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].level, Level::Fault);
        assert!(f[0].text.contains("did not answer"));
        assert!(d.nodes[0].tunnel.as_ref().unwrap().rtt_ms.is_none());
    }

    #[test]
    fn a_refusal_is_a_round_trip_and_raises_nothing() {
        let r = with_tunnel("edge-a", tunnel(Probe::Refused, Handshake::At { age_s: 5 }));
        let d = build(&[r], &Thresholds::default(), now());
        assert!(tunnel_findings(&d).is_empty(), "{:?}", d.findings);
        assert_eq!(
            d.nodes[0].tunnel.as_ref().unwrap().probe,
            ProbeState::Refused
        );
    }

    /// The guard on the unreachable `continue`: a node whose HTTPS poll failed
    /// still reports its tunnel.
    #[test]
    fn an_unreachable_node_still_reports_its_tunnel() {
        let mut r = with_tunnel("edge-a", tunnel(Probe::Connected, Handshake::Never));
        r.unreachable = Some("connection refused".into());
        let d = build(&[r], &Thresholds::default(), now());
        assert!(d.nodes[0].tunnel.is_some());
        assert!(d
            .findings
            .iter()
            .any(|f| f.text.contains("never completed")));
        assert!(d.findings.iter().any(|f| f.text.contains("unreachable")));
    }

    #[test]
    fn a_missing_handshake_file_is_one_fault_not_one_per_node() {
        let missing = || tunnel(Probe::Connected, Handshake::FileMissing("/x/wg".into()));
        let rs = [
            with_tunnel("origin", missing()),
            with_tunnel("edge-a", missing()),
            with_tunnel("edge-b", missing()),
        ];
        let d = build(&rs, &Thresholds::default(), now());
        let f = tunnel_findings(&d);
        assert_eq!(f.len(), 1, "{:?}", d.findings);
        assert_eq!(f[0].node, "monitor");
        assert_eq!(f[0].level, Level::Fault);
        assert!(f[0].text.contains("/x/wg is missing"));
    }

    #[test]
    fn an_unreadable_handshake_file_is_one_fault_on_the_monitor() {
        let r = with_tunnel(
            "edge-a",
            tunnel(Probe::Connected, Handshake::FileError("/x: line 2".into())),
        );
        let d = build(&[r], &Thresholds::default(), now());
        let f = tunnel_findings(&d);
        assert_eq!(f.len(), 1);
        assert_eq!(f[0].node, "monitor");
        assert_eq!(f[0].level, Level::Fault);
        assert!(f[0].text.contains("unreadable"));
    }

    #[test]
    fn a_stale_handshake_file_is_one_fault_naming_the_file_and_judges_no_node() {
        let stale = || {
            let mut t = tunnel(
                Probe::Connected,
                Handshake::FileStale {
                    path: "/x/wg".into(),
                    age_s: 900,
                },
            );
            t.file_age_s = Some(900);
            t
        };
        let rs = [
            with_tunnel("origin", stale()),
            with_tunnel("edge-a", stale()),
        ];
        let d = build(&rs, &Thresholds::default(), now());
        let f = tunnel_findings(&d);
        assert_eq!(f.len(), 1, "{:?}", d.findings);
        assert_eq!(f[0].node, "monitor");
        assert_eq!(f[0].level, Level::Fault);
        assert!(f[0].text.contains("/x/wg"), "{}", f[0].text);
        assert!(f[0].text.contains("900s old"), "{}", f[0].text);
        assert!(f[0].text.contains("collector has probably stopped"));
        for n in &d.nodes {
            let t = n.tunnel.as_ref().unwrap();
            assert_eq!(t.handshake, HandshakeState::FileStale);
            assert_eq!(t.handshake_age_s, None);
            assert!(
                t.handshake_text().contains("unknown"),
                "{}",
                t.handshake_text()
            );
        }
        assert_eq!(d.handshake_file_age_s, Some(900));
    }

    #[test]
    fn a_node_with_no_tunnel_configured_raises_nothing() {
        let d = build(
            &[reading("edge-a", "ok", None)],
            &Thresholds::default(),
            now(),
        );
        assert!(d.nodes[0].tunnel.is_none());
        assert!(tunnel_findings(&d).is_empty());
    }

    #[test]
    fn a_tunnel_with_no_public_key_is_a_fault_naming_the_setting() {
        let r = with_tunnel("edge-a", tunnel(Probe::Connected, Handshake::NoPublicKey));
        let d = build(&[r], &Thresholds::default(), now());
        let f = tunnel_findings(&d);
        assert_eq!(f.len(), 1, "{:?}", d.findings);
        assert_eq!(f[0].node, "edge-a");
        assert_eq!(f[0].level, Level::Fault);
        assert!(f[0].text.contains("public_key"), "{}", f[0].text);
        assert_eq!(d.level, Level::Fault);
    }

    #[test]
    fn tunnels_with_no_handshakes_file_are_one_fault_on_the_monitor() {
        let none = || tunnel(Probe::Connected, Handshake::NoHandshakesFile);
        let rs = [with_tunnel("origin", none()), with_tunnel("edge-a", none())];
        let d = build(&rs, &Thresholds::default(), now());
        let f = tunnel_findings(&d);
        assert_eq!(f.len(), 1, "{:?}", d.findings);
        assert_eq!(f[0].node, "monitor");
        assert_eq!(f[0].level, Level::Fault);
        assert!(f[0].text.contains("wg_handshakes_file"), "{}", f[0].text);
    }

    #[test]
    fn the_json_digest_carries_tunnel_rtt_and_handshake_age() {
        let r = with_tunnel(
            "edge-a",
            tunnel(Probe::Connected, Handshake::At { age_s: 42 }),
        );
        let d = build(&[r], &Thresholds::default(), now());
        let v = serde_json::to_value(&d).unwrap();
        let t = &v["nodes"][0]["tunnel"];
        assert!(t["rtt_ms"].is_number());
        assert_eq!(t["rtt_samples_ms"].as_array().unwrap().len(), 3);
        assert_eq!(t["handshake_age_s"], 42);
        assert!(t.get("handshake_file_age_s").is_none(), "{t}");
        assert_eq!(v["handshake_file_age_s"], 7);
        assert_eq!(t["probe"], "connected");
        assert_eq!(t["handshake"], "ok");
        assert_eq!(v["thresholds"]["tunnel_handshake_age_s"], 600);
    }

    #[test]
    fn a_silent_main_log_is_a_digest_finding_so_the_verdict_counts_it() {
        let mut r = reading("origin", "ok", Some(perf(plain_host(), vec![])));
        let t = m6_core::monitoring::TrafficReport {
            node: "origin".into(),
            window_minutes: 60,
            events_dropped: 0,
            total_requests: 0,
            status: Default::default(),
            notable: vec![],
            heavy_hitters: vec![],
            crawlers: vec![],
            forged_bot_requests: 0,
            forgers: vec![],
            probe_noise: vec![],
            logging: m6_core::monitoring::LoggingHealth {
                events_total: 5000,
                seconds_since_last: Some(600),
            },
            firewall: None,
        };
        r.traffic = Some(t);
        let d = build(&[r], &Thresholds::default(), now());
        assert!(
            d.findings
                .iter()
                .any(|f| f.level == Level::Fault && f.text.contains("main log silent for 600s")),
            "{:?}",
            d.findings
        );
    }

    // ── traffic and security, from the traffic document ─────────────────────

    /// The fixture section D and E print, with one of everything they can show.
    fn traffic_fixture() -> m6_core::monitoring::TrafficReport {
        use m6_core::firewall::{Block, FirewallState};
        use m6_core::monitoring::{CrawlerReport, HeavyHitter, NotableClient, TrafficReport};
        let mut status = std::collections::BTreeMap::new();
        status.insert(200, 1200);
        status.insert(404, 40);
        TrafficReport {
            node: "origin".into(),
            window_minutes: 60,
            events_dropped: 7,
            total_requests: 1234,
            status,
            notable: vec![NotableClient {
                ip: "203.0.113.9".into(),
                requests: 7,
                distinct_user_agents: 526,
                user_agents: vec!["curl/8.4.0".into(), "GPTBot/1.0".into()],
                status: Default::default(),
                probe_paths: vec!["/.env".into(), "/.git/config".into()],
                injection_paths: vec!["/wp-admin/setup.php".into()],
                rotating_user_agents: true,
                first_seen: "2026-10-04T01:20:54Z".into(),
                last_seen: "2026-10-04T01:20:58Z".into(),
            }],
            heavy_hitters: vec![HeavyHitter {
                ip: "203.0.113.7".into(),
                requests: 900,
                top_path: "/".into(),
                distinct_user_agents: 3,
                error_ratio: 0.5,
            }],
            crawlers: vec![CrawlerReport {
                user_agent: "GPTBot/1.0".into(),
                requests: 12,
                client_ips: vec![
                    "203.0.113.20".into(),
                    "203.0.113.21".into(),
                    "203.0.113.22".into(),
                    "203.0.113.23".into(),
                ],
                paths: vec!["/".into(), "/robots.txt".into()],
                first_seen: "2026-10-04T01:00:00Z".into(),
                last_seen: "2026-10-04T01:50:00Z".into(),
            }],
            forged_bot_requests: 12,
            forgers: vec!["203.0.113.66".into()],
            probe_noise: vec!["203.0.113.5 /.git/config".into()],
            logging: m6_core::monitoring::LoggingHealth {
                events_total: 9000,
                seconds_since_last: Some(600),
            },
            firewall: Some(FirewallState {
                blocks: vec![
                    Block {
                        address: "203.0.113.4".into(),
                        packets: 1215,
                        bytes: 72900,
                        comment: None,
                        chain: "INPUT".into(),
                    },
                    Block {
                        address: "203.0.113.6".into(),
                        packets: 0,
                        bytes: 0,
                        comment: None,
                        chain: "INPUT".into(),
                    },
                ],
                total_rules: 217,
            }),
        }
    }

    /// The JSON carries every fact sections D and E print, under the same
    /// names the node's traffic document uses.
    #[test]
    fn the_json_digest_carries_the_traffic_and_security_section() {
        let mut r = reading("origin", "ok", Some(perf(plain_host(), vec![])));
        r.traffic = Some(traffic_fixture());
        let d = build(&[r], &Thresholds::default(), now());
        let v = serde_json::to_value(&d).unwrap();
        let t = &v["nodes"][0]["traffic"];

        assert_eq!(t["window_minutes"], 60);
        assert_eq!(t["events_dropped"], 7);
        assert_eq!(t["total_requests"], 1234);
        assert_eq!(t["status"]["200"], 1200);
        assert_eq!(t["status"]["404"], 40);
        assert_eq!(t["logging"]["state"], "quiet");
        assert_eq!(t["logging"]["events_total"], 9000);
        assert_eq!(t["logging"]["seconds_since_last"], 600);

        assert_eq!(t["heavy_hitters"][0]["ip"], "203.0.113.7");
        assert_eq!(t["heavy_hitters"][0]["requests"], 900);
        assert_eq!(t["heavy_hitters"][0]["top_path"], "/");
        assert_eq!(t["heavy_hitters"][0]["distinct_user_agents"], 3);
        assert_eq!(t["heavy_hitters"][0]["error_ratio"], 0.5);

        assert_eq!(t["notable"][0]["ip"], "203.0.113.9");
        assert_eq!(t["notable"][0]["requests"], 7);
        assert_eq!(t["notable"][0]["distinct_user_agents"], 526);
        assert_eq!(t["notable"][0]["rotating_user_agents"], true);
        assert_eq!(t["notable"][0]["user_agents"][0], "curl/8.4.0");
        assert_eq!(t["notable"][0]["probe_paths"][0], "/.env");
        assert_eq!(t["notable"][0]["injection_paths"][0], "/wp-admin/setup.php");
        assert_eq!(t["notable_total"], 1);

        assert_eq!(t["crawlers"][0]["user_agent"], "GPTBot/1.0");
        assert_eq!(t["crawlers"][0]["requests"], 12);
        assert_eq!(t["crawlers"][0]["client_ips"][0], "203.0.113.20");
        assert_eq!(t["crawlers"][0]["client_ips_total"], 4);
        assert_eq!(t["crawlers"][0]["paths"][1], "/robots.txt");
        assert_eq!(t["crawlers_total"], 1);

        assert_eq!(t["forged_bot_requests"], 12);
        assert_eq!(t["forgers"][0], "203.0.113.66");
        assert_eq!(t["forgers_total"], 1);
        assert_eq!(t["probe_noise"][0], "203.0.113.5 /.git/config");
        assert_eq!(t["probe_noise_total"], 1);

        assert_eq!(t["firewall"]["blocks"], 2);
        assert_eq!(t["firewall"]["total_rules"], 217);
        assert_eq!(t["firewall"]["hit_total"], 1);
        assert_eq!(t["firewall"]["hit"][0]["address"], "203.0.113.4");
        assert_eq!(t["firewall"]["hit"][0]["packets"], 1215);
        assert_eq!(t["firewall"]["hit"][0]["bytes"], 72900);
    }

    /// A node with no traffic line is a null section plus the reason, which is
    /// what the check's "unknown <reason>" line prints. Absence must never
    /// read as an empty traffic report.
    #[test]
    fn a_missing_traffic_report_says_why_in_the_digest() {
        let mut r = reading("origin", "ok", Some(perf(plain_host(), vec![])));
        r.traffic_error = Some("no traffic line in the journal for this node".into());
        let d = build(&[r], &Thresholds::default(), now());
        let v = serde_json::to_value(&d).unwrap();
        assert!(v["nodes"][0]["traffic"].is_null());
        assert_eq!(
            v["nodes"][0]["traffic_error"],
            "no traffic line in the journal for this node"
        );
    }

    /// The lists a node's traffic can grow without bound are cut in the
    /// digest, and the cut is visible because the true count is beside it.
    #[test]
    fn the_traffic_lists_are_capped_with_their_totals() {
        let mut t = traffic_fixture();
        let notable = t.notable[0].clone();
        t.notable = (0..NOTABLE_KEPT + 8)
            .map(|i| {
                let mut c = notable.clone();
                c.ip = format!("203.0.113.{i}");
                c
            })
            .collect();
        let crawler = t.crawlers[0].clone();
        t.crawlers = (0..CRAWLERS_KEPT + 4)
            .map(|i| {
                let mut c = crawler.clone();
                c.user_agent = format!("TestBot/{i}");
                c
            })
            .collect();
        t.forgers = (0..FORGERS_KEPT + 3)
            .map(|i| format!("198.51.100.{i}"))
            .collect();
        t.probe_noise = (0..PROBE_NOISE_KEPT + 3)
            .map(|i| format!("198.51.100.{i} /.env"))
            .collect();
        let mut r = reading("origin", "ok", Some(perf(plain_host(), vec![])));
        r.traffic = Some(t);
        let d = build(&[r], &Thresholds::default(), now());
        let t = &serde_json::to_value(&d).unwrap()["nodes"][0]["traffic"];

        assert_eq!(t["notable"].as_array().unwrap().len(), NOTABLE_KEPT);
        assert_eq!(t["notable_total"], NOTABLE_KEPT + 8);
        assert_eq!(t["crawlers"].as_array().unwrap().len(), CRAWLERS_KEPT);
        assert_eq!(t["crawlers_total"], CRAWLERS_KEPT + 4);
        assert_eq!(t["forgers"].as_array().unwrap().len(), FORGERS_KEPT);
        assert_eq!(t["forgers_total"], FORGERS_KEPT + 3);
        assert_eq!(t["probe_noise"].as_array().unwrap().len(), PROBE_NOISE_KEPT);
        assert_eq!(t["probe_noise_total"], PROBE_NOISE_KEPT + 3);
    }

    /// The serialised digest before and after this change, for one fleet. The
    /// "before" removes the two fields #220 added, so it is the shape
    /// `/digest` had at 024ec86 for the same readings.
    fn digest_sizes(readings: &[NodeReading]) -> (usize, usize) {
        let d = build(readings, &Thresholds::default(), now());
        let v = serde_json::to_value(&d).unwrap();
        let after = serde_json::to_vec(&v).unwrap().len();
        let mut before_v = v.clone();
        for n in before_v["nodes"].as_array_mut().unwrap() {
            let o = n.as_object_mut().unwrap();
            o.remove("traffic");
            o.remove("traffic_error");
        }
        (serde_json::to_vec(&before_v).unwrap().len(), after)
    }

    /// A three-node fleet's digest has a known ceiling. This is the guard
    /// against the traffic section making `/digest` grow with a node's traffic:
    /// the fixture is filled to every cap, and the serialised body must stay
    /// under 128 KiB. The measured sizes are printed so a change in them is
    /// visible in the test output.
    #[test]
    fn a_fleet_sized_digest_stays_bounded() {
        // A realistic three-node window first: one of everything the check
        // prints, which is what a fleet's quiet hour looks like.
        let realistic: Vec<NodeReading> = ["origin", "edge-a", "edge-b"]
            .iter()
            .map(|name| {
                let mut r = reading(name, "ok", Some(perf(plain_host(), vec![])));
                r.traffic = Some(traffic_fixture());
                r
            })
            .collect();
        let (before, after) = digest_sizes(&realistic);
        eprintln!("realistic three-node digest: {before} bytes before, {after} bytes after");

        let mut maxed = traffic_fixture();
        let notable = maxed.notable[0].clone();
        maxed.notable = (0..NOTABLE_KEPT)
            .map(|i| {
                let mut c = notable.clone();
                c.ip = format!("203.0.113.{i}");
                c
            })
            .collect();
        let crawler = maxed.crawlers[0].clone();
        maxed.crawlers = (0..CRAWLERS_KEPT)
            .map(|i| {
                let mut c = crawler.clone();
                c.user_agent = format!("TestBot/{i}");
                c
            })
            .collect();
        maxed.forgers = (0..FORGERS_KEPT)
            .map(|i| format!("198.51.100.{i}"))
            .collect();
        maxed.probe_noise = (0..PROBE_NOISE_KEPT)
            .map(|i| format!("198.51.100.{i} /.env"))
            .collect();

        let rs: Vec<NodeReading> = ["origin", "edge-a", "edge-b"]
            .iter()
            .map(|name| {
                let mut r = reading(name, "ok", Some(perf(plain_host(), vec![])));
                r.traffic = Some(maxed.clone());
                r
            })
            .collect();
        let (before, after) = digest_sizes(&rs);
        eprintln!("capped three-node digest: {before} bytes before, {after} bytes after");
        assert!(
            after < 128 * 1024,
            "the traffic section must not grow without bound: {after} bytes"
        );
        assert!(after > before, "the fixture must actually add a section");
    }
}

#[cfg(test)]
mod history_tests {
    use super::*;

    fn empty() -> Digest {
        build(&[], &Thresholds::default(), "now".into())
    }

    fn finding(level: Level, text: &str) -> Finding {
        Finding {
            level,
            node: "monitor".into(),
            text: text.into(),
        }
    }

    #[test]
    fn add_finding_keeps_faults_first_and_raises_the_level() {
        let mut d = empty();
        assert_eq!(d.level, Level::Ok);
        d.add_finding(finding(Level::Warn, "w"));
        assert_eq!(d.level, Level::Warn);
        d.add_finding(finding(Level::Fault, "f"));
        d.add_finding(finding(Level::Warn, "w2"));
        assert_eq!(d.level, Level::Fault);
        let texts: Vec<&str> = d.findings.iter().map(|f| f.text.as_str()).collect();
        assert_eq!(texts, ["f", "w", "w2"]);
    }

    #[test]
    fn the_json_digest_carries_the_history_state() {
        let mut d = empty();
        assert!(serde_json::to_value(&d).unwrap()["history"].is_null());
        d.history = Some(crate::history::HistoryDigest {
            state: "behind",
            file: Some("h.sqlite3".into()),
            max_bytes: Some(1 << 20),
            file_bytes: None,
            used_bytes: None,
            oldest_at: None,
            newest_at: None,
            last_write_age_s: None,
            writes: 1,
            crawl_windows: 0,
            failures: 0,
            dropped: 3,
            pruned: 0,
            last_error: None,
            last_ok: None,
        });
        let v = serde_json::to_value(&d).unwrap();
        assert_eq!(v["history"]["state"], "behind");
        assert_eq!(v["history"]["dropped"], 3);
        assert_eq!(v["history"]["file"], "h.sqlite3");
    }
}
