//! Bounded HTTP/1.1 header/body/chunked readers, constant-time auth, and request IDs.

use std::fmt::Write as _;
use std::io::{self, BufRead, BufReader, Read, Write};
use std::net::TcpStream;
use std::time::{Duration, Instant};

use serde_json::Value;
use subtle::ConstantTimeEq;

use crate::config::MIN_TOKEN_LEN;

pub(crate) const MAX_BODY_BYTES: usize = 280 * 1024 * 1024;
pub(crate) const MAX_BIN_BODY_BYTES: usize = 600 * 1024 * 1024;
pub(crate) const MAX_HEADER_BYTES: usize = 16 * 1024;
pub(crate) const HEADER_READ_TIMEOUT: Duration = Duration::from_secs(10);
pub(crate) const BODY_READ_TIMEOUT: Duration = Duration::from_secs(30);
pub(crate) const BODY_READ_DEADLINE: Duration = Duration::from_secs(90);
pub(crate) const BIN_BODY_READ_DEADLINE: Duration = Duration::from_secs(600);
pub(crate) const WRITE_TIMEOUT: Duration = Duration::from_secs(30);

const MAX_REQUEST_ID_LEN: usize = 64;

pub(crate) struct ParsedHeaders {
    pub(crate) method: String,
    pub(crate) path: String,
    pub(crate) headers: Vec<(String, String)>,
}

impl ParsedHeaders {
    pub(crate) fn header(&self, name: &str) -> Option<&str> {
        self.headers
            .iter()
            .find(|(k, _)| k.eq_ignore_ascii_case(name))
            .map(|(_, v)| v.as_str())
    }
}

/// Sanitize `X-Request-Id` to `1..=64` chars from `[A-Za-z0-9_-]`, or generate a
/// random 16-char hex correlation ID when absent or empty after sanitization.
pub(crate) fn extract_request_id(parsed: &ParsedHeaders) -> String {
    if let Some(raw) = parsed.header("X-Request-Id") {
        let sanitized: String = raw
            .trim()
            .chars()
            .filter(|c| c.is_ascii_alphanumeric() || *c == '_' || *c == '-')
            .take(MAX_REQUEST_ID_LEN)
            .collect();
        if !sanitized.is_empty() {
            return sanitized;
        }
    }
    random_request_id()
}

pub(crate) fn random_request_id() -> String {
    let mut bytes = [0u8; 8];
    let _ = getrandom::fill(&mut bytes);
    let mut hex = String::with_capacity(16);
    for b in bytes {
        let _ = write!(&mut hex, "{b:02x}");
    }
    hex
}

pub(crate) fn read_http_headers(
    reader: &mut BufReader<TcpStream>,
) -> Result<ParsedHeaders, (u16, String)> {
    let mut total_bytes = 0usize;
    let mut request_line = String::new();
    let mut line_buf = Vec::new();

    // Read request line bounded by MAX_HEADER_BYTES.
    let n = read_line_bounded(reader, &mut line_buf, MAX_HEADER_BYTES)?;
    if n == 0 {
        return Err((400, "empty request".into()));
    }
    total_bytes += n;
    request_line.push_str(
        std::str::from_utf8(&line_buf)
            .map_err(|_| (400, "invalid UTF-8 in request line".to_string()))?
            .trim_end_matches(['\r', '\n']),
    );

    let mut parts = request_line.split_whitespace();
    let Some(method) = parts.next() else {
        return Err((400, "malformed request line".into()));
    };
    let Some(path) = parts.next() else {
        return Err((400, "malformed request line".into()));
    };
    let Some(version) = parts.next() else {
        return Err((400, "malformed request line".into()));
    };
    if !version.starts_with("HTTP/1.") {
        return Err((400, "unsupported HTTP version".into()));
    }

    let mut headers = Vec::new();
    loop {
        line_buf.clear();
        let remaining = MAX_HEADER_BYTES.saturating_sub(total_bytes);
        if remaining == 0 {
            return Err((431, "request headers too large".into()));
        }
        let n = read_line_bounded(reader, &mut line_buf, remaining)?;
        if n == 0 {
            return Err((400, "unexpected EOF while reading headers".into()));
        }
        total_bytes += n;
        let line = std::str::from_utf8(&line_buf)
            .map_err(|_| (400, "invalid UTF-8 in header".to_string()))?
            .trim_end_matches(['\r', '\n']);
        if line.is_empty() {
            break;
        }
        let Some((name, value)) = line.split_once(':') else {
            return Err((400, "malformed HTTP header".into()));
        };
        headers.push((name.trim().to_string(), value.trim().to_string()));
    }

    Ok(ParsedHeaders {
        method: method.to_string(),
        path: path.to_string(),
        headers,
    })
}

