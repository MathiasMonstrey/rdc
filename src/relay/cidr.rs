use std::net::IpAddr;
use std::str::FromStr;

/// An address range such as `192.0.2.0/24` or `2001:db8::/32`.
#[derive(Debug, Clone, Copy)]
pub struct Cidr {
    net: IpAddr,
    prefix: u8,
}

impl Cidr {
    pub fn contains(&self, ip: IpAddr) -> bool {
        let (net, ip, width) = match (self.net, ip) {
            (IpAddr::V4(n), IpAddr::V4(i)) => (n.to_bits().into(), i.to_bits().into(), 32),
            (IpAddr::V6(n), IpAddr::V6(i)) => (n.to_bits(), i.to_bits(), 128),
            _ => return false,
        };
        let differing: u128 = net ^ ip;
        differing.checked_shr(width - u32::from(self.prefix)).unwrap_or(0) == 0
    }
}

impl FromStr for Cidr {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        let bad = || format!("{s:?} is not a network like 192.0.2.0/24");
        let (net, prefix) = s.split_once('/').ok_or_else(bad)?;
        let net: IpAddr = net.parse().map_err(|_| bad())?;
        let prefix = prefix.parse().map_err(|_| bad())?;
        if prefix > if net.is_ipv4() { 32 } else { 128 } {
            return Err(bad());
        }
        Ok(Self { net, prefix })
    }
}
