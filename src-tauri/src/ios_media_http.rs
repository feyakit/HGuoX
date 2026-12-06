//! iOS AVFoundation cannot fetch WKWebView custom schemes. Give native video a
//! process-local, capability-protected HTTP endpoint without exposing images or
//! the business API. The listener exists only after the first player asks for it.

use std::io;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tauri::http::{HeaderName, HeaderValue, Response};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Mutex, Semaphore};
use tokio::task::JoinHandle;

const MAX_CONNECTIONS: usize = 64;
const MAX_HEADER_BYTES: usize = 16 * 1024;
const MAX_HEADERS: usize = 64;
/// AVFoundation opens playlist + key + several segments at once; one connection
/// serves them all instead of a fresh TCP handshake per segment.
const MAX_KEEPALIVE_REQUESTS: usize = 256;
const HEADER_TIMEOUT: Duration = Duration::from_secs(5);
const IDLE_TIMEOUT: Duration = Duration::from_secs(20);
const REQUEST_TIMEOUT: Duration = Duration::from_secs(90);

/// Listener limits. Production values are the consts above; tests shrink them
/// so queueing and idle expiry can be observed without a 20s wait.
#[derive(Clone, Copy)]
struct Limits {
    max_connections: usize,
    max_keepalive_requests: usize,
    header_timeout: Duration,
    idle_timeout: Duration,
    request_timeout: Duration,
}

impl Limits {
    const PRODUCTION: Self = Self {
        max_connections: MAX_CONNECTIONS,
        max_keepalive_requests: MAX_KEEPALIVE_REQUESTS,
        header_timeout: HEADER_TIMEOUT,
        idle_timeout: IDLE_TIMEOUT,
        request_timeout: REQUEST_TIMEOUT,
    };
}

static SERVER: Mutex<Option<Running>> = Mutex::const_new(None);

struct Running {
    endpoint: Endpoint,
    task: JoinHandle<()>,
}

#[derive(Clone)]
struct Endpoint {
    host: String,
    capability: String,
    origin: String,
}

impl Endpoint {
    fn new(port: u16) -> Result<Self, String> {
        let mut random = [0_u8; 32];
        getrandom::fill(&mut random).map_err(|_| "生成媒体通道标识失败".to_string())?;
        let capability: String = random.iter().map(|byte| format!("{byte:02x}")).collect();
        let host = format!("127.0.0.1:{port}");
        let origin = format!("http://{host}/{capability}");
        Ok(Self { host, capability, origin })
    }
}

/// A completed listener is replaced on the next call instead of caching its
/// now-unusable address. The mutex also coalesces simultaneous player requests.
pub(crate) async fn origin() -> Result<String, String> {
    let mut state = SERVER.lock().await;
    if let Some(running) = state.as_ref().filter(|running| !running.task.is_finished()) {
        return Ok(running.endpoint.origin.clone());
    }
    let running = start(Handler::Media).await?;
    let origin = running.endpoint.origin.clone();
    *state = Some(running);
    Ok(origin)
}

async fn start(handler: Handler) -> Result<Running, String> {
    start_with(handler, Limits::PRODUCTION).await
}

async fn start_with(handler: Handler, limits: Limits) -> Result<Running, String> {
    let listener = TcpListener::bind((std::net::Ipv4Addr::LOCALHOST, 0)).await
        .map_err(|_| "启动原生媒体通道失败".to_string())?;
    let port = listener.local_addr().map_err(|_| "读取媒体通道地址失败".to_string())?.port();
    let endpoint = Endpoint::new(port)?;
    let task = tokio::spawn(listen(listener, endpoint.clone(), handler, limits));
    Ok(Running { endpoint, task })
}

#[derive(Clone)]
enum Handler {
    Media,
    #[cfg(test)]
    Fixture(Arc<std::sync::atomic::AtomicUsize>),
}

