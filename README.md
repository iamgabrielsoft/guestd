
[![CI](https://github.com/spacescale/guestd/actions/workflows/CI.yaml/badge.svg)](https://github.com/spacescale/guestd/actions/workflows/CI.yaml)   
# guestd

`guestd` is the guest runtime that boots inside a SpaceScale microVM. It brings the guest to a ready state and speaks the host↔guest contract used by
SpaceScale’s  host daemon. Its behavior is intentionally narrow and is mostly shaped by that contract.

