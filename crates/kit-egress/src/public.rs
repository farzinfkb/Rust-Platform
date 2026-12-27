//! Which addresses are on the public internet, for requests to URLs a user chose
//! ([`EgressRequest::public_only`](crate::EgressRequest::public_only)).

use std::{
    error::Error,
    future::Future,
    io,
    net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr},
    pin::Pin,
};

use reqwest::{
    Url,
    dns::{Addrs, Name, Resolve, Resolving},
};
use tokio::sync::Semaphore;

/// Whether `ip` is a globally routable unicast address. Addresses that embed an IPv4 one (mapped,
/// NAT64, 6to4) are judged by it.
pub(crate) fn is_public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(v4) => is_public_v4(v4),
        IpAddr::V6(v6) => is_public_v6(v6),
    }
}

fn is_public_v4(ip: Ipv4Addr) -> bool {
    let [a, b, c, _] = ip.octets();
    !(a == 0
        || ip.is_private()
        || ip.is_loopback()
        || ip.is_link_local()
        || ip.is_documentation()
        || (a == 100 && (64..128).contains(&b)) // carrier-grade NAT
        || (a == 192 && b == 0 && c == 0) // protocol assignments
        || (a == 192 && b == 88 && c == 99) // 6to4 relays
        || (a == 198 && (18..20).contains(&b)) // benchmarking
        || a >= 224) // multicast, reserved, broadcast
}

fn is_public_v6(ip: Ipv6Addr) -> bool {
    if let Some(v4) = ip.to_ipv4_mapped() {
        return is_public_v4(v4);
    }
    let s = ip.segments();
    let embedded = |hi: u16, lo: u16| {
        let ([a, b], [c, d]) = (hi.to_be_bytes(), lo.to_be_bytes());
        is_public_v4(Ipv4Addr::new(a, b, c, d))
    };
    match s {
        [0x64, 0xff9b, 0, 0, 0, 0, hi, lo] => embedded(hi, lo),
        [0x2002, hi, lo, ..] => embedded(hi, lo),
        // Documentation, and the protocol block with Teredo in it.
        [0x2001, 0xdb8, ..] => false,
        [0x2001, x, ..] if x < 0x200 => false,
        [0x3fff, x, ..] if x < 0x1000 => false,
        // Everything assigned for global unicast so far.
        [first, ..] => first & 0xe000 == 0x2000,
    }
}

/// Whether the host of `url` may be public judging by its text alone: a public IP literal, or a
/// name that is not reserved for local use.
pub(crate) fn host_may_be_public(url: &Url) -> bool {
    let Some(host) = url.host_str() else {
        return false;
    };
    if let Ok(ip) = host.trim_matches(['[', ']']).parse::<IpAddr>() {
        return is_public(ip);
    }
    let host = host.trim_end_matches('.').to_ascii_lowercase();
    host.contains('.')
        && ![".localhost", ".local", ".internal", ".lan", ".home.arpa"]
            .iter()
            .any(|s| host.ends_with(s))
}

/// The addresses of a name are not ones to connect to: a refusal, not a network failure.
#[derive(Debug, thiserror::Error)]
#[error("the host is not public")]
pub(crate) struct NotPublic;

