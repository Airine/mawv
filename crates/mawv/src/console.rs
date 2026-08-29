//! Local, read-only web console for MAWV mission visualization and audit.
//!
//! The console is a minimal HTTP/1.1 server built on `std` only. Static assets
//! are embedded with `include_str!`, so the binary is self-contained and no
//! Node build chain or filesystem routing is involved. All state access goes
//! through the injected [`ApiHandler`], which the coordinator wires to the
//! `mawv.v1` RPC surface (`audit.snapshot`, `audit.events`, `audit.verify`,
//! `audit.export`). The mission is fixed by [`serve`] and can never be
//! overridden by the browser.
//!
//! Handler contract (params always contain `"mission": <mission>`):
//! - `audit.snapshot` with `{}` -> mission/agents/views/activations/runtime/chain.
//! - `audit.events` with optional `kind`, `before_sequence`, `limit` ->
//!   `{ events: [...], ... }` ordered by descending sequence.
//! - `audit.verify` with `{}` -> hash-chain verification summary.
//! - `audit.export` with `{}` -> full audit export document.
//!
//! The handler returns the RPC `result` payload; errors are surfaced to the
//! browser as JSON `{ "ok": false, "error": { code, message } }`.

use serde_json::{Value, json};
use std::{
    io::{Read, Write},
    net::{SocketAddr, TcpListener, TcpStream},
    sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    },
    time::Duration,
};

/// Read-only bridge into the audit RPC surface: `(method, params) -> result`.
pub type ApiHandler = Arc<dyn Fn(&str, Value) -> Result<Value, String> + Send + Sync>;

const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_REQUEST_LINE: usize = 2048;
const MAX_EVENTS_LIMIT: u64 = 500;
const DEFAULT_EVENTS_LIMIT: u64 = 100;
const MAX_KIND_LEN: usize = 128;
const IO_TIMEOUT: Duration = Duration::from_secs(15);
const MAX_CONNECTIONS: usize = 32;

const INDEX_HTML: &str = include_str!("../assets/index.html");
const STYLES_CSS: &str = include_str!("../assets/styles.css");
const APP_JS: &str = include_str!("../assets/app.js");

/// Serve the console until the listener fails. Blocks the calling thread;
/// the coordinator is expected to spawn it on a dedicated thread.
pub fn serve(bind: SocketAddr, mission: String, handler: ApiHandler) -> Result<(), String> {
    ensure_loopback(&bind)?;
    let listener =
        TcpListener::bind(bind).map_err(|error| format!("cannot bind {bind}: {error}"))?;
    let active = Arc::new(AtomicUsize::new(0));
    for stream in listener.incoming() {
        match stream {
            Ok(stream) => {
                let Some(guard) = try_acquire(&active) else {
                    respond_busy(stream);
                    continue;
                };
                let mission = mission.clone();
                let handler = Arc::clone(&handler);
                std::thread::spawn(move || {
                    let _guard = guard;
                    let _ = handle_connection(stream, &mission, &handler);
                });
            }
            Err(error) => return Err(format!("accept failed: {error}")),
        }
    }
    Ok(())
}

/// Connection slot guard: at most `MAX_CONNECTIONS` in-flight connections, so
/// a local client cannot exhaust threads or file descriptors.
struct ConnectionGuard(Arc<AtomicUsize>);

impl Drop for ConnectionGuard {
    fn drop(&mut self) {
        self.0.fetch_sub(1, Ordering::SeqCst);
    }
}

fn try_acquire(active: &Arc<AtomicUsize>) -> Option<ConnectionGuard> {
    let in_flight = active.fetch_add(1, Ordering::SeqCst);
    if in_flight >= MAX_CONNECTIONS {
        active.fetch_sub(1, Ordering::SeqCst);
        None
    } else {
        Some(ConnectionGuard(Arc::clone(active)))
    }
}

fn respond_busy(mut stream: TcpStream) {
    respond_error(
        &mut stream,
        &HttpError::new(
            503,
            "Service Unavailable",
            format!("too many concurrent connections (max {MAX_CONNECTIONS})"),
        ),
        false,
    );
}

fn ensure_loopback(bind: &SocketAddr) -> Result<(), String> {
    if bind.ip().is_loopback() {
        Ok(())
    } else {
        Err(format!(
            "console only binds to loopback addresses, refused {bind}"
        ))
    }
}

#[derive(Debug)]
struct HttpRequest {
    method: String,
    path: String,
    query: Vec<(String, String)>,
}

