//! Essential filesystem mounts for the guest init path.
//!
//! `guestd` runs as PID 1 and mounts only what it directly needs for its own
//! bootstrap: `/proc` to read kernel command-line settings.
//!
//! Workload filesystem environments (/dev, /sys, /tmp, /run, etc.) are set up
//! by guestd when launching a workload, not at init time.

#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::io;
use thiserror::Error;

/// Errors that can occur while preparing essential guest filesystems.
#[derive(Debug, Error)]
pub enum MountError {
    /// A static mount argument contained an interior NUL byte and cannot be
    /// passed to the C `mount(2)` ABI.
    #[error("invalid C string for mount field {field}")]
    InvalidCString {
        field: &'static str,
        #[source]
        source: std::ffi::NulError,
    },

    /// Linux rejected the mount syscall for the target mount point.
    #[error("failed to mount {target}")]
    Mount {
        target: &'static str,
        #[source]
        source: io::Error,
    },

    /// The current target OS does not provide Linux mount semantics.
    #[error("mounting guest filesystems requires Linux")]
    Unsupported,
}

#[cfg(target_os = "linux")]
struct MountSpec {
    // Absolute path where the filesystem is mounted inside the guest.
    target: &'static str,
    // Linux filesystem type passed to mount(2), for example `proc` or `tmpfs`.
    fstype: &'static str,
    // Source argument passed to mount(2). Pseudo-filesystems conventionally use
    // their filesystem name here instead of a real block device path.
    source: &'static str,
    // mount(2) flags. Keep this as libc::c_ulong to match the Linux ABI.
    flags: libc::c_ulong,
    // Optional comma-separated filesystem-specific mount options.
    data: Option<&'static str>,
}

#[cfg(target_os = "linux")]
// Mount set for guestd bootstrap. Only /proc is required — guestd reads
// /proc/cmdline to obtain network settings from the kernel command line.
const ESSENTIAL_MOUNTS: &[MountSpec] = &[MountSpec {
    // /proc exposes process and kernel runtime state. guestd reads
    // /proc/cmdline to obtain bootstrap network settings passed by scaled.
    target: "/proc",
    fstype: "proc",
    source: "proc",
    flags: libc::MS_NOSUID as libc::c_ulong | libc::MS_NODEV as libc::c_ulong | libc::MS_NOEXEC as libc::c_ulong,
    data: None,
}];

#[cfg(target_os = "linux")]
const WORKLOAD_MOUNT: MountSpec = MountSpec {
    target: "/workload",
    fstype: "erofs",
    source: "/dev/vdb",
    flags: libc::MS_RDONLY as libc::c_ulong | libc::MS_NOSUID as libc::c_ulong | libc::MS_NODEV as libc::c_ulong,
    data: None,
};

#[cfg(target_os = "linux")]
const WORKLOAD_ENV_MOUNTS: &[MountSpec] = &[
    MountSpec {
        target: "/workload/proc",
        fstype: "proc",
        source: "proc",
        flags: libc::MS_NOSUID as libc::c_ulong | libc::MS_NODEV as libc::c_ulong | libc::MS_NOEXEC as libc::c_ulong,
        data: None,
    },
    MountSpec {
        target: "/workload/sys",
        fstype: "sysfs",
        source: "sysfs",
        flags: libc::MS_NOSUID as libc::c_ulong | libc::MS_NODEV as libc::c_ulong | libc::MS_NOEXEC as libc::c_ulong,
        data: None,
    },
    MountSpec {
        target: "/workload/dev",
        fstype: "devtmpfs",
        source: "devtmpfs",
        flags: libc::MS_NOSUID as libc::c_ulong,
        data: None,
    },
    MountSpec {
        target: "/workload/dev/pts",
        fstype: "devpts",
        source: "devpts",
        flags: libc::MS_NOSUID as libc::c_ulong | libc::MS_NOEXEC as libc::c_ulong,
        data: None,
    },
    MountSpec {
        target: "/workload/dev/shm",
        fstype: "tmpfs",
        source: "shm",
        flags: libc::MS_NOSUID as libc::c_ulong | libc::MS_NODEV as libc::c_ulong,
        data: None,
    },
    MountSpec {
        target: "/workload/tmp",
        fstype: "tmpfs",
        source: "tmpfs",
        flags: libc::MS_NOSUID as libc::c_ulong | libc::MS_NODEV as libc::c_ulong,
        data: None,
    },
    MountSpec {
        target: "/workload/run",
        fstype: "tmpfs",
        source: "tmpfs",
        flags: libc::MS_NOSUID as libc::c_ulong | libc::MS_NODEV as libc::c_ulong,
        data: None,
    },
];

