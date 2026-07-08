//! Firecracker MMDSv2 client for guest bootstrap metadata.
//!
//! The MMDS HTTP server is not a process inside the guest. It lives in the
//! Firecracker process on the host and is attached to one virtio-net interface.
//! From inside the microVM, Linux still sees it as a normal IPv4 HTTP endpoint,
//! usually `169.254.169.254:80`.
//!
//! `scaled` configures MMDS before boot, writes the metadata document, and passes
//! the selected MMDS IPv4 address through the kernel command line. guestd uses
//! that boot-provided address after network setup has installed the direct host
//! route required by Firecracker.
//!
//! This module owns only the small guest-side MMDSv2 protocol needed during
//! bootstrap: request a session token, read the metadata document, and extract
//! the workload launch contract. It intentionally avoids general HTTP client
//! behavior so early boot failures stay easy to reason about.

use serde::Deserialize;
use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::Ipv4Addr;
use std::num::ParseIntError;
use std::time::Duration;
use thiserror::Error;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const MMDS_PORT: u16 = 80;
const TOKEN_TTL_SECONDS: u32 = 21_600;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);
const MAX_RESPONSE_BYTES: usize = 64 * 1024;

/// Errors returned while reading boot metadata from Firecracker MMDS.
#[derive(Debug, Error)]
pub enum MmdsError {
    #[error("MMDS request timed out while trying to {operation}")]
    Timeout { operation: &'static str },

    #[error("failed to {operation}: {source}")]
    Io {
        operation: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("MMDS response exceeded {max} bytes")]
    ResponseTooLarge { max: usize },

    #[error("invalid MMDS HTTP response: {reason}")]
    InvalidResponse { reason: String },

    #[error("MMDS {method} {path} returned HTTP {status}: {body}")]
    HttpStatus { method: &'static str, path: &'static str, status: u16, body: String },

    #[error("MMDS response body is not UTF-8: {0}")]
    Utf8(#[from] std::string::FromUtf8Error),

    #[error("MMDS returned an empty session token")]
    EmptyToken,

    #[error("invalid MMDS metadata version {value:?}: {source}")]
    InvalidVersion {
        value: String,
        #[source]
        source: ParseIntError,
    },

    #[error("MMDS returned an empty microvm_id")]
    EmptyMicrovmId,

    #[error("failed to parse MMDS runtime metadata: {0}")]
    InvalidRuntime(#[from] serde_json::Error),
}

/// Workload launch configuration read from the Firecracker MMDS metadata document.
///
/// `scaled` writes `version`, `microvm_id`, and a nested `runtime` object into
/// MMDS before boot. guestd reads the full document in one request and keeps
/// only the fields required to identify the VM and mount/exec the workload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RuntimeConfig {
    /// Metadata schema version written by `scaled`.
    pub version: u32,

    /// Stable microVM identifier for host/guest correlation.
    pub microvm_id: String,

    /// The command to execute. `command[0]` is the executable path, rest are args.
    pub command: Vec<String>,

    /// Working directory for the child process (relative to workload root).
    pub working_dir: Option<String>,

    /// Numeric UID string to run the workload as (e.g. "0" for root).
    pub user: Option<String>,

    /// Environment variables to pass to the child process.
    pub env: Option<HashMap<String, String>>,

    /// Reference to the attached workload EROFS drive.
    pub artifact: Option<ArtifactRef>,
}

/// Metadata about the attached workload block device.
#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
pub struct ArtifactRef {
    pub digest: String,
    pub format: String,
}

#[derive(Debug, Deserialize)]
struct MmdsDocument {
    version: String,
    microvm_id: String,
    runtime: RuntimePayload,
}

#[derive(Debug, Default, Deserialize)]
struct RuntimePayload {
    #[serde(default)]
    command: Vec<String>,
    working_dir: Option<String>,
    user: Option<String>,
    env: Option<HashMap<String, String>>,
    artifact: Option<ArtifactRef>,
}

/// Minimal Firecracker MMDSv2 HTTP client used by guestd.
///
/// The client stores only the MMDS IPv4 address because Firecracker exposes MMDS
/// through plain HTTP on port 80 inside the guest. It does not cache tokens or
/// metadata; each fetch creates a fresh MMDSv2 token and reads the metadata
/// document written by `scaled`.
#[derive(Debug, Clone, Copy)]
pub struct Client {
    addr: Ipv4Addr,
}

impl Client {
    /// Creates an MMDS client for the configured Firecracker metadata address.
    ///
    /// The address must be the IPv4 address that `scaled` configured through the
    /// Firecracker `/mmds/config` API before booting the guest. Firecracker's
    /// default is usually `169.254.169.254`, but this constructor accepts any
    /// boot-provided IPv4 address so guestd follows the host/guest contract.
    ///
    /// This function does not perform network I/O, validate reachability, or
    /// contact MMDS. It only records the destination address used by later async
    /// requests.
    ///
    /// The client is intentionally small and `Copy`; callers can pass it around
    /// without sharing sockets, tokens, or mutable state between boot steps.
    ///
    /// Use [`Client::fetch_runtime`] after guest networking has installed the
    /// MMDS host route, otherwise the first TCP connection attempt will fail or
    /// time out.
    pub const fn new(addr: Ipv4Addr) -> Self {
        Self { addr }
    }

    /// Fetches the metadata document guestd needs from Firecracker MMDSv2.
    ///
    /// The method requests one MMDSv2 session token, then reads the full metadata
    /// document from `/`. `scaled` writes `version`, `microvm_id`, and a nested
    /// `runtime` object into that document before boot.
    ///
    /// Each network operation is bounded by a short timeout so boot fails with a
    /// precise [`MmdsError`] instead of hanging indefinitely when MMDS is not
    /// enabled, the route is missing, or Firecracker rejects the request.
    ///
    /// This function does not retry. Retry policy belongs to the caller because
    /// early boot failures should usually stay visible instead of being hidden by
    /// repeated metadata requests.
    pub async fn fetch_runtime(&self) -> Result<RuntimeConfig, MmdsError> {
        let token = self.fetch_token().await?;
        let body =
            self.request("GET", "/", &[("X-metadata-token", token.as_str()), ("Accept", "application/json")]).await?;
        Self::parse_runtime_document(&body)
    }

    /// Parses the full MMDS metadata document written by `scaled`.
    fn parse_runtime_document(body: &str) -> Result<RuntimeConfig, MmdsError> {
        let document: MmdsDocument = serde_json::from_str(body)?;

        let version = document.version.trim();
        let version = version
            .parse::<u32>()
            .map_err(|source| MmdsError::InvalidVersion { value: version.to_string(), source })?;

        let microvm_id = document.microvm_id.trim().to_string();
        if microvm_id.is_empty() {
            return Err(MmdsError::EmptyMicrovmId);
        }

        Ok(RuntimeConfig {
            version,
            microvm_id,
            command: document.runtime.command,
            working_dir: document.runtime.working_dir,
            user: document.runtime.user,
            env: document.runtime.env,
            artifact: document.runtime.artifact,
        })
    }

    /// Requests a fresh MMDSv2 session token from Firecracker.
    ///
    /// MMDSv2 requires callers to start a metadata session with
    /// `PUT /latest/api/token` before reading metadata values. The token TTL is
    /// sent as the `X-metadata-token-ttl-seconds` HTTP header, so the numeric
    /// [`TOKEN_TTL_SECONDS`] value is converted to text before building the
    /// request.
    ///
    /// The returned HTTP body is the token itself. guestd trims surrounding
    /// whitespace and rejects an empty token so later metadata requests never
    /// send an unusable authorization header.
    ///
    /// Network failures, request timeouts, malformed HTTP responses, and
    /// non-success HTTP status codes are reported as [`MmdsError`] values by the
    /// lower-level request path.
    async fn fetch_token(&self) -> Result<String, MmdsError> {
        let ttl = TOKEN_TTL_SECONDS.to_string();
        let body = self.request("PUT", "/latest/api/token", &[("X-metadata-token-ttl-seconds", ttl.as_str())]).await?;

        let token = body.trim().to_string();
        if token.is_empty() {
            return Err(MmdsError::EmptyToken);
        }

        Ok(token)
    }

    /// Sends one minimal HTTP request to the Firecracker MMDS endpoint.
    ///
    /// This helper owns the raw transport path shared by the metadata readers:
    /// open a TCP connection to `<mmds-ip>:80`, build a small HTTP request, write
    /// it to the socket, read the response, and return the parsed response body.
    ///
    /// The method and path are static string literals because guestd only calls a
    /// fixed set of MMDS bootstrap endpoints. Header values may be borrowed from
    /// caller-owned strings such as the session token or TTL text.
    ///
    /// Connect and write operations are wrapped with timeout-aware error context
    /// so boot failures identify the exact MMDS operation that stalled. Response
    /// parsing reports malformed HTTP, oversized bodies, UTF-8 failures, and
    /// non-success status codes as [`MmdsError`] values.
    ///
    /// This is intentionally not a general HTTP client. Early boot only needs a
    /// tiny subset of HTTP/1.1, and keeping the wire path explicit makes MMDS
    /// failures easier to diagnose from guestd logs.
    async fn request(
        &self, method: &'static str, path: &'static str, headers: &[(&'static str, &str)],
    ) -> Result<String, MmdsError> {
        let mut stream = timed_io("connect to MMDS", TcpStream::connect((self.addr, MMDS_PORT))).await?;
        let request = build_request(self.addr, method, path, headers);
        timed_io("write MMDS request", stream.write_all(request.as_bytes())).await?;
        let response = read_response(&mut stream).await?;
        parse_response(method, path, response)
    }
}

/// Builds the minimal HTTP/1.1 request text sent to Firecracker MMDS.
///
/// The request contains only the pieces guestd needs during early boot: a
/// request line, a `Host` header, a `Connection: close` header, any caller
/// provided metadata headers, and the blank line that terminates the header
/// section.
///
/// No request body is appended. MMDSv2 token creation is a `PUT`, but its token
/// lifetime is sent through `X-metadata-token-ttl-seconds`, so the body is
/// intentionally empty and advertised with `Content-Length: 0`.
///
/// The returned string is raw HTTP text. Callers write it to the TCP stream as
/// bytes and then read the response body, where Firecracker returns the token or
/// metadata value.
fn build_request(addr: Ipv4Addr, method: &str, path: &str, headers: &[(&'static str, &str)]) -> String {
    let mut request = String::new();
    request.push_str(method); // Add the HTTP method, for example `GET` or `PUT`.
    request.push(' '); // HTTP separates the method and path with one ASCII space.
    request.push_str(path); // Add the metadata path, for example `/version`.
    request.push_str(" HTTP/1.1\r\n"); // Finish the request line with HTTP version and CRLF.

    request.push_str("Host: ");
    request.push_str(&addr.to_string());
    request.push_str("\r\n");

    request.push_str("Connection: close\r\n"); // Ask MMDS to close TCP after this one response.

    // MMDSv2 token creation is a PUT with no-body, so make the empty body explicit.
    if method == "PUT" {
        request.push_str("Content-Length: 0\r\n");
    }

    // Convert each `(name, value)` pair into one HTTP header line: `Name: value\r\n`.
    for (name, value) in headers {
        request.push_str(name);
        request.push_str(": ");
        request.push_str(value);
        request.push_str("\r\n");
    }

    request.push_str("\r\n");
    request
}

/// Reads the raw HTTP response bytes from the MMDS TCP stream.
///
/// HTTP is a byte protocol, so this function collects the response into a
/// `Vec<u8>` instead of converting directly to `String`. Parsing and UTF-8
/// validation happen later after the status line, headers, and body boundary are
/// identified.
///
/// A single `read` call is used rather than `read_to_end` because Firecracker's
/// MMDS does not close the TCP connection after responding. `read_to_end` would
/// block until EOF and always time out. A single `read` returns as soon as the
/// response bytes arrive, which is sufficient for the small MMDS responses
/// returned during bootstrap.
///
/// The buffer is capped at `MAX_RESPONSE_BYTES + 1` bytes. Allocating one extra
/// byte lets guestd detect an oversized response without allowing an unbounded
/// allocation during early boot.
async fn read_response(stream: &mut TcpStream) -> Result<Vec<u8>, MmdsError> {
    let mut buf = vec![0u8; MAX_RESPONSE_BYTES + 1];
    let n = timed_io("read MMDS response", stream.read(&mut buf)).await?;
    if n > MAX_RESPONSE_BYTES {
        return Err(MmdsError::ResponseTooLarge { max: MAX_RESPONSE_BYTES });
    }
    buf.truncate(n); // discard everything after byte n
    Ok(buf)
}

/// Parses a raw MMDS HTTP response and returns only the response body.
///
/// `read_response` gives this function the full byte stream returned by
/// Firecracker: status line, headers, the blank header terminator, and body. The
/// parser first finds the `\r\n\r\n` boundary so headers and body can be handled
/// separately.
///
/// The header section is decoded as UTF-8 because guestd needs to inspect the
/// HTTP status line. The body is also decoded as UTF-8 because the MMDS bootstrap
/// values guestd reads are plain text values such as `1` and a microVM ID.
///
/// Only HTTP 200 is accepted. Non-200 responses preserve the method, path,
/// status code, and trimmed body in [`MmdsError::HttpStatus`] so boot failures
/// point at the exact metadata endpoint that failed.
fn parse_response(method: &'static str, path: &'static str, response: Vec<u8>) -> Result<String, MmdsError> {
    let Some(header_end) = find_header_end(&response) else {
        return Err(MmdsError::InvalidResponse { reason: "missing HTTP header terminator".to_string() });
    };

    let body_start = header_end + 4;
    let head = String::from_utf8(response[..header_end].to_vec())?;
    let body = String::from_utf8(response[body_start..].to_vec())?;

    let mut lines = head.split("\r\n");
    let Some(status_line) = lines.next() else {
        return Err(MmdsError::InvalidResponse { reason: "missing HTTP status line".to_string() });
    };

    let mut parts = status_line.split_whitespace();
    let Some(http_version) = parts.next() else {
        return Err(MmdsError::InvalidResponse { reason: "missing HTTP version".to_string() });
    };

    if !http_version.starts_with("HTTP/") {
        return Err(MmdsError::InvalidResponse {
            reason: format!("invalid HTTP version in status line {status_line:?}"),
        });
    }

    let Some(status) = parts.next() else {
        return Err(MmdsError::InvalidResponse { reason: "missing HTTP status code".to_string() });
    };

    let status = status.parse::<u16>().map_err(|_| MmdsError::InvalidResponse {
        reason: format!("invalid HTTP status code in status line {status_line:?}"),
    })?;

    if status != 200 {
        return Err(MmdsError::HttpStatus { method, path, status, body: body.trim().to_string() });
    }

    Ok(body)
}

/// Finds the byte offset where the HTTP header section ends.
///
/// HTTP/1.1 separates headers from the body with a blank line. On the wire that
/// delimiter is four bytes: `\r\n\r\n`. Returning the offset of that delimiter
/// lets `parse_response` split the response without assuming anything about the
/// size or contents of the body.
fn find_header_end(response: &[u8]) -> Option<usize> {
    response.windows(4).position(|window| window == b"\r\n\r\n")
}

/// Runs one async I/O operation with the fixed MMDS request timeout.
///
/// The future must be an I/O future returning `io::Result<T>`, such as a Tokio
/// connect, write, or read operation. This helper converts both timeout failures
/// and OS I/O failures into the module-specific [`MmdsError`] type while keeping
/// the operation name in the error message.
///
/// The operation string is static because all call sites are fixed boot steps,
/// for example `connect to MMDS`, `write MMDS request`, or `read MMDS response`.
async fn timed_io<T, F>(operation: &'static str, future: F) -> Result<T, MmdsError>
where
    F: Future<Output = io::Result<T>>,
{
    match timeout(REQUEST_TIMEOUT, future).await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(source)) => Err(MmdsError::Io { operation, source }),
        Err(_) => Err(MmdsError::Timeout { operation }),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    #[test]
    fn builds_token_request() {
        let request = build_request(
            Ipv4Addr::new(169, 254, 169, 254),
            "PUT",
            "/latest/api/token",
            &[("X-metadata-token-ttl-seconds", "21600")],
        );

        assert!(request.starts_with("PUT /latest/api/token HTTP/1.1\r\n"));
        assert!(request.contains("Host: 169.254.169.254\r\n"));
        assert!(request.contains("Connection: close\r\n"));
        assert!(request.contains("Content-Length: 0\r\n"));
        assert!(request.contains("X-metadata-token-ttl-seconds: 21600\r\n"));
        assert!(request.ends_with("\r\n\r\n"));
    }

    #[test]
    fn parses_success_response_body() {
        let body =
            parse_response("GET", "/version", b"HTTP/1.1 200 OK\r\nContent-Length: 1\r\n\r\n1".to_vec()).unwrap();

        assert_eq!(body, "1");
    }

    #[test]
    fn parses_runtime_document() {
        let body = r#"{
            "version": "1",
            "microvm_id": "vm-123",
            "runtime": {
                "command": ["node", "server.js"],
                "working_dir": "/app",
                "user": "1000",
                "env": {"FOO": "bar"},
                "artifact": {"digest": "sha256:abc", "format": "erofs"}
            }
        }"#;

        let config = Client::parse_runtime_document(body).unwrap();

        assert_eq!(
            config,
            RuntimeConfig {
                version: 1,
                microvm_id: "vm-123".to_string(),
                command: vec!["node".to_string(), "server.js".to_string()],
                working_dir: Some("/app".to_string()),
                user: Some("1000".to_string()),
                env: Some(HashMap::from([("FOO".to_string(), "bar".to_string())])),
                artifact: Some(ArtifactRef { digest: "sha256:abc".to_string(), format: "erofs".to_string() }),
            }
        );
    }

    #[test]
    fn rejects_empty_microvm_id_in_runtime_document() {
        let body = r#"{"version":"1","microvm_id":"  ","runtime":{}}"#;
        let err = Client::parse_runtime_document(body).unwrap_err();
        assert!(matches!(err, MmdsError::EmptyMicrovmId));
    }

    #[test]
    fn rejects_invalid_version_in_runtime_document() {
        let body = r#"{"version":"nope","microvm_id":"vm-1","runtime":{}}"#;
        let err = Client::parse_runtime_document(body).unwrap_err();
        assert!(matches!(err, MmdsError::InvalidVersion { .. }));
    }
}
