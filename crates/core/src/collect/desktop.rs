//! Remote desktop servers listening here. Only the listening socket is
//! looked at: nothing connects to them.

use std::collections::BTreeMap;
use std::net::IpAddr;

use crate::model::Listener;

/// VNC (macOS Screen Sharing, wayvnc, x11vnc, TigerVNC) and RDP (Windows,
/// GNOME Remote Desktop, xrdp) by their default ports.
pub fn protocol(port: u16) -> Option<&'static str> {
    match port {
        5900..=5909 => Some("vnc"),
        3389 => Some("rdp"),
        _ => None,
    }
}

/// One entry per desktop port from the listening sockets' local addresses.
pub fn from_sockets(sockets: impl IntoIterator<Item = (IpAddr, u16)>) -> Vec<Listener> {
    let mut by_port: BTreeMap<u16, bool> = BTreeMap::new();
    for (addr, port) in sockets {
        if protocol(port).is_none() {
            continue;
        }
        let loopback = addr.to_canonical().is_loopback();
        *by_port.entry(port).or_insert(true) &= loopback;
    }
    by_port
        .into_iter()
        .map(|(port, loopback_only)| Listener { protocol: protocol(port).unwrap().into(), port, loopback_only })
        .collect()
}

/// macOS hides root's sockets (launchd holds Screen Sharing's) from a
/// per-process walk, so ask `netstat`, which lists every socket.
#[cfg(target_os = "macos")]
pub fn read() -> Vec<Listener> {
    let Ok(out) = std::process::Command::new("/usr/sbin/netstat").args(["-an", "-p", "tcp"]).output() else {
        return Vec::new();
    };
    from_sockets(parse_netstat(&String::from_utf8_lossy(&out.stdout)))
}

/// `tcp46  0  0  *.5900  *.*  LISTEN`: the local address is `addr.port`,
/// with `*` for any address.
#[cfg(any(target_os = "macos", test))]
fn parse_netstat(text: &str) -> Vec<(IpAddr, u16)> {
    text.lines()
        .filter(|l| l.ends_with("LISTEN"))
        .filter_map(|l| {
            let f: Vec<&str> = l.split_whitespace().collect();
            let (addr, port) = f.get(3)?.rsplit_once('.')?;
            let port: u16 = port.parse().ok()?;
            let addr: IpAddr = match addr {
                "*" if f[0].ends_with('6') => std::net::Ipv6Addr::UNSPECIFIED.into(),
                "*" => std::net::Ipv4Addr::UNSPECIFIED.into(),
                a => a.split('%').next()?.parse().ok()?,
            };
            Some((addr, port))
        })
        .collect()
}

/// Linux lists every socket in /proc/net/tcp whoever owns it.
#[cfg(not(target_os = "macos"))]
pub fn read() -> Vec<Listener> {
    use netstat2::{AddressFamilyFlags, ProtocolFlags, ProtocolSocketInfo, TcpState};
    let Ok(sockets) =
        netstat2::get_sockets_info(AddressFamilyFlags::IPV4 | AddressFamilyFlags::IPV6, ProtocolFlags::TCP)
    else {
        return Vec::new();
    };
    from_sockets(sockets.into_iter().filter_map(|s| match s.protocol_socket_info {
        ProtocolSocketInfo::Tcp(t) if t.state == TcpState::Listen => Some((t.local_addr, t.local_port)),
        _ => None,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn screen_sharing_on_any_address_and_vnc_on_loopback() {
        let text = "Active Internet connections (including servers)\n\
            Proto Recv-Q Send-Q  Local Address          Foreign Address        (state)\n\
            tcp4       0      0  100.75.60.102.22       100.114.32.78.46052    ESTABLISHED\n\
            tcp46      0      0  *.5900                 *.*                    LISTEN\n\
            tcp4       0      0  127.0.0.1.5901         *.*                    LISTEN\n\
            tcp6       0      0  ::1.5901               *.*                    LISTEN\n\
            tcp4       0      0  *.22                   *.*                    LISTEN\n";
        let l = from_sockets(parse_netstat(text));
        assert_eq!(
            l,
            vec![
                Listener { protocol: "vnc".into(), port: 5900, loopback_only: false },
                Listener { protocol: "vnc".into(), port: 5901, loopback_only: true },
            ]
        );
    }

    #[test]
    fn rdp_bound_once_to_loopback_and_once_to_any_is_reachable() {
        let l = from_sockets([("127.0.0.1".parse().unwrap(), 3389), ("::".parse().unwrap(), 3389)]);
        assert_eq!(l, vec![Listener { protocol: "rdp".into(), port: 3389, loopback_only: false }]);
    }
}
