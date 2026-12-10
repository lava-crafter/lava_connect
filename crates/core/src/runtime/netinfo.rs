// SPDX-License-Identifier: GPL-3.0-or-later
//! What a connection's local network looks like, for choosing between the LAN and a direct
//! link (docs/link-selection.md): whether the interface is wired, and a fingerprint of the
//! place (default gateway MAC + subnet). Linux only; Android hides these files from apps.
use sha2::{Digest, Sha256};
use std::net::{IpAddr, Ipv4Addr};

/// `(wired, place)` for a connection from `local`; `(false, [])` when unknown.
pub(super) fn context(local: Option<IpAddr>) -> (bool, Vec<u8>) {
    #[cfg(target_os = "linux")]
    if let Some(ip) = local {
        return linux(ip.to_canonical()).unwrap_or_default();
    }
    let _ = local;
    (false, Vec::new())
}

#[cfg(target_os = "linux")]
fn linux(ip: IpAddr) -> Option<(bool, Vec<u8>)> {
    let interface = if_addrs::get_if_addrs()
        .ok()?
        .into_iter()
        .find(|i| i.ip() == ip)?;
    let name = interface.name.clone();
    let wired = !interface.is_loopback()
        && !std::path::Path::new(&format!("/sys/class/net/{name}/wireless")).exists()
        && !std::path::Path::new(&format!("/sys/class/net/{name}/phy80211")).exists();
    let (IpAddr::V4(address), if_addrs::IfAddr::V4(v4)) = (ip, &interface.addr) else {
        return Some((wired, Vec::new()));
    };
    let place = (|| {
        let gateway = gateway(&std::fs::read_to_string("/proc/net/route").ok()?, &name)?;
        let mac = neighbour_mac(&std::fs::read_to_string("/proc/net/arp").ok()?, gateway)?;
        Some(place(&mac, address, v4.netmask))
    })()
    .unwrap_or_default();
    Some((wired, place))
}

/// The default gateway of `interface` from `/proc/net/route`.
fn gateway(route: &str, interface: &str) -> Option<Ipv4Addr> {
    route.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        if fields.len() < 3 || fields[0] != interface || fields[1] != "00000000" {
            return None;
        }
        // Little-endian hex.
        let raw = u32::from_str_radix(fields[2], 16).ok()?;
        Some(Ipv4Addr::from(raw.swap_bytes())).filter(|ip| !ip.is_unspecified())
    })
}

/// The MAC address of `ip` from `/proc/net/arp`.
fn neighbour_mac(arp: &str, ip: Ipv4Addr) -> Option<String> {
    arp.lines().skip(1).find_map(|line| {
        let fields: Vec<&str> = line.split_whitespace().collect();
        (fields.len() >= 4 && fields[0].parse() == Ok(ip) && fields[3] != "00:00:00:00:00:00")
            .then(|| fields[3].to_ascii_lowercase())
    })
}

/// 16 bytes standing for the place; the MAC and subnet themselves are not kept or sent.
fn place(mac: &str, address: Ipv4Addr, netmask: Ipv4Addr) -> Vec<u8> {
    let subnet = u32::from(address) & u32::from(netmask);
    let mut hash = Sha256::new();
    hash.update(b"lava-connect place v1\0");
    hash.update(mac.as_bytes());
    hash.update(subnet.to_be_bytes());
    hash.update(u32::from(netmask).to_be_bytes());
    hash.finalize()[..16].to_vec()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gateway_and_its_mac_identify_the_place() {
        let route = "Iface\tDestination\tGateway \tFlags\tRefCnt\tUse\tMetric\tMask\n\
                     wlan0\t0000A8C0\t00000000\t0001\t0\t0\t600\t00FFFFFF\n\
                     wlan0\t00000000\t0100A8C0\t0003\t0\t0\t600\t00000000\n\
                     enp5s0\t00000000\t010010AC\t0003\t0\t0\t100\t00000000\n";
        assert_eq!(gateway(route, "wlan0"), Some(Ipv4Addr::new(192, 168, 0, 1)));
        assert_eq!(gateway(route, "enp5s0"), Some(Ipv4Addr::new(172, 16, 0, 1)));
        assert_eq!(gateway(route, "p2p-wlan0-0"), None);
        let arp = "IP address       HW type     Flags       HW address            Mask     Device\n\
                   192.168.0.1      0x1         0x2         AA:BB:CC:00:11:22     *        wlan0\n\
                   192.168.0.9      0x1         0x0         00:00:00:00:00:00     *        wlan0\n";
        assert_eq!(
            neighbour_mac(arp, Ipv4Addr::new(192, 168, 0, 1)).as_deref(),
            Some("aa:bb:cc:00:11:22")
        );
        assert_eq!(neighbour_mac(arp, Ipv4Addr::new(192, 168, 0, 9)), None);
        let mask = Ipv4Addr::new(255, 255, 255, 0);
        let here = place("aa:bb:cc:00:11:22", Ipv4Addr::new(192, 168, 0, 20), mask);
        // Another address on the same network is the same place; another router is not.
        assert_eq!(
            here,
            place("aa:bb:cc:00:11:22", Ipv4Addr::new(192, 168, 0, 77), mask)
        );
        assert_ne!(
            here,
            place("aa:bb:cc:00:11:23", Ipv4Addr::new(192, 168, 0, 20), mask)
        );
        assert_eq!(here.len(), 16);
    }
}
