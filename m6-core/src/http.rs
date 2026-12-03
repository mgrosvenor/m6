//! The wire types: a request and a response as they arrive and leave.
//!
//! `RawRequest` is what the parser produces and what every service sees.
//! Header names are kept **as sent**; lookups go through `crate::headers`,
//! which compares case-insensitively. An earlier version lowercased names at
//! parse time, which made correctness depend on an invariant established in
//! one file and relied on in another.
//!
//! `RawResponse` is the low-level answer, for code writing its own status,
//! headers and body with no site around it. `Response` is what a request arm
//! returns, and a `RawResponse` lifts into one.

/// HTTP method constants.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Method(pub &'static str);

impl Method {
    pub const GET: Method = Method("GET");
    pub const POST: Method = Method("POST");
    pub const PUT: Method = Method("PUT");
    pub const DELETE: Method = Method("DELETE");
    pub const PATCH: Method = Method("PATCH");
    pub const HEAD: Method = Method("HEAD");
}

impl std::fmt::Display for Method {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}

/// Raw parsed HTTP request (before building the request dictionary).
#[derive(Debug, Clone)]
pub struct RawRequest {
    pub method: String,
    pub path: String,
    pub query: Option<String>, // raw query string (without ?)
    /// The version the client sent: "HTTP/1.1" or "HTTP/1.0".
    ///
    /// Persistent connections need it (RFC 9112 9.3: 1.1 keeps the connection
    /// by default, 1.0 closes), which is why it is not optional.
    pub version: String,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RawRequest {
    /// Look up a header by name, case-insensitively.
    ///
    /// This used to lowercase the name *and every key it scanned*, so a single
    /// lookup allocated one `String` per header examined. It goes through
    /// [`HeaderSource`] now, which compares with `eq_ignore_ascii_case` and
    /// allocates nothing.
    pub fn header(&self, name: &str) -> Option<&str> {
        crate::http::header(&self.headers, name)
    }

    /// The request method.
    pub fn method(&self) -> &str {
        &self.method
    }

    /// The request path, without the query string.
    pub fn path(&self) -> &str {
        &self.path
    }

    /// The raw query string, or `""` when there is none.
    pub fn query(&self) -> &str {
        self.query.as_deref().unwrap_or("")
    }

    /// Return the Content-Type header value if present.
    pub fn content_type(&self) -> Option<&str> {
        self.header("content-type")
    }

    /// Return the Accept header value if present.
    pub fn accept(&self) -> Option<&str> {
        self.header("accept")
    }
}

/// HTTP response to be serialized to wire format.
#[derive(Debug, Clone)]
pub struct RawResponse {
    pub status: u16,
    pub headers: Vec<(String, String)>,
    pub body: Vec<u8>,
}

impl RawResponse {
    /// Create a new response with the given status and no headers or body.
    pub fn new(status: u16) -> Self {
        RawResponse {
            status,
            headers: Vec::new(),
            body: Vec::new(),
        }
    }

    /// Add a header (builder pattern).
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.headers.push((name.into(), value.into()));
        self
    }

    /// Set the response body (builder pattern).
    pub fn body(mut self, body: impl Into<Vec<u8>>) -> Self {
        self.body = body.into();
        self
    }

    /// Set the Content-Type header (builder pattern).
    pub fn content_type(self, ct: &str) -> Self {
        self.header("Content-Type", ct)
    }

    /// Serialize to HTTP/1.1 wire format.
    /// Send this response through the one HTTP/1.1 response writer.
    ///
    /// `to_bytes` used to serialise it here, with its own status table and no
    /// HEAD or `Connection` handling -- a fourth serialiser, inside core.
    pub fn send<W: std::io::Write>(
        &self,
        resp: &mut crate::h1::Responder<'_, W>,
    ) -> std::io::Result<()> {
        let hdrs: Vec<(&str, &str)> = self
            .headers
            .iter()
            .map(|(k, v)| (k.as_str(), v.as_str()))
            .collect();
        resp.send(self.status, &hdrs, &self.body)
    }

