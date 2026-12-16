//! Zero-dependency raw-`tokio` HTTP/1.1 mock server for wire-level Discord REST and AI
//! provider integration tests.
//!
//! Supports scripted sequential/routing responses, JSON and SSE streaming bodies, chunked
//! request bodies, custom status codes, and full recorded request inspection.

use std::collections::{HashMap, VecDeque};
use std::net::SocketAddr;
use std::sync::{Arc, Mutex};

use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub headers: HashMap<String, String>,
    pub body: Vec<u8>,
}

impl RecordedRequest {
    pub fn body_str(&self) -> String {
        String::from_utf8_lossy(&self.body).into_owned()
    }

    pub fn body_json(&self) -> serde_json::Value {
        serde_json::from_slice(&self.body).unwrap_or(serde_json::Value::Null)
    }
}

#[derive(Debug, Clone)]
pub struct MockResponse {
    pub status: u16,
    pub content_type: String,
    pub body: Vec<u8>,
    pub extra_headers: Vec<(String, String)>,
}

impl MockResponse {
    pub fn json(status: u16, value: serde_json::Value) -> Self {
        Self {
            status,
            content_type: "application/json".to_string(),
            body: serde_json::to_vec(&value).unwrap(),
            extra_headers: Vec::new(),
        }
    }

    pub fn sse(events: &str) -> Self {
        Self {
            status: 200,
            content_type: "text/event-stream".to_string(),
            body: events.as_bytes().to_vec(),
            extra_headers: Vec::new(),
        }
    }

    pub fn empty(status: u16) -> Self {
        Self {
            status,
            content_type: "application/json".to_string(),
            body: Vec::new(),
            extra_headers: Vec::new(),
        }
    }
}

type HandlerFn = Arc<dyn Fn(&RecordedRequest) -> Option<MockResponse> + Send + Sync>;

struct Inner {
    recorded: Mutex<Vec<RecordedRequest>>,
    queued: Mutex<VecDeque<MockResponse>>,
    fallback: Mutex<Option<HandlerFn>>,
}

pub struct MockHttpServer {
    addr: SocketAddr,
    inner: Arc<Inner>,
    task: JoinHandle<()>,
}

impl MockHttpServer {
    pub async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0")
            .await
            .expect("bind loopback MockHttpServer");
        let addr = listener.local_addr().unwrap();
        let inner = Arc::new(Inner {
            recorded: Mutex::new(Vec::new()),
            queued: Mutex::new(VecDeque::new()),
            fallback: Mutex::new(None),
        });
        let inner_bg = Arc::clone(&inner);
        let task = tokio::spawn(async move {
            while let Ok((stream, _)) = listener.accept().await {
                let st = Arc::clone(&inner_bg);
                tokio::spawn(async move {
                    let _ = handle_conn(stream, st).await;
                });
            }
        });
        Self { addr, inner, task }
    }

    pub fn addr(&self) -> SocketAddr {
        self.addr
    }

    pub fn url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn proxy_addr(&self) -> String {
        self.addr.to_string()
    }

    pub fn push_response(&self, resp: MockResponse) {
        self.inner.queued.lock().unwrap().push_back(resp);
    }

    pub fn set_fallback<F>(&self, f: F)
    where
        F: Fn(&RecordedRequest) -> Option<MockResponse> + Send + Sync + 'static,
    {
        *self.inner.fallback.lock().unwrap() = Some(Arc::new(f));
    }

    pub fn recorded(&self) -> Vec<RecordedRequest> {
        self.inner.recorded.lock().unwrap().clone()
    }
}

impl Drop for MockHttpServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

async fn handle_conn(stream: TcpStream, inner: Arc<Inner>) -> std::io::Result<()> {
    let mut reader = BufReader::new(stream);
    let mut request_line = String::new();
    if reader.read_line(&mut request_line).await? == 0 {
        return Ok(());
    }
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("GET").to_string();
    let path = parts.next().unwrap_or("/").to_string();

    let mut headers = HashMap::new();
    let mut content_length: usize = 0;
    let mut chunked = false;
    loop {
        let mut line = String::new();
        if reader.read_line(&mut line).await? == 0 {
            break;
        }
        let trimmed = line.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            break;
        }
        if let Some((k, v)) = trimmed.split_once(':') {
            let key = k.trim().to_ascii_lowercase();
            let val = v.trim().to_string();
            if key == "content-length" {
                content_length = val.parse().unwrap_or(0);
            } else if key == "transfer-encoding" && val.to_ascii_lowercase().contains("chunked") {
                chunked = true;
            }
            headers.insert(key, val);
        }
    }

    let mut body = Vec::new();
    if chunked {
        loop {
            let mut size_line = String::new();
            if reader.read_line(&mut size_line).await? == 0 {
                break;
            }
            let hex = size_line.trim().split(';').next().unwrap_or("0").trim();
            let len = usize::from_str_radix(hex, 16).unwrap_or(0);
            if len == 0 {
                let mut tail = [0u8; 2];
                let _ = reader.read_exact(&mut tail).await;
                break;
            }
            let start = body.len();
            body.resize(start + len, 0);
            reader.read_exact(&mut body[start..]).await?;
            let mut crlf = [0u8; 2];
            reader.read_exact(&mut crlf).await?;
        }
    } else if content_length > 0 {
        body.resize(content_length, 0);
        reader.read_exact(&mut body).await?;
    }

    let req = RecordedRequest {
        method,
        path,
        headers,
        body,
    };
    inner.recorded.lock().unwrap().push(req.clone());

    let resp = inner
        .queued
        .lock()
        .unwrap()
        .pop_front()
        .or_else(|| {
            let fb = inner.fallback.lock().unwrap().clone();
            fb.and_then(|f| f(&req))
        })
        .unwrap_or_else(|| MockResponse::json(200, serde_json::json!({ "ok": true })));

    let mut stream = reader.into_inner();
    let reason = match resp.status {
        200 => "OK",
        201 => "Created",
        204 => "No Content",
        400 => "Bad Request",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        429 => "Too Many Requests",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    };
    let mut head = format!(
        "HTTP/1.1 {} {reason}\r\nContent-Type: {}\r\nContent-Length: {}\r\nConnection: close\r\n",
        resp.status,
        resp.content_type,
        resp.body.len()
    );
    for (k, v) in &resp.extra_headers {
        head.push_str(&format!("{k}: {v}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await?;
    stream.write_all(&resp.body).await?;
    stream.flush().await?;
    Ok(())
}
