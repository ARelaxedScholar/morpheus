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
    match request.call() {
        Ok(response) => {
            let status = response.status();
            let body = read_bounded(response, max_bytes)?;
            Ok(HttpGetResponse { status, body })
        }
        // ureq reports a non-2xx status as an error carrying the response.
        Err(ureq::Error::Status(status, response)) => {
            let body = read_bounded(response, max_bytes)?;
            Ok(HttpGetResponse { status, body })
        }
        Err(ureq::Error::Transport(transport)) => Err(format!("network error: {transport}")),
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
}
