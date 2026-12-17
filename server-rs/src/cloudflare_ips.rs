//! Address ranges of Cloudflare's proxy (the nodes that connect to an origin
//! behind an orange-cloud DNS record), from https://www.cloudflare.com/ips-v4
//! and https://www.cloudflare.com/ips-v6, checked 2026-11-25.
//!
//! Used by `client_ip()` with TRUST_PROXY=cloudflare: CF-Connecting-IP names the
//! visitor only when the connection really came from one of these ranges.
//! Should Cloudflare add a range, visitors coming through it are counted as
//! that Cloudflare node (a shared, stricter limit), never as an address they
//! picked themselves.

use ipnet::IpNet;
use std::net::{IpAddr, Ipv4Addr};
use std::sync::LazyLock;

pub const CLOUDFLARE_IPV4: &[&str] = &[
    "173.245.48.0/20",
    "103.21.244.0/22",
    "103.22.200.0/22",
    "103.31.4.0/22",
    "141.101.64.0/18",
    "108.162.192.0/18",
    "190.93.240.0/20",
    "188.114.96.0/20",
    "197.234.240.0/22",
    "198.41.128.0/17",
    "162.158.0.0/15",
    "104.16.0.0/13",
    "104.24.0.0/14",
    "172.64.0.0/13",
    "131.0.72.0/22",
];

pub const CLOUDFLARE_IPV6: &[&str] = &[
    "2400:cb00::/32",
    "2606:4700::/32",
    "2803:f800::/32",
    "2405:b500::/32",
    "2405:8100::/32",
    "2a06:98c0::/29",
    "2c0f:f248::/32",
];

/// IPv4 ranges followed by the IPv6 ranges (same order as the Node module).
pub static CLOUDFLARE_RANGES: LazyLock<Vec<&'static str>> =
    LazyLock::new(|| CLOUDFLARE_IPV4.iter().chain(CLOUDFLARE_IPV6.iter()).copied().collect());

/// The parsed ranges used by `is_cloudflare_ip`.
static PARSED_RANGES: LazyLock<Vec<IpNet>> = LazyLock::new(|| {
    CLOUDFLARE_RANGES
        .iter()
        // The constants above are fixed and checked by the tests below.
        .map(|cidr| cidr.parse::<IpNet>().expect("valid Cloudflare CIDR constant"))
        .collect()
});

/// True for an address of Cloudflare's proxy (IPv4, IPv4-mapped IPv6 or IPv6).
/// `None` (a missing value) and anything that is not an IP address give `false`.
///
/// An IPv4-mapped IPv6 address (`::ffff:0:0/96`) is checked as the IPv4 address it
/// carries, in every notation (`::ffff:104.16.0.1`, `::ffff:6810:1`,
/// `0:0:0:0:0:ffff:104.16.0.1`), as Node's `net.BlockList` does. Other embeddings
/// (IPv4-compatible `::a.b.c.d`, NAT64 `64:ff9b::/96`, 6to4) are plain IPv6 addresses.
pub fn is_cloudflare_ip(ip: Option<&str>) -> bool {
    let Some(ip) = ip else {
        return false;
    };
    let lowered = ip.trim_matches(is_js_whitespace).to_lowercase();
    let address = match dotted_ipv4_mapped(&lowered) {
        // `::ffff:` followed by digits and dots: only a valid dotted IPv4 address counts
        Some(rest) => match rest.parse::<Ipv4Addr>() {
            Ok(v4) => IpAddr::V4(v4),
            Err(_) => return false,
        },
        None => match lowered.parse::<IpAddr>() {
            Ok(IpAddr::V6(v6)) => v6.to_ipv4_mapped().map_or(IpAddr::V6(v6), IpAddr::V4),
            Ok(v4) => v4,
            Err(_) => return false,
        },
    };
    PARSED_RANGES.iter().any(|range| range.contains(&address))
}