#[derive(Debug)]
struct HttpError {
    status: u16,
    reason: &'static str,
    message: String,
}

impl HttpError {
    fn new(status: u16, reason: &'static str, message: impl Into<String>) -> Self {
        Self {
            status,
            reason,
            message: message.into(),
        }
    }
}

fn handle_connection(
    mut stream: TcpStream,
    mission: &str,
    handler: &ApiHandler,
) -> Result<(), String> {
    stream
        .set_read_timeout(Some(IO_TIMEOUT))
        .map_err(|error| error.to_string())?;
    stream
        .set_write_timeout(Some(IO_TIMEOUT))
        .map_err(|error| error.to_string())?;
    let head = match read_head(&mut stream) {
        Ok(head) => head,
        Err(error) => {
            respond_error(&mut stream, &error, false);
            return Ok(());
        }
    };
    match parse_request(&head) {
        Ok(request) => dispatch(&mut stream, &request, mission, handler),
        Err(error) => respond_error(&mut stream, &error, false),
    }
    Ok(())
}

/// Read until the end of the header block, enforcing a hard size cap. Request
/// bodies are never read: only GET/HEAD are accepted and the connection is
/// closed after the response.
fn read_head(stream: &mut TcpStream) -> Result<String, HttpError> {
    let mut buffer = Vec::with_capacity(2048);
    let mut chunk = [0u8; 2048];
    loop {
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
        if buffer.len() > MAX_HEADER_BYTES {
            return Err(HttpError::new(
                431,
                "Request Header Fields Too Large",
                "header block exceeds 16 KiB",
            ));
        }
        let read = stream.read(&mut chunk).map_err(|error| {
            HttpError::new(400, "Bad Request", format!("cannot read request: {error}"))
        })?;
        if read == 0 {
            return Err(HttpError::new(
                400,
                "Bad Request",
                "connection closed early",
            ));
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
    String::from_utf8(buffer)
        .map_err(|_| HttpError::new(400, "Bad Request", "request head is not valid UTF-8"))
}

fn parse_request(head: &str) -> Result<HttpRequest, HttpError> {
    let mut lines = head.split("\r\n");
    let request_line = lines.next().unwrap_or_default();
    if request_line.len() > MAX_REQUEST_LINE {
        return Err(HttpError::new(
            414,
            "URI Too Long",
            "request line is too long",
        ));
    }
    let mut parts = request_line.split_whitespace();
    let method = parts
        .next()
        .ok_or_else(|| HttpError::new(400, "Bad Request", "missing method"))?
        .to_owned();
    let target = parts
        .next()
        .ok_or_else(|| HttpError::new(400, "Bad Request", "missing target"))?;
    let version = parts
        .next()
        .ok_or_else(|| HttpError::new(400, "Bad Request", "missing HTTP version"))?;
    if !matches!(version, "HTTP/1.0" | "HTTP/1.1") {
        return Err(HttpError::new(
            505,
            "HTTP Version Not Supported",
            "only HTTP/1.0 and HTTP/1.1 are accepted",
        ));
    }
    if parts.next().is_some() {
        return Err(HttpError::new(400, "Bad Request", "malformed request line"));
    }
    if !method_allowed(&method) {
        return Err(HttpError::new(
            405,
            "Method Not Allowed",
            format!("{method} is not allowed; the console is read-only (GET/HEAD)"),
        ));
    }
    let (path, raw_query) = match target.split_once('?') {
        Some((path, query)) => (path, query),
        None => (target, ""),
    };
    if !path.starts_with('/') || path.contains("..") || path.contains('\\') || path.contains('\0') {
        return Err(HttpError::new(400, "Bad Request", "unsafe path"));
    }
    let mut host = None;
    for line in lines.take_while(|line| !line.is_empty()) {
        let (name, value) = line
            .split_once(':')
            .ok_or_else(|| HttpError::new(400, "Bad Request", "malformed header line"))?;
        if name.eq_ignore_ascii_case("host") && host.replace(value.trim()).is_some() {
            return Err(HttpError::new(
                400,
                "Bad Request",
                "multiple Host headers are not allowed",
            ));
        }
    }
    let host = host.ok_or_else(|| HttpError::new(400, "Bad Request", "missing Host header"))?;
    if !host_allowed(host) {
        return Err(HttpError::new(
            403,
            "Forbidden",
            "Host is not an allowed loopback authority",
        ));
    }
    Ok(HttpRequest {
        method,
        path: path.to_owned(),
        query: parse_query(raw_query),
    })
}

/// A loopback bind alone does not stop DNS rebinding. Browsers must address
/// the console through a literal loopback authority or `localhost`; arbitrary
/// hostnames are rejected before static assets or audit data are served.
fn host_allowed(authority: &str) -> bool {
    let (host, port) = if let Some(rest) = authority.strip_prefix('[') {
        let Some(close) = rest.find(']') else {
            return false;
        };
        let host = &authority[..close + 2];
        let suffix = &authority[close + 2..];
        let port = if suffix.is_empty() {
            None
        } else if let Some(port) = suffix.strip_prefix(':') {
            Some(port)
        } else {
            return false;
        };
        (host, port)
    } else if let Some((host, port)) = authority.rsplit_once(':') {
        if host.contains(':') {
            return false;
        }
        (host, Some(port))
    } else {
        (authority, None)
    };
    if port.is_some_and(|port| port.is_empty() || port.parse::<u16>().is_err()) {
        return false;
    }
    host.eq_ignore_ascii_case("localhost") || host == "127.0.0.1" || host == "[::1]"
}

fn method_allowed(method: &str) -> bool {
    matches!(method, "GET" | "HEAD")
}

fn parse_query(raw: &str) -> Vec<(String, String)> {
    raw.split('&')
        .filter(|pair| !pair.is_empty())
        .filter_map(|pair| {
            let (key, value) = match pair.split_once('=') {
                Some((key, value)) => (key, value),
                None => (pair, ""),
            };
            Some((percent_decode(key)?, percent_decode(value)?))
        })
        .collect()
}

fn percent_decode(raw: &str) -> Option<String> {
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut index = 0;
    while index < bytes.len() {
        match bytes[index] {
            b'+' => {
                out.push(b' ');
                index += 1;
            }
            b'%' if index + 2 < bytes.len() => {
                let hex = std::str::from_utf8(&bytes[index + 1..index + 3]).ok()?;
                out.push(u8::from_str_radix(hex, 16).ok()?);
                index += 3;
            }
            byte => {
                out.push(byte);
                index += 1;
            }
        }
    }
    String::from_utf8(out).ok()
}

fn query_value<'a>(query: &'a [(String, String)], key: &str) -> Option<&'a str> {
    query
        .iter()
        .find(|(name, _)| name == key)
        .map(|(_, value)| value.as_str())
}

