//! Minimal blocking HTTP/1.1 wire layer for the proxy (ADR-276, IMP-49).
//!
//! Reads one request off a `TcpStream` (keep-alive pipelining, body-size and
//! header-count DoS guards, read-timeout detection), checks bearer tokens in
//! constant time, and writes JSON / Prometheus-text / HTML / SSE response
//! heads. No routing, no `Proxy` state: moved verbatim out of `proxy.rs`, which
//! now keeps only request orchestration. Response *bodies* are built in
//! `response.rs` (ADR-275).

use crate::json::escape_string;
use std::io::{Read, Write};

pub(crate) fn write_sse_headers(
    stream: &mut std::net::TcpStream,
    cors: &str,
) -> std::io::Result<()> {
    let headers = format!(
        "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nCache-Control: no-cache\r\nConnection: close\r\n{cors}\r\n"
    );
    stream.write_all(headers.as_bytes())
}
/// Default maximum request body the proxy will read (SPEC §7, IMP-21).
/// Overridden at runtime via `PASTURE_MAX_BODY_BYTES` / `Proxy::with_max_body_bytes`.
pub(crate) const DEFAULT_MAX_BODY_BYTES: usize = 16 * 1024 * 1024;

/// Outcome of reading one HTTP request off the socket.
pub(crate) enum ReadOutcome {
    Request {
        method: String,
        path: String,
        body: String,
        /// The `Authorization` header value, if present (used for auth, IMP-15).
        auth: Option<String>,
        /// The `Origin` header value, if present (used for CORS, IMP-cors).
        origin: Option<String>,
        /// The `Host` header value, if present. The proxy's DNS-rebinding guard
        /// checks it before dispatch when the server is loopback-bound.
        host: Option<String>,
        /// True when the request line declares HTTP/1.1. Needed because HTTP/1.0
        /// predates the mandatory Host header and gets a compatibility exception.
        http11: bool,
        /// True when the client explicitly requested `Connection: close`, or when
        /// the request is HTTP/1.0 without an explicit `Connection: keep-alive`
        /// (HTTP/1.1 defaults to keep-alive; HTTP/1.0 defaults to close).
        connection_close: bool,
        /// The `X-Request-ID` header value, if present; echoed on all responses
        /// for request tracing.
        request_id: Option<String>,
        /// The `Content-Type` header value (lowercased), if present. Used to
        /// return 415 Unsupported Media Type for non-JSON POST bodies.
        content_type: Option<String>,
        /// The `Idempotency-Key` header value, if present (IMP-74). A
        /// duplicate keyed request replays the first success instead of
        /// running the completion again.
        idempotency_key: Option<String>,
    },
    /// The declared or actual body exceeded `MAX_BODY_BYTES` → 413. Always
    /// raised after the header block was parsed, so its head is known.
    TooLarge { head: RejectedHead },
    /// The request's body framing is malformed → 400. Examples: a non-numeric
    /// or conflicting Content-Length, or EOF before the declared body length.
    BadRequest {
        head: RejectedHead,
        message: &'static str,
    },
    /// The request uses a transfer coding Pasture does not implement → 501.
    /// Chunked framing itself is decoded; this is for codings layered ahead of
    /// it (for example `gzip, chunked`), which cannot be removed as mere framing.
    UnsupportedFraming {
        head: RejectedHead,
        message: &'static str,
    },
    /// A socket read timed out before the request completed → 408 (IMP-timeout).
    /// `head` is `None` when the timeout hit before the headers were complete.
    TimedOut { head: Option<RejectedHead> },
    /// The header block exceeded the 1 MiB cap or the 1000-field cap → 431
    /// (RFC 6585 §5, ADR-278). `head` is `None` for the byte cap, which fires
    /// before the header terminator is seen.
    HeadersTooLarge { head: Option<RejectedHead> },
    /// The client closed the connection (EOF before a complete header block).
    Closed,
}

/// What was already parsed when a request was rejected before dispatch
/// (ADR-277), so the 413/408 can carry the same trace id, CORS headers and
/// access-log line as every other response instead of being anonymous.
pub(crate) struct RejectedHead {
    pub method: String,
    pub path: String,
    pub origin: Option<String>,
    pub request_id: Option<String>,
}