/// The Node regex `/^::ffff:(?=\d+\.\d+\.\d+\.\d+$)/`: the part after `::ffff:` when
/// it has the shape of a dotted IPv4 address (four runs of ASCII digits).
fn dotted_ipv4_mapped(address: &str) -> Option<&str> {
    let rest = address.strip_prefix("::ffff:")?;
    let mut parts = 0;
    for part in rest.split('.') {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
        parts += 1;
    }
    (parts == 4).then_some(rest)
}

/// Whitespace removed by JavaScript `String.prototype.trim` (U+FEFF is, U+0085 is not).
fn is_js_whitespace(c: char) -> bool {
    matches!(
        c,
        '\t' | '\n' | '\u{0B}' | '\u{0C}' | '\r' | ' ' | '\u{A0}' | '\u{1680}'
            | '\u{2000}'..='\u{200A}'
            | '\u{2028}' | '\u{2029}' | '\u{202F}' | '\u{205F}' | '\u{3000}' | '\u{FEFF}'
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn range_list_has_the_cloudflare_ranges() {
        assert_eq!(CLOUDFLARE_IPV4.len(), 15);
        assert_eq!(CLOUDFLARE_IPV6.len(), 7);
        assert_eq!(CLOUDFLARE_RANGES.len(), 22);
        assert_eq!(CLOUDFLARE_RANGES[0], "173.245.48.0/20");
        assert_eq!(CLOUDFLARE_RANGES[15], "2400:cb00::/32");
        // every constant parses
        assert_eq!(PARSED_RANGES.len(), 22);
    }

    #[test]
    fn cloudflare_addresses_are_recognised() {
        for ip in [
            "173.245.48.1", "103.21.247.255", "141.101.127.255", "188.114.96.9", "198.41.255.255",
            "162.159.0.1", "104.27.255.255", "131.0.75.255", "2400:cb00::1", "2606:4700:3030::6815:1",
            "2a06:98c7:ffff::1", "2c0f:f248::1",
        ] {
            assert!(is_cloudflare_ip(Some(ip)), "{ip}");
        }
    }

    #[test]
    fn other_addresses_are_rejected() {
        for ip in [
            "173.245.64.0", "104.28.0.0", "8.8.8.8", "127.0.0.1", "10.0.0.1", "2a06:98c8::1",
            "2001:db8::1", "::1", "", "x",
        ] {
            assert!(!is_cloudflare_ip(Some(ip)), "{ip}");
        }
        assert!(!is_cloudflare_ip(None));
    }

    #[test]
    fn surrounding_whitespace_and_case_are_ignored() {
        assert!(is_cloudflare_ip(Some("  173.245.48.1 ")));
        assert!(is_cloudflare_ip(Some("2606:4700:3030::6815:1\n")));
        assert!(is_cloudflare_ip(Some("2606:4700:3030::6815:1".to_uppercase().as_str())));
    }

    #[test]
    fn ipv4_mapped_ipv6_is_checked_as_ipv4() {
        assert!(is_cloudflare_ip(Some("::ffff:104.16.0.1")));
        assert!(is_cloudflare_ip(Some("::FFFF:104.16.0.1")));
        assert!(!is_cloudflare_ip(Some("::ffff:8.8.8.8")));
        assert!(is_cloudflare_ip(Some("::ffff:6810:1")));
        assert!(is_cloudflare_ip(Some("0:0:0:0:0:ffff:104.16.0.1")));
        assert!(!is_cloudflare_ip(Some("::ffff:808:808")));
    }

    #[test]
    fn dotted_mapped_shape_follows_the_node_regex() {
        assert_eq!(dotted_ipv4_mapped("::ffff:1.2.3.4"), Some("1.2.3.4"));
        assert_eq!(dotted_ipv4_mapped("::ffff:01.2.3.4"), Some("01.2.3.4"));
        assert_eq!(dotted_ipv4_mapped("::ffff:6810:1"), None);
        assert_eq!(dotted_ipv4_mapped("::ffff:1.2.3"), None);
        assert_eq!(dotted_ipv4_mapped("::ffff:1.2.3.4.5"), None);
        assert_eq!(dotted_ipv4_mapped("::ffff:1..3.4"), None);
        assert_eq!(dotted_ipv4_mapped("::ffff:"), None);
    }
}
