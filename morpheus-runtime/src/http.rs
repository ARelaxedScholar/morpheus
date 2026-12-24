//! Hardened, bounded HTTP transport shared across Morpheus runtime callers.
//!
//! All outbound HTTP requests in `morpheus-runtime` (provider inference,
//! model probes, `webfetch`, GitHub issues, MCP HTTP/SSE, voice STT, and
//! self-update) route through this module on top of `ureq 3.x` (`ureq-proto`
//! / `httparse`), so malformed HTTP/1.1 framing (such as colonless headers)
//! returns a clean `Err(...)` with zero panics and zero panic-hook stderr
//! output.

use std::io::Read;
use std::time::Duration;

/// Default hard ceiling for a single response body (a release tarball).
pub const DEFAULT_MAX_HTTP_BYTES: u64 = 256 * 1024 * 1024;

/// Concrete `ureq 3.x` HTTP response type returned by the hardened transport.
pub(crate) type HttpResponse = ureq::http::Response<ureq::Body>;

/// Status and body of an HTTP GET. Non-2xx responses are returned, not treated
/// as transport failures, so callers can distinguish `404` from a network
/// error.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HttpGetResponse {
    pub status: u16,
    pub body: Vec<u8>,
}

impl HttpGetResponse {
    /// Whether the response is a 2xx success.
    pub fn is_success(&self) -> bool {
        (200..300).contains(&self.status)
    }
}

/// Start a hardened `ureq` agent configuration with `http_status_as_error(false)`
/// so callers always retain status headers and bodies for non-2xx responses
/// while protocol framing errors are classified cleanly via [`SafeUreqError`].
pub(crate) fn hardened_agent_config() -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    ureq::Agent::config_builder().http_status_as_error(false)
}

/// Read a single UTF-8 response header value by case-insensitive name.
pub(crate) fn response_header<'a>(response: &'a HttpResponse, name: &str) -> Option<&'a str> {
    response
        .headers()
        .get(name)
        .and_then(|value| value.to_str().ok())
}

/// Read a response body to a `String` using `ureq`'s default 10 MiB safety cap.
pub(crate) fn read_response_string(
    mut response: HttpResponse,
) -> std::result::Result<String, ureq::Error> {
    response.body_mut().read_to_string()
}

/// Outcome of executing a `ureq` request through the hardened transport layer.
pub(crate) enum SafeUreqError {
    /// Upstream returned an HTTP >= 400 status with full response headers and body.
    Status(u16, Box<HttpResponse>),
    /// Transport / network / timeout error reported by `ureq`.
    Transport(Box<ureq::Error>),
    /// Upstream sent malformed HTTP framing (such as a colonless header line,
    /// invalid status line, or oversized header block).
    MalformedResponse(String),
}

fn finish_ureq_result(
    res: std::result::Result<HttpResponse, ureq::Error>,
) -> std::result::Result<HttpResponse, SafeUreqError> {
    match res {
        Ok(response) => {
            let status = response.status().as_u16();
            if status >= 400 {
                Err(SafeUreqError::Status(status, Box::new(response)))
            } else {
                Ok(response)
            }
        }
        Err(ureq::Error::Protocol(err)) => Err(SafeUreqError::MalformedResponse(format!(
            "malformed HTTP response ({err})"
        ))),
        Err(ureq::Error::LargeResponseHeader(got, max)) => Err(SafeUreqError::MalformedResponse(
            format!("malformed HTTP response (response header too large: {got} > {max})"),
        )),
        Err(err) => Err(SafeUreqError::Transport(Box::new(err))),
    }
}

/// Execute a bodyless `ureq` request through the hardened transport layer.
pub(crate) fn call_ureq(
    request: ureq::RequestBuilder<ureq::typestate::WithoutBody>,
) -> std::result::Result<HttpResponse, SafeUreqError> {
    let request = request.config().http_status_as_error(false).build();
    finish_ureq_result(request.call())
}

/// Execute a JSON `ureq` request through the hardened transport layer.
pub(crate) fn send_json_ureq(
    request: ureq::RequestBuilder<ureq::typestate::WithBody>,
    body: &serde_json::Value,
) -> std::result::Result<HttpResponse, SafeUreqError> {
    let request = request.config().http_status_as_error(false).build();
    finish_ureq_result(request.send_json(body))
}

/// Execute a raw-bytes `ureq` request through the hardened transport layer.
pub(crate) fn send_bytes_ureq(
    request: ureq::RequestBuilder<ureq::typestate::WithBody>,
    body: &[u8],
) -> std::result::Result<HttpResponse, SafeUreqError> {
    let request = request.config().http_status_as_error(false).build();
    finish_ureq_result(request.send(body))
}