fn dispatch(stream: &mut TcpStream, request: &HttpRequest, mission: &str, handler: &ApiHandler) {
    let head_only = request.method == "HEAD";
    match request.path.as_str() {
        "/" | "/index.html" => {
            respond_asset(stream, "text/html; charset=utf-8", INDEX_HTML, head_only)
        }
        "/styles.css" => respond_asset(stream, "text/css; charset=utf-8", STYLES_CSS, head_only),
        "/app.js" => respond_asset(
            stream,
            "application/javascript; charset=utf-8",
            APP_JS,
            head_only,
        ),
        "/api/snapshot" => respond_api(
            stream,
            handler,
            "audit.snapshot",
            base_params(mission),
            head_only,
        ),
        "/api/verify" => respond_api(
            stream,
            handler,
            "audit.verify",
            base_params(mission),
            head_only,
        ),
        "/api/export" => respond_api(
            stream,
            handler,
            "audit.export",
            base_params(mission),
            head_only,
        ),
        "/api/events" => match events_params(mission, &request.query) {
            Ok(params) => respond_api(stream, handler, "audit.events", params, head_only),
            Err(error) => respond_error(stream, &error, head_only),
        },
        _ => respond_error(
            stream,
            &HttpError::new(404, "Not Found", format!("no route for {}", request.path)),
            head_only,
        ),
    }
}

/// Params shared by every audit call. The mission is injected here and any
/// `mission` query parameter from the browser is ignored by construction.
fn base_params(mission: &str) -> Value {
    json!({ "mission": mission })
}

