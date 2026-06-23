//! Guest network configuration for the Linux boot path.
//!
//! `scaled` passes the guest address, prefix, gateway, and MMDS address through
//! kernel command-line bootstrap keys. This module applies those values to the
//! interfaces Firecracker exposes inside the guest.

use crate::cmdline::Bootstrap;
#[cfg(target_os = "linux")]
pub use linux::configure;
use std::io;
use std::net::Ipv4Addr;
use thiserror::Error;

#[derive(Debug, Error)]
pub enum NetworkError {
    #[error("guest network configuration requires Linux")]
    Unsupported,

    #[error("failed to open route netlink connection: {source}")]
    OpenNetlink {
        #[source]
        source: io::Error,
    },

    #[error("network interface {name} not found")]
    InterfaceNotFound { name: &'static str },

    #[error("failed to query network interface {name}: {source}")]
    QueryInterface {
        name: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("failed to set network interface {name} up: {source}")]
    SetLinkUp {
        name: &'static str,
        #[source]
        source: io::Error,
    },

    #[error("failed to add IPv4 address {address}/{prefix_len} to {name}: {source}")]
    AddIpv4Address {
        name: &'static str,
        address: Ipv4Addr,
        prefix_len: u8,
        #[source]
        source: io::Error,
    },

    #[error("failed to add default route through {gateway} on {name}: {source}")]
    AddDefaultRoute {
        name: &'static str,
        gateway: Ipv4Addr,
        #[source]
        source: io::Error,
    },

    #[error("failed to add MMDS route for {mmds_addr}: {source}")]
    AddMmdsRoute {
        mmds_addr: Ipv4Addr,
        #[source]
        source: io::Error,
    },
}

#[cfg(target_os = "linux")]
mod linux {
    use super::*;
    use futures_util::stream::TryStreamExt;
    use rtnetlink::packet_route::route::{RouteMessage, RouteScope};
    use rtnetlink::packet_route::{address::AddressScope, route::RouteProtocol};
    use rtnetlink::{Handle, LinkUnspec, RouteMessageBuilder, new_connection};
    use std::net::IpAddr;

    const LOOPBACK_INTERFACE: &str = "lo";
    const GUEST_INTERFACE: &str = "eth0";

    /// Configures the Linux guest network from boot-provided settings.
    ///
    /// The host creates the guest interfaces before `guestd` starts and passes
    /// the static IPv4 settings through [`Bootstrap`]. This brings up `lo` and
    /// `eth0`, assigns `127.0.0.1/8` to loopback, assigns the boot-provided
    /// address to `eth0`, and installs the default route through the host-side
    /// gateway.
    ///
    /// MMDS is not contacted here. This function only makes the network path
    /// reachable; metadata fetching and workload interpretation belong to later
    /// supervisor code.
    ///
    /// Netlink operations are awaited in order, so a rejected link, address, or
    /// route update fails boot instead of leaving silent partial network state.
    pub async fn configure(bootstrap: Bootstrap) -> Result<(), NetworkError> {
        // rtnetlink splits one NETLINK_ROUTE socket into two pieces:
        // - `connection` owns the async socket driver that reads and writes the
        //   kernel socket.
        // - `handle` is the API used below to ask Linux for link, address, and
        //   route changes.
        // The third value is for unsolicited kernel messages; guestd does not
        // subscribe to network change events during boot, so it is ignored.
        let (connection, handle, _) = new_connection().map_err(|source| NetworkError::OpenNetlink { source })?;

        // The handle requests below only complete if the connection driver is
        // running. Spawning it lets Tokio poll the netlink socket in the
        // background while this function awaits individual request ACKs.
        // `_connection_task` keeps the JoinHandle intentionally unused: this is
        // a socket driver task, not a result-producing boot step.
        let _connection_task = tokio::spawn(connection);

        // Netlink updates use numeric interface indexes, not names. Resolve the
        // stable names from the boot contract before issuing link/address/route
        // requests.
        let lo_index = link_index(&handle, LOOPBACK_INTERFACE).await?;
        let eth0_index = link_index(&handle, GUEST_INTERFACE).await?;

        set_link_up(&handle, LOOPBACK_INTERFACE, lo_index).await?;
        add_ipv4_address(&handle, LOOPBACK_INTERFACE, lo_index, Ipv4Addr::new(127, 0, 0, 1), 8, AddressScope::Host)
            .await?;

        set_link_up(&handle, GUEST_INTERFACE, eth0_index).await?;
        add_ipv4_address(
            &handle,
            GUEST_INTERFACE,
            eth0_index,
            bootstrap.ipv4_addr,
            bootstrap.prefix_len,
            AddressScope::Universe,
        )
        .await?;

        add_default_route(&handle, GUEST_INTERFACE, eth0_index, bootstrap.gateway).await?;
        add_mmds_route(&handle, eth0_index, bootstrap.mmds_addr).await
    }