/// Whether [`NotPublic`] is what stopped the request that failed with `err`.
pub(crate) fn is_not_public(err: &(dyn Error + 'static)) -> bool {
    std::iter::successors(Some(err), |&e| e.source()).any(|e| e.is::<NotPublic>())
}

/// How a name is turned into addresses; tests replace it.
pub(crate) type Lookup =
    fn(String) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>>;

/// Names looked up at the same time for requests to addresses that others choose. The system's resolver cannot be
/// stopped, so without a limit names that never answer would take every blocking thread of the process.
static LOOKUPS: Semaphore = Semaphore::const_new(64);

/// The operating system's resolver.
pub(crate) fn system_lookup(
    name: String,
) -> Pin<Box<dyn Future<Output = io::Result<Vec<SocketAddr>>> + Send>> {
    Box::pin(async move {
        let permit = LOOKUPS.acquire().await.map_err(io::Error::other)?;
        // A task of its own: the place is taken until the thread is free, also when nobody waits any more.
        tokio::spawn(async move {
            let _permit = permit;
            Ok(tokio::net::lookup_host((name, 0)).await?.collect())
        })
        .await?
    })
}

/// Resolves a name and keeps only its public addresses. Used by the client that connects, so a
/// name cannot answer differently between a check and the connection (DNS rebinding).
pub(crate) struct PublicResolver(pub(crate) Lookup);

impl Resolve for PublicResolver {
    fn resolve(&self, name: Name) -> Resolving {
        let found = (self.0)(name.as_str().to_owned());
        Box::pin(async move {
            let mut found = found.await?;
            if found.is_empty() {
                return Err("the host has no address".into());
            }
            found.retain(|a| is_public(a.ip()));
            if found.is_empty() {
                return Err(NotPublic.into());
            }
            Ok(Box::new(found.into_iter()) as Addrs)
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn private_and_special_addresses_are_not_public() {
        for ip in [
            "0.0.0.0",
            "10.1.2.3",
            "100.64.0.1",
            "127.0.0.1",
            "169.254.169.254",
            "172.16.0.1",
            "192.0.0.8",
            "192.168.1.1",
            "198.18.0.1",
            "203.0.113.5",
            "224.0.0.1",
            "255.255.255.255",
            "::",
            "::1",
            "::ffff:127.0.0.1",
            "::ffff:10.0.0.1",
            "64:ff9b::a9fe:a9fe",
            "2002:7f00:1::",
            "2001:db8::1",
            "2001::1",
            "fc00::1",
            "fd12::1",
            "fe80::1",
            "ff02::1",
        ] {
            assert!(!is_public(ip.parse().unwrap()), "{ip}");
        }
        for ip in [
            "1.1.1.1",
            "100.128.0.1",
            "172.32.0.1",
            "198.20.0.1",
            "2606:4700:4700::1111",
            "::ffff:1.1.1.1",
            "64:ff9b::101:101",
        ] {
            assert!(is_public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn hosts_are_judged_by_every_spelling() {
        let public = |u: &str| host_may_be_public(&Url::parse(u).unwrap());
        for bad in [
            "http://localhost/",
            "http://db/",
            "http://a.localhost/",
            "http://metadata.google.internal./",
            "http://127.1/",
            "http://2130706433/",
            "http://0x7f.0.0.1/",
            "http://[::1]:80/",
            "http://[::ffff:169.254.169.254]/",
        ] {
            assert!(!public(bad), "{bad}");
        }
        assert!(public("https://example.com/"));
        assert!(public("https://[2606:4700:4700::1111]/"));
    }

    #[tokio::test]
    async fn only_the_public_addresses_of_a_name_are_used() {
        let ask = |lookup: Lookup| async move {
            PublicResolver(lookup)
                .resolve("mixed.example".parse().unwrap())
                .await
                .map(|found| found.map(|a| a.ip().to_string()).collect::<Vec<_>>())
        };
        let mixed: Lookup = |_| {
            let found = ["10.0.0.1:0", "1.1.1.1:0", "[::1]:0", "[2606:4700::1]:0"];
            Box::pin(async move { Ok(found.iter().map(|a| a.parse().unwrap()).collect()) })
        };
        assert_eq!(ask(mixed).await.unwrap(), ["1.1.1.1", "2606:4700::1"]);
        let private: Lookup = |_| Box::pin(async { Ok(vec!["10.0.0.1:0".parse().unwrap()]) });
        assert!(ask(private).await.unwrap_err().is::<NotPublic>());
        let nothing: Lookup = |_| Box::pin(async { Ok(Vec::new()) });
        assert!(!ask(nothing).await.unwrap_err().is::<NotPublic>());
    }
}