fn read_line_bounded<R: BufRead>(
    reader: &mut R,
    buf: &mut Vec<u8>,
    max_bytes: usize,
) -> Result<usize, (u16, String)> {
    let mut read_total = 0usize;
    loop {
        let available = match reader.fill_buf() {
            Ok([]) => return Ok(read_total),
            Ok(data) => data,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err((408, "timed out reading request headers".into()));
            }
            Err(e) => return Err((400, format!("failed to read headers: {e}"))),
        };
        if let Some(pos) = available.iter().position(|&b| b == b'\n') {
            let take = pos + 1;
            if read_total + take > max_bytes {
                return Err((431, "request headers too large".into()));
            }
            buf.extend_from_slice(&available[..take]);
            reader.consume(take);
            return Ok(read_total + take);
        }
        let take = available.len();
        if read_total + take > max_bytes {
            return Err((431, "request headers too large".into()));
        }
        buf.extend_from_slice(available);
        reader.consume(take);
        read_total += take;
    }
}

/// Validate `Transfer-Encoding: chunked` / `Content-Length` BEFORE queue slot admission
/// so missing `Content-Length` (`411`) or oversized/empty bodies (`413`) fail immediately.
pub(crate) fn validate_body_headers(
    parsed: &ParsedHeaders,
    max_bytes: usize,
) -> Result<(), (u16, String)> {
    let is_chunked = parsed
        .header("Transfer-Encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    if is_chunked {
        return Ok(());
    }

    let Some(cl_raw) = parsed.header("Content-Length") else {
        return Err((411, "Content-Length header required".into()));
    };
    let len: usize = cl_raw
        .parse()
        .map_err(|_| (400, "invalid Content-Length".to_string()))?;
    if len == 0 || len > max_bytes {
        return Err((413, "payload too large or empty".into()));
    }
    Ok(())
}

/// Validate binary `POST /run-bin` body headers BEFORE queue slot admission:
/// rejects `Transfer-Encoding: chunked` (`411`) and requires an explicit
/// `Content-Length` in `1..=max_bytes`.
pub(crate) fn validate_bin_body_headers(
    parsed: &ParsedHeaders,
    max_bytes: usize,
) -> Result<u64, (u16, String)> {
    let is_chunked = parsed
        .header("Transfer-Encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));
    if is_chunked {
        return Err((
            411,
            "chunked Transfer-Encoding is not supported on /run-bin; Content-Length required"
                .into(),
        ));
    }

    let Some(cl_raw) = parsed.header("Content-Length") else {
        return Err((411, "Content-Length header required".into()));
    };
    let len: u64 = cl_raw
        .parse()
        .map_err(|_| (400, "invalid Content-Length".to_string()))?;
    if len == 0 || len > max_bytes as u64 {
        return Err((413, "payload too large or empty".into()));
    }
    Ok(len)
}

pub(crate) fn prepare_body_reader(
    reader: &mut BufReader<TcpStream>,
    parsed: &ParsedHeaders,
    read_timeout: Duration,
) -> Result<(), (u16, String)> {
    reader
        .get_ref()
        .set_read_timeout(Some(read_timeout))
        .map_err(|e| (500, format!("set socket read timeout: {e}")))?;

    if parsed
        .header("Expect")
        .is_some_and(|v| v.eq_ignore_ascii_case("100-continue"))
    {
        let _ = reader.get_mut().write_all(b"HTTP/1.1 100 Continue\r\n\r\n");
        let _ = reader.get_mut().flush();
    }
    Ok(())
}

pub(crate) fn read_exact_deadline(
    reader: &mut BufReader<TcpStream>,
    dst: &mut [u8],
    deadline: Instant,
) -> Result<(), (u16, String)> {
    let mut offset = 0usize;
    while offset < dst.len() {
        if Instant::now() >= deadline {
            return Err((408, "timed out reading request body".into()));
        }
        match reader.read(&mut dst[offset..]) {
            Ok(0) => return Err((400, "unexpected EOF while reading request body".into())),
            Ok(n) => offset += n,
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err((408, "timed out reading request body".into()));
            }
            Err(e) => return Err((400, format!("failed to read body: {e}"))),
        }
    }
    Ok(())
}

