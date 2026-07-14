#!/usr/bin/env bash

set -euo pipefail

# Require both positional arguments; exit with usage message if either is missing.
binary="${1:?usage: build-rootfs.sh <guestd-binary> <output.erofs>}"
output="${2:?usage: build-rootfs.sh <guestd-binary> <output.erofs>}"


# Create a temporary directory for the rootfs build; clean it up automatically on exit.
rootfs="$(mktemp -d)"
trap 'rm -rf "$rootfs"' EXIT


# Create the minimal filesystem hierarchy and install guestd as /sbin/init.
# /mnt/lower and /mnt/upper are staging mount points for the workload overlay:
# EROFS lower layer, tmpfs upper layer, then overlay merged at /workload.
mkdir -p "$rootfs"/{sbin,proc,dev,workload,mnt/lower,mnt/upper}
install -m 0755 "$binary" "$rootfs/sbin/init"


# Build a compressed erofs image from the rootfs tree and report the output path.
mkfs.erofs --all-root -T 0 -z lz4 "$output" "$rootfs"
echo "built $output"


