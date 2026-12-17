//! Port of the Node checks of backend/cloudflare-ips.js (test/admin.test.js,
//! "rozsahy Cloudflare") plus boundary cases whose expected values come from
//! running the Node module (net.BlockList).
use lepsi_rozvrh_server::cloudflare_ips::{CLOUDFLARE_IPV4, CLOUDFLARE_IPV6, CLOUDFLARE_RANGES, is_cloudflare_ip};

fn check(cases: &[(&str, bool)]) {
    for (ip, want) in cases {
        assert_eq!(is_cloudflare_ip(Some(ip)), *want, "{ip:?}");
    }
}

#[test]
fn range_lists_match_the_node_constants() {
    let v4 = [
        "173.245.48.0/20", "103.21.244.0/22", "103.22.200.0/22", "103.31.4.0/22", "141.101.64.0/18",
        "108.162.192.0/18", "190.93.240.0/20", "188.114.96.0/20", "197.234.240.0/22", "198.41.128.0/17",
        "162.158.0.0/15", "104.16.0.0/13", "104.24.0.0/14", "172.64.0.0/13", "131.0.72.0/22",
    ];
    let v6 = [
        "2400:cb00::/32", "2606:4700::/32", "2803:f800::/32", "2405:b500::/32", "2405:8100::/32",
        "2a06:98c0::/29", "2c0f:f248::/32",
    ];
    assert_eq!(CLOUDFLARE_IPV4, &v4[..]);
    assert_eq!(CLOUDFLARE_IPV6, &v6[..]);
    assert_eq!(CLOUDFLARE_RANGES.len(), 22);
    let joined: Vec<&str> = v4.iter().chain(v6.iter()).copied().collect();
    assert_eq!(*CLOUDFLARE_RANGES, joined);
}

#[test]
fn node_test_cloudflare_addresses_are_accepted() {
    for ip in [
        "173.245.48.1", "103.21.247.255", "141.101.127.255", "188.114.96.9", "198.41.255.255", "162.159.0.1",
        "104.27.255.255", "131.0.75.255", "2400:cb00::1", "2606:4700:3030::6815:1", "2a06:98c7:ffff::1", "2c0f:f248::1",
    ] {
        assert!(is_cloudflare_ip(Some(ip)), "{ip}");
    }
}

#[test]
fn node_test_other_addresses_are_rejected() {
    for ip in [
        "173.245.64.0", "104.28.0.0", "8.8.8.8", "127.0.0.1", "10.0.0.1", "2a06:98c8::1", "2001:db8::1", "::1", "", "x",
    ] {
        assert!(!is_cloudflare_ip(Some(ip)), "{ip:?}");
    }
    // undefined / null in Node
    assert!(!is_cloudflare_ip(None));
}

#[test]
fn ipv4_range_boundaries() {
    check(&[
        ("173.245.48.0", true), ("173.245.63.255", true), ("173.245.64.0", false),
        ("103.21.244.0", true), ("103.21.248.0", false),
        ("104.16.0.0", true), ("104.23.255.255", true), ("104.24.0.0", true), ("104.27.255.255", true), ("104.28.0.0", false),
        ("172.64.0.0", true), ("172.71.255.255", true), ("172.72.0.0", false),
        ("162.158.0.0", true), ("162.159.255.255", true), ("162.160.0.0", false),
        ("131.0.72.0", true), ("131.0.76.0", false),
        ("198.41.128.0", true), ("198.41.127.255", false),
        ("0.0.0.0", false), ("255.255.255.255", false),
    ]);
}

#[test]
fn ipv6_range_boundaries() {
    check(&[
        ("2a06:98c0::1", true), ("2a06:98c7:ffff:ffff:ffff:ffff:ffff:ffff", true), ("2a06:98c8::", false),
        ("2400:cb00:ffff::1", true), ("2400:cb01::1", false),
        ("2c0f:f248:0:1::1", true),
        ("2606:4700::", true), ("2606:4701::", false),
        ("::", false),
    ]);
}

#[test]
fn ipv4_mapped_ipv6_is_checked_as_ipv4() {
    check(&[
        ("::ffff:104.16.0.1", true),
        ("::FFFF:104.16.0.1", true),
        ("::ffff:8.8.8.8", false),
        ("::ffff:104.16.0.1 ", true),
        ("::ffff:104.016.0.1", false),
    ]);
}

#[test]
fn ipv4_mapped_ipv6_in_other_notations_is_checked_as_ipv4() {
    // Node: net.BlockList treats these like the dotted mapped form.
    check(&[("::ffff:6810:1", true), ("0:0:0:0:0:ffff:104.16.0.1", true)]);
    // more notations, values from the Node module
    check(&[
        ("::FFFF:6810:0001", true),
        ("0:0:0:0:0:ffff:6810:1", true),
        ("0:0:0:0:0:FFFF:104.16.0.1", true),
        ("0::ffff:104.16.0.1", true),
        ("::ffff:6817:ffff", true),
        ("::ffff:6818:0", true),
        ("::ffff:808:808", false),
        ("::ffff:0808:0808", false),
        ("::ffff:ffff:ffff", false),
    ]);
}

#[test]
fn other_ipv4_embeddings_are_not_trusted_as_ipv4() {
    // Only ::ffff:0:0/96 is IPv4-mapped; the other forms stay IPv6 addresses (Node agrees).
    check(&[
        ("::104.16.0.1", false),
        ("::6810:1", false),
        ("::ffff:0:104.16.0.1", false),
        ("64:ff9b::104.16.0.1", false),
        ("2002:6810:1::1", false),
        ("::ffff:104.16.0.1:80", false),
        ("::ffff:1.2.3.4.5", false),
    ]);
}

#[test]
fn whitespace_and_case_are_ignored() {
    check(&[
        (" 104.16.0.1 ", true),
        ("104.16.0.1\n", true),
        ("2606:4700:3030::6815:1", true),
        ("2606:4700:3030::6815:1\t", true),
        ("2A06:98C7:FFFF::1", true),
    ]);
}

#[test]
fn whitespace_is_what_javascript_trim_removes() {
    // String.prototype.trim removes U+FEFF and U+00A0/U+2028, but not U+0085 or U+180E.
    check(&[
        ("\u{feff}104.16.0.1", true),
        ("\u{a0}::ffff:6810:1", true),
        ("\u{2028}104.16.0.1", true),
        ("\u{85}104.16.0.1", false),
        ("104.16.0.1\u{85}", false),
        ("\u{180e}104.16.0.1", false),
        ("\u{130}", false),
    ]);
}

#[test]
fn malformed_input_is_rejected() {
    check(&[
        ("fe80::1%eth0", false),
        // Node accepts a zone id even on a global address ("2606:4700::1%eth0" is
        // trusted there); the port rejects it, a socket peer address never carries one.
        ("2606:4700::1%eth0", false),
        ("::ffff:6810:1%1", false),
        ("104.16.0.1/32", false),
        ("104.16.0.1:80", false),
        ("[2606:4700::1]", false),
        ("104.016.0.1", false),
        ("0x68.16.0.1", false),
        ("2606:4700::1::", false),
        ("1.2.3", false),
        ("", false),
        ("   ", false),
        ("localhost", false),
    ]);
}