    /// The serialised response, for a caller that has bytes rather than a
    /// stream: the connection is already gone, or the response is being
    /// compared in a test.
    pub fn to_bytes(&self) -> Vec<u8> {
        let mut out = Vec::new();
        let mut resp = crate::h1::Responder::new(&mut out, "", false);
        // Writing into a Vec cannot fail.
        let _ = self.send(&mut resp);
        out
    }
}

/// The wire answer of a token check's refusal: status, headers and body.
pub type TokenRefusal = (u16, Vec<(String, String)>, Vec<u8>);

/// The one answer a token check gives when it refuses, whatever route asked.
///
/// `forbidden` is `false` for no credential or a credential that does not
/// verify (401), and `true` for a credential that verifies but does not carry
/// the required role or group (403). A 401 carries `WWW-Authenticate` naming
/// the scheme, which RFC 9110 11.6.1 requires. `m6-http`'s route check and
/// `/genid` both answer through here, so the status, headers and body a caller
/// sees are the same whichever path it asked for.
pub fn token_refusal(forbidden: bool) -> TokenRefusal {
    let mut headers = vec![
        (
            "Content-Type".to_string(),
            "application/json; charset=utf-8".to_string(),
        ),
        ("Cache-Control".to_string(), "no-store".to_string()),
        ("X-Robots-Tag".to_string(), "noindex, nofollow".to_string()),
    ];
    if forbidden {
        (403, headers, br#"{"error":"forbidden"}"#.to_vec())
    } else {
        headers.push(("WWW-Authenticate".to_string(), "Bearer".to_string()));
        (401, headers, br#"{"error":"unauthorised"}"#.to_vec())
    }
}

/// The wire answer for a credential that verifies but whose user must change
/// their password before anything else. 403, and the error code names the
/// reason, so an API client can act on it instead of the plain `forbidden`.
pub fn password_change_refusal() -> TokenRefusal {
    (
        403,
        vec![
            (
                "Content-Type".to_string(),
                "application/json; charset=utf-8".to_string(),
            ),
            ("Cache-Control".to_string(), "no-store".to_string()),
            ("X-Robots-Tag".to_string(), "noindex, nofollow".to_string()),
        ],
        br#"{"error":"password_change_required"}"#.to_vec(),
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_token_refusal_is_one_definition() {
        let (status, headers, body) = token_refusal(false);
        assert_eq!(status, 401);
        assert_eq!(body, br#"{"error":"unauthorised"}"#);
        assert!(headers
            .iter()
            .any(|(k, v)| k == "WWW-Authenticate" && v == "Bearer"));
        let (status, headers, body) = token_refusal(true);
        assert_eq!(status, 403);
        assert_eq!(body, br#"{"error":"forbidden"}"#);
        assert!(!headers.iter().any(|(k, _)| k == "WWW-Authenticate"));

        let (status, headers, body) = password_change_refusal();
        assert_eq!(status, 403);
        assert_eq!(body, br#"{"error":"password_change_required"}"#);
        assert!(!headers.iter().any(|(k, _)| k == "WWW-Authenticate"));
    }

    #[test]
    fn test_raw_request_header_lookup_case_insensitive() {
        let req = RawRequest {
            version: "HTTP/1.1".to_string(),
            method: "GET".into(),
            path: "/".into(),
            query: None,
            headers: vec![
                ("Content-Type".into(), "text/html".into()),
                ("Accept".into(), "application/json".into()),
            ],
            body: vec![],
        };
        assert_eq!(req.content_type(), Some("text/html"));
        assert_eq!(req.accept(), Some("application/json"));
        assert_eq!(req.header("CONTENT-TYPE"), Some("text/html"));
        assert_eq!(req.header("x-missing"), None);
    }

    #[test]
    fn test_raw_response_to_bytes() {
        let resp = RawResponse::new(200)
            .content_type("text/plain")
            .body(b"hello".to_vec());
        let bytes = resp.to_bytes();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("HTTP/1.1 200 OK\r\n"));
        assert!(text.contains("Content-Length: 5\r\n"));
        assert!(text.contains("Content-Type: text/plain\r\n"));
        assert!(text.ends_with("\r\nhello"));
    }

    #[test]
    fn test_raw_response_to_bytes_empty_body() {
        let resp = RawResponse::new(204);
        let bytes = resp.to_bytes();
        let text = String::from_utf8(bytes).unwrap();
        assert!(text.starts_with("HTTP/1.1 204 No Content\r\n"));
        // RFC 9110 8.6: a 204 MUST NOT carry Content-Length. This test used to
        // assert the opposite, which is the `Content-Length: 0` the core writer
        // added to every bodyless status.
        assert!(!text.to_ascii_lowercase().contains("content-length"));
        assert!(text.ends_with("\r\n\r\n"));
    }
}

/// Whether `candidate` is safe to use as a redirect `Location` — that is, a
/// path on *this* origin rather than a URL pointing somewhere else.
///
/// `starts_with('/')` alone is **not** sufficient. `//evil.example.com` is a
/// protocol-relative URL, and browsers normalise `/\evil.example.com` to the same
/// thing; both pass a naive prefix check and then navigate off-site. Used for
/// post-login `?next=` targets and the `Referer`-derived redirect after a
/// token refresh, either of which would otherwise be an open redirect usable
/// to phish against our own login page.
pub fn is_same_origin_path(candidate: &str) -> bool {
    let b = candidate.as_bytes();
    if b.first() != Some(&b'/') {
        return false;
    }
    // Any byte below 0x21 (the controls and SP) or 0x7f (DEL) is refused.
    // A browser strips some of these before it resolves a URL, so `\t` in
    // `/\t/evil.example.com` becomes `//evil.example.com`, and a CR or LF in
    // a `Location` would split the header block. No such byte belongs in a
    // path on this origin.
    if b.iter().any(|&byte| byte < 0x21 || byte == 0x7f) {
        return false;
    }
    !matches!(b.get(1), Some(b'/') | Some(b'\\'))
}

#[cfg(test)]
mod redirect_tests {
    use super::is_same_origin_path;

    #[test]
    fn accepts_ordinary_same_origin_paths() {
        assert!(is_same_origin_path("/"));
        assert!(is_same_origin_path("/dashboard"));
        assert!(is_same_origin_path("/a/b?c=d"));
        assert!(is_same_origin_path("/path/with/slashes"));
    }

    #[test]
    fn rejects_protocol_relative_and_backslash_forms() {
        assert!(!is_same_origin_path("//evil.example.com"));
        assert!(!is_same_origin_path("//evil.example.com/phish"));
        assert!(!is_same_origin_path(r"/\evil.example.com"));
    }

    #[test]
    fn rejects_absolute_urls_and_non_paths() {
        assert!(!is_same_origin_path("https://evil.example.com"));
        assert!(!is_same_origin_path("evil.example.com"));
        assert!(!is_same_origin_path(""));
    }

    /// A browser deletes a tab before resolving the URL, so `/\t/evil` becomes
    /// `//evil`. The same goes for other control bytes it strips or a browser
    /// that forwards verbatim. None of them is a same-origin path.
    #[test]
    fn rejects_tab_crlf_space_and_del() {
        assert!(!is_same_origin_path("/\t/evil.example.com"));
        assert!(!is_same_origin_path("/\r\n/evil.example.com"));
        assert!(!is_same_origin_path("/ /evil.example.com"));
        assert!(!is_same_origin_path("/\u{7f}/evil.example.com"));
        assert!(!is_same_origin_path("/a b"));
    }
}

/// A scannable list of request headers, whatever shape the caller holds them in.
///
/// The same lookup works for an owned `Vec<(String, String)>` (HTTP/1.1 and
/// HTTP/2, and every backend) and for a protocol-native slice that a caller
/// would otherwise have to copy into one just to read a header. Both are
/// slices, so they can be scanned as many times as needed for free.
///
/// `find_all` exists for `Cookie`, which HTTP/2 and HTTP/3 clients may split
/// across several header fields.
///
/// **Case-insensitive, so no caller has to know how its parser stored the
/// names.** That is the point of putting this in core. There were four header
/// parsers in the workspace with three different conventions: `m6-core`'s
/// stores names as sent, `m6-file`'s and `m6-render`'s lowercase them at parse
/// time, and their lookups compared with `k == "literal"` accordingly. Those
/// comparisons are correct only under an invariant established in a different
/// file and invisible at the call site; hand either one a request parsed by
/// the other and every header lookup silently returns `None`. For conditional
/// requests that means a conditional GET quietly stops working, which is a
/// defect that hides for a long time.
pub trait HeaderSource {
    fn find(&self, name: &str) -> Option<&str>;
    fn find_all<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str>;
    /// True when the source holds no header fields.
    ///
    /// A cached response's existence is asked through this, since a stored
    /// 200 with no header fields is not a representation a conditional
    /// request can match.
    fn is_empty(&self) -> bool;
}

impl HeaderSource for [(String, String)] {
    fn find(&self, name: &str) -> Option<&str> {
        self.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn find_all<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn is_empty(&self) -> bool {
        self.is_empty()
    }
}

impl HeaderSource for [crate::headers::Header] {
    fn find(&self, name: &str) -> Option<&str> {
        self.iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn find_all<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.iter()
            .filter(move |(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
    fn is_empty(&self) -> bool {
        self.is_empty()
    }
}

impl HeaderSource for Vec<crate::headers::Header> {
    fn find(&self, name: &str) -> Option<&str> {
        self.as_slice().find(name)
    }
    fn find_all<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.as_slice().find_all(name)
    }
    fn is_empty(&self) -> bool {
        self.is_empty()
    }
}

// `&Vec<T>` does not itself satisfy a generic `impl HeaderSource` bound even
// though it coerces to `&[T]` in ordinary (non-generic) call positions — trait
// resolution for `impl Trait` arguments needs the concrete type to implement
// the trait, and `Vec<T>` is a distinct type from `[T]`. Delegate rather than
// touch every `&req.headers` call site's syntax.
impl HeaderSource for Vec<(String, String)> {
    fn find(&self, name: &str) -> Option<&str> {
        self.as_slice().find(name)
    }
    fn find_all<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.as_slice().find_all(name)
    }
    fn is_empty(&self) -> bool {
        self.is_empty()
    }
}

// A borrowed request head's headers: `httparse::Header` slices, whose names and
// values point into the request buffer rather than into the slice itself. The
// value lifetime outlives the slice borrow by construction (`RequestHead`
// unifies both), which is what lets `find` return a `&str` tied to `&self`.
impl HeaderSource for [httparse::Header<'_>] {
    fn find(&self, name: &str) -> Option<&str> {
        self.iter()
            .find(|h| h.name.eq_ignore_ascii_case(name))
            .and_then(|h| std::str::from_utf8(h.value).ok())
    }
    fn find_all<'a>(&'a self, name: &str) -> impl Iterator<Item = &'a str> {
        self.iter()
            .filter(move |h| h.name.eq_ignore_ascii_case(name))
            .filter_map(|h| std::str::from_utf8(h.value).ok())
    }
    fn is_empty(&self) -> bool {
        self.is_empty()
    }
}

/// Look up a header by case-insensitive name.
pub fn header<'a>(headers: &'a (impl HeaderSource + ?Sized), name: &str) -> Option<&'a str> {
    headers.find(name)
}

/// Reconstruct the logical `Cookie` header from a request's header list.
///
/// HTTP/2 (and HTTP/3) clients are RFC-compliant to send several separate
/// `cookie` header fields rather than one combined `a=1; b=2` field (RFC 7540
/// §8.1.2.5). A `.find()` for "the cookie header" sees only the first such
/// field and drops every cookie after it. The receiver must join multiple
/// fields with `"; "` before reading them as one logical header, which is
/// what this does. `None` when no cookie field is present.
pub fn combined_cookie_header(headers: &(impl HeaderSource + ?Sized)) -> Option<String> {
    let mut parts = headers.find_all("cookie").peekable();
    parts.peek()?;
    Some(parts.collect::<Vec<_>>().join("; "))
}

/// Whether an `Origin` header names the same site as the request's `Host`.
///
/// Both are compared with any port stripped and ASCII case ignored. The
/// sandbox `null` origin and a missing or empty host never match: a request
/// that cannot name its own origin is not same-site.
fn origin_matches_host(origin: &str, host: Option<&str>) -> bool {
    let after_scheme = origin
        .split_once("://")
        .map(|(_, rest)| rest)
        .unwrap_or(origin);
    let authority = after_scheme.split('/').next().unwrap_or(after_scheme);
    let origin_host = authority.split(':').next().unwrap_or(authority);
    if origin_host.is_empty() || origin_host.eq_ignore_ascii_case("null") {
        return false;
    }
    let Some(host) = host else {
        return false;
    };
    let host = host.split(':').next().unwrap_or(host);
    !host.is_empty() && origin_host.eq_ignore_ascii_case(host)
}

/// Whether a state-changing request must be refused as cross-site.
///
/// False for GET and HEAD, which change no state. For every other method a
/// `Sec-Fetch-Site: cross-site` value refuses it, and an `Origin` that names a
/// different host than the request's own `Host` refuses it. A request carrying
/// neither header (an older client) is allowed through, where the existing
/// SameSite cookie rule is the defence.
pub fn is_cross_site_post(
    method: &str,
    sec_fetch_site: Option<&str>,
    origin: Option<&str>,
    host: Option<&str>,
) -> bool {
    if method.eq_ignore_ascii_case("GET") || method.eq_ignore_ascii_case("HEAD") {
        return false;
    }
    if sec_fetch_site.is_some_and(|s| s.trim().eq_ignore_ascii_case("cross-site")) {
        return true;
    }
    origin.is_some_and(|origin| !origin_matches_host(origin, host))
}

#[cfg(test)]
mod header_source_tests {
    use super::*;

    fn hdrs() -> Vec<(String, String)> {
        vec![
            ("Host".into(), "example.com".into()),
            ("cookie".into(), "a=1".into()),
            ("COOKIE".into(), "b=2".into()),
        ]
    }

    #[test]
    fn lookup_ignores_case_on_both_sides() {
        let h = hdrs();
        assert_eq!(header(&h, "host"), Some("example.com"));
        assert_eq!(header(&h, "HOST"), Some("example.com"));
        assert_eq!(header(&h, "Host"), Some("example.com"));
        assert_eq!(header(&h, "absent"), None);
    }

    #[test]
    fn find_all_returns_every_occurrence_in_order() {
        let h = hdrs();
        let got: Vec<&str> = h.find_all("Cookie").collect();
        assert_eq!(got, vec!["a=1", "b=2"]);
    }

    #[test]
    fn combined_cookie_header_joins_split_fields() {
        let h = vec![
            ("cookie".to_string(), "a=1".to_string()),
            ("cookie".to_string(), "b=2".to_string()),
        ];
        assert_eq!(combined_cookie_header(&h), Some("a=1; b=2".to_string()));
        let none: Vec<(String, String)> = vec![];
        assert_eq!(combined_cookie_header(&none), None);
    }

    #[test]
    fn cross_site_post_refuses_only_the_two_headers() {
        // GET and HEAD are never refused.
        assert!(!is_cross_site_post("GET", Some("cross-site"), None, None));
        assert!(!is_cross_site_post(
            "HEAD",
            Some("cross-site"),
            Some("https://evil.example"),
            None
        ));

        // Sec-Fetch-Site cross-site refuses a POST.
        assert!(is_cross_site_post(
            "POST",
            Some("cross-site"),
            None,
            Some("example.com")
        ));
        // An Origin for another host refuses a POST.
        assert!(is_cross_site_post(
            "POST",
            None,
            Some("https://evil.example"),
            Some("example.com")
        ));
        // A same-site Origin is allowed.
        assert!(!is_cross_site_post(
            "POST",
            None,
            Some("https://example.com"),
            Some("example.com")
        ));
        // A port on either side is ignored.
        assert!(!is_cross_site_post(
            "POST",
            None,
            Some("https://example.com:8443"),
            Some("example.com:443")
        ));
        // A sandbox origin is refused.
        assert!(is_cross_site_post(
            "POST",
            None,
            Some("null"),
            Some("example.com")
        ));
        // No headers at all is allowed: older clients keep the cookie defence.
        assert!(!is_cross_site_post("POST", None, None, Some("example.com")));
    }
}
