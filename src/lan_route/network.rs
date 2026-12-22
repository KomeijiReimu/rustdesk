use hbb_common::{tokio::net::TcpStream, Stream};
use std::net::Ipv4Addr;

pub(super) fn tcp_socket(stream: &Stream) -> Option<&TcpStream> {
    let Stream::Tcp(tcp) = stream else {
        return None;
    };
    tcp.0.get_ref().0.as_ref().tcp_socket()
}

pub(crate) fn route(stream: &Stream, direct: bool) -> &'static str {
    if !direct {
        return "Relay";
    }
    if let Some(s) = tcp_socket(stream) {
        if let (Ok(local), Ok(remote)) = (s.local_addr(), s.peer_addr()) {
            if matches!((local.ip(), remote.ip()), (std::net::IpAddr::V4(a), std::net::IpAddr::V4(b)) if a.is_private() && b.is_private())
            {
                return "Private/TCP";
            }
        }
    }
    "P2P"
}

pub(crate) fn label(stream: &Stream, direct: bool, transport: &'static str) -> &'static str {
    if !direct {
        return match stream {
            Stream::WebSocket(_) => "Relay/WebSocket",
            Stream::WebRTC(_) => "Relay/WebRTC",
            Stream::Tcp(_) => "Relay/TCP",
        };
    }
    if matches!(stream, Stream::WebRTC(rtc) if rtc.is_dedicated()) {
        return "WAN/WebRTC";
    }
    if let Some(socket) = tcp_socket(stream) {
        if route(stream, true) == "Private/TCP" {
            return "LAN/TCP";
        }
        if socket.peer_addr().is_ok_and(|a| hbb_common::secure_signal::public_ip(a.ip())) {
            return "WAN/TCP";
        }
    }
    transport
}

// The kernel's smoothed TCP RTT to the next hop (hbbr on a relay), not TestDelay.
pub(crate) fn transport_rtt_ms(stream: &Stream) -> Option<u32> {
    socket_rtt_ms(tcp_socket(stream)?)
}

pub(super) fn socket_rtt_ms(socket: &TcpStream) -> Option<u32> {
    if socket.peer_addr().ok()?.ip().is_loopback() {
        return None;
    }
    rtt_us(socket)
        .filter(|us| *us != 0)
        .map(|us| us.div_ceil(1000))
}

#[cfg(any(target_os = "linux", target_os = "android"))]
fn rtt_us(socket: &TcpStream) -> Option<u32> {
    use hbb_common::libc;
    use std::os::fd::AsRawFd;

    // The Linux UAPI through tcpi_rtt is identical on Android, including bionic
    // versions whose libc bindings don't expose the full tcp_info struct.
    let mut info = [0u32; 18];
    let mut size = std::mem::size_of_val(&info) as libc::socklen_t;
    let rc = unsafe {
        libc::getsockopt(
            socket.as_raw_fd(),
            libc::IPPROTO_TCP,
            libc::TCP_INFO,
            info.as_mut_ptr().cast(),
            &mut size,
        )
    };
    (rc == 0 && size as usize == std::mem::size_of_val(&info)).then_some(info[17])
}

#[cfg(windows)]
fn rtt_us(socket: &TcpStream) -> Option<u32> {
    use std::{mem::size_of_val, os::windows::io::AsRawSocket};
    use windows::Win32::Networking::WinSock::{TCP_INFO_v0, WSAIoctl, SIO_TCP_INFO, SOCKET};

    let version = 0u32;
    let mut info = TCP_INFO_v0::default();
    let mut size = 0;
    let rc = unsafe {
        WSAIoctl(
            SOCKET(socket.as_raw_socket() as _),
            SIO_TCP_INFO,
            Some(std::ptr::addr_of!(version).cast()),
            size_of_val(&version) as _,
            Some(std::ptr::addr_of_mut!(info).cast()),
            size_of_val(&info) as _,
            &mut size,
            None,
            None,
        )
    };
    (rc == 0 && size as usize == size_of_val(&info)).then_some(info.RttUs)
}

#[cfg(not(any(windows, target_os = "linux", target_os = "android")))]
fn rtt_us(_: &TcpStream) -> Option<u32> {
    None
}

pub(super) fn interfaces() -> Vec<Ipv4Addr> {
    lan_candidates(candidates())
}

fn lan_candidates(mut ips: Vec<Ipv4Addr>) -> Vec<Ipv4Addr> {
    ips.retain(|ip| ip.is_private() && !matches!(ip.octets()[3], 0 | 255));
    ips.sort_unstable();
    ips.dedup();
    ips.truncate(8);
    ips
}

#[cfg(any(feature = "flutter", target_os = "android", target_os = "ios"))]
pub(crate) fn lan_ip_addrs() -> String {
    interfaces()
        .iter()
        .map(ToString::to_string)
        .collect::<Vec<_>>()
        .join(",")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lan_addresses_keep_private_uplinks_without_benchmark_tun_addresses() {
        let addresses = [
            "198.18.0.1", "10.8.0.2", "192.168.1.3", "198.19.255.254", "10.8.0.2",
        ];
        let candidates = lan_candidates(addresses.iter().map(|ip| ip.parse().unwrap()).collect());
        assert_eq!(
            candidates,
            [Ipv4Addr::new(10, 8, 0, 2), Ipv4Addr::new(192, 168, 1, 3)]
        );
    }
}

#[cfg(windows)]
fn candidates() -> Vec<Ipv4Addr> {
    use windows::Win32::{
        NetworkManagement::{IpHelper::*, Ndis::IfOperStatusUp},
        Networking::WinSock::{IpDadStatePreferred, AF_INET},
    };
    // Query the tables directly. default_net also probes every gateway with
    // SendARP, which can block for seconds when one adapter has no connectivity.
    let mut ips = vec![];
    unsafe {
        let mut routes = std::ptr::null_mut();
        let mut routed = vec![];
        if GetIpForwardTable2(AF_INET, &mut routes).is_ok() {
            for row in
                std::slice::from_raw_parts((*routes).Table.as_ptr(), (*routes).NumEntries as usize)
            {
                if row.DestinationPrefix.PrefixLength == 0 && !row.Loopback {
                    routed.push(row.InterfaceIndex);
                }
            }
            FreeMibTable(routes.cast());
        }
        let mut table = std::ptr::null_mut();
        if GetUnicastIpAddressTable(AF_INET, &mut table).is_err() {
            return ips;
        }
        for ip in std::slice::from_raw_parts((*table).Table.as_ptr(), (*table).NumEntries as usize)
        {
            if ip.SkipAsSource || ip.DadState != IpDadStatePreferred {
                continue;
            }
            let mut row = MIB_IF_ROW2 {
                InterfaceIndex: ip.InterfaceIndex,
                ..Default::default()
            };
            if GetIfEntry2(&mut row).is_err()
                || row.OperStatus != IfOperStatusUp
                || !matches!(row.Type, IF_TYPE_ETHERNET_CSMACD | IF_TYPE_IEEE80211)
            {
                continue;
            }
            // HardwareInterface bit, or an uplink inside a VM. Exclude host-only switches.
            if row.InterfaceAndOperStatusFlags._bitfield & 1 != 0
                || routed.contains(&ip.InterfaceIndex)
            {
                ips.push(Ipv4Addr::from(
                    ip.Address.Ipv4.sin_addr.S_un.S_addr.to_ne_bytes(),
                ));
            }
        }
        FreeMibTable(table.cast());
    }
    ips
}

#[cfg(not(any(windows, all(target_os = "ios", target_arch = "x86_64"))))]
fn candidates() -> Vec<Ipv4Addr> {
    use default_net::interface::InterfaceType;
    default_net::get_interfaces()
        .into_iter()
        .filter(|i| {
            // An administratively up bridge with no carrier can still gather ICE
            // sockets. Its translated source does not match the advertised pair.
            #[cfg(any(target_os = "linux", target_os = "android"))]
            if i.flags & hbb_common::libc::IFF_RUNNING as u32 == 0 {
                return false;
            }
            i.is_up()
                && i.is_broadcast()
                && !i.is_loopback()
                && !i.is_point_to_point()
                && matches!(
                    i.if_type,
                    InterfaceType::Ethernet
                        | InterfaceType::Wireless80211
                        | InterfaceType::GigabitEthernet
                        | InterfaceType::Unknown
                )
        })
        .flat_map(|i| i.ipv4.into_iter().map(|n| n.addr))
        .collect()
}

#[cfg(all(target_os = "ios", target_arch = "x86_64"))]
fn candidates() -> Vec<Ipv4Addr> {
    vec![]
}
