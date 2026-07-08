//! Vsock transport for guest-to-host communication.
//!
//! Firecracker maps guest vsock connections to Unix sockets owned by `scaled`.
//! This module owns connecting to the host CID and writing control/log bytes.
//! Frame encoding lives in `control`; guest IP setup will live in `network`.

use crate::control::{self, FrameKind};
use std::fs::File;
use std::io::{self, Write};
use thiserror::Error;

/// Errors that can occur while opening or writing guest-to-host vsock channels.
#[derive(Debug, Error)]
pub enum VsockError {
    #[error("vsock is only available on Linux")]
    Unsupported,

    #[error("failed to create vsock socket for port {port}: {source}")]
    CreateSocket {
        port: u32,
        #[source]
        source: io::Error,
    },

    #[error("failed to connect vsock port {port}: {source}")]
    Connect {
        port: u32,
        #[source]
        source: io::Error,
    },

    #[error(transparent)]
    Control(#[from] control::ControlError),

    #[error("failed to write control frame: {source}")]
    WriteControl {
        #[source]
        source: io::Error,
    },

    #[error("failed to write log bytes: {source}")]
    WriteLog {
        #[source]
        source: io::Error,
    },
}

pub const HOST_CID: u32 = 2;
pub const CONTROL_PORT: u32 = 10000;
pub const LOG_PORT: u32 = 10001;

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
/// If `AF_VSOCK` is unavailable, this returns `VsockError::Unsupported`. On
/// Linux, failures usually mean the host side did not create the matching
/// Firecracker vsock listener, the guest kernel lacks vsock support, or the
/// socket syscall/connect syscall returned an OS error.
pub fn connect_channels() -> Result<Channels, VsockError> {
    Ok(Channels { control: connect_port(CONTROL_PORT)?, log: connect_port(LOG_PORT)? })
}

pub fn send_hello(channels: &mut Channels) -> Result<(), VsockError> {
    write_frame(&mut channels.control, FrameKind::Hello, &[])
}

pub fn send_fatal(channels: &mut Channels, payload: &[u8]) -> Result<(), VsockError> {
    write_frame(&mut channels.control, FrameKind::Fatal, payload)
}

pub fn send_exit(channels: &mut Channels, payload: &[u8]) -> Result<(), VsockError> {
    write_frame(&mut channels.control, FrameKind::Exit, payload)
}

pub fn write_log(channels: &mut Channels, message: &[u8]) -> Result<(), VsockError> {
    channels.log.write_all(message).map_err(|source| VsockError::WriteLog { source })
}

fn write_frame<W: Write>(writer: &mut W, kind: FrameKind, payload: &[u8]) -> Result<(), VsockError> {
    let header = control::encode_header(kind, payload.len())?;
    writer.write_all(&header).map_err(|source| VsockError::WriteControl { source })?;
    writer.write_all(payload).map_err(|source| VsockError::WriteControl { source })
}

#[cfg(target_os = "linux")]
fn connect_port(port: u32) -> Result<File, VsockError> {
    use std::os::fd::FromRawFd;

    // SAFETY: This block crosses the Rust/libc boundary to create and connect a
    // Linux AF_VSOCK socket. Each libc return value is checked before use. On a
    // connect failure, the raw fd is closed before returning. On success,
    // File::from_raw_fd takes sole ownership of the connected fd, so this code
    // must not close fd manually after that point.
    unsafe {
        let fd = libc::socket(libc::AF_VSOCK, libc::SOCK_STREAM | libc::SOCK_CLOEXEC, 0);

        if fd < 0 {
            return Err(VsockError::CreateSocket { port, source: io::Error::last_os_error() });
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
            &addr as *const libc::sockaddr_vm as *const libc::sockaddr,
            std::mem::size_of::<libc::sockaddr_vm>() as libc::socklen_t,
        );

        if rc < 0 {
            let err = io::Error::last_os_error();
            libc::close(fd);
            return Err(VsockError::Connect { port, source: err });
        }

        Ok(File::from_raw_fd(fd))
    }
}

#[cfg(not(target_os = "linux"))]
fn connect_port(_port: u32) -> Result<File, VsockError> {
    Err(VsockError::Unsupported)
}
#[rustfmt::skip]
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

        assert_eq!(out, [b'S', b'C', b'D', b'T', 1, 2, 0, 0, 0, 5, b'f', b'a', b't', b'a', b'l', ]);
    }

    #[test]
    fn writes_exit_frame_with_payload() {
        let mut out = Vec::new();
        write_frame(&mut out, FrameKind::Exit, br#"{"exit_code":0}"#).unwrap();

        assert_eq!(
            out,
            [
                b'S', b'C', b'D', b'T', 1, 3, 0, 0, 0, 15, b'{', b'"', b'e', b'x', b'i', b't', b'_', b'c', b'o',
                b'd', b'e', b'"', b':', b'0', b'}',
            ]
        );
    }
}
