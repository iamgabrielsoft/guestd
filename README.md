# guestd

[![CI](https://github.com/spacescale/guestd/actions/workflows/CI.yaml/badge.svg)](https://github.com/spacescale/guestd/actions/workflows/CI.yaml)

Firecracker guest init and workload supervisor for SpaceScale.

## Current State

`guestd` currently contains the early guest runtime pieces:

- control-frame encoding for the guest-to-host vsock protocol
- vsock control/log channel connection helpers
- Linux kernel command-line bootstrap parsing for `guestd.*` keys
- essential Linux pseudo-filesystem mount setup
- Linux guest network setup for loopback, eth0 static IPv4, and the default route
- PID 1 bootstrap wiring on a current-thread async runtime for hello, mounts, bootstrap parsing, and readiness log



```bash
cargo fmt --check
cargo clippy --all-targets -- -D warnings
cargo test --locked
cargo check --target x86_64-unknown-linux-musl --locked
```
