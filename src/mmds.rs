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
//! bootstrap: request a session token, read the version, and read the microVM
//! identifier. It intentionally avoids general HTTP client behavior so early boot
//! failures stay easy to reason about.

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

/// Boot metadata read from Firecracker MMDS during guest startup.
///
/// `scaled` writes these values before starting the microVM. guestd reads them
/// after the network path is configured so later supervisor code can identify
/// which microVM instance it is managing without trusting local mutable files.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BootMetadata {
    pub version: u32,
    pub microvm_id: String,
}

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

/// Workload launch configuration deserialized from the MMDS `/runtime` path.
///
/// `scaled` writes this as a nested JSON object in the MMDS metadata document.
/// guestd only needs the fields required to mount and exec the workload.
#[derive(Debug, Clone, Deserialize)]
pub struct RuntimeConfig {
    /// The command to execute. `command[0]` is the executable path, rest are args.
    #[serde(default)]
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
#[derive(Debug, Clone, Deserialize)]
pub struct ArtifactRef {
    pub digest: String,
    pub format: String,
}

/// Minimal Firecracker MMDSv2 HTTP client used by guestd.
///
/// The client stores only the MMDS IPv4 address because Firecracker exposes MMDS
/// through plain HTTP on port 80 inside the guest. It does not cache tokens or
/// metadata; each boot metadata fetch creates a fresh MMDSv2 token and reads the
/// fields needed for early guest identity.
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
    /// Use [`Client::fetch_boot_metadata`] after guest networking has installed
    /// the MMDS host route, otherwise the first TCP connection attempt will fail
    /// or time out.
    pub const fn new(addr: Ipv4Addr) -> Self {
        Self { addr }
    }

    /// Fetches the boot metadata guestd needs from Firecracker MMDSv2.
    ///
    /// The method first requests an MMDSv2 session token from
    /// `/latest/api/token`, then uses that token to read the metadata fields
    /// written by `scaled`: `version` and `microvm_id`.
    ///
    /// Each network operation is bounded by a short timeout so boot fails with a
    /// precise [`MmdsError`] instead of hanging indefinitely when MMDS is not
    /// enabled, the route is missing, or Firecracker rejects the request.
    ///
    /// Successful responses are expected to be small UTF-8 HTTP bodies. The
    /// client rejects oversized responses, malformed HTTP status lines,
    /// non-success status codes, an empty token, an unparsable version, and an
    /// empty `microvm_id`.
    ///
    /// This function does not retry. Retry policy belongs to the caller because
    /// early boot failures should usually stay visible instead of being hidden by
    /// repeated metadata requests.
    pub async fn fetch_boot_metadata(&self) -> Result<BootMetadata, MmdsError> {
        let token = self.fetch_token().await?;
        let version = self.fetch_version(&token).await?;
        let microvm_id = self.fetch_microvm_id(&token).await?;

        Ok(BootMetadata { version, microvm_id })
    }

    /// Fetches the workload runtime configuration from MMDS.
    ///
    /// `scaled` writes the runtime contract as a JSON object at the `/runtime`
    /// path. This method requests an MMDSv2 token, reads `/runtime`, and
    /// deserializes the JSON body into a [`RuntimeConfig`].
    pub async fn fetch_runtime(&self) -> Result<RuntimeConfig, MmdsError> {
        let token = self.fetch_token().await?;
        let body = self
            .request("GET", "/runtime", &[("X-metadata-token", token.as_str()), ("Accept", "application/json")])
            .await?;
        let config: RuntimeConfig = serde_json::from_str(&body)?;
        Ok(config)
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

    /// Reads the boot metadata schema version from MMDS.
    ///
    /// `scaled` writes `version` into the MMDS metadata document before the VM
    /// starts. Firecracker exposes top-level metadata keys as HTTP paths, so this
    /// method reads `/version` using the MMDSv2 session token created by
    /// [`Client::fetch_token`].
    ///
    /// The response body is expected to be a small UTF-8 integer such as `1`.
    /// Surrounding whitespace is ignored because MMDS responses may include plain
    /// text formatting details that are not part of the value.
    ///
    /// A successful parse returns the metadata schema version as `u32`. Empty,
    /// non-numeric, negative, or out-of-range values fail with
    /// [`MmdsError::InvalidVersion`].
    ///
    /// Network, timeout, malformed HTTP, and non-success status failures are
    /// returned by the lower-level request path.
    async fn fetch_version(&self, token: &str) -> Result<u32, MmdsError> {
        let body = self.request("GET", "/version", &[("X-metadata-token", token)]).await?;

        let value = body.trim();

        value.parse::<u32>().map_err(|source| MmdsError::InvalidVersion { value: value.to_string(), source })
    }

    /// Reads the SpaceScale microVM identifier from MMDS.
    ///
    /// `scaled` writes `microvm_id` into the MMDS metadata document before the
    /// guest starts. Firecracker exposes that top-level key as the HTTP path
    /// `/microvm_id`, and MMDSv2 requires the session token from
    /// [`Client::fetch_token`] to be sent in the `X-metadata-token` header.
    ///
    /// The response body is owned by this function, so `trim()` first creates a
    /// borrowed whitespace-free view and `to_string()` then copies that view into
    /// an owned [`String`] that can safely be returned after the body is dropped.
    ///
    /// An empty identifier is rejected because later supervisor code needs a
    /// stable control-plane identity for logs, lifecycle events, and host/guest
    /// correlation.
    async fn fetch_microvm_id(&self, token: &str) -> Result<String, MmdsError> {
        let body = self.request("GET", "/microvm_id", &[("X-metadata-token", token)]).await?;
        let microvm_id = body.trim().to_string();
        if microvm_id.is_empty() {
            return Err(MmdsError::EmptyMicrovmId);
        }

        Ok(microvm_id)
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
    fn rejects_error_status() {
        let err = parse_response(
            "GET",
            "/microvm_id",
            b"HTTP/1.1 404 Not Found\r\nContent-Length: 7\r\n\r\nmissing".to_vec(),
        )
        .unwrap_err();

        assert!(matches!(err, MmdsError::HttpStatus { method: "GET", path: "/microvm_id", status: 404, .. }));
    }
}