pub(crate) fn copy_exact_deadline<W: Write>(
    reader: &mut BufReader<TcpStream>,
    writer: &mut W,
    len: u64,
    deadline: Instant,
) -> Result<(), (u16, String)> {
    let mut remaining = len;
    let mut buf = [0u8; 64 * 1024];
    while remaining > 0 {
        if Instant::now() >= deadline {
            return Err((408, "timed out reading request body".into()));
        }
        let want = (remaining as usize).min(buf.len());
        match reader.read(&mut buf[..want]) {
            Ok(0) => return Err((400, "unexpected EOF while reading request body".into())),
            Ok(n) => {
                writer
                    .write_all(&buf[..n])
                    .map_err(|e| (500, format!("write streamed input file: {e}")))?;
                remaining -= n as u64;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err((408, "timed out reading request body".into()));
            }
            Err(e) => return Err((400, format!("failed to read body: {e}"))),
        }
    }
    Ok(())
}

pub(crate) fn read_body_with_timeout(
    reader: &mut BufReader<TcpStream>,
    parsed: &ParsedHeaders,
    read_timeout: Duration,
) -> Result<Vec<u8>, (u16, String)> {
    prepare_body_reader(reader, parsed, read_timeout)?;

    let is_chunked = parsed
        .header("Transfer-Encoding")
        .is_some_and(|v| v.to_ascii_lowercase().contains("chunked"));

    let deadline = Instant::now() + BODY_READ_DEADLINE.max(read_timeout);

    if is_chunked {
        return read_chunked_body(reader, deadline);
    }

    let Some(cl_raw) = parsed.header("Content-Length") else {
        return Err((411, "Content-Length header required".into()));
    };
    let len: usize = cl_raw
        .parse()
        .map_err(|_| (400, "invalid Content-Length".to_string()))?;
    if len == 0 || len > MAX_BODY_BYTES {
        return Err((413, "payload too large or empty".into()));
    }

    let mut body = Vec::with_capacity(len.min(MAX_BODY_BYTES).min(1024 * 1024));
    let mut remaining = len;
    let mut chunk = [0u8; 64 * 1024];
    while remaining > 0 {
        if Instant::now() >= deadline {
            return Err((408, "timed out reading request body".into()));
        }
        let want = remaining.min(chunk.len());
        match reader.read(&mut chunk[..want]) {
            Ok(0) => return Err((400, "unexpected EOF while reading request body".into())),
            Ok(n) => {
                body.extend_from_slice(&chunk[..n]);
                remaining -= n;
            }
            Err(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                ) =>
            {
                return Err((408, "timed out reading request body".into()));
            }
            Err(e) => return Err((400, format!("failed to read body: {e}"))),
        }
    }
    Ok(body)
}

pub(crate) fn read_chunked_body(
    reader: &mut BufReader<TcpStream>,
    deadline: Instant,
) -> Result<Vec<u8>, (u16, String)> {
    let mut body = Vec::new();
    let mut size_line = Vec::new();
    loop {
        if Instant::now() >= deadline {
            return Err((408, "timed out reading request body".into()));
        }
        size_line.clear();
        let n = read_line_bounded(reader, &mut size_line, 128)?;
        if n == 0 {
            return Err((400, "unexpected EOF in chunked body".into()));
        }
        let line = std::str::from_utf8(&size_line)
            .map_err(|_| (400, "invalid chunk size line".to_string()))?
            .trim();
        let hex_part = line.split(';').next().unwrap_or("").trim();
        let chunk_len = usize::from_str_radix(hex_part, 16)
            .map_err(|_| (400, "invalid chunk size".to_string()))?;
        if chunk_len == 0 {
            break;
        }
        if body.len().saturating_add(chunk_len) > MAX_BODY_BYTES {
            return Err((413, "payload too large or empty".into()));
        }
        let mut remaining = chunk_len;
        let mut buf = [0u8; 64 * 1024];
        while remaining > 0 {
            if Instant::now() >= deadline {
                return Err((408, "timed out reading request body".into()));
            }
            let want = remaining.min(buf.len());
            match reader.read(&mut buf[..want]) {
                Ok(0) => return Err((400, "unexpected EOF in chunked body".into())),
                Ok(n) => {
                    body.extend_from_slice(&buf[..n]);
                    remaining -= n;
                }
                Err(e)
                    if matches!(
                        e.kind(),
                        io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
                    ) =>
                {
                    return Err((408, "timed out reading request body".into()));
                }
                Err(e) => return Err((400, format!("failed to read chunked body: {e}"))),
            }
        }
        if Instant::now() >= deadline {
            return Err((408, "timed out reading request body".into()));
        }
        let mut crlf = [0u8; 2];
        if let Err(e) = reader.read_exact(&mut crlf) {
            if matches!(
                e.kind(),
                io::ErrorKind::TimedOut | io::ErrorKind::WouldBlock
            ) {
                return Err((408, "timed out reading request body".into()));
            }
            return Err((400, format!("failed to read chunk terminator: {e}")));
        }
        if crlf != *b"\r\n" {
            return Err((400, "invalid chunk terminator".into()));
        }
    }
    if body.is_empty() {
        return Err((413, "payload too large or empty".into()));
    }
    Ok(body)
}