/// True for an I/O error that means "no data within the read timeout window".
pub(crate) fn is_timeout(e: &std::io::Error) -> bool {
    matches!(
        e.kind(),
        std::io::ErrorKind::WouldBlock | std::io::ErrorKind::TimedOut
    )
}

/// Split an HTTP authority (`example.com`, `example.com:8080`, `[::1]:8080`,
/// or a bare IP) into its lowercase host part and optional port. Returns `None`
/// for malformed input instead of guessing: this parser feeds a security guard.
/// Bare IPv6 has no port syntax (RFC 9110 requires brackets for that), so a
/// multi-colon value is accepted only when the whole value is an IPv6 literal.
fn split_authority(authority: &str) -> Option<(String, Option<u16>)> {
    let authority = authority.trim();
    if authority.is_empty() {
        return None;
    }
    if let Some(rest) = authority.strip_prefix('[') {
        let close = rest.find(']')?;
        let host = &rest[..close];
        let ip = host.parse::<std::net::Ipv6Addr>().ok()?;
        let tail = &rest[close + 1..];
        let port = if tail.is_empty() {
            None
        } else {
            let digits = tail.strip_prefix(':')?;
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            Some(digits.parse::<u16>().ok()?)
        };
        return Some((ip.to_string(), port));
    }
    if let Ok(ip) = authority.parse::<std::net::IpAddr>() {
        return Some((ip.to_string(), None));
    }
    if authority.matches(':').count() > 1 {
        return None;
    }
    let (host, port) = match authority.split_once(':') {
        Some((host, digits)) => {
            if digits.is_empty() || !digits.bytes().all(|b| b.is_ascii_digit()) {
                return None;
            }
            (host, Some(digits.parse::<u16>().ok()?))
        }
        None => (authority, None),
    };
    if host.is_empty() || host.chars().any(char::is_whitespace) {
        return None;
    }
    Some((host.to_ascii_lowercase(), port))
}

/// The lowercase host part of a syntactically valid HTTP authority.
pub(crate) fn authority_host(authority: &str) -> Option<String> {
    split_authority(authority).map(|(host, _)| host)
}

/// True when a Host header authority names loopback. All of IPv4 127/8 and
/// IPv6 ::1 count, with or without a port; anything malformed does not.
pub(crate) fn authority_host_is_loopback(authority: &str) -> bool {
    let Some(host) = authority_host(authority) else {
        return false;
    };
    host == "localhost"
        || host
            .parse::<std::net::IpAddr>()
            .map(|ip| ip.is_loopback())
            .unwrap_or(false)
}

/// Compare a request Host authority with one configured allow-list entry.
/// Entries are hostnames or IP literals; a port may be written for readability
/// but is not significant (matching Shoin's local-UI guard). IP literals compare
/// by parsed address so compressed and expanded IPv6 forms agree.
pub(crate) fn authority_host_matches(authority: &str, allowed: &str) -> bool {
    let (Some(host), Some(allowed)) = (authority_host(authority), authority_host(allowed)) else {
        return false;
    };
    match (
        host.parse::<std::net::IpAddr>(),
        allowed.parse::<std::net::IpAddr>(),
    ) {
        (Ok(a), Ok(b)) => a == b,
        _ => host == allowed,
    }
}

/// True when a listen address binds only the loopback interface. Shared by the
/// CLI's exposure warning and the proxy's Host-validation activation so the two
/// cannot drift into different definitions of "local".
pub(crate) fn listen_addr_is_loopback(addr: &str) -> bool {
    use std::net::{IpAddr, SocketAddr};
    if let Ok(sa) = addr.parse::<SocketAddr>() {
        return sa.ip().is_loopback();
    }
    if let Ok(ip) = addr.parse::<IpAddr>() {
        return ip.is_loopback();
    }
    // Hostname form (`host` or `host:port`). Only a bare-IPv6 string contains a
    // ':' in the host part, and those parse above, so a single trailing ':' here
    // separates a hostname from its port.
    let host = match addr.rfind(':') {
        Some(i) if !addr[..i].contains(':') => &addr[..i],
        _ => addr,
    };
    host.eq_ignore_ascii_case("localhost")
}

/// One socket read while assembling a chunked request body.
enum BodyFill {
    Data,
    Eof,
    Timeout,
}

