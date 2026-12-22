use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

const LOCAL_ENDINGS: [&str; 8] = [
    ".localhost",
    ".local",
    ".lan",
    ".home",
    ".home.arpa",
    ".internal",
    ".corp",
    ".localdomain",
];

fn is_local_ipv4(address: Ipv4Addr) -> bool {
    let [first, second, _, _] = address.octets();
    address.is_loopback()
        || address.is_private()
        || address.is_link_local()
        || (first == 100 && (64..128).contains(&second))
}

fn is_local_ipv6(address: Ipv6Addr) -> bool {
    if let Some(mapped) = address.to_ipv4_mapped() {
        return is_local_ipv4(mapped);
    }
    let [first, ..] = address.segments();
    address.is_loopback() || (first & 0xfe00) == 0xfc00 || (first & 0xffc0) == 0xfe80
}

#[must_use]
pub fn is_local_name(host: &str) -> bool {
    let host = bare_host(host);
    if let Ok(address) = host.parse::<IpAddr>() {
        return is_local_address(address);
    }
    let name = host.strip_suffix('.').unwrap_or(&host);
    !name.is_empty()
        && !name.contains(':')
        && (!name.contains('.') || LOCAL_ENDINGS.iter().any(|ending| name.ends_with(ending)))
}

#[must_use]
pub fn is_local_address(address: IpAddr) -> bool {
    match address {
        IpAddr::V4(address) => is_local_ipv4(address),
        IpAddr::V6(address) => is_local_ipv6(address),
    }
}

pub async fn reaches_a_local_address(host: &str, port: u16) -> bool {
    if !is_local_name(host) {
        return false;
    }
    if bare_host(host).parse::<IpAddr>().is_ok() {
        return true;
    }
    match tokio::net::lookup_host((host, port)).await {
        Ok(addresses) => {
            let addresses: Vec<IpAddr> = addresses.map(|address| address.ip()).collect();
            !addresses.is_empty() && addresses.into_iter().all(is_local_address)
        }
        Err(_) => false,
    }
}

pub(crate) fn bare_host(host: &str) -> String {
    host.trim_start_matches('[')
        .trim_end_matches(']')
        .to_ascii_lowercase()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_public_host_is_never_local_and_an_address_needs_no_lookup() {
        assert!(reaches_a_local_address("127.0.0.1", 22).await);
        assert!(reaches_a_local_address("192.168.1.9", 22).await);
        assert!(reaches_a_local_address("[fe80::1]", 22).await);
        assert!(reaches_a_local_address("localhost", 22).await);
        assert!(!reaches_a_local_address("203.0.113.5", 22).await);
        assert!(!reaches_a_local_address("bastion.example.com", 22).await);
        assert!(!is_local_address("8.8.8.8".parse().unwrap()));
    }
}
