//! Control-plane frame encoding for the guest-to-host protocol.
//!
//! `scaled` waits for these frames over the vsock control channel. This module
//! owns the wire format only: magic bytes, version, frame kinds, and header
//! encoding. Socket connection and writes live in `vsock`.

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
pub fn encode_header(
    kind: FrameKind,
    payload_len: usize,
) -> Result<[u8; HEADER_SIZE], ControlError> {
    let payload_len = u32::try_from(payload_len).map_err(|_| ControlError::PayloadTooLarge {
        len: payload_len,
        max: u32::MAX as usize,
    })?;

    let mut header = [0u8; HEADER_SIZE];

    header[0..4].copy_from_slice(&CONTROL_MAGIC);
    header[4] = PROTOCOL_VERSION;
    header[5] = kind as u8;
    header[6..10].copy_from_slice(&payload_len.to_be_bytes());

    Ok(header)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_hello_header() {
        assert_eq!(
            encode_header(FrameKind::Hello, 0).unwrap(),
            [
                b'S',
                b'C',
                b'D',
                b'T',
                PROTOCOL_VERSION,
                FrameKind::Hello as u8,
                0,
                0,
                0,
                0
            ]
        );
    }

    #[test]
    fn encodes_fatal_header() {
        assert_eq!(
            encode_header(FrameKind::Fatal, 5).unwrap(),
            [
                b'S',
                b'C',
                b'D',
                b'T',
                PROTOCOL_VERSION,
                FrameKind::Fatal as u8,
                0,
                0,
                0,
                5
            ]
        );
    }

    #[cfg(target_pointer_width = "64")]
    #[test]
    fn rejects_payload_length_larger_than_wire_field() {
        assert_eq!(
            encode_header(FrameKind::Hello, u32::MAX as usize + 1),
            Err(ControlError::PayloadTooLarge {
                len: u32::MAX as usize + 1,
                max: u32::MAX as usize,
            })
        );
    }
}
