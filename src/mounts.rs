//! Essential filesystem mounts for the guest init path.
//!
//! `guestd` runs as PID 1 and mounts only what it directly needs for its own
//! bootstrap: `/proc` to read kernel command-line settings.
//!
//! Workload filesystem environments (/dev, /sys, etc.) are set up by guestd
//! when launching a workload, not at init time. Writable paths come from an
//! overlayfs with a tmpfs upper layer over the read-only EROFS lower layer.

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

    /// Failed to create a directory needed as a mount point or overlay layer.
    #[error("failed to prepare directory {path}")]
    PrepareDir {
        path: &'static str,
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
const WORKLOAD_LOWER: MountSpec = MountSpec {
    target: "/mnt/lower",
    fstype: "erofs",
    source: "/dev/vdb",
    flags: libc::MS_RDONLY as libc::c_ulong | libc::MS_NOSUID as libc::c_ulong | libc::MS_NODEV as libc::c_ulong,
    data: None,
};

#[cfg(target_os = "linux")]
const WORKLOAD_UPPER: MountSpec = MountSpec {
    target: "/mnt/upper",
    fstype: "tmpfs",
    source: "tmpfs",
    flags: libc::MS_NOSUID as libc::c_ulong | libc::MS_NODEV as libc::c_ulong,
    data: Some("size=50%"),
};

#[cfg(target_os = "linux")]
const WORKLOAD_OVERLAY: MountSpec = MountSpec {
    target: "/workload",
    fstype: "overlay",
    source: "overlay",
    flags: libc::MS_NOSUID as libc::c_ulong | libc::MS_NODEV as libc::c_ulong,
    data: Some("lowerdir=/mnt/lower,upperdir=/mnt/upper/upper,workdir=/mnt/upper/work"),
};

#[cfg(target_os = "linux")]
// Pseudo-filesystems the workload needs after chroot. Writable paths such as
// /tmp, /run, /var/log, and /dev/shm are covered by the overlay upper layer.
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
];

#[cfg(target_os = "linux")]
fn prepare_dir(path: &'static str) -> Result<(), MountError> {
    std::fs::create_dir_all(path).map_err(|source| MountError::PrepareDir { path, source })
}

#[cfg(target_os = "linux")]
/// Mounts the workload runtime environment inside the workload root.
///
/// These mounts provide the standard Linux pseudo-filesystems that workload
/// binaries expect: /proc, /sys, /dev, and /dev/pts. They are mounted inside
/// `/workload/` so they appear at the correct paths after the child process
/// chroots into the overlay-merged workload filesystem.
pub fn mount_workload_env() -> Result<(), MountError> {
    // Scratch images may omit these directories; create them in the overlay
    // upper layer so the subsequent mounts have a target.
    prepare_dir("/workload/proc")?;
    prepare_dir("/workload/sys")?;
    prepare_dir("/workload/dev")?;

    for spec in WORKLOAD_ENV_MOUNTS {
        mount_one(spec)?;

        // After devtmpfs is mounted at /workload/dev, create the subdirectory
        // that devpts needs as a mount point. Also create /dev/shm so apps that
        // expect the path can write into the overlay upper layer.
        if spec.target == "/workload/dev" && std::path::Path::new("/workload/dev").exists() {
            prepare_dir("/workload/dev/pts")?;
            prepare_dir("/workload/dev/shm")?;
        }
    }
    Ok(())
}

#[cfg(not(target_os = "linux"))]
pub fn mount_workload_env() -> Result<(), MountError> {
    Err(MountError::Unsupported)
}

#[cfg(target_os = "linux")]
/// Mounts the init-time Linux pseudo-filesystems required by guestd itself.
pub fn mount_init() -> Result<(), MountError> {
    for spec in ESSENTIAL_MOUNTS {
        mount_one(spec)?;
    }

    Ok(())
}

#[cfg(target_os = "linux")]
/// Mounts the workload filesystem as a writable overlay at `/workload`.
///
/// `scaled` attaches the materialized workload artifact as the second virtio-blk
/// drive. The kernel exposes it as `/dev/vdb` inside the guest. This function
/// mounts that image read-only as the overlay lower layer, places a tmpfs upper
/// layer on top, and mounts the merged overlay at `/workload` so guestd can
/// chroot the workload process into a fully writable root filesystem. Writes are
/// ephemeral and discarded when the guest exits.
pub fn mount_workload() -> Result<(), MountError> {
    mount_one(&WORKLOAD_LOWER)?;
    mount_one(&WORKLOAD_UPPER)?;

    // Overlay requires upperdir and workdir on the same filesystem, and they
    // must be distinct. Create both inside the upper tmpfs.
    prepare_dir("/mnt/upper/upper")?;
    prepare_dir("/mnt/upper/work")?;

    mount_one(&WORKLOAD_OVERLAY)
}

#[cfg(not(target_os = "linux"))]
pub fn mount_workload() -> Result<(), MountError> {
    Err(MountError::Unsupported)
}

#[cfg(not(target_os = "linux"))]
/// Reports that init-time guest filesystem setup requires Linux.
pub fn mount_init() -> Result<(), MountError> {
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

    Err(MountError::Mount { target: spec.target, source: err })
}