impl Handler {
    async fn response(&self, request: &Request, origin: &str) -> Response<Vec<u8>> {
        match self {
            Self::Media => crate::media::handle(&request.path, &request.query, origin, request.range.as_deref()).await,
            #[cfg(test)]
            Self::Fixture(calls) => {
                calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                let (mime, bytes) = if request.query == "u=playlist" || request.path == "/hls" {
                    ("application/vnd.apple.mpegurl", b"#EXTM3U\n#EXT-X-MEDIA:TYPE=AUDIO,URI=\"audio.m3u8\"\n#EXTINF:4,\nclip.ts\n".as_slice())
                } else if request.query == "u=nested" {
                    // A sub-playlist is often served with an unhelpful MIME type.
                    ("application/octet-stream", b"#EXTM3U\n#EXTINF:4,\nnested.ts\n".as_slice())
                } else {
                    ("video/mp2t", b"0123456789".as_slice())
                };
                crate::media::fixture_response("https://fixture.example/video/master.m3u8", mime, bytes, origin, request.range.as_deref())
            }
        }
    }
}

async fn listen(listener: TcpListener, endpoint: Endpoint, handler: Handler, limits: Limits) {
    let slots = Arc::new(Semaphore::new(limits.max_connections));
    loop {
        // Take the permit before accept so a burst of AVFoundation connections
        // queues in the kernel listen backlog instead of having its accepted
        // socket dropped on the floor (the old `try_acquire` silently closed).
        let Ok(slot) = slots.clone().acquire_owned().await else { break };
        let Ok((stream, peer)) = listener.accept().await else { break };
        if !peer.ip().is_loopback() {
            drop(slot);
            continue;
        }
        let endpoint = endpoint.clone();
        let handler = handler.clone();
        tokio::spawn(async move {
            let _slot = slot;
            // Media responses are small and latency-sensitive: never let Nagle
            // hold a playlist or segment tail.
            let _ = stream.set_nodelay(true);
            let _ = serve(stream, &endpoint, &handler, limits).await;
        });
    }
}

struct Request {
    head: bool,
    path: String,
    query: String,
    range: Option<String>,
    origin: Option<String>,
    keep_alive: bool,
}

fn app_origin(origin: &str) -> bool {
    if matches!(origin, "tauri://localhost" | "http://tauri.localhost" | "https://tauri.localhost") {
        return true;
    }
    // A relaxed upstream network policy never relaxes the loopback boundary.
    cfg!(debug_assertions) && url::Url::parse(origin).is_ok_and(|url| {
        url.scheme() == "http" && url.port() == Some(1420)
            && url.host_str().is_some_and(crate::allowed_dev_host)
            && url.origin().ascii_serialization() == origin
    })
}

fn parse_request(bytes: &[u8], endpoint: &Endpoint) -> Result<Request, u16> {
    let text = std::str::from_utf8(bytes).map_err(|_| 400_u16)?;
    let text = text.strip_suffix("\r\n\r\n").ok_or(400_u16)?;
    let mut lines = text.split("\r\n");
    let mut first = lines.next().ok_or(400_u16)?.split(' ');
    let method = first.next().ok_or(400_u16)?;
    let target = first.next().ok_or(400_u16)?;
    let version = first.next().ok_or(400_u16)?;
    if first.next().is_some() || !matches!(version, "HTTP/1.0" | "HTTP/1.1")
        || !target.starts_with('/') || target.contains('#') || target.bytes().any(|b| b.is_ascii_control())
    {
        return Err(400);
    }
    if !matches!(method, "GET" | "HEAD") { return Err(405); }
    let mut hosts = Vec::new();
    let mut origins = Vec::new();
    let mut ranges = Vec::new();
    let mut if_range = false;
    let mut conn_close = false;
    let mut conn_keep_alive = false;
    for (index, line) in lines.enumerate() {
        if index >= MAX_HEADERS { return Err(431); }
        let (name, value) = line.split_once(':').ok_or(400_u16)?;
        HeaderName::from_bytes(name.as_bytes()).map_err(|_| 400_u16)?;
        let value = value.trim_matches([' ', '\t']);
        HeaderValue::from_str(value).map_err(|_| 400_u16)?;
        if name.eq_ignore_ascii_case("host") { hosts.push(value); }
        if name.eq_ignore_ascii_case("origin") { origins.push(value); }
        if name.eq_ignore_ascii_case("range") { ranges.push(value); }
        if name.eq_ignore_ascii_case("if-range") { if_range = true; }
        if name.eq_ignore_ascii_case("connection") {
            if value.split(',').any(|token| token.trim().eq_ignore_ascii_case("close")) {
                conn_close = true;
            }
            if value.split(',').any(|token| token.trim().eq_ignore_ascii_case("keep-alive")) {
                conn_keep_alive = true;
            }
        }
        if name.eq_ignore_ascii_case("transfer-encoding")
            || (name.eq_ignore_ascii_case("content-length") && value != "0")
        {
            return Err(400);
        }
    }
    if hosts.len() != 1 || hosts[0] != endpoint.host { return Err(403); }
    if origins.len() > 1 || origins.first().is_some_and(|origin| !app_origin(origin)) {
        return Err(403);
    }
    let (path, query) = target.split_once('?').unwrap_or((target, ""));
    let path = path.strip_prefix(&format!("/{}", endpoint.capability)).ok_or(404_u16)?;
    if !matches!(path, "/hls" | "/seg") { return Err(404); }
    let range = if method == "GET" && !if_range && ranges.len() == 1 {
        Some(ranges[0].to_owned())
    } else {
        None
    };
    let keep_alive = if version == "HTTP/1.1" { !conn_close } else { conn_keep_alive && !conn_close };
    Ok(Request {
        head: method == "HEAD", path: path.to_owned(), query: query.to_owned(), range,
        origin: origins.first().map(|origin| (*origin).to_owned()),
        keep_alive,
    })
}

