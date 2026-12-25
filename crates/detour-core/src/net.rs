//! A minimal CIDR type. Host routes are the common case (`/32`, `/128`).

use serde::{Deserialize, Deserializer, Serialize, Serializer};
use std::fmt;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};
use std::str::FromStr;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Cidr {
    addr: IpAddr,
    prefix: u8,
}

impl Cidr {
    /// Build a network, masking off host bits so equal networks compare equal.
    pub fn new(addr: IpAddr, prefix: u8) -> Result<Self, String> {
        let max = Self::max_prefix(&addr);
        if prefix > max {
            return Err(format!("prefix /{prefix} is too long for {addr}"));
        }
        let addr = match addr {
            IpAddr::V4(a) => {
                let mask = if prefix == 0 { 0 } else { u32::MAX << (32 - prefix) };
                IpAddr::V4(Ipv4Addr::from(u32::from(a) & mask))
            }
            IpAddr::V6(a) => {
                let mask = if prefix == 0 { 0 } else { u128::MAX << (128 - prefix) };
                IpAddr::V6(Ipv6Addr::from(u128::from(a) & mask))
            }
        };
        Ok(Cidr { addr, prefix })
    }

    pub fn host(addr: IpAddr) -> Self {
        Cidr { addr, prefix: Self::max_prefix(&addr) }
    }

    const fn v4(octets: [u8; 4], prefix: u8) -> Self {
        Cidr { addr: IpAddr::V4(Ipv4Addr::new(octets[0], octets[1], octets[2], octets[3])), prefix }
    }

    const fn v6(segments: [u16; 8], prefix: u8) -> Self {
        Cidr {
            addr: IpAddr::V6(Ipv6Addr::new(
                segments[0],
                segments[1],
                segments[2],
                segments[3],
                segments[4],
                segments[5],
                segments[6],
                segments[7],
            )),
            prefix,
        }
    }

    fn max_prefix(addr: &IpAddr) -> u8 {
        if addr.is_ipv4() {
            32
        } else {
            128
        }
    }

    pub fn addr(&self) -> IpAddr {
        self.addr
    }

    pub fn prefix(&self) -> u8 {
        self.prefix
    }

    pub fn is_host(&self) -> bool {
        self.prefix == Self::max_prefix(&self.addr)
    }

    pub fn is_ipv4(&self) -> bool {
        self.addr.is_ipv4()
    }

    pub fn contains(&self, ip: IpAddr) -> bool {
        match (self.addr, ip) {
            (IpAddr::V4(net), IpAddr::V4(ip)) => {
                let mask = if self.prefix == 0 { 0 } else { u32::MAX << (32 - self.prefix) };
                u32::from(ip) & mask == u32::from(net)
            }
            (IpAddr::V6(net), IpAddr::V6(ip)) => {
                let mask = if self.prefix == 0 { 0 } else { u128::MAX << (128 - self.prefix) };
                u128::from(ip) & mask == u128::from(net)
            }
            _ => false,
        }
    }

    /// True when the two networks share at least one address.
    pub fn overlaps(&self, other: &Cidr) -> bool {
        if self.addr.is_ipv4() != other.addr.is_ipv4() {
            return false;
        }
        if self.prefix <= other.prefix {
            self.contains(other.addr)
        } else {
            other.contains(self.addr)
        }
    }
}

impl FromStr for Cidr {
    type Err = String;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        let s = s.trim();
        match s.split_once('/') {
            Some((addr, prefix)) => {
                let addr: IpAddr = addr.parse().map_err(|_| format!("invalid address in {s:?}"))?;
                let prefix: u8 = prefix.parse().map_err(|_| format!("invalid prefix in {s:?}"))?;
                Cidr::new(addr, prefix)
            }
            None => s.parse::<IpAddr>().map(Cidr::host).map_err(|_| format!("invalid address {s:?}")),
        }
    }
}

impl fmt::Display for Cidr {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.is_host() {
            write!(f, "{}", self.addr)
        } else {
            write!(f, "{}/{}", self.addr, self.prefix)
        }
    }
}

impl Serialize for Cidr {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.collect_str(self)
    }
}

impl<'de> Deserialize<'de> for Cidr {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let s = String::deserialize(d)?;
        s.parse().map_err(serde::de::Error::custom)
    }
}

/// Local, private, link-local, carrier-grade NAT, benchmarking, documentation,
/// multicast and reserved ranges that must never be sent through the tunnel.
const NEVER_DETOURED: &[Cidr] = &[
    // IPv4
    Cidr::v4([0, 0, 0, 0], 8),       // "this network" (includes 0.0.0.0)
    Cidr::v4([10, 0, 0, 0], 8),      // RFC 1918 private
    Cidr::v4([100, 64, 0, 0], 10),   // RFC 6598 CGNAT (hotspots, Tailscale)
    Cidr::v4([127, 0, 0, 0], 8),     // loopback
    Cidr::v4([169, 254, 0, 0], 16),  // link-local
    Cidr::v4([172, 16, 0, 0], 12),   // RFC 1918 private
    Cidr::v4([192, 0, 2, 0], 24),    // TEST-NET-1 documentation
    Cidr::v4([192, 168, 0, 0], 16),  // RFC 1918 private
    Cidr::v4([198, 18, 0, 0], 15),   // benchmarking
    Cidr::v4([198, 51, 100, 0], 24), // TEST-NET-2 documentation
    Cidr::v4([203, 0, 113, 0], 24),  // TEST-NET-3 documentation
    Cidr::v4([224, 0, 0, 0], 4),     // multicast
    Cidr::v4([240, 0, 0, 0], 4),     // reserved (includes 255.255.255.255 broadcast)
    // IPv6
    Cidr::v6([0, 0, 0, 0, 0, 0, 0, 0], 128),          // unspecified (::)
    Cidr::v6([0, 0, 0, 0, 0, 0, 0, 1], 128),          // loopback (::1)
    Cidr::v6([0, 0, 0, 0, 0, 0xFFFF, 0, 0], 96),      // IPv4-mapped (::ffff:0:0/96)
    Cidr::v6([0x2001, 0x0DB8, 0, 0, 0, 0, 0, 0], 32), // documentation
    Cidr::v6([0xFC00, 0, 0, 0, 0, 0, 0, 0], 7),       // unique local
    Cidr::v6([0xFE80, 0, 0, 0, 0, 0, 0, 0], 10),      // link local
    Cidr::v6([0xFF00, 0, 0, 0, 0, 0, 0, 0], 8),       // multicast
];