    async fn set_link_up(handle: &Handle, name: &'static str, ifindex: u32) -> Result<(), NetworkError> {
        // Equivalent to `ip link set dev <name> up`. LinkUnspec targets an
        // existing interface by index and sets only the IFF_UP flag.
        handle
            .link()
            .set(LinkUnspec::new_with_index(ifindex).up().build())
            .execute()
            .await
            .map_err(|err| NetworkError::SetLinkUp { name, source: netlink_error(err) })
    }

    async fn link_index(handle: &Handle, name: &'static str) -> Result<u32, NetworkError> {
        // Equivalent to asking Linux for `ip link show dev <name>`. The request
        // returns a stream because netlink dump operations can produce multiple
        // messages, but a name match should yield at most one interface.
        let mut links = handle.link().get().match_name(name.to_string()).execute();

        let Some(link) =
            links.try_next().await.map_err(|err| NetworkError::QueryInterface { name, source: netlink_error(err) })?
        else {
            return Err(NetworkError::InterfaceNotFound { name });
        };

        Ok(link.header.index)
    }

    async fn add_ipv4_address(
        handle: &Handle, name: &'static str, ifindex: u32, address: Ipv4Addr, prefix_len: u8, scope: AddressScope,
    ) -> Result<(), NetworkError> {
        // Equivalent to `ip address replace <address>/<prefix_len> dev <name>`.
        // `.replace()` makes boot idempotent when the address already exists.
        let mut request = handle.address().add(ifindex, IpAddr::V4(address), prefix_len).replace();

        // rtnetlink builds the common address attributes for us. Scope is the
        // one field this boot path needs to set explicitly: loopback is host
        // scope, while eth0 is reachable beyond this guest.
        request.message_mut().header.scope = scope;

        request.execute().await.map_err(|err| NetworkError::AddIpv4Address {
            name,
            address,
            prefix_len,
            source: netlink_error(err),
        })
    }

    async fn add_default_route(
        handle: &Handle, name: &'static str, ifindex: u32, gateway: Ipv4Addr,
    ) -> Result<(), NetworkError> {
        // Equivalent to `ip route add default via <gateway> dev <name>`. The
        // destination prefix is left as the builder default, which is 0.0.0.0/0
        // for an IPv4 route.
        let route = RouteMessageBuilder::<Ipv4Addr>::new()
            .gateway(gateway)
            .output_interface(ifindex)
            .protocol(RouteProtocol::Boot)
            .build();

        // The kernel ACK is awaited here, so boot fails immediately if Linux
        // rejects the route instead of discovering the missing path later.
        handle.route().add(route).execute().await.map_err(|err| NetworkError::AddDefaultRoute {
            name,
            gateway,
            source: netlink_error(err),
        })
    }

    async fn add_mmds_route(handle: &Handle, ifindex: u32, mmds_addr: Ipv4Addr) -> Result<(), NetworkError> {
        // Equivalent to `ip route add 169.254.169.254/32 dev eth0 scope link`.
        // Firecracker intercepts traffic destined for the MMDS IP at the vNIC
        // level. A direct link-scope host route is required so the kernel sends
        // the packet straight out eth0 rather than routing through the gateway

        let route = RouteMessageBuilder::<Ipv4Addr>::new()
            .destination_prefix(mmds_addr, 32)
            .output_interface(ifindex)
            .protocol(RouteProtocol::Boot)
            .scope(RouteScope::Link)
            .build();

        handle
            .route()
            .add(route)
            .execute()
            .await
            .map_err(|err| NetworkError::AddMmdsRoute { mmds_addr, source: netlink_error(err) })
    }

    fn netlink_error(err: rtnetlink::Error) -> io::Error {
        io::Error::other(err.to_string())
    }
}

#[cfg(not(target_os = "linux"))]
pub async fn configure(_bootstrap: Bootstrap) -> Result<(), NetworkError> {
    Err(NetworkError::Unsupported)
}