/// Reads one request head into `buf`, then drains exactly those bytes so any
/// pipelined request that arrived in the same read stays for the next round.
/// `Ok(None)` means the peer closed without starting a request.
async fn read_headers(stream: &mut TcpStream, buf: &mut Vec<u8>) -> Result<Option<Vec<u8>>, u16> {
    let mut buffer = [0_u8; 1024];
    loop {
        if let Some(end) = buf.windows(4).position(|part| part == b"\r\n\r\n") {
            let block = buf.drain(..end + 4).collect();
            return Ok(Some(block));
        }
        if buf.len() >= MAX_HEADER_BYTES { return Err(431); }
        let remaining = buffer.len().min(MAX_HEADER_BYTES - buf.len());
        let count = stream.read(&mut buffer[..remaining]).await.map_err(|_| 400_u16)?;
        if count == 0 {
            return if buf.is_empty() { Ok(None) } else { Err(400) };
        }
        buf.extend_from_slice(&buffer[..count]);
    }
}

fn error_response(status: u16) -> Response<Vec<u8>> {
    let message = match status {
        400 => "bad request", 403 => "forbidden", 404 => "not found",
        405 => "method not allowed", 408 => "request timeout", 431 => "headers too large",
        _ => "request failed",
    };
    Response::builder().status(status).header("Content-Type", "text/plain")
        .body(message.as_bytes().to_vec()).expect("fixed HTTP response")
}

async fn serve(mut stream: TcpStream, endpoint: &Endpoint, handler: &Handler, limits: Limits) -> io::Result<()> {
    let mut buf = Vec::with_capacity(2048);
    let started = Instant::now();
    let mut served = 0_usize;
    for req_idx in 0..limits.max_keepalive_requests {
        // The first request keeps the old 5s header deadline; later requests on
        // a reused connection get the longer idle deadline and just close when
        // the player goes quiet.
        let timeout = if req_idx == 0 { limits.header_timeout } else { limits.idle_timeout };
        let read = tokio::time::timeout(timeout, read_headers(&mut stream, &mut buf)).await;
        let headers = match read {
            Ok(Ok(Some(headers))) => headers,
            Ok(Ok(None)) => break,
            Ok(Err(status)) => {
                let head = buf.starts_with(b"HEAD ");
                let _ = write_response(&mut stream, head, None, error_response(status), false).await;
                break;
            }
            Err(_) => {
                if req_idx > 0 && buf.is_empty() { break; }
                let head = buf.starts_with(b"HEAD ");
                let _ = write_response(&mut stream, head, None, error_response(408), false).await;
                break;
            }
        };
        // Even a rejected HEAD carries the corresponding GET length, never a body.
        let head = headers.starts_with(b"HEAD ");
        let request = match parse_request(&headers, endpoint) {
            Ok(request) => request,
            Err(status) => {
                let _ = write_response(&mut stream, head, None, error_response(status), false).await;
                break;
            }
        };
        let keep_alive = request.keep_alive && req_idx + 1 < limits.max_keepalive_requests;
        // One deadline covers media loading and all writes: a slow client cannot
        // hold a permit indefinitely by trickling bytes.
        let write = tokio::time::timeout(limits.request_timeout, async {
            let response = handler.response(&request, &endpoint.origin).await;
            write_response(&mut stream, request.head, request.origin.as_deref(), response, keep_alive).await
        })
        .await;
        match write {
            Ok(Ok(())) => {}
            Ok(Err(err)) => return Err(err),
            Err(_) => {
                let _ = stream.shutdown().await;
                return Ok(());
            }
        }
        served += 1;
        if !keep_alive { break; }
    }
    if served > 1 {
        crate::netlog::net(&format!(
            "[net] iosmedia conn reqs={served} reuse={} ms={}",
            served.saturating_sub(1),
            started.elapsed().as_millis()
        ));
    }
    stream.shutdown().await
}