fn events_params(mission: &str, query: &[(String, String)]) -> Result<Value, HttpError> {
    let mut params = base_params(mission);
    if let Some(kind) = query_value(query, "kind") {
        let kind = kind.trim();
        if !kind.is_empty() {
            if kind.len() > MAX_KIND_LEN {
                return Err(HttpError::new(
                    400,
                    "Bad Request",
                    "kind filter is too long",
                ));
            }
            params["kind"] = Value::String(kind.to_owned());
        }
    }
    if let Some(raw) = query_value(query, "before_sequence") {
        if !raw.is_empty() {
            let sequence: u64 = raw.parse().map_err(|_| {
                HttpError::new(
                    400,
                    "Bad Request",
                    "before_sequence must be an unsigned integer",
                )
            })?;
            params["before_sequence"] = Value::from(sequence);
        }
    }
    let limit = match query_value(query, "limit") {
        Some(raw) if !raw.is_empty() => raw
            .parse::<u64>()
            .map_err(|_| HttpError::new(400, "Bad Request", "limit must be an unsigned integer"))?,
        _ => DEFAULT_EVENTS_LIMIT,
    };
    if limit == 0 {
        return Err(HttpError::new(
            400,
            "Bad Request",
            "limit must be at least 1",
        ));
    }
    params["limit"] = Value::from(limit.min(MAX_EVENTS_LIMIT));
    Ok(params)
}

fn respond_asset(stream: &mut TcpStream, content_type: &str, body: &str, head_only: bool) {
    write_response(stream, 200, "OK", content_type, body.as_bytes(), head_only);
}

fn respond_api(
    stream: &mut TcpStream,
    handler: &ApiHandler,
    method: &str,
    params: Value,
    head_only: bool,
) {
    match handler(method, params) {
        Ok(result) => {
            let body = json!({ "ok": true, "result": result }).to_string();
            write_response(
                stream,
                200,
                "OK",
                "application/json; charset=utf-8",
                body.as_bytes(),
                head_only,
            );
        }
        Err(_) => respond_error(
            stream,
            &HttpError::new(
                502,
                "Bad Gateway",
                format!("{method} is temporarily unavailable"),
            ),
            head_only,
        ),
    }
}

fn respond_error(stream: &mut TcpStream, error: &HttpError, head_only: bool) {
    let code = error.reason.to_ascii_lowercase().replace([' ', '/'], "_");
    let body = json!({
        "ok": false,
        "error": { "code": code, "message": error.message }
    })
    .to_string();
    write_response(
        stream,
        error.status,
        error.reason,
        "application/json; charset=utf-8",
        body.as_bytes(),
        head_only,
    );
}

fn write_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    content_type: &str,
    body: &[u8],
    head_only: bool,
) {
    let headers = format!(
        "HTTP/1.1 {status} {reason}\r\n\
         Content-Type: {content_type}\r\n\
         Content-Length: {}\r\n\
         Cache-Control: no-store\r\n\
         X-Content-Type-Options: nosniff\r\n\
         X-Frame-Options: DENY\r\n\
         Referrer-Policy: no-referrer\r\n\
         Content-Security-Policy: default-src 'none'; script-src 'self'; style-src 'self'; \
         img-src 'self' data:; connect-src 'self'; base-uri 'none'; form-action 'none'; \
         frame-ancestors 'none'\r\n\
         Connection: close\r\n\
         \r\n",
        body.len()
    );
    let _ = stream.write_all(headers.as_bytes());
    if !head_only {
        let _ = stream.write_all(body);
    }
    let _ = stream.flush();
}

#[cfg(test)]
mod tests {
    //! These tests cover the HTTP parser, loopback guard, read-only routing and
    //! mission injection. They compile once the coordinator adds `mod console;`
    //! to `main.rs`; until then they can be exercised by including this file
    //! from a scratch crate. Run with `cargo test -p mawv console` after wiring.
    use super::*;
    use std::io::{BufRead, BufReader};
    use std::net::Ipv4Addr;

    fn test_handler(log: Arc<std::sync::Mutex<Vec<(String, Value)>>>) -> ApiHandler {
        Arc::new(move |method: &str, params: Value| {
            log.lock()
                .unwrap()
                .push((method.to_owned(), params.clone()));
            Ok(json!({ "echo": method, "params": params }))
        })
    }

    #[test]
    fn rejects_non_loopback_bind() {
        let handler = test_handler(Default::default());
        let any = SocketAddr::from((Ipv4Addr::UNSPECIFIED, 8080));
        let error = serve(any, "m".into(), handler).unwrap_err();
        assert!(error.contains("loopback"));
        let lan = SocketAddr::from((Ipv4Addr::new(192, 168, 1, 10), 8080));
        let handler = test_handler(Default::default());
        assert!(serve(lan, "m".into(), handler).is_err());
    }

