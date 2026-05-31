//! Vsock transport for guest-to-host communication.
//!
//! Firecracker maps guest vsock connections to Unix sockets owned by `scaled`.
//! This module owns connecting to the host CID and writing control/log bytes.
//! Frame encoding lives in `control`; guest IP setup will live in `network`.

use crate::control::{self, FrameKind};
use std::fs::File;
use std::io::{self, Write};

/// Linux vsock Context ID for the Firecracker host endpoint.
pub const HOST_CID: u32 = 2;

/// Host vsock port for framed guestd control messages.
pub const CONTROL_PORT: u32 = 10000;

/// Host vsock port for raw guestd log bytes.
pub const LOG_PORT: u32 = 10001;

/// Connected guest-to-host communication channels.
///
/// The control stream is framed protocol data; the log stream is raw bytes.
pub struct Channels {
    control: File,
    log: File,
}

/// Connects the guestd control and log channels to the host over Linux vsock.
///
/// This opens two stream sockets to `HOST_CID`: one on `CONTROL_PORT` and one on
/// `LOG_PORT`. The returned `Channels` value owns both connected file
/// descriptors and closes them automatically when dropped.
///
/// If `AF_VSOCK` is unavailable, this returns `io::ErrorKind::Unsupported`. On
/// Linux, failures usually mean the host side did not create the matching
/// Firecracker vsock listener, the guest kernel lacks vsock support, or the
/// socket syscall/connect syscall returned an OS error.
pub fn connect_channels() -> io::Result<Channels> {
    Ok(Channels {
        control: connect_port(CONTROL_PORT)?,
        log: connect_port(LOG_PORT)?,
    })
}

/// Sends the initial Hello frame on the control channel.
///
/// `Hello` is a framed control message, not plain text. It goes to
/// `CONTROL_PORT` so `scaled` can decode it as part of the guest lifecycle
/// protocol.
pub fn send_hello(channels: &mut Channels) -> io::Result<()> {
    write_frame(&mut channels.control, FrameKind::Hello, &[])
}

/// Writes raw log bytes to the log channel.
///
/// Log data is not framed by the control protocol. The bytes are written exactly
/// as provided, so callers should include their own newline when they want
/// line-oriented output.
pub fn write_log(channels: &mut Channels, message: &[u8]) -> io::Result<()> {
    channels.log.write_all(message)
}

fn write_frame<W: Write>(writer: &mut W, kind: FrameKind, payload: &[u8]) -> io::Result<()> {
    // The wire header stores payload length as u32. Reject larger payloads
    // instead of truncating the length and desynchronizing scaled's decoder.
    let payload_len = u32::try_from(payload.len()).map_err(|_| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            "control frame payload is too large",
        )
    })?;

    let header = control::encode_header(kind, payload_len);
    writer.write_all(&header)?;
    writer.write_all(payload)
}

#[cfg(target_os = "linux")]
fn connect_port(port: u32) -> io::Result<File> {
    use std::os::fd::FromRawFd;

    // SAFETY: This block crosses the Rust/libc boundary to create and connect a
    // Linux AF_VSOCK socket. Each libc return value is checked before use. On a
    // connect failure, the raw fd is closed before returning. On success,
    // File::from_raw_fd takes sole ownership of the connected fd, so this code
    // must not close fd manually after that point.
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);

        if fd < 0 {
            return Err(io::Error::last_os_error());
        }

        // Vsock addresses use a Context ID plus port instead of IP plus port.
        // CID 2 is the Linux-defined host endpoint visible from the guest.
        let addr = libc::sockaddr_vm {
            svm_family: libc::AF_VSOCK as libc::sa_family_t,
            svm_reserved1: 0,
            svm_port: port,
            svm_cid: HOST_CID,
            svm_zero: [0; 4],
        };

        let rc = libc::connect(
            fd,
            // connect(2) takes the generic sockaddr pointer used by all socket
            // families; the length argument tells Linux this is really a
            // sockaddr_vm layout.
            &addr as *const libc::sockaddr_vm as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        );

        if rc < 0 {
            let err = io::Error::last_os_error();
            libc::close(fd);
            return Err(err);
        }

        Ok(File::from_raw_fd(fd))
    }
}

#[cfg(not(target_os = "linux"))]
fn connect_port(_port: u32) -> io::Result<File> {
    Err(io::Error::new(
        io::ErrorKind::Unsupported,
        "vsock is only available on Linux",
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn writes_hello_frame() {
        let mut out = Vec::new();

        write_frame(&mut out, FrameKind::Hello, &[]).unwrap();

        assert_eq!(out, [b'S', b'C', b'D', b'T', 1, 1, 0, 0, 0, 0]);
    }

    #[test]
    fn writes_fatal_frame_with_payload() {
        let mut out = Vec::new();
        write_frame(&mut out, FrameKind::Fatal, b"fatal").unwrap();
        assert_eq!(
            out,
            [
                b'S', b'C', b'D', b'T', 1, 2, 0, 0, 0, 5, b'f', b'a', b't', b'a', b'l',
            ]
        );
    }
}
