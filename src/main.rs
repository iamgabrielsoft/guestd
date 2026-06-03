//! guestd binary entrypoint for the early Linux guest bootstrap path.
//!
//! The entrypoint starts a current-thread async runtime, verifies it is running
//! as PID 1, connects the guest-to-host vsock channels, mounts essential
//! pseudo-filesystems, parses kernel command-line bootstrap settings, reports
//! readiness to the host, and then waits for later supervisor work.

use guestd::{cmdline, mounts, network, vsock, mmds};
use thiserror::Error;

#[derive(Debug, Error)]
enum BootError {
    #[error("guestd must run as pid 1")]
    NotPid1,

    #[error(transparent)]
    Cmdline(#[from] cmdline::ReadError),

    #[error(transparent)]
    Mounts(#[from] mounts::MountError),

    #[error(transparent)]
    Vsock(#[from] vsock::VsockError),

    #[error(transparent)]
    Network(#[from] network::NetworkError),


    #[error(transparent)]
    Mmds(#[from] mmds::MmdsError),
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), BootError> {
    if std::process::id() != 1 {
        return Err(BootError::NotPid1);
    }

    let mut channels = vsock::connect_channels()?;
    vsock::send_hello(&mut channels)?;
    mounts::mount_essential()?;

    let bootstrap = cmdline::read_bootstrap()?;

    network::configure(bootstrap).await?;
    let _metadata = mmds::Client::new(bootstrap.mmds_addr).fetch_boot_metadata().await?;
    vsock::write_log(&mut channels, b"guestd: bootstrap ready\n")?;

    wait_forever().await
}

async fn wait_forever() -> ! {
    std::future::pending::<()>().await;
    unreachable!("pending future returned")
}
