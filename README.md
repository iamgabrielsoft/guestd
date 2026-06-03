# guestd

[![CI](https://github.com/spacescale/guestd/actions/workflows/CI.yaml/badge.svg)](https://github.com/spacescale/guestd/actions/workflows/CI.yaml)

`guestd` is the PID 1 guest runtime for SpaceScale Firecracker microVMs. It is
the first userspace process inside the guest, so it owns the small amount of
boot work needed before a workload or future Machine supervisor can run.

The goal is not to become a full Linux init system. `guestd` stays focused on
the SpaceScale guest contract: prove the guest is alive, prepare the minimum
Linux runtime environment, configure the host-provided network path, read
Firecracker metadata, and then stay alive as init while later supervisor work is
added.

## Responsibilities

During early boot, `guestd` currently does the following work:

- verifies it is running as PID 1
- connects the host vsock control and log channels
- sends the guest-to-host hello frame
- mounts essential Linux pseudo-filesystems
- parses `guestd.*` kernel command-line bootstrap keys
- configures loopback and the Firecracker `eth0` interface
- fetches Firecracker MMDSv2 boot metadata
- reports bootstrap readiness over the log channel
- waits forever so the guest has a real init process

This is intentionally a narrow foundation. Workload launch, long-running log
shipping, shutdown/status reporting, and future Machine capabilities should be
built on top of this boot path instead of being mixed into the early setup code.

## Boot Flow

The current boot flow is linear and deliberately easy to follow:

1. Check that `guestd` is PID 1.
2. Connect to the host vsock control and log ports.
3. Send the hello control frame expected by `scaled`.
4. Mount `/proc`, `/sys`, `/dev`, `/run`, `/tmp`, and related pseudo-filesystems.
5. Read and parse the `guestd.*` kernel command-line values.
6. Configure guest networking from those boot values.
7. Fetch MMDSv2 metadata from Firecracker.
8. Write the bootstrap readiness log line.
9. Wait forever as the guest init process.

Each step fails the boot path if its required setup cannot be completed. That is
intentional: silent partial boot is harder to debug than a direct failure with a
specific error.

## Host/Guest Contract

`scaled` owns the Firecracker host-side setup. `guestd` only consumes the stable
contract that `scaled` passes into the guest.

### Kernel Args

`scaled` passes early network settings through the kernel command line:

```text
guestd.ipv4=<ip>/<prefix>
guestd.gateway=<ip>
guestd.mmds=<ip>
```

Today that is shaped like:

```text
guestd.ipv4=172.16.0.2/30
guestd.gateway=172.16.0.1
guestd.mmds=169.254.169.254
```

`guestd` uses these values to configure `eth0`, install the default route, and
connect to the Firecracker metadata service.

### Vsock

`guestd` connects back to the host through Firecracker vsock:

```text
host CID:      2
control port: 10000
log port:     10001
```

The control port carries framed guest lifecycle messages. The log port carries
raw log bytes such as readiness messages.

### MMDS

Firecracker MMDS is a host-backed metadata service that appears inside the guest
as a plain HTTP endpoint. `scaled` configures MMDS before boot and exposes it on
the guest network interface.

`guestd` uses MMDSv2, which means it first requests a session token:

```text
PUT /latest/api/token
```

Then it uses that token to read boot metadata. The current metadata keys are:

```text
version
microvm_id
```

This metadata is still small on purpose. A fuller workload launch contract will
be added later when the host-side metadata shape is ready.

## Logs

Normal bootstrap logs are written over the vsock log channel. On the host side,
`scaled` stores those bytes in the microVM workspace as `guestd.log`.

If `guestd` fails before the log channel is ready, it writes the fatal bootstrap
error to stderr. In Firecracker this is visible through the serial or jailed
process diagnostics, depending on how the VM was launched.

The normal success path is intentionally quiet. It should report lifecycle
checkpoints, not every syscall or internal step.

## Development

Run the standard checks before opening or merging a branch:

```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo check --target x86_64-unknown-linux-musl --locked
```

The release target is `x86_64-unknown-linux-musl`. Local macOS builds may not be
able to link that target, but `cargo check --target x86_64-unknown-linux-musl`
still verifies the code for the release target. The GitHub release workflow runs
the real musl build on Ubuntu.

## Release

Releases are tag-driven. Pushing a `v*` tag on `main` runs the release workflow,
builds the static musl binary, and uploads a GitHub release asset named like:

```text
guestd-v0.1.0-x86_64-linux-musl
```

`guestd` publishes the binary only. Rootfs creation, ext4 packaging, runtime
bucket publishing, and `scaled` runtime asset selection are owned outside this
repository.

## Non-Goals And Current Limitations

`guestd` is still an early guest runtime, not a complete supervisor. Current
limitations are explicit:

- it is not a general-purpose init system
- it is not a full HTTP client
- it is Linux and Firecracker focused
- it does not target Windows portability
- it does not launch workloads yet
- it does not stream workload stdout/stderr yet
- it does not report shutdown or runtime status yet

These are expected gaps. The current foundation is meant to stay small while the
shared SpaceScale compute contract grows around Ignite workloads and future
SpaceScale Machines.
