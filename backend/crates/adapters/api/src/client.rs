use std::net::IpAddr;

use actix_web::HttpRequest;

const FORWARDED_FOR: &str = "x-forwarded-for";

pub fn client_address(request: &HttpRequest, trusted_proxies: &[IpAddr]) -> Option<IpAddr> {
    let peer = request.peer_addr()?.ip().to_canonical();
    let forwarded: Vec<&str> = request
        .headers()
        .get_all(FORWARDED_FOR)
        .flat_map(|value| value.to_str().unwrap_or_default().split(','))
        .collect();
    Some(resolve(peer, &forwarded, trusted_proxies))
}

fn resolve(peer: IpAddr, forwarded: &[&str], trusted_proxies: &[IpAddr]) -> IpAddr {
    let mut client = peer;
    for hop in forwarded.iter().rev() {
        if !trusted_proxies.contains(&client) {
            break;
        }
        let Ok(address) = hop.trim().parse::<IpAddr>() else { break };
        client = address.to_canonical();
    }
    client
}

#[cfg(test)]
mod tests {
    use super::*;

    fn ip(value: &str) -> IpAddr {
        value.parse().expect("IP address is valid")
    }

    #[test]
    fn forwarded_addresses_from_untrusted_peers_are_ignored() {
        assert_eq!(resolve(ip("203.0.113.9"), &["198.51.100.1"], &[]), ip("203.0.113.9"));
        assert_eq!(resolve(ip("203.0.113.9"), &["198.51.100.1"], &[ip("10.0.0.1")]), ip("203.0.113.9"));
    }

    #[test]
    fn the_nearest_untrusted_hop_is_the_client() {
        let trusted = [ip("10.0.0.1"), ip("10.0.0.2")];
        assert_eq!(resolve(ip("10.0.0.1"), &["1.1.1.1", " 203.0.113.9"], &trusted), ip("203.0.113.9"));
        assert_eq!(resolve(ip("10.0.0.1"), &["1.1.1.1", "203.0.113.9", "10.0.0.2"], &trusted), ip("203.0.113.9"));
    }

    #[test]
    fn missing_or_malformed_hops_fall_back_to_the_last_known_address() {
        let trusted = [ip("10.0.0.1")];
        assert_eq!(resolve(ip("10.0.0.1"), &[], &trusted), ip("10.0.0.1"));
        assert_eq!(resolve(ip("10.0.0.1"), &["1.1.1.1", "unknown"], &trusted), ip("10.0.0.1"));
    }
}
