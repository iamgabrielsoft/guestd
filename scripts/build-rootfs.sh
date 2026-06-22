#!/usr/bin/env bash

set -euo pipefail

# Require both positional arguments; exit with usage message if either is missing.
binary="${1:?usage: build-rootfs.sh <guestd-binary> <output.erofs>}"
output="${2:?usage: build-rootfs.sh <guestd-binary> <output.erofs>}"


# Create a temporary directory for the rootfs build; clean it up automatically on exit.
rootfs="$(mktemp -d)"
trap 'rm -rf "$rootfs"' EXIT


# Install the guest daemon as /sbin/init and create the minimal filesystem hierarchy.
install -m 0755 "$binary" "$rootfs/sbin/init"
mkdir -p "$rootfs"/{proc,sys,dev/pts,dev/mqueue,dev/shm,run,tmp}


# Build a compressed erofs image from the rootfs tree and report the output path.
mkfs.erofs --all-root -T 0 --all-time -z lz4 "$output" "$rootfs"
echo "built $output"


