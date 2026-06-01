//! Essential filesystem mounts for the guest init path.
//!
//! `guestd` runs as PID 1, so it must prepare the minimal Linux filesystem view
//! before later boot phases and workloads rely on `/proc`, `/sys`, `/dev`, `/run`,
//! and `/tmp`.

#[cfg(target_os = "linux")]
use std::ffi::CString;
use std::io;
use thiserror::Error;

/// Errors that can occur while preparing essential guest filesystems.
#[derive(Debug, Error)]
pub enum MountError {
    /// Creating the target directory for a mount failed.
    #[error("failed to create mount point {target}")]
    CreateMountPoint {
        target: &'static str,
        #[source]
        source: io::Error,
    },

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
// Minimal mount set required for a Linux guest userspace. Most mounts are locked
// down with NOSUID/NODEV/NOEXEC because they expose kernel state or scratch
// storage, not trusted executable program locations.
const ESSENTIAL_MOUNTS: &[MountSpec] = &[
    MountSpec {
        // /proc exposes process and kernel runtime state used by init code,
        // diagnostics, and common userspace tools.
        target: "/proc",
        fstype: "proc",
        source: "proc",
        flags: libc::MS_NOSUID as libc::c_ulong
            | libc::MS_NODEV as libc::c_ulong
            | libc::MS_NOEXEC as libc::c_ulong,
        data: None,
    },
    MountSpec {
        // /sys exposes kernel device and subsystem metadata. It is mounted
        // read/write for now because some early boot flows may need sysfs
        // interaction, but execution and device interpretation stay disabled.
        target: "/sys",
        fstype: "sysfs",
        source: "sysfs",
        flags: libc::MS_NOSUID as libc::c_ulong
            | libc::MS_NODEV as libc::c_ulong
            | libc::MS_NOEXEC as libc::c_ulong,
        data: None,
    },
    MountSpec {
        // devtmpfs asks the kernel to populate basic device nodes. This keeps
        // guestd from manually creating core devices like null, zero, or tty.
        target: "/dev",
        fstype: "devtmpfs",
        source: "devtmpfs",
        flags: libc::MS_NOSUID as libc::c_ulong,
        data: Some("mode=0755"),
    },
    MountSpec {
        // devpts provides pseudo-terminal devices under /dev/pts. The ptmx mode
        // allows standard PTY allocation paths used by shells and SSH sessions.
        target: "/dev/pts",
        fstype: "devpts",
        source: "devpts",
        flags: libc::MS_NOSUID as libc::c_ulong | libc::MS_NOEXEC as libc::c_ulong,
        data: Some("mode=620,ptmxmode=666"),
    },
    MountSpec {
        // POSIX message queues live in their own kernel filesystem. It is a
        // coordination surface, not a place to execute binaries or expose devices.
        target: "/dev/mqueue",
        fstype: "mqueue",
        source: "mqueue",
        flags: libc::MS_NOSUID as libc::c_ulong
            | libc::MS_NODEV as libc::c_ulong
            | libc::MS_NOEXEC as libc::c_ulong,
        data: None,
    },
    MountSpec {
        // /dev/shm is shared memory backed by tmpfs. 1777 matches normal Linux
        // shared scratch semantics: world-writable with sticky-bit protection.
        target: "/dev/shm",
        fstype: "tmpfs",
        source: "tmpfs",
        flags: libc::MS_NOSUID as libc::c_ulong
            | libc::MS_NODEV as libc::c_ulong
            | libc::MS_NOEXEC as libc::c_ulong,
        data: Some("mode=1777,size=64M"),
    },
    MountSpec {
        // /run stores volatile runtime state such as pid files and sockets. It
        // should disappear on reboot and should not allow devices or execution.
        target: "/run",
        fstype: "tmpfs",
        source: "tmpfs",
        flags: libc::MS_NOSUID as libc::c_ulong
            | libc::MS_NODEV as libc::c_ulong
            | libc::MS_NOEXEC as libc::c_ulong,
        data: Some("mode=0755,size=16M"),
    },
    MountSpec {
        // /tmp is writable scratch space. It allows execution because some build
        // tools and package scripts expect executable temporaries unless a later
        // policy decides to harden this further.
        target: "/tmp",
        fstype: "tmpfs",
        source: "tmpfs",
        flags: libc::MS_NOSUID as libc::c_ulong | libc::MS_NODEV as libc::c_ulong,
        data: Some("mode=1777,size=64M"),
    },
];

#[cfg(target_os = "linux")]
/// Mounts the essential Linux pseudo-filesystems required by guestd.
pub fn mount_essential() -> Result<(), MountError> {
    for spec in ESSENTIAL_MOUNTS {
        std::fs::create_dir_all(spec.target).map_err(|source| MountError::CreateMountPoint {
            target: spec.target,
            source,
        })?;
        mount_one(spec)?;
    }

    Ok(())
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
    let data_ptr: *const libc::c_void = data
        .as_ref()
        .map_or(std::ptr::null(), |value| value.as_ptr().cast());

    // SAFETY: All pointers passed to mount(2) come from CString values created
    // above. Those CStrings are still alive for the whole call, so their
    // pointers are valid and nul-terminated while the kernel reads them.
    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            fstype.as_ptr(),
            spec.flags,
            data_ptr,
        )
    };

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

    Err(MountError::Mount {
        target: spec.target,
        source: err,
    })
}