    #[test]
    fn accepts_loopback_guard() {
        let v4 = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        assert!(ensure_loopback(&v4).is_ok());
        let v6 = SocketAddr::new("::1".parse().unwrap(), 0);
        assert!(ensure_loopback(&v6).is_ok());
    }

    #[test]
    fn parses_get_with_query() {
        let request = parse_request(
            "GET /api/events?kind=agent.checkpoint&limit=25 HTTP/1.1\r\nHost: localhost\r\n\r\n",
        )
        .unwrap();
        assert_eq!(request.method, "GET");
        assert_eq!(request.path, "/api/events");
        assert_eq!(
            query_value(&request.query, "kind"),
            Some("agent.checkpoint")
        );
        assert_eq!(query_value(&request.query, "limit"), Some("25"));
    }

    #[test]
    fn rejects_missing_or_untrusted_host_and_accepts_loopback_authorities() {
        let missing = parse_request("GET / HTTP/1.1\r\n\r\n").unwrap_err();
        assert_eq!(missing.status, 400);
        for host in [
            "example.com",
            "localhost.example.com",
            "127.0.0.1.example.com",
            "[::1].example.com",
            "localhost:not-a-port",
        ] {
            let head = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
            assert_eq!(parse_request(&head).unwrap_err().status, 403, "{host}");
        }
        for host in [
            "localhost",
            "localhost:4780",
            "127.0.0.1",
            "127.0.0.1:4780",
            "[::1]",
            "[::1]:4780",
        ] {
            let head = format!("GET / HTTP/1.1\r\nHost: {host}\r\n\r\n");
            assert!(parse_request(&head).is_ok(), "{host}");
        }
    }

    #[test]
    fn rejects_mutation_methods() {
        for method in ["POST", "PUT", "DELETE", "PATCH"] {
            let head = format!("{method} /api/snapshot HTTP/1.1\r\n\r\n");
            let error = parse_request(&head).unwrap_err();
            assert_eq!(error.status, 405, "{method} must be rejected");
        }
    }

    #[test]
    fn rejects_unsafe_paths() {
        for target in [
            "/../etc/passwd",
            "/assets/../../secret",
            "\\\\share",
            "not-absolute",
        ] {
            let head = format!("GET {target} HTTP/1.1\r\n\r\n");
            assert!(parse_request(&head).is_err(), "{target} must be rejected");
        }
    }

    #[test]
    fn percent_decodes_query_values() {
        let query = parse_query("kind=view.activate&note=hello%20world+%2B");
        assert_eq!(query_value(&query, "note"), Some("hello world +"));
    }

    #[test]
    fn events_params_inject_mission_and_clamp_limit() {
        let query = parse_query("limit=99999&before_sequence=42&kind=merge");
        let params = events_params("mission-1", &query).unwrap();
        assert_eq!(params["mission"], json!("mission-1"));
        assert_eq!(params["limit"], json!(MAX_EVENTS_LIMIT));
        assert_eq!(params["before_sequence"], json!(42));
        assert_eq!(params["kind"], json!("merge"));
    }

    #[test]
    fn events_params_default_limit() {
        let params = events_params("m", &[]).unwrap();
        assert_eq!(params["limit"], json!(DEFAULT_EVENTS_LIMIT));
    }

    #[test]
    fn events_params_reject_bad_numbers() {
        let bad_limit = parse_query("limit=abc");
        assert_eq!(events_params("m", &bad_limit).unwrap_err().status, 400);
        let zero = parse_query("limit=0");
        assert_eq!(events_params("m", &zero).unwrap_err().status, 400);
        let bad_seq = parse_query("before_sequence=-3");
        assert_eq!(events_params("m", &bad_seq).unwrap_err().status, 400);
    }

    #[test]
    fn browser_cannot_override_mission() {
        let query = parse_query("mission=evil&limit=5");
        let params = events_params("real-mission", &query).unwrap();
        assert_eq!(params["mission"], json!("real-mission"));
    }

