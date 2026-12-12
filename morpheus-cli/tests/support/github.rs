//! A deterministic mock of the small GitHub REST surface Morpheus uses.
//!
//! It is a real TCP/HTTP endpoint: the production client talks to it exactly as
//! it talks to api.github.com. Requests are recorded so tests can assert the
//! submitted title/body and authorization header byte-for-byte.

#![allow(dead_code)]

use serde_json::{json, Value};
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Behavior {
    Normal,
    Unauthorized,
    Forbidden,
    /// Accept the connection and close it without an HTTP response.
    CloseConnection,
}

type Request = (String, String, String, Option<Vec<u8>>);

#[derive(Debug, Clone)]
pub struct RecordedRequest {
    pub method: String,
    pub path: String,
    pub authorization: Option<String>,
    pub body: Option<Value>,
}

pub struct FakeGitHub {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<RecordedRequest>>>,
    issues: Arc<Mutex<Vec<Value>>>,
    next_number: Arc<Mutex<u64>>,
    shutdown: Arc<AtomicBool>,
}

impl FakeGitHub {
    pub fn start(behavior: Behavior, initial_issues: Vec<Value>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake github");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let addr = listener.local_addr().expect("fake github addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let issues = Arc::new(Mutex::new(initial_issues));
        let next_number = Arc::new(Mutex::new(100u64));
        let shutdown = Arc::new(AtomicBool::new(false));
        let requests_bg = Arc::clone(&requests);
        let issues_bg = Arc::clone(&issues);
        let next_bg = Arc::clone(&next_number);
        let shutdown_bg = Arc::clone(&shutdown);
        thread::spawn(move || {
            while !shutdown_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let requests = Arc::clone(&requests_bg);
                        let issues = Arc::clone(&issues_bg);
                        let next = Arc::clone(&next_bg);
                        thread::spawn(move || {
                            let _ = serve(stream, behavior, &requests, &issues, &next);
                        });
                    }
                    Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                        thread::sleep(Duration::from_millis(5));
                    }
                    Err(_) => break,
                }
            }
        });
        Self {
            addr,
            requests,
            issues,
            next_number,
            shutdown,
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}", self.addr)
    }

    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.requests
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().map(|guard| guard.len()).unwrap_or(0)
    }

    pub fn wait_for_requests(&self, n: usize, timeout: Duration) -> bool {
        let deadline = Instant::now() + timeout;
        while Instant::now() < deadline {
            if self.request_count() >= n {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.request_count() >= n
    }

    pub fn issues(&self) -> Vec<Value> {
        self.issues
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }
}

impl Drop for FakeGitHub {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        let _ = TcpStream::connect(self.addr);
    }
}

fn serve(
    mut stream: TcpStream,
    behavior: Behavior,
    requests: &Mutex<Vec<RecordedRequest>>,
    issues: &Mutex<Vec<Value>>,
    next_number: &Mutex<u64>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(5)))?;
    let (method, path, headers, body) = match read_request(&mut stream)? {
        Some(value) => value,
        None => return Ok(()),
    };
    let authorization = headers
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .starts_with("authorization:")
                .then(|| {
                    line.split_once(':')
                        .map(|(_, value)| value.trim().to_string())
                        .unwrap_or_default()
                })
        })
        .filter(|value| !value.is_empty());
    let parsed_body = body
        .as_deref()
        .and_then(|bytes| serde_json::from_slice::<Value>(bytes).ok());
    {
        let mut guard = requests.lock().unwrap_or_else(|e| e.into_inner());
        guard.push(RecordedRequest {
            method: method.clone(),
            path: path.clone(),
            authorization: authorization.clone(),
            body: parsed_body.clone(),
        });
    }
    if behavior == Behavior::CloseConnection {
        return Ok(());
    }
    if behavior != Behavior::Normal {
        let (status, message) = match behavior {
            Behavior::Unauthorized => (401, "Bad credentials"),
            Behavior::Forbidden => (403, "Resource not accessible by integration"),
            _ => (500, "unexpected"),
        };
        return respond(
            &mut stream,
            status,
            &json!({"message": message}).to_string(),
        );
    }
    if authorization.is_none() && method != "GET" {
        return respond(
            &mut stream,
            401,
            &json!({"message": "Requires authentication"}).to_string(),
        );
    }

    if method == "GET" && path.starts_with("/repos/") && path.contains("/issues?") {
        let list = issues.lock().map(|guard| guard.clone()).unwrap_or_default();
        return respond(&mut stream, 200, &Value::Array(list).to_string());
    }

    if method == "POST" && path.starts_with("/repos/") && path.ends_with("/issues") {
        let mut guard = next_number.lock().unwrap_or_else(|e| e.into_inner());
        let number = *guard;
        *guard += 1;
        let title = parsed_body
            .as_ref()
            .and_then(|body| body.get("title"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let body = parsed_body
            .as_ref()
            .and_then(|body| body.get("body"))
            .and_then(Value::as_str)
            .unwrap_or("")
            .to_string();
        let issue = json!({
            "number": number,
            "title": title,
            "body": body,
            "state": "open",
            "html_url": format!("http://{}/issues/{number}", "mock.local"),
        });
        issues
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .push(issue.clone());
        return respond(&mut stream, 201, &issue.to_string());
    }

    if method == "POST" && path.starts_with("/repos/") && path.ends_with("/comments") {
        // `/repos/{repo}/issues/{n}/comments`
        let number = path
            .split('/')
            .rev()
            .nth(1)
            .and_then(|value| value.parse::<u64>().ok())
            .unwrap_or(0);
        let comment = json!({
            "id": 1,
            "html_url": format!("http://mock.local/issues/{number}#issuecomment-1"),
        });
        return respond(&mut stream, 201, &comment.to_string());
    }

    respond(
        &mut stream,
        404,
        &json!({"message": "Not Found"}).to_string(),
    )
}

fn respond(stream: &mut TcpStream, status: u16, body: &str) -> std::io::Result<()> {
    let reason = match status {
        200 => "OK",
        201 => "Created",
        401 => "Unauthorized",
        403 => "Forbidden",
        404 => "Not Found",
        _ => "Error",
    };
    write!(
        stream,
        "HTTP/1.1 {status} {reason}\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
        body.len()
    )?;
    stream.flush()
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Request>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|window| window == b"\r\n\r\n") {
            break pos;
        }
        if buf.len() > 1024 * 1024 {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidData,
                "oversized request headers",
            ));
        }
    };
    let headers = String::from_utf8_lossy(&buf[..header_end]).into_owned();
    let mut lines = headers.lines();
    let request_line = lines.next().unwrap_or("");
    let mut parts = request_line.split_whitespace();
    let method = parts.next().unwrap_or("").to_string();
    let path = parts.next().unwrap_or("").to_string();
    let length = headers
        .lines()
        .find_map(|line| {
            line.to_ascii_lowercase()
                .strip_prefix("content-length:")
                .and_then(|value| value.trim().parse::<usize>().ok())
        })
        .unwrap_or(0);
    let start = header_end + 4;
    while buf.len() < start + length {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            break;
        }
        buf.extend_from_slice(&chunk[..read]);
    }
    let body = (length > 0).then(|| buf[start..(start + length).min(buf.len())].to_vec());
    Ok(Some((method, path, headers, body)))
}
