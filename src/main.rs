//! guestd binary entrypoint for the early Linux guest bootstrap path.
//!
//! The entrypoint starts a current-thread async runtime, verifies it is running
//! as PID 1, connects the guest-to-host vsock channels, sends the hello frame,
//! then runs `boot` followed by `run_workload`. Any error from either step is
//! written to the vsock log channel before the process exits so the host can
//! capture it in guestd.log for diagnosis.

use guestd::{cmdline, control, mmds, mounts, network, vsock};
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

    #[error(transparent)]
    Launch(#[from] LaunchError),
}

#[derive(Debug, thiserror::Error)]
enum LaunchError {
    #[error("cannot launch workload: command is empty")]
    EmptyCommand,

    #[cfg(target_os = "linux")]
    #[error("invalid user {value:?}: expected numeric UID")]
    InvalidUser { value: String },

    #[cfg(target_os = "linux")]
    #[error("failed to spawn workload: {0}")]
    Spawn(#[source] std::io::Error),

    #[error("failed to encode terminal status: {0}")]
    EncodeTerminal(#[from] serde_json::Error),

    #[error("failed to wait on workload: {0}")]
    Wait(#[source] std::io::Error),

    #[error("failed to power off guest: {0}")]
    Reboot(#[source] std::io::Error),

    #[cfg(not(target_os = "linux"))]
    #[error("workload launch requires Linux")]
    Unsupported,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> Result<(), BootError> {
    if std::process::id() != 1 {
        return Err(BootError::NotPid1);
    }

    let mut channels = vsock::connect_channels()?;
    vsock::send_hello(&mut channels)?;

    if let Err(e) = async {
        let config = boot().await?;
        run_workload(&mut channels, &config).await
    }
    .await
    {
        report_fatal(&mut channels, &e);
        return Err(e);
    }

    unreachable!("run_workload powers off the guest on success");
}

fn report_fatal(channels: &mut vsock::Channels, err: &BootError) {
    let msg = format!("guestd: fatal: {err}\n");
    let _ = vsock::write_log(channels, msg.as_bytes());
    let _ = vsock::send_fatal(channels, err.to_string().as_bytes());
}

async fn boot() -> Result<mmds::RuntimeConfig, BootError> {
    mounts::mount_init()?;

    let bootstrap = cmdline::read_bootstrap()?;

    network::configure(bootstrap).await?;

    let client = mmds::Client::new(bootstrap.mmds_addr);
    Ok(client.fetch_runtime().await?)
}

async fn run_workload(channels: &mut vsock::Channels, config: &mmds::RuntimeConfig) -> Result<(), BootError> {
    if config.command.is_empty() {
        return Err(BootError::Launch(LaunchError::EmptyCommand));
    }

    mounts::mount_workload()?;
    mounts::mount_workload_env()?;

    let mut child = spawn_workload(config)?;
    let pid = child.id().unwrap_or(0);

    let msg = format!("guestd: workload launched pid={}\n", pid);
    vsock::write_log(channels, msg.as_bytes())?;

    let status = child.wait().await.map_err(LaunchError::Wait)?;
    let payload = control::encode_terminal_payload(status).map_err(|e| BootError::Launch(e.into()))?;
    vsock::send_exit(channels, &payload)?;

    vsock::write_log(channels, b"guestd: workload exited\n")?;

    power_off().map_err(LaunchError::Reboot)?;
    unreachable!("power_off returns only on failure");
}

#[cfg(target_os = "linux")]
fn power_off() -> Result<(), std::io::Error> {
    // SAFETY: sync(2) and reboot(2) are the standard Linux sequence for
    // requesting a clean power-off from PID 1 inside a microVM.
    let sync_rc = unsafe { libc::sync() };
    if sync_rc != 0 {
        return Err(std::io::Error::last_os_error());
    }

    let reboot_rc = unsafe { libc::reboot(libc::LINUX_REBOOT_CMD_POWER_OFF) };
    if reboot_rc != 0 {
        return Err(std::io::Error::last_os_error());
    }

    Ok(())
}

#[cfg(not(target_os = "linux"))]
fn power_off() -> Result<(), std::io::Error> {
    Err(std::io::Error::new(std::io::ErrorKind::Unsupported, "power off requires Linux"))
}

#[cfg(target_os = "linux")]
fn spawn_workload(config: &mmds::RuntimeConfig) -> Result<tokio::process::Child, LaunchError> {
    use tokio::process::Command;

    let mut cmd = Command::new(&config.command[0]);
    cmd.args(&config.command[1..]);

    // Chroot into the mounted workload filesystem so all paths resolve
    // correctly from the OCI image's perspective.

    unsafe {
        cmd.pre_exec(|| {
            if libc::chroot(c"/workload".as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            if libc::chdir(c"/".as_ptr()) != 0 {
                return Err(std::io::Error::last_os_error());
            }
            Ok(())
        });
    }

    if let Some(ref dir) = config.working_dir {
        cmd.current_dir(dir);
    }

    if let Some(ref env) = config.env {
        cmd.env_clear();
        cmd.envs(env);
    }

    if let Some(ref user) = config.user {
        let uid = user.parse::<u32>().map_err(|_| LaunchError::InvalidUser { value: user.clone() })?;
        cmd.uid(uid);
    }

    cmd.spawn().map_err(LaunchError::Spawn)
}

#[cfg(not(target_os = "linux"))]
fn spawn_workload(_config: &mmds::RuntimeConfig) -> Result<tokio::process::Child, LaunchError> {
    Err(LaunchError::Unsupported)
}
