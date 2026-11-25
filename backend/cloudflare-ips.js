/**
 * Address ranges of Cloudflare's proxy (the nodes that connect to an origin
 * behind an orange-cloud DNS record), from https://www.cloudflare.com/ips-v4
 * and https://www.cloudflare.com/ips-v6, checked 2026-11-25.
 *
 * Used by clientIp() with TRUST_PROXY=cloudflare: CF-Connecting-IP names the
 * visitor only when the connection really came from one of these ranges.
 * Should Cloudflare add a range, visitors coming through it are counted as
 * that Cloudflare node (a shared, stricter limit), never as an address they
 * picked themselves.
 */

const net = require('net');

const CLOUDFLARE_IPV4 = [
    '173.245.48.0/20',
    '103.21.244.0/22',
    '103.22.200.0/22',
    '103.31.4.0/22',
    '141.101.64.0/18',
    '108.162.192.0/18',
    '190.93.240.0/20',
    '188.114.96.0/20',
    '197.234.240.0/22',
    '198.41.128.0/17',
    '162.158.0.0/15',
    '104.16.0.0/13',
    '104.24.0.0/14',
    '172.64.0.0/13',
    '131.0.72.0/22',
];

const CLOUDFLARE_IPV6 = [
    '2400:cb00::/32',
    '2606:4700::/32',
    '2803:f800::/32',
    '2405:b500::/32',
    '2405:8100::/32',
    '2a06:98c0::/29',
    '2c0f:f248::/32',
];

const CLOUDFLARE_RANGES = [...CLOUDFLARE_IPV4, ...CLOUDFLARE_IPV6];

const ranges = new net.BlockList();
for (const cidr of CLOUDFLARE_IPV4) {
    const [address, prefix] = cidr.split('/');
    ranges.addSubnet(address, Number(prefix), 'ipv4');
}
for (const cidr of CLOUDFLARE_IPV6) {
    const [address, prefix] = cidr.split('/');
    ranges.addSubnet(address, Number(prefix), 'ipv6');
}

/** True for an address of Cloudflare's proxy (IPv4, IPv4-mapped IPv6 or IPv6). */
function isCloudflareIp(ip) {
    if (typeof ip !== 'string') return false;
    const address = ip.trim().toLowerCase().replace(/^::ffff:(?=\d+\.\d+\.\d+\.\d+$)/, '');
    const family = net.isIP(address);
    if (!family) return false;
    return ranges.check(address, family === 4 ? 'ipv4' : 'ipv6');
}

module.exports = { CLOUDFLARE_IPV4, CLOUDFLARE_IPV6, CLOUDFLARE_RANGES, isCloudflareIp };
