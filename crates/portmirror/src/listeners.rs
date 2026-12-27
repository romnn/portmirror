//! Which ports of the remote are worth mirroring, and where they are reached.

use std::collections::BTreeMap;
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr};

/// Reads `ss -Htln` output and maps each port worth mirroring to the remote address that serves it.
///
/// Privileged ports other than 80 and 443 are system services such as sshd and the DNS stub, not
/// development servers.
///
/// A port with several listeners is reached at `127.0.0.1` if one takes it, then at `::1`, then at
/// whatever specific address a service chose.
pub(crate) fn parse(output: &str) -> BTreeMap<u16, IpAddr> {
    let mut targets = BTreeMap::new();
    for line in output.lines() {
        let Some((port, target)) = line.split_whitespace().nth(3).and_then(parse_listener) else {
            continue;
        };
        if port < 1024 && port != 80 && port != 443 {
            continue;
        }
        targets
            .entry(port)
            .and_modify(|current| {
                if rank(target) < rank(*current) {
                    *current = target;
                }
            })
            .or_insert(target);
    }
    targets
}

/// Splits a local address such as `[::1]:3000` or `127.0.0.53%lo:53` into the port and the address
/// that reaches it from the remote itself.
fn parse_listener(local: &str) -> Option<(u16, IpAddr)> {
    let (address, port) = local.rsplit_once(':')?;
    // The interface suffix stands before or after the brackets, as in `[fd7a::1]%tailscale0`.
    let (address, _) = address.split_once('%').unwrap_or((address, ""));
    let address = match address.trim_matches(['[', ']']) {
        // `ss` prints a listener for both families as `*`, and one for IPv6 alone as `[::]`, which
        // 127.0.0.1 does not reach.
        "*" => Ipv4Addr::LOCALHOST.into(),
        address => match address.parse::<IpAddr>().ok()?.to_canonical() {
            IpAddr::V4(Ipv4Addr::UNSPECIFIED) => Ipv4Addr::LOCALHOST.into(),
            IpAddr::V6(Ipv6Addr::UNSPECIFIED) => Ipv6Addr::LOCALHOST.into(),
            address => address,
        },
    };
    Some((port.parse().ok()?, address))
}

/// Orders the addresses of one port, the preferred one first.
fn rank(address: IpAddr) -> u8 {
    match address {
        IpAddr::V4(Ipv4Addr::LOCALHOST) => 0,
        IpAddr::V6(Ipv6Addr::LOCALHOST) => 1,
        _ => 2,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use color_eyre::eyre;
    use similar_asserts::assert_eq;

    /// Covers what `ss -Htln` really prints: IPv4, IPv6, interface-scoped and wildcard addresses,
    /// and the same port bound on several addresses.
    #[test]
    fn each_port_gets_the_address_that_reaches_it() -> eyre::Result<()> {
        let output = indoc::indoc! {"
            LISTEN 0      4096   127.0.0.53%lo:53         0.0.0.0:*
            LISTEN 0      128          0.0.0.0:22         0.0.0.0:*
            LISTEN 0      511          0.0.0.0:80         0.0.0.0:*
            LISTEN 0      511             [::]:80            [::]:*
            LISTEN 0      511        127.0.0.1:5173       0.0.0.0:*
            LISTEN 0      4096           [::1]:9229          [::]:*
            LISTEN 0      4096               *:8080             *:*
            LISTEN 0      511             [::]:8081          [::]:*
            LISTEN 0      511 [::ffff:127.0.0.1]:8082           *:*
            LISTEN 0      4096           [::1]:3000          [::]:*
            LISTEN 0      4096       127.0.0.1:3000       0.0.0.0:*
            LISTEN 0      4096   100.101.1.2%tailscale0:4443 0.0.0.0:*
            LISTEN 0      4096   [fd7a:115c::1]:7000         [::]:*
            LISTEN 0      4096   [fd7a:115c::2]%tailscale0:45206 [::]:*
            not a listener
        "};
        let expected = [
            // Listeners that take IPv4 are reached through 127.0.0.1, which also wins when a port
            // is bound on both families.
            (80, "127.0.0.1"),
            (3000, "127.0.0.1"),
            (5173, "127.0.0.1"),
            (8080, "127.0.0.1"),
            (8082, "127.0.0.1"),
            // IPv6 alone
            (8081, "::1"),
            (9229, "::1"),
            // One specific address
            (4443, "100.101.1.2"),
            (7000, "fd7a:115c::1"),
            (45206, "fd7a:115c::2"),
            // System services on privileged ports, such as sshd on 22 and the DNS stub on 53, are
            // left out.
        ];
        let expected = expected
            .into_iter()
            .map(|(port, address)| Ok((port, address.parse()?)))
            .collect::<eyre::Result<BTreeMap<u16, IpAddr>>>()?;

        assert_eq!(parse(output), expected);
        Ok(())
    }
}
