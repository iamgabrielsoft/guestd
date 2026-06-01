//! Kernel command-line parsing for guest bootstrap settings.
//!
//! `scaled` passes `guestd.*` keys to keep the host/guest boot contract explicit.
//! This module only owns reading and parsing those early bootstrap values.

use std::fs::File;
use std::io::{self, Read};
use std::net::Ipv4Addr;
use thiserror::Error;

/// Maximum accepted `/proc/cmdline` size before parsing bootstrap settings.
pub const MAX_CMDLINE_BYTES: usize = 1024;

/// Bootstrap network settings passed from scaled through the kernel command line.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Bootstrap {
    /// IPv4 address assigned to the primary guest interface.
    pub ipv4_addr: Ipv4Addr,
    /// CIDR prefix length for `ipv4_addr`.
    pub prefix_len: u8,
    /// Host-side gateway address used as the guest default route.
    pub gateway: Ipv4Addr,
    /// Firecracker metadata service address visible from inside the guest.
    pub mmds_addr: Ipv4Addr,
}

/// Errors that can occur while reading and parsing bootstrap settings.
#[derive(Debug, Error)]
pub enum ReadError {
    /// Reading `/proc/cmdline` failed before parsing could start.
    #[error("failed to read /proc/cmdline: {0}")]
    Io(#[from] io::Error),

    /// The command line exceeded the fixed bootstrap input limit.
    #[error("kernel command line is too long")]
    CmdlineTooLong,

    /// `/proc/cmdline` was read successfully, but `guestd.*` keys were invalid.
    #[error("invalid guestd bootstrap command line: {0}")]
    Parse(#[from] ParseError),
}

/// Parse errors for the `guestd.*` kernel command-line namespace.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Error)]
pub enum ParseError {
    #[error("empty kernel command line")]
    EmptyCmdline,

    #[error("missing guestd.ipv4")]
    MissingIpv4,

    #[error("missing guestd.gateway")]
    MissingGateway,

    #[error("missing guestd.mmds")]
    MissingMmds,

    #[error("duplicate guestd.ipv4")]
    DuplicateIpv4,

    #[error("duplicate guestd.gateway")]
    DuplicateGateway,

    #[error("duplicate guestd.mmds")]
    DuplicateMmds,

    #[error("empty guestd value")]
    EmptyValue,

    #[error("missing IPv4 prefix length")]
    MissingPrefixLen,

    #[error("invalid IPv4 prefix length")]
    InvalidPrefixLen,

    #[error("invalid guest IPv4 address")]
    InvalidIpv4,

    #[error("invalid gateway IPv4 address")]
    InvalidGateway,

    #[error("invalid MMDS IPv4 address")]
    InvalidMmds,
}

/// Reads `/proc/cmdline` and returns the guest bootstrap settings.
///
/// `scaled` passes early network configuration through `guestd.*` kernel
/// command-line keys. This function reads the Linux command line, rejects input
/// larger than `MAX_CMDLINE_BYTES`, and delegates the actual key parsing to
/// `parse`.
///
/// The read limit is one byte larger than `MAX_CMDLINE_BYTES` so an oversized
/// command line is reported as `ReadError::CmdlineTooLong` instead of being
/// silently truncated before parsing.
pub fn read_bootstrap() -> Result<Bootstrap, ReadError> {
    let file = File::open("/proc/cmdline")?;
    let mut raw = String::new();
    file.take((MAX_CMDLINE_BYTES + 1) as u64)
        .read_to_string(&mut raw)?;

    if raw.len() > MAX_CMDLINE_BYTES {
        return Err(ReadError::CmdlineTooLong);
    }

    parse(&raw).map_err(ReadError::Parse)
}

/// Parses guestd bootstrap settings from raw kernel command-line text.
pub fn parse(raw: &str) -> Result<Bootstrap, ParseError> {
    // `/proc/cmdline` is one whitespace-separated line of boot arguments.
    // We only care about our explicit guest bootstrap keys:
    // guestd.ipv4=<guest-ip>/<prefix-len>
    // guestd.gateway=<gateway-ip>
    // guestd.mmds=<metadata-service-ip>
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(ParseError::EmptyCmdline);
    }

    // Store parsed values as Options while scanning the command line. This lets
    // us distinguish three cases cleanly: missing key, duplicate key, or parsed
    // value present.
    let mut ipv4 = None;
    let mut gateway = None;
    let mut mmds = None;

    // Kernel arguments are separated by whitespace. Unrelated arguments like
    // `ro`, `quiet`, or `console=ttyS0` are ignored below.
    for token in raw.split_whitespace() {
        // Ignore bare flags without `=`, because they cannot contain a guestd
        // bootstrap value.
        let Some((key, value)) = token.split_once('=') else {
            continue;
        };

        // This parser owns only the `guestd.*` namespace. Other kernel options
        // may be valid for Linux or another agent, but they are not ours.
        if !key.starts_with("guestd.") {
            continue;
        }

        // A present-but-empty guestd key is treated as malformed input. This is
        // different from a missing key, because the host tried to configure the
        // value but sent an unusable value.
        if value.is_empty() {
            return Err(ParseError::EmptyValue);
        }

        match key {
            "guestd.ipv4" => {
                // The guest address includes its CIDR prefix, for example
                // `172.16.0.2/30`.
                if ipv4.is_some() {
                    return Err(ParseError::DuplicateIpv4);
                }
                ipv4 = Some(parse_ipv4_with_prefix(value)?);
            }

            "guestd.gateway" => {
                // Gateway is a plain IPv4 address without a prefix length.
                if gateway.is_some() {
                    return Err(ParseError::DuplicateGateway);
                }
                gateway = Some(parse_ipv4(value).map_err(|_| ParseError::InvalidGateway)?);
            }

            "guestd.mmds" => {
                // MMDS is the metadata service address. It is separate from the
                // default gateway even if both are reached through guest setup.
                if mmds.is_some() {
                    return Err(ParseError::DuplicateMmds);
                }
                mmds = Some(parse_ipv4(value).map_err(|_| ParseError::InvalidMmds)?);
            }
            // Future `guestd.*` keys are ignored for forward compatibility with
            // newer hosts that may pass options this version does not need yet.
            _ => {}
        }
    }

    // Convert the collected optional values into the final Bootstrap struct.
    // Each required key gets its own error so failures point to the exact
    // missing boot argument.
    let (ipv4_addr, prefix_len) = ipv4.ok_or(ParseError::MissingIpv4)?;

    Ok(Bootstrap {
        ipv4_addr,
        prefix_len,
        gateway: gateway.ok_or(ParseError::MissingGateway)?,
        mmds_addr: mmds.ok_or(ParseError::MissingMmds)?,
    })
}

fn parse_ipv4_with_prefix(value: &str) -> Result<(Ipv4Addr, u8), ParseError> {
    // guestd.ipv4 is encoded as CIDR-like input, for example `172.16.0.2/30`.
    // The slash is required because scaled needs both the guest address and the
    // prefix length to configure the interface correctly.
    let Some((ip, prefix)) = value.split_once('/') else {
        return Err(ParseError::MissingPrefixLen);
    };

    if ip.is_empty() || prefix.is_empty() {
        return Err(ParseError::MissingPrefixLen);
    };

    // IPv4 network prefixes are only valid from 0 to 32 bits. Parse as u8 first,
    // then reject numeric values outside the IPv4 range.
    let prefix_len = prefix
        .parse::<u8>()
        .map_err(|_| ParseError::InvalidPrefixLen)?;

    if prefix_len > 32 {
        return Err(ParseError::InvalidPrefixLen);
    }

    Ok((parse_ipv4(ip)?, prefix_len))
}

fn parse_ipv4(value: &str) -> Result<Ipv4Addr, ParseError> {
    value.parse().map_err(|_| ParseError::InvalidIpv4)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_valid_bootstrap() {
        let parsed =
            parse("ro quiet guestd.ipv4=172.16.0.2/30 guestd.gateway=172.16.0.1 guestd.mmds=169.254.169.254").unwrap();

        assert_eq!(
            parsed,
            Bootstrap {
                ipv4_addr: Ipv4Addr::new(172, 16, 0, 2),
                prefix_len: 30,
                gateway: Ipv4Addr::new(172, 16, 0, 1),
                mmds_addr: Ipv4Addr::new(169, 254, 169, 254),
            }
        );
    }

    #[test]
    fn ignores_unrelated_kernel_args() {
        let parsed = parse(
            "ro console=ttyS0 panic=-1 guestd.ipv4=10.0.0.2/24 guestd.gateway=10.0.0.1 guestd.mmds=169.254.169.254",
        )
        .unwrap();

        assert_eq!(
            parsed,
            Bootstrap {
                ipv4_addr: Ipv4Addr::new(10, 0, 0, 2),
                prefix_len: 24,
                gateway: Ipv4Addr::new(10, 0, 0, 1),
                mmds_addr: Ipv4Addr::new(169, 254, 169, 254),
            }
        );
    }

    #[test]
    fn rejects_missing_ipv4() {
        assert_eq!(
            parse("guestd.gateway=172.16.0.1 guestd.mmds=169.254.169.254"),
            Err(ParseError::MissingIpv4)
        );
    }

    #[test]
    fn rejects_duplicate_gateway() {
        assert_eq!(
            parse(
                "guestd.ipv4=172.16.0.2/30 guestd.gateway=172.16.0.1 guestd.gateway=172.16.0.3 guestd.mmds=169.254.169.254"
            ),
            Err(ParseError::DuplicateGateway)
        );
    }

    #[test]
    fn rejects_invalid_prefix() {
        assert_eq!(
            parse(
                "guestd.ipv4=172.16.0.2/99 guestd.gateway=172.16.0.1 guestd.mmds=169.254.169.254"
            ),
            Err(ParseError::InvalidPrefixLen)
        );
    }

    #[test]
    fn rejects_invalid_mmds() {
        assert_eq!(
            parse("guestd.ipv4=172.16.0.2/30 guestd.gateway=172.16.0.1 guestd.mmds=999.1.1.1"),
            Err(ParseError::InvalidMmds)
        );
    }
}