#[cfg(target_os = "linux")]
/// Mounts the workload runtime environment inside the workload root.
///
/// These mounts provide the standard Linux filesystem layout that workload
/// binaries expect: /proc, /sys, /dev, /dev/pts, /dev/shm, /tmp, and /run.
/// They are mounted inside `/workload/` so they appear at the correct paths
/// after the child process chroots into the workload filesystem.
pub fn mount_workload_env() -> Result<(), MountError> {
    for spec in WORKLOAD_ENV_MOUNTS {
        mount_one(spec)?;

        // After devtmpfs is mounted at /workload/dev, create the subdirectories
        // that devpts and shm need as mount points. devtmpfs starts empty so
        // these don't exist yet.
        if spec.target == "/workload/dev" && std::path::Path::new("/workload/dev").exists() {
            std::fs::create_dir_all("/workload/dev/pts")
                .map_err(|e| MountError::Mount { target: "/workload/dev/pts", source: e })?;
            std::fs::create_dir_all("/workload/dev/shm")
                .map_err(|e| MountError::Mount { target: "/workload/dev/shm", source: e })?;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn mount_workload_env() -> Result<(), MountError> {
    Err(MountError::Unsupported)
}

#[cfg(target_os = "linux")]
/// Mounts the essential Linux pseudo-filesystems required by guestd.
pub fn mount_essential() -> Result<(), MountError> {
    for spec in ESSENTIAL_MOUNTS {
        mount_one(spec)?;
    }

    Ok(())
}

#[cfg(target_os = "linux")]
/// Mounts the workload EROFS image from `/dev/vdb` at `/workload`.
///
/// `scaled` attaches the materialized workload artifact as the second virtio-blk
/// drive. The kernel exposes it as `/dev/vdb` inside the guest. This function
/// mounts it read-only so guestd can later chroot the workload process into it
pub fn mount_workload() -> Result<(), MountError> {
    mount_one(&WORKLOAD_MOUNT)
}

#[cfg(not(target_os = "linux"))]
pub fn mount_workload() -> Result<(), MountError> {
    Err(MountError::Unsupported)
}

#[cfg(not(target_os = "linux"))]
/// Reports that essential guest filesystem setup requires Linux.
pub fn mount_essential() -> Result<(), MountError> {
    Err(MountError::Unsupported)
}

#[cfg(target_os = "linux")]
fn cstring(field: &'static str, value: &str) -> Result<CString, MountError> {
    CString::new(value).map_err(|source| MountError::InvalidCString { field, source })
}

#[cfg(target_os = "linux")]
fn mount_one(spec: &MountSpec) -> Result<(), MountError> {
    // libc::mount is a C/Linux function, so it cannot take Rust string values
    // directly. Convert each Rust string into a nul-terminated C string first.
    let source = cstring("source", spec.source)?;
    let target = cstring("target", spec.target)?;
    let fstype = cstring("fstype", spec.fstype)?;

    // Mount options are optional. When this MountSpec has options, convert them
    // to a C string too; otherwise keep the value as None.
    let data = match spec.data {
        Some(value) => Some(cstring("data", value)?),
        None => None,
    };

    // Linux mount(2) takes its optional filesystem-specific options as a
    // `const void *`. In Rust, `data` is an `Option<CString>`: `None` means
    // there are no options, so we pass a C NULL pointer; `Some(value)` means
    // we pass a pointer to the nul-terminated bytes owned by that `CString`.
    // `as_ref()` borrows the CString so it stays alive for the mount call, and
    // `cast()` changes `*const c_char` into the generic `*const c_void` type
    // expected by the C/Linux ABI without changing the address.
    let data_ptr: *const libc::c_void = data.as_ref().map_or(std::ptr::null(), |value| value.as_ptr().cast());

    // SAFETY: All pointers passed to mount(2) come from CString values created
    // above. Those CStrings are still alive for the whole call, so their
    // pointers are valid and nul-terminated while the kernel reads them.
    let rc = unsafe { libc::mount(source.as_ptr(), target.as_ptr(), fstype.as_ptr(), spec.flags, data_ptr) };

    if rc == 0 {
        return Ok(());
    }

    // A non-zero return means mount(2) failed. Convert the OS errno value into
    // Rust's standard io::Error type so callers get the real kernel error.
    let err = io::Error::last_os_error();

    // EBUSY commonly means the target is already mounted. That is good enough
    // for this setup path because the goal is for the mount to exist.
    if err.raw_os_error() == Some(libc::EBUSY) {
        return Ok(());
    }

    if err.raw_os_error() == Some(libc::ENOENT) {
        return Ok(()); // mount point doesn't exist in image skip
    }

    Err(MountError::Mount { target: spec.target, source: err })
}