async fn write_response(
    stream: &mut TcpStream,
    head: bool,
    origin: Option<&str>,
    response: Response<Vec<u8>>,
    keep_alive: bool,
) -> io::Result<()> {
    let (parts, body) = response.into_parts();
    let status = parts.status;
    let mut headers = format!("HTTP/1.1 {} {}\r\nContent-Length: {}\r\n",
        status.as_u16(), status.canonical_reason().unwrap_or("Response"), body.len());
    if keep_alive {
        headers.push_str("Connection: keep-alive\r\nKeep-Alive: timeout=20\r\nCache-Control: no-store\r\n");
    } else {
        headers.push_str("Connection: close\r\nCache-Control: no-store\r\n");
    }
    for (name, value) in &parts.headers {
        if matches!(name.as_str(), "content-length" | "connection" | "keep-alive" | "transfer-encoding" | "cache-control" | "access-control-allow-origin" | "vary") {
            continue;
        }
        if let Ok(value) = value.to_str() {
            headers.push_str(name.as_str());
            headers.push_str(": ");
            headers.push_str(value);
            headers.push_str("\r\n");
        }
    }
    if let Some(origin) = origin {
        headers.push_str("Access-Control-Allow-Origin: ");
        headers.push_str(origin);
        headers.push_str("\r\nVary: Origin\r\n");
    }
    headers.push_str("\r\n");
    stream.write_all(headers.as_bytes()).await?;
    if !head { stream.write_all(&body).await?; }
    if keep_alive {
        stream.flush().await
    } else {
        stream.shutdown().await
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct Fixture {
        running: Running,
        calls: Arc<AtomicUsize>,
    }

    impl Fixture {
        async fn new() -> Self {
            Self::with_limits(Limits::PRODUCTION).await
        }

        async fn with_limits(limits: Limits) -> Self {
            let calls = Arc::new(AtomicUsize::new(0));
            let running = start_with(Handler::Fixture(calls.clone()), limits).await.expect("fixture listener");
            Self { running, calls }
        }

        async fn request(&self, method: &str, route: &str, headers: &str) -> Reply {
            let endpoint = &self.running.endpoint;
            exchange(endpoint, &format!("{method} /{}{route} HTTP/1.1\r\nHost: {}\r\n{headers}\r\n", endpoint.capability, endpoint.host)).await
        }
    }

    impl Drop for Fixture {
        fn drop(&mut self) { self.running.task.abort(); }
    }

    struct Reply {
        status: u16,
        headers: HashMap<String, String>,
        body: Vec<u8>,
    }

    /// Reads exactly one response: head by `\r\n\r\n`, body by `Content-Length`.
    /// Needed for keep-alive, where the socket stays open after the body.
    async fn read_reply(stream: &mut TcpStream, expect_body: bool) -> Reply {
        let mut bytes = Vec::new();
        let mut scratch = [0_u8; 1024];
        /* Headers and a small body usually arrive in the same read, so the bytes
           after \r\n\r\n are kept as the start of the body instead of dropped. */
        let (head, mut body) = loop {
            if let Some(end) = bytes.windows(4).position(|part| part == b"\r\n\r\n") {
                let rest = bytes.split_off(end + 4);
                bytes.truncate(end);
                break (bytes, rest);
            }
            let count = stream.read(&mut scratch).await.expect("read response head");
            assert!(count > 0, "connection closed before HTTP headers");
            bytes.extend_from_slice(&scratch[..count]);
        };
        let text = std::str::from_utf8(&head).unwrap();
        let mut lines = text.split("\r\n");
        let status = lines.next().unwrap().split(' ').nth(1).unwrap().parse().unwrap();
        let headers: HashMap<String, String> = lines.map(|line| {
            let (key, value) = line.split_once(':').unwrap();
            (key.to_ascii_lowercase(), value.trim().to_owned())
        }).collect();
        if expect_body {
            let length: usize = headers.get("content-length").expect("content-length").parse().unwrap();
            assert!(body.len() <= length, "server sent more body than Content-Length");
            let arrived = body.len();
            body.resize(length, 0);
            if arrived < length {
                stream.read_exact(&mut body[arrived..]).await.expect("read response body");
            }
        } else {
            body.clear();
        }
        Reply { status, headers, body }
    }

    async fn exchange(endpoint: &Endpoint, raw: &str) -> Reply {
        let expect_body = !raw.starts_with("HEAD ");
        tokio::time::timeout(Duration::from_secs(3), async {
            let mut stream = TcpStream::connect(&endpoint.host).await.expect("connect fixture");
            stream.write_all(raw.as_bytes()).await.expect("write request");
            read_reply(&mut stream, expect_body).await
        }).await.expect("socket request deadline")
    }

    fn request_line(endpoint: &Endpoint, method: &str, route: &str) -> String {
        format!("{method} /{}{route} HTTP/1.1\r\nHost: {}\r\n\r\n", endpoint.capability, endpoint.host)
    }

    #[tokio::test]
    async fn socket_rejects_bad_capabilities_paths_hosts_and_origins_before_media() {
        let fixture = Fixture::new().await;
        let endpoint = &fixture.running.endpoint;
        for route in ["/img?u=binary", "/other?u=binary", "/seg/extra?u=binary", "/../seg?u=binary"] {
            assert_eq!(fixture.request("GET", route, "").await.status, 404);
        }
        let wrong = format!("GET /wrong/seg?u=binary HTTP/1.1\r\nHost: {}\r\n\r\n", endpoint.host);
        assert_eq!(exchange(endpoint, &wrong).await.status, 404);
        for host in ["localhost:123", "attacker.example", "127.0.0.1"] {
            let request = format!("GET /{}/seg?u=binary HTTP/1.1\r\nHost: {host}\r\n\r\n", endpoint.capability);
            assert_eq!(exchange(endpoint, &request).await.status, 403);
        }
        assert_eq!(fixture.request("GET", "/seg?u=binary", &format!("Host: {}\r\n", endpoint.host)).await.status, 403);
        for headers in ["Origin: https://attacker.example\r\n", "Origin: null\r\n", "Origin: \r\n", "Origin: tauri://localhost\r\nOrigin: tauri://localhost\r\n"] {
            assert_eq!(fixture.request("GET", "/seg?u=binary", headers).await.status, 403);
        }
        assert_eq!(fixture.request("POST", "/seg?u=binary", "").await.status, 405);
        let rejected_head = fixture.request("HEAD", "/other?u=binary", "").await;
        assert_eq!(rejected_head.status, 404);
        assert!(rejected_head.body.is_empty());
        assert_eq!(rejected_head.headers["content-length"], "9");
        assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
        let native = fixture.request("GET", "/seg?u=binary", "").await;
        assert_eq!(native.status, 200);
        assert!(!native.headers.contains_key("access-control-allow-origin"));
        let app = fixture.request("GET", "/seg?u=binary", "Origin: tauri://localhost\r\n").await;
        assert_eq!(app.status, 200);
        assert_eq!(app.headers["access-control-allow-origin"], "tauri://localhost");
    }

    #[tokio::test]
    async fn socket_missing_u_uses_real_media_handler_without_upstream() {
        let running = start(Handler::Media).await.unwrap();
        for method in ["GET", "HEAD"] {
            let endpoint = &running.endpoint;
            let response = exchange(endpoint, &format!("{method} /{}/hls HTTP/1.1\r\nHost: {}\r\n\r\n", endpoint.capability, endpoint.host)).await;
            assert_eq!(response.status, 400);
            assert_eq!(response.headers["content-length"], "9");
            assert_eq!(response.body.as_slice(), if method == "HEAD" { b"".as_slice() } else { b"missing u".as_slice() });
        }
        running.task.abort();
    }

    #[tokio::test]
    async fn socket_range_head_and_conditional_requests_follow_media_semantics() {
        let fixture = Fixture::new().await;
        let partial = fixture.request("GET", "/seg?u=binary", "Range: bytes=2-5\r\n").await;
        assert_eq!(partial.status, 206);
        assert_eq!(partial.body, b"2345");
        assert_eq!(partial.headers["content-range"], "bytes 2-5/10");
        assert_eq!(partial.headers["content-length"], "4");
        for headers in ["Range: bytes=0-1\r\nIf-Range: \"etag\"\r\n", "Range: bytes=0-1\r\nRange: bytes=2-3\r\n", "Range: bytes=0-1,4-5\r\n", "Range: bytes=invalid\r\n"] {
            let full = fixture.request("GET", "/seg?u=binary", headers).await;
            assert_eq!(full.status, 200);
            assert_eq!(full.body, b"0123456789");
            assert!(!full.headers.contains_key("content-range"));
        }
        let head = fixture.request("HEAD", "/seg?u=binary", "Range: bytes=2-5\r\n").await;
        assert_eq!(head.status, 200);
        assert!(head.body.is_empty());
        assert_eq!(head.headers["content-length"], "10");
        assert!(!head.headers.contains_key("content-range"));
        let unsatisfiable = fixture.request("GET", "/seg?u=binary", "Range: bytes=20-\r\n").await;
        assert_eq!(unsatisfiable.status, 416);
        assert!(unsatisfiable.body.is_empty());
        assert_eq!(unsatisfiable.headers["content-range"], "bytes */10");
    }

    #[tokio::test]
    async fn socket_playlists_remain_complete_and_keep_capability_in_nested_urls() {
        let fixture = Fixture::new().await;
        let prefix = format!("{}/seg?u=", fixture.running.endpoint.origin);
        for route in ["/hls?u=playlist", "/seg?u=playlist", "/seg?u=nested"] {
            let full = fixture.request("GET", route, "Range: bytes=0-1\r\n").await;
            assert_eq!(full.status, 200);
            assert!(!full.headers.contains_key("content-range"));
            assert!(!full.headers.contains_key("accept-ranges"));
            let body = std::str::from_utf8(&full.body).unwrap();
            assert!(body.starts_with("#EXTM3U\n"));
            assert!(body.contains(&prefix));
            assert!(!body.contains("URI=\"audio.m3u8\""));
            assert_eq!(full.headers["content-length"], full.body.len().to_string());
            let head = fixture.request("HEAD", route, "Range: bytes=0-1\r\n").await;
            assert_eq!(head.status, 200);
            assert!(head.body.is_empty());
            assert_eq!(head.headers["content-length"], full.headers["content-length"]);
        }
    }

    #[tokio::test]
    async fn socket_rejects_oversized_and_ambiguous_headers() {
        let fixture = Fixture::new().await;
        let endpoint = &fixture.running.endpoint;
        // Hit the limit without leaving unread data that would reset the socket
        // on close and hide its 431 response on some operating systems.
        let mut oversized = format!("GET /{}/seg?u=binary HTTP/1.1\r\nHost: {}\r\nX-Long: ", endpoint.capability, endpoint.host);
        oversized.push_str(&"x".repeat(MAX_HEADER_BYTES - oversized.len()));
        assert_eq!(exchange(endpoint, &oversized).await.status, 431);
        let many = "X-Header: value\r\n".repeat(MAX_HEADERS);
        assert_eq!(fixture.request("GET", "/seg?u=binary", &many).await.status, 431);
        for headers in ["Transfer-Encoding: chunked\r\n", "Content-Length: 1\r\n", "Host : example\r\n", " folded: value\r\n"] {
            assert_eq!(fixture.request("GET", "/seg?u=binary", headers).await.status, 400);
        }
        assert_eq!(fixture.calls.load(Ordering::SeqCst), 0);
    }

    /// AVFoundation probes a playlist and then pulls key + segments; it keeps the
    /// socket. Two requests must be answered on the SAME connection, and an
    /// explicit `Connection: close` must still end it.
    #[tokio::test]
    async fn socket_keep_alive_serves_consecutive_requests_on_one_connection() {
        let fixture = Fixture::new().await;
        let endpoint = &fixture.running.endpoint;
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut stream = TcpStream::connect(&endpoint.host).await.expect("connect fixture");
            for index in 0..3 {
                stream.write_all(request_line(endpoint, "GET", "/seg?u=binary").as_bytes()).await.unwrap();
                let reply = read_reply(&mut stream, true).await;
                assert_eq!(reply.status, 200);
                assert_eq!(reply.body, b"0123456789");
                assert_eq!(reply.headers["connection"], "keep-alive");
                assert_eq!(reply.headers["keep-alive"], "timeout=20");
                assert_eq!(fixture.calls.load(Ordering::SeqCst), index + 1, "same socket, one request at a time");
            }
            let close = format!("GET /{}/seg?u=binary HTTP/1.1\r\nHost: {}\r\nConnection: close\r\n\r\n", endpoint.capability, endpoint.host);
            stream.write_all(close.as_bytes()).await.unwrap();
            let reply = read_reply(&mut stream, true).await;
            assert_eq!(reply.status, 200);
            assert_eq!(reply.headers["connection"], "close");
            let mut rest = Vec::new();
            assert_eq!(stream.read_to_end(&mut rest).await.unwrap(), 0, "server closes after Connection: close");
        }).await.expect("keep-alive deadline");
    }

    /// An idle reused connection is dropped after the idle deadline, not held
    /// until the 90s request deadline.
    #[tokio::test]
    async fn socket_keep_alive_idle_connection_closes_after_idle_timeout() {
        let idle = Duration::from_millis(200);
        let fixture = Fixture::with_limits(Limits { idle_timeout: idle, ..Limits::PRODUCTION }).await;
        let endpoint = &fixture.running.endpoint;
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut stream = TcpStream::connect(&endpoint.host).await.expect("connect fixture");
            stream.write_all(request_line(endpoint, "GET", "/seg?u=binary").as_bytes()).await.unwrap();
            assert_eq!(read_reply(&mut stream, true).await.status, 200);
            let started = Instant::now();
            let mut rest = Vec::new();
            assert_eq!(stream.read_to_end(&mut rest).await.unwrap(), 0, "idle socket closed without a response");
            assert!(started.elapsed() >= idle - Duration::from_millis(50), "closed after {:?}, too early", started.elapsed());
            assert!(started.elapsed() < Duration::from_secs(3), "closed after {:?}, not an idle timeout", started.elapsed());
        }).await.expect("idle deadline");
    }

    /// Over the connection cap the new socket must queue and still be served,
    /// not be closed the way the old `try_acquire` path did.
    #[tokio::test]
    async fn socket_over_capacity_queues_instead_of_dropping_the_connection() {
        let fixture = Fixture::with_limits(Limits { max_connections: 1, ..Limits::PRODUCTION }).await;
        let endpoint = &fixture.running.endpoint;
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut held = TcpStream::connect(&endpoint.host).await.expect("connect holder");
            held.write_all(request_line(endpoint, "GET", "/seg?u=binary").as_bytes()).await.unwrap();
            assert_eq!(read_reply(&mut held, true).await.status, 200);

            // Socket two is accepted by the kernel but has no permit yet.
            let mut queued = TcpStream::connect(&endpoint.host).await.expect("connect queued");
            queued.write_all(request_line(endpoint, "GET", "/seg?u=binary").as_bytes()).await.unwrap();
            assert!(tokio::time::timeout(Duration::from_millis(150), read_reply(&mut queued, true)).await.is_err(),
                "queued request must wait for a free permit");
            assert_eq!(fixture.calls.load(Ordering::SeqCst), 1, "queued request must not reach the handler early");

            drop(held);
            let reply = read_reply(&mut queued, true).await;
            assert_eq!(reply.status, 200);
            assert_eq!(reply.body, b"0123456789");
            assert_eq!(fixture.calls.load(Ordering::SeqCst), 2, "queued request is served, not dropped");
        }).await.expect("queue deadline");
    }

    #[tokio::test]
    async fn origin_is_shared_and_restarts_after_listener_exit() {
        let (first, simultaneous) = tokio::join!(origin(), origin());
        let first = first.unwrap();
        assert_eq!(first, simultaneous.unwrap());
        let old = SERVER.lock().await.take().unwrap();
        assert_eq!(old.endpoint.capability.len(), 64);
        old.task.abort();
        let _ = old.task.await;
        // Keep the finished listener in state to exercise the recovery branch.
        let finished = tokio::spawn(async {});
        while !finished.is_finished() { tokio::task::yield_now().await; }
        *SERVER.lock().await = Some(Running { endpoint: old.endpoint, task: finished });
        let second = origin().await.unwrap();
        assert_ne!(first, second);
        SERVER.lock().await.take().unwrap().task.abort();
    }
}
