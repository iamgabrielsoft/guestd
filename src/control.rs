//! Control-plane frame encoding for the guest-to-host protocol.
//!
//! `scaled` waits for these frames over the vsock control channel. This module
//! owns the wire format only: magic bytes, version, frame kinds, and header
//! encoding. Socket connection and writes live in `vsock`.

use serde::Serialize;
use thiserror::Error;

/// Magic bytes at the start of every guestd control frame.
pub const CONTROL_MAGIC: [u8; 4] = *b"SCDT";

/// Current guestd control protocol version.
pub const PROTOCOL_VERSION: u8 = 1;

/// Fixed control-frame header length on the guestd<->scaled wire protocol.
///
/// Layout: magic[4] + version[1] + kind[1] + payload_len[4]. Keep this
/// synchronized with scaled's control-frame decoder.
pub const HEADER_SIZE: usize = 10;

/// Errors that can occur while encoding guestd control protocol frames.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ControlError {
    /// Payload length cannot be represented by the 4-byte wire-format field.
    #[error("control frame payload is too large: {len} bytes exceeds {max} bytes")]
    PayloadTooLarge { len: usize, max: usize },
}

/// Control frame type encoded into byte 5 of the wire header.
#[derive(Clone, Copy)]
#[repr(u8)]
pub enum FrameKind {
    /// guestd sends Hello after userspace is initialized enough for scaled to
    /// treat the VM as booted.
    Hello = 1,
    /// Fatal reports an unrecoverable guest-side startup error before shutdown.
    Fatal = 2,
    /// Exit reports the supervised workload's terminal status before shutdown.
    ///
    /// Payload is JSON encoded by [`encode_terminal_payload`]. `scaled` must
    /// understand this frame kind to update workload status on the host.
    Exit = 3,
}

/// Encodes the fixed 10-byte guestd control-frame header expected by `scaled`.
///
/// The header is the stable wire contract for framed control messages sent over
/// the vsock control channel. Its byte layout is:
///
/// `magic[4] + version[1] + kind[1] + payload_len[4]`
///
/// The first four bytes are `CONTROL_MAGIC`, followed by `PROTOCOL_VERSION`, the
/// numeric `FrameKind`, and the payload length encoded as an unsigned 32-bit
/// big-endian integer. Big-endian keeps the wire format independent of the CPU
/// architecture used by the guest or host.
///
/// `payload_len` is accepted as `usize` because callers normally pass
/// `payload.len()`. The wire format only has four bytes for the length, so this
/// function rejects values larger than `u32::MAX` instead of truncating them and
/// desynchronizing `scaled`'s decoder.
pub fn encode_header(kind: FrameKind, payload_len: usize) -> Result<[u8; HEADER_SIZE], ControlError> {
    let payload_len = u32::try_from(payload_len)
        .map_err(|_| ControlError::PayloadTooLarge { len: payload_len, max: u32::MAX as usize })?;

    let mut header = [0u8; HEADER_SIZE];

    header[0..4].copy_from_slice(&CONTROL_MAGIC);
    header[4] = PROTOCOL_VERSION;
    header[5] = kind as u8;
    header[6..10].copy_from_slice(&payload_len.to_be_bytes());

    Ok(header)
}

/// JSON payload for an [`FrameKind::Exit`] control frame.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(untagged)]
pub enum TerminalPayload {
    /// Workload called `exit(2)` or returned from `main`.
    Exited { exit_code: i32 },
    /// Workload died from an unhandled signal.
    Signaled { signal: i32 },
}

/// Encodes the terminal workload status as JSON for an Exit control frame.
pub fn encode_terminal_payload(status: std::process::ExitStatus) -> Result<Vec<u8>, serde_json::Error> {
    let payload = if let Some(code) = status.code() {
        TerminalPayload::Exited { exit_code: code }
    } else {
        terminal_payload_for_signal(status)
    };

    serde_json::to_vec(&payload)
}

fn terminal_payload_for_signal(status: std::process::ExitStatus) -> TerminalPayload {
    #[cfg(unix)]
    {
        use std::os::unix::process::ExitStatusExt;

        if let Some(signal) = status.signal() {
            return TerminalPayload::Signaled { signal };
        }
    }

    TerminalPayload::Exited { exit_code: -1 }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_hello_header() {
        assert_eq!(
            encode_header(FrameKind::Hello, 0).unwrap(),
            [b'S', b'C', b'D', b'T', PROTOCOL_VERSION, FrameKind::Hello as u8, 0, 0, 0, 0]
        );
    }

    #[test]
    fn encodes_fatal_header() {
        assert_eq!(
            encode_header(FrameKind::Fatal, 5).unwrap(),
            [b'S', b'C', b'D', b'T', PROTOCOL_VERSION, FrameKind::Fatal as u8, 0, 0, 0, 5]
        );
    }

    #[test]
    fn encodes_exit_header() {
        assert_eq!(
            encode_header(FrameKind::Exit, 12).unwrap(),
            [b'S', b'C', b'D', b'T', PROTOCOL_VERSION, FrameKind::Exit as u8, 0, 0, 0, 12]
        );
    }

    #[test]
    fn encodes_exited_terminal_payload() {
        let status = exit_status_from_code(0);
        let payload = encode_terminal_payload(status).unwrap();
        assert_eq!(payload, br#"{"exit_code":0}"#);
    }

    #[cfg(unix)]
    #[test]
    fn encodes_signaled_terminal_payload() {
        use std::os::unix::process::ExitStatusExt;

        let status = std::process::ExitStatus::from_raw(15);
        let payload = encode_terminal_payload(status).unwrap();
        assert_eq!(payload, br#"{"signal":15}"#);
    }

    fn exit_status_from_code(code: i32) -> std::process::ExitStatus {
        #[cfg(unix)]
        {
            use std::os::unix::process::ExitStatusExt;
            std::process::ExitStatus::from_raw(code << 8)
        }
        #[cfg(not(unix))]
        {
            let _ = code;
            std::process::ExitStatus::default()
        }
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn rejects_payload_length_larger_than_wire_field() {
        assert_eq!(
            encode_header(FrameKind::Hello, u32::MAX as usize + 1),
            Err(ControlError::PayloadTooLarge { len: u32::MAX as usize + 1, max: u32::MAX as usize })
        );
    }
}