pub(crate) fn status_reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        408 => "Request Timeout",
        411 => "Length Required",
        413 => "Payload Too Large",
        431 => "Request Header Fields Too Large",
        500 => "Internal Server Error",
        502 => "Bad Gateway",
        503 => "Service Unavailable",
        504 => "Gateway Timeout",
        _ => "Error",
    }
}

pub(crate) fn respond_json(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
    request_id: Option<&str>,
) {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    let req_header = match request_id {
        Some(id) if !id.is_empty() => format!("X-Request-Id: {id}\r\n"),
        _ => String::new(),
    };
    let head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\n{req_header}Connection: close\r\n\r\n",
        status_reason(status),
        bytes.len()
    );
    let _ = stream.write_all(head.as_bytes());
    let _ = stream.write_all(&bytes);
    let _ = stream.flush();
}

/// Non-blocking best-effort JSON response for rejecting overflow connections on the accept loop.
pub(crate) fn respond_json_best_effort(
    stream: &mut TcpStream,
    status: u16,
    body: &Value,
) -> io::Result<()> {
    let bytes = serde_json::to_vec(body).unwrap_or_else(|_| b"{\"ok\":false}".to_vec());
    let mut payload = format!(
        "HTTP/1.1 {status} {}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
        status_reason(status),
        bytes.len()
    )
    .into_bytes();
    payload.extend_from_slice(&bytes);
    let _ = stream.write(&payload)?;
    Ok(())
}