    /// Full-stack check over a real loopback socket pair: routing, mission
    /// injection, JSON envelope, security headers and HEAD semantics.
    #[test]
    fn serves_api_and_static_over_tcp() {
        let log: Arc<std::sync::Mutex<Vec<(String, Value)>>> = Default::default();
        let handler = test_handler(Arc::clone(&log));
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, "mission-x", &handler).unwrap();
        });

        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"GET /api/snapshot HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut reader = BufReader::new(client);
        let mut status = String::new();
        reader.read_line(&mut status).unwrap();
        assert!(status.contains("200"), "unexpected status: {status}");
        let mut content_length = None;
        let mut saw_no_store = false;
        let mut saw_nosniff = false;
        let mut saw_csp = false;
        let mut saw_frame_deny = false;
        loop {
            let mut line = String::new();
            reader.read_line(&mut line).unwrap();
            let line = line.trim();
            if line.is_empty() {
                break;
            }
            if let Some(value) = line.strip_prefix("Content-Length: ") {
                content_length = value.parse::<usize>().ok();
            }
            saw_no_store |= line == "Cache-Control: no-store";
            saw_nosniff |= line == "X-Content-Type-Options: nosniff";
            saw_csp |= line.starts_with("Content-Security-Policy:");
            saw_frame_deny |= line == "X-Frame-Options: DENY";
        }
        assert!(saw_no_store && saw_nosniff && saw_csp && saw_frame_deny);
        let mut body = vec![0u8; content_length.expect("content length")];
        reader.read_exact(&mut body).unwrap();
        let body: Value = serde_json::from_slice(&body).unwrap();
        assert_eq!(body["ok"], json!(true));
        assert_eq!(body["result"]["echo"], json!("audit.snapshot"));
        assert_eq!(body["result"]["params"]["mission"], json!("mission-x"));
        server.join().unwrap();
        let calls = log.lock().unwrap();
        assert_eq!(calls.len(), 1);
        assert_eq!(calls[0].0, "audit.snapshot");
    }

    #[test]
    fn head_omits_body() {
        let handler = test_handler(Default::default());
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, "m", &handler).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"HEAD /styles.css HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        let text = String::from_utf8(response).unwrap();
        let (head, body) = text.split_once("\r\n\r\n").unwrap();
        assert!(head.contains("200 OK"));
        assert!(head.contains("Content-Type: text/css"));
        assert!(body.is_empty(), "HEAD must not carry a body");
        server.join().unwrap();
    }

    #[test]
    fn connection_slots_are_capped() {
        let active = Arc::new(AtomicUsize::new(0));
        let mut guards = Vec::new();
        for _ in 0..MAX_CONNECTIONS {
            guards.push(try_acquire(&active).expect("slot available"));
        }
        assert!(
            try_acquire(&active).is_none(),
            "connection beyond MAX_CONNECTIONS must be refused (503)"
        );
        drop(guards.pop());
        let reused = try_acquire(&active).expect("freed slot can be reused");
        assert_eq!(active.load(Ordering::SeqCst), MAX_CONNECTIONS);
        drop(reused);
        assert_eq!(active.load(Ordering::SeqCst), MAX_CONNECTIONS - 1);
    }

    #[test]
    fn errors_are_json() {
        let handler = test_handler(Default::default());
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, "m", &handler).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"GET /nope HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut response = Vec::new();
        client.read_to_end(&mut response).unwrap();
        let text = String::from_utf8(response).unwrap();
        assert!(text.starts_with("HTTP/1.1 404"));
        let body = text.split_once("\r\n\r\n").unwrap().1;
        let body: Value = serde_json::from_str(body).unwrap();
        assert_eq!(body["ok"], json!(false));
        assert!(body["error"]["message"].as_str().unwrap().contains("/nope"));
        server.join().unwrap();
    }

    #[test]
    fn backend_error_details_are_not_returned_to_the_browser() {
        let handler: ApiHandler = Arc::new(|_, _| {
            Err("cannot read /var/lib/mawv/private/validation.log capability=secret".into())
        });
        let listener = TcpListener::bind(SocketAddr::from((Ipv4Addr::LOCALHOST, 0))).unwrap();
        let addr = listener.local_addr().unwrap();
        let server = std::thread::spawn(move || {
            let (stream, _) = listener.accept().unwrap();
            handle_connection(stream, "m", &handler).unwrap();
        });
        let mut client = TcpStream::connect(addr).unwrap();
        client
            .write_all(b"GET /api/export HTTP/1.1\r\nHost: localhost\r\n\r\n")
            .unwrap();
        let mut response = String::new();
        client.read_to_string(&mut response).unwrap();
        assert!(response.starts_with("HTTP/1.1 502"));
        assert!(response.contains("audit.export is temporarily unavailable"));
        assert!(!response.contains("/var/lib/mawv"));
        assert!(!response.contains("capability=secret"));
        server.join().unwrap();
    }
}