/// True when `cidr` intersects any address class that must never be detoured.
/// Unlike checking only `cidr.addr()`, this also rejects supernets whose base
/// address is public while covering a private or reserved range.
pub fn overlaps_never_detoured(cidr: &Cidr) -> bool {
    NEVER_DETOURED.iter().any(|reserved| reserved.overlaps(cidr))
}

/// Address classes that must never be sent through the tunnel: local,
/// private, link-local, multicast and documentation ranges. Routing any of
/// them would break the LAN or the tunnel itself.
pub fn is_never_detoured(ip: IpAddr) -> bool {
    overlaps_never_detoured(&Cidr::host(ip))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_hosts_and_networks() {
        let host: Cidr = "188.114.96.5".parse().unwrap();
        assert!(host.is_host());
        assert_eq!(host.to_string(), "188.114.96.5");

        let net: Cidr = "188.114.96.7/20".parse().unwrap();
        assert_eq!(net.to_string(), "188.114.96.0/20");
        assert!(net.contains("188.114.111.255".parse().unwrap()));
        assert!(!net.contains("188.114.112.0".parse().unwrap()));

        let v6: Cidr = "2a06:98c1:3120::5".parse().unwrap();
        assert_eq!(v6.prefix(), 128);
        let v6net: Cidr = "2a06:98c1:3120::/44".parse().unwrap();
        assert!(v6net.contains("2a06:98c1:3121::5".parse().unwrap()));
    }

    #[test]
    fn rejects_garbage() {
        for bad in ["", "1.2.3", "1.2.3.4/33", "::1/129", "a.b.c.d", "1.2.3.4/x", "1.2.3.4/-1"] {
            assert!(bad.parse::<Cidr>().is_err(), "{bad:?} should not parse");
        }
    }

    #[test]
    fn overlap_is_symmetric_and_family_aware() {
        let a: Cidr = "10.0.0.0/8".parse().unwrap();
        let b: Cidr = "10.1.2.3".parse().unwrap();
        let c: Cidr = "11.0.0.0/8".parse().unwrap();
        let v6: Cidr = "::/0".parse().unwrap();
        assert!(a.overlaps(&b) && b.overlaps(&a));
        assert!(!a.overlaps(&c));
        assert!(!a.overlaps(&v6));
    }

    #[test]
    fn never_detours_local_and_special_ranges() {
        for ip in [
            "127.0.0.1",
            "10.0.0.1",
            "192.168.1.1",
            "192.168.1.1",
            "169.254.1.1",
            "100.100.100.100",
            "224.0.0.1",
            "255.255.255.255",
            "198.18.0.1",
            "0.1.2.3",
            "::1",
            "fe80::1",
            "fd7a:115c:a1e0::1",
            "ff02::1",
            "2001:db8::1",
            "::ffff:1.2.3.4",
        ] {
            assert!(is_never_detoured(ip.parse().unwrap()), "{ip} must stay local");
        }
        for ip in ["188.114.96.5", "104.21.0.1", "2a06:98c1:3120::5", "2606:4700::1"] {
            assert!(!is_never_detoured(ip.parse().unwrap()), "{ip} is public");
        }
    }

    #[test]
    fn reserved_table_is_canonical_and_catches_supernets() {
        for reserved in NEVER_DETOURED {
            assert_eq!(Cidr::new(reserved.addr(), reserved.prefix()).unwrap(), *reserved);
        }
        for net in [
            "100.0.0.0/8",
            "169.0.0.0/8",
            "172.0.0.0/8",
            "192.0.0.0/8",
            "192.0.0.0/16",
            "198.0.0.0/8",
            "198.51.0.0/16",
            "203.0.0.0/16",
            "2001::/16",
            "::fffe:0:0/95",
        ] {
            let cidr: Cidr = net.parse().unwrap();
            assert!(!is_never_detoured(cidr.addr()), "{net} base address is public");
            assert!(overlaps_never_detoured(&cidr), "{net} overlaps a reserved range");
        }
        for net in ["188.114.96.0/20", "104.16.0.0/13", "192.169.0.0/16", "2a06:98c1:3120::/44"] {
            assert!(!overlaps_never_detoured(&net.parse().unwrap()), "{net} is public");
        }
    }

    #[test]
    fn serde_round_trip() {
        let c: Cidr = "104.16.0.0/13".parse().unwrap();
        let json = serde_json::to_string(&c).unwrap();
        assert_eq!(json, "\"104.16.0.0/13\"");
        assert_eq!(serde_json::from_str::<Cidr>(&json).unwrap(), c);
    }
}
