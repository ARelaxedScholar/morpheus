//! Small, bounded HTTP GET used by self-update.
//!
//! This is deliberately not a general-purpose client: one GET, a small number
//! of redirects, a hard response-size cap, and non-2xx statuses handed back to
//! the caller. It reuses the `ureq` backend already used by the provider,
//! issue, and MCP clients, so self-update adds no dependency.

use std::io::Read;
use std::time::Duration;

/// Default hard ceiling for a single response body (a release tarball).
pub const DEFAULT_MAX_HTTP_BYTES: u64 = 256 * 1024 * 1024;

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

/// Outcome of executing a `ureq` request under a panic guard and validating
/// every parsed response header against `ureq 2.12`'s colonless-header slice bug.
pub(crate) enum SafeUreqError {
    /// Upstream returned an HTTP >= 400 status with validated response headers.
    Status(u16, Box<ureq::Response>),
    /// Transport / network / protocol error reported by `ureq`.
    Transport(Box<ureq::Transport>),
    /// Upstream sent malformed HTTP framing (such as a colonless header line)
    /// that triggered or would trigger a parser panic in `ureq 2.12`.
    MalformedResponse(String),
}

fn panic_payload_summary(payload: Box<dyn std::any::Any + Send>) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = payload.downcast_ref::<String>() {
        s.clone()
    } else {
        "unexpected HTTP parser panic".to_string()
    }
}

/// Probe every parsed response header to detect colonless headers that
/// `ureq 2.12.1`'s `HeaderLine::into_header` accepts without a `:` delimiter
/// (which then panic in `Header::value` when indexed at `index + 1`).
///
/// Must be called inside `std::panic::catch_unwind`.
fn probe_ureq_response_headers(response: &ureq::Response) {
    for name in response.headers_names() {
        let _ = response.all(&name);
    }
}

fn finish_ureq_result(
    res: std::result::Result<ureq::Response, ureq::Error>,
) -> std::result::Result<ureq::Response, SafeUreqError> {
    match res {
        Ok(response) => {
            probe_ureq_response_headers(&response);
            Ok(response)
        }
        Err(ureq::Error::Status(code, response)) => {
            probe_ureq_response_headers(&response);
            Err(SafeUreqError::Status(code, Box::new(response)))
        }
        Err(ureq::Error::Transport(transport)) => {
            Err(SafeUreqError::Transport(Box::new(transport)))
        }
    }
}

fn unwrap_ureq_unwind(
    outcome: std::thread::Result<std::result::Result<ureq::Response, SafeUreqError>>,
) -> std::result::Result<ureq::Response, SafeUreqError> {
    match outcome {
        Ok(result) => result,
        Err(payload) => Err(SafeUreqError::MalformedResponse(format!(
            "malformed HTTP response ({})",
            panic_payload_summary(payload)
        ))),
    }
}

/// Execute `request.call()` under a panic guard and reject any response
/// carrying malformed colonless headers.
pub(crate) fn call_ureq(request: ureq::Request) -> std::result::Result<ureq::Response, SafeUreqError> {
    unwrap_ureq_unwind(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || finish_ureq_result(request.call()),
    )))
}

/// Execute `request.send_json(body)` under a panic guard and reject any
/// response carrying malformed colonless headers.
pub(crate) fn send_json_ureq(
    request: ureq::Request,
    body: &serde_json::Value,
) -> std::result::Result<ureq::Response, SafeUreqError> {
    unwrap_ureq_unwind(std::panic::catch_unwind(std::panic::AssertUnwindSafe(
        || finish_ureq_result(request.send_json(body)),
    )))
}

/// GET `url` with bounded connect/read/write timeouts.
///
/// Transport failures and bodies larger than `max_bytes` are returned as an
/// error string. Redirects (GitHub release assets redirect to a CDN) are
/// followed up to five hops.
pub fn http_get(url: &str, timeout: Duration, max_bytes: u64) -> Result<HttpGetResponse, String> {
    let agent = ureq::AgentBuilder::new()
        .timeout_connect(timeout)
        .timeout_read(timeout)
        .timeout_write(timeout)
        .redirects(5)
        .build();
    let request = agent
        .get(url)
        .timeout(timeout)
        .set(
            "User-Agent",
            &format!("morpheus/{}", env!("CARGO_PKG_VERSION")),
        )
        .set(
            "Accept",
            "application/vnd.github+json, application/octet-stream;q=0.9, */*;q=0.8",
        );
    match call_ureq(request) {
        Ok(response) => {
            let status = response.status();
            let body = read_bounded(response, max_bytes)?;
            Ok(HttpGetResponse { status, body })
        }
        // ureq reports a non-2xx status as an error carrying the response.
        Err(SafeUreqError::Status(status, response)) => {
            let body = read_bounded(*response, max_bytes)?;
            Ok(HttpGetResponse { status, body })
        }
        Err(SafeUreqError::Transport(transport)) => Err(format!("network error: {transport}")),
        Err(SafeUreqError::MalformedResponse(reason)) => Err(reason),
    }
}

fn read_bounded(response: ureq::Response, max_bytes: u64) -> Result<Vec<u8>, String> {
    let mut bytes = Vec::new();
    response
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
}
