//! Control-plane frame encoding for the guest-to-host protocol.
//!
//! `scaled` waits for these frames over the vsock control channel. This module
//! owns the wire format only: magic bytes, version, frame kinds, and header
//! encoding. Socket connection and writes live in `vsock`.

/// Magic bytes at the start of every guestd control frame.
pub const CONTROL_MAGIC: [u8; 4] = *b"SCDT";

/// Current guestd control protocol version.
pub const PROTOCOL_VERSION: u8 = 1;

/// Fixed control-frame header length on the guestd<->scaled wire protocol.
///
/// Layout: magic[4] + version[1] + kind[1] + payload_len[4]. Keep this
/// synchronized with scaled's control-frame decoder.
pub const HEADER_SIZE: usize = 10;

/// Control frame type encoded into byte 5 of the wire header.
#[derive(Clone, Copy)]
#[repr(u8)]
pub enum FrameKind {
    // guestd sends Hello after userspace is initialized enough for scaled to
    // treat the VM as booted.
    Hello = 1,
    // Fatal reports an unrecoverable guest-side startup error before shutdown.
    Fatal = 2,
}

/// Encodes the fixed 10-byte control header expected by scaled.
///
/// Layout: magic[4] + version[1] + kind[1] + payload_len[4]. The payload length
/// is big-endian so the wire format is stable across CPU architectures.
pub fn encode_header(kind: FrameKind, payload_len: u32) -> [u8; HEADER_SIZE] {
    let mut header = [0u8; HEADER_SIZE];

    header[0..4].copy_from_slice(&CONTROL_MAGIC);
    header[4] = PROTOCOL_VERSION;
    header[5] = kind as u8;
    header[6..10].copy_from_slice(&payload_len.to_be_bytes());

    header
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn encodes_hello_header() {
        assert_eq!(
            encode_header(FrameKind::Hello, 0),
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
            encode_header(FrameKind::Fatal, 5),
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
}