/// GET `url` with bounded connect/read/write timeouts.
///
/// Transport failures and bodies larger than `max_bytes` are returned as an
/// error string. Redirects (GitHub release assets redirect to a CDN) are
/// followed up to five hops.
pub fn http_get(url: &str, timeout: Duration, max_bytes: u64) -> Result<HttpGetResponse, String> {
    let agent: ureq::Agent = hardened_agent_config()
        .timeout_connect(Some(timeout))
        .timeout_per_read(Some(timeout))
        .timeout_per_write(Some(timeout))
        .timeout_global(Some(timeout))
        .max_redirects(5)
        .build()
        .into();
    let request = agent
        .get(url)
        .header(
            "User-Agent",
            &format!("morpheus/{}", env!("CARGO_PKG_VERSION")),
        )
        .header(
            "Accept",
            "application/vnd.github+json, application/octet-stream;q=0.9, */*;q=0.8",
        );
    match call_ureq(request) {
        Ok(response) => {
            let status = response.status().as_u16();
            let body = read_bounded(response, max_bytes)?;
            Ok(HttpGetResponse { status, body })
        }
        // Non-2xx statuses are handed back to callers so they can distinguish
        // 404 from a network error.
        Err(SafeUreqError::Status(status, response)) => {
            let body = read_bounded(*response, max_bytes)?;
            Ok(HttpGetResponse { status, body })
        }
        Err(SafeUreqError::Transport(transport)) => Err(format!("network error: {transport}")),
        Err(SafeUreqError::MalformedResponse(reason)) => Err(reason),
    }
}

fn read_bounded(response: HttpResponse, max_bytes: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    response
        .into_body()
        .into_reader()
        .take(max_bytes.saturating_add(1))
        .read_to_end(&mut bytes)
        .map_err(|error| format!("read response: {error}"))?;
    if bytes.len() as u64 > max_bytes {
        return Err(format!("response exceeds {max_bytes} bytes"));
    }
    Ok(bytes)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn success_range_is_two_hundreds() {
        for status in [200, 201, 204, 299] {
            assert!(HttpGetResponse {
                status,
                body: Vec::new()
            }
            .is_success());
        }
        for status in [199, 300, 404, 500] {
            assert!(!HttpGetResponse {
                status,
                body: Vec::new()
            }
            .is_success());
        }
    }

    #[test]
    fn http_get_rejects_malformed_colonless_headers_without_panicking() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        for raw_response in [
            b"HTTP/1.1 200 OK\r\nbadheaderwithoutcolon\r\n\r\nok".as_slice(),
            b"HTTP/1.1 200 OK\r\nContent-Length\r\n\r\n".as_slice(),
        ] {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let payload = raw_response.to_vec();
            let handle = std::thread::spawn(move || {
                if let Ok((mut stream, _)) = listener.accept() {
                    let mut buf = [0u8; 4096];
                    let _ = stream.read(&mut buf);
                    let _ = stream.write_all(&payload);
                    let _ = stream.flush();
                }
            });
            let result = http_get(&format!("http://{addr}/test"), Duration::from_secs(2), 1024);
            let _ = handle.join();
            let err = result.expect_err("colonless header must fail cleanly");
            assert!(
                err.contains("malformed HTTP response"),
                "unexpected error: {err}"
            );
        }
    }

    #[test]
    fn hostile_proxy_malformed_colonless_headers_fail_cleanly() {
        use std::io::{Read, Write};
        use std::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = std::thread::spawn(move || {
            if let Ok((mut stream, _)) = listener.accept() {
                let mut req = Vec::new();
                let mut buf = [0u8; 4096];
                while let Ok(n) = stream.read(&mut buf) {
                    if n == 0 {
                        break;
                    }
                    req.extend_from_slice(&buf[..n]);
                    if req.windows(4).any(|w| w == b"\r\n\r\n") {
                        break;
                    }
                }
                let _ = stream
                    .write_all(b"HTTP/1.1 200 Connection Established\r\nbadproxyheader\r\n\r\n");
                let _ = stream.flush();
                let _ = stream.shutdown(std::net::Shutdown::Write);
            }
        });

        let proxy = ureq::Proxy::new(&format!("http://{addr}")).unwrap();
        let agent: ureq::Agent = hardened_agent_config()
            .proxy(Some(proxy))
            .timeout_global(Some(Duration::from_secs(2)))
            .build()
            .into();
        let result = call_ureq(agent.get("https://example.invalid/test"));
        let _ = handle.join();
        match result {
            Err(SafeUreqError::MalformedResponse(reason)) => {
                assert!(
                    reason.contains("malformed HTTP response"),
                    "unexpected malformed reason: {reason}"
                );
            }
            Err(SafeUreqError::Transport(err)) => {
                panic!("expected MalformedResponse from hostile proxy, got Transport({err})");
            }
            Err(SafeUreqError::Status(code, _)) => {
                panic!("expected MalformedResponse from hostile proxy, got Status({code})");
            }
            Ok(_) => panic!("hostile proxy colonless header must not succeed"),
        }
    }
}