fn read_more_body(
    stream: &mut std::net::TcpStream,
    conn_buf: &mut Vec<u8>,
) -> std::io::Result<BodyFill> {
    let mut chunk = [0u8; 1024];
    match stream.read(&mut chunk) {
        Ok(0) => Ok(BodyFill::Eof),
        Ok(n) => {
            conn_buf.extend_from_slice(&chunk[..n]);
            Ok(BodyFill::Data)
        }
        Err(e) if is_timeout(&e) => Ok(BodyFill::Timeout),
        Err(e) => Err(e),
    }
}

/// Result of looking for one CRLF-terminated chunk-size or trailer line.
enum ChunkLine {
    Line { end: usize },
    Bad(&'static str),
    Timeout,
}

/// Find the next CRLF after `start`, reading more bytes as needed. Chunk
/// headers and trailers are capped far below the body cap: without a line cap
/// an unterminated line would make the incremental terminator scan grow without
/// ever producing a body byte the 16 MiB body guard could account for.
fn read_chunk_line(
    stream: &mut std::net::TcpStream,
    conn_buf: &mut Vec<u8>,
    start: usize,
) -> std::io::Result<ChunkLine> {
    const MAX_CHUNK_LINE_BYTES: usize = 8192;
    let mut scanned = start;
    loop {
        if scanned <= conn_buf.len() {
            if let Some(pos) = find_subslice(&conn_buf[scanned..], b"\r\n") {
                return Ok(ChunkLine::Line { end: scanned + pos });
            }
        }
        scanned = conn_buf.len().saturating_sub(1).max(start);
        if conn_buf.len().saturating_sub(start) > MAX_CHUNK_LINE_BYTES {
            return Ok(ChunkLine::Bad("oversized chunk header or trailer line"));
        }
        match read_more_body(stream, conn_buf)? {
            BodyFill::Data => {}
            BodyFill::Eof => {
                return Ok(ChunkLine::Bad(
                    "request body ended before chunked encoding completed",
                ))
            }
            BodyFill::Timeout => return Ok(ChunkLine::Timeout),
        }
    }
}

/// Result of decoding one chunked request body. `conn_buf` starts at the first
/// chunk byte and may also contain a pipelined next request; consumed framing is
/// drained as decoding proceeds, so the remainder is exactly the next request.
enum ChunkedRead {
    Complete(Vec<u8>),
    Bad(&'static str),
    TooLarge,
    Timeout,
}

/// Decode a `Transfer-Encoding: chunked` request body (RFC 9112 §7.1). Chunk
/// extensions and trailer fields are parsed for framing and discarded; Pasture
/// does not use trailer metadata. The decoded content — not the chunk framing —
/// is what `max_body_bytes` limits.
fn read_chunked_body(
    stream: &mut std::net::TcpStream,
    conn_buf: &mut Vec<u8>,
    max_body_bytes: usize,
) -> std::io::Result<ChunkedRead> {
    let mut body = Vec::new();
    let mut pos = 0usize;
    loop {
        let line_end = match read_chunk_line(stream, conn_buf, pos)? {
            ChunkLine::Line { end } => end,
            ChunkLine::Bad(message) => return Ok(ChunkedRead::Bad(message)),
            ChunkLine::Timeout => return Ok(ChunkedRead::Timeout),
        };
        let size_part = conn_buf[pos..line_end]
            .split(|&b| b == b';')
            .next()
            .unwrap_or(&[]);
        if size_part.is_empty() {
            return Ok(ChunkedRead::Bad("malformed chunk size line"));
        }
        let mut size = 0usize;
        for &b in size_part {
            let digit = match b {
                b'0'..=b'9' => usize::from(b - b'0'),
                b'a'..=b'f' => usize::from(b - b'a' + 10),
                b'A'..=b'F' => usize::from(b - b'A' + 10),
                _ => return Ok(ChunkedRead::Bad("malformed chunk size line")),
            };
            size = match size.checked_mul(16).and_then(|n| n.checked_add(digit)) {
                Some(n) => n,
                None => return Ok(ChunkedRead::TooLarge),
            };
        }
        pos = line_end + 2;

        if size == 0 {
            // After the zero chunk, consume trailer fields through the empty
            // line. Their bytes are part of this request even when none are
            // present (`0\r\n\r\n`); leaving them in conn_buf desynchronises
            // keep-alive parsing just as surely as ignoring the chunks would.
            loop {
                let trailer_end = match read_chunk_line(stream, conn_buf, pos)? {
                    ChunkLine::Line { end } => end,
                    ChunkLine::Bad(message) => return Ok(ChunkedRead::Bad(message)),
                    ChunkLine::Timeout => return Ok(ChunkedRead::Timeout),
                };
                if trailer_end == pos {
                    conn_buf.drain(..pos + 2);
                    return Ok(ChunkedRead::Complete(body));
                }
                let trailer = String::from_utf8_lossy(&conn_buf[pos..trailer_end]);
                if let Some(message) = header_field_line_error(&trailer) {
                    return Ok(ChunkedRead::Bad(message));
                }
                pos = trailer_end + 2;
            }
        }

        if size > max_body_bytes.saturating_sub(body.len()) {
            return Ok(ChunkedRead::TooLarge);
        }
        let Some(data_end) = pos.checked_add(size) else {
            return Ok(ChunkedRead::TooLarge);
        };
        let Some(chunk_end) = data_end.checked_add(2) else {
            return Ok(ChunkedRead::TooLarge);
        };
        while conn_buf.len() < chunk_end {
            match read_more_body(stream, conn_buf)? {
                BodyFill::Data => {}
                BodyFill::Eof => {
                    return Ok(ChunkedRead::Bad(
                        "request body ended before chunked encoding completed",
                    ))
                }
                BodyFill::Timeout => return Ok(ChunkedRead::Timeout),
            }
        }
        body.extend_from_slice(&conn_buf[pos..data_end]);
        if &conn_buf[data_end..chunk_end] != b"\r\n" {
            return Ok(ChunkedRead::Bad("chunk data is not followed by CRLF"));
        }
        // Drop the framing and content consumed so far. This keeps many small
        // chunks from amplifying memory several-fold beyond the decoded body cap,
        // while preserving any pipelined bytes after the final chunk.
        conn_buf.drain(..chunk_end);
        pos = 0;
    }
}

fn is_header_name_char(b: u8) -> bool {
    b.is_ascii_alphanumeric()
        || matches!(
            b,
            b'!' | b'#'
                | b'$'
                | b'%'
                | b'&'
                | b'\''
                | b'*'
                | b'+'
                | b'-'
                | b'.'
                | b'^'
                | b'_'
                | b'`'
                | b'|'
                | b'~'
        )
}

fn header_field_line_error(line: &str) -> Option<&'static str> {
    if line.starts_with(' ') || line.starts_with('\t') {
        return Some("obsolete folded header line");
    }
    let Some((name, value)) = line.split_once(':') else {
        return Some("header field line has no colon");
    };
    if name.is_empty() || !name.bytes().all(is_header_name_char) {
        return Some("malformed header field name");
    }
    if value.bytes().any(|b| (b < 0x20 && b != b'\t') || b == 0x7f) {
        return Some("control character in header field value");
    }
    None
}

/// Read one HTTP/1.x request from `stream`, using `conn_buf` as a persistent
/// accumulation buffer. Any bytes read past the end of this request remain in
/// `conn_buf` for the next call (keep-alive pipelining support).
pub(crate) fn read_request(
    stream: &mut std::net::TcpStream,
    conn_buf: &mut Vec<u8>,
    max_body_bytes: usize,
) -> std::io::Result<ReadOutcome> {
    let mut chunk = [0u8; 1024];
    // Accumulate bytes until the header terminator is found. The search is
    // incremental (ADR-279): bytes before `scanned` are known not to start a
    // terminator, so each pass only covers what arrived since the last one,
    // resuming 3 bytes back in case a "\r\n\r\n" straddles two reads. Searching
    // the whole buffer on every 1 KiB read was quadratic up to the 1 MiB cap —
    // ~457 ms of release-build CPU per oversized-header connection, reachable
    // before any auth check.
    let mut scanned = 0usize;
    let header_end = loop {
        if let Some(pos) = find_subslice(&conn_buf[scanned..], b"\r\n\r\n") {
            break scanned + pos;
        }
        scanned = conn_buf.len().saturating_sub(3);
        let n = match stream.read(&mut chunk) {
            Ok(n) => n,
            Err(e) if is_timeout(&e) => return Ok(ReadOutcome::TimedOut { head: None }),
            Err(e) => return Err(e),
        };
        if n == 0 {
            // EOF with no headers seen → clean connection close.
            return Ok(ReadOutcome::Closed);
        }
        conn_buf.extend_from_slice(&chunk[..n]);
        if conn_buf.len() > 1_048_576 {
            // 1 MiB header guard (ADR-278: answered with 431, not a silent drop).
            return Ok(ReadOutcome::HeadersTooLarge { head: None });
        }
    };

    let header_text = String::from_utf8_lossy(&conn_buf[..header_end]).into_owned();
    let mut lines = header_text.split("\r\n");
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();

    // HTTP/1.1 defaults to keep-alive; HTTP/1.0 defaults to close.
    let http11 = request_line.contains("HTTP/1.1");
    let mut content_length: Option<usize> = None;
    let mut auth: Option<String> = None;
    let mut origin: Option<String> = None;
    let mut host: Option<String> = None;
    let mut connection_close = !http11; // HTTP/1.0 default = close
    let mut request_id: Option<String> = None;
    let mut content_type: Option<String> = None;
    let mut idempotency_key: Option<String> = None;
    let mut transfer_codings: Vec<String> = Vec::new();
    for (header_idx, line) in lines.enumerate() {
        if header_idx >= 1000 {
            // Too many header fields (DoS guard, ADR-097). ADR-278: the request
            // line and the fields before the cutoff are parsed, so keep them.
            return Ok(ReadOutcome::HeadersTooLarge {
                head: Some(RejectedHead {
                    method,
                    path,
                    origin,
                    request_id,
                }),
            });
        }
        if let Some(message) = header_field_line_error(line) {
            return Ok(ReadOutcome::BadRequest {
                head: RejectedHead {
                    method,
                    path,
                    origin,
                    request_id,
                },
                message,
            });
        }
        let lower = line.to_ascii_lowercase();
        if let Some(v) = lower.strip_prefix("content-length:") {
            let raw = v.trim();
            if raw.is_empty() || !raw.bytes().all(|b| b.is_ascii_digit()) {
                return Ok(ReadOutcome::BadRequest {
                    head: RejectedHead {
                        method,
                        path,
                        origin,
                        request_id,
                    },
                    message: "malformed Content-Length header",
                });
            }
            let n = match raw.parse::<usize>() {
                Ok(n) => n,
                // Digit-only but beyond usize: no representable body cap could
                // admit it on this platform, so the size-limit answer is 413.
                Err(_) => {
                    return Ok(ReadOutcome::TooLarge {
                        head: RejectedHead {
                            method,
                            path,
                            origin,
                            request_id,
                        },
                    })
                }
            };
            if let Some(previous) = content_length {
                if previous != n {
                    return Ok(ReadOutcome::BadRequest {
                        head: RejectedHead {
                            method,
                            path,
                            origin,
                            request_id,
                        },
                        message: "conflicting Content-Length headers",
                    });
                }
            } else {
                content_length = Some(n);
            }
        } else if let Some(v) = lower.strip_prefix("transfer-encoding:") {
            // TE is a list-valued header (RFC 9112 §6.1); repeated fields are
            // equivalent to one comma-separated field in order. Keep the codings
            // lowercased so the framing decision below is exact rather than
            // dependent on sender capitalisation.
            for coding in v.split(',') {
                let coding = coding.trim();
                if coding.is_empty() {
                    return Ok(ReadOutcome::BadRequest {
                        head: RejectedHead {
                            method,
                            path,
                            origin,
                            request_id,
                        },
                        message: "malformed Transfer-Encoding header",
                    });
                }
                transfer_codings.push(coding.to_string());
            }
        } else if let Some(v) = lower.strip_prefix("content-type:") {
            content_type = Some(v.trim().to_string());
        } else if lower.starts_with("authorization:") {
            if let Some((_, v)) = line.split_once(':') {
                auth = Some(v.trim().to_string());
            }
        } else if lower.starts_with("origin:") {
            if let Some((_, v)) = line.split_once(':') {
                origin = Some(v.trim().to_string());
            }
        } else if lower.starts_with("host:") {
            if let Some((_, v)) = line.split_once(':') {
                host = Some(v.trim().to_string());
            }
        } else if let Some(v) = lower.strip_prefix("connection:") {
            let val = v.trim();
            connection_close = val == "close";
            // HTTP/1.0 + "Connection: keep-alive" → keep alive
            if !http11 && val == "keep-alive" {
                connection_close = false;
            }
        } else if lower.starts_with("x-request-id:") {
            if let Some((_, v)) = line.split_once(':') {
                // Strip CR/LF to guard against header injection.
                let clean: String = v
                    .trim()
                    .chars()
                    .filter(|&c| c != '\r' && c != '\n')
                    .collect();
                if !clean.is_empty() {
                    request_id = Some(clean);
                }
            }
        } else if lower.starts_with("idempotency-key:") {
            if let Some((_, v)) = line.split_once(':') {
                // Same treatment as X-Request-ID, plus a length cap: the key
                // becomes a map key, so an unbounded value is a memory lever.
                let clean: String = v
                    .trim()
                    .chars()
                    .filter(|&c| c != '\r' && c != '\n')
                    .take(255)
                    .collect();
                if !clean.is_empty() {
                    idempotency_key = Some(clean);
                }
            }
        }
    }

    let head = || RejectedHead {
        method: method.clone(),
        path: path.clone(),
        origin: origin.clone(),
        request_id: request_id.clone(),
    };

    // RFC 9112 §6.3: Transfer-Encoding, when present, is the request's framing.
    // Combining it with Content-Length is ambiguous and rejected rather than
    // resolved in either header's favour. Pasture implements the mandatory
    // chunked coding; anything layered ahead of final chunked is a transfer
    // coding, not mere framing, and gets the honest 501 instead of being
    // silently passed through as if it were identity content.
    let chunked = if transfer_codings.is_empty() {
        false
    } else {
        if content_length.is_some() {
            return Ok(ReadOutcome::BadRequest {
                head: head(),
                message: "Transfer-Encoding cannot be combined with Content-Length",
            });
        }
        if transfer_codings.last().map(String::as_str) != Some("chunked") {
            return Ok(ReadOutcome::BadRequest {
                head: head(),
                message: "final Transfer-Encoding is not chunked",
            });
        }
        if transfer_codings
            .iter()
            .filter(|coding| coding.as_str() == "chunked")
            .count()
            > 1
        {
            return Ok(ReadOutcome::BadRequest {
                head: head(),
                message: "chunked Transfer-Encoding applied more than once",
            });
        }
        if transfer_codings.len() != 1 {
            return Ok(ReadOutcome::UnsupportedFraming {
                head: head(),
                message: "unsupported Transfer-Encoding",
            });
        }
        true
    };

    // The body starts right after the \r\n\r\n. bytes already in conn_buf
    // past that offset are part of the body (or a pipelined next request).
    let body_start = header_end + 4;
    let body_bytes = if chunked {
        // Header fields have all been copied into owned values above. Dropping
        // the header bytes here lets the chunked decoder treat conn_buf as the
        // body stream and drain framing as it consumes it.
        conn_buf.drain(..body_start);
        match read_chunked_body(stream, conn_buf, max_body_bytes)? {
            ChunkedRead::Complete(body) => body,
            ChunkedRead::Bad(message) => {
                return Ok(ReadOutcome::BadRequest {
                    head: head(),
                    message,
                })
            }
            ChunkedRead::TooLarge => return Ok(ReadOutcome::TooLarge { head: head() }),
            ChunkedRead::Timeout => return Ok(ReadOutcome::TimedOut { head: Some(head()) }),
        }
    } else {
        let content_length = content_length.unwrap_or(0);

        // Reject oversized bodies before reading them (DoS guard, SPEC §7).
        if content_length > max_body_bytes {
            return Ok(ReadOutcome::TooLarge { head: head() });
        }

        let Some(body_end) = body_start.checked_add(content_length) else {
            return Ok(ReadOutcome::TooLarge { head: head() });
        };

        // Read more bytes until we have the full body.
        while conn_buf.len() < body_end {
            let n = match stream.read(&mut chunk) {
                Ok(n) => n,
                Err(e) if is_timeout(&e) => {
                    return Ok(ReadOutcome::TimedOut { head: Some(head()) })
                }
                Err(e) => return Err(e),
            };
            if n == 0 {
                return Ok(ReadOutcome::BadRequest {
                    head: head(),
                    message: "request body ended before the declared Content-Length",
                });
            }
            conn_buf.extend_from_slice(&chunk[..n]);
        }

        // Extract exactly content_length body bytes.
        let body_bytes = conn_buf[body_start..body_end.min(conn_buf.len())].to_vec();
        // Drain the consumed request bytes; any remainder belongs to the next request.
        conn_buf.drain(..body_end.min(conn_buf.len()));
        body_bytes
    };

    let body = match String::from_utf8(body_bytes) {
        Ok(body) => body,
        Err(_) => {
            // JSON request bodies are Unicode text. Lossy conversion would
            // replace bytes with U+FFFD and silently change the prompt that is
            // routed and billed, so malformed UTF-8 is a wire-level 400.
            return Ok(ReadOutcome::BadRequest {
                head: head(),
                message: "request body is not valid UTF-8",
            });
        }
    };

    Ok(ReadOutcome::Request {
        method,
        path,
        body,
        auth,
        origin,
        host,
        http11,
        connection_close,
        request_id,
        content_type,
        idempotency_key,
    })
}

/// Validate a bearer token from an `Authorization` header against the expected
/// value, in constant time (no early return on first mismatch).
pub(crate) fn auth_ok(header: Option<&str>, expected: &str) -> bool {
    let Some(h) = header else {
        return false;
    };
    let token = h
        .strip_prefix("Bearer ")
        .or_else(|| h.strip_prefix("bearer "))
        .unwrap_or(h)
        .trim();
    constant_time_eq(token.as_bytes(), expected.as_bytes())
}

/// Length-checked, constant-time byte comparison (avoids leaking token length
/// match timing beyond the unavoidable length check).
pub(crate) fn constant_time_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (x, y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

/// Reason phrase for the status codes Pasture emits.
pub(crate) fn reason_phrase(status: u16) -> &'static str {
    match status {
        200 => "OK",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        405 => "Method Not Allowed",
        408 => "Request Timeout",
        413 => "Payload Too Large",
        415 => "Unsupported Media Type",
        429 => "Too Many Requests",
        431 => "Request Header Fields Too Large",
        501 => "Not Implemented",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        _ => "Error",
    }
}

/// The one HTTP/1.1 response writer (ADR-280). `extra` is a block of
/// additional header lines (each already terminated with `\r\n`) or empty.
///
/// `head_only` answers a HEAD request (RFC 9110 §9.3.2): the same status line
/// and header fields GET would send — `Content-Length` included, as the length
/// of the body GET *would* carry — and no content. Sending the body anyway
/// desynchronises a keep-alive client, which correctly reads nothing after a
/// HEAD reply and then parses the stray bytes as the next response.
///
/// Header and body go out in a single `write_all`, as before: two writes would
/// change segmentation and invite Nagle/delayed-ACK stalls.
pub(crate) fn write_typed(
    stream: &mut std::net::TcpStream,
    status: u16,
    content_type: &str,
    body: &str,
    extra: &str,
    keep_alive: bool,
    head_only: bool,
) -> std::io::Result<()> {
    let conn = if keep_alive { "keep-alive" } else { "close" };
    let content = if head_only { "" } else { body };
    let response = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: {conn}\r\n{extra}\r\n{content}",
        reason_phrase(status),
        body.len()
    );
    stream.write_all(response.as_bytes())
}