/// Verifies `Authorization: Bearer <token>` using constant-time comparison.
/// Always fails closed if `expected_token` has fewer than [`MIN_TOKEN_LEN`] (16)
/// non-whitespace characters.
pub(crate) fn check_auth(auth_header: Option<&str>, expected_token: &str) -> bool {
    let expected_token = expected_token.trim();
    if expected_token.len() < MIN_TOKEN_LEN {
        return false;
    }
    let Some(actual_str) = auth_header else {
        return false;
    };
    let expected = format!("Bearer {expected_token}");
    let actual = actual_str.as_bytes();
    let expect = expected.as_bytes();
    actual.len() == expect.len() && bool::from(actual.ct_eq(expect))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::thread;

    #[test]
    fn check_auth_fails_closed_for_empty_and_short_tokens() {
        assert!(!check_auth(None, ""));
        assert!(!check_auth(Some("Bearer "), ""));
        assert!(!check_auth(Some("Bearer    "), "   "));
        assert!(!check_auth(Some("Bearer short-token"), "short-token"));
        assert!(!check_auth(
            Some("Bearer 123456789012345"),
            "123456789012345"
        ));
        assert!(check_auth(
            Some("Bearer 1234567890123456"),
            "1234567890123456"
        ));
        assert!(!check_auth(
            Some("Bearer 1234567890123457"),
            "1234567890123456"
        ));
    }

    #[test]
    fn extract_request_id_sanitizes_truncates_and_falls_back() {
        let valid = ParsedHeaders {
            method: "POST".into(),
            path: "/run".into(),
            headers: vec![("x-request-id".into(), "  req_ABC-123  ".into())],
        };
        assert_eq!(extract_request_id(&valid), "req_ABC-123");

        let hostile = ParsedHeaders {
            method: "POST".into(),
            path: "/run".into(),
            headers: vec![("X-Request-Id".into(), "id\r\nEvil: 1 /..!".into())],
        };
        let sanitized = extract_request_id(&hostile);
        assert_eq!(sanitized, "idEvil1");
        assert!(
            sanitized
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b == b'_' || b == b'-')
        );

        let overlong = ParsedHeaders {
            method: "POST".into(),
            path: "/run".into(),
            headers: vec![("X-Request-Id".into(), "a".repeat(128))],
        };
        assert_eq!(extract_request_id(&overlong).len(), 64);

        let empty = ParsedHeaders {
            method: "POST".into(),
            path: "/run".into(),
            headers: vec![("X-Request-Id".into(), "!!!///".into())],
        };
        let fallback = extract_request_id(&empty);
        assert_eq!(fallback.len(), 16);
        assert!(fallback.chars().all(|c| c.is_ascii_hexdigit()));
    }

    #[test]
    fn validate_body_headers_rejects_missing_or_oversized_length() {
        let missing = ParsedHeaders {
            method: "POST".into(),
            path: "/run".into(),
            headers: vec![],
        };
        assert_eq!(
            validate_body_headers(&missing, MAX_BODY_BYTES)
                .unwrap_err()
                .0,
            411
        );

        let zero = ParsedHeaders {
            method: "POST".into(),
            path: "/run".into(),
            headers: vec![("Content-Length".into(), "0".into())],
        };
        assert_eq!(
            validate_body_headers(&zero, MAX_BODY_BYTES).unwrap_err().0,
            413
        );

        let huge = ParsedHeaders {
            method: "POST".into(),
            path: "/run".into(),
            headers: vec![("Content-Length".into(), (MAX_BODY_BYTES + 1).to_string())],
        };
        assert_eq!(
            validate_body_headers(&huge, MAX_BODY_BYTES).unwrap_err().0,
            413
        );

        let chunked = ParsedHeaders {
            method: "POST".into(),
            path: "/run".into(),
            headers: vec![("Transfer-Encoding".into(), "chunked".into())],
        };
        assert!(validate_body_headers(&chunked, MAX_BODY_BYTES).is_ok());

        // /run-bin rejects chunked and supports up to MAX_BIN_BODY_BYTES.
        assert_eq!(
            validate_bin_body_headers(&chunked, MAX_BIN_BODY_BYTES)
                .unwrap_err()
                .0,
            411
        );
        let bin_ok = ParsedHeaders {
            method: "POST".into(),
            path: "/run-bin".into(),
            headers: vec![("Content-Length".into(), MAX_BIN_BODY_BYTES.to_string())],
        };
        assert_eq!(
            validate_bin_body_headers(&bin_ok, MAX_BIN_BODY_BYTES).unwrap(),
            MAX_BIN_BODY_BYTES as u64
        );
        let bin_huge = ParsedHeaders {
            method: "POST".into(),
            path: "/run-bin".into(),
            headers: vec![(
                "Content-Length".into(),
                (MAX_BIN_BODY_BYTES + 1).to_string(),
            )],
        };
        assert_eq!(
            validate_bin_body_headers(&bin_huge, MAX_BIN_BODY_BYTES)
                .unwrap_err()
                .0,
            413
        );
    }

    #[test]
    fn chunked_body_rejects_oversized_header_and_bad_terminator_without_eager_alloc() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let t1 = thread::spawn(move || {
            let mut s = TcpStream::connect(addr).unwrap();
            let _ = s.write_all(b"11800000\r\n");
        });
        let (server_s, _) = listener.accept().unwrap();
        let mut reader = BufReader::new(server_s);
        let err =
            read_chunked_body(&mut reader, Instant::now() + Duration::from_secs(5)).unwrap_err();
        assert_eq!(err.0, 400);
        t1.join().unwrap();

        let t2 = thread::spawn(move || {
            let mut s = TcpStream::connect(addr).unwrap();
            let _ = s.write_all(b"4\r\ntestXX0\r\n\r\n");
        });
        let (server_s2, _) = listener.accept().unwrap();
        let mut reader2 = BufReader::new(server_s2);
        let err2 =
            read_chunked_body(&mut reader2, Instant::now() + Duration::from_secs(5)).unwrap_err();
        assert_eq!(err2.0, 400);
        assert!(err2.1.contains("terminator"));
        t2.join().unwrap();
    }
}
