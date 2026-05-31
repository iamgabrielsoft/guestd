//! guestd binary entrypoint for the early Linux guest bootstrap path.
//!
//! The entrypoint verifies it is running as PID 1, connects the guest-to-host
//! vsock channels, mounts essential pseudo-filesystems, parses kernel
//! command-line bootstrap settings, reports readiness to the host, and then
//! waits for later supervisor work.

use guestd::{cmdline, mounts, vsock};
use std::io;

fn main() {
    if let Err(err) = run() {
        eprintln!("guestd: fatal bootstrap error: {err}");
        std::process::exit(1);
    }
}

fn run() -> io::Result<()> {
    if std::process::id() != 1 {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "guestd must run as pid 1",
        ));
    }

    let mut channels = vsock::connect_channels()?;
    vsock::send_hello(&mut channels)?;
    mounts::mount_essential()?;

    let _bootstrap = cmdline::read_bootstrap().map_err(|err| match err {
        cmdline::ReadError::Io(err) => err,
        cmdline::ReadError::CmdlineTooLong => io::Error::new(
            io::ErrorKind::InvalidData,
            "kernel command line is too long",
        ),
        cmdline::ReadError::Parse(err) => io::Error::new(
            io::ErrorKind::InvalidData,
            format!("invalid guestd bootstrap command line: {err:?}"),
        ),
    })?;
    vsock::write_log(&mut channels, b"guestd: bootstrap ready\n")?;

    wait_forever()
}

#[cfg(target_os = "linux")]
fn wait_forever() -> ! {
    loop {
        // SAFETY: pause(2) has no Rust aliasing or memory-safety requirements;
        // it only blocks until Linux delivers a signal to this process.
        unsafe {
            libc::pause();
        }
    }
}

#[cfg(not(target_os = "linux"))]
fn wait_forever() -> ! {
    loop {
        std::thread::park();
    }
}