/// JSON response (`Content-Type: application/json`).
pub(crate) fn write_response(
    stream: &mut std::net::TcpStream,
    status: u16,
    body: &str,
    extra: &str,
    keep_alive: bool,
) -> std::io::Result<()> {
    write_typed(
        stream,
        status,
        "application/json",
        body,
        extra,
        keep_alive,
        false,
    )
}

/// Append one access-log record (JSONL, no PII) to the configured file.
/// Fields: ts (Unix epoch ms), method, path (no query string), status, ms, request_id?.
/// Silently ignores write errors (access log is best-effort; never drops the request).
pub(crate) fn append_access_log(
    path: &str,
    method: &str,
    norm_path: &str,
    status: u16,
    ms: u128,
    request_id: Option<&str>,
) {
    let ts = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis())
        .unwrap_or(0);
    let req_id_field = match request_id {
        Some(id) => format!(",\"request_id\":\"{}\"", escape_string(id)),
        None => String::new(),
    };
    let line = format!(
        "{{\"ts\":{ts},\"method\":\"{}\",\"path\":\"{}\",\"status\":{status},\"ms\":{ms}{req_id_field}}}\n",
        escape_string(method),
        escape_string(norm_path),
    );
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = f.write_all(line.as_bytes());
    }
}

pub(crate) fn find_subslice(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    if needle.is_empty() || haystack.len() < needle.len() {
        return None;
    }
    haystack.windows(needle.len()).position(|w| w == needle)
}
