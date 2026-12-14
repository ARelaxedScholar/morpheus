//! Deterministic, controllable OpenAI-compatible provider over a real TCP
//! socket.
//!
//! The production `HttpProvider` talks to this exactly as it talks to a vendor
//! endpoint: real HTTP, real chunked-less SSE, real request bodies. Tests can
//! script deltas, tool calls, delays, usage, malformed events and interrupted
//! streams, and can inspect every request the product actually sent.

use serde_json::{json, Value};
use std::collections::BTreeMap;
use std::io::{Read, Write};
use std::net::{SocketAddr, TcpListener, TcpStream};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::Duration;

/// One scripted wire write.
#[derive(Debug, Clone)]
pub enum Chunk {
    /// Sleep before the next write. Lets a test observe live streaming.
    Delay(Duration),
    /// Timestamp the next SSE write without estimating the provider delay.
    Timestamp(std::sync::mpsc::Sender<std::time::Instant>),
    Text(String),
    ToolCall {
        id: String,
        name: String,
        arguments: Value,
    },
    Finish(&'static str),
    Usage {
        input: u64,
        output: u64,
    },
    /// Terminate the SSE body cleanly.
    Done,
    /// Write an arbitrary (possibly malformed) raw payload.
    Raw(String),
    /// Close the connection without `[DONE]`.
    Abort,
}

impl Chunk {
    pub fn text(text: impl Into<String>) -> Self {
        Self::Text(text.into())
    }
}

pub type Handler = dyn Fn(&Value, usize) -> Vec<Chunk> + Send + Sync + 'static;

pub struct FakeProvider {
    addr: SocketAddr,
    requests: Arc<Mutex<Vec<Value>>>,
    shutdown: Arc<AtomicBool>,
}

impl FakeProvider {
    pub fn start(handler: impl Fn(&Value, usize) -> Vec<Chunk> + Send + Sync + 'static) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").expect("bind fake provider");
        listener
            .set_nonblocking(true)
            .expect("nonblocking listener");
        let addr = listener.local_addr().expect("fake provider addr");
        let requests = Arc::new(Mutex::new(Vec::new()));
        let shutdown = Arc::new(AtomicBool::new(false));
        let handler: Arc<Handler> = Arc::new(handler);
        let requests_bg = Arc::clone(&requests);
        let shutdown_bg = Arc::clone(&shutdown);
        thread::spawn(move || {
            while !shutdown_bg.load(Ordering::Acquire) {
                match listener.accept() {
                    Ok((stream, _)) => {
                        let handler = Arc::clone(&handler);
                        let requests = Arc::clone(&requests_bg);
                        thread::spawn(move || {
                            let _ = serve(stream, &*handler, &requests);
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
            shutdown,
        }
    }

    pub fn base_url(&self) -> String {
        format!("http://{}/v1", self.addr)
    }

    pub fn requests(&self) -> Vec<Value> {
        self.requests
            .lock()
            .map(|guard| guard.clone())
            .unwrap_or_default()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().map(|guard| guard.len()).unwrap_or(0)
    }

    /// Wait until at least `n` requests arrived.
    pub fn wait_for_requests(&self, n: usize, timeout: Duration) -> bool {
        let deadline = std::time::Instant::now() + timeout;
        while std::time::Instant::now() < deadline {
            if self.request_count() >= n {
                return true;
            }
            thread::sleep(Duration::from_millis(10));
        }
        self.request_count() >= n
    }

    /// All message text across every request, for "did the model/provider
    /// actually receive the steer" assertions.
    pub fn all_message_text(&self) -> String {
        let mut out = String::new();
        for request in self.requests() {
            if let Some(messages) = request.get("messages").and_then(Value::as_array) {
                for message in messages {
                    match message.get("content") {
                        Some(Value::String(text)) => {
                            out.push_str(text);
                            out.push('\n');
                        }
                        Some(Value::Array(parts)) => {
                            for part in parts {
                                if let Some(text) = part.get("text").and_then(Value::as_str) {
                                    out.push_str(text);
                                    out.push('\n');
                                }
                            }
                        }
                        _ => {}
                    }
                }
            }
        }
        out
    }

    /// Names of the tools advertised in the most recent request.
    pub fn last_tool_names(&self) -> Vec<String> {
        self.requests()
            .last()
            .and_then(|request| request.get("tools"))
            .and_then(Value::as_array)
            .map(|tools| {
                tools
                    .iter()
                    .filter_map(|tool| tool.pointer("/function/name").and_then(Value::as_str))
                    .map(str::to_string)
                    .collect()
            })
            .unwrap_or_default()
    }
}

impl Drop for FakeProvider {
    fn drop(&mut self) {
        self.shutdown.store(true, Ordering::Release);
        // Wake the nonblocking accept loop.
        let _ = TcpStream::connect(self.addr);
    }
}

fn serve(
    mut stream: TcpStream,
    handler: &Handler,
    requests: &Mutex<Vec<Value>>,
) -> std::io::Result<()> {
    stream.set_read_timeout(Some(Duration::from_secs(10)))?;
    let body = match read_request(&mut stream)? {
        Some(body) => body,
        None => return Ok(()),
    };
    let parsed: Value = serde_json::from_slice(&body).unwrap_or(Value::Null);
    let index = {
        let mut guard = requests.lock().unwrap_or_else(|e| e.into_inner());
        guard.push(parsed.clone());
        guard.len() - 1
    };
    let streaming = parsed
        .get("stream")
        .and_then(Value::as_bool)
        .unwrap_or(false);
    let chunks = handler(&parsed, index);
    if streaming {
        write_sse(&mut stream, &chunks)
    } else {
        write_json_completion(&mut stream, &chunks)
    }
}

fn read_request(stream: &mut TcpStream) -> std::io::Result<Option<Vec<u8>>> {
    let mut buf = Vec::new();
    let mut chunk = [0u8; 8192];
    let header_end = loop {
        let read = stream.read(&mut chunk)?;
        if read == 0 {
            return Ok(None);
        }
        buf.extend_from_slice(&chunk[..read]);
        if let Some(pos) = buf.windows(4).position(|w| w == b"\r\n\r\n") {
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
    Ok(Some(buf[start..(start + length).min(buf.len())].to_vec()))
}

fn write_sse(stream: &mut TcpStream, chunks: &[Chunk]) -> std::io::Result<()> {
    stream.write_all(
        b"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\
          Cache-Control: no-cache\r\nConnection: close\r\n\r\n",
    )?;
    stream.flush()?;
    for chunk in chunks {
        match chunk {
            Chunk::Delay(delay) => thread::sleep(*delay),
            Chunk::Timestamp(tx) => {
                let _ = tx.send(std::time::Instant::now());
            }
            Chunk::Text(text) => emit(stream, &json!({"choices":[{"delta":{"content": text}}]}))?,
            Chunk::ToolCall {
                id,
                name,
                arguments,
            } => emit(
                stream,
                &json!({"choices":[{"delta":{"tool_calls":[{
                    "index": 0,
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments.to_string()}
                }]}}]}),
            )?,
            Chunk::Finish(reason) => emit(
                stream,
                &json!({"choices":[{"delta":{},"finish_reason": reason}]}),
            )?,
            Chunk::Usage { input, output } => emit(
                stream,
                &json!({"choices":[],"usage":{"prompt_tokens": input, "completion_tokens": output}}),
            )?,
            Chunk::Done => {
                stream.write_all(b"data: [DONE]\n\n")?;
                stream.flush()?;
                break;
            }
            Chunk::Raw(raw) => {
                stream.write_all(raw.as_bytes())?;
                stream.flush()?;
            }
            Chunk::Abort => break,
        }
    }
    Ok(())
}

fn emit(stream: &mut TcpStream, value: &Value) -> std::io::Result<()> {
    write!(stream, "data: {value}\n\n")?;
    stream.flush()
}

fn write_json_completion(stream: &mut TcpStream, chunks: &[Chunk]) -> std::io::Result<()> {
    let mut text = String::new();
    let mut calls: BTreeMap<String, (String, String)> = BTreeMap::new();
    let mut input = 0u64;
    let mut output = 0u64;
    for chunk in chunks {
        match chunk {
            Chunk::Text(part) => text.push_str(part),
            Chunk::ToolCall {
                id,
                name,
                arguments,
            } => {
                calls.insert(id.clone(), (name.clone(), arguments.to_string()));
            }
            Chunk::Usage {
                input: i,
                output: o,
            } => {
                input = *i;
                output = *o;
            }
            _ => {}
        }
    }
    let tool_calls: Vec<Value> = calls
        .into_iter()
        .map(|(id, (name, arguments))| {
            json!({"id": id, "type": "function",
                   "function": {"name": name, "arguments": arguments}})
        })
        .collect();
    let message = if tool_calls.is_empty() {
        json!({"role": "assistant", "content": text})
    } else {
        json!({"role": "assistant", "content": if text.is_empty() { Value::Null } else { Value::String(text) },
               "tool_calls": tool_calls})
    };
    let body = json!({
        "choices": [{"index": 0, "message": message,
                     "finish_reason": if message.get("tool_calls").is_some() { "tool_calls" } else { "stop" }}],
        "usage": {"prompt_tokens": input, "completion_tokens": output}
    })
    .to_string();
    write!(
        stream,
        "HTTP/1.1 200 OK\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\nConnection: close\r\n\r\n{}",
        body.len(),
        body
    )?;
    stream.flush()
}
